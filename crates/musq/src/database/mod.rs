//! Arc-backed SQLite database host with canonical WAL bootstrap, lazy
//! single-threaded FIFO writer, and standalone archive export.

use std::{
    ffi::OsString,
    fs, io,
    ops::AsyncFnOnce,
    path::{Path, PathBuf},
    pin::Pin,
    result,
    sync::{
        Arc, PoisonError, RwLock,
        atomic::{AtomicU64, Ordering},
    },
    time::Duration,
};

use indexmap::IndexMap;

#[expect(
    clippy::redundant_pub_crate,
    reason = "keep PinnedFile explicitly crate-private beside public re-exports"
)]
pub(crate) use self::identity::PinnedFile;
use self::writer::{Commit, LazyWriter, ShutdownMode};
pub use self::{
    archive::ArchivePublication,
    catalog::{DdlScope, SchemaCatalog},
    identity::FileIdentity,
    module::{Module, ModuleMount, ModuleRecord, module_record_on, verify_module_on},
    registry::DatabaseRegistry,
    sandbox::{
        JoinCardinality, ReadOnlySandbox, ReadSession, SandboxColumnInfo, SandboxFunctionInfo,
        SandboxJoin, SandboxQueryOptions, SandboxQueryResult, SandboxTableInfo, SandboxTableSchema,
        SearchCorpus, SearchFragments, SearchPage, SearchSource, SearchTokenizer, Selection,
        SurfaceDiagnostic, SurfaceInventory, WritableSandbox, fleet_query, fleet_query_pinned,
        validate_single_statement,
    },
    storage::{StorageReport, TreeKind, TreeStorage},
    surface::{
        FunctionMetadata, PrivateRows, QuerySurface, QuerySurfaceBuilder, SandboxPrepareHook,
        Scope, TableBuilder, ViewMetadata,
    },
};
use crate::{
    AutoVacuum, Connection, Error, JournalMode, Musq, Pool, Result, Synchronous, Transaction,
    TransactionBehavior,
    musq::{GuardSlot, LifetimeGuard},
    query::{QueryExecutor, query, query_scalar},
};

/// Atomic publication of verified SQLite archives.
mod archive;
/// Pinned physical schema and trusted declaration checks.
mod catalog;
/// On-disk identity and canonical-path pinning for database files.
mod identity;
/// Composable schema modules and `_musq_modules` registry.
mod module;
/// Canonical-path registry of shared writable database handles.
mod registry;
/// Composable read-only SQL sandbox and multi-file fleet queries.
mod sandbox;
/// Host-only physical space accounting.
mod storage;
/// Declarative read-only SQL query surfaces.
mod surface;
/// Dedicated single-threaded FIFO writer runtime.
mod writer;

/// Default SQLite busy timeout (60 seconds).
pub const DEFAULT_BUSY_TIMEOUT: Duration = Duration::from_secs(60);
/// Default SQLite per-connection page cache size for pooled connections
/// (`-16384` = 16 MiB).
pub const DEFAULT_CACHE_SIZE_KIB: i32 = -16384;
/// Default SQLite page cache size for the dedicated single writer connection
/// (`-131072` = 128 MiB).
pub const DEFAULT_WRITER_CACHE_SIZE_KIB: i32 = -131_072;
/// Default delta-based WAL auto-checkpoint threshold in pages (`32768` =
/// 128 MiB of newly appended WAL frames at 4 KiB pages).
pub const DEFAULT_WAL_AUTOCHECKPOINT_PAGES: u32 = 32_768;
/// Default SQLite `PRAGMA mmap_size` in bytes (`512 MiB` on 64-bit platforms).
#[cfg(target_pointer_width = "64")]
pub const DEFAULT_MMAP_SIZE_BYTES: u64 = 512 * 1024 * 1024;
/// Default SQLite `PRAGMA mmap_size` in bytes (`0` on 32-bit platforms).
#[cfg(not(target_pointer_width = "64"))]
pub const DEFAULT_MMAP_SIZE_BYTES: u64 = 0;
/// Default maximum pooled connections for [`Database`].
pub const DEFAULT_MAX_CONNECTIONS: u32 = 10;
/// Default pool acquire timeout for [`Database`].
pub const DEFAULT_ACQUIRE_TIMEOUT: Duration = Duration::from_secs(30);
/// Default thread name for the lazy writer thread.
pub const DEFAULT_WRITER_THREAD_NAME: &str = "musq-writer";

/// DDL creating the physical module registry table on writable host startup.
const CREATE_MODULES_TABLE_SQL: &str = "CREATE TABLE IF NOT EXISTS _musq_modules (
    module_id TEXT PRIMARY KEY,
    table_prefix TEXT NOT NULL UNIQUE,
    schema_version INTEGER NOT NULL,
    installed_at TEXT NOT NULL,
    meta_json TEXT NOT NULL DEFAULT '{}'
)";

/// Configuration for opening a [`Database`] host.
#[derive(Debug, Clone)]
pub struct DatabaseOptions {
    /// Resource to retain for each open with these options.
    guard: Option<LifetimeGuard>,
    /// SQLite busy timeout (default: 60 seconds).
    pub busy_timeout: Duration,
    /// SQLite `PRAGMA cache_size` value for pooled connections (negative =
    /// KiB; default: `-16384`).
    pub cache_size_kib: i32,
    /// SQLite `PRAGMA cache_size` value for the dedicated writer connection
    /// (negative = KiB; default: `-131072`).
    pub writer_cache_size_kib: i32,
    /// Delta-based WAL auto-checkpoint threshold in newly appended pages
    /// (default: `32768`; `0` disables automatic checkpointing).
    pub wal_autocheckpoint_pages: u32,
    /// SQLite `PRAGMA mmap_size` in bytes (default: `DEFAULT_MMAP_SIZE_BYTES`).
    pub mmap_size_bytes: u64,
    /// Maximum number of pooled connections for concurrent reads.
    pub max_connections: u32,
    /// Timeout when acquiring a connection from the pool.
    pub acquire_timeout: Duration,
    /// Optional host-owned `PRAGMA application_id`.
    ///
    /// On a fresh writable database, the host writes this value. On an existing
    /// database, the host requires the stored `application_id` to match.
    pub application_id: Option<i32>,
    /// Optional host-owned `PRAGMA user_version`.
    ///
    /// On a fresh writable database, the host writes this value. On an existing
    /// database, the host requires the stored `user_version` to match unless
    /// [`Self::stamp_header_if_fresh`] is `true`.
    pub user_version: Option<i32>,
    /// When `true`, stamp `application_id` and `user_version` onto fresh
    /// databases without rejecting existing databases that carry another host's
    /// header values.
    pub stamp_header_if_fresh: bool,
    /// Require recursive triggers on each writer connection and use a read-only
    /// pool.
    pub require_recursive_triggers: bool,
    /// Thread name for the lazy single-threaded FIFO writer runtime.
    pub writer_thread_name: String,
}

impl Default for DatabaseOptions {
    fn default() -> Self {
        Self::new()
    }
}

impl DatabaseOptions {
    /// Construct default [`DatabaseOptions`].
    #[must_use]
    pub fn new() -> Self {
        Self {
            guard: None,
            busy_timeout: DEFAULT_BUSY_TIMEOUT,
            cache_size_kib: DEFAULT_CACHE_SIZE_KIB,
            writer_cache_size_kib: DEFAULT_WRITER_CACHE_SIZE_KIB,
            wal_autocheckpoint_pages: DEFAULT_WAL_AUTOCHECKPOINT_PAGES,
            mmap_size_bytes: DEFAULT_MMAP_SIZE_BYTES,
            max_connections: DEFAULT_MAX_CONNECTIONS,
            acquire_timeout: DEFAULT_ACQUIRE_TIMEOUT,
            application_id: None,
            user_version: None,
            stamp_header_if_fresh: false,
            require_recursive_triggers: false,
            writer_thread_name: DEFAULT_WRITER_THREAD_NAME.to_owned(),
        }
    }

    /// Keep `guard` alive while these options or any database, pool, or worker
    /// opened with them lives. A live registry entry keeps its first guard.
    #[must_use]
    pub fn lifetime_guard(mut self, guard: Arc<dyn Send + Sync>) -> Self {
        self.guard = Some(LifetimeGuard(guard));
        self
    }

    /// Apply the guard to a separate open, including a bootstrap or probe.
    fn configuration(&self) -> Musq {
        let musq = Musq::new();
        match &self.guard {
            Some(guard) => musq.lifetime_guard(guard.0.clone()),
            None => musq,
        }
    }

    /// Set the SQLite busy timeout.
    #[must_use]
    pub const fn busy_timeout(mut self, timeout: Duration) -> Self {
        self.busy_timeout = timeout;
        self
    }

    /// Set `PRAGMA cache_size` for pooled connections (negative values specify
    /// KiB).
    #[must_use]
    pub const fn cache_size_kib(mut self, cache_size_kib: i32) -> Self {
        self.cache_size_kib = cache_size_kib;
        self
    }

    /// Set `PRAGMA cache_size` for the dedicated writer connection (negative
    /// values specify KiB).
    #[must_use]
    pub const fn writer_cache_size_kib(mut self, writer_cache_size_kib: i32) -> Self {
        self.writer_cache_size_kib = writer_cache_size_kib;
        self
    }

    /// Set `PRAGMA wal_autocheckpoint` in pages on writable connections.
    #[must_use]
    pub const fn wal_autocheckpoint_pages(mut self, pages: u32) -> Self {
        self.wal_autocheckpoint_pages = pages;
        self
    }

    /// Set `PRAGMA mmap_size` in bytes.
    #[must_use]
    pub const fn mmap_size_bytes(mut self, mmap_size_bytes: u64) -> Self {
        self.mmap_size_bytes = mmap_size_bytes;
        self
    }

    /// Set the maximum number of pooled read connections.
    #[must_use]
    pub const fn max_connections(mut self, max_connections: u32) -> Self {
        self.max_connections = max_connections;
        self
    }

    /// Set the pool acquire timeout.
    #[must_use]
    pub const fn acquire_timeout(mut self, acquire_timeout: Duration) -> Self {
        self.acquire_timeout = acquire_timeout;
        self
    }

    /// Set the host-owned `PRAGMA application_id`.
    #[must_use]
    pub const fn application_id(mut self, application_id: i32) -> Self {
        self.application_id = Some(application_id);
        self
    }

    /// Set the host-owned `PRAGMA user_version`.
    #[must_use]
    pub const fn user_version(mut self, user_version: i32) -> Self {
        self.user_version = Some(user_version);
        self
    }

    /// Stamp `application_id` and `user_version` only on fresh databases,
    /// accepting existing databases with any header values.
    #[must_use]
    pub const fn stamp_header_if_fresh(mut self) -> Self {
        self.stamp_header_if_fresh = true;
        self
    }

    /// Require recursive triggers on each writer connection and use a read-only
    /// pool.
    #[must_use]
    pub const fn require_recursive_triggers(mut self) -> Self {
        self.require_recursive_triggers = true;
        self
    }

    /// Set the thread name for the lazy writer thread.
    #[must_use]
    pub fn writer_thread_name(mut self, name: impl Into<String>) -> Self {
        self.writer_thread_name = name.into();
        self
    }
}

/// Process-local identity of a live database handle.
///
/// Use this as a cache key only. It does not identify a file across opens.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Hash)]
pub struct DatabaseId(u64);

impl DatabaseId {
    /// Allocate a fresh identity without depending on a recyclable address.
    fn new() -> Self {
        static NEXT: AtomicU64 = AtomicU64::new(0);
        Self(
            NEXT.try_update(Ordering::Relaxed, Ordering::Relaxed, |next| {
                next.checked_add(1)
            })
            .expect("database instance IDs cannot be exhausted in one process"),
        )
    }
}

/// Shared inner state for a [`Database`] host.
#[derive(Debug)]
struct DatabaseInner {
    /// The pool and writer share this slot even when they use different
    /// settings.
    guard: GuardSlot,
    /// Stable across clones of this handle.
    id: DatabaseId,
    /// Canonical filesystem path of the database file.
    path: PathBuf,
    /// Shared connection pool for concurrent reads.
    pool: Pool,
    /// Lazy single-threaded FIFO writer (`None` for read-only handles).
    writer: Option<LazyWriter>,
    /// Query surfaces contributed by mounted or explicitly registered modules,
    /// keyed by `module_id` in registration order.
    surfaces: RwLock<IndexMap<String, QuerySurface>>,
    /// Whether this handle was opened with SQLite `immutable=1`.
    immutable: bool,
}

/// Arc-backed, cloneable SQLite database host.
///
/// `Database` pairs a shared [`Pool`] for concurrent reads with a lazy
/// single-threaded FIFO writer that serializes every write transaction onto one
/// dedicated SQLite connection.
#[derive(Debug, Clone)]
pub struct Database(Arc<DatabaseInner>);

impl Database {
    /// Install the first guard for this database, including its existing
    /// workers. Return `false` if another guard already occupies the slot.
    pub fn retain_lifetime_guard(&self, guard: Arc<dyn Send + Sync>) -> bool {
        self.0.guard.set(LifetimeGuard(guard)).is_ok()
    }

    /// Return whether this database already retains a guard.
    #[must_use]
    pub fn has_lifetime_guard(&self) -> bool {
        self.0.guard.get().is_some()
    }

    /// Open or create a writable database at `path` with canonical WAL
    /// bootstrap and `_musq_modules` registry initialization.
    pub async fn open(path: impl AsRef<Path>, options: DatabaseOptions) -> Result<Self> {
        let path = path.as_ref();
        ensure_parent_dir(path)?;
        bootstrap_new_wal_file(path, &options).await?;

        let musq = build_writable_musq(&options);
        let pool = musq.clone().open(path).await?;
        let canonical = fs::canonicalize(path).unwrap_or_else(|_| path.to_path_buf());
        Self::finish_writable_open(pool, canonical, musq, options).await
    }

    /// Open an existing SQLite database file writable without creating missing
    /// files or mutating absent, empty, non-SQLite, or header-mismatched files.
    ///
    /// Probes the file read-only first to verify SQLite validity and configured
    /// header expectations before opening the writable pool.
    pub async fn open_existing(path: impl AsRef<Path>, options: DatabaseOptions) -> Result<Self> {
        let path = path.as_ref();
        ensure_existing_nonempty_file(path)?;
        let canonical = fs::canonicalize(path).unwrap_or_else(|_| path.to_path_buf());
        probe_existing_sqlite(&canonical, &options).await?;

        let musq = build_writable_musq(&options).create_if_missing(false);
        let pool = musq.clone().open(&canonical).await?;
        Self::finish_writable_open(pool, canonical, musq, options).await
    }

    /// Initialize the writable database behind `pool`, and return a host whose
    /// writer opens `canonical` with `musq`. Close the pool on failure.
    async fn finish_writable_open(
        pool: Pool,
        canonical: PathBuf,
        musq: Musq,
        options: DatabaseOptions,
    ) -> Result<Self> {
        if let Err(err) = init_writable_database(&pool, &canonical, &options).await {
            pool.close().await;
            return Err(err);
        }

        let guard = musq.guard.clone();
        let pool = if options.require_recursive_triggers {
            // Keep writes on the guarded writer connection.
            pool.close().await;
            let mut read_musq = host_musq(&options)
                .read_only(true)
                .foreign_keys(true)
                .pragma("recursive_triggers", "ON");
            read_musq.guard = guard.clone();
            read_musq.open(&canonical).await?
        } else {
            pool
        };
        let writer_musq = musq
            .pragma("cache_size", &options.writer_cache_size_kib.to_string())
            .filename(&canonical);
        let writer = LazyWriter::new(
            writer_musq,
            options.writer_thread_name,
            options.require_recursive_triggers,
        );
        Ok(Self(Arc::new(DatabaseInner {
            guard,
            id: DatabaseId::new(),
            path: canonical,
            pool,
            writer: Some(writer),
            surfaces: RwLock::new(IndexMap::new()),
            immutable: false,
        })))
    }

    /// Open an existing database file read-only using default options.
    ///
    /// Does not enforce `application_id` or `user_version`, allowing read-only
    /// consumers to inspect any compatible SQLite database file.
    pub async fn open_read_only(path: impl AsRef<Path>, immutable: bool) -> Result<Self> {
        Self::open_read_only_with_options(path, immutable, DatabaseOptions::new()).await
    }

    /// Open an existing database file read-only with explicit
    /// [`DatabaseOptions`].
    ///
    /// An `immutable` open reads the main file alone, so it refuses a file
    /// whose write-ahead log holds frames, such as a database that a writer
    /// holds open: such a file is not an archive.
    pub async fn open_read_only_with_options(
        path: impl AsRef<Path>,
        immutable: bool,
        options: DatabaseOptions,
    ) -> Result<Self> {
        let path = path.as_ref();
        if !path.exists() {
            return Err(Error::Io(io::Error::new(
                io::ErrorKind::NotFound,
                format!("database file `{}` does not exist", path.display()),
            )));
        }
        if immutable {
            ensure_no_live_wal(path)?;
        }

        let musq = host_musq(&options).read_only(true).immutable(immutable);

        let guard = musq.guard.clone();
        let pool = musq.open(path).await?;
        let canonical = fs::canonicalize(path).unwrap_or_else(|_| path.to_path_buf());

        if let Err(err) = verify_header(&pool, &canonical, &options).await {
            pool.close().await;
            return Err(err);
        }

        Ok(Self(Arc::new(DatabaseInner {
            guard,
            id: DatabaseId::new(),
            path: canonical,
            pool,
            writer: None,
            surfaces: RwLock::new(IndexMap::new()),
            immutable,
        })))
    }

    /// Return the identity shared by all clones. A new open gets a new
    /// identity.
    #[must_use]
    pub fn instance_id(&self) -> DatabaseId {
        self.0.id
    }

    /// Return the shared read [`Pool`].
    #[must_use]
    pub fn pool(&self) -> &Pool {
        &self.0.pool
    }

    /// Return the canonical filesystem path of this database.
    #[must_use]
    pub fn path(&self) -> &Path {
        &self.0.path
    }

    /// Return `true` if this host was opened read-only.
    #[must_use]
    pub fn is_read_only(&self) -> bool {
        self.0.writer.is_none()
    }

    /// Return `true` if this host was opened with SQLite `immutable=1`.
    #[must_use]
    pub fn is_immutable(&self) -> bool {
        self.0.immutable
    }

    /// Execute `callback` inside an atomic `BEGIN IMMEDIATE` transaction on the
    /// lazy single-threaded FIFO writer connection.
    ///
    /// Commits when `callback` returns `Ok`, and rolls back cleanly when
    /// `callback` returns `Err` or panics. Returns [`Error::ReadOnly`] on
    /// read-only hosts.
    pub async fn write<F, R, E>(&self, callback: F) -> result::Result<R, E>
    where
        F: AsyncFnOnce(&mut Transaction<&mut Connection>) -> result::Result<R, E> + Send + 'static,
        R: Send + 'static,
        E: From<Error> + Send + 'static,
    {
        let Some(writer) = &self.0.writer else {
            return Err(E::from(Error::ReadOnly));
        };
        writer.run_tx(Commit::Settled, callback).await
    }

    /// Execute `callback` as [`Self::write`] does, with a durable commit: the
    /// commit syncs the write-ahead log to the disk, so that this transaction
    /// and each transaction committed before it survive a power loss.
    ///
    /// In WAL mode with `synchronous = NORMAL`, the setting of a writable
    /// host, a commit reaches the disk only at a later checkpoint. This write
    /// runs with `synchronous = FULL`, and the writer then takes its setting
    /// back. Unlike a `FULL` checkpoint, it waits for no reader and copies no
    /// page to the database file.
    ///
    /// `callback` must change at least one page, such as by an `UPDATE` that
    /// matches a row. A commit that changes no page appends no frame to the
    /// write-ahead log, so it syncs nothing, and the earlier commits stay as
    /// durable as they were.
    pub async fn write_durable<F, R, E>(&self, callback: F) -> result::Result<R, E>
    where
        F: AsyncFnOnce(&mut Transaction<&mut Connection>) -> result::Result<R, E> + Send + 'static,
        R: Send + 'static,
        E: From<Error> + Send + 'static,
    {
        let Some(writer) = &self.0.writer else {
            return Err(E::from(Error::ReadOnly));
        };
        writer.run_tx(Commit::Durable, callback).await
    }

    /// Mount a [`Module`] onto this writable database host.
    ///
    /// Enforces `DEPENDS_ON` ordering, unique `TABLE_PREFIX` ownership,
    /// `sqlite_schema` prefix and target-table checks, `PRAGMA
    /// defer_foreign_keys = ON` on upgrades, `PRAGMA foreign_key_check` after
    /// each install and upgrade, idempotency at matching schema version, and
    /// downgrade rejection. On success, records `module.query_surface()` on
    /// this host handle.
    ///
    /// A done mount, with `M` in `_musq_modules` at [`Module::SCHEMA_VERSION`],
    /// reads the registry through the read pool and queues no writer job. Each
    /// other mount queues a writer job, which decides again: an install, an
    /// upgrade, a refusal (such as a downgrade, a prefix mismatch, or a
    /// missing dependency), and a mount whose read of the registry failed.
    pub async fn mount<M: Module>(&self, module: M) -> Result<ModuleRecord> {
        if self.is_read_only() {
            return Err(Error::ReadOnly);
        }
        module::validate_module_identity(M::ID, M::TABLE_PREFIX)?;

        let surface = module.query_surface();
        let record = match module::done_mount_from_pool::<M>(&self.0.pool).await {
            Some(record) => record,
            None => {
                let meta_json = module.meta_json();
                self.write(async move |tx| module::mount_in_tx::<M>(tx, &meta_json).await)
                    .await?
            }
        };

        self.register_query_surface(M::ID, surface);
        Ok(record)
    }

    /// Atomically mount every module in `modules` onto this writable database
    /// host in a single write transaction.
    ///
    /// Validates every module identity up front. When every module is already
    /// installed in `_musq_modules` at its target [`Module::SCHEMA_VERSION`]
    /// with its dependencies and prefix intact, reads the registry through the
    /// read pool and queues no writer job. Otherwise runs one `BEGIN IMMEDIATE`
    /// transaction that mounts each module in order, enforcing `DEPENDS_ON`
    /// ordering, unique `TABLE_PREFIX` ownership, `sqlite_schema` ownership
    /// checks, `PRAGMA defer_foreign_keys = ON` on upgrades, and
    /// `PRAGMA foreign_key_check`.
    ///
    /// If any module fails validation, prefix checks, dependency checks,
    /// version checks, or DDL execution, the transaction rolls back completely
    /// and leaves `_musq_modules` and this handle's registered
    /// [`QuerySurface`]s unchanged. Every module's [`QuerySurface`] is
    /// registered together only after the transaction commits (or after an
    /// all-done read-pool check succeeds).
    ///
    /// Returns [`ModuleRecord`] values in the same order as `modules`, or
    /// [`Error::ReadOnly`] on read-only hosts.
    pub async fn mount_all(
        &self,
        modules: impl IntoIterator<Item = ModuleMount>,
    ) -> Result<Vec<ModuleRecord>> {
        if self.is_read_only() {
            return Err(Error::ReadOnly);
        }

        let modules: Vec<ModuleMount> = modules.into_iter().collect();
        for entry in &modules {
            module::validate_module_identity(entry.spec.meta.id, entry.spec.meta.table_prefix)?;
        }
        if modules.is_empty() {
            return Ok(Vec::new());
        }

        let mut specs = Vec::with_capacity(modules.len());
        let mut surfaces = Vec::with_capacity(modules.len());
        for entry in modules {
            surfaces.push((entry.spec.meta.id, entry.query_surface));
            specs.push(entry.spec);
        }

        let records = match module::done_mounts_from_pool(&self.0.pool, &specs).await {
            Some(records) => records,
            None => {
                self.write(async move |tx| module::mount_specs_in_tx(tx, &specs).await)
                    .await?
            }
        };

        self.register_query_surfaces(surfaces);
        Ok(records)
    }

    /// List all modules recorded in `_musq_modules`, ordered by `module_id`.
    ///
    /// Returns an empty vector if `_musq_modules` does not exist.
    pub async fn mounted_modules(&self) -> Result<Vec<ModuleRecord>> {
        module::list_modules_from_pool(&self.0.pool).await
    }

    /// Look up one module record by `module_id` in `_musq_modules`.
    pub async fn module_record(&self, module_id: &str) -> Result<Option<ModuleRecord>> {
        module::load_module_from_pool(&self.0.pool, module_id).await
    }

    /// Verify that module `M` is installed in `_musq_modules` with matching
    /// `TABLE_PREFIX` and an installed `schema_version` in
    /// `M::MIN_READ_VERSION..=M::SCHEMA_VERSION`.
    ///
    /// Works on both writable and read-only hosts regardless of host
    /// `application_id` or `user_version`.
    pub async fn verify_module<M: Module>(&self) -> Result<ModuleRecord> {
        module::verify_module_from_pool::<M>(&self.0.pool).await
    }

    /// Register or replace a [`QuerySurface`] associated with `module_id` on
    /// this host handle (for example after read-only module discovery).
    pub fn register_query_surface(&self, module_id: impl Into<String>, surface: QuerySurface) {
        let mut guard = self
            .0
            .surfaces
            .write()
            .unwrap_or_else(PoisonError::into_inner);
        guard.insert(module_id.into(), surface);
    }

    /// Register or replace every `(module_id, surface)` pair in `surfaces`
    /// under one write lock so readers never observe a partial batch.
    fn register_query_surfaces(
        &self,
        surfaces: impl IntoIterator<Item = (&'static str, QuerySurface)>,
    ) {
        let mut guard = self
            .0
            .surfaces
            .write()
            .unwrap_or_else(PoisonError::into_inner);
        for (module_id, surface) in surfaces {
            guard.insert(module_id.to_owned(), surface);
        }
    }

    /// List registered module IDs without granting access to their surfaces.
    #[must_use]
    pub fn registered_surface_ids(&self) -> Vec<String> {
        self.0
            .surfaces
            .read()
            .unwrap_or_else(PoisonError::into_inner)
            .keys()
            .cloned()
            .collect()
    }

    /// Select registered modules in the given order. A missing or repeated
    /// identifier fails the whole selection.
    pub fn query_surface(&self, modules: &[&str]) -> Result<QuerySurface> {
        if modules.is_empty() {
            return Err(surface::invalid());
        }
        let guard = self
            .0
            .surfaces
            .read()
            .unwrap_or_else(PoisonError::into_inner);
        let mut selected = Vec::with_capacity(modules.len());
        for (i, id) in modules.iter().enumerate() {
            if modules[..i].contains(id) {
                return Err(surface::invalid());
            }
            selected.push(guard.get(*id).ok_or_else(surface::invalid)?);
        }
        QuerySurface::union(selected)
    }

    /// Compact the database and publish a standalone archive after both
    /// SQLite checks pass. Keep the destination offline until publication ends.
    ///
    /// Sync the file before rename. On Unix, sync the destination directory
    /// afterward. [`Error::ArchivePublishedSyncFailed`] means the new archive
    /// is in place but may not survive a crash. Retain the source data.
    pub async fn export_archive(&self, dest_path: impl AsRef<Path>) -> Result<()> {
        let source = self.clone();
        archive::publish(
            self,
            dest_path.as_ref(),
            move |candidate| async move { source.pool().vacuum_into(candidate).await },
            |_, _| Box::pin(async { Ok(()) }),
        )
        .await
    }

    /// Populate an empty database, compact it and verify the standalone
    /// candidate in one read transaction. No source data enters the working
    /// database unless the callback writes it. Return the callback result
    /// after atomic replacement. Keep the destination offline throughout.
    /// An alias of the source or a destination with sidecars is refused.
    ///
    /// Sync the file before rename. On Unix, sync the destination directory
    /// afterward. [`Error::ArchivePublishedSyncFailed`] means the new archive
    /// is in place but may not survive a crash. Retain the source data.
    pub fn publish_selected<T, E, F>(
        &self,
        out: &Path,
        populate: impl FnOnce(Self) -> F + Send + 'static,
        verify: impl for<'a> FnOnce(
            &'a Connection,
            &'a T,
        )
            -> Pin<Box<dyn Future<Output = result::Result<(), E>> + Send + 'a>>
        + Send
        + 'static,
    ) -> ArchivePublication<T, E>
    where
        T: Send + Sync + 'static,
        E: From<Error> + Send + 'static,
        F: Future<Output = result::Result<T, E>> + Send,
    {
        archive::publish(
            self,
            out,
            move |candidate| archive::edit_candidate(None, candidate, populate),
            verify,
        )
    }

    /// Copy the whole source into a private working database before editing.
    /// Use this only when the export may include all source data.
    /// Verification and publication follow [`Self::publish_selected`].
    ///
    /// Sync the file before rename. On Unix, sync the destination directory
    /// afterward. [`Error::ArchivePublishedSyncFailed`] means the new archive
    /// is in place but may not survive a crash. Retain the source data.
    pub fn publish_copy<T, E, F>(
        &self,
        out: &Path,
        edit: impl FnOnce(Self) -> F + Send + 'static,
        verify: impl for<'a> FnOnce(
            &'a Connection,
            &'a T,
        )
            -> Pin<Box<dyn Future<Output = result::Result<(), E>> + Send + 'a>>
        + Send
        + 'static,
    ) -> ArchivePublication<T, E>
    where
        T: Send + Sync + 'static,
        E: From<Error> + Send + 'static,
        F: Future<Output = result::Result<T, E>> + Send,
    {
        let source = self.clone();
        archive::publish(
            self,
            out,
            move |candidate| archive::edit_candidate(Some(source), candidate, edit),
            verify,
        )
    }

    /// Close the dedicated writer (if started) and shut down the shared
    /// connection pool.
    pub async fn close(&self) -> Result<()> {
        let writer_res = match &self.0.writer {
            Some(writer) => writer.close(ShutdownMode::PreserveJournal).await,
            None => Ok(()),
        };
        self.0.pool.close().await;
        writer_res
    }

    /// Close the shared database and leave its data in one SQLite file.
    ///
    /// This operation requires a writable database opened with
    /// [`DatabaseOptions::require_recursive_triggers`] and an active writer
    /// connection. The caller must have exclusive use of the database file
    /// and must stop new work before calling this method.
    ///
    /// The read pool closes first. The writer drains queued writes, switches
    /// to DELETE journal mode, and closes even if the switch fails.
    /// Dropping the future after shutdown starts leaves the shutdown running.
    pub async fn close_standalone(&self) -> Result<()> {
        let db = self.clone();
        tokio::spawn(async move {
            let writer =
                db.0.writer
                    .as_ref()
                    .filter(|writer| writer.requires_recursive_triggers())
                    .ok_or_else(|| {
                        Error::Configuration(
                            "standalone close requires a guarded writable database".to_owned(),
                        )
                    })?;
            db.0.pool.close().await;
            writer.close(ShutdownMode::Standalone).await?;
            ensure_no_live_wal(db.path())
        })
        .await
        .map_err(|_| Error::WorkerCrashed)?
    }
}

/// Build the standard writable [`Musq`] configuration from [`DatabaseOptions`].
fn build_writable_musq(options: &DatabaseOptions) -> Musq {
    let musq = host_musq(options)
        .create_if_missing(true)
        .foreign_keys(true)
        .journal_mode(JournalMode::Wal)
        .synchronous(Synchronous::Normal)
        .pragma("wal_autocheckpoint", "0")
        .wal_delta_checkpoint_pages(options.wal_autocheckpoint_pages);
    if options.require_recursive_triggers {
        musq.pragma("recursive_triggers", "ON")
    } else {
        musq
    }
}

/// Return the settings that each host, writable or read-only, takes from
/// `options`: timeouts, pool size, and cache tuning.
fn host_musq(options: &DatabaseOptions) -> Musq {
    options
        .configuration()
        .busy_timeout(options.busy_timeout)
        .max_connections(options.max_connections)
        .acquire_timeout(options.acquire_timeout)
        .pragma("temp_store", "MEMORY")
        .pragma("cache_size", &options.cache_size_kib.to_string())
        .pragma("mmap_size", &options.mmap_size_bytes.to_string())
}

/// Create parent directories for `path` when needed.
fn ensure_parent_dir(path: &Path) -> Result<()> {
    if let Some(parent) = path.parent()
        && !parent.as_os_str().is_empty()
    {
        fs::create_dir_all(parent)?;
    }
    Ok(())
}

/// Apply `page_size = 4096`, `auto_vacuum = INCREMENTAL`, and
/// `journal_mode = WAL` to a brand-new database file before its first page is
/// written.
async fn bootstrap_new_wal_file(path: &Path, options: &DatabaseOptions) -> Result<()> {
    let existed = fs::metadata(path).is_ok_and(|meta| meta.len() > 0);
    if existed {
        return Ok(());
    }

    let bootstrap = options
        .configuration()
        .create_if_missing(true)
        .busy_timeout(options.busy_timeout)
        .page_size(4096)
        .auto_vacuum(AutoVacuum::Incremental)
        .max_connections(1)
        .open(path)
        .await?;
    let wal_res = query("PRAGMA journal_mode = WAL").execute(&bootstrap).await;
    bootstrap.close().await;
    wal_res?;
    Ok(())
}

/// Return `true` when the read pool already shows an initialized database
/// (with `_musq_modules` present and header fields compatible with `options`),
/// avoiding a `BEGIN IMMEDIATE` write lock behind an active writer.
///
/// Return `false` whenever initialization or authoritative validation must run
/// inside `BEGIN IMMEDIATE`: a fresh database, missing `_musq_modules`, a
/// header mismatch, or a read failure.
async fn writable_database_ready(pool: &Pool, path: &Path, options: &DatabaseOptions) -> bool {
    let Ok(mut conn) = pool.acquire().await else {
        return false;
    };
    let Ok(tx) = conn.begin_with(TransactionBehavior::Deferred).await else {
        return false;
    };
    let ready = async {
        if !module::modules_table_exists(&*tx).await? {
            return Ok(false);
        }
        Ok::<bool, Error>(verify_header(&*tx, path, options).await.is_ok())
    }
    .await;
    tx.rollback().await.ok();
    ready.unwrap_or(false)
}

/// Verify or stamp host header fields and ensure `_musq_modules` exists.
async fn init_writable_database(pool: &Pool, path: &Path, options: &DatabaseOptions) -> Result<()> {
    if writable_database_ready(pool, path, options).await {
        return Ok(());
    }
    let mut conn = pool.acquire().await?;
    let tx = conn.begin_with(TransactionBehavior::Immediate).await?;

    let app_id: i32 = query_scalar("PRAGMA application_id")
        .fetch_one(&*tx)
        .await?;
    let user_ver: i32 = query_scalar("PRAGMA user_version").fetch_one(&*tx).await?;
    let table_count: i64 = query_scalar(
        "SELECT COUNT(*) FROM sqlite_schema WHERE type = 'table' AND name NOT LIKE 'sqlite_%'",
    )
    .fetch_one(&*tx)
    .await?;

    let is_fresh = app_id == 0 && user_ver == 0 && table_count == 0;
    if is_fresh {
        if let Some(expected_app) = options.application_id {
            query(&format!("PRAGMA application_id = {expected_app}"))
                .execute(&*tx)
                .await?;
        }
        if let Some(expected_ver) = options.user_version {
            query(&format!("PRAGMA user_version = {expected_ver}"))
                .execute(&*tx)
                .await?;
        }
    } else if !options.stamp_header_if_fresh
        && let Err(err) = check_header_match(path, app_id, user_ver, options)
    {
        tx.rollback().await.ok();
        return Err(err);
    }

    query(CREATE_MODULES_TABLE_SQL).execute(&*tx).await?;
    tx.commit().await?;
    Ok(())
}

/// Verify configured host header fields through `executor`. Nothing is read
/// when `options` stamps a fresh header or expects no header value.
async fn verify_header(
    executor: impl QueryExecutor + Copy,
    path: &Path,
    options: &DatabaseOptions,
) -> Result<()> {
    if options.stamp_header_if_fresh
        || (options.application_id.is_none() && options.user_version.is_none())
    {
        return Ok(());
    }
    let app_id: i32 = query_scalar("PRAGMA application_id")
        .fetch_one(executor)
        .await?;
    let user_ver: i32 = query_scalar("PRAGMA user_version")
        .fetch_one(executor)
        .await?;
    check_header_match(path, app_id, user_ver, options)
}

/// Validate stored `application_id` and `user_version` against configured
/// expectations.
fn check_header_match(
    path: &Path,
    app_id: i32,
    user_ver: i32,
    options: &DatabaseOptions,
) -> Result<()> {
    if let Some(expected_app) = options.application_id
        && app_id != expected_app
    {
        return Err(Error::IncompatibleFormat {
            path: path.to_path_buf(),
            reason: format!("expected application_id={expected_app:#x}, got {app_id:#x}"),
        });
    }
    if let Some(expected_ver) = options.user_version
        && user_ver != expected_ver
    {
        return Err(Error::IncompatibleFormat {
            path: path.to_path_buf(),
            reason: format!("expected user_version={expected_ver}, got {user_ver}"),
        });
    }
    Ok(())
}

/// Verify that `path` exists, is a regular file, and is non-empty.
pub fn ensure_existing_file(path: &Path) -> Result<u64> {
    let meta = fs::metadata(path)?;
    if !meta.is_file() {
        return Err(Error::Configuration(format!(
            "database path `{}` is not a regular file",
            path.display()
        )));
    }
    Ok(meta.len())
}

/// Verify that `path` exists as a non-empty regular file.
fn ensure_existing_nonempty_file(path: &Path) -> Result<()> {
    if ensure_existing_file(path)? == 0 {
        return Err(Error::IncompatibleFormat {
            path: path.to_path_buf(),
            reason: "database file is empty".to_owned(),
        });
    }
    Ok(())
}

/// Open a one-connection read-only pool on `path`, to probe the file without
/// writing to it.
async fn open_probe(path: &Path, options: &DatabaseOptions) -> Result<Pool> {
    options
        .configuration()
        .read_only(true)
        .busy_timeout(options.busy_timeout)
        .max_connections(1)
        .acquire_timeout(options.acquire_timeout)
        .open(path)
        .await
}

/// Probe an existing database read-only to confirm it is a readable SQLite file
/// whose headers satisfy `options`, without mutating the file on disk.
async fn probe_existing_sqlite(path: &Path, options: &DatabaseOptions) -> Result<()> {
    let probe = open_probe(path, options).await?;
    let check = async {
        let _: i64 = query_scalar("SELECT COUNT(*) FROM sqlite_schema")
            .fetch_one(&probe)
            .await?;
        verify_header(&probe, path, options).await
    }
    .await;
    probe.close().await;
    check
}

/// Probe an existing database read-only to confirm module `M` is installed and
/// headers satisfy `options`, without creating or mutating any file on disk.
pub async fn probe_existing_with_module<M: Module>(
    path: &Path,
    options: &DatabaseOptions,
) -> Result<()> {
    if ensure_existing_file(path)? == 0 {
        return Err(Error::Module(crate::ModuleError::NotInstalled {
            module_id: M::ID.to_owned(),
        }));
    }
    let probe = open_probe(path, options).await?;
    let check = async {
        module::verify_module_from_pool::<M>(&probe).await?;
        verify_header(&probe, path, options).await
    }
    .await;
    probe.close().await;
    check
}

/// Refuse an immutable open when `path` has a live `-wal` or `-shm` sidecar.
///
/// SQLite reads an `immutable=1` database from its main file alone and ignores
/// write-ahead log sidecars. Open without `immutable`, or checkpoint and export
/// a standalone archive first.
pub fn ensure_no_live_wal(path: &Path) -> Result<()> {
    let wal = sidecar_path(path, "-wal");
    let shm = sidecar_path(path, "-shm");
    if wal.exists() || shm.exists() {
        return Err(Error::Configuration(format!(
            "immutable=true is not permitted for live WAL database `{}`: open without \
             `immutable`, or checkpoint and export a standalone archive first",
            path.display()
        )));
    }
    Ok(())
}

/// Compute a SQLite sidecar path without requiring UTF-8 filenames.
fn sidecar_path(path: &Path, suffix: &str) -> PathBuf {
    let mut os = OsString::from(path.as_os_str());
    os.push(suffix);
    PathBuf::from(os)
}
