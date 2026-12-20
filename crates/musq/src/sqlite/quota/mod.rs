//! SQLite sends temporary tables, journals, transient indexes and external
//! sorts to xOpen when temp_store is FILE. Neither temp.max_page_count nor a
//! per-file limit bounds all of those writes.
//!
//! Register one nondefault VFS for the process. It holds no connection data.
//! Each dedicated connection thread installs a budget before sqlite3_open_v2
//! and disables SQLite helper threads. Anonymous files own a reference to
//! that budget. A missing owner fails closed.
//!
//! This bounds backing storage, not all SQLite heap allocations. SQLite can
//! cache pages, hold a run of sort keys in memory and buffer a statement
//! journal before opening a file. Page cache settings, the value limit and
//! the instruction budget still apply independently.

mod file;
mod storage;
#[cfg(test)]
mod tests;

use std::{
    cell::OnceCell,
    ffi::{CStr, c_char, c_int},
    ptr,
    sync::OnceLock,
};

use libsqlite3_sys::{
    SQLITE_CANTOPEN, SQLITE_ERROR, SQLITE_IOERR_ACCESS, SQLITE_IOERR_DELETE, SQLITE_OK,
    SQLITE_OPEN_DELETEONCLOSE, SQLITE_OPEN_MAIN_DB, SQLITE_OPEN_MAIN_JOURNAL,
    SQLITE_OPEN_SUBJOURNAL, SQLITE_OPEN_TEMP_DB, SQLITE_OPEN_TEMP_JOURNAL,
    SQLITE_OPEN_TRANSIENT_DB, SQLITE_OPEN_WAL, sqlite3_compileoption_used, sqlite3_file,
    sqlite3_vfs, sqlite3_vfs_find, sqlite3_vfs_register,
};

use crate::{SandboxWork, database::PinnedFile};

/// This connection can create only anonymous temporary files unless it
/// also owns a specific writable main database and its journal names.
struct Owner {
    /// Budget for anonymous temporary files.
    work: SandboxWork,
    /// The only writable database on this thread.
    writer: Option<PinnedFile>,
}

/// Only explicitly selected connections use this driver.
const NAME: &CStr = c"musq-private";

thread_local! {
    /// A worker opens one connection and exits after it closes.
    static OWNER: OnceCell<Owner> = const { OnceCell::new() };
}

/// Install once on the dedicated thread. Do not share an owner across
/// connections.
pub(super) fn install(work: SandboxWork, writer: Option<PinnedFile>) -> Option<&'static CStr> {
    static REGISTERED: OnceLock<bool> = OnceLock::new();
    if !REGISTERED.get_or_init(register) {
        return None;
    }
    OWNER
        .try_with(|cell| cell.set(Owner { work, writer }).ok())
        .ok()
        .flatten()?;
    Some(NAME)
}

/// Retain only the built-in platform driver, whose storage belongs to SQLite.
fn register() -> bool {
    let native = if cfg!(windows) { c"win32" } else { c"unix" };
    // SAFETY: the names are static C strings. The platform driver lives
    // throughout SQLite's lifetime. Read no fields that registration mutates.
    let parent = unsafe { sqlite3_vfs_find(native.as_ptr()) };
    if parent.is_null() {
        return false;
    }
    // SAFETY: these pointers are static C strings. TEMP_STORE=3 ignores FILE.
    if unsafe {
        !sqlite3_vfs_find(NAME.as_ptr()).is_null()
            || ![c"TEMP_STORE=0", c"TEMP_STORE=1", c"TEMP_STORE=2"]
                .iter()
                .any(|mode| sqlite3_compileoption_used(mode.as_ptr()) != 0)
    } {
        return false;
    }
    // SAFETY: both fields are immutable after SQLite registers the native VFS.
    let (size, path) = unsafe { ((*parent).szOsFile, (*parent).mxPathname) };
    let vfs = Box::new(sqlite3_vfs {
        iVersion: 1,
        szOsFile: size.max(size_of::<file::File>() as i32),
        mxPathname: path,
        pNext: ptr::null_mut(),
        zName: NAME.as_ptr(),
        pAppData: parent.cast(),
        xOpen: Some(open),
        xDelete: Some(delete),
        xAccess: Some(access),
        xFullPathname: Some(full_path),
        xDlOpen: None,
        xDlError: None,
        xDlSym: None,
        xDlClose: None,
        xRandomness: Some(randomness),
        xSleep: Some(sleep),
        xCurrentTime: Some(current_time),
        xGetLastError: None,
        xCurrentTimeInt64: None,
        xSetSystemCall: None,
        xGetSystemCall: None,
        xNextSystemCall: None,
    });
    // SAFETY: SQLite retains this allocation. The table contains only
    // process-lifetime pointers. Never unregister or replace the default.
    unsafe { sqlite3_vfs_register(Box::into_raw(vfs), 0) == SQLITE_OK }
}

/// SQLite supplies a writable buffer of at least szOsFile bytes. Named
/// temporary files must never fall through to native file creation.
unsafe extern "C" fn open(
    vfs: *mut sqlite3_vfs,
    name: *const c_char,
    file: *mut sqlite3_file,
    flags: c_int,
    output: *mut c_int,
) -> c_int {
    const TEMP: i32 = SQLITE_OPEN_TEMP_DB
        | SQLITE_OPEN_TEMP_JOURNAL
        | SQLITE_OPEN_TRANSIENT_DB
        | SQLITE_OPEN_SUBJOURNAL
        | SQLITE_OPEN_DELETEONCLOSE;
    // SAFETY: xOpen must leave pMethods null on failure.
    unsafe { (*file).pMethods = ptr::null() };
    let Ok(Some(owner)) = OWNER.try_with(|cell| cell.get().map(|owner| owner.work.clone())) else {
        return SQLITE_CANTOPEN;
    };
    if flags & TEMP != 0 {
        if !name.is_null() || flags & SQLITE_OPEN_DELETEONCLOSE == 0 {
            return SQLITE_CANTOPEN;
        }
        // SAFETY: the caller supplied an aligned, writable file buffer.
        unsafe {
            file.cast::<file::File>().write(file::File::new(owner));
            if !output.is_null() {
                *output = flags;
            }
        }
        return SQLITE_OK;
    }
    if name.is_null()
        || flags & (SQLITE_OPEN_MAIN_DB | SQLITE_OPEN_MAIN_JOURNAL | SQLITE_OPEN_WAL) == 0
    {
        return SQLITE_CANTOPEN;
    }
    // SAFETY: a non-null SQLite filename is a terminated string during xOpen.
    if !permits(unsafe { CStr::from_ptr(name) }, Named::Open(flags)) {
        return SQLITE_CANTOPEN;
    }
    // SAFETY: the native file fits szOsFile. Forward the original arguments.
    unsafe {
        let parent = (*vfs).pAppData.cast::<sqlite3_vfs>();
        match (*parent).xOpen {
            Some(f) => f(parent, name, file, flags, output),
            None => SQLITE_CANTOPEN,
        }
    }
}

/// Operations SQLite can request on a named entry.
#[derive(Clone, Copy)]
enum Named {
    /// Open with the SQLite file role in the flags.
    Open(c_int),
    /// Check whether the entry exists.
    Access,
    /// Remove a journal when a writer finishes.
    Delete,
}

/// An untrusted rollback journal can refer to a different super-journal.
/// Restrict probes, opens and removals to the exact names of this writer.
fn permits(name: &CStr, operation: Named) -> bool {
    OWNER
        .try_with(|cell| {
            let Some(owner) = cell.get() else {
                return false;
            };
            let Some(writer) = &owner.writer else {
                return !matches!(operation, Named::Delete);
            };
            let main = writer.canonical_path().as_os_str().as_encoded_bytes();
            let role = match name.to_bytes().strip_prefix(main) {
                Some(b"") => SQLITE_OPEN_MAIN_DB,
                Some(b"-journal") => SQLITE_OPEN_MAIN_JOURNAL,
                Some(b"-wal") => SQLITE_OPEN_WAL,
                _ => return false,
            };
            let allowed = match operation {
                Named::Open(flags) => flags & role != 0,
                Named::Access => true,
                Named::Delete => role != SQLITE_OPEN_MAIN_DB,
            };
            allowed && writer.verify_writer().is_ok()
        })
        .unwrap_or(false)
}

/// Readers never remove named entries. A writer can retire its own journal.
unsafe extern "C" fn delete(vfs: *mut sqlite3_vfs, name: *const c_char, sync: c_int) -> c_int {
    // SAFETY: a non-null SQLite filename is terminated during xDelete.
    if name.is_null() || !permits(unsafe { CStr::from_ptr(name) }, Named::Delete) {
        return SQLITE_IOERR_DELETE;
    }
    // SAFETY: registration retains the platform VFS. Forward unchanged
    // arguments.
    unsafe {
        let parent = (*vfs).pAppData.cast::<sqlite3_vfs>();
        (*parent)
            .xDelete
            .map_or(SQLITE_IOERR_DELETE, |f| f(parent, name, sync))
    }
}

/// Delegate named file access checks.
unsafe extern "C" fn access(
    vfs: *mut sqlite3_vfs,
    name: *const c_char,
    flags: c_int,
    out: *mut c_int,
) -> c_int {
    // SAFETY: a non-null SQLite filename is terminated during xAccess.
    if name.is_null() || !permits(unsafe { CStr::from_ptr(name) }, Named::Access) {
        return SQLITE_IOERR_ACCESS;
    }
    // SAFETY: registration retains the native driver. Forward unchanged
    // arguments.
    unsafe {
        let parent = (*vfs).pAppData.cast::<sqlite3_vfs>();
        match (*parent).xAccess {
            Some(f) => f(parent, name, flags, out),
            None => SQLITE_IOERR_ACCESS,
        }
    }
}

/// Keep native filename handling for the source.
unsafe extern "C" fn full_path(
    vfs: *mut sqlite3_vfs,
    name: *const c_char,
    size: c_int,
    out: *mut c_char,
) -> c_int {
    // SAFETY: registration retains the native driver. Forward unchanged
    // arguments.
    unsafe {
        let parent = (*vfs).pAppData.cast::<sqlite3_vfs>();
        match (*parent).xFullPathname {
            Some(f) => f(parent, name, size, out),
            None => SQLITE_CANTOPEN,
        }
    }
}

/// Use the native source of random bytes.
unsafe extern "C" fn randomness(vfs: *mut sqlite3_vfs, size: c_int, out: *mut c_char) -> c_int {
    // SAFETY: registration retains the native driver. Forward unchanged
    // arguments.
    unsafe {
        let parent = (*vfs).pAppData.cast::<sqlite3_vfs>();
        (*parent).xRandomness.map_or(0, |f| f(parent, size, out))
    }
}

/// Preserve the native busy handler wait.
unsafe extern "C" fn sleep(vfs: *mut sqlite3_vfs, micros: c_int) -> c_int {
    // SAFETY: registration retains the native driver. Forward unchanged
    // arguments.
    unsafe {
        let parent = (*vfs).pAppData.cast::<sqlite3_vfs>();
        (*parent).xSleep.map_or(0, |f| f(parent, micros))
    }
}

/// Preserve the native Julian date.
unsafe extern "C" fn current_time(vfs: *mut sqlite3_vfs, out: *mut f64) -> c_int {
    // SAFETY: registration retains the native driver. Forward unchanged
    // arguments.
    unsafe {
        let parent = (*vfs).pAppData.cast::<sqlite3_vfs>();
        (*parent)
            .xCurrentTime
            .map_or(SQLITE_ERROR, |f| f(parent, out))
    }
}
