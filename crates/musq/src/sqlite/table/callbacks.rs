//! SQLite owns the registration, connected tables and cursors, in that
//! lifetime order. Each boxed object starts with its SQLite header.

use std::{
    ffi::{CString, c_char, c_void},
    mem,
    panic::{AssertUnwindSafe, catch_unwind},
    ptr, slice,
};

use libsqlite3_sys::{self as sys, SQLITE_ERROR, SQLITE_OK, sqlite3_vtab, sqlite3_vtab_cursor};

use super::{Module, PRIVATE, TableContext, TableCursor, refused};
use crate::{
    Result, Value, WorkReservation, quote_identifier,
    sqlite::function::{input_size, result_value, value_from_sqlite},
};

/// No xCreate, xUpdate or transaction callbacks.
static METHODS: sys::sqlite3_module = sys::sqlite3_module {
    iVersion: 1,
    xConnect: Some(connect),
    xBestIndex: Some(best),
    xDisconnect: Some(disconnect),
    xOpen: Some(open),
    xClose: Some(close),
    xFilter: Some(filter),
    xNext: Some(next),
    xEof: Some(eof),
    xColumn: Some(column),
    xRowid: Some(rowid),
    // SAFETY: all remaining fields are nullable function pointers.
    ..unsafe { mem::zeroed() }
};

impl Module {
    /// Install on the worker before caller preparation.
    ///
    /// # Safety
    /// The worker owns db and serializes every callback.
    pub(crate) unsafe fn register(self, db: *mut sys::sqlite3) -> Result<()> {
        let name = CString::new(self.definition.signature.name).map_err(|_| refused())?;
        // SAFETY: SQLite releases the box even when registration fails.
        let rc = unsafe {
            sys::sqlite3_create_module_v2(
                db,
                name.as_ptr(),
                &METHODS,
                Box::into_raw(Box::new(self)).cast(),
                Some(destroy),
            )
        };
        if rc == SQLITE_OK {
            Ok(())
        } else {
            Err(refused())
        }
    }
}

/// Convert host failures and panics into a generic SQLite refusal.
fn guarded(f: impl FnOnce() -> Result<()>) -> i32 {
    match catch_unwind(AssertUnwindSafe(f)) {
        Ok(Ok(())) => SQLITE_OK,
        _ => SQLITE_ERROR,
    }
}

/// Release the registration after the last disconnect.
unsafe extern "C" fn destroy(raw: *mut c_void) {
    guarded(|| {
        // SAFETY: SQLite calls this once for the box from register.
        drop(unsafe { Box::from_raw(raw.cast::<Module>()) });
        Ok(())
    });
}

/// Connected table.
#[repr(C)]
struct Table {
    /// SQLite owns this header.
    base: sqlite3_vtab,
    /// Registration outlives the table.
    module: *const Module,
    /// Connection that owns this table.
    db: *mut sys::sqlite3,
}

/// Declare the shape without opening a host cursor.
unsafe extern "C" fn connect(
    db: *mut sys::sqlite3,
    aux: *mut c_void,
    _argc: i32,
    _argv: *const *const c_char,
    out: *mut *mut sqlite3_vtab,
    _error: *mut *mut c_char,
) -> i32 {
    guarded(|| {
        let module = aux.cast::<Module>();
        // SAFETY: SQLite supplies the live registration.
        let sig = unsafe { (*module).definition.signature };
        let fields = sig
            .columns
            .iter()
            .map(|col| format!("{} {}", quote_identifier(col.name), col.ty.sql()))
            .chain(
                sig.inputs
                    .iter()
                    .map(|col| format!("{} HIDDEN", quote_identifier(col.name))),
            )
            .collect::<Vec<_>>()
            .join(",");
        let ddl = CString::new(format!("CREATE TABLE x({fields})")).map_err(|_| refused())?;
        // SAFETY: xConnect owns the live db and output slot. SQLite expects
        // a cleared header and copies the declaration before returning.
        unsafe {
            if sys::sqlite3_vtab_config(db, sys::SQLITE_VTAB_DIRECTONLY) != SQLITE_OK
                || sys::sqlite3_declare_vtab(db, ddl.as_ptr()) != SQLITE_OK
            {
                return Err(refused());
            }
            *out = Box::into_raw(Box::new(Table {
                base: mem::zeroed(),
                module,
                db,
            }))
            .cast();
        }
        Ok(())
    })
}

/// Free a connected table.
unsafe extern "C" fn disconnect(raw: *mut sqlite3_vtab) -> i32 {
    // SAFETY: SQLite returns the box from connect exactly once.
    drop(unsafe { Box::from_raw(raw.cast::<Table>()) });
    SQLITE_OK
}

/// Reject unsatisfied join orders. Never promise ordering. Pass the visible
/// projection as idxNum and keep equality arguments in declaration order.
unsafe extern "C" fn best(raw: *mut sqlite3_vtab, info: *mut sys::sqlite3_index_info) -> i32 {
    // SAFETY: SQLite provides the table and writable planner arrays for
    // nConstraint entries. The RHS pointer expires when this callback ends.
    unsafe {
        let sig = (*(*raw.cast::<Table>()).module).definition.signature;
        let mut unknown = 0;
        for i in 0..sig.inputs.len() {
            let Some(j) = (0..(*info).nConstraint).find(|&j| {
                let c = *(*info).aConstraint.add(j as usize);
                c.usable != 0
                    && i32::from(c.op) == sys::SQLITE_INDEX_CONSTRAINT_EQ
                    && c.iColumn == (sig.columns.len() + i) as i32
            }) else {
                return sys::SQLITE_CONSTRAINT;
            };
            let usage = &mut *(*info).aConstraintUsage.add(j as usize);
            usage.argvIndex = i as i32 + 1;
            usage.omit = 1;
            let mut value = ptr::null_mut();
            if sys::sqlite3_vtab_rhs_value(info, j, &mut value) != SQLITE_OK || value.is_null() {
                unknown += 1;
            }
        }
        (*info).idxNum = ((*info).colUsed & ((1u64 << sig.columns.len()) - 1)) as i32;
        (*info).estimatedRows = 16 * (1 + unknown);
        (*info).estimatedCost = 100.0 * (*info).estimatedRows as f64;
    }
    SQLITE_OK
}

/// Worker-local state of one plan loop.
#[repr(C)]
struct Cursor {
    /// Header initialized by SQLite.
    base: sqlite3_vtab_cursor,
    /// Active invocation, reset on every filter.
    scan: Option<Scan>,
}

/// Resources held until the next invocation or close.
struct Scan {
    /// Validated inputs.
    args: Vec<Value>,
    /// Memory retained by inputs.
    _memory: WorkReservation,
    /// Host iterator.
    host: Box<dyn TableCursor>,
    /// Current result and live reservation.
    row: Option<(Vec<Value>, WorkReservation)>,
    /// One-based ordinal.
    ordinal: i64,
}
impl Scan {
    /// Compute a row once, including for repeated column references.
    fn advance(&mut self, ctx: &mut TableContext<'_>) -> Result<()> {
        self.row = None;
        ctx.work().check()?;
        let Some(values) = self.host.next(ctx)? else {
            return ctx.work().check();
        };
        let sig = ctx.module.definition.signature;
        if values.len() != sig.columns.len()
            || !sig
                .columns
                .iter()
                .zip(&values)
                .all(|(col, v)| col.accepts(v))
        {
            return Err(refused());
        }
        let mut size = (values.capacity() * size_of::<Value>()) as u64;
        for value in &values {
            size += match value {
                Value::Text { value, .. } => value.as_bytes().len() as u64,
                Value::Blob { value, .. } => value.len() as u64,
                _ => 8,
            };
        }
        ctx.work().charge_output(size)?;
        self.row = Some((values, ctx.work().reserve(size)?));
        self.ordinal = self.ordinal.checked_add(1).ok_or_else(refused)?;
        Ok(())
    }
}

/// Allocate a cursor without starting the host scan.
unsafe extern "C" fn open(table: *mut sqlite3_vtab, out: *mut *mut sqlite3_vtab_cursor) -> i32 {
    if PRIVATE.get().is_some() {
        return SQLITE_ERROR;
    }
    // SAFETY: SQLite gives a writable slot and keeps table live until close.
    unsafe {
        *out = Box::into_raw(Box::new(Cursor {
            base: sqlite3_vtab_cursor { pVtab: table },
            scan: None,
        }))
        .cast();
    }
    SQLITE_OK
}

/// Release all host resources on every exit path.
unsafe extern "C" fn close(raw: *mut sqlite3_vtab_cursor) -> i32 {
    guarded(|| {
        // SAFETY: SQLite returns the box from open once.
        drop(unsafe { Box::from_raw(raw.cast::<Cursor>()) });
        Ok(())
    })
}

/// Start or restart a bounded invocation.
unsafe extern "C" fn filter(
    raw: *mut sqlite3_vtab_cursor,
    used: i32,
    _plan: *const c_char,
    count: i32,
    args: *mut *mut sys::sqlite3_value,
) -> i32 {
    guarded(|| {
        // SAFETY: SQLite serializes this cursor and keeps the registration
        // and count argument pointers live throughout xFilter.
        let (cursor, mut ctx, ptrs) = unsafe {
            let cursor = &mut *raw.cast::<Cursor>();
            let table = &*cursor.base.pVtab.cast::<Table>();
            let module = &*table.module;
            if count as usize != module.definition.signature.inputs.len() {
                return Err(refused());
            }
            (
                cursor,
                TableContext {
                    module,
                    db: table.db,
                },
                slice::from_raw_parts(args, count as usize),
            )
        };
        cursor.scan = None;
        let work = ctx.work();
        work.check()?;
        // SAFETY: ptrs remains valid during this callback.
        let size = unsafe { input_size(ptrs, work) }? + (ptrs.len() * size_of::<Value>()) as u64;
        work.charge_input(size)?;
        let memory = work.reserve(size)?;
        let def = &ctx.module.definition;
        let mut values = Vec::with_capacity(ptrs.len());
        for (&ptr, col) in ptrs.iter().zip(def.signature.inputs) {
            // SAFETY: SQLite owns this value until xFilter returns.
            let v = unsafe { value_from_sqlite(ptr) };
            // Invalid UTF-8 also decodes to Value::Null. Only a real SQL NULL
            // can satisfy a nullable argument.
            // SAFETY: ptr is a live argument of this callback.
            let null = unsafe { sys::sqlite3_value_type(ptr) == sys::SQLITE_NULL };
            if v.is_null() != null || !col.accepts(&v) {
                return Err(refused());
            }
            values.push(v);
        }
        let host = def.host.open(&mut ctx, &values, used as u32)?;
        let mut scan = Scan {
            host,
            args: values,
            _memory: memory,
            row: None,
            ordinal: 0,
        };
        scan.advance(&mut ctx)?;
        cursor.scan = Some(scan);
        Ok(())
    })
}

/// Advance an active invocation.
unsafe extern "C" fn next(raw: *mut sqlite3_vtab_cursor) -> i32 {
    guarded(|| {
        // SAFETY: the worker has exclusive access to this cursor.
        unsafe {
            let cursor = &mut *raw.cast::<Cursor>();
            let table = &*cursor.base.pVtab.cast::<Table>();
            cursor
                .scan
                .as_mut()
                .ok_or_else(refused)?
                .advance(&mut TableContext {
                    module: &*table.module,
                    db: table.db,
                })
        }
    })
}

/// Report the end of the current scan.
unsafe extern "C" fn eof(raw: *mut sqlite3_vtab_cursor) -> i32 {
    // SAFETY: SQLite keeps the cursor live until xClose.
    i32::from(
        unsafe { &*raw.cast::<Cursor>() }
            .scan
            .as_ref()
            .is_none_or(|s| s.row.is_none()),
    )
}

/// Return a stored value without repeating any lookup.
unsafe extern "C" fn column(
    raw: *mut sqlite3_vtab_cursor,
    out: *mut sys::sqlite3_context,
    i: i32,
) -> i32 {
    guarded(|| {
        // SAFETY: SQLite keeps the cursor and result context live. The
        // result helper asks SQLite to copy any referenced bytes.
        unsafe {
            let scan = (*raw.cast::<Cursor>()).scan.as_ref().ok_or_else(refused)?;
            let (values, _) = scan.row.as_ref().ok_or_else(refused)?;
            let value = values
                .iter()
                .chain(&scan.args)
                .nth(i as usize)
                .ok_or_else(refused)?;
            result_value(out, value);
        }
        Ok(())
    })
}

/// Return the local row ordinal.
unsafe extern "C" fn rowid(raw: *mut sqlite3_vtab_cursor, out: *mut i64) -> i32 {
    // SAFETY: SQLite provides a live cursor and writable rowid slot.
    unsafe {
        *out = (*raw.cast::<Cursor>())
            .scan
            .as_ref()
            .map_or(0, |s| s.ordinal);
    }
    SQLITE_OK
}
