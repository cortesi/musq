//! Public facts are bound to the pinned selection, including reverse joins.
#[cfg(test)]
mod tests {
    use musq::{
        FunctionMetadata, JoinCardinality, Musq, QuerySurface, ReadOnlySandbox,
        SandboxQueryOptions, query,
    };

    const VIEWS: &str = "
-- Public orders
-- @key id
-- @join id -> orders.id
CREATE TEMP VIEW orders AS SELECT CAST(1 AS INTEGER) AS id;
-- Order lines
-- @join order_id -> orders.id -- A line belongs to an order.
CREATE TEMP VIEW lines AS SELECT CAST(1 AS INTEGER) AS order_id, -- Order.
    'private text' AS label -- Display.
;";

    #[tokio::test]
    async fn inventory_projects_keys_and_joins() -> anyhow::Result<()> {
        let dir = tempfile::tempdir()?;
        let path = dir.path().join("docs.db");
        let pool = Musq::new().create_if_missing(true).open(&path).await?;
        query("CREATE TABLE private(id INTEGER)")
            .execute(&pool)
            .await?;
        let surface = QuerySurface::builder()
            .public_views(VIEWS)
            .build()?
            .describe_function(
                "length",
                FunctionMetadata {
                    signature: Some("length(text)".into()),
                    ..Default::default()
                },
            )?;
        let options = SandboxQueryOptions::new();
        let sandbox = ReadOnlySandbox::from_surface(&path, false, surface.clone());
        let session = sandbox.read_session(&options).await?;
        let inventory = session.inventory().await?;
        assert_eq!(inventory.relations.len(), 2);
        let lines = &inventory.relations[0];
        assert_eq!(lines.description.as_deref(), Some("Order lines"));
        assert_eq!(lines.columns[0].description.as_deref(), Some("Order."));
        assert_eq!(lines.columns[1].description.as_deref(), Some("Display."));
        assert_eq!(lines.joins[0].cardinality, Some(JoinCardinality::ManyToOne));
        let orders = &inventory.relations[1];
        assert_eq!(orders.unique_keys, [["id"]]);
        assert_eq!(orders.joins.len(), 2);
        assert!(orders.joins.iter().any(|j| j.relation=="lines" && j.cardinality==Some(JoinCardinality::OneToMany)));
        assert!(
            inventory
                .functions
                .iter()
                .any(|f| f.metadata.signature.as_deref() == Some("length(text)"))
        );
        let sql = inventory.schema_sql();
        assert!(!sql.contains("private"));
        assert!(sql.contains("Order lines") && sql.contains("A line belongs to an order."));
        session.close().await?;
        let narrowed = ReadOnlySandbox::from_surface(&path, false, surface.select(&["lines"])?);
        assert!(narrowed.schema("lines", &options).await?.joins.is_empty());
        pool.close().await;
        Ok(())
    }

    #[test]
    fn conflicts_across_origins_are_errors() -> anyhow::Result<()> {
        let mut surface = QuerySurface::builder().public_views(VIEWS).build()?;
        assert!(surface.clone().describe_view("LINES", "Another").is_err());
        assert!(surface.clone().describe_key("ORDERS", &["id"]).is_err());
        let other = QuerySurface::new().describe_view("lines", "Again")?;
        assert!(surface.merge(&other).is_err());
        Ok(())
    }

    #[tokio::test]
    async fn infer_bounds_only_for_compatible_joins() -> anyhow::Result<()> {
        for (ty, bound) in [
            ("TEXT", Some(JoinCardinality::ManyToOne)),
            ("INTEGER", None),
            ("TEXT COLLATE NOCASE", None),
        ] {
            let dir = tempfile::tempdir()?;
            let path = dir.path().join("facts.db");
            let pool = Musq::new().create_if_missing(true).open(&path).await?;
            query(&format!(
                "CREATE TABLE parent(id TEXT PRIMARY KEY);
                CREATE TABLE child(pid {ty} REFERENCES parent(id));"
            ))
            .execute(&pool)
            .await?;
            let options = SandboxQueryOptions::new();
            let sandbox = ReadOnlySandbox::for_file(&path, false, None, &options).await?;
            let session = sandbox.read_session(&options).await?;
            let inventory = session.inventory().await?;
            let forward = &inventory.relations[0].joins[0];
            let reverse = &inventory.relations[1].joins[0];
            assert_eq!(forward.cardinality, bound);
            assert_eq!(
                reverse.cardinality,
                bound.map(|_| JoinCardinality::OneToMany)
            );
            assert_eq!(reverse.relation, "child");
            assert_eq!(reverse.columns, [("id".to_owned(), "pid".to_owned())]);
            session.close().await?;
            pool.close().await;
        }
        Ok(())
    }

    #[tokio::test]
    async fn bind_documentation_after_sqlite_resolves_names() -> anyhow::Result<()> {
        let dir = tempfile::tempdir()?;
        let path = dir.path().join("metadata.db");
        let pool = Musq::new().create_if_missing(true).open(&path).await?;
        query("CREATE TABLE storage(value TEXT)")
            .execute(&pool)
            .await?;
        let options = SandboxQueryOptions::new();
        for sql in [
            VIEWS.replace("@key id", "@key missing"),
            VIEWS.replace("order_id -> orders.id", "order_id -> missing.id"),
            VIEWS.replace("order_id -> orders.id", "order_id -> orders.missing"),
            VIEWS.replace("order_id -> orders.id", "missing -> orders.id"),
        ] {
            let surface = QuerySurface::builder().public_views(sql).build()?;
            let sandbox = ReadOnlySandbox::from_surface(&path, false, surface);
            assert!(sandbox.selection(&options).await.is_err());
        }
        let conflict = QuerySurface::builder()
            .public_views(VIEWS)
            .build()?
            .describe_column("lines", "LABEL", "Duplicate")?;
        let sandbox = ReadOnlySandbox::from_surface(&path, false, conflict);
        assert!(sandbox.selection(&options).await.is_err());
        pool.close().await;
        Ok(())
    }
}
