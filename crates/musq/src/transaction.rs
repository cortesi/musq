use std::{
    fmt::{self, Debug, Formatter},
    ops::{Deref, DerefMut},
    result,
    sync::atomic::Ordering,
};

use crate::{Connection, Error, PoolConnection, Result};

/// How SQLite starts a top-level transaction.
///
/// Nested [`Transaction::begin`] calls still create savepoints.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Default)]
pub enum TransactionBehavior {
    /// `BEGIN DEFERRED`. Locks are taken when they are needed.
    Deferred,
    /// `BEGIN IMMEDIATE`. A reserved lock is taken at begin.
    ///
    /// This is the default. Most explicit transactions write, and Immediate
    /// avoids `SQLITE_BUSY_SNAPSHOT` when a second connection commits between
    /// a deferred read and a later write.
    #[default]
    Immediate,
    /// `BEGIN EXCLUSIVE`. An exclusive lock is taken at begin.
    Exclusive,
}

/// SQLite transaction lock state reported by [`sqlite3_txn_state`].
///
/// This is the actual connection state. It does not report savepoint
/// nesting. [`Connection::is_autocommit`] reports whether an explicit
/// transaction is open.
///
/// [`sqlite3_txn_state`]: https://www.sqlite.org/c3ref/txn_state.html
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum TxnState {
    /// No transaction is active (`SQLITE_TXN_NONE`).
    None,
    /// A read transaction is active (`SQLITE_TXN_READ`).
    Read,
    /// A write transaction is active (`SQLITE_TXN_WRITE`).
    Write,
}

/// An in-progress database transaction or savepoint.
///
/// A transaction is a sequence of operations performed as a single logical unit
/// of work. All commands within a transaction are guaranteed to execute on the
/// same database connection.
///
/// A transaction is started by calling [`crate::Pool::begin`] or
/// [`Connection::begin`]. Top-level transactions use
/// [`TransactionBehavior::Immediate`] unless a different default or
/// [`Self::begin_with`] is set. It must be concluded by calling
/// either [`commit()`] or [`rollback()`], both of which consume the
/// transaction.
///
/// If a `Transaction` object is dropped without being explicitly committed or
/// rolled back, it will automatically be rolled back.
///
/// ### Savepoints (Nested Transactions)
///
/// A `Transaction` can also represent a savepoint within a larger transaction.
/// Calling `begin()` on an existing `Transaction` will create a new savepoint.
///
/// [`commit()`]: Self::commit()
/// [`rollback()`]: Self::rollback()
pub struct Transaction<C = PoolConnection>
where
    C: DerefMut<Target = Connection> + Send,
{
    /// Underlying connection for the transaction.
    connection: C,
    /// Whether the transaction is still open.
    open: bool,
}

impl<C> Transaction<C>
where
    C: DerefMut<Target = Connection> + Send,
{
    /// Begin a transaction using the connection's default behavior.
    pub async fn begin(conn: C) -> Result<Self> {
        let behavior = conn.deref().default_transaction_behavior;
        Self::begin_with(conn, behavior).await
    }

    /// Begin a transaction with an explicit start mode.
    ///
    /// Nested calls still create savepoints. `behavior` applies only when this
    /// is the outer transaction.
    pub async fn begin_with(conn: C, behavior: TransactionBehavior) -> Result<Self> {
        conn.deref().worker.begin(behavior).await?;
        Ok(Self {
            connection: conn,
            open: true,
        })
    }

    /// Commits this transaction or savepoint.
    pub async fn commit(mut self) -> Result<()> {
        let res = self.connection.deref().worker.commit().await;
        if res.is_ok() || matches!(res, Err(Error::TransactionAborted)) {
            self.open = false;
        }
        res
    }

    /// Aborts this transaction or savepoint.
    pub async fn rollback(mut self) -> Result<()> {
        let res = self.connection.deref().worker.rollback().await;
        if res.is_ok() || matches!(res, Err(Error::TransactionAborted)) {
            self.open = false;
        }
        res
    }

    /// Run `callback` in this transaction. Commit if it returns `Ok`, and roll
    /// back if it returns `Err`.
    ///
    /// When SQLite has already rolled back the transaction before `rollback`
    /// runs, preserve the callback error instead of replacing it with
    /// [`Error::TransactionAborted`].
    pub(crate) async fn run<F, R, E>(mut self, callback: F) -> result::Result<R, E>
    where
        F: AsyncFnOnce(&mut Self) -> result::Result<R, E>,
        E: From<Error>,
    {
        match callback(&mut self).await {
            Ok(ret) => {
                self.commit().await?;
                Ok(ret)
            }
            Err(err) => match self.rollback().await {
                Ok(()) | Err(Error::TransactionAborted) => Err(err),
                Err(rollback_err) => Err(rollback_err.into()),
            },
        }
    }
}

impl<C> Debug for Transaction<C>
where
    C: DerefMut<Target = Connection> + Debug + Send,
{
    fn fmt(&self, f: &mut Formatter<'_>) -> fmt::Result {
        f.debug_struct("Transaction")
            .field("open", &self.open)
            .field(
                "transaction_depth",
                &self
                    .connection
                    .deref()
                    .worker
                    .shared
                    .transaction_depth
                    .load(Ordering::Acquire),
            )
            .finish()
    }
}

impl<C> Deref for Transaction<C>
where
    C: DerefMut<Target = Connection> + Send,
{
    type Target = Connection;

    fn deref(&self) -> &Self::Target {
        self.connection.deref()
    }
}

impl<C> DerefMut for Transaction<C>
where
    C: DerefMut<Target = Connection> + Send,
{
    fn deref_mut(&mut self) -> &mut Self::Target {
        self.connection.deref_mut()
    }
}

impl<C> Drop for Transaction<C>
where
    C: DerefMut<Target = Connection> + Send,
{
    fn drop(&mut self) {
        if self.open {
            self.connection.deref().worker.start_rollback().ok();
        }
    }
}

/// Build SQL for beginning a transaction or savepoint at `depth`.
pub fn begin_sql(depth: usize, behavior: TransactionBehavior) -> String {
    if depth == 0 {
        match behavior {
            TransactionBehavior::Deferred => "BEGIN DEFERRED".into(),
            TransactionBehavior::Immediate => "BEGIN IMMEDIATE".into(),
            TransactionBehavior::Exclusive => "BEGIN EXCLUSIVE".into(),
        }
    } else {
        format!("SAVEPOINT _musq_savepoint_{depth}")
    }
}

/// Build SQL for committing a transaction or savepoint at `depth`.
pub fn commit_sql(depth: usize) -> String {
    if depth <= 1 {
        "COMMIT".into()
    } else {
        format!("RELEASE SAVEPOINT _musq_savepoint_{}", depth - 1)
    }
}

/// Build SQL for rolling back a transaction or savepoint at `depth`.
pub fn rollback_sql(depth: usize) -> String {
    if depth <= 1 {
        "ROLLBACK".into()
    } else {
        format!(
            "ROLLBACK TO SAVEPOINT _musq_savepoint_{0}; RELEASE SAVEPOINT _musq_savepoint_{0}",
            depth - 1
        )
    }
}

#[cfg(test)]
mod tests {
    use super::{TransactionBehavior, begin_sql, commit_sql, rollback_sql};

    #[test]
    fn begin_sql_uses_behavior_at_depth_zero() {
        assert_eq!(
            begin_sql(0, TransactionBehavior::Deferred),
            "BEGIN DEFERRED"
        );
        assert_eq!(
            begin_sql(0, TransactionBehavior::Immediate),
            "BEGIN IMMEDIATE"
        );
        assert_eq!(
            begin_sql(0, TransactionBehavior::Exclusive),
            "BEGIN EXCLUSIVE"
        );
    }

    #[test]
    fn nested_sql_uses_savepoints() {
        assert_eq!(
            begin_sql(1, TransactionBehavior::Immediate),
            "SAVEPOINT _musq_savepoint_1"
        );
        assert_eq!(commit_sql(1), "COMMIT");
        assert_eq!(commit_sql(2), "RELEASE SAVEPOINT _musq_savepoint_1");
        assert_eq!(rollback_sql(1), "ROLLBACK");
        assert_eq!(
            rollback_sql(2),
            "ROLLBACK TO SAVEPOINT _musq_savepoint_1; RELEASE SAVEPOINT _musq_savepoint_1"
        );
    }
}
