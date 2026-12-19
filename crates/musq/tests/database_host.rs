//! Integration tests for `Database`, `DatabaseOptions`, lazy FIFO writer,
//! `Connection::register_function`, and `export_archive`.

#[cfg(test)]
mod tests {
    use std::{
        ffi::OsString,
        fs,
        future::Ready,
        io::ErrorKind,
        path::{Path, PathBuf},
        sync::{Arc, Barrier},
        time::Duration,
    };

    use musq::{
        Connection, Database, DatabaseOptions, DatabaseRegistry, Error, FunctionFlags, Module,
        ModuleError, Musq, QuerySurface, ReadOnlySandbox, Transaction, TransactionBehavior, Value,
        ensure_no_live_wal, query, query_scalar,
    };
    use tempfile::tempdir;
    use tokio::{
        sync::{Notify, oneshot},
        time::timeout,
    };

    #[tokio::test]
    async fn lifetime_guard_follows_live_registry_pool_and_connection() -> anyhow::Result<()> {
        let dir = tempdir()?;
        let path = dir.path().canonicalize()?.join("live.db");
        let registry = DatabaseRegistry::new();
        let db = registry
            .open_writable(&path, DatabaseOptions::new().require_recursive_triggers())
            .await?;
        let pool = db.pool().clone();
        let connection = pool.acquire().await?;
        let (guard, mut released) = oneshot::channel::<()>();
        let clone = registry
            .open_writable(
                &path,
                DatabaseOptions::new().lifetime_guard(Arc::new(guard)),
            )
            .await?;
        assert!(db.has_lifetime_guard());
        assert!(!clone.retain_lifetime_guard(Arc::new(())));
        drop(db);
        drop(clone);
        assert_eq!(
            released.try_recv(),
            Err(oneshot::error::TryRecvError::Empty)
        );
        drop(pool);
        query("SELECT 1").execute(&*connection).await?;
        assert_eq!(
            released.try_recv(),
            Err(oneshot::error::TryRecvError::Empty)
        );
        drop(connection);
        assert!(released.await.is_err());
        Ok(())
    }

    #[tokio::test]
    async fn lifetime_guard_survives_cancelled_writer_waiter() -> anyhow::Result<()> {
        let dir = tempdir()?;
        let (guard, mut released) = oneshot::channel::<()>();
        let db = Database::open(
            dir.path().join("writer.db"),
            DatabaseOptions::new().lifetime_guard(Arc::new(guard)),
        )
        .await?;
        let (started, ready) = oneshot::channel();
        let (resume, wait) = oneshot::channel();
        let (done, finished) = oneshot::channel();
        let task = tokio::spawn(async move {
            db.write(async move |tx| {
                started.send(()).unwrap();
                wait.await.unwrap();
                query("CREATE TABLE items (id INTEGER)")
                    .execute(&**tx)
                    .await?;
                done.send(()).unwrap();
                Ok::<_, Error>(())
            })
            .await
        });
        ready.await?;
        task.abort();
        assert!(task.await.unwrap_err().is_cancelled());
        assert_eq!(
            released.try_recv(),
            Err(oneshot::error::TryRecvError::Empty)
        );
        resume.send(()).unwrap();
        finished.await?;
        assert!(released.await.is_err());
        Ok(())
    }

    #[tokio::test]
    async fn lifetime_guard_follows_sandbox_after_database_close() -> anyhow::Result<()> {
        let dir = tempdir()?;
        let db = Database::open(dir.path().join("sandbox.db"), DatabaseOptions::new()).await?;
        db.register_query_surface("test", QuerySurface::new());
        let sandbox = ReadOnlySandbox::new(&db, &["test"])?;
        db.close().await?;
        let (guard, mut released) = oneshot::channel::<()>();
        assert!(db.retain_lifetime_guard(Arc::new(guard)));
        drop(db);
        assert_eq!(
            released.try_recv(),
            Err(oneshot::error::TryRecvError::Empty)
        );
        drop(sandbox);
        assert!(released.await.is_err());
        Ok(())
    }

    #[tokio::test]
    async fn lifetime_guard_survives_cancelled_sqlite_waiter() -> anyhow::Result<()> {
        let (guard, mut released) = oneshot::channel::<()>();
        let started = Arc::new(Notify::new());
        let resume = Arc::new(Barrier::new(2));
        let signal = started.clone();
        let wait = resume.clone();
        let conn = Connection::connect_with(&Musq::new().lifetime_guard(Arc::new(guard))).await?;
        conn.register_function("block_worker", 0, FunctionFlags::default(), move |_| {
            signal.notify_one();
            wait.wait();
            Ok(Value::Integer {
                value: 1,
                type_info: None,
            })
        })
        .await?;
        let task = tokio::spawn(async move { query("SELECT block_worker()").execute(&conn).await });
        started.notified().await;
        task.abort();
        assert!(task.await.unwrap_err().is_cancelled());
        let before_resume = released.try_recv();
        resume.wait();
        assert_eq!(before_resume, Err(oneshot::error::TryRecvError::Empty));
        assert!(released.await.is_err());
        Ok(())
    }

    /// Compute a SQLite sidecar path (`-wal` or `-shm`).
    fn sidecar(path: &Path, suffix: &str) -> PathBuf {
        let mut os = OsString::from(path.as_os_str());
        os.push(suffix);
        PathBuf::from(os)
    }

    /// Panics synchronously before returning its future.
    fn sync_panic(_tx: &mut Transaction<&mut Connection>) -> Ready<Result<(), Error>> {
        panic!("sync boom")
    }

    #[tokio::test]
    async fn required_recursive_triggers_survive_reopen() -> anyhow::Result<()> {
        let dir = tempdir()?;
        let path = dir.path().join("triggers.db");
        let options = DatabaseOptions::new().require_recursive_triggers();
        let db = Database::open(&path, options.clone()).await?;
        db.write(async |tx| {
            query("CREATE TABLE items (id INTEGER PRIMARY KEY)").execute(&**tx).await?;
            query("CREATE TRIGGER protect_items BEFORE DELETE ON items BEGIN SELECT RAISE(ABORT, 'protected'); END")
                .execute(&**tx).await?;
            query("INSERT INTO items VALUES (1)").execute(&**tx).await?;
            Ok::<_, Error>(())
        }).await?;
        db.close().await?;
        let db = Database::open_existing(&path, options).await?;
        let result = db
            .write(async |tx| {
                query("INSERT OR REPLACE INTO items VALUES (1)")
                    .execute(&**tx)
                    .await?;
                Ok::<_, Error>(())
            })
            .await;
        assert!(result.is_err());
        db.close().await?;
        Ok(())
    }

    #[tokio::test]
    async fn writer_refuses_disabled_required_setting() -> anyhow::Result<()> {
        let dir = tempdir()?;
        let db = Database::open(
            dir.path().join("settings.db"),
            DatabaseOptions::new().require_recursive_triggers(),
        )
        .await?;
        let result = db
            .write(async |tx| {
                query("PRAGMA recursive_triggers = OFF")
                    .execute(&**tx)
                    .await?;
                Ok::<_, Error>(())
            })
            .await;
        assert!(result.is_err());
        let result = db
            .write(async |tx| {
                query("PRAGMA foreign_keys = OFF").execute(&**tx).await?;
                Ok::<_, Error>(())
            })
            .await;
        assert!(result.is_err());
        db.write(async |_tx| Ok::<_, Error>(())).await?;
        let result = query("PRAGMA recursive_triggers = OFF")
            .execute(db.pool())
            .await;
        // A pool connection may change its own settings, but cannot write the
        // file.
        result?;
        assert!(
            query("CREATE TABLE bypass (id INTEGER)")
                .execute(db.pool())
                .await
                .is_err()
        );
        db.close().await?;
        Ok(())
    }

    #[tokio::test]
    async fn wal_bootstrap_and_header_stamping() -> anyhow::Result<()> {
        let dir = tempdir()?;
        let db_path = dir.path().join("nested").join("host.db");

        let opts = DatabaseOptions::new()
            .application_id(0x5657_5452)
            .user_version(7);
        let db = Database::open(&db_path, opts.clone()).await?;

        let id = db.instance_id();
        assert_eq!(id, db.clone().instance_id());
        assert!(!db.is_read_only());
        assert!(!db.is_immutable());
        assert!(db.path().is_absolute());

        let page_size: i64 = query_scalar("PRAGMA page_size")
            .fetch_one(db.pool())
            .await?;
        let auto_vacuum: i64 = query_scalar("PRAGMA auto_vacuum")
            .fetch_one(db.pool())
            .await?;
        let journal_mode: String = query_scalar("PRAGMA journal_mode")
            .fetch_one(db.pool())
            .await?;
        let foreign_keys: i64 = query_scalar("PRAGMA foreign_keys")
            .fetch_one(db.pool())
            .await?;
        let app_id: i32 = query_scalar("PRAGMA application_id")
            .fetch_one(db.pool())
            .await?;
        let user_ver: i32 = query_scalar("PRAGMA user_version")
            .fetch_one(db.pool())
            .await?;

        assert_eq!(page_size, 4096);
        assert_eq!(auto_vacuum, 2); // INCREMENTAL
        assert!(journal_mode.eq_ignore_ascii_case("wal"));
        assert_eq!(foreign_keys, 1);
        assert_eq!(app_id, 0x5657_5452);
        assert_eq!(user_ver, 7);

        // `_musq_modules` registry table exists.
        let reg_exists: i64 = query_scalar(
            "SELECT COUNT(*) FROM sqlite_schema WHERE type = 'table' AND name = '_musq_modules'",
        )
        .fetch_one(db.pool())
        .await?;
        assert_eq!(reg_exists, 1);

        db.close().await?;

        // Reopening with matching header succeeds.
        let reopened = Database::open(&db_path, opts).await?;
        assert_ne!(id, reopened.instance_id());
        reopened.close().await?;

        // Reopening with mismatched application_id fails with
        // IncompatibleFormat.
        let err = Database::open(&db_path, DatabaseOptions::new().application_id(0x1111_2222))
            .await
            .unwrap_err();
        assert!(matches!(err, Error::IncompatibleFormat { .. }));

        // Reopening with mismatched user_version fails with IncompatibleFormat.
        let err = Database::open(&db_path, DatabaseOptions::new().user_version(99))
            .await
            .unwrap_err();
        assert!(matches!(err, Error::IncompatibleFormat { .. }));

        // Read-only default open ignores host application_id/user_version.
        let ro = Database::open_read_only(&db_path, false).await?;
        assert!(ro.is_read_only());
        assert_ne!(id, ro.instance_id());
        assert!(!ro.is_immutable());
        let write_err = ro.write(async |_tx| Ok::<_, Error>(())).await.unwrap_err();
        assert!(matches!(write_err, Error::ReadOnly));
        ro.close().await?;

        Ok(())
    }

    /// Reads the `synchronous` level of the writer inside a write.
    async fn writer_synchronous(db: &Database, durable: bool) -> anyhow::Result<i64> {
        let read = async |tx: &mut Transaction<&mut Connection>| {
            query_scalar::<i64>("PRAGMA synchronous")
                .fetch_one(&**tx)
                .await
        };
        Ok(if durable {
            db.write_durable(read).await?
        } else {
            db.write(read).await?
        })
    }

    #[tokio::test]
    async fn durable_write_commits_at_full_and_gives_the_writer_its_level_back()
    -> anyhow::Result<()> {
        let dir = tempdir()?;
        let db = Database::open(dir.path().join("durable.db"), DatabaseOptions::new()).await?;
        db.write(async |tx| {
            query("CREATE TABLE items (id INTEGER PRIMARY KEY)")
                .execute(&**tx)
                .await?;
            Ok::<_, Error>(())
        })
        .await?;

        // `NORMAL` is 1, and `FULL` is 2.
        assert_eq!(writer_synchronous(&db, false).await?, 1);
        assert_eq!(writer_synchronous(&db, true).await?, 2);
        assert_eq!(writer_synchronous(&db, false).await?, 1);

        db.write_durable(async |tx| {
            query("INSERT INTO items (id) VALUES (1)")
                .execute(&**tx)
                .await?;
            Ok::<_, Error>(())
        })
        .await?;
        let failed = db
            .write_durable(async |tx| {
                query("INSERT INTO items (id) VALUES (2)")
                    .execute(&**tx)
                    .await?;
                Err::<(), _>(Error::Protocol("refused".to_owned()))
            })
            .await;
        assert!(failed.is_err());
        assert_eq!(writer_synchronous(&db, false).await?, 1);
        let ids: Vec<i64> = query_scalar("SELECT id FROM items ORDER BY id")
            .fetch_all(db.pool())
            .await?;
        assert_eq!(ids, vec![1]);

        let ro = Database::open_read_only(dir.path().join("durable.db"), false).await?;
        let refused = ro
            .write_durable(async |_tx| Ok::<_, Error>(()))
            .await
            .unwrap_err();
        assert!(matches!(refused, Error::ReadOnly));
        ro.close().await?;
        db.close().await?;
        Ok(())
    }

    #[tokio::test]
    async fn immutable_open_refuses_a_write_ahead_log_with_frames() -> anyhow::Result<()> {
        let dir = tempdir()?;
        let db_path = dir.path().join("live.db");
        let db = Database::open(&db_path, DatabaseOptions::new()).await?;
        db.write(async |tx| {
            query("CREATE TABLE items (id INTEGER PRIMARY KEY)")
                .execute(&**tx)
                .await?;
            query("INSERT INTO items (id) VALUES (1)")
                .execute(&**tx)
                .await?;
            Ok::<_, Error>(())
        })
        .await?;
        assert!(fs::metadata(sidecar(&db_path, "-wal"))?.len() > 0);

        let refused = Database::open_read_only(&db_path, true).await.unwrap_err();
        assert!(matches!(refused, Error::Configuration(_)), "{refused}");
        let live = Database::open_read_only(&db_path, false).await?;
        let rows: i64 = query_scalar("SELECT COUNT(*) FROM items")
            .fetch_one(live.pool())
            .await?;
        assert_eq!(rows, 1);
        live.close().await?;

        let archive = dir.path().join("archive.db");
        db.export_archive(&archive).await?;
        db.close().await?;
        let read = Database::open_read_only(&archive, true).await?;
        let rows: i64 = query_scalar("SELECT COUNT(*) FROM items")
            .fetch_one(read.pool())
            .await?;
        assert_eq!(rows, 1);
        read.close().await?;
        Ok(())
    }

    #[tokio::test]
    async fn close_standalone_keeps_all_data_in_one_file() -> anyhow::Result<()> {
        let dir = tempdir()?;
        let path = dir.path().join("live.db");
        let db = Database::open(&path, DatabaseOptions::new().require_recursive_triggers()).await?;
        db.write(async |tx| {
            query("CREATE TABLE items (id INTEGER PRIMARY KEY)")
                .execute(&**tx)
                .await?;
            query("INSERT INTO items VALUES (1), (2), (3)")
                .execute(&**tx)
                .await?;
            Ok::<_, Error>(())
        })
        .await?;
        assert!(fs::metadata(sidecar(&path, "-wal"))?.len() > 0);

        db.close_standalone().await?;
        assert!(db.pool().is_closed());
        assert!(matches!(
            db.close_standalone().await,
            Err(Error::PoolClosed)
        ));
        ensure_no_live_wal(&path)?;

        let copy = dir.path().join("copy.db");
        fs::copy(&path, &copy)?;
        for immutable in [false, true] {
            let read = Database::open_read_only(&copy, immutable).await?;
            let rows: Vec<i64> = query_scalar("SELECT id FROM items ORDER BY id")
                .fetch_all(read.pool())
                .await?;
            assert_eq!(rows, [1, 2, 3]);
            ensure_no_live_wal(&copy)?;
            read.close().await?;
            ensure_no_live_wal(&copy)?;
        }
        Ok(())
    }

    #[tokio::test]
    async fn close_standalone_closes_writer_when_a_reader_blocks_the_switch() -> anyhow::Result<()>
    {
        let dir = tempdir()?;
        let path = dir.path().join("live.db");
        let options = DatabaseOptions::new()
            .busy_timeout(Duration::from_millis(50))
            .require_recursive_triggers();
        let db = Database::open(&path, options).await?;
        db.write(async |tx| {
            query("CREATE TABLE items (id INTEGER PRIMARY KEY)")
                .execute(&**tx)
                .await?;
            Ok::<_, Error>(())
        })
        .await?;

        let blocker = Database::open_read_only(&path, false).await?;
        let tx = blocker
            .pool()
            .begin_with(TransactionBehavior::Deferred)
            .await?;
        query("SELECT id FROM items").fetch_all(&tx).await?;

        assert!(db.close_standalone().await.is_err());
        assert!(db.pool().is_closed());
        assert!(matches!(
            db.close_standalone().await,
            Err(Error::PoolClosed)
        ));
        tx.rollback().await?;
        blocker.close().await?;
        let reopened = Musq::new().max_connections(1).open(&path).await?;
        let mode: String = query_scalar("PRAGMA journal_mode = DELETE")
            .fetch_one(&reopened)
            .await?;
        reopened.close().await;
        assert_eq!(mode, "delete");
        Ok(())
    }

    #[tokio::test]
    async fn close_standalone_requires_a_live_guarded_writer() -> anyhow::Result<()> {
        let dir = tempdir()?;
        let path = dir.path().join("idle.db");
        let idle =
            Database::open(&path, DatabaseOptions::new().require_recursive_triggers()).await?;
        assert!(matches!(
            idle.close_standalone().await,
            Err(Error::PoolClosed)
        ));
        assert!(idle.pool().is_closed());
        idle.close().await?;

        let read = Database::open_read_only(&path, false).await?;
        assert!(matches!(
            read.close_standalone().await,
            Err(Error::Configuration(_))
        ));
        assert!(!read.pool().is_closed());
        read.close().await?;

        let writable = Database::open(&path, DatabaseOptions::new()).await?;
        assert!(matches!(
            writable.close_standalone().await,
            Err(Error::Configuration(_))
        ));
        assert!(!writable.pool().is_closed());
        writable.close().await?;
        Ok(())
    }

    #[tokio::test]
    async fn concurrent_writers_serialize_without_busy_errors() -> anyhow::Result<()> {
        let dir = tempdir()?;
        let db_path = dir.path().join("concurrent.db");
        let db = Database::open(&db_path, DatabaseOptions::new()).await?;

        db.write(async |tx| {
            query("CREATE TABLE items (id INTEGER PRIMARY KEY AUTOINCREMENT, worker INTEGER NOT NULL, seq INTEGER NOT NULL)")
                .execute(&**tx)
                .await?;
            Ok::<_, Error>(())
        })
        .await?;

        let mut tasks = Vec::new();
        for worker in 0_i64..12 {
            let handle = db.clone();
            tasks.push(tokio::spawn(async move {
                for seq in 0_i64..20 {
                    handle
                        .write(async move |tx| {
                            query("INSERT INTO items (worker, seq) VALUES (?, ?)")
                                .bind(worker)
                                .bind(seq)
                                .execute(&**tx)
                                .await?;
                            Ok::<_, Error>(())
                        })
                        .await?;
                }
                Ok::<_, Error>(())
            }));
        }

        for task in tasks {
            task.await??;
        }

        let count: i64 = query_scalar("SELECT COUNT(*) FROM items")
            .fetch_one(db.pool())
            .await?;
        assert_eq!(count, 12 * 20);
        db.close().await?;
        Ok(())
    }

    #[tokio::test]
    async fn atomic_cross_table_commit_rollback_and_panic_recovery() -> anyhow::Result<()> {
        let dir = tempdir()?;
        let db_path = dir.path().join("atomic.db");
        let db = Database::open(&db_path, DatabaseOptions::new()).await?;

        db.write(async |tx| {
            query("CREATE TABLE a_tbl (id INTEGER PRIMARY KEY, val TEXT NOT NULL)")
                .execute(&**tx)
                .await?;
            query("CREATE TABLE b_tbl (id INTEGER PRIMARY KEY, val TEXT NOT NULL)")
                .execute(&**tx)
                .await?;
            Ok::<_, Error>(())
        })
        .await?;

        // Atomic commit across two tables.
        let sum: i64 = db
            .write(async |tx| {
                query("INSERT INTO a_tbl (id, val) VALUES (1, 'ok')")
                    .execute(&**tx)
                    .await?;
                query("INSERT INTO b_tbl (id, val) VALUES (1, 'ok')")
                    .execute(&**tx)
                    .await?;
                Ok::<_, Error>(42)
            })
            .await?;
        assert_eq!(sum, 42);

        // Error rolls back both tables.
        let err = db
            .write(async |tx| {
                query("INSERT INTO a_tbl (id, val) VALUES (2, 'rolled_back')")
                    .execute(&**tx)
                    .await?;
                Err::<(), Error>(Error::Query("abort cross-module write".into()))
            })
            .await
            .unwrap_err();
        assert!(matches!(err, Error::Query(_)));

        let count_a: i64 = query_scalar("SELECT COUNT(*) FROM a_tbl")
            .fetch_one(db.pool())
            .await?;
        assert_eq!(count_a, 1);

        // Panic inside callback rolls back cleanly and keeps writer usable.
        let db_for_panic = db.clone();
        let panic_res = tokio::spawn(async move {
            let res: Result<(), Error> = db_for_panic
                .write(async |tx| {
                    query("INSERT INTO a_tbl (id, val) VALUES (3, 'panicked')")
                        .execute(&**tx)
                        .await?;
                    panic!("simulated callback panic")
                })
                .await;
            res
        })
        .await;
        assert!(panic_res.unwrap_err().is_panic());

        // Subsequent write still works and row 3 was rolled back.
        db.write(async |tx| {
            query("INSERT INTO b_tbl (id, val) VALUES (2, 'after_panic')")
                .execute(&**tx)
                .await?;
            Ok::<_, Error>(())
        })
        .await?;

        let count_a: i64 = query_scalar("SELECT COUNT(*) FROM a_tbl")
            .fetch_one(db.pool())
            .await?;
        let count_b: i64 = query_scalar("SELECT COUNT(*) FROM b_tbl")
            .fetch_one(db.pool())
            .await?;
        assert_eq!(count_a, 1);
        assert_eq!(count_b, 2);

        db.close().await?;

        // Writes after close return PoolClosed.
        let after_close = db.write(async |_tx| Ok::<_, Error>(())).await.unwrap_err();
        assert!(matches!(after_close, Error::PoolClosed));
        Ok(())
    }

    #[tokio::test]
    async fn export_archive_mid_wal_has_no_sidecars_and_opens_immutable() -> anyhow::Result<()> {
        let dir = tempdir()?;
        let db_path = dir.path().join("live.db");
        let archive_path = dir.path().join("exports").join("archive.db");

        let db = Database::open(&db_path, DatabaseOptions::new()).await?;
        db.write(async |tx| {
            query("CREATE TABLE notes (id INTEGER PRIMARY KEY, body TEXT NOT NULL)")
                .execute(&**tx)
                .await?;
            for idx in 1_i64..=50 {
                query("INSERT INTO notes (id, body) VALUES (?, ?)")
                    .bind(idx)
                    .bind(format!("note-{idx}"))
                    .execute(&**tx)
                    .await?;
            }
            Ok::<_, Error>(())
        })
        .await?;

        // Hold an active reader connection while exporting mid-WAL.
        let reader = db.pool().acquire().await?;
        db.export_archive(&archive_path).await?;

        assert!(archive_path.exists());
        assert!(!sidecar(&archive_path, "-wal").exists());
        assert!(!sidecar(&archive_path, "-shm").exists());

        let archived = Database::open_read_only(&archive_path, true).await?;
        assert!(archived.is_immutable());
        let mode: String = query_scalar("PRAGMA journal_mode")
            .fetch_one(archived.pool())
            .await?;
        assert!(mode.eq_ignore_ascii_case("delete"));
        let count: i64 = query_scalar("SELECT COUNT(*) FROM notes")
            .fetch_one(archived.pool())
            .await?;
        assert_eq!(count, 50);

        archived.close().await?;
        drop(reader);
        db.close().await?;
        Ok(())
    }

    #[tokio::test]
    async fn connection_register_function_works_on_live_connection() -> anyhow::Result<()> {
        let pool = Musq::new().open_in_memory().await?;
        let conn = pool.acquire().await?;
        conn.register_function(
            "triple_int",
            1,
            FunctionFlags {
                deterministic: true,
                direct_only: true,
                innocuous: false,
            },
            |args| {
                let n = args[0].int64().unwrap_or(0);
                Ok(Value::Integer {
                    value: n * 3,
                    type_info: None,
                })
            },
        )
        .await?;

        let result: i64 = query_scalar("SELECT triple_int(14)")
            .fetch_one(&*conn)
            .await?;
        assert_eq!(result, 42);
        drop(conn);
        pool.close().await;
        Ok(())
    }

    #[tokio::test]
    async fn export_archive_rejects_source_path_and_preserves_live_db() -> anyhow::Result<()> {
        let dir = tempdir()?;
        let db_path = dir.path().join("live.db");
        let db = Database::open(&db_path, DatabaseOptions::new()).await?;

        db.write(async |tx| {
            query("CREATE TABLE items (id INTEGER PRIMARY KEY, label TEXT NOT NULL)")
                .execute(&**tx)
                .await?;
            query("INSERT INTO items (id, label) VALUES (1, 'safe')")
                .execute(&**tx)
                .await?;
            Ok::<_, Error>(())
        })
        .await?;

        // Both canonical path, original path, and WAL sidecar must be rejected
        // before unlinking anything.
        for alias in [
            db.path().to_path_buf(),
            db_path.clone(),
            sidecar(&db_path, "-wal"),
        ] {
            let err = db.export_archive(&alias).await.unwrap_err();
            assert!(
                matches!(err, Error::Configuration(_)),
                "expected Error::Configuration for alias {}, got {err:?}",
                alias.display()
            );
        }

        let label: String = query_scalar("SELECT label FROM items WHERE id = 1")
            .fetch_one(db.pool())
            .await?;
        assert_eq!(label, "safe");

        db.close().await?;
        Ok(())
    }

    #[tokio::test]
    async fn synchronous_panic_in_write_rolls_back_and_keeps_writer_alive() -> anyhow::Result<()> {
        let dir = tempdir()?;
        let db_path = dir.path().join("sync-panic.db");
        let db = Database::open(&db_path, DatabaseOptions::new()).await?;

        db.write(async |tx| {
            query("CREATE TABLE items (id INTEGER PRIMARY KEY, label TEXT NOT NULL)")
                .execute(&**tx)
                .await?;
            Ok::<_, Error>(())
        })
        .await?;

        // Panic synchronously inside the callback BEFORE returning a future.
        let db_clone = db.clone();
        let handle = tokio::spawn(async move { db_clone.write(sync_panic).await });
        assert!(handle.await.unwrap_err().is_panic());

        // Subsequent writes still succeed on the live writer thread.
        db.write(async |tx| {
            query("INSERT INTO items (id, label) VALUES (1, 'alive')")
                .execute(&**tx)
                .await?;
            Ok::<_, Error>(())
        })
        .await?;

        let label: String = query_scalar("SELECT label FROM items WHERE id = 1")
            .fetch_one(db.pool())
            .await?;
        assert_eq!(label, "alive");

        db.close().await?;
        Ok(())
    }

    #[tokio::test]
    async fn stamp_header_if_fresh_stamps_new_and_accepts_existing_headers() -> anyhow::Result<()> {
        let dir = tempdir()?;
        let db_path = dir.path().join("co-mounted.db");

        // Fresh database receives the first opener's header stamp.
        let first_opts = DatabaseOptions::new()
            .application_id(0x5650_5256)
            .user_version(3)
            .stamp_header_if_fresh();
        let db = Database::open(&db_path, first_opts).await?;

        let app_id: i32 = query_scalar("PRAGMA application_id")
            .fetch_one(db.pool())
            .await?;
        let user_ver: i32 = query_scalar("PRAGMA user_version")
            .fetch_one(db.pool())
            .await?;
        assert_eq!(app_id, 0x5650_5256);
        assert_eq!(user_ver, 3);
        db.close().await?;

        // A second opener with different application_id and user_version
        // succeeds when `stamp_header_if_fresh()` is enabled, and preserves
        // the original header.
        let second_opts = DatabaseOptions::new()
            .application_id(0x5657_5452)
            .user_version(9)
            .stamp_header_if_fresh();
        let reopened = Database::open(&db_path, second_opts).await?;
        let app_id_after: i32 = query_scalar("PRAGMA application_id")
            .fetch_one(reopened.pool())
            .await?;
        let user_ver_after: i32 = query_scalar("PRAGMA user_version")
            .fetch_one(reopened.pool())
            .await?;
        assert_eq!(app_id_after, 0x5650_5256);
        assert_eq!(user_ver_after, 3);
        reopened.close().await?;

        // Default strict mode still rejects mismatched headers.
        let err = Database::open(&db_path, DatabaseOptions::new().application_id(0x5657_5452))
            .await
            .unwrap_err();
        assert!(matches!(err, Error::IncompatibleFormat { .. }));
        Ok(())
    }

    #[tokio::test]
    async fn database_registry_reuses_live_handle_and_reopens_after_replace() -> anyhow::Result<()>
    {
        let dir = tempdir()?;
        let db_path = dir.path().join("shared.db");
        let registry = DatabaseRegistry::new();
        assert!(registry.is_empty().await);

        let first = registry
            .open_writable(&db_path, DatabaseOptions::new())
            .await?;
        assert_eq!(registry.len().await, 1);

        first
            .write(async |tx| {
                query("CREATE TABLE notes (id INTEGER PRIMARY KEY, body TEXT NOT NULL)")
                    .execute(&**tx)
                    .await?;
                query("INSERT INTO notes (id, body) VALUES (1, 'v1')")
                    .execute(&**tx)
                    .await?;
                Ok::<_, Error>(())
            })
            .await?;

        // Repeated open on the same canonical path returns a clone of the exact
        // same underlying `Database` (sharing pool and FIFO writer).
        let second = registry
            .open_writable(
                &db_path,
                DatabaseOptions::new()
                    .application_id(0x1234_5678)
                    .stamp_header_if_fresh(),
            )
            .await?;
        assert_eq!(registry.len().await, 1);
        let body: String = query_scalar("SELECT body FROM notes WHERE id = 1")
            .fetch_one(second.pool())
            .await?;
        assert_eq!(body, "v1");

        // Closing `first` closes `second`'s pool because both wrap the same
        // `DatabaseInner`.
        first.close().await?;
        assert!(second.pool().is_closed());

        // Subsequent open detects the closed pool and opens a fresh handle.
        let reopened = registry
            .open_writable(&db_path, DatabaseOptions::new())
            .await?;
        assert!(!reopened.pool().is_closed());
        let body_again: String = query_scalar("SELECT body FROM notes WHERE id = 1")
            .fetch_one(reopened.pool())
            .await?;
        assert_eq!(body_again, "v1");

        // Deleting and recreating the file at the same path evicts the stale
        // handle (new inode) and opens the replacement file cleanly.
        reopened.close().await?;
        fs::remove_file(&db_path)?;
        drop(fs::remove_file(sidecar(&db_path, "-wal")));
        drop(fs::remove_file(sidecar(&db_path, "-shm")));

        let fresh = registry
            .open_writable(&db_path, DatabaseOptions::new())
            .await?;
        let notes_table: i64 = query_scalar(
            "SELECT COUNT(*) FROM sqlite_schema WHERE type = 'table' AND name = 'notes'",
        )
        .fetch_one(fresh.pool())
        .await?;
        assert_eq!(notes_table, 0);

        // Even without closing the prior handle first, deleting + recreating
        // the file at the same path causes the next open to replace it.
        fresh
            .write(async |tx| {
                query("CREATE TABLE v2_only (id INTEGER PRIMARY KEY)")
                    .execute(&**tx)
                    .await?;
                Ok::<_, Error>(())
            })
            .await?;
        fs::remove_file(&db_path)?;
        drop(fs::remove_file(sidecar(&db_path, "-wal")));
        drop(fs::remove_file(sidecar(&db_path, "-shm")));

        let recreated = registry
            .open_writable(&db_path, DatabaseOptions::new())
            .await?;
        let v2_table: i64 = query_scalar(
            "SELECT COUNT(*) FROM sqlite_schema WHERE type = 'table' AND name = 'v2_only'",
        )
        .fetch_one(recreated.pool())
        .await?;
        assert_eq!(v2_table, 0);

        let removed = registry.remove(&db_path).await;
        assert!(removed.is_some());
        assert!(registry.is_empty().await);

        fresh.close().await?;
        recreated.close().await?;
        Ok(())
    }

    #[tokio::test]
    async fn database_registry_lets_the_last_clone_close_its_database() -> anyhow::Result<()> {
        let dir = tempdir()?;
        let registry = DatabaseRegistry::new();
        let paths = [dir.path().join("a.db"), dir.path().join("b.db")];
        for path in &paths {
            let db = registry.open_writable(path, DatabaseOptions::new()).await?;
            db.write(async |tx| {
                query("CREATE TABLE IF NOT EXISTS notes (id INTEGER PRIMARY KEY)")
                    .execute(&**tx)
                    .await?;
                Ok::<_, Error>(())
            })
            .await?;
        }
        // Each database dropped its last clone, so the registry holds none
        // open.
        assert!(registry.is_empty().await);
        assert!(registry.remove(&paths[0]).await.is_none());

        let reopened = registry
            .open_writable(&paths[1], DatabaseOptions::new())
            .await?;
        assert_eq!(registry.len().await, 1);
        let notes: i64 = query_scalar(
            "SELECT COUNT(*) FROM sqlite_schema WHERE type = 'table' AND name = 'notes'",
        )
        .fetch_one(reopened.pool())
        .await?;
        assert_eq!(notes, 1);
        drop(reopened);
        assert!(registry.is_empty().await);
        Ok(())
    }

    #[tokio::test]
    async fn open_already_initialized_database_does_not_block_on_active_writer()
    -> anyhow::Result<()> {
        let dir = tempdir()?;
        let db_path = dir.path().join("concurrent_open.db");

        let opts = DatabaseOptions::new()
            .application_id(0x5650_5256)
            .user_version(3);
        let db1 = Database::open(&db_path, opts.clone()).await?;
        db1.write(async |tx| {
            query("CREATE TABLE items (id INTEGER PRIMARY KEY, label TEXT NOT NULL)")
                .execute(&**tx)
                .await?;
            query("INSERT INTO items (id, label) VALUES (1, 'ready')")
                .execute(&**tx)
                .await?;
            Ok::<_, Error>(())
        })
        .await?;

        // Hold an active write transaction on `db1` (simulating a second
        // process actively writing to the WAL database).
        let (held_tx, held_rx) = oneshot::channel::<()>();
        let (release_tx, release_rx) = oneshot::channel::<()>();
        let writer_db = db1.clone();
        let hold = tokio::spawn(async move {
            writer_db
                .write(async move |tx| {
                    query("INSERT INTO items (id, label) VALUES (2, 'in-flight')")
                        .execute(&**tx)
                        .await?;
                    held_tx.send(()).ok();
                    release_rx.await.ok();
                    Ok::<_, Error>(())
                })
                .await
        });
        held_rx.await?;

        // Opening an already-initialized database in another handle must not
        // acquire `BEGIN IMMEDIATE` or block behind `db1`'s writer, both in
        // strict header mode and in `stamp_header_if_fresh` mode.
        let strict_opts = opts.busy_timeout(Duration::from_millis(150));
        let db2 = timeout(
            Duration::from_secs(5),
            Database::open(&db_path, strict_opts),
        )
        .await
        .expect("strict open blocked behind held writer")?;
        let label: String = query_scalar("SELECT label FROM items WHERE id = 1")
            .fetch_one(db2.pool())
            .await?;
        assert_eq!(label, "ready");

        let fresh_opts = DatabaseOptions::new()
            .application_id(0x1111_2222)
            .user_version(99)
            .stamp_header_if_fresh()
            .busy_timeout(Duration::from_millis(150));
        let db3 = timeout(Duration::from_secs(5), Database::open(&db_path, fresh_opts))
            .await
            .expect("stamp_header_if_fresh open blocked behind held writer")?;
        let count: i64 = query_scalar("SELECT COUNT(*) FROM items")
            .fetch_one(db3.pool())
            .await?;
        assert_eq!(count, 1);

        release_tx.send(()).ok();
        hold.await??;

        let count_after: i64 = query_scalar("SELECT COUNT(*) FROM items")
            .fetch_one(db2.pool())
            .await?;
        assert_eq!(count_after, 2);

        db3.close().await?;
        db2.close().await?;
        db1.close().await?;
        Ok(())
    }

    #[tokio::test]
    async fn open_falls_back_to_immediate_for_uninitialized_or_mismatched_db() -> anyhow::Result<()>
    {
        let dir = tempdir()?;
        let raw_path = dir.path().join("raw_without_modules.db");

        // A raw WAL database without `_musq_modules` must still wait for an
        // active writer and create `_musq_modules` once the writer commits.
        let raw_pool = Musq::new()
            .create_if_missing(true)
            .journal_mode(musq::JournalMode::Wal)
            .max_connections(1)
            .open(&raw_path)
            .await?;
        let tx = raw_pool.begin_with(TransactionBehavior::Immediate).await?;
        query("CREATE TABLE legacy (id INTEGER PRIMARY KEY)")
            .execute(&tx)
            .await?;

        let open_path = raw_path.clone();
        let opener = tokio::spawn(async move {
            Database::open(
                &open_path,
                DatabaseOptions::new().busy_timeout(Duration::from_secs(5)),
            )
            .await
        });
        // Give `opener` time to pass the read check and queue on `BEGIN
        // IMMEDIATE`.
        let legacy_seen: i64 = query_scalar(
            "SELECT COUNT(*) FROM sqlite_schema WHERE type = 'table' AND name = 'legacy'",
        )
        .fetch_one(&tx)
        .await?;
        assert_eq!(legacy_seen, 1);
        tx.commit().await?;

        let db = timeout(Duration::from_secs(5), opener)
            .await
            .expect("raw open timed out after writer commit")??;
        let has_modules: i64 = query_scalar(
            "SELECT COUNT(*) FROM sqlite_schema WHERE type = 'table' AND name = '_musq_modules'",
        )
        .fetch_one(db.pool())
        .await?;
        assert_eq!(has_modules, 1);
        raw_pool.close().await;

        // A strict header mismatch must still return `IncompatibleFormat`.
        let mismatched = Database::open(
            &raw_path,
            DatabaseOptions::new()
                .application_id(0x5650_5256)
                .busy_timeout(Duration::from_millis(200)),
        )
        .await
        .unwrap_err();
        assert!(matches!(mismatched, Error::IncompatibleFormat { .. }));

        db.close().await?;
        Ok(())
    }

    /// Minimal test module for [`DatabaseRegistry::open_existing_with_module`].
    struct GateTestModule;

    impl Module for GateTestModule {
        const ID: &str = "gate_test";
        const TABLE_PREFIX: &str = "gt_";
        const SCHEMA_VERSION: u32 = 1;

        async fn install(tx: &mut Transaction<&mut Connection>) -> musq::Result<()> {
            query("CREATE TABLE gt_items (id INTEGER PRIMARY KEY, label TEXT NOT NULL)")
                .execute(&**tx)
                .await?;
            Ok(())
        }
    }

    #[tokio::test]
    async fn pinned_connection_verifies_module_records() -> anyhow::Result<()> {
        let dir = tempdir()?;
        let db = Database::open(dir.path().join("pinned.db"), DatabaseOptions::new()).await?;
        let record = db.mount(GateTestModule).await?;
        let conn = db.pool().acquire().await?;
        assert_eq!(
            conn.module_record(GateTestModule::ID).await?,
            Some(record.clone())
        );
        assert_eq!(conn.verify_module::<GateTestModule>().await?, record);
        assert_eq!(conn.module_record("missing").await?, None);
        drop(conn);
        db.close().await?;
        Ok(())
    }

    #[tokio::test]
    async fn open_existing_writable_and_with_module_never_create_or_mutate_foreign_files()
    -> anyhow::Result<()> {
        let dir = tempdir()?;
        let absent = dir.path().join("absent.db");
        let empty_file = dir.path().join("empty.db");
        let text_file = dir.path().join("text.db");
        let foreign_db = dir.path().join("foreign.db");
        let valid_db = dir.path().join("valid.db");
        fs::write(&empty_file, b"")?;
        fs::write(&text_file, b"not a sqlite database")?;

        let registry = DatabaseRegistry::new();

        let absent_err = registry
            .open_existing_writable(&absent, DatabaseOptions::new())
            .await
            .unwrap_err();
        assert!(matches!(absent_err, Error::Io(ref e) if e.kind() == ErrorKind::NotFound));
        assert!(!absent.exists());

        let empty_err = registry
            .open_existing_writable(&empty_file, DatabaseOptions::new())
            .await
            .unwrap_err();
        assert!(matches!(empty_err, Error::IncompatibleFormat { .. }));
        assert_eq!(fs::metadata(&empty_file)?.len(), 0);

        let text_err = registry
            .open_existing_writable(&text_file, DatabaseOptions::new())
            .await
            .unwrap_err();
        assert!(text_err.as_sqlite().is_some());
        assert_eq!(fs::read(&text_file)?, b"not a sqlite database");
        assert!(registry.is_empty().await);

        {
            let fdb = Database::open(&foreign_db, DatabaseOptions::new()).await?;
            fdb.close().await?;
            let vdb = Database::open(&valid_db, DatabaseOptions::new()).await?;
            vdb.mount(GateTestModule).await?;
            vdb.write(async |tx| {
                query("INSERT INTO gt_items (id, label) VALUES (1, 'ok')")
                    .execute(&**tx)
                    .await?;
                Ok::<_, Error>(())
            })
            .await?;
            vdb.close().await?;
        }

        assert!(matches!(
            registry
                .open_existing_with_module::<GateTestModule>(&absent, DatabaseOptions::new())
                .await
                .unwrap_err(),
            Error::Io(ref e) if e.kind() == ErrorKind::NotFound
        ));
        assert!(matches!(
            registry
                .open_existing_with_module::<GateTestModule>(&empty_file, DatabaseOptions::new())
                .await
                .unwrap_err(),
            Error::Module(ModuleError::NotInstalled { .. })
        ));
        assert_eq!(fs::metadata(&empty_file)?.len(), 0);
        assert!(
            registry
                .open_existing_with_module::<GateTestModule>(&text_file, DatabaseOptions::new())
                .await
                .unwrap_err()
                .as_sqlite()
                .is_some()
        );
        assert_eq!(fs::read(&text_file)?, b"not a sqlite database");
        assert!(matches!(
            registry
                .open_existing_with_module::<GateTestModule>(&foreign_db, DatabaseOptions::new())
                .await
                .unwrap_err(),
            Error::Module(ModuleError::NotInstalled { .. })
        ));
        assert!(registry.is_empty().await);

        let first = registry
            .open_existing_with_module::<GateTestModule>(&valid_db, DatabaseOptions::new())
            .await?;
        assert_eq!(registry.len().await, 1);
        let second = registry
            .open_existing_with_module::<GateTestModule>(&valid_db, DatabaseOptions::new())
            .await?;
        assert_eq!(registry.len().await, 1);
        let label: String = query_scalar("SELECT label FROM gt_items WHERE id = 1")
            .fetch_one(second.pool())
            .await?;
        assert_eq!(label, "ok");

        assert!(ensure_no_live_wal(&valid_db).is_err());
        let archive = dir.path().join("valid-archive.db");
        first.export_archive(&archive).await?;
        ensure_no_live_wal(&archive)?;

        first.close().await?;
        Ok(())
    }

    #[tokio::test]
    async fn writable_host_applies_wal_cache_temp_store_and_checkpoint_pragmas()
    -> anyhow::Result<()> {
        let dir = tempdir()?;
        let db = Database::open(
            dir.path().join("defaults.sqlite"),
            DatabaseOptions::new().require_recursive_triggers(),
        )
        .await?;
        let (writer_cache, writer_temp, writer_ckpt, writer_sync) = db
            .write(async |tx| {
                let cache: i64 = query_scalar("PRAGMA cache_size").fetch_one(&*tx).await?;
                let temp: i64 = query_scalar("PRAGMA temp_store").fetch_one(&*tx).await?;
                let ckpt: i64 = query_scalar("PRAGMA wal_autocheckpoint")
                    .fetch_one(&*tx)
                    .await?;
                let sync: i64 = query_scalar("PRAGMA synchronous").fetch_one(&*tx).await?;
                Ok::<_, Error>((cache, temp, ckpt, sync))
            })
            .await?;
        assert_eq!(writer_cache, -131_072);
        assert_eq!(writer_temp, 2, "temp_store = MEMORY (2)");
        // Built-in SQLite autocheckpoint is disabled in favor of musq's
        // delta-based `sqlite3_wal_hook`.
        assert_eq!(writer_ckpt, 0);
        assert_eq!(writer_sync, 1, "synchronous = NORMAL (1)");

        let writer_mmap: i64 = db
            .write(async |tx| query_scalar("PRAGMA mmap_size").fetch_one(&*tx).await)
            .await?;
        let expected_mmap = i64::try_from(DatabaseOptions::new().mmap_size_bytes).unwrap();
        assert_eq!(writer_mmap, expected_mmap);

        let pool_cache: i64 = query_scalar("PRAGMA cache_size")
            .fetch_one(db.pool())
            .await?;
        let pool_temp: i64 = query_scalar("PRAGMA temp_store")
            .fetch_one(db.pool())
            .await?;
        let pool_mmap: i64 = query_scalar("PRAGMA mmap_size")
            .fetch_one(db.pool())
            .await?;
        assert_eq!(pool_cache, -16384);
        assert_eq!(pool_temp, 2);
        assert_eq!(pool_mmap, expected_mmap);
        db.close().await?;

        let custom = Database::open(
            dir.path().join("custom.sqlite"),
            DatabaseOptions::new()
                .cache_size_kib(-4096)
                .writer_cache_size_kib(-12288)
                .mmap_size_bytes(0)
                .wal_autocheckpoint_pages(4096),
        )
        .await?;
        let (w_cache, w_ckpt, w_mmap) = custom
            .write(async |tx| {
                let cache: i64 = query_scalar("PRAGMA cache_size").fetch_one(&*tx).await?;
                let ckpt: i64 = query_scalar("PRAGMA wal_autocheckpoint")
                    .fetch_one(&*tx)
                    .await?;
                let mmap: i64 = query_scalar("PRAGMA mmap_size").fetch_one(&*tx).await?;
                Ok::<_, Error>((cache, ckpt, mmap))
            })
            .await?;
        assert_eq!(w_cache, -12288);
        assert_eq!(w_ckpt, 0);
        assert_eq!(w_mmap, 0);
        let p_cache: i64 = query_scalar("PRAGMA cache_size")
            .fetch_one(custom.pool())
            .await?;
        assert_eq!(p_cache, -4096);
        custom.close().await?;
        Ok(())
    }

    #[tokio::test]
    async fn delta_wal_checkpoint_does_not_thrash_while_reader_pins_wal() -> anyhow::Result<()> {
        let dir = tempdir()?;
        let db = Database::open(
            dir.path().join("delta-wal.sqlite"),
            DatabaseOptions::new()
                .wal_autocheckpoint_pages(16)
                .require_recursive_triggers(),
        )
        .await?;
        db.write(async |tx| {
            query("CREATE TABLE items (id INTEGER PRIMARY KEY, body BLOB)")
                .execute(&*tx)
                .await?;
            query("INSERT INTO items(body) VALUES (?1)")
                .bind(vec![1_u8; 4096])
                .execute(&*tx)
                .await?;
            Ok::<_, Error>(())
        })
        .await?;

        // Pin the WAL with an active read transaction.
        let mut reader = db.pool().acquire().await?;
        let pin = reader.begin().await?;
        let _: i64 = query_scalar("SELECT COUNT(*) FROM items")
            .fetch_one(&*pin)
            .await?;

        // Append > 16 pages while pinned, then verify delta-based checkpointing
        // does not checkpoint on every commit once past the threshold.
        let payload = vec![b'x'; 8192];
        for _ in 0..12 {
            let body = payload.clone();
            db.write(async move |tx| {
                query("INSERT INTO items(body) VALUES (?1)")
                    .bind(body)
                    .execute(&*tx)
                    .await?;
                Ok::<_, Error>(())
            })
            .await?;
        }
        let pinned_ckpt = db
            .pool()
            .acquire()
            .await?
            .wal_checkpoint(None, musq::WalCheckpointMode::Noop)
            .await?;
        assert!(
            pinned_ckpt.log_frames.unwrap_or(0) >= 16,
            "WAL must grow past threshold while pinned: {pinned_ckpt:?}"
        );
        assert!(
            pinned_ckpt.checkpointed_frames.unwrap_or(0) < pinned_ckpt.log_frames.unwrap_or(0),
            "pinned reader must hold back full checkpoint: {pinned_ckpt:?}"
        );

        // Release the reader and append another >= 16 new frames; the next
        // delta trigger drains the WAL cleanly.
        pin.commit().await?;
        drop(reader);
        for _ in 0..10 {
            let body = payload.clone();
            db.write(async move |tx| {
                query("INSERT INTO items(body) VALUES (?1)")
                    .bind(body)
                    .execute(&*tx)
                    .await?;
                Ok::<_, Error>(())
            })
            .await?;
        }
        let drained = db
            .pool()
            .acquire()
            .await?
            .wal_checkpoint(None, musq::WalCheckpointMode::Noop)
            .await?;
        assert!(
            drained.log_frames.unwrap_or(i32::MAX) < pinned_ckpt.log_frames.unwrap_or(0)
                || drained.checkpointed_frames == drained.log_frames,
            "delta checkpoint must drain/reset WAL once unpinned and threshold of new frames passes: pinned={pinned_ckpt:?}, drained={drained:?}"
        );
        db.close().await?;
        Ok(())
    }
}
