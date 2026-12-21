# Changelog

Versions follow [semantic versioning](https://semver.org). Before 1.0, a
minor version may break the API. `rusqlite` types appear in the API, so
moving to a new major version of `rusqlite` counts as a breaking change.

## Unreleased

- The page cache of a reused connection is purged with
  `SQLITE_FCNTL_RESET_CACHE`, which SQLite documents, in place of a forged
  read of the file's change counter, which relied on how the pager is
  written. Both pass the same tests at the same speed. A failure of the call
  is returned as an error and the connection is closed.
- **Breaking:** `Error` has a new variant, `UnsupportedSqlite`. Creating a
  database fails with it when the SQLite linked into the process is not a
  version this release was tested with (every patch release of 3.55). The
  bundled SQLite is always one of them; a system SQLite or a later
  `libsqlite3-sys` may not be.
- `Stats` has three new fields, `pool_opened`, `pool_reused` and
  `pool_discarded`: how often a pooled call opened a connection, was served
  by an idle one, or left one unfit for reuse.
- Python bindings in `python/`, not released: `Database`, `Snapshot`,
  `Transaction` and `Fork`, built with PyO3 as one wheel per platform for
  Python 3.11 and later, with SQLite compiled in. Their tests compare every
  snapshot and every value with the standard `sqlite3` module.
- `Snapshot::begin` and `OpenTransaction`, hidden from the documentation and
  not part of the stable API: a transaction on a pooled connection that is
  handed out instead of taking a closure. The Python bindings need it.
- Tests: every cell of the variant matrix is compared with its record on each
  run, and the long differential run takes its seeds from
  `FORKLITE_FIRST_SEED`.
- CI: a nightly long differential run with new seeds, weekly runs against
  the newest `libsqlite3-sys` and SQLite trunk, and a workflow that builds
  the Python wheels and tests each one installed.

## 0.1.1

The library is the same as in 0.1.0. This version brings the new examples
and the README that describes them to crates.io and docs.rs.

- Examples `candidates` (candidate migrations tried on branches of one
  database) and `fixtures` (tests that commit, from one preloaded
  database). Both carry tests that `cargo test` runs.
- Benchmark: a `replay` engine that keeps decisions instead of states and
  rebuilds a state by rolling back and repeating writes, measured against
  forklite on the same searches, and a `verify` command that reads the
  states of an engine back during a search. No change to the library.

## 0.1.0

First release. A research prototype: everything lives in memory.

- `Db`, `Snapshot` and `Fork`: copy-on-write versions of an in-memory SQLite
  database. `Snapshot::fork` opens a writable branch without copying data,
  `Snapshot::apply` runs a closure on a branch and returns the new snapshot,
  `Snapshot::read` queries a snapshot, `Db::promote` and
  `Db::compare_and_promote` move the head.
- A pool of connections that are pointed at one snapshot after another. A
  connection keeps its parsed schema only while the snapshots it serves
  share a schema lineage.
- `Options`: page cache size, lookaside, pool size, and `on_connect` to
  register functions, collations or pragmas on every connection.
- `Db::import_file`, `Db::import_bytes`, `Snapshot::export_file` and
  `Snapshot::export_bytes` to move a database in and out as a plain SQLite
  file image.
- `Db::stats` and `Fork::stats` to see how many pages the process holds and
  how many a fork owns alone.
- SQLite 3.55.0, bundled through `rusqlite` 0.44, which is re-exported as
  `forklite::rusqlite`.
