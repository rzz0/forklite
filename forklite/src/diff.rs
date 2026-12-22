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
//! Not part of the stable API.

use std::collections::BTreeSet;

use rusqlite::types::Value;
use rusqlite::{Connection, ffi};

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

fn schema(conn: &Connection, of: &str) -> rusqlite::Result<Vec<SchemaRow>> {
    let mut stmt = conn.prepare(&format!(
        "SELECT type, name, tbl_name, sql FROM {of}.sqlite_schema ORDER BY type, name"
    ))?;
    stmt.query_map([], |row| {
        Ok(SchemaRow { kind: row.get(0)?, name: row.get(1)?, table: row.get(2)?, sql: row.get(3)? })
    })?
    .collect()
}

/// How the rows of one table are told apart and read.
struct Shape {
    /// See [`TableDiff::key`].
    key: Vec<String>,
    /// See [`TableDiff::columns`].
    columns: Vec<String>,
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
    let mut stmt =
        conn.prepare("SELECT name, pk FROM pragma_table_info(?1, ?2) ORDER BY pk, cid")?;
    let listed: Vec<(String, i64)> = stmt
        .query_map([name, SECOND], |row| Ok((row.get(0)?, row.get(1)?)))?
        .collect::<rusqlite::Result<_>>()?;
    let key = if without_rowid {
        listed.iter().filter(|(_, pk)| *pk > 0).map(|(column, _)| column.clone()).collect()
    } else {
        let free = ROWID_NAMES
            .iter()
            .find(|rowid| !listed.iter().any(|(column, _)| column.eq_ignore_ascii_case(rowid)));
        match free {
            Some(rowid) => vec![(*rowid).to_owned()],
            None => {
                return Err(failure(format!(
                    "table {name} has a column for every name of its rowid, \
                     so its rows cannot be told apart"
                )));
            }
        }
    };
    let mut stmt = conn.prepare("SELECT name FROM pragma_table_info(?1, ?2) ORDER BY cid")?;
    let columns =
        stmt.query_map([name, SECOND], |row| row.get(0))?.collect::<rusqlite::Result<_>>()?;
    Ok(Some(Shape { key, columns }))
}

/// The rows `sql` answers: `keys` values of the key, then the columns.
fn rows(conn: &Connection, sql: &str, keys: usize) -> rusqlite::Result<Vec<DiffRow>> {
    let mut stmt = conn.prepare(sql)?;
    let width = stmt.column_count();
    let mut rows = stmt.query([])?;
    let mut out = Vec::new();
    while let Some(row) = rows.next()? {
        let mut all =
            (0..width).map(|i| row.get::<_, Value>(i)).collect::<rusqlite::Result<Vec<_>>>()?;
        let values = all.split_off(keys.min(all.len()));
        out.push(DiffRow { key: all, values });
    }
    Ok(out)
}

/// The pieces of SQL that compare one table, built from its shape.
struct Queries {
    /// `a` is the row of the first snapshot and `b` of the second.
    same_key: String,
    key_of_a: String,
    key_of_b: String,
    row_of_b: String,
    differs: String,
    first: String,
    second: String,
}

impl Queries {
    fn new(name: &str, shape: &Shape) -> Queries {
        let list = |alias: &str, columns: &[String]| {
            columns.iter().map(|c| format!("{alias}.{}", quoted(c))).collect::<Vec<_>>().join(", ")
        };
        let same_key = shape
            .key
            .iter()
            .map(|k| format!("a.{0} = b.{0}", quoted(k)))
            .collect::<Vec<_>>()
            .join(" AND ");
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
            .collect::<Vec<_>>()
            .join(" OR ");
        let key_of_b = list("b", &shape.key);
        Queries {
            same_key,
            key_of_a: list("a", &shape.key),
            row_of_b: format!("{key_of_b}, {}", list("b", &shape.columns)),
            key_of_b,
            differs,
            first: format!("main.{} AS a", quoted(name)),
            second: format!("{SECOND}.{} AS b", quoted(name)),
        }
    }

    /// Every row of the second snapshot.
    fn all(&self) -> String {
        format!("SELECT {} FROM {} ORDER BY {}", self.row_of_b, self.second, self.key_of_b)
    }

    fn deleted(&self) -> String {
        format!(
            "SELECT {key} FROM {first} \
             WHERE NOT EXISTS (SELECT 1 FROM {second} WHERE {same}) ORDER BY {key}",
            key = self.key_of_a,
            first = self.first,
            second = self.second,
            same = self.same_key
        )
    }

    fn inserted(&self) -> String {
        format!(
            "SELECT {row} FROM {second} \
             WHERE NOT EXISTS (SELECT 1 FROM {first} WHERE {same}) ORDER BY {key}",
            row = self.row_of_b,
            first = self.first,
            second = self.second,
            same = self.same_key,
            key = self.key_of_b
        )
    }

    fn updated(&self) -> String {
        format!(
            "SELECT {row} FROM {first} JOIN {second} ON {same} WHERE {differs} ORDER BY {key}",
            row = self.row_of_b,
            first = self.first,
            second = self.second,
            same = self.same_key,
            differs = self.differs,
            key = self.key_of_b
        )
    }
}

/// Compares the database `main` of `conn`, the first snapshot, with its
/// database [`SECOND`].
pub(crate) fn compare(conn: &Connection) -> rusqlite::Result<Diff> {
    let (before, after) = (schema(conn, "main")?, schema(conn, SECOND)?);
    let (was, is): (BTreeSet<&SchemaRow>, BTreeSet<&SchemaRow>) =
        (before.iter().collect(), after.iter().collect());
    let mut tables = Vec::new();
    for table in after.iter().filter(|row| row.kind == "table") {
        let Some(shape) = shape(conn, &table.name)? else { continue };
        let queries = Queries::new(&table.name, &shape);
        let keys = shape.key.len();
        // A table the first snapshot does not have, or has under another
        // statement, is new as a whole: its columns may not be those the
        // first has.
        let (deleted, inserted, updated) = if was.contains(table) {
            (
                rows(conn, &queries.deleted(), keys)?.into_iter().map(|row| row.key).collect(),
                rows(conn, &queries.inserted(), keys)?,
                rows(conn, &queries.updated(), keys)?,
            )
        } else {
            (Vec::new(), rows(conn, &queries.all(), keys)?, Vec::new())
        };
        if !(deleted.is_empty() && inserted.is_empty() && updated.is_empty()) {
            tables.push(TableDiff {
                name: table.name.clone(),
                key: shape.key,
                columns: shape.columns,
                deleted,
                inserted,
                updated,
            });
        }
    }
    tables.sort_by(|a, b| a.name.cmp(&b.name));
    Ok(Diff {
        schema_removed: before.iter().filter(|row| !is.contains(row)).cloned().collect(),
        schema_added: after.iter().filter(|row| !was.contains(row)).cloned().collect(),
        tables,
    })
}
