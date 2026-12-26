//! A private, single-use FTS5 index over a selected relation.

use super::{
    CappedRows, Connection, Error, PrimaryErrCode, QueryDeadline, ReadMode, ReadOnlySandbox,
    Result, SandboxBindings, SandboxQueryOptions, SandboxQueryResult, SandboxRejection,
    SandboxStage, SandboxWork, Selection, StatementLimits, Value, contains_ascii_ci,
    introspect_view_schema, open_query_surface, query, query_as, quote_identifier, redact_sqlite,
    rejected, restore_query_only, verify_snapshot,
};
use crate::{FunctionFlags, QuerySurface, TableType, Text, WorkResource};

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

/// Append one UTF-8 field from an authorized table function. Its rows
/// must cover the declared number of bytes exactly once, from offset zero.
#[derive(Debug, Clone, Copy)]
pub struct SearchFragments<'a> {
    /// Selected table function.
    pub function: &'a str,
    /// Columns in the selected relation, in argument order.
    pub arguments: &'a [&'a str],
    /// Integer column of the selected relation with the expected byte count.
    pub length: &'a str,
    /// Integer result column giving a fragment's starting byte offset.
    pub offset: &'a str,
    /// Blob result column containing a nonempty fragment.
    pub value: &'a str,
}

/// A selected projection with an optional field assembled before ranking.
#[derive(Debug, Clone, Copy)]
pub struct SearchSource<'a> {
    /// Fields and references from one scoped relation.
    corpus: SearchCorpus<'a>,
    /// Additional text read with the same selection.
    fragments: Option<SearchFragments<'a>>,
}

impl<'a> From<&SearchCorpus<'a>> for SearchSource<'a> {
    fn from(corpus: &SearchCorpus<'a>) -> Self {
        Self {
            corpus: *corpus,
            fragments: None,
        }
    }
}

impl<'a> SearchCorpus<'a> {
    /// Include a complete fragmented field. The other fields may be empty.
    #[must_use]
    pub fn with_fragments(self, fragments: SearchFragments<'a>) -> SearchSource<'a> {
        SearchSource {
            corpus: self,
            fragments: Some(fragments),
        }
    }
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
    source: SearchSource<'_>,
    terms: &str,
    offset: u64,
    options: &SandboxQueryOptions,
    authorize: impl Fn(&Selection) -> Result<()>,
) -> Result<SearchPage> {
    let work = SandboxWork::new(options);
    work.run(async {
        let corpus = &source.corpus;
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
            let mut modules = selection.table_modules()?;
            modules.push(c"fts5".to_owned());
            conn.worker.restrict_modules(modules).await?;
            if !contains_ascii_ci(&surface.allowed_views, corpus.relation) {
                return Err(invalid());
            }
            let view = introspect_view_schema(&conn, &surface, &schema, corpus.relation)
                .await?
                .ok_or_else(invalid)?;
            let field = source
                .fragments
                .map(|f| f.expression(&surface, &view))
                .transpose()?;
            if field.is_some() {
                StatementLimits::of(options).tighten(&conn).await?;
            }
            let index = Index::new(corpus, &view, field)?;
            index.build(&conn, &work, options).await?;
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

impl SearchFragments<'_> {
    /// Use only selected identifiers. Check every boundary and the final
    /// length. A gap or overlap passes an invalid type to the text guard.
    fn expression(
        self,
        surface: &QuerySurface,
        view: &super::SandboxTableSchema,
    ) -> Result<String> {
        let sig = surface.table_signature(self.function).ok_or_else(invalid)?;
        if self.arguments.len() != sig.inputs.len()
            || !sig
                .columns
                .iter()
                .any(|c| c.name == self.offset && c.ty == TableType::Integer && !c.nullable)
            || !sig
                .columns
                .iter()
                .any(|c| c.name == self.value && c.ty == TableType::Blob && !c.nullable)
        {
            return Err(invalid());
        }
        let column = |name: &str| {
            view.columns
                .iter()
                .find(|c| c.name == name)
                .map(|c| format!("src.{}", quote_identifier(&c.name)))
                .ok_or_else(invalid)
        };
        let length = column(self.length)?;
        let args = self
            .arguments
            .iter()
            .map(|name| column(name))
            .collect::<Result<Vec<_>>>()?
            .join(", ");
        let function = quote_identifier(sig.name);
        let offset = quote_identifier(self.offset);
        let value = quote_identifier(self.value);
        Ok(format!(
            "_musq_utf8((SELECT CASE WHEN
                typeof({length}) = 'integer' AND coalesce(sum(length(piece)),0) = {length}
                AND count(*) FILTER (WHERE length(piece)=0 OR pos != expected) = 0
                THEN CAST(coalesce(group_concat(piece,'' ORDER BY pos),'') AS BLOB) ELSE 0 END
             FROM (SELECT f.{offset} AS pos, f.{value} AS piece,
                sum(length(f.{value})) OVER (ORDER BY f.{offset} ROWS UNBOUNDED PRECEDING)
                    - length(f.{value}) AS expected
                FROM {function}({args}) AS f)))"
        ))
    }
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
    fn new(
        corpus: &SearchCorpus<'_>,
        view: &super::SandboxTableSchema,
        field: Option<String>,
    ) -> Result<Self> {
        let count = corpus.references.len();
        if count == 0
            || (corpus.fields.is_empty() && field.is_none())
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
        if let Some(field) = field {
            columns.push(format!("f{}", corpus.fields.len()));
            values.push(field);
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
    async fn build(
        &self,
        conn: &Connection,
        work: &SandboxWork,
        options: &SandboxQueryOptions,
    ) -> Result<()> {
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
        // SQLite can label arbitrary bytes as text. Keep the assembled
        // value binary until we validate it. The scalar bridge would
        // otherwise convert invalid text to a legitimate SQL NULL.
        conn.register_function(
            "_musq_utf8",
            1,
            FunctionFlags::default(),
            |args| match &args[0] {
                Value::Blob { value, .. } => Ok(Value::Text {
                    value: Text::from_utf8(value.clone()).map_err(|_| invalid())?,
                    type_info: None,
                }),
                _ => Err(invalid()),
            },
        )
        .await?;
        let quota = |err: Error| {
            if err
                .as_sqlite()
                .is_some_and(|e| e.primary == PrimaryErrCode::Full)
            {
                work.fail(WorkResource::TempBytes)
            } else {
                err
            }
        };
        work.check()?;
        query(&self.create).execute(conn).await.map_err(quota)?;
        // Only the generated INSERT runs under this policy. A table
        // function can read private data solely through a declared lookup.
        conn.set_authorizer(|op, name, _, db, context| {
            super::table::authorize(op, name, db, context).unwrap_or(super::AuthResult::Ok)
        })
        .await?;
        let mut insert_options = options.clone();
        insert_options.single_column = false;
        let rows = CappedRows::new(&insert_options, work, ReadMode::Query)?;
        let inserted = conn
            .bounded(&self.insert, &SandboxBindings::None, rows)
            .await;
        conn.clear_authorizer().await?;
        inserted.map_err(quota)?;
        if query(&self.unique).fetch_optional(conn).await?.is_some() {
            return Err(invalid());
        }
        Ok(())
    }
}
