//! The worker keeps the authorizer installed from preparation through reset.

use std::{
    cell::Cell,
    sync::{
        Arc, Mutex, PoisonError,
        atomic::{AtomicBool, Ordering},
    },
};

use super::{
    Call, ReadMode, Result, SandboxBindings, SandboxError, SandboxLimits, SandboxQueryOptions,
    SandboxQueryResult, SandboxRejection, SandboxStage, SurfaceInventory, WorkerSession, rejected,
};
use crate::{
    ActionCode, AuthResult, Error, SandboxColumnInfo, Selection,
    bounded::CappedRows,
    database::{
        catalog::{self, CatalogSource},
        sandbox::{
            BUILTIN_ALLOWED_FUNCTIONS, StatementLimits, is_forbidden_catalog_table,
            map_sandbox_error, public_schema, public_type, validate_input,
        },
    },
    sql_tokens,
};

/// SQLite needs narrow catalog privileges for its own schema updates. A
/// CREATE TABLE AS SELECT reads the source before SQLite fills the catalog
/// row. Only SQLite's final lookup by rowid may read that row.
#[derive(Clone, Copy, PartialEq, Eq)]
enum Catalog {
    /// No schema operation in progress.
    None,
    /// CREATE is still compiling any caller-supplied expressions.
    Create,
    /// SQLite just assigned the SQL text of the new catalog row.
    Rowid,
    /// ALTER rewrites the existing definition.
    Alter,
    /// DROP locates the object's existing pages.
    Drop,
}

/// Each authorizer is local to one worker and one caller statement.
struct Policy {
    /// Only execute can modify a table.
    write: bool,
    /// SQLite's internal schema work, never inherited by views or triggers.
    catalog: Cell<Catalog>,
    /// DDL must return zero even when SQLite remembers a prior update.
    ddl: Arc<AtomicBool>,
}

impl Policy {
    /// Grant the catalog actions SQLite needs for the current DDL operation.
    /// No user SELECT has catalog access, including the SELECT in CREATE.
    fn internal(
        &self,
        action: ActionCode,
        first: Option<&str>,
        second: Option<&str>,
        database: Option<&str>,
    ) -> bool {
        let catalog = self.catalog.get();
        if catalog == Catalog::Alter {
            if matches!(action, ActionCode::Read | ActionCode::Update)
                && database == Some("temp")
                && first == Some("sqlite_temp_master")
            {
                return true;
            }
            if action == ActionCode::Function
                && matches!(
                    second,
                    Some(
                        "sqlite_rename_column"
                            | "sqlite_rename_table"
                            | "sqlite_rename_test"
                            | "sqlite_rename_quotefix"
                            | "sqlite_drop_column"
                    )
                )
            {
                return true;
            }
        }
        if database != Some("main") {
            return false;
        }
        if matches!(catalog, Catalog::Drop | Catalog::Alter) && first == Some("sqlite_sequence") {
            return matches!(
                action,
                ActionCode::Read | ActionCode::Delete | ActionCode::Update
            );
        }
        if first != Some("sqlite_master") {
            return false;
        }
        match action {
            ActionCode::Read if catalog == Catalog::Rowid && second == Some("ROWID") => {
                self.catalog.set(Catalog::None);
                true
            }
            ActionCode::Read => matches!(catalog, Catalog::Drop | Catalog::Alter),
            ActionCode::Update => {
                if catalog == Catalog::Create && second == Some("sql") {
                    self.catalog.set(Catalog::Rowid);
                }
                catalog != Catalog::None
            }
            // SQLite requests these before the CREATE or DROP callback.
            ActionCode::Insert | ActionCode::Delete => true,
            _ => false,
        }
    }

    /// Nested reads and writes have exactly the ordinary table policy.
    fn allowed(
        &self,
        action: ActionCode,
        first: Option<&str>,
        second: Option<&str>,
        database: Option<&str>,
        source: Option<&str>,
    ) -> bool {
        if self.write && source.is_none() && self.internal(action, first, second, database) {
            return true;
        }
        let ordinary = first.is_some_and(|name| !is_forbidden_catalog_table(name));
        match action {
            ActionCode::Select | ActionCode::Recursive => true,
            ActionCode::Function => second.is_some_and(|name| {
                BUILTIN_ALLOWED_FUNCTIONS
                    .iter()
                    .any(|allowed| allowed.eq_ignore_ascii_case(name))
            }),
            ActionCode::Read => database.is_none_or(|db| db == "main") && ordinary,
            ActionCode::Delete | ActionCode::Insert | ActionCode::Update => {
                self.write && database == Some("main") && ordinary
            }
            _ if !self.write || source.is_some() => false,
            ActionCode::AlterTable => {
                self.catalog.set(Catalog::Alter);
                self.ddl.store(true, Ordering::Relaxed);
                first == Some("main")
                    && second.is_some_and(|table| !is_forbidden_catalog_table(table))
            }
            _ => {
                let catalog = match action {
                    ActionCode::CreateIndex
                    | ActionCode::CreateTable
                    | ActionCode::CreateTrigger
                    | ActionCode::CreateView => Catalog::Create,
                    ActionCode::DropIndex
                    | ActionCode::DropTable
                    | ActionCode::DropView
                    | ActionCode::DropTrigger => Catalog::Drop,
                    ActionCode::Reindex => Catalog::None,
                    _ => return false,
                };
                self.catalog.set(catalog);
                self.ddl.store(true, Ordering::Relaxed);
                database == Some("main")
                    && ![first, second]
                        .into_iter()
                        .flatten()
                        .any(|n| n.eq_ignore_ascii_case("_musq_modules"))
            }
        }
    }
}

/// Only SQLite can distinguish trigger-body semicolons from a trailing
/// statement. The worker counts prepared statements before it steps one.
fn trigger_definition(sql: &str) -> bool {
    let mut tokens = sql_tokens(sql);
    ["CREATE", "TRIGGER"].iter().all(
        |word| matches!(tokens.next(), Some(Ok(token)) if token.text.eq_ignore_ascii_case(word)),
    )
}

/// SQLite verifies the statement count under the same authorizer as the
/// final compilation. Clear all cached statements before returning control
/// to trusted transaction and catalog code.
fn authorized<T>(
    session: &mut WorkerSession,
    call: &Call,
    sql: &str,
    write: bool,
    run: impl FnOnce(&mut WorkerSession, &AtomicBool) -> Result<T>,
) -> Result<T> {
    match validate_input(sql, &call.options) {
        Err(Error::Sandbox(SandboxError::Rejected(SandboxRejection::Multiple)))
            if write && trigger_definition(sql) => {}
        other => other?,
    }
    let denial = Arc::new(Mutex::new(None));
    let ddl = Arc::new(AtomicBool::new(false));
    let record = Arc::clone(&denial);
    let policy = Policy {
        write,
        catalog: Cell::new(Catalog::None),
        ddl: Arc::clone(&ddl),
    };
    let setup = StatementLimits::current(session)?;
    let result = (|| {
        StatementLimits::of(&call.options).tighten_sync(session)?;
        session.set_authorizer_sync(Box::new(move |action, first, second, database, source| {
            if policy.allowed(action, first, second, database, source) {
                AuthResult::Ok
            } else {
                *record.lock().unwrap_or_else(PoisonError::into_inner) = Some(action);
                AuthResult::Deny
            }
        }))?;
        match session.prepare_count_sync(sql) {
            Ok(1) => run(session, &ddl).map_err(|err| {
                map_sandbox_error(err, &denial, call.deadline, SandboxStage::Execute, None)
            }),
            Ok(0) => Err(rejected(SandboxRejection::Empty)),
            Ok(_) => Err(rejected(SandboxRejection::Multiple)),
            Err(err) => Err(map_sandbox_error(
                err,
                &denial,
                call.deadline,
                SandboxStage::Prepare,
                Some(sql),
            )),
        }
    })();
    // Restore both settings even if installation or removal failed. Never
    // reuse a connection after incomplete restoration.
    let cleared = session.clear_authorizer_sync();
    let restored = setup.set_sync(session);
    if cleared.is_err() || restored.is_err() {
        call.access.abandoned.cancel();
    }
    cleared?;
    restored?;
    result
}

/// Bind against the actual statement. SQLite retains the count of the
/// previous modification across DDL, so explicitly return zero for DDL.
pub(super) fn execute(
    session: &mut WorkerSession,
    call: &Call,
    sql: &str,
    params: &SandboxBindings,
) -> Result<u64> {
    authorized(session, call, sql, true, |session, ddl| {
        session.query_oneshot_sync(sql, |statement| {
            if statement.is_explain() || statement.is_readonly() || statement.column_count() != 0 {
                return Err(rejected(SandboxRejection::StatementKind));
            }
            params.bind(statement)?;
            call.check()?;
            if statement.step()? {
                return Err(rejected(SandboxRejection::StatementKind));
            }
            Ok(if ddl.load(Ordering::Relaxed) {
                0
            } else {
                statement.changes()
            })
        })
    })
}

/// Row collection and explanation use the same bounds as read-only sessions.
pub(super) fn read(
    session: &mut WorkerSession,
    call: &Call,
    sql: &str,
    params: &SandboxBindings,
    mode: ReadMode,
) -> Result<SandboxQueryResult> {
    let mut rows = CappedRows::new(&call.options, &call.access.work, mode)?;
    authorized(session, call, sql, false, |session, _| {
        session.bounded(sql, params, &mut rows)
    })?;
    rows.finish()
}

/// Return schema facts for the ordinary tables visible on this transaction.
pub(super) fn inventory(
    session: &mut WorkerSession,
    options: &SandboxQueryOptions,
) -> Result<SurfaceInventory> {
    let catalog = Arc::new(catalog::read_pinned_sync(
        session,
        SandboxLimits::ordinary_file(),
        CatalogSource::Writer,
    )?);
    let mut surface = catalog.default_surface()?;
    surface.catalog = Some(Arc::clone(&catalog));
    let selection = Selection::writer(session, &surface)?;
    if surface.allowed_views.len() > options.max_rows {
        return Err(SandboxError::LimitExceeded("too many tables for this result".into()).into());
    }
    let mut schemas = Vec::new();
    let mut remaining = options.max_bytes;
    let mut charge = |value: &str| -> Result<()> {
        remaining = remaining
            .checked_sub(value.len())
            .ok_or(SandboxError::OutputTooLarge {
                max_bytes: options.max_bytes,
            })?;
        Ok(())
    };
    for function in selection.public_functions() {
        charge(function)?;
        charge(selection.function_kind(function))?;
    }
    for name in &surface.allowed_views {
        let table = &catalog.tables[name];
        let columns = table
            .columns
            .iter()
            .map(|column| SandboxColumnInfo {
                name: column.name.clone(),
                data_type: public_type(column.declared_type.clone()),
                description: None,
            })
            .collect();
        schemas.push(public_schema(&surface, name.clone(), columns));
    }
    let result = super::super::inventory::collect(&surface, selection, schemas);
    for schema in &result.relations {
        charge(&schema.name)?;
        charge(&schema.sql)?;
        charge(&schema.kind)?;
        for column in &schema.columns {
            charge(&column.name)?;
            charge(column.data_type.as_deref().unwrap_or_default())?;
        }
        for key in schema
            .primary_key
            .iter()
            .chain(schema.unique_keys.iter().flatten())
        {
            charge(key)?;
        }
        for join in &schema.joins {
            charge(&join.relation)?;
            for (child, target) in &join.columns {
                charge(child)?;
                charge(target)?;
            }
        }
    }
    Ok(result)
}
