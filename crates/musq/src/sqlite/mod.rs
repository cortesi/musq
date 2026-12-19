use std::sync::Arc;

pub use arguments::Arguments;
pub use connection::{
    BackupReport, Connection, DbStatus, DbStatusKind, DeserializeMode, ForeignKeyViolation,
    IntegrityReport, InterruptHandle, SqliteLimit, SqliteRuntimeInfo, WalCheckpoint,
    WalCheckpointMode,
};
pub use error::SqliteError;
pub use function::FunctionFlags;
pub use hooks::{ActionCode, AuthResult, UpdateEvent, UpdateOp};
pub use type_info::SqliteDataType;
pub use value::{Text, Value};

/// Name and declared type of one result column.
pub type ColumnDecl = (Arc<str>, SqliteDataType);

/// Argument parsing and binding.
mod arguments;
/// SQLite connection handling.
pub mod connection;
/// SQLite error types and helpers.
pub mod error;
/// Raw FFI bindings.
mod ffi;
/// User-defined scalar functions and collations.
pub mod function;
/// Per-connection SQLite hooks.
pub mod hooks;
/// Prepared statement types and helpers.
pub mod statement;
/// SQLite type information utilities.
mod type_info;
/// SQLite value container and accessors.
pub mod value;

/// Bounded temporary files for restricted connections.
mod quota;

/// Sandbox table functions.
pub mod table;
