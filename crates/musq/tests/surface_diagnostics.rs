//! Only trusted hosts receive detailed validation errors.

#[cfg(test)]
mod tests {
    use musq::{
        Database, DatabaseOptions, FunctionMetadata, Musq, QuerySurface, ReadOnlySandbox,
        SandboxBindings, SandboxQueryOptions, query,
    };

    #[tokio::test]
    async fn trusted_validation_locates_the_failing_declaration() -> anyhow::Result<()> {
        let dir = tempfile::tempdir()?;
        let path = dir.path().join("test.db");
        let pool = Musq::new().create_if_missing(true).open(&path).await?;
        query("CREATE TABLE node(private_name TEXT);")
            .execute(&pool)
            .await?;
        let opts = SandboxQueryOptions::new();
        let build = |sql| QuerySurface::builder().public_views(sql).build();
        let surface = build(
            "-- A public view\nCREATE TEMP VIEW visible AS SELECT 1;\n    CREATE TEMP VIEW other AS SELECT private_name FROM main.node",
        )?;
        let sandbox = ReadOnlySandbox::from_surface(&path, false, surface.select(&["visible"])?);
        let error = sandbox.validate(&opts).await.unwrap_err();
        assert_eq!(error.declaration.as_deref(), Some("other"));
        assert_eq!(error.dependency.as_deref(), Some("node"));
        assert_eq!((error.line, error.column), (Some(3), Some(5)));
        let cause = sandbox
            .query("SELECT * FROM visible", &SandboxBindings::None, &opts)
            .await
            .unwrap_err();
        assert!(!cause.to_string().contains("node"));
        assert!(!cause.to_string().contains("other"));
        let invalid = build("CREATE TEMP VIEW broken AS SELECT missing_column FROM main.node")?;
        let sandbox = ReadOnlySandbox::from_surface(&path, false, invalid);
        let error = sandbox.validate(&opts).await.unwrap_err();
        assert_eq!(error.declaration.as_deref(), Some("broken"));
        assert!(error.message.contains("missing_column"), "{error}");
        assert!(
            !sandbox
                .read_session(&opts)
                .await
                .err()
                .expect("invalid")
                .to_string()
                .contains("missing_column")
        );
        pool.close().await;
        let db = Database::open(&path, DatabaseOptions::new()).await?;
        let valid = QuerySurface::builder()
            .private_views("CREATE TEMP VIEW helper AS SELECT private_name FROM main.node")
            .public_views("CREATE TEMP VIEW visible AS SELECT private_name FROM helper")
            .build()?;
        valid.validate(&db).await?;
        Ok(())
    }

    #[tokio::test]
    async fn hidden_metadata_is_validated_with_exact_locations() -> anyhow::Result<()> {
        let dir = tempfile::tempdir()?;
        let path = dir.path().join("test.db");
        let db = Database::open(&path, DatabaseOptions::new()).await?;
        let base = QuerySurface::builder()
            .public_views("CREATE TEMP VIEW orders AS SELECT 1 AS id;")
            .build()?;
        let lines = QuerySurface::builder()
            .public_views("-- One line.\n-- @join id -> orders.absent\nCREATE TEMP VIEW lines AS SELECT 1 AS id;")
            .build()?;
        let combined = QuerySurface::union([&base, &lines])?.select(&["orders"])?;
        let error = combined.validate(&db).await.unwrap_err();
        assert_eq!(error.declaration.as_deref(), Some("lines"));
        assert_eq!(error.dependency.as_deref(), Some("orders.absent"));
        assert_eq!(error.line, Some(2));
        assert!(error.column.is_some());
        assert!(error.message.contains("@join"));
        let bad = base.describe_column("orders", "stale", "old column")?;
        let error = bad.validate(&db).await.unwrap_err();
        assert_eq!(error.declaration.as_deref(), Some("orders"));
        assert_eq!(error.dependency.as_deref(), Some("stale"));
        Ok(())
    }

    #[tokio::test]
    async fn schema_upgrade_requires_a_matching_public_interface() -> anyhow::Result<()> {
        let dir = tempfile::tempdir()?;
        let path = dir.path().join("test.db");
        let pool = Musq::new().create_if_missing(true).open(&path).await?;
        query("CREATE TABLE storage(legacy TEXT);")
            .execute(&pool)
            .await?;
        let opts = SandboxQueryOptions::new();
        let build = |name| {
            let definition = QuerySurface::builder()
                .private_views(format!(
                    "CREATE TEMP VIEW helper AS SELECT {name} AS body FROM main.storage"
                ))
                .public_views(
                    "-- Visible notes.\nCREATE TEMP VIEW notes AS SELECT body FROM helper;",
                )
                .build()?;
            Ok::<_, musq::Error>(ReadOnlySandbox::from_surface(&path, false, definition))
        };
        let old = build("legacy")?;
        old.validate(&opts).await?;
        let before = old.read_session(&opts).await?.inventory().await?;
        assert_eq!(before.relations[0].columns[0].name, "body");
        assert!(before.schema_sql().contains("Visible notes."));
        assert!(!before.schema_sql().contains("legacy"));
        query("ALTER TABLE storage RENAME COLUMN legacy TO contents;")
            .execute(&pool)
            .await?;
        let error = old.validate(&opts).await.unwrap_err();
        assert!(error.message.contains("legacy"));
        assert!(old.tables(&opts).await.is_err());
        let updated = build("contents")?;
        updated.validate(&opts).await?;
        let after = updated.read_session(&opts).await?.inventory().await?;
        assert_eq!(before.schema_sql(), after.schema_sql());
        let bad = updated
            .surface()
            .clone()
            .describe_function("absent", FunctionMetadata::default())?;
        let error = ReadOnlySandbox::from_surface(&path, false, bad)
            .validate(&opts)
            .await
            .unwrap_err();
        assert_eq!(error.declaration.as_deref(), Some("absent"));
        Ok(())
    }
}
