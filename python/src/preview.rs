//! The first rows of a statement, as Python gets them.

use pyo3::prelude::*;
use pyo3::types::PyTuple;

use crate::diff::ended;
use crate::sql::Preview;
use crate::values::tuple_of_cells;

/// The first rows of a statement, from `query_preview` of a `Snapshot` or a
/// `Transaction`. A value can be missing: `...` stands where a text or a blob
/// was cut, and `None` is NULL.
#[pyclass(module = "forklite", frozen)]
pub(crate) struct QueryPreview {
    /// The names of the columns. Empty for a statement that returns no rows
    /// by its nature, such as a `DELETE` without `RETURNING`.
    #[pyo3(get)]
    columns: Py<PyTuple>,
    /// The first rows, in the order the statement returned them, each a tuple
    /// of values.
    #[pyo3(get)]
    rows: Py<PyTuple>,
    /// Whether these are all the rows, with all their values. False when a
    /// row was left out or a value was cut.
    #[pyo3(get)]
    finished: bool,
}

impl QueryPreview {
    /// What the statement returned, copied into Python objects.
    pub(crate) fn new(py: Python<'_>, preview: Preview) -> PyResult<Self> {
        Ok(QueryPreview {
            columns: PyTuple::new(py, preview.columns)?.unbind(),
            rows: tuple_of_cells(py, preview.rows)?,
            finished: preview.finished,
        })
    }
}

#[pymethods]
impl QueryPreview {
    fn __repr__(&self, py: Python<'_>) -> String {
        format!(
            "<forklite.QueryPreview, rows: {}, columns: {}, {}>",
            self.rows.bind(py).len(),
            self.columns.bind(py).len(),
            ended(self.finished)
        )
    }
}
