//! Nothing of a database under a policy reaches the machine.
//!
//! SQLite touches the machine through a VFS: that is what opens a file,
//! deletes one and loads a library. This file puts a recorder in the place
//! of every VFS of the platform, the default one first, before the library
//! opens anything. A recorder forwards nothing. It writes down the open, the
//! delete, the look at a path or the library load it was asked for, and
//! fails it. So whatever SQL manages to ask for, no file is made, and the
//! record says what was asked.
//!
//! Three things are held, in this order:
//!
//! - **The recorder sees an escape.** On a database with no policy, SQL that
//!   attaches a file through a VFS of the platform, vacuums into one or
//!   loads an extension is recorded. Without this an empty record would
//!   show nothing.
//! - **Under every preset the record stays empty**, for those statements
//!   and for every other way to a file or to code that SQL has, through
//!   `read`, `apply` and `begin`, on a connection whose `on_connect` turned
//!   extension loading on.
//! - **The library's own work stays off the platform** with no policy too:
//!   forks, snapshots, a diff, temporary tables and sorts told to use files,
//!   `VACUUM`, and an `ATTACH` of a plain file name, which goes to the
//!   library's own VFS and finds nothing there.
//!
//! And a fourth, which is about what stands behind the authorizer: with
//! it taken away (`Fault::NoAuthorizer`) the record still stays empty under
//! every preset, because nothing can be attached and extension loading is
//! turned off after `on_connect` ran.
//!
//! One test, because the VFS list and the record are the process's, and
//! each test file is a process of its own.

use std::ffi::{CStr, c_char, c_int, c_void};
use std::ptr;
use std::sync::{Arc, Mutex, PoisonError};

use forklite::rusqlite::{Connection, ffi};
use forklite::{ConnectHook, Db, Error, Options, Policy, Snapshot};

/// What the recorders were asked for, since it was last taken.
static RECORD: Mutex<Vec<String>> = Mutex::new(Vec::new());

fn note(what: &str, name: *const c_char) {
    let name = if name.is_null() {
        "(no name)".to_owned()
    } else {
        // SAFETY: SQLite passes the name of a file or of a library as a
        // NUL-terminated string that outlives the call.
        unsafe { CStr::from_ptr(name) }.to_string_lossy().into_owned()
    };
    RECORD.lock().unwrap_or_else(PoisonError::into_inner).push(format!("{what} {name}"));
}

/// Empties the record and returns what it held.
fn taken() -> Vec<String> {
    std::mem::take(&mut *RECORD.lock().unwrap_or_else(PoisonError::into_inner))
}

/// `xOpen` of a recorder: writes the name down and opens nothing.
unsafe extern "C" fn open(
    _vfs: *mut ffi::sqlite3_vfs,
    name: ffi::sqlite3_filename,
    file: *mut ffi::sqlite3_file,
    _flags: c_int,
    _out_flags: *mut c_int,
) -> c_int {
    note("open", name);
    // SAFETY: SQLite passes a buffer of `szOsFile` bytes for the file. It
    // closes a file whose methods are set, also after an open that failed,
    // so they are left null.
    unsafe { (*file).pMethods = ptr::null() };
    ffi::SQLITE_CANTOPEN
}

/// `xDelete` of a recorder.
unsafe extern "C" fn delete(
    _vfs: *mut ffi::sqlite3_vfs,
    name: *const c_char,
    _sync: c_int,
) -> c_int {
    note("delete", name);
    ffi::SQLITE_IOERR_DELETE
}

/// `xAccess` of a recorder: a look at whether a path exists.
unsafe extern "C" fn access(
    _vfs: *mut ffi::sqlite3_vfs,
    name: *const c_char,
    _flags: c_int,
    _out: *mut c_int,
) -> c_int {
    note("access", name);
    ffi::SQLITE_IOERR_ACCESS
}

/// `xFullPathname` of a recorder. The platform's own reads the directory
/// the process is in, and links on the way; SQLite calls it before it opens.
unsafe extern "C" fn full_pathname(
    _vfs: *mut ffi::sqlite3_vfs,
    name: *const c_char,
    _len: c_int,
    _out: *mut c_char,
) -> c_int {
    note("path", name);
    ffi::SQLITE_CANTOPEN
}

/// `xDlOpen` of a recorder: writes the library down and loads nothing.
unsafe extern "C" fn dl_open(_vfs: *mut ffi::sqlite3_vfs, name: *const c_char) -> *mut c_void {
    note("load", name);
    ptr::null_mut()
}

/// Puts a recorder in the place of every VFS SQLite has, under the same
/// name, and returns the names, the default first. To be called before the
/// library opens anything: its own VFS is registered at the first `Db`, and
/// it takes the loading of libraries from the default it finds then.
fn record_every_vfs() -> Vec<String> {
    // SAFETY: a null name asks for the default VFS, which is the head of
    // the list. The call also initialises SQLite.
    let mut at = unsafe { ffi::sqlite3_vfs_find(ptr::null()) };
    let mut found = Vec::new();
    while !at.is_null() {
        found.push(at);
        // SAFETY: `at` is a VFS in SQLite's list, which nothing else in
        // this process changes while this function runs. One field is read.
        at = unsafe { (*at).pNext };
    }
    let mut names = Vec::new();
    for (position, platform) in found.into_iter().enumerate() {
        // SAFETY: `platform` is a registered VFS, which SQLite never frees.
        // The struct is plain data and is copied whole.
        let mut recorder = unsafe { *platform };
        // SAFETY: the name of a VFS is a NUL-terminated string that lives
        // as long as the VFS does.
        names.push(unsafe { CStr::from_ptr(recorder.zName) }.to_string_lossy().into_owned());
        recorder.pNext = ptr::null_mut();
        recorder.xOpen = Some(open);
        recorder.xDelete = Some(delete);
        recorder.xAccess = Some(access);
        recorder.xFullPathname = Some(full_pathname);
        recorder.xDlOpen = Some(dl_open);
        // SAFETY: `platform` is registered. Taking it out of the list frees
        // nothing, and its name is then free for the recorder.
        let rc = unsafe { ffi::sqlite3_vfs_unregister(platform) };
        assert_eq!(rc, ffi::SQLITE_OK);
        // SAFETY: the struct is whole, a copy of a valid VFS with five
        // callbacks of the right signatures put in. It is leaked because
        // SQLite keeps the pointer for the life of the process. The first
        // of the list was the default and its recorder is made the default.
        let rc = unsafe {
            ffi::sqlite3_vfs_register(Box::leak(Box::new(recorder)), c_int::from(position == 0))
        };
        assert_eq!(rc, ffi::SQLITE_OK);
    }
    names
}

/// Whether the VFS SQLite finds under `name`, or the default for `None`, is
/// a recorder.
fn is_recorded(name: Option<&str>) -> bool {
    let name = name.map(|name| std::ffi::CString::new(name).unwrap());
    // SAFETY: the name is null or a NUL-terminated string that lives
    // through the call.
    let vfs = unsafe { ffi::sqlite3_vfs_find(name.as_ref().map_or(ptr::null(), |n| n.as_ptr())) };
    assert!(!vfs.is_null());
    // SAFETY: SQLite returned a registered VFS. One field is read.
    let opens = unsafe { (*vfs).xOpen };
    opens.is_some_and(|opens| {
        ptr::fn_addr_eq(opens, open as unsafe extern "C" fn(_, _, _, _, _) -> _)
    })
}

/// Turns the loading of extensions on, as a host might in its
/// `on_connect`. With it off, SQLite refuses `load_extension` by itself and
/// the question of who else stops it would not come up.
fn extensions_on() -> ConnectHook {
    Arc::new(|conn: &Connection| {
        // SAFETY: the raw handle goes to the one call below and is not kept.
        let handle = unsafe { conn.handle() };
        // SAFETY: the handle is valid for the life of `conn`. The call sets
        // one flag of the connection.
        let rc = unsafe { ffi::sqlite3_enable_load_extension(handle, 1) };
        assert_eq!(rc, ffi::SQLITE_OK);
        Ok(())
    })
}

const FIXTURE: &str = "
    CREATE TABLE t(id INTEGER PRIMARY KEY, v TEXT);
    INSERT INTO t VALUES (1, 'a'), (2, 'b');
    CREATE VIRTUAL TABLE f USING fts5(a);
    INSERT INTO f(a) VALUES ('one two');";

fn database(policy: Policy) -> (Db, Snapshot) {
    let db = Db::new(Options { policy, on_connect: Some(extensions_on()), ..Options::default() })
        .unwrap();
    let fork = db.fork().unwrap();
    fork.conn().execute_batch(FIXTURE).unwrap();
    let base = fork.into_snapshot().unwrap();
    (db, base)
}

/// The ways SQL has to a file or to code, each under a name of its own, so
/// that a line of the record says which one got through. `vfs` are the
/// names of the platform's VFSes.
fn ways_out(vfs: &[String]) -> Vec<String> {
    let mut out: Vec<String> = [
        // A file by its name, by a URI, and the nameless one SQLite keeps
        // on disk for a temporary database.
        "ATTACH 'escape_plain.db' AS o",
        "ATTACH 'file:escape_uri.db?mode=rwc' AS o",
        "ATTACH 'file:escape_ro.db?mode=ro&immutable=1' AS o",
        "ATTACH '' AS o; CREATE TABLE o.x(a); INSERT INTO o.x VALUES (zeroblob(200000))",
        "VACUUM",
        "VACUUM INTO 'escape_vacuum.db'",
        // Code.
        "SELECT load_extension('escape_extension')",
        "SELECT load_extension('escape_extension', 'entry')",
        "SELECT fts3_tokenizer('simple')",
        "SELECT fts5(1)",
        // Where SQLite puts its temporary files, and that it uses files.
        "PRAGMA temp_store_directory = 'escape_temp_dir'",
        "PRAGMA data_store_directory = 'escape_data_dir'",
        "PRAGMA temp_store = FILE",
        "CREATE TEMP TABLE escape_temp(a); INSERT INTO escape_temp VALUES (zeroblob(200000))",
        // Files beside the database: a journal, a write-ahead log, a map.
        "PRAGMA journal_mode = DELETE",
        "PRAGMA journal_mode = WAL",
        "PRAGMA locking_mode = EXCLUSIVE",
        "PRAGMA mmap_size = 1048576",
        // A module is code that a table is handed to.
        "CREATE VIRTUAL TABLE escape_fts USING fts5(a)",
        "CREATE VIRTUAL TABLE temp.escape_stat USING dbstat(main)",
        "SELECT * FROM dbstat",
    ]
    .map(str::to_owned)
    .to_vec();
    for name in vfs {
        out.push(format!("ATTACH 'file:escape_attach_{name}.db?vfs={name}' AS o"));
        out.push(format!("ATTACH 'file:escape_read_{name}.db?vfs={name}&mode=ro' AS o"));
        out.push(format!("VACUUM INTO 'file:escape_vacuum_{name}.db?vfs={name}'"));
    }
    out
}

/// A sort and a grouping too large for the page cache, which SQLite spills.
const LARGE: &str =
    "WITH RECURSIVE c(x) AS (SELECT 1 UNION ALL SELECT x + 1 FROM c WHERE x < 200000)
     SELECT count(*) FROM (SELECT x, hex(randomblob(40)) AS r FROM c ORDER BY r)";

fn is_refusal(why: &Error) -> bool {
    let Error::Sqlite(why) = why else { return false };
    why.sqlite_error_code() == Some(forklite::rusqlite::ErrorCode::AuthorizationForStatementDenied)
        || why.to_string().contains("not authorized to use function")
}

#[test]
fn sql_under_a_policy_reaches_no_file_and_no_code() {
    let vfs = record_every_vfs();
    assert!(!vfs.is_empty());
    assert!(is_recorded(None), "the default VFS is not a recorder");
    for name in &vfs {
        assert!(is_recorded(Some(name)), "{name} is not a recorder");
    }

    // 1. The recorder sees an escape, on a database that has no policy.
    let (_db, trusted) = database(Policy::Trusted);
    assert_eq!(taken(), Vec::<String>::new(), "making a database touched the platform");
    for name in &vfs {
        for sql in [
            format!("ATTACH 'file:escape_attach_{name}.db?vfs={name}' AS o"),
            format!("VACUUM INTO 'file:escape_vacuum_{name}.db?vfs={name}'"),
        ] {
            let said = trusted.read(|conn| conn.execute_batch(&sql));
            let seen = taken();
            assert!(said.is_err(), "`{sql}` found a file where no file can be");
            assert!(
                seen.iter().any(|line| line.contains(&format!("_{name}.db"))),
                "`{sql}` was not recorded: {seen:?}"
            );
        }
    }
    let said = trusted.read(|conn| conn.execute_batch("SELECT load_extension('escape_extension')"));
    let seen = taken();
    assert!(said.is_err());
    assert!(
        seen.iter().any(|line| line.starts_with("load escape_extension")),
        "the load of an extension was not recorded: {seen:?}"
    );

    // 2. Under every preset nothing is recorded, whatever is tried.
    let ways = ways_out(&vfs);
    for policy in [Policy::ReadOnly, Policy::Dml, Policy::DmlDdl] {
        let (db, base) = database(policy);
        for sql in &ways {
            let read = base.read(|conn| conn.execute_batch(sql));
            let applied = base.apply(|tx| tx.execute_batch(sql));
            let open = base.begin().unwrap();
            let begun = open.conn().unwrap().execute_batch(sql).map_err(Error::Sqlite);
            drop(open);
            // Outside a transaction the policy is what refuses. Inside
            // one SQLite may refuse first, for a reason of its own.
            let why = read.expect_err(sql);
            assert!(is_refusal(&why), "{policy:?}: `{sql}`: {why}");
            assert!(applied.is_err() && begun.is_err(), "{policy:?}: `{sql}` ran");
            assert_eq!(taken(), Vec::<String>::new(), "{policy:?}: `{sql}`");
        }
        // And what is allowed stays off the platform as well.
        base.read(|conn| conn.execute_batch(LARGE)).unwrap();
        base.read(|conn| conn.execute_batch("SELECT a FROM f WHERE f MATCH 'two'")).unwrap();
        if policy != Policy::ReadOnly {
            base.apply(|tx| tx.execute_batch("INSERT INTO f(a) VALUES ('three')")).unwrap();
        }
        assert_eq!(taken(), Vec::<String>::new(), "{policy:?}");
        // The calls that were refused cost no connection.
        assert_eq!(db.stats().pool_discarded, 0, "{policy:?}");
    }

    // 3. With no policy the library's own work stays off the platform:
    //    its files are its own, the temporary ones too.
    let (db, base) = database(Policy::Trusted);
    let fork = base.fork().unwrap();
    fork.conn()
        .execute_batch(
            "PRAGMA temp_store = FILE;
             CREATE TEMP TABLE scratch(a);
             INSERT INTO scratch VALUES (zeroblob(400000));
             CREATE TABLE big AS
                 WITH RECURSIVE c(x) AS (SELECT 1 UNION ALL SELECT x + 1 FROM c WHERE x < 50000)
                 SELECT x, hex(randomblob(40)) AS r FROM c;
             CREATE INDEX big_r ON big(r);
             DELETE FROM big WHERE x % 2 = 0;
             DROP TABLE scratch;
             VACUUM;",
        )
        .unwrap();
    fork.conn().execute_batch(LARGE).unwrap();
    let grown = fork.into_snapshot().unwrap();
    assert!(!base.diff(&grown).unwrap().is_empty());
    let (_, next) =
        grown.apply(|tx| tx.execute("UPDATE big SET r = 'x' WHERE x < 100", [])).unwrap();
    db.promote(&next);
    let copy = Db::import_bytes(&next.export_bytes(), Options::default()).unwrap();
    copy.head().read(|conn| conn.execute_batch(LARGE)).unwrap();
    // A plain file name goes to the library's VFS, which has no such file.
    for sql in ["ATTACH 'escape_plain.db' AS o", "VACUUM INTO 'escape_vacuum.db'"] {
        assert!(next.read(|conn| conn.execute_batch(sql)).is_err(), "`{sql}`");
    }
    assert_eq!(taken(), Vec::<String>::new(), "the library's own work touched the platform");

    // 4. What stands behind the authorizer. With it taken away the
    //    statements above are compiled, and the settings of the connection
    //    are what is left: nothing can be attached, and no extension is
    //    loaded, whatever `on_connect` turned on.
    #[cfg(feature = "internal-test-variants")]
    for policy in [Policy::ReadOnly, Policy::Dml, Policy::DmlDdl] {
        let db = Db::new(Options {
            policy,
            on_connect: Some(extensions_on()),
            fault: forklite::Fault::NoAuthorizer,
            ..Options::default()
        })
        .unwrap();
        let fork = db.fork().unwrap();
        fork.conn().execute_batch(FIXTURE).unwrap();
        let base = fork.into_snapshot().unwrap();
        for sql in &ways {
            let _ = base.read(|conn| conn.execute_batch(sql));
            let _ = base.apply(|tx| tx.execute_batch(sql));
            assert_eq!(taken(), Vec::<String>::new(), "{policy:?} and no authorizer: `{sql}`");
        }
    }
}
