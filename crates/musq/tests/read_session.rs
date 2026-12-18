//! Read snapshot, policy cleanup and cancellation across session calls.

#[cfg(test)]
mod tests {
    use std::{future::pending, path::Path, sync::Arc, time::Duration};

    use musq::{
        Error, FunctionFlags, JournalMode, Musq, Pool, QuerySurface, ReadOnlySandbox,
        SandboxBindings, SandboxCancellation, SandboxError, SandboxFailureKind,
        SandboxQueryOptions, SandboxWorkLimits, Value, WalCheckpointMode, WorkResource, query,
    };
    use tokio::{
        sync::Notify,
        time::{self, timeout},
    };

    async fn database(path: &Path) -> anyhow::Result<Pool> {
        let pool = Musq::new()
            .create_if_missing(true)
            .journal_mode(JournalMode::Wal)
            .busy_timeout(Duration::ZERO)
            .open(path)
            .await?;
        query("CREATE TABLE items(id INTEGER PRIMARY KEY); INSERT INTO items VALUES (1),(2)")
            .execute(&pool)
            .await?;
        Ok(pool)
    }

    fn surface() -> QuerySurface {
        QuerySurface::new()
            .with_temp_view("CREATE TEMP VIEW visible AS SELECT id FROM main.items")
            .with_allowed_view("visible")
    }

    #[tokio::test]
    async fn refuse_a_view_over_an_undeclared_virtual_table_at_setup() -> anyhow::Result<()> {
        let dir = tempfile::tempdir()?;
        let path = dir.path().join("virtual.db");
        let writer = database(&path).await?;
        query("CREATE VIRTUAL TABLE docs USING fts5(body)")
            .execute(&writer)
            .await?;
        let surface = QuerySurface::new()
            .with_temp_view("CREATE TEMP VIEW visible AS SELECT body FROM main.docs")
            .with_allowed_view("visible");
        let sandbox = ReadOnlySandbox::from_surface(&path, false, surface);
        assert!(
            sandbox
                .read_session(&SandboxQueryOptions::new())
                .await
                .is_err()
        );
        Ok(())
    }

    #[tokio::test]
    async fn private_fts_probes_report_an_unavailable_relation() -> anyhow::Result<()> {
        let dir = tempfile::tempdir()?;
        let path = dir.path().join("private.db");
        let writer = database(&path).await?;
        query("CREATE VIRTUAL TABLE private_docs USING fts5(body)")
            .execute(&writer)
            .await?;
        let sandbox = ReadOnlySandbox::from_surface(&path, false, surface());
        let options = SandboxQueryOptions::new();
        let session = sandbox.read_session(&options).await?;
        let args = &SandboxBindings::None;
        let sql = "SELECT * FROM private_docs LIMIT 1";
        for error in [
            sandbox.query(sql, args, &options).await.unwrap_err(),
            session.query(sql, args).await.unwrap_err(),
            session.query(sql, args).await.unwrap_err(),
        ] {
            assert!(
                matches!(&error, Error::Sandbox(SandboxError::Sqlite(failure))
                if failure.kind == SandboxFailureKind::UnknownRelation),
                "{error:?}"
            );
            let text = format!("{error:?}");
            assert!(!text.contains("private_docs") && !text.contains("fts5"));
        }
        assert_eq!(
            session
                .query("SELECT id FROM visible", args)
                .await?
                .rows
                .len(),
            2
        );
        session.close().await?;
        writer.close().await;
        Ok(())
    }

    #[tokio::test]
    async fn pages_share_a_snapshot_and_each_probe_restores_the_views() -> anyhow::Result<()> {
        let dir = tempfile::tempdir()?;
        let path = dir.path().join("pages.db");
        let writer = database(&path).await?;
        let sandbox = ReadOnlySandbox::from_surface(&path, false, surface());
        let options = SandboxQueryOptions::new();
        let session = sandbox.read_session(&options).await?;
        let args = &SandboxBindings::None;
        let sql = "SELECT id FROM visible ORDER BY id LIMIT 1";
        assert_eq!(session.tables().await?[0].name, "visible");
        assert_eq!(session.schema("visible").await?.columns[0].name, "id");
        session.explain(sql, args).await?;
        assert_eq!(
            session.query_one(sql, args).await?.unwrap().values[0].int64()?,
            1
        );
        query("DELETE FROM items WHERE id=1; INSERT INTO items VALUES (3)")
            .execute(&writer)
            .await?;
        for bad in [
            "SELECT id FROM main.items",
            "SELECT FROM visible",
            "EXPLAIN SELECT id FROM visible",
        ] {
            assert!(session.query(bad, args).await.is_err());
            let second = session
                .query("SELECT id FROM visible ORDER BY id LIMIT 1 OFFSET 1", args)
                .await?;
            assert_eq!(second.rows[0][0].int64()?, 2);
        }
        assert!(
            writer
                .wal_checkpoint(Some("main"), WalCheckpointMode::Truncate)
                .await
                .is_err()
        );
        session.close().await?;
        writer
            .wal_checkpoint(Some("main"), WalCheckpointMode::Truncate)
            .await?;
        assert_eq!(
            sandbox.query(sql, args, &options).await?.rows[0][0].int64()?,
            2
        );
        writer.close().await;
        Ok(())
    }

    #[tokio::test]
    async fn statement_options_can_only_tighten_session_caps() -> anyhow::Result<()> {
        let dir = tempfile::tempdir()?;
        let path = dir.path().join("options.db");
        let writer = database(&path).await?;
        let sandbox = ReadOnlySandbox::from_surface(&path, false, surface());
        let caps = SandboxQueryOptions::new().max_rows(2).max_bytes(1024);
        let session = sandbox.read_session(&caps).await?;
        let args = &SandboxBindings::None;
        let sql = "SELECT id FROM visible";
        let options = SandboxQueryOptions::new().max_rows(1).cost(|_| Some(10));
        let page = session.query_with_options(sql, args, &options).await?;
        assert_eq!(page.rows.len(), 1);
        assert_eq!(page.estimated_bytes, 40);
        let larger = SandboxQueryOptions::new().timeout(Duration::MAX);
        let plan = session.explain_with_options(sql, args, &larger).await?;
        assert_eq!(plan.limits.max_bytes, caps.max_bytes);
        assert_eq!(plan.limits.max_rows, caps.max_rows);
        assert_eq!(plan.limits.timeout, caps.timeout);
        assert!(matches!(
            session
                .query_with_options(sql, args, &options.max_bytes(39))
                .await,
            Err(Error::Sandbox(SandboxError::OutputTooLarge {
                max_bytes: 39
            }))
        ));
        let pair = "SELECT 1, 2";
        assert!(matches!(
            session
                .query_one_with_options(pair, args, &larger.single_column(true))
                .await,
            Err(Error::Sandbox(SandboxError::Cardinality(_)))
        ));
        assert!(session.query_one(pair, args).await?.is_some());
        assert_eq!(session.query(sql, args).await?.rows.len(), 2);
        session.close().await?;
        writer.close().await;
        Ok(())
    }

    #[tokio::test]
    async fn statement_options_keep_both_cancellation_signals() -> anyhow::Result<()> {
        let dir = tempfile::tempdir()?;
        let path = dir.path().join("signals.db");
        let writer = database(&path).await?;
        let sandbox = ReadOnlySandbox::from_surface(&path, false, surface());
        let owner = SandboxCancellation::new();
        let session = sandbox
            .read_session(&SandboxQueryOptions::new().cancellation(owner.clone()))
            .await?;
        let args = &SandboxBindings::None;
        let sql = "SELECT 1";
        let options = SandboxQueryOptions::new();
        assert!(matches!(
            session
                .query_with_options(sql, args, &options.clone().timeout(Duration::ZERO))
                .await,
            Err(Error::Sandbox(SandboxError::Timeout(_)))
        ));
        let token = SandboxCancellation::new();
        token.cancel();
        assert!(matches!(
            session
                .query_with_options(sql, args, &options.clone().cancellation(token))
                .await,
            Err(Error::Sandbox(SandboxError::Cancelled))
        ));
        session.query(sql, args).await?;
        owner.cancel();
        assert!(matches!(
            session.query_with_options(sql, args, &options).await,
            Err(Error::Sandbox(SandboxError::Cancelled))
        ));
        session.close().await?;
        writer.close().await;
        Ok(())
    }

    #[tokio::test]
    async fn statement_timeout_interrupts_a_pending_hook() -> anyhow::Result<()> {
        let dir = tempfile::tempdir()?;
        let path = dir.path().join("hook.db");
        let writer = database(&path).await?;
        let surface = surface().with_prepare_hook(|_, hint, _| {
            Box::pin(async move {
                if !hint.is_empty() {
                    // Advance the virtual clock only after SQLite setup.
                    time::pause();
                    pending::<()>().await;
                }
                Ok(())
            })
        });
        let sandbox = ReadOnlySandbox::from_surface(&path, false, surface);
        let session = sandbox.read_session(&SandboxQueryOptions::new()).await?;
        let options = SandboxQueryOptions::new().timeout(Duration::from_secs(2));
        let result = session
            .query_with_options("SELECT id FROM visible", &SandboxBindings::None, &options)
            .await;
        time::resume();
        assert!(matches!(
            result,
            Err(Error::Sandbox(SandboxError::Timeout(_)))
        ));
        assert!(session.tables().await.is_err());
        session.close().await?;
        writer.close().await;
        Ok(())
    }

    #[tokio::test]
    async fn revoked_idle_reader_releases_the_wal() -> anyhow::Result<()> {
        let dir = tempfile::tempdir()?;
        let path = dir.path().join("cancel.db");
        let writer = database(&path).await?;
        let token = SandboxCancellation::new();
        let options = SandboxQueryOptions::new().cancellation(token.clone());
        let sandbox = ReadOnlySandbox::from_surface(&path, false, surface());
        let session = sandbox.read_session(&options).await?;
        query("INSERT INTO items VALUES (3)")
            .execute(&writer)
            .await?;
        token.cancel();
        assert!(matches!(
            session.tables().await,
            Err(Error::Sandbox(SandboxError::Cancelled))
        ));
        session.close().await?;
        writer
            .wal_checkpoint(Some("main"), WalCheckpointMode::Truncate)
            .await?;
        writer.close().await;
        Ok(())
    }

    #[tokio::test]
    async fn concurrent_calls_share_work_but_never_decoder_cache() -> anyhow::Result<()> {
        let dir = tempfile::tempdir()?;
        let path = dir.path().join("budget.db");
        let writer = database(&path).await?;
        let surface =
            surface().with_scalar_function("decode", 0, FunctionFlags::default(), |_, work| {
                assert!(work.cached(b"k")?.is_none());
                work.charge_input(1)?;
                work.cache(b"k", b"v")?;
                Ok(Value::Integer {
                    value: 7,
                    type_info: None,
                })
            });
        let sandbox = ReadOnlySandbox::from_surface(&path, false, surface);
        let options = SandboxQueryOptions::new().work_limits(SandboxWorkLimits {
            input_bytes: 2,
            ..SandboxWorkLimits::default()
        });
        let session = sandbox.read_session(&options).await?;
        let args = &SandboxBindings::None;
        let sql = "SELECT decode()";
        session.explain(sql, args).await?;
        let (first, second) = tokio::try_join!(session.query(sql, args), session.query(sql, args))?;
        assert_eq!(first.rows[0][0].int64()?, 7);
        assert_eq!(second.rows[0][0].int64()?, 7);
        assert!(matches!(
            session
                .query_with_options(sql, args, &SandboxQueryOptions::new())
                .await,
            Err(Error::Sandbox(SandboxError::Work(WorkResource::InputBytes)))
        ));
        session.close().await?;
        writer.close().await;
        Ok(())
    }

    #[tokio::test]
    async fn lost_savepoint_discards_the_reader() -> anyhow::Result<()> {
        let dir = tempfile::tempdir()?;
        let path = dir.path().join("cleanup.db");
        let writer = database(&path).await?;
        let surface = surface().with_prepare_hook(|conn, hint, _| {
            Box::pin(async move {
                if !hint.is_empty() {
                    query("RELEASE SAVEPOINT _musq_savepoint_1")
                        .execute(&*conn)
                        .await?;
                }
                Ok(())
            })
        });
        let sandbox = ReadOnlySandbox::from_surface(&path, false, surface);
        let session = sandbox.read_session(&SandboxQueryOptions::new()).await?;
        assert!(
            session
                .query("SELECT id FROM visible", &SandboxBindings::None)
                .await
                .is_err()
        );
        assert!(session.tables().await.is_err());
        session.close().await?;
        writer.close().await;
        Ok(())
    }

    #[tokio::test]
    async fn dropping_an_active_waiter_interrupts_the_worker() -> anyhow::Result<()> {
        let dir = tempfile::tempdir()?;
        let path = dir.path().join("interrupted.db");
        let writer = database(&path).await?;
        let started = Arc::new(Notify::new());
        let signal = started.clone();
        let surface =
            surface().with_scalar_function("started", 0, FunctionFlags::default(), move |_, _| {
                signal.notify_one();
                Ok(Value::Integer {
                    value: 1,
                    type_info: None,
                })
            });
        let sandbox = ReadOnlySandbox::from_surface(&path, false, surface);
        let session = Arc::new(sandbox.read_session(&SandboxQueryOptions::new()).await?);
        let reader = session.clone();
        let task = tokio::spawn(async move {
            reader.query("WITH RECURSIVE r(n) AS (SELECT started() UNION ALL SELECT n FROM r) SELECT count(*) FROM r", &SandboxBindings::None).await
        });
        timeout(Duration::from_secs(3), started.notified()).await?;
        query("INSERT INTO items VALUES (3)")
            .execute(&writer)
            .await?;
        task.abort();
        assert!(task.await.unwrap_err().is_cancelled());
        assert!(session.tables().await.is_err());
        Arc::into_inner(session).unwrap().close().await?;
        writer
            .wal_checkpoint(Some("main"), WalCheckpointMode::Truncate)
            .await?;
        writer.close().await;
        Ok(())
    }
}
