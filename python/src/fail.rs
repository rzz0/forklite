//! What can go wrong, and the Python exception each failure becomes.

use forklite::rusqlite::{self, ffi};
use pyo3::create_exception;
use pyo3::exceptions::{PyException, PyValueError};
use pyo3::prelude::*;

create_exception!(forklite, Error, PyException, "Base class of the errors this package raises.");
create_exception!(
    forklite,
    SqliteError,
    Error,
    "SQLite reported an error. `code` is SQLite's result code and \
     `extended_code` its extended result code; both are `None` for an error \
     that SQLite itself did not report."
);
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
    "The bytes are not a database this package can load: those of an image, or those \
     a fork or a script left where a snapshot was to be made of them."
);

create_exception!(
    forklite,
    LimitError,
    Error,
    "A statement returned more rows or more bytes than its database hands to Python, or a \
     diff has more than the databases of its two snapshots do."
);

/// A failure met while the interpreter lock is released. It becomes a Python
/// exception once the lock is held again.
pub(crate) enum Fail {
    Lib(forklite::Error),
    /// The object no longer holds a connection.
    Closed(&'static str),
    /// The caller passed something that does not fit the statement.
    Usage(String),
    /// The statement returned more than the database hands to Python, or
    /// the diff has more.
    Limit(String),
    /// The policy refused the statement, and the text says so. The code is the
    /// extended one SQLite gave.
    Refused {
        text: String,
        code: i32,
    },
}

impl Fail {
    /// Whether SQLite was told to refuse the statement, by the policy or by
    /// the quota, which refuses savepoints. One that calls a function the
    /// policy refuses fails with the code of a misspelt one, and only the
    /// message tells the two apart.
    pub(crate) fn is_refusal(&self) -> bool {
        self.refusal().is_some()
    }

    /// The extended code and the words of SQLite, if this is a refusal.
    ///
    /// With `SQLITE_ERROR` the words have to be SQLite's to the end: after
    /// the last colon there is the name of a function it knows, and nothing
    /// more. Other errors of that code can begin with a name out of the
    /// schema. `x: table does not support scanning` is one, where `x` is what
    /// somebody called a table of FTS5.
    pub(crate) fn refusal(&self) -> Option<(i32, &str)> {
        let Fail::Lib(forklite::Error::Sqlite(e)) = self else {
            return None;
        };
        let (code, words) = reported(e)?;
        let refused = match code & PRIMARY {
            ffi::SQLITE_AUTH => true,
            ffi::SQLITE_ERROR => {
                words.strip_prefix("not authorized to use function: ").is_some_and(|name| {
                    name.bytes().all(|byte| byte.is_ascii_alphanumeric() || byte == b'_')
                })
            }
            _ => false,
        };
        refused.then_some((code, words))
    }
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
            Fail::Lib(forklite::Error::Sqlite(e)) => {
                sqlite_error(e.to_string(), reported(&e).map(|(code, _)| code))
            }
            Fail::Refused { text, code } => sqlite_error(text, Some(code)),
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

/// The low eight bits of an extended result code are the result code it
/// extends.
const PRIMARY: i32 = 0xff;

/// The extended result code of an error SQLite reported, and its words.
fn reported(e: &rusqlite::Error) -> Option<(i32, &str)> {
    // The two shapes in which `rusqlite` hands over what SQLite reported:
    // the second is an error of the SQL text, with that text and where in it
    // the error is.
    match e {
        rusqlite::Error::SqliteFailure(error, words) => {
            Some((error.extended_code.get(), words.as_deref().unwrap_or_default()))
        }
        rusqlite::Error::SqlInputError { error, msg, .. } => {
            Some((error.extended_code.get(), msg.as_str()))
        }
        _ => None,
    }
}

/// A `SqliteError` with the two codes SQLite gave, so that a program can
/// tell a statement its policy refused (`SQLITE_AUTH`) from one out of time
/// (`SQLITE_INTERRUPT`) and one over its quota (`SQLITE_FULL`) without
/// reading the message. An error SQLite did not report, such as text with a
/// second statement in it, has neither, and keeps the `None` of the class.
fn sqlite_error(text: String, extended: Option<i32>) -> PyErr {
    let err = SqliteError::new_err(text);
    let Some(extended) = extended else {
        return err;
    };
    let coded = Python::attach(|py| {
        let value = err.value(py);
        value.setattr("code", extended & PRIMARY)?;
        value.setattr("extended_code", extended)
    });
    match coded {
        Ok(()) => err,
        // An exception that cannot take an attribute is not handed over as
        // if it had no code.
        Err(other) => other,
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
    let sqlite_error = py.get_type::<SqliteError>();
    // What an error has when SQLite did not report it.
    sqlite_error.setattr("code", py.None())?;
    sqlite_error.setattr("extended_code", py.None())?;
    m.add("SqliteError", sqlite_error)?;
    m.add("ClosedError", py.get_type::<ClosedError>())?;
    m.add("TransactionOpenError", py.get_type::<TransactionOpenError>())?;
    m.add("InvalidImageError", py.get_type::<InvalidImageError>())?;
    m.add("LimitError", py.get_type::<LimitError>())?;
    Ok(())
}
