//! Trusted app guidance. Only the issuer can authorize a document for a
//! selection.

use std::collections::{BTreeMap, BTreeSet};

use musq::{FunctionMetadata, SandboxJoin, Selection, SurfaceInventory};
use serde::Serialize;
use serde_json::Value;

/// The issuer verifies the version and visibility of all supplied text and
/// examples. Supply a separate reviewed document for any selection that hides
/// schema objects. For row filters alone the original declarations can remain
/// intact.
#[derive(Clone)]
pub struct SchemaDocs {
    /// Exact grant for these facts.
    pub selection: Selection,
    /// Public description. Omit bound values and paths.
    pub scope: String,
    /// Complete permitted document, including comments.
    pub sql: Option<String>,
    /// Guidance by public relation name.
    pub relations: BTreeMap<String, RelationDocs>,
    /// Guidance by public function name. Supplied fields and nonempty
    /// example lists replace their counterparts in the inventory.
    pub functions: BTreeMap<String, FunctionMetadata>,
}

/// Guidance for a relation.
#[derive(Clone, Default, Hash)]
pub struct RelationDocs {
    /// Short grouping label.
    pub subject: Option<String>,
    /// Purpose of the relation.
    pub description: Option<String>,
    /// What one row represents.
    pub row_meaning: Option<String>,
    /// Guidance by public column name.
    pub columns: BTreeMap<String, ColumnDocs>,
    /// Joins with other visible relations.
    pub joins: Vec<SandboxJoin>,
    /// Recommended order.
    pub ordering: Option<String>,
    /// Limits on interpretation.
    pub caveats: Vec<String>,
    /// Ordered table function arguments.
    pub arguments: Vec<(String, ColumnDocs)>,
    /// Bounds for a table function.
    pub limits: Option<String>,
    /// Reviewed declaration. Only direct tables accept an override.
    pub sql: Option<String>,
}

/// Guidance for a column or table function argument.
#[derive(Clone, Default, Hash, Serialize)]
pub struct ColumnDocs {
    /// Public meaning.
    pub description: Option<String>,
    /// Unit of measure.
    pub unit: Option<String>,
    /// Values encoded as public SqlValue records or primitives.
    pub known_values: Vec<Value>,
    /// Examples approved for this selection.
    pub examples: Vec<String>,
}

impl SchemaDocs {
    /// Apply guidance only to visible objects. Musq renders the resulting
    /// public shapes. Never load implementation SQL for a computed result.
    pub(crate) fn apply(&self, surface: &mut SurfaceInventory) {
        let visible: BTreeMap<_, _> = surface
            .relations
            .iter()
            .map(|relation| {
                (
                    relation.name.clone(),
                    relation
                        .columns
                        .iter()
                        .map(|column| column.name.clone())
                        .collect::<BTreeSet<_>>(),
                )
            })
            .collect();
        for relation in &mut surface.relations {
            let Some(guide) = self.relations.get(&relation.name) else {
                continue;
            };
            if let Some(description) = &guide.description {
                relation.description = Some(description.clone());
            }
            if relation.kind == "table"
                && let Some(sql) = &guide.sql
            {
                relation.sql.clone_from(sql);
            }
            for column in &mut relation.columns {
                if let Some(text) = guide
                    .columns
                    .get(&column.name)
                    .and_then(|c| c.description.as_ref())
                {
                    column.description = Some(text.clone());
                }
            }
            for join in &guide.joins {
                let Some(target) = visible.get(&join.relation) else {
                    continue;
                };
                if join.columns.is_empty()
                    || !join.columns.iter().all(|(from, to)| {
                        visible[&relation.name].contains(from) && target.contains(to)
                    })
                {
                    continue;
                }
                if let Some(existing) = relation
                    .joins
                    .iter_mut()
                    .find(|j| j.relation == join.relation && j.columns == join.columns)
                {
                    if let Some(text) = &join.description {
                        existing.description = Some(text.clone());
                    }
                    existing.cardinality = join.cardinality.or(existing.cardinality);
                } else {
                    relation.joins.push(join.clone());
                }
            }
        }
        for function in &mut surface.functions {
            let Some(guide) = self.functions.get(&function.name) else {
                continue;
            };
            let meta = &mut function.metadata;
            for (field, replacement) in [
                (&mut meta.purpose, &guide.purpose),
                (&mut meta.signature, &guide.signature),
                (&mut meta.limits, &guide.limits),
                (&mut meta.description, &guide.description),
            ] {
                if replacement.is_some() {
                    field.clone_from(replacement);
                }
            }
            if !guide.examples.is_empty() {
                meta.examples.clone_from(&guide.examples);
            }
        }
    }
}
