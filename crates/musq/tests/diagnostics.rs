//! Statement counters and sandbox log privacy at the worker boundary.

#[cfg(test)]
mod tests {
    use std::{
        sync::atomic::{AtomicBool, Ordering},
        time::Duration,
    };

    use futures_util::TryStreamExt;
    use log::{LevelFilter, Log, Metadata, Record};
    use musq::{
        Connection, Musq, QuerySurface, ReadOnlySandbox, SandboxBindings, SandboxQueryOptions,
        Text, Value, query,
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
        let surface = QuerySurface::new().with_prepare_hook(|conn, _| {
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
        Ok(())
    }
}
