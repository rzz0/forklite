# Entry points for people and for CI. A recipe line is one program invocation
# and nothing else, so it reads the same in PowerShell and in a POSIX shell.
# Anything that needs a condition, a variable or a loop is in xtask/.

set windows-shell := ["powershell.exe", "-NoLogo", "-NoProfile", "-Command"]

# List the recipes.
default:
    @just --list

# Format, lints and the quick tests. Before every commit.
verify:
    cargo xtask verify

# Everything one machine can check. What CI requires.
verify-full:
    cargo xtask verify --full

# verify-full, then print the evidence file it wrote. What CI runs on each
# system.
evidence:
    cargo xtask evidence

# The library builds with the oldest supported Rust.
msrv:
    cargo xtask msrv

# Miri over the page table and the VFS callbacks. Minutes, on a nightly that
# rustup installs.
miri:
    cargo xtask miri

# The tests under AddressSanitizer. Linux x86-64 only: CI, or WSL.
asan:
    cargo xtask asan

# The threaded tests under ThreadSanitizer. Linux x86-64 only: CI, or WSL.
tsan:
    cargo xtask tsan

# The dependencies against deny.toml: advisories, licences, sources, duplicate
# versions. Needs the network; the first run compiles cargo-deny.
deny:
    cargo xtask deny

# Every change cargo-mutants can make to the page table, each against the
# tests of the page table. A mutant no test notices fails the run. Minutes;
# the first run compiles cargo-mutants. Weekly in CI, not in verify.
mutants:
    cargo xtask mutants

# The fuzz target of fuzz/ for five minutes, with libFuzzer under
# AddressSanitizer: bytes from outside into Db::import_bytes. Linux only; the
# first run compiles cargo-fuzz. Weekly in CI, not in verify.
fuzz:
    cargo xtask fuzz

# The tests on the newest rusqlite and libsqlite3-sys the manifest accepts,
# and so on the newest SQLite a user gets from cargo update. The update is
# made in a copy of the tree under target/; Cargo.lock stays as it is. Needs
# the network. Weekly in CI, not in verify.
sqlite-newest:
    cargo xtask sqlite-newest

# The tests on SQLite's trunk, cloned from the project's mirror, built with
# the options of the bundled copy and linked in its place. Linux only; needs
# the network, a C compiler, make and pkg-config. Weekly in CI, not in verify.
sqlite-trunk:
    cargo xtask sqlite-trunk

# The long differential run of verify-full on 64 seeds taken from the clock,
# an hour to a block. A failure names its seed. Weekly in CI, not in verify.
seeds:
    cargo xtask seeds

# The checks, checked: one fault per rule is committed in a copy of the tree,
# and the check of that rule has to fail and name it. Minutes the first time,
# when the copy is built. `cargo xtask selftest <words>` runs the cases with
# those words in their name.
selftest:
    cargo xtask selftest

# The Python package as a user gets it: the extension formatted and linted,
# the wheel built, installed in a new virtual environment under target/ and
# tested there with pytest. Needs a Python from 3.11 on, and the network for
# the tools it installs in that environment. A job of CI.
python:
    cargo xtask python

# The tag of the Linux wheel that `just python` built: a manylinux one, which
# a package index takes, and for no newer glibc than the wheels are meant
# for (`OLDEST_GLIBC` in xtask/src/python.rs). Linux only. A step of
# wheels.yml in CI.
python-tag:
    cargo xtask python-tag

# The source distribution of the Python package: built, compiled outside the
# repository in a new virtual environment, and tested there. Needs what
# `just python` needs. A step of wheels.yml in CI.
python-sdist:
    cargo xtask python-sdist

# The wheel that `just python` built, installed on the oldest Python the
# package declares and tested there. That one has to be the Python of the
# machine (`python3`, on Windows `python`); another is refused. A step of
# wheels.yml in CI.
python-oldest:
    cargo xtask python-oldest

# The MCP server of forklite-mcp/, built and installed in a new virtual
# environment beside the wheel that `just python` built, and tested there. Run
# `just python` first. Needs the network. A step of ci.yml and wheels.yml.
mcp:
    cargo xtask mcp

# The timing claims as ratios measured in one run, each against its threshold
# in bench/gate.toml. Builds the benchmarks in release mode and generates two
# datasets under data/ the first time. Not part of verify: a shared machine
# is too noisy for a pull request to depend on it.
bench-gate:
    cargo xtask bench-gate
