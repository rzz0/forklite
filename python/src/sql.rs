//! Running SQL on a connection. No Python object is in reach of the
//! functions that do, so all of it runs with the interpreter lock released.
//! The text they run is a [`Sql`], which a method takes from its arguments
//! while the lock is still held.

use forklite::rusqlite::types::ValueRef;
use forklite::rusqlite::{Connection, Statement};
use pyo3::prelude::*;

use crate::fail::Fail;
use crate::values::{Cell, Params, Table};

/// The text of a statement or of a script, as the caller gave it, with no
/// NUL character in it.
///
/// SQLite reads SQL up to the first NUL and runs that, with no error for
/// what follows. A program that appends to SQL it was handed would lose
/// what it appended, and what it logs would not be what ran. So text with
/// a NUL is refused whole, as the standard `sqlite3` module refuses it.
///
/// Every function of this module that hands text to SQLite takes this
/// type, and the only way to make one is to take it out of a Python object,
/// as a method does with its argument. The text is therefore refused before
/// a connection is taken for it, and a new method cannot leave the check
/// out.
#[derive(Clone, Copy)]
pub(crate) struct Sql<'a>(&'a str);

impl<'a> FromPyObject<'a, '_> for Sql<'a> {
    type Error = PyErr;

    fn extract(text: Borrowed<'a, '_, PyAny>) -> PyResult<Self> {
        let text: &'a str = text.extract()?;
        let Some(byte) = text.find('\0') else {
            return Ok(Sql(text));
        };
        // Where Python counts it: in characters.
        let at = text.get(..byte).unwrap_or_default().chars().count();
        Err(PyErr::from(Fail::Usage(format!(
            "the SQL has a NUL character, at index {at}; SQLite would run only what comes \
             before it, so none of it was run"
        ))))
    }
}

/// The most one statement, or one diff, may return to Python: what
/// `max_rows` and `max_bytes` of a database say. `None` is no bound.
///
/// The bytes of a result are eight for each value, NULL included, and the
/// length of each text and blob. That is the size of what SQLite returned,
/// not of the Python objects made from it.
#[derive(Clone, Copy)]
pub(crate) struct Limits {
    pub(crate) rows: Option<u64>,
    pub(crate) bytes: Option<u64>,
}

impl Limits {
    /// For a connection that is the caller's own.
    pub(crate) const NONE: Limits = Limits { rows: None, bytes: None };

    /// For a result made from two databases: of each limit the smaller, and
    /// where one of the two has no bound, that of the other.
    pub(crate) fn least(self, other: Limits) -> Limits {
        let least = |a: Option<u64>, b: Option<u64>| a.into_iter().chain(b).min();
        Limits { rows: least(self.rows, other.rows), bytes: least(self.bytes, other.bytes) }
    }
}

/// What a result has so far, held to its limits.
pub(crate) struct Returned {
    limits: Limits,
    /// What returned it, and whose the limits are: the two ends of what the
    /// caller is told when it is over one.
    what: &'static str,
    whose: &'static str,
    rows: u64,
    bytes: u64,
}

impl Returned {
    fn by_a_statement(limits: Limits) -> Returned {
        let (what, whose) = ("the statement returned", "this database hands to Python");
        Returned { limits, what, whose, rows: 0, bytes: 0 }
    }

    pub(crate) fn by_a_diff(limits: Limits) -> Returned {
        let (what, whose) = ("the diff has", "its snapshots may hand to Python");
        Returned { limits, what, whose, rows: 0, bytes: 0 }
    }

    /// One more row. It is refused before any of it is copied.
    fn row(&mut self) -> Result<(), Fail> {
        self.rows = self.rows.saturating_add(1);
        match self.limits.rows {
            Some(most) if self.rows > most => Err(Fail::Limit(format!(
                "{} more than {most} rows, the most {} (max_rows)",
                self.what, self.whose
            ))),
            _ => Ok(()),
        }
    }

    /// `count` more values, with `content` bytes of text and blob in them.
    /// They are refused before they are copied.
    fn values(&mut self, count: u64, content: u64) -> Result<(), Fail> {
        let bytes = count.saturating_mul(8).saturating_add(content);
        self.bytes = self.bytes.saturating_add(bytes);
        match self.limits.bytes {
            Some(most) if self.bytes > most => Err(Fail::Limit(format!(
                "{} more than {most} bytes, the most {} (max_bytes)",
                self.what, self.whose
            ))),
            _ => Ok(()),
        }
    }

    /// One more row and its values, all of them at once.
    pub(crate) fn whole_row(&mut self, values: u64, content: u64) -> Result<(), Fail> {
        self.row()?;
        self.values(values, content)
    }
}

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
            // SQLite counts parameters from one.
            for (at, value) in (1..).zip(values) {
                stmt.raw_bind_parameter(at, value)?;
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
                let bare = name.get(1..).unwrap_or_default();
                let Some((_, value)) = values.iter().find(|(key, _)| key == bare) else {
                    return Err(Fail::Usage(format!("no value was given for parameter {name}")));
                };
                stmt.raw_bind_parameter(at, value)?;
            }
        }
    }
    Ok(())
}

/// Prepares, binds and steps one statement to its end, and keeps its rows.
/// A statement that returns more than `limits` is stopped at the row or the
/// value that is one too many, and nothing of it is returned.
pub(crate) fn query(
    conn: &Connection,
    sql: Sql<'_>,
    params: &Params,
    limits: Limits,
) -> Result<Table, Fail> {
    let mut stmt = conn.prepare_cached(sql.0)?;
    bind(&mut stmt, params)?;
    let mut rows = stmt.raw_query();
    let mut out = Vec::new();
    let mut returned = Returned::by_a_statement(limits);
    while let Some(row) = rows.next()? {
        returned.row()?;
        // The width is read from the row and not from the statement before
        // it ran. A cached statement compiled before a change of the schema
        // is compiled again by SQLite on its first step, and only then does
        // `SELECT *` have the columns the table has now.
        let width = row.as_ref().column_count();
        let mut cells = Vec::with_capacity(width);
        for at in 0..width {
            let value = row.get_ref(at)?;
            let content = match value {
                ValueRef::Text(bytes) | ValueRef::Blob(bytes) => bytes.len(),
                ValueRef::Null | ValueRef::Integer(_) | ValueRef::Real(_) => 0,
            };
            returned.values(1, u64::try_from(content).unwrap_or(u64::MAX))?;
            cells.push(match value {
                ValueRef::Null => Cell::Null,
                ValueRef::Integer(n) => Cell::Integer(n),
                ValueRef::Real(x) => Cell::Real(x),
                ValueRef::Text(bytes) => match std::str::from_utf8(bytes) {
                    Ok(text) => Cell::Text(text.to_owned()),
                    Err(_) => {
                        let name = row.as_ref().column_name(at)?;
                        return Err(Fail::Usage(format!(
                            "column {name} holds text that is not valid UTF-8; read it with \
                             CAST({name} AS BLOB)"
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

/// Runs one statement once per set of parameters and returns how many rows
/// that changed in all. Rows it returns are read and dropped.
pub(crate) fn execute_many(conn: &Connection, sql: Sql<'_>, many: &[Params]) -> Result<u64, Fail> {
    let mut stmt = conn.prepare_cached(sql.0)?;
    let mut changed: u64 = 0;
    for params in many {
        bind(&mut stmt, params)?;
        // `sqlite3_changes` keeps the count of the last statement that
        // changed rows, so a statement that changes none must not report
        // the count of the one before it.
        let before = conn.total_changes();
        let mut rows = stmt.raw_query();
        while rows.next()?.is_some() {}
        drop(rows);
        if conn.total_changes() != before {
            changed = changed.saturating_add(conn.changes());
        }
    }
    Ok(changed)
}

/// Runs one statement and returns how many rows it changed.
pub(crate) fn execute(conn: &Connection, sql: Sql<'_>, params: &Params) -> Result<u64, Fail> {
    execute_many(conn, sql, std::slice::from_ref(params))
}

/// Runs statements separated by semicolons. None of them takes parameters.
pub(crate) fn script(conn: &Connection, sql: Sql<'_>) -> Result<(), Fail> {
    Ok(conn.execute_batch(sql.0)?)
}
