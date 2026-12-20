//! Embedded in-memory SQLite with O(1) copy-on-write fork and snapshot.
//!
//! A [`Db`] points at a head [`Snapshot`]. A snapshot is an immutable version
//! of the whole database that costs one pointer to hold. [`Snapshot::fork`]
//! opens a writable private copy without copying any data; only the pages a
//! fork changes are duplicated.
//!
//! ```
//! use forklite::{Db, Options};
//!
//! let db = Db::new(Options::default())?;
//! let (_, base) = db.head().apply(|tx| {
//!     tx.execute_batch("CREATE TABLE t(id INTEGER PRIMARY KEY, v INTEGER);
//!                       INSERT INTO t VALUES (1, 10);")
//! })?;
//!
//! // Two branches from the same snapshot, isolated from each other.
//! let (_, a) = base.apply(|tx| tx.execute("UPDATE t SET v = 11", []))?;
//! let (_, b) = base.apply(|tx| tx.execute("UPDATE t SET v = 12", []))?;
//!
//! let read = |tx: &rusqlite::Connection| tx.query_row("SELECT v FROM t", [], |r| r.get::<_, i64>(0));
//! assert_eq!(base.read(read)?, 10);
//! assert_eq!(a.read(read)?, 11);
//! assert_eq!(b.read(read)?, 12);
//!
//! db.promote(&b);
//! assert_eq!(db.head().read(read)?, 12);
//! # Ok::<(), forklite::Error>(())
//! ```

mod db;
pub mod page_table;
#[doc(hidden)]
pub mod probe;
mod vfs;

pub use db::{
    ConnectHook, Db, Error, Fork, ForkId, ForkStats, HeadMoved, Options, Snapshot, Stats,
};
#[cfg(feature = "experimental")]
#[doc(hidden)]
pub use db::{CacheReset, Experiment, SchemaIdentity};
pub use rusqlite;

/// Compiles and runs the Rust examples in the README as tests.
#[cfg(doctest)]
#[doc = include_str!("../../README.md")]
struct ReadmeExamples;
