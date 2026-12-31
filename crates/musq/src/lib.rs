#![cfg_attr(docsrs, feature(doc_cfg))]

//! An async SQLite driver focused on performance, correctness, and flexibility.
//!
//! Musq supports the SQLite release bundled by the pinned `libsqlite3-sys`
//! crate. It does not support linking against older or system SQLite libraries.
//! Read the bundled version from [`BUNDLED_SQLITE_VERSION`] or
//! [`SqliteRuntimeInfo`].

/// SQLite backend implementation.
mod sqlite;
#[macro_use]
/// Macro helper for enum mode definitions.
mod enum_mode;

pub use musq_macros::*;

/// SQLite release bundled by the pinned `libsqlite3-sys` crate.
///
/// Compare this value with [`SqliteRuntimeInfo::version`] from
/// `runtime_info()`.
pub const BUNDLED_SQLITE_VERSION: &str = env!("BUNDLED_SQLITE_VERSION");

/// Re-exports used by proc-macro expansions.
#[cfg(feature = "json")]
#[doc(hidden)]
pub mod __private {
    pub use serde_json;
}

/// Exact sandbox parameter matching.
mod bindings;
/// Bounded worker result collection.
mod bounded;
/// Typed condition collection.
mod conditions;
/// High-level database host, module registry, and read-only sandbox.
mod database;
/// Debug formatting helpers.
mod debugfn;
/// Decoding support for database values.
pub mod decode;
mod diagnostic;
/// Encoding support for database values.
pub mod encode;
/// Error types and result helpers.
pub mod error;
/// Query execution trait and adapters.
mod executor;
/// SQL expression helpers for dynamic queries.
pub mod expr;
/// Row decoding support.
mod from_row;
mod limits;
/// Logging utilities.
mod logger;
/// Connection options and configuration.
mod musq;
/// Connection pool implementation.
mod pool;
/// Query types and helpers.
pub mod query;
/// Query builder helpers.
mod query_builder;
/// Query execution results.
mod query_result;
/// Row representation.
mod row;
/// SQLite token boundaries.
mod sql_tokens;
/// Prepared statement cache.
mod statement_cache;
/// Transaction handling.
mod transaction;
/// Value collection helpers.
mod values;
mod work;
/// Built-in type adapters.
#[macro_use]
pub mod types;

#[cfg(feature = "json")]
pub mod json;

#[cfg(feature = "vec")]
#[cfg_attr(docsrs, doc(cfg(feature = "vec")))]
pub use crate::types::vec::{VecBit, VecF32, VecInt8};
pub use crate::{
    bindings::SandboxBindings,
    bounded::{
        BorrowedValue, CardinalityError, QueryCompletion, QueryLimits, QueryPart, SandboxRow,
        json_query_cost,
    },
    conditions::Conditions,
    database::{
        ArchivePublication, Database, DatabaseId, DatabaseOptions, DatabaseRegistry, DdlScope,
        FileIdentity, FunctionMetadata, JoinCardinality, Module, ModuleMount, ModuleRecord,
        PrivateRows, QuerySurface, QuerySurfaceBuilder, ReadOnlySandbox, ReadSession,
        SandboxColumnInfo, SandboxFunctionInfo, SandboxJoin, SandboxPrepareHook,
        SandboxQueryOptions, SandboxQueryResult, SandboxTableInfo, SandboxTableSchema,
        SchemaCatalog, Scope, SearchCorpus, SearchFragments, SearchPage, SearchSource,
        SearchTokenizer, Selection, StorageReport, SurfaceDiagnostic, SurfaceInventory,
        TableBuilder, TreeKind, TreeStorage, ViewMetadata, WritableSandbox, ensure_no_live_wal,
        fleet_query, fleet_query_pinned, validate_single_statement,
    },
    diagnostic::{StatementDiagnostic, StatementIssue},
    encode::Null,
    error::{
        BindingError, DecodeError, EncodeError, Error, ModuleError, Result, SandboxDenial,
        SandboxError, SandboxFailure, SandboxFailureKind, SandboxRejection, SandboxStage,
    },
    executor::Execute,
    expr::Expr,
    from_row::{AllNull, FromRow},
    limits::SandboxLimits,
    musq::{AutoVacuum, JournalMode, LockingMode, Musq, Synchronous},
    pool::{Pool, PoolConnection, PoolStats},
    query::{
        Query, QueryExecutor, query, query_as, query_as_with, query_scalar, query_scalar_with,
        query_with, quote_identifier,
    },
    query_builder::QueryBuilder,
    query_result::{QueryResult, StatementStats},
    row::Row,
    sql_tokens::{SqlToken, SqlTokenKind, sql_tokens},
    sqlite::{
        ActionCode, Arguments, AuthResult, BackupReport, Connection, DbStatus, DbStatusKind,
        DeserializeMode, ForeignKeyViolation, FunctionFlags, IntegrityReport, InterruptHandle,
        SqliteDataType, SqliteError, SqliteLimit, SqliteRuntimeInfo, Text, UpdateEvent, UpdateOp,
        Value, WalCheckpoint, WalCheckpointMode,
        table::{
            LookupRow, PrivateLookup, TableColumn, TableContext, TableCursor, TableFunction,
            TableSignature, TableType,
        },
    },
    transaction::{Transaction, TransactionBehavior, TxnState},
    values::{IntoValuesEntry, Values, ValuesEntry},
    work::{
        CachedBytes, SandboxCancellation, SandboxWork, SandboxWorkCounters, SandboxWorkLimits,
        WorkReservation, WorkResource,
    },
};

#[macro_export]
/// Build a [`Values`](crate::Values) collection from literal key/value pairs.
///
/// The macro evaluates to a [`Result`](crate::Result): the first value that
/// fails to encode gives its error, and the values after it are not
/// evaluated.
macro_rules! values {
    () => { $crate::Result::<$crate::Values>::Ok($crate::Values::new()) };
    { $($key:literal : $value:expr),* $(,)? } => {{
        let mut _values = $crate::Values::new();
        let _inserted: $crate::Result<()> = ::std::result::Result::Ok(());
        // Each value runs in the caller, outside a labeled block, so it can
        // use `?`, `.await`, `break`, and `continue`.
        $(
            let _inserted = match _inserted {
                ::std::result::Result::Ok(()) => _values.insert($key, $value),
                err => err,
            };
        )*
        _inserted.map(|()| _values)
    }};
}
