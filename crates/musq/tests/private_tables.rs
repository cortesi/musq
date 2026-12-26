//! Private indexes belong to one pinned reader and one module.

#[cfg(test)]
mod tests {
    use std::sync::{
        Arc,
        atomic::{AtomicUsize, Ordering},
    };

    use musq::{
        Error, Musq, QuerySurface, ReadOnlySandbox, SandboxBindings, SandboxError,
        SandboxQueryOptions, SandboxWorkLimits, Text, Value, WorkResource, query, query_as,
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
}
