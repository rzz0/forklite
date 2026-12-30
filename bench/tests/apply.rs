//! Experiment B: a diff applied onto another database
//! (`bench/src/apply.rs`).
//!
//! The oracle is the branch itself. A diff of a base and a branch, applied
//! to a copy of the base, has to leave every row the branch has and no
//! other, whether the copy is a file that stock SQLite opened or another
//! snapshot. Two branches that wrote different rows have to come to one
//! database whichever is applied onto the other. And a refusal has to
//! leave the target as it was.

use std::collections::BTreeMap;
use std::path::PathBuf;
use std::sync::atomic::{AtomicU64, Ordering};

use forklite::rusqlite::types::Value;
use forklite::rusqlite::{self, Connection};
use forklite::{Db, Diff, Error, Options, Snapshot};
use forklite_bench::apply::{Applied, Change, Refused, apply, overlap};

const SCHEMA: &str = "
    CREATE TABLE item(id INTEGER PRIMARY KEY, name TEXT NOT NULL, qty INTEGER,
                      weight REAL, data BLOB, twice AS (qty * 2));
    CREATE INDEX item_name ON item(name);
    CREATE TABLE log(line TEXT, at);
    CREATE TABLE place(zone TEXT COLLATE NOCASE, x INTEGER, label TEXT,
                       PRIMARY KEY (zone, x)) WITHOUT ROWID;
    CREATE TABLE slot(id INTEGER PRIMARY KEY, pos INTEGER UNIQUE, v TEXT);
    CREATE TABLE counter(id INTEGER PRIMARY KEY AUTOINCREMENT, v TEXT);
";

/// SplitMix64: the same rows for the same seed, on every machine.
struct Rng(u64);

impl Rng {
    fn next(&mut self) -> u64 {
        self.0 = self.0.wrapping_add(0x9E37_79B9_7F4A_7C15);
        let mut z = self.0;
        z = (z ^ (z >> 30)).wrapping_mul(0xBF58_476D_1CE4_E5B9);
        z = (z ^ (z >> 27)).wrapping_mul(0x94D0_49BB_1331_11EB);
        z ^ (z >> 31)
    }

    fn below(&mut self, n: u64) -> i64 {
        i64::try_from(self.next() % n).unwrap()
    }

    fn value(&mut self) -> Value {
        match self.below(6) {
            0 => Value::Null,
            1 => Value::Integer(self.below(1000) - 500),
            2 => Value::Real(self.below(1000) as f64 / 8.0),
            3 => Value::Text(format!("t{}", self.below(50))),
            4 => Value::Text("é\0ü".repeat(usize::try_from(self.below(400)).unwrap())),
            _ => Value::Blob(
                self.next().to_le_bytes()[..usize::try_from(self.below(8)).unwrap()].to_vec(),
            ),
        }
    }
}

/// Which rows a branch may write. `All` writes any; the other two write
/// rows no branch of the other lane writes.
#[derive(Clone, Copy, PartialEq)]
enum Lane {
    All,
    Even,
    Odd,
}

impl Lane {
    /// A key of this lane.
    fn id(self, rng: &mut Rng) -> i64 {
        let id = rng.below(60);
        match self {
            Lane::All => id,
            Lane::Even => id * 2,
            Lane::Odd => id * 2 + 1,
        }
    }
}

/// `count` random writes of `lane`. Each is a statement that cannot fail.
fn write(tx: &Connection, rng: &mut Rng, lane: Lane, count: u64) -> rusqlite::Result<()> {
    const ZONES: [&str; 4] = ["a", "A", "b", "C"];
    for _ in 0..count {
        let id = lane.id(rng);
        let zone = ZONES[usize::try_from(rng.below(4)).unwrap()];
        let (v, w) = (rng.value(), rng.value());
        match rng.below(16) {
            0 | 1 => tx.execute(
                "INSERT OR IGNORE INTO item(id, name, qty, weight, data) VALUES (?1, 'n' || ?1, ?2, ?3, ?3)",
                (id, v, w),
            )?,
            2 => tx.execute("UPDATE item SET qty = ?2, data = ?3 WHERE id = ?1", (id, v, w))?,
            3 => tx.execute("DELETE FROM item WHERE id = ?1", [id])?,
            4 => tx.execute("INSERT OR IGNORE INTO log(rowid, line, at) VALUES (?1, ?2, ?3)", (id, v, w))?,
            5 => tx.execute("UPDATE log SET at = ?2 WHERE rowid = ?1", (id, v))?,
            6 => tx.execute("DELETE FROM log WHERE rowid = ?1", [id])?,
            7 | 8 => tx.execute("INSERT OR IGNORE INTO place VALUES (?1, ?2, ?3)", (zone, id, v))?,
            // The key is found whatever its case, and may change case.
            9 => tx.execute("UPDATE place SET label = ?3 WHERE zone = ?1 AND x = ?2", (zone, id, v))?,
            10 => tx.execute("UPDATE place SET zone = ?1 WHERE zone = ?1 AND x = ?2", (zone, id))?,
            11 => tx.execute("DELETE FROM place WHERE zone = ?1 AND x = ?2", (zone, id))?,
            // A position is its row's and no other's, in every lane.
            12 => tx.execute(
                "INSERT OR IGNORE INTO slot VALUES (?1, ?1 + 1000 * ?2, ?3)",
                (id, rng.below(5), v),
            )?,
            13 => tx.execute("UPDATE slot SET pos = ?1 + 1000 * ?2 WHERE id = ?1", (id, rng.below(5)))?,
            14 if lane == Lane::All => tx.execute("INSERT INTO counter(v) VALUES (?1)", [v])?,
            14 => tx.execute("INSERT OR IGNORE INTO counter(id, v) VALUES (?1, ?2)", (id, v))?,
            _ => tx.execute("DELETE FROM counter WHERE id = ?1", [id])?,
        };
    }
    Ok(())
}

/// A base with the schema and some rows.
fn base(seed: u64, schema: &str) -> Result<Snapshot, Error> {
    let db = Db::new(Options::default())?;
    let ((), base) = db.head().apply(|tx| {
        tx.execute_batch(schema)?;
        write(tx, &mut Rng(seed), Lane::All, 150)
    })?;
    Ok(base)
}

fn branch(of: &Snapshot, seed: u64, lane: Lane) -> Result<Snapshot, Error> {
    let mut rng = Rng(seed);
    let count = 1 + rng.next() % 80;
    Ok(of.apply(|tx| write(tx, &mut rng, lane, count))?.1)
}

/// Every row of every table, the rowid first where there is one, and what
/// `sqlite_sequence` counts for each name.
fn dump(conn: &Connection) -> rusqlite::Result<BTreeMap<String, Vec<String>>> {
    let names: Vec<String> = conn
        .prepare(
            "SELECT name FROM main.sqlite_schema WHERE type = 'table' AND name NOT LIKE 'sqlite_%'",
        )?
        .query_map([], |row| row.get(0))?
        .collect::<rusqlite::Result<_>>()?;
    let mut out = BTreeMap::new();
    let mut read = |name: &str, sql: &[String]| -> rusqlite::Result<()> {
        let mut stmt =
            sql.iter().find_map(|sql| conn.prepare(sql).ok()).expect("a table that reads");
        let width = stmt.column_count();
        let mut rows: Vec<String> = stmt
            .query_map([], |row| {
                let values: rusqlite::Result<Vec<Value>> =
                    (0..width).map(|at| row.get(at)).collect();
                Ok(format!("{:?}", values?))
            })?
            .collect::<rusqlite::Result<_>>()?;
        rows.sort();
        out.insert(name.to_owned(), rows);
        Ok(())
    };
    for name in names {
        let all = [
            format!("SELECT rowid, * FROM main.\"{name}\""),
            format!("SELECT * FROM main.\"{name}\""),
        ];
        read(&name, &all)?;
    }
    if conn.prepare("SELECT 1 FROM main.sqlite_sequence").is_ok() {
        read("sqlite_sequence", &["SELECT name, seq FROM main.sqlite_sequence".to_owned()])?;
    }
    Ok(out)
}

/// A file with what `snapshot` holds, opened by stock SQLite, and removed
/// when this is dropped.
struct OnDisk {
    conn: Connection,
    path: PathBuf,
}

impl OnDisk {
    fn new(snapshot: &Snapshot) -> Result<OnDisk, Error> {
        static NEXT: AtomicU64 = AtomicU64::new(0);
        let name = format!(
            "forklite-apply-{}-{}.db",
            std::process::id(),
            NEXT.fetch_add(1, Ordering::Relaxed)
        );
        let path = std::env::temp_dir().join(name);
        snapshot.export_file(&path)?;
        Ok(OnDisk { conn: Connection::open(&path)?, path })
    }
}

impl Drop for OnDisk {
    fn drop(&mut self) {
        for end in ["", "-journal", "-wal", "-shm"] {
            let mut path = self.path.clone().into_os_string();
            path.push(end);
            let _ = std::fs::remove_file(path);
        }
    }
}

/// `diff` applied onto `target`, as a snapshot.
fn onto(target: &Snapshot, diff: &Diff) -> Result<(Applied, Snapshot), Error> {
    target.apply(|tx| {
        apply(tx, diff).map_err(|e| rusqlite::Error::ToSqlConversionFailure(Box::new(e)))
    })
}

fn sound(conn: &Connection) -> rusqlite::Result<()> {
    let said: String = conn.query_row("PRAGMA integrity_check", [], |row| row.get(0))?;
    assert_eq!(said, "ok");
    Ok(())
}

#[test]
fn a_diff_applied_to_its_base_gives_the_branch() -> Result<(), Error> {
    let (mut rows, mut retried) = (0, 0);
    for seed in 0..120 {
        let base = base(seed, SCHEMA)?;
        let branch = branch(&base, seed ^ 0xB, Lane::All)?;
        let diff = base.diff(&branch)?;
        let expected = branch.read(dump)?;

        let disk = OnDisk::new(&base)?;
        let applied = apply(&disk.conn, &diff).unwrap_or_else(|e| panic!("seed {seed}: {e}"));
        assert!(disk.conn.is_autocommit(), "seed {seed}: the call left a transaction open");
        assert_eq!(dump(&disk.conn)?, expected, "seed {seed}, on disk");
        sound(&disk.conn)?;

        let (again, result) = onto(&base, &diff)?;
        assert_eq!(again, applied, "seed {seed}");
        assert_eq!(result.read(dump)?, expected, "seed {seed}, as a snapshot");
        // The library's own word for it. `sqlite_sequence` keeps its rows
        // where SQLite put them, which is not always where the branch did.
        let left = branch.diff(&result)?;
        let other: Vec<_> = left.tables.iter().filter(|t| t.name != "sqlite_sequence").collect();
        assert!(other.is_empty() && left.schema_added.is_empty(), "seed {seed}: {other:?}");

        let counted: usize = diff
            .tables
            .iter()
            .filter(|t| t.name != "sqlite_sequence")
            .map(|t| t.deleted.len() + t.inserted.len() + t.updated.len())
            .sum();
        assert_eq!(
            applied.deleted + applied.inserted + applied.updated,
            counted as u64,
            "seed {seed}"
        );
        rows += counted;
        retried += applied.retried;
    }
    // The test is of something: the branches changed rows.
    assert!(rows > 2000, "{rows} rows changed in all");
    assert_eq!(retried, 0, "no change of these branches waits for another");
    Ok(())
}

#[test]
fn two_branches_that_wrote_other_rows_merge_to_one_database_either_way() -> Result<(), Error> {
    let mut rows = 0;
    for seed in 0..80 {
        let base = base(seed, SCHEMA)?;
        let ours = branch(&base, seed ^ 0xA, Lane::Even)?;
        let theirs = branch(&base, seed ^ 0xC, Lane::Odd)?;
        let (mine, yours) = (base.diff(&ours)?, base.diff(&theirs)?);
        assert_eq!(overlap(&mine, &yours), [], "seed {seed}");
        assert_eq!(overlap(&yours, &mine), [], "seed {seed}");

        let (_, one) = onto(&theirs, &mine)?;
        let (_, other) = onto(&ours, &yours)?;
        assert_eq!(one.read(dump)?, other.read(dump)?, "seed {seed}");
        one.read(sound)?;
        rows += mine.tables.len() + yours.tables.len();
    }
    assert!(rows > 300, "{rows} tables changed in all");
    Ok(())
}

/// A base, and two branches made by `ours` and `theirs`.
fn forked(schema: &str, ours: &str, theirs: &str) -> Result<[Snapshot; 3], Error> {
    let db = Db::new(Options::default())?;
    let ((), base) = db.head().apply(|tx| tx.execute_batch(schema))?;
    let ((), a) = base.apply(|tx| tx.execute_batch(ours))?;
    let ((), b) = base.apply(|tx| tx.execute_batch(theirs))?;
    Ok([base, a, b])
}

/// Applies the changes of `ours` onto a file of `theirs`, which has to
/// refuse them and stay as it was, in a transaction of its own and in one
/// of the caller's.
fn refused(schema: &str, ours: &str, theirs: &str, setup: &str) -> Result<Refused, Error> {
    let [base, a, b] = forked(schema, ours, theirs)?;
    let diff = base.diff(&a)?;
    let disk = OnDisk::new(&b)?;
    disk.conn.execute_batch(setup)?;
    let before = dump(&disk.conn)?;
    let why = apply(&disk.conn, &diff).expect_err("applied");
    assert!(disk.conn.is_autocommit());
    assert_eq!(dump(&disk.conn)?, before, "{why}");

    disk.conn.execute_batch("BEGIN; INSERT INTO extra VALUES (1)")?;
    let again = apply(&disk.conn, &diff).expect_err("applied");
    assert_eq!(format!("{again}"), format!("{why}"));
    assert!(!disk.conn.is_autocommit(), "the transaction of the caller was ended");
    let deferred: bool = disk.conn.query_row("PRAGMA defer_foreign_keys", [], |row| row.get(0))?;
    assert!(!deferred, "foreign keys were left deferred");
    disk.conn.execute_batch("COMMIT; DELETE FROM extra")?;
    assert_eq!(dump(&disk.conn)?, before, "{why}");
    sound(&disk.conn)?;
    Ok(why)
}

const SMALL: &str = "
    CREATE TABLE extra(x);
    CREATE TABLE a(id INTEGER PRIMARY KEY, v);
    CREATE TABLE z(id INTEGER PRIMARY KEY, u UNIQUE ON CONFLICT REPLACE, v);
    INSERT INTO a VALUES (1, 'one'), (2, 'two'), (3, 'three');
    INSERT INTO z VALUES (1, 'p', 0), (2, 'q', 0), (3, 'r', 0);
";

#[test]
fn a_row_the_target_deleted_is_missing() -> Result<(), Error> {
    // Table `a` is written first, and what was written is undone.
    let ours = "DELETE FROM a WHERE id = 1; UPDATE z SET v = 1 WHERE id = 2";
    let why = refused(SMALL, ours, "DELETE FROM z WHERE id = 2", "")?;
    assert!(
        matches!(&why, Refused::Missing { table, key, change: Change::Update }
            if table == "z" && key == &[Value::Integer(2)]),
        "{why}"
    );
    let why = refused(SMALL, "DELETE FROM a WHERE id = 3", "DELETE FROM a WHERE id = 3", "")?;
    assert!(matches!(&why, Refused::Missing { change: Change::Delete, .. }), "{why}");
    Ok(())
}

#[test]
fn a_row_the_target_inserted_is_present() -> Result<(), Error> {
    let why = refused(
        SMALL,
        "INSERT INTO a VALUES (9, 'mine')",
        "INSERT INTO a VALUES (9, 'yours')",
        "",
    )?;
    assert!(
        matches!(&why, Refused::Present { table, key } if table == "a" && key == &[Value::Integer(9)]),
        "{why}"
    );
    Ok(())
}

#[test]
fn a_constraint_of_the_target_refuses_and_replaces_no_row() -> Result<(), Error> {
    // Two rows with one value of `u`: the table would replace the older.
    let ours = "DELETE FROM a WHERE id = 1; INSERT INTO z VALUES (8, 'same', 1)";
    let why = refused(SMALL, ours, "INSERT INTO z VALUES (9, 'same', 2)", "")?;
    assert!(
        matches!(&why, Refused::Constraint { table, key, change: Change::Insert, .. }
            if table == "z" && key == &[Value::Integer(8)]),
        "{why}"
    );
    let ours = "UPDATE z SET u = 'same' WHERE id = 1";
    let why = refused(SMALL, ours, "INSERT INTO z VALUES (9, 'same', 2)", "")?;
    assert!(matches!(&why, Refused::Constraint { change: Change::Update, .. }), "{why}");
    Ok(())
}

#[test]
fn overlap_names_the_rows_two_branches_both_wrote() -> Result<(), Error> {
    let ours = "UPDATE a SET v = 'mine' WHERE id = 1; DELETE FROM a WHERE id = 2; INSERT INTO z VALUES (7, 's', 0)";
    let theirs = "UPDATE a SET v = 'yours' WHERE id IN (1, 2); UPDATE z SET v = 5 WHERE id = 3";
    let [base, a, b] = forked(SMALL, ours, theirs)?;
    let found = overlap(&base.diff(&a)?, &base.diff(&b)?);
    let keys: Vec<_> = found.iter().map(|o| (o.table.as_str(), &o.key[..])).collect();
    assert_eq!(keys, [("a", &[Value::Integer(2)][..]), ("a", &[Value::Integer(1)][..])]);
    // What `apply` alone does with such a pair: it takes the rows of the
    // diff, and the update of the target to row 1 is gone.
    let (_, merged) = onto(&b, &base.diff(&a)?)?;
    let v: String =
        merged.read(|c| c.query_row("SELECT v FROM a WHERE id = 1", [], |r| r.get(0)))?;
    assert_eq!(v, "mine");
    Ok(())
}

#[test]
fn a_value_that_moves_along_a_chain_is_applied_and_a_swap_is_refused() -> Result<(), Error> {
    const CHAIN: &str = "
        CREATE TABLE extra(x);
        CREATE TABLE slot(id INTEGER PRIMARY KEY, pos INTEGER UNIQUE);
        WITH RECURSIVE n(i) AS (SELECT 1 UNION ALL SELECT i + 1 FROM n WHERE i < 50)
        INSERT INTO slot SELECT i, i FROM n;
    ";
    // Every row takes the position of the next.
    let shift = "UPDATE slot SET pos = -pos; UPDATE slot SET pos = 1 - pos";
    let [base, a, _] = forked(CHAIN, shift, "")?;
    let diff = base.diff(&a)?;
    let disk = OnDisk::new(&base)?;
    let applied = apply(&disk.conn, &diff).unwrap_or_else(|e| panic!("{e}"));
    assert_eq!((applied.updated, applied.retried), (50, 49));
    assert_eq!(dump(&disk.conn)?, a.read(dump)?);

    let swap = "UPDATE slot SET pos = 0 WHERE id = 1; UPDATE slot SET pos = 1 WHERE id = 2;
                UPDATE slot SET pos = 2 WHERE id = 1";
    let why = refused(CHAIN, swap, "", "")?;
    assert!(matches!(&why, Refused::Constraint { change: Change::Update, .. }), "{why}");
    Ok(())
}

#[test]
fn a_table_with_a_trigger_and_a_change_of_schema_are_refused() -> Result<(), Error> {
    let trigger =
        "CREATE TRIGGER a_log AFTER UPDATE ON a BEGIN INSERT INTO extra VALUES (new.id); END;";
    let why = refused(&format!("{SMALL}{trigger}"), "UPDATE a SET v = 0 WHERE id = 1", "", "")?;
    assert!(matches!(&why, Refused::Table { table, .. } if table == "a"), "{why}");
    // A trigger the connection alone has fires as well.
    let temp = trigger
        .replace("CREATE TRIGGER", "CREATE TEMP TRIGGER")
        .replace("INTO extra", "INTO main.extra");
    let why = refused(SMALL, "UPDATE a SET v = 0 WHERE id = 1", "", &temp)?;
    assert!(matches!(&why, Refused::Table { table, .. } if table == "a"), "{why}");

    let why = refused(SMALL, "CREATE TABLE more(x); UPDATE a SET v = 0", "", "")?;
    assert!(matches!(why, Refused::Schema), "{why}");
    let why = refused(SMALL, "UPDATE a SET v = 0", "DROP TABLE a", "")?;
    assert!(matches!(&why, Refused::Table { table, .. } if table == "a"), "{why}");
    let why = refused(SMALL, "UPDATE a SET v = 0", "ALTER TABLE a ADD COLUMN w", "")?;
    assert!(matches!(&why, Refused::Table { table, .. } if table == "a"), "{why}");
    Ok(())
}

const FAMILY: &str = "
    CREATE TABLE extra(x);
    CREATE TABLE parent(id INTEGER PRIMARY KEY, v);
    CREATE TABLE child(id INTEGER PRIMARY KEY, of INTEGER REFERENCES parent(id));
    INSERT INTO parent VALUES (1, 'a'), (2, 'b');
    INSERT INTO child VALUES (10, 2);
";

#[test]
fn foreign_keys_hold_at_the_end_and_not_before() -> Result<(), Error> {
    // The child is written before its parent: tables go by name.
    let ours = "INSERT INTO parent VALUES (5, 'e'); INSERT INTO child VALUES (50, 5);
                DELETE FROM child WHERE id = 10; DELETE FROM parent WHERE id = 2";
    let [base, a, _] = forked(FAMILY, ours, "")?;
    let disk = OnDisk::new(&base)?;
    disk.conn.execute_batch("PRAGMA foreign_keys = ON")?;
    apply(&disk.conn, &base.diff(&a)?).unwrap_or_else(|e| panic!("{e}"));
    assert_eq!(dump(&disk.conn)?, a.read(dump)?);

    // Each branch is sound, and the two together are not.
    let (ours, theirs) = ("DELETE FROM parent WHERE id = 1", "INSERT INTO child VALUES (11, 1)");
    let [base, a, b] = forked(FAMILY, ours, theirs)?;
    let diff = base.diff(&a)?;
    let disk = OnDisk::new(&b)?;
    let before = dump(&disk.conn)?;
    let why = apply(&disk.conn, &diff).expect_err("applied");
    assert!(matches!(why, Refused::ForeignKey), "{why}");
    assert!(disk.conn.is_autocommit());
    assert_eq!(dump(&disk.conn)?, before);
    // In a transaction of the caller it is the caller's commit that looks.
    disk.conn.execute_batch("BEGIN")?;
    apply(&disk.conn, &diff).unwrap_or_else(|e| panic!("{e}"));
    let why = disk.conn.execute_batch("COMMIT").expect_err("committed");
    assert!(why.to_string().contains("FOREIGN KEY"), "{why}");
    disk.conn.execute_batch("ROLLBACK")?;
    assert_eq!(dump(&disk.conn)?, before);
    // A connection that does not enforce them takes the pair.
    let disk = OnDisk::new(&b)?;
    disk.conn.execute_batch("PRAGMA foreign_keys = OFF")?;
    apply(&disk.conn, &diff).unwrap_or_else(|e| panic!("{e}"));
    Ok(())
}

#[test]
fn a_foreign_key_action_is_refused_where_it_would_run() -> Result<(), Error> {
    let schema = FAMILY.replace("REFERENCES parent(id)", "REFERENCES parent(id) ON DELETE CASCADE");
    let ours = "PRAGMA foreign_keys = ON; DELETE FROM parent WHERE id = 2";
    let why = refused(&schema, ours, "", "PRAGMA foreign_keys = ON")?;
    assert!(matches!(&why, Refused::Table { table, .. } if table == "parent"), "{why}");

    // The diff holds what the action did, and a connection on which it
    // does not run takes all of it.
    let db = Db::new(Options::default())?;
    let ((), base) = db.head().apply(|tx| tx.execute_batch(&schema))?;
    let fork = base.fork()?;
    fork.conn().execute_batch(ours)?;
    let a = fork.into_snapshot()?;
    let diff = base.diff(&a)?;
    assert_eq!(diff.tables.len(), 2, "the action ran in the branch");
    let disk = OnDisk::new(&base)?;
    disk.conn.execute_batch("PRAGMA foreign_keys = OFF")?;
    apply(&disk.conn, &diff).unwrap_or_else(|e| panic!("{e}"));
    assert_eq!(dump(&disk.conn)?, a.read(dump)?);
    Ok(())
}

#[test]
fn a_key_is_found_by_the_collation_of_the_key_and_not_of_its_column() -> Result<(), Error> {
    let schema = "
        CREATE TABLE tag(k TEXT COLLATE NOCASE, v, PRIMARY KEY (k COLLATE BINARY)) WITHOUT ROWID;
        INSERT INTO tag VALUES ('a', 1), ('A', 2), ('b', 3), ('B', 4);
    ";
    let ours = "UPDATE tag SET v = 20 WHERE k = 'A' COLLATE BINARY;
                DELETE FROM tag WHERE k = 'b' COLLATE BINARY";
    let [base, a, _] = forked(schema, ours, "")?;
    let disk = OnDisk::new(&base)?;
    let applied = apply(&disk.conn, &base.diff(&a)?).unwrap_or_else(|e| panic!("{e}"));
    assert_eq!((applied.updated, applied.deleted), (1, 1));
    assert_eq!(dump(&disk.conn)?, a.read(dump)?);
    Ok(())
}

#[test]
fn two_branches_that_gave_one_rowid_to_two_rows_are_told_apart_from_none() -> Result<(), Error> {
    // A table with a rowid is compared by it, and each branch gives its
    // new row the next one.
    let schema =
        "CREATE TABLE extra(x); CREATE TABLE log(line TEXT); INSERT INTO log VALUES ('first');";
    let (ours, theirs) = ("INSERT INTO log VALUES ('mine')", "INSERT INTO log VALUES ('yours')");
    let [base, a, b] = forked(schema, ours, theirs)?;
    let found = overlap(&base.diff(&a)?, &base.diff(&b)?);
    assert_eq!(found.len(), 1, "{found:?}");
    assert_eq!((found[0].table.as_str(), &found[0].key[..]), ("log", &[Value::Integer(2)][..]));
    let why = refused(schema, ours, theirs, "")?;
    assert!(matches!(&why, Refused::Present { table, .. } if table == "log"), "{why}");
    Ok(())
}

#[test]
fn a_commit_that_another_connection_locks_out_leaves_no_transaction_open() -> Result<(), Error> {
    let [base, a, _] = forked(SMALL, "UPDATE a SET v = 0 WHERE id = 1", "")?;
    let diff = base.diff(&a)?;
    let disk = OnDisk::new(&base)?;
    let before = dump(&disk.conn)?;
    // A reader in a transaction keeps a writer from its commit.
    let reader = Connection::open(&disk.path)?;
    reader.execute_batch("BEGIN; SELECT count(*) FROM a")?;
    let why = apply(&disk.conn, &diff).expect_err("applied");
    assert!(matches!(&why, Refused::Sqlite(e) if e.to_string().contains("locked")), "{why}");
    assert!(disk.conn.is_autocommit(), "the call left its transaction open");
    assert_eq!(dump(&reader)?, before);
    reader.execute_batch("COMMIT")?;
    reader.execute_batch("UPDATE extra SET x = 1")?;
    apply(&disk.conn, &diff).unwrap_or_else(|e| panic!("{e}"));
    assert_eq!(dump(&disk.conn)?, a.read(dump)?);
    Ok(())
}

#[test]
fn a_count_for_a_table_the_target_dropped_is_not_written() -> Result<(), Error> {
    let schema = "CREATE TABLE c(id INTEGER PRIMARY KEY AUTOINCREMENT, v);
                  CREATE TABLE d(id INTEGER PRIMARY KEY AUTOINCREMENT, v);";
    let ours = "INSERT INTO c(v) VALUES (1), (2); DELETE FROM c; INSERT INTO d(v) VALUES (1); DELETE FROM d";
    let [base, a, b] = forked(schema, ours, "DROP TABLE c")?;
    let disk = OnDisk::new(&b)?;
    apply(&disk.conn, &base.diff(&a)?).unwrap_or_else(|e| panic!("{e}"));
    assert_eq!(dump(&disk.conn)?["sqlite_sequence"], [r#"[Text("d"), Integer(1)]"#]);
    Ok(())
}

#[test]
fn overlap_takes_two_numbers_sqlite_keeps_as_one_key_for_one_row() -> Result<(), Error> {
    let schema = "CREATE TABLE k(id PRIMARY KEY, v) WITHOUT ROWID; INSERT INTO k VALUES (0, 'zero'), (7, 'seven');";
    let ours = "UPDATE k SET v = 'mine'";
    let theirs = "DELETE FROM k; INSERT INTO k VALUES (-0.0, 'yours'), (7.0, 'yours')";
    let [base, a, b] = forked(schema, ours, theirs)?;
    let found = overlap(&base.diff(&a)?, &base.diff(&b)?);
    let keys: Vec<_> = found.iter().map(|o| &o.key[..]).collect();
    assert_eq!(keys, [&[Value::Integer(0)][..], &[Value::Integer(7)][..]]);
    Ok(())
}
