//! Shared helpers for the forklite benchmark binary: deterministic data,
//! the node-expansion workload, timing statistics and memory accounting.

pub mod apply;

use std::alloc::{GlobalAlloc, Layout, System};
use std::path::{Path, PathBuf};
use std::sync::atomic::{AtomicBool, AtomicUsize, Ordering};
use std::time::Duration;

use rusqlite::{Connection, ffi};

/// Counts bytes allocated through Rust's global allocator. SQLite allocates
/// through the C heap and is counted separately by `sqlite3_memory_used`.
pub struct CountingAlloc;

static RUST_LIVE: AtomicUsize = AtomicUsize::new(0);
static COUNTING: AtomicBool = AtomicBool::new(true);

/// The most `RUST_LIVE` has been while `WATCHING_PEAK` was set, which only
/// [`rust_peak_of`] does. A benchmark pays one look at a flag nobody writes.
static RUST_PEAK: AtomicUsize = AtomicUsize::new(0);
static WATCHING_PEAK: AtomicBool = AtomicBool::new(false);

fn count_allocated(bytes: usize) {
    // The allocator must not panic, which an addition that is checked can.
    let live = RUST_LIVE.fetch_add(bytes, Ordering::Relaxed).wrapping_add(bytes);
    if WATCHING_PEAK.load(Ordering::Relaxed) {
        RUST_PEAK.fetch_max(live, Ordering::Relaxed);
    }
}

/// Runs `f`, and says with its answer how many bytes Rust allocations held
/// at one time beyond those held before it. The count is of the process, so
/// nothing else may run meanwhile, a call of this function inside `f`
/// included. A block that moves as it grows is counted once, though both
/// copies exist while it moves. The answer is zero in a program whose global
/// allocator is not [`CountingAlloc`], and after
/// [`disable_memory_accounting`].
pub fn rust_peak_of<T>(f: impl FnOnce() -> T) -> (T, usize) {
    let before = RUST_LIVE.load(Ordering::Relaxed);
    RUST_PEAK.store(before, Ordering::Relaxed);
    WATCHING_PEAK.store(true, Ordering::Relaxed);
    let out = f();
    WATCHING_PEAK.store(false, Ordering::Relaxed);
    (out, RUST_PEAK.load(Ordering::Relaxed).saturating_sub(before))
}

/// Turns byte counting off for runs that measure scaling across threads:
/// one shared counter updated on every allocation would itself be the
/// contention being measured. Call before any thread is started.
pub fn disable_memory_accounting() {
    COUNTING.store(false, Ordering::Relaxed);
    // SAFETY: called before SQLite is first used, as sqlite3_config requires.
    // Without this, every SQLite allocation takes one process-wide mutex.
    let rc = unsafe { ffi::sqlite3_config(ffi::SQLITE_CONFIG_MEMSTATUS, 0 as std::ffi::c_int) };
    assert_eq!(rc, ffi::SQLITE_OK, "sqlite3_config must run before SQLite is used");
}

// SAFETY: forwards every call to the system allocator unchanged and only
// adds bookkeeping.
unsafe impl GlobalAlloc for CountingAlloc {
    unsafe fn alloc(&self, layout: Layout) -> *mut u8 {
        // SAFETY: same contract as the caller's.
        let ptr = unsafe { System.alloc(layout) };
        if !ptr.is_null() && COUNTING.load(Ordering::Relaxed) {
            count_allocated(layout.size());
        }
        ptr
    }

    unsafe fn dealloc(&self, ptr: *mut u8, layout: Layout) {
        if COUNTING.load(Ordering::Relaxed) {
            RUST_LIVE.fetch_sub(layout.size(), Ordering::Relaxed);
        }
        // SAFETY: same contract as the caller's.
        unsafe { System.dealloc(ptr, layout) }
    }

    unsafe fn realloc(&self, ptr: *mut u8, layout: Layout, new_size: usize) -> *mut u8 {
        // SAFETY: same contract as the caller's.
        let out = unsafe { System.realloc(ptr, layout, new_size) };
        if !out.is_null() && COUNTING.load(Ordering::Relaxed) {
            RUST_LIVE.fetch_sub(layout.size(), Ordering::Relaxed);
            count_allocated(new_size);
        }
        out
    }
}

/// Bytes currently held by Rust allocations plus SQLite's own heap.
pub fn live_bytes() -> usize {
    // SAFETY: sqlite3_memory_used has no preconditions.
    let sqlite = unsafe { ffi::sqlite3_memory_used() };
    RUST_LIVE.load(Ordering::Relaxed) + sqlite.max(0) as usize
}

/// SplitMix64: small, fast and deterministic across platforms.
#[derive(Clone)]
pub struct Rng(u64);

impl Rng {
    pub fn new(seed: u64) -> Self {
        Rng(seed)
    }

    pub fn next_u64(&mut self) -> u64 {
        self.0 = self.0.wrapping_add(0x9E37_79B9_7F4A_7C15);
        let mut z = self.0;
        z = (z ^ (z >> 30)).wrapping_mul(0xBF58_476D_1CE4_E5B9);
        z = (z ^ (z >> 27)).wrapping_mul(0x94D0_49BB_1331_11EB);
        z ^ (z >> 31)
    }

    /// Uniform in `0..n`. `n` must be positive.
    pub fn below(&mut self, n: u64) -> u64 {
        self.next_u64() % n
    }
}

/// Latency samples in nanoseconds.
#[derive(Default)]
pub struct Samples(Vec<u64>);

impl Samples {
    pub fn push(&mut self, d: Duration) {
        self.0.push(d.as_nanos() as u64);
    }

    pub fn len(&self) -> usize {
        self.0.len()
    }

    pub fn is_empty(&self) -> bool {
        self.0.is_empty()
    }

    /// `p50 / p99 / max` formatted with units.
    pub fn summary(&mut self) -> String {
        if self.0.is_empty() {
            return "no samples".to_owned();
        }
        self.0.sort_unstable();
        let at = |q: f64| self.0[((self.0.len() - 1) as f64 * q).round() as usize];
        format!(
            "p50 {:>9}  p99 {:>9}  max {:>9}  (n={})",
            fmt_ns(at(0.50)),
            fmt_ns(at(0.99)),
            fmt_ns(*self.0.last().unwrap()),
            self.0.len()
        )
    }
}

pub fn fmt_ns(ns: u64) -> String {
    if ns < 1_000 {
        format!("{ns} ns")
    } else if ns < 1_000_000 {
        format!("{:.1} us", ns as f64 / 1e3)
    } else if ns < 1_000_000_000 {
        format!("{:.2} ms", ns as f64 / 1e6)
    } else {
        format!("{:.2} s", ns as f64 / 1e9)
    }
}

pub fn fmt_bytes(bytes: usize) -> String {
    const MIB: f64 = 1024.0 * 1024.0;
    if bytes < 1024 * 1024 {
        format!("{:.1} KiB", bytes as f64 / 1024.0)
    } else if (bytes as f64) < 1024.0 * MIB {
        format!("{:.1} MiB", bytes as f64 / MIB)
    } else {
        format!("{:.2} GiB", bytes as f64 / (1024.0 * MIB))
    }
}

/// Number of tables and rows per table in a generated dataset.
#[derive(Clone, Copy, Debug)]
pub struct Shape {
    pub tables: u64,
    pub rows: u64,
}

pub fn dataset_path(size_mb: u64, tables: u64) -> PathBuf {
    PathBuf::from("data").join(format!("{size_mb}mb_{tables}t.db"))
}

const PAYLOAD_LEN: usize = 150;

fn payload(rng: &mut Rng) -> String {
    let mut out = String::with_capacity(PAYLOAD_LEN);
    while out.len() < PAYLOAD_LEN {
        let mut word = rng.next_u64();
        for _ in 0..8 {
            out.push((b'a' + (word % 26) as u8) as char);
            word >>= 8;
        }
    }
    out.truncate(PAYLOAD_LEN);
    out
}

/// Builds a database of about `target_bytes` at `path`: `tables` tables of
/// roughly 200-byte rows, each with two secondary indexes. Deterministic for
/// a given SQLite version.
pub fn generate(path: &Path, target_bytes: u64, tables: u64) -> rusqlite::Result<Shape> {
    if let Some(dir) = path.parent() {
        std::fs::create_dir_all(dir).expect("create data directory");
    }
    let _ = std::fs::remove_file(path);
    let mut conn = Connection::open(path)?;
    conn.execute_batch(
        "PRAGMA page_size=4096; PRAGMA journal_mode=OFF; PRAGMA synchronous=OFF;
         PRAGMA cache_size=-2000000;",
    )?;
    for t in 0..tables {
        conn.execute_batch(&format!(
            "CREATE TABLE t{t}(id INTEGER PRIMARY KEY, k INTEGER NOT NULL,
                               v INTEGER NOT NULL, payload TEXT NOT NULL);
             CREATE INDEX t{t}_k ON t{t}(k);
             CREATE INDEX t{t}_v ON t{t}(v);"
        ))?;
    }
    // Rounds of about 1% of the target keep the overshoot small.
    let rows_estimate = target_bytes / 260;
    let per_round = (rows_estimate / tables / 100).max(1);
    let mut rng = Rng::new(0xF0_4B_11_7E);
    let mut rows = 0u64;
    loop {
        let tx = conn.transaction()?;
        for t in 0..tables {
            let mut insert = tx
                .prepare(&format!("INSERT INTO t{t}(id, k, v, payload) VALUES (?1, ?2, ?3, ?4)"))?;
            for id in rows + 1..=rows + per_round {
                let k = rng.below(1_000_000) as i64;
                let v = rng.below(1_000) as i64;
                insert.execute((id as i64, k, v, payload(&mut rng)))?;
            }
        }
        tx.commit()?;
        rows += per_round;
        let pages: i64 = conn.query_row("PRAGMA page_count", [], |r| r.get(0))?;
        if pages as u64 * 4096 >= target_bytes {
            break;
        }
    }
    Ok(Shape { tables, rows })
}

/// Reads the shape back from a generated database.
pub fn shape_of(conn: &Connection) -> rusqlite::Result<Shape> {
    let tables: i64 = conn.query_row(
        "SELECT COUNT(*) FROM sqlite_schema WHERE type = 'table' AND name GLOB 't[0-9]*'",
        [],
        |r| r.get(0),
    )?;
    let rows: i64 = conn.query_row("SELECT MAX(id) FROM t0", [], |r| r.get(0))?;
    Ok(Shape { tables: tables as u64, rows: rows as u64 })
}

/// One point read on a random table. Used as the "first query" after a fork.
pub fn point_read(conn: &Connection, shape: Shape, rng: &mut Rng) -> rusqlite::Result<i64> {
    let table = rng.below(shape.tables);
    let id = rng.below(shape.rows) as i64 + 1;
    conn.prepare_cached(&format!("SELECT v FROM t{table} WHERE id = ?1"))?
        .query_row([id], |r| r.get(0))
}

/// The work of expanding one search node: 5 point reads and 2 single-row
/// updates on one table. The caller supplies the transaction. Returns a
/// score derived from what was read.
pub fn expand_node(conn: &Connection, shape: Shape, rng: &mut Rng) -> rusqlite::Result<i64> {
    let table = rng.below(shape.tables);
    let mut score = 0i64;
    {
        let mut read = conn.prepare_cached(&format!("SELECT v FROM t{table} WHERE id = ?1"))?;
        for _ in 0..5 {
            let id = rng.below(shape.rows) as i64 + 1;
            score += read.query_row([id], |r| r.get::<_, i64>(0))?;
        }
    }
    let mut write = conn.prepare_cached(&format!("UPDATE t{table} SET v = ?1 WHERE id = ?2"))?;
    for _ in 0..2 {
        let id = rng.below(shape.rows) as i64 + 1;
        let value = rng.below(1_000) as i64;
        write.execute((value, id))?;
    }
    Ok(score + rng.below(1_000) as i64)
}

/// The two updates that [`expand_node`] makes from this generator state, as
/// (table, row id, new value), in the order it makes them.
pub fn planned_writes(shape: Shape, rng: &mut Rng) -> [(u64, i64, i64); 2] {
    let table = rng.below(shape.tables);
    for _ in 0..5 {
        rng.below(shape.rows);
    }
    std::array::from_fn(|_| {
        let id = rng.below(shape.rows) as i64 + 1;
        (table, id, rng.below(1_000) as i64)
    })
}

/// Repeats the two updates of the expansion that [`expand_node`] made from
/// the same generator state, without its reads. This is what an engine that
/// keeps decisions instead of states has to run to rebuild a state.
pub fn replay_writes(conn: &Connection, shape: Shape, rng: &mut Rng) -> rusqlite::Result<()> {
    let table = rng.below(shape.tables);
    for _ in 0..5 {
        rng.below(shape.rows);
    }
    let mut write = conn.prepare_cached(&format!("UPDATE t{table} SET v = ?1 WHERE id = ?2"))?;
    for _ in 0..2 {
        let id = rng.below(shape.rows) as i64 + 1;
        let value = rng.below(1_000) as i64;
        write.execute((value, id))?;
    }
    Ok(())
}
