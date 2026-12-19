//! Inspect the main schema using named pragma fields. Direct pragmas avoid
//! trusting same-name tables that can mask the pragma table functions.

use std::collections::{BTreeMap, BTreeSet};

use super::{SchemaObject, reject};
use crate::{Result, quote_identifier, sql_tokens, sqlite::connection::worker::WorkerSession};

/// Physical relation class. A stored view is never a public projection.
#[derive(Debug, PartialEq, Eq)]
pub enum Kind {
    /// Ordinary table, including internal tables.
    Table,
    /// Persistent view. Its SELECT is never evaluated for discovery.
    View,
    /// Virtual table backed by the bundled FTS5 module.
    Fts5,
    /// Storage owned by a virtual table.
    Shadow,
}

/// Physical table attributes and ordered columns.
#[derive(Debug, PartialEq, Eq)]
pub struct Table {
    /// SQLite's classification after the trusted modules connect.
    pub kind: Kind,
    /// True for a STRICT table.
    pub strict: bool,
    /// True for a WITHOUT ROWID table.
    pub without_rowid: bool,
    /// Physical column order. Empty for stored views.
    pub columns: Vec<Column>,
    /// Ordered column pairs grouped by foreign key number.
    pub foreign_keys: BTreeMap<u32, Vec<Reference>>,
    /// Includes automatic indexes without a stored CREATE statement.
    pub indexes: BTreeMap<String, Index>,
}

/// Meaning of the hidden field in table_xinfo.
#[derive(Debug, PartialEq, Eq)]
pub enum ColumnKind {
    /// A normal table column.
    Ordinary,
    /// A hidden virtual table argument.
    Hidden,
    /// A generated column computed at read time.
    Virtual,
    /// A generated column computed at write time.
    Stored,
}

/// Column facts SQLite reports for a table.
#[derive(Debug, Eq)]
pub struct Column {
    /// Name as stored.
    pub name: String,
    /// No type when SQLite returns an empty declaration.
    pub declared_type: Option<String>,
    /// True only when SQLite reports the constraint.
    pub not_null: bool,
    /// One-based key position, or zero outside the primary key.
    pub primary_key: u32,
    /// Generated or hidden status.
    pub kind: ColumnKind,
}

impl PartialEq for Column {
    fn eq(&self, other: &Self) -> bool {
        // SQLite preserves comments inside multiword declared types. Keep
        // the original spelling for metadata and compare the same tokens as
        // DDL.
        self.name == other.name
            && self.not_null == other.not_null
            && self.primary_key == other.primary_key
            && self.kind == other.kind
            && (self.declared_type == other.declared_type
                || matches!(
                    super::equal_sql(
                        self.declared_type.as_deref(),
                        other.declared_type.as_deref()
                    ),
                    Ok(true)
                ))
    }
}

/// One column pair in a foreign key.
#[derive(Debug, PartialEq, Eq)]
pub struct Reference {
    /// Column in the child table.
    pub from: String,
    /// Parent table.
    pub table: String,
    /// Parent column. None references the corresponding primary key column.
    pub to: Option<String>,
    /// Action when the parent key changes.
    pub on_update: String,
    /// Action when the parent row is removed.
    pub on_delete: String,
}

/// Source of a physical index.
#[derive(Debug, PartialEq, Eq)]
pub enum Origin {
    /// Explicit CREATE INDEX.
    Created,
    /// A UNIQUE constraint.
    Unique,
    /// A PRIMARY KEY constraint.
    PrimaryKey,
}

/// Index attributes. A unique partial index covers only the predicate.
#[derive(Debug, PartialEq, Eq)]
pub struct Index {
    /// How the index was declared.
    pub origin: Origin,
    /// Whether SQLite enforces uniqueness among indexed rows.
    pub unique: bool,
    /// Whether the index has a predicate.
    pub partial: bool,
    /// Key terms and auxiliary columns in physical order.
    pub terms: Vec<Term>,
}

/// Indexed value.
#[derive(Debug, PartialEq, Eq)]
pub enum Value {
    /// Named column.
    Column(String),
    /// An implicit row identifier.
    RowId,
    /// A computed index term.
    Expression,
}

/// One physical position reported by index_xinfo.
#[derive(Debug, PartialEq, Eq)]
pub struct Term {
    /// The indexed column or expression.
    pub value: Value,
    /// Sort descending.
    pub descending: bool,
    /// Collating sequence.
    pub collation: Option<String>,
    /// True for key terms, false for auxiliary values.
    pub key: bool,
}

/// Validate the stored kind before any pragma can connect a virtual table.
/// SQLite strips the schema qualifier and IF NOT EXISTS from stored SQL.
fn is_fts5(obj: &SchemaObject) -> Result<bool> {
    let Some(sql) = obj.sql.as_deref() else {
        if obj.obj_type == "index" && obj.name.starts_with("sqlite_autoindex_") {
            return Ok(false);
        }
        return Err(reject());
    };
    let mut tokens = sql_tokens(sql).map(|token| token.map_err(|_| reject()));
    let mut keyword = || {
        tokens
            .next()
            .transpose()?
            .map(|t| t.text)
            .ok_or_else(reject)
    };
    if !keyword()?.eq_ignore_ascii_case("create") {
        return Err(reject());
    }
    let mut kind = keyword()?;
    let virtual_table = kind.eq_ignore_ascii_case("virtual");
    if virtual_table || kind.eq_ignore_ascii_case("unique") {
        let required = if virtual_table { "table" } else { "index" };
        kind = keyword()?;
        if !kind.eq_ignore_ascii_case(required) {
            return Err(reject());
        }
    }
    if !kind.eq_ignore_ascii_case(&obj.obj_type) {
        return Err(reject());
    }
    if !virtual_table {
        return Ok(false);
    }
    let _name = keyword()?;
    if !keyword()?.eq_ignore_ascii_case("using") {
        return Err(reject());
    }
    let module = tokens
        .next()
        .transpose()?
        .and_then(|token| token.identifier());
    if !module.is_some_and(|name| name.eq_ignore_ascii_case("fts5")) {
        return Err(reject());
    }
    Ok(true)
}

/// Reconcile both inventories. A missing module can hide a table's shadow
/// status, so require every virtual table to yield its column metadata.
pub(super) fn inventory_sync(
    session: &mut WorkerSession,
    objects: &[SchemaObject],
) -> Result<BTreeMap<String, Table>> {
    let mut declared = BTreeSet::new();
    let mut virtuals = BTreeMap::new();
    let mut auto_indexes = Vec::new();
    for obj in objects {
        if matches!(obj.obj_type.as_str(), "table" | "view") && !declared.insert(obj.name.clone()) {
            return Err(reject());
        }
        if is_fts5(obj)? {
            virtuals.insert(obj.name.clone(), Vec::new());
        }
        if obj.sql.is_none() {
            auto_indexes.push((obj.tbl_name.clone(), obj.name.clone()));
        }
    }
    // An unresolved stored view can stop table_list before it initializes
    // a virtual table. Connect each supported table explicitly first.
    for (name, fields) in &mut virtuals {
        *fields = columns_sync(session, &quote_identifier(name))?;
    }
    let mut entries = Vec::new();
    session.query_oneshot_sync("PRAGMA main.table_list", |stmt| {
        let name_col = stmt.column_index("name")?;
        let type_col = stmt.column_index("type")?;
        let strict_col = stmt.column_index("strict")?;
        let wr_col = stmt.column_index("wr")?;
        let ncol_col = stmt.column_index("ncol")?;
        while stmt.step()? {
            let name = stmt.column_str(name_col)?;
            if name == "sqlite_schema" {
                continue;
            }
            let kind = match stmt.column_str(type_col)? {
                "table" => Kind::Table,
                "shadow" => Kind::Shadow,
                "virtual" => Kind::Fts5,
                "view" => Kind::View,
                _ => return Err(reject()),
            };
            entries.push((
                name.to_owned(),
                kind,
                stmt.column_bool(strict_col)?,
                stmt.column_bool(wr_col)?,
                stmt.column_usize(ncol_col)?,
            ));
        }
        Ok(())
    })?;
    let mut tables = BTreeMap::new();
    for (name, kind, strict, without_rowid, ncol) in entries {
        if !declared.remove(&name) || virtuals.contains_key(&name) != (kind == Kind::Fts5) {
            return Err(reject());
        }
        let mut table = Table {
            kind,
            strict,
            without_rowid,
            columns: Vec::new(),
            foreign_keys: BTreeMap::new(),
            indexes: BTreeMap::new(),
        };
        if table.kind != Kind::View {
            let ident = quote_identifier(&name);
            table.columns = match virtuals.remove(&name) {
                Some(fields) => fields,
                None => columns_sync(session, &ident)?,
            };
            if table.columns.is_empty() || table.columns.len() != ncol {
                return Err(reject());
            }
            table.foreign_keys = foreign_keys_sync(session, &ident)?;
            table.indexes = indexes_sync(session, &ident)?;
        }
        tables.insert(name, table);
    }
    if !declared.is_empty() {
        return Err(reject());
    }
    for (tbl_name, name) in &auto_indexes {
        let index = tables
            .get(tbl_name)
            .and_then(|table| table.indexes.get(name));
        if !index.is_some_and(|index| index.origin != Origin::Created) {
            return Err(reject());
        }
    }
    Ok(tables)
}

/// Preserve the column order, including hidden arguments.
fn columns_sync(session: &mut WorkerSession, ident: &str) -> Result<Vec<Column>> {
    let sql = format!("PRAGMA main.table_xinfo({ident})");
    let mut columns = Vec::new();
    session.query_oneshot_sync(&sql, |stmt| {
        let cid_col = stmt.column_index("cid")?;
        let name_col = stmt.column_index("name")?;
        let type_col = stmt.column_index("type")?;
        let notnull_col = stmt.column_index("notnull")?;
        let pk_col = stmt.column_index("pk")?;
        let hidden_col = stmt.column_index("hidden")?;
        while stmt.step()? {
            if stmt.column_usize(cid_col)? != columns.len() {
                return Err(reject());
            }
            let ty = stmt.column_str(type_col)?;
            columns.push(Column {
                name: stmt.column_str(name_col)?.to_owned(),
                declared_type: (!ty.is_empty()).then(|| ty.to_owned()),
                not_null: stmt.column_bool(notnull_col)?,
                primary_key: stmt.column_u32(pk_col)?,
                kind: match stmt.column_u8(hidden_col)? {
                    0 => ColumnKind::Ordinary,
                    1 => ColumnKind::Hidden,
                    2 => ColumnKind::Virtual,
                    3 => ColumnKind::Stored,
                    _ => return Err(reject()),
                },
            });
        }
        Ok(())
    })?;
    Ok(columns)
}

/// Group composite references in constraint order.
fn foreign_keys_sync(
    session: &mut WorkerSession,
    ident: &str,
) -> Result<BTreeMap<u32, Vec<Reference>>> {
    let sql = format!("PRAGMA main.foreign_key_list({ident})");
    let mut keys = BTreeMap::new();
    session.query_oneshot_sync(&sql, |stmt| {
        let id_col = stmt.column_index("id")?;
        let seq_col = stmt.column_index("seq")?;
        let from_col = stmt.column_index("from")?;
        let table_col = stmt.column_index("table")?;
        let to_col = stmt.column_index("to")?;
        let on_update_col = stmt.column_index("on_update")?;
        let on_delete_col = stmt.column_index("on_delete")?;
        while stmt.step()? {
            let group = keys
                .entry(stmt.column_u32(id_col)?)
                .or_insert_with(Vec::new);
            if stmt.column_usize(seq_col)? != group.len() {
                return Err(reject());
            }
            group.push(Reference {
                from: stmt.column_str(from_col)?.to_owned(),
                table: stmt.column_str(table_col)?.to_owned(),
                to: stmt.column_opt_str(to_col)?.map(str::to_owned),
                on_update: stmt.column_str(on_update_col)?.to_owned(),
                on_delete: stmt.column_str(on_delete_col)?.to_owned(),
            });
        }
        Ok(())
    })?;
    Ok(keys)
}

/// Inspect each index independently of creation order.
fn indexes_sync(session: &mut WorkerSession, ident: &str) -> Result<BTreeMap<String, Index>> {
    let sql = format!("PRAGMA main.index_list({ident})");
    let mut raw = Vec::new();
    session.query_oneshot_sync(&sql, |stmt| {
        let name_col = stmt.column_index("name")?;
        let origin_col = stmt.column_index("origin")?;
        let unique_col = stmt.column_index("unique")?;
        let partial_col = stmt.column_index("partial")?;
        while stmt.step()? {
            let origin = match stmt.column_str(origin_col)? {
                "c" => Origin::Created,
                "u" => Origin::Unique,
                "pk" => Origin::PrimaryKey,
                _ => return Err(reject()),
            };
            raw.push((
                stmt.column_str(name_col)?.to_owned(),
                origin,
                stmt.column_bool(unique_col)?,
                stmt.column_bool(partial_col)?,
            ));
        }
        Ok(())
    })?;
    let mut indexes = BTreeMap::new();
    for (name, origin, unique, partial) in raw {
        let index = Index {
            origin,
            unique,
            partial,
            terms: terms_sync(session, &quote_identifier(&name))?,
        };
        if index.terms.is_empty() || indexes.insert(name, index).is_some() {
            return Err(reject());
        }
    }
    Ok(indexes)
}

/// Distinguish row identifiers and expressions even when both lack names.
fn terms_sync(session: &mut WorkerSession, ident: &str) -> Result<Vec<Term>> {
    let sql = format!("PRAGMA main.index_xinfo({ident})");
    let mut terms = Vec::new();
    session.query_oneshot_sync(&sql, |stmt| {
        let seqno_col = stmt.column_index("seqno")?;
        let cid_col = stmt.column_index("cid")?;
        let name_col = stmt.column_index("name")?;
        let desc_col = stmt.column_index("desc")?;
        let coll_col = stmt.column_index("coll")?;
        let key_col = stmt.column_index("key")?;
        while stmt.step()? {
            if stmt.column_usize(seqno_col)? != terms.len() {
                return Err(reject());
            }
            let value = match stmt.column_i32(cid_col)? {
                -2 => Value::Expression,
                -1 => Value::RowId,
                0.. => Value::Column(stmt.column_str(name_col)?.to_owned()),
                _ => return Err(reject()),
            };
            terms.push(Term {
                value,
                descending: stmt.column_bool(desc_col)?,
                collation: stmt.column_opt_str(coll_col)?.map(str::to_owned),
                key: stmt.column_bool(key_col)?,
            });
        }
        Ok(())
    })?;
    Ok(terms)
}
