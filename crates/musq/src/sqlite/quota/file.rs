//! SQLite v1 file methods for private storage. No durable writes, shared
//! locks or mmap accesses are possible on these files.

use std::{
    ffi::{c_int, c_void},
    ptr, slice,
};

use libsqlite3_sys::{
    SQLITE_IOERR_READ, SQLITE_IOERR_SHORT_READ, SQLITE_IOERR_TRUNCATE, SQLITE_IOERR_WRITE,
    SQLITE_NOTFOUND, SQLITE_OK, sqlite3_file, sqlite3_io_methods,
};

use super::storage::Storage;
use crate::SandboxWork;

/// xOpen places this header at the start of SQLite's buffer.
#[repr(C)]
pub(super) struct File {
    /// SQLite reads the method table before any callback.
    header: sqlite3_file,
    /// Dropped exactly once at xClose.
    storage: Storage,
}

impl File {
    /// The method table stays valid for the life of the process.
    pub(super) fn new(quota: SandboxWork) -> Self {
        Self {
            header: sqlite3_file { pMethods: &METHODS },
            storage: Storage::new(quota),
        }
    }
}

/// Version 1 excludes shared memory and mapped reads.
static METHODS: sqlite3_io_methods = sqlite3_io_methods {
    iVersion: 1,
    xClose: Some(close),
    xRead: Some(read),
    xWrite: Some(write),
    xTruncate: Some(truncate),
    xFileSize: Some(size),
    xSync: Some(noop),
    xLock: Some(noop),
    xUnlock: Some(noop),
    xCheckReservedLock: Some(reserved),
    xFileControl: Some(control),
    xSectorSize: Some(sector),
    xDeviceCharacteristics: Some(device),
    xShmMap: None,
    xShmLock: None,
    xShmBarrier: None,
    xShmUnmap: None,
    xFetch: None,
    xUnfetch: None,
};

/// Return storage to the shared budget without freeing SQLite's buffer.
unsafe extern "C" fn close(file: *mut sqlite3_file) -> c_int {
    // SAFETY: SQLite closes a successfully opened file once. The header
    // stays in its buffer after the storage drops.
    unsafe {
        (*file).pMethods = ptr::null();
        ptr::drop_in_place(file.cast::<File>());
    }
    SQLITE_OK
}

/// Zero-fill the tail on short reads as SQLite requires.
unsafe extern "C" fn read(
    file: *mut sqlite3_file,
    out: *mut c_void,
    len: c_int,
    offset: i64,
) -> c_int {
    let (Ok(offset), Ok(len)) = (usize::try_from(offset), usize::try_from(len)) else {
        return SQLITE_IOERR_READ;
    };
    if len == 0 {
        return SQLITE_OK;
    }
    // SAFETY: SQLite owns this open file and gives xRead an exclusive
    // output buffer of len bytes. Initialize it before making a slice.
    let copied = unsafe {
        ptr::write_bytes(out.cast::<u8>(), 0, len);
        let buffer = slice::from_raw_parts_mut(out.cast::<u8>(), len);
        (*file.cast::<File>()).storage.read(offset, buffer)
    };
    if copied == len {
        SQLITE_OK
    } else {
        SQLITE_IOERR_SHORT_READ
    }
}

/// An over-quota write leaves both the file and its end unchanged.
unsafe extern "C" fn write(
    file: *mut sqlite3_file,
    data: *const c_void,
    len: c_int,
    offset: i64,
) -> c_int {
    let (Ok(start), Ok(count)) = (usize::try_from(offset), usize::try_from(len)) else {
        return SQLITE_IOERR_WRITE;
    };
    if offset.checked_add(i64::from(len)).is_none() {
        return SQLITE_IOERR_WRITE;
    }
    if count == 0 {
        return SQLITE_OK;
    }
    // SAFETY: SQLite serializes file access and supplies count bytes of input.
    let result = unsafe {
        let input = slice::from_raw_parts(data.cast::<u8>(), count);
        (*file.cast::<File>()).storage.write(start, input)
    };
    result.err().unwrap_or(SQLITE_OK)
}

/// Charge extensions and release blocks on shrink.
unsafe extern "C" fn truncate(file: *mut sqlite3_file, len: i64) -> c_int {
    let Ok(len) = usize::try_from(len) else {
        return SQLITE_IOERR_TRUNCATE;
    };
    // SAFETY: SQLite holds this file open and grants exclusive access.
    unsafe { (*file.cast::<File>()).storage.resize(len) }
        .err()
        .unwrap_or(SQLITE_OK)
}

/// Expose logical size, independent of block reservations.
unsafe extern "C" fn size(file: *mut sqlite3_file, out: *mut i64) -> c_int {
    // SAFETY: SQLite provides one writable integer for this open file.
    unsafe { *out = (*file.cast::<File>()).storage.len as i64 };
    SQLITE_OK
}

/// No other reader can see this file.
unsafe extern "C" fn reserved(_: *mut sqlite3_file, out: *mut c_int) -> c_int {
    // SAFETY: SQLite provides one writable integer.
    unsafe { *out = 0 };
    SQLITE_OK
}

/// Neither lock changes nor sync need work for private memory.
unsafe extern "C" fn noop(_: *mut sqlite3_file, _: c_int) -> c_int {
    SQLITE_OK
}

/// Decline preallocation hints, shared state and other optional controls.
unsafe extern "C" fn control(_: *mut sqlite3_file, _: c_int, _: *mut c_void) -> c_int {
    SQLITE_NOTFOUND
}

/// Use the ordinary SQLite page size.
unsafe extern "C" fn sector(_: *mut sqlite3_file) -> c_int {
    4096
}

/// No optional device guarantees.
unsafe extern "C" fn device(_: *mut sqlite3_file) -> c_int {
    0
}
