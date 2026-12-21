//! Isolation between forks, checked against real deep copies.
//!
//! Every forklite snapshot has a twin: a stock in-memory SQLite database made
//! by copying its parent's twin with the backup API. The same random SQL runs on
//! both. A snapshot must always hold exactly what its twin holds, no matter
//! what happened to any other fork since.

use forklite::rusqlite::backup::Backup;
use forklite::rusqlite::types::Value;
use forklite::rusqlite::{self, Connection};
use forklite::{Db, Options, Snapshot};

/// SplitMix64. Deterministic, so a failing seed reproduces.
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

const TABLE_SLOTS: u64 = 5;

fn create_table(n: u64) -> String {
    format!(
        "CREATE TABLE IF NOT EXISTS t{n}(\
         id INTEGER PRIMARY KEY, k INTEGER, u INTEGER UNIQUE, v INTEGER, pad TEXT)"
    )
}

/// Payload length: mostly small, sometimes large enough for overflow pages.
fn pad_len(rng: &mut Rng) -> u64 {
    if rng.chance(8) { 1_500 + rng.below(3_000) } else { rng.below(200) }
}

/// One random statement. Statements may fail (missing table, unique
/// violation halfway through); the twin must fail in the same way.
fn statement(rng: &mut Rng) -> String {
    let t = rng.below(TABLE_SLOTS);
    let (m, r) = (2 + rng.below(40), rng.below(4));
    match rng.below(100) {
        0..=29 => format!(
            "INSERT INTO t{t}(k, u, v, pad) VALUES ({}, {}, {}, hex(zeroblob({})))",
            rng.below(50),
            rng.below(1_000_000_000),
            rng.below(1_000),
            pad_len(rng)
        ),
        30..=49 => format!("UPDATE t{t} SET v = v + {} WHERE id % {m} = {r}", 1 + rng.below(9)),
        50..=61 => {
            format!("UPDATE t{t} SET pad = hex(zeroblob({})) WHERE id % {m} = {r}", pad_len(rng))
        }
        62..=73 => format!("DELETE FROM t{t} WHERE id % {m} = {r}"),
        // Changes some rows and then hits the UNIQUE index: SQLite has to
        // undo the statement's partial work.
        74..=78 => format!("UPDATE t{t} SET u = {} WHERE id % {m} = {r}", rng.below(1_000_000)),
        79..=83 => format!(
            "INSERT INTO t{t}(k, u, v, pad) SELECT k, u + {}, v, pad FROM t{} WHERE id % {m} = {r}",
            rng.below(3) * 500_000_000,
            rng.below(TABLE_SLOTS)
        ),
        84..=87 => create_table(t),
        88..=89 => format!("DROP TABLE IF EXISTS t{t}"),
        90..=93 => format!("CREATE INDEX IF NOT EXISTS i{t}_v ON t{t}(v, k)"),
        94..=95 => format!("DROP INDEX IF EXISTS i{t}_v"),
        96..=97 => format!("ALTER TABLE t{t} ADD COLUMN extra{} INTEGER DEFAULT 7", rng.below(3)),
        _ => format!("CREATE INDEX IF NOT EXISTS i{t}_k ON t{t}(k)"),
    }
}

/// A unit of work: statements, some of them inside a rolled-back savepoint.
fn script(rng: &mut Rng) -> Vec<String> {
    let mut out = Vec::new();
    for _ in 0..1 + rng.below(6) {
        if rng.chance(15) {
            out.push("SAVEPOINT sp".to_owned());
            for _ in 0..1 + rng.below(3) {
                out.push(statement(rng));
            }
            out.push("ROLLBACK TO sp".to_owned());
            out.push("RELEASE sp".to_owned());
        } else {
            out.push(statement(rng));
        }
    }
    out
}

/// Runs each statement and records which ones failed.
fn run(conn: &Connection, script: &[String]) -> Vec<bool> {
    script.iter().map(|sql| conn.execute_batch(sql).is_ok()).collect()
}

fn rows(conn: &Connection, sql: &str) -> rusqlite::Result<Vec<Vec<Value>>> {
    let mut stmt = conn.prepare(sql)?;
    let width = stmt.column_count();
    let mut rows = stmt.query([])?;
    let mut out = Vec::new();
    while let Some(row) = rows.next()? {
        out.push((0..width).map(|i| row.get::<_, Value>(i)).collect::<rusqlite::Result<_>>()?);
    }
    Ok(out)
}

/// Schema plus the ordered contents of every table.
type Dump = Vec<(String, Vec<Vec<Value>>)>;

fn dump(conn: &Connection) -> rusqlite::Result<Dump> {
    let schema =
        rows(conn, "SELECT type, name, tbl_name, sql FROM sqlite_schema ORDER BY type, name")?;
    let mut out = Vec::new();
    for object in &schema {
        if let (Value::Text(kind), Value::Text(name)) = (&object[0], &object[1])
            && kind == "table"
        {
            out.push((name.clone(), rows(conn, &format!("SELECT * FROM \"{name}\" ORDER BY id"))?));
        }
    }
    out.push(("sqlite_schema".to_owned(), schema));
    Ok(out)
}

fn integrity(conn: &Connection) -> rusqlite::Result<String> {
    conn.query_row("PRAGMA integrity_check", [], |r| r.get(0))
}

fn deep_copy(twin: &Connection) -> Connection {
    let mut copy = Connection::open_in_memory().unwrap();
    Backup::new(twin, &mut copy).unwrap().step(-1).unwrap();
    copy
}

struct Node {
    snapshot: Snapshot,
    twin: Connection,
}

struct Harness {
    seed: u64,
    step: u64,
    nodes: Vec<Node>,
}

impl Harness {
    fn fail(&self, what: &str) -> ! {
        panic!("seed {} step {}: {what}", self.seed, self.step)
    }

    fn compare(&self, what: &str, actual: &Dump, expected: &Dump) {
        if actual == expected {
            return;
        }
        for (a, e) in actual.iter().zip(expected) {
            if a != e {
                self.fail(&format!(
                    "{what}: {} differs from its twin ({} rows against {})",
                    e.0,
                    a.1.len(),
                    e.1.len()
                ));
            }
        }
        self.fail(&format!("{what}: different set of tables"));
    }

    /// A snapshot equals its twin, through a pooled connection and through
    /// a new one, and passes SQLite's integrity check.
    fn verify(&self, at: usize) {
        let node = &self.nodes[at];
        let expected = dump(&node.twin).unwrap();
        let (pooled, check) = node.snapshot.read(|c| Ok((dump(c)?, integrity(c)?))).unwrap();
        self.compare(&format!("node {at}, pooled read"), &pooled, &expected);
        if check != "ok" {
            self.fail(&format!("node {at}: integrity_check says {check}"));
        }
        let fork = node.snapshot.fork().unwrap();
        self.compare(&format!("node {at}, new connection"), &dump(fork.conn()).unwrap(), &expected);
    }

    fn verify_all(&self) {
        for at in 0..self.nodes.len() {
            self.verify(at);
        }
    }

    fn same_outcome(&self, what: &str, ours: &[bool], twin: &[bool], script: &[String]) {
        if let Some(at) = ours.iter().zip(twin).position(|(a, b)| a != b) {
            self.fail(&format!(
                "{what}: `{}` {} here but {} on the twin",
                script[at],
                if ours[at] { "succeeded" } else { "failed" },
                if twin[at] { "succeeded" } else { "failed" },
            ));
        }
    }

    /// `Snapshot::apply`: one transaction on a pooled connection.
    fn apply(&mut self, parent: usize, rng: &mut Rng) {
        let work = script(rng);
        let twin = deep_copy(&self.nodes[parent].twin);
        twin.execute_batch("BEGIN").unwrap();
        let expected = run(&twin, &work);
        twin.execute_batch("COMMIT").unwrap();
        // Every third step goes through the transaction that is handed out
        // instead of the closure. The choice does not use the generator, so
        // the histories of the seeds are what they were.
        let (outcome, snapshot) = if self.step.is_multiple_of(3) {
            let tx = self.nodes[parent].snapshot.begin().unwrap();
            let outcome = run(tx.conn(), &work);
            (outcome, tx.commit().unwrap())
        } else {
            self.nodes[parent].snapshot.apply(|tx| Ok(run(tx, &work))).unwrap()
        };
        self.same_outcome("apply", &outcome, &expected, &work);
        self.nodes.push(Node { snapshot, twin });
        self.verify(self.nodes.len() - 1);
    }

    /// A failing `apply` and a writing `read` keep nothing.
    fn discarded_work(&mut self, parent: usize, rng: &mut Rng) {
        let work = script(rng);
        let snapshot = &self.nodes[parent].snapshot;
        if self.step.is_multiple_of(4) {
            // An open transaction that is dropped keeps nothing either.
            rng.chance(50);
            let tx = snapshot.begin().unwrap();
            run(tx.conn(), &work);
            drop(tx);
        } else if rng.chance(50) {
            let failed = snapshot.apply(|tx| {
                run(tx, &work);
                tx.execute_batch("SELECT * FROM no_such_table")
            });
            assert!(failed.is_err());
        } else {
            snapshot.read(|c| Ok(run(c, &work))).unwrap();
        }
        self.verify(parent);
    }

    /// `Snapshot::fork`: a dedicated connection in autocommit mode, with
    /// explicit transactions, a snapshot in the middle and a child fork.
    fn fork(&mut self, parent: usize, rng: &mut Rng) {
        let fork = self.nodes[parent].snapshot.fork().unwrap();
        let twin = deep_copy(&self.nodes[parent].twin);
        let mut taken = Vec::new();
        for _ in 0..1 + rng.below(3) {
            let work = script(rng);
            let wrap = match rng.below(10) {
                0..=3 => None,
                4..=6 => Some("COMMIT"),
                _ => Some("ROLLBACK"),
            };
            if wrap.is_some() {
                fork.conn().execute_batch("BEGIN").unwrap();
                twin.execute_batch("BEGIN").unwrap();
            }
            let (ours, theirs) = (run(fork.conn(), &work), run(&twin, &work));
            self.same_outcome("fork", &ours, &theirs, &work);
            if let Some(end) = wrap {
                fork.conn().execute_batch(end).unwrap();
                twin.execute_batch(end).unwrap();
            }
            if rng.chance(10) {
                fork.conn().execute_batch("VACUUM").unwrap();
                twin.execute_batch("VACUUM").unwrap();
            }
            // Freeze here and keep writing: the snapshot must not move.
            self.nodes.push(Node { snapshot: fork.snapshot().unwrap(), twin: deep_copy(&twin) });
            taken.push(self.nodes.len() - 1);
            if rng.chance(30) {
                let child = fork.fork().unwrap();
                let child_twin = deep_copy(&twin);
                let work = script(rng);
                let (ours, theirs) = (run(child.conn(), &work), run(&child_twin, &work));
                self.same_outcome("child fork", &ours, &theirs, &work);
                self.nodes
                    .push(Node { snapshot: child.into_snapshot().unwrap(), twin: child_twin });
                taken.push(self.nodes.len() - 1);
            }
        }
        // Leave a transaction open and drop the fork with it.
        if rng.chance(40) {
            fork.conn().execute_batch("BEGIN").unwrap();
            run(fork.conn(), &script(rng));
        }
        drop(fork);
        for at in taken {
            self.verify(at);
        }
        self.verify(parent);
    }

    fn discard(&mut self, rng: &mut Rng) {
        // Node 0 is the root and stays.
        if self.nodes.len() > 1 {
            let at = 1 + rng.below(self.nodes.len() as u64 - 1) as usize;
            self.nodes.swap_remove(at);
        }
    }
}

/// Builds a random tree of forks over a root of about `rows` rows per table
/// and checks every live node against its twin.
fn explore(seed: u64, opts: Options, rows: u64, steps: u64, max_nodes: usize) {
    let mut rng = Rng(seed);
    let db = Db::new(opts).unwrap();
    let twin = Connection::open_in_memory().unwrap();
    let mut setup = Vec::new();
    for t in 0..3 {
        setup.push(create_table(t));
        setup.push(format!("CREATE INDEX i{t}_k ON t{t}(k)"));
        for id in 1..=rows {
            setup.push(format!(
                "INSERT INTO t{t} VALUES ({id}, {}, {}, {}, hex(zeroblob({})))",
                id % 50,
                id * 7 + t,
                rng.below(1_000),
                rng.below(160)
            ));
        }
    }
    twin.execute_batch("BEGIN").unwrap();
    assert!(run(&twin, &setup).iter().all(|ok| *ok));
    twin.execute_batch("COMMIT").unwrap();
    let (loaded, root) = db.head().apply(|tx| Ok(run(tx, &setup))).unwrap();
    assert!(loaded.iter().all(|ok| *ok));
    db.promote(&root);

    let mut h = Harness { seed, step: 0, nodes: vec![Node { snapshot: root, twin }] };
    h.verify(0);
    for step in 1..=steps {
        h.step = step;
        let parent = rng.below(h.nodes.len() as u64) as usize;
        match rng.below(100) {
            0..=49 => h.apply(parent, &mut rng),
            50..=59 => h.discarded_work(parent, &mut rng),
            60..=84 => h.fork(parent, &mut rng),
            _ => h.discard(&mut rng),
        }
        while h.nodes.len() > max_nodes {
            h.discard(&mut rng);
        }
        if step % 20 == 0 {
            h.verify_all();
        }
    }
    h.verify_all();
}

#[test]
fn forks_match_deep_copies_with_a_connection_pool() {
    for seed in 1..=6 {
        explore(
            seed,
            Options { cache_pages: 256, lookaside: true, pool_size: 4, ..Options::default() },
            150,
            160,
            24,
        );
    }
}

#[test]
fn forks_match_deep_copies_with_a_pool_of_one() {
    // Every `apply` and `read` reuses the same connection, so each one has
    // to drop the pages cached by the one before.
    for seed in 11..=14 {
        explore(
            seed,
            Options { cache_pages: 256, lookaside: true, pool_size: 1, ..Options::default() },
            150,
            160,
            24,
        );
    }
}

#[test]
fn forks_match_deep_copies_without_a_pool() {
    for seed in 21..=24 {
        explore(
            seed,
            Options { cache_pages: 256, lookaside: false, pool_size: 0, ..Options::default() },
            150,
            160,
            24,
        );
    }
}

#[test]
fn forks_match_deep_copies_when_the_cache_spills() {
    // Eight pages of cache: dirty pages reach the page table in the middle
    // of a transaction, so rollbacks have to restore them from the journal.
    for seed in 31..=34 {
        explore(
            seed,
            Options { cache_pages: 8, lookaside: true, pool_size: 2, ..Options::default() },
            150,
            160,
            24,
        );
    }
}

#[test]
fn forks_match_deep_copies_on_a_multi_level_tree() {
    // Past 2 MiB the page table has more than one level.
    for seed in 41..=42 {
        explore(
            seed,
            Options { cache_pages: 64, lookaside: true, pool_size: 4, ..Options::default() },
            6_000,
            60,
            12,
        );
    }
}

/// The long run: 64 seeds of 160 steps each, spread over all cores. Every
/// step runs at least one random script against a fork and its twin.
/// Run with `cargo test --test differential -- --ignored`.
///
/// The seeds are 1000 to 1063 unless `FORKLITE_FIRST_SEED` names another
/// first one, which is how the nightly job covers new ground. A failure
/// prints its seed, and the same value in `FORKLITE_FIRST_SEED` runs it again.
#[test]
#[ignore = "takes minutes; run explicitly"]
fn ten_thousand_random_steps() {
    let first = match std::env::var("FORKLITE_FIRST_SEED") {
        Ok(text) => text.parse::<u64>().expect("FORKLITE_FIRST_SEED must be a number"),
        Err(_) => 1_000,
    };
    let last = first.checked_add(64).expect("FORKLITE_FIRST_SEED is too large");
    println!("seeds {first} to {}", last - 1);
    let next = std::sync::atomic::AtomicU64::new(first);
    let workers = std::thread::available_parallelism().map_or(4, |n| n.get());
    std::thread::scope(|scope| {
        for _ in 0..workers {
            scope.spawn(|| {
                loop {
                    let seed = next.fetch_add(1, std::sync::atomic::Ordering::Relaxed);
                    if seed >= last {
                        break;
                    }
                    let opts = Options {
                        cache_pages: if seed.is_multiple_of(3) { 8 } else { 256 },
                        lookaside: seed.is_multiple_of(2),
                        pool_size: (seed % 5) as usize,
                        ..Options::default()
                    };
                    explore(seed, opts, 150, 160, 24);
                }
            });
        }
    });
}
