//! Calls on a connection that rusqlite does not offer.
//!
//! Each function borrows the [`Connection`] for one call into SQLite and
//! leaves it in a state rusqlite expects, whenever it is called. That is why
//! they are safe functions. `Connection` is not `Sync`, so the borrow also
//! means no other thread is using the handle.

use std::ffi::{c_int, c_void};
use std::ptr;

use rusqlite::{Connection, ffi};

/// Turns the lookaside allocator of `conn` off.
///
/// It has an effect only on a connection that has not allocated from
/// lookaside yet, which in practice means one that has run no statement.
/// On any other, SQLite refuses with `SQLITE_BUSY` and changes nothing.
pub(crate) fn disable_lookaside(conn: &Connection) {
    // SAFETY: the raw handle goes to the one call below and is not kept.
    let handle = unsafe { conn.handle() };
    // SAFETY: the handle is valid for the life of `conn`. The arguments are
    // the three SQLITE_DBCONFIG_LOOKASIDE takes: a null buffer with zero
    // slots of zero bytes disables lookaside.
    unsafe {
        ffi::sqlite3_db_config(
            handle,
            ffi::SQLITE_DBCONFIG_LOOKASIDE,
            ptr::null_mut::<c_void>(),
            0 as c_int,
            0 as c_int,
        );
    }
}

/// Whether `conn` has a database attached beside `main` and `temp`.
pub(crate) fn has_attached_database(conn: &Connection) -> bool {
    // SAFETY: the raw handle goes to the one call below, which reads a name
    // and changes nothing.
    let handle = unsafe { conn.handle() };
    // SAFETY: the handle is valid for the life of `conn`. Index 0 is `main`,
    // 1 is `temp` and 2 is the first attached database; null means there is
    // none. The string is not read.
    let name = unsafe { ffi::sqlite3_db_name(handle, 2) };
    !name.is_null()
}

/// Asks SQLite to drop every page `conn` has cached for `main`, and returns
/// SQLite's result code.
///
/// SQLite purges the cache only when the connection has no transaction open
/// on `main`; with one open the call does nothing and still returns
/// `SQLITE_OK`. The caller decides whether that matters.
pub(crate) fn reset_page_cache(conn: &Connection) -> c_int {
    // SAFETY: the raw handle goes to the one call below, which leaves the
    // connection usable.
    let handle = unsafe { conn.handle() };
    // SAFETY: the handle is valid for the life of `conn`, the name is a
    // NUL-terminated string and this opcode takes no argument.
    unsafe {
        ffi::sqlite3_file_control(
            handle,
            c"main".as_ptr(),
            ffi::SQLITE_FCNTL_RESET_CACHE,
            ptr::null_mut(),
        )
    }
}

/// Sets the value `last_insert_rowid` reports on `conn` back to zero.
pub(crate) fn clear_last_insert_rowid(conn: &Connection) {
    // SAFETY: the raw handle goes to the one call below, which only stores
    // a number.
    let handle = unsafe { conn.handle() };
    // SAFETY: the handle is valid for the life of `conn`.
    unsafe { ffi::sqlite3_set_last_insert_rowid(handle, 0) };
}
