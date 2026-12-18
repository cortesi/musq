//! Inspect the main schema using named pragma fields. Direct pragmas avoid
//! trusting same-name tables that can mask the pragma table functions.

use std::collections::{BTreeMap, BTreeSet};

use super::{SchemaObject, reject};
use crate::{Connection, Result, Row, query, quote_identifier, sql_tokens};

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
    let mismatch = || reject("inconsistent schema declaration");
    let Some(sql) = obj.sql.as_deref() else {
        if obj.obj_type == "index" && obj.name.starts_with("sqlite_autoindex_") {
            return Ok(false);
        }
        return Err(mismatch());
    };
    let mut tokens = sql_tokens(sql);
    let mut keyword = || {
        tokens
            .next()
            .transpose()?
            .map(|t| t.text)
            .ok_or_else(mismatch)
    };
    if !keyword()?.eq_ignore_ascii_case("create") {
        return Err(mismatch());
    }
    let mut kind = keyword()?;
    let virtual_table = kind.eq_ignore_ascii_case("virtual");
    if virtual_table || kind.eq_ignore_ascii_case("unique") {
        let required = if virtual_table { "table" } else { "index" };
        kind = keyword()?;
        if !kind.eq_ignore_ascii_case(required) {
            return Err(mismatch());
        }
    }
    if !kind.eq_ignore_ascii_case(&obj.obj_type) {
        return Err(mismatch());
    }
    if !virtual_table {
        return Ok(false);
    }
    let _name = keyword()?;
    if !keyword()?.eq_ignore_ascii_case("using") {
        return Err(mismatch());
    }
    let module = tokens
        .next()
        .transpose()?
        .and_then(|token| token.identifier());
    if !module.is_some_and(|name| name.eq_ignore_ascii_case("fts5")) {
        return Err(reject("unsupported virtual table module"));
    }
    Ok(true)
}

/// Reconcile both inventories. A missing module can hide a table's shadow
/// status, so require every virtual table to yield its column metadata.
pub(super) async fn inventory(
    conn: &Connection,
    objects: &[SchemaObject],
) -> Result<BTreeMap<String, Table>> {
    let mut declared = BTreeSet::new();
    let mut virtuals = BTreeMap::new();
    for obj in objects {
        if matches!(obj.obj_type.as_str(), "table" | "view") && !declared.insert(&obj.name) {
            return Err(invalid());
        }
        if is_fts5(obj)? {
            virtuals.insert(&obj.name, Vec::new());
        }
    }
    // An unresolved stored view can stop table_list before it initializes
    // a virtual table. Connect each supported table explicitly first.
    for (name, fields) in &mut virtuals {
        *fields = columns(conn, &quote_identifier(name)).await?;
    }
    let mut tables = BTreeMap::new();
    for row in query("PRAGMA main.table_list").fetch_all(conn).await? {
        let name: String = row.get_value("name")?;
        if name == "sqlite_schema" {
            continue;
        }
        let kind = match row.get_value::<&str>("type")? {
            "table" => Kind::Table,
            "shadow" => Kind::Shadow,
            "virtual" => Kind::Fts5,
            "view" => Kind::View,
            _ => return Err(invalid()),
        };
        if !declared.remove(&name) || virtuals.contains_key(&name) != (kind == Kind::Fts5) {
            return Err(invalid());
        }
        let mut table = Table {
            kind,
            strict: row.get_value("strict")?,
            without_rowid: row.get_value("wr")?,
            columns: Vec::new(),
            foreign_keys: BTreeMap::new(),
            indexes: BTreeMap::new(),
        };
        if table.kind != Kind::View {
            let ident = quote_identifier(&name);
            table.columns = match virtuals.remove(&name) {
                Some(fields) => fields,
                None => columns(conn, &ident).await?,
            };
            if table.columns.is_empty() || table.columns.len() != row.get_value::<usize>("ncol")? {
                return Err(invalid());
            }
            table.foreign_keys = foreign_keys(conn, &ident).await?;
            table.indexes = indexes(conn, &ident).await?;
        }
        tables.insert(name, table);
    }
    if !declared.is_empty() {
        return Err(invalid());
    }
    for obj in objects.iter().filter(|obj| obj.sql.is_none()) {
        let index = tables
            .get(&obj.tbl_name)
            .and_then(|table| table.indexes.get(&obj.name));
        if !index.is_some_and(|index| index.origin != Origin::Created) {
            return Err(invalid());
        }
    }
    Ok(tables)
}

/// Query a fixed pragma on one already quoted identifier.
async fn pragma(conn: &Connection, name: &str, ident: &str) -> Result<Vec<Row>> {
    query(&format!("PRAGMA main.{name}({ident})"))
        .fetch_all(conn)
        .await
}

/// Preserve the column order, including hidden arguments.
async fn columns(conn: &Connection, ident: &str) -> Result<Vec<Column>> {
    let mut columns = Vec::new();
    for row in pragma(conn, "table_xinfo", ident).await? {
        let ty: String = row.get_value("type")?;
        if row.get_value::<usize>("cid")? != columns.len() {
            return Err(invalid());
        }
        columns.push(Column {
            name: row.get_value("name")?,
            declared_type: (!ty.is_empty()).then_some(ty),
            not_null: row.get_value("notnull")?,
            primary_key: row.get_value("pk")?,
            kind: match row.get_value::<u8>("hidden")? {
                0 => ColumnKind::Ordinary,
                1 => ColumnKind::Hidden,
                2 => ColumnKind::Virtual,
                3 => ColumnKind::Stored,
                _ => return Err(invalid()),
            },
        });
    }
    Ok(columns)
}

/// Group composite references in constraint order.
async fn foreign_keys(conn: &Connection, ident: &str) -> Result<BTreeMap<u32, Vec<Reference>>> {
    let mut keys = BTreeMap::new();
    for row in pragma(conn, "foreign_key_list", ident).await? {
        let group = keys.entry(row.get_value("id")?).or_insert_with(Vec::new);
        if row.get_value::<usize>("seq")? != group.len() {
            return Err(invalid());
        }
        group.push(Reference {
            from: row.get_value("from")?,
            table: row.get_value("table")?,
            to: row.get_value("to")?,
            on_update: row.get_value("on_update")?,
            on_delete: row.get_value("on_delete")?,
        });
    }
    Ok(keys)
}

/// Inspect each index independently of creation order.
async fn indexes(conn: &Connection, ident: &str) -> Result<BTreeMap<String, Index>> {
    let mut indexes = BTreeMap::new();
    for row in pragma(conn, "index_list", ident).await? {
        let name: String = row.get_value("name")?;
        let index = Index {
            origin: match row.get_value::<&str>("origin")? {
                "c" => Origin::Created,
                "u" => Origin::Unique,
                "pk" => Origin::PrimaryKey,
                _ => return Err(invalid()),
            },
            unique: row.get_value("unique")?,
            partial: row.get_value("partial")?,
            terms: terms(conn, &quote_identifier(&name)).await?,
        };
        if index.terms.is_empty() || indexes.insert(name, index).is_some() {
            return Err(invalid());
        }
    }
    Ok(indexes)
}

/// Distinguish row identifiers and expressions even when both lack names.
async fn terms(conn: &Connection, ident: &str) -> Result<Vec<Term>> {
    let mut terms = Vec::new();
    for row in pragma(conn, "index_xinfo", ident).await? {
        if row.get_value::<usize>("seqno")? != terms.len() {
            return Err(invalid());
        }
        terms.push(Term {
            value: match row.get_value::<i32>("cid")? {
                -2 => Value::Expression,
                -1 => Value::RowId,
                0.. => Value::Column(row.get_value("name")?),
                _ => return Err(invalid()),
            },
            descending: row.get_value("desc")?,
            collation: row.get_value("coll")?,
            key: row.get_value("key")?,
        });
    }
    Ok(terms)
}

/// Fail closed on incomplete or unknown pragma output.
fn invalid() -> crate::Error {
    reject("inconsistent schema metadata")
}
