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
    is_forbidden_catalog_table, query, rejected, sql_tokens, temp_view_texts, view_shapes,
    with_stubs,
};
use crate::{
    database::{SchemaCatalog, catalog::table::Kind, surface::Declaration},
    sqlite::table::Module as TableModule,
};

/// Host-only identity of a resolved selection. Compare privately across opens.
/// Scope values never enter SQL, discovery results or debug output.
#[derive(Clone, PartialEq, Eq, Hash, Default)]
pub struct Selection {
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
async fn install(
    conn: &Connection,
    declarations: &[&Declaration],
) -> Result<BTreeMap<String, usize>> {
    let owners = Arc::new(Mutex::new(BTreeMap::new()));
    for (index, d) in declarations.iter().enumerate() {
        let recorded = Arc::clone(&owners);
        conn.set_authorizer(move |op, name, _, db, _| {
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
        })
        .await?;
        for script in &d.scripts {
            query(script).execute(conn).await?;
        }
        conn.clear_authorizer().await?;
    }
    let map = owners
        .lock()
        .unwrap_or_else(PoisonError::into_inner)
        .clone();
    for (index, d) in declarations.iter().enumerate() {
        for name in d.exports.iter().chain(&d.provides) {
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

/// Prepare a trusted view body without executing any row or expanding its
/// children. SQLite stored this text after parsing the CREATE VIEW statement.
async fn record(conn: &Connection, view: &ViewShape) -> Result<Reads> {
    let mut body = None;
    for token in sql_tokens(&view.sql) {
        let token = token.map_err(|_| rejected(SandboxRejection::Surface))?;
        if token.kind == SqlTokenKind::Word && token.text.eq_ignore_ascii_case("as") {
            body = Some(&view.sql[token.start + token.text.len()..]);
            break;
        }
    }
    let sql = body.ok_or_else(|| rejected(SandboxRejection::Surface))?;
    let reads = Arc::new(Mutex::new(Reads::default()));
    let recorded = Arc::clone(&reads);
    let owner = view.name.to_ascii_lowercase();
    conn.set_authorizer(move |action, table, column, db, accessor| {
        let mut data = recorded.lock().unwrap_or_else(PoisonError::into_inner);
        let context = || accessor.unwrap_or(&owner).to_ascii_lowercase();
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
    })
    .await?;
    let result = conn.prepare_described(sql).await;
    conn.clear_authorizer().await?;
    if result?.statements != 1 {
        return Err(rejected(SandboxRejection::Surface));
    }
    let mut data = reads.lock().unwrap_or_else(PoisonError::into_inner);
    Ok(mem::take(&mut *data))
}

/// Validate module identities and versions against the pinned inventory.
fn check_owners(catalog: &SchemaCatalog, declarations: &[&Declaration]) -> Result<()> {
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
            return Err(rejected(SandboxRejection::Surface));
        }
    }
    Ok(())
}

/// Dependencies of each actual view. No edge comes from a search of SQL text.
struct Graph<'a> {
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
    /// Validate each edge independently, including edges outside the roots.
    fn check(&self, name: &str, reads: &Reads) -> Result<()> {
        let Some(index) = self.views.get(name) else {
            return Err(rejected(SandboxRejection::Surface));
        };
        let d = self.modules[*index];
        for (db, table, _) in &reads.tables {
            if is_builtin_table_function(table) {
                continue;
            }
            if db == "main" {
                if let Some(catalog) = &self.catalog {
                    if !catalog.tables.iter().any(|(name, info)| {
                        name.eq_ignore_ascii_case(table) && info.kind == Kind::Table
                    }) {
                        return Err(rejected(SandboxRejection::Surface));
                    }
                    if let Some(owner) = &d.owner
                        && catalog.owner(table) != Some(owner.id.as_str())
                    {
                        return Err(rejected(SandboxRejection::Surface));
                    }
                }
            } else if let Some(target) = self.views.get(table) {
                if target != index && !contains_ascii_ci(&d.uses, table) {
                    return Err(rejected(SandboxRejection::Surface));
                }
            } else if !db.is_empty() {
                return Err(rejected(SandboxRejection::Surface));
            }
        }
        for (function, _) in &reads.functions {
            if !contains_ascii_ci(&self.public, function)
                && !d
                    .functions
                    .iter()
                    .any(|f| f.name.eq_ignore_ascii_case(function))
            {
                return Err(rejected(SandboxRejection::Surface));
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
            if !seen.insert(name.clone()) {
                continue;
            }
            let reads = self
                .reads
                .get(&name)
                .ok_or_else(|| rejected(SandboxRejection::Surface))?;
            let d = self.modules[self.views[&name]];
            if let Some(owner) = &d.owner {
                selection
                    .modules
                    .insert((owner.id.clone(), owner.prefix.clone(), owner.version));
            }
            for (db, table, ctx) in &reads.tables {
                if is_builtin_table_function(table) {
                    continue;
                }
                let schema = if db == "main" {
                    tables.insert(table.clone());
                    "main"
                } else if self.views.contains_key(table) {
                    pending.push(table.clone());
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
    let mut result = Registry::default();
    for row in query("PRAGMA function_list").fetch_all(conn).await? {
        let name = row.get_value::<String>("name")?.to_ascii_lowercase();
        *result.counts.entry(name.clone()).or_default() += 1;
        let kind = match row.get_value::<String>("type")?.as_str() {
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
    Ok(result)
}

/// Validate all declared relations over stubs. The second prepare under the
/// run authorizer checks the same dependencies after the real views return.
pub(super) async fn validate(conn: &mut Connection, selected: &QuerySurface) -> Result<Access> {
    if selected.tables.is_empty() {
        return validate_views(conn, selected).await;
    }
    // Resolve every trusted view before the modules even exist. This also
    // rejects indirect dependencies through another host view.
    let mut views = selected.clone();
    views
        .allowed_views
        .retain(|n| selected.table_signature(n).is_none());
    let mut access = validate_views(conn, &views).await?;
    access.selection.names.clone_from(&selected.allowed_views);
    let mut names = BTreeSet::new();
    let mut physical = BTreeSet::new();
    for row in query("PRAGMA table_list").fetch_all(&*conn).await? {
        let name = row.get_value::<String>("name")?.to_ascii_lowercase();
        if row.get_value::<String>("schema")? == "main"
            && row.get_value::<String>("type")? == "table"
        {
            physical.insert(name.clone());
        }
        names.insert(name);
    }
    for row in query("PRAGMA module_list").fetch_all(&*conn).await? {
        names.insert(row.get_value::<String>("name")?.to_ascii_lowercase());
    }
    if query("SELECT 1 FROM temp.sqlite_schema WHERE type='trigger'")
        .fetch_optional(&*conn)
        .await?
        .is_some()
    {
        return Err(rejected(SandboxRejection::Surface));
    }
    for d in &selected.tables {
        let sig = d.signature;
        let mut columns = BTreeSet::new();
        if !contains_ascii_ci(&selected.allowed_views, sig.name)
            || !identifier(sig.name)
            || is_forbidden_catalog_table(sig.name)
            || !names.insert(sig.name.to_ascii_lowercase())
            || !(1..=16).contains(&sig.inputs.len())
            || !(1..=31).contains(&sig.columns.len())
            || sig
                .columns
                .iter()
                .chain(sig.inputs)
                .any(|(n, _)| !identifier(n) || !columns.insert(n.to_ascii_lowercase()))
        {
            return Err(rejected(SandboxRejection::Surface));
        }
        for lookup in sig.lookups {
            for table in lookup.tables {
                if is_forbidden_catalog_table(table)
                    || !physical.contains(&table.to_ascii_lowercase())
                {
                    return Err(rejected(SandboxRejection::Surface));
                }
                access.selection.tables.push(table.to_ascii_lowercase());
            }
        }
        access.selection.signatures.push(sig);
        access
            .selection
            .kinds
            .insert(sig.name.to_ascii_lowercase(), "table_function");
        conn.worker
            .register_table(TableModule {
                definition: d.clone(),
                work: conn.sandbox_work()?,
            })
            .await?;
        // Establish the declaration before SQLite installs the caller policy.
        query(&format!(
            "PRAGMA main.table_info({})",
            crate::quote_identifier(sig.name)
        ))
        .fetch_all(&*conn)
        .await?;
    }
    access.selection.tables.sort();
    access.selection.tables.dedup();
    Ok(access)
}

/// Restrict host identifiers to the portable SQL subset.
fn identifier(name: &str) -> bool {
    name.as_bytes().first().is_some_and(u8::is_ascii_alphabetic)
        && name.bytes().all(|b| b.is_ascii_alphanumeric() || b == b'_')
}

/// Validate only the host view graph.
async fn validate_views(conn: &mut Connection, surface: &QuerySurface) -> Result<Access> {
    let mut registered = registry(conn).await?;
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
        let views = temp_view_texts(conn)
            .await?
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
        check_owners(catalog, &modules)?;
        let views = install(conn, &modules).await?;
        (modules, Some(catalog), views)
    };
    let mut graph = Graph {
        modules: &modules,
        views,
        catalog,
        public,
        reads: BTreeMap::new(),
    };
    let before = temp_view_texts(conn).await?;
    let shapes = view_shapes(conn, before).await?;
    if shapes.iter().any(|v| v.columns.is_none()) {
        return Err(rejected(SandboxRejection::Surface));
    }
    // A standalone host view has no module inventory. Reject unsupported
    // virtual tables and their storage before the names pass resets SQLite's
    // schema and disconnects the modules.
    let mut unsupported = BTreeSet::new();
    if graph.catalog.is_none() && !shapes.is_empty() {
        for row in query("PRAGMA main.table_list").fetch_all(&*conn).await? {
            if matches!(
                row.get_value::<String>("type")?.as_str(),
                "virtual" | "shadow"
            ) {
                unsupported.insert(row.get_value::<String>("name")?.to_ascii_lowercase());
            }
        }
    }
    with_stubs(conn, &shapes, async |conn| {
        for view in &shapes {
            let name = view.name.to_ascii_lowercase();
            let reads = record(conn, view).await?;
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
    })
    .await?;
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
