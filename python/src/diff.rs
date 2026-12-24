//! What differs between two snapshots, as Python gets it.
//!
//! The library compares with the interpreter lock released and answers in
//! values of its own. They are copied into Python objects here, once the
//! lock is held again. The objects have the names and the fields of the
//! library's, and none of them changes: every list is a tuple.

use forklite::rusqlite::types::Value;
use pyo3::PyTypeInfo;
use pyo3::prelude::*;
use pyo3::types::{PyEllipsis, PyTuple};

use crate::fail::{Fail, back, through};
use crate::sql::{Limits, Returned};
use crate::values::{into_tuple, to_python};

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

/// How many rows of one table differ, in a `DiffSummary`. The three counts
/// are there when the table was compared, and are `None` when it was not.
///
/// In a damaged database a count is that of the rows of the table. A diff can
/// read a new table by an index, and an index that lacks a row gives it a list
/// of another length.
#[pyclass(module = "forklite", frozen)]
pub(crate) struct TableSummary {
    /// The name of the table.
    #[pyo3(get)]
    name: String,
    /// How many keys the first snapshot has and the second does not.
    #[pyo3(get)]
    deleted: Option<u64>,
    /// How many rows have a key the first snapshot does not have.
    #[pyo3(get)]
    inserted: Option<u64>,
    /// How many rows have a key both have, and other values.
    #[pyo3(get)]
    updated: Option<u64>,
    /// Why the table was not compared, as a word, or `None` when it was:
    /// `virtual`, `shadow`, `unknown`, `replaced`, `removed`, `no_key` or
    /// `refused`.
    #[pyo3(get)]
    not_compared: Option<String>,
}

#[pymethods]
impl TableSummary {
    fn __repr__(&self) -> String {
        let said = match (self.deleted, self.inserted, self.updated) {
            (Some(deleted), Some(inserted), Some(updated)) => {
                format!("{deleted} deleted, {inserted} inserted, {updated} updated")
            }
            _ => format!("not compared, {}", self.not_compared.as_deref().unwrap_or("unknown")),
        };
        format!("<forklite.TableSummary, table {:?}: {said}>", self.name)
    }
}

/// How much differs between two snapshots, from `Snapshot.diff_summary`.
#[pyclass(module = "forklite", frozen)]
pub(crate) struct DiffSummary {
    /// Whether the two are one image, byte for byte. Nothing was counted
    /// then, and `tables` is empty.
    #[pyo3(get)]
    same_image: bool,
    /// How many rows of `sqlite_schema` the first has and the second does
    /// not.
    #[pyo3(get)]
    schema_removed: u64,
    /// How many the second has and the first does not.
    #[pyo3(get)]
    schema_added: u64,
    /// Every table of either snapshot, by name: those that were compared,
    /// also when no row differs, and those that were not, with the reason.
    #[pyo3(get)]
    tables: Py<PyTuple>,
    /// True when the two snapshots are known to hold the same schema and the
    /// same rows. A table that was not compared makes it false.
    #[pyo3(get)]
    is_empty: bool,
    /// How many tables were not compared, for `repr`.
    not_compared: usize,
}

impl DiffSummary {
    /// The answer of the library, copied into Python objects.
    pub(crate) fn new(py: Python<'_>, summary: forklite::DiffSummary) -> PyResult<Self> {
        let is_empty = summary.is_empty();
        let not_compared =
            summary.tables.iter().filter(|table| table.not_compared.is_some()).count();
        let tables = summary
            .tables
            .into_iter()
            .map(|table| {
                Py::new(
                    py,
                    TableSummary {
                        name: table.name,
                        deleted: table.deleted,
                        inserted: table.inserted,
                        updated: table.updated,
                        not_compared: table.not_compared.map(|why| why.to_string()),
                    },
                )
            })
            .collect::<PyResult<Vec<_>>>()?;
        Ok(DiffSummary {
            same_image: summary.same_image,
            schema_removed: summary.schema_removed,
            schema_added: summary.schema_added,
            tables: tuple_of(py, tables)?,
            is_empty,
            not_compared,
        })
    }
}

#[pymethods]
impl DiffSummary {
    fn __repr__(&self, py: Python<'_>) -> String {
        if self.is_empty {
            return "<forklite.DiffSummary, empty>".to_owned();
        }
        format!(
            "<forklite.DiffSummary, schema rows removed: {}, added: {}, tables: {}, not compared: {}>",
            self.schema_removed,
            self.schema_added,
            self.tables.bind(py).len(),
            self.not_compared
        )
    }
}

/// The values of a row of a preview, as the library has them.
type Cells = Vec<Option<Value>>;

/// The same as a tuple, with `...` for each that was cut.
fn cells(py: Python<'_>, values: Cells) -> PyResult<Bound<'_, PyTuple>> {
    let cells = values
        .into_iter()
        .map(|value| match value {
            Some(value) => to_python(py, value.into()),
            None => Ok(PyEllipsis::get(py).to_owned().into_any()),
        })
        .collect::<PyResult<Vec<_>>>()?;
    PyTuple::new(py, cells)
}

/// The first rows of one table that differ, in a `DiffPreview`. A row is a
/// tuple of values and not a `DiffRow`, because a value can be missing: `...`
/// stands where a text or a blob was cut, and `None` is NULL.
#[pyclass(module = "forklite", frozen)]
pub(crate) struct TablePreview {
    /// The name of the table.
    #[pyo3(get)]
    name: String,
    /// As `TableDiff.key`. Empty when no row is given.
    #[pyo3(get)]
    key: Py<PyTuple>,
    /// As `TableDiff.columns`. Empty when no row is given.
    #[pyo3(get)]
    columns: Py<PyTuple>,
    /// The keys of rows only the first snapshot has, each a tuple.
    #[pyo3(get)]
    deleted: Py<PyTuple>,
    /// Rows whose keys only the second snapshot has, each a tuple of two:
    /// the values of the key, and those of the columns.
    #[pyo3(get)]
    inserted: Py<PyTuple>,
    /// Rows whose keys both have and whose values differ, as the second has
    /// them, each a tuple of the same two.
    #[pyo3(get)]
    updated: Py<PyTuple>,
    /// Whether the table was compared to its end and nothing of it was cut.
    /// False when a limit was reached, also when nothing was left to find,
    /// because nobody looked.
    #[pyo3(get)]
    finished: bool,
    /// Why the table was not compared, as a word, or `None`: those of a
    /// `TableSummary`.
    #[pyo3(get)]
    not_compared: Option<String>,
}

impl TablePreview {
    fn new(py: Python<'_>, table: forklite::TablePreview) -> PyResult<Py<Self>> {
        let rows = |rows: Vec<(Cells, Cells)>| {
            let rows = rows
                .into_iter()
                .map(|(key, values)| Ok((cells(py, key)?, cells(py, values)?)))
                .collect::<PyResult<Vec<_>>>()?;
            Ok::<_, PyErr>(PyTuple::new(py, rows)?.unbind())
        };
        Py::new(
            py,
            TablePreview {
                name: table.name,
                key: PyTuple::new(py, table.key)?.unbind(),
                columns: PyTuple::new(py, table.columns)?.unbind(),
                deleted: tuple_of_cells(py, table.deleted)?,
                inserted: rows(table.inserted)?,
                updated: rows(table.updated)?,
                finished: table.finished,
                not_compared: table.not_compared.map(|why| why.to_string()),
            },
        )
    }
}

fn tuple_of_cells(py: Python<'_>, rows: Vec<Cells>) -> PyResult<Py<PyTuple>> {
    let rows = rows.into_iter().map(|row| cells(py, row)).collect::<PyResult<Vec<_>>>()?;
    Ok(PyTuple::new(py, rows)?.unbind())
}

/// What a preview says of its end, for `repr`.
fn ended(finished: bool) -> &'static str {
    if finished { "finished" } else { "not finished" }
}

#[pymethods]
impl TablePreview {
    fn __repr__(&self, py: Python<'_>) -> String {
        let said = match &self.not_compared {
            Some(why) => format!("not compared, {why}"),
            None => format!(
                "{} deleted, {} inserted, {} updated, {}",
                self.deleted.bind(py).len(),
                self.inserted.bind(py).len(),
                self.updated.bind(py).len(),
                ended(self.finished)
            ),
        };
        format!("<forklite.TablePreview, table {:?}: {said}>", self.name)
    }
}

/// The first rows that differ between two snapshots, from
/// `Snapshot.diff_preview`. It is there to be looked at, and is not a patch,
/// also when it is finished.
#[pyclass(module = "forklite", frozen)]
pub(crate) struct DiffPreview {
    /// Whether the two are one image, byte for byte. `tables` is empty then,
    /// and the preview is finished.
    #[pyo3(get)]
    same_image: bool,
    /// Rows of `sqlite_schema` only the first snapshot has, each a tuple of
    /// the type, the name, the table and the statement.
    #[pyo3(get)]
    schema_removed: Py<PyTuple>,
    /// Rows of `sqlite_schema` only the second snapshot has.
    #[pyo3(get)]
    schema_added: Py<PyTuple>,
    /// Every table of either snapshot, by name: also those with no row that
    /// differs, those that were not compared, and those no room was left for.
    #[pyo3(get)]
    tables: Py<PyTuple>,
    /// Whether every table is finished and the rows of the schema are all
    /// here. A table that was not compared is not finished.
    #[pyo3(get)]
    finished: bool,
    /// True when the preview is finished and has no row, which alone says
    /// that nothing differs, as a diff compares.
    #[pyo3(get)]
    is_empty: bool,
}

impl DiffPreview {
    /// The answer of the library, copied into Python objects.
    pub(crate) fn new(py: Python<'_>, preview: forklite::DiffPreview) -> PyResult<Self> {
        let is_empty = preview.is_empty();
        let tables = preview
            .tables
            .into_iter()
            .map(|table| TablePreview::new(py, table))
            .collect::<PyResult<Vec<_>>>()?;
        Ok(DiffPreview {
            same_image: preview.same_image,
            schema_removed: tuple_of_cells(py, preview.schema_removed)?,
            schema_added: tuple_of_cells(py, preview.schema_added)?,
            tables: tuple_of(py, tables)?,
            finished: preview.finished,
            is_empty,
        })
    }
}

#[pymethods]
impl DiffPreview {
    fn __repr__(&self, py: Python<'_>) -> String {
        if self.is_empty {
            return "<forklite.DiffPreview, empty>".to_owned();
        }
        format!(
            "<forklite.DiffPreview, schema rows removed: {}, added: {}, tables: {}, {}>",
            self.schema_removed.bind(py).len(),
            self.schema_added.bind(py).len(),
            self.tables.bind(py).len(),
            ended(self.finished)
        )
    }
}

/// Whether `Snapshot.diff` compares one table, in a `DiffCoverage`.
#[pyclass(module = "forklite", frozen)]
pub(crate) struct TableCoverage {
    /// The name of the table.
    #[pyo3(get)]
    name: String,
    /// What the table is, as a word, in the second snapshot when that has
    /// it: `application`, `sqlite`, `virtual`, `shadow` or `unknown`.
    #[pyo3(get)]
    table_class: String,
    /// The virtual table a shadow table belongs to, where one alone fits
    /// the beginning of its name.
    #[pyo3(get)]
    virtual_table: Option<String>,
    /// Whether both snapshots have the table, and not under one statement.
    #[pyo3(get)]
    statement_changed: bool,
    /// Why it is not counted as compared, as a word, or `None` when it is:
    /// `virtual`, `unknown`, `replaced`, `removed`, `no_key` or `refused`.
    /// The coverage does not vouch for what `Snapshot.diff` does with an
    /// `unknown` table: SQLite does not say what it is, or the schema does
    /// not agree with SQLite.
    #[pyo3(get)]
    not_compared: Option<String>,
}

#[pymethods]
impl TableCoverage {
    fn __repr__(&self) -> String {
        let said = self
            .not_compared
            .as_ref()
            .map_or_else(|| "compared".to_owned(), |why| format!("not compared, {why}"));
        format!("<forklite.TableCoverage, {} table {:?}: {said}>", self.table_class, self.name)
    }
}

/// What `Snapshot.diff` looks at in two snapshots and what it does not, from
/// `Snapshot.diff_coverage`.
// `same_on_connect` of the library is left out: this package gives no
// database a hook, so it is always true. The README says so.
#[pyclass(module = "forklite", frozen)]
pub(crate) struct DiffCoverage {
    /// Whether the two are one image, byte for byte. Nothing in it is left
    /// uncompared then, and the two lists are empty.
    #[pyo3(get)]
    same_image: bool,
    /// Every table of either snapshot, by name. Empty with `same_image`,
    /// which is full coverage and not "nothing compared".
    #[pyo3(get)]
    tables: Py<PyTuple>,
    /// What no diff looks at, whatever the tables are, in words for people.
    #[pyo3(get)]
    outside: Py<PyTuple>,
}

impl DiffCoverage {
    /// The answer of the library, copied into Python objects.
    pub(crate) fn new(py: Python<'_>, coverage: forklite::DiffCoverage) -> PyResult<Self> {
        let tables = coverage
            .tables
            .into_iter()
            .map(|table| {
                Py::new(
                    py,
                    TableCoverage {
                        name: table.name,
                        table_class: table.class.to_string(),
                        virtual_table: table.virtual_table,
                        statement_changed: table.statement_changed,
                        not_compared: table.not_compared.map(|why| why.to_string()),
                    },
                )
            })
            .collect::<PyResult<Vec<_>>>()?;
        Ok(DiffCoverage {
            same_image: coverage.same_image,
            tables: tuple_of(py, tables)?,
            outside: PyTuple::new(py, coverage.outside)?.unbind(),
        })
    }
}

#[pymethods]
impl DiffCoverage {
    fn __repr__(&self, py: Python<'_>) -> String {
        if self.same_image {
            return "<forklite.DiffCoverage, one image>".to_owned();
        }
        format!("<forklite.DiffCoverage, tables: {}>", self.tables.bind(py).len())
    }
}
