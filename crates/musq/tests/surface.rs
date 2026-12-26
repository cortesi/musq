//! A host declares names and access privately and publishes selected views.

#[cfg(test)]
mod tests {
    use musq::{
        Musq, QuerySurface, ReadOnlySandbox, SandboxBindings, SandboxQueryOptions, Value, query,
    };

    #[test]
    fn derives_public_names_and_rejects_other_statements() -> anyhow::Result<()> {
        let surface = QuerySurface::builder()
            .private_views("CREATE TEMP VIEW helper AS SELECT 1 AS n;")
            .public_views(
                "CREATE TEMP VIEW [Orders] AS SELECT n FROM helper;
                 CREATE TEMP VIEW lines AS SELECT ';' FROM orders;",
            )
            .build()?;
        assert_eq!(surface.allowed_views, ["Orders", "lines"]);
        assert!(surface.select(&["helper"]).is_err());
        assert_eq!(surface.select(&["ORDERS"])?.allowed_views, ["Orders"]);
        for ddl in [
            "CREATE TEMP VIEW x AS SELECT 1; CREATE TEMP VIEW IF NOT EXISTS X AS SELECT 2",
            "CREATE VIEW x AS SELECT 1",
            "CREATE TEMP TABLE x(id)",
            "CREATE TEMP VIEW x AS SELECT 1; SELECT 1",
            "EXPLAIN CREATE TEMP VIEW x AS SELECT 1",
            "PRAGMA query_only = OFF",
            "CREATE TEMP VIEW IF NOT EXISTS Hidden AS SELECT 1",
            "CREATE TEMP VIEW Items AS SELECT 1",
        ] {
            assert!(
                QuerySurface::builder()
                    .table("items")
                    .all_columns()
                    .private_views("CREATE TEMP VIEW hidden AS SELECT 1")
                    .public_views(ddl)
                    .build()
                    .is_err(),
                "{ddl}"
            );
        }
        Ok(())
    }

    #[tokio::test]
    async fn only_private_helpers_may_read_storage_or_scope() -> anyhow::Result<()> {
        let dir = tempfile::tempdir()?;
        let path = dir.path().join("orders.db");
        let pool = Musq::new().create_if_missing(true).open(&path).await?;
        query(
            "CREATE TABLE orders(id INTEGER PRIMARY KEY); INSERT INTO orders VALUES (1),(2);
            CREATE VIEW unrelated AS SELECT id FROM orders;",
        )
        .execute(&pool)
        .await?;
        let build = |sql| {
            QuerySurface::builder()
            .scope("selected_id", Value::Integer {value: 1, type_info: None})
            .private_views("CREATE TEMP VIEW _orders AS SELECT id FROM main.orders WHERE id = selected_id()")
            .public_views(sql).build()
        };
        let opts = SandboxQueryOptions::new();
        for bad in [
            "CREATE TEMP VIEW orders AS SELECT id FROM main.orders",
            "CREATE TEMP VIEW orders AS SELECT selected_id()",
            "CREATE TEMP VIEW orders AS SELECT count(*) FROM main.orders",
            "CREATE TEMP VIEW orders AS SELECT * FROM _orders WHERE selected_id() > 0",
        ] {
            let sb = ReadOnlySandbox::from_surface(&path, false, build(bad)?);
            assert!(sb.selection(&opts).await.is_err(), "{bad}");
        }
        let template = build("CREATE TEMP VIEW orders AS SELECT id FROM _orders")?;
        let resolved = build(
            "CREATE TEMP VIEW orders AS SELECT id FROM _orders; CREATE TEMP VIEW extra AS SELECT 1",
        )?;
        let sb = ReadOnlySandbox::from_surface(
            &path,
            false,
            template.with_resolver(move |_, _| {
                let resolved = resolved.clone();
                Box::pin(async move { Ok(resolved) })
            }),
        );
        assert_eq!(sb.tables(&opts).await?.len(), 1);
        let visible = sb
            .query("SELECT id FROM orders", &SandboxBindings::None, &opts)
            .await?;
        assert_eq!(visible.rows.len(), 1);
        assert_eq!(visible.rows[0][0].int64()?, 1);
        for denied in [
            "SELECT * FROM main.orders",
            "SELECT * FROM _orders",
            "SELECT * FROM extra",
            "SELECT * FROM unrelated",
            "SELECT selected_id()",
        ] {
            assert!(
                sb.query(denied, &SandboxBindings::None, &opts)
                    .await
                    .is_err(),
                "{denied}"
            );
        }
        pool.close().await;
        Ok(())
    }
}
