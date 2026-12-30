//! One read snapshot with an owner for expiry and revocation.

use std::{future::pending, mem, sync::Arc};

use tokio::{
    sync::{Mutex, oneshot},
    task::JoinHandle,
    time::sleep,
};

use super::{
    CappedRows, Connection, Error, QueryDeadline, ReadMode, ReadOnlySandbox, Ready, Result,
    SandboxBindings, SandboxError, SandboxQueryOptions, SandboxQueryResult, SandboxRejection,
    SandboxRow, SandboxStage, SandboxTableInfo, SandboxTableSchema, SandboxWork, Selection,
    check_views, install_hooks, installed_tables, introspect_view_schema, open_query_surface,
    query, redact_sqlite, rejected, restore_query_only, sql_hint, temp_view_texts, timeout_error,
    validate_input, verify_snapshot,
};

/// Serialized reads on one pinned snapshot. The session owns the idle
/// connection. A call takes it under the session's only lock and returns it
/// after cleanup. Dropping an active call interrupts the worker and signals the
/// owner to close the connection. Expiry, revocation and drop also close an
/// idle session. Use [Self::close] to wait for worker shutdown.
pub struct ReadSession {
    /// Serialize operations and hand the reader to the cleanup task.
    state: Arc<Mutex<State>>,
    /// Defaults and upper bounds for each statement.
    options: SandboxQueryOptions,
    /// Cumulative work across all calls.
    work: SandboxWork,
    /// Closing this sender tells the owner to stop.
    owner: oneshot::Sender<()>,
    /// Completion of connection shutdown.
    done: JoinHandle<Result<()>>,
}

/// Only an idle session can accept another operation. A call keeps the lock
/// while it owns the connection. Failure to return it leaves the session
/// closed.
enum State {
    /// A snapshot with an active or idle lease.
    Open(Box<Reader>, Lease),
    /// No further reads are allowed.
    Closed,
}

/// The active call holds the sender. If it disappears the owner closes
/// the connection, even when the session handle is still live.
enum Lease {
    /// The next caller can borrow the reader.
    Idle(oneshot::Sender<()>),
    /// The current call holds the sender.
    Active,
}

/// A connection and the selection pinned on it.
struct Reader {
    /// Dedicated read connection.
    conn: Connection,
    /// Validated surface and deadline.
    ready: Ready,
}

/// Run the operation on a dedicated connection.
pub(super) async fn read_session(
    sandbox: &ReadOnlySandbox,
    options: &SandboxQueryOptions,
) -> Result<ReadSession> {
    let work = SandboxWork::new(options);
    let deadline = QueryDeadline {
        at: work.deadline(),
        timeout: options.timeout,
    };
    let reader = work
        .run(async {
            let mut conn = sandbox.open_pinned(options, &work).await?;
            conn.set_deadline(deadline.at).await?;
            let surface = sandbox.surface.resolve(&conn).await?;
            let schema = open_query_surface(&mut conn, &surface, "", deadline).await?;
            conn.worker
                .restrict_modules(schema.access.selection.table_modules()?)
                .await?;
            restore_query_only(&conn).await?;
            Ok(Reader {
                conn,
                ready: Ready {
                    surface,
                    schema,
                    deadline,
                },
            })
        })
        .await
        .map_err(setup_error)?;
    let (permit, abandoned) = oneshot::channel();
    let state = Arc::new(Mutex::new(State::Open(
        Box::new(reader),
        Lease::Idle(permit),
    )));
    let (owner, dropped) = oneshot::channel();
    let done = tokio::spawn(close_when_idle(
        Arc::clone(&state),
        work.clone(),
        dropped,
        abandoned,
    ));
    Ok(ReadSession {
        state,
        options: options.clone(),
        work,
        owner,
        done,
    })
}

/// A single task waits for drop or cancellation, including between calls.
/// Wait for the active call to relinquish ownership before closing.
async fn close_when_idle(
    state: Arc<Mutex<State>>,
    work: SandboxWork,
    dropped: oneshot::Receiver<()>,
    abandoned: oneshot::Receiver<()>,
) -> Result<()> {
    let _stop = work
        .run(async {
            tokio::select! {
                _ = dropped => (),
                _ = abandoned => (),
            }
            Ok(())
        })
        .await;
    let mut state = state.lock().await;
    if let State::Open(reader, _) = mem::replace(&mut *state, State::Closed) {
        reader.conn.close().await.map_err(setup_error)?;
    }
    Ok(())
}

/// Hide SQLite details from setup errors.
fn setup_error(err: Error) -> Error {
    redact_sqlite(err, SandboxStage::Setup, None)
}

impl ReadSession {
    /// Release the snapshot and wait for shutdown.
    pub async fn close(self) -> Result<()> {
        drop(self.owner);
        self.done
            .await
            .map_err(|_| rejected(SandboxRejection::Surface))?
    }

    /// Run a final trusted host read on the pinned snapshot, then close the
    /// session. The callback borrows the query-only connection and can read
    /// private tables. Use host SQL only and bind any values from the caller.
    /// The host must check access to the rows it returns and handle its own
    /// errors. The sandbox does not filter these rows or redact callback
    /// errors.
    ///
    /// The session deadline, cancellation signal and work budget still apply.
    /// The callback must leave the transaction open. This method returns an
    /// error if the callback replaces the snapshot.
    pub async fn finish_with<T>(self, read: impl AsyncFnOnce(&Connection) -> T) -> Result<T> {
        let result = self
            .run(async move |reader| {
                // Ending the pinned transaction removes this savepoint.
                let tx = reader.conn.begin().await?;
                let value = read(&tx).await;
                tx.rollback().await?;
                verify_snapshot(&reader.conn).await?;
                Ok(Ok(value))
            })
            .await;
        let closed = self.close().await;
        let value = result?;
        closed?;
        Ok(value)
    }

    /// Only a clean verdict lets another call use the connection.
    async fn run<T>(
        &self,
        operation: impl AsyncFnOnce(&mut Reader) -> Result<Result<T>>,
    ) -> Result<T> {
        let mut state = self.state.lock().await;
        self.work.check()?;
        let State::Open(reader, lease) = &mut *state else {
            return Err(rejected(SandboxRejection::Surface));
        };
        let Lease::Idle(permit) = mem::replace(lease, Lease::Active) else {
            return Err(rejected(SandboxRejection::Surface));
        };
        let verdict = self
            .work
            .run(operation(reader))
            .await
            .map_err(setup_error)?;
        *lease = Lease::Idle(permit);
        verdict
    }

    /// Return the verified identity of this selection.
    pub async fn selection(&self) -> Result<Selection> {
        self.run(async |reader| Ok(Ok(reader.ready.schema.access.selection.clone())))
            .await
    }

    /// Describe all public relations and functions on this pinned source.
    pub async fn inventory(&self) -> Result<super::SurfaceInventory> {
        self.run(async |reader| {
            Ok(Ok(super::inventory::inspect(
                &reader.conn,
                &reader.ready.surface,
                &reader.ready.schema,
            )
            .await?))
        })
        .await
    }

    /// List the installed public relations on the pinned source.
    pub async fn tables(&self) -> Result<Vec<SandboxTableInfo>> {
        self.run(async |reader| {
            Ok(Ok(installed_tables(
                &reader.ready.schema,
                &reader.ready.surface,
            )?))
        })
        .await
    }

    /// Describe an installed public relation.
    pub async fn schema(&self, name: &str) -> Result<SandboxTableSchema> {
        self.run(async |reader| {
            let surface = &reader.ready.surface;
            let Some(name) = surface
                .allowed_views
                .iter()
                .find(|item| item.eq_ignore_ascii_case(name))
            else {
                return Ok(Err(rejected(SandboxRejection::UnknownRelation)));
            };
            Ok(
                introspect_view_schema(&reader.conn, surface, &reader.ready.schema, name)
                    .await?
                    .ok_or_else(|| rejected(SandboxRejection::UnknownRelation)),
            )
        })
        .await
    }

    /// Execute an independently authorized statement.
    pub async fn query(&self, sql: &str, params: &SandboxBindings) -> Result<SandboxQueryResult> {
        self.query_with_options(sql, params, &self.options).await
    }

    /// Apply the supplied shape and cost rules to one statement. The session
    /// caps the row, byte, SQLite and time limits. Connection settings and
    /// cumulative work limits stay fixed. Either cancellation signal can stop
    /// the call. Cancellation or timeout during execution closes the session.
    pub async fn query_with_options(
        &self,
        sql: &str,
        params: &SandboxBindings,
        options: &SandboxQueryOptions,
    ) -> Result<SandboxQueryResult> {
        self.statement(sql, params, ReadMode::Query, options).await
    }

    /// Return at most one row. Reject a second row.
    pub async fn query_one(
        &self,
        sql: &str,
        params: &SandboxBindings,
    ) -> Result<Option<SandboxRow>> {
        self.query_one_with_options(sql, params, &self.options)
            .await
    }

    /// Apply [Self::query_with_options] rules and reject a second row.
    pub async fn query_one_with_options(
        &self,
        sql: &str,
        params: &SandboxBindings,
        options: &SandboxQueryOptions,
    ) -> Result<Option<SandboxRow>> {
        let mut result = self.statement(sql, params, ReadMode::One, options).await?;
        Ok(result.rows.pop().map(|values| SandboxRow {
            columns: result.columns,
            values,
        }))
    }

    /// Return the redacted query plan without executing the statement.
    pub async fn explain(&self, sql: &str, params: &SandboxBindings) -> Result<SandboxQueryResult> {
        self.explain_with_options(sql, params, &self.options).await
    }

    /// Apply [Self::query_with_options] rules to the redacted query plan.
    pub async fn explain_with_options(
        &self,
        sql: &str,
        params: &SandboxBindings,
        options: &SandboxQueryOptions,
    ) -> Result<SandboxQueryResult> {
        self.statement(sql, params, ReadMode::Explain, options)
            .await
    }

    /// Run both authorization passes on the pinned snapshot.
    async fn statement(
        &self,
        sql: &str,
        params: &SandboxBindings,
        mode: ReadMode,
        requested: &SandboxQueryOptions,
    ) -> Result<SandboxQueryResult> {
        let cap = &self.options;
        let options = &requested.capped_by(cap);
        let operation = self.run(async |reader| {
            if let Err(err) = validate_input(sql, options) {
                return Ok(Err(err));
            }
            let rows = match CappedRows::new(options, &self.work, mode) {
                Ok(rows) => rows,
                Err(err) => return Ok(Err(err)),
            };
            let hint = sql_hint(sql, mode)?;
            let surface = &reader.ready.surface;
            let refresh = !hint.is_empty()
                && (!surface.prepare_hooks.is_empty()
                    || surface.declarations.iter().any(|d| !d.functions.is_empty()));
            if refresh {
                reader.refresh(hint).await?;
            }
            query("PRAGMA query_only = OFF")
                .execute(&reader.conn)
                .await?;
            let result = reader
                .ready
                .execute(&reader.conn, sql, params, options, rows)
                .await?;
            if refresh {
                reader.refresh("").await?;
            }
            Ok(result.and_then(CappedRows::finish))
        });
        // Drop the whole call on interruption so the active lease closes.
        // The session clock and token remain active inside run.
        let cancelled = async {
            match &options.cancellation {
                Some(token) => token.cancelled().await,
                None => pending().await,
            }
        };
        if options.timeout.is_zero() {
            return Err(timeout_error(options.timeout));
        }
        tokio::select! {
            biased;
            () = cancelled => Err(SandboxError::Cancelled.into()),
            () = sleep(options.timeout), if options.timeout < cap.timeout => Err(timeout_error(options.timeout)),
            result = operation => result,
        }
    }
}

impl Reader {
    /// A hook may refresh function state but cannot change the verified views.
    async fn refresh(&mut self, hint: &str) -> Result<()> {
        let before = temp_view_texts(&self.conn).await?;
        let mut tx = self.conn.begin().await?;
        install_hooks(
            &mut tx,
            &self.ready.surface,
            hint,
            Some(self.ready.deadline),
            true,
        )
        .await?;
        tx.rollback().await?;
        verify_snapshot(&self.conn).await?;
        check_views(&self.conn, &before).await?;
        restore_query_only(&self.conn).await
    }
}

#[cfg(test)]
mod tests {
    use std::time::Duration;

    use tokio::time;

    use crate::{
        Error, JournalMode, Musq, QuerySurface, ReadOnlySandbox, SandboxCancellation, SandboxError,
        SandboxQueryOptions, SandboxRejection, WalCheckpointMode, query,
    };

    #[tokio::test]
    async fn session_deadline_and_revocation_release_the_snapshot_before_handle_drop()
    -> anyhow::Result<()> {
        let dir = tempfile::tempdir()?;
        let path = dir.path().join("idle.db");
        let writer = Musq::new()
            .create_if_missing(true)
            .journal_mode(JournalMode::Wal)
            .busy_timeout(Duration::ZERO)
            .open(&path)
            .await?;
        query("CREATE TABLE data(id)").execute(&writer).await?;
        let sandbox = ReadOnlySandbox::from_surface(&path, false, QuerySurface::new());
        for revoke in [true, false] {
            let token = SandboxCancellation::new();
            let opts = SandboxQueryOptions::new().cancellation(token.clone());
            let mut session = sandbox.read_session(&opts).await?;
            query("INSERT INTO data VALUES (1)")
                .execute(&writer)
                .await?;
            assert!(
                writer
                    .wal_checkpoint(Some("main"), WalCheckpointMode::Truncate)
                    .await
                    .is_err()
            );
            if revoke {
                token.cancel();
            } else {
                time::pause();
                time::advance(opts.timeout + Duration::from_secs(1)).await;
            }
            (&mut session.done).await??;
            if !revoke {
                time::resume();
            }
            writer
                .wal_checkpoint(Some("main"), WalCheckpointMode::Truncate)
                .await?;
            let error = session.tables().await.unwrap_err();
            assert!(matches!(
                (revoke, error),
                (true, Error::Sandbox(SandboxError::Cancelled))
                    | (false, Error::Sandbox(SandboxError::Timeout(_)))
            ));
        }
        writer.close().await;
        Ok(())
    }

    #[tokio::test]
    async fn discovery_reuses_verified_view_shapes_and_spelling() -> anyhow::Result<()> {
        let dir = tempfile::tempdir()?;
        let path = dir.path().join("discovery.db");
        let pool = Musq::new().create_if_missing(true).open(&path).await?;
        query("CREATE TABLE items(id INTEGER PRIMARY KEY, name TEXT)")
            .execute(&pool)
            .await?;
        let surface = QuerySurface::new()
            .with_temp_view(
                r#"CREATE TEMP VIEW helper AS SELECT id, name FROM main.items;
                CREATE TEMP VIEW [Ålias "One"] AS SELECT id, name AS label FROM helper;
                CREATE TEMP VIEW [ålias "One"] AS SELECT label FROM [Ålias "One"]"#,
            )
            .with_allowed_views(["åLIAS \"one\"", "ÅLIAS \"one\""])
            .describe_view("ålias \"One\"", "Labels.")
            .unwrap()
            .describe_column("Ålias \"One\"", "Label", "Item name.")
            .unwrap();
        let sandbox = ReadOnlySandbox::from_surface(&path, false, surface);
        let session = sandbox.read_session(&SandboxQueryOptions::new()).await?;
        let stats = || session.run(async |reader| Ok(reader.conn.statement_stats().await));
        let before = stats().await?;
        let tables = session.tables().await?;
        let listed = stats().await?;
        assert_eq!(tables.len(), 2);
        assert_eq!(tables[0].name, "ålias \"One\"");
        assert_eq!(tables[0].column_count, 1);
        assert_eq!(tables[0].description.as_deref(), Some("Labels."));
        assert_eq!(tables[1].name, "Ålias \"One\"");
        assert_eq!(tables[1].column_count, 2);
        assert_eq!(tables[1].description, None);
        let schema = session.schema("ÅLIAS \"One\"").await?;
        assert_eq!(schema.name, tables[1].name);
        assert_eq!(schema.columns[1].name, "label");
        assert_eq!(schema.columns[1].data_type.as_deref(), Some("TEXT"));
        assert_eq!(schema.columns[1].description.as_deref(), Some("Item name."));
        assert!(matches!(
            session.schema("helper").await,
            Err(Error::Sandbox(SandboxError::Rejected(
                SandboxRejection::UnknownRelation
            )))
        ));
        let described = stats().await?;
        assert_eq!(listed.vm_steps, before.vm_steps);
        assert_eq!(described.fullscan_steps, before.fullscan_steps);
        session.close().await?;
        pool.close().await;
        Ok(())
    }
}
