//! A second copy of this crate in one program does not disturb the first.
//!
//! Two versions of forklite in one program link one SQLite, and its list of
//! VFSes finds the one registered last under a name. A second copy cannot be
//! a dependency here, so VFSes of the test stand in for it: they have the
//! names that 0.1.1 registers and that this version gave its own before each
//! copy had a name to itself, and like the VFS of any other copy they know
//! none of the files of this one.
//!
//! One test, because the VFS list is the process's, and each test file is a
//! process of its own: which copy is used first is then for the test to say.

use std::ffi::{CStr, CString, c_int};
use std::ptr;

use forklite::rusqlite::ffi;
use forklite::{Db, Options};

/// `xOpen` of the other copy, for a name that is not in its registry.
unsafe extern "C" fn open_none(
    _vfs: *mut ffi::sqlite3_vfs,
    _name: ffi::sqlite3_filename,
    file: *mut ffi::sqlite3_file,
    _flags: c_int,
    _out_flags: *mut c_int,
) -> c_int {
    // SAFETY: SQLite passes `szOsFile` writable bytes, which start with a
    // `sqlite3_file`. Null methods tell it not to call `xClose`.
    unsafe { (*file).pMethods = ptr::null() };
    ffi::SQLITE_CANTOPEN
}

/// A VFS of the other copy, not registered yet.
fn vfs_of_the_other_copy(name: &str) -> *mut ffi::sqlite3_vfs {
    // SAFETY: a null name asks for the default VFS, which is never freed.
    let default = unsafe { ffi::sqlite3_vfs_find(ptr::null()) };
    assert!(!default.is_null());
    // SAFETY: the VFS is registered, and nothing else in this process
    // changes it. The struct is plain data and is copied whole.
    let mut other = unsafe { *default };
    other.pNext = ptr::null_mut();
    other.zName = CString::new(name).unwrap().into_raw();
    other.xOpen = Some(open_none);
    // SQLite keeps the pointer for the life of the process.
    Box::leak(Box::new(other))
}

/// Registers each of `vfses`, or registers it again, which SQLite allows and
/// which makes it the last one registered.
fn register(vfses: &[*mut ffi::sqlite3_vfs]) {
    for &vfs in vfses {
        // SAFETY: `vfs_of_the_other_copy` made the struct whole and leaked
        // it, and its name.
        assert_eq!(unsafe { ffi::sqlite3_vfs_register(vfs, 0) }, ffi::SQLITE_OK);
    }
}

/// Whether SQLite finds each of `vfses` under its name.
fn are_found(vfses: &[*mut ffi::sqlite3_vfs]) -> bool {
    vfses.iter().all(|&vfs| {
        // SAFETY: the struct was leaked. One field is read, which nothing
        // changes.
        let name = unsafe { (*vfs).zName };
        // SAFETY: the name is a NUL-terminated string that was leaked.
        ptr::eq(unsafe { ffi::sqlite3_vfs_find(name) }, vfs)
    })
}

/// The names of the VFSes of this process.
fn registered() -> Vec<CString> {
    let mut names = Vec::new();
    // SAFETY: a null name asks for the default VFS, the head of the list.
    let mut at = unsafe { ffi::sqlite3_vfs_find(ptr::null()) };
    while !at.is_null() {
        // SAFETY: `at` is in SQLite's list, which nothing changes now.
        let name = unsafe { (*at).zName };
        // SAFETY: the name of a VFS is a NUL-terminated string that lives as
        // long as the VFS does.
        names.push(unsafe { CStr::from_ptr(name) }.to_owned());
        // SAFETY: as for the name.
        at = unsafe { (*at).pNext };
    }
    names
}

/// Writes, reads and forks on a new database, each on a new connection, and
/// with a quota on the VFS of a slot.
fn use_a_database(quota_pages: Option<u64>) {
    let db = Db::new(Options { quota_pages, pool_size: 0, ..Options::default() }).unwrap();
    let (_, made) = db
        .head()
        .apply(|tx| tx.execute_batch("CREATE TABLE t(a); INSERT INTO t VALUES ('ours')"))
        .unwrap();
    let sql = "SELECT a FROM t";
    let read: String = made.read(|conn| conn.query_row(sql, [], |row| row.get(0))).unwrap();
    assert_eq!(read, "ours");
    let fork = made.fork().unwrap();
    let forked: String = fork.conn().query_row(sql, [], |row| row.get(0)).unwrap();
    assert_eq!(forked, "ours");
}

#[test]
fn each_copy_finds_its_own_vfs_whichever_was_used_first() {
    let mut names = vec!["forklite".to_owned()];
    // The number in the name of the VFS of a slot counts the connections
    // too. Far fewer than these are opened here.
    names.extend((1..=100).map(|id| format!("forklite-budget-{id}")));
    let other: Vec<_> = names.iter().map(|name| vfs_of_the_other_copy(name)).collect();

    // The other copy is used first, then this one. The other must still
    // find its own.
    register(&other);
    let before = registered().len();
    use_a_database(None);
    use_a_database(Some(100));
    assert!(are_found(&other), "the other copy opens its files on a VFS of ours");
    let ours = registered().len() - before;
    assert_eq!(ours, 2, "the VFS of the library, and that of one slot");

    // The other copy is used last. This one still opens its connections.
    register(&other);
    use_a_database(None);
    use_a_database(Some(100));
    assert_eq!(registered().len() - before, ours, "nothing was registered again");
}
