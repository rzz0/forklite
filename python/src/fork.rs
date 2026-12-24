//! A branch of a snapshot that Python holds, with a connection of its own.

use std::sync::Mutex;

use forklite::rusqlite::Connection;
use pyo3::prelude::*;
use pyo3::types::{PyAny, PyList};

use crate::fail::Fail;
use crate::sql::{Limits, Sql};
use crate::values::{to_many, to_params};
use crate::{Home, Snapshot, lock, sql};

const CLOSED: &str = "the fork is closed";

/// A writable branch of a snapshot with a connection of its own, from
/// `Snapshot.fork` or `Database.fork`. Statements commit one by one unless
/// the SQL opens a transaction. Closing the fork discards whatever no
/// snapshot was taken of.
///
/// The connection is this fork's alone, so SQL may change its settings. It
/// has a lock of its own, as a transaction has: a second thread that uses
/// the fork waits for the first.
///
/// It is also the way out of what a database holds its other calls to: the
/// SQL of a fork is under no policy, and what it returns has no limit.
#[pyclass(module = "forklite", frozen)]
pub(crate) struct Fork {
    fork: Mutex<Option<forklite::Fork>>,
    /// The limits and the mark of the database, for the snapshots taken of
    /// the fork. The limits do not hold the fork itself.
    home: Home,
}

impl Fork {
    pub(crate) fn opened(fork: forklite::Fork, home: Home) -> Self {
        Fork { fork: Mutex::new(Some(fork)), home }
    }

    /// Runs `work` on the fork, with the interpreter lock released.
    fn with<T: Send>(
        &self,
        py: Python<'_>,
        work: impl FnOnce(&forklite::Fork) -> Result<T, Fail> + Send,
    ) -> PyResult<T> {
        let fork = &self.fork;
        let done = py.detach(|| match &*lock(fork) {
            Some(fork) => work(fork),
            None => Err(Fail::Closed(CLOSED)),
        })?;
        Ok(done)
    }

    fn run<T: Send>(
        &self,
        py: Python<'_>,
        work: impl FnOnce(&Connection) -> Result<T, Fail> + Send,
    ) -> PyResult<T> {
        self.with(py, |fork| work(fork.conn()))
    }
}

#[pymethods]
impl Fork {
    /// Runs one statement and returns its rows as a list of tuples.
    #[pyo3(signature = (sql, params=None))]
    fn query<'py>(
        &self,
        py: Python<'py>,
        sql: Sql<'_>,
        params: Option<&Bound<'py, PyAny>>,
    ) -> PyResult<Bound<'py, PyList>> {
        let params = to_params(params)?;
        self.run(py, |conn| sql::query(conn, sql, &params, Limits::NONE))?.into_tuples(py)
    }

    /// As `query`, with each row as a dict keyed by column name.
    #[pyo3(signature = (sql, params=None))]
    fn query_dicts<'py>(
        &self,
        py: Python<'py>,
        sql: Sql<'_>,
        params: Option<&Bound<'py, PyAny>>,
    ) -> PyResult<Bound<'py, PyList>> {
        let params = to_params(params)?;
        self.run(py, |conn| sql::query(conn, sql, &params, Limits::NONE))?.into_dicts(py)
    }

    /// Runs one statement and returns how many rows it changed.
    #[pyo3(signature = (sql, params=None))]
    fn execute(
        &self,
        py: Python<'_>,
        sql: Sql<'_>,
        params: Option<&Bound<'_, PyAny>>,
    ) -> PyResult<u64> {
        let params = to_params(params)?;
        self.run(py, |conn| sql::execute(conn, sql, &params))
    }

    /// Runs one statement once per set of parameters and returns how many
    /// rows that changed in all.
    fn executemany(
        &self,
        py: Python<'_>,
        sql: Sql<'_>,
        seq_of_params: &Bound<'_, PyAny>,
    ) -> PyResult<u64> {
        let many = to_many(seq_of_params)?;
        self.run(py, |conn| sql::execute_many(conn, sql, &many))
    }

    /// Runs several statements separated by semicolons.
    fn executescript(&self, py: Python<'_>, sql: Sql<'_>) -> PyResult<()> {
        self.run(py, |conn| sql::script(conn, sql))
    }

    /// What the fork has committed, as a snapshot. The fork stays open and
    /// what it writes afterwards does not change the snapshot. Raises
    /// `TransactionOpenError` while the SQL has a transaction open.
    ///
    /// Raises `InvalidImageError` when nothing could open the snapshot,
    /// which the SQL can bring about with `PRAGMA journal_mode`: `OFF` and a
    /// rollback in a new database, or `WAL` in the exclusive locking mode.
    /// The message says what to do. A rollback with `journal_mode=OFF` can
    /// also damage a database without a trace in its header, and that is not
    /// noticed.
    fn snapshot(&self, py: Python<'_>) -> PyResult<Snapshot> {
        let snapshot = self.with(py, |fork| Ok(fork.snapshot()?))?;
        Ok(Snapshot { snapshot, home: self.home.clone() })
    }

    /// Another fork that starts from what this one has committed, with a
    /// connection of its own. The same as `snapshot().fork()`.
    fn fork(&self, py: Python<'_>) -> PyResult<Fork> {
        let fork = self.with(py, |fork| Ok(fork.fork()?))?;
        Ok(Fork::opened(fork, self.home.clone()))
    }

    /// Closes the connection and discards whatever no snapshot was taken
    /// of. Closing twice is fine.
    fn close(&self, py: Python<'_>) {
        let fork = &self.fork;
        py.detach(|| drop(lock(fork).take()));
    }

    /// True once the fork is closed.
    #[getter]
    fn closed(&self, py: Python<'_>) -> bool {
        let fork = &self.fork;
        py.detach(|| lock(fork).is_none())
    }

    fn __enter__(slf: Bound<'_, Self>) -> Bound<'_, Self> {
        slf
    }

    /// Closes the fork, whether the block ended or raised.
    #[pyo3(signature = (_exc_type, _exc_value, _traceback))]
    fn __exit__(
        &self,
        py: Python<'_>,
        _exc_type: Option<&Bound<'_, PyAny>>,
        _exc_value: Option<&Bound<'_, PyAny>>,
        _traceback: Option<&Bound<'_, PyAny>>,
    ) -> bool {
        self.close(py);
        false
    }

    fn __repr__(&self, py: Python<'_>) -> &'static str {
        if self.closed(py) { "<forklite.Fork, closed>" } else { "<forklite.Fork, open>" }
    }
}
