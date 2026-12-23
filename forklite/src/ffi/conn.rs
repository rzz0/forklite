//! Calls on a connection that rusqlite does not offer.
//!
//! Each function borrows the [`Connection`] while it calls into SQLite and
//! leaves it in a state rusqlite expects, whenever it is called. That is why
//! they are safe functions. `Connection` is not `Sync`, so the borrow also
//! means no other thread is using the handle.

use std::ffi::{CStr, c_char, c_int, c_void};
use std::ptr;

use rusqlite::{Connection, ffi};

use super::vfs;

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

/// Turns the loading of extensions off on `conn`: the C interface and the
/// SQL function `load_extension` alike. Returns SQLite's result code.
pub(crate) fn forbid_extensions(conn: &Connection) -> c_int {
    // SAFETY: the raw handle goes to the one call below and is not kept.
    let handle = unsafe { conn.handle() };
    // SAFETY: the handle is valid for the life of `conn`. The call clears
    // two flags of the connection and touches nothing else, so it leaves
    // the connection in a state rusqlite expects.
    unsafe { ffi::sqlite3_enable_load_extension(handle, 0) }
}

/// Puts in the place of the SQL function `name` of `arguments` arguments one
/// that fails with `SQLITE_AUTH` and the words `why`, and returns SQLite's
/// result code. Who registered the function that was there, SQLite, an
/// extension or the caller, makes no difference, and neither does the text
/// encoding it was registered for. One of the same name with another number
/// of arguments stays.
///
/// The function is innocuous, SQLite's word for one a schema may call: a
/// schema that calls it is read, and only the call fails. With
/// `deterministic` it is that too, which SQLite asks of what an index or a
/// generated column calls before it reads the schema.
///
/// SQLite replaces no function while a statement of the connection is
/// running, and answers `SQLITE_BUSY`. A statement that was prepared and is
/// not running is compiled again when it is next used.
pub(crate) fn refuse_function(
    conn: &Connection,
    name: &CStr,
    arguments: u8,
    deterministic: bool,
    why: &'static CStr,
) -> c_int {
    // What SQLite does with a larger number is not defined.
    if arguments > 127 {
        return ffi::SQLITE_MISUSE;
    }
    let deterministic = if deterministic { ffi::SQLITE_DETERMINISTIC } else { 0 };
    // Of two functions that take the same arguments SQLite calls the one
    // registered for the encoding of the database.
    for encoding in [ffi::SQLITE_UTF8, ffi::SQLITE_UTF16LE, ffi::SQLITE_UTF16BE] {
        // SAFETY: the raw handle goes to the one call below and is not kept.
        let handle = unsafe { conn.handle() };
        // SAFETY: the handle is valid for the life of `conn`, and the name is
        // a NUL-terminated string, which SQLite copies. The number of
        // arguments is within the range it takes. It keeps the pointer to
        // `why` for as long as it has the function: the string is static, so
        // there is no destructor to give, and `refused_call` only reads it. A
        // scalar function has the first callback and not the other two.
        let rc = unsafe {
            ffi::sqlite3_create_function_v2(
                handle,
                name.as_ptr(),
                c_int::from(arguments),
                encoding | ffi::SQLITE_INNOCUOUS | deterministic,
                why.as_ptr().cast_mut().cast::<c_void>(),
                Some(refused_call),
                None,
                None,
                None,
            )
        };
        if rc != ffi::SQLITE_OK {
            return rc;
        }
    }
    ffi::SQLITE_OK
}

/// What SQLite calls for a function [`refuse_function`] put on a connection.
///
/// # Safety
/// To be called by SQLite alone, for a function registered with a pointer to
/// a static NUL-terminated string as its user data.
unsafe extern "C" fn refused_call(
    context: *mut ffi::sqlite3_context,
    _count: c_int,
    _arguments: *mut *mut ffi::sqlite3_value,
) {
    // SAFETY: SQLite passes the context of the call, valid until this
    // function returns. The call returns the pointer the function was
    // registered with.
    let why = unsafe { ffi::sqlite3_user_data(context) };
    // SAFETY: the same context. `why` points to a static NUL-terminated
    // string, and a negative length says to read up to the NUL. SQLite
    // copies the words.
    unsafe { ffi::sqlite3_result_error(context, why.cast::<c_char>(), -1) };
    // SAFETY: the same context. The code is set after the words, which it
    // leaves as they are.
    unsafe { ffi::sqlite3_result_error_code(context, ffi::SQLITE_AUTH) };
}

/// Puts in the place of the virtual table module `name` one whose tables
/// can be neither made nor opened: SQLite fails with `SQLITE_AUTH` and the
/// words `why`.
/// Returns SQLite's result code.
///
/// A table that was opened before keeps the module it was opened with until
/// SQLite reads the schema again. A connection on which no statement has used
/// a table of the module has none.
pub(crate) fn refuse_module(conn: &Connection, name: &CStr, why: &'static CStr) -> c_int {
    // SAFETY: the raw handle goes to the one call below and is not kept.
    let handle = unsafe { conn.handle() };
    // SAFETY: the handle is valid for the life of `conn`, and the name is a
    // NUL-terminated string, which SQLite copies. It keeps the pointers to
    // the module and to `why` for as long as it has the module: both are
    // static, so there is no destructor to give, and nothing writes through
    // either. SQLite frees the module that was there once no open table uses
    // it.
    unsafe {
        ffi::sqlite3_create_module_v2(
            handle,
            name.as_ptr(),
            &raw const REFUSED_MODULE,
            why.as_ptr().cast_mut().cast::<c_void>(),
            None,
        )
    }
}

/// The module [`refuse_module`] registers. No table of it is ever open, so
/// SQLite has nothing to pass to the callbacks that are left out.
static REFUSED_MODULE: ffi::sqlite3_module = ffi::sqlite3_module {
    xCreate: Some(refused_table),
    // The same function as `xCreate`: SQLite then takes the name of the
    // module for a table that is there without being created, as `dbstat`
    // is, and what it says of it is this refusal.
    xConnect: Some(refused_table),
    // SQLite asks for it before it calls `xCreate`, and without it says that
    // there is no such module.
    xDestroy: Some(no_table),
    // SAFETY: an all-zero sqlite3_module is valid (version 0, no callbacks).
    ..unsafe { std::mem::zeroed() }
};

/// `xDestroy` of [`REFUSED_MODULE`]. SQLite calls it to drop a table it has
/// open, and it has none.
unsafe extern "C" fn no_table(_table: *mut ffi::sqlite3_vtab) -> c_int {
    ffi::SQLITE_MISUSE
}

/// `xCreate` and `xConnect` of [`REFUSED_MODULE`]: opens nothing.
///
/// # Safety
/// To be called by SQLite alone, for a module registered with a pointer to a
/// static NUL-terminated string as its client data.
unsafe extern "C" fn refused_table(
    _conn: *mut ffi::sqlite3,
    why: *mut c_void,
    _count: c_int,
    _arguments: *const *const c_char,
    _table: *mut *mut ffi::sqlite3_vtab,
    message: *mut *mut c_char,
) -> c_int {
    // SAFETY: SQLite passes the pointer the module was registered with, to a
    // static NUL-terminated string, which is the one argument the format
    // takes. The copy is SQLite's own memory, or null when there is none.
    let copy = unsafe { ffi::sqlite3_mprintf(c"%s".as_ptr(), why.cast::<c_char>()) };
    // SAFETY: SQLite passes the place where it looks for the message when
    // this function fails. It frees what it finds there with `sqlite3_free`,
    // and has words of its own for null.
    unsafe { *message = copy };
    ffi::SQLITE_AUTH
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

/// The file that `main` of `conn` is, as the number this crate's VFS
/// published it under. `None` when `main` is not a file of that VFS.
///
/// SQLite keeps the name a database was opened by. `sqlite3_deserialize`
/// closes the file of `main` and opens an in-memory database in its place,
/// and the name of that one is empty.
pub(crate) fn main_file_id(conn: &Connection) -> Option<u64> {
    // SAFETY: the raw handle goes to the one call below, which reads a name
    // and changes nothing.
    let handle = unsafe { conn.handle() };
    // SAFETY: the handle is valid for the life of `conn` and the name of the
    // database is a NUL-terminated string. SQLite returns null or a pointer
    // to a NUL-terminated string.
    let name = unsafe { ffi::sqlite3_db_filename(handle, c"main".as_ptr()) };
    if name.is_null() {
        return None;
    }
    // SAFETY: not null, so it points to a NUL-terminated string. The
    // connection owns it and keeps it until `main` is closed or replaced.
    // `conn` is borrowed for this call and is not `Sync`, so neither happens
    // before the string is read below, and the reference does not leave
    // this function.
    let name = unsafe { CStr::from_ptr(name) };
    vfs::parse_file_id(name)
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

#[cfg(test)]
mod tests {
    //! What a policy replaces, beside what the caller's `on_connect` put on
    //! the same connection. Registering a function takes `unsafe`, so these
    //! are here; `tests/sandbox.rs` holds the rest. All of them run SQLite,
    //! which Miri cannot.

    use std::sync::{Arc, Mutex};

    use super::*;
    use crate::{ConnectHook, Db, Error, Options, Policy, Snapshot};

    const PRESETS: [Policy; 3] = [Policy::ReadOnly, Policy::Dml, Policy::DmlDdl];

    /// A function of the caller's: it returns 7.
    unsafe extern "C" fn seven(
        context: *mut ffi::sqlite3_context,
        _count: c_int,
        _arguments: *mut *mut ffi::sqlite3_value,
    ) {
        // SAFETY: SQLite passes the context of the call, valid until this
        // function returns.
        unsafe { ffi::sqlite3_result_int(context, 7) };
    }

    /// A function of the caller's: it fails whatever it is given.
    unsafe extern "C" fn fails(
        context: *mut ffi::sqlite3_context,
        _count: c_int,
        _arguments: *mut *mut ffi::sqlite3_value,
    ) {
        // SAFETY: SQLite passes the context of the call, valid until this
        // function returns, and copies the words, which are NUL-terminated.
        unsafe { ffi::sqlite3_result_error(context, c"of the host".as_ptr(), -1) };
    }

    type Scalar =
        unsafe extern "C" fn(*mut ffi::sqlite3_context, c_int, *mut *mut ffi::sqlite3_value);

    /// Registers [`seven`] under `name`, with no arguments.
    fn register(conn: &Connection, name: &CStr, flags: c_int) {
        register_as(conn, name, 0, flags, seven);
    }

    fn register_as(conn: &Connection, name: &CStr, arguments: c_int, flags: c_int, does: Scalar) {
        // SAFETY: the raw handle goes to the one call below and is not kept.
        let handle = unsafe { conn.handle() };
        // SAFETY: the handle is valid for the life of `conn`, the name is a
        // NUL-terminated string, which SQLite copies, and what is registered
        // is a function of this module, which reads no user data.
        let rc = unsafe {
            ffi::sqlite3_create_function_v2(
                handle,
                name.as_ptr(),
                arguments,
                flags,
                ptr::null_mut(),
                Some(does),
                None,
                None,
                None,
            )
        };
        assert_eq!(rc, ffi::SQLITE_OK);
    }

    /// What a host does in `on_connect`: a function a schema may call, one
    /// it may not, and one with a name SQLite has a function of, for every
    /// encoding a database can have.
    fn host() -> ConnectHook {
        Arc::new(|conn| {
            register(conn, c"host_innocuous", ffi::SQLITE_UTF8 | ffi::SQLITE_INNOCUOUS);
            register(conn, c"host_plain", ffi::SQLITE_UTF8);
            for encoding in [ffi::SQLITE_UTF8, ffi::SQLITE_UTF16LE, ffi::SQLITE_UTF16BE] {
                register(conn, c"total_changes", encoding | ffi::SQLITE_INNOCUOUS);
            }
            Ok(())
        })
    }

    fn number(conn: &Connection, sql: &str) -> rusqlite::Result<i64> {
        conn.query_row(sql, [], |row| row.get(0))
    }

    /// The error of a call: SQLite's extended code and the words.
    fn said<T>(result: Result<T, Error>) -> (c_int, String) {
        match result.map(|_| ()).unwrap_err() {
            Error::Sqlite(why) => {
                (why.sqlite_error().map_or(0, |e| e.extended_code.get()), why.to_string())
            }
            why => panic!("not an error of SQLite: {why}"),
        }
    }

    #[test]
    #[cfg_attr(miri, ignore = "runs SQLite")]
    fn a_policy_leaves_the_functions_of_the_host_and_takes_its_own_names() {
        for encoding in ["UTF-8", "UTF-16le", "UTF-16be"] {
            // The host makes the file on a fork.
            let trusted = Options { on_connect: Some(host()), ..Options::default() };
            let made = Db::new(trusted.clone()).unwrap().fork().unwrap();
            made.conn()
                .execute_batch(&format!(
                    "PRAGMA encoding = '{encoding}';
                     CREATE TABLE innocuous(a CHECK (host_innocuous() = 7));
                     CREATE TABLE plain(a CHECK (host_plain() = 7));
                     CREATE TABLE taken(a CHECK (total_changes() = 7));
                     INSERT INTO innocuous VALUES (1);
                     INSERT INTO plain VALUES (1);
                     INSERT INTO taken VALUES (1);"
                ))
                .unwrap();
            let image = made.into_snapshot().unwrap().export_bytes();
            let what = encoding;

            for policy in PRESETS {
                let opts = Options { policy, ..trusted.clone() };
                let base = Db::import_bytes(&image, opts).unwrap().head();
                let insert = |table: &str| {
                    base.apply(|tx| tx.execute(&format!("INSERT INTO {table} VALUES (2)"), []))
                };
                for _ in 0..2 {
                    for table in ["innocuous", "plain", "taken"] {
                        let rows = format!("SELECT count(*) FROM {table}");
                        let rows = base.read(|conn| number(conn, &rows));
                        assert_eq!(rows.unwrap(), 1, "{policy:?}, {what}: {table}");
                    }
                    // To a statement each is a function no preset names.
                    for name in ["host_innocuous", "host_plain", "total_changes"] {
                        let called = base.read(|conn| number(conn, &format!("SELECT {name}()")));
                        let (_, words) = said(called);
                        let refusal = format!("not authorized to use function: {name}");
                        assert!(words.contains(&refusal), "{policy:?}, {what}: {words}");
                    }
                    if policy == Policy::ReadOnly {
                        continue;
                    }
                    // In a schema the host's own names do what they did:
                    // the one it marked innocuous is called, and the
                    // other SQLite refuses.
                    assert_eq!(insert("innocuous").unwrap().0, 1, "{policy:?}, {what}");
                    let (_, words) = said(insert("plain"));
                    assert!(words.contains("unsafe use of host_plain()"), "{what}: {words}");
                    // And the name of SQLite's is the policy's.
                    let (code, words) = said(insert("taken"));
                    assert_eq!(code, ffi::SQLITE_AUTH, "{policy:?}, {what}: {words}");
                    assert!(words.contains("total_changes"), "{policy:?}, {what}: {words}");
                }
                // A fork has no policy, and calls the host's.
                let fork = base.fork().unwrap();
                assert_eq!(number(fork.conn(), "SELECT total_changes()").unwrap(), 7);
                let all = "INSERT INTO innocuous VALUES (2); INSERT INTO plain VALUES (2);
                           INSERT INTO taken VALUES (2)";
                fork.conn().execute_batch(all).unwrap();
                // And so does a pooled call of a database with none.
                let head: Snapshot = Db::import_bytes(&image, trusted.clone()).unwrap().head();
                head.apply(|tx| tx.execute_batch(all)).unwrap();
                assert_eq!(head.read(|c| number(c, "SELECT total_changes()")).unwrap(), 7);
            }
        }
    }

    /// SQLite replaces no function while a statement runs. A `Statement` of
    /// rusqlite's borrows the connection and ends with the hook, so it takes
    /// a statement that was leaked, or one made through the raw handle as
    /// here. The call then fails, and no SQL runs on a connection that has
    /// half of its policy.
    #[test]
    #[cfg_attr(miri, ignore = "runs SQLite")]
    fn a_connection_on_which_a_statement_runs_takes_no_policy() {
        /// The connection and the statement the hook left, as addresses.
        type Left = Arc<Mutex<Vec<(usize, usize)>>>;
        let left = Left::default();
        let leaves = left.clone();
        let hook: ConnectHook = Arc::new(move |conn| {
            // SAFETY: the handle is used by the calls below, and once more
            // after the library has given up the connection.
            let handle = unsafe { conn.handle() };
            let mut statement = ptr::null_mut();
            // SAFETY: the handle is valid for the life of `conn`, the SQL is
            // NUL-terminated and `statement` is a valid out pointer.
            let rc = unsafe {
                ffi::sqlite3_prepare_v2(
                    handle,
                    c"SELECT 1 UNION ALL SELECT 2".as_ptr(),
                    -1,
                    &mut statement,
                    ptr::null_mut(),
                )
            };
            assert_eq!(rc, ffi::SQLITE_OK);
            // SAFETY: the statement was just prepared on an open connection.
            assert_eq!(unsafe { ffi::sqlite3_step(statement) }, ffi::SQLITE_ROW);
            leaves.lock().unwrap().push((handle as usize, statement as usize));
            Ok(())
        });
        for policy in PRESETS {
            let opts = Options { policy, on_connect: Some(hook.clone()), ..Options::default() };
            let db = Db::new(opts).unwrap();
            let (code, words) = said(db.head().read(|conn| number(conn, "SELECT 1")));
            assert_eq!(code, ffi::SQLITE_BUSY, "{policy:?}: {words}");
            assert!(words.contains("`Options::on_connect` left a statement"), "{words}");
            assert_eq!(db.stats().pool_opened, 0, "{policy:?}");
        }
        for (handle, statement) in left.lock().unwrap().drain(..) {
            // SAFETY: the statement the hook prepared, which nobody finalized.
            unsafe { ffi::sqlite3_finalize(statement as *mut ffi::sqlite3_stmt) };
            // SAFETY: rusqlite tried to close the connection when the library
            // dropped it. SQLite refused, because of the statement, so the
            // handle is still open and nobody else has it.
            let rc = unsafe { ffi::sqlite3_close(handle as *mut ffi::sqlite3) };
            assert_eq!(rc, ffi::SQLITE_OK);
        }
    }

    /// What a hook does that would like to have a table of pages open. It is
    /// refused on a connection that will carry a policy, and goes on. The
    /// hook runs on connections that carry none too, and there it is not.
    fn tries_the_pages(conn: &Connection) {
        if let Err(why) = number(conn, "SELECT count(*) FROM pages") {
            let code = why.sqlite_error().map(|e| e.extended_code.get());
            assert_eq!(code, Some(ffi::SQLITE_AUTH), "{why}");
        }
    }

    /// An authorizer of the caller's that answers `ANSWER` when a schema is
    /// read, the temporary one too, and allows the rest. SQLite passes the
    /// name of the table as the statement has it when the statement reads no
    /// column of it, and its own name for it otherwise.
    unsafe extern "C" fn hides_the_schema<const ANSWER: c_int>(
        _data: *mut c_void,
        action: c_int,
        table: *const c_char,
        _column: *const c_char,
        _database: *const c_char,
        _inside: *const c_char,
    ) -> c_int {
        let is = |name: *const c_char, known: &CStr| {
            // SAFETY: SQLite passes null or a NUL-terminated string that is
            // valid until the authorizer returns.
            !name.is_null() && unsafe { CStr::from_ptr(name) } == known
        };
        let schema =
            [c"sqlite_master", c"sqlite_schema", c"sqlite_temp_master", c"sqlite_temp_schema"]
                .into_iter()
                .any(|known| is(table, known));
        if action == ffi::SQLITE_READ && schema { ANSWER } else { ffi::SQLITE_OK }
    }

    type Answers = unsafe extern "C" fn(
        *mut c_void,
        c_int,
        *const c_char,
        *const c_char,
        *const c_char,
        *const c_char,
    ) -> c_int;

    fn set_authorizer(conn: &Connection, answers: Answers) {
        // SAFETY: the raw handle goes to the one call below and is not kept.
        let handle = unsafe { conn.handle() };
        // SAFETY: the handle is valid for the life of `conn`, and the callback
        // reads no user data.
        let rc = unsafe { ffi::sqlite3_set_authorizer(handle, Some(answers), ptr::null_mut()) };
        assert_eq!(rc, ffi::SQLITE_OK);
    }

    /// An authorizer the hook set is not asked about what the library runs to
    /// put a policy on the connection, which is a look at the temporary schema.
    /// One that denies that would refuse every pooled call.
    #[test]
    #[cfg_attr(miri, ignore = "runs SQLite")]
    fn an_authorizer_of_the_hook_has_no_say_in_how_a_policy_is_put_on() {
        let made = Db::new(Options::default()).unwrap().fork().unwrap();
        let schema = "CREATE TABLE t(a); INSERT INTO t VALUES (1);
                      CREATE VIRTUAL TABLE pages USING dbstat;";
        made.conn().execute_batch(schema).unwrap();
        let image = made.into_snapshot().unwrap().export_bytes();
        let answers: [(&str, Answers); 2] = [
            ("denies", hides_the_schema::<{ ffi::SQLITE_DENY }>),
            ("hides", hides_the_schema::<{ ffi::SQLITE_IGNORE }>),
        ];
        for (what, answers) in answers {
            for leaves in [false, true] {
                let hook: ConnectHook = Arc::new(move |conn| {
                    tries_the_pages(conn);
                    if leaves {
                        conn.execute_batch("CREATE TEMP TABLE left_here(a)")?;
                    }
                    set_authorizer(conn, answers);
                    Ok(())
                });
                for policy in PRESETS {
                    let what = format!("{policy:?}, {what}, leaves a table: {leaves}");
                    let opts =
                        Options { policy, on_connect: Some(hook.clone()), ..Options::default() };
                    let base = Db::import_bytes(&image, opts).unwrap().head();
                    for _ in 0..2 {
                        let rows = base.read(|conn| number(conn, "SELECT count(*) FROM t"));
                        if leaves {
                            let (code, words) = said(rows);
                            assert_eq!(code, ffi::SQLITE_MISUSE, "{what}: {words}");
                            continue;
                        }
                        assert_eq!(rows.unwrap(), 1, "{what}");
                        let pages = base.read(|conn| number(conn, "SELECT count(*) FROM pages"));
                        let (code, words) = said(pages);
                        assert_eq!(code, ffi::SQLITE_AUTH, "{what}: {words}");
                    }
                }
            }
        }
    }

    /// A progress handler of the caller's that stops every statement it is
    /// asked about.
    unsafe extern "C" fn stops(_data: *mut c_void) -> c_int {
        1
    }

    /// A policy is put on a connection without calling a function the hook
    /// registered, also under a name of SQLite's, without a statement that
    /// runs long enough for a handler to stop it, and without having SQLite
    /// read the schema again, which would hold it to what the hook set.
    #[test]
    #[cfg_attr(miri, ignore = "runs SQLite")]
    fn a_policy_is_put_on_without_what_the_hook_set() {
        let deterministic = ffi::SQLITE_UTF8 | ffi::SQLITE_DETERMINISTIC;
        let makes: ConnectHook = Arc::new(move |conn| {
            register_as(conn, c"host", 1, deterministic, seven);
            Ok(())
        });
        let made = Db::new(Options { on_connect: Some(makes), ..Options::default() })
            .unwrap()
            .fork()
            .unwrap();
        // The index SQLite makes for the UNIQUE has no statement in the
        // schema, and the many tables make reading it long.
        let many: String = (0..400).map(|n| format!("CREATE TABLE t{n}(a);")).collect();
        let schema = format!(
            "CREATE TABLE t(a UNIQUE); INSERT INTO t VALUES (1);
             CREATE TABLE calls(dbstatus); CREATE INDEX i ON calls(host(dbstatus));
             CREATE VIRTUAL TABLE pages USING DbStat; {many}"
        );
        made.conn().execute_batch(&schema).unwrap();
        let image = made.into_snapshot().unwrap().export_bytes();

        let replaces = |does: Scalar| -> ConnectHook {
            Arc::new(move |conn| {
                for (name, arguments) in [
                    (c"lower", 1),
                    (c"upper", 1),
                    (c"instr", 2),
                    (c"like", 2),
                    (c"glob", 2),
                    (c"count", 0),
                ] {
                    register_as(conn, name, arguments, ffi::SQLITE_UTF8, does);
                }
                Ok(())
            })
        };
        let hooks: [(&str, ConnectHook); 4] = [
            ("functions that answer 7", replaces(seven)),
            ("functions that fail", replaces(fails)),
            (
                "a function an index may not call",
                Arc::new(|conn| {
                    register_as(conn, c"host", 1, ffi::SQLITE_UTF8, seven);
                    Ok(())
                }),
            ),
            (
                "a handler that stops",
                Arc::new(|conn| {
                    // SAFETY: the raw handle goes to the one call below and is
                    // not kept.
                    let handle = unsafe { conn.handle() };
                    // SAFETY: the handle is valid for the life of `conn`, and
                    // the callback reads no user data.
                    unsafe {
                        ffi::sqlite3_progress_handler(handle, 1000, Some(stops), ptr::null_mut());
                    }
                    Ok(())
                }),
            ),
        ];
        for (what, sets) in hooks {
            let hook: ConnectHook = Arc::new(move |conn| {
                tries_the_pages(conn);
                sets(conn)
            });
            for policy in PRESETS {
                let opts = Options { policy, on_connect: Some(hook.clone()), ..Options::default() };
                let base = Db::import_bytes(&image, opts).unwrap().head();
                for _ in 0..2 {
                    let row = base.read(|conn| number(conn, "SELECT a FROM t"));
                    assert_eq!(row.unwrap(), 1, "{policy:?}, {what}");
                    let pages = base.read(|conn| number(conn, "SELECT pageno FROM pages"));
                    let (code, words) = said(pages);
                    assert_eq!(code, ffi::SQLITE_AUTH, "{policy:?}, {what}: {words}");
                }
            }
        }
    }

    /// A hook can register a module under the name of the one the policy keeps
    /// from the connection. The policy's is what a call finds there.
    #[test]
    #[cfg_attr(miri, ignore = "runs SQLite")]
    fn a_module_of_the_hook_does_not_take_the_place_of_the_refusal() {
        let made = Db::new(Options::default()).unwrap().fork().unwrap();
        made.conn().execute_batch("CREATE VIRTUAL TABLE pages USING dbstat").unwrap();
        let image = made.into_snapshot().unwrap().export_bytes();
        let hook: ConnectHook = Arc::new(|conn| {
            assert_eq!(refuse_module(conn, c"dbstat", c"of the host"), ffi::SQLITE_OK);
            Ok(())
        });
        for policy in [Policy::Trusted].into_iter().chain(PRESETS) {
            let opts = Options { policy, on_connect: Some(hook.clone()), ..Options::default() };
            let base = Db::import_bytes(&image, opts).unwrap().head();
            let (_, words) = said(base.read(|conn| number(conn, "SELECT count(*) FROM pages")));
            let of_the_host = words.contains("of the host");
            assert_eq!(of_the_host, policy == Policy::Trusted, "{policy:?}: {words}");
        }
    }

    #[test]
    #[cfg_attr(miri, ignore = "runs SQLite")]
    fn a_function_has_a_number_of_arguments_sqlite_takes() {
        let fork = Db::new(Options::default()).unwrap().fork().unwrap();
        let conn = fork.conn();
        for (arguments, rc) in
            [(0, ffi::SQLITE_OK), (127, ffi::SQLITE_OK), (128, ffi::SQLITE_MISUSE)]
        {
            assert_eq!(refuse_function(conn, c"f", arguments, false, c"no"), rc, "{arguments}");
        }
    }
}
