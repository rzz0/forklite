# Contributing

forklite is a research prototype. Bug reports, failing programs and
measurements from other machines are the most useful contributions.

## Build and test

Requires Rust 1.89 or later and a C compiler (SQLite is built from source).

```sh
cargo test --workspace
cargo clippy --workspace --all-targets -- -D warnings
```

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
scenario in `tests/schema_reuse.rs`. Read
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
