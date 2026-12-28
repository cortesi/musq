//! Public writer contracts on independently authorized ordinary files.

#![cfg(unix)]

#[cfg(test)]
mod tests {
    use std::{
        fs,
        os::unix::fs::symlink,
        path::{Path, PathBuf},
        sync::{Arc, Mutex, mpsc},
        time::Duration,
    };

    use musq::{
        Error, FileIdentity, JournalMode, Musq, QueryCompletion, SandboxBindings,
        SandboxCancellation, SandboxError, SandboxQueryOptions, SandboxWorkLimits, WorkResource,
        WritableSandbox, encode::Encode, error::PrimaryErrCode, query,
    };
    use tempfile::{TempDir, tempdir};
    use tokio::sync::oneshot;

    fn fixture() -> anyhow::Result<(TempDir, PathBuf)> {
        let temp = tempdir()?;
        let path = temp.path().canonicalize()?.join("ordinary ?#.db");
        fs::write(&path, b"")?;
        Ok((temp, path))
    }

    fn identity(path: &Path) -> FileIdentity {
        FileIdentity::from_metadata(&fs::metadata(path).unwrap())
    }

    async fn open(path: &Path) -> musq::Result<WritableSandbox> {
        WritableSandbox::open(
            path,
            identity(path),
            &SandboxQueryOptions::new(),
            |commit| commit(),
        )
        .await
    }

    async fn execute(writer: &WritableSandbox, sql: &str) -> musq::Result<u64> {
        writer
            .execute(sql, &SandboxBindings::None, &SandboxQueryOptions::new())
            .await
    }

    async fn count(writer: &WritableSandbox) -> anyhow::Result<i64> {
        let row = writer
            .query_one(
                "SELECT count(*) FROM items",
                &SandboxBindings::None,
                &SandboxQueryOptions::new(),
            )
            .await?;
        Ok(row.unwrap().values[0].int64()?)
    }

    #[tokio::test]
    async fn bound_edits_inventory_and_schema_share_one_transaction() -> anyhow::Result<()> {
        let (_temp, path) = fixture()?;
        let writer = open(&path).await?;
        let options = SandboxQueryOptions::new();
        assert!(writer.inventory(&options).await?.relations.is_empty());
        writer.begin(&options).await?;
        assert_eq!(
            execute(
                &writer,
                "CREATE TABLE items(id INTEGER PRIMARY KEY, value TEXT UNIQUE)"
            )
            .await?,
            0
        );
        let bindings = SandboxBindings::named([("value".to_owned(), "red".encode()?)])?;
        assert_eq!(
            writer
                .execute(
                    "INSERT INTO items(value) VALUES(:value)",
                    &bindings,
                    &options
                )
                .await?,
            1
        );
        assert_eq!(
            execute(&writer, "CREATE INDEX names ON items(value)").await?,
            0
        );
        assert_eq!(
            execute(&writer, "ALTER TABLE items ADD COLUMN price INTEGER").await?,
            0
        );
        let musq::SurfaceInventory {
            selection,
            relations: tables,
            ..
        } = writer.inventory(&options).await?;
        assert_eq!(selection.function_kind("count"), "aggregate");
        assert_eq!(tables.len(), 1);
        assert_eq!(tables[0].columns.len(), 3);
        assert_eq!(tables[0].primary_key, ["id"]);
        assert_eq!(count(&writer).await?, 1);
        writer.commit(&options).await?;
        let rows = writer
            .query(
                "SELECT * FROM items WHERE value = :value",
                &bindings,
                &options,
            )
            .await?;
        assert_eq!(rows.rows.len(), 1);
        assert!(
            !writer
                .explain("SELECT id FROM items", &SandboxBindings::None, &options)
                .await?
                .rows
                .is_empty()
        );
        writer.close().await?;
        let reopened = open(&path).await?;
        assert_eq!(execute(&reopened, "UPDATE items SET price = 2").await?, 1);
        assert_eq!(execute(&reopened, "DELETE FROM items").await?, 1);
        assert_eq!(count(&reopened).await?, 0);
        reopened.close().await?;
        Ok(())
    }

    #[tokio::test]
    async fn schema_edits_allow_idempotent_setup_and_renames() -> anyhow::Result<()> {
        let (_temp, path) = fixture()?;
        let writer = open(&path).await?;
        for sql in [
            "CREATE TABLE IF NOT EXISTS items(n)",
            "CREATE TABLE IF NOT EXISTS items(n)",
            "ALTER TABLE items RENAME TO entries",
            "ALTER TABLE entries RENAME COLUMN n TO id",
            "ALTER TABLE entries ADD COLUMN value TEXT",
            "CREATE INDEX by_value ON entries(value)",
            "DROP INDEX by_value",
            "ALTER TABLE entries DROP COLUMN value",
            "DROP TABLE entries",
            "CREATE TABLE receipts(id INTEGER PRIMARY KEY AUTOINCREMENT)",
            "ALTER TABLE receipts RENAME TO invoices",
            "DROP TABLE invoices",
        ] {
            assert_eq!(
                execute(&writer, sql)
                    .await
                    .unwrap_or_else(|error| panic!("{sql}: {error}")),
                0
            );
        }
        writer.close().await?;
        Ok(())
    }

    #[tokio::test]
    async fn inventory_and_queries_apply_the_requested_bounds() -> anyhow::Result<()> {
        let (_temp, path) = fixture()?;
        let writer = open(&path).await?;
        execute(&writer, "CREATE TABLE items(n UNIQUE)").await?;
        let options = SandboxQueryOptions::new().max_bytes(40);
        assert!(matches!(
            writer.inventory(&options).await,
            Err(Error::Sandbox(SandboxError::OutputTooLarge { .. }))
        ));
        let options = SandboxQueryOptions::new().max_rows(0);
        assert!(writer.inventory(&options).await.is_err());
        writer.close().await?;
        Ok(())
    }

    #[tokio::test]
    async fn per_call_timeout_rolls_back_and_releases_the_writer() -> anyhow::Result<()> {
        let (_temp, path) = fixture()?;
        let writer = open(&path).await?;
        execute(&writer, "CREATE TABLE items(n)").await?;
        writer.begin(&SandboxQueryOptions::new()).await?;
        execute(&writer, "INSERT INTO items VALUES(1)").await?;
        let timeout = SandboxQueryOptions::new().timeout(Duration::ZERO);
        assert!(matches!(
            writer.commit(&timeout).await,
            Err(Error::Sandbox(SandboxError::Timeout(_)))
        ));
        assert!(writer.rollback().await.is_err());
        writer.close().await?;
        let reopened = open(&path).await?;
        assert_eq!(count(&reopened).await?, 0);
        reopened.close().await?;
        Ok(())
    }

    #[tokio::test]
    async fn inserts_cannot_copy_private_catalog_text() -> anyhow::Result<()> {
        let (_temp, path) = fixture()?;
        let writer = open(&path).await?;
        execute(&writer, "CREATE TABLE items(n)").await?;
        for sql in [
            "INSERT INTO items SELECT sql FROM sqlite_master",
            "INSERT INTO items SELECT rowid FROM main.sqlite_schema",
            "INSERT INTO items SELECT file FROM pragma_database_list",
            "UPDATE items SET n=(SELECT sql FROM sqlite_schema LIMIT 1)",
        ] {
            assert!(execute(&writer, sql).await.is_err(), "{sql}");
        }
        execute(
            &writer,
            "CREATE TRIGGER copy AFTER INSERT ON items BEGIN
            INSERT INTO items SELECT sql FROM sqlite_schema;
            END",
        )
        .await?;
        assert!(
            execute(&writer, "INSERT INTO items VALUES(1)")
                .await
                .is_err()
        );
        assert_eq!(count(&writer).await?, 0);
        writer.close().await?;
        Ok(())
    }

    #[tokio::test]
    async fn schema_edits_cannot_copy_private_catalog_text() -> anyhow::Result<()> {
        let (_temp, path) = fixture()?;
        let writer = open(&path).await?;
        execute(&writer, "CREATE TABLE items(n)").await?;
        execute(&writer, "INSERT INTO items VALUES (7)").await?;
        execute(&writer, "CREATE TABLE copy AS SELECT n FROM items").await?;
        execute(
            &writer,
            "CREATE VIEW private AS SELECT sql FROM sqlite_schema",
        )
        .await?;
        for source in [
            "SELECT sql FROM sqlite_schema",
            "SELECT rowid FROM main.sqlite_master",
            "SELECT COUNT(*) FROM sqlite_schema",
            "SELECT * FROM private",
            "SELECT file FROM pragma_database_list",
        ] {
            let sql = format!("CREATE TABLE hidden AS {source}");
            assert!(execute(&writer, &sql).await.is_err(), "{sql}");
        }
        execute(&writer, "DROP TABLE copy").await?;
        writer.close().await?;
        Ok(())
    }

    #[tokio::test]
    async fn failed_statement_setup_restores_limits_for_trusted_steps() -> anyhow::Result<()> {
        let (_temp, path) = fixture()?;
        let writer = open(&path).await?;
        execute(&writer, "CREATE TABLE items(n)").await?;
        let options = SandboxQueryOptions::new();
        let invalid = options.clone().limit_length(64).limit_expr_depth(0);
        assert!(
            writer
                .query("SELECT 1", &SandboxBindings::None, &invalid)
                .await
                .is_err()
        );
        assert_eq!(writer.inventory(&options).await?.relations.len(), 1);
        writer.close().await?;
        Ok(())
    }

    #[tokio::test]
    async fn schema_authority_includes_application_trigger_changes() -> anyhow::Result<()> {
        let (_temp, path) = fixture()?;
        let writer = open(&path).await?;
        execute(&writer, "CREATE TABLE items(n)").await?;
        let trigger =
            "CREATE TRIGGER increment AFTER INSERT ON items BEGIN UPDATE items SET n=n+1; END";
        assert!(
            execute(&writer, &format!("{trigger}; DELETE FROM items"))
                .await
                .is_err()
        );
        execute(&writer, trigger).await?;
        execute(&writer, "INSERT INTO items VALUES(1)").await?;
        execute(&writer, "DROP TRIGGER increment").await?;
        execute(&writer, "INSERT INTO items VALUES(1)").await?;
        let row = writer
            .query_one(
                "SELECT sum(n) FROM items",
                &SandboxBindings::None,
                &SandboxQueryOptions::new(),
            )
            .await?
            .unwrap();
        assert_eq!(row.values[0].int64()?, 3);
        writer.close().await?;
        Ok(())
    }

    #[tokio::test]
    async fn blocks_file_access_and_direct_transaction_control() -> anyhow::Result<()> {
        let (temp, path) = fixture()?;
        let writer = open(&path).await?;
        let options = SandboxQueryOptions::new();
        let target = temp.path().join("other.db");
        execute(&writer, "CREATE TABLE items(n)").await?;
        for sql in [
            &format!("ATTACH '{}' AS other", target.display()),
            &format!("VACUUM INTO '{}'", target.display()),
            "DETACH main",
            "VACUUM",
            "BEGIN",
            "END",
            "SAVEPOINT s",
            "RELEASE s",
            "ROLLBACK",
            "PRAGMA writable_schema = 1",
            "PRAGMA journal_mode=OFF",
            "SELECT load_extension('missing')",
            "CREATE VIRTUAL TABLE v USING fts5(x)",
            "CREATE TEMP TABLE temp_items(n)",
            "INSERT INTO items VALUES (1); DELETE FROM items",
            "INSERT INTO items VALUES (1) RETURNING n",
            "EXPLAIN DELETE FROM items",
            "INSERT INTO items VALUES (?)",
        ] {
            assert!(
                writer
                    .execute(sql, &SandboxBindings::None, &options)
                    .await
                    .is_err(),
                "{sql}"
            );
            assert!(
                writer
                    .query(sql, &SandboxBindings::None, &options)
                    .await
                    .is_err(),
                "{sql}"
            );
        }
        assert_eq!(count(&writer).await?, 0);
        assert!(!target.exists());
        writer.close().await?;
        Ok(())
    }

    #[tokio::test]
    async fn any_failed_statement_aborts_until_the_host_rolls_back() -> anyhow::Result<()> {
        let (_temp, path) = fixture()?;
        let writer = open(&path).await?;
        let options = SandboxQueryOptions::new();
        execute(&writer, "CREATE TABLE items(n UNIQUE)").await?;
        writer.begin(&options).await?;
        execute(&writer, "INSERT INTO items VALUES(1)").await?;
        assert!(
            execute(&writer, "INSERT INTO items VALUES(1)")
                .await
                .is_err()
        );
        assert!(
            execute(&writer, "INSERT INTO items VALUES(2)")
                .await
                .is_err()
        );
        assert!(writer.commit(&options).await.is_err());
        writer.rollback().await?;
        assert_eq!(count(&writer).await?, 0);
        writer.begin(&options).await?;
        assert!(writer.begin(&options).await.is_err());
        writer.rollback().await?;
        writer.begin(&options).await?;
        execute(&writer, "INSERT INTO items VALUES(1)").await?;
        writer.close().await?;
        let reopened = open(&path).await?;
        assert_eq!(count(&reopened).await?, 0);
        reopened.close().await?;
        Ok(())
    }

    #[tokio::test]
    async fn a_rollback_by_sqlite_leaves_the_writer_usable() -> anyhow::Result<()> {
        let (_temp, path) = fixture()?;
        let writer = open(&path).await?;
        let options = SandboxQueryOptions::new();
        execute(&writer, "CREATE TABLE items(n UNIQUE)").await?;
        execute(&writer, "INSERT INTO items VALUES(1)").await?;
        // SQLite ends the transaction of a standalone statement.
        assert!(
            execute(&writer, "INSERT OR ROLLBACK INTO items VALUES(1)")
                .await
                .is_err()
        );
        execute(&writer, "INSERT INTO items VALUES(2)").await?;
        assert_eq!(count(&writer).await?, 2);

        // SQLite ends an explicit transaction.
        writer.begin(&options).await?;
        execute(&writer, "INSERT INTO items VALUES(3)").await?;
        assert!(
            execute(&writer, "INSERT OR ROLLBACK INTO items VALUES(1)")
                .await
                .is_err()
        );
        assert!(writer.commit(&options).await.is_err());
        writer.rollback().await?;
        assert_eq!(count(&writer).await?, 2);
        writer.begin(&options).await?;
        execute(&writer, "INSERT INTO items VALUES(4)").await?;
        writer.commit(&options).await?;
        assert_eq!(count(&writer).await?, 3);
        writer.close().await?;
        Ok(())
    }

    #[tokio::test]
    async fn revocation_prevents_commit_and_preserves_completed_writes() -> anyhow::Result<()> {
        let (_temp, path) = fixture()?;
        let options = SandboxQueryOptions::new();
        let grants = Arc::new(Mutex::new(Some(0)));
        let gate = Arc::clone(&grants);
        let writer = WritableSandbox::open(&path, identity(&path), &options, move |commit| {
            let mut state = gate.lock().unwrap();
            let count = state.as_mut().ok_or(SandboxError::Revoked)?;
            commit()?;
            *count += 1;
            Ok(())
        })
        .await?;
        execute(&writer, "CREATE TABLE items(n)").await?;
        execute(&writer, "INSERT INTO items VALUES (1)").await?;
        writer.begin(&options).await?;
        execute(&writer, "INSERT INTO items VALUES (2)").await?;
        assert_eq!(count(&writer).await?, 2);
        assert_eq!(grants.lock().unwrap().take(), Some(2));
        assert!(matches!(
            writer.commit(&options).await,
            Err(Error::Sandbox(SandboxError::Revoked))
        ));
        writer.rollback().await?;
        assert!(matches!(
            execute(&writer, "DELETE FROM items").await,
            Err(Error::Sandbox(SandboxError::Revoked))
        ));
        writer.close().await?;
        let reopened = open(&path).await?;
        assert_eq!(count(&reopened).await?, 1);
        reopened.close().await?;
        Ok(())
    }

    #[tokio::test]
    async fn dropping_a_call_waiting_for_the_gate_aborts_the_write() -> anyhow::Result<()> {
        let (_temp, path) = fixture()?;
        let options = SandboxQueryOptions::new();
        let (entered, ready) = oneshot::channel();
        let (release, waiting) = mpsc::channel();
        let gate = Mutex::new((Some(entered), waiting));
        let writer = WritableSandbox::open(&path, identity(&path), &options, move |commit| {
            let mut gate = gate.lock().unwrap();
            gate.0.take().unwrap().send(()).unwrap();
            gate.1.recv_timeout(Duration::from_secs(2)).unwrap();
            commit()
        })
        .await?;
        tokio::select! {
            _ = ready => (),
            result = execute(&writer, "CREATE TABLE items(n)") => panic!("unexpected reply {result:?}"),
        }
        release.send(())?;
        writer.close().await?;
        let reopened = open(&path).await?;
        assert!(reopened.inventory(&options).await?.relations.is_empty());
        reopened.close().await?;
        Ok(())
    }

    #[tokio::test]
    async fn cancellation_after_the_commit_does_not_report_a_rollback() -> anyhow::Result<()> {
        let (_temp, path) = fixture()?;
        let token = SandboxCancellation::new();
        let options = SandboxQueryOptions::new().cancellation(token.clone());
        let writer = WritableSandbox::open(&path, identity(&path), &options, move |commit| {
            commit()?;
            token.cancel();
            Ok(())
        })
        .await?;
        execute(&writer, "CREATE TABLE items(n)").await?;
        writer.close().await?;
        let reopened = open(&path).await?;
        assert_eq!(count(&reopened).await?, 0);
        reopened.close().await?;
        Ok(())
    }

    #[tokio::test]
    async fn a_read_only_file_reports_a_distinct_sqlite_code() -> anyhow::Result<()> {
        let (_temp, path) = fixture()?;
        let writer = open(&path).await?;
        execute(&writer, "CREATE TABLE items(n)").await?;
        writer.close().await?;
        let mut permissions = fs::metadata(&path)?.permissions();
        permissions.set_readonly(true);
        fs::set_permissions(&path, permissions)?;
        if fs::OpenOptions::new().write(true).open(&path).is_ok() {
            // A privileged test process can still write read-only files.
            return Ok(());
        }
        let result = match open(&path).await {
            Ok(writer) => {
                let result = execute(&writer, "INSERT INTO items VALUES(1)").await;
                writer.close().await?;
                result
            }
            Err(error) => Err(error),
        };
        assert!(matches!(
            result,
            Err(Error::Sandbox(SandboxError::Sqlite(f))) if f.primary == PrimaryErrCode::ReadOnly
        ));
        Ok(())
    }

    #[tokio::test]
    async fn busy_and_cancelled_writers_release_their_locks() -> anyhow::Result<()> {
        let (_temp, path) = fixture()?;
        let token = SandboxCancellation::new();
        let options = SandboxQueryOptions::new().cancellation(token.clone());
        let writer =
            WritableSandbox::open(&path, identity(&path), &options, |commit| commit()).await?;
        execute(&writer, "CREATE TABLE items(n)").await?;
        writer.begin(&options).await?;
        execute(&writer, "INSERT INTO items VALUES (1)").await?;
        let other = open(&path).await?;
        assert!(matches!(
            execute(&other, "DELETE FROM items").await,
            Err(Error::Sandbox(SandboxError::Sqlite(f))) if f.primary == PrimaryErrCode::Busy
        ));
        token.cancel();
        assert!(matches!(
            writer.commit(&options).await,
            Err(Error::Sandbox(SandboxError::Cancelled))
        ));
        // Cancellation itself releases the write lock, even while the
        // disconnected client's handle remains alive.
        execute(&other, "INSERT INTO items VALUES (2)").await?;
        assert_eq!(count(&other).await?, 1);
        writer.close().await?;
        other.close().await?;
        Ok(())
    }

    #[tokio::test]
    async fn worker_rechecks_the_database_and_journal_identities() -> anyhow::Result<()> {
        let (temp, path) = fixture()?;
        let victim = temp.path().join("other");
        fs::write(&victim, b"fixture")?;
        let original = identity(&path);
        for suffix in ["-wal", "-shm", "-journal"] {
            let writer = open(&path).await?;
            let sidecar = PathBuf::from(format!("{}{suffix}", path.display()));
            symlink(&victim, &sidecar)?;
            assert!(matches!(
                execute(&writer, "CREATE TABLE items(n)").await,
                Err(Error::Sandbox(SandboxError::TargetChanged))
            ));
            writer.close().await?;
            fs::remove_file(&sidecar)?;
            fs::hard_link(&victim, &sidecar)?;
            assert!(matches!(
                open(&path).await,
                Err(Error::Sandbox(SandboxError::TargetChanged))
            ));
            fs::remove_file(&sidecar)?;
        }
        let writer = open(&path).await?;
        fs::rename(&path, temp.path().join("moved"))?;
        fs::write(&path, b"replacement")?;
        assert!(matches!(
            execute(&writer, "CREATE TABLE items(n)").await,
            Err(Error::Sandbox(SandboxError::TargetChanged))
        ));
        writer.close().await?;
        assert!(matches!(
            WritableSandbox::open(&path, original, &SandboxQueryOptions::new(), |commit| {
                commit()
            })
            .await,
            Err(Error::Sandbox(SandboxError::TargetChanged))
        ));
        assert_eq!(fs::read(path)?, b"replacement");
        assert_eq!(fs::read(victim)?, b"fixture");
        Ok(())
    }

    #[tokio::test]
    async fn existing_wal_and_trigger_constraints_survive_updates() -> anyhow::Result<()> {
        let (_temp, path) = fixture()?;
        let pool = Musq::new()
            .journal_mode(JournalMode::Wal)
            .open(&path)
            .await?;
        query(
            "CREATE TABLE items(n);
            CREATE TRIGGER positive BEFORE INSERT ON items WHEN new.n < 0 BEGIN
              SELECT RAISE(ABORT, 'negative');
            END;",
        )
        .execute(&pool)
        .await?;
        let writer = open(&path).await?;
        assert!(
            execute(&writer, "INSERT INTO items VALUES (-1)")
                .await
                .is_err()
        );
        execute(&writer, "INSERT INTO items VALUES (1)").await?;
        assert_eq!(count(&writer).await?, 1);
        writer.close().await?;
        pool.close().await;
        let reopened = open(&path).await?;
        assert_eq!(count(&reopened).await?, 1);
        reopened.close().await?;
        Ok(())
    }

    #[tokio::test]
    async fn cumulative_work_and_output_limits_bound_writes_and_reads() -> anyhow::Result<()> {
        let (_temp, path) = fixture()?;
        let options = SandboxQueryOptions::new()
            .max_rows(1)
            .work_limits(SandboxWorkLimits {
                vm_steps: 20_000,
                ..SandboxWorkLimits::default()
            });
        let writer =
            WritableSandbox::open(&path, identity(&path), &options, |commit| commit()).await?;
        execute(&writer, "CREATE TABLE items(n)").await?;
        let page = writer
            .query(
                "VALUES(1),(2)",
                &SandboxBindings::None,
                &SandboxQueryOptions::new(),
            )
            .await?;
        assert_eq!(page.completion, QueryCompletion::RowLimit);
        assert!(matches!(
            writer
                .query(
                    "SELECT printf('%1000s', '')",
                    &SandboxBindings::None,
                    &options.clone().max_bytes(32)
                )
                .await,
            Err(Error::Sandbox(SandboxError::OutputTooLarge { .. }))
        ));
        assert!(matches!(
            execute(
                &writer,
                "WITH RECURSIVE x(n) AS (VALUES (1) UNION ALL SELECT n+1 FROM x)
            INSERT INTO items SELECT n FROM x"
            )
            .await,
            Err(Error::Sandbox(SandboxError::Work(WorkResource::VmSteps)))
        ));
        writer.close().await?;
        let reopened = open(&path).await?;
        assert_eq!(count(&reopened).await?, 0);
        reopened.close().await?;
        Ok(())
    }
}
