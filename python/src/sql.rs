//! Running SQL on a connection. No Python object is in reach of the
//! functions that do, so all of it runs with the interpreter lock released.
//! The text they run is a [`Sql`], which a method takes from its arguments
//! while the lock is still held.

use forklite::rusqlite::types::ValueRef;
use forklite::rusqlite::{Connection, Row, Statement};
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

impl Sql<'_> {
    /// Whether `SAVEPOINT`, `RELEASE` or `ROLLBACK` is anywhere in the text,
    /// in any case. No statement about a savepoint is without one of them.
    ///
    /// It is so of a text that has one in a literal, in a comment or in a
    /// name too. To tell those apart is to read SQL as SQLite reads it.
    pub(crate) fn may_name_a_savepoint(self) -> bool {
        let text = self.0.to_ascii_lowercase();
        ["savepoint", "release", "rollback"].iter().any(|word| text.contains(word))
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

    /// For a preview, which is asked for with limits of its own. They are
    /// held to these and not refused above them: the defaults of a preview
    /// are to work in every database, and a preview says that it was cut.
    pub(crate) fn within(self, rows: u64, bytes: u64) -> Limits {
        self.least(Limits { rows: Some(rows), bytes: Some(bytes) })
    }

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

/// The bytes of text or blob in a value.
fn content(value: ValueRef<'_>) -> u64 {
    match value {
        ValueRef::Text(bytes) | ValueRef::Blob(bytes) => {
            u64::try_from(bytes.len()).unwrap_or(u64::MAX)
        }
        ValueRef::Null | ValueRef::Integer(_) | ValueRef::Real(_) => 0,
    }
}

/// Copies `value`, which is that of column `at` of `row`, out of SQLite.
///
/// Always inlined: it runs once for each value `query` returns, and as a call
/// it made a result of many numbers about a tenth slower to read.
#[inline(always)]
fn copied(row: &Row<'_>, at: usize, value: ValueRef<'_>) -> Result<Cell, Fail> {
    Ok(match value {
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
    })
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
            returned.values(1, content(value))?;
            cells.push(copied(row, at, value)?);
        }
        out.push(cells);
    }
    drop(rows);
    // After the last step, for the same reason.
    let columns = stmt.column_names().map(str::to_owned).collect();
    Ok(Table { columns, rows: out })
}

/// The first rows of one statement, and the names of its columns.
pub(crate) struct Preview {
    pub(crate) columns: Vec<String>,
    /// `None` is a text or a blob that was cut.
    pub(crate) rows: Vec<Vec<Option<Cell>>>,
    /// Whether nothing the statement returned was left out or cut.
    pub(crate) finished: bool,
}

/// What is left of the limits of a preview. The rule is that of
/// `Snapshot.diff_preview`, which the library has for rows of its own.
struct Room {
    rows: u64,
    bytes: u64,
    /// Whether a row or a value found no room.
    cut: bool,
}

impl Room {
    /// Copies one more row, but for each text and blob that finds no room.
    /// Gives nothing, and looks at no value, where there is no room for the
    /// row without them.
    fn take(&mut self, row: &Row<'_>) -> Result<Option<Vec<Option<Cell>>>, Fail> {
        // The width is that of the row, as in `query`.
        let width = row.as_ref().column_count();
        let of_values = u64::try_from(width).unwrap_or(u64::MAX).saturating_mul(8);
        let (Some(rows), Some(mut bytes)) =
            (self.rows.checked_sub(1), self.bytes.checked_sub(of_values))
        else {
            self.cut = true;
            return Ok(None);
        };
        let mut cells = Vec::with_capacity(width);
        for at in 0..width {
            let value = row.get_ref(at)?;
            let Some(left) = bytes.checked_sub(content(value)) else {
                self.cut = true;
                cells.push(None);
                continue;
            };
            bytes = left;
            cells.push(Some(copied(row, at, value)?));
        }
        (self.rows, self.bytes) = (rows, bytes);
        Ok(Some(cells))
    }
}

/// Prepares, binds and steps one statement, and keeps the first of its rows,
/// as many as `limits` have room for.
///
/// One that SQLite says only reads is stopped at the row that is one too many,
/// and what it would do or fail at after that does not happen. That can be a
/// write: a `SELECT` that calls `optimize()` of FTS3 or FTS4, or that reads the
/// table `pragma_optimize`, is one that only reads to SQLite.
///
/// Any other is stepped to its end. SQLite makes all the changes of a
/// statement with `RETURNING` before it returns the first row, but the
/// statement can still fail after the last: outside a transaction its commit
/// comes then, which a deferred foreign key or the quota can refuse. A
/// statement that is reset before its end would fail there, where nobody reads
/// it.
pub(crate) fn preview(
    conn: &Connection,
    sql: Sql<'_>,
    params: &Params,
    limits: Limits,
) -> Result<Preview, Fail> {
    let mut stmt = conn.prepare_cached(sql.0)?;
    bind(&mut stmt, params)?;
    let mut rows = stmt.raw_query();
    let mut out = Vec::new();
    let mut room = Room {
        rows: limits.rows.unwrap_or(u64::MAX),
        bytes: limits.bytes.unwrap_or(u64::MAX),
        cut: false,
    };
    while let Some(row) = rows.next()? {
        // Every row of a statement has as many values, so after the first
        // that finds no room none does.
        if let Some(cells) = room.take(row)? {
            out.push(cells);
        } else if row.as_ref().readonly() {
            break;
        }
    }
    // This resets the statement, so one that was stopped holds no lock and is
    // not running when its connection is looked at.
    drop(rows);
    // After the first step, as in `query`.
    let columns = stmt.column_names().map(str::to_owned).collect();
    Ok(Preview { columns, rows: out, finished: !room.cut })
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
