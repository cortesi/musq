//! Transaction start modes, savepoints, and lock behavior.

mod support;

#[cfg(test)]
mod tests {
    use std::time::Duration;

    use futures::FutureExt as _;
    use musq::{
        Connection, Database, DatabaseOptions, Error, Musq, TransactionBehavior, TxnState,
        error::{ExtendedErrCode, PrimaryErrCode},
        query, query_scalar,
    };

    use crate::support::{connection, db::wal_pool};

    #[tokio::test]
    async fn transaction_state_complements_autocommit() -> anyhow::Result<()> {
        let mut conn = connection().await?;
        assert_eq!(conn.transaction_state().await?, TxnState::None);
        assert!(conn.is_autocommit().await?);

        let tx = conn.begin().await?;
        assert_eq!(tx.transaction_state().await?, TxnState::Write);
        assert!(!tx.is_autocommit().await?);
        tx.commit().await?;
        assert_eq!(conn.transaction_state().await?, TxnState::None);
        assert!(conn.is_autocommit().await?);

        query("CREATE TABLE t (x INTEGER)").execute(&conn).await?;
        let tx = conn.begin_with(TransactionBehavior::Deferred).await?;
        assert!(!tx.is_autocommit().await?);
        assert_eq!(tx.transaction_state().await?, TxnState::None);
        query("SELECT x FROM t").execute(&tx).await?;
        assert_eq!(tx.transaction_state().await?, TxnState::Read);
        query("INSERT INTO t (x) VALUES (1)").execute(&tx).await?;
        assert_eq!(tx.transaction_state().await?, TxnState::Write);
        tx.rollback().await?;
        assert_eq!(conn.transaction_state().await?, TxnState::None);
        assert!(conn.is_autocommit().await?);
        Ok(())
    }

    #[tokio::test]
    async fn autocommit_after_top_level_commit_and_rollback() -> anyhow::Result<()> {
        for behavior in [
            TransactionBehavior::Deferred,
            TransactionBehavior::Immediate,
            TransactionBehavior::Exclusive,
        ] {
            let mut conn =
                musq::Connection::connect_with(&Musq::new().default_transaction_behavior(behavior))
                    .await?;
            assert!(conn.is_autocommit().await?);

            let tx = conn.begin().await?;
            assert!(!tx.is_autocommit().await?);
            tx.commit().await?;
            assert!(conn.is_autocommit().await?);

            let tx = conn.begin_with(behavior).await?;
            assert!(!tx.is_autocommit().await?);
            tx.rollback().await?;
            assert!(conn.is_autocommit().await?);
        }
        Ok(())
    }

    #[tokio::test]
    async fn nested_savepoint_commit_and_rollback_leave_outer_open() -> anyhow::Result<()> {
        let mut conn = connection().await?;
        query("CREATE TABLE t (id INTEGER PRIMARY KEY, v INTEGER NOT NULL)")
            .execute(&conn)
            .await?;

        let mut tx0 = conn.begin().await?;
        query("INSERT INTO t (id, v) VALUES (1, 0)")
            .execute(&tx0)
            .await?;
        assert!(!tx0.is_autocommit().await?);

        let tx1 = tx0.begin().await?;
        query("INSERT INTO t (id, v) VALUES (2, 0)")
            .execute(&tx1)
            .await?;
        assert!(!tx1.is_autocommit().await?);
        tx1.commit().await?;
        assert!(!tx0.is_autocommit().await?);

        let tx2 = tx0.begin().await?;
        query("INSERT INTO t (id, v) VALUES (3, 0)")
            .execute(&tx2)
            .await?;
        tx2.rollback().await?;
        assert!(!tx0.is_autocommit().await?);

        tx0.commit().await?;
        assert!(conn.is_autocommit().await?);

        let ids: Vec<(i64,)> = musq::query_as("SELECT id FROM t ORDER BY id")
            .fetch_all(&conn)
            .await?;
        assert_eq!(ids, vec![(1,), (2,)]);
        Ok(())
    }

    #[tokio::test]
    async fn immediate_blocks_a_second_writer_with_busy() -> anyhow::Result<()> {
        let dir = tempfile::tempdir()?;
        let pool = wal_pool(dir.path()).await?;

        let tx = pool.begin_with(TransactionBehavior::Immediate).await?;
        let error = query("UPDATE t SET v = 1")
            .execute(&pool)
            .await
            .unwrap_err();
        let sqlite = error.as_sqlite().unwrap_or_else(|| {
            panic!("expected SQLite busy error, got {error:?}");
        });
        assert_eq!(sqlite.primary, PrimaryErrCode::Busy);
        assert_ne!(sqlite.extended, Some(ExtendedErrCode::BusySnapshot));

        tx.rollback().await?;
        Ok(())
    }

    #[tokio::test]
    async fn deferred_read_then_write_hits_busy_snapshot() -> anyhow::Result<()> {
        let dir = tempfile::tempdir()?;
        let pool = wal_pool(dir.path()).await?;

        let tx = pool.begin_with(TransactionBehavior::Deferred).await?;
        let _: i64 = query_scalar("SELECT v FROM t WHERE id = 1")
            .fetch_one(&tx)
            .await?;

        query("UPDATE t SET v = 1").execute(&pool).await?;

        let error = query("UPDATE t SET v = 2").execute(&tx).await.unwrap_err();
        let sqlite = error.as_sqlite().expect("SQLite snapshot error");
        assert_eq!(sqlite.primary, PrimaryErrCode::Busy);
        assert_eq!(sqlite.extended, Some(ExtendedErrCode::BusySnapshot));

        tx.rollback().await?;
        Ok(())
    }

    #[tokio::test]
    async fn sqlite_rollback_aborts_all_savepoints() -> anyhow::Result<()> {
        let mut conn = connection().await?;
        query("CREATE TABLE t (x INTEGER UNIQUE)")
            .execute(&conn)
            .await?;

        let mut outer = conn.begin().await?;
        query("INSERT INTO t VALUES (1)").execute(&outer).await?;
        let inner = outer.begin().await?;
        let error = query("INSERT OR ROLLBACK INTO t VALUES (1)")
            .execute(&inner)
            .await
            .unwrap_err();
        assert_eq!(
            error.as_sqlite().unwrap().primary,
            PrimaryErrCode::Constraint
        );
        assert!(inner.is_autocommit().await?);
        assert!(matches!(
            inner.commit().await,
            Err(Error::TransactionAborted)
        ));
        assert!(matches!(
            outer.rollback().await,
            Err(Error::TransactionAborted)
        ));
        assert_eq!(
            query_scalar::<i64>("SELECT COUNT(*) FROM t")
                .fetch_one(&conn)
                .await?,
            0
        );

        let tx = conn.begin().await?;
        query("INSERT INTO t VALUES (2)").execute(&tx).await?;
        tx.commit().await?;
        assert_eq!(
            query_scalar::<i64>("SELECT x FROM t")
                .fetch_one(&conn)
                .await?,
            2
        );
        Ok(())
    }

    /// SQLite rolls back the open transaction and its savepoints.
    async fn abort_transaction(conn: &Connection) {
        let error = query("INSERT OR ROLLBACK INTO t VALUES (1)")
            .execute(conn)
            .await
            .unwrap_err();
        assert_eq!(
            error.as_sqlite().expect("constraint error").primary,
            PrimaryErrCode::Constraint
        );
    }

    /// Count the rows that the connection sees outside a transaction.
    async fn count(conn: &Connection) -> anyhow::Result<i64> {
        Ok(query_scalar("SELECT COUNT(*) FROM t")
            .fetch_one(conn)
            .await?)
    }

    #[tokio::test]
    async fn a_nested_begin_does_not_hide_a_rolled_back_transaction() -> anyhow::Result<()> {
        let mut conn = connection().await?;
        query("CREATE TABLE t (x INTEGER UNIQUE)")
            .execute(&conn)
            .await?;

        let mut outer = conn.begin().await?;
        query("INSERT INTO t VALUES (1)").execute(&outer).await?;
        abort_transaction(&outer).await;
        // The caller handles the error and tries again in a savepoint.
        assert!(matches!(
            outer.begin().await,
            Err(Error::TransactionAborted)
        ));
        assert!(
            matches!(outer.commit().await, Err(Error::TransactionAborted)),
            "the first insert is lost, so the commit must not succeed"
        );
        assert_eq!(count(&conn).await?, 0);
        Ok(())
    }

    #[tokio::test]
    async fn begin_works_again_after_each_aborted_guard_has_ended() -> anyhow::Result<()> {
        let mut conn = connection().await?;
        query("CREATE TABLE t (x INTEGER UNIQUE)")
            .execute(&conn)
            .await?;

        let mut outer = conn.begin().await?;
        query("INSERT INTO t VALUES (1)").execute(&outer).await?;
        let mut middle = outer.begin().await?;
        let inner = middle.begin().await?;
        abort_transaction(&inner).await;
        // A dropped guard, a commit and a rollback each end one guard.
        drop(inner);
        assert!(matches!(
            middle.begin().await,
            Err(Error::TransactionAborted)
        ));
        assert!(matches!(
            middle.commit().await,
            Err(Error::TransactionAborted)
        ));
        assert!(matches!(
            outer.begin().await,
            Err(Error::TransactionAborted)
        ));
        assert!(matches!(
            outer.rollback().await,
            Err(Error::TransactionAborted)
        ));

        let tx = conn.begin().await?;
        query("INSERT INTO t VALUES (2)").execute(&tx).await?;
        tx.commit().await?;
        assert_eq!(count(&conn).await?, 1);
        Ok(())
    }

    #[tokio::test]
    async fn an_abandoned_commit_ends_its_aborted_guard_once() -> anyhow::Result<()> {
        let mut conn = connection().await?;
        query("CREATE TABLE t (x INTEGER UNIQUE)")
            .execute(&conn)
            .await?;

        for end_with_commit in [true, false].repeat(20) {
            let mut outer = conn.begin().await?;
            query("INSERT INTO t VALUES (1)").execute(&outer).await?;
            let inner = outer.begin().await?;
            abort_transaction(&inner).await;
            // One poll queues the command. The drop then loses its reply.
            if end_with_commit {
                inner.commit().now_or_never();
            } else {
                inner.rollback().now_or_never();
            }
            assert!(matches!(
                outer.commit().await,
                Err(Error::TransactionAborted)
            ));

            let tx = conn.begin().await?;
            assert!(!tx.is_autocommit().await?);
            tx.rollback().await?;
        }
        assert_eq!(count(&conn).await?, 0);
        Ok(())
    }

    #[tokio::test]
    async fn a_pooled_connection_begins_again_after_an_aborted_transaction_drops()
    -> anyhow::Result<()> {
        let pool = Musq::new().max_connections(1).open_in_memory().await?;
        query("CREATE TABLE t (x INTEGER UNIQUE)")
            .execute(&pool)
            .await?;

        let mut tx = pool.begin().await?;
        query("INSERT INTO t VALUES (1)").execute(&tx).await?;
        abort_transaction(&tx).await;
        assert!(matches!(tx.begin().await, Err(Error::TransactionAborted)));
        drop(tx);

        let tx = pool.begin().await?;
        query("INSERT INTO t VALUES (2)").execute(&tx).await?;
        tx.commit().await?;
        assert_eq!(
            query_scalar::<i64>("SELECT x FROM t")
                .fetch_one(&pool)
                .await?,
            2
        );
        Ok(())
    }

    #[tokio::test]
    async fn multi_statement_stream_stops_after_rollback_error() -> anyhow::Result<()> {
        let mut conn = connection().await?;
        query("CREATE TABLE t (x INTEGER UNIQUE)")
            .execute(&conn)
            .await?;

        let tx = conn.begin().await?;
        query("INSERT INTO t VALUES (1)").execute(&tx).await?;
        let error = query("INSERT OR ROLLBACK INTO t VALUES (1); INSERT INTO t VALUES (99)")
            .execute(&tx)
            .await
            .unwrap_err();
        assert_eq!(
            error.as_sqlite().unwrap().primary,
            PrimaryErrCode::Constraint
        );
        assert!(tx.is_autocommit().await?);
        assert!(matches!(
            tx.rollback().await,
            Err(Error::TransactionAborted)
        ));
        assert_eq!(
            query_scalar::<i64>("SELECT COUNT(*) FROM t")
                .fetch_one(&conn)
                .await?,
            0
        );
        Ok(())
    }

    #[tokio::test]
    async fn pool_transaction_preserves_original_error_after_sqlite_rollback() -> anyhow::Result<()>
    {
        let dir = tempfile::tempdir()?;
        let pool = wal_pool(dir.path()).await?;
        query("CREATE TABLE unique_vals (x INTEGER UNIQUE)")
            .execute(&pool)
            .await?;

        let error = pool
            .transaction(async |tx| {
                query("INSERT INTO unique_vals VALUES (1)")
                    .execute(&**tx)
                    .await?;
                query("INSERT OR ROLLBACK INTO unique_vals VALUES (1)")
                    .execute(&**tx)
                    .await?;
                Ok::<_, Error>(())
            })
            .await
            .unwrap_err();
        assert_eq!(
            error
                .as_sqlite()
                .expect("Transaction::run must preserve the triggering SQLite error")
                .primary,
            PrimaryErrCode::Constraint
        );

        // Subsequent transactions must still start cleanly with BEGIN IMMEDIATE
        // (not SAVEPOINT from a leaked depth).
        pool.transaction(async |tx| {
            query("INSERT INTO unique_vals VALUES (2)")
                .execute(&**tx)
                .await?;
            Ok::<_, Error>(())
        })
        .await?;
        assert_eq!(
            query_scalar::<i64>("SELECT x FROM unique_vals")
                .fetch_one(&pool)
                .await?,
            2
        );
        Ok(())
    }

    #[tokio::test]
    async fn raise_rollback_in_database_write_keeps_writer_healthy_and_uses_begin_immediate()
    -> anyhow::Result<()> {
        let dir = tempfile::tempdir()?;
        let path = dir.path().join("writer_rollback.sqlite");
        let db = Database::open(&path, DatabaseOptions::new()).await?;

        db.write(async |tx| {
            query("CREATE TABLE items (x INTEGER NOT NULL)")
                .execute(&**tx)
                .await?;
            query(
                "CREATE TRIGGER reject_negative BEFORE INSERT ON items
                 WHEN NEW.x < 0
                 BEGIN SELECT RAISE(ROLLBACK, 'negative value rejected'); END",
            )
            .execute(&**tx)
            .await?;
            Ok::<_, Error>(())
        })
        .await?;

        // Trigger a non-interrupt SQLite auto-rollback inside Database::write.
        // The single writer thread must reconcile depth instead of panicking or
        // leaking transaction_depth.
        let error = db
            .write(async |tx| {
                query("INSERT INTO items VALUES (1)").execute(&**tx).await?;
                query("INSERT INTO items VALUES (-1)")
                    .execute(&**tx)
                    .await?;
                Ok::<_, Error>(())
            })
            .await
            .unwrap_err();
        assert_eq!(
            error.as_sqlite().expect("trigger error").primary,
            PrimaryErrCode::Constraint
        );
        assert_eq!(
            query_scalar::<i64>("SELECT COUNT(*) FROM items")
                .fetch_one(db.pool())
                .await?,
            0
        );

        // Verify the writer is still healthy and its next write uses BEGIN
        // IMMEDIATE (holding a write lock before executing SQL so a second
        // connection hits BUSY).
        let other = Musq::new()
            .busy_timeout(Duration::from_millis(0))
            .max_connections(1)
            .open(&path)
            .await?;
        let other_writer = other.clone();
        db.write(async move |tx| {
            assert_eq!(tx.transaction_state().await?, TxnState::Write);
            let busy = query("INSERT INTO items VALUES (99)")
                .execute(&other_writer)
                .await
                .unwrap_err();
            assert_eq!(
                busy.as_sqlite().expect("concurrent writer busy").primary,
                PrimaryErrCode::Busy
            );
            query("INSERT INTO items VALUES (2)").execute(&**tx).await?;
            Ok::<_, Error>(())
        })
        .await?;

        assert_eq!(
            query_scalar::<i64>("SELECT x FROM items")
                .fetch_one(db.pool())
                .await?,
            2
        );
        other.close().await;
        db.close().await?;
        Ok(())
    }
}
