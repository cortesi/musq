//! Lazy single-threaded FIFO writer owning one dedicated SQLite connection.

use std::{
    any::Any,
    future::Future,
    mem,
    ops::AsyncFnOnce,
    panic::{self, AssertUnwindSafe},
    pin::Pin,
    result,
    sync::Mutex,
    task::{Context, Poll},
    thread,
};

use tokio::{
    runtime::Builder,
    sync::{mpsc, oneshot},
    task::LocalSet,
};

use super::archive::set_delete_journal_mode;
use crate::{
    ActionCode, AuthResult, Connection, Error, Musq, Result, Transaction, TransactionBehavior,
    query, query_scalar,
};

/// Future wrapper that catches panics from polling a pinned future without
/// requiring `futures-util/std`.
struct CatchUnwind<F> {
    /// Pinned future polled inside `panic::catch_unwind`.
    future: Pin<Box<F>>,
}

impl<F: Future> Future for CatchUnwind<F> {
    type Output = result::Result<F::Output, Box<dyn Any + Send + 'static>>;

    fn poll(mut self: Pin<&mut Self>, cx: &mut Context<'_>) -> Poll<Self::Output> {
        match panic::catch_unwind(AssertUnwindSafe(|| self.future.as_mut().poll(cx))) {
            Ok(Poll::Pending) => Poll::Pending,
            Ok(Poll::Ready(value)) => Poll::Ready(Ok(value)),
            Err(payload) => Poll::Ready(Err(payload)),
        }
    }
}

/// Outcome returned from a serialized writer job.
enum JobOutcome<R, E> {
    /// Transaction completed with an `Ok` or `Err` result.
    Result(result::Result<R, E>),
    /// Transaction callback panicked; resumed on the caller task.
    Panicked(Box<dyn Any + Send + 'static>),
}

/// Type-erased unit of work executed sequentially on the writer connection.
trait WriterJob: Send {
    /// Execute this job on the dedicated write connection.
    fn run<'a>(self: Box<Self>, conn: &'a mut Connection)
    -> Pin<Box<dyn Future<Output = ()> + 'a>>;

    /// Fail this job before execution (for example, if opening the dedicated
    /// write connection failed).
    fn fail(self: Box<Self>, err: Error);
}

/// How the commit of a writer job reaches the disk.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum Commit {
    /// The `synchronous` setting of the connection decides. In WAL mode with
    /// `synchronous = NORMAL`, the commit reaches the disk at a later
    /// checkpoint.
    Settled,
    /// The commit syncs the write-ahead log: the job runs with
    /// `synchronous = FULL`, and the connection then takes its own setting
    /// back.
    Durable,
}

/// The SQLite `synchronous` level of `FULL`.
const SYNCHRONOUS_FULL: i64 = 2;

/// Concrete transaction job submitted to the writer thread.
struct TxJob<F, R, E> {
    /// Caller-provided async transaction callback.
    work: F,
    /// How the commit reaches the disk.
    commit: Commit,
    /// Completion channel back to the awaiting caller.
    reply: oneshot::Sender<JobOutcome<R, E>>,
}

/// Raises the `synchronous` level of `conn` to `FULL` outside a
/// transaction, where SQLite allows the change, and returns the level to take
/// back, or `None` when the level is `FULL` or above already.
async fn raise_to_full(conn: &mut Connection) -> Result<Option<i64>> {
    let level: i64 = query_scalar("PRAGMA synchronous")
        .fetch_one(&mut *conn)
        .await?;
    if level >= SYNCHRONOUS_FULL {
        return Ok(None);
    }
    query("PRAGMA synchronous = FULL")
        .execute(&mut *conn)
        .await?;
    Ok(Some(level))
}

impl<F, R, E> WriterJob for TxJob<F, R, E>
where
    F: AsyncFnOnce(&mut Transaction<&mut Connection>) -> result::Result<R, E> + Send + 'static,
    R: Send + 'static,
    E: From<Error> + Send + 'static,
{
    fn run<'a>(
        self: Box<Self>,
        conn: &'a mut Connection,
    ) -> Pin<Box<dyn Future<Output = ()> + 'a>> {
        Box::pin(async move {
            let Self {
                work,
                commit,
                reply,
            } = *self;
            let restore = match commit {
                Commit::Settled => None,
                Commit::Durable => match raise_to_full(conn).await {
                    Ok(restore) => restore,
                    Err(err) => {
                        reply.send(JobOutcome::Result(Err(E::from(err)))).ok();
                        return;
                    }
                },
            };
            let outcome = run_in_tx(conn, work).await;
            // A failed restore leaves the connection at `FULL`: each later
            // commit is durable too, and slower.
            if let Some(level) = restore
                && let Err(error) = query(&format!("PRAGMA synchronous = {level}"))
                    .execute(&mut *conn)
                    .await
            {
                tracing::warn!(
                    %error,
                    level,
                    "failed to restore the synchronous level after a durable commit"
                );
            }
            reply.send(outcome).ok();
        })
    }

    fn fail(self: Box<Self>, err: Error) {
        self.reply.send(JobOutcome::Result(Err(E::from(err)))).ok();
    }
}

/// Check connection-local settings outside a transaction.
async fn verify_writer_settings(
    conn: &mut Connection,
    require_recursive_triggers: bool,
) -> Result<()> {
    let foreign_keys: i64 = query_scalar("PRAGMA foreign_keys")
        .fetch_one(&mut *conn)
        .await?;
    if foreign_keys != 1 {
        return Err(Error::Configuration(
            "writer requires foreign_keys = ON".to_owned(),
        ));
    }
    if require_recursive_triggers {
        let recursive_triggers: i64 = query_scalar("PRAGMA recursive_triggers")
            .fetch_one(&mut *conn)
            .await?;
        if recursive_triggers != 1 {
            return Err(Error::Configuration(
                "writer requires recursive_triggers = ON".to_owned(),
            ));
        }
    }
    Ok(())
}

/// Runs `work` in a `BEGIN IMMEDIATE` transaction on `conn`: commits on `Ok`,
/// and rolls back on `Err` or a panic.
async fn run_in_tx<F, R, E>(conn: &mut Connection, work: F) -> JobOutcome<R, E>
where
    F: AsyncFnOnce(&mut Transaction<&mut Connection>) -> result::Result<R, E>,
    E: From<Error>,
{
    let mut tx = match conn.begin_with(TransactionBehavior::Immediate).await {
        Ok(tx) => tx,
        Err(err) => return JobOutcome::Result(Err(E::from(err))),
    };

    let outcome = match panic::catch_unwind(AssertUnwindSafe(|| Box::pin((work)(&mut tx)))) {
        Ok(future) => CatchUnwind { future }.await,
        Err(payload) => Err(payload),
    };
    match outcome {
        Ok(Ok(value)) => match tx.commit().await {
            Ok(()) => JobOutcome::Result(Ok(value)),
            Err(err) => JobOutcome::Result(Err(E::from(err))),
        },
        Ok(Err(err)) => {
            tx.rollback().await.ok();
            JobOutcome::Result(Err(err))
        }
        Err(payload) => {
            tx.rollback().await.ok();
            JobOutcome::Panicked(payload)
        }
    }
}

/// Journal mode to leave on disk when the writer closes.
#[derive(Clone, Copy, Debug)]
pub(super) enum ShutdownMode {
    /// Keep the current journal mode.
    PreserveJournal,
    /// Switch to DELETE journal mode before closing.
    Standalone,
}

impl ShutdownMode {
    /// Report whether shutdown requires an open writer connection.
    fn unavailable(self) -> Result<()> {
        match self {
            Self::PreserveJournal => Ok(()),
            Self::Standalone => Err(Error::PoolClosed),
        }
    }

    /// Close the connection even when the journal mode change fails.
    async fn close(self, conn: Connection) -> Result<()> {
        let standalone = match self {
            Self::PreserveJournal => Ok(()),
            Self::Standalone => set_delete_journal_mode(&conn).await,
        };
        let closed = conn.close().await;
        standalone.and(closed)
    }
}

/// Message sent to the dedicated writer thread.
enum WriterMessage {
    /// Execute a write transaction job in FIFO order.
    Job(Box<dyn WriterJob>),
    /// Drain prior jobs, close the write connection, and exit the thread.
    Shutdown(ShutdownMode, oneshot::Sender<Result<()>>),
}

/// Running writer thread handle.
#[derive(Debug)]
struct RunningWriter {
    /// Unbounded FIFO command channel to the writer loop.
    tx: mpsc::UnboundedSender<WriterMessage>,
}

impl RunningWriter {
    /// Spawn the dedicated single-threaded runtime and writer loop.
    fn start(
        write_options: Musq,
        thread_name: String,
        require_recursive_triggers: bool,
    ) -> Result<Self> {
        let runtime = Builder::new_current_thread().enable_all().build()?;
        let (tx, mut rx) = mpsc::unbounded_channel::<WriterMessage>();

        thread::Builder::new().name(thread_name).spawn(move || {
            let local = LocalSet::new();
            local.block_on(&runtime, async move {
                let mut write_conn: Option<Connection> = None;
                while let Some(message) = rx.recv().await {
                    match message {
                        WriterMessage::Job(job) => {
                            let conn = match &mut write_conn {
                                Some(conn) => conn,
                                None => match Connection::connect_with(&write_options).await {
                                    Ok(conn) => write_conn.insert(conn),
                                    Err(err) => {
                                        job.fail(err);
                                        continue;
                                    }
                                },
                            };
                            if let Err(err) =
                                verify_writer_settings(conn, require_recursive_triggers).await
                            {
                                job.fail(err);
                                write_conn = None;
                                continue;
                            }
                            if require_recursive_triggers
                                && let Err(err) = conn
                                    .set_authorizer(|action, name, value, _, _| {
                                        if action == ActionCode::Pragma
                                            && value.is_some()
                                            && name.is_some_and(|name| {
                                                name.eq_ignore_ascii_case("recursive_triggers")
                                                    || name.eq_ignore_ascii_case("foreign_keys")
                                            })
                                        {
                                            AuthResult::Deny
                                        } else {
                                            AuthResult::Ok
                                        }
                                    })
                                    .await
                            {
                                job.fail(err);
                                write_conn = None;
                                continue;
                            }
                            job.run(conn).await;
                            if require_recursive_triggers && conn.clear_authorizer().await.is_err()
                            {
                                write_conn = None;
                            }
                        }
                        WriterMessage::Shutdown(mode, reply) => {
                            let res = match write_conn.take() {
                                Some(conn) => mode.close(conn).await,
                                None => mode.unavailable(),
                            };
                            reply.send(res).ok();
                            return;
                        }
                    }
                }
                if let Some(conn) = write_conn.take() {
                    conn.close().await.ok();
                }
            });
        })?;

        Ok(Self { tx })
    }

    /// Gracefully drain queued writes and close the dedicated connection.
    async fn shutdown(self, mode: ShutdownMode) -> Result<()> {
        let (reply_tx, reply_rx) = oneshot::channel();
        if self
            .tx
            .send(WriterMessage::Shutdown(mode, reply_tx))
            .is_err()
        {
            return mode.unavailable();
        }
        reply_rx.await.map_err(|_| Error::WorkerCrashed)?
    }
}

/// Lifecycle state of the lazy writer slot.
#[derive(Debug)]
enum WriterSlot {
    /// Writer has not started yet.
    Idle,
    /// Writer thread is running and accepting jobs.
    Running(RunningWriter),
    /// Database has been closed; reject all subsequent writes.
    Closed,
}

/// Lazy single-threaded FIFO writer shared by clones of a [`crate::Database`].
///
/// The writer thread and its dedicated SQLite connection start on the first
/// write call. Closing before any write avoids spawning the thread at all.
#[derive(Debug)]
pub struct LazyWriter {
    /// Connection options used when opening the dedicated write connection.
    write_options: Musq,
    /// Require recursive triggers before each transaction.
    require_recursive_triggers: bool,
    /// Thread name for the dedicated writer runtime.
    thread_name: String,
    /// State machine protecting lazy startup and shutdown.
    slot: Mutex<WriterSlot>,
}

impl LazyWriter {
    /// Create an idle lazy writer configured with `write_options`.
    pub(crate) fn new(
        write_options: Musq,
        thread_name: String,
        require_recursive_triggers: bool,
    ) -> Self {
        Self {
            write_options,
            require_recursive_triggers,
            thread_name,
            slot: Mutex::new(WriterSlot::Idle),
        }
    }

    /// Run `callback` inside a serialized `BEGIN IMMEDIATE` transaction on the
    /// dedicated write connection, with a commit of the durability `commit`.
    pub(crate) async fn run_tx<F, R, E>(&self, commit: Commit, callback: F) -> result::Result<R, E>
    where
        F: AsyncFnOnce(&mut Transaction<&mut Connection>) -> result::Result<R, E> + Send + 'static,
        R: Send + 'static,
        E: From<Error> + Send + 'static,
    {
        let sender = self.sender()?;
        let (reply_tx, reply_rx) = oneshot::channel();
        let job = Box::new(TxJob {
            work: callback,
            commit,
            reply: reply_tx,
        });
        sender
            .send(WriterMessage::Job(job))
            .map_err(|_| Error::PoolClosed)?;

        match reply_rx.await.map_err(|_| Error::WorkerCrashed)? {
            JobOutcome::Result(res) => res,
            JobOutcome::Panicked(payload) => panic::resume_unwind(payload),
        }
    }

    /// Return whether the database uses a read-only pool beside this writer.
    pub(super) const fn requires_recursive_triggers(&self) -> bool {
        self.require_recursive_triggers
    }

    /// Shut down the writer if started and mark the slot closed.
    pub(super) async fn close(&self, mode: ShutdownMode) -> Result<()> {
        let running = {
            let mut slot = self.slot.lock()?;
            let prev = mem::replace(&mut *slot, WriterSlot::Closed);
            match prev {
                WriterSlot::Running(running) => Some(running),
                WriterSlot::Idle | WriterSlot::Closed => None,
            }
        };
        match running {
            Some(writer) => writer.shutdown(mode).await,
            None => mode.unavailable(),
        }
    }

    /// Return a cloned sender for the running writer, starting it lazily on
    /// first use.
    fn sender(&self) -> Result<mpsc::UnboundedSender<WriterMessage>> {
        let mut slot = self.slot.lock()?;
        match &*slot {
            WriterSlot::Running(running) => Ok(running.tx.clone()),
            WriterSlot::Closed => Err(Error::PoolClosed),
            WriterSlot::Idle => {
                let running = RunningWriter::start(
                    self.write_options.clone(),
                    self.thread_name.clone(),
                    self.require_recursive_triggers,
                )?;
                let tx = running.tx.clone();
                *slot = WriterSlot::Running(running);
                Ok(tx)
            }
        }
    }
}

impl Drop for LazyWriter {
    fn drop(&mut self) {
        if let Ok(mut slot) = self.slot.lock() {
            let prev = mem::replace(&mut *slot, WriterSlot::Closed);
            if let WriterSlot::Running(running) = prev {
                let (reply_tx, _reply_rx) = oneshot::channel();
                running
                    .tx
                    .send(WriterMessage::Shutdown(
                        ShutdownMode::PreserveJournal,
                        reply_tx,
                    ))
                    .ok();
            }
        }
    }
}
