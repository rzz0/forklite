//! Isolation under threads: each thread checks its own work against its own
//! model, so every answer has one right value whatever the interleaving.
//!
//! The threads share a list of snapshots, each with its twin: a stock
//! in-memory SQLite database that holds what the snapshot must hold. A
//! thread takes a snapshot from the list with a private copy of the twin,
//! derives a child from it through `apply` or through a fork, does the same
//! to its copy, and compares. Then it looks at the parent again, which other
//! threads were deriving from at the same time and which must not have
//! changed. The child and its twin go back on the list for other threads.
//!
//! The run begins with the shape the pool is weakest in: every thread
//! applies to the same snapshot at once, and there are more threads than
//! pooled connections. The scripts change the schema now and then, so
//! connections parsed for different schemas compete for the same few places
//! in the pool.
//!
//! Which thread gets which connection differs from run to run; what each
//! thread must see does not. The same run is then repeated on the library
//! with one mechanism taken away, where it has to fail: an oracle that was
//! only ever seen to pass has shown nothing.
//!
//! One test, because the live-object counters are process-wide.

mod common;

use common::{Rng, create_table, deep_copy, dump, integrity, run, script};
use forklite::page_table::{live_nodes, live_pages};
use forklite::rusqlite::Connection;
use forklite::{CacheReset, Db, Error, Experiment, Fault, Options, SchemaIdentity, Snapshot};
use std::sync::atomic::{AtomicBool, Ordering};
use std::sync::{Barrier, Mutex, MutexGuard, PoisonError};

/// `Err` says where a thread and its model part ways.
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

const THREADS: u64 = 8;
/// Turns at the start in which every thread derives from the first snapshot.
const HOT_TURNS: u64 = 12;
/// Turns after those, on any snapshot of the list.
const TURNS: u64 = 36;
/// Snapshots the list keeps. Past this, one other than the first leaves.
const KEPT: usize = 24;

/// A snapshot every thread may derive from, and what it must hold.
struct Version {
    snapshot: Snapshot,
    twin: Connection,
}

fn lock(list: &Mutex<Vec<Version>>) -> MutexGuard<'_, Vec<Version>> {
    // A thread that failed holds no half-made state here: it pushes whole
    // versions or nothing.
    list.lock().unwrap_or_else(PoisonError::into_inner)
}

/// The snapshot holds what the twin holds, and is a sound database.
fn agree(snapshot: &Snapshot, twin: &Connection, what: &str) -> Check {
    let expected = dump(twin).unwrap();
    let (rowid, actual, check) =
        ok(snapshot.read(|c| Ok((c.last_insert_rowid(), dump(c)?, integrity(c)?))), "a read")?;
    ensure!(rowid == 0, "{what}: a read began with the rowid {rowid} of an earlier user");
    ensure!(check == "ok", "{what}: integrity_check says {check}");
    if actual != expected {
        let table = actual
            .iter()
            .zip(&expected)
            .find(|(a, e)| a != e)
            .map_or("the list of tables", |(_, e)| e.0.as_str());
        return Err(format!("{what}: {table} differs from the model"));
    }
    Ok(())
}

/// One derivation from `parent`, whose twin is `twin`. A child comes back
/// with the twin it must agree with; some turns make none.
fn derive(parent: &Snapshot, twin: &Connection, rng: &mut Rng) -> Result<Option<Version>, String> {
    let work = script(rng);
    match rng.below(10) {
        // A step through the pool.
        0..=4 => {
            let after = deep_copy(twin);
            after.execute_batch("BEGIN").unwrap();
            let expected = run(&after, &work);
            after.execute_batch("COMMIT").unwrap();
            let applied = parent.apply(|tx| Ok((tx.last_insert_rowid(), run(tx, &work))));
            let ((rowid, outcome), snapshot) = ok(applied, "apply")?;
            ensure!(rowid == 0, "apply began with the rowid {rowid} of an earlier user");
            ensure!(outcome == expected, "apply: {outcome:?}, {expected:?} in the model: {work:?}");
            Ok(Some(Version { snapshot, twin: after }))
        }
        // A step through a connection of its own.
        5..=6 => {
            let after = deep_copy(twin);
            let expected = run(&after, &work);
            let fork = ok(parent.fork(), "fork")?;
            let outcome = run(fork.conn(), &work);
            ensure!(outcome == expected, "fork: {outcome:?}, {expected:?} in the model: {work:?}");
            let snapshot = ok(fork.into_snapshot(), "into_snapshot")?;
            Ok(Some(Version { snapshot, twin: after }))
        }
        // A step whose closure fails: nothing of it is kept.
        7 => {
            let failed = parent.apply(|tx| {
                run(tx, &work);
                tx.execute_batch("SELECT * FROM no_such_table")
            });
            ensure!(
                matches!(failed, Err(Error::Sqlite(_))),
                "a failing closure did not fail apply"
            );
            Ok(None)
        }
        // A read that writes: the writes are for the closure alone.
        8 => {
            let expected = run(&deep_copy(twin), &work);
            let outcome = ok(parent.read(|c| Ok(run(c, &work))), "a read that writes")?;
            ensure!(outcome == expected, "read: {outcome:?}, {expected:?} in the model: {work:?}");
            Ok(None)
        }
        // A read that leaves a transaction open: the connection is not for
        // the next user.
        _ => {
            ok(parent.read(|c| c.execute_batch("BEGIN IMMEDIATE")), "a read that begins")?;
            Ok(None)
        }
    }
}

/// What one thread does. `failed` stops the others once one has an answer.
fn worker(list: &Mutex<Vec<Version>>, start: &Barrier, failed: &AtomicBool, id: u64) -> Check {
    let mut rng = Rng(0x5EED_0000 + id);
    start.wait();
    for turn in 0..HOT_TURNS + TURNS {
        if failed.load(Ordering::Relaxed) {
            break;
        }
        let (parent, twin) = {
            let list = lock(list);
            let at = if turn < HOT_TURNS { 0 } else { rng.below(list.len() as u64) as usize };
            (list[at].snapshot.clone(), deep_copy(&list[at].twin))
        };
        let child = derive(&parent, &twin, &mut rng)?;
        // Other threads derived from the parent meanwhile. It is what it was.
        agree(&parent, &twin, &format!("thread {id}, turn {turn}, the parent"))?;
        if let Some(child) = child {
            agree(&child.snapshot, &child.twin, &format!("thread {id}, turn {turn}, the child"))?;
            let mut list = lock(list);
            list.push(child);
            while list.len() > KEPT {
                let at = 1 + rng.below(list.len() as u64 - 1) as usize;
                list.swap_remove(at);
            }
        }
    }
    Ok(())
}

/// The whole run on a library with these settings. `Err` is what the first
/// thread to disagree with its model said.
fn threads(opts: &Options) -> Check {
    let db = ok(Db::new(opts.clone()), "Db::new")?;
    let twin = Connection::open_in_memory().unwrap();
    let mut setup = Vec::new();
    for t in 0..3 {
        setup.push(create_table(t));
        for id in 1..=40 {
            setup.push(format!(
                "INSERT INTO t{t}(id, k, u, v, pad) VALUES ({id}, {id} % 7, {id}, 0, 'p')"
            ));
        }
    }
    run(&twin, &setup);
    let ((), base) = ok(db.head().apply(|tx| tx.execute_batch(&setup.join(";"))), "the setup")?;
    db.promote(&base);
    agree(&base, &twin, "the first snapshot")?;

    let list = Mutex::new(vec![Version { snapshot: base, twin }]);
    let (start, failed) = (Barrier::new(THREADS as usize), AtomicBool::new(false));
    let answers: Vec<Check> = std::thread::scope(|scope| {
        let workers: Vec<_> = (0..THREADS)
            .map(|id| {
                let (list, start, failed) = (&list, &start, &failed);
                scope.spawn(move || {
                    let answer = worker(list, start, failed, id);
                    if answer.is_err() {
                        failed.store(true, Ordering::Relaxed);
                    }
                    answer
                })
            })
            .collect();
        workers
            .into_iter()
            .map(|worker| worker.join().unwrap_or_else(|_| Err("a thread panicked".to_owned())))
            .collect()
    });
    answers.into_iter().collect::<Check>()?;

    // Every version on the list is still what its twin says, with all the
    // threads gone.
    let list = list.into_inner().unwrap_or_else(PoisonError::into_inner);
    for (at, version) in list.iter().enumerate() {
        agree(&version.snapshot, &version.twin, &format!("at the end, version {at}"))?;
    }
    let stats = db.stats();
    ensure!(stats.live_forks == 0, "{} forks are still counted", stats.live_forks);
    ensure!(
        stats.pooled_connections <= opts.pool_size,
        "{} connections idle in a pool of {}",
        stats.pooled_connections,
        opts.pool_size
    );
    Ok(())
}

/// The library with something taken away that this run has to notice.
fn broken() -> Vec<(String, Options)> {
    let sound = Experiment {
        cache_reset: CacheReset::FileControl,
        schema_identity: SchemaIdentity::Lineage,
    };
    let mode = |experiment| Options { experiment, pool_size: 3, ..Options::default() };
    let mut out = vec![
        (
            "CacheReset::None".to_owned(),
            mode(Experiment { cache_reset: CacheReset::None, ..sound }),
        ),
        (
            "SchemaIdentity::CookieOnly".to_owned(),
            mode(Experiment { schema_identity: SchemaIdentity::CookieOnly, ..sound }),
        ),
    ];
    for fault in [
        Fault::DirtyConnection,
        Fault::StaleRowid,
        Fault::ApplyKeepsSchemaId,
        Fault::ForkKeepsSchemaId,
    ] {
        out.push((format!("Fault::{fault:?}"), Options { fault, ..mode(sound) }));
    }
    out
}

/// Which connection a thread gets is not the same on every run, so a fault
/// is given this many runs to show itself, and the first that fails ends
/// them. The least reliable of the faults, the fork that keeps its parent's
/// schema id, shows in about nine runs of ten
/// (`how_often_each_fault_is_noticed` prints the count).
const RUNS_FOR_A_FAULT: usize = 32;

#[test]
fn threads_agree_with_their_own_models() {
    assert_eq!((live_pages(), live_nodes()), (0, 0));
    // Fewer pooled connections than threads, in three degrees, and then as
    // many as could ever be idle.
    for pool_size in [0, 1, 3, 16] {
        if let Err(why) = threads(&Options { pool_size, ..Options::default() }) {
            panic!("with a pool of {pool_size}: {why}");
        }
        assert_eq!(
            (live_pages(), live_nodes()),
            (0, 0),
            "pages or nodes outlived a database with a pool of {pool_size}"
        );
    }
    let mut unnoticed = Vec::new();
    for (name, opts) in broken() {
        if (0..RUNS_FOR_A_FAULT).all(|_| threads(&opts).is_ok()) {
            unnoticed.push(name);
        }
    }
    assert!(unnoticed.is_empty(), "the threads did not notice: {unnoticed:#?}");
    assert_eq!((live_pages(), live_nodes()), (0, 0));
}

/// Prints what each fault makes the threads say, and how often in a hundred
/// runs.
#[test]
#[ignore = "a table of how reliably each fault is noticed; run alone with --ignored --nocapture"]
fn how_often_each_fault_is_noticed() {
    for (name, opts) in broken() {
        let answers: Vec<String> = (0..100).filter_map(|_| threads(&opts).err()).collect();
        let example = answers.first().map_or("", String::as_str);
        println!("{name}: {} of 100 runs: {example}", answers.len());
    }
}
