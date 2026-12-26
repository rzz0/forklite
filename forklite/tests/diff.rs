//! `Snapshot::diff` against two things that do not share its code.
//!
//! **Round trip.** Every snapshot of a random tree has a twin, a stock
//! SQLite database that ran the same SQL, as in `differential.rs`. The diff
//! of two snapshots is applied by `apply`, below, to a copy of the twin of
//! the first, which must then hold what the twin of the second holds: the
//! same schema, the same rows under the same rowids. And back.
//!
//! **Another diff.** The two twins are put in one stock connection and
//! compared with `EXCEPT`, table by table. The rows of the second that are
//! not rows of the first must be the rows the diff calls inserted and
//! updated, no more and no fewer, and the keys of the first that the second
//! has not must be its deleted keys.
//!
//! The random SQL is that of `common`, which makes tables of three shapes:
//! with a rowid, with an integer key and none, and with no key at all.
//!
//! **Keys read from the schema.** Those three are all told apart by an
//! integer. A second kind of tree is of tables the diff has to read more of
//! the schema for: a generated column that took a name of the rowid, a
//! primary key whose collation is not that of its column, a key of two
//! fields, of any type, of names that need quotes. For each, this file
//! declares the fields of the key, their order and their collations, and
//! asks SQLite for none of it. From the rows of the two twins and that
//! declaration it works out, with no SQL, what the diff has to say, and it
//! applies the diff to a stock copy of the first twin, finding each row
//! under the declared collation, which must then hold what the second
//! holds.
//!
//! The cases written by hand are for what a random script does not write,
//! and say what is inserted, deleted and updated one row at a time: values
//! that differ in type alone or in the eyes of a collation, a key that
//! changed its case, names that need quoting, a column called `rowid`, two
//! text encodings, an object with the name SQLite has for a pragma.

mod common;
mod seeds;

use std::collections::BTreeSet;
use std::sync::Arc;
use std::sync::atomic::{AtomicUsize, Ordering};

use common::{Rng, create_table, deep_copy, dump, integrity, run, script};
use forklite::rusqlite::backup::Backup;
use forklite::rusqlite::types::Value;
use forklite::rusqlite::{Connection, params_from_iter};
use forklite::{
    ConnectHook, Db, Diff, DiffRow, Error, Options, PreviewLimits, Snapshot, TableDiff,
};

fn quoted(name: &str) -> String {
    format!("\"{}\"", name.replace('"', "\"\""))
}

fn list(names: &[String]) -> String {
    names.iter().map(|n| quoted(n)).collect::<Vec<_>>().join(", ")
}

fn strings(conn: &Connection, sql: &str) -> Vec<(String, String)> {
    let mut stmt = conn.prepare(sql).unwrap();
    stmt.query_map([], |r| Ok((r.get(0)?, r.get(1)?))).unwrap().map(Result::unwrap).collect()
}

/// Makes `conn`, a stock database that holds what the first snapshot of
/// `diff` held, hold what the second held.
fn apply(conn: &Connection, diff: &Diff) {
    let gone = |kind: &str, name: &str| {
        diff.schema_removed.iter().any(|row| row.kind == kind && row.name == name)
    };
    // The indexes and triggers the database has. A trigger would fire on
    // the changes below, and an index goes with its table when the table is
    // made again; both come back at the end unless the diff removes them.
    let had = strings(
        conn,
        "SELECT type || ' ' || name, sql FROM sqlite_schema \
         WHERE type IN ('index', 'trigger') AND sql IS NOT NULL",
    );
    for (name, _) in strings(conn, "SELECT name, sql FROM sqlite_schema WHERE type = 'trigger'") {
        conn.execute_batch(&format!("DROP TRIGGER {}", quoted(&name))).unwrap();
    }
    for row in &diff.schema_removed {
        let name = quoted(&row.name);
        match row.kind.as_str() {
            "table" => conn.execute_batch(&format!("DROP TABLE {name}")).unwrap(),
            "view" => conn.execute_batch(&format!("DROP VIEW {name}")).unwrap(),
            "index" if row.sql.is_some() => {
                conn.execute_batch(&format!("DROP INDEX IF EXISTS {name}")).unwrap();
            }
            _ => {}
        }
    }
    for row in diff.schema_added.iter().filter(|row| row.kind == "table") {
        conn.execute_batch(row.sql.as_deref().unwrap()).unwrap();
    }
    for table in &diff.tables {
        let name = quoted(&table.name);
        let key: Vec<String> = table.key.iter().map(|k| format!("{} = ?", quoted(k))).collect();
        let mut delete =
            conn.prepare(&format!("DELETE FROM {name} WHERE {}", key.join(" AND "))).unwrap();
        // A row that changed is taken out and put back as it now is. What is
        // left in between is rows the second snapshot has too, so no unique
        // index is in the way of a row that goes in.
        for key in table.deleted.iter().chain(table.updated.iter().map(|row| &row.key)) {
            assert_eq!(delete.execute(params_from_iter(key)).unwrap(), 1, "{name}: {key:?}");
        }
        // The key is named too when it is not one of the columns: a rowid.
        let own: Vec<String> =
            table.key.iter().filter(|k| !table.columns.contains(k)).cloned().collect();
        let width = own.len() + table.columns.len();
        let mut insert = conn
            .prepare(&format!(
                "INSERT INTO {name}({}) VALUES ({})",
                list(&[own.clone(), table.columns.clone()].concat()),
                vec!["?"; width].join(", ")
            ))
            .unwrap();
        for row in table.inserted.iter().chain(&table.updated) {
            let key = if own.is_empty() { &[][..] } else { &row.key[..] };
            insert.execute(params_from_iter(key.iter().chain(&row.values))).unwrap();
        }
    }
    let wanted = had
        .iter()
        .filter(|(name, _)| {
            let (kind, name) = name.split_once(' ').unwrap();
            !gone(kind, name)
        })
        .map(|(_, sql)| sql.clone())
        .chain(
            diff.schema_added
                .iter()
                .filter(|row| row.kind != "table")
                .filter_map(|row| row.sql.clone()),
        );
    let mut later = Vec::new();
    for sql in wanted {
        // What is there already, an index of a table that was not made
        // again, is refused by name; a view may need a table made above.
        if conn.execute_batch(&sql).is_err() {
            later.push(sql);
        }
    }
    let there: BTreeSet<String> =
        strings(conn, "SELECT sql, name FROM sqlite_schema WHERE sql IS NOT NULL")
            .into_iter()
            .map(|(sql, _)| sql)
            .collect();
    for sql in later {
        assert!(there.contains(&sql), "could not make `{sql}`");
    }
}

/// The tables two stock databases both have under one statement, and for
/// each the rows of the second that are not rows of the first and the keys
/// of the first that are not keys of the second, by `EXCEPT`.
type Excepted = Vec<(String, BTreeSet<String>, BTreeSet<String>)>;

fn printed(rows: impl IntoIterator<Item = Vec<Value>>) -> BTreeSet<String> {
    rows.into_iter().map(|row| format!("{row:?}")).collect()
}

fn values(conn: &Connection, sql: &str) -> Vec<Vec<Value>> {
    let mut stmt = conn.prepare(sql).unwrap();
    let width = stmt.column_count();
    let mut rows = stmt.query([]).unwrap();
    let mut out = Vec::new();
    while let Some(row) = rows.next().unwrap() {
        out.push((0..width).map(|i| row.get_unwrap::<_, Value>(i)).collect());
    }
    out
}

fn excepted(first: &Connection, second: &Connection) -> Excepted {
    let mut both = deep_copy(first);
    both.execute_batch("ATTACH DATABASE ':memory:' AS second").unwrap();
    Backup::new_with_names(second, "main", &mut both, "second").unwrap().step(-1).unwrap();
    let same = strings(
        &both,
        "SELECT a.name, a.sql FROM main.sqlite_schema a JOIN second.sqlite_schema b \
         ON a.name = b.name AND a.sql = b.sql WHERE a.type = 'table' ORDER BY a.name",
    );
    let mut out = Vec::new();
    for (name, sql) in same {
        // As `common::dump` tells: the scripts write the clause this way.
        let key = if sql.ends_with("WITHOUT ROWID") { "id" } else { "rowid" };
        let all = if key == "id" { "*" } else { "rowid, *" };
        let rows = values(
            &both,
            &format!("SELECT {all} FROM second.{name} EXCEPT SELECT {all} FROM main.{name}"),
        );
        let keys = values(
            &both,
            &format!("SELECT {key} FROM main.{name} EXCEPT SELECT {key} FROM second.{name}"),
        );
        out.push((name, printed(rows), printed(keys)));
    }
    out
}

/// What `diff` says of the same tables, in the same form.
fn reported(diff: &Diff, tables: &Excepted) -> Excepted {
    tables
        .iter()
        .map(|(name, _, _)| {
            let Some(table) = diff.tables.iter().find(|table| &table.name == name) else {
                return (name.clone(), BTreeSet::new(), BTreeSet::new());
            };
            let own = !table.columns.contains(&table.key[0]);
            let rows = table.inserted.iter().chain(&table.updated).map(|row| {
                let key = if own { row.key.clone() } else { Vec::new() };
                [key, row.values.clone()].concat()
            });
            (name.clone(), printed(rows), printed(table.deleted.iter().cloned()))
        })
        .collect()
}

struct Node {
    snapshot: Snapshot,
    twin: Connection,
}

/// Checks the diff from node `from` to node `to` both ways.
fn check(seed: u64, nodes: &[Node], from: usize, to: usize) {
    let what = format!("seed {seed}, from node {from} to node {to}");
    let (first, second) = (&nodes[from], &nodes[to]);
    let diff = first.snapshot.diff(&second.snapshot).unwrap();

    let copy = deep_copy(&first.twin);
    apply(&copy, &diff);
    let (made, wanted) = (dump(&copy).unwrap(), dump(&second.twin).unwrap());
    for (ours, theirs) in made.iter().zip(&wanted) {
        assert!(
            ours == theirs,
            "{what}: {} is not what the second snapshot has ({} rows against {})",
            theirs.0,
            ours.1.len(),
            theirs.1.len()
        );
    }
    assert_eq!(made.len(), wanted.len(), "{what}: not the same tables");
    assert_eq!(integrity(&copy).unwrap(), "ok", "{what}");

    let independent = excepted(&first.twin, &second.twin);
    assert_eq!(reported(&diff, &independent), independent, "{what}");
    // No row twice, and none both inserted and updated.
    for table in &diff.tables {
        let keys: Vec<_> = table.inserted.iter().chain(&table.updated).map(|r| &r.key).collect();
        let distinct: BTreeSet<String> = keys.iter().map(|key| format!("{key:?}")).collect();
        assert_eq!(keys.len(), distinct.len(), "{what}: {} names a key twice", table.name);
    }
    assert_eq!(diff.is_empty(), made == dump(&first.twin).unwrap(), "{what}: empty or not");
}

/// Grows a tree of snapshots from a root of four tables of `rows` rows and
/// checks the diff of pairs of them: a parent and its child, and any two.
fn explore(seed: u64, rows: u64, steps: u64) {
    let mut rng = Rng(seed);
    let db = Db::new(Options::default()).unwrap();
    let twin = Connection::open_in_memory().unwrap();
    // The three shapes of table the scripts make, each with rows from the
    // start: a script makes the other two seldom and fills them slowly.
    let columns = "k INTEGER, u INTEGER UNIQUE, v INTEGER, pad TEXT";
    let mut setup = vec![
        create_table(0),
        create_table(1),
        format!("CREATE TABLE t3(id INTEGER PRIMARY KEY, {columns}) WITHOUT ROWID"),
        format!("CREATE TABLE t4(id INTEGER, {columns})"),
    ];
    for t in [0, 1, 3, 4] {
        setup.push(format!("CREATE INDEX i{t}_k ON t{t}(k)"));
        for id in 1..=rows {
            setup.push(format!(
                "INSERT INTO t{t} VALUES ({id}, {}, {}, {}, hex(zeroblob({})))",
                id % 50,
                id * 7 + t,
                rng.below(1_000),
                if rng.chance(5) { 1_500 + rng.below(2_000) } else { rng.below(160) }
            ));
        }
    }
    assert!(run(&twin, &setup).iter().all(|ok| *ok));
    let (loaded, root) = db.head().apply(|tx| Ok(run(tx, &setup))).unwrap();
    assert!(loaded.iter().all(|ok| *ok));

    let mut nodes = vec![Node { snapshot: root, twin }];
    for _ in 0..steps {
        let parent = rng.below(nodes.len() as u64) as usize;
        let twin = deep_copy(&nodes[parent].twin);
        let snapshot = if rng.chance(70) {
            // One transaction, as `Snapshot::apply` runs it.
            let work = script(&mut rng);
            twin.execute_batch("BEGIN").unwrap();
            let expected = run(&twin, &work);
            twin.execute_batch("COMMIT").unwrap();
            let (outcome, snapshot) =
                nodes[parent].snapshot.apply(|tx| Ok(run(tx, &work))).unwrap();
            assert_eq!(outcome, expected, "seed {seed}");
            snapshot
        } else {
            // Statements on their own on a fork, and now and then a VACUUM,
            // which moves every row and gives a table without a key new
            // rowids.
            let fork = nodes[parent].snapshot.fork().unwrap();
            for _ in 0..1 + rng.below(3) {
                let work = script(&mut rng);
                assert_eq!(run(fork.conn(), &work), run(&twin, &work), "seed {seed}");
            }
            if rng.chance(30) {
                fork.conn().execute_batch("VACUUM").unwrap();
                twin.execute_batch("VACUUM").unwrap();
            }
            fork.into_snapshot().unwrap()
        };
        nodes.push(Node { snapshot, twin });
        let child = nodes.len() - 1;
        check(seed, &nodes, parent, child);
        check(seed, &nodes, child, parent);
        let (one, other) =
            (rng.below(nodes.len() as u64) as usize, rng.below(nodes.len() as u64) as usize);
        check(seed, &nodes, one, other);
    }
}

// ---------------------------------------------------------------------
// Tables whose key has to be read from the schema.

/// One field of a key: its name, and the collation the table tells two
/// values of it apart by.
struct Field {
    name: &'static str,
    collation: &'static str,
}

const fn field(name: &'static str, collation: &'static str) -> Field {
    Field { name, collation }
}

/// A table the scripts of `common` do not make, and what this file says of
/// it. Nothing here is asked of SQLite: an oracle that read the key from
/// the schema would find it the way the diff does, and be wrong with it.
struct Shape {
    name: &'static str,
    create: &'static str,
    /// What tells one row from another, in the order of the key.
    key: &'static [Field],
    /// Whether that is the rowid, under the one name the columns left free.
    by_rowid: bool,
    /// The columns that are stored, in their order. The scripts write the
    /// `values` to the first, and every table has an `n` and a `v`.
    columns: &'static [&'static str],
    values: &'static [&'static str],
}

/// Texts that are one key or several, as the collation has it.
const TEXTS: &[&str] = &["'a'", "'A'", "'b'", "'B'", "'ab'", "'aB'", "'a '", "'A '", "''", "' '"];
/// For a column without a type: 1 and 1.0 are one key, and neither is '1'
/// or the blob of the same byte.
const MIXED: &[&str] = &["1", "1.0", "'1'", "x'31'", "2", "'2'", "1.5", "'a'", "'A'", "0"];
const REALS: &[&str] = &["1", "1.5", "2", "0", "-1", "1e300", "-7", "0.1", "3", "4"];

const SHAPES: &[Shape] = &[
    // A generated column, which `pragma_table_info` does not list, has
    // taken the first name of the rowid.
    Shape {
        name: "g1",
        create: "CREATE TABLE g1(k TEXT, n INTEGER, v TEXT, \
                 rowid INT GENERATED ALWAYS AS (n % 3) VIRTUAL)",
        key: &[field("_rowid_", "BINARY")],
        by_rowid: true,
        columns: &["k", "n", "v"],
        values: TEXTS,
    },
    // A stored one has, and a column the second: one name is left.
    Shape {
        name: "g2",
        create: "CREATE TABLE g2(k TEXT, n INTEGER, v TEXT, _rowid_ TEXT, \
                 rowid INT GENERATED ALWAYS AS (n + 1) STORED)",
        key: &[field("oid", "BINARY")],
        by_rowid: true,
        columns: &["k", "n", "v", "_rowid_"],
        values: TEXTS,
    },
    // The column takes 'a' and 'A' for one text and the key does not.
    Shape {
        name: "c1",
        create: "CREATE TABLE c1(k TEXT COLLATE NOCASE, n INTEGER, v TEXT, \
                 PRIMARY KEY (k COLLATE BINARY)) WITHOUT ROWID",
        key: &[field("k", "BINARY")],
        by_rowid: false,
        columns: &["k", "n", "v"],
        values: TEXTS,
    },
    // The other way round, in the second field of the key, with a
    // generated column that is no part of a row.
    Shape {
        name: "c2",
        create: "CREATE TABLE c2(k TEXT, n INTEGER, v TEXT, \
                 g INT GENERATED ALWAYS AS (n * 2) STORED, \
                 PRIMARY KEY (n, k COLLATE NOCASE)) WITHOUT ROWID",
        key: &[field("n", "BINARY"), field("k", "NOCASE")],
        by_rowid: false,
        columns: &["k", "n", "v"],
        values: TEXTS,
    },
    // Two collations that are neither the binary one, and a key kept in
    // descending order.
    Shape {
        name: "c3",
        create: "CREATE TABLE c3(k TEXT COLLATE RTRIM, n INTEGER, v TEXT, \
                 PRIMARY KEY (k COLLATE NOCASE DESC, n)) WITHOUT ROWID",
        key: &[field("k", "NOCASE"), field("n", "BINARY")],
        by_rowid: false,
        columns: &["k", "n", "v"],
        values: TEXTS,
    },
    // A key of any type.
    Shape {
        name: "m1",
        create: "CREATE TABLE m1(k, n INTEGER, v TEXT, PRIMARY KEY (k)) WITHOUT ROWID",
        key: &[field("k", "BINARY")],
        by_rowid: false,
        columns: &["k", "n", "v"],
        values: MIXED,
    },
    Shape {
        name: "r1",
        create: "CREATE TABLE r1(k REAL, n INTEGER, v TEXT, PRIMARY KEY (k)) WITHOUT ROWID",
        key: &[field("k", "BINARY")],
        by_rowid: false,
        columns: &["k", "n", "v"],
        values: REALS,
    },
    // A primary key with a collation on a table that has a rowid: the rows
    // are told apart by the rowid, and the key is a column like the others.
    Shape {
        name: "p1",
        create: "CREATE TABLE p1(k TEXT COLLATE NOCASE PRIMARY KEY, n INTEGER, v TEXT)",
        key: &[field("rowid", "BINARY")],
        by_rowid: true,
        columns: &["k", "n", "v"],
        values: TEXTS,
    },
    // Names that need quotes.
    Shape {
        name: "we ird",
        create: "CREATE TABLE \"we ird\"(\"k y\" TEXT COLLATE NOCASE, n INTEGER, v TEXT, \
                 PRIMARY KEY (\"k y\" COLLATE BINARY, n)) WITHOUT ROWID",
        key: &[field("k y", "BINARY"), field("n", "BINARY")],
        by_rowid: false,
        columns: &["k y", "n", "v"],
        values: TEXTS,
    },
];

/// One write to one of those tables.
fn write_to_a_shape(rng: &mut Rng) -> String {
    let shape = &SHAPES[rng.below(SHAPES.len() as u64) as usize];
    let (t, k) = (quoted(shape.name), quoted(shape.columns[0]));
    let value = shape.values[rng.below(shape.values.len() as u64) as usize];
    let (n, m, r, v) = (rng.below(4), 2 + rng.below(3), rng.below(3), rng.below(1_000));
    match rng.below(10) {
        0..=3 => {
            let verb = if rng.chance(33) { "REPLACE" } else { "INSERT OR IGNORE" };
            format!("{verb} INTO {t}({k}, n, v) VALUES ({value}, {n}, 'v{v}')")
        }
        4 | 5 => format!("UPDATE {t} SET v = 'v{v}' WHERE n % {m} = {r}"),
        6 => {
            // The same key for one collation, and another for the next.
            let other = match rng.below(5) {
                0 => format!("upper({k})"),
                1 => format!("lower({k})"),
                2 => format!("{k} || ' '"),
                3 => format!("trim({k})"),
                _ => value.to_owned(),
            };
            format!("UPDATE OR IGNORE {t} SET {k} = {other} WHERE n % {m} = {r}")
        }
        7 => format!("UPDATE OR IGNORE {t} SET n = n + 1 WHERE {k} = {value}"),
        8 => format!("DELETE FROM {t} WHERE n % {m} = {r}"),
        _ => format!("DELETE FROM {t} WHERE {k} = {value}"),
    }
}

/// A row of a stock database: the values of its key, and of its columns.
type Row = (Vec<Value>, Vec<Value>);

fn rows_of(conn: &Connection, shape: &Shape) -> Vec<Row> {
    let key: Vec<String> = shape.key.iter().map(|field| quoted(field.name)).collect();
    let columns: Vec<String> = shape.columns.iter().map(|column| quoted(column)).collect();
    let sql =
        format!("SELECT {}, {} FROM {}", key.join(", "), columns.join(", "), quoted(shape.name));
    values(conn, &sql)
        .into_iter()
        .map(|mut key| {
            let columns = key.split_off(shape.key.len());
            (key, columns)
        })
        .collect()
}

/// Whether a key takes two values of one of its fields for one. Written
/// here and not asked of SQLite: numbers by their value, texts by the
/// collation, and nothing of one type is something of another.
fn one_value(a: &Value, b: &Value, collation: &str) -> bool {
    match (a, b) {
        (Value::Text(a), Value::Text(b)) => match collation {
            "BINARY" => a == b,
            "NOCASE" => a.eq_ignore_ascii_case(b),
            "RTRIM" => a.trim_end_matches(' ') == b.trim_end_matches(' '),
            other => panic!("no collation {other} in these tables"),
        },
        (Value::Integer(a), Value::Integer(b)) => a == b,
        (Value::Real(a), Value::Real(b)) => a == b,
        (Value::Integer(i), Value::Real(r)) | (Value::Real(r), Value::Integer(i)) => {
            *i as f64 == *r
        }
        (Value::Blob(a), Value::Blob(b)) => a == b,
        _ => false,
    }
}

fn one_key(shape: &Shape, a: &[Value], b: &[Value]) -> bool {
    shape.key.iter().zip(a.iter().zip(b)).all(|(field, (a, b))| one_value(a, b, field.collation))
}

/// What a diff says of one table: the keys that are gone, and the rows that
/// are new and that changed, each with its key.
#[derive(Debug, Default, PartialEq)]
struct Changes {
    deleted: BTreeSet<String>,
    inserted: BTreeSet<String>,
    updated: BTreeSet<String>,
}

fn shown(key: &[Value], values: &[Value]) -> String {
    format!("{key:?} {values:?}")
}

/// What the diff has to say of a table, from the rows of the two twins and
/// the key this file declares, with no SQL.
fn by_hand(shape: &Shape, before: &[Row], after: &[Row]) -> Changes {
    let mut out = Changes::default();
    for (key, values) in after {
        let was: Vec<&Row> = before.iter().filter(|(old, _)| one_key(shape, old, key)).collect();
        match was.as_slice() {
            [] => {
                out.inserted.insert(shown(key, values));
            }
            // Changed if a value is of another type or not the same to
            // the byte, as the two print.
            [(_, old)] => {
                if format!("{old:?}") != format!("{values:?}") {
                    out.updated.insert(shown(key, values));
                }
            }
            _ => panic!("{}: {key:?} is the key of {} rows", shape.name, was.len()),
        }
    }
    for (key, _) in before {
        if !after.iter().any(|(new, _)| one_key(shape, key, new)) {
            out.deleted.insert(format!("{key:?}"));
        }
    }
    out
}

fn said(table: &TableDiff) -> Changes {
    let rows = |rows: &[DiffRow]| rows.iter().map(|row| shown(&row.key, &row.values)).collect();
    Changes {
        deleted: table.deleted.iter().map(|key| format!("{key:?}")).collect(),
        inserted: rows(&table.inserted),
        updated: rows(&table.updated),
    }
}

/// Makes a table of `conn`, a stock database that holds what the first
/// snapshot held, hold what the second held. A row is found by the key as
/// it is declared here, each field under its collation: the diff gives the
/// names of the key, and how the key compares is the caller's to know.
fn reapply(conn: &Connection, shape: &Shape, table: &TableDiff) {
    let name = quoted(shape.name);
    let found: Vec<String> = shape
        .key
        .iter()
        .enumerate()
        .map(|(i, field)| {
            format!("{} = ?{} COLLATE {}", quoted(field.name), i + 1, field.collation)
        })
        .collect();
    let mut delete =
        conn.prepare(&format!("DELETE FROM {name} WHERE {}", found.join(" AND "))).unwrap();
    for key in table.deleted.iter().chain(table.updated.iter().map(|row| &row.key)) {
        assert_eq!(delete.execute(params_from_iter(key)).unwrap(), 1, "{name}: {key:?}");
    }
    let mut into: Vec<String> = Vec::new();
    if shape.by_rowid {
        into.push(quoted(shape.key[0].name));
    }
    into.extend(shape.columns.iter().map(|column| quoted(column)));
    let mut insert = conn
        .prepare(&format!(
            "INSERT INTO {name}({}) VALUES ({})",
            into.join(", "),
            vec!["?"; into.len()].join(", ")
        ))
        .unwrap();
    for row in table.inserted.iter().chain(&table.updated) {
        let key = if shape.by_rowid { &row.key[..] } else { &[][..] };
        insert.execute(params_from_iter(key.iter().chain(&row.values))).unwrap();
    }
}

fn sorted(rows: &[Row]) -> Vec<String> {
    let mut out: Vec<String> = rows.iter().map(|(key, values)| shown(key, values)).collect();
    out.sort();
    out
}

/// Checks the diff from node `from` to node `to` of a tree of those tables.
fn check_shapes(seed: u64, nodes: &[Node], from: usize, to: usize) {
    let what = format!("seed {seed}, from node {from} to node {to}");
    let (first, second) = (&nodes[from], &nodes[to]);
    let diff = first.snapshot.diff(&second.snapshot).unwrap();
    assert!(diff.schema_removed.is_empty() && diff.schema_added.is_empty(), "{what}: {diff:?}");

    let copy = deep_copy(&first.twin);
    let mut in_the_diff = 0;
    for shape in SHAPES {
        let what = format!("{what}, table {}", shape.name);
        let (before, after) = (rows_of(&first.twin, shape), rows_of(&second.twin, shape));
        let expected = by_hand(shape, &before, &after);
        if let Some(table) = diff.tables.iter().find(|table| table.name == shape.name) {
            in_the_diff += 1;
            let key: Vec<&str> = shape.key.iter().map(|field| field.name).collect();
            assert_eq!(table.key, key, "{what}");
            assert_eq!(table.columns, shape.columns, "{what}");
            let listed = table.deleted.len() + table.inserted.len() + table.updated.len();
            let distinct =
                expected.deleted.len() + expected.inserted.len() + expected.updated.len();
            assert_eq!(said(table), expected, "{what}");
            assert_eq!(listed, distinct, "{what}: a row is told twice");
            assert!(listed > 0, "{what}: a table with nothing to say");
            reapply(&copy, shape, table);
        } else {
            assert_eq!(Changes::default(), expected, "{what}: not in the diff");
        }
        assert_eq!(sorted(&rows_of(&copy, shape)), sorted(&after), "{what}: after the diff");
    }
    assert_eq!(diff.tables.len(), in_the_diff, "{what}: {diff:?}");
    assert_eq!(integrity(&copy).unwrap(), "ok", "{what}");
}

/// Grows a tree of snapshots of those tables, as `explore` does of the
/// tables of `common`, and checks the diff of pairs of them.
fn explore_shapes(seed: u64, steps: u64) {
    let mut rng = Rng(seed);
    let db = Db::new(Options::default()).unwrap();
    let twin = Connection::open_in_memory().unwrap();
    let setup: Vec<String> = SHAPES.iter().map(|shape| shape.create.to_owned()).collect();
    assert!(run(&twin, &setup).iter().all(|ok| *ok));
    let (made, root) = db.head().apply(|tx| Ok(run(tx, &setup))).unwrap();
    assert!(made.iter().all(|ok| *ok));

    let mut nodes = vec![Node { snapshot: root, twin }];
    for _ in 0..steps {
        let parent = rng.below(nodes.len() as u64) as usize;
        let twin = deep_copy(&nodes[parent].twin);
        let work: Vec<String> = (0..1 + rng.below(8)).map(|_| write_to_a_shape(&mut rng)).collect();
        let snapshot = if rng.chance(70) {
            twin.execute_batch("BEGIN").unwrap();
            let expected = run(&twin, &work);
            twin.execute_batch("COMMIT").unwrap();
            let (outcome, snapshot) =
                nodes[parent].snapshot.apply(|tx| Ok(run(tx, &work))).unwrap();
            assert_eq!(outcome, expected, "seed {seed}");
            snapshot
        } else {
            // On a fork, and now and then with a VACUUM, which gives the
            // tables that have no key of their own new rowids.
            let fork = nodes[parent].snapshot.fork().unwrap();
            assert_eq!(run(fork.conn(), &work), run(&twin, &work), "seed {seed}");
            if rng.chance(30) {
                fork.conn().execute_batch("VACUUM").unwrap();
                twin.execute_batch("VACUUM").unwrap();
            }
            fork.into_snapshot().unwrap()
        };
        nodes.push(Node { snapshot, twin });
        let child = nodes.len() - 1;
        check_shapes(seed, &nodes, parent, child);
        check_shapes(seed, &nodes, child, parent);
        let (one, other) =
            (rng.below(nodes.len() as u64) as usize, rng.below(nodes.len() as u64) as usize);
        check_shapes(seed, &nodes, one, other);
    }
}

#[test]
fn a_diff_applied_to_the_first_gives_the_second_and_agrees_with_except() {
    for seed in 1..=12 {
        explore(seed, 150, 40);
    }
}

#[test]
fn a_diff_of_tables_of_more_shapes_is_what_their_declared_keys_say() {
    for seed in 1..=20 {
        explore_shapes(seed, 40);
    }
}

#[test]
fn the_same_on_tables_of_several_levels() {
    explore(101, 4_000, 12);
}

/// The long run: 64 seeds over all cores. `FORKLITE_FIRST_SEED` names
/// another first seed, as for `differential.rs`.
#[test]
#[ignore = "takes a minute; run explicitly"]
fn many_trees() {
    let first = seeds::first_seed(2_000);
    seeds::on_each_seed(first, |seed| {
        explore(seed, 150, 60);
        explore_shapes(seed, 60);
    });
}

// ---------------------------------------------------------------------
// By hand.

/// A database made by `setup`, and what `change` makes of it.
fn two(setup: &str, change: &str) -> (Snapshot, Snapshot) {
    let db = Db::new(Options::default()).unwrap();
    let (_, first) = db.head().apply(|tx| tx.execute_batch(setup)).unwrap();
    let (_, second) = first.apply(|tx| tx.execute_batch(change)).unwrap();
    (first, second)
}

fn only_table(diff: &Diff) -> &TableDiff {
    assert_eq!(diff.tables.len(), 1, "{diff:?}");
    assert!(diff.schema_removed.is_empty() && diff.schema_added.is_empty(), "{diff:?}");
    &diff.tables[0]
}

fn int(i: i64) -> Value {
    Value::Integer(i)
}

fn text(s: &str) -> Value {
    Value::Text(s.to_owned())
}

fn pairs(rows: &[DiffRow]) -> Vec<(Vec<Value>, Vec<Value>)> {
    rows.iter().map(|row| (row.key.clone(), row.values.clone())).collect()
}

#[test]
fn rows_of_a_table_with_a_rowid_are_told_apart_by_it() {
    let (first, second) = two(
        "CREATE TABLE t(id INTEGER PRIMARY KEY, v);
         INSERT INTO t VALUES (1, 'a'), (2, 'b'), (3, 'c'), (4, 'd');",
        "DELETE FROM t WHERE id = 2;
         UPDATE t SET v = 'C' WHERE id = 3;
         INSERT INTO t VALUES (9, 'new');",
    );
    let diff = first.diff(&second).unwrap();
    let table = only_table(&diff);
    assert_eq!((table.name.as_str(), &table.key[..]), ("t", &["rowid".to_owned()][..]));
    assert_eq!(table.columns, ["id", "v"]);
    assert_eq!(table.deleted, [[int(2)]]);
    assert_eq!(pairs(&table.inserted), [(vec![int(9)], vec![int(9), text("new")])]);
    assert_eq!(pairs(&table.updated), [(vec![int(3)], vec![int(3), text("C")])]);

    // The other way round, what was inserted is deleted and the old value
    // is the new one.
    let back = second.diff(&first).unwrap();
    let table = only_table(&back);
    assert_eq!(table.deleted, [[int(9)]]);
    assert_eq!(pairs(&table.inserted), [(vec![int(2)], vec![int(2), text("b")])]);
    assert_eq!(pairs(&table.updated), [(vec![int(3)], vec![int(3), text("c")])]);
}

#[test]
fn rows_of_a_table_without_a_rowid_are_told_apart_by_its_key_in_its_order() {
    let (first, second) = two(
        "CREATE TABLE w(a, b, c, PRIMARY KEY (c, a)) WITHOUT ROWID;
         INSERT INTO w VALUES (1, 'x', 'k'), (2, 'y', 'k'), (1, 'z', 'j');",
        "UPDATE w SET b = 'Y' WHERE a = 2;
         DELETE FROM w WHERE c = 'j';
         INSERT INTO w VALUES (0, 'n', 'k');",
    );
    let diff = first.diff(&second).unwrap();
    let table = only_table(&diff);
    assert_eq!(table.key, ["c", "a"]);
    assert_eq!(table.columns, ["a", "b", "c"]);
    assert_eq!(table.deleted, [[text("j"), int(1)]]);
    assert_eq!(
        pairs(&table.inserted),
        [(vec![text("k"), int(0)], vec![int(0), text("n"), text("k")])]
    );
    assert_eq!(
        pairs(&table.updated),
        [(vec![text("k"), int(2)], vec![int(2), text("Y"), text("k")])]
    );
}

#[test]
fn two_equal_rows_of_a_table_without_a_key_are_two_rows() {
    let (first, second) = two(
        "CREATE TABLE n(v); INSERT INTO n VALUES ('same'), ('same'), ('same');",
        "DELETE FROM n WHERE rowid = 2;",
    );
    let diff = first.diff(&second).unwrap();
    let table = only_table(&diff);
    assert_eq!(table.deleted, [[int(2)]]);
    assert!(table.inserted.is_empty() && table.updated.is_empty());
}

#[test]
fn a_value_that_changed_type_or_case_or_to_null_has_changed() {
    let (first, second) = two(
        "CREATE TABLE t(id INTEGER PRIMARY KEY, v, name TEXT COLLATE NOCASE);
         INSERT INTO t VALUES (1, 1, 'a'), (2, 1, 'a'), (3, 'x', 'a'), (4, NULL, 'a'),
                              (5, 0, 'a'), (6, 1, 'same'), (7, NULL, NULL), (8, 2, 'a');",
        "UPDATE t SET v = 1.0 WHERE id = 1;
         UPDATE t SET v = '1' WHERE id = 2;
         UPDATE t SET v = x'78' WHERE id = 3;
         UPDATE t SET v = 0 WHERE id = 4;
         UPDATE t SET v = NULL WHERE id = 5;
         UPDATE t SET v = 1, name = 'same' WHERE id = 6;
         UPDATE t SET name = NULL WHERE id = 7;
         UPDATE t SET name = 'A' WHERE id = 8;",
    );
    let diff = first.diff(&second).unwrap();
    let table = only_table(&diff);
    let updated: Vec<(Value, Value, Value)> = table
        .updated
        .iter()
        .map(|row| (row.key[0].clone(), row.values[1].clone(), row.values[2].clone()))
        .collect();
    assert_eq!(
        updated,
        [
            (int(1), Value::Real(1.0), text("a")),
            (int(2), text("1"), text("a")),
            (int(3), Value::Blob(vec![0x78]), text("a")),
            (int(4), int(0), text("a")),
            (int(5), Value::Null, text("a")),
            // Rows 6 and 7 were written and did not change.
            (int(8), int(2), text("A")),
        ]
    );
    assert!(table.deleted.is_empty() && table.inserted.is_empty());
}

#[test]
fn what_was_written_back_as_it_was_is_no_difference() {
    let (first, second) = two(
        "CREATE TABLE t(id INTEGER PRIMARY KEY, v);
         INSERT INTO t VALUES (1, 'a'), (2, 'b');
         CREATE TABLE gone(x); INSERT INTO gone VALUES (1);",
        "DELETE FROM t; INSERT INTO t VALUES (2, 'b'), (1, 'a');
         DROP TABLE gone; CREATE TABLE gone(x); INSERT INTO gone VALUES (1);",
    );
    assert!(!first.ptr_eq(&second));
    let diff = first.diff(&second).unwrap();
    assert!(diff.is_empty(), "{diff:?}");
    assert_eq!(diff, Diff::default());
}

#[test]
fn a_change_of_schema_is_the_rows_of_the_schema_that_differ() {
    let (first, second) = two(
        "CREATE TABLE kept(id INTEGER PRIMARY KEY, v); INSERT INTO kept VALUES (1, 'a');
         CREATE TABLE wider(id INTEGER PRIMARY KEY, v); INSERT INTO wider VALUES (1, 'a'), (2, 'b');
         CREATE TABLE dropped(id INTEGER PRIMARY KEY, u UNIQUE); INSERT INTO dropped VALUES (1, 1);
         CREATE INDEX old_index ON kept(v);",
        "ALTER TABLE wider ADD COLUMN extra DEFAULT 'd';
         DROP TABLE dropped;
         DROP INDEX old_index;
         CREATE TABLE made(k TEXT PRIMARY KEY, v) WITHOUT ROWID; INSERT INTO made VALUES ('p', 1);
         CREATE INDEX new_index ON kept(v, id);
         CREATE VIEW seen AS SELECT v FROM kept;
         CREATE TRIGGER fires AFTER INSERT ON kept BEGIN DELETE FROM made; END;",
    );
    let diff = first.diff(&second).unwrap();
    let names = |rows: &[forklite::SchemaRow]| -> Vec<String> {
        rows.iter().map(|row| format!("{} {} on {}", row.kind, row.name, row.table)).collect()
    };
    assert_eq!(
        names(&diff.schema_removed),
        [
            "index old_index on kept",
            "index sqlite_autoindex_dropped_1 on dropped",
            "table dropped on dropped",
            "table wider on wider",
        ]
    );
    assert_eq!(
        names(&diff.schema_added),
        [
            "index new_index on kept",
            "table made on made",
            "table wider on wider",
            "trigger fires on kept",
            "view seen on seen",
        ]
    );
    let autoindex = &diff.schema_removed[1];
    assert_eq!(autoindex.sql, None);
    assert_eq!(
        diff.schema_added[2].sql.as_deref(),
        Some("CREATE TABLE wider(id INTEGER PRIMARY KEY, v, extra DEFAULT 'd')")
    );

    // A table that is new and one whose statement changed are given whole;
    // one that is gone has no rows to give, and `kept` has none that differ.
    let tables: Vec<&str> = diff.tables.iter().map(|table| table.name.as_str()).collect();
    assert_eq!(tables, ["made", "wider"]);
    assert_eq!(pairs(&diff.tables[0].inserted), [(vec![text("p")], vec![text("p"), int(1)])]);
    let wider = &diff.tables[1];
    assert_eq!(wider.columns, ["id", "v", "extra"]);
    assert_eq!(
        pairs(&wider.inserted),
        [
            (vec![int(1)], vec![int(1), text("a"), text("d")]),
            (vec![int(2)], vec![int(2), text("b"), text("d")]),
        ]
    );
    assert!(wider.deleted.is_empty() && wider.updated.is_empty());
}

#[test]
fn a_column_called_rowid_does_not_hide_the_rowid() {
    let (first, second) = two(
        "CREATE TABLE t(rowid TEXT, v); INSERT INTO t VALUES ('one', 1), ('two', 2);",
        "UPDATE t SET v = 20 WHERE rowid = 'two';",
    );
    let diff = first.diff(&second).unwrap();
    let table = only_table(&diff);
    assert_eq!(table.key, ["_rowid_"]);
    assert_eq!(pairs(&table.updated), [(vec![int(2)], vec![text("two"), int(20)])]);

    // With the three names taken there is nothing to tell the rows by.
    let (first, second) = two(
        "CREATE TABLE hidden(rowid, _rowid_, OID); INSERT INTO hidden VALUES (1, 2, 3);",
        "UPDATE hidden SET oid = 4;",
    );
    let Err(Error::Sqlite(why)) = first.diff(&second) else {
        panic!("a table that hides its rowid was compared")
    };
    assert!(why.to_string().contains("table hidden has a column for every name"), "{why}");
}

#[test]
fn a_generated_column_takes_a_name_of_the_rowid_like_any_other() {
    // `pragma_table_info` does not list a generated column. Read as the
    // rowid, this one would give every row the key 7.
    for stored in ["VIRTUAL", "STORED"] {
        let (first, second) = two(
            &format!(
                "CREATE TABLE t(v TEXT, rowid INT GENERATED ALWAYS AS (7) {stored});
                 INSERT INTO t(v) VALUES ('a'), ('b'), ('c');"
            ),
            "DELETE FROM t WHERE _rowid_ = 1; UPDATE t SET v = 'B' WHERE _rowid_ = 2;",
        );
        let diff = first.diff(&second).unwrap();
        let table = only_table(&diff);
        assert_eq!(table.key, ["_rowid_"], "{stored}");
        assert_eq!(table.columns, ["v"], "{stored}");
        assert_eq!(table.deleted, [[int(1)]], "{stored}");
        assert!(table.inserted.is_empty(), "{stored}: {table:?}");
        assert_eq!(pairs(&table.updated), [(vec![int(2)], vec![text("B")])], "{stored}");
    }

    // The last name that was free, taken by a generated column.
    let (first, second) = two(
        "CREATE TABLE hidden(v, rowid, _rowid_, oid INT GENERATED ALWAYS AS (1) VIRTUAL);
         INSERT INTO hidden(v, rowid, _rowid_) VALUES (1, 2, 3);",
        "UPDATE hidden SET v = 4;",
    );
    let Err(Error::Sqlite(why)) = first.diff(&second) else {
        panic!("a table that hides its rowid was compared")
    };
    assert!(why.to_string().contains("table hidden has a column for every name"), "{why}");
}

#[test]
fn two_keys_are_one_when_the_primary_key_says_so_and_not_the_column() {
    // The column takes 'a' and 'A' for one text and the key does not: they
    // are two rows.
    let (first, second) = two(
        "CREATE TABLE t(k TEXT COLLATE NOCASE, v INTEGER, PRIMARY KEY (k COLLATE BINARY))
             WITHOUT ROWID;
         INSERT INTO t VALUES ('a', 10), ('A', 20), ('b', 30);",
        "UPDATE t SET v = 99 WHERE k COLLATE BINARY = 'A';",
    );
    let diff = first.diff(&second).unwrap();
    let table = only_table(&diff);
    assert_eq!(table.key, ["k"]);
    assert!(table.deleted.is_empty() && table.inserted.is_empty(), "{table:?}");
    assert_eq!(pairs(&table.updated), [(vec![text("A")], vec![text("A"), int(99)])]);

    let (_, third) =
        second.apply(|tx| tx.execute_batch("DELETE FROM t WHERE k COLLATE BINARY = 'a'")).unwrap();
    let diff = first.diff(&third).unwrap();
    let table = only_table(&diff);
    assert_eq!(table.deleted, [[text("a")]]);
    assert!(table.inserted.is_empty(), "{table:?}");
    assert_eq!(pairs(&table.updated), [(vec![text("A")], vec![text("A"), int(99)])]);

    // A key of two columns, each compared in its own way.
    let (first, second) = two(
        "CREATE TABLE c(k TEXT COLLATE NOCASE, n INTEGER, v INTEGER,
             PRIMARY KEY (n, k COLLATE BINARY)) WITHOUT ROWID;
         INSERT INTO c VALUES ('a', 1, 10), ('A', 1, 20), ('a', 2, 30);",
        "UPDATE c SET v = 99 WHERE k COLLATE BINARY = 'A';
         DELETE FROM c WHERE n = 2;
         INSERT INTO c VALUES ('A', 2, 40);",
    );
    let diff = first.diff(&second).unwrap();
    let table = only_table(&diff);
    assert_eq!(table.key, ["n", "k"]);
    assert_eq!(table.deleted, [[int(2), text("a")]]);
    assert_eq!(
        pairs(&table.inserted),
        [(vec![int(2), text("A")], vec![text("A"), int(2), int(40)])]
    );
    assert_eq!(
        pairs(&table.updated),
        [(vec![int(1), text("A")], vec![text("A"), int(1), int(99)])]
    );

    // The other way round: the key takes 'a' and 'A' for one, so a key that
    // changed its case is the row it was, with another value in the column.
    // Each list is in the order of the key, which is not that of the bytes:
    // 'ab' before 'E', and 'b' before 'C'.
    let (first, second) = two(
        "CREATE TABLE r(k TEXT, v INTEGER, PRIMARY KEY (k COLLATE NOCASE)) WITHOUT ROWID;
         INSERT INTO r VALUES ('a', 10), ('b', 20), ('C', 30), ('d', 40);",
        "UPDATE r SET k = 'A' WHERE k = 'a';
         UPDATE r SET v = v + 1 WHERE k IN ('b', 'C');
         DELETE FROM r WHERE k = 'd';
         INSERT INTO r VALUES ('E', 50), ('ab', 60);",
    );
    let diff = first.diff(&second).unwrap();
    let table = only_table(&diff);
    assert_eq!(table.key, ["k"]);
    assert_eq!(table.deleted, [[text("d")]]);
    assert_eq!(
        pairs(&table.inserted),
        [
            (vec![text("ab")], vec![text("ab"), int(60)]),
            (vec![text("E")], vec![text("E"), int(50)])
        ]
    );
    assert_eq!(
        pairs(&table.updated),
        [
            (vec![text("A")], vec![text("A"), int(10)]),
            (vec![text("b")], vec![text("b"), int(21)]),
            (vec![text("C")], vec![text("C"), int(31)])
        ]
    );
}

#[test]
fn names_that_need_quotes_are_quoted() {
    let (first, second) = two(
        r#"CREATE TABLE "a ""b"" c"("select" INTEGER PRIMARY KEY, "two words", "x""y");
           INSERT INTO "a ""b"" c" VALUES (1, 'a', 'b');
           CREATE TABLE "order"("group" TEXT, "from" TEXT, PRIMARY KEY ("from", "group")) WITHOUT ROWID;
           INSERT INTO "order" VALUES ('g', 'f');"#,
        r#"UPDATE "a ""b"" c" SET "two words" = 'A', "x""y" = 'B';
           INSERT INTO "order" VALUES ('g2', 'f');"#,
    );
    let diff = first.diff(&second).unwrap();
    assert_eq!(diff.tables.len(), 2);
    assert_eq!(diff.tables[0].name, r#"a "b" c"#);
    assert_eq!(diff.tables[0].columns, ["select", "two words", r#"x"y"#]);
    assert_eq!(
        pairs(&diff.tables[0].updated),
        [(vec![int(1)], vec![int(1), text("A"), text("B")])]
    );
    assert_eq!(diff.tables[1].key, ["from", "group"]);
    assert_eq!(
        pairs(&diff.tables[1].inserted),
        [(vec![text("f"), text("g2")], vec![text("g2"), text("f")])]
    );
}

/// SQLite has a table for each pragma, `pragma_table_list` for one, and an
/// object of the database that has the name comes before it. What a diff asks
/// of a schema is nothing an object there can answer: with one of such a name
/// all four calls say what they do of the same database with it under
/// another, and no view is run.
#[test]
fn an_object_with_the_name_of_a_pragma_has_no_say_in_a_diff() {
    /// Comes where the names of the pragmas do among the tables.
    const OTHER: &str = "pragma_of_no_name";
    let run = Arc::new(AtomicUsize::new(0));
    let seen = Arc::clone(&run);
    let on_connect: ConnectHook = Arc::new(move |conn| {
        let seen = Arc::clone(&seen);
        conn.create_collation("counted", move |a, b| {
            seen.fetch_add(1, Ordering::Relaxed);
            a.cmp(b)
        })
    });
    let db = Db::new(Options { on_connect: Some(on_connect), ..Options::default() }).unwrap();
    let (_, start) = db
        .head()
        .apply(|tx| {
            tx.execute_batch(
                r#"CREATE TABLE r(v); INSERT INTO r VALUES (1), (2);
                   CREATE TABLE k(a COLLATE NOCASE, b, v, PRIMARY KEY (b DESC, a COLLATE BINARY))
                       WITHOUT ROWID;
                   INSERT INTO k VALUES ('x', 1, 1), ('X', 1, 2);
                   CREATE TABLE g(v, rowid INT AS (7), w AS (v) STORED);
                   INSERT INTO g VALUES (1);
                   CREATE TABLE "q""('x') é"("a""b" PRIMARY KEY, v) WITHOUT ROWID;
                   INSERT INTO "q""('x') é" VALUES (1, 1);
                   CREATE TABLE ""(v); INSERT INTO "" VALUES (1);
                   CREATE TABLE main(v); INSERT INTO main VALUES (1);
                   CREATE TABLE cased(v); INSERT INTO cased VALUES (1);
                   CREATE VIRTUAL TABLE f USING fts5(v); INSERT INTO f VALUES ('one');"#,
            )
        })
        .unwrap();
    let change = r#"UPDATE r SET v = 3 WHERE v = 2;
                    UPDATE k SET v = 3 WHERE v = 2;
                    UPDATE g SET v = 2;
                    UPDATE "q""('x') é" SET v = 2;
                    UPDATE "" SET v = 2;
                    UPDATE main SET v = 2;
                    ALTER TABLE cased RENAME TO other; ALTER TABLE other RENAME TO Cased;
                    INSERT INTO f VALUES ('two');"#;
    // What each says is that `r` is a virtual table, which no diff compares,
    // and that there is no other.
    let says = "SELECT 'main' AS schema, 'r' AS name, 'virtual' AS type, 0 AS wr \
                UNION ALL SELECT 'forklite_second', 'r', 'virtual', 0";
    let objects = [
        ("VIEW", format!("AS {says}")),
        ("VIEW", format!("AS SELECT * FROM ({says}) WHERE 'a' < 'b' COLLATE counted")),
        ("TABLE", format!("AS {says}")),
        ("VIRTUAL TABLE", "USING fts5(schema, name, type, wr)".to_owned()),
    ];
    let answers = |name: &str, (kind, says): &(&str, String), first: bool, second: bool| {
        let make = format!("CREATE {kind} {name} {says};");
        let kind = kind.trim_start_matches("VIRTUAL ");
        let (before, after) = match (first, second) {
            (true, true) => (make, String::new()),
            (true, false) => (make, format!("DROP {kind} {name};")),
            _ => (String::new(), make),
        };
        let (_, base) = start.apply(|tx| tx.execute_batch(&before)).unwrap();
        let (_, changed) = base.apply(|tx| tx.execute_batch(&format!("{after} {change}"))).unwrap();
        let diff = base.diff(&changed);
        if name == OTHER {
            let tables = diff.as_ref().unwrap().tables.iter().map(|table| table.name.as_str());
            let own = tables.filter(|table| !table.starts_with("f_") && !table.starts_with(OTHER));
            assert_eq!(own.collect::<Vec<_>>(), ["", "Cased", "g", "k", "main", "q\"('x') é", "r"]);
        }
        let limits = PreviewLimits::default();
        format!(
            "{diff:?}\n{:?}\n{:?}\n{:?}",
            base.diff_summary(&changed),
            base.diff_preview(&changed, &limits),
            base.diff_coverage(&changed),
        )
    };
    let mut wrong = Vec::new();
    for object in &objects {
        for (first, second) in [(true, true), (true, false), (false, true)] {
            let expected = answers(OTHER, object, first, second);
            for pragma in ["table_list", "table_info", "table_xinfo", "index_list", "index_xinfo"] {
                let name = format!("pragma_{pragma}");
                if answers(&name, object, first, second) != expected.replace(OTHER, &name) {
                    wrong.push(format!("{} {name}, in {first} {second}", object.0));
                }
            }
        }
    }
    let run = run.load(Ordering::Relaxed);
    assert!(
        wrong.is_empty() && run == 0,
        "a view was run {run} times, and another answer with {wrong:#?}"
    );
}

#[test]
fn a_value_on_overflow_pages_that_kept_its_length_has_changed() {
    let (first, second) = two(
        "CREATE TABLE t(id INTEGER PRIMARY KEY, pad TEXT);
         INSERT INTO t VALUES (1, hex(zeroblob(20000))), (2, hex(zeroblob(20000)));",
        "UPDATE t SET pad = replace(pad, '0', '7') WHERE id = 2;",
    );
    let diff = first.diff(&second).unwrap();
    let table = only_table(&diff);
    assert_eq!(table.updated.len(), 1);
    assert_eq!(table.updated[0].key, [int(2)]);
    assert_eq!(table.updated[0].values[1], text(&"7".repeat(40_000)));
}

#[test]
fn the_counter_of_an_autoincrement_table_is_a_row_like_any_other() {
    let (first, second) = two(
        "CREATE TABLE t(id INTEGER PRIMARY KEY AUTOINCREMENT, v); INSERT INTO t(v) VALUES ('a');",
        "INSERT INTO t(v) VALUES ('b'); DELETE FROM t WHERE v = 'b';",
    );
    let diff = first.diff(&second).unwrap();
    let table = only_table(&diff);
    assert_eq!(table.name, "sqlite_sequence");
    assert_eq!(pairs(&table.updated), [(vec![int(1)], vec![text("t"), int(2)])]);
}

#[test]
fn snapshots_of_two_databases_are_compared_like_any_two() {
    let make = |v: &str| {
        let db = Db::new(Options::default()).unwrap();
        let sql =
            format!("CREATE TABLE t(id INTEGER PRIMARY KEY, v); INSERT INTO t VALUES (1, '{v}')");
        db.head().apply(|tx| tx.execute_batch(&sql)).unwrap().1
    };
    let (first, second, third) = (make("a"), make("b"), make("a"));
    let diff = first.diff(&second).unwrap();
    assert_eq!(pairs(&only_table(&diff).updated), [(vec![int(1)], vec![int(1), text("b")])]);
    // The same rows in pages that are not shared.
    assert!(!first.ptr_eq(&third));
    assert!(first.diff(&third).unwrap().is_empty());
}

#[test]
fn snapshots_of_two_text_encodings_are_not_compared() {
    let import = |encoding: &str| {
        let mut stock = Connection::open_in_memory().unwrap();
        stock
            .execute_batch(&format!(
                "PRAGMA encoding = '{encoding}';
                 CREATE TABLE t(id INTEGER PRIMARY KEY, v TEXT);
                 INSERT INTO t VALUES (1, 'same');"
            ))
            .unwrap();
        let said: String = stock.query_row("PRAGMA encoding", [], |row| row.get(0)).unwrap();
        assert_eq!(said, encoding);
        let image = stock.serialize("main").unwrap().to_vec();
        Db::import_bytes(&image, Options::default()).unwrap().head()
    };
    let (utf8, utf16, utf16_too) = (import("UTF-8"), import("UTF-16le"), import("UTF-16le"));
    // SQLite attaches no database of another encoding, and says so.
    for (first, second) in [(&utf8, &utf16), (&utf16, &utf8)] {
        let Err(Error::Sqlite(why)) = first.diff(second) else {
            panic!("databases of two encodings were compared")
        };
        assert!(why.to_string().contains("same text encoding"), "{why}");
    }
    // Two of one encoding, whichever it is, are compared.
    assert!(utf16.diff(&utf16_too).unwrap().is_empty());
    let (_, changed) = utf16_too.apply(|tx| tx.execute("UPDATE t SET v = 'other'", [])).unwrap();
    let diff = utf16.diff(&changed).unwrap();
    assert_eq!(pairs(&only_table(&diff).updated), [(vec![int(1)], vec![int(1), text("other")])]);

    // Nor does it take two databases. One with no table has no encoding
    // yet, and each fork of it may choose one before its first table.
    let db = Db::new(Options::default()).unwrap();
    let fork_in = |encoding: &str| {
        let fork = db.fork().unwrap();
        fork.conn()
            .execute_batch(&format!(
                "PRAGMA encoding = '{encoding}';
                 CREATE TABLE t(id INTEGER PRIMARY KEY, v TEXT);
                 INSERT INTO t VALUES (1, 'same');"
            ))
            .unwrap();
        let said: String = fork.conn().query_row("PRAGMA encoding", [], |r| r.get(0)).unwrap();
        assert_eq!(said, encoding);
        fork.into_snapshot().unwrap()
    };
    let (one, other) = (fork_in("UTF-8"), fork_in("UTF-16le"));
    let Err(Error::Sqlite(why)) = one.diff(&other) else {
        panic!("two forks of one database, of two encodings, were compared")
    };
    assert!(why.to_string().contains("same text encoding"), "{why}");
    // A snapshot with no table has no encoding. As the second of the two it
    // is attached to any database. As the first it is what the connection
    // opens, which then takes UTF-8 before the second is attached.
    let empty = db.head();
    for with_tables in [&one, &other] {
        let gone = with_tables.diff(&empty).unwrap();
        assert_eq!((gone.schema_removed.len(), gone.tables.len()), (1, 0));
    }
    let made = empty.diff(&one).unwrap();
    assert_eq!((made.schema_added.len(), made.tables.len()), (1, 1));
    let Err(Error::Sqlite(why)) = empty.diff(&other) else {
        panic!("an empty snapshot was compared with one that is not UTF-8")
    };
    assert!(why.to_string().contains("same text encoding"), "{why}");
}

#[test]
fn a_snapshot_does_not_differ_from_itself_and_a_diff_changes_nothing() {
    let (first, second) = two(
        "CREATE TABLE t(id INTEGER PRIMARY KEY, v); INSERT INTO t VALUES (1, 'a');",
        "INSERT INTO t VALUES (2, 'b');",
    );
    assert!(first.diff(&first).unwrap().is_empty());
    assert!(first.diff(&first.clone()).unwrap().is_empty());
    // A transaction that wrote nothing gives the pages it was given.
    let (_, idle) =
        second.apply(|tx| tx.query_row("SELECT count(*) FROM t", [], |_| Ok(()))).unwrap();
    assert!(second.diff(&idle).unwrap().is_empty());

    let before = (first.export_bytes(), second.export_bytes());
    let once = first.diff(&second).unwrap();
    assert_eq!(first.diff(&second).unwrap(), once);
    assert_eq!((first.export_bytes(), second.export_bytes()), before);
    let seen: i64 =
        second.read(|c| c.query_row("SELECT count(*) FROM t", [], |r| r.get(0))).unwrap();
    assert_eq!(seen, 2);
}
