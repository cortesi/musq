//! Physical space accounting on one trusted read transaction.

use std::{fs, io::ErrorKind, path::Path};

use super::sidecar_path;
use crate::{Connection, Error, Result, Transaction, TxnState, query, query_scalar};

/// Role of a physical B-tree.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum TreeKind {
    /// A table, including the primary tree of a WITHOUT ROWID table.
    Table,
    /// An index created with CREATE INDEX.
    Index,
    /// An index created to enforce a key constraint.
    AutomaticIndex,
}

/// Space occupied by one table or index, including its overflow pages.
#[derive(Debug, PartialEq, Eq)]
pub struct TreeStorage {
    /// SQLite name of the tree.
    pub name: String,
    /// Owning table. For table trees this equals the tree name.
    pub table: String,
    /// Table or index origin.
    pub kind: TreeKind,
    /// Number of pages in this tree.
    pub page_count: u64,
    /// Total bytes in these pages, including headers and unused space.
    pub allocated_bytes: u64,
    /// Bytes holding record payloads.
    pub payload_bytes: u64,
    /// Unused space within the allocated pages.
    pub unused_bytes: u64,
}

/// Space used by the main database. File lengths are independent samples
/// and can change while the logical snapshot stays fixed.
#[derive(Debug, PartialEq, Eq)]
pub struct StorageReport {
    /// Bytes per SQLite page.
    pub page_size: u64,
    /// Snapshot pages, including free pages and SQLite bookkeeping pages.
    pub page_count: u64,
    /// Pages on the freelist, outside all B-trees.
    pub free_pages: u64,
    /// Main file length, or None for an in-memory database.
    pub main_file_bytes: Option<u64>,
    /// WAL file length if present. This can include reused or uncommitted
    /// frames.
    pub wal_bytes: Option<u64>,
    /// One entry per physical tree in name order, including sqlite_schema.
    pub trees: Vec<TreeStorage>,
}

impl StorageReport {
    /// Inspect a trusted database in a deferred read transaction.
    ///
    /// This scans every B-tree with SQLite's dbstat module. Keep the report
    /// and its connection separate from the sandbox. A file can contain
    /// pointer map pages that belong to neither a tree nor the freelist.
    pub async fn read(tx: &mut Transaction<&mut Connection>) -> Result<Self> {
        let conn = &**tx;
        // Pin the database before resolving the eponymous module. A stored
        // table or view of the same name could supply false statistics.
        let collision: bool = query_scalar(
            "SELECT EXISTS(SELECT 1 FROM main.sqlite_schema
             WHERE name = 'dbstat' COLLATE NOCASE AND type IN ('table','view'))",
        )
        .fetch_one(conn)
        .await?;
        if collision {
            return Err(Error::Protocol("dbstat name is in use".into()));
        }
        if conn.is_autocommit().await? || conn.transaction_state().await? != TxnState::Read {
            return Err(Error::Protocol(
                "storage report requires a read transaction".into(),
            ));
        }
        let page_size = query_scalar("PRAGMA main.page_size")
            .fetch_one(conn)
            .await?;
        let page_count = query_scalar("PRAGMA main.page_count")
            .fetch_one(conn)
            .await?;
        let free_pages = query_scalar("PRAGMA main.freelist_count")
            .fetch_one(conn)
            .await?;
        let trees = query(
            "SELECT d.name, d.pageno, d.pgsize, d.payload, d.unused,
                    s.tbl_name, s.type, s.sql IS NULL AS implicit
             FROM main.dbstat('main') AS d
             LEFT JOIN main.sqlite_schema AS s ON s.name = d.name AND s.rootpage > 0
             WHERE d.aggregate = 1 ORDER BY d.name",
        )
        .try_map(|row| {
            let name: String = row.get_value("name")?;
            let (table, kind) = if name == "sqlite_schema" {
                (name.clone(), TreeKind::Table)
            } else {
                let kind = match row.get_value::<&str>("type")? {
                    "table" => TreeKind::Table,
                    "index" if row.get_value("implicit")? => TreeKind::AutomaticIndex,
                    "index" => TreeKind::Index,
                    _ => return Err(Error::Protocol("unknown B-tree owner".into())),
                };
                (row.get_value("tbl_name")?, kind)
            };
            Ok(TreeStorage {
                name,
                table,
                kind,
                page_count: row.get_value("pageno")?,
                allocated_bytes: row.get_value("pgsize")?,
                payload_bytes: row.get_value("payload")?,
                unused_bytes: row.get_value("unused")?,
            })
        })
        .fetch_all(conn)
        .await?;
        let (main_file_bytes, wal_bytes) = file_sizes(conn).await?;
        Ok(Self {
            page_size,
            page_count,
            free_pages,
            main_file_bytes,
            wal_bytes,
            trees,
        })
    }
}

/// Take lengths from the path SQLite reports for the main database. No
/// checkpoint is needed and no sidecar contributes to the logical page count.
async fn file_sizes(conn: &Connection) -> Result<(Option<u64>, Option<u64>)> {
    for row in query("PRAGMA database_list").fetch_all(conn).await? {
        if row.get_value::<&str>("name")? == "main" {
            let file: &str = row.get_value("file")?;
            if file.is_empty() {
                return Ok((None, None));
            }
            let main = fs::metadata(file)?.len();
            let wal = match fs::metadata(sidecar_path(Path::new(file), "-wal")) {
                Ok(meta) => Some(meta.len()),
                Err(error) if error.kind() == ErrorKind::NotFound => None,
                Err(error) => return Err(error.into()),
            };
            return Ok((Some(main), wal));
        }
    }
    Err(Error::Protocol("missing main database".into()))
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::{JournalMode, Musq, TransactionBehavior};

    #[tokio::test]
    async fn empty_memory_database_has_no_physical_files() -> Result<()> {
        let mut conn = Connection::connect_with(&Musq::new()).await?;
        let mut tx = conn.begin_with(TransactionBehavior::Deferred).await?;
        let report = StorageReport::read(&mut tx).await?;
        assert!(report.trees.is_empty());
        assert_eq!(report.page_count, 0);
        assert_eq!(report.free_pages, 0);
        assert_eq!(report.main_file_bytes, None);
        assert_eq!(report.wal_bytes, None);
        Ok(())
    }

    #[tokio::test]
    async fn rejects_a_shadowed_dbstat_module() -> Result<()> {
        let mut conn = Connection::connect_with(&Musq::new()).await?;
        query("CREATE TABLE DbStat(name, pageno)")
            .execute(&conn)
            .await?;
        let mut tx = conn.begin_with(TransactionBehavior::Deferred).await?;
        assert!(matches!(
            StorageReport::read(&mut tx).await,
            Err(Error::Protocol(_))
        ));
        Ok(())
    }

    #[tokio::test]
    async fn accounts_for_indexes_free_pages_and_wal_separately() -> anyhow::Result<()> {
        let dir = tempfile::tempdir()?;
        let file = dir.path().join("metrics.db");
        let pool = Musq::new()
            .create_if_missing(true)
            .journal_mode(JournalMode::Wal)
            .page_size(1024)
            .open(&file)
            .await?;
        let writer = pool.acquire().await?;
        let mut reader = pool.acquire().await?;
        query(
            "CREATE TABLE records(id INTEGER PRIMARY KEY, label TEXT UNIQUE, data BLOB);
               CREATE INDEX labels ON records(lower(label));
               CREATE TABLE retired(data BLOB);
               INSERT INTO retired VALUES(zeroblob(24000));
               DROP TABLE retired;",
        )
        .execute(&*writer)
        .await?;
        let mut tx = reader.begin_with(TransactionBehavior::Deferred).await?;
        let empty = StorageReport::read(&mut tx).await?;
        query("INSERT INTO records VALUES(1,'first',zeroblob(8192))")
            .execute(&*writer)
            .await?;
        let pinned = StorageReport::read(&mut tx).await?;
        assert_eq!(empty.trees, pinned.trees);
        assert_eq!(empty.free_pages, pinned.free_pages);
        tx.rollback().await?;

        let mut tx = reader.begin_with(TransactionBehavior::Deferred).await?;
        let full = StorageReport::read(&mut tx).await?;
        assert!(full.free_pages < empty.free_pages && full.free_pages > 0);
        assert_eq!(full.page_size, 1024);
        assert_eq!(full.main_file_bytes, Some(fs::metadata(&file)?.len()));
        assert_eq!(
            full.wal_bytes,
            Some(fs::metadata(sidecar_path(&file, "-wal"))?.len())
        );
        assert!(full.wal_bytes.unwrap() > 0);
        assert_eq!(full.trees.len(), 4);
        assert_eq!(
            full.trees.iter().map(|tree| tree.page_count).sum::<u64>() + full.free_pages,
            full.page_count
        );
        for tree in &full.trees {
            assert_eq!(tree.allocated_bytes, tree.page_count * full.page_size);
            assert!(tree.unused_bytes + tree.payload_bytes <= tree.allocated_bytes);
            if tree.name != "sqlite_schema" {
                assert_eq!(tree.table, "records");
            }
            match tree.name.as_str() {
                "records" => {
                    assert_eq!(tree.kind, TreeKind::Table);
                    assert!(tree.payload_bytes >= 8192);
                }
                "labels" => assert_eq!(tree.kind, TreeKind::Index),
                "sqlite_schema" => assert_eq!(tree.kind, TreeKind::Table),
                _ => assert_eq!(tree.kind, TreeKind::AutomaticIndex),
            }
        }
        tx.rollback().await?;
        drop((reader, writer));
        pool.close().await;
        Ok(())
    }
}
