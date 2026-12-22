//! Python bindings for forklite.
//!
//! The module keeps three rules, each for a reason the library documents:
//!
//! - **No connection reaches Python on the pooled path.** A pooled
//!   connection serves one snapshot after another, so nothing may be left
//!   on it: Python gets methods that run SQL and return values, and no
//!   handle on which to register a function or a hook.
//! - **One thread at a time on a connection.** Connections are opened
//!   without SQLite's own mutex, so an object that holds one between calls
//!   keeps it behind a lock, taken for the length of one call.
//! - **The interpreter lock is released around SQLite.** Arguments are
//!   copied out of Python first and results are copied back afterwards, so
//!   no Python object is touched while it is released. The lock of a
//!   connection is taken only after the interpreter lock is released,
//!   never the other way round, so two threads cannot wait on each other.

// `unsafe` is written nowhere in this crate: what needs it is in the
// library, in its `ffi` module.
#![deny(unsafe_code)]
// The levels of the library, for its reasons.
#![deny(
    // It raises a Python exception; it does not stop the interpreter.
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
    // No overflow and no silent truncation.
    clippy::arithmetic_side_effects,
    clippy::cast_possible_truncation,
    clippy::cast_possible_wrap,
    clippy::cast_sign_loss
)]

mod diff;
mod fail;
mod fork;
mod sql;
mod transaction;
mod values;

use std::path::PathBuf;
use std::sync::{Mutex, MutexGuard, PoisonError};

use forklite::rusqlite::{self, Connection};
use pyo3::prelude::*;
use pyo3::types::{PyAny, PyBytes, PyDict, PyList};

use crate::diff::{Diff, DiffRow, SchemaRow, TableDiff};
use crate::fail::{Fail, back, through};
use crate::fork::Fork;
use crate::transaction::Transaction;
use crate::values::{Table, to_many, to_params};

/// The lock of an object that holds a connection.
fn lock<T>(mutex: &Mutex<T>) -> MutexGuard<'_, T> {
    // A panic while the lock was held leaves the value as it was; there is
    // nothing more to protect by refusing it.
    mutex.lock().unwrap_or_else(PoisonError::into_inner)
}

fn options(pool_size: usize, cache_pages: u32, lookaside: bool) -> forklite::Options {
    forklite::Options { pool_size, cache_pages, lookaside, ..forklite::Options::default() }
}

/// A database: a pointer to its current snapshot, the head.
///
/// The head is never changed in place. Work happens on snapshots, and
/// `promote` makes one of them the new head.
#[pyclass(module = "forklite", frozen)]
struct Database {
    db: forklite::Db,
}

#[pymethods]
impl Database {
    /// An empty database.
    #[new]
    #[pyo3(signature = (*, pool_size=16, cache_pages=256, lookaside=true))]
    fn new(py: Python<'_>, pool_size: usize, cache_pages: u32, lookaside: bool) -> PyResult<Self> {
        let opts = options(pool_size, cache_pages, lookaside);
        let db = py.detach(|| forklite::Db::new(opts)).map_err(Fail::Lib)?;
        Ok(Database { db })
    }

    /// The current head, as a snapshot.
    #[getter]
    fn head(&self) -> Snapshot {
        Snapshot { snapshot: self.db.head() }
    }

    /// Opens a writable branch of the head with a connection of its own.
    /// The same as `head.fork()`.
    fn fork(&self, py: Python<'_>) -> PyResult<Fork> {
        let db = &self.db;
        let fork = py.detach(|| db.fork()).map_err(Fail::Lib)?;
        Ok(Fork::opened(fork))
    }

    /// Makes `winner` the head and returns the head it replaces.
    fn promote(&self, winner: &Snapshot) -> Snapshot {
        Snapshot { snapshot: self.db.promote(&winner.snapshot) }
    }

    /// Makes `winner` the head only if the head is still `expected`, and
    /// returns whether it did.
    fn compare_and_promote(&self, expected: &Snapshot, winner: &Snapshot) -> bool {
        self.db.compare_and_promote(&expected.snapshot, &winner.snapshot).is_ok()
    }

    /// Memory in use by the process, in pages of 4 KiB and in nodes of the
    /// page tree, and what the connection pool of this database did.
    fn stats<'py>(&self, py: Python<'py>) -> PyResult<Bound<'py, PyDict>> {
        let stats = self.db.stats();
        let out = PyDict::new(py);
        out.set_item("live_pages", stats.live_pages)?;
        out.set_item("live_nodes", stats.live_nodes)?;
        out.set_item("live_forks", stats.live_forks)?;
        out.set_item("promotions", stats.promotions)?;
        out.set_item("pooled_connections", stats.pooled_connections)?;
        out.set_item("pool_opened", stats.pool_opened)?;
        out.set_item("pool_reused", stats.pool_reused)?;
        out.set_item("pool_discarded", stats.pool_discarded)?;
        Ok(out)
    }

    fn __repr__(&self) -> String {
        format!("<forklite.Database, {} pages of 4 KiB>", self.db.head().page_count())
    }
}

/// Loads a SQLite database file into memory.
///
/// The file must be at rest and not in WAL mode; it is read as plain bytes.
#[pyfunction]
#[pyo3(signature = (path, *, pool_size=16, cache_pages=256, lookaside=true))]
fn load(
    py: Python<'_>,
    path: PathBuf,
    pool_size: usize,
    cache_pages: u32,
    lookaside: bool,
) -> PyResult<Database> {
    let opts = options(pool_size, cache_pages, lookaside);
    let db = py.detach(|| forklite::Db::import_file(path, opts)).map_err(Fail::Lib)?;
    Ok(Database { db })
}

/// Loads a SQLite database image held in memory as `bytes`: the contents of
/// a database file, or what `Snapshot.to_bytes` returned.
#[pyfunction]
#[pyo3(signature = (data, *, pool_size=16, cache_pages=256, lookaside=true))]
fn loads(
    py: Python<'_>,
    data: &[u8],
    pool_size: usize,
    cache_pages: u32,
    lookaside: bool,
) -> PyResult<Database> {
    let opts = options(pool_size, cache_pages, lookaside);
    // `bytes` never change, and the caller holds them for the length of the
    // call, so they are read with the interpreter lock released.
    let db = py.detach(|| forklite::Db::import_bytes(data, opts)).map_err(Fail::Lib)?;
    Ok(Database { db })
}

/// The version of the SQLite compiled into this package.
#[pyfunction]
fn sqlite_version() -> &'static str {
    rusqlite::version()
}

/// A version of the database, which never changes. Holding one costs a
/// pointer; it keeps alive only the pages no other version shares.
#[pyclass(module = "forklite", frozen)]
struct Snapshot {
    pub(crate) snapshot: forklite::Snapshot,
}

impl Snapshot {
    /// Runs `work` on a branch of the snapshot, with the interpreter lock
    /// released, and discards whatever it wrote.
    fn read<T: Send>(
        &self,
        py: Python<'_>,
        work: impl FnOnce(&Connection) -> Result<T, Fail> + Send,
    ) -> PyResult<T> {
        let snapshot = &self.snapshot;
        let done = py.detach(|| {
            let mut slot = None;
            let result = snapshot.read(|conn| through(|| work(conn), &mut slot));
            back(result, slot)
        })?;
        Ok(done)
    }

    /// Runs `work` in one transaction on a branch of the snapshot, with the
    /// interpreter lock released, and returns the result as a snapshot. When
    /// `work` fails nothing is kept.
    fn apply(
        &self,
        py: Python<'_>,
        work: impl FnOnce(&Connection) -> Result<(), Fail> + Send,
    ) -> PyResult<Snapshot> {
        let snapshot = &self.snapshot;
        let child = py.detach(|| {
            let mut slot = None;
            let result = snapshot.apply(|tx| through(|| work(tx), &mut slot));
            back(result, slot).map(|((), child)| child)
        })?;
        Ok(Snapshot { snapshot: child })
    }

    fn rows(
        &self,
        py: Python<'_>,
        sql: &str,
        params: Option<&Bound<'_, PyAny>>,
    ) -> PyResult<Table> {
        let params = to_params(params)?;
        self.read(py, |conn| sql::query(conn, sql, &params))
    }
}

#[pymethods]
impl Snapshot {
    /// Runs one statement and returns its rows as a list of tuples.
    /// Anything the statement writes is discarded.
    ///
    /// `params` is a sequence for `?` placeholders or a dict for named
    /// ones.
    #[pyo3(signature = (sql, params=None))]
    fn query<'py>(
        &self,
        py: Python<'py>,
        sql: &str,
        params: Option<&Bound<'py, PyAny>>,
    ) -> PyResult<Bound<'py, PyList>> {
        self.rows(py, sql, params)?.into_tuples(py)
    }

    /// As `query`, with each row as a dict keyed by column name.
    #[pyo3(signature = (sql, params=None))]
    fn query_dicts<'py>(
        &self,
        py: Python<'py>,
        sql: &str,
        params: Option<&Bound<'py, PyAny>>,
    ) -> PyResult<Bound<'py, PyList>> {
        self.rows(py, sql, params)?.into_dicts(py)
    }

    /// Runs one statement in a transaction of its own and returns the result
    /// as a new snapshot. This snapshot does not change.
    #[pyo3(signature = (sql, params=None))]
    fn execute(
        &self,
        py: Python<'_>,
        sql: &str,
        params: Option<&Bound<'_, PyAny>>,
    ) -> PyResult<Snapshot> {
        let params = to_params(params)?;
        self.apply(py, |tx| sql::execute(tx, sql, &params).map(drop))
    }

    /// Runs one statement once per set of parameters, all in one
    /// transaction, and returns the result as a new snapshot.
    fn executemany(
        &self,
        py: Python<'_>,
        sql: &str,
        seq_of_params: &Bound<'_, PyAny>,
    ) -> PyResult<Snapshot> {
        let many = to_many(seq_of_params)?;
        self.apply(py, |tx| sql::execute_many(tx, sql, &many).map(drop))
    }

    /// Runs several statements separated by semicolons, all in one
    /// transaction, and returns the result as a new snapshot.
    fn executescript(&self, py: Python<'_>, sql: &str) -> PyResult<Snapshot> {
        self.apply(py, |tx| sql::script(tx, sql))
    }

    /// Opens a transaction on a branch of this snapshot, for several
    /// statements with Python in between. Use it in a `with` block: leaving
    /// the block commits, an exception rolls back, and `tx.snapshot` is the
    /// result.
    ///
    /// An open transaction keeps a connection to itself. Do the slow work
    /// (a network call, a model call) outside the block.
    fn begin(&self, py: Python<'_>) -> PyResult<Transaction> {
        let snapshot = &self.snapshot;
        let tx = py.detach(|| snapshot.begin()).map_err(Fail::Lib)?;
        Ok(Transaction::begun(tx))
    }

    /// Opens a writable branch of this snapshot with a connection of its
    /// own, for work that holds a connection or changes its settings.
    /// Close it, or use it in a `with` block. For one unit of work `execute`
    /// and `begin` are faster: they reuse connections.
    fn fork(&self, py: Python<'_>) -> PyResult<Fork> {
        let snapshot = &self.snapshot;
        let fork = py.detach(|| snapshot.fork()).map_err(Fail::Lib)?;
        Ok(Fork::opened(fork))
    }

    /// What `other` holds and this snapshot does not, and the reverse: the
    /// rows of `sqlite_schema` that differ, and for each table the rows that
    /// were inserted, deleted and updated, by key. This snapshot is the
    /// first and `other` the second. They may be any two, of one database or
    /// of two, as long as both store text in one encoding.
    ///
    /// Two snapshots that share every page are found equal without reading a
    /// row. Otherwise both are attached to a connection opened for this call
    /// and compared in SQL, table by table, at a cost that follows the size
    /// of the tables and not what changed in them. The answer is held in
    /// memory, every changed row of it.
    ///
    /// Tables are matched by name and their rows by rowid, or by primary key
    /// for a table `WITHOUT ROWID`. A table that is new, or whose `CREATE
    /// TABLE` statement is not the one it was, is given whole in `inserted`.
    /// A virtual table is not compared; its shadow tables are.
    fn diff(&self, py: Python<'_>, other: &Snapshot) -> PyResult<Diff> {
        let (first, second) = (&self.snapshot, &other.snapshot);
        let diff = py.detach(|| first.diff(second)).map_err(Fail::Lib)?;
        Diff::new(py, diff)
    }

    /// The database as the bytes of a SQLite database file.
    fn to_bytes<'py>(&self, py: Python<'py>) -> Bound<'py, PyBytes> {
        let snapshot = &self.snapshot;
        let image = py.detach(|| snapshot.export_bytes());
        PyBytes::new(py, &image)
    }

    /// Writes the database to a SQLite database file, replacing what is
    /// there. The write is not atomic: write to a new name and rename it
    /// into place.
    fn save(&self, py: Python<'_>, path: PathBuf) -> PyResult<()> {
        let snapshot = &self.snapshot;
        py.detach(|| snapshot.export_file(path)).map_err(Fail::Lib)?;
        Ok(())
    }

    /// The size of the database, in pages of 4 KiB.
    #[getter]
    fn page_count(&self) -> u64 {
        self.snapshot.page_count()
    }

    /// Whether both are the same version of the database.
    fn same_as(&self, other: &Snapshot) -> bool {
        self.snapshot.ptr_eq(&other.snapshot)
    }

    fn __repr__(&self) -> String {
        format!("<forklite.Snapshot, {} pages of 4 KiB>", self.snapshot.page_count())
    }
}

#[pymodule]
fn _forklite(m: &Bound<'_, PyModule>) -> PyResult<()> {
    m.add_class::<Database>()?;
    m.add_class::<Snapshot>()?;
    m.add_class::<Transaction>()?;
    m.add_class::<Fork>()?;
    m.add_class::<Diff>()?;
    m.add_class::<TableDiff>()?;
    m.add_class::<DiffRow>()?;
    m.add_class::<SchemaRow>()?;
    m.add_function(wrap_pyfunction!(load, m)?)?;
    m.add_function(wrap_pyfunction!(loads, m)?)?;
    m.add_function(wrap_pyfunction!(sqlite_version, m)?)?;
    fail::add_to(m)?;
    m.add("__version__", env!("CARGO_PKG_VERSION"))?;
    Ok(())
}
