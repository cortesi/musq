//! Canonical-path registry of shared writable [`Database`] handles.

#[cfg(not(unix))]
use std::time::SystemTime;
use std::{
    collections::HashMap,
    fs,
    path::{Path, PathBuf},
    sync::{Arc, Weak},
};

use tokio::sync::Mutex;

use super::{Database, DatabaseInner, Module, probe_existing_with_module};
use crate::{DatabaseOptions, Result};

/// On-disk identity of a database file so deleted-and-recreated paths do not
/// reuse a stale [`Database`] handle.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
struct FileIdentity {
    /// Device ID containing the file.
    #[cfg(unix)]
    dev: u64,
    /// Inode number of the file.
    #[cfg(unix)]
    ino: u64,
    /// File length in bytes.
    #[cfg(not(unix))]
    len: u64,
    /// File modification timestamp, when available.
    #[cfg(not(unix))]
    modified: Option<SystemTime>,
}

/// Captures the on-disk identity of `path`, if it exists.
fn file_identity(path: &Path) -> Option<FileIdentity> {
    let meta = fs::metadata(path).ok()?;
    #[cfg(unix)]
    {
        use std::os::unix::fs::MetadataExt as _;
        Some(FileIdentity {
            dev: meta.dev(),
            ino: meta.ino(),
        })
    }
    #[cfg(not(unix))]
    {
        Some(FileIdentity {
            len: meta.len(),
            modified: meta.modified().ok(),
        })
    }
}

/// Writable [`Database`] entry in [`DatabaseRegistry`].
#[derive(Debug)]
struct RegisteredDb {
    /// The shared database. The entry does not keep it open: the drop of its
    /// last clone closes it.
    db: Weak<DatabaseInner>,
    /// On-disk file identity recorded when the database was opened.
    identity: Option<FileIdentity>,
}

/// Host-owned canonical-path registry of shared writable [`Database`] handles.
///
/// Multiple providers or subsystems opening the same canonical path receive
/// clones of one [`Database`] instance (sharing one read pool and one
/// serialized FIFO writer) while any clone of it lives. The registry keeps no
/// database open: the drop of the last clone closes the database, its
/// connections, and its writer thread, and the next open opens it again. If
/// the file on disk is deleted or replaced, or if the shared pool is closed,
/// the next open replaces the entry with a fresh handle.
#[derive(Clone, Debug, Default)]
pub struct DatabaseRegistry {
    /// Writable databases keyed by canonical filesystem path.
    databases: Arc<Mutex<HashMap<PathBuf, RegisteredDb>>>,
}

impl DatabaseRegistry {
    /// Construct an empty [`DatabaseRegistry`].
    #[must_use]
    pub fn new() -> Self {
        Self::default()
    }

    /// Return a shared writable [`Database`] for `canonical`: the live database
    /// of the path, or a database opened with `options` when none lives, or
    /// when the file was deleted/replaced or the pool of the live one was
    /// closed.
    pub async fn open_writable(
        &self,
        canonical: &Path,
        options: DatabaseOptions,
    ) -> Result<Database> {
        let mut guard = self.databases.lock().await;
        if let Some(db) = live_entry(&mut guard, canonical, &options) {
            return Ok(db);
        }

        let db = Database::open(canonical, options).await?;
        register(&mut guard, canonical, &db);
        Ok(db)
    }

    /// Return a shared writable [`Database`] for an already-existing SQLite
    /// file at `canonical` without creating missing files or mutating absent,
    /// empty, non-SQLite, or header-mismatched files.
    pub async fn open_existing_writable(
        &self,
        canonical: &Path,
        options: DatabaseOptions,
    ) -> Result<Database> {
        let mut guard = self.databases.lock().await;
        if let Some(db) = live_entry(&mut guard, canonical, &options) {
            return Ok(db);
        }

        let db = Database::open_existing(canonical, options).await?;
        register(&mut guard, canonical, &db);
        Ok(db)
    }

    /// Return a shared writable [`Database`] for an already-existing SQLite
    /// file at `canonical` only if module `M` is already installed on it.
    ///
    /// When `canonical` is already live in this registry, verifies `M` on the
    /// live read pool with no extra disk open. On a cache miss, probes
    /// read-only before opening writable so absent, empty, non-SQLite, or
    /// foreign databases are neither created, mutated, nor cached.
    pub async fn open_existing_with_module<M: Module>(
        &self,
        canonical: &Path,
        options: DatabaseOptions,
    ) -> Result<Database> {
        let mut guard = self.databases.lock().await;
        if let Some(db) = live_entry(&mut guard, canonical, &options) {
            db.verify_module::<M>().await?;
            return Ok(db);
        }

        probe_existing_with_module::<M>(canonical, &options).await?;
        let db = Database::open_existing(canonical, options).await?;
        if let Err(err) = db.verify_module::<M>().await {
            db.close().await.ok();
            return Err(err);
        }
        register(&mut guard, canonical, &db);
        Ok(db)
    }

    /// Remove `canonical` from the registry, and return its database if a clone
    /// of it lives.
    pub async fn remove(&self, canonical: &Path) -> Option<Database> {
        let entry = self.databases.lock().await.remove(canonical)?;
        entry.db.upgrade().map(Database)
    }

    /// Return the number of registered databases that a clone keeps open.
    pub async fn len(&self) -> usize {
        let guard = self.databases.lock().await;
        guard
            .values()
            .filter(|entry| entry.db.strong_count() > 0)
            .count()
    }

    /// Return `true` when no clone keeps a registered database open.
    pub async fn is_empty(&self) -> bool {
        self.len().await == 0
    }
}

/// Record `db` as the live database of `canonical`, with the current on-disk
/// identity of the file.
fn register(guard: &mut HashMap<PathBuf, RegisteredDb>, canonical: &Path, db: &Database) {
    guard.insert(
        canonical.to_path_buf(),
        RegisteredDb {
            db: Arc::downgrade(&db.0),
            identity: file_identity(canonical),
        },
    );
}

/// Prune dropped handles and return a live [`Database`] for `canonical` when
/// its on-disk identity still matches and its pool is open.
fn live_entry(
    guard: &mut HashMap<PathBuf, RegisteredDb>,
    canonical: &Path,
    options: &DatabaseOptions,
) -> Option<Database> {
    guard.retain(|_, entry| entry.db.strong_count() > 0);
    if let Some(entry) = guard.get(canonical)
        && let Some(inner) = entry.db.upgrade()
    {
        let db = Database(inner);
        let same_file = entry.identity.is_some() && entry.identity == file_identity(canonical);
        if same_file && !db.pool().is_closed() {
            if let Some(guard) = &options.guard {
                db.retain_lifetime_guard(guard.0.clone());
            }
            return Some(db);
        }
    }
    guard.remove(canonical);
    None
}
