//! Measurement only, never to be merged: what one call holds and writes, by
//! `temp_store`. It fails on purpose at its end, so that a CI runner prints
//! the table.

use std::sync::Arc;
use std::sync::atomic::{AtomicBool, AtomicUsize, Ordering};

use forklite::page_table::live_pages;
use forklite::probe::{self, Phase};
use forklite::rusqlite::ffi;
use forklite::{Db, Options, Snapshot};

fn heap_used() -> i64 {
    unsafe { ffi::sqlite3_memory_used() }
}

/// The high-water mark since the last reset, and resets it.
fn heap_peak() -> i64 {
    unsafe { ffi::sqlite3_memory_highwater(1) }
}

struct Sampler {
    stop: Arc<AtomicBool>,
    peak: Arc<AtomicUsize>,
    thread: std::thread::JoinHandle<()>,
}

fn sampler() -> Sampler {
    let stop = Arc::new(AtomicBool::new(false));
    let peak = Arc::new(AtomicUsize::new(live_pages()));
    let (s, p) = (stop.clone(), peak.clone());
    let thread = std::thread::spawn(move || {
        while !s.load(Ordering::Relaxed) {
            p.fetch_max(live_pages(), Ordering::Relaxed);
            std::hint::spin_loop();
        }
    });
    Sampler { stop, peak, thread }
}

impl Sampler {
    fn finish(self) -> usize {
        self.stop.store(true, Ordering::Relaxed);
        self.thread.join().unwrap();
        self.peak.load(Ordering::Relaxed).max(live_pages())
    }
}

const SETUP: &str = "
    CREATE TABLE t(id INTEGER PRIMARY KEY, k INTEGER CHECK (k < 1000000000), pad TEXT);
    WITH RECURSIVE c(x) AS (SELECT 1 UNION ALL SELECT x + 1 FROM c WHERE x < 100000)
        INSERT INTO t SELECT x, (x * 7919) % 100003, hex(randomblob(100)) FROM c;
    CREATE TABLE small(id INTEGER PRIMARY KEY, v INTEGER, pad TEXT);
    WITH RECURSIVE c(x) AS (SELECT 1 UNION ALL SELECT x + 1 FROM c WHERE x < 8000)
        INSERT INTO small SELECT x, 0, hex(randomblob(100)) FROM c;";

fn base(cache_pages: u32) -> Snapshot {
    let db = Db::new(Options { cache_pages, ..Options::default() }).unwrap();
    let fork = db.fork().unwrap();
    fork.conn().execute_batch(SETUP).unwrap();
    fork.into_snapshot().unwrap()
}

fn measure(label: &str, base: &Snapshot, cache: u32, temp_store: &str, work: &str) {
    let fork = base.fork().unwrap();
    let conn = fork.conn();
    conn.execute_batch(&format!("PRAGMA temp_store = {temp_store}; BEGIN")).unwrap();
    let live0 = live_pages();
    let _ = probe::take();
    let heap0 = heap_used();
    let _ = heap_peak();
    let sampler = sampler();
    let started = std::time::Instant::now();
    let said = conn.execute_batch(work);
    let took = started.elapsed();
    let peak = sampler.finish();
    let in_transaction = !conn.is_autocommit();
    let heap = heap_peak() - heap0;
    let (_, counts) = probe::take();
    let held = live_pages();
    let committed = conn.execute_batch("COMMIT").is_ok();
    let (_, commit_counts) = probe::take();
    let after = live_pages();
    eprintln!(
        "{label:<34}| {temp_store:<6}| {cache:>5} | {:<5}| {:>7} | {:>7} | {:>7} | {:>8} | {:>8} | {:>9} | {:>6}",
        if said.is_ok() { "ok" } else if in_transaction { "error" } else { "undone" },
        peak - live0,
        held - live0,
        if committed { (after - live0).to_string() } else { "-".to_owned() },
        counts[Phase::VfsWrite as usize],
        commit_counts[Phase::VfsWrite as usize],
        heap / 4096,
        took.as_millis(),
    );
    drop(fork);
}

#[test]
fn what_a_call_holds_and_writes() {
    eprintln!("\nplatform: {} {}, SQLite {}", std::env::consts::OS, std::env::consts::ARCH, forklite::rusqlite::version());
    eprintln!(
        "pages of 4 KiB. peak/held/kept: live pages above the start, at the highest point of the \
         statement, when it ended, and after COMMIT. writes: calls of the VFS write callback \
         during the statement and during COMMIT. heap: SQLite's own allocations at their highest, \
         in 4 KiB units."
    );
    eprintln!(
        "{:<34}| {:<6}| {:>5} | {:<5}| {:>7} | {:>7} | {:>7} | {:>8} | {:>8} | {:>9} | {:>6}",
        "workload", "temp", "cache", "said", "peak", "held", "kept", "writes", "at commit", "heap", "ms"
    );
    let ladder: String =
        (0..50).map(|i| format!("SAVEPOINT s{i}; UPDATE small SET v = v + 1;")).collect();
    let released: String =
        (0..50).map(|_| "SAVEPOINT s; UPDATE small SET v = v + 1; RELEASE s;").collect();
    let hot: String = (0..100).map(|_| "UPDATE t SET k = k + 1 WHERE id <= 5000;").collect();
    let sorts: String = (0..10).map(|_| "SELECT id, pad FROM t ORDER BY pad;").collect();
    let work: Vec<(&str, &str)> = vec![
        ("temp table, 20,000 rows", "CREATE TEMP TABLE s AS SELECT * FROM t WHERE id <= 20000"),
        ("temp table made and dropped", "CREATE TEMP TABLE s AS SELECT * FROM t WHERE id <= 20000; DROP TABLE s"),
        ("sort of 20,000 rows", "SELECT id, pad FROM t WHERE id <= 20000 ORDER BY pad"),
        ("sort of 100,000 rows", "SELECT id, pad FROM t ORDER BY pad"),
        ("ten sorts of 100,000 rows", &sorts),
        ("group by, 100,000 rows", "SELECT k, count(*), max(pad) FROM t GROUP BY k"),
        ("distinct, 100,000 rows", "SELECT count(*) FROM (SELECT DISTINCT pad FROM t)"),
        ("materialized CTE joined to itself", "WITH m AS MATERIALIZED (SELECT id, pad FROM t WHERE id <= 30000) SELECT count(*) FROM m AS a JOIN m AS b ON a.id = b.id + 1"),
        ("insert of 100,000 rows", "INSERT INTO t SELECT id + 100000, k, pad FROM t"),
        ("create index on 100,000 rows", "CREATE INDEX t_pad ON t(pad)"),
        ("100 updates of the same 5,000 rows", &hot),
        ("update of every row (statement journal)", "UPDATE t SET pad = pad || 'x'"),
        ("update that fails at its last row", "UPDATE t SET pad = pad || 'x', k = CASE WHEN id = 100000 THEN 2000000000 ELSE k END"),
        ("50 savepoints, each rewriting 420 pages", &ladder),
        ("50 savepoints released one by one", &released),
        ("two updates of every row, one transaction", "UPDATE t SET pad = pad || 'x'; UPDATE t SET pad = pad || 'y'"),
        ("second update fails at its last row", "UPDATE t SET pad = pad || 'x'; UPDATE t SET pad = pad || 'y', k = CASE WHEN id = 100000 THEN 2000000000 ELSE k END"),
        ("update of every row inside a savepoint", "SAVEPOINT a; UPDATE t SET pad = pad || 'x'; UPDATE t SET pad = pad || 'y'"),
    ];
    for cache in [256, 4000] {
        let base = base(cache);
        eprintln!("-- database of {} pages, page cache of {cache} pages", base.page_count());
        for (label, sql) in &work {
            for temp_store in ["MEMORY", "FILE"] {
                measure(label, &base, cache, temp_store, sql);
            }
        }
    }
    panic!("measurement only: the table is above, and this test is not meant to pass");
}
