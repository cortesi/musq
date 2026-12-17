//! Composable read-only SQL sandbox and multi-file `fleet_query`.

use std::{
    collections::BTreeMap,
    path::{Path, PathBuf},
    sync::{Arc, Mutex, PoisonError},
    time::{Duration, Instant},
};

use futures_util::TryStreamExt;
#[cfg(feature = "json")]
use serde_json::{Number as JsonNumber, Value as JsonValue};

use super::{Database, ensure_no_live_wal, surface::QuerySurface};
use crate::{
    ActionCode, AuthResult, Connection, Error, Musq, Result, SandboxDenial, SandboxError,
    SqliteLimit, Text, Value, error::PrimaryErrCode, query, query_as, quote_identifier,
};

/// Default maximum rows returned by [`ReadOnlySandbox::query`] and
/// [`fleet_query`].
pub const DEFAULT_SANDBOX_MAX_ROWS: usize = 1_000;
/// Default maximum estimated output bytes returned by
/// [`ReadOnlySandbox::query`] and [`fleet_query`].
pub const DEFAULT_SANDBOX_MAX_BYTES: usize = 4 * 1024 * 1024;
/// The longest wait of a sandbox connection for a lock. A shorter timeout of
/// the query bounds it too.
const DEFAULT_BUSY_TIMEOUT: Duration = Duration::from_secs(5);

/// Default timeout of a sandboxed query.
pub const DEFAULT_SANDBOX_TIMEOUT: Duration = Duration::from_secs(10);
/// Default `SQLITE_LIMIT_LENGTH` cap in bytes (16 MiB).
pub const DEFAULT_SANDBOX_LIMIT_LENGTH: u32 = 16 * 1024 * 1024;
/// Default `SQLITE_LIMIT_SQL_LENGTH` cap in bytes (64 KiB).
pub const DEFAULT_SANDBOX_LIMIT_SQL_LENGTH: u32 = 64 * 1024;
/// Default `SQLITE_LIMIT_EXPR_DEPTH` cap.
pub const DEFAULT_SANDBOX_LIMIT_EXPR_DEPTH: u32 = 64;
/// Default `SQLITE_LIMIT_COMPOUND_SELECT` cap.
pub const DEFAULT_SANDBOX_LIMIT_COMPOUND_SELECT: u32 = 16;

/// Built-in allowlist of safe read-only SQL scalar, operator, aggregate, and
/// window functions.
const BUILTIN_ALLOWED_FUNCTIONS: &[&str] = &[
    "->",
    "->>",
    "abs",
    "avg",
    "char",
    "coalesce",
    "count",
    "cume_dist",
    "date",
    "datetime",
    "dense_rank",
    "first_value",
    "format",
    "glob",
    "group_concat",
    "hex",
    "ifnull",
    "iif",
    "instr",
    "json",
    "json_array",
    "json_array_length",
    "json_extract",
    "json_group_array",
    "json_group_object",
    "json_object",
    "json_quote",
    "json_type",
    "json_valid",
    "julianday",
    "lag",
    "last_value",
    "lead",
    "length",
    "like",
    "lower",
    "ltrim",
    "max",
    "min",
    "nth_value",
    "ntile",
    "nullif",
    "octet_length",
    "percent_rank",
    "printf",
    "rank",
    "replace",
    "round",
    "row_number",
    "rtrim",
    "sign",
    "strftime",
    "substr",
    "substring",
    "sum",
    "time",
    "total",
    "trim",
    "typeof",
    "unicode",
    "unixepoch",
    "upper",
];

/// Built-in allowlist of safe read-only SQLite table-valued functions
/// (eponymous virtual tables).
const BUILTIN_ALLOWED_TABLE_FUNCTIONS: &[&str] = &["json_each", "json_tree"];

/// Bounds and runtime limits for [`ReadOnlySandbox::query`] and
/// [`fleet_query`].
#[derive(Debug, Clone)]
pub struct SandboxQueryOptions {
    /// Maximum number of rows returned.
    pub max_rows: usize,
    /// Maximum cumulative estimated output bytes.
    pub max_bytes: usize,
    /// Timeout of a query from its start, over each of its statements,
    /// enforced by `sqlite3_progress_handler`.
    pub timeout: Duration,
    /// `SQLITE_LIMIT_LENGTH` cap in bytes.
    pub limit_length: u32,
    /// `SQLITE_LIMIT_SQL_LENGTH` cap in bytes.
    pub limit_sql_length: u32,
    /// `SQLITE_LIMIT_EXPR_DEPTH` cap.
    pub limit_expr_depth: u32,
    /// `SQLITE_LIMIT_COMPOUND_SELECT` cap.
    pub limit_compound_select: u32,
    /// SQLite `PRAGMA cache_size` value (negative = KiB; default `-8192`).
    pub cache_size_kib: i32,
    /// Open connections with SQLite `immutable=1` in [`fleet_query`].
    pub immutable: bool,
}

impl Default for SandboxQueryOptions {
    fn default() -> Self {
        Self::new()
    }
}

impl SandboxQueryOptions {
    /// Construct default [`SandboxQueryOptions`].
    #[must_use]
    pub const fn new() -> Self {
        Self {
            max_rows: DEFAULT_SANDBOX_MAX_ROWS,
            max_bytes: DEFAULT_SANDBOX_MAX_BYTES,
            timeout: DEFAULT_SANDBOX_TIMEOUT,
            limit_length: DEFAULT_SANDBOX_LIMIT_LENGTH,
            limit_sql_length: DEFAULT_SANDBOX_LIMIT_SQL_LENGTH,
            limit_expr_depth: DEFAULT_SANDBOX_LIMIT_EXPR_DEPTH,
            limit_compound_select: DEFAULT_SANDBOX_LIMIT_COMPOUND_SELECT,
            cache_size_kib: -8192,
            immutable: false,
        }
    }

    /// Set the maximum row cap.
    #[must_use]
    pub const fn max_rows(mut self, max_rows: usize) -> Self {
        self.max_rows = max_rows;
        self
    }

    /// Set the maximum output byte cap.
    #[must_use]
    pub const fn max_bytes(mut self, max_bytes: usize) -> Self {
        self.max_bytes = max_bytes;
        self
    }

    /// Set the timeout of a query.
    #[must_use]
    pub const fn timeout(mut self, timeout: Duration) -> Self {
        self.timeout = timeout;
        self
    }

    /// Set `SQLITE_LIMIT_LENGTH`.
    #[must_use]
    pub const fn limit_length(mut self, limit_length: u32) -> Self {
        self.limit_length = limit_length;
        self
    }

    /// Set `SQLITE_LIMIT_SQL_LENGTH`.
    #[must_use]
    pub const fn limit_sql_length(mut self, limit_sql_length: u32) -> Self {
        self.limit_sql_length = limit_sql_length;
        self
    }

    /// Set `SQLITE_LIMIT_EXPR_DEPTH`.
    #[must_use]
    pub const fn limit_expr_depth(mut self, limit_expr_depth: u32) -> Self {
        self.limit_expr_depth = limit_expr_depth;
        self
    }

    /// Set `SQLITE_LIMIT_COMPOUND_SELECT`.
    #[must_use]
    pub const fn limit_compound_select(mut self, limit_compound_select: u32) -> Self {
        self.limit_compound_select = limit_compound_select;
        self
    }

    /// Set whether [`fleet_query`] opens files with `immutable=1`.
    #[must_use]
    pub const fn immutable(mut self, immutable: bool) -> Self {
        self.immutable = immutable;
        self
    }
}

/// Tabular result returned by [`ReadOnlySandbox::query`] and [`fleet_query`].
#[derive(Debug, Clone)]
pub struct SandboxQueryResult {
    /// Column names in result order.
    pub columns: Vec<String>,
    /// Rows of SQLite values in column order.
    pub rows: Vec<Vec<Value>>,
    /// `true` when the query hit `max_rows` or `max_bytes`.
    pub truncated: bool,
}

impl SandboxQueryResult {
    /// Convert every row into JSON values (blobs rendered as lowercase hex).
    #[cfg(feature = "json")]
    #[cfg_attr(docsrs, doc(cfg(feature = "json")))]
    #[must_use]
    pub fn rows_as_json(&self) -> Vec<Vec<JsonValue>> {
        self.rows
            .iter()
            .map(|row| row.iter().map(value_to_json).collect())
            .collect()
    }
}

/// Summary metadata for one allowlisted view exposed by a [`ReadOnlySandbox`].
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct SandboxTableInfo {
    /// Allowlisted view name.
    pub name: String,
    /// Optional host-supplied description of the view.
    pub description: Option<String>,
    /// Number of columns projected by the view.
    pub column_count: usize,
}

/// Metadata for one projected column of an allowlisted [`ReadOnlySandbox`]
/// view.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct SandboxColumnInfo {
    /// Projected column name.
    pub name: String,
    /// Declared SQLite column type propagated by the view, or `None` for
    /// untyped expressions.
    pub data_type: Option<String>,
    /// Optional host-supplied description of the column.
    pub description: Option<String>,
}

/// Detailed schema metadata for one allowlisted view exposed by a
/// [`ReadOnlySandbox`].
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct SandboxTableSchema {
    /// Allowlisted view name.
    pub name: String,
    /// Optional host-supplied description of the view.
    pub description: Option<String>,
    /// Projected columns in result order.
    pub columns: Vec<SandboxColumnInfo>,
    /// `CREATE VIEW ...` SQL recorded in `temp.sqlite_schema`.
    pub sql: String,
}

/// Hardened read-only SQL sandbox over a composed [`QuerySurface`].
///
/// Each [`Self::query`] call opens a fresh unpooled read-only SQLite
/// connection with `SQLITE_DBCONFIG_DEFENSIVE`, `trusted_schema = OFF`,
/// `PRAGMA query_only = ON`, `SqliteLimit` caps, `statement_timeout`,
/// `TEMP` views, pre-authorizer `prepare_hooks`, and a strict SQLite
/// authorizer blocking `_musq_modules`, `sqlite_*` catalog tables, unexposed
/// base tables, writes, PRAGMAs, and `ATTACH`.
#[derive(Debug, Clone)]
pub struct ReadOnlySandbox {
    /// Target database file path.
    path: PathBuf,
    /// Open SQLite connection with `immutable=1`.
    immutable: bool,
    /// Composed query surface for this sandbox.
    surface: QuerySurface,
}

impl ReadOnlySandbox {
    /// Create a [`ReadOnlySandbox`] for `db`, unioning the [`QuerySurface`] of
    /// every mounted or registered module on `db`.
    #[must_use]
    pub fn new(db: &Database) -> Self {
        Self {
            path: db.path().to_path_buf(),
            immutable: db.is_immutable(),
            surface: db.query_surface(),
        }
    }

    /// Create a [`ReadOnlySandbox`] for `path` using an explicit
    /// [`QuerySurface`].
    #[must_use]
    pub fn from_surface(path: impl Into<PathBuf>, immutable: bool, surface: QuerySurface) -> Self {
        Self {
            path: path.into(),
            immutable,
            surface,
        }
    }

    /// Return the target database path.
    #[must_use]
    pub fn path(&self) -> &Path {
        &self.path
    }

    /// Return whether connections open with `immutable=1`.
    #[must_use]
    pub const fn is_immutable(&self) -> bool {
        self.immutable
    }

    /// Return the active [`QuerySurface`].
    #[must_use]
    pub const fn surface(&self) -> &QuerySurface {
        &self.surface
    }

    /// List the function names that the authorizer permits, including
    /// operators, aggregates, window functions and additions from the query
    /// surface. Names are lowercase and sorted. The connection must also
    /// provide each function. This list does not run preparation hooks or open
    /// the database.
    #[must_use]
    pub fn allowed_functions(&self) -> Vec<String> {
        allowed_function_names(&self.surface)
    }

    /// List the built-in table functions that the authorizer permits.
    #[must_use]
    pub const fn allowed_table_functions(&self) -> &'static [&'static str] {
        BUILTIN_ALLOWED_TABLE_FUNCTIONS
    }

    /// Open a fresh hardened read-only SQLite connection configured with
    /// `options`.
    async fn open_conn(&self, options: &SandboxQueryOptions) -> Result<Connection> {
        if self.immutable {
            ensure_no_live_wal(&self.path)?;
        }
        let musq_opts = Musq::new()
            .filename(&self.path)
            .read_only(true)
            .immutable(self.immutable)
            .defensive(true)
            .trusted_schema(false)
            .statement_timeout(options.timeout)
            .busy_timeout(options.timeout.min(DEFAULT_BUSY_TIMEOUT))
            .pragma("temp_store", "FILE")
            .pragma("cache_size", &options.cache_size_kib.to_string())
            .pragma("mmap_size", "0");

        Connection::connect_with(&musq_opts).await
    }

    /// Execute one bounded read-only SQL statement inside the sandbox.
    pub async fn query(
        &self,
        sql: &str,
        params: &BTreeMap<String, Value>,
        options: &SandboxQueryOptions,
    ) -> Result<SandboxQueryResult> {
        // The deadline of the query starts here, and the open of its
        // connection counts.
        let deadline = QueryDeadline::start(options.timeout);
        validate_single_statement(sql)?;
        let conn = self.open_conn(options).await?;
        execute_on_sandbox_conn(conn, &self.surface, sql, params, options, deadline).await
    }

    /// List allowlisted views exposed by this sandbox with their host-supplied
    /// descriptions and projected column counts.
    ///
    /// Runs on a trusted read-only connection without exposing `sqlite_schema`
    /// or `PRAGMA` to sandboxed SQL.
    pub async fn tables(&self) -> Result<Vec<SandboxTableInfo>> {
        if self.surface.allowed_views.is_empty() {
            return Ok(Vec::new());
        }

        let mut conn = self.open_conn(&SandboxQueryOptions::new()).await?;
        let outcome = introspect_allowed_tables(&mut conn, &self.surface).await;
        conn.close().await.ok();
        outcome
    }

    /// Return detailed schema metadata for one allowlisted view named `name`.
    ///
    /// Runs on a trusted read-only connection without exposing `sqlite_schema`
    /// or `PRAGMA` to sandboxed SQL. Returns [`SandboxError::Rejected`] when
    /// `name` is not allowlisted on this sandbox or does not exist in `temp`.
    pub async fn schema(&self, name: &str) -> Result<SandboxTableSchema> {
        let Some(allowed_name) = self
            .surface
            .allowed_views
            .iter()
            .find(|view| view.eq_ignore_ascii_case(name))
        else {
            return Err(Error::Sandbox(SandboxError::Rejected(format!(
                "view `{name}` is not exposed by this sandbox"
            ))));
        };

        let mut conn = self.open_conn(&SandboxQueryOptions::new()).await?;
        let outcome = introspect_allowed_schema(&mut conn, &self.surface, allowed_name).await;
        conn.close().await.ok();
        outcome
    }
}

/// Execute one bounded read-only SQL query across multiple database files and
/// merge rows with a leading `source_file` column while enforcing global row
/// and byte caps.
pub async fn fleet_query<P: AsRef<Path>>(
    paths: &[P],
    surface: &QuerySurface,
    sql: &str,
    params: &BTreeMap<String, Value>,
    options: &SandboxQueryOptions,
) -> Result<SandboxQueryResult> {
    validate_single_statement(sql)?;
    if paths.is_empty() {
        return Ok(SandboxQueryResult {
            columns: Vec::new(),
            rows: Vec::new(),
            truncated: false,
        });
    }

    let mut merged_columns: Option<Vec<String>> = None;
    let mut merged_rows: Vec<Vec<Value>> = Vec::new();
    let mut approx_bytes = 0_usize;
    let mut truncated = false;

    for path_ref in paths {
        if merged_rows.len() >= options.max_rows {
            truncated = true;
            break;
        }
        let remaining_rows = options.max_rows.saturating_sub(merged_rows.len());
        let remaining_bytes = options.max_bytes.saturating_sub(approx_bytes);
        if !merged_rows.is_empty() && remaining_bytes == 0 {
            truncated = true;
            break;
        }

        let per_file_opts = SandboxQueryOptions {
            max_rows: remaining_rows,
            max_bytes: remaining_bytes.max(1024),
            ..options.clone()
        };
        let path = path_ref.as_ref();
        let file_label = path.to_string_lossy().into_owned();
        let sandbox = ReadOnlySandbox::from_surface(path, options.immutable, surface.clone());
        let partial = sandbox.query(sql, params, &per_file_opts).await?;

        if merged_columns.is_none() && !partial.columns.is_empty() {
            let mut cols = Vec::with_capacity(partial.columns.len() + 1);
            cols.push("source_file".to_owned());
            cols.extend(partial.columns);
            merged_columns = Some(cols);
        }

        for row in partial.rows {
            if merged_rows.len() >= options.max_rows {
                truncated = true;
                break;
            }
            let label_val = Value::Text {
                value: Text::new(file_label.clone()),
                type_info: None,
            };
            let mut tagged = Vec::with_capacity(row.len() + 1);
            let mut row_bytes = 2_usize.saturating_add(estimate_value_bytes(&label_val));
            tagged.push(label_val);
            for cell in row {
                row_bytes = row_bytes.saturating_add(estimate_value_bytes(&cell));
                tagged.push(cell);
            }
            if !merged_rows.is_empty() && approx_bytes.saturating_add(row_bytes) > options.max_bytes
            {
                truncated = true;
                break;
            }
            approx_bytes = approx_bytes.saturating_add(row_bytes);
            merged_rows.push(tagged);
        }

        // The rows are a prefix: a later file adds none after a cap cut this
        // one.
        if truncated || partial.truncated {
            truncated = true;
            break;
        }
    }

    Ok(SandboxQueryResult {
        columns: merged_columns.unwrap_or_default(),
        rows: merged_rows,
        truncated,
    })
}

/// Validate that `sql` contains exactly one non-empty SQL statement (allowing
/// whitespace, line/block comments, and at most one trailing semicolon).
pub fn validate_single_statement(sql: &str) -> Result<()> {
    let bytes = sql.as_bytes();
    let len = bytes.len();
    let mut pos = 0;
    let mut saw_token = false;
    let mut saw_semicolon = false;

    while pos < len {
        let ch = bytes[pos];
        if ch.is_ascii_whitespace() {
            pos += 1;
            continue;
        }
        if let Some(next_pos) = skip_comment(bytes, pos)? {
            pos = next_pos;
            continue;
        }
        if saw_semicolon {
            return Err(Error::Sandbox(SandboxError::Rejected(
                "multi-statement SQL is not allowed".to_owned(),
            )));
        }
        if ch == b';' {
            if !saw_token {
                return Err(Error::Sandbox(SandboxError::Rejected(
                    "empty SQL statement".to_owned(),
                )));
            }
            saw_semicolon = true;
            pos += 1;
            continue;
        }
        saw_token = true;
        pos = advance_sql_token(bytes, pos);
    }

    if !saw_token {
        return Err(Error::Sandbox(SandboxError::Rejected(
            "empty SQL statement".to_owned(),
        )));
    }
    Ok(())
}

/// Skip a SQL line (`--`) or block (`/* ... */`) comment starting at `pos`.
fn skip_comment(bytes: &[u8], pos: usize) -> Result<Option<usize>> {
    let len = bytes.len();
    if bytes[pos] == b'-' && pos + 1 < len && bytes[pos + 1] == b'-' {
        let mut cursor = pos + 2;
        while cursor < len && bytes[cursor] != b'\n' {
            cursor += 1;
        }
        return Ok(Some(cursor));
    }
    if bytes[pos] == b'/' && pos + 1 < len && bytes[pos + 1] == b'*' {
        let mut cursor = pos + 2;
        while cursor + 1 < len {
            if bytes[cursor] == b'*' && bytes[cursor + 1] == b'/' {
                return Ok(Some(cursor + 2));
            }
            cursor += 1;
        }
        return Err(Error::Sandbox(SandboxError::Rejected(
            "unterminated block comment in SQL".to_owned(),
        )));
    }
    Ok(None)
}

/// Advance past one quoted string/identifier or single SQL byte starting at
/// `pos`.
fn advance_sql_token(bytes: &[u8], pos: usize) -> usize {
    let len = bytes.len();
    let ch = bytes[pos];
    if matches!(ch, b'\'' | b'"' | b'`') {
        let mut cursor = pos + 1;
        while cursor < len {
            if bytes[cursor] == ch {
                if cursor + 1 < len && bytes[cursor + 1] == ch {
                    cursor += 2;
                } else {
                    return cursor + 1;
                }
            } else {
                cursor += 1;
            }
        }
        return len;
    }
    if ch == b'[' {
        let mut cursor = pos + 1;
        while cursor < len {
            if bytes[cursor] == b']' {
                return cursor + 1;
            }
            cursor += 1;
        }
        return len;
    }
    pos + 1
}

/// Common Table Expression (`WITH`) definition extracted from a SQL statement.
#[derive(Debug, Clone, PartialEq, Eq)]
struct CteDef {
    /// Unquoted CTE identifier name as resolved by SQLite.
    name: String,
    /// `true` when defined at parenthesis depth 0 (in scope for the entire
    /// statement, shadowing any unqualified `main` table of the same name).
    top_level: bool,
}

/// Minimal SQL token used to scan `WITH` clauses and CTE names.
enum SqlToken {
    /// Unquoted identifier or keyword.
    Word(String),
    /// Quoted identifier (`"..."`, `` `...` ``, or `[...]`), unescaped.
    QuotedIdent(String),
    /// Opening parenthesis `(`.
    LParen,
    /// Closing parenthesis `)`.
    RParen,
    /// Comma `,`.
    Comma,
    /// String literal or punctuation other than `(`, `)`, `,`.
    Other,
}

/// Extract all Common Table Expression definitions declared by `WITH` clauses
/// anywhere in `sql` (including nested subqueries).
fn extract_cte_defs(sql: &str) -> Result<Vec<CteDef>> {
    let tokens = tokenize_cte_sql(sql)?;
    let mut defs = Vec::new();
    parse_cte_defs(&tokens, 0, &mut defs);
    Ok(defs)
}

/// Tokenize `sql` into coarse tokens for `WITH` clause scanning while ignoring
/// comments and string literals.
fn tokenize_cte_sql(sql: &str) -> Result<Vec<SqlToken>> {
    let bytes = sql.as_bytes();
    let len = bytes.len();
    let mut pos = 0;
    let mut tokens = Vec::new();

    while pos < len {
        let ch = bytes[pos];
        if ch.is_ascii_whitespace() {
            pos += 1;
            continue;
        }
        if let Some(next_pos) = skip_comment(bytes, pos)? {
            pos = next_pos;
            continue;
        }
        if ch == b'\'' {
            pos = advance_sql_token(bytes, pos);
            tokens.push(SqlToken::Other);
            continue;
        }
        if matches!(ch, b'"' | b'`') {
            let (ident, next_pos) = read_quoted_ident(sql, pos, ch);
            tokens.push(SqlToken::QuotedIdent(ident));
            pos = next_pos;
            continue;
        }
        if ch == b'[' {
            let (ident, next_pos) = read_bracketed_ident(sql, pos);
            tokens.push(SqlToken::QuotedIdent(ident));
            pos = next_pos;
            continue;
        }
        if ch.is_ascii_alphabetic() || ch == b'_' {
            let start = pos;
            pos += 1;
            while pos < len
                && (bytes[pos].is_ascii_alphanumeric() || bytes[pos] == b'_' || bytes[pos] == b'$')
            {
                pos += 1;
            }
            tokens.push(SqlToken::Word(sql[start..pos].to_owned()));
            continue;
        }
        tokens.push(match ch {
            b'(' => SqlToken::LParen,
            b')' => SqlToken::RParen,
            b',' => SqlToken::Comma,
            _ => SqlToken::Other,
        });
        pos += 1;
    }

    Ok(tokens)
}

/// Read a double-quoted or backtick-quoted SQL identifier starting at `pos`,
/// unescaping doubled quote characters.
fn read_quoted_ident(sql: &str, pos: usize, quote: u8) -> (String, usize) {
    let bytes = sql.as_bytes();
    let len = bytes.len();
    let mut cursor = pos + 1;
    let mut out = String::new();
    while cursor < len {
        if bytes[cursor] == quote {
            if cursor + 1 < len && bytes[cursor + 1] == quote {
                out.push(quote as char);
                cursor += 2;
            } else {
                return (out, cursor + 1);
            }
        } else {
            let ch = sql[cursor..].chars().next().unwrap_or_default();
            out.push(ch);
            cursor += ch.len_utf8();
        }
    }
    (out, len)
}

/// Read a bracketed `[...]` SQL identifier starting at `pos`.
fn read_bracketed_ident(sql: &str, pos: usize) -> (String, usize) {
    let bytes = sql.as_bytes();
    let len = bytes.len();
    let mut cursor = pos + 1;
    while cursor < len {
        if bytes[cursor] == b']' {
            return (sql[pos + 1..cursor].to_owned(), cursor + 1);
        }
        cursor += 1;
    }
    (sql[pos + 1..len].to_owned(), len)
}

/// Scan `tokens` starting at parenthesis nesting `base_depth` and append every
/// `WITH`-declared [`CteDef`] into `out`.
fn parse_cte_defs(tokens: &[SqlToken], base_depth: usize, out: &mut Vec<CteDef>) {
    let mut idx = 0;
    let mut depth = base_depth;
    while idx < tokens.len() {
        match &tokens[idx] {
            SqlToken::LParen => {
                depth += 1;
                idx += 1;
            }
            SqlToken::RParen => {
                depth = depth.saturating_sub(1);
                idx += 1;
            }
            SqlToken::Word(word) if word.eq_ignore_ascii_case("WITH") => {
                idx = parse_with_clause(tokens, idx + 1, depth, out);
            }
            _ => {
                idx += 1;
            }
        }
    }
}

/// Parse one `WITH [RECURSIVE] cte_1 AS (...), cte_2 AS (...)` clause starting
/// immediately after the `WITH` token, returning the index after the clause.
fn parse_with_clause(
    tokens: &[SqlToken],
    mut idx: usize,
    depth: usize,
    out: &mut Vec<CteDef>,
) -> usize {
    if matches!(
        tokens.get(idx),
        Some(SqlToken::Word(word)) if word.eq_ignore_ascii_case("RECURSIVE")
    ) {
        idx += 1;
    }

    while let Some(name) = token_ident(tokens.get(idx)) {
        idx += 1;

        // Skip optional `(col1, col2, ...)` column list.
        if matches!(tokens.get(idx), Some(SqlToken::LParen)) {
            idx = skip_balanced_parens(tokens, idx);
        }

        if !matches!(
            tokens.get(idx),
            Some(SqlToken::Word(word)) if word.eq_ignore_ascii_case("AS")
        ) {
            break;
        }
        idx += 1;

        out.push(CteDef {
            name: name.to_owned(),
            top_level: depth == 0,
        });

        // Skip optional `[NOT] MATERIALIZED` modifier.
        if matches!(
            tokens.get(idx),
            Some(SqlToken::Word(word)) if word.eq_ignore_ascii_case("NOT")
        ) {
            idx += 1;
        }
        if matches!(
            tokens.get(idx),
            Some(SqlToken::Word(word)) if word.eq_ignore_ascii_case("MATERIALIZED")
        ) {
            idx += 1;
        }

        if !matches!(tokens.get(idx), Some(SqlToken::LParen)) {
            break;
        }
        let body_start = idx + 1;
        let body_end = skip_balanced_parens(tokens, idx);
        if body_end > body_start {
            let inner_end = body_end.saturating_sub(1);
            parse_cte_defs(&tokens[body_start..inner_end], depth + 1, out);
        }
        idx = body_end;

        if matches!(tokens.get(idx), Some(SqlToken::Comma)) {
            idx += 1;
        } else {
            break;
        }
    }

    idx
}

/// Return the identifier text of a `Word` or `QuotedIdent` token.
fn token_ident(token: Option<&SqlToken>) -> Option<&str> {
    match token {
        Some(SqlToken::Word(name) | SqlToken::QuotedIdent(name)) => Some(name.as_str()),
        _ => None,
    }
}

/// Advance from an opening `LParen` at `start` to the token immediately after
/// its matching `RParen` (or `tokens.len()` if unbalanced).
fn skip_balanced_parens(tokens: &[SqlToken], start: usize) -> usize {
    let mut idx = start;
    let mut nested = 0_usize;
    while idx < tokens.len() {
        match tokens[idx] {
            SqlToken::LParen => nested += 1,
            SqlToken::RParen => {
                nested = nested.saturating_sub(1);
                if nested == 0 {
                    return idx + 1;
                }
            }
            _ => {}
        }
        idx += 1;
    }
    tokens.len()
}

/// The pass of a sandbox query that an [`AuthorizerPolicy`] decides for.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
enum Pass {
    /// The names pass. Each `TEMP` view is a stub that reads no table, so no
    /// read that SQLite reports comes from the body of a view of the surface.
    /// The name of a view as the accessor of a read gives no right.
    Names,
    /// The run pass, with the real views. A read whose accessor is an allowed
    /// view is a read of that view.
    Run,
}

/// Authorizer allowlists derived from a [`QuerySurface`] and the active query's
/// `WITH` clauses.
struct AuthorizerPolicy {
    /// The pass that this policy decides for.
    pass: Pass,
    /// Lowercased `TEMP` view names exposed to queries.
    allowed_views: Vec<String>,
    /// Lowercased base table names in `main` allowed for `count(*)` probes.
    count_only_tables: Vec<String>,
    /// Lowercased SQL function names allowed in expressions.
    allowed_functions: Vec<String>,
    /// Lowercased CTE names declared anywhere in the query (used to recognize
    /// SQLite's `trigger_or_view` context during post-flattening probes).
    cte_names: Vec<String>,
    /// Lowercased CTE names safe to authorize for SQLite's unflattened-CTE
    /// empty-column probes (`db_name == None && arg2 == ""`).
    readable_cte_names: Vec<String>,
    /// Lowercased `main` table names already authorized through an allowlisted
    /// `TEMP` view during the active statement prepare.
    view_authorized_tables: Mutex<Vec<String>>,
    /// First authorizer denial observed during the active statement prepare.
    denied: Arc<Mutex<Option<SandboxDenial>>>,
}

impl AuthorizerPolicy {
    /// Compile an [`AuthorizerPolicy`] from `surface`, extracted `cte_defs`,
    /// and persistent `main` table names.
    fn from_surface_for_query(
        surface: &QuerySurface,
        cte_defs: &[CteDef],
        main_tables: &[String],
        denied: Arc<Mutex<Option<SandboxDenial>>>,
        pass: Pass,
    ) -> Self {
        let allowed_views = surface
            .allowed_views
            .iter()
            .map(|name| name.to_ascii_lowercase())
            .collect();
        let count_only_tables = surface
            .count_only_tables
            .iter()
            .map(|name| name.to_ascii_lowercase())
            .collect();
        let allowed_functions = allowed_function_names(surface);
        let mut cte_names = Vec::new();
        let mut readable_cte_names = Vec::new();
        for def in cte_defs {
            let lower = def.name.to_ascii_lowercase();
            if !cte_names.contains(&lower) {
                cte_names.push(lower.clone());
            }
            if (def.top_level || !contains_ascii_ci(main_tables, &def.name))
                && !readable_cte_names.contains(&lower)
            {
                readable_cte_names.push(lower);
            }
        }
        Self {
            pass,
            allowed_views,
            count_only_tables,
            allowed_functions,
            cte_names,
            readable_cte_names,
            view_authorized_tables: Mutex::new(Vec::new()),
            denied,
        }
    }

    /// Record a `main` table name that was explicitly authorized via an
    /// allowlisted `TEMP` view during this prepare.
    fn record_view_authorized_table(&self, table: &str) {
        let mut guard = self
            .view_authorized_tables
            .lock()
            .unwrap_or_else(PoisonError::into_inner);
        if !contains_ascii_ci(&guard, table) {
            guard.push(table.to_ascii_lowercase());
        }
    }

    /// Return `true` if `table` was already authorized via an allowlisted
    /// `TEMP` view during this prepare.
    fn is_view_authorized_table(&self, table: &str) -> bool {
        let guard = self
            .view_authorized_tables
            .lock()
            .unwrap_or_else(PoisonError::into_inner);
        contains_ascii_ci(&guard, table)
    }

    /// Evaluate one SQLite authorizer callback invocation.
    fn authorize(
        &self,
        action: ActionCode,
        arg1: Option<&str>,
        arg2: Option<&str>,
        db_name: Option<&str>,
        trigger_or_view: Option<&str>,
    ) -> AuthResult {
        let decision = match action {
            ActionCode::Select | ActionCode::Recursive => AuthResult::Ok,
            ActionCode::Read => self.authorize_read(arg1, arg2, db_name, trigger_or_view),
            ActionCode::Function => {
                if arg2.is_some_and(|func| contains_ascii_ci(&self.allowed_functions, func)) {
                    AuthResult::Ok
                } else {
                    AuthResult::Deny
                }
            }
            _ => AuthResult::Deny,
        };
        if decision == AuthResult::Deny {
            self.record_denial(action, arg1, arg2, db_name);
        }
        decision
    }

    /// Capture structured metadata for the first denied authorizer callback.
    fn record_denial(
        &self,
        action: ActionCode,
        arg1: Option<&str>,
        arg2: Option<&str>,
        db_name: Option<&str>,
    ) {
        let mut guard = self.denied.lock().unwrap_or_else(PoisonError::into_inner);
        if guard.is_some() {
            return;
        }
        *guard = Some(build_sandbox_denial(action, arg1, arg2, db_name));
    }

    /// Evaluate a `SQLITE_READ` callback, unconditionally denying
    /// `_musq_modules` and `sqlite_*` catalog tables.
    fn authorize_read(
        &self,
        arg1: Option<&str>,
        arg2: Option<&str>,
        db_name: Option<&str>,
        trigger_or_view: Option<&str>,
    ) -> AuthResult {
        if arg1.is_some_and(is_forbidden_catalog_table) {
            return AuthResult::Deny;
        }
        let reading_allowed_temp_view = db_name == Some("temp")
            && arg1.is_some_and(|name| contains_ascii_ci(&self.allowed_views, name));
        // SQLite reports a view that it does not flatten, and of which the
        // statement uses no column, as a read of no column with no schema.
        // The read gives the row count of the view. The body of the view, or
        // of a CTE with its name, has its own reads.
        let counting_allowed_view = db_name.is_none()
            && arg2 == Some("")
            && arg1.is_some_and(|name| contains_ascii_ci(&self.allowed_views, name));
        let reading_builtin_table_func =
            matches!(db_name, Some("main") | None) && arg1.is_some_and(is_builtin_table_function);
        // The names pass gives no right to an accessor. There an accessor
        // with the name of a view is a CTE of the statement, or a view that
        // has no stub.
        let via_allowed_view = self.pass == Pass::Run
            && trigger_or_view.is_some_and(|view| contains_ascii_ci(&self.allowed_views, view));

        if via_allowed_view
            && db_name == Some("main")
            && let Some(table) = arg1
        {
            self.record_view_authorized_table(table);
        }

        let in_outer_or_cte_context = trigger_or_view.is_none()
            || trigger_or_view.is_some_and(|ctx| contains_ascii_ci(&self.cte_names, ctx));
        let reading_cte = db_name.is_none()
            && arg2 == Some("")
            && in_outer_or_cte_context
            && arg1.is_some_and(|name| contains_ascii_ci(&self.readable_cte_names, name));
        let flattened_view_or_count_probe = db_name == Some("main")
            && arg2 == Some("")
            && in_outer_or_cte_context
            && arg1.is_some_and(|table| {
                contains_ascii_ci(&self.count_only_tables, table)
                    || (self.pass == Pass::Run && self.is_view_authorized_table(table))
            });

        if reading_allowed_temp_view
            || counting_allowed_view
            || reading_builtin_table_func
            || via_allowed_view
            || reading_cte
            || flattened_view_or_count_probe
        {
            AuthResult::Ok
        } else {
            AuthResult::Deny
        }
    }
}

/// Combine built-in names and surface additions for authorization and
/// discovery.
fn allowed_function_names(surface: &QuerySurface) -> Vec<String> {
    let mut names: Vec<_> = BUILTIN_ALLOWED_FUNCTIONS
        .iter()
        .map(|name| (*name).to_owned())
        .collect();
    if surface.allowed_functions.is_empty() {
        return names;
    }
    names.extend(
        surface
            .allowed_functions
            .iter()
            .map(|name| name.to_ascii_lowercase()),
    );
    names.sort_unstable();
    names.dedup();
    names
}

/// Return `true` for a built-in allowlisted SQLite table-valued function.
fn is_builtin_table_function(name: &str) -> bool {
    BUILTIN_ALLOWED_TABLE_FUNCTIONS
        .iter()
        .any(|func| func.eq_ignore_ascii_case(name))
}

/// Return `true` for `_musq_modules` or any `sqlite_*` catalog table.
fn is_forbidden_catalog_table(name: &str) -> bool {
    name.eq_ignore_ascii_case("_musq_modules")
        || name
            .as_bytes()
            .get(..7)
            .is_some_and(|head| head.eq_ignore_ascii_case(b"sqlite_"))
}

/// Return `true` if `needle` matches any entry in lowercased `haystack`.
fn contains_ascii_ci(haystack: &[String], needle: &str) -> bool {
    haystack
        .iter()
        .any(|item| item.eq_ignore_ascii_case(needle))
}

/// Schema names inspected on a sandbox connection before attaching the
/// authorizer.
struct SandboxSchemaNames {
    /// Persistent `main` table names (used to distinguish nested CTEs from
    /// unqualified `main` table reads).
    main_tables: Vec<String>,
    /// `TEMP` view names currently defined on the connection.
    temp_views: Vec<String>,
}

/// Run pre-authorizer hooks, create `TEMP` views, reject colliding `main`
/// objects, and enable `PRAGMA query_only = ON`.
async fn install_surface_views(
    conn: &mut Connection,
    surface: &QuerySurface,
    sql_hint: &str,
) -> Result<SandboxSchemaNames> {
    run_prepare_hooks(conn, surface, sql_hint, None).await?;
    create_temp_views(conn, surface).await?;
    let schema = read_surface_names(conn, surface).await?;
    query("PRAGMA query_only = ON").execute(&*conn).await?;
    Ok(schema)
}

/// Run the pre-authorizer hooks of the surface.
///
/// An authorizer that a hook installs governs the hooks only, and the sandbox
/// removes it here. No authorizer governs the trusted steps that follow: the
/// DDL of the views, the checks of the schema, the stubs, and the restore.
/// The sandbox installs its own policy for each compile of the statement and
/// for the run.
///
/// A hook can leave `query_only` on. The trusted steps change the `TEMP`
/// schema, so it is off from here until the sandbox sets it again.
///
/// A hook does not start after `deadline`.
async fn run_prepare_hooks(
    conn: &mut Connection,
    surface: &QuerySurface,
    sql_hint: &str,
    deadline: Option<QueryDeadline>,
) -> Result<()> {
    for hook in &surface.prepare_hooks {
        deadline.map_or(Ok(()), QueryDeadline::check)?;
        hook(conn, sql_hint).await?;
    }
    conn.clear_authorizer().await?;
    query("PRAGMA query_only = OFF").execute(&*conn).await?;
    Ok(())
}

/// Run the hooks, create the views, and start the read transaction of a
/// query.
///
/// The collision check in [`read_surface_names`] reads `main` in the
/// transaction. From that read to the close of the connection, no other
/// connection changes the `main` schema that this connection sees. A hook or
/// the DDL of a view can leave a transaction open, and the query then uses
/// that transaction.
///
/// A connection with `immutable=1` takes no lock and sees no change. There
/// the caller states that no writer changes the file.
async fn open_query_surface(
    conn: &mut Connection,
    surface: &QuerySurface,
    sql_hint: &str,
    deadline: QueryDeadline,
) -> Result<SandboxSchemaNames> {
    run_prepare_hooks(conn, surface, sql_hint, Some(deadline)).await?;
    deadline.check()?;
    create_temp_views(conn, surface).await?;
    if conn.is_autocommit().await? {
        query("BEGIN").execute(&*conn).await?;
    }
    read_surface_names(conn, surface).await
}

/// Create the `TEMP` views of the surface. The connection still accepts a
/// change of its `TEMP` schema.
async fn create_temp_views(conn: &Connection, surface: &QuerySurface) -> Result<()> {
    for ddl in &surface.temp_views {
        if !ddl.trim().is_empty() {
            query(ddl).execute(conn).await?;
        }
    }
    Ok(())
}

/// Read the names of the tables of `main` and of the `TEMP` views. Reject
/// colliding `main` objects and a count-only table that the policy cannot
/// guard.
async fn read_surface_names(
    conn: &Connection,
    surface: &QuerySurface,
) -> Result<SandboxSchemaNames> {
    let main_tables = reject_colliding_main_objects(conn, &surface.allowed_views).await?;
    reject_nameless_columns(conn, &surface.count_only_tables).await?;
    let temp_views: Vec<String> =
        query_as::<(String,)>("SELECT name FROM temp.sqlite_schema WHERE type = 'view'")
            .fetch_all(conn)
            .await?
            .into_iter()
            .map(|(name,)| name)
            .collect();
    Ok(SandboxSchemaNames {
        main_tables,
        temp_views,
    })
}

/// Introspect all allowlisted views on a trusted read-only connection.
async fn introspect_allowed_tables(
    conn: &mut Connection,
    surface: &QuerySurface,
) -> Result<Vec<SandboxTableInfo>> {
    let _schema = install_surface_views(conn, surface, "").await?;
    let mut tables = Vec::with_capacity(surface.allowed_views.len());
    for view_name in &surface.allowed_views {
        if let Some(schema) = introspect_view_schema(conn, surface, view_name).await? {
            tables.push(SandboxTableInfo {
                name: schema.name,
                description: schema.description,
                column_count: schema.columns.len(),
            });
        }
    }
    Ok(tables)
}

/// Introspect one allowlisted view on a trusted read-only connection.
async fn introspect_allowed_schema(
    conn: &mut Connection,
    surface: &QuerySurface,
    allowed_name: &str,
) -> Result<SandboxTableSchema> {
    let _schema = install_surface_views(conn, surface, "").await?;
    introspect_view_schema(conn, surface, allowed_name)
        .await?
        .ok_or_else(|| {
            Error::Sandbox(SandboxError::Rejected(format!(
                "allowlisted view `{allowed_name}` does not exist in temp schema"
            )))
        })
}

/// Read `temp.sqlite_schema` and `PRAGMA temp.table_info(...)` for one
/// allowlisted view on a trusted connection.
async fn introspect_view_schema(
    conn: &Connection,
    surface: &QuerySurface,
    view_name: &str,
) -> Result<Option<SandboxTableSchema>> {
    let entry: Option<(String, String)> = query_as(
        "SELECT name, sql FROM temp.sqlite_schema
         WHERE type = 'view' AND lower(name) = lower(?1)",
    )
    .bind(view_name)
    .fetch_optional(conn)
    .await?;

    let Some((actual_name, sql)) = entry else {
        return Ok(None);
    };

    let pragma_sql = format!("PRAGMA temp.table_info({})", quote_identifier(&actual_name));
    let col_rows = query(&pragma_sql).fetch_all(conn).await?;
    let mut columns = Vec::with_capacity(col_rows.len());
    for row in col_rows {
        let col_name: String = row.get_value("name")?;
        let raw_type: Option<String> = row.get_value("type")?;
        let data_type = raw_type.filter(|ty| !ty.trim().is_empty());
        let description = surface
            .column_description(&actual_name, &col_name)
            .map(ToOwned::to_owned);
        columns.push(SandboxColumnInfo {
            name: col_name,
            data_type,
            description,
        });
    }

    Ok(Some(SandboxTableSchema {
        description: surface
            .view_description(&actual_name)
            .map(ToOwned::to_owned),
        name: actual_name,
        columns,
        sql,
    }))
}

/// One `TEMP` view of a sandbox connection.
#[derive(Debug, Clone, PartialEq, Eq)]
struct ViewShape {
    /// Name of the view.
    name: String,
    /// Text of the view in `temp.sqlite_schema`.
    sql: String,
    /// Column names in order. `None` for a view that SQLite cannot resolve:
    /// such a view gets no stub, and no statement can read it.
    columns: Option<Vec<String>>,
}

/// Read the name and the text of each `TEMP` view of a trusted connection in
/// name order.
async fn temp_view_texts(conn: &Connection) -> Result<Vec<(String, String)>> {
    query_as("SELECT name, sql FROM temp.sqlite_schema WHERE type = 'view' ORDER BY name")
        .fetch_all(conn)
        .await
}

/// Split the `TEMP` views into the views whose names the text of the
/// statement holds, and the other views.
///
/// The match is a help for speed and can be wrong. A statement can name a
/// view in a spelling that the match does not find, and can hold the name of
/// a view that it does not read.
fn split_named_views(sql: &str, views: Vec<(String, String)>) -> [Vec<(String, String)>; 2] {
    let text = sql.to_ascii_lowercase();
    let (named, other) = views
        .into_iter()
        .partition(|(name, _)| text.contains(&name.to_ascii_lowercase()));
    [named, other]
}

/// Read the column names of the given `TEMP` views of a trusted connection.
async fn view_shapes(conn: &Connection, views: Vec<(String, String)>) -> Result<Vec<ViewShape>> {
    let mut shapes = Vec::with_capacity(views.len());
    for (name, sql) in views {
        let pragma = format!("PRAGMA temp.table_info({})", quote_identifier(&name));
        let rows = match query(&pragma).fetch_all(conn).await {
            Ok(rows) => rows,
            // SQLite cannot resolve the view. Each other failure is an error.
            Err(Error::Sqlite(error)) if error.primary == PrimaryErrCode::Error => Vec::new(),
            Err(error) => return Err(error),
        };
        let mut columns = Vec::new();
        for row in rows {
            columns.push(row.get_value::<String>("name")?);
        }
        shapes.push(ViewShape {
            name,
            sql,
            columns: (!columns.is_empty()).then_some(columns),
        });
    }
    Ok(shapes)
}

/// Drop the given `TEMP` views of a trusted connection, or their stubs.
async fn drop_views(conn: &Connection, views: &[ViewShape]) -> Result<()> {
    let ddl: String = views
        .iter()
        .map(|view| {
            format!(
                "DROP VIEW IF EXISTS temp.{};\n",
                quote_identifier(&view.name)
            )
        })
        .collect();
    if !ddl.is_empty() {
        query(&ddl).execute(conn).await?;
    }
    Ok(())
}

/// Return the statement that creates the stub of one view: a `TEMP` view of
/// the same name and column names that reads no table.
fn stub_view_ddl(name: &str, columns: &[String]) -> String {
    let names: Vec<String> = columns
        .iter()
        .map(|column| quote_identifier(column))
        .collect();
    let values = vec!["NULL"; columns.len()];
    format!(
        "CREATE TEMP VIEW {}({}) AS SELECT {};\n",
        quote_identifier(name),
        names.join(", "),
        values.join(", ")
    )
}

/// Replace each of `views` by its stub, and check that the stubs have the
/// names and the column names of the views.
async fn replace_views_with_stubs(conn: &Connection, views: &[ViewShape]) -> Result<()> {
    drop_views(conn, views).await?;
    let mut ddl = String::new();
    let mut stubs = Vec::new();
    for view in views {
        if let Some(columns) = &view.columns {
            ddl.push_str(&stub_view_ddl(&view.name, columns));
            stubs.push((view.name.clone(), String::new()));
        }
    }
    if !ddl.is_empty() {
        query(&ddl).execute(conn).await?;
    }
    let stubs = view_shapes(conn, stubs).await?;
    check_stub_shapes(views, &stubs)
}

/// Check that the stubs are the views with a column list, with the same
/// column names in the same order.
fn check_stub_shapes(views: &[ViewShape], stubs: &[ViewShape]) -> Result<()> {
    let outline = |shapes: &'_ [ViewShape]| -> Vec<(String, Vec<String>)> {
        shapes
            .iter()
            .filter_map(|shape| Some((shape.name.clone(), shape.columns.clone()?)))
            .collect()
    };
    if stubs.iter().all(|stub| stub.columns.is_some()) && outline(views) == outline(stubs) {
        Ok(())
    } else {
        Err(Error::Sandbox(SandboxError::Rejected(
            "a stub of a sandbox view does not have the columns of its view".to_owned(),
        )))
    }
}

/// Return the statement that creates a `TEMP` view again from its text in
/// `temp.sqlite_schema`, which SQLite starts with `CREATE VIEW` and the name.
fn temp_view_ddl(view: &ViewShape) -> Result<String> {
    let definition = view.sql.strip_prefix("CREATE VIEW ").ok_or_else(|| {
        Error::Sandbox(SandboxError::Rejected(format!(
            "the stored text of sandbox view `{}` does not start with `CREATE VIEW`",
            view.name
        )))
    })?;
    // The line break ends a line comment at the end of the text.
    Ok(format!("CREATE TEMP VIEW {definition}\n;\n"))
}

/// Replace the stubs of `stubbed` by the views, and check that the `TEMP`
/// views again have the names and the texts of `before`. The same texts over
/// the same `main` schema give the same views.
async fn restore_views(
    conn: &Connection,
    stubbed: &[ViewShape],
    before: &[(String, String)],
) -> Result<()> {
    drop_views(conn, stubbed).await?;
    let mut ddl = String::new();
    for view in stubbed {
        ddl.push_str(&temp_view_ddl(view)?);
    }
    if !ddl.is_empty() {
        query(&ddl).execute(conn).await?;
    }
    if temp_view_texts(conn).await? == before {
        Ok(())
    } else {
        Err(Error::Sandbox(SandboxError::Rejected(
            "the sandbox views are not the same after the names pass".to_owned(),
        )))
    }
}

/// The SQLite limits that bound the statement of a sandbox query.
#[derive(Debug, Clone, Copy)]
struct StatementLimits {
    /// `SQLITE_LIMIT_LENGTH`.
    length: u32,
    /// `SQLITE_LIMIT_SQL_LENGTH`.
    sql_length: u32,
    /// `SQLITE_LIMIT_EXPR_DEPTH`.
    expr_depth: u32,
    /// `SQLITE_LIMIT_COMPOUND_SELECT`.
    compound_select: u32,
}

impl StatementLimits {
    /// Return the limits of `options`.
    fn of(options: &SandboxQueryOptions) -> Self {
        Self {
            length: options.limit_length,
            sql_length: options.limit_sql_length,
            expr_depth: options.limit_expr_depth,
            compound_select: options.limit_compound_select,
        }
    }

    /// Set these limits on `conn` and return the limits that it had.
    async fn set(self, conn: &Connection) -> Result<Self> {
        Ok(Self {
            length: conn.set_limit(SqliteLimit::Length, self.length).await?,
            sql_length: conn
                .set_limit(SqliteLimit::SqlLength, self.sql_length)
                .await?,
            expr_depth: conn
                .set_limit(SqliteLimit::ExprDepth, self.expr_depth)
                .await?,
            compound_select: conn
                .set_limit(SqliteLimit::CompoundSelect, self.compound_select)
                .await?,
        })
    }
}

/// Install `policy` as the authorizer and compile `sql`.
///
/// The outer error is a failure of a trusted step. The inner result is the
/// verdict of the policy and of SQLite on the statement: the result column
/// names, or the refusal as SQLite gave it. SQLite counts the statements, and
/// a text with more or fewer than one statement is a refusal. A compile that
/// would start at or after the deadline is a timeout.
async fn compile_one_statement(
    conn: &Connection,
    policy: AuthorizerPolicy,
    sql: &str,
    last_denial: &Arc<Mutex<Option<SandboxDenial>>>,
    deadline: QueryDeadline,
) -> Result<Result<Vec<String>>> {
    deadline.check()?;
    conn.set_authorizer(move |action, arg1, arg2, db_name, trigger_or_view| {
        policy.authorize(action, arg1, arg2, db_name, trigger_or_view)
    })
    .await?;
    clear_denial(last_denial);
    Ok(match conn.prepare_described(sql).await {
        Ok(prepared) if prepared.statements == 1 => Ok(prepared.columns),
        Ok(_) => Err(Error::Sandbox(SandboxError::Rejected(
            "multi-statement SQL is not allowed".to_owned(),
        ))),
        Err(err) => Err(err),
    })
}

/// Install `policy` as the authorizer, compile `sql`, and return the result
/// column names. A text with more or fewer than one statement is an error.
async fn prepare_one_statement(
    conn: &Connection,
    policy: AuthorizerPolicy,
    sql: &str,
    last_denial: &Arc<Mutex<Option<SandboxDenial>>>,
    deadline: QueryDeadline,
) -> Result<Vec<String>> {
    compile_one_statement(conn, policy, sql, last_denial, deadline)
        .await?
        .map_err(|err| map_sandbox_error(err, last_denial, deadline))
}

/// Give a stub to each of `views`, and compile the statement under the policy
/// of the names pass.
///
/// The limits bound the statement, not the views of the surface, so they hold
/// only while the statement compiles.
///
/// The inner result is the verdict of the policy and of SQLite on the
/// statement, with the refusal as SQLite gave it. The outer error is a failure
/// of a trusted step, such as a stub that the connection did not take. After
/// it the connection is not usable.
async fn try_names_pass(
    conn: &Connection,
    policy: AuthorizerPolicy,
    sql: &str,
    last_denial: &Arc<Mutex<Option<SandboxDenial>>>,
    options: &SandboxQueryOptions,
    deadline: QueryDeadline,
    views: &[ViewShape],
) -> Result<Result<()>> {
    replace_views_with_stubs(conn, views).await?;
    let unbounded = StatementLimits::of(options).set(conn).await?;
    let compiled = compile_one_statement(conn, policy, sql, last_denial, deadline).await;
    conn.clear_authorizer().await?;
    unbounded.set(conn).await?;
    Ok(compiled?.map(|_columns| ()))
}

/// Return whether stubs for more views can turn `refusal`, the refusal of the
/// first try of the names pass, into an approval.
///
/// A view that keeps its body makes reads that the policy of the names pass
/// refuses, and SQLite then fails the compile with `SQLITE_AUTH`. Each other
/// refusal does not depend on the stubs: an interruption, a limit of the
/// statement, a name that SQLite cannot resolve, and a count of statements
/// other than one. The stubs have the names and the columns of the views, and
/// the run pass compiles the views with their bodies under the same limits.
fn stubs_can_resolve(refusal: &Error) -> bool {
    refusal
        .as_sqlite()
        .is_some_and(|sqlite| sqlite.primary == PrimaryErrCode::Auth)
}

/// Run the names pass, in one try or two, and restore the views.
///
/// The first try gives a stub to each view whose name the text of the
/// statement holds. When SQLite refuses to compile the statement there, the
/// second try gives a stub to each view, and its result is the result of the
/// names pass. Each other refusal is the result of the first try. Both tries
/// end by one deadline.
async fn check_names(
    conn: &Connection,
    policy: &impl Fn(Pass) -> AuthorizerPolicy,
    sql: &str,
    last_denial: &Arc<Mutex<Option<SandboxDenial>>>,
    options: &SandboxQueryOptions,
    deadline: QueryDeadline,
) -> Result<()> {
    let before = temp_view_texts(conn).await?;
    let [named, other] = split_named_views(sql, before.clone());
    let mut stubbed = view_shapes(conn, named).await?;
    let mut names_pass = try_names_pass(
        conn,
        policy(Pass::Names),
        sql,
        last_denial,
        options,
        deadline,
        &stubbed,
    )
    .await?;
    if names_pass.as_ref().is_err_and(stubs_can_resolve) && !other.is_empty() {
        stubbed.extend(view_shapes(conn, other).await?);
        names_pass = try_names_pass(
            conn,
            policy(Pass::Names),
            sql,
            last_denial,
            options,
            deadline,
            &stubbed,
        )
        .await?;
    }
    // A refusal leaves the stubs and the read transaction: the caller closes
    // the connection on each error.
    names_pass.map_err(|err| map_sandbox_error(err, last_denial, deadline))?;
    restore_views(conn, &stubbed, &before).await
}

/// Run one statement on a fresh sandbox connection within `options` bounds,
/// and close the connection.
///
/// The connection is closed on each path, so a connection that a failed step
/// left with stubs, or without a view, runs no statement.
async fn execute_on_sandbox_conn(
    mut conn: Connection,
    surface: &QuerySurface,
    sql: &str,
    params: &BTreeMap<String, Value>,
    options: &SandboxQueryOptions,
    deadline: QueryDeadline,
) -> Result<SandboxQueryResult> {
    let outcome = query_in_two_passes(&mut conn, surface, sql, params, options, deadline).await;
    // The deadline can also interrupt a trusted step. An interruption before
    // the deadline has another cause, and stays as it is.
    let outcome = outcome.map_err(|err| map_interruption(err, deadline));
    // The close waits for the worker, which can read ahead of the last row.
    conn.close().await.ok();
    outcome.and_then(|result| deadline.check().map(|()| result))
}

/// Check one statement in the names pass, then run it in the run pass.
///
/// The names pass proves that the text of the statement itself reads no table
/// outside the `TEMP` views, except the count of a count-only table. The run
/// pass has the policy of the surface, so each read of such a table there
/// comes from the body of a real view.
///
/// For the names pass, a stub replaces a `TEMP` view: a view of the same
/// name and column names that reads no table. SQLite then compiles the
/// statement, and the policy refuses each read that the name of a view as the
/// accessor would permit in the run pass. SQLite parses the statement and
/// resolves its names, so no spelling of a name differs between the check and
/// the use.
///
/// A stub is a help for the statement, and not the guard. The policy of the
/// names pass gives no right to a read that the body of a view makes. So a
/// view that keeps its body in the names pass can cause a refusal, and never
/// an approval. The first try of the names pass gives a stub only to each
/// view whose name the text of the statement holds, because the stubs cost
/// time. That match can be wrong: when the first try fails, the second try
/// gives a stub to each view, and its result is the result of the names pass.
///
/// The two passes resolve each name alike, because:
///
/// - They use one connection, with one set of functions. The hooks of the
///   surface run once, before the names pass.
/// - One read transaction holds the `main` schema from the collision check to
///   the last row. [`open_query_surface`] starts it, and the run pass refuses
///   to start without it.
/// - The stubs have the names and the column names of their views.
///   [`replace_views_with_stubs`] checks this, and [`restore_views`] checks
///   that the views are again what they were.
/// - The names pass compiles the statement and does not run it, and each policy
///   refuses a statement that is not a read. So the statement creates and
///   attaches nothing between the passes.
/// - SQLite counts the statements of the text in each pass, and each pass
///   compiles each statement that the run can reach.
///
/// One deadline bounds the query: the hooks, the trusted steps, each compile
/// of the statement, and the run. The connection must have a statement
/// timeout, which enforces it in each statement. The sandbox also checks it
/// before each step and after each row, because a statement checks it only
/// at an interval of its operations. The deadline does not interrupt a hook
/// that waits: the hooks are code of the caller.
///
/// On an error the connection can hold stubs in place of views. The caller
/// must close it.
async fn query_in_two_passes(
    conn: &mut Connection,
    surface: &QuerySurface,
    sql: &str,
    params: &BTreeMap<String, Value>,
    options: &SandboxQueryOptions,
    deadline: QueryDeadline,
) -> Result<SandboxQueryResult> {
    conn.set_deadline(deadline.at).await?;
    deadline.check()?;
    let last_denial: Arc<Mutex<Option<SandboxDenial>>> = Arc::new(Mutex::new(None));

    // The trusted steps change the `TEMP` schema with `query_only` off. From
    // their end `query_only` is on, also when one of them fails. The failure
    // of a step is the error, also when the restore fails after it.
    let checked = check_statement(conn, surface, sql, &last_denial, options, deadline).await;
    let restored = restore_query_only(conn).await;
    let (schema, cte_defs) = checked?;
    restored?;

    if conn.is_autocommit().await? {
        return Err(Error::Sandbox(SandboxError::Rejected(
            "the read transaction of the sandbox query ended before the run".to_owned(),
        )));
    }
    StatementLimits::of(options).set(conn).await?;
    let policy = AuthorizerPolicy::from_surface_for_query(
        surface,
        &cte_defs,
        &schema.main_tables,
        Arc::clone(&last_denial),
        Pass::Run,
    );
    let columns = prepare_one_statement(conn, policy, sql, &last_denial, deadline).await?;

    let mut stmt = query(sql);
    for (name, val) in params {
        stmt = stmt.try_bind_named(name, val.clone())?;
    }

    clear_denial(&last_denial);
    let mut stream = stmt.fetch(&*conn);
    let mut rows: Vec<Vec<Value>> = Vec::with_capacity(options.max_rows.min(1024));
    let mut approx_bytes = 0_usize;
    let mut truncated = false;

    while let Some(row) = stream
        .try_next()
        .await
        .map_err(|err| map_sandbox_error(err, &last_denial, deadline))?
    {
        deadline.check()?;
        if rows.len() >= options.max_rows {
            truncated = true;
            break;
        }
        let mut row_values = Vec::with_capacity(row.len());
        let mut row_bytes = 2_usize;
        for col_idx in 0..row.len() {
            let val: Value = row.get_value_idx(col_idx)?;
            row_bytes = row_bytes.saturating_add(estimate_value_bytes(&val));
            row_values.push(val);
        }
        if !rows.is_empty() && approx_bytes.saturating_add(row_bytes) > options.max_bytes {
            truncated = true;
            break;
        }
        approx_bytes = approx_bytes.saturating_add(row_bytes);
        rows.push(row_values);
    }
    deadline.check()?;

    Ok(SandboxQueryResult {
        columns,
        rows,
        truncated,
    })
}

/// Run the trusted steps of a query: open the surface, check the CTE names,
/// and check the statement in the names pass. Return the schema names and the
/// CTEs of the statement.
///
/// The hooks can leave `query_only` on, and these steps turn it off. The
/// caller turns it on again after them, on each path.
async fn check_statement(
    conn: &mut Connection,
    surface: &QuerySurface,
    sql: &str,
    last_denial: &Arc<Mutex<Option<SandboxDenial>>>,
    options: &SandboxQueryOptions,
    deadline: QueryDeadline,
) -> Result<(SandboxSchemaNames, Vec<CteDef>)> {
    let schema = open_query_surface(conn, surface, sql, deadline).await?;
    let cte_defs = extract_cte_defs(sql)?;
    reject_colliding_cte_names(&cte_defs, &surface.allowed_views, &schema.temp_views)?;
    conn.set_limit(SqliteLimit::Attached, 0).await?;
    let policy = |pass| {
        AuthorizerPolicy::from_surface_for_query(
            surface,
            &cte_defs,
            &schema.main_tables,
            Arc::clone(last_denial),
            pass,
        )
    };
    check_names(conn, &policy, sql, last_denial, options, deadline).await?;
    Ok((schema, cte_defs))
}

/// Turn `query_only` on after the trusted steps. A hook can leave an
/// authorizer that refuses the pragma, so the authorizer goes first.
async fn restore_query_only(conn: &Connection) -> Result<()> {
    conn.clear_authorizer().await?;
    query("PRAGMA query_only = ON").execute(conn).await?;
    Ok(())
}

/// The deadline of one sandbox query.
#[derive(Debug, Clone, Copy)]
struct QueryDeadline {
    /// The deadline, or `None` when it is after the last `Instant`.
    at: Option<Instant>,
    /// The timeout of the query, for the message of a timeout.
    timeout: Duration,
}

impl QueryDeadline {
    /// Return the deadline of a query of `timeout` that starts now.
    fn start(timeout: Duration) -> Self {
        Self {
            at: Instant::now().checked_add(timeout),
            timeout,
        }
    }

    /// Return whether the deadline passed.
    fn passed(self) -> bool {
        self.at.is_some_and(|at| Instant::now() >= at)
    }

    /// Refuse a step that would start at or after the deadline.
    fn check(self) -> Result<()> {
        if self.passed() {
            Err(timeout_error(self.timeout))
        } else {
            Ok(())
        }
    }
}

/// Reject CTE names that collide with an allowlisted or `TEMP` sandbox view
/// (which would spoof SQLite's `trigger_or_view` authorizer context) or with a
/// built-in table-valued function such as `json_each` or `json_tree`.
fn reject_colliding_cte_names(
    cte_defs: &[CteDef],
    allowed_views: &[String],
    temp_views: &[String],
) -> Result<()> {
    for def in cte_defs {
        if contains_ascii_ci(allowed_views, &def.name) || contains_ascii_ci(temp_views, &def.name) {
            return Err(Error::Sandbox(SandboxError::Rejected(format!(
                "CTE `{}` collides with a sandbox view",
                def.name
            ))));
        }
        if is_forbidden_catalog_table(&def.name) {
            return Err(Error::Sandbox(SandboxError::Rejected(format!(
                "CTE `{}` collides with a forbidden catalog table",
                def.name
            ))));
        }
        if is_builtin_table_function(&def.name) {
            return Err(Error::Sandbox(SandboxError::Rejected(format!(
                "CTE `{}` collides with a built-in table function",
                def.name
            ))));
        }
    }
    Ok(())
}

/// Reject execution when `main.sqlite_schema` defines a persistent view whose
/// name collides with an allowlisted `TEMP` view (which could spoof
/// `trigger_or_view`), or a table or view whose name collides with a built-in
/// table-valued function such as `json_each` or `json_tree`.
///
/// Returns the names of persistent tables in `main.sqlite_schema`.
async fn reject_colliding_main_objects(
    conn: &Connection,
    allowed_views: &[String],
) -> Result<Vec<String>> {
    let main_objects: Vec<(String, String)> =
        query_as("SELECT type, name FROM main.sqlite_schema WHERE type IN ('table', 'view')")
            .fetch_all(conn)
            .await?;
    let mut main_tables = Vec::new();
    for (obj_type, obj_name) in main_objects {
        if obj_type == "view" && contains_ascii_ci(allowed_views, &obj_name) {
            return Err(Error::Sandbox(SandboxError::Rejected(format!(
                "main schema contains view `{obj_name}` colliding with sandbox TEMP view"
            ))));
        }
        if is_builtin_table_function(&obj_name) {
            return Err(Error::Sandbox(SandboxError::Rejected(format!(
                "main schema contains {obj_type} `{obj_name}` colliding with built-in table function"
            ))));
        }
        if obj_type == "table" {
            main_tables.push(obj_name);
        }
    }
    Ok(main_tables)
}

/// Refuse a count-only table that has a column with an empty name.
///
/// A count reads no column of its table, and SQLite reports that read with an
/// empty column name. The read of a column that has an empty name looks the
/// same, so the policy cannot refuse it. The refusal is for the surface: no
/// query of it runs, also one that does not read the table.
async fn reject_nameless_columns(conn: &Connection, count_only_tables: &[String]) -> Result<()> {
    for table in count_only_tables {
        // A table of `main` can take the name of the table-valued pragma, so
        // this is the statement form.
        let pragma = format!("PRAGMA main.table_xinfo({})", quote_identifier(table));
        let mut nameless = false;
        for row in query(&pragma).fetch_all(conn).await? {
            nameless |= row.get_value::<String>("name")?.is_empty();
        }
        if nameless {
            return Err(Error::Sandbox(SandboxError::Rejected(format!(
                "count-only table `{table}` has a column with an empty name"
            ))));
        }
    }
    Ok(())
}

/// Convert an optional non-empty SQLite authorizer string into an owned
/// [`String`].
fn non_empty_str(value: Option<&str>) -> Option<String> {
    value.filter(|s| !s.is_empty()).map(ToOwned::to_owned)
}

/// Build a [`SandboxDenial`] from one denied SQLite authorizer callback.
fn build_sandbox_denial(
    action: ActionCode,
    arg1: Option<&str>,
    arg2: Option<&str>,
    db_name: Option<&str>,
) -> SandboxDenial {
    let (table_name, column_name, function_name) = match action {
        ActionCode::Function => (None, None, non_empty_str(arg2)),
        ActionCode::Read | ActionCode::Update => (non_empty_str(arg1), non_empty_str(arg2), None),
        ActionCode::CreateIndex
        | ActionCode::DropIndex
        | ActionCode::CreateTempIndex
        | ActionCode::DropTempIndex
        | ActionCode::CreateTrigger
        | ActionCode::DropTrigger
        | ActionCode::CreateTempTrigger
        | ActionCode::DropTempTrigger => (non_empty_str(arg2), None, None),
        ActionCode::Insert
        | ActionCode::Delete
        | ActionCode::CreateTable
        | ActionCode::DropTable
        | ActionCode::CreateTempTable
        | ActionCode::DropTempTable
        | ActionCode::CreateView
        | ActionCode::DropView
        | ActionCode::CreateTempView
        | ActionCode::DropTempView
        | ActionCode::AlterTable
        | ActionCode::Analyze
        | ActionCode::Reindex
        | ActionCode::CreateVtable
        | ActionCode::DropVtable
        | ActionCode::Copy => (non_empty_str(arg1), None, None),
        ActionCode::Pragma
        | ActionCode::Attach
        | ActionCode::Detach
        | ActionCode::Transaction
        | ActionCode::Savepoint
        | ActionCode::Select
        | ActionCode::Recursive
        | ActionCode::Unknown(_) => (None, None, None),
    };
    SandboxDenial {
        action,
        db_name: non_empty_str(db_name),
        table_name,
        column_name,
        function_name,
        message: String::new(),
    }
}

/// Reset any previously captured authorizer denial before preparing SQL.
fn clear_denial(slot: &Mutex<Option<SandboxDenial>>) {
    *slot.lock().unwrap_or_else(PoisonError::into_inner) = None;
}

/// Take the captured authorizer denial, if any.
fn take_denial(slot: &Mutex<Option<SandboxDenial>>) -> Option<SandboxDenial> {
    slot.lock().unwrap_or_else(PoisonError::into_inner).take()
}

/// Format a sandbox query timeout as a compact seconds string (for example
/// `5s` or `0.025s`).
fn format_timeout_seconds(timeout: Duration) -> String {
    let secs = timeout.as_secs();
    let nanos = timeout.subsec_nanos();
    if nanos == 0 {
        return format!("{secs}s");
    }
    let frac = if nanos.is_multiple_of(1_000_000) {
        format!("{:03}", timeout.subsec_millis())
    } else {
        format!("{nanos:09}")
    };
    format!("{secs}.{}s", frac.trim_end_matches('0'))
}

/// Map SQLite sandbox enforcement errors to typed [`SandboxError`] variants.
fn map_sandbox_error(
    err: Error,
    last_denial: &Mutex<Option<SandboxDenial>>,
    deadline: QueryDeadline,
) -> Error {
    if let Some(sqlite) = err.as_sqlite() {
        if sqlite.primary == PrimaryErrCode::Auth || sqlite.message.contains("not authorized") {
            if let Some(mut denial) = take_denial(last_denial) {
                denial.message = sqlite.message.clone();
                return Error::Sandbox(SandboxError::Denied(Box::new(denial)));
            }
            return Error::Sandbox(SandboxError::Rejected(sqlite.message.clone()));
        }
        if sqlite.primary == PrimaryErrCode::TooBig
            || sqlite.message.contains("too large")
            || sqlite.message.contains("too many terms")
        {
            return Error::Sandbox(SandboxError::LimitExceeded(sqlite.message.clone()));
        }
    }
    map_interruption(err, deadline)
}

/// Return an interruption after the deadline as a timeout, and each other
/// error as it is. An interruption before the deadline has another cause.
fn map_interruption(err: Error, deadline: QueryDeadline) -> Error {
    match err.as_sqlite() {
        Some(sqlite) if sqlite.primary == PrimaryErrCode::Interrupt && deadline.passed() => {
            timeout_error(deadline.timeout)
        }
        _ => err,
    }
}

/// Return the error of a query that ran out of `timeout`.
fn timeout_error(timeout: Duration) -> Error {
    Error::Sandbox(SandboxError::Timeout(format!(
        "query timed out after {}",
        format_timeout_seconds(timeout)
    )))
}

/// Estimate output byte contribution of one [`Value`] for output capping.
fn estimate_value_bytes(value: &Value) -> usize {
    match value {
        Value::Null { .. } => 4,
        Value::Integer { .. } | Value::Double { .. } => 12,
        Value::Text { value, .. } => value.as_bytes().len().saturating_add(2),
        Value::Blob { value, .. } => value.len().saturating_mul(2).saturating_add(2),
    }
}

/// Convert a [`Value`] to a [`serde_json::Value`] (blobs rendered as lowercase
/// hex).
#[cfg(feature = "json")]
#[cfg_attr(docsrs, doc(cfg(feature = "json")))]
#[must_use]
pub fn value_to_json(value: &Value) -> JsonValue {
    match value {
        Value::Null { .. } => JsonValue::Null,
        Value::Integer { value, .. } => JsonValue::Number(JsonNumber::from(*value)),
        Value::Double { value, .. } => {
            JsonNumber::from_f64(*value).map_or(JsonValue::Null, JsonValue::Number)
        }
        Value::Text { value, .. } => JsonValue::String(value.as_str().to_owned()),
        Value::Blob { value, .. } => JsonValue::String(encode_hex(value.as_ref())),
    }
}

/// Convert named JSON SQL parameters (`null`, `bool`, number, or string) into
/// [`Value`] bindings for [`ReadOnlySandbox::query`] or [`fleet_query`].
#[cfg(feature = "json")]
#[cfg_attr(docsrs, doc(cfg(feature = "json")))]
pub fn json_params_to_values(
    params: &BTreeMap<String, JsonValue>,
) -> Result<BTreeMap<String, Value>> {
    let mut out = BTreeMap::new();
    for (name, val) in params {
        let converted = match val {
            JsonValue::Null => Value::Null { type_info: None },
            JsonValue::Bool(flag) => Value::Integer {
                value: i64::from(*flag),
                type_info: None,
            },
            JsonValue::Number(num) => {
                if let Some(int_val) = num.as_i64() {
                    Value::Integer {
                        value: int_val,
                        type_info: None,
                    }
                } else if let Some(float_val) = num.as_f64() {
                    Value::Double {
                        value: float_val,
                        type_info: None,
                    }
                } else {
                    return Err(Error::Sandbox(SandboxError::InvalidParameter(format!(
                        "SQL parameter `{name}` has unsupported numeric value"
                    ))));
                }
            }
            JsonValue::String(text) => Value::Text {
                value: Text::new(text.clone()),
                type_info: None,
            },
            JsonValue::Array(_) | JsonValue::Object(_) => {
                return Err(Error::Sandbox(SandboxError::InvalidParameter(format!(
                    "SQL parameter `{name}` must be string, number, boolean, or null"
                ))));
            }
        };
        out.insert(name.clone(), converted);
    }
    Ok(out)
}

/// Encode bytes as lowercase hexadecimal.
#[cfg(feature = "json")]
fn encode_hex(bytes: &[u8]) -> String {
    const HEX: &[u8; 16] = b"0123456789abcdef";
    let mut out = String::with_capacity(bytes.len() * 2);
    for &byte in bytes {
        out.push(HEX[usize::from(byte >> 4)] as char);
        out.push(HEX[usize::from(byte & 0x0f)] as char);
    }
    out
}

#[cfg(test)]
mod tests {
    use std::{
        collections::BTreeMap,
        sync::{
            Arc, Mutex,
            atomic::{AtomicBool, AtomicUsize, Ordering},
        },
        thread,
        time::{Duration, Instant},
    };

    use libsqlite3_sys::{SQLITE_AUTH, SQLITE_ERROR, SQLITE_INTERRUPT, SQLITE_TOOBIG};

    use super::{
        AuthorizerPolicy, CteDef, DEFAULT_SANDBOX_TIMEOUT, Pass, QueryDeadline, QuerySurface,
        ReadOnlySandbox, SandboxQueryOptions, SandboxQueryResult, ViewShape, check_names,
        check_stub_shapes, execute_on_sandbox_conn, extract_cte_defs, introspect_allowed_tables,
        open_query_surface, query_in_two_passes, replace_views_with_stubs, restore_views,
        split_named_views, stubs_can_resolve, temp_view_texts, try_names_pass,
        validate_single_statement, view_shapes,
    };
    use crate::{
        ActionCode, AuthResult, Connection, Error, FunctionFlags, JournalMode, Musq, SandboxError,
        SqliteError, Value, error::PrimaryErrCode, query,
    };

    #[test]
    fn single_statement_validator_accepts_one_and_rejects_multi() {
        assert!(validate_single_statement("SELECT 1").is_ok());
        assert!(validate_single_statement("  SELECT ';' FROM v_a; -- trailing ").is_ok());
        assert!(validate_single_statement("/* ok */ SELECT [a;b] FROM v_a /* ; */ ;").is_ok());
        assert!(validate_single_statement("").is_err());
        assert!(validate_single_statement("   ;  ").is_err());
        assert!(validate_single_statement("SELECT 1; SELECT 2").is_err());
        assert!(validate_single_statement("SELECT 1; DROP TABLE a_items").is_err());
        assert!(validate_single_statement("/* unclosed").is_err());
    }

    #[tokio::test]
    async fn empty_result_preserves_column_names() -> anyhow::Result<()> {
        let conn = Connection::connect_with(&sandbox_musq()).await?;
        query("CREATE TABLE items (id INTEGER PRIMARY KEY, name TEXT NOT NULL)")
            .execute(&conn)
            .await?;

        let surface = QuerySurface::new()
            .with_temp_view("CREATE TEMP VIEW v_items AS SELECT id, name FROM main.items;")
            .with_allowed_view("v_items");

        let res = execute_now(
            conn,
            &surface,
            "SELECT id, name AS label, lower(name) AS lower_name FROM v_items WHERE id < 0",
            &BTreeMap::new(),
            &SandboxQueryOptions::new(),
        )
        .await?;

        assert!(!res.truncated);
        assert!(res.rows.is_empty());
        assert_eq!(res.columns, ["id", "label", "lower_name"]);
        Ok(())
    }

    /// The options of a test connection of the sandbox, which has a statement
    /// timeout as each sandbox connection has.
    fn sandbox_musq() -> Musq {
        Musq::new().statement_timeout(DEFAULT_SANDBOX_TIMEOUT)
    }

    /// Run `sql` on `conn` as the sandbox does, with a deadline from now.
    async fn execute_now(
        conn: Connection,
        surface: &QuerySurface,
        sql: &str,
        params: &BTreeMap<String, Value>,
        options: &SandboxQueryOptions,
    ) -> crate::Result<SandboxQueryResult> {
        let deadline = QueryDeadline::start(options.timeout);
        execute_on_sandbox_conn(conn, surface, sql, params, options, deadline).await
    }

    /// Open a connection with one table and the `TEMP` views of `ddl`.
    async fn conn_with_views(ddl: &str) -> anyhow::Result<Connection> {
        let conn = Connection::connect_with(&sandbox_musq()).await?;
        query("CREATE TABLE items (id INTEGER PRIMARY KEY, name TEXT NOT NULL)")
            .execute(&conn)
            .await?;
        query(ddl).execute(&conn).await?;
        Ok(conn)
    }

    /// Views with a duplicate column, a quoted name, a column list, a line
    /// comment at the end, a view of a view, and a view that cannot resolve.
    const ODD_VIEWS: &str = r#"
        CREATE TEMP VIEW v_twice AS SELECT id, id FROM main.items;
        CREATE TEMP VIEW "v ""quoted""" ("a b", "c""d") AS SELECT id, name FROM main.items;
        CREATE TEMP VIEW v_comment AS SELECT name FROM main.items -- the end
        ;
        CREATE TEMP VIEW v_over AS SELECT * FROM v_twice;
        CREATE TEMP VIEW v_broken AS SELECT * FROM main.missing;
    "#;

    #[tokio::test]
    async fn stubs_have_the_names_and_columns_of_the_views_and_read_no_table() -> anyhow::Result<()>
    {
        let conn = conn_with_views(ODD_VIEWS).await?;
        let before = temp_view_texts(&conn).await?;
        let views = view_shapes(&conn, before.clone()).await?;
        let columns = |name: &str| {
            views
                .iter()
                .find(|view| view.name == name)
                .and_then(|view| view.columns.clone())
        };
        assert_eq!(columns("v_twice"), Some(vec!["id".into(), "id:1".into()]));
        assert_eq!(
            columns("v \"quoted\""),
            Some(vec!["a b".into(), "c\"d".into()])
        );
        assert_eq!(columns("v_broken"), None);

        replace_views_with_stubs(&conn, &views).await?;
        let stubs = view_shapes(&conn, temp_view_texts(&conn).await?).await?;
        // The view that cannot resolve has no stub.
        assert_eq!(stubs.len(), views.len() - 1);
        for stub in &stubs {
            assert_eq!(stub.columns, columns(&stub.name), "{}", stub.name);
            assert!(!stub.sql.contains("items"), "{}", stub.sql);
        }

        restore_views(&conn, &views, &before).await?;
        assert_eq!(
            view_shapes(&conn, temp_view_texts(&conn).await?).await?,
            views
        );
        conn.close().await?;
        Ok(())
    }

    #[tokio::test]
    async fn a_stub_with_other_columns_fails_the_check() -> anyhow::Result<()> {
        let conn = conn_with_views(ODD_VIEWS).await?;
        let before = temp_view_texts(&conn).await?;
        let views = view_shapes(&conn, before.clone()).await?;
        let stubs: Vec<_> = views
            .iter()
            .filter(|view| view.columns.is_some())
            .cloned()
            .collect();
        assert!(check_stub_shapes(&views, &stubs).is_ok());

        let mut renamed = stubs.clone();
        renamed[0].columns = Some(vec!["other".into(), "columns".into()]);
        let mut reordered = stubs.clone();
        if let Some(columns) = &mut reordered[0].columns {
            columns.reverse();
        }
        let missing = &stubs[1..];
        let mut unresolved = stubs.clone();
        unresolved[0].columns = None;
        for stubs in [&renamed[..], &reordered[..], missing, &unresolved[..]] {
            assert!(check_stub_shapes(&views, stubs).is_err(), "{stubs:?}");
        }
        conn.close().await?;
        Ok(())
    }

    #[tokio::test]
    async fn a_restore_that_fails_or_differs_is_an_error() -> anyhow::Result<()> {
        let conn = conn_with_views(ODD_VIEWS).await?;
        let before = temp_view_texts(&conn).await?;
        let views = view_shapes(&conn, before.clone()).await?;

        // A text that SQLite cannot compile again.
        let mut broken = views.clone();
        broken[0].sql = "CREATE VIEW v_twice AS SELECT FROM".to_owned();
        replace_views_with_stubs(&conn, &views).await?;
        assert!(restore_views(&conn, &broken, &before).await.is_err());

        // A text that SQLite did not write.
        let mut foreign = views.clone();
        foreign[0].sql = "CREATE TEMP VIEW v_twice AS SELECT 1".to_owned();
        assert!(restore_views(&conn, &foreign, &before).await.is_err());

        // Two views with one name: the second cannot come back.
        let mut twice = views.clone();
        twice.push(views[0].clone());
        assert!(restore_views(&conn, &twice, &before).await.is_err());

        restore_views(&conn, &views, &before).await?;
        conn.close().await?;
        Ok(())
    }

    /// Another connection can change `main` while a query is between its
    /// passes. In a rollback journal the query refuses that write. In a
    /// write-ahead log the writer commits, and the query does not see it.
    #[tokio::test]
    async fn an_open_query_keeps_the_main_schema_that_it_read() -> anyhow::Result<()> {
        for (mode, writes) in [(JournalMode::Delete, false), (JournalMode::Wal, true)] {
            let dir = tempfile::tempdir()?;
            let pool = Musq::new()
                .create_if_missing(true)
                .journal_mode(mode)
                .busy_timeout(Duration::ZERO)
                .open(dir.path().join("held.db"))
                .await?;
            let writer = pool.acquire().await?;
            query("CREATE TABLE items (id INTEGER PRIMARY KEY)")
                .execute(&*writer)
                .await?;

            let mut reader = pool.acquire().await?;
            let surface = QuerySurface::new()
                .with_temp_view("CREATE TEMP VIEW v_items AS SELECT id FROM main.items")
                .with_allowed_view("v_items");
            open_query_surface(
                &mut reader,
                &surface,
                "",
                QueryDeadline::start(DEFAULT_SANDBOX_TIMEOUT),
            )
            .await?;

            let late = query("CREATE TABLE late (id INTEGER PRIMARY KEY)")
                .execute(&*writer)
                .await;
            assert_eq!(late.is_ok(), writes, "{mode:?}: {late:?}");

            // The stubs and the restore do not end the transaction.
            let before = temp_view_texts(&reader).await?;
            let views = view_shapes(&reader, before.clone()).await?;
            replace_views_with_stubs(&reader, &views).await?;
            restore_views(&reader, &views, &before).await?;
            assert!(!reader.is_autocommit().await?, "{mode:?}");
            let seen = query("SELECT 1 FROM main.sqlite_schema WHERE name = 'late'")
                .fetch_all(&*reader)
                .await?;
            assert!(seen.is_empty(), "{mode:?}");

            drop((reader, writer));
            let () = pool.close().await;
        }
        Ok(())
    }

    /// A hook can read `main` in a transaction that it leaves open, and the
    /// DDL of a view can have a transaction of its own.
    #[tokio::test]
    async fn a_query_accepts_the_transactions_of_its_surface() -> anyhow::Result<()> {
        let with_hook = QuerySurface::new()
            .with_allowed_view("v_one")
            .with_prepare_hook(|conn, _sql| {
                Box::pin(async move {
                    query("BEGIN; CREATE TEMP VIEW v_one AS SELECT 1 AS one")
                        .execute(&*conn)
                        .await?;
                    Ok(())
                })
            });
        let with_script = QuerySurface::new()
            .with_allowed_view("v_one")
            .with_temp_view("BEGIN; CREATE TEMP VIEW v_one AS SELECT 1 AS one; COMMIT;");
        for surface in [with_hook, with_script] {
            let conn = Connection::connect_with(&sandbox_musq()).await?;
            let result = execute_now(
                conn,
                &surface,
                "SELECT one FROM v_one",
                &BTreeMap::new(),
                &SandboxQueryOptions::new(),
            )
            .await?;
            assert_eq!(result.rows.len(), 1);
        }
        Ok(())
    }

    /// An authorizer that a hook installs governs the hooks only. It cannot
    /// refuse the DDL of the views or the stubs, and it cannot hide the
    /// columns of a count-only table from the check of the surface.
    #[tokio::test]
    async fn the_authorizer_of_a_hook_governs_the_hooks_only() -> anyhow::Result<()> {
        let surface = |count_only: &str| {
            QuerySurface::new()
                .with_temp_view("CREATE TEMP VIEW v_items AS SELECT id FROM main.items")
                .with_allowed_view("v_items")
                .with_count_only_table(count_only)
                .with_prepare_hook(|conn, _sql| {
                    Box::pin(async move {
                        conn.set_authorizer(|action, _, _, _, _| match action {
                            ActionCode::Pragma => AuthResult::Ignore,
                            ActionCode::CreateTempView | ActionCode::DropTempView => {
                                AuthResult::Deny
                            }
                            _ => AuthResult::Ok,
                        })
                        .await
                    })
                })
        };
        for (count_only, runs) in [("items", true), ("nameless", false)] {
            let conn = Connection::connect_with(&sandbox_musq()).await?;
            query(
                r#"CREATE TABLE items (id INTEGER PRIMARY KEY);
                   CREATE TABLE nameless (id INTEGER PRIMARY KEY, "" TEXT)"#,
            )
            .execute(&conn)
            .await?;
            let outcome = execute_now(
                conn,
                &surface(count_only),
                "SELECT id FROM v_items",
                &BTreeMap::new(),
                &SandboxQueryOptions::new(),
            )
            .await;
            assert_eq!(outcome.is_ok(), runs, "{count_only}: {outcome:?}");
        }
        Ok(())
    }

    /// A hook can leave `query_only` on. The sandbox still creates the views
    /// and changes them for the names pass, and `query_only` is on after the
    /// trusted steps, also when one of them refuses the statement.
    #[tokio::test]
    async fn query_only_is_on_after_the_trusted_steps() -> anyhow::Result<()> {
        let surface = QuerySurface::new()
            .with_temp_view("CREATE TEMP VIEW v_items AS SELECT id FROM main.items")
            .with_allowed_view("v_items")
            .with_prepare_hook(|conn, _sql| {
                Box::pin(async move {
                    query("PRAGMA query_only = ON").execute(&*conn).await?;
                    Ok(())
                })
            });
        let tables = "CREATE TABLE items (id INTEGER PRIMARY KEY);
                      CREATE TABLE secrets (payload TEXT NOT NULL)";
        for (sql, runs) in [
            ("SELECT id FROM v_items", true),
            ("SELECT payload FROM secrets", false),
            // The check of the CTE names refuses this before the names pass.
            ("WITH v_items AS (SELECT 1) SELECT * FROM v_items", false),
        ] {
            let mut conn = Connection::connect_with(&sandbox_musq()).await?;
            query(tables).execute(&conn).await?;
            let options = SandboxQueryOptions::new();
            let outcome = query_in_two_passes(
                &mut conn,
                &surface,
                sql,
                &BTreeMap::new(),
                &options,
                QueryDeadline::start(options.timeout),
            )
            .await;
            assert_eq!(outcome.is_ok(), runs, "`{sql}`: {outcome:?}");
            conn.clear_authorizer().await?;
            let query_only = query("PRAGMA query_only").fetch_all(&conn).await?;
            assert_eq!(query_only[0].get_value_idx::<i64>(0)?, 1, "`{sql}`");
            conn.close().await?;
        }

        // The schema of a view of the same surface.
        let mut conn = Connection::connect_with(&sandbox_musq()).await?;
        query(tables).execute(&conn).await?;
        let listed = introspect_allowed_tables(&mut conn, &surface).await?;
        assert_eq!(listed.len(), 1);
        conn.close().await?;
        Ok(())
    }

    /// Which views have a stub in a names pass.
    #[derive(Debug, Clone, Copy)]
    enum Stubs {
        /// No view.
        None,
        /// The views whose names the text of the statement holds.
        Named,
        /// Each view.
        All,
    }

    /// A table that a view shows, a private table, a count-only table, and
    /// views: a plain view, a view that SQLite does not flatten, a view of a
    /// view, a view that reads no column, a view whose name has a quote, and
    /// such a view of a view.
    const VERDICT_SCHEMA: &str = r#"
        CREATE TABLE items (id INTEGER PRIMARY KEY, name TEXT NOT NULL);
        CREATE TABLE secrets (payload TEXT NOT NULL);
        CREATE TABLE tally (id INTEGER PRIMARY KEY);
        CREATE TEMP VIEW v_items AS SELECT id, name FROM main.items;
        CREATE TEMP VIEW v_top AS SELECT id FROM main.items ORDER BY id LIMIT 2;
        CREATE TEMP VIEW v_names AS SELECT name FROM v_items;
        CREATE TEMP VIEW v_ones AS SELECT 1 AS one FROM main.items;
        CREATE TEMP VIEW "v ""q""" AS SELECT id FROM main.items;
        CREATE TEMP VIEW "v ""deep""" AS SELECT * FROM v_items;
    "#;

    /// Return whether the names pass approves `sql` with the given stubs.
    async fn names_verdict(sql: &str, stubs: Stubs) -> anyhow::Result<bool> {
        let mut conn = Connection::connect_with(&sandbox_musq()).await?;
        query(VERDICT_SCHEMA).execute(&conn).await?;
        let surface = QuerySurface::new()
            .with_allowed_views([
                "v_items",
                "v_top",
                "v_names",
                "v_ones",
                "v \"q\"",
                "v \"deep\"",
            ])
            .with_count_only_table("tally");
        let schema = open_query_surface(
            &mut conn,
            &surface,
            sql,
            QueryDeadline::start(DEFAULT_SANDBOX_TIMEOUT),
        )
        .await?;
        let [named, other] = split_named_views(sql, temp_view_texts(&conn).await?);
        let views: Vec<ViewShape> = match stubs {
            Stubs::None => Vec::new(),
            Stubs::Named => view_shapes(&conn, named).await?,
            Stubs::All => {
                let mut views = view_shapes(&conn, named).await?;
                views.extend(view_shapes(&conn, other).await?);
                views
            }
        };
        // The scan of the text for CTE names is no part of the guard here.
        let cte_defs = extract_cte_defs(sql).unwrap_or_default();
        let last_denial = Arc::new(Mutex::new(None));
        let policy = AuthorizerPolicy::from_surface_for_query(
            &surface,
            &cte_defs,
            &schema.main_tables,
            Arc::clone(&last_denial),
            Pass::Names,
        );
        let options = SandboxQueryOptions::new();
        let deadline = QueryDeadline::start(options.timeout);
        let verdict =
            try_names_pass(&conn, policy, sql, &last_denial, &options, deadline, &views).await?;
        conn.close().await?;
        Ok(verdict.is_ok())
    }

    /// The second try of the names pass is for a statement that did not
    /// compile. A failure of a trusted step ends the query.
    #[tokio::test]
    async fn a_failed_trusted_step_is_not_a_verdict_of_the_names_pass() -> anyhow::Result<()> {
        let conn = Connection::connect_with(&sandbox_musq()).await?;
        query(VERDICT_SCHEMA).execute(&conn).await?;
        let surface = QuerySurface::new().with_allowed_view("v_items");
        let main_tables = ["items".to_owned(), "secrets".to_owned()];
        let last_denial = Arc::new(Mutex::new(None));
        let policy = || {
            AuthorizerPolicy::from_surface_for_query(
                &surface,
                &[],
                &main_tables,
                Arc::clone(&last_denial),
                Pass::Names,
            )
        };
        let options = SandboxQueryOptions::new();
        let deadline = QueryDeadline::start(options.timeout);
        let [named, _other] = split_named_views("v_items", temp_view_texts(&conn).await?);
        let views = view_shapes(&conn, named).await?;

        // A refused statement is a verdict.
        let sql = "SELECT payload FROM secrets";
        let refused = try_names_pass(
            &conn,
            policy(),
            sql,
            &last_denial,
            &options,
            deadline,
            &views,
        )
        .await?;
        assert!(refused.is_err());

        // The connection takes the stub of a view once: the second fails.
        let twice = [views[0].clone(), views[0].clone()];
        let sql = "SELECT id FROM v_items";
        let failed = try_names_pass(
            &conn,
            policy(),
            sql,
            &last_denial,
            &options,
            deadline,
            &twice,
        )
        .await;
        assert!(failed.is_err());

        // An authorizer refuses the read of the columns of a view. That is
        // not a view that SQLite cannot resolve.
        conn.set_authorizer(|action, _, _, _, _| {
            if action == ActionCode::Pragma {
                AuthResult::Deny
            } else {
                AuthResult::Ok
            }
        })
        .await?;
        let unread = view_shapes(&conn, temp_view_texts(&conn).await?).await;
        assert!(unread.is_err());
        conn.close().await?;
        Ok(())
    }

    /// A stub is a help and not the guard. A view that keeps its body in the
    /// names pass can cause a refusal, and never an approval.
    #[tokio::test]
    async fn fewer_stubs_refuse_more_and_approve_nothing_else() -> anyhow::Result<()> {
        // Each statement with the verdict of stubs for all views, and whether
        // the text holds the name of each view that the statement reads.
        let statements = [
            ("SELECT id, name FROM v_items", true, true),
            ("SELECT count(*) FROM v_items", true, true),
            ("SELECT count(*) FROM v_top", true, true),
            ("SELECT count(*) FROM v_ones", true, true),
            ("SELECT name FROM v_names", true, true),
            ("SELECT (SELECT count(*) FROM v_names) AS n", true, true),
            (
                "WITH c AS (SELECT id FROM v_items) SELECT * FROM c",
                true,
                true,
            ),
            (
                "SELECT i.id FROM v_items AS i JOIN v_top AS t ON t.id = i.id",
                true,
                true,
            ),
            ("SELECT count(*) FROM main.tally", true, true),
            ("SELECT 1", true, true),
            // The text match does not find these names.
            (r#"SELECT id FROM "v ""q""""#, true, false),
            (
                r#"SELECT i.id FROM v_items AS i, "v ""q""" AS q"#,
                true,
                false,
            ),
            (r#"SELECT id FROM "v ""deep""""#, true, false),
            // A view with its body reads the stub of the view under it.
            (
                r#"SELECT d.id FROM "v ""deep""" AS d JOIN v_items AS i ON i.id = d.id"#,
                true,
                true,
            ),
            (
                r#"SELECT d.id FROM "v ""deep""" AS d, v_items AS i, secrets"#,
                false,
                true,
            ),
            // The text holds the name of a view that the statement does not
            // read.
            ("SELECT 'v_top', id FROM v_items", true, true),
            ("SELECT payload FROM secrets", false, true),
            ("SELECT * FROM main.items", false, true),
            ("SELECT id FROM main.tally", false, true),
            (
                "SELECT (SELECT count(*) FROM main.items) AS n, id FROM v_items",
                false,
                true,
            ),
            (
                "SELECT id FROM v_items WHERE id IN (SELECT rowid FROM secrets)",
                false,
                true,
            ),
            (
                "WITH v_top AS (SELECT payload FROM secrets) SELECT * FROM v_top",
                false,
                true,
            ),
            (
                "WITH 'v_items' AS (SELECT payload FROM secrets) SELECT * FROM v_items",
                false,
                true,
            ),
            (
                "WITH\u{feff}v_items AS (SELECT payload FROM secrets) SELECT * FROM v_items",
                false,
                true,
            ),
            (
                r#"WITH "v ""q""" AS (SELECT payload FROM secrets) SELECT * FROM "v ""q""""#,
                false,
                false,
            ),
            ("SELECT v_items.id FROM v_items, secrets", false, true),
            ("SELECT 1; SELECT 2", false, true),
        ];
        for (sql, approved, names_found) in statements {
            let all = names_verdict(sql, Stubs::All).await?;
            let named = names_verdict(sql, Stubs::Named).await?;
            let none = names_verdict(sql, Stubs::None).await?;
            assert_eq!(all, approved, "stubs for all views: `{sql}`");
            assert_eq!(
                named,
                approved && names_found,
                "stubs for named views: `{sql}`"
            );
            assert!(!none || approved, "no stub: `{sql}`");
        }
        Ok(())
    }

    /// A statement can name a view in a spelling that the text match does not
    /// find. The second try of the names pass then gives the view its stub.
    #[tokio::test]
    async fn a_view_in_another_spelling_takes_the_second_try() -> anyhow::Result<()> {
        let conn = Connection::connect_with(&sandbox_musq()).await?;
        query(VERDICT_SCHEMA).execute(&conn).await?;
        query("INSERT INTO items VALUES (1, 'one')")
            .execute(&conn)
            .await?;
        // The second try reads the columns of `v "deep"` over the stub of
        // `v_items`, which the first try made.
        let surface = QuerySurface::new().with_allowed_views(["v_items", "v \"q\"", "v \"deep\""]);
        let result = execute_now(
            conn,
            &surface,
            r#"SELECT q.id, i.name, d.name FROM "v ""q""" AS q
               JOIN v_items AS i ON i.id = q.id JOIN "v ""deep""" AS d ON d.id = q.id"#,
            &BTreeMap::new(),
            &SandboxQueryOptions::new(),
        )
        .await?;
        assert_eq!(result.rows.len(), 1);
        assert_eq!(result.columns, ["id", "name", "name"]);
        Ok(())
    }

    /// Run the names pass on `sql` over [`VERDICT_SCHEMA`] on a connection of
    /// `musq`, by `deadline`. Return its result, and whether its second try
    /// ran: no statement here holds the name `v_top`, so only the second try
    /// gives that view a stub, and a refusal leaves the stubs in place.
    async fn names_pass_tries(
        musq: &Musq,
        sql: &str,
        options: &SandboxQueryOptions,
        deadline: QueryDeadline,
    ) -> anyhow::Result<(crate::Result<()>, bool)> {
        let mut conn = Connection::connect_with(musq).await?;
        query(VERDICT_SCHEMA).execute(&conn).await?;
        let surface = QuerySurface::new().with_allowed_views(["v_items", "v_top"]);
        let schema = open_query_surface(
            &mut conn,
            &surface,
            sql,
            QueryDeadline::start(DEFAULT_SANDBOX_TIMEOUT),
        )
        .await?;
        let top =
            |texts: Vec<(String, String)>| texts.into_iter().find(|(name, _)| name == "v_top");
        let before = top(temp_view_texts(&conn).await?);
        let last_denial = Arc::new(Mutex::new(None));
        let policy = |pass| {
            AuthorizerPolicy::from_surface_for_query(
                &surface,
                &[],
                &schema.main_tables,
                Arc::clone(&last_denial),
                pass,
            )
        };
        let names_pass = check_names(&conn, &policy, sql, &last_denial, options, deadline).await;
        let second_try = top(temp_view_texts(&conn).await?) != before;
        conn.close().await?;
        Ok((names_pass, second_try))
    }

    /// Only a refusal that stubs for more views can resolve takes the second
    /// try of the names pass. A count of statements other than one and a
    /// limit of the statement are the same in each try.
    #[tokio::test]
    async fn only_a_refusal_that_stubs_can_resolve_takes_the_second_try() -> anyhow::Result<()> {
        let options = SandboxQueryOptions::new().limit_compound_select(2);
        for (sql, second_try) in [
            ("SELECT payload FROM secrets", true),
            ("SELECT id FROM v_items; SELECT 2", false),
            (
                "SELECT id FROM v_items UNION SELECT 1 UNION SELECT 2 UNION SELECT 3",
                false,
            ),
            ("SELECT ?999999999 FROM v_items", false),
            ("SELECT id FROM v_items, v_missing", false),
        ] {
            let (names_pass, tries) = names_pass_tries(
                &sandbox_musq(),
                sql,
                &options,
                QueryDeadline::start(options.timeout),
            )
            .await?;
            assert!(names_pass.is_err(), "`{sql}`");
            assert_eq!(tries, second_try, "`{sql}`: {names_pass:?}");
        }
        Ok(())
    }

    /// The second try does not depend on the message of a refusal: a view of
    /// a table whose name a message of a limit holds still takes it.
    #[tokio::test]
    async fn a_refusal_that_names_any_table_takes_the_second_try() -> anyhow::Result<()> {
        let conn = Connection::connect_with(&sandbox_musq()).await?;
        query(
            r#"CREATE TABLE "too large" (id INTEGER PRIMARY KEY);
               INSERT INTO "too large" VALUES (1);
               CREATE TEMP VIEW "v""q" AS SELECT id FROM main."too large";"#,
        )
        .execute(&conn)
        .await?;
        let surface = QuerySurface::new().with_allowed_view("v\"q");
        let result = execute_now(
            conn,
            &surface,
            r#"SELECT id FROM "v""q""#,
            &BTreeMap::new(),
            &SandboxQueryOptions::new(),
        )
        .await?;
        assert_eq!(result.rows.len(), 1);
        Ok(())
    }

    /// An interruption of the first compile ends the names pass: a second try
    /// would compile again. Here the statement timeout of the connection
    /// interrupts it, before the deadline of the query, so the error stays an
    /// interruption. SQLite checks the timeout while it gives unique names to
    /// the columns of a subquery.
    #[tokio::test]
    async fn an_interrupted_compile_takes_no_second_try() -> anyhow::Result<()> {
        let columns = vec!["1 AS x"; 1001].join(", ");
        let sql = format!("SELECT count(*) FROM (SELECT {columns}), v_items");
        let musq = Musq::new().statement_timeout(Duration::ZERO);
        let options = SandboxQueryOptions::new();
        let (names_pass, second_try) =
            names_pass_tries(&musq, &sql, &options, QueryDeadline::start(options.timeout)).await?;
        assert!(
            matches!(&names_pass, Err(Error::Sqlite(error)) if error.primary == PrimaryErrCode::Interrupt),
            "{names_pass:?}"
        );
        assert!(!second_try);
        Ok(())
    }

    /// One deadline bounds the whole query: a query whose deadline passed runs
    /// no compile of the statement, although each of its statements alone is
    /// far below the progress interval of the timeout.
    #[tokio::test]
    async fn a_query_ends_by_one_deadline() -> anyhow::Result<()> {
        let conn = Connection::connect_with(&Musq::new().statement_timeout(Duration::ZERO)).await?;
        query(VERDICT_SCHEMA).execute(&conn).await?;
        let outcome = execute_now(
            conn,
            &QuerySurface::new().with_allowed_view("v_items"),
            "SELECT id FROM v_items",
            &BTreeMap::new(),
            &SandboxQueryOptions::new().timeout(Duration::ZERO),
        )
        .await;
        assert!(
            matches!(outcome, Err(Error::Sandbox(SandboxError::Timeout(_)))),
            "{outcome:?}"
        );

        // A deadline that passed refuses the first try of the names pass.
        let options = SandboxQueryOptions::new();
        let passed = QueryDeadline {
            at: Some(Instant::now()),
            timeout: options.timeout,
        };
        let (names_pass, second_try) = names_pass_tries(
            &sandbox_musq(),
            "SELECT payload FROM secrets",
            &options,
            passed,
        )
        .await?;
        assert!(
            matches!(names_pass, Err(Error::Sandbox(SandboxError::Timeout(_)))),
            "{names_pass:?}"
        );
        assert!(!second_try);
        Ok(())
    }

    /// A hook that fails can leave an authorizer that refuses each pragma.
    /// The failure of the hook is the error, and `query_only` is on after it.
    #[tokio::test]
    async fn a_failed_hook_is_the_error_and_query_only_is_on() -> anyhow::Result<()> {
        let surface = QuerySurface::new()
            .with_temp_view("CREATE TEMP VIEW v_items AS SELECT id FROM main.items")
            .with_allowed_view("v_items")
            .with_prepare_hook(|conn, _sql| {
                Box::pin(async move {
                    conn.set_authorizer(|action, _, _, _, _| {
                        if action == ActionCode::Pragma {
                            AuthResult::Deny
                        } else {
                            AuthResult::Ok
                        }
                    })
                    .await?;
                    Err(Error::Configuration("the hook failed".to_owned()))
                })
            });
        let mut conn = conn_with_views("SELECT 1").await?;
        let options = SandboxQueryOptions::new();
        let outcome = query_in_two_passes(
            &mut conn,
            &surface,
            "SELECT id FROM v_items",
            &BTreeMap::new(),
            &options,
            QueryDeadline::start(options.timeout),
        )
        .await;
        assert!(
            matches!(&outcome, Err(Error::Configuration(message)) if message == "the hook failed"),
            "{outcome:?}"
        );
        conn.clear_authorizer().await?;
        let query_only = query("PRAGMA query_only").fetch_all(&conn).await?;
        assert_eq!(query_only[0].get_value_idx::<i64>(0)?, 1);
        conn.close().await?;
        Ok(())
    }

    /// A refused query leaves its connection with stubs and a read
    /// transaction, and the sandbox closes that connection: right after the
    /// refusal a writer takes the database at once.
    #[tokio::test]
    async fn a_refused_query_closes_its_connection() -> anyhow::Result<()> {
        let dir = tempfile::tempdir()?;
        let path = dir.path().join("sandbox.db");
        let writer = Connection::connect_with(
            &Musq::new()
                .filename(&path)
                .create_if_missing(true)
                .busy_timeout(Duration::ZERO),
        )
        .await?;
        query(
            "CREATE TABLE items (id INTEGER PRIMARY KEY, name TEXT NOT NULL);
             CREATE TABLE secrets (payload TEXT NOT NULL);",
        )
        .execute(&writer)
        .await?;
        let surface = QuerySurface::new()
            .with_temp_view("CREATE TEMP VIEW v_items AS SELECT id, name FROM main.items")
            .with_temp_view("CREATE TEMP VIEW v_top AS SELECT id FROM main.items")
            .with_allowed_views(["v_items", "v_top"]);
        let sandbox = ReadOnlySandbox::from_surface(&path, false, surface);
        let refused = sandbox
            .query(
                "SELECT payload FROM secrets",
                &BTreeMap::new(),
                &SandboxQueryOptions::new(),
            )
            .await;
        assert!(
            matches!(refused, Err(Error::Sandbox(SandboxError::Denied(_)))),
            "{refused:?}"
        );
        query("BEGIN EXCLUSIVE").execute(&writer).await?;
        query("COMMIT").execute(&writer).await?;
        writer.close().await?;
        Ok(())
    }

    /// Surface whose `wait()` counts its calls and, on call `slow`, returns
    /// only after `timeout`: the deadline of a query of that timeout has then
    /// passed. A statement of a few operations that calls it never reaches
    /// the interval at which a statement checks the deadline.
    fn waiting_surface(calls: &Arc<AtomicUsize>, slow: usize, timeout: Duration) -> QuerySurface {
        let calls = Arc::clone(calls);
        QuerySurface::new()
            .with_temp_view("CREATE TEMP VIEW v_items AS SELECT id FROM main.items")
            .with_allowed_view("v_items")
            .with_allowed_function("wait")
            .with_prepare_hook(move |conn, _sql| {
                let calls = Arc::clone(&calls);
                Box::pin(async move {
                    let flags = FunctionFlags {
                        deterministic: false,
                        direct_only: true,
                        innocuous: false,
                    };
                    conn.register_function("wait", 0, flags, move |_args| {
                        if calls.fetch_add(1, Ordering::SeqCst) + 1 == slow {
                            thread::sleep(timeout);
                        }
                        Ok(Value::Null { type_info: None })
                    })
                    .await
                })
            })
    }

    /// The sandbox checks the deadline after each row, and after the close of
    /// the connection, which waits for a row that the worker reads ahead.
    #[tokio::test]
    async fn a_row_after_the_deadline_is_a_timeout() -> anyhow::Result<()> {
        let timeout = Duration::from_millis(100);
        // The first row comes after the deadline. Then the third row of a
        // query of one row, which the worker reads ahead after the second.
        for (slow, max_rows) in [(1, 1000), (3, 1)] {
            let calls = Arc::new(AtomicUsize::new(0));
            let conn =
                conn_with_views("INSERT INTO items VALUES (1, 'a'), (2, 'b'), (3, 'c')").await?;
            let outcome = execute_now(
                conn,
                &waiting_surface(&calls, slow, timeout),
                "SELECT wait() FROM v_items",
                &BTreeMap::new(),
                &SandboxQueryOptions::new()
                    .timeout(timeout)
                    .max_rows(max_rows),
            )
            .await;
            assert!(calls.load(Ordering::SeqCst) >= slow, "{slow}: {outcome:?}");
            assert!(
                matches!(outcome, Err(Error::Sandbox(SandboxError::Timeout(_)))),
                "{slow}: {outcome:?}"
            );
        }
        Ok(())
    }

    /// A hook does not start after the deadline: the first hook here returns
    /// after the timeout, and the second does not run.
    #[tokio::test]
    async fn a_hook_does_not_start_after_the_deadline() -> anyhow::Result<()> {
        let timeout = Duration::from_millis(50);
        let second = Arc::new(AtomicBool::new(false));
        let ran = Arc::clone(&second);
        let surface = QuerySurface::new()
            .with_temp_view("CREATE TEMP VIEW v_items AS SELECT id FROM main.items")
            .with_allowed_view("v_items")
            .with_prepare_hook(move |_conn, _sql| {
                Box::pin(async move {
                    thread::sleep(timeout);
                    Ok(())
                })
            })
            .with_prepare_hook(move |_conn, _sql| {
                let ran = Arc::clone(&ran);
                Box::pin(async move {
                    ran.store(true, Ordering::SeqCst);
                    Ok(())
                })
            });
        let conn = conn_with_views("SELECT 1").await?;
        let outcome = execute_now(
            conn,
            &surface,
            "SELECT id FROM v_items",
            &BTreeMap::new(),
            &SandboxQueryOptions::new().timeout(timeout),
        )
        .await;
        assert!(
            matches!(outcome, Err(Error::Sandbox(SandboxError::Timeout(_)))),
            "{outcome:?}"
        );
        assert!(!second.load(Ordering::SeqCst));
        Ok(())
    }

    /// An interruption before the deadline, by a hook or by a function of
    /// the surface in the statement, is not a timeout.
    #[tokio::test]
    async fn an_interruption_before_the_deadline_is_no_timeout() -> anyhow::Result<()> {
        let cancelling = |in_hook: bool| {
            QuerySurface::new()
                .with_temp_view("CREATE TEMP VIEW v_items AS SELECT id FROM main.items")
                .with_allowed_view("v_items")
                .with_allowed_function("cancel")
                .with_prepare_hook(move |conn, _sql| {
                    Box::pin(async move {
                        let handle = conn.interrupt_handle();
                        let flags = FunctionFlags {
                            deterministic: false,
                            direct_only: true,
                            innocuous: false,
                        };
                        conn.register_function("cancel", 0, flags, move |_args| {
                            handle.interrupt();
                            Ok(Value::Null { type_info: None })
                        })
                        .await?;
                        if in_hook {
                            query(
                                "WITH RECURSIVE t(x) AS (SELECT cancel() UNION ALL \
                                 SELECT x FROM t) SELECT count(*) FROM t",
                            )
                            .execute(&*conn)
                            .await?;
                        }
                        Ok(())
                    })
                })
        };
        for (in_hook, sql) in [
            (true, "SELECT id FROM v_items"),
            (
                false,
                "WITH RECURSIVE t(x) AS (SELECT cancel() UNION ALL SELECT x FROM t) \
                 SELECT count(*) FROM t, v_items",
            ),
        ] {
            let conn = conn_with_views("INSERT INTO items VALUES (1, 'one')").await?;
            let outcome = execute_now(
                conn,
                &cancelling(in_hook),
                sql,
                &BTreeMap::new(),
                &SandboxQueryOptions::new(),
            )
            .await;
            assert!(
                matches!(&outcome, Err(Error::Sqlite(error)) if error.primary == PrimaryErrCode::Interrupt),
                "{in_hook}: {outcome:?}"
            );
        }
        Ok(())
    }

    /// Only a refusal of the policy, which SQLite reports as `SQLITE_AUTH`,
    /// takes the second try. The message of a refusal does not count.
    #[test]
    fn only_a_refusal_of_the_policy_takes_the_second_try() {
        let sqlite = |code, message: &str| Error::Sqlite(SqliteError::from_code(code, message));
        for (refusal, resolvable) in [
            (sqlite(SQLITE_AUTH, "not authorized"), true),
            (
                sqlite(SQLITE_AUTH, "access to too large.id is prohibited"),
                true,
            ),
            (sqlite(SQLITE_INTERRUPT, "interrupted"), false),
            (sqlite(SQLITE_ERROR, "no such table: v_gone"), false),
            (sqlite(SQLITE_TOOBIG, "string or blob too big"), false),
            (
                sqlite(SQLITE_ERROR, "too many terms in compound SELECT"),
                false,
            ),
            (
                sqlite(
                    SQLITE_ERROR,
                    "variable number must be between ?1 and ?250000",
                ),
                false,
            ),
            (
                Error::Sandbox(SandboxError::Rejected(
                    "multi-statement SQL is not allowed".to_owned(),
                )),
                false,
            ),
        ] {
            assert_eq!(stubs_can_resolve(&refusal), resolvable, "{refusal:?}");
        }
    }

    #[tokio::test]
    async fn sqlite_counts_the_statements_of_a_sandbox_query() -> anyhow::Result<()> {
        let surface = QuerySurface::new()
            .with_temp_view("CREATE TEMP VIEW v_items AS SELECT id, name FROM main.items;")
            .with_allowed_view("v_items");
        for (sql, one) in [
            ("SELECT id FROM v_items", true),
            ("SELECT id FROM v_items; -- a comment", true),
            ("SELECT 1; SELECT 2", false),
            ("-- no statement", false),
        ] {
            let conn = conn_with_views("SELECT 1").await?;
            let outcome = execute_now(
                conn,
                &surface,
                sql,
                &BTreeMap::new(),
                &SandboxQueryOptions::new(),
            )
            .await;
            let refused = matches!(
                &outcome,
                Err(Error::Sandbox(SandboxError::Rejected(message)))
                    if message.contains("multi-statement")
            );
            assert_eq!(outcome.is_ok(), one, "`{sql}` gave {outcome:?}");
            assert_eq!(refused, !one, "`{sql}` gave {outcome:?}");
        }
        Ok(())
    }

    /// Surface whose hook creates the view `v_gone` and registers `ran()`,
    /// which records its call. With `corrupt`, the hook writes a text into the
    /// schema row of the view that SQLite cannot compile again, so the views
    /// cannot come back after the names pass.
    fn surface_with_probe(ran: &Arc<AtomicBool>, corrupt: bool) -> QuerySurface {
        let ran = Arc::clone(ran);
        QuerySurface::new()
            .with_allowed_view("v_gone")
            .with_allowed_function("ran")
            .with_prepare_hook(move |conn, _sql| {
                let ran = Arc::clone(&ran);
                Box::pin(async move {
                    let flags = FunctionFlags {
                        deterministic: false,
                        direct_only: true,
                        innocuous: false,
                    };
                    conn.register_function("ran", 0, flags, move |_args| {
                        ran.store(true, Ordering::SeqCst);
                        Ok(Value::Null { type_info: None })
                    })
                    .await?;
                    query("CREATE TEMP VIEW v_gone AS SELECT 1 AS one")
                        .execute(&*conn)
                        .await?;
                    if corrupt {
                        for sql in [
                            "PRAGMA writable_schema = ON",
                            "UPDATE temp.sqlite_schema SET sql = 'CREATE VIEW v_gone AS SELECT FROM' \
                             WHERE name = 'v_gone'",
                            "PRAGMA writable_schema = OFF",
                        ] {
                            query(sql).execute(&*conn).await?;
                        }
                    }
                    Ok(())
                })
            })
    }

    #[tokio::test]
    async fn a_query_whose_views_cannot_come_back_runs_no_statement() -> anyhow::Result<()> {
        for corrupt in [false, true] {
            let ran = Arc::new(AtomicBool::new(false));
            let conn = Connection::connect_with(&sandbox_musq()).await?;
            let outcome = execute_now(
                conn,
                &surface_with_probe(&ran, corrupt),
                "SELECT ran() FROM v_gone",
                &BTreeMap::new(),
                &SandboxQueryOptions::new(),
            )
            .await;
            assert_eq!(outcome.is_err(), corrupt, "{outcome:?}");
            assert_eq!(ran.load(Ordering::SeqCst), !corrupt, "{outcome:?}");
        }
        Ok(())
    }

    #[test]
    fn cte_extractor_parses_top_level_nested_quoted_and_materialized_ctes() -> anyhow::Result<()> {
        let simple = extract_cte_defs(
            "WITH RECURSIVE c1(a, b) AS MATERIALIZED (SELECT 1, 2), \
             \"c\"\"2\" AS NOT MATERIALIZED (SELECT a FROM c1), \
             [c3] AS (WITH inner_cte AS (SELECT 1) SELECT * FROM inner_cte) \
             SELECT * FROM [c3] WHERE 'WITH fake AS (SELECT 1)' != ''",
        )?;
        assert_eq!(
            simple,
            vec![
                CteDef {
                    name: "c1".to_owned(),
                    top_level: true,
                },
                CteDef {
                    name: "c\"2".to_owned(),
                    top_level: true,
                },
                CteDef {
                    name: "c3".to_owned(),
                    top_level: true,
                },
                CteDef {
                    name: "inner_cte".to_owned(),
                    top_level: false,
                },
            ]
        );

        let explained = extract_cte_defs(
            "EXPLAIN QUERY PLAN /* comment */ WITH `bt` AS (SELECT 1) SELECT * FROM `bt`",
        )?;
        assert_eq!(
            explained,
            vec![CteDef {
                name: "bt".to_owned(),
                top_level: true,
            }]
        );

        Ok(())
    }
}
