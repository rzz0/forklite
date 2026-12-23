//! What an operation costs, counted and not timed.
//!
//! The library's promises about cost are about structure: a fork copies
//! nothing, a step pays for what it changes, a read does not pay for the
//! history behind its snapshot, and a pooled connection is opened once.
//! A clock cannot check those on a shared machine. Counters can, and they
//! give the same numbers on every machine: pages and tree nodes alive
//! (`forklite::page_table`), connections opened, pages read through the VFS
//! and nodes a walk of two page trees looks into (`forklite::probe`, which
//! counts only with the cargo feature `probe`).
//!
//! Every check runs on a small database and on one twenty times larger, with
//! the same bounds: that is what "does not depend on the size" means here.
//!
//! One test, because the counters are process-wide or per thread.

use forklite::page_table::{live_nodes, live_pages};
use forklite::probe::{self, Phase};
use forklite::{Db, Error, Fault, Options, Policy, Snapshot};

/// `Err` says which promise about cost was broken, and by how much.
type Check = Result<(), String>;

macro_rules! ensure {
    ($condition:expr, $($message:tt)+) => {
        if !$condition {
            return Err(format!($($message)+));
        }
    };
}

fn ok<T>(result: Result<T, Error>, what: &str) -> Result<T, String> {
    result.map_err(|e| format!("{what} failed: {e}"))
}

/// Pages and tree nodes alive in the process, the idle connections of `db`
/// left out: each waits bound to an empty file, which is one node and no
/// page.
fn alive(db: &Db) -> (usize, usize) {
    (live_pages(), live_nodes() - db.stats().pooled_connections)
}

/// How many times `phase` ran on this thread since the last call of
/// `forget` or of this function.
fn count(phase: Phase) -> u64 {
    probe::take().1[phase as usize]
}

fn forget() {
    probe::take();
}

/// The levels of the page tree a write copies on its way down, at most, in
/// the databases of this file: with 32 slots to a node three levels hold
/// 32,768 pages, and the large one has fewer than 2,000.
const LEVELS: usize = 3;

/// The levels of the tallest page tree there is. Two trees are walked side
/// by side from that height down, whatever theirs is, so this is what the
/// way to the first page of a file passes through.
const TALLEST: u64 = 7;

/// A database with one table of `rows` rows of about 120 bytes, and its
/// head.
fn database(opts: &Options, rows: i64) -> Result<(Db, Snapshot), String> {
    let db = ok(Db::new(opts.clone()), "Db::new")?;
    let loaded = db.head().apply(|tx| {
        tx.execute_batch("CREATE TABLE t(id INTEGER PRIMARY KEY, v INTEGER, pad TEXT)")?;
        let mut insert = tx.prepare("INSERT INTO t VALUES (?1, 0, ?2)")?;
        for id in 1..=rows {
            insert.execute((id, "z".repeat(100)))?;
        }
        Ok(())
    });
    let ((), base) = ok(loaded, "loading the table")?;
    db.promote(&base);
    Ok((db, base))
}

fn bump(snapshot: &Snapshot, id: i64) -> Result<Snapshot, String> {
    let applied = snapshot.apply(|tx| tx.execute("UPDATE t SET v = v + 1 WHERE id = ?1", [id]));
    let (changed, next) = ok(applied, "a one-row step")?;
    ensure!(changed == 1, "a one-row step changed {changed} rows");
    Ok(next)
}

fn value(snapshot: &Snapshot, id: i64) -> Result<i64, String> {
    ok(
        snapshot.read(|c| c.query_row("SELECT v FROM t WHERE id = ?1", [id], |row| row.get(0))),
        "a one-row read",
    )
}

/// What the checks measured on one database, for the report and for the
/// comparison between sizes.
#[derive(Debug, Default, PartialEq, Eq)]
struct Measured {
    /// Pages read by a new fork up to the answer of its first query.
    fork_reads: u64,
    /// Pages and nodes one more snapshot costs after a one-row step.
    step: (usize, usize),
    /// The same after a step that changes ten rows far apart.
    ten_rows: (usize, usize),
    /// Pages read by a one-row read through a pooled connection, on a
    /// snapshot one step from the base and on one many steps from it.
    read_near: u64,
    read_far: u64,
    /// Connections opened by a thousand steps and a thousand reads, once
    /// one was open.
    opened_by_steps: u64,
    /// Connections opened by a thousand transactions that were handed out,
    /// half of them committed and half abandoned.
    opened_by_transactions: u64,
    /// Connections opened by the schema change sequence.
    opened_by_schema_change: u64,
    /// Connections opened and pages read by the diffs of a snapshot with
    /// itself, with a clone and with what a transaction that wrote nothing
    /// gave.
    diff_of_one_version: (u64, u64),
    /// Connections opened by the diff of two snapshots one row apart.
    opened_by_diff: u64,
    /// Nodes of the page trees looked into by the diff of two snapshots
    /// that share next to no page.
    walked_by_diff: u64,
    /// Pages and nodes a thousand live one-row snapshots cost in all.
    thousand: (usize, usize),
}

/// Every check, on a database of `rows` rows.
fn measure(opts: &Options, rows: i64) -> Result<Measured, String> {
    let mut m = Measured::default();
    let (db, base) = database(opts, rows)?;
    let loaded = alive(&db);

    // A handle on a version is a pointer: no page and no node.
    let head = db.head();
    let copy = base.clone();
    forget();
    let fork = ok(base.fork(), "fork")?;
    let first: i64 = fork
        .conn()
        .query_row("SELECT v FROM t WHERE id = ?1", [rows / 2], |row| row.get(0))
        .map_err(|e| format!("the first query of a fork failed: {e}"))?;
    m.fork_reads = count(Phase::VfsRead);
    ensure!(first == 0, "the first query of a fork answered {first}");
    ensure!(
        alive(&db) == loaded,
        "head, clone and fork allocated: {:?}, {loaded:?} before",
        alive(&db)
    );
    drop((head, copy, fork));

    // A read allocates nothing that outlives it, whatever it writes.
    value(&base, 1)?;
    ok(base.read(|c| c.execute("UPDATE t SET v = v + 1", [])), "a read that writes")?;
    ensure!(
        alive(&db) == loaded,
        "a read left pages or nodes: {:?}, {loaded:?} before",
        alive(&db)
    );

    // A step pays for what it changes.
    let one = bump(&base, rows / 2)?;
    m.step = (alive(&db).0 - loaded.0, alive(&db).1 - loaded.1);
    let near = alive(&db);
    let spread = base.apply(|tx| {
        for n in 0..10 {
            tx.execute("UPDATE t SET v = v + 1 WHERE id = ?1", [1 + n * (rows / 10)])?;
        }
        Ok(())
    });
    let ((), ten) = ok(spread, "a ten-row step")?;
    m.ten_rows = (alive(&db).0 - near.0, alive(&db).1 - near.1);
    drop(ten);

    // A read does not pay for the history behind its snapshot.
    let mut far = one.clone();
    for _ in 0..300 {
        far = bump(&far, rows / 2)?;
    }
    value(&one, 3)?;
    forget();
    value(&one, 2)?;
    m.read_near = count(Phase::VfsRead);
    value(&far, 3)?;
    forget();
    value(&far, 2)?;
    m.read_far = count(Phase::VfsRead);
    drop((one, far));
    ensure!(alive(&db) == loaded, "dropped snapshots left pages or nodes: {:?}", alive(&db));

    // Steps and reads on one schema reuse one connection.
    let mut tip = bump(&base, 1)?;
    forget();
    for n in 0..1_000 {
        tip = bump(&tip, 1 + n % rows)?;
        value(&tip, 1 + n % rows)?;
    }
    m.opened_by_steps = count(Phase::Open);
    drop(tip);

    // So does a transaction that is handed out, whether it is committed or
    // abandoned: it gives its connection back.
    forget();
    for n in 0..500 {
        let id = 1 + n % rows;
        for commit in [true, false] {
            let mut tx = ok(base.begin(), "begin")?;
            let Some(conn) = tx.conn() else {
                return Err("begin handed out a transaction that has ended".to_owned());
            };
            let changed = conn
                .execute("UPDATE t SET v = v + 1 WHERE id = ?1", [id])
                .map_err(|e| format!("a one-row step in a transaction failed: {e}"))?;
            ensure!(changed == 1, "a one-row step in a transaction changed {changed} rows");
            if commit {
                let next = ok(tx.commit(), "commit")?;
                ensure!(value(&next, id)? == 1, "a committed transaction kept no step");
            }
        }
    }
    m.opened_by_transactions = count(Phase::Open);
    ensure!(value(&base, 1)? == 0, "a transaction changed the snapshot it began on");
    ensure!(
        alive(&db) == loaded,
        "transactions that have ended left pages or nodes: {:?}, {loaded:?} before",
        alive(&db)
    );

    // A schema change moves the connection that made it to the new schema.
    // The old schema then needs one more connection, once.
    forget();
    let altered = base.apply(|tx| tx.execute_batch("CREATE INDEX t_v ON t(v)"));
    let ((), altered) = ok(altered, "a schema change")?;
    for n in 0..50 {
        value(&altered, 1 + n)?;
        value(&base, 1 + n)?;
        drop(bump(&altered, 1 + n)?);
        drop(bump(&base, 1 + n)?);
    }
    m.opened_by_schema_change = count(Phase::Open);
    drop(altered);
    ensure!(alive(&db) == loaded, "a dropped schema change left pages or nodes: {:?}", alive(&db));

    // A diff of two snapshots that share every page asks SQLite nothing.
    // One of two that differ opens the connection it compares on, which is
    // not one of the pool, and leaves nothing behind.
    let same = base.clone();
    let idle = base.apply(|tx| tx.query_row("SELECT count(*) FROM t", [], |_| Ok(())));
    let ((), idle) = ok(idle, "a transaction that writes nothing")?;
    let other = bump(&base, rows / 2)?;
    let before = alive(&db);
    forget();
    for second in [&base, &same, &idle] {
        ensure!(ok(base.diff(second), "a diff")?.is_empty(), "one version differs from itself");
    }
    // One reading of the counters: reading them sets them to zero.
    let counted = probe::take().1;
    m.diff_of_one_version = (counted[Phase::Open as usize], counted[Phase::VfsRead as usize]);
    forget();
    let diff = ok(base.diff(&other), "a diff")?;
    m.opened_by_diff = count(Phase::Open);
    ensure!(
        diff.tables.len() == 1 && diff.tables[0].updated.len() == 1,
        "the diff of a one-row step is not one row: {diff:?}"
    );
    ensure!(alive(&db) == before, "a diff left pages or nodes: {:?}", alive(&db));

    // Whether two snapshots share every page is known at the first page
    // they do not share, however many more there are. Here each row is
    // changed and changed back: the pages were rewritten, so the snapshots
    // do not share them, and no row differs.
    let rewritten = base.apply(|tx| {
        tx.execute("UPDATE t SET v = v + 1", [])?;
        tx.execute("UPDATE t SET v = v - 1", [])
    });
    let (_, rewritten) = ok(rewritten, "a step that puts back what it changed")?;
    let (pages, of) = ((alive(&db).0 - before.0) as u64, base.page_count());
    ensure!(pages > of / 2, "a step that writes every row rewrote {pages} pages of {of}");
    probe::take_nodes_walked();
    let diff = ok(base.diff(&rewritten), "a diff")?;
    m.walked_by_diff = probe::take_nodes_walked();
    ensure!(diff.is_empty(), "pages rewritten with the rows they held are a change of rows");
    drop((same, idle, other, rewritten));
    ensure!(alive(&db) == loaded, "dropped snapshots left pages or nodes: {:?}", alive(&db));

    // Many live versions cost what they changed, and nothing once dropped.
    let mut versions = Vec::new();
    for n in 0..1_000 {
        versions.push(bump(&base, 1 + n % rows)?);
    }
    m.thousand = (alive(&db).0 - loaded.0, alive(&db).1 - loaded.1);
    drop(versions);
    ensure!(
        alive(&db) == loaded,
        "a thousand dropped snapshots left pages or nodes, with connections idle in the pool: \
         {:?}, {loaded:?} before",
        alive(&db)
    );

    drop((db, base));
    Ok(m)
}

/// The promises, on what was measured at two sizes.
fn check(small: &Measured, large: &Measured) -> Check {
    for (size, m) in [("small", small), ("large", large)] {
        // The header page and the leaf of the row; one path of the page
        // tree for each.
        ensure!(m.step.0 <= 2, "{size}: a one-row step cost {} pages", m.step.0);
        ensure!(m.step.1 <= 2 * LEVELS, "{size}: a one-row step cost {} nodes", m.step.1);
        ensure!(m.ten_rows.0 <= 11, "{size}: a ten-row step cost {} pages", m.ten_rows.0);
        ensure!(m.ten_rows.1 <= 11 * LEVELS, "{size}: a ten-row step cost {} nodes", m.ten_rows.1);
        ensure!(
            m.read_far == m.read_near,
            "{size}: a read 300 steps from the base read {} pages, and {} one step from it",
            m.read_far,
            m.read_near
        );
        ensure!(
            m.opened_by_steps == 0,
            "{size}: a thousand steps and reads opened {} connections",
            m.opened_by_steps
        );
        ensure!(
            m.opened_by_transactions == 0,
            "{size}: a thousand transactions that were handed out opened {} connections",
            m.opened_by_transactions
        );
        ensure!(
            m.opened_by_schema_change == 1,
            "{size}: a schema change opened {} connections, and lineage implies one",
            m.opened_by_schema_change
        );
        ensure!(
            m.diff_of_one_version == (0, 0),
            "{size}: the diffs of one version opened {} connections and read {} pages",
            m.diff_of_one_version.0,
            m.diff_of_one_version.1
        );
        ensure!(
            m.opened_by_diff == 1,
            "{size}: a diff of two versions opened {} connections",
            m.opened_by_diff
        );
        ensure!(
            (1..=TALLEST).contains(&m.walked_by_diff),
            "{size}: a diff looked into {} nodes to find one page that is not shared, and the \
             way to the first page is {TALLEST}",
            m.walked_by_diff
        );
        ensure!(
            m.thousand.0 <= 2 * 1_000 && m.thousand.1 <= 2 * LEVELS * 1_000,
            "{size}: a thousand one-row snapshots cost {:?} pages and nodes",
            m.thousand
        );
    }
    // The table of the large database is one level deeper at most.
    ensure!(
        large.fork_reads <= small.fork_reads + 1,
        "a fork read {} pages before its first answer on the large database and {} on the small",
        large.fork_reads,
        small.fork_reads
    );
    ensure!(
        large.read_near <= small.read_near + 1,
        "a one-row read read {} pages on the large database and {} on the small",
        large.read_near,
        small.read_near
    );
    Ok(())
}

const SMALL: i64 = 2_000;
const LARGE: i64 = 40_000;

fn costs(opts: &Options) -> Check {
    check(&measure(opts, SMALL)?, &measure(opts, LARGE)?)
}

/// Whether this file has to fail when `fault` is selected. The match is
/// exhaustive: a new fault is given its answer here before it compiles.
/// The others change answers, which is the model oracle's to see
/// (`tests/faults.rs`), and may or may not change a cost.
fn changes_cost(fault: Fault) -> bool {
    match fault {
        Fault::OpenEveryTime | Fault::BoundWhileIdle | Fault::AbandonKeepsTransaction => true,
        Fault::None
        | Fault::DirtyConnection
        | Fault::StaleRowid
        | Fault::IgnoreExpected
        | Fault::ApplyKeepsSchemaId
        | Fault::ForkKeepsSchemaId
        | Fault::FreezeInTransaction
        | Fault::PurgeRefused
        | Fault::NoAuthorizer => false,
    }
}

#[test]
fn costs_are_structural() {
    assert_eq!((live_pages(), live_nodes()), (0, 0));
    let sound = Options::default();
    if let Err(why) = costs(&sound) {
        panic!("{why}");
    }
    // A policy is asked while a statement is compiled and at no other
    // time. It opens no connection and reads no page, so every bound holds
    // under the widest preset as it is.
    let under_a_policy = Options { policy: Policy::DmlDdl, ..Options::default() };
    if let Err(why) = costs(&under_a_policy) {
        panic!("under a policy: {why}");
    }
    for fault in Fault::ALL {
        if changes_cost(fault) {
            let broken = Options { fault, ..Options::default() };
            assert!(costs(&broken).is_err(), "{fault:?} breaks no promise about cost");
        }
    }
    assert_eq!((live_pages(), live_nodes()), (0, 0));
}

/// Prints what the checks measure, for setting the bounds.
#[test]
#[ignore = "a table for setting the bounds; run alone with --ignored --nocapture"]
fn what_things_cost() {
    for rows in [SMALL, LARGE] {
        println!("{rows} rows: {:#?}", measure(&Options::default(), rows));
    }
    for fault in Fault::ALL {
        if changes_cost(fault) {
            let broken = Options { fault, ..Options::default() };
            println!("{fault:?}: {:?}", costs(&broken));
        }
    }
}
