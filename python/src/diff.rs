//! What differs between two snapshots, as Python gets it.
//!
//! The library compares with the interpreter lock released and answers in
//! values of its own. They are copied into Python objects here, once the
//! lock is held again. The objects have the names and the fields of the
//! library's, and none of them changes: every list is a tuple.

use pyo3::PyTypeInfo;
use pyo3::prelude::*;
use pyo3::types::PyTuple;

use crate::fail::{Fail, back, through};
use crate::sql::{Limits, Returned};
use crate::values::into_tuple;

/// Compares two snapshots, and holds the answer to `limits` as the library
/// builds it: a row that is one too many ends the comparison before it is
/// copied out of SQLite, and nothing of the answer is returned. No Python
/// object is touched, so the caller releases the interpreter lock.
pub(crate) fn compare(
    first: &forklite::Snapshot,
    second: &forklite::Snapshot,
    limits: Limits,
) -> Result<forklite::Diff, Fail> {
    let mut returned = Returned::by_a_diff(limits);
    let mut slot = None;
    let result = first.diff_counting(second, |values, content| {
        through(|| returned.whole_row(values, content), &mut slot)
    });
    back(result, slot)
}

/// A tuple of objects of one class of this module.
fn tuple_of<T: PyTypeInfo>(py: Python<'_>, items: Vec<Py<T>>) -> PyResult<Py<PyTuple>> {
    Ok(PyTuple::new(py, items)?.unbind())
}

/// A row of `sqlite_schema`, without its root page: a table, an index, a
/// view or a trigger.
#[pyclass(module = "forklite", frozen)]
pub(crate) struct SchemaRow {
    /// `table`, `index`, `view` or `trigger`.
    #[pyo3(get)]
    kind: String,
    /// The name of the object.
    #[pyo3(get)]
    name: String,
    /// The table the object belongs to. For a table or a view, its own
    /// name.
    #[pyo3(get)]
    table: String,
    /// The statement that made the object, as SQLite keeps it. `None` for
    /// an index SQLite made on its own for a `UNIQUE` or a `PRIMARY KEY`.
    #[pyo3(get)]
    sql: Option<String>,
}

impl SchemaRow {
    fn new(py: Python<'_>, row: forklite::SchemaRow) -> PyResult<Py<Self>> {
        Py::new(py, SchemaRow { kind: row.kind, name: row.name, table: row.table, sql: row.sql })
    }
}

#[pymethods]
impl SchemaRow {
    fn __repr__(&self) -> String {
        if self.name == self.table {
            format!("<forklite.SchemaRow, {} {:?}>", self.kind, self.name)
        } else {
            format!("<forklite.SchemaRow, {} {:?} on {:?}>", self.kind, self.name, self.table)
        }
    }
}

/// A row of a table in a `TableDiff`.
#[pyclass(module = "forklite", frozen)]
pub(crate) struct DiffRow {
    /// The values of `TableDiff.key`, in its order.
    #[pyo3(get)]
    key: Py<PyTuple>,
    /// The values of `TableDiff.columns`, in its order, in the second
    /// snapshot.
    #[pyo3(get)]
    values: Py<PyTuple>,
}

impl DiffRow {
    fn new(py: Python<'_>, row: forklite::DiffRow) -> PyResult<Py<Self>> {
        let key = into_tuple(py, row.key)?.unbind();
        let values = into_tuple(py, row.values)?.unbind();
        Py::new(py, DiffRow { key, values })
    }
}

#[pymethods]
impl DiffRow {
    fn __repr__(&self, py: Python<'_>) -> PyResult<String> {
        let (key, values) = (self.key.bind(py).repr()?, self.values.bind(py).repr()?);
        Ok(format!("<forklite.DiffRow, key {key}, values {values}>"))
    }
}

/// The rows of one table that differ between two snapshots.
#[pyclass(module = "forklite", frozen)]
pub(crate) struct TableDiff {
    /// The name of the table.
    #[pyo3(get)]
    name: String,
    /// What tells one row of the table from another, as it is written in
    /// SQL: the columns of the primary key for a table `WITHOUT ROWID`, and
    /// for any other table one name of its rowid that no column of the
    /// table has taken, which is `rowid` unless a column is called that.
    ///
    /// Two rows of a table `WITHOUT ROWID` are one row when their keys are
    /// equal under the collations of the primary key, which are not always
    /// those of its columns. A statement that looks a row up by the values
    /// given here has to compare as the key does.
    #[pyo3(get)]
    key: Py<PyTuple>,
    /// The columns of the table in the second snapshot, in their order.
    /// Generated columns are left out.
    #[pyo3(get)]
    columns: Py<PyTuple>,
    /// The keys the first snapshot has and the second does not, in order,
    /// each a tuple of the values of `key`.
    #[pyo3(get)]
    deleted: Py<PyTuple>,
    /// The rows whose keys the second snapshot has and the first does not,
    /// in the order of their keys.
    #[pyo3(get)]
    inserted: Py<PyTuple>,
    /// The rows whose keys both have and whose values differ, as the second
    /// snapshot has them, in the order of their keys.
    #[pyo3(get)]
    updated: Py<PyTuple>,
}

impl TableDiff {
    fn new(py: Python<'_>, table: forklite::TableDiff) -> PyResult<Py<Self>> {
        let rows = |rows: Vec<forklite::DiffRow>| {
            let rows =
                rows.into_iter().map(|row| DiffRow::new(py, row)).collect::<PyResult<Vec<_>>>()?;
            tuple_of(py, rows)
        };
        let deleted = table
            .deleted
            .into_iter()
            .map(|key| into_tuple(py, key))
            .collect::<PyResult<Vec<_>>>()?;
        Py::new(
            py,
            TableDiff {
                name: table.name,
                key: PyTuple::new(py, table.key)?.unbind(),
                columns: PyTuple::new(py, table.columns)?.unbind(),
                deleted: PyTuple::new(py, deleted)?.unbind(),
                inserted: rows(table.inserted)?,
                updated: rows(table.updated)?,
            },
        )
    }
}

#[pymethods]
impl TableDiff {
    fn __repr__(&self, py: Python<'_>) -> String {
        format!(
            "<forklite.TableDiff, table {:?}: {} deleted, {} inserted, {} updated>",
            self.name,
            self.deleted.bind(py).len(),
            self.inserted.bind(py).len(),
            self.updated.bind(py).len()
        )
    }
}

/// What differs between two snapshots, from `Snapshot.diff`.
#[pyclass(module = "forklite", frozen)]
pub(crate) struct Diff {
    /// The rows of `sqlite_schema` that the first snapshot has and the
    /// second does not, by type and name. An object whose statement changed
    /// is here as it was and in `schema_added` as it is.
    #[pyo3(get)]
    schema_removed: Py<PyTuple>,
    /// The rows of `sqlite_schema` that the second snapshot has and the
    /// first does not.
    #[pyo3(get)]
    schema_added: Py<PyTuple>,
    /// The tables with a row that differs, by name. Tables with none are
    /// left out.
    #[pyo3(get)]
    tables: Py<PyTuple>,
    /// True when the two snapshots hold the same schema and the same rows.
    #[pyo3(get)]
    is_empty: bool,
}

impl Diff {
    /// The answer of the library, copied into Python objects.
    pub(crate) fn new(py: Python<'_>, diff: forklite::Diff) -> PyResult<Self> {
        let schema = |rows: Vec<forklite::SchemaRow>| {
            let rows = rows
                .into_iter()
                .map(|row| SchemaRow::new(py, row))
                .collect::<PyResult<Vec<_>>>()?;
            tuple_of(py, rows)
        };
        let is_empty = diff.is_empty();
        let tables = diff
            .tables
            .into_iter()
            .map(|table| TableDiff::new(py, table))
            .collect::<PyResult<Vec<_>>>()?;
        Ok(Diff {
            schema_removed: schema(diff.schema_removed)?,
            schema_added: schema(diff.schema_added)?,
            tables: tuple_of(py, tables)?,
            is_empty,
        })
    }
}

#[pymethods]
impl Diff {
    fn __repr__(&self, py: Python<'_>) -> String {
        if self.is_empty {
            return "<forklite.Diff, empty>".to_owned();
        }
        format!(
            "<forklite.Diff, schema rows removed: {}, added: {}, tables with rows that differ: {}>",
            self.schema_removed.bind(py).len(),
            self.schema_added.bind(py).len(),
            self.tables.bind(py).len()
        )
    }
}
