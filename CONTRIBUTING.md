# Contributing

forklite is a research prototype. Bug reports, failing programs and
measurements from other machines are the most useful contributions.

## Build and test

Requires rustup and a C compiler (SQLite is built from source). The
repository pins the toolchain it is checked with in `rust-toolchain.toml`,
and rustup installs that version the first time `cargo` runs here. The
library itself builds with Rust 1.95 or later, which CI checks on its own.

```sh
cargo test --workspace
cargo clippy --workspace --all-targets -- -D warnings
cargo fmt --all -- --check
```

CI also builds the crate as crates.io receives it and runs its tests from
there. The matrix in `tests/schema_reuse.rs` needs the `experimental`
feature, which only the repository turns on, so the published crate skips
that file.

Longer runs:

```sh
cargo test -p forklite --test differential -- --ignored
cargo test -p forklite --release --test schema_reuse variant_matrix -- --ignored --nocapture
```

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

Cache invalidation depends on how SQLite's pager revalidates its cache. After
changing the `rusqlite` or `libsqlite3-sys` version, run every suite above.

## Benchmarks

See ["Reproducing"](docs/benchmarks.md#reproducing) in
[docs/benchmarks.md](docs/benchmarks.md). Report the machine and operating
system with any number.

## Out of scope for now

Durability, a server or network protocol, and merging branches.
