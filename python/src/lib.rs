//! Python bindings for forklite.
//!
//! The module keeps two rules, each for a reason the library documents:
//!
//! - **No connection reaches Python on the pooled path.** A pooled
//!   connection serves one snapshot after another, so nothing may be left
//!   on it: Python gets methods that run SQL and return values, and no
//!   handle on which to register a function or a hook.
//! - **The interpreter lock is released around SQLite.** Arguments are
//!   copied out of Python first and results are copied back afterwards, so
//!   no Python object is touched while it is released.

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

mod fail;
mod sql;
mod values;

use std::path::PathBuf;

use forklite::rusqlite::{self, Connection};
use pyo3::prelude::*;
use pyo3::types::{PyAny, PyList};

use crate::fail::{Fail, back, through};
use crate::values::{Table, to_params};

fn options(pool_size: usize, cache_pages: u32, lookaside: bool) -> forklite::Options {
    forklite::Options { pool_size, cache_pages, lookaside, ..forklite::Options::default() }
}

/// A database: a pointer to its current snapshot, the head.
///
/// The head is never changed in place. Work happens on snapshots.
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
/// a database file.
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
    snapshot: forklite::Snapshot,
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

    fn __repr__(&self) -> String {
        format!("<forklite.Snapshot, {} pages of 4 KiB>", self.snapshot.page_count())
    }
}

#[pymodule]
fn _forklite(m: &Bound<'_, PyModule>) -> PyResult<()> {
    m.add_class::<Database>()?;
    m.add_class::<Snapshot>()?;
    m.add_function(wrap_pyfunction!(load, m)?)?;
    m.add_function(wrap_pyfunction!(loads, m)?)?;
    m.add_function(wrap_pyfunction!(sqlite_version, m)?)?;
    fail::add_to(m)?;
    m.add("__version__", env!("CARGO_PKG_VERSION"))?;
    Ok(())
}
