//! Statement counters and sandbox log privacy at the worker boundary.

#[cfg(test)]
mod tests {
    use std::{
        fmt::Write,
        sync::atomic::{AtomicBool, Ordering},
        time::Duration,
    };

    use futures_util::TryStreamExt;
    use log::{LevelFilter, Log, Metadata, Record};
    use musq::{
        ActionCode, Connection, Error, Musq, QuerySurface, ReadOnlySandbox, SandboxBindings,
        SandboxError, SandboxFailureKind, SandboxLimits, SandboxQueryOptions, SandboxRejection,
        SandboxStage, Text, Value, error::PrimaryErrCode, fleet_query, query,
    };
    use tempfile::tempdir;

    struct MarkerLog;

    static VISIBLE: AtomicBool = AtomicBool::new(false);
    static PRIVATE: AtomicBool = AtomicBool::new(false);

    impl Log for MarkerLog {
        fn enabled(&self, _: &Metadata<'_>) -> bool {
            true
        }

        fn log(&self, record: &Record<'_>) {
            let text = record.args().to_string();
            if text.contains("visible_marker") {
                VISIBLE.store(true, Ordering::Relaxed);
            }
            if text.contains("private_marker") {
                PRIVATE.store(true, Ordering::Relaxed);
            }
        }

        fn flush(&self) {}
    }

    #[tokio::test]
    async fn sandbox_logs_omit_setup_and_caller_sql() -> anyhow::Result<()> {
        log::set_logger(&MarkerLog).unwrap();
        log::set_max_level(LevelFilter::Trace);
        let dir = tempdir()?;
        let path = dir.path().join("read.db");
        let conn = Musq::new()
            .create_if_missing(true)
            .log_slow_statements(LevelFilter::Warn, Duration::ZERO)
            .open(&path)
            .await?;
        query("CREATE TABLE private_marker (v) /* visible_marker */")
            .execute(&conn)
            .await?;
        conn.close().await;
        assert!(VISIBLE.load(Ordering::Relaxed));
        PRIVATE.store(false, Ordering::Relaxed);
        let surface = QuerySurface::new()
            .with_temp_view("CREATE TEMP VIEW permitted AS SELECT v FROM main.private_marker")
            .with_allowed_view("permitted");
        let sandbox = ReadOnlySandbox::from_surface(&path, false, surface);
        let opts = SandboxQueryOptions::new();
        let inputs = SandboxBindings::Positional(vec![Value::Text {
            value: Text::new("private_marker_value".to_owned()),
            type_info: None,
        }]);
        sandbox
            .query(
                "SELECT 'private_marker_literal', ? /* private_marker_comment */",
                &inputs,
                &opts,
            )
            .await?;
        sandbox
            .query(
                "SELECT * FROM private_marker",
                &SandboxBindings::default(),
                &opts,
            )
            .await
            .unwrap_err();
        assert!(!PRIVATE.load(Ordering::Relaxed));
        Ok(())
    }

    #[tokio::test]
    async fn statement_stats_count_cached_executions_once() -> anyhow::Result<()> {
        let conn = Connection::connect_with(&Musq::new().row_buffer_size(1)).await?;
        query("CREATE TABLE items(id); INSERT INTO items VALUES (3),(2),(1)")
            .execute(&conn)
            .await?;
        let ordered = "SELECT * FROM items ORDER BY id";
        let before = conn.statement_stats().await?;
        let first = query(ordered).execute(&conn).await?.stats;
        assert_eq!(first.fullscan_steps, 2);
        assert_eq!(first.sorts, 1);
        assert!(first.vm_steps > 0 && first.memory_bytes > 0);
        let second = query(ordered).execute(&conn).await?.stats;
        assert_eq!(first, second);
        let mut expected = before;
        expected += first;
        expected += second;
        assert_eq!(conn.statement_stats().await?, expected);

        query("ALTER TABLE items ADD COLUMN label")
            .execute(&conn)
            .await?;
        assert_eq!(query(ordered).execute(&conn).await?.stats.reprepares, 1);
        assert_eq!(query(ordered).fetch_one(&conn).await?.len(), 2);
        assert_eq!(query(ordered).execute(&conn).await?.stats.reprepares, 0);
        let joined = query("SELECT * FROM items a JOIN items b ON a.id = b.id")
            .execute(&conn)
            .await?;
        assert!(joined.stats.autoindex_rows > 0);
        conn.close().await?;
        Ok(())
    }

    #[tokio::test]
    async fn statement_stats_include_abandoned_streams_and_sandbox_setup() -> anyhow::Result<()> {
        let conn = Connection::connect_with(&Musq::new().row_buffer_size(1)).await?;
        let before = conn.statement_stats().await?;
        let mut rows = query("WITH RECURSIVE n(x) AS (VALUES (0) UNION ALL SELECT x+1 FROM n WHERE x < 1000) SELECT x FROM n").fetch(&conn);
        assert!(rows.try_next().await?.is_some());
        drop(rows);
        assert!(conn.statement_stats().await?.vm_steps > before.vm_steps);
        conn.close().await?;

        let dir = tempdir()?;
        let path = dir.path().join("setup.db");
        let db = Musq::new().create_if_missing(true).open(&path).await?;
        query("CREATE TABLE items(id); INSERT INTO items VALUES (2),(1)")
            .execute(&db)
            .await?;
        db.close().await;
        let surface = QuerySurface::new().with_prepare_hook(|conn, _, _| {
            Box::pin(async move {
                query("SELECT id FROM items ORDER BY id")
                    .execute(&*conn)
                    .await?;
                Ok(())
            })
        });
        let sandbox = ReadOnlySandbox::from_surface(&path, false, surface);
        let result = sandbox
            .query(
                "SELECT 1",
                &SandboxBindings::None,
                &SandboxQueryOptions::new(),
            )
            .await?;
        assert!(result.stats.sorts >= 1);
        assert!(result.stats.fullscan_steps >= 1);
        let fleet = fleet_query(
            &[&path, &path],
            sandbox.surface(),
            "SELECT 1",
            &SandboxBindings::None,
            &SandboxQueryOptions::new(),
        )
        .await?;
        assert_eq!(fleet.stats.sorts, 2 * result.stats.sorts);
        assert_eq!(fleet.stats.fullscan_steps, 2 * result.stats.fullscan_steps);
        Ok(())
    }

    /// Individual denial actions are safe even when object names are private.
    #[tokio::test]
    async fn refusals_preserve_only_safe_actions_and_codes() -> anyhow::Result<()> {
        let dir = tempdir()?;
        let path = dir.path().join("surface.db");
        let db = Musq::new().create_if_missing(true).open(&path).await?;
        query("CREATE TABLE confidential_marker_table(id)")
            .execute(&db)
            .await?;
        db.close().await;

        let opts = SandboxQueryOptions::new();
        let inputs = SandboxBindings::None;
        let sandbox = ReadOnlySandbox::from_surface(&path, false, QuerySurface::new());
        for (sql, action) in [
            (
                "/* note */ DELETE FROM confidential_marker_table",
                ActionCode::Delete,
            ),
            (
                "WITH data AS (SELECT 1) UPDATE confidential_marker_table SET id=1",
                ActionCode::Update,
            ),
            ("PRAGMA user_version", ActionCode::Pragma),
            (
                "ATTACH 'confidential_marker_path' AS part",
                ActionCode::Attach,
            ),
            (
                "EXPLAIN SELECT id FROM confidential_marker_table",
                ActionCode::Read,
            ),
        ] {
            let err = sandbox.query(sql, &inputs, &opts).await.unwrap_err();
            assert!(!format!("{err:?} {err}").contains("confidential_marker"));
            let Error::Sandbox(SandboxError::Denied(denial)) = err else {
                panic!("{err:?}")
            };
            assert_eq!(denial.action, action);
            assert_eq!(denial.primary, Some(PrimaryErrCode::Auth));
            assert_eq!(denial.stage, SandboxStage::Prepare);
        }
        Ok(())
    }

    #[tokio::test]
    async fn refusals_separate_caller_offsets_from_private_failures() -> anyhow::Result<()> {
        let dir = tempdir()?;
        let path = dir.path().join("offsets.db");
        let db = Musq::new().create_if_missing(true).open(&path).await?;
        db.close().await;
        let opts = SandboxQueryOptions::new();
        let inputs = SandboxBindings::None;
        let sandbox = ReadOnlySandbox::from_surface(&path, false, QuerySurface::new());
        let sql = "   SELECT 'é🙂' AS label, FROM confidential_marker_table";
        let err = sandbox.query(sql, &inputs, &opts).await.unwrap_err();
        let Error::Sandbox(SandboxError::Sqlite(failure)) = err else {
            panic!("{err:?}")
        };
        assert_eq!(failure.stage, SandboxStage::Prepare);
        assert_eq!(failure.primary, PrimaryErrCode::Error);
        assert_eq!(failure.kind, SandboxFailureKind::Syntax);
        assert_eq!(failure.offset, sql.find("FROM"));
        for (sql, reason) in [
            ("/* empty */", SandboxRejection::Empty),
            (
                "SELECT 'é', '",
                SandboxRejection::InvalidSyntax {
                    offset: "SELECT 'é', ".len(),
                },
            ),
            (
                "SELECT 'é'\0",
                SandboxRejection::InvalidSyntax {
                    offset: "SELECT 'é'".len(),
                },
            ),
            ("SELECT 1; SELECT 2", SandboxRejection::Multiple),
            (
                "WITH sqlite_master AS (SELECT 1) SELECT 1",
                SandboxRejection::CteCollision,
            ),
        ] {
            assert!(matches!(sandbox.query(sql, &inputs, &opts).await,
                Err(Error::Sandbox(SandboxError::Rejected(actual))) if actual == reason
            ));
        }
        let err = sandbox
            .query("SELECT abs(-9223372036854775808)", &inputs, &opts)
            .await
            .unwrap_err();
        let Error::Sandbox(SandboxError::Sqlite(failure)) = err else {
            panic!("{err:?}")
        };
        assert_eq!(failure.stage, SandboxStage::Execute);
        assert_eq!(failure.offset, None);

        let broken = QuerySurface::new().with_prepare_hook(|conn, _, _| {
            Box::pin(async move {
                query("SELECT confidential_marker FROM FROM secret")
                    .execute(&*conn)
                    .await?;
                Ok(())
            })
        });
        let sandbox = ReadOnlySandbox::from_surface(&path, false, broken);
        let err = sandbox
            .query(
                "SELECT 'public text longer than the private offset'",
                &inputs,
                &opts,
            )
            .await
            .unwrap_err();
        assert!(!format!("{err:?} {err}").contains("confidential_marker"));
        let Error::Sandbox(SandboxError::Sqlite(failure)) = err else {
            panic!("{err:?}")
        };
        assert_eq!(failure.stage, SandboxStage::Setup);
        assert_eq!(failure.offset, None);
        Ok(())
    }

    #[tokio::test]
    async fn resolution_errors_keep_the_category_and_discard_identifiers() -> anyhow::Result<()> {
        let dir = tempdir()?;
        let path = dir.path().join("resolve.db");
        let db = Musq::new().create_if_missing(true).open(&path).await?;
        db.close().await;
        let sandbox = ReadOnlySandbox::from_surface(&path, false, QuerySurface::new());
        for (sql, expected) in [
            (
                "SELECT * FROM confidential_marker",
                SandboxFailureKind::UnknownRelation,
            ),
            (
                "SELECT confidential_marker",
                SandboxFailureKind::UnknownColumn,
            ),
            (
                "SELECT confidential_marker()",
                SandboxFailureKind::UnknownFunction,
            ),
        ] {
            let err = sandbox
                .query(sql, &SandboxBindings::None, &SandboxQueryOptions::new())
                .await
                .unwrap_err();
            assert!(!format!("{err:?} {err}").contains("confidential_marker"));
            let Error::Sandbox(SandboxError::Sqlite(failure)) = err else {
                panic!("{err:?}")
            };
            assert_eq!(failure.stage, SandboxStage::Prepare);
            assert_eq!(failure.kind, expected);
            assert_eq!(failure.primary, PrimaryErrCode::Error);
        }
        Ok(())
    }

    #[tokio::test]
    async fn program_limit_preserves_nomem_without_guessing_a_cause() -> anyhow::Result<()> {
        let dir = tempdir()?;
        let path = dir.path().join("small.db");
        let db = Musq::new().create_if_missing(true).open(&path).await?;
        db.close().await;
        let sandbox = ReadOnlySandbox::from_surface(&path, false, QuerySurface::new());
        let opts = SandboxQueryOptions::new().limit_vdbe_ops(200);
        let inputs = SandboxBindings::None;
        let mut sql = String::from("SELECT CASE ");
        for i in 0..50 {
            write!(sql, "WHEN {i} + 1 = {i} THEN {i} ")?;
        }
        sql.push_str("END");
        let setup = sql.clone();
        let surface = QuerySurface::new().with_prepare_hook(move |conn, _, _| {
            let text = setup.clone();
            Box::pin(async move {
                query(&text).execute(&*conn).await?;
                Ok(())
            })
        });
        // The same expression can run in setup with a lower caller cap.
        let setup_reader = ReadOnlySandbox::from_surface(&path, false, surface);
        setup_reader.query("SELECT 1", &inputs, &opts).await?;
        let smaller = setup_reader.limits(SandboxLimits {
            vdbe_ops: 200,
            ..SandboxLimits::default()
        });
        let options = SandboxQueryOptions::new().limit_vdbe_ops(32768);
        let err = smaller
            .query("SELECT 1", &inputs, &options)
            .await
            .unwrap_err();
        let Error::Sandbox(SandboxError::Sqlite(failure)) = err else {
            panic!("{err:?}")
        };
        assert_eq!(failure.stage, SandboxStage::Setup);
        assert_eq!(failure.primary, PrimaryErrCode::NoMem);
        assert_eq!(failure.offset, None);

        let err = sandbox.query(&sql, &inputs, &opts).await.unwrap_err();
        let Error::Sandbox(SandboxError::Sqlite(failure)) = err else {
            panic!("{err:?}")
        };
        assert_eq!(failure.stage, SandboxStage::Prepare);
        assert_eq!(failure.kind, SandboxFailureKind::Resource);
        assert_eq!(failure.primary, PrimaryErrCode::NoMem);
        assert_eq!(
            sandbox.query("SELECT 1", &inputs, &opts).await?.rows.len(),
            1
        );
        Ok(())
    }
}
