//! Values in and out.
//!
//! Parameters are copied out of Python before the interpreter lock is
//! released, and rows are copied out of SQLite before it is taken again, so
//! no Python object is touched while it is released.

use forklite::rusqlite::types::Value;
use pyo3::exceptions::PyTypeError;
use pyo3::prelude::*;
use pyo3::sync::PyOnceLock;
use pyo3::types::{
    PyBool, PyByteArray, PyBytes, PyDict, PyEllipsis, PyFloat, PyInt, PyList, PyString, PyTuple,
    PyType,
};

/// The parameters of one statement.
pub(crate) enum Params {
    Positional(Vec<Value>),
    Named(Vec<(String, Value)>),
}

/// One Python value as SQLite stores it: `None`, `int`, `float`, `str` and
/// the three kinds of bytes, as the standard `sqlite3` module binds them.
fn to_value(item: &Bound<'_, PyAny>) -> PyResult<Value> {
    if item.is_none() {
        Ok(Value::Null)
    } else if let Ok(flag) = item.cast::<PyBool>() {
        Ok(Value::Integer(i64::from(flag.is_true())))
    } else if item.is_instance_of::<PyInt>() {
        // Raises `OverflowError` past 64 bits, as the standard module does.
        Ok(Value::Integer(item.extract::<i64>()?))
    } else if item.is_instance_of::<PyFloat>() {
        Ok(Value::Real(item.extract::<f64>()?))
    } else if item.is_instance_of::<PyString>() {
        // Raises `UnicodeEncodeError` for a lone surrogate, as it does too.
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

/// Whether `params` is a `collections.abc.Mapping`: a subclass of it, or a
/// class registered with it, as `types.MappingProxyType` is.
fn is_mapping(params: &Bound<'_, PyAny>) -> PyResult<bool> {
    static MAPPING: PyOnceLock<Py<PyType>> = PyOnceLock::new();
    params.is_instance(MAPPING.import(params.py(), "collections.abc", "Mapping")?)
}

/// The parameters of a statement: nothing, a mapping for named ones, or any
/// other iterable for positional ones.
pub(crate) fn to_params(params: Option<&Bound<'_, PyAny>>) -> PyResult<Params> {
    let Some(params) = params.filter(|params| !params.is_none()) else {
        return Ok(Params::Positional(Vec::new()));
    };
    if let Ok(named) = params.cast::<PyDict>() {
        let mut out = Vec::with_capacity(named.len());
        for (name, value) in named.iter() {
            out.push((name.extract::<String>()?, to_value(&value)?));
        }
        return Ok(Params::Named(out));
    }
    // A string is a sequence of its characters, which is never what was
    // meant.
    if params.is_instance_of::<PyString>() || params.is_instance_of::<PyBytes>() {
        return Err(PyTypeError::new_err(
            "parameters must be a sequence or a dict, not a string; write (value,) for one value",
        ));
    }
    // A mapping that is not a dict binds by name as a dict does. Iterating
    // it would bind its keys in the place of its values, for any statement
    // that happens to take as many parameters as it has keys. It is copied
    // whole, through the two methods every mapping has, as nothing of
    // Python is in reach once the statement is prepared and its names are
    // known. A tuple and a list, which nearly every call passes, are not
    // asked what they are.
    let plain = params.is_exact_instance_of::<PyTuple>() || params.is_exact_instance_of::<PyList>();
    if !plain && is_mapping(params)? {
        let mut out = Vec::new();
        for name in params.try_iter()? {
            let name = name?;
            let value = params.get_item(&name)?;
            out.push((name.extract::<String>()?, to_value(&value)?));
        }
        return Ok(Params::Named(out));
    }
    let mut out = Vec::new();
    for item in params.try_iter()? {
        out.push(to_value(&item?)?);
    }
    Ok(Params::Positional(out))
}

/// The parameters of each run of one statement.
pub(crate) fn to_many(seq: &Bound<'_, PyAny>) -> PyResult<Vec<Params>> {
    let mut out = Vec::new();
    for params in seq.try_iter()? {
        out.push(to_params(Some(&params?))?);
    }
    Ok(out)
}

/// One value of a row, copied out of SQLite.
pub(crate) enum Cell {
    Null,
    Integer(i64),
    Real(f64),
    Text(String),
    Blob(Vec<u8>),
}

/// The rows of one statement, and the names of their columns.
pub(crate) struct Table {
    pub(crate) columns: Vec<String>,
    pub(crate) rows: Vec<Vec<Cell>>,
}

pub(crate) fn to_python(py: Python<'_>, cell: Cell) -> PyResult<Bound<'_, PyAny>> {
    Ok(match cell {
        Cell::Null => py.None().into_bound(py),
        Cell::Integer(n) => n.into_pyobject(py)?.into_any(),
        Cell::Real(x) => x.into_pyobject(py)?.into_any(),
        Cell::Text(s) => PyString::new(py, &s).into_any(),
        Cell::Blob(b) => PyBytes::new(py, &b).into_any(),
    })
}

/// A value the library answered with, which it copied out of SQLite itself.
impl From<Value> for Cell {
    fn from(value: Value) -> Self {
        match value {
            Value::Null => Cell::Null,
            Value::Integer(n) => Cell::Integer(n),
            Value::Real(x) => Cell::Real(x),
            Value::Text(s) => Cell::Text(s),
            Value::Blob(b) => Cell::Blob(b),
        }
    }
}

/// Values as a tuple, each as a row of a query gives it.
pub(crate) fn into_tuple(py: Python<'_>, values: Vec<Value>) -> PyResult<Bound<'_, PyTuple>> {
    let cells = values
        .into_iter()
        .map(|value| to_python(py, value.into()))
        .collect::<PyResult<Vec<_>>>()?;
    PyTuple::new(py, cells)
}

/// The values of a row of a preview as a tuple, with `...` for each that was
/// cut, which is `None` here.
pub(crate) fn cells<T: Into<Cell>>(
    py: Python<'_>,
    values: Vec<Option<T>>,
) -> PyResult<Bound<'_, PyTuple>> {
    let cells = values
        .into_iter()
        .map(|value| match value {
            Some(value) => to_python(py, value.into()),
            None => Ok(PyEllipsis::get(py).to_owned().into_any()),
        })
        .collect::<PyResult<Vec<_>>>()?;
    PyTuple::new(py, cells)
}

/// Each row of a preview as [`cells`] gives it, in a tuple.
pub(crate) fn tuple_of_cells<T: Into<Cell>>(
    py: Python<'_>,
    rows: Vec<Vec<Option<T>>>,
) -> PyResult<Py<PyTuple>> {
    let rows = rows.into_iter().map(|row| cells(py, row)).collect::<PyResult<Vec<_>>>()?;
    Ok(PyTuple::new(py, rows)?.unbind())
}

impl Table {
    /// Each row as a tuple.
    pub(crate) fn into_tuples(self, py: Python<'_>) -> PyResult<Bound<'_, PyList>> {
        let out = PyList::empty(py);
        for row in self.rows {
            let cells =
                row.into_iter().map(|cell| to_python(py, cell)).collect::<PyResult<Vec<_>>>()?;
            out.append(PyTuple::new(py, cells)?)?;
        }
        Ok(out)
    }

    /// Each row as a dict keyed by the name of the column. Of two columns
    /// with one name the later one is kept.
    pub(crate) fn into_dicts(self, py: Python<'_>) -> PyResult<Bound<'_, PyList>> {
        let names: Vec<_> = self.columns.iter().map(|name| PyString::new(py, name)).collect();
        let out = PyList::empty(py);
        for row in self.rows {
            let dict = PyDict::new(py);
            for (name, cell) in names.iter().zip(row) {
                dict.set_item(name, to_python(py, cell)?)?;
            }
            out.append(dict)?;
        }
        Ok(out)
    }
}
