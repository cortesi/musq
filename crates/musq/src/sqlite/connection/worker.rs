use std::{
    cell::Cell,
    env,
    ffi::{CStr, CString, c_char, c_void},
    io,
    os::raw::c_int,
    path::{Path, PathBuf},
    ptr::{self, NonNull},
    slice,
    sync::{
        Arc, Mutex, PoisonError,
        atomic::{AtomicUsize, Ordering},
    },
    thread::{self, JoinHandle},
    time::{Duration, Instant},
};

use either::Either;
use libsqlite3_sys::{sqlite3, sqlite3_backup};
use tokio::sync::oneshot;

use crate::{
    Arguments, QueryResult, Row, SandboxBindings, StatementStats, UpdateEvent,
    bounded::{CappedRows, ReadMode},
    error::{Error, Result},
    logger::{LogSettings, QueryLogger},
    sqlite::{
        connection::{
            BackupReport, ConnectionState, DbStatus, DbStatusKind, DeserializeMode, SqliteLimit,
            WalCheckpoint, WalCheckpointMode, establish::EstablishParams, execute,
        },
        error::SqliteError,
        ffi,
        function::{RegisteredFunction, register_function},
        hooks as sqlite_hooks,
        statement::{StatementHandle, prepare_oneshot},
        table::{AuthorizedRead, Module as TableModule},
    },
    transaction::{TransactionBehavior, TxnState, begin_sql, commit_sql, rollback_sql},
};

/// Number of VM opcodes between progress-handler callbacks.
const PROGRESS_INTERVAL: i32 = 1000;

// Each SQLite connection has a dedicated thread. It's possible to create a
// worker pool for this, but given typical application usage patterns for
// SQLite, the simplicity of a single-threaded worker is preferred.

/// Background worker thread driving a SQLite connection.
pub struct ConnectionWorker {
    /// Command channel to the worker thread.
    command_tx: flume::Sender<Command>,
    /// Shared cancellation and depth state.
    pub(crate) shared: Arc<WorkerSharedState>,
    /// Join handle for the worker thread.
    join_handle: JoinHandle<()>,
}

/// Shared state between async tasks and the worker thread.
pub struct WorkerSharedState {
    /// Cached statement size tracking.
    pub(crate) cached_statements_size: Arc<AtomicUsize>,
    /// Nested transaction depth maintained by the worker.
    pub(crate) transaction_depth: AtomicUsize,
    /// Live SQLite handle for [`sqlite3_interrupt`], or `None` after close.
    db: Mutex<Option<PublishedDb>>,
    /// Events dropped because a hook receiver is gone.
    pub(crate) dropped_hook_events: Arc<AtomicUsize>,
}

/// Raw SQLite handle published for [`sqlite3_interrupt`].
///
/// The worker stores `Some` after open and `None` before `sqlite3_close`.
/// [`WorkerSharedState::interrupt`] takes the mutex and calls
/// `sqlite3_interrupt` only while the value is `Some`.
#[derive(Clone, Copy)]
struct PublishedDb(NonNull<sqlite3>);

// SAFETY: the pointer is only used to call `sqlite3_interrupt` while the
// publishing mutex is held, and only when the worker has not closed the handle.
unsafe impl Send for PublishedDb {}
unsafe impl Sync for PublishedDb {}

/// Clears the published SQLite pointer before the worker drops the handle.
struct ClearDbOnDrop {
    /// Shared state that publishes the handle.
    shared: Arc<WorkerSharedState>,
}

impl Drop for ClearDbOnDrop {
    fn drop(&mut self) {
        *self
            .shared
            .db
            .lock()
            .unwrap_or_else(PoisonError::into_inner) = None;
    }
}

/// SQLite allocation that is freed with [`ffi::free`].
struct SqliteAlloc(*mut u8);

impl Drop for SqliteAlloc {
    fn drop(&mut self) {
        unsafe { ffi::free(self.0.cast()) }
    }
}

/// Closes a destination SQLite handle opened for backup.
struct DestGuard(*mut sqlite3);

impl Drop for DestGuard {
    fn drop(&mut self) {
        if !self.0.is_null() {
            unsafe { ffi::close(self.0) }.ok();
        }
    }
}

/// Finishes an online backup handle.
struct BackupFinish(*mut sqlite3_backup);

impl Drop for BackupFinish {
    fn drop(&mut self) {
        if !self.0.is_null() {
            unsafe { ffi::backup_finish(self.0) };
            self.0 = ptr::null_mut();
        }
    }
}

/// A cloneable handle that interrupts a running statement.
///
/// Call [`interrupt`](Self::interrupt) from another task while a query runs
/// on the connection. A call after the connection has closed is a no-op.
#[derive(Clone)]
pub struct InterruptHandle {
    /// Shared worker state that publishes the SQLite handle.
    shared: Arc<WorkerSharedState>,
}

impl InterruptHandle {
    /// Interrupt the statement currently running on the connection.
    ///
    /// The in-flight statement fails with `SQLITE_INTERRUPT`. If that
    /// statement was a write inside an explicit transaction, SQLite rolls
    /// the transaction back. The next `commit` or `rollback` then returns
    /// [`Error::TransactionAborted`]. Later statements run normally.
    pub fn interrupt(&self) {
        self.shared.interrupt();
    }
}

impl WorkerSharedState {
    /// Interrupt the published handle, if the worker has not closed it.
    fn interrupt(&self) {
        let db = self.db.lock().unwrap_or_else(PoisonError::into_inner);
        if let Some(handle) = *db {
            // SAFETY: the mutex is held and the pointer is `Some`, so the
            // worker has not closed this connection.
            unsafe { ffi::interrupt(handle.0.as_ptr()) }
        }
    }
}

/// Per-statement deadline enforced by [`sqlite3_progress_handler`].
struct StatementTimeout {
    /// Maximum time a statement may run.
    duration: Duration,
    /// Shared work budget on a sandbox worker.
    work: Option<crate::SandboxWork>,
    /// The latest deadline of each statement: the deadline of the operation
    /// that the statements serve, when the connection has one.
    limit: Cell<Option<Instant>>,
    /// Deadline for the statement that is currently running.
    deadline: Cell<Option<Instant>>,
}

/// Clears the progress-handler deadline when a command finishes.
struct TimeoutGuard<'a> {
    /// Timeout state that owns the deadline cell.
    timeout: &'a StatementTimeout,
}

impl Drop for TimeoutGuard<'_> {
    fn drop(&mut self) {
        self.timeout.deadline.set(None);
    }
}

/// Arm the progress-handler deadline for one command.
fn arm_timeout(timeout: Option<&StatementTimeout>) -> Option<TimeoutGuard<'_>> {
    let timeout = timeout?;
    // A timeout that ends after the last `Instant` sets no deadline of its
    // own.
    let own = Instant::now().checked_add(timeout.duration);
    let deadline = match (own, timeout.limit.get()) {
        (Some(own), Some(limit)) => Some(own.min(limit)),
        (own, limit) => own.or(limit),
    };
    timeout.deadline.set(deadline);
    Some(TimeoutGuard { timeout })
}

/// SQLite progress-handler callback. Returns non-zero when the deadline has
/// passed.
unsafe extern "C" fn progress_callback(p_arg: *mut c_void) -> c_int {
    // SAFETY: the worker registers its boxed timeout and drops the
    // connection before dropping that box.
    let timeout = unsafe { &*p_arg.cast::<StatementTimeout>() };
    if let Some(work) = &timeout.work {
        return c_int::from(work.progress());
    }
    c_int::from(matches!(timeout.deadline.get(), Some(deadline) if Instant::now() >= deadline))
}

/// Per-connection delta-based WAL auto-checkpoint state driven by
/// `sqlite3_wal_hook`.
///
/// SQLite's built-in `sqlite3WalDefaultHook` triggers a synchronous passive
/// checkpoint on every commit once total WAL frames reach the threshold, which
/// causes repeated `fsync` stalls whenever a concurrent reader pins the WAL.
/// This tracker instead triggers a passive checkpoint only after at least
/// `threshold_pages` *new* WAL frames have accumulated since the last attempt.
struct WalDeltaCheckpoint {
    /// Minimum newly appended WAL frames between passive checkpoint attempts.
    threshold_pages: u32,
    /// Latest WAL frame count reported by `sqlite3_wal_hook`.
    pending_frames: Cell<Option<u32>>,
    /// WAL frame watermark at the previous checkpoint attempt.
    last_attempt_frames: Cell<u32>,
    /// Number of passive checkpoint attempts executed by this tracker.
    #[cfg(test)]
    attempts: Cell<u32>,
}

/// SQLite `sqlite3_wal_hook` callback that records the current WAL frame count
/// without performing I/O inside `COMMIT`.
unsafe extern "C" fn wal_delta_hook(
    p_arg: *mut c_void,
    _db: *mut libsqlite3_sys::sqlite3,
    _schema: *const c_char,
    n_frames: c_int,
) -> c_int {
    // SAFETY: the worker registers its boxed tracker and closes the connection
    // before dropping that box.
    let state = unsafe { &*p_arg.cast::<WalDeltaCheckpoint>() };
    if let Ok(frames) = u32::try_from(n_frames)
        && frames > 0
    {
        state.pending_frames.set(Some(frames));
    }
    libsqlite3_sys::SQLITE_OK
}

/// What SQLite compiled from one SQL text.
#[derive(Debug)]
pub struct Prepared {
    /// Result column names of the first statement.
    pub columns: Vec<String>,
    /// Number of statements that SQLite found in the text.
    pub statements: usize,
}

/// Commands sent to the worker thread.
enum Command {
    /// Prepare each statement of a text and describe the result.
    Prepare {
        /// SQL text to prepare.
        query: Box<str>,
        /// Response channel.
        tx: oneshot::Sender<Result<Prepared>>,
    },
    /// Return a bounded prefix through a one-shot channel.
    Bounded {
        /// Already authorized SQL.
        query: Box<str>,
        /// Exact statement inputs.
        inputs: SandboxBindings,
        /// Accumulator and native reservations from the preceding file.
        rows: Box<CappedRows>,
        /// One result or one error.
        tx: oneshot::Sender<Result<Box<CappedRows>>>,
    },
    /// Execute a statement and stream results.
    Execute {
        /// SQL text to execute.
        query: Box<str>,
        /// Argument resolution and inputs.
        arguments: Option<Arguments>,
        /// Result channel.
        tx: flume::Sender<Result<Either<QueryResult, Row>>>,
    },
    /// Begin a transaction.
    Begin {
        /// Start mode for a top-level transaction.
        behavior: TransactionBehavior,
        /// Response channel.
        tx: rendezvous_oneshot::Sender<Result<()>>,
    },
    /// Report whether SQLite is in autocommit mode.
    IsAutocommit {
        /// Response channel.
        tx: oneshot::Sender<Result<bool>>,
    },
    /// Report the SQLite transaction lock state.
    TransactionState {
        /// Inspect main alone even when TEMP holds writes.
        main: bool,
        /// Response channel.
        tx: oneshot::Sender<Result<TxnState>>,
    },
    /// Serialize a schema to a byte image.
    Serialize {
        /// Schema name, such as `main`.
        schema: CString,
        /// Response channel.
        tx: oneshot::Sender<Result<Vec<u8>>>,
    },
    /// Copy the source database to a destination file.
    BackupToPath {
        /// Destination file as a C string.
        dest: CString,
        /// Destination path for same-file comparison.
        dest_path: PathBuf,
        /// Pages to copy per `sqlite3_backup_step`. Zero copies all remaining.
        pages_per_step: i32,
        /// Response channel.
        tx: oneshot::Sender<Result<BackupReport>>,
    },
    /// Replace a schema from a byte image.
    Deserialize {
        /// Schema name, such as `main`.
        schema: CString,
        /// Database image.
        bytes: Vec<u8>,
        /// How SQLite should treat the buffer.
        mode: DeserializeMode,
        /// Response channel.
        tx: oneshot::Sender<Result<()>>,
    },
    /// Install an update hook delivery channel.
    SetUpdateHook {
        /// Event channel.
        events: flume::Sender<UpdateEvent>,
        /// Response channel.
        tx: oneshot::Sender<Result<()>>,
    },
    /// Install a commit-hook delivery channel.
    SetCommitHook {
        /// Signal channel.
        events: flume::Sender<()>,
        /// Response channel.
        tx: oneshot::Sender<Result<()>>,
    },
    /// Install a rollback-hook delivery channel.
    SetRollbackHook {
        /// Signal channel.
        events: flume::Sender<()>,
        /// Response channel.
        tx: oneshot::Sender<Result<()>>,
    },
    /// Install an authorizer callback on the SQLite connection.
    SetAuthorizer {
        /// Authorizer predicate.
        callback: sqlite_hooks::AuthorizerFn,
        /// Response channel.
        tx: oneshot::Sender<Result<()>>,
    },
    /// Remove any active authorizer callback from the SQLite connection.
    ClearAuthorizer {
        /// Response channel.
        tx: oneshot::Sender<Result<()>>,
    },
    /// Install an eponymous table on this worker.
    Table {
        /// Trusted module and operation budget.
        module: TableModule,
        /// Response channel.
        tx: oneshot::Sender<Result<()>>,
    },
    /// Register a scalar function on the SQLite connection.
    RegisterFunction {
        /// Function descriptor to register.
        function: Arc<RegisteredFunction>,
        /// Response channel.
        tx: oneshot::Sender<Result<()>>,
    },
    /// Commit a transaction.
    Commit {
        /// Response channel.
        tx: rendezvous_oneshot::Sender<Result<()>>,
    },
    /// Roll back a transaction.
    Rollback {
        /// Optional response channel.
        tx: Option<rendezvous_oneshot::Sender<Result<()>>>,
    },
    /// Return totals after processing all earlier executions.
    StatementStats(oneshot::Sender<StatementStats>),
    /// Return a database status counter.
    DbStatus {
        /// Status counter kind.
        kind: DbStatusKind,
        /// Whether SQLite should reset the high-water mark after reading it.
        reset_highwater: bool,
        /// Response channel.
        tx: oneshot::Sender<Result<DbStatus>>,
    },
    /// Run a WAL checkpoint operation.
    WalCheckpoint {
        /// Optional attached database schema name.
        schema: Option<CString>,
        /// Checkpoint mode.
        mode: WalCheckpointMode,
        /// Response channel.
        tx: oneshot::Sender<Result<WalCheckpoint>>,
    },
    /// Install a delta-based `sqlite3_wal_hook` checkpoint tracker.
    InstallWalDeltaCheckpoint {
        /// Minimum new WAL frames between passive checkpoint attempts.
        threshold_pages: u32,
        /// Response channel.
        tx: oneshot::Sender<Result<()>>,
    },
    /// Read a per-connection SQLite runtime limit.
    GetLimit {
        /// Limit category.
        kind: SqliteLimit,
        /// Response channel.
        tx: oneshot::Sender<Result<u32>>,
    },
    /// Set the latest deadline of each later statement, or clear it.
    SetDeadline {
        /// The deadline.
        deadline: Option<Instant>,
        /// Response channel.
        tx: oneshot::Sender<Result<()>>,
    },
    /// Set a per-connection SQLite runtime limit and return the previous value.
    SetLimit {
        /// Limit category.
        kind: SqliteLimit,
        /// New limit value.
        value: i32,
        /// Response channel.
        tx: oneshot::Sender<Result<u32>>,
    },

    #[cfg(test)]
    /// Clear cached statements (tests only).
    ClearCache {
        /// Response channel.
        tx: oneshot::Sender<()>,
    },

    /// Retain only sandbox modules after the schema inventory.
    RestrictModules {
        /// Validated host modules or FTS5 for a private search.
        modules: Vec<CString>,
        /// Response channel.
        tx: oneshot::Sender<Result<()>>,
    },
    /// Run a synchronous trusted closure directly on the worker thread.
    Batch {
        /// Closure receiving `&mut WorkerSession` and sending its result back.
        task: Box<dyn FnOnce(&mut WorkerSession) + Send>,
    },
    /// Shut down the worker thread.
    Shutdown {
        /// Response channel.
        tx: oneshot::Sender<Result<()>>,
    },
}

/// Per-connection state owned by the worker thread.
///
/// Fields drop in declaration order. `_clear_db` must come first so the
/// published interrupt pointer is cleared before `conn` closes the handle.
pub struct WorkerSession {
    /// Clears the published handle on every worker exit path.
    _clear_db: ClearDbOnDrop,
    /// SQLite connection owned by this worker.
    conn: ConnectionState,
    /// Shared interrupt and depth state.
    shared: Arc<WorkerSharedState>,
    /// Optional per-statement timeout.
    timeout: Option<Box<StatementTimeout>>,
    /// Optional delta-based WAL checkpoint tracker (must drop after `conn`).
    wal_delta: Option<Box<WalDeltaCheckpoint>>,
    /// Skip the next drop-triggered rollback after a lost commit or rollback
    /// ack.
    ignore_next_start_rollback: bool,
    /// Set when SQLite has rolled back an explicit transaction.
    transaction_aborted: bool,
    /// Raw userdata pointer for the active `sqlite3_set_authorizer` callback.
    authorizer: Option<*mut c_void>,
}

impl WorkerSession {
    /// Open SQLite, publish the interrupt handle, and report the command
    /// channel.
    fn start(
        params: &EstablishParams,
        command_tx: flume::Sender<Command>,
        establish_tx: oneshot::Sender<Result<(flume::Sender<Command>, Arc<WorkerSharedState>)>>,
    ) -> Option<Self> {
        let session = match Self::open(params) {
            Ok(conn) => conn,
            Err(e) => {
                establish_tx.send(Err(e)).ok();
                return None;
            }
        };

        establish_tx
            .send(Ok((command_tx, Arc::clone(&session.shared))))
            .ok()?;
        Some(session)
    }

    /// Synchronously probe trusted DDL in a private, empty database. No
    /// connection, file, or worker thread survives the probe.
    pub(crate) fn temporary() -> Result<Self> {
        let options = crate::Musq::new().defensive(true).trusted_schema(false);
        Self::open(&EstablishParams::from_options(&options)?)
    }

    /// Construct the session before publishing it to a client.
    fn open(params: &EstablishParams) -> Result<Self> {
        let conn = params.establish()?;
        let timeout = params
            .statement_timeout
            .or_else(|| params.sandbox_work.as_ref().map(|_| Duration::MAX))
            .map(|duration| {
                Box::new(StatementTimeout {
                    duration,
                    work: params.sandbox_work.clone(),
                    limit: Cell::new(None),
                    deadline: Cell::new(None),
                })
            });
        if let Some(timeout) = timeout.as_ref() {
            // SAFETY: the handle is live and `timeout` lives until this
            // worker returns, after which the connection is closed.
            unsafe {
                ffi::progress_handler(
                    conn.handle.as_ptr(),
                    // A longer interval misses short prepares and statements.
                    if timeout.work.is_some() {
                        1
                    } else {
                        PROGRESS_INTERVAL
                    },
                    Some(progress_callback),
                    ptr::from_ref(timeout.as_ref()).cast::<c_void>().cast_mut(),
                );
            }
        }

        let shared = Arc::new(WorkerSharedState {
            cached_statements_size: Arc::clone(&conn.statements.size),
            transaction_depth: AtomicUsize::new(0),
            db: Mutex::new(None),
            dropped_hook_events: Arc::new(AtomicUsize::new(0)),
        });
        let clear_db = ClearDbOnDrop {
            shared: Arc::clone(&shared),
        };
        {
            let mut db = shared.db.lock().unwrap_or_else(PoisonError::into_inner);
            *db = Some(PublishedDb(conn.handle.as_non_null()));
        }

        // Use the session's drop order even if the waiter disappeared.
        // SQLite must close before the progress callback storage is freed.
        Ok(Self {
            _clear_db: clear_db,
            conn,
            shared,
            timeout,
            wal_delta: None,
            ignore_next_start_rollback: false,
            transaction_aborted: false,
            authorizer: None,
        })
    }

    /// Register one module after releasing statements that may refer to it.
    fn register_table_module(&mut self, module: TableModule, tx: oneshot::Sender<Result<()>>) {
        self.clear_statements();
        // SAFETY: This worker owns the connection until close.
        tx.send(unsafe { module.register(self.conn.handle.as_ptr()) })
            .ok();
    }

    /// Remove modules that the selection does not use.
    fn retain_modules(&mut self, modules: &[CString], tx: oneshot::Sender<Result<()>>) {
        self.clear_statements();
        let db = self.conn.handle.as_ptr();
        // SAFETY: Only this worker uses the live database handle.
        tx.send(unsafe { ffi::restrict_modules(db, modules) }.map_err(Error::from))
            .ok();
    }

    /// Handle one command. Returns `true` when the worker should stop.
    fn handle(&mut self, cmd: Command) -> bool {
        match cmd {
            Command::Prepare { query, tx } => self.prepare(&query, tx),
            Command::Bounded {
                query,
                inputs,
                mut rows,
                tx,
            } => {
                let result = self.bounded(&query, &inputs, &mut rows);
                tx.send(result.map(|()| rows)).ok();
            }
            Command::Execute {
                query,
                arguments,
                tx,
            } => self.execute(&query, arguments, &tx),
            Command::Begin { behavior, tx } => return self.begin(behavior, tx),
            Command::IsAutocommit { tx } => {
                tx.send(Ok(unsafe {
                    ffi::get_autocommit(self.conn.handle.as_ptr())
                }))
                .ok();
            }
            Command::TransactionState { main, tx } => {
                tx.send(txn_state(&self.conn, main)).ok();
            }
            Command::Serialize { schema, tx } => {
                tx.send(serialize_schema(&self.conn, &schema)).ok();
            }
            Command::Deserialize {
                schema,
                bytes,
                mode,
                tx,
            } => {
                let res = deserialize_schema(&mut self.conn, &schema, &bytes, mode);
                tx.send(res).ok();
            }
            Command::BackupToPath {
                dest,
                dest_path,
                pages_per_step,
                tx,
            } => self.run_backup(&dest, &dest_path, pages_per_step, tx),
            Command::SetUpdateHook { events, tx } => self.install_update_hook(events, tx),
            Command::SetCommitHook { events, tx } => self.install_commit_hook(events, tx),
            Command::SetRollbackHook { events, tx } => self.install_rollback_hook(events, tx),
            Command::SetAuthorizer { callback, tx } => self.install_authorizer(callback, tx),
            Command::ClearAuthorizer { tx } => self.clear_authorizer(tx),
            Command::Table { module, tx } => self.register_table_module(module, tx),
            Command::RegisterFunction { function, tx } => self.register_function(&function, tx),
            Command::Commit { tx } => self.commit(tx),
            Command::Rollback { tx } => self.rollback(tx),
            Command::StatementStats(tx) => {
                tx.send(self.conn.stats).ok();
            }
            Command::DbStatus {
                kind,
                reset_highwater,
                tx,
            } => {
                tx.send(db_status(&self.conn, kind, reset_highwater)).ok();
            }
            Command::WalCheckpoint { schema, mode, tx } => {
                self.run_wal_checkpoint(schema.as_ref(), mode, tx);
            }
            Command::InstallWalDeltaCheckpoint {
                threshold_pages,
                tx,
            } => {
                self.install_wal_delta_checkpoint(threshold_pages, tx);
            }
            Command::GetLimit { kind, tx } => {
                tx.send(get_limit(&self.conn, kind)).ok();
            }
            Command::SetLimit { kind, value, tx } => {
                tx.send(set_limit(&self.conn, kind, value)).ok();
            }
            Command::SetDeadline { deadline, tx } => {
                tx.send(self.set_deadline(deadline)).ok();
            }
            #[cfg(test)]
            Command::ClearCache { tx } => {
                self.clear_statements();
                tx.send(()).ok();
            }
            Command::RestrictModules { modules, tx } => self.retain_modules(&modules, tx),
            Command::Batch { task } => task(self),
            Command::Shutdown { tx } => {
                self.shutdown(tx);
                return true;
            }
        }
        false
    }

    /// Back up an attached schema to `dest_path` and report progress on `tx`.
    fn run_backup(
        &self,
        dest: &CString,
        dest_path: &Path,
        pages_per_step: i32,
        tx: oneshot::Sender<Result<BackupReport>>,
    ) {
        tx.send(backup_to_path(&self.conn, dest, dest_path, pages_per_step))
            .ok();
    }

    /// Install the delta-based `sqlite3_wal_hook` after `PRAGMA` setup.
    fn install_wal_delta_checkpoint(
        &mut self,
        threshold_pages: u32,
        tx: oneshot::Sender<Result<()>>,
    ) {
        let tracker = Box::new(WalDeltaCheckpoint {
            threshold_pages,
            pending_frames: Cell::new(None),
            last_attempt_frames: Cell::new(0),
            #[cfg(test)]
            attempts: Cell::new(0),
        });
        let ptr = ptr::from_ref(tracker.as_ref()).cast::<c_void>().cast_mut();
        // Store the box before registering so `self.conn` always closes before
        // `self.wal_delta` drops.
        self.wal_delta = Some(tracker);
        // SAFETY: `self.conn` is live and `self.wal_delta` drops after `conn`.
        unsafe {
            ffi::wal_hook(self.conn.handle.as_ptr(), Some(wal_delta_hook), ptr);
        }
        tx.send(Ok(())).ok();
    }

    /// Run a passive WAL checkpoint when at least `threshold_pages` new WAL
    /// frames have accumulated since the previous checkpoint attempt.
    fn maybe_delta_wal_checkpoint(&self) {
        let Some(tracker) = self.wal_delta.as_deref() else {
            return;
        };
        if self.conn.transaction_depth != 0 {
            return;
        }
        let Some(wal_frames) = tracker.pending_frames.take() else {
            return;
        };
        let last = tracker.last_attempt_frames.get();
        let baseline = if wal_frames < last {
            tracker.last_attempt_frames.set(0);
            0
        } else {
            last
        };
        if wal_frames.saturating_sub(baseline) < tracker.threshold_pages {
            return;
        }
        let _logger = self
            .conn
            .log_settings
            .filter(LogSettings::is_enabled)
            .map(|settings| {
                QueryLogger::new(wal_checkpoint_log_sql(WalCheckpointMode::Passive), settings)
            });
        #[cfg(test)]
        tracker.attempts.set(tracker.attempts.get() + 1);
        match wal_checkpoint(&self.conn, None, WalCheckpointMode::Passive) {
            Ok(ckpt) => record_checkpoint_watermark(tracker, ckpt, wal_frames),
            Err(_) => tracker.last_attempt_frames.set(wal_frames),
        }
    }

    /// Run a WAL checkpoint under the active statement timeout and query
    /// logger, then reply on `tx`.
    fn run_wal_checkpoint(
        &self,
        schema: Option<&CString>,
        mode: WalCheckpointMode,
        tx: oneshot::Sender<Result<WalCheckpoint>>,
    ) {
        let _timeout = arm_timeout(self.timeout.as_deref());
        let res = {
            let _logger = self
                .conn
                .log_settings
                .filter(LogSettings::is_enabled)
                .map(|settings| QueryLogger::new(wal_checkpoint_log_sql(mode), settings));
            wal_checkpoint(&self.conn, schema, mode)
        };
        if let (Ok(ckpt), Some(tracker)) = (&res, self.wal_delta.as_deref()) {
            tracker.pending_frames.set(None);
            record_checkpoint_watermark(tracker, *ckpt, tracker.last_attempt_frames.get());
        }
        tx.send(res).ok();
    }

    /// Limit subsequent statements on this connection.
    fn set_deadline(&self, deadline: Option<Instant>) -> Result<()> {
        let timeout = self.timeout.as_deref().ok_or_else(|| {
            Error::Configuration(
                "a deadline needs a connection with a statement timeout".to_owned(),
            )
        })?;
        timeout.limit.set(deadline);
        Ok(())
    }

    /// Compile `query`, warm the statement cache, and return its result
    /// column names.
    fn prepare(&mut self, query: &str, tx: oneshot::Sender<Result<Prepared>>) {
        let _timeout = arm_timeout(self.timeout.as_deref());
        let res = prepare(&mut self.conn, query);
        reconcile_transaction_depth(&mut self.conn, &self.shared, &mut self.transaction_aborted);
        tx.send(res).ok();
    }

    /// Step the authorized statement and reset all bindings before replying.
    pub(crate) fn bounded(
        &mut self,
        query: &str,
        inputs: &SandboxBindings,
        rows: &mut CappedRows,
    ) -> Result<()> {
        let _timeout = arm_timeout(self.timeout.as_deref());
        let mut logger = self
            .conn
            .log_settings
            .filter(LogSettings::is_enabled)
            .map(|settings| QueryLogger::new(query, settings));
        let prev_rows = rows.row_count();
        let statement = self.conn.statements.get(query)?;
        let result = statement
            .prepare_next(&self.conn.handle, true)
            .and_then(|current| {
                let current =
                    current.ok_or_else(|| Error::Protocol("empty authorized statement".into()))?;
                // The sandbox installs its run policy before this command.
                // Private FTS queries also use bounded reads without a policy.
                let _access = self.authorizer.is_some().then(AuthorizedRead::enter);
                let result = rows.read(current, inputs);
                let stats = current.handle.take_stats();
                self.conn.stats += stats;
                if let Some(logger) = &mut logger {
                    logger.inc_rows_returned_by(rows.row_count().saturating_sub(prev_rows));
                    logger.add_stats(stats);
                }
                rows.add_stats(self.conn.stats);
                result
            });
        let result = result.and(statement.reset());
        if rows.mode == ReadMode::Explain {
            // Reset preserves the plan mode, including on an early exit.
            self.conn.statements.clear();
        }
        reconcile_transaction_depth(&mut self.conn, &self.shared, &mut self.transaction_aborted);
        result
    }

    /// Execute `query` and stream rows until completion, interrupt, or cancel.
    fn execute(
        &mut self,
        query: &str,
        arguments: Option<Arguments>,
        tx: &flume::Sender<Result<Either<QueryResult, Row>>>,
    ) {
        let _timeout = arm_timeout(self.timeout.as_deref());
        stream_rows(&mut self.conn, query, arguments, tx);
        reconcile_transaction_depth(&mut self.conn, &self.shared, &mut self.transaction_aborted);
        self.maybe_delta_wal_checkpoint();
    }

    /// Begin a transaction or savepoint. Returns `true` if the worker should
    /// stop.
    fn begin(
        &mut self,
        behavior: TransactionBehavior,
        tx: rendezvous_oneshot::Sender<Result<()>>,
    ) -> bool {
        self.transaction_aborted = false;
        let _timeout = arm_timeout(self.timeout.as_deref());
        let depth = self.conn.transaction_depth;
        let sql = begin_sql(depth, behavior);
        let res = {
            let _logger = self
                .conn
                .log_settings
                .filter(LogSettings::is_enabled)
                .map(|settings| QueryLogger::new(&sql, settings));
            self.conn.handle.exec(&sql)
        }
        .map(|_| {
            set_transaction_depth(&mut self.conn, &self.shared, depth + 1);
        });
        reconcile_transaction_depth(&mut self.conn, &self.shared, &mut self.transaction_aborted);
        let res_ok = res.is_ok();

        if tx.blocking_send(res).is_err() && res_ok {
            let depth = self.conn.transaction_depth;
            if let Err(error) = self.conn.handle.exec(rollback_sql(depth)).map(|_| {
                set_transaction_depth(&mut self.conn, &self.shared, depth - 1);
            }) {
                tracing::error!(codes = ?error.as_sqlite().map(SqliteError::codes), "failed to rollback cancelled transaction");
                return true;
            }
        }
        false
    }

    /// Commit the current transaction or savepoint.
    fn commit(&mut self, tx: rendezvous_oneshot::Sender<Result<()>>) {
        if self.transaction_aborted {
            tx.blocking_send(Err(Error::TransactionAborted)).ok();
            return;
        }

        debug_assert_depth_matches_autocommit(&self.conn);
        let _timeout = arm_timeout(self.timeout.as_deref());
        let depth = self.conn.transaction_depth;
        let res = if depth > 0 {
            let sql = commit_sql(depth);
            let exec_res = {
                let _logger = self
                    .conn
                    .log_settings
                    .filter(LogSettings::is_enabled)
                    .map(|settings| QueryLogger::new(&sql, settings));
                self.conn.handle.exec(&sql)
            };
            exec_res.map(|_| {
                set_transaction_depth(&mut self.conn, &self.shared, depth - 1);
            })
        } else {
            Ok(())
        };
        if res.is_err() {
            reconcile_transaction_depth(
                &mut self.conn,
                &self.shared,
                &mut self.transaction_aborted,
            );
        } else {
            debug_assert_depth_matches_autocommit(&self.conn);
            if depth == 1 {
                self.maybe_delta_wal_checkpoint();
            }
        }
        let res_ok = res.is_ok();
        if tx.blocking_send(res).is_err() && res_ok {
            self.ignore_next_start_rollback = true;
        }
    }

    /// Roll back the current transaction or savepoint.
    fn rollback(&mut self, tx: Option<rendezvous_oneshot::Sender<Result<()>>>) {
        if self.ignore_next_start_rollback && tx.is_none() {
            self.ignore_next_start_rollback = false;
            return;
        }

        if self.transaction_aborted {
            if let Some(tx) = tx {
                tx.blocking_send(Err(Error::TransactionAborted)).ok();
            }
            return;
        }

        debug_assert_depth_matches_autocommit(&self.conn);
        let _timeout = arm_timeout(self.timeout.as_deref());
        let depth = self.conn.transaction_depth;
        let res = if depth > 0 {
            let sql = rollback_sql(depth);
            let exec_res = {
                let _logger = self
                    .conn
                    .log_settings
                    .filter(LogSettings::is_enabled)
                    .map(|settings| QueryLogger::new(&sql, settings));
                self.conn.handle.exec(&sql)
            };
            exec_res.map(|_| {
                set_transaction_depth(&mut self.conn, &self.shared, depth - 1);
            })
        } else {
            Ok(())
        };
        if res.is_err() {
            reconcile_transaction_depth(
                &mut self.conn,
                &self.shared,
                &mut self.transaction_aborted,
            );
        } else {
            debug_assert_depth_matches_autocommit(&self.conn);
        }
        let res_ok = res.is_ok();
        if let Some(tx) = tx
            && tx.blocking_send(res).is_err()
            && res_ok
        {
            self.ignore_next_start_rollback = true;
        }
    }

    /// Install an update hook that `try_send`s events.
    fn install_update_hook(
        &self,
        events: flume::Sender<UpdateEvent>,
        tx: oneshot::Sender<Result<()>>,
    ) {
        let db = self.conn.handle.as_ptr();
        let state =
            sqlite_hooks::HookState::new(events, Arc::clone(&self.shared.dropped_hook_events));
        // SAFETY: the worker owns a live SQLite connection handle.
        unsafe {
            let prev = sqlite_hooks::set_update_hook(db, state);
            sqlite_hooks::drop_hook::<UpdateEvent>(prev);
        }
        tx.send(Ok(())).ok();
    }

    /// Install a commit hook that `try_send`s a unit signal.
    fn install_commit_hook(&self, events: flume::Sender<()>, tx: oneshot::Sender<Result<()>>) {
        let db = self.conn.handle.as_ptr();
        let state =
            sqlite_hooks::HookState::new(events, Arc::clone(&self.shared.dropped_hook_events));
        // SAFETY: the worker owns a live SQLite connection handle.
        unsafe {
            let prev = sqlite_hooks::set_commit_hook(db, state);
            sqlite_hooks::drop_hook::<()>(prev);
        }
        tx.send(Ok(())).ok();
    }

    /// Install a rollback hook that `try_send`s a unit signal.
    fn install_rollback_hook(&self, events: flume::Sender<()>, tx: oneshot::Sender<Result<()>>) {
        let db = self.conn.handle.as_ptr();
        let state =
            sqlite_hooks::HookState::new(events, Arc::clone(&self.shared.dropped_hook_events));
        // SAFETY: the worker owns a live SQLite connection handle.
        unsafe {
            let prev = sqlite_hooks::set_rollback_hook(db, state);
            sqlite_hooks::drop_hook::<()>(prev);
        }
        tx.send(Ok(())).ok();
    }

    /// Install an authorizer callback and clear cached statements so all future
    /// prepares are checked by the new authorizer.
    fn install_authorizer(
        &mut self,
        callback: sqlite_hooks::AuthorizerFn,
        tx: oneshot::Sender<Result<()>>,
    ) {
        let db = self.conn.handle.as_ptr();
        let state = sqlite_hooks::AuthorizerState::new(callback);
        // SAFETY: the worker owns a live SQLite connection handle.
        let res = unsafe { sqlite_hooks::set_authorizer(db, state) }.map(|ptr| {
            if let Some(prev) = self.authorizer.replace(ptr) {
                // SAFETY: `prev` was replaced in SQLite and is no longer
                // referenced.
                unsafe { sqlite_hooks::drop_authorizer(prev) };
            }
            self.clear_statements();
        });
        tx.send(res.map_err(Error::from)).ok();
    }

    /// Remove the active authorizer callback and clear cached statements.
    fn clear_authorizer(&mut self, tx: oneshot::Sender<Result<()>>) {
        let db = self.conn.handle.as_ptr();
        // SAFETY: the worker owns a live SQLite connection handle.
        let res = unsafe { sqlite_hooks::clear_authorizer(db) }.map(|()| {
            if let Some(prev) = self.authorizer.take() {
                // SAFETY: SQLite authorizer has been cleared so `prev` is no
                // longer referenced.
                unsafe { sqlite_hooks::drop_authorizer(prev) };
            }
            self.clear_statements();
        });
        tx.send(res.map_err(Error::from)).ok();
    }

    /// Register a scalar function on this connection and clear cached
    /// statements so future prepares resolve the new function.
    fn register_function(
        &mut self,
        function: &RegisteredFunction,
        tx: oneshot::Sender<Result<()>>,
    ) {
        let db = self.conn.handle.as_ptr();
        // SAFETY: the worker owns a live SQLite connection handle.
        let res = unsafe { register_function(db, function) }.inspect(|()| {
            self.clear_statements();
        });
        tx.send(res).ok();
    }

    /// Clear cached statements and publish the new cache size.
    fn clear_statements(&mut self) {
        self.conn.statements.clear();
    }

    /// Remove SQLite hooks and free their userdata.
    fn clear_hooks(&mut self) {
        let db = self.conn.handle.as_ptr();
        // SAFETY: the worker owns a live SQLite connection handle.
        unsafe {
            sqlite_hooks::drop_hook::<UpdateEvent>(sqlite_hooks::clear_update_hook(db));
            sqlite_hooks::drop_hook::<()>(sqlite_hooks::clear_commit_hook(db));
            sqlite_hooks::drop_hook::<()>(sqlite_hooks::clear_rollback_hook(db));
            if let Some(prev) = self.authorizer.take() {
                sqlite_hooks::clear_authorizer(db).ok();
                sqlite_hooks::drop_authorizer(prev);
            }
        }
    }

    /// Close the SQLite handle after clearing the published interrupt pointer.
    fn shutdown(&mut self, tx: oneshot::Sender<Result<()>>) {
        self.clear_hooks();
        self.conn.statements.clear();
        *self
            .shared
            .db
            .lock()
            .unwrap_or_else(PoisonError::into_inner) = None;
        let res = self.conn.handle.close();
        tx.send(res).ok();
    }

    /// Execute one or more SQL statements synchronously without touching the
    /// statement cache or constructing `Row` values.
    pub(crate) fn exec_sync(&mut self, sql: &str) -> Result<()> {
        let _timeout = arm_timeout(self.timeout.as_deref());
        let quiet = self.conn.log_settings.is_none();
        let res = (|| {
            let mut tail = sql.as_bytes();
            while let Some(mut handle) = prepare_oneshot(&self.conn.handle, &mut tail, quiet)? {
                let step_res: Result<()> = (|| {
                    while handle.step()? {}
                    Ok(())
                })();
                self.conn.stats += handle.take_stats();
                step_res?;
            }
            Ok(())
        })();
        reconcile_transaction_depth(&mut self.conn, &self.shared, &mut self.transaction_aborted);
        res
    }

    /// Prepare and drive a single uncached statement synchronously on this
    /// worker thread, passing the live [`StatementHandle`] to `drive`.
    pub(crate) fn query_oneshot_sync<T>(
        &mut self,
        sql: &str,
        drive: impl FnOnce(&mut StatementHandle) -> Result<T>,
    ) -> Result<T> {
        let _timeout = arm_timeout(self.timeout.as_deref());
        let quiet = self.conn.log_settings.is_none();
        let res = (|| {
            let mut tail = sql.as_bytes();
            let mut handle = prepare_oneshot(&self.conn.handle, &mut tail, quiet)?
                .ok_or_else(|| Error::Protocol("empty internal statement".into()))?;
            let out = drive(&mut handle);
            self.conn.stats += handle.take_stats();
            out
        })();
        reconcile_transaction_depth(&mut self.conn, &self.shared, &mut self.transaction_aborted);
        res
    }

    /// Prepare each statement of `sql` synchronously on this worker thread and
    /// describe the first statement.
    pub(crate) fn prepare_sync(&mut self, sql: &str) -> Result<Prepared> {
        let _timeout = arm_timeout(self.timeout.as_deref());
        let res = prepare(&mut self.conn, sql);
        reconcile_transaction_depth(&mut self.conn, &self.shared, &mut self.transaction_aborted);
        res
    }

    /// Prepare each statement of `sql` without caching it or reading column
    /// metadata, returning the number of compiled statements.
    pub(crate) fn prepare_count_sync(&mut self, sql: &str) -> Result<usize> {
        let _timeout = arm_timeout(self.timeout.as_deref());
        let res = (|| {
            let mut tail = sql.as_bytes();
            let mut statements = 0usize;
            while let Some(_handle) = prepare_oneshot(&self.conn.handle, &mut tail, true)? {
                statements += 1;
            }
            Ok(statements)
        })();
        reconcile_transaction_depth(&mut self.conn, &self.shared, &mut self.transaction_aborted);
        res
    }

    /// Install an authorizer callback synchronously and clear cached
    /// statements.
    pub(crate) fn set_authorizer_sync(
        &mut self,
        callback: sqlite_hooks::AuthorizerFn,
    ) -> Result<()> {
        let db = self.conn.handle.as_ptr();
        let state = sqlite_hooks::AuthorizerState::new(callback);
        // SAFETY: the worker owns a live SQLite connection handle.
        unsafe { sqlite_hooks::set_authorizer(db, state) }
            .map(|ptr| {
                if let Some(prev) = self.authorizer.replace(ptr) {
                    // SAFETY: `prev` was replaced in SQLite and is no longer
                    // referenced.
                    unsafe { sqlite_hooks::drop_authorizer(prev) };
                }
                self.clear_statements();
            })
            .map_err(Error::from)
    }

    /// Clear the active authorizer callback synchronously and clear cached
    /// statements.
    pub(crate) fn clear_authorizer_sync(&mut self) -> Result<()> {
        let db = self.conn.handle.as_ptr();
        // SAFETY: the worker owns a live SQLite connection handle.
        unsafe { sqlite_hooks::clear_authorizer(db) }
            .map(|()| {
                if let Some(prev) = self.authorizer.take() {
                    // SAFETY: SQLite authorizer has been cleared so `prev` is
                    // no longer referenced.
                    unsafe { sqlite_hooks::drop_authorizer(prev) };
                }
                self.clear_statements();
            })
            .map_err(Error::from)
    }

    /// Begin a transaction or nested savepoint synchronously on this worker.
    pub(crate) fn begin_sync(&mut self, behavior: TransactionBehavior) -> Result<()> {
        self.transaction_aborted = false;
        let _timeout = arm_timeout(self.timeout.as_deref());
        let depth = self.conn.transaction_depth;
        let sql = begin_sql(depth, behavior);
        let res = {
            let _logger = self
                .conn
                .log_settings
                .filter(LogSettings::is_enabled)
                .map(|settings| QueryLogger::new(&sql, settings));
            self.conn.handle.exec(&sql)
        }
        .map(|_| {
            set_transaction_depth(&mut self.conn, &self.shared, depth + 1);
        });
        reconcile_transaction_depth(&mut self.conn, &self.shared, &mut self.transaction_aborted);
        res
    }

    /// Commit the current transaction or release the nested savepoint
    /// synchronously on this worker.
    pub(crate) fn commit_sync(&mut self) -> Result<()> {
        if self.transaction_aborted {
            return Err(Error::TransactionAborted);
        }
        debug_assert_depth_matches_autocommit(&self.conn);
        let _timeout = arm_timeout(self.timeout.as_deref());
        let depth = self.conn.transaction_depth;
        let res = if depth > 0 {
            let sql = commit_sql(depth);
            let exec_res = {
                let _logger = self
                    .conn
                    .log_settings
                    .filter(LogSettings::is_enabled)
                    .map(|settings| QueryLogger::new(&sql, settings));
                self.conn.handle.exec(&sql)
            };
            exec_res.map(|_| {
                set_transaction_depth(&mut self.conn, &self.shared, depth - 1);
            })
        } else {
            Ok(())
        };
        if res.is_err() {
            reconcile_transaction_depth(
                &mut self.conn,
                &self.shared,
                &mut self.transaction_aborted,
            );
        } else {
            debug_assert_depth_matches_autocommit(&self.conn);
            if depth == 1 {
                self.maybe_delta_wal_checkpoint();
            }
        }
        res
    }

    /// Roll back the current transaction or nested savepoint synchronously.
    pub(crate) fn rollback_sync(&mut self) -> Result<()> {
        if self.transaction_aborted {
            return Err(Error::TransactionAborted);
        }
        debug_assert_depth_matches_autocommit(&self.conn);
        let _timeout = arm_timeout(self.timeout.as_deref());
        let depth = self.conn.transaction_depth;
        let res = if depth > 0 {
            let sql = rollback_sql(depth);
            let exec_res = {
                let _logger = self
                    .conn
                    .log_settings
                    .filter(LogSettings::is_enabled)
                    .map(|settings| QueryLogger::new(&sql, settings));
                self.conn.handle.exec(&sql)
            };
            exec_res.map(|_| {
                set_transaction_depth(&mut self.conn, &self.shared, depth - 1);
            })
        } else {
            Ok(())
        };
        if res.is_err() {
            reconcile_transaction_depth(
                &mut self.conn,
                &self.shared,
                &mut self.transaction_aborted,
            );
        } else {
            debug_assert_depth_matches_autocommit(&self.conn);
        }
        res
    }

    /// Report whether SQLite is in autocommit mode.
    pub(crate) fn is_autocommit_sync(&self) -> bool {
        // SAFETY: the worker owns a live SQLite connection handle.
        unsafe { ffi::get_autocommit(self.conn.handle.as_ptr()) }
    }

    /// Report the SQLite transaction lock state.
    pub(crate) fn transaction_state_sync(&self, main: bool) -> Result<TxnState> {
        txn_state(&self.conn, main)
    }

    /// Read one SQLite connection limit.
    pub(crate) fn get_limit_sync(&self, kind: SqliteLimit) -> Result<u32> {
        get_limit(&self.conn, kind)
    }

    /// Set one SQLite connection limit and return the previous value.
    pub(crate) fn set_limit_sync(&self, kind: SqliteLimit, value: u32) -> Result<u32> {
        let value = i32::try_from(value)
            .map_err(|_| Error::Configuration(format!("limit must fit into i32, got {value}")))?;
        set_limit(&self.conn, kind, value)
    }
}

impl Drop for WorkerSession {
    fn drop(&mut self) {
        if !self.conn.handle.is_closed() {
            self.clear_hooks();
        }
    }
}

/// Stream query results until the first error or until the receiver closes.
fn stream_rows(
    conn: &mut ConnectionState,
    query: &str,
    arguments: Option<Arguments>,
    tx: &flume::Sender<Result<Either<QueryResult, Row>>>,
) {
    let iter = match execute::iter(conn, query, arguments) {
        Ok(iter) => iter,
        Err(error) => {
            tx.send(Err(error)).ok();
            return;
        }
    };
    for result in iter {
        // Another step after an error can restart a write after SQLite has
        // rolled back.
        let failed = result.is_err();
        if tx.send(result).is_err() || failed {
            break;
        }
    }
}

impl ConnectionWorker {
    /// Spawn a worker thread and establish the SQLite connection.
    pub(crate) async fn establish(params: EstablishParams) -> Result<Self> {
        let (establish_tx, establish_rx) = oneshot::channel();

        let join_handle = thread::Builder::new()
            .name(params.thread_name.clone())
            .spawn(move || {
                let (command_tx, command_rx) = flume::bounded(params.command_channel_size);
                let Some(mut session) = WorkerSession::start(&params, command_tx, establish_tx)
                else {
                    return;
                };
                for cmd in command_rx {
                    if session.handle(cmd) {
                        return;
                    }
                }
            })?;

        let (command_tx, shared) = establish_rx.await.map_err(|_| Error::WorkerCrashed)??;

        Ok(Self {
            command_tx,
            shared,
            join_handle,
        })
    }

    /// Run a synchronous trusted closure directly on the SQLite worker thread.
    pub(crate) async fn batch<T: Send + 'static>(
        &self,
        f: impl FnOnce(&mut WorkerSession) -> Result<T> + Send + 'static,
    ) -> Result<T> {
        let (tx, rx) = oneshot::channel();
        self.command_tx
            .send_async(Command::Batch {
                task: Box::new(move |session| {
                    tx.send(f(session)).ok();
                }),
            })
            .await
            .map_err(|_| Error::WorkerCrashed)?;
        rx.await.map_err(|_| Error::WorkerCrashed)?
    }

    /// Prepare a SQL statement on the worker thread.
    pub(crate) async fn prepare(&self, query: &str) -> Result<()> {
        self.prepare_described(query).await.map(|_| ())
    }

    /// Prepare each statement of a SQL text on the worker thread, and return
    /// the column names of the first statement and the statement count.
    pub(crate) async fn prepare_described(&self, query: &str) -> Result<Prepared> {
        self.oneshot_cmd(|tx| Command::Prepare {
            query: query.into(),
            tx,
        })
        .await?
    }

    /// Move the operation's bounded result through one worker command.
    pub(crate) async fn bounded(
        &self,
        query: &str,
        inputs: &SandboxBindings,
        rows: CappedRows,
    ) -> Result<CappedRows> {
        let result = self
            .oneshot_cmd(|tx| Command::Bounded {
                query: query.into(),
                inputs: inputs.clone(),
                rows: Box::new(rows),
                tx,
            })
            .await??;
        Ok(*result)
    }

    /// Execute a SQL statement and stream the results.
    ///
    /// We take an owned string here - we immediatley copy it into the command
    /// anyway.
    pub(crate) async fn execute(
        &self,
        query: String,
        args: Option<Arguments>,
        chan_size: usize,
    ) -> Result<flume::Receiver<Result<Either<QueryResult, Row>>>> {
        let (tx, rx) = flume::bounded(chan_size);

        self.command_tx
            .send_async(Command::Execute {
                query: query.into(),
                arguments: args,
                tx,
            })
            .await
            .map_err(|_| Error::WorkerCrashed)?;

        Ok(rx)
    }

    /// Begin a transaction on the worker thread.
    pub(crate) async fn begin(&self, behavior: TransactionBehavior) -> Result<()> {
        self.oneshot_cmd_with_ack(|tx| Command::Begin { behavior, tx })
            .await?
    }

    /// Report whether SQLite is in autocommit mode.
    pub(crate) async fn is_autocommit(&self) -> Result<bool> {
        self.oneshot_cmd(|tx| Command::IsAutocommit { tx }).await?
    }

    /// Report the SQLite transaction lock state.
    pub(crate) async fn transaction_state(&self, main: bool) -> Result<TxnState> {
        self.oneshot_cmd(|tx| Command::TransactionState { main, tx })
            .await?
    }

    /// Serialize `schema` to a SQLite database image.
    pub(crate) async fn serialize(&self, schema: CString) -> Result<Vec<u8>> {
        self.oneshot_cmd(|tx| Command::Serialize { schema, tx })
            .await?
    }

    /// Replace `schema` from a SQLite database image.
    pub(crate) async fn deserialize(
        &self,
        schema: CString,
        bytes: Vec<u8>,
        mode: DeserializeMode,
    ) -> Result<()> {
        self.oneshot_cmd(|tx| Command::Deserialize {
            schema,
            bytes,
            mode,
            tx,
        })
        .await?
    }

    /// Copy this database to `dest` with `sqlite3_backup`.
    pub(crate) async fn backup_to_path(
        &self,
        dest: CString,
        dest_path: PathBuf,
        pages_per_step: i32,
    ) -> Result<BackupReport> {
        self.oneshot_cmd(|tx| Command::BackupToPath {
            dest,
            dest_path,
            pages_per_step,
            tx,
        })
        .await?
    }

    /// Interrupt the statement currently running on this connection.
    pub(crate) fn interrupt(&self) {
        self.shared.interrupt();
    }

    /// Return a cloneable handle that can interrupt this connection.
    pub(crate) fn interrupt_handle(&self) -> InterruptHandle {
        InterruptHandle {
            shared: Arc::clone(&self.shared),
        }
    }

    /// Install an update hook delivery channel.
    pub(crate) async fn set_update_hook(&self, events: flume::Sender<UpdateEvent>) -> Result<()> {
        self.oneshot_cmd(|tx| Command::SetUpdateHook { events, tx })
            .await?
    }

    /// Install a commit-hook delivery channel.
    pub(crate) async fn set_commit_hook(&self, events: flume::Sender<()>) -> Result<()> {
        self.oneshot_cmd(|tx| Command::SetCommitHook { events, tx })
            .await?
    }

    /// Install a rollback-hook delivery channel.
    pub(crate) async fn set_rollback_hook(&self, events: flume::Sender<()>) -> Result<()> {
        self.oneshot_cmd(|tx| Command::SetRollbackHook { events, tx })
            .await?
    }

    /// Install an authorizer callback on the worker thread.
    pub(crate) async fn set_authorizer(&self, callback: sqlite_hooks::AuthorizerFn) -> Result<()> {
        self.oneshot_cmd(|tx| Command::SetAuthorizer { callback, tx })
            .await?
    }

    /// Remove any active authorizer callback on the worker thread.
    pub(crate) async fn clear_authorizer(&self) -> Result<()> {
        self.oneshot_cmd(|tx| Command::ClearAuthorizer { tx })
            .await?
    }

    /// Register a trusted table on the worker.
    pub(crate) async fn register_table(&self, module: TableModule) -> Result<()> {
        self.oneshot_cmd(|tx| Command::Table { module, tx }).await?
    }
    /// Register a scalar function on the worker thread.
    pub(crate) async fn register_function(&self, function: Arc<RegisteredFunction>) -> Result<()> {
        self.oneshot_cmd(|tx| Command::RegisterFunction { function, tx })
            .await?
    }

    /// Return the number of hook events dropped because the receiver is gone.
    pub(crate) fn dropped_hook_events(&self) -> usize {
        self.shared.dropped_hook_events.load(Ordering::Relaxed)
    }

    /// Commit the current transaction on the worker thread.
    pub(crate) async fn commit(&self) -> Result<()> {
        self.oneshot_cmd_with_ack(|tx| Command::Commit { tx })
            .await?
    }

    /// Roll back the current transaction on the worker thread.
    pub(crate) async fn rollback(&self) -> Result<()> {
        self.oneshot_cmd_with_ack(|tx| Command::Rollback { tx: Some(tx) })
            .await?
    }

    /// Start an asynchronous rollback without awaiting acknowledgement.
    pub(crate) fn start_rollback(&self) -> Result<()> {
        self.command_tx
            .send(Command::Rollback { tx: None })
            .map_err(|_| Error::WorkerCrashed)
    }

    /// Read the counters on the same thread as the statements.
    pub(crate) async fn statement_stats(&self) -> Result<StatementStats> {
        self.oneshot_cmd(Command::StatementStats).await
    }

    /// Return a database status counter from the worker thread.
    pub(crate) async fn db_status(
        &self,
        kind: DbStatusKind,
        reset_highwater: bool,
    ) -> Result<DbStatus> {
        self.oneshot_cmd(|tx| Command::DbStatus {
            kind,
            reset_highwater,
            tx,
        })
        .await?
    }

    /// Install a delta-based WAL auto-checkpoint hook on this worker.
    pub(crate) async fn install_wal_delta_checkpoint(&self, threshold_pages: u32) -> Result<()> {
        self.oneshot_cmd(|tx| Command::InstallWalDeltaCheckpoint {
            threshold_pages,
            tx,
        })
        .await?
    }

    /// Run a WAL checkpoint operation on the worker thread.
    pub(crate) async fn wal_checkpoint(
        &self,
        schema: Option<CString>,
        mode: WalCheckpointMode,
    ) -> Result<WalCheckpoint> {
        self.oneshot_cmd(|tx| Command::WalCheckpoint { schema, mode, tx })
            .await?
    }

    /// Return a per-connection SQLite runtime limit from the worker thread.
    pub(crate) async fn limit(&self, kind: SqliteLimit) -> Result<u32> {
        self.oneshot_cmd(|tx| Command::GetLimit { kind, tx })
            .await?
    }

    /// Set a per-connection SQLite runtime limit and return the previous value.
    pub(crate) async fn set_limit(&self, kind: SqliteLimit, value: i32) -> Result<u32> {
        self.oneshot_cmd(|tx| Command::SetLimit { kind, value, tx })
            .await?
    }

    /// Set the latest deadline of each later statement, or clear it.
    pub(crate) async fn set_deadline(&self, deadline: Option<Instant>) -> Result<()> {
        self.oneshot_cmd(|tx| Command::SetDeadline { deadline, tx })
            .await?
    }

    /// Send a oneshot command and await the response.
    async fn oneshot_cmd<F, T>(&self, command: F) -> Result<T>
    where
        F: FnOnce(oneshot::Sender<T>) -> Command,
    {
        let (tx, rx) = oneshot::channel();

        self.command_tx
            .send_async(command(tx))
            .await
            .map_err(|_| Error::WorkerCrashed)?;

        rx.await.map_err(|_| Error::WorkerCrashed)
    }

    /// Send a oneshot command requiring acknowledgement before returning.
    async fn oneshot_cmd_with_ack<F, T>(&self, command: F) -> Result<T>
    where
        F: FnOnce(rendezvous_oneshot::Sender<T>) -> Command,
    {
        let (tx, rx) = rendezvous_oneshot::channel();

        self.command_tx
            .send_async(command(tx))
            .await
            .map_err(|_| Error::WorkerCrashed)?;

        rx.recv().await.map_err(|_| Error::WorkerCrashed)
    }

    #[cfg(test)]
    /// Clear cached statements in tests.
    pub(crate) async fn clear_cache(&self) -> Result<()> {
        self.oneshot_cmd(|tx| Command::ClearCache { tx }).await
    }

    /// Remove virtual table modules that the installed surface does not need.
    pub(crate) async fn restrict_modules(&self, modules: Vec<CString>) -> Result<()> {
        self.oneshot_cmd(|tx| Command::RestrictModules { modules, tx })
            .await?
    }

    /// Send a command to the worker to shut down the processing thread.
    ///
    /// A `WorkerCrashed` error may be returned if the thread has already
    /// stopped.
    pub(crate) async fn shutdown(self) -> Result<()> {
        let (tx, rx) = oneshot::channel();
        // A failed rollback can stop the worker after this send succeeds.
        // The last sender would keep the queued reply channel alive forever.
        let sent = self.command_tx.send(Command::Shutdown { tx }).is_ok();
        drop(self.command_tx);
        let result = if sent {
            rx.await.unwrap_or(Err(Error::WorkerCrashed))
        } else {
            Err(Error::WorkerCrashed)
        };
        self.join_handle.join().map_err(|_| Error::WorkerCrashed)?;
        result
    }
}

/// Prepare each statement of a SQL text, using the cache when possible, and
/// return the column names of the first statement and the statement count.
fn prepare(conn: &mut ConnectionState, query: &str) -> Result<Prepared> {
    // prepare statement object (or checkout from cache)
    let statement = conn.statements.get(query)?;
    let mut columns: Option<Vec<String>> = None;
    let mut statements = 0;

    while let Some(prepared) = statement.prepare_next(&conn.handle, true)? {
        statements += 1;
        if columns.is_none() {
            columns = Some(
                prepared
                    .columns()?
                    .decls
                    .iter()
                    .map(|(name, _)| name.as_ref().to_owned())
                    .collect(),
            );
        }
    }

    Ok(Prepared {
        columns: columns.unwrap_or_default(),
        statements,
    })
}

/// Record transaction depth on the worker-owned state and the shared atomic.
fn set_transaction_depth(conn: &mut ConnectionState, shared: &WorkerSharedState, depth: usize) {
    conn.transaction_depth = depth;
    shared.transaction_depth.store(depth, Ordering::Release);
}

/// Restore the tracked depth when SQLite rolls back the whole transaction.
fn reconcile_transaction_depth(
    conn: &mut ConnectionState,
    shared: &WorkerSharedState,
    transaction_aborted: &mut bool,
) {
    // SAFETY: The worker owns the live connection handle.
    if conn.transaction_depth > 0 && unsafe { ffi::get_autocommit(conn.handle.as_ptr()) } {
        *transaction_aborted = true;
        set_transaction_depth(conn, shared, 0);
    }
}

/// Return a database status counter for the active connection.
fn db_status(
    conn: &ConnectionState,
    kind: DbStatusKind,
    reset_highwater: bool,
) -> Result<DbStatus> {
    let (current, highwater) =
        unsafe { ffi::db_status64(conn.handle.as_ptr(), kind.as_sqlite_code(), reset_highwater) }?;
    Ok(DbStatus { current, highwater })
}

/// Update `tracker.last_attempt_frames` from a completed checkpoint report.
fn record_checkpoint_watermark(
    tracker: &WalDeltaCheckpoint,
    ckpt: WalCheckpoint,
    fallback_frames: u32,
) {
    match (ckpt.log_frames, ckpt.checkpointed_frames) {
        (Some(log), Some(checkpointed)) if checkpointed == log => {
            tracker.last_attempt_frames.set(0);
        }
        (Some(log), _) => {
            tracker
                .last_attempt_frames
                .set(u32::try_from(log).unwrap_or(fallback_frames));
        }
        (None, _) => tracker.last_attempt_frames.set(fallback_frames),
    }
}

/// Return a readable pseudo-SQL label for slow-query logging of WAL
/// checkpoints.
const fn wal_checkpoint_log_sql(mode: WalCheckpointMode) -> &'static str {
    match mode {
        WalCheckpointMode::Noop => "PRAGMA wal_checkpoint(NOOP)",
        WalCheckpointMode::Passive => "PRAGMA wal_checkpoint(PASSIVE)",
        WalCheckpointMode::Full => "PRAGMA wal_checkpoint(FULL)",
        WalCheckpointMode::Restart => "PRAGMA wal_checkpoint(RESTART)",
        WalCheckpointMode::Truncate => "PRAGMA wal_checkpoint(TRUNCATE)",
    }
}

/// Run a WAL checkpoint operation for the active connection.
fn wal_checkpoint(
    conn: &ConnectionState,
    schema: Option<&CString>,
    mode: WalCheckpointMode,
) -> Result<WalCheckpoint> {
    let schema_ptr = schema.map_or(ptr::null(), |schema| schema.as_ptr());
    let (log_frames, checkpointed_frames) =
        unsafe { ffi::wal_checkpoint_v2(conn.handle.as_ptr(), schema_ptr, mode.as_sqlite_code()) }?;
    Ok(WalCheckpoint {
        log_frames: frames_to_option(log_frames),
        checkpointed_frames: frames_to_option(checkpointed_frames),
    })
}

/// Return a per-connection SQLite runtime limit.
fn get_limit(conn: &ConnectionState, kind: SqliteLimit) -> Result<u32> {
    let limit = unsafe { ffi::limit(conn.handle.as_ptr(), kind.as_sqlite_code(), -1) };
    u32::try_from(limit).map_err(|_| {
        Error::Protocol(format!(
            "SQLite returned invalid limit {limit} for {kind:?}"
        ))
    })
}

/// Update a per-connection SQLite runtime limit and return the previous value.
fn set_limit(conn: &ConnectionState, kind: SqliteLimit, value: i32) -> Result<u32> {
    let previous = unsafe { ffi::limit(conn.handle.as_ptr(), kind.as_sqlite_code(), value) };
    u32::try_from(previous).map_err(|_| {
        Error::Protocol(format!(
            "SQLite returned invalid previous limit {previous} for {kind:?}"
        ))
    })
}

/// Convert SQLite frame counts where `-1` means unavailable.
fn frames_to_option(frames: i32) -> Option<i32> {
    if frames < 0 { None } else { Some(frames) }
}

/// Map `sqlite3_txn_state` to [`TxnState`].
fn txn_state(conn: &ConnectionState, main: bool) -> Result<TxnState> {
    let schema = if main { c"main".as_ptr() } else { ptr::null() };
    let state = unsafe { ffi::txn_state(conn.handle.as_ptr(), schema) };
    match state {
        libsqlite3_sys::SQLITE_TXN_NONE => Ok(TxnState::None),
        libsqlite3_sys::SQLITE_TXN_READ => Ok(TxnState::Read),
        libsqlite3_sys::SQLITE_TXN_WRITE => Ok(TxnState::Write),
        other => Err(Error::Protocol(format!(
            "sqlite3_txn_state returned {other}"
        ))),
    }
}

/// Copy a SQLite schema image into a `Vec` and free the SQLite buffer.
fn serialize_schema(conn: &ConnectionState, schema: &CString) -> Result<Vec<u8>> {
    let (ptr, size) = unsafe { ffi::serialize(conn.handle.as_ptr(), schema.as_ptr()) }?;
    let _alloc = SqliteAlloc(ptr);
    let size = usize::try_from(size)
        .map_err(|_| Error::Protocol(format!("sqlite3_serialize returned invalid size {size}")))?;
    // SAFETY: `ptr` is a SQLite allocation of `size` bytes.
    Ok(unsafe { slice::from_raw_parts(ptr, size) }.to_vec())
}

/// Return whether a database image uses the WAL file format.
fn is_wal_image(bytes: &[u8]) -> bool {
    bytes.len() >= 20 && (bytes[18] == 2 || bytes[19] == 2)
}

/// Load a SQLite schema image, taking ownership of a SQLite-allocated buffer.
fn deserialize_schema(
    conn: &mut ConnectionState,
    schema: &CString,
    bytes: &[u8],
    mode: DeserializeMode,
) -> Result<()> {
    if conn.transaction_depth > 0 || !unsafe { ffi::get_autocommit(conn.handle.as_ptr()) } {
        return Err(Error::Configuration(
            "cannot deserialize while a transaction is open".into(),
        ));
    }
    if is_wal_image(bytes) {
        return Err(Error::Configuration(
            "cannot deserialize a WAL-mode database image".into(),
        ));
    }

    conn.statements.clear();

    let size = i64::try_from(bytes.len())
        .map_err(|_| Error::Configuration("deserialize image is too large".into()))?;
    let ptr = unsafe { ffi::malloc64(bytes.len() as u64) };
    if ptr.is_null() {
        return Err(Error::Io(io::Error::new(
            io::ErrorKind::OutOfMemory,
            "sqlite3_malloc64 failed",
        )));
    }
    unsafe {
        ptr::copy_nonoverlapping(bytes.as_ptr(), ptr.cast::<u8>(), bytes.len());
    }

    let flags = libsqlite3_sys::SQLITE_DESERIALIZE_FREEONCLOSE
        | match mode {
            DeserializeMode::ReadOnly => libsqlite3_sys::SQLITE_DESERIALIZE_READONLY,
            DeserializeMode::Resizable => libsqlite3_sys::SQLITE_DESERIALIZE_RESIZEABLE,
        };

    match unsafe {
        ffi::deserialize(
            conn.handle.as_ptr(),
            schema.as_ptr(),
            ptr.cast::<u8>(),
            size,
            size,
            flags,
        )
    } {
        Ok(()) => Ok(()),
        Err(error) => {
            unsafe { ffi::free(ptr) };
            Err(error.into())
        }
    }
}

/// Return whether `dest` names the same file as the live source database.
fn is_same_sqlite_file(source_filename: &str, dest: &Path) -> bool {
    if source_filename.is_empty() || source_filename == ":memory:" {
        return false;
    }
    let source = Path::new(source_filename);
    if let (Ok(left), Ok(right)) = (source.canonicalize(), dest.canonicalize()) {
        return left == right;
    }
    let dest_abs = if dest.is_absolute() {
        dest.to_path_buf()
    } else {
        env::current_dir()
            .map(|cwd| cwd.join(dest))
            .unwrap_or_else(|_| dest.to_path_buf())
    };
    source == dest_abs || source == dest
}

/// Copy the source database to `dest` using the SQLite backup API.
fn backup_to_path(
    conn: &ConnectionState,
    dest: &CString,
    dest_path: &Path,
    pages_per_step: i32,
) -> Result<BackupReport> {
    let source_name = unsafe { ffi::db_filename(conn.handle.as_ptr(), c"main".as_ptr()) };
    if !source_name.is_null() {
        let source = unsafe { CStr::from_ptr(source_name) }.to_string_lossy();
        if is_same_sqlite_file(&source, dest_path) {
            return Err(Error::Configuration(
                "backup destination path is the same as the source database".into(),
            ));
        }
    }

    let mut dest_db = ptr::null_mut();
    unsafe {
        ffi::open_v2(
            dest.as_ptr(),
            &mut dest_db,
            libsqlite3_sys::SQLITE_OPEN_READWRITE
                | libsqlite3_sys::SQLITE_OPEN_CREATE
                | libsqlite3_sys::SQLITE_OPEN_EXRESCODE,
            ptr::null(),
        )
    }?;
    let dest_guard = DestGuard(dest_db);

    let backup = unsafe {
        ffi::backup_init(
            dest_db,
            c"main".as_ptr(),
            conn.handle.as_ptr(),
            c"main".as_ptr(),
        )
    };
    if backup.is_null() {
        return Err(SqliteError::new(dest_db).into());
    }
    let mut backup_guard = BackupFinish(backup);

    loop {
        let rc = unsafe { ffi::backup_step(backup, pages_per_step) };
        if rc == libsqlite3_sys::SQLITE_DONE {
            break;
        }
        if rc != libsqlite3_sys::SQLITE_OK {
            return Err(SqliteError::new(dest_db).into());
        }
    }

    let pages = unsafe { ffi::backup_pagecount(backup) };
    let remaining = unsafe { ffi::backup_remaining(backup) };
    let finish_rc = unsafe { ffi::backup_finish(backup) };
    backup_guard.0 = ptr::null_mut();
    if finish_rc != libsqlite3_sys::SQLITE_OK {
        return Err(SqliteError::new(dest_db).into());
    }
    drop(dest_guard);
    Ok(BackupReport { pages, remaining })
}

/// Catch a mismatch between Musq depth and SQLite autocommit in tests.
fn debug_assert_depth_matches_autocommit(conn: &ConnectionState) {
    let autocommit = unsafe { ffi::get_autocommit(conn.handle.as_ptr()) };
    debug_assert_eq!(
        conn.transaction_depth == 0,
        autocommit,
        "transaction_depth is {} but sqlite3_get_autocommit is {autocommit}",
        conn.transaction_depth
    );
}

// A oneshot channel where send completes only after the receiver receives the
// value.
/// Rendezvous-style oneshot channels with acknowledgement.
mod rendezvous_oneshot {
    use std::{result::Result as StdResult, sync::mpsc};

    use super::oneshot;

    /// Error returned when a rendezvous channel is canceled.
    #[derive(Debug)]
    pub struct Canceled;

    /// Create a sender/receiver pair.
    pub fn channel<T>() -> (Sender<T>, Receiver<T>) {
        let (inner_tx, inner_rx) = oneshot::channel();
        (Sender { inner: inner_tx }, Receiver { inner: inner_rx })
    }

    /// Sender half for rendezvous delivery.
    pub struct Sender<T> {
        /// Inner channel used for delivery.
        inner: oneshot::Sender<(T, mpsc::SyncSender<()>)>,
    }

    impl<T> Sender<T> {
        /// Send a value and block until the receiver acknowledges it.
        pub fn blocking_send(self, value: T) -> StdResult<(), Canceled> {
            let (ack_tx, ack_rx) = mpsc::sync_channel(0);
            self.inner.send((value, ack_tx)).map_err(|_| Canceled)?;
            ack_rx.recv().map_err(|_| Canceled)?;
            Ok(())
        }
    }

    /// Receiver half for rendezvous delivery.
    pub struct Receiver<T> {
        /// Inner channel used for delivery.
        inner: oneshot::Receiver<(T, mpsc::SyncSender<()>)>,
    }

    impl<T> Receiver<T> {
        /// Receive a value and acknowledge receipt.
        pub async fn recv(self) -> StdResult<T, Canceled> {
            let (value, ack_tx) = self.inner.await.map_err(|_| Canceled)?;
            ack_tx.send(()).map_err(|_| Canceled)?;
            Ok(value)
        }
    }
}

#[cfg(test)]
mod tests {
    use std::{
        sync::{Arc, Mutex, PoisonError, atomic::AtomicUsize},
        thread,
        time::Duration,
    };

    use tokio::{task::yield_now, time::timeout};

    use super::{
        ClearDbOnDrop, ConnectionWorker, EstablishParams, InterruptHandle, PublishedDb,
        WorkerSession, WorkerSharedState,
    };
    use crate::Error;

    /// The worker can exit after a cancelled BEGIN while shutdown is queued.
    #[tokio::test]
    async fn abandoned_shutdown_never_waits_for_its_own_sender() {
        let (command_tx, command_rx) = flume::bounded(1);
        let shared = Arc::new(WorkerSharedState {
            cached_statements_size: Arc::new(AtomicUsize::new(0)),
            transaction_depth: AtomicUsize::new(0),
            db: Mutex::new(None),
            dropped_hook_events: Arc::new(AtomicUsize::new(0)),
        });
        let join_handle = thread::spawn(|| {});
        let worker = ConnectionWorker {
            command_tx,
            shared,
            join_handle,
        };
        let mut close = Box::pin(worker.shutdown());
        tokio::select! {
            biased;
            result=&mut close=>panic!("closed before worker exit: {result:?}"),
            ()=yield_now()=>{}
        }
        assert_eq!(command_rx.len(), 1);
        drop(command_rx);
        let result = timeout(Duration::from_secs(2), close)
            .await
            .expect("shutdown must observe worker exit");
        assert!(matches!(result, Err(Error::WorkerCrashed)));
    }

    fn assert_send_sync<T: Send + Sync>() {}

    #[test]
    fn connection_worker_is_send_sync() {
        assert_send_sync::<ConnectionWorker>();
        assert_send_sync::<WorkerSharedState>();
        assert_send_sync::<InterruptHandle>();
    }

    #[test]
    fn dropping_session_clears_published_pointer() {
        let params = EstablishParams::from_options(&crate::Musq::new()).unwrap();
        let conn = params.establish().unwrap();
        let shared = Arc::new(WorkerSharedState {
            cached_statements_size: Arc::clone(&conn.statements.size),
            transaction_depth: AtomicUsize::new(0),
            db: Mutex::new(Some(PublishedDb(conn.handle.as_non_null()))),
            dropped_hook_events: Arc::new(AtomicUsize::new(0)),
        });
        let session = WorkerSession {
            _clear_db: ClearDbOnDrop {
                shared: Arc::clone(&shared),
            },
            conn,
            shared: Arc::clone(&shared),
            timeout: None,
            wal_delta: None,
            ignore_next_start_rollback: false,
            transaction_aborted: false,
            authorizer: None,
        };

        drop(session);

        assert!(
            shared
                .db
                .lock()
                .unwrap_or_else(PoisonError::into_inner)
                .is_none(),
            "dropping a session must clear the published SQLite pointer"
        );
    }
}

#[cfg(test)]
mod wal_delta_tests {
    use super::*;

    #[test]
    fn wal_delta_watermark_backs_off_when_pinned_and_resets_when_drained() {
        let tracker = WalDeltaCheckpoint {
            threshold_pages: 16,
            pending_frames: Cell::new(None),
            last_attempt_frames: Cell::new(0),
            attempts: Cell::new(0),
        };
        // Pinned checkpoint at log=20, checkpointed=4 advances baseline to 20.
        record_checkpoint_watermark(
            &tracker,
            WalCheckpoint {
                log_frames: Some(20),
                checkpointed_frames: Some(4),
            },
            20,
        );
        assert_eq!(tracker.last_attempt_frames.get(), 20);
        // 15 more frames (20 -> 35) must stay below threshold (35 - 20 = 15 <
        // 16).
        assert!(35_u32.saturating_sub(tracker.last_attempt_frames.get()) < tracker.threshold_pages);
        // 16th new frame (20 -> 36) crosses threshold.
        assert!(
            36_u32.saturating_sub(tracker.last_attempt_frames.get()) >= tracker.threshold_pages
        );
        // Full drain resets baseline to 0.
        record_checkpoint_watermark(
            &tracker,
            WalCheckpoint {
                log_frames: Some(36),
                checkpointed_frames: Some(36),
            },
            36,
        );
        assert_eq!(tracker.last_attempt_frames.get(), 0);
    }
}
