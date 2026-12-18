use std::{
    ffi::CString,
    fmt::{self, Debug, Formatter},
    io,
    ops::AsyncFnOnce,
    panic::{AssertUnwindSafe, catch_unwind},
    path::Path,
    result,
    sync::{Arc, atomic::Ordering},
    time::Instant,
};

pub use control::{
    DbStatus, DbStatusKind, ForeignKeyViolation, IntegrityReport, SqliteLimit, SqliteRuntimeInfo,
    WalCheckpoint, WalCheckpointMode,
};
use either::Either;
use futures_core::{future::BoxFuture, stream::BoxStream};
use futures_util::{FutureExt, StreamExt, TryFutureExt, TryStreamExt, future};
pub use handle::ConnectionHandle;
pub use worker::InterruptHandle;
use worker::Prepared;

use crate::{
    ActionCode, Arguments, AuthResult, FunctionFlags, Module, ModuleRecord, QueryResult, Result,
    Row, SandboxBindings, StatementStats, UpdateEvent, Value,
    bounded::CappedRows,
    database::{module_record_on, verify_module_on},
    error::Error,
    executor::Execute,
    logger::LogSettings,
    musq::Musq,
    query::{query_as, query_scalar},
    sqlite::{
        connection::{establish::EstablishParams, worker::ConnectionWorker},
        ffi,
        function::RegisteredFunction,
    },
    statement_cache::StatementCache,
    transaction::{Transaction, TxnState},
};
/// Connection diagnostics and control helpers.
mod control;
/// Connection establishment helpers.
pub mod establish;
/// Query execution helpers for connections.
pub mod execute;

/// Low-level connection handle.
mod handle;
/// Worker task driving the connection.
mod worker;

/// How [`Connection::deserialize`] treats the loaded image.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum DeserializeMode {
    /// Load the image as a read-only database.
    ReadOnly,
    /// Load the image so SQLite may grow the buffer on write.
    Resizable,
}

/// Progress from [`Connection::backup_to_path`].
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub struct BackupReport {
    /// Total pages in the backup source.
    pub pages: i32,
    /// Pages still to copy after the last step. Zero when the copy finished.
    pub remaining: i32,
}

/// A single, standalone connection to a SQLite database.
///
/// This represents a single physical connection and is the fundamental
/// primitive for database interaction. It is created by calling
/// [`Connection::connect_with()`].
///
/// For applications with concurrent database access, it is recommended to use a
/// [`crate::Pool`] instead of managing `Connection` objects directly. The
/// `Pool` provides managed, reusable connections via [`crate::PoolConnection`].
///
/// However, for simple applications, scripts, or any scenario where connection
/// pooling is unnecessary, a standalone `Connection` is the most direct way to
/// interact with the database.
///
/// ### Transactions
///
/// A `Connection` can be used to start a new transaction by calling
/// [`connection.begin()`][Connection::begin].
///
/// ### Closing
///
/// When a `Connection` is dropped, it is closed. To handle potential errors on
/// close, it is recommended to explicitly call the [`Connection::close`]
/// method.
pub struct Connection {
    /// Profile checked before the first schema read, absent on ordinary
    /// connections.
    pub(crate) sandbox_limits: Option<crate::SandboxLimits>,
    /// Optimize-on-close behavior.
    optimize_on_close: bool,
    /// Background worker thread.
    pub(crate) worker: ConnectionWorker,
    /// Size of the row channel.
    pub(crate) row_channel_size: usize,
    /// Default start mode for [`Connection::begin`].
    pub(crate) default_transaction_behavior: crate::TransactionBehavior,
    /// One operation budget shared by all callbacks on this connection.
    work: Option<crate::SandboxWork>,
}

/// Internal state for an active connection.
pub struct ConnectionState {
    /// Low-level SQLite handle.
    pub(crate) handle: ConnectionHandle,

    // transaction status
    /// Current nested transaction depth.
    pub(crate) transaction_depth: usize,

    /// Cached prepared statements.
    pub(crate) statements: StatementCache,

    /// Suppress musq statement and slow query logs throughout sandbox setup and
    /// use.
    log_settings: Option<LogSettings>,
    /// Work from prepared statements on this connection.
    stats: StatementStats,
}

impl Debug for Connection {
    fn fmt(&self, f: &mut Formatter<'_>) -> fmt::Result {
        f.debug_struct("SqliteConnection")
            .field("row_channel_size", &self.row_channel_size)
            .field("cached_statements_size", &self.cached_statements_size())
            .finish()
    }
}

impl Connection {
    /// Load a module record on this connection, or return `None` if the
    /// registry or the module does not exist.
    pub async fn module_record(&self, module_id: &str) -> Result<Option<ModuleRecord>> {
        module_record_on(self, module_id).await
    }

    /// Verify the installed prefix and readable schema version of `M` on
    /// this connection.
    pub async fn verify_module<M: Module>(&self) -> Result<ModuleRecord> {
        verify_module_on::<M>(self).await
    }

    /// Establish a new connection from provided options.
    pub(crate) async fn establish(options: &Musq) -> Result<Self> {
        let params = EstablishParams::from_options(options)?;
        let worker = ConnectionWorker::establish(params).await?;
        Ok(Self {
            sandbox_limits: options.sandbox_limits,
            optimize_on_close: options.optimize_on_close,
            worker,
            row_channel_size: options.row_channel_size,
            default_transaction_behavior: options.default_transaction_behavior,
            work: options.sandbox_work.clone(),
        })
    }

    /// Require a budget before invoking any trusted sandbox callback.
    pub(crate) fn sandbox_work(&self) -> Result<crate::SandboxWork> {
        self.work
            .clone()
            .ok_or_else(|| Error::Configuration("sandbox callback requires a work budget".into()))
    }

    /// Close this connection and shut down its worker thread.
    ///
    /// This consumes the connection so later calls cannot observe a closed
    /// handle. Dropping a connection also shuts the worker down when the
    /// command channel is dropped. Call `close` when you need to wait for
    /// that shutdown and handle errors from `PRAGMA optimize` when
    /// optimize-on-close is enabled.
    ///
    /// The returned future **must** be awaited to ensure the connection is
    /// fully closed.
    pub async fn close(self) -> Result<()> {
        if self.optimize_on_close {
            self.execute(crate::query("PRAGMA optimize;")).await?;
        }
        self.worker.shutdown().await
    }

    /// Begin a new transaction or establish a savepoint within the active
    /// transaction.
    ///
    /// Uses the connection's default [`crate::TransactionBehavior`]. Nested
    /// calls create savepoints.
    pub async fn begin(&mut self) -> Result<Transaction<&mut Self>>
    where
        Self: Sized,
    {
        let behavior = self.default_transaction_behavior;
        Transaction::begin_with(self, behavior).await
    }

    /// Begin a transaction with an explicit start mode.
    ///
    /// Nested calls still create savepoints.
    pub async fn begin_with(
        &mut self,
        behavior: crate::TransactionBehavior,
    ) -> Result<Transaction<&mut Self>>
    where
        Self: Sized,
    {
        Transaction::begin_with(self, behavior).await
    }

    /// Return whether SQLite currently has no explicit transaction open.
    pub async fn is_autocommit(&self) -> Result<bool> {
        self.worker.is_autocommit().await
    }

    /// Return SQLite's transaction lock state for this connection.
    ///
    /// This reports `NONE`, `READ`, or `WRITE` from `sqlite3_txn_state`.
    /// It does not report savepoint nesting. Use [`Self::is_autocommit`]
    /// to see whether an explicit transaction is open.
    pub async fn transaction_state(&self) -> Result<TxnState> {
        self.worker.transaction_state(false).await
    }

    /// Serialize `schema` to a SQLite database image.
    ///
    /// The image is a copy of the named schema, usually `"main"`. SQLite
    /// allocates the buffer; Musq copies it into a `Vec` and frees the
    /// original.
    pub async fn serialize(&self, schema: &str) -> Result<Vec<u8>> {
        let schema = CString::new(schema)
            .map_err(|_| Error::Configuration("serialize schema contains nul bytes".into()))?;
        self.worker.serialize(schema).await
    }

    /// Replace `schema` with a SQLite database image.
    ///
    /// Refuses to run while a transaction is open. Cached statements are
    /// cleared because they bind to the previous schema. WAL-mode images
    /// are rejected. `mode` chooses a read-only load or a resizable buffer.
    /// SQLite takes ownership of a copy allocated with `sqlite3_malloc64`.
    pub async fn deserialize(
        &self,
        schema: &str,
        bytes: Vec<u8>,
        mode: DeserializeMode,
    ) -> Result<()> {
        let schema = CString::new(schema)
            .map_err(|_| Error::Configuration("deserialize schema contains nul bytes".into()))?;
        self.worker.deserialize(schema, bytes, mode).await
    }

    /// Deliver row-change events from `sqlite3_update_hook`.
    ///
    /// Events are sent on an unbounded channel with `try_send` so the SQLite
    /// callback never blocks. If the receiver is gone, the event is counted
    /// by [`Self::dropped_hook_events`]. The callback must not run SQL on this
    /// connection. A hook is per-connection; pooled connections do not share
    /// it.
    pub async fn on_update<F>(&self, callback: F) -> Result<()>
    where
        F: Fn(UpdateEvent) + Send + 'static,
    {
        let (tx, rx) = flume::unbounded();
        self.worker.set_update_hook(tx).await?;
        spawn_hook_listener(rx, callback);
        Ok(())
    }

    /// Deliver a signal after SQLite commits a transaction.
    ///
    /// The hook cannot veto the commit. See [`Self::on_update`] for delivery
    /// and per-connection rules.
    pub async fn on_commit<F>(&self, callback: F) -> Result<()>
    where
        F: Fn() + Send + 'static,
    {
        let (tx, rx) = flume::unbounded();
        self.worker.set_commit_hook(tx).await?;
        spawn_hook_listener(rx, move |()| callback());
        Ok(())
    }

    /// Deliver a signal after SQLite rolls a transaction back.
    ///
    /// See [`Self::on_update`] for delivery and per-connection rules.
    pub async fn on_rollback<F>(&self, callback: F) -> Result<()>
    where
        F: Fn() + Send + 'static,
    {
        let (tx, rx) = flume::unbounded();
        self.worker.set_rollback_hook(tx).await?;
        spawn_hook_listener(rx, move |()| callback());
        Ok(())
    }

    /// Install a per-connection SQLite authorizer callback via
    /// `sqlite3_set_authorizer`.
    ///
    /// SQLite invokes the callback while preparing statements, passing the
    /// [`ActionCode`], two action-specific arguments, the database name, and
    /// the innermost enclosing trigger or view name (if any).
    ///
    /// Installing an authorizer clears this connection's prepared statement
    /// cache so previously prepared statements are re-checked on next use.
    /// Panics inside the callback are caught and treated as
    /// [`AuthResult::Deny`].
    pub async fn set_authorizer<F>(&self, authorizer: F) -> Result<()>
    where
        F: Fn(ActionCode, Option<&str>, Option<&str>, Option<&str>, Option<&str>) -> AuthResult
            + Send
            + 'static,
    {
        self.worker.set_authorizer(Box::new(authorizer)).await
    }

    /// Remove any active SQLite authorizer callback from this connection.
    ///
    /// Clearing the authorizer also clears this connection's prepared statement
    /// cache.
    pub async fn clear_authorizer(&self) -> Result<()> {
        self.worker.clear_authorizer().await
    }

    /// Register a scalar SQL function on this live connection.
    ///
    /// `n_args` is the argument count, or `-1` for a variable-argument
    /// function. Registering a function clears this connection's prepared
    /// statement cache so subsequent prepares resolve the new function.
    pub async fn register_function<F>(
        &self,
        name: &str,
        n_args: i32,
        flags: FunctionFlags,
        func: F,
    ) -> Result<()>
    where
        F: Fn(&[Value]) -> Result<Value> + Send + Sync + 'static,
    {
        let function = Arc::new(
            RegisteredFunction::new(name.to_owned(), n_args, flags, func)
                .with_work(self.work.clone()),
        );
        self.worker.register_function(function).await
    }

    /// Return how many hook events were dropped because the receiver is gone.
    pub fn dropped_hook_events(&self) -> usize {
        self.worker.dropped_hook_events()
    }

    /// Copy this database to `path` with the SQLite backup API.
    ///
    /// The worker opens the destination on its own thread, copies
    /// `pages_per_step` pages per step, and calls `backup_finish` on every
    /// exit path. `pages_per_step` of zero copies all remaining pages in one
    /// step. The destination path must not be the source file.
    pub async fn backup_to_path(
        &self,
        path: impl AsRef<Path>,
        pages_per_step: u32,
    ) -> Result<BackupReport> {
        let path = path.as_ref();
        let dest = path.to_str().ok_or_else(|| {
            io::Error::new(
                io::ErrorKind::InvalidData,
                "filename passed to SQLite must be valid UTF-8",
            )
        })?;
        let dest = CString::new(dest).map_err(|_| {
            io::Error::new(
                io::ErrorKind::InvalidData,
                "filename passed to SQLite must not contain nul bytes",
            )
        })?;
        // SQLite uses a negative count to copy all remaining pages.
        let pages_per_step = if pages_per_step == 0 {
            -1
        } else {
            i32::try_from(pages_per_step).unwrap_or(i32::MAX)
        };
        self.worker
            .backup_to_path(dest, path.to_path_buf(), pages_per_step)
            .await
    }

    /// Interrupt the statement currently running on this connection.
    ///
    /// The in-flight statement fails with `SQLITE_INTERRUPT`. If that
    /// statement was a write inside an explicit transaction, SQLite rolls
    /// the transaction back. The next `commit` or `rollback` then returns
    /// [`Error::TransactionAborted`]. Later statements run normally.
    ///
    /// This method is safe to call from another thread while a query runs.
    /// Use [`Self::interrupt_handle`] when you need to interrupt after this
    /// connection has been moved into `close`.
    pub fn interrupt(&self) {
        self.worker.interrupt();
    }

    /// Return a cloneable handle that can interrupt this connection.
    ///
    /// A call after the worker has closed the database pointer is a no-op.
    pub fn interrupt_handle(&self) -> InterruptHandle {
        self.worker.interrupt_handle()
    }

    /// Return the current cached statement count.
    pub(crate) fn cached_statements_size(&self) -> usize {
        self.worker
            .shared
            .cached_statements_size
            .load(Ordering::Acquire)
    }

    /// Return runtime identity and compile options for this connection.
    pub async fn runtime_info(&self) -> Result<SqliteRuntimeInfo> {
        let version: String = query_scalar("SELECT sqlite_version()")
            .fetch_one(self)
            .await?;
        let source_id: String = query_scalar("SELECT sqlite_source_id()")
            .fetch_one(self)
            .await?;
        let mut compile_options: Vec<String> = query_scalar("PRAGMA compile_options")
            .fetch_all(self)
            .await?;
        compile_options.sort();

        Ok(SqliteRuntimeInfo {
            version,
            version_number: ffi::libversion_number(),
            source_id,
            compile_options,
        })
    }

    /// Run SQLite's full integrity and foreign key checks on this connection.
    /// Use a read transaction to pin both checks and any subsequent application
    /// checks.
    pub async fn verify_archive(&self) -> Result<()> {
        let report = self.integrity_check().await?;
        if !report.is_ok() {
            return Err(Error::ArchiveVerification(format!(
                "integrity_check failed: {}",
                report.messages.join("; ")
            )));
        }
        if let Some(violation) = self.foreign_key_check().await?.first() {
            return Err(Error::ArchiveVerification(format!(
                "foreign_key_check failed: {violation:?}"
            )));
        }
        Ok(())
    }

    /// Run SQLite's full integrity check on this connection.
    pub async fn integrity_check(&self) -> Result<IntegrityReport> {
        self.integrity_report("PRAGMA integrity_check").await
    }

    /// Run SQLite's faster integrity check on this connection.
    pub async fn quick_check(&self) -> Result<IntegrityReport> {
        self.integrity_report("PRAGMA quick_check").await
    }

    /// Return all foreign-key violations visible to this connection.
    pub async fn foreign_key_check(&self) -> Result<Vec<ForeignKeyViolation>> {
        let rows: Vec<(String, Option<i64>, String, i64)> =
            query_as("PRAGMA foreign_key_check").fetch_all(self).await?;
        Ok(rows
            .into_iter()
            .map(
                |(table, row_id, parent, foreign_key_index)| ForeignKeyViolation {
                    table,
                    row_id,
                    parent,
                    foreign_key_index,
                },
            )
            .collect())
    }

    /// Collect each message from one SQLite integrity pragma.
    async fn integrity_report(&self, pragma: &str) -> Result<IntegrityReport> {
        let messages = query_scalar(pragma).fetch_all(self).await?;
        Ok(IntegrityReport { messages })
    }

    /// Return cumulative work for prepared statements executed by this worker.
    ///
    /// Includes setup, failed steps and streams dropped before completion.
    /// Drop or drain the active stream before awaiting this worker command.
    pub async fn statement_stats(&self) -> Result<StatementStats> {
        self.worker.statement_stats().await
    }

    /// Return a per-connection SQLite status counter.
    ///
    /// If `reset_highwater` is true, SQLite resets the high-water mark after
    /// reading it for counters that support reset.
    pub async fn db_status(&self, kind: DbStatusKind, reset_highwater: bool) -> Result<DbStatus> {
        self.worker.db_status(kind, reset_highwater).await
    }

    /// Run a WAL checkpoint or inspect WAL status for an attached database.
    ///
    /// Pass `None` for SQLite's default schema behavior, or `Some("main")` for
    /// the primary database.
    pub async fn wal_checkpoint(
        &self,
        schema: Option<&str>,
        mode: WalCheckpointMode,
    ) -> Result<WalCheckpoint> {
        let schema = schema
            .map(CString::new)
            .transpose()
            .map_err(|_| Error::Configuration("WAL checkpoint schema contains nul bytes".into()))?;

        self.worker.wal_checkpoint(schema, mode).await
    }

    /// Return this connection's configured parser stack depth limit.
    pub async fn parser_depth_limit(&self) -> Result<u32> {
        self.worker.limit(SqliteLimit::ParserDepth).await
    }

    /// Return a per-connection SQLite runtime limit via `sqlite3_limit`.
    pub async fn limit(&self, kind: SqliteLimit) -> Result<u32> {
        self.worker.limit(kind).await
    }

    /// Set a per-connection SQLite runtime limit via `sqlite3_limit` and return
    /// its previous value.
    pub async fn set_limit(&self, kind: SqliteLimit, new_limit: u32) -> Result<u32> {
        let value = i32::try_from(new_limit).map_err(|_| {
            Error::Configuration(format!("limit must fit into i32, got {new_limit}"))
        })?;
        self.worker.set_limit(kind, value).await
    }

    /// Set the latest deadline of each later statement of this connection, or
    /// clear it. A statement ends at the earlier of this deadline and its own
    /// statement timeout. The connection must have a statement timeout.
    pub(crate) async fn set_deadline(&self, deadline: Option<Instant>) -> Result<()> {
        self.worker.set_deadline(deadline).await
    }

    #[cfg(test)]
    pub(crate) async fn clear_cached_statements(&self) -> Result<()> {
        self.worker.clear_cache().await?;
        Ok(())
    }

    /// Execute the function inside a transaction.
    ///
    /// If the function returns an error, the transaction will be rolled back.
    /// If it does not return an error, the transaction will be committed.
    pub async fn transaction<F, R, E>(&mut self, callback: F) -> result::Result<R, E>
    where
        F: AsyncFnOnce(&mut Transaction<&mut Self>) -> result::Result<R, E>,
        Self: Sized,
        E: From<Error>,
    {
        self.begin().await?.run(callback).await
    }

    /// Establish a new database connection with the provided options.
    pub async fn connect_with(options: &Musq) -> Result<Self>
    where
        Self: Sized,
    {
        options.connect().await
    }
    /// Execute a query and stream both rows and results.
    pub(crate) fn fetch_many<'c, 'q: 'c, E>(
        &'c self,
        query: E,
    ) -> BoxStream<'c, Result<Either<QueryResult, Row>>>
    where
        E: Execute + 'q,
    {
        let mut query = query;
        let arguments = query.arguments();
        let sql = query.sql().into();
        drop(query);

        self.fetch_bound(sql, arguments)
    }

    /// Collect bounded rows on the worker. No streamed row crosses the channel.
    pub(crate) async fn bounded(
        &self,
        sql: &str,
        inputs: &SandboxBindings,
        rows: CappedRows,
    ) -> Result<CappedRows> {
        self.worker.bounded(sql, inputs, rows).await
    }

    /// Stream ordinary driver results.
    fn fetch_bound(
        &self,
        sql: String,
        arguments: Option<Arguments>,
    ) -> BoxStream<'_, Result<Either<QueryResult, Row>>> {
        Box::pin(
            self.worker
                .execute(sql, arguments, self.row_channel_size)
                .map_ok(flume::Receiver::into_stream)
                .try_flatten_stream(),
        )
    }

    /// Execute a query and return the first row if present.
    pub(crate) fn fetch_optional<'c, 'q: 'c, E>(
        &'c self,
        query: E,
    ) -> BoxFuture<'c, Result<Option<Row>>>
    where
        E: Execute + 'q,
    {
        let mut query = query;
        let arguments = query.arguments();
        let sql = query.sql().to_string();
        drop(query);

        Box::pin(async move {
            let stream = self.fetch_bound(sql, arguments);

            futures_util::pin_mut!(stream);

            while let Some(res) = stream.try_next().await? {
                if let Either::Right(row) = res {
                    return Ok(Some(row));
                }
            }

            Ok(None)
        })
    }

    /// Compile `sql` to validate it and warm the statement cache.
    ///
    /// This does not execute the statement.
    pub async fn prepare(&self, sql: &str) -> Result<()> {
        self.worker.prepare(sql).await
    }

    /// Compile each statement of `sql` without stepping it, warm the statement
    /// cache, and return the result column names of the first statement and
    /// the statement count.
    pub(crate) async fn prepare_described(&self, sql: &str) -> Result<Prepared> {
        self.worker.prepare_described(sql).await
    }

    /// Execute a query and stream only rows.
    pub(crate) fn fetch<'c, 'q: 'c, E>(&'c self, query: E) -> BoxStream<'c, Result<Row>>
    where
        E: Execute + 'q,
    {
        self.fetch_many(query)
            .try_filter_map(|step| async move {
                Ok(match step {
                    Either::Left(_) => None,
                    Either::Right(row) => Some(row),
                })
            })
            .boxed()
    }

    /// Execute a query and stream only result summaries.
    pub(crate) fn execute_many<'c, 'q: 'c, E>(
        &'c self,
        query: E,
    ) -> BoxStream<'c, Result<QueryResult>>
    where
        E: Execute + 'q,
    {
        self.fetch_many(query)
            .try_filter_map(|step| async move {
                Ok(match step {
                    Either::Left(rows) => Some(rows),
                    Either::Right(_) => None,
                })
            })
            .boxed()
    }

    /// Execute a query and return a combined result summary.
    pub(crate) fn execute<'c, 'q: 'c, E>(&'c self, query: E) -> BoxFuture<'c, Result<QueryResult>>
    where
        E: Execute + 'q,
    {
        self.execute_many(query)
            .try_fold(QueryResult::default(), |mut acc, qr| async move {
                acc.changes += qr.changes;
                acc.stats += qr.stats;
                acc.last_insert_rowid = qr.last_insert_rowid;
                Ok(acc)
            })
            .boxed()
    }

    /// Execute a query and collect all rows.
    pub(crate) fn fetch_all<'c, 'q: 'c, E>(&'c self, query: E) -> BoxFuture<'c, Result<Vec<Row>>>
    where
        E: Execute + 'q,
    {
        self.fetch(query).try_collect().boxed()
    }

    /// Execute a query and return the first row, or fail with `RowNotFound`.
    pub(crate) fn fetch_one<'c, 'q: 'c, E>(&'c self, query: E) -> BoxFuture<'c, Result<Row>>
    where
        E: Execute + 'q,
    {
        self.fetch_optional(query)
            .and_then(|row| match row {
                Some(row) => future::ok(row),
                None => future::err(Error::RowNotFound),
            })
            .boxed()
    }
}

/// Spawn a task that forwards hook events to `callback`, catching panics.
fn spawn_hook_listener<T, F>(rx: flume::Receiver<T>, callback: F)
where
    T: Send + 'static,
    F: Fn(T) + Send + 'static,
{
    tokio::spawn(async move {
        while let Ok(event) = rx.recv_async().await {
            catch_unwind(AssertUnwindSafe(|| {
                callback(event);
            }))
            .ok();
        }
    });
}

impl Drop for ConnectionState {
    fn drop(&mut self) {
        // explicitly drop statements before the connection handle is dropped
        self.statements.clear();
    }
}

#[cfg(test)]
mod tests {
    use std::time::{Duration, Instant};

    use super::{Connection, DeserializeMode};
    use crate::{Error, Musq, error::PrimaryErrCode, query};

    fn assert_send_sync<T: Send + Sync>() {}

    /// The deadline of a connection ends a statement before its own timeout,
    /// and a connection without a statement timeout refuses one.
    #[tokio::test]
    async fn a_deadline_ends_each_later_statement() -> anyhow::Result<()> {
        let count = "WITH RECURSIVE t(x) AS (SELECT 1 UNION ALL SELECT x + 1 FROM t \
                     WHERE x < 10000000) SELECT count(*) FROM t";
        let conn = Connection::connect_with(&Musq::new().statement_timeout(Duration::MAX)).await?;
        conn.set_deadline(Some(Instant::now())).await?;
        let interrupted = query(count).fetch_one(&conn).await.map(|_row| ());
        assert!(
            matches!(&interrupted, Err(Error::Sqlite(error)) if error.primary == PrimaryErrCode::Interrupt),
            "{interrupted:?}"
        );
        conn.set_deadline(None).await?;
        query("SELECT 1").fetch_one(&conn).await?;
        conn.close().await?;

        let conn = Connection::connect_with(&Musq::new()).await?;
        assert!(conn.set_deadline(Some(Instant::now())).await.is_err());
        conn.close().await?;
        Ok(())
    }

    #[test]
    fn connection_is_send_sync() {
        assert_send_sync::<Connection>();
    }

    /// A step that re-prepares a cached statement and gives no row still
    /// changes the column names that a later prepare reports.
    #[tokio::test]
    async fn prepare_reports_the_columns_of_a_reprepared_statement() -> anyhow::Result<()> {
        let conn = Connection::connect_with(&Musq::new()).await?;
        query("CREATE TABLE shape (a INTEGER)")
            .execute(&conn)
            .await?;
        query("SELECT * FROM shape").fetch_all(&conn).await?;
        query("ALTER TABLE shape ADD COLUMN b INTEGER")
            .execute(&conn)
            .await?;
        // The table is empty, so this step re-prepares the statement but
        // builds no row.
        query("SELECT * FROM shape").fetch_all(&conn).await?;
        let prepared = conn.prepare_described("SELECT * FROM shape").await?;
        assert_eq!(prepared.columns, ["a", "b"]);
        conn.close().await?;
        Ok(())
    }

    #[tokio::test]
    async fn deserialize_updates_cached_statements_size() -> anyhow::Result<()> {
        let conn = Connection::connect_with(&Musq::new()).await?;
        query("SELECT 1").fetch_one(&conn).await?;
        assert!(conn.cached_statements_size() > 0);

        let image = conn.serialize("main").await?;
        conn.deserialize("main", image, DeserializeMode::Resizable)
            .await?;
        assert_eq!(conn.cached_statements_size(), 0);
        Ok(())
    }
}
