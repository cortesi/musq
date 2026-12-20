use std::{
    ffi::CString,
    io,
    ptr::{null, null_mut},
    sync::{
        Arc,
        atomic::{AtomicU64, Ordering},
    },
    time::Duration,
};

use libsqlite3_sys::{
    SQLITE_OPEN_CREATE, SQLITE_OPEN_EXRESCODE, SQLITE_OPEN_FULLMUTEX, SQLITE_OPEN_NOFOLLOW,
    SQLITE_OPEN_NOMUTEX, SQLITE_OPEN_READONLY, SQLITE_OPEN_READWRITE,
};

use crate::{
    Error, Musq, Result, SandboxError, SandboxLimits,
    database::PinnedFile,
    error::ExtendedErrCode,
    musq::GuardSlot,
    sqlite::{
        connection::{ConnectionState, LogSettings, StatementCache, handle::ConnectionHandle},
        ffi,
        function::{RegisteredCollation, RegisteredFunction, register_all},
        quota,
    },
};

/// Monotonic counter for naming worker threads.
static THREAD_ID: AtomicU64 = AtomicU64::new(0);

/// Derived parameters for establishing a SQLite connection.
pub struct EstablishParams {
    /// The worker owns these parameters until after it drops its SQLite handle.
    _guard: GuardSlot,
    /// Database filename as a C-compatible string.
    filename: CString,
    /// SQLite open flags.
    open_flags: i32,
    /// Optional canonical path and on-disk identity verified around open.
    pinned_file: Option<PinnedFile>,
    /// Busy timeout to apply after connection.
    busy_timeout: Duration,
    /// Logging configuration.
    log_settings: LogSettings,
    /// Statement cache capacity.
    statement_cache_capacity: usize,
    /// Parser stack depth limit to apply with sqlite3_limit().
    parser_depth_limit: Option<i32>,
    /// Whether double-quoted string literals are accepted.
    double_quoted_strings: bool,
    /// Whether schema objects are trusted for non-innocuous functions.
    trusted_schema: bool,
    /// Whether SQLite defensive mode is enabled.
    defensive: bool,
    /// Limits to install before running the first pragma.
    sandbox_limits: Option<SandboxLimits>,
    /// Cumulative operation budget. Begin counting before the first pragma.
    pub(crate) sandbox_work: Option<crate::SandboxWork>,
    /// Optional per-statement runtime limit.
    pub(crate) statement_timeout: Option<Duration>,
    /// Thread name for connection worker.
    pub(crate) thread_name: String,
    /// Size of the command channel to the worker.
    pub(crate) command_channel_size: usize,
    /// Scalar functions to register after open.
    functions: Vec<Arc<RegisteredFunction>>,
    /// Collations to register after open.
    collations: Vec<Arc<RegisteredCollation>>,
}

impl EstablishParams {
    /// Build connection parameters from user options.
    pub fn from_options(options: &Musq) -> Result<Self> {
        let mut filename = options
            .filename
            .to_str()
            .ok_or_else(|| {
                io::Error::new(
                    io::ErrorKind::InvalidData,
                    "filename passed to SQLite must be valid UTF-8",
                )
            })?
            .to_owned();

        // By default, we connect to an in-memory database.
        // [SQLITE_OPEN_NOMUTEX] will instruct [sqlite3_open_v2] to return an
        // error if it cannot satisfy our wish for a thread-safe,
        // lock-free connection object

        let mut flags = if options.serialized {
            SQLITE_OPEN_FULLMUTEX
        } else {
            SQLITE_OPEN_NOMUTEX
        };

        flags |= if options.read_only {
            SQLITE_OPEN_READONLY
        } else if options.create_if_missing {
            SQLITE_OPEN_CREATE | SQLITE_OPEN_READWRITE
        } else {
            SQLITE_OPEN_READWRITE
        };
        flags |= SQLITE_OPEN_EXRESCODE;
        if options.nofollow || options.pinned_file.is_some() {
            flags |= SQLITE_OPEN_NOFOLLOW;
        }

        let mut query_params: Vec<String> = vec![];

        if options.immutable {
            query_params.push("immutable=true".into())
        }

        if options.sandbox_work.is_some() && options.vfs.is_some() {
            return Err(Error::Configuration(
                "a sandbox owns its temporary file system".into(),
            ));
        }
        if let Some(vfs) = &options.vfs {
            query_params.push(format!("vfs={vfs}"))
        }

        // SQLite can parse file: URIs even without SQLITE_OPEN_URI. A
        // caller-supplied vfs parameter would override the worker's VFS.
        if !query_params.is_empty() || options.sandbox_work.is_some() {
            let encoded = encode_sqlite_uri_path(&filename);
            // Use an empty authority for absolute paths, including // paths.
            let authority = if encoded.starts_with('/') { "//" } else { "" };
            filename = format!("file:{authority}{encoded}?{}", query_params.join("&"));
            flags |= libsqlite3_sys::SQLITE_OPEN_URI;
        }

        let filename = CString::new(filename).map_err(|_| {
            io::Error::new(
                io::ErrorKind::InvalidData,
                "filename passed to SQLite must not contain nul bytes",
            )
        })?;

        if options.statement_cache_capacity == 0 {
            return Err(Error::Configuration(
                "statement_cache_capacity must be at least 1".into(),
            ));
        }

        let parser_depth_limit = validate_parser_depth_limit(options.parser_depth_limit)?;

        Ok(Self {
            _guard: options.guard.clone(),
            filename,
            open_flags: flags,
            pinned_file: options.pinned_file.clone(),
            busy_timeout: options.busy_timeout,
            log_settings: options.log_settings,
            statement_cache_capacity: options.statement_cache_capacity,
            parser_depth_limit,
            double_quoted_strings: options.double_quoted_strings,
            trusted_schema: options.trusted_schema,
            defensive: options.defensive,
            sandbox_limits: options.sandbox_limits,
            sandbox_work: options.sandbox_work.clone(),
            statement_timeout: options.statement_timeout,
            thread_name: (options.thread_name)(THREAD_ID.fetch_add(1, Ordering::AcqRel)),
            command_channel_size: options.command_channel_size,
            functions: options.functions.clone(),
            collations: options.collations.clone(),
        })
    }

    /// Establish a new SQLite connection.
    ///
    /// The configured busy timeout is converted to milliseconds for
    /// [`sqlite3_busy_timeout`]. If the duration exceeds `i32::MAX`
    /// milliseconds, it is clamped to `i32::MAX`.
    pub(crate) fn establish(&self) -> Result<ConnectionState> {
        let mut handle = null_mut();

        let writer = self.pinned_file.as_ref().filter(|_| {
            self.sandbox_work.is_some() && self.open_flags & SQLITE_OPEN_READWRITE != 0
        });
        let vfs = if let Some(work) = &self.sandbox_work {
            quota::install(work.clone(), writer.cloned())
                .ok_or_else(|| {
                    Error::Configuration("private SQLite temporary storage is unavailable".into())
                })?
                .as_ptr()
        } else {
            null()
        };

        if let Some(pinned) = &self.pinned_file {
            pinned.verify()?;
            #[cfg(test)]
            test_hooks::fire_before_open(pinned.canonical_path());
        }

        // <https://www.sqlite.org/c3ref/open.html>
        // SAFETY: `filename` is a valid CString; `handle` is a local
        // out-parameter and vfs is null or a static C string.
        let open_res =
            unsafe { ffi::open_v2(self.filename.as_ptr(), &mut handle, self.open_flags, vfs) };

        if let Err(e) = open_res {
            // handle is already closed inside `open_v2`
            if self.pinned_file.is_some() && e.extended == Some(ExtendedErrCode::CantOpenSymlink) {
                return Err(SandboxError::TargetChanged.into());
            }
            return Err(e.into());
        }

        if handle.is_null() {
            // Failed to allocate memory
            return Err(Error::Io(io::Error::new(
                io::ErrorKind::OutOfMemory,
                "SQLite is unable to allocate memory to hold the sqlite3 object",
            )));
        }

        // SAFE: tested for NULL just above and open_v2 succeeded
        let handle = unsafe { ConnectionHandle::new(handle) };

        if let Some(pinned) = &self.pinned_file {
            #[cfg(test)]
            test_hooks::fire_after_open(pinned.canonical_path());
            pinned.verify()?;
            // SAFETY: `handle` is a newly opened live connection owned by this
            // thread.
            if unsafe { ffi::main_db_has_moved(handle.as_ptr()) }.map_err(Error::from)? {
                return Err(SandboxError::TargetChanged.into());
            }
        }

        if self.sandbox_work.is_some() {
            // An auxiliary sorter thread has no connection-local owner.
            // SAFETY: the connection belongs to this worker and is still idle.
            unsafe {
                ffi::limit(
                    handle.as_ptr(),
                    libsqlite3_sys::SQLITE_LIMIT_WORKER_THREADS,
                    0,
                )
            };
        }

        // Configure a busy timeout
        // This causes SQLite to automatically sleep in increasing intervals
        // until the time when there is something locked during
        // [sqlite3_step].
        //
        // We also need to convert the u128 value to i32. If the value
        // overflows, we clamp to `i32::MAX` to comply with SQLite's
        // API.
        let ms = i32::try_from(self.busy_timeout.as_millis()).unwrap_or(i32::MAX);

        // SAFETY: `handle` is a newly opened live connection.
        unsafe { ffi::busy_timeout(handle.as_ptr(), ms) }.map_err(Error::from)?;

        set_db_config_flag(
            &handle,
            ffi::DbConfigIntOp::DqsDdl,
            self.double_quoted_strings,
        )?;
        set_db_config_flag(
            &handle,
            ffi::DbConfigIntOp::DqsDml,
            self.double_quoted_strings,
        )?;
        set_db_config_flag(
            &handle,
            ffi::DbConfigIntOp::TrustedSchema,
            self.trusted_schema,
        )?;
        set_db_config_flag(&handle, ffi::DbConfigIntOp::Defensive, self.defensive)?;

        if let Some(limit) = self.parser_depth_limit {
            unsafe {
                ffi::limit(
                    handle.as_ptr(),
                    libsqlite3_sys::SQLITE_LIMIT_PARSER_DEPTH,
                    limit,
                )
            };
        }

        if let Some(limits) = self.sandbox_limits {
            configure_sandbox(&handle, limits, writer.is_some())?;
        } else {
            #[cfg(feature = "vec")]
            // SAFETY: this new connection belongs to the driver.
            unsafe { ffi::register_vec(handle.as_ptr()) }.map_err(Error::from)?;
        }

        // SAFETY: `handle` is a newly opened live connection.
        unsafe { register_all(handle.as_ptr(), &self.functions, &self.collations) }?;

        Ok(ConnectionState {
            handle,
            statements: StatementCache::new(self.statement_cache_capacity),
            transaction_depth: 0,
            log_settings: self.sandbox_limits.is_none().then_some(self.log_settings),
            stats: Default::default(),
        })
    }
}

/// SQLite can read the schema as early as the first connection pragma.
/// A limit above the compiled maximum is silently clamped, so check each one.
fn configure_sandbox(handle: &ConnectionHandle, limits: SandboxLimits, writer: bool) -> Result<()> {
    // SAFETY: the worker exclusively owns this open handle.
    unsafe { ffi::disable_extension_loading(handle.as_ptr()) }.map_err(Error::from)?;
    set_db_config_flag(handle, ffi::DbConfigIntOp::EnableLoadExtension, false)?;
    // Writers must preserve application constraints. Their authorizer
    // checks actions in stored views and triggers as well as caller SQL.
    set_db_config_flag(handle, ffi::DbConfigIntOp::EnableView, writer)?;
    set_db_config_flag(handle, ffi::DbConfigIntOp::EnableTrigger, writer)?;
    for (kind, requested) in limits.settings()? {
        let code = kind.as_sqlite_code();
        // SAFETY: the worker owns the handle and code is a SQLite limit id.
        let actual = unsafe {
            ffi::limit(handle.as_ptr(), code, requested);
            ffi::limit(handle.as_ptr(), code, -1)
        };
        if actual != requested {
            return Err(Error::Configuration(format!(
                "sandbox limit {kind:?} requested {requested}, SQLite applied {actual}"
            )));
        }
    }
    Ok(())
}

/// Percent-encode reserved SQLite URI characters in a filesystem path so
/// paths containing `%`, `?`, or `#` open cleanly under `SQLITE_OPEN_URI`.
fn encode_sqlite_uri_path(path: &str) -> String {
    let mut encoded = String::with_capacity(path.len());
    for ch in path.chars() {
        match ch {
            '%' => encoded.push_str("%25"),
            '?' => encoded.push_str("%3F"),
            '#' => encoded.push_str("%23"),
            other => encoded.push(other),
        }
    }
    encoded
}

/// Apply a boolean `sqlite3_db_config` switch and require SQLite to report the
/// same value.
fn set_db_config_flag(handle: &ConnectionHandle, op: ffi::DbConfigIntOp, on: bool) -> Result<()> {
    let value = i32::from(on);
    let configured =
        unsafe { ffi::db_config_int(handle.as_ptr(), op, value) }.map_err(Error::from)?;
    if configured != value {
        return Err(Error::Protocol(format!(
            "SQLite reported db_config {configured} after setting {value}"
        )));
    }
    Ok(())
}

/// Validate the configured parser depth limit.
fn validate_parser_depth_limit(limit: Option<u32>) -> Result<Option<i32>> {
    let Some(limit) = limit else {
        return Ok(None);
    };

    if limit == 0 {
        return Err(Error::Configuration(
            "parser_depth_limit must be greater than zero".into(),
        ));
    }

    i32::try_from(limit).map(Some).map_err(|_| {
        Error::Configuration(format!("parser_depth_limit must fit into i32, got {limit}"))
    })
}

#[cfg(test)]
mod test_hooks {
    use std::{
        collections::HashMap,
        path::{Path, PathBuf},
        sync::{Mutex, OnceLock},
    };

    /// One-shot callback invoked around `sqlite3_open_v2` for one canonical
    /// path.
    type Hook = Box<dyn FnOnce() + Send>;

    /// Path-keyed hooks fired immediately before `sqlite3_open_v2`.
    fn before_open_map() -> &'static Mutex<HashMap<PathBuf, Hook>> {
        static HOOKS: OnceLock<Mutex<HashMap<PathBuf, Hook>>> = OnceLock::new();
        HOOKS.get_or_init(|| Mutex::new(HashMap::new()))
    }

    /// Path-keyed hooks fired immediately after `sqlite3_open_v2`.
    fn after_open_map() -> &'static Mutex<HashMap<PathBuf, Hook>> {
        static HOOKS: OnceLock<Mutex<HashMap<PathBuf, Hook>>> = OnceLock::new();
        HOOKS.get_or_init(|| Mutex::new(HashMap::new()))
    }

    /// Register a one-shot hook fired immediately before `sqlite3_open_v2` for
    /// `path`.
    pub(super) fn set_before_open(path: PathBuf, hook: impl FnOnce() + Send + 'static) {
        before_open_map()
            .lock()
            .expect("before_open hook mutex")
            .insert(path, Box::new(hook));
    }

    /// Register a one-shot hook fired immediately after `sqlite3_open_v2` for
    /// `path`.
    pub(super) fn set_after_open(path: PathBuf, hook: impl FnOnce() + Send + 'static) {
        after_open_map()
            .lock()
            .expect("after_open hook mutex")
            .insert(path, Box::new(hook));
    }

    /// Fire any registered pre-open hook for `path`.
    pub(super) fn fire_before_open(path: &Path) {
        let hook = before_open_map()
            .lock()
            .expect("before_open hook mutex")
            .remove(path);
        if let Some(hook) = hook {
            hook();
        }
    }

    /// Fire any registered post-open hook for `path`.
    pub(super) fn fire_after_open(path: &Path) {
        let hook = after_open_map()
            .lock()
            .expect("after_open hook mutex")
            .remove(path);
        if let Some(hook) = hook {
            hook();
        }
    }
}

#[cfg(test)]
mod tests {
    #[cfg(unix)]
    use std::{fs, os::unix::fs::symlink};

    #[cfg(unix)]
    use super::test_hooks;
    #[cfg(unix)]
    use crate::{
        Error, Musq, QuerySurface, ReadOnlySandbox, SandboxBindings, SandboxError,
        SandboxQueryOptions, query,
    };

    #[cfg(unix)]
    #[tokio::test]
    async fn cantopen_symlink_during_open_v2_maps_to_target_changed() -> anyhow::Result<()> {
        let dir = tempfile::tempdir()?;
        let data_dir = dir.path().join("data");
        let data_orig = dir.path().join("data_orig");
        let outside_dir = dir.path().join("outside");
        fs::create_dir(&data_dir)?;
        fs::create_dir(&outside_dir)?;

        let inside_path = data_dir.join("db.sqlite");
        let outside_path = outside_dir.join("db.sqlite");
        for path in [&inside_path, &outside_path] {
            let pool = Musq::new().create_if_missing(true).open(path).await?;
            query("CREATE TABLE t(v INTEGER)").execute(&pool).await?;
            pool.close().await;
        }

        let sandbox = ReadOnlySandbox::from_surface(&inside_path, false, QuerySurface::new());
        let canonical_target = sandbox.path().to_path_buf();
        let canonical_data = canonical_target
            .parent()
            .expect("data parent")
            .to_path_buf();
        let canonical_orig = fs::canonicalize(dir.path())?.join("data_orig");
        let canonical_outside = fs::canonicalize(&outside_dir)?;

        test_hooks::set_before_open(canonical_target, move || {
            fs::rename(&canonical_data, &canonical_orig).expect("rename data");
            symlink(&canonical_outside, &canonical_data).expect("symlink outside");
        });

        let err = sandbox
            .query(
                "SELECT 1",
                &SandboxBindings::None,
                &SandboxQueryOptions::new(),
            )
            .await
            .unwrap_err();
        assert!(
            matches!(err, Error::Sandbox(SandboxError::TargetChanged)),
            "expected SandboxError::TargetChanged from SQLITE_CANTOPEN_SYMLINK, got {err:?}"
        );
        let _ = (&data_orig, &outside_dir);
        Ok(())
    }

    #[cfg(unix)]
    #[tokio::test]
    async fn swap_and_back_across_open_v2_is_caught_by_main_db_has_moved() -> anyhow::Result<()> {
        let dir = tempfile::tempdir()?;
        let inside_path = dir.path().join("inside.sqlite");
        let backup_path = dir.path().join("inside.backup");
        let outside_path = dir.path().join("outside.sqlite");

        for (path, val) in [(&inside_path, 1_i64), (&outside_path, 2_i64)] {
            let pool = Musq::new().create_if_missing(true).open(path).await?;
            query("CREATE TABLE t(v INTEGER)").execute(&pool).await?;
            query("INSERT INTO t VALUES (?)")
                .bind(val)
                .execute(&pool)
                .await?;
            pool.close().await;
        }

        let sandbox = ReadOnlySandbox::from_surface(&inside_path, false, QuerySurface::new());
        let canonical_inside = sandbox.path().to_path_buf();
        let canonical_backup = fs::canonicalize(dir.path())?.join("inside.backup");
        let canonical_outside = fs::canonicalize(&outside_path)?;

        let pre_inside = canonical_inside.clone();
        let pre_backup = canonical_backup.clone();
        let pre_outside = canonical_outside.clone();
        test_hooks::set_before_open(canonical_inside.clone(), move || {
            fs::rename(&pre_inside, &pre_backup).expect("move original aside");
            fs::rename(&pre_outside, &pre_inside).expect("swap outside in");
        });

        let post_inside = canonical_inside.clone();
        let post_backup = canonical_backup.clone();
        let post_outside = canonical_outside.clone();
        test_hooks::set_after_open(canonical_inside, move || {
            fs::rename(&post_inside, &post_outside).expect("move outside back");
            fs::rename(&post_backup, &post_inside).expect("restore original");
        });

        let err = sandbox
            .query(
                "SELECT 1",
                &SandboxBindings::None,
                &SandboxQueryOptions::new(),
            )
            .await
            .unwrap_err();
        assert!(
            matches!(err, Error::Sandbox(SandboxError::TargetChanged)),
            "expected SandboxError::TargetChanged from SQLITE_FCNTL_HAS_MOVED, got {err:?}"
        );
        let _ = backup_path;
        Ok(())
    }
}
