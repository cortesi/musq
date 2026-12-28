//! Integration tests for musq.

mod support;

#[cfg(test)]
mod tests {
    use std::sync::Arc;

    use musq::{ActionCode, AuthResult, Connection, Error, Musq, query, query_scalar};
    use tokio::time::{Duration, sleep};

    use crate::support::connection;

    #[tokio::test]
    async fn basic_statement_flow() -> anyhow::Result<()> {
        let conn = connection().await?;

        query("CREATE TABLE t (id INTEGER PRIMARY KEY, val TEXT)")
            .execute(&conn)
            .await?;

        conn.prepare("INSERT INTO t (val) VALUES (?1)").await?;
        query("INSERT INTO t (val) VALUES (?1)")
            .bind("hello")
            .execute(&conn)
            .await?;

        let count: i64 = query_scalar("SELECT COUNT(*) FROM t")
            .fetch_one(&conn)
            .await?;
        assert_eq!(count, 1);

        Ok(())
    }

    #[tokio::test]
    async fn close_waits_for_the_worker_when_optimize_fails() -> anyhow::Result<()> {
        // Without the wait, the worker can still win the race, so try often.
        for _ in 0..64 {
            let conn = Connection::connect_with(&Musq::new().optimize_on_close(true)).await?;
            let open = Arc::new(());
            let watch = Arc::downgrade(&open);
            conn.set_authorizer(move |action, _, _, _, _| {
                let _open = &open;
                if action == ActionCode::Pragma {
                    AuthResult::Deny
                } else {
                    AuthResult::Ok
                }
            })
            .await?;

            let error = conn.close().await.expect_err("optimize is denied");
            assert!(matches!(error, Error::Sqlite(_)), "{error:?}");
            // The worker drops the authorizer when it closes the connection.
            assert!(
                watch.upgrade().is_none(),
                "close returned with an open connection"
            );
        }
        Ok(())
    }

    #[tokio::test]
    async fn retry_on_busy_lock() -> anyhow::Result<()> {
        let pool = Musq::new().max_connections(2).open_in_memory().await?;
        let c1 = pool.acquire().await?;
        let c2 = pool.acquire().await?;

        query("CREATE TABLE t (val TEXT)").execute(&c1).await?;

        query("BEGIN IMMEDIATE").execute(&c1).await?;

        let insert = tokio::spawn(async move {
            query("INSERT INTO t (val) VALUES ('foo')")
                .execute(&c2)
                .await
        });

        // SQLite's built-in busy_timeout runs inside C without a readiness
        // callback; wait briefly so c2 enters busy-wait, then verify it is
        // still blocked before COMMIT.
        sleep(Duration::from_millis(100)).await;
        assert!(
            !insert.is_finished(),
            "INSERT should still be waiting on c1's write lock before COMMIT"
        );
        query("COMMIT").execute(&c1).await?;

        insert.await??;

        let conn = pool.acquire().await?;
        let count: i64 = query_scalar("SELECT COUNT(*) FROM t")
            .fetch_one(&conn)
            .await?;
        assert_eq!(count, 1);

        Ok(())
    }
}
