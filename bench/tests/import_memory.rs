//! What `Db::import_file` allocates, counted in bytes.
//!
//! The library says it does not hold what it read and the database it built
//! from it whole at one time, where the allocator shrinks a block in place.
//! The allocator of the benchmarks counts what Rust asks for and gives back,
//! as if every allocator did. What one that copies holds is not counted here.
//!
//! One test, because the count is of the whole process.

use std::path::PathBuf;

use forklite::{Db, Error, Options};
use forklite_bench::{CountingAlloc, rust_peak_of};

#[global_allocator]
static ALLOC: CountingAlloc = CountingAlloc;

/// The file of the test, removed when the test ends, by a panic as well.
struct Scratch(PathBuf);

impl Drop for Scratch {
    fn drop(&mut self) {
        std::fs::remove_file(&self.0).ok();
    }
}

/// A database file of about `bytes` bytes.
fn image(bytes: usize) -> Result<Vec<u8>, Error> {
    let db = Db::new(Options::default())?;
    let ((), snapshot) = db.head().apply(|tx| {
        tx.execute_batch("CREATE TABLE t(id INTEGER PRIMARY KEY, b BLOB)")?;
        let mut insert = tx.prepare("INSERT INTO t(b) VALUES (randomblob(100000))")?;
        for _ in 0..bytes.div_ceil(100_000) {
            insert.execute([])?;
        }
        Ok(())
    })?;
    Ok(snapshot.export_bytes())
}

#[test]
fn an_import_of_a_file_holds_no_second_copy_of_the_database() -> Result<(), Error> {
    let name = format!("forklite-import-memory-{}.db", std::process::id());
    let scratch = Scratch(std::env::temp_dir().join(name));
    let path = &scratch.0;
    // One is given back in the smallest parts, the other in sixteen larger.
    for bytes in [4_000_000, 48_000_000] {
        let image = image(bytes)?;
        std::fs::write(path, &image)?;
        // The bytes are there already, so this is the database alone.
        let (from_bytes, database) = rust_peak_of(|| Db::import_bytes(&image, Options::default()));
        let (from_file, held) = rust_peak_of(|| Db::import_file(path, Options::default()));

        // One part, and as much as a small import needs besides.
        let bound = database + (image.len() / 16).max(1024 * 1024) + 64 * 1024;
        assert!(database >= image.len(), "{database} bytes for {}", image.len());
        assert!(
            held <= bound,
            "the import of a file of {} bytes held {held} bytes at one time, and {bound} is the \
             most it may",
            image.len()
        );
        assert!(from_file?.head().export_bytes() == from_bytes?.head().export_bytes());
    }
    Ok(())
}
