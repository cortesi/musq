use std::sync::{
    Arc,
    atomic::{AtomicUsize, Ordering},
};

use hashlink::lru_cache::LruCache;

use crate::{Result, sqlite::statement::CompoundStatement};

/// Default capacity for [`StatementCache`].
pub const DEFAULT_CAPACITY: usize = 1024;

/// A cache for prepared statements. When full, the least recently used
/// statement gets removed.
#[derive(Debug)]
pub struct StatementCache {
    /// LRU cache keyed by SQL string.
    inner: LruCache<String, CompoundStatement>,
    /// Publish size when the cache changes, before a stream can yield a row.
    pub(crate) size: Arc<AtomicUsize>,
}

impl StatementCache {
    /// Create a new cache with the given `capacity`.
    pub fn new(capacity: usize) -> Self {
        Self {
            inner: LruCache::new(capacity),
            size: Arc::default(),
        }
    }

    /// Get a cached statement for the given query, preparing it if needed.
    pub fn get(&mut self, query: &str) -> Result<&mut CompoundStatement> {
        let exists = self.inner.contains_key(query);
        if !exists {
            let statement = CompoundStatement::new(query)?;
            self.inner.insert(query.to_owned(), statement);
            self.size.store(self.inner.len(), Ordering::Release);
        }
        let statement = self
            .inner
            .get_mut(query)
            .expect("statement was just inserted");
        if exists {
            // as this statement has been executed before, we reset before
            // continuing
            statement.reset()?;
        }
        Ok(statement)
    }

    /// Clear all cached statements from the cache.
    pub fn clear(&mut self) {
        self.inner.clear();
        self.size.store(0, Ordering::Release);
    }
}

#[cfg(test)]
mod tests {
    use futures_util::TryStreamExt;

    use super::*;
    use crate::{Connection, Musq, query, query_as};

    #[tokio::test]
    async fn test_cached_statement_reused_with_different_args() -> anyhow::Result<()> {
        let conn = Connection::connect_with(&Musq::new()).await?;

        let initial = conn.cached_statements_size();

        let (v1,): (i32,) = query_as("SELECT ?1").bind(1_i32).fetch_one(&conn).await?;
        assert_eq!(v1, 1);
        assert_eq!(conn.cached_statements_size(), initial + 1);

        let (v2,): (i32,) = query_as("SELECT ?1").bind(5_i32).fetch_one(&conn).await?;
        assert_eq!(v2, 5);
        assert_eq!(conn.cached_statements_size(), initial + 1);

        conn.clear_cached_statements().await?;
        assert_eq!(conn.cached_statements_size(), 0);

        Ok(())
    }

    #[tokio::test]
    async fn cache_size_is_current_before_the_first_row_arrives() -> anyhow::Result<()> {
        let conn = Connection::connect_with(&Musq::new().row_buffer_size(1)).await?;
        let initial = conn.cached_statements_size();
        let mut rows = query("VALUES (1),(2),(3)").fetch(&conn);
        assert!(rows.try_next().await?.is_some());
        // The worker cannot have sent the final row on a one-slot channel.
        assert_eq!(conn.cached_statements_size(), initial + 1);
        drop(rows);
        conn.close().await?;
        Ok(())
    }

    #[tokio::test]
    async fn test_statement_cache_get_returns_same_statement() -> anyhow::Result<()> {
        let mut cache = StatementCache::new(DEFAULT_CAPACITY);

        let ptr_first: *const CompoundStatement = {
            let stmt = cache.get("SELECT 1")?;
            stmt as *const _
        };
        let ptr_second: *const CompoundStatement = {
            let stmt = cache.get("SELECT 1")?;
            stmt as *const _
        };

        assert_eq!(ptr_first, ptr_second);

        Ok(())
    }

    #[tokio::test]
    async fn zero_statement_cache_capacity_is_rejected() {
        let conn_err = Connection::connect_with(&Musq::new().statement_cache_capacity(0))
            .await
            .expect_err("zero statement_cache_capacity must be rejected");
        assert!(
            matches!(conn_err, crate::Error::Configuration(ref msg) if msg.contains("statement_cache_capacity")),
            "unexpected error: {conn_err:?}"
        );

        let pool_err = Musq::new()
            .statement_cache_capacity(0)
            .open_in_memory()
            .await
            .expect_err("zero statement_cache_capacity must be rejected for pools");
        assert!(
            matches!(pool_err, crate::Error::Configuration(ref msg) if msg.contains("statement_cache_capacity")),
            "unexpected error: {pool_err:?}"
        );
    }
}
