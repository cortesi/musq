//! Atomic publication of verified SQLite archives.

use std::{
    fs, io,
    path::{Path, PathBuf},
    pin::Pin,
    result,
    task::{Context, Poll},
};

use tempfile::Builder;
use tokio::task::JoinHandle;

use super::{Database, DatabaseOptions, ensure_parent_dir, sidecar_path};
use crate::{
    Connection, Error, Musq, Result, TransactionBehavior, query::QueryExecutor, query_scalar,
};

/// The result of an archive publication. A task owns the private directory
/// from creation through verification, rename and cleanup. Dropping this
/// handle detaches that task. To retain the actual outcome after a timeout,
/// pass a mutable reference to the timeout and await the handle afterward.
/// Rename commits the archive. A subsequent directory sync failure yields
/// [`Error::ArchivePublishedSyncFailed`].
#[must_use = "await publication to learn whether the rename succeeded"]
pub struct ArchivePublication<T, E>(JoinHandle<result::Result<T, E>>);

impl<T, E: From<Error>> Future for ArchivePublication<T, E> {
    type Output = result::Result<T, E>;
    fn poll(mut self: Pin<&mut Self>, cx: &mut Context<'_>) -> Poll<Self::Output> {
        Pin::new(&mut self.0)
            .poll(cx)
            .map(|joined| joined.unwrap_or_else(|_| Err(Error::WorkerCrashed.into())))
    }
}

/// The owner alone can rename the file and report the final sync result.
pub(super) fn publish<T, E, F>(
    db: &Database,
    out: &Path,
    build: impl FnOnce(PathBuf) -> F + Send + 'static,
    verify: impl for<'a> FnOnce(
        &'a Connection,
        &'a T,
    ) -> Pin<Box<dyn Future<Output = result::Result<(), E>> + Send + 'a>>
    + Send
    + 'static,
) -> ArchivePublication<T, E>
where
    T: Send + Sync + 'static,
    E: From<Error> + Send + 'static,
    F: Future<Output = result::Result<T, E>> + Send,
{
    let source = db.path().to_owned();
    let dest = out.to_owned();
    ArchivePublication(tokio::spawn(async move {
        let dest = destination(&source, &dest)?;
        let mut builder = Builder::new();
        #[cfg(unix)]
        {
            use std::os::unix::fs::PermissionsExt;
            builder.permissions(fs::Permissions::from_mode(0o700));
        }
        let stage = builder
            .prefix(".musq-")
            .tempdir_in(dest.parent().expect("absolute file path"))
            .map_err(Error::from)?;
        let candidate = stage.path().join("archive");
        let value = build(candidate.clone()).await?;
        make_standalone(&candidate).await?;
        reject_sidecars(&candidate)?;
        let pool = Musq::new()
            .read_only(true)
            .immutable(true)
            .max_connections(1)
            .open(&candidate)
            .await?;
        let checked = async {
            let tx = pool.begin_with(TransactionBehavior::Deferred).await?;
            tx.verify_archive().await?;
            verify(&tx, &value).await?;
            tx.commit().await?;
            Ok::<_, E>(())
        }
        .await;
        pool.close().await;
        checked?;
        reject_sidecars(&candidate)?;
        commit_archive(&source, &candidate, &dest, fs::File::sync_all)?;
        Ok(value)
    }))
}

/// Rename commits the synced candidate. Report a later sync error separately
/// so callers know which file is visible.
fn commit_archive(
    source: &Path,
    candidate: &Path,
    dest: &Path,
    sync: impl Fn(&fs::File) -> io::Result<()>,
) -> Result<()> {
    sync(&fs::File::options().read(true).write(true).open(candidate)?)?;
    check_destination(source, dest)?;
    fs::rename(candidate, dest)?;
    #[cfg(unix)]
    fs::File::open(dest.parent().expect("absolute file path"))
        .and_then(|dir| sync(&dir))
        .map_err(|source| Error::ArchivePublishedSyncFailed {
            path: dest.to_owned(),
            source,
        })?;
    Ok(())
}

/// Close the writer even when the edit or compaction fails.
pub(super) async fn edit_candidate<T, E, F>(
    source: Option<Database>,
    candidate: PathBuf,
    edit: impl FnOnce(Database) -> F,
) -> result::Result<T, E>
where
    E: From<Error>,
    F: Future<Output = result::Result<T, E>>,
{
    let work = candidate.with_file_name("work");
    if let Some(source) = source {
        source.pool().vacuum_into(&work).await?;
    }
    let db = Database::open(work, DatabaseOptions::new()).await?;
    let edited = async {
        let value = edit(db.clone()).await?;
        db.pool().vacuum_into(candidate).await?;
        Ok::<_, E>(value)
    }
    .await;
    let closed = db.close().await;
    let value = edited?;
    closed?;
    Ok(value)
}

/// Switch out of WAL mode and close before the immutable open.
async fn make_standalone(path: &Path) -> Result<()> {
    let pool = Musq::new().max_connections(1).open(path).await?;
    let result = set_delete_journal_mode(&pool).await;
    pool.close().await;
    result
}

/// SQLite can return the prior mode when it cannot change the journal mode.
pub(super) async fn set_delete_journal_mode(executor: impl QueryExecutor) -> Result<()> {
    let mode: String = query_scalar("PRAGMA journal_mode = DELETE")
        .fetch_one(executor)
        .await?;
    if !mode.eq_ignore_ascii_case("delete") {
        return Err(Error::ArchiveVerification(
            "archive requires DELETE journal mode".into(),
        ));
    }
    Ok(())
}

/// SQLite may recover uncommitted work from a rollback journal.
const SIDECARS: [&str; 3] = ["-wal", "-shm", "-journal"];

/// Do not follow a dangling link when looking for an existing sidecar.
fn exists(path: &Path) -> Result<bool> {
    match fs::symlink_metadata(path) {
        Ok(_) => Ok(true),
        Err(e) if e.kind() == io::ErrorKind::NotFound => Ok(false),
        Err(e) => Err(e.into()),
    }
}

/// Refuse sidecars without deleting data owned by another connection.
fn reject_sidecars(path: &Path) -> Result<()> {
    for suffix in SIDECARS {
        let sidecar = sidecar_path(path, suffix);
        if exists(&sidecar)? {
            return Err(Error::Configuration(format!(
                "archive has sidecar {}",
                sidecar.display()
            )));
        }
    }
    Ok(())
}

/// Resolve the parent once so the rename stays on the staging filesystem.
fn destination(source: &Path, out: &Path) -> Result<PathBuf> {
    let name = out
        .file_name()
        .ok_or_else(|| Error::Configuration("missing archive name".into()))?;
    if SIDECARS.iter().any(|suffix| {
        name.to_string_lossy()
            .to_ascii_lowercase()
            .ends_with(suffix)
    }) {
        return Err(Error::Configuration(
            "archive path names a SQLite sidecar".into(),
        ));
    }
    ensure_parent_dir(out)?;
    let parent = out
        .parent()
        .filter(|p| !p.as_os_str().is_empty())
        .unwrap_or(Path::new("."));
    let dest = fs::canonicalize(parent)?.join(name);
    check_destination(source, &dest)?;
    Ok(dest)
}

/// Check before staging and again immediately before rename.
fn check_destination(source: &Path, dest: &Path) -> Result<()> {
    reject_sidecars(dest)?;
    if exists(dest)? {
        if !fs::symlink_metadata(dest)?.is_file() {
            return Err(Error::Configuration(
                "archive destination must be a regular file".into(),
            ));
        }
        for suffix in ["", "-wal", "-shm", "-journal"] {
            let protected = sidecar_path(source, suffix);
            if exists(&protected)? && same_file(&protected, dest)? {
                return Err(Error::Configuration(format!(
                    "archive destination aliases {}",
                    protected.display()
                )));
            }
        }
    }
    Ok(())
}

/// Closing a second descriptor could release SQLite's POSIX locks.
#[cfg(unix)]
fn same_file(left: &Path, right: &Path) -> io::Result<bool> {
    use std::os::unix::fs::MetadataExt;
    let a = fs::metadata(left)?;
    let b = fs::metadata(right)?;
    Ok(a.dev() == b.dev() && a.ino() == b.ino())
}

#[cfg(not(unix))]
use same_file::is_same_file as same_file;

#[cfg(test)]
mod tests {
    use std::{fs, io};

    use tempfile::tempdir;

    use crate::{Database, DatabaseOptions, Error, query};

    #[test]
    fn publication_sync_errors_identify_the_visible_archive() -> anyhow::Result<()> {
        let dir = tempdir()?;
        let source = dir.path().join("source");
        let candidate = dir.path().join("candidate");
        let dest = dir.path().join("archive");
        fs::write(&dest, b"prior")?;
        fs::write(&candidate, b"new")?;
        let err = super::commit_archive(&source, &candidate, &dest, |_| {
            Err(io::Error::other("candidate sync failed"))
        })
        .unwrap_err();
        assert!(matches!(err, Error::Io(_)));
        assert_eq!(fs::read(&dest)?, b"prior");
        assert_eq!(fs::read(&candidate)?, b"new");

        #[cfg(unix)]
        {
            // Remove the synced file before rename to force a rename error.
            let missing = super::commit_archive(&source, &candidate, &dest, |file| {
                file.sync_all()?;
                fs::remove_file(&candidate)
            })
            .unwrap_err();
            assert!(matches!(missing, Error::Io(e) if e.kind() == io::ErrorKind::NotFound));
            assert_eq!(fs::read(&dest)?, b"prior");

            fs::write(&candidate, b"new")?;
            let err = super::commit_archive(&source, &candidate, &dest, |file| {
                if file.metadata()?.is_dir() {
                    return Err(io::Error::other("directory sync failed"));
                }
                file.sync_all()
            })
            .unwrap_err();
            assert!(matches!(err, Error::ArchivePublishedSyncFailed { path, .. } if path == dest));
            assert_eq!(fs::read(&dest)?, b"new");
            assert!(!candidate.exists());
        }
        Ok(())
    }

    #[tokio::test]
    async fn publication_rejects_inconsistent_index() -> anyhow::Result<()> {
        let dir = tempdir()?;
        let db = Database::open(dir.path().join("source"), DatabaseOptions::new()).await?;
        let out = dir.path().join("archive");
        fs::write(&out, b"prior")?;
        for sql in [
            "CREATE TABLE items(name TEXT UNIQUE)",
            "INSERT INTO items VALUES ('original_entry')",
        ] {
            query(sql).execute(db.pool()).await?;
        }
        let source = db.clone();
        let err = super::publish(
            &db,
            &out,
            move |path| async move {
                source.pool().vacuum_into(&path).await?;
                // Alter only one copy of the key, leaving the B-trees well
                // formed.
                let mut bytes = fs::read(&path)?;
                let key = b"original_entry";
                let at = bytes.windows(key.len()).position(|w| w == key).unwrap();
                bytes[at] = b'x';
                fs::write(path, bytes)?;
                Ok::<_, Error>(())
            },
            |_, _| panic!("application check must not run"),
        )
        .await
        .unwrap_err();
        assert!(
            matches!(err,Error::ArchiveVerification(ref message) if message.contains("integrity_check")),
            "{err}"
        );
        assert_eq!(fs::read(out)?, b"prior");
        db.close().await?;
        Ok(())
    }
}
