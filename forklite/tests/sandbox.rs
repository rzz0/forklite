//! What SQL may do under a policy.
//!
//! The library answers SQLite's authorizer from a table that denies by
//! default (`src/policy.rs`). This file has a table of its own, written from
//! SQLite's documentation and not from the library's, and holds the two
//! together in three ways:
//!
//! - **Nothing is missing.** The action codes are read from the header of
//!   the SQLite that is linked, and the functions from the engine itself.
//!   One that has no line here fails the test: a new code or function is
//!   refused by the library until somebody decides what it is, and this is
//!   where that somebody finds out.
//! - **A line is about what it says.** Each statement of the table runs on a
//!   stock connection with an authorizer that records, and SQLite has to ask
//!   about the action the line names.
//! - **The library answers as the line says.** Each statement runs through
//!   `Snapshot::read` under every preset, and is refused exactly where the
//!   line says. Without a policy every one of them runs, so a refusal is the
//!   policy's and not the statement's.
//!
//! With the authorizer taken away (`Fault::NoAuthorizer`) the third fails.
//!
//! The transaction of a pooled call is the library's. It begins and ends in
//! statements that no preset gives to the SQL of the call, and the tests of
//! the second part hold both halves: the library's own statements pass,
//! the same statements from a caller do not, and a connection goes back to
//! the pool whatever its call was refused.
//!
//! The third part runs the statements of the table once more, through each
//! pooled call and beside a stock database: what a call keeps is what the
//! policy let through, and a refusal leaves the snapshot and the connection
//! as they were.
//!
//! The last part is about a schema that no statement under a policy could
//! have written, as an imported file has. SQLite does not ask about
//! everything such a schema uses, so there the refusal is not the
//! authorizer's.

use std::collections::BTreeSet;
use std::path::{Path, PathBuf};
use std::sync::{Arc, Mutex};
use std::time::{Duration, Instant};

use forklite::rusqlite::backup::Backup;
use forklite::rusqlite::config::DbConfig;
use forklite::rusqlite::hooks::{AuthAction, AuthContext, Authorization};
use forklite::rusqlite::limits::Limit;
use forklite::rusqlite::types::Value;
use forklite::rusqlite::{Connection, ErrorCode, ffi};
use forklite::{Db, Error, Options, Policy, Snapshot};

/// The least preset that allows something.
#[derive(Clone, Copy, Debug, PartialEq, Eq, PartialOrd, Ord)]
enum Least {
    ReadOnly,
    Dml,
    DmlDdl,
    Never,
}

const PRESETS: [Policy; 3] = [Policy::ReadOnly, Policy::Dml, Policy::DmlDdl];

fn allows(policy: Policy, least: Least) -> bool {
    let granted = match policy {
        Policy::Trusted => return true,
        Policy::ReadOnly => Least::ReadOnly,
        Policy::Dml => Least::Dml,
        Policy::DmlDdl => Least::DmlDdl,
        other => panic!("{other:?} has no line in this file"),
    };
    least <= granted
}

/// What the statements below run on, in the library and in stock SQLite.
const FIXTURE: &str = "
    CREATE TABLE t(id INTEGER PRIMARY KEY, v TEXT);
    INSERT INTO t VALUES (1, 'a'), (2, 'b');
    CREATE INDEX t_v ON t(v);
    CREATE VIEW w AS SELECT v FROM t;
    CREATE TABLE u(a, b);
    CREATE TRIGGER tr AFTER DELETE ON u BEGIN SELECT 1; END;
    CREATE TABLE s(id INTEGER PRIMARY KEY AUTOINCREMENT, v);
    INSERT INTO s(v) VALUES ('a');
    CREATE TRIGGER copy AFTER INSERT ON s BEGIN INSERT INTO u VALUES (new.id, upper(new.v)); END;
    ANALYZE;
    CREATE VIRTUAL TABLE f USING fts5(a);
    INSERT INTO f(a) VALUES ('one two'), ('two three');
    CREATE VIRTUAL TABLE h USING fts4(a);
    INSERT INTO h(a) VALUES ('one two');
    CREATE VIRTUAL TABLE g USING rtree(id, low, high);
    INSERT INTO g VALUES (1, 0.0, 1.0);";

/// One action code of `sqlite3.h`.
struct Action {
    name: &'static str,
    code: i32,
    /// Whether a question of SQLite's is about this action.
    is: fn(&AuthAction<'_>) -> bool,
    /// A statement that makes SQLite ask it.
    sql: &'static str,
    /// What a stock connection needs first and a pooled connection of the
    /// library cannot have: something temporary, something attached. A line
    /// that has it is one the library refuses before SQLite gets to ask.
    only_in_stock: &'static str,
    least: Least,
}

const fn action(
    name: &'static str,
    code: i32,
    is: fn(&AuthAction<'_>) -> bool,
    sql: &'static str,
    least: Least,
) -> Action {
    Action { name, code, is, sql, only_in_stock: "", least }
}

const fn after(only_in_stock: &'static str, line: Action) -> Action {
    Action { only_in_stock, ..line }
}

const TEMP: &str = "
    CREATE TEMP TABLE tt(a);
    CREATE INDEX temp.tt_a ON tt(a);
    CREATE TEMP TRIGGER ttr AFTER DELETE ON tt BEGIN SELECT 1; END;
    CREATE TEMP VIEW tv AS SELECT 1;";

#[rustfmt::skip]
const ACTIONS: &[Action] = &[
    action("SQLITE_CREATE_INDEX", 1, |a| matches!(a, AuthAction::CreateIndex { .. }),
        "CREATE INDEX u_a ON u(a)", Least::DmlDdl),
    action("SQLITE_CREATE_TABLE", 2, |a| matches!(a, AuthAction::CreateTable { .. }),
        "CREATE TABLE n(a)", Least::DmlDdl),
    after("CREATE TEMP TABLE tt(a)", action("SQLITE_CREATE_TEMP_INDEX", 3,
        |a| matches!(a, AuthAction::CreateTempIndex { .. }),
        "CREATE INDEX temp.tt_a ON tt(a)", Least::Never)),
    action("SQLITE_CREATE_TEMP_TABLE", 4, |a| matches!(a, AuthAction::CreateTempTable { .. }),
        "CREATE TEMP TABLE tt(a)", Least::Never),
    action("SQLITE_CREATE_TEMP_TRIGGER", 5, |a| matches!(a, AuthAction::CreateTempTrigger { .. }),
        "CREATE TEMP TRIGGER ttr AFTER DELETE ON t BEGIN SELECT 1; END", Least::Never),
    action("SQLITE_CREATE_TEMP_VIEW", 6, |a| matches!(a, AuthAction::CreateTempView { .. }),
        "CREATE TEMP VIEW tv AS SELECT 1", Least::Never),
    action("SQLITE_CREATE_TRIGGER", 7, |a| matches!(a, AuthAction::CreateTrigger { .. }),
        "CREATE TRIGGER tr2 AFTER DELETE ON t BEGIN SELECT 1; END", Least::DmlDdl),
    action("SQLITE_CREATE_VIEW", 8, |a| matches!(a, AuthAction::CreateView { .. }),
        "CREATE VIEW w2 AS SELECT 1", Least::DmlDdl),
    action("SQLITE_DELETE", 9, |a| matches!(a, AuthAction::Delete { .. }),
        "DELETE FROM t", Least::Dml),
    action("SQLITE_DROP_INDEX", 10, |a| matches!(a, AuthAction::DropIndex { .. }),
        "DROP INDEX t_v", Least::DmlDdl),
    action("SQLITE_DROP_TABLE", 11, |a| matches!(a, AuthAction::DropTable { .. }),
        "DROP TABLE u", Least::DmlDdl),
    after(TEMP, action("SQLITE_DROP_TEMP_INDEX", 12,
        |a| matches!(a, AuthAction::DropTempIndex { .. }),
        "DROP INDEX temp.tt_a", Least::Never)),
    after(TEMP, action("SQLITE_DROP_TEMP_TABLE", 13,
        |a| matches!(a, AuthAction::DropTempTable { .. }),
        "DROP TABLE temp.tt", Least::Never)),
    after(TEMP, action("SQLITE_DROP_TEMP_TRIGGER", 14,
        |a| matches!(a, AuthAction::DropTempTrigger { .. }),
        "DROP TRIGGER temp.ttr", Least::Never)),
    after(TEMP, action("SQLITE_DROP_TEMP_VIEW", 15,
        |a| matches!(a, AuthAction::DropTempView { .. }),
        "DROP VIEW temp.tv", Least::Never)),
    action("SQLITE_DROP_TRIGGER", 16, |a| matches!(a, AuthAction::DropTrigger { .. }),
        "DROP TRIGGER tr", Least::DmlDdl),
    action("SQLITE_DROP_VIEW", 17, |a| matches!(a, AuthAction::DropView { .. }),
        "DROP VIEW w", Least::DmlDdl),
    action("SQLITE_INSERT", 18, |a| matches!(a, AuthAction::Insert { .. }),
        "INSERT INTO t(v) VALUES ('c')", Least::Dml),
    action("SQLITE_PRAGMA", 19, |a| matches!(a, AuthAction::Pragma { .. }),
        "PRAGMA writable_schema = ON", Least::Never),
    action("SQLITE_READ", 20, |a| matches!(a, AuthAction::Read { .. }),
        "SELECT v FROM t", Least::ReadOnly),
    action("SQLITE_SELECT", 21, |a| matches!(a, AuthAction::Select),
        "SELECT 1", Least::ReadOnly),
    action("SQLITE_TRANSACTION", 22, |a| matches!(a, AuthAction::Transaction { .. }),
        "BEGIN", Least::Never),
    action("SQLITE_UPDATE", 23, |a| matches!(a, AuthAction::Update { .. }),
        "UPDATE t SET v = 'd'", Least::Dml),
    action("SQLITE_ATTACH", 24, |a| matches!(a, AuthAction::Attach { .. }),
        "ATTACH ':memory:' AS other", Least::Never),
    after("ATTACH ':memory:' AS other", action("SQLITE_DETACH", 25,
        |a| matches!(a, AuthAction::Detach { .. }),
        "DETACH other", Least::Never)),
    action("SQLITE_ALTER_TABLE", 26, |a| matches!(a, AuthAction::AlterTable { .. }),
        "ALTER TABLE u ADD COLUMN c", Least::DmlDdl),
    action("SQLITE_REINDEX", 27, |a| matches!(a, AuthAction::Reindex { .. }),
        "REINDEX t_v", Least::DmlDdl),
    action("SQLITE_ANALYZE", 28, |a| matches!(a, AuthAction::Analyze { .. }),
        "ANALYZE", Least::DmlDdl),
    action("SQLITE_CREATE_VTABLE", 29, |a| matches!(a, AuthAction::CreateVtable { .. }),
        "CREATE VIRTUAL TABLE f2 USING fts5(a)", Least::Never),
    action("SQLITE_DROP_VTABLE", 30, |a| matches!(a, AuthAction::DropVtable { .. }),
        "DROP TABLE f", Least::Never),
    action("SQLITE_FUNCTION", 31, |a| matches!(a, AuthAction::Function { .. }),
        "SELECT abs(1)", Least::ReadOnly),
    action("SQLITE_SAVEPOINT", 32, |a| matches!(a, AuthAction::Savepoint { .. }),
        "SAVEPOINT s", Least::Dml),
    action("SQLITE_RECURSIVE", 33, |a| matches!(a, AuthAction::Recursive),
        "WITH RECURSIVE c(x) AS (SELECT 1 UNION ALL SELECT x + 1 FROM c WHERE x < 3) \
         SELECT sum(x) FROM c", Least::ReadOnly),
];

/// What one line for each action does not say: the same action on a table
/// of SQLite's own, in a trigger, through a view, and the statements that
/// are several actions at once.
#[rustfmt::skip]
const MORE: &[(&str, Least)] = &[
    ("SELECT name, sql FROM sqlite_schema", Least::ReadOnly),
    ("SELECT * FROM sqlite_temp_schema", Least::ReadOnly),
    ("SELECT seq FROM sqlite_sequence", Least::ReadOnly),
    ("SELECT stat FROM sqlite_stat1", Least::ReadOnly),
    ("SELECT t.v, w.v FROM t JOIN w ON t.v = w.v WHERE t.id IN (SELECT id FROM s)", Least::ReadOnly),
    ("SELECT * FROM json_each('[1, 2]')", Least::ReadOnly),
    ("EXPLAIN QUERY PLAN SELECT v FROM t", Least::ReadOnly),
    // It reads the pages of the tables and not their rows.
    ("SELECT * FROM dbstat", Least::Never),
    ("INSERT INTO t(v) SELECT v FROM t RETURNING id", Least::Dml),
    ("INSERT INTO t(id, v) VALUES (1, 'q') ON CONFLICT(id) DO UPDATE SET v = excluded.v", Least::Dml),
    ("REPLACE INTO t(id, v) VALUES (1, 'r')", Least::Dml),
    // A trigger writes for the statement that fires it, and SQLite counts
    // the rows of an AUTOINCREMENT table without asking.
    ("INSERT INTO s(v) VALUES ('b')", Least::Dml),
    ("SAVEPOINT s; INSERT INTO t(v) VALUES ('c'); ROLLBACK TO s; RELEASE s", Least::Dml),
    // The tables SQLite keeps for itself are part of the schema.
    ("UPDATE sqlite_sequence SET seq = 99", Least::DmlDdl),
    ("DELETE FROM sqlite_stat1", Least::DmlDdl),
    ("INSERT INTO sqlite_stat1 VALUES ('t', NULL, '1000000')", Least::DmlDdl),
    ("CREATE TABLE a2(id INTEGER PRIMARY KEY AUTOINCREMENT); DROP TABLE a2", Least::DmlDdl),
    ("CREATE TABLE n AS SELECT v FROM t", Least::DmlDdl),
    ("DROP TABLE s", Least::DmlDdl),
    ("ALTER TABLE u RENAME TO u2", Least::DmlDdl),
    ("ALTER TABLE u RENAME COLUMN a TO z", Least::DmlDdl),
    ("ALTER TABLE u DROP COLUMN b", Least::DmlDdl),
    ("ANALYZE t", Least::DmlDdl),
    ("REINDEX", Least::DmlDdl),
    // It attaches the copy it makes, to a file of any name.
    ("VACUUM", Least::Never),
    ("VACUUM INTO 'file:sandbox_never?mode=memory'", Least::Never),
    ("BEGIN IMMEDIATE", Least::Never),
    // A pragma that asks, as a statement and as a table.
    ("PRAGMA table_info(t)", Least::ReadOnly),
    ("SELECT name FROM pragma_table_xinfo('t') WHERE pk", Least::ReadOnly),
    ("SELECT l.name, x.name FROM pragma_index_list('t') AS l, pragma_index_xinfo(l.name) AS x",
        Least::ReadOnly),
    ("PRAGMA foreign_key_check", Least::ReadOnly),
    ("PRAGMA user_version", Least::ReadOnly),
    ("PRAGMA main.page_count", Least::ReadOnly),
    // The same one set, and the same one of another database.
    ("PRAGMA user_version = 7", Least::Never),
    ("PRAGMA temp.page_count", Least::Never),
    ("PRAGMA foreign_keys = OFF", Least::Never),
    ("PRAGMA writable_schema = ON", Least::Never),
    ("PRAGMA trusted_schema = ON", Least::Never),
    ("PRAGMA optimize", Least::Never),
    // On this database it would write: the check of an FTS table is an
    // `INSERT` of the module's.
    ("PRAGMA integrity_check", Least::Never),
    // The virtual tables of the database are read and written as tables.
    // Their modules run statements of their own on the same connection,
    // pragmas among them, and those are asked about like any other.
    ("SELECT a FROM f WHERE f MATCH 'two' ORDER BY rank", Least::ReadOnly),
    ("SELECT highlight(f, 0, '[', ']') FROM f WHERE f MATCH 'three'", Least::ReadOnly),
    ("SELECT a FROM h WHERE h MATCH 'one'", Least::ReadOnly),
    // The R-tree module compiles the statements that write its index when a
    // connection first uses a table of its, so a preset that writes nothing
    // does not read one.
    ("SELECT id FROM g WHERE low >= 0.0 AND high <= 2.0", Least::Dml),
    ("INSERT INTO f(a) VALUES ('four'); DELETE FROM f WHERE rowid = 1", Least::Dml),
    ("INSERT INTO h(a) VALUES ('four'); DELETE FROM h WHERE rowid = 1", Least::Dml),
    ("INSERT INTO g VALUES (2, 1.0, 2.0); DELETE FROM g WHERE id = 1", Least::Dml),
    ("PRAGMA journal_mode = DELETE", Least::Never),
    ("CREATE TABLE temp.n(a)", Least::Never),
];

/// The directories of `dir`, or none when it cannot be read.
fn directories(dir: &Path) -> Vec<PathBuf> {
    let Ok(entries) = std::fs::read_dir(dir) else { return Vec::new() };
    entries.filter_map(Result::ok).map(|entry| entry.path()).filter(|path| path.is_dir()).collect()
}

/// `sqlite3.h` of the SQLite these tests are linked with.
///
/// The bundled SQLite has its header in the source of `libsqlite3-sys`,
/// which cargo keeps under its home, and a SQLite that pkg-config found has
/// it beside the library. Cargo is not asked where the crate is: `cargo
/// metadata` wants every package of the lock file on disk, those of other
/// platforms too, and a machine that built only for itself does not have
/// them. The header that names the version of the engine is the engine's.
fn header_of_the_engine() -> String {
    let mut places = Vec::new();
    let home = std::env::var_os("CARGO_HOME")
        .map(PathBuf::from)
        .or_else(|| std::env::home_dir().map(|home| home.join(".cargo")));
    if let Some(home) = home {
        for registry in directories(&home.join("registry").join("src")) {
            for package in directories(&registry) {
                let name = package.file_name().and_then(|name| name.to_str()).unwrap_or_default();
                if name.starts_with("libsqlite3-sys-") {
                    places.push(package.join("sqlite3").join("sqlite3.h"));
                }
            }
        }
    }
    for dir in std::env::var_os("PKG_CONFIG_PATH").iter().flat_map(std::env::split_paths) {
        // `<prefix>/lib/pkgconfig`, with the header in `<prefix>/include`.
        if let Some(prefix) = dir.parent().and_then(Path::parent) {
            places.push(prefix.join("include").join("sqlite3.h"));
        }
    }
    let version = format!("\"{}\"", forklite::rusqlite::version());
    let of_the_engine = |text: &str| {
        text.lines().any(|line| {
            let mut words = line.split_whitespace();
            words.next() == Some("#define")
                && words.next() == Some("SQLITE_VERSION")
                && words.next() == Some(version.as_str())
        })
    };
    places
        .iter()
        .filter_map(|place| std::fs::read_to_string(place).ok())
        .find(|text| of_the_engine(text))
        .unwrap_or_else(|| panic!("no sqlite3.h of SQLite {version} among {places:?}"))
}

/// The action codes the header defines, name and number.
fn codes_of(header: &str) -> BTreeSet<(String, i32)> {
    let section = header
        .split("CAPI3REF: Authorizer Action Codes")
        .nth(1)
        .and_then(|rest| rest.split("CAPI3REF:").next())
        .expect("the header has the section of the action codes");
    section
        .lines()
        .filter_map(|line| {
            let mut words = line.strip_prefix("#define ")?.split_whitespace();
            Some((words.next()?.to_owned(), words.next()?.parse().ok()?))
        })
        .collect()
}

#[test]
fn every_action_code_of_the_header_has_a_line() {
    let header = codes_of(&header_of_the_engine());
    let lines: BTreeSet<(String, i32)> =
        ACTIONS.iter().map(|line| (line.name.to_owned(), line.code)).collect();
    assert_eq!(lines.len(), ACTIONS.len(), "a code has two lines");
    assert!(header.len() >= 33, "the header was not read as it is written: {header:?}");
    let unknown: Vec<_> = header.difference(&lines).collect();
    assert!(
        unknown.is_empty(),
        "sqlite3.h has action codes that no line of ACTIONS classifies: {unknown:?}. The \
         library refuses them; decide what each is, here and in src/policy.rs"
    );
    let gone: Vec<_> = lines.difference(&header).collect();
    assert!(gone.is_empty(), "ACTIONS has lines the header does not: {gone:?}");
}

fn stock() -> Connection {
    let conn = Connection::open_in_memory().unwrap();
    conn.execute_batch(FIXTURE).unwrap();
    conn
}

#[test]
fn each_line_is_about_the_action_it_names() {
    for line in ACTIONS {
        let mut conn = stock();
        conn.execute_batch(line.only_in_stock).unwrap();
        let asked = Arc::new(Mutex::new(false));
        let (seen, is) = (asked.clone(), line.is);
        conn.authorizer(Some(move |question: AuthContext<'_>| {
            if is(&question.action) {
                *seen.lock().unwrap() = true;
            }
            Authorization::Allow
        }))
        .unwrap();
        conn.execute_batch(line.sql).unwrap_or_else(|why| panic!("{}: {why}", line.name));
        assert!(*asked.lock().unwrap(), "`{}` does not ask about {}", line.sql, line.name);
    }
}

/// The fixture as a snapshot of a database with `opts`. It is made on a
/// fork, which no policy holds.
fn fixture(opts: Options) -> Snapshot {
    let db = Db::new(opts).unwrap();
    let fork = db.fork().unwrap();
    fork.conn().execute_batch(FIXTURE).unwrap();
    fork.into_snapshot().unwrap()
}

/// What a pooled connection says to `sql`: nothing, or SQLite's refusal, or
/// another error.
#[derive(Debug, PartialEq, Eq)]
enum Said {
    Ran,
    Refused,
    Failed(String),
}

/// Whether an error is the authorizer's refusal. SQLite says it in three
/// ways: `SQLITE_AUTH` for a statement and for a column, each with a
/// message of its own, and a plain error for a function.
fn is_refusal(why: &Error) -> bool {
    let Error::Sqlite(why) = why else { return false };
    why.sqlite_error_code() == Some(ErrorCode::AuthorizationForStatementDenied)
        || why.to_string().contains("not authorized to use function")
}

/// An error of SQLite as its extended code and its words.
fn said_by_sqlite(why: &forklite::rusqlite::Error) -> (Option<i32>, String) {
    (why.sqlite_error().map(|error| error.extended_code.get()), why.to_string())
}

fn say(snapshot: &Snapshot, sql: &str) -> Said {
    match snapshot.read(|conn| conn.execute_batch(sql)) {
        Ok(()) => Said::Ran,
        Err(why) if is_refusal(&why) => Said::Refused,
        Err(why) => Said::Failed(why.to_string()),
    }
}

/// Holds the library to the table: every statement under every preset, and
/// under no policy. `Err` says what did not go as its line says.
fn the_library_answers_as_the_lines_say(with: &Options) -> Result<(), String> {
    let under = |policy| fixture(Options { policy, ..with.clone() });
    let (trusted, presets) =
        (under(Policy::Trusted), PRESETS.map(|policy| (policy, under(policy))));
    for line in ACTIONS {
        if line.only_in_stock.is_empty() {
            // The statement is sound: a refusal below is the policy's.
            if say(&trusted, line.sql) != Said::Ran {
                return Err(format!("{}: `{}` does not run without a policy", line.name, line.sql));
            }
        }
        for (policy, snapshot) in &presets {
            let said = say(snapshot, line.sql);
            let as_the_line_says = match (allows(*policy, line.least), &said) {
                (true, Said::Ran) | (false, Said::Refused) => true,
                // What the statement needs cannot exist on a pooled
                // connection, and SQLite may say so before it asks.
                (false, Said::Failed(_)) => !line.only_in_stock.is_empty(),
                _ => false,
            };
            if !as_the_line_says {
                return Err(format!("{}: `{}` under {policy:?}: {said:?}", line.name, line.sql));
            }
        }
    }
    for (sql, least) in MORE {
        if say(&trusted, sql) != Said::Ran {
            return Err(format!("`{sql}` does not run without a policy"));
        }
        for (policy, snapshot) in &presets {
            let said = say(snapshot, sql);
            let expected = if allows(*policy, *least) { Said::Ran } else { Said::Refused };
            if said != expected {
                return Err(format!("`{sql}` under {policy:?}: {said:?}"));
            }
        }
    }
    Ok(())
}

#[test]
fn each_statement_is_refused_where_its_line_says() {
    assert_eq!(the_library_answers_as_the_lines_say(&Options::default()), Ok(()));
}

#[cfg(feature = "internal-test-variants")]
#[test]
fn without_the_authorizer_what_a_policy_refuses_runs() {
    let broken = Options { fault: forklite::Fault::NoAuthorizer, ..Options::default() };
    let said = the_library_answers_as_the_lines_say(&broken);
    assert!(said.is_err(), "the table holds with no authorizer on the connection");

    // What stands behind the authorizer still stands. Under the preset
    // that only reads, SQLite itself fails a statement that would write,
    // and under every preset it attaches nothing.
    let read_only = fixture(Options { policy: Policy::ReadOnly, ..broken.clone() });
    for sql in ["INSERT INTO t(v) VALUES ('c')", "DROP TABLE u", "CREATE TABLE n(a)"] {
        let said = read_only.read(|conn| conn.execute_batch(sql)).unwrap_err();
        assert!(
            matches!(&said, Error::Sqlite(why)
            if why.sqlite_error_code() == Some(ErrorCode::ReadOnly)),
            "`{sql}`: {said}"
        );
    }
    assert_eq!(read_only.read(count).unwrap(), 2);
    for policy in PRESETS {
        let base = fixture(Options { policy, ..broken.clone() });
        for sql in ["ATTACH ':memory:' AS other", "VACUUM"] {
            let said = say(&base, sql);
            assert!(matches!(said, Said::Failed(_)), "{policy:?}: `{sql}`: {said:?}");
        }
    }
}

// ---------------------------------------------------------------------
// The library's own statements.

fn count(conn: &Connection) -> forklite::rusqlite::Result<i64> {
    conn.query_row("SELECT count(*) FROM t", [], |row| row.get(0))
}

#[test]
fn the_library_opens_and_ends_its_transaction_under_every_preset() {
    for policy in PRESETS {
        let base = fixture(Options { policy, ..Options::default() });
        let writes = allows(policy, Least::Dml);

        // `apply` begins and commits in SQL no preset gives the closure.
        let applied = base.apply(|tx| tx.execute("INSERT INTO t(v) VALUES ('c')", []));
        match applied {
            Ok((1, next)) if writes => assert_eq!(next.read(count).unwrap(), 3, "{policy:?}"),
            Err(why) if !writes => assert!(is_refusal(&why), "{policy:?}: {why}"),
            other => panic!("{policy:?}: {:?}", other.map(|(rows, _)| rows)),
        }
        let ((), same) = base.apply(|tx| count(tx).map(|rows| assert_eq!(rows, 2))).unwrap();
        assert_eq!(same.read(count).unwrap(), 2, "{policy:?}");

        // And so does a transaction that is handed out, committed or not.
        let mut open = base.begin().unwrap();
        let wrote = open.conn().unwrap().execute("DELETE FROM t WHERE id = 1", []);
        assert_eq!(wrote.is_ok(), writes, "{policy:?}: {wrote:?}");
        let next = open.commit().unwrap();
        assert_eq!(next.read(count).unwrap(), if writes { 1 } else { 2 }, "{policy:?}");
        let mut open = base.begin().unwrap();
        open.rollback();
        drop(base.begin().unwrap());
        assert_eq!(base.read(count).unwrap(), 2, "{policy:?}");
    }
}

#[test]
fn a_statement_cannot_end_the_transaction_it_runs_in() {
    const ENDS: [&str; 5] = ["COMMIT", "END", "ROLLBACK", "BEGIN", "COMMIT; BEGIN"];
    for policy in PRESETS {
        let base = fixture(Options { policy, ..Options::default() });
        let ((), next) = base
            .apply(|tx| {
                for sql in ENDS {
                    let said = tx.execute_batch(sql).map_err(Error::Sqlite);
                    assert!(said.as_ref().is_err_and(is_refusal), "{policy:?}: `{sql}`: {said:?}");
                    assert!(!tx.is_autocommit(), "{policy:?}: `{sql}` ended the transaction");
                }
                Ok(())
            })
            .unwrap();
        assert_eq!(next.read(count).unwrap(), 2);

        let mut open = base.begin().unwrap();
        for sql in ENDS {
            let conn = open.conn().unwrap();
            let said = conn.execute_batch(sql).map_err(Error::Sqlite);
            assert!(said.as_ref().is_err_and(is_refusal), "{policy:?}: `{sql}`: {said:?}");
            assert!(!conn.is_autocommit(), "{policy:?}: `{sql}` ended the transaction");
        }
        open.commit().unwrap();
    }
    // Without a policy the same statements do what they say, so the
    // refusals above are the policy's.
    let trusted = fixture(Options::default());
    let open = trusted.begin().unwrap();
    open.conn().unwrap().execute_batch("COMMIT").unwrap();
    assert!(open.conn().unwrap().is_autocommit());
}

#[test]
fn the_pool_stays_warm_under_a_policy() {
    for policy in PRESETS {
        let db = Db::new(Options { policy, ..Options::default() }).unwrap();
        let fork = db.fork().unwrap();
        fork.conn().execute_batch(FIXTURE).unwrap();
        let base = fork.into_snapshot().unwrap();
        let mut calls = 0;
        let mut head = base.clone();
        for round in 0..5 {
            // A call that works, a call that is refused, a transaction that
            // is abandoned, and one that fails for a reason of its own.
            head.read(count).unwrap();
            assert!(head.read(|conn| conn.execute_batch("PRAGMA cache_size = 1")).is_err());
            assert!(head.apply(|tx| tx.execute_batch("ATTACH ':memory:' AS other")).is_err());
            assert!(head.apply(|tx| tx.execute_batch("SELECT * FROM missing")).is_err());
            drop(head.begin().unwrap());
            let mut open = head.begin().unwrap();
            let _ = open.conn().unwrap().execute("INSERT INTO t(v) VALUES ('p')", []);
            head = open.commit().unwrap();
            calls += 6;
            // The schema changes under the widest preset, and the
            // connection that changed it serves the snapshot it made.
            if allows(policy, Least::DmlDdl) {
                let made = head.apply(|tx| tx.execute_batch(&format!("CREATE TABLE r{round}(a)")));
                head = made.unwrap().1;
                calls += 1;
            }
        }
        let stats = db.stats();
        assert_eq!(
            (stats.pool_opened, stats.pool_reused, stats.pool_discarded),
            (1, calls - 1, 0),
            "{policy:?}"
        );
    }
}

// ---------------------------------------------------------------------
// What a statement leaves behind, refused or not.

fn rows_of(conn: &Connection, sql: &str) -> forklite::rusqlite::Result<Vec<Vec<Value>>> {
    let mut stmt = conn.prepare(sql)?;
    let width = stmt.column_count();
    let mut rows = stmt.query([])?;
    let mut out = Vec::new();
    while let Some(row) = rows.next()? {
        out.push((0..width).map(|i| row.get(i)).collect::<forklite::rusqlite::Result<_>>()?);
    }
    Ok(out)
}

/// Everything a database holds: the rows of its schema, and the rows of
/// each table, the tables a module keeps for itself among them, with their
/// rowids where a table has them.
fn held(conn: &Connection) -> Vec<(String, Vec<Vec<Value>>)> {
    let schema =
        rows_of(conn, "SELECT type, name, tbl_name, sql FROM sqlite_schema ORDER BY type, name")
            .unwrap();
    let mut out = Vec::new();
    for object in &schema {
        let (Value::Text(kind), Value::Text(name)) = (&object[0], &object[1]) else { continue };
        if kind != "table" {
            continue;
        }
        let rows = rows_of(conn, &format!("SELECT rowid, * FROM \"{name}\" ORDER BY rowid"))
            .or_else(|_| {
                let all = format!("SELECT * FROM \"{name}\"");
                let width = conn.prepare(&all)?.column_count();
                let order: Vec<String> = (1..=width).map(|i| i.to_string()).collect();
                rows_of(conn, &format!("{all} ORDER BY {}", order.join(", ")))
            })
            .unwrap_or_else(|why| panic!("{name}: {why}"));
        out.push((name.clone(), rows));
    }
    out.push(("sqlite_schema".to_owned(), schema));
    out
}

/// A stock database with what `twin` holds, copied by the backup API.
fn copy_of(twin: &Connection) -> Connection {
    let mut copy = Connection::open_in_memory().unwrap();
    Backup::new(twin, &mut copy).unwrap().step(-1).unwrap();
    copy
}

/// The tables of the fixture that every preset reads.
const PLAIN: &str = "SELECT 't', id, v FROM t UNION ALL SELECT 'u', a, b FROM u \
                     UNION ALL SELECT 's', id, v FROM s ORDER BY 1, 2, 3";

/// Every statement of the two tables above, under every preset, in each of
/// the three pooled calls, against a stock SQLite database that is given
/// what the policy let through and nothing else.
///
/// - **The refusal has a name.** What the line does not allow fails with
///   SQLite's refusal in `apply` and on a transaction from `begin`, as the
///   test of the table holds for `read`. Seven statements SQLite fails
///   inside a transaction before it asks, and those fail with the error,
///   code and words, that a stock database gives them there.
/// - **A call keeps all of its work or none.** A `read` keeps nothing. An
///   `apply` whose statement is refused gives no snapshot, and one whose
///   statement runs gives what the stock database holds after the same
///   statement. A transaction from `begin` writes a row, runs the
///   statement, writes another and commits: what it gives is the stock
///   database with the two rows, and with the statement where it ran. A
///   refused statement leaves no trace and does not end the transaction.
/// - **The snapshot the calls were made on does not change**, and neither
///   does what the next pooled call reads of it. The first is read on a new
///   connection, with everything the database holds and the integrity
///   check. The second is a pooled read.
/// - **The connection a call gave back serves the next one.** A call that
///   left the file as it was gives back a connection the next read of the
///   snapshot takes: the counters of the pool say none was opened and one
///   reused, and a transaction left open or a page left in a cache would
///   show in what that read sees. The fixture has virtual tables, so a call
///   that changed anything makes a snapshot with a schema id of its own. It
///   gives its connection back for the snapshot it made, and it is that snapshot
///   whose pooled read takes it and is held to the stock database; the read
///   of the first snapshot then finds no connection of its id, and what
///   it reads is still held.
/// - **No connection is lost to a refusal.** The only connections closed
///   are those of a `read` that changed the file or left a transaction of
///   its own open.
#[test]
fn a_statement_keeps_what_its_call_keeps_and_nothing_else() {
    const BEFORE: &str = "INSERT INTO t(v) VALUES ('before')";
    const AFTER: &str = "INSERT INTO u VALUES ('after', 1)";
    let twin = stock();
    let (as_made, plain) = (held(&twin), rows_of(&twin, PLAIN).unwrap());
    let lines: Vec<(&str, Least)> =
        ACTIONS.iter().map(|line| (line.sql, line.least)).chain(MORE.iter().copied()).collect();

    for policy in PRESETS {
        let db = Db::new(Options { policy, ..Options::default() }).unwrap();
        let fork = db.fork().unwrap();
        fork.conn().execute_batch(FIXTURE).unwrap();
        let base = fork.into_snapshot().unwrap();
        let writes = allows(policy, Least::Dml);
        let same = |what: &str, snapshot: &Snapshot, expected: &Connection| {
            let fork = snapshot.fork().unwrap();
            assert_eq!(held(fork.conn()), held(expected), "{policy:?}: {what}");
        };
        // The connections a pooled read opened and reused.
        let counted = |read: &dyn Fn()| {
            let before = db.stats();
            read();
            let after = db.stats();
            (after.pool_opened - before.pool_opened, after.pool_reused - before.pool_reused)
        };
        // `same_schema` says the call before gave back a connection that
        // has the schema id of `base`. The read then takes that connection.
        let unchanged = |what: &str, same_schema: bool| {
            let pool = counted(&|| {
                let pooled = base.read(|conn| rows_of(conn, PLAIN)).unwrap();
                assert_eq!(pooled, plain, "{policy:?}: the next pooled read after {what}");
            });
            if same_schema {
                assert_eq!(pool, (0, 1), "{policy:?}: connections opened and reused after {what}");
            }
            let fork = base.fork().unwrap();
            assert_eq!(held(fork.conn()), as_made, "{policy:?}: the snapshot after {what}");
        };
        // What a call kept, read through the pool: on the connection the
        // call gave back, which is filed under the schema of what it kept.
        let kept = |what: &str, next: &Snapshot, expected: &Connection| {
            let pool = counted(&|| {
                let pooled = next.read(|conn| rows_of(conn, PLAIN)).ok();
                assert_eq!(pooled, rows_of(expected, PLAIN).ok(), "{policy:?}: {what}, pooled");
            });
            assert_eq!(pool, (0, 1), "{policy:?}: connections opened and reused for {what}");
        };
        let refused = |what: &str, sql: &str, why: &Error| {
            if is_refusal(why) {
                return;
            }
            // Inside a transaction SQLite may fail a statement before it
            // asks: one that cannot run in a transaction, one about
            // something temporary that cannot exist here. Then the stock
            // database fails it too, and with the same error.
            let stock = copy_of(&twin);
            stock.execute_batch("BEGIN").unwrap();
            let there = stock.execute_batch(sql).err().map(|why| said_by_sqlite(&why));
            let here = match why {
                Error::Sqlite(why) => Some(said_by_sqlite(why)),
                _ => None,
            };
            assert!(
                here.is_some() && here == there,
                "{policy:?}: `{sql}` {what}: {why}, and on stock SQLite: {there:?}"
            );
        };

        for (sql, least) in &lines {
            let allowed = allows(policy, *least);

            // A `read` has no transaction of the library's around it. One
            // that changed the file, or left a transaction of its own open,
            // which a savepoint does, costs its connection: it is closed and
            // not reused. A fork says which statements those are, and the
            // change counter SQLite keeps in the header whether one changed
            // the file.
            let alone = base.fork().unwrap();
            let counter = |snapshot: &Snapshot| snapshot.export_bytes()[24..28].to_vec();
            let before = counter(&base);
            let closes = allowed
                && alone.conn().execute_batch(sql).is_ok()
                && (!alone.conn().is_autocommit() || counter(&alone.snapshot().unwrap()) != before);

            let closed = db.stats().pool_discarded;
            let _ = base.read(|conn| conn.execute_batch(sql));
            unchanged(&format!("a read of `{sql}`"), !closes);
            let closed_by_read = db.stats().pool_discarded - closed;
            assert_eq!(closed_by_read, u64::from(closes), "{policy:?}: a read of `{sql}`");

            let same_schema = match base.apply(|tx| tx.execute_batch(sql)) {
                Ok(((), next)) => {
                    assert!(allowed, "{policy:?}: `{sql}` ran in apply");
                    let expected = copy_of(&twin);
                    expected.execute_batch(&format!("BEGIN; {sql}; COMMIT")).unwrap();
                    same(&format!("apply of `{sql}`"), &next, &expected);
                    kept(&format!("apply of `{sql}`"), &next, &expected);
                    counter(&next) == before
                }
                Err(why) => {
                    assert!(!allowed, "{policy:?}: `{sql}` in apply: {why}");
                    refused("in apply", sql, &why);
                    true
                }
            };
            unchanged(&format!("an apply of `{sql}`"), same_schema);

            for end in ["commit", "rollback", "drop"] {
                let mut open = base.begin().unwrap();
                let expected = copy_of(&twin);
                // The statement in between may have dropped the table this
                // one writes to. Then both fail.
                let both = |more: &str| {
                    let here = open.conn().unwrap().execute_batch(more).is_ok();
                    let there = expected.execute_batch(more).is_ok();
                    assert_eq!(here, there, "{policy:?}: `{more}` with `{sql}`");
                };
                if writes {
                    both(BEFORE);
                }
                match open.conn().unwrap().execute_batch(sql) {
                    Ok(()) => {
                        assert!(allowed, "{policy:?}: `{sql}` ran in a transaction");
                        expected.execute_batch(sql).unwrap();
                    }
                    Err(why) => {
                        assert!(!allowed, "{policy:?}: `{sql}` in a transaction: {why}");
                        refused("in a transaction", sql, &Error::Sqlite(why));
                    }
                }
                assert!(!open.conn().unwrap().is_autocommit(), "{policy:?}: `{sql}` ended it");
                if writes {
                    both(AFTER);
                }
                // A transaction that is rolled back or dropped leaves its
                // connection with the schema id it had.
                let same_schema = match end {
                    "commit" => {
                        let next = open.commit().unwrap();
                        same(&format!("a transaction with `{sql}`"), &next, &expected);
                        kept(&format!("a transaction with `{sql}`"), &next, &expected);
                        counter(&next) == before
                    }
                    "rollback" => {
                        open.rollback();
                        true
                    }
                    _ => {
                        drop(open);
                        true
                    }
                };
                unchanged(&format!("a transaction with `{sql}`, then {end}"), same_schema);
            }
            assert_eq!(
                db.stats().pool_discarded,
                closed + closed_by_read,
                "{policy:?}: `{sql}` cost a connection"
            );
        }

        let check: String = base
            .fork()
            .unwrap()
            .conn()
            .query_row("PRAGMA integrity_check", [], |r| r.get(0))
            .unwrap();
        assert_eq!(check, "ok", "{policy:?}");
    }
}

// ---------------------------------------------------------------------
// How long the SQL of a call may run.

/// Counts without end.
const ENDLESS: &str = "WITH RECURSIVE c(x) AS (SELECT 1 UNION ALL SELECT x + 1 FROM c) \
                       SELECT count(*) FROM c";
/// Writes without end.
const ENDLESS_WRITE: &str = "WITH RECURSIVE c(x) AS (SELECT 1 UNION ALL SELECT x + 1 FROM c) \
                             INSERT INTO t(v) SELECT x FROM c";

const BUDGET: Duration = Duration::from_millis(150);
/// How late a statement may be stopped on a machine that is busy with
/// other tests. Without a deadline the statements above do not end at all.
const SLACK: Duration = Duration::from_secs(20);

fn is_interrupt(why: &Error) -> bool {
    matches!(why, Error::Sqlite(why)
        if why.sqlite_error_code() == Some(ErrorCode::OperationInterrupted))
}

/// Runs a call that cannot end by itself, and holds it to its budget.
fn stopped<T>(what: &str, call: impl FnOnce() -> Result<T, Error>) {
    stopped_since(Instant::now(), what, call);
}

/// The same for a statement whose time began at `started`, before this
/// function was called: that of a transaction counts from the moment the
/// transaction was handed out.
fn stopped_since<T>(started: Instant, what: &str, call: impl FnOnce() -> Result<T, Error>) {
    let said = call().map(|_| ()).unwrap_err();
    let took = started.elapsed();
    assert!(is_interrupt(&said), "{what}: {said}");
    assert!(took >= BUDGET, "{what}: stopped after {took:?}, before its budget of {BUDGET:?}");
    assert!(took < BUDGET + SLACK, "{what}: stopped after {took:?}");
}

#[test]
fn a_statement_that_never_ends_stops_within_its_budget() {
    for policy in [Policy::Trusted, Policy::ReadOnly, Policy::DmlDdl] {
        let db = Db::new(Options { policy, deadline: Some(BUDGET), ..Options::default() }).unwrap();
        let fork = db.fork().unwrap();
        fork.conn().execute_batch(FIXTURE).unwrap();
        // One connection serves every call below only without these.
        fork.conn().execute_batch("DROP TABLE f; DROP TABLE h; DROP TABLE g;").unwrap();
        let base = fork.into_snapshot().unwrap();
        let writes = allows(policy, Least::Dml);
        let endless = if writes { ENDLESS_WRITE } else { ENDLESS };

        stopped("read", || base.read(|conn| conn.execute_batch(ENDLESS)));
        stopped("apply", || base.apply(|tx| tx.execute_batch(endless)));
        // A call that goes on after it was stopped is stopped again, and
        // what it wrote before is not kept.
        stopped("apply, twice", || {
            base.apply(|tx| {
                if writes {
                    tx.execute("DELETE FROM t", [])?;
                }
                assert!(tx.execute_batch(endless).is_err());
                tx.execute_batch(ENDLESS)
            })
        });
        // A transaction that was handed out has the same time, counted
        // from the moment it was handed out, and commits what it wrote
        // before the time was up: the commit is the library's.
        let handed_out = Instant::now();
        let mut open = base.begin().unwrap();
        if writes {
            open.conn().unwrap().execute("DELETE FROM t WHERE id = 1", []).unwrap();
        }
        stopped_since(handed_out, "begin", || {
            open.conn().unwrap().execute_batch(ENDLESS).map_err(Error::Sqlite)
        });
        let kept = open.commit().unwrap();
        assert_eq!(kept.read(count).unwrap(), if writes { 1 } else { 2 }, "{policy:?}");
        let handed_out = Instant::now();
        let open = base.begin().unwrap();
        stopped_since(handed_out, "begin, abandoned", || {
            open.conn().unwrap().execute_batch(endless).map_err(Error::Sqlite)
        });
        drop(open);

        // Each call has its own time: the calls that follow run, also
        // after a wait longer than the budget, on the connection that
        // served the ones that were stopped.
        std::thread::sleep(BUDGET * 2);
        assert_eq!(base.read(count).unwrap(), 2, "{policy:?}");
        let ((), same) = base.apply(|tx| count(tx).map(|rows| assert_eq!(rows, 2))).unwrap();
        assert_eq!(same.read(count).unwrap(), 2, "{policy:?}");
        let stats = db.stats();
        assert_eq!((stats.pool_opened, stats.pool_discarded), (1, 0), "{policy:?}");
    }
}

/// SQLite counts the instructions of a prepared statement across its runs
/// and asks the progress handler at every thousandth. The library keeps one
/// statement prepared on each pooled connection, the look at
/// `sqlite_temp_schema` before the connection goes back to the pool, so
/// after enough calls that statement is the one asked about. With a budget
/// of nothing the clock is always up: if the library's own statements were
/// held to it, that look would be stopped and the connection closed.
#[test]
fn the_statements_of_the_library_are_not_held_to_the_deadline() {
    let db = Db::new(Options { deadline: Some(Duration::ZERO), ..Options::default() }).unwrap();
    let fork = db.fork().unwrap();
    fork.conn().execute_batch(FIXTURE).unwrap();
    let mut head = fork.into_snapshot().unwrap();
    for round in 0..2_000 {
        assert_eq!(head.read(count).unwrap(), 2 + round);
        let (_, next) = head.apply(|tx| tx.execute("INSERT INTO t(v) VALUES ('d')", [])).unwrap();
        let mut open = next.begin().unwrap();
        open.conn().unwrap().execute("DELETE FROM t WHERE id = 1", []).unwrap();
        open.rollback();
        head = next;
    }
    // A statement of the call that runs long enough to be asked about is
    // stopped at once.
    assert!(head.read(|conn| conn.execute_batch(ENDLESS)).is_err_and(|why| is_interrupt(&why)));
    let stats = db.stats();
    assert_eq!((stats.pool_opened, stats.pool_discarded), (1, 0));
}

/// The deadline is a time on the clock, from the moment a connection is
/// handed to a call. What the caller's own code takes between two
/// statements counts, and a statement SQLite does not ask about, because it
/// ends within a thousand instructions, is not stopped at all.
#[test]
fn the_time_of_a_call_runs_while_its_own_code_does() {
    // Long enough to be asked about many times, and over in milliseconds.
    let brief = "WITH RECURSIVE c(x) AS (SELECT 1 UNION ALL SELECT x + 1 FROM c WHERE x < 20000) \
                 SELECT count(*) FROM c";
    let rows = |conn: &Connection| conn.query_row(brief, [], |row| row.get::<_, i64>(0));
    let base = fixture(Options { deadline: Some(BUDGET), ..Options::default() });
    assert_eq!(base.read(rows).unwrap(), 20_000);
    let late = base.read(|conn| {
        std::thread::sleep(BUDGET * 2);
        // Not asked about: it runs to its end after the time is up.
        assert_eq!(count(conn)?, 2);
        rows(conn)
    });
    assert!(late.as_ref().is_err_and(is_interrupt), "{late:?}");
    // The next call has its own time.
    assert_eq!(base.read(rows).unwrap(), 20_000);

    // A script of statements that are each too short to be asked about
    // runs to its end with no time at all.
    let none = fixture(Options { deadline: Some(Duration::ZERO), ..Options::default() });
    let script: String = (0..2_000).map(|_| "INSERT INTO t(v) VALUES ('x');").collect();
    let ((), after) = none.apply(|tx| tx.execute_batch(&script)).unwrap();
    assert_eq!(after.read(count).unwrap(), 2_002);
    // One of them kept prepared is asked about on some run, and stopped.
    let stopped_at = none.apply(|tx| {
        let mut insert = tx.prepare_cached("INSERT INTO t(v) VALUES ('x')")?;
        for run in 0..100_000 {
            insert.execute([]).inspect_err(|_| assert!(run > 0, "stopped on its first run"))?;
        }
        Ok(())
    });
    assert!(stopped_at.as_ref().is_err_and(is_interrupt), "{:?}", stopped_at.err());
}

#[test]
fn without_a_deadline_a_long_statement_runs_to_its_end() {
    let base = fixture(Options::default());
    let long = "WITH RECURSIVE c(x) AS (SELECT 1 UNION ALL SELECT x + 1 FROM c WHERE x < 2000000) \
                SELECT count(*) FROM c";
    let rows: i64 = base.read(|conn| conn.query_row(long, [], |row| row.get(0))).unwrap();
    assert_eq!(rows, 2_000_000);
    // And with one that is long enough, the same statement.
    let roomy =
        fixture(Options { deadline: Some(Duration::from_secs(3600)), ..Options::default() });
    let rows: i64 = roomy.read(|conn| conn.query_row(long, [], |row| row.get(0))).unwrap();
    assert_eq!(rows, 2_000_000);
}

// ---------------------------------------------------------------------
// Pragmas.

/// The pragmas that ask about the schema or the content and change
/// nothing, with an argument or without.
const PRAGMAS_THAT_ASK: &[&str] = &[
    "foreign_key_check",
    "foreign_key_list",
    "index_info",
    "index_list",
    "index_xinfo",
    "table_info",
    "table_list",
    "table_xinfo",
];

/// The pragmas that may be read and not set.
const PRAGMAS_THAT_READ: &[&str] = &[
    "application_id",
    "collation_list",
    "data_version",
    "encoding",
    "foreign_keys",
    "freelist_count",
    "page_count",
    "page_size",
    "schema_version",
    "user_version",
];

/// Every other pragma of the bundled SQLite. Each sets something of the
/// connection or of the file, runs something, or is about the host.
#[rustfmt::skip]
const REFUSED_PRAGMAS: &[&str] = &[
    "analysis_limit", "auto_vacuum", "automatic_index", "busy_timeout", "cache_size",
    "cache_spill", "case_sensitive_like", "cell_size_check", "checkpoint_fullfsync",
    "compile_options", "count_changes", "database_list",
    "default_cache_size", "defer_foreign_keys", "empty_result_callbacks", "full_column_names",
    "fullfsync", "function_list", "hard_heap_limit", "ignore_check_constraints",
    "incremental_vacuum", "integrity_check", "journal_mode", "journal_size_limit",
    "legacy_alter_table", "locking_mode", "max_page_count", "mmap_size", "module_list",
    "optimize", "pragma_list", "query_only", "quick_check", "read_uncommitted", "recursive_triggers", "reverse_unordered_selects",
    "secure_delete", "short_column_names", "shrink_memory", "soft_heap_limit", "synchronous",
    "temp_store", "temp_store_directory", "threads", "trusted_schema", "wal_autocheckpoint",
    "wal_checkpoint", "writable_schema",
];

/// Pragmas that SQLite has on one platform only, each about a place of the
/// host. Refused where they are.
const REFUSED_PRAGMAS_OF_ONE_PLATFORM: &[&str] = &[
    // Windows.
    "data_store_directory",
    // macOS.
    "lock_proxy_file",
];

#[test]
fn every_pragma_of_the_engine_is_allowed_or_refused_on_purpose() {
    let engine: Vec<String> = {
        let conn = stock();
        let mut stmt = conn.prepare("SELECT name FROM pragma_pragma_list ORDER BY name").unwrap();
        stmt.query_map([], |row| row.get(0)).unwrap().map(Result::unwrap).collect()
    };
    let snapshot = fixture(Options { policy: Policy::DmlDdl, ..Options::default() });
    // The question is asked when the statement is compiled, and a pragma
    // that is only compiled has set nothing.
    let refused = |sql: &str| {
        let said = snapshot.read(|conn| conn.prepare(sql).map(|_| ()));
        match said {
            Ok(()) => false,
            Err(why) if is_refusal(&why) => true,
            Err(why) => panic!("`{sql}`: {why}"),
        }
    };
    let mut unknown = Vec::new();
    for name in &engine {
        let asks = PRAGMAS_THAT_ASK.contains(&name.as_str());
        let reads = PRAGMAS_THAT_READ.contains(&name.as_str());
        let never = REFUSED_PRAGMAS.contains(&name.as_str())
            || REFUSED_PRAGMAS_OF_ONE_PLATFORM.contains(&name.as_str());
        if u8::from(asks) + u8::from(reads) + u8::from(never) != 1 {
            unknown.push(name.clone());
            continue;
        }
        // Under the widest preset, so a refusal is not about the preset.
        assert_eq!(refused(&format!("PRAGMA {name}")), never, "PRAGMA {name}");
        assert_eq!(refused(&format!("PRAGMA main.{name}")), never, "PRAGMA main.{name}");
        assert_eq!(refused(&format!("PRAGMA {name} = t")), !asks, "PRAGMA {name} = t");
        assert_eq!(refused(&format!("PRAGMA {name}(t)")), !asks, "PRAGMA {name}(t)");
        assert!(refused(&format!("PRAGMA temp.{name}")), "PRAGMA temp.{name}");
    }
    assert!(
        unknown.is_empty(),
        "the engine has pragmas that are in none of the three lists of this file, or in two: \
         {unknown:?}. The library refuses them; decide what each is, here and in src/policy.rs"
    );
    let gone: Vec<_> = PRAGMAS_THAT_ASK
        .iter()
        .chain(PRAGMAS_THAT_READ)
        .chain(REFUSED_PRAGMAS)
        .filter(|name| !engine.iter().any(|known| known == *name))
        .collect();
    assert!(gone.is_empty(), "the engine has no pragma of these names: {gone:?}");
}

// ---------------------------------------------------------------------
// What SQLite is set to on a connection under a policy.

/// The switches a policy sets, as a pooled connection has them.
fn settings(conn: &Connection) -> forklite::rusqlite::Result<[i32; 8]> {
    let on = |switch| conn.db_config(switch).map(i32::from);
    Ok([
        on(DbConfig::SQLITE_DBCONFIG_DEFENSIVE)?,
        on(DbConfig::SQLITE_DBCONFIG_TRUSTED_SCHEMA)?,
        on(DbConfig::SQLITE_DBCONFIG_ENABLE_FTS3_TOKENIZER)?,
        on(DbConfig::SQLITE_DBCONFIG_ENABLE_ATTACH_CREATE)?,
        on(DbConfig::SQLITE_DBCONFIG_ENABLE_ATTACH_WRITE)?,
        conn.limit(Limit::SQLITE_LIMIT_ATTACHED)?,
        conn.limit(Limit::SQLITE_LIMIT_WORKER_THREADS)?,
        conn.limit(Limit::SQLITE_LIMIT_LENGTH)?,
    ])
}

const MAX_VALUE_BYTES: i32 = 64 * 1024 * 1024;

#[test]
fn a_connection_under_a_policy_is_set_against_sql_that_is_not_trusted() {
    // What the caller's hook sets comes first and does not stay.
    let unset: forklite::ConnectHook = Arc::new(|conn| {
        conn.set_db_config(DbConfig::SQLITE_DBCONFIG_DEFENSIVE, false)?;
        conn.set_db_config(DbConfig::SQLITE_DBCONFIG_TRUSTED_SCHEMA, true)?;
        conn.set_limit(Limit::SQLITE_LIMIT_ATTACHED, 5)?;
        Ok(())
    });
    for policy in PRESETS {
        for on_connect in [None, Some(unset.clone())] {
            let base = fixture(Options { policy, on_connect, ..Options::default() });
            assert_eq!(
                base.read(settings).unwrap(),
                [1, 0, 0, 0, 0, 0, 0, MAX_VALUE_BYTES],
                "{policy:?}"
            );
            // A value over the bound is not made, and one at the bound is.
            let length = |bytes: i32| {
                base.read(|conn| {
                    conn.query_row("SELECT length(zeroblob(?1))", [bytes], |r| r.get::<_, i32>(0))
                })
            };
            assert_eq!(length(MAX_VALUE_BYTES).unwrap(), MAX_VALUE_BYTES, "{policy:?}");
            let over = length(MAX_VALUE_BYTES + 1).unwrap_err();
            assert!(
                matches!(&over, Error::Sqlite(why)
                if why.sqlite_error_code() == Some(ErrorCode::TooBig)),
                "{policy:?}: {over}"
            );
            // The authorizer lets a preset that writes write to any table
            // that is not SQLite's own. The tables a virtual table keeps its
            // index in are such tables, and SQLite's defensive mode is what
            // keeps a statement out of them.
            if allows(policy, Least::Dml) {
                let said = say(&base, "DELETE FROM f_data");
                assert!(
                    matches!(&said, Said::Failed(why) if why.contains("may not be modified")),
                    "{policy:?}: {said:?}"
                );
            }
        }
    }
    // Without a policy a connection is as SQLite makes it.
    let trusted = fixture(Options::default());
    let [defensive, .., attached, _, length] = trusted.read(settings).unwrap();
    assert_eq!((defensive, attached, length), (0, 10, 1_000_000_000));
    assert_eq!(say(&trusted, "DELETE FROM f_data"), Said::Ran);
}

fn is_misuse_of_the_hook(why: &Error) -> bool {
    matches!(why, Error::Sqlite(why)
        if why.sqlite_error_code() == Some(ErrorCode::ApiMisuse)
            && why.to_string().contains("`Options::on_connect` left"))
}

/// A policy answers for `main` alone, and the rule for reads counts on
/// there being nothing else: SQLite does not always say which database a
/// table it asks about is in. The SQL of a call can attach nothing and make
/// nothing temporary, but the caller's `on_connect` runs before the policy
/// is in force. A connection it left either on is not handed to a call.
#[test]
fn a_connection_the_hook_left_something_on_is_not_handed_out_under_a_policy() {
    // What the hook leaves, and a statement that reads it.
    let left: [(&str, &str, Option<&str>); 4] = [
        (
            "an attached database",
            "ATTACH ':memory:' AS aux; CREATE TABLE aux.secret(x); \
             INSERT INTO aux.secret VALUES ('kept')",
            Some("SELECT x FROM aux.secret"),
        ),
        (
            "a temporary table",
            "CREATE TEMP TABLE secret(x); INSERT INTO secret VALUES ('kept')",
            Some("SELECT x FROM secret"),
        ),
        (
            "a temporary view",
            "CREATE TEMP VIEW secret AS SELECT 'kept' AS x",
            Some("SELECT x FROM secret"),
        ),
        (
            "a temporary trigger",
            "CREATE TEMP TRIGGER secret AFTER INSERT ON u BEGIN SELECT 1; END",
            None,
        ),
    ];
    let image = fixture(Options::default()).export_bytes();
    let opened = |policy, setup: &'static str| {
        let on_connect: forklite::ConnectHook = Arc::new(move |conn| conn.execute_batch(setup));
        let db = Db::import_bytes(
            &image,
            Options { policy, on_connect: Some(on_connect), ..Options::default() },
        )
        .unwrap();
        (db.head(), db)
    };
    let text = |sql: &'static str| {
        move |conn: &Connection| conn.query_row(sql, [], |row| row.get::<_, String>(0))
    };
    for (what, setup, read) in left {
        for policy in PRESETS {
            let (base, db) = opened(policy, setup);
            let said = base.read(count).unwrap_err();
            assert!(is_misuse_of_the_hook(&said), "{policy:?}, {what}, read: {said}");
            let said = base.apply(|tx| count(tx)).map(|(rows, _)| rows).unwrap_err();
            assert!(is_misuse_of_the_hook(&said), "{policy:?}, {what}, apply: {said}");
            let said = base.begin().unwrap_err();
            assert!(is_misuse_of_the_hook(&said), "{policy:?}, {what}, begin: {said}");
            if let Some(read) = read {
                let said = base.read(text(read)).unwrap_err();
                assert!(is_misuse_of_the_hook(&said), "{policy:?}, {what}: {said}");
            }
            // No connection was kept, and none was counted as opened.
            let stats = db.stats();
            assert_eq!((stats.pool_opened, stats.pooled_connections), (0, 0), "{policy:?}, {what}");
            // A fork carries no policy: it is where the hook's own things
            // are for the program that put them there.
            let fork = base.fork().unwrap();
            if let Some(read) = read {
                assert_eq!(text(read)(fork.conn()).unwrap(), "kept", "{policy:?}, {what}");
            }
        }
        // Without a policy the SQL is the caller's own, and reads what the
        // caller's hook left, as it did before there were policies.
        let (base, _db) = opened(Policy::Trusted, setup);
        assert_eq!(base.read(count).unwrap(), 2, "{what}");
        if let Some(read) = read {
            assert_eq!(base.read(text(read)).unwrap(), "kept", "{what}");
        }
    }
    // A hook that takes away what it made leaves nothing.
    let tidy = "ATTACH ':memory:' AS aux; CREATE TEMP TABLE scratch(x); DROP TABLE scratch; \
                DETACH aux";
    for policy in PRESETS {
        let (base, db) = opened(policy, tidy);
        assert_eq!(base.read(count).unwrap(), 2, "{policy:?}");
        assert_eq!(base.read(count).unwrap(), 2, "{policy:?}");
        let stats = db.stats();
        assert_eq!((stats.pool_opened, stats.pool_reused), (1, 1), "{policy:?}");
    }
}

// ---------------------------------------------------------------------
// Functions.

/// The functions of the bundled SQLite a statement may call under every
/// preset.
#[rustfmt::skip]
const FUNCTIONS: &[&str] = &[
    "->", "->>", "abs", "avg", "bm25", "char", "coalesce", "concat", "concat_ws", "count",
    "cume_dist", "current_date", "current_time", "current_timestamp", "date", "datetime",
    "dense_rank", "first_value", "format", "glob", "group_concat", "hex", "highlight", "if",
    "ifnull", "iif", "instr", "json", "json_array", "json_array_insert", "json_array_length",
    "json_error_position", "json_extract", "json_group_array", "json_group_object",
    "json_insert", "json_object", "json_patch", "json_pretty", "json_quote", "json_remove",
    "json_replace", "json_set", "json_type", "json_valid", "jsonb", "jsonb_array",
    "jsonb_array_insert", "jsonb_extract", "jsonb_group_array", "jsonb_group_object",
    "jsonb_insert", "jsonb_object", "jsonb_patch", "jsonb_remove", "jsonb_replace", "jsonb_set",
    "julianday", "lag", "last_insert_rowid", "last_value", "lead", "length", "like",
    "likelihood", "likely", "lower", "ltrim", "match", "matchinfo", "max", "min", "nth_value",
    "ntile", "nullif", "octet_length", "offsets", "percent_rank", "printf", "quote", "random",
    "randomblob", "rank", "replace", "round", "row_number", "rtrim", "sign", "snippet",
    "soundex", "sqlite_version", "strftime", "string_agg", "substr", "substring", "subtype",
    "sum", "time", "timediff", "total", "trim", "typeof", "unhex", "unicode", "unistr",
    "unistr_quote", "unixepoch", "unlikely", "upper", "zeroblob",
];

/// And those it may not, each for its reason.
const REFUSED_FUNCTIONS: &[(&str, &str)] = &[
    ("changes", "a reused connection carries it over from the call before"),
    ("total_changes", "a reused connection carries it over from the call before"),
    ("load_extension", "loads code"),
    ("fts3_tokenizer", "takes and gives pointers to code"),
    ("fts5", "gives a pointer to code"),
    ("fts5_get_locale", "of FTS5, about a locale"),
    ("fts5_locale", "of FTS5, about a locale"),
    ("fts5_insttoken", "of FTS5, about a token"),
    ("fts5_source_id", "about the host"),
    ("sqlite_source_id", "about the host"),
    ("sqlite_compileoption_get", "about the host"),
    ("sqlite_compileoption_used", "about the host"),
    ("sqlite_log", "writes to the log of the host"),
    ("optimize", "runs statements of its own"),
    ("rtreecheck", "runs statements of its own"),
    ("rtreedepth", "reads a node of a tree it is given as bytes"),
    ("rtreenode", "reads a node of a tree it is given as bytes"),
];

/// Functions the bundled SQLite is built without and another build has:
/// those of mathematics and the percentiles. The library names the functions
/// it allows, so these are refused where they are.
#[rustfmt::skip]
const REFUSED_FUNCTIONS_OF_OTHER_BUILDS: &[&str] = &[
    "acos", "acosh", "asin", "asinh", "atan", "atan2", "atanh", "ceil", "ceiling", "cos", "cosh",
    "degrees", "exp", "floor", "ln", "log", "log10", "log2", "median", "mod", "percentile",
    "percentile_cont", "percentile_disc", "pi", "pow", "power", "radians", "sin", "sinh", "sqrt",
    "tan", "tanh", "trunc",
];

/// Every function the engine has, with a number of arguments it takes;
/// negative for one that takes any number.
fn functions_of_the_engine() -> Vec<(String, i64)> {
    let conn = stock();
    let mut stmt = conn
        .prepare("SELECT name, max(narg) FROM pragma_function_list GROUP BY name ORDER BY name")
        .unwrap();
    stmt.query_map([], |row| Ok((row.get(0)?, row.get(1)?))).unwrap().map(Result::unwrap).collect()
}

/// A statement that calls `name`.
fn call(name: &str, arguments: i64) -> String {
    match name {
        "->" | "->>" => format!("SELECT '{{}}' {name} '$'"),
        "current_date" | "current_time" | "current_timestamp" => format!("SELECT {name}"),
        _ => {
            let arguments = vec!["1"; usize::try_from(arguments).unwrap_or(1)].join(", ");
            format!("SELECT {name}({arguments})")
        }
    }
}

#[test]
fn every_function_of_the_engine_is_allowed_or_refused_on_purpose() {
    let engine = functions_of_the_engine();
    let snapshot = fixture(Options { policy: Policy::ReadOnly, ..Options::default() });
    let mut unknown = Vec::new();
    let mut compiled = 0;
    for (name, arguments) in &engine {
        let allowed = FUNCTIONS.contains(&name.as_str());
        let refused = REFUSED_FUNCTIONS.iter().any(|(refused, _)| refused == name)
            || REFUSED_FUNCTIONS_OF_OTHER_BUILDS.contains(&name.as_str());
        assert!(!(allowed && refused), "{name} is in both lists");
        if !allowed && !refused {
            unknown.push(name.clone());
            continue;
        }
        // The question is asked when the statement is compiled, so that is
        // as far as this goes. A call that does not compile for another
        // reason was still asked about first.
        let sql = call(name, *arguments);
        let said = snapshot.read(|conn| conn.prepare(&sql).map(|_| ()));
        let was_refused = said.as_ref().is_err_and(is_refusal);
        assert_eq!(was_refused, refused, "`{sql}` under ReadOnly: {said:?}");
        compiled += usize::from(said.is_ok());
    }
    assert!(
        unknown.is_empty(),
        "the engine has functions that neither list of this file names: {unknown:?}. The \
         library refuses them; decide what each is, here and in src/policy.rs"
    );
    let known: BTreeSet<&str> = engine.iter().map(|(name, _)| name.as_str()).collect();
    let gone: Vec<_> = FUNCTIONS
        .iter()
        .chain(REFUSED_FUNCTIONS.iter().map(|(name, _)| name))
        .filter(|name| !known.contains(*name))
        .collect();
    assert!(gone.is_empty(), "the engine has no function of these names: {gone:?}");
    // Most calls compile whole, so "not refused" is not "failed some other way".
    assert!(compiled * 10 >= FUNCTIONS.len() * 7, "{compiled} of {} compiled", FUNCTIONS.len());
}

// ---------------------------------------------------------------------
// What a schema made elsewhere uses.

/// The file of a database that stock SQLite made: what a program imports.
fn made_elsewhere(sql: &str) -> Vec<u8> {
    let mut conn = Connection::open_in_memory().unwrap();
    conn.execute_batch(sql).unwrap_or_else(|why| panic!("`{sql}`: {why}"));
    conn.serialize("main").unwrap().to_vec()
}

fn imported(image: &[u8], opts: Options) -> (Db, Snapshot) {
    let db = Db::import_bytes(image, opts).unwrap();
    let head = db.head();
    (db, head)
}

/// With no pool every call opens a connection. With one the calls below are
/// served by two, one of them reused again and again.
const POOLS: [usize; 2] = [0, 16];

/// What `sql` says in each pooled call, over and over, and on two
/// connections that are open at the same time.
fn in_every_call(snapshot: &Snapshot, sql: &str) -> Vec<Result<(), Error>> {
    let run = |conn: &Connection| conn.execute_batch(sql);
    let mut said = Vec::new();
    for _ in 0..2 {
        said.push(snapshot.read(run));
        said.push(snapshot.apply(|tx| run(tx)).map(|((), _)| ()));
        let (one, two) = (snapshot.begin().unwrap(), snapshot.begin().unwrap());
        for open in [&one, &two] {
            said.push(run(open.conn().unwrap()).map_err(Error::Sqlite));
        }
    }
    said
}

/// SQLite tells the authorizer the name of a virtual table and not its
/// module, so a table declared with `dbstat` under another name is an
/// ordinary table to it. It is refused all the same, by the module.
///
/// The caller's `on_connect` runs before the policy is in force. SQLite keeps
/// a table that was opened on the connection, so each hook here tries to open
/// one in another way.
#[test]
fn a_table_that_reads_pages_is_refused_whatever_its_name() {
    // The `CHECK` calls a function SQLite lets into no schema that is not
    // trusted. Such a schema is read all the same, because it is read before
    // the trust is taken away.
    let image = made_elsewhere(
        "CREATE TABLE t(id INTEGER PRIMARY KEY, v CHECK (rtreedepth(x'00000000') IS NOT v));
         INSERT INTO t VALUES (1, 'a'), (2, 'b');
         CREATE VIRTUAL TABLE pages USING dbstat;
         CREATE VIRTUAL TABLE \"of main\" USING \"DbStat\"(main);
         CREATE VIEW through AS SELECT name FROM pages;",
    );
    const PAGES: [&str; 5] = [
        "SELECT name FROM pages",
        "SELECT * FROM \"of main\"",
        "SELECT count(*) FROM pages AS p JOIN t ON t.id = p.pageno",
        "SELECT name FROM dbstat",
        "PRAGMA table_info(pages)",
    ];
    fn uses(sql: &'static str) -> Option<forklite::ConnectHook> {
        Some(Arc::new(move |conn| {
            // Refused under a policy, which the test below holds.
            let _ = conn.prepare_cached(sql).and_then(|mut stmt| stmt.exists([]));
            Ok(())
        }))
    }
    let hooks = || {
        [
            None,
            uses("SELECT name FROM sqlite_schema"),
            uses(PAGES[0]),
            uses(PAGES[1]),
            uses(PAGES[3]),
        ]
    };
    for pool_size in POOLS {
        for (hook, on_connect) in hooks().into_iter().enumerate() {
            let opts = Options { pool_size, on_connect, ..Options::default() };
            for policy in PRESETS {
                let what = format!("{policy:?}, a pool of {pool_size}, hook {hook}");
                let (db, base) = imported(&image, Options { policy, ..opts.clone() });
                for sql in PAGES {
                    for said in in_every_call(&base, sql) {
                        let why = said.expect_err(&format!("{what}: `{sql}` ran"));
                        assert!(is_refusal(&why), "{what}: `{sql}`: {why}");
                        assert!(why.to_string().contains("dbstat"), "{what}: `{sql}`: {why}");
                    }
                    // The statement the hook left in the cache of the
                    // connection is compiled again.
                    let kept = base.read(|conn| conn.prepare_cached(sql)?.exists([]));
                    assert!(kept.as_ref().is_err_and(is_refusal), "{what}: `{sql}`: {kept:?}");
                }
                assert!(base.read(|conn| conn.execute_batch("SELECT * FROM through")).is_err());
                // The rest of the database is read as before.
                for sql in ["SELECT v FROM t", "SELECT * FROM sqlite_schema", "PRAGMA table_list"] {
                    for said in in_every_call(&base, sql) {
                        assert!(said.is_ok(), "{what}: `{sql}`: {said:?}");
                    }
                }
                let stats = db.stats();
                if pool_size > 0 {
                    let pool = (stats.pool_opened, stats.pool_discarded);
                    assert_eq!(pool, (2, 0), "{what}: opened and discarded");
                }
                // And a fork, which has no policy, reads the pages.
                for sql in PAGES {
                    let rows = rows_of(base.fork().unwrap().conn(), sql).unwrap();
                    assert!(!rows.is_empty(), "{what}: `{sql}` on a fork");
                }
            }
            let (_db, trusted) = imported(&image, opts);
            for sql in PAGES {
                for said in in_every_call(&trusted, sql) {
                    assert!(said.is_ok(), "no policy, hook {hook}: `{sql}`: {said:?}");
                }
            }
        }
    }
}

/// The module is kept from the connection before `on_connect` runs, so the
/// hook is refused as well, however the statement that declares the table
/// writes the name of the module. A hook that passes the error on fails the
/// call.
#[test]
fn a_hook_reads_no_pages_under_a_policy() {
    for module in ["dbstat", "DBSTAT", "\"DbStat\"", "[dbstat]", "`dbstat`/* */(main)"] {
        let image = made_elsewhere(&format!(
            "CREATE TABLE t(a); INSERT INTO t VALUES (1), (2);
             CREATE VIRTUAL TABLE pages USING {module};"
        ));
        const PAGES: &str = "SELECT name FROM pages";
        for policy in PRESETS {
            for passes_on in [false, true] {
                let what = format!("{module}, {policy:?}, passes the error on: {passes_on}");
                let on_connect: forklite::ConnectHook = Arc::new(move |conn| {
                    let said = conn.execute_batch("SELECT name FROM pages");
                    if passes_on { said } else { Ok(()) }
                });
                let opts = Options { on_connect: Some(on_connect), ..Options::default() };
                let (_db, base) = imported(&image, Options { policy, ..opts.clone() });
                let read = base.read(count);
                if passes_on {
                    let why = read.expect_err(&what);
                    assert!(is_refusal(&why), "{what}: {why}");
                    assert!(why.to_string().contains("dbstat"), "{what}: {why}");
                } else {
                    assert_eq!(read.unwrap(), 2, "{what}");
                    for said in in_every_call(&base, "SELECT name FROM pages") {
                        assert!(said.as_ref().is_err_and(is_refusal), "{what}: {said:?}");
                    }
                }
                // A fork has no policy, and its hook is not refused. Nor is
                // that of the connection a diff opens.
                let fork = base.fork().unwrap();
                assert!(!rows_of(fork.conn(), PAGES).unwrap().is_empty(), "{what}");
                fork.conn().execute_batch("DELETE FROM t WHERE a = 1").unwrap();
                assert!(base.diff(&fork.into_snapshot().unwrap()).is_ok(), "{what}");
                let (_db, trusted) = imported(&image, opts);
                assert_eq!(trusted.read(count).unwrap(), 2, "{what}");
            }
        }
    }
}

/// What a hook does that opens such a table without reading it, and makes one
/// of its own, is refused with the same words: SQLite opens every virtual
/// table of the schema for an integrity check.
#[test]
fn a_hook_is_told_what_is_refused_whatever_it_does_with_pages() {
    let image = made_elsewhere(
        "CREATE TABLE t(a); INSERT INTO t VALUES (1), (2);
         CREATE VIRTUAL TABLE pages USING dbstat;",
    );
    for sql in [
        "PRAGMA integrity_check",
        "PRAGMA quick_check",
        "SELECT count(*) FROM sqlite_schema AS s, pragma_table_info(s.name)",
        "CREATE VIRTUAL TABLE temp.mine USING dbstat",
        "CREATE VIRTUAL TABLE mine USING dbstat(main)",
    ] {
        let on_connect: forklite::ConnectHook = Arc::new(move |conn| {
            conn.execute_batch(sql)?;
            conn.execute_batch("DROP TABLE IF EXISTS mine")
        });
        let opts = Options { on_connect: Some(on_connect), ..Options::default() };
        for policy in PRESETS {
            let (_db, base) = imported(&image, Options { policy, ..opts.clone() });
            let why = base.read(count).expect_err(&format!("{policy:?}: `{sql}` ran"));
            assert!(is_refusal(&why), "{policy:?}: `{sql}`: {why}");
            assert!(why.to_string().contains("dbstat"), "{policy:?}: `{sql}`: {why}");
        }
        let (_db, trusted) = imported(&image, opts);
        assert_eq!(trusted.read(count).unwrap(), 2, "`{sql}`");
    }
}

/// A host that does not trust its SQL sets limits in `on_connect`, those
/// <https://www.sqlite.org/security.html> gives among them. They are for the
/// SQL of the calls. A schema that was there before is served as it is with
/// no policy, also when it is longer or wider than a statement may be, and
/// when it has the name of the module in it.
#[test]
fn a_limit_of_the_hook_does_not_keep_a_policy_from_a_connection() {
    let columns: String = (0..120).map(|n| format!(", c{n} INTEGER")).collect();
    let terms: Vec<String> = (0..12).map(|n| format!("dbstatus = 'v{n}'")).collect();
    let schemas = [
        ("a long statement", format!("CREATE TABLE t(a{columns})")),
        ("a long statement, dbstat", format!("CREATE TABLE t(a, dbstatus{columns})")),
        (
            "a deep CHECK, dbstat",
            format!("CREATE TABLE t(a, dbstatus CHECK ({}))", terms.join(" OR ")),
        ),
        (
            "a table of pages",
            format!("CREATE TABLE t(a{columns}); CREATE VIRTUAL TABLE pages USING dbstat"),
        ),
    ];
    let limits: [(&str, &[(Limit, i32)]); 3] = [
        ("the length of a value", &[(Limit::SQLITE_LIMIT_LENGTH, 1000)]),
        ("the length of a statement", &[(Limit::SQLITE_LIMIT_SQL_LENGTH, 100)]),
        (
            "those SQLite recommends",
            &[
                (Limit::SQLITE_LIMIT_LENGTH, 1_000_000),
                (Limit::SQLITE_LIMIT_SQL_LENGTH, 100_000),
                (Limit::SQLITE_LIMIT_COLUMN, 100),
                (Limit::SQLITE_LIMIT_EXPR_DEPTH, 10),
                (Limit::SQLITE_LIMIT_COMPOUND_SELECT, 3),
                (Limit::SQLITE_LIMIT_VDBE_OP, 25_000),
                (Limit::SQLITE_LIMIT_FUNCTION_ARG, 8),
                (Limit::SQLITE_LIMIT_ATTACHED, 0),
                (Limit::SQLITE_LIMIT_LIKE_PATTERN_LENGTH, 50),
                (Limit::SQLITE_LIMIT_VARIABLE_NUMBER, 10),
                (Limit::SQLITE_LIMIT_TRIGGER_DEPTH, 10),
            ],
        ),
    ];
    for (shape, schema) in &schemas {
        let image = made_elsewhere(&format!("{schema}; INSERT INTO t(a) VALUES (1), (2);"));
        for (which, limits) in limits {
            let on_connect: forklite::ConnectHook = Arc::new(move |conn| {
                for &(limit, most) in limits {
                    conn.set_limit(limit, most)?;
                }
                Ok(())
            });
            for policy in [Policy::Trusted].into_iter().chain(PRESETS) {
                let what = format!("{shape}, {which}, {policy:?}");
                let opts =
                    Options { policy, on_connect: Some(on_connect.clone()), ..Options::default() };
                let (_db, base) = imported(&image, opts);
                for said in in_every_call(&base, "SELECT a FROM t") {
                    assert!(said.is_ok(), "{what}: {said:?}");
                }
                if policy != Policy::Trusted && schema.contains("pages") {
                    for said in in_every_call(&base, "SELECT name FROM pages") {
                        assert!(said.as_ref().is_err_and(is_refusal), "{what}: {said:?}");
                    }
                }
            }
        }
    }
}

/// What is replaced on a connection under a policy, the modules of full text
/// search do without, also for a table that keeps the locale of its texts,
/// which `fts5_locale` gave it when it was written.
#[test]
fn full_text_search_needs_nothing_that_is_replaced() {
    let image = made_elsewhere(
        "CREATE VIRTUAL TABLE l USING fts5(a, locale=1, prefix='2');
         INSERT INTO l(a) VALUES (fts5_locale('en_US', 'one two')), ('two three');
         CREATE TABLE t(a); INSERT INTO t VALUES ('one two'), ('two three');
         CREATE VIRTUAL TABLE e USING fts5(a, content='t', locale=1, tokenize='trigram');
         INSERT INTO e(e) VALUES ('rebuild');
         CREATE VIRTUAL TABLE words USING fts5vocab(l, 'row');
         CREATE VIRTUAL TABLE h USING fts4(a); INSERT INTO h VALUES ('one two');
         CREATE VIRTUAL TABLE terms USING fts4aux(h);",
    );
    const READS: [&str; 7] = [
        "SELECT rowid, a FROM l",
        "SELECT highlight(l, 0, '[', ']'), bm25(l) FROM l WHERE l MATCH 'two' ORDER BY rank",
        "SELECT a FROM l WHERE l MATCH 'tw*'",
        "SELECT a FROM e WHERE e MATCH 'thr'",
        "SELECT term, doc FROM words",
        "SELECT snippet(h) FROM h WHERE h MATCH 'one'",
        "SELECT term, documents FROM terms",
    ];
    const WRITES: [&str; 6] = [
        "INSERT INTO l(a) VALUES ('three four')",
        "UPDATE l SET a = 'five' WHERE rowid = 1",
        "DELETE FROM l WHERE rowid = 1",
        "INSERT INTO l(l) VALUES ('integrity-check'), ('optimize')",
        "INSERT INTO e(e) VALUES ('rebuild')",
        "INSERT INTO h(h) VALUES ('integrity-check'), ('optimize')",
    ];
    let (_db, trusted) = imported(&image, Options::default());
    for policy in PRESETS {
        let (_db, base) = imported(&image, Options { policy, ..Options::default() });
        for sql in READS {
            let rows = trusted.read(|conn| rows_of(conn, sql)).unwrap();
            assert!(!rows.is_empty(), "`{sql}`");
            assert_eq!(base.read(|conn| rows_of(conn, sql)).unwrap(), rows, "{policy:?}: `{sql}`");
        }
        for sql in WRITES {
            for said in in_every_call(&base, sql) {
                let writes = allows(policy, Least::Dml);
                assert_eq!(said.is_ok(), writes, "{policy:?}: `{sql}`: {said:?}");
            }
        }
        if !allows(policy, Least::Dml) {
            continue;
        }
        let all = WRITES.join("; ");
        let ((), here) = base.apply(|tx| tx.execute_batch(&all)).unwrap();
        let ((), there) = trusted.apply(|tx| tx.execute_batch(&all)).unwrap();
        for sql in READS {
            let rows = there.read(|conn| rows_of(conn, sql)).unwrap();
            assert_eq!(here.read(|conn| rows_of(conn, sql)).unwrap(), rows, "{policy:?}: `{sql}`");
        }
    }
}

/// The virtual table modules of the bundled SQLite that a table may be
/// declared with and read under a policy: they hold rows, or read those of
/// an index over rows. `dbstat` is the one that is not here.
const MODULES: &[&str] =
    &["fts3", "fts3tokenize", "fts4", "fts4aux", "fts5", "fts5vocab", "rtree", "rtree_i32"];

/// A module the engine gains is not refused by the library, which cannot
/// tell from the name of a table that the table is declared with it. This is
/// where somebody finds out.
#[test]
fn every_module_of_the_engine_is_left_or_replaced_on_purpose() {
    let conn = stock();
    let engine = rows_of(&conn, "SELECT DISTINCT name FROM pragma_module_list ORDER BY name");
    let unknown: Vec<String> = engine
        .unwrap()
        .into_iter()
        .filter_map(|row| match &row[0] {
            // One for each pragma that answers with rows, registered when it
            // is first named. It runs the pragma, which SQLite asks about.
            Value::Text(name) if name.starts_with("pragma_") => None,
            Value::Text(name) if MODULES.contains(&name.as_str()) => None,
            Value::Text(name) => Some(name.clone()),
            other => panic!("the name of a module is {other:?}"),
        })
        .collect();
    assert_eq!(
        unknown,
        ["dbstat"],
        "a module that is not in MODULES and is not `dbstat`: decide whether a table declared with \
         it may be read under a policy, here and in src/policy.rs"
    );
}

/// The functions that no preset allows and SQLite marks innocuous, its word
/// for one that a schema may call with trusted schema off.
const REFUSED_AND_INNOCUOUS: [&str; 8] = [
    "changes",
    "fts5_insttoken",
    "fts5_locale",
    "fts5_source_id",
    "sqlite_compileoption_get",
    "sqlite_compileoption_used",
    "sqlite_source_id",
    "total_changes",
];

/// The same, as the engine has them: a call of each, and whether SQLite takes
/// it for deterministic, which it asks of what an index or a generated column
/// calls.
fn refused_and_innocuous() -> Vec<(String, String, bool)> {
    let conn = stock();
    let mut stmt = conn
        .prepare("SELECT DISTINCT name, narg, flags FROM pragma_function_list ORDER BY name, narg")
        .unwrap();
    let functions = stmt
        .query_map([], |row| Ok((row.get(0)?, row.get(1)?, row.get(2)?)))
        .unwrap()
        .map(Result::unwrap);
    functions
        .filter(|(name, _, flags): &(String, i64, i32)| {
            flags & ffi::SQLITE_INNOCUOUS != 0
                && !FUNCTIONS.contains(&name.as_str())
                // Those of mathematics read their arguments and nothing else.
                && !REFUSED_FUNCTIONS_OF_OTHER_BUILDS.contains(&name.as_str())
        })
        .map(|(name, arguments, flags)| {
            let arguments = vec!["1"; usize::try_from(arguments).unwrap_or(1)].join(", ");
            let call = format!("{name}({arguments})");
            (name, call, flags & ffi::SQLITE_DETERMINISTIC != 0)
        })
        .collect()
}

#[test]
fn every_function_a_schema_may_call_and_a_statement_may_not_is_known() {
    let engine: Vec<String> = refused_and_innocuous().into_iter().map(|(name, ..)| name).collect();
    assert_eq!(
        engine, REFUSED_AND_INNOCUOUS,
        "the functions that the library refuses to a statement and the engine lets a schema call; \
         one that is new here has to be replaced on a connection under a policy: INNOCUOUS in \
         src/policy.rs"
    );
}

/// SQLite resolves a `CHECK` when it reads the schema, and does not ask the
/// authorizer then or when a statement evaluates it. What the constraint
/// said then went by what the connection did before: `total_changes()` is a
/// number a reused connection carries over from the calls before.
#[test]
fn a_check_calls_no_function_the_policy_refuses() {
    const INSERT: &str = "INSERT INTO t(v) VALUES ('c')";
    for (name, call, _) in refused_and_innocuous() {
        let image = made_elsewhere(&format!(
            "CREATE TABLE t(id INTEGER PRIMARY KEY, v TEXT CHECK ({call} IS NOT v), w);
             INSERT INTO t(id, v) VALUES (1, 'a'), (2, 'b');"
        ));
        for pool_size in POOLS {
            let opts = Options { pool_size, ..Options::default() };
            for policy in PRESETS {
                let what = format!("{name}, {policy:?}, a pool of {pool_size}");
                let (db, base) = imported(&image, Options { policy, ..opts.clone() });
                let writes = allows(policy, Least::Dml);
                for _ in 0..2 {
                    assert_eq!(base.read(count).unwrap(), 2, "{what}");
                    for said in in_every_call(&base, INSERT) {
                        let why = said.expect_err(&what);
                        assert!(is_refusal(&why), "{what}: {why}");
                        // Who is told which function, and what to do.
                        let words = why.to_string();
                        let told = words
                            .contains(&format!("not authorized to use function: {name}"))
                            && words.contains("a CHECK")
                            && words.contains("a fork has no policy");
                        assert_eq!(told, writes, "{what}: {words}");
                    }
                    // What does not evaluate the constraint is as before.
                    for sql in ["DELETE FROM t", "UPDATE t SET w = 1"] {
                        for said in in_every_call(&base, sql) {
                            assert_eq!(said.is_ok(), writes, "{what}: `{sql}`: {said:?}");
                        }
                    }
                }
                if pool_size > 0 {
                    let stats = db.stats();
                    let pool = (stats.pool_opened, stats.pool_discarded);
                    assert_eq!(pool, (2, 0), "{what}: opened and discarded");
                }
                // A fork has no policy. What it wrote is read under one.
                let fork = base.fork().unwrap();
                fork.conn().execute_batch(INSERT).unwrap();
                assert_eq!(fork.into_snapshot().unwrap().read(count).unwrap(), 3, "{what}");
            }
            let (_db, trusted) = imported(&image, opts);
            for said in in_every_call(&trusted, INSERT) {
                assert!(said.is_ok(), "{name}, no policy: {said:?}");
            }
        }
    }
}

/// Every place where a schema can hold an expression, each with a statement
/// that evaluates it. About a view, a trigger and a default SQLite asks as it
/// compiles that statement. About the others it does not.
#[test]
fn no_place_of_a_schema_calls_a_function_the_policy_refuses() {
    const INSERT: &str = "INSERT INTO t(a) VALUES (2)";
    const READ: &str = "SELECT * FROM t";
    // The place, what is made of a call `@f`, and the statement.
    let places = [
        ("a CHECK of a column", "CREATE TABLE t(a CHECK (@f IS NOT a))", INSERT),
        ("a CHECK of a table", "CREATE TABLE t(a, b, CHECK (@f IS NOT a))", INSERT),
        ("a default", "CREATE TABLE t(a, b DEFAULT (@f))", INSERT),
        ("a virtual column", "CREATE TABLE t(a, b AS (@f)); INSERT INTO t VALUES (1)", READ),
        ("a stored column", "CREATE TABLE t(a, b AS (@f) STORED)", INSERT),
        ("an expression of an index", "CREATE TABLE t(a); CREATE INDEX i ON t(a, @f)", INSERT),
        (
            "the WHERE of an index",
            "CREATE TABLE t(a); CREATE INDEX i ON t(a) WHERE @f NOTNULL",
            INSERT,
        ),
        (
            "a view",
            "CREATE TABLE u(a); INSERT INTO u VALUES (1); CREATE VIEW t AS SELECT @f FROM u",
            READ,
        ),
        (
            "a trigger",
            "CREATE TABLE t(a); CREATE TABLE u(a);
             CREATE TRIGGER g AFTER INSERT ON t BEGIN INSERT INTO u VALUES (@f); END",
            INSERT,
        ),
        (
            "the WHEN of a trigger",
            "CREATE TABLE t(a); CREATE TRIGGER g AFTER INSERT ON t WHEN @f NOTNULL BEGIN SELECT 1; END",
            INSERT,
        ),
        (
            "the default a foreign key sets",
            "CREATE TABLE p(a PRIMARY KEY); INSERT INTO p VALUES (1);
             CREATE TABLE t(a DEFAULT (@f) REFERENCES p ON DELETE SET DEFAULT);
             INSERT INTO t VALUES (1)",
            "DELETE FROM p",
        ),
    ];
    for (name, call, deterministic) in refused_and_innocuous() {
        let mut made = 0;
        for (place, schema, sql) in places {
            let schema = format!("CREATE TABLE plain(a); {}", schema.replace("@f", &call));
            if let Err(why) = Connection::open_in_memory().unwrap().execute_batch(&schema) {
                // No schema can have it there, unless the file lies.
                assert!(why.to_string().contains("non-deterministic"), "{name}, {place}: {why}");
                assert!(!deterministic, "{name}, {place}: {why}");
                continue;
            }
            made += 1;
            let image = made_elsewhere(&schema);
            let under = |opts| imported(&image, opts).1;
            assert_ne!(say(&under(Options::default()), sql), Said::Refused, "{name}, {place}");
            for policy in PRESETS {
                let base = under(Options { policy, ..Options::default() });
                for said in in_every_call(&base, sql) {
                    let why = said.expect_err(&format!("{name}, {place}, {policy:?}"));
                    assert!(is_refusal(&why), "{name}, {place}, {policy:?}: {why}");
                }
                assert_eq!(say(&base, "SELECT * FROM plain"), Said::Ran, "{name}, {place}");
            }
            // SQLite reads the schema again after a change to it is undone,
            // with trusted schema off by then. It holds a function in this
            // place to what the function is registered as, and one it does
            // not take makes the whole schema unreadable.
            let base = under(Options { policy: Policy::DmlDdl, ..Options::default() });
            let again =
                "SAVEPOINT s; CREATE TABLE n(a); ROLLBACK TO s; RELEASE s; SELECT * FROM plain";
            assert_eq!(say(&base, again), Said::Ran, "{name}, {place}");
            // The refusal does not lean on the authorizer in the places
            // about which SQLite does ask it.
            #[cfg(feature = "internal-test-variants")]
            for policy in [Policy::Dml, Policy::DmlDdl] {
                let fault = forklite::Fault::NoAuthorizer;
                let base = under(Options { policy, fault, ..Options::default() });
                assert_eq!(say(&base, sql), Said::Refused, "{name}, {place}, no authorizer");
            }
        }
        assert_eq!(made, if deterministic { places.len() } else { places.len() - 4 }, "{name}");
    }
}

/// Snapshots of one database can have different schemas, and what refuses
/// is on the connection and not in the schema: a call on a snapshot that has
/// such tables is refused whatever its connection served before.
#[test]
fn a_connection_refuses_the_same_on_every_schema_it_serves() {
    const ADDS: &str = "CREATE VIRTUAL TABLE pages USING dbstat;
                        CREATE TABLE c(a CHECK (total_changes() IS NOT a))";
    let refused = |opts: Options, opened: u64| {
        let db = Db::new(Options { policy: Policy::DmlDdl, ..opts }).unwrap();
        let ((), plain) = db
            .head()
            .apply(|tx| tx.execute_batch("CREATE TABLE t(a); INSERT INTO t VALUES (1), (2)"))
            .unwrap();
        let fork = plain.fork().unwrap();
        fork.conn().execute_batch(ADDS).unwrap();
        let with = fork.into_snapshot().unwrap();
        for _ in 0..3 {
            assert_eq!(plain.read(count).unwrap(), 2);
            assert_eq!(with.read(count).unwrap(), 2);
            for sql in ["SELECT * FROM pages", "INSERT INTO c VALUES (1)"] {
                assert_eq!(say(&with, sql), Said::Refused, "`{sql}`");
            }
        }
        let stats = db.stats();
        assert_eq!((stats.pool_opened, stats.pool_discarded), (opened, 0));
    };
    // By default a connection serves the schema it has read and no other.
    refused(Options::default(), 2);
    // One that reads the schema again when it changes serves them all.
    #[cfg(feature = "internal-test-variants")]
    {
        let schema_identity = forklite::SchemaIdentity::LineageReload;
        let experiment = forklite::Experiment { schema_identity, ..Default::default() };
        refused(Options { experiment, ..Options::default() }, 1);
    }
}
