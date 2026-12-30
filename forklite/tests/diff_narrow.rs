//! A diff that leaves alone the tables that cannot have changed, against
//! the diff that reads every table.
//!
//! `Snapshot::diff_narrow` does not read a table whose row of the schema and
//! whose root are the same in both snapshots, and of whose pages in the
//! first, overflow pages included, none is among those the two do not share.
//! This file holds it to `Snapshot::diff`, which reads every table: the two give
//! one answer, as a whole result and with its refusals, in both orders of
//! the two snapshots, on a snapshot and its child and on any two of a tree.
//! They are not one where only the reading of a row meets something, and the
//! last test here holds one such case as it is.
//!
//! The trees are of tables of three shapes, with and without an index, in
//! databases of every page size and of the three modes of auto-vacuum, half
//! of them under a page quota, where a page written with what it holds
//! stays shared. They
//! grow by what moves pages without changing rows, and rows without moving
//! pages: a value on overflow pages overwritten at its length, where SQLite
//! writes the overflow page and not the leaf; values that gain and lose
//! overflow pages; ranges deleted; `REINDEX`; an index made and dropped;
//! `VACUUM`; a column added; tables made and dropped.
//!
//! With them goes a count of the tables that were read. Without it a diff
//! that always reads everything would pass.

mod seeds;

use std::sync::Arc;
use std::sync::atomic::{AtomicBool, Ordering};

use forklite::rusqlite::limits::Limit;
use forklite::rusqlite::{Connection, Transaction, params};
use forklite::{ConnectHook, Db, DiffReading, Options, Snapshot};

/// SplitMix64, as in `common`. Deterministic, so a failing seed reproduces.
struct Rng(u64);

impl Rng {
    fn next(&mut self) -> u64 {
        self.0 = self.0.wrapping_add(0x9E37_79B9_7F4A_7C15);
        let mut z = self.0;
        z = (z ^ (z >> 30)).wrapping_mul(0xBF58_476D_1CE4_E5B9);
        z = (z ^ (z >> 27)).wrapping_mul(0x94D0_49BB_1331_11EB);
        z ^ (z >> 31)
    }

    fn below(&mut self, n: u64) -> u64 {
        self.next() % n
    }

    fn chance(&mut self, percent: u64) -> bool {
        self.below(100) < percent
    }
}

const PAGE_SIZES: [u64; 6] = [512, 1024, 4096, 8192, 32_768, 65_536];

fn bytes(rng: &mut Rng, len: u64) -> Vec<u8> {
    (0..len).map(|_| rng.next().to_le_bytes()[0]).collect()
}

/// A value: mostly short, now and then of several overflow pages.
fn value(rng: &mut Rng, page_size: u64) -> Vec<u8> {
    let len = if rng.chance(12) { page_size + rng.below(3 * page_size) } else { rng.below(120) };
    bytes(rng, len)
}

/// Makes table `t<n>` in one of three shapes, with `rows` rows under the
/// keys 1 to `rows`. Every shape has the columns `k`, `a` and `b`.
fn create(conn: &Connection, rng: &mut Rng, n: u64, rows: u64, page_size: u64) {
    let shape = match n % 3 {
        0 => "k INTEGER PRIMARY KEY, a, b",
        1 => "k INTEGER, a, b",
        _ => "k INTEGER PRIMARY KEY, a, b) WITHOUT ROWID --",
    };
    conn.execute_batch(&format!("CREATE TABLE t{n}({shape})")).unwrap();
    if rng.chance(50) {
        conn.execute_batch(&format!("CREATE INDEX i{n} ON t{n}(a)")).unwrap();
    }
    let mut insert = conn.prepare(&format!("INSERT INTO t{n}(k, a, b) VALUES (?, ?, ?)")).unwrap();
    for k in 1..=rows {
        insert.execute(params![k as i64, rng.below(1000) as i64, value(rng, page_size)]).unwrap();
    }
}

fn tables(conn: &Connection) -> Vec<String> {
    let mut stmt = conn
        .prepare("SELECT name FROM sqlite_schema WHERE type = 'table' AND name GLOB 't[0-9]*'")
        .unwrap();
    stmt.query_map([], |row| row.get(0)).unwrap().map(Result::unwrap).collect()
}

/// A key of `table`, of a row with a value on overflow pages when `long`
/// and the table has one.
fn a_key(conn: &Connection, rng: &mut Rng, table: &str, long: u64) -> Option<i64> {
    let keys = |least: i64| -> Vec<i64> {
        let mut stmt =
            conn.prepare(&format!("SELECT k FROM {table} WHERE length(b) >= ?1")).unwrap();
        stmt.query_map([least], |row| row.get(0)).unwrap().map(Result::unwrap).collect()
    };
    let mut found = keys(long as i64);
    if found.is_empty() {
        found = keys(0);
    }
    (!found.is_empty()).then(|| found[rng.below(found.len() as u64) as usize])
}

/// One statement of those the trees grow by. One that SQLite refuses, a
/// column that is there already, changes nothing.
fn write(conn: &Connection, rng: &mut Rng, page_size: u64) {
    let all = tables(conn);
    let table = all[rng.below(all.len() as u64) as usize].clone();
    let set_b = |k: i64, b: &[u8]| {
        conn.execute(&format!("UPDATE {table} SET b = ?2 WHERE k = ?1"), params![k, b]).unwrap();
    };
    match rng.below(16) {
        // A value overwritten at its length, in its last bytes alone: where
        // it is long, that is on an overflow page, and its leaf is as it was.
        0..=2 => {
            let Some(k) = a_key(conn, rng, &table, page_size) else { return };
            let mut b: Vec<u8> = conn
                .query_row(&format!("SELECT b FROM {table} WHERE k = ?1"), [k], |row| row.get(0))
                .unwrap();
            if let Some(last) = b.last_mut() {
                *last = last.wrapping_add(1);
            }
            set_b(k, &b);
        }
        // Overwritten whole, at its length.
        3 => {
            let Some(k) = a_key(conn, rng, &table, page_size) else { return };
            let len: i64 = conn
                .query_row(&format!("SELECT length(b) FROM {table} WHERE k = ?1"), [k], |row| {
                    row.get(0)
                })
                .unwrap();
            set_b(k, &bytes(rng, len as u64));
        }
        // A value that gains overflow pages, and one that loses them.
        4 => {
            let Some(k) = a_key(conn, rng, &table, 0) else { return };
            let len = page_size + rng.below(3 * page_size);
            set_b(k, &bytes(rng, len));
        }
        5 => {
            let Some(k) = a_key(conn, rng, &table, page_size) else { return };
            let len = rng.below(40);
            set_b(k, &bytes(rng, len));
        }
        6 => {
            let from = rng.below(200) as i64;
            let to = from + rng.below(40) as i64;
            conn.execute(&format!("DELETE FROM {table} WHERE k BETWEEN ?1 AND ?2"), [from, to])
                .unwrap();
        }
        7 => {
            let next: i64 = conn
                .query_row(&format!("SELECT coalesce(max(k), 0) + 1 FROM {table}"), [], |row| {
                    row.get(0)
                })
                .unwrap();
            for k in next..next + 1 + rng.below(30) as i64 {
                conn.execute(
                    &format!("INSERT INTO {table}(k, a, b) VALUES (?, ?, ?)"),
                    params![k, rng.below(1000) as i64, value(rng, page_size)],
                )
                .unwrap();
            }
        }
        8 => {
            let sql =
                if rng.chance(50) { "REINDEX".to_owned() } else { format!("REINDEX {table}") };
            conn.execute_batch(&sql).unwrap();
        }
        9 => {
            let column = if rng.chance(50) { "a" } else { "b" };
            conn.execute_batch(&format!(
                "CREATE INDEX IF NOT EXISTS x{table} ON {table}({column})"
            ))
            .unwrap();
        }
        10 => conn.execute_batch(&format!("DROP INDEX IF EXISTS x{table}")).unwrap(),
        11 => {
            let added = format!("ALTER TABLE {table} ADD COLUMN c{} DEFAULT 7", rng.below(3));
            let _ = conn.execute_batch(&added);
        }
        12 => {
            let n = 100 + rng.below(4);
            if all.contains(&format!("t{n}")) {
                conn.execute_batch(&format!("DROP TABLE t{n}")).unwrap();
            } else {
                let rows = rng.below(40);
                create(conn, rng, n, rows, page_size);
            }
        }
        // A row written with what it holds, and one changed in a short value.
        13 => {
            let Some(k) = a_key(conn, rng, &table, 0) else { return };
            conn.execute(&format!("UPDATE {table} SET a = a WHERE k = ?1"), [k]).unwrap();
        }
        _ => {
            let Some(k) = a_key(conn, rng, &table, 0) else { return };
            conn.execute(&format!("UPDATE {table} SET a = a + 1 WHERE k = ?1"), [k]).unwrap();
        }
    }
}

/// What the diffs of one run read.
#[derive(Default)]
struct Tally {
    pairs: u64,
    mapped: u64,
    read: u64,
    left_alone: u64,
}

/// The diff from `first` to `second` that leaves tables alone gives what the
/// one that reads every table gives. Gives what it read.
fn agree(what: &str, first: &Snapshot, second: &Snapshot, tally: &mut Tally) -> DiffReading {
    let narrowed = first.diff_narrow(second);
    let whole = first.diff(second);
    match (narrowed, whole) {
        (Ok((narrowed, reading)), Ok(whole)) => {
            assert_eq!(narrowed, whole, "{what}");
            assert!(narrowed.tables.len() as u64 <= reading.tables_read, "{what}");
            tally.pairs += 1;
            tally.mapped += u64::from(reading.mapped);
            tally.read += reading.tables_read;
            tally.left_alone += reading.tables_left_alone;
            reading
        }
        (Err(narrowed), Err(whole)) => {
            assert_eq!(narrowed.to_string(), whole.to_string(), "{what}");
            DiffReading::default()
        }
        (narrowed, whole) => panic!("{what}: {narrowed:?}, and with every table read {whole:?}"),
    }
}

/// A tree of `steps` snapshots from one of a database of the page size and
/// the auto-vacuum the seed chooses, each compared with its parent and with
/// one other, both ways. Gives the page size.
fn explore(seed: u64, steps: u64, tally: &mut Tally) -> u64 {
    let mut rng = Rng(seed);
    let page_size = PAGE_SIZES[rng.below(PAGE_SIZES.len() as u64) as usize];
    let auto_vacuum = rng.below(3);
    // Under a page quota a page written with what it holds stays shared.
    let quota_pages = (seed % 2 == 1).then_some(1 << 20);
    let db = Db::new(Options { quota_pages, ..Options::default() }).unwrap();
    let fork = db.fork().unwrap();
    fork.conn()
        .execute_batch(&format!("PRAGMA page_size={page_size}; PRAGMA auto_vacuum={auto_vacuum}"))
        .unwrap();
    for n in 0..3 + rng.below(4) {
        let rows = 20 + rng.below(200);
        create(fork.conn(), &mut rng, n, rows, page_size);
    }
    let mut nodes = vec![fork.into_snapshot().unwrap()];
    assert_eq!(nodes[0].sqlite_page_size().unwrap(), Some(page_size as u32));
    for step in 0..steps {
        let parent = rng.below(nodes.len() as u64) as usize;
        let writes = 1 + rng.below(3);
        let snapshot = if rng.chance(50) {
            // One transaction on a pooled connection.
            let work = |tx: &Transaction<'_>| {
                (0..writes).for_each(|_| write(tx, &mut rng, page_size));
                Ok(())
            };
            nodes[parent].apply(work).unwrap().1
        } else {
            let fork = nodes[parent].fork().unwrap();
            (0..writes).for_each(|_| write(fork.conn(), &mut rng, page_size));
            if rng.chance(10) {
                fork.conn().execute_batch("VACUUM").unwrap();
            } else if rng.chance(10) {
                fork.conn().execute_batch("PRAGMA incremental_vacuum").unwrap();
            }
            fork.into_snapshot().unwrap()
        };
        nodes.push(snapshot);
        let child = nodes.len() - 1;
        let other = rng.below(nodes.len() as u64) as usize;
        for (from, to) in [(parent, child), (child, parent), (other, child), (child, other)] {
            let what = format!("seed {seed}, step {step}, from snapshot {from} to {to}");
            agree(&what, &nodes[from], &nodes[to], tally);
        }
    }
    page_size
}

#[test]
fn the_diff_that_leaves_tables_alone_is_the_diff_that_reads_them_all() {
    let mut tally = Tally::default();
    for seed in 0..12 {
        explore(seed, 25, &mut tally);
    }
    // Most pairs are a snapshot and its child, which differ in one to three
    // statements, and a database has three tables at the least.
    assert!(tally.mapped * 2 > tally.pairs, "{} of {} pairs", tally.mapped, tally.pairs);
    assert!(
        tally.left_alone * 3 > tally.read,
        "{} tables left alone and {} read",
        tally.left_alone,
        tally.read
    );
}

/// The long run: 64 seeds over all cores. `FORKLITE_FIRST_SEED` names
/// another first seed, as for `differential.rs`.
#[test]
#[ignore = "takes a minute; run explicitly"]
fn many_trees() {
    let first = seeds::first_seed(5_000);
    seeds::on_each_seed(first, |seed| {
        let mut tally = Tally::default();
        let page_size = explore(seed, 80, &mut tally);
        // A granule is 4 KiB, and holds the pages of several small tables
        // where a page is smaller.
        assert!(tally.left_alone > 0 || page_size < 4096, "seed {seed}: no table was left alone");
    });
}

// ---------------------------------------------------------------------
// By hand.

/// Five tables of the three shapes, each of some hundred pages, so that no
/// two of them have a page in one granule but where one ends.
const FIVE: &str = "CREATE TABLE t0(k INTEGER PRIMARY KEY, a, b);
     CREATE TABLE t1(k INTEGER, a, b);
     CREATE TABLE t2(k INTEGER PRIMARY KEY, a, b) WITHOUT ROWID;
     CREATE TABLE t3(k INTEGER PRIMARY KEY, a, b);
     CREATE TABLE t4(k INTEGER PRIMARY KEY, a, b);
     CREATE INDEX i3 ON t3(a);
     WITH n(k) AS (SELECT 1 UNION ALL SELECT k + 1 FROM n WHERE k < 400)
     INSERT INTO t0 SELECT k, k % 7, hex(zeroblob(400 + k % 50)) FROM n;
     INSERT INTO t1 SELECT * FROM t0;
     INSERT INTO t2 SELECT * FROM t0;
     INSERT INTO t3 SELECT * FROM t0;
     INSERT INTO t4 SELECT * FROM t0;
     UPDATE t4 SET b = hex(zeroblob(9000)) WHERE k % 100 = 0;";

fn with(opts: Options, setup: &str, change: &str) -> (Snapshot, Snapshot) {
    let db = Db::new(opts).unwrap();
    let (_, first) = db.head().apply(|tx| tx.execute_batch(setup)).unwrap();
    let (_, second) = first.apply(|tx| tx.execute_batch(change)).unwrap();
    (first, second)
}

fn two(setup: &str, change: &str) -> (Snapshot, Snapshot) {
    with(Options::default(), setup, change)
}

/// What a diff from the first to the second reads. The one back is held
/// to the diff that reads every table too.
fn read_of((first, second): &(Snapshot, Snapshot)) -> (u64, u64) {
    let mut tally = Tally::default();
    let there = agree("there", first, second, &mut tally);
    agree("back", second, first, &mut tally);
    (there.tables_read, there.tables_left_alone)
}

#[test]
fn a_table_is_read_only_when_a_page_of_it_changed() {
    for (changed, change) in [
        (1, "UPDATE t0 SET a = a + 1 WHERE k = 200"),
        (1, "DELETE FROM t1 WHERE k BETWEEN 100 AND 300"),
        (1, "UPDATE t2 SET b = 'short' WHERE k = 17"),
        (1, "INSERT INTO t3 VALUES (401, 1, 'new')"),
        (2, "UPDATE t0 SET a = 0 WHERE k = 1; UPDATE t4 SET a = 0 WHERE k = 400"),
        (
            5,
            "UPDATE t0 SET a = 9; UPDATE t1 SET a = 9; UPDATE t2 SET a = 9; UPDATE t3 SET a = 9;
             UPDATE t4 SET a = 9",
        ),
    ] {
        let both = two(FIVE, change);
        assert_eq!(read_of(&both), (changed, 5 - changed), "{change}");
        assert_eq!(both.0.diff(&both.1).unwrap().tables.len() as u64, changed, "{change}");
    }
}

/// SQLite writes a value of the same length over the old one, and where
/// only bytes on an overflow page differ it writes that page alone: the
/// leaf that holds the row is shared by the two snapshots.
#[test]
fn a_table_is_read_when_only_an_overflow_page_of_it_changed() {
    let change = "UPDATE t4 SET b = substr(b, 1, 17999) || 'F' WHERE k = 300";
    let both = two(FIVE, change);
    assert_eq!(read_of(&both), (1, 4));
    let diff = both.0.diff(&both.1).unwrap();
    assert_eq!((diff.tables[0].name.as_str(), diff.tables[0].updated.len()), ("t4", 1));
    // No leaf of the table was written: six pages are not shared, the first
    // of the file and that of the overflow chain among them, and the table
    // has dozens of leaves.
    assert!(both.0.pages_not_shared_with(&both.1) <= 3, "the leaf was written");
}

#[test]
fn what_moves_no_row_of_a_table_reads_at_most_that_table() {
    for (read, change) in [
        // An index is not the table: its pages are its own.
        (0, "REINDEX t3"),
        (0, "CREATE INDEX i0 ON t0(a)"),
        (0, "DROP INDEX i3"),
        (0, "CREATE VIEW w AS SELECT 1"),
        // A table that is new, and one whose statement changed, are given
        // whole, as they were.
        (1, "CREATE TABLE new(v)"),
        (1, "ALTER TABLE t0 ADD COLUMN c DEFAULT 1"),
    ] {
        let both = two(FIVE, change);
        let tables = if change.contains("new") { 6 } else { 5 };
        assert_eq!(read_of(&both), (read, tables - read), "{change}");
    }
}

/// A table that was dropped and made again under its statement has the same
/// row of the schema, and can have its root where it was.
#[test]
fn a_table_made_again_under_its_statement_is_read() {
    let again = "DROP TABLE t4; CREATE TABLE t4(k INTEGER PRIMARY KEY, a, b);
                 INSERT INTO t4 VALUES (1, 2, 3)";
    let both = two(FIVE, again);
    let (read, _) = read_of(&both);
    assert!(read >= 1);
    let diff = both.0.diff(&both.1).unwrap();
    assert_eq!((diff.tables[0].deleted.len(), diff.tables[0].updated.len()), (399, 1));
}

/// A table that is dropped leaves its last page as it was, on the free
/// list. Made again under its statement it has the row of the schema it had
/// and another root, and none of the pages it had was written.
#[test]
fn a_table_made_again_at_another_root_is_read() {
    let small = "CREATE TABLE s1(v); CREATE TABLE s2(v); CREATE TABLE s3(v);
                 INSERT INTO s1 VALUES (1); INSERT INTO s2 VALUES (2); INSERT INTO s3 VALUES (3);";
    let again = "DROP TABLE s1; DROP TABLE s2; DROP TABLE s3; CREATE TABLE s3(v)";
    let both = two(&format!("{FIVE}{small}"), again);
    let root = |of: &Snapshot| -> i64 {
        let sql = "SELECT rootpage FROM sqlite_schema WHERE name = 's3'";
        of.read(|conn| conn.query_row(sql, [], |row| row.get(0))).unwrap()
    };
    assert_ne!(root(&both.0), root(&both.1));
    assert_eq!(read_of(&both), (1, 5));
    let diff = both.0.diff(&both.1).unwrap();
    assert_eq!((diff.tables[0].name.as_str(), diff.tables[0].deleted.len()), ("s3", 1));
}

/// With auto-vacuum SQLite keeps the roots together at the start of the
/// file: when a table is dropped, the table with the last root is moved to
/// where that one was. The page it had holds what it held, and what is
/// written to the table after is written to the new one. Under a page quota
/// a page that is written with what it holds stays shared, so no page the
/// table had in the first snapshot is among those that changed.
#[test]
fn a_table_whose_root_was_moved_is_read() {
    let db = Db::new(Options { quota_pages: Some(10_000), ..Options::default() }).unwrap();
    let fork = db.fork().unwrap();
    let last = "CREATE TABLE last(v); INSERT INTO last VALUES (1);";
    fork.conn().execute_batch(&format!("PRAGMA auto_vacuum=INCREMENTAL; {FIVE}{last}")).unwrap();
    let first = fork.into_snapshot().unwrap();
    let moved = "DROP TABLE t4; INSERT INTO last VALUES (2)";
    let second = first.apply(|tx| tx.execute_batch(moved)).unwrap().1;
    let root = |of: &Snapshot| -> i64 {
        let sql = "SELECT rootpage FROM sqlite_schema WHERE name = 'last'";
        of.read(|conn| conn.query_row(sql, [], |row| row.get(0))).unwrap()
    };
    assert_ne!(root(&first), root(&second));
    let was = usize::try_from(root(&first) - 1).unwrap() * 4096;
    let page = |of: &Snapshot| of.export_bytes()[was..was + 4096].to_vec();
    assert_eq!(page(&first), page(&second), "the page the table had was written");
    let both = (first, second);
    assert_eq!(read_of(&both), (1, 4));
    let diff = both.0.diff(&both.1).unwrap();
    assert_eq!((diff.tables[0].name.as_str(), diff.tables[0].inserted.len()), ("last", 1));
}

/// Everything is read where nothing says which pages are whose: with
/// `VACUUM`, which writes every page; between two databases; between two
/// loads of one image; between two page sizes.
#[test]
fn every_table_is_read_where_the_two_share_nothing() {
    let unmapped = |both: &(Snapshot, Snapshot)| {
        let (_, reading) = both.0.diff_narrow(&both.1).unwrap();
        assert!(!reading.mapped);
        assert_eq!(read_of(both), (5, 0));
    };
    let (first, second) = two(FIVE, "UPDATE t0 SET a = a + 1 WHERE k = 200");
    let vacuumed = {
        let fork = second.fork().unwrap();
        fork.conn().execute_batch("VACUUM").unwrap();
        fork.into_snapshot().unwrap()
    };
    unmapped(&(first.clone(), vacuumed));
    let (other, _) = two(FIVE, "SELECT 1");
    unmapped(&(first.clone(), other));
    let load = || Db::import_bytes(&first.export_bytes(), Options::default()).unwrap().head();
    unmapped(&(load(), load()));
    let resized = {
        let fork = second.fork().unwrap();
        fork.conn().execute_batch("PRAGMA page_size=8192; VACUUM").unwrap();
        fork.into_snapshot().unwrap()
    };
    assert_eq!(resized.sqlite_page_size().unwrap(), Some(8192));
    unmapped(&(first, resized));
}

/// `dbstat` is the name of a table like any other where the database has
/// one, and that table is then what a query of it would read.
#[test]
fn a_database_with_an_object_called_dbstat_is_read_whole() {
    for named in [
        "CREATE TABLE dbstat(name, pageno)",
        // One that says of every table where its root is, and of no other
        // page.
        "CREATE TABLE dbstat(name, pageno);
         INSERT INTO dbstat SELECT name, rootpage FROM sqlite_schema WHERE type = 'table'",
        "CREATE TABLE DbStat(name, pageno); INSERT INTO DbStat VALUES ('t0', 1)",
        "CREATE VIEW dbstat AS SELECT 't9' AS name, 1 AS pageno",
    ] {
        let both = two(&format!("{FIVE}{named}"), "UPDATE t0 SET a = a + 1 WHERE k = 200");
        let (read, alone) = read_of(&both);
        assert_eq!(alone, 0, "{named}");
        assert!(read >= 5, "{named}");
        assert_eq!(both.0.diff(&both.1).unwrap().tables.len(), 1, "{named}");
    }
}

/// A table of more values to a row than SQLite gives a result fails every
/// diff that compares it, and one that would leave it alone too.
#[test]
fn a_table_that_fails_a_diff_fails_it_when_its_rows_are_not_read() {
    let columns: Vec<String> = (0..2000).map(|n| format!("c{n}")).collect();
    let setup = format!("{FIVE}CREATE TABLE wide({})", columns.join(", "));
    let (first, second) = two(&setup, "UPDATE t0 SET a = a + 1 WHERE k = 200");
    let failed = first.diff(&second).unwrap_err().to_string();
    assert!(failed.contains("too many columns"), "{failed}");
    let mut tally = Tally::default();
    agree("a wide table", &first, &second, &mut tally);
    agree("a wide table, back", &second, &first, &mut tally);
    assert_eq!(tally.pairs, 0);
}

/// What `on_connect` writes is in the first database of the connection that
/// compares, and in no snapshot: a diff has it in its answer. The pages the
/// two snapshots share say nothing of it, so every table is read. Found by
/// the second review of this file.
#[test]
fn every_table_is_read_where_the_hook_wrote_to_the_first() {
    for (what, written) in [
        ("committed", "UPDATE t1 SET a = 99 WHERE k = 5"),
        ("in a transaction left open", "BEGIN; UPDATE t1 SET a = 99 WHERE k = 5"),
        // No transaction: the statement has given a row and is not over.
        ("by a statement left running", "UPDATE t1 SET a = 99 WHERE k = 5 RETURNING k"),
    ] {
        let image = two(FIVE, "SELECT 1").0.export_bytes();
        let writes = Arc::new(AtomicBool::new(false));
        let asked = Arc::clone(&writes);
        let hook: ConnectHook = Arc::new(move |conn| {
            if !asked.load(Ordering::Relaxed) {
                return Ok(());
            }
            if !written.contains("RETURNING") {
                return conn.execute_batch(written);
            }
            // The statement stays in the cache of the connection, and its
            // rows are never asked for again.
            let mut stmt = conn.prepare_cached(written)?;
            let mut rows = stmt.query([])?;
            rows.next()?;
            std::mem::forget(rows);
            Ok(())
        });
        let opts = Options { on_connect: Some(hook), pool_size: 0, ..Options::default() };
        let first = Db::import_bytes(&image, opts).unwrap().head();
        let change = "UPDATE t0 SET a = a + 1 WHERE k = 200";
        let second = first.apply(|tx| tx.execute_batch(change)).unwrap().1;
        writes.store(true, Ordering::Relaxed);
        let whole = first.diff(&second).unwrap();
        let names: Vec<&str> = whole.tables.iter().map(|table| table.name.as_str()).collect();
        assert_eq!(names, ["t0", "t1"], "{what}");
        let (narrowed, reading) = first.diff_narrow(&second).unwrap();
        assert_eq!(narrowed, whole, "{what}");
        assert_eq!((reading.tables_read, reading.tables_left_alone), (5, 0), "{what}");
    }
}

/// Where the two are not one answer. A limit on the length of a value that
/// `on_connect` set is met when a row is read, and by no statement that is
/// only compiled: the diff that reads every table fails at a table that did
/// not change, and the one that leaves it alone answers. Found by the review
/// of this file, and kept so that it is not forgotten.
#[test]
fn a_limit_that_only_a_row_meets_is_not_met_in_a_table_left_alone() {
    let image = two(FIVE, "SELECT 1").0.export_bytes();
    let hook: ConnectHook = Arc::new(|conn| {
        conn.set_limit(Limit::SQLITE_LIMIT_LENGTH, 1000)?;
        Ok(())
    });
    let opts = Options { on_connect: Some(hook), ..Options::default() };
    let first = Db::import_bytes(&image, opts).unwrap().head();
    let change = "UPDATE t0 SET a = a + 1 WHERE k = 200";
    let second = first.apply(|tx| tx.execute_batch(change)).unwrap().1;
    let (narrowed, reading) = first.diff_narrow(&second).unwrap();
    assert_eq!((reading.tables_read, reading.tables_left_alone), (1, 4));
    assert_eq!(narrowed.tables.len(), 1);
    let whole = first.diff(&second).unwrap_err().to_string();
    assert!(whole.contains("too big"), "{whole}");
}
