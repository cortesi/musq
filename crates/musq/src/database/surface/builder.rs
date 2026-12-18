//! Host declarations for one module or one standalone selection.

use std::{collections::BTreeSet, sync::Arc};

use futures_core::future::BoxFuture;

use super::{QuerySurface, SandboxPrepareHook};
use crate::{
    Connection, Error, FunctionFlags, Result, SandboxError, SandboxRejection, SandboxWork, Value,
    quote_identifier,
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
    /// Public names before narrowing.
    pub exports: Vec<String>,
    /// Additional helpers granted to dependent modules.
    pub provides: Vec<String>,
    /// Permitted external view dependencies.
    pub uses: Vec<String>,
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

    /// Add a trusted script of TEMP view definitions. Names outside `exports`
    /// stay private. Additional scripts can reference these views.
    pub fn views(
        mut self,
        ddl: impl Into<String>,
        exports: impl IntoIterator<Item = impl Into<String>>,
    ) -> Self {
        self.declaration.scripts.push(ddl.into());
        self.declaration
            .exports
            .extend(exports.into_iter().map(Into::into));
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
            d.projections.push((table.name, table.columns));
            d.scripts.push(format!(
                "CREATE TEMP VIEW {name} AS SELECT {columns} FROM main.{name} AS source{filter};"
            ));
        }
        let functions: Vec<_> = d.functions.iter().map(|f| f.name.clone()).collect();
        let shared: Vec<_> = d.exports.iter().chain(&d.provides).cloned().collect();
        if !unique(&shared) || !unique(&d.uses) || !unique(&functions) {
            return Err(invalid());
        }
        Ok(QuerySurface {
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
