//! Integration tests for SQLite runtime diagnostics and control APIs.

mod support;

#[cfg(test)]
mod tests {
    use std::{fs, time::Duration};

    use musq::{
        AutoVacuum, DbStatusKind, FunctionFlags, JournalMode, LockingMode, Musq, Synchronous,
        Value, WalCheckpointMode, query, query_scalar,
    };

    use crate::support::{assert_configuration_contains, connection};

    #[tokio::test]
    async fn runtime_info_matches_between_pool_and_connection() -> anyhow::Result<()> {
        let pool = Musq::new().open_in_memory().await?;

        let pool_info = pool.runtime_info().await?;
        assert!(pool_info.version_number > 0);
        assert!(!pool_info.source_id.is_empty());

        let conn = pool.acquire().await?;
        let conn_info = conn.runtime_info().await?;
        assert_eq!(conn_info.version, pool_info.version);
        assert_eq!(conn_info.version_number, pool_info.version_number);
        assert_eq!(conn_info.compile_options, pool_info.compile_options);
        drop(conn);

        pool.close().await;
        Ok(())
    }

    #[tokio::test]
    async fn integrity_checks_report_clean_databases() -> anyhow::Result<()> {
        let pool = Musq::new().open_in_memory().await?;

        let integrity = pool.integrity_check().await?;
        assert!(integrity.is_ok(), "{integrity:?}");
        assert_eq!(integrity.messages, ["ok"]);

        let quick = pool.quick_check().await?;
        assert!(quick.is_ok(), "{quick:?}");
        assert_eq!(quick.messages, ["ok"]);
        Ok(())
    }

    #[tokio::test]
    async fn foreign_key_check_retains_all_rows_and_without_rowid_null() -> anyhow::Result<()> {
        let conn = connection().await?;
        query("PRAGMA foreign_keys = OFF").execute(&conn).await?;
        query("CREATE TABLE parent(id INTEGER PRIMARY KEY)")
            .execute(&conn)
            .await?;
        query(
            "CREATE TABLE child(id INTEGER PRIMARY KEY, parent_id INTEGER REFERENCES parent(id))",
        )
        .execute(&conn)
        .await?;
        query(
            "CREATE TABLE child_without_rowid(\
             id TEXT PRIMARY KEY, parent_id INTEGER REFERENCES parent(id)\
             ) WITHOUT ROWID",
        )
        .execute(&conn)
        .await?;
        query("INSERT INTO child VALUES (1, 10), (2, 20)")
            .execute(&conn)
            .await?;
        query("INSERT INTO child_without_rowid VALUES ('a', 30)")
            .execute(&conn)
            .await?;

        let violations = conn.foreign_key_check().await?;
        assert_eq!(violations.len(), 3);
        assert!(violations.iter().any(|row| row.row_id == Some(1)));
        assert!(violations.iter().any(|row| row.row_id == Some(2)));
        assert!(
            violations
                .iter()
                .any(|row| row.table == "child_without_rowid" && row.row_id.is_none())
        );
        Ok(())
    }

    #[tokio::test]
    async fn transaction_check_sees_its_deferred_violation() -> anyhow::Result<()> {
        let dir = tempfile::tempdir()?;
        let path = dir.path().join("foreign-keys.db");
        let pool = Musq::new()
            .create_if_missing(true)
            .max_connections(2)
            .open(&path)
            .await?;
        query("CREATE TABLE parent(id INTEGER PRIMARY KEY)")
            .execute(&pool)
            .await?;
        query(
            "CREATE TABLE child(\
             id INTEGER PRIMARY KEY,\
             parent_id INTEGER REFERENCES parent(id) DEFERRABLE INITIALLY DEFERRED\
             )",
        )
        .execute(&pool)
        .await?;

        let transaction = pool.begin().await?;
        query("INSERT INTO child VALUES (1, 99)")
            .execute(&transaction)
            .await?;
        let current = transaction.foreign_key_check().await?;
        assert_eq!(current.len(), 1);

        let other = pool.foreign_key_check().await?;
        assert!(other.is_empty());
        transaction.rollback().await?;
        Ok(())
    }

    #[tokio::test]
    async fn db_status_reports_statement_cache_memory() -> anyhow::Result<()> {
        let conn = connection().await?;

        let before = conn.db_status(DbStatusKind::StatementUsed, false).await?;
        let value: i64 = query_scalar("SELECT ?")
            .bind(42_i64)
            .fetch_one(&conn)
            .await?;
        assert_eq!(value, 42);

        let after = conn.db_status(DbStatusKind::StatementUsed, false).await?;
        assert!(
            after.current > before.current,
            "expected StatementUsed to grow after preparing a cached statement; before={before:?}, after={after:?}"
        );

        Ok(())
    }

    #[tokio::test]
    async fn wal_checkpoint_noop_reports_file_backed_wal_status() -> anyhow::Result<()> {
        let dir = tempfile::tempdir()?;
        let path = dir.path().join("wal.db");
        let pool = Musq::new()
            .create_if_missing(true)
            .journal_mode(JournalMode::Wal)
            .open(&path)
            .await?;

        query("CREATE TABLE checkpoint_items(id INTEGER PRIMARY KEY, name TEXT)")
            .execute(&pool)
            .await?;
        query("INSERT INTO checkpoint_items(name) VALUES ('one'), ('two')")
            .execute(&pool)
            .await?;

        let checkpoint = pool
            .wal_checkpoint(Some("main"), WalCheckpointMode::Noop)
            .await?;
        let log_frames = checkpoint.log_frames.expect("WAL frame count");
        let checkpointed_frames = checkpoint
            .checkpointed_frames
            .expect("checkpointed WAL frame count");

        assert!(
            log_frames > 0,
            "expected frames after writes: {checkpoint:?}"
        );
        assert!(checkpointed_frames >= 0);
        assert!(log_frames >= checkpointed_frames);

        pool.close().await;
        Ok(())
    }

    #[tokio::test]
    async fn real_values_round_trip_through_text() -> anyhow::Result<()> {
        let conn = connection().await?;
        for value in [
            0.1_f64,
            1.0 / 3.0,
            1.0 + f64::EPSILON,
            f64::MAX,
            f64::MIN_POSITIVE,
        ] {
            let decoded: f64 = query_scalar("SELECT CAST(CAST(? AS TEXT) AS REAL)")
                .bind(value)
                .fetch_one(&conn)
                .await?;
            assert_eq!(decoded.to_bits(), value.to_bits());
        }
        Ok(())
    }

    #[tokio::test]
    async fn configured_pragmas_apply_on_open() -> anyhow::Result<()> {
        let dir = tempfile::tempdir()?;
        let pool = Musq::new()
            .create_if_missing(true)
            .max_connections(1)
            .busy_timeout(Duration::from_millis(73))
            .locking_mode(LockingMode::Exclusive)
            .journal_mode(JournalMode::Truncate)
            .synchronous(Synchronous::Extra)
            .auto_vacuum(AutoVacuum::Full)
            .page_size(8192)
            .foreign_keys(false)
            .open(dir.path().join("pragmas.db"))
            .await?;
        for (sql, expected) in [
            ("PRAGMA busy_timeout", 73),
            ("PRAGMA synchronous", 3),
            ("PRAGMA auto_vacuum", 1),
            ("PRAGMA page_size", 8192),
            ("PRAGMA foreign_keys", 0),
        ] {
            assert_eq!(
                query_scalar::<i64>(sql).fetch_one(&pool).await?,
                expected,
                "{sql}"
            );
        }
        for (sql, expected) in [
            ("PRAGMA locking_mode", "exclusive"),
            ("PRAGMA journal_mode", "truncate"),
        ] {
            assert_eq!(
                query_scalar::<String>(sql).fetch_one(&pool).await?,
                expected,
                "{sql}"
            );
        }
        pool.close().await;
        Ok(())
    }

    #[tokio::test]
    async fn defensive_mode_ignores_schema_version_writes() -> anyhow::Result<()> {
        for enabled in [false, true] {
            let pool = Musq::new().defensive(enabled).open_in_memory().await?;
            query("PRAGMA schema_version = 73").execute(&pool).await?;
            let version: i64 = query_scalar("PRAGMA schema_version")
                .fetch_one(&pool)
                .await?;
            assert_eq!(version, if enabled { 0 } else { 73 });
            pool.close().await;
        }
        Ok(())
    }

    #[tokio::test]
    async fn only_trusted_schemas_can_call_non_innocuous_functions() -> anyhow::Result<()> {
        for (enabled, options) in [
            (false, Musq::new()),
            (true, Musq::new().trusted_schema(true)),
        ] {
            let pool = options
                .function(
                    "marker",
                    0,
                    FunctionFlags {
                        direct_only: false,
                        ..FunctionFlags::default()
                    },
                    |_| {
                        Ok(Value::Integer {
                            value: 7,
                            type_info: None,
                        })
                    },
                )
                .open_in_memory()
                .await?;
            query("CREATE VIEW v AS SELECT marker() AS value")
                .execute(&pool)
                .await?;
            let value = query_scalar::<i64>("SELECT value FROM v")
                .fetch_one(&pool)
                .await;
            if enabled {
                assert_eq!(value?, 7);
            } else {
                assert!(
                    value
                        .unwrap_err()
                        .as_sqlite()
                        .unwrap()
                        .message
                        .contains("marker")
                );
            }
            pool.close().await;
        }
        Ok(())
    }

    #[tokio::test]
    async fn parser_depth_limit_is_reported_and_enforced() -> anyhow::Result<()> {
        let conn = musq::Connection::connect_with(&Musq::new().parser_depth_limit(4)).await?;
        assert_eq!(conn.parser_depth_limit().await?, 4);

        let query = nested_expression(200);
        let error = query_scalar::<i64>(query.as_str())
            .fetch_one(&conn)
            .await
            .unwrap_err();
        let sqlite_error = error.as_sqlite().expect("SQLite parser error");
        assert!(
            sqlite_error.message.contains("parser stack overflow")
                || sqlite_error.message.contains("Recursion limit")
                || sqlite_error.message.contains("too many"),
            "unexpected parser depth error: {sqlite_error:?}"
        );

        let error = Musq::new()
            .parser_depth_limit(0)
            .open_in_memory()
            .await
            .unwrap_err();
        assert_configuration_contains(error, "greater than zero");

        Ok(())
    }

    #[tokio::test]
    async fn double_quoted_strings_require_opt_in_for_ddl_and_dml() -> anyhow::Result<()> {
        for (enabled, options) in [
            (false, Musq::new()),
            (true, Musq::new().double_quoted_strings(true)),
        ] {
            let pool = options.open_in_memory().await?;
            for sql in [
                r#"SELECT "no_such_column""#,
                r#"CREATE TABLE t (name TEXT CHECK (name != "no_such_column"))"#,
            ] {
                let result = query(sql).execute(&pool).await;
                if enabled {
                    result?;
                } else {
                    assert!(result.unwrap_err().as_sqlite().is_some(), "{sql}");
                }
            }
            pool.close().await;
        }
        Ok(())
    }

    #[tokio::test]
    async fn immutable_open_handles_reserved_uri_characters_in_path() -> anyhow::Result<()> {
        let dir = tempfile::tempdir()?;
        let nested = dir.path().join("a #b?c%d e");
        fs::create_dir_all(&nested)?;
        let path = nested.join("trace#1?v=2%3.sqlite");

        let writable = Musq::new().create_if_missing(true).open(&path).await?;
        query("CREATE TABLE items (value TEXT NOT NULL)")
            .execute(&writable)
            .await?;
        query("INSERT INTO items (value) VALUES ('ok')")
            .execute(&writable)
            .await?;
        writable.close().await;

        let immutable = Musq::new()
            .read_only(true)
            .immutable(true)
            .open(&path)
            .await?;
        let value: String = query_scalar("SELECT value FROM items")
            .fetch_one(&immutable)
            .await?;
        assert_eq!(value, "ok");
        immutable.close().await;
        Ok(())
    }

    fn nested_expression(depth: usize) -> String {
        format!("SELECT {}1{}", "(".repeat(depth), ")".repeat(depth))
    }
}
