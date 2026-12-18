//! Atomic archive publication.
#[cfg(test)]
mod tests {
    use std::fs;

    use musq::{Database, DatabaseOptions, Error, FunctionFlags, Value, query, query_scalar};
    use tempfile::tempdir;

    #[tokio::test]
    async fn export_archive_refuses_aliases_and_live_destinations() -> anyhow::Result<()> {
        let dir = tempdir()?;
        let source = Database::open(dir.path().join("source"), DatabaseOptions::new()).await?;
        let out = dir.path().join("archive");
        let alias = dir.path().join("alias");
        fs::hard_link(source.path(), &alias)?;
        assert!(source.export_archive(&alias).await.is_err());
        let live = Database::open(&out, DatabaseOptions::new()).await?;
        assert!(source.export_archive(&out).await.is_err());
        live.close().await?;
        let wal = dir.path().join("archive-wal");
        fs::write(&wal, b"sentinel")?;
        assert!(source.export_archive(&out).await.is_err());
        assert!(source.export_archive(&wal).await.is_err());
        assert_eq!(fs::read(wal)?, b"sentinel");
        source.close().await?;
        Ok(())
    }

    #[tokio::test]
    async fn archive_selection_and_copy_pin_the_verified_snapshot() -> anyhow::Result<()> {
        let dir = tempdir()?;
        let source = Database::open(dir.path().join("source"), DatabaseOptions::new()).await?;
        let out = dir.path().join("archive");
        query("CREATE TABLE secret(id)")
            .execute(source.pool())
            .await?;
        let sql = "SELECT count(*) FROM sqlite_schema WHERE name='secret'";
        let value = source
            .publish_selected(
                &out,
                move |db| async move {
                    let count: i64 = query_scalar(sql).fetch_one(db.pool()).await?;
                    assert_eq!(count, 0);
                    Ok::<_, Error>(42)
                },
                move |conn, value| {
                    Box::pin(async move {
                        assert!(!conn.is_autocommit().await?);
                        assert_eq!(*value, 42);
                        assert!(
                            query("CREATE TABLE forbidden(id)")
                                .execute(conn)
                                .await
                                .is_err()
                        );
                        Ok(())
                    })
                },
            )
            .await?;
        assert_eq!(value, 42);
        source
            .publish_copy(
                &out,
                |_| async { Ok::<_, Error>(()) },
                move |conn, _| {
                    Box::pin(async move {
                        let count: i64 = query_scalar(sql).fetch_one(conn).await?;
                        assert_eq!(count, 1);
                        Ok(())
                    })
                },
            )
            .await?;
        source.close().await?;
        Ok(())
    }

    #[tokio::test]
    async fn archive_failures_preserve_existing_file() -> anyhow::Result<()> {
        let dir = tempdir()?;
        let source = Database::open(dir.path().join("source"), DatabaseOptions::new()).await?;
        let out = dir.path().join("archive");
        fs::write(&out, b"prior")?;
        let err = source
            .publish_selected(
                &out,
                |db| async move {
                    let conn = db.pool().acquire().await?;
                    for sql in [
                        "PRAGMA foreign_keys=OFF",
                        "CREATE TABLE p(id INTEGER PRIMARY KEY)",
                        "CREATE TABLE c(pid REFERENCES p(id))",
                        "INSERT INTO c VALUES (1)",
                    ] {
                        query(sql).execute(&*conn).await?;
                    }
                    Ok::<_, Error>(())
                },
                |_, _| panic!("orphan must prevent verification"),
            )
            .await
            .unwrap_err();
        assert!(
            matches!(err,Error::ArchiveVerification(ref msg) if msg.contains("foreign_key_check")),
            "{err}"
        );
        assert_eq!(fs::read(&out)?, b"prior");
        source
            .publish_selected(
                &out,
                |db| async move {
                    query("INSERT INTO missing VALUES (1)")
                        .execute(db.pool())
                        .await?;
                    Ok::<_, Error>(())
                },
                |_, _| panic!("failed edit"),
            )
            .await
            .unwrap_err();
        assert_eq!(fs::read(&out)?, b"prior");
        source.close().await?;
        assert_eq!(fs::read_dir(dir.path())?.count(), 2);
        Ok(())
    }

    #[tokio::test]
    async fn archive_interruption_and_rename_failure_keep_prior_file() -> anyhow::Result<()> {
        let dir = tempdir()?;
        let source = Database::open(dir.path().join("source"), DatabaseOptions::new()).await?;
        let out = dir.path().join("archive");
        fs::write(&out, b"prior")?;
        let interrupted = source
            .publish_copy(
                &out,
                |_| async { Ok::<_, Error>(()) },
                |conn, _| {
                    Box::pin(async move {
                        let signal = conn.interrupt_handle();
                        conn.register_function(
                            "stop_check",
                            0,
                            FunctionFlags {
                                deterministic: false,
                                direct_only: true,
                                innocuous: false,
                            },
                            move |_| {
                                signal.interrupt();
                                Ok(Value::Integer {
                                    value: 1,
                                    type_info: None,
                                })
                            },
                        )
                        .await?;
                        query("SELECT stop_check() FROM sqlite_schema")
                            .fetch_all(conn)
                            .await?;
                        Ok(())
                    })
                },
            )
            .await
            .unwrap_err();
        assert!(
            interrupted.to_string().contains("interrupt"),
            "{interrupted}"
        );
        assert_eq!(fs::read(&out)?, b"prior");
        // Remove the private name while the read transaction holds the file.
        #[cfg(unix)]
        {
            use std::io::ErrorKind;
            let missing = source
                .publish_selected(
                    &out,
                    |_| async { Ok::<_, Error>(()) },
                    |conn, _| {
                        Box::pin(async move {
                            let path: String = query_scalar(
                                "SELECT file FROM pragma_database_list WHERE name='main'",
                            )
                            .fetch_one(conn)
                            .await?;
                            fs::remove_file(path)?;
                            Ok(())
                        })
                    },
                )
                .await
                .unwrap_err();
            assert!(
                matches!(missing,Error::Io(ref e) if e.kind()==ErrorKind::NotFound),
                "{missing}"
            );
            assert_eq!(fs::read(&out)?, b"prior");
        }
        source.close().await?;
        assert_eq!(fs::read_dir(dir.path())?.count(), 2);
        Ok(())
    }

    #[tokio::test]
    async fn archive_owner_finishes_after_waiter_drops() -> anyhow::Result<()> {
        use tokio::sync::oneshot;
        let dir = tempdir()?;
        let source = Database::open(dir.path().join("source"), DatabaseOptions::new()).await?;
        let out = dir.path().join("archive");
        let (done, rx) = oneshot::channel::<()>();
        let (release, ready) = oneshot::channel();
        let publication = source.publish_selected(
            &out,
            move |_| async move {
                ready.await.unwrap();
                Ok::<_, Error>(done)
            },
            |_, _| Box::pin(async { Ok(()) }),
        );
        drop(publication);
        release.send(()).unwrap();
        // The task drops its result after it removes the stage.
        rx.await.unwrap_err();
        source.close().await?;
        assert!(out.is_file());
        assert_eq!(fs::read_dir(dir.path())?.count(), 2);
        Ok(())
    }
}
