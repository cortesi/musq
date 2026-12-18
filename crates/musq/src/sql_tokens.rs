//! Token boundaries for SQLite statements. SQLite remains the parser and
//! authorizer. No decision to allow a read depends on this scanner alone.

use std::{borrow::Cow, iter};

use crate::{SandboxError, SandboxRejection};

/// The lexical class of a SQLite token.
#[derive(Debug, Copy, Clone, PartialEq, Eq)]
pub enum SqlTokenKind {
    /// An unquoted identifier or keyword.
    Word,
    /// An identifier in double quotes, backticks or brackets.
    QuotedIdentifier,
    /// A number, text literal or blob literal.
    Literal,
    /// A variable, including its prefix.
    Parameter,
    /// An operator or punctuation mark.
    Symbol,
}

/// A token with its original spelling and byte offset.
#[derive(Debug, Copy, Clone, PartialEq, Eq)]
pub struct SqlToken<'a> {
    /// The token as written, including any delimiters.
    pub text: &'a str,
    /// Byte offset of the first character in the input SQL.
    pub start: usize,
    /// The token class.
    pub kind: SqlTokenKind,
}

impl<'a> SqlToken<'a> {
    /// The unescaped name of a word or quoted identifier. A keyword is a word.
    #[must_use]
    pub fn identifier(&self) -> Option<Cow<'a, str>> {
        match self.kind {
            SqlTokenKind::Word => Some(Cow::Borrowed(self.text)),
            SqlTokenKind::QuotedIdentifier => unquote(self.text),
            _ => None,
        }
    }
}

/// Unquote both identifiers and names in single quotes in identifier positions.
pub fn unquote(text: &str) -> Option<Cow<'_, str>> {
    let quote = *text.as_bytes().first()?;
    let body = text.get(1..text.len() - 1)?;
    let pair = match quote {
        b'"' => "\"\"",
        b'\'' => "''",
        b'`' => "``",
        b'[' => return Some(Cow::Borrowed(body)),
        _ => return None,
    };
    Some(if body.contains(pair) {
        Cow::Owned(body.replace(pair, &pair[..1]))
    } else {
        Cow::Borrowed(body)
    })
}

/// Read SQLite tokens, skipping whitespace and comments. An unterminated
/// quote, comment or variable suffix ends the iterator with a rejection.
/// This does not validate syntax or resolve object names.
pub fn sql_tokens(sql: &str) -> impl Iterator<Item = crate::Result<SqlToken<'_>>> {
    let mut pos = 0;
    iter::from_fn(move || {
        while pos < sql.len() {
            if pos == 0
                && let Some(offset) = sql.find('\0')
            {
                pos = sql.len();
                return Some(Err(SandboxError::Rejected(
                    SandboxRejection::InvalidSyntax { offset },
                )
                .into()));
            }
            let start = pos;
            let tail = &sql[start..];
            match next_token(tail) {
                Some((kind, len)) => {
                    pos += len;
                    if let Some(kind) = kind {
                        return Some(Ok(SqlToken {
                            text: &tail[..len],
                            start,
                            kind,
                        }));
                    }
                }
                None => {
                    pos = sql.len();
                    return Some(Err(SandboxError::Rejected(
                        SandboxRejection::InvalidSyntax { offset: start },
                    )
                    .into()));
                }
            }
        }
        None
    })
}

/// Test a byte inside an unquoted SQLite identifier.
fn id_byte(b: u8) -> bool {
    b.is_ascii_alphanumeric() || b >= 0x80 || matches!(b, b'_' | b'$')
}

/// Return the token class and byte length. Trivia has no class.
fn next_token(s: &str) -> Option<(Option<SqlTokenKind>, usize)> {
    use SqlTokenKind::{Literal, Parameter, QuotedIdentifier, Symbol, Word};
    let b = s.as_bytes();
    let token = match b[0] {
        c if c.is_ascii_whitespace() => return Some((None, 1)),
        b'-' if s.starts_with("--") => return Some((None, s.find('\n').unwrap_or(s.len()))),
        b'/' if s.starts_with("/*") => {
            let end = s[2..].find("*/")?;
            return Some((None, end + 4));
        }
        0xef if s.starts_with('\u{feff}') => return Some((None, 3)),
        b'\'' => (Literal, delimited(b)?),
        b'x' | b'X' if b.get(1) == Some(&b'\'') => (Literal, 1 + delimited(&b[1..])?),
        b'"' | b'`' | b'[' => (QuotedIdentifier, delimited(b)?),
        b'?' => (
            Parameter,
            1 + b[1..].iter().take_while(|c| c.is_ascii_digit()).count(),
        ),
        b'$' | b':' | b'@' | b'#' => (Parameter, variable(b)?),
        b'0'..=b'9' => (Literal, number(b)),
        b'.' if b.get(1).is_some_and(u8::is_ascii_digit) => (Literal, number(b)),
        c if id_byte(c) => (Word, b.iter().take_while(|c| id_byte(**c)).count()),
        _ if s.starts_with("->>") => (Symbol, 3),
        _ if matches!(
            b.get(..2),
            Some(b"||" | b"->" | b"==" | b"!=" | b"<>" | b"<<" | b">>" | b"<=" | b">=")
        ) =>
        {
            (Symbol, 2)
        }
        _ => (Symbol, 1),
    };
    Some((Some(token.0), token.1))
}

/// Scan one quoted literal or identifier, including any doubled delimiters.
fn delimited(b: &[u8]) -> Option<usize> {
    let close = if b[0] == b'[' { b']' } else { b[0] };
    let mut i = 1;
    while i < b.len() {
        if b[i] == close {
            if close == b']' || b.get(i + 1) != Some(&close) {
                return Some(i + 1);
            }
            i += 1;
        }
        i += 1;
    }
    None
}

/// SQLite accepts Tcl namespaces and a suffix in parentheses on variables.
/// Quotes and semicolons inside the suffix are part of the name.
fn variable(b: &[u8]) -> Option<usize> {
    let mut i = 1;
    let mut has_name = false;
    while i < b.len() {
        if id_byte(b[i]) {
            has_name = true;
            i += 1;
        } else if b[i..].starts_with(b"::") {
            i += 2;
        } else if has_name && b[i] == b'(' {
            i += 1;
            while i < b.len() && !b[i].is_ascii_whitespace() && b[i] != b')' {
                i += 1;
            }
            if b.get(i) != Some(&b')') {
                return None;
            }
            return Some(i + 1);
        } else {
            break;
        }
    }
    Some(i)
}

/// Scan digits, separators and an optional fraction and exponent.
fn number(b: &[u8]) -> usize {
    let mut i = 0;
    if matches!(b.get(..2), Some(b"0x" | b"0X")) {
        return 2 + b[2..]
            .iter()
            .take_while(|c| c.is_ascii_hexdigit() || **c == b'_')
            .count();
    }
    let digits = |start| {
        b[start..]
            .iter()
            .take_while(|c| c.is_ascii_digit() || **c == b'_')
            .count()
    };
    i += digits(i);
    if b.get(i) == Some(&b'.') {
        i += 1 + digits(i + 1);
    }
    if matches!(b.get(i), Some(b'e' | b'E')) {
        let exp = i + 1 + usize::from(matches!(b.get(i + 1), Some(b'+' | b'-')));
        if b.get(exp).is_some_and(u8::is_ascii_digit) {
            i = exp + digits(exp);
        }
    }
    i
}

#[cfg(test)]
mod tests {
    use super::{SqlTokenKind, sql_tokens};

    #[test]
    fn token_boundaries_keep_spelling_and_byte_offsets() -> crate::Result<()> {
        let sql = "SELECT 区, 1_000, 0x9A, .2e-4, x'12', /* ? */ -- ?\n $名::k('?;), 'can''t', col$1->>'?';";
        let tokens = sql_tokens(sql).collect::<crate::Result<Vec<_>>>()?;
        for token in &tokens {
            assert_eq!(
                &sql[token.start..token.start + token.text.len()],
                token.text
            );
        }
        assert_eq!(
            tokens.iter().map(|t| t.text).collect::<Vec<_>>(),
            [
                "SELECT",
                "区",
                ",",
                "1_000",
                ",",
                "0x9A",
                ",",
                ".2e-4",
                ",",
                "x'12'",
                ",",
                "$名::k('?;)",
                ",",
                "'can''t'",
                ",",
                "col$1",
                "->>",
                "'?'",
                ";"
            ]
        );
        assert_eq!(
            tokens
                .iter()
                .filter(|t| t.kind == SqlTokenKind::Parameter)
                .count(),
            1
        );
        assert_eq!(tokens[1].identifier().as_deref(), Some("区"));
        Ok(())
    }

    #[test]
    fn token_boundaries_ignore_spacing_only_between_tokens() -> crate::Result<()> {
        let sql = "a <= :v AND \"a\"\"b\" = `π``π` AND [c] = 'x y'";
        let tokens = sql_tokens(sql).collect::<crate::Result<Vec<_>>>()?;
        assert_eq!(tokens[4].identifier().as_deref(), Some("a\"b"));
        assert_eq!(tokens[6].identifier().as_deref(), Some("π`π"));
        assert_eq!(tokens[8].identifier().as_deref(), Some("c"));
        assert_eq!(tokens[10].identifier(), None);
        for bad in [
            "/*", "'a", "[b", "\"c", "`d", "$a(", "\0", "-- \0", "'x\0y'",
        ] {
            let mut tokens = sql_tokens(bad);
            assert!(tokens.next().unwrap().is_err());
            assert!(tokens.next().is_none());
        }
        Ok(())
    }
}
