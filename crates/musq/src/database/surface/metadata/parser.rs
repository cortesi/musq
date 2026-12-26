//! Read documentation from trusted public view scripts. SQLite owns the DDL
//! grammar.

use std::collections::BTreeMap;

use super::{Location, ViewMetadata};
use crate::{Result, SandboxJoin, SqlToken, SqlTokenKind, sql_tokens::pieces};

/// Keep line comments in the token stream. Other trivia is still present in the
/// source.
pub(in crate::database::surface) fn parse(sql: &str) -> Result<BTreeMap<String, ViewMetadata>> {
    let mut docs = BTreeMap::new();
    let mut statement = Vec::new();
    for piece in pieces(sql) {
        let (kind, start, text) = piece?;
        if text == ";" {
            view(sql, &statement, &mut docs)?;
            statement.clear();
        } else if kind.is_some() || text.starts_with("--") {
            statement.push(SqlToken {
                kind: kind.unwrap_or(SqlTokenKind::Symbol),
                start,
                text,
            });
        }
    }
    view(sql, &statement, &mut docs)?;
    Ok(docs)
}

/// A real comment, never the text of a quoted token.
fn comment(token: &SqlToken<'_>) -> bool {
    token.text.starts_with("--")
}

/// Test a keyword without matching quoted identifiers.
fn keyword(token: &SqlToken<'_>, word: &str) -> bool {
    token.kind == SqlTokenKind::Word && token.text.eq_ignore_ascii_case(word)
}

/// Parse a single CREATE TEMP VIEW statement, after SQLite has checked the DDL.
fn view(
    sql: &str,
    statement: &[SqlToken<'_>],
    docs: &mut BTreeMap<String, ViewMetadata>,
) -> Result<()> {
    let Some(start) = statement.iter().position(|t| !comment(t)) else {
        return Ok(());
    };
    let header = &statement[..start];
    let tokens = &statement[start..];
    let Some(i) = tokens.iter().position(|t| keyword(t, "view")) else {
        return Ok(());
    };
    let Some(end) = tokens.iter().position(|t| keyword(t, "as")) else {
        return Ok(());
    };
    if end <= i {
        return Ok(());
    }
    let name_tokens = &tokens[i + 1..end];
    let name_end = name_tokens
        .iter()
        .position(|t| t.text == "(")
        .unwrap_or(name_tokens.len());
    let Some(name) = name_tokens[..name_end]
        .iter()
        .rev()
        .find_map(SqlToken::identifier)
    else {
        return Ok(());
    };
    let mut meta = leading(sql, header, tokens[0].start)?;
    if let Some(list) = name_tokens.get(name_end + 1..) {
        columns(sql, list, true, &mut meta)?;
    }
    if let Some(query) = result(&tokens[end + 1..]) {
        columns(sql, query, false, &mut meta)?;
    }
    if meta != ViewMetadata::default() && docs.insert(name.to_ascii_lowercase(), meta).is_some() {
        return Err(Location::at(sql, tokens[0].start).error("duplicate public view"));
    }
    Ok(())
}

/// Require consecutive lines of comments, each starting its own line.
fn leading(sql: &str, header: &[SqlToken<'_>], start: usize) -> Result<ViewMetadata> {
    let mut first = header.len();
    let mut next = start;
    for t in header.iter().rev() {
        let gap = &sql[t.start + t.text.len()..next];
        let line = sql[..t.start].rsplit('\n').next().unwrap_or_default();
        if !line.trim().is_empty() || !gap.trim().is_empty() || gap.matches('\n').count() != 1 {
            break;
        }
        next = t.start;
        first -= 1;
    }
    let mut meta = ViewMetadata::default();
    let mut description = Vec::new();
    for t in &header[first..] {
        let text = t.text[2..].trim();
        if text.starts_with('@') {
            let loc = Location::at(
                sql,
                t.start + (t.text.len() - t.text[2..].trim_start().len()),
            );
            directive(&mut meta, text, loc)?;
        } else {
            description.push(text);
        }
    }
    if !description.is_empty() {
        meta.description = Some(description.join("\n"));
    }
    Ok(meta)
}

/// Ignore SELECTs inside parenthesized CTE bodies.
fn result<'a, 's>(tokens: &'a [SqlToken<'s>]) -> Option<&'a [SqlToken<'s>]> {
    let mut depth: usize = 0;
    for (i, t) in tokens.iter().enumerate() {
        match t.text {
            "(" => depth += 1,
            ")" => depth = depth.saturating_sub(1),
            _ if depth == 0 && keyword(t, "select") => return Some(&tokens[i + 1..]),
            _ => (),
        }
    }
    None
}

/// Stop before the first FROM or any clause that can follow a result without
/// FROM.
fn clause(t: &SqlToken<'_>) -> bool {
    [
        "from",
        "where",
        "group",
        "having",
        "window",
        "order",
        "limit",
        "union",
        "except",
        "intersect",
    ]
    .iter()
    .any(|word| keyword(t, word))
}

/// Position of a column and source line of its final token or trailing comma.
#[derive(Default)]
struct List {
    /// Top-level spellings distinguish a wildcard from multiplication and
    /// count(*).
    item: Vec<String>,
    /// Column index.
    index: usize,
    /// A wildcard makes all positions in this SELECT list ambiguous.
    wildcard: bool,
    /// A same-line comment can follow an item or its separating comma.
    last: Option<(usize, usize)>,
    /// First documentation in the list.
    doc: Option<Location>,
}

impl List {
    /// Close one result item.
    fn finish(&mut self) {
        self.wildcard |= matches!(self.item.as_slice(),[star] if star=="*")
            || matches!(self.item.as_slice(),[_,dot,star] if dot=="." && star=="*");
        self.item.clear();
        self.index += 1;
    }
}

/// Bind result comments by index. A comment inside a nested expression has no
/// effect.
fn columns(
    sql: &str,
    tokens: &[SqlToken<'_>],
    explicit: bool,
    meta: &mut ViewMetadata,
) -> Result<()> {
    let mut depth: usize = 0;
    let mut list = List::default();
    for t in tokens {
        if t.text == ")" {
            if depth == 0 {
                break;
            }
            depth -= 1;
        }
        if depth == 0 {
            if !explicit && clause(t) {
                break;
            }
            if comment(t) {
                if let Some((index, end)) = list.last.take()
                    && !sql[end..t.start].contains('\n')
                {
                    let loc = Location::at(sql, t.start);
                    list.doc.get_or_insert(loc);
                    if meta
                        .positions
                        .insert(index, (loc, t.text[2..].trim().to_owned()))
                        .is_some()
                    {
                        return Err(loc.error("conflicting column comments"));
                    }
                }
                continue;
            }
            if !explicit
                && list.index == 0
                && list.item.is_empty()
                && (keyword(t, "all") || keyword(t, "distinct"))
            {
                continue;
            }
            list.last = Some((list.index, t.start + t.text.len()));
            if t.text == "," {
                list.finish();
            } else {
                list.item.push(t.text.to_owned());
            }
        }
        if t.text == "(" {
            depth += 1;
        }
    }
    list.finish();
    if let Some(loc) = list.doc
        && list.wildcard
    {
        return Err(loc.error("column comment on wildcard SELECT"));
    }
    Ok(())
}

/// Parse exactly one directive. Keep quoted punctuation and comment markers
/// intact.
fn directive(meta: &mut ViewMetadata, text: &str, loc: Location) -> Result<()> {
    let mut parts = Vec::new();
    let mut description = None;
    for item in pieces(text) {
        let (kind, start, word) = item.map_err(|_| loc.error("invalid directive token"))?;
        if let Some(kind) = kind {
            parts.push(SqlToken {
                kind,
                start,
                text: word,
            })
        } else if let Some(prose) = word.strip_prefix("--") {
            description = Some(prose.trim().to_owned());
        } else if !word.trim().is_empty() {
            return Err(loc.error("unexpected comment"));
        }
    }
    let mut input = parts.as_slice();
    let name = take(&mut input)
        .ok_or_else(|| loc.error("missing directive"))?
        .text;
    let local = tuple(&mut input).ok_or_else(|| loc.error("expected column name or tuple"))?;
    match name {
        "@key" if description.is_none() && input.is_empty() => meta.key(local, loc),
        "@join" if eat(&mut input, "->") => {
            let relation =
                identifier(&mut input).ok_or_else(|| loc.error("missing target relation"))?;
            let target = if eat(&mut input, ".") {
                identifier(&mut input).map(|x| vec![x])
            } else if input.first().is_some_and(|t| t.text == "(") {
                tuple(&mut input)
            } else {
                None
            };
            let target = target.ok_or_else(|| loc.error("invalid target columns"))?;
            if !input.is_empty() || local.len() != target.len() {
                return Err(loc.error("invalid join arity or trailing terms"));
            }
            meta.join(
                SandboxJoin {
                    relation,
                    columns: local.into_iter().zip(target).collect(),
                    cardinality: None,
                    description,
                },
                loc,
            )
        }
        _ => Err(loc.error("invalid @key or @join directive")),
    }
}

/// Consume one token.
fn take<'s>(tokens: &mut &[SqlToken<'s>]) -> Option<SqlToken<'s>> {
    let (first, rest) = tokens.split_first()?;
    *tokens = rest;
    Some(*first)
}

/// Consume punctuation only on a match.
fn eat(tokens: &mut &[SqlToken<'_>], symbol: &str) -> bool {
    tokens.first().is_some_and(|t| t.text == symbol) && take(tokens).is_some()
}

/// Decode a SQLite identifier and preserve its case.
fn identifier(tokens: &mut &[SqlToken<'_>]) -> Option<String> {
    take(tokens)?
        .identifier()
        .map(|s| s.into_owned())
        .filter(|s| !s.is_empty())
}

/// A bare column or a parenthesized list.
fn tuple(tokens: &mut &[SqlToken<'_>]) -> Option<Vec<String>> {
    if !eat(tokens, "(") {
        return Some(vec![identifier(tokens)?]);
    }
    let mut names = vec![identifier(tokens)?];
    while eat(tokens, ",") {
        names.push(identifier(tokens)?);
    }
    eat(tokens, ")").then_some(names)
}
