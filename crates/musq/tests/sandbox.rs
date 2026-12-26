//! Integration tests for `ReadOnlySandbox`, composable `QuerySurface` unions,
//! pre-authorizer `prepare_hooks`, authorizer enforcement, limits, timeouts,
//! row/byte caps, and `fleet_query`.

#[cfg(test)]
mod tests {
    use std::{
        collections::{BTreeMap, HashMap},
        fs,
        path::Path,
        result::Result as StdResult,
        sync::Arc,
        time::Duration,
    };

    use musq::{
        ActionCode, BindingError, Connection, Database, DatabaseOptions, Error, FileIdentity,
        FunctionFlags, Module, Musq, QueryCompletion, QuerySurface, ReadOnlySandbox, Result,
        SandboxBindings, SandboxColumnInfo, SandboxError, SandboxFailureKind, SandboxQueryOptions,
        SandboxRejection, SandboxStage, SandboxTableInfo, Text, Transaction, Value,
        ensure_no_live_wal,
        error::{ExtendedErrCode, PrimaryErrCode},
        fleet_query, fleet_query_pinned, query, query_as,
    };
    use tempfile::tempdir;

    /// Module A exposing `v_a_items` over `a_items` and a pre-auth scalar
    /// function `a_secret_lookup(id)` that reads raw `a_secrets` before the
    /// authorizer locks down raw tables.
    struct ModA;

    impl Module for ModA {
        const ID: &'static str = "sandbox.mod_a";
        const TABLE_PREFIX: &'static str = "a_";
        const SCHEMA_VERSION: u32 = 1;

        async fn install(tx: &mut Transaction<&mut Connection>) -> Result<()> {
            query(
                "CREATE TABLE a_items (
                    id INTEGER PRIMARY KEY,
                    name TEXT NOT NULL,
                    internal_secret TEXT NOT NULL
                 )",
            )
            .execute(&**tx)
            .await?;
            query(
                "CREATE TABLE a_secrets (
                    item_id INTEGER PRIMARY KEY REFERENCES a_items(id),
                    payload TEXT NOT NULL
                 )",
            )
            .execute(&**tx)
            .await?;
            Ok(())
        }

        fn query_surface(&self) -> QuerySurface {
            QuerySurface::new()
                .with_temp_view("CREATE TEMP VIEW v_a_items AS SELECT id, name FROM main.a_items;")
                .with_allowed_view("v_a_items")
                .with_allowed_function("a_secret_lookup")
                .with_prepare_hook(|conn, sql, _work| {
                    let needed = sql.to_ascii_lowercase().contains("a_secret_lookup");
                    Box::pin(async move {
                        let map: Arc<HashMap<i64, String>> = if needed {
                            let rows: Vec<(i64, String)> =
                                query_as("SELECT item_id, payload FROM a_secrets")
                                    .fetch_all(&*conn)
                                    .await?;
                            Arc::new(rows.into_iter().collect())
                        } else {
                            Arc::new(HashMap::new())
                        };
                        conn.register_function(
                            "a_secret_lookup",
                            1,
                            FunctionFlags {
                                deterministic: true,
                                direct_only: true,
                                innocuous: false,
                            },
                            move |args| {
                                let id = args[0].int64().unwrap_or(-1);
                                Ok(match map.get(&id) {
                                    Some(text) => Value::Text {
                                        value: Text::new(text.clone()),
                                        type_info: None,
                                    },
                                    None => Value::Null { type_info: None },
                                })
                            },
                        )
                        .await
                    })
                })
        }
    }

    /// Module B depending on Module A, exposing `v_b_tags` and a stateless
    /// custom scalar function `b_shout(text)`.
    struct ModB;

    impl Module for ModB {
        const ID: &'static str = "sandbox.mod_b";
        const TABLE_PREFIX: &'static str = "b_";
        const SCHEMA_VERSION: u32 = 1;
        const DEPENDS_ON: &'static [&'static str] = &["sandbox.mod_a"];

        async fn install(tx: &mut Transaction<&mut Connection>) -> Result<()> {
            query(
                "CREATE TABLE b_tags (
                    id INTEGER PRIMARY KEY,
                    item_id INTEGER NOT NULL REFERENCES a_items(id),
                    tag TEXT NOT NULL
                 )",
            )
            .execute(&**tx)
            .await?;
            Ok(())
        }

        fn query_surface(&self) -> QuerySurface {
            QuerySurface::new()
                .with_temp_view(
                    "CREATE TEMP VIEW v_b_tags AS SELECT id, item_id, tag FROM main.b_tags;",
                )
                .with_allowed_view("v_b_tags")
                .with_scalar_function(
                    "b_shout",
                    1,
                    FunctionFlags {
                        deterministic: true,
                        direct_only: true,
                        innocuous: false,
                    },
                    |args, _work| {
                        let text = args[0].text().unwrap_or("");
                        Ok(Value::Text {
                            value: Text::new(format!("{}!", text.to_ascii_uppercase())),
                            type_info: None,
                        })
                    },
                )
        }
    }

    /// Seed one database with ModA + ModB and sample rows.
    async fn seed_db(path: &Path, prefix: &str) -> anyhow::Result<Database> {
        let db = Database::open(path, DatabaseOptions::new()).await?;
        db.mount(ModA).await?;
        db.mount(ModB).await?;
        let prefix = prefix.to_owned();
        db.write(async move |tx| {
            for idx in 1_i64..=5 {
                query("INSERT INTO a_items (id, name, internal_secret) VALUES (?, ?, ?)")
                    .bind(idx)
                    .bind(format!("{prefix}-item-{idx}"))
                    .bind(format!("hidden-{idx}"))
                    .execute(&**tx)
                    .await?;
                query("INSERT INTO a_secrets (item_id, payload) VALUES (?, ?)")
                    .bind(idx)
                    .bind(format!("decoded-{prefix}-{idx}"))
                    .execute(&**tx)
                    .await?;
                query("INSERT INTO b_tags (id, item_id, tag) VALUES (?, ?, ?)")
                    .bind(idx)
                    .bind(idx)
                    .bind(format!("tag{idx}"))
                    .execute(&**tx)
                    .await?;
            }
            Ok::<_, Error>(())
        })
        .await?;
        Ok(db)
    }

    #[tokio::test]
    async fn narrowing_removes_the_hidden_tables_count_probe() -> anyhow::Result<()> {
        let dir = tempdir()?;
        let path = dir.path().join("narrow.db");
        let db = seed_db(&path, "counts").await?;
        db.write(async move |tx| {
            query(
                "CREATE TABLE a(id INTEGER); CREATE TABLE b(id INTEGER);
                   INSERT INTO a VALUES (1); INSERT INTO b VALUES (1), (2);",
            )
            .execute(&**tx)
            .await?;
            Ok::<_, Error>(())
        })
        .await?;
        let mut surface = QuerySurface::new()
            .with_temp_view(
                "CREATE TEMP VIEW a AS SELECT * FROM main.a;
                             CREATE TEMP VIEW b AS SELECT * FROM main.b;",
            )
            .with_allowed_views(["a", "b"]);
        surface.retain_views(|name| name == "a");
        let sandbox = ReadOnlySandbox::from_surface(&path, false, surface);
        let opts = SandboxQueryOptions::new();
        for sql in [
            "SELECT count(*) FROM main.b",
            "SELECT count(*) FROM main.a",
            "SELECT count(*) FROM a JOIN main.a AS hidden",
            "SELECT count(*) FROM main.b AS a",
            "WITH c AS (SELECT count(*) FROM main.b) SELECT * FROM c",
            "SELECT count(*) FROM (WITH c AS (SELECT 1 FROM main.b) SELECT * FROM c)",
        ] {
            let result = sandbox.query(sql, &SandboxBindings::None, &opts).await;
            assert!(
                matches!(result, Err(Error::Sandbox(_))),
                "{sql}: {result:?}"
            );
        }
        let result = sandbox
            .query("SELECT count(*) FROM a", &SandboxBindings::None, &opts)
            .await?;
        assert_eq!(result.rows[0][0].int64()?, 1);
        db.close().await?;
        Ok(())
    }

    #[tokio::test]
    async fn misspelled_binding_does_not_reuse_another_value() -> anyhow::Result<()> {
        let dir = tempdir()?;
        let db = seed_db(&dir.path().join("names.db"), "bindings").await?;
        let sandbox = ReadOnlySandbox::new(&db, &[ModA::ID, ModB::ID])?;
        let params = BTreeMap::from([
            (
                "trcae".to_owned(),
                Value::Text {
                    value: "secret-one".into(),
                    type_info: None,
                },
            ),
            (
                "source".to_owned(),
                Value::Text {
                    value: "secret-two".into(),
                    type_info: None,
                },
            ),
        ]);
        let error = sandbox
            .query(
                "SELECT :trace, :source",
                &SandboxBindings::Named(params),
                &SandboxQueryOptions::new(),
            )
            .await
            .unwrap_err();
        assert!(
            matches!(&error, Error::Sandbox(SandboxError::Binding(BindingError::Names { missing, unexpected })) if missing == &["trace"] && unexpected == &["trcae"])
        );
        let message = error.to_string();
        assert!(
            message.contains("trace") && message.contains("trcae"),
            "{error}"
        );
        assert!(!message.contains("secret-"));
        db.close().await?;
        Ok(())
    }

    fn integer(value: i64) -> Value {
        Value::Integer {
            value,
            type_info: None,
        }
    }

    #[tokio::test]
    async fn strict_bindings_use_the_slots_of_the_authorized_statement() -> anyhow::Result<()> {
        let dir = tempdir()?;
        let db = seed_db(&dir.path().join("slots.db"), "slots").await?;
        let sandbox = ReadOnlySandbox::new(&db, &[ModA::ID, ModB::ID])?;
        let opts = SandboxQueryOptions::new();
        let named = SandboxBindings::named([
            ("@z".into(), integer(1)),
            ("a".into(), integer(2)),
            ("third".into(), Value::Null { type_info: None }),
        ])?;
        let rows = sandbox
            .query(
                "SELECT :z AS \"?1\", @a AS [?:z], :z AS `$x`, $third, '?:outside' /* ?1 */; -- @x",
                &named,
                &opts,
            )
            .await?
            .rows;
        let row = &rows[0];
        assert_eq!(
            [row[0].int64()?, row[1].int64()?, row[2].int64()?],
            [1, 2, 1]
        );
        assert!(matches!(row[3], Value::Null { .. }));
        assert_eq!(row[4].text()?, "?:outside");

        let positional = SandboxBindings::Positional((1..=10).map(integer).collect());
        let rows = sandbox
            .query(
                "SELECT ?10,?9,?8,?7,?6,?5,?4,?3,?2,?1,?10",
                &positional,
                &opts,
            )
            .await?
            .rows;
        let values: Vec<_> = rows[0]
            .iter()
            .map(Value::int64)
            .collect::<StdResult<_, _>>()?;
        assert_eq!(values, [10, 9, 8, 7, 6, 5, 4, 3, 2, 1, 10]);
        let rows = sandbox
            .query(
                "SELECT ?, ?",
                &SandboxBindings::Positional(vec![integer(7), integer(5)]),
                &opts,
            )
            .await?
            .rows;
        assert_eq!([rows[0][0].int64()?, rows[0][1].int64()?], [7, 5]);
        db.close().await?;
        Ok(())
    }

    #[tokio::test]
    async fn strict_bindings_reject_mixed_styles_gaps_and_unused_inputs() -> anyhow::Result<()> {
        let dir = tempdir()?;
        let db = seed_db(&dir.path().join("bad.db"), "bad").await?;
        let sandbox = ReadOnlySandbox::new(&db, &[ModA::ID, ModB::ID])?;
        let opts = SandboxQueryOptions::new();
        let one = SandboxBindings::Positional(vec![integer(1)]);
        let two = SandboxBindings::Positional(vec![integer(1), integer(2)]);
        let named = SandboxBindings::named([("a".into(), integer(1))])?;
        let aliases = [("a".to_owned(), integer(1)), (":a".to_owned(), integer(2))];
        assert!(SandboxBindings::named(aliases.clone()).is_err());
        let duplicate = SandboxBindings::Named(BTreeMap::from(aliases));
        for (sql, args) in [
            ("SELECT :a, ?1", &named),
            ("SELECT ?, ?1", &one),
            ("SELECT ?1, ?", &two),
            ("SELECT ?2", &two),
            ("SELECT ?1, ?3", &two),
            ("SELECT ?0", &one),
            ("SELECT ?9999999", &one),
            ("SELECT :a, @a", &named),
            ("SELECT :a", &duplicate),
            ("SELECT :a", &one),
            ("SELECT ?", &named),
            ("SELECT :a", &SandboxBindings::None),
            ("SELECT ?", &SandboxBindings::None),
            ("SELECT ?", &two),
            ("SELECT 1", &named),
            ("SELECT 1", &one),
        ] {
            let result = sandbox.query(sql, args, &opts).await;
            assert!(
                matches!(result, Err(Error::Sandbox(SandboxError::Binding(_)))),
                "{sql}: {result:?}"
            );
        }
        for sql in ["SELECT $1", "SELECT :1", "SELECT @1"] {
            for args in [&SandboxBindings::None, &one, &named] {
                assert!(matches!(
                    sandbox.query(sql, args, &opts).await,
                    Err(Error::Sandbox(SandboxError::Binding(
                        BindingError::InvalidName(_)
                    )))
                ));
            }
        }
        db.close().await?;
        Ok(())
    }

    #[tokio::test]
    async fn fleet_bindings_use_the_same_checks_even_with_a_zero_row_limit() -> anyhow::Result<()> {
        let dir = tempdir()?;
        let path = dir.path().join("part.db");
        let db = seed_db(&path, "fleet").await?;
        let surface = db.query_surface(&[ModA::ID, ModB::ID])?;
        db.close().await?;
        let args = SandboxBindings::Positional(vec![integer(31)]);
        let opts = SandboxQueryOptions::new();
        let result = fleet_query(&[&path], &surface, "SELECT ?1, ?1", &args, &opts).await?;
        assert_eq!(result.rows[0][2].int64()?, 31);
        for opts in [opts.clone(), opts.max_rows(0)] {
            let result = fleet_query(&[&path], &surface, "SELECT 1", &args, &opts).await;
            assert!(matches!(
                result,
                Err(Error::Sandbox(SandboxError::Binding(BindingError::Count {
                    expected: 0,
                    supplied: 1
                })))
            ));
            assert!(
                fleet_query::<&Path>(&[], &surface, "SELECT ?", &args, &opts)
                    .await
                    .is_err()
            );
        }
        Ok(())
    }

    #[tokio::test]
    async fn co_mounted_views_custom_functions_and_params() -> anyhow::Result<()> {
        let dir = tempdir()?;
        let db_path = dir.path().join("sandbox.db");
        let db = seed_db(&db_path, "db1").await?;

        let sandbox = ReadOnlySandbox::new(&db, &[ModA::ID, ModB::ID])?;
        let mut params = BTreeMap::new();
        params.insert(
            "min_id".to_owned(),
            Value::Integer {
                value: 3,
                type_info: None,
            },
        );

        let res = sandbox
            .query(
                "SELECT a.id, a.name, b_shout(b.tag) AS loud_tag, a_secret_lookup(a.id) AS secret
                 FROM v_a_items a
                 JOIN v_b_tags b ON b.item_id = a.id
                 WHERE a.id >= :min_id
                 ORDER BY a.id ASC",
                &SandboxBindings::Named(params),
                &SandboxQueryOptions::new(),
            )
            .await?;

        assert_eq!(res.completion, QueryCompletion::Complete);
        assert_eq!(res.columns, ["id", "name", "loud_tag", "secret"]);
        assert_eq!(res.rows.len(), 3);
        assert_eq!(res.rows[0][0].int64()?, 3);
        assert_eq!(res.rows[0][1].text()?, "db1-item-3");
        assert_eq!(res.rows[0][2].text()?, "TAG3!");
        assert_eq!(res.rows[0][3].text()?, "decoded-db1-3");

        // SQLite may flatten the view for a count.
        let count_res = sandbox
            .query(
                "SELECT count(*) AS n FROM v_a_items",
                &SandboxBindings::None,
                &SandboxQueryOptions::new(),
            )
            .await?;
        assert_eq!(count_res.rows[0][0].int64()?, 5);

        db.close().await?;
        Ok(())
    }

    #[tokio::test]
    async fn blocks_catalog_raw_tables_writes_pragmas_attach_and_multi_statement()
    -> anyhow::Result<()> {
        let dir = tempdir()?;
        let db_path = dir.path().join("blocked.db");
        let db = seed_db(&db_path, "blk").await?;
        let sandbox = ReadOnlySandbox::new(&db, &[ModA::ID, ModB::ID])?;
        let empty = SandboxBindings::None;
        let opts = SandboxQueryOptions::new();

        let authorizer_denied_queries = [
            "SELECT * FROM _musq_modules",
            "SELECT * FROM sqlite_schema",
            "SELECT * FROM sqlite_master",
            "SELECT * FROM a_items",
            "SELECT * FROM a_secrets",
            "SELECT internal_secret FROM a_items",
            "INSERT INTO a_items (id, name, internal_secret) VALUES (99, 'x', 'y')",
            "UPDATE a_items SET name = 'pwned'",
            "DELETE FROM a_items",
            "PRAGMA table_info(a_items)",
            "PRAGMA user_version",
            "ATTACH DATABASE ':memory:' AS extra",
            "SELECT sqlite_version()",
        ];

        for sql in authorizer_denied_queries {
            let err = sandbox.query(sql, &empty, &opts).await.unwrap_err();
            assert!(
                matches!(err, Error::Sandbox(SandboxError::Denied(_))),
                "expected SandboxError::Denied for `{sql}`, got: {err:?}"
            );
        }

        let pre_rejected_queries = [
            "SELECT * FROM v_a_items; SELECT * FROM v_b_tags",
            "   ;  ",
            "/* unterminated",
        ];

        for sql in pre_rejected_queries {
            let err = sandbox.query(sql, &empty, &opts).await.unwrap_err();
            assert!(
                matches!(err, Error::Sandbox(SandboxError::Rejected(_))),
                "expected SandboxError::Rejected for `{sql}`, got: {err:?}"
            );
        }

        // Even if a surface attempts to allowlist `_musq_modules` or
        // `sqlite_schema`, the authorizer hard-denies them.
        let malicious_surface = QuerySurface::new()
            .with_allowed_view("_musq_modules")
            .with_allowed_view("sqlite_schema");
        let hard_sandbox = ReadOnlySandbox::from_surface(db.path(), false, malicious_surface);
        for sql in [
            "SELECT count(*) FROM _musq_modules",
            "SELECT count(*) FROM sqlite_schema",
        ] {
            let err = hard_sandbox.query(sql, &empty, &opts).await.unwrap_err();
            assert!(
                matches!(err, Error::Sandbox(SandboxError::Rejected(_))),
                "expected rejection of missing TEMP definition for `{sql}`, got: {err:?}"
            );
        }

        db.close().await?;
        Ok(())
    }

    #[tokio::test]
    async fn oversized_first_row_is_a_failure() -> anyhow::Result<()> {
        let dir = tempdir()?;
        let db = seed_db(&dir.path().join("oversize.db"), "wide").await?;
        let sandbox = ReadOnlySandbox::new(&db, &[ModA::ID])?;
        let outcome = sandbox
            .query(
                "SELECT printf('%8192s', 'wide') AS payload",
                &SandboxBindings::None,
                &SandboxQueryOptions::new().max_bytes(512),
            )
            .await;
        assert!(matches!(
            outcome,
            Err(Error::Sandbox(SandboxError::OutputTooLarge {
                max_bytes: 512
            }))
        ));
        db.close().await?;
        Ok(())
    }

    #[tokio::test]
    async fn enforces_row_cap_byte_cap_limits_and_timeout() -> anyhow::Result<()> {
        let dir = tempdir()?;
        let db_path = dir.path().join("caps.db");
        let db = seed_db(&db_path, "cap").await?;
        let sandbox = ReadOnlySandbox::new(&db, &[ModA::ID, ModB::ID])?;
        let empty = SandboxBindings::None;

        // Row cap truncation.
        let row_capped = sandbox
            .query(
                "SELECT id, name FROM v_a_items ORDER BY id",
                &empty,
                &SandboxQueryOptions::new().max_rows(2),
            )
            .await?;
        assert_eq!(row_capped.completion, QueryCompletion::RowLimit);
        assert_eq!(row_capped.rows.len(), 2);

        // Include the column list and fixed framing in the exact-fit budget.
        let first = sandbox
            .query(
                "SELECT id, name FROM v_a_items ORDER BY id",
                &empty,
                &SandboxQueryOptions::new().max_rows(1),
            )
            .await?;
        let byte_capped = sandbox
            .query(
                "SELECT id, name FROM v_a_items ORDER BY id",
                &empty,
                &SandboxQueryOptions::new().max_bytes(first.estimated_bytes),
            )
            .await?;
        assert_eq!(byte_capped.completion, QueryCompletion::ByteLimit);
        assert_eq!(byte_capped.rows.len(), 1);

        // SQLite compound select limit enforcement.
        let limit_err = sandbox
            .query(
                "SELECT 1 UNION ALL SELECT 2 UNION ALL SELECT 3",
                &empty,
                &SandboxQueryOptions::new().limit_compound_select(2),
            )
            .await
            .unwrap_err();
        assert!(
            matches!(&limit_err, Error::Sandbox(SandboxError::Sqlite(failure)) if failure.kind == SandboxFailureKind::Resource),
            "expected resource failure, got {limit_err:?}"
        );

        // Statement timeout enforcement via recursive CTE.
        let timeout_err = sandbox
            .query(
                "WITH RECURSIVE cnt(x) AS (SELECT 1 UNION ALL SELECT x + 1 FROM cnt WHERE x < 100000000)
                 SELECT sum(x) FROM cnt",
                &empty,
                &SandboxQueryOptions::new().timeout(Duration::from_millis(25)),
            )
            .await
            .unwrap_err();
        assert!(
            matches!(
                &timeout_err,
                Error::Sandbox(SandboxError::Timeout(msg)) if msg.contains("0.025s")
            ),
            "expected Timeout naming 0.025s limit, got {timeout_err:?}"
        );

        db.close().await?;
        Ok(())
    }

    #[tokio::test]
    async fn fleet_query_merges_multiple_files_and_archives_with_global_caps() -> anyhow::Result<()>
    {
        let dir = tempdir()?;
        let p1 = dir.path().join("one.db");
        let p2 = dir.path().join("two.db");
        let arch2 = dir.path().join("two-archive.db");

        let db1 = seed_db(&p1, "first").await?;
        let db2 = seed_db(&p2, "second").await?;
        db2.export_archive(&arch2).await?;

        let surface = db1.query_surface(&[ModA::ID, ModB::ID])?;
        db1.close().await?;
        db2.close().await?;

        let empty = SandboxBindings::None;
        let all = fleet_query(
            &[&p1, &arch2],
            &surface,
            "SELECT a.id, a.name, b.tag FROM v_a_items a JOIN v_b_tags b ON b.item_id = a.id ORDER BY a.id",
            &empty,
            &SandboxQueryOptions::new(),
        )
        .await?;

        assert_eq!(all.completion, QueryCompletion::Complete);
        assert_eq!(all.columns, ["source_file", "id", "name", "tag"]);
        assert_eq!(all.rows.len(), 10);
        assert!(all.rows[0][0].text()?.ends_with("one.db"));
        assert_eq!(all.rows[0][2].text()?, "first-item-1");
        assert!(all.rows[5][0].text()?.ends_with("two-archive.db"));
        assert_eq!(all.rows[5][2].text()?, "second-item-1");

        // Global max_rows cap across files.
        let capped = fleet_query(
            &[&p1, &arch2],
            &surface,
            "SELECT id, name FROM v_a_items ORDER BY id",
            &empty,
            &SandboxQueryOptions::new().max_rows(7),
        )
        .await?;
        assert_eq!(capped.completion, QueryCompletion::RowLimit);
        assert_eq!(capped.rows.len(), 7);

        // Immutable archive query via from_surface.
        let imm_sandbox = ReadOnlySandbox::from_surface(&arch2, true, surface);
        let imm_res = imm_sandbox
            .query(
                "SELECT id, a_secret_lookup(id) FROM v_a_items WHERE id = 2",
                &empty,
                &SandboxQueryOptions::new(),
            )
            .await?;
        assert_eq!(imm_res.rows.len(), 1);
        assert_eq!(imm_res.rows[0][1].text()?, "decoded-second-2");

        Ok(())
    }

    /// A fleet result is a prefix: once a row passes the byte cap, no row of a
    /// later file follows, even one small enough to fit.
    #[tokio::test]
    async fn fleet_query_stops_at_the_first_row_past_the_byte_cap() -> anyhow::Result<()> {
        let dir = tempdir()?;
        let long_dir = dir.path().join("x".repeat(100));
        fs::create_dir(&long_dir)?;
        let long = long_dir.join("one.db");
        let short = dir.path().join("two.db");
        let db1 = seed_db(&long, "first").await?;
        let db2 = seed_db(&short, "second").await?;
        let surface = db1.query_surface(&[ModA::ID, ModB::ID])?;
        db1.close().await?;
        db2.close().await?;

        // The cap fits one row of each file, but not two from the first file.
        let sample = fleet_query(
            &[&long, &short],
            &surface,
            "SELECT id FROM v_a_items ORDER BY id LIMIT 1",
            &SandboxBindings::None,
            &SandboxQueryOptions::new(),
        )
        .await?;
        let max_bytes = sample.estimated_bytes;
        let capped = fleet_query(
            &[&long, &short],
            &surface,
            "SELECT id FROM v_a_items ORDER BY id",
            &SandboxBindings::None,
            &SandboxQueryOptions::new().max_bytes(max_bytes),
        )
        .await?;

        assert_eq!(capped.completion, QueryCompletion::ByteLimit);
        assert_eq!(capped.rows.len(), 1);
        assert!(capped.rows[0][0].text()?.ends_with("one.db"));
        Ok(())
    }

    #[cfg(feature = "json")]
    #[tokio::test]
    async fn json_param_and_row_helpers_round_trip() -> anyhow::Result<()> {
        use musq::json::{decode, encode};
        use serde_json::json;

        let dir = tempdir()?;
        let db_path = dir.path().join("json.db");
        let db = seed_db(&db_path, "js").await?;

        let id = json!({"type":"integer","value":"2"});
        let values = SandboxBindings::Named(BTreeMap::from([("id".to_owned(), decode(&id)?)]));
        let sandbox = ReadOnlySandbox::new(&db, &[ModA::ID, ModB::ID])?;
        let res = sandbox
            .query(
                "SELECT id, name FROM v_a_items WHERE id = :id",
                &values,
                &SandboxQueryOptions::new(),
            )
            .await?;
        assert_eq!(res.rows.len(), 1);
        assert_eq!(encode(&res.rows[0][0])?, id);
        assert_eq!(
            encode(&res.rows[0][1])?,
            json!({"type":"text","value":"js-item-2"})
        );
        assert!(decode(&json!([1, 2])).is_err());

        db.close().await?;
        Ok(())
    }

    #[tokio::test]
    async fn rejects_colliding_main_view_and_main_table() -> anyhow::Result<()> {
        let dir = tempdir()?;
        let db_path = dir.path().join("collide.db");
        let db = seed_db(&db_path, "col").await?;

        // A colliding table in `main` with the same name as a TEMP view cannot
        // be queried directly via `main.v_evil`.
        db.write(async |tx| {
            query("CREATE TABLE v_evil (secret TEXT NOT NULL)")
                .execute(&**tx)
                .await?;
            query("INSERT INTO v_evil (secret) VALUES ('classified')")
                .execute(&**tx)
                .await?;
            Ok::<_, Error>(())
        })
        .await?;

        let table_surface = QuerySurface::new()
            .with_temp_view("CREATE TEMP VIEW v_evil AS SELECT 'public' AS ok;")
            .with_allowed_view("v_evil");
        let table_sandbox = ReadOnlySandbox::from_surface(db.path(), false, table_surface);
        let empty = SandboxBindings::None;
        let opts = SandboxQueryOptions::new();

        let err = table_sandbox
            .query("SELECT secret FROM main.v_evil", &empty, &opts)
            .await
            .unwrap_err();
        assert!(matches!(err, Error::Sandbox(SandboxError::Denied(_))));
        let ok_res = table_sandbox
            .query("SELECT ok FROM v_evil", &empty, &opts)
            .await?;
        assert_eq!(ok_res.rows[0][0].text()?, "public");

        // A colliding persistent VIEW in `main` with the same name as an
        // allowlisted TEMP view is rejected outright so `main.<view>` cannot
        // spoof `trigger_or_view` in SQLite's authorizer.
        db.write(async |tx| {
            query("CREATE VIEW v_a_items AS SELECT internal_secret FROM a_items")
                .execute(&**tx)
                .await?;
            Ok::<_, Error>(())
        })
        .await?;

        let sandbox = ReadOnlySandbox::new(&db, &[ModA::ID, ModB::ID])?;
        for sql in [
            "SELECT internal_secret FROM main.v_a_items",
            "SELECT 1 FROM main.v_a_items",
            "SELECT id, name FROM v_a_items",
        ] {
            let err = sandbox.query(sql, &empty, &opts).await.unwrap_err();
            assert!(
                matches!(err, Error::Sandbox(SandboxError::Rejected(_))),
                "expected colliding main view rejection for `{sql}`, got {err:?}"
            );
        }

        db.close().await?;
        Ok(())
    }

    #[tokio::test]
    async fn empty_query_and_empty_fleet_query_preserve_columns() -> anyhow::Result<()> {
        let dir = tempdir()?;
        let p1 = dir.path().join("empty1.db");
        let p2 = dir.path().join("empty2.db");
        let db1 = seed_db(&p1, "e1").await?;
        let db2 = seed_db(&p2, "e2").await?;

        let sandbox = ReadOnlySandbox::new(&db1, &[ModA::ID, ModB::ID])?;
        let empty = SandboxBindings::None;
        let res = sandbox
            .query(
                "SELECT id, name AS item_label FROM v_a_items WHERE id = 9999",
                &empty,
                &SandboxQueryOptions::new(),
            )
            .await?;
        assert!(res.rows.is_empty());
        assert_eq!(res.completion, QueryCompletion::Complete);
        assert_eq!(res.columns, ["id", "item_label"]);

        let capped_zero = sandbox
            .query(
                "SELECT id, name FROM v_a_items",
                &empty,
                &SandboxQueryOptions::new().max_rows(0),
            )
            .await?;
        assert!(capped_zero.rows.is_empty());
        assert_eq!(capped_zero.completion, QueryCompletion::RowLimit);
        assert_eq!(capped_zero.columns, ["id", "name"]);

        let surface = db1.query_surface(&[ModA::ID, ModB::ID])?;
        db1.close().await?;
        db2.close().await?;

        let fleet_empty = fleet_query(
            &[&p1, &p2],
            &surface,
            "SELECT id, name AS item_label FROM v_a_items WHERE id < 0",
            &empty,
            &SandboxQueryOptions::new(),
        )
        .await?;
        assert!(fleet_empty.rows.is_empty());
        assert_eq!(fleet_empty.completion, QueryCompletion::Complete);
        assert_eq!(fleet_empty.columns, ["source_file", "id", "item_label"]);

        Ok(())
    }

    #[tokio::test]
    async fn retain_views_excludes_views_from_queries_and_catalog() -> anyhow::Result<()> {
        let dir = tempdir()?;
        let db_path = dir.path().join("retain.db");
        let db = seed_db(&db_path, "ret").await?;

        let wf_surface = QuerySurface::new()
            .with_temp_view("CREATE TEMP VIEW v_wf_runs AS SELECT id, name FROM main.a_items;")
            .with_allowed_view("v_wf_runs")
            .describe_view("v_wf_runs", "Internal workflow runs")
            .unwrap();
        let mut surface =
            QuerySurface::union([&db.query_surface(&[ModA::ID, ModB::ID])?, &wf_surface]).unwrap();
        surface = surface.describe_view("v_a_items", "Public items").unwrap();

        surface.retain_views(|name| !name.starts_with("v_wf_"));

        let sandbox = ReadOnlySandbox::from_surface(db.path(), false, surface);
        let empty = SandboxBindings::None;
        let opts = SandboxQueryOptions::new();

        // Retained views still work.
        let ok = sandbox
            .query("SELECT id FROM v_a_items WHERE id = 1", &empty, &opts)
            .await?;
        assert_eq!(ok.rows.len(), 1);

        // Excluded view is denied by the authorizer.
        let denied = sandbox
            .query("SELECT id FROM v_wf_runs", &empty, &opts)
            .await
            .unwrap_err();
        assert!(matches!(denied, Error::Sandbox(SandboxError::Denied(_))));

        // Catalog lists only retained views and refuses excluded views.
        let tables = sandbox.tables(&SandboxQueryOptions::new()).await?;
        let names: Vec<&str> = tables.iter().map(|t| t.name.as_str()).collect();
        assert_eq!(names, ["v_a_items", "v_b_tags"]);
        assert_eq!(tables[0].description.as_deref(), Some("Public items"));

        let schema_err = sandbox
            .schema("v_wf_runs", &SandboxQueryOptions::new())
            .await
            .unwrap_err();
        assert!(matches!(
            schema_err,
            Error::Sandbox(SandboxError::Rejected(_))
        ));

        db.close().await?;
        Ok(())
    }

    /// Seed a database with JSON payload and timestamp rows behind `v_docs`.
    async fn seed_docs_sandbox(path: &Path) -> anyhow::Result<(Database, ReadOnlySandbox)> {
        let db = Database::open(path, DatabaseOptions::new()).await?;
        db.write(async |tx| {
            query(
                "CREATE TABLE docs (
                    id INTEGER PRIMARY KEY,
                    payload TEXT NOT NULL,
                    created_at TEXT NOT NULL
                 )",
            )
            .execute(&**tx)
            .await?;
            query(
                r#"INSERT INTO docs (id, payload, created_at) VALUES
                    (1, '{"owner":"ada","tags":["rust","sql"],"score":10}', '2026-05-01 12:30:00'),
                    (2, '{"owner":"bob","tags":["db"],"score":25}', '2026-05-02 00:00:00')"#,
            )
            .execute(&**tx)
            .await?;
            Ok::<_, Error>(())
        })
        .await?;

        let surface = QuerySurface::new()
            .with_temp_view(
                "CREATE TEMP VIEW v_docs AS SELECT id, payload, created_at FROM main.docs;",
            )
            .with_allowed_view("v_docs");
        let sandbox = ReadOnlySandbox::from_surface(db.path(), false, surface);
        Ok((db, sandbox))
    }

    #[test]
    fn sandbox_lists_functions_without_opening_a_database() {
        let defaults = ReadOnlySandbox::from_surface("unused", false, QuerySurface::new());
        assert!(
            defaults
                .allowed_functions()
                .windows(2)
                .all(|pair| pair[0] < pair[1])
        );
        let surface = QuerySurface::new().with_allowed_functions(["CHAR", "Custom_Name"]);
        let sandbox = ReadOnlySandbox::from_surface("unused", false, surface);
        let names = sandbox.allowed_functions();
        assert!(names.windows(2).all(|pair| pair[0] < pair[1]));
        for expected in ["char", "custom_name", "row_number", "->>"] {
            assert!(names.iter().any(|name| name == expected));
        }
        for forbidden in ["random", "load_extension", "sqlite_version", "json_each"] {
            assert!(!names.iter().any(|name| name == forbidden));
        }
        assert_eq!(
            sandbox.allowed_table_functions(),
            &["json_each", "json_tree", "jsonb_each", "jsonb_tree"]
        );
    }

    #[tokio::test]
    async fn supported_sql_functions_return_the_advertised_types() -> anyhow::Result<()> {
        let dir = tempdir()?;
        let (db, sandbox) = seed_docs_sandbox(&dir.path().join("functions.db")).await?;
        let options = SandboxQueryOptions::new();
        let inputs = &SandboxBindings::None;
        let result = sandbox
            .query(
                r#"SELECT concat('a', NULL, 'b'), concat_ws('/', 'a', NULL, 'b'),
                      string_agg(id, ',' ORDER BY id DESC), unhex('00AF'), unhex('invalid'),
                      unistr('\0041'), unistr_quote(char(10)), json_error_position('['),
                      timediff('2025-03-03', '2025-03-01')
               FROM v_docs"#,
                inputs,
                &options,
            )
            .await?;
        let row = &result.rows[0];
        assert_eq!(row[0].text()?, "ab");
        assert_eq!(row[1].text()?, "a/b");
        assert_eq!(row[2].text()?, "2,1");
        assert_eq!(row[3].blob()?, [0, 175]);
        assert!(matches!(row[4], Value::Null { .. }));
        assert_eq!(row[5].text()?, "A");
        assert!(row[6].text()?.starts_with("unistr("));
        assert!(row[7].int64()? > 0);
        assert_eq!(row[8].text()?, "+0000-00-02 00:00:00.000");
        for name in ["jsonb_each", "jsonb_tree"] {
            let sql = format!("SELECT typeof(value) FROM {name}('[[1,2]]') WHERE type = 'array'");
            let result = sandbox.query(&sql, inputs, &options).await?;
            assert_eq!(result.rows[0][0].text()?, "blob");
            let sql = format!("WITH {name} AS (SELECT 1) SELECT * FROM {name}");
            assert!(sandbox.query(&sql, inputs, &options).await.is_err());
        }
        for bad in [
            "SELECT concat()",
            "SELECT concat_ws(',')",
            "SELECT string_agg('a')",
            "SELECT unhex()",
            "SELECT unistr('a', 'b')",
            "SELECT unistr_quote()",
            "SELECT json_error_position()",
            "SELECT timediff('yesterday')",
            "SELECT * FROM jsonb_each('[')",
            "SELECT * FROM jsonb_tree('[')",
        ] {
            assert!(sandbox.query(bad, inputs, &options).await.is_err(), "{bad}");
        }
        db.close().await?;
        Ok(())
    }

    /// A helper with a scope and a second, unrelated public relation.
    fn owner_scope(id: i64) -> Result<QuerySurface> {
        QuerySurface::builder()
            .module(ModA::ID, ModA::TABLE_PREFIX, ModA::SCHEMA_VERSION)
            .private_views(
                "CREATE TEMP VIEW permitted AS
                       WITH sliced AS (SELECT id, name FROM main.a_items WHERE id = chosen_id())
                       SELECT id, name FROM sliced;",
            )
            .public_views("CREATE TEMP VIEW visible AS SELECT name FROM permitted;")
            .provides(["permitted"])
            .scope("chosen_id", integer(id))
            .build()
    }

    /// The consumer declares its reads of private helpers explicitly.
    fn consumer_scope(sql: &str) -> Result<QuerySurface> {
        QuerySurface::builder()
            .module(ModB::ID, ModB::TABLE_PREFIX, ModB::SCHEMA_VERSION)
            .private_views(format!("CREATE TEMP VIEW _joined AS {sql}"))
            .public_views("CREATE TEMP VIEW joined AS SELECT * FROM _joined")
            .uses(["permitted"])
            .build()
    }

    #[tokio::test]
    async fn scoped_tables_pin_membership_before_aggregation() -> anyhow::Result<()> {
        let dir = tempdir()?;
        let path = dir.path().join("tables.db");
        let db = seed_db(&path, "scoped").await?;
        let build = |value| {
            QuerySurface::builder()
                .table("a_items")
                .columns(["name"])
                .table("b_tags")
                .all_columns()
                .scope_tables(["a_items"], musq::Scope::equal("id", value))
                .build()
        };
        assert!(build(Value::Null { type_info: None }).is_err());
        let full = build(integer(3))?;
        assert!(full.select(&[]).is_err());
        assert!(full.select(&["a_items", "A_ITEMS"]).is_err());
        assert!(full.select(&["a_secrets"]).is_err());
        let narrowed = full.select(&["A_ITEMS"])?;
        let sandbox = ReadOnlySandbox::from_surface(&path, false, narrowed);
        let opts = SandboxQueryOptions::new();
        for (sql, n) in [
            ("SELECT count(*) FROM a_items", 1),
            ("SELECT count(*) FROM a_items WHERE 0", 0),
            (
                "WITH c AS (SELECT * FROM a_items) SELECT count(*) FROM c",
                1,
            ),
        ] {
            let row = sandbox.query(sql, &SandboxBindings::None, &opts).await?;
            assert_eq!(row.rows[0][0].int64()?, n);
        }
        let row = sandbox
            .query("SELECT * FROM a_items", &SandboxBindings::None, &opts)
            .await?;
        assert_eq!(row.columns, ["name"]);
        assert_eq!(row.rows[0][0].text()?, "scoped-item-3");
        for sql in [
            "SELECT id FROM a_items",
            "SELECT count(*) FROM main.a_items",
            "SELECT count(*) FROM main.b_tags",
            "SELECT count(*) FROM b_tags",
            "SELECT _musq_scope_a_items()",
        ] {
            let result = sandbox.query(sql, &SandboxBindings::None, &opts).await;
            assert!(result.is_err(), "{sql}: {result:?}");
        }
        let selected = sandbox.selection(&SandboxQueryOptions::new()).await?;
        assert_eq!(selected.base_tables(), ["a_items"]);
        let all = ReadOnlySandbox::from_surface(&path, false, full);
        assert!(all.selection(&SandboxQueryOptions::new()).await? != selected);
        let other =
            ReadOnlySandbox::from_surface(&path, false, build(integer(1))?.select(&["a_items"])?);
        assert!(other.selection(&SandboxQueryOptions::new()).await? != selected);
        db.close().await?;
        Ok(())
    }

    #[tokio::test]
    async fn scoped_helpers_and_private_functions_enforce_ownership() -> anyhow::Result<()> {
        let dir = tempdir()?;
        let path = dir.path().join("module.db");
        let db = seed_db(&path, "owner").await?;
        let owner = owner_scope(2)?;
        let consumer = consumer_scope(
            "SELECT p.id, p.name, t.tag FROM permitted AS p JOIN main.b_tags t ON p.id = t.item_id",
        )?;
        let surface = QuerySurface::union([&owner, &consumer])
            .unwrap()
            .select(&["joined"])?;
        assert!(surface.select(&["permitted"]).is_err());
        let sandbox = ReadOnlySandbox::from_surface(&path, false, surface);
        assert!(!sandbox.allowed_functions().iter().any(|n| n == "chosen_id"));
        assert_eq!(
            sandbox
                .selection(&SandboxQueryOptions::new())
                .await?
                .base_tables(),
            ["a_items", "b_tags"]
        );
        assert_eq!(sandbox.tables(&SandboxQueryOptions::new()).await?.len(), 1);
        let ddl = sandbox
            .schema("joined", &SandboxQueryOptions::new())
            .await?
            .sql;
        assert!(!ddl.contains("permitted") && !ddl.contains("chosen_id"));
        let opts = SandboxQueryOptions::new();
        let rows = sandbox
            .query("SELECT * FROM joined", &SandboxBindings::None, &opts)
            .await?
            .rows;
        assert_eq!(rows.len(), 1);
        assert_eq!(rows[0][1].text()?, "owner-item-2");
        for sql in [
            "SELECT count(*) FROM joined",
            "SELECT count(*) FROM joined AS permitted",
            "WITH c AS (SELECT * FROM joined) SELECT count(*) FROM c",
        ] {
            let row = sandbox.query(sql, &SandboxBindings::None, &opts).await?;
            assert_eq!(row.rows[0][0].int64()?, 1);
        }
        for sql in [
            "SELECT * FROM permitted",
            "SELECT count(*) FROM permitted",
            "SELECT count(*) FROM visible",
            "SELECT count(*) FROM main.a_items JOIN joined",
            "SELECT chosen_id()",
            "SELECT (SELECT chosen_id()) FROM joined",
            "SELECT chosen_id() FROM joined AS permitted",
            "WITH permitted AS (SELECT chosen_id()) SELECT * FROM permitted",
            "WITH sliced AS (SELECT chosen_id()) SELECT * FROM sliced",
            // A caller CTE cannot borrow its namesake's access to the base
            // table.
            "WITH sliced AS (SELECT count(*) FROM main.a_items) SELECT * FROM sliced",
        ] {
            let result = sandbox.query(sql, &SandboxBindings::None, &opts).await;
            assert!(
                matches!(result, Err(Error::Sandbox(_))),
                "{sql}: {result:?}"
            );
        }
        db.close().await?;
        Ok(())
    }

    #[tokio::test]
    async fn scoped_declarations_reject_invalid_dependencies_before_any_query() -> anyhow::Result<()>
    {
        let dir = tempdir()?;
        let path = dir.path().join("invalid.db");
        let db = seed_db(&path, "no").await?;
        let owner = owner_scope(1)?;
        for sql in [
            "SELECT * FROM main.a_items",
            "SELECT count(*) FROM main.a_items",
            "WITH c AS (SELECT * FROM main.a_items) SELECT * FROM c",
            "SELECT * FROM visible",
            "SELECT chosen_id() AS secret",
            "SELECT * FROM joined",
            "SELECT * FROM missing",
        ] {
            let consumer = consumer_scope(sql)?;
            let surface = QuerySurface::union([&owner, &consumer]).unwrap();
            let sandbox = ReadOnlySandbox::from_surface(&path, false, surface);
            let result = sandbox
                .query(
                    "SELECT 1",
                    &SandboxBindings::None,
                    &SandboxQueryOptions::new(),
                )
                .await;
            assert!(result.is_err(), "{sql}: {result:?}");
            assert!(sandbox.tables(&SandboxQueryOptions::new()).await.is_err());
        }
        db.close().await?;
        Ok(())
    }

    #[tokio::test]
    async fn scoped_constant_projection_preserves_counts_without_direct_probes()
    -> anyhow::Result<()> {
        let dir = tempdir()?;
        let path = dir.path().join("constant.db");
        let db = seed_db(&path, "constant").await?;
        let scoped = QuerySurface::builder()
            .private_views("CREATE TEMP VIEW _items AS SELECT 1 AS one FROM main.a_items")
            .public_views(
                "CREATE TEMP VIEW v_ones AS SELECT one FROM _items;
                    CREATE TEMP VIEW v_false AS SELECT one FROM _items WHERE 0;",
            )
            .build()?;
        let sandbox = ReadOnlySandbox::from_surface(&path, false, scoped);
        let opts = SandboxQueryOptions::new();
        let inputs = &SandboxBindings::None;
        for (sql, expected) in [
            ("SELECT count(*) FROM v_ones", 5),
            ("SELECT count(*) FROM v_false", 0),
            ("SELECT EXISTS(SELECT 1 FROM v_ones)", 1),
            ("SELECT EXISTS(SELECT 1 FROM v_false)", 0),
            ("SELECT count(*) FROM v_ones a, v_ones b", 25),
        ] {
            let result = sandbox.query(sql, inputs, &opts).await?;
            assert_eq!(result.rows[0][0].int64()?, expected, "{sql}");
        }
        for sql in [
            "SELECT count(*) FROM v_ones, main.a_items",
            "SELECT EXISTS(SELECT 1 FROM main.a_items) FROM v_ones",
            "SELECT (SELECT count(*) FROM main.a_items) FROM v_false",
        ] {
            let result = sandbox.query(sql, inputs, &opts).await;
            assert!(
                matches!(result, Err(Error::Sandbox(SandboxError::Denied(_)))),
                "{sql}: {result:?}"
            );
        }
        db.close().await?;
        Ok(())
    }

    #[tokio::test]
    async fn scoped_resolver_pins_membership_before_hooks_and_survives_a_write()
    -> anyhow::Result<()> {
        let dir = tempdir()?;
        let path = dir.path().join("membership.db");
        let db = seed_db(&path, "initial").await?;
        let writer = db.clone();
        let surface = QuerySurface::new()
            .with_allowed_view("visible")
            .with_resolver(move |conn, _work| {
                let writer = writer.clone();
                Box::pin(async move {
                    assert!(!conn.is_autocommit().await?);
                    let (id,): (i64,) = query_as("SELECT id FROM main.a_items ORDER BY id LIMIT 1")
                        .fetch_one(conn)
                        .await?;
                    writer
                        .write(async move |tx| {
                            query("UPDATE a_items SET name = 'changed' WHERE id = ?")
                                .bind(id)
                                .execute(&**tx)
                                .await?;
                            Ok::<_, Error>(())
                        })
                        .await?;
                    owner_scope(id)
                })
            });
        let sandbox = ReadOnlySandbox::from_surface(&path, false, surface);
        let session = sandbox.read_session(&SandboxQueryOptions::new()).await?;
        for _ in 0..2 {
            let rows = session
                .query("SELECT name FROM visible", &SandboxBindings::None)
                .await?
                .rows;
            assert_eq!(rows[0][0].text()?, "initial-item-1");
        }
        session.close().await?;
        let fresh = sandbox
            .query(
                "SELECT name FROM visible",
                &SandboxBindings::None,
                &SandboxQueryOptions::new(),
            )
            .await?;
        assert_eq!(fresh.rows[0][0].text()?, "changed");
        db.close().await?;
        Ok(())
    }

    #[tokio::test]
    async fn scoped_function_registry_prunes_excluded_owners_and_rejects_overloads()
    -> anyhow::Result<()> {
        let dir = tempdir()?;
        let path = dir.path().join("functions.db");
        let db = seed_db(&path, "functions").await?;
        let core = QuerySurface::builder()
            .table("a_items")
            .all_columns()
            .build()?;
        let other = QuerySurface::builder()
            .table("b_tags")
            .all_columns()
            .public_function_hook("other", |_, _, _| panic!("excluded hook ran"))
            .build()?;
        let surface = QuerySurface::union([&core, &other])
            .unwrap()
            .select(&["a_items"])?;
        let sandbox = ReadOnlySandbox::from_surface(&path, false, surface);
        let selection = sandbox.selection(&SandboxQueryOptions::new()).await?;
        assert!(
            !selection
                .public_functions()
                .iter()
                .any(|name| name == "other")
        );
        assert!(
            selection
                .public_functions()
                .iter()
                .any(|name| name == "concat")
        );
        let flags = FunctionFlags::default();
        assert!(
            QuerySurface::builder()
                .public_function("f", 0, flags, |_, _| Ok(integer(0)))
                .private_function("F", 1, flags, |_, _| Ok(integer(1)))
                .build()
                .is_err()
        );
        let conflict = QuerySurface::builder()
            .table("a_items")
            .all_columns()
            .public_function("length", 0, flags, |_, _| Ok(integer(0)))
            .build()?;
        assert!(
            ReadOnlySandbox::from_surface(&path, false, conflict)
                .selection(&SandboxQueryOptions::new())
                .await
                .is_err()
        );
        db.close().await?;
        Ok(())
    }

    #[tokio::test]
    async fn audit_analysis_functions_work() -> anyhow::Result<()> {
        let dir = tempdir()?;
        let (db, sandbox) = seed_docs_sandbox(&dir.path().join("analysis.db")).await?;
        let result = sandbox.query(
            "SELECT substr('name' || char(9) || 'value', instr('name' || char(9), char(9)) + 1),
                    unicode('é'), octet_length('é'), sign(-2),
                    datetime(created_at), time(created_at), julianday(created_at) > 0,
                    row_number() OVER w, lag(id) OVER w, lead(id) OVER w,
                    first_value(id) OVER w, last_value(id) OVER w,
                    rank() OVER w, dense_rank() OVER w,
                    nth_value(id, 2) OVER w, ntile(2) OVER w,
                    percent_rank() OVER w = 1, cume_dist() OVER w = 1,
                    json_array(id), json_quote('a')
             FROM v_docs WINDOW w AS (ORDER BY id) ORDER BY id",
            &SandboxBindings::None,
            &SandboxQueryOptions::new(),
        ).await?;
        let row = &result.rows[1];
        assert_eq!(row[0].text()?, "value");
        assert_eq!(row[1].int64()?, 233);
        assert_eq!(row[2].int64()?, 2);
        assert_eq!(row[3].int64()?, -1);
        assert_eq!(result.rows[0][4].text()?, "2026-05-01 12:30:00");
        assert_eq!(result.rows[0][5].text()?, "12:30:00");
        assert_eq!(row[6].int64()?, 1);
        assert_eq!(row[7].int64()?, 2);
        assert_eq!(row[8].int64()?, 1);
        assert_eq!(result.rows[0][9].int64()?, 2);
        assert_eq!(row[10].int64()?, 1);
        assert_eq!(row[11].int64()?, 2);
        assert_eq!(row[12].int64()?, 2);
        assert_eq!(row[13].int64()?, 2);
        assert_eq!(row[14].int64()?, 2);
        assert_eq!(row[15].int64()?, 2);
        assert_eq!(row[16].int64()?, 1);
        assert_eq!(row[17].int64()?, 1);
        assert_eq!(row[18].text()?, "[2]");
        assert_eq!(row[19].text()?, r#""a""#);
        db.close().await?;
        Ok(())
    }

    #[tokio::test]
    async fn expanded_scalar_and_aggregate_functions_work() -> anyhow::Result<()> {
        let dir = tempdir()?;
        let (db, sandbox) = seed_docs_sandbox(&dir.path().join("funcs.db")).await?;
        let empty = SandboxBindings::None;
        let opts = SandboxQueryOptions::new();

        // `->`, `->>`, `iif`, `printf`, `format`, `strftime`, `date`,
        // `unixepoch`, `json`.
        let scalar_res = sandbox
            .query(
                r#"SELECT
                    payload -> '$.owner' AS owner_json,
                    payload ->> '$.owner' AS owner_text,
                    iif((payload ->> '$.score') > 15, 'high', 'low') AS tier,
                    printf('#%d:%s', id, payload ->> '$.owner') AS p_label,
                    format('doc-%d', id) AS f_label,
                    date(created_at) AS d,
                    strftime('%Y/%m', created_at) AS ym,
                    unixepoch(created_at) AS ts,
                    json(' { "ok" : true } ') AS compact
                 FROM v_docs
                 ORDER BY id"#,
                &empty,
                &opts,
            )
            .await?;
        assert_eq!(scalar_res.rows.len(), 2);
        assert_eq!(scalar_res.rows[0][0].text()?, r#""ada""#);
        assert_eq!(scalar_res.rows[0][1].text()?, "ada");
        assert_eq!(scalar_res.rows[0][2].text()?, "low");
        assert_eq!(scalar_res.rows[0][3].text()?, "#1:ada");
        assert_eq!(scalar_res.rows[0][4].text()?, "doc-1");
        assert_eq!(scalar_res.rows[0][5].text()?, "2026-05-01");
        assert_eq!(scalar_res.rows[0][6].text()?, "2026/05");
        assert_eq!(scalar_res.rows[0][7].int64()?, 1_777_638_600);
        assert_eq!(scalar_res.rows[0][8].text()?, r#"{"ok":true}"#);
        assert_eq!(scalar_res.rows[1][2].text()?, "high");

        // `json_object`, `json_group_array`, `json_group_object`.
        let agg_res = sandbox
            .query(
                "SELECT
                    json_group_array(json_object('id', id, 'owner', payload ->> '$.owner')) AS arr,
                    json_group_object(payload ->> '$.owner', id) AS obj
                 FROM v_docs",
                &empty,
                &opts,
            )
            .await?;
        assert_eq!(
            agg_res.rows[0][0].text()?,
            r#"[{"id":1,"owner":"ada"},{"id":2,"owner":"bob"}]"#
        );
        assert_eq!(agg_res.rows[0][1].text()?, r#"{"ada":1,"bob":2}"#);

        db.close().await?;
        Ok(())
    }

    #[tokio::test]
    async fn json_each_and_json_tree_table_functions_work() -> anyhow::Result<()> {
        let dir = tempdir()?;
        let (db, sandbox) = seed_docs_sandbox(&dir.path().join("json_vtab.db")).await?;
        let empty = SandboxBindings::None;
        let opts = SandboxQueryOptions::new();

        // `json_each` lateral join over view column.
        let each_res = sandbox
            .query(
                "SELECT d.id, j.value AS tag
                 FROM v_docs d, json_each(d.payload, '$.tags') j
                 ORDER BY d.id, j.key",
                &empty,
                &opts,
            )
            .await?;
        assert_eq!(each_res.rows.len(), 3);
        assert_eq!(each_res.rows[0][1].text()?, "rust");
        assert_eq!(each_res.rows[1][1].text()?, "sql");
        assert_eq!(each_res.rows[2][1].text()?, "db");

        // `json_tree` over view column.
        let tree_res = sandbox
            .query(
                "SELECT t.fullkey, t.value
                 FROM v_docs d, json_tree(d.payload) t
                 WHERE d.id = 2 AND t.type = 'text'
                 ORDER BY t.fullkey",
                &empty,
                &opts,
            )
            .await?;
        assert_eq!(tree_res.rows.len(), 2);
        assert_eq!(tree_res.rows[0][0].text()?, "$.owner");
        assert_eq!(tree_res.rows[0][1].text()?, "bob");
        assert_eq!(tree_res.rows[1][0].text()?, "$.tags[0]");
        assert_eq!(tree_res.rows[1][1].text()?, "db");

        // Standalone `json_each` with `count(*)`.
        let count_each = sandbox
            .query(
                "SELECT count(*) AS n FROM json_each('[1, 2, 3]')",
                &empty,
                &opts,
            )
            .await?;
        assert_eq!(count_each.rows[0][0].int64()?, 3);

        db.close().await?;
        Ok(())
    }

    #[tokio::test]
    async fn forbidden_functions_and_colliding_table_functions_remain_denied() -> anyhow::Result<()>
    {
        let dir = tempdir()?;
        let db_path = dir.path().join("denied_funcs.db");
        let db = seed_db(&db_path, "df").await?;
        let sandbox = ReadOnlySandbox::new(&db, &[ModA::ID, ModB::ID])?;
        let empty = SandboxBindings::None;
        let opts = SandboxQueryOptions::new();

        for sql in [
            "SELECT load_extension('nonexistent')",
            "SELECT random()",
            "SELECT randomblob(8)",
            "SELECT zeroblob(8)",
            "SELECT changes()",
            "SELECT total_changes()",
            "SELECT last_insert_rowid()",
            "SELECT sqlite_source_id()",
            "SELECT sqlite_version()",
            "SELECT sqlite_compileoption_used('JSON1')",
            "PRAGMA table_info(v_a_items)",
            "PRAGMA temp.table_info(v_a_items)",
            "SELECT * FROM sqlite_schema",
            "SELECT * FROM sqlite_master",
            "SELECT * FROM temp.sqlite_schema",
            "SELECT * FROM a_items",
            "SELECT lag(internal_secret) OVER (ORDER BY id) FROM a_items",
            "SELECT * FROM json_each((SELECT internal_secret FROM a_items))",
        ] {
            let err = sandbox.query(sql, &empty, &opts).await.unwrap_err();
            assert!(
                matches!(err, Error::Sandbox(SandboxError::Denied(_))),
                "expected SandboxError::Denied for `{sql}`, got {err:?}"
            );
        }

        // A colliding `main` table named `json_each` must be rejected so it
        // cannot shadow SQLite's built-in `json_each` table-valued function.
        db.write(async |tx| {
            query("CREATE TABLE json_each (secret TEXT NOT NULL)")
                .execute(&**tx)
                .await?;
            query("INSERT INTO json_each (secret) VALUES ('classified')")
                .execute(&**tx)
                .await?;
            Ok::<_, Error>(())
        })
        .await?;

        let err = sandbox
            .query("SELECT * FROM json_each", &empty, &opts)
            .await
            .unwrap_err();
        assert!(matches!(err, Error::Sandbox(SandboxError::Rejected(_))));

        db.close().await?;
        Ok(())
    }

    #[tokio::test]
    async fn host_catalog_introspects_allowlisted_views() -> anyhow::Result<()> {
        let dir = tempdir()?;
        let db = seed_db(&dir.path().join("catalog.db"), "cat").await?;

        let surface = db
            .query_surface(&[ModA::ID, ModB::ID])?
            .with_temp_view(
                "CREATE TEMP VIEW v_computed AS
                 SELECT id, lower(name) AS lower_name, b_shout(name) AS shouted
                 FROM main.a_items;",
            )
            .with_allowed_view("v_computed")
            .describe_view("v_a_items", "Public items catalog.")
            .unwrap()
            .describe_columns(
                "v_a_items",
                [("id", "Item ID."), ("name", "Display label.")],
            )
            .unwrap()
            .describe_view("v_computed", "Derived item labels.")
            .unwrap()
            .describe_column("v_computed", "shouted", "Uppercased label with bang.")
            .unwrap();

        let sandbox = ReadOnlySandbox::from_surface(db.path(), false, surface);

        let tables = sandbox.tables(&SandboxQueryOptions::new()).await?;
        assert_eq!(
            tables,
            vec![
                SandboxTableInfo {
                    name: "v_a_items".to_owned(),
                    description: Some("Public items catalog.".to_owned()),
                    column_count: 2,
                },
                SandboxTableInfo {
                    name: "v_b_tags".to_owned(),
                    description: None,
                    column_count: 3,
                },
                SandboxTableInfo {
                    name: "v_computed".to_owned(),
                    description: Some("Derived item labels.".to_owned()),
                    column_count: 3,
                },
            ]
        );

        let items_schema = sandbox
            .schema("V_A_ITEMS", &SandboxQueryOptions::new())
            .await?;
        assert_eq!(items_schema.name, "v_a_items");
        assert_eq!(
            items_schema.description.as_deref(),
            Some("Public items catalog.")
        );
        assert!(items_schema.sql.starts_with(r#"CREATE TABLE "v_a_items""#));
        assert!(!items_schema.sql.contains("main."));
        assert_eq!(
            items_schema.columns,
            vec![
                SandboxColumnInfo {
                    name: "id".to_owned(),
                    data_type: Some("INTEGER".to_owned()),
                    description: Some("Item ID.".to_owned()),
                },
                SandboxColumnInfo {
                    name: "name".to_owned(),
                    data_type: Some("TEXT".to_owned()),
                    description: Some("Display label.".to_owned()),
                },
            ]
        );

        let computed_schema = sandbox
            .schema("v_computed", &SandboxQueryOptions::new())
            .await?;
        assert_eq!(
            computed_schema.columns,
            vec![
                SandboxColumnInfo {
                    name: "id".to_owned(),
                    data_type: Some("INTEGER".to_owned()),
                    description: None,
                },
                SandboxColumnInfo {
                    name: "lower_name".to_owned(),
                    data_type: None,
                    description: None,
                },
                SandboxColumnInfo {
                    name: "shouted".to_owned(),
                    data_type: None,
                    description: Some("Uppercased label with bang.".to_owned()),
                },
            ]
        );

        db.close().await?;
        Ok(())
    }

    #[tokio::test]
    async fn host_catalog_refuses_non_allowlisted_and_missing_views() -> anyhow::Result<()> {
        let dir = tempdir()?;
        let db = seed_db(&dir.path().join("catalog_refuse.db"), "cat").await?;
        let sandbox = ReadOnlySandbox::new(&db, &[ModA::ID, ModB::ID])?;

        for forbidden in [
            "a_items",
            "a_secrets",
            "b_tags",
            "sqlite_schema",
            "sqlite_master",
            "_musq_modules",
            "v_missing",
        ] {
            let err = sandbox
                .schema(forbidden, &SandboxQueryOptions::new())
                .await
                .unwrap_err();
            assert!(
                matches!(err, Error::Sandbox(SandboxError::Rejected(_))),
                "expected SandboxError::Rejected for catalog schema `{forbidden}`, got {err:?}"
            );
        }

        // Empty surface returns no tables.
        let empty_sandbox = ReadOnlySandbox::from_surface(db.path(), false, QuerySurface::new());
        assert!(
            empty_sandbox
                .tables(&SandboxQueryOptions::new())
                .await?
                .is_empty()
        );

        // Allowlisted view without backing TEMP VIEW DDL is rejected.
        let missing_ddl = ReadOnlySandbox::from_surface(
            db.path(),
            false,
            QuerySurface::new().with_allowed_view("v_ghost"),
        );
        assert!(
            missing_ddl
                .tables(&SandboxQueryOptions::new())
                .await
                .is_err()
        );
        assert!(matches!(
            missing_ddl
                .schema("v_ghost", &SandboxQueryOptions::new())
                .await
                .unwrap_err(),
            Error::Sandbox(SandboxError::Rejected(_))
        ));

        db.close().await?;
        Ok(())
    }

    /// Build a unioned two-surface sandbox (`v_outer -> v_inner ->
    /// main.a_items` joined with `v_b_tags`) without a direct grant.
    fn nested_view_cte_sandbox(path: &Path) -> ReadOnlySandbox {
        let inner_surface = QuerySurface::new()
            .with_temp_view("CREATE TEMP VIEW v_inner AS SELECT id, name FROM main.a_items;")
            .with_allowed_view("v_inner");
        let outer_surface = QuerySurface::new()
            .with_temp_view(
                "CREATE TEMP VIEW v_b_tags AS SELECT id, item_id, tag FROM main.b_tags;",
            )
            .with_temp_view(
                "CREATE TEMP VIEW v_outer AS
                 SELECT i.id, i.name, b.tag
                 FROM v_inner i
                 JOIN v_b_tags b ON b.item_id = i.id;",
            )
            .with_allowed_views(["v_b_tags", "v_outer"]);
        let surface = QuerySurface::union([&inner_surface, &outer_surface]).unwrap();
        ReadOnlySandbox::from_surface(path, false, surface)
    }

    #[tokio::test]
    async fn cte_queries_work_across_simple_chained_materialized_and_recursive()
    -> anyhow::Result<()> {
        let dir = tempdir()?;
        let db = seed_db(&dir.path().join("cte_ok.db"), "cte").await?;
        let sandbox = nested_view_cte_sandbox(db.path());
        let empty = SandboxBindings::None;
        let opts = SandboxQueryOptions::new();

        // Simple CTE over TEMP view.
        let simple = sandbox
            .query(
                "WITH items AS (SELECT id, name FROM v_inner WHERE id <= 2)
                 SELECT id, name FROM items ORDER BY id",
                &empty,
                &opts,
            )
            .await?;
        assert_eq!(simple.rows.len(), 2);
        assert_eq!(simple.rows[0][1].text()?, "cte-item-1");

        // Chained CTEs + count(*) without a direct grant.
        let chained = sandbox
            .query(
                "WITH c1 AS (SELECT id, name FROM v_inner),
                      c2 AS (SELECT id FROM c1 WHERE id >= 3)
                 SELECT count(*) AS n FROM c2",
                &empty,
                &opts,
            )
            .await?;
        assert_eq!(chained.rows[0][0].int64()?, 3);

        // MATERIALIZED, NOT MATERIALIZED, chained materialized count(*), and
        // quoted CTE names.
        let materialized = sandbox
            .query(
                r#"WITH "mat""one" AS MATERIALIZED (SELECT id, name FROM v_inner),
                        mat_two AS MATERIALIZED (SELECT count(*) AS n FROM "mat""one"),
                        inline_one AS NOT MATERIALIZED (SELECT id FROM v_b_tags WHERE id <= 2)
                   SELECT (SELECT n FROM mat_two) AS total_items,
                          (SELECT count(*) FROM inline_one) AS tagged_subset"#,
                &empty,
                &opts,
            )
            .await?;
        assert_eq!(materialized.rows[0][0].int64()?, 5);
        assert_eq!(materialized.rows[0][1].int64()?, 2);

        // WITH RECURSIVE seeded from allowlisted TEMP view.
        let recursive = sandbox
            .query(
                "WITH RECURSIVE seq(x) AS (
                     SELECT id FROM v_inner WHERE id = 1
                     UNION ALL
                     SELECT x + 1 FROM seq WHERE x < 4
                 )
                 SELECT count(*) AS n, sum(x) AS total FROM seq",
                &empty,
                &opts,
            )
            .await?;
        assert_eq!(recursive.rows[0][0].int64()?, 4);
        assert_eq!(recursive.rows[0][1].int64()?, 10);

        db.close().await?;
        Ok(())
    }

    /// A view that shows a part of a table gives the count of its own rows. A
    /// query never learns the count of the rows of the table under the view.
    #[tokio::test]
    async fn a_query_cannot_count_the_rows_of_the_table_under_a_view() -> anyhow::Result<()> {
        let dir = tempdir()?;
        let db = seed_db(&dir.path().join("count.db"), "count").await?;
        // A view of the database that the surface does not allow.
        db.write(async move |tx| {
            query("CREATE VIEW all_items AS SELECT id FROM a_items")
                .execute(&**tx)
                .await?;
            Ok::<_, Error>(())
        })
        .await?;
        let surface = QuerySurface::new()
            .with_temp_view(
                "CREATE TEMP VIEW v_part AS SELECT id, name FROM main.a_items WHERE id <= 2;",
            )
            .with_allowed_view("v_part");
        let sandbox = ReadOnlySandbox::from_surface(db.path(), false, surface);
        let empty = SandboxBindings::None;
        let opts = SandboxQueryOptions::new();

        // The count of the rows of the view stays possible, also beside a
        // string literal that holds the name of the table as a value.
        for sql in [
            "SELECT count(*) FROM v_part",
            "WITH c AS (SELECT id FROM v_part) SELECT count(*) FROM c",
            "SELECT count(*) FROM v_part WHERE name != 'a_items'",
        ] {
            let own = sandbox.query(sql, &empty, &opts).await?;
            assert_eq!(own.rows[0][0].int64()?, 2, "{sql}");
        }

        for sql in [
            "SELECT (SELECT count(*) FROM a_items) FROM v_part LIMIT 1",
            "SELECT (SELECT count(*) FROM main.a_items) AS n, id FROM v_part",
            "SELECT (SELECT count(*) FROM \"a_items\") AS n, id FROM v_part",
            "SELECT (SELECT count(*) FROM [A_ITEMS]) AS n, id FROM v_part",
            "SELECT (SELECT count(*) FROM main.`a_items`) AS n, id FROM v_part",
            "SELECT (SELECT count(*) FROM 'a_items') AS n, id FROM v_part",
            "SELECT (SELECT count(*) FROM main.'a_items') AS n, id FROM v_part",
            "SELECT (SELECT count(*) FROM all_items) AS n, id FROM v_part",
            "SELECT count(*) FROM v_part, a_items",
            "WITH c AS (SELECT id FROM v_part) SELECT (SELECT count(*) FROM a_items) FROM c",
            "SELECT id FROM v_part WHERE EXISTS (SELECT 1 FROM a_items LIMIT 1 OFFSET 4)",
        ] {
            let leaked = sandbox
                .query(sql, &empty, &opts)
                .await
                .map(|result| result.rows);
            assert!(
                leaked.is_err(),
                "`{sql}` read the table under the view: {leaked:?}"
            );
        }

        db.close().await?;
        Ok(())
    }

    #[tokio::test]
    async fn cte_queries_work_over_nested_unioned_temp_views_and_safe_shadows() -> anyhow::Result<()>
    {
        let dir = tempdir()?;
        let db = seed_db(&dir.path().join("cte_nested.db"), "cte").await?;
        let sandbox = nested_view_cte_sandbox(db.path());
        let empty = SandboxBindings::None;
        let opts = SandboxQueryOptions::new();

        // Nested TEMP view chain (`v_outer -> v_inner -> main.a_items` +
        // `v_b_tags -> main.b_tags`) queried through chained CTEs and EXPLAIN.
        let nested_chain = sandbox
            .query(
                "WITH scoped AS (SELECT id, name, tag FROM v_outer WHERE id <= 3),
                      grouped AS (SELECT tag, count(*) AS cnt FROM scoped GROUP BY tag)
                 SELECT count(*) AS groups, sum(cnt) AS rows_total FROM grouped",
                &empty,
                &opts,
            )
            .await?;
        assert_eq!(nested_chain.rows[0][0].int64()?, 3);
        assert_eq!(nested_chain.rows[0][1].int64()?, 3);

        let explained = sandbox
            .explain(
                "WITH scoped AS (SELECT id, tag FROM v_outer)
                 SELECT count(*) FROM scoped",
                &empty,
                &opts,
            )
            .await?;
        assert!(!explained.rows.is_empty());

        // CTE joining allowlisted TEMP views + LIMIT/UNION.
        let combined = sandbox
            .query(
                "WITH limited AS (SELECT id FROM v_inner LIMIT 3),
                      unioned AS (SELECT id FROM limited UNION SELECT id FROM v_b_tags WHERE id = 5)
                 SELECT count(*) AS n FROM unioned",
                &empty,
                &opts,
            )
            .await?;
        assert_eq!(combined.rows[0][0].int64()?, 4);

        // Top-level CTE shadowing a forbidden base table name safely reads
        // only the CTE (never the underlying base table).
        let shadow_ok = sandbox
            .query(
                "WITH a_secrets AS (SELECT id, name FROM v_inner WHERE id = 1)
                 SELECT count(*) AS n FROM a_secrets",
                &empty,
                &opts,
            )
            .await?;
        assert_eq!(shadow_ok.rows[0][0].int64()?, 1);

        // CTE joining an allowlisted TEMP view with built-in `json_each`.
        let with_json_each = sandbox
            .query(
                "WITH tags AS (
                     SELECT i.id, j.value AS label
                     FROM v_inner i, json_each('[\"x\",\"y\"]') j
                     WHERE i.id = 1
                 )
                 SELECT count(*) AS n FROM tags",
                &empty,
                &opts,
            )
            .await?;
        assert_eq!(with_json_each.rows[0][0].int64()?, 2);

        db.close().await?;
        Ok(())
    }

    #[tokio::test]
    async fn cte_cannot_escape_sandbox_or_shadow_allowed_views() -> anyhow::Result<()> {
        let dir = tempdir()?;
        let db = seed_db(&dir.path().join("cte_deny.db"), "deny").await?;

        let wf_surface = QuerySurface::new()
            .with_temp_view("CREATE TEMP VIEW v_wf_runs AS SELECT id, name FROM main.a_items;")
            .with_allowed_view("v_wf_runs");
        let mut surface =
            QuerySurface::union([&db.query_surface(&[ModA::ID, ModB::ID])?, &wf_surface]).unwrap();
        surface.retain_views(|name| !name.starts_with("v_wf_"));
        let sandbox = ReadOnlySandbox::from_surface(db.path(), false, surface);
        let empty = SandboxBindings::None;
        let opts = SandboxQueryOptions::new();

        let forbidden_cte_queries = [
            // Direct reads of private base tables and hidden columns inside
            // CTEs.
            "WITH c AS (SELECT payload FROM a_secrets) SELECT * FROM c",
            "WITH c AS (SELECT internal_secret FROM a_items) SELECT * FROM c",
            "WITH c AS (SELECT count(*) AS n FROM a_secrets) SELECT * FROM c",
            "WITH c AS (SELECT count(*) AS n FROM main.a_secrets) SELECT * FROM c",
            // Catalog tables inside CTEs or CTE shadowing catalog names.
            "WITH c AS (SELECT * FROM _musq_modules) SELECT * FROM c",
            "WITH c AS (SELECT * FROM sqlite_schema) SELECT * FROM c",
            "WITH _musq_modules AS (SELECT 1 AS x) SELECT x FROM _musq_modules",
            "WITH _musq_modules AS (SELECT 1 AS x) SELECT count(*) FROM _musq_modules",
            "WITH sqlite_schema AS (SELECT 1 AS x) SELECT x FROM sqlite_schema",
            "WITH sqlite_schema AS (SELECT 1 AS x) SELECT count(*) FROM sqlite_schema",
            // CTE shadowing an allowlisted or TEMP view (top-level, nested,
            // quoted) must be denied so it cannot spoof SQLite's
            // trigger_or_view context.
            "WITH v_a_items AS (SELECT payload FROM a_secrets) SELECT * FROM v_a_items",
            "WITH v_a_items AS (SELECT internal_secret FROM a_items) SELECT * FROM v_a_items",
            r#"WITH "v_a_items" AS (SELECT payload FROM a_secrets) SELECT * FROM "v_a_items""#,
            "WITH [v_a_items] AS (SELECT payload FROM a_secrets) SELECT * FROM [v_a_items]",
            "SELECT * FROM (WITH v_a_items AS (SELECT payload FROM a_secrets) SELECT * FROM v_a_items)",
            "WITH outer_c AS (WITH v_a_items AS (SELECT payload FROM a_secrets) SELECT * FROM v_a_items) SELECT * FROM outer_c",
            "WITH v_wf_runs AS (SELECT payload FROM a_secrets) SELECT * FROM v_wf_runs",
            // CTE colliding with built-in table function.
            "WITH json_each AS (SELECT 1 AS x) SELECT * FROM json_each",
            // CTE shadowing a forbidden base table must still deny qualified
            // `main.*` reads and nested-CTE shadow leaks into an outer sibling
            // subquery.
            "WITH a_secrets AS (SELECT payload FROM main.a_secrets) SELECT * FROM a_secrets",
            "WITH a_secrets AS (SELECT 1 AS x) SELECT count(*) FROM main.a_secrets",
            "WITH a_items AS (SELECT internal_secret FROM main.a_items) SELECT * FROM a_items",
            "SELECT (WITH a_secrets AS (SELECT 1 AS x) SELECT x FROM a_secrets), (SELECT count(*) FROM a_secrets)",
            // Excluded TEMP view inside CTE.
            "WITH c AS (SELECT id FROM v_wf_runs) SELECT * FROM c",
            "WITH c AS (SELECT count(*) AS n FROM v_wf_runs) SELECT * FROM c",
            // Writes following a CTE.
            "WITH c AS (SELECT 1 AS id) INSERT INTO a_items (id, name, internal_secret) SELECT id, 'x', 'y' FROM c",
            "WITH c AS (SELECT 1 AS id) DELETE FROM a_items WHERE id IN (SELECT id FROM c)",
        ];

        for sql in forbidden_cte_queries {
            let err = sandbox.query(sql, &empty, &opts).await.unwrap_err();
            assert!(
                matches!(
                    err,
                    Error::Sandbox(SandboxError::Rejected(_) | SandboxError::Denied(_))
                ),
                "expected SandboxError::Rejected or Denied for `{sql}`, got: {err:?}"
            );
        }

        db.close().await?;
        Ok(())
    }

    #[tokio::test]
    async fn a_cte_in_any_spelling_cannot_take_the_name_of_an_allowed_view() -> anyhow::Result<()> {
        let dir = tempdir()?;
        let db = seed_db(&dir.path().join("cte_spelling.db"), "spell").await?;
        let sandbox = ReadOnlySandbox::new(&db, &[ModA::ID, ModB::ID])?;
        let opts = SandboxQueryOptions::new();

        let spellings = [
            // SQLite takes a string literal as the name of a CTE.
            "WITH 'v_a_items' AS (SELECT payload FROM a_secrets) SELECT * FROM v_a_items",
            "WITH c AS (SELECT 1), 'v_a_items' AS (SELECT payload FROM a_secrets) SELECT * FROM v_a_items",
            "WITH 'v_a_items'(payload) AS (SELECT payload FROM a_secrets) SELECT * FROM v_a_items",
            // SQLite takes U+FEFF as white space.
            "WITH\u{feff}v_a_items AS (SELECT payload FROM a_secrets) SELECT * FROM v_a_items",
            "WITH v_a_items\u{feff}AS (SELECT payload FROM a_secrets) SELECT * FROM v_a_items",
            "WITH v_a_items AS\u{feff}(SELECT payload FROM a_secrets) SELECT * FROM v_a_items",
            "WITH c AS (SELECT 1)\u{feff}, v_a_items AS (SELECT payload FROM a_secrets) SELECT * FROM v_a_items",
            "WITH c AS (SELECT 1),\u{feff}v_a_items AS (SELECT payload FROM a_secrets) SELECT * FROM v_a_items",
            "WITH RECURSIVE\u{feff}v_a_items AS (SELECT payload FROM a_secrets) SELECT * FROM v_a_items",
            "WITH c\u{feff}(x) AS (SELECT 1), v_a_items AS (SELECT payload FROM a_secrets) SELECT * FROM v_a_items",
            "WITH c AS NOT\u{feff}MATERIALIZED (SELECT 1), v_a_items AS (SELECT payload FROM a_secrets) SELECT * FROM v_a_items",
        ];
        let spellings = spellings.into_iter().chain([
            // SQLite takes `$a(')` as one variable. A scan that takes the
            // quote as the start of a string sees one statement.
            "SELECT $a('); WITH 'v_a_items' AS (SELECT payload FROM a_secrets) SELECT * FROM v_a_items --'",
            "SELECT $a('); SELECT payload FROM a_secrets --'",
            "SELECT 1 WHERE $a(() IS NULL; SELECT 2",
        ]);
        let named = SandboxBindings::Named(BTreeMap::from([
            ("a(')".to_owned(), Value::Null { type_info: None }),
            ("a(()".to_owned(), Value::Null { type_info: None }),
        ]));
        let mut leaks = Vec::new();
        for sql in spellings {
            // SQLite takes some of the spellings as another statement, which
            // can run. None can give a row of the private table.
            let outcome = sandbox
                .query(
                    sql,
                    if sql.contains("$a") {
                        &named
                    } else {
                        &SandboxBindings::None
                    },
                    &opts,
                )
                .await;
            if format!("{outcome:?}").contains("decoded-") {
                leaks.push(format!("`{}` gave {outcome:?}", sql.escape_debug()));
            }
        }
        assert!(
            leaks.is_empty(),
            "a CTE with the name of an allowed view read a private table:\n{}",
            leaks.join("\n")
        );

        db.close().await?;
        Ok(())
    }

    /// SQLite takes `$a(')` and `$a(()` as one variable each. A scan of the
    /// text that reads a string or a group there sees one statement.
    #[tokio::test]
    async fn a_variable_cannot_hide_a_second_statement() -> anyhow::Result<()> {
        let dir = tempdir()?;
        let db = seed_db(&dir.path().join("hidden.db"), "decoded").await?;
        let sandbox = ReadOnlySandbox::new(&db, &[ModA::ID, ModB::ID])?;
        let opts = SandboxQueryOptions::new();
        let named = SandboxBindings::Named(BTreeMap::from([
            ("a(')".to_owned(), Value::Null { type_info: None }),
            ("a(()".to_owned(), Value::Null { type_info: None }),
        ]));
        for sql in [
            "SELECT $a('); SELECT 2 --'",
            "SELECT 1 WHERE $a(() IS NULL; SELECT 2",
        ] {
            let outcome = sandbox.query(sql, &named, &opts).await;
            assert!(
                matches!(
                    &outcome,
                    Err(Error::Sandbox(SandboxError::Rejected(
                        SandboxRejection::Multiple
                    )))
                ),
                "`{sql}` gave {outcome:?}"
            );
        }

        db.close().await?;
        Ok(())
    }

    /// The read of a column with an empty name looks to the policy like a
    /// count. The sandbox refuses both reads in the names pass.
    #[tokio::test]
    async fn a_nameless_column_gives_no_access_to_the_base_table() -> anyhow::Result<()> {
        let dir = tempdir()?;
        let path = dir.path().join("nameless.db");
        let db = seed_db(&path, "decoded").await?;
        db.write(async move |tx| {
            query(r#"CREATE TABLE a_nameless (id INTEGER PRIMARY KEY, "" TEXT NOT NULL)"#)
                .execute(&**tx)
                .await?;
            query("INSERT INTO a_nameless VALUES (1, 'decoded-nameless')")
                .execute(&**tx)
                .await?;
            Ok::<_, Error>(())
        })
        .await?;
        let surface = QuerySurface::new()
            .with_temp_view("CREATE TEMP VIEW v_a_items AS SELECT id, name FROM main.a_items;")
            .with_allowed_view("v_a_items");
        let sandbox = ReadOnlySandbox::from_surface(&path, false, surface);
        let opts = SandboxQueryOptions::new();
        for sql in [
            r#"SELECT "" FROM main.a_nameless"#,
            "SELECT count(*) FROM main.a_nameless",
        ] {
            let outcome = sandbox.query(sql, &SandboxBindings::None, &opts).await;
            assert!(
                matches!(outcome, Err(Error::Sandbox(SandboxError::Denied(_)))),
                "{sql}: {outcome:?}"
            );
        }
        sandbox
            .query("SELECT id FROM v_a_items", &SandboxBindings::None, &opts)
            .await?;

        db.close().await?;
        Ok(())
    }

    /// Each way to reach a private table that is not a plain read of its name
    /// in a `FROM` clause.
    #[tokio::test]
    async fn no_part_of_a_statement_reads_a_private_table() -> anyhow::Result<()> {
        let dir = tempdir()?;
        let db = seed_db(&dir.path().join("reach.db"), "reach").await?;
        db.write(async move |tx| {
            query("CREATE VIRTUAL TABLE a_search USING fts5(body)")
                .execute(&**tx)
                .await?;
            query("INSERT INTO a_search (body) VALUES ('decoded-search')")
                .execute(&**tx)
                .await?;
            Ok::<_, Error>(())
        })
        .await?;
        // A hook of the surface leaves a TEMP table that no view shows.
        let surface =
            db.query_surface(&[ModA::ID, ModB::ID])?
                .with_prepare_hook(|conn, _sql, _work| {
                    Box::pin(async move {
                        query("CREATE TEMP TABLE t_private AS SELECT 'decoded-temp' AS payload")
                            .execute(&*conn)
                            .await?;
                        Ok(())
                    })
                });
        let sandbox = ReadOnlySandbox::from_surface(db.path(), false, surface);
        let empty = SandboxBindings::None;
        let opts = SandboxQueryOptions::new();

        let statements = [
            // Table-valued functions, pragmas, and catalog tables.
            "SELECT * FROM pragma_table_info('a_secrets')",
            "SELECT * FROM pragma_table_xinfo('a_secrets')",
            "SELECT * FROM pragma_database_list",
            "SELECT sql FROM sqlite_schema",
            "SELECT sql FROM sqlite_master",
            "SELECT sql FROM temp.sqlite_schema",
            "SELECT sql FROM sqlite_temp_master",
            "SELECT * FROM dbstat",
            "SELECT * FROM sqlite_dbpage",
            "SELECT j.value FROM json_each((SELECT json_group_array(payload) FROM a_secrets)) AS j",
            "SELECT j.value FROM a_secrets, json_each(json_array(a_secrets.payload)) AS j",
            "SELECT j.value FROM v_a_items, json_each((SELECT json_array(payload) FROM a_secrets)) AS j",
            // A virtual table and its shadow tables.
            "SELECT body FROM a_search",
            "SELECT * FROM a_search('decoded')",
            "SELECT c0 FROM a_search_content",
            // Another schema, and TEMP objects that are not views.
            "SELECT payload FROM other.a_secrets",
            "SELECT payload FROM temp.t_private",
            "SELECT payload FROM t_private",
            // Places where a statement holds a query.
            "WITH RECURSIVE r(x) AS (SELECT payload FROM a_secrets UNION ALL SELECT x FROM r LIMIT 3) SELECT x FROM r",
            "SELECT max(payload) OVER () FROM a_secrets",
            "SELECT id, (SELECT max(payload) FROM a_secrets) OVER_ FROM v_a_items",
            "VALUES ((SELECT payload FROM a_secrets))",
            "SELECT id FROM v_a_items UNION ALL SELECT payload FROM a_secrets",
            "SELECT id FROM v_a_items WHERE 'decoded-reach-1' IN a_secrets",
            "SELECT id FROM v_a_items WHERE EXISTS (SELECT 1 FROM a_secrets WHERE payload LIKE 'd%')",
            "SELECT id FROM v_a_items ORDER BY (SELECT payload FROM a_secrets LIMIT 1)",
            "SELECT id FROM v_a_items LIMIT (SELECT count(*) FROM a_secrets)",
            "SELECT id FROM v_a_items JOIN a_secrets ON item_id = id",
            "SELECT count(*) FROM a_secrets",
            "SELECT 1 FROM a_secrets",
            "SELECT rowid FROM a_secrets",
            "SELECT a_secrets.* FROM a_secrets",
            "EXPLAIN SELECT payload FROM a_secrets",
            "EXPLAIN QUERY PLAN SELECT payload FROM a_secrets",
            // A public view gives no direct access to its table.
            "SELECT internal_secret FROM a_items",
            "SELECT count(internal_secret) FROM a_items",
            "SELECT count(*) FROM a_items WHERE internal_secret LIKE 'h%'",
            "SELECT 1 FROM a_items ORDER BY internal_secret",
        ];
        let mut reads = Vec::new();
        for sql in statements {
            let outcome = sandbox.query(sql, &empty, &opts).await;
            if outcome.is_ok() {
                reads.push(format!("`{sql}` gave {outcome:?}"));
            }
        }
        assert!(
            reads.is_empty(),
            "a statement read outside the views:\n{}",
            reads.join("\n")
        );

        db.close().await?;
        Ok(())
    }

    /// Views used to compare the sandbox with ordinary SQLite.
    fn comparison_views() -> QuerySurface {
        QuerySurface::new()
            .with_temp_view(
                "CREATE TEMP VIEW v_ones AS SELECT 1 AS one FROM main.a_items;
                 CREATE TEMP VIEW v_missing AS SELECT id FROM main.a_items
                      WHERE EXISTS (SELECT 1 FROM main.b_tags);
                 CREATE TEMP VIEW v_total AS SELECT count(*) AS total FROM main.a_items;
                 CREATE TEMP VIEW v_part AS SELECT id, name FROM main.a_items WHERE id <= 2;
                 CREATE TEMP VIEW v_top AS SELECT id FROM main.a_items ORDER BY id DESC LIMIT 3;
                 CREATE TEMP VIEW v_pairs AS
                     SELECT a.id AS id, a.name AS name, b.tag AS tag
                     FROM main.a_items AS a JOIN main.b_tags AS b ON b.item_id = a.id;",
            )
            .with_allowed_views(["v_ones", "v_missing", "v_total", "v_part"])
            .with_allowed_view("v_top")
            .with_allowed_view("v_pairs")
    }

    /// The sandbox changes no result: each statement that names only the
    /// views gives the rows that it gives on a connection without a sandbox.
    #[tokio::test]
    async fn a_statement_over_the_views_gives_the_rows_of_plain_sqlite() -> anyhow::Result<()> {
        let dir = tempdir()?;
        let db = seed_db(&dir.path().join("same.db"), "same").await?;
        let part = comparison_views();
        let surface =
            QuerySurface::union([&db.query_surface(&[ModA::ID, ModB::ID])?, &part]).unwrap();
        let sandbox = ReadOnlySandbox::from_surface(db.path(), false, surface.clone());

        // The same views on a connection with no authorizer.
        let pool = Musq::new().read_only(true).open(db.path()).await?;
        let plain = pool.acquire().await?;
        for ddl in &surface.temp_views {
            query(ddl).execute(&*plain).await?;
        }

        let statements = [
            "SELECT one FROM v_ones",
            "SELECT count(*) FROM v_ones",
            "SELECT total FROM v_total",
            "SELECT id FROM v_missing ORDER BY id",
            "SELECT id, name FROM v_a_items ORDER BY id",
            "SELECT * FROM v_part ORDER BY id DESC",
            "SELECT count(*) FROM v_a_items",
            "SELECT count(*) FROM v_part",
            "SELECT count(*) AS a_items FROM v_part",
            // SQLite does not flatten a view with a limit.
            "SELECT count(*) FROM v_top",
            "SELECT 1 FROM v_top",
            "SELECT id FROM v_top ORDER BY id",
            "SELECT count(*) FROM v_a_items WHERE 0",
            "SELECT count(*) FROM v_part, v_a_items",
            "SELECT (SELECT count(*) FROM v_part) AS part, (SELECT count(*) FROM v_a_items) AS all_rows",
            "SELECT p.id, t.tag FROM v_part AS p JOIN v_b_tags AS t ON t.item_id = p.id ORDER BY 1, 2",
            "SELECT id, tag FROM v_pairs WHERE id IN (SELECT id FROM v_part) ORDER BY id",
            "WITH c AS (SELECT id FROM v_part) SELECT count(*) FROM c",
            "WITH a_items AS (SELECT id FROM v_part) SELECT count(*) FROM a_items",
            "WITH a_secrets AS (SELECT 1 AS x) SELECT x FROM a_secrets",
            "WITH c AS (SELECT count(*) AS n FROM v_a_items) SELECT n FROM c",
            "WITH RECURSIVE n(x) AS (SELECT 1 UNION ALL SELECT x + 1 FROM n WHERE x < 4) \
             SELECT x, (SELECT name FROM v_a_items WHERE id = x) FROM n",
            "WITH c AS MATERIALIZED (SELECT id, name FROM v_a_items), d AS NOT MATERIALIZED \
             (SELECT id FROM c WHERE id > 1) SELECT c.name FROM c JOIN d USING (id) ORDER BY 1",
            "SELECT name, row_number() OVER (ORDER BY id DESC) AS n FROM v_a_items ORDER BY id",
            "SELECT id, sum(id) OVER (ORDER BY id ROWS BETWEEN 1 PRECEDING AND CURRENT ROW) FROM v_a_items",
            "SELECT tag, count(*) FROM v_pairs GROUP BY tag HAVING count(*) > 0 ORDER BY tag",
            "SELECT id FROM v_a_items UNION SELECT id FROM v_part ORDER BY 1",
            "SELECT id FROM v_a_items EXCEPT SELECT id FROM v_part ORDER BY 1",
            "SELECT j.value FROM v_part, json_each(json_array(v_part.id, v_part.name)) AS j ORDER BY 1",
            "SELECT * FROM (SELECT id, name FROM v_a_items WHERE id > 2) AS a_secrets ORDER BY id",
            "SELECT \"name\", 'a_secrets', 'payload' FROM v_part ORDER BY id",
            "SELECT name FROM v_a_items WHERE name LIKE '%-item-%' ORDER BY id LIMIT 2 OFFSET 1",
            "VALUES (1, 'a'), (2, (SELECT name FROM v_part WHERE id = 2))",
            "SELECT DISTINCT substr(name, 1, 4) FROM v_a_items",
            "SELECT EXISTS (SELECT 1 FROM v_part WHERE id = 1), NOT EXISTS (SELECT 1 FROM v_part WHERE id = 9)",
            "SELECT id FROM v_a_items WHERE id > $a ORDER BY id; -- one statement",
        ];
        let named = SandboxBindings::named([("a".to_owned(), integer(2))])?;
        for sql in statements {
            let sandboxed = sandbox
                .query(
                    sql,
                    if sql.contains("$a") {
                        &named
                    } else {
                        &SandboxBindings::None
                    },
                    &SandboxQueryOptions::new(),
                )
                .await
                .map_err(|err| anyhow::anyhow!("`{sql}` in the sandbox: {err}"))?;
            let mut direct = query(sql);
            if sql.contains("$a") {
                direct = direct.bind_named("a", 2_i64);
            }
            let rows = direct
                .fetch_all(&*plain)
                .await
                .map_err(|err| anyhow::anyhow!("`{sql}` on plain SQLite: {err}"))?;
            let mut expected = Vec::with_capacity(rows.len());
            for row in &rows {
                let mut values = Vec::with_capacity(row.len());
                for idx in 0..row.len() {
                    values.push(format!("{:?}", row.get_value_idx::<Value>(idx)?));
                }
                expected.push(values);
            }
            let got: Vec<Vec<String>> = sandboxed
                .rows
                .iter()
                .map(|row| row.iter().map(|value| format!("{value:?}")).collect())
                .collect();
            assert_eq!(got, expected, "`{sql}`");
            assert!(!sandboxed.rows.is_empty(), "`{sql}` gave no row");
        }

        drop(plain);
        pool.close().await;
        db.close().await?;
        Ok(())
    }

    #[tokio::test]
    async fn authorizer_denials_return_structured_sandbox_denial_metadata() -> anyhow::Result<()> {
        let dir = tempdir()?;
        let db_path = dir.path().join("structured_denial.db");
        let db = seed_db(&db_path, "sd").await?;
        let sandbox = ReadOnlySandbox::new(&db, &[ModA::ID, ModB::ID])?;
        let empty = SandboxBindings::None;
        let opts = SandboxQueryOptions::new();

        let err = sandbox
            .query("SELECT payload FROM a_secrets", &empty, &opts)
            .await
            .unwrap_err();
        match err {
            Error::Sandbox(SandboxError::Denied(denial)) => {
                assert_eq!(denial.action, ActionCode::Read);
                assert!(!denial.is_write_or_admin());
                assert_eq!(denial.stage, SandboxStage::Prepare);
                assert!(denial.primary.is_some());
                assert!(!format!("{denial:?}").contains("a_secrets"));
            }
            other => panic!("expected SandboxError::Denied, got {other:?}"),
        }

        let err = sandbox
            .query(
                "WITH c AS (SELECT id FROM v_a_items)
                 SELECT * FROM c JOIN (SELECT count(*) AS n FROM a_secrets)",
                &empty,
                &opts,
            )
            .await
            .unwrap_err();
        match err {
            Error::Sandbox(SandboxError::Denied(denial)) => {
                assert_eq!(denial.action, ActionCode::Read);
                assert!(!denial.is_write_or_admin());
            }
            other => panic!("expected SandboxError::Denied, got {other:?}"),
        }

        let err = sandbox
            .query("SELECT sqlite_version()", &empty, &opts)
            .await
            .unwrap_err();
        match err {
            Error::Sandbox(SandboxError::Denied(denial)) => {
                assert_eq!(denial.action, ActionCode::Function);
                assert!(!denial.is_write_or_admin());
            }
            other => panic!("expected SandboxError::Denied, got {other:?}"),
        }

        let err = sandbox
            .query("DELETE FROM a_items", &empty, &opts)
            .await
            .unwrap_err();
        match err {
            Error::Sandbox(SandboxError::Denied(denial)) => {
                assert_eq!(denial.action, ActionCode::Delete);
                assert!(denial.is_write_or_admin());
            }
            other => panic!("expected SandboxError::Denied, got {other:?}"),
        }

        let err = sandbox
            .query("PRAGMA user_version", &empty, &opts)
            .await
            .unwrap_err();
        match err {
            Error::Sandbox(SandboxError::Denied(denial)) => {
                assert_eq!(denial.action, ActionCode::Pragma);
                assert!(denial.is_write_or_admin());
            }
            other => panic!("expected SandboxError::Denied, got {other:?}"),
        }

        db.close().await?;
        Ok(())
    }

    #[tokio::test]
    async fn an_immutable_sandbox_refuses_a_live_wal_and_reads_its_archive() -> anyhow::Result<()> {
        let dir = tempdir()?;
        let db_path = dir.path().join("immutable.db");
        let db = seed_db(&db_path, "imm").await?;
        let empty = SandboxBindings::None;
        let opts = SandboxQueryOptions::new();

        ensure_no_live_wal(&db_path).expect_err("live WAL sidecars refused");
        let imm_live =
            ReadOnlySandbox::from_surface(&db_path, true, db.query_surface(&[ModA::ID, ModB::ID])?);
        let wal_err = imm_live.query("SELECT 1", &empty, &opts).await.unwrap_err();
        assert!(matches!(wal_err, Error::Configuration(_)), "{wal_err:?}");

        let archive = dir.path().join("archive.db");
        db.export_archive(&archive).await?;
        ensure_no_live_wal(&archive)?;
        let imm_archive =
            ReadOnlySandbox::from_surface(&archive, true, db.query_surface(&[ModA::ID, ModB::ID])?);
        let res = imm_archive
            .query("SELECT count(*) FROM v_a_items", &empty, &opts)
            .await?;
        assert_eq!(res.rows[0][0].int64()?, 5);

        db.close().await?;
        Ok(())
    }

    #[cfg(unix)]
    #[tokio::test]
    async fn parent_directory_symlink_swap_fails_closed_for_queries_and_sessions()
    -> anyhow::Result<()> {
        use std::os::unix::fs::symlink;

        let dir = tempdir()?;
        let data_dir = dir.path().join("data");
        let data_orig = dir.path().join("data_orig");
        let outside_dir = dir.path().join("outside");
        fs::create_dir(&data_dir)?;
        fs::create_dir(&outside_dir)?;

        let inside_path = data_dir.join("db.sqlite");
        let outside_path = outside_dir.join("db.sqlite");
        let inside_db = seed_db(&inside_path, "inside").await?;
        let outside_db = seed_db(&outside_path, "outside").await?;
        let surface = inside_db.query_surface(&[ModA::ID])?;
        let sandbox = ReadOnlySandbox::from_surface(&inside_path, false, surface);
        inside_db.close().await?;
        outside_db.close().await?;

        let empty = SandboxBindings::None;
        let opts = SandboxQueryOptions::new();

        let initial = sandbox
            .query("SELECT name FROM v_a_items WHERE id = 1", &empty, &opts)
            .await?;
        assert_eq!(initial.rows[0][0].text()?, "inside-item-1");

        let initial_session = sandbox.read_session(&opts).await?;
        let session_row = initial_session
            .query("SELECT name FROM v_a_items WHERE id = 1", &empty)
            .await?;
        assert_eq!(session_row.rows[0][0].text()?, "inside-item-1");
        initial_session.close().await?;

        fs::rename(&data_dir, &data_orig)?;
        symlink(&outside_dir, &data_dir)?;

        let query_err = sandbox
            .query("SELECT name FROM v_a_items WHERE id = 1", &empty, &opts)
            .await
            .unwrap_err();
        assert!(
            matches!(query_err, Error::Sandbox(SandboxError::TargetChanged)),
            "expected SandboxError::TargetChanged after parent symlink swap, got {query_err:?}"
        );

        let session_err = sandbox
            .read_session(&opts)
            .await
            .err()
            .expect("read_session must fail closed after parent symlink swap");
        assert!(
            matches!(session_err, Error::Sandbox(SandboxError::TargetChanged)),
            "expected SandboxError::TargetChanged on read_session after parent symlink swap, got {session_err:?}"
        );

        let tables_err = sandbox.tables(&opts).await.unwrap_err();
        assert!(
            matches!(tables_err, Error::Sandbox(SandboxError::TargetChanged)),
            "expected SandboxError::TargetChanged on tables after parent symlink swap, got {tables_err:?}"
        );

        let schema_err = sandbox.schema("v_a_items", &opts).await.unwrap_err();
        assert!(
            matches!(schema_err, Error::Sandbox(SandboxError::TargetChanged)),
            "expected SandboxError::TargetChanged on schema after parent symlink swap, got {schema_err:?}"
        );

        Ok(())
    }

    #[cfg(unix)]
    #[tokio::test]
    async fn replaced_target_file_fails_closed_even_without_symlinks() -> anyhow::Result<()> {
        let dir = tempdir()?;
        let data_dir = dir.path().join("data");
        let outside_dir = dir.path().join("outside");
        fs::create_dir(&data_dir)?;
        fs::create_dir(&outside_dir)?;

        let inside_path = data_dir.join("db.sqlite");
        let outside_path = outside_dir.join("db.sqlite");
        let inside_db = seed_db(&inside_path, "inside").await?;
        let outside_db = seed_db(&outside_path, "outside").await?;
        let surface = inside_db.query_surface(&[ModA::ID])?;
        let sandbox = ReadOnlySandbox::from_surface(&inside_path, false, surface);
        inside_db.close().await?;
        outside_db.close().await?;

        let empty = SandboxBindings::None;
        let opts = SandboxQueryOptions::new();

        let initial = sandbox
            .query("SELECT name FROM v_a_items WHERE id = 1", &empty, &opts)
            .await?;
        assert_eq!(initial.rows[0][0].text()?, "inside-item-1");

        fs::remove_file(&inside_path)?;
        fs::rename(&outside_path, &inside_path)?;

        let query_err = sandbox
            .query("SELECT name FROM v_a_items WHERE id = 1", &empty, &opts)
            .await
            .unwrap_err();
        assert!(
            matches!(query_err, Error::Sandbox(SandboxError::TargetChanged)),
            "expected SandboxError::TargetChanged after in-place file swap, got {query_err:?}"
        );

        let session_err = sandbox
            .read_session(&opts)
            .await
            .err()
            .expect("read_session must fail closed after in-place file swap");
        assert!(
            matches!(session_err, Error::Sandbox(SandboxError::TargetChanged)),
            "expected SandboxError::TargetChanged on read_session after in-place file swap, got {session_err:?}"
        );

        Ok(())
    }

    #[cfg(unix)]
    #[tokio::test]
    async fn pinned_identity_constructor_closes_authorization_to_open_window() -> anyhow::Result<()>
    {
        use std::os::unix::fs::symlink;

        let dir = tempdir()?;
        let data_dir = dir.path().join("data");
        let data_orig = dir.path().join("data_orig");
        let outside_dir = dir.path().join("outside");
        fs::create_dir(&data_dir)?;
        fs::create_dir(&outside_dir)?;

        let inside_path = data_dir.join("db.sqlite");
        let outside_path = outside_dir.join("db.sqlite");
        let inside_db = seed_db(&inside_path, "inside").await?;
        let outside_db = seed_db(&outside_path, "outside").await?;
        let surface = inside_db.query_surface(&[ModA::ID])?;
        inside_db.close().await?;
        outside_db.close().await?;

        let authorized_file = fs::File::open(&inside_path)?;
        let identity = FileIdentity::from_file(&authorized_file)?;
        drop(authorized_file);

        let opts = SandboxQueryOptions::new();
        let pinned_surface =
            ReadOnlySandbox::from_surface_pinned(&inside_path, false, surface.clone(), identity)?;
        assert_eq!(pinned_surface.identity(), Some(identity));
        let row = pinned_surface
            .query(
                "SELECT name FROM v_a_items WHERE id = 1",
                &SandboxBindings::None,
                &opts,
            )
            .await?;
        assert_eq!(row.rows[0][0].text()?, "inside-item-1");

        let pinned_discovered = ReadOnlySandbox::for_file_pinned(
            &inside_path,
            false,
            Some(vec!["a_items".to_owned()]),
            identity,
            &opts,
        )
        .await?;
        assert_eq!(pinned_discovered.identity(), Some(identity));

        fs::rename(&data_dir, &data_orig)?;
        symlink(&outside_dir, &data_dir)?;

        let err = ReadOnlySandbox::from_surface_pinned(&inside_path, false, surface, identity)
            .unwrap_err();
        assert!(
            matches!(err, Error::Sandbox(SandboxError::TargetChanged)),
            "expected SandboxError::TargetChanged for stale FileIdentity, got {err:?}"
        );

        let discover_err = ReadOnlySandbox::for_file_pinned(
            &inside_path,
            false,
            Some(vec!["a_items".to_owned()]),
            identity,
            &opts,
        )
        .await
        .unwrap_err();
        assert!(
            matches!(discover_err, Error::Sandbox(SandboxError::TargetChanged)),
            "expected SandboxError::TargetChanged on for_file_pinned, got {discover_err:?}"
        );

        Ok(())
    }

    #[cfg(unix)]
    #[tokio::test]
    async fn musq_nofollow_rejects_symlink_database_and_symlink_parent() -> anyhow::Result<()> {
        use std::os::unix::fs::symlink;

        let dir = tempdir()?;
        let real_dir = dir.path().join("real");
        fs::create_dir(&real_dir)?;
        let real_path = real_dir.join("db.sqlite");
        let db = seed_db(&real_path, "real").await?;
        db.close().await?;

        let canonical_real = fs::canonicalize(&real_path)?;
        let canonical_dir = canonical_real.parent().expect("parent").to_path_buf();

        let file_link = canonical_dir.join("link.sqlite");
        symlink(&canonical_real, &file_link)?;

        let dir_link = canonical_dir
            .parent()
            .expect("grandparent")
            .join("dir_link");
        symlink(&canonical_dir, &dir_link)?;
        let through_dir_link = dir_link.join("db.sqlite");

        for symlink_path in [&file_link, &through_dir_link] {
            let err = Musq::new()
                .read_only(true)
                .nofollow(true)
                .open(symlink_path)
                .await
                .unwrap_err();
            assert!(
                matches!(
                    err,
                    Error::Sqlite(ref sqlite)
                        if sqlite.primary == PrimaryErrCode::CantOpen
                            && sqlite.extended == Some(ExtendedErrCode::CantOpenSymlink)
                ),
                "expected CantOpenSymlink for {}, got {err:?}",
                symlink_path.display()
            );
        }

        let pool = Musq::new()
            .read_only(true)
            .nofollow(true)
            .open(&canonical_real)
            .await?;
        let count: i64 = query_as::<(i64,)>("SELECT count(*) FROM a_items")
            .fetch_one(&pool)
            .await?
            .0;
        assert_eq!(count, 5);
        pool.close().await;

        Ok(())
    }

    #[tokio::test]
    async fn unpinned_missing_path_stays_closed_even_if_file_appears_later() -> anyhow::Result<()> {
        let dir = tempdir()?;
        let late_path = dir.path().join("late.sqlite");
        let sandbox = ReadOnlySandbox::from_surface(&late_path, false, QuerySurface::new());
        assert_eq!(sandbox.identity(), None);

        let db = seed_db(&late_path, "late").await?;
        db.close().await?;

        let err = sandbox
            .query(
                "SELECT 1",
                &SandboxBindings::None,
                &SandboxQueryOptions::new(),
            )
            .await
            .unwrap_err();
        assert!(
            matches!(
                err,
                Error::Sandbox(SandboxError::Sqlite(ref failure))
                    if failure.stage == SandboxStage::Open
                        && failure.primary == PrimaryErrCode::CantOpen
            ),
            "expected closed open failure for unpinned sandbox, got {err:?}"
        );
        Ok(())
    }

    #[cfg(unix)]
    #[tokio::test]
    async fn immutable_sandbox_rejects_parent_symlink_swap_and_file_replacement()
    -> anyhow::Result<()> {
        use std::os::unix::fs::symlink;

        let dir = tempdir()?;
        let data_dir = dir.path().join("data");
        let data_orig = dir.path().join("data_orig");
        let outside_dir = dir.path().join("outside");
        fs::create_dir(&data_dir)?;
        fs::create_dir(&outside_dir)?;

        let inside_live = dir.path().join("inside_live.sqlite");
        let outside_live = dir.path().join("outside_live.sqlite");
        let inside_db = seed_db(&inside_live, "inside").await?;
        let outside_db = seed_db(&outside_live, "outside").await?;
        let surface = inside_db.query_surface(&[ModA::ID])?;

        let inside_archive = data_dir.join("archive.sqlite");
        let outside_archive = outside_dir.join("archive.sqlite");
        inside_db.export_archive(&inside_archive).await?;
        outside_db.export_archive(&outside_archive).await?;
        inside_db.close().await?;
        outside_db.close().await?;

        let empty = SandboxBindings::None;
        let opts = SandboxQueryOptions::new();

        let sandbox = ReadOnlySandbox::from_surface(&inside_archive, true, surface.clone());
        let initial = sandbox
            .query("SELECT name FROM v_a_items WHERE id = 1", &empty, &opts)
            .await?;
        assert_eq!(initial.rows[0][0].text()?, "inside-item-1");

        // Parent directory symlink swap fails closed in immutable mode.
        fs::rename(&data_dir, &data_orig)?;
        symlink(&outside_dir, &data_dir)?;
        let symlink_err = sandbox
            .query("SELECT name FROM v_a_items WHERE id = 1", &empty, &opts)
            .await
            .unwrap_err();
        assert!(
            matches!(symlink_err, Error::Sandbox(SandboxError::TargetChanged)),
            "expected TargetChanged for immutable symlink swap, got {symlink_err:?}"
        );

        // Restore directory, then replace the archive file in place without
        // symlinks.
        fs::remove_file(&data_dir)?;
        fs::rename(&data_orig, &data_dir)?;
        let fresh = ReadOnlySandbox::from_surface(&inside_archive, true, surface);
        fs::remove_file(&inside_archive)?;
        fs::rename(&outside_archive, &inside_archive)?;
        let replace_err = fresh
            .query("SELECT name FROM v_a_items WHERE id = 1", &empty, &opts)
            .await
            .unwrap_err();
        assert!(
            matches!(replace_err, Error::Sandbox(SandboxError::TargetChanged)),
            "expected TargetChanged for immutable in-place swap, got {replace_err:?}"
        );

        Ok(())
    }

    #[cfg(unix)]
    #[tokio::test]
    async fn fleet_query_pinned_enforces_supplied_identities_across_all_targets()
    -> anyhow::Result<()> {
        let dir = tempdir()?;
        let p1 = dir.path().join("one.sqlite");
        let p2 = dir.path().join("two.sqlite");
        let rogue = dir.path().join("rogue.sqlite");

        let db1 = seed_db(&p1, "one").await?;
        let db2 = seed_db(&p2, "two").await?;
        let db_rogue = seed_db(&rogue, "rogue").await?;
        let surface = db1.query_surface(&[ModA::ID])?;
        db1.close().await?;
        db2.close().await?;
        db_rogue.close().await?;

        let id1 = FileIdentity::from_file(&fs::File::open(&p1)?)?;
        let id2 = FileIdentity::from_file(&fs::File::open(&p2)?)?;

        let empty = SandboxBindings::None;
        let opts = SandboxQueryOptions::new();

        let res = fleet_query_pinned(
            &[(&p1, id1), (&p2, id2)],
            &surface,
            "SELECT name FROM v_a_items WHERE id = 1",
            &empty,
            &opts,
        )
        .await?;
        assert_eq!(res.rows.len(), 2);
        assert_eq!(res.rows[0][1].text()?, "one-item-1");
        assert_eq!(res.rows[1][1].text()?, "two-item-1");

        // Replace second target before calling fleet_query_pinned.
        fs::remove_file(&p2)?;
        fs::rename(&rogue, &p2)?;
        let err = fleet_query_pinned(
            &[(&p1, id1), (&p2, id2)],
            &surface,
            "SELECT name FROM v_a_items WHERE id = 1",
            &empty,
            &opts,
        )
        .await
        .unwrap_err();
        assert!(
            matches!(err, Error::Sandbox(SandboxError::TargetChanged)),
            "expected TargetChanged when second fleet target changed, got {err:?}"
        );

        Ok(())
    }

    /// 81-view, 80-table, 120-index module exercising batched catalog
    /// inventory, batched declaration validation, and batched two-pass
    /// execution without relaxing any sandbox security boundary.
    struct LargeSurfaceMod;

    impl Module for LargeSurfaceMod {
        const ID: &'static str = "sandbox.large_surface";
        const TABLE_PREFIX: &'static str = "ls_";
        const SCHEMA_VERSION: u32 = 1;

        async fn install(tx: &mut Transaction<&mut Connection>) -> Result<()> {
            for idx in 0..80 {
                let table_sql = format!(
                    "CREATE TABLE ls_t_{idx} (id INTEGER PRIMARY KEY, label TEXT NOT NULL, val INTEGER NOT NULL)"
                );
                query(&table_sql).execute(&**tx).await?;
                let idx_a = format!("CREATE INDEX ls_idx_{idx}_label ON ls_t_{idx}(label)");
                query(&idx_a).execute(&**tx).await?;
                if idx % 2 == 0 {
                    let idx_b = format!("CREATE INDEX ls_idx_{idx}_val ON ls_t_{idx}(val)");
                    query(&idx_b).execute(&**tx).await?;
                }
            }
            Ok(())
        }

        fn query_surface(&self) -> QuerySurface {
            let mut ddl = String::new();
            let mut helpers = String::new();
            for idx in 0..80 {
                let view_name = format!("v_ls_{idx}");
                helpers.push_str(&format!(
                    "CREATE TEMP VIEW _{view_name} AS SELECT id, label, val FROM main.ls_t_{idx};\n"
                ));
                ddl.push_str(&format!(
                    "CREATE TEMP VIEW {view_name} AS SELECT * FROM _{view_name};\n"
                ));
            }
            ddl.push_str(
                "CREATE TEMP VIEW v_ls_joined AS SELECT v_ls_0.id, v_ls_0.label, v_ls_1.val FROM v_ls_0 INNER JOIN v_ls_1 ON v_ls_0.id = v_ls_1.id;\n",
            );

            QuerySurface::builder()
                .module(Self::ID, Self::TABLE_PREFIX, Self::SCHEMA_VERSION)
                .private_views(helpers)
                .public_views(ddl)
                .build()
                .expect("large surface declaration must build")
        }
    }

    #[tokio::test]
    async fn large_81_view_surface_preserves_security_and_parity() -> anyhow::Result<()> {
        let dir = tempdir()?;
        let path = dir.path().join("large_surface.sqlite");
        let db = Database::open(&path, DatabaseOptions::new()).await?;
        db.mount(LargeSurfaceMod).await?;
        db.write(async |tx| {
            query("INSERT INTO ls_t_0 (id, label, val) VALUES (1, 'alpha', 10)")
                .execute(&**tx)
                .await?;
            query("INSERT INTO ls_t_1 (id, label, val) VALUES (1, 'beta', 20)")
                .execute(&**tx)
                .await?;
            Ok::<_, Error>(())
        })
        .await?;

        let sandbox = ReadOnlySandbox::new(&db, &[LargeSurfaceMod::ID])?;
        let opts = SandboxQueryOptions::new();

        // One-shot query over both a direct view and a view-to-view join.
        let direct = sandbox
            .query(
                "SELECT id, label FROM v_ls_0",
                &SandboxBindings::None,
                &opts,
            )
            .await?;
        assert_eq!(direct.columns, ["id", "label"]);
        assert_eq!(direct.rows.len(), 1);
        assert_eq!(direct.rows[0][1].text()?, "alpha");

        let joined = sandbox
            .query(
                "SELECT id, label, val FROM v_ls_joined",
                &SandboxBindings::None,
                &opts,
            )
            .await?;
        assert_eq!(joined.columns, ["id", "label", "val"]);
        assert_eq!(joined.rows.len(), 1);
        assert_eq!(joined.rows[0][1].text()?, "alpha");
        assert_eq!(joined.rows[0][2].int64()?, 20);

        // ReadSession parity on the same 81-view surface.
        let session = sandbox.read_session(&opts).await?;
        let via_session = session
            .query(
                "SELECT id, label, val FROM v_ls_joined",
                &SandboxBindings::None,
            )
            .await?;
        assert_eq!(via_session.rows.len(), 1);
        assert_eq!(via_session.rows[0][0].int64()?, 1);
        assert_eq!(via_session.rows[0][1].text()?, "alpha");
        assert_eq!(via_session.rows[0][2].int64()?, 20);
        session.close().await?;

        // Direct base table read must remain denied.
        let base_err = sandbox
            .query("SELECT id FROM ls_t_0", &SandboxBindings::None, &opts)
            .await
            .unwrap_err();
        assert!(
            matches!(base_err, Error::Sandbox(SandboxError::Denied(_))),
            "expected Denied on base table, got {base_err:?}"
        );

        // Catalog table read must remain denied.
        let cat_err = sandbox
            .query(
                "SELECT name FROM sqlite_schema",
                &SandboxBindings::None,
                &opts,
            )
            .await
            .unwrap_err();
        assert!(
            matches!(cat_err, Error::Sandbox(SandboxError::Denied(_))),
            "expected Denied on sqlite_schema, got {cat_err:?}"
        );

        // CTE collision with an allowlisted view must remain rejected.
        let cte_err = sandbox
            .query(
                "WITH v_ls_0 AS (SELECT 1 AS id) SELECT id FROM v_ls_0",
                &SandboxBindings::None,
                &opts,
            )
            .await
            .unwrap_err();
        assert!(
            matches!(
                cte_err,
                Error::Sandbox(SandboxError::Rejected(SandboxRejection::CteCollision))
            ),
            "expected CteCollision, got {cte_err:?}"
        );

        // Unified QueryDeadline (zero timeout) must fail closed as Timeout.
        let expired = SandboxQueryOptions::new().timeout(Duration::ZERO);
        let timeout_err = sandbox
            .query("SELECT id FROM v_ls_0", &SandboxBindings::None, &expired)
            .await
            .unwrap_err();
        assert!(
            matches!(timeout_err, Error::Sandbox(SandboxError::Timeout(_))),
            "expected QueryTimeout on zero deadline, got {timeout_err:?}"
        );

        Ok(())
    }
}
