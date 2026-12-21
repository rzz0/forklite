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
