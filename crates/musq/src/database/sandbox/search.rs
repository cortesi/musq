//! A private, single-use FTS5 index over a selected relation.

use super::{
    CappedRows, Connection, Error, PrimaryErrCode, QueryDeadline, ReadMode, ReadOnlySandbox,
    Result, SandboxBindings, SandboxQueryOptions, SandboxQueryResult, SandboxRejection,
    SandboxStage, SandboxWork, Selection, StatementLimits, Value, contains_ascii_ci,
    introspect_view_schema, open_query_surface, query, query_as, quote_identifier, redact_sqlite,
    rejected, restore_query_only, verify_snapshot,
};
use crate::{FunctionFlags, Text, WorkResource};

/// Host-selected FTS5 tokenizer. Both choices use Unicode case folding.
#[derive(Debug, Clone, Copy)]
pub enum SearchTokenizer {
    /// Preserve diacritics.
    Unicode61,
    /// Remove diacritics from Latin script, including composed letters.
    Unicode61FoldDiacritics,
}

/// Columns of a host-selected relation. Use a scoped view to restrict rows
/// and compute eligible fields before indexing. No SQL fragments are accepted.
#[derive(Debug, Clone, Copy)]
pub struct SearchCorpus<'a> {
    /// Public relation in the pinned selection.
    pub relation: &'a str,
    /// Unique, stable tuple of text or integer columns. Excluded from the
    /// index.
    pub references: &'a [&'a str],
    /// Text columns to index separately, in order. NULL contributes no tokens.
    pub fields: &'a [&'a str],
    /// Tokenization policy of this corpus.
    pub tokenizer: SearchTokenizer,
}

/// One page over the complete authorized corpus.
#[derive(Debug)]
pub struct SearchPage {
    /// Matches before pagination.
    pub total: u64,
    /// Reference values in declaration order, then BM25 score and snippet.
    /// Lower scores rank first. The reference tuple breaks ties.
    pub hits: SandboxQueryResult,
}

/// Run the operation on a dedicated connection.
pub(super) async fn search(
    sandbox: &ReadOnlySandbox,
    corpus: &SearchCorpus<'_>,
    terms: &str,
    offset: u64,
    options: &SandboxQueryOptions,
    authorize: impl Fn(&Selection) -> Result<()>,
) -> Result<SearchPage> {
    let work = SandboxWork::new(options);
    work.run(async {
        let offset = i64::try_from(offset).map_err(|_| invalid())?;
        if terms.contains('\0') || terms.len() > StatementLimits::of(options).length as usize {
            return Err(invalid());
        }
        work.charge_input(terms.len() as u64)?;
        let _terms = work.reserve(terms.len() as u64)?;
        let rows = CappedRows::new(options, &work, ReadMode::Query)?;
        let deadline = QueryDeadline {
            at: work.deadline(),
            timeout: options.timeout,
        };
        let mut conn = sandbox.open_pinned(options, &work).await?;
        let result = async {
            conn.set_deadline(deadline.at).await?;
            let surface = sandbox.surface.resolve(&conn).await?;
            let schema = open_query_surface(&mut conn, &surface, "", deadline).await?;
            let selection = &schema.access.selection;
            authorize(selection)?;
            conn.worker
                .restrict_modules(vec![c"fts5".to_owned()])
                .await?;
            if !contains_ascii_ci(&surface.allowed_views, corpus.relation) {
                return Err(invalid());
            }
            let view = introspect_view_schema(&conn, &surface, corpus.relation)
                .await?
                .ok_or_else(invalid)?;
            let index = Index::new(corpus, &view)?;
            index.build(&conn, &work).await?;
            restore_query_only(&conn).await?;
            verify_snapshot(&conn).await?;
            StatementLimits::of(options).tighten(&conn).await?;
            authorize(selection)?;
            let (total,): (u64,) =
                query_as("SELECT _musq_ref(count(*)) FROM temp._musq_fts WHERE _musq_fts MATCH ?")
                    .bind(terms)
                    .fetch_one(&conn)
                    .await?;
            authorize(selection)?;
            let params = SandboxBindings::Positional(vec![
                Value::Text {
                    value: Text::from(terms),
                    type_info: None,
                },
                Value::Integer {
                    value: offset,
                    type_info: None,
                },
            ]);
            let hits = conn.bounded(&index.page, &params, rows).await?;
            verify_snapshot(&conn).await?;
            Ok((schema, total, hits))
        }
        .await;
        // Closing the worker discards the TEMP database on every path.
        let closed = conn.close().await;
        let (schema, total, hits) = result?;
        closed?;
        authorize(&schema.access.selection)?;
        Ok(SearchPage {
            total,
            hits: hits.finish()?,
        })
    })
    .await
    .map_err(|err| redact_sqlite(err, SandboxStage::Execute, None))
}

/// Reject a corpus outside the selected schema.
fn invalid() -> Error {
    rejected(SandboxRejection::Surface)
}

/// Only exact projected names enter the extraction SQL. Synthetic index
/// column names cannot collide with hidden FTS5 columns or shadow tables.
struct Index {
    /// Create the private FTS table.
    create: String,
    /// Populate it from the authorized relation.
    insert: String,
    /// Verify that references identify distinct rows.
    unique: String,
    /// Read one ranked page.
    page: String,
}

impl Index {
    /// Check public column names before constructing SQL.
    fn new(corpus: &SearchCorpus<'_>, view: &super::SandboxTableSchema) -> Result<Self> {
        let count = corpus.references.len();
        if count == 0
            || corpus.fields.is_empty()
            || count.saturating_add(corpus.fields.len()) > view.columns.len()
        {
            return Err(invalid());
        }
        let mut keys = Vec::new();
        let mut columns = Vec::new();
        let mut values = Vec::new();
        let mut results = Vec::new();
        for (i, name) in corpus.references.iter().chain(corpus.fields).enumerate() {
            let column = view
                .columns
                .iter()
                .find(|column| column.name.eq_ignore_ascii_case(name))
                .ok_or_else(invalid)?;
            let source = quote_identifier(&column.name);
            if i < count {
                keys.push(format!("r{i}"));
                columns.push(format!("r{i} UNINDEXED"));
                values.push(format!("_musq_ref(src.{source})"));
                results.push(format!("_musq_ref(r{i}) AS reference_{i}"));
            } else {
                columns.push(format!("f{}", i - count));
                values.push(format!("_musq_text(src.{source})"));
            }
        }
        let keys = keys.join(", ");
        let tokenizer = match corpus.tokenizer {
            SearchTokenizer::Unicode61 => "unicode61 remove_diacritics 0",
            SearchTokenizer::Unicode61FoldDiacritics => "unicode61 remove_diacritics 2",
        };
        Ok(Self {
            create: format!(
                "CREATE VIRTUAL TABLE temp._musq_fts USING fts5({}, tokenize='{tokenizer}')",
                columns.join(", ")
            ),
            insert: format!(
                "INSERT INTO temp._musq_fts SELECT {} FROM temp.{} AS src",
                values.join(", "),
                quote_identifier(&view.name)
            ),
            unique: format!(
                "SELECT 1 FROM temp._musq_fts GROUP BY {keys} HAVING count(*) > 1 LIMIT 1"
            ),
            page: format!(
                "SELECT {}, bm25(_musq_fts) AS score,
                _musq_text(snippet(_musq_fts, -1, '[', ']', '...', 16)) AS snippet
                FROM temp._musq_fts WHERE _musq_fts MATCH ?
                ORDER BY score, {keys} LIMIT -1 OFFSET ?",
                results.join(", ")
            ),
        })
    }

    /// The sandbox scalar bridge charges input, scratch and output before
    /// handing each reference or text value to SQLite. The TEMP VFS also
    /// accounts for spills and journals. Bound cached pages before the build.
    async fn build(&self, conn: &Connection, work: &SandboxWork) -> Result<()> {
        let (size,): (u64,) = query_as("PRAGMA temp.page_size").fetch_one(conn).await?;
        let pages = work
            .limits()
            .temp_bytes
            .checked_div(size)
            .filter(|n| *n > 0)
            .ok_or_else(|| work.fail(WorkResource::TempBytes))?;
        let (actual,): (u64,) = query_as(&format!("PRAGMA temp.max_page_count={pages}"))
            .fetch_one(conn)
            .await?;
        if actual > pages {
            return Err(work.fail(WorkResource::TempBytes));
        }
        conn.register_function(
            "_musq_ref",
            1,
            FunctionFlags::default(),
            |args| match &args[0] {
                value @ (Value::Integer { .. } | Value::Text { .. }) => Ok(value.clone()),
                _ => Err(invalid()),
            },
        )
        .await?;
        conn.register_function(
            "_musq_text",
            1,
            FunctionFlags::default(),
            |args| match &args[0] {
                value @ (Value::Null { .. } | Value::Text { .. }) => Ok(value.clone()),
                _ => Err(invalid()),
            },
        )
        .await?;
        for sql in [&self.create, &self.insert] {
            work.check()?;
            query(sql).execute(conn).await.map_err(|err| {
                if err
                    .as_sqlite()
                    .is_some_and(|e| e.primary == PrimaryErrCode::Full)
                {
                    work.fail(WorkResource::TempBytes)
                } else {
                    err
                }
            })?;
        }
        if query(&self.unique).fetch_optional(conn).await?.is_some() {
            return Err(invalid());
        }
        Ok(())
    }
}
