use std::{
    ffi::{CStr, CString, c_void},
    mem::MaybeUninit,
    ptr,
    sync::{Barrier, mpsc},
    thread,
};

use libsqlite3_sys::{
    SQLITE_CANTOPEN, SQLITE_FULL, SQLITE_INTERRUPT, SQLITE_IOERR_DELETE, SQLITE_IOERR_SHORT_READ,
    SQLITE_OK, SQLITE_OPEN_DELETEONCLOSE, SQLITE_OPEN_MAIN_DB, SQLITE_OPEN_READONLY,
    SQLITE_OPEN_SUBJOURNAL, SQLITE_OPEN_TEMP_DB, SQLITE_OPEN_TEMP_JOURNAL,
    SQLITE_OPEN_TRANSIENT_DB, sqlite3, sqlite3_close, sqlite3_exec, sqlite3_open_v2,
    sqlite3_progress_handler, sqlite3_vfs_find,
};

use super::{NAME, delete, file::File, install, open};
use crate::{
    Error, QuerySurface, ReadOnlySandbox, SandboxBindings, SandboxError, SandboxQueryOptions,
    SandboxStage, SandboxWork, SandboxWorkLimits, WorkResource, error::PrimaryErrCode,
};

fn work(temp_bytes: u64) -> SandboxWork {
    SandboxWork::new(&SandboxQueryOptions::new().work_limits(SandboxWorkLimits {
        temp_bytes,
        ..SandboxWorkLimits::default()
    }))
}

fn refused(work: &SandboxWork) -> bool {
    matches!(
        work.check(),
        Err(Error::Sandbox(SandboxError::Work(WorkResource::TempBytes)))
    )
}

const SMALL: u64 = 128 * 1024;
const LARGE: u64 = 32 * 1024 * 1024;
const SORT: &CStr = c"WITH RECURSIVE r(i) AS (VALUES(1) UNION ALL SELECT i+1 FROM r WHERE i<4000)
    SELECT printf('%08d-%01024d',4000-i,0) AS payload FROM r ORDER BY payload";
const DISTINCT: &CStr =
    c"WITH RECURSIVE r(i) AS (VALUES(1) UNION ALL SELECT i+1 FROM r WHERE i<4000)
    SELECT DISTINCT printf('%08d-%01024d',i,0) FROM r";
const BUILD: &CStr = c"CREATE VIRTUAL TABLE temp.docs USING fts5(body);
    WITH RECURSIVE r(i) AS (VALUES(1) UNION ALL SELECT i+1 FROM r WHERE i<4000)
    INSERT INTO docs SELECT printf('alpha beta %08d %01024d',i,0) FROM r";
const JOURNAL: &CStr = c"BEGIN; SAVEPOINT held; UPDATE docs SET body='short';
    ROLLBACK TO held; RELEASE held; COMMIT";

fn query(db: *mut sqlite3, sql: &CStr) -> i32 {
    // SAFETY: all tests run synchronously on the connection owner.
    unsafe { sqlite3_exec(db, sql.as_ptr(), None, ptr::null_mut(), ptr::null_mut()) }
}

fn with_connection(quota: &SandboxWork, run: impl FnOnce(*mut sqlite3)) {
    let source = tempfile::NamedTempFile::new().unwrap();
    let path = CString::new(source.path().to_str().unwrap()).unwrap();
    let mut db = ptr::null_mut();
    let name = install(quota.clone(), None).unwrap();
    // SAFETY: both C strings stay live through the call.
    assert_eq!(
        unsafe { sqlite3_open_v2(path.as_ptr(), &mut db, SQLITE_OPEN_READONLY, name.as_ptr()) },
        SQLITE_OK
    );
    assert_eq!(query(db,c"PRAGMA temp_store=FILE; PRAGMA cache_size=2; PRAGMA temp.cache_size=2; PRAGMA threads=0"),SQLITE_OK);
    run(db);
    // SAFETY: every query finalized and the worker still owns db.
    assert_eq!(unsafe { sqlite3_close(db) }, SQLITE_OK);
    assert_eq!(quota.counters().temp_bytes, 0);
}

#[test]
fn concurrent_sort_and_fts_readers_do_not_share_space() {
    for sql in [SORT, BUILD, DISTINCT] {
        let ready = Barrier::new(2);
        thread::scope(|scope| {
            for (limit, want) in [(SMALL, SQLITE_FULL), (LARGE, SQLITE_OK)] {
                let ready = &ready;
                scope.spawn(move || {
                    let quota = work(limit);
                    with_connection(&quota, |db| {
                        ready.wait();
                        assert_eq!(query(db, sql), want);
                        assert_eq!(refused(&quota), want == SQLITE_FULL);
                    });
                });
            }
        })
    }
}

#[test]
fn fts_and_its_journal_share_one_limit() {
    let mut bytes = LARGE;
    for want in [SQLITE_OK, SQLITE_FULL] {
        bytes = thread::spawn(move || {
            let quota = work(bytes);
            let mut observed = 0;
            with_connection(&quota, |db| {
                assert_eq!(query(db, BUILD), SQLITE_OK);
                let bytes = quota.counters().temp_bytes;
                assert!(bytes > SMALL);
                observed = bytes;
                assert_eq!(query(db, JOURNAL), want);
                assert_eq!(refused(&quota), want == SQLITE_FULL);
            });
            observed
        })
        .join()
        .unwrap();
    }
}

struct Waiter {
    quota: SandboxWork,
    entered: Option<mpsc::Sender<()>>,
    resume: mpsc::Receiver<()>,
}

unsafe extern "C" fn cancel(data: *mut c_void) -> i32 {
    // SAFETY: the worker owns this waiter until it removes the callback.
    let waiter = unsafe { &mut *data.cast::<Waiter>() };
    if waiter.quota.counters().temp_bytes == 0 {
        return 0;
    }
    if let Some(entered) = waiter.entered.take()
        && entered.send(()).is_ok()
    {
        let _cancelled = waiter.resume.recv().is_ok();
    }
    1
}

#[test]
fn cancellation_and_dropped_waiters_release_active_files() {
    for (sql, drop_waiter) in [(SORT, true), (BUILD, false)] {
        let (entered, ready) = mpsc::channel();
        let (resume, wait) = mpsc::channel();
        let worker = thread::spawn(move || {
            let quota = work(LARGE);
            with_connection(&quota, |db| {
                let mut waiter = Waiter {
                    quota: quota.clone(),
                    entered: Some(entered),
                    resume: wait,
                };
                // SAFETY: SQLite only calls this function during the
                // synchronous query.
                unsafe {
                    sqlite3_progress_handler(
                        db,
                        100,
                        Some(cancel),
                        ptr::from_mut(&mut waiter).cast(),
                    )
                };
                let rc = query(db, sql);
                // SAFETY: the connection is still open and idle.
                unsafe { sqlite3_progress_handler(db, 0, None, ptr::null_mut()) };
                assert_eq!(rc, SQLITE_INTERRUPT);
            });
        });
        ready.recv().unwrap();
        if drop_waiter {
            drop(resume)
        } else {
            resume.send(()).unwrap();
        }
        worker.join().unwrap();
    }
}

#[test]
fn anonymous_files_cover_all_classes_and_zero_fill_holes() {
    thread::spawn(|| {
        // SAFETY: a null name asks for the default VFS.
        let default = unsafe { sqlite3_vfs_find(ptr::null()) };
        // SQLite must not open an anonymous file without this worker's
        // budget, even if another worker already registered the VFS.
        let mut missing = MaybeUninit::<File>::uninit();
        // SAFETY: the driver rejects this anonymous open before consulting
        // the native VFS. The writable file buffer outlives the call.
        let rc = unsafe {
            open(
                ptr::null_mut(),
                ptr::null(),
                missing.as_mut_ptr().cast(),
                SQLITE_OPEN_TEMP_DB | SQLITE_OPEN_DELETEONCLOSE,
                ptr::null_mut(),
            )
        };
        assert_eq!(rc, SQLITE_CANTOPEN);
        let quota = work(8192);
        install(quota.clone(), None).unwrap();
        assert!(install(work(1), None).is_none());
        // SAFETY: the driver remains registered for the process lifetime.
        let vfs = unsafe { sqlite3_vfs_find(NAME.as_ptr()) };
        assert!(!vfs.is_null());
        let mut file = MaybeUninit::<File>::uninit();
        let ptr = file.as_mut_ptr().cast();
        // SAFETY: the buffer is aligned and sized for our private file.
        // Use only the method table installed by a successful open.
        unsafe {
            assert_eq!(default, sqlite3_vfs_find(ptr::null()));
            for kind in [
                SQLITE_OPEN_TEMP_DB,
                SQLITE_OPEN_TEMP_JOURNAL,
                SQLITE_OPEN_TRANSIENT_DB,
                SQLITE_OPEN_SUBJOURNAL,
            ] {
                let flags = kind | SQLITE_OPEN_DELETEONCLOSE;
                assert_eq!(
                    open(
                        vfs,
                        c"named".as_ptr(),
                        ptr,
                        flags | SQLITE_OPEN_MAIN_DB,
                        ptr::null_mut()
                    ),
                    SQLITE_CANTOPEN
                );
                assert!((*ptr).pMethods.is_null());
                assert_eq!(
                    open(vfs, ptr::null(), ptr, flags, ptr::null_mut()),
                    SQLITE_OK
                );
                let io = &*(*ptr).pMethods;
                assert_eq!(
                    io.xWrite.unwrap()(ptr, b"data".as_ptr().cast(), 4, 4094),
                    SQLITE_OK
                );
                assert_eq!(
                    io.xWrite.unwrap()(ptr, b"x".as_ptr().cast(), 1, i64::MAX - 1),
                    SQLITE_FULL
                );
                assert_eq!(io.xTruncate.unwrap()(ptr, 4095), SQLITE_OK);
                assert_eq!(io.xTruncate.unwrap()(ptr, 4098), SQLITE_OK);
                let mut out = [42_u8; 8];
                assert_eq!(
                    io.xRead.unwrap()(ptr, out.as_mut_ptr().cast(), 8, 4092),
                    SQLITE_IOERR_SHORT_READ
                );
                assert_eq!(out, [0, 0, b'd', 0, 0, 0, 0, 0]);
                assert_eq!(io.xClose.unwrap()(ptr), SQLITE_OK);
                assert_eq!(quota.counters().temp_bytes, 0);
            }
            assert_eq!(delete(vfs, c"named".as_ptr(), 0), SQLITE_IOERR_DELETE);
        }
    })
    .join()
    .unwrap();
}

#[tokio::test]
async fn sandbox_refuses_uri_driver_overrides() {
    let source = tempfile::NamedTempFile::new().unwrap();
    let uri = format!("file:{}?vfs=unix", source.path().display());
    let result = ReadOnlySandbox::from_surface(uri, false, QuerySurface::new())
        .query(
            "SELECT 1",
            &SandboxBindings::None,
            &SandboxQueryOptions::new(),
        )
        .await;
    assert!(
        matches!(&result, Err(Error::Sandbox(SandboxError::Sqlite(failure)))
            if failure.stage == SandboxStage::Open && failure.primary == PrimaryErrCode::CantOpen),
        "the source must be opened as a literal path: {result:?}"
    );
}

#[cfg(unix)]
#[tokio::test]
async fn sandbox_accepts_double_slash_paths() -> anyhow::Result<()> {
    let source = tempfile::NamedTempFile::new()?;
    let path = format!("/{}", source.path().display());
    assert!(path.starts_with("//"));
    ReadOnlySandbox::from_surface(path, false, QuerySurface::new())
        .query(
            "SELECT 1",
            &SandboxBindings::None,
            &SandboxQueryOptions::new(),
        )
        .await?;
    Ok(())
}

#[tokio::test]
async fn sandbox_reports_temp_quota_for_sort_and_fts_setup() -> anyhow::Result<()> {
    let source = tempfile::NamedTempFile::new()?;
    let opts = SandboxQueryOptions::new().work_limits(SandboxWorkLimits {
        temp_bytes: SMALL,
        ..SandboxWorkLimits::default()
    });
    for sql in [SORT, BUILD] {
        let surface = QuerySurface::new().with_prepare_hook(move |conn, _, _| {
            Box::pin(async move {
                let threads = crate::query("PRAGMA threads").fetch_all(&*conn).await?;
                assert_eq!(threads[0].get_value_idx::<i64>(0)?, 0);
                let store = crate::query("PRAGMA temp_store").fetch_all(&*conn).await?;
                assert_eq!(store[0].get_value_idx::<i64>(0)?, 1);
                crate::query("PRAGMA cache_size=2; PRAGMA temp.cache_size=2")
                    .execute(&*conn)
                    .await?;
                crate::query(sql.to_str().unwrap()).execute(&*conn).await?;
                Ok(())
            })
        });
        let sandbox = ReadOnlySandbox::from_surface(source.path(), false, surface);
        let err = sandbox
            .query("SELECT 1", &SandboxBindings::None, &opts)
            .await
            .unwrap_err();
        assert!(
            matches!(
                err,
                Error::Sandbox(SandboxError::Work(WorkResource::TempBytes))
            ),
            "{err:?}"
        );
    }
    Ok(())
}
