//! Apply one SQLite policy before discovery and on both query passes.

#[cfg(test)]
mod tests {
    use musq::{
        Musq, QuerySurface, ReadOnlySandbox, SandboxBindings, SandboxLimits, SandboxQueryOptions,
        query,
    };

    #[cfg(feature = "vec")]
    #[tokio::test]
    async fn opening_a_driver_connection_does_not_install_vec_in_the_sandbox() -> anyhow::Result<()>
    {
        let dir = tempfile::tempdir()?;
        let path = dir.path().join("extensions.db");
        let pool = Musq::new().create_if_missing(true).open(&path).await?;
        query("SELECT vec_version()").fetch_one(&pool).await?;
        let surface = QuerySurface::new().with_allowed_function("vec_version");
        let sandbox = ReadOnlySandbox::from_surface(&path, false, surface);
        let result = sandbox
            .query(
                "SELECT vec_version()",
                &SandboxBindings::None,
                &SandboxQueryOptions::new(),
            )
            .await;
        assert!(result.is_err(), "vec leaked into the sandbox: {result:?}");
        pool.close().await;
        Ok(())
    }

    #[tokio::test]
    async fn discovery_and_queries_prepare_temp_views_with_builtin_json() -> anyhow::Result<()> {
        let dir = tempfile::tempdir()?;
        let path = dir.path().join("views.db");
        let pool = Musq::new().create_if_missing(true).open(&path).await?;
        query("CREATE VIEW stored AS SELECT 99 AS value")
            .execute(&pool)
            .await?;
        pool.close().await;
        let surface = QuerySurface::new()
            .with_temp_view("CREATE TEMP VIEW exposed AS SELECT value FROM json_each('[11,12]')")
            .with_allowed_view("exposed");
        let sandbox = ReadOnlySandbox::from_surface(&path, false, surface)
            .limits(SandboxLimits::ordinary_file());
        assert_eq!(sandbox.tables(&SandboxQueryOptions::new()).await?.len(), 1);
        assert_eq!(
            sandbox
                .schema("exposed", &SandboxQueryOptions::new())
                .await?
                .columns
                .len(),
            1
        );
        let result = sandbox
            .query(
                "SELECT value FROM exposed ORDER BY value",
                &SandboxBindings::None,
                &SandboxQueryOptions::new(),
            )
            .await?;
        assert_eq!(result.rows.len(), 2);
        assert_eq!(result.rows[0][0].int64()?, 11);
        Ok(())
    }

    #[tokio::test]
    async fn schema_cap_applies_before_discovery_and_prepare() -> anyhow::Result<()> {
        let dir = tempfile::tempdir()?;
        let path = dir.path().join("schema.db");
        let pool = Musq::new().create_if_missing(true).open(&path).await?;
        query("CREATE TABLE entries (n INTEGER UNIQUE);")
            .execute(&pool)
            .await?;
        pool.close().await;
        let surface = QuerySurface::new()
            .with_temp_view("CREATE TEMP VIEW exposed AS SELECT n FROM main.entries")
            .with_allowed_view("exposed");
        // Catalog table, entries table and implicit unique index.
        let limits = SandboxLimits {
            schema_objects: 3,
            ..SandboxLimits::ordinary_file()
        };
        let sandbox = ReadOnlySandbox::from_surface(&path, false, surface).limits(limits);
        let sql = "SELECT n FROM exposed";
        let opts = SandboxQueryOptions::new();
        sandbox.tables(&SandboxQueryOptions::new()).await?;
        sandbox
            .schema("exposed", &SandboxQueryOptions::new())
            .await?;
        sandbox.query(sql, &SandboxBindings::None, &opts).await?;
        let lower = SandboxLimits {
            schema_objects: 2,
            ..limits
        };
        let restricted = sandbox.limits(lower);
        assert!(
            restricted
                .tables(&SandboxQueryOptions::new())
                .await
                .is_err()
        );
        assert!(
            restricted
                .schema("exposed", &SandboxQueryOptions::new())
                .await
                .is_err()
        );
        assert!(
            restricted
                .query(sql, &SandboxBindings::None, &opts)
                .await
                .is_err()
        );
        Ok(())
    }

    #[tokio::test]
    async fn caller_caps_bound_ctes_patterns_and_function_arguments() -> anyhow::Result<()> {
        let dir = tempfile::tempdir()?;
        let path = dir.path().join("prepare.db");
        let pool = Musq::new().create_if_missing(true).open(&path).await?;
        pool.close().await;
        let sandbox = ReadOnlySandbox::from_surface(&path, false, QuerySurface::new());
        let opts = SandboxQueryOptions::new();
        let limits = SandboxLimits {
            ctes: 2,
            like_pattern_bytes: 2,
            function_args: 2,
            ..SandboxLimits::ordinary_file()
        };
        for (sql, lower) in [
            (
                "WITH x AS (SELECT 1) SELECT * FROM x",
                SandboxLimits { ctes: 1, ..limits },
            ),
            (
                "SELECT 'test' LIKE 't%'",
                SandboxLimits {
                    like_pattern_bytes: 1,
                    ..limits
                },
            ),
            (
                "SELECT coalesce(NULL,1)",
                SandboxLimits {
                    function_args: 1,
                    ..limits
                },
            ),
        ] {
            sandbox
                .clone()
                .limits(limits)
                .query(sql, &SandboxBindings::None, &opts)
                .await?;
            assert!(
                sandbox
                    .clone()
                    .limits(lower)
                    .query(sql, &SandboxBindings::None, &opts)
                    .await
                    .is_err(),
                "{sql}"
            );
        }
        let over = vec!["SELECT 1"; 17].join(" UNION ALL ");
        let raised = opts.clone().limit_compound_select(17);
        assert!(
            sandbox
                .query(&over, &SandboxBindings::None, &raised)
                .await
                .is_err()
        );
        assert!(
            sandbox
                .query(
                    "SELECT 1",
                    &SandboxBindings::None,
                    &opts.limit_expr_depth(0)
                )
                .await
                .is_err()
        );
        Ok(())
    }

    #[tokio::test]
    async fn sql_length_bounds_the_input_before_the_connection_opens() -> anyhow::Result<()> {
        let dir = tempfile::tempdir()?;
        let sandbox =
            ReadOnlySandbox::from_surface(dir.path().join("absent.db"), false, QuerySurface::new());
        let options = SandboxQueryOptions::new().limit_sql_length(7);
        let err = sandbox
            .query("SELECT 1", &SandboxBindings::None, &options)
            .await
            .unwrap_err();
        assert!(
            err.to_string()
                .contains("SQL exceeds the sandbox byte limit"),
            "{err}"
        );
        Ok(())
    }
}
