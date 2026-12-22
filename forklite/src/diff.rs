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
    /// For each column of the key, the collation the table tells its rows
    /// apart by, where it has one of its own: a primary key names it, and a
    /// rowid has none.
    collations: Vec<Option<String>>,
    /// See [`TableDiff::columns`].
    columns: Vec<String>,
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
    Ok(Some(Shape { key, collations, columns }))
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
        }
    }

    /// Every row of the second snapshot.
    fn all(&self) -> String {
        format!("SELECT {} FROM {} ORDER BY {}", self.row_of_b, self.second, self.order_of_b)
    }

    fn deleted(&self) -> String {
        format!(
            "SELECT {key} FROM {first} \
             WHERE NOT EXISTS (SELECT 1 FROM {second} WHERE {same}) ORDER BY {order}",
            key = self.key_of_a,
            first = self.first,
            second = self.second,
            same = self.same_key,
            order = self.order_of_a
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
            key = self.order_of_b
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
            key = self.order_of_b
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

#[cfg(test)]
mod tests {
    use super::*;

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
        let wide =
            Shape { key: names.clone(), collations: vec![None; names.len()], columns: names };
        let queries = Queries::new("w", &wide);
        // The levels of the halves, and one for the call of `typeof`.
        assert_eq!((depth(&queries.same_key), depth(&queries.differs)), (LEVELS, LEVELS + 1));
    }
}
