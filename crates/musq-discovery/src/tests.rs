//! Contract checks for the discovery wire records.

use std::collections::BTreeMap;

use musq::{
    FunctionMetadata, JoinCardinality, Musq, QuerySurface, ReadOnlySandbox, SandboxColumnInfo,
    SandboxFunctionInfo, SandboxJoin, SandboxQueryOptions, SandboxTableSchema, Selection,
    SurfaceInventory, Value, query,
};
use serde_json::json;
use sha2::{Digest, Sha256};

use super::{
    CatalogOptions, ColumnDocs, Error, Inventory, RelationDocs, SchemaDocs, SchemaOptions,
    cursor::Cursor,
    page::{self, Item},
};

/// Two columns with a composite key.
fn table(name: &str) -> SandboxTableSchema {
    let primary_key = vec!["shop_id".to_owned(), "order_id".to_owned()];
    SandboxTableSchema {
        name: name.into(),
        kind: "table".into(),
        description: None,
        sql: format!("CREATE TABLE {name} (shop_id INTEGER, order_id INTEGER);"),
        columns: primary_key
            .iter()
            .map(|column| SandboxColumnInfo {
                name: column.clone(),
                description: None,
                data_type: Some("INTEGER".into()),
            })
            .collect(),
        primary_key,
        nullable: vec![Some(false), None],
        unique_keys: vec![],
        joins: vec![],
    }
}

#[test]
fn discovery_reassembles_unicode_and_counts_escaped_bytes() {
    let sql = "-- 🚲 café\t\"\\\n\u{1} ;\n".repeat(100);
    let mut start = 0;
    let mut result = String::new();
    for limit in [101, 117].into_iter().cycle().take(sql.len()) {
        let cursor =
            Cursor::new(b"issuer", &Selection::default(), "schema_sql", b"", b"v1").unwrap();
        let page = page::render(json!({"sql":""}), &[], &sql, start, &cursor, limit).unwrap();
        assert!(page.to_string().len() <= limit);
        result.push_str(page["sql"].as_str().unwrap());
        let Some(token) = page["next_cursor"].as_str() else {
            break;
        };
        let next = cursor.resume(token).unwrap();
        assert!(next > start);
        start = next;
    }
    assert_eq!(result, sql);
}

#[test]
fn discovery_fits_exact_tail_and_refuses_an_oversized_item() {
    let cursor = Cursor::new(b"issuer", &Selection::default(), "schema", b"items", b"v1").unwrap();
    let items = [
        Item {
            field: "columns",
            value: json!({"name":"x"}),
        },
        Item {
            field: "keys",
            value: json!(["a", "b"]),
        },
    ];
    let header = json!({"columns":[],"sql":""});
    let expected = json!({"columns":[{"name":"x"}],"keys":[["a","b"]],"sql":"abc"});
    let limit = expected.to_string().len();
    assert_eq!(
        page::render(header.clone(), &items, "abc", 0, &cursor, limit).unwrap(),
        expected
    );
    let error = page::render(header, &items, "abc", 0, &cursor, limit - 1).unwrap_err();
    assert_eq!(
        error,
        Error::PageTooSmall {
            max_bytes: limit - 1
        }
    );
}

/// Two public relations and a composite join.
fn shop() -> SurfaceInventory {
    let mut orders = table("orders");
    let mut lines = table("lines");
    lines.kind = "computed".into();
    let columns: Vec<_> = orders
        .primary_key
        .iter()
        .map(|k| (k.clone(), k.clone()))
        .collect();
    lines.joins.push(SandboxJoin {
        relation: "orders".into(),
        columns: columns.clone(),
        description: Some("Owner".into()),
        cardinality: Some(JoinCardinality::ManyToOne),
    });
    orders.joins.push(SandboxJoin {
        relation: "lines".into(),
        columns,
        description: None,
        cardinality: None,
    });
    SurfaceInventory {
        selection: Selection::default(),
        relations: vec![lines, orders],
        functions: vec![SandboxFunctionInfo {
            name: "charge".into(),
            kind: "scalar".into(),
            metadata: FunctionMetadata {
                purpose: Some("Finance".into()),
                signature: Some("charge(price)".into()),
                description: Some("Café charge".into()),
                examples: vec!["charge(2)".into()],
                ..FunctionMetadata::default()
            },
        }],
    }
}

/// Additional guidance with no direct changes to the underlying schema.
fn reviewed() -> SchemaDocs {
    SchemaDocs {
        selection: Selection::default(),
        scope: "Orders".into(),
        sql: None,
        relations: BTreeMap::new(),
        functions: BTreeMap::new(),
    }
}

#[test]
fn public_pages_preserve_unicode_and_exact_document_digest() {
    let mut facts = shop();
    facts.relations[0].columns[0].description = Some("商店🚲 café\t\"\\\n\u{1} ;\n".repeat(70));
    let inv = Inventory::new(&facts);
    let expected = facts.schema_sql();
    let digest = hex::encode(Sha256::digest(expected.as_bytes()));
    let mut options = SchemaOptions::default();
    let mut result = String::new();
    for size in [217, 225, 305, 240]
        .into_iter()
        .cycle()
        .take(expected.len())
    {
        options.max_bytes = Some(size);
        let value = inv.schema_sql(b"shop", &options).unwrap();
        assert_eq!(value["schema_id"], digest);
        assert_eq!(value["total_bytes"], expected.len());
        assert!(serde_json::to_vec(&value).unwrap().len() <= size);
        result.push_str(value["sql"].as_str().unwrap());
        options.cursor = value["next_cursor"].as_str().map(str::to_owned);
        if options.cursor.is_none() {
            break;
        }
    }
    assert_eq!(result, expected);
}

#[test]
fn schema_catalog_binds_search_and_document_independently() {
    let facts = shop();
    let inv = Inventory::new(&facts);
    let options = CatalogOptions {
        kind: Some("function".into()),
        search: Some("CAFÉ".into()),
        ..CatalogOptions::default()
    };
    let value = inv.catalog(b"shop", &options).unwrap();
    assert_eq!(value["entries"][0]["signature"], "charge(price)");
    assert_eq!(value["entries"][0]["examples"][0], "charge(2)");
    let first = inv
        .schema_sql(
            b"shop",
            &SchemaOptions {
                max_bytes: Some(238),
                cursor: None,
            },
        )
        .unwrap();
    let cursor = first["next_cursor"].as_str().unwrap().to_string();
    let next = SchemaOptions {
        cursor: Some(cursor),
        max_bytes: None,
    };
    assert!(inv.schema_sql(b"shop", &next).is_ok());
    assert_eq!(
        inv.schema_sql(b"elsewhere", &next),
        Err(Error::StaleSelection)
    );
    assert_eq!(
        inv.schema(b"shop", "orders", &next),
        Err(Error::StaleSelection)
    );
    let mut updated = facts.clone();
    updated.functions[0]
        .metadata
        .examples
        .push("charge(3)".to_string());
    let changed = Inventory::new(&updated);
    assert_eq!(changed.id, inv.id);
    assert_eq!(
        changed.schema_sql(b"shop", &next),
        Err(Error::StaleSelection)
    );
    updated.relations[0].columns[0].description = Some("Shop identifier".into());
    let changed = Inventory::new(&updated);
    assert_ne!(changed.id, inv.id);
    assert_eq!(
        changed.schema_sql(b"shop", &next),
        Err(Error::StaleSelection)
    );
    let mut guide = reviewed();
    guide.scope = "All granted orders".into();
    let changed = Inventory::with_docs(&facts, &guide);
    assert_eq!(changed.id, inv.id);
    assert_eq!(
        changed.schema_sql(b"shop", &next),
        Err(Error::StaleSelection)
    );
}

#[test]
fn composite_facts_are_complete_and_ordered_across_pages() {
    let facts = shop();
    let inv = Inventory::new(&facts);
    let complete = inv
        .schema(b"shop", "lines", &SchemaOptions::default())
        .unwrap();
    let mut options = SchemaOptions {
        max_bytes: Some(322),
        cursor: None,
    };
    let mut counts = [0; 4];
    let mut sql = String::new();
    for _ in 0..32 {
        let page = inv.schema(b"shop", "LINES", &options).unwrap();
        assert!(serde_json::to_vec(&page).unwrap().len() <= 322);
        for (i, key) in ["columns", "keys", "joins", "caveats"]
            .into_iter()
            .enumerate()
        {
            if let Some(entries) = page[key].as_array() {
                for entry in entries {
                    assert_eq!(entry, &complete[key][counts[i]]);
                    counts[i] += 1;
                }
            }
        }
        sql.push_str(page["sql"].as_str().unwrap());
        options.cursor = page["next_cursor"].as_str().map(str::to_owned);
        if options.cursor.is_none() {
            break;
        }
        assert_eq!(
            inv.schema(b"shop", "orders", &options),
            Err(Error::StaleSelection)
        );
    }
    assert!(options.cursor.is_none());
    assert_eq!(counts, [2, 1, 1, 1]);
    assert_eq!(sql, complete["sql"]);
    assert_eq!(
        complete["keys"][0]["columns"],
        json!(["shop_id", "order_id"])
    );
    assert_eq!(
        complete["joins"][0]["columns"][1]["related_column"],
        "order_id"
    );
    assert_eq!(complete["joins"][0]["cardinality"], "many_to_one");
    assert_eq!(complete["columns"][0]["nullable"], false);
    assert!(complete["columns"][1].get("nullable").is_none());
    let reverse = inv
        .schema(b"shop", "orders", &SchemaOptions::default())
        .unwrap();
    assert!(reverse["joins"][0].get("cardinality").is_none());
}

#[test]
fn reviewed_document_and_table_overrides_stay_with_the_selection() {
    let facts = shop();
    let mut docs = reviewed();
    docs.sql = Some("-- Reviewed 🏠\n".into());
    let mut guide = RelationDocs {
        sql: Some("CREATE TABLE reviewed (a);".into()),
        description: Some("Purchased items".into()),
        columns: BTreeMap::from([(
            "shop_id".into(),
            ColumnDocs {
                unit: Some("cents".into()),
                ..ColumnDocs::default()
            },
        )]),
        ..RelationDocs::default()
    };
    let mut joins = facts.relations[0].joins[0].clone();
    joins.columns[0].1 = "hidden".into();
    guide.joins.push(joins);
    docs.relations.insert("orders".into(), guide.clone());
    docs.relations.insert("lines".into(), guide);
    let inv = Inventory::with_docs(&facts, &docs);
    assert_eq!(inv.sql, "-- Reviewed 🏠\n");
    let orders = inv
        .schema(b"store", "orders", &SchemaOptions::default())
        .unwrap();
    assert_eq!(orders["sql"], "CREATE TABLE reviewed (a);");
    let lines = inv
        .schema(b"store", "lines", &SchemaOptions::default())
        .unwrap();
    assert!(!lines["sql"].as_str().unwrap().contains("reviewed"));
    assert!(!lines.to_string().contains("hidden"));
    assert_eq!(lines["columns"][0]["unit"], "cents");
    assert_eq!(lines["description"], "Purchased items");
}

#[test]
fn invalid_page_arguments_and_missing_names_have_distinct_errors() {
    let facts = shop();
    let inv = Inventory::new(&facts);
    for limit in [0, 4194305] {
        assert_eq!(
            inv.schema_sql(
                b"shop",
                &SchemaOptions {
                    max_bytes: Some(limit),
                    cursor: None
                }
            ),
            Err(Error::InvalidLimit)
        );
    }
    assert_eq!(
        inv.catalog(
            b"shop",
            &CatalogOptions {
                kind: Some("anything".into()),
                ..CatalogOptions::default()
            }
        ),
        Err(Error::InvalidKind)
    );
    assert_eq!(
        inv.schema(b"shop", "private", &SchemaOptions::default()),
        Err(Error::MissingRelation)
    );
    assert_eq!(
        inv.schema_sql(b"", &SchemaOptions::default()),
        Err(Error::MissingSource)
    );
}

#[tokio::test]
async fn private_rows_alone_invalidate_cursors_and_drop_host_guidance() {
    let dir = tempfile::tempdir().unwrap();
    let path = dir.path().join("orders.db");
    let pool = Musq::new()
        .create_if_missing(true)
        .open(&path)
        .await
        .unwrap();
    query("CREATE TABLE purchases(tenant INTEGER, shop_id INTEGER, order_id INTEGER)")
        .execute(&pool)
        .await
        .unwrap();
    let selected = async |tenant: i64| {
        let surface = QuerySurface::builder()
            .private_table(
                "CREATE TEMP TABLE _granted(tenant INTEGER PRIMARY KEY) STRICT",
                move |_,_,sink| Box::pin(async move {
                    sink.push(vec![Value::Integer { value:tenant, type_info:None }])
                })
            )
            .private_views("CREATE TEMP VIEW _orders AS SELECT shop_id,order_id FROM _granted JOIN main.purchases USING(tenant)")
            .public_views("CREATE TEMP VIEW orders AS SELECT shop_id,order_id FROM _orders")
            .build()
            .unwrap()
            .describe_columns("orders", [("shop_id", "Shop identifier. ".repeat(12))])
            .unwrap();
        let reader = ReadOnlySandbox::from_surface(&path, false, surface)
            .read_session(&SandboxQueryOptions::new())
            .await
            .unwrap();
        let facts = reader.inventory().await.unwrap();
        reader.close().await.unwrap();
        facts
    };
    let one = selected(548706).await;
    let two = selected(548707).await;
    for hidden in ["tenant", "purchases", "_granted", "_orders", "548706"] {
        assert!(!one.schema_sql().contains(hidden));
    }
    assert!(one.selection != two.selection);
    let first = Inventory::new(&one);
    let other = Inventory::new(&two);
    assert_eq!(first.id, other.id);
    assert_eq!(first.version, other.version);
    let page = first
        .schema_sql(
            b"orders",
            &SchemaOptions {
                max_bytes: Some(246),
                cursor: None,
            },
        )
        .unwrap();
    let next = SchemaOptions {
        max_bytes: None,
        cursor: Some(page["next_cursor"].as_str().unwrap().to_owned()),
    };
    let reopened = selected(548706).await;
    assert!(
        Inventory::new(&reopened)
            .schema_sql(b"orders", &next)
            .is_ok()
    );
    assert_eq!(
        other.schema_sql(b"orders", &next),
        Err(Error::StaleSelection)
    );
    let docs = SchemaDocs {
        selection: one.selection.clone(),
        sql: Some("-- private reviewed document".into()),
        ..reviewed()
    };
    assert_eq!(
        Inventory::with_docs(&one, &docs).sql,
        "-- private reviewed document"
    );
    assert_eq!(Inventory::with_docs(&two, &docs).sql, other.sql);
}

#[test]
fn catalog_cursor_rejects_new_filter_or_kind_but_accepts_a_new_budget() {
    let mut facts = shop();
    facts.relations = (0..45).map(|i| table(&format!("group_{i:02}"))).collect();
    let inv = Inventory::new(&facts);
    let mut options = CatalogOptions {
        max_bytes: Some(430),
        search: Some("GROUP".to_owned()),
        ..CatalogOptions::default()
    };
    let first = inv.catalog(b"shop", &options).unwrap();
    let token = first["next_cursor"].as_str().unwrap();
    options.cursor = Some(token.to_string());
    options.search = Some("group_00".into());
    assert_eq!(inv.catalog(b"shop", &options), Err(Error::StaleSelection));
    options.search = Some("group".into());
    options.kind = Some("function".into());
    assert_eq!(inv.catalog(b"shop", &options), Err(Error::StaleSelection));
    options.kind = Some("relation".into());
    options.max_bytes = Some(5000);
    let last = inv.catalog(b"shop", &options).unwrap();
    assert!(last.get("next_cursor").is_none());
    let names: Vec<_> = [&first, &last]
        .into_iter()
        .flat_map(|page| {
            page["entries"]
                .as_array()
                .unwrap()
                .iter()
                .map(|entry| entry["name"].as_str().unwrap())
        })
        .collect();
    assert!(
        names
            .iter()
            .copied()
            .eq(facts.relations.iter().map(|entry| entry.name.as_str()))
    );
}

#[test]
fn table_functions_link_to_one_public_shape() {
    let mut facts = shop();
    facts.relations[0].kind = "table_function".into();
    facts.functions.push(SandboxFunctionInfo {
        name: "lines".into(),
        kind: "table_function".into(),
        metadata: FunctionMetadata::default(),
    });
    let mut docs = reviewed();
    docs.relations.insert(
        "lines".into(),
        RelationDocs {
            description: Some("Purchased items".into()),
            arguments: vec![(
                "order".into(),
                ColumnDocs {
                    description: Some("Order number".into()),
                    ..ColumnDocs::default()
                },
            )],
            ..RelationDocs::default()
        },
    );
    let inv = Inventory::with_docs(&facts, &docs);
    let catalog = inv
        .catalog(
            b"shop",
            &CatalogOptions {
                kind: Some("function".into()),
                search: Some("purchased".into()),
                ..CatalogOptions::default()
            },
        )
        .unwrap();
    assert_eq!(
        catalog["entries"],
        json!([{"name":"lines","relation":"lines","kind":"table_function"}])
    );
    let schema = inv
        .schema(b"shop", "lines", &SchemaOptions::default())
        .unwrap();
    assert_eq!(
        schema["arguments"],
        json!([{"name":"order","description":"Order number"}])
    );
    assert_eq!(schema["caveats"], json!(["Read-only result."]));
    assert!(
        schema["sql"]
            .as_str()
            .unwrap()
            .starts_with("-- Read-only result.")
    );
}

#[test]
fn reviewed_examples_keep_the_public_signature() {
    let facts = shop();
    let mut guide = reviewed();
    guide.functions.insert(
        "charge".into(),
        FunctionMetadata {
            examples: vec!["charge(99)".to_owned()],
            ..FunctionMetadata::default()
        },
    );
    let inv = Inventory::with_docs(&facts, &guide);
    let options = CatalogOptions {
        kind: Some("function".into()),
        search: Some("CAFÉ".into()),
        ..CatalogOptions::default()
    };
    let catalog = inv.catalog(b"shop", &options).unwrap();
    assert_eq!(catalog["entries"][0]["signature"], "charge(price)");
    assert_eq!(catalog["entries"][0]["examples"], json!(["charge(99)"]));
    let original = Inventory::new(&facts);
    assert_eq!(original.id, inv.id);
    assert_ne!(original.version, inv.version);
}
