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
        TableContext, TableCursor, TableFunction, TableSignature,
        TableType::{Blob, Integer, Text},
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
            TableSignature {
                name: "sample_bytes",
                inputs: &[
                    ("arg_owner", Text),
                    ("arg_key", Text),
                    ("arg_start", Integer),
                    ("arg_stop", Integer),
                ],
                columns: &[
                    ("owner", Text),
                    ("key", Text),
                    ("start_byte", Integer),
                    ("bytes", Blob),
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
        QuerySurface::new().with_table_function(sample.clone())
    }

    #[tokio::test]
    async fn projections_and_correlated_scans() -> anyhow::Result<()> {
        let dir = tempfile::tempdir()?;
        let path = dir.path().join("test.db");
        let _pool = fixture(&path).await?;
        let sample = Sample::default();
        let view = QuerySurface::new()
            .with_temp_view("CREATE TEMP VIEW owners AS SELECT 'a' AS id UNION ALL SELECT 'b'")
            .with_allowed_view("owners");
        let combined = QuerySurface::union([&view, &surface(&sample)]);
        let db = ReadOnlySandbox::from_surface(&path, false, combined.clone());
        let opts = SandboxQueryOptions::new();
        let none = SandboxBindings::None;
        assert_eq!(db.tables(&opts).await?.len(), 2);
        assert_eq!(db.schema("sample_bytes", &opts).await?.columns.len(), 4);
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
        let surface = surface(&sample).with_prepare_hook(move |conn, hint, _| {
            let counter = Arc::clone(&counter);
            Box::pin(async move {
                if !hint.is_empty() {
                    assert!(query(CALL).fetch_all(&*conn).await.is_err());
                    counter.fetch_add(1, Ordering::Relaxed);
                }
                Ok(())
            })
        });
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
            "CREATE TEMP TRIGGER bad AFTER INSERT ON chunks BEGIN SELECT * FROM sample_bytes('a','k',0,1); END;",
        ] {
            let invalid =
                ReadOnlySandbox::from_surface(&path, false, surface(&sample).with_temp_view(ddl));
            assert!(invalid.tables(&opts).await.is_err(), "{ddl}");
        }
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
}
