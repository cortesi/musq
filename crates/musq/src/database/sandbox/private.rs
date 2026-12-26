//! Populate private tables before installing the views of one reader.

use std::collections::BTreeMap;

use super::{PrimaryErrCode, QuerySurface, declarations, verify_snapshot};
use crate::{
    Connection, Result, SandboxWork, WorkResource, database::surface::invalid, query, query_as,
};

/// Bound both TEMP data pages and implicit indexes.
pub(super) async fn bound_pages(conn: &Connection, work: &SandboxWork) -> Result<()> {
    let (size,): (u64,) = query_as("PRAGMA temp.page_size").fetch_one(conn).await?;
    let pages = work
        .limits()
        .temp_bytes
        .checked_div(size)
        .filter(|n| *n > 0)
        .ok_or_else(|| work.fail(WorkResource::TempBytes))?;
    let (actual,): (u64,) = query_as(&format!("PRAGMA temp.max_page_count={pages}"))
        .fetch_one(conn)
        .await?;
    if actual > pages {
        return Err(work.fail(WorkResource::TempBytes));
    }

    Ok(())
}

/// Check that the host leaves the pinned reader and TEMP schema intact.
async fn version(conn: &Connection) -> Result<i64> {
    verify_snapshot(conn).await?;
    let (version,): (i64,) = query_as("PRAGMA temp.schema_version")
        .fetch_one(conn)
        .await?;
    Ok(version)
}

/// A failed load discards this fresh reader and all rows already inserted.
pub(super) async fn load(
    conn: &Connection,
    surface: &QuerySurface,
) -> Result<BTreeMap<String, [u8; 32]>> {
    let mut digests = BTreeMap::new();
    for table in declarations::active(surface)
        .into_iter()
        .flat_map(|d| &d.private_tables)
    {
        let work = conn.sandbox_work()?;
        work.check()?;
        if digests.is_empty() {
            bound_pages(conn, &work).await?;
        }
        work.charge_input(table.ddl.len() as u64)?;
        let mut rows = table.rows(&work);
        query("PRAGMA query_only = ON").execute(conn).await?;
        let before = version(conn).await?;
        (table.load)(conn, &work, &mut rows).await?;
        work.check()?;
        if version(conn).await? != before {
            return Err(invalid());
        }
        query("PRAGMA query_only = OFF").execute(conn).await?;
        let name = table.name.to_ascii_lowercase();
        let table = table.clone();
        let digest = conn
            .worker
            .batch(move |session| table.install(session, rows))
            .await
            .map_err(|err| {
                if err
                    .as_sqlite()
                    .is_some_and(|e| e.primary == PrimaryErrCode::Full)
                {
                    work.fail(WorkResource::TempBytes)
                } else {
                    err
                }
            })?;
        digests.insert(name, digest);
    }
    Ok(digests)
}
