use std::{
    cmp,
    collections::HashMap,
    os::raw::c_char,
    ptr::{NonNull, null, null_mut},
    sync::Arc,
};

use bytes::{Buf, Bytes};
use libsqlite3_sys::{SQLITE_PREPARE_DONT_LOG, SQLITE_PREPARE_PERSISTENT, sqlite3_stmt};

use crate::{
    Row, SqliteDataType,
    error::{Error, Result},
    sqlite::{ColumnDecl, connection::ConnectionHandle, ffi, statement::StatementHandle},
};

// A compound statement consists of *zero* or more raw SQLite3 statements.
// SQLite prepares the first statement of a SQL string and returns the rest as
// a tail, which supports multiple statements in one query.

/// A compound statement made of one or more SQLite statements.
#[derive(Debug)]
pub struct CompoundStatement {
    /// The current index of the executing statement.
    ///
    /// If `None`, no statement is executing and `prepare_next()` must be
    /// called.
    /// If `Some(self.handles.len())` and `self.tail.is_empty()`, there are no
    /// more statements to execute and `reset()` must be called.
    index: Option<usize>,

    /// Tail of the most recently prepared SQL statement within this container.
    tail: Bytes,

    /// Underlying SQLite handles for each inner statement.
    handles: Vec<StatementHandle>,

    /// Result columns of each statement, in index order.
    columns: Vec<Columns>,
}

/// The result columns of a statement, as SQLite last prepared it.
#[derive(Debug)]
pub struct Columns {
    /// Column names and declared types in index order.
    pub(crate) decls: Arc<[ColumnDecl]>,
    /// Column name lookup table.
    names: Arc<HashMap<Arc<str>, usize>>,
    /// The re-prepare count of the statement when the columns were read.
    reprepares: i32,
}

impl Columns {
    /// Read the result columns of a statement.
    fn read(statement: &StatementHandle) -> Result<Self> {
        let num = statement.column_count();

        let mut decls = Vec::with_capacity(num);
        let mut names = HashMap::with_capacity(num);

        for i in 0..num {
            let name: Arc<str> = statement.column_name(i)?.into();
            // A column without a declared type, such as an expression, has no
            // type here.
            let type_info = statement.column_decltype(i).unwrap_or(SqliteDataType::Null);

            names.insert(Arc::clone(&name), i);
            decls.push((name, type_info));
        }

        Ok(Self {
            decls: Arc::from(decls),
            names: Arc::new(names),
            reprepares: statement.reprepare_count(),
        })
    }

    /// Read the columns again if SQLite has prepared `statement` again since
    /// the last read.
    ///
    /// A schema change makes SQLite prepare a statement again in a step, and
    /// the result columns can change with it. The step that does so need not
    /// give a row.
    fn refresh(&mut self, statement: &StatementHandle) -> Result<()> {
        if statement.reprepare_count() != self.reprepares {
            *self = Self::read(statement)?;
        }
        Ok(())
    }
}

/// Prepared statement metadata for the current statement.
pub struct PreparedStatement<'a> {
    /// Statement handle.
    pub(crate) handle: &'a mut StatementHandle,
    /// Result columns of the statement. Each read goes through `refresh`.
    columns: &'a mut Columns,
}

impl PreparedStatement<'_> {
    /// Mode changes can replace columns without a new reprepare count.
    pub(crate) fn explain(&mut self) -> Result<()> {
        self.handle.explain()?;
        *self.columns = Columns::read(self.handle)?;
        Ok(())
    }

    /// Return the result columns, as SQLite last prepared the statement.
    pub(crate) fn columns(&mut self) -> Result<&Columns> {
        self.columns.refresh(self.handle)?;
        Ok(self.columns)
    }

    /// Build the row at the current step.
    pub(crate) fn row(&mut self) -> Result<Row> {
        self.columns.refresh(self.handle)?;
        Row::current(self.handle, &self.columns.decls, &self.columns.names)
    }
}

impl CompoundStatement {
    /// Create a compound statement from a SQL string.
    pub(crate) fn new(query: &str) -> Result<Self> {
        // SQLite reports byte offsets relative to the original input.

        if query.len() > i32::MAX as usize {
            return Err(Error::Query(format!(
                "query string must be smaller than {} bytes",
                i32::MAX
            )));
        }

        Ok(Self {
            tail: Bytes::from(String::from(query)),
            handles: Vec::new(),
            index: None,
            columns: Vec::new(),
        })
    }

    /// Prepare the next statement handle, if any remain in the SQL string.
    pub(crate) fn prepare_next(
        &mut self,
        conn: &ConnectionHandle,
        quiet: bool,
    ) -> Result<Option<PreparedStatement<'_>>> {
        // increment `self.index` up to `self.handles.len()`
        self.index = self
            .index
            .map(|idx| cmp::min(idx + 1, self.handles.len()))
            .or(Some(0));

        while self.handles.len() <= self.index.unwrap_or(0) {
            if self.tail.is_empty() {
                return Ok(None);
            }

            match prepare_next_statement(conn, &mut self.tail, quiet)? {
                Some(statement) => {
                    self.columns.push(Columns::read(&statement)?);
                    self.handles.push(statement);
                }
                None => {
                    // nothing more to prepare
                    return Ok(None);
                }
            }
        }

        Ok(self.current())
    }

    /// Return the currently prepared statement, if any.
    pub fn current(&mut self) -> Option<PreparedStatement<'_>> {
        self.index
            .filter(|&idx| idx < self.handles.len())
            .map(move |idx| PreparedStatement {
                handle: &mut self.handles[idx],
                columns: &mut self.columns[idx],
            })
    }

    /// Reset all prepared statements so they can be re-executed.
    pub fn reset(&mut self) -> Result<()> {
        self.index = None;

        let mut first_err: Option<Error> = None;

        for handle in self.handles.iter_mut() {
            if let Err(e) = handle.reset()
                && first_err.is_none()
            {
                first_err = Some(e.into());
            }
            handle.clear_bindings();
        }

        match first_err {
            Some(e) => Err(e),
            None => Ok(()),
        }
    }
}

/// Prepare the next non-empty statement from the remaining SQL bytes.
fn prepare_next_statement(
    conn: &ConnectionHandle,
    query: &mut Bytes,
    quiet: bool,
) -> Result<Option<StatementHandle>> {
    // DONT_LOG suppresses compiler errors. SQLite can still report runtime
    // errors and automatic index warnings to a global log callback.
    let flags = SQLITE_PREPARE_PERSISTENT | if quiet { SQLITE_PREPARE_DONT_LOG } else { 0 };

    while !query.is_empty() {
        let mut statement_handle: *mut sqlite3_stmt = null_mut();
        let mut tail: *const c_char = null();

        let query_ptr = query.as_ptr() as *const c_char;
        let query_len = query.len() as i32;

        // <https://www.sqlite.org/c3ref/prepare.html>
        // SAFETY: `conn` owns a live connection; `query_ptr` is a valid SQL
        // buffer.
        unsafe {
            ffi::prepare_v3(
                conn.as_ptr(),
                query_ptr,
                query_len,
                flags,
                &mut statement_handle,
                &mut tail,
            )
        }
        .map_err(Error::from)?;

        // tail should point to the first byte past the end of the first SQL
        // statement in zSql. these routines only compile the first statement,
        // so tail is left pointing to what remains un-compiled.

        let n = (tail as usize) - (query_ptr as usize);

        if n == 0 {
            // SQLite did not consume any bytes of the input. Returning `None`
            // avoids an infinite loop in the caller.
            return Ok(None);
        }

        query.advance(n);

        if let Some(handle) = NonNull::new(statement_handle) {
            return Ok(Some(StatementHandle::new(handle)));
        }
    }

    Ok(None)
}

/// Prepare the next non-empty statement from `tail` without caching it or
/// reading column metadata.
pub fn prepare_oneshot(
    conn: &ConnectionHandle,
    tail: &mut &[u8],
    quiet: bool,
) -> Result<Option<StatementHandle>> {
    if tail.len() > i32::MAX as usize {
        return Err(Error::Query(format!(
            "query string must be smaller than {} bytes",
            i32::MAX
        )));
    }
    let flags = if quiet { SQLITE_PREPARE_DONT_LOG } else { 0 };

    while !tail.is_empty() {
        let mut statement_handle: *mut sqlite3_stmt = null_mut();
        let mut next_tail: *const c_char = null();
        let query_ptr = tail.as_ptr() as *const c_char;
        let query_len = tail.len() as i32;

        // SAFETY: `conn` owns a live connection; `query_ptr` points to `query_len` valid bytes.
        unsafe {
            ffi::prepare_v3(
                conn.as_ptr(),
                query_ptr,
                query_len,
                flags,
                &mut statement_handle,
                &mut next_tail,
            )
        }
        .map_err(Error::from)?;

        let consumed = (next_tail as usize).saturating_sub(query_ptr as usize);
        if consumed == 0 {
            return Ok(None);
        }
        *tail = &tail[consumed..];

        if let Some(handle) = NonNull::new(statement_handle) {
            return Ok(Some(StatementHandle::new(handle)));
        }
    }

    Ok(None)
}
