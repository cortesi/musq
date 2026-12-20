//! On-disk identity and canonical-path pinning for database files.

#[cfg(not(unix))]
use std::time::SystemTime;
use std::{
    fs, io,
    path::{Path, PathBuf},
};

use crate::{Error, Result, SandboxError};

/// On-disk identity of a regular database file.
///
/// On Unix, this pairs the device ID and inode number (`dev`, `ino`) to detect
/// persistent file replacement or symbolic-link redirection across opens when
/// the path spelling does not change. On other platforms, this records the file
/// length and modification timestamp.
///
/// Path-based re-verification assumes untrusted principals do not control
/// ancestor directories of the pinned canonical path.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Hash)]
pub struct FileIdentity {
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

impl FileIdentity {
    /// Extract the on-disk identity from already-fetched file metadata.
    #[must_use]
    pub fn from_metadata(metadata: &fs::Metadata) -> Self {
        #[cfg(unix)]
        {
            use std::os::unix::fs::MetadataExt as _;
            Self {
                dev: metadata.dev(),
                ino: metadata.ino(),
            }
        }
        #[cfg(not(unix))]
        {
            Self {
                len: metadata.len(),
                modified: metadata.modified().ok(),
            }
        }
    }

    /// Capture the on-disk identity from an open regular file handle.
    ///
    /// Returns [`io::ErrorKind::InvalidData`] if the open handle does not refer
    /// to a regular file.
    pub fn from_file(file: &fs::File) -> io::Result<Self> {
        let metadata = file.metadata()?;
        if !metadata.is_file() {
            return Err(io::Error::new(
                io::ErrorKind::InvalidData,
                "database target is not a regular file",
            ));
        }
        Ok(Self::from_metadata(&metadata))
    }

    /// Capture the on-disk identity of `path` by following symbolic links, if
    /// it exists.
    pub(super) fn of_path(path: &Path) -> Option<Self> {
        fs::metadata(path)
            .ok()
            .map(|meta| Self::from_metadata(&meta))
    }
}

/// Canonical path and on-disk identity pinned for a sandbox target.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct PinnedFile {
    /// Canonical filesystem path with no symbolic links in any component.
    canonical_path: PathBuf,
    /// On-disk identity captured at authorization or sandbox construction.
    identity: FileIdentity,
    /// Whether repeated opens must enforce [`FileIdentity`] equality.
    ///
    /// Unix `(dev, ino)` is stable across in-place SQLite writes. Non-Unix
    /// metadata (`len`, `modified`) changes on concurrent writes, so repeated
    /// opens only enforce it when the sandbox opens the file as immutable.
    check_identity: bool,
}

impl PinnedFile {
    /// Canonicalize `path`, require a regular file, and pin its identity.
    pub fn pin_path(path: &Path, immutable: bool) -> io::Result<Self> {
        let canonical_path = fs::canonicalize(path)?;
        let metadata = fs::symlink_metadata(&canonical_path)?;
        if !metadata.file_type().is_file() {
            return Err(io::Error::new(
                io::ErrorKind::InvalidData,
                "database target is not a regular file",
            ));
        }
        let identity = FileIdentity::from_metadata(&metadata);
        let pinned = Self {
            canonical_path,
            identity,
            check_identity: cfg!(unix) || immutable,
        };
        pinned
            .verify()
            .map_err(|_| io::Error::new(io::ErrorKind::InvalidData, "database target changed"))?;
        Ok(pinned)
    }

    /// Canonicalize `path` and verify that it resolves to a regular file
    /// matching the caller-supplied `identity`.
    pub fn with_identity(path: &Path, identity: FileIdentity, immutable: bool) -> Result<Self> {
        let canonical_path =
            fs::canonicalize(path).map_err(|_| Error::Sandbox(SandboxError::TargetChanged))?;
        let metadata = fs::symlink_metadata(&canonical_path)
            .map_err(|_| Error::Sandbox(SandboxError::TargetChanged))?;
        if !metadata.file_type().is_file() || FileIdentity::from_metadata(&metadata) != identity {
            return Err(SandboxError::TargetChanged.into());
        }
        let pinned = Self {
            canonical_path,
            identity,
            check_identity: cfg!(unix) || immutable,
        };
        pinned.verify()?;
        Ok(pinned)
    }

    /// Return the pinned canonical path.
    pub fn canonical_path(&self) -> &Path {
        &self.canonical_path
    }

    /// Return the pinned on-disk identity.
    pub const fn identity(&self) -> FileIdentity {
        self.identity
    }

    /// Require a stable identity and refuse aliases of the database or its
    /// SQLite sidecars. Never open another descriptor to check these files:
    /// closing it could release this process's POSIX locks.
    pub(crate) fn verify_writer(&self) -> Result<()> {
        self.verify()?;
        for suffix in ["", "-journal", "-wal", "-shm"] {
            let mut path = self.canonical_path.as_os_str().to_owned();
            path.push(suffix);
            match fs::symlink_metadata(path) {
                Ok(metadata) if single_file(&metadata) => {}
                Err(err) if !suffix.is_empty() && err.kind() == io::ErrorKind::NotFound => {}
                _ => return Err(SandboxError::TargetChanged.into()),
            }
        }
        Ok(())
    }

    /// Verify that the pinned canonical path still resolves to itself without
    /// traversing any symbolic link and still names the same regular file.
    pub fn verify(&self) -> Result<()> {
        let resolved = fs::canonicalize(&self.canonical_path)
            .map_err(|_| Error::Sandbox(SandboxError::TargetChanged))?;
        if resolved != self.canonical_path {
            return Err(SandboxError::TargetChanged.into());
        }
        let metadata = fs::symlink_metadata(&self.canonical_path)
            .map_err(|_| Error::Sandbox(SandboxError::TargetChanged))?;
        if !metadata.file_type().is_file() {
            return Err(SandboxError::TargetChanged.into());
        }
        if self.check_identity && FileIdentity::from_metadata(&metadata) != self.identity {
            return Err(SandboxError::TargetChanged.into());
        }
        Ok(())
    }
}

/// Only Unix file identities stay stable across writes on supported hosts.
#[cfg(unix)]
fn single_file(metadata: &fs::Metadata) -> bool {
    use std::os::unix::fs::MetadataExt as _;
    metadata.is_file() && metadata.nlink() == 1
}

/// Never authorize writes by length and timestamp alone.
#[cfg(not(unix))]
fn single_file(_metadata: &fs::Metadata) -> bool {
    false
}
