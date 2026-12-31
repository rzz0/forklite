//! What differs between two snapshots, as SQLite reads them.
//!
//! [`Snapshot::diff`](crate::Snapshot::diff) attaches both snapshots to one
//! connection that nothing else uses, and this module compares them there
//! in SQL: the rows of `sqlite_schema`, and each table row by row, by its
//! key. SQLite does the reading, so values that spill into overflow pages,
//! tables without a rowid, rows that moved from one page to another and the
//! default of a column added later are compared as any query would see
//! them, and the cost follows the size of the tables compared. For
//! [`Snapshot::diff_narrow`](crate::Snapshot::diff_narrow) a table the
//! second snapshot reads from the very pages the first reads it from is not
//! compared ([`Narrow`]).
//!
//! It follows that because each query reads one table in the order of its
//! key and looks its rows up in the other by theirs. How SQLite runs a query
//! is for its planner to say, which goes by the keys and indexes of the
//! tables and by the statistics the snapshots hold, and by some statistics
//! it would read a table whole for each row of the other. The queries are
//! therefore written so that it has no choice, but for the join of
//! [`Queries::updated`], which is run only by the plan it should have.
//!
//! Every row of the answer passes [`Held::row`] before it is copied out of
//! SQLite, which is where a deadline and a caller's count of what the
//! answer holds can end the call. That bounds the memory of a diff only
//! while SQLite holds no rows itself, and where it sorts them it has read
//! every one before it gives the first. So SQLite is asked for its plan of
//! each query that is counted ([`holds_no_rows`]), and the rows of one it
//! would sort are counted by the query without its order first.
//!
//! The caller's `on_connect` ran on this connection, and what it left there
//! holds: an authorizer, a limit, a function. The comparison needs no more
//! from it than the four columns of the two schemas, the pragmas that
//! describe a table, `typeof`, and the columns of the tables. What it asks
//! for beyond that ([`plan`], the rowids of a schema, the second form of the
//! join) it does without where it is refused.
//!
//! Three more questions are asked of the same two snapshots, on a connection
//! like that one: how many rows differ ([`summarize`]), which the first of
//! them are ([`preview`]), and which tables a diff compares ([`cover`]).
//! What a diff asks of a table, or why it asks nothing, is said once, by
//! [`asked`], and all four go by it.

use std::collections::{BTreeMap, BTreeSet, HashMap};
use std::fmt;
use std::hash::{BuildHasher, RandomState};

use rusqlite::config::DbConfig;
use rusqlite::limits::Limit;
use rusqlite::types::{Value, ValueRef};
use rusqlite::{Connection, Row, Rows, Statement, ffi};

use crate::deadline::Clock;
use crate::page_table::{PAGE_SIZE, PageTable};

/// The schema name of the second snapshot on the connection that compares.
/// The first is `main`.
pub(crate) const SECOND: &str = "forklite_second";

/// The names SQLite gives the rowid. A column of the table can take any of
/// them, and the name then means the column.
const ROWID_NAMES: [&str; 3] = ["rowid", "_rowid_", "oid"];

/// A row of `sqlite_schema`, without its root page: a table, an index, a
/// view or a trigger.
#[derive(Clone, Debug, PartialEq, Eq, PartialOrd, Ord)]
#[non_exhaustive]
pub struct SchemaRow {
    /// `table`, `index`, `view` or `trigger`.
    pub kind: String,
    /// The name of the object.
    pub name: String,
    /// The table the object belongs to. For a table or a view, its own
    /// name.
    pub table: String,
    /// The statement that made the object, as SQLite keeps it. `None` for
    /// an index SQLite made on its own for a `UNIQUE` or a `PRIMARY KEY`.
    pub sql: Option<String>,
}

/// A row of a table in a [`TableDiff`].
#[derive(Clone, Debug, PartialEq)]
#[non_exhaustive]
pub struct DiffRow {
    /// The values of [`TableDiff::key`], in its order.
    pub key: Vec<Value>,
    /// The values of [`TableDiff::columns`], in its order, in the second
    /// snapshot.
    pub values: Vec<Value>,
}

/// The rows of one table that differ between two snapshots.
#[derive(Clone, Debug, PartialEq)]
#[non_exhaustive]
pub struct TableDiff {
    /// The name of the table.
    pub name: String,
    /// What tells one row of the table from another, as it is written in
    /// SQL: the columns of the primary key for a table `WITHOUT ROWID`, and
    /// for any other table one name of its rowid that no column of the
    /// table has taken, which is `rowid` unless a column is called that.
    ///
    /// Two rows of a table `WITHOUT ROWID` are one row when their keys are
    /// equal under the collations of the primary key, which are not always
    /// those of its columns: `k TEXT COLLATE NOCASE, PRIMARY KEY (k COLLATE
    /// BINARY)` keeps `'a'` and `'A'` apart. A statement that looks a row
    /// up by the values given here has to compare as the key does.
    pub key: Vec<String>,
    /// The columns of the table in the second snapshot, in their order.
    /// Generated columns are left out.
    pub columns: Vec<String>,
    /// The keys the first snapshot has and the second does not, in order.
    pub deleted: Vec<Vec<Value>>,
    /// The rows whose keys the second snapshot has and the first does not,
    /// in the order of their keys.
    pub inserted: Vec<DiffRow>,
    /// The rows whose keys both have and whose values differ, as the second
    /// snapshot has them, in the order of their keys.
    pub updated: Vec<DiffRow>,
}

/// What differs between two snapshots, from
/// [`Snapshot::diff`](crate::Snapshot::diff).
#[derive(Clone, Debug, Default, PartialEq)]
#[non_exhaustive]
pub struct Diff {
    /// The rows of `sqlite_schema` that the first snapshot has and the
    /// second does not, by type and name. An object whose statement changed
    /// is here as it was and in [`Diff::schema_added`] as it is.
    pub schema_removed: Vec<SchemaRow>,
    /// The rows of `sqlite_schema` that the second snapshot has and the
    /// first does not.
    pub schema_added: Vec<SchemaRow>,
    /// The tables with a row that differs, by name. Tables with none are
    /// left out.
    pub tables: Vec<TableDiff>,
}

impl Diff {
    /// True when the two snapshots hold the same schema and the same rows.
    pub fn is_empty(&self) -> bool {
        self.schema_removed.is_empty() && self.schema_added.is_empty() && self.tables.is_empty()
    }
}

/// What a table is to its database, in a [`TableCoverage`]. It is written
/// as one word: `application`, `sqlite`, `virtual`, `shadow` or `unknown`.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
#[non_exhaustive]
pub enum TableClass {
    /// A table of the application. The tables a virtual table keeps are among
    /// these when its module does not tell SQLite their names.
    Application,
    /// A table SQLite keeps for itself, such as `sqlite_sequence`. Its name
    /// begins with `sqlite_`, which no other table's may.
    Sqlite,
    /// A virtual table.
    Virtual,
    /// A table in which a virtual table stores what it holds, as SQLite
    /// tells it: by its name, which is that of the virtual table, `_` and a
    /// word the module declares.
    Shadow,
    /// It cannot be told, for one of two reasons. The name begins as that of
    /// a shadow table does, and the virtual table cannot be opened on this
    /// connection, for one because its module is not registered. Or the
    /// tables SQLite lists and the rows of `sqlite_schema` do not agree: they
    /// have to be one to one, the row with the type `table`, in any case, and
    /// the name as SQLite lists it. SQLite takes a name in another case too,
    /// and one of two rows for one table, which only a schema written to by
    /// hand has. In any schema an authorizer that `on_connect` left hides
    /// tables from the list by the answer `Ignore`, and they do not agree
    /// then either.
    ///
    /// Types and names are what is looked at, and not what a statement makes.
    /// With `PRAGMA writable_schema` on, which `on_connect` can leave, SQLite
    /// does not hold a row of the schema to its statement. A row of type
    /// `index` can then make a table. If a row of type `table` has its name
    /// too, that table is told as compared, with no more columns than the
    /// statement of the first gives it.
    Unknown,
}

impl fmt::Display for TableClass {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        f.write_str(match self {
            TableClass::Application => "application",
            TableClass::Sqlite => "sqlite",
            TableClass::Virtual => "virtual",
            TableClass::Shadow => "shadow",
            TableClass::Unknown => "unknown",
        })
    }
}

/// Why a table is not counted as compared. It is written as one word:
/// `virtual`, `shadow`, `unknown`, `replaced`, `removed`, `no_key` or
/// `refused`.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
#[non_exhaustive]
pub enum NotCompared {
    /// It is a virtual table, which is read through a module.
    Virtual,
    /// It is a shadow table. [`Snapshot::diff`](crate::Snapshot::diff)
    /// compares it as any other table, and never gives this reason.
    Shadow,
    /// What it is cannot be told in one of the two snapshots: see
    /// [`TableClass::Unknown`]. A coverage does not vouch for what
    /// [`Snapshot::diff`](crate::Snapshot::diff) does with such a table. It
    /// gives the rows of one that may be a shadow table. Where the schema and
    /// SQLite do not agree it fails, unless it does not read the table by the
    /// schema that is at odds: a table that is gone it does not read, and of
    /// one whose statement changed only what the second snapshot has.
    Unknown,
    /// Its statement is not the one it was, so its columns and its key may
    /// not be either. [`Snapshot::diff`](crate::Snapshot::diff) gives every
    /// row the second snapshot has, and nothing of those of the first.
    Replaced,
    /// Only the first snapshot has it. How many rows it had is not said.
    Removed,
    /// Its columns took every name of its rowid, so its rows cannot be told
    /// apart. [`Snapshot::diff`](crate::Snapshot::diff) fails where the second
    /// snapshot has such a table.
    NoKey,
    /// SQLite does not take the queries that compare it: a row would have
    /// more values than SQLite gives one, or an authorizer or a limit that
    /// `on_connect` left is in the way.
    /// [`Snapshot::diff`](crate::Snapshot::diff) then fails with the reason.
    /// SQLite reports a query with more instructions than a limit allows as a
    /// lack of memory. So where `on_connect` lowered that limit a real lack
    /// of memory as SQLite compiles a query is told as this too, and nowhere
    /// else. Where such a limit is too low to list the columns of a table, no
    /// table is told as this, and all four calls fail.
    ///
    /// An authorizer that answers `Ignore` refuses nothing: SQLite reads NULL
    /// in the place of a column or of a type, and the difference that hides
    /// is in none of the four calls, which do not detect it.
    Refused,
}

impl fmt::Display for NotCompared {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        f.write_str(match self {
            NotCompared::Virtual => "virtual",
            NotCompared::Shadow => "shadow",
            NotCompared::Unknown => "unknown",
            NotCompared::Replaced => "replaced",
            NotCompared::Removed => "removed",
            NotCompared::NoKey => "no_key",
            NotCompared::Refused => "refused",
        })
    }
}

/// How many rows of one table differ, in a [`DiffSummary`]. The three counts
/// are there when the table was compared, and none of them when it was not:
/// a table nobody looked at has no zero to show. They are the lengths of the
/// lists of its [`TableDiff`], and zeros where a [`Diff`] has none for it.
///
/// In a damaged database a count is that of the rows of the table. A diff can
/// read a new table by an index, and an index that lacks a row gives it a list
/// of another length.
#[derive(Clone, Debug, PartialEq, Eq)]
#[non_exhaustive]
pub struct TableSummary {
    /// The name of the table.
    pub name: String,
    /// The length of [`TableDiff::deleted`], in a database that is sound.
    pub deleted: Option<u64>,
    /// The length of [`TableDiff::inserted`], in a database that is sound.
    pub inserted: Option<u64>,
    /// The length of [`TableDiff::updated`], in a database that is sound.
    pub updated: Option<u64>,
    /// Why the table was not compared, or `None` when it was.
    pub not_compared: Option<NotCompared>,
}

/// How much differs between two snapshots, from
/// [`Snapshot::diff_summary`](crate::Snapshot::diff_summary).
#[derive(Clone, Debug, Default, PartialEq, Eq)]
#[non_exhaustive]
pub struct DiffSummary {
    /// The two are of one size and share every page, so they are one image
    /// byte for byte. Nothing was counted then, and no table is listed.
    pub same_image: bool,
    /// The length of [`Diff::schema_removed`].
    pub schema_removed: u64,
    /// The length of [`Diff::schema_added`].
    pub schema_added: u64,
    /// Every table of either snapshot, by name, whether SQLite lists it or a
    /// row of the schema alone says so: those that were compared, also when
    /// no row differs, and those that were not, with the reason. Empty with
    /// [`DiffSummary::same_image`], where every table is equal.
    pub tables: Vec<TableSummary>,
}

impl DiffSummary {
    /// True when the two snapshots are one image, or when every table was
    /// compared and neither a row nor the schema differs, as a diff compares
    /// them: see [`DiffCoverage::outside`]. A table that was not compared
    /// makes it false, whatever the others say. A difference that an
    /// authorizer hides by the answer `Ignore` is not detected, and this can
    /// be true all the same: see [`NotCompared::Refused`].
    pub fn is_empty(&self) -> bool {
        self.same_image
            || (self.schema_removed == 0
                && self.schema_added == 0
                && self
                    .tables
                    .iter()
                    .all(|table| [table.deleted, table.inserted, table.updated] == [Some(0); 3]))
    }
}

/// How much a [`DiffPreview`] may hold. A row that was deleted, inserted or
/// updated is a row, and so is one of the schema.
///
/// Start from the default and name the limits to change, as with
/// [`Options`](crate::Options). A release may add a limit, and that is not
/// counted as a breaking change:
///
/// ```
/// use forklite::PreviewLimits;
///
/// let few = PreviewLimits { max_rows: 10, ..PreviewLimits::default() };
/// assert_eq!(few.max_rows_per_table, 20);
/// ```
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub struct PreviewLimits {
    /// The most rows of the whole preview: 100 unless told.
    pub max_rows: u64,
    /// The most rows of one table: 20 unless told, within those of the whole.
    /// The rows of the schema are held to it too, as those of one more table.
    pub max_rows_per_table: u64,
    /// The most bytes of the whole preview: 1,048,576 unless told. A value is
    /// eight bytes and the length of its text or blob, the values of a key
    /// included. The names of tables and columns are not counted.
    pub max_bytes: u64,
}

/// Five tables can fill their share before the whole is full, or four and the
/// schema. The bytes are some ten thousand for each of a hundred rows, more
/// than two pages of 4 KiB, and nothing is cut where no row is longer.
impl Default for PreviewLimits {
    fn default() -> Self {
        PreviewLimits { max_rows: 100, max_rows_per_table: 20, max_bytes: 1 << 20 }
    }
}

/// The values of a row of a preview. `None` is a text or a blob that was cut:
/// it did not fit in what was left of [`PreviewLimits::max_bytes`]. The NULL
/// of SQL is `Some(Value::Null)`.
type Cells = Vec<Option<Value>>;

/// A row of `sqlite_schema` in a [`DiffPreview`], as a [`SchemaRow`] is one in
/// a [`Diff`]. Each field is a value and not a text, because it can be missing:
/// it is `None` where the text was cut.
#[derive(Clone, Debug, PartialEq)]
#[non_exhaustive]
pub struct PreviewSchemaRow {
    /// `table`, `index`, `view` or `trigger`.
    pub kind: Option<Value>,
    /// The name of the object.
    pub name: Option<Value>,
    /// The table the object belongs to. For a table or a view, its own name.
    pub table: Option<Value>,
    /// The statement that made the object. `Some(Value::Null)` for an index
    /// SQLite made on its own for a `UNIQUE` or a `PRIMARY KEY`.
    pub sql: Option<Value>,
}

/// A row of a table in a [`TablePreview`], as a [`DiffRow`] is one in a
/// [`TableDiff`]. A value can be missing: it is `None` where a text or a blob
/// was cut, and `Some(Value::Null)` where the database has NULL.
#[derive(Clone, Debug, PartialEq)]
#[non_exhaustive]
pub struct PreviewRow {
    /// The values of [`TablePreview::key`], in its order.
    pub key: Vec<Option<Value>>,
    /// The values of [`TablePreview::columns`], in its order, in the second
    /// snapshot.
    pub values: Vec<Option<Value>>,
}

/// The first rows of one table that differ, in a [`DiffPreview`].
#[derive(Clone, Debug, Default, PartialEq)]
#[non_exhaustive]
pub struct TablePreview {
    /// The name of the table.
    pub name: String,
    /// As [`TableDiff::key`]. Empty when no row is given.
    pub key: Vec<String>,
    /// As [`TableDiff::columns`]. Empty when no row is given.
    pub columns: Vec<String>,
    /// The keys of rows only the first snapshot has. A value is `None` where
    /// it was cut, as in a [`PreviewRow`].
    pub deleted: Vec<Vec<Option<Value>>>,
    /// Rows whose keys only the second snapshot has.
    pub inserted: Vec<PreviewRow>,
    /// Rows whose keys both have and whose values differ, as the second has
    /// them.
    pub updated: Vec<PreviewRow>,
    /// The table was compared to its end, and every row that differs is here
    /// with all its values. False when a limit was reached, also when nothing
    /// was left to find, because nobody looked; when a value was cut; and when
    /// the table was not compared.
    pub finished: bool,
    /// Why the table was not compared, or `None` when it was, or would have
    /// been with more room. The reasons are those of a [`DiffSummary`].
    pub not_compared: Option<NotCompared>,
}

impl TablePreview {
    fn has_no_row(&self) -> bool {
        self.deleted.is_empty() && self.inserted.is_empty() && self.updated.is_empty()
    }
}

/// The first rows that differ between two snapshots, from
/// [`Snapshot::diff_preview`](crate::Snapshot::diff_preview). It is there to
/// be looked at. It is not a patch, also when it is finished: use a [`Diff`]
/// for one.
#[derive(Clone, Debug, Default, PartialEq)]
#[non_exhaustive]
pub struct DiffPreview {
    /// The two are of one size and share every page, so they are one image
    /// byte for byte. No table is listed then, and the preview is finished.
    pub same_image: bool,
    /// Rows of `sqlite_schema` only the first snapshot has.
    pub schema_removed: Vec<PreviewSchemaRow>,
    /// Rows of `sqlite_schema` only the second snapshot has.
    pub schema_added: Vec<PreviewSchemaRow>,
    /// Every table of either snapshot, by name, as in
    /// [`DiffSummary::tables`]: also those with no row that differs, those
    /// that were not compared, and those no room was left for.
    pub tables: Vec<TablePreview>,
    /// Every table is finished, and the rows of the schema are all here.
    /// A table that was not compared is not finished, so it makes this false.
    pub finished: bool,
}

impl DiffPreview {
    /// True when the preview is finished and has no row. The two snapshots
    /// are then equal, as a diff compares them: see [`DiffCoverage::outside`]
    /// and what [`NotCompared::Refused`] says of an authorizer. A preview with
    /// no row that is not finished says nothing of the kind, and is not empty.
    pub fn is_empty(&self) -> bool {
        self.finished
            && self.schema_removed.is_empty()
            && self.schema_added.is_empty()
            && self.tables.iter().all(TablePreview::has_no_row)
    }
}

/// Whether [`Snapshot::diff`](crate::Snapshot::diff) compares one table, in
/// a [`DiffCoverage`].
#[derive(Clone, Debug, PartialEq, Eq)]
#[non_exhaustive]
pub struct TableCoverage {
    /// The name of the table.
    pub name: String,
    /// What the table is, in the second snapshot when that has it.
    pub class: TableClass,
    /// The virtual table a shadow table belongs to. SQLite tells it by the
    /// beginning of the name, so where two virtual tables fit it is `None`.
    pub virtual_table: Option<String>,
    /// Both snapshots have the table, and not under one statement.
    pub statement_changed: bool,
    /// Why it is not counted as compared, or `None` when it is. A table that
    /// is new is compared: every row it has is in the diff. One whose class
    /// is `Unknown` in one of the two snapshots or in both is
    /// [`NotCompared::Unknown`], but for one that a diff is seen to fail at
    /// or to pass over: `NoKey`, `Refused` and `Virtual` say more.
    pub not_compared: Option<NotCompared>,
}

/// What [`Snapshot::diff`](crate::Snapshot::diff) looks at in two snapshots
/// and what it does not, from
/// [`Snapshot::diff_coverage`](crate::Snapshot::diff_coverage).
#[derive(Clone, Debug, Default, PartialEq, Eq)]
#[non_exhaustive]
pub struct DiffCoverage {
    /// The two are of one size and share every page, so they are one image
    /// byte for byte, the header and the virtual tables included. Nothing in
    /// it is left uncompared, and the two lists below are empty. It is said
    /// of the image and of nothing outside it: not of the settings of a
    /// connection, nor of the functions, collations and modules registered
    /// on one.
    pub same_image: bool,
    /// The two go by one [`Options::on_connect`](crate::Options::on_connect):
    /// they are of one database, or of two whose hooks are the same `Arc`, or
    /// of two that have none. Two that are one image are asked the same.
    ///
    /// A diff goes by the hook of the first snapshot alone. False says that
    /// nobody can tell whether the other hook does the same, and nothing more:
    /// not that the two cannot be compared, and no call refuses them for it.
    /// True is said of the hook, and not of what it does each time it runs.
    pub same_on_connect: bool,
    /// Every table of either snapshot, by name, whether SQLite lists it or a
    /// row of the schema alone says so. `sqlite_schema` is none of them: its
    /// rows are [`Diff::schema_removed`] and
    /// [`Diff::schema_added`]. An empty list with
    /// [`DiffCoverage::same_image`] is full coverage, and not "nothing
    /// compared".
    pub tables: Vec<TableCoverage>,
    /// What no diff looks at, whatever the tables are, in words for people.
    /// Two snapshots that differ in nothing else have an empty [`Diff`].
    pub outside: &'static [&'static str],
}

/// See [`DiffCoverage::outside`]. A test makes a pair of snapshots for each.
const OUTSIDE: &[&str] = &[
    "the header of the database, with user_version and application_id",
    "what the indexes hold",
    "the values of generated columns",
    "the sign of a zero: 0.0 and -0.0 are one value",
    "where things are in the file: root pages, free pages, the order of sqlite_schema",
];

/// `name` as an identifier in SQL.
fn quoted(name: &str) -> String {
    format!("\"{}\"", name.replace('"', "\"\""))
}

fn failure(message: String) -> rusqlite::Error {
    rusqlite::Error::SqliteFailure(ffi::Error::new(ffi::SQLITE_ERROR), Some(message))
}

/// What a caller counts the answer with: it is told of each row before any
/// of the row is copied, how many values it has and how many bytes of text
/// and blob are in them. Its error ends the diff.
pub(crate) type Count<'a> = &'a mut dyn FnMut(u64, u64) -> rusqlite::Result<()>;

/// What one diff is held to while its answer is built.
pub(crate) struct Held<'a> {
    /// When its time is up.
    pub(crate) clock: Clock,
    /// The caller's count, when the caller has one.
    pub(crate) count: Option<Count<'a>>,
}

impl Held<'_> {
    /// Asks for room for one more row of the answer, the one SQLite is at.
    fn row(&mut self, row: &Row<'_>) -> rusqlite::Result<()> {
        self.clock.check()?;
        let Some(count) = &mut self.count else { return Ok(()) };
        let (mut values, mut content) = (0_u64, 0_u64);
        for at in 0..row.as_ref().column_count() {
            values = values.saturating_add(1);
            content = content.saturating_add(length(row.get_ref(at)?));
        }
        count(values, content)
    }

    /// The same for a row of `sqlite_schema` that had to be copied to learn
    /// that it is in the answer.
    fn copied(&mut self, row: &SchemaRow) -> rusqlite::Result<()> {
        self.clock.check()?;
        let Some(count) = &mut self.count else { return Ok(()) };
        let texts = [&row.kind, &row.name, &row.table].into_iter().chain(&row.sql);
        count(4, texts.fold(0, |sum, text| sum.saturating_add(size(text.as_bytes()))))
    }
}

fn size(bytes: &[u8]) -> u64 {
    number(bytes.len())
}

/// The bytes of the text or the blob a value is.
fn length(value: ValueRef<'_>) -> u64 {
    match value {
        ValueRef::Text(bytes) | ValueRef::Blob(bytes) => size(bytes),
        ValueRef::Null | ValueRef::Integer(_) | ValueRef::Real(_) => 0,
    }
}

fn number(of: usize) -> u64 {
    u64::try_from(of).unwrap_or(u64::MAX)
}

/// A row of `sqlite_schema` by what names it, and where it is there. The
/// statement, which can be of any length, is left where it is.
struct Object {
    /// The type, the name and the table, as in [`SchemaRow`].
    names: (String, String, String),
    rowid: i64,
}

impl Object {
    /// Whether the row is for a table. SQLite takes the type in any case.
    fn is_a_table(&self) -> bool {
        folded(&self.names.0) == "table"
    }
}

/// The objects of the schema of database `of`, by type and name.
fn objects(conn: &Connection, of: &str) -> rusqlite::Result<Vec<Object>> {
    conn.prepare(&format!(
        "SELECT type, name, tbl_name, rowid FROM {of}.sqlite_schema ORDER BY type, name"
    ))?
    .query_map([], |row| {
        Ok(Object { names: (row.get(0)?, row.get(1)?, row.get(2)?), rowid: row.get(3)? })
    })?
    .collect()
}

/// The rowids of objects, in the first schema and in the second.
type Rowids = (BTreeSet<i64>, BTreeSet<i64>);

/// Which objects both schemas have under one statement: their rowids in the
/// first and in the second. SQLite compares the statements, so one that is
/// in no answer is never copied out of it.
fn unchanged(conn: &Connection, before: &[Object], after: &[Object]) -> rusqlite::Result<Rowids> {
    let mut named: BTreeMap<_, [Vec<i64>; 2]> = BTreeMap::new();
    for (side, objects) in [before, after].into_iter().enumerate() {
        for object in objects {
            named.entry(&object.names).or_default()[side].push(object.rowid);
        }
    }
    let mut stmt = conn.prepare(&format!(
        "SELECT a.sql IS b.sql FROM main.sqlite_schema AS a, {SECOND}.sqlite_schema AS b \
         WHERE a.rowid = ?1 AND b.rowid = ?2"
    ))?;
    let mut same = |was, is| stmt.query_row([was, is], |row| row.get(0));
    let mut out = Rowids::default();
    let hashes = RandomState::new();
    for rows in named.values() {
        // One and one, but in a schema somebody wrote to by hand. That can
        // have thousands under one name, too many to compare each with each.
        if rows.iter().all(|rows| rows.len() <= 1) {
            pair(rows, &mut same, &mut out)?;
        } else if rows.iter().all(|rows| !rows.is_empty()) {
            let mut alike: HashMap<u64, [Vec<i64>; 2]> = HashMap::new();
            for (side, of) in ["main", SECOND].into_iter().enumerate() {
                for rowid in &rows[side] {
                    let hash = hash_of_statement(conn, of, *rowid, &hashes)?;
                    alike.entry(hash).or_default()[side].push(*rowid);
                }
            }
            for rows in alike.values() {
                pair(rows, &mut same, &mut out)?;
            }
        }
    }
    Ok(out)
}

/// Puts each of `rows` in `out` that is the `same` as one of the other side.
/// Where all of them are the same, each is compared once.
fn pair(
    [first, second]: &[Vec<i64>; 2],
    same: &mut dyn FnMut(i64, i64) -> rusqlite::Result<bool>,
    out: &mut Rowids,
) -> rusqlite::Result<()> {
    for was in first {
        for is in second {
            if same(*was, *is)? {
                out.0.insert(*was);
                out.1.insert(*is);
                break;
            }
        }
    }
    // Of one and one the answer is known.
    if first.len() <= 1 && second.len() <= 1 {
        return Ok(());
    }
    for is in second {
        if out.1.contains(is) {
            continue;
        }
        for was in first {
            if same(*was, *is)? {
                out.1.insert(*is);
                break;
            }
        }
    }
    Ok(())
}

/// A hash of the statement of row `rowid` of a schema, which is read where it
/// is. SQLite reads no schema with a statement that is a number.
fn hash_of_statement(
    conn: &Connection,
    of: &str,
    rowid: i64,
    hashes: &RandomState,
) -> rusqlite::Result<u64> {
    conn.prepare_cached(&format!("SELECT sql FROM {of}.sqlite_schema WHERE rowid = ?1"))?
        .query_row([rowid], |row| Ok(hashes.hash_one(row.get_ref(0)?.as_bytes_or_null()?)))
}

/// The rows of `sqlite_schema` of database `of` for its `objects`, but for
/// those that are `unchanged`.
fn changed(
    conn: &Connection,
    of: &str,
    objects: &[Object],
    unchanged: &BTreeSet<i64>,
    held: &mut Held<'_>,
) -> rusqlite::Result<Vec<SchemaRow>> {
    let mut stmt = conn.prepare(&format!(
        "SELECT type, name, tbl_name, sql FROM {of}.sqlite_schema WHERE rowid = ?1"
    ))?;
    let mut out = Vec::new();
    for object in objects.iter().filter(|object| !unchanged.contains(&object.rowid)) {
        out.push(stmt.query_row([object.rowid], |row| {
            held.row(row)?;
            schema_row(row)
        })?);
    }
    Ok(out)
}

fn schema_row(row: &Row<'_>) -> rusqlite::Result<SchemaRow> {
    Ok(SchemaRow { kind: row.get(0)?, name: row.get(1)?, table: row.get(2)?, sql: row.get(3)? })
}

/// Every row of `sqlite_schema` of database `of`, by type and name.
fn whole(conn: &Connection, of: &str) -> rusqlite::Result<Vec<SchemaRow>> {
    conn.prepare(&format!(
        "SELECT type, name, tbl_name, sql FROM {of}.sqlite_schema ORDER BY type, name"
    ))?
    .query_map([], schema_row)?
    .collect()
}

/// The objects of the two schemas, and which of them both have under one
/// statement.
struct Matched {
    before: Vec<Object>,
    after: Vec<Object>,
    /// The rowids of those both have, in the first and in the second.
    in_first: BTreeSet<i64>,
    in_second: BTreeSet<i64>,
    /// The rows of both schemas, where they had to be copied to be compared.
    /// The place of a row in its list then stands for its rowid above.
    copied: Option<(Vec<SchemaRow>, Vec<SchemaRow>)>,
}

/// Matches the two schemas.
fn matched(conn: &Connection) -> rusqlite::Result<Matched> {
    let by_rowid = objects(conn, "main").and_then(|before| {
        let after = objects(conn, SECOND)?;
        let (in_first, in_second) = unchanged(conn, &before, &after)?;
        Ok(Matched { before, after, in_first, in_second, copied: None })
    });
    // The caller's `on_connect` can leave an authorizer that lets a schema
    // be read but for its rowids, which no diff needs. The statements are
    // then copied to be compared. Where it has a rowid read as NULL, what
    // fails is no call of SQLite, but the reading of a value.
    match by_rowid {
        Err(why) if code_of(&why).is_none() || refused(conn, &why)? => {}
        matched => return matched,
    }
    let (before, after) = (whole(conn, "main")?, whole(conn, SECOND)?);
    let (was, is): (BTreeSet<_>, BTreeSet<_>) = (before.iter().collect(), after.iter().collect());
    let placed = |rows: &[SchemaRow]| {
        let names = rows.iter().map(|row| (row.kind.clone(), row.name.clone(), row.table.clone()));
        names.zip(0..).map(|(names, rowid)| Object { names, rowid }).collect()
    };
    let same = |of: &[SchemaRow], other: &BTreeSet<&SchemaRow>| {
        of.iter().zip(0..).filter(|(row, _)| other.contains(row)).map(|(_, at)| at).collect()
    };
    Ok(Matched {
        in_first: same(&before, &is),
        in_second: same(&after, &was),
        before: placed(&before),
        after: placed(&after),
        copied: Some((before, after)),
    })
}

/// What the two schemas say.
struct Schemas {
    /// See [`Diff::schema_removed`].
    removed: Vec<SchemaRow>,
    /// See [`Diff::schema_added`].
    added: Vec<SchemaRow>,
    /// The objects of both, without the copies of their rows.
    matched: Matched,
}

/// Compares the two schemas.
fn schemas(conn: &Connection, held: &mut Held<'_>) -> rusqlite::Result<Schemas> {
    let mut matched = matched(conn)?;
    let copied = matched.copied.take();
    let Matched { before, after, in_first, in_second, .. } = &matched;
    let (removed, added) = if let Some((before, after)) = copied {
        let mut only = |of: Vec<SchemaRow>, same: &BTreeSet<i64>| {
            let rows = of.into_iter().zip(0..).filter(|(_, at)| !same.contains(at));
            rows.map(|(row, _)| held.copied(&row).map(|()| row)).collect::<rusqlite::Result<_>>()
        };
        (only(before, in_first)?, only(after, in_second)?)
    } else {
        (
            changed(conn, "main", before, in_first, held)?,
            changed(conn, SECOND, after, in_second, held)?,
        )
    };
    Ok(Schemas { removed, added, matched })
}

/// How the rows of one table are told apart and read.
struct Shape {
    /// See [`TableDiff::key`].
    key: Vec<String>,
    /// For each column of the key, the collation the table tells its rows
    /// apart by, where it has one of its own: a primary key names it, and a
    /// rowid has none.
    collations: Vec<Option<String>>,
    /// See [`TableDiff::columns`].
    columns: Vec<String>,
    /// Whether the table is the index of its primary key.
    without_rowid: bool,
}

/// The rows the pragma `asked` answers for `name`, a table or an index of the
/// second snapshot, as `read` takes them.
///
/// Every pragma of this module is asked by its statement, and never as the
/// table `pragma_..` that SQLite has for each. The name of that table is free:
/// an object of the database that has it is what a query then reads, a view
/// is run for it, and whoever wrote the schema decides what a diff sees. No
/// object can have the name of a statement.
fn pragma<T>(
    conn: &Connection,
    asked: &str,
    name: &str,
    read: impl FnMut(&Row<'_>) -> rusqlite::Result<T>,
) -> rusqlite::Result<Vec<T>> {
    conn.prepare(&format!("PRAGMA {SECOND}.{asked}({})", quoted(name)))?
        .query_map([], read)?
        .collect()
}

/// What `PRAGMA table_list` says of a table.
struct Listed {
    /// `table`, `virtual` or `shadow`.
    kind: String,
    without_rowid: bool,
}

/// The tables of the two databases as SQLite lists them, by name, without
/// `sqlite_schema`. SQLite lists all of them whichever it is asked for, so it
/// is asked once in a call, and not for each table. To list them it opens the
/// virtual tables, and the module of one may read what it keeps of its
/// settings.
fn listed(conn: &Connection, clock: &Clock) -> rusqlite::Result<[BTreeMap<String, Listed>; 2]> {
    let mut out = [BTreeMap::new(), BTreeMap::new()];
    // It is not stopped while it compiles the views of the two. The statement
    // is shorter than the one that reads a schema: a limit that `on_connect`
    // set and that takes the rest of a diff takes this too.
    let mut stmt = prepared(conn, clock, "PRAGMA table_list")?;
    let mut rows = stmt.query([])?;
    while let Some(row) = rows.next()? {
        let [first, second] = &mut out;
        let side = match row.get_ref("schema")?.as_bytes()? {
            b"main" => first,
            of if of == SECOND.as_bytes() => second,
            _ => continue,
        };
        let told = [row.get_ref("name")?.as_bytes()?, row.get_ref("type")?.as_bytes()?];
        if !matches!(told, [b"sqlite_schema", _] | [_, b"view"]) {
            let of = Listed { kind: row.get("type")?, without_rowid: row.get("wr")? };
            side.insert(row.get("name")?, of);
        }
    }
    Ok(out)
}

/// The shape of table `name` of the second snapshot, or why it has none. A
/// virtual table is read through a module the connection may not have: what
/// it stores is in its shadow tables, which are tables.
fn shape(
    conn: &Connection,
    name: &str,
    listed: &Listed,
) -> rusqlite::Result<Result<Shape, NotCompared>> {
    if listed.kind == "virtual" {
        return Ok(Err(NotCompared::Virtual));
    }
    let without_rowid = listed.without_rowid;
    let (key, collations) = if without_rowid {
        // The table is the index of its primary key, and the index says how
        // it compares each column of the key. The column may be declared
        // with another collation, which is then not the one that decides
        // whether two rows are one.
        let indexes = pragma(conn, "index_list", name, |row| {
            let of_key = row.get_ref("origin")?.as_bytes()? == b"pk";
            of_key.then(|| row.get::<_, String>("name")).transpose()
        })?;
        let mut of_key: Vec<(String, Option<String>)> = Vec::new();
        for index in indexes.into_iter().flatten() {
            let columns = pragma(conn, "index_xinfo", &index, |row| {
                // The index holds the other columns of the table too.
                let in_key: bool = row.get("key")?;
                in_key.then(|| Ok((row.get("name")?, row.get("coll")?))).transpose()
            })?;
            of_key.extend(columns.into_iter().flatten());
        }
        if of_key.is_empty() {
            return Err(failure(format!(
                "table {name} has no rowid, and the index of its primary key was not found"
            )));
        }
        of_key.into_iter().unzip()
    } else {
        // Every column takes a name, the generated ones too, which
        // `table_info` does not list.
        let taken: Vec<String> = pragma(conn, "table_xinfo", name, |row| row.get("name"))?;
        let free = ROWID_NAMES
            .iter()
            .find(|rowid| !taken.iter().any(|column| column.eq_ignore_ascii_case(rowid)));
        match free {
            Some(rowid) => (vec![(*rowid).to_owned()], vec![None]),
            None => return Ok(Err(NotCompared::NoKey)),
        }
    };
    // Without the generated columns: they are not stored, and cannot be
    // written.
    let columns = pragma(conn, "table_info", name, |row| row.get("name"))?;
    Ok(Ok(Shape { key, collations, columns, without_rowid }))
}

/// A query for rows of the answer, and the order they are given in.
struct Query {
    rows: String,
    order: String,
    /// What `rows` ends with when they are read in no order. It keeps SQLite
    /// at the table where, with no order to keep, an index would do.
    by_table: &'static str,
    /// For a query that joins the two tables, how it has to be run.
    joined: Option<Box<Joined>>,
}

/// SQLite chooses how it runs a join, and goes by the statistics of the
/// tables. One that `ANALYZE` found with one row it reads whole for each row
/// of the other, whatever became of it since.
struct Joined {
    /// The one plan that reads the second table once, in order, and looks
    /// each of its rows up in the first by its key.
    plan: [String; 2],
    /// The query for the same rows that is run where SQLite has another.
    otherwise: Query,
}

impl Joined {
    fn is_run_by(&self, steps: &[Vec<u8>]) -> bool {
        steps.iter().eq(self.plan.iter().map(String::as_bytes))
    }
}

impl Query {
    fn in_order(&self) -> String {
        format!("{} ORDER BY {}", self.rows, self.order)
    }

    /// The query for a caller that needs no order. It has nothing to sort,
    /// and so holds no row. It reads the table as it is stored.
    fn unsorted(&self) -> String {
        format!("{}{}", self.rows, self.by_table)
    }
}

/// Compiles `sql` if there is time left. SQLite is not stopped while it
/// compiles, which for a wide table takes it longer than its few rows do,
/// and each query is compiled more than once.
fn prepared<'c>(conn: &'c Connection, clock: &Clock, sql: &str) -> rusqlite::Result<Statement<'c>> {
    clock.check()?;
    conn.prepare(sql)
}

/// The steps SQLite says it takes to run `sql`, and none where it does not
/// say. The question is a little longer than the statement, so a limit set
/// by the caller's `on_connect` can refuse the one and take the other.
fn plan(conn: &Connection, clock: &Clock, sql: &str) -> rusqlite::Result<Vec<Vec<u8>>> {
    let stmt = prepared(conn, clock, &format!("EXPLAIN QUERY PLAN {sql}"));
    let Some(mut stmt) = taken(conn, stmt)? else { return Ok(Vec::new()) };
    // As bytes: an index is named there, and its name may be no text.
    stmt.query_map([], |step| Ok(step.get_ref("detail")?.as_bytes()?.to_vec()))?.collect()
}

/// Whether SQLite gives the rows of a statement as it reads them, by its
/// plan of this very statement.
///
/// The text of a plan is for people, and a later version may word it
/// another way. So what is looked for is not a sort but the steps that are
/// known to hold no rows, and a plan with any other step is taken for one
/// that sorts. To be wrong that way costs a second reading of the rows and
/// changes nothing in the answer.
fn holds_no_rows(plan: &[Vec<u8>]) -> bool {
    // A table read in the order of its key, a row looked up by it, and a
    // query run for each row. An index SQLite makes for the statement is
    // searched too, and does hold rows: its step is worded another way.
    const KNOWN: [&[u8]; 7] = [
        b"SCAN a",
        b"SCAN b",
        b"SEARCH a USING INTEGER PRIMARY KEY (",
        b"SEARCH b USING INTEGER PRIMARY KEY (",
        b"SEARCH a USING PRIMARY KEY (",
        b"SEARCH b USING PRIMARY KEY (",
        b"CORRELATED SCALAR SUBQUERY ",
    ];
    !plan.is_empty() && plan.iter().all(|step| KNOWN.iter().any(|known| step.starts_with(known)))
}

/// The query that is run for the rows of `query`, and its plan where that was
/// asked for or is `wanted`.
fn chosen<'a>(
    conn: &Connection,
    clock: &Clock,
    query: &'a Query,
    wanted: bool,
) -> rusqlite::Result<(&'a Query, Vec<Vec<u8>>)> {
    let of = |query: &Query| plan(conn, clock, &query.in_order());
    let Some(joined) = &query.joined else {
        return Ok((query, if wanted { of(query)? } else { Vec::new() }));
    };
    let steps = of(query)?;
    // The other query is the deeper expression, and the caller's
    // `on_connect` can have set how deep one may be.
    if joined.is_run_by(&steps)
        || taken(conn, prepared(conn, clock, &joined.otherwise.in_order()))?.is_none()
    {
        return Ok((query, steps));
    }
    chosen(conn, clock, &joined.otherwise, wanted)
}

/// Goes through the rows of `stmt` and keeps none of them. Gives how many
/// there are.
fn passed(stmt: &mut Statement<'_>, held: &mut Held<'_>) -> rusqlite::Result<u64> {
    let mut rows = stmt.query([])?;
    let mut count = 0_u64;
    while let Some(row) = rows.next()? {
        held.row(row)?;
        count = count.saturating_add(1);
    }
    Ok(count)
}

/// The rows `query` answers, in its order: `keys` values of the key, then
/// the columns. With `read` off the query is compiled as it is to be read,
/// and no row of it is: the answer is that it has none.
fn rows(
    conn: &Connection,
    query: &Query,
    keys: usize,
    held: &mut Held<'_>,
    read: bool,
) -> rusqlite::Result<Vec<DiffRow>> {
    let clock = held.clock.clone();
    let (query, plan) = chosen(conn, &clock, query, held.count.is_some())?;
    if !read {
        // What comes before the first row, so that a table SQLite refuses a
        // query of fails the diff whether its rows are read or not.
        if held.count.is_some() && !holds_no_rows(&plan) {
            prepared(conn, &clock, &query.rows)?;
        }
        prepared(conn, &clock, &query.in_order())?;
        return Ok(Vec::new());
    }
    // A sort has read every row before it gives the first, and holds them
    // in memory. So the rows are counted without it first, and kept by
    // nobody. No statement writes here: the ones that come sorted are the
    // same, and are not counted twice.
    let mut counted = Held { clock: clock.clone(), count: None };
    let held = if held.count.is_some() && !holds_no_rows(&plan) {
        passed(&mut prepared(conn, &clock, &query.rows)?, held)?;
        &mut counted
    } else {
        held
    };
    let mut stmt = prepared(conn, &clock, &query.in_order())?;
    let width = stmt.column_count();
    let mut rows = stmt.query([])?;
    let mut out = Vec::new();
    while let Some(row) = rows.next()? {
        held.row(row)?;
        let mut all =
            (0..width).map(|i| row.get::<_, Value>(i)).collect::<rusqlite::Result<Vec<_>>>()?;
        let values = all.split_off(keys.min(all.len()));
        out.push(DiffRow { key: all, values });
    }
    Ok(out)
}

/// `terms` joined by `operator`, half with half: `(a) OR (b)` for two, and
/// `((a) OR (b)) OR ((c) OR (d))` for four.
///
/// SQLite reads `a OR b OR c OR d` as `((a OR b) OR c) OR d`, an expression
/// as deep as the chain is long, and prepares none deeper than 1000
/// (`SQLITE_LIMIT_EXPR_DEPTH`): a chain with a term for each column was too
/// deep for a table of 499. Joined half with half, the terms of the 2000
/// columns SQLite gives a table at most are 11 deep. The terms keep their
/// order, and `AND` and `OR` give one answer however they are grouped, so
/// this is the chain with parentheses added and nothing else. Each term is
/// put in parentheses too, so that one with an operator of its own stays
/// one term whatever joins it to the next.
fn balanced(terms: &[String], operator: &str) -> String {
    match terms {
        [] => String::new(),
        [term] => term.clone(),
        _ => {
            let (left, right) = terms.split_at(terms.len() / 2);
            format!("({}) {operator} ({})", balanced(left, operator), balanced(right, operator))
        }
    }
}

/// The pieces of SQL that compare one table, built from its shape.
struct Queries {
    /// `a` is the row of the first snapshot and `b` of the second.
    same_key: String,
    key_of_a: String,
    /// The keys again, each under the collation of the key, to order by.
    order_of_a: String,
    order_of_b: String,
    row_of_b: String,
    differs: String,
    first: String,
    second: String,
    /// What keeps SQLite from looking a row up by another index than that of
    /// its key.
    by_key: &'static str,
    /// The step of a plan that looks a row of the first snapshot up.
    looked_up: String,
}

impl Queries {
    fn new(name: &str, shape: &Shape) -> Queries {
        let list = |alias: &str, columns: &[String]| {
            columns.iter().map(|c| format!("{alias}.{}", quoted(c))).collect::<Vec<_>>().join(", ")
        };
        // A key is compared as the table compares it. The collation of the
        // column would take two keys for one where the key keeps them
        // apart, and the index of the key could not answer the lookup.
        let keyed = |write: &dyn Fn(String, String) -> String| {
            shape
                .key
                .iter()
                .zip(&shape.collations)
                .map(|(k, collation)| {
                    let collate = collation.as_ref().map(|c| format!(" COLLATE {}", quoted(c)));
                    write(quoted(k), collate.unwrap_or_default())
                })
                .collect::<Vec<_>>()
        };
        // A key can have as many columns as a table, and a table 2000: the
        // terms of both conditions are joined so that SQLite takes that
        // many.
        let same_key = keyed(&|k, collate| format!("a.{k} = b.{k}{collate}"));
        // Two values are the same when they have one type and one content.
        // `IS NOT` alone takes 1 for 1.0, and the collation of a column for
        // what makes two texts differ.
        let differs = shape
            .columns
            .iter()
            .map(|c| {
                format!(
                    "typeof(a.{0}) IS NOT typeof(b.{0}) OR a.{0} IS NOT b.{0} COLLATE BINARY",
                    quoted(c)
                )
            })
            .collect::<Vec<_>>();
        Queries {
            same_key: balanced(&same_key, "AND"),
            key_of_a: list("a", &shape.key),
            order_of_a: keyed(&|k, collate| format!("a.{k}{collate}")).join(", "),
            order_of_b: keyed(&|k, collate| format!("b.{k}{collate}")).join(", "),
            row_of_b: format!("{}, {}", list("b", &shape.key), list("b", &shape.columns)),
            differs: balanced(&differs, "OR"),
            first: format!("main.{} AS a", quoted(name)),
            second: format!("{SECOND}.{} AS b", quoted(name)),
            by_key: if shape.without_rowid { " NOT INDEXED" } else { "" },
            looked_up: if shape.without_rowid {
                let key = shape.key.iter().map(|k| format!("{k}=?")).collect::<Vec<_>>();
                format!("SEARCH a USING PRIMARY KEY ({})", key.join(" AND "))
            } else {
                "SEARCH a USING INTEGER PRIMARY KEY (rowid=?)".to_owned()
            },
        }
    }

    /// Every row of the second snapshot.
    fn all(&self) -> Query {
        Query {
            rows: format!("SELECT {} FROM {}", self.row_of_b, self.second),
            order: self.order_of_b.clone(),
            by_table: " NOT INDEXED",
            joined: None,
        }
    }

    // A query that reads one table and asks for each row whether another
    // has it is run as it is written: the table it reads, `NOT INDEXED`, in
    // the order of its key, and the row of the other by its key. No
    // statistics change that.

    fn deleted(&self) -> Query {
        Query {
            rows: format!(
                "SELECT {key} FROM {first} NOT INDEXED \
                 WHERE NOT EXISTS (SELECT 1 FROM {second}{by_key} WHERE {same})",
                key = self.key_of_a,
                first = self.first,
                second = self.second,
                by_key = self.by_key,
                same = self.same_key,
            ),
            order: self.order_of_a.clone(),
            by_table: "",
            joined: None,
        }
    }

    fn inserted(&self) -> Query {
        Query {
            rows: format!(
                "SELECT {row} FROM {second} NOT INDEXED \
                 WHERE NOT EXISTS (SELECT 1 FROM {first}{by_key} WHERE {same})",
                row = self.row_of_b,
                first = self.first,
                second = self.second,
                by_key = self.by_key,
                same = self.same_key,
            ),
            order: self.order_of_b.clone(),
            by_table: "",
            joined: None,
        }
    }

    /// As a join, which is the fastest way to read two tables side by side,
    /// and otherwise as the two queries above.
    fn updated(&self) -> Query {
        let otherwise = Query {
            rows: format!(
                "SELECT {row} FROM {second} NOT INDEXED \
                 WHERE (SELECT 1 FROM {first}{by_key} WHERE ({same}) AND ({differs}))",
                row = self.row_of_b,
                first = self.first,
                second = self.second,
                by_key = self.by_key,
                same = self.same_key,
                differs = self.differs,
            ),
            order: self.order_of_b.clone(),
            by_table: "",
            joined: None,
        };
        Query {
            rows: format!(
                "SELECT {row} FROM {first} JOIN {second} ON {same} WHERE {differs}",
                row = self.row_of_b,
                first = self.first,
                second = self.second,
                same = self.same_key,
                differs = self.differs,
            ),
            order: self.order_of_b.clone(),
            by_table: "",
            joined: Some(Box::new(Joined {
                plan: ["SCAN b".to_owned(), self.looked_up.clone()],
                otherwise,
            })),
        }
    }

    /// One value for each row of the first table and of the second, in the
    /// order they are stored in: of the first, whether the row was deleted;
    /// of the second, NULL where it was inserted, and else whether it was
    /// updated. The three queries above give the rows that differ and say
    /// nothing while they find none.
    fn sides(&self) -> [String; 2] {
        let Queries { first, second, by_key, same_key: same, differs, .. } = self;
        [
            format!(
                "SELECT NOT EXISTS (SELECT 1 FROM {second}{by_key} WHERE {same}) \
                 FROM {first} NOT INDEXED"
            ),
            format!(
                "SELECT (SELECT {differs} FROM {first}{by_key} WHERE {same}) \
                 FROM {second} NOT INDEXED"
            ),
        ]
    }
}

/// What a diff asks of one table: its shape, and the queries whose rows are
/// the answer.
struct Asked {
    shape: Shape,
    deleted: Option<Query>,
    inserted: Query,
    updated: Option<Query>,
    /// See [`Queries::sides`]. `None` where every row was inserted.
    sides: Option<[String; 2]>,
}

/// What a diff asks of table `name` of the second snapshot, or why it does
/// not compare it. The first snapshot has the table under the same statement
/// when it is `unchanged`.
fn asked(
    conn: &Connection,
    name: &str,
    listed: &Listed,
    unchanged: bool,
) -> rusqlite::Result<Result<Asked, NotCompared>> {
    let shape = match shape(conn, name, listed)? {
        Ok(shape) => shape,
        Err(why) => return Ok(Err(why)),
    };
    let queries = Queries::new(name, &shape);
    // A table the first snapshot does not have, or has under another
    // statement, is new as a whole: its columns may not be those the first
    // has.
    let (deleted, inserted, updated) = if unchanged {
        (Some(queries.deleted()), queries.inserted(), Some(queries.updated()))
    } else {
        (None, queries.all(), None)
    };
    let sides = unchanged.then(|| queries.sides());
    Ok(Ok(Asked { shape, deleted, inserted, updated, sides }))
}

/// The length of the header of a database.
const HEADER: usize = 100;

/// The fields of the header that say how a page is read: the page size, the
/// two versions of the format, the reserved bytes and the fractions of a
/// payload; the format of the schema; the text encoding. Two snapshots that
/// differ in one of them can read one page as two things.
const READ_BY: [std::ops::Range<usize>; 3] = [16..24, 44..48, 56..60];

/// Where the two snapshots of a diff do not hold the same bytes, in pages of
/// the first. It says of a page of the first snapshot whether the second can
/// read anything else there.
pub(crate) struct Changed {
    /// What [`PageTable::changed_pages`] lists, in ascending order.
    granules: Vec<u64>,
    /// The page size of both databases.
    page_size: u64,
    /// The length both files have: that of the shorter.
    common: u64,
}

impl Changed {
    /// What changed between the two files, or nothing where no table can be
    /// left alone for it: a file that is no database, two that do not read
    /// a page in one way, and two that share no granule of the first.
    pub(crate) fn between(first: &PageTable, second: &PageTable) -> Option<Changed> {
        let header = |of: &PageTable| {
            let mut bytes = [0_u8; HEADER];
            (of.read_at(0, &mut bytes) == HEADER).then_some(bytes)
        };
        let (was, is) = (header(first)?, header(second)?);
        if READ_BY.iter().any(|field| was.get(field.clone()) != is.get(field.clone())) {
            return None;
        }
        let page_size = match u64::from(u16::from_be_bytes([was[16], was[17]])) {
            1 => 65_536,
            size => size,
        };
        if !(page_size.is_power_of_two() && page_size >= 512) {
            return None;
        }
        let granules = first.changed_pages(second);
        // Those past the end of the first are granules the second alone has.
        let of_first = granules.partition_point(|index| *index < first.page_count());
        if number(of_first) >= first.page_count() {
            return None;
        }
        Some(Changed { granules, page_size, common: first.size().min(second.size()) })
    }

    /// Whether page `number` of the first snapshot, counted from 1 as SQLite
    /// does, lies in a granule that is not shared or past the end of the
    /// second. A number that is no page is taken for one that changed.
    fn has(&self, number: i64) -> bool {
        let granule = u64::try_from(PAGE_SIZE).unwrap_or(u64::MAX);
        let Ok(number) = u64::try_from(number) else { return true };
        let Some(end) = number.checked_mul(self.page_size) else { return true };
        let Some(start) = end.checked_sub(self.page_size).filter(|_| number > 0) else {
            return true;
        };
        if end > self.common {
            return true;
        }
        let last = end.saturating_sub(1).checked_div(granule);
        let (Some(first), Some(last)) = (start.checked_div(granule), last) else { return true };
        let at = self.granules.partition_point(|index| *index < first);
        self.granules.get(at).is_some_and(|index| *index <= last)
    }
}

/// What a diff read and what it left alone. Not part of the stable API.
#[derive(Clone, Copy, Debug, Default, PartialEq, Eq)]
pub struct DiffReading {
    /// The tables whose rows were compared.
    pub tables_read: u64,
    /// The tables that were not read, because the second snapshot has the
    /// pages of each as the first has them.
    pub tables_left_alone: u64,
    /// Whether SQLite was asked which table owns which page.
    pub mapped: bool,
}

/// One tree of the first snapshot, as its schema and `dbstat` tell of it.
#[derive(Default)]
struct Tree {
    /// The root pages the schema gives objects of this name.
    roots: Vec<i64>,
    /// Whether `dbstat` listed a root of it. It then walked the whole tree.
    walked: bool,
    /// Whether one of its pages, overflow pages included, is among those
    /// that changed.
    touched: bool,
}

/// The name of the table that says which tree owns which page. It is no
/// statement, so an object of the database can take the name.
const PAGE_OWNERS: &str = "dbstat";

/// The names and root pages of the schema of database `of`, or nothing where
/// a row of it is not a text and an integer or NULL.
fn roots(conn: &Connection, of: &str) -> rusqlite::Result<Option<BTreeMap<String, Vec<i64>>>> {
    let mut stmt = conn.prepare(&format!("SELECT name, rootpage FROM {of}.sqlite_schema"))?;
    let mut rows = stmt.query([])?;
    let mut out: BTreeMap<String, Vec<i64>> = BTreeMap::new();
    while let Some(row) = rows.next()? {
        let (ValueRef::Text(name), root) = (row.get_ref(0)?, row.get_ref(1)?) else {
            return Ok(None);
        };
        let Ok(name) = std::str::from_utf8(name) else { return Ok(None) };
        let of_name = out.entry(name.to_owned()).or_default();
        match root {
            ValueRef::Integer(root) => of_name.push(root),
            ValueRef::Null => {}
            _ => return Ok(None),
        }
    }
    Ok(Some(out))
}

/// The tables a diff can leave alone, because the second snapshot reads each
/// from the bytes the first reads it from.
///
/// A table is left alone when its row of the schema and its root page are
/// the same in both snapshots and no page of its tree in the first, overflow
/// pages included, is among those that changed. The second snapshot then
/// reads the same tree from the same bytes, and has the same rows. Which
/// tree owns which page is asked of SQLite, by `dbstat`, which reads every
/// page of the first snapshot once: the cost still follows the size of the
/// database, and not the change.
///
/// Wherever that cannot be known the table is read, as every table was.
pub(crate) struct Narrow<'a> {
    changed: Option<&'a Changed>,
    /// The trees of the first snapshot by name, once they were asked for,
    /// and none where SQLite did not say.
    trees: Option<Option<BTreeMap<String, Tree>>>,
    /// The root pages of the second snapshot, by name.
    second: BTreeMap<String, Vec<i64>>,
    /// See [`DiffReading`].
    pub(crate) reading: DiffReading,
}

impl<'a> Narrow<'a> {
    /// What leaves alone the tables that none of `changed` is a page of, and
    /// with none reads every table.
    pub(crate) fn by(changed: Option<&'a Changed>) -> Narrow<'a> {
        Narrow { changed, trees: None, second: BTreeMap::new(), reading: DiffReading::default() }
    }

    /// The trees of the first snapshot with what changed in each.
    fn mapped(
        &mut self,
        conn: &Connection,
        clock: &Clock,
        changed: &Changed,
    ) -> rusqlite::Result<Option<BTreeMap<String, Tree>>> {
        let (Some(first), Some(second)) = (roots(conn, "main")?, roots(conn, SECOND)?) else {
            return Ok(None);
        };
        // A table or a view of that name is what the query below would read.
        if first.keys().any(|name| folded(name) == PAGE_OWNERS) {
            return Ok(None);
        }
        self.second = second;
        let mut trees: BTreeMap<String, Tree> = first
            .into_iter()
            .map(|(name, roots)| (name, Tree { roots, walked: false, touched: false }))
            .collect();
        let mut stmt =
            prepared(conn, clock, &format!("SELECT name, pageno FROM main.{PAGE_OWNERS}"))?;
        self.reading.mapped = true;
        let mut rows = stmt.query([])?;
        while let Some(row) = rows.next()? {
            let (ValueRef::Text(name), ValueRef::Integer(page)) =
                (row.get_ref(0)?, row.get_ref(1)?)
            else {
                return Ok(None);
            };
            let Ok(name) = std::str::from_utf8(name) else { return Ok(None) };
            // Page 1 is of the schema, under a name no row of it has.
            let Some(tree) = trees.get_mut(name) else { continue };
            tree.walked |= tree.roots.contains(&page);
            tree.touched |= changed.has(page);
        }
        Ok(Some(trees))
    }

    /// Whether the rows of table `name`, which both snapshots have under one
    /// statement, are left unread.
    fn leaves_alone(
        &mut self,
        conn: &Connection,
        clock: &Clock,
        name: &str,
    ) -> rusqlite::Result<bool> {
        let Some(changed) = self.changed else { return Ok(false) };
        if self.trees.is_none() {
            let trees = match self.mapped(conn, clock, changed) {
                Ok(trees) => trees,
                // An authorizer that `on_connect` left can refuse the
                // question, a connection can be without the module, and a
                // damaged database can fail it. Every table is then read.
                Err(why) if ends_the_call(&why) && !refused(conn, &why)? => return Err(why),
                Err(_) => None,
            };
            self.trees = Some(trees);
        }
        let Some(Some(trees)) = &self.trees else { return Ok(false) };
        let (Some(tree), Some(second)) = (trees.get(name), self.second.get(name)) else {
            return Ok(false);
        };
        Ok(tree.walked && !tree.touched && tree.roots.len() == 1 && tree.roots == *second)
    }
}

/// Compares the database `main` of `conn`, the first snapshot, with its
/// database [`SECOND`], as long as `held` lets it.
/// The tables `narrow` leaves alone are asked what every table is asked
/// before its rows are read, and their rows are not read.
pub(crate) fn compare(
    conn: &Connection,
    held: &mut Held<'_>,
    narrow: &mut Narrow<'_>,
) -> rusqlite::Result<Diff> {
    let Schemas { removed, added, matched } = schemas(conn, held)?;
    let listed = if may_have_tables(conn, &matched.after)? {
        listed(conn, &held.clock)?
    } else {
        Default::default()
    };
    let mut tables = Vec::new();
    for Agreed { name, listed, unchanged } in agreed(&held.clock, &matched, &listed)? {
        // The statements about a small table are over before SQLite asks
        // the clock, and there can be any number of small tables.
        held.clock.check()?;
        let Asked { shape, deleted, inserted, updated, .. } =
            match asked(conn, name, listed, unchanged)? {
                Ok(asked) => asked,
                Err(NotCompared::Virtual) => continue,
                Err(_) => {
                    return Err(failure(format!(
                        "table {name} has a column for every name of its rowid, \
                         so its rows cannot be told apart"
                    )));
                }
            };
        let alone = unchanged && narrow.leaves_alone(conn, &held.clock, name)?;
        let count = if alone {
            &mut narrow.reading.tables_left_alone
        } else {
            &mut narrow.reading.tables_read
        };
        *count = count.saturating_add(1);
        let mut answer = |query: Option<&Query>| {
            let keys = shape.key.len();
            query.map_or_else(|| Ok(Vec::new()), |query| rows(conn, query, keys, held, !alone))
        };
        let deleted: Vec<_> =
            answer(deleted.as_ref())?.into_iter().map(|row: DiffRow| row.key).collect();
        let (inserted, updated) = (answer(Some(&inserted))?, answer(updated.as_ref())?);
        if !(deleted.is_empty() && inserted.is_empty() && updated.is_empty()) {
            tables.push(TableDiff {
                name: name.to_owned(),
                key: shape.key,
                columns: shape.columns,
                deleted,
                inserted,
                updated,
            });
        }
    }
    Ok(Diff { schema_removed: removed, schema_added: added, tables })
}

/// Whether SQLite can list a table for the schema with these `objects`, by
/// their types. With `PRAGMA writable_schema` on, which `on_connect` can
/// leave, a row of any type can make one.
fn may_have_tables(conn: &Connection, objects: &[Object]) -> rusqlite::Result<bool> {
    Ok(objects.iter().any(Object::is_a_table)
        || conn.db_config(DbConfig::SQLITE_DBCONFIG_WRITABLE_SCHEMA)?)
}

/// A table of the second snapshot, for a diff to read.
struct Agreed<'a> {
    name: &'a str,
    listed: &'a Listed,
    /// Whether the first has it under the same statement.
    unchanged: bool,
}

/// The tables of the second snapshot, by name. It fails where a diff would
/// have to read a table by a schema that does not say which one it is: one
/// for one the rows of `sqlite_schema` have to be the tables SQLite `listed`,
/// in the second snapshot, and in the first where its rows are read too. A
/// difference would otherwise be left out and nobody told.
fn agreed<'a>(
    clock: &Clock,
    schemas: &'a Matched,
    [first, second]: &'a [BTreeMap<String, Listed>; 2],
) -> rusqlite::Result<Vec<Agreed<'a>>> {
    let mut names = BTreeMap::new();
    name_tables(&mut names, 0, clock, &schemas.before, first)?;
    name_tables(&mut names, 1, clock, &schemas.after, second)?;
    let mut out = Vec::new();
    for (name, [before, after]) in names {
        if !after.is_there() {
            continue;
        }
        let unchanged = schemas.has_all(&after);
        let of = match (after.known(), before.known()) {
            (None, _) => Err("second"),
            (_, None) if unchanged => Err("first"),
            (Some(listed), _) => Ok(Agreed { name, listed, unchanged }),
        };
        out.push(of.map_err(|which| {
            failure(format!(
                "table {name} cannot be compared: the rows of sqlite_schema in the {which} \
                 snapshot and the tables SQLite lists there do not agree on it, one row for one \
                 table and both with one name"
            ))
        })?);
    }
    Ok(out)
}

/// Whether SQLite would not take a statement, as against having failed at
/// it: an interrupt, a damaged file and a lack of memory are no refusal.
pub(crate) fn refuses(why: &rusqlite::Error) -> bool {
    use ffi::ErrorCode::{AuthorizationForStatementDenied, TooBig, Unknown};
    // `Unknown` is what `SQLITE_ERROR` is called.
    matches!(code_of(why), Some(Unknown | AuthorizationForStatementDenied | TooBig))
}

fn code_of(why: &rusqlite::Error) -> Option<ffi::ErrorCode> {
    match why {
        // How an error comes that SQLite has a place in the statement for.
        rusqlite::Error::SqlInputError { error, .. } => Some(error.code),
        _ => why.sqlite_error_code(),
    }
}

/// Whether a failure is one of the whole call, and not of the statement that
/// met it.
fn ends_the_call(why: &rusqlite::Error) -> bool {
    use ffi::ErrorCode::{DiskFull, OperationInterrupted, OutOfMemory};
    matches!(code_of(why), Some(OperationInterrupted | OutOfMemory | DiskFull))
}

/// The most instructions a statement may have where nobody set
/// `SQLITE_LIMIT_VDBE_OP`.
const MOST_INSTRUCTIONS: i32 = 250_000_000;

/// Whether `why` a statement was not compiled is that SQLite would not take
/// it, so that there is a reason to ask in another way. Every other failure
/// ends the call: an interrupt that was passed over would be lost, and a
/// quota that is full is so for the next statement too.
///
/// SQLite gives a lack of memory as the reason for a statement with more
/// instructions than the limit on them. No statement of a diff comes near the
/// limit SQLite begins with, so that is the reason only where `on_connect` set
/// a lower one.
fn refused(conn: &Connection, why: &rusqlite::Error) -> rusqlite::Result<bool> {
    Ok(refuses(why)
        || code_of(why) == Some(ffi::ErrorCode::OutOfMemory)
            && conn.limit(Limit::SQLITE_LIMIT_VDBE_OP)? < MOST_INSTRUCTIONS)
}

/// What [`prepared`] gave, or nothing where SQLite would not take the
/// statement.
fn taken<'c>(
    conn: &Connection,
    stmt: rusqlite::Result<Statement<'c>>,
) -> rusqlite::Result<Option<Statement<'c>>> {
    match stmt {
        Err(why) if refused(conn, &why)? => Ok(None),
        stmt => stmt.map(Some),
    }
}

/// The three queries of a table, compiled, where a diff asks them.
type Compiled<'c> = [Option<Statement<'c>>; 3];

/// What the rows of a query are read for.
#[derive(Clone, Copy, Debug, PartialEq)]
enum Reading {
    /// The answer of a diff.
    InOrder,
    /// To count all of them, in any order.
    All,
    /// To stop after a few, so from where the table begins as it is stored.
    First,
}

/// The queries a diff asks of a table, compiled, in the order deleted,
/// inserted and updated. Where their order is not wanted each is compiled a
/// second time without it, and that one is given. To count its rows the join
/// keeps the order in the one plan it should have, which does not sort. It is
/// not what a few rows are read by where that can be helped: its order can
/// begin at the end of the table.
fn compiled<'c>(
    conn: &'c Connection,
    clock: &Clock,
    asked: &Asked,
    reading: Reading,
) -> rusqlite::Result<Result<Compiled<'c>, NotCompared>> {
    let mut out = [None, None, None];
    let queries = [asked.deleted.as_ref(), Some(&asked.inserted), asked.updated.as_ref()];
    for (out, query) in out.iter_mut().zip(queries) {
        let Some(query) = query else { continue };
        let (query, plan) = chosen(conn, clock, query, false)?;
        let mut stmt = prepared(conn, clock, &query.in_order());
        let unsorted = match (reading, &query.joined) {
            (Reading::InOrder, _) => None,
            (Reading::All, Some(joined)) if joined.is_run_by(&plan) => None,
            (Reading::First, Some(joined))
                if taken(conn, prepared(conn, clock, &joined.otherwise.unsorted()))?.is_some() =>
            {
                Some(&joined.otherwise)
            }
            _ => Some(query),
        };
        if let Some(query) = unsorted {
            stmt = stmt.and_then(|_| prepared(conn, clock, &query.unsorted()));
        }
        let Some(stmt) = taken(conn, stmt)? else { return Ok(Err(NotCompared::Refused)) };
        *out = Some(stmt);
    }
    Ok(Ok(out))
}

/// What one snapshot says of one of its tables.
struct Described {
    listed: Listed,
    class: TableClass,
    /// See [`TableCoverage::virtual_table`].
    virtual_table: Option<String>,
}

/// Says of each table `listed` of database `of` what it is.
fn classed(
    conn: &Connection,
    clock: &Clock,
    of: &str,
    listed: BTreeMap<String, Listed>,
) -> rusqlite::Result<BTreeMap<String, Described>> {
    // The virtual tables, and whether SQLite asked the module of each which
    // names are its own. It did not ask one it does not have, or that does
    // not open its table.
    let mut virtuals: Vec<(String, bool)> = Vec::new();
    for (name, _) in listed.iter().filter(|(_, listed)| listed.kind == "virtual") {
        let sql = format!("SELECT 1 FROM {of}.{}", quoted(name));
        let opened = match prepared(conn, clock, &sql) {
            Ok(_) => true,
            // What a module fails with is its own affair, but for what ends
            // the call wherever it comes from.
            Err(why) if ends_the_call(&why) && !refused(conn, &why)? => return Err(why),
            Err(_) => false,
        };
        virtuals.push((name.clone(), opened));
    }
    let mut out = BTreeMap::new();
    for (name, listed) in listed {
        clock.check()?;
        // The virtual tables this can be a shadow table of, by its name:
        // theirs, `_`, and a word that only their module knows. A name can
        // be a million bytes long and there can be thousands of either, so
        // nothing is copied, and most are told by one byte.
        let owners: Vec<&(String, bool)> = virtuals
            .iter()
            .filter(|(owner, _)| {
                name.as_bytes().get(owner.len()) == Some(&b'_')
                    && name
                        .get(..owner.len())
                        .is_some_and(|start| start.eq_ignore_ascii_case(owner))
            })
            .collect();
        let class = match listed.kind.as_str() {
            "virtual" => TableClass::Virtual,
            "shadow" => TableClass::Shadow,
            _ if name.get(..7).is_some_and(|start| start.eq_ignore_ascii_case("sqlite_")) => {
                TableClass::Sqlite
            }
            _ if owners.iter().any(|(_, was_asked)| !was_asked) => TableClass::Unknown,
            _ => TableClass::Application,
        };
        let virtual_table = match (class, owners.as_slice()) {
            (TableClass::Shadow, [(owner, _)]) => Some(owner.clone()),
            _ => None,
        };
        out.insert(name, Described { listed, class, virtual_table });
    }
    Ok(out)
}

impl Matched {
    /// Whether the first schema has every row of a table of the second.
    fn has_all<L>(&self, of_second: &Named<'_, L>) -> bool {
        of_second.rows.iter().all(|row| self.in_second.contains(&row.rowid))
    }
}

/// `text` of `sqlite_schema` as SQLite compares it when it reads the schema:
/// up to a zero byte, and without regard to the case of ASCII letters.
fn folded(text: &str) -> String {
    text.split('\0').next().unwrap_or_default().to_ascii_lowercase()
}

/// What one snapshot has under one name. `L` is what is known of a table that
/// SQLite lists.
struct Named<'a, L> {
    /// The rows of its schema that are for a table of this name.
    rows: Vec<&'a Object>,
    /// What SQLite lists under it.
    listed: Option<&'a L>,
    /// Whether these are one table: SQLite lists it, and one row and no
    /// other is for it. SQLite takes a row for a table's in other cases too:
    /// under a name that is not written as it lists it; and of two rows for
    /// one table (`IF NOT EXISTS`) it takes the one it reads first, where
    /// nothing here can tell which.
    agrees: bool,
}

impl<L> Default for Named<'_, L> {
    fn default() -> Self {
        Named { rows: Vec::new(), listed: None, agrees: false }
    }
}

impl<'a, L> Named<'a, L> {
    fn is_there(&self) -> bool {
        self.listed.is_some() || !self.rows.is_empty()
    }

    /// What the table is, where that can be told.
    fn known(&self) -> Option<&'a L> {
        self.listed.filter(|_| self.agrees)
    }
}

impl Named<'_, Described> {
    fn class(&self) -> TableClass {
        self.known().map_or(TableClass::Unknown, |of| of.class)
    }
}

/// Puts what one snapshot has at `side` of the tables in `named`.
fn name_tables<'a, L>(
    named: &mut BTreeMap<&'a str, [Named<'a, L>; 2]>,
    side: usize,
    clock: &Clock,
    objects: &'a [Object],
    listed: &'a BTreeMap<String, L>,
) -> rusqlite::Result<()> {
    let mut alike: BTreeMap<String, usize> = BTreeMap::new();
    for object in objects.iter().filter(|object| object.is_a_table()) {
        clock.check()?;
        let count = alike.entry(folded(&object.names.1)).or_default();
        *count = count.saturating_add(1);
        if let Some(named) = named.entry(&object.names.1).or_default().get_mut(side) {
            named.rows.push(object);
        }
    }
    for (name, of) in listed {
        clock.check()?;
        let Some(named) = named.entry(name).or_default().get_mut(side) else { continue };
        named.listed = Some(of);
        named.agrees = named.rows.len() == 1 && alike.get(&folded(name)) == Some(&1);
    }
    Ok(())
}

/// A table of either snapshot, and what a diff does with it.
struct Table {
    name: String,
    class: TableClass,
    /// See [`TableCoverage::virtual_table`].
    virtual_table: Option<String>,
    /// See [`TableCoverage::statement_changed`].
    replaced: bool,
    /// Why a summary does not look at it, whatever a diff does.
    unsupported: Option<NotCompared>,
    /// Whether what it is cannot be told in one of the two.
    unknown: bool,
    asked: Result<Asked, NotCompared>,
}

impl Table {
    /// What a diff asks of the table, and its queries compiled; or why a
    /// summary and a preview leave the table out.
    fn queries<'c>(
        &self,
        conn: &'c Connection,
        clock: &Clock,
        reading: Reading,
    ) -> rusqlite::Result<Result<(&Asked, Compiled<'c>), NotCompared>> {
        let asked = match (self.unsupported, &self.asked) {
            (Some(why), _) => return Ok(Err(why)),
            (None, Err(why)) => return Ok(Err(*why)),
            (None, Ok(_)) if self.replaced => return Ok(Err(NotCompared::Replaced)),
            (None, Ok(asked)) => asked,
        };
        Ok(compiled(conn, clock, asked, reading)?.map(|queries| (asked, queries)))
    }
}

/// Gives `then` each table that either snapshot has by its schema or by the
/// list of SQLite, by name.
fn each_table(
    conn: &Connection,
    clock: &Clock,
    schemas: &Matched,
    mut then: impl FnMut(Table) -> rusqlite::Result<()>,
) -> rusqlite::Result<()> {
    let [first, second] = listed(conn, clock)?;
    let first = classed(conn, clock, "main", first)?;
    let second = classed(conn, clock, SECOND, second)?;
    let mut names = BTreeMap::new();
    name_tables(&mut names, 0, clock, &schemas.before, &first)?;
    name_tables(&mut names, 1, clock, &schemas.after, &second)?;
    for (name, [before, after]) in names {
        clock.check()?;
        // As the second has it, and then as the first has.
        let sides = || [&after, &before].into_iter().filter(|side| side.is_there());
        let shown = if after.is_there() { &after } else { &before };
        let unsupported = sides().find_map(|side| match side.class() {
            TableClass::Virtual => Some(NotCompared::Virtual),
            TableClass::Shadow => Some(NotCompared::Shadow),
            TableClass::Unknown => Some(NotCompared::Unknown),
            TableClass::Application | TableClass::Sqlite => None,
        });
        // A diff goes by the rows of the second alone.
        let same = schemas.has_all(&after);
        let both_ways = same
            && before.rows.iter().all(|row| schemas.in_first.contains(&row.rowid))
            && before.rows.is_empty() == after.rows.is_empty();
        let asked = match after.known() {
            _ if !after.is_there() && shown.class() == TableClass::Virtual => {
                Err(NotCompared::Virtual)
            }
            _ if !after.is_there() => Err(NotCompared::Removed),
            None => Err(NotCompared::Unknown),
            Some(of) => match asked(conn, name, &of.listed, same) {
                Err(why) if refuses(&why) => Err(NotCompared::Refused),
                asked => asked?,
            },
        };
        then(Table {
            name: name.to_owned(),
            class: shown.class(),
            virtual_table: shown.known().and_then(|of| of.virtual_table.clone()),
            replaced: before.is_there() && after.is_there() && !both_ways,
            unsupported,
            unknown: sides().any(|side| side.class() == TableClass::Unknown),
            asked,
        })?;
    }
    Ok(())
}

/// Counts what [`compare`] would give, for the tables a summary looks at,
/// and keeps no row: see [`compiled`].
pub(crate) fn summarize(conn: &Connection, clock: &Clock) -> rusqlite::Result<DiffSummary> {
    let schemas = matched(conn)?;
    let mut held = Held { clock: clock.clone(), count: None };
    let mut tables = Vec::new();
    each_table(conn, clock, &schemas, |table| {
        let mut counts = [None; 3];
        let not_compared = match table.queries(conn, clock, Reading::All)? {
            Err(why) => Some(why),
            Ok((_, queries)) => {
                for (count, query) in counts.iter_mut().zip(queries) {
                    *count = Some(query.map_or(Ok(0), |mut query| passed(&mut query, &mut held))?);
                }
                None
            }
        };
        let [deleted, inserted, updated] = counts;
        tables.push(TableSummary { name: table.name, deleted, inserted, updated, not_compared });
        Ok(())
    })?;
    let changed = |of: &[Object], same: &BTreeSet<i64>| {
        number(of.iter().filter(|object| !same.contains(&object.rowid)).count())
    };
    Ok(DiffSummary {
        same_image: false,
        schema_removed: changed(&schemas.before, &schemas.in_first),
        schema_added: changed(&schemas.after, &schemas.in_second),
        tables,
    })
}

/// What is left of the limits of a preview, and its clock.
struct Room {
    clock: Clock,
    /// The rows of the whole, and those of the table it is at.
    rows: u64,
    of_table: u64,
    bytes: u64,
    /// Whether a row or a value of the table found no room.
    cut: bool,
}

impl Room {
    fn next_table(&mut self, limits: &PreviewLimits) {
        self.of_table = limits.max_rows_per_table.min(self.rows);
        self.cut = false;
    }

    fn finished(&self) -> bool {
        self.of_table > 0 && !self.cut
    }

    /// Copies one more row, if there is time left, but for each text and
    /// blob that finds no room. Gives nothing where there is no room for the
    /// row without them.
    fn take(&mut self, row: &[ValueRef<'_>]) -> rusqlite::Result<Option<Cells>> {
        self.clock.check()?;
        let of_values = number(row.len()).saturating_mul(8);
        let (Some(rows), Some(of_table), Some(mut bytes)) = (
            self.rows.checked_sub(1),
            self.of_table.checked_sub(1),
            self.bytes.checked_sub(of_values),
        ) else {
            self.cut = true;
            return Ok(None);
        };
        let mut cells = Vec::with_capacity(row.len());
        for (at, value) in row.iter().enumerate() {
            let Some(left) = bytes.checked_sub(length(*value)) else {
                self.cut = true;
                cells.push(None);
                continue;
            };
            bytes = left;
            let copied = Value::try_from(*value).map_err(|why| {
                rusqlite::Error::FromSqlConversionFailure(at, value.data_type(), Box::new(why))
            });
            cells.push(Some(copied?));
        }
        (self.rows, self.of_table, self.bytes) = (rows, of_table, bytes);
        Ok(Some(cells))
    }
}

/// The values of the row SQLite is at.
fn values<'r>(row: &'r Row<'_>) -> rusqlite::Result<Vec<ValueRef<'r>>> {
    (0..row.as_ref().column_count()).map(|at| row.get_ref(at)).collect()
}

/// The rows of the two schemas that differ, as long as there is room.
fn first_of_schemas(
    conn: &Connection,
    schemas: &Matched,
    room: &mut Room,
) -> rusqlite::Result<[Vec<PreviewSchemaRow>; 2]> {
    let (was, is) = schemas.copied.as_ref().map(|(was, is)| (was, is)).unzip();
    let sides = [
        ("main", &schemas.before, &schemas.in_first, was),
        (SECOND, &schemas.after, &schemas.in_second, is),
    ];
    let mut out = [Vec::new(), Vec::new()];
    for (out, (of, objects, same, copied)) in out.iter_mut().zip(sides) {
        let sql =
            format!("SELECT type, name, tbl_name, sql FROM {of}.sqlite_schema WHERE rowid = ?1");
        for object in objects.iter().filter(|object| !same.contains(&object.rowid)) {
            let place = usize::try_from(object.rowid).unwrap_or(usize::MAX);
            let taken = match copied.and_then(|rows| rows.get(place)) {
                Some(SchemaRow { kind, name, table, sql }) => {
                    let sql = sql.as_deref().map_or(ValueRef::Null, ValueRef::from);
                    let [kind, name, table] = [kind, name, table].map(|text| text.as_str().into());
                    room.take(&[kind, name, table, sql])?
                }
                None => conn.query_row(&sql, [object.rowid], |row| room.take(&values(row)?))?,
            };
            let Some(row) = taken else { break };
            // Both ways give four values.
            let mut row = row.into_iter();
            let mut next = || row.next().flatten();
            let [kind, name, table, sql] = [next(), next(), next(), next()];
            out.push(PreviewSchemaRow { kind, name, table, sql });
        }
    }
    Ok(out)
}

/// How many rows of each of the three lists to read, so that they are as many
/// as there is room for, or one more, and come from where the table begins.
///
/// One query after the other would read a table to its end for the rows that
/// were deleted, and find none, before it gave the first that was updated. So
/// the two versions are first gone through side by side, a row of the one and
/// a row of the other, until enough of them differ. What the lists are read
/// for then lies before that place.
fn sought(
    conn: &Connection,
    clock: &Clock,
    asked: &Asked,
    most: u64,
) -> rusqlite::Result<[u64; 3]> {
    let Some(sides) = &asked.sides else { return Ok([most; 3]) };
    let [was, is] = sides.each_ref().map(|sql| taken(conn, prepared(conn, clock, sql)));
    // A limit that `on_connect` set can take the queries and not these. The
    // lists are then read one after the other.
    let (Some(mut was), Some(mut is)) = (was?, is?) else { return Ok([most; 3]) };
    let (mut was, mut is) = (was.query([])?, is.query([])?);
    let next = |rows: &mut Rows<'_>| {
        clock.check()?;
        rows.next()?.map(|row| row.get::<_, Option<bool>>(0)).transpose()
    };
    let [mut deleted, mut inserted, mut updated] = [0_u64; 3];
    while deleted.saturating_add(inserted).saturating_add(updated) < most {
        // Of one that has ended, nothing again.
        let (of_first, of_second) = (next(&mut was)?, next(&mut is)?);
        match of_second {
            Some(None) => inserted = inserted.saturating_add(1),
            Some(Some(true)) => updated = updated.saturating_add(1),
            _ => {}
        }
        match of_first {
            Some(Some(true)) => deleted = deleted.saturating_add(1),
            None if of_second.is_none() => return Ok([deleted, inserted, updated]),
            _ => {}
        }
    }
    Ok([deleted, inserted, updated])
}

/// The first `wanted` rows of a query, as long as there is room: `keys` values
/// of the key, and the columns.
fn first_rows(
    query: Option<Statement<'_>>,
    wanted: u64,
    keys: usize,
    room: &mut Room,
) -> rusqlite::Result<Vec<PreviewRow>> {
    let mut out = Vec::new();
    let Some(mut query) = query else { return Ok(out) };
    let mut rows = query.query([])?;
    while number(out.len()) < wanted && room.of_table > 0 {
        let Some(row) = rows.next()? else { break };
        let Some(mut key) = room.take(&values(row)?)? else { break };
        let values = key.split_off(keys.min(key.len()));
        out.push(PreviewRow { key, values });
    }
    Ok(out)
}

/// Gives the first rows of what [`compare`] would, for the tables a summary
/// looks at, and stops where `limits` are reached.
pub(crate) fn preview(
    conn: &Connection,
    clock: &Clock,
    limits: &PreviewLimits,
) -> rusqlite::Result<DiffPreview> {
    let schemas = matched(conn)?;
    let (clock_of_rows, bytes) = (clock.clone(), limits.max_bytes);
    let mut room =
        Room { clock: clock_of_rows, rows: limits.max_rows, of_table: 0, bytes, cut: false };
    room.next_table(limits);
    let [schema_removed, schema_added] = first_of_schemas(conn, &schemas, &mut room)?;
    let mut finished = room.finished();
    let mut tables = Vec::new();
    each_table(conn, clock, &schemas, |table| {
        room.next_table(limits);
        let mut told = TablePreview::default();
        match table.queries(conn, clock, Reading::First)? {
            Err(why) => told.not_compared = Some(why),
            Ok((asked, [deleted, inserted, updated])) => {
                let [of_deleted, of_inserted, of_updated] =
                    sought(conn, clock, asked, room.of_table)?;
                let Shape { key, columns, .. } = &asked.shape;
                let mut rows = |query, wanted| first_rows(query, wanted, key.len(), &mut room);
                told.deleted = rows(deleted, of_deleted)?.into_iter().map(|row| row.key).collect();
                told.inserted = rows(inserted, of_inserted)?;
                told.updated = rows(updated, of_updated)?;
                told.finished = room.finished();
                if !told.has_no_row() {
                    (told.key, told.columns) = (key.clone(), columns.clone());
                }
            }
        }
        finished &= told.finished;
        tables.push(TablePreview { name: table.name, ..told });
        Ok(())
    })?;
    Ok(DiffPreview { same_image: false, schema_removed, schema_added, tables, finished })
}

/// Says what [`compare`] looks at, and reads no row of a table for it. The
/// connection does not say whose `on_connect` ran on it, so the caller does.
pub(crate) fn cover(
    conn: &Connection,
    clock: &Clock,
    same_on_connect: bool,
) -> rusqlite::Result<DiffCoverage> {
    let mut tables = Vec::new();
    each_table(conn, clock, &matched(conn)?, |table| {
        let why = match &table.asked {
            Err(why) => Some(*why),
            // A diff fails at a query SQLite does not take, so that is asked
            // before anything is said to be compared.
            Ok(asked) => match compiled(conn, clock, asked, Reading::InOrder)? {
                Err(why) => Some(why),
                Ok(_) => table.replaced.then_some(NotCompared::Replaced),
            },
        };
        let not_compared = match why {
            // That a diff fails at the table, or passes over it, says more.
            Some(NotCompared::NoKey | NotCompared::Refused | NotCompared::Virtual) => why,
            // A diff gives its rows, and nobody can say what they are.
            _ if table.unknown => Some(NotCompared::Unknown),
            _ => why,
        };
        tables.push(TableCoverage {
            name: table.name,
            class: table.class,
            virtual_table: table.virtual_table,
            statement_changed: table.replaced,
            not_compared,
        });
        Ok(())
    })?;
    Ok(DiffCoverage { same_image: false, same_on_connect, tables, outside: OUTSIDE })
}

#[cfg(test)]
mod tests {
    use std::sync::Arc;
    use std::sync::atomic::{AtomicBool, Ordering};
    use std::time::Duration;

    use rusqlite::StatementStatus;
    use rusqlite::hooks::{AuthAction, AuthContext, Authorization};

    use super::*;
    use crate::{ConnectHook, Db, Error, Options, Snapshot};

    /// A file of `pages` pages of `page_size` bytes with the header of a
    /// database, and nothing else of one.
    fn file(page_size: usize, pages: usize) -> PageTable {
        let mut image = [7_u8].repeat(page_size.checked_mul(pages).unwrap());
        image[..HEADER].fill(0);
        let field = if page_size == 65_536 { 1 } else { u16::try_from(page_size).unwrap() };
        image[16..18].copy_from_slice(&field.to_be_bytes());
        PageTable::from_bytes(&image).unwrap()
    }

    /// `first` with one byte written at `offset`.
    fn written(first: &PageTable, offset: u64) -> PageTable {
        let mut second = first.clone();
        second.write_at(offset, &[1]).unwrap();
        second
    }

    /// The pages of `first`, of 1 to `pages`, that changed.
    fn pages_changed(first: &PageTable, second: &PageTable, pages: i64) -> Vec<i64> {
        let changed = Changed::between(first, second).unwrap();
        (1..=pages).filter(|page| changed.has(*page)).collect()
    }

    /// A granule that is not shared marks every page that lies in it, and a
    /// page every granule it lies in.
    #[test]
    fn a_page_changed_when_a_granule_it_lies_in_is_not_shared() {
        // Eight pages to a granule: the fourth granule is pages 25 to 32.
        let small = file(512, 64);
        let at = 3 * 4096 + 10;
        assert_eq!(pages_changed(&small, &written(&small, at), 64), (25..=32).collect::<Vec<_>>());
        // Four granules to a page, and the byte in the third of page 2.
        let large = file(16_384, 4);
        assert_eq!(pages_changed(&large, &written(&large, 16_384 + 2 * 4096 + 5), 4), [2]);
        assert_eq!(pages_changed(&large, &written(&large, 16_384), 4), [2]);
        assert_eq!(pages_changed(&large, &written(&large, 2 * 16_384 - 1), 4), [2]);
        let largest = file(65_536, 3);
        assert_eq!(pages_changed(&largest, &written(&largest, 3 * 65_536 - 1), 3), [3]);
        // What is no page of the file has changed.
        let changed = Changed::between(&small, &written(&small, at)).unwrap();
        for page in [0, -1, i64::MIN, 65, i64::MAX] {
            assert!(changed.has(page), "page {page}");
        }
    }

    /// A file that was made longer has no granule in the part it gained, and
    /// the walk of the two trees lists nothing there. The pages of the first
    /// past the end of the second are not pages of the second all the same.
    #[test]
    fn a_page_past_the_end_of_the_shorter_file_changed() {
        let shorter = file(512, 16);
        let mut first = shorter.clone();
        first.truncate(64 * 512).unwrap();
        let second = written(&shorter, 4096 + 100);
        assert_eq!(first.changed_pages(&second), [1]);
        let past: Vec<i64> = (9..=64).collect();
        assert_eq!(pages_changed(&first, &second, 64), past);
        // And the other way, where the first is the shorter.
        assert_eq!(pages_changed(&second, &first, 64), past);
    }

    /// Nothing is said of two files that do not read a page in one way, of a
    /// file that is no database, and of two that share nothing.
    #[test]
    fn no_page_is_told_apart_where_no_table_can_be_left_alone() {
        let first = file(4096, 8);
        assert!(Changed::between(&first, &written(&first, 5000)).is_some());
        // The page size, the versions of the format, the reserved bytes, the
        // format of the schema and the text encoding. The counter of changes
        // and the mode of auto-vacuum are free.
        for (field, told) in [
            (16, false),
            (17, false),
            (18, false),
            (19, false),
            (20, false),
            (23, false),
            (24, true),
            (47, false),
            (52, true),
            (59, false),
            (64, true),
        ] {
            let second = written(&first, field);
            assert_eq!(Changed::between(&first, &second).is_some(), told, "byte {field}");
            assert_eq!(Changed::between(&second, &first).is_some(), told, "byte {field}");
        }
        let short = PageTable::from_bytes(&[0; 99]).unwrap();
        assert!(Changed::between(&short, &first).is_none());
        assert!(Changed::between(&first, &short).is_none());
        for size in [0, 3, 256, 513] {
            let mut odd = first.clone();
            odd.write_at(16, &u16::to_be_bytes(size)).unwrap();
            assert!(Changed::between(&odd, &odd.clone()).is_none(), "a page size of {size}");
        }
        assert!(Changed::between(&first, &file(4096, 8)).is_none());
    }

    /// What `setup` makes, and what `change` makes of it.
    fn two(opts: Options, setup: &str, change: &str) -> (Snapshot, Snapshot) {
        let fork = Db::new(opts).unwrap().fork().unwrap();
        fork.conn().execute_batch(setup).unwrap();
        let first = fork.snapshot().unwrap();
        fork.conn().execute_batch(change).unwrap();
        (first, fork.into_snapshot().unwrap())
    }

    /// Two snapshots with a difference of every kind, and after the last of
    /// them, by name, a table that is as it was.
    fn one_of_each(opts: Options) -> (Snapshot, Snapshot) {
        two(
            opts,
            "CREATE TABLE gone(x);
             CREATE TABLE k(a TEXT, b INT, v, PRIMARY KEY (a, b)) WITHOUT ROWID;
             INSERT INTO k VALUES ('x', 1, x'00ff00'), ('yy', 2, 1.5);
             CREATE TABLE r(id INTEGER PRIMARY KEY, v);
             INSERT INTO r VALUES (1, 'aa'), (2, 'bb'), (3, NULL);
             CREATE TABLE same(z);
             INSERT INTO same VALUES (1);",
            "DROP TABLE gone;
             CREATE TABLE new(y);
             INSERT INTO new VALUES ('new');
             DELETE FROM k WHERE a = 'x';
             UPDATE k SET v = NULL;
             DELETE FROM r WHERE id = 1;
             UPDATE r SET v = 'bbbb' WHERE id = 2;
             INSERT INTO r VALUES (4, 'd\u{e9}'), (5, 7);",
        )
    }

    /// The rows of the answer to `one_of_each` in the order they are made:
    /// the values each has, and the bytes of its texts and blobs.
    const COUNTED: [(u64, u64); 9] = [
        // table, gone, gone, CREATE TABLE gone(x)
        (4, 5 + 4 + 4 + 20),
        // table, new, new, CREATE TABLE new(y)
        (4, 5 + 3 + 3 + 19),
        // Deleted from k: its key. Updated: the key again among the columns.
        (2, 1),
        (5, 2 + 2),
        // The row of the new table, and its rowid.
        (2, 3),
        // Deleted from r, inserted twice, updated. Text is counted in bytes.
        (1, 0),
        (3, 3),
        (3, 0),
        (3, 4),
    ];

    const STOP: &str = "that is enough";

    /// Counts a diff until its row `last`, where `then` says how it goes on.
    /// Gives what the diff gave and what was counted.
    fn counted(
        (first, second): &(Snapshot, Snapshot),
        last: usize,
        mut then: impl FnMut() -> rusqlite::Result<()>,
    ) -> (Result<Diff, Error>, Vec<(u64, u64)>) {
        let mut seen = Vec::new();
        let result = first.diff_counting(second, |values, content| {
            seen.push((values, content));
            if seen.len() == last { then() } else { Ok(()) }
        });
        (result, seen)
    }

    #[test]
    #[cfg_attr(miri, ignore = "calls into SQLite, which Miri cannot run")]
    fn each_row_of_the_answer_is_counted_once_and_the_first_refused_is_the_last_read() {
        let both = one_of_each(Options::default());
        let (whole, seen) = counted(&both, 0, || unreachable!());
        assert_eq!(seen, COUNTED);
        assert_eq!(whole.unwrap(), both.0.diff(&both.1).unwrap());
        for last in 1..=COUNTED.len() {
            let (stopped, seen) = counted(&both, last, || Err(failure(STOP.to_owned())));
            assert!(stopped.is_err_and(|why| why.to_string().contains(STOP)), "row {last}");
            assert_eq!(seen, COUNTED[..last]);
        }
        // Nothing is counted where nothing differs.
        let (nothing, seen) = counted(&(both.0.clone(), both.0.clone()), 0, || unreachable!());
        assert!(nothing.unwrap().is_empty() && seen.is_empty());
    }

    /// Text that is not UTF-8 cannot be copied, so the error says which came
    /// first. A value too large for its caller is not copied to learn that.
    #[test]
    #[cfg_attr(miri, ignore = "calls into SQLite, which Miri cannot run")]
    fn a_row_is_counted_before_any_of_it_is_copied() {
        let both = two(
            Options::default(),
            "CREATE TABLE t(v)",
            "INSERT INTO t VALUES (CAST(x'ff' AS TEXT))",
        );
        let (refused, seen) = counted(&both, 1, || Err(failure(STOP.to_owned())));
        assert_eq!(seen, [(2, 1)]);
        assert!(refused.unwrap_err().to_string().contains(STOP));
        let (copied, seen) = counted(&both, 1, || Ok(()));
        assert_eq!(seen, [(2, 1)]);
        assert!(!copied.unwrap_err().to_string().contains(STOP));
    }

    /// SQLite reads a statement in the schema as bytes, and so runs with one
    /// that is a blob or is not UTF-8. It is in the way of a diff only when
    /// the answer has to hold it.
    #[test]
    #[cfg_attr(miri, ignore = "calls into SQLite, which Miri cannot run")]
    fn a_statement_that_is_no_text_is_no_obstacle_where_it_did_not_change() {
        for (sql, why) in [
            ("CAST(sql AS BLOB)", "Invalid column type Blob"),
            ("CAST(CAST(sql AS BLOB) || x'202d2dff' AS TEXT)", "invalid utf-8"),
        ] {
            let (first, second) = two(
                Options::default(),
                &format!(
                    "CREATE TABLE t(v);
                     CREATE VIEW w AS SELECT 1;
                     PRAGMA writable_schema=ON;
                     UPDATE sqlite_schema SET sql = {sql} WHERE name = 'w';
                     PRAGMA writable_schema=RESET;"
                ),
                "INSERT INTO t VALUES (1)",
            );
            let changed = first.diff(&second).unwrap();
            assert!(changed.schema_added.is_empty() && changed.schema_removed.is_empty());
            assert_eq!(changed.tables.len(), 1, "{sql}");
            let empty = Db::new(Options::default()).unwrap().head();
            let failed = empty.diff(&second).unwrap_err().to_string();
            assert!(failed.contains(why), "{failed}");
        }
    }

    /// Rows of one hash are most often of one statement, and need not be. Of
    /// one statement each is compared once, and a hash that two statements
    /// have changes no answer.
    #[test]
    fn rows_of_a_schema_are_paired_by_what_they_say_and_not_by_their_hash() {
        let paired = |first: &[(i64, char)], second: &[(i64, char)]| {
            let rowids = |of: &[(i64, char)]| of.iter().map(|(rowid, _)| *rowid).collect();
            let says = |of: &[(i64, char)], rowid| of.iter().find(|row| row.0 == rowid).unwrap().1;
            let (mut asked, mut out) = (0, Rowids::default());
            let mut same = |was, is| {
                asked += 1;
                Ok(says(first, was) == says(second, is))
            };
            pair(&[rowids(first), rowids(second)], &mut same, &mut out).unwrap();
            (Vec::from_iter(out.0), Vec::from_iter(out.1), asked)
        };
        assert_eq!(paired(&[(1, 'a')], &[(5, 'a')]), (vec![1], vec![5], 1));
        assert_eq!(paired(&[(1, 'a')], &[(5, 'b')]), (vec![], vec![], 1));
        assert_eq!(paired(&[(1, 'a')], &[]), (vec![], vec![], 0));
        let (first, second, _) =
            paired(&[(1, 'a'), (2, 'b'), (3, 'c')], &[(4, 'c'), (5, 'd'), (6, 'a'), (7, 'a')]);
        assert_eq!((first, second), (vec![1, 3], vec![4, 6, 7]));
        let many = |from: i64| (from..from + 100).map(|rowid| (rowid, 'a')).collect::<Vec<_>>();
        let (first, second, asked) = paired(&many(0), &many(500));
        assert_eq!((first.len(), second.len()), (100, 100));
        assert!(asked < 200, "{asked}");
    }

    /// Many rows of one name, which only a schema written to by hand has. A
    /// row is in the answer when the other schema has none like it.
    #[test]
    #[cfg_attr(miri, ignore = "calls into SQLite, which Miri cannot run")]
    fn rows_of_a_schema_that_have_one_name_are_told_apart_by_their_statements() {
        let view = |n: u8| format!("CREATE VIEW IF NOT EXISTS w AS SELECT {n}");
        // Text, the same bytes as a blob, and what is no UTF-8.
        let values = [
            format!("'{}'", view(1)),
            format!("CAST('{}' AS BLOB)", view(1)),
            format!("'{}'", view(2)),
            format!("CAST(CAST('{}' AS BLOB) || x'202d2dff' AS TEXT)", view(3)),
            format!("'{}'", view(4)),
        ];
        let made = |rows: &[usize]| {
            let fork = Db::new(Options::default()).unwrap().fork().unwrap();
            fork.conn().execute_batch("CREATE TABLE t(v); PRAGMA writable_schema=ON").unwrap();
            for at in rows {
                let sql = format!(
                    "INSERT INTO sqlite_schema VALUES ('view', 'w', 'w', 0, {})",
                    values[*at]
                );
                fork.conn().execute_batch(&sql).unwrap();
            }
            fork.into_snapshot().unwrap()
        };
        // Only statements that are text, and so can be given, are in one alone.
        for (first, second) in [
            (vec![0, 1, 3, 2, 0], vec![3, 0, 1, 1]),
            (vec![2, 2, 0], vec![4, 0, 0, 4]),
            (vec![3, 3, 1], vec![1, 3]),
            (vec![0, 2], vec![]),
            (vec![2], vec![0, 2, 0]),
        ] {
            let only = |of: &[usize], other: &[usize]| {
                let mut only: Vec<_> = of.iter().filter(|at| !other.contains(at)).collect();
                only.sort();
                only.into_iter().map(|at| values[*at].trim_matches('\'').to_owned()).collect()
            };
            let expected: [Vec<String>; 2] = [only(&first, &second), only(&second, &first)];
            let (before, after) = (made(&first), made(&second));
            let diff = before.diff(&after).unwrap();
            let given = [diff.schema_removed, diff.schema_added].map(|rows| {
                let mut given: Vec<_> = rows.into_iter().map(|row| row.sql.unwrap()).collect();
                given.sort();
                given
            });
            assert_eq!(given, expected, "{first:?} and {second:?}");
            let summary = before.diff_summary(&after).unwrap();
            let counted = [summary.schema_removed, summary.schema_added];
            assert_eq!(counted, expected.map(|rows| number(rows.len())));
        }
    }

    /// An authorizer the caller's `on_connect` left can refuse the rowids of
    /// a schema, or have them read as NULL. No diff needs them.
    #[test]
    #[cfg_attr(miri, ignore = "calls into SQLite, which Miri cannot run")]
    fn a_schema_whose_rowids_cannot_be_read_is_compared_and_counted_all_the_same() {
        let mut fork = Db::new(Options::default()).unwrap().fork().unwrap();
        fork.conn()
            .execute_batch(&format!(
                "ATTACH ':memory:' AS {SECOND};
                 CREATE TABLE gone(x);
                 CREATE TABLE r(v); INSERT INTO r VALUES (1), (2);
                 CREATE TABLE same(z); INSERT INTO same VALUES (1);
                 CREATE VIEW w AS SELECT 1;
                 CREATE TABLE {SECOND}.new(y); INSERT INTO {SECOND}.new VALUES ('new');
                 CREATE TABLE {SECOND}.same(z); INSERT INTO {SECOND}.same VALUES (1);
                 CREATE VIEW {SECOND}.w AS SELECT 'other';
                 CREATE TABLE {SECOND}.r(v); INSERT INTO {SECOND}.r VALUES (1), ('two');"
            ))
            .unwrap();
        let compared = |conn: &Connection, last: usize| {
            let (clock, mut seen) = (Clock::started(None), Vec::new());
            let mut count = |values, content| {
                seen.push((values, content));
                if seen.len() == last { Err(failure(STOP.to_owned())) } else { Ok(()) }
            };
            let diff =
                compare(conn, &mut Held { clock, count: Some(&mut count) }, &mut Narrow::by(None));
            (diff.map_err(|why| why.to_string()), seen)
        };
        let (whole, all) = compared(fork.conn(), 0);
        let whole = whole.unwrap();
        assert_eq!((whole.schema_removed.len(), whole.schema_added.len()), (2, 2));
        assert_eq!(all.len(), 6);
        for answer in [Authorization::Deny, Authorization::Ignore] {
            fork.conn_mut()
                .authorizer(Some(move |asked: AuthContext<'_>| match asked.action {
                    AuthAction::Read { table_name: "sqlite_master", column_name: "ROWID" } => {
                        answer
                    }
                    _ => Authorization::Allow,
                }))
                .unwrap();
            assert!(objects(fork.conn(), "main").is_err());
            assert_eq!(compared(fork.conn(), 0), (Ok(whole.clone()), all.clone()));
            for last in 1..=all.len() {
                let (stopped, seen) = compared(fork.conn(), last);
                assert!(stopped.unwrap_err().contains(STOP), "row {last}");
                assert_eq!(seen, all[..last]);
            }
            let up = Clock::started(Some(Duration::ZERO));
            let late = schemas(fork.conn(), &mut Held { clock: up, count: None });
            assert!(late.is_err_and(|why| why.to_string().contains("interrupted")));
            // Those of a preview are the same rows, and asked for in time too.
            let first = |clock: Clock| {
                let mut room = Room { clock, rows: 9, of_table: 9, bytes: 999, cut: false };
                first_of_schemas(fork.conn(), &matched(fork.conn()).unwrap(), &mut room)
            };
            let given = first(Clock::new()).unwrap();
            assert_eq!([given[0].len(), given[1].len()], [2, 2]);
            let text = |text: &str| Some(Value::Text(text.to_owned()));
            let (kind, name, table) = (text("table"), text("gone"), text("gone"));
            let sql = text("CREATE TABLE gone(x)");
            assert_eq!(given[0][0], PreviewSchemaRow { kind, name, table, sql });
            assert!(first(Clock::started(Some(Duration::ZERO))).is_err());
        }
    }

    /// The test moves the clock of the diff and waits for nothing. SQLite is
    /// not asked for the time here: each statement about these tables is over
    /// within the hundred instructions before it would be.
    #[test]
    #[cfg_attr(miri, ignore = "calls into SQLite, which Miri cannot run")]
    fn the_time_is_asked_between_two_rows_and_between_two_tables() {
        // Counts a diff whose time is up at row `last` of its answer.
        let up_at = |(first, second): &(Snapshot, Snapshot), last: usize| {
            let clock = Clock::started(Some(Duration::from_secs(3600)));
            let mut seen = Vec::new();
            let result = first.held_diff(
                second,
                &clock,
                Some(&mut |values, content| {
                    seen.push((values, content));
                    if seen.len() == last {
                        clock.set(Duration::ZERO);
                    }
                    Ok(())
                }),
            );
            let Err(Error::Sqlite(why)) = result else { panic!("row {last}: {result:?}") };
            (why, seen)
        };
        let both = one_of_each(Options::default());
        for last in 1..=COUNTED.len() {
            let (why, seen) = up_at(&both, last);
            assert_eq!(why.sqlite_error_code(), Some(ffi::ErrorCode::OperationInterrupted));
            assert_eq!(seen, COUNTED[..last]);
        }
        // SQLite does not ask while it compiles, so each query is asked for
        // before that, also one that has no row.
        let (up, fork) = (Clock::started(Some(Duration::ZERO)), both.1.fork().unwrap());
        let none = Query {
            rows: "SELECT 1 WHERE 0".to_owned(),
            order: "1".to_owned(),
            by_table: "",
            joined: None,
        };
        assert!(prepared(fork.conn(), &up, &none.rows).is_err());
        assert!(rows(fork.conn(), &none, 1, &mut Held { clock: up, count: None }, true).is_err());
        // A table that is refused tells whether anything of it was read
        // after the last row of the table before, which is of its last
        // query.
        let both = two(
            Options::default(),
            "CREATE TABLE t(v); INSERT INTO t VALUES (1);
             CREATE TABLE u(rowid, _rowid_, oid);",
            "UPDATE t SET v = 2",
        );
        let refused = both.0.diff(&both.1).unwrap_err();
        assert!(refused.to_string().contains("table u has a column for every name of its rowid"));
        let (why, seen) = up_at(&both, 1);
        assert_eq!(why.sqlite_error_code(), Some(ffi::ErrorCode::OperationInterrupted), "{why}");
        assert_eq!(seen, [(2, 0)]);
    }

    /// A query that is not compiled because the time is up is not one SQLite
    /// refuses: the call ends there, and no table is told as not compared.
    #[test]
    #[cfg_attr(miri, ignore = "calls into SQLite, which Miri cannot run")]
    fn a_table_that_was_not_reached_in_time_is_not_told_as_refused() {
        let fork = one_of_each(Options::default()).1.fork().unwrap();
        fork.conn()
            .execute_batch(&format!("ATTACH ':memory:' AS {SECOND}; CREATE TABLE {SECOND}.r(v)"))
            .unwrap();
        let listed = Listed { kind: "table".to_owned(), without_rowid: false };
        let of_r = asked(fork.conn(), "r", &listed, false).unwrap().unwrap();
        let up = Clock::started(Some(Duration::ZERO));
        for reading in [Reading::InOrder, Reading::All, Reading::First] {
            assert!(compiled(fork.conn(), &Clock::new(), &of_r, reading).unwrap().is_ok());
            let late = compiled(fork.conn(), &up, &of_r, reading).unwrap_err();
            assert_eq!(late.sqlite_error_code(), Some(ffi::ErrorCode::OperationInterrupted));
        }
        // And each table is a place to stop at.
        let schemas = matched(fork.conn()).unwrap();
        let clock = Clock::new();
        let mut seen = 0;
        let stopped = each_table(fork.conn(), &clock, &schemas, |_| {
            seen += 1;
            clock.set(Duration::ZERO);
            Ok(())
        });
        assert!(stopped.is_err() && seen == 1, "{seen}");
    }

    /// SQLite calls a lack of memory what is one, and what is a limit on the
    /// instructions of a statement. Only the second is a refusal.
    #[test]
    #[cfg_attr(miri, ignore = "calls into SQLite, which Miri cannot run")]
    fn what_ends_a_call_is_not_taken_for_a_refusal() {
        let fork = Db::new(Options::default()).unwrap().fork().unwrap();
        let conn = fork.conn();
        let is_refused = |code| {
            let why = rusqlite::Error::SqliteFailure(ffi::Error::new(code), None);
            let refused = refused(conn, &why).unwrap();
            assert_eq!(taken(conn, Err(why)).is_ok_and(|stmt| stmt.is_none()), refused);
            refused
        };
        for code in [ffi::SQLITE_ERROR, ffi::SQLITE_AUTH, ffi::SQLITE_TOOBIG] {
            assert!(is_refused(code), "{code}");
        }
        for code in [
            ffi::SQLITE_INTERRUPT,
            ffi::SQLITE_NOMEM,
            ffi::SQLITE_FULL,
            ffi::SQLITE_CORRUPT,
            ffi::SQLITE_IOERR,
        ] {
            assert!(!is_refused(code), "{code}");
        }
        assert_eq!(conn.limit(Limit::SQLITE_LIMIT_VDBE_OP).unwrap(), MOST_INSTRUCTIONS);
        conn.set_limit(Limit::SQLITE_LIMIT_VDBE_OP, MOST_INSTRUCTIONS - 1).unwrap();
        assert!(is_refused(ffi::SQLITE_NOMEM) && !is_refused(ffi::SQLITE_INTERRUPT));
    }

    /// Runs `call` again and again with one statement of it stopped: in each
    /// run at the next place where SQLite asks its progress handler, and
    /// never again in that run. What went on another way would then be an
    /// answer. Gives how many places there were.
    fn stopped_everywhere<T>(
        conn: &mut Connection,
        call: impl Fn(&Connection) -> rusqlite::Result<T>,
    ) -> usize {
        for place in 0..usize::MAX {
            let (mut asked, stopped) = (0..usize::MAX, Arc::new(AtomicBool::new(false)));
            let stops = Arc::clone(&stopped);
            let handler = move || {
                let stop = asked.next() == Some(place);
                stops.fetch_or(stop, Ordering::Relaxed);
                stop
            };
            conn.progress_handler(1, Some(handler)).unwrap();
            let code = call(conn).err().map(|why| code_of(&why));
            if !stopped.load(Ordering::Relaxed) {
                assert_eq!(code, None, "nothing was stopped");
                return place;
            }
            let expected = Some(Some(ffi::ErrorCode::OperationInterrupted));
            assert_eq!(code, expected, "stopped at place {place}");
        }
        unreachable!()
    }

    #[test]
    #[cfg_attr(miri, ignore = "calls into SQLite, which Miri cannot run")]
    fn a_statement_that_was_stopped_ends_the_call_wherever_it_was() {
        let mut fork = Db::new(Options::default()).unwrap().fork().unwrap();
        fork.conn()
            .execute_batch(&format!(
                "ATTACH ':memory:' AS {SECOND};
                 CREATE TABLE k(a, b, PRIMARY KEY (a, b DESC)) WITHOUT ROWID;
                 CREATE TABLE of_5(a, b, c, d, e, PRIMARY KEY (a, b, c, d, e)) WITHOUT ROWID;
                 CREATE TABLE r(v); INSERT INTO r VALUES (1), (2);
                 CREATE TABLE {SECOND}.k(a, b, PRIMARY KEY (a, b DESC)) WITHOUT ROWID;
                 CREATE TABLE {SECOND}.of_5(a, b, c, d, e, PRIMARY KEY (a, b, c, d, e)) \
                     WITHOUT ROWID;
                 CREATE TABLE {SECOND}.r(v); INSERT INTO {SECOND}.r VALUES (1), ('two');"
            ))
            .unwrap();
        let conn = fork.conn_mut();
        // For a key of five columns SQLite asks while it compiles, too.
        // With a count, a diff asks for the plan of each query.
        let whole = |conn: &Connection| {
            let mut count = |_, _| Ok(());
            compare(
                conn,
                &mut Held { clock: Clock::new(), count: Some(&mut count) },
                &mut Narrow::by(None),
            )
        };
        let limits = PreviewLimits::default();
        let places = [
            stopped_everywhere(conn, whole),
            stopped_everywhere(conn, |conn| summarize(conn, &Clock::new())),
            stopped_everywhere(conn, |conn| preview(conn, &Clock::new(), &limits)),
            stopped_everywhere(conn, |conn| cover(conn, &Clock::new(), true)),
        ];
        assert!(places.iter().all(|places| *places > 50), "{places:?}");
    }

    /// A module may fail to open its table for a reason of its own, and it
    /// is then not known what its tables are. That it was stopped is no such
    /// reason.
    #[test]
    #[cfg_attr(miri, ignore = "calls into SQLite, which Miri cannot run")]
    fn a_module_that_was_stopped_is_not_taken_for_one_that_does_not_open_its_table() {
        // On another connection than made it, so that it is not open yet.
        let made = two(Options::default(), "CREATE VIRTUAL TABLE v USING fts5(x)", "").0;
        let mut fork = made.fork().unwrap();
        let classes = |conn: &Connection| {
            let listed = |kind: &str| Listed { kind: kind.to_owned(), without_rowid: false };
            let tables = [("v", "virtual"), ("v_other", "table")];
            let tables = tables.map(|(name, kind)| (name.to_owned(), listed(kind)));
            classed(conn, &Clock::new(), "main", BTreeMap::from(tables))
        };
        assert!(stopped_everywhere(fork.conn_mut(), classes) > 0);
        assert_eq!(classes(fork.conn()).unwrap()["v_other"].class, TableClass::Application);
    }

    /// The time is up at the first instruction SQLite runs, which goes on
    /// all the same: so what stops is the look at the clock between two rows.
    #[test]
    #[cfg_attr(miri, ignore = "calls into SQLite, which Miri cannot run")]
    fn a_preview_asks_for_the_time_between_two_rows() {
        let mut fork = one_of_each(Options::default()).1.fork().unwrap();
        fork.conn()
            .execute_batch(&format!("ATTACH ':memory:' AS {SECOND}; CREATE TABLE {SECOND}.r(v)"))
            .unwrap();
        let listed = Listed { kind: "table".to_owned(), without_rowid: false };
        let of_r = asked(fork.conn(), "r", &listed, true).unwrap().unwrap();
        let clock = Clock::new();
        assert!(sought(fork.conn(), &clock, &of_r, 9).unwrap()[0] > 0);
        let up = clock.clone();
        let handler = move || {
            up.set(Duration::ZERO);
            false
        };
        fork.conn_mut().progress_handler(1, Some(handler)).unwrap();
        assert!(sought(fork.conn(), &clock, &of_r, 9).is_err());
        let clock = Clock::new();
        let query = fork.conn().prepare("SELECT 1").unwrap();
        let mut room = Room { clock: clock.clone(), rows: 9, of_table: 9, bytes: 99, cut: false };
        clock.set(Duration::ZERO);
        assert!(first_rows(Some(query), 9, 1, &mut room).is_err());
    }

    /// What a sort does to the memory of a diff is not seen in its answer,
    /// but in when the rows are counted: before it, in the order SQLite has
    /// them in.
    #[test]
    #[cfg_attr(miri, ignore = "calls into SQLite, which Miri cannot run")]
    fn an_answer_sqlite_has_to_sort_is_counted_before_the_sort() {
        let both = two(
            Options::default(),
            "CREATE TABLE m(k INT, l INT, v, PRIMARY KEY (k DESC, l)) WITHOUT ROWID;
             INSERT INTO m VALUES (1, 1, ''), (1, 2, ''), (2, 1, ''), (3, 1, '');",
            "DELETE FROM m WHERE k = 3;
             UPDATE m SET v = 'u' || k || l;
             INSERT INTO m VALUES (4, 1, 'four'), (4, 2, 'for 2'), (5, 1, '5');",
        );
        let counts = [(2, 0), (5, 1), (5, 4), (5, 5), (5, 3), (5, 3), (5, 3)];
        let (whole, seen) = counted(&both, 0, || unreachable!());
        assert_eq!(seen, counts);
        let whole = whole.unwrap();
        assert_eq!(whole, both.0.diff(&both.1).unwrap());
        let keys = |rows: &[DiffRow]| rows.iter().map(|row| row.key.clone()).collect::<Vec<_>>();
        let key = |k: i64, l: i64| vec![Value::Integer(k), Value::Integer(l)];
        assert_eq!(keys(&whole.tables[0].inserted), [key(4, 1), key(4, 2), key(5, 1)]);
        assert_eq!(keys(&whole.tables[0].updated), [key(1, 1), key(1, 2), key(2, 1)]);
        for last in 1..=counts.len() {
            let (stopped, seen) = counted(&both, last, || Err(failure(STOP.to_owned())));
            assert!(stopped.is_err_and(|why| why.to_string().contains(STOP)), "row {last}");
            assert_eq!(seen, counts[..last]);
        }
    }

    /// The question for the plan of a query is longer than the query, and so
    /// is the query in the place of a join. With `on_connect` allowing no
    /// statement longer than the join, both are refused. The join answers,
    /// and what is not known of it is taken for a sort.
    #[test]
    #[cfg_attr(miri, ignore = "calls into SQLite, which Miri cannot run")]
    fn a_query_whose_plan_cannot_be_asked_for_is_run_and_counted_before_the_sort() {
        let of_m = Shape {
            key: vec!["k".to_owned(), "l".to_owned()],
            collations: vec![Some("BINARY".to_owned()); 2],
            columns: vec!["k".to_owned(), "l".to_owned(), "v".to_owned()],
            without_rowid: true,
        };
        let longest = Queries::new("m", &of_m).updated().in_order().len();
        // The connection that makes the tables has the limit too, and is
        // given their rows in short statements.
        let both = |longest: Option<i32>| {
            let on_connect: ConnectHook = Arc::new(move |conn| {
                if let Some(longest) = longest {
                    conn.set_limit(Limit::SQLITE_LIMIT_SQL_LENGTH, longest)?;
                }
                Ok(())
            });
            two(
                Options { on_connect: Some(on_connect), ..Options::default() },
                "CREATE TABLE m(k INT, l INT, v, PRIMARY KEY (k DESC, l)) WITHOUT ROWID;
                 INSERT INTO m VALUES (1, 1, ''), (1, 2, ''), (2, 1, '');",
                "UPDATE m SET v = substr('uuuu', 1, k + l);",
            )
        };
        let whole = both(None);
        let whole = whole.0.diff(&whole.1).unwrap();
        assert_eq!(whole.tables[0].updated.len(), 3);
        // As the rows are in the table, and not as they are in the answer.
        let counts = [(5, 3), (5, 2), (5, 3)];
        let longest = i32::try_from(longest).unwrap();
        for limit in [None, Some(longest)] {
            let (diff, seen) = counted(&both(limit), 0, || unreachable!());
            assert_eq!((diff.unwrap(), seen), (whole.clone(), counts.to_vec()), "{limit:?}");
        }
        let short = both(Some(longest - 1));
        let refused = short.0.diff(&short.1).unwrap_err().to_string();
        assert!(refused.contains("statement too long"), "{refused}");
    }

    /// By the statistics in a snapshot SQLite can prefer another index to
    /// the key of a table that is new, and sort what it read by it. Plain SQL
    /// gets it there: an index that was analyzed when the table was small is
    /// taken for a small one.
    ///
    /// The first row of each answer here cannot be copied, being text that
    /// is not UTF-8. So a diff that counts as it copies counts one row, and
    /// one that counts before a sort counts them all.
    #[test]
    #[cfg_attr(miri, ignore = "calls into SQLite, which Miri cannot run")]
    fn an_answer_sqlite_sorts_for_its_statistics_is_counted_before_the_sort() {
        const ONE: &str = "INSERT INTO a VALUES (1, CAST(x'ff' AS TEXT));";
        const MORE: &str = "INSERT INTO a VALUES (2, 'two'), (3, 'three'), (4, 'four');";
        let of_key = "CREATE TABLE a(k INTEGER PRIMARY KEY, v) WITHOUT ROWID;";
        let of_rowid = "CREATE TABLE a(k, v);";
        for (table, filled, counted_first) in [
            (of_key, format!("{ONE} {MORE} ANALYZE;"), false),
            (of_rowid, format!("{ONE} {MORE} ANALYZE;"), false),
            // The key is analyzed again after the table has grown, and the
            // index is not.
            (
                of_key,
                format!(
                    "CREATE INDEX i ON a(v); {ONE} ANALYZE; {MORE} ANALYZE sqlite_autoindex_a_1;"
                ),
                true,
            ),
            // An index was made after the other was analyzed.
            (
                of_rowid,
                format!("CREATE INDEX i ON a(v); {ONE} ANALYZE; CREATE INDEX j ON a(k); {MORE}"),
                true,
            ),
            // A word a person can write there: the rows of the index are in
            // no order to go by.
            (
                of_key,
                format!("{ONE} {MORE} ANALYZE; UPDATE sqlite_stat1 SET stat = '4 1 unordered';"),
                true,
            ),
        ] {
            let both = two(Options::default(), "", &format!("{table} {filled}"));
            let (failed, seen) = counted(&both, 0, || unreachable!());
            assert!(failed.unwrap_err().to_string().contains("utf-8"));
            // A row of the table has three values here. Those of the schema
            // and of the statistics have four.
            let of_table = seen.iter().filter(|(values, _)| *values == 3).count();
            assert_eq!(of_table, if counted_first { 4 } else { 1 }, "{table} {filled}");
        }
    }

    /// Rows that are only counted are not sorted, so that a summary holds
    /// none of them, also where a diff has them sorted. Nor are those of a
    /// preview, which would have to wait for all of them.
    #[test]
    #[cfg_attr(miri, ignore = "calls into SQLite, which Miri cannot run")]
    fn rows_that_are_only_counted_are_not_sorted() {
        let sorted = |table: &str, unchanged: bool, reading: Reading| {
            let fork = Db::new(Options::default()).unwrap().fork().unwrap();
            fork.conn().execute_batch(&format!("ATTACH ':memory:' AS {SECOND}")).unwrap();
            for of in ["main", SECOND] {
                let filled = table.replace("{of}", of);
                fork.conn().execute_batch(&filled).unwrap();
            }
            let without_rowid = table.contains("WITHOUT ROWID");
            let listed = Listed { kind: "table".to_owned(), without_rowid };
            let of_t = asked(fork.conn(), "t", &listed, unchanged).unwrap().unwrap();
            let queries = compiled(fork.conn(), &Clock::new(), &of_t, reading).unwrap();
            let mut held = Held { clock: Clock::new(), count: None };
            queries.unwrap().into_iter().flatten().any(|mut query| {
                passed(&mut query, &mut held).unwrap();
                query.get_status(StatementStatus::Sort) > 0
            })
        };
        let of_key = "CREATE TABLE {of}.t(k INTEGER PRIMARY KEY, v) WITHOUT ROWID;";
        let both_ways = "CREATE TABLE {of}.t(k, l, v, PRIMARY KEY (k DESC, l)) WITHOUT ROWID;
                         INSERT INTO {of}.t VALUES (1, 1, 1), (1, 2, 2);";
        let an_index = format!(
            "{of_key} CREATE INDEX {{of}}.i ON t(v); INSERT INTO {{of}}.t VALUES (1, 1);
             ANALYZE {{of}}; INSERT INTO {{of}}.t VALUES (2, 2), (3, 3), (4, 4);
             ANALYZE {{of}}.sqlite_autoindex_t_1;"
        );
        // Here the rows with one `a` are sorted by the rest of the key. With
        // no order SQLite would leave the table for the index, which is
        // shorter: it is without the column that no diff reads.
        let shorter = "CREATE TABLE {of}.t(a, b, g AS (hex(a) || hex(zeroblob(40))) STORED,
                                            PRIMARY KEY (a, b DESC)) WITHOUT ROWID;
                       CREATE INDEX {of}.i ON t(b);
                       INSERT INTO {of}.t VALUES (1, 1), (1, 2);";
        for (table, unchanged) in [
            (both_ways, false),
            (both_ways, true),
            (&an_index, false),
            (shorter, false),
            (shorter, true),
        ] {
            assert!(sorted(table, unchanged, Reading::InOrder), "{table}");
            for reading in [Reading::All, Reading::First] {
                assert!(!sorted(table, unchanged, reading), "{table}, {reading:?}");
            }
        }
    }

    /// What SQLite counted while it ran a statement to its end.
    struct Work {
        sorts: bool,
        /// Whether it made an index for the statement.
        indexed: bool,
        /// The rows it read in going through a whole table.
        scanned: i32,
        instructions: i32,
    }

    fn work(conn: &Connection, sql: &str) -> Work {
        let mut stmt = conn.prepare(sql).unwrap();
        let mut rows = stmt.query([]).unwrap();
        while rows.next().unwrap().is_some() {}
        drop(rows);
        Work {
            sorts: stmt.get_status(StatementStatus::Sort) > 0,
            indexed: stmt.get_status(StatementStatus::AutoIndex) > 0,
            scanned: stmt.get_status(StatementStatus::FullscanStep),
            instructions: stmt.get_status(StatementStatus::VmStep),
        }
    }

    /// Whatever the statistics of the two tables say, a query reads one of
    /// them once and looks its rows up in the other. SQLite counts the rows
    /// and the instructions, and a table read for each row of the other
    /// would be forty times as many.
    ///
    /// What [`holds_no_rows`] reads in a plan is held to what SQLite did: it
    /// counts the sorts of a statement. A version that words its plans
    /// another way fails here, whether it then sorts more or less, and so
    /// does one that words the plan of the join another way.
    #[test]
    #[cfg_attr(miri, ignore = "calls into SQLite, which Miri cannot run")]
    fn no_statistics_make_a_query_read_a_table_twice_or_hold_rows_unsaid() {
        // Whether SQLite has to sort the answer whatever it knows of the
        // rows: it reads a table forwards or backwards, and is in the order
        // of a key of two directions neither way.
        let tables = [
            ("t(k INTEGER PRIMARY KEY, v)", false),
            ("t(k TEXT PRIMARY KEY, v)", false),
            ("t(k TEXT PRIMARY KEY, v) WITHOUT ROWID", false),
            ("t(k TEXT PRIMARY KEY DESC, v) WITHOUT ROWID", false),
            ("t(k, v, l DEFAULT 7, PRIMARY KEY (l, k)) WITHOUT ROWID", false),
            ("t(k, v, l DEFAULT 7, PRIMARY KEY (k DESC, l DESC)) WITHOUT ROWID", false),
            ("t(k COLLATE NOCASE, v, PRIMARY KEY (k COLLATE BINARY)) WITHOUT ROWID", false),
            // SQLite plans the lookup of a key of more than three columns
            // another way.
            (
                "t(k, v, l DEFAULT 7, m DEFAULT 7, \"n=? AND\" DEFAULT 7, \
                 PRIMARY KEY (l, m, \"n=? AND\", k)) WITHOUT ROWID",
                false,
            ),
            ("t(k, v, l DEFAULT 7, PRIMARY KEY (k DESC, l)) WITHOUT ROWID", true),
            ("t(k, v, l DEFAULT 7, PRIMARY KEY (l, k DESC)) WITHOUT ROWID", true),
        ];
        // What a snapshot says of the table and its key, and of its index
        // `i`: at first the same, as when all of it was analyzed at once.
        let said = &[
            None,
            Some(("0 0 0 0 0", "0 0 0 0 0")),
            Some(("1 1 1 1 1", "1 1 1 1 1")),
            Some(("1000000 1 1 1 1", "1000000 1 1 1 1")),
            Some(("1000000 1000000 1 1 1", "1 1 1 1 1")),
            Some(("1 1 1 1 1 sz=10000", "0 0 0 0 0")),
            Some(("1 1 1 1 1", "1000000 1 1 1 1")),
            Some(("1000 1 1 1 1 unordered", "1000 1 1 1 1")),
        ];
        // The statements SQLite sorts and those it does not, of the tables
        // with a rowid and of the others. The joins that are run and those
        // that are not.
        let (mut sorted, mut straight, mut joins) = ([0; 2], [0; 2], [0; 2]);
        for (table, two_ways) in tables {
            let mut plain = Vec::new();
            for (first, second) in said.iter().flat_map(|a| said.iter().map(move |b| (a, b))) {
                let fork = Db::new(Options::default()).unwrap().fork().unwrap();
                let conn = fork.conn();
                conn.execute_batch(&format!("ATTACH ':memory:' AS {SECOND}")).unwrap();
                let without_rowid = table.ends_with("WITHOUT ROWID");
                // Of the longest key, a column that is the same in every
                // row: by an index of it a lookup would read them all.
                let indexed = if table.contains("PRIMARY KEY (l, m,") { "l" } else { "v" };
                // Forty rows each: one is deleted, one inserted, one updated.
                for (of, said, from, v) in [("main", first, 1, 0), (SECOND, second, 2, 7)] {
                    conn.execute_batch(&format!(
                        "CREATE TABLE {of}.{table};
                         CREATE INDEX {of}.i ON t({indexed});
                         WITH c(x) AS (SELECT {from} UNION ALL SELECT x + 1 FROM c LIMIT 40)
                         INSERT INTO {of}.t(k, v) SELECT x, iif(x = 5, {v}, 1) FROM c;"
                    ))
                    .unwrap();
                    let Some((of_table, of_index)) = said else { continue };
                    let name = if without_rowid { "'t'" } else { "NULL" };
                    conn.execute_batch(&format!(
                        "ANALYZE {of};
                         DELETE FROM {of}.sqlite_stat1;
                         INSERT INTO {of}.sqlite_stat1
                         VALUES ('t', {name}, '{of_table}'), ('t', 'i', '{of_index}');
                         INSERT INTO {of}.sqlite_stat1
                         SELECT 't', name, '{of_table}' FROM {of}.sqlite_schema
                         WHERE type = 'index' AND name <> 'i';
                         ANALYZE {of}.sqlite_schema;"
                    ))
                    .unwrap();
                }
                let listed = Listed { kind: "table".to_owned(), without_rowid };
                let queries = Queries::new("t", &shape(conn, "t", &listed).unwrap().unwrap());
                // What a preview goes through the two tables by gives no more
                // to do, and has nothing to sort in any table.
                let sides = queries.sides();
                let queries =
                    [queries.all(), queries.deleted(), queries.inserted(), queries.updated()];
                for (at, query) in queries.iter().enumerate() {
                    let (query, plan) = chosen(conn, &Clock::started(None), query, true).unwrap();
                    let sql = query.in_order();
                    let what = format!("{table}, {first:?} and {second:?}: {sql}");
                    let done = work(conn, &sql);
                    if first.is_none() && second.is_none() {
                        plain.push(done.instructions);
                        assert_eq!(done.sorts, two_ways, "{what}");
                        // The join is the faster of the two, and is what a
                        // table with no statistics gets.
                        assert_eq!(query.joined.is_some(), at == 3 && !two_ways, "{what}");
                    }
                    assert!(done.scanned <= 40, "{} rows, {what}", done.scanned);
                    let most = plain[at].checked_mul(3).unwrap();
                    assert!(done.instructions <= most, "{} of {most}, {what}", done.instructions);
                    assert!(!done.indexed, "{what}");
                    assert_eq!(holds_no_rows(&plan), !done.sorts, "{what}");
                    assert!(done.sorts || !two_ways, "{what}");
                    // Only a table that is given whole is read by another
                    // index, unless its key is said to be in no order.
                    let unordered = |said: &Option<(&str, &str)>| {
                        said.is_some_and(|(of_table, _)| of_table.ends_with("unordered"))
                    };
                    if at > 0 && !unordered(first) && !unordered(second) {
                        assert_eq!(done.sorts, two_ways, "{what}");
                    }
                    // The pass that counts before a sort does not sort.
                    assert!(!work(conn, &query.rows).sorts, "{what}");
                    let of = if done.sorts { &mut sorted } else { &mut straight };
                    of[usize::from(without_rowid)] += 1;
                    if at == 3 {
                        joins[usize::from(query.joined.is_some())] += 1;
                    }
                }
                for (at, sql) in (4..).zip(&sides) {
                    let done = work(conn, sql);
                    if first.is_none() && second.is_none() {
                        plain.push(done.instructions);
                    }
                    let what = format!("{table}, {first:?} and {second:?}: {sql}");
                    assert!(done.scanned <= 40 && !done.sorts && !done.indexed, "{what}");
                    // The rows of the other are looked up by its key alone.
                    assert!(
                        holds_no_rows(&plan(conn, &Clock::started(None), sql).unwrap()),
                        "{what}"
                    );
                    let most = plain[at].checked_mul(3).unwrap();
                    assert!(done.instructions <= most, "{} of {most}, {what}", done.instructions);
                }
            }
        }
        let of_each = sorted.iter().chain(&straight).chain(&joins);
        assert!(of_each.clone().all(|n| *n > 0), "{sorted:?} {straight:?} {joins:?}");
    }

    // Under Miri the lists of terms are short. This is safe code that
    // writes text, the lines that run are the same for 60 terms as for
    // 2000, and a term costs Miri tens of milliseconds: with the long
    // lists these tests were four fifths of `cargo xtask miri`.

    /// Every number of terms up to this one is joined, each in its turn.
    const EACH: usize = if cfg!(miri) { 17 } else { 130 };
    /// As many columns as SQLite gives a table. A chain of that many terms
    /// is as deep as it is long, and SQLite takes 1000.
    const WIDEST: usize = if cfg!(miri) { 60 } else { 2000 };
    /// How deep that many terms are, joined half with half.
    const LEVELS: usize = if cfg!(miri) { 6 } else { 11 };

    fn terms(n: usize) -> Vec<String> {
        (0..n).map(|i| format!("t{i}")).collect()
    }

    /// How deep the parentheses of `sql` go. They have to close.
    fn depth(sql: &str) -> usize {
        let (mut open, mut deepest) = (0_usize, 0_usize);
        for c in sql.chars() {
            match c {
                '(' => {
                    open = open.checked_add(1).unwrap();
                    deepest = deepest.max(open);
                }
                ')' => open = open.checked_sub(1).unwrap(),
                _ => {}
            }
        }
        assert_eq!(open, 0, "{sql}");
        deepest
    }

    #[test]
    fn terms_are_joined_half_with_half() {
        assert_eq!(balanced(&terms(0), "OR"), "");
        assert_eq!(balanced(&terms(1), "OR"), "t0");
        assert_eq!(balanced(&terms(2), "OR"), "(t0) OR (t1)");
        assert_eq!(balanced(&terms(3), "OR"), "(t0) OR ((t1) OR (t2))");
        assert_eq!(balanced(&terms(4), "OR"), "((t0) OR (t1)) OR ((t2) OR (t3))");
        assert_eq!(
            balanced(&terms(8), "AND"),
            "(((t0) AND (t1)) AND ((t2) AND (t3))) AND (((t4) AND (t5)) AND ((t6) AND (t7)))"
        );
    }

    #[test]
    fn the_terms_and_their_order_are_those_of_a_chain() {
        for n in (0..=EACH).chain([WIDEST - 1, WIDEST, 2 * WIDEST]) {
            for operator in ["AND", "OR"] {
                let joined = balanced(&terms(n), operator);
                let chain = terms(n).join(&format!(" {operator} "));
                assert_eq!(joined.replace(['(', ')'], ""), chain, "{n} terms");
            }
        }
    }

    #[test]
    fn the_depth_follows_the_logarithm_of_the_number_of_terms() {
        for n in 1..=EACH {
            // The power of two that `n` terms fill at most.
            let levels = usize::try_from(n.next_power_of_two().trailing_zeros()).unwrap();
            assert_eq!(depth(&balanced(&terms(n), "OR")), levels, "{n} terms");
        }
        // As many columns as SQLite gives a table, and twice that: 11 deep
        // and 12, where a chain is as deep as it is long.
        assert_eq!(depth(&balanced(&terms(WIDEST), "AND")), LEVELS);
        assert_eq!(depth(&balanced(&terms(2 * WIDEST), "OR")), LEVELS + 1);
    }

    #[test]
    fn a_term_with_an_operator_of_its_own_stays_one_term() {
        let terms = ["a OR b".to_owned(), "c OR d".to_owned(), "e".to_owned()];
        assert_eq!(balanced(&terms, "AND"), "(a OR b) AND ((c OR d) AND (e))");
    }

    #[test]
    fn the_conditions_of_a_table_are_its_chains_with_parentheses_added() {
        let narrow = Shape {
            key: vec!["rowid".to_owned()],
            collations: vec![None],
            columns: vec!["v".to_owned()],
            without_rowid: false,
        };
        let queries = Queries::new("t", &narrow);
        assert_eq!(queries.same_key, r#"a."rowid" = b."rowid""#);
        assert_eq!(
            queries.differs,
            r#"typeof(a."v") IS NOT typeof(b."v") OR a."v" IS NOT b."v" COLLATE BINARY"#
        );

        let two = Shape {
            key: vec!["k".to_owned(), "l".to_owned()],
            collations: vec![Some("NOCASE".to_owned()), None],
            columns: vec!["k".to_owned(), "l".to_owned()],
            without_rowid: true,
        };
        let queries = Queries::new("t", &two);
        assert_eq!(queries.same_key, r#"(a."k" = b."k" COLLATE "NOCASE") AND (a."l" = b."l")"#);
        assert_eq!(
            queries.differs,
            concat!(
                r#"(typeof(a."k") IS NOT typeof(b."k") OR a."k" IS NOT b."k" COLLATE BINARY)"#,
                " OR ",
                r#"(typeof(a."l") IS NOT typeof(b."l") OR a."l" IS NOT b."l" COLLATE BINARY)"#
            )
        );
        // What is listed and ordered by is not a condition: it stays a list.
        assert_eq!(queries.order_of_b, r#"b."k" COLLATE "NOCASE", b."l""#);

        // As wide as SQLite makes a table, with every column in the key.
        let names: Vec<String> = (0..WIDEST).map(|i| format!("c{i}")).collect();
        let wide = Shape {
            key: names.clone(),
            collations: vec![None; names.len()],
            columns: names,
            without_rowid: true,
        };
        let queries = Queries::new("w", &wide);
        // The levels of the halves, and one for the call of `typeof`.
        assert_eq!((depth(&queries.same_key), depth(&queries.differs)), (LEVELS, LEVELS + 1));
    }
}
