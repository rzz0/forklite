//! A branch of a snapshot for a connection of the module `sqlite3`.

use pyo3::prelude::*;

use crate::fail::Fail;
use crate::{Home, Snapshot};

/// What `forklite._stdlib` makes its `StdlibFork` of. It belongs to that
/// module and is no part of the API.
#[pyclass(module = "forklite", name = "_HostFork", frozen)]
pub(crate) struct HostFork {
    fork: forklite::HostFork,
    home: Home,
}

impl HostFork {
    pub(crate) fn new(fork: forklite::HostFork, home: Home) -> Self {
        HostFork { fork, home }
    }
}

#[pymethods]
impl HostFork {
    /// The name of the VFS in the SQLite of the module `sqlite3`, once the
    /// library was loaded there as an extension.
    #[staticmethod]
    fn vfs_name() -> String {
        forklite::HostFork::vfs_name()
    }

    /// A name that opens the database once, or `None` while it is open.
    fn publish(&self) -> Option<String> {
        self.fork.publish()
    }

    /// Takes the name back, if nothing opened it.
    fn unpublish(&self) {
        self.fork.unpublish();
    }

    /// Whether a connection has the database open.
    fn is_open(&self) -> bool {
        self.fork.is_open()
    }

    /// What was committed, as a snapshot.
    fn snapshot(&self, py: Python<'_>) -> PyResult<Snapshot> {
        let fork = &self.fork;
        let snapshot = py.detach(|| fork.snapshot()).map_err(Fail::Lib)?;
        Ok(Snapshot { snapshot, home: self.home.clone() })
    }
}
