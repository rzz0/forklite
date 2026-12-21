# Contributing

forklite is a research prototype. Bug reports, failing programs and
measurements from other machines are the most useful contributions.

## Build and test

Requires Rust 1.95 or later and a C compiler (SQLite is built from source).

```sh
cargo test --workspace
cargo clippy --workspace --all-targets -- -D warnings
cargo fmt --all -- --check
```

CI also builds the crate as crates.io receives it and runs its tests from
there. The matrix in `tests/schema_reuse.rs` needs the `experimental`
feature, which only the repository turns on, so the published crate skips
that file.

`cargo test` compares every cell of the variant matrix with its record
(`variant_matrix_matches_the_record`), the cells that are meant to fail
included. If a change moves a cell, either the change is wrong or the record
in `tests/schema_reuse.rs` and [docs/correctness.md](docs/correctness.md)
has to change with it, with the reason.

Longer runs:

```sh
cargo test -p forklite --test differential -- --ignored
cargo test -p forklite --release --test schema_reuse variant_matrix -- --ignored --nocapture
```

The first one takes its seeds from `FORKLITE_FIRST_SEED` (64 seeds from that
number; 1000 if unset). A failure prints its seed. A nightly job runs it with
new seeds (`.github/workflows/scheduled.yml`).

## The Python package

`python/` is a crate of its own, outside the Rust workspace, because it needs
a Python at build time. Its README says how to build and test it. Format and
lint it with `cargo fmt --manifest-path python/Cargo.toml` and
`cargo clippy --manifest-path python/Cargo.toml -- -D warnings`.

## Changes to connection reuse

`forklite/src/db.rs` and `forklite/src/vfs.rs` decide when a pooled
connection may serve a snapshot. A change there must keep
`tests/schema_reuse.rs` and `tests/differential.rs` passing, and a new way to
make a reused connection differ from an independent copy should come with a
scenario in `tests/schema_reuse.rs`. The other mechanisms the matrix
compares, some of them incorrect on purpose, are behind the cargo feature
`experimental`; none of them may become reachable without it. Read
[docs/architecture.md](docs/architecture.md) and
[docs/correctness.md](docs/correctness.md) first.

## Upgrading SQLite

Connection reuse depends in part on behaviour SQLite does not document
([docs/correctness.md](docs/correctness.md), assumptions A1 to A3). The
library therefore accepts only the SQLite versions in `TESTED_SQLITE`
(`forklite/src/db.rs`) and fails with `Error::UnsupportedSqlite` on any
other. To accept a new version:

1. Run every suite above against it, the two longer runs included. With the
   cargo feature `experimental`, which the tests turn on, `FORKLITE_ANY_SQLITE=1`
   gets past the version check.
2. If every cell of the matrix is as recorded, widen `TESTED_SQLITE` and say
   so in the changelog. If a cell moved, that is a finding: write it up in
   `docs/correctness.md` before deciding anything.

Two weekly jobs in `.github/workflows/scheduled.yml` do step 1 for the newest
`libsqlite3-sys` that `cargo update` reaches and for SQLite trunk.

## Benchmarks

See ["Reproducing"](docs/benchmarks.md#reproducing) in
[docs/benchmarks.md](docs/benchmarks.md). Report the machine and operating
system with any number.

## Out of scope for now

Durability, a server or network protocol, and merging branches.
