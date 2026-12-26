//! Authoring errors are available only to the host that installed the surface.

use std::{
    error::Error as StdError,
    fmt::{self, Display, Formatter},
};

use crate::Error;

/// A declaration error for a trusted application. The cause can identify
/// private tables or functions. Keep this separate from caller-facing results.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct SurfaceDiagnostic {
    /// The offending relation or function, when known.
    pub declaration: Option<String>,
    /// One-based line within the original declaration block.
    pub line: Option<usize>,
    /// One-based character position on that line.
    pub column: Option<usize>,
    /// The dependency or documentation directive that failed.
    pub dependency: Option<String>,
    /// The underlying cause, including SQLite's original diagnostic.
    pub message: String,
}

impl Display for SurfaceDiagnostic {
    fn fmt(&self, f: &mut Formatter<'_>) -> fmt::Result {
        if let Some(name) = &self.declaration {
            write!(f, "{name} ")?;
        }
        if let (Some(line), Some(column)) = (self.line, self.column) {
            write!(f, "{line}:{column} ")?;
        }
        if let Some(dependency) = &self.dependency {
            write!(f, "[{dependency}] ")?;
        }
        f.write_str(&self.message)
    }
}

impl StdError for SurfaceDiagnostic {}

impl From<Error> for SurfaceDiagnostic {
    fn from(error: Error) -> Self {
        Self {
            declaration: None,
            line: None,
            column: None,
            dependency: None,
            message: error.to_string(),
        }
    }
}
