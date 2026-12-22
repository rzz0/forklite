//! `Snapshot::diff` on tables as wide as SQLite makes them.
//!
//! SQLite gives a table 2000 columns at most, and prepares no expression
//! deeper than 1000. The diff compares two rows with a term for each column
//! and finds a row with a term for each column of its key, and SQLite reads
//! a chain of terms as an expression as deep as the chain is long: a table
//! of 499 columns, or one whose key had 497, made every diff of its
//! database fail, also one in which that table had not changed.
//!
//! Each case here is a table of a width on one side of those numbers or far
//! past them, of one of three kinds: with a rowid, without one and with a
//! key of one column, without one and with every column in its key. The
//! table is left alone while another changes, and then has a row inserted,
//! one deleted and two changed in the last column, which is the last term
//! of the chain: one in value, one in type alone. What the diff has to say
//! is written out row by row, and the diff is also applied to a stock
//! SQLite database that ran the same statements as the first snapshot,
//! which must then hold what a stock database that ran those of the second
//! holds.
//!
//! The narrow tables are for what a wide one does not show: a row for each
//! column, which differs from another in that column alone, so that no part
//! of a condition can be wrong and go unseen.
//!
//! Two things a diff does not answer are held to how they fail: with an
//! error, and with nothing left broken. A row is given as its key and then
//! its columns, and SQLite gives a row 2000 values at most, so a table with
//! more than that to a row fails every diff that compares it. And a text
//! that is not UTF-8 fails a diff that has to give it, in a row or in a
//! key, because the values of the answer hold text as a `String`.

use forklite::rusqlite::types::Value;
use forklite::rusqlite::{self, Connection, params_from_iter};
use forklite::{Db, Diff, DiffRow, Error, Options, Snapshot, TableDiff};

/// What tells the rows of the wide table apart.
#[derive(Clone, Copy, Debug, PartialEq)]
enum Kind {
    /// The rowid.
    Rowid,
    /// The first column, in a table `WITHOUT ROWID`.
    OneKey,
    /// Every column, in a table `WITHOUT ROWID`.
    AllKey,
}

fn names(n: usize) -> Vec<String> {
    (0..n).map(|i| format!("c{i}")).collect()
}

fn create(kind: Kind, n: usize) -> String {
    let columns = names(n).join(", ");
    match kind {
        Kind::Rowid => format!("CREATE TABLE w({columns})"),
        Kind::OneKey => format!("CREATE TABLE w({columns}, PRIMARY KEY (c0)) WITHOUT ROWID"),
        Kind::AllKey => format!("CREATE TABLE w({columns}, PRIMARY KEY ({columns})) WITHOUT ROWID"),
    }
}

fn int(i: i64) -> Value {
    Value::Integer(i)
}

/// A row of `n` columns: `first` in the first, `last` in the last, and 7 in
/// every column between them.
fn row(n: usize, first: i64, last: Value) -> Vec<Value> {
    assert!(n >= 3);
    let mut row = vec![int(7); n];
    row[0] = int(first);
    row[n - 1] = last;
    row
}

fn insert(conn: &Connection, row: &[Value]) -> rusqlite::Result<()> {
    let marks = vec!["?"; row.len()].join(", ");
    conn.execute(&format!("INSERT INTO w VALUES ({marks})"), params_from_iter(row)).map(drop)
}

/// The four rows the wide table starts with. Under a key of one column each
/// has a first column of its own. Under a key of every column two of them
/// are apart by their first column alone and two by their last alone.
fn start(kind: Kind, n: usize) -> Vec<Vec<Value>> {
    let firsts = if kind == Kind::AllKey { [1, 1, 2, 2] } else { [1, 2, 3, 4] };
    let lasts = if kind == Kind::AllKey { [10, 20, 10, 20] } else { [10, 20, 30, 40] };
    firsts.into_iter().zip(lasts).map(|(first, last)| row(n, first, int(last))).collect()
}

/// The first snapshot: the wide table and a narrow one.
fn setup(conn: &Connection, kind: Kind, n: usize) -> rusqlite::Result<()> {
    conn.execute_batch(&create(kind, n))?;
    for row in start(kind, n) {
        insert(conn, &row)?;
    }
    conn.execute_batch("CREATE TABLE o(x); INSERT INTO o VALUES (1);")
}

/// The second snapshot: a row of the wide table is deleted, one changes in
/// its last column, one changes there in type alone, and one is inserted.
fn change(conn: &Connection, kind: Kind, n: usize) -> rusqlite::Result<()> {
    let last = n - 1;
    let sql = match kind {
        Kind::Rowid | Kind::OneKey => format!(
            "DELETE FROM w WHERE c0 = 1;
             UPDATE w SET c{last} = 21 WHERE c0 = 2;
             UPDATE w SET c{last} = 30.0 WHERE c0 = 3;"
        ),
        Kind::AllKey => format!(
            "DELETE FROM w WHERE c0 = 1 AND c{last} = 20;
             UPDATE w SET c{last} = 11 WHERE c0 = 2 AND c{last} = 10;
             UPDATE w SET c{last} = 20.0 WHERE c0 = 2 AND c{last} = 20;"
        ),
    };
    conn.execute_batch(&sql)?;
    insert(conn, &row(n, 5, int(50)))
}

/// What `change` did to the wide table, as the diff has to say it.
struct Expected {
    key: Vec<String>,
    deleted: Vec<Vec<Value>>,
    inserted: Vec<(Vec<Value>, Vec<Value>)>,
    updated: Vec<(Vec<Value>, Vec<Value>)>,
}

fn expected(kind: Kind, n: usize) -> Expected {
    let new = row(n, 5, int(50));
    match kind {
        // The rowids are 1 to 4 in the order of the rows, and the new row
        // takes 5.
        Kind::Rowid | Kind::OneKey => Expected {
            key: vec![if kind == Kind::Rowid { "rowid" } else { "c0" }.to_owned()],
            deleted: vec![vec![int(1)]],
            inserted: vec![(vec![int(5)], new)],
            updated: vec![
                (vec![int(2)], row(n, 2, int(21))),
                (vec![int(3)], row(n, 3, Value::Real(30.0))),
            ],
        },
        // A change in a column of the key makes another row: the old one is
        // gone and the new one is there. 20 and 20.0 are one key, so that
        // row has changed, and its key is given as it now is.
        Kind::AllKey => Expected {
            key: names(n),
            deleted: vec![row(n, 1, int(20)), row(n, 2, int(10))],
            inserted: vec![(row(n, 2, int(11)), row(n, 2, int(11))), (new.clone(), new)],
            updated: vec![(row(n, 2, Value::Real(20.0)), row(n, 2, Value::Real(20.0)))],
        },
    }
}

fn pairs(rows: &[DiffRow]) -> Vec<(Vec<Value>, Vec<Value>)> {
    rows.iter().map(|row| (row.key.clone(), row.values.clone())).collect()
}

/// The one table of `diff` that has rows to give. `of` says which case.
fn only_table<'a>(diff: &'a Diff, of: &str) -> &'a TableDiff {
    assert!(diff.schema_removed.is_empty() && diff.schema_added.is_empty(), "{of}");
    let tables: Vec<&str> = diff.tables.iter().map(|table| table.name.as_str()).collect();
    assert_eq!(tables.len(), 1, "{of}: the tables with a row that differs are {tables:?}");
    &diff.tables[0]
}

fn quoted(name: &str) -> String {
    format!("\"{}\"", name.replace('"', "\"\""))
}

fn list(names: &[String]) -> String {
    names.iter().map(|n| quoted(n)).collect::<Vec<_>>().join(", ")
}

fn marks(n: usize) -> String {
    vec!["?"; n].join(", ")
}

/// Makes `conn`, a stock database that holds what the first snapshot of
/// `diff` held, hold what the second held. The two have one schema here.
fn apply(conn: &Connection, diff: &Diff) {
    assert!(diff.schema_removed.is_empty() && diff.schema_added.is_empty());
    for table in &diff.tables {
        let name = quoted(&table.name);
        // The key as one row value, which SQLite compares column by column
        // as it compares each column, however many there are.
        let mut delete = conn
            .prepare(&format!(
                "DELETE FROM {name} WHERE ({}) = ({})",
                list(&table.key),
                marks(table.key.len())
            ))
            .unwrap();
        // A row that changed is taken out and put back as it now is.
        for key in table.deleted.iter().chain(table.updated.iter().map(|row| &row.key)) {
            assert_eq!(delete.execute(params_from_iter(key)).unwrap(), 1, "{name}");
        }
        // The key is named too when it is not one of the columns: a rowid.
        let own: Vec<String> =
            table.key.iter().filter(|k| !table.columns.contains(k)).cloned().collect();
        let mut insert = conn
            .prepare(&format!(
                "INSERT INTO {name}({}) VALUES ({})",
                list(&[own.clone(), table.columns.clone()].concat()),
                marks(own.len() + table.columns.len())
            ))
            .unwrap();
        for row in table.inserted.iter().chain(&table.updated) {
            let key = if own.is_empty() { &[][..] } else { &row.key[..] };
            insert.execute(params_from_iter(key.iter().chain(&row.values))).unwrap();
        }
    }
}

fn query(conn: &Connection, sql: &str) -> rusqlite::Result<Vec<Vec<Value>>> {
    let mut stmt = conn.prepare(sql)?;
    let width = stmt.column_count();
    let mut rows = stmt.query([])?;
    let mut out = Vec::new();
    while let Some(row) = rows.next()? {
        out.push((0..width).map(|i| row.get(i)).collect::<rusqlite::Result<_>>()?);
    }
    Ok(out)
}

/// The rows of the two tables, each with its type, the rowids with them
/// where the table has them.
fn held(conn: &Connection, kind: Kind, n: usize) -> rusqlite::Result<Vec<Vec<Value>>> {
    let wide = match kind {
        Kind::Rowid => "SELECT rowid, * FROM w ORDER BY rowid".to_owned(),
        Kind::OneKey => "SELECT * FROM w ORDER BY c0".to_owned(),
        Kind::AllKey => format!("SELECT * FROM w ORDER BY c0, c{}", n - 1),
    };
    let mut rows = query(conn, &wide)?;
    rows.extend(query(conn, "SELECT rowid, x FROM o ORDER BY rowid")?);
    Ok(rows)
}

/// A stock SQLite database that ran what the first snapshot ran, and with
/// `changed` what the second ran too.
fn twin(kind: Kind, n: usize, changed: bool) -> Connection {
    let conn = Connection::open_in_memory().unwrap();
    setup(&conn, kind, n).unwrap();
    if changed {
        change(&conn, kind, n).unwrap();
    }
    conn
}

/// A table of `n` columns, untouched and then changed.
fn wide(kind: Kind, n: usize) {
    let of = format!("{kind:?} of {n}");
    let db = Db::new(Options::default()).unwrap();
    let (_, first) = db.head().apply(|tx| setup(tx, kind, n)).unwrap();

    // Another table changes. Every table of the second snapshot is
    // compared, the wide one too, and it has no row to give.
    let (_, other) = first.apply(|tx| tx.execute_batch("INSERT INTO o VALUES (2)")).unwrap();
    let diff = first.diff(&other).unwrap_or_else(|e| panic!("{of}, untouched: {e}"));
    let table = only_table(&diff, &of);
    assert_eq!(table.name, "o", "{of}");
    assert_eq!(
        (&table.key[..], &table.columns[..]),
        (&["rowid".to_owned()][..], &["x".to_owned()][..])
    );
    assert_eq!(pairs(&table.inserted), [(vec![int(2)], vec![int(2)])], "{of}");
    assert!(table.deleted.is_empty() && table.updated.is_empty(), "{of}");

    // The wide table changes, and nothing else.
    let (_, second) = first.apply(|tx| change(tx, kind, n)).unwrap();
    let diff = first.diff(&second).unwrap_or_else(|e| panic!("{of}, changed: {e}"));
    let table = only_table(&diff, &of);
    let expected = expected(kind, n);
    assert_eq!(table.name, "w");
    assert_eq!(table.key, expected.key, "{of}");
    assert_eq!(table.columns, names(n), "{of}");
    assert!(table.deleted == expected.deleted, "{of}: the deleted keys");
    assert!(pairs(&table.inserted) == expected.inserted, "{of}: the inserted rows");
    assert!(pairs(&table.updated) == expected.updated, "{of}: the updated rows");

    // The snapshots hold what stock SQLite holds after the same statements,
    // and the diff takes a stock database from the first to the second.
    let (before, after) = (twin(kind, n, false), twin(kind, n, true));
    let stock = (held(&before, kind, n).unwrap(), held(&after, kind, n).unwrap());
    assert!(first.read(|c| held(c, kind, n)).unwrap() == stock.0, "{of}: the first");
    assert!(second.read(|c| held(c, kind, n)).unwrap() == stock.1, "{of}: the second");
    apply(&before, &diff);
    assert!(held(&before, kind, n).unwrap() == stock.1, "{of}: the diff applied");
    // And back.
    let back = second.diff(&first).unwrap_or_else(|e| panic!("{of}, back: {e}"));
    apply(&after, &back);
    assert!(held(&after, kind, n).unwrap() == stock.0, "{of}: the diff back applied");
}

#[test]
fn a_table_with_a_rowid_is_compared_at_any_width() {
    // 498 columns were the most a chain of their terms could have.
    for n in [498, 499, 1000, 1999] {
        wide(Kind::Rowid, n);
    }
}

#[test]
fn a_table_without_a_rowid_is_compared_at_any_width() {
    for n in [498, 499, 1999] {
        wide(Kind::OneKey, n);
    }
}

#[test]
fn a_table_whose_key_is_every_column_is_compared_at_any_width() {
    // 496 columns were the most a chain of the terms of a key could have.
    // With 1000, the key and the columns of a row are the 2000 values a
    // query of SQLite gives at most.
    for n in [496, 497, 1000] {
        wide(Kind::AllKey, n);
    }
}

#[test]
fn a_wide_table_that_is_new_is_given_whole() {
    for (kind, n) in [(Kind::Rowid, 1999), (Kind::OneKey, 1999), (Kind::AllKey, 1000)] {
        let of = format!("{kind:?} of {n}");
        let db = Db::new(Options::default()).unwrap();
        let (_, first) = db.head().apply(|tx| tx.execute_batch("CREATE TABLE z(x)")).unwrap();
        let (_, second) = first.apply(|tx| setup(tx, kind, n)).unwrap();
        let diff = first.diff(&second).unwrap_or_else(|e| panic!("{of}: {e}"));
        assert!(diff.schema_removed.is_empty());
        let added: Vec<&str> = diff.schema_added.iter().map(|row| row.name.as_str()).collect();
        // The key of a table without a rowid is an index SQLite does not
        // list.
        assert_eq!(added, ["o", "w"], "{of}");
        assert_eq!(diff.tables.len(), 2);
        let table = &diff.tables[1];
        assert_eq!((table.name.as_str(), &table.columns), ("w", &names(n)));
        assert!(table.deleted.is_empty() && table.updated.is_empty());
        let rows: Vec<Vec<Value>> = table.inserted.iter().map(|row| row.values.clone()).collect();
        assert!(rows == start(kind, n), "{of}: the rows of the new table");
        let keys: Vec<Vec<Value>> = table.inserted.iter().map(|row| row.key.clone()).collect();
        let expected: Vec<Vec<Value>> = match kind {
            Kind::Rowid => (1..=4).map(|rowid| vec![int(rowid)]).collect(),
            Kind::OneKey => (1..=4).map(|first| vec![int(first)]).collect(),
            Kind::AllKey => start(kind, n),
        };
        assert!(keys == expected, "{of}: the keys of the new table");
    }
}

/// The widths of the narrow tables: every one up to a few levels of halves,
/// and those around the next powers of two.
fn narrow_widths() -> impl Iterator<Item = usize> {
    (1..=33).chain([63, 64, 65, 100])
}

fn two(setup: &str, change: &str) -> (Snapshot, Snapshot) {
    let db = Db::new(Options::default()).unwrap();
    let (_, first) = db.head().apply(|tx| tx.execute_batch(setup)).unwrap();
    let (_, second) = first.apply(|tx| tx.execute_batch(change)).unwrap();
    (first, second)
}

/// `n` zeros, with `value` in the place of the one at `at`.
fn zeros_but(n: usize, at: usize, value: &str) -> String {
    (0..n).map(|i| if i == at { value } else { "0" }).collect::<Vec<_>>().join(", ")
}

#[test]
fn a_row_that_differs_in_one_column_differs_whichever_column_it_is() {
    for n in narrow_widths() {
        // A row for each column, and one more that stays as it is.
        let mut setup = format!("CREATE TABLE w({});", names(n).join(", "));
        for _ in 0..=n {
            setup.push_str(&format!("INSERT INTO w VALUES ({});", zeros_but(n, n, "0")));
        }
        // Row `i` changes in column `i` and in no other: in value where `i`
        // is even, and in type alone where it is odd.
        let now =
            |i: usize| if i.is_multiple_of(2) { (int(1), "1") } else { (Value::Real(0.0), "0.0") };
        let change: String = (0..n)
            .map(|i| format!("UPDATE w SET c{i} = {} WHERE rowid = {};", now(i).1, i + 1))
            .collect();
        let (first, second) = two(&setup, &change);
        let diff = first.diff(&second).unwrap();
        let table = only_table(&diff, &format!("{n} columns"));
        assert!(table.deleted.is_empty() && table.inserted.is_empty(), "{n} columns");
        let expected: Vec<(Vec<Value>, Vec<Value>)> = (0..n)
            .map(|i| {
                let mut values = vec![int(0); n];
                values[i] = now(i).0;
                (vec![int(i64::try_from(i).unwrap() + 1)], values)
            })
            .collect();
        assert_eq!(pairs(&table.updated), expected, "{n} columns");
    }
}

#[test]
fn two_keys_that_differ_in_one_column_are_two_rows_whichever_column_it_is() {
    for n in narrow_widths() {
        let columns = names(n).join(", ");
        // The first snapshot has the row of zeros. The second has a row for
        // each column in its place, with a one in that column alone.
        let setup = format!(
            "CREATE TABLE w({columns}, PRIMARY KEY ({columns})) WITHOUT ROWID;
             INSERT INTO w VALUES ({});",
            zeros_but(n, n, "0")
        );
        let mut change = "DELETE FROM w;".to_owned();
        for i in 0..n {
            change.push_str(&format!("INSERT INTO w VALUES ({});", zeros_but(n, i, "1")));
        }
        let (first, second) = two(&setup, &change);
        let diff = first.diff(&second).unwrap();
        let table = only_table(&diff, &format!("{n} columns"));
        assert_eq!(table.key, names(n), "{n} columns");
        assert_eq!(table.deleted, [vec![int(0); n]], "{n} columns");
        assert!(table.updated.is_empty(), "{n} columns: {:?}", table.updated);
        // In the order of their keys: the one in the last column first.
        let expected: Vec<(Vec<Value>, Vec<Value>)> = (0..n)
            .rev()
            .map(|i| {
                let mut values = vec![int(0); n];
                values[i] = int(1);
                (values.clone(), values)
            })
            .collect();
        assert_eq!(pairs(&table.inserted), expected, "{n} columns");

        // And the other way: every row is gone but one, which is new.
        let back = second.diff(&first).unwrap();
        let table = only_table(&back, &format!("{n} columns, back"));
        let gone: Vec<Vec<Value>> = expected.into_iter().map(|(key, _)| key).collect();
        assert_eq!(table.deleted, gone, "{n} columns");
        assert_eq!(pairs(&table.inserted), [(vec![int(0); n], vec![int(0); n])], "{n} columns");
        assert!(table.updated.is_empty(), "{n} columns: {:?}", table.updated);
    }
}

/// What SQLite or `rusqlite` said of a diff that failed.
fn refused(first: &Snapshot, second: &Snapshot, of: &str) -> rusqlite::Error {
    match first.diff(second) {
        Err(Error::Sqlite(why)) => why,
        Err(other) => panic!("{of}: failed with {other}"),
        Ok(diff) => panic!(
            "{of}: answered, with {:?}",
            diff.tables.iter().map(|table| &table.name).collect::<Vec<_>>()
        ),
    }
}

/// The first and the last column of each row of the wide table, which a
/// query can ask of a table of any width, and the rows of the narrow one.
fn ends(conn: &Connection, n: usize) -> rusqlite::Result<Vec<Vec<Value>>> {
    let last = n - 1;
    let mut rows = query(conn, &format!("SELECT c0, c{last} FROM w ORDER BY c0, c{last}"))?;
    rows.extend(query(conn, "SELECT rowid, x FROM o ORDER BY rowid")?);
    Ok(rows)
}

#[test]
fn a_table_with_more_values_to_a_row_than_sqlite_gives_is_refused() {
    // A row is given as its key and then its columns: 2001 values for a
    // rowid and 2000 columns, 2002 for 1001 columns that are all in the
    // key. SQLite answers no query with more than 2000.
    for (kind, n) in [(Kind::Rowid, 2000), (Kind::AllKey, 1001)] {
        let of = format!("{kind:?} of {n}");
        let db = Db::new(Options::default()).unwrap();
        let (_, empty) = db.head().apply(|tx| tx.execute_batch("CREATE TABLE z(x)")).unwrap();
        let (_, narrow) = empty.apply(|tx| tx.execute_batch("INSERT INTO z VALUES (1)")).unwrap();
        let (_, first) = narrow.apply(|tx| setup(tx, kind, n)).unwrap();
        let (_, other) = first.apply(|tx| tx.execute_batch("INSERT INTO o VALUES (2)")).unwrap();
        let (_, second) = first.apply(|tx| change(tx, kind, n)).unwrap();

        // Refused when the table changed, when another did, and when the
        // table is new, with what SQLite says of the query. And again: the
        // first failure left nothing that makes the second another one.
        for _ in 0..2 {
            for (what, a, b) in [
                ("the wide table changed", &first, &second),
                ("another table changed", &first, &other),
                ("the wide table is new", &narrow, &first),
            ] {
                let why = refused(a, b, &format!("{of}, {what}")).to_string();
                assert!(why.contains("too many columns in result set"), "{of}, {what}: {why}");
            }
        }

        // The snapshots read as before: they hold what stock SQLite holds
        // after the same statements.
        let (before, after) = (twin(kind, n, false), twin(kind, n, true));
        assert!(
            first.read(|c| ends(c, n)).unwrap() == ends(&before, n).unwrap(),
            "{of}: the first"
        );
        assert!(
            second.read(|c| ends(c, n)).unwrap() == ends(&after, n).unwrap(),
            "{of}: the second"
        );
        let sound: String =
            second.read(|c| c.query_row("PRAGMA integrity_check", [], |row| row.get(0))).unwrap();
        assert_eq!(sound, "ok", "{of}");
        // And are written to as before.
        let (_, third) = second.apply(|tx| tx.execute_batch("INSERT INTO o VALUES (3)")).unwrap();
        let rows: i64 =
            third.read(|c| c.query_row("SELECT count(*) FROM o", [], |row| row.get(0))).unwrap();
        assert_eq!(rows, 2, "{of}");

        // A diff that compares no such table answers: of two snapshots made
        // before the table was, and of two of which the second has not got
        // it, where the table is a row of the schema that is gone.
        let diff = empty.diff(&narrow).unwrap();
        let table = only_table(&diff, &of);
        assert_eq!(table.name, "z", "{of}");
        assert_eq!(pairs(&table.inserted), [(vec![int(1)], vec![int(1)])], "{of}");
        let gone = second.diff(&narrow).unwrap();
        let removed: Vec<&str> = gone.schema_removed.iter().map(|row| row.name.as_str()).collect();
        assert_eq!(removed, ["o", "w"], "{of}");
        assert!(gone.schema_added.is_empty() && gone.tables.is_empty(), "{of}");
    }
}

/// A table with a rowid and one without, each with a text of one byte that
/// is not UTF-8 in one row and a text that is in another. In the second
/// table the text is the key.
const NOT_UTF8: &str = "CREATE TABLE t(id INTEGER PRIMARY KEY, v TEXT, n INTEGER);
     INSERT INTO t VALUES (1, CAST(x'80' AS TEXT), 0), (2, 'fine', 0);
     CREATE TABLE k(v TEXT PRIMARY KEY, n INTEGER) WITHOUT ROWID;
     INSERT INTO k VALUES (CAST(x'80' AS TEXT), 0), ('fine', 0);";

#[test]
fn text_that_is_not_utf8_is_refused_where_the_diff_has_to_give_it() {
    for (what, change) in [
        ("a row with such a text changed in another column", "UPDATE t SET n = 1 WHERE id = 1"),
        ("a row with such a text is inserted", "INSERT INTO t VALUES (3, CAST(x'ff' AS TEXT), 0)"),
        ("a text is changed to such a one", "UPDATE t SET v = CAST(x'c3' AS TEXT) WHERE id = 2"),
        ("the key of a row that is gone", "DELETE FROM k WHERE v <> 'fine'"),
        ("the key of a row that changed", "UPDATE k SET n = 1 WHERE v <> 'fine'"),
    ] {
        let (first, second) = two(NOT_UTF8, change);
        let why = refused(&first, &second, what);
        assert!(matches!(why, rusqlite::Error::Utf8Error(..)), "{what}: {why:?}");

        // Both snapshots read as before, and a query that asks for the
        // text as bytes is given them.
        for snapshot in [&first, &second] {
            let bytes: Vec<u8> = snapshot
                .read(|c| {
                    c.query_row("SELECT CAST(v AS BLOB) FROM t WHERE id = 1", [], |row| row.get(0))
                })
                .unwrap();
            assert_eq!(bytes, [0x80], "{what}");
            let sound: String = snapshot
                .read(|c| c.query_row("PRAGMA integrity_check", [], |row| row.get(0)))
                .unwrap();
            assert_eq!(sound, "ok", "{what}");
        }
    }
    // A table that is new is given whole, that text with it.
    let (first, second) = two("CREATE TABLE z(x)", NOT_UTF8);
    let why = refused(&first, &second, "a new table with such a text");
    assert!(matches!(why, rusqlite::Error::Utf8Error(..)), "{why:?}");
}

#[test]
fn text_that_is_not_utf8_is_no_obstacle_where_the_diff_does_not_give_it() {
    let text = |s: &str| Value::Text(s.to_owned());
    type Rows = Vec<(Vec<Value>, Vec<Value>)>;
    let none = || (Vec::<Vec<Value>>::new(), Rows::new(), Rows::new());
    for (what, change, table, (deleted, inserted, updated)) in [
        (
            "another row is inserted",
            "INSERT INTO t VALUES (3, 'new', 0)",
            "t",
            (none().0, vec![(vec![int(3)], vec![int(3), text("new"), int(0)])], none().2),
        ),
        (
            "another row changes",
            "UPDATE t SET n = 1 WHERE id = 2",
            "t",
            (none().0, none().1, vec![(vec![int(2)], vec![int(2), text("fine"), int(1)])]),
        ),
        // Of a row that is gone only the key is given, here a rowid.
        (
            "the row with the text is gone",
            "DELETE FROM t WHERE id = 1",
            "t",
            (vec![vec![int(1)]], none().1, none().2),
        ),
        (
            "the text is changed to one that is UTF-8",
            "UPDATE t SET v = 'mended' WHERE id = 1",
            "t",
            (none().0, none().1, vec![(vec![int(1)], vec![int(1), text("mended"), int(0)])]),
        ),
        (
            "another row changes in a table whose key has such a text",
            "UPDATE k SET n = 1 WHERE v = 'fine'",
            "k",
            (none().0, none().1, vec![(vec![text("fine")], vec![text("fine"), int(1)])]),
        ),
    ] {
        let (first, second) = two(NOT_UTF8, change);
        let diff = first.diff(&second).unwrap_or_else(|e| panic!("{what}: {e}"));
        let found = only_table(&diff, what);
        assert_eq!(found.name, table, "{what}");
        assert_eq!(found.deleted, deleted, "{what}");
        assert_eq!(pairs(&found.inserted), inserted, "{what}");
        assert_eq!(pairs(&found.updated), updated, "{what}");
    }
}
