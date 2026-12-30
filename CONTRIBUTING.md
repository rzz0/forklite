# Contributing

forklite is a research prototype. Bug reports, failing programs and
measurements from other machines are the most useful contributions.

## Build and test

Requires rustup and a C compiler (SQLite is built from source). The
repository pins the toolchain it is checked with in `rust-toolchain.toml`,
and rustup installs that version the first time `cargo` runs here. The
library itself builds with Rust 1.95 or later, which CI checks on its own.

One command checks a change, in two sizes:

```sh
just verify        # format, lints and the quick tests; seconds on a warm build
just verify-full   # every test, the long random run, the docs, the packed crate
```

Without [just](https://github.com/casey/just), `cargo xtask verify` and
`cargo xtask verify --full` are the same two commands. Each run writes
`target/verify/evidence.md`: the commit and tree it ran on, every command with
its exit code and time, and the end of the output of any that failed.
`just evidence` prints that file. The steps are listed in
`xtask/src/steps.rs`, and the full run needs `tar`.

A step that runs tests has a time limit, named beside it in that file. A
step that is still running at its limit is ended, with the processes it
started; the evidence says that it timed out and what the limit was, and the
run exits with 124 and not with 1. A test that hangs where it should fail is
then neither left to hold the run nor taken for a test that failed, and
`cargo xtask prove` does not count such a run as the failure it asks for. A
step that comes near its limit while it passes needs the limit raised, with
the run that shows it.

CI runs `just evidence` on Linux and Windows for every pull request. No job
a merge waits for runs on macOS: GitHub's hosted macOS runners were
assigned to few of the runs, and a job that waits for one fails without
having run. The same command runs on macOS every week and when the workflow
`weekly` is started by hand, so a change that breaks the library only there
is found after its merge.

Five more checks have
recipes of their own and run for every pull request too: `just msrv`,
`just miri`, `just asan`, `just tsan` and `just deny`. rustup installs the
toolchain each of the first four needs. The two sanitizers run on Linux
x86-64 only, and say so elsewhere instead of passing. `just deny` holds every
crate in `Cargo.lock` and in `python/Cargo.lock` to `deny.toml`: no known
advisory, a licence on the list, crates.io as the only source, one version
of each crate. It needs the network, and its first run compiles cargo-deny.

`just python` (`cargo xtask python`) checks the Python package of `python/`,
on Linux and Windows for every pull request. It formats and lints the
extension, which starts with the lint levels of the library, builds the
wheel from `python/Cargo.lock`, installs it in a virtual environment it
makes under `target/python`, and runs pytest there, so the tests are of the
wheel and not of the source tree. It needs a Python from 3.11 on, and the
network: maturin and pytest are installed in that environment, each at the
version `xtask/src/steps.rs` names. To work on the bindings by hand,
`maturin develop` in `python/` builds the extension in place.

`just mcp` (`cargo xtask mcp`) builds the MCP server of `forklite-mcp/`,
installs it beside the wheel that `just python` built, and tests it there,
through the client of the MCP SDK. Run `just python` first. It runs in CI
wherever that one does.

The first of the two runs on Linux x86-64 and arm64, Windows x86-64 and macOS
arm64 every week, and on the first three for a pull request that changes
what a wheel is built from (`.github/workflows/wheels.yml`). One wheel serves
every Python from 3.11 on, so each job then installs the wheel it built on
Python 3.11 and runs the tests again (`just python-oldest`, which needs that
version to be the Python of the machine). On Linux it also reads the tag of
the wheel (`just python-tag`), and fails when the wheel is not a manylinux one
or needs a newer glibc than `OLDEST_GLIBC` of `xtask/src/python.rs`. The Linux
jobs run in PyPA's image `manylinux_2_28`, whose glibc is that one; a wheel
built by hand on a newer Linux may need a newer glibc. One job also builds
the source distribution, compiles it outside the repository and runs the
tests on it (`just python-sdist`). What passed its tests is kept as an
artifact of the run. Nothing is published, and no merge waits for any of
these jobs. The macOS one runs every week and
when the workflow is started by hand, and not for a pull request: when no
hosted runner is assigned it is cancelled without having run, and there that
is a red mark that says nothing about the change.
A change that breaks the macOS wheel is found by the weekly run, after its
merge.

A job named `gate` succeeds only when every other job of `ci.yml` did. A
merge waits for one more check, `guard`, described below.

Five slower checks run every week and when their subject changes, and no
merge waits for any of them (`.github/workflows/weekly.yml`). The same
workflow runs `just evidence` on macOS, every week and when it is started by
hand, never for a pull request. When one of them fails in the weekly run,
or the macOS job gets no runner there, the run opens an issue, unless one is
open already.

`just mutants` (`cargo xtask mutants`) asks more of the page table than of
the rest: cargo-mutants makes every change it knows to
`forklite/src/page_table.rs`, one at a time, and the unit tests and the model
have to fail for each. A change no test notices fails the run. A change that
makes a loop spin for ever cannot be reported by a test; the two of them are
listed in `.cargo/mutants.toml`, each with the reason. Many minutes.

`just fuzz` (`cargo xtask fuzz`) gives `Db::import_bytes` bytes from outside
for five minutes, with libFuzzer under AddressSanitizer: raw bytes, and a
sound image with damage written over it, which is then checked, read,
exported, forked and written to. An error is a fine answer; a panic, a read
outside a buffer or a hang fails the run. Linux only. `fuzz/` is a package
outside the workspace with a lock file of its own, which `just deny` does not
read; `cargo test --manifest-path fuzz/Cargo.toml` runs the target on a few
thousand inputs on any system. The two models have no fuzz target: their
property tests draw new cases on every run of `just verify`.

`just seeds` (`cargo xtask seeds`) is the long differential run of
`just verify-full` on 64 seeds taken from the clock, an hour to a block, so
that every week covers histories no run covered before. A failure names its
seed.

`just sqlite-newest` (`cargo xtask sqlite-newest`) runs the tests of the
library on the newest `rusqlite` and `libsqlite3-sys` the manifest accepts,
which is the SQLite a user gets from `cargo update`. The update is made in a
copy of the tree under `target/sqlite-newest`; `Cargo.lock` stays as it is.
Its last step fails when the library refuses that version. Needs the
network. `just sqlite-trunk` (`cargo xtask sqlite-trunk`) clones SQLite's
trunk from the project's mirror, builds it with the options of the bundled
copy and links it in its place. Linux only, with a C compiler, make and
pkg-config.

Timings are not part of that. `just bench-gate` (`cargo xtask bench-gate`)
runs the benchmarks of `bench/` in release mode and holds four ratios, each
measured within one run, to the thresholds of `bench/gate.toml`: a pooled
step against an unpooled one, a fork at 100 MB against 10 MB, a read deep in
a chain of versions against a shallow one, a search against replaying it. A
ratio survives a busy machine where an absolute time does not, and the
thresholds are far from the recorded values. It takes under a minute, runs
every week and on a pull request that touches `bench/`, and no merge waits
for it.

A step is one commit, and a pull request carries one step or the steps of one
block of work. The `guard` job fails on a commit not written by the
repository's owner and on a `Co-authored-by` line. It also fails when the
pull request touches a path listed in `.github/protected-paths.txt` (the
workflows, `xtask`, the toolchain and lint configuration, the manifests, the
unsafe code and the oracle tests) until the owner puts the label
`owner-approved` on it. `cargo xtask guard-pr` shows what a branch touches
before it is pushed. In CI the guard is the one `main` has: the job checks
out `main` and reads the commits of the pull request, so a pull request that
changes `xtask` is judged by the rules it would replace. The job is a
workflow of its own
(`.github/workflows/guard.yml`), because it is the only one that reads a
label: setting the label runs that job again, in seconds, and no other. The
jobs of `ci.yml` start when the commits of a pull request change and not when
its labels do.

`main` itself is held by a ruleset of the repository, which nobody bypasses:
it changes only through a pull request, merged by rebase, with `gate` and
`guard` green;
it cannot be deleted or force-pushed, and its history stays linear. A pull
request does not have to be up to date with `main` to merge: the run of
`main` after each merge checks the combination. `.github/rulesets/main.json`
is the ruleset as GitHub exports it, to compare with what is live and to
import again.

The library's own rules are lints. `forklite/src/lib.rs` denies `unwrap`,
`expect`, `panic!`, printing, an `unsafe` block without a `SAFETY` comment or
with more than one unsafe operation, and the calls listed in
`forklite/clippy.toml` with the promise each one protects: opening a
connection outside `open_connection`, reading the environment, touching a
file outside import and export. A site that must make one of those calls
says so with `#[expect(clippy::disallowed_methods, reason = "...")]`.

It also denies arithmetic that can overflow and a cast that can truncate or
change the sign. An operation that cannot overflow uses a checked or
saturating form and says why; a conversion goes through `try_from`.

`unsafe` is written under `forklite/src/ffi/` and nowhere else in the
library: the crate denies `unsafe_code`, that module lifts it, and
`tests/policy.rs` reads every source file of the repository and fails when
the keyword is in a file it does not list.

A new check is worth something only if it fails without the change it is
for. `cargo xtask prove` shows that: it runs a check on a copy of the working
tree in which the named paths are as they were at a commit, where the check
must fail, and on the working tree, where it must pass.

```sh
cargo xtask prove --base <commit> --without forklite/src/page_table.rs -- \
    cargo clippy -p forklite --lib --locked -- -D warnings
```

It says `PROVED` only for red then green. Read the first output too: it must
be red because of the fault, and a test that left the copy together with the
fix matches nothing and passes.

The rules themselves are checked the same way, and for good. `just selftest`
(`cargo xtask selftest`) commits one fault per rule in a copy of the tree: a
call of each method `forklite/clippy.toml` forbids, an `unsafe` block outside
`ffi`, an `unwrap`, an addition that can overflow, a dependency taken from
git, an edit to each kind of protected path, a commit that is not the
owner's. Each names the check that has to fail and what it has to say. A lint
taken out of the configuration, or a guard that stopped looking, fails the
`selftest` job of CI. The cases are a table in `xtask/src/selftest.rs`; a new
rule gets a new line there.

For Claude Code, `.claude/skills/` holds three procedures: `verify` runs the
verification and reports its evidence file, `harden` turns a mistake into a
check and proves it, and `pr`, which only a person starts, opens a pull
request with the evidence in its description. None of them merges.

The full run also packs the crate as crates.io receives it, unpacks it outside
the workspace and runs its tests there. The matrix in `tests/schema_reuse.rs`
needs the `internal-test-variants` feature, which only the repository turns
on, so the published crate skips that file.
Packing asks the index of crates.io, so the
step needs the network; when the name of the index does not resolve, the step
packs again, twice at most and after a pause, and its log says so. No other
failure is tried twice.

`cargo test` compares every cell of that matrix with its record
(`variant_matrix_matches_the_record`), the cells that are meant to fail
included. If a change moves a cell, either the change is wrong or the record
in `tests/schema_reuse.rs` and [docs/correctness.md](docs/correctness.md)
has to change with it, with the reason.

Longer runs:

```sh
cargo test -p forklite --test differential -- --ignored
cargo test -p forklite --release --test schema_reuse variant_matrix -- --ignored --nocapture
PROPTEST_CASES=4000 cargo test -p forklite --test model
cargo test -p forklite --features probe --test cost
```

The first one takes 64 seeds from `FORKLITE_FIRST_SEED` on (from 1000 when it
is not set) and prints which. A failure names its seed.

`tests/model.rs` runs random lists of the public operations against a naive
model, 256 lists by default. When it fails it prints the shortest list it
could find that still fails and writes the seed to
`forklite/proptest-regressions/model.txt`. Commit that file with the fix: every
later run replays it first.

`tests/model_concurrent.rs` is the same idea under threads: each thread keeps
its own copy of the model, so what it must see does not depend on the
interleaving. It runs in every `cargo test`, and under ThreadSanitizer in CI
(`cargo xtask tsan`, Linux only).

`tests/cost.rs` checks what operations cost on counters, not on a clock:
pages and tree nodes alive, connections opened, pages read through the VFS,
nodes a walk of two page trees looks into. The last three are counted only
with the cargo feature `probe`, so a plain `cargo test` leaves the file out
and the full verification runs it in a step of its own. A change that makes
an operation cost more than its bound fails there with the number it
reached; raise a bound only with the reason in the pull request.

## Changes to connection reuse

`forklite/src/db.rs` and `forklite/src/ffi/vfs.rs` decide when a pooled
connection may serve a snapshot. A change there must keep
`tests/schema_reuse.rs`, `tests/differential.rs`, `tests/model.rs` and
`tests/model_concurrent.rs` passing,
and a new way to
make a reused connection differ from an independent copy should come with a
scenario in `tests/schema_reuse.rs`. A new mechanism comes with a variant of
`Fault` that takes it away and a line in `tests/faults.rs`, which then shows
that the model oracle fails without it, or that `tests/cost.rs` does when the
mechanism is about cost and not about answers. The other mechanisms the matrix
compares, some of them incorrect on purpose, are behind the cargo feature
`internal-test-variants`; none of them may become reachable without it. Read
[docs/architecture.md](docs/architecture.md) and
[docs/correctness.md](docs/correctness.md) first.

## Upgrading SQLite

Connection reuse depends in part on behaviour SQLite does not document: when
it keeps a parsed schema and when it reads the file again
([docs/correctness.md](docs/correctness.md), assumptions A1 to A3). The
library therefore accepts only the SQLite versions in `TESTED_SQLITE`
(`forklite/src/db.rs`) and fails with `Error::UnsupportedSqlite` on any
other. To accept a new version:

1. Run every suite above against it, the longer runs included. With the
   cargo feature `internal-test-variants`, which the tests turn on,
   `FORKLITE_ANY_SQLITE=1` takes the version check out of the way.
   `just sqlite-newest` and `just sqlite-trunk` do this every week.
2. If every cell of the matrix is as recorded, widen `TESTED_SQLITE` and say
   so in the changelog. If a cell moved, that is a finding: write it up in
   `docs/correctness.md` before deciding anything.

## Benchmarks

See ["Reproducing"](docs/benchmarks.md#reproducing) in
[docs/benchmarks.md](docs/benchmarks.md). Report the machine and operating
system with any number.

## Out of scope for now

Durability, a server or network protocol, and merging branches.
