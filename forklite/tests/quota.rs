//! A page quota for the pooled calls (`Options::quota_pages`).
//!
//! With a quota a call may hold, beyond the pages of its snapshot, that
//! many pages in the files the library keeps for it: the private copy it
//! writes and the temporary files SQLite opens for it. A write that needs
//! one more fails with `SQLITE_FULL`. This file holds that to five things:
//!
//! - **The bound.** The pages alive in the process never pass what was
//!   alive before the call plus the quota, read from the process-wide
//!   counter while the call runs and not from the count the quota keeps.
//! - **All or nothing.** Every call runs beside a stock SQLite database
//!   that is given the statements that succeeded and no other. What a call
//!   keeps is what the stock database holds, and a call that was refused
//!   keeps nothing: the snapshot it began on reads as before, and passes
//!   SQLite's integrity check.
//! - **The connection.** After a refusal the connection is back in the pool
//!   or was closed and counted, and the calls that follow on it, on other
//!   snapshots, read what the stock database holds.
//! - **One count for a call.** A transaction from `begin` has one quota
//!   from its start to its end, and the next call has all of its own.
//! - **What is temporary is counted,** and only under a quota is it in
//!   files; and savepoints are refused only under a quota.
//! - **Nothing of a connection is outside the count:** not what
//!   `on_connect` allocates as it is opened, not the files SQLite's worker
//!   threads write, and not a connection that a hook or a call before told
//!   to keep what is temporary in memory.
//!
//! The counters are process-wide, so the tests of this file run one at a
//! time.

use std::sync::atomic::{AtomicBool, AtomicUsize, Ordering};
use std::sync::{Arc, Mutex, MutexGuard};

use forklite::page_table::live_pages;
use forklite::rusqlite::backup::Backup;
use forklite::rusqlite::types::Value;
use forklite::rusqlite::{self, Connection, ErrorCode};
use forklite::{Db, Error, Options, Policy, Snapshot, Stats};

static ONE_AT_A_TIME: Mutex<()> = Mutex::new(());

fn alone() -> MutexGuard<'static, ()> {
    ONE_AT_A_TIME.lock().unwrap_or_else(|poisoned| poisoned.into_inner())
}

/// 4,000 rows of some 270 bytes: about 290 pages.
const SEED: &str = "CREATE TABLE t(id INTEGER PRIMARY KEY, k INTEGER, pad TEXT);
     WITH RECURSIVE n(i) AS (SELECT 1 UNION ALL SELECT i + 1 FROM n WHERE i < 4000)
     INSERT INTO t SELECT i, i % 97, printf('%0250d', i) FROM n;";

/// Rewrites every page of the table.
const EVERY_ROW: &str = "UPDATE t SET k = k + 1";
/// One row.
const ONE_ROW: &str = "UPDATE t SET k = -7 WHERE id = 7";
/// A sort of some 3 MiB, three times what SQLite's sorter keeps in memory.
const BIG_SORT: &str = "SELECT pad || pad || pad AS p FROM t ORDER BY p DESC";
/// A temporary table of some 4 MiB, twice what SQLite keeps of a temporary
/// database in its own cache before it writes to the file.
const BIG_TEMP: &str = "CREATE TEMP TABLE x AS SELECT id, pad || pad || pad || pad AS p FROM t";
/// What a call reads to say what it sees.
const SEEN: &str = "SELECT count(*), sum(k), sum(length(pad)), max(id) FROM t";

/// The seeded database as a file image, made by a database with no quota.
fn image() -> Vec<u8> {
    let db = Db::new(Options::default()).unwrap();
    let (_, seeded) = db.head().apply(|tx| tx.execute_batch(SEED)).unwrap();
    seeded.export_bytes()
}

/// A stock SQLite database with the same seed.
fn twin() -> Connection {
    let conn = Connection::open_in_memory().unwrap();
    conn.execute_batch(SEED).unwrap();
    conn
}

fn options(quota: Option<u64>, cache_pages: u32, policy: Policy) -> Options {
    Options { quota_pages: quota, cache_pages, policy, pool_size: 1, ..Options::default() }
}

fn open(image: &[u8], opts: Options) -> (Db, Snapshot) {
    let db = Db::import_bytes(image, opts).unwrap();
    let head = db.head();
    (db, head)
}

fn is_full(e: &rusqlite::Error) -> bool {
    matches!(e, rusqlite::Error::SqliteFailure(f, _) if f.code == ErrorCode::DiskFull)
}

fn is_denied(e: &Error) -> bool {
    matches!(
        e,
        Error::Sqlite(rusqlite::Error::SqliteFailure(f, _))
            if f.code == ErrorCode::AuthorizationForStatementDenied
    )
}

fn full(e: Error) -> bool {
    match e {
        Error::Sqlite(e) => is_full(&e),
        _ => false,
    }
}

fn rows_of(conn: &Connection, sql: &str) -> rusqlite::Result<Vec<Vec<Value>>> {
    let mut stmt = conn.prepare(sql)?;
    let width = stmt.column_count();
    let mut rows = stmt.query([])?;
    let mut out = Vec::new();
    while let Some(row) = rows.next()? {
        out.push((0..width).map(|i| row.get(i)).collect::<rusqlite::Result<_>>()?);
    }
    Ok(out)
}

/// Everything a database holds: its schema and the rows of its table.
fn held(conn: &Connection) -> (Vec<Vec<Value>>, Vec<Vec<Value>>) {
    (
        rows_of(conn, "SELECT type, name, tbl_name, sql FROM sqlite_schema ORDER BY type, name")
            .unwrap(),
        rows_of(conn, "SELECT id, k, pad FROM t ORDER BY id").unwrap(),
    )
}

/// What `snapshot` holds, read on a connection of its own, which has no
/// quota and no policy, after SQLite's own check of the file.
fn held_by(snapshot: &Snapshot) -> (Vec<Vec<Value>>, Vec<Vec<Value>>) {
    let fork = snapshot.fork().unwrap();
    let check: String =
        fork.conn().query_row("PRAGMA integrity_check", [], |row| row.get(0)).unwrap();
    assert_eq!(check, "ok");
    held(fork.conn())
}

/// A stock database with what `twin` holds, copied by the backup API.
fn copy_of(twin: &Connection) -> Connection {
    let mut copy = Connection::open_in_memory().unwrap();
    Backup::new(twin, &mut copy).unwrap().step(-1).unwrap();
    copy
}

/// Runs `f`, and returns with its result the most pages that were alive in
/// the process while it ran, as another thread saw the counter.
fn watching<T>(f: impl FnOnce() -> T) -> (T, usize) {
    /// Stops the watcher when `f` is over, and when it panicked: a scope
    /// waits for its threads, and a watcher left running would hang the
    /// test that failed in the place of failing it.
    struct Stop<'a>(&'a AtomicBool);
    impl Drop for Stop<'_> {
        fn drop(&mut self) {
            self.0.store(true, Ordering::Relaxed);
        }
    }
    let stop = AtomicBool::new(false);
    let most = AtomicUsize::new(live_pages());
    let out = std::thread::scope(|scope| {
        scope.spawn(|| {
            while !stop.load(Ordering::Relaxed) {
                most.fetch_max(live_pages(), Ordering::Relaxed);
                std::hint::spin_loop();
            }
        });
        let _stop = Stop(&stop);
        let out = f();
        most.fetch_max(live_pages(), Ordering::Relaxed);
        out
    });
    (out, most.load(Ordering::Relaxed))
}

/// The pooled calls, and for a transaction that is handed out how it ends.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
enum Call {
    Apply,
    Read,
    Commit,
    Rollback,
}

const CALLS: [Call; 4] = [Call::Apply, Call::Read, Call::Commit, Call::Rollback];

/// What one call did.
struct Outcome {
    /// The snapshot the call gave, when it gave one.
    kept: Option<Snapshot>,
    /// Whether a statement or the commit failed with `SQLITE_FULL`.
    refused: bool,
}

/// Runs the statements through one pooled call on `snapshot`, and gives the
/// stock database `twin` what the call kept: every statement when an
/// `apply` or a commit succeeded, and nothing otherwise. A statement may
/// fail with `SQLITE_FULL` and with nothing else, and one that succeeds
/// here succeeds on a stock database given the same statements.
fn run(call: Call, snapshot: &Snapshot, twin: &Connection, sqls: &[String]) -> Outcome {
    match call {
        Call::Apply => {
            let applied =
                snapshot.apply(|tx| sqls.iter().try_for_each(|sql| tx.execute_batch(sql)));
            match applied {
                Ok(((), kept)) => {
                    twin.execute_batch("BEGIN").unwrap();
                    for sql in sqls {
                        twin.execute_batch(sql).unwrap_or_else(|why| panic!("twin: {sql}: {why}"));
                    }
                    twin.execute_batch("COMMIT").unwrap();
                    Outcome { kept: Some(kept), refused: false }
                }
                Err(e) => {
                    assert!(full(e), "an apply failed with something else");
                    Outcome { kept: None, refused: true }
                }
            }
        }
        Call::Read => {
            // A read commits each statement to its private copy, so it sees
            // what a stock database holds after the statements that ran.
            let (ran, seen) = snapshot
                .read(|conn| {
                    let mut ran = Vec::new();
                    for sql in sqls {
                        match conn.execute_batch(sql) {
                            Ok(()) => ran.push(true),
                            Err(e) => {
                                assert!(is_full(&e), "{sql}: {e}");
                                assert!(conn.is_autocommit());
                                ran.push(false);
                            }
                        }
                    }
                    Ok((ran, rows_of(conn, SEEN)?))
                })
                .unwrap();
            let copy = copy_of(twin);
            for (sql, _) in sqls.iter().zip(&ran).filter(|(_, ran)| **ran) {
                copy.execute_batch(sql).unwrap_or_else(|why| panic!("twin: {sql}: {why}"));
            }
            assert_eq!(seen, rows_of(&copy, SEEN).unwrap(), "what a read saw of its own writes");
            Outcome { kept: None, refused: ran.contains(&false) }
        }
        Call::Commit | Call::Rollback => {
            let mut tx = snapshot.begin().unwrap();
            twin.execute_batch("BEGIN").unwrap();
            // SQLite undoes a statement that fails, or the transaction when
            // it cannot undo less. The stock database follows whichever.
            let mut open = true;
            let mut refused = false;
            for sql in sqls {
                let conn = tx.conn().unwrap();
                match conn.execute_batch(sql) {
                    Ok(()) if open => {
                        twin.execute_batch(sql).unwrap_or_else(|why| panic!("twin: {sql}: {why}"));
                    }
                    Ok(()) => {}
                    Err(e) => {
                        assert!(is_full(&e), "{sql}: {e}");
                        refused = true;
                        if conn.is_autocommit() && open {
                            twin.execute_batch("ROLLBACK").unwrap();
                            open = false;
                        }
                    }
                }
            }
            if open {
                // What the transaction sees before it ends.
                let seen = rows_of(tx.conn().unwrap(), SEEN).unwrap();
                assert_eq!(seen, rows_of(twin, SEEN).unwrap(), "inside the transaction");
            }
            let kept = if call == Call::Commit {
                match tx.commit() {
                    Ok(kept) => {
                        assert!(open, "a commit succeeded with no transaction open");
                        twin.execute_batch("COMMIT").unwrap();
                        open = false;
                        Some(kept)
                    }
                    Err(e) => {
                        let was_full = full(e);
                        assert!(was_full || !open, "a commit failed with something else");
                        refused |= was_full;
                        None
                    }
                }
            } else {
                tx.rollback();
                None
            };
            if open {
                twin.execute_batch("ROLLBACK").unwrap();
            }
            Outcome { kept, refused }
        }
    }
}

/// The quota counters of `after` less those of `before`: calls refused and
/// pages written.
fn since(before: Stats, after: Stats) -> (u64, u64) {
    (
        after.quota_refused - before.quota_refused,
        after.quota_written_pages - before.quota_written_pages,
    )
}

/// After a call: the connection it used is idle in the pool, or was closed
/// and counted as closed. Nothing else can have become of it.
fn connection_is_accounted_for(db: &Db, before: Stats) {
    let after = db.stats();
    let closed = after.pool_discarded - before.pool_discarded;
    assert_eq!(
        after.pooled_connections as u64 + closed,
        1,
        "idle {} and closed {closed}",
        after.pooled_connections
    );
}

#[test]
fn a_call_within_its_quota_keeps_what_it_keeps_without_one() {
    let _alone = alone();
    let image = image();
    for cache in [8, 256, 4096] {
        for call in CALLS {
            let twin = twin();
            let (db, head) = open(&image, options(Some(2_000), cache, Policy::Trusted));
            let alive = live_pages();
            let sqls = [EVERY_ROW.to_owned(), ONE_ROW.to_owned()];
            let (outcome, most) = watching(|| run(call, &head, &twin, &sqls));
            assert!(!outcome.refused, "{call:?} with a cache of {cache}");
            assert_eq!(outcome.kept.is_some(), matches!(call, Call::Apply | Call::Commit));
            let stats = db.stats();
            assert_eq!(stats.quota_refused, 0);
            // Every page of the table was written, each counted once
            // however often SQLite wrote it. A transaction that is rolled
            // back wrote those that did not fit in SQLite's cache.
            let least = if call == Call::Rollback { 0 } else { 250 };
            assert!((least..=400).contains(&stats.quota_peak_pages), "peak {stats:?}");
            assert!(stats.quota_written_pages >= stats.quota_peak_pages, "{stats:?}");
            assert!(most <= alive + 2_000);
            // What the call kept is what its files held, and nothing else
            // is alive once the connection is idle.
            let kept = live_pages() - alive;
            match &outcome.kept {
                Some(_) => assert!(kept > 250 && kept as u64 <= stats.quota_peak_pages, "{kept}"),
                None => assert_eq!(kept, 0),
            }
            assert_eq!(held_by(outcome.kept.as_ref().unwrap_or(&head)), held(&twin));
            assert_eq!(stats.pooled_connections, 1, "the connection is idle in the pool");
            assert_eq!(stats.pool_discarded, 0);
        }
    }
}

#[test]
fn a_call_past_its_quota_fails_whole_and_its_connection_serves_the_next() {
    let _alone = alone();
    let image = image();
    const QUOTA: u64 = 64;
    // A cache of 8 pages meets the quota in the middle of the statement, as
    // SQLite makes room in its cache. One of 4,096 holds the statement
    // whole and meets it at the commit. So a transaction that is rolled
    // back meets it only with the small cache: with the others the pages
    // it changed never left SQLite's cache, or 39 of them did, and it ends
    // as it would without a quota.
    for cache in [8, 256, 4096] {
        for call in CALLS {
            let meets = call != Call::Rollback || cache == 8;
            let twin = twin();
            let (db, head) = open(&image, options(Some(QUOTA), cache, Policy::Trusted));
            let before = held(&twin);
            let alive = live_pages();
            let mut refusals = 0;
            for round in 0..3 {
                let stats = db.stats();
                let sqls = [EVERY_ROW.to_owned()];
                let (outcome, most) = watching(|| run(call, &head, &twin, &sqls));
                let what = format!("{call:?} with a cache of {cache}, round {round}");
                // A statement that failed in a transaction leaves the
                // transaction to commit what it had, which is nothing.
                assert_eq!(outcome.refused, meets, "{what}");
                refusals += u64::from(meets);
                assert_eq!(since(stats, db.stats()).0, u64::from(meets), "{what}");
                assert_eq!(db.stats().quota_refused, refusals);
                assert!(db.stats().quota_peak_pages <= QUOTA, "{what}: {:?}", db.stats());
                assert!(most as u64 <= alive as u64 + QUOTA, "{what}: {most} of {alive}");
                if let Some(kept) = &outcome.kept {
                    assert_eq!(held_by(kept), before, "{what}: a commit of nothing");
                }
                drop(outcome);
                assert_eq!(live_pages(), alive, "{what}: pages left behind");
                // The snapshot the call began on, and the stock database
                // that was given nothing.
                assert_eq!(held_by(&head), before, "{what}");
                assert_eq!(held(&twin), before, "{what}");
                connection_is_accounted_for(&db, stats);

                // The next calls, on that connection when it was kept: a
                // read of the snapshot, and a write that fits.
                let seen = head.read(|conn| rows_of(conn, SEEN)).unwrap();
                assert_eq!(seen, rows_of(&twin, SEEN).unwrap(), "{what}");
                let other = copy_of(&twin);
                let fits = run(Call::Apply, &head, &other, &[ONE_ROW.to_owned()]);
                assert!(!fits.refused, "{what}: a write of one row");
                assert_eq!(held_by(&fits.kept.unwrap()), held(&other), "{what}");
            }
        }
    }
}

#[test]
fn a_transaction_has_one_quota_and_the_next_call_has_its_own() {
    let _alone = alone();
    let image = image();
    let first = "UPDATE t SET k = k + 1 WHERE id BETWEEN 1 AND 1000".to_owned();
    let second = "UPDATE t SET k = k + 1 WHERE id BETWEEN 2001 AND 3000".to_owned();
    for cache in [8, 256, 4096] {
        // What each statement needs alone, and both in one transaction,
        // from a database whose quota is out of reach.
        let peak = |sqls: &[String]| {
            let (db, head) = open(&image, options(Some(1 << 40), cache, Policy::Trusted));
            assert!(!run(Call::Commit, &head, &twin(), sqls).refused);
            db.stats().quota_peak_pages
        };
        let (one, other) =
            (peak(std::slice::from_ref(&first)), peak(std::slice::from_ref(&second)));
        let both = peak(&[first.clone(), second.clone()]);
        let quota = one.max(other) + 2;
        assert!(one > 40 && other > 40 && both > quota + 30, "{one} {other} {both}");

        let twin = twin();
        let (db, head) = open(&image, options(Some(quota), cache, Policy::Trusted));
        // Together they pass the quota: at the second statement where the
        // cache is small, and otherwise at the commit, which a transaction
        // that is rolled back does not reach.
        for call in [Call::Commit, Call::Rollback, Call::Apply] {
            let beside = copy_of(&twin);
            let outcome = run(call, &head, &beside, &[first.clone(), second.clone()]);
            let meets = call != Call::Rollback || cache == 8;
            assert_eq!(outcome.refused, meets, "{call:?} with a cache of {cache}");
            // Where the second statement failed alone, the commit kept the
            // first without it, as the stock database beside it did.
            assert_eq!(held_by(outcome.kept.as_ref().unwrap_or(&head)), held(&beside));
            assert_eq!(held_by(&head), held(&twin));
        }
        // One after the other, each in a call of its own, they fit: twenty
        // times, on the one connection of the pool.
        let twin = self::twin();
        let mut at = head.clone();
        let refused = db.stats().quota_refused;
        for round in 0..20 {
            let sql = if round % 2 == 0 { &first } else { &second };
            let call = if round % 4 < 2 { Call::Commit } else { Call::Apply };
            let outcome = run(call, &at, &twin, std::slice::from_ref(sql));
            assert!(!outcome.refused, "round {round} with a cache of {cache}");
            at = outcome.kept.unwrap();
        }
        assert_eq!(held_by(&at), held(&twin));
        let stats = db.stats();
        assert_eq!(stats.quota_refused, refused);
        assert!(stats.quota_peak_pages <= quota);
        assert_eq!(stats.pool_discarded, 0, "{stats:?}");
        assert!(stats.pool_reused >= 20, "{stats:?}");
    }
}

#[test]
fn what_is_temporary_is_counted_and_only_under_a_quota_is_it_in_files() {
    let _alone = alone();
    let image = image();
    let temp_store = |head: &Snapshot| -> i64 {
        head.read(|conn| conn.query_row("PRAGMA temp_store", [], |row| row.get(0))).unwrap()
    };
    let sort = |head: &Snapshot| head.read(|conn| conn.execute_batch(BIG_SORT));
    let temp_table = |head: &Snapshot| head.read(|conn| conn.execute_batch(BIG_TEMP));
    let in_and_out = |head: &Snapshot| {
        head.read(|conn| conn.execute_batch(&format!("{BIG_TEMP}; DROP TABLE x")))
    };

    // Without a quota what is temporary is in SQLite's memory: no page of
    // the library is made for it.
    let (db, head) = open(&image, options(None, 8, Policy::Trusted));
    assert_eq!(temp_store(&head), 2, "MEMORY");
    let alive = live_pages();
    let ((), most) = watching(|| {
        sort(&head).unwrap();
        in_and_out(&head).unwrap();
    });
    assert_eq!(most, alive);
    assert_eq!((db.stats().quota_peak_pages, db.stats().quota_written_pages), (0, 0));

    // With one it is in files of the library, which count it: a sort and a
    // temporary table that pass the quota are refused, and nothing of the
    // main file was written.
    const QUOTA: u64 = 64;
    let (db, head) = open(&image, options(Some(QUOTA), 8, Policy::Trusted));
    assert_eq!(temp_store(&head), 1, "FILE");
    let before = held_by(&head);
    for (name, call) in [
        ("sort", &sort as &dyn Fn(&Snapshot) -> Result<(), Error>),
        ("temporary table", &temp_table),
        ("temporary table, dropped", &in_and_out),
    ] {
        let stats = db.stats();
        let alive = live_pages();
        let (out, most) = watching(|| call(&head));
        assert!(full(out.unwrap_err()), "{name}");
        assert_eq!(since(stats, db.stats()).0, 1, "{name}");
        assert!(db.stats().quota_peak_pages <= QUOTA, "{name}");
        assert!(most as u64 <= alive as u64 + QUOTA, "{name}");
        assert_eq!(live_pages(), alive, "{name}: pages left behind");
        connection_is_accounted_for(&db, stats);
        assert_eq!(held_by(&head), before, "{name}");
    }

    // With room for it, it runs, and the count says what it took.
    let (db, head) = open(&image, options(Some(5_000), 8, Policy::Trusted));
    let alive = live_pages();
    let (out, most) = watching(|| sort(&head));
    out.unwrap();
    let after_sort = db.stats();
    assert!(after_sort.quota_peak_pages > 300, "a sort of 3 MiB took {after_sort:?}");
    assert!(most <= alive + 5_000, "{most} of {alive}");
    // The file of a sort is closed with its statement.
    assert_eq!(live_pages(), alive);
    assert_eq!((after_sort.pooled_connections, after_sort.pool_discarded), (1, 0));

    // A temporary table that is dropped leaves its file open with the
    // pages it had. A connection that kept them would take them from the
    // quota of every call after this one, so it is closed.
    in_and_out(&head).unwrap();
    let stats = db.stats();
    assert_eq!((stats.pooled_connections, stats.pool_discarded), (0, 1), "{stats:?}");
    assert_eq!(live_pages(), alive);
    assert!(stats.quota_peak_pages > 250, "{stats:?}");
    // And so the next call has the whole quota.
    let twin = twin();
    assert!(!run(Call::Apply, &head, &twin, &[EVERY_ROW.to_owned()]).refused);
}

/// With worker threads SQLite's sorter writes its runs from several threads
/// at once, each to a file of its own. The files charge to one quota, and
/// two of them must not both take its last page.
///
/// Only a trusted call can ask for worker threads: a policy sets their
/// limit to none and refuses the pragma.
#[test]
fn a_sort_on_worker_threads_stays_within_the_quota() {
    let _alone = alone();
    let image = image();
    let seeded = held(&twin());
    for (quota, threads) in [(64_u64, 4), (64, 8), (512, 8)] {
        for round in 0..30 {
            let (db, head) = open(&image, options(Some(quota), 8, Policy::Trusted));
            let (before, fresh) = (live_pages(), db.stats());
            let (sorted, most) = watching(|| {
                head.read(|conn| {
                    conn.execute_batch(&format!("PRAGMA threads={threads}"))?;
                    let mut stmt = conn.prepare(BIG_SORT)?;
                    let mut rows = stmt.query([])?;
                    while rows.next()?.is_some() {}
                    Ok(())
                })
            });
            let what = format!("quota {quota}, {threads} threads, round {round}");
            assert!(sorted.is_err_and(full), "{what}: the sort does not fit");
            let over = u64::try_from(most.saturating_sub(before)).unwrap();
            assert!(over <= quota, "{what}: {over} pages alive beyond the snapshot");
            let stats = db.stats();
            assert_eq!(stats.quota_peak_pages, quota, "{what}");
            assert_eq!(stats.quota_refused, 1, "{what}");
            assert_eq!(live_pages(), before, "{what}: the files of the sort are closed");
            connection_is_accounted_for(&db, fresh);
            // The snapshot is what it was, and the next call is served.
            assert_eq!(held_by(&head), seeded, "{what}");
            let rows: i64 = head
                .read(|conn| conn.query_row("SELECT count(*) FROM t", [], |r| r.get(0)))
                .unwrap();
            assert_eq!(rows, 4000, "{what}");
        }
    }
    // The pragma is what a policy refuses.
    for policy in [Policy::ReadOnly, Policy::Dml, Policy::DmlDdl] {
        let (_db, head) = open(&image, options(Some(64), 8, policy));
        let asked = head.read(|conn| conn.execute_batch("PRAGMA threads=4"));
        assert!(asked.is_err_and(|e| is_denied(&e)), "{policy:?} lets a call ask for threads");
    }
}

/// The options of `options`, with a hook that runs `sql` on every
/// connection the database opens for a pooled call.
fn with_hook(quota: Option<u64>, policy: Policy, sql: &'static str) -> Options {
    Options {
        on_connect: Some(Arc::new(move |conn| conn.execute_batch(sql))),
        ..options(quota, 8, policy)
    }
}

fn is_misuse(e: &Error) -> bool {
    matches!(
        e,
        Error::Sqlite(rusqlite::Error::SqliteFailure(f, _)) if f.code == ErrorCode::ApiMisuse
    )
}

/// `Options::on_connect` runs when a connection is opened, which is inside
/// the call the connection is opened for. What it allocates is that
/// call's: a connection is not opened with room the call does not have.
#[test]
fn what_on_connect_allocates_is_within_the_quota_of_the_call() {
    let _alone = alone();
    let image = image();
    let seeded = held(&twin());
    // A connection with a quota far above what follows is opened and
    // closed first, so that the next one is given what this one used and
    // not something new.
    let (wide, head) = open(&image, options(Some(1 << 20), 8, Policy::Trusted));
    head.read(|conn| conn.execute_batch(BIG_TEMP)).unwrap();
    drop((head, wide));

    // A hook that makes a temporary table of some 1,300 pages.
    let (db, head) = open(&image, with_hook(Some(64), Policy::Trusted, BIG_TEMP));
    let before = live_pages();
    for call in 1..=3_u64 {
        let (seen, most) = watching(|| head.read(|conn| rows_of(conn, SEEN)));
        let what = format!("call {call}");
        assert!(seen.is_err_and(full), "{what}: the hook does not fit in the quota");
        let over = u64::try_from(most.saturating_sub(before)).unwrap();
        assert!(over <= 64, "{what}: {over} pages alive beyond the snapshot");
        assert_eq!(live_pages(), before, "{what}: the connection is closed");
        // Each call that had no connection is a call that was refused.
        let stats = db.stats();
        assert_eq!((stats.quota_peak_pages, stats.quota_refused), (64, call), "{what}");
        assert_eq!((stats.pool_opened, stats.pooled_connections), (0, 0), "{what}");
    }
    assert_eq!(held_by(&head), seeded);

    // With room for the hook, the call has what the hook left of its
    // quota: one such table is some 1,300 pages, and two are some 2,000.
    let (db, head) = open(&image, with_hook(Some(1536), Policy::Trusted, BIG_TEMP));
    let before = live_pages();
    let (seen, most) = watching(|| {
        head.read(|conn| {
            let made: i64 = conn.query_row("SELECT count(*) FROM temp.x", [], |r| r.get(0))?;
            assert_eq!(made, 4000);
            conn.execute_batch("CREATE TEMP TABLE y AS SELECT * FROM temp.x")
        })
    });
    assert!(seen.is_err_and(full), "two such tables do not fit in 1,536 pages");
    let over = u64::try_from(most.saturating_sub(before)).unwrap();
    assert!(over <= 1536, "{over} pages alive beyond the snapshot");
    let stats = db.stats();
    assert_eq!((stats.quota_peak_pages, stats.quota_refused), (1536, 1));
    // What the hook wrote is in the count of the call: every page the
    // call held was written at least once.
    assert!(stats.quota_written_pages >= 1536, "{stats:?}");
    assert_eq!((stats.pool_opened, stats.pool_discarded), (1, 1), "{stats:?}");
    assert_eq!(live_pages(), before);
    assert_eq!(held_by(&head), seeded);
}

/// A quota counts what is temporary because it is in files. A hook that
/// sends it back to memory is refused, and so is every call that would
/// have run on its connection; a call that does it loses the connection.
#[test]
fn what_is_temporary_stays_in_files_under_a_quota() {
    let _alone = alone();
    let image = image();
    const TO_MEMORY: &str = "PRAGMA temp_store=MEMORY";
    for policy in [Policy::Trusted, Policy::ReadOnly, Policy::Dml, Policy::DmlDdl] {
        let (db, head) = open(&image, with_hook(Some(64), policy, TO_MEMORY));
        let before = live_pages();
        for _ in 0..2 {
            let sorted = head.read(|conn| conn.execute_batch(BIG_SORT));
            let e = sorted.expect_err("a sort ran on a connection that counts nothing temporary");
            assert!(is_misuse(&e), "{policy:?}: {e}");
            assert!(e.to_string().contains("temp_store"), "{policy:?}: {e}");
        }
        let stats = db.stats();
        assert_eq!((stats.pool_opened, stats.pooled_connections), (0, 0), "{policy:?}");
        assert_eq!(live_pages(), before, "{policy:?}");
        // Without a quota the setting is the caller's to make.
        let (_db, head) = open(&image, with_hook(None, policy, TO_MEMORY));
        head.read(|conn| conn.execute_batch(BIG_SORT)).unwrap();
        // And a hook that names the setting a quota needs changes nothing.
        let (_db, head) = open(&image, with_hook(Some(64), policy, "PRAGMA temp_store=FILE"));
        assert!(head.read(|conn| conn.execute_batch(BIG_SORT)).is_err_and(full), "{policy:?}");
    }

    // A trusted call can make the setting too. What it runs afterwards is
    // its own affair, and the call after it is not served by a connection
    // that counts nothing temporary.
    let (db, head) = open(&image, options(Some(64), 8, Policy::Trusted));
    let before = db.stats();
    head.read(|conn| conn.execute_batch(TO_MEMORY)).unwrap();
    let after = db.stats();
    assert_eq!(after.pool_discarded - before.pool_discarded, 1, "the connection was kept");
    assert_eq!(after.pooled_connections, 0);
    let (setting, sorted) = head
        .read(|conn| {
            let setting: i64 = conn.query_row("PRAGMA temp_store", [], |row| row.get(0))?;
            Ok((setting, conn.execute_batch(BIG_SORT).is_err_and(|e| is_full(&e))))
        })
        .unwrap();
    assert_eq!((setting, sorted), (1, true), "FILE, and a sort that is counted");
    // A policy refuses the pragma, so there the call cannot.
    for policy in [Policy::ReadOnly, Policy::Dml, Policy::DmlDdl] {
        let (_db, head) = open(&image, options(Some(64), 8, policy));
        let asked = head.read(|conn| conn.execute_batch(TO_MEMORY));
        assert!(
            asked.is_err_and(|e| is_denied(&e)),
            "{policy:?} lets a call move what is temporary"
        );
    }
}

#[test]
fn savepoints_are_refused_under_a_quota_and_only_there() {
    let _alone = alone();
    let image = image();
    const NESTED: &str = "SAVEPOINT a; UPDATE t SET k = 0 WHERE id = 1; RELEASE a";
    for policy in [Policy::Trusted, Policy::Dml, Policy::DmlDdl] {
        // Without a quota each of these presets lets a savepoint through.
        let (_db, head) = open(&image, options(None, 256, policy));
        head.apply(|tx| tx.execute_batch(NESTED)).unwrap();
        head.read(|conn| conn.execute_batch("SAVEPOINT a")).unwrap();
        let mut tx = head.begin().unwrap();
        tx.conn().unwrap().execute_batch(NESTED).unwrap();
        tx.commit().unwrap();

        let (db, head) = open(&image, options(Some(1_000), 256, policy));
        let before = held_by(&head);
        assert!(
            is_denied(&head.apply(|tx| tx.execute_batch(NESTED)).map(|_| ()).unwrap_err()),
            "{policy:?}"
        );
        for sql in ["SAVEPOINT a", "RELEASE a", "ROLLBACK TO a"] {
            assert!(is_denied(&head.read(|conn| conn.execute_batch(sql)).unwrap_err()), "{sql}");
        }
        let mut tx = head.begin().unwrap();
        let denied = tx.conn().unwrap().execute_batch(NESTED).unwrap_err();
        assert_eq!(denied.sqlite_error_code(), Some(ErrorCode::AuthorizationForStatementDenied));
        // The transaction is the library's and is not a savepoint: it
        // commits, and so does the one `apply` opens.
        tx.conn().unwrap().execute_batch(ONE_ROW).unwrap();
        let kept = tx.commit().unwrap();
        let ((), applied) = head.apply(|tx| tx.execute_batch(ONE_ROW)).unwrap();
        assert_eq!(held_by(&kept), held_by(&applied));
        assert_ne!(held_by(&kept), before);
        assert_eq!(held_by(&head), before);
        // A refusal by name costs no connection.
        let stats = db.stats();
        assert_eq!((stats.pool_discarded, stats.quota_refused), (0, 0), "{stats:?}");
    }
}

#[test]
fn each_connection_has_a_quota_of_its_own() {
    let _alone = alone();
    let image = image();
    let update = "UPDATE t SET k = k + 1 WHERE id BETWEEN 1 AND 1000";
    let (probe, probe_head) = open(&image, options(Some(1 << 40), 256, Policy::Trusted));
    probe_head.apply(|tx| tx.execute_batch(update)).unwrap();
    let needs = probe.stats().quota_peak_pages;
    assert!(needs > 40, "{needs}");

    // Four threads, each writing at the same time what takes most of one
    // quota: together they hold three times the quota and more.
    let quota = needs + 8;
    let opts = Options { pool_size: 4, ..options(Some(quota), 256, Policy::Trusted) };
    let (db, head) = open(&image, opts);
    let alive = live_pages();
    let (sums, most) = watching(|| {
        std::thread::scope(|scope| {
            let threads: Vec<_> = (0..4)
                .map(|_| {
                    scope.spawn(|| {
                        let mut at = head.clone();
                        for _ in 0..25 {
                            at = at.apply(|tx| tx.execute_batch(update)).unwrap().1;
                        }
                        at.read(|conn| conn.query_row("SELECT sum(k) FROM t", [], |r| r.get(0)))
                            .unwrap()
                    })
                })
                .collect();
            threads.into_iter().map(|t| t.join().unwrap()).collect::<Vec<i64>>()
        })
    });
    let start: i64 =
        head.read(|conn| conn.query_row("SELECT sum(k) FROM t", [], |r| r.get(0))).unwrap();
    assert_eq!(sums, vec![start + 25 * 1_000; 4]);
    let stats = db.stats();
    assert_eq!(stats.quota_refused, 0);
    assert!(stats.quota_peak_pages <= quota, "{stats:?}");
    // Each thread holds the snapshot before and the one it is making.
    assert!(most as u64 <= alive as u64 + 4 * 2 * quota, "{most} of {alive}");
    assert_eq!(stats.pool_discarded, 0);
    assert!(stats.pool_opened <= 4, "{stats:?}");
    drop(sums);
    assert_eq!(live_pages(), alive);
}

/// A generator of its own, so that a seed means the same run everywhere.
struct Rng(u64);

impl Rng {
    fn next(&mut self) -> u64 {
        self.0 ^= self.0 << 13;
        self.0 ^= self.0 >> 7;
        self.0 ^= self.0 << 17;
        self.0
    }

    fn below(&mut self, n: u64) -> u64 {
        self.next() % n
    }
}

fn statement(rng: &mut Rng) -> String {
    let from = rng.below(4_200);
    match rng.below(12) {
        0..=2 => format!(
            "UPDATE t SET k = k + 1 WHERE id BETWEEN {from} AND {}",
            from + rng.below(1_500)
        ),
        3 | 4 => format!(
            "UPDATE t SET pad = pad || 'more' WHERE id BETWEEN {from} AND {}",
            from + rng.below(600)
        ),
        5 | 6 => format!(
            "INSERT INTO t(k, pad) SELECT k, pad FROM t WHERE id BETWEEN {from} AND {}",
            from + rng.below(400)
        ),
        7 => format!("DELETE FROM t WHERE id BETWEEN {from} AND {}", from + rng.below(300)),
        8 => "CREATE INDEX IF NOT EXISTS by_k ON t(k, pad)".to_owned(),
        9 => "DROP INDEX IF EXISTS by_k".to_owned(),
        10 => EVERY_ROW.to_owned(),
        _ => BIG_SORT.to_owned(),
    }
}

/// Random calls of random statements under a quota, beside a stock SQLite
/// database, with every part of the header checked after each call.
fn explore(seed: u64, steps: usize) {
    let quota = [24, 80, 300, 5_000][(seed % 4) as usize];
    let cache = [8, 64, 256, 2_000][((seed / 4) % 4) as usize];
    let policy = if seed.is_multiple_of(3) { Policy::DmlDdl } else { Policy::Trusted };
    let mut rng = Rng(seed.wrapping_mul(0x9E37_79B9_7F4A_7C15) | 1);
    let twin = twin();
    let (db, mut head) = open(&image(), options(Some(quota), cache, policy));
    let mut refusals = 0;
    for step in 0..steps {
        let call = CALLS[rng.below(4) as usize];
        let sqls: Vec<String> = (0..1 + rng.below(3)).map(|_| statement(&mut rng)).collect();
        let what = format!("seed {seed} step {step}: {call:?} {sqls:?}");
        let stats = db.stats();
        let alive = live_pages();
        let (outcome, most) = watching(|| run(call, &head, &twin, &sqls));
        // A refusal is the quota's, and the quota says each one.
        assert_eq!(since(stats, db.stats()).0, u64::from(outcome.refused), "{what}");
        refusals += u64::from(outcome.refused);
        assert!(db.stats().quota_peak_pages <= quota, "{what}");
        assert!(most as u64 <= alive as u64 + quota, "{what}: {most} of {alive}");
        connection_is_accounted_for(&db, stats);
        match outcome.kept {
            Some(kept) => {
                assert!(live_pages() as u64 <= alive as u64 + quota, "{what}");
                // The snapshot before is dropped here, and its pages go.
                head = kept;
            }
            None => assert_eq!(live_pages(), alive, "{what}: pages left behind"),
        }
        assert_eq!(held_by(&head), held(&twin), "{what}");
    }
    let stats = db.stats();
    // A run in which nothing was refused, or everything, has shown little.
    if quota < 5_000 {
        assert!(refusals > 0, "seed {seed}: no call met its quota of {quota}");
    }
    assert!(stats.pool_reused > 0, "seed {seed}: {stats:?}");
}

#[test]
fn random_calls_under_a_quota_keep_what_a_stock_database_keeps() {
    let _alone = alone();
    for seed in 1..=16 {
        explore(seed, 40);
    }
}
