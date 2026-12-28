use std::{
    ffi::{CStr, c_void},
    os::raw::c_char,
    ptr::NonNull,
    result::Result as StdResult,
    slice, str,
};

use libsqlite3_sys::{
    SQLITE_INTEGER, SQLITE_NULL, SQLITE_ROW, SQLITE_STMTSTATUS_AUTOINDEX,
    SQLITE_STMTSTATUS_FULLSCAN_STEP, SQLITE_STMTSTATUS_MEMUSED, SQLITE_STMTSTATUS_REPREPARE,
    SQLITE_STMTSTATUS_SORT, SQLITE_STMTSTATUS_VM_STEP, SQLITE_TEXT, sqlite3, sqlite3_stmt,
};

use crate::{
    StatementStats,
    sqlite::{error::SqliteError, ffi, type_info::SqliteDataType},
};

/// Wrapper around a raw SQLite statement handle.
#[derive(Debug)]
pub struct StatementHandle {
    /// Unique live handle.
    ptr: NonNull<sqlite3_stmt>,
    /// Read counters without resetting the reprepare count used for column
    /// metadata.
    previous: [u32; 5],
}

// access to SQLite3 statement handles are safe to send and share between
// threads as long as the `sqlite3_step` call is serialized.

unsafe impl Send for StatementHandle {}

impl StatementHandle {
    /// Create a new statement handle wrapper.
    pub(in crate::sqlite) fn new(ptr: NonNull<sqlite3_stmt>) -> Self {
        Self {
            ptr,
            previous: [0; 5],
        }
    }

    /// Return the underlying SQLite database handle for this statement.
    pub(super) unsafe fn db_handle(&self) -> *mut sqlite3 {
        // O(c) access to the connection handle for this statement handle
        // https://sqlite.org/c3ref/db_handle.html
        // SAFETY: this handle owns a live prepared statement.
        unsafe { ffi::db_handle(self.ptr.as_ptr()) }
    }

    /// Return the last SQLite error for this statement.
    pub(crate) fn last_error(&self) -> SqliteError {
        // SAFETY: this handle owns a live prepared statement.
        SqliteError::new(unsafe { self.db_handle() })
    }

    /// Check the compiled mode independently of SQL spelling.
    pub(crate) fn is_explain(&self) -> bool {
        // SAFETY: This handle owns a live statement.
        unsafe { ffi::stmt_isexplain(self.ptr.as_ptr()) }
    }

    /// Change the mode of a reset statement under the current authorizer.
    pub(super) fn explain(&mut self) -> StdResult<(), SqliteError> {
        // SAFETY: The worker has exclusive access after reset and before step.
        if unsafe { ffi::stmt_explain(self.ptr.as_ptr()) } == libsqlite3_sys::SQLITE_OK {
            Ok(())
        } else {
            Err(self.last_error())
        }
    }

    /// Return the number of columns in the result set.
    pub(crate) fn column_count(&self) -> usize {
        // https://sqlite.org/c3ref/column_count.html
        // SAFETY: this handle owns a live prepared statement.
        unsafe { ffi::column_count(self.ptr.as_ptr()) as usize }
    }

    /// Return how many times SQLite has prepared this statement again, as it
    /// does in a step after a schema change.
    pub(crate) fn reprepare_count(&self) -> i32 {
        // https://sqlite.org/c3ref/stmt_status.html
        // SAFETY: this handle owns a live prepared statement.
        unsafe { ffi::stmt_status(self.ptr.as_ptr(), SQLITE_STMTSTATUS_REPREPARE) }
    }

    /// Read counter deltas once before resetting or abandoning an execution.
    pub(crate) fn take_stats(&mut self) -> StatementStats {
        let status = |op| {
            // SAFETY: this handle owns a live prepared statement.
            unsafe { ffi::stmt_status(self.ptr.as_ptr(), op) as u32 }
        };
        let mut delta = [
            SQLITE_STMTSTATUS_VM_STEP,
            SQLITE_STMTSTATUS_FULLSCAN_STEP,
            SQLITE_STMTSTATUS_SORT,
            SQLITE_STMTSTATUS_AUTOINDEX,
            SQLITE_STMTSTATUS_REPREPARE,
        ]
        .map(status);
        for (now, previous) in delta.iter_mut().zip(&mut self.previous) {
            let value = *now;
            *now = value.wrapping_sub(*previous);
            *previous = value;
        }
        let [vm_steps, fullscan_steps, sorts, autoindex_rows, reprepares] = delta.map(u64::from);
        StatementStats {
            vm_steps,
            fullscan_steps,
            sorts,
            autoindex_rows,
            reprepares,
            memory_bytes: u64::from(status(SQLITE_STMTSTATUS_MEMUSED)),
        }
    }

    /// Return the number of changes from the last statement.
    pub(crate) fn changes(&self) -> u64 {
        // returns the number of changes of the *last* statement; not
        // necessarily this statement.
        // https://sqlite.org/c3ref/changes.html
        // SAFETY: this handle owns a live prepared statement.
        unsafe { ffi::changes64(self.db_handle()) as u64 }
    }

    /// Returns `true` if this statement is read-only.
    pub(crate) fn is_readonly(&self) -> bool {
        // SAFETY: this handle owns a live prepared statement.
        unsafe { ffi::stmt_readonly(self.ptr.as_ptr()) }
    }

    /// Return the name of a result column.
    pub(crate) fn column_name(&self, index: usize) -> StdResult<String, SqliteError> {
        // https://sqlite.org/c3ref/column_name.html
        // SAFETY: this handle owns a live prepared statement.
        let name = unsafe { ffi::column_name(self.ptr.as_ptr(), index as i32) };
        if name.is_null() {
            return Err(self.last_error());
        }

        let s = unsafe { CStr::from_ptr(name) };
        Ok(s.to_string_lossy().into_owned())
    }

    /// Return the declared type for a result column, if available.
    pub(crate) fn column_decltype(&self, index: usize) -> Option<SqliteDataType> {
        // SAFETY: this handle owns a live prepared statement.
        let decl = unsafe { ffi::column_decltype(self.ptr.as_ptr(), index as i32) };
        if decl.is_null() {
            // If the Nth column of the result set is an expression or subquery,
            // then a NULL pointer is returned.
            return None;
        }

        let decl = unsafe { CStr::from_ptr(decl).to_string_lossy() };
        SqliteDataType::from_str(&decl)
    }

    // Number Of SQL Parameters

    /// Return the number of bind parameters.
    pub(crate) fn bind_parameter_count(&self) -> usize {
        // https://www.sqlite.org/c3ref/bind_parameter_count.html
        // SAFETY: this handle owns a live prepared statement.
        unsafe { ffi::bind_parameter_count(self.ptr.as_ptr()) as usize }
    }

    // Name Of A Host Parameter
    // NOTE: The first host parameter has an index of 1, not 0.

    /// Return the name of a bind parameter, if any.
    pub(crate) fn bind_parameter_name(&self, index: usize) -> Option<String> {
        // https://www.sqlite.org/c3ref/bind_parameter_name.html
        // SAFETY: this handle owns a live prepared statement.
        let name = unsafe { ffi::bind_parameter_name(self.ptr.as_ptr(), index as i32) };
        if name.is_null() {
            return None;
        }

        let s = unsafe { CStr::from_ptr(name) };
        Some(s.to_string_lossy().into_owned())
    }

    // Binding Values To Prepared Statements
    // https://www.sqlite.org/c3ref/bind_blob.html

    /// Bind a blob parameter.
    pub(crate) fn bind_blob(&self, index: usize, v: &[u8]) -> StdResult<(), SqliteError> {
        // SAFETY: this handle owns a live prepared statement.
        unsafe {
            ffi::bind_blob64(
                self.ptr.as_ptr(),
                index as i32,
                v.as_ptr() as *const c_void,
                v.len() as u64,
            )
        }
    }

    /// Bind a text parameter.
    pub(crate) fn bind_text(&self, index: usize, v: &str) -> StdResult<(), SqliteError> {
        // SAFETY: this handle owns a live prepared statement.
        unsafe {
            ffi::bind_text64(
                self.ptr.as_ptr(),
                index as i32,
                v.as_ptr() as *const c_char,
                v.len() as u64,
            )
        }
    }

    /// Bind a 64-bit integer parameter.
    pub(crate) fn bind_int64(&self, index: usize, v: i64) -> StdResult<(), SqliteError> {
        // SAFETY: this handle owns a live prepared statement.
        unsafe { ffi::bind_int64(self.ptr.as_ptr(), index as i32, v) }
    }

    /// Bind a floating-point parameter.
    pub(crate) fn bind_double(&self, index: usize, v: f64) -> StdResult<(), SqliteError> {
        // SAFETY: this handle owns a live prepared statement.
        unsafe { ffi::bind_double(self.ptr.as_ptr(), index as i32, v) }
    }

    /// Bind a NULL parameter.
    pub(crate) fn bind_null(&self, index: usize) -> StdResult<(), SqliteError> {
        // SAFETY: this handle owns a live prepared statement.
        unsafe { ffi::bind_null(self.ptr.as_ptr(), index as i32) }
    }

    // result values from the query
    // https://www.sqlite.org/c3ref/column_blob.html

    /// Return the SQLite type code for a result column.
    pub(crate) fn column_type(&self, index: usize) -> i32 {
        // SAFETY: this handle owns a live prepared statement.
        unsafe { ffi::column_type(self.ptr.as_ptr(), index as i32) }
    }

    /// Return an integer value from a result column.
    pub(crate) fn column_int64(&self, index: usize) -> i64 {
        // SAFETY: this handle owns a live prepared statement.
        unsafe { ffi::column_int64(self.ptr.as_ptr(), index as i32) }
    }

    /// Return a floating-point value from a result column.
    pub(crate) fn column_double(&self, index: usize) -> f64 {
        // SAFETY: this handle owns a live prepared statement.
        unsafe { ffi::column_double(self.ptr.as_ptr(), index as i32) }
    }

    /// Return a text pointer from a result column.
    pub(crate) fn column_text(&self, index: usize) -> *const u8 {
        // SAFETY: this handle owns a live prepared statement.
        unsafe { ffi::column_text(self.ptr.as_ptr(), index as i32) }
    }

    /// Return a blob pointer from a result column.
    pub(crate) fn column_blob(&self, index: usize) -> *const c_void {
        // SAFETY: this handle owns a live prepared statement.
        unsafe { ffi::column_blob(self.ptr.as_ptr(), index as i32) }
    }

    /// Return the number of bytes in a result column.
    pub(crate) fn column_bytes(&self, index: usize) -> i32 {
        // SAFETY: this handle owns a live prepared statement.
        unsafe { ffi::column_bytes(self.ptr.as_ptr(), index as i32) }
    }

    /// Clear all bound parameters.
    pub(crate) fn clear_bindings(&self) {
        // SAFETY: this handle owns a live prepared statement.
        unsafe { ffi::clear_bindings(self.ptr.as_ptr()) }
    }

    /// Reset the statement so it can be re-executed.
    pub(crate) fn reset(&self) -> StdResult<(), SqliteError> {
        // SAFETY: this handle owns a live prepared statement.
        unsafe { ffi::reset(self.ptr.as_ptr())? }

        Ok(())
    }

    /// Step the statement, returning whether a row is available.
    pub(crate) fn step(&self) -> crate::Result<bool> {
        // SAFETY: this handle owns a live prepared statement.
        Ok(unsafe { ffi::step(self.ptr.as_ptr()) }.map_err(crate::Error::from)? == SQLITE_ROW)
    }

    /// Find the index of a named result column without allocating a column map.
    pub(crate) fn column_index(&self, expected: &str) -> crate::Result<usize> {
        let count = self.column_count();
        for index in 0..count {
            // SAFETY: this handle owns a live prepared statement and `index <
            // count`.
            let name = unsafe { ffi::column_name(self.ptr.as_ptr(), index as i32) };
            if name.is_null() {
                return Err(self.last_error().into());
            }
            // SAFETY: SQLite guarantees a NUL-terminated UTF-8 column name.
            if unsafe { CStr::from_ptr(name) }.to_bytes() == expected.as_bytes() {
                return Ok(index);
            }
        }
        Err(crate::Error::ColumnNotFound(expected.to_owned()))
    }

    /// Read a non-null UTF-8 text column directly from the active row.
    pub(crate) fn column_str(&self, index: usize) -> crate::Result<&str> {
        if self.column_type(index) != SQLITE_TEXT {
            return Err(crate::Error::Decode(
                format!(
                    "expected TEXT in column {index}, got type {}",
                    self.column_type(index)
                )
                .into(),
            ));
        }
        let len = usize::try_from(self.column_bytes(index)).map_err(|_| {
            crate::Error::Decode(format!("negative byte length in column {index}").into())
        })?;
        if len == 0 {
            return Ok("");
        }
        let ptr = self.column_text(index);
        if ptr.is_null() {
            return Err(crate::Error::Decode(
                format!("null text pointer for non-empty column {index}").into(),
            ));
        }
        // SAFETY: SQLite guarantees `ptr` points to `len` valid bytes until
        // the next step/reset/finalize.
        let bytes = unsafe { slice::from_raw_parts(ptr, len) };
        str::from_utf8(bytes).map_err(|err| {
            crate::Error::Decode(format!("invalid UTF-8 in column {index}: {err}").into())
        })
    }

    /// Read a nullable UTF-8 text column directly from the active row.
    pub(crate) fn column_opt_str(&self, index: usize) -> crate::Result<Option<&str>> {
        if self.column_type(index) == SQLITE_NULL {
            Ok(None)
        } else {
            self.column_str(index).map(Some)
        }
    }

    /// Read a non-null integer column directly from the active row.
    pub(crate) fn column_int(&self, index: usize) -> crate::Result<i64> {
        if self.column_type(index) != SQLITE_INTEGER {
            return Err(crate::Error::Decode(
                format!(
                    "expected INTEGER in column {index}, got type {}",
                    self.column_type(index)
                )
                .into(),
            ));
        }
        Ok(self.column_int64(index))
    }

    /// Read an integer boolean column directly from the active row.
    pub(crate) fn column_bool(&self, index: usize) -> crate::Result<bool> {
        Ok(self.column_int(index)? != 0)
    }

    /// Read a non-negative `usize` column directly from the active row.
    pub(crate) fn column_usize(&self, index: usize) -> crate::Result<usize> {
        let value = self.column_int(index)?;
        usize::try_from(value).map_err(|_| {
            crate::Error::Decode(format!("integer {value} out of range for usize").into())
        })
    }

    /// Read a `u32` column directly from the active row.
    pub(crate) fn column_u32(&self, index: usize) -> crate::Result<u32> {
        let value = self.column_int(index)?;
        u32::try_from(value).map_err(|_| {
            crate::Error::Decode(format!("integer {value} out of range for u32").into())
        })
    }

    /// Read a `u8` column directly from the active row.
    pub(crate) fn column_u8(&self, index: usize) -> crate::Result<u8> {
        let value = self.column_int(index)?;
        u8::try_from(value).map_err(|_| {
            crate::Error::Decode(format!("integer {value} out of range for u8").into())
        })
    }

    /// Read an `i32` column directly from the active row.
    pub(crate) fn column_i32(&self, index: usize) -> crate::Result<i32> {
        let value = self.column_int(index)?;
        i32::try_from(value).map_err(|_| {
            crate::Error::Decode(format!("integer {value} out of range for i32").into())
        })
    }
}

impl Drop for StatementHandle {
    fn drop(&mut self) {
        // SAFETY: we have exclusive access to the `StatementHandle` here
        {
            // Ensure the statement is reset before finalizing so that
            // sqlite3_finalize does not return SQLITE_BUSY. A reset only
            // repeats the error of the last step, which its caller has.
            // SAFETY: this handle still owns the statement until finalize
            // returns.
            let _last_step = unsafe { ffi::reset(self.ptr.as_ptr()) };

            // https://sqlite.org/c3ref/finalize.html
            // Never touch the statement pointer after finalize, and never panic
            // in Drop: a panic during unwind aborts the process.
            if let Err(e) = unsafe { ffi::finalize(self.ptr.as_ptr()) } {
                tracing::error!(codes = ?e.codes(), "sqlite3_finalize failed");
            }
        }
    }
}

#[cfg(test)]
mod tests {
    use std::{
        ffi::CString,
        ptr::{self, NonNull},
        sync::{
            Arc,
            atomic::{AtomicUsize, Ordering},
        },
    };

    use tracing::{
        Event, Metadata, Subscriber,
        span::{Attributes, Id, Record},
        subscriber::with_default,
    };

    use super::*;
    use crate::sqlite::error::PrimaryErrCode;

    fn open_memory() -> *mut sqlite3 {
        let filename = CString::new(":memory:").unwrap();
        let mut handle = ptr::null_mut();
        // SAFETY: this test owns the connection pointer it opens.
        unsafe {
            ffi::open_v2(
                filename.as_ptr(),
                &mut handle,
                libsqlite3_sys::SQLITE_OPEN_READWRITE
                    | libsqlite3_sys::SQLITE_OPEN_CREATE
                    | libsqlite3_sys::SQLITE_OPEN_MEMORY,
                ptr::null(),
            )
        }
        .unwrap();
        handle
    }

    fn prepare_failing_insert(db: *mut sqlite3) -> NonNull<sqlite3_stmt> {
        let create_sql = CString::new("CREATE TABLE t (id INTEGER PRIMARY KEY);").unwrap();
        // SAFETY: `db` is a live connection opened by this test.
        unsafe { ffi::exec(db, create_sql.as_ptr()) }.unwrap();
        let insert_sql = CString::new("INSERT INTO t VALUES (1);").unwrap();
        unsafe { ffi::exec(db, insert_sql.as_ptr()) }.unwrap();

        let dup_sql = CString::new("INSERT INTO t VALUES (1);").unwrap();
        let mut stmt = ptr::null_mut();
        unsafe { ffi::prepare_v3(db, dup_sql.as_ptr(), -1, 0, &mut stmt, ptr::null_mut()) }
            .unwrap();
        let err = unsafe { ffi::step(stmt) }.expect_err("duplicate insert must fail");
        assert_eq!(err.primary, PrimaryErrCode::Constraint);
        NonNull::new(stmt).expect("prepared statement pointer")
    }

    #[test]
    fn bundled_sqlite_reports_the_source_of_an_aliased_column() {
        let db = open_memory();
        let mut stmt = ptr::null_mut();
        // SAFETY: the test owns the connection and keeps the prepared statement
        // alive while reading its first column's NUL-terminated origin name.
        unsafe {
            ffi::exec(db, c"CREATE TABLE t (source TEXT)".as_ptr()).unwrap();
            ffi::prepare_v3(
                db,
                c"SELECT source AS alias FROM t".as_ptr(),
                -1,
                0,
                &mut stmt,
                ptr::null_mut(),
            )
            .unwrap();
            let handle = StatementHandle::new(NonNull::new(stmt).unwrap());
            let origin = libsqlite3_sys::sqlite3_column_origin_name(stmt, 0);
            assert!(!origin.is_null());
            assert_eq!(CStr::from_ptr(origin), c"source");
            drop(handle);
            ffi::close(db).unwrap();
        }
    }

    /// Counts every log event of the thread.
    struct CountEvents(Arc<AtomicUsize>);

    impl Subscriber for CountEvents {
        fn enabled(&self, _metadata: &Metadata<'_>) -> bool {
            true
        }

        fn new_span(&self, _attrs: &Attributes<'_>) -> Id {
            Id::from_u64(1)
        }

        fn record(&self, _span: &Id, _values: &Record<'_>) {}

        fn record_follows_from(&self, _span: &Id, _follows: &Id) {}

        fn event(&self, _event: &Event<'_>) {
            self.0.fetch_add(1, Ordering::SeqCst);
        }

        fn enter(&self, _span: &Id) {}

        fn exit(&self, _span: &Id) {}
    }

    #[test]
    fn drop_after_failed_step_is_silent_and_does_not_panic() {
        let db = open_memory();
        let stmt = prepare_failing_insert(db);
        let events = Arc::new(AtomicUsize::new(0));
        with_default(CountEvents(Arc::clone(&events)), || {
            drop(StatementHandle::new(stmt));
        });
        assert_eq!(
            events.load(Ordering::SeqCst),
            0,
            "the caller of the step already has its error"
        );
        unsafe { ffi::close(db) }.unwrap();
    }
}
