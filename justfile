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

# What the CI job runs.
ci: verify-full

# verify-full, then print the evidence file it wrote.
evidence:
    cargo xtask evidence
