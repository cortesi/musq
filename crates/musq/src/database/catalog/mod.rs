//! Inventory of a pinned main schema. Only the host can supply executable DDL.

use std::{collections::BTreeMap, fs::canonicalize, path::Path};

use super::{
    ensure_no_live_wal,
    module::{self, SchemaObject},
    sandbox::{is_builtin_table_function, is_forbidden_catalog_table},
    surface::QuerySurface,
};
use crate::{
    Connection, Error, Musq, Result, SandboxError, SandboxLimits, SandboxRejection, Transaction,
    TransactionBehavior, TxnState, query, sql_tokens, sqlite::connection::worker::WorkerSession,
};

/// SQLite metadata for tables, keys and indexes.
pub(super) mod table;
#[cfg(test)]
mod tests;

/// Only a module surface can interpret the host's registry.
#[derive(Clone, Copy)]
pub(super) enum CatalogSource {
    /// Inspect ordinary tables including uncommitted changes by the writer.
    Writer,
    /// Inventory an ordinary file. A reserved name gives no authority.
    File,
    /// Verify the registry and resolve ownership on a host database.
    Modules,
}

/// Maximum combined bytes in the stored schema rows and in a trusted script.
const SCHEMA_BYTES: usize = 512 * 1024;
/// Maximum bytes in a stored row, including type, name, target and SQL.
const DECLARATION_BYTES: usize = 64 * 1024;
/// Maximum number of registered owners in a catalog.
const MAX_OWNERS: usize = 1024;

/// Objects to compare with trusted declarations.
#[derive(Debug, Clone, Copy)]
pub enum DdlScope<'a> {
    /// Check the complete main schema, including host metadata.
    Database,
    /// Check a registered module, its views and all attached indexes and
    /// triggers.
    Module {
        /// Exact registry identifier.
        id: &'a str,
        /// Namespace from the host's module declaration.
        table_prefix: &'a str,
    },
}

/// Registered namespace. The host selects the trusted version independently.
#[derive(Debug, PartialEq, Eq)]
pub(super) struct RegisteredModule {
    /// Table namespace from the registry.
    pub(super) table_prefix: String,
    /// Installed schema version.
    pub(super) schema_version: u32,
}

/// Physical inventory of one main database snapshot.
///
/// The inventory is private. Stored SQL and module records are untrusted data.
/// A successful comparison does not grant access to any table.
pub struct SchemaCatalog {
    /// Verified before inventory. Apply the same profile to trusted DDL.
    limits: SandboxLimits,
    /// Tables and views keyed by their SQLite names.
    pub(super) tables: BTreeMap<String, table::Table>,
    /// Stored declarations including triggers and implicit indexes.
    objects: Vec<SchemaObject>,
    /// Registered modules by identifier.
    pub(super) modules: BTreeMap<String, RegisteredModule>,
}

impl SchemaCatalog {
    /// Rule out a declared collation before inferring a bound on matches.
    pub(super) fn default_collation(&self) -> bool {
        self.objects
            .iter()
            .filter_map(|obj| obj.sql.as_deref())
            .all(|sql| {
                sql_tokens(sql).all(|t| t.is_ok_and(|t| !t.text.eq_ignore_ascii_case("collate")))
            })
    }

    /// Open a dedicated read-only file connection for trusted catalog work.
    ///
    /// SQLite applies the limits before reading the schema. Use
    /// [`SandboxLimits::ordinary_file`] for files without a known host schema.
    /// Begin a transaction with [`Connection::begin`] and pass it to
    /// [`Self::read`]. Never give this connection to a sandbox caller.
    pub async fn open_reader(path: impl AsRef<Path>, limits: SandboxLimits) -> Result<Connection> {
        Self::connect_reader(path.as_ref(), limits, false).await
    }

    /// Open a standalone archive for trusted catalog work without creating
    /// WAL or shared-memory files. The caller must keep the archive unchanged
    /// until the connection closes.
    ///
    /// This uses the limits and deferred transactions of [`Self::open_reader`].
    /// It refuses a database with a `-wal` or `-shm` file because SQLite reads
    /// only the main file in immutable mode.
    pub async fn open_immutable_reader(
        path: impl AsRef<Path>,
        limits: SandboxLimits,
    ) -> Result<Connection> {
        let path = canonicalize(path)?;
        ensure_no_live_wal(&path)?;
        Self::connect_reader(&path, limits, true).await
    }

    /// Apply one opening profile to live files and standalone archives.
    async fn connect_reader(
        path: &Path,
        limits: SandboxLimits,
        immutable: bool,
    ) -> Result<Connection> {
        Connection::connect_with(
            &Musq::new()
                .filename(path)
                .read_only(true)
                .immutable(immutable)
                .sandbox_limits(limits)
                .default_transaction_behavior(TransactionBehavior::Deferred),
        )
        .await
    }

    /// Pin the main database and inspect it before installing temporary views.
    ///
    /// Use the transaction from [`Self::open_reader`] or
    /// [`Self::open_immutable_reader`] for all dependent reads.
    /// A connection without the opening profile or with changed limits is
    /// refused.
    pub async fn read(tx: &mut Transaction<&mut Connection>) -> Result<Self> {
        Self::read_pinned(tx, CatalogSource::Modules).await
    }

    /// Also support hosts which own the transaction on a dedicated connection.
    pub(super) async fn read_pinned(conn: &Connection, source: CatalogSource) -> Result<Self> {
        let limits = conn.sandbox_limits.ok_or_else(reject)?;
        conn.worker
            .batch(move |session| read_pinned_sync(session, limits, source))
            .await
    }

    /// Project the ordinary user tables in this snapshot. Include generated
    /// columns. Omit stored views, virtual and shadow tables, host metadata
    /// and names reserved for SQLite and sandbox table functions.
    ///
    /// Each table has its own declaration so that [`QuerySurface::select`]
    /// can drop all reads of an excluded table.
    pub fn default_surface(&self) -> Result<QuerySurface> {
        let mut surface = QuerySurface::new();
        for (name, info) in &self.tables {
            if info.kind != table::Kind::Table
                || is_forbidden_catalog_table(name)
                || is_builtin_table_function(name)
            {
                continue;
            }
            let columns = info
                .columns
                .iter()
                .filter(|column| column.kind != table::ColumnKind::Hidden)
                .map(|column| column.name.as_str());
            let declaration = QuerySurface::builder()
                .table(name)
                .columns(columns)
                .build()?;
            surface.merge(&declaration)?;
        }
        Ok(surface)
    }

    /// Freeze only the requested table shapes. Future resolutions share
    /// the pinned catalog with the authorizer and never add new names.
    pub(super) fn file_surface(mut self, selection: Option<&[String]>) -> Result<QuerySurface> {
        let mut surface = self.default_surface()?;
        if let Some(names) = selection {
            let names: Vec<_> = names.iter().map(String::as_str).collect();
            surface = surface.select(&names)?;
        }
        let mut expected = Vec::with_capacity(surface.allowed_views.len());
        for name in &surface.allowed_views {
            let table = self.tables.remove(name).ok_or_else(reject)?;
            expected.push((name.clone(), table.columns));
        }
        let original = surface.clone();
        Ok(
            surface.with_catalog_resolver(CatalogSource::File, move |_, catalog, _| {
                let valid = expected.iter().all(|(name, columns)| {
                    catalog.tables.get(name).is_some_and(|current| {
                        current.kind == table::Kind::Table && &current.columns == columns
                    })
                });
                let resolved = if valid {
                    Ok(original.clone())
                } else {
                    Err(reject())
                };
                Box::pin(async move { resolved })
            }),
        )
    }

    /// Resolve a table prefix without treating a registry claim as authority.
    pub(super) fn owner(&self, name: &str) -> Option<&str> {
        self.modules.iter().find_map(|(id, record)| {
            module::starts_with_ascii_ci(name, &record.table_prefix).then_some(id.as_str())
        })
    }

    /// Compare the selected schema with a script from the trusted host.
    ///
    /// Execute the script only in a fresh private memory database. Never supply
    /// SQL read from the file. The host chooses the expected version. Changes
    /// to comments and whitespace between tokens are permitted.
    pub async fn verify_ddl(&self, scope: DdlScope<'_>, trusted_ddl: &str) -> Result<()> {
        if trusted_ddl.len() > SCHEMA_BYTES {
            return Err(too_large());
        }
        if let DdlScope::Module { id, table_prefix } = scope {
            module::validate_module_identity(id, table_prefix)?;
            if !self
                .modules
                .get(id)
                .is_some_and(|record| record.table_prefix.eq_ignore_ascii_case(table_prefix))
            {
                return Err(reject());
            }
        }
        let mut conn = Connection::connect_with(&Musq::new().sandbox_limits(self.limits)).await?;
        query(trusted_ddl).execute(&conn).await?;
        let mut tx = conn.begin_with(TransactionBehavior::Deferred).await?;
        let expected = Self::read(&mut tx).await?;
        tx.rollback().await?;
        conn.close().await?;
        self.compare(scope, &expected)
    }

    /// Compare ordered inventories. A module cannot omit attached objects by
    /// choosing names outside its namespace.
    fn compare(&self, scope: DdlScope<'_>, expected: &Self) -> Result<()> {
        let mut actual = self.objects.iter().filter(|obj| scope.includes(obj));
        for obj in &expected.objects {
            if let DdlScope::Module { id, table_prefix } = scope {
                module::check_object_ownership(id, table_prefix, obj, "declared")?;
                if obj.name.eq_ignore_ascii_case("sqlite_sequence") {
                    continue;
                }
            }
            let Some(found) = actual.next() else {
                return Err(reject());
            };
            if found.obj_type != obj.obj_type
                || found.name != obj.name
                || found.tbl_name != obj.tbl_name
                || !equal_sql(found.sql.as_deref(), obj.sql.as_deref())?
                || (obj.obj_type == "table"
                    && self.tables.get(&obj.name) != expected.tables.get(&obj.name))
            {
                return Err(reject());
            }
        }
        if actual.next().is_some() {
            return Err(reject());
        }
        Ok(())
    }
}

impl DdlScope<'_> {
    /// Match names as SQLite does. Check targets separately to catch a
    /// foreign trigger or index attached to an owned table or view.
    fn includes(self, obj: &SchemaObject) -> bool {
        let Self::Module { table_prefix, .. } = self else {
            return true;
        };
        module::starts_with_ascii_ci(&obj.name, table_prefix)
            || module::starts_with_ascii_ci(&obj.tbl_name, table_prefix)
            || (matches!(obj.obj_type.as_str(), "view" | "trigger")
                && module::starts_with_ascii_ci(&obj.tbl_name, "v_")
                && module::starts_with_ascii_ci(&obj.tbl_name[2..], table_prefix))
    }
}

/// Read the full pinned catalog synchronously on the worker thread.
pub(super) fn read_pinned_sync(
    session: &mut WorkerSession,
    limits: SandboxLimits,
    source: CatalogSource,
) -> Result<SchemaCatalog> {
    // SQLite skips persistent triggers on a read-only open. Count their
    // stored declarations against the same limit as loaded objects.
    checked_limits_sync(session, limits)?;
    let max_objects = usize::try_from(limits.schema_objects).map_err(|_| too_large())?;
    let max_objects_i64 = i64::try_from(max_objects).map_err(|_| too_large())?;
    let (count, total, largest) = session.query_oneshot_sync(
        "SELECT count(*), coalesce(sum(bytes), 0), coalesce(max(bytes), 0)
         FROM (SELECT coalesce(octet_length(type), 0) + coalesce(octet_length(name), 0)
                    + coalesce(octet_length(tbl_name), 0) + coalesce(octet_length(sql), 0) AS bytes
               FROM main.sqlite_schema LIMIT ?)",
        |stmt| {
            stmt.bind_int64(1, max_objects_i64)?;
            if !stmt.step()? {
                return Err(Error::RowNotFound);
            }
            Ok((
                stmt.column_usize(0)?,
                stmt.column_usize(1)?,
                stmt.column_usize(2)?,
            ))
        },
    )?;
    let state = session.transaction_state_sync(false)?;
    let writing = matches!(source, CatalogSource::Writer) && state == TxnState::Write;
    if session.is_autocommit_sync() || !(state == TxnState::Read || writing) {
        return Err(reject());
    }
    if count >= max_objects || total > SCHEMA_BYTES || largest > DECLARATION_BYTES {
        return Err(too_large());
    }
    let objects = declarations_sync(session)?;
    let tables = table::inventory_sync(session, &objects)?;
    // sqlite_schema and the primary key index of each WITHOUT ROWID
    // table occupy schema slots without a separate stored declaration.
    let implicit = tables.values().filter(|table| table.without_rowid).count();
    if count + implicit + 1 > max_objects {
        return Err(too_large());
    }
    let modules = match source {
        CatalogSource::File | CatalogSource::Writer => BTreeMap::new(),
        CatalogSource::Modules => registry_sync(session, &objects)?,
    };
    let catalog = SchemaCatalog {
        limits,
        tables,
        objects,
        modules,
    };
    for (name, table) in &catalog.tables {
        if table.kind == table::Kind::View
            && module::starts_with_ascii_ci(name, "v_")
            && catalog.owner(name).is_some()
            && catalog.owner(&name[2..]).is_some()
        {
            return Err(reject());
        }
    }
    Ok(catalog)
}

/// An ordinary connection can have loaded the schema before the host set
/// limits. Require the profile from establishment and verify mutable settings.
fn checked_limits_sync(session: &mut WorkerSession, limits: SandboxLimits) -> Result<()> {
    for (kind, expected) in limits.settings()? {
        if i64::from(session.get_limit_sync(kind)?) != i64::from(expected) {
            return Err(reject());
        }
    }
    let trusted = session.query_oneshot_sync("PRAGMA trusted_schema", |stmt| {
        if !stmt.step()? {
            return Err(Error::RowNotFound);
        }
        stmt.column_bool(0)
    })?;
    let writable = session.query_oneshot_sync("PRAGMA writable_schema", |stmt| {
        if !stmt.step()? {
            return Err(Error::RowNotFound);
        }
        stmt.column_bool(0)
    })?;
    if trusted || writable {
        return Err(reject());
    }
    Ok(())
}

/// Read the declared objects in deterministic order before any pragma can
/// connect a virtual table.
fn declarations_sync(session: &mut WorkerSession) -> Result<Vec<SchemaObject>> {
    let mut objects = Vec::new();
    session.query_oneshot_sync(
        "SELECT type, name, tbl_name, sql FROM main.sqlite_schema ORDER BY type, name",
        |stmt| {
            while stmt.step()? {
                let obj = SchemaObject {
                    obj_type: stmt.column_str(0)?.to_owned(),
                    name: stmt.column_str(1)?.to_owned(),
                    tbl_name: stmt.column_str(2)?.to_owned(),
                    sql: stmt.column_opt_str(3)?.map(str::to_owned),
                };
                if !matches!(
                    obj.obj_type.as_str(),
                    "table" | "view" | "index" | "trigger"
                ) || obj.name.contains('\0')
                    || obj.tbl_name.contains('\0')
                    || obj.sql.as_deref().is_some_and(|sql| sql.contains('\0'))
                {
                    return Err(reject());
                }
                objects.push(obj);
            }
            Ok(())
        },
    )?;
    Ok(objects)
}

/// Verify the registry declaration before reading its data. Never use the
/// file's choice of a prefix in place of the host's namespace.
fn registry_sync(
    session: &mut WorkerSession,
    objects: &[SchemaObject],
) -> Result<BTreeMap<String, RegisteredModule>> {
    let mut owners = BTreeMap::new();
    let Some(registry) = objects
        .iter()
        .find(|obj| obj.name.eq_ignore_ascii_case("_musq_modules"))
    else {
        return Ok(owners);
    };
    // SQLite removes IF NOT EXISTS when it stores a CREATE statement.
    let ddl = super::CREATE_MODULES_TABLE_SQL.replacen(" IF NOT EXISTS", "", 1);
    if registry.obj_type != "table" || !equal_sql(registry.sql.as_deref(), Some(&ddl))? {
        return Err(reject());
    }
    let max_owners_plus_one = i64::try_from(MAX_OWNERS + 1).map_err(|_| too_large())?;
    let (bytes, count, invalid) = session.query_oneshot_sync(
        "SELECT coalesce(sum(octet_length(module_id) + octet_length(table_prefix)), 0), count(*),
             count(*) FILTER (WHERE typeof(module_id) != 'text' OR typeof(table_prefix) != 'text'
                OR typeof(schema_version) != 'integer')
         FROM (SELECT module_id, table_prefix, schema_version FROM main._musq_modules NOT INDEXED LIMIT ?)",
        |stmt| {
            stmt.bind_int64(1, max_owners_plus_one)?;
            if !stmt.step()? {
                return Err(Error::RowNotFound);
            }
            Ok((
                stmt.column_usize(0)?,
                stmt.column_usize(1)?,
                stmt.column_usize(2)?,
            ))
        },
    )?;
    if invalid != 0 {
        return Err(reject());
    }
    if bytes > SCHEMA_BYTES || count > MAX_OWNERS {
        return Err(too_large());
    }
    let mut prefixes = Vec::new();
    session.query_oneshot_sync(
        "SELECT module_id, table_prefix, schema_version FROM main._musq_modules NOT INDEXED",
        |stmt| {
            while stmt.step()? {
                let id = stmt.column_str(0)?.to_owned();
                let prefix = stmt.column_str(1)?.to_owned();
                let schema_version = stmt.column_u32(2)?;
                module::validate_module_identity(&id, &prefix).map_err(|_| reject())?;
                prefixes.push(prefix.to_ascii_lowercase());
                let record = RegisteredModule {
                    table_prefix: prefix,
                    schema_version,
                };
                if id.contains('\0') || owners.insert(id, record).is_some() {
                    return Err(reject());
                }
            }
            Ok(())
        },
    )?;
    prefixes.sort_unstable();
    if prefixes
        .windows(2)
        .any(|pair| pair[1].starts_with(&pair[0]))
    {
        return Err(reject());
    }
    Ok(owners)
}

/// Compare token text and boundaries. Offsets include whitespace and comments.
fn equal_sql(left: Option<&str>, right: Option<&str>) -> Result<bool> {
    let (Some(left), Some(right)) = (left, right) else {
        return Ok(left == right);
    };
    let mut left = sql_tokens(left).map(|t| t.map_err(|_| reject()));
    for token in sql_tokens(right).map(|t| t.map_err(|_| reject())) {
        if left.next().transpose()?.map(|t| t.text) != Some(token?.text) {
            return Ok(false);
        }
    }
    Ok(left.next().transpose()?.is_none())
}

/// Hide physical names and stored SQL in catalog errors.
fn reject() -> Error {
    SandboxError::Rejected(SandboxRejection::Surface).into()
}

/// Report a limit without disclosing schema contents.
fn too_large() -> Error {
    SandboxError::LimitExceeded("catalog exceeds size limit".to_owned()).into()
}
