//! Bounded SQL sandboxes and multi-file `fleet_query`.

use std::{
    path::{Path, PathBuf},
    result::Result as StdResult,
    sync::{Arc, Mutex, OnceLock, PoisonError},
    time::{Duration, Instant},
};

use super::{
    Database, FileIdentity, GuardSlot, PinnedFile, SchemaCatalog, catalog::CatalogSource,
    ensure_no_live_wal, surface::QuerySurface,
};
#[cfg(test)]
use crate::work::format_timeout_seconds;
use crate::{
    ActionCode, AuthResult, BindingError, Connection, Error, Musq, QueryCompletion, QueryLimits,
    QueryPart, Result, SandboxBindings, SandboxCancellation, SandboxDenial, SandboxError,
    SandboxFailure, SandboxFailureKind, SandboxLimits, SandboxRejection, SandboxRow, SandboxStage,
    SandboxWork, SandboxWorkLimits, SqlTokenKind, SqliteLimit, StatementStats, TransactionBehavior,
    Value,
    bindings::Style,
    bounded::{CappedRows, ReadMode},
    error::PrimaryErrCode,
    json_query_cost, limits, query, query_as, quote_identifier, sql_tokens,
    sqlite::{connection::worker::WorkerSession, table},
    work::timeout_error,
};

/// Checked declaration installation and recording authorizer.
mod declarations;
mod diagnostics;
pub use diagnostics::SurfaceDiagnostic;
/// Public facts for selected projections.
mod facts;
mod private;
mod search;
mod session;
mod writable;
pub use declarations::Selection;
pub use search::{SearchCorpus, SearchFragments, SearchPage, SearchSource, SearchTokenizer};
pub use session::ReadSession;
pub use writable::WritableSandbox;

/// Start a tracked read transaction and force SQLite to acquire its snapshot.
async fn pin(conn: &Connection) -> Result<()> {
    conn.worker
        .batch(|session| {
            session.begin_sync(TransactionBehavior::Deferred)?;
            session.query_oneshot_sync("SELECT 1 FROM main.sqlite_schema LIMIT 1", |stmt| {
                let _ = stmt.step()?;
                Ok(())
            })?;
            verify_snapshot_sync(session)?;
            // A hook can replace a read transaction with another read
            // transaction. Keep a tracked savepoint across resolution and setup
            // to detect this.
            session.begin_sync(TransactionBehavior::Deferred)
        })
        .await
}

/// TEMP writes can hide a lost main read in the aggregate lock state.
async fn verify_snapshot(conn: &Connection) -> Result<()> {
    conn.worker
        .batch(|session| verify_snapshot_sync(session))
        .await
}

/// Synchronous version of [`verify_snapshot`] running on the worker thread.
fn verify_snapshot_sync(session: &WorkerSession) -> Result<()> {
    if session.is_autocommit_sync()
        || session.transaction_state_sync(true)? != crate::TxnState::Read
    {
        return Err(rejected(SandboxRejection::Surface));
    }
    Ok(())
}

/// Default maximum rows returned by [`ReadOnlySandbox::query`] and
/// [`fleet_query`].
pub const DEFAULT_SANDBOX_MAX_ROWS: usize = 1_000;
/// Default maximum estimated output bytes returned by
/// [`ReadOnlySandbox::query`] and [`fleet_query`].
pub const DEFAULT_SANDBOX_MAX_BYTES: usize = 4 * 1024 * 1024;
/// The longest wait of a sandbox connection for a lock. A shorter timeout of
/// the query bounds it too.
const DEFAULT_BUSY_TIMEOUT: Duration = Duration::from_secs(5);

/// Default timeout of a sandboxed query.
pub const DEFAULT_SANDBOX_TIMEOUT: Duration = Duration::from_secs(10);

/// Built-in allowlist of safe read-only SQL scalar, operator, aggregate, and
/// window functions.
const BUILTIN_ALLOWED_FUNCTIONS: &[&str] = &[
    "->",
    "->>",
    "abs",
    "avg",
    "char",
    "coalesce",
    "concat",
    "concat_ws",
    "count",
    "cume_dist",
    "date",
    "datetime",
    "dense_rank",
    "first_value",
    "format",
    "glob",
    "group_concat",
    "hex",
    "ifnull",
    "iif",
    "instr",
    "json",
    "json_array",
    "json_array_length",
    "json_error_position",
    "json_extract",
    "json_group_array",
    "json_group_object",
    "json_object",
    "json_quote",
    "json_type",
    "json_valid",
    "julianday",
    "lag",
    "last_value",
    "lead",
    "length",
    "like",
    "lower",
    "ltrim",
    "max",
    "min",
    "nth_value",
    "ntile",
    "nullif",
    "octet_length",
    "percent_rank",
    "printf",
    "rank",
    "replace",
    "round",
    "row_number",
    "rtrim",
    "sign",
    "strftime",
    "string_agg",
    "substr",
    "substring",
    "sum",
    "time",
    "timediff",
    "total",
    "trim",
    "typeof",
    "unicode",
    "unhex",
    "unistr",
    "unistr_quote",
    "unixepoch",
    "upper",
];

/// Built-in allowlist of safe read-only SQLite table-valued functions
/// (eponymous virtual tables).
const BUILTIN_ALLOWED_TABLE_FUNCTIONS: &[&str] =
    &["json_each", "json_tree", "jsonb_each", "jsonb_tree"];

/// Bounds and runtime limits for [`ReadOnlySandbox::query`] and
/// [`fleet_query`]. Each per-statement SQLite limit must be positive.
/// A request above the ceiling in [`SandboxLimits`] uses the ceiling.
#[derive(Debug, Clone)]
pub struct SandboxQueryOptions {
    /// Require distinct case-sensitive result names, including on empty
    /// results.
    pub unique_names: bool,
    /// Require exactly one result column, including on empty results.
    pub single_column: bool,
    /// Cost of each result part. See [`Self::cost`].
    pub cost: for<'a> fn(QueryPart<'a>) -> Option<usize>,
    /// Maximum number of rows returned.
    pub max_rows: usize,
    /// Maximum cumulative estimated output bytes.
    pub max_bytes: usize,
    /// Timeout of a query from its start, over each of its statements,
    /// enforced by `sqlite3_progress_handler`.
    pub timeout: Duration,
    /// Host work limits across setup, statements and callbacks.
    pub work_limits: SandboxWorkLimits,
    /// Optional host cancellation signal.
    pub cancellation: Option<SandboxCancellation>,
    /// `SQLITE_LIMIT_LENGTH` cap in bytes.
    pub limit_length: u32,
    /// `SQLITE_LIMIT_SQL_LENGTH` cap in bytes.
    pub limit_sql_length: u32,
    /// `SQLITE_LIMIT_EXPR_DEPTH` cap.
    pub limit_expr_depth: u32,
    /// `SQLITE_LIMIT_COMPOUND_SELECT` cap.
    pub limit_compound_select: u32,
    /// Optional lower cap on compiled instructions for each caller statement.
    /// Setup retains the connection limit in [`SandboxLimits::vdbe_ops`].
    pub limit_vdbe_ops: Option<u32>,
    /// SQLite `PRAGMA cache_size` value (negative = KiB; default `-8192`).
    pub cache_size_kib: i32,
    /// Open connections with SQLite `immutable=1` in [`fleet_query`].
    pub immutable: bool,
    /// SQLite connection limits for each file in [`fleet_query`].
    /// Defaults to [`SandboxLimits::ordinary_file`].
    pub fleet_limits: SandboxLimits,
}

impl Default for SandboxQueryOptions {
    fn default() -> Self {
        Self::new()
    }
}

impl SandboxQueryOptions {
    /// A statement can tighten the limits chosen for its session.
    fn capped_by(&self, cap: &Self) -> Self {
        Self {
            max_rows: self.max_rows.min(cap.max_rows),
            max_bytes: self.max_bytes.min(cap.max_bytes),
            timeout: self.timeout.min(cap.timeout),
            limit_length: self.limit_length.min(cap.limit_length),
            limit_sql_length: self.limit_sql_length.min(cap.limit_sql_length),
            limit_expr_depth: self.limit_expr_depth.min(cap.limit_expr_depth),
            limit_compound_select: self.limit_compound_select.min(cap.limit_compound_select),
            limit_vdbe_ops: self
                .limit_vdbe_ops
                .into_iter()
                .chain(cap.limit_vdbe_ops)
                .min(),
            ..self.clone()
        }
    }

    /// Construct default [`SandboxQueryOptions`].
    #[must_use]
    pub const fn new() -> Self {
        Self {
            unique_names: false,
            single_column: false,
            cost: json_query_cost,
            max_rows: DEFAULT_SANDBOX_MAX_ROWS,
            max_bytes: DEFAULT_SANDBOX_MAX_BYTES,
            timeout: DEFAULT_SANDBOX_TIMEOUT,
            work_limits: SandboxWorkLimits::DEFAULT,
            cancellation: None,
            limit_length: limits::VALUE_BYTES,
            limit_sql_length: limits::SQL_BYTES,
            limit_expr_depth: limits::EXPR_DEPTH,
            limit_compound_select: limits::COMPOUND_TERMS,
            limit_vdbe_ops: None,
            cache_size_kib: -8192,
            immutable: false,
            fleet_limits: SandboxLimits::ordinary_file(),
        }
    }

    /// Set the cumulative work limits for this operation.
    #[must_use]
    pub const fn work_limits(mut self, limits: SandboxWorkLimits) -> Self {
        self.work_limits = limits;
        self
    }

    /// Stop waiting and interrupt SQLite when the host cancels this token.
    #[must_use]
    pub fn cancellation(mut self, token: SandboxCancellation) -> Self {
        self.cancellation = Some(token);
        self
    }

    /// Require unique output names when encoding rows as objects.
    #[must_use]
    pub const fn unique_names(mut self, required: bool) -> Self {
        self.unique_names = required;
        self
    }

    /// Require exactly one output column for a scalar read.
    #[must_use]
    pub const fn single_column(mut self, required: bool) -> Self {
        self.single_column = required;
        self
    }

    /// Bound the encoded result with a synchronous function on the SQLite
    /// worker. Charge the envelope, each column, each row and each cell,
    /// including keys, separators and encoding overhead. Return `None` on
    /// overflow. The default is [`json_query_cost`]. Native memory is bounded
    /// separately.
    #[must_use]
    pub const fn cost(mut self, cost: for<'a> fn(QueryPart<'a>) -> Option<usize>) -> Self {
        self.cost = cost;
        self
    }

    /// Set the maximum row cap.
    #[must_use]
    pub const fn max_rows(mut self, max_rows: usize) -> Self {
        self.max_rows = max_rows;
        self
    }

    /// Set the maximum output byte cap.
    #[must_use]
    pub const fn max_bytes(mut self, max_bytes: usize) -> Self {
        self.max_bytes = max_bytes;
        self
    }

    /// Set the timeout of a query.
    #[must_use]
    pub const fn timeout(mut self, timeout: Duration) -> Self {
        self.timeout = timeout;
        self
    }

    /// Set `SQLITE_LIMIT_LENGTH`.
    #[must_use]
    pub const fn limit_length(mut self, limit_length: u32) -> Self {
        self.limit_length = limit_length;
        self
    }

    /// Set `SQLITE_LIMIT_SQL_LENGTH`.
    #[must_use]
    pub const fn limit_sql_length(mut self, limit_sql_length: u32) -> Self {
        self.limit_sql_length = limit_sql_length;
        self
    }

    /// Set `SQLITE_LIMIT_EXPR_DEPTH`.
    #[must_use]
    pub const fn limit_expr_depth(mut self, limit_expr_depth: u32) -> Self {
        self.limit_expr_depth = limit_expr_depth;
        self
    }

    /// Set `SQLITE_LIMIT_COMPOUND_SELECT`.
    #[must_use]
    pub const fn limit_compound_select(mut self, limit_compound_select: u32) -> Self {
        self.limit_compound_select = limit_compound_select;
        self
    }

    /// Lower `SQLITE_LIMIT_VDBE_OP` for both passes of the caller statement.
    #[must_use]
    pub const fn limit_vdbe_ops(mut self, limit: u32) -> Self {
        self.limit_vdbe_ops = Some(limit);
        self
    }

    /// Set the limits on each [`fleet_query`] connection. Use
    /// [`SandboxLimits::default`] for known application schemas.
    #[must_use]
    pub const fn fleet_limits(mut self, limits: SandboxLimits) -> Self {
        self.fleet_limits = limits;
        self
    }

    /// Set whether [`fleet_query`] opens files with `immutable=1`.
    #[must_use]
    pub const fn immutable(mut self, immutable: bool) -> Self {
        self.immutable = immutable;
        self
    }
}

/// Tabular result returned by [`ReadOnlySandbox::query`] and [`fleet_query`].
#[derive(Debug, Clone)]
pub struct SandboxQueryResult {
    /// Host diagnostics for setup and all queried files. Never return these
    /// counters to the SQL author. They can reveal private row counts and
    /// schema details.
    pub stats: StatementStats,
    /// Column names in result order.
    pub columns: Vec<String>,
    /// Rows of SQLite values in column order.
    pub rows: Vec<Vec<Value>>,
    /// Whether all matching rows fit the result.
    pub completion: QueryCompletion,
    /// Charged output cost, including metadata.
    pub estimated_bytes: usize,
    /// Total time since the operation started.
    pub elapsed: Duration,
    /// Effective bounds on this result.
    pub limits: QueryLimits,
}

/// Summary metadata for one allowlisted view exposed by a [`ReadOnlySandbox`].
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct SandboxTableInfo {
    /// Allowlisted view name.
    pub name: String,
    /// Optional host-supplied description of the view.
    pub description: Option<String>,
    /// Number of columns projected by the view.
    pub column_count: usize,
}

/// Metadata for one projected column of an allowlisted [`ReadOnlySandbox`]
/// view.
#[derive(Debug, Clone, PartialEq, Eq, Hash)]
pub struct SandboxColumnInfo {
    /// Projected column name.
    pub name: String,
    /// Declared SQLite column type propagated by the view, or `None` for
    /// untyped expressions.
    pub data_type: Option<String>,
    /// Optional host-supplied description of the column.
    pub description: Option<String>,
}

mod inventory;
pub use inventory::{JoinCardinality, SandboxFunctionInfo, SandboxJoin, SurfaceInventory};

/// Detailed schema metadata for one allowlisted view exposed by a
/// [`ReadOnlySandbox`].
#[derive(Debug, Clone, PartialEq, Eq, Hash)]
pub struct SandboxTableSchema {
    /// Allowlisted view name.
    pub name: String,
    /// Optional host-supplied description of the view.
    pub description: Option<String>,
    /// Projected columns in result order.
    pub columns: Vec<SandboxColumnInfo>,
    /// Relation kind (table, view, computed or table_function).
    pub kind: String,
    /// Whether each column permits NULL, in result order. None means unknown.
    pub nullable: Vec<Option<bool>>,
    /// Complete visible primary key in constraint order.
    pub primary_key: Vec<String>,
    /// Complete unconditional unique keys other than the primary key.
    pub unique_keys: Vec<Vec<String>>,
    /// Complete physical and documented relationships in both directions.
    pub joins: Vec<SandboxJoin>,
    /// Public table shape. The implementation and its dependencies stay
    /// private.
    pub sql: String,
}

/// Resolution state captured when a [`ReadOnlySandbox`] is constructed.
#[derive(Debug, Clone)]
enum SandboxTarget {
    /// Canonical path and on-disk file identity verified at construction.
    Pinned(PinnedFile),
    /// The path could not be canonicalized to a regular file at construction;
    /// every subsequent open fails closed.
    Unpinned,
}

/// Hardened read-only SQL sandbox over a composed [`QuerySurface`].
///
/// Each [`Self::query`] call opens a fresh unpooled read-only SQLite
/// connection with `SQLITE_OPEN_NOFOLLOW`, canonical-path and [`FileIdentity`]
/// verification around open and after read-snapshot acquisition,
/// `SQLITE_DBCONFIG_DEFENSIVE`, `trusted_schema = OFF`,
/// `PRAGMA query_only = ON`, `SqliteLimit` caps, `statement_timeout`,
/// `TEMP` views, pre-authorizer `prepare_hooks`, and a strict SQLite
/// authorizer blocking `_musq_modules`, `sqlite_*` catalog tables, unexposed
/// base tables, writes, PRAGMAs, and `ATTACH`.
///
/// Path-based checks detect persistent file replacements and symbolic-link
/// redirections across opens and assume untrusted principals do not control
/// ancestor directories of the pinned path. When `immutable` is `false`,
/// SQLite opens `-wal` and `-shm` sidecars beside the canonical path on the
/// first read transaction; use `immutable = true` for standalone archive files
/// where sidecars must not be consulted.
///
/// Musq suppresses statement logs and SQLite compiler error logs. Hosts must
/// leave the process-wide SQLite log callback disabled. Runtime errors and
/// automatic index warnings can contain SQL text or private object names.
#[derive(Debug, Clone)]
pub struct ReadOnlySandbox {
    /// Keep the source reservation while the sandbox can open new connections.
    guard: GuardSlot,
    /// Target database file path (canonical when pinned).
    path: PathBuf,
    /// Pinned canonical path and on-disk identity enforced on every open.
    target: SandboxTarget,
    /// Open SQLite connection with `immutable=1`.
    immutable: bool,
    /// Host policy for schema loading, trusted setup and caller SQL.
    limits: SandboxLimits,
    /// Composed query surface for this sandbox.
    surface: QuerySurface,
}

impl ReadOnlySandbox {
    /// Check the full declaration, then its selected public interface when
    /// narrowed. Run the same loader and SQLite checks as an ordinary reader.
    /// Diagnostics can reveal private schema details. Never return them to
    /// users of the sandbox.
    pub async fn validate(
        &self,
        options: &SandboxQueryOptions,
    ) -> StdResult<(), SurfaceDiagnostic> {
        let diagnostic = Arc::new(OnceLock::new());
        let error = |e| {
            diagnostic
                .get()
                .cloned()
                .unwrap_or_else(|| SurfaceDiagnostic::from(e))
        };
        let (_, narrowed) = self
            .inspect_selection(options, Some(diagnostic.clone()), true)
            .await
            .map_err(error)?;
        if narrowed {
            self.inspect_selection(options, Some(diagnostic.clone()), false)
                .await
                .map_err(error)?;
        }
        Ok(())
    }

    /// Build and search a fresh private index on a dedicated read-only
    /// snapshot. Bind `terms` as an FTS5 MATCH expression. The host quotes
    /// literal words. `offset` skips ranked hits. Result limits apply to the
    /// remaining rows.
    ///
    /// `authorize` must check the host's current grant for the supplied
    /// selection before indexing, counting, ranking and release. Use the
    /// cancellation signal to interrupt a long stage. No index or cursor
    /// survives this call.
    pub async fn search<'a>(
        &self,
        corpus: impl Into<SearchSource<'a>>,
        terms: &str,
        offset: u64,
        options: &SandboxQueryOptions,
        authorize: impl Fn(&Selection) -> Result<()>,
    ) -> Result<SearchPage> {
        search::search(self, corpus.into(), terms, offset, options, authorize).await
    }

    /// Pin the source before resolving membership. Share the selection, clock,
    /// cancellation signal and cumulative work limits across all calls. Row
    /// and encoded byte limits apply to each result.
    ///
    /// The timeout bounds the entire session, including time between calls.
    /// Refresh hooks run under query-only mode and cannot write to TEMP.
    /// Hooks must preserve the transaction. Function hooks must support
    /// repeated installation, including an empty hint for setup and cleanup.
    /// Put persistent TEMP view definitions in
    /// [crate::QuerySurface::with_temp_view].
    pub async fn read_session(&self, options: &SandboxQueryOptions) -> Result<ReadSession> {
        session::read_session(self, options).await
    }

    /// Select exactly the given registered modules of `db`.
    pub fn new(db: &Database, modules: &[&str]) -> Result<Self> {
        Self::for_database(db, db.query_surface(modules)?)
    }

    /// Keep the host guard alive across validation and ordinary queries.
    pub(super) fn for_database(db: &Database, surface: QuerySurface) -> Result<Self> {
        let pinned = PinnedFile::pin_path(db.path(), db.is_immutable())
            .map_err(|_| Error::Sandbox(SandboxError::TargetChanged))?;

        Ok(Self {
            guard: db.0.guard.clone(),
            path: pinned.canonical_path().to_path_buf(),
            target: SandboxTarget::Pinned(pinned),
            limits: SandboxLimits::default(),
            immutable: db.is_immutable(),
            surface,
        })
    }

    /// Discover the ordinary user tables of an independently authorized file.
    ///
    /// Pass None for every eligible table or a nonempty list of distinct table
    /// names. Discovery uses [`SandboxLimits::ordinary_file`]. Later reads
    /// check the selected column shapes in their own snapshot. New tables
    /// remain outside the selection. The host must still check access to the
    /// file.
    pub async fn for_file(
        path: impl Into<PathBuf>,
        immutable: bool,
        selection: Option<Vec<String>>,
        options: &SandboxQueryOptions,
    ) -> Result<Self> {
        let sandbox = Self::from_surface(path, immutable, QuerySurface::new())
            .limits(SandboxLimits::ordinary_file());
        Self::discover_file(sandbox, selection, options).await
    }

    /// Discover the ordinary user tables of a file whose on-disk
    /// [`FileIdentity`] was already captured during host authorization.
    ///
    /// Fails closed with [`SandboxError::TargetChanged`] if `path` no longer
    /// resolves to a regular file with `identity` before discovery opens it.
    pub async fn for_file_pinned(
        path: impl Into<PathBuf>,
        immutable: bool,
        selection: Option<Vec<String>>,
        identity: FileIdentity,
        options: &SandboxQueryOptions,
    ) -> Result<Self> {
        let sandbox = Self::from_surface_pinned(path, immutable, QuerySurface::new(), identity)?
            .limits(SandboxLimits::ordinary_file());
        Self::discover_file(sandbox, selection, options).await
    }

    /// Populate `sandbox` with the discovered ordinary-table surface.
    async fn discover_file(
        mut sandbox: Self,
        selection: Option<Vec<String>>,
        options: &SandboxQueryOptions,
    ) -> Result<Self> {
        let work = SandboxWork::new(options);
        work.run(async {
            let mut conn = sandbox.open_conn(options, &work).await?;
            let outcome = async {
                let tx = conn.begin_with(TransactionBehavior::Deferred).await?;
                let catalog = SchemaCatalog::read_pinned(&tx, CatalogSource::File).await?;
                sandbox.require_pinned()?.verify()?;
                tx.rollback().await?;
                Result::Ok(catalog)
            }
            .await;
            conn.close().await?;
            let catalog = outcome?;
            work.check()?;
            sandbox.surface = catalog.file_surface(selection.as_deref())?;
            Ok(sandbox)
        })
        .await
        .map_err(|err| redact_sqlite(err, SandboxStage::Setup, None))
    }

    /// Create a [`ReadOnlySandbox`] for `path` using an explicit
    /// [`QuerySurface`].
    ///
    /// Canonicalizes `path` and pins its on-disk [`FileIdentity`] immediately.
    /// If `path` cannot be resolved to a regular file at construction time,
    /// subsequent opens fail closed.
    #[must_use]
    pub fn from_surface(path: impl Into<PathBuf>, immutable: bool, surface: QuerySurface) -> Self {
        let raw_path = path.into();
        match PinnedFile::pin_path(&raw_path, immutable) {
            Ok(pinned) => Self {
                guard: GuardSlot::default(),
                path: pinned.canonical_path().to_path_buf(),
                target: SandboxTarget::Pinned(pinned),
                limits: SandboxLimits::default(),
                immutable,
                surface,
            },
            Err(_) => Self {
                guard: GuardSlot::default(),
                path: raw_path,
                target: SandboxTarget::Unpinned,
                limits: SandboxLimits::default(),
                immutable,
                surface,
            },
        }
    }

    /// Create a [`ReadOnlySandbox`] for `path` using an explicit
    /// [`QuerySurface`] and an already-authorized [`FileIdentity`].
    ///
    /// Fails closed with [`SandboxError::TargetChanged`] if `path` does not
    /// resolve to a regular file matching `identity`.
    pub fn from_surface_pinned(
        path: impl Into<PathBuf>,
        immutable: bool,
        surface: QuerySurface,
        identity: FileIdentity,
    ) -> Result<Self> {
        let raw_path = path.into();
        let pinned = PinnedFile::with_identity(&raw_path, identity, immutable)?;
        Ok(Self {
            guard: GuardSlot::default(),
            path: pinned.canonical_path().to_path_buf(),
            target: SandboxTarget::Pinned(pinned),
            limits: SandboxLimits::default(),
            immutable,
            surface,
        })
    }

    /// Return the pinned on-disk [`FileIdentity`], if this sandbox resolved its
    /// target at construction time.
    #[must_use]
    pub const fn identity(&self) -> Option<FileIdentity> {
        match &self.target {
            SandboxTarget::Pinned(pinned) => Some(pinned.identity()),
            SandboxTarget::Unpinned => None,
        }
    }

    /// Set the host limits for queries and discovery. Select
    /// [`SandboxLimits::ordinary_file`] for files without a known schema.
    #[must_use]
    pub const fn limits(mut self, limits: SandboxLimits) -> Self {
        self.limits = limits;
        self
    }

    /// Resolve the selection with the same checks as a query. The descriptor
    /// identifies permissions, not the database instance or its content.
    pub async fn selection(&self, options: &SandboxQueryOptions) -> Result<Selection> {
        self.inspect_selection(options, None, false)
            .await
            .map(|(s, _)| s)
            .map_err(|err| redact_sqlite(err, SandboxStage::Setup, None))
    }

    /// Use the same pinned reader for host validation and caller setup.
    async fn inspect_selection(
        &self,
        options: &SandboxQueryOptions,
        diagnostic: Option<Arc<OnceLock<SurfaceDiagnostic>>>,
        full: bool,
    ) -> Result<(Selection, bool)> {
        let work = SandboxWork::new(options);
        work.run(async {
            let deadline = QueryDeadline {
                at: work.deadline(),
                timeout: options.timeout,
            };
            let mut conn = self.open_pinned(options, &work).await?;
            let outcome = async {
                let mut surface = if diagnostic.is_some() {
                    self.surface.resolve_for_host(&conn).await?
                } else {
                    self.surface.resolve(&conn).await?
                };
                surface.diagnostic = diagnostic;
                let expanded = full && surface.expand_for_validation();
                let schema = open_query_surface(&mut conn, &surface, "", deadline).await?;
                Ok((schema.access.selection.clone(), expanded))
            }
            .await;
            conn.close().await?;
            outcome
        })
        .await
    }

    /// Return the target database path (canonicalized when pinned at
    /// construction).
    #[must_use]
    pub fn path(&self) -> &Path {
        &self.path
    }

    /// Return whether connections open with `immutable=1`.
    #[must_use]
    pub const fn is_immutable(&self) -> bool {
        self.immutable
    }

    /// Return the active [`QuerySurface`].
    #[must_use]
    pub const fn surface(&self) -> &QuerySurface {
        &self.surface
    }

    /// List the function names that the authorizer permits, including
    /// operators, aggregates, window functions and additions from the query
    /// surface. Names are lowercase and sorted. The connection must also
    /// provide each function. This list does not run preparation hooks or open
    /// the database.
    #[must_use]
    pub fn allowed_functions(&self) -> Vec<String> {
        allowed_function_names(&self.surface)
    }

    /// List built-in and host table functions selected on the surface.
    #[must_use]
    pub fn allowed_table_functions(&self) -> Vec<&'static str> {
        BUILTIN_ALLOWED_TABLE_FUNCTIONS
            .iter()
            .copied()
            .chain(self.surface.public_tables().map(|d| d.signature.name))
            .collect()
    }

    /// Return the pinned file metadata or fail closed when construction could
    /// not pin a regular file.
    fn require_pinned(&self) -> Result<&PinnedFile> {
        match &self.target {
            SandboxTarget::Pinned(pinned) => Ok(pinned),
            SandboxTarget::Unpinned => Err(SandboxError::Sqlite(SandboxFailure {
                stage: SandboxStage::Open,
                kind: SandboxFailureKind::Other,
                primary: PrimaryErrCode::CantOpen,
                extended: None,
                offset: None,
            })
            .into()),
        }
    }

    /// Open a fresh hardened read-only SQLite connection configured with
    /// `options`.
    async fn open_conn(
        &self,
        options: &SandboxQueryOptions,
        work: &SandboxWork,
    ) -> Result<Connection> {
        work.check()?;
        let pinned = self.require_pinned()?;
        if self.immutable {
            ensure_no_live_wal(pinned.canonical_path())?;
        }
        let mut musq_opts = Musq::new()
            .filename(pinned.canonical_path())
            .read_only(true)
            .nofollow(true)
            .immutable(self.immutable)
            .sandbox_limits(self.limits)
            .sandbox_work(work)
            .statement_timeout(options.timeout)
            .busy_timeout(work.remaining().min(DEFAULT_BUSY_TIMEOUT))
            .pragma("cache_size", &options.cache_size_kib.to_string())
            .pragma("mmap_size", "0");

        musq_opts.guard = self.guard.clone();
        musq_opts.pinned_file = Some(pinned.clone());
        Connection::connect_with(&musq_opts)
            .await
            .map_err(|err| redact_sqlite(err, SandboxStage::Open, None))
    }

    /// Open one hardened connection and pin main before resolving membership.
    async fn open_pinned(
        &self,
        options: &SandboxQueryOptions,
        work: &SandboxWork,
    ) -> Result<Connection> {
        let conn = self.open_conn(options, work).await?;
        if let Err(err) = pin(&conn).await {
            conn.close().await.ok();
            return Err(err);
        }
        if let Err(err) = self.require_pinned().and_then(PinnedFile::verify) {
            conn.close().await.ok();
            return Err(err);
        }
        Ok(conn)
    }

    /// Execute one bounded read-only SQL statement inside the sandbox.
    ///
    /// Match [`SandboxBindings`] against the slots of the authorized statement.
    /// A mismatch returns [`SandboxError::Binding`] before SQLite steps it.
    pub async fn query(
        &self,
        sql: &str,
        params: &SandboxBindings,
        options: &SandboxQueryOptions,
    ) -> Result<SandboxQueryResult> {
        let work = SandboxWork::new(options);
        let rows = CappedRows::new(options, &work, ReadMode::Query)?;
        work.run(self.query_with_work(sql, params, options, &work, rows))
            .await?
            .finish()
    }

    /// Explain one authorized read with the bindings and limits of
    /// [Self::query].
    ///
    /// SQLite returns `id`, `parent`, `notused` and `detail`. The detail
    /// contains only a fixed operation name or `OTHER`. Setup hooks receive an
    /// empty SQL hint so they can register functions without loading query
    /// data.
    pub async fn explain(
        &self,
        sql: &str,
        params: &SandboxBindings,
        options: &SandboxQueryOptions,
    ) -> Result<SandboxQueryResult> {
        let work = SandboxWork::new(options);
        let rows = CappedRows::new(options, &work, ReadMode::Explain)?;
        work.run(self.query_with_work(sql, params, options, &work, rows))
            .await?
            .finish()
    }

    /// Return the only row, or `None` if there is no match. A second row is
    /// an error. A row containing SQL NULL is still a match. Set
    /// [`SandboxQueryOptions::single_column`] for a scalar result.
    pub async fn query_one(
        &self,
        sql: &str,
        params: &SandboxBindings,
        options: &SandboxQueryOptions,
    ) -> Result<Option<SandboxRow>> {
        let work = SandboxWork::new(options);
        let rows = CappedRows::new(options, &work, ReadMode::One)?;
        let mut result = work
            .run(self.query_with_work(sql, params, options, &work, rows))
            .await?
            .finish()?;
        Ok(result.rows.pop().map(|values| SandboxRow {
            columns: result.columns,
            values,
        }))
    }

    /// Use the same deadline and counters across all files of a fleet.
    async fn query_with_work(
        &self,
        sql: &str,
        params: &SandboxBindings,
        options: &SandboxQueryOptions,
        work: &SandboxWork,
        rows: CappedRows,
    ) -> Result<CappedRows> {
        work.check()?;
        work.clear_cache();
        let deadline = QueryDeadline {
            at: work.deadline(),
            timeout: options.timeout,
        };
        validate_input(sql, options)?;
        let conn = self.open_conn(options, work).await?;
        let pinned = self.require_pinned()?;
        execute_on_sandbox_conn(
            conn,
            Some(pinned),
            &self.surface,
            sql,
            params,
            options,
            deadline,
            rows,
        )
        .await
    }

    /// List allowlisted views exposed by this sandbox with their host-supplied
    /// descriptions and projected column counts.
    ///
    /// Runs on a trusted read-only connection without exposing `sqlite_schema`
    /// or `PRAGMA` to sandboxed SQL.
    pub async fn tables(&self, options: &SandboxQueryOptions) -> Result<Vec<SandboxTableInfo>> {
        let work = SandboxWork::new(options);
        work.run(async {
            if self.surface.allowed_views.is_empty() {
                return Ok(Vec::new());
            }

            let mut conn = self.open_pinned(options, &work).await?;
            let outcome = async {
                let surface = self.surface.resolve(&conn).await?;
                introspect_allowed_tables(&mut conn, &surface).await
            }
            .await;
            conn.close().await?;
            outcome
        })
        .await
        .map_err(|err| redact_sqlite(err, SandboxStage::Setup, None))
    }

    /// Return detailed schema metadata for one allowlisted view named `name`.
    ///
    /// Runs on a trusted read-only connection without exposing `sqlite_schema`
    /// or `PRAGMA` to sandboxed SQL. Returns [`SandboxError::Rejected`] when
    /// `name` is not allowlisted on this sandbox or does not exist in `temp`.
    pub async fn schema(
        &self,
        name: &str,
        options: &SandboxQueryOptions,
    ) -> Result<SandboxTableSchema> {
        let work = SandboxWork::new(options);
        work.run(async {
            let Some(allowed_name) = self
                .surface
                .allowed_views
                .iter()
                .find(|view| view.eq_ignore_ascii_case(name))
            else {
                return Err(rejected(SandboxRejection::UnknownRelation));
            };

            let mut conn = self.open_pinned(options, &work).await?;
            let outcome = async {
                let surface = self.surface.resolve(&conn).await?;
                introspect_allowed_schema(&mut conn, &surface, allowed_name).await
            }
            .await;
            conn.close().await?;
            outcome
        })
        .await
        .map_err(|err| redact_sqlite(err, SandboxStage::Setup, None))
    }
}

/// Execute one bounded read-only SQL query across multiple database files and
/// merge rows with a leading `source_file` column while enforcing global row
/// and byte caps.
///
/// At least one file is required to authorize the query and check its
/// bindings, even when the row limit is zero.
/// The rows follow the order of `paths`. The result is a prefix: when a cap
/// cuts the rows of a file, the merge stops there, and later files add no
/// rows.
pub async fn fleet_query<P: AsRef<Path>>(
    paths: &[P],
    surface: &QuerySurface,
    sql: &str,
    params: &SandboxBindings,
    options: &SandboxQueryOptions,
) -> Result<SandboxQueryResult> {
    let targets: Vec<(&Path, Option<FileIdentity>)> =
        paths.iter().map(|path| (path.as_ref(), None)).collect();
    let work = SandboxWork::new(options);
    work.run(fleet_with_work(
        &targets, surface, sql, params, options, &work,
    ))
    .await
}

/// Execute one bounded read-only SQL query across multiple database files whose
/// on-disk [`FileIdentity`] values were already captured during host
/// authorization.
///
/// Fails closed with [`SandboxError::TargetChanged`] if any target no longer
/// resolves to a regular file matching its supplied [`FileIdentity`].
pub async fn fleet_query_pinned<P: AsRef<Path>>(
    targets: &[(P, FileIdentity)],
    surface: &QuerySurface,
    sql: &str,
    params: &SandboxBindings,
    options: &SandboxQueryOptions,
) -> Result<SandboxQueryResult> {
    let entries: Vec<(&Path, Option<FileIdentity>)> = targets
        .iter()
        .map(|(path, identity)| (path.as_ref(), Some(*identity)))
        .collect();
    let work = SandboxWork::new(options);
    work.run(fleet_with_work(
        &entries, surface, sql, params, options, &work,
    ))
    .await
}

/// Execute the fleet on one operation budget.
async fn fleet_with_work(
    targets: &[(&Path, Option<FileIdentity>)],
    surface: &QuerySurface,
    sql: &str,
    params: &SandboxBindings,
    options: &SandboxQueryOptions,
    work: &SandboxWork,
) -> Result<SandboxQueryResult> {
    if targets.is_empty() {
        return Err(rejected(SandboxRejection::EmptyFleet));
    }

    let mut rows = CappedRows::new(options, work, ReadMode::Query)?;
    for &(path, identity) in targets {
        work.check()?;
        let label = path
            .to_str()
            .ok_or_else(|| rejected(SandboxRejection::InvalidFleetLabel))?;
        rows.set_label(label)?;
        let sandbox = match identity {
            Some(identity) => ReadOnlySandbox::from_surface_pinned(
                path,
                options.immutable,
                surface.clone(),
                identity,
            )?,
            None => ReadOnlySandbox::from_surface(path, options.immutable, surface.clone()),
        }
        .limits(options.fleet_limits);
        rows = sandbox
            .query_with_work(sql, params, options, work, rows)
            .await?;
        if rows.incomplete() {
            break;
        }
    }
    rows.finish()
}

/// Bound the token scan before setup or a session refresh.
fn validate_input(sql: &str, options: &SandboxQueryOptions) -> Result<()> {
    if sql.len() > StatementLimits::of(options).sql_length as usize {
        return Err(
            SandboxError::LimitExceeded("SQL exceeds the sandbox byte limit".to_owned()).into(),
        );
    }
    validate_single_statement(sql)
}

/// Validate that `sql` contains exactly one non-empty SQL statement (allowing
/// whitespace, line/block comments, and at most one trailing semicolon).
/// Reject mixed parameter styles and malformed names. The sandbox also checks
/// the actual statement count and slot metadata after SQLite preparation.
pub fn validate_single_statement(sql: &str) -> Result<()> {
    let mut saw_token = false;
    let mut ended = false;
    let mut style = None;
    for token in sql_tokens(sql) {
        let token = token?;
        if ended {
            return Err(rejected(SandboxRejection::Multiple));
        }
        if token.text == ";" {
            if !saw_token {
                return Err(rejected(SandboxRejection::Empty));
            }
            ended = true;
        }
        if token.kind == SqlTokenKind::Parameter {
            let next = Style::of(token.text)?;
            if style.replace(next).is_some_and(|prev| prev != next) {
                return Err(SandboxError::Binding(BindingError::Mixed).into());
            }
        }
        saw_token = true;
    }
    if !saw_token {
        return Err(rejected(SandboxRejection::Empty));
    }
    Ok(())
}

/// One name in a WITH clause. Only a top-level name shadows all unqualified
/// reads.
#[derive(Debug, Clone, PartialEq, Eq)]
struct CteDef {
    /// SQLite identifier, without its delimiters.
    name: String,
    /// Whether the definition is outside any parentheses.
    top_level: bool,
}

/// Position in a possible WITH clause at one parenthesis depth.
#[derive(Default)]
enum WithClause {
    /// No clause at this depth.
    #[default]
    Outside,
    /// Expect RECURSIVE or the first name.
    AfterWith,
    /// Expect a name after RECURSIVE or a comma.
    Name,
    /// Expect a column list or AS for this name.
    AfterName(String),
    /// Expect a materialization hint or a parenthesized query.
    AfterAs,
    /// A comma continues this clause.
    AfterBody,
}

/// A flat scan handles nested clauses without recursion. SQLite also accepts
/// single-quoted names in the identifier position of a WITH clause.
///
/// Check the variable limit here. SQLite rejects an oversized index during
/// preparation, before it can supply the slot metadata.
fn inspect_statement(sql: &str, max_variable: u32) -> Result<Vec<CteDef>> {
    use WithClause::{AfterAs, AfterBody, AfterName, AfterWith, Name, Outside};
    let mut defs = Vec::new();
    let mut parents = Vec::new();
    let mut clause = Outside;
    for token in sql_tokens(sql) {
        let token = token?;
        if token.kind == SqlTokenKind::Parameter
            && let Some(index) = token.text.strip_prefix('?')
            && !index.is_empty()
            && !index.parse::<u32>().is_ok_and(|n| n <= max_variable)
        {
            return Err(SandboxError::Binding(BindingError::InvalidPosition(
                token.text.to_owned(),
            ))
            .into());
        }
        let is = |keyword: &str| {
            token.kind == SqlTokenKind::Word && token.text.eq_ignore_ascii_case(keyword)
        };
        clause = match (clause, token.text) {
            (parent, "(") => {
                parents.push(match parent {
                    AfterAs => AfterBody,
                    AfterName(_) => parent,
                    _ => Outside,
                });
                Outside
            }
            (_, ")") => parents.pop().unwrap_or_default(),
            (AfterBody, ",") => Name,
            (AfterWith, _) if is("recursive") => Name,
            (Name | AfterWith, _) => token
                .identifier()
                .or_else(|| sql_tokens::unquote(token.text))
                .map_or(Outside, |word| AfterName(word.into_owned())),
            (AfterName(name), _) if is("as") => {
                defs.push(CteDef {
                    name,
                    top_level: parents.is_empty(),
                });
                AfterAs
            }
            (AfterAs, _) if is("not") || is("materialized") => AfterAs,
            _ if is("with") => AfterWith,
            _ => Outside,
        };
    }
    Ok(defs)
}

/// The pass of a sandbox query that an [`AuthorizerPolicy`] decides for.
enum Pass {
    /// The names pass. Each `TEMP` view is a stub that reads no table, so no
    /// read that SQLite reports comes from the body of a view of the surface.
    /// The name of a view as the accessor of a read gives no right.
    Names,
    /// Verified edges of the real views.
    Run(Arc<declarations::Access>),
}

/// Authorizer allowlists derived from a [`QuerySurface`] and the active query's
/// `WITH` clauses.
#[derive(Clone)]
struct AuthorizerPolicy {
    /// Absent during the names pass.
    access: Option<Arc<declarations::Access>>,
    /// Selected table signatures in both passes.
    signatures: Vec<crate::TableSignature>,
    /// Lowercased `TEMP` view names exposed to queries.
    allowed_views: Vec<String>,
    /// Lowercased SQL function names allowed in expressions.
    allowed_functions: Vec<String>,
    /// Lowercased CTE names declared anywhere in the query (used to recognize
    /// SQLite's `trigger_or_view` context during post-flattening probes).
    cte_names: Vec<String>,
    /// Lowercased CTE names safe to authorize for SQLite's unflattened-CTE
    /// empty-column probes (`db_name == None && arg2 == ""`).
    readable_cte_names: Vec<String>,
    /// First authorizer denial observed during the active statement prepare.
    denied: Arc<Mutex<Option<ActionCode>>>,
}

impl AuthorizerPolicy {
    /// Compile an [`AuthorizerPolicy`] from `surface`, extracted `cte_defs`,
    /// and persistent `main` table names.
    fn from_surface_for_query(
        surface: &QuerySurface,
        cte_defs: &[CteDef],
        main_tables: &[String],
        denied: Arc<Mutex<Option<ActionCode>>>,
        pass: Pass,
    ) -> Self {
        let allowed_views = surface
            .allowed_views
            .iter()
            .map(|name| name.to_ascii_lowercase())
            .collect();
        let allowed_functions = allowed_function_names(surface);
        let mut cte_names = Vec::new();
        let mut readable_cte_names = Vec::new();
        for def in cte_defs {
            let lower = def.name.to_ascii_lowercase();
            if !cte_names.contains(&lower) {
                cte_names.push(lower.clone());
            }
            if (def.top_level || !contains_ascii_ci(main_tables, &def.name))
                && !readable_cte_names.contains(&lower)
            {
                readable_cte_names.push(lower);
            }
        }
        Self {
            access: match pass {
                Pass::Names => None,
                Pass::Run(access) => Some(access),
            },
            signatures: surface.public_tables().map(|d| d.signature).collect(),
            allowed_views,
            allowed_functions,
            cte_names,
            readable_cte_names,
            denied,
        }
    }

    /// Evaluate one SQLite authorizer callback invocation.
    fn authorize(
        &self,
        action: ActionCode,
        arg1: Option<&str>,
        arg2: Option<&str>,
        db_name: Option<&str>,
        trigger_or_view: Option<&str>,
    ) -> AuthResult {
        if let Some(decision) = table::authorize(action, arg1, db_name, trigger_or_view) {
            return decision;
        }
        let decision = match action {
            ActionCode::Select | ActionCode::Recursive => AuthResult::Ok,
            ActionCode::Read => self.authorize_read(arg1, arg2, db_name, trigger_or_view),
            ActionCode::Function => {
                if arg2.is_some_and(|func| {
                    contains_ascii_ci(&self.allowed_functions, func)
                        || self
                            .access
                            .as_ref()
                            .is_some_and(|access| access.function(func, trigger_or_view))
                }) {
                    AuthResult::Ok
                } else {
                    AuthResult::Deny
                }
            }
            _ => AuthResult::Deny,
        };
        if decision == AuthResult::Deny {
            self.denied
                .lock()
                .unwrap_or_else(PoisonError::into_inner)
                .get_or_insert(action);
        }
        decision
    }

    /// Evaluate a `SQLITE_READ` callback, unconditionally denying
    /// `_musq_modules` and `sqlite_*` catalog tables.
    fn authorize_read(
        &self,
        arg1: Option<&str>,
        arg2: Option<&str>,
        db_name: Option<&str>,
        trigger_or_view: Option<&str>,
    ) -> AuthResult {
        if arg1.is_some_and(is_forbidden_catalog_table) {
            return AuthResult::Deny;
        }
        let reading_allowed_temp_view = db_name == Some("temp")
            && arg1.is_some_and(|name| contains_ascii_ci(&self.allowed_views, name));
        // SQLite reports a view that it does not flatten, and of which the
        // statement uses no column, as a read of no column with no schema.
        // The read gives the row count of the view. The body of the view, or
        // of a CTE with its name, has its own reads.
        let counting_allowed_view = db_name.is_none()
            && arg2 == Some("")
            && arg1.is_some_and(|name| contains_ascii_ci(&self.allowed_views, name));
        let reading_builtin_table_func =
            matches!(db_name, Some("main") | None) && arg1.is_some_and(is_builtin_table_function);
        let in_outer_or_cte_context =
            trigger_or_view.is_none_or(|ctx| contains_ascii_ci(&self.cte_names, ctx));
        let reading_cte = db_name.is_none()
            && arg2 == Some("")
            && in_outer_or_cte_context
            && arg1.is_some_and(|name| contains_ascii_ci(&self.readable_cte_names, name));
        if in_outer_or_cte_context
            && matches!(db_name, Some("main") | None)
            && self.signatures.iter().any(|sig| {
                arg1.is_some_and(|n| n.eq_ignore_ascii_case(sig.name))
                    && arg2.is_some_and(|col| {
                        col.is_empty()
                            || sig.columns.iter().any(|c| c.name.eq_ignore_ascii_case(col))
                    })
            })
        {
            return AuthResult::Ok;
        }
        if reading_allowed_temp_view
            || counting_allowed_view
            || reading_builtin_table_func
            || self.access.as_ref().is_some_and(|access| {
                arg1.is_some_and(|table| access.read(db_name, table, arg2, trigger_or_view))
            })
            || reading_cte
        {
            AuthResult::Ok
        } else {
            AuthResult::Deny
        }
    }
}

/// Combine built-in names and surface additions for authorization and
/// discovery.
fn allowed_function_names(surface: &QuerySurface) -> Vec<String> {
    let mut names: Vec<_> = BUILTIN_ALLOWED_FUNCTIONS
        .iter()
        .map(|name| (*name).to_owned())
        .collect();
    for d in &surface.declarations {
        if !d
            .exports
            .iter()
            .any(|name| contains_ascii_ci(&surface.allowed_views, name))
        {
            continue;
        }
        names.extend(
            d.functions
                .iter()
                .filter(|f| f.public)
                .map(|f| f.name.to_ascii_lowercase()),
        );
    }
    names.extend(
        surface
            .allowed_functions
            .iter()
            .map(|name| name.to_ascii_lowercase()),
    );
    names.sort_unstable();
    names.dedup();
    names
}

/// Return `true` for a built-in allowlisted SQLite table-valued function.
pub(super) fn is_builtin_table_function(name: &str) -> bool {
    BUILTIN_ALLOWED_TABLE_FUNCTIONS
        .iter()
        .any(|func| func.eq_ignore_ascii_case(name))
}

/// Return `true` for `_musq_modules` or any `sqlite_*` catalog table.
pub(super) fn is_forbidden_catalog_table(name: &str) -> bool {
    name.eq_ignore_ascii_case("_musq_modules")
        || name
            .as_bytes()
            .get(..7)
            .is_some_and(|head| head.eq_ignore_ascii_case(b"sqlite_"))
}

/// Return `true` if `needle` matches any entry of `haystack`, ignoring ASCII
/// case.
fn contains_ascii_ci(haystack: &[String], needle: &str) -> bool {
    haystack
        .iter()
        .any(|item| item.eq_ignore_ascii_case(needle))
}

/// Schema names inspected on a sandbox connection before attaching the
/// authorizer.
#[derive(Clone)]
struct SandboxSchemaNames {
    /// Permissions from verified direct and indirect reads.
    access: Arc<declarations::Access>,
    /// Persistent `main` table names (used to distinguish nested CTEs from
    /// unqualified `main` table reads).
    main_tables: Vec<String>,
    /// `TEMP` view names currently defined on the connection.
    temp_views: Vec<String>,
}

impl SandboxSchemaNames {
    /// Preserve the spelling from SQLite when the allowlist uses different
    /// case.
    fn temp_view_name(&self, name: &str) -> Option<&str> {
        self.temp_views
            .iter()
            .find(|view| view.eq_ignore_ascii_case(name))
            .map(String::as_str)
    }
}

/// Run pre-authorizer hooks, create `TEMP` views, reject colliding `main`
/// objects, and enable `PRAGMA query_only = ON`.
async fn install_surface_views(
    conn: &mut Connection,
    surface: &QuerySurface,
) -> Result<SandboxSchemaNames> {
    install_hooks(conn, surface, "", None, false).await?;
    create_temp_views(conn, surface).await?;
    let names = read_surface_names(conn, surface).await?;
    query("PRAGMA query_only = ON").execute(&*conn).await?;
    Ok(names)
}

/// Run the pre-authorizer hooks of the surface.
///
/// An authorizer that a hook installs governs the hooks only, and the sandbox
/// removes it here. No authorizer governs the trusted steps that follow: the
/// DDL of the views, the checks of the schema, the stubs, and the restore.
/// The sandbox installs its own policy for each compile of the statement and
/// for the run.
///
/// A hook can leave `query_only` on. The trusted steps change the `TEMP`
/// schema, so it is off from here until the sandbox sets it again.
///
/// A hook does not start after `deadline`.
/// A refresh can replace existing functions but cannot add a signature.
async fn install_hooks(
    conn: &mut Connection,
    surface: &QuerySurface,
    sql_hint: &str,
    deadline: Option<QueryDeadline>,
    refresh: bool,
) -> Result<()> {
    declarations::functions(conn, surface, sql_hint, refresh).await?;
    for hook in &surface.prepare_hooks {
        deadline.map_or(Ok(()), QueryDeadline::check)?;
        let work = conn.sandbox_work()?;
        work.check()?;
        hook(conn, sql_hint, &work).await?;
        work.check()?;
    }
    conn.worker
        .batch(|session| {
            session.clear_authorizer_sync()?;
            session.exec_sync("PRAGMA query_only = OFF")
        })
        .await
}

/// Install the surface on a pinned snapshot. Hooks must preserve the
/// transaction.
async fn open_query_surface(
    conn: &mut Connection,
    surface: &QuerySurface,
    sql_hint: &str,
    deadline: QueryDeadline,
) -> Result<SandboxSchemaNames> {
    install_hooks(conn, surface, sql_hint, Some(deadline), false).await?;
    deadline.check()?;
    create_temp_views(conn, surface).await?;
    read_surface_names(conn, surface).await
}

/// Create the `TEMP` views of the surface. The connection still accepts a
/// change of its `TEMP` schema.
async fn create_temp_views(conn: &Connection, surface: &QuerySurface) -> Result<()> {
    let ddls: Vec<String> = surface
        .temp_views
        .iter()
        .filter(|ddl| !ddl.trim().is_empty())
        .cloned()
        .collect();
    if ddls.is_empty() {
        return Ok(());
    }
    conn.worker
        .batch(move |session| {
            for ddl in &ddls {
                session.exec_sync(ddl)?;
            }
            Ok(())
        })
        .await
}

/// Read the names of the tables of `main` and of the `TEMP` views. Reject
/// colliding `main` objects.
async fn read_surface_names(
    conn: &Connection,
    surface: &QuerySurface,
) -> Result<SandboxSchemaNames> {
    let private = private::load(conn, surface).await?;
    if surface
        .declarations
        .iter()
        .all(|d| d.table_functions.is_empty())
    {
        let surface = surface.clone();
        return conn
            .worker
            .batch(move |session| {
                // Release the setup savepoint. If a hook ended the original
                // transaction the savepoint is gone, even if main is back in
                // read mode.
                verify_snapshot_sync(session)?;
                session.commit_sync()?;
                verify_snapshot_sync(session)?;
                let mut access = declarations::validate_views_sync(session, &surface)?;
                access.selection.private_tables = private;
                let access = Arc::new(access);
                let mut temp_views = Vec::new();
                session.query_oneshot_sync(
                    "SELECT name FROM temp.sqlite_schema WHERE type = 'view'",
                    |stmt| {
                        while stmt.step()? {
                            temp_views.push(stmt.column_str(0)?.to_owned());
                        }
                        Ok(())
                    },
                )?;
                let main_tables = reject_colliding_main_objects_sync(session, &temp_views)?;
                Ok(SandboxSchemaNames {
                    access,
                    main_tables,
                    temp_views,
                })
            })
            .await;
    }
    // Release the setup savepoint. If a hook ended the original transaction
    // the savepoint is gone, even if main is back in read mode.
    conn.worker
        .batch(|session| {
            verify_snapshot_sync(session)?;
            session.commit_sync()?;
            verify_snapshot_sync(session)
        })
        .await?;
    let mut access = declarations::validate(conn, surface).await?;
    access.selection.private_tables = private;
    let access = Arc::new(access);
    let (temp_views, main_tables) = conn
        .worker
        .batch(|session| {
            let mut temp_views = Vec::new();
            session.query_oneshot_sync(
                "SELECT name FROM temp.sqlite_schema WHERE type = 'view'",
                |stmt| {
                    while stmt.step()? {
                        temp_views.push(stmt.column_str(0)?.to_owned());
                    }
                    Ok(())
                },
            )?;
            let main_tables = reject_colliding_main_objects_sync(session, &temp_views)?;
            Ok((temp_views, main_tables))
        })
        .await?;
    Ok(SandboxSchemaNames {
        access,
        main_tables,
        temp_views,
    })
}

/// Introspect all allowlisted views on a trusted read-only connection.
async fn introspect_allowed_tables(
    conn: &mut Connection,
    surface: &QuerySurface,
) -> Result<Vec<SandboxTableInfo>> {
    let names = install_surface_views(conn, surface).await?;
    installed_tables(&names, surface)
}

/// Keep allowlist order. The verified selection also contains private helpers.
fn installed_tables(
    names: &SandboxSchemaNames,
    surface: &QuerySurface,
) -> Result<Vec<SandboxTableInfo>> {
    let mut tables = Vec::with_capacity(surface.allowed_views.len());
    for view_name in &surface.allowed_views {
        let (name, column_count) = if let Some(sig) = surface.table_signature(view_name) {
            (sig.name, sig.columns.len())
        } else if let Some(name) = names.temp_view_name(view_name) {
            (name, names.access.selection.view_column_count(name)?)
        } else {
            continue;
        };
        tables.push(SandboxTableInfo {
            name: name.to_owned(),
            description: surface.view_description(name).map(ToOwned::to_owned),
            column_count,
        });
    }
    Ok(tables)
}

/// Introspect one allowlisted view on a trusted read-only connection.
async fn introspect_allowed_schema(
    conn: &mut Connection,
    surface: &QuerySurface,
    allowed_name: &str,
) -> Result<SandboxTableSchema> {
    let names = install_surface_views(conn, surface).await?;
    introspect_view_schema(conn, surface, &names, allowed_name)
        .await?
        .ok_or_else(|| rejected(SandboxRejection::UnknownRelation))
}

/// Read column types for one allowlisted relation on the pinned connection.
async fn introspect_view_schema(
    conn: &Connection,
    surface: &QuerySurface,
    names: &SandboxSchemaNames,
    view_name: &str,
) -> Result<Option<SandboxTableSchema>> {
    Ok(inventory::inspect(conn, surface, names)
        .await?
        .relations
        .into_iter()
        .find(|schema| schema.name.eq_ignore_ascii_case(view_name)))
}

/// Do not expose comments and expressions embedded in declared types.
fn public_type(raw_type: Option<String>) -> Option<String> {
    raw_type.filter(|ty| {
        !ty.trim().is_empty()
            && ty
                .bytes()
                .all(|c| c.is_ascii_alphanumeric() || matches!(c, b' ' | b'_' | b'(' | b')' | b','))
    })
}

/// Describe either a selected projection or an ordinary table.
fn public_schema(
    surface: &QuerySurface,
    actual_name: String,
    columns: Vec<SandboxColumnInfo>,
) -> SandboxTableSchema {
    let definitions: Vec<_> = columns
        .iter()
        .map(|column| {
            let name = quote_identifier(&column.name);
            match &column.data_type {
                Some(ty) => format!("{name} {}", quote_identifier(ty)),
                None => name,
            }
        })
        .collect();
    let sql = format!(
        "CREATE TABLE {} ({});",
        quote_identifier(&actual_name),
        definitions.join(", ")
    );
    let mut schema = SandboxTableSchema {
        description: surface
            .view_description(&actual_name)
            .map(ToOwned::to_owned),
        name: actual_name,
        nullable: vec![None; columns.len()],
        columns,
        sql,
        kind: String::new(),
        primary_key: Vec::new(),
        unique_keys: Vec::new(),
        joins: Vec::new(),
    };
    facts::describe(surface, &mut schema);
    schema
}

/// One `TEMP` view of a sandbox connection.
#[derive(Debug, Clone, PartialEq, Eq)]
struct ViewShape {
    /// Name of the view.
    name: String,
    /// Text of the view in `temp.sqlite_schema`.
    sql: String,
    /// Column names in order. `None` for a view that SQLite cannot resolve:
    /// such a view gets no stub, and no statement can read it.
    columns: Option<Vec<String>>,
}

/// Read the name and the text of each `TEMP` view of a trusted connection in
/// name order.
async fn temp_view_texts(conn: &Connection) -> Result<Vec<(String, String)>> {
    conn.worker.batch(temp_view_texts_sync).await
}

/// Read the name and the text of each `TEMP` view on the worker thread in
/// name order.
fn temp_view_texts_sync(session: &mut WorkerSession) -> Result<Vec<(String, String)>> {
    let mut views = Vec::new();
    session.query_oneshot_sync(
        "SELECT name, sql FROM temp.sqlite_schema WHERE type = 'view' ORDER BY name",
        |stmt| {
            while stmt.step()? {
                views.push((
                    stmt.column_str(0)?.to_owned(),
                    stmt.column_str(1)?.to_owned(),
                ));
            }
            Ok(())
        },
    )?;
    Ok(views)
}

/// Split the `TEMP` views into the views whose names the text of the
/// statement holds, and the other views.
///
/// The match is a help for speed and can be wrong. A statement can name a
/// view in a spelling that the match does not find, and can hold the name of
/// a view that it does not read.
fn split_named_views(sql: &str, views: Vec<(String, String)>) -> [Vec<(String, String)>; 2] {
    let text = sql.to_ascii_lowercase();
    let (named, other) = views
        .into_iter()
        .partition(|(name, _)| text.contains(&name.to_ascii_lowercase()));
    [named, other]
}

/// Read the column names of the given `TEMP` views on the worker thread.
fn view_shapes_sync(
    session: &mut WorkerSession,
    views: Vec<(String, String)>,
) -> Result<Vec<ViewShape>> {
    let mut shapes = Vec::with_capacity(views.len());
    for (name, sql) in views {
        let pragma = format!("PRAGMA temp.table_info({})", quote_identifier(&name));
        let mut columns = Vec::new();
        match session.query_oneshot_sync(&pragma, |stmt| {
            let name_col = stmt.column_index("name")?;
            while stmt.step()? {
                columns.push(stmt.column_str(name_col)?.to_owned());
            }
            Ok(())
        }) {
            Ok(()) => {}
            // SQLite cannot resolve the view. Each other failure is an error.
            Err(Error::Sqlite(error)) if error.primary == PrimaryErrCode::Error => {
                columns.clear();
            }
            Err(error) => return Err(error),
        }
        shapes.push(ViewShape {
            name,
            sql,
            columns: (!columns.is_empty()).then_some(columns),
        });
    }
    Ok(shapes)
}

/// Drop the given `TEMP` views on the worker thread, or their stubs.
fn drop_views_sync(session: &mut WorkerSession, views: &[ViewShape]) -> Result<()> {
    let ddl: String = views
        .iter()
        .map(|view| {
            format!(
                "DROP VIEW IF EXISTS temp.{};\n",
                quote_identifier(&view.name)
            )
        })
        .collect();
    if !ddl.is_empty() {
        session.exec_sync(&ddl)?;
    }
    Ok(())
}

/// Return the statement that creates the stub of one view: a `TEMP` view of
/// the same name and column names that reads no table.
fn stub_view_ddl(name: &str, columns: &[String]) -> String {
    let names: Vec<String> = columns
        .iter()
        .map(|column| quote_identifier(column))
        .collect();
    let values = vec!["NULL"; columns.len()];
    format!(
        "CREATE TEMP VIEW {}({}) AS SELECT {};\n",
        quote_identifier(name),
        names.join(", "),
        values.join(", ")
    )
}

/// Replace each of `views` by its stub, and check that the stubs have the
/// names and the column names of the views.
fn replace_views_with_stubs_sync(session: &mut WorkerSession, views: &[ViewShape]) -> Result<()> {
    drop_views_sync(session, views)?;
    let mut ddl = String::new();
    let mut stubs = Vec::new();
    for view in views {
        if let Some(columns) = &view.columns {
            ddl.push_str(&stub_view_ddl(&view.name, columns));
            stubs.push((view.name.clone(), String::new()));
        }
    }
    if !ddl.is_empty() {
        session.exec_sync(&ddl)?;
    }
    let stubs = view_shapes_sync(session, stubs)?;
    check_stub_shapes(views, &stubs)
}

/// Check that the stubs are the views with a column list, with the same
/// column names in the same order.
fn check_stub_shapes(views: &[ViewShape], stubs: &[ViewShape]) -> Result<()> {
    let outline = |shapes: &'_ [ViewShape]| -> Vec<(String, Vec<String>)> {
        shapes
            .iter()
            .filter_map(|shape| Some((shape.name.clone(), shape.columns.clone()?)))
            .collect()
    };
    if stubs.iter().all(|stub| stub.columns.is_some()) && outline(views) == outline(stubs) {
        Ok(())
    } else {
        Err(rejected(SandboxRejection::Surface))
    }
}

/// Roll back all probe DDL on both approval and refusal. A failed cleanup
/// invalidates the connection, even if the original probe succeeded.
fn with_stubs_sync<T>(
    session: &mut WorkerSession,
    views: &[ViewShape],
    probe: impl FnOnce(&mut WorkerSession) -> Result<T>,
) -> Result<T> {
    let before = temp_view_texts_sync(session)?;
    session.begin_sync(TransactionBehavior::Deferred)?;
    let outcome = (|| {
        replace_views_with_stubs_sync(session, views)?;
        probe(session)
    })();
    session.clear_authorizer_sync()?;
    session.rollback_sync()?;
    verify_snapshot_sync(session)?;
    check_views_sync(session, &before)?;
    outcome
}

/// Check definitions, including views that had no stub.
async fn check_views(conn: &Connection, before: &[(String, String)]) -> Result<()> {
    let before = before.to_vec();
    conn.worker
        .batch(move |session| check_views_sync(session, &before))
        .await
}

/// Check definitions, including views that had no stub.
fn check_views_sync(session: &mut WorkerSession, before: &[(String, String)]) -> Result<()> {
    if temp_view_texts_sync(session)? != before {
        return Err(rejected(SandboxRejection::Surface));
    }
    Ok(())
}

/// The SQLite limits that bound the statement of a sandbox query.
#[derive(Debug, Clone, Copy)]
struct StatementLimits {
    /// `SQLITE_LIMIT_LENGTH`.
    length: u32,
    /// `SQLITE_LIMIT_SQL_LENGTH`.
    sql_length: u32,
    /// `SQLITE_LIMIT_EXPR_DEPTH`.
    expr_depth: u32,
    /// `SQLITE_LIMIT_COMPOUND_SELECT`.
    compound_select: u32,
    /// Optional `SQLITE_LIMIT_VDBE_OP`.
    vdbe_ops: Option<u32>,
}

impl StatementLimits {
    /// Snapshot the whole policy before a reusable writer starts a partial
    /// update. A failure halfway through the swap still has to restore it.
    fn current(session: &WorkerSession) -> Result<Self> {
        Ok(Self {
            length: session.get_limit_sync(SqliteLimit::Length)?,
            sql_length: session.get_limit_sync(SqliteLimit::SqlLength)?,
            expr_depth: session.get_limit_sync(SqliteLimit::ExprDepth)?,
            compound_select: session.get_limit_sync(SqliteLimit::CompoundSelect)?,
            vdbe_ops: Some(session.get_limit_sync(SqliteLimit::VdbeOp)?),
        })
    }

    /// The caller can only reduce the sandbox ceilings.
    fn of(options: &SandboxQueryOptions) -> Self {
        Self {
            length: options.limit_length.min(limits::VALUE_BYTES),
            sql_length: options.limit_sql_length.min(limits::SQL_BYTES),
            expr_depth: options.limit_expr_depth.min(limits::EXPR_DEPTH),
            compound_select: options.limit_compound_select.min(limits::COMPOUND_TERMS),
            vdbe_ops: options.limit_vdbe_ops,
        }
    }

    /// Each file can have its own instruction ceiling. Never raise it for
    /// caller SQL, even when the request asks for a greater allowance.
    async fn tighten(self, conn: &Connection) -> Result<Self> {
        conn.worker
            .batch(move |session| self.tighten_sync(session))
            .await
    }

    /// Swap in the statement caps for either pass.
    #[cfg(test)]
    async fn set(self, conn: &Connection) -> Result<Self> {
        conn.worker
            .batch(move |session| self.set_sync(session))
            .await
    }

    /// Each file can have its own instruction ceiling. Never raise it for
    /// caller SQL, even when the request asks for a greater allowance.
    fn tighten_sync(mut self, session: &WorkerSession) -> Result<Self> {
        if let Some(cap) = &mut self.vdbe_ops {
            *cap = (*cap).min(session.get_limit_sync(SqliteLimit::VdbeOp)?);
        }
        self.set_sync(session)
    }

    /// Swap in the statement caps for either pass on the worker thread.
    /// A failed swap invalidates the connection, so no query can run with a
    /// partial policy.
    fn set_sync(mut self, session: &WorkerSession) -> Result<Self> {
        for (kind, cap) in [
            (SqliteLimit::Length, &mut self.length),
            (SqliteLimit::SqlLength, &mut self.sql_length),
            (SqliteLimit::ExprDepth, &mut self.expr_depth),
            (SqliteLimit::CompoundSelect, &mut self.compound_select),
        ]
        .into_iter()
        .chain(self.vdbe_ops.as_mut().map(|cap| (SqliteLimit::VdbeOp, cap)))
        {
            if *cap == 0 {
                return Err(Error::Configuration(format!(
                    "sandbox limit {kind:?} must be positive"
                )));
            }
            let previous = session.set_limit_sync(kind, *cap)?;
            let actual = session.get_limit_sync(kind)?;
            if actual != *cap {
                return Err(Error::Configuration(format!(
                    "sandbox limit {kind:?} requested {cap}, SQLite applied {actual}"
                )));
            }
            *cap = previous;
        }
        Ok(self)
    }
}

/// Install `policy` as the authorizer and compile `sql`.
///
/// The outer error is a failure of a trusted step. The inner result is the
/// verdict of the policy and of SQLite on the statement: the result column
/// names, or the refusal as SQLite gave it. SQLite counts the statements, and
/// a text with more or fewer than one statement is a refusal. A compile that
/// would start at or after the deadline is a timeout.
fn compile_one_statement_sync(
    session: &mut WorkerSession,
    policy: AuthorizerPolicy,
    sql: &str,
    last_denial: &Arc<Mutex<Option<ActionCode>>>,
    deadline: QueryDeadline,
) -> Result<Result<Vec<String>>> {
    deadline.check()?;
    session.set_authorizer_sync(Box::new(
        move |action, arg1, arg2, db_name, trigger_or_view| {
            policy.authorize(action, arg1, arg2, db_name, trigger_or_view)
        },
    ))?;
    clear_denial(last_denial);
    Ok(match session.prepare_sync(sql) {
        Ok(prepared) if prepared.statements == 1 => Ok(prepared.columns),
        Ok(prepared) if prepared.statements == 0 => Err(rejected(SandboxRejection::Empty)),
        Ok(_) => Err(rejected(SandboxRejection::Multiple)),
        Err(err) => Err(err),
    })
}

/// Give a stub to each of `views`, and compile the statement under the policy
/// of the names pass on the worker thread.
///
/// The limits bound the statement, not the views of the surface, so they hold
/// only while the statement compiles.
///
/// The inner result is the verdict of the policy and of SQLite on the
/// statement, with the refusal as SQLite gave it. The outer error is a failure
/// of a trusted step, such as a stub that the connection did not take. After
/// it the connection is not usable.
fn try_names_pass_sync(
    session: &mut WorkerSession,
    policy: AuthorizerPolicy,
    sql: &str,
    last_denial: &Arc<Mutex<Option<ActionCode>>>,
    limits: StatementLimits,
    deadline: QueryDeadline,
    views: &[ViewShape],
) -> Result<Result<()>> {
    with_stubs_sync(session, views, |session| {
        let setup = limits.tighten_sync(session)?;
        let compiled = compile_one_statement_sync(session, policy, sql, last_denial, deadline);
        session.clear_authorizer_sync()?;
        setup.set_sync(session)?;
        Ok(compiled?.map(|_columns| ()))
    })
}

/// Return whether stubs for more views can turn `refusal`, the refusal of the
/// first try of the names pass, into an approval.
///
/// A view that keeps its body makes reads that the policy of the names pass
/// refuses, and SQLite then fails the compile with `SQLITE_AUTH`. Each other
/// refusal does not depend on the stubs: an interruption, a limit of the
/// statement, a name that SQLite cannot resolve, and a count of statements
/// other than one. The stubs have the names and the columns of the views, and
/// the run pass compiles the views with their bodies under the same limits.
fn stubs_can_resolve(refusal: &Error) -> bool {
    refusal
        .as_sqlite()
        .is_some_and(|sqlite| sqlite.primary == PrimaryErrCode::Auth)
}

/// Run the names pass, in one try or two, and restore the views.
///
/// The first try gives a stub to each view whose name the text of the
/// statement holds. When the policy refuses a read there, which SQLite
/// reports as `SQLITE_AUTH` ([`stubs_can_resolve`]), and some views have no
/// stub, the second try gives a stub to each view, and its result is the
/// result of the names pass. Each other refusal is the result of the first
/// try. Both tries end by one deadline.
fn check_names_sync(
    session: &mut WorkerSession,
    policy: AuthorizerPolicy,
    sql: &str,
    last_denial: &Arc<Mutex<Option<ActionCode>>>,
    limits: StatementLimits,
    deadline: QueryDeadline,
) -> Result<Result<()>> {
    let [named, other] = split_named_views(sql, temp_view_texts_sync(session)?);
    let mut stubbed = view_shapes_sync(session, named)?;
    let mut names_pass = try_names_pass_sync(
        session,
        policy.clone(),
        sql,
        last_denial,
        limits,
        deadline,
        &stubbed,
    )?;
    if names_pass.as_ref().is_err_and(stubs_can_resolve) && !other.is_empty() {
        stubbed.extend(view_shapes_sync(session, other)?);
        names_pass = try_names_pass_sync(
            session,
            policy,
            sql,
            last_denial,
            limits,
            deadline,
            &stubbed,
        )?;
    }
    Ok(names_pass.map_err(|err| {
        map_sandbox_error(err, last_denial, deadline, SandboxStage::Prepare, Some(sql))
    }))
}

#[cfg(test)]
async fn view_shapes(conn: &Connection, views: Vec<(String, String)>) -> Result<Vec<ViewShape>> {
    conn.worker
        .batch(move |session| view_shapes_sync(session, views))
        .await
}

#[cfg(test)]
async fn with_stubs<T>(
    conn: &mut Connection,
    views: &[ViewShape],
    probe: impl AsyncFnOnce(&Connection) -> Result<T>,
) -> Result<T> {
    let before = temp_view_texts(conn).await?;
    let tx = conn.begin().await?;
    let views_owned = views.to_vec();
    let outcome = async {
        tx.worker
            .batch(move |session| replace_views_with_stubs_sync(session, &views_owned))
            .await?;
        probe(&tx).await
    }
    .await;
    tx.clear_authorizer().await?;
    tx.rollback().await?;
    verify_snapshot(conn).await?;
    check_views(conn, &before).await?;
    outcome
}

#[cfg(test)]
async fn try_names_pass(
    conn: &Connection,
    policy: AuthorizerPolicy,
    sql: &str,
    last_denial: &Arc<Mutex<Option<ActionCode>>>,
    options: &SandboxQueryOptions,
    deadline: QueryDeadline,
    views: &[ViewShape],
) -> Result<Result<()>> {
    let sql = sql.to_owned();
    let last_denial = Arc::clone(last_denial);
    let limits = StatementLimits::of(options);
    let views = views.to_vec();
    conn.worker
        .batch(move |session| {
            try_names_pass_sync(
                session,
                policy,
                &sql,
                &last_denial,
                limits,
                deadline,
                &views,
            )
        })
        .await
}

#[cfg(test)]
async fn check_names(
    conn: &Connection,
    policy: &impl Fn(Pass) -> AuthorizerPolicy,
    sql: &str,
    last_denial: &Arc<Mutex<Option<ActionCode>>>,
    options: &SandboxQueryOptions,
    deadline: QueryDeadline,
) -> Result<Result<()>> {
    let [named, other] = split_named_views(sql, temp_view_texts(conn).await?);
    let mut stubbed = view_shapes(conn, named).await?;
    let mut names_pass = try_names_pass(
        conn,
        policy(Pass::Names),
        sql,
        last_denial,
        options,
        deadline,
        &stubbed,
    )
    .await?;
    if names_pass.as_ref().is_err_and(stubs_can_resolve) && !other.is_empty() {
        stubbed.extend(view_shapes(conn, other).await?);
        names_pass = try_names_pass(
            conn,
            policy(Pass::Names),
            sql,
            last_denial,
            options,
            deadline,
            &stubbed,
        )
        .await?;
    }
    Ok(names_pass.map_err(|err| {
        map_sandbox_error(err, last_denial, deadline, SandboxStage::Prepare, Some(sql))
    }))
}

/// Run one statement on a fresh sandbox connection within `options` bounds,
/// and close the connection.
///
/// The connection is closed on each path, so a connection that a failed step
/// left with stubs, or without a view, runs no statement.
#[expect(
    clippy::too_many_arguments,
    reason = "internal query execution passes explicit connection, pin, surface, and bounds"
)]
async fn execute_on_sandbox_conn(
    mut conn: Connection,
    pinned: Option<&PinnedFile>,
    surface: &QuerySurface,
    sql: &str,
    params: &SandboxBindings,
    options: &SandboxQueryOptions,
    deadline: QueryDeadline,
    rows: CappedRows,
) -> Result<CappedRows> {
    let outcome = query_in_two_passes(
        &mut conn, pinned, surface, sql, params, options, deadline, rows,
    )
    .await;
    // The deadline can also interrupt a trusted step. An interruption before
    // the deadline has another cause, and stays as it is.
    let outcome = outcome
        .map_err(|err| redact_sqlite(map_interruption(err, deadline), SandboxStage::Setup, None));
    // Close the worker even when execution failed.
    conn.close().await.ok();
    outcome.and_then(|result| deadline.check().map(|()| result))
}

/// Check one statement in the names pass, then run it in the run pass.
///
/// The names pass proves that the text of the statement itself reads no table
/// outside the `TEMP` views, even for a count that reads no column. The run
/// pass has the policy of the surface, so each read of such a table there
/// comes from the body of a real view.
///
/// For the names pass, a stub replaces a `TEMP` view: a view of the same
/// name and column names that reads no table. SQLite then compiles the
/// statement, and the policy refuses each read that the name of a view as the
/// accessor would permit in the run pass. SQLite parses the statement and
/// resolves its names, so no spelling of a name differs between the check and
/// the use.
///
/// A stub is a help for the statement, and not the guard. The policy of the
/// names pass gives no right to a read that the body of a view makes. So a
/// view that keeps its body in the names pass can cause a refusal, and never
/// an approval. The first try of the names pass gives a stub only to each
/// view whose name the text of the statement holds, because the stubs cost
/// time. That match can be wrong: when the policy refuses a read in the first
/// try, the second try gives a stub to each view, and its result is the
/// result of the names pass.
///
/// The two passes resolve each name alike, because:
///
/// - They use one connection, with one set of functions. The hooks of the
///   surface run once, before the names pass.
/// - One read transaction holds the `main` schema from the collision check to
///   the last row. [`pin`] starts it, and the run pass refuses to start without
///   it.
/// - The stubs have the names and the column names of their views.
///   [`replace_views_with_stubs`] checks this, and [`with_stubs`] checks that
///   the views are again what they were.
/// - The names pass compiles the statement and does not run it, and each policy
///   refuses a statement that is not a read. So the statement creates and
///   attaches nothing between the passes.
/// - SQLite counts the statements of the text in each pass, and each pass
///   compiles each statement that the run can reach.
///
/// One deadline bounds the query: the hooks, the trusted steps, each compile
/// of the statement, and the run. The connection must have a statement
/// timeout, which enforces it in each statement. The sandbox also checks it
/// before each step and after each row, because a statement checks it only
/// at an interval of its operations. The deadline does not interrupt a hook
/// that waits: the hooks are code of the caller.
///
/// On an error the connection can hold stubs in place of views. The caller
/// must close it.
#[expect(
    clippy::too_many_arguments,
    reason = "internal two-pass execution keeps connection, pin, surface, and bounds explicit"
)]
async fn query_in_two_passes(
    conn: &mut Connection,
    pinned: Option<&PinnedFile>,
    surface: &QuerySurface,
    sql: &str,
    params: &SandboxBindings,
    options: &SandboxQueryOptions,
    deadline: QueryDeadline,
    rows: CappedRows,
) -> Result<CappedRows> {
    conn.set_deadline(deadline.at).await?;
    deadline.check()?;
    pin(conn).await?;
    if let Some(pinned) = pinned {
        pinned.verify()?;
    }
    let surface = surface.resolve(conn).await?;
    let hint = sql_hint(sql, rows.mode)?;
    let setup = open_query_surface(conn, &surface, hint, deadline).await;
    let schema = match setup {
        Ok(schema) => schema,
        Err(err) => {
            restore_query_only(conn).await?;
            return Err(err);
        }
    };
    conn.worker
        .restrict_modules(schema.access.selection.table_modules()?)
        .await?;
    let ready = Ready {
        surface,
        schema,
        deadline,
    };
    ready.execute(conn, sql, params, options, rows).await?
}

/// Only execution hooks receive the hint. SQLite checks the statement mode.
fn sql_hint(sql: &str, mode: ReadMode) -> Result<&str> {
    if mode == ReadMode::Explain
        || sql_tokens(sql)
            .next()
            .transpose()?
            .is_some_and(|token| token.text.eq_ignore_ascii_case("explain"))
    {
        Ok("")
    } else {
        Ok(sql)
    }
}

/// A fixed selection, installed on one pinned connection.
struct Ready {
    /// Resolved relations, functions and host hooks.
    surface: QuerySurface,
    /// Verified dependencies and public names.
    schema: SandboxSchemaNames,
    /// Absolute deadline for this snapshot.
    deadline: QueryDeadline,
}

impl Ready {
    /// Outer errors invalidate the connection. Inner errors are caller
    /// refusals after successful cleanup, safe for another statement.
    async fn execute(
        &self,
        conn: &Connection,
        sql: &str,
        params: &SandboxBindings,
        options: &SandboxQueryOptions,
        rows: CappedRows,
    ) -> Result<Result<CappedRows>> {
        let last_denial = Arc::new(Mutex::new(None));
        let max_variable = conn.limit(SqliteLimit::VariableNumber).await?;
        let defs = inspect_statement(sql, max_variable).and_then(|defs| {
            reject_colliding_cte_names(
                &defs,
                &self.surface.allowed_views,
                &self.schema.temp_views,
                &self.schema.access.selection,
            )?;
            Ok(defs)
        });
        let cte_defs = match defs {
            Ok(defs) => defs,
            Err(err) => {
                restore_query_only(conn).await?;
                return Ok(Err(err));
            }
        };
        let policy = |pass| {
            AuthorizerPolicy::from_surface_for_query(
                &self.surface,
                &cte_defs,
                &self.schema.main_tables,
                Arc::clone(&last_denial),
                pass,
            )
        };
        let deadline = self.deadline;
        let limits = StatementLimits::of(options);
        let names_policy = policy(Pass::Names);
        let run = policy(Pass::Run(Arc::clone(&self.schema.access)));
        let sql_owned = sql.to_owned();
        let params_owned = params.clone();
        let denial_clone = Arc::clone(&last_denial);

        let result = conn
            .worker
            .batch(move |session| {
                let checked = check_names_sync(
                    session,
                    names_policy,
                    &sql_owned,
                    &denial_clone,
                    limits,
                    deadline,
                );
                session.clear_authorizer_sync()?;
                session.exec_sync("PRAGMA query_only = ON")?;
                verify_snapshot_sync(session)?;
                if let Err(refusal) = checked? {
                    return Ok(Err(refusal));
                }
                let setup = limits.tighten_sync(session)?;
                let compile =
                    compile_one_statement_sync(session, run, &sql_owned, &denial_clone, deadline)?;
                let mut rows = rows;
                let outcome = match compile {
                    Ok(_) => {
                        clear_denial(&denial_clone);
                        match session.bounded(&sql_owned, &params_owned, &mut rows) {
                            Ok(()) => Ok(rows),
                            Err(err) => Err(map_sandbox_error(
                                err,
                                &denial_clone,
                                deadline,
                                SandboxStage::Execute,
                                None,
                            )),
                        }
                    }
                    Err(err) => Err(map_sandbox_error(
                        err,
                        &denial_clone,
                        deadline,
                        SandboxStage::Prepare,
                        None,
                    )),
                };
                session.clear_authorizer_sync()?;
                setup.set_sync(session)?;
                verify_snapshot_sync(session)?;
                Ok(outcome)
            })
            .await?;
        deadline.check()?;
        Ok(result)
    }
}

/// Turn `query_only` on after the trusted steps. A hook can leave an
/// authorizer that refuses the pragma, so the authorizer goes first.
async fn restore_query_only(conn: &Connection) -> Result<()> {
    conn.clear_authorizer().await?;
    query("PRAGMA query_only = ON").execute(conn).await?;
    Ok(())
}

/// The deadline of one sandbox query.
#[derive(Debug, Clone, Copy)]
struct QueryDeadline {
    /// The deadline, or `None` when it is after the last `Instant`.
    at: Option<Instant>,
    /// The timeout of the query, for the message of a timeout.
    timeout: Duration,
}

impl QueryDeadline {
    /// Return the deadline of a query of `timeout` that starts now.
    fn start(timeout: Duration) -> Self {
        Self {
            at: Instant::now().checked_add(timeout),
            timeout,
        }
    }

    /// Return whether the deadline passed.
    fn passed(self) -> bool {
        self.at.is_some_and(|at| Instant::now() >= at)
    }

    /// Refuse a step that would start at or after the deadline.
    fn check(self) -> Result<()> {
        if self.passed() {
            Err(timeout_error(self.timeout))
        } else {
            Ok(())
        }
    }
}

/// Reject CTE names that collide with an allowlisted or `TEMP` sandbox view
/// (which would spoof SQLite's `trigger_or_view` authorizer context), with a
/// forbidden catalog table, or with a built-in table-valued function such as
/// `json_each` or `json_tree`.
fn reject_colliding_cte_names(
    cte_defs: &[CteDef],
    allowed_views: &[String],
    temp_views: &[String],
    selection: &Selection,
) -> Result<()> {
    for def in cte_defs {
        if contains_ascii_ci(allowed_views, &def.name)
            || contains_ascii_ci(temp_views, &def.name)
            || selection
                .private_tables
                .contains_key(&def.name.to_ascii_lowercase())
            || is_forbidden_catalog_table(&def.name)
            || is_builtin_table_function(&def.name)
        {
            return Err(rejected(SandboxRejection::CteCollision));
        }
    }
    Ok(())
}

/// Reject execution when `main.sqlite_schema` defines a persistent view whose
/// name collides with an allowlisted `TEMP` view (which could spoof
/// `trigger_or_view`), or a table or view whose name collides with a built-in
/// table-valued function such as `json_each` or `json_tree`.
///
/// Returns the names of persistent tables in `main.sqlite_schema`.
fn reject_colliding_main_objects_sync(
    session: &mut WorkerSession,
    allowed_views: &[String],
) -> Result<Vec<String>> {
    let mut main_tables = Vec::new();
    session.query_oneshot_sync(
        "SELECT type, name FROM main.sqlite_schema WHERE type IN ('table', 'view')",
        |stmt| {
            while stmt.step()? {
                let obj_type = stmt.column_str(0)?;
                let obj_name = stmt.column_str(1)?;
                if (obj_type == "view" && contains_ascii_ci(allowed_views, obj_name))
                    || is_builtin_table_function(obj_name)
                {
                    return Err(rejected(SandboxRejection::Surface));
                }
                if obj_type == "table" {
                    main_tables.push(obj_name.to_owned());
                }
            }
            Ok(())
        },
    )?;
    Ok(main_tables)
}

/// Reset any previously captured authorizer denial before preparing SQL.
fn clear_denial(slot: &Mutex<Option<ActionCode>>) {
    *slot.lock().unwrap_or_else(PoisonError::into_inner) = None;
}

/// Prefer a recorded denial. Function denials can return SQLITE_ERROR.
fn map_sandbox_error(
    err: Error,
    last_denial: &Mutex<Option<ActionCode>>,
    deadline: QueryDeadline,
    stage: SandboxStage,
    caller: Option<&str>,
) -> Error {
    if let Some(sqlite) = err.as_sqlite()
        && let Some(action) = last_denial
            .lock()
            .unwrap_or_else(PoisonError::into_inner)
            .take()
    {
        return SandboxError::Denied(Box::new(SandboxDenial {
            action,
            stage,
            primary: Some(sqlite.primary),
            extended: sqlite.extended,
        }))
        .into();
    }
    redact_sqlite(map_interruption(err, deadline), stage, caller)
}

/// Only the first pass prepares the unmodified caller text in isolation.
/// Never forward SQL, object names or an offset from a trusted statement.
fn redact_sqlite(err: Error, stage: SandboxStage, caller: Option<&str>) -> Error {
    let Error::Sqlite(sqlite) = err else {
        return err;
    };
    let kind = match sqlite.primary {
        PrimaryErrCode::Auth | PrimaryErrCode::ReadOnly | PrimaryErrCode::Perm => {
            SandboxFailureKind::Unauthorized
        }
        PrimaryErrCode::TooBig | PrimaryErrCode::NoMem | PrimaryErrCode::Full => {
            SandboxFailureKind::Resource
        }
        PrimaryErrCode::Error if stage == SandboxStage::Prepare => prepare_failure(&sqlite.message),
        _ => SandboxFailureKind::Other,
    };
    let offset = sqlite
        .offset
        .filter(|&pos| caller.is_some_and(|sql| pos < sql.len() && sql.is_char_boundary(pos)));
    SandboxError::Sqlite(SandboxFailure {
        stage,
        kind,
        primary: sqlite.primary,
        extended: sqlite.extended,
        offset,
    })
    .into()
}

/// SQLite uses SQLITE_ERROR for several unrelated prepare failures. These
/// hints never authorize SQL or pass SQLite's message to a caller.
fn prepare_failure(message: &str) -> SandboxFailureKind {
    if message.starts_with("too many ")
        || message.starts_with("Expression tree is too large")
        || message.starts_with("parser stack overflow")
    {
        SandboxFailureKind::Resource
    } else if message.starts_with("no such table: ") || message.starts_with("no such module: ") {
        SandboxFailureKind::UnknownRelation
    } else if message.starts_with("no such column: ") {
        SandboxFailureKind::UnknownColumn
    } else if message.starts_with("no such function: ") {
        SandboxFailureKind::UnknownFunction
    } else if message.ends_with(": syntax error")
        || message == "incomplete input"
        || message.starts_with("unrecognized token: ")
    {
        SandboxFailureKind::Syntax
    } else {
        SandboxFailureKind::Other
    }
}

/// Return an interruption after the deadline as a timeout, and each other
/// error as it is. An interruption before the deadline has another cause.
fn map_interruption(err: Error, deadline: QueryDeadline) -> Error {
    match err.as_sqlite() {
        Some(sqlite) if sqlite.primary == PrimaryErrCode::Interrupt && deadline.passed() => {
            timeout_error(deadline.timeout)
        }
        _ => err,
    }
}

/// Return the error of a query that the sandbox rejects before SQLite runs it.
fn rejected(reason: SandboxRejection) -> Error {
    Error::Sandbox(SandboxError::Rejected(reason))
}

#[cfg(test)]
mod tests {
    use std::{
        cell::Cell,
        sync::{
            Arc, Mutex,
            atomic::{AtomicBool, AtomicUsize, Ordering},
        },
        thread,
        time::{Duration, Instant},
    };

    use libsqlite3_sys::{
        SQLITE_AUTH, SQLITE_CORRUPT, SQLITE_ERROR, SQLITE_INTERRUPT, SQLITE_TOOBIG,
    };

    use super::{
        AuthorizerPolicy, CappedRows, CteDef, DEFAULT_SANDBOX_TIMEOUT, Pass, QueryCompletion,
        QueryDeadline, QuerySurface, ReadMode, ReadOnlySandbox, SandboxQueryOptions,
        SandboxQueryResult, StatementLimits, ViewShape, check_names, check_stub_shapes,
        check_views, execute_on_sandbox_conn, format_timeout_seconds, inspect_statement,
        introspect_allowed_tables, open_query_surface, pin, query_in_two_passes, split_named_views,
        stubs_can_resolve, temp_view_texts, try_names_pass, validate_single_statement, view_shapes,
        with_stubs,
    };
    use crate::{
        ActionCode, AuthResult, Connection, Error, FunctionFlags, JournalMode, Musq,
        SandboxBindings, SandboxError, SandboxFailureKind, SandboxRejection, SandboxStage,
        SqliteError, SqliteLimit, Value, error::PrimaryErrCode, query,
    };

    #[tokio::test]
    async fn statement_instruction_limit_can_only_lower_the_connection_cap() -> anyhow::Result<()> {
        let conn = Connection::connect_with(&sandbox_musq()).await?;
        conn.set_limit(SqliteLimit::VdbeOp, 800).await?;
        for (requested, effective) in [(200, 200), (1000, 800)] {
            let options = SandboxQueryOptions::new().limit_vdbe_ops(requested);
            let setup = StatementLimits::of(&options).tighten(&conn).await?;
            assert_eq!(conn.limit(SqliteLimit::VdbeOp).await?, effective);
            setup.set(&conn).await?;
            assert_eq!(conn.limit(SqliteLimit::VdbeOp).await?, 800);
        }
        conn.close().await?;
        Ok(())
    }

    #[test]
    fn a_timeout_formats_as_seconds_without_trailing_zeros() {
        for (timeout, text) in [
            (Duration::from_secs(5), "5s"),
            (Duration::from_millis(25), "0.025s"),
            (Duration::from_millis(1_500), "1.5s"),
            (Duration::from_micros(250), "0.00025s"),
            (Duration::from_nanos(1), "0.000000001s"),
        ] {
            assert_eq!(format_timeout_seconds(timeout), text);
        }
    }

    #[test]
    fn single_statement_validator_accepts_one_and_rejects_multi() {
        assert!(validate_single_statement("SELECT 1").is_ok());
        assert!(validate_single_statement("  SELECT ';' FROM v_a; -- trailing ").is_ok());
        assert!(validate_single_statement("/* ok */ SELECT [a;b] FROM v_a /* ; */ ;").is_ok());
        assert!(validate_single_statement("").is_err());
        assert!(validate_single_statement("   ;  ").is_err());
        assert!(validate_single_statement("SELECT 1; SELECT 2").is_err());
        assert!(validate_single_statement("SELECT 1; DROP TABLE a_items").is_err());
        assert!(validate_single_statement("/* unclosed").is_err());
    }

    #[tokio::test]
    async fn empty_result_preserves_column_names() -> anyhow::Result<()> {
        let conn = Connection::connect_with(&sandbox_musq()).await?;
        query("CREATE TABLE items (id INTEGER PRIMARY KEY, name TEXT NOT NULL)")
            .execute(&conn)
            .await?;

        let surface = QuerySurface::new()
            .with_temp_view("CREATE TEMP VIEW v_items AS SELECT id, name FROM main.items;")
            .with_allowed_view("v_items");

        let res = execute_now(
            conn,
            &surface,
            "SELECT id, name AS label, lower(name) AS lower_name FROM v_items WHERE id < 0",
            &SandboxBindings::None,
            &SandboxQueryOptions::new(),
        )
        .await?;

        assert_eq!(res.completion, QueryCompletion::Complete);
        assert!(res.rows.is_empty());
        assert_eq!(res.columns, ["id", "label", "lower_name"]);
        Ok(())
    }

    /// The options of a test connection of the sandbox, which has a statement
    /// timeout as each sandbox connection has.
    fn sandbox_musq() -> Musq {
        Musq::new()
            .sandbox_work(&crate::SandboxWork::new(&SandboxQueryOptions::new()))
            .statement_timeout(DEFAULT_SANDBOX_TIMEOUT)
    }

    /// Run `sql` on `conn` as the sandbox does, with a deadline from now.
    async fn execute_now(
        conn: Connection,
        surface: &QuerySurface,
        sql: &str,
        params: &SandboxBindings,
        options: &SandboxQueryOptions,
    ) -> crate::Result<SandboxQueryResult> {
        let deadline = QueryDeadline::start(options.timeout);
        let rows = CappedRows::new(options, &crate::SandboxWork::new(options), ReadMode::Query)?;
        execute_on_sandbox_conn(conn, None, surface, sql, params, options, deadline, rows)
            .await?
            .finish()
    }

    /// Open a connection with the table `items`, then run `sql` on it, such as
    /// the DDL of `TEMP` views.
    async fn conn_with_views(sql: &str) -> anyhow::Result<Connection> {
        let conn = Connection::connect_with(&sandbox_musq()).await?;
        query("CREATE TABLE items (id INTEGER PRIMARY KEY, name TEXT NOT NULL)")
            .execute(&conn)
            .await?;
        query(sql).execute(&conn).await?;
        Ok(conn)
    }

    /// Views with a duplicate column, a quoted name, a column list, a line
    /// comment at the end, a view of a view, and a view that cannot resolve.
    const ODD_VIEWS: &str = r#"
        CREATE TEMP VIEW v_twice AS SELECT id, id FROM main.items;
        CREATE TEMP VIEW "v ""quoted""" ("a b", "c""d") AS SELECT id, name FROM main.items;
        CREATE TEMP VIEW v_comment AS SELECT name FROM main.items -- the end
        ;
        CREATE TEMP VIEW v_over AS SELECT * FROM v_twice;
        CREATE TEMP VIEW v_broken AS SELECT * FROM main.missing;
    "#;

    #[tokio::test]
    async fn stubs_have_the_names_and_columns_of_the_views_and_read_no_table() -> anyhow::Result<()>
    {
        let mut conn = conn_with_views(ODD_VIEWS).await?;
        pin(&conn).await?;
        let before = temp_view_texts(&conn).await?;
        let views = view_shapes(&conn, before.clone()).await?;
        let columns = |name: &str| {
            views
                .iter()
                .find(|view| view.name == name)
                .and_then(|view| view.columns.clone())
        };
        assert_eq!(columns("v_twice"), Some(vec!["id".into(), "id:1".into()]));
        assert_eq!(
            columns("v \"quoted\""),
            Some(vec!["a b".into(), "c\"d".into()])
        );
        assert_eq!(columns("v_broken"), None);

        let stubs = with_stubs(&mut conn, &views, async |conn| {
            view_shapes(conn, temp_view_texts(conn).await?).await
        })
        .await?;
        // The view that cannot resolve has no stub.
        assert_eq!(stubs.len(), views.len() - 1);
        for stub in &stubs {
            assert_eq!(stub.columns, columns(&stub.name), "{}", stub.name);
            assert!(!stub.sql.contains("items"), "{}", stub.sql);
        }

        check_views(&conn, &before).await?;
        assert_eq!(
            view_shapes(&conn, temp_view_texts(&conn).await?).await?,
            views
        );
        conn.close().await?;
        Ok(())
    }

    #[tokio::test]
    async fn a_stub_with_other_columns_fails_the_check() -> anyhow::Result<()> {
        let conn = conn_with_views(ODD_VIEWS).await?;
        let before = temp_view_texts(&conn).await?;
        let views = view_shapes(&conn, before.clone()).await?;
        let stubs: Vec<_> = views
            .iter()
            .filter(|view| view.columns.is_some())
            .cloned()
            .collect();
        assert!(check_stub_shapes(&views, &stubs).is_ok());

        let mut renamed = stubs.clone();
        renamed[0].columns = Some(vec!["other".into(), "columns".into()]);
        let mut reordered = stubs.clone();
        if let Some(columns) = &mut reordered[0].columns {
            columns.reverse();
        }
        let missing = &stubs[1..];
        let mut unresolved = stubs.clone();
        unresolved[0].columns = None;
        for stubs in [&renamed[..], &reordered[..], missing, &unresolved[..]] {
            assert!(check_stub_shapes(&views, stubs).is_err(), "{stubs:?}");
        }
        conn.close().await?;
        Ok(())
    }

    #[tokio::test]
    async fn a_restore_that_fails_or_differs_is_an_error() -> anyhow::Result<()> {
        let conn = conn_with_views(ODD_VIEWS).await?;
        let before = temp_view_texts(&conn).await?;
        let views = view_shapes(&conn, before.clone()).await?;

        let mut changed = before.clone();
        changed[0].1.push_str(" /* different */");
        assert!(check_views(&conn, &changed).await.is_err());
        check_views(&conn, &before).await?;
        assert_eq!(views.len(), before.len());
        conn.close().await?;
        Ok(())
    }

    /// Another connection can change `main` while a query is between its
    /// passes. In a rollback journal the query refuses that write. In a
    /// write-ahead log the writer commits, and the query does not see it.
    #[tokio::test]
    async fn an_open_query_keeps_the_main_schema_that_it_read() -> anyhow::Result<()> {
        for (mode, writes) in [(JournalMode::Delete, false), (JournalMode::Wal, true)] {
            let dir = tempfile::tempdir()?;
            let pool = Musq::new()
                .create_if_missing(true)
                .journal_mode(mode)
                .busy_timeout(Duration::ZERO)
                .open(dir.path().join("held.db"))
                .await?;
            let writer = pool.acquire().await?;
            query("CREATE TABLE items (id INTEGER PRIMARY KEY)")
                .execute(&*writer)
                .await?;

            let mut reader = pool.acquire().await?;
            let surface = QuerySurface::new()
                .with_temp_view("CREATE TEMP VIEW v_items AS SELECT id FROM main.items")
                .with_allowed_view("v_items");
            pin(&reader).await?;
            open_query_surface(
                &mut reader,
                &surface,
                "",
                QueryDeadline::start(DEFAULT_SANDBOX_TIMEOUT),
            )
            .await?;

            let late = query("CREATE TABLE late (id INTEGER PRIMARY KEY)")
                .execute(&*writer)
                .await;
            assert_eq!(late.is_ok(), writes, "{mode:?}: {late:?}");

            // The stubs and the restore do not end the transaction.
            let before = temp_view_texts(&reader).await?;
            let views = view_shapes(&reader, before.clone()).await?;
            with_stubs(&mut reader, &views, async |_| Ok(())).await?;
            check_views(&reader, &before).await?;
            assert!(!reader.is_autocommit().await?, "{mode:?}");
            let seen = query("SELECT 1 FROM main.sqlite_schema WHERE name = 'late'")
                .fetch_all(&*reader)
                .await?;
            assert!(seen.is_empty(), "{mode:?}");

            reader.worker.rollback().await?;
            drop((reader, writer));
            pool.close().await;
        }
        Ok(())
    }

    /// The sandbox owns the transaction before any setup code runs.
    #[tokio::test]
    async fn a_query_rejects_transaction_changes_in_surface_setup() -> anyhow::Result<()> {
        let with_hook = QuerySurface::new()
            .with_allowed_view("v_one")
            .with_prepare_hook(|conn, _sql, _work| {
                Box::pin(async move {
                    query("BEGIN; CREATE TEMP VIEW v_one AS SELECT 1 AS one")
                        .execute(&*conn)
                        .await?;
                    Ok(())
                })
            });
        let replaced = QuerySurface::new()
            .with_allowed_view("v_one")
            .with_temp_view("ROLLBACK; BEGIN; SELECT 1 FROM main.sqlite_schema; CREATE TEMP VIEW v_one AS SELECT 1 AS one;");
        let with_script = QuerySurface::new()
            .with_allowed_view("v_one")
            .with_temp_view("BEGIN; CREATE TEMP VIEW v_one AS SELECT 1 AS one; COMMIT;");
        for surface in [with_hook, with_script, replaced] {
            let conn = Connection::connect_with(&sandbox_musq()).await?;
            let result = execute_now(
                conn,
                &surface,
                "SELECT one FROM v_one",
                &SandboxBindings::None,
                &SandboxQueryOptions::new(),
            )
            .await;
            assert!(result.is_err());
        }
        Ok(())
    }

    /// An authorizer that a hook installs governs the hooks only. It cannot
    /// refuse the DDL of the views or the stubs.
    #[tokio::test]
    async fn the_authorizer_of_a_hook_governs_the_hooks_only() -> anyhow::Result<()> {
        let surface = QuerySurface::new()
            .with_temp_view("CREATE TEMP VIEW v_items AS SELECT id FROM main.items")
            .with_allowed_view("v_items")
            .with_prepare_hook(|conn, _sql, _work| {
                Box::pin(async move {
                    conn.set_authorizer(|action, _, _, _, _| match action {
                        ActionCode::Pragma => AuthResult::Ignore,
                        ActionCode::CreateTempView | ActionCode::DropTempView => AuthResult::Deny,
                        _ => AuthResult::Ok,
                    })
                    .await
                })
            });
        let conn = Connection::connect_with(&sandbox_musq()).await?;
        query("CREATE TABLE items (id INTEGER PRIMARY KEY)")
            .execute(&conn)
            .await?;
        let outcome = execute_now(
            conn,
            &surface,
            "SELECT id FROM v_items",
            &SandboxBindings::None,
            &SandboxQueryOptions::new(),
        )
        .await;
        outcome?;
        Ok(())
    }

    /// A hook can leave `query_only` on. The sandbox still creates the views
    /// and changes them for the names pass, and `query_only` is on after the
    /// trusted steps, also when one of them refuses the statement.
    #[tokio::test]
    async fn query_only_is_on_after_the_trusted_steps() -> anyhow::Result<()> {
        let surface = QuerySurface::new()
            .with_temp_view("CREATE TEMP VIEW v_items AS SELECT id FROM main.items")
            .with_allowed_view("v_items")
            .with_prepare_hook(|conn, _sql, _work| {
                Box::pin(async move {
                    query("PRAGMA query_only = ON").execute(&*conn).await?;
                    Ok(())
                })
            });
        let tables = "CREATE TABLE items (id INTEGER PRIMARY KEY);
                      CREATE TABLE secrets (payload TEXT NOT NULL)";
        for (sql, runs) in [
            ("SELECT id FROM v_items", true),
            ("SELECT payload FROM secrets", false),
            // The check of the CTE names refuses this before the names pass.
            ("WITH v_items AS (SELECT 1) SELECT * FROM v_items", false),
        ] {
            let mut conn = Connection::connect_with(&sandbox_musq()).await?;
            query(tables).execute(&conn).await?;
            let options = SandboxQueryOptions::new();
            let outcome = query_in_two_passes(
                &mut conn,
                None,
                &surface,
                sql,
                &SandboxBindings::None,
                &options,
                QueryDeadline::start(options.timeout),
                CappedRows::new(
                    &options,
                    &crate::SandboxWork::new(&options),
                    ReadMode::Query,
                )?,
            )
            .await;
            assert_eq!(outcome.is_ok(), runs, "`{sql}`: {outcome:?}");
            conn.clear_authorizer().await?;
            let query_only = query("PRAGMA query_only").fetch_all(&conn).await?;
            assert_eq!(query_only[0].get_value_idx::<i64>(0)?, 1, "`{sql}`");
            conn.close().await?;
        }

        // The schema of a view of the same surface.
        let mut conn = Connection::connect_with(&sandbox_musq()).await?;
        query(tables).execute(&conn).await?;
        pin(&conn).await?;
        let listed = introspect_allowed_tables(&mut conn, &surface).await?;
        assert_eq!(listed.len(), 1);
        conn.close().await?;
        Ok(())
    }

    /// Which views have a stub in a names pass.
    #[derive(Debug, Clone, Copy)]
    enum Stubs {
        /// No view.
        None,
        /// The views whose names the text of the statement holds.
        Named,
        /// Each view.
        All,
    }

    /// A table that a view shows, two private tables, and
    /// views: a plain view, a view that SQLite does not flatten, a view of a
    /// view, a view that reads no column, a view whose name has a quote, and
    /// such a view of a view.
    const VERDICT_SCHEMA: &str = r#"
        CREATE TABLE items (id INTEGER PRIMARY KEY, name TEXT NOT NULL);
        CREATE TABLE secrets (payload TEXT NOT NULL);
        CREATE TABLE tally (id INTEGER PRIMARY KEY);
        CREATE TEMP VIEW v_items AS SELECT id, name FROM main.items;
        CREATE TEMP VIEW v_top AS SELECT id FROM main.items ORDER BY id LIMIT 2;
        CREATE TEMP VIEW v_names AS SELECT name FROM v_items;
        CREATE TEMP VIEW v_ones AS SELECT 1 AS one FROM main.items;
        CREATE TEMP VIEW "v ""q""" AS SELECT id FROM main.items;
        CREATE TEMP VIEW "v ""deep""" AS SELECT * FROM v_items;
    "#;

    /// Return whether the names pass approves `sql` with the given stubs.
    async fn names_verdict(sql: &str, stubs: Stubs) -> anyhow::Result<bool> {
        let mut conn = Connection::connect_with(&sandbox_musq()).await?;
        query(VERDICT_SCHEMA).execute(&conn).await?;
        let surface = QuerySurface::new().with_allowed_views([
            "v_items",
            "v_top",
            "v_names",
            "v_ones",
            "v \"q\"",
            "v \"deep\"",
        ]);
        pin(&conn).await?;
        let schema = open_query_surface(
            &mut conn,
            &surface,
            sql,
            QueryDeadline::start(DEFAULT_SANDBOX_TIMEOUT),
        )
        .await?;
        let [named, other] = split_named_views(sql, temp_view_texts(&conn).await?);
        let views: Vec<ViewShape> = match stubs {
            Stubs::None => Vec::new(),
            Stubs::Named => view_shapes(&conn, named).await?,
            Stubs::All => {
                let mut views = view_shapes(&conn, named).await?;
                views.extend(view_shapes(&conn, other).await?);
                views
            }
        };
        // The scan of the text for CTE names is no part of the guard here.
        let cte_defs = inspect_statement(sql, u32::MAX).unwrap_or_default();
        let last_denial = Arc::new(Mutex::new(None));
        let policy = AuthorizerPolicy::from_surface_for_query(
            &surface,
            &cte_defs,
            &schema.main_tables,
            Arc::clone(&last_denial),
            Pass::Names,
        );
        let options = SandboxQueryOptions::new();
        let deadline = QueryDeadline::start(options.timeout);
        let verdict =
            try_names_pass(&conn, policy, sql, &last_denial, &options, deadline, &views).await?;
        conn.close().await?;
        Ok(verdict.is_ok())
    }

    /// The second try of the names pass is for a statement that did not
    /// compile. A failure of a trusted step ends the query.
    #[tokio::test]
    async fn a_failed_trusted_step_is_not_a_verdict_of_the_names_pass() -> anyhow::Result<()> {
        let conn = Connection::connect_with(&sandbox_musq()).await?;
        query(VERDICT_SCHEMA).execute(&conn).await?;
        pin(&conn).await?;
        let surface = QuerySurface::new().with_allowed_view("v_items");
        let main_tables = ["items".to_owned(), "secrets".to_owned()];
        let last_denial = Arc::new(Mutex::new(None));
        let policy = || {
            AuthorizerPolicy::from_surface_for_query(
                &surface,
                &[],
                &main_tables,
                Arc::clone(&last_denial),
                Pass::Names,
            )
        };
        let options = SandboxQueryOptions::new();
        let deadline = QueryDeadline::start(options.timeout);
        let [named, _other] = split_named_views("v_items", temp_view_texts(&conn).await?);
        let views = view_shapes(&conn, named).await?;

        // A refused statement is a verdict.
        let sql = "SELECT payload FROM secrets";
        let refused = try_names_pass(
            &conn,
            policy(),
            sql,
            &last_denial,
            &options,
            deadline,
            &views,
        )
        .await?;
        assert!(refused.is_err());

        // The connection takes the stub of a view once: the second fails.
        let twice = [views[0].clone(), views[0].clone()];
        let sql = "SELECT id FROM v_items";
        let failed = try_names_pass(
            &conn,
            policy(),
            sql,
            &last_denial,
            &options,
            deadline,
            &twice,
        )
        .await;
        assert!(failed.is_err());

        // An authorizer refuses the read of the columns of a view. That is
        // not a view that SQLite cannot resolve.
        conn.set_authorizer(|action, _, _, _, _| {
            if action == ActionCode::Pragma {
                AuthResult::Deny
            } else {
                AuthResult::Ok
            }
        })
        .await?;
        let unread = view_shapes(&conn, temp_view_texts(&conn).await?).await;
        assert!(unread.is_err());
        conn.close().await?;
        Ok(())
    }

    /// A stub is a help and not the guard. A view that keeps its body in the
    /// names pass can cause a refusal, and never an approval.
    #[tokio::test]
    async fn fewer_stubs_refuse_more_and_approve_nothing_else() -> anyhow::Result<()> {
        // Each statement with the verdict of stubs for all views, and whether
        // the text holds the name of each view that the statement reads.
        let statements = [
            ("SELECT id, name FROM v_items", true, true),
            ("SELECT count(*) FROM v_items", true, true),
            ("SELECT count(*) FROM v_top", true, true),
            ("SELECT count(*) FROM v_ones", true, true),
            ("SELECT name FROM v_names", true, true),
            ("SELECT (SELECT count(*) FROM v_names) AS n", true, true),
            (
                "WITH c AS (SELECT id FROM v_items) SELECT * FROM c",
                true,
                true,
            ),
            (
                "SELECT i.id FROM v_items AS i JOIN v_top AS t ON t.id = i.id",
                true,
                true,
            ),
            ("SELECT count(*) FROM main.tally", false, true),
            ("SELECT 1", true, true),
            // The text match does not find these names.
            (r#"SELECT id FROM "v ""q""""#, true, false),
            (
                r#"SELECT i.id FROM v_items AS i, "v ""q""" AS q"#,
                true,
                false,
            ),
            (r#"SELECT id FROM "v ""deep""""#, true, false),
            // A view with its body reads the stub of the view under it.
            (
                r#"SELECT d.id FROM "v ""deep""" AS d JOIN v_items AS i ON i.id = d.id"#,
                true,
                true,
            ),
            (
                r#"SELECT d.id FROM "v ""deep""" AS d, v_items AS i, secrets"#,
                false,
                true,
            ),
            // The text holds the name of a view that the statement does not
            // read.
            ("SELECT 'v_top', id FROM v_items", true, true),
            ("SELECT payload FROM secrets", false, true),
            ("SELECT * FROM main.items", false, true),
            ("SELECT id FROM main.tally", false, true),
            (
                "SELECT (SELECT count(*) FROM main.items) AS n, id FROM v_items",
                false,
                true,
            ),
            (
                "SELECT id FROM v_items WHERE id IN (SELECT rowid FROM secrets)",
                false,
                true,
            ),
            (
                "WITH v_top AS (SELECT payload FROM secrets) SELECT * FROM v_top",
                false,
                true,
            ),
            (
                "WITH 'v_items' AS (SELECT payload FROM secrets) SELECT * FROM v_items",
                false,
                true,
            ),
            (
                "WITH\u{feff}v_items AS (SELECT payload FROM secrets) SELECT * FROM v_items",
                false,
                true,
            ),
            (
                r#"WITH "v ""q""" AS (SELECT payload FROM secrets) SELECT * FROM "v ""q""""#,
                false,
                false,
            ),
            ("SELECT v_items.id FROM v_items, secrets", false, true),
            ("SELECT 1; SELECT 2", false, true),
        ];
        for (sql, approved, names_found) in statements {
            let all = names_verdict(sql, Stubs::All).await?;
            let named = names_verdict(sql, Stubs::Named).await?;
            let none = names_verdict(sql, Stubs::None).await?;
            assert_eq!(all, approved, "stubs for all views: `{sql}`");
            assert_eq!(
                named,
                approved && names_found,
                "stubs for named views: `{sql}`"
            );
            assert!(!none || approved, "no stub: `{sql}`");
        }
        Ok(())
    }

    /// A statement can name a view in a spelling that the text match does not
    /// find. The second try of the names pass then gives the view its stub.
    #[tokio::test]
    async fn a_view_in_another_spelling_takes_the_second_try() -> anyhow::Result<()> {
        let conn = Connection::connect_with(&sandbox_musq()).await?;
        query(VERDICT_SCHEMA).execute(&conn).await?;
        query("INSERT INTO items VALUES (1, 'one')")
            .execute(&conn)
            .await?;
        // The second try reads the columns of `v "deep"` over the stub of
        // `v_items`, which the first try made.
        let surface = QuerySurface::new().with_allowed_views(["v_items", "v \"q\"", "v \"deep\""]);
        let result = execute_now(
            conn,
            &surface,
            r#"SELECT q.id, i.name, d.name FROM "v ""q""" AS q
               JOIN v_items AS i ON i.id = q.id JOIN "v ""deep""" AS d ON d.id = q.id"#,
            &SandboxBindings::None,
            &SandboxQueryOptions::new(),
        )
        .await?;
        assert_eq!(result.rows.len(), 1);
        assert_eq!(result.columns, ["id", "name", "name"]);
        Ok(())
    }

    /// Run the names pass on `sql` over [`VERDICT_SCHEMA`] on a connection of
    /// `musq`, by `deadline`. Return its result, and whether its second try
    /// ran. Count the policies installed and verify the original definitions.
    async fn names_pass_tries(
        musq: &Musq,
        sql: &str,
        options: &SandboxQueryOptions,
        deadline: QueryDeadline,
    ) -> anyhow::Result<(crate::Result<()>, bool)> {
        let conn = Connection::connect_with(musq).await?;
        query(VERDICT_SCHEMA).execute(&conn).await?;
        pin(&conn).await?;
        let surface = QuerySurface::new().with_allowed_views(["v_items", "v_top"]);
        // Isolate the names-pass retry from the inventory scan, which may
        // itself time out on a zero-duration connection.
        let main_tables = ["items".to_owned(), "secrets".to_owned(), "tally".to_owned()];
        let before = temp_view_texts(&conn).await?;
        let calls = Cell::new(0);
        let last_denial = Arc::new(Mutex::new(None));
        let policy = |pass| {
            calls.set(calls.get() + 1);
            AuthorizerPolicy::from_surface_for_query(
                &surface,
                &[],
                &main_tables,
                Arc::clone(&last_denial),
                pass,
            )
        };
        let names_pass = check_names(&conn, &policy, sql, &last_denial, options, deadline)
            .await
            .flatten();
        check_views(&conn, &before).await?;
        let second_try = calls.get() == 2;
        conn.close().await?;
        Ok((names_pass, second_try))
    }

    /// Only a refusal that stubs for more views can resolve takes the second
    /// try of the names pass. A count of statements other than one and a
    /// limit of the statement are the same in each try.
    #[tokio::test]
    async fn only_a_refusal_that_stubs_can_resolve_takes_the_second_try() -> anyhow::Result<()> {
        let options = SandboxQueryOptions::new().limit_compound_select(2);
        for (sql, second_try) in [
            ("SELECT payload FROM secrets", true),
            ("SELECT id FROM v_items; SELECT 2", false),
            (
                "SELECT id FROM v_items UNION SELECT 1 UNION SELECT 2 UNION SELECT 3",
                false,
            ),
            ("SELECT ?999999999 FROM v_items", false),
            ("SELECT id FROM v_items, v_missing", false),
        ] {
            let (names_pass, tries) = names_pass_tries(
                &sandbox_musq(),
                sql,
                &options,
                QueryDeadline::start(options.timeout),
            )
            .await?;
            assert!(names_pass.is_err(), "`{sql}`");
            assert_eq!(tries, second_try, "`{sql}`: {names_pass:?}");
        }
        Ok(())
    }

    /// The second try does not depend on the message of a refusal: a view of
    /// a table whose name a message of a limit holds still takes it.
    #[tokio::test]
    async fn a_refusal_that_names_any_table_takes_the_second_try() -> anyhow::Result<()> {
        let conn = Connection::connect_with(&sandbox_musq()).await?;
        query(
            r#"CREATE TABLE "too large" (id INTEGER PRIMARY KEY);
               INSERT INTO "too large" VALUES (1);
               CREATE TEMP VIEW "v""q" AS SELECT id FROM main."too large";"#,
        )
        .execute(&conn)
        .await?;
        let surface = QuerySurface::new().with_allowed_view("v\"q");
        let result = execute_now(
            conn,
            &surface,
            r#"SELECT id FROM "v""q""#,
            &SandboxBindings::None,
            &SandboxQueryOptions::new(),
        )
        .await?;
        assert_eq!(result.rows.len(), 1);
        Ok(())
    }

    /// An interruption of the first compile ends the names pass: a second try
    /// would compile again. Here the statement timeout of the connection
    /// interrupts it, before the deadline of the query, so the error stays an
    /// interruption. SQLite checks the timeout while it gives unique names to
    /// the columns of a subquery.
    #[tokio::test]
    async fn an_interrupted_compile_takes_no_second_try() -> anyhow::Result<()> {
        let columns = vec!["1 AS x"; 1001].join(", ");
        let sql = format!("SELECT count(*) FROM (SELECT {columns}), v_items");
        let musq = Musq::new().statement_timeout(Duration::ZERO);
        let options = SandboxQueryOptions::new();
        let (names_pass, second_try) =
            names_pass_tries(&musq, &sql, &options, QueryDeadline::start(options.timeout)).await?;
        assert!(
            matches!(&names_pass, Err(Error::Sandbox(SandboxError::Sqlite(error))) if error.primary == PrimaryErrCode::Interrupt),
            "{names_pass:?}"
        );
        assert!(!second_try);
        Ok(())
    }

    /// One deadline bounds the whole query: a query whose deadline passed runs
    /// no compile of the statement, although each of its statements alone is
    /// far below the progress interval of the timeout.
    #[tokio::test]
    async fn a_query_ends_by_one_deadline() -> anyhow::Result<()> {
        let conn = Connection::connect_with(&Musq::new().statement_timeout(Duration::ZERO)).await?;
        query(VERDICT_SCHEMA).execute(&conn).await?;
        let outcome = execute_now(
            conn,
            &QuerySurface::new().with_allowed_view("v_items"),
            "SELECT id FROM v_items",
            &SandboxBindings::None,
            &SandboxQueryOptions::new().timeout(Duration::ZERO),
        )
        .await;
        assert!(
            matches!(outcome, Err(Error::Sandbox(SandboxError::Timeout(_)))),
            "{outcome:?}"
        );

        // A deadline that passed refuses the first try of the names pass.
        let options = SandboxQueryOptions::new();
        let passed = QueryDeadline {
            at: Some(Instant::now()),
            timeout: options.timeout,
        };
        let (names_pass, second_try) = names_pass_tries(
            &sandbox_musq(),
            "SELECT payload FROM secrets",
            &options,
            passed,
        )
        .await?;
        assert!(
            matches!(names_pass, Err(Error::Sandbox(SandboxError::Timeout(_)))),
            "{names_pass:?}"
        );
        assert!(!second_try);
        Ok(())
    }

    /// A hook that fails can leave an authorizer that refuses each pragma.
    /// The failure of the hook is the error, and `query_only` is on after it.
    #[tokio::test]
    async fn a_failed_hook_is_the_error_and_query_only_is_on() -> anyhow::Result<()> {
        let surface = QuerySurface::new()
            .with_temp_view("CREATE TEMP VIEW v_items AS SELECT id FROM main.items")
            .with_allowed_view("v_items")
            .with_prepare_hook(|conn, _sql, _work| {
                Box::pin(async move {
                    conn.set_authorizer(|action, _, _, _, _| {
                        if action == ActionCode::Pragma {
                            AuthResult::Deny
                        } else {
                            AuthResult::Ok
                        }
                    })
                    .await?;
                    Err(Error::Configuration("the hook failed".to_owned()))
                })
            });
        let mut conn = conn_with_views("SELECT 1").await?;
        let options = SandboxQueryOptions::new();
        let outcome = query_in_two_passes(
            &mut conn,
            None,
            &surface,
            "SELECT id FROM v_items",
            &SandboxBindings::None,
            &options,
            QueryDeadline::start(options.timeout),
            CappedRows::new(
                &options,
                &crate::SandboxWork::new(&options),
                ReadMode::Query,
            )?,
        )
        .await;
        assert!(
            matches!(&outcome, Err(Error::Configuration(message)) if message == "the hook failed"),
            "{outcome:?}"
        );
        conn.clear_authorizer().await?;
        let query_only = query("PRAGMA query_only").fetch_all(&conn).await?;
        assert_eq!(query_only[0].get_value_idx::<i64>(0)?, 1);
        conn.close().await?;
        Ok(())
    }

    /// A refused query leaves its connection with stubs and a read
    /// transaction, and the sandbox closes that connection: right after the
    /// refusal a writer takes the database at once.
    #[tokio::test]
    async fn a_refused_query_closes_its_connection() -> anyhow::Result<()> {
        let dir = tempfile::tempdir()?;
        let path = dir.path().join("sandbox.db");
        let writer = Connection::connect_with(
            &Musq::new()
                .filename(&path)
                .create_if_missing(true)
                .busy_timeout(Duration::ZERO),
        )
        .await?;
        query(
            "CREATE TABLE items (id INTEGER PRIMARY KEY, name TEXT NOT NULL);
             CREATE TABLE secrets (payload TEXT NOT NULL);",
        )
        .execute(&writer)
        .await?;
        let surface = QuerySurface::new()
            .with_temp_view("CREATE TEMP VIEW v_items AS SELECT id, name FROM main.items")
            .with_temp_view("CREATE TEMP VIEW v_top AS SELECT id FROM main.items")
            .with_allowed_views(["v_items", "v_top"]);
        let sandbox = ReadOnlySandbox::from_surface(&path, false, surface);
        let refused = sandbox
            .query(
                "SELECT payload FROM secrets",
                &SandboxBindings::None,
                &SandboxQueryOptions::new(),
            )
            .await;
        assert!(
            matches!(refused, Err(Error::Sandbox(SandboxError::Denied(_)))),
            "{refused:?}"
        );
        query("BEGIN EXCLUSIVE").execute(&writer).await?;
        query("COMMIT").execute(&writer).await?;
        writer.close().await?;
        Ok(())
    }

    /// Surface whose `wait()` counts its calls and, on call `slow`, returns
    /// only after `timeout`: the deadline of a query of that timeout has then
    /// passed. A statement of a few operations that calls it never reaches
    /// the interval at which a statement checks the deadline.
    fn waiting_surface(calls: &Arc<AtomicUsize>, slow: usize, timeout: Duration) -> QuerySurface {
        let calls = Arc::clone(calls);
        QuerySurface::new()
            .with_temp_view("CREATE TEMP VIEW v_items AS SELECT id FROM main.items")
            .with_allowed_view("v_items")
            .with_allowed_function("wait")
            .with_prepare_hook(move |conn, _sql, _work| {
                let calls = Arc::clone(&calls);
                Box::pin(async move {
                    conn.register_function("wait", 0, FunctionFlags::default(), move |_args| {
                        if calls.fetch_add(1, Ordering::SeqCst) + 1 == slow {
                            thread::sleep(timeout);
                        }
                        Ok(Value::Null { type_info: None })
                    })
                    .await
                })
            })
    }

    /// Enforce the deadline on both the first row and the one lookahead step.
    #[tokio::test]
    async fn a_row_after_the_deadline_is_a_timeout() -> anyhow::Result<()> {
        let timeout = Duration::from_millis(100);
        for (slow, max_rows) in [(1, 1000), (2, 1)] {
            let calls = Arc::new(AtomicUsize::new(0));
            let conn =
                conn_with_views("INSERT INTO items VALUES (1, 'a'), (2, 'b'), (3, 'c')").await?;
            let outcome = execute_now(
                conn,
                &waiting_surface(&calls, slow, timeout),
                "SELECT wait() FROM v_items",
                &SandboxBindings::None,
                &SandboxQueryOptions::new()
                    .timeout(timeout)
                    .max_rows(max_rows),
            )
            .await;
            assert_eq!(calls.load(Ordering::SeqCst), slow, "{slow}: {outcome:?}");
            assert!(
                matches!(outcome, Err(Error::Sandbox(SandboxError::Timeout(_)))),
                "{slow}: {outcome:?}"
            );
        }
        Ok(())
    }

    /// A hook does not start after the deadline: the first hook here returns
    /// after the timeout, and the second does not run.
    #[tokio::test]
    async fn a_hook_does_not_start_after_the_deadline() -> anyhow::Result<()> {
        let timeout = Duration::from_millis(50);
        let second = Arc::new(AtomicBool::new(false));
        let ran = Arc::clone(&second);
        let surface = QuerySurface::new()
            .with_temp_view("CREATE TEMP VIEW v_items AS SELECT id FROM main.items")
            .with_allowed_view("v_items")
            .with_prepare_hook(move |_conn, _sql, _work| {
                Box::pin(async move {
                    thread::sleep(timeout);
                    Ok(())
                })
            })
            .with_prepare_hook(move |_conn, _sql, _work| {
                let ran = Arc::clone(&ran);
                Box::pin(async move {
                    ran.store(true, Ordering::SeqCst);
                    Ok(())
                })
            });
        let conn = conn_with_views("SELECT 1").await?;
        let outcome = execute_now(
            conn,
            &surface,
            "SELECT id FROM v_items",
            &SandboxBindings::None,
            &SandboxQueryOptions::new().timeout(timeout),
        )
        .await;
        assert!(
            matches!(outcome, Err(Error::Sandbox(SandboxError::Timeout(_)))),
            "{outcome:?}"
        );
        assert!(!second.load(Ordering::SeqCst));
        Ok(())
    }

    /// An interruption before the deadline, by a hook or by a function of
    /// the surface in the statement, is not a timeout.
    #[tokio::test]
    async fn an_interruption_before_the_deadline_is_no_timeout() -> anyhow::Result<()> {
        let cancelling = |in_hook: bool| {
            QuerySurface::new()
                .with_temp_view("CREATE TEMP VIEW v_items AS SELECT id FROM main.items")
                .with_allowed_view("v_items")
                .with_allowed_function("cancel")
                .with_prepare_hook(move |conn, _sql, _work| {
                    Box::pin(async move {
                        let handle = conn.interrupt_handle();
                        conn.register_function(
                            "cancel",
                            0,
                            FunctionFlags::default(),
                            move |_args| {
                                handle.interrupt();
                                Ok(Value::Null { type_info: None })
                            },
                        )
                        .await?;
                        if in_hook {
                            query(
                                "WITH RECURSIVE t(x) AS (SELECT cancel() UNION ALL \
                                 SELECT x FROM t) SELECT count(*) FROM t",
                            )
                            .execute(&*conn)
                            .await?;
                        }
                        Ok(())
                    })
                })
        };
        for (in_hook, sql) in [
            (true, "SELECT id FROM v_items"),
            (
                false,
                "WITH RECURSIVE t(x) AS (SELECT cancel() UNION ALL SELECT x FROM t) \
                 SELECT count(*) FROM t, v_items",
            ),
        ] {
            let conn = conn_with_views("INSERT INTO items VALUES (1, 'one')").await?;
            let outcome = execute_now(
                conn,
                &cancelling(in_hook),
                sql,
                &SandboxBindings::None,
                &SandboxQueryOptions::new(),
            )
            .await;
            assert!(
                matches!(&outcome, Err(Error::Sandbox(SandboxError::Sqlite(error))) if error.primary == PrimaryErrCode::Interrupt),
                "{in_hook}: {outcome:?}"
            );
        }
        Ok(())
    }

    #[test]
    fn missing_module_classification_requires_a_prepare_error() {
        for (code, stage) in [
            (SQLITE_CORRUPT, SandboxStage::Prepare),
            (SQLITE_ERROR, SandboxStage::Setup),
            (SQLITE_ERROR, SandboxStage::Execute),
        ] {
            let error = Error::Sqlite(SqliteError::from_code(code, "no such module: fts5"));
            assert!(matches!(super::redact_sqlite(error, stage, None),
                Error::Sandbox(SandboxError::Sqlite(failure)) if failure.kind == SandboxFailureKind::Other));
        }
    }

    /// Only a refusal of the policy, which SQLite reports as `SQLITE_AUTH`,
    /// takes the second try. The message of a refusal does not count.
    #[test]
    fn only_a_refusal_of_the_policy_takes_the_second_try() {
        let sqlite = |code, message: &str| Error::Sqlite(SqliteError::from_code(code, message));
        for (refusal, resolvable) in [
            (sqlite(SQLITE_AUTH, "not authorized"), true),
            (
                sqlite(SQLITE_AUTH, "access to too large.id is prohibited"),
                true,
            ),
            (sqlite(SQLITE_INTERRUPT, "interrupted"), false),
            (sqlite(SQLITE_ERROR, "no such table: v_gone"), false),
            (sqlite(SQLITE_TOOBIG, "string or blob too big"), false),
            (
                sqlite(SQLITE_ERROR, "too many terms in compound SELECT"),
                false,
            ),
            (
                sqlite(
                    SQLITE_ERROR,
                    "variable number must be between ?1 and ?250000",
                ),
                false,
            ),
            (
                Error::Sandbox(SandboxError::Rejected(SandboxRejection::Multiple)),
                false,
            ),
        ] {
            assert_eq!(stubs_can_resolve(&refusal), resolvable, "{refusal:?}");
        }
    }

    #[tokio::test]
    async fn sqlite_counts_the_statements_of_a_sandbox_query() -> anyhow::Result<()> {
        let surface = QuerySurface::new()
            .with_temp_view("CREATE TEMP VIEW v_items AS SELECT id, name FROM main.items;")
            .with_allowed_view("v_items");
        for (sql, one) in [
            ("SELECT id FROM v_items", true),
            ("SELECT id FROM v_items; -- a comment", true),
            ("SELECT 1; SELECT 2", false),
            ("-- no statement", false),
        ] {
            let conn = conn_with_views("SELECT 1").await?;
            let outcome = execute_now(
                conn,
                &surface,
                sql,
                &SandboxBindings::None,
                &SandboxQueryOptions::new(),
            )
            .await;
            let refused = matches!(
                &outcome,
                Err(Error::Sandbox(SandboxError::Rejected(
                    SandboxRejection::Multiple | SandboxRejection::Empty
                )))
            );
            assert_eq!(outcome.is_ok(), one, "`{sql}` gave {outcome:?}");
            assert_eq!(refused, !one, "`{sql}` gave {outcome:?}");
        }
        Ok(())
    }

    /// Surface whose hook creates the view `v_gone` and registers `ran()`,
    /// which records its call. With `corrupt`, the hook writes a text into the
    /// schema row of the view that SQLite cannot compile again, so the views
    /// cannot come back after the names pass.
    fn surface_with_probe(ran: &Arc<AtomicBool>, corrupt: bool) -> QuerySurface {
        let ran = Arc::clone(ran);
        QuerySurface::new()
            .with_allowed_view("v_gone")
            .with_allowed_function("ran")
            .with_prepare_hook(move |conn, _sql, _work| {
                let ran = Arc::clone(&ran);
                Box::pin(async move {
                    conn.register_function("ran", 0, FunctionFlags::default(), move |_args| {
                        ran.store(true, Ordering::SeqCst);
                        Ok(Value::Null { type_info: None })
                    })
                    .await?;
                    query("CREATE TEMP VIEW v_gone AS SELECT 1 AS one")
                        .execute(&*conn)
                        .await?;
                    if corrupt {
                        for sql in [
                            "PRAGMA writable_schema = ON",
                            "UPDATE temp.sqlite_schema SET sql = 'CREATE VIEW v_gone AS SELECT FROM' \
                             WHERE name = 'v_gone'",
                            "PRAGMA writable_schema = OFF",
                        ] {
                            query(sql).execute(&*conn).await?;
                        }
                    }
                    Ok(())
                })
            })
    }

    #[tokio::test]
    async fn a_query_whose_views_cannot_come_back_runs_no_statement() -> anyhow::Result<()> {
        for corrupt in [false, true] {
            let ran = Arc::new(AtomicBool::new(false));
            let conn = Connection::connect_with(&sandbox_musq()).await?;
            let outcome = execute_now(
                conn,
                &surface_with_probe(&ran, corrupt),
                "SELECT ran() FROM v_gone",
                &SandboxBindings::None,
                &SandboxQueryOptions::new(),
            )
            .await;
            assert_eq!(outcome.is_err(), corrupt, "{outcome:?}");
            assert_eq!(ran.load(Ordering::SeqCst), !corrupt, "{outcome:?}");
        }
        Ok(())
    }

    #[test]
    fn cte_extractor_parses_top_level_nested_quoted_and_materialized_ctes() -> anyhow::Result<()> {
        let simple = inspect_statement(
            "WITH RECURSIVE c1(a, b) AS MATERIALIZED (SELECT 1, 2), \
             \"c\"\"2\" AS NOT MATERIALIZED (SELECT a FROM c1), \
             [c3] AS (WITH inner_cte AS (SELECT 1) SELECT * FROM inner_cte) \
             SELECT * FROM [c3] WHERE 'WITH fake AS (SELECT 1)' != ''",
            u32::MAX,
        )?;
        assert_eq!(
            simple,
            vec![
                CteDef {
                    name: "c1".to_owned(),
                    top_level: true,
                },
                CteDef {
                    name: "c\"2".to_owned(),
                    top_level: true,
                },
                CteDef {
                    name: "c3".to_owned(),
                    top_level: true,
                },
                CteDef {
                    name: "inner_cte".to_owned(),
                    top_level: false,
                },
            ]
        );

        let explained = inspect_statement(
            "EXPLAIN QUERY PLAN /* comment */ WITH `bt` AS (SELECT 1) SELECT * FROM `bt`",
            u32::MAX,
        )?;
        assert_eq!(
            explained,
            vec![CteDef {
                name: "bt".to_owned(),
                top_level: true,
            }]
        );

        Ok(())
    }
}
