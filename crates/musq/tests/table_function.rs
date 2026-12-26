//! Exercise private reads through the public sandbox interface.

#[cfg(test)]
mod tests {
    use std::{
        path::Path,
        sync::{
            Arc, Mutex,
            atomic::{AtomicUsize, Ordering},
            mpsc,
        },
    };

    use musq::{
        Error, JournalMode, Musq, PrivateLookup, QuerySurface, ReadOnlySandbox, Result,
        SandboxBindings, SandboxCancellation, SandboxError, SandboxQueryOptions, SandboxWorkLimits,
        SearchCorpus, SearchFragments, SearchTokenizer, TableColumn, TableContext, TableCursor,
        TableFunction, TableSignature,
        TableType::{Blob, Integer, Real, Text},
        Value, WorkResource,
        encode::Encode,
        query,
    };
    use tokio::sync::Notify;

    const CALL: &str = "SELECT * FROM sample_bytes('a','k',1,9)";
    const READ: PrivateLookup = PrivateLookup {
        sql: "SELECT pos, data FROM main.chunks WHERE owner=?1 AND key=?2 AND pos<=?3 ORDER BY pos DESC LIMIT 1",
        tables: &["chunks"],
        inputs: &[Text, Text, Integer],
    };

    type Pause = (Arc<Notify>, Arc<Mutex<mpsc::Receiver<()>>>);

    #[derive(Clone, Default)]
    struct Sample {
        opens: Arc<AtomicUsize>,
        reads: Arc<AtomicUsize>,
        copies: Arc<AtomicUsize>,
        cancel: Option<SandboxCancellation>,
        pause: Option<Pause>,
        bad: Option<usize>,
    }
    struct Scan {
        sample: Sample,
        args: Vec<Value>,
        pos: i64,
        stop: i64,
        copy: bool,
    }

    fn denied() -> Error {
        Error::Protocol("unavailable".into())
    }
    impl TableFunction for Sample {
        fn signature(&self) -> TableSignature {
            const {
                TableSignature {
                    name: "sample_bytes",
                    inputs: &[
                        TableColumn::required("arg_owner", Text),
                        TableColumn::required("arg_key", Text),
                        TableColumn::required("arg_start", Integer),
                        TableColumn::required("arg_stop", Integer),
                    ],
                    columns: &[
                        TableColumn::required("owner", Text),
                        TableColumn::required("key", Text),
                        TableColumn::required("start_byte", Integer),
                        TableColumn::required("bytes", Blob),
                    ],
                    lookups: &[
                        READ,
                        PrivateLookup {
                            sql: "SELECT pos FROM main.chunks WHERE owner=?1 AND key=?2 AND pos<=?3 ORDER BY pos DESC LIMIT 1",
                            ..READ
                        },
                        PrivateLookup {
                            sql: "SELECT data FROM main.chunks",
                            tables: &[],
                            inputs: &[],
                        },
                        PrivateLookup {
                            sql: "SELECT bytes FROM sample_bytes('a','k',0,1)",
                            tables: &[],
                            inputs: &[],
                        },
                    ],
                }
            }
        }
        fn open(
            &self,
            ctx: &mut TableContext<'_>,
            args: &[Value],
            used: u32,
        ) -> Result<Box<dyn TableCursor>> {
            self.opens.fetch_add(1, Ordering::Relaxed);
            let pos = args[2].int64().map_err(|_| denied())?;
            let stop = args[3].int64().map_err(|_| denied())?;
            if !matches!(args[0].text().map_err(|_| denied())?, "a" | "b")
                || args[1].text().map_err(|_| denied())? != "k"
                || pos < 0
                || stop <= pos
                || stop - pos > 16
                || stop > 10
            {
                return Err(denied());
            }
            if let Some(bad) = self.bad {
                ctx.lookup(bad, &[])?;
            }
            Ok(Box::new(Scan {
                sample: self.clone(),
                args: args.to_vec(),
                pos,
                stop: stop.min(6),
                copy: used & 8 != 0,
            }))
        }
    }

    impl TableCursor for Scan {
        fn next(&mut self, ctx: &mut TableContext<'_>) -> Result<Option<Vec<Value>>> {
            if self.pos >= self.stop {
                return Ok(None);
            }
            self.args[2] = self.pos.encode().map_err(|_| denied())?;
            let count = self.sample.reads.fetch_add(1, Ordering::Relaxed);
            if count == 1
                && let Some((notify, rx)) = &self.sample.pause
            {
                notify.notify_one();
                rx.lock().unwrap().recv().unwrap();
            }
            let row = ctx
                .lookup(usize::from(!self.copy), &self.args[..3])?
                .ok_or_else(denied)?;
            if let Some(token) = &self.sample.cancel {
                token.cancel();
            }
            let start = row.values()[0].int64().map_err(|_| denied())?;
            let end = (start + 3).min(self.stop);
            if start > self.pos || end <= self.pos {
                return Err(denied());
            }
            let bytes = if self.copy {
                self.sample.copies.fetch_add(1, Ordering::Relaxed);
                row.values()[1]
                    .blob()
                    .map_err(|_| denied())?
                    .get((self.pos - start) as usize..(end - start) as usize)
                    .ok_or_else(denied)?
            } else {
                &[]
            };
            self.pos = end;
            Ok(Some(vec![
                self.args[0].clone(),
                self.args[1].clone(),
                self.args[2].clone(),
                bytes.encode().map_err(|_| denied())?,
            ]))
        }
    }

    async fn fixture(path: &Path) -> anyhow::Result<musq::Pool> {
        let pool = Musq::new()
            .create_if_missing(true)
            .journal_mode(JournalMode::Wal)
            .open(path)
            .await?;
        query("CREATE TABLE chunks(owner TEXT,key TEXT,pos INTEGER,data BLOB,PRIMARY KEY(owner,key,pos));
    INSERT INTO chunks VALUES('a','k',0,x'616263'),('a','k',3,x'646566'),('b','k',0,x'313233'),('b','k',3,x'343536');
    CREATE VIEW stored AS SELECT * FROM sample_bytes('a','k',0,1);
    CREATE TRIGGER stored_trigger AFTER INSERT ON chunks BEGIN SELECT * FROM sample_bytes('a','k',0,1); END;").execute(&pool).await?;
        Ok(pool)
    }

    fn surface(sample: &Sample) -> QuerySurface {
        QuerySurface::builder()
            .public_table_function(sample.clone())
            .build()
            .unwrap()
    }

    #[tokio::test]
    async fn search_fragments_requires_selected_complete_ranges() -> anyhow::Result<()> {
        let dir = tempfile::tempdir()?;
        let path = dir.path().join("test.db");
        let _pool = fixture(&path).await?;
        let sample = Sample::default();
        let view = QuerySurface::builder()
            .public_views("CREATE TEMP VIEW owners AS SELECT 'a' AS id, 'k' AS k, 0 AS lo, 6 AS hi, 8 AS missing")
            .build()?;
        let combined = QuerySurface::union([&view, &surface(&sample)])?;
        let db = ReadOnlySandbox::from_surface(&path, false, combined);
        let opts = SandboxQueryOptions::new();
        let corpus = SearchCorpus {
            relation: "owners",
            references: &["id"],
            fields: &[],
            tokenizer: SearchTokenizer::Unicode61,
        };
        let field = SearchFragments {
            function: "sample_bytes",
            arguments: &["id", "k", "lo", "hi"],
            length: "hi",
            offset: "start_byte",
            value: "bytes",
        };
        for bad in [
            SearchFragments {
                function: "other",
                ..field
            },
            SearchFragments {
                offset: "owner",
                ..field
            },
            SearchFragments {
                length: "missing",
                ..field
            },
            SearchFragments {
                value: "bytes) --",
                ..field
            },
        ] {
            assert!(
                db.search(corpus.with_fragments(bad), "abcdef", 0, &opts, |_| Ok(()))
                    .await
                    .is_err()
            );
        }
        let page = db
            .search(corpus.with_fragments(field), "abcdef", 0, &opts, |_| Ok(()))
            .await?;
        assert_eq!(page.total, 1);
        assert_eq!(page.hits.rows[0][2].text()?, "[abcdef]");
        Ok(())
    }

    #[derive(Clone, Copy, Debug)]
    struct Pieces(&'static [(i64, &'static [u8])]);

    impl TableFunction for Pieces {
        fn signature(&self) -> TableSignature {
            const {
                TableSignature {
                    name: "pieces",
                    inputs: &[TableColumn::required("id", Integer)],
                    columns: &[
                        TableColumn::required("pos", Integer),
                        TableColumn::required("data", Blob),
                    ],
                    lookups: &[],
                }
            }
        }

        fn open(
            &self,
            _: &mut TableContext<'_>,
            _: &[Value],
            _: u32,
        ) -> Result<Box<dyn TableCursor>> {
            Ok(Box::new(*self))
        }
    }

    impl TableCursor for Pieces {
        fn next(&mut self, _: &mut TableContext<'_>) -> Result<Option<Vec<Value>>> {
            let Some(((pos, data), rest)) = self.0.split_first() else {
                return Ok(None);
            };
            self.0 = rest;
            Ok(Some(vec![
                pos.encode().map_err(|_| denied())?,
                data.encode().map_err(|_| denied())?,
            ]))
        }
    }

    async fn search_pieces(path: &Path, pieces: Pieces) -> Result<musq::SearchPage> {
        let view = QuerySurface::builder()
            .public_views("CREATE TEMP VIEW docs AS SELECT 1 AS id, 5 AS size")
            .public_table_function(pieces)
            .build()?;
        let db = ReadOnlySandbox::from_surface(path, false, view);
        let corpus = SearchCorpus {
            relation: "docs",
            references: &["id"],
            fields: &[],
            tokenizer: SearchTokenizer::Unicode61,
        }
        .with_fragments(SearchFragments {
            function: "pieces",
            arguments: &["id"],
            length: "size",
            offset: "pos",
            value: "data",
        });
        db.search(corpus, "café", 0, &SandboxQueryOptions::new(), |_| Ok(()))
            .await
    }

    #[tokio::test]
    async fn search_fragments_decodes_utf8_after_ordering() -> anyhow::Result<()> {
        let dir = tempfile::tempdir()?;
        let path = dir.path().join("test.db");
        let _pool = fixture(&path).await?;
        let page = search_pieces(&path, Pieces(&[(4, b"\xa9"), (0, b"caf\xc3")])).await?;
        assert_eq!(page.total, 1);
        assert_eq!(page.hits.rows[0][2].text()?, "[café]");
        Ok(())
    }

    #[tokio::test]
    async fn search_fragments_refuses_invalid_utf8() -> anyhow::Result<()> {
        let dir = tempfile::tempdir()?;
        let path = dir.path().join("test.db");
        let _pool = fixture(&path).await?;
        let result = search_pieces(&path, Pieces(&[(0, b"caf\xc3"), (4, b"x")])).await;
        assert!(result.is_err(), "{result:?}");
        Ok(())
    }

    #[tokio::test]
    async fn search_fragments_requires_exact_coverage_even_when_lengths_sum_correctly()
    -> anyhow::Result<()> {
        let dir = tempfile::tempdir()?;
        let path = dir.path().join("test.db");
        let _pool = fixture(&path).await?;
        for (case, pieces) in [
            ("gap", Pieces(&[(0, b"ca"), (3, b"fee")])),
            ("overlap", Pieces(&[(0, b"ca"), (1, b"fee")])),
            ("duplicate", Pieces(&[(0, b"ca"), (0, b"fee")])),
            ("empty", Pieces(&[(0, b"cafee"), (5, b"")])),
            ("nonzero start", Pieces(&[(1, b"cafee")])),
            ("negative start", Pieces(&[(-1, b"cafee")])),
        ] {
            let result = search_pieces(&path, pieces).await;
            assert!(result.is_err(), "{case}: {result:?}");
        }
        Ok(())
    }

    #[tokio::test]
    async fn projections_and_correlated_scans() -> anyhow::Result<()> {
        let dir = tempfile::tempdir()?;
        let path = dir.path().join("test.db");
        let _pool = fixture(&path).await?;
        let sample = Sample::default();
        let view = QuerySurface::builder()
            .public_views("CREATE TEMP VIEW owners AS SELECT 'a' AS id UNION ALL SELECT 'b'")
            .build()?;
        let combined = QuerySurface::union([&view, &surface(&sample)])?;
        let db = ReadOnlySandbox::from_surface(&path, false, combined.clone());
        let opts = SandboxQueryOptions::new();
        let none = SandboxBindings::None;
        let tables = db.tables(&opts).await?;
        assert_eq!(tables.len(), 2);
        assert_eq!(tables[1].name, "sample_bytes");
        assert_eq!(tables[1].column_count, 4);
        let session = db.read_session(&opts).await?;
        assert_eq!(session.tables().await?, tables);
        let schema = db.schema("sample_bytes", &opts).await?;
        assert_eq!(schema.columns.len(), 4);
        assert_eq!(schema.nullable, [Some(false); 4]);
        assert_eq!(session.schema("SAMPLE_BYTES").await?, schema);
        let inventory = session.inventory().await?;
        assert!(inventory.relations.contains(&schema));
        assert_eq!(
            inventory.selection.function_kind("sample_bytes"),
            "table_function"
        );
        session.close().await?;
        db.explain(CALL, &none, &opts).await?;
        assert_eq!(sample.opens.load(Ordering::Relaxed), 0);
        let result = db.query(CALL, &none, &opts).await?;
        assert_eq!(result.columns, ["owner", "key", "start_byte", "bytes"]);
        assert_eq!(result.rows.len(), 2);
        assert_eq!(result.rows[0][2].int64()?, 1);
        assert_eq!(result.rows[0][3].blob()?, b"bc");
        assert_eq!(result.rows[1][3].blob()?, b"def");
        let result = db
            .query(
                "SELECT bytes,bytes FROM owners JOIN sample_bytes(id,'k',?1,?2)",
                &SandboxBindings::Positional(vec![2i64.encode()?, 4i64.encode()?]),
                &opts,
            )
            .await?;
        assert_eq!(
            result
                .rows
                .iter()
                .map(|r| r[1].blob().unwrap()[0])
                .collect::<Vec<_>>(),
            b"cd34"
        );
        assert_eq!(sample.copies.load(Ordering::Relaxed), 6);
        assert_eq!(
            db.query(
                "SELECT count(*),sum(start_byte) FROM sample_bytes('a','k',0,6)",
                &none,
                &opts
            )
            .await?
            .rows[0][0]
                .int64()?,
            2
        );
        assert_eq!(sample.copies.load(Ordering::Relaxed), 6);
        assert_eq!(sample.reads.load(Ordering::Relaxed), 8);
        assert!(
            db.query("SELECT * FROM sample_bytes('a','k',6,8)", &none, &opts)
                .await?
                .rows
                .is_empty()
        );
        let session = db.read_session(&opts).await?;
        for _ in 0..2 {
            assert_eq!(session.query(CALL, &none).await?.rows[1][3].blob()?, b"def");
        }
        session.close().await?;
        let narrow = ReadOnlySandbox::from_surface(&path, false, combined.select(&["owners"])?);
        assert!(narrow.query(CALL, &none, &opts).await.is_err());
        let narrow =
            ReadOnlySandbox::from_surface(&path, false, combined.select(&["sample_bytes"])?);
        narrow.query(CALL, &none, &opts).await?;
        assert!(
            narrow
                .query("SELECT * FROM owners", &none, &opts)
                .await
                .is_err()
        );
        Ok(())
    }

    #[tokio::test]
    async fn refresh_hooks_cannot_run_private_lookups() -> anyhow::Result<()> {
        let dir = tempfile::tempdir()?;
        let path = dir.path().join("hook.db");
        let _pool = fixture(&path).await?;
        let sample = Sample::default();
        let probes = Arc::new(AtomicUsize::new(0));
        let counter = Arc::clone(&probes);
        let surface = QuerySurface::builder()
            .public_table_function(sample.clone())
            .public_function_hook("probe", move |conn, hint, _| {
                let counter = Arc::clone(&counter);
                Box::pin(async move {
                    if !hint.is_empty() {
                        assert!(query(CALL).fetch_all(&*conn).await.is_err());
                        counter.fetch_add(1, Ordering::Relaxed);
                    }
                    conn.register_function("probe", 0, musq::FunctionFlags::default(), |_| {
                        Ok(Value::Null { type_info: None })
                    })
                    .await
                })
            })
            .build()?;
        let db = ReadOnlySandbox::from_surface(&path, false, surface);
        let session = db.read_session(&SandboxQueryOptions::new()).await?;
        for _ in 0..2 {
            let result = session.query(CALL, &SandboxBindings::None).await?;
            assert_eq!(result.rows.len(), 2);
        }
        assert!(probes.load(Ordering::Relaxed) >= 2);
        session.close().await?;
        Ok(())
    }

    #[tokio::test]
    async fn reject_private_reads_invalid_ranges_and_recursion() -> anyhow::Result<()> {
        let dir = tempfile::tempdir()?;
        let path = dir.path().join("test.db");
        let _pool = fixture(&path).await?;
        let sample = Sample::default();
        let db = ReadOnlySandbox::from_surface(&path, false, surface(&sample));
        let opts = SandboxQueryOptions::new();
        let none = SandboxBindings::None;
        for sql in [
            "SELECT * FROM chunks",
            "SELECT * FROM stored",
            "INSERT INTO chunks VALUES(1,2,3,4)",
            "SELECT * FROM sample_bytes",
            "SELECT * FROM sample_bytes('a','k',0)",
            "SELECT arg_owner FROM sample_bytes('a','k',0,1)",
            "SELECT * FROM sample_bytes(NULL,'k',0,1)",
            "SELECT * FROM sample_bytes('a','k','0',1)",
            "SELECT * FROM sample_bytes('a','k',-1,1)",
            "SELECT * FROM sample_bytes('a','k',2,2)",
            "SELECT * FROM sample_bytes('a','k',0,17)",
            "SELECT * FROM sample_bytes('a','k',0,11)",
        ] {
            assert!(db.query(sql, &none, &opts).await.is_err(), "{sql}");
        }
        assert_eq!(sample.reads.load(Ordering::Relaxed), 0);
        for ddl in [
            "CREATE TEMP VIEW bad AS SELECT * FROM sample_bytes('a','k',0,1)",
            "CREATE TEMP VIEW helper AS SELECT * FROM sample_bytes('a','k',0,1); CREATE TEMP VIEW bad AS SELECT * FROM helper",
        ] {
            let surface = QuerySurface::builder()
                .public_table_function(sample.clone())
                .private_views(ddl)
                .build()?;
            let invalid = ReadOnlySandbox::from_surface(&path, false, surface);
            assert!(invalid.tables(&opts).await.is_err(), "{ddl}");
        }
        assert!(QuerySurface::builder()
            .public_table_function(sample.clone())
            .private_views("CREATE TEMP TRIGGER bad AFTER INSERT ON chunks BEGIN SELECT * FROM sample_bytes('a','k',0,1); END;")
            .build().is_err());
        for bad in [2, 3] {
            let invalid = ReadOnlySandbox::from_surface(
                &path,
                false,
                surface(&Sample {
                    bad: Some(bad),
                    ..sample.clone()
                }),
            );
            assert!(invalid.query(CALL, &none, &opts).await.is_err());
        }
        let denied_sql = "WITH keys(k) AS (VALUES('k'),('denied'))
            SELECT count(*) FROM keys JOIN sample_bytes('a',k,0,1)";
        assert!(db.query(denied_sql, &none, &opts).await.is_err());
        assert_eq!(sample.reads.load(Ordering::Relaxed), 1);
        db.query(CALL, &none, &opts).await?;
        Ok(())
    }

    #[tokio::test]
    async fn rescan_budget_and_cancellation() -> anyhow::Result<()> {
        let dir = tempfile::tempdir()?;
        let path = dir.path().join("test.db");
        let _pool = fixture(&path).await?;
        let token = SandboxCancellation::new();
        let db = ReadOnlySandbox::from_surface(
            &path,
            false,
            surface(&Sample {
                cancel: Some(token.clone()),
                ..Sample::default()
            }),
        );
        let opts = SandboxQueryOptions::new();
        assert!(matches!(
            db.query(
                CALL,
                &SandboxBindings::None,
                &opts.clone().cancellation(token)
            )
            .await,
            Err(Error::Sandbox(SandboxError::Cancelled))
        ));
        let sample = Sample::default();
        let db = ReadOnlySandbox::from_surface(&path, false, surface(&sample));
        let opts = opts.work_limits(SandboxWorkLimits {
            input_bytes: 2 * (4 * size_of::<Value>() as u64 + 18) + size_of::<Value>() as u64 + 1,
            ..SandboxWorkLimits::default()
        });
        let sql = "WITH owners(id) AS (VALUES('a'),('b'))
            SELECT count(*) FROM owners JOIN sample_bytes(id,'k',0,1)";
        let result = db.query(sql, &SandboxBindings::None, &opts).await;
        assert!(
            matches!(
                result,
                Err(Error::Sandbox(SandboxError::Work(WorkResource::InputBytes)))
            ),
            "{result:?}"
        );
        assert_eq!(sample.opens.load(Ordering::Relaxed), 2);
        Ok(())
    }

    #[tokio::test]
    async fn private_recompile_keeps_snapshot() -> anyhow::Result<()> {
        let dir = tempfile::tempdir()?;
        let path = dir.path().join("test.db");
        let pool = fixture(&path).await?;
        let notify = Arc::new(Notify::new());
        let (tx, rx) = mpsc::channel();
        let sample = Sample {
            pause: Some((notify.clone(), Arc::new(Mutex::new(rx)))),
            ..Sample::default()
        };
        let db = ReadOnlySandbox::from_surface(&path, false, surface(&sample));
        let opts = SandboxQueryOptions::new();
        let reader = db.query(CALL, &SandboxBindings::None, &opts);
        tokio::pin!(reader);
        tokio::select! {r=&mut reader=>anyhow::bail!("unexpected completion {r:?}"),()=notify.notified()=>{}}
        query("UPDATE chunks SET data=x'78797a' WHERE pos=3; CREATE INDEX changed ON chunks(pos)")
            .execute(&pool)
            .await?;
        tx.send(())?;
        assert_eq!(reader.await?.rows[1][3].blob()?, b"def");
        assert_eq!(
            db.query(CALL, &SandboxBindings::None, &opts).await?.rows[1][3].blob()?,
            b"xyz"
        );
        Ok(())
    }

    struct Echo;
    struct EchoCursor(Option<Value>);

    impl TableFunction for Echo {
        fn signature(&self) -> TableSignature {
            const {
                TableSignature {
                    name: "echo_real",
                    inputs: &[TableColumn::nullable("arg", Real)],
                    columns: &[TableColumn::nullable("answer", Real)],
                    lookups: &[],
                }
            }
        }
        fn open(
            &self,
            _: &mut TableContext<'_>,
            args: &[Value],
            _: u32,
        ) -> Result<Box<dyn TableCursor>> {
            Ok(Box::new(EchoCursor(Some(args[0].clone()))))
        }
    }

    impl TableCursor for EchoCursor {
        fn next(&mut self, _: &mut TableContext<'_>) -> Result<Option<Vec<Value>>> {
            Ok(self.0.take().map(|v| vec![v]))
        }
    }

    #[tokio::test]
    async fn nullable_inputs_and_results_preserve_real_values() -> anyhow::Result<()> {
        let dir = tempfile::tempdir()?;
        let path = dir.path().join("nullable.db");
        let _pool = fixture(&path).await?;
        let db = ReadOnlySandbox::from_surface(
            &path,
            false,
            QuerySurface::builder()
                .public_table_function(Echo)
                .build()?,
        );
        let opts = SandboxQueryOptions::new();
        let schema = db.schema("echo_real", &opts).await?;
        assert_eq!(schema.nullable, [Some(true)]);
        assert_eq!(schema.columns[0].data_type.as_deref(), Some("REAL"));
        let result=db.query("WITH v(x) AS (VALUES(NULL),(1.25)) SELECT answer FROM v CROSS JOIN echo_real(x) ORDER BY answer", &SandboxBindings::None, &opts).await?;
        assert_eq!(result.rows.len(), 2);
        assert!(result.rows[0][0].is_null());
        assert_eq!(result.rows[1][0].double()?, 1.25);
        for arg in ["", "1", "'1.25'", "CAST(X'ff' AS TEXT)"] {
            let sql = format!("SELECT * FROM echo_real({arg})");
            assert!(
                db.query(&sql, &SandboxBindings::None, &opts).await.is_err(),
                "{sql}"
            );
        }
        Ok(())
    }

    #[tokio::test]
    async fn private_correlated_join_preserves_null_and_repeated_inputs() -> anyhow::Result<()> {
        let dir = tempfile::tempdir()?;
        let path = dir.path().join("private.db");
        let _pool = fixture(&path).await?;
        let surface = QuerySurface::builder()
            .private_table(
                "CREATE TEMP TABLE source (idx INTEGER PRIMARY KEY, x REAL) STRICT",
                |_, _, rows| {
                    Box::pin(async move {
                        let value = Value::Double {
                            value: 1.25,
                            type_info: None,
                        };
                        for (idx, x) in [
                            (1_i64, value.clone()),
                            (2, Value::Null { type_info: None }),
                            (3, value),
                        ] {
                            rows.push(vec![idx.encode().map_err(|_| denied())?, x])?;
                        }
                        Ok(())
                    })
                },
            )
            .private_table_function(Echo)
            .private_views(
                "CREATE TEMP VIEW helper AS
                SELECT idx, answer FROM source CROSS JOIN echo_real(x)",
            )
            .public_views("CREATE TEMP VIEW visible AS SELECT * FROM helper")
            .build()?;
        let db = ReadOnlySandbox::from_surface(&path, false, surface);
        let opts = SandboxQueryOptions::new();
        assert!(!db.allowed_table_functions().contains(&"echo_real"));
        let selection = db.selection(&opts).await?;
        assert_eq!(selection.function_kind("echo_real"), "unknown");
        assert!(selection.base_tables().is_empty());
        let session = db.read_session(&opts).await?;
        let tables = session.tables().await?;
        assert_eq!(tables.len(), 1);
        assert_eq!(tables[0].name, "visible");
        let inventory = session.inventory().await?;
        assert_eq!(inventory.relations.len(), 1);
        assert_eq!(inventory.relations[0].name, "visible");
        assert!(inventory.functions.iter().all(|f| f.name != "echo_real"));
        assert!(!inventory.schema_sql().contains("echo_real"));
        let none = SandboxBindings::None;
        for _ in 0..2 {
            let rows = session
                .query("SELECT * FROM visible ORDER BY idx", &none)
                .await?
                .rows;
            assert_eq!(rows.len(), 3);
            assert_eq!(rows[0][1].double()?, 1.25);
            assert!(rows[1][1].is_null());
            assert_eq!(rows[2][1].double()?, 1.25);
        }
        session.close().await?;
        for sql in [
            "SELECT * FROM echo_real(1.25)",
            "SELECT count(*) FROM echo_real(NULL)",
            "SELECT * FROM source",
            "SELECT * FROM helper",
        ] {
            assert!(db.query(sql, &none, &opts).await.is_err(), "{sql}");
        }
        Ok(())
    }

    fn private_samples(sample: Sample, source: &str) -> Result<QuerySurface> {
        QuerySurface::builder()
            .private_table_function(sample)
            .private_views(format!(
                "CREATE TEMP VIEW helper AS
                WITH source(id, lo) AS (VALUES {source})
                SELECT id, start_byte, bytes FROM source
                LEFT JOIN sample_bytes(id, 'k', lo, 9) ON true"
            ))
            .public_views("CREATE TEMP VIEW visible AS SELECT * FROM helper")
            .build()
    }

    #[tokio::test]
    async fn private_scans_stop_at_limit_and_fail_on_bad_inputs() -> anyhow::Result<()> {
        let dir = tempfile::tempdir()?;
        let path = dir.path().join("left.db");
        let _pool = fixture(&path).await?;
        let sample = Sample::default();
        let surface = private_samples(sample.clone(), "('a',0),('b',6),('a',0)")?;
        let db = ReadOnlySandbox::from_surface(&path, false, surface);
        let opts = SandboxQueryOptions::new();
        let none = SandboxBindings::None;
        assert_eq!(db.selection(&opts).await?.base_tables(), ["chunks"]);
        assert_eq!(sample.opens.load(Ordering::Relaxed), 0);
        let rows = db
            .query("SELECT * FROM visible LIMIT 1", &none, &opts)
            .await?
            .rows;
        assert_eq!(rows[0][2].blob()?, b"abc");
        assert_eq!(sample.reads.load(Ordering::Relaxed), 1);
        let rows = db.query("SELECT * FROM visible", &none, &opts).await?.rows;
        assert_eq!(rows.len(), 5);
        assert_eq!(rows[2][0].text()?, "b");
        assert!(rows[2][1].is_null() && rows[2][2].is_null());
        assert_eq!(rows[4][2].blob()?, b"def");
        assert_eq!(
            db.query("SELECT count(*) FROM visible", &none, &opts)
                .await?
                .rows[0][0]
                .int64()?,
            5
        );
        for second in ["NULL", "'0'", "1.25", "-1"] {
            let surface = private_samples(sample.clone(), &format!("('a',0),('b',{second})"))?;
            let db = ReadOnlySandbox::from_surface(&path, false, surface);
            // A failed rescan invalidates the statement, including prior rows.
            assert!(
                db.query("SELECT * FROM visible", &none, &opts)
                    .await
                    .is_err(),
                "{second}"
            );
        }
        Ok(())
    }

    #[tokio::test]
    async fn private_scans_observe_cancellation_and_cumulative_budget() -> anyhow::Result<()> {
        let dir = tempfile::tempdir()?;
        let path = dir.path().join("budget.db");
        let _pool = fixture(&path).await?;
        let token = SandboxCancellation::new();
        let source = "('a',0),('b',0)";
        let surface = private_samples(
            Sample {
                cancel: Some(token.clone()),
                ..Sample::default()
            },
            source,
        )?;
        let db = ReadOnlySandbox::from_surface(&path, false, surface);
        let opts = SandboxQueryOptions::new();
        let sql = "SELECT * FROM visible";
        let none = SandboxBindings::None;
        assert!(matches!(
            db.query(sql, &none, &opts.clone().cancellation(token))
                .await,
            Err(Error::Sandbox(SandboxError::Cancelled))
        ));
        let surface = private_samples(Sample::default(), source)?;
        let db = ReadOnlySandbox::from_surface(&path, false, surface);
        let limited = opts.work_limits(SandboxWorkLimits {
            input_bytes: 1,
            ..SandboxWorkLimits::default()
        });
        let result = db.query(sql, &none, &limited).await;
        assert!(
            matches!(
                result,
                Err(Error::Sandbox(SandboxError::Work(WorkResource::InputBytes)))
            ),
            "{result:?}"
        );
        Ok(())
    }

    #[tokio::test]
    async fn only_own_private_views_can_use_a_private_table_function() -> anyhow::Result<()> {
        let dir = tempfile::tempdir()?;
        let path = dir.path().join("declarations.db");
        let _pool = fixture(&path).await?;
        assert!(
            QuerySurface::builder()
                .private_table_function(Echo)
                .private_views("CREATE TEMP VIEW ECHO_REAL AS SELECT 1 AS x")
                .build()
                .is_err()
        );
        let public = QuerySurface::builder()
            .private_table_function(Echo)
            .public_views("CREATE TEMP VIEW bad AS SELECT * FROM echo_real(1.25)")
            .build()?;
        let owner = QuerySurface::builder()
            .private_table_function(Echo)
            .public_views("CREATE TEMP VIEW visible AS SELECT 1 AS x")
            .build()?;
        let other = QuerySurface::builder()
            .private_views("CREATE TEMP VIEW helper AS SELECT * FROM echo_real(1.25)")
            .public_views("CREATE TEMP VIEW bad AS SELECT * FROM helper")
            .build()?;
        let opts = SandboxQueryOptions::new();
        for invalid in [public, QuerySurface::union([&owner, &other])?] {
            let db = ReadOnlySandbox::from_surface(&path, false, invalid);
            assert!(db.tables(&opts).await.is_err());
        }
        let valid = QuerySurface::builder()
            .private_table_function(Sample::default())
            .private_views("CREATE TEMP VIEW helper AS SELECT * FROM sample_bytes('a','k',0,1)")
            .public_views(
                "CREATE TEMP VIEW other AS SELECT * FROM helper;
                           CREATE TEMP VIEW visible AS SELECT 1 AS x",
            )
            .build()?;
        assert!(valid.select(&["sample_bytes"]).is_err());
        let narrow = valid.select(&["visible"])?;
        let db = ReadOnlySandbox::from_surface(&path, false, narrow);
        assert!(db.selection(&opts).await?.base_tables().is_empty());
        let rows = db
            .query("SELECT x FROM visible", &SandboxBindings::None, &opts)
            .await?
            .rows;
        assert_eq!(rows[0][0].int64()?, 1);
        Ok(())
    }

    #[tokio::test]
    async fn private_lookups_stay_within_module_ownership() -> anyhow::Result<()> {
        let dir = tempfile::tempdir()?;
        let path = dir.path().join("owners.db");
        let registry = musq::Database::open(&path, musq::DatabaseOptions::new()).await?;
        registry.close().await?;
        let pool = fixture(&path).await?;
        query(
            "INSERT INTO _musq_modules(module_id,table_prefix,schema_version,installed_at)
               VALUES('one','ch',1,'now'),('two','other_',1,'now')",
        )
        .execute(&pool)
        .await?;
        let opts = SandboxQueryOptions::new();
        for (id, prefix) in [("one", "ch"), ("two", "other_")] {
            let surface = QuerySurface::builder()
                .module(id, prefix, 1)
                .private_table_function(Sample::default())
                .private_views("CREATE TEMP VIEW helper AS SELECT * FROM sample_bytes('a','k',0,1)")
                .public_views("CREATE TEMP VIEW visible AS SELECT * FROM helper")
                .build()?;
            let db = ReadOnlySandbox::from_surface(&path, false, surface);
            if id == "one" {
                assert_eq!(db.selection(&opts).await?.base_tables(), ["chunks"]);
            } else {
                assert!(db.selection(&opts).await.is_err());
            }
        }
        Ok(())
    }
}
