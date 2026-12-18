//! Worker-side bounds, exact lookahead, cardinality and fleet ordering.

#[cfg(test)]
mod tests {
    use std::{
        path::Path,
        sync::atomic::{AtomicBool, Ordering},
    };

    #[cfg(feature = "json")]
    use musq::json;
    use musq::{
        BorrowedValue, CardinalityError, Error, FunctionFlags, Musq, QueryCompletion, QueryPart,
        QuerySurface, ReadOnlySandbox, SandboxBindings, SandboxCancellation, SandboxError,
        SandboxQueryOptions, SandboxRejection, SandboxWorkLimits, Value, WorkResource, fleet_query,
        json_query_cost, query,
    };

    async fn sample(path: &Path, ddl: &str) -> anyhow::Result<()> {
        let pool = Musq::new().create_if_missing(true).open(path).await?;
        query(ddl).execute(&pool).await?;
        pool.close().await;
        Ok(())
    }

    async fn fixture() -> anyhow::Result<(tempfile::TempDir, ReadOnlySandbox)> {
        let dir = tempfile::tempdir()?;
        let path = dir.path().join("bounds.db");
        sample(&path, "CREATE TABLE data(x)").await?;
        Ok((
            dir,
            ReadOnlySandbox::from_surface(&path, false, QuerySurface::new()),
        ))
    }

    #[tokio::test]
    async fn raw_explanations_are_rejected() -> anyhow::Result<()> {
        let (_dir, sandbox) = fixture().await?;
        for sql in [
            "EXPLAIN SELECT 1",
            "/* comment */ explain QUERY PLAN SELECT 1",
        ] {
            let args = &SandboxBindings::None;
            let options = &SandboxQueryOptions::new();
            for result in [
                sandbox.query(sql, args, options).await,
                sandbox.explain(sql, args, options).await,
            ] {
                assert!(matches!(
                    result,
                    Err(Error::Sandbox(SandboxError::Rejected(
                        SandboxRejection::Explain
                    )))
                ));
            }
        }
        Ok(())
    }

    #[tokio::test]
    async fn explain_filters_details_before_cost_and_restores_query_shape() -> anyhow::Result<()> {
        let dir = tempfile::tempdir()?;
        let path = dir.path().join("plan.db");
        sample(
            &path,
            "CREATE TABLE private_data(private_key INTEGER);
                       CREATE INDEX private_index ON private_data(private_key);
                       INSERT INTO private_data VALUES (7)",
        )
        .await?;
        let first = AtomicBool::new(true);
        let surface = QuerySurface::new()
            .with_temp_view(
                "CREATE TEMP VIEW permitted AS SELECT private_key AS id FROM main.private_data",
            )
            .with_allowed_view("permitted")
            .with_prepare_hook(move |_, hint, _| {
                if first.swap(false, Ordering::Relaxed) {
                    assert!(hint.is_empty());
                }
                Box::pin(async { Ok(()) })
            });
        let sandbox = ReadOnlySandbox::from_surface(&path, false, surface);
        let options = SandboxQueryOptions::new().cost(|part| {
            if let QueryPart::Cell {
                value: BorrowedValue::Text(text),
                ..
            } = part
            {
                assert_eq!(text, "SEARCH");
            }
            json_query_cost(part)
        });
        let sql = "SELECT id FROM permitted WHERE id = ?";
        let args = SandboxBindings::Positional(vec![Value::Integer {
            value: 7,
            type_info: None,
        }]);
        let result = sandbox.explain(sql, &args, &options).await?;
        assert_eq!(result.columns, ["id", "parent", "notused", "detail"]);
        assert_eq!(result.rows[0][3].text()?, "SEARCH");
        assert!(result.stats.vm_steps > 0);
        let ordinary = sandbox.query(sql, &args, &options).await?;
        assert_eq!(ordinary.columns, ["id"]);
        assert_eq!(ordinary.rows[0][0].int64()?, 7);
        let none = &SandboxBindings::None;
        assert!(matches!(
            sandbox.explain(sql, none, &options).await,
            Err(Error::Sandbox(SandboxError::Binding(_)))
        ));
        let private = sandbox
            .explain("SELECT private_key FROM private_data", none, &options)
            .await
            .unwrap_err();
        assert!(!format!("{private:?}").contains("private_"));
        let invalid = "  SELECT 'é', FROM permitted";
        let err = sandbox.explain(invalid, none, &options).await.unwrap_err();
        assert!(
            matches!(err, Error::Sandbox(SandboxError::Sqlite(failure)) if failure.offset == invalid.find("FROM"))
        );
        let truncated = sandbox
            .explain(sql, &args, &options.clone().max_rows(0))
            .await?;
        assert_eq!(truncated.completion, QueryCompletion::RowLimit);
        assert!(truncated.rows.is_empty());
        Ok(())
    }

    #[tokio::test]
    async fn fleet_stats_count_each_lookahead_step_once() -> anyhow::Result<()> {
        let dir = tempfile::tempdir()?;
        let path = dir.path().join("stats.db");
        sample(
            &path,
            "CREATE TABLE sample(id); INSERT INTO sample VALUES (1),(2),(3)",
        )
        .await?;
        let surface = QuerySurface::builder()
            .table("sample")
            .all_columns()
            .build()?;
        let sql = "SELECT id FROM sample";
        let args = &SandboxBindings::None;
        let options = SandboxQueryOptions::new();
        let first =
            fleet_query(&[&path], &surface, sql, args, &options.clone().max_rows(0)).await?;
        let second =
            fleet_query(&[&path], &surface, sql, args, &options.clone().max_rows(1)).await?;
        assert_eq!(second.stats.fullscan_steps, first.stats.fullscan_steps + 1);
        assert!(second.stats.vm_steps > first.stats.vm_steps);
        let all = fleet_query(&[&path], &surface, sql, args, &options).await?;
        let both = fleet_query(&[&path, &path], &surface, sql, args, &options.max_rows(4)).await?;
        assert_eq!(
            both.stats.fullscan_steps,
            all.stats.fullscan_steps + second.stats.fullscan_steps
        );
        assert_eq!(
            both.stats.vm_steps,
            all.stats.vm_steps + second.stats.vm_steps
        );
        Ok(())
    }

    #[tokio::test]
    async fn row_and_byte_caps_distinguish_exact_fits_from_omitted_rows() -> anyhow::Result<()> {
        let (_dir, sandbox) = fixture().await?;
        let args = &SandboxBindings::None;
        let options = SandboxQueryOptions::new();
        let sql = "SELECT 1 AS v UNION ALL SELECT 2";
        let exact = sandbox.query(sql, args, &options).await?.estimated_bytes;
        for (rows, bytes, expected, count) in [
            (2, exact, QueryCompletion::Complete, 2),
            (1, exact, QueryCompletion::RowLimit, 1),
            (2, exact - 1, QueryCompletion::ByteLimit, 1),
            (0, exact, QueryCompletion::RowLimit, 0),
        ] {
            let result = sandbox
                .query(sql, args, &options.clone().max_rows(rows).max_bytes(bytes))
                .await?;
            assert_eq!(result.completion, expected);
            assert_eq!(result.rows.len(), count);
            assert_eq!(result.limits.max_bytes, bytes);
            assert_eq!(result.limits.max_rows, rows);
            assert!(result.estimated_bytes <= bytes);
        }
        let capped = options.clone().max_rows(1);
        let result = sandbox
            .query(
                "SELECT 1 UNION ALL SELECT CAST(x'FF' AS TEXT) LIMIT 1",
                args,
                &capped,
            )
            .await?;
        assert_eq!(result.completion, QueryCompletion::Complete);
        // Lookahead does not decode the omitted invalid text.
        let result = sandbox
            .query(
                "SELECT 1 UNION ALL SELECT CAST(x'FF' AS TEXT)",
                args,
                &capped,
            )
            .await?;
        assert_eq!(result.completion, QueryCompletion::RowLimit);
        let error = sandbox
            .query(
                "SELECT 1 UNION ALL SELECT abs(-9223372036854775808)",
                args,
                &capped,
            )
            .await;
        assert!(error.is_err());
        let too_small = options.max_bytes(1);
        let error = sandbox
            .query("SELECT 1 AS v WHERE 0", args, &too_small)
            .await;
        assert!(matches!(
            error,
            Err(Error::Sandbox(SandboxError::OutputTooLarge { .. }))
        ));
        Ok(())
    }

    #[tokio::test]
    async fn cardinality_checks_precede_a_missing_row_or_a_second_copy() -> anyhow::Result<()> {
        let (_dir, sandbox) = fixture().await?;
        let args = &SandboxBindings::None;
        let options = SandboxQueryOptions::new().max_bytes(512);
        let scalar = options.clone().single_column(true);
        let objects = options.clone().unique_names(true);
        let duplicate = "SELECT 1 AS x, 2 AS x WHERE 0";
        let array = sandbox.query(duplicate, args, &options).await?;
        assert_eq!(array.columns, ["x", "x"]);
        assert!(matches!(
            sandbox.query(duplicate, args, &objects).await,
            Err(Error::Sandbox(SandboxError::Cardinality(
                CardinalityError::DuplicateName
            )))
        ));
        assert!(matches!(
            sandbox.query_one(duplicate, args, &objects).await,
            Err(Error::Sandbox(SandboxError::Cardinality(
                CardinalityError::DuplicateName
            )))
        ));
        assert!(matches!(
            sandbox.query_one(duplicate, args, &scalar).await,
            Err(Error::Sandbox(SandboxError::Cardinality(
                CardinalityError::ColumnCount { actual: 2 }
            )))
        ));
        assert!(
            sandbox
                .query_one("SELECT NULL WHERE 0", args, &scalar)
                .await?
                .is_none()
        );
        let null = sandbox
            .query_one("SELECT NULL AS value", args, &scalar)
            .await?
            .expect("one row");
        assert_eq!(null.columns, ["value"]);
        assert!(matches!(null.values.as_slice(), [Value::Null { .. }]));
        assert!(matches!(
            sandbox
                .query_one(
                    "SELECT 1 UNION ALL SELECT printf('%4096s','x')",
                    args,
                    &scalar
                )
                .await,
            Err(Error::Sandbox(SandboxError::Cardinality(
                CardinalityError::TooManyRows
            )))
        ));
        assert!(
            sandbox
                .query_one(
                    "SELECT 1 UNION ALL SELECT abs(-9223372036854775808)",
                    args,
                    &scalar
                )
                .await
                .is_err()
        );
        Ok(())
    }

    #[tokio::test]
    async fn lookahead_cancellation_discards_the_first_row() -> anyhow::Result<()> {
        let (_dir, reader) = fixture().await?;
        let token = SandboxCancellation::new();
        let cancel = token.clone();
        let surface = QuerySurface::new().with_scalar_function(
            "stop",
            0,
            FunctionFlags::default(),
            move |_, _| {
                cancel.cancel();
                Ok(Value::Null { type_info: None })
            },
        );
        let sandbox = ReadOnlySandbox::from_surface(reader.path(), false, surface);
        let opts = SandboxQueryOptions::new().max_rows(1).cancellation(token);
        let result = sandbox
            .query(
                "SELECT 1 UNION ALL SELECT stop()",
                &SandboxBindings::None,
                &opts,
            )
            .await;
        assert!(matches!(
            result,
            Err(Error::Sandbox(SandboxError::Cancelled))
        ));
        Ok(())
    }

    #[tokio::test]
    async fn compact_cost_cannot_bypass_native_memory() -> anyhow::Result<()> {
        let (_dir, sandbox) = fixture().await?;
        let limits = SandboxWorkLimits {
            memory_bytes: 1024,
            ..SandboxWorkLimits::default()
        };
        let options = SandboxQueryOptions::new()
            .cost(|_| Some(0))
            .work_limits(limits);
        let result = sandbox
            .query(
                "SELECT printf('%4096s','x')",
                &SandboxBindings::None,
                &options,
            )
            .await;
        assert!(matches!(
            result,
            Err(Error::Sandbox(SandboxError::Work(
                WorkResource::MemoryBytes
            )))
        ));
        let options = SandboxQueryOptions::new().cost(|_| Some(usize::MAX));
        let overflow = sandbox
            .query("SELECT 1", &SandboxBindings::None, &options)
            .await;
        assert!(matches!(
            overflow,
            Err(Error::Sandbox(SandboxError::OutputTooLarge { .. }))
        ));
        Ok(())
    }

    #[tokio::test]
    async fn later_native_memory_failure_discards_the_prefix() -> anyhow::Result<()> {
        let (_dir, sandbox) = fixture().await?;
        let options = SandboxQueryOptions::new()
            .cost(|_| Some(0))
            .work_limits(SandboxWorkLimits {
                memory_bytes: 1024,
                ..SandboxWorkLimits::default()
            });
        let args = &SandboxBindings::None;
        let sql = "SELECT printf('%600s','x') AS payload";
        let one = sandbox.query(sql, args, &options).await?;
        assert_eq!(one.rows.len(), 1);
        assert_eq!(one.estimated_bytes, 0);
        let result = sandbox
            .query(&format!("{sql} UNION ALL {sql}"), args, &options)
            .await;
        assert!(matches!(
            result,
            Err(Error::Sandbox(SandboxError::Work(
                WorkResource::MemoryBytes
            )))
        ));
        Ok(())
    }

    #[cfg(feature = "json")]
    #[tokio::test]
    async fn tagged_estimate_bounds_compact_serialization() -> anyhow::Result<()> {
        let (_dir, sandbox) = fixture().await?;
        let options = SandboxQueryOptions::new()
            .cost(json::query_cost)
            .max_bytes(65536);
        let sql = "WITH RECURSIVE r(n) AS (VALUES(1) UNION ALL SELECT n+1 FROM r WHERE n<1000)
            SELECT NULL, -9223372036854775808, 1.25, 1e999, -1e999,
                   replace(printf('%128s',''), ' ', char(34)||char(92)), x'00', x'00FF', x'00FF01' FROM r";
        let result = sandbox.query(sql, &SandboxBindings::None, &options).await?;
        assert_eq!(result.completion, QueryCompletion::ByteLimit);
        let rows = result
            .rows
            .iter()
            .map(|row| row.iter().map(json::encode).collect::<Result<Vec<_>, _>>())
            .collect::<Result<Vec<_>, _>>()?;
        let output = serde_json::json!({
            "columns": result.columns, "rows": rows, "completion": "byte_limit",
            "estimated_bytes": result.estimated_bytes, "max_bytes": result.limits.max_bytes
        });
        let actual = serde_json::to_vec(&output)?.len();
        assert!(
            actual <= result.estimated_bytes,
            "{actual} exceeds {}",
            result.estimated_bytes
        );
        assert!(result.estimated_bytes <= 65536);
        Ok(())
    }

    #[cfg(feature = "json")]
    fn object_cost(part: QueryPart<'_>) -> Option<usize> {
        let cost = json_query_cost(part)?;
        match part {
            QueryPart::Cell { name, .. } => {
                cost.checked_add(json_query_cost(QueryPart::Column(name))?)
            }
            _ => Some(cost),
        }
    }

    #[cfg(feature = "json")]
    #[tokio::test]
    async fn object_cost_charges_repeated_keys_escaping_and_binary() -> anyhow::Result<()> {
        let (_dir, sandbox) = fixture().await?;
        let options = SandboxQueryOptions::new().max_bytes(65536);
        let name = "x".repeat(60);
        let sql = format!(
            "WITH RECURSIVE r(n) AS (SELECT 1 UNION ALL SELECT n+1 FROM r WHERE n<1000)
                  SELECT n AS {name}, char(10)||char(34) AS e, x'00FF' AS b FROM r"
        );
        let args = &SandboxBindings::None;
        let arrays = sandbox.query(&sql, args, &options).await?;
        assert_eq!(arrays.rows.len(), 1000);
        assert_eq!(arrays.completion, QueryCompletion::Complete);
        let fields = |row: &[Value]| {
            let Value::Blob { value, .. } = &row[2] else {
                panic!("expected binary")
            };
            [
                serde_json::json!(row[0].int64().unwrap()),
                serde_json::json!(row[1].text().unwrap()),
                serde_json::json!(format!("{value:x}")),
            ]
        };
        let values: Vec<_> = arrays.rows.iter().map(|row| fields(row)).collect();
        assert!(serde_json::to_vec(&values)?.len() <= arrays.estimated_bytes);
        let objects = sandbox
            .query(&sql, args, &options.unique_names(true).cost(object_cost))
            .await?;
        assert_eq!(objects.completion, QueryCompletion::ByteLimit);
        let rows: Vec<_> = objects
            .rows
            .iter()
            .map(|row| {
                objects
                    .columns
                    .iter()
                    .cloned()
                    .zip(fields(row))
                    .collect::<serde_json::Map<_, _>>()
            })
            .collect();
        assert!(serde_json::to_vec(&rows)?.len() <= objects.estimated_bytes);
        assert!(objects.estimated_bytes <= 65536);
        Ok(())
    }

    #[tokio::test]
    async fn fleet_counts_are_per_file_and_metadata_and_caps_are_global() -> anyhow::Result<()> {
        let dir = tempfile::tempdir()?;
        let a = dir.path().join("a.db");
        let b = dir.path().join("b.db");
        let bad = dir.path().join("bad.db");
        for p in [&a, &b] {
            sample(
                p,
                "CREATE TABLE sample(id INTEGER); INSERT INTO sample VALUES(1)",
            )
            .await?;
        }
        sample(&bad, "CREATE TABLE sample(other INTEGER)").await?;
        let surface = QuerySurface::builder()
            .table("sample")
            .all_columns()
            .build()?;
        let sql = "SELECT count(*) FROM sample LIMIT 1";
        let args = &SandboxBindings::None;
        let options = SandboxQueryOptions::new();
        let both = fleet_query(&[&a, &b], &surface, sql, args, &options).await?;
        assert_eq!(both.rows.len(), 2);
        for (row, file) in both.rows.iter().zip(["a.db", "b.db"]) {
            assert!(row[0].text()?.ends_with(file));
            assert_eq!(row[1].int64()?, 1);
        }
        let exact = options.clone().max_bytes(both.estimated_bytes);
        assert!(exact.max_bytes < 1024);
        assert_eq!(
            fleet_query(&[&a, &b], &surface, sql, args, &exact)
                .await?
                .completion,
            QueryCompletion::Complete
        );
        let short = options.clone().max_bytes(both.estimated_bytes - 1);
        let prefix = fleet_query(&[&a, &b, &bad], &surface, sql, args, &short).await?;
        assert_eq!(prefix.completion, QueryCompletion::ByteLimit);
        assert_eq!(prefix.rows.len(), 1);
        let incompatible = fleet_query(
            &[&a, &bad],
            &surface,
            "SELECT * FROM sample WHERE 0",
            args,
            &options,
        )
        .await;
        assert!(matches!(
            incompatible,
            Err(Error::Sandbox(SandboxError::Cardinality(
                CardinalityError::IncompatibleColumns
            )))
        ));
        let label = fleet_query(
            &[&a],
            &surface,
            "SELECT 1 AS source_file",
            args,
            &options.unique_names(true),
        )
        .await;
        assert!(matches!(
            label,
            Err(Error::Sandbox(SandboxError::Cardinality(
                CardinalityError::DuplicateName
            )))
        ));
        Ok(())
    }
}
