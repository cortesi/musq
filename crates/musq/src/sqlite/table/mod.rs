//! Eponymous virtual tables for trusted sandbox hosts.

use std::{
    cell::Cell,
    ffi::CString,
    ptr::{self, NonNull},
    sync::Arc,
};

use libsqlite3_sys as sys;

use super::statement::StatementHandle;
use crate::{
    ActionCode, AuthResult, Error, Result, SandboxError, SandboxRejection, SandboxWork,
    SqliteDataType, Value, WorkReservation, bounded::borrow,
};

/// SQLite module callbacks.
mod callbacks;

/// Exact non-null storage class. Hidden arguments have no SQL affinity.
#[derive(Clone, Copy, Debug, Eq, PartialEq, Hash)]
pub enum TableType {
    /// Signed 64-bit integer.
    Integer,
    /// SQLite floating point value.
    Real,
    /// UTF-8 string.
    Text,
    /// Binary data.
    Blob,
}

impl TableType {
    /// SQL type for discovery.
    pub(crate) fn sql(self) -> &'static str {
        match self {
            Self::Integer => "INTEGER",
            Self::Real => "REAL",
            Self::Text => "TEXT",
            Self::Blob => "BLOB",
        }
    }
    /// Check before calling host code or returning a row.
    fn accepts(self, value: &Value) -> bool {
        // SQLite maps NaN to NULL on output. Require an explicit NULL instead.
        if let (Self::Real, Value::Double { value, .. }) = (self, value) {
            return !value.is_nan();
        }
        matches!(
            (self, value),
            (Self::Text, Value::Text { .. })
                | (Self::Integer, Value::Integer { .. })
                | (Self::Blob, Value::Blob { .. })
        )
    }
}

/// A visible result column or hidden argument. NULL is independent of storage
/// class.
#[derive(Clone, Copy, Debug, Eq, PartialEq, Hash)]
pub struct TableColumn {
    /// SQL identifier, unique across inputs and results.
    pub name: &'static str,
    /// SQLite storage class for non-null values.
    pub ty: TableType,
    /// Accept SQL NULL in addition to the declared class.
    pub nullable: bool,
}

impl TableColumn {
    /// Require a non-null value of the declared storage class.
    #[must_use]
    pub const fn required(name: &'static str, ty: TableType) -> Self {
        Self {
            name,
            ty,
            nullable: false,
        }
    }

    /// Permit SQL NULL. A nullable input still requires an argument.
    #[must_use]
    pub const fn nullable(name: &'static str, ty: TableType) -> Self {
        Self {
            name,
            ty,
            nullable: true,
        }
    }

    /// Validate the storage class before the host or caller sees the value.
    fn accepts(self, value: &Value) -> bool {
        self.ty.accepts(value) || (self.nullable && matches!(value, Value::Null { .. }))
    }
}

/// Reviewed single SELECT. Use numbered parameters and qualify tables with
/// main. The first row is the result. Functions, virtual tables and views are
/// forbidden.
#[derive(Clone, Copy, Debug, Eq, PartialEq, Hash)]
pub struct PrivateLookup {
    /// Fixed SQL text.
    pub sql: &'static str,
    /// Ordinary main tables that the statement may read.
    pub tables: &'static [&'static str],
    /// Exact parameter types in SQLite index order.
    pub inputs: &'static [TableType],
}

/// Host declaration. Use distinct ASCII identifiers. Up to 31 result columns
/// and 16 required inputs are supported.
#[derive(Clone, Copy, Debug, Eq, PartialEq, Hash)]
pub struct TableSignature {
    /// Relation name.
    pub name: &'static str,
    /// Required hidden arguments.
    pub inputs: &'static [TableColumn],
    /// Visible columns in result order.
    pub columns: &'static [TableColumn],
    /// Private reads permitted for this cursor.
    pub lookups: &'static [PrivateLookup],
}

/// Trusted implementation. Recheck grants and range limits on each open.
/// Bound work between checks, reserve scratch before allocation and charge
/// decoding through the context. Keep no connection or SQLite pointers.
pub trait TableFunction: Send + Sync + 'static {
    /// Musq captures this declaration once when the host adds the function.
    fn signature(&self) -> TableSignature;
    /// Open one scan. Bit i of used indicates a reference to result column i.
    fn open(
        &self,
        context: &mut TableContext<'_>,
        args: &[Value],
        used: u32,
    ) -> Result<Box<dyn TableCursor>>;
}

/// One worker-local scan. Musq retains each returned row until the next step.
pub trait TableCursor {
    /// Return exactly the declared columns or end the scan. For an unused
    /// column the cursor can return an empty value of the declared type.
    fn next(&mut self, context: &mut TableContext<'_>) -> Result<Option<Vec<Value>>>;
}

/// Frozen declaration and implementation.
#[derive(Clone)]
pub struct Definition {
    /// Exposed to caller SQL rather than only through a private view.
    pub public: bool,
    /// Trusted signature.
    pub signature: TableSignature,
    /// Worker factory.
    pub host: Arc<dyn TableFunction>,
}

/// One registration per selected connection.
pub struct Module {
    /// Captured at declaration time.
    pub definition: Definition,
    /// Operation budget.
    pub work: SandboxWork,
}

/// A private row retains the memory reservation until drop.
pub struct LookupRow {
    /// Owned cells.
    values: Vec<Value>,
    /// Live memory.
    _memory: WorkReservation,
}
impl LookupRow {
    /// Values in statement order. Reserve any copies retained after drop.
    pub fn values(&self) -> &[Value] {
        &self.values
    }
}

thread_local! {
    /// Only a bounded read with an installed policy may start a lookup.
    static AUTHORIZED: Cell<bool> = const { Cell::new(false) };
    /// Each SQLite connection runs on a dedicated worker. Only the nested
    /// prepare and step see this grant. No host callback runs in that scope.
    static PRIVATE:Cell<Option<PrivateLookup>>=const{Cell::new(None)};
}

/// Limit private reads to the worker command that steps the authorized SQL.
/// Prepare hooks use ordinary queries outside this scope.
pub(super) struct AuthorizedRead;

impl AuthorizedRead {
    /// Each worker runs one command at a time.
    pub(super) fn enter() -> Self {
        AUTHORIZED.set(true);
        Self
    }
}

impl Drop for AuthorizedRead {
    fn drop(&mut self) {
        AUTHORIZED.set(false);
    }
}

/// Reset permissions on all exits, including unwinding.
struct Grant;
impl Drop for Grant {
    fn drop(&mut self) {
        PRIVATE.set(None);
    }
}

/// Restrict the installed authorizer during synchronous lookup and reprepare.
pub fn authorize(
    action: ActionCode,
    table: Option<&str>,
    db: Option<&str>,
    context: Option<&str>,
) -> Option<AuthResult> {
    PRIVATE.get().map(|grant| match action {
        ActionCode::Select if context.is_none() => AuthResult::Ok,
        ActionCode::Read
            if db == Some("main")
                && context.is_none()
                && table
                    .is_some_and(|t| grant.tables.iter().any(|n| n.eq_ignore_ascii_case(t))) =>
        {
            AuthResult::Ok
        }
        _ => AuthResult::Deny,
    })
}

/// Avoid disclosing lookup SQL or data.
fn refused() -> Error {
    SandboxError::Rejected(SandboxRejection::Surface).into()
}

/// Access to the current operation inside a synchronous worker callback.
pub struct TableContext<'a> {
    /// Borrowed only for this callback.
    module: &'a Module,
    /// Pinned worker connection.
    db: *mut sys::sqlite3,
}
impl TableContext<'_> {
    /// Shared resource counters and cancellation.
    pub fn work(&self) -> &SandboxWork {
        &self.module.work
    }

    /// Execute one declared lookup on the current snapshot. Musq charges
    /// each attempt and the result before copying it.
    pub fn lookup(&mut self, index: usize, args: &[Value]) -> Result<Option<LookupRow>> {
        let work = self.work();
        work.check()?;
        work.charge_input(1)?;
        let spec = *self
            .module
            .definition
            .signature
            .lookups
            .get(index)
            .ok_or_else(refused)?;
        if !AUTHORIZED.get()
            || PRIVATE.get().is_some()
            || spec.inputs.len() != args.len()
            || !spec.inputs.iter().zip(args).all(|(ty, v)| ty.accepts(v))
        {
            return Err(refused());
        }
        let sql = CString::new(spec.sql).map_err(|_| refused())?;
        let mut raw = ptr::null_mut();
        let mut tail = ptr::null();
        PRIVATE.set(Some(spec));
        let _grant = Grant;
        // SAFETY: db belongs to this callback. SQL is NUL terminated. SQLite
        // sets both outputs and returns ownership of a successful statement.
        let rc = unsafe {
            sys::sqlite3_prepare_v3(
                self.db,
                sql.as_ptr(),
                -1,
                sys::SQLITE_PREPARE_NO_VTAB,
                &mut raw,
                &mut tail,
            )
        };
        if rc != sys::SQLITE_OK {
            return Err(refused());
        }
        let mut stmt = StatementHandle::new(NonNull::new(raw).ok_or_else(refused)?);
        if tail != sql.as_ptr().wrapping_add(spec.sql.len())
            || !stmt.is_readonly()
            || stmt.is_explain()
            || stmt.bind_parameter_count() != args.len()
        {
            return Err(refused());
        }
        for (i, value) in args.iter().enumerate() {
            value.bind(&stmt, i + 1)?;
        }
        if !stmt.step()? {
            return Ok(None);
        }
        let count = stmt.column_count();
        let mut size = (count * size_of::<Value>()) as u64;
        for i in 0..count {
            size += borrow(&mut stmt, i)?.bytes() as u64;
        }
        work.charge_input(size)?;
        let memory = work.reserve(size)?;
        let values = (0..count)
            .map(|i| Ok(borrow(&mut stmt, i)?.copy(SqliteDataType::Null)))
            .collect::<Result<_>>()?;
        Ok(Some(LookupRow {
            values,
            _memory: memory,
        }))
    }
}

#[cfg(test)]
mod tests {
    use std::sync::Arc;

    use super::{
        Definition, Module, TableColumn, TableContext, TableCursor, TableFunction, TableSignature,
        TableType,
    };
    use crate::{Musq, Result, SandboxQueryOptions, SandboxWork, Value, query};

    struct Empty;
    impl TableCursor for Empty {
        fn next(&mut self, _: &mut TableContext<'_>) -> Result<Option<Vec<Value>>> {
            Ok(None)
        }
    }
    impl TableFunction for Empty {
        fn signature(&self) -> TableSignature {
            const {
                TableSignature {
                    name: "direct",
                    inputs: &[TableColumn::required("arg", TableType::Integer)],
                    columns: &[TableColumn::required("n", TableType::Integer)],
                    lookups: &[],
                }
            }
        }
        fn open(
            &self,
            _: &mut TableContext<'_>,
            _: &[Value],
            _: u32,
        ) -> Result<Box<dyn TableCursor>> {
            Ok(Box::new(Self))
        }
    }

    // Isolate DIRECTONLY from the independent authorizer and read-only file.
    #[tokio::test]
    async fn persistent_objects_cannot_invoke_a_direct_table() -> anyhow::Result<()> {
        for public in [true, false] {
            assert_direct_only(public).await?;
        }
        Ok(())
    }

    async fn assert_direct_only(public: bool) -> anyhow::Result<()> {
        let pool = Musq::new().open_in_memory().await?;
        let conn = pool.acquire().await?;
        conn.worker
            .register_table(Module {
                definition: Definition {
                    signature: Empty.signature(),
                    public,
                    host: Arc::new(Empty),
                },
                work: SandboxWork::new(&SandboxQueryOptions::new()),
            })
            .await?;
        query(
            "PRAGMA trusted_schema=ON;
               CREATE TABLE t(n);
               CREATE VIEW v AS SELECT * FROM direct(1);
               CREATE TRIGGER tr AFTER INSERT ON t BEGIN SELECT * FROM direct(1); END;",
        )
        .execute(&*conn)
        .await?;
        query("SELECT * FROM direct(1)").fetch_all(&*conn).await?;
        for sql in ["SELECT * FROM v", "INSERT INTO t VALUES(1)"] {
            let error = query(sql).execute(&*conn).await.unwrap_err();
            assert!(error.to_string().contains("unsafe use"), "{error}");
        }
        Ok(())
    }
}
