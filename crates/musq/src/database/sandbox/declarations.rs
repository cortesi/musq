//! Resolve trusted declarations on the same snapshot as the caller statement.

use std::{
    collections::{BTreeMap, BTreeSet},
    ffi::CString,
    mem,
    sync::{Arc, Mutex, PoisonError},
};

use super::{
    ActionCode, AuthResult, Connection, QuerySurface, Result, SandboxRejection, SqlTokenKind,
    Value, ViewShape, allowed_function_names, contains_ascii_ci, is_builtin_table_function,
    is_forbidden_catalog_table, query, rejected, sql_tokens, temp_view_texts_sync,
    view_shapes_sync, with_stubs_sync,
};
use crate::{
    database::{
        SchemaCatalog,
        catalog::table::Kind,
        surface::{Declaration, metadata},
    },
    sqlite::{
        connection::worker::WorkerSession,
        table::{Definition, Module as TableModule},
    },
};

/// Host-only identity of a resolved selection. Compare privately across opens.
/// Scope values never enter SQL, discovery results or debug output.
#[derive(Clone, PartialEq, Eq, Hash, Default)]
pub struct Selection {
    /// Private table definitions and rows. Only the digest survives setup.
    pub(super) private_tables: BTreeMap<String, [u8; 32]>,
    /// Trusted signatures, including private SQL and dependencies.
    signatures: Vec<crate::TableSignature>,
    /// Physical dependencies of the public roots.
    tables: Vec<String>,
    /// Public roots in discovery order.
    names: Vec<String>,
    /// The selected implementation SQL and ordered output columns.
    views: BTreeMap<String, (String, Vec<String>)>,
    /// Versions of mounted owners.
    modules: BTreeSet<(String, String, u32)>,
    /// Callable function names present on the pinned runtime.
    public: Vec<String>,
    /// Callable kinds, excluding all private registrations.
    kinds: BTreeMap<String, &'static str>,
    /// Public functions and reachable private functions.
    functions: BTreeSet<String>,
    /// Scope values, with exact SQLite storage class.
    values: BTreeMap<String, Bound>,
}

/// Scope identity compares floating point bits and preserves text versus blob.
#[derive(Clone, PartialEq, Eq, Hash)]
enum Bound {
    /// Integer value.
    Integer(i64),
    /// Floating point bits.
    Real(u64),
    /// UTF-8 text.
    Text(String),
    /// Binary value.
    Blob(Vec<u8>),
}

impl Bound {
    /// A scope cannot resolve to SQL NULL.
    fn new(scope: &Value) -> Result<Self> {
        Ok(match scope {
            Value::Null { .. } => return Err(rejected(SandboxRejection::Surface)),
            Value::Integer { value, .. } => Self::Integer(*value),
            Value::Double { value, .. } => Self::Real(value.to_bits()),
            Value::Text { value, .. } => Self::Text(value.as_str().to_owned()),
            Value::Blob { value, .. } => Self::Blob(value.to_vec()),
        })
    }
}

impl Selection {
    /// Discover ordinary tables and only the built-ins available to a writer.
    pub(super) fn writer(session: &mut WorkerSession, surface: &QuerySurface) -> Result<Self> {
        let mut registered = registry_sync(session)?;
        let mut public = allowed_function_names(surface);
        public.retain(|name| registered.counts.contains_key(name));
        registered
            .kinds
            .retain(|name, _| public.binary_search(name).is_ok());
        for &name in super::BUILTIN_ALLOWED_TABLE_FUNCTIONS {
            registered.kinds.insert(name.to_owned(), "table_function");
        }
        Ok(Self {
            tables: surface.allowed_views.clone(),
            names: surface.allowed_views.clone(),
            functions: public.iter().cloned().collect(),
            public,
            kinds: registered.kinds,
            ..Self::default()
        })
    }

    /// Record the schema version for a reachable function or view.
    fn add_owner(&mut self, d: &Declaration) {
        if let Some(owner) = &d.owner {
            self.modules
                .insert((owner.id.clone(), owner.prefix.clone(), owner.version));
        }
    }

    /// Count the output columns that SQLite reported during view validation.
    pub(super) fn view_column_count(&self, name: &str) -> Result<usize> {
        self.views
            .get(&name.to_ascii_lowercase())
            .map(|(_, columns)| columns.len())
            .ok_or_else(|| rejected(SandboxRejection::Surface))
    }

    /// Keep only the modules registered for this selection.
    pub(super) fn table_modules(&self) -> Result<Vec<CString>> {
        self.signatures
            .iter()
            .map(|sig| CString::new(sig.name).map_err(|_| rejected(SandboxRejection::Surface)))
            .collect()
    }

    /// Public functions available on this connection after selection.
    #[must_use]
    pub fn public_functions(&self) -> &[String] {
        &self.public
    }

    /// Return the selected function kind. Unknown and private names both return
    /// `unknown`. For overloaded names such as min, prefer the aggregate form.
    #[must_use]
    pub fn function_kind(&self, name: &str) -> &'static str {
        self.kinds
            .get(&name.to_ascii_lowercase())
            .copied()
            .unwrap_or("unknown")
    }

    /// Physical tables read by the selected relations, for trusted host checks.
    /// Never publish this list through an untrusted SQL or metadata interface.
    #[must_use]
    pub fn base_tables(&self) -> &[String] {
        &self.tables
    }
}

/// Verified dependencies. The names pass has no access to these grants.
#[derive(Default)]
pub(super) struct Access {
    /// Descriptor of the reachable graph.
    pub selection: Selection,
    /// Private function names, restricted to trusted accessor contexts.
    private: BTreeMap<String, BTreeSet<String>>,
    /// Physical or helper reads by their trusted accessor contexts.
    reads: BTreeMap<(String, String), BTreeSet<String>>,
}

impl Access {
    /// Check the logical owner of a function invocation on every compile.
    pub fn function(&self, name: &str, context: Option<&str>) -> bool {
        context.is_some_and(|ctx| {
            self.private
                .get(&name.to_ascii_lowercase())
                .is_some_and(|contexts| contexts.contains(&ctx.to_ascii_lowercase()))
        })
    }

    /// Check an actual read against the same dependency graph on every compile.
    pub fn read(
        &self,
        db: Option<&str>,
        table: &str,
        column: Option<&str>,
        context: Option<&str>,
    ) -> bool {
        // SQLite omits the schema and accessor for count(*) on a flattened
        // table function. The names pass has already checked caller SQL.
        if db.is_none()
            && column == Some("")
            && self
                .selection
                .signatures
                .iter()
                .any(|s| s.name.eq_ignore_ascii_case(table))
        {
            return true;
        }
        let key = (db.unwrap_or("temp").to_owned(), table.to_ascii_lowercase());
        let Some(contexts) = self.reads.get(&key) else {
            return false;
        };
        // The names pass already rejected direct reads of no column. SQLite
        // can omit the accessor of such a probe after flattening.
        column == Some("")
            || context.is_some_and(|ctx| contexts.contains(&ctx.to_ascii_lowercase()))
    }
}

/// Resolve the contribution of each selected module. Keep declarations of
/// granted helpers even if the consumer has hidden their public names.
pub(super) fn active(surface: &QuerySurface) -> Vec<&Declaration> {
    let mut needed: BTreeSet<_> = surface
        .allowed_views
        .iter()
        .map(|s| s.to_ascii_lowercase())
        .collect();
    let mut active = Vec::new();
    let mut used = BTreeSet::new();
    loop {
        let before = active.len();
        for (index, d) in surface.declarations.iter().enumerate() {
            if used.contains(&index)
                || !d
                    .exports
                    .iter()
                    .chain(&d.provides)
                    .any(|name| needed.contains(&name.to_ascii_lowercase()))
            {
                continue;
            }
            used.insert(index);
            active.push(d.as_ref());
            needed.extend(d.uses.iter().map(|name| name.to_ascii_lowercase()));
        }
        if active.len() == before {
            return active;
        }
    }
}

/// Capture the views SQLite created for each declaration. Accept only TEMP
/// view installation, including SQLite's own TEMP catalog writes.
fn install_sync(
    session: &mut WorkerSession,
    declarations: &[&Declaration],
) -> Result<BTreeMap<String, usize>> {
    let owners = Arc::new(Mutex::new(BTreeMap::new()));
    for (index, d) in declarations.iter().enumerate() {
        let recorded = Arc::clone(&owners);
        session.set_authorizer_sync(Box::new(move |op, name, _, db, _| {
            match op {
                ActionCode::CreateTempView => {
                    let Some(name) = name else {
                        return AuthResult::Deny;
                    };
                    let mut map = recorded.lock().unwrap_or_else(PoisonError::into_inner);
                    if map.insert(name.to_ascii_lowercase(), index).is_some() {
                        return AuthResult::Deny;
                    }
                }
                ActionCode::Insert | ActionCode::Update | ActionCode::Read
                    if db == Some("temp") && name == Some("sqlite_temp_master") => {}
                _ => return AuthResult::Deny,
            }
            AuthResult::Ok
        }))?;
        for script in &d.scripts {
            session.exec_sync(script)?;
        }
        session.clear_authorizer_sync()?;
    }
    let map = owners
        .lock()
        .unwrap_or_else(PoisonError::into_inner)
        .clone();
    for (index, d) in declarations.iter().enumerate() {
        for func in &d.table_functions {
            if map.contains_key(&func.signature.name.to_ascii_lowercase()) {
                return Err(rejected(SandboxRejection::Surface));
            }
        }
        let projections = d.projections.iter().map(|(name, _)| name);
        for name in d.public_views.iter().chain(projections).chain(&d.provides) {
            if map.get(&name.to_ascii_lowercase()) != Some(&index) {
                return Err(rejected(SandboxRejection::Surface));
            }
        }
        for name in &d.uses {
            let Some(&owner) = map.get(&name.to_ascii_lowercase()) else {
                return Err(rejected(SandboxRejection::Surface));
            };
            let target = declarations[owner];
            if owner == index
                || !(contains_ascii_ci(&target.exports, name)
                    || contains_ascii_ci(&target.provides, name))
            {
                return Err(rejected(SandboxRejection::Surface));
            }
        }
    }
    Ok(map)
}

/// Direct dependencies reported by SQLite. The context is the view itself
/// or a CTE inside its body. Every other view is a table-free stub.
#[derive(Default)]
struct Reads {
    /// Database, table and context.
    tables: BTreeSet<(String, String, String)>,
    /// Function and context.
    functions: BTreeSet<(String, String)>,
}

/// Extract the SELECT body after the first `AS` keyword of a stored CREATE
/// VIEW.
fn view_body_sql(view: &ViewShape) -> Result<&str> {
    for token in sql_tokens(&view.sql) {
        let token = token.map_err(|_| rejected(SandboxRejection::Surface))?;
        if token.kind == SqlTokenKind::Word && token.text.eq_ignore_ascii_case("as") {
            return Ok(&view.sql[token.start + token.text.len()..]);
        }
    }
    Err(rejected(SandboxRejection::Surface))
}

/// Prepare all trusted view bodies under one shared recording authorizer
/// without executing any row or expanding their stubbed children.
fn record_all_sync(
    session: &mut WorkerSession,
    shapes: &[ViewShape],
    unsupported: &BTreeSet<String>,
    graph: &mut Graph<'_>,
) -> Result<()> {
    if shapes.is_empty() {
        return Ok(());
    }
    let state = Arc::new(Mutex::new((String::new(), Reads::default())));
    let recorded = Arc::clone(&state);
    session.set_authorizer_sync(Box::new(move |action, table, column, db, accessor| {
        let mut guard = recorded.lock().unwrap_or_else(PoisonError::into_inner);
        let (owner, data) = &mut *guard;
        let context = || accessor.unwrap_or(owner.as_str()).to_ascii_lowercase();
        match action {
            ActionCode::Read => {
                let Some(table) = table else {
                    return AuthResult::Deny;
                };
                if is_forbidden_catalog_table(table) {
                    return AuthResult::Deny;
                }
                data.tables.insert((
                    db.unwrap_or("").to_owned(),
                    table.to_ascii_lowercase(),
                    context(),
                ));
            }
            ActionCode::Function => {
                let Some(name) = column else {
                    return AuthResult::Deny;
                };
                data.functions
                    .insert((name.to_ascii_lowercase(), context()));
            }
            ActionCode::Select | ActionCode::Recursive => {}
            _ => return AuthResult::Deny,
        }
        AuthResult::Ok
    }))?;
    let outcome = (|| {
        for view in shapes {
            let sql = view_body_sql(view)?;
            let name = view.name.to_ascii_lowercase();
            {
                let mut guard = state.lock().unwrap_or_else(PoisonError::into_inner);
                guard.0.clone_from(&name);
                guard.1 = Reads::default();
            }
            if session.prepare_count_sync(sql)? != 1 {
                return Err(rejected(SandboxRejection::Surface));
            }
            let reads = {
                let mut guard = state.lock().unwrap_or_else(PoisonError::into_inner);
                mem::take(&mut guard.1)
            };
            if reads
                .tables
                .iter()
                .any(|(db, table, _)| db == "main" && unsupported.contains(table))
            {
                return Err(rejected(SandboxRejection::Surface));
            }
            graph.check(&name, &reads)?;
            graph.reads.insert(name, reads);
        }
        Ok(())
    })();
    session.clear_authorizer_sync()?;
    outcome
}

/// Validate module identities and versions against the pinned inventory.
fn check_owners(
    surface: &QuerySurface,
    catalog: &SchemaCatalog,
    declarations: &[&Declaration],
) -> Result<()> {
    let mut seen = BTreeSet::new();
    for d in declarations {
        let Some(owner) = &d.owner else {
            if declarations.iter().any(|d| d.owner.is_some()) {
                return Err(rejected(SandboxRejection::Surface));
            }
            continue;
        };
        if !seen.insert(&owner.id)
            || !catalog.modules.get(&owner.id).is_some_and(|record| {
                record.table_prefix == owner.prefix && record.schema_version == owner.version
            })
        {
            return Err(surface.diagnose(&owner.id,None,None,"module missing, repeated, or inconsistent with its registered prefix or schema version"));
        }
    }
    Ok(())
}

/// Dependencies of each actual view. No edge comes from a search of SQL text.
struct Graph<'a> {
    /// The trusted host can ask for the first dependency failure.
    surface: &'a QuerySurface,
    /// Module declarations in installation order.
    modules: &'a [&'a Declaration],
    /// SQLite TEMP view name to declaration index.
    views: BTreeMap<String, usize>,
    /// Physical ownership of module declarations on this snapshot.
    catalog: Option<&'a SchemaCatalog>,
    /// Functions callable from caller SQL.
    public: Vec<String>,
    /// Verified reads for every view.
    reads: BTreeMap<String, Reads>,
}

impl Graph<'_> {
    /// Find the single declaration that registered this relation.
    fn table_function(&self, name: &str) -> Option<(usize, &Definition)> {
        self.modules.iter().enumerate().find_map(|(owner, d)| {
            d.table_functions
                .iter()
                .find(|f| f.signature.name.eq_ignore_ascii_case(name))
                .map(|f| (owner, f))
        })
    }

    /// Validate each edge independently, including edges outside the roots.
    fn check(&self, name: &str, reads: &Reads) -> Result<()> {
        let Some(index) = self.views.get(name) else {
            return Err(rejected(SandboxRejection::Surface));
        };
        let d = self.modules[*index];
        let public = contains_ascii_ci(&d.public_views, name);
        let projection = d
            .projections
            .iter()
            .find(|(n, _)| n.eq_ignore_ascii_case(name));
        for (db, table, _) in &reads.tables {
            let deny = |reason| self.surface.diagnose(name, None, Some(table), reason);
            if is_builtin_table_function(table) {
                continue;
            }
            if let Some((owner, function)) = self.table_function(table) {
                if owner != *index || function.public || public || projection.is_some() {
                    return Err(deny("view cannot call this table function"));
                }
                continue;
            }
            if db == "main" {
                if public || projection.is_some_and(|(n, _)| !n.eq_ignore_ascii_case(table)) {
                    return Err(deny("use a private helper to read storage"));
                }
                if let Some(catalog) = &self.catalog {
                    if !catalog.tables.iter().any(|(name, info)| {
                        name.eq_ignore_ascii_case(table) && info.kind == Kind::Table
                    }) {
                        return Err(deny("missing storage table"));
                    }
                    if let Some(owner) = &d.owner
                        && catalog.owner(table) != Some(owner.id.as_str())
                    {
                        return Err(deny("storage belongs to another module"));
                    }
                }
            } else if let Some(target) = self.views.get(table) {
                if projection.is_some() || (target != index && !contains_ascii_ci(&d.uses, table)) {
                    return Err(deny("undeclared relation dependency"));
                }
            } else if d
                .private_tables
                .iter()
                .any(|t| t.name.eq_ignore_ascii_case(table))
            {
                if public || projection.is_some() {
                    return Err(deny("use a private helper to read a private table"));
                }
            } else if !db.is_empty() {
                return Err(deny("unknown relation dependency"));
            }
        }
        for (function, _) in &reads.functions {
            if !contains_ascii_ci(&self.public, function)
                && (public
                    || !d
                        .functions
                        .iter()
                        .any(|f| f.name.eq_ignore_ascii_case(function)))
            {
                return Err(self.surface.diagnose(
                    name,
                    None,
                    Some(function),
                    "view cannot call this function",
                ));
            }
        }
        Ok(())
    }

    /// Only actual descendants of public roots contribute to run permissions.
    fn reachable(&self, names: &[String]) -> Result<Access> {
        let mut pending: Vec<_> = names.iter().map(|n| n.to_ascii_lowercase()).collect();
        let mut access = Access::default();
        let mut seen = BTreeSet::new();
        let mut tables = BTreeSet::new();
        let selection = &mut access.selection;
        selection.names = names.to_vec();
        selection.functions.extend(self.public.iter().cloned());
        while let Some(name) = pending.pop() {
            if let Some((owner, f)) = self.table_function(&name) {
                if !f.public {
                    return Err(rejected(SandboxRejection::Surface));
                }
                selection.signatures.push(f.signature);
                selection.add_owner(self.modules[owner]);
                continue;
            }
            if !seen.insert(name.clone()) {
                continue;
            }
            let reads = self
                .reads
                .get(&name)
                .ok_or_else(|| rejected(SandboxRejection::Surface))?;
            let d = self.modules[self.views[&name]];
            selection.add_owner(d);
            for (db, table, ctx) in &reads.tables {
                if is_builtin_table_function(table) {
                    continue;
                }
                let schema = if let Some((_, f)) = self.table_function(table) {
                    if !selection.signatures.contains(&f.signature) {
                        selection.signatures.push(f.signature);
                    }
                    "main"
                } else if db == "main" {
                    tables.insert(table.clone());
                    "main"
                } else if self.views.contains_key(table) {
                    pending.push(table.clone());
                    "temp"
                } else if d
                    .private_tables
                    .iter()
                    .any(|t| t.name.eq_ignore_ascii_case(table))
                {
                    "temp"
                } else {
                    continue;
                };
                access
                    .reads
                    .entry((schema.to_owned(), table.clone()))
                    .or_default()
                    .insert(ctx.clone());
            }
            for (func, ctx) in &reads.functions {
                if let Some(f) = d.functions.iter().find(|f| {
                    !contains_ascii_ci(&self.public, func) && f.name.eq_ignore_ascii_case(func)
                }) {
                    access
                        .private
                        .entry(func.clone())
                        .or_default()
                        .insert(ctx.clone());
                    selection.functions.insert(func.clone());
                    if let Some(value) = &f.scope {
                        selection.values.insert(func.clone(), Bound::new(value)?);
                    }
                }
            }
        }
        for signature in &selection.signatures {
            for lookup in signature.lookups {
                tables.extend(lookup.tables.iter().map(|t| t.to_ascii_lowercase()));
            }
        }
        selection.tables = tables.into_iter().collect();
        for name in seen {
            selection.views.insert(name, (String::new(), Vec::new()));
        }
        Ok(access)
    }
}

/// Install functions once, checking the actual registry against the
/// declaration.
pub(super) async fn functions(
    conn: &mut Connection,
    surface: &QuerySurface,
    sql_hint: &str,
    refresh: bool,
) -> Result<()> {
    let declarations = active(surface);
    if declarations.iter().all(|d| d.functions.is_empty()) {
        return Ok(());
    }
    let mut seen = registry(conn).await?.counts;
    for d in declarations {
        for f in &d.functions {
            let key = f.name.to_ascii_lowercase();
            if seen.insert(key, 1) != refresh.then_some(1) {
                return Err(rejected(SandboxRejection::Surface));
            }
            let work = conn.sandbox_work()?;
            work.check()?;
            (f.install)(conn, sql_hint, &work).await?;
            work.check()?;
        }
    }
    if registry(conn).await?.counts != seen {
        return Err(rejected(SandboxRejection::Surface));
    }
    Ok(())
}

/// Runtime signatures before restriction to the public names.
#[derive(Default)]
struct Registry {
    /// Number of registered overloads by name.
    counts: BTreeMap<String, usize>,
    /// Kind of the public overload to describe.
    kinds: BTreeMap<String, &'static str>,
}

/// SQLite reports both window-only functions and window-capable aggregates as
/// w.
async fn registry(conn: &Connection) -> Result<Registry> {
    conn.worker.batch(registry_sync).await
}

/// Synchronous version of [`registry`] running on the worker thread.
fn registry_sync(session: &mut WorkerSession) -> Result<Registry> {
    let mut result = Registry::default();
    session.query_oneshot_sync("PRAGMA function_list", |stmt| {
        let name_col = stmt.column_index("name")?;
        let type_col = stmt.column_index("type")?;
        while stmt.step()? {
            let name = stmt.column_str(name_col)?.to_ascii_lowercase();
            *result.counts.entry(name.clone()).or_default() += 1;
            let kind = match stmt.column_str(type_col)? {
                "w" if matches!(
                    name.as_str(),
                    "cume_dist"
                        | "dense_rank"
                        | "first_value"
                        | "lag"
                        | "last_value"
                        | "lead"
                        | "nth_value"
                        | "ntile"
                        | "percent_rank"
                        | "rank"
                        | "row_number"
                ) =>
                {
                    "window"
                }
                "w" | "a" => "aggregate",
                "s" => {
                    result.kinds.entry(name).or_insert("scalar");
                    continue;
                }
                _ => continue,
            };
            result.kinds.insert(name, kind);
        }
        Ok(())
    })?;
    Ok(result)
}

/// Validate all declared relations over stubs. The second prepare under the
/// run authorizer checks the same dependencies after the real views return.
pub(super) async fn validate(conn: &Connection, selected: &QuerySurface) -> Result<Access> {
    // Register first so SQLite can resolve and record correlated calls in
    // private view bodies. Only reachable signatures survive validation.
    let catalog = selected
        .catalog
        .as_deref()
        .ok_or_else(|| rejected(SandboxRejection::Surface))?;
    let mut names = BTreeSet::new();
    let mut physical = BTreeSet::new();
    for row in query("PRAGMA table_list").fetch_all(conn).await? {
        let name = row.get_value::<String>("name")?.to_ascii_lowercase();
        if row.get_value::<String>("schema")? == "main"
            && row.get_value::<String>("type")? == "table"
        {
            physical.insert(name.clone());
        }
        names.insert(name);
    }
    for row in query("PRAGMA module_list").fetch_all(conn).await? {
        names.insert(row.get_value::<String>("name")?.to_ascii_lowercase());
    }
    if query("SELECT 1 FROM temp.sqlite_schema WHERE type='trigger'")
        .fetch_optional(conn)
        .await?
        .is_some()
    {
        return Err(rejected(SandboxRejection::Surface));
    }
    for declaration in active(selected) {
        for d in &declaration.table_functions {
            let sig = d.signature;
            let mut columns = BTreeSet::new();
            if !identifier(sig.name)
                || is_forbidden_catalog_table(sig.name)
                || !names.insert(sig.name.to_ascii_lowercase())
                || !(1..=16).contains(&sig.inputs.len())
                || !(1..=31).contains(&sig.columns.len())
                || sig
                    .columns
                    .iter()
                    .chain(sig.inputs)
                    .any(|c| !identifier(c.name) || !columns.insert(c.name.to_ascii_lowercase()))
            {
                return Err(selected.diagnose(
                    sig.name,
                    None,
                    None,
                    "invalid or conflicting table function signature",
                ));
            }
            for lookup in sig.lookups {
                for table in lookup.tables {
                    if is_forbidden_catalog_table(table)
                        || !physical.contains(&table.to_ascii_lowercase())
                        || declaration
                            .owner
                            .as_ref()
                            .is_some_and(|owner| catalog.owner(table) != Some(owner.id.as_str()))
                    {
                        return Err(selected.diagnose(
                            sig.name,
                            None,
                            Some(table),
                            "missing or unowned lookup table",
                        ));
                    }
                }
            }
            conn.worker
                .register_table(TableModule {
                    definition: d.clone(),
                    work: conn.sandbox_work()?,
                })
                .await?;
            // Establish the declaration before SQLite installs the caller
            // policy.
            query(&format!(
                "PRAGMA main.table_info({})",
                crate::quote_identifier(sig.name)
            ))
            .fetch_all(conn)
            .await?;
        }
    }
    let mut access = validate_views(conn, selected).await?;
    for function in selected.public_tables() {
        access.selection.kinds.insert(
            function.signature.name.to_ascii_lowercase(),
            "table_function",
        );
    }
    Ok(access)
}

/// Restrict host identifiers to the portable SQL subset.
fn identifier(name: &str) -> bool {
    name.as_bytes().first().is_some_and(u8::is_ascii_alphabetic)
        && name.bytes().all(|b| b.is_ascii_alphanumeric() || b == b'_')
}

/// Validate only the host view graph in one worker-thread batch.
async fn validate_views(conn: &Connection, surface: &QuerySurface) -> Result<Access> {
    let surface = surface.clone();
    conn.worker
        .batch(move |session| validate_views_sync(session, &surface))
        .await
}

/// Resolve the documented columns against SQLite's actual view layout.
fn check_shapes(
    session: &mut WorkerSession,
    surface: &QuerySurface,
    shapes: &[ViewShape],
    public: &[String],
) -> Result<()> {
    if let Some(view) = shapes.iter().find(|v| v.columns.is_none()) {
        if surface.diagnostic.is_some() {
            let sql = format!(
                "SELECT * FROM temp.{} LIMIT 0",
                crate::quote_identifier(&view.name)
            );
            if let Err(error) = session.prepare_count_sync(&sql) {
                return Err(surface.diagnose(&view.name, None, None, error));
            }
        }
        return Err(rejected(SandboxRejection::Surface));
    }
    let columns = shapes
        .iter()
        .filter_map(|v| Some((v.name.to_ascii_lowercase(), v.columns.as_deref()?)))
        .collect();
    metadata::validate(surface, &columns)?;
    if surface.diagnostic.is_some() {
        for name in surface.function_metadata.keys() {
            if !contains_ascii_ci(public, name)
                && surface.table_signature(name).is_none()
                && !surface
                    .declarations
                    .iter()
                    .flat_map(|d| &d.functions)
                    .any(|f| f.public && f.name.eq_ignore_ascii_case(name))
            {
                return Err(surface.diagnose(name, None, None, "unknown documented function"));
            }
        }
    }
    Ok(())
}

/// Synchronous body of [`validate_views`] running directly on the worker
/// thread.
pub(super) fn validate_views_sync(
    session: &mut WorkerSession,
    surface: &QuerySurface,
) -> Result<Access> {
    let mut registered = registry_sync(session)?;
    let mut public = allowed_function_names(surface);
    public.retain(|name| registered.counts.contains_key(name));
    registered
        .kinds
        .retain(|name, _| public.binary_search(name).is_ok());
    // The sandbox admits exactly these built-in eponymous functions. Keep
    // discovery and authorization on the same list, even before first use.
    for &name in super::BUILTIN_ALLOWED_TABLE_FUNCTIONS {
        registered.kinds.insert(name.to_owned(), "table_function");
    }
    let standalone = Declaration::default();
    let (modules, catalog, views) = if surface.declarations.is_empty() {
        let views = temp_view_texts_sync(session)?
            .into_iter()
            .map(|(name, _)| (name.to_ascii_lowercase(), 0))
            .collect();
        (vec![&standalone], None, views)
    } else {
        if !surface.temp_views.is_empty()
            || !surface.prepare_hooks.is_empty()
            || !surface.allowed_functions.is_empty()
        {
            return Err(rejected(SandboxRejection::Surface));
        }
        let modules = active(surface);
        if surface
            .allowed_views
            .iter()
            .any(|root| !modules.iter().any(|d| contains_ascii_ci(&d.exports, root)))
        {
            return Err(rejected(SandboxRejection::Surface));
        }
        let catalog = surface
            .catalog
            .as_deref()
            .ok_or_else(|| rejected(SandboxRejection::Surface))?;
        check_owners(surface, catalog, &modules)?;
        let views = install_sync(session, &modules)?;
        (modules, Some(catalog), views)
    };
    let mut graph = Graph {
        surface,
        modules: &modules,
        views,
        catalog,
        public,
        reads: BTreeMap::new(),
    };
    let before = temp_view_texts_sync(session)?;
    let shapes = view_shapes_sync(session, before)?;
    check_shapes(session, surface, &shapes, &graph.public)?;
    // A standalone host view has no module inventory. Reject unsupported
    // virtual tables and their storage before the names pass resets SQLite's
    // schema and disconnects the modules.
    let mut unsupported = BTreeSet::new();
    if graph.catalog.is_none() && !shapes.is_empty() {
        session.query_oneshot_sync("PRAGMA main.table_list", |stmt| {
            let name_col = stmt.column_index("name")?;
            let type_col = stmt.column_index("type")?;
            while stmt.step()? {
                if matches!(stmt.column_str(type_col)?, "virtual" | "shadow") {
                    unsupported.insert(stmt.column_str(name_col)?.to_ascii_lowercase());
                }
            }
            Ok(())
        })?;
    }
    with_stubs_sync(session, &shapes, |session| {
        record_all_sync(session, &shapes, &unsupported, &mut graph)
    })?;
    let mut access = graph.reachable(&surface.allowed_views)?;
    access.selection.public = graph.public;
    access.selection.kinds = registered.kinds;
    for view in shapes {
        if let Some(entry) = access
            .selection
            .views
            .get_mut(&view.name.to_ascii_lowercase())
        {
            *entry = (view.sql, view.columns.unwrap_or_default());
        }
    }
    Ok(access)
}
