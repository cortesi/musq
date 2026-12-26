//! Convert verified public facts and matching app guidance to wire records.

use std::cmp::Ordering;

use musq::{JoinCardinality, SandboxJoin, SandboxTableSchema};
use serde_json::{Value, json};

use super::{ColumnDocs, Inventory, RelationDocs, page::Item};

/// Exclude unavailable facts. Required arrays are created by the page owner.
fn compact(mut record: Value) -> Value {
    record
        .as_object_mut()
        .expect("record is an object")
        .retain(|_, v| !v.is_null() && !v.as_array().is_some_and(Vec::is_empty));
    record
}

/// Render a single catalog entry. Table functions have one description in the
/// relation catalog.
fn relation(table: &SandboxTableSchema, docs: Option<&RelationDocs>) -> Value {
    compact(json!({
        "name":table.name,"kind":table.kind,"column_count":table.columns.len(),
        "subject":docs.and_then(|d|d.subject.as_ref()),
        "description":table.description,
        "row_meaning":docs.and_then(|d|d.row_meaning.as_ref()),
        "limits":docs.and_then(|d|d.limits.as_ref())
    }))
}

/// Link a table function without duplicating its facts.
fn link(name: &str) -> Value {
    json!({"name":name,"kind":"table_function","relation":name})
}

/// Filter before paging. Use a final kind tie breaker for overloaded names.
pub fn catalog(inv: &Inventory<'_>, functions: bool, search: &str) -> Vec<Item> {
    let mut entries = Vec::new();
    for table in &inv.surface.relations {
        let docs = inv.docs.and_then(|d| d.relations.get(&table.name));
        let entry = relation(table, docs);
        if (!functions || table.kind == "table_function") && matches_search(&entry, search) {
            entries.push(if functions { link(&table.name) } else { entry });
        }
    }
    if functions {
        for function in &inv.surface.functions {
            let name = &function.name;
            let kind = &function.kind;
            if kind == "table_function" {
                continue;
            }
            let docs = &function.metadata;
            let entry = compact(json!({
                "name":name,"kind":kind,
                "purpose":docs.purpose,
                "description":docs.description,
                "signature":docs.signature,
                "limits":docs.limits,
                "examples":docs.examples
            }));
            if matches_search(&entry, search) {
                entries.push(entry);
            }
        }
    }
    let group = if functions { "purpose" } else { "subject" };
    entries.sort_by(|a, b| {
        [group, "name", "kind"]
            .into_iter()
            .map(|k| a[k].as_str().cmp(&b[k].as_str()))
            .find(|o| !o.is_eq())
            .unwrap_or(Ordering::Equal)
    });
    entries
        .into_iter()
        .map(|value| Item {
            field: "entries",
            value,
        })
        .collect()
}

/// Search only public text.
fn matches_search(entry: &Value, search: &str) -> bool {
    search.is_empty()
        || [
            "name",
            "subject",
            "description",
            "row_meaning",
            "purpose",
            "signature",
        ]
        .iter()
        .any(|key| {
            entry[*key]
                .as_str()
                .is_some_and(|s| s.to_lowercase().contains(search))
        })
}

/// Keep the ordered column pairs in one item. An absent cardinality
/// means that the selected schema does not establish multiplicity.
fn join(fact: &SandboxJoin) -> Value {
    compact(json!({
        "relation":fact.relation,
        "columns":fact.columns.iter().map(|(column,related)|json!({"column":column,"related_column":related})).collect::<Vec<_>>(),
        "cardinality":fact.cardinality.map(|value| match value {
            JoinCardinality::OneToOne => "one_to_one",
            JoinCardinality::OneToMany => "one_to_many",
            JoinCardinality::ManyToOne => "many_to_one",
            JoinCardinality::ManyToMany => "many_to_many",
        }),
        "description":fact.description
    }))
}

/// A table function argument can have the same guidance as a result column.
fn column(name: &str, docs: Option<&ColumnDocs>) -> Value {
    let mut value = docs.map_or_else(|| json!({}), |d| json!(d));
    value["name"] = name.into();
    compact(value)
}

/// Keep order within each array stable across page sizes.
pub fn schema(inv: &Inventory<'_>, table: &SandboxTableSchema) -> (Value, Vec<Item>, String) {
    let docs = inv.docs.and_then(|d| d.relations.get(&table.name));
    let mut page = compact(json!({
        "name":table.name,"kind":table.kind,
        "description":table.description,
        "row_meaning":docs.and_then(|d|d.row_meaning.as_ref()),
        "ordering":docs.and_then(|d|d.ordering.as_ref()),
        "limits":docs.and_then(|d|d.limits.as_ref()),
        "sql":""
    }));
    page["columns"] = json!([]);
    let mut items = Vec::new();
    for (index, col) in table.columns.iter().enumerate() {
        let mut value = column(&col.name, docs.and_then(|d| d.columns.get(&col.name)));
        if value["description"].is_null() {
            value["description"] = json!(col.description);
        }
        value["data_type"] = json!(col.data_type);
        value["nullable"] = json!(table.nullable.get(index));
        items.push(Item {
            field: "columns",
            value: compact(value),
        });
    }
    if !table.primary_key.is_empty() {
        items.push(Item {
            field: "keys",
            value: json!({"kind":"primary","columns":table.primary_key}),
        });
    }
    for columns in &table.unique_keys {
        items.push(Item {
            field: "keys",
            value: json!({"kind":"unique","columns":columns}),
        });
    }
    for value in table.joins.iter().map(join) {
        items.push(Item {
            field: "joins",
            value,
        });
    }
    if matches!(table.kind.as_str(), "computed" | "table_function") {
        items.push(Item {
            field: "caveats",
            value: "Read-only result.".into(),
        });
    }
    if let Some(docs) = docs {
        for text in &docs.caveats {
            items.push(Item {
                field: "caveats",
                value: json!(text),
            });
        }
        for (name, guide) in &docs.arguments {
            items.push(Item {
                field: "arguments",
                value: column(name, Some(guide)),
            });
        }
    }
    // The reviewed declaration for a direct table is exact. All other
    // results use Musq's commented public shape.
    let sql = if table.kind == "table" && docs.is_some_and(|d| d.sql.is_some()) {
        table.sql.clone()
    } else {
        table.schema_sql()
    };
    (page, items, sql)
}
