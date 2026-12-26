//! Declarative read-only SQL query surface contributed by modules and hosts.

use std::{
    collections::BTreeMap,
    fmt::{self, Debug, Display, Formatter},
    result::Result as StdResult,
    sync::{Arc, OnceLock},
};

use futures_core::future::BoxFuture;

use super::{
    Database, ReadOnlySandbox, SandboxQueryOptions, SurfaceDiagnostic, catalog::CatalogSource,
};
use crate::{
    Connection, Error, FunctionFlags, Result, SandboxError, SandboxRejection, SandboxWork,
    SchemaCatalog, Value, sqlite::table::Definition,
};

/// Trusted definitions grouped by module.
mod builder;
pub(super) mod metadata;
mod private;
pub(super) use builder::{Declaration, invalid, unique};
pub use builder::{QuerySurfaceBuilder, Scope, TableBuilder};
pub use private::PrivateRows;
pub(super) use private::PrivateTable;

/// Produce the complete surface for one pinned snapshot.
type Resolver = Arc<
    dyn for<'a> Fn(
            &'a Connection,
            &'a SchemaCatalog,
            &'a SandboxWork,
        ) -> BoxFuture<'a, Result<QuerySurface>>
        + Send
        + Sync,
>;

/// Async pre-authorizer connection hook executed on a fresh read-only sandbox
/// connection after connection limits and before `TEMP` views, per-statement
/// limits and the SQLite authorizer are installed.
///
/// The hook receives the mutable [`Connection`] (opened read-only with full
/// access to base tables before the authorizer is attached) and the SQL text
/// of the incoming query. The final argument is the operation budget.
/// Check it between bounded units of work. Charge any additional I/O,
/// decoding and scratch memory before using them.
pub type SandboxPrepareHook = Arc<
    dyn for<'a> Fn(&'a mut Connection, &'a str, &'a SandboxWork) -> BoxFuture<'a, Result<()>>
        + Send
        + Sync,
>;

/// Public function documentation. Empty fields express no claim.
#[derive(Debug, Clone, Default, PartialEq, Eq, Hash)]
pub struct FunctionMetadata {
    /// Grouping label.
    pub purpose: Option<String>,
    /// Public meaning.
    pub description: Option<String>,
    /// Call syntax.
    pub signature: Option<String>,
    /// Input and result bounds.
    pub limits: Option<String>,
    /// Host-reviewed examples.
    pub examples: Vec<String>,
}

/// Optional host-supplied documentation for one allowlisted sandbox view and
/// its projected columns.
#[derive(Debug, Clone, Default, PartialEq, Eq)]
pub struct ViewMetadata {
    /// Human-readable description of the view.
    pub description: Option<String>,
    /// Optional column descriptions keyed by lowercased column name.
    pub columns: BTreeMap<String, String>,
    /// Unique tuples, in declaration order.
    pub(super) keys: Vec<Vec<String>>,
    /// Ordered pairs of columns.
    pub(super) joins: Vec<crate::SandboxJoin>,
    /// Comments bound by result position when SQLite resolves the shape.
    pub(super) positions: BTreeMap<usize, (metadata::Location, String)>,
    /// Coordinates of key declarations.
    key_locations: Vec<metadata::Location>,
    /// Coordinates of join declarations.
    join_locations: Vec<metadata::Location>,
}

/// Declarative read-only SQL surface exposed by a [`crate::Module`] or host to
/// [`crate::ReadOnlySandbox`].
#[derive(Clone, Default)]
pub struct QuerySurface {
    /// Only the host's explicit validation pass supplies this sink.
    pub(super) diagnostic: Option<Arc<OnceLock<SurfaceDiagnostic>>>,
    /// Metadata retained solely to validate the original declarations.
    pub(super) hidden_metadata: BTreeMap<String, ViewMetadata>,
    /// Immutable groups of trusted declarations.
    pub(super) declarations: Vec<Arc<Declaration>>,
    /// Inventory of the active snapshot, absent on an unresolved declaration.
    pub(super) catalog: Option<Arc<SchemaCatalog>>,
    /// A single resolver owns the snapshot selection.
    resolvers: Vec<(CatalogSource, Resolver)>,
    /// `CREATE TEMP VIEW ...` DDL scripts executed before authorizer
    /// installation.
    pub temp_views: Vec<String>,
    /// Allowlisted `TEMP` views and table functions exposed to sandboxed
    /// queries.
    pub allowed_views: Vec<String>,
    /// Extra SQL scalar or aggregate function names allowlisted alongside the
    /// built-in safe read-only function set.
    pub allowed_functions: Vec<String>,
    /// Pre-authorizer connection preparation hooks (for example, registering
    /// custom scalar functions or loading lookup state).
    pub prepare_hooks: Vec<SandboxPrepareHook>,
    /// Optional view and column descriptions keyed by lowercased view name.
    pub view_metadata: BTreeMap<String, ViewMetadata>,
    /// Guidance for public functions only.
    pub function_metadata: BTreeMap<String, FunctionMetadata>,
}

impl Debug for QuerySurface {
    fn fmt(&self, f: &mut Formatter<'_>) -> fmt::Result {
        f.debug_struct("QuerySurface")
            .field("temp_views", &self.temp_views.len())
            .field("allowed_views", &self.allowed_views)
            .field("allowed_functions", &self.allowed_functions)
            .field("prepare_hooks", &self.prepare_hooks.len())
            .field("view_metadata", &self.view_metadata)
            .finish()
    }
}

impl QuerySurface {
    /// Check all declarations and the selected interface on fresh pinned
    /// readers. Only trusted host code should inspect errors from this method.
    pub async fn validate(&self, db: &Database) -> StdResult<(), SurfaceDiagnostic> {
        ReadOnlySandbox::for_database(db, self.clone())?
            .validate(&SandboxQueryOptions::new())
            .await
    }

    /// Save the first authoring failure only during explicit validation.
    /// Every reader still gets the same opaque rejection.
    pub(in crate::database) fn diagnose(
        &self,
        name: &str,
        location: Option<(usize, usize)>,
        dependency: Option<&str>,
        message: impl Display,
    ) -> Error {
        if let Some(diagnostic) = &self.diagnostic {
            diagnostic.get_or_init(|| {
                let location = location.or_else(|| self.location(name));
                SurfaceDiagnostic {
                    declaration: Some(name.to_owned()),
                    line: location.map(|v| v.0),
                    column: location.map(|v| v.1),
                    dependency: dependency.map(str::to_owned),
                    message: message.to_string(),
                }
            });
        }
        invalid()
    }

    /// Locate the CREATE statement by the name SQLite reported at build time.
    fn location(&self, name: &str) -> Option<(usize, usize)> {
        let key = name.to_ascii_lowercase();
        self.declarations.iter().find_map(|d| {
            let &(script, offset) = d.sources.get(&key)?;
            metadata::Location::at(&d.scripts[script], offset).coordinates()
        })
    }

    /// Restore only declarations that this host narrowed. This temporary
    /// copy never becomes the caller's selection.
    pub(super) fn expand_for_validation(&mut self) -> bool {
        let mut changed = false;
        for d in &self.declarations {
            for name in &d.exports {
                if !self
                    .allowed_views
                    .iter()
                    .any(|n| n.eq_ignore_ascii_case(name))
                {
                    self.allowed_views.push(name.clone());
                    changed = true;
                }
            }
        }
        self.view_metadata.append(&mut self.hidden_metadata);
        changed
    }

    /// Construct an empty [`QuerySurface`].
    #[must_use]
    pub fn new() -> Self {
        Self::default()
    }

    /// Declare one module's relations or project ordinary tables.
    pub fn builder() -> QuerySurfaceBuilder {
        QuerySurfaceBuilder::default()
    }

    /// Compute this surface on the pinned connection. Declare the eligible
    /// public names and metadata on `self`. The resolver supplies the complete
    /// definitions for that snapshot. Its result cannot widen the selection.
    #[must_use]
    pub fn with_resolver<F>(self, resolver: F) -> Self
    where
        F: for<'a> Fn(&'a Connection, &'a SandboxWork) -> BoxFuture<'a, Result<Self>>
            + Send
            + Sync
            + 'static,
    {
        self.with_catalog_resolver(CatalogSource::Modules, move |conn, _, work| {
            resolver(conn, work)
        })
    }

    /// Use the same pinned inventory for file discovery and ownership checks.
    pub(super) fn with_catalog_resolver<F>(mut self, source: CatalogSource, resolver: F) -> Self
    where
        F: for<'a> Fn(
                &'a Connection,
                &'a SchemaCatalog,
                &'a SandboxWork,
            ) -> BoxFuture<'a, Result<Self>>
            + Send
            + Sync
            + 'static,
    {
        self.resolvers.push((source, Arc::new(resolver)));
        self
    }

    /// Restrict this selection to the given names. The original stays
    /// unchanged. Omit this call to select every public relation.
    pub fn select(&self, names: &[&str]) -> Result<Self> {
        let mut selected = Vec::with_capacity(names.len());
        for name in names {
            let Some(known) = self
                .allowed_views
                .iter()
                .find(|v| v.eq_ignore_ascii_case(name))
            else {
                return Err(SandboxError::Rejected(SandboxRejection::UnknownRelation).into());
            };
            selected.push(known.clone());
        }
        if selected.is_empty() || !unique(&selected) {
            return Err(invalid());
        }
        let mut result = self.clone();
        result.hidden_metadata.extend(
            self.view_metadata
                .iter()
                .filter(|(key, _)| !selected.iter().any(|name| name.eq_ignore_ascii_case(key)))
                .map(|(k, v)| (k.clone(), v.clone())),
        );
        result.retain_views(|name| selected.iter().any(|v| v == name));
        result.allowed_views = selected;
        Ok(result)
    }

    /// Resolve membership before any hook runs. A resolver cannot delegate.
    pub(super) async fn resolve(&self, conn: &Connection) -> Result<Self> {
        self.resolve_for_host(conn).await.map_err(|err| match err {
            Error::Configuration(_) => invalid(),
            other => other,
        })
    }

    /// Preserve errors from resolver metadata merges for explicit validation.
    pub(super) async fn resolve_for_host(&self, conn: &Connection) -> Result<Self> {
        if self.declarations.is_empty() && self.resolvers.is_empty() {
            return Ok(self.clone());
        }
        let source = match self.resolvers.as_slice() {
            [] => CatalogSource::Modules,
            [(source, _)] => *source,
            _ => return Err(invalid()),
        };
        let catalog = SchemaCatalog::read_pinned(conn, source).await?;
        let mut surface = match self.resolvers.as_slice() {
            [] => self.clone(),
            [(_, resolver)] => {
                let work = conn.sandbox_work()?;
                work.check()?;
                let complete = resolver(conn, &catalog, &work).await?;
                work.check()?;
                if !complete.resolvers.is_empty() {
                    return Err(invalid());
                }
                let names: Vec<_> = self.allowed_views.iter().map(String::as_str).collect();
                let mut selected = if names.is_empty() && complete.allowed_views.is_empty() {
                    complete
                } else {
                    complete.select(&names)?
                };
                selected.merge_metadata(self)?;
                selected
            }
            _ => return Err(invalid()),
        };
        surface.catalog = Some(Arc::new(catalog));
        Ok(surface)
    }

    /// Return `true` when this surface declares no views, tables, functions,
    /// hooks, or view metadata.
    #[must_use]
    pub fn is_empty(&self) -> bool {
        self.declarations.is_empty()
            && self.resolvers.is_empty()
            && self.temp_views.is_empty()
            && self.allowed_views.is_empty()
            && self.allowed_functions.is_empty()
            && self.prepare_hooks.is_empty()
            && self.view_metadata.is_empty()
            && self.function_metadata.is_empty()
    }

    /// Only directly callable functions have a public signature.
    pub(super) fn public_tables(&self) -> impl Iterator<Item = &Definition> {
        self.declarations
            .iter()
            .flat_map(|d| &d.table_functions)
            .filter(|d| {
                d.public
                    && self
                        .allowed_views
                        .iter()
                        .any(|n| n.eq_ignore_ascii_case(d.signature.name))
            })
    }

    /// Match only selected table functions.
    pub(super) fn table_signature(&self, name: &str) -> Option<crate::TableSignature> {
        self.public_tables()
            .find(|d| d.signature.name.eq_ignore_ascii_case(name))
            .map(|d| d.signature)
    }

    /// Add a `CREATE TEMP VIEW ...` DDL script.
    #[must_use]
    pub fn with_temp_view(mut self, ddl: impl Into<String>) -> Self {
        self.temp_views.push(ddl.into());
        self
    }

    /// Allow sandboxed queries to read `TEMP` view `name`.
    #[must_use]
    pub fn with_allowed_view(mut self, name: impl Into<String>) -> Self {
        push_unique_ascii_ci(&mut self.allowed_views, name.into());
        self
    }

    /// Allow sandboxed queries to read every `TEMP` view in `names`.
    #[must_use]
    pub fn with_allowed_views<I, S>(mut self, names: I) -> Self
    where
        I: IntoIterator<Item = S>,
        S: Into<String>,
    {
        for name in names {
            push_unique_ascii_ci(&mut self.allowed_views, name.into());
        }
        self
    }

    /// Retain only allowlisted views matching `predicate` and drop metadata for
    /// excluded views.
    ///
    /// Existing `temp_views` DDL scripts remain intact because a retained view
    /// may reference a helper view or share a multi-view DDL script. Both the
    /// sandbox authorizer and host catalog helpers strictly enforce
    /// `allowed_views`.
    pub fn retain_views(&mut self, mut predicate: impl FnMut(&str) -> bool) {
        self.allowed_views.retain(|name| predicate(name));
        let allowed = &self.allowed_views;
        self.view_metadata.retain(|view_key, _| {
            allowed
                .iter()
                .any(|name| name.eq_ignore_ascii_case(view_key))
        });
    }

    /// Consume `self` and retain only allowlisted views matching `predicate`.
    #[must_use]
    pub fn filter_views(mut self, predicate: impl FnMut(&str) -> bool) -> Self {
        self.retain_views(predicate);
        self
    }

    /// Attach a human-readable description to view `view`.
    pub fn describe_view(
        mut self,
        view: impl Into<String>,
        description: impl Into<String>,
    ) -> Result<Self> {
        let key = view.into().to_ascii_lowercase();
        if self
            .view_metadata
            .entry(key)
            .or_default()
            .description
            .replace(description.into())
            .is_some()
        {
            return Err(invalid());
        }
        Ok(self)
    }

    /// Attach a human-readable description to `column` of view `view`.
    pub fn describe_column(
        self,
        view: impl Into<String>,
        column: impl Into<String>,
        description: impl Into<String>,
    ) -> Result<Self> {
        self.describe_columns(view, [(column, description)])
    }

    /// Attach human-readable descriptions to multiple columns of view `view`.
    pub fn describe_columns<I, K, V>(
        mut self,
        view: impl Into<String>,
        descriptions: I,
    ) -> Result<Self>
    where
        I: IntoIterator<Item = (K, V)>,
        K: Into<String>,
        V: Into<String>,
    {
        let view_key = view.into().to_ascii_lowercase();
        let entry = self.view_metadata.entry(view_key).or_default();
        for (col, desc) in descriptions {
            if entry
                .columns
                .insert(col.into().to_ascii_lowercase(), desc.into())
                .is_some()
            {
                return Err(invalid());
            }
        }
        Ok(self)
    }

    /// Document a unique tuple on a public result.
    pub fn describe_key(mut self, view: &str, columns: &[&str]) -> Result<Self> {
        let names = columns.iter().map(|s| (*s).to_owned()).collect();
        self.view_metadata
            .entry(view.to_ascii_lowercase())
            .or_default()
            .key(names, metadata::Location::default())?;
        Ok(self)
    }

    /// Document a relationship. Supply local and target column names in pair
    /// order.
    pub fn describe_join(mut self, view: &str, join: crate::SandboxJoin) -> Result<Self> {
        self.view_metadata
            .entry(view.to_ascii_lowercase())
            .or_default()
            .join(join, metadata::Location::default())?;
        Ok(self)
    }

    /// Document a callable public function.
    pub fn describe_function(mut self, name: &str, meta: FunctionMetadata) -> Result<Self> {
        if self
            .function_metadata
            .insert(name.to_ascii_lowercase(), meta)
            .is_some()
        {
            return Err(invalid());
        }
        Ok(self)
    }

    /// Return the host-supplied description for `view`, if present.
    #[must_use]
    pub fn view_description(&self, view: &str) -> Option<&str> {
        self.view_metadata
            .get(&view.to_ascii_lowercase())
            .and_then(|meta| meta.description.as_deref())
    }

    /// Return the host-supplied description for `column` of `view`, if present.
    #[must_use]
    pub fn column_description(&self, view: &str, column: &str) -> Option<&str> {
        self.view_metadata
            .get(&view.to_ascii_lowercase())
            .and_then(|meta| meta.columns.get(&column.to_ascii_lowercase()))
            .map(String::as_str)
    }

    /// Allow sandboxed queries to invoke SQL function `name`.
    #[must_use]
    pub fn with_allowed_function(mut self, name: impl Into<String>) -> Self {
        push_unique_ascii_ci(&mut self.allowed_functions, name.into());
        self
    }

    /// Allow sandboxed queries to invoke every SQL function in `names`.
    #[must_use]
    pub fn with_allowed_functions<I, S>(mut self, names: I) -> Self
    where
        I: IntoIterator<Item = S>,
        S: Into<String>,
    {
        for name in names {
            push_unique_ascii_ci(&mut self.allowed_functions, name.into());
        }
        self
    }

    /// Add an async pre-authorizer connection preparation hook.
    #[must_use]
    pub fn with_prepare_hook<F>(mut self, hook: F) -> Self
    where
        F: for<'a> Fn(&'a mut Connection, &'a str, &'a SandboxWork) -> BoxFuture<'a, Result<()>>
            + Send
            + Sync
            + 'static,
    {
        self.prepare_hooks.push(Arc::new(hook));
        self
    }

    /// Register a stateless scalar SQL function on every sandbox connection
    /// and add its `name` to `allowed_functions`.
    #[must_use]
    pub fn with_scalar_function<F>(
        mut self,
        name: impl Into<String>,
        n_args: i32,
        flags: FunctionFlags,
        func: F,
    ) -> Self
    where
        F: Fn(&[Value], &SandboxWork) -> Result<Value> + Send + Sync + 'static,
    {
        let fn_name = name.into();
        push_unique_ascii_ci(&mut self.allowed_functions, fn_name.clone());
        let shared = Arc::new(func);
        self.prepare_hooks.push(Arc::new(move |conn, _sql, work| {
            let work = work.clone();
            let fn_name = fn_name.clone();
            let shared = Arc::clone(&shared);
            Box::pin(async move {
                conn.register_function(&fn_name, n_args, flags, move |args| shared(args, &work))
                    .await
            })
        }));
        self
    }

    /// Merge `other` into `self`, deduplicating allowlist entries and combining
    /// view metadata.
    pub fn merge(&mut self, other: &Self) -> Result<()> {
        self.merge_metadata(other)?;
        self.declarations.extend(other.declarations.iter().cloned());
        self.resolvers.extend(other.resolvers.iter().cloned());
        self.temp_views.extend(other.temp_views.iter().cloned());
        for view in &other.allowed_views {
            push_unique_ascii_ci(&mut self.allowed_views, view.clone());
        }
        for func in &other.allowed_functions {
            push_unique_ascii_ci(&mut self.allowed_functions, func.clone());
        }
        self.prepare_hooks
            .extend(other.prepare_hooks.iter().cloned());
        Ok(())
    }

    /// Validate first so a duplicate leaves the receiver unchanged.
    fn merge_metadata(&mut self, other: &Self) -> Result<()> {
        if other
            .function_metadata
            .keys()
            .any(|k| self.function_metadata.contains_key(k))
        {
            return Err(invalid());
        }
        if !other.view_metadata.is_empty() {
            let mut next = self.view_metadata.clone();
            metadata::merge(&mut next, other.view_metadata.clone())?;
            self.view_metadata = next;
        }
        self.hidden_metadata.extend(other.hidden_metadata.clone());
        self.function_metadata
            .extend(other.function_metadata.clone());
        Ok(())
    }

    /// Return the union of all surfaces in `surfaces`.
    pub fn union<'a>(surfaces: impl IntoIterator<Item = &'a Self>) -> Result<Self> {
        let mut combined = Self::new();
        for surface in surfaces {
            combined.merge(surface)?;
        }
        Ok(combined)
    }
}

/// Insert `value` into `list` if no ASCII case-insensitive match already
/// exists.
fn push_unique_ascii_ci(list: &mut Vec<String>, value: String) {
    if !list.iter().any(|item| item.eq_ignore_ascii_case(&value)) {
        list.push(value);
    }
}

#[cfg(test)]
mod tests {
    use super::QuerySurface;

    #[test]
    fn retain_views_and_metadata_preserve_allowed_views_only() {
        let base = QuerySurface::new()
            .with_allowed_views(["v_items", "v_wf_runs", "v_wf_steps"])
            .describe_view("v_items", "Public items")
            .unwrap()
            .describe_columns("v_items", [("id", "Item ID"), ("name", "Item label")])
            .unwrap()
            .describe_view("v_wf_runs", "Internal workflow runs")
            .unwrap()
            .describe_column("v_wf_runs", "run_id", "Workflow run ID")
            .unwrap();

        let filtered = base.clone().filter_views(|name| !name.starts_with("v_wf_"));
        assert_eq!(filtered.allowed_views, ["v_items"]);
        assert_eq!(filtered.view_description("V_ITEMS"), Some("Public items"));
        assert_eq!(
            filtered.column_description("v_items", "NAME"),
            Some("Item label")
        );
        assert_eq!(filtered.view_description("v_wf_runs"), None);
        assert_eq!(filtered.column_description("v_wf_runs", "run_id"), None);

        let mut in_place = base;
        in_place.retain_views(|name| name != "v_wf_steps");
        assert_eq!(in_place.allowed_views, ["v_items", "v_wf_runs"]);
        assert_eq!(
            in_place.view_description("v_wf_runs"),
            Some("Internal workflow runs")
        );
    }

    #[test]
    fn union_merges_view_and_column_descriptions() {
        let a = QuerySurface::new()
            .with_allowed_view("v_items")
            .describe_view("v_items", "Items view")
            .unwrap()
            .describe_column("v_items", "id", "Primary identifier")
            .unwrap();
        let b = QuerySurface::new()
            .with_allowed_view("v_tags")
            .describe_column("V_ITEMS", "name", "Display name")
            .unwrap()
            .describe_view("v_tags", "Tags view")
            .unwrap();

        let merged = QuerySurface::union([&a, &b]).unwrap();
        assert_eq!(merged.allowed_views, ["v_items", "v_tags"]);
        assert_eq!(merged.view_description("v_items"), Some("Items view"));
        assert_eq!(
            merged.column_description("v_items", "id"),
            Some("Primary identifier")
        );
        assert_eq!(
            merged.column_description("v_items", "name"),
            Some("Display name")
        );
        assert_eq!(merged.view_description("v_tags"), Some("Tags view"));
    }
}
