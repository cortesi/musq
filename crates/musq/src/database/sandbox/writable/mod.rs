//! One independently authorized SQLite writer, including transactional reads.

mod statement;

use std::{future::pending, path::PathBuf, sync::Arc, time::Duration};

use tokio::{
    sync::{Mutex, oneshot},
    task::JoinHandle,
    time::sleep_until,
};

use super::{
    Connection, Error, FileIdentity, Musq, PinnedFile, QueryDeadline, ReadMode, Result,
    SandboxBindings, SandboxCancellation, SandboxError, SandboxLimits, SandboxQueryOptions,
    SandboxQueryResult, SandboxRejection, SandboxRow, SandboxStage, SandboxWork, SurfaceInventory,
    TransactionBehavior, WorkerSession, redact_sqlite, rejected, timeout_error,
};

/// Run one synchronous commit under the host's revocation lock.
type Authorize = dyn Fn(&mut dyn FnMut() -> Result<()>) -> Result<()> + Send + Sync;

/// State shared by each worker command and the task responsible for shutdown.
struct Access {
    /// Canonical database identity captured by the host.
    pinned: PinnedFile,
    /// Serialize the final identity check and commit with host revocation.
    authorize: Box<Authorize>,
    /// Session-wide work, deadline and cancellation.
    work: SandboxWork,
    /// Abandonment of a single active call closes the session.
    abandoned: SandboxCancellation,
}

/// Only the worker can change a transaction. It returns the new state with
/// each result. An aborted callback cannot resume in autocommit mode.
#[derive(Clone, Copy, PartialEq, Eq)]
enum Phase {
    /// Each write has its own transaction.
    Idle,
    /// The host started a transaction.
    Active,
    /// A statement failed. A rollback must acknowledge the failure.
    Aborted,
}

/// A live connection accepts only one command at a time.
struct Writer {
    /// Sole connection, including for discovery and reads.
    conn: Connection,
    /// State returned by the last completed worker command.
    phase: Phase,
}

/// A dedicated SQLite connection for bounded reads and writes on one
/// independently authorized ordinary database. The host checks permission
/// before each call and supplies a synchronous gate around each commit.
///
/// The session mutex comes before the host gate. Do not enter the session
/// or wait for it while holding that gate. Cancellation, expiry, dropping
/// the writer or dropping an active call signals the shutdown task. It
/// takes the connection after any active command and closes it, rolling
/// back an unfinished transaction. Call [Self::close] to wait for shutdown.
pub struct WritableSandbox {
    /// None after the shutdown task takes the connection.
    state: Arc<Mutex<Option<Writer>>>,
    /// Opening settings cap each request.
    options: SandboxQueryOptions,
    /// Shared worker policy.
    access: Arc<Access>,
    /// Dropping the sender requests shutdown.
    owner: oneshot::Sender<()>,
    /// Wait for the worker to relinquish the database.
    done: JoinHandle<Result<()>>,
}

impl WritableSandbox {
    /// Open an existing, exclusively named regular file. To create a database,
    /// the host first creates an empty file exclusively and captures its
    /// identity. The parent directories must be under trusted control. Unix
    /// file identities remain stable across writes. Other targets fail closed.
    ///
    /// The host must check the grant before opening and before each call.
    /// On the worker thread, `authorize` must call its argument exactly once
    /// under the host's grant lock and return its result, or refuse with
    /// [SandboxError::Revoked] without calling it. This applies to each
    /// individual write and to [Self::commit]. Signal revocation through the
    /// opening cancellation token to close an idle writer too.
    ///
    /// The opening timeout and work budget span the session, including idle
    /// time. Per-call options can tighten the time, result and statement
    /// limits. Cancellation or timeout ends the session.
    pub async fn open(
        path: impl Into<PathBuf>,
        identity: FileIdentity,
        options: &SandboxQueryOptions,
        authorize: impl Fn(&mut dyn FnMut() -> Result<()>) -> Result<()> + Send + Sync + 'static,
    ) -> Result<Self> {
        let work = SandboxWork::new(options);
        let path = path.into();
        let (conn, pinned) = work
            .run(async {
                let pinned = PinnedFile::with_identity(&path, identity, false)?;
                if pinned.canonical_path() != path {
                    return Err(SandboxError::TargetChanged.into());
                }
                pinned.verify_writer()?;
                let mut settings = Musq::new()
                    .filename(&path)
                    .create_if_missing(false)
                    .nofollow(true)
                    .sandbox_limits(SandboxLimits::ordinary_file())
                    .sandbox_work(&work)
                    .statement_timeout(options.timeout)
                    .busy_timeout(work.remaining().min(Duration::from_millis(250)))
                    .pragma("cache_size", &options.cache_size_kib.to_string())
                    .pragma("mmap_size", "0");
                settings.pinned_file = Some(pinned.clone());
                let conn = Connection::connect_with(&settings).await?;
                conn.worker.restrict_modules(Vec::new()).await?;
                pinned.verify_writer()?;
                Ok((conn, pinned))
            })
            .await
            .map_err(|e| redact_sqlite(e, SandboxStage::Open, None))?;
        let access = Arc::new(Access {
            pinned,
            authorize: Box::new(authorize),
            work,
            abandoned: SandboxCancellation::new(),
        });
        let state = Arc::new(Mutex::new(Some(Writer {
            conn,
            phase: Phase::Idle,
        })));
        let (owner, dropped) = oneshot::channel();
        let done = tokio::spawn(shutdown(Arc::clone(&state), Arc::clone(&access), dropped));
        Ok(Self {
            state,
            options: options.clone(),
            access,
            owner,
            done,
        })
    }

    /// Release the connection, including any incomplete transaction.
    pub async fn close(self) -> Result<()> {
        drop(self.owner);
        self.done.await.map_err(|_| Error::WorkerCrashed)?
    }

    /// Start one explicit transaction. Any subsequent operation that returns
    /// an error rolls back the entire transaction, including a nested begin
    /// or a failed read. Acknowledge the failure with [Self::rollback] before
    /// reusing the writer. Cancellation and timeout close it instead.
    pub async fn begin(&self, options: &SandboxQueryOptions) -> Result<()> {
        self.run(options, |_, session, phase| {
            if *phase != Phase::Idle {
                return Err(rejected(SandboxRejection::Transaction));
            }
            session.begin_sync(TransactionBehavior::Immediate)?;
            *phase = Phase::Active;
            Ok(())
        })
        .await
    }

    /// Commit the explicit transaction under the host gate.
    pub async fn commit(&self, options: &SandboxQueryOptions) -> Result<()> {
        self.run(options, |call, session, phase| {
            if *phase != Phase::Active {
                return Err(rejected(SandboxRejection::Transaction));
            }
            call.commit(session)?;
            *phase = Phase::Idle;
            Ok(())
        })
        .await
    }

    /// Roll back an explicit transaction, or clear an aborted transaction
    /// after its failing statement already rolled back the changes.
    pub async fn rollback(&self) -> Result<()> {
        self.run(&self.options, |_, session, phase| {
            match phase {
                Phase::Idle => return Err(rejected(SandboxRejection::Transaction)),
                Phase::Active => session.rollback_sync()?,
                Phase::Aborted => {}
            }
            *phase = Phase::Idle;
            Ok(())
        })
        .await
    }

    /// Execute one bound modification or schema statement without a result
    /// set. Schema authority includes creating and dropping triggers. As
    /// long as a trigger exists, SQLite executes its actions under the same
    /// restrictions as caller statements. Return the directly affected row
    /// count, or zero for DDL.
    pub async fn execute(
        &self,
        sql: &str,
        params: &SandboxBindings,
        options: &SandboxQueryOptions,
    ) -> Result<u64> {
        let sql = sql.to_owned();
        let params = params.clone();
        self.run(options, move |call, session, phase| {
            call.statement(session, *phase, true, |session| {
                statement::execute(session, call, &sql, &params)
            })
        })
        .await
    }

    /// Read ordinary table metadata and available functions on one snapshot.
    /// Include this transaction's uncommitted changes.
    pub async fn inventory(&self, options: &SandboxQueryOptions) -> Result<SurfaceInventory> {
        self.run(options, |call, session, phase| {
            call.statement(session, *phase, false, |session| {
                statement::inventory(session, &call.options)
            })
        })
        .await
    }

    /// Read one bounded result, including changes in this transaction.
    pub async fn query(
        &self,
        sql: &str,
        params: &SandboxBindings,
        options: &SandboxQueryOptions,
    ) -> Result<SandboxQueryResult> {
        self.read(sql, params, options, ReadMode::Query).await
    }

    /// Read at most one row. Reject a second row.
    pub async fn query_one(
        &self,
        sql: &str,
        params: &SandboxBindings,
        options: &SandboxQueryOptions,
    ) -> Result<Option<SandboxRow>> {
        let mut result = self.read(sql, params, options, ReadMode::One).await?;
        Ok(result.rows.pop().map(|values| SandboxRow {
            columns: result.columns,
            values,
        }))
    }

    /// Explain one read with the same restrictions and redacted plan as
    /// the read-only sandbox.
    pub async fn explain(
        &self,
        sql: &str,
        params: &SandboxBindings,
        options: &SandboxQueryOptions,
    ) -> Result<SandboxQueryResult> {
        self.read(sql, params, options, ReadMode::Explain).await
    }

    /// Keep all row and shape validation inside the statement boundary.
    async fn read(
        &self,
        sql: &str,
        params: &SandboxBindings,
        options: &SandboxQueryOptions,
        mode: ReadMode,
    ) -> Result<SandboxQueryResult> {
        let sql = sql.to_owned();
        let params = params.clone();
        self.run(options, move |call, session, phase| {
            call.statement(session, *phase, false, |session| {
                statement::read(session, call, &sql, &params, mode)
            })
        })
        .await
    }

    /// Deliver a completed commit even if cancellation races the worker's
    /// reply. An abandoned future instead signals independent cleanup.
    async fn run<T: Send + 'static>(
        &self,
        requested: &SandboxQueryOptions,
        operation: impl FnOnce(&Call, &mut WorkerSession, &mut Phase) -> Result<T> + Send + 'static,
    ) -> Result<T> {
        let options = requested.capped_by(&self.options);
        let deadline = QueryDeadline::start(options.timeout);
        let mut state = self.state.lock().await;
        self.access.work.check()?;
        let writer = state.as_mut().ok_or(SandboxError::Cancelled)?;
        let mut guard = Active(Some(&self.access));
        let mut phase = writer.phase;
        let call = Call {
            access: Arc::clone(&self.access),
            deadline,
            options,
        };
        let task = writer.conn.worker.batch(move |session| {
            let result = call
                .check()
                .and_then(|()| operation(&call, session, &mut phase));
            let result = result.map_err(|error| {
                // This also ends a transaction that SQLite rolled back, so that
                // the next operation can begin one.
                if !matches!(
                    session.rollback_sync(),
                    Ok(()) | Err(Error::TransactionAborted)
                ) {
                    call.access.abandoned.cancel();
                }
                if phase == Phase::Active {
                    phase = Phase::Aborted;
                }
                call.access
                    .work
                    .check()
                    .err()
                    .unwrap_or_else(|| redact_sqlite(error, SandboxStage::Execute, None))
            });
            Ok((phase, result))
        });
        tokio::pin!(task);
        let (phase, result) = tokio::select! {
            biased;
            result = &mut task => result?,
            reason = interrupted(requested, deadline) => {
                self.access.abort();
                let (phase, result) = task.await?;
                (phase, result.map_err(|_| reason))
            }
        };
        writer.phase = phase;
        guard.0 = None;
        if self.access.work.check().is_err()
            || matches!(
                result,
                Err(Error::Sandbox(
                    SandboxError::Cancelled | SandboxError::Timeout(_)
                ))
            )
        {
            self.access.abort();
        }
        result
    }
}

/// A dropped waiter cannot leave a queue of unobserved writes.
struct Active<'a>(Option<&'a Access>);

impl Drop for Active<'_> {
    fn drop(&mut self) {
        if let Some(access) = self.0 {
            access.abort();
        }
    }
}

impl Access {
    /// Interrupt both active SQLite work and the owner waiting between calls.
    fn abort(&self) {
        self.work.interrupt();
        self.abandoned.cancel();
    }
}

/// The bound command cannot commit after its deadline or a cancellation.
struct Call {
    /// Session-wide authority and budget.
    access: Arc<Access>,
    /// Per-call statement and result limits.
    options: SandboxQueryOptions,
    /// Deadline starting before the queue wait.
    deadline: QueryDeadline,
}

impl Call {
    /// Check again on the actual worker, including after any lock wait.
    fn check(&self) -> Result<()> {
        if self
            .options
            .cancellation
            .as_ref()
            .is_some_and(SandboxCancellation::is_cancelled)
            || self.access.abandoned.is_cancelled()
        {
            return Err(SandboxError::Cancelled.into());
        }
        self.deadline.check()?;
        self.access.work.check()?;
        self.access.pinned.verify_writer()
    }

    /// Start a transaction for one standalone statement. Errors return to
    /// the common rollback path before the next operation can start.
    fn statement<T>(
        &self,
        session: &mut WorkerSession,
        phase: Phase,
        write: bool,
        run: impl FnOnce(&mut WorkerSession) -> Result<T>,
    ) -> Result<T> {
        if phase == Phase::Aborted {
            return Err(Error::TransactionAborted);
        }
        if phase == Phase::Idle {
            session.begin_sync(if write {
                TransactionBehavior::Immediate
            } else {
                TransactionBehavior::Deferred
            })?;
        }
        let result = run(session)?;
        self.check()?;
        if session.is_autocommit_sync() {
            return Err(Error::TransactionAborted);
        }
        if phase == Phase::Idle {
            if write {
                self.commit(session)?;
            } else {
                session.rollback_sync()?;
            }
        }
        Ok(result)
    }

    /// A host cannot accidentally turn a skipped commit into success.
    fn commit(&self, session: &mut WorkerSession) -> Result<()> {
        let mut committed = false;
        let gate = (self.access.authorize)(&mut || {
            if committed || session.is_autocommit_sync() {
                return Err(rejected(SandboxRejection::Transaction));
            }
            self.check()?;
            session.commit_sync()?;
            committed = true;
            Ok(())
        });
        if committed {
            Ok(())
        } else {
            gate.and(Err(SandboxError::Revoked.into()))
        }
    }
}

/// Return the first per-call interruption. The session owner monitors
/// the opening token separately, even between statements.
async fn interrupted(options: &SandboxQueryOptions, deadline: QueryDeadline) -> Error {
    let cancelled = async {
        match &options.cancellation {
            Some(token) => token.cancelled().await,
            None => pending().await,
        }
    };
    let expired = async {
        match deadline.at {
            Some(at) => sleep_until(at.into()).await,
            None => pending().await,
        }
    };
    tokio::select! {
        () = cancelled => SandboxError::Cancelled.into(),
        () = expired => timeout_error(deadline.timeout),
    }
}

/// Await expiry, cancellation or drop, then join the SQLite worker.
async fn shutdown(
    state: Arc<Mutex<Option<Writer>>>,
    access: Arc<Access>,
    dropped: oneshot::Receiver<()>,
) -> Result<()> {
    let _stop = access
        .work
        .run(async {
            tokio::select! {
                _ = dropped => (),
                () = access.abandoned.cancelled() => (),
            }
            Ok(())
        })
        .await;
    let writer = state.lock().await.take();
    if let Some(writer) = writer {
        writer
            .conn
            .close()
            .await
            .map_err(|err| redact_sqlite(err, SandboxStage::Execute, None))?;
    }
    Ok(())
}
