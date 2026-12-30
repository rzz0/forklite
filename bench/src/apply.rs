//! Experiment B: the changes of one branch applied onto another database.
//!
//! [`apply`] takes what `Snapshot::diff` answered for a base and a branch
//! and writes it, row by row, through any SQLite connection: one of
//! another branch, or one of a file on disk. [`overlap`] says which rows
//! two diffs from one base both touch, which is what [`apply`] cannot see
//! by itself.
//!
//! It is an experiment, and lives here and not in the library for that
//! reason. What it does and what it refuses:
//!
//! - **One transaction.** Everything is written inside a savepoint. Any
//!   refusal rolls it back whole, and the database is as it was.
//! - **Rows only.** A diff that adds, removes or changes an object of the
//!   schema is refused. The table of each change has to be there with the
//!   key and the columns the diff names.
//! - **Exact, not a merge.** A deleted or updated row has to be there and
//!   an inserted one must not be. A diff carries no old values, so a row
//!   that the target changed too is overwritten without a word: ask
//!   [`overlap`] first, with the diff of the target from the same base.
//! - **Constraints are SQLite's.** `UNIQUE`, `CHECK`, `NOT NULL` and
//!   foreign keys hold as the target connection enforces them. Every
//!   statement is `OR ABORT`, so a constraint declared `ON CONFLICT
//!   REPLACE` deletes no row. Foreign keys are deferred to the commit,
//!   since the order of the changes is not the order they were made in. A
//!   change another change of the diff stands in the way of (a `UNIQUE`
//!   value that moves from one row to the next) is tried again after the
//!   others; two rows that swap such a value are refused.
//! - **Nothing runs twice.** A diff already holds what a trigger or a
//!   foreign key action did in the branch. A table of the diff that has a
//!   trigger in the target is refused, and so is one that a foreign key
//!   with an action (`CASCADE`, `SET NULL`, `SET DEFAULT`) points to while
//!   the connection enforces foreign keys.
//! - **Virtual and shadow tables are refused.** `sqlite_sequence` is
//!   brought forward by name and never lowered; the other tables SQLite
//!   keeps for itself are left alone and named in [`Applied::skipped`].
//!
//! The rules of the application are not known here: validating the result
//! is the caller's.

use std::collections::{BTreeMap, BTreeSet};
use std::fmt;

use forklite::{Diff, TableDiff};
use rusqlite::types::Value;
use rusqlite::{Connection, ErrorCode, Row, Statement, params_from_iter};

/// The names SQLite gives the rowid.
const ROWID_NAMES: [&str; 3] = ["rowid", "_rowid_", "oid"];

/// The savepoint everything is written in.
const SAVEPOINT: &str = "forklite_apply";

/// What [`apply`] wrote.
#[derive(Clone, Debug, Default, PartialEq, Eq)]
pub struct Applied {
    /// Rows deleted.
    pub deleted: u64,
    /// Rows inserted.
    pub inserted: u64,
    /// Rows updated.
    pub updated: u64,
    /// How many times a change was put back because a constraint refused
    /// it while other changes were still to come.
    pub retried: u64,
    /// The tables of the diff that were left alone: those SQLite keeps for
    /// itself, but for `sqlite_sequence`.
    pub skipped: Vec<String>,
}

/// One kind of change to a row.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum Change {
    /// The row is removed.
    Delete,
    /// The row is new.
    Insert,
    /// The row has other values.
    Update,
}

/// Why [`apply`] wrote nothing.
#[derive(Debug)]
pub enum Refused {
    /// The diff changes the schema.
    Schema,
    /// A table of the diff cannot be written to as the diff describes it.
    Table {
        /// The table.
        table: String,
        /// What is in the way.
        why: String,
    },
    /// A row the diff deletes or updates is not in the target.
    Missing {
        /// The table.
        table: String,
        /// The key of the row.
        key: Vec<Value>,
        /// What the diff does to it.
        change: Change,
    },
    /// A row the diff inserts is in the target already.
    Present {
        /// The table.
        table: String,
        /// The key of the row.
        key: Vec<Value>,
    },
    /// A constraint of the target refuses a change, also after every other
    /// change was made.
    Constraint {
        /// The table.
        table: String,
        /// The key of the row.
        key: Vec<Value>,
        /// What the diff does to it.
        change: Change,
        /// What SQLite said.
        message: String,
    },
    /// With every change made, a foreign key of the target does not hold.
    ForeignKey,
    /// SQLite failed for another reason.
    Sqlite(rusqlite::Error),
}

impl fmt::Display for Refused {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        match self {
            Refused::Schema => f.write_str("the diff changes the schema"),
            Refused::Table { table, why } => write!(f, "table {table}: {why}"),
            Refused::Missing { table, key, change } => {
                write!(f, "table {table}: the row {key:?} to {change:?} is not there")
            }
            Refused::Present { table, key } => {
                write!(f, "table {table}: the row {key:?} to insert is there already")
            }
            Refused::Constraint { table, key, change, message } => {
                write!(f, "table {table}: {change:?} of the row {key:?} is refused: {message}")
            }
            Refused::ForeignKey => f.write_str("a foreign key does not hold after the changes"),
            Refused::Sqlite(e) => write!(f, "{e}"),
        }
    }
}

impl std::error::Error for Refused {}

impl From<rusqlite::Error> for Refused {
    fn from(e: rusqlite::Error) -> Self {
        Refused::Sqlite(e)
    }
}

/// A row that two diffs both touch.
#[derive(Clone, Debug, PartialEq)]
pub struct Overlap {
    /// The table.
    pub table: String,
    /// The key of the row, as the first diff has it.
    pub key: Vec<Value>,
}

/// A value of a key that can be put in order: `1` and `1.0` are one key to
/// SQLite.
#[derive(Clone, Debug, PartialEq, Eq, PartialOrd, Ord)]
enum KeyPart {
    Null,
    Integer(i64),
    Real(u64),
    Text(String),
    Blob(Vec<u8>),
}

fn key_part(value: &Value) -> KeyPart {
    match value {
        Value::Null => KeyPart::Null,
        Value::Integer(i) => KeyPart::Integer(*i),
        Value::Real(r) => {
            // Every integer below 2^53 in size is a float exactly, and the
            // conversion back loses nothing there.
            #[expect(clippy::cast_possible_truncation, clippy::cast_precision_loss)]
            let whole = (*r as i64, *r as i64 as f64);
            if r.abs() < 9_007_199_254_740_992.0 && whole.1 == *r {
                KeyPart::Integer(whole.0)
            } else {
                KeyPart::Real(r.to_bits())
            }
        }
        Value::Text(t) => KeyPart::Text(t.clone()),
        Value::Blob(b) => KeyPart::Blob(b.clone()),
    }
}

fn keys_of(table: &TableDiff) -> impl Iterator<Item = &Vec<Value>> {
    let rows = table.inserted.iter().chain(&table.updated).map(|row| &row.key);
    table.deleted.iter().chain(rows)
}

/// Whether SQLite keeps the table for itself.
fn of_sqlite(name: &str) -> bool {
    name.get(..7).is_some_and(|start| start.eq_ignore_ascii_case("sqlite_"))
}

/// The rows that `ours` and `theirs` both delete, insert or update, where
/// both are diffs from one base. With none, neither branch wrote a row the
/// other wrote, and [`apply`] of one onto the other loses no change.
///
/// Tables are matched by name and keys by value. Two keys of a table
/// `WITHOUT ROWID` that only a collation of its primary key makes equal,
/// `'a'` and `'A'` under `NOCASE`, are not seen as one. The tables SQLite
/// keeps for itself are not looked at, and neither are the two schemas.
pub fn overlap(ours: &Diff, theirs: &Diff) -> Vec<Overlap> {
    let mut out = Vec::new();
    for table in ours.tables.iter().filter(|t| !of_sqlite(&t.name)) {
        let Some(other) = theirs.tables.iter().find(|t| t.name.eq_ignore_ascii_case(&table.name))
        else {
            continue;
        };
        let touched: BTreeSet<Vec<KeyPart>> =
            keys_of(other).map(|key| key.iter().map(key_part).collect()).collect();
        for key in keys_of(table) {
            if touched.contains(&key.iter().map(key_part).collect::<Vec<_>>()) {
                out.push(Overlap { table: table.name.clone(), key: key.clone() });
            }
        }
    }
    out
}

fn quoted(name: &str) -> String {
    format!("\"{}\"", name.replace('"', "\"\""))
}

/// The rows a pragma of the main database answers for `name`.
fn pragma<T>(
    conn: &Connection,
    asked: &str,
    name: &str,
    read: impl FnMut(&Row<'_>) -> rusqlite::Result<T>,
) -> rusqlite::Result<Vec<T>> {
    conn.prepare(&format!("PRAGMA main.{asked}({})", quoted(name)))?.query_map([], read)?.collect()
}

/// The tables of the main database: for each name, what kind it is
/// (`table`, `virtual`, `shadow`) and whether it has no rowid.
fn listed(conn: &Connection) -> rusqlite::Result<BTreeMap<String, (String, bool)>> {
    let mut stmt = conn.prepare("PRAGMA main.table_list")?;
    let mut rows = stmt.query([])?;
    let mut out = BTreeMap::new();
    while let Some(row) = rows.next()? {
        let kind: String = row.get("type")?;
        if kind != "view" {
            out.insert(row.get("name")?, (kind, row.get("wr")?));
        }
    }
    Ok(out)
}

/// How the rows of a table of the target are told apart and written: its
/// key with the collation of each column of it, and its columns.
type Shape = (Vec<(String, Option<String>)>, Vec<String>);

/// The shape of table `name`, read as `Snapshot::diff` reads it. `None`
/// when its columns took every name of the rowid.
fn shape(conn: &Connection, name: &str, without_rowid: bool) -> rusqlite::Result<Option<Shape>> {
    let key = if without_rowid {
        let indexes = pragma(conn, "index_list", name, |row| {
            let of_key = row.get::<_, String>("origin")? == "pk";
            of_key.then(|| row.get::<_, String>("name")).transpose()
        })?;
        let mut key = Vec::new();
        for index in indexes.into_iter().flatten() {
            let columns = pragma(conn, "index_xinfo", &index, |row| {
                let in_key: bool = row.get("key")?;
                in_key.then(|| Ok((row.get("name")?, row.get("coll")?))).transpose()
            })?;
            key.extend(columns.into_iter().flatten());
        }
        key
    } else {
        let taken: Vec<String> = pragma(conn, "table_xinfo", name, |row| row.get("name"))?;
        let free =
            ROWID_NAMES.iter().find(|rowid| !taken.iter().any(|c| c.eq_ignore_ascii_case(rowid)));
        match free {
            Some(rowid) => vec![((*rowid).to_owned(), None)],
            None => return Ok(None),
        }
    };
    let columns = pragma(conn, "table_info", name, |row| row.get("name"))?;
    Ok(Some((key, columns)))
}

/// The statements that write one table.
struct Writer<'c, 'd> {
    table: &'d TableDiff,
    /// The key is then among the columns, and an insert gives it there.
    without_rowid: bool,
    delete: Statement<'c>,
    insert: Statement<'c>,
    update: Statement<'c>,
    exists: Statement<'c>,
}

fn refuse<T>(table: &TableDiff, why: impl Into<String>) -> Result<T, Refused> {
    Err(Refused::Table { table: table.name.clone(), why: why.into() })
}

impl<'c, 'd> Writer<'c, 'd> {
    /// Compiles the statements for `table`, once the target is seen to have
    /// it in the shape the diff names.
    fn new(
        conn: &'c Connection,
        table: &'d TableDiff,
        listed: &BTreeMap<String, (String, bool)>,
    ) -> Result<Self, Refused> {
        let Some((kind, without_rowid)) = listed.get(&table.name) else {
            return refuse(table, "the target has no table of this name");
        };
        if kind != "table" {
            return refuse(table, format!("it is a {kind} table in the target"));
        }
        let Some((key, columns)) = shape(conn, &table.name, *without_rowid)? else {
            return refuse(table, "its rows cannot be told apart");
        };
        if !key.iter().map(|(name, _)| name).eq(&table.key) {
            return refuse(table, "its key in the target is not the key of the diff");
        }
        if columns != table.columns {
            return refuse(table, "its columns in the target are not the columns of the diff");
        }
        let name = format!("main.{}", quoted(&table.name));
        // A key is compared as the table compares it, the parameters of the
        // key coming after `skip` others.
        let found = |skip: usize| {
            let terms = key.iter().zip(skip.saturating_add(1)..).map(|((k, collation), at)| {
                let collate = collation.as_ref().map(|c| format!(" COLLATE {}", quoted(c)));
                format!("{} = ?{at}{}", quoted(k), collate.unwrap_or_default())
            });
            terms.collect::<Vec<_>>().join(" AND ")
        };
        // The rowid is written beside the columns. A table without one has
        // its key among its columns.
        let written: Vec<String> = if *without_rowid {
            columns.iter().map(|c| quoted(c)).collect()
        } else {
            key.iter().map(|(k, _)| k).chain(&columns).map(|c| quoted(c)).collect()
        };
        let places: Vec<String> = (1..=written.len()).map(|at| format!("?{at}")).collect();
        let set: Vec<String> = columns
            .iter()
            .zip(1..)
            .map(|(c, at): (_, usize)| format!("{} = ?{at}", quoted(c)))
            .collect();
        Ok(Writer {
            table,
            without_rowid: *without_rowid,
            delete: conn.prepare(&format!("DELETE FROM {name} WHERE {}", found(0)))?,
            insert: conn.prepare(&format!(
                "INSERT OR ABORT INTO {name} ({}) VALUES ({})",
                written.join(", "),
                places.join(", ")
            ))?,
            update: conn.prepare(&format!(
                "UPDATE OR ABORT {name} SET {} WHERE {}",
                set.join(", "),
                found(columns.len())
            ))?,
            exists: conn.prepare(&format!("SELECT 1 FROM {name} WHERE {}", found(0)))?,
        })
    }
}

/// One change of the diff: to which table, of which kind, and the row.
struct Op<'d> {
    writer: usize,
    change: Change,
    key: &'d [Value],
    values: &'d [Value],
}

/// What became of one change.
enum Outcome {
    Done,
    /// A constraint refused it, with what SQLite said. Another change of
    /// the diff may be what is in its way.
    Later(String),
}

fn constraint(e: &rusqlite::Error) -> Option<String> {
    match e {
        rusqlite::Error::SqliteFailure(code, message)
            if code.code == ErrorCode::ConstraintViolation =>
        {
            Some(message.clone().unwrap_or_else(|| code.to_string()))
        }
        _ => None,
    }
}

fn run(writers: &mut [Writer<'_, '_>], op: &Op<'_>) -> Result<Outcome, Refused> {
    let writer = &mut writers[op.writer];
    let table = || writer.table.name.clone();
    let written = match op.change {
        Change::Delete => writer.delete.execute(params_from_iter(op.key)),
        Change::Update => writer.update.execute(params_from_iter(op.values.iter().chain(op.key))),
        Change::Insert if writer.without_rowid => {
            writer.insert.execute(params_from_iter(op.values))
        }
        Change::Insert => writer.insert.execute(params_from_iter(op.key.iter().chain(op.values))),
    };
    match written {
        Ok(0) => Err(Refused::Missing { table: table(), key: op.key.to_vec(), change: op.change }),
        Ok(_) => Ok(Outcome::Done),
        Err(e) => match constraint(&e) {
            Some(message) => {
                // A key that is taken stays taken: the diff deletes no row
                // it inserts.
                if op.change == Change::Insert && writer.exists.exists(params_from_iter(op.key))? {
                    return Err(Refused::Present { table: table(), key: op.key.to_vec() });
                }
                Ok(Outcome::Later(message))
            }
            None => Err(Refused::Sqlite(e)),
        },
    }
}

/// The tables of the main database that have a trigger, in lower case. A
/// trigger of the temporary schema can be on a table of the main one.
fn with_triggers(conn: &Connection) -> rusqlite::Result<BTreeSet<String>> {
    let mut stmt = conn.prepare(
        "SELECT tbl_name FROM main.sqlite_schema WHERE type = 'trigger' \
         UNION ALL SELECT tbl_name FROM temp.sqlite_schema WHERE type = 'trigger'",
    )?;
    let names = stmt.query_map([], |row| row.get::<_, String>(0))?;
    names.map(|name| name.map(|n| n.to_ascii_lowercase())).collect()
}

/// For each table a foreign key with an action points to, in lower case,
/// the table that declares it and the action.
fn with_actions(
    conn: &Connection,
    listed: &BTreeMap<String, (String, bool)>,
) -> rusqlite::Result<BTreeMap<String, String>> {
    let mut out = BTreeMap::new();
    for child in listed.keys() {
        let keys = pragma(conn, "foreign_key_list", child, |row| {
            let parent: String = row.get("table")?;
            Ok((parent, row.get::<_, String>("on_update")?, row.get::<_, String>("on_delete")?))
        })?;
        for (parent, on_update, on_delete) in keys {
            let quiet = |action: &str| matches!(action, "NO ACTION" | "RESTRICT");
            if !quiet(&on_update) || !quiet(&on_delete) {
                let why = format!(
                    "a foreign key of {child} points to it with an action \
                     (ON UPDATE {on_update}, ON DELETE {on_delete}), which would run again"
                );
                out.insert(parent.to_ascii_lowercase(), why);
            }
        }
    }
    Ok(out)
}

fn pragma_is_on(conn: &Connection, name: &str) -> rusqlite::Result<bool> {
    conn.query_row(&format!("PRAGMA {name}"), [], |row| row.get(0))
}

/// Brings `sqlite_sequence` forward: each table of the target the diff has
/// a count for gets the larger of that count and its own. A count for a
/// table the target does not have is left out.
fn sequences(
    conn: &Connection,
    table: &TableDiff,
    listed: &BTreeMap<String, (String, bool)>,
) -> Result<(), Refused> {
    if table.columns != ["name", "seq"] {
        return refuse(table, "its columns are not name and seq");
    }
    let mut raise =
        conn.prepare("UPDATE main.sqlite_sequence SET seq = max(seq, ?2) WHERE name = ?1")?;
    let mut add = conn.prepare("INSERT INTO main.sqlite_sequence (name, seq) VALUES (?1, ?2)")?;
    for row in table.inserted.iter().chain(&table.updated) {
        let there = |name: &Value| matches!(name, Value::Text(name) if listed.contains_key(name));
        if !row.values.first().is_some_and(there) {
            continue;
        }
        if raise.execute(params_from_iter(&row.values))? == 0 {
            add.execute(params_from_iter(&row.values))?;
        }
    }
    Ok(())
}

/// Everything [`apply`] does between the savepoint and its release.
fn write(conn: &Connection, diff: &Diff, enforced: bool) -> Result<Applied, Refused> {
    let listed = listed(conn)?;
    let triggers = with_triggers(conn)?;
    let actions = if enforced { with_actions(conn, &listed)? } else { BTreeMap::new() };
    let mut applied = Applied::default();
    let mut writers = Vec::new();
    let mut sequence = None;
    for table in &diff.tables {
        if table.name == "sqlite_sequence" {
            if !listed.contains_key(&table.name) {
                return refuse(table, "the target has no table of this name");
            }
            sequence = Some(table);
            continue;
        }
        if of_sqlite(&table.name) {
            applied.skipped.push(table.name.clone());
            continue;
        }
        let folded = table.name.to_ascii_lowercase();
        if triggers.contains(&folded) {
            return refuse(table, "it has a trigger in the target, which would fire again");
        }
        if let Some(why) = actions.get(&folded) {
            return refuse(table, why.clone());
        }
        writers.push(Writer::new(conn, table, &listed)?);
    }

    // Deleted rows go first and make room, then the rows that change, then
    // the new ones.
    let tables = || writers.iter().map(|w| w.table).enumerate();
    let mut pending: Vec<Op<'_>> = Vec::new();
    for (writer, table) in tables() {
        let deleted = table.deleted.iter();
        pending.extend(deleted.map(|key| Op { writer, change: Change::Delete, key, values: &[] }));
    }
    for (change, rows) in [Change::Update, Change::Insert].into_iter().zip([0, 1]) {
        for (writer, table) in tables() {
            let rows = if rows == 0 { &table.updated } else { &table.inserted };
            let ops = rows.iter();
            pending.extend(ops.map(|r| Op { writer, change, key: &r.key, values: &r.values }));
        }
    }
    while !pending.is_empty() {
        let asked = pending.len();
        let mut later = Vec::new();
        let mut first: Option<(usize, String)> = None;
        for op in pending {
            match run(&mut writers, &op)? {
                Outcome::Done => match op.change {
                    Change::Delete => applied.deleted = applied.deleted.saturating_add(1),
                    Change::Insert => applied.inserted = applied.inserted.saturating_add(1),
                    Change::Update => applied.updated = applied.updated.saturating_add(1),
                },
                Outcome::Later(message) => {
                    first.get_or_insert((later.len(), message));
                    later.push(op);
                }
            }
        }
        if later.len() == asked {
            // Nothing moved: what is in the way is not in the diff.
            let Some((at, message)) = first else { break };
            let Some(op) = later.get(at) else { break };
            let table = writers.get(op.writer).map(|w| w.table.name.clone()).unwrap_or_default();
            return Err(Refused::Constraint {
                table,
                key: op.key.to_vec(),
                change: op.change,
                message,
            });
        }
        applied.retried =
            applied.retried.saturating_add(u64::try_from(later.len()).unwrap_or(u64::MAX));
        // Values that move along a chain free one another from its end:
        // read the other way, the chain is done in one more pass.
        later.reverse();
        pending = later;
    }
    drop(writers);
    if let Some(table) = sequence {
        sequences(conn, table, &listed)?;
    }
    Ok(applied)
}

/// Writes the changes of `diff` to the main database of `conn`, all of
/// them or none. See the head of this module for what is refused.
///
/// Outside a transaction the changes are committed when the call returns,
/// and a foreign key that does not hold then refuses all of them.
///
/// Inside a transaction of the caller the changes are left in it, and the
/// transaction is as it was when the call is refused, but for the lock a
/// write took, which SQLite keeps until the transaction ends. Foreign keys are
/// then looked at by the caller's `COMMIT`, which is the first moment
/// SQLite looks: this call leaves them deferred until then, and a `COMMIT`
/// that fails has to be followed by a `ROLLBACK`. Where SQLite itself ends
/// the transaction, as it does when the disk is full, the caller's writes
/// are gone with it and the call says what SQLite said.
///
/// # Errors
///
/// [`Refused`], with the database as it was before the call.
pub fn apply(conn: &Connection, diff: &Diff) -> Result<Applied, Refused> {
    if !diff.schema_removed.is_empty() || !diff.schema_added.is_empty() {
        return Err(Refused::Schema);
    }
    let enforced = pragma_is_on(conn, "foreign_keys")?;
    // Asked before the savepoint, which begins a transaction where there is
    // none. The pragma holds to the end of a transaction.
    let was_deferred = pragma_is_on(conn, "defer_foreign_keys")?;
    let began = conn.is_autocommit();
    conn.execute_batch(&format!("SAVEPOINT {SAVEPOINT}"))?;
    let defer = if enforced { "PRAGMA defer_foreign_keys = ON" } else { "" };
    let written = conn.execute_batch(defer).map_err(Refused::Sqlite);
    let released = written.and_then(|()| write(conn, diff, enforced)).and_then(|applied| {
        // The release is a commit where the savepoint began the
        // transaction, and SQLite looks at the foreign keys there.
        match conn.execute_batch(&format!("RELEASE {SAVEPOINT}")) {
            Ok(()) => Ok(applied),
            Err(e) if constraint(&e).is_some() => Err(Refused::ForeignKey),
            Err(e) => Err(Refused::Sqlite(e)),
        }
    });
    if released.is_err() && !conn.is_autocommit() {
        if began {
            // The transaction is this call's, and it ends here whatever
            // stopped it: a commit that another connection's lock refused
            // leaves a savepoint that cannot be released either.
            conn.execute_batch("ROLLBACK")?;
        } else {
            conn.execute_batch(&format!("ROLLBACK TO {SAVEPOINT}; RELEASE {SAVEPOINT}"))?;
            if enforced && !was_deferred {
                conn.execute_batch("PRAGMA defer_foreign_keys = OFF")?;
            }
        }
    }
    released
}
