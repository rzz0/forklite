//! Running SQL on a connection. No Python object is in reach here, so all
//! of it runs with the interpreter lock released.

use forklite::rusqlite::types::ValueRef;
use forklite::rusqlite::{Connection, Statement};

use crate::fail::Fail;
use crate::values::{Cell, Params, Table};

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
pub(crate) fn query(conn: &Connection, sql: &str, params: &Params) -> Result<Table, Fail> {
    let mut stmt = conn.prepare_cached(sql)?;
    bind(&mut stmt, params)?;
    let mut rows = stmt.raw_query();
    let mut out = Vec::new();
    while let Some(row) = rows.next()? {
        // The width is read from the row and not from the statement before
        // it ran. A cached statement compiled before a change of the schema
        // is compiled again by SQLite on its first step, and only then does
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
pub(crate) fn execute_many(conn: &Connection, sql: &str, many: &[Params]) -> Result<u64, Fail> {
    let mut stmt = conn.prepare_cached(sql)?;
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
pub(crate) fn execute(conn: &Connection, sql: &str, params: &Params) -> Result<u64, Fail> {
    execute_many(conn, sql, std::slice::from_ref(params))
}

/// Runs statements separated by semicolons. None of them takes parameters.
pub(crate) fn script(conn: &Connection, sql: &str) -> Result<(), Fail> {
    Ok(conn.execute_batch(sql)?)
}
