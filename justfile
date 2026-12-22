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

# The checks, checked: one fault per rule is committed in a copy of the tree,
# and the check of that rule has to fail and name it. Minutes the first time,
# when the copy is built. `cargo xtask selftest <words>` runs the cases with
# those words in their name.
selftest:
    cargo xtask selftest

# The timing claims as ratios measured in one run, each against its threshold
# in bench/gate.toml. Builds the benchmarks in release mode and generates two
# datasets under data/ the first time. Not part of verify: a shared machine
# is too noisy for a pull request to depend on it.
bench-gate:
    cargo xtask bench-gate
