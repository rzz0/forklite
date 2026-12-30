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

#![doc(
    html_logo_url = "https://raw.githubusercontent.com/rzz0/forklite/main/docs/logo/favicon.svg",
    html_favicon_url = "https://raw.githubusercontent.com/rzz0/forklite/main/docs/logo/favicon.svg"
)]
#![warn(missing_docs)]
// `unsafe` is written in the `ffi` module and nowhere else: that module
// lifts this lint, and `tests/policy.rs` holds every other file to it.
#![deny(unsafe_code)]
// What the library must not do, as errors under clippy. The levels are set
// here, and not in a `[lints]` table of the manifest, because a table also
// covers the tests and the examples, which unwrap and print on purpose.
#![deny(
    // It returns `Error`; it does not stop the process.
    clippy::unwrap_used,
    clippy::expect_used,
    clippy::panic,
    clippy::todo,
    clippy::unimplemented,
    // It writes to no stream.
    clippy::dbg_macro,
    clippy::print_stdout,
    clippy::print_stderr,
    // A value that must be used is not dropped with `let _`.
    clippy::let_underscore_must_use,
    // One unsafe operation to a block, each with its `SAFETY` comment.
    clippy::undocumented_unsafe_blocks,
    clippy::multiple_unsafe_ops_per_block,
    // The calls listed in `clippy.toml`, each with the promise it protects.
    clippy::disallowed_methods,
    // No overflow and no silent truncation. An operation that cannot
    // overflow says why and uses a checked or saturating form; a conversion
    // that cannot fail goes through `try_from`.
    clippy::arithmetic_side_effects,
    clippy::cast_possible_truncation,
    clippy::cast_possible_wrap,
    clippy::cast_sign_loss
)]

mod db;
// A fork for a connection of a SQLite the program brings, as Python's module
// `sqlite3` does. For the Python binding, and not part of the stable API.
#[doc(hidden)]
pub use db::HostFork;
mod deadline;
mod diff;
mod ffi;
// The page tree under the VFS. Public for the tests of this repository and
// the Python binding, and for nobody else. Not part of the stable API.
#[doc(hidden)]
pub mod page_table;
mod policy;
#[doc(hidden)]
pub mod probe;

#[cfg(feature = "internal-test-variants")]
#[doc(hidden)]
pub use db::{CacheReset, Experiment, Fault, SchemaIdentity};
pub use db::{
    ConnectHook, Db, Error, Fork, ForkId, ForkStats, HeadMoved, OpenTransaction, Options, Snapshot,
    Stats,
};
pub use diff::{
    Diff, DiffCoverage, DiffPreview, DiffRow, DiffSummary, NotCompared, PreviewLimits, PreviewRow,
    PreviewSchemaRow, SchemaRow, TableClass, TableCoverage, TableDiff, TablePreview, TableSummary,
};
// What `Snapshot::diff_narrow` says of what it read. Not part of the stable
// API.
#[doc(hidden)]
pub use diff::DiffReading;
pub use policy::Policy;
pub use rusqlite;

/// Compiles and runs the Rust examples in the README as tests. The manifest
/// names the file, which sits one directory up in the repository and beside
/// the manifest in the published crate.
#[cfg(doctest)]
#[doc = include_str!(concat!(env!("CARGO_MANIFEST_DIR"), "/", env!("CARGO_PKG_README")))]
struct ReadmeExamples;
