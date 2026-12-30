//! The VFS, given to a SQLite that this crate is not linked with.
//!
//! A program can hold two SQLites: the one this crate brings, and one of its
//! own, as Python has under its module `sqlite3`. A connection of the second
//! can have a file of this crate as its database, because a VFS is a table of
//! C callbacks and those of [`vfs`] call no SQLite. What the second one has to
//! be told is that the VFS is there.
//!
//! It is told as SQLite is told of any extension. The program has it load the
//! library that this crate is in, SQLite calls [`forklite_host_init`] with a
//! table of its own functions, and two of those register the VFS. No other
//! function of that SQLite is called, and none of the one this crate brings.

use std::ffi::{c_char, c_int, c_void};
use std::ptr;

use parking_lot::Mutex;
use rusqlite::ffi;

use super::vfs;

type Find = unsafe extern "C" fn(*const c_char) -> *mut ffi::sqlite3_vfs;
type Register = unsafe extern "C" fn(*mut ffi::sqlite3_vfs, c_int) -> c_int;

/// Where `vfs_find` and `vfs_register` are in `sqlite3_api_routines`, the
/// table SQLite gives an extension: how many pointers come before each. The
/// table is pointers to functions and nothing else, and SQLite only ever adds
/// to its end (sqlite3ext.h). Both have been in it since 3.5.0. The bindings
/// have no fields for it but under a feature that takes the bundled SQLite
/// away.
const VFS_FIND: usize = 141;
const VFS_REGISTER: usize = 142;

/// What SQLite calls when it loads the library as an extension. After it, a
/// connection of that SQLite can open a file by a name `vfs::publish` gave,
/// on the VFS `vfs::host_name` names.
///
/// The library stays loaded for as long as the process lives, as that SQLite
/// keeps pointers into it.
///
/// It has a name for the linker only with the feature `host-sqlite`: two
/// copies of this crate in one program would each have one.
///
/// # Safety
/// To be called by SQLite alone, as the entry point of an extension. The
/// default VFS of that SQLite lasts as long as it is loaded: those SQLite
/// brings are statics, and one that a program made the default is not to be
/// freed.
#[cfg_attr(feature = "host-sqlite", unsafe(no_mangle))]
#[cfg_attr(
    not(any(feature = "host-sqlite", test)),
    expect(dead_code, reason = "SQLite calls it by its name, which only the feature gives it")
)]
pub(crate) unsafe extern "C" fn forklite_host_init(
    _conn: *mut ffi::sqlite3,
    _message: *mut *mut c_char,
    api: *const ffi::sqlite3_api_routines,
) -> c_int {
    if api.is_null() {
        return ffi::SQLITE_ERROR;
    }
    let table = api.cast::<*const c_void>();
    // SAFETY: SQLite passes its table, which has more pointers than this.
    let find = unsafe { table.add(VFS_FIND) };
    // SAFETY: the pointer is to that entry: a pointer to a function, or null.
    // It is read alone, since the table of an older SQLite is shorter than
    // that of a newer one.
    let find = unsafe { find.cast::<Option<Find>>().read() };
    // SAFETY: as for `vfs_find`.
    let register = unsafe { table.add(VFS_REGISTER) };
    // SAFETY: as for `vfs_find`.
    let register = unsafe { register.cast::<Option<Register>>().read() };
    let (Some(find), Some(register)) = (find, register) else {
        return ffi::SQLITE_ERROR;
    };
    // SAFETY: the two are from one table, so of one SQLite, and it is loaded:
    // it is what called this. Of its default VFS the caller answers.
    match unsafe { give(find, register) } {
        ffi::SQLITE_OK => ffi::SQLITE_OK_LOAD_PERMANENTLY,
        rc => rc,
    }
}

/// Registers the VFS with the SQLite that `find` and `register` are of, if it
/// does not have it yet. Returns that SQLite's result code.
///
/// # Safety
/// They are `sqlite3_vfs_find` and `sqlite3_vfs_register` of one SQLite, which
/// stays loaded until this returns, and whose default VFS lasts as long as it
/// is loaded. It may be unloaded later: what it was given
/// points into it, and nobody else ever uses that.
unsafe fn give(find: Find, register: Register) -> c_int {
    /// Held from the look to the registration: of two threads that load the
    /// extension at once, one registers it.
    static ONE_AT_A_TIME: Mutex<()> = Mutex::new(());
    let _one = ONE_AT_A_TIME.lock();
    // SAFETY: the name is a NUL-terminated string.
    let known = unsafe { find(vfs::host_name().as_ptr()) };
    if !known.is_null() {
        return ffi::SQLITE_OK;
    }
    // SAFETY: a null name asks for the default VFS.
    let default_vfs = unsafe { find(ptr::null()) };
    // SAFETY: it is null, or the default VFS of the SQLite that the struct is
    // registered with below and nowhere else. It lasts, as said above.
    let Some(vfs) = (unsafe { vfs::for_host(default_vfs) }) else {
        return ffi::SQLITE_ERROR;
    };
    // SAFETY: the struct is whole, is never freed, and nothing else has it.
    unsafe { register(vfs, 0) }
}

#[cfg(test)]
mod tests {
    //! With the SQLite this crate brings in the place of the other one. That
    //! the entries of the table are where they are said to be is for the
    //! tests of the Python package, where the table is that of a real host.

    use super::*;

    #[test]
    #[cfg_attr(miri, ignore = "runs SQLite")]
    fn the_vfs_is_registered_once_and_under_a_name_of_its_own() {
        let mut table = [ptr::null::<c_void>(); VFS_REGISTER + 1];
        let load = |table: &[*const c_void]| {
            // SAFETY: the table is as long as what the function reads of it,
            // and an entry is null or the function that belongs there.
            unsafe { forklite_host_init(ptr::null_mut(), ptr::null_mut(), table.as_ptr().cast()) }
        };
        assert_eq!(load(&table), ffi::SQLITE_ERROR, "no functions in the table");

        table[VFS_FIND] = ffi::sqlite3_vfs_find as *const c_void;
        table[VFS_REGISTER] = ffi::sqlite3_vfs_register as *const c_void;
        assert_eq!(load(&table), ffi::SQLITE_OK_LOAD_PERMANENTLY);
        // SAFETY: the name is a NUL-terminated string.
        let first = unsafe { ffi::sqlite3_vfs_find(vfs::host_name().as_ptr()) };
        assert!(!first.is_null());
        assert_ne!(vfs::host_name(), vfs::name());

        assert_eq!(load(&table), ffi::SQLITE_OK_LOAD_PERMANENTLY);
        // SAFETY: as above.
        let again = unsafe { ffi::sqlite3_vfs_find(vfs::host_name().as_ptr()) };
        assert_eq!(first, again);
    }

    #[test]
    fn no_table_is_an_error() {
        // SAFETY: the function looks at the pointer first, and null is one it
        // expects.
        let rc = unsafe { forklite_host_init(ptr::null_mut(), ptr::null_mut(), ptr::null()) };
        assert_eq!(rc, ffi::SQLITE_ERROR);
    }
}
