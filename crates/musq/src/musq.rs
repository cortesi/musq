use std::{
    cmp::Ordering,
    fmt::{self, Debug, Formatter, Write},
    path::{Path, PathBuf},
    sync::{
        Arc, OnceLock,
        atomic::{AtomicUsize, Ordering as AtomicOrdering},
    },
    time::Duration,
};

use indexmap::IndexMap;
use log::LevelFilter;

use crate::{
    FunctionFlags, Result, SandboxLimits, Value,
    database::PinnedFile,
    debugfn::DebugFn,
    logger::LogSettings,
    pool,
    sqlite::{
        Connection,
        function::{RegisteredCollation, RegisteredFunction},
    },
    statement_cache::DEFAULT_CAPACITY,
    transaction::TransactionBehavior,
};

/// Sequence for in-memory database names.
static IN_MEMORY_DB_SEQ: AtomicUsize = AtomicUsize::new(0);

enum_mode! {
    /// Refer to [SQLite documentation] for the meaning of the connection locking mode.
    ///
    /// [SQLite documentation]: https://www.sqlite.org/pragma.html#pragma_locking_mode
    pub LockingMode {
        /// Shared database access (default).
        Normal => "NORMAL",
        /// Exclusive database access.
        Exclusive => "EXCLUSIVE",
    }
}

enum_mode! {
    /// Refer to [SQLite documentation] for the meaning of the database journaling mode.
    ///
    /// [SQLite documentation]: https://www.sqlite.org/pragma.html#pragma_journal_mode
    pub JournalMode {
        /// Rollback journal mode.
        Delete => "DELETE",
        /// Truncated rollback journal mode.
        Truncate => "TRUNCATE",
        /// Persistent rollback journal mode.
        Persist => "PERSIST",
        /// In-memory journal mode.
        Memory => "MEMORY",
        /// Write-ahead log journal mode.
        Wal => "WAL",
        /// Disable journaling.
        Off => "OFF",
    }
}

enum_mode! {
    /// Refer to [SQLite documentation] for auto-vacuum mode semantics.
    ///
    /// [SQLite documentation]: https://www.sqlite.org/pragma.html#pragma_auto_vacuum
    pub AutoVacuum {
        /// Disable auto-vacuum.
        None => "NONE",
        /// Full auto-vacuum after each transaction.
        Full => "FULL",
        /// Incremental auto-vacuum support.
        Incremental => "INCREMENTAL",
    }
}

enum_mode! {
    /// Refer to [SQLite documentation] for the meaning of various synchronous settings.
    ///
    /// [SQLite documentation]: https://www.sqlite.org/pragma.html#pragma_synchronous
    pub Synchronous {
        /// Disable synchronous writes.
        Off => "OFF",
        /// Normal synchronous mode.
        Normal => "NORMAL",
        /// Full synchronous mode.
        Full => "FULL",
        /// Extra synchronous mode.
        Extra => "EXTRA",
    }
}

/// Keep an owner resource alive without exposing its contents in diagnostics.
#[derive(Clone)]
pub struct LifetimeGuard(pub(crate) Arc<dyn Send + Sync>);

impl Debug for LifetimeGuard {
    fn fmt(&self, f: &mut Formatter<'_>) -> fmt::Result {
        f.write_str("LifetimeGuard")
    }
}

/// The host can install a guard after pools and workers have started.
pub type GuardSlot = Arc<OnceLock<LifetimeGuard>>;

/// Create a Musq connection
#[derive(Clone, Debug)]
pub struct Musq {
    /// Shared with all connections and workers of this configuration.
    pub(crate) guard: GuardSlot,
    /// Database filename or URI.
    pub(crate) filename: PathBuf,
    /// Whether to open the database read-only.
    pub(crate) read_only: bool,
    /// Whether to create the database if missing.
    pub(crate) create_if_missing: bool,
    /// Busy timeout duration.
    pub(crate) busy_timeout: Duration,
    /// Logging configuration.
    pub(crate) log_settings: LogSettings,
    /// Whether to open the database as immutable.
    pub(crate) immutable: bool,
    /// Whether to pass `SQLITE_OPEN_NOFOLLOW` to reject symbolic links.
    pub(crate) nofollow: bool,
    /// Optional canonical path and on-disk identity verified around open.
    pub(crate) pinned_file: Option<PinnedFile>,
    /// Optional VFS name.
    pub(crate) vfs: Option<String>,

    /// SQLite pragma overrides.
    pub(crate) pragmas: IndexMap<String, Option<String>>,

    /// Size of the command channel for the connection worker.
    pub(crate) command_channel_size: usize,
    /// Size of the row channel for streaming results.
    pub(crate) row_channel_size: usize,

    /// Prepared statement cache capacity.
    pub(crate) statement_cache_capacity: usize,

    /// Apply the host's sandbox policy before SQLite can read the schema.
    pub(crate) sandbox_limits: Option<SandboxLimits>,
    /// Budget shared by the worker and the host during a sandbox operation.
    pub(crate) sandbox_work: Option<crate::SandboxWork>,
    /// SQLite parser stack depth limit.
    pub(crate) parser_depth_limit: Option<u32>,

    /// Whether to use serialized SQLite mode.
    pub(crate) serialized: bool,
    /// Thread naming function for worker threads.
    pub(crate) thread_name: Arc<DebugFn<dyn Fn(u64) -> String + Send + Sync + 'static>>,

    /// Maximum number of connections in the pool.
    pub(crate) pool_max_connections: u32,
    /// Timeout for acquiring a pooled connection.
    pub(crate) pool_acquire_timeout: Duration,

    /// Whether to run `PRAGMA optimize` when closing a connection.
    pub(crate) optimize_on_close: bool,
    /// Default start mode for [`crate::Pool::begin`] and
    /// [`crate::Connection::begin`].
    pub(crate) default_transaction_behavior: TransactionBehavior,
    /// Whether double-quoted string literals are accepted.
    pub(crate) double_quoted_strings: bool,
    /// Whether schema objects are trusted for non-innocuous functions.
    pub(crate) trusted_schema: bool,
    /// Whether SQLite defensive mode is enabled.
    pub(crate) defensive: bool,
    /// Optional per-statement runtime limit.
    pub(crate) statement_timeout: Option<Duration>,
    /// Optional delta-based WAL checkpoint threshold in pages.
    pub(crate) wal_delta_checkpoint_pages: Option<u32>,
    /// Scalar functions registered on every connection.
    pub(crate) functions: Vec<Arc<RegisteredFunction>>,
    /// Collations registered on every connection.
    pub(crate) collations: Vec<Arc<RegisteredCollation>>,
}

impl Default for Musq {
    fn default() -> Self {
        Self::new()
    }
}

impl Musq {
    /// Keep `guard` alive through the last configuration clone and SQLite
    /// worker.
    #[must_use]
    pub fn lifetime_guard(mut self, guard: Arc<dyn Send + Sync>) -> Self {
        self.guard = Arc::new(OnceLock::from(LifetimeGuard(guard)));
        self
    }

    /// Construct `Self` with default options.
    ///
    /// Defaults:
    ///
    /// | Option | Default |
    /// | --- | --- |
    /// | filename | `:memory:` |
    /// | create_if_missing | `false` |
    /// | busy_timeout | 5 seconds |
    /// | foreign_keys | `ON` |
    /// | journal_mode | unset (SQLite default) |
    /// | statement_cache_capacity | crate default |
    /// | pool_max_connections | 10 |
    /// | pool_acquire_timeout | 30 seconds |
    /// | optimize_on_close | `false` |
    /// | default_transaction_behavior | [`TransactionBehavior::Immediate`] |
    /// | statement_timeout | unset |
    #[must_use]
    pub fn new() -> Self {
        let mut pragmas: IndexMap<String, Option<String>> = IndexMap::new();

        // Standard pragmas
        //
        // Most of these don't actually need to be sent because they would be
        // set to their default values anyway. See the SQLite
        // documentation for default values of these PRAGMAs: https://www.sqlite.org/pragma.html
        //
        // However, by inserting into the map here, we can ensure that they're
        // set in the proper order, even if they're overwritten later by
        // their respective setters or directly by `pragma()`

        // Normally, page_size must be set before any other action on the
        // database. Defaults to 4096 for new databases.
        pragmas.insert("page_size".into(), None);

        // locking_mode should be set before journal_mode:
        // https://www.sqlite.org/wal.html#use_of_wal_without_shared_memory
        pragmas.insert("locking_mode".into(), None);

        // Don't set `journal_mode` unless the user requested it.
        // WAL mode is a permanent setting for created databases and changing
        // into or out of it requires an exclusive lock that can't be
        // waited on with `sqlite3_busy_timeout()`. See https://www.sqlite.org/wal.html.
        pragmas.insert("journal_mode".into(), None);

        // We choose to enable foreign key enforcement by default, though SQLite
        // normally leaves it off for backward compatibility: https://www.sqlite.org/foreignkeys.html#fk_enable
        pragmas.insert("foreign_keys".into(), Some("ON".into()));

        // The `synchronous` pragma defaults to FULL
        // https://www.sqlite.org/compile.html#default_synchronous.
        pragmas.insert("synchronous".into(), None);

        pragmas.insert("auto_vacuum".into(), None);

        // Soft limit on the number of rows that `ANALYZE` touches per index.
        pragmas.insert("analysis_limit".into(), None);

        Self {
            guard: GuardSlot::default(),
            filename: ":memory:".into(),
            read_only: false,
            create_if_missing: false,
            busy_timeout: Duration::from_secs(5),
            log_settings: Default::default(),
            immutable: false,
            nofollow: false,
            pinned_file: None,
            vfs: None,
            pragmas,
            serialized: false,
            thread_name: Arc::new(DebugFn(|id| format!("musq-worker-{id}"))),
            command_channel_size: 50,
            row_channel_size: 50,
            statement_cache_capacity: DEFAULT_CAPACITY,
            sandbox_limits: None,
            sandbox_work: None,
            parser_depth_limit: None,
            optimize_on_close: false,
            pool_acquire_timeout: Duration::from_secs(30),
            pool_max_connections: 10,
            default_transaction_behavior: TransactionBehavior::Immediate,
            double_quoted_strings: false,
            trusted_schema: false,
            defensive: false,
            statement_timeout: None,
            wal_delta_checkpoint_pages: None,
            functions: Vec::new(),
            collations: Vec::new(),
        }
    }

    /// Sets the name of the database file.
    #[must_use]
    pub(crate) fn filename(mut self, filename: impl AsRef<Path>) -> Self {
        self.filename = filename.as_ref().to_owned();
        self
    }

    /// Set the default start mode for [`crate::Pool::begin`] and
    /// [`crate::Connection::begin`].
    ///
    /// The default is [`TransactionBehavior::Immediate`]. Nested `begin` calls
    /// still create savepoints. Use [`crate::Pool::begin_with`] or
    /// [`crate::Connection::begin_with`] for a per-call choice.
    #[must_use]
    pub fn default_transaction_behavior(mut self, behavior: TransactionBehavior) -> Self {
        self.default_transaction_behavior = behavior;
        self
    }

    /// Set the enforcement of [foreign key constraints](https://www.sqlite.org/pragma.html#pragma_foreign_keys).
    ///
    /// Musq enables this by default so that foreign keys function as expected,
    /// compared to other database flavors.
    #[must_use]
    pub fn foreign_keys(self, on: bool) -> Self {
        self.pragma("foreign_keys", if on { "ON" } else { "OFF" })
    }

    /// Sets the [journal mode](https://www.sqlite.org/pragma.html#pragma_journal_mode) for the database connection.
    ///
    /// Journal modes are ephemeral per connection, with the exception of the
    /// [Write-Ahead Log (WAL) mode](https://www.sqlite.org/wal.html).
    ///
    /// A database created in WAL mode retains the setting and will apply it to
    /// all connections opened against it that don't set a `journal_mode`.
    ///
    /// Opening a connection to a database created in WAL mode with a different
    /// `journal_mode` will erase the setting on the database, requiring an
    /// exclusive lock to do so. You may get a `database is locked`
    /// (corresponding to `SQLITE_BUSY`) error if another connection is
    /// accessing the database file at the same time.
    ///
    /// Musq does not set a journal mode by default, to avoid unintentionally
    /// changing a database into or out of WAL mode.
    ///
    /// The default journal mode for non-WAL databases is `DELETE`, or `MEMORY`
    /// for in-memory databases.
    #[must_use]
    pub fn journal_mode(self, mode: JournalMode) -> Self {
        self.pragma("journal_mode", mode.as_str())
    }

    /// Sets the [locking mode](https://www.sqlite.org/pragma.html#pragma_locking_mode) for the database connection.
    ///
    /// The default locking mode is NORMAL.
    #[must_use]
    pub fn locking_mode(self, mode: LockingMode) -> Self {
        self.pragma("locking_mode", mode.as_str())
    }

    /// Sets the [access mode](https://www.sqlite.org/c3ref/open.html) to open the database
    /// for read-only access.
    #[must_use]
    pub fn read_only(mut self, read_only: bool) -> Self {
        self.read_only = read_only;
        self
    }

    /// Sets the [access mode](https://www.sqlite.org/c3ref/open.html) to create the database file
    /// if the file does not exist.
    ///
    /// By default, a new file **will not be created** if one is not found.
    #[must_use]
    pub fn create_if_missing(mut self, create: bool) -> Self {
        self.create_if_missing = create;
        self
    }

    /// Sets a timeout value to wait when the database is locked, before
    /// returning a busy timeout error.
    ///
    /// The default busy timeout is 5 seconds.
    #[must_use]
    pub fn busy_timeout(mut self, timeout: Duration) -> Self {
        self.busy_timeout = timeout;
        self
    }

    /// Sets the [synchronous](https://www.sqlite.org/pragma.html#pragma_synchronous) setting for the database connection.
    ///
    /// The default synchronous settings is FULL. However, if durability is not
    /// a concern, then NORMAL is normally all one needs in WAL mode.
    #[must_use]
    pub fn synchronous(self, synchronous: Synchronous) -> Self {
        self.pragma("synchronous", synchronous.as_str())
    }

    /// Sets the [auto_vacuum](https://www.sqlite.org/pragma.html#pragma_auto_vacuum) setting for the database connection.
    ///
    /// The default auto_vacuum setting is NONE.
    ///
    /// For existing databases, a change to this value does not take effect
    /// unless a [`VACUUM` command](https://www.sqlite.org/lang_vacuum.html) is executed.
    #[must_use]
    pub fn auto_vacuum(self, auto_vacuum: AutoVacuum) -> Self {
        self.pragma("auto_vacuum", auto_vacuum.as_str())
    }

    /// Sets the [page_size](https://www.sqlite.org/pragma.html#pragma_page_size) setting for the database connection.
    ///
    /// The default page_size setting is 4096.
    ///
    /// For existing databases, a change to this value does not take effect
    /// unless a [`VACUUM` command](https://www.sqlite.org/lang_vacuum.html) is executed.
    /// However, it cannot be changed in WAL mode.
    #[must_use]
    pub fn page_size(self, page_size: u32) -> Self {
        self.pragma("page_size", &page_size.to_string())
    }

    /// Sets custom initial pragma for the database connection.
    #[must_use]
    pub fn pragma(mut self, key: &str, value: &str) -> Self {
        self.pragmas.insert(key.into(), Some(value.into()));
        self
    }

    /// Set to `true` to signal to SQLite that the database file is on read-only
    /// media.
    ///
    /// If enabled, SQLite assumes the database file _cannot_ be modified, even
    /// by higher privileged processes, and so disables locking and change
    /// detection. This is intended to improve performance but can produce
    /// incorrect query results or errors if the file _does_ change.
    ///
    /// Note that this is different from the `SQLITE_OPEN_READONLY` flag set by
    /// [`.read_only()`][Self::read_only], though the documentation suggests
    /// that this does _imply_ `SQLITE_OPEN_READONLY`.
    ///
    /// See [`sqlite3_open`](https://www.sqlite.org/capi3ref.html#sqlite3_open) (subheading
    /// "URI Filenames") for details.
    #[must_use]
    pub fn immutable(mut self, immutable: bool) -> Self {
        self.immutable = immutable;
        self
    }

    /// Reject symbolic links in the database path at open time by setting
    /// `SQLITE_OPEN_NOFOLLOW`.
    ///
    /// This detects symbolic links present when SQLite resolves and opens the
    /// path; hosts must ensure untrusted principals do not control ancestor
    /// directories.
    #[must_use]
    pub const fn nofollow(mut self, nofollow: bool) -> Self {
        self.nofollow = nofollow;
        self
    }

    /// Sets the [threading mode](https://www.sqlite.org/threadsafe.html) for the database connection.
    ///
    /// The default setting is `false` corresponding to using `OPEN_NOMUTEX`.
    /// If set to `true` then `OPEN_FULLMUTEX`.
    ///
    /// See [open](https://www.sqlite.org/c3ref/open.html) for more details.
    ///
    /// ### Note
    /// Setting this to `true` may help if you are getting access violation
    /// errors or segmentation faults, but will also incur a significant
    /// performance penalty. You should leave this set to `false` if at all
    /// possible.
    ///
    /// If you need to set this to `true`, that may indicate a concurrency bug
    /// in Musq. Include steps to reproduce the issue and a sample schema if
    /// you report it.
    #[must_use]
    pub fn serialized(mut self, serialized: bool) -> Self {
        self.serialized = serialized;
        self
    }

    /// Provide a callback to generate the name of the background worker thread.
    ///
    /// The value passed to the callback is an auto-incremented integer for use
    /// as the thread ID.
    #[must_use]
    pub fn thread_name(
        mut self,
        generator: impl Fn(u64) -> String + Send + Sync + 'static,
    ) -> Self {
        self.thread_name = Arc::new(DebugFn(generator));
        self
    }

    /// Set the maximum number of commands to buffer for the worker thread
    /// before backpressure is applied.
    ///
    /// Given that most commands sent to the worker thread involve waiting for a
    /// result, the command channel is unlikely to fill up unless a lot
    /// queries are executed in a short period but cancelled before their
    /// full resultsets are returned.
    ///
    /// A size of `0` is supported and creates a rendezvous channel, applying
    /// backpressure until the worker and caller rendezvous for each
    /// command.
    #[must_use]
    pub fn command_buffer_size(mut self, size: usize) -> Self {
        self.command_channel_size = size;
        self
    }

    /// Set the maximum number of rows to buffer back to the calling task when a
    /// query is executed.
    ///
    /// If the calling task cannot keep up, backpressure will be applied to the
    /// worker thread in order to limit CPU and memory usage.
    ///
    /// A size of `0` is supported and creates a rendezvous channel, applying
    /// backpressure until the caller receives each row.
    #[must_use]
    pub fn row_buffer_size(mut self, size: usize) -> Self {
        self.row_channel_size = size;
        self
    }

    /// Set the maximum size of the statement cache for each connection.
    ///
    /// Must be at least `1`; passing `0` returns
    /// [`crate::Error::Configuration`] when opening a connection or pool.
    #[must_use]
    pub fn statement_cache_capacity(mut self, capacity: usize) -> Self {
        self.statement_cache_capacity = capacity;
        self
    }

    /// Set SQLite's parser stack depth limit for each connection.
    ///
    /// This is an opt-in guard for applications that execute externally shaped
    /// SQL. Musq's default leaves SQLite's runtime limit unchanged.
    #[must_use]
    pub fn parser_depth_limit(mut self, limit: u32) -> Self {
        self.parser_depth_limit = Some(limit);
        self
    }

    /// Sets the [`vfs`](https://www.sqlite.org/vfs.html) parameter of the database connection.
    ///
    /// The default value is empty, and sqlite will use the default VFS object
    /// depending on the operating system.
    #[must_use]
    pub fn vfs(mut self, vfs_name: &str) -> Self {
        self.vfs = Some(vfs_name.into());
        self
    }

    /// Accept double-quoted string literals in SQL.
    ///
    /// Off by default. Musq quotes identifiers with double quotes, so a typo
    /// in an identifier becomes an error instead of a silent string.
    #[must_use]
    pub fn double_quoted_strings(mut self, on: bool) -> Self {
        self.double_quoted_strings = on;
        self
    }

    /// Trust schema objects to use non-innocuous functions.
    ///
    /// Off by default. With this off, SQLite refuses non-innocuous functions
    /// inside indexes, views, and triggers.
    #[must_use]
    pub fn trusted_schema(mut self, on: bool) -> Self {
        self.trusted_schema = on;
        self
    }

    /// Enable SQLite defensive mode for untrusted database files.
    ///
    /// Off by default.
    #[must_use]
    pub fn defensive(mut self, on: bool) -> Self {
        self.defensive = on;
        self
    }

    /// Use the same hardened setup for readers and for the in-memory schema
    /// verifier. This also suppresses musq statement and slow query logs
    /// for the entire connection.
    pub(crate) fn sandbox_limits(mut self, limits: SandboxLimits) -> Self {
        self.sandbox_limits = Some(limits);
        self.defensive(true).trusted_schema(false)
    }

    /// Carry one operation through initial pragmas and all subsequent commands.
    pub(crate) fn sandbox_work(mut self, work: &crate::SandboxWork) -> Self {
        self.sandbox_work = Some(work.clone());
        // FILE sends spills through our bounded in-memory VFS.
        self.pragma("temp_store", "FILE")
    }

    /// Cancel a statement that runs longer than `timeout`.
    ///
    /// Musq uses `sqlite3_progress_handler` on the worker thread. The
    /// handler returns non-zero when the deadline passes, which SQLite
    /// treats as an interrupt. The deadline resets at the start of each
    /// statement. Unset by default.
    #[must_use]
    pub fn statement_timeout(mut self, timeout: Duration) -> Self {
        self.statement_timeout = Some(timeout);
        self
    }

    /// Configure delta-based WAL auto-checkpointing in pages.
    ///
    /// Pass `0` to disable automatic checkpointing. Any non-zero value installs
    /// a `sqlite3_wal_hook` after `PRAGMA` initialization that triggers a
    /// passive checkpoint only after at least `pages` new WAL frames have
    /// accumulated since the previous checkpoint attempt.
    #[must_use]
    pub(crate) const fn wal_delta_checkpoint_pages(mut self, pages: u32) -> Self {
        self.wal_delta_checkpoint_pages = Some(pages);
        self
    }

    /// Register a scalar function on every connection opened from these
    /// options.
    ///
    /// `n_args` is the argument count, or `-1` for a variable-argument
    /// function. [`FunctionFlags`] defaults to `direct_only`. With trusted
    /// schema off, set `innocuous` to allow the function in an index, view,
    /// or trigger.
    #[must_use]
    pub fn function<F>(mut self, name: &str, n_args: i32, flags: FunctionFlags, func: F) -> Self
    where
        F: Fn(&[Value]) -> Result<Value> + Send + Sync + 'static,
    {
        self.functions.push(Arc::new(RegisteredFunction::new(
            name.to_owned(),
            n_args,
            flags,
            func,
        )));
        self
    }

    /// Register a collation on every connection opened from these options.
    #[must_use]
    pub fn collation<F>(mut self, name: &str, func: F) -> Self
    where
        F: Fn(&str, &str) -> Ordering + Send + Sync + 'static,
    {
        self.collations
            .push(Arc::new(RegisteredCollation::new(name.to_owned(), func)));
        self
    }

    /// Execute `PRAGMA optimize;` on the SQLite connection before closing.
    ///
    /// Not enabled by default. [`Self::analysis_limit`] is the scan limit used
    /// by both `ANALYZE` and this optimize pass.
    ///
    /// See [the SQLite manual](https://www.sqlite.org/lang_analyze.html#automatically_running_analyze) for details.
    #[must_use]
    pub fn optimize_on_close(mut self, enabled: bool) -> Self {
        self.optimize_on_close = enabled;
        self
    }

    /// Set a soft limit on the number of rows that `ANALYZE` touches per index.
    ///
    /// This also affects `PRAGMA optimize` when [`Self::optimize_on_close`] is
    /// enabled. The value recommended by SQLite is `400`.
    ///
    /// See [the SQLite manual](https://www.sqlite.org/lang_analyze.html#approx) for details.
    #[must_use]
    pub fn analysis_limit(self, limit: u32) -> Self {
        self.pragma("analysis_limit", &limit.to_string())
    }

    #[must_use]
    /// Log executed SQL statements at the requested level.
    pub fn log_statements(mut self, level: LevelFilter) -> Self {
        self.log_settings.log_statements(level);
        self
    }

    #[must_use]
    /// Log SQL statements slower than the provided duration.
    pub fn log_slow_statements(mut self, level: LevelFilter, duration: Duration) -> Self {
        self.log_settings.log_slow_statements(level, duration);
        self
    }

    #[must_use]
    /// Log SQL statements whose `SQLITE_STMTSTATUS_FULLSCAN_STEP` counter
    /// reaches `steps` at the slow-statement log level. Pass `None` to disable
    /// full-scan promotion.
    pub fn log_slow_fullscans(mut self, steps: Option<u64>) -> Self {
        self.log_settings.log_slow_fullscans(steps);
        self
    }

    /// Collect all `PRAGMA` commands into a single string
    pub(crate) fn pragma_string(&self) -> String {
        let mut string = String::new();
        for (key, opt_value) in &self.pragmas {
            if let Some(value) = opt_value {
                write!(string, "PRAGMA {key} = {value}; ").ok();
            }
        }
        string
    }

    /// Establish a connection using the current options.
    pub(crate) async fn connect(&self) -> Result<Connection> {
        let conn = Connection::establish(self).await?;
        if let Some(work) = &self.sandbox_work {
            work.attach(conn.interrupt_handle())?;
        }
        // Execute PRAGMAs
        conn.execute(crate::query(&self.pragma_string())).await?;
        if let Some(threshold_pages) = self.wal_delta_checkpoint_pages
            && threshold_pages > 0
        {
            conn.worker
                .install_wal_delta_checkpoint(threshold_pages)
                .await?;
        }
        Ok(conn)
    }

    /// Set the maximum number of connections that this pool should maintain.
    ///
    /// Each connection is one SQLite handle on its own worker thread. One
    /// writer still holds the database lock at a time. Raise this only when
    /// concurrent work needs more handles.
    #[must_use]
    pub fn max_connections(mut self, max: u32) -> Self {
        self.pool_max_connections = max;
        self
    }

    /// Set the maximum amount of time to spend waiting for a connection in
    /// [`crate::Pool::acquire`].
    ///
    /// Caps the total amount of time `Pool::acquire()` can spend across two
    /// phases:
    ///
    /// * First, it may need to wait for a permit from the semaphore, which
    ///   grants it the privilege of opening a connection or popping one from
    ///   the idle queue. An idle connection is returned as it is.
    /// * If a new connection needs to be opened, that requires file I/O and the
    ///   initialization commands, such as the configured pragmas.
    #[must_use]
    pub fn acquire_timeout(mut self, timeout: Duration) -> Self {
        self.pool_acquire_timeout = timeout;
        self
    }

    /// Configure options for an in-memory database.
    ///
    /// Uses the `memdb` VFS and a unique `/musq-in-memory-N` name so every
    /// connection in the pool shares one database without shared-cache mode.
    pub(crate) fn configure_in_memory(self) -> Self {
        let seqno = IN_MEMORY_DB_SEQ.fetch_add(1, AtomicOrdering::Relaxed);
        self.filename(format!("/musq-in-memory-{seqno}"))
            .vfs("memdb")
            .create_if_missing(true)
    }

    /// Open a file
    pub async fn open(self, filename: impl AsRef<Path>) -> Result<pool::Pool> {
        pool::Pool::new(self.filename(filename)).await
    }

    /// Open an in-memory database
    pub async fn open_in_memory(self) -> Result<pool::Pool> {
        pool::Pool::new(self.configure_in_memory()).await
    }
}
