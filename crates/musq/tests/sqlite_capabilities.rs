//! Integration tests for the bundled SQLite runtime policy.

#[cfg(test)]
mod tests {
    use musq::{BUNDLED_SQLITE_VERSION, Musq, query, query_as, query_scalar};

    #[tokio::test]
    async fn bundled_sqlite_version_and_compile_options_are_active() -> anyhow::Result<()> {
        let pool = Musq::new().open_in_memory().await?;
        let info = pool.runtime_info().await?;
        assert_eq!(info.version, BUNDLED_SQLITE_VERSION);

        for option in [
            "ENABLE_COLUMN_METADATA",
            "ENABLE_DBSTAT_VTAB",
            "ENABLE_FTS5",
            "ENABLE_RTREE",
            "ENABLE_STAT4",
            "THREADSAFE=1",
        ] {
            assert!(
                info.compile_options.iter().any(|value| value == option),
                "bundled SQLite compile option {option} missing from {info:#?}"
            );
        }

        pool.close().await;
        Ok(())
    }

    #[tokio::test]
    async fn bundled_sqlite_indexes_and_measures_data() -> anyhow::Result<()> {
        let pool = Musq::new().open_in_memory().await?;
        query(
            "CREATE VIRTUAL TABLE docs USING fts5(body);
             INSERT INTO docs VALUES ('alpha beta'), ('beta');
             CREATE VIRTUAL TABLE spans USING rtree(id, lo, hi);
             INSERT INTO spans VALUES (1, 1, 2), (2, 3, 4);
             CREATE TABLE items (label TEXT);
             CREATE INDEX labels ON items(label);
             INSERT INTO items VALUES ('one'), ('two');
             ANALYZE items;",
        )
        .execute(&pool)
        .await?;
        let results: (String, i64) = query_as(
            "SELECT json_extract(json_array(body), '$[0]'), id
               FROM docs JOIN spans ON spans.id = docs.rowid
              WHERE docs MATCH 'alpha' AND lo <= 2 AND hi >= 2",
        )
        .fetch_one(&pool)
        .await?;
        assert_eq!(results, ("alpha beta".to_owned(), 1));

        let samples: i64 = query_scalar("SELECT count(*) FROM sqlite_stat4 WHERE idx = 'labels'")
            .fetch_one(&pool)
            .await?;
        assert!(samples > 0);
        let bytes: i64 = query_scalar("SELECT sum(pgsize) FROM dbstat WHERE name = 'labels'")
            .fetch_one(&pool)
            .await?;
        assert!(bytes > 0);
        pool.close().await;
        Ok(())
    }
}
