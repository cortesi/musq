use std::ops::AddAssign;

/// Summary information returned after executing a query.
#[derive(Debug, Default)]
pub struct QueryResult {
    /// Work across all statements in this query.
    pub stats: StatementStats,
    /// Number of rows affected by the query.
    pub(super) changes: u64,
    /// Last inserted row ID reported by SQLite.
    pub(super) last_insert_rowid: i64,
}

impl QueryResult {
    /// Return the number of rows affected by the query.
    pub fn rows_affected(&self) -> u64 {
        self.changes
    }

    /// Return the last inserted row ID, if available.
    pub fn last_insert_rowid(&self) -> i64 {
        self.last_insert_rowid
    }
}

/// Work from SQLite statement counters. These diagnostics contain no SQL or
/// bound values. They are estimates, not a replacement for a work budget.
#[derive(Clone, Copy, Debug, Default, PartialEq, Eq)]
pub struct StatementStats {
    /// Virtual machine instructions executed.
    pub vm_steps: u64,
    /// Forward steps during full table scans.
    pub fullscan_steps: u64,
    /// Sort operations.
    pub sorts: u64,
    /// Rows inserted into automatic indexes.
    pub autoindex_rows: u64,
    /// Automatic recompilations of prepared statements.
    pub reprepares: u64,
    /// Largest estimated statement memory at the end of an execution, in bytes.
    pub memory_bytes: u64,
}

impl AddAssign for StatementStats {
    fn add_assign(&mut self, other: Self) {
        self.vm_steps += other.vm_steps;
        self.fullscan_steps += other.fullscan_steps;
        self.sorts += other.sorts;
        self.autoindex_rows += other.autoindex_rows;
        self.reprepares += other.reprepares;
        self.memory_bytes = self.memory_bytes.max(other.memory_bytes);
    }
}
