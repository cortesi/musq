//! Host declarations for one module or one standalone selection.

use std::{
    collections::{BTreeMap, BTreeSet},
    sync::{Arc, Mutex, PoisonError},
};

use futures_core::future::BoxFuture;

use super::{Definition, PrivateRows, PrivateTable, QuerySurface, SandboxPrepareHook};
use crate::{
    ActionCode, AuthResult, Connection, Error, FunctionFlags, Result, SandboxError,
    SandboxRejection, SandboxWork, Value, quote_identifier, sql_tokens,
    sqlite::connection::worker::WorkerSession,
};

/// A trusted module identity. The pinned inventory checks the prefix and
/// version.
#[derive(Debug, Clone, PartialEq, Eq)]
pub(in crate::database) struct Owner {
    /// Stable module identifier.
    pub id: String,
    /// Prefix of its physical tables.
    pub prefix: String,
    /// Schema version the host expects.
    pub version: u32,
}

/// A SQL function with one registration and one visibility.
#[derive(Clone)]
pub(in crate::database) struct Function {
    /// SQLite function name.
    pub name: String,
    /// Whether callers can use the function directly.
    pub public: bool,
    /// Register the function on this connection.
    pub install: SandboxPrepareHook,
    /// A private scope value that contributes to selection identity.
    pub scope: Option<Value>,
}

/// Declarations of a single owner. A declaration can have private views only.
#[derive(Default, Clone)]
pub(in crate::database) struct Declaration {
    /// No owner for a standalone host.
    pub owner: Option<Owner>,
    /// Same-name table projections. An absent list selects all columns.
    pub projections: Vec<(String, Option<Vec<String>>)>,
    /// Trusted SQL scripts.
    pub scripts: Vec<String>,
    /// Original script number and byte offset of each CREATE TEMP VIEW.
    pub sources: BTreeMap<String, (usize, usize)>,
    /// Names of public views, excluding direct projections and table functions.
    pub public_views: Vec<String>,
    /// Session tables installed by this declaration.
    pub private_tables: Vec<PrivateTable>,
    /// Names of all relations for the local collision check.
    pub view_names: Vec<String>,
    /// Public names before narrowing.
    pub exports: Vec<String>,
    /// Additional helpers granted to dependent modules.
    pub provides: Vec<String>,
    /// Permitted external view dependencies.
    pub uses: Vec<String>,
    /// Table functions visible to callers or to this declaration's private
    /// views.
    pub table_functions: Vec<Definition>,
    /// Scalar functions installed for this declaration.
    pub functions: Vec<Function>,
}

/// A row restriction on a trusted table projection.
pub struct Scope(Predicate);

/// The host supplies a bound value or a trusted expression.
enum Predicate {
    /// Equality on a column, which can be absent from the projection.
    Equal(String, Value),
    /// Host expression with access to the table as `source`.
    Sql(String),
}

impl Scope {
    /// Require equality to a non-NULL value, held on the connection.
    #[must_use]
    pub fn equal(column: impl Into<String>, value: Value) -> Self {
        Self(Predicate::Equal(column.into(), value))
    }

    /// Use a trusted SQL expression. Refer to the table as `source`. Register
    /// values with [`QuerySurfaceBuilder::scope`]. Never interpolate user
    /// input.
    #[must_use]
    pub fn predicate(expression: impl Into<String>) -> Self {
        Self(Predicate::Sql(expression.into()))
    }
}

/// A same-name projection of a table in main.
struct Projection {
    /// Physical table name.
    name: String,
    /// Names in output order, or all columns.
    columns: Option<Vec<String>>,
    /// Row predicate, when restricted.
    predicate: Option<String>,
}

/// Declare the public and private relations of one owner. Compose owners with
/// [`QuerySurface::union`]. Opening the selection checks its actual SQLite
/// reads.
#[must_use]
#[derive(Default)]
pub struct QuerySurfaceBuilder {
    /// Checked at build and again against the pinned inventory.
    declaration: Declaration,
    /// Tables awaiting their predicates.
    tables: Vec<Projection>,
    /// Documentation from public view scripts only.
    view_metadata: BTreeMap<String, super::ViewMetadata>,
    /// First invalid operation, reported by build.
    error: Option<Error>,
}

/// Choose the columns of one same-name table projection.
#[must_use]
pub struct TableBuilder {
    /// Builder to return once the projection is complete.
    parent: QuerySurfaceBuilder,
    /// Physical table name.
    name: String,
}

impl TableBuilder {
    /// Expose every ordinary and generated column.
    pub fn all_columns(self) -> QuerySurfaceBuilder {
        self.project(None)
    }

    /// Expose the named columns in the given order.
    pub fn columns(
        mut self,
        names: impl IntoIterator<Item = impl Into<String>>,
    ) -> QuerySurfaceBuilder {
        let names: Vec<_> = names.into_iter().map(Into::into).collect();
        if names.is_empty() || !unique(&names) {
            self.parent.fail();
        }
        self.project(Some(names))
    }

    /// Keep the projection until the host has supplied the predicates.
    fn project(mut self, columns: Option<Vec<String>>) -> QuerySurfaceBuilder {
        self.parent.declaration.exports.push(self.name.clone());
        self.parent.tables.push(Projection {
            name: self.name,
            columns,
            predicate: None,
        });
        self.parent
    }
}

/// Hide declaration details and scope values.
pub(in crate::database) fn invalid() -> Error {
    SandboxError::Rejected(SandboxRejection::Surface).into()
}

/// Test nonempty names under SQLite's ASCII identifier comparison.
pub(in crate::database) fn unique(names: &[String]) -> bool {
    let mut seen = BTreeSet::new();
    names.iter().all(|name| {
        !name.is_empty() && !name.contains('\0') && seen.insert(name.to_ascii_lowercase())
    })
}

impl QuerySurfaceBuilder {
    /// Keep a failed operation terminal even if the host chains more calls.
    fn fail(&mut self) {
        self.error.get_or_insert_with(invalid);
    }

    /// Require the given module, table prefix and schema version.
    pub fn module(
        mut self,
        id: impl Into<String>,
        prefix: impl Into<String>,
        version: u32,
    ) -> Self {
        let owner = Owner {
            id: id.into(),
            prefix: prefix.into(),
            version,
        };
        if self.declaration.owner.is_some() || owner.id.is_empty() || owner.prefix.is_empty() {
            self.fail();
        }
        self.declaration.owner = Some(owner);
        self
    }

    /// Begin a same-name projection of an ordinary table.
    pub fn table(self, name: impl Into<String>) -> TableBuilder {
        TableBuilder {
            parent: self,
            name: name.into(),
        }
    }

    /// Restrict one or more previously declared projections before joins and
    /// aggregation.
    pub fn scope_tables(
        mut self,
        names: impl IntoIterator<Item = impl Into<String>>,
        scope: Scope,
    ) -> Self {
        let names: Vec<_> = names.into_iter().map(Into::into).collect();
        if names.is_empty() || !unique(&names) {
            self.fail();
            return self;
        }
        let predicate = match scope.0 {
            Predicate::Equal(column, value) => {
                let name = format!("_musq_scope_{}", names[0]);
                self = self.scope(&name, value);
                format!(
                    "source.{} = {}()",
                    quote_identifier(&column),
                    quote_identifier(&name)
                )
            }
            Predicate::Sql(sql) => sql,
        };
        for name in names {
            let Some(table) = self
                .tables
                .iter_mut()
                .find(|table| table.name.eq_ignore_ascii_case(&name))
            else {
                self.fail();
                break;
            };
            if table.predicate.replace(predicate.clone()).is_some() {
                self.fail();
                break;
            }
        }
        self
    }

    /// Load indexed rows for this declaration's private views once per reader.
    /// Supply one CREATE TEMP TABLE statement. Use INTEGER, INT, TEXT, REAL
    /// or BLOB columns with optional NOT NULL, PRIMARY KEY and UNIQUE.
    /// STRICT and WITHOUT ROWID are optional. Read the pinned snapshot from
    /// the connection and push values in column order into the supplied sink.
    pub fn private_table<F>(mut self, ddl: impl Into<String>, load: F) -> Self
    where
        F: for<'a> Fn(
                &'a Connection,
                &'a SandboxWork,
                &'a mut PrivateRows,
            ) -> BoxFuture<'a, Result<()>>
            + Send
            + Sync
            + 'static,
    {
        match PrivateTable::new(ddl.into(), Arc::new(load)) {
            Ok(table) => {
                self.declaration.view_names.push(table.name.clone());
                self.declaration.private_tables.push(table);
            }
            Err(e) => {
                self.error.get_or_insert(e);
            }
        }
        self
    }

    /// Install private TEMP views that may access this owner's storage.
    pub fn private_views(self, ddl: impl Into<String>) -> Self {
        self.add_views(ddl.into(), false)
    }

    /// Publish all TEMP views in this block. Use private helpers for storage
    /// reads.
    pub fn public_views(self, ddl: impl Into<String>) -> Self {
        self.add_views(ddl.into(), true)
    }

    /// Use SQLite's own identifier spelling and statement validation.
    fn add_views(mut self, script: String, public: bool) -> Self {
        match view_names(&script) {
            Ok((names, offsets)) => {
                let script_id = self.declaration.scripts.len();
                self.declaration.sources.extend(
                    names
                        .iter()
                        .zip(offsets)
                        .map(|(name, offset)| (name.to_ascii_lowercase(), (script_id, offset))),
                );
                if public {
                    if let Err(error) = super::metadata::parse(&script)
                        .and_then(|docs| super::metadata::merge(&mut self.view_metadata, docs))
                    {
                        self.error.get_or_insert(error);
                        return self;
                    }
                    self.declaration.exports.extend(names.iter().cloned());
                    self.declaration.public_views.extend(names.iter().cloned());
                }
                self.declaration.view_names.extend(names);
                self.declaration.scripts.push(script);
            }
            Err(error) => {
                self.error.get_or_insert(error);
            }
        }
        self
    }

    /// Grant other modules access to these private helpers through
    /// [`Self::uses`].
    pub fn provides(mut self, names: impl IntoIterator<Item = impl Into<String>>) -> Self {
        self.declaration
            .provides
            .extend(names.into_iter().map(Into::into));
        self
    }

    /// Declare reads of another module's public views or granted helpers.
    pub fn uses(mut self, names: impl IntoIterator<Item = impl Into<String>>) -> Self {
        self.declaration
            .uses
            .extend(names.into_iter().map(Into::into));
        self
    }

    /// Bind a non-NULL value as a private zero-argument function in trusted
    /// SQL.
    pub fn scope(mut self, name: impl Into<String>, value: Value) -> Self {
        if matches!(value, Value::Null { .. })
            || matches!(value, Value::Double { value, .. } if value.is_nan())
        {
            self.fail();
            return self;
        }
        let bound = value.clone();
        let flags = FunctionFlags {
            deterministic: true,
            direct_only: false,
            innocuous: true,
        };
        let mut function = scalar(name.into(), 0, flags, move |_, _| Ok(bound.clone()), false);
        function.scope = Some(value);
        self.declaration.functions.push(function);
        self
    }

    /// Register a scalar function callable only by this owner's views.
    pub fn private_function(
        mut self,
        name: impl Into<String>,
        arity: i32,
        flags: FunctionFlags,
        function: impl Fn(&[Value], &SandboxWork) -> Result<Value> + Send + Sync + 'static,
    ) -> Self {
        self.declaration
            .functions
            .push(scalar(name.into(), arity, flags, function, false));
        self
    }

    /// Register a scalar function callable by the reader.
    pub fn public_function(
        mut self,
        name: impl Into<String>,
        arity: i32,
        flags: FunctionFlags,
        function: impl Fn(&[Value], &SandboxWork) -> Result<Value> + Send + Sync + 'static,
    ) -> Self {
        self.declaration
            .functions
            .push(scalar(name.into(), arity, flags, function, true));
        self
    }

    /// Register one public function that needs connection-local state.
    pub fn public_function_hook<F>(mut self, name: impl Into<String>, hook: F) -> Self
    where
        F: for<'a> Fn(&'a mut Connection, &'a str, &'a SandboxWork) -> BoxFuture<'a, Result<()>>
            + Send
            + Sync
            + 'static,
    {
        self.declaration.functions.push(Function {
            name: name.into(),
            public: true,
            install: Arc::new(hook),
            scope: None,
        });
        self
    }

    /// Expose a table function directly to callers by its relation name.
    pub fn public_table_function(self, host: impl crate::TableFunction) -> Self {
        self.table_function(host, true)
    }

    /// Allow only this declaration's private views to invoke the table
    /// function.
    pub fn private_table_function(self, host: impl crate::TableFunction) -> Self {
        self.table_function(host, false)
    }

    /// Capture the host signature once and use it for every reader.
    fn table_function(mut self, host: impl crate::TableFunction, public: bool) -> Self {
        let signature = host.signature();
        self.declaration.view_names.push(signature.name.to_owned());
        if public {
            self.declaration.exports.push(signature.name.to_owned());
        }
        self.declaration.table_functions.push(Definition {
            signature,
            host: Arc::new(host),
            public,
        });
        self
    }

    /// Validate local names. SQLite checks the selected database and all
    /// cross-module dependencies when the sandbox opens the surface.
    pub fn build(mut self) -> Result<QuerySurface> {
        if let Some(error) = self.error {
            return Err(error);
        }
        let d = &mut self.declaration;
        for table in self.tables {
            let name = quote_identifier(&table.name);
            let filter = table
                .predicate
                .map(|p| format!(" WHERE ({p})"))
                .unwrap_or_default();
            let columns = table.columns.as_ref().map_or_else(
                || "*".to_owned(),
                |names| {
                    names
                        .iter()
                        .map(|name| format!("source.{}", quote_identifier(name)))
                        .collect::<Vec<_>>()
                        .join(", ")
                },
            );
            d.view_names.push(table.name.clone());
            d.projections.push((table.name, table.columns));
            d.scripts.push(format!(
                "CREATE TEMP VIEW {name} AS SELECT {columns} FROM main.{name} AS source{filter};"
            ));
        }
        let functions: Vec<_> = d.functions.iter().map(|f| f.name.clone()).collect();
        let shared: Vec<_> = d.exports.iter().chain(&d.provides).cloned().collect();
        if !unique(&d.view_names) || !unique(&shared) || !unique(&d.uses) || !unique(&functions) {
            return Err(invalid());
        }
        Ok(QuerySurface {
            view_metadata: self.view_metadata,
            allowed_views: d.exports.clone(),
            declarations: vec![Arc::new(self.declaration)],
            ..QuerySurface::new()
        })
    }
}

/// Capture one immutable registration. Each connection gets a fresh callback.
fn scalar(
    name: String,
    arity: i32,
    flags: FunctionFlags,
    function: impl Fn(&[Value], &SandboxWork) -> Result<Value> + Send + Sync + 'static,
    public: bool,
) -> Function {
    let function = Arc::new(function);
    let registered = name.clone();
    let install: SandboxPrepareHook = Arc::new(move |conn, _, work| {
        let work = work.clone();
        let name = registered.clone();
        let function = Arc::clone(&function);
        Box::pin(async move {
            conn.register_function(&name, arity, flags, move |args| function(args, &work))
                .await
        })
    });
    Function {
        name,
        public,
        install,
        scope: None,
    }
}

/// Check the statement prefix as well as SQLite's authorizer events. EXPLAIN
/// emits the same events as its body but creates no view.
fn view_names(script: &str) -> Result<(Vec<String>, Vec<usize>)> {
    let mut session = WorkerSession::temporary()?;
    let names = Arc::new(Mutex::new(Vec::new()));
    let capture = Arc::clone(&names);
    session.set_authorizer_sync(Box::new(move |op, name, _, db, _| {
        match op {
            ActionCode::CreateTempView if name.is_some() => {
                capture
                    .lock()
                    .unwrap_or_else(PoisonError::into_inner)
                    .push(name.unwrap_or_default().to_owned());
            }
            ActionCode::Insert | ActionCode::Update | ActionCode::Read
                if db == Some("temp") && name == Some("sqlite_temp_master") => {}
            _ => return AuthResult::Deny,
        }
        AuthResult::Ok
    }))?;
    let mut first = true;
    let mut offsets = Vec::new();
    for token in sql_tokens(script) {
        let token = token?;
        if token.text == ";" {
            first = true;
        } else if first {
            if !token.text.eq_ignore_ascii_case("create") {
                return Err(invalid());
            }
            offsets.push(token.start);
            first = false;
        }
    }
    session.exec_sync(script)?;
    let names = names.lock().unwrap_or_else(PoisonError::into_inner).clone();
    if names.is_empty() || names.len() != offsets.len() || !unique(&names) {
        return Err(invalid());
    }
    Ok((names, offsets))
}
