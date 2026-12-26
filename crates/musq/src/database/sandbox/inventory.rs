//! Public schema documentation captured on one pinned selection.

use super::{SandboxTableSchema, Selection};
use crate::{FunctionMetadata, quote_identifier};

/// Multiplicity bound for matching rows. A match need not exist.
#[derive(Clone, Copy, Debug, Eq, PartialEq, Hash)]
pub enum JoinCardinality {
    /// Neither side repeats.
    OneToOne,
    /// Only the target may repeat.
    OneToMany,
    /// Only the source may repeat.
    ManyToOne,
    /// Both sides can repeat.
    ManyToMany,
}

/// One complete relationship between visible relations.
#[derive(Clone, Debug, Eq, PartialEq, Hash)]
pub struct SandboxJoin {
    /// Related relation.
    pub relation: String,
    /// Local and related column pairs in declaration order.
    pub columns: Vec<(String, String)>,
    /// None when uniqueness cannot be established.
    pub cardinality: Option<JoinCardinality>,
    /// Optional explanation of the relationship.
    pub description: Option<String>,
}

/// A callable public function on the selected surface.
#[derive(Clone, Debug, Eq, PartialEq, Hash)]
pub struct SandboxFunctionInfo {
    /// Registered name.
    pub name: String,
    /// SQLite function kind.
    pub kind: String,
    /// Documentation supplied by the host.
    pub metadata: FunctionMetadata,
}

/// The permitted schema and callable functions for one pinned selection.
#[derive(Clone, PartialEq, Eq, Hash)]
pub struct SurfaceInventory {
    /// Identity of the selection used for this inventory.
    pub selection: Selection,
    /// Visible relations in name order.
    pub relations: Vec<SandboxTableSchema>,
    /// Callable public functions in name order.
    pub functions: Vec<SandboxFunctionInfo>,
}

/// Prefix every line, including embedded newlines in comments and names.
fn comment(sql: &mut String, text: &str) {
    for line in text.lines() {
        sql.push_str("-- ");
        sql.push_str(line);
        sql.push('\n');
    }
}

/// Quote names in the order of the key.
fn key<'a>(terms: impl Iterator<Item = &'a str>) -> String {
    format!(
        "({})",
        terms.map(quote_identifier).collect::<Vec<_>>().join(", ")
    )
}

impl SandboxTableSchema {
    /// Describe this result without the private query or its source names.
    pub fn schema_sql(&self) -> String {
        let mut sql = String::new();
        if self.kind != "table" {
            comment(&mut sql, "Read-only result.");
        }
        if let Some(description) = &self.description {
            comment(&mut sql, description);
        }
        for column in &self.columns {
            if let Some(text) = &column.description {
                comment(&mut sql, &format!("{} — {text}", column.name));
            }
        }
        if !self.primary_key.is_empty() {
            comment(
                &mut sql,
                &format!(
                    "Primary key {}",
                    key(self.primary_key.iter().map(String::as_str))
                ),
            );
        }
        for unique in &self.unique_keys {
            comment(
                &mut sql,
                &format!("Unique key {}", key(unique.iter().map(String::as_str))),
            );
        }
        for join in &self.joins {
            let local = key(join.columns.iter().map(|(a, _)| a.as_str()));
            let remote = key(join.columns.iter().map(|(_, b)| b.as_str()));
            comment(
                &mut sql,
                &format!(
                    "Join {local} -> {}{remote}",
                    quote_identifier(&join.relation)
                ),
            );
            if let Some(text) = &join.description {
                comment(&mut sql, text);
            }
        }
        sql.push_str(&self.sql);
        sql
    }
}

impl SurfaceInventory {
    /// Render the public shapes in inventory order. No private statements are
    /// included.
    pub fn schema_sql(&self) -> String {
        let mut sql = String::new();
        for relation in &self.relations {
            sql.push_str(&relation.schema_sql());
            sql.push('\n');
        }
        sql
    }
}

/// Inspect the entire selection in one batch on the pinned worker.
pub(super) async fn inspect(
    conn: &super::Connection,
    surface: &super::QuerySurface,
    names: &super::SandboxSchemaNames,
) -> crate::Result<SurfaceInventory> {
    let surface = surface.clone();
    let names = names.clone();
    conn.worker
        .batch(move |session| {
            let mut relations = Vec::with_capacity(surface.allowed_views.len());
            for name in &surface.allowed_views {
                let (schema, actual) = if let Some(sig) = surface.table_signature(name) {
                    ("main", sig.name)
                } else if let Some(name) = names.temp_view_name(name) {
                    ("temp", name)
                } else {
                    continue;
                };
                let pragma = format!("PRAGMA {schema}.table_info({})", quote_identifier(actual));
                let meta = surface.view_metadata.get(&actual.to_ascii_lowercase());
                let mut columns = Vec::new();
                session.query_oneshot_sync(&pragma, |stmt| {
                    let n = stmt.column_index("name")?;
                    let ty = stmt.column_index("type")?;
                    while stmt.step()? {
                        let column = stmt.column_str(n)?;
                        let description = meta
                            .and_then(|m| m.positions.get(&columns.len()))
                            .map(|(_, text)| text.clone())
                            .or_else(|| {
                                surface
                                    .column_description(actual, column)
                                    .map(str::to_owned)
                            });
                        columns.push(super::SandboxColumnInfo {
                            name: column.to_owned(),
                            data_type: super::public_type(
                                stmt.column_opt_str(ty)?.map(str::to_owned),
                            ),
                            description,
                        });
                    }
                    Ok(())
                })?;
                relations.push(super::public_schema(&surface, actual.to_owned(), columns));
            }
            Ok(collect(&surface, names.access.selection.clone(), relations))
        })
        .await
}

/// Keep only functions and relationships visible in the same selection.
pub(super) fn collect(
    surface: &super::QuerySurface,
    selection: Selection,
    mut relations: Vec<SandboxTableSchema>,
) -> SurfaceInventory {
    relations.sort_by(|a, b| a.name.cmp(&b.name));
    super::facts::relationships(surface, &mut relations);
    let functions = selection
        .public_functions()
        .iter()
        .map(|name| SandboxFunctionInfo {
            name: name.clone(),
            kind: selection.function_kind(name).to_owned(),
            metadata: surface
                .function_metadata
                .get(&name.to_ascii_lowercase())
                .cloned()
                .unwrap_or_default(),
        })
        .collect();
    SurfaceInventory {
        selection,
        relations,
        functions,
    }
}
