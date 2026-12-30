//! Private indexes belong to one pinned reader and one module.

#[cfg(test)]
mod tests {
    use std::{
        future::pending,
        path::Path,
        sync::{
            Arc,
            atomic::{AtomicUsize, Ordering},
        },
        time::Instant,
    };

    use musq::{
        Error, JournalMode, Musq, Pool, QuerySurface, ReadOnlySandbox, SandboxBindings,
        SandboxCancellation, SandboxError, SandboxQueryOptions, SandboxWorkLimits, SearchCorpus,
        SearchTokenizer, Text, Value, WalCheckpointMode, WorkResource, query, query_as,
    };

    const PATHS: &str = "CREATE TEMP TABLE _visible_paths (
    node_id INTEGER PRIMARY KEY,
    path TEXT NOT NULL UNIQUE,
    parent TEXT,  -- NULL only for the workspace root
    tree_order INTEGER NOT NULL,
    editable INTEGER NOT NULL,
    lock_id TEXT
) STRICT;";
    const HELPERS: &str = "CREATE TEMP VIEW _nodes AS SELECT path,body FROM _visible_paths JOIN main.node ON node.id=node_id;";
    const PUBLIC: &str = "CREATE TEMP VIEW nodes AS SELECT path, body FROM _nodes;";

    fn integer(value: i64) -> Value {
        Value::Integer {
            value,
            type_info: None,
        }
    }
    fn text(value: &str) -> Value {
        Value::Text {
            value: Text::new(value.to_owned()),
            type_info: None,
        }
    }
    fn row(id: i64) -> Vec<Value> {
        vec![
            integer(id),
            text("/"),
            Value::Null { type_info: None },
            integer(0),
            integer(1),
            Value::Null { type_info: None },
        ]
    }

    #[test]
    fn typed_ddl() -> anyhow::Result<()> {
        let declare =
            |ddl| QuerySurface::builder().private_table(ddl, |_, _, _| Box::pin(async { Ok(()) }));
        declare(PATHS).build()?;
        declare("CREATE TEMPORARY TABLE links(parent INT, child TEXT, PRIMARY KEY(parent,child)) STRICT, WITHOUT ROWID").build()?;
        for ddl in [
            "CREATE TABLE a(i INTEGER)",
            "CREATE TEMP TABLE a AS SELECT 1",
            "CREATE TEMP TABLE a(i INTEGER); CREATE INDEX idx ON a(i)",
            "CREATE TEMP TABLE a(i INTEGER); CREATE TEMP TABLE b(i INTEGER)",
            "CREATE TEMP TABLE a(i INTEGER REFERENCES b(i))",
            "CREATE TEMP TABLE a(i INTEGER PRIMARY KEY AUTOINCREMENT)",
            "CREATE TEMP TABLE a(i INTEGER DEFAULT(abs(-1)))",
            "CREATE TEMP TABLE a(i INTEGER CHECK (i>0))",
            "CREATE TEMP TABLE a(i INTEGER); CREATE TEMP TRIGGER t AFTER INSERT ON a BEGIN SELECT 1; END;",
        ] {
            assert!(declare(ddl).build().is_err(), "{ddl}");
        }
        assert!(
            declare(PATHS)
                .public_views("CREATE TEMP VIEW _Visible_paths AS SELECT 1")
                .build()
                .is_err()
        );
        Ok(())
    }

    #[tokio::test]
    async fn visible_paths() -> anyhow::Result<()> {
        let dir = tempfile::tempdir()?;
        let path = dir.path().join("test.db");
        let pool = Musq::new().create_if_missing(true).open(&path).await?;
        query("CREATE TABLE node(id INTEGER PRIMARY KEY,body TEXT); INSERT INTO node VALUES (1,'visible'),(2,'hidden');").execute(&pool).await?;
        let calls = Arc::new(AtomicUsize::new(0));
        let build = |id| {
            let count = calls.clone();
            QuerySurface::builder()
                .private_table(PATHS, move |conn, _, sink| {
                    count.fetch_add(1, Ordering::Relaxed);
                    Box::pin(async move {
                        let (n,): (i64,) = query_as("SELECT count(*) FROM main.node")
                            .fetch_one(conn)
                            .await?;
                        assert_eq!(n, 2);
                        sink.push(row(id))
                    })
                })
                .private_views(HELPERS)
                .public_views(PUBLIC)
                .build()
        };
        let opts = SandboxQueryOptions::new();
        let surface = build(1)?;
        let sb = ReadOnlySandbox::from_surface(&path, false, surface.clone());
        let session = sb.read_session(&opts).await?;
        let one = session.selection().await?;
        assert_eq!(session.tables().await?.len(), 1);
        for sql in [
            "SELECT body FROM nodes WHERE path='/'",
            "SELECT count(*) FROM nodes",
        ] {
            let result = session.query(sql, &SandboxBindings::None).await?;
            assert_eq!(result.rows.len(), 1);
            if sql.contains("body") {
                assert_eq!(result.rows[0][0].text()?, "visible");
            } else {
                assert_eq!(result.rows[0][0].int64()?, 1);
            }
        }
        for sql in [
            "SELECT * FROM _nodes",
            "SELECT * FROM _visible_paths",
            "SELECT * FROM temp._visible_paths",
            "SELECT count(*) FROM _visible_paths",
            "SELECT * FROM main.node",
            "WITH _visible_paths AS (SELECT 1) SELECT * FROM nodes",
        ] {
            assert!(
                session.query(sql, &SandboxBindings::None).await.is_err(),
                "{sql}"
            );
        }
        assert_eq!(calls.load(Ordering::Relaxed), 1);
        assert!(one == sb.selection(&opts).await?);
        assert!(
            one != ReadOnlySandbox::from_surface(&path, false, build(2)?)
                .selection(&opts)
                .await?
        );
        let other = QuerySurface::builder()
            .public_views("CREATE TEMP VIEW other AS SELECT 1 AS n")
            .build()?;
        let narrowed = QuerySurface::union([&surface, &other])?.select(&["other"])?;
        ReadOnlySandbox::from_surface(&path, false, narrowed)
            .selection(&opts)
            .await?;
        assert_eq!(calls.load(Ordering::Relaxed), 3);
        sb.validate(&opts).await?;
        assert_eq!(calls.load(Ordering::Relaxed), 4);
        let corpus = SearchCorpus {
            relation: "nodes",
            references: &["path"],
            fields: &["body"],
            tokenizer: SearchTokenizer::Unicode61,
        };
        let hits = sb
            .search(&corpus, "visible OR hidden", 0, &opts, |selection| {
                assert!(selection == &one);
                Ok(())
            })
            .await?;
        assert_eq!(hits.total, 1);
        assert_eq!(hits.hits.rows[0][0].text()?, "/");
        assert_eq!(calls.load(Ordering::Relaxed), 5);
        session.close().await?;
        Ok(())
    }

    fn build(case: &'static str) -> musq::QuerySurfaceBuilder {
        QuerySurface::builder().private_table(PATHS, move |conn, _, sink| {
            Box::pin(async move {
                sink.push(row(1))?;
                match case {
                    "duplicate_key" => sink.push(row(2)),
                    "missing" => sink.push(vec![integer(1)]),
                    "null" => {
                        let mut x = row(2);
                        x[0] = Value::Null { type_info: None };
                        sink.push(x)
                    }
                    "type" => {
                        let mut x = row(2);
                        x[2] = integer(1);
                        sink.push(x)
                    }
                    "swallow" => {
                        assert!(sink.push(vec![]).is_err());
                        Ok(())
                    }
                    "schema" => {
                        query("PRAGMA query_only = OFF; CREATE TEMP TABLE extra(i INT);")
                            .execute(conn)
                            .await?;
                        Ok(())
                    }
                    "txn" => {
                        query("COMMIT; BEGIN; SELECT * FROM main.node;")
                            .execute(conn)
                            .await?;
                        Ok(())
                    }
                    "large" => {
                        let mut x = row(2);
                        x[1] = text(&"a".repeat(65536));
                        sink.push(x)
                    }
                    _ => Ok(()),
                }
            })
        })
    }

    async fn host_reader(path: &Path) -> musq::Result<(Pool, ReadOnlySandbox)> {
        let writer = Musq::new()
            .create_if_missing(true)
            .journal_mode(JournalMode::Wal)
            .open(path)
            .await?;
        query(
            "CREATE TABLE node(id INTEGER PRIMARY KEY,body TEXT);
               INSERT INTO node VALUES (1,'old'),(2,'hidden')",
        )
        .execute(&writer)
        .await?;
        let surface = build("ok")
            .private_views(HELPERS)
            .public_views(PUBLIC)
            .build()?;
        Ok((writer, ReadOnlySandbox::from_surface(path, false, surface)))
    }

    #[tokio::test]
    async fn finish_with_reads_private_membership_and_original_rows() -> anyhow::Result<()> {
        let dir = tempfile::tempdir()?;
        let (writer, sandbox) = host_reader(&dir.path().join("finish.db")).await?;
        let session = sandbox.read_session(&SandboxQueryOptions::new()).await?;
        let sql =
            "SELECT body FROM temp._visible_paths JOIN main.node ON node.id=node_id WHERE path=?";
        let args = SandboxBindings::Positional(vec![text("/")]);
        assert!(matches!(
            session.query(sql, &args).await,
            Err(Error::Sandbox(SandboxError::Denied(_)))
        ));
        let selected = session
            .query("SELECT path FROM nodes", &SandboxBindings::None)
            .await?;
        query("UPDATE node SET body='new' WHERE id=1")
            .execute(&writer)
            .await?;
        let path = selected.rows[0][0].text()?;
        let (body,): (String,) = session
            .finish_with(async |conn| {
                let (read_only,): (bool,) = query_as("PRAGMA query_only").fetch_one(conn).await?;
                assert!(read_only);
                query_as(sql).bind(path).fetch_one(conn).await
            })
            .await??;
        assert_eq!(body, "old");
        writer
            .wal_checkpoint(Some("main"), WalCheckpointMode::Truncate)
            .await?;
        let (actual,): (String,) = query_as("SELECT body FROM node WHERE id=1")
            .fetch_one(&writer)
            .await?;
        assert_eq!(actual, "new");
        Ok(())
    }

    #[tokio::test]
    async fn finish_with_rejects_replaced_snapshot() -> anyhow::Result<()> {
        let dir = tempfile::tempdir()?;
        let (_writer, sandbox) = host_reader(&dir.path().join("replaced.db")).await?;
        let session = sandbox.read_session(&SandboxQueryOptions::new()).await?;
        let result = session
            .finish_with(async |conn| {
                query("COMMIT; BEGIN; SELECT * FROM main.node")
                    .execute(conn)
                    .await
                    .unwrap();
            })
            .await;
        assert!(result.is_err());
        Ok(())
    }

    #[tokio::test]
    async fn finish_with_obeys_session_cancellation() -> anyhow::Result<()> {
        let dir = tempfile::tempdir()?;
        let (writer, sandbox) = host_reader(&dir.path().join("cancel-read.db")).await?;
        let token = SandboxCancellation::new();
        let opts = SandboxQueryOptions::new().cancellation(token.clone());
        let session = sandbox.read_session(&opts).await?;
        session.query("SELECT 1", &SandboxBindings::None).await?;
        query("INSERT INTO node VALUES(3,'new')")
            .execute(&writer)
            .await?;
        let result = session
            .finish_with(async |_| {
                token.cancel();
                pending::<()>().await
            })
            .await;
        assert!(matches!(
            result,
            Err(Error::Sandbox(SandboxError::Cancelled))
        ));
        writer
            .wal_checkpoint(Some("main"), WalCheckpointMode::Truncate)
            .await?;
        Ok(())
    }

    #[tokio::test]
    async fn failed_setup_does_not_publish_partial_rows() -> anyhow::Result<()> {
        let dir = tempfile::tempdir()?;
        let path = dir.path().join("test.db");
        let pool = Musq::new().create_if_missing(true).open(&path).await?;
        query("CREATE TABLE node(id INTEGER PRIMARY KEY,body TEXT)")
            .execute(&pool)
            .await?;
        let opts = SandboxQueryOptions::new();
        for case in [
            "duplicate_key",
            "missing",
            "null",
            "type",
            "swallow",
            "schema",
            "txn",
        ] {
            let surface = build(case)
                .private_views(HELPERS)
                .public_views(PUBLIC)
                .build()?;
            let sandbox = ReadOnlySandbox::from_surface(&path, false, surface);
            assert!(sandbox.selection(&opts).await.is_err(), "{case}");
        }
        let surface = build("large")
            .private_views(HELPERS)
            .public_views(PUBLIC)
            .build()?;
        let sandbox = ReadOnlySandbox::from_surface(&path, false, surface);
        for (limits, resource) in [
            (
                SandboxWorkLimits {
                    temp_bytes: 32768,
                    ..SandboxWorkLimits::DEFAULT
                },
                WorkResource::TempBytes,
            ),
            (
                SandboxWorkLimits {
                    input_bytes: 32768,
                    ..SandboxWorkLimits::DEFAULT
                },
                WorkResource::InputBytes,
            ),
            (
                SandboxWorkLimits {
                    memory_bytes: 32768,
                    ..SandboxWorkLimits::DEFAULT
                },
                WorkResource::MemoryBytes,
            ),
        ] {
            let error = sandbox
                .selection(&SandboxQueryOptions::new().work_limits(limits))
                .await
                .err()
                .expect("over budget");
            assert!(
                matches!(error,Error::Sandbox(SandboxError::Work(r)) if r==resource),
                "{error:?}"
            );
        }
        sandbox.selection(&opts).await?;
        let bad = build("ok")
            .public_views("CREATE TEMP VIEW paths AS SELECT path FROM _visible_paths")
            .build()?;
        assert!(
            ReadOnlySandbox::from_surface(&path, false, bad)
                .selection(&opts)
                .await
                .is_err()
        );
        let good = build("ok")
            .private_views(HELPERS)
            .public_views(PUBLIC)
            .build()?;
        let second = QuerySurface::builder()
            .private_views("CREATE TEMP VIEW helper AS SELECT path FROM _visible_paths")
            .public_views("CREATE TEMP VIEW x AS SELECT path FROM helper")
            .build()?;
        assert!(
            ReadOnlySandbox::from_surface(&path, false, QuerySurface::union([&good, &second])?)
                .selection(&opts)
                .await
                .is_err()
        );
        Ok(())
    }

    /// The first loader cancels after submitting one row. A new reader must
    /// get only the rows from its own load.
    #[tokio::test]
    async fn cancellation_discards_partial_access() -> anyhow::Result<()> {
        let dir = tempfile::tempdir()?;
        let path = dir.path().join("cancel.db");
        let pool = Musq::new().create_if_missing(true).open(&path).await?;
        query(
            "CREATE TABLE node(id INTEGER PRIMARY KEY,body TEXT);
               INSERT INTO node VALUES(1,'partial'),(2,'fresh');",
        )
        .execute(&pool)
        .await?;
        let cancel = SandboxCancellation::new();
        let signal = cancel.clone();
        let surface = QuerySurface::builder()
            .private_table(PATHS, move |_, _, sink| {
                let signal = signal.clone();
                Box::pin(async move {
                    if signal.is_cancelled() {
                        return sink.push(row(2));
                    }
                    sink.push(row(1))?;
                    signal.cancel();
                    Ok(())
                })
            })
            .private_views(HELPERS)
            .public_views(PUBLIC)
            .build()?;
        let db = ReadOnlySandbox::from_surface(&path, false, surface);
        let opts = SandboxQueryOptions::new();
        assert!(matches!(
            db.read_session(&opts.clone().cancellation(cancel)).await,
            Err(Error::Sandbox(SandboxError::Cancelled))
        ));
        let session = db.read_session(&opts).await?;
        let rows = session
            .query("SELECT body FROM nodes", &SandboxBindings::None)
            .await?
            .rows;
        assert_eq!(rows.len(), 1);
        assert_eq!(rows[0][0].text()?, "fresh");
        session.close().await?;
        Ok(())
    }

    const NODES: usize = 20_000;
    const BY_PATH: &str = "SELECT body FROM nodes WHERE path='/item/42'";
    const BY_BODY: &str = "SELECT path FROM nodes WHERE body='node 42'";

    async fn seed(path: &Path) -> musq::Result<musq::Pool> {
        let pool = Musq::new().create_if_missing(true).open(path).await?;
        query("CREATE TABLE node(id INTEGER PRIMARY KEY,body TEXT NOT NULL UNIQUE)")
            .execute(&pool)
            .await?;
        query(
            "WITH RECURSIVE ids(i) AS (VALUES(1) UNION ALL SELECT i+1 FROM ids WHERE i<?1)
               INSERT INTO node SELECT i, 'node ' || i FROM ids",
        )
        .bind(NODES as i64)
        .execute(&pool)
        .await?;
        Ok(pool)
    }

    /// Each reader can see one half of the tree on the same pinned file.
    fn granted(parity: i64, loads: Arc<AtomicUsize>) -> musq::QuerySurfaceBuilder {
        QuerySurface::builder()
            .private_table(PATHS, move |conn, _, sink| {
                loads.fetch_add(1, Ordering::Relaxed);
                Box::pin(async move {
                    let ids: Vec<(i64,)> =
                        query_as("SELECT id FROM main.node WHERE id % 2 = ?1 ORDER BY id")
                            .bind(parity)
                            .fetch_all(conn)
                            .await?;
                    for (id,) in ids {
                        let mut values = row(id);
                        values[1] = text(&format!("/item/{id}"));
                        sink.push(values)?;
                    }
                    Ok(())
                })
            })
            .private_views(HELPERS)
            .public_views(PUBLIC)
    }

    #[tokio::test]
    async fn readers_match_direct_filters() -> anyhow::Result<()> {
        let dir = tempfile::tempdir()?;
        let path = dir.path().join("grants.db");
        let pool = seed(&path).await?;
        let reader = |parity| -> musq::Result<_> {
            Ok(ReadOnlySandbox::from_surface(
                &path,
                false,
                granted(parity, Arc::default()).build()?,
            ))
        };
        let opts = SandboxQueryOptions::new().max_rows(NODES);
        let even = reader(0)?.read_session(&opts).await?;
        let odd = reader(1)?.read_session(&opts).await?;
        assert!(even.selection().await? != odd.selection().await?);
        for (parity, session) in [(0_i64, &even), (1, &odd)] {
            let expected: Vec<(String, String)> =
                query_as("SELECT '/item/' || id, body FROM node WHERE (id & 1)=?1 ORDER BY body")
                    .bind(parity)
                    .fetch_all(&pool)
                    .await?;
            let actual = session
                .query(
                    "SELECT path,body FROM nodes ORDER BY body",
                    &SandboxBindings::None,
                )
                .await?;
            assert_eq!(actual.rows.len(), NODES / 2);
            assert_eq!(actual.rows.len(), expected.len());
            for (values, (path, body)) in actual.rows.iter().zip(expected) {
                assert_eq!(values[0].text()?, path);
                assert_eq!(values[1].text()?, body);
            }
        }
        even.close().await?;
        odd.close().await?;
        Ok(())
    }

    #[tokio::test]
    async fn visible_paths_use_both_indexes() -> anyhow::Result<()> {
        let dir = tempfile::tempdir()?;
        let path = dir.path().join("plans.db");
        let _pool = seed(&path).await?;
        // The caller gets only SEARCH or SCAN. Inspect SQLite's detailed
        // plan in a trusted refresh hook on the same reader.
        let checked = Arc::new(AtomicUsize::new(0));
        let seen = checked.clone();
        let surface = granted(0, Arc::default())
            .public_function_hook("check_plan", move |conn, hint, _| {
                let seen = seen.clone();
                Box::pin(async move {
                    let check = match hint {
                        BY_PATH => Some((BY_PATH, "(path=?)")),
                        BY_BODY => Some((BY_BODY, "INTEGER PRIMARY KEY")),
                        _ => None,
                    };
                    if let Some((sql, expected)) = check {
                        let details: Vec<(i64, i64, i64, String)> =
                            query_as(&format!("EXPLAIN QUERY PLAN {sql}"))
                                .fetch_all(&*conn)
                                .await?;
                        assert!(
                            details
                                .iter()
                                .any(|(_, _, _, d)| d.contains("SEARCH _visible_paths")
                                    && d.contains(expected)),
                            "{sql}: {details:?}"
                        );
                        seen.fetch_add(1, Ordering::Relaxed);
                    }
                    conn.register_function("check_plan", 0, musq::FunctionFlags::default(), |_| {
                        Ok(integer(0))
                    })
                    .await
                })
            })
            .build()?;
        let db = ReadOnlySandbox::from_surface(&path, false, surface);
        let opts = SandboxQueryOptions::new();
        let session = db.read_session(&opts).await?;
        for (sql, expected) in [(BY_PATH, "node 42"), (BY_BODY, "/item/42")] {
            let plan = session.explain(sql, &SandboxBindings::None).await?;
            assert_eq!(plan.rows.len(), 2);
            for step in &plan.rows {
                assert_eq!(step[3].text()?, "SEARCH");
            }
            let result = session.query(sql, &SandboxBindings::None).await?;
            assert_eq!(result.rows[0][0].text()?, expected);
        }
        assert_eq!(checked.load(Ordering::Relaxed), 2);
        session.close().await?;
        Ok(())
    }

    /// Compare identical discovery and lookup sequences. Selection alone
    /// measures a fresh open, full load, indexing, digest, validation and
    /// close. Timings are observations. Only results and load counts are
    /// assertions.
    #[tokio::test]
    async fn compare_reader_setup_cost() -> anyhow::Result<()> {
        let dir = tempfile::tempdir()?;
        let path = dir.path().join("cost.db");
        let _pool = seed(&path).await?;
        let loads = Arc::new(AtomicUsize::new(0));
        let db = ReadOnlySandbox::from_surface(&path, false, granted(0, loads.clone()).build()?);
        let opts = SandboxQueryOptions::new();
        let none = SandboxBindings::None;
        let start = Instant::now();
        db.selection(&opts).await?;
        let setup = start.elapsed();
        assert_eq!(loads.load(Ordering::Relaxed), 1);

        let start = Instant::now();
        let tables = db.tables(&opts).await?;
        let schema = db.schema("nodes", &opts).await?;
        let body = db.query(BY_PATH, &none, &opts).await?;
        let path = db.query(BY_BODY, &none, &opts).await?;
        let standalone = start.elapsed();
        assert_eq!(loads.load(Ordering::Relaxed), 5);

        let start = Instant::now();
        let session = db.read_session(&opts).await?;
        let open = start.elapsed();
        let installed_tables = session.tables().await?;
        let installed_schema = session.schema("nodes").await?;
        let installed_body = session.query(BY_PATH, &none).await?;
        let installed_path = session.query(BY_BODY, &none).await?;
        session.close().await?;
        let total = start.elapsed();
        assert_eq!(installed_tables, tables);
        assert_eq!(installed_schema, schema);
        assert_eq!(installed_body.rows[0][0].text()?, body.rows[0][0].text()?);
        assert_eq!(installed_path.rows[0][0].text()?, path.rows[0][0].text()?);
        assert_eq!(loads.load(Ordering::Relaxed), 6);
        eprintln!(
            "{NODES} nodes, {} visible. Single standalone setup {setup:?}, four standalone calls {standalone:?}, session setup {open:?}, session total {total:?}",
            NODES / 2
        );
        Ok(())
    }
}
