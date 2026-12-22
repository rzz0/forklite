//! The naive model of the public API, and the random cases that run on it.
//!
//! Every snapshot has a twin: a stock in-memory SQLite database copied from
//! its parent's twin with the backup API. Every open fork has one too, and
//! so has every transaction that was handed out and is still open, and the
//! head of the database is an index into the snapshots. Each operation of
//! the public API runs on the real thing and on the model, and what the two
//! answer and hold must agree.
//!
//! `tests/model.rs` runs these cases on the library as it is, where every one
//! must pass. `tests/faults.rs` runs them on the library with one mechanism
//! taken away, where one of them must fail. Neither is a module of
//! `common/mod.rs`, which `differential.rs` uses too: each names this file.

use crate::common::{Dump, Rng, create_table, deep_copy, dump, integrity, run as run_sql, script};
use forklite::page_table::{live_nodes, live_pages};
use forklite::rusqlite::{Connection, TransactionState};
use forklite::{Db, Error, Fork, OpenTransaction, Options, Snapshot};
use proptest::prelude::*;
use std::fmt::Display;
use std::path::PathBuf;
use std::sync::atomic::{AtomicU64, Ordering};

/// `Err` says where the real thing and the model part ways.
type Check = Result<(), String>;

macro_rules! ensure {
    ($condition:expr, $($message:tt)+) => {
        if !$condition {
            return Err(format!($($message)+));
        }
    };
}

/// An error of the real thing where the model expects none.
fn ok<T, E: Display>(result: Result<T, E>, what: &str) -> Result<T, String> {
    result.map_err(|e| format!("{what} failed: {e}"))
}

fn same(what: &str, actual: &Dump, expected: &Dump) -> Check {
    if actual == expected {
        return Ok(());
    }
    for (a, e) in actual.iter().zip(expected) {
        if a != e {
            return Err(format!(
                "{what}: {} differs from the model ({} rows against {})",
                e.0,
                a.1.len(),
                e.1.len()
            ));
        }
    }
    Err(format!("{what}: not the tables the model has"))
}

fn same_outcome(what: &str, ours: &[bool], model: &[bool], script: &[String]) -> Check {
    match ours.iter().zip(model).position(|(a, b)| a != b) {
        None => Ok(()),
        Some(at) => Err(format!(
            "{what}: `{}` {} here and {} in the model",
            script[at],
            if ours[at] { "succeeded" } else { "failed" },
            if model[at] { "succeeded" } else { "failed" },
        )),
    }
}

fn writing(twin: &Connection) -> bool {
    twin.transaction_state(None::<&str>).unwrap() == TransactionState::Write
}

/// A name for a file of this test, in the system's temporary directory.
fn scratch_file() -> PathBuf {
    static NEXT: AtomicU64 = AtomicU64::new(0);
    let n = NEXT.fetch_add(1, Ordering::Relaxed);
    std::env::temp_dir().join(format!("forklite-model-{}-{n}.db", std::process::id()))
}

/// How a script runs on an open fork that has no transaction open.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
enum Wrap {
    Autocommit,
    Commit,
    Rollback,
}

/// What the closure of a `read` leaves behind on its connection.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
enum Leave {
    Nothing,
    /// A transaction that was never ended.
    Transaction,
    /// A temporary table with a row in it.
    TempTable,
    /// An attached database.
    Attached,
}

/// What a script run inside a transaction that was handed out does besides
/// its statements.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
enum Inside {
    Nothing,
    /// It leaves a temporary table, so the connection cannot be reused.
    TempTable,
    /// It ends the transaction itself, with `COMMIT`. What it and later
    /// scripts write is then written outside any transaction, and
    /// `OpenTransaction::commit` has nothing to commit.
    Commits,
    /// The same with `ROLLBACK`.
    RollsBack,
}

/// A statement that changes the schema, if its table is there. Scripts
/// change the schema now and then; this makes two versions with different
/// schemas and the same schema cookie common, which is the case a reused
/// connection must not get wrong.
fn schema_change(kind: u8) -> String {
    let n = kind % 4;
    match kind / 4 % 4 {
        0 => format!("CREATE TABLE IF NOT EXISTS extra{n}(id INTEGER PRIMARY KEY, a)"),
        1 => format!("ALTER TABLE t{n} ADD COLUMN more{} INTEGER DEFAULT 3", kind / 16 % 3),
        2 => format!("CREATE INDEX IF NOT EXISTS j{n}_v ON t{n}(v)"),
        _ => format!("DROP TABLE IF EXISTS t{n}"),
    }
}

/// A script, after a change of schema when `ddl` is set.
fn work(seed: u32, ddl: Option<u8>) -> Vec<String> {
    let mut work = script(&mut Rng(u64::from(seed)));
    if let Some(kind) = ddl {
        work.insert(0, schema_change(kind));
    }
    work
}

/// What a closure can tell about who used its connection before.
#[derive(Debug, PartialEq, Eq)]
struct Entry {
    rowid: i64,
    in_transaction: bool,
    temporary_objects: i64,
    attached_databases: i64,
}

impl Entry {
    /// A connection nobody used: the model opens one for every use.
    fn new(in_transaction: bool) -> Entry {
        Entry { rowid: 0, in_transaction, temporary_objects: 0, attached_databases: 0 }
    }

    fn of(conn: &Connection) -> forklite::rusqlite::Result<Entry> {
        Ok(Entry {
            rowid: conn.last_insert_rowid(),
            in_transaction: !conn.is_autocommit(),
            temporary_objects: conn.query_row(
                "SELECT count(*) FROM sqlite_temp_schema",
                [],
                |r| r.get(0),
            )?,
            attached_databases: conn.query_row(
                "SELECT count(*) FROM pragma_database_list WHERE name NOT IN ('main', 'temp')",
                [],
                |r| r.get(0),
            )?,
        })
    }
}

/// One operation. A position is taken modulo the number of snapshots or
/// forks alive when the operation runs, so every list of operations is
/// valid and any part of it can be removed while shrinking. An operation on
/// a fork does nothing when no fork is open.
#[derive(Clone, Debug)]
enum Op {
    /// `Snapshot::apply` with a closure that succeeds, and changes the
    /// schema first when `ddl` is set.
    Apply { at: usize, seed: u32, ddl: Option<u8> },
    /// `Snapshot::apply` with a closure that writes and then fails.
    ApplyFails { at: usize, seed: u32 },
    /// `Snapshot::read` with a closure that writes, changes the schema when
    /// `ddl` is set, and may leave its connection in a state the next user
    /// must not find.
    Read { at: usize, seed: u32, ddl: Option<u8>, leave: Leave },
    /// `Snapshot::fork`, or `Db::fork` when `of_head` is set. The fork stays
    /// open.
    Fork { at: usize, of_head: bool },
    /// Statements on an open fork, after a change of schema when `ddl` is
    /// set.
    Exec { fork: usize, seed: u32, ddl: Option<u8>, wrap: Wrap, vacuum: bool },
    /// Opens a transaction on a fork, writes, and leaves it open.
    Begin { fork: usize, seed: u32, immediate: bool },
    /// Ends the transaction a fork has open.
    End { fork: usize, commit: bool },
    /// A fork that changes the schema once and is frozen at once.
    Alter { at: usize, kind: u8 },
    /// `Fork::snapshot`.
    Freeze { fork: usize },
    /// `Fork::fork`.
    Branch { fork: usize },
    /// `Fork::into_snapshot`.
    IntoSnapshot { fork: usize },
    /// Drops a snapshot that is not the head.
    DropSnapshot { at: usize },
    /// Drops a fork, or calls `Fork::discard`.
    DropFork { fork: usize, discard: bool },
    /// `Db::promote`.
    Promote { at: usize },
    /// `Db::compare_and_promote`, expecting the head (`None`) or another
    /// snapshot.
    CompareAndPromote { expected: Option<usize>, winner: usize },
    /// `Db::head`.
    Head,
    /// `Snapshot::export_bytes` then `Db::import_bytes`, or the same through
    /// a file.
    ExportImport { at: usize, seed: u32, through_a_file: bool },
    /// `Snapshot::begin`. The transaction stays open.
    TxBegin { at: usize },
    /// Statements on the connection of a transaction that was handed out,
    /// after a change of schema when `ddl` is set.
    TxRun { tx: usize, seed: u32, ddl: Option<u8>, inside: Inside },
    /// `OpenTransaction::commit`.
    TxCommit { tx: usize },
    /// Drops a transaction that was handed out, or calls
    /// `OpenTransaction::rollback`.
    TxAbandon { tx: usize, rollback: bool },
    /// Two transactions handed out on one snapshot, open at once, each
    /// committed after one change of schema. The two snapshots they give
    /// have the parent and the schema cookie in common, and not the schema.
    TxSiblings { at: usize, kinds: [u8; 2] },
    /// The same of two forks: both open on one snapshot, one change of
    /// schema each, and each frozen with `Fork::into_snapshot`.
    ForkSiblings { at: usize, kinds: [u8; 2] },
}

struct Version {
    snapshot: Snapshot,
    twin: Connection,
}

struct Open {
    fork: Fork,
    /// In the same transaction state as the fork's connection.
    twin: Connection,
}

struct Pending {
    tx: OpenTransaction,
    /// In a transaction where the real one is, and holding what it holds.
    twin: Connection,
}

struct Model {
    db: Db,
    opts: Options,
    versions: Vec<Version>,
    /// The position in `versions` of the head.
    head: usize,
    forks: Vec<Open>,
    /// The transactions that were handed out and have not ended.
    txs: Vec<Pending>,
    promotions: u64,
    /// Forks open in the process before this model opened any.
    forks_before: usize,
    /// Pages alive in the process before this model made any.
    pages_before: usize,
}

impl Model {
    /// A database with two snapshots: the empty one it was born with, and
    /// the head, three tables of `rows` rows.
    fn new(opts: Options, rows: u64, seed: u32) -> Result<Model, String> {
        let pages_before = live_pages();
        let db = ok(Db::new(opts.clone()), "Db::new")?;
        let forks_before = db.stats().live_forks;
        let empty = Version { snapshot: db.head(), twin: Connection::open_in_memory().unwrap() };
        let mut rng = Rng(u64::from(seed));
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
        let twin = deep_copy(&empty.twin);
        twin.execute_batch("BEGIN").unwrap();
        assert!(run_sql(&twin, &setup).iter().all(|ok| *ok), "the setup fails on stock SQLite");
        twin.execute_batch("COMMIT").unwrap();
        let (loaded, root) = ok(empty.snapshot.apply(|tx| Ok(run_sql(tx, &setup))), "the setup")?;
        ensure!(loaded.iter().all(|ok| *ok), "a statement of the setup failed");
        let previous = db.promote(&root);
        ensure!(
            previous.ptr_eq(&empty.snapshot),
            "the first promote did not return the empty head"
        );
        let model = Model {
            db,
            opts,
            versions: vec![empty, Version { snapshot: root, twin }],
            head: 1,
            forks: Vec::new(),
            txs: Vec::new(),
            promotions: 1,
            forks_before,
            pages_before,
        };
        model.verify_everything()?;
        Ok(model)
    }

    /// A snapshot equals its twin, through a pooled connection and through
    /// a new one, and passes SQLite's integrity check.
    fn verify(&self, at: usize) -> Check {
        let version = &self.versions[at];
        let expected = dump(&version.twin).unwrap();
        let (pooled, check) =
            ok(version.snapshot.read(|c| Ok((dump(c)?, integrity(c)?))), "a read")?;
        same(&format!("snapshot {at}, pooled read"), &pooled, &expected)?;
        ensure!(check == "ok", "snapshot {at}: integrity_check says {check}");
        let fork = ok(version.snapshot.fork(), "a fork")?;
        let fresh = ok(dump(fork.conn()), "a dump through a new connection")?;
        same(&format!("snapshot {at}, new connection"), &fresh, &expected)
    }

    /// An open fork shows what its twin shows, in the same transaction
    /// state.
    fn verify_fork(&self, i: usize) -> Check {
        let open = &self.forks[i];
        let conn = open.fork.conn();
        let ours = ok(conn.transaction_state(None::<&str>), "transaction_state")?;
        let model = open.twin.transaction_state(None::<&str>).unwrap();
        ensure!(ours == model, "fork {i}: transaction state {ours:?}, {model:?} in the model");
        ensure!(
            conn.is_autocommit() == open.twin.is_autocommit(),
            "fork {i}: autocommit is {}, the opposite in the model",
            conn.is_autocommit()
        );
        let seen = ok(dump(conn), "a dump of a fork")?;
        same(&format!("fork {i}"), &seen, &dump(&open.twin).unwrap())?;
        let stats = open.fork.stats();
        ensure!(
            stats.unique_pages as u64 <= stats.total_pages,
            "fork {i} owns {} pages of a database of {}",
            stats.unique_pages,
            stats.total_pages
        );
        for (j, other) in self.forks.iter().enumerate() {
            ensure!(i == j || other.fork.id() != open.fork.id(), "forks {i} and {j} share an id");
        }
        Ok(())
    }

    /// A transaction that was handed out shows what its twin shows, and is
    /// inside a transaction where its twin is.
    fn verify_tx(&self, i: usize) -> Check {
        let pending = &self.txs[i];
        let Some(conn) = pending.tx.conn() else {
            return Err(format!("transaction {i} has no connection and was never ended"));
        };
        ensure!(
            conn.is_autocommit() == pending.twin.is_autocommit(),
            "transaction {i}: autocommit is {}, the opposite in the model",
            conn.is_autocommit()
        );
        let seen = ok(dump(conn), "a dump inside a transaction")?;
        same(&format!("transaction {i}"), &seen, &dump(&pending.twin).unwrap())
    }

    /// `Db::head` is the snapshot the model has as the head.
    fn verify_head(&self) -> Check {
        let head = self.db.head();
        let model = &self.versions[self.head];
        ensure!(head.ptr_eq(&model.snapshot), "the head is not the snapshot last promoted");
        ensure!(
            head.page_count() == model.snapshot.page_count(),
            "the head has {} pages and the snapshot promoted has {}",
            head.page_count(),
            model.snapshot.page_count()
        );
        let promotions = self.db.stats().promotions;
        ensure!(
            promotions == self.promotions,
            "the database counts {promotions} promotions, the model {}",
            self.promotions
        );
        let seen = ok(head.read(dump), "a read of the head")?;
        same("the head", &seen, &dump(&model.twin).unwrap())
    }

    fn verify_everything(&self) -> Check {
        for at in 0..self.versions.len() {
            self.verify(at)?;
        }
        for i in 0..self.forks.len() {
            self.verify_fork(i)?;
        }
        for i in 0..self.txs.len() {
            self.verify_tx(i)?;
        }
        self.verify_head()
    }

    fn add(&mut self, snapshot: Snapshot, twin: Connection) -> Check {
        self.versions.push(Version { snapshot, twin });
        self.verify(self.versions.len() - 1)
    }

    /// The position of an open fork, if there is one.
    fn open_fork(&self, fork: usize) -> Option<usize> {
        (!self.forks.is_empty()).then(|| fork % self.forks.len())
    }

    /// The position of a transaction that was handed out, if there is one.
    fn open_tx(&self, tx: usize) -> Option<usize> {
        (!self.txs.is_empty()).then(|| tx % self.txs.len())
    }

    fn step(&mut self, op: &Op) -> Check {
        let versions = self.versions.len();
        match *op {
            Op::Apply { at, seed, ddl } => {
                let at = at % versions;
                let work = work(seed, ddl);
                let twin = deep_copy(&self.versions[at].twin);
                twin.execute_batch("BEGIN").unwrap();
                let expected = run_sql(&twin, &work);
                twin.execute_batch("COMMIT").unwrap();
                let applied =
                    self.versions[at].snapshot.apply(|tx| Ok((Entry::of(tx)?, run_sql(tx, &work))));
                let ((entry, outcome), snapshot) = ok(applied, "apply")?;
                // The copy is new to the closure, whoever used the
                // connection before.
                ensure!(entry == Entry::new(true), "apply began on a used connection: {entry:?}");
                same_outcome("apply", &outcome, &expected, &work)?;
                self.add(snapshot, twin)?;
                self.verify(at)
            }
            Op::ApplyFails { at, seed } => {
                let at = at % versions;
                let work = work(seed, None);
                let failed = self.versions[at].snapshot.apply(|tx| {
                    run_sql(tx, &work);
                    tx.execute_batch("SELECT * FROM no_such_table")
                });
                match failed {
                    Err(Error::Sqlite(_)) => {}
                    Err(e) => return Err(format!("a failing closure made apply fail with: {e}")),
                    Ok(_) => return Err("apply kept the work of a closure that failed".to_owned()),
                }
                self.verify(at)
            }
            Op::Read { at, seed, ddl, leave } => {
                let at = at % versions;
                let mut work = work(seed, ddl);
                match leave {
                    Leave::Nothing => {}
                    Leave::Transaction => work.insert(0, "BEGIN".to_owned()),
                    Leave::TempTable => {
                        work.push(
                            "CREATE TEMP TABLE leftover(id INTEGER PRIMARY KEY, a)".to_owned(),
                        );
                        work.push("INSERT INTO leftover(a) VALUES (1)".to_owned());
                    }
                    Leave::Attached => work.push("ATTACH DATABASE ':memory:' AS other".to_owned()),
                }
                // The closure sees its own writes, as on a copy it may
                // spoil; the snapshot keeps none of them.
                let scratch = deep_copy(&self.versions[at].twin);
                let expected = run_sql(&scratch, &work);
                let read = self.versions[at].snapshot.read(|c| {
                    let entry = Entry::of(c)?;
                    let outcome = run_sql(c, &work);
                    Ok((entry, outcome, dump(c)?))
                });
                let (entry, outcome, seen) = ok(read, "read")?;
                ensure!(entry == Entry::new(false), "read began on a used connection: {entry:?}");
                same_outcome("read", &outcome, &expected, &work)?;
                same("what the closure of read saw", &seen, &dump(&scratch).unwrap())?;
                self.verify(at)
            }
            Op::Fork { at, of_head } => {
                let at = if of_head { self.head } else { at % versions };
                let fork = if of_head { self.db.fork() } else { self.versions[at].snapshot.fork() };
                let twin = deep_copy(&self.versions[at].twin);
                self.forks.push(Open { fork: ok(fork, "fork")?, twin });
                self.verify_fork(self.forks.len() - 1)
            }
            Op::Exec { fork, seed, ddl, wrap, vacuum } => {
                let Some(i) = self.open_fork(fork) else { return Ok(()) };
                let open = &self.forks[i];
                let conn = open.fork.conn();
                let work = work(seed, ddl);
                // Inside a transaction left open, the statements join it.
                let wrap = if open.twin.is_autocommit() { wrap } else { Wrap::Autocommit };
                if wrap != Wrap::Autocommit {
                    ok(conn.execute_batch("BEGIN"), "BEGIN on a fork")?;
                    open.twin.execute_batch("BEGIN").unwrap();
                }
                let (ours, model) = (run_sql(conn, &work), run_sql(&open.twin, &work));
                same_outcome("a fork", &ours, &model, &work)?;
                let end = match wrap {
                    Wrap::Autocommit => None,
                    Wrap::Commit => Some("COMMIT"),
                    Wrap::Rollback => Some("ROLLBACK"),
                };
                if let Some(end) = end {
                    ok(conn.execute_batch(end), "the end of a transaction on a fork")?;
                    open.twin.execute_batch(end).unwrap();
                }
                if vacuum && open.twin.is_autocommit() {
                    ok(conn.execute_batch("VACUUM"), "VACUUM on a fork")?;
                    open.twin.execute_batch("VACUUM").unwrap();
                }
                self.verify_fork(i)
            }
            Op::Begin { fork, seed, immediate } => {
                let Some(i) = self.open_fork(fork) else { return Ok(()) };
                let open = &self.forks[i];
                let conn = open.fork.conn();
                if open.twin.is_autocommit() {
                    let begin = if immediate { "BEGIN IMMEDIATE" } else { "BEGIN" };
                    ok(conn.execute_batch(begin), "BEGIN on a fork")?;
                    open.twin.execute_batch(begin).unwrap();
                }
                let work = work(seed, None);
                let (ours, model) = (run_sql(conn, &work), run_sql(&open.twin, &work));
                same_outcome("a fork in a transaction", &ours, &model, &work)?;
                self.verify_fork(i)
            }
            Op::End { fork, commit } => {
                let Some(i) = self.open_fork(fork) else { return Ok(()) };
                let open = &self.forks[i];
                if open.twin.is_autocommit() {
                    return Ok(());
                }
                let end = if commit { "COMMIT" } else { "ROLLBACK" };
                ok(open.fork.conn().execute_batch(end), "the end of a transaction on a fork")?;
                open.twin.execute_batch(end).unwrap();
                self.verify_fork(i)
            }
            Op::Alter { at, kind } => {
                let at = at % versions;
                let change = schema_change(kind);
                let fork = ok(self.versions[at].snapshot.fork(), "fork")?;
                let twin = deep_copy(&self.versions[at].twin);
                let (ours, model) = (
                    fork.conn().execute_batch(&change).is_ok(),
                    twin.execute_batch(&change).is_ok(),
                );
                ensure!(
                    ours == model,
                    "`{change}` on a fork: {ours} here and {model} in the model"
                );
                let snapshot = ok(fork.into_snapshot(), "into_snapshot")?;
                self.add(snapshot, twin)
            }
            Op::Freeze { fork } => {
                let Some(i) = self.open_fork(fork) else { return Ok(()) };
                let open = &self.forks[i];
                match (open.fork.snapshot(), writing(&open.twin)) {
                    (Err(Error::TransactionOpen), true) => {}
                    (Ok(snapshot), false) => {
                        let twin = deep_copy(&open.twin);
                        self.add(snapshot, twin)?;
                    }
                    (Ok(_), true) => {
                        return Err("Fork::snapshot froze a fork in a write transaction".to_owned());
                    }
                    (Err(e), _) => return Err(format!("Fork::snapshot failed: {e}")),
                }
                // The fork goes on as it was.
                self.verify_fork(i)
            }
            Op::Branch { fork } => {
                let Some(i) = self.open_fork(fork) else { return Ok(()) };
                let open = &self.forks[i];
                match (open.fork.fork(), writing(&open.twin)) {
                    (Err(Error::TransactionOpen), true) => {}
                    (Ok(child), false) => {
                        let twin = deep_copy(&open.twin);
                        self.forks.push(Open { fork: child, twin });
                        self.verify_fork(self.forks.len() - 1)?;
                    }
                    (Ok(_), true) => {
                        return Err("Fork::fork forked a fork in a write transaction".to_owned());
                    }
                    (Err(e), _) => return Err(format!("Fork::fork failed: {e}")),
                }
                self.verify_fork(i)
            }
            Op::IntoSnapshot { fork } => {
                let Some(i) = self.open_fork(fork) else { return Ok(()) };
                let open = self.forks.remove(i);
                match (open.fork.into_snapshot(), writing(&open.twin)) {
                    (Err(Error::TransactionOpen), true) => Ok(()),
                    (Ok(snapshot), false) => self.add(snapshot, deep_copy(&open.twin)),
                    (Ok(_), true) => {
                        Err("Fork::into_snapshot froze a fork in a write transaction".to_owned())
                    }
                    (Err(e), _) => Err(format!("Fork::into_snapshot failed: {e}")),
                }
            }
            Op::DropSnapshot { at } => {
                let mut at = at % versions;
                if at == self.head {
                    at = (at + 1) % versions;
                }
                // The model has no twin for a head it cannot name, so the
                // snapshot that is the head stays.
                if at != self.head {
                    self.versions.remove(at);
                    if at < self.head {
                        self.head -= 1;
                    }
                }
                self.verify_head()
            }
            Op::DropFork { fork, discard } => {
                let Some(i) = self.open_fork(fork) else { return Ok(()) };
                let open = self.forks.remove(i);
                if discard {
                    open.fork.discard();
                }
                Ok(())
            }
            Op::Promote { at } => {
                let at = at % versions;
                let previous = self.db.promote(&self.versions[at].snapshot);
                ensure!(
                    previous.ptr_eq(&self.versions[self.head].snapshot),
                    "promote did not return the head it replaced"
                );
                self.head = at;
                self.promotions += 1;
                self.verify_head()
            }
            Op::CompareAndPromote { expected, winner } => {
                let winner = winner % versions;
                let expected = expected.map_or(self.head, |other| other % versions);
                let is_head = expected == self.head;
                // A snapshot that holds something else is another version
                // for certain. One that holds the same may be the head
                // itself under another name (a fork that wrote nothing
                // freezes to its parent), and the model does not say.
                if !is_head
                    && dump(&self.versions[expected].twin).unwrap()
                        == dump(&self.versions[self.head].twin).unwrap()
                {
                    return Ok(());
                }
                let moved = self.db.compare_and_promote(
                    &self.versions[expected].snapshot,
                    &self.versions[winner].snapshot,
                );
                match moved {
                    Ok(()) if is_head => {
                        self.head = winner;
                        self.promotions += 1;
                    }
                    Err(moved) if !is_head => ensure!(
                        moved.current.ptr_eq(&self.versions[self.head].snapshot),
                        "compare_and_promote reported a head that is not the head"
                    ),
                    Ok(()) => {
                        return Err("compare_and_promote moved a head that was not the one \
                                    expected"
                            .to_owned());
                    }
                    Err(_) => {
                        return Err("compare_and_promote refused the head itself".to_owned());
                    }
                }
                self.verify_head()
            }
            Op::Head => self.verify_head(),
            Op::ExportImport { at, seed, through_a_file } => {
                let at = at % versions;
                let version = &self.versions[at];
                let expected = dump(&version.twin).unwrap();
                let imported = if through_a_file {
                    let path = scratch_file();
                    let exported = version.snapshot.export_file(&path);
                    // The file is a database for stock SQLite too.
                    let stock = Connection::open(&path)
                        .and_then(|stock| Ok((dump(&stock)?, integrity(&stock)?)));
                    let imported = Db::import_file(&path, self.opts.clone());
                    // Whatever happened, the file does not outlive the step.
                    let _ = std::fs::remove_file(&path);
                    ok(exported, "export_file")?;
                    let (seen, check) = ok(stock, "stock SQLite on an exported file")?;
                    same("an exported file, read by stock SQLite", &seen, &expected)?;
                    ensure!(check == "ok", "integrity_check of an exported file says {check}");
                    imported
                } else {
                    Db::import_bytes(&version.snapshot.export_bytes(), self.opts.clone())
                };
                let imported = ok(imported, "an import")?;
                let head = imported.head();
                same("an imported database", &ok(head.read(dump), "a read")?, &expected)?;
                // And it is a database that works: one more step on it.
                let work = work(seed, None);
                let twin = deep_copy(&version.twin);
                twin.execute_batch("BEGIN").unwrap();
                let model = run_sql(&twin, &work);
                twin.execute_batch("COMMIT").unwrap();
                let (ours, next) =
                    ok(head.apply(|tx| Ok(run_sql(tx, &work))), "apply after import")?;
                same_outcome("apply after import", &ours, &model, &work)?;
                let seen = ok(next.read(dump), "a read after import")?;
                same("an imported database, one step later", &seen, &dump(&twin).unwrap())
            }
            Op::TxBegin { at } => {
                let at = at % versions;
                let tx = ok(self.versions[at].snapshot.begin(), "begin")?;
                let twin = deep_copy(&self.versions[at].twin);
                twin.execute_batch("BEGIN").unwrap();
                let Some(conn) = tx.conn() else {
                    return Err("begin handed out a transaction that has ended".to_owned());
                };
                // The copy is new to the caller, whoever used the
                // connection before.
                let entry = ok(Entry::of(conn), "a look at the connection of a transaction")?;
                ensure!(entry == Entry::new(true), "begin handed out a used connection: {entry:?}");
                self.txs.push(Pending { tx, twin });
                self.verify_tx(self.txs.len() - 1)?;
                self.verify(at)
            }
            Op::TxRun { tx, seed, ddl, inside } => {
                let Some(i) = self.open_tx(tx) else { return Ok(()) };
                let pending = &self.txs[i];
                let Some(conn) = pending.tx.conn() else {
                    return Err(format!("transaction {i} has no connection and was never ended"));
                };
                let mut work = work(seed, ddl);
                match inside {
                    Inside::Nothing => {}
                    Inside::TempTable => {
                        work.push(
                            "CREATE TEMP TABLE leftover(id INTEGER PRIMARY KEY, a)".to_owned(),
                        );
                        work.push("INSERT INTO leftover(a) VALUES (1)".to_owned());
                    }
                    Inside::Commits => work.push("COMMIT".to_owned()),
                    Inside::RollsBack => work.push("ROLLBACK".to_owned()),
                }
                let (ours, model) = (run_sql(conn, &work), run_sql(&pending.twin, &work));
                same_outcome("a transaction that was handed out", &ours, &model, &work)?;
                self.verify_tx(i)
            }
            Op::TxCommit { tx } => {
                let Some(i) = self.open_tx(tx) else { return Ok(()) };
                let mut pending = self.txs.remove(i);
                // Stock SQLite refuses when the scripts ended the
                // transaction themselves, and then nothing is to be kept.
                let model = pending.twin.execute_batch("COMMIT");
                let ours = pending.tx.commit();
                ensure!(pending.tx.conn().is_none(), "a transaction is still open after commit");
                ensure!(
                    matches!(pending.tx.commit(), Err(Error::Sqlite(_))),
                    "a transaction that had ended was committed"
                );
                match (ours, model) {
                    (Ok(snapshot), Ok(())) => self.add(snapshot, deep_copy(&pending.twin)),
                    (Err(Error::Sqlite(_)), Err(_)) => Ok(()),
                    (Ok(_), Err(e)) => Err(format!(
                        "commit kept a transaction that stock SQLite does not commit: {e}"
                    )),
                    (Err(e), _) => Err(format!("commit failed: {e}")),
                }
            }
            Op::TxAbandon { tx, rollback } => {
                let Some(i) = self.open_tx(tx) else { return Ok(()) };
                let mut pending = self.txs.remove(i);
                if rollback {
                    pending.tx.rollback();
                    ensure!(
                        pending.tx.conn().is_none(),
                        "a transaction is still open after rollback"
                    );
                    ensure!(
                        matches!(pending.tx.commit(), Err(Error::Sqlite(_))),
                        "a transaction that was rolled back was committed"
                    );
                }
                // What it wrote is in no snapshot: the checks that follow
                // every operation compare each one with its twin.
                Ok(())
            }
            Op::TxSiblings { at, kinds } => {
                let at = at % versions;
                let mut open = Vec::new();
                for kind in kinds {
                    let tx = ok(self.versions[at].snapshot.begin(), "begin")?;
                    let twin = deep_copy(&self.versions[at].twin);
                    twin.execute_batch("BEGIN").unwrap();
                    open.push((tx, twin, schema_change(kind)));
                }
                // Both are open before either changes anything.
                for (tx, twin, change) in &open {
                    let Some(conn) = tx.conn() else {
                        return Err("begin handed out a transaction that has ended".to_owned());
                    };
                    let (ours, model) =
                        (conn.execute_batch(change).is_ok(), twin.execute_batch(change).is_ok());
                    ensure!(
                        ours == model,
                        "`{change}` in a transaction: {ours} here and {model} in the model"
                    );
                }
                let first = self.versions.len();
                for (mut tx, twin, _) in open {
                    let snapshot = ok(tx.commit(), "commit")?;
                    twin.execute_batch("COMMIT").unwrap();
                    self.add(snapshot, twin)?;
                }
                // The first again, now that a connection has served the
                // second, and then the snapshot both began on.
                self.verify(first)?;
                self.verify(at)
            }
            Op::ForkSiblings { at, kinds } => {
                let at = at % versions;
                let mut open = Vec::new();
                for kind in kinds {
                    let fork = ok(self.versions[at].snapshot.fork(), "fork")?;
                    open.push((fork, deep_copy(&self.versions[at].twin), schema_change(kind)));
                }
                // Both are open before either changes anything.
                for (fork, twin, change) in &open {
                    let (ours, model) = (
                        fork.conn().execute_batch(change).is_ok(),
                        twin.execute_batch(change).is_ok(),
                    );
                    ensure!(
                        ours == model,
                        "`{change}` on a fork: {ours} here and {model} in the model"
                    );
                }
                let first = self.versions.len();
                for (fork, twin, _) in open {
                    self.add(ok(fork.into_snapshot(), "into_snapshot")?, twin)?;
                }
                // As for the transactions: the first after the second, and
                // then the snapshot both were forked from.
                self.verify(first)?;
                self.verify(at)
            }
        }
    }

    /// Drops every fork, every open transaction, every snapshot and the
    /// database, and checks what was alive on the way.
    fn close(self) -> Check {
        let Model { db, versions, forks, txs, forks_before, pages_before, .. } = self;
        drop(forks);
        drop(txs);
        let live_forks = db.stats().live_forks;
        drop(versions);
        // Only the head is left, and the connections that wait in the pool
        // hold no pages: every page alive is one of the head's.
        let alive = live_pages().saturating_sub(pages_before) as u64;
        let head = db.head().page_count();
        drop(db);
        ensure!(
            live_forks == forks_before,
            "{live_forks} forks alive after every fork was dropped"
        );
        ensure!(
            alive <= head,
            "{alive} pages alive with only the head left, which has {head}: something else holds \
             pages"
        );
        Ok(())
    }
}

/// One case: a database, a list of operations, and nothing left behind.
fn case(opts: Options, rows: u64, seed: u32, ops: &[Op]) -> Check {
    let before = (live_pages(), live_nodes());
    let mut model = Model::new(opts, rows, seed)?;
    for (n, op) in ops.iter().enumerate() {
        model.step(op).map_err(|why| format!("operation {n}, {op:?}: {why}"))?;
        if n % 8 == 7 {
            model.verify_everything().map_err(|why| format!("after operation {n}: {why}"))?;
        }
    }
    model.verify_everything().map_err(|why| format!("after the last operation: {why}"))?;
    model.close()?;
    let after = (live_pages(), live_nodes());
    ensure!(
        after == before,
        "{} pages and {} nodes alive after everything was dropped, {} and {} before the case",
        after.0,
        after.1,
        before.0,
        before.1
    );
    Ok(())
}

/// One case: the settings of a database, how much it starts with, and a
/// list of operations.
#[derive(Clone, Debug)]
pub struct Input {
    pool_size: usize,
    cache_pages: u32,
    lookaside: bool,
    rows: u64,
    seed: u32,
    ops: Vec<Op>,
}

pub fn input() -> impl Strategy<Value = Input> {
    (
        0usize..4,
        prop::sample::select(vec![8u32, 64, 256]),
        any::<bool>(),
        0u64..40,
        any::<u32>(),
        proptest::collection::vec(op(), 1..40),
    )
        .prop_map(|(pool_size, cache_pages, lookaside, rows, seed, ops)| Input {
            pool_size,
            cache_pages,
            lookaside,
            rows,
            seed,
            ops,
        })
}

/// Runs one case on a database with the settings of `input` and, for the
/// rest, those of `base`. `Err` says where the real thing and the model
/// part ways.
pub fn run(input: &Input, base: &Options) -> Result<(), String> {
    let opts = Options {
        cache_pages: input.cache_pages,
        lookaside: input.lookaside,
        pool_size: input.pool_size,
        ..base.clone()
    };
    case(opts, input.rows, input.seed, &input.ops)
}

fn position() -> std::ops::Range<usize> {
    0..64
}

fn op() -> impl Strategy<Value = Op> {
    let seed = any::<u32>;
    let ddl = || prop::option::weighted(0.3, 0u8..48);
    let wrap = prop_oneof![Just(Wrap::Autocommit), Just(Wrap::Commit), Just(Wrap::Rollback)];
    let leave = prop_oneof![
        5 => Just(Leave::Nothing),
        1 => Just(Leave::Transaction),
        1 => Just(Leave::TempTable),
        1 => Just(Leave::Attached),
    ];
    let inside = prop_oneof![
        5 => Just(Inside::Nothing),
        1 => Just(Inside::TempTable),
        1 => Just(Inside::Commits),
        1 => Just(Inside::RollsBack),
    ];
    prop_oneof![
        8 => (position(), seed(), ddl()).prop_map(|(at, seed, ddl)| Op::Apply { at, seed, ddl }),
        2 => (position(), seed()).prop_map(|(at, seed)| Op::ApplyFails { at, seed }),
        4 => (position(), seed(), ddl(), leave)
            .prop_map(|(at, seed, ddl, leave)| Op::Read { at, seed, ddl, leave }),
        4 => (position(), prop::bool::weighted(0.2))
            .prop_map(|(at, of_head)| Op::Fork { at, of_head }),
        6 => (position(), seed(), ddl(), wrap, prop::bool::weighted(0.1)).prop_map(
            |(fork, seed, ddl, wrap, vacuum)| Op::Exec { fork, seed, ddl, wrap, vacuum }
        ),
        2 => (position(), seed(), any::<bool>())
            .prop_map(|(fork, seed, immediate)| Op::Begin { fork, seed, immediate }),
        2 => (position(), any::<bool>()).prop_map(|(fork, commit)| Op::End { fork, commit }),
        3 => (position(), 0u8..48).prop_map(|(at, kind)| Op::Alter { at, kind }),
        3 => position().prop_map(|fork| Op::Freeze { fork }),
        2 => position().prop_map(|fork| Op::Branch { fork }),
        2 => position().prop_map(|fork| Op::IntoSnapshot { fork }),
        2 => position().prop_map(|at| Op::DropSnapshot { at }),
        2 => (position(), any::<bool>())
            .prop_map(|(fork, discard)| Op::DropFork { fork, discard }),
        2 => position().prop_map(|at| Op::Promote { at }),
        2 => (prop::option::weighted(0.5, position()), position())
            .prop_map(|(expected, winner)| Op::CompareAndPromote { expected, winner }),
        1 => Just(Op::Head),
        1 => (position(), seed(), any::<bool>()).prop_map(|(at, seed, through_a_file)| {
            Op::ExportImport { at, seed, through_a_file }
        }),
        3 => position().prop_map(|at| Op::TxBegin { at }),
        4 => (position(), seed(), ddl(), inside)
            .prop_map(|(tx, seed, ddl, inside)| Op::TxRun { tx, seed, ddl, inside }),
        2 => position().prop_map(|tx| Op::TxCommit { tx }),
        2 => (position(), any::<bool>())
            .prop_map(|(tx, rollback)| Op::TxAbandon { tx, rollback }),
        2 => (position(), any::<[u8; 2]>()).prop_map(|(at, kinds)| Op::TxSiblings { at, kinds }),
        2 => (position(), any::<[u8; 2]>())
            .prop_map(|(at, kinds)| Op::ForkSiblings { at, kinds }),
    ]
}
