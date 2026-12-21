//! Inspect each SQLite row on the worker before allocating the result.

use std::{
    mem::size_of,
    slice, str,
    sync::Arc,
    time::{Duration, Instant},
};

use bytes::Bytes;
use libsqlite3_sys::{SQLITE_BLOB, SQLITE_FLOAT, SQLITE_INTEGER, SQLITE_NULL, SQLITE_TEXT};

use crate::{
    DecodeError, Error, Result, SandboxBindings, SandboxError, SandboxQueryOptions,
    SandboxQueryResult, SandboxWork, SqliteDataType, StatementStats, Text, Value, WorkReservation,
    WorkResource,
    sqlite::{
        ColumnDecl,
        statement::{PreparedStatement, StatementHandle},
    },
};

/// Why a successful query stopped.
///
/// Row and encoded byte caps can return a prefix. Metadata or a first row
/// that exceeds the byte cap causes [`SandboxError::OutputTooLarge`].
/// Exhausting a work limit, including native memory, causes
/// [`SandboxError::Work`] and discards all rows, even if earlier rows fit.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum QueryCompletion {
    /// All rows were returned, including when SQL itself specified a LIMIT.
    Complete,
    /// At least one more row existed beyond the row cap.
    RowLimit,
    /// At least one more row existed beyond the estimated byte cap.
    ByteLimit,
}

/// Effective result and time limits of one operation, including all fleet
/// inputs.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub struct QueryLimits {
    /// Maximum number of rows.
    pub max_rows: usize,
    /// Maximum estimated result bytes.
    pub max_bytes: usize,
    /// Elapsed-time budget.
    pub timeout: Duration,
}

/// One complete row returned by [`crate::ReadOnlySandbox::query_one`].
#[derive(Debug, Clone)]
pub struct SandboxRow {
    /// Column names in statement order.
    pub columns: Vec<String>,
    /// Values in column order, including SQL NULL.
    pub values: Vec<Value>,
}

/// A result violates a required row or column shape.
#[derive(Debug, Clone, Copy, PartialEq, Eq, thiserror::Error)]
#[non_exhaustive]
pub enum CardinalityError {
    /// The second row was stepped but not copied.
    #[error("expected at most one row")]
    TooManyRows,
    /// The caller requested a scalar.
    #[error("expected one column, got {actual}")]
    ColumnCount {
        /// Actual column count.
        actual: usize,
    },
    /// Two columns would use the same object key.
    #[error("duplicate result column name")]
    DuplicateName,
    /// Two fleet inputs produced different column lists.
    #[error("incompatible result columns")]
    IncompatibleColumns,
}

/// Borrowed SQLite data valid only during the cost callback.
#[derive(Clone, Copy)]
pub enum BorrowedValue<'a> {
    /// SQL NULL.
    Null,
    /// Signed 64-bit integer.
    Integer(i64),
    /// Floating-point number.
    Double(f64),
    /// UTF-8 text.
    Text(&'a str),
    /// Raw binary data.
    Blob(&'a [u8]),
}

/// One contribution to a bounded result. See [`SandboxQueryOptions::cost`].
#[derive(Clone, Copy)]
pub enum QueryPart<'a> {
    /// Fixed result fields, including completion metadata.
    Envelope,
    /// One entry in the column list.
    Column(&'a str),
    /// One row's framing and separator.
    Row,
    /// One cell, including any object key and field separator.
    Cell {
        /// Output name, including `source_file` in a fleet.
        name: &'a str,
        /// Uncopied SQLite value.
        value: BorrowedValue<'a>,
    },
}

/// Conservative bytes for compact, untagged JSON array rows with hex blobs.
/// The envelope reserves 256 bytes for metadata. For tagged JSON values
/// use `musq::json::query_cost` with the `json` feature.
#[must_use]
pub fn json_query_cost(part: QueryPart<'_>) -> Option<usize> {
    match part {
        QueryPart::Envelope => Some(256),
        QueryPart::Column(name) => quoted(name)?.checked_add(1),
        QueryPart::Row => Some(3),
        QueryPart::Cell { value, .. } => match value {
            BorrowedValue::Null => Some(5),
            BorrowedValue::Integer(_) => Some(21),
            BorrowedValue::Double(_) => Some(26),
            BorrowedValue::Text(text) => quoted(text)?.checked_add(1),
            BorrowedValue::Blob(blob) => blob.len().checked_mul(2)?.checked_add(3),
        },
    }
}

/// Include delimiters and JSON escape sequences.
fn quoted(text: &str) -> Option<usize> {
    text.bytes().try_fold(2usize, |total, byte| {
        total.checked_add(match byte {
            0..=31 => 6,
            b'"' | b'\\' => 2,
            _ => 1,
        })
    })
}

/// Inspect a cell after a successful step. The exclusive borrow prevents
/// stepping, resetting or requesting another representation while bytes are
/// live.
#[allow(
    clippy::needless_pass_by_ref_mut,
    reason = "SQLite conversions through shared handles can invalidate borrowed bytes"
)]
pub fn borrow(handle: &mut StatementHandle, index: usize) -> Result<BorrowedValue<'_>> {
    let kind = handle.column_type(index);
    let ptr = match kind {
        SQLITE_NULL => return Ok(BorrowedValue::Null),
        SQLITE_INTEGER => return Ok(BorrowedValue::Integer(handle.column_int64(index))),
        SQLITE_FLOAT => return Ok(BorrowedValue::Double(handle.column_double(index))),
        SQLITE_TEXT => handle.column_text(index),
        SQLITE_BLOB => handle.column_blob(index).cast(),
        _ => return Err(Error::Protocol("unknown SQLite storage class".into())),
    };
    let len = handle.column_bytes(index) as usize;
    let bytes = if ptr.is_null() {
        if kind == SQLITE_TEXT || len != 0 {
            return Err(handle.last_error().into());
        }
        &[]
    } else {
        // SAFETY: SQLite owns these bytes until a conversion, reset or step.
        // We requested the byte length of the same representation and hold
        // the only mutable borrow of this handle.
        unsafe { slice::from_raw_parts(ptr, len) }
    };
    if kind == SQLITE_BLOB {
        Ok(BorrowedValue::Blob(bytes))
    } else {
        let text = str::from_utf8(bytes).map_err(|_| {
            Error::Decode(DecodeError::Conversion(
                "invalid UTF-8 in TEXT result".into(),
            ))
        })?;
        Ok(BorrowedValue::Text(text))
    }
}

impl BorrowedValue<'_> {
    /// Additional native allocation for variable-length data.
    pub(crate) fn bytes(self) -> usize {
        match self {
            Self::Text(text) => text.len(),
            Self::Blob(bytes) => bytes.len(),
            _ => 0,
        }
    }

    /// Copy only accepted values and preserve the column's declared type.
    pub(crate) fn copy(self, declared: SqliteDataType) -> Value {
        let type_info = (declared != SqliteDataType::Null).then_some(declared);
        match self {
            Self::Null => Value::Null { type_info },
            Self::Integer(value) => Value::Integer { value, type_info },
            Self::Double(value) => Value::Double { value, type_info },
            Self::Text(text) => Value::Text {
                value: text.into(),
                type_info,
            },
            Self::Blob(bytes) => Value::Blob {
                value: Bytes::copy_from_slice(bytes),
                type_info,
            },
        }
    }
}

/// Select the statement mode and the row contract.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum ReadMode {
    /// Return bounded rows.
    Query,
    /// Reject a second row.
    One,
    /// Return only the public plan structure.
    Explain,
}

/// One operation moves this accumulator between workers. The one-shot response
/// owns all native reservations while waiting for its consumer.
#[derive(Debug)]
pub struct CappedRows {
    /// All accepted rows and their common metadata.
    result: SandboxQueryResult,
    /// Clock starts before opening the first connection.
    start: Instant,
    /// Shape and cost rules.
    options: SandboxQueryOptions,
    /// Shared cancellation and native work limits.
    work: SandboxWork,
    /// Native memory held by the result.
    memory: WorkReservation,
    /// Result contract of this operation.
    pub(crate) mode: ReadMode,
    /// Current fleet input, if any.
    label: Option<(Text, WorkReservation)>,
}

impl CappedRows {
    /// Start one result before any file is opened.
    pub(crate) fn new(
        options: &SandboxQueryOptions,
        work: &SandboxWork,
        mode: ReadMode,
    ) -> Result<Self> {
        let one = mode == ReadMode::One;
        let limits = QueryLimits {
            max_rows: if one {
                options.max_rows.min(1)
            } else {
                options.max_rows
            },
            max_bytes: options.max_bytes,
            timeout: options.timeout,
        };
        if one && limits.max_rows == 0 {
            return Err(SandboxError::LimitExceeded(
                "query_one requires a positive row cap".into(),
            )
            .into());
        }
        Ok(Self {
            start: Instant::now(),
            result: SandboxQueryResult {
                stats: StatementStats::default(),
                columns: Vec::new(),
                rows: Vec::new(),
                completion: QueryCompletion::Complete,
                estimated_bytes: 0,
                elapsed: Duration::ZERO,
                limits,
            },
            options: options.clone(),
            work: work.clone(),
            memory: work.reserve(0)?,
            mode,
            label: None,
        })
    }

    /// Reserve the input label even when the file yields no rows.
    pub(crate) fn set_label(&mut self, label: &str) -> Result<()> {
        self.label = None;
        let memory = self.work.reserve(label.len() as u64)?;
        self.label = Some((Text::from(label), memory));
        Ok(())
    }

    /// Include setup and the completed read once per connection.
    pub(crate) fn add_stats(&mut self, stats: StatementStats) {
        self.result.stats += stats;
    }

    /// Return the number of rows accumulated so far.
    pub(crate) fn row_count(&self) -> u64 {
        self.result.rows.len() as u64
    }

    /// Stop a fleet at its first omitted row.
    pub(crate) fn incomplete(&self) -> bool {
        self.result.completion != QueryCompletion::Complete
    }

    /// Release operation reservations at the handoff to the caller.
    pub(crate) fn finish(mut self) -> Result<SandboxQueryResult> {
        self.work.check()?;
        self.result.elapsed = self.start.elapsed();
        Ok(self.result)
    }

    /// The host callback supplies a checked, additive bound.
    fn cost(&self, part: QueryPart<'_>) -> Result<usize> {
        (self.options.cost)(part).ok_or_else(|| self.too_large())
    }

    /// This result cannot hold its metadata or its first row.
    fn too_large(&self) -> Error {
        SandboxError::OutputTooLarge {
            max_bytes: self.result.limits.max_bytes,
        }
        .into()
    }

    /// Check the definitive shape even on SQLITE_DONE. Fleet inputs must
    /// agree on names and order, including empty inputs.
    fn columns(&mut self, decls: &[ColumnDecl]) -> Result<()> {
        let names = self
            .label
            .iter()
            .map(|_| "source_file")
            .chain(decls.iter().map(|(name, _)| name.as_ref()));
        let width = decls.len() + usize::from(self.label.is_some());
        if self.options.single_column && width != 1 {
            return Err(
                SandboxError::Cardinality(CardinalityError::ColumnCount { actual: width }).into(),
            );
        }
        if self.options.unique_names
            && names
                .clone()
                .enumerate()
                .any(|(index, name)| names.clone().take(index).any(|earlier| earlier == name))
        {
            return Err(SandboxError::Cardinality(CardinalityError::DuplicateName).into());
        }
        if !self.result.columns.is_empty() {
            if !names.eq(self.result.columns.iter().map(String::as_str)) {
                return Err(
                    SandboxError::Cardinality(CardinalityError::IncompatibleColumns).into(),
                );
            }
            return Ok(());
        }
        let mut bytes = self.cost(QueryPart::Envelope)?;
        let mut native = width
            .checked_mul(size_of::<String>())
            .ok_or_else(|| self.too_large())?;
        for name in names.clone() {
            bytes = bytes
                .checked_add(self.cost(QueryPart::Column(name))?)
                .ok_or_else(|| self.too_large())?;
            native = native
                .checked_add(name.len())
                .ok_or_else(|| self.too_large())?;
        }
        if bytes > self.result.limits.max_bytes {
            return Err(self.too_large());
        }
        self.work.grow(&mut self.memory, native as u64)?;
        self.result.columns = Vec::with_capacity(width);
        self.result.columns.extend(names.map(str::to_owned));
        self.result.estimated_bytes = bytes;
        Ok(())
    }

    /// Expose only fixed operation names. SQLite can include private names,
    /// predicates and index details in plan text. Filter before cost and copy.
    fn cell<'a>(&self, handle: &'a mut StatementHandle, index: usize) -> Result<BorrowedValue<'a>> {
        let value = borrow(handle, index)?;
        if self.mode == ReadMode::Explain {
            return Ok(match value {
                BorrowedValue::Integer(_) => value,
                BorrowedValue::Text(text) => BorrowedValue::Text(
                    [
                        "SCAN",
                        "SEARCH",
                        "USE TEMP B-TREE",
                        "MATERIALIZE",
                        "CO-ROUTINE",
                        "COMPOUND QUERY",
                        "CORRELATED SCALAR SUBQUERY",
                        "SCALAR SUBQUERY",
                        "UNION ALL",
                        "UNION",
                        "INTERSECT",
                        "EXCEPT",
                        "BLOOM FILTER",
                    ]
                    .into_iter()
                    .find(|op| text.starts_with(op))
                    .unwrap_or("OTHER"),
                ),
                _ => BorrowedValue::Null,
            });
        }
        Ok(value)
    }

    /// Inspect the worker's current values before allocating a row.
    fn measure(&self, handle: &mut StatementHandle) -> Result<(usize, usize)> {
        let mut bytes = self.cost(QueryPart::Row)?;
        let mut native = self
            .result
            .columns
            .len()
            .checked_mul(size_of::<Value>())
            .ok_or_else(|| self.too_large())?;
        for (i, name) in self.result.columns.iter().enumerate() {
            self.work.check()?;
            let value = match (&self.label, i) {
                (Some((label, _)), 0) => BorrowedValue::Text(label.as_str()),
                (Some(_), i) => borrow(handle, i - 1)?,
                (None, i) => self.cell(handle, i)?,
            };
            bytes = bytes
                .checked_add(self.cost(QueryPart::Cell { name, value })?)
                .ok_or_else(|| self.too_large())?;
            native = native
                .checked_add(value.bytes())
                .ok_or_else(|| self.too_large())?;
        }
        Ok((bytes, native))
    }

    /// Reserve both the growing outer vector and the row itself. The previous
    /// outer buffer can remain live during reallocation.
    fn reserve(&mut self, native: usize) -> Result<()> {
        self.work.grow(&mut self.memory, native as u64)?;
        let rows = &mut self.result.rows;
        if rows.len() == rows.capacity() {
            let old = rows.capacity();
            let extra = old.max(1);
            let allocation = extra
                .checked_mul(size_of::<Vec<Value>>())
                .ok_or_else(|| self.work.fail(WorkResource::MemoryBytes))?;
            self.work.grow(&mut self.memory, allocation as u64)?;
            let _transient = self.work.reserve((old * size_of::<Vec<Value>>()) as u64)?;
            rows.try_reserve_exact(extra)
                .map_err(|_| self.work.fail(WorkResource::MemoryBytes))?;
        }
        Ok(())
    }

    /// Copy all cells of an accepted row, or leave the result unchanged.
    fn push(&mut self, handle: &mut StatementHandle, decls: &[ColumnDecl]) -> Result<bool> {
        if self.result.rows.len() == self.result.limits.max_rows {
            if self.mode == ReadMode::One {
                return Err(SandboxError::Cardinality(CardinalityError::TooManyRows).into());
            }
            self.result.completion = QueryCompletion::RowLimit;
            return Ok(false);
        }
        let (bytes, native) = self.measure(handle)?;
        let total = self
            .result
            .estimated_bytes
            .checked_add(bytes)
            .ok_or_else(|| self.too_large())?;
        if total > self.result.limits.max_bytes {
            if self.result.rows.is_empty() {
                return Err(self.too_large());
            }
            self.result.completion = QueryCompletion::ByteLimit;
            return Ok(false);
        }
        self.reserve(native)?;
        let mut row = Vec::with_capacity(self.result.columns.len());
        if let Some((label, _)) = &self.label {
            row.push(Value::Text {
                value: label.clone(),
                type_info: None,
            });
        }
        for (i, (_, ty)) in decls.iter().enumerate() {
            self.work.check()?;
            row.push(self.cell(handle, i)?.copy(*ty));
        }
        self.result.estimated_bytes = total;
        self.result.rows.push(row);
        Ok(true)
    }

    /// Step one authorized statement. At a cap only the next step distinguishes
    /// an exact fit from an omitted row. A failed step invalidates the result.
    pub(crate) fn read(
        &mut self,
        stmt: &mut PreparedStatement,
        inputs: &SandboxBindings,
    ) -> Result<()> {
        stmt.handle.reset()?;
        stmt.handle.clear_bindings();
        if stmt.handle.is_explain() {
            return Err(SandboxError::Rejected(crate::SandboxRejection::Explain).into());
        }
        inputs.bind(&stmt.handle)?;
        if self.mode == ReadMode::Explain {
            stmt.explain()?;
        }
        let mut columns = None;
        loop {
            self.work.check()?;
            let row = stmt.handle.step()?;
            self.work.check()?;
            let actual = &stmt.columns()?.decls;
            if columns
                .as_ref()
                .is_none_or(|prev| !Arc::ptr_eq(prev, actual))
            {
                self.columns(actual)?;
                columns = Some(Arc::clone(actual));
            }
            if !row {
                return Ok(());
            }
            let decls = columns.as_ref().expect("columns checked after step");
            if !self.push(&mut stmt.handle, decls)? {
                return Ok(());
            }
        }
    }
}

#[cfg(test)]
mod tests {
    use std::sync::{
        Arc,
        atomic::{AtomicUsize, Ordering},
    };

    use tokio::sync::Notify;

    use super::{CappedRows, ReadMode};
    use crate::{
        CardinalityError, Connection, Error, FunctionFlags, Musq, QueryCompletion, SandboxBindings,
        SandboxError, SandboxQueryOptions, SandboxWork, Value, query,
    };

    #[tokio::test]
    async fn recompiled_empty_results_recheck_width_and_object_keys() -> anyhow::Result<()> {
        let conn = Connection::connect_with(&Musq::new()).await?;
        query("CREATE TABLE shape (x)").execute(&conn).await?;
        for sql in ["SELECT * FROM shape", "SELECT *, 1 AS y FROM shape"] {
            conn.prepare(sql).await?;
        }
        query("ALTER TABLE shape ADD COLUMN y")
            .execute(&conn)
            .await?;
        for (sql, options, expected) in [
            (
                "SELECT * FROM shape",
                SandboxQueryOptions::new().single_column(true),
                CardinalityError::ColumnCount { actual: 2 },
            ),
            (
                "SELECT *, 1 AS y FROM shape",
                SandboxQueryOptions::new().unique_names(true),
                CardinalityError::DuplicateName,
            ),
        ] {
            let work = SandboxWork::new(&options);
            let rows = CappedRows::new(&options, &work, ReadMode::One)?;
            let result = conn.bounded(sql, &SandboxBindings::None, rows).await;
            assert!(
                matches!(result, Err(Error::Sandbox(SandboxError::Cardinality(e))) if e == expected)
            );
        }
        conn.close().await?;
        Ok(())
    }

    #[tokio::test]
    async fn slow_consumer_holds_one_bounded_response_and_no_prefetched_rows() -> anyhow::Result<()>
    {
        let options = SandboxQueryOptions::new().max_rows(1);
        let work = SandboxWork::new(&options);
        let conn = Connection::connect_with(&Musq::new()).await?;
        let first = Arc::new(Notify::new());
        let notify = Arc::clone(&first);
        let calls = Arc::new(AtomicUsize::new(0));
        let count = Arc::clone(&calls);
        let (resume, wait) = flume::bounded(1);
        conn.register_function("pause", 0, FunctionFlags::default(), move |_| {
            if count.fetch_add(1, Ordering::SeqCst) == 0 {
                notify.notify_one();
                wait.recv().expect("resume worker");
            }
            Ok(Value::Integer {
                value: 1,
                type_info: None,
            })
        })
        .await?;
        let rows = CappedRows::new(&options, &work, ReadMode::Query)?;
        let sql = "WITH RECURSIVE seq(n) AS (VALUES(1) UNION ALL SELECT n+1 FROM seq WHERE n < 100)
                   SELECT printf('%8192s', pause()) AS wide FROM seq";
        let pending = conn.bounded(sql, &SandboxBindings::None, rows);
        tokio::pin!(pending);
        tokio::select! {
            result = &mut pending => panic!("unexpected early completion {result:?}"),
            () = first.notified() => {}
        }
        resume.send(())?;
        // The worker must accept the next command without a result consumer.
        assert!(conn.is_autocommit().await?);
        assert_eq!(calls.load(Ordering::SeqCst), 2);
        assert!((8192..8704).contains(&work.counters().memory_bytes));
        let result = pending.await?.finish()?;
        assert_eq!(result.rows.len(), 1);
        assert_eq!(result.completion, QueryCompletion::RowLimit);
        assert_eq!(work.counters().memory_bytes, 0);
        Ok(())
    }
}
