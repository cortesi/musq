//! Project facts from the pinned inventory through explicit table declarations.

use super::{QuerySurface, SandboxJoin, SandboxTableSchema, contains_ascii_ci};
use crate::database::catalog::table::{Column, Kind, Origin, Reference, Table, Value};

/// A selected projection preserves names and can only remove rows or columns.
struct Projection<'a> {
    /// Selected spelling.
    name: &'a str,
    /// Complete source metadata.
    table: &'a Table,
    /// Explicit projection, or all columns.
    columns: Option<&'a [String]>,
}

impl<'a> Projection<'a> {
    /// Never associate arbitrary SQL with a same-name physical table.
    fn selected(surface: &'a QuerySurface, name: &str) -> Option<Self> {
        let name = surface
            .allowed_views
            .iter()
            .find(|n| n.eq_ignore_ascii_case(name))?;
        let (_, columns) = surface
            .declarations
            .iter()
            .flat_map(|d| &d.projections)
            .find(|(n, _)| n.eq_ignore_ascii_case(name))?;
        let (_, table) = surface
            .catalog
            .as_ref()?
            .tables
            .iter()
            .find(|(n, t)| n.eq_ignore_ascii_case(name) && t.kind == Kind::Table)?;
        Some(Self {
            name,
            table,
            columns: columns.as_deref(),
        })
    }

    /// Return only columns that exist in the inventory and the projection.
    fn column(&self, name: &str) -> Option<&Column> {
        if self
            .columns
            .is_some_and(|names| !contains_ascii_ci(names, name))
        {
            return None;
        }
        self.table
            .columns
            .iter()
            .find(|c| c.name.eq_ignore_ascii_case(name))
    }

    /// Preserve key order. A strict subset cannot identify rows.
    fn primary(&self) -> Vec<String> {
        let mut key: Vec<_> = self
            .table
            .columns
            .iter()
            .filter(|c| c.primary_key != 0)
            .collect();
        key.sort_unstable_by_key(|c| c.primary_key);
        key.into_iter()
            .map(|c| self.column(&c.name).map(|column| column.name.clone()))
            .collect::<Option<_>>()
            .unwrap_or_default()
    }

    /// Exclude auxiliary terms and reject an entire key for any omitted term.
    fn unique(&self) -> Vec<Vec<String>> {
        let mut keys: Vec<Vec<String>> = self
            .table
            .indexes
            .values()
            .filter(|index| index.unique && !index.partial && index.origin != Origin::PrimaryKey)
            .filter_map(|index| {
                index
                    .terms
                    .iter()
                    .filter(|term| term.key)
                    .map(|term| {
                        let Value::Column(name) = &term.value else {
                            return None;
                        };
                        Some(self.column(name)?.name.clone())
                    })
                    .collect::<Option<Vec<_>>>()
            })
            .collect();
        keys.sort_unstable();
        keys.dedup();
        keys
    }

    /// Resolve implicit references in primary key order.
    fn join(&self, surface: &QuerySurface, refs: &[Reference]) -> Option<SandboxJoin> {
        let target = Projection::selected(surface, &refs.first()?.table)?;
        let primary = target.primary();
        if refs.first()?.to.is_none() && primary.len() != refs.len() {
            return None;
        }
        let pairs = refs
            .iter()
            .enumerate()
            .map(|(index, reference)| {
                let from = self.column(&reference.from)?;
                let to = target.column(reference.to.as_ref().or_else(|| primary.get(index))?)?;
                Some((from.name.clone(), to.name.clone()))
            })
            .collect::<Option<_>>()?;
        Some((target.name.to_owned(), pairs))
    }
}

/// Only direct projections inherit physical constraints.
pub(super) fn describe(surface: &QuerySurface, schema: &mut SandboxTableSchema) {
    let Some(source) = Projection::selected(surface, &schema.name) else {
        schema.kind = if let Some(sig) = surface.table_signature(&schema.name) {
            schema.nullable = sig
                .columns
                .iter()
                .map(|column| Some(column.nullable))
                .collect();
            "table_function"
        } else if surface.declarations.is_empty() {
            "view"
        } else {
            "computed"
        }
        .to_owned();
        return;
    };
    schema.kind = "table".to_owned();
    // SQLite omits the NOT NULL flag on a rowid alias. Other primary
    // keys in rowid tables have a separate primary key index.
    let rowid = !source.table.without_rowid
        && !source
            .table
            .indexes
            .values()
            .any(|i| i.origin == Origin::PrimaryKey);
    for (column, nullable) in schema.columns.iter().zip(&mut schema.nullable) {
        *nullable = source
            .column(&column.name)
            .map(|c| !(c.not_null || (rowid && c.primary_key != 0)));
    }
    schema.primary_key = source.primary();
    schema.unique_keys = source.unique();
    schema.joins = source
        .table
        .foreign_keys
        .values()
        .filter_map(|refs| source.join(surface, refs))
        .collect();
}
