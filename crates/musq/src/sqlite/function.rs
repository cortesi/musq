//! User-defined scalar functions and collations.

use std::{
    cmp::Ordering,
    ffi::{CString, c_void},
    fmt::{self, Debug, Formatter},
    os::raw::{c_char, c_int},
    panic::{AssertUnwindSafe, catch_unwind},
    slice, str,
    sync::Arc,
};

use bytes::Bytes;
use libsqlite3_sys::{
    self as ffi_sys, SQLITE_BLOB, SQLITE_DETERMINISTIC, SQLITE_DIRECTONLY, SQLITE_FLOAT,
    SQLITE_INNOCUOUS, SQLITE_INTEGER, SQLITE_TEXT, SQLITE_UTF8, sqlite3, sqlite3_context,
    sqlite3_value,
};

use crate::{
    Result, SandboxWork, Text, Value, WorkResource, error::Error, sqlite::error::SqliteError,
};

/// Flags for a user-defined scalar function.
///
/// `direct_only` is the default. With trusted schema off, only an
/// `innocuous` function may appear in an index, view, or trigger.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub struct FunctionFlags {
    /// SQLite may assume the function is deterministic.
    pub deterministic: bool,
    /// The function may not run from schema objects such as indexes.
    pub direct_only: bool,
    /// The function is safe to use in schema objects when trusted schema is
    /// off.
    pub innocuous: bool,
}

impl Default for FunctionFlags {
    fn default() -> Self {
        Self {
            deterministic: false,
            direct_only: true,
            innocuous: false,
        }
    }
}

/// Scalar function implementation stored as an `Arc`.
type ScalarFn = dyn Fn(&[Value]) -> Result<Value> + Send + Sync;
/// Collation implementation stored as an `Arc`.
type CollationFn = dyn Fn(&str, &str) -> Ordering + Send + Sync;

impl FunctionFlags {
    /// SQLite `eTextRep` flags for this function.
    fn sqlite_flags(self) -> i32 {
        let mut flags = SQLITE_UTF8;
        if self.deterministic {
            flags |= SQLITE_DETERMINISTIC;
        }
        if self.direct_only {
            flags |= SQLITE_DIRECTONLY;
        }
        if self.innocuous {
            flags |= SQLITE_INNOCUOUS;
        }
        flags
    }
}

/// A scalar function registered on every new connection.
#[derive(Clone)]
pub struct RegisteredFunction {
    /// SQL function name.
    name: String,
    /// Argument count, or `-1` for a variable-argument function.
    n_args: i32,
    /// SQLite function flags.
    flags: FunctionFlags,
    /// Rust implementation.
    func: Arc<ScalarFn>,
    /// Reserve arguments before copying SQLite values into Rust.
    work: Option<SandboxWork>,
}

impl Debug for RegisteredFunction {
    fn fmt(&self, f: &mut Formatter<'_>) -> fmt::Result {
        f.debug_struct("RegisteredFunction")
            .field("name", &self.name)
            .field("n_args", &self.n_args)
            .field("flags", &self.flags)
            .finish()
    }
}

impl RegisteredFunction {
    /// Build a registered scalar function.
    pub fn new<F>(name: String, n_args: i32, flags: FunctionFlags, func: F) -> Self
    where
        F: Fn(&[Value]) -> Result<Value> + Send + Sync + 'static,
    {
        Self {
            name,
            n_args,
            flags,
            func: Arc::new(func),
            work: None,
        }
    }

    /// Apply a sandbox budget to a connection-local registration.
    pub(crate) fn with_work(mut self, work: Option<SandboxWork>) -> Self {
        self.work = work;
        self
    }
}

/// A collation registered on every new connection.
#[derive(Clone)]
pub struct RegisteredCollation {
    /// SQL collation name.
    name: String,
    /// Rust implementation.
    func: Arc<CollationFn>,
}

impl Debug for RegisteredCollation {
    fn fmt(&self, f: &mut Formatter<'_>) -> fmt::Result {
        f.debug_struct("RegisteredCollation")
            .field("name", &self.name)
            .finish()
    }
}

impl RegisteredCollation {
    /// Build a registered collation.
    pub fn new<F>(name: String, func: F) -> Self
    where
        F: Fn(&str, &str) -> Ordering + Send + Sync + 'static,
    {
        Self {
            name,
            func: Arc::new(func),
        }
    }
}

/// Register scalar functions and collations on a live connection.
///
/// # Safety
/// - `db` must be a valid pointer to an open SQLite connection.
pub unsafe fn register_all(
    db: *mut sqlite3,
    functions: &[Arc<RegisteredFunction>],
    collations: &[Arc<RegisteredCollation>],
) -> Result<()> {
    for function in functions {
        // SAFETY: caller guarantees `db` is a live SQLite connection handle.
        unsafe { register_function(db, function) }?;
    }
    for collation in collations {
        // SAFETY: caller guarantees `db` is a live SQLite connection handle.
        unsafe { register_collation(db, collation) }?;
    }
    Ok(())
}

/// Register one scalar function. SQLite owns the registration until close.
///
/// # Safety
/// - `db` must be a valid pointer to an open SQLite connection.
pub unsafe fn register_function(db: *mut sqlite3, function: &RegisteredFunction) -> Result<()> {
    let name = CString::new(function.name.as_str()).map_err(|_| {
        Error::Configuration(format!(
            "function name contains nul bytes: {}",
            function.name
        ))
    })?;
    let app = Box::into_raw(Box::new(function.clone()));
    // SAFETY: caller guarantees `db` is live; `name` is NUL-terminated; SQLite
    // takes ownership of `app` and always invokes `destroy_scalar` when the
    // function is removed, the connection closes, or registration fails.
    let rc = unsafe {
        ffi_sys::sqlite3_create_function_v2(
            db,
            name.as_ptr(),
            function.n_args,
            function.flags.sqlite_flags(),
            app.cast(),
            Some(scalar_entry),
            None,
            None,
            Some(destroy_scalar),
        )
    };
    if rc != ffi_sys::SQLITE_OK {
        return Err(SqliteError::new(db).into());
    }
    Ok(())
}

/// Register one collation. SQLite owns a clone of the `Arc` until close.
///
/// # Safety
/// - `db` must be a valid pointer to an open SQLite connection.
unsafe fn register_collation(db: *mut sqlite3, collation: &RegisteredCollation) -> Result<()> {
    let name = CString::new(collation.name.as_str()).map_err(|_| {
        Error::Configuration(format!(
            "collation name contains nul bytes: {}",
            collation.name
        ))
    })?;
    let app = Box::into_raw(Box::new(Arc::clone(&collation.func)));
    // SAFETY: caller guarantees `db` is live; `name` is NUL-terminated; `app`
    // is owned by SQLite until `destroy_collation` runs (or reclaimed on
    // error).
    let rc = unsafe {
        ffi_sys::sqlite3_create_collation_v2(
            db,
            name.as_ptr(),
            SQLITE_UTF8,
            app.cast(),
            Some(collation_entry),
            Some(destroy_collation),
        )
    };
    if rc != ffi_sys::SQLITE_OK {
        // SAFETY: `sqlite3_create_collation_v2` does not invoke `xDestroy` on
        // failure, so `app` is still uniquely owned here.
        unsafe { drop(Box::from_raw(app)) };
        return Err(SqliteError::new(db).into());
    }
    Ok(())
}

/// Drop the boxed registration when SQLite unregisters the function.
unsafe extern "C" fn destroy_scalar(p: *mut c_void) {
    if !p.is_null() {
        drop(unsafe { Box::from_raw(p.cast::<RegisteredFunction>()) });
    }
}

/// Drop the boxed collation `Arc` when SQLite unregisters the collation.
unsafe extern "C" fn destroy_collation(p: *mut c_void) {
    if !p.is_null() {
        drop(unsafe { Box::from_raw(p.cast::<Arc<CollationFn>>()) });
    }
}

/// SQLite scalar-function entry point. Catches panics and maps Rust errors.
unsafe extern "C" fn scalar_entry(
    ctx: *mut sqlite3_context,
    argc: c_int,
    argv: *mut *mut sqlite3_value,
) {
    let outcome = catch_unwind(AssertUnwindSafe(|| {
        // SAFETY: register_function stores a boxed registration until
        // SQLite calls destroy_scalar. The arguments live for this call.
        let entry = unsafe { &*ffi_sys::sqlite3_user_data(ctx).cast::<RegisteredFunction>() };
        let ptrs = if argc > 0 {
            unsafe { slice::from_raw_parts(argv, argc as usize) }
        } else {
            &[]
        };
        let _reservation = if let Some(work) = &entry.work {
            work.check()?;
            // SAFETY: SQLite supplied argc live values for this invocation.
            let bytes = unsafe { input_size(ptrs, work) }?;
            work.charge_input(bytes)?;
            let total = (ptrs.len() as u64)
                .checked_mul(size_of::<Value>() as u64)
                .and_then(|slots| slots.checked_add(bytes))
                .ok_or_else(|| work.fail(WorkResource::MemoryBytes))?;
            Some(work.reserve(total)?)
        } else {
            None
        };
        let args = ptrs
            .iter()
            .map(|ptr| unsafe { value_from_sqlite(*ptr) })
            .collect::<Vec<_>>();
        if let Some(work) = &entry.work {
            work.check()?;
        }
        let value = (entry.func)(&args)?;
        if let Some(work) = &entry.work {
            let bytes = match &value {
                Value::Null { .. } => 0,
                Value::Integer { .. } | Value::Double { .. } => 8,
                Value::Text { value, .. } => value.as_bytes().len() as u64,
                Value::Blob { value, .. } => value.len() as u64,
            };
            work.charge_output(bytes)?;
        }
        Ok::<_, Error>(value)
    }));
    match outcome {
        Ok(Ok(value)) => unsafe { result_value(ctx, &value) },
        Ok(Err(error)) => unsafe { result_error(ctx, &error.to_string()) },
        Err(_) => unsafe { result_error(ctx, "musq: function panicked") },
    }
}

/// SQLite collation entry point. Catches panics and returns `0` if one occurs.
unsafe extern "C" fn collation_entry(
    p: *mut c_void,
    n1: c_int,
    p1: *const c_void,
    n2: c_int,
    p2: *const c_void,
) -> c_int {
    let outcome = catch_unwind(AssertUnwindSafe(|| {
        let func = unsafe { &*(p as *const Arc<CollationFn>) };
        let left = unsafe { bytes_from_ptr(p1, n1) };
        let right = unsafe { bytes_from_ptr(p2, n2) };
        match (str::from_utf8(left), str::from_utf8(right)) {
            (Ok(left), Ok(right)) => func(left, right),
            _ => left.cmp(right),
        }
    }));
    match outcome {
        Ok(Ordering::Less) => -1,
        Ok(Ordering::Equal) => 0,
        Ok(Ordering::Greater) => 1,
        Err(_) => 0,
    }
}

/// Count the payload before copying any argument into a Rust value.
///
/// # Safety
/// Each pointer must be a live argument of this SQLite callback.
pub(super) unsafe fn input_size(ptrs: &[*mut sqlite3_value], work: &SandboxWork) -> Result<u64> {
    let mut bytes = 0_u64;
    for &ptr in ptrs {
        // SAFETY: all arguments are valid until this callback returns.
        let size = match unsafe { ffi_sys::sqlite3_value_type(ptr) } {
            SQLITE_INTEGER | SQLITE_FLOAT => 8,
            SQLITE_TEXT | SQLITE_BLOB => {
                let n = unsafe { ffi_sys::sqlite3_value_bytes(ptr) };
                u64::try_from(n).map_err(|_| work.fail(WorkResource::InputBytes))?
            }
            _ => 0,
        };
        bytes = bytes
            .checked_add(size)
            .ok_or_else(|| work.fail(WorkResource::InputBytes))?;
    }
    Ok(bytes)
}

/// Convert one `sqlite3_value` to [`Value`].
pub(super) unsafe fn value_from_sqlite(value: *mut sqlite3_value) -> Value {
    match unsafe { ffi_sys::sqlite3_value_type(value) } {
        SQLITE_INTEGER => Value::Integer {
            value: unsafe { ffi_sys::sqlite3_value_int64(value) },
            type_info: None,
        },
        SQLITE_FLOAT => Value::Double {
            value: unsafe { ffi_sys::sqlite3_value_double(value) },
            type_info: None,
        },
        SQLITE_TEXT => {
            // Call `sqlite3_value_text` before `sqlite3_value_bytes` per
            // SQLite's documented ordering so any encoding conversion settles
            // the UTF-8 byte length first.
            let ptr = unsafe { ffi_sys::sqlite3_value_text(value) };
            let len = unsafe { ffi_sys::sqlite3_value_bytes(value) };
            let bytes = Bytes::copy_from_slice(unsafe { bytes_from_ptr(ptr.cast(), len) });
            match Text::from_utf8(bytes) {
                Ok(text) => Value::Text {
                    value: text,
                    type_info: None,
                },
                Err(_) => Value::Null { type_info: None },
            }
        }
        SQLITE_BLOB => {
            let ptr = unsafe { ffi_sys::sqlite3_value_blob(value) };
            let len = unsafe { ffi_sys::sqlite3_value_bytes(value) };
            Value::Blob {
                value: Bytes::copy_from_slice(unsafe { bytes_from_ptr(ptr, len) }),
                type_info: None,
            }
        }
        _ => Value::Null { type_info: None },
    }
}

/// Write a Musq [`Value`] as the SQL function result.
pub(super) unsafe fn result_value(ctx: *mut sqlite3_context, value: &Value) {
    match value {
        Value::Null { .. } => unsafe { ffi_sys::sqlite3_result_null(ctx) },
        Value::Integer { value, .. } => unsafe { ffi_sys::sqlite3_result_int64(ctx, *value) },
        Value::Double { value, .. } => unsafe { ffi_sys::sqlite3_result_double(ctx, *value) },
        Value::Text { value, .. } => unsafe {
            let bytes = value.as_bytes();
            ffi_sys::sqlite3_result_text64(
                ctx,
                bytes.as_ptr().cast::<c_char>(),
                bytes.len() as u64,
                ffi_sys::SQLITE_TRANSIENT(),
                SQLITE_UTF8 as u8,
            );
        },
        Value::Blob { value, .. } => unsafe {
            ffi_sys::sqlite3_result_blob64(
                ctx,
                value.as_ptr().cast::<c_void>(),
                value.len() as u64,
                ffi_sys::SQLITE_TRANSIENT(),
            );
        },
    }
}

/// Report a UTF-8 error message as the SQL function result.
unsafe fn result_error(ctx: *mut sqlite3_context, message: &str) {
    let cstr = CString::new(message).unwrap_or_else(|_| c"musq function error".to_owned());
    unsafe { ffi_sys::sqlite3_result_error(ctx, cstr.as_ptr(), -1) }
}

/// Borrow `len` bytes at `ptr`, or none when `ptr` is null or `len` is not
/// positive.
unsafe fn bytes_from_ptr<'a>(ptr: *const c_void, len: c_int) -> &'a [u8] {
    if ptr.is_null() || len <= 0 {
        &[]
    } else {
        unsafe { slice::from_raw_parts(ptr.cast::<u8>(), len as usize) }
    }
}
