//! What `Snapshot::export_file` allocates, counted in bytes.
//!
//! The library says it holds no second copy of the database while it writes
//! one to a file. `forklite/tests/cost.rs` holds what operations cost on the
//! library's own counters of pages and nodes, and a buffer is neither. This
//! counts what Rust allocates, with the allocator of the benchmarks.
//!
//! One test, because the count is of the whole process.

use forklite::{Db, Error, Options, Snapshot};
use forklite_bench::{CountingAlloc, rust_peak_of};

#[global_allocator]
static ALLOC: CountingAlloc = CountingAlloc;

/// The most an export may hold at one time, whatever the database: the
/// 256 KiB it copies at a time, and as much again for the call that opens
/// the file and for the thread the tests are started from.
const BOUND: usize = 512 * 1024;

/// A database whose file is `bytes` long, a little more.
fn database(bytes: usize) -> Result<Snapshot, Error> {
    let db = Db::new(Options::default())?;
    let ((), snapshot) = db.head().apply(|tx| {
        tx.execute_batch("CREATE TABLE t(id INTEGER PRIMARY KEY, b BLOB)")?;
        let mut insert = tx.prepare("INSERT INTO t(b) VALUES (randomblob(100000))")?;
        for _ in 0..bytes.div_ceil(100_000) {
            insert.execute([])?;
        }
        Ok(())
    })?;
    Ok(snapshot)
}

#[test]
fn an_export_to_a_file_holds_no_second_copy_of_the_database() -> Result<(), Error> {
    let path =
        std::env::temp_dir().join(format!("forklite-export-memory-{}.db", std::process::id()));
    // One is written in a few pieces, the other is twenty times larger.
    for bytes in [1_600_000, 32_000_000] {
        let snapshot = database(bytes)?;
        let (image, copy) = rust_peak_of(|| snapshot.export_bytes());
        let (exported, held) = rust_peak_of(|| snapshot.export_file(&path));
        let file = exported.and_then(|()| Ok(std::fs::read(&path)?));
        std::fs::remove_file(&path).ok();

        // The count sees a copy of the database where there is one.
        assert!(image.len() >= bytes && copy >= image.len(), "{copy} bytes for {}", image.len());
        assert!(
            held <= BOUND,
            "the export of a database of {} bytes held {held} bytes at one time, and {BOUND} is \
             the most it may",
            image.len()
        );
        assert!(file? == image, "the file is not the image of {} bytes", image.len());
    }
    Ok(())
}
