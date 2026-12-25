//! Connection reuse across snapshots whose schemas diverge.
//!
//! Every snapshot has a twin: a stock in-memory SQLite database made by
//! copying its parent's twin with the backup API, on a connection of its
//! own. The same SQL runs on both, and a scenario fails on the first
//! difference in a statement's rows, its error, the schema (root pages
//! included), any table's contents or the integrity check.
//!
//! `default_mode_passes_every_scenario` is the regression test.
//! `variant_matrix_matches_the_record` runs the scenarios under every
//! experiment variant, the deliberately unsafe ones included, and compares
//! each outcome with the one recorded here. `variant_matrix` (ignored)
//! prints the same runs as a table:
//!
//! ```text
//! cargo test -p forklite --release --test schema_reuse -- --ignored --nocapture
//! ```

use std::panic::{AssertUnwindSafe, catch_unwind};

use forklite::rusqlite::backup::Backup;
use forklite::rusqlite::types::Value;
use forklite::rusqlite::{self, Connection, MAIN_DB};
use forklite::{CacheReset, Db, Experiment, Fault, Options, SchemaIdentity, Snapshot};

type Rows = Result<Vec<Vec<Value>>, String>;
/// `Err` describes the first difference from the reference.
type Check<T = ()> = Result<T, String>;

/// The error text without the " in <sql> at offset <n>" tail. SQLite does
/// not report the offset when the failing prepare was also the one that
/// loaded the schema after an explicit schema reset, so the tail is not a
/// property of the database.
fn message(e: rusqlite::Error) -> String {
    let text = e.to_string();
    match text.rfind(" at offset ") {
        Some(_) => text[..text.rfind(" in ").unwrap_or(text.len())].to_owned(),
        None => text,
    }
}

/// Runs one statement through the connection's statement cache and returns
/// its rows, or the error text. The column count is read after each step:
/// SQLite may prepare a cached statement again when it first runs, and that
/// can change the shape of the result.
fn run_sql(conn: &Connection, sql: &str) -> Rows {
    let mut stmt = conn.prepare_cached(sql).map_err(message)?;
    let mut rows = stmt.query([]).map_err(message)?;
    let mut out = Vec::new();
    loop {
        match rows.next() {
            Ok(Some(row)) => {
                let columns = row.as_ref().column_count();
                let mut values = Vec::with_capacity(columns);
                for i in 0..columns {
                    values.push(row.get::<_, Value>(i).map_err(|e| e.to_string())?);
                }
                out.push(values);
            }
            Ok(None) => return Ok(out),
            Err(e) => return Err(message(e)),
        }
    }
}

struct Node {
    snap: Snapshot,
    twin: Connection,
}

/// A tree of snapshots with their reference copies.
struct Lab {
    nodes: Vec<Node>,
    /// Where the reference copies live when they are files. SQLite cannot
    /// change the page size of an in-memory database, so the scenario that
    /// does needs references on disk.
    dir: Option<std::path::PathBuf>,
}

impl Drop for Lab {
    fn drop(&mut self) {
        self.nodes.clear();
        if let Some(dir) = &self.dir {
            let _ = std::fs::remove_dir_all(dir);
        }
    }
}

const BASE_SCHEMA: &str = "
    CREATE TABLE t(id INTEGER PRIMARY KEY, a INTEGER, b TEXT);
    CREATE INDEX t_a ON t(a);
    CREATE TABLE log(id INTEGER PRIMARY KEY, msg TEXT);
    WITH RECURSIVE n(i) AS (SELECT 1 UNION ALL SELECT i + 1 FROM n WHERE i < 200)
    INSERT INTO t(id, a, b) SELECT i, i % 17, 'row' || i FROM n;";

fn base_image() -> Vec<u8> {
    let mut conn = Connection::open_in_memory().unwrap();
    conn.execute_batch(BASE_SCHEMA).unwrap();
    conn.serialize(MAIN_DB).unwrap().to_vec()
}

impl Lab {
    fn new(opts: &Options) -> (Db, Lab) {
        let image = base_image();
        let db = Db::import_bytes(&image, opts.clone()).unwrap();
        let lab = Lab::at(db.head(), &image);
        (db, lab)
    }

    fn at(snap: Snapshot, image: &[u8]) -> Lab {
        let mut twin = Connection::open_in_memory().unwrap();
        twin.deserialize_read_exact(MAIN_DB, image, image.len(), false).unwrap();
        Lab { nodes: vec![Node { snap, twin }], dir: None }
    }

    /// As `new`, with the reference copies in files.
    fn on_disk(opts: &Options) -> (Db, Lab) {
        static NEXT: std::sync::atomic::AtomicU64 = std::sync::atomic::AtomicU64::new(0);
        let image = base_image();
        let db = Db::import_bytes(&image, opts.clone()).unwrap();
        let dir = std::env::temp_dir().join(format!(
            "schema-reuse-{}-{}",
            std::process::id(),
            NEXT.fetch_add(1, std::sync::atomic::Ordering::Relaxed)
        ));
        std::fs::create_dir_all(&dir).unwrap();
        std::fs::write(dir.join("0.db"), &image).unwrap();
        let twin = Connection::open(dir.join("0.db")).unwrap();
        (db.clone(), Lab { nodes: vec![Node { snap: db.head(), twin }], dir: Some(dir) })
    }

    /// An independent copy of a node's reference database.
    fn copy_of(&self, node: usize) -> Connection {
        let mut copy = match &self.dir {
            Some(dir) => Connection::open(dir.join(format!("{}.db", self.nodes.len()))).unwrap(),
            None => Connection::open_in_memory().unwrap(),
        };
        Backup::new(&self.nodes[node].twin, &mut copy).unwrap().step(-1).unwrap();
        copy
    }

    fn compare(what: &str, got: &Rows, want: &Rows) -> Check {
        if got == want {
            return Ok(());
        }
        let brief = |r: &Rows| {
            let mut text = format!("{r:?}");
            text.truncate(160);
            text
        };
        Err(format!("{what}: got {} want {}", brief(got), brief(want)))
    }

    /// One transaction on a pooled connection; statement errors do not end
    /// it. Returns the child.
    fn apply(&mut self, parent: usize, sqls: &[&str]) -> Check<usize> {
        let (got, snap) = self.nodes[parent]
            .snap
            .apply(|tx| Ok(sqls.iter().map(|sql| run_sql(tx, sql)).collect::<Vec<_>>()))
            .map_err(|e| format!("apply failed: {e}"))?;
        let mut twin = self.copy_of(parent);
        let want: Vec<Rows> = {
            let tx = twin.transaction().unwrap();
            let want = sqls.iter().map(|sql| run_sql(&tx, sql)).collect();
            tx.commit().unwrap();
            want
        };
        for (i, sql) in sqls.iter().enumerate() {
            Lab::compare(sql, &got[i], &want[i])?;
        }
        self.nodes.push(Node { snap, twin });
        Ok(self.nodes.len() - 1)
    }

    /// A transaction that runs the statements and then fails, so nothing is
    /// kept. The parent must be untouched afterwards.
    fn apply_failing(&mut self, parent: usize, sqls: &[&str]) -> Check {
        let outcome = self.nodes[parent].snap.apply(|tx| {
            for sql in sqls {
                let _ = run_sql(tx, sql);
            }
            Err::<(), _>(rusqlite::Error::InvalidQuery)
        });
        if outcome.is_ok() {
            return Err("failing closure produced a snapshot".to_owned());
        }
        self.verify(parent)
    }

    /// Statements in autocommit mode on a fork's own connection, for what
    /// cannot run inside a transaction (VACUUM).
    fn fork_exec(&mut self, parent: usize, sqls: &[&str]) -> Check<usize> {
        let fork = self.nodes[parent].snap.fork().map_err(|e| format!("fork failed: {e}"))?;
        let got: Vec<Rows> = sqls.iter().map(|sql| run_sql(fork.conn(), sql)).collect();
        let snap = fork.into_snapshot().map_err(|e| format!("snapshot failed: {e}"))?;
        let twin = self.copy_of(parent);
        for (i, sql) in sqls.iter().enumerate() {
            Lab::compare(sql, &got[i], &run_sql(&twin, sql))?;
        }
        self.nodes.push(Node { snap, twin });
        Ok(self.nodes.len() - 1)
    }

    /// One statement on a pooled connection, compared with the twin.
    fn query(&self, node: usize, sql: &str) -> Check {
        let got = self.nodes[node]
            .snap
            .read(|conn| Ok(run_sql(conn, sql)))
            .map_err(|e| format!("read failed: {e}"))?;
        Lab::compare(&format!("node {node}: {sql}"), &got, &run_sql(&self.nodes[node].twin, sql))
    }

    /// Schema, every table's contents and the integrity check.
    fn verify(&self, node: usize) -> Check {
        self.query(
            node,
            "SELECT type, name, tbl_name, rootpage, sql FROM sqlite_schema ORDER BY type, name",
        )?;
        let tables = run_sql(
            &self.nodes[node].twin,
            "SELECT name FROM sqlite_schema WHERE type IN ('table', 'view') ORDER BY name",
        )
        .unwrap();
        for row in tables {
            if let Value::Text(name) = &row[0] {
                self.query(node, &format!("SELECT * FROM \"{name}\" ORDER BY 1"))?;
            }
        }
        self.query(node, "PRAGMA integrity_check")
    }

    fn verify_all(&self) -> Check {
        (0..self.nodes.len()).try_for_each(|node| self.verify(node))
    }

    /// Visits the nodes several times in a scrambled order, so that the
    /// pooled connections keep moving between them.
    fn churn(&self, sqls: &[&str]) -> Check {
        let n = self.nodes.len();
        for round in 0..4 {
            for i in 0..n {
                let node = (i * 7 + round * 3) % n;
                for sql in sqls {
                    self.query(node, sql)?;
                }
            }
        }
        self.verify_all()
    }
}

/// SplitMix64.
struct Rng(u64);

impl Rng {
    fn below(&mut self, n: u64) -> u64 {
        self.0 = self.0.wrapping_add(0x9E37_79B9_7F4A_7C15);
        let mut z = self.0;
        z = (z ^ (z >> 30)).wrapping_mul(0xBF58_476D_1CE4_E5B9);
        z = (z ^ (z >> 27)).wrapping_mul(0x94D0_49BB_1331_11EB);
        (z ^ (z >> 31)) % n
    }
}

// ---------------------------------------------------------------------------
// Scenarios. Numbers follow the matrix in docs/correctness.md.
// ---------------------------------------------------------------------------

/// Scenario 0: siblings that change only data, by the same amount, so that
/// the file change counter and the file size are equal in all of them.
fn s00_data_only_siblings(opts: &Options) -> Check {
    let (_db, mut lab) = Lab::new(opts);
    for label in ["A", "B", "C", "D"] {
        lab.apply(0, &[&format!("UPDATE t SET b = '{label}' WHERE id = 5")])?;
    }
    lab.churn(&["SELECT b FROM t WHERE id = 5", "SELECT count(*), sum(a) FROM t"])
}

/// Scenario 1: Siblings with different schemas and the same schema cookie.
fn s01_siblings_same_cookie(opts: &Options) -> Check {
    let (_db, mut lab) = Lab::new(opts);
    let a =
        lab.apply(0, &["CREATE TABLE x(p INTEGER, q TEXT)", "INSERT INTO x VALUES (1, 'a')"])?;
    let b = lab.apply(0, &["CREATE TABLE y(r REAL)", "INSERT INTO y VALUES (2.5)"])?;
    // The premise: SQLite's own schema cookie cannot tell the two apart.
    // (The unique-cookie variant exists to break exactly this.)
    if !matches!(
        opts.experiment.schema_identity,
        SchemaIdentity::UniqueCookie | SchemaIdentity::UniqueCookieChecked
    ) {
        let cookie = |node: usize| lab.nodes[node].snap.export_bytes()[40..44].to_vec();
        if cookie(a) != cookie(b) {
            return Err(format!("premise broken: cookies {:?} and {:?}", cookie(a), cookie(b)));
        }
    }
    lab.churn(&["SELECT * FROM x", "SELECT * FROM y", "SELECT count(*) FROM t"])
}

/// Scenario 2: The same table name created independently with different columns.
fn s02_independent_create(opts: &Options) -> Check {
    let (_db, mut lab) = Lab::new(opts);
    let a = lab.apply(0, &["CREATE TABLE n(a, b)", "INSERT INTO n VALUES (1, 2)"])?;
    let b = lab.apply(0, &["CREATE TABLE n(c TEXT, d, e)", "INSERT INTO n VALUES ('x', 3, 4)"])?;
    lab.apply(a, &["INSERT INTO n VALUES (5, 6)"])?;
    lab.apply(b, &["INSERT INTO n VALUES ('y', 7, 8)"])?;
    lab.apply(a, &["INSERT INTO n VALUES ('z', 9, 10)"])?;
    lab.churn(&["SELECT * FROM n", "SELECT b FROM n", "SELECT e FROM n"])
}

/// Scenario 3: A table dropped and recreated with another structure in one branch.
fn s03_drop_and_recreate(opts: &Options) -> Check {
    let (_db, mut lab) = Lab::new(opts);
    let a = lab.apply(
        0,
        &["DROP TABLE t", "CREATE TABLE t(z TEXT, w INTEGER)", "INSERT INTO t VALUES ('new', 1)"],
    )?;
    let b = lab.apply(0, &["UPDATE t SET a = a + 1 WHERE id < 10"])?;
    lab.apply(a, &["INSERT INTO t VALUES ('again', 2)"])?;
    lab.apply(b, &["INSERT INTO t(a, b) VALUES (99, 'more')"])?;
    lab.churn(&[
        "SELECT * FROM t ORDER BY 1 LIMIT 5",
        "SELECT a FROM t WHERE a = 3",
        "SELECT z FROM t",
    ])
}

/// Scenario 4: ALTER TABLE in siblings: added, renamed and dropped columns, renamed
/// table.
fn s04_alter_table(opts: &Options) -> Check {
    let (_db, mut lab) = Lab::new(opts);
    let a = lab.apply(0, &["ALTER TABLE t ADD COLUMN c INTEGER DEFAULT 7"])?;
    let b = lab.apply(0, &["ALTER TABLE t RENAME COLUMN b TO label"])?;
    let c = lab.apply(0, &["ALTER TABLE t RENAME TO t_old"])?;
    let d = lab.apply(0, &["ALTER TABLE t DROP COLUMN b"])?;
    lab.apply(a, &["UPDATE t SET c = id WHERE id < 5"])?;
    lab.apply(b, &["UPDATE t SET label = 'x' WHERE id < 5"])?;
    lab.apply(c, &["INSERT INTO t_old(a, b) VALUES (1, 'old')"])?;
    lab.apply(d, &["INSERT INTO t(a) VALUES (1)"])?;
    lab.churn(&[
        "SELECT * FROM t WHERE id < 4",
        "SELECT c FROM t WHERE id = 2",
        "SELECT label FROM t WHERE id = 2",
        "SELECT b FROM t_old WHERE id = 2",
    ])
}

/// Scenario 5: Different indexes of the same name over the same table.
fn s05_divergent_indexes(opts: &Options) -> Check {
    let (_db, mut lab) = Lab::new(opts);
    let a = lab.apply(0, &["CREATE INDEX i ON t(b)"])?;
    let b = lab.apply(0, &["CREATE UNIQUE INDEX i ON t(id, a)"])?;
    let c = lab.apply(0, &["DROP INDEX t_a"])?;
    for node in [a, b, c, 0] {
        lab.apply(
            node,
            &["INSERT INTO t(id, a, b) VALUES (1000, 3, 'row7')", "DELETE FROM t WHERE a = 5"],
        )?;
    }
    lab.churn(&[
        "SELECT id FROM t WHERE b = 'row7'",
        "SELECT id FROM t WHERE a = 3 ORDER BY id",
        "SELECT name FROM pragma_index_list('t') ORDER BY 1",
        "EXPLAIN QUERY PLAN SELECT id FROM t WHERE b = 'row7'",
    ])
}

/// Scenario 6: Views and triggers that differ between branches.
fn s06_views_and_triggers(opts: &Options) -> Check {
    let (_db, mut lab) = Lab::new(opts);
    let a = lab.apply(
        0,
        &[
            "CREATE VIEW v AS SELECT a, count(*) AS n FROM t GROUP BY a",
            "CREATE TRIGGER tr AFTER INSERT ON t BEGIN INSERT INTO log(msg) VALUES ('a:' || new.id); END",
        ],
    )?;
    let b = lab.apply(
        0,
        &[
            "CREATE VIEW v AS SELECT b FROM t WHERE id < 5",
            "CREATE TRIGGER tr AFTER INSERT ON t BEGIN UPDATE t SET a = -1 WHERE id = new.id; END",
        ],
    )?;
    for node in [a, b, 0, b, a] {
        lab.apply(node, &["INSERT INTO t(a, b) VALUES (4, 'trig')"])?;
    }
    lab.churn(&[
        "SELECT * FROM v ORDER BY 1",
        "SELECT * FROM log",
        "SELECT a FROM t ORDER BY id DESC LIMIT 2",
    ])
}

/// Scenarios 7 and 8: The same statement text, prepared and cached on a connection,
/// run again after the connection moves to a snapshot with another schema.
fn s07_prepared_statements(opts: &Options) -> Check {
    let (_db, mut lab) = Lab::new(opts);
    let a = lab.apply(0, &["CREATE TABLE p(a, b)", "INSERT INTO p VALUES (1, 2)"])?;
    let b = lab.apply(0, &["CREATE TABLE p(a)", "INSERT INTO p VALUES (10)"])?;
    let c = lab.apply(0, &["CREATE TABLE q(a)", "CREATE TABLE p(a, b, c)"])?;
    let texts = ["SELECT * FROM p", "INSERT INTO p VALUES (7, 8)", "SELECT count(*) FROM p"];
    for round in 0..6 {
        for node in [a, b, c, 0] {
            // Reads use and refill the statement cache; writes then reuse it.
            lab.query(node, texts[0])?;
            if round % 2 == 0 {
                let child = lab.apply(node, &texts[1..])?;
                lab.query(child, texts[0])?;
            }
        }
    }
    lab.verify_all()
}

/// Scenario 9: Schema changes that are rolled back, by a failed closure and by a
/// failed statement.
fn s09_ddl_rollback(opts: &Options) -> Check {
    let (_db, mut lab) = Lab::new(opts);
    lab.apply_failing(
        0,
        &["CREATE TABLE gone(a)", "INSERT INTO gone VALUES (1)", "DROP TABLE log"],
    )?;
    lab.query(0, "SELECT * FROM gone")?;
    lab.query(0, "SELECT count(*) FROM log")?;
    let a = lab.apply(
        0,
        &["CREATE TABLE kept(a)", "CREATE TABLE kept(b)", "INSERT INTO kept VALUES (1)"],
    )?;
    lab.apply_failing(a, &["ALTER TABLE kept ADD COLUMN z", "UPDATE kept SET z = 5"])?;
    let b = lab.apply(0, &["CREATE TABLE other(a)"])?;
    lab.apply_failing(b, &["DROP TABLE other"])?;
    lab.churn(&["SELECT * FROM kept", "SELECT * FROM other", "SELECT * FROM gone"])
}

/// Scenario 10: Savepoints that roll back part of a schema change.
fn s10_savepoints(opts: &Options) -> Check {
    let (_db, mut lab) = Lab::new(opts);
    let a = lab.apply(
        0,
        &["SAVEPOINT s", "CREATE TABLE a1(x)", "ROLLBACK TO s", "RELEASE s", "CREATE TABLE a2(y)"],
    )?;
    // Schema change fully undone: the cookie ends where it started.
    let b = lab.apply(
        0,
        &[
            "SAVEPOINT s",
            "CREATE TABLE b1(x)",
            "INSERT INTO b1 VALUES (1)",
            "ROLLBACK TO s",
            "RELEASE s",
            "INSERT INTO log(msg) VALUES ('no ddl kept')",
        ],
    )?;
    let c =
        lab.apply(0, &["SAVEPOINT s", "DROP TABLE log", "RELEASE s", "CREATE TABLE a2(z, w)"])?;
    for node in [a, b, c, 0] {
        lab.apply(node, &["INSERT INTO t(a, b) VALUES (1, 'sp')"])?;
    }
    lab.churn(&[
        "SELECT * FROM a1",
        "SELECT * FROM a2",
        "SELECT * FROM b1",
        "SELECT count(*) FROM log",
    ])
}

/// Scenario 11: VACUUM and changes to the file's structure: page size, auto-vacuum
/// and incremental vacuum.
fn s11_vacuum(opts: &Options) -> Check {
    let (_db, mut lab) = Lab::on_disk(opts);
    let a = lab.apply(0, &["DELETE FROM t WHERE id % 2 = 0", "CREATE TABLE extra(a)"])?;
    let v = lab.fork_exec(a, &["VACUUM"])?;
    let big = lab.fork_exec(0, &["PRAGMA page_size = 8192", "VACUUM"])?;
    let small = lab.fork_exec(0, &["PRAGMA page_size = 1024", "VACUUM"])?;
    let auto = lab.fork_exec(0, &["PRAGMA auto_vacuum = INCREMENTAL", "VACUUM"])?;
    let auto2 = lab.apply(auto, &["DELETE FROM t WHERE id > 20", "CREATE TABLE after_auto(a)"])?;
    let auto3 = lab.fork_exec(auto2, &["PRAGMA incremental_vacuum"])?;
    for node in [v, big, small, auto, auto2, auto3, a, 0] {
        lab.apply(
            node,
            &["INSERT INTO t(a, b) VALUES (2, 'vac')", "UPDATE t SET b = b || '!' WHERE a = 3"],
        )?;
    }
    lab.churn(&[
        "SELECT count(*), sum(a) FROM t",
        "PRAGMA page_size",
        "PRAGMA auto_vacuum",
        "SELECT * FROM extra",
    ])
}

/// Scenario 12: Several levels of ancestry with schema changes at different depths.
fn s12_ancestry(opts: &Options) -> Check {
    let (_db, mut lab) = Lab::new(opts);
    let mut tips = vec![0usize];
    for depth in 0..5 {
        let mut next = Vec::new();
        for (i, &tip) in tips.iter().enumerate() {
            let plain = lab.apply(tip, &["INSERT INTO log(msg) VALUES ('plain')"])?;
            let ddl = lab.apply(
                tip,
                &[
                    &format!("CREATE TABLE d{depth}_{i}(a, b)"),
                    &format!("INSERT INTO d{depth}_{i} VALUES ({depth}, {i})"),
                ],
            )?;
            next.push(plain);
            if next.len() < 6 {
                next.push(ddl);
            }
        }
        tips = next;
    }
    lab.churn(&[
        "SELECT name FROM sqlite_schema ORDER BY 1",
        "SELECT * FROM d0_0",
        "SELECT * FROM d2_1",
        "SELECT * FROM d4_2",
    ])
}

/// Scenario 13: Independent migrations that end in the same schema text. The table
/// lands on a different root page in each branch.
fn s13_converging_migrations(opts: &Options) -> Check {
    let (_db, mut lab) = Lab::new(opts);
    let a0 = lab.apply(
        0,
        &["WITH RECURSIVE n(i) AS (SELECT 1 UNION ALL SELECT i + 1 FROM n WHERE i < 3000)
           INSERT INTO log(msg) SELECT 'filler filler filler filler ' || i FROM n"],
    )?;
    let a = lab.apply(a0, &["CREATE TABLE m(a, b)", "INSERT INTO m VALUES ('a', 1)"])?;
    let b = lab.apply(0, &["CREATE TABLE m(a, b)", "INSERT INTO m VALUES ('b', 2)"])?;
    lab.query(a, "SELECT rootpage FROM sqlite_schema WHERE name = 'm'")?;
    lab.query(b, "SELECT rootpage FROM sqlite_schema WHERE name = 'm'")?;
    for node in [a, b, a, b] {
        lab.apply(node, &["INSERT INTO m VALUES ('more', 3)"])?;
    }
    lab.churn(&["SELECT * FROM m", "SELECT count(*) FROM log"])
}

/// Scenario 14: Threads that change the schema in branches of their own while
/// sharing one pool.
fn s14_concurrent_branches(opts: &Options) -> Check {
    let image = base_image();
    let db = Db::import_bytes(&image, opts.clone()).unwrap();
    let results: Vec<Check> = std::thread::scope(|scope| {
        let handles: Vec<_> = (0..6u64)
            .map(|thread| {
                let (db, image) = (db.clone(), &image);
                scope.spawn(move || -> Check {
                    let mut lab = Lab::at(db.head(), image);
                    let mut tip = 0;
                    for step in 0..25usize {
                        tip = if step % 3 == (thread % 3) as usize {
                            lab.apply(
                                tip,
                                &[
                                    &format!("CREATE TABLE c{step}(a, th{thread})"),
                                    &format!("INSERT INTO c{step} VALUES ({step}, {thread})"),
                                ],
                            )?
                        } else {
                            lab.apply(tip, &["INSERT INTO t(a, b) VALUES (5, 'conc')"])?
                        };
                        lab.query(tip, "SELECT name FROM sqlite_schema ORDER BY 1")?;
                        lab.query(step % (tip + 1), "SELECT count(*) FROM t")?;
                    }
                    lab.verify_all()
                })
            })
            .collect();
        handles.into_iter().map(|h| h.join().unwrap_or(Err("thread panicked".to_owned()))).collect()
    });
    results.into_iter().collect()
}

/// Scenario 15: A long random walk over many snapshots with many distinct schemas.
fn s15_random_walk(opts: &Options) -> Check {
    for seed in 1..=6u64 {
        let (_db, mut lab) = Lab::new(opts);
        let mut rng = Rng(seed);
        for _ in 0..120 {
            let node = rng.below(lab.nodes.len() as u64) as usize;
            let n = rng.below(4);
            let ddl = [
                format!("CREATE TABLE w{n}(a, b)"),
                format!("CREATE TABLE w{n}(c TEXT)"),
                format!("DROP TABLE w{n}"),
                format!("ALTER TABLE w{n} ADD COLUMN extra{}", rng.below(3)),
                format!("CREATE INDEX wi{n} ON t(b, a)"),
                format!("DROP INDEX wi{n}"),
                format!("CREATE VIEW wv{n} AS SELECT a FROM t WHERE a = {n}"),
                format!("DROP VIEW wv{n}"),
            ];
            match rng.below(10) {
                0..=3 => {
                    let stmt = &ddl[rng.below(ddl.len() as u64) as usize];
                    lab.apply(node, &[stmt, &format!("INSERT INTO w{n} VALUES (1, 2)")])?;
                }
                4..=6 => {
                    lab.apply(
                        node,
                        &[
                            &format!("INSERT INTO w{n} VALUES ('x')"),
                            "UPDATE t SET a = a + 1 WHERE id = 3",
                        ],
                    )?;
                }
                _ => {
                    lab.query(node, &format!("SELECT * FROM w{n}"))?;
                    lab.query(node, &format!("SELECT * FROM wv{n}"))?;
                    lab.query(node, "SELECT name, rootpage FROM sqlite_schema ORDER BY 1")?;
                }
            }
        }
        lab.verify_all().map_err(|e| format!("seed {seed}: {e}"))?;
    }
    Ok(())
}

/// Scenario 16, the part inside the contract: state that must not survive on a
/// reused connection.
fn s16_residual_state(opts: &Options) -> Check {
    let (_db, lab) = Lab::new(opts);
    let snap = &lab.nodes[0].snap;
    let read = |sql: &str| snap.read(|c| Ok(run_sql(c, sql))).unwrap();
    for _ in 0..3 {
        read("CREATE TEMP TABLE scratch(a)").map_err(|e| format!("temp table: {e}"))?;
        if read("SELECT * FROM scratch").is_ok() {
            return Err("a temporary table survived on a reused connection".to_owned());
        }
        read("ATTACH ':memory:' AS aux").map_err(|e| format!("attach: {e}"))?;
        if read("SELECT * FROM aux.sqlite_schema").is_ok() {
            return Err("an attached database survived on a reused connection".to_owned());
        }
        let _ = snap.apply(|tx| tx.execute("INSERT INTO t(id, a) VALUES (777777, 1)", [])).unwrap();
        let rowid = read("SELECT last_insert_rowid()").unwrap();
        if rowid != vec![vec![Value::Integer(0)]] {
            return Err(format!("last_insert_rowid leaked: {rowid:?}"));
        }
        let _ = snap.read(|c| c.execute_batch("BEGIN; INSERT INTO log(msg) VALUES ('open')"));
        let count = read("SELECT count(*) FROM log").unwrap();
        if count != vec![vec![Value::Integer(0)]] {
            return Err(format!("an open transaction leaked: {count:?}"));
        }
    }
    lab.verify(0)
}

// ---------------------------------------------------------------------------
// Probes of the contract's edges. These are not expected to pass in every
// correct configuration; the matrix reports them separately.
// ---------------------------------------------------------------------------

/// A transaction that changes the schema and then sets the schema cookie
/// back with `PRAGMA schema_version`, which SQLite documents as able to
/// corrupt a database.
fn x17_cookie_rewound(opts: &Options) -> Check {
    let (_db, mut lab) = Lab::new(opts);
    let bytes = lab.nodes[0].snap.export_bytes();
    let cookie = u32::from_be_bytes(bytes[40..44].try_into().unwrap());
    lab.apply(0, &["INSERT INTO log(msg) VALUES ('warm the pool')"])?;
    let a = lab.apply(
        0,
        &[
            "CREATE TABLE z(a)",
            "INSERT INTO z VALUES (1)",
            "ALTER TABLE t ADD COLUMN extra DEFAULT 9",
            &format!("PRAGMA schema_version = {cookie}"),
        ],
    )?;
    for node in [0, a, 1, a, 0] {
        lab.query(node, "SELECT * FROM z")?;
        lab.query(node, "SELECT * FROM t WHERE id = 3")?;
    }
    lab.verify_all()
}

/// `ANALYZE` in siblings. Statistics live in the parsed schema, and running
/// `ANALYZE` again does not change the schema cookie, so a reused
/// connection may plan with a sibling's statistics. Results must still be
/// equal; only the plan is compared here.
fn x18_analyze_plans(opts: &Options) -> Check {
    let (_db, mut lab) = Lab::new(opts);
    let base = lab.apply(0, &["CREATE INDEX t_b ON t(b)", "ANALYZE"])?;
    let skew_a = lab.apply(base, &["UPDATE t SET a = 1, b = 'k' || id", "ANALYZE"])?;
    let skew_b = lab.apply(base, &["UPDATE t SET b = 'same', a = id", "ANALYZE"])?;
    let plan = "EXPLAIN QUERY PLAN SELECT id FROM t WHERE a = 1 AND b = 'same'";
    for node in [skew_a, skew_b, skew_a, skew_b, base] {
        lab.query(node, "SELECT id FROM t WHERE a = 1 AND b = 'same' ORDER BY id")?;
        lab.query(node, plan)?;
    }
    lab.verify_all()
}

/// Connection settings changed inside a closure, which the API forbids.
fn x19_settings_leak(opts: &Options) -> Check {
    let (_db, lab) = Lab::new(opts);
    let snap = &lab.nodes[0].snap;
    let read = |sql: &str| snap.read(|c| Ok(run_sql(c, sql))).unwrap();
    for (set, get) in [
        ("PRAGMA foreign_keys = ON", "PRAGMA foreign_keys"),
        ("PRAGMA recursive_triggers = ON", "PRAGMA recursive_triggers"),
        ("PRAGMA cache_size = 7", "PRAGMA cache_size"),
        ("PRAGMA query_only = ON", "PRAGMA query_only"),
    ] {
        let before = read(get);
        let _ = read(set);
        let after = read(get);
        if before != after {
            return Err(format!("{set} leaked to the next user: {before:?} became {after:?}"));
        }
    }
    Ok(())
}

/// `PRAGMA locking_mode = EXCLUSIVE` inside a closure, which the API forbids
/// like any other setting. In exclusive mode the pager keeps its file lock
/// between transactions and skips the checks it makes when it takes a lock
/// again; the forged cache reset depends on one of them, the read of the
/// change counter. The library does not reuse a connection that still holds
/// a lock. No schema change is involved: this is about rows.
fn x20_exclusive_locking(opts: &Options) -> Check {
    let (_db, mut lab) = Lab::new(opts);
    let a = lab.apply(0, &["UPDATE t SET a = 111 WHERE id = 1"])?;
    let b = lab.apply(0, &["UPDATE t SET a = 222 WHERE id = 1"])?;
    let _ = lab.nodes[a].snap.read(|c| Ok(run_sql(c, "PRAGMA locking_mode = EXCLUSIVE")));
    for node in [a, b, 0, a, b] {
        lab.query(node, "SELECT id, a FROM t WHERE id = 1")?;
    }
    let c = lab.apply(b, &["UPDATE t SET a = a + 1 WHERE id = 1"])?;
    let d = lab.apply(a, &["UPDATE t SET a = a + 1 WHERE id = 1"])?;
    for node in [c, d, 0] {
        lab.query(node, "SELECT id, a FROM t WHERE id = 1")?;
    }
    lab.verify_all()
}

type Scenario = (&'static str, fn(&Options) -> Check);

const EDGE_PROBES: &[Scenario] = &[
    ("X17 cookie rewound by pragma", x17_cookie_rewound),
    ("X18 ANALYZE, plan only", x18_analyze_plans),
    ("X19 settings changed in closure", x19_settings_leak),
    ("X20 exclusive locking mode set in closure", x20_exclusive_locking),
];

const SCENARIOS: &[Scenario] = &[
    ("00 data-only siblings", s00_data_only_siblings),
    ("01 siblings, same cookie", s01_siblings_same_cookie),
    ("02 independent CREATE TABLE", s02_independent_create),
    ("03 DROP and recreate", s03_drop_and_recreate),
    ("04 ALTER TABLE", s04_alter_table),
    ("05 divergent indexes", s05_divergent_indexes),
    ("06 views and triggers", s06_views_and_triggers),
    ("07-08 prepared statements", s07_prepared_statements),
    ("09 DDL rolled back", s09_ddl_rollback),
    ("10 savepoints", s10_savepoints),
    ("11 VACUUM, page size", s11_vacuum),
    ("12 ancestry levels", s12_ancestry),
    ("13 converging migrations", s13_converging_migrations),
    ("14 concurrent branches", s14_concurrent_branches),
    ("15 random walk", s15_random_walk),
    ("16 residual state", s16_residual_state),
];

fn run(scenario: fn(&Options) -> Check, opts: &Options) -> Check {
    match catch_unwind(AssertUnwindSafe(|| scenario(opts))) {
        Ok(outcome) => outcome,
        Err(_) => Err("panicked".to_owned()),
    }
}

#[test]
fn default_mode_passes_every_scenario() {
    for pool_size in [0, 1, 16] {
        let opts = Options { pool_size, ..Options::default() };
        for (name, scenario) in SCENARIOS {
            if let Err(why) = run(*scenario, &opts) {
                panic!(
                    "scenario {name} failed with pool {pool_size} ({:?}): {why}",
                    opts.experiment
                );
            }
        }
    }
}

/// One row of the variant matrix: a way to reuse connections, and what the
/// scenarios find when the library is run that way.
struct Variant {
    label: &'static str,
    pool_size: usize,
    cache_reset: CacheReset,
    schema_identity: SchemaIdentity,
    /// One character per entry of `SCENARIOS` and then of `EDGE_PROBES`:
    /// `.` equal to the independent copies, `F` at least one difference.
    recorded: &'static str,
}

/// Every variant, the unsafe ones included, with the outcome recorded in
/// docs/correctness.md and bench/results/tables/correctness_matrix.md.
const VARIANTS: &[Variant] = {
    use CacheReset::{Counter, FileControl, None as NoReset};
    use SchemaIdentity::{
        AlwaysReload, ContentHash, CookieOnly, Lineage, LineageReload, UniqueCookie,
        UniqueCookieChecked,
    };
    const fn variant(
        label: &'static str,
        pool_size: usize,
        cache_reset: CacheReset,
        schema_identity: SchemaIdentity,
        recorded: &'static str,
    ) -> Variant {
        Variant { label, pool_size, cache_reset, schema_identity, recorded }
    }
    // The three known gaps of the contract, X17 to X19, in a correct variant.
    const SAFE: &str = "................FFF.";
    // No schema identity: every scenario in which branches change the schema.
    const NO_IDENTITY: &str = ".FFFFFFFF.FFFFF.FFF.";
    // A unique cookie that SQLite alone is trusted to check.
    const COOKIE_ONLY: &str = "..FF.F......F.F.FFF.";
    // The schema is parsed again on every reuse, which closes X17 and X18.
    const RELOAD: &str = "..................F.";
    &[
        variant("A  new connection per use", 0, Counter, Lineage, "...................."),
        variant("B  pool, no cache reset, schema id", 1, NoReset, Lineage, "F...............FFFF"),
        variant(
            "B' pool, no cache reset, no schema id",
            1,
            NoReset,
            CookieOnly,
            "FFFFFFFFFFFFFFF.FFFF",
        ),
        variant("C  pool, RESET_CACHE, no schema id", 1, FileControl, CookieOnly, NO_IDENTITY),
        variant("D  pool, forged counter, no schema id", 1, Counter, CookieOnly, NO_IDENTITY),
        variant("E  pool, RESET_CACHE, schema id (default)", 1, FileControl, Lineage, SAFE),
        variant("F  pool, forged counter, schema id", 1, Counter, Lineage, SAFE),
        variant("G  pool, RESET_CACHE, schema reload", 1, FileControl, AlwaysReload, RELOAD),
        variant("J  pool, RESET_CACHE, unique cookie", 1, FileControl, UniqueCookie, COOKIE_ONLY),
        variant("J' pool, forged counter, unique cookie", 1, Counter, UniqueCookie, COOKIE_ONLY),
        variant(
            "K  pool, RESET_CACHE, unique cookie + reload on mismatch",
            1,
            FileControl,
            UniqueCookieChecked,
            SAFE,
        ),
        variant("H  pool, RESET_CACHE, schema content hash", 1, FileControl, ContentHash, SAFE),
        variant(
            "L  pool, RESET_CACHE, schema id + reload on mismatch",
            1,
            FileControl,
            LineageReload,
            SAFE,
        ),
        variant("L16 as L with a pool of 16", 16, FileControl, LineageReload, SAFE),
        variant("G16 as G with a pool of 16", 16, FileControl, AlwaysReload, RELOAD),
        variant("K16 as K with a pool of 16", 16, FileControl, UniqueCookieChecked, SAFE),
        variant("H16 as H with a pool of 16", 16, FileControl, ContentHash, SAFE),
        variant("E16 as E with a pool of 16", 16, FileControl, Lineage, SAFE),
        variant("F16 as F with a pool of 16", 16, Counter, Lineage, SAFE),
        variant("J16 as J with a pool of 16", 16, FileControl, UniqueCookie, COOKIE_ONLY),
        variant("C16 as C with a pool of 16", 16, FileControl, CookieOnly, NO_IDENTITY),
    ]
};

impl Variant {
    fn options(&self) -> Options {
        Options {
            pool_size: self.pool_size,
            experiment: Experiment {
                cache_reset: self.cache_reset,
                schema_identity: self.schema_identity,
            },
            ..Options::default()
        }
    }

    /// Runs every scenario and probe with `opts` and names each cell that
    /// is not as this row records it, in either direction.
    fn differences(&self, opts: &Options) -> Vec<String> {
        assert_eq!(
            self.recorded.len(),
            SCENARIOS.len() + EDGE_PROBES.len(),
            "{}: one character for each scenario and probe",
            self.label
        );
        let mut out = Vec::new();
        for ((name, scenario), recorded) in
            SCENARIOS.iter().chain(EDGE_PROBES).zip(self.recorded.chars())
        {
            let outcome = run(*scenario, opts);
            let got = if outcome.is_ok() { '.' } else { 'F' };
            if got != recorded {
                out.push(format!(
                    "{} / {name}: recorded {recorded}, got {got} {}",
                    self.label,
                    outcome.err().unwrap_or_default()
                ));
            }
        }
        out
    }
}

/// The one row labelled as the default is what the library does when
/// nobody chooses.
#[test]
fn the_row_labelled_default_is_the_default() {
    // The feature `internal-test-variants` lets the environment change the
    // default.
    if std::env::var_os("FORKLITE_CACHE_RESET").is_some()
        || std::env::var_os("FORKLITE_SCHEMA_IDENTITY").is_some()
    {
        return;
    }
    let labelled: Vec<&Variant> =
        VARIANTS.iter().filter(|variant| variant.label.ends_with("(default)")).collect();
    let [row] = labelled.as_slice() else {
        panic!("{} rows are labelled as the default", labelled.len());
    };
    let default = Experiment::default();
    assert_eq!(
        (row.cache_reset, row.schema_identity),
        (default.cache_reset, default.schema_identity)
    );
}

/// Every cell of the matrix against the record, in both directions. A
/// correct variant that starts to fail is a bug in the library or a change
/// in SQLite. An incorrect variant that starts to pass means a scenario no
/// longer detects what it was written to detect, or SQLite changed; either
/// way the documents are then wrong and somebody has to look.
#[test]
fn variant_matrix_matches_the_record() {
    let mut differences = Vec::new();
    for variant in VARIANTS {
        differences.extend(variant.differences(&variant.options()));
    }
    assert!(
        differences.is_empty(),
        "{} cells differ from the record:\n{}",
        differences.len(),
        differences.join("\n")
    );
}

/// The comparison above can see a cell move: the default row, run on a
/// library whose `apply` keeps the schema id of the parent after a schema
/// change, is not what the default row records. Without this, a comparison
/// that looked at nothing would agree with every record.
#[test]
fn a_fault_moves_cells_of_the_default_row() {
    let Some(row) = VARIANTS.iter().find(|variant| variant.label.ends_with("(default)")) else {
        panic!("no row is labelled as the default");
    };
    let broken = Options { fault: Fault::ApplyKeepsSchemaId, ..row.options() };
    let moved = row.differences(&broken);
    assert!(!moved.is_empty(), "a library that keeps a stale schema id matches the record");
    assert!(
        moved.iter().all(|cell| cell.contains("recorded ., got F")),
        "the fault made a failing cell pass: {moved:#?}"
    );
}

/// Prints one line per cell, for bench/study/run_correctness.sh.
#[test]
#[ignore = "prints the variant matrix; run with --ignored --nocapture"]
fn variant_matrix() {
    // Unsafe variants are expected to panic inside SQLite's callers at
    // times; keep the output readable.
    std::panic::set_hook(Box::new(|_| {}));
    for variant in VARIANTS {
        let opts = variant.options();
        let label = variant.label;
        let mut failed = 0;
        for (name, scenario) in SCENARIOS.iter().chain(EDGE_PROBES) {
            let outcome = run(*scenario, &opts);
            if outcome.is_err() && !name.starts_with('X') {
                failed += 1;
            }
            println!(
                "MATRIX\t{label}\t{name}\t{}\t{}",
                if outcome.is_ok() { "pass" } else { "FAIL" },
                outcome.err().unwrap_or_default().replace(['\n', '\t'], " ")
            );
        }
        println!("SUMMARY\t{label}\t{} of {} scenarios fail", failed, SCENARIOS.len());
    }
}

/// The smallest programs that show what goes wrong without a schema
/// identity, with the page cache correctly reset. Prints what happens.
#[test]
#[ignore = "prints the minimal counterexamples; run with --ignored --nocapture"]
fn minimal_counterexamples() {
    let opts = Options {
        pool_size: 1,
        experiment: Experiment {
            cache_reset: CacheReset::FileControl,
            schema_identity: SchemaIdentity::CookieOnly,
        },
        ..Options::default()
    };
    let show = |what: &str, got: Rows| println!("REPRO\t{what}\t{got:?}");

    // 1. A read answered from another branch's table.
    let db = Db::new(opts.clone()).unwrap();
    let (_, base) = db.head().apply(|tx| tx.execute_batch("CREATE TABLE seed(a)")).unwrap();
    let (_, with_y) = base
        .apply(|tx| tx.execute_batch("CREATE TABLE y(secret); INSERT INTO y VALUES ('y-data')"))
        .unwrap();
    let (_, with_x) = base
        .apply(|tx| tx.execute_batch("CREATE TABLE x(p, q); INSERT INTO x VALUES (1, 2)"))
        .unwrap();
    // The pooled connection last parsed the schema that has x.
    show(
        "1 read: SELECT * FROM x on the branch that has only y",
        with_y.read(|c| Ok(run_sql(c, "SELECT * FROM x"))).unwrap(),
    );

    // 2. A write that lands in another table and is committed.
    let _ = with_x.read(|c| Ok(run_sql(c, "SELECT count(*) FROM x")));
    let (wrote, after) = with_y
        .apply(|tx| Ok(run_sql(tx, "INSERT INTO x VALUES ('written', 'to the wrong table')")))
        .unwrap();
    show("2 write: INSERT INTO x on the branch that has only y", wrote);
    let fresh = Db::import_bytes(&after.export_bytes(), Options::default()).unwrap().head();
    show(
        "2 a new connection then reads y",
        fresh.read(|c| Ok(run_sql(c, "SELECT * FROM y"))).unwrap(),
    );
    show(
        "2 integrity_check of the result",
        fresh.read(|c| Ok(run_sql(c, "PRAGMA integrity_check"))).unwrap(),
    );

    // 3. A write through a stale index: the table gains a row its index
    // does not know.
    let db = Db::new(opts).unwrap();
    let (_, base) = db
        .head()
        .apply(|tx| tx.execute_batch("CREATE TABLE t(a, b); INSERT INTO t VALUES (1, 'one')"))
        .unwrap();
    let (_, indexed) = base.apply(|tx| tx.execute_batch("CREATE INDEX t_b ON t(b)")).unwrap();
    let (_, other) = base.apply(|tx| tx.execute_batch("CREATE TABLE u(z)")).unwrap();
    // The pooled connection last parsed the schema that has u and no index.
    let _ = other.read(|c| Ok(run_sql(c, "SELECT count(*) FROM u")));
    let (wrote, after) =
        indexed.apply(|tx| Ok(run_sql(tx, "INSERT INTO t VALUES (2, 'two')"))).unwrap();
    show("3 write: INSERT INTO t on the branch whose index the connection does not know", wrote);
    let fresh = Db::import_bytes(&after.export_bytes(), Options::default()).unwrap().head();
    show(
        "3 a new connection: SELECT a FROM t WHERE b = 'two' (uses the index)",
        fresh.read(|c| Ok(run_sql(c, "SELECT a FROM t WHERE b = 'two'"))).unwrap(),
    );
    show(
        "3 a new connection: SELECT a FROM t WHERE +b = 'two' (scans the table)",
        fresh.read(|c| Ok(run_sql(c, "SELECT a FROM t WHERE +b = 'two'"))).unwrap(),
    );
    show(
        "3 integrity_check of the result",
        fresh.read(|c| Ok(run_sql(c, "PRAGMA integrity_check"))).unwrap(),
    );

    // 4. A unique schema cookie per branch instead of a schema identity:
    // the same DDL text, cached as a statement, run again on a branch that
    // already has the table. The database is healthy; the error says it is
    // not.
    let unique = Options {
        pool_size: 1,
        experiment: Experiment {
            cache_reset: CacheReset::FileControl,
            schema_identity: SchemaIdentity::UniqueCookie,
        },
        ..Options::default()
    };
    let db = Db::new(unique).unwrap();
    let (_, base) = db.head().apply(|tx| tx.execute_batch("CREATE TABLE seed(a)")).unwrap();
    let (made, with_m) = base.apply(|tx| Ok(run_sql(tx, "CREATE TABLE m(a, b)"))).unwrap();
    show("4 unique cookie: CREATE TABLE m on the first branch", made);
    match base.apply(|tx| Ok(run_sql(tx, "CREATE TABLE m(a, b)"))) {
        Ok((again, _)) => {
            show("4 unique cookie: the same cached statement on a sibling of that branch", again)
        }
        Err(e) => println!(
            "REPRO\t4 unique cookie: the same cached statement on a sibling: the transaction fails\t{e:?}"
        ),
    }
    let fresh = Db::import_bytes(&with_m.export_bytes(), Options::default()).unwrap().head();
    show(
        "4 integrity_check of the first branch on a new connection",
        fresh.read(|c| Ok(run_sql(c, "PRAGMA integrity_check"))).unwrap(),
    );
    let fresh = Db::import_bytes(&base.export_bytes(), Options::default()).unwrap().head();
    show(
        "4 integrity_check of the parent on a new connection",
        fresh.read(|c| Ok(run_sql(c, "PRAGMA integrity_check"))).unwrap(),
    );
}
