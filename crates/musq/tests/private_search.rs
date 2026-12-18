//! Private corpus isolation, quota enforcement and grant checks.

#[cfg(test)]
mod tests {
    use std::{cell::Cell, path::Path, time::Duration};

    use musq::{
        Error, JournalMode, Musq, Pool, QueryCompletion, QuerySurface, ReadOnlySandbox,
        SandboxBindings, SandboxCancellation, SandboxError, SandboxQueryOptions, SandboxWorkLimits,
        SearchCorpus, SearchPage, SearchTokenizer, WalCheckpointMode, WorkResource, query,
    };

    const CORPUS: SearchCorpus<'static> = SearchCorpus {
        relation: "visible",
        references: &["id"],
        fields: &["title", "body"],
        tokenizer: SearchTokenizer::Unicode61,
    };

    async fn fixture(path: &Path) -> anyhow::Result<(Pool, ReadOnlySandbox)> {
        let pool = Musq::new()
            .create_if_missing(true)
            .journal_mode(JournalMode::Wal)
            .busy_timeout(Duration::ZERO)
            .open(path)
            .await?;
        query(
            "CREATE TABLE docs(id INTEGER PRIMARY KEY, permitted INTEGER, title TEXT, body TEXT);
            INSERT INTO docs VALUES (1,1,'café','alpha alpha beta'),(2,1,'café','alpha beta beta');
            CREATE VIRTUAL TABLE global_index USING fts5(body)",
        )
        .execute(&pool)
        .await?;
        let surface = QuerySurface::new()
            .with_temp_view(
                "CREATE TEMP VIEW visible AS SELECT id,title,body FROM main.docs WHERE permitted=1",
            )
            .with_allowed_view("visible");
        Ok((pool, ReadOnlySandbox::from_surface(path, false, surface)))
    }

    fn hits(page: &SearchPage) -> Vec<(i64, f64, &str)> {
        page.hits
            .rows
            .iter()
            .map(|row| {
                (
                    row[0].int64().unwrap(),
                    row[1].double().unwrap(),
                    row[2].text().unwrap(),
                )
            })
            .collect()
    }

    #[tokio::test]
    async fn inaccessible_sources_and_private_index_are_refused() -> anyhow::Result<()> {
        let dir = tempfile::tempdir()?;
        let (_writer, sandbox) = fixture(&dir.path().join("private.db")).await?;
        let opts = SandboxQueryOptions::new();
        assert!(
            sandbox
                .search(
                    &SearchCorpus {
                        relation: "docs",
                        ..CORPUS
                    },
                    "alpha",
                    0,
                    &opts,
                    |_| Ok(())
                )
                .await
                .is_err()
        );
        assert!(
            sandbox
                .search(
                    &SearchCorpus {
                        fields: &["permitted"],
                        ..CORPUS
                    },
                    "alpha",
                    0,
                    &opts,
                    |_| Ok(())
                )
                .await
                .is_err()
        );
        assert!(
            sandbox
                .query(
                    "SELECT * FROM temp._musq_fts_content",
                    &SandboxBindings::None,
                    &opts
                )
                .await
                .is_err()
        );
        Ok(())
    }

    #[tokio::test]
    async fn other_documents_cannot_change_counts_scores_order_snippets_or_pages()
    -> anyhow::Result<()> {
        let dir = tempfile::tempdir()?;
        let path = dir.path().join("isolation.db");
        let (writer, sandbox) = fixture(&path).await?;
        let opts = SandboxQueryOptions::new();
        let baseline = sandbox
            .search(&CORPUS, "alpha beta", 0, &opts, |_| Ok(()))
            .await?;
        assert_eq!(baseline.total, 2);
        assert_eq!(baseline.hits.columns, ["reference_0", "score", "snippet"]);
        assert_eq!(hits(&baseline)[0].0, 1);
        assert!(hits(&baseline)[0].2.contains("[alpha]"));
        query("WITH RECURSIVE r(i) AS (VALUES(1) UNION ALL SELECT i+1 FROM r WHERE i<20)
            INSERT INTO docs SELECT 2+i, 0, '', CASE WHEN i<=10 THEN 'neither' ELSE 'alpha' END FROM r")
            .execute(&writer).await?;
        for term in ["alpha", "beta"] {
            query("UPDATE docs SET body=? WHERE id>12")
                .bind(term)
                .execute(&writer)
                .await?;
            for offset in [0, 1] {
                let page = sandbox
                    .search(
                        &CORPUS,
                        "alpha beta",
                        offset,
                        &opts.clone().max_rows(1),
                        |_| Ok(()),
                    )
                    .await?;
                assert_eq!(page.total, 2);
                assert_eq!(hits(&page), [hits(&baseline)[offset as usize]]);
                assert_eq!(
                    page.hits.completion,
                    if offset == 0 {
                        QueryCompletion::RowLimit
                    } else {
                        QueryCompletion::Complete
                    }
                );
            }
        }
        assert_eq!(
            sandbox
                .search(&CORPUS, "cafe", 0, &opts, |_| Ok(()))
                .await?
                .total,
            0
        );
        let folded = SearchCorpus {
            tokenizer: SearchTokenizer::Unicode61FoldDiacritics,
            ..CORPUS
        };
        assert_eq!(
            sandbox
                .search(&folded, "cafe", 0, &opts, |_| Ok(()))
                .await?
                .total,
            2
        );
        writer.close().await;
        let archive = ReadOnlySandbox::from_surface(&path, true, sandbox.surface().clone());
        assert_eq!(
            hits(
                &archive
                    .search(&CORPUS, "alpha beta", 0, &opts, |_| Ok(()))
                    .await?
            ),
            hits(&baseline)
        );
        Ok(())
    }

    #[tokio::test]
    async fn authority_failure_cancellation_and_bad_match_discard_the_index() -> anyhow::Result<()>
    {
        let dir = tempfile::tempdir()?;
        let (writer, sandbox) = fixture(&dir.path().join("revoked.db")).await?;
        for at in 1..=4 {
            let stage = Cell::new(0);
            let result = sandbox
                .search(&CORPUS, "alpha", 0, &SandboxQueryOptions::new(), |_| {
                    stage.set(stage.get() + 1);
                    if stage.get() == at {
                        return Err(SandboxError::Cancelled.into());
                    }
                    Ok(())
                })
                .await;
            assert!(matches!(
                result,
                Err(Error::Sandbox(SandboxError::Cancelled))
            ));
            assert_eq!(stage.get(), at);
            query("UPDATE docs SET title='fresh'")
                .execute(&writer)
                .await?;
            writer
                .wal_checkpoint(Some("main"), WalCheckpointMode::Truncate)
                .await?;
        }
        let token = SandboxCancellation::new();
        let opts = SandboxQueryOptions::new().cancellation(token.clone());
        let cancelled = sandbox
            .search(&CORPUS, "alpha", 0, &opts, |_| {
                token.cancel();
                Ok(())
            })
            .await;
        assert!(matches!(
            cancelled,
            Err(Error::Sandbox(SandboxError::Cancelled))
        ));
        let err = sandbox
            .search(
                &CORPUS,
                "private_marker:",
                0,
                &SandboxQueryOptions::new(),
                |_| Ok(()),
            )
            .await
            .unwrap_err();
        assert!(!format!("{err:?}").contains("private_marker"));
        writer.close().await;
        Ok(())
    }

    #[tokio::test]
    async fn a_build_over_quota_never_returns_partial_matches() -> anyhow::Result<()> {
        let dir = tempfile::tempdir()?;
        let (writer, sandbox) = fixture(&dir.path().join("quota.db")).await?;
        query(
            "WITH RECURSIVE r(i) AS (VALUES(1) UNION ALL SELECT i+1 FROM r WHERE i<512)
            INSERT INTO docs SELECT 2+i,1,'',printf('alpha %01024d',i) FROM r",
        )
        .execute(&writer)
        .await?;
        for resource in [
            WorkResource::TempBytes,
            WorkResource::InputBytes,
            WorkResource::OutputBytes,
        ] {
            let mut limits = SandboxWorkLimits::default();
            match resource {
                WorkResource::TempBytes => limits.temp_bytes = 128 * 1024,
                WorkResource::InputBytes => limits.input_bytes = 128 * 1024,
                WorkResource::OutputBytes => limits.output_bytes = 128 * 1024,
                _ => unreachable!(),
            }
            let options = SandboxQueryOptions::new().work_limits(limits);
            let result = sandbox
                .search(&CORPUS, "alpha", 0, &options, |_| Ok(()))
                .await;
            assert!(
                matches!(&result,Err(Error::Sandbox(SandboxError::Work(r))) if *r==resource),
                "{resource:?}: {result:?}"
            );
        }
        let success = sandbox
            .search(
                &CORPUS,
                "alpha",
                0,
                &SandboxQueryOptions::new().max_rows(1),
                |_| Ok(()),
            )
            .await?;
        assert_eq!(success.total, 514);
        writer.close().await;
        Ok(())
    }

    #[tokio::test]
    async fn json_table_functions_survive_module_restriction() -> anyhow::Result<()> {
        let dir = tempfile::tempdir()?;
        let (writer, sandbox) = fixture(&dir.path().join("modules.db")).await?;
        let session = sandbox.read_session(&SandboxQueryOptions::new()).await?;
        for function in sandbox.allowed_table_functions() {
            let sql = format!("SELECT value FROM {function}('[1]') WHERE type='integer'");
            let rows = session.query(&sql, &SandboxBindings::None).await?;
            assert_eq!(rows.rows[0][0].int64()?, 1);
        }
        assert!(
            session
                .query(
                    "SELECT * FROM global_index WHERE global_index MATCH 'alpha'",
                    &SandboxBindings::None
                )
                .await
                .is_err()
        );
        session.close().await?;
        writer.close().await;
        Ok(())
    }
}
