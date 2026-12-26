//! Ordinary file discovery and selection in a pinned sandbox.

#[cfg(test)]
mod tests {
    use std::path::PathBuf;

    use musq::{
        Error, Musq, Pool, ReadOnlySandbox, SandboxBindings, SandboxCancellation, SandboxError,
        SandboxQueryOptions, SandboxWorkLimits, WorkResource, query,
    };

    async fn fixture() -> anyhow::Result<(tempfile::TempDir, PathBuf, Pool)> {
        let dir = tempfile::tempdir()?;
        let path = dir.path().join("source.db");
        let pool = Musq::new().create_if_missing(true).open(&path).await?;
        query(
            "CREATE TABLE items(id INTEGER PRIMARY KEY, n INTEGER, v AS (n+1), s AS (n*2) STORED);
               INSERT INTO items(id,n) VALUES (1,7);
               CREATE TABLE tags(item_id INTEGER);
               CREATE TABLE _musq_modules(id INTEGER);
               INSERT INTO tags VALUES(1);
               CREATE VIEW saved AS SELECT * FROM items;
               CREATE VIRTUAL TABLE docs USING fts5(body);",
        )
        .execute(&pool)
        .await?;
        Ok((dir, path, pool))
    }

    #[tokio::test]
    async fn catalog_facts_follow_the_public_projection() -> anyhow::Result<()> {
        let dir = tempfile::tempdir()?;
        let path = dir.path().join("facts.db");
        let pool = Musq::new().create_if_missing(true).open(&path).await?;
        query(
            "CREATE TABLE parent(a TEXT, b INTEGER, PRIMARY KEY(b,a)) WITHOUT ROWID;
               CREATE TABLE child(id INTEGER PRIMARY KEY, x INTEGER NOT NULL, y TEXT,
                  UNIQUE(y,x), FOREIGN KEY(x,y) REFERENCES Parent);
               CREATE UNIQUE INDEX partial_key ON child(x) WHERE y IS NOT NULL;
               CREATE UNIQUE INDEX expression_key ON child(lower(y));",
        )
        .execute(&pool)
        .await?;
        let opts = SandboxQueryOptions::new();
        let file = ReadOnlySandbox::for_file(&path, false, None, &opts).await?;
        let schema = file.schema("child", &opts).await?;
        assert_eq!(schema.kind, "table");
        assert_eq!(schema.primary_key, ["id"]);
        assert_eq!(schema.nullable, [Some(false), Some(false), Some(true)]);
        assert_eq!(schema.unique_keys, [["y", "x"]]);
        assert_eq!(
            schema.joins,
            vec![musq::SandboxJoin {
                relation: "parent".to_owned(),
                cardinality: Some(musq::JoinCardinality::OneToOne),
                description: None,
                columns: vec![
                    ("x".to_owned(), "b".to_owned()),
                    ("y".to_owned(), "a".to_owned())
                ]
            }]
        );
        let session = file.read_session(&opts).await?;
        assert_eq!(session.tables().await?, file.tables(&opts).await?);
        assert_eq!(session.schema("CHILD").await?, schema);
        session.close().await?;
        let selection = file.selection(&opts).await?;
        assert_eq!(selection.function_kind("COUNT"), "aggregate");
        assert_eq!(selection.function_kind("row_number"), "window");
        assert_eq!(selection.function_kind("length"), "scalar");
        assert_eq!(selection.function_kind("json_each"), "table_function");
        assert_eq!(selection.function_kind("sqlite_version"), "unknown");
        let narrowed =
            ReadOnlySandbox::for_file(&path, false, Some(vec!["child".into()]), &opts).await?;
        assert!(narrowed.schema("child", &opts).await?.joins.is_empty());
        let surface = musq::QuerySurface::builder()
            .table("child")
            .columns(["x", "y"])
            .table("parent")
            .columns(["a"])
            .public_views("CREATE TEMP VIEW summary AS SELECT x FROM child;")
            .build()?;
        let sandbox = ReadOnlySandbox::from_surface(&path, false, surface);
        let child = sandbox.schema("child", &opts).await?;
        assert!(child.primary_key.is_empty() && child.joins.is_empty());
        let summary = sandbox.schema("summary", &opts).await?;
        assert_eq!(summary.kind, "computed");
        assert_eq!(summary.nullable, [None]);
        assert!(
            summary.primary_key.is_empty()
                && summary.unique_keys.is_empty()
                && summary.joins.is_empty()
        );
        Ok(())
    }

    #[tokio::test]
    async fn file_discovery_and_execution_use_the_same_selection() -> anyhow::Result<()> {
        let (_dir, path, pool) = fixture().await?;
        let opts = SandboxQueryOptions::new();
        let file = ReadOnlySandbox::for_file(&path, false, None, &opts).await?;
        assert_eq!(file.surface().allowed_views, ["items", "tags"]);
        assert_eq!(file.tables(&opts).await?.len(), 2);
        assert!(
            file.query(
                "SELECT count(*) FROM _musq_modules",
                &SandboxBindings::None,
                &opts
            )
            .await
            .is_err()
        );
        let schema = file.schema("items", &opts).await?;
        assert_eq!(
            schema
                .columns
                .iter()
                .map(|c| c.name.as_str())
                .collect::<Vec<_>>(),
            ["id", "n", "v", "s"]
        );
        let values = file
            .query(
                "SELECT v,s FROM items JOIN tags ON item_id=id",
                &SandboxBindings::None,
                &opts,
            )
            .await?;
        assert_eq!(values.rows[0][0].int64()?, 8);
        assert_eq!(values.rows[0][1].int64()?, 14);
        let one =
            ReadOnlySandbox::for_file(&path, false, Some(vec!["ITEMS".into()]), &opts).await?;
        assert_eq!(one.tables(&opts).await?.len(), 1);
        assert_eq!(one.selection(&opts).await?.base_tables(), ["items"]);
        let counted = one
            .query("SELECT count(*) FROM items", &SandboxBindings::None, &opts)
            .await?;
        assert_eq!(counted.rows[0][0].int64()?, 1);
        for sql in [
            "SELECT * FROM main.items",
            "SELECT * FROM docs_data",
            "SELECT * FROM saved",
            "SELECT count(*) FROM tags",
            "SELECT * FROM items JOIN tags ON item_id=id",
        ] {
            assert!(
                one.query(sql, &SandboxBindings::None, &opts).await.is_err(),
                "{sql}"
            );
        }
        assert!(one.schema("tags", &opts).await.is_err());
        for invalid in [
            vec![],
            vec!["items", "ITEMS"],
            vec!["missing"],
            vec!["docs_data"],
            vec!["saved"],
        ] {
            let selection = invalid.into_iter().map(String::from).collect();
            assert!(matches!(
                ReadOnlySandbox::for_file(&path, false, Some(selection), &opts).await,
                Err(Error::Sandbox(SandboxError::Rejected(_)))
            ));
        }
        pool.close().await;
        Ok(())
    }

    #[tokio::test]
    async fn reopening_never_widens_a_reader_or_depends_on_excluded_tables() -> anyhow::Result<()> {
        let (_dir, path, pool) = fixture().await?;
        let opts = SandboxQueryOptions::new();
        let one =
            ReadOnlySandbox::for_file(&path, false, Some(vec!["items".into()]), &opts).await?;
        let all = ReadOnlySandbox::for_file(&path, false, None, &opts).await?;
        query("CREATE TABLE later(value)").execute(&pool).await?;
        assert_eq!(all.tables(&opts).await?.len(), 2);
        assert!(
            all.query("SELECT * FROM later", &SandboxBindings::None, &opts)
                .await
                .is_err()
        );
        query("DROP TABLE tags").execute(&pool).await?;
        assert_eq!(one.tables(&opts).await?.len(), 1);
        assert!(all.tables(&opts).await.is_err());
        query("ALTER TABLE items ADD COLUMN extra TEXT")
            .execute(&pool)
            .await?;
        assert!(one.tables(&opts).await.is_err());
        assert!(
            one.query("SELECT * FROM items", &SandboxBindings::None, &opts)
                .await
                .is_err()
        );
        pool.close().await;
        Ok(())
    }

    #[tokio::test]
    async fn file_discovery_checks_cancellation_and_work_limits() -> anyhow::Result<()> {
        let (_dir, path, pool) = fixture().await?;
        let token = SandboxCancellation::new();
        token.cancel();
        let cancelled = SandboxQueryOptions::new().cancellation(token);
        assert!(matches!(
            ReadOnlySandbox::for_file(&path, false, None, &cancelled).await,
            Err(Error::Sandbox(SandboxError::Cancelled))
        ));
        let limited = SandboxQueryOptions::new().work_limits(SandboxWorkLimits {
            vm_steps: 0,
            ..SandboxWorkLimits::default()
        });
        assert!(matches!(
            ReadOnlySandbox::for_file(&path, false, None, &limited).await,
            Err(Error::Sandbox(SandboxError::Work(WorkResource::VmSteps)))
        ));
        pool.close().await;
        Ok(())
    }
}
