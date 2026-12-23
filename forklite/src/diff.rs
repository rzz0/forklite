//! What differs between two snapshots, as SQLite reads them.
//!
//! [`Snapshot::diff`](crate::Snapshot::diff) attaches both snapshots to one
//! connection that nothing else uses, and this module compares them there
//! in SQL: the rows of `sqlite_schema`, and each table row by row, by its
//! key. SQLite does the reading, so values that spill into overflow pages,
//! tables without a rowid, rows that moved from one page to another and the
//! default of a column added later are compared as any query would see
//! them, and the cost follows the size of the tables compared.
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
//! Not part of the stable API.

use std::collections::{BTreeMap, BTreeSet};

use rusqlite::types::{Value, ValueRef};
use rusqlite::{Connection, Row, Statement, ffi};

use crate::deadline::Clock;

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
            if let ValueRef::Text(bytes) | ValueRef::Blob(bytes) = row.get_ref(at)? {
                content = content.saturating_add(size(bytes));
            }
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
    u64::try_from(bytes.len()).unwrap_or(u64::MAX)
}

/// A row of `sqlite_schema` by what names it, and where it is there. The
/// statement, which can be of any length, is left where it is.
struct Object {
    /// The type, the name and the table, as in [`SchemaRow`].
    names: (String, String, String),
    rowid: i64,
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

/// Which objects both schemas have under one statement: their rowids in the
/// first and in the second. SQLite compares the statements, so one that is
/// in no answer is never copied out of it.
fn unchanged(
    conn: &Connection,
    before: &[Object],
    after: &[Object],
) -> rusqlite::Result<(BTreeSet<i64>, BTreeSet<i64>)> {
    let mut named: BTreeMap<_, Vec<i64>> = BTreeMap::new();
    for is in after {
        named.entry(&is.names).or_default().push(is.rowid);
    }
    let mut same = conn.prepare(&format!(
        "SELECT a.sql IS b.sql FROM main.sqlite_schema AS a, {SECOND}.sqlite_schema AS b \
         WHERE a.rowid = ?1 AND b.rowid = ?2"
    ))?;
    let (mut in_first, mut in_second) = (BTreeSet::new(), BTreeSet::new());
    for was in before {
        // One, but in a schema somebody wrote to by hand.
        for is in named.get(&was.names).into_iter().flatten() {
            if same.query_row([was.rowid, *is], |row| row.get(0))? {
                in_first.insert(was.rowid);
                in_second.insert(*is);
            }
        }
    }
    Ok((in_first, in_second))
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

/// What the two schemas say.
struct Schemas {
    /// See [`Diff::schema_removed`].
    removed: Vec<SchemaRow>,
    /// See [`Diff::schema_added`].
    added: Vec<SchemaRow>,
    /// The name of each table of the second snapshot, and whether the first
    /// has it under the same statement.
    tables: Vec<(String, bool)>,
}

/// Compares the two schemas.
fn schemas(conn: &Connection, held: &mut Held<'_>) -> rusqlite::Result<Schemas> {
    let by_rowid = objects(conn, "main").and_then(|before| {
        let after = objects(conn, SECOND)?;
        let (in_first, in_second) = unchanged(conn, &before, &after)?;
        Ok((before, after, in_first, in_second))
    });
    if let Ok((before, after, in_first, in_second)) = by_rowid {
        return Ok(Schemas {
            removed: changed(conn, "main", &before, &in_first, held)?,
            added: changed(conn, SECOND, &after, &in_second, held)?,
            tables: after
                .into_iter()
                .filter(|object| object.names.0 == "table")
                .map(|object| (object.names.1, in_second.contains(&object.rowid)))
                .collect(),
        });
    }
    // The caller's `on_connect` can leave an authorizer that lets a schema
    // be read but for its rowids, which no diff needs. The statements are
    // then copied to be compared.
    let (before, after) = (whole(conn, "main")?, whole(conn, SECOND)?);
    let (was, is): (BTreeSet<_>, BTreeSet<_>) = (before.iter().collect(), after.iter().collect());
    let mut only = |of: &[SchemaRow], other: &BTreeSet<&SchemaRow>| {
        let rows = of.iter().filter(|row| !other.contains(row));
        rows.map(|row| held.copied(row).map(|()| row.clone())).collect::<rusqlite::Result<_>>()
    };
    Ok(Schemas {
        removed: only(&before, &is)?,
        added: only(&after, &was)?,
        tables: after
            .iter()
            .filter(|row| row.kind == "table")
            .map(|row| (row.name.clone(), was.contains(row)))
            .collect(),
    })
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

/// The rows of one column of text that `sql` answers for table `name` of
/// the second snapshot.
fn names(conn: &Connection, sql: &str, name: &str) -> rusqlite::Result<Vec<String>> {
    conn.prepare(sql)?.query_map([name, SECOND], |row| row.get(0))?.collect()
}

/// The shape of table `name` of the second snapshot, or `None` for a
/// virtual table, which is read through a module the connection may not
/// have: what it stores is in its shadow tables, which are tables.
fn shape(conn: &Connection, name: &str) -> rusqlite::Result<Option<Shape>> {
    let (kind, without_rowid): (String, bool) = conn.query_row(
        "SELECT type, wr FROM pragma_table_list WHERE schema = ?1 AND name = ?2",
        [SECOND, name],
        |row| Ok((row.get(0)?, row.get(1)?)),
    )?;
    if kind == "virtual" {
        return Ok(None);
    }
    let (key, collations) = if without_rowid {
        // The table is the index of its primary key, and the index says how
        // it compares each column of the key. The column may be declared
        // with another collation, which is then not the one that decides
        // whether two rows are one.
        let mut stmt = conn.prepare(
            "SELECT x.name, x.coll FROM pragma_index_list(?1, ?2) AS l, \
             pragma_index_xinfo(l.name, ?2) AS x \
             WHERE l.origin = 'pk' AND x.key ORDER BY x.seqno",
        )?;
        let of_key: Vec<(String, Option<String>)> = stmt
            .query_map([name, SECOND], |row| Ok((row.get(0)?, row.get(1)?)))?
            .collect::<rusqlite::Result<_>>()?;
        if of_key.is_empty() {
            return Err(failure(format!(
                "table {name} has no rowid, and the index of its primary key was not found"
            )));
        }
        of_key.into_iter().unzip()
    } else {
        // Every column takes a name, the generated ones too, which
        // `pragma_table_info` does not list.
        let taken = names(conn, "SELECT name FROM pragma_table_xinfo(?1, ?2)", name)?;
        let free = ROWID_NAMES
            .iter()
            .find(|rowid| !taken.iter().any(|column| column.eq_ignore_ascii_case(rowid)));
        match free {
            Some(rowid) => (vec![(*rowid).to_owned()], vec![None]),
            None => {
                return Err(failure(format!(
                    "table {name} has a column for every name of its rowid, \
                     so its rows cannot be told apart"
                )));
            }
        }
    };
    // Without the generated columns: they are not stored, and cannot be
    // written.
    let columns = names(conn, "SELECT name FROM pragma_table_info(?1, ?2) ORDER BY cid", name)?;
    Ok(Some(Shape { key, collations, columns, without_rowid }))
}

/// A query for rows of the answer, and the order they are given in.
struct Query {
    rows: String,
    order: String,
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

impl Query {
    fn in_order(&self) -> String {
        format!("{} ORDER BY {}", self.rows, self.order)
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
fn plan(conn: &Connection, clock: &Clock, sql: &str) -> Vec<Vec<u8>> {
    prepared(conn, clock, &format!("EXPLAIN QUERY PLAN {sql}"))
        .and_then(|mut stmt| {
            // As bytes: an index is named there, and its name may be no text.
            stmt.query_map([], |step| Ok(step.get_ref("detail")?.as_bytes()?.to_vec()))?.collect()
        })
        .unwrap_or_default()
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
) -> (&'a Query, Vec<Vec<u8>>) {
    let of = |query: &Query| plan(conn, clock, &query.in_order());
    let Some(joined) = &query.joined else {
        return (query, if wanted { of(query) } else { Vec::new() });
    };
    let steps = of(query);
    // The other query is the deeper expression, and the caller's
    // `on_connect` can have set how deep one may be.
    if steps.iter().eq(joined.plan.iter().map(String::as_bytes))
        || prepared(conn, clock, &joined.otherwise.in_order()).is_err()
    {
        return (query, steps);
    }
    chosen(conn, clock, &joined.otherwise, wanted)
}

/// The rows `query` answers, in its order: `keys` values of the key, then
/// the columns.
fn rows(
    conn: &Connection,
    query: &Query,
    keys: usize,
    held: &mut Held<'_>,
) -> rusqlite::Result<Vec<DiffRow>> {
    let clock = held.clock.clone();
    let (query, plan) = chosen(conn, &clock, query, held.count.is_some());
    // A sort has read every row before it gives the first, and holds them
    // in memory. So the rows are counted without it first, and kept by
    // nobody. No statement writes here: the ones that come sorted are the
    // same, and are not counted twice.
    let mut counted = Held { clock: clock.clone(), count: None };
    let held = if held.count.is_some() && !holds_no_rows(&plan) {
        let mut stmt = prepared(conn, &clock, &query.rows)?;
        let mut rows = stmt.query([])?;
        while let Some(row) = rows.next()? {
            held.row(row)?;
        }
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
            joined: Some(Box::new(Joined {
                plan: ["SCAN b".to_owned(), self.looked_up.clone()],
                otherwise,
            })),
        }
    }
}

/// Compares the database `main` of `conn`, the first snapshot, with its
/// database [`SECOND`], as long as `held` lets it.
pub(crate) fn compare(conn: &Connection, held: &mut Held<'_>) -> rusqlite::Result<Diff> {
    let Schemas { removed, added, tables: names } = schemas(conn, held)?;
    let mut tables = Vec::new();
    for (name, unchanged) in names {
        // The statements about a small table are over before SQLite asks
        // the clock, and there can be any number of small tables.
        held.clock.check()?;
        let Some(shape) = shape(conn, &name)? else { continue };
        let (queries, keys) = (Queries::new(&name, &shape), shape.key.len());
        // A table the first snapshot does not have, or has under another
        // statement, is new as a whole: its columns may not be those the
        // first has.
        let (deleted, inserted, updated) = if unchanged {
            let deleted = rows(conn, &queries.deleted(), keys, held)?;
            (
                deleted.into_iter().map(|row| row.key).collect(),
                rows(conn, &queries.inserted(), keys, held)?,
                rows(conn, &queries.updated(), keys, held)?,
            )
        } else {
            (Vec::new(), rows(conn, &queries.all(), keys, held)?, Vec::new())
        };
        if !(deleted.is_empty() && inserted.is_empty() && updated.is_empty()) {
            tables.push(TableDiff {
                name,
                key: shape.key,
                columns: shape.columns,
                deleted,
                inserted,
                updated,
            });
        }
    }
    tables.sort_by(|a, b| a.name.cmp(&b.name));
    Ok(Diff { schema_removed: removed, schema_added: added, tables })
}

#[cfg(test)]
mod tests {
    use std::sync::Arc;
    use std::time::Duration;

    use rusqlite::StatementStatus;
    use rusqlite::hooks::{AuthAction, AuthContext, Authorization};
    use rusqlite::limits::Limit;

    use super::*;
    use crate::{ConnectHook, Db, Error, Options, Snapshot};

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
            let diff = compare(conn, &mut Held { clock, count: Some(&mut count) });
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
        let none =
            Query { rows: "SELECT 1 WHERE 0".to_owned(), order: "1".to_owned(), joined: None };
        assert!(prepared(fork.conn(), &up, &none.rows).is_err());
        assert!(rows(fork.conn(), &none, 1, &mut Held { clock: up, count: None }).is_err());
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
                let queries = Queries::new("t", &shape(conn, "t").unwrap().unwrap());
                let queries =
                    [queries.all(), queries.deleted(), queries.inserted(), queries.updated()];
                for (at, query) in queries.iter().enumerate() {
                    let (query, plan) = chosen(conn, &Clock::started(None), query, true);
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
