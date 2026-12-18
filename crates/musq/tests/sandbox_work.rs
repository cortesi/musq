//! Verify operation-wide accounting and cancellation through public entry
//! points.

#[cfg(test)]
mod tests {
    use std::{
        future::pending,
        path::PathBuf,
        sync::{
            Arc,
            atomic::{AtomicUsize, Ordering},
        },
        time::Duration,
    };

    use musq::{
        Error, FunctionFlags, Musq, QuerySurface, ReadOnlySandbox, SandboxBindings,
        SandboxCancellation, SandboxError, SandboxLimits, SandboxQueryOptions, SandboxWorkLimits,
        Value, WorkResource, fleet_query, query,
    };
    use tokio::{sync::Notify, task::yield_now, time::timeout};

    async fn fixture() -> anyhow::Result<(tempfile::TempDir, PathBuf)> {
        let dir = tempfile::tempdir()?;
        let path = dir.path().join("work.db");
        let pool = Musq::new().create_if_missing(true).open(&path).await?;
        query("CREATE TABLE items(n INTEGER)")
            .execute(&pool)
            .await?;
        pool.close().await;
        Ok((dir, path))
    }

    fn options(vm_steps: u64) -> SandboxQueryOptions {
        SandboxQueryOptions::new().work_limits(SandboxWorkLimits {
            vm_steps,
            ..SandboxWorkLimits::default()
        })
    }

    fn assert_vm_limit<T>(result: musq::Result<T>) {
        let error = result.err().expect("expected work refusal");
        assert!(matches!(
            error,
            Error::Sandbox(SandboxError::Work(WorkResource::VmSteps))
        ));
    }

    #[tokio::test]
    async fn discovery_and_short_setup_statements_consume_the_budget() -> anyhow::Result<()> {
        let (_dir, path) = fixture().await?;
        let surface = QuerySurface::new()
            .with_temp_view("CREATE TEMP VIEW exposed AS SELECT n FROM main.items")
            .with_allowed_view("exposed");
        let sandbox = ReadOnlySandbox::from_surface(&path, false, surface);
        assert_vm_limit(sandbox.tables(&options(0)).await);
        assert_vm_limit(sandbox.schema("exposed", &options(0)).await);
        let ordinary = ReadOnlySandbox::from_surface(&path, false, QuerySurface::new());
        ordinary
            .query("SELECT 1", &SandboxBindings::None, &options(5_000))
            .await?;
        let surface = QuerySurface::new().with_prepare_hook(|conn, _, _work| {
            Box::pin(async move {
                query(&"SELECT 1;".repeat(2_000)).execute(&*conn).await?;
                Ok(())
            })
        });
        let expensive = ReadOnlySandbox::from_surface(&path, false, surface);
        assert_vm_limit(
            expensive
                .query("SELECT 1", &SandboxBindings::None, &options(5_000))
                .await,
        );
        Ok(())
    }

    #[tokio::test]
    async fn fleet_uses_the_requested_connection_limits() -> anyhow::Result<()> {
        let (_dir, path) = fixture().await?;
        let opts = SandboxQueryOptions::new();
        assert_eq!(opts.fleet_limits, SandboxLimits::ordinary_file());
        let surface = QuerySurface::new();
        let tiny = SandboxLimits {
            schema_objects: 1,
            ..SandboxLimits::ordinary_file()
        };
        let result = fleet_query(
            &[&path],
            &surface,
            "SELECT 1",
            &SandboxBindings::None,
            &opts.fleet_limits(tiny),
        )
        .await;
        assert!(result.is_err());
        Ok(())
    }

    #[tokio::test]
    async fn fleet_keeps_one_vm_allowance_across_files() -> anyhow::Result<()> {
        let (_dir, path) = fixture().await?;
        let sql = "WITH RECURSIVE r(n) AS (VALUES(1) UNION ALL SELECT n+1 FROM r WHERE n<1000) SELECT sum(n) FROM r";
        let surface = QuerySurface::new();
        let opts = options(30_000);
        let result = fleet_query(&[&path], &surface, sql, &SandboxBindings::None, &opts).await?;
        assert_eq!(result.rows[0][1].int64()?, 500_500);
        assert_vm_limit(
            fleet_query(
                &[&path, &path],
                &surface,
                sql,
                &SandboxBindings::None,
                &opts,
            )
            .await,
        );
        Ok(())
    }

    #[tokio::test]
    async fn cancellation_and_deadline_stop_an_async_hook() -> anyhow::Result<()> {
        let (_dir, path) = fixture().await?;
        let token = SandboxCancellation::new();
        let entered = Arc::new(Notify::new());
        let started = entered.clone();
        let surface = QuerySurface::new().with_prepare_hook(move |_, _, _work| {
            started.notify_one();
            Box::pin(pending())
        });
        let sandbox = ReadOnlySandbox::from_surface(&path, false, surface);
        let opts = SandboxQueryOptions::new().cancellation(token.clone());
        let (result, ()) = tokio::join!(
            sandbox.query("SELECT 1", &SandboxBindings::None, &opts),
            async {
                entered.notified().await;
                token.cancel();
            }
        );
        assert!(matches!(
            result,
            Err(Error::Sandbox(SandboxError::Cancelled))
        ));
        assert!(matches!(
            sandbox.tables(&opts).await,
            Err(Error::Sandbox(SandboxError::Cancelled))
        ));
        let short = SandboxQueryOptions::new().timeout(Duration::from_millis(50));
        let result = timeout(
            Duration::from_secs(2),
            sandbox.query("SELECT 1", &SandboxBindings::None, &short),
        )
        .await?;
        assert!(matches!(
            result,
            Err(Error::Sandbox(SandboxError::Timeout(_)))
        ));
        Ok(())
    }

    struct WorkerClosed(Arc<Notify>);

    impl Drop for WorkerClosed {
        fn drop(&mut self) {
            self.0.notify_one();
        }
    }

    #[tokio::test]
    async fn resource_refusal_waits_for_the_worker_to_close() -> anyhow::Result<()> {
        let (_dir, path) = fixture().await?;
        let finished = Arc::new(AtomicUsize::new(0));
        let marker = finished.clone();
        let surface = QuerySurface::new().with_prepare_hook(move |conn, _, work| {
            let marker = marker.clone();
            Box::pin(async move {
                let held = marker.clone();
                conn.register_function("held", 0, FunctionFlags::default(), move |_| {
                    let _keep_alive = &held;
                    Ok(Value::Null { type_info: None })
                })
                .await?;
                let refusal = work.charge_input(u64::MAX);
                yield_now().await;
                marker.store(1, Ordering::Release);
                refusal
            })
        });
        let sandbox = ReadOnlySandbox::from_surface(&path, false, surface);
        let result = sandbox
            .query(
                "SELECT 1",
                &SandboxBindings::None,
                &SandboxQueryOptions::new(),
            )
            .await;
        assert!(matches!(
            result,
            Err(Error::Sandbox(SandboxError::Work(WorkResource::InputBytes)))
        ));
        assert_eq!(finished.load(Ordering::Acquire), 1);
        drop(sandbox);
        assert_eq!(Arc::strong_count(&finished), 1);
        Ok(())
    }

    #[tokio::test]
    async fn cancelling_or_dropping_a_waiter_releases_a_running_worker() -> anyhow::Result<()> {
        let (_dir, path) = fixture().await?;
        for drop_waiter in [false, true] {
            let token = SandboxCancellation::new();
            let opts = SandboxQueryOptions::new()
                .cancellation(token.clone())
                .timeout(Duration::from_secs(60));
            let started = Arc::new(Notify::new());
            let closed = Arc::new(Notify::new());
            let report_start = started.clone();
            let report_close = closed.clone();
            let surface = QuerySurface::new().with_prepare_hook(move |conn, _, _work| {
                let signal = report_start.clone();
                let closed = WorkerClosed(report_close.clone());
                Box::pin(async move {
                    conn.register_function("started", 0, FunctionFlags::default(), move |_| {
                        let _keep_alive = &closed;
                        signal.notify_one();
                        Ok(Value::Null { type_info: None })
                    }).await?;
                    query("WITH RECURSIVE r(n) AS (SELECT started() UNION ALL SELECT n FROM r) SELECT count(*) FROM r")
                        .execute(&*conn).await?;
                    Ok(())
                })
            });
            let sandbox = ReadOnlySandbox::from_surface(&path, false, surface);
            let task = tokio::spawn(async move {
                sandbox
                    .query("SELECT 1", &SandboxBindings::None, &opts)
                    .await
            });
            timeout(Duration::from_secs(3), started.notified()).await?;
            if drop_waiter {
                task.abort();
                assert!(task.await.unwrap_err().is_cancelled());
                assert!(!token.is_cancelled());
            } else {
                token.cancel();
                assert!(matches!(
                    task.await?,
                    Err(Error::Sandbox(SandboxError::Cancelled))
                ));
            }
            timeout(Duration::from_secs(3), closed.notified()).await?;
        }
        Ok(())
    }

    #[tokio::test]
    async fn hooks_and_scalars_share_reservations_before_copying() -> anyhow::Result<()> {
        let (_dir, path) = fixture().await?;
        let calls = Arc::new(AtomicUsize::new(0));
        let count = calls.clone();
        let surface = QuerySurface::new()
            .with_prepare_hook(|_, _, work| {
                Box::pin(async move {
                    work.charge_input(1)?;
                    work.cache(b"hook", b"ready")
                })
            })
            .with_scalar_function("echo", 1, FunctionFlags::default(), move |args, work| {
                count.fetch_add(1, Ordering::SeqCst);
                let ready = work.cached(b"hook")?.expect("hook cache");
                assert_eq!(ready.as_ref(), b"ready");
                assert_eq!(work.counters().input_bytes, 5);
                assert!(work.counters().memory_bytes >= 4);
                Ok(args[0].clone())
            });
        let sandbox = ReadOnlySandbox::from_surface(&path, false, surface);
        let sql = "SELECT echo(x'01020304')";
        let limits = SandboxWorkLimits {
            input_bytes: 5,
            output_bytes: 4,
            ..SandboxWorkLimits::default()
        };
        for (lower, resource, expected) in [
            (
                SandboxWorkLimits {
                    input_bytes: 4,
                    ..limits
                },
                WorkResource::InputBytes,
                0,
            ),
            (
                SandboxWorkLimits {
                    memory_bytes: 3,
                    ..limits
                },
                WorkResource::MemoryBytes,
                0,
            ),
            (
                SandboxWorkLimits {
                    output_bytes: 3,
                    ..limits
                },
                WorkResource::OutputBytes,
                1,
            ),
        ] {
            let opts = SandboxQueryOptions::new().work_limits(lower);
            let result = sandbox.query(sql, &SandboxBindings::None, &opts).await;
            assert!(
                matches!(&result, Err(Error::Sandbox(SandboxError::Work(kind))) if *kind == resource),
                "{result:?}"
            );
            assert_eq!(calls.load(Ordering::SeqCst), expected);
        }
        let opts = SandboxQueryOptions::new().work_limits(limits);
        let rows = sandbox
            .query(sql, &SandboxBindings::None, &opts)
            .await?
            .rows;
        assert_eq!(rows[0][0].blob()?, &[1, 2, 3, 4]);
        assert_eq!(calls.load(Ordering::SeqCst), 2);
        Ok(())
    }

    #[tokio::test]
    async fn cancellation_inside_a_scalar_cannot_deliver_a_row() -> anyhow::Result<()> {
        let (_dir, path) = fixture().await?;
        let token = SandboxCancellation::new();
        let opts = SandboxQueryOptions::new().cancellation(token.clone());
        let surface = QuerySurface::builder()
            .table("items")
            .all_columns()
            .public_function(
                "cancel_read",
                0,
                FunctionFlags::default(),
                move |_, work| {
                    work.check()?;
                    token.cancel();
                    Ok(Value::Integer {
                        value: 7,
                        type_info: None,
                    })
                },
            )
            .build()?;
        let sandbox = ReadOnlySandbox::from_surface(&path, false, surface);
        let result = sandbox
            .query("SELECT cancel_read()", &SandboxBindings::None, &opts)
            .await;
        assert!(
            matches!(result, Err(Error::Sandbox(SandboxError::Cancelled))),
            "{result:?}"
        );
        Ok(())
    }
}
