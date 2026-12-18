//! Strict parameter matching for authorized statements.

use std::collections::{BTreeMap, BTreeSet};

use crate::{BindingError, Error, Result, SandboxError, Value, sqlite::statement::StatementHandle};

/// Inputs for a single sandbox statement. A missing input is distinct from
/// a supplied [`Value::Null`]. Unused inputs are errors.
#[derive(Clone, Debug, Default)]
pub enum SandboxBindings {
    /// No host parameters.
    #[default]
    None,
    /// One value per slot. Use either anonymous question marks or contiguous
    /// numbered slots starting at `?1`. A numbered slot may occur repeatedly.
    Positional(Vec<Value>),
    /// A map of names with one optional SQLite prefix (`:`, `@`, or `$`).
    /// Use [`Self::named`] to detect duplicate keys before building a map.
    Named(BTreeMap<String, Value>),
}

/// Wrap a mismatch without including any bound value.
fn invalid(error: BindingError) -> Error {
    SandboxError::Binding(error).into()
}

/// Strip at most one prefix. A second prefix cannot become another key
/// if a normalized name passes through this function again.
fn key(name: &str) -> Result<&str> {
    let bare = name.strip_prefix([':', '@', '$']).unwrap_or(name);
    if bare.bytes().all(|c| c.is_ascii_digit()) || bare.starts_with([':', '@', '$', '?', '#']) {
        return Err(invalid(BindingError::InvalidName(name.to_owned())));
    }
    Ok(bare)
}

/// SQLite can give `:a, ?1` and `:a, :a` exactly the same slot metadata.
/// Reject mixed styles before SQLite loses the distinction.
#[derive(Clone, Copy, PartialEq, Eq)]
pub enum Style {
    /// Unnamed slots in order of appearance.
    Anonymous,
    /// Explicit slot numbers.
    Numbered,
    /// Named slots with one of the supported prefixes.
    Named,
}

impl Style {
    /// Classify a parameter token before SQLite assigns its slot.
    pub(crate) fn of(token: &str) -> Result<Self> {
        if token == "?" {
            return Ok(Self::Anonymous);
        }
        if let Some(digits) = token.strip_prefix('?') {
            if digits.starts_with('0') || digits.parse::<i32>().is_err() {
                return Err(invalid(BindingError::InvalidPosition(token.to_owned())));
            }
            return Ok(Self::Numbered);
        }
        key(token)?;
        Ok(Self::Named)
    }
}

impl SandboxBindings {
    /// Normalize keys and reject duplicate names, including prefix aliases.
    /// An empty input yields [`Self::None`].
    pub fn named(entries: impl IntoIterator<Item = (String, Value)>) -> Result<Self> {
        let mut named = BTreeMap::new();
        for (name, value) in entries {
            let name = key(&name)?;
            if named.insert(name.to_owned(), value).is_some() {
                return Err(invalid(BindingError::DuplicateName(name.to_owned())));
            }
        }
        Ok(if named.is_empty() {
            Self::None
        } else {
            Self::Named(named)
        })
    }

    /// Check the actual authorized statement immediately before its first step.
    pub(crate) fn bind(&self, handle: &StatementHandle) -> Result<usize> {
        let count = handle.bind_parameter_count();
        let mut named = BTreeMap::new();
        let mut anonymous = false;
        for slot in 1..=count {
            match handle.bind_parameter_name(slot) {
                None => anonymous = true,
                Some(name) if name.starts_with('?') => {
                    if anonymous || name[1..].parse::<usize>() != Ok(slot) {
                        return Err(invalid(BindingError::InvalidPosition(name)));
                    }
                }
                Some(name) => {
                    let bare = key(&name)?;
                    if named.insert(bare.to_owned(), slot).is_some() {
                        return Err(invalid(BindingError::DuplicateName(bare.to_owned())));
                    }
                }
            }
        }
        if !named.is_empty() || matches!(self, Self::Named(_)) {
            self.bind_names(handle, &named, count)?;
        } else {
            let values = match self {
                Self::None => &[][..],
                Self::Positional(values) => values,
                Self::Named(_) => unreachable!("named inputs checked above"),
            };
            if values.len() != count {
                return Err(invalid(BindingError::Count {
                    expected: count,
                    supplied: values.len(),
                }));
            }
            for (i, value) in values.iter().enumerate() {
                value.bind(handle, i + 1)?;
            }
        }
        Ok(count)
    }

    /// Bind by normalized name and report missing and unexpected keys together.
    fn bind_names(
        &self,
        handle: &StatementHandle,
        slots: &BTreeMap<String, usize>,
        count: usize,
    ) -> Result<()> {
        if slots.len() != count || matches!(self, Self::Positional(_)) {
            return Err(invalid(BindingError::Mixed));
        }
        let mut seen = BTreeSet::new();
        let mut unexpected = Vec::new();
        if let Self::Named(values) = self {
            for (name, value) in values {
                let bare = key(name)?;
                if !seen.insert(bare) {
                    return Err(invalid(BindingError::DuplicateName(bare.to_owned())));
                }
                if let Some(&slot) = slots.get(bare) {
                    value.bind(handle, slot)?;
                } else {
                    unexpected.push(bare.to_owned());
                }
            }
        }
        let missing: Vec<_> = slots
            .keys()
            .filter(|n| !seen.contains(n.as_str()))
            .cloned()
            .collect();
        if missing.is_empty() && unexpected.is_empty() {
            return Ok(());
        }
        Err(invalid(BindingError::Names {
            missing,
            unexpected,
        }))
    }
}
