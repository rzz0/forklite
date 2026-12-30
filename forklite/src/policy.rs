//! What the SQL of a pooled call may do.
//!
//! SQLite asks an authorizer, while it compiles a statement, about every
//! action the statement would take. This module is the table the answers
//! come from. It denies by default: an action, a function or a system table
//! that is not named here is refused, and so is one a later SQLite or a later
//! `rusqlite` adds until somebody gives it a line. `tests/sandbox.rs` reads
//! the action codes from the header of the bundled SQLite and the functions
//! from the engine, and fails when one of them has no line in its own copy
//! of the table.

use std::ffi::{CStr, c_int};
use std::sync::Arc;
use std::sync::atomic::{AtomicBool, Ordering};

use rusqlite::config::DbConfig;
use rusqlite::hooks::{AuthAction, AuthContext, Authorization};
use rusqlite::limits::Limit;
use rusqlite::{Connection, Result, ffi};

use crate::ffi::conn as raw;

/// What SQL may do on the connections that [`Snapshot::apply`],
/// [`Snapshot::read`] and [`Snapshot::begin`] run it on. It is a property of
/// the database: every pooled connection of a [`Db`] carries the same one.
///
/// A policy is about the text of SQL statements, for a program that runs
/// SQL it did not write. The Rust code that calls the library is trusted:
/// it holds the connection, and nothing here is a defence against it.
///
/// [`Snapshot::fork`] is the way out. A fork's connection carries no
/// policy, whatever the database says, so it is where a program does what
/// its own SQL needs and a policy refuses.
///
/// Each preset allows what the one before it allows. Under every preset a
/// value, and a row that is written, has at most 64 MiB, where SQLite's own
/// bound is 1 GB. A longer one fails with SQLite's `SQLITE_TOOBIG`.
///
/// The schema may be one no statement under a policy could have written: an
/// imported file has its own, and a fork writes what it likes. Two things in
/// it are refused under every preset, with SQLite's `SQLITE_AUTH` and words
/// that say what was refused:
///
/// - A table declared with the module `dbstat`, under any name. It reads the
///   pages of the file.
/// - A `CHECK`, a generated column or an index that calls one of eight
///   functions of SQLite's that the policy refuses to a statement,
///   `total_changes()` for one, when a statement evaluates it. A table with
///   one is read as any other, but for a column that calls the function, and
///   takes no row for which the call is made. To read such a column that is
///   stored fails with `SQLITE_ERROR`, as a statement that calls the function
///   itself does.
///
/// Both work on a fork.
///
/// What is stable in a preset is its name, what it is for, and that each
/// allows what the one before it does. The list of what is allowed is not: a
/// minor release may allow more, and any release may refuse more to close a
/// hole. The changelog says which. A preset is no boundary around SQLite
/// itself: SQL from a source that means harm needs one of the operating system
/// around the process.
///
/// [`Snapshot::apply`]: crate::Snapshot::apply
/// [`Snapshot::read`]: crate::Snapshot::read
/// [`Snapshot::begin`]: crate::Snapshot::begin
/// [`Snapshot::fork`]: crate::Snapshot::fork
/// [`Db`]: crate::Db
#[derive(Clone, Copy, Debug, Default, PartialEq, Eq)]
#[non_exhaustive]
pub enum Policy {
    /// No authorizer: the SQL is the caller's own (default).
    #[default]
    Trusted,
    /// `SELECT` from the tables and views of the database, with the
    /// functions SQLite builds in that read nothing but their arguments,
    /// and the pragmas that describe the schema.
    ///
    /// An R-tree table is not read under this preset. Its module compiles
    /// the statements that write its index when a connection first uses
    /// the table, and those are writes like any other to the authorizer.
    ReadOnly,
    /// And `INSERT`, `UPDATE` and `DELETE` on its tables, and savepoints.
    Dml,
    /// And `CREATE`, `DROP` and `ALTER` of its tables, indexes, views and
    /// triggers, `REINDEX` and `ANALYZE`. A virtual table is neither made nor
    /// dropped.
    ///
    /// `ALTER TABLE .. ADD COLUMN` is refused for a column with a `CHECK`, and
    /// for a generated one that is `NOT NULL`, or that is in a `STRICT` table
    /// and of a type other than `ANY`. SQLite then checks the rows that are
    /// there with `PRAGMA quick_check`, which no preset allows. A `CHECK` can
    /// be added after the column, with `ALTER TABLE .. ADD CONSTRAINT`.
    DmlDdl,
}

/// The most bytes one text or blob may have on a connection under a policy,
/// a row counted as one value: 64 MiB, where SQLite's own bound is 1 GB.
/// Without it `SELECT randomblob(1000000000)` is one allocation of that
/// size.
pub(crate) const MAX_VALUE_BYTES: i32 = 64 * 1024 * 1024;

/// How much a statement has to be allowed to take an action. The order is
/// that of the presets.
#[derive(Clone, Copy, Debug, PartialEq, Eq, PartialOrd, Ord)]
enum Needs {
    Read,
    Write,
    Schema,
    /// No preset allows it.
    Never,
}

impl Policy {
    /// The most this policy allows, or `None` when it asks nothing.
    fn grants(self) -> Option<Needs> {
        match self {
            Policy::Trusted => None,
            Policy::ReadOnly => Some(Needs::Read),
            Policy::Dml => Some(Needs::Write),
            Policy::DmlDdl => Some(Needs::Schema),
        }
    }

    /// Whether connections under this policy carry an authorizer.
    pub(crate) fn asks(self) -> bool {
        self.grants().is_some()
    }

    /// Keeps the module `dbstat` from a connection that will carry this
    /// policy. It is for a connection the caller's `on_connect` has not seen
    /// yet: SQLite opens a virtual table when a statement first uses it, and
    /// an open one keeps the module it was opened with. So the caller's
    /// `on_connect` reads no such table either.
    ///
    /// The other way, to look after the hook for tables it opened and have
    /// SQLite read the schema again, leaves the look and the reading to the
    /// limits, the functions and the handlers the hook set. They can fail on
    /// a schema that every other call reads.
    pub(crate) fn refuse_page_tables(self, conn: &Connection) -> Result<()> {
        if self.asks() {
            replaced(raw::refuse_module(conn, c"dbstat", WHY_NOT_PAGES))
        } else {
            Ok(())
        }
    }

    /// Sets what SQLite itself offers against SQL that is not trusted, on a
    /// connection that will carry this policy. Each setting is a second
    /// line behind an answer of the authorizer, or covers what the
    /// authorizer is not asked about. It runs after the caller's
    /// `on_connect`, so these are the settings the connection has.
    pub(crate) fn harden(self, conn: &Connection) -> Result<()> {
        if !self.asks() {
            return Ok(());
        }
        refuse_what_a_schema_uses(conn)?;
        // No write to a shadow table of a virtual table or to the schema
        // table, by a statement that is otherwise an ordinary write, and no
        // `PRAGMA writable_schema`.
        conn.set_db_config(DbConfig::SQLITE_DBCONFIG_DEFENSIVE, true)?;
        // What a view, a trigger, a default or a constraint of the database
        // calls is held to the functions and virtual tables that are safe
        // inside a schema somebody else wrote.
        conn.set_db_config(DbConfig::SQLITE_DBCONFIG_TRUSTED_SCHEMA, false)?;
        conn.set_db_config(DbConfig::SQLITE_DBCONFIG_ENABLE_FTS3_TOKENIZER, false)?;
        // Behind the refusal of `ATTACH`: nothing can be attached, no file
        // is made for an attach and none is opened for writing.
        conn.set_db_config(DbConfig::SQLITE_DBCONFIG_ENABLE_ATTACH_CREATE, false)?;
        conn.set_db_config(DbConfig::SQLITE_DBCONFIG_ENABLE_ATTACH_WRITE, false)?;
        conn.set_limit(Limit::SQLITE_LIMIT_ATTACHED, 0)?;
        // Behind the refusal of `load_extension`: no library is loaded,
        // also when the caller's `on_connect` turned the loading on.
        let rc = raw::forbid_extensions(conn);
        if rc != ffi::SQLITE_OK {
            return Err(rusqlite::Error::SqliteFailure(ffi::Error::new(rc), None));
        }
        conn.set_limit(Limit::SQLITE_LIMIT_WORKER_THREADS, 0)?;
        // The authorizer is not asked how much memory one value takes.
        conn.set_limit(Limit::SQLITE_LIMIT_LENGTH, MAX_VALUE_BYTES)?;
        // Behind the refusal of every write: SQLite fails a statement that
        // would change the file, whatever let it be compiled.
        if self.grants() == Some(Needs::Read) {
            conn.pragma_update(None, "query_only", true)?;
        }
        Ok(())
    }

    /// The answer to one question of SQLite's.
    fn decide(self, asked: &AuthContext<'_>) -> Authorization {
        match self.grants() {
            None => Authorization::Allow,
            Some(granted) if needs(asked) <= granted => Authorization::Allow,
            Some(_) => Authorization::Deny,
        }
    }

    /// What answers SQLite on a connection: this policy for the SQL of the
    /// caller, and yes to what the library runs for itself.
    ///
    /// `no_savepoints` refuses `SAVEPOINT`, `RELEASE` and `ROLLBACK TO`
    /// whatever the policy grants, on a connection whose calls have a page
    /// quota: see `Options::quota_pages`.
    pub(crate) fn authorizer(
        self,
        own: Own,
        no_savepoints: bool,
    ) -> impl for<'r> FnMut(AuthContext<'r>) -> Authorization + Send + 'static {
        move |asked| {
            if own.is_speaking() {
                Authorization::Allow
            } else if no_savepoints && matches!(asked.action, AuthAction::Savepoint { .. }) {
                Authorization::Deny
            } else {
                self.decide(&asked)
            }
        }
    }
}

/// Whose SQL a connection is running: the caller's, or the library's own.
///
/// The library opens, commits and rolls back the transaction of a pooled
/// call, and no preset lets a statement do that. So it says when the SQL is
/// its own, and the authorizer of the connection, which holds a clone,
/// lets that through. SQLite asks when it compiles a statement, and it
/// compiles a cached one again after the schema changed, so what counts is
/// who is speaking at that moment and not who wrote the statement first.
#[derive(Clone, Debug, Default)]
pub(crate) struct Own(Arc<AtomicBool>);

impl Own {
    /// Runs `f`, which runs SQL the library wrote and nothing of the
    /// caller's.
    pub(crate) fn speak<T>(&self, f: impl FnOnce() -> T) -> T {
        /// Ends the turn also when `f` unwinds.
        struct Turn<'a>(&'a AtomicBool);
        impl Drop for Turn<'_> {
            fn drop(&mut self) {
                self.0.store(false, Ordering::Relaxed);
            }
        }
        self.0.store(true, Ordering::Relaxed);
        let _turn = Turn(&self.0);
        f()
    }

    /// Whether the SQL that is running now is the library's own.
    pub(crate) fn is_speaking(&self) -> bool {
        self.0.load(Ordering::Relaxed)
    }
}

/// The functions a statement may call under any preset: those of the
/// bundled SQLite that read nothing but their arguments and the row they
/// are called on. Left out, and so refused: `load_extension`,
/// `fts3_tokenizer` and `fts5`, which take or give code; `sqlite_log`,
/// `sqlite_source_id` and the two `sqlite_compileoption` functions, which
/// are about the host; `changes` and `total_changes`, which a reused
/// connection carries over from the call before; `optimize` and the three
/// `rtree` functions, which run statements of their own; and the functions
/// of FTS5 that take a locale or a token.
const FUNCTIONS: &[&str] = &[
    "->",
    "->>",
    "abs",
    "avg",
    "bm25",
    "char",
    "coalesce",
    "concat",
    "concat_ws",
    "count",
    "cume_dist",
    "current_date",
    "current_time",
    "current_timestamp",
    "date",
    "datetime",
    "dense_rank",
    "first_value",
    "format",
    "glob",
    "group_concat",
    "hex",
    "highlight",
    "if",
    "ifnull",
    "iif",
    "instr",
    "json",
    "json_array",
    "json_array_insert",
    "json_array_length",
    "json_error_position",
    "json_extract",
    "json_group_array",
    "json_group_object",
    "json_insert",
    "json_object",
    "json_patch",
    "json_pretty",
    "json_quote",
    "json_remove",
    "json_replace",
    "json_set",
    "json_type",
    "json_valid",
    "jsonb",
    "jsonb_array",
    "jsonb_array_insert",
    "jsonb_extract",
    "jsonb_group_array",
    "jsonb_group_object",
    "jsonb_insert",
    "jsonb_object",
    "jsonb_patch",
    "jsonb_remove",
    "jsonb_replace",
    "jsonb_set",
    "julianday",
    "lag",
    "last_insert_rowid",
    "last_value",
    "lead",
    "length",
    "like",
    "likelihood",
    "likely",
    "lower",
    "ltrim",
    "match",
    "matchinfo",
    "max",
    "min",
    "nth_value",
    "ntile",
    "nullif",
    "octet_length",
    "offsets",
    "percent_rank",
    "printf",
    "quote",
    "random",
    "randomblob",
    "rank",
    "replace",
    "round",
    "row_number",
    "rtrim",
    "sign",
    "snippet",
    "soundex",
    "sqlite_version",
    "strftime",
    "string_agg",
    "substr",
    "substring",
    "subtype",
    "sum",
    "time",
    "timediff",
    "total",
    "trim",
    "typeof",
    "unhex",
    "unicode",
    "unistr",
    "unistr_quote",
    "unixepoch",
    "unlikely",
    "upper",
    "zeroblob",
];

/// The functions SQLite calls on its own behalf while it runs `ALTER
/// TABLE`. A statement cannot name them: SQLite finds them only from SQL it
/// wrote itself. They are listed because the authorizer is asked all the
/// same.
const FUNCTIONS_OF_ALTER: &[&str] = &[
    "sqlite_add_constraint",
    "sqlite_check_type",
    "sqlite_drop_column",
    "sqlite_drop_constraint",
    "sqlite_fail",
    "sqlite_find_constraint",
    "sqlite_rename_column",
    "sqlite_rename_quotefix",
    "sqlite_rename_table",
    "sqlite_rename_test",
];

/// The tables of SQLite's own, by the names SQLite gives the authorizer,
/// that a statement may read. Every other name that starts with `sqlite_`
/// is refused: a table that is SQLite's and is not known here.
const SYSTEM_TABLES: &[&str] = &[
    "sqlite_master",
    "sqlite_schema",
    "sqlite_temp_master",
    "sqlite_temp_schema",
    "sqlite_sequence",
    "sqlite_stat1",
    "sqlite_stat2",
    "sqlite_stat3",
    "sqlite_stat4",
];

/// The schema of `temp`, by its two names.
const TEMP_SCHEMA: &[&str] = &["sqlite_temp_master", "sqlite_temp_schema"];

/// The virtual tables that exist without being created and that read the
/// pages of the file and not its rows. One declared with the same module
/// under a name of its own is refused by [`refuse_what_a_schema_uses`].
const PAGE_TABLES: &[&str] = &["dbstat"];

/// The pragmas that answer a question about the schema or the content and
/// change nothing. Their argument, when they take one, is the name of what
/// is asked about. `integrity_check` and `quick_check` are not among them:
/// on a database with a virtual table they run the module's own check,
/// which for FTS is an `INSERT`, so what they need depends on the schema.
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

/// The pragmas that may be read and not set: with an argument each of them
/// changes the database or the connection. FTS5 reads `data_version` and
/// FTS3 reads `page_size` on every use of a table of theirs.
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

/// A function that no preset allows and that SQLite marks innocuous: one a
/// schema may call with trusted schema off.
struct Innocuous {
    name: &'static CStr,
    arguments: u8,
    deterministic: bool,
    /// What a call of it fails with.
    why: &'static CStr,
}

/// A string literal and its NUL as a C string.
const fn c_string(text: &'static str) -> &'static CStr {
    match CStr::from_bytes_with_nul(text.as_bytes()) {
        Ok(text) => text,
        Err(_) => c"not authorized",
    }
}

macro_rules! innocuous {
    ($name:literal, $arguments:literal, deterministic: $deterministic:literal) => {
        Innocuous {
            name: c_string(concat!($name, "\0")),
            arguments: $arguments,
            deterministic: $deterministic,
            why: c_string(concat!(
                "not authorized to use function: ",
                $name,
                ": a CHECK, a generated column or an index of the table calls it, and the policy \
                 of the database refuses it; a fork has no policy\0"
            )),
        }
    };
}

/// Every such function of the bundled SQLite.
///
/// SQLite asks about a function as it compiles the statement that calls it,
/// and a view, a trigger and a `DEFAULT` are compiled with the statement
/// that uses them. A `CHECK`, a generated column, and the expressions and
/// the `WHERE` of an index are resolved when it reads the schema, and then
/// it asks nobody. An imported file and a fork can have a schema that calls a
/// function the policy refuses, and `ALTER TABLE .. ADD COLUMN` can write one
/// under it: SQLite does not ask about the function in a generated column that
/// is added. SQLite keeps the functions it does not mark innocuous out of every
/// schema that is not trusted. These it lets in, so on a connection under a
/// policy they are replaced.
///
/// `tests/sandbox.rs` asks the engine which they are.
const INNOCUOUS: &[Innocuous] = &[
    innocuous!("changes", 0, deterministic: false),
    innocuous!("total_changes", 0, deterministic: false),
    innocuous!("sqlite_source_id", 0, deterministic: false),
    innocuous!("sqlite_compileoption_get", 1, deterministic: false),
    innocuous!("sqlite_compileoption_used", 1, deterministic: false),
    innocuous!("fts5_source_id", 0, deterministic: true),
    innocuous!("fts5_locale", 2, deterministic: false),
    innocuous!("fts5_insttoken", 1, deterministic: false),
];

/// What a table declared with the module `dbstat` fails with.
const WHY_NOT_PAGES: &CStr = c"not authorized to use module: dbstat: the table reads the pages of \
    the file and not its rows, and the policy of the database refuses it; a fork has no policy";

/// Puts on `conn` functions and a module that refuse, in the place of those
/// a schema can use without SQLite asking the authorizer: the functions of
/// [`INNOCUOUS`], and the module `dbstat`. SQLite gives the authorizer the
/// name of a virtual table and not that of its module, so a table declared
/// with `dbstat` under another name is a table like any other to it.
///
/// It replaces what the caller's `on_connect` registered under these names
/// too. The policy refuses the names to a statement whoever registered them,
/// and a schema gets the same answer. The module of SQLite's was gone before
/// the hook ran ([`Policy::refuse_page_tables`]); one the hook registered
/// under its name serves the tables the hook opened with it, and no other.
fn refuse_what_a_schema_uses(conn: &Connection) -> Result<()> {
    for function in INNOCUOUS {
        let Innocuous { name, arguments, deterministic, why } = function;
        replaced(raw::refuse_function(conn, name, *arguments, *deterministic, why))?;
    }
    replaced(raw::refuse_module(conn, c"dbstat", WHY_NOT_PAGES))
}

/// The result of a replacement. SQLite replaces no function while a statement
/// of the connection is running, though it does a module, and the statements of
/// `on_connect` end with it: it borrows the connection for the call alone. One
/// that was leaked still runs.
fn replaced(rc: c_int) -> Result<()> {
    if rc == ffi::SQLITE_OK {
        return Ok(());
    }
    let why = (rc == ffi::SQLITE_BUSY).then(|| {
        "`Options::on_connect` left a statement running, and a policy cannot be put on the \
         connection while one is"
            .to_owned()
    });
    Err(rusqlite::Error::SqliteFailure(ffi::Error::new(rc), why))
}

/// SQLite says of the names it passes that their case is arbitrary.
fn among(names: &[&str], name: &str) -> bool {
    names.iter().any(|known| known.eq_ignore_ascii_case(name))
}

fn is_system(name: &str) -> bool {
    name.get(..7).is_some_and(|start| start.eq_ignore_ascii_case("sqlite_"))
}

fn is_main(database: Option<&str>) -> bool {
    database.is_some_and(|name| name.eq_ignore_ascii_case("main"))
}

fn is_temp(database: Option<&str>) -> bool {
    database.is_some_and(|name| name.eq_ignore_ascii_case("temp"))
}

/// What a statement has to be allowed to take the action SQLite asks about.
fn needs(asked: &AuthContext<'_>) -> Needs {
    let in_main = |needs| if is_main(asked.database_name) { needs } else { Needs::Never };
    match asked.action {
        AuthAction::Select | AuthAction::Recursive => Needs::Read,
        // Which database a table is in SQLite does not always say. It does
        // not have to: nothing can be attached and no temporary table can
        // be made, and a connection whose `on_connect` left either is not
        // handed to a call (`refuse_what_the_hook_left` in `db.rs`). So
        // what is read is `main`, or the schema of `temp`, which is empty.
        AuthAction::Read { table_name, .. } => {
            if among(PAGE_TABLES, table_name)
                || (is_system(table_name) && !among(SYSTEM_TABLES, table_name))
            {
                Needs::Never
            } else {
                Needs::Read
            }
        }
        AuthAction::Function { function_name } => {
            if among(FUNCTIONS, function_name) {
                Needs::Read
            } else if among(FUNCTIONS_OF_ALTER, function_name) {
                Needs::Schema
            } else {
                Needs::Never
            }
        }
        // `ALTER TABLE ... RENAME` rewrites the views and triggers of `temp`
        // that name what it renames. There are none, and SQLite asks before
        // it looks. A statement cannot make this update itself: SQLite
        // lets nobody else write to a schema table.
        AuthAction::Update { table_name, .. }
            if is_temp(asked.database_name) && among(TEMP_SCHEMA, table_name) =>
        {
            Needs::Schema
        }
        // A table of SQLite's own is written by the statements that change
        // the schema, and SQLite asks about each such write.
        AuthAction::Insert { table_name }
        | AuthAction::Delete { table_name }
        | AuthAction::Update { table_name, .. } => {
            in_main(if is_system(table_name) { Needs::Schema } else { Needs::Write })
        }
        AuthAction::Savepoint { .. } => Needs::Write,
        // A pragma of `main`, named or not: a read of the two lists, with
        // an argument only where the argument is a question.
        AuthAction::Pragma { pragma_name, pragma_value } => {
            let of_main = asked.database_name.is_none() || is_main(asked.database_name);
            let asks = among(PRAGMAS_THAT_ASK, pragma_name);
            let reads = among(PRAGMAS_THAT_READ, pragma_name) && pragma_value.is_none();
            if of_main && (asks || reads) { Needs::Read } else { Needs::Never }
        }
        AuthAction::CreateTable { .. }
        | AuthAction::CreateIndex { .. }
        | AuthAction::CreateView { .. }
        | AuthAction::CreateTrigger { .. }
        | AuthAction::DropTable { .. }
        | AuthAction::DropIndex { .. }
        | AuthAction::DropView { .. }
        | AuthAction::DropTrigger { .. }
        | AuthAction::Reindex { .. }
        | AuthAction::Analyze { .. } => in_main(Needs::Schema),
        AuthAction::AlterTable { database_name, .. } => {
            if is_main(Some(database_name)) {
                Needs::Schema
            } else {
                Needs::Never
            }
        }
        // `BEGIN`, `COMMIT` and `ROLLBACK`, `ATTACH` and `DETACH` (which is
        // also `VACUUM`: it attaches the copy it makes),
        // temporary objects, virtual tables, a code `rusqlite` does not
        // know and whatever it names next.
        _ => Needs::Never,
    }
}
