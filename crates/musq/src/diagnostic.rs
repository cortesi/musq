//! Public diagnostics for rejected sandbox statements.
use crate::{
    ActionCode, CardinalityError, SandboxError, SandboxFailureKind, SandboxRejection, SandboxStage,
    SqlToken, SqlTokenKind, error::PrimaryErrCode, sql_tokens,
};

/// What the caller can correct in a sandbox statement.
#[derive(Debug, PartialEq, Eq)]
#[non_exhaustive]
pub enum StatementIssue {
    /// Invalid SQL or an invalid token.
    Syntax,
    /// The last part of the caller's column reference, when available.
    UnknownColumn(Option<String>),
    /// An unknown or disallowed function.
    Function,
    /// A missing or inaccessible relation.
    Relation,
    /// A write or administrative operation on a reader.
    Write,
    /// Invalid arguments, bindings, statement count or result shape.
    Argument,
}

/// A statement error safe to show to the caller who submitted the SQL.
/// Names come only from that caller's statement and parameter keys.
#[derive(Debug)]
#[non_exhaustive]
pub struct StatementDiagnostic {
    /// Category for the host's error code and optional suggestions.
    pub issue: StatementIssue,
    /// Description including a location if SQLite identified one.
    pub message: String,
    /// Zero-based byte offset in the submitted SQL.
    pub offset: Option<usize>,
    /// Optional advice independent of the host's schema.
    pub hint: Option<&'static str>,
}

impl SandboxError {
    /// Describe a caller error on a read-only sandbox. Supply the unmodified
    /// statement, or an empty string when the text is unavailable. A host,
    /// setup, execution or resource failure needs separate handling. Never
    /// fall back to printing the underlying error to the caller.
    #[must_use]
    pub fn statement_diagnostic(&self, sql: &str) -> Option<StatementDiagnostic> {
        use StatementIssue as Issue;

        let argument = |message| (Issue::Argument, message);
        let mut offset = None;
        let mut hint = None;
        let (issue, message) = match self {
            Self::Binding(error) => argument(error.to_string()),
            Self::InvalidParameter(_) => argument("Invalid SQL parameter.".into()),
            Self::Cardinality(error) => {
                hint = match error {
                    CardinalityError::TooManyRows => Some(
                        "Use query for several rows, or narrow the WHERE clause or add LIMIT 1.",
                    ),
                    CardinalityError::ColumnCount { .. } => {
                        Some("Select exactly one column for a scalar result.")
                    }
                    CardinalityError::DuplicateName => {
                        Some("Give each column a distinct alias or request arrays.")
                    }
                    CardinalityError::IncompatibleColumns => None,
                };
                argument(error.to_string())
            }
            Self::Rejected(reason) => match reason {
                SandboxRejection::InvalidSyntax { offset: pos } => {
                    offset = Some(*pos);
                    (Issue::Syntax, reason.to_string())
                }
                SandboxRejection::UnknownRelation => unavailable_relation(),
                SandboxRejection::Empty | SandboxRejection::Multiple => {
                    hint = Some("Pass exactly one read-only SQL statement per call.");
                    argument(reason.to_string())
                }
                SandboxRejection::CteCollision => {
                    hint = Some("Rename the CTE so it does not shadow a protected relation.");
                    argument(reason.to_string())
                }
                SandboxRejection::Explain => argument("Use the reader's explain method.".into()),
                SandboxRejection::StatementKind => read_only(),
                _ => return None,
            },
            Self::Denied(denial) if denial.stage == SandboxStage::Prepare => {
                if denial.is_write_or_admin() {
                    read_only()
                } else if denial.action == ActionCode::Function {
                    unavailable_function()
                } else {
                    unavailable_relation()
                }
            }
            Self::Sqlite(failure) if failure.stage == SandboxStage::Prepare => match failure.kind {
                SandboxFailureKind::Syntax | SandboxFailureKind::UnknownColumn => {
                    offset = failure.offset;
                    located_issue(failure.kind, sql, offset)
                }
                SandboxFailureKind::UnknownFunction => unavailable_function(),
                SandboxFailureKind::UnknownRelation | SandboxFailureKind::Unauthorized => {
                    unavailable_relation()
                }
                SandboxFailureKind::Other if failure.primary == PrimaryErrCode::Error => {
                    hint = Some("Check the statement. Use a read-only SQLite query.");
                    argument("SQLite could not prepare the statement.".into())
                }
                _ => return None,
            },
            _ => return None,
        };
        Some(StatementDiagnostic {
            issue,
            message,
            offset,
            hint,
        })
    }
}

/// Absent and hidden relations have the same public diagnostic.
fn unavailable_relation() -> (StatementIssue, String) {
    (
        StatementIssue::Relation,
        "The relation is unavailable.".into(),
    )
}

/// Never disclose a registered private function.
fn unavailable_function() -> (StatementIssue, String) {
    (
        StatementIssue::Function,
        "This function is unavailable.".into(),
    )
}

/// The authorizer refused a write or an administrative operation.
fn read_only() -> (StatementIssue, String) {
    (
        StatementIssue::Write,
        "This reader is read-only. Use a SELECT statement.".into(),
    )
}

/// Recover only an identifier at a known token boundary in the caller's SQL.
/// In particular, a literal, comment or bind value is never a syntax excerpt.
fn located_issue(
    kind: SandboxFailureKind,
    sql: &str,
    offset: Option<usize>,
) -> (StatementIssue, String) {
    let mut tokens = sql_tokens(sql).map_while(Result::ok);
    let token = offset.and_then(|pos| tokens.find(|t| t.start >= pos).filter(|t| t.start == pos));
    let (issue, mut message) = if kind == SandboxFailureKind::UnknownColumn {
        match token.and_then(|first| column_reference(first, tokens)) {
            Some((reference, name)) => (
                StatementIssue::UnknownColumn(Some(name)),
                format!("unknown column `{reference}`"),
            ),
            None => (StatementIssue::UnknownColumn(None), kind.to_string()),
        }
    } else {
        (StatementIssue::Syntax, kind.to_string())
    };
    if let Some(pos) = offset {
        message.push_str(&format!(" at byte {pos}"));
        if kind == SandboxFailureKind::Syntax
            && let Some(t) = token
            && t.kind == SqlTokenKind::Word
            && printable(t.text)
        {
            message.push_str(&format!(" near `{}`", t.text));
        }
    }
    (issue, message)
}

/// Keep the qualified reference for display and the last identifier for
/// suggestions.
fn column_reference<'a>(
    first: SqlToken<'a>,
    mut tokens: impl Iterator<Item = SqlToken<'a>>,
) -> Option<(String, String)> {
    let mut name = first.identifier()?;
    let mut reference = name.to_string();
    for _ in 1..3 {
        if tokens.next().is_none_or(|t| t.text != ".") {
            break;
        }
        name = tokens.next()?.identifier()?;
        reference.push('.');
        reference.push_str(&name);
    }
    (!name.is_empty() && printable(&reference)).then(|| (reference, name.into_owned()))
}

/// Keep a diagnostic on one line and bound the amount of caller text.
fn printable(name: &str) -> bool {
    name.len() <= 128 && !name.contains(['`', '\n', '\r']) && !name.contains(char::is_control)
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::SandboxFailure;

    fn syntax(stage: SandboxStage, pos: usize) -> SandboxError {
        SandboxError::Sqlite(SandboxFailure {
            stage,
            kind: SandboxFailureKind::Syntax,
            primary: PrimaryErrCode::Error,
            extended: None,
            offset: Some(pos),
        })
    }

    #[test]
    fn syntax_uses_only_whole_words_at_caller_byte_offsets() {
        let sql = "SELECT '雪' indexed";
        let pos = sql.find("indexed").unwrap();
        let error = syntax(SandboxStage::Prepare, pos)
            .statement_diagnostic(sql)
            .unwrap();
        assert_eq!(error.offset, Some(pos));
        assert_eq!(
            error.message,
            "invalid SQL syntax at byte 13 near `indexed`"
        );
        for (sql, pos) in [
            ("'secret'", 0),
            ("'secret'", 1),
            ("/* secret */", 3),
            (":secret", 0),
            ("secret", 1),
            ("雪", 1),
            ("1234", 0),
            ("", 5),
            ("\"secret\"", 0),
        ] {
            let detail = syntax(SandboxStage::Prepare, pos)
                .statement_diagnostic(sql)
                .unwrap();
            assert_eq!(detail.message, format!("invalid SQL syntax at byte {pos}"));
        }
    }

    #[test]
    fn private_stages_and_raw_messages_are_never_quoted() {
        for stage in [
            SandboxStage::Open,
            SandboxStage::Setup,
            SandboxStage::Execute,
        ] {
            assert!(syntax(stage, 0).statement_diagnostic("secret").is_none());
        }
        let detail = SandboxError::InvalidParameter("secret".into())
            .statement_diagnostic("")
            .unwrap();
        assert_eq!(detail.message, "Invalid SQL parameter.");
    }

    #[test]
    fn column_suggestions_preserve_qualified_and_quoted_identifiers() {
        let column = |sql| located_issue(SandboxFailureKind::UnknownColumn, sql, Some(0));
        assert_eq!(
            column("v.\"missing.col\"").0,
            StatementIssue::UnknownColumn(Some("missing.col".into()))
        );
        for sql in ["\"line\nbreak\"", "'secret'", ":secret", &"x".repeat(129)] {
            assert_eq!(
                column(sql),
                (
                    StatementIssue::UnknownColumn(None),
                    "unknown column at byte 0".into()
                )
            );
        }
    }
}
