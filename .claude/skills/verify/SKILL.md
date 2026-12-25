---
name: verify
description: Run this repository's verification and report what its evidence file says. Use before stating that a change passes, at the end of a step before its commit, and when asked whether the tree is green.
argument-hint: "[quick]"
allowed-tools: Bash(cargo xtask verify), Bash(cargo xtask verify --full), Bash(cargo xtask evidence)
---

# verify

The procedure is a command, not this file. This file says which command and
how to report it.

## Run

- With no argument: `cargo xtask evidence`. About two minutes. It runs the
  format check, the lints, every test, the long random run, the docs and the
  packed crate, then prints `target/verify/evidence.md`.
- With `quick` (`$ARGUMENTS`): `cargo xtask verify`. Seconds. It is the
  subset for the middle of a step, and it is not evidence for a pull request.

Run it once, on the tree as it is. Do not fix anything first and do not run
it again hoping for a different result: a test that fails one time in two is
a finding to report.

## Report

Report from the evidence file, not from memory of the run.

- The verdict line, verbatim (`PASSED: 10 of 10 steps` or `FAILED: ...`).
- The commit and the tree it ran on, and the line that says the working tree
  differs from the commit when it does.
- On failure: the name of each failing step, its command as the file gives
  it, and the end of its output as the file gives it. Then stop. Do not
  describe the other steps as passing "apart from" the failure, and do not
  say the change is fine.

## What this does not cover

Say so when it matters to the claim being made:

- The oldest supported toolchain (`cargo xtask msrv`), Miri
  (`cargo xtask miri`), the sanitizers (`cargo xtask asan`, `tsan`, Linux
  x86-64 only) and the dependency policy (`cargo xtask deny`, needs the
  network). CI runs all of them for every pull request.
- macOS. No job of a pull request runs there. The workflow `weekly` runs
  the full verification there, and `wheels` builds and tests the Python
  wheel, each once a week and when it is started by hand.
- Whether a new check detects anything. That is `/harden`.

CI decides what merges. A green run here is a reason to open a pull request,
not a reason to merge one.
