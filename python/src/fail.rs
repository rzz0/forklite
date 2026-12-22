//! What can go wrong, and the Python exception each failure becomes.

use forklite::rusqlite;
use pyo3::create_exception;
use pyo3::exceptions::{PyException, PyValueError};
use pyo3::prelude::*;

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
    "The SQL of the fork has a transaction open, so the fork has no committed state to give."
);
create_exception!(
    forklite,
    InvalidImageError,
    Error,
    "The bytes are not a database this package can load."
);

create_exception!(
    forklite,
    LimitError,
    Error,
    "A statement returned more rows or more bytes than its database hands to Python."
);

/// A failure met while the interpreter lock is released. It becomes a Python
/// exception once the lock is held again.
pub(crate) enum Fail {
    Lib(forklite::Error),
    /// The object no longer holds a connection.
    Closed(&'static str),
    /// The caller passed something that does not fit the statement.
    Usage(String),
    /// The statement returned more than the database hands to Python.
    Limit(String),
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
            Fail::Lib(e @ forklite::Error::InvalidImage(_)) => {
                InvalidImageError::new_err(e.to_string())
            }
            // `OSError` and its subclasses, as `open` raises them.
            Fail::Lib(forklite::Error::Io(e)) => PyErr::from(e),
            Fail::Lib(e @ forklite::Error::TransactionOpen) => {
                TransactionOpenError::new_err(e.to_string())
            }
            Fail::Lib(e) => Error::new_err(e.to_string()),
            Fail::Closed(what) => ClosedError::new_err(what),
            Fail::Usage(what) => PyValueError::new_err(what),
            Fail::Limit(what) => LimitError::new_err(what),
        }
    }
}

/// The library takes closures that return `rusqlite::Result`. This carries a
/// [`Fail`] of another kind through one: it is set aside in `slot`, and an
/// error that stands for it goes through the library, which rolls back as
/// for any error.
pub(crate) fn through<T>(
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

/// The other half of [`through`]: a failure that was set aside is the one
/// the caller made, and wins over the error that stood for it.
pub(crate) fn back<T>(result: Result<T, forklite::Error>, slot: Option<Fail>) -> Result<T, Fail> {
    match (result, slot) {
        (_, Some(fail)) => Err(fail),
        (result, None) => result.map_err(Fail::Lib),
    }
}

/// Adds the exceptions to the module.
pub(crate) fn add_to(m: &Bound<'_, PyModule>) -> PyResult<()> {
    let py = m.py();
    m.add("Error", py.get_type::<Error>())?;
    m.add("SqliteError", py.get_type::<SqliteError>())?;
    m.add("ClosedError", py.get_type::<ClosedError>())?;
    m.add("TransactionOpenError", py.get_type::<TransactionOpenError>())?;
    m.add("InvalidImageError", py.get_type::<InvalidImageError>())?;
    m.add("LimitError", py.get_type::<LimitError>())?;
    Ok(())
}
