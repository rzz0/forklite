//! A transaction that Python holds open between calls.

use std::sync::Mutex;
use std::sync::atomic::{AtomicBool, Ordering};

use forklite::rusqlite::Connection;
use pyo3::prelude::*;
use pyo3::types::{PyAny, PyList};

use crate::fail::{Error, Fail};
use crate::preview::QueryPreview;
use crate::sql::Sql;
use crate::values::{to_many, to_params};
use crate::{Home, Snapshot, lock, sql};

/// Where a transaction is. The snapshot it committed is kept, so that it
/// can be asked for after the `with` block that made it.
enum State {
    Open(forklite::OpenTransaction),
    Committed(forklite::Snapshot),
    RolledBack,
}

const ENDED: &str = "the transaction has ended";

/// A transaction in progress on a branch of a snapshot, from
/// `Snapshot.begin`.
///
/// It keeps one connection to itself until it ends, so it has a lock of its
/// own: a second thread that uses it waits for the first. The lock is taken
/// only with the interpreter lock released, never the other way round, so
/// the two cannot wait on each other.
#[pyclass(module = "forklite", frozen)]
pub(crate) struct Transaction {
    state: Mutex<State>,
    /// Whether a statement was handed to SQLite here, whatever became of it,
    /// and whether the policy refused one.
    given: AtomicBool,
    refused: AtomicBool,
    /// The limits and the mark of the database, for what a statement
    /// returns here and for the snapshot the transaction commits.
    home: Home,
}

impl Transaction {
    pub(crate) fn begun(tx: forklite::OpenTransaction, home: Home) -> Self {
        Transaction {
            state: Mutex::new(State::Open(tx)),
            given: AtomicBool::new(false),
            refused: AtomicBool::new(false),
            home,
        }
    }

    /// For `Episode.stats`: whether a call got as far as handing its
    /// statement to SQLite, which one whose arguments cannot be taken does
    /// not, and whether the policy refused it.
    pub(crate) fn fate(&self) -> (bool, bool) {
        (self.given.load(Ordering::Relaxed), self.refused.load(Ordering::Relaxed))
    }

    /// Runs `work` on the connection of the transaction, with the
    /// interpreter lock released. `sql` is what it runs.
    fn run<T: Send>(
        &self,
        py: Python<'_>,
        sql: Sql<'_>,
        work: impl FnOnce(&Connection) -> Result<T, Fail> + Send,
    ) -> PyResult<T> {
        let (state, given, refused) = (&self.state, &self.given, &self.refused);
        let done = py.detach(|| match &*lock(state) {
            State::Open(tx) => {
                let conn = tx.conn().ok_or(Fail::Closed(ENDED))?;
                given.store(true, Ordering::Relaxed);
                work(conn).map_err(|fail| {
                    if fail.is_refusal() {
                        refused.store(true, Ordering::Relaxed);
                    }
                    self.home.policy.explain(fail, sql)
                })
            }
            State::Committed(_) | State::RolledBack => Err(Fail::Closed(ENDED)),
        })?;
        Ok(done)
    }

    /// Ends the transaction. One that has ended is left as it ended.
    fn finish(&self, py: Python<'_>, commit: bool) -> PyResult<()> {
        let state = &self.state;
        py.detach(|| {
            let mut state = lock(state);
            if !matches!(*state, State::Open(_)) {
                return Err(Fail::Closed(ENDED));
            }
            let State::Open(mut tx) = std::mem::replace(&mut *state, State::RolledBack) else {
                return Err(Fail::Closed(ENDED));
            };
            if commit {
                // A commit that fails keeps nothing, and the state is then
                // already the right one.
                *state = State::Committed(tx.commit()?);
            } else {
                tx.rollback();
            }
            Ok(())
        })?;
        Ok(())
    }
}

#[pymethods]
impl Transaction {
    /// Runs one statement and returns its rows as a list of tuples.
    #[pyo3(signature = (sql, params=None))]
    fn query<'py>(
        &self,
        py: Python<'py>,
        sql: Sql<'_>,
        params: Option<&Bound<'py, PyAny>>,
    ) -> PyResult<Bound<'py, PyList>> {
        let params = to_params(params)?;
        self.run(py, sql, |conn| sql::query(conn, sql, &params, self.home.limits))?.into_tuples(py)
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
        self.run(py, sql, |conn| sql::query(conn, sql, &params, self.home.limits))?.into_dicts(py)
    }

    /// The first rows of one statement, and whether they are all of them, as
    /// `Snapshot.query_preview` gives them. A statement that writes makes every
    /// change, however few of its rows are given, unless SQLite says that it
    /// only reads: that one is stopped, as there.
    #[pyo3(signature = (sql, params=None, *, max_rows=100, max_bytes=1_048_576))]
    fn query_preview(
        &self,
        py: Python<'_>,
        sql: Sql<'_>,
        params: Option<&Bound<'_, PyAny>>,
        max_rows: u64,
        max_bytes: u64,
    ) -> PyResult<QueryPreview> {
        let params = to_params(params)?;
        let limits = self.home.limits.within(max_rows, max_bytes);
        QueryPreview::new(py, self.run(py, sql, |conn| sql::preview(conn, sql, &params, limits))?)
    }

    /// Runs one statement and returns how many rows it changed. A statement
    /// that fails changes nothing, and the transaction goes on.
    #[pyo3(signature = (sql, params=None))]
    fn execute(
        &self,
        py: Python<'_>,
        sql: Sql<'_>,
        params: Option<&Bound<'_, PyAny>>,
    ) -> PyResult<u64> {
        let params = to_params(params)?;
        self.run(py, sql, |conn| sql::execute(conn, sql, &params))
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
        self.run(py, sql, |conn| sql::execute_many(conn, sql, &many))
    }

    /// Runs several statements separated by semicolons.
    fn executescript(&self, py: Python<'_>, sql: Sql<'_>) -> PyResult<()> {
        self.run(py, sql, |conn| sql::script(conn, sql))
    }

    /// Commits and returns the result as a new snapshot. The transaction
    /// cannot be used afterwards.
    fn commit(&self, py: Python<'_>) -> PyResult<Snapshot> {
        self.finish(py, true)?;
        self.snapshot(py)
    }

    /// Discards everything the transaction did. The transaction cannot be
    /// used afterwards.
    fn rollback(&self, py: Python<'_>) -> PyResult<()> {
        self.finish(py, false)
    }

    /// The snapshot the transaction committed.
    #[getter]
    fn snapshot(&self, py: Python<'_>) -> PyResult<Snapshot> {
        let state = &self.state;
        let committed = py.detach(|| match &*lock(state) {
            State::Committed(snapshot) => Ok(snapshot.clone()),
            State::Open(_) => Err("the transaction has not been committed yet"),
            State::RolledBack => Err("the transaction was rolled back"),
        });
        committed
            .map(|snapshot| Snapshot { snapshot, home: self.home.clone() })
            .map_err(Error::new_err)
    }

    /// True until the transaction is committed or rolled back.
    #[getter]
    fn is_open(&self, py: Python<'_>) -> bool {
        let state = &self.state;
        py.detach(|| matches!(&*lock(state), State::Open(_)))
    }

    fn __enter__(slf: Bound<'_, Self>) -> Bound<'_, Self> {
        slf
    }

    /// Commits if the block ended normally and rolls back if it raised. A
    /// transaction the block already ended is left as it is.
    #[pyo3(signature = (exc_type, _exc_value, _traceback))]
    fn __exit__(
        &self,
        py: Python<'_>,
        exc_type: Option<&Bound<'_, PyAny>>,
        _exc_value: Option<&Bound<'_, PyAny>>,
        _traceback: Option<&Bound<'_, PyAny>>,
    ) -> PyResult<bool> {
        if self.is_open(py) {
            self.finish(py, exc_type.is_none())?;
        }
        Ok(false)
    }

    fn __repr__(&self, py: Python<'_>) -> &'static str {
        let state = &self.state;
        py.detach(|| match &*lock(state) {
            State::Open(_) => "<forklite.Transaction, open>",
            State::Committed(_) => "<forklite.Transaction, committed>",
            State::RolledBack => "<forklite.Transaction, rolled back>",
        })
    }
}
