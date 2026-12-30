//! Python bindings for forklite.
//!
//! The module keeps four rules, each for a reason the library documents:
//!
//! - **No connection reaches Python on the pooled path.** A pooled
//!   connection serves one snapshot after another, so nothing may be left
//!   on it: Python gets methods that run SQL and return values, and no
//!   handle on which to register a function or a hook.
//! - **One thread at a time on a connection.** Connections are opened
//!   without SQLite's own mutex, so an object that holds one between calls
//!   keeps it behind a lock, taken for the length of one call.
//! - **SQL is held to a policy unless the caller says otherwise.** The
//!   methods that run SQL on a pooled connection are what a program hands
//!   SQL it did not write to. A database is therefore opened under
//!   `Policy::DmlDdl`, and what one statement returns, or one diff, is
//!   bounded in rows and in bytes. A fork is the way out: its connection is
//!   the caller's own, under no policy and with no bound.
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

mod counts;
mod diff;
mod fail;
mod fork;
mod host;
mod mark;
mod policy;
mod preview;
mod sql;
mod transaction;
mod values;

use std::path::PathBuf;
use std::sync::{Arc, Mutex, MutexGuard, PoisonError};
use std::time::Duration;

use forklite::PreviewLimits;
use forklite::rusqlite::{self, Connection};
use pyo3::exceptions::PyValueError;
use pyo3::prelude::*;
use pyo3::types::{PyAny, PyBytes, PyDict, PyList};

use crate::diff::{
    Diff, DiffCoverage, DiffPreview, DiffRow, DiffSummary, SchemaRow, TableCoverage, TableDiff,
    TablePreview, TableSummary,
};
use crate::fail::{Fail, back, through};
use crate::fork::Fork;
use crate::host::HostFork;
use crate::mark::Mark;
use crate::policy::Policy;
use crate::preview::QueryPreview;
use crate::sql::{Limits, Sql};
use crate::transaction::Transaction;
use crate::values::{Table, to_many, to_params};

/// The lock of an object that holds a connection.
fn lock<T>(mutex: &Mutex<T>) -> MutexGuard<'_, T> {
    // A panic while the lock was held leaves the value as it was; there is
    // nothing more to protect by refusing it.
    mutex.lock().unwrap_or_else(PoisonError::into_inner)
}

/// The most rows one statement returns to Python unless the caller says
/// otherwise. Measured on rows of three small values, a million of them
/// take a second to return and hold some 240 MiB as Python objects.
const MAX_ROWS: u64 = 1_000_000;

/// The most bytes one statement returns to Python unless the caller says
/// otherwise: 64 MiB, which is also the most one value can have under a
/// policy. A row that is read can have more, in several values, and is
/// returned only with a higher limit or none.
const MAX_BYTES: u64 = 64 * 1024 * 1024;

/// What every snapshot has from the database it is of: the limits on what
/// a statement returns to Python, the policy its SQL is held to, for the
/// errors to name, and a mark that tells that database from every other.
///
/// They are one value, and no snapshot, transaction or fork is made
/// without it, so no way to come by a snapshot can keep the limits of its
/// database and lose the mark. The library ties a snapshot to its database
/// in the same places: a snapshot runs on the connections and under the
/// options of the database it came from, and `promote` gives one back as a
/// snapshot of the database that promoted it.
#[derive(Clone)]
pub(crate) struct Home {
    pub(crate) limits: Limits,
    pub(crate) policy: Policy,
    /// Told apart by where it is. It holds nothing.
    mark: Arc<()>,
}

impl Home {
    /// The home of a database that is being opened: no other has its mark.
    fn new(limits: Limits, policy: Policy) -> Home {
        Home { limits, policy, mark: Arc::new(()) }
    }

    fn is(&self, other: &Home) -> bool {
        Arc::ptr_eq(&self.mark, &other.mark)
    }
}

/// What the keyword arguments of `Database`, `load` and `loads` say.
struct Opened {
    opts: forklite::Options,
    limits: Limits,
    /// The policy by the name it was given with.
    policy: &'static str,
}

impl Opened {
    /// The database, once the library has made it from these options.
    fn database(
        self,
        make: impl FnOnce(forklite::Options) -> Result<forklite::Db, Fail>,
    ) -> PyResult<Database> {
        let Opened { opts, limits, policy } = self;
        let (pool_size, deadline, quota_pages) = (opts.pool_size, opts.deadline, opts.quota_pages);
        let db = make(opts)?;
        let home = Home::new(limits, Policy { name: policy, quota: quota_pages.is_some() });
        Ok(Database { db, home, pool_size, deadline, quota_pages })
    }
}

#[expect(clippy::too_many_arguments, reason = "the keyword arguments of `Database`, one by one")]
fn opened(
    pool_size: usize,
    cache_pages: u32,
    lookaside: bool,
    policy: &str,
    max_rows: Option<u64>,
    max_bytes: Option<u64>,
    deadline: Option<f64>,
    quota_pages: Option<u64>,
) -> PyResult<Opened> {
    let (policy, named) = match policy {
        "trusted" => (forklite::Policy::Trusted, "trusted"),
        "read_only" => (forklite::Policy::ReadOnly, "read_only"),
        "dml" => (forklite::Policy::Dml, "dml"),
        "dml_ddl" => (forklite::Policy::DmlDdl, "dml_ddl"),
        other => {
            return Err(PyValueError::new_err(format!(
                "policy is 'trusted', 'read_only', 'dml' or 'dml_ddl', not {other:?}"
            )));
        }
    };
    // Seconds, as Python counts time. What is not a length of time the
    // library counts is refused here: a negative number, one that is not a
    // number, and one of 2^64 nanoseconds or more. The library counts a
    // deadline in nanoseconds and takes one that long for no deadline at
    // all, so a database opened with it would say it has a deadline and
    // have none. The last number 64 bits hold is the library's word for
    // never, and is refused with them.
    let deadline = match deadline {
        None => None,
        Some(seconds) => Some(
            Duration::try_from_secs_f64(seconds)
                .ok()
                .filter(|length| u64::try_from(length.as_nanos()).is_ok_and(|n| n < u64::MAX))
                .ok_or_else(|| {
                    PyValueError::new_err(format!(
                        "deadline is a number of seconds, zero or more and less than 2^64 \
                         nanoseconds (some 584 years), or None, not {seconds:?}"
                    ))
                })?,
        ),
    };
    let opts = forklite::Options {
        pool_size,
        cache_pages,
        lookaside,
        policy,
        deadline,
        quota_pages,
        ..forklite::Options::default()
    };
    Ok(Opened { opts, limits: Limits { rows: max_rows, bytes: max_bytes }, policy: named })
}

/// A database: a pointer to its current snapshot, the head.
///
/// The head is never changed in place. Work happens on snapshots, and
/// `promote` makes one of them the new head.
///
/// `policy` says what the SQL of `Snapshot.query`, `Snapshot.execute` and
/// the methods like them may do, and of a transaction from
/// `Snapshot.begin`:
///
/// - `"dml_ddl"`, the default: read and write the tables of the database,
///   and create, alter and drop its tables, indexes, views and triggers.
///   Virtual tables are read and written, and neither made nor dropped.
/// - `"dml"`: read and write its tables.
/// - `"read_only"`: read them, but for an R-tree.
/// - `"trusted"`: anything. For SQL the program wrote itself.
///
/// Under the first three a statement cannot reach a file, load an
/// extension, attach a database, or change a setting of its connection.
/// One that tries fails with `SqliteError`, whose message names the policy,
/// save where a page quota may be what refused it. A value of more than 64
/// MiB is neither read nor written under them, whatever `max_bytes` is, and
/// fails with `string or blob too big`. A `Fork` is under no policy.
///
/// `max_rows` and `max_bytes` are the most one statement may return to
/// Python from those methods; one that returns more fails with
/// `LimitError` and returns nothing. The bytes of a result are eight for
/// each value and the length of each text and blob. `None` is no limit,
/// and a `Fork` has none. The answer of `Snapshot.diff` is held to both
/// limits too.
///
/// `deadline` is how many seconds the SQL of one such call has, and of one
/// transaction from its `begin` to its end, the time Python takes between
/// its statements included. A statement that is running when the time is
/// up, or is run after it, fails with `SqliteError` and the code
/// `SQLITE_INTERRUPT` when SQLite next asks the time. It asks between the
/// steps of a statement and not within one, and a sort or a function on a
/// long text can be one step of seconds. It stops a statement that runs long,
/// not a call made of short ones, and a commit is never what is stopped. A
/// statement that ends before it is asked gives its answer. `Snapshot.diff`
/// has as many seconds for the whole of it. `None` is no
/// deadline, and a `Fork` has none. A number of 2^64 nanoseconds or more,
/// some 584 years, is refused with `ValueError`: the library does not
/// count that far, and no deadline is said with `None`.
///
/// `quota_pages` is how many pages of 4 KiB the files of one such call, or
/// of one transaction from its `begin` to its end, may hold at one time
/// beyond the pages of its snapshot: the private copy it writes and what
/// SQLite keeps in temporary files for it. A write that needs a page more
/// fails with `SqliteError` and the code `SQLITE_FULL`, and the call keeps
/// nothing. With a quota `SAVEPOINT` is refused under every policy. It
/// bounds those pages, not the memory of the process. `None` is no quota,
/// and a `Fork` has none.
#[pyclass(module = "forklite", frozen)]
struct Database {
    db: forklite::Db,
    home: Home,
    /// What the database was opened with, to be read back.
    pool_size: usize,
    deadline: Option<Duration>,
    quota_pages: Option<u64>,
}

#[pymethods]
impl Database {
    /// An empty database.
    #[new]
    #[expect(clippy::too_many_arguments, reason = "the keyword arguments, one by one")]
    #[pyo3(signature = (
        *,
        pool_size=16,
        cache_pages=256,
        lookaside=true,
        policy="dml_ddl",
        max_rows=Some(MAX_ROWS),
        max_bytes=Some(MAX_BYTES),
        deadline=None,
        quota_pages=None,
    ))]
    fn new(
        py: Python<'_>,
        pool_size: usize,
        cache_pages: u32,
        lookaside: bool,
        policy: &str,
        max_rows: Option<u64>,
        max_bytes: Option<u64>,
        deadline: Option<f64>,
        quota_pages: Option<u64>,
    ) -> PyResult<Self> {
        opened(
            pool_size,
            cache_pages,
            lookaside,
            policy,
            max_rows,
            max_bytes,
            deadline,
            quota_pages,
        )?
        .database(|opts| py.detach(|| forklite::Db::new(opts)).map_err(Fail::Lib))
    }

    /// The current head, as a snapshot.
    #[getter]
    fn head(&self) -> Snapshot {
        Snapshot { snapshot: self.db.head(), home: self.home.clone() }
    }

    /// How many idle connections the database keeps for its calls, as it
    /// was opened. With 0 every call opens a connection of its own.
    #[getter]
    fn pool_size(&self) -> usize {
        self.pool_size
    }

    /// The policy the SQL of its calls is held to, by its name.
    #[getter]
    fn policy(&self) -> &'static str {
        self.home.policy.name
    }

    /// The seconds the SQL of one call has, or `None` for no deadline.
    #[getter]
    fn deadline(&self) -> Option<f64> {
        self.deadline.map(|deadline| deadline.as_secs_f64())
    }

    /// The pages one call may hold beyond its snapshot, or `None` for no
    /// quota.
    #[getter]
    fn quota_pages(&self) -> Option<u64> {
        self.quota_pages
    }

    /// Opens a writable branch of the head with a connection of its own.
    /// The same as `head.fork()`.
    fn fork(&self, py: Python<'_>) -> PyResult<Fork> {
        let db = &self.db;
        let fork = py.detach(|| db.fork()).map_err(Fail::Lib)?;
        Ok(Fork::opened(fork, self.home.clone()))
    }

    /// Makes `winner` the head and returns the head it replaces. Both the
    /// new head and the one returned are snapshots of this database,
    /// whichever database `winner` was of.
    ///
    /// `winner` itself stays a snapshot of its own database. Nothing in it is
    /// checked: a schema that the policy of this database would not have let
    /// a statement write is held as that of a file that was loaded.
    fn promote(&self, winner: &Snapshot) -> Snapshot {
        Snapshot { snapshot: self.db.promote(&winner.snapshot), home: self.home.clone() }
    }

    /// Makes `winner` the head only if the head is still `expected`, and
    /// returns whether it did.
    ///
    /// The head is `expected` when both are the same version, as `same_as`
    /// says, whichever database `expected` is of. `winner` may be of another
    /// database, as in `promote`.
    fn compare_and_promote(&self, expected: &Snapshot, winner: &Snapshot) -> bool {
        self.db.compare_and_promote(&expected.snapshot, &winner.snapshot).is_ok()
    }

    /// Memory in use by the process, in pages of 4 KiB and in nodes of the
    /// page tree, what the connection pool of this database did, and what
    /// its calls held and wrote under a page quota.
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
        out.set_item("quota_peak_pages", stats.quota_peak_pages)?;
        out.set_item("quota_written_pages", stats.quota_written_pages)?;
        out.set_item("quota_refused", stats.quota_refused)?;
        Ok(out)
    }

    fn __repr__(&self) -> String {
        format!("<forklite.Database, {} pages of 4 KiB>", self.db.head().page_count())
    }
}

/// Loads a SQLite database file into memory.
///
/// The file must be at rest and not in WAL mode; it is read as plain bytes.
///
/// The keyword arguments are those of `Database`.
#[pyfunction]
#[pyo3(signature = (
    path,
    *,
    pool_size=16,
    cache_pages=256,
    lookaside=true,
    policy="dml_ddl",
    max_rows=Some(MAX_ROWS),
    max_bytes=Some(MAX_BYTES),
    deadline=None,
    quota_pages=None,
))]
#[expect(clippy::too_many_arguments, reason = "the keyword arguments of `Database`, one by one")]
fn load(
    py: Python<'_>,
    path: PathBuf,
    pool_size: usize,
    cache_pages: u32,
    lookaside: bool,
    policy: &str,
    max_rows: Option<u64>,
    max_bytes: Option<u64>,
    deadline: Option<f64>,
    quota_pages: Option<u64>,
) -> PyResult<Database> {
    opened(pool_size, cache_pages, lookaside, policy, max_rows, max_bytes, deadline, quota_pages)?
        .database(|opts| py.detach(|| forklite::Db::import_file(path, opts)).map_err(Fail::Lib))
}

/// Loads a SQLite database image held in memory as `bytes`: the contents of
/// a database file, or what `Snapshot.to_bytes` returned.
///
/// The keyword arguments are those of `Database`.
#[pyfunction]
#[pyo3(signature = (
    data,
    *,
    pool_size=16,
    cache_pages=256,
    lookaside=true,
    policy="dml_ddl",
    max_rows=Some(MAX_ROWS),
    max_bytes=Some(MAX_BYTES),
    deadline=None,
    quota_pages=None,
))]
#[expect(clippy::too_many_arguments, reason = "the keyword arguments of `Database`, one by one")]
fn loads(
    py: Python<'_>,
    data: &[u8],
    pool_size: usize,
    cache_pages: u32,
    lookaside: bool,
    policy: &str,
    max_rows: Option<u64>,
    max_bytes: Option<u64>,
    deadline: Option<f64>,
    quota_pages: Option<u64>,
) -> PyResult<Database> {
    // `bytes` never change, and the caller holds them for the length of the
    // call, so they are read with the interpreter lock released.
    opened(pool_size, cache_pages, lookaside, policy, max_rows, max_bytes, deadline, quota_pages)?
        .database(|opts| py.detach(|| forklite::Db::import_bytes(data, opts)).map_err(Fail::Lib))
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
    /// The limits and the mark of the database the snapshot is of, which
    /// every snapshot made from this one has too.
    pub(crate) home: Home,
}

impl Snapshot {
    /// Runs `work` on a branch of the snapshot, with the interpreter lock
    /// released, and discards whatever it wrote. `sql` is what it runs.
    fn read<T: Send>(
        &self,
        py: Python<'_>,
        sql: Sql<'_>,
        work: impl FnOnce(&Connection) -> Result<T, Fail> + Send,
    ) -> PyResult<T> {
        let (snapshot, policy) = (&self.snapshot, self.home.policy);
        let work = |conn: &Connection| work(conn).map_err(|fail| policy.explain(fail, sql));
        let done = py.detach(|| {
            let mut slot = None;
            let result = snapshot.read(|conn| through(|| work(conn), &mut slot));
            back(result, slot)
        })?;
        Ok(done)
    }

    /// Runs `work` in one transaction on a branch of the snapshot, with the
    /// interpreter lock released, and returns the result as a snapshot. When
    /// `work` fails nothing is kept. `sql` is what it runs.
    fn apply(
        &self,
        py: Python<'_>,
        sql: Sql<'_>,
        work: impl FnOnce(&Connection) -> Result<(), Fail> + Send,
    ) -> PyResult<Snapshot> {
        let (snapshot, policy) = (&self.snapshot, self.home.policy);
        let work = |tx: &Connection| work(tx).map_err(|fail| policy.explain(fail, sql));
        let child = py.detach(|| {
            let mut slot = None;
            let result = snapshot.apply(|tx| through(|| work(tx), &mut slot));
            back(result, slot).map(|((), child)| child)
        })?;
        Ok(Snapshot { snapshot: child, home: self.home.clone() })
    }

    fn rows(
        &self,
        py: Python<'_>,
        sql: Sql<'_>,
        params: Option<&Bound<'_, PyAny>>,
    ) -> PyResult<Table> {
        let params = to_params(params)?;
        self.read(py, sql, |conn| sql::query(conn, sql, &params, self.home.limits))
    }
}

#[pymethods]
impl Snapshot {
    /// Runs one statement and returns its rows as a list of tuples.
    /// Anything the statement writes is discarded.
    ///
    /// `params` is a sequence for `?` placeholders or a mapping for named
    /// ones: a dict, or any other `collections.abc.Mapping`.
    #[pyo3(signature = (sql, params=None))]
    fn query<'py>(
        &self,
        py: Python<'py>,
        sql: Sql<'_>,
        params: Option<&Bound<'py, PyAny>>,
    ) -> PyResult<Bound<'py, PyList>> {
        self.rows(py, sql, params)?.into_tuples(py)
    }

    /// As `query`, with each row as a dict keyed by column name.
    #[pyo3(signature = (sql, params=None))]
    fn query_dicts<'py>(
        &self,
        py: Python<'py>,
        sql: Sql<'_>,
        params: Option<&Bound<'py, PyAny>>,
    ) -> PyResult<Bound<'py, PyList>> {
        self.rows(py, sql, params)?.into_dicts(py)
    }

    /// The first rows of one statement, and whether they are all of them.
    /// Where `query` raises over its limit and returns nothing, this stops
    /// and says so: `finished` is false when a row was left out or a value
    /// was cut. Anything the statement writes is discarded.
    ///
    /// It has `max_rows` rows at the most and `max_bytes` bytes, counted as
    /// `query` counts them, and of each limit the smaller holds, this one or
    /// that of the database. `...` stands in the place of a text or a blob
    /// longer than what is left of the bytes, and counts as eight. A row that
    /// finds no room even so ends the result.
    ///
    /// A statement that SQLite says only reads is stopped at the row that is
    /// one too many. What it would have done past that row does not happen,
    /// and what it would have failed at there is not raised. Any other runs to
    /// its end, and the rows that find no room are dropped, so if it fails it
    /// raises, however late.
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
        QueryPreview::new(py, self.read(py, sql, |conn| sql::preview(conn, sql, &params, limits))?)
    }

    /// Runs one statement in a transaction of its own and returns the result
    /// as a new snapshot. This snapshot does not change.
    #[pyo3(signature = (sql, params=None))]
    fn execute(
        &self,
        py: Python<'_>,
        sql: Sql<'_>,
        params: Option<&Bound<'_, PyAny>>,
    ) -> PyResult<Snapshot> {
        let params = to_params(params)?;
        self.apply(py, sql, |tx| sql::execute(tx, sql, &params).map(drop))
    }

    /// Runs one statement once per set of parameters, all in one
    /// transaction, and returns the result as a new snapshot.
    fn executemany(
        &self,
        py: Python<'_>,
        sql: Sql<'_>,
        seq_of_params: &Bound<'_, PyAny>,
    ) -> PyResult<Snapshot> {
        let many = to_many(seq_of_params)?;
        self.apply(py, sql, |tx| sql::execute_many(tx, sql, &many).map(drop))
    }

    /// Runs several statements separated by semicolons, all in one
    /// transaction, and returns the result as a new snapshot.
    fn executescript(&self, py: Python<'_>, sql: Sql<'_>) -> PyResult<Snapshot> {
        self.apply(py, sql, |tx| sql::script(tx, sql))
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
        Ok(Transaction::begun(tx, self.home.clone()))
    }

    /// Opens a writable branch of this snapshot with a connection of its
    /// own, for work that holds a connection or changes its settings.
    /// Close it, or use it in a `with` block. For one unit of work `execute`
    /// and `begin` are faster: they reuse connections.
    fn fork(&self, py: Python<'_>) -> PyResult<Fork> {
        let snapshot = &self.snapshot;
        let fork = py.detach(|| snapshot.fork()).map_err(Fail::Lib)?;
        Ok(Fork::opened(fork, self.home.clone()))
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
    /// It is held to `max_rows` and `max_bytes` while it is made. A row that
    /// was deleted, inserted or updated is a row, and so is one of the
    /// schema; the bytes are those of its key and its values, or of the four
    /// fields of a `SchemaRow`, counted as those of a query. An answer over
    /// either raises `LimitError`. The `deadline` is the time of the whole
    /// comparison, the opening of its connection included, and one that is
    /// out of time raises `SqliteError` with the code `SQLITE_INTERRUPT`.
    /// Nothing of the answer is returned then. Of two databases with two
    /// limits the smaller holds. The deadline is no useful bound where SQL
    /// may create views: SQLite compiles them, and is not stopped.
    ///
    /// Tables are matched by name and their rows by rowid, or by primary key
    /// for a table `WITHOUT ROWID`. A table that is new, or whose `CREATE
    /// TABLE` statement is not the one it was, is given whole in `inserted`.
    /// A virtual table is not compared; its shadow tables are.
    fn diff(&self, py: Python<'_>, other: &Snapshot) -> PyResult<Diff> {
        let (first, second) = (&self.snapshot, &other.snapshot);
        let limits = self.home.limits.least(other.home.limits);
        let diff = py.detach(|| diff::compare(first, second, limits))?;
        Diff::new(py, diff)
    }

    /// How much differs between this snapshot and `other`: for each table how
    /// many rows `diff` would list as deleted, inserted and updated, and how
    /// many rows of the schema. No row is kept or returned, so `max_rows` and
    /// `max_bytes` have no say in it. The `deadline` is the time of the whole
    /// call, and no useful bound where SQL may create views: SQLite compiles
    /// them all to list the tables, and is not stopped.
    ///
    /// Each table that was not compared is listed with the reason, and then
    /// `is_empty` is false: a virtual table and its shadow tables, a table
    /// whose statement changed, one that is gone, and one that `diff` fails
    /// at.
    fn diff_summary(&self, py: Python<'_>, other: &Snapshot) -> PyResult<DiffSummary> {
        let (first, second) = (&self.snapshot, &other.snapshot);
        let summary = py.detach(|| first.diff_summary(second)).map_err(Fail::Lib)?;
        DiffSummary::new(py, summary)
    }

    /// The first rows that differ between this snapshot and `other`, and
    /// what of the comparison was finished. It is there to be looked at, and
    /// is not a patch: `diff` gives one.
    ///
    /// It has `max_rows` rows at the most, `max_rows_per_table` of one table
    /// and as many of the schema, and `max_bytes` bytes, counted as `diff`
    /// counts them. The limit of a table is held to that of the whole, and
    /// both of the whole to those of the database. `...` stands in the place
    /// of a text or a blob that finds no room.
    ///
    /// Only where `finished` is true does no row mean no difference, and
    /// `is_empty` is true in no other case. A table that was not compared has
    /// the reason `diff_summary` gives, and is not finished. A table is read
    /// until as many rows differ as there is room for, and one with fewer is
    /// read to its end, which the `deadline` bounds as it does a `diff`.
    #[pyo3(signature = (other, *, max_rows=100, max_rows_per_table=20, max_bytes=1_048_576))]
    fn diff_preview(
        &self,
        py: Python<'_>,
        other: &Snapshot,
        max_rows: u64,
        max_rows_per_table: u64,
        max_bytes: u64,
    ) -> PyResult<DiffPreview> {
        // Held to those of the database and not refused above them: the
        // defaults are to work in every database, and a preview says that it
        // was cut.
        let held = self.home.limits.least(other.home.limits);
        let limits = PreviewLimits {
            max_rows: held.rows.unwrap_or(max_rows).min(max_rows),
            max_rows_per_table,
            max_bytes: held.bytes.unwrap_or(max_bytes).min(max_bytes),
        };
        let (first, second) = (&self.snapshot, &other.snapshot);
        let preview = py.detach(|| first.diff_preview(second, &limits)).map_err(Fail::Lib)?;
        DiffPreview::new(py, preview)
    }

    /// What `diff` with `other` looks at and what it does not: for each table
    /// of either snapshot whether its rows are compared and why not, what the
    /// table is, and whether its statement changed; and what no diff looks
    /// at. No row of a table is read for it. The `deadline` is that of
    /// `diff_summary`, with the same limit.
    fn diff_coverage(&self, py: Python<'_>, other: &Snapshot) -> PyResult<DiffCoverage> {
        let (first, second) = (&self.snapshot, &other.snapshot);
        let coverage = py.detach(|| first.diff_coverage(second)).map_err(Fail::Lib)?;
        DiffCoverage::new(py, coverage)
    }

    /// The database as the bytes of a SQLite database file.
    fn to_bytes<'py>(&self, py: Python<'py>) -> Bound<'py, PyBytes> {
        let snapshot = &self.snapshot;
        let image = py.detach(|| snapshot.export_bytes());
        PyBytes::new(py, &image)
    }

    /// Writes the database to a SQLite database file. A file that is there
    /// is replaced whole or not at all: the bytes go to a new file beside
    /// it, which is then renamed, and an exception means that the old file
    /// is as it was. That the new one outlives a loss of power is not
    /// promised.
    ///
    /// Raises `OSError` for a link, for what is not a regular file, for a
    /// file this process may not write, and beside a `-wal` file or a
    /// `-journal` file that is not empty, which SQLite could apply to the
    /// new file. Do not replace a database that something else has open:
    /// Windows refuses it, and elsewhere what the other writes next fails,
    /// is lost without an error, or ends up beside the new file.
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

    /// The size of the database in bytes, which is the length of what
    /// `to_bytes` returns: 0 for a database nothing was written to yet.
    #[getter]
    fn size_bytes(&self) -> u64 {
        self.snapshot.size_bytes()
    }

    /// The size in bytes SQLite gave a page of this database, or `None` for
    /// a database nothing was written to yet. It is not the unit of
    /// `page_count`, which is 4 KiB in every database.
    ///
    /// Raises `InvalidImageError` when the header of the database gives a
    /// size that is none SQLite takes. A damaged file that was loaded can
    /// have such a header.
    #[getter]
    fn sqlite_page_size(&self) -> PyResult<Option<u32>> {
        Ok(self.snapshot.sqlite_page_size().map_err(Fail::Lib)?)
    }

    /// Whether both are the same version of the database.
    fn same_as(&self, other: &Snapshot) -> bool {
        self.snapshot.ptr_eq(&other.snapshot)
    }

    /// Whether this is a snapshot of `database`: its head, or one made from
    /// a snapshot of it by a statement, a transaction or a fork, or one it
    /// returned from `promote`. Such a snapshot runs its SQL on the
    /// connections of that database, under its policy, its limits, its
    /// deadline and its quota.
    ///
    /// It says which database, not which line of versions: two snapshots
    /// of one database need not have a version in common. And it is not
    /// about contents: a database loaded from the bytes of a snapshot is
    /// another database.
    fn is_of(&self, database: &Database) -> bool {
        self.home.is(&database.home)
    }

    /// For `Episode.stats`, and no part of the API: how many pages of 4 KiB
    /// of this snapshot `other` does not share.
    fn _pages_not_shared_with(&self, py: Python<'_>, other: &Snapshot) -> u64 {
        let (snapshot, other) = (&self.snapshot, &other.snapshot);
        py.detach(|| snapshot.pages_not_shared_with(other))
    }

    /// For `forklite._stdlib`, and no part of the API: a branch for a
    /// connection of the module `sqlite3`.
    fn _host_fork(&self) -> HostFork {
        HostFork::new(self.snapshot.host_fork(), self.home.clone())
    }

    /// For `forklite.env`, and no part of the API: a mark of the version this
    /// is, which does not keep it. Two are equal where `same_as` is true.
    fn _mark(&self) -> Mark {
        Mark(self.snapshot.mark())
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
    m.add_class::<counts::Counts>()?;
    m.add_class::<counts::Tally>()?;
    m.add_class::<Mark>()?;
    m.add_class::<HostFork>()?;
    m.add_class::<Diff>()?;
    m.add_class::<TableDiff>()?;
    m.add_class::<DiffRow>()?;
    m.add_class::<SchemaRow>()?;
    m.add_class::<DiffSummary>()?;
    m.add_class::<TableSummary>()?;
    m.add_class::<DiffCoverage>()?;
    m.add_class::<TableCoverage>()?;
    m.add_class::<DiffPreview>()?;
    m.add_class::<TablePreview>()?;
    m.add_class::<QueryPreview>()?;
    m.add_function(wrap_pyfunction!(load, m)?)?;
    m.add_function(wrap_pyfunction!(loads, m)?)?;
    m.add_function(wrap_pyfunction!(sqlite_version, m)?)?;
    fail::add_to(m)?;
    m.add("__version__", env!("CARGO_PKG_VERSION"))?;
    Ok(())
}
