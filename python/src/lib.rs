//! Python bindings for forklite.
//!
//! The module keeps three rules, each for a reason the Rust crate documents:
//!
//! - **No connection object reaches Python on the pooled path.** A pooled
//!   connection serves one snapshot after another, so nothing may be left
//!   on it: Python gets methods that run SQL and return values, and no
//!   handle on which to register a function or a hook.
//! - **One thread at a time per connection.** Connections are opened without
//!   SQLite's own mutex, so every object that owns one keeps it behind a
//!   lock, taken for the length of one call.
//! - **The interpreter lock is released around SQLite.** Arguments are
//!   copied out of Python first and results are copied back afterwards, so
//!   no Python object is touched while it is released. The connection's lock
//!   is taken only after the interpreter lock is released, never the other
//!   way round, so two threads cannot wait on each other.

use std::path::PathBuf;
use std::sync::{Mutex, MutexGuard, PoisonError};

use forklite::rusqlite::types::{Value, ValueRef};
use forklite::rusqlite::{self, Connection, Statement};
use pyo3::create_exception;
use pyo3::exceptions::{PyException, PyTypeError, PyValueError};
use pyo3::prelude::*;
use pyo3::types::{
    PyBool, PyByteArray, PyBytes, PyDict, PyFloat, PyInt, PyList, PyString, PyTuple,
};

create_exception!(forklite, Error, PyException, "Base class of the errors this package raises.");
create_exception!(forklite, SqliteError, Error, "SQLite reported an error.");
create_exception!(
    forklite,
    ClosedError,
    Error,
    "The transaction has ended or the fork is closed, and can no longer be used."
);
create_exception!(
    forklite,
    TransactionOpenError,
    Error,
    "The fork has a write transaction in progress; commit or roll back first."
);
create_exception!(
    forklite,
    InvalidImageError,
    Error,
    "The bytes are not a database this package can load."
);

// ---------------------------------------------------------------------------
// Errors
// ---------------------------------------------------------------------------

/// What can go wrong while the interpreter lock is released. Turned into a
/// Python exception once it is held again.
enum Fail {
    Lib(forklite::Error),
    /// The object no longer owns a connection.
    Closed(&'static str),
    /// The caller passed something that does not fit the statement.
    Usage(String),
}

impl From<forklite::Error> for Fail {
    fn from(e: forklite::Error) -> Self {
        Fail::Lib(e)
    }
}

impl From<rusqlite::Error> for Fail {
    fn from(e: rusqlite::Error) -> Self {
        Fail::Lib(forklite::Error::Sqlite(e))
    }
}

impl From<Fail> for PyErr {
    fn from(fail: Fail) -> PyErr {
        match fail {
            Fail::Lib(forklite::Error::Sqlite(e)) => SqliteError::new_err(e.to_string()),
            Fail::Lib(e @ forklite::Error::TransactionOpen) => {
                TransactionOpenError::new_err(e.to_string())
            }
            Fail::Lib(e @ forklite::Error::InvalidImage(_)) => {
                InvalidImageError::new_err(e.to_string())
            }
            Fail::Lib(forklite::Error::Io(e)) => PyErr::from(e),
            Fail::Lib(e) => Error::new_err(e.to_string()),
            Fail::Closed(what) => ClosedError::new_err(what),
            Fail::Usage(what) => PyValueError::new_err(what),
        }
    }
}

/// The closures passed to the Rust crate return `rusqlite::Result`. This
/// carries a [`Fail`] through one and back out.
fn through<T>(
    run: impl FnOnce() -> Result<T, Fail>,
    slot: &mut Option<Fail>,
) -> rusqlite::Result<T> {
    run().map_err(|fail| match fail {
        Fail::Lib(forklite::Error::Sqlite(e)) => e,
        other => {
            *slot = Some(other);
            rusqlite::Error::ExecuteReturnedResults
        }
    })
}

/// The other half of [`through`]: the failure that was set aside wins over
/// the placeholder error.
fn back<T>(result: Result<T, forklite::Error>, slot: Option<Fail>) -> Result<T, Fail> {
    match (result, slot) {
        (_, Some(fail)) => Err(fail),
        (result, None) => result.map_err(Fail::Lib),
    }
}

fn lock<T>(mutex: &Mutex<T>) -> MutexGuard<'_, T> {
    // A panic while the lock was held leaves the value as it was; there is
    // nothing more to protect by refusing it.
    mutex.lock().unwrap_or_else(PoisonError::into_inner)
}

// ---------------------------------------------------------------------------
// Values in and out
// ---------------------------------------------------------------------------

/// Parameters of one statement, copied out of Python.
enum Params {
    Positional(Vec<Value>),
    Named(Vec<(String, Value)>),
}

fn to_value(item: &Bound<'_, PyAny>) -> PyResult<Value> {
    if item.is_none() {
        Ok(Value::Null)
    } else if let Ok(flag) = item.cast::<PyBool>() {
        Ok(Value::Integer(i64::from(flag.is_true())))
    } else if item.is_instance_of::<PyInt>() {
        // Raises OverflowError past 64 bits, as the standard module does.
        Ok(Value::Integer(item.extract::<i64>()?))
    } else if item.is_instance_of::<PyFloat>() {
        Ok(Value::Real(item.extract::<f64>()?))
    } else if item.is_instance_of::<PyString>() {
        Ok(Value::Text(item.extract::<String>()?))
    } else if let Ok(bytes) = item.cast::<PyBytes>() {
        Ok(Value::Blob(bytes.as_bytes().to_vec()))
    } else if item.is_instance_of::<PyByteArray>() || is_memoryview(item)? {
        let bytes = item.py().get_type::<PyBytes>().call1((item,))?;
        Ok(Value::Blob(bytes.cast::<PyBytes>()?.as_bytes().to_vec()))
    } else {
        Err(PyTypeError::new_err(format!(
            "cannot bind a value of type {}; use None, int, float, str or bytes",
            item.get_type().name()?
        )))
    }
}

fn is_memoryview(item: &Bound<'_, PyAny>) -> PyResult<bool> {
    Ok(item.get_type().name()? == "memoryview")
}

fn to_params(params: Option<&Bound<'_, PyAny>>) -> PyResult<Params> {
    let Some(params) = params.filter(|p| !p.is_none()) else {
        return Ok(Params::Positional(Vec::new()));
    };
    if let Ok(named) = params.cast::<PyDict>() {
        let mut out = Vec::with_capacity(named.len());
        for (name, value) in named.iter() {
            out.push((name.extract::<String>()?, to_value(&value)?));
        }
        return Ok(Params::Named(out));
    }
    // A string is a sequence of characters, which is never what was meant.
    if params.is_instance_of::<PyString>() || params.is_instance_of::<PyBytes>() {
        return Err(PyTypeError::new_err(
            "parameters must be a sequence or a dict, not a string; write (value,) for one value",
        ));
    }
    let mut out = Vec::new();
    for item in params.try_iter()? {
        out.push(to_value(&item?)?);
    }
    Ok(Params::Positional(out))
}

fn to_many(seq: &Bound<'_, PyAny>) -> PyResult<Vec<Params>> {
    let mut out = Vec::new();
    for params in seq.try_iter()? {
        out.push(to_params(Some(&params?))?);
    }
    Ok(out)
}

/// One value of a result row, copied out of SQLite.
enum Cell {
    Null,
    Integer(i64),
    Real(f64),
    Text(String),
    Blob(Vec<u8>),
}

/// The rows of one statement.
struct Table {
    columns: Vec<String>,
    rows: Vec<Vec<Cell>>,
}

fn cell_to_py<'py>(py: Python<'py>, cell: Cell) -> PyResult<Bound<'py, PyAny>> {
    Ok(match cell {
        Cell::Null => py.None().into_bound(py),
        Cell::Integer(n) => n.into_pyobject(py)?.into_any(),
        Cell::Real(x) => x.into_pyobject(py)?.into_any(),
        Cell::Text(s) => PyString::new(py, &s).into_any(),
        Cell::Blob(b) => PyBytes::new(py, &b).into_any(),
    })
}

impl Table {
    fn into_tuples(self, py: Python<'_>) -> PyResult<Bound<'_, PyList>> {
        let out = PyList::empty(py);
        for row in self.rows {
            let cells =
                row.into_iter().map(|cell| cell_to_py(py, cell)).collect::<PyResult<Vec<_>>>()?;
            out.append(PyTuple::new(py, cells)?)?;
        }
        Ok(out)
    }

    fn into_dicts(self, py: Python<'_>) -> PyResult<Bound<'_, PyList>> {
        let names: Vec<_> = self.columns.iter().map(|name| PyString::new(py, name)).collect();
        let out = PyList::empty(py);
        for row in self.rows {
            let dict = PyDict::new(py);
            for (name, cell) in names.iter().zip(row) {
                dict.set_item(name, cell_to_py(py, cell)?)?;
            }
            out.append(dict)?;
        }
        Ok(out)
    }
}

// ---------------------------------------------------------------------------
// Running SQL on a connection. No Python object is in reach here.
// ---------------------------------------------------------------------------

fn bind(stmt: &mut Statement<'_>, params: &Params) -> Result<(), Fail> {
    let wanted = stmt.parameter_count();
    match params {
        Params::Positional(values) => {
            if values.len() != wanted {
                return Err(Fail::Usage(format!(
                    "the statement takes {wanted} parameters and {} were given",
                    values.len()
                )));
            }
            for (at, value) in values.iter().enumerate() {
                stmt.raw_bind_parameter(at + 1, value)?;
            }
        }
        Params::Named(values) => {
            for at in 1..=wanted {
                let Some(name) = stmt.parameter_name(at).map(str::to_owned) else {
                    return Err(Fail::Usage(format!(
                        "parameter {at} of the statement has no name; give the values as a sequence"
                    )));
                };
                // The name comes with its prefix: `:name`, `@name` or `$name`.
                let bare = &name[1..];
                let Some((_, value)) = values.iter().find(|(key, _)| key == bare) else {
                    return Err(Fail::Usage(format!("no value was given for parameter {name}")));
                };
                stmt.raw_bind_parameter(at, value)?;
            }
        }
    }
    Ok(())
}

/// Prepares, binds and steps one statement to its end, keeping its rows.
fn query(conn: &Connection, sql: &str, params: &Params) -> Result<Table, Fail> {
    let mut stmt = conn.prepare_cached(sql)?;
    bind(&mut stmt, params)?;
    let mut rows = stmt.raw_query();
    let mut out = Vec::new();
    while let Some(row) = rows.next()? {
        // The width is read from the row and not from the statement before
        // it ran. A cached statement compiled before a schema change is
        // compiled again by SQLite on its first step, and only then does
        // `SELECT *` have the columns the table has now.
        let width = row.as_ref().column_count();
        let mut cells = Vec::with_capacity(width);
        for at in 0..width {
            cells.push(match row.get_ref(at)? {
                ValueRef::Null => Cell::Null,
                ValueRef::Integer(n) => Cell::Integer(n),
                ValueRef::Real(x) => Cell::Real(x),
                ValueRef::Text(bytes) => match std::str::from_utf8(bytes) {
                    Ok(text) => Cell::Text(text.to_owned()),
                    Err(_) => {
                        let name = row.as_ref().column_name(at)?;
                        return Err(Fail::Usage(format!(
                            "column {name} holds text that is not valid UTF-8; \
                             read it with CAST({name} AS BLOB)"
                        )));
                    }
                },
                ValueRef::Blob(bytes) => Cell::Blob(bytes.to_vec()),
            });
        }
        out.push(cells);
    }
    drop(rows);
    // After the last step, for the same reason.
    let columns = stmt.column_names().map(str::to_owned).collect();
    Ok(Table { columns, rows: out })
}

/// Runs one statement and returns how many rows it changed. Rows it returns
/// are read and dropped.
fn execute(conn: &Connection, sql: &str, params: &Params) -> Result<u64, Fail> {
    execute_many(conn, sql, std::slice::from_ref(params))
}

/// Runs one statement once per set of parameters and returns how many rows
/// that changed in all.
fn execute_many(conn: &Connection, sql: &str, many: &[Params]) -> Result<u64, Fail> {
    let mut stmt = conn.prepare_cached(sql)?;
    let mut changed = 0;
    for params in many {
        bind(&mut stmt, params)?;
        // `sqlite3_changes` keeps the count of the last statement that
        // changed rows, so a statement that changes none must not report it.
        let before = conn.total_changes();
        let mut rows = stmt.raw_query();
        while rows.next()?.is_some() {}
        drop(rows);
        if conn.total_changes() != before {
            changed += conn.changes();
        }
    }
    Ok(changed)
}

/// What a method does with the connection it was given.
enum Work<'a> {
    Query(&'a str, &'a Params),
    Execute(&'a str, &'a Params),
    ExecuteMany(&'a str, &'a [Params]),
    Script(&'a str),
}

enum Done {
    Rows(Table),
    Changed(u64),
    Nothing,
}

impl Work<'_> {
    fn run(&self, conn: &Connection) -> Result<Done, Fail> {
        Ok(match self {
            Work::Query(sql, params) => Done::Rows(query(conn, sql, params)?),
            Work::Execute(sql, params) => Done::Changed(execute(conn, sql, params)?),
            Work::ExecuteMany(sql, many) => Done::Changed(execute_many(conn, sql, many)?),
            Work::Script(sql) => {
                conn.execute_batch(sql)?;
                Done::Nothing
            }
        })
    }
}

impl Done {
    fn rows(self) -> Table {
        match self {
            Done::Rows(table) => table,
            _ => unreachable!("a query returns rows"),
        }
    }

    fn changed(self) -> u64 {
        match self {
            Done::Changed(n) => n,
            _ => unreachable!("an execute returns a count"),
        }
    }
}

// ---------------------------------------------------------------------------
// Database
// ---------------------------------------------------------------------------

fn options(pool_size: usize, cache_pages: u32, lookaside: bool) -> forklite::Options {
    forklite::Options { pool_size, cache_pages, lookaside, ..forklite::Options::default() }
}

/// A database: a pointer to the current snapshot, the head.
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

    /// Shorthand for `head.fork()`.
    fn fork(&self, py: Python<'_>) -> PyResult<Fork> {
        self.head().fork(py)
    }

    /// Makes `winner` the head and returns the previous head.
    fn promote(&self, winner: &Snapshot) -> Snapshot {
        Snapshot { snapshot: self.db.promote(&winner.snapshot) }
    }

    /// Makes `winner` the head only if the head is still `expected`.
    /// Returns whether it did.
    fn compare_and_promote(&self, expected: &Snapshot, winner: &Snapshot) -> bool {
        self.db.compare_and_promote(&expected.snapshot, &winner.snapshot).is_ok()
    }

    /// Memory in use by the process and what this database's pool did.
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

/// Loads a SQLite database image held in memory, such as the contents of a
/// database file or the result of `Snapshot.to_bytes`.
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
    // The bytes belong to a Python object, so the interpreter lock stays.
    let _ = py;
    let db = forklite::Db::import_bytes(data, opts).map_err(Fail::Lib)?;
    Ok(Database { db })
}

/// The version of the SQLite compiled into this package.
#[pyfunction]
fn sqlite_version() -> &'static str {
    rusqlite::version()
}

// ---------------------------------------------------------------------------
// Snapshot
// ---------------------------------------------------------------------------

/// An immutable version of the database. Holding one costs a pointer; it
/// keeps alive only the pages no other version shares.
#[pyclass(module = "forklite", frozen)]
struct Snapshot {
    snapshot: forklite::Snapshot,
}

impl Snapshot {
    /// Runs `work` on a branch and discards whatever it changed.
    fn read(&self, py: Python<'_>, work: Work<'_>) -> PyResult<Done> {
        let snapshot = &self.snapshot;
        let done = py.detach(|| {
            let mut slot = None;
            let result = snapshot.read(|conn| through(|| work.run(conn), &mut slot));
            back(result, slot)
        })?;
        Ok(done)
    }

    /// Runs `work` in one transaction on a branch and returns the result as
    /// a new snapshot.
    fn apply(&self, py: Python<'_>, work: Work<'_>) -> PyResult<Snapshot> {
        let snapshot = &self.snapshot;
        let child = py.detach(|| {
            let mut slot = None;
            let result = snapshot.apply(|tx| through(|| work.run(tx), &mut slot));
            back(result, slot).map(|(_, child)| child)
        })?;
        Ok(Snapshot { snapshot: child })
    }
}

#[pymethods]
impl Snapshot {
    /// Runs one statement and returns its rows as a list of tuples.
    /// Anything the statement writes is discarded.
    #[pyo3(signature = (sql, params=None))]
    fn query<'py>(
        &self,
        py: Python<'py>,
        sql: &str,
        params: Option<&Bound<'py, PyAny>>,
    ) -> PyResult<Bound<'py, PyList>> {
        let params = to_params(params)?;
        self.read(py, Work::Query(sql, &params))?.rows().into_tuples(py)
    }

    /// As `query`, with each row as a dict keyed by column name.
    #[pyo3(signature = (sql, params=None))]
    fn query_dicts<'py>(
        &self,
        py: Python<'py>,
        sql: &str,
        params: Option<&Bound<'py, PyAny>>,
    ) -> PyResult<Bound<'py, PyList>> {
        let params = to_params(params)?;
        self.read(py, Work::Query(sql, &params))?.rows().into_dicts(py)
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
        self.apply(py, Work::Execute(sql, &params))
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
        self.apply(py, Work::ExecuteMany(sql, &many))
    }

    /// Runs several statements separated by semicolons in one transaction
    /// and returns the result as a new snapshot.
    fn executescript(&self, py: Python<'_>, sql: &str) -> PyResult<Snapshot> {
        self.apply(py, Work::Script(sql))
    }

    /// Opens a transaction on a branch of this snapshot, for several
    /// statements. Use it in a `with` block: leaving the block commits, an
    /// exception rolls back, and `tx.snapshot` is the result.
    ///
    /// An open transaction keeps a connection to itself. Do the slow work
    /// (a network call, a model call) outside the block.
    fn begin(&self, py: Python<'_>) -> PyResult<Transaction> {
        let snapshot = &self.snapshot;
        let tx = py.detach(|| snapshot.begin()).map_err(Fail::Lib)?;
        Ok(Transaction { state: Mutex::new(State::Open(tx)) })
    }

    /// Opens a writable branch with a connection of its own, for work that
    /// needs to hold a connection or change its settings.
    fn fork(&self, py: Python<'_>) -> PyResult<Fork> {
        let snapshot = &self.snapshot;
        let fork = py.detach(|| snapshot.fork()).map_err(Fail::Lib)?;
        Ok(Fork { fork: Mutex::new(Some(fork)) })
    }

    /// The database as a SQLite file image.
    fn to_bytes<'py>(&self, py: Python<'py>) -> Bound<'py, PyBytes> {
        let snapshot = &self.snapshot;
        let image = py.detach(|| snapshot.export_bytes());
        PyBytes::new(py, &image)
    }

    /// Writes the database to a regular SQLite file, replacing it. The write
    /// is not atomic: write to a new name and rename it into place.
    fn save(&self, py: Python<'_>, path: PathBuf) -> PyResult<()> {
        let snapshot = &self.snapshot;
        py.detach(|| snapshot.export_file(path)).map_err(Fail::Lib)?;
        Ok(())
    }

    /// Size of the database in units of 4 KiB.
    #[getter]
    fn page_count(&self) -> u64 {
        self.snapshot.page_count()
    }

    /// True when both are the same version of the database.
    fn same_as(&self, other: &Snapshot) -> bool {
        self.snapshot.ptr_eq(&other.snapshot)
    }

    fn __repr__(&self) -> String {
        format!("<forklite.Snapshot, {} pages of 4 KiB>", self.snapshot.page_count())
    }
}

// ---------------------------------------------------------------------------
// Transaction
// ---------------------------------------------------------------------------

enum State {
    Open(forklite::OpenTransaction),
    Committed(forklite::Snapshot),
    RolledBack,
}

const TRANSACTION_ENDED: &str = "the transaction has ended";

/// A transaction in progress on a branch of a snapshot, from
/// `Snapshot.begin`.
#[pyclass(module = "forklite", frozen)]
struct Transaction {
    state: Mutex<State>,
}

impl Transaction {
    fn run(&self, py: Python<'_>, work: Work<'_>) -> PyResult<Done> {
        let state = &self.state;
        let done = py.detach(|| match &*lock(state) {
            State::Open(tx) => work.run(tx.conn()),
            _ => Err(Fail::Closed(TRANSACTION_ENDED)),
        })?;
        Ok(done)
    }

    fn finish(&self, py: Python<'_>, commit: bool) -> PyResult<()> {
        let state = &self.state;
        py.detach(|| {
            let mut state = lock(state);
            let State::Open(tx) = std::mem::replace(&mut *state, State::RolledBack) else {
                return Err(Fail::Closed(TRANSACTION_ENDED));
            };
            if commit {
                // A failed commit keeps nothing, so the state stays rolled
                // back.
                *state = State::Committed(tx.commit()?);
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
        sql: &str,
        params: Option<&Bound<'py, PyAny>>,
    ) -> PyResult<Bound<'py, PyList>> {
        let params = to_params(params)?;
        self.run(py, Work::Query(sql, &params))?.rows().into_tuples(py)
    }

    /// As `query`, with each row as a dict keyed by column name.
    #[pyo3(signature = (sql, params=None))]
    fn query_dicts<'py>(
        &self,
        py: Python<'py>,
        sql: &str,
        params: Option<&Bound<'py, PyAny>>,
    ) -> PyResult<Bound<'py, PyList>> {
        let params = to_params(params)?;
        self.run(py, Work::Query(sql, &params))?.rows().into_dicts(py)
    }

    /// Runs one statement and returns how many rows it changed.
    #[pyo3(signature = (sql, params=None))]
    fn execute(
        &self,
        py: Python<'_>,
        sql: &str,
        params: Option<&Bound<'_, PyAny>>,
    ) -> PyResult<u64> {
        let params = to_params(params)?;
        Ok(self.run(py, Work::Execute(sql, &params))?.changed())
    }

    /// Runs one statement once per set of parameters and returns how many
    /// rows that changed in all.
    fn executemany(
        &self,
        py: Python<'_>,
        sql: &str,
        seq_of_params: &Bound<'_, PyAny>,
    ) -> PyResult<u64> {
        let many = to_many(seq_of_params)?;
        Ok(self.run(py, Work::ExecuteMany(sql, &many))?.changed())
    }

    /// Runs several statements separated by semicolons.
    fn executescript(&self, py: Python<'_>, sql: &str) -> PyResult<()> {
        self.run(py, Work::Script(sql)).map(|_| ())
    }

    /// Commits and returns the result as a new snapshot. The transaction
    /// cannot be used afterwards.
    fn commit(&self, py: Python<'_>) -> PyResult<Snapshot> {
        self.finish(py, true)?;
        self.snapshot()
    }

    /// Discards everything the transaction did. The transaction cannot be
    /// used afterwards.
    fn rollback(&self, py: Python<'_>) -> PyResult<()> {
        self.finish(py, false)
    }

    /// The snapshot the transaction committed.
    #[getter]
    fn snapshot(&self) -> PyResult<Snapshot> {
        match &*lock(&self.state) {
            State::Committed(snapshot) => Ok(Snapshot { snapshot: snapshot.clone() }),
            State::Open(_) => Err(Error::new_err("the transaction has not been committed yet")),
            State::RolledBack => Err(Error::new_err("the transaction was rolled back")),
        }
    }

    /// True until the transaction is committed or rolled back.
    #[getter]
    fn is_open(&self) -> bool {
        matches!(&*lock(&self.state), State::Open(_))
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
        if self.is_open() {
            self.finish(py, exc_type.is_none())?;
        }
        Ok(false)
    }

    fn __repr__(&self) -> &'static str {
        match &*lock(&self.state) {
            State::Open(_) => "<forklite.Transaction, open>",
            State::Committed(_) => "<forklite.Transaction, committed>",
            State::RolledBack => "<forklite.Transaction, rolled back>",
        }
    }
}

// ---------------------------------------------------------------------------
// Fork
// ---------------------------------------------------------------------------

const FORK_CLOSED: &str = "the fork is closed";

/// A writable branch of a snapshot with a connection of its own. Statements
/// commit one by one unless the SQL opens a transaction. Closing the fork
/// discards whatever no snapshot was taken of.
#[pyclass(module = "forklite", frozen)]
struct Fork {
    fork: Mutex<Option<forklite::Fork>>,
}

impl Fork {
    fn with<T: Send>(
        &self,
        py: Python<'_>,
        f: impl FnOnce(&forklite::Fork) -> Result<T, Fail> + Send,
    ) -> PyResult<T> {
        let fork = &self.fork;
        let out = py.detach(|| match &*lock(fork) {
            Some(fork) => f(fork),
            None => Err(Fail::Closed(FORK_CLOSED)),
        })?;
        Ok(out)
    }

    fn run(&self, py: Python<'_>, work: Work<'_>) -> PyResult<Done> {
        self.with(py, |fork| work.run(fork.conn()))
    }
}

#[pymethods]
impl Fork {
    /// Runs one statement and returns its rows as a list of tuples.
    #[pyo3(signature = (sql, params=None))]
    fn query<'py>(
        &self,
        py: Python<'py>,
        sql: &str,
        params: Option<&Bound<'py, PyAny>>,
    ) -> PyResult<Bound<'py, PyList>> {
        let params = to_params(params)?;
        self.run(py, Work::Query(sql, &params))?.rows().into_tuples(py)
    }

    /// As `query`, with each row as a dict keyed by column name.
    #[pyo3(signature = (sql, params=None))]
    fn query_dicts<'py>(
        &self,
        py: Python<'py>,
        sql: &str,
        params: Option<&Bound<'py, PyAny>>,
    ) -> PyResult<Bound<'py, PyList>> {
        let params = to_params(params)?;
        self.run(py, Work::Query(sql, &params))?.rows().into_dicts(py)
    }

    /// Runs one statement and returns how many rows it changed.
    #[pyo3(signature = (sql, params=None))]
    fn execute(
        &self,
        py: Python<'_>,
        sql: &str,
        params: Option<&Bound<'_, PyAny>>,
    ) -> PyResult<u64> {
        let params = to_params(params)?;
        Ok(self.run(py, Work::Execute(sql, &params))?.changed())
    }

    /// Runs one statement once per set of parameters and returns how many
    /// rows that changed in all.
    fn executemany(
        &self,
        py: Python<'_>,
        sql: &str,
        seq_of_params: &Bound<'_, PyAny>,
    ) -> PyResult<u64> {
        let many = to_many(seq_of_params)?;
        Ok(self.run(py, Work::ExecuteMany(sql, &many))?.changed())
    }

    /// Runs several statements separated by semicolons.
    fn executescript(&self, py: Python<'_>, sql: &str) -> PyResult<()> {
        self.run(py, Work::Script(sql)).map(|_| ())
    }

    /// The committed contents as a snapshot. The fork stays open and later
    /// writes do not change the snapshot.
    fn snapshot(&self, py: Python<'_>) -> PyResult<Snapshot> {
        let snapshot = self.with(py, |fork| Ok(fork.snapshot()?))?;
        Ok(Snapshot { snapshot })
    }

    /// Closes the connection and discards whatever no snapshot was taken of.
    /// Closing twice is fine.
    fn close(&self, py: Python<'_>) {
        let fork = &self.fork;
        py.detach(|| drop(lock(fork).take()));
    }

    /// True once the fork is closed.
    #[getter]
    fn closed(&self) -> bool {
        lock(&self.fork).is_none()
    }

    fn __enter__(slf: Bound<'_, Self>) -> Bound<'_, Self> {
        slf
    }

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

    fn __repr__(&self) -> &'static str {
        if self.closed() { "<forklite.Fork, closed>" } else { "<forklite.Fork, open>" }
    }
}

// ---------------------------------------------------------------------------
// Module
// ---------------------------------------------------------------------------

#[pymodule]
fn _forklite(m: &Bound<'_, PyModule>) -> PyResult<()> {
    let py = m.py();
    m.add_class::<Database>()?;
    m.add_class::<Snapshot>()?;
    m.add_class::<Transaction>()?;
    m.add_class::<Fork>()?;
    m.add_function(wrap_pyfunction!(load, m)?)?;
    m.add_function(wrap_pyfunction!(loads, m)?)?;
    m.add_function(wrap_pyfunction!(sqlite_version, m)?)?;
    m.add("Error", py.get_type::<Error>())?;
    m.add("SqliteError", py.get_type::<SqliteError>())?;
    m.add("ClosedError", py.get_type::<ClosedError>())?;
    m.add("TransactionOpenError", py.get_type::<TransactionOpenError>())?;
    m.add("InvalidImageError", py.get_type::<InvalidImageError>())?;
    m.add("__version__", env!("CARGO_PKG_VERSION"))?;
    Ok(())
}
