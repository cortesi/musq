//! Bind declarations once, after SQLite resolves result columns.

use std::collections::{BTreeMap, BTreeSet};

use super::ViewMetadata;
use crate::{Error, Result, SandboxJoin};
mod parser;
pub(super) use parser::parse;

/// One-based source line and column. Zero denotes programmatic metadata.
#[derive(Debug, Clone, Copy, Default, Eq, PartialEq)]
pub(in crate::database) struct Location(usize, usize);

impl Location {
    /// Count source characters, including quoted non-ASCII names.
    pub(super) fn at(sql: &str, start: usize) -> Self {
        let before = &sql[..start];
        Self(
            before.matches('\n').count() + 1,
            before
                .rsplit('\n')
                .next()
                .unwrap_or_default()
                .chars()
                .count()
                + 1,
        )
    }
    /// Programmatic declarations do not have a source position.
    pub(super) fn coordinates(self) -> Option<(usize, usize)> {
        (self.0 != 0).then_some((self.0, self.1))
    }

    /// Trusted declaration failure.
    fn error(self, message: &str) -> Error {
        if self.0 == 0 {
            return Error::Configuration(message.to_owned());
        }
        Error::Configuration(format!("public views:{}:{}: {message}", self.0, self.1))
    }
}

/// Key terms must form a nonempty set even when differently quoted.
fn distinct<'a>(terms: impl Iterator<Item = &'a String>) -> bool {
    let mut seen = BTreeSet::new();
    for term in terms {
        if term.is_empty() || !seen.insert(term.to_ascii_lowercase()) {
            return false;
        }
    }
    !seen.is_empty()
}

impl ViewMetadata {
    /// Record a complete documented key.
    pub(super) fn key(&mut self, names: Vec<String>, location: Location) -> Result<()> {
        if !distinct(names.iter())
            || self.keys.iter().any(|old| {
                old.len() == names.len()
                    && old
                        .iter()
                        .all(|n| names.iter().any(|v| v.eq_ignore_ascii_case(n)))
            })
        {
            return Err(location.error("duplicate or invalid key"));
        }
        self.keys.push(names);
        self.key_locations.push(location);
        Ok(())
    }

    /// Reject duplicate endpoints regardless of pair order.
    pub(super) fn join(&mut self, join: SandboxJoin, location: Location) -> Result<()> {
        if join.relation.is_empty()
            || !distinct(join.columns.iter().map(|(a, _)| a))
            || !distinct(join.columns.iter().map(|(_, b)| b))
            || self.joins.iter().any(|old| {
                old.relation.eq_ignore_ascii_case(&join.relation)
                    && old.columns.len() == join.columns.len()
                    && old.columns.iter().all(|(a, b)| {
                        join.columns
                            .iter()
                            .any(|(c, d)| a.eq_ignore_ascii_case(c) && b.eq_ignore_ascii_case(d))
                    })
            })
        {
            return Err(location.error("duplicate or invalid join"));
        }
        self.joins.push(join);
        self.join_locations.push(location);
        Ok(())
    }
}

/// Merge disjoint documentation only. Never choose one competing description.
pub(super) fn merge(
    out: &mut BTreeMap<String, ViewMetadata>,
    other: BTreeMap<String, ViewMetadata>,
) -> Result<()> {
    for (name, meta) in other {
        let current = out.entry(name.to_ascii_lowercase()).or_default();
        if let Some(text) = meta.description
            && current.description.replace(text).is_some()
        {
            return Err(Error::Configuration(format!(
                "duplicate description for {name}"
            )));
        }
        for (key, text) in meta.columns {
            if current
                .columns
                .insert(key.to_ascii_lowercase(), text)
                .is_some()
            {
                return Err(Error::Configuration(format!(
                    "duplicate description for {name}.{key}"
                )));
            }
        }
        for (i, (loc, text)) in meta.positions {
            if current.positions.insert(i, (loc, text)).is_some() {
                return Err(loc.error("duplicate positional comment"));
            }
        }
        for (i, key) in meta.keys.into_iter().enumerate() {
            current.key(key, meta.key_locations.get(i).copied().unwrap_or_default())?;
        }
        for (i, join) in meta.joins.into_iter().enumerate() {
            current.join(
                join,
                meta.join_locations.get(i).copied().unwrap_or_default(),
            )?;
        }
    }
    Ok(())
}

/// Require complete keys and joins on the full public surface. Omit a
/// relationship to an unselected relation at discovery time.
pub(in crate::database) fn validate(
    surface: &super::QuerySurface,
    shapes: &BTreeMap<String, &[String]>,
) -> Result<()> {
    for (name, meta) in &surface.view_metadata {
        let Some(columns) = shapes.get(name) else {
            if surface.diagnostic.is_some()
                && !surface
                    .allowed_views
                    .iter()
                    .any(|v| v.eq_ignore_ascii_case(name))
            {
                return Err(surface.diagnose(name, None, None, "unknown documented view"));
            }
            continue;
        };
        let issue = |location: Location, dependency: &str, reason: &str| {
            let source = location.coordinates();
            surface.diagnose(name, source, Some(dependency), reason)
        };
        for (i, (loc, _)) in &meta.positions {
            let column = columns
                .get(*i)
                .ok_or_else(|| issue(*loc, "column comment", "column comment out of range"))?;
            if meta.columns.contains_key(&column.to_ascii_lowercase()) {
                return Err(issue(*loc, column, "duplicate column description"));
            }
        }
        let present = |name: &str| columns.iter().any(|c| c.eq_ignore_ascii_case(name));
        if let Some(column) = meta.columns.keys().find(|k| !present(k)) {
            return Err(issue(
                Location::default(),
                column,
                "unknown documented column",
            ));
        }
        for (i, key) in meta.keys.iter().enumerate() {
            if let Some(column) = key.iter().find(|k| !present(k)) {
                return Err(issue(meta.key_locations[i], column, "unknown @key column"));
            }
        }
        for (i, join) in meta.joins.iter().enumerate() {
            let target = join.relation.to_ascii_lowercase();
            let known = surface
                .allowed_views
                .iter()
                .any(|r| r.eq_ignore_ascii_case(&target))
                || surface
                    .declarations
                    .iter()
                    .any(|d| d.exports.iter().any(|r| r.eq_ignore_ascii_case(&target)));
            if !known {
                return Err(issue(meta.join_locations[i], &target, "unknown @join view"));
            }
            for (a, b) in &join.columns {
                if !present(a) {
                    return Err(issue(
                        meta.join_locations[i],
                        a,
                        "unknown @join source column",
                    ));
                }
                if shapes
                    .get(&target)
                    .is_some_and(|cols| !cols.iter().any(|c| c.eq_ignore_ascii_case(b)))
                {
                    return Err(issue(
                        meta.join_locations[i],
                        &format!("{target}.{b}"),
                        "unknown @join target column",
                    ));
                }
            }
        }
    }
    Ok(())
}

#[cfg(test)]
mod tests;
