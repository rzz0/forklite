//! Which version a snapshot is, without the snapshot.

use forklite::page_table::VersionMark;
use pyo3::prelude::*;

/// What tells the version of a snapshot from every other, and does not keep
/// it. It belongs to `forklite.env` and is no part of the API.
///
/// Two are equal, and have one hash, exactly where `Snapshot.same_as` is true
/// of the snapshots they were made of, also when those are gone. The object
/// that is a snapshot in Python cannot say it: one version has many, and the
/// `id()` of one that is gone is soon that of another. A mark keeps no page and
/// no node, only the memory the root node was in: less than 300 bytes.
#[pyclass(module = "forklite", name = "_Mark", frozen, eq, hash)]
#[derive(PartialEq, Eq, Hash)]
pub(crate) struct Mark(pub(crate) VersionMark);
