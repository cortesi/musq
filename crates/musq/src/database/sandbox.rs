//! Composable read-only SQL sandbox and multi-file `fleet_query`.

use std::{
    collections::BTreeMap,
    path::{Path, PathBuf},
    sync::{Arc, Mutex, PoisonError},
    time::Duration,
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
/// Default per-statement timeout for sandboxed queries.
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
    /// Per-statement execution timeout enforced by `sqlite3_progress_handler`.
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

    /// Set the per-statement execution timeout.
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
        validate_single_statement(sql)?;

        let mut conn = self.open_conn(options).await?;
        let outcome = execute_on_sandbox_conn(&mut conn, &self.surface, sql, params, options).await;
        conn.close().await.ok();
        outcome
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

        if partial.truncated {
            truncated = true;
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

/// Authorizer allowlists derived from a [`QuerySurface`] and the active query's
/// `WITH` clauses.
struct AuthorizerPolicy {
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
        let reading_builtin_table_func =
            matches!(db_name, Some("main") | None) && arg1.is_some_and(is_builtin_table_function);
        let via_allowed_view =
            trigger_or_view.is_some_and(|view| contains_ascii_ci(&self.allowed_views, view));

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
                    || self.is_view_authorized_table(table)
            });

        if reading_allowed_temp_view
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
    for hook in &surface.prepare_hooks {
        hook(conn, sql_hint).await?;
    }

    for ddl in &surface.temp_views {
        if !ddl.trim().is_empty() {
            query(ddl).execute(&*conn).await?;
        }
    }

    let main_tables = reject_colliding_main_objects(conn, &surface.allowed_views).await?;
    let temp_views: Vec<String> =
        query_as::<(String,)>("SELECT name FROM temp.sqlite_schema WHERE type = 'view'")
            .fetch_all(&*conn)
            .await?
            .into_iter()
            .map(|(name,)| name)
            .collect();
    query("PRAGMA query_only = ON").execute(&*conn).await?;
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

/// Prepare a fresh sandbox connection, install limits and the authorizer, and
/// stream rows within `options` bounds.
async fn execute_on_sandbox_conn(
    conn: &mut Connection,
    surface: &QuerySurface,
    sql: &str,
    params: &BTreeMap<String, Value>,
    options: &SandboxQueryOptions,
) -> Result<SandboxQueryResult> {
    let schema = install_surface_views(conn, surface, sql).await?;
    let cte_defs = extract_cte_defs(sql)?;
    reject_colliding_cte_names(&cte_defs, &surface.allowed_views, &schema.temp_views)?;

    conn.set_limit(SqliteLimit::Length, options.limit_length)
        .await?;
    conn.set_limit(SqliteLimit::SqlLength, options.limit_sql_length)
        .await?;
    conn.set_limit(SqliteLimit::ExprDepth, options.limit_expr_depth)
        .await?;
    conn.set_limit(SqliteLimit::CompoundSelect, options.limit_compound_select)
        .await?;
    conn.set_limit(SqliteLimit::Attached, 0).await?;

    let last_denial: Arc<Mutex<Option<SandboxDenial>>> = Arc::new(Mutex::new(None));
    let policy = AuthorizerPolicy::from_surface_for_query(
        surface,
        &cte_defs,
        &schema.main_tables,
        Arc::clone(&last_denial),
    );
    conn.set_authorizer(move |action, arg1, arg2, db_name, trigger_or_view| {
        policy.authorize(action, arg1, arg2, db_name, trigger_or_view)
    })
    .await?;

    clear_denial(&last_denial);
    let columns = conn
        .prepare_columns(sql)
        .await
        .map_err(|err| map_sandbox_error(err, &last_denial, options.timeout))?;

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
        .map_err(|err| map_sandbox_error(err, &last_denial, options.timeout))?
    {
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

    Ok(SandboxQueryResult {
        columns,
        rows,
        truncated,
    })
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
    timeout: Duration,
) -> Error {
    if let Some(sqlite) = err.as_sqlite() {
        if sqlite.primary == PrimaryErrCode::Auth || sqlite.message.contains("not authorized") {
            if let Some(mut denial) = take_denial(last_denial) {
                denial.message = sqlite.message.clone();
                return Error::Sandbox(SandboxError::Denied(Box::new(denial)));
            }
            return Error::Sandbox(SandboxError::Rejected(sqlite.message.clone()));
        }
        if sqlite.primary == PrimaryErrCode::Interrupt {
            return Error::Sandbox(SandboxError::Timeout(format!(
                "query timed out after {}",
                format_timeout_seconds(timeout)
            )));
        }
        if sqlite.primary == PrimaryErrCode::TooBig
            || sqlite.message.contains("too large")
            || sqlite.message.contains("too many terms")
        {
            return Error::Sandbox(SandboxError::LimitExceeded(sqlite.message.clone()));
        }
    }
    err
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
    use std::collections::BTreeMap;

    use super::{
        CteDef, QuerySurface, SandboxQueryOptions, execute_on_sandbox_conn, extract_cte_defs,
        validate_single_statement,
    };
    use crate::{Connection, Musq, query};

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
        let mut conn = Connection::connect_with(&Musq::new()).await?;
        query("CREATE TABLE items (id INTEGER PRIMARY KEY, name TEXT NOT NULL)")
            .execute(&conn)
            .await?;

        let surface = QuerySurface::new()
            .with_temp_view("CREATE TEMP VIEW v_items AS SELECT id, name FROM main.items;")
            .with_allowed_view("v_items");

        let res = execute_on_sandbox_conn(
            &mut conn,
            &surface,
            "SELECT id, name AS label, lower(name) AS lower_name FROM v_items WHERE id < 0",
            &BTreeMap::new(),
            &SandboxQueryOptions::new(),
        )
        .await?;

        assert!(!res.truncated);
        assert!(res.rows.is_empty());
        assert_eq!(res.columns, ["id", "label", "lower_name"]);

        conn.close().await?;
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
