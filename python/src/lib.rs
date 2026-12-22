//! Python bindings for forklite.

// `unsafe` is written nowhere in this crate: what needs it is in the
// library, in its `ffi` module.
#![deny(unsafe_code)]
// The levels of the library, for its reasons.
#![deny(
    // It raises a Python exception; it does not stop the interpreter.
    clippy::unwrap_used,
    clippy::expect_used,
    clippy::panic,
    clippy::todo,
    clippy::unimplemented,
    // It writes to no stream.
    clippy::dbg_macro,
    clippy::print_stdout,
    clippy::print_stderr,
    // A value that must be used is not dropped with `let _`.
    clippy::let_underscore_must_use,
    // No overflow and no silent truncation.
    clippy::arithmetic_side_effects,
    clippy::cast_possible_truncation,
    clippy::cast_possible_wrap,
    clippy::cast_sign_loss
)]

use forklite::rusqlite;
use pyo3::prelude::*;

/// The version of the SQLite compiled into this package.
#[pyfunction]
fn sqlite_version() -> &'static str {
    rusqlite::version()
}

#[pymodule]
fn _forklite(m: &Bound<'_, PyModule>) -> PyResult<()> {
    m.add_function(wrap_pyfunction!(sqlite_version, m)?)?;
    m.add("__version__", env!("CARGO_PKG_VERSION"))?;
    Ok(())
}
