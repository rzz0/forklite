---
name: harden
description: Turn something that went wrong into a check that a machine runs, and show that the check fails without the fix and passes with it. Use when a mistake was made twice, when a review found a defect a test should have found, or when asked to make a rule of CLAUDE.md enforceable.
argument-hint: "<what went wrong>"
allowed-tools: Bash(cargo xtask prove *), Bash(cargo xtask verify), Bash(cargo xtask guard-pr)
---

# harden

`$ARGUMENTS` describes what went wrong. The result is a check in the
repository and the output of `cargo xtask prove` for it. A sentence added to
CLAUDE.md is not a result.

## 1. Pick the form of the check

Use the first row that fits. A check earlier in the list is cheaper to run
and harder to forget.

| What went wrong | Form of the check | Where |
|---|---|---|
| A call the library must not make (opened a connection elsewhere, read the environment, touched a file) | An entry in `disallowed-methods`, with the promise it protects as the reason | `forklite/clippy.toml` |
| A construct the library must not contain (`unwrap`, printing, an unchecked cast, an undocumented `unsafe`) | A lint added to the `#![deny(...)]` of the library | `forklite/src/lib.rs` |
| `unsafe`, or the lint that forbids it, in a new place | The lists of the policy test | `forklite/tests/policy.rs` |
| Wrong behaviour of the page table alone | A unit test; it then also runs under Miri | `forklite/src/page_table.rs` |
| A reused connection that differs from a fresh one | A scenario in the matrix | `forklite/tests/schema_reuse.rs` |
| Wrong behaviour of a sequence of public operations | An operation, or a check after one, in the model | `forklite/tests/common/model.rs` |
| A mechanism of `db.rs` that no test would miss | A variant of `Fault` that takes it away, and its line | `forklite/src/db.rs`, `forklite/tests/faults.rs` |
| Wrong contents after a sequence of operations | An operation or an assertion in the differential test | `forklite/tests/differential.rs` |
| A shell command an agent must not run | A row in both tables of the guard's tests, then the rule | `xtask/src/guard.rs` |
| A step someone skipped, or a workflow that drifted from what runs locally | A step, or a test that reads the workflow | `xtask/src/steps.rs`, `xtask/src/main.rs` |

If nothing fits, say so and propose the form before writing it.

Three limits:

- A failing oracle is fixed in the code. Do not relax
  `tests/differential.rs`, `tests/schema_reuse.rs` or a recorded outcome.
- A lint is not silenced with `#[allow]`. A site that must break it takes
  `#[expect(..., reason = "...")]`.
- A new dependency needs the owner's yes first.

## 2. Write the check, then the fix

Write the check first and see it fail on the code as it is. Then fix the
code. Keep the two apart in your head: the fix is the set of paths that
`prove` will take away.

## 3. Prove it

```text
cargo xtask prove --without <path of the fix>... -- <the check>
```

For example:

```text
cargo xtask prove --without forklite/src/page_table.rs -- cargo test -p forklite --lib a_write_whose_end_overflows
cargo xtask prove --without forklite/src/db.rs -- cargo clippy -p forklite --lib --locked -- -D warnings
```

The command copies the working tree, puts the named paths back to what they
are at `HEAD` (or at `--base <commit>`), and runs the check there, where it
must fail. Then it runs the check on the working tree, where it must pass.

- `PROVED` is the only result that counts.
- `NOT PROVED: the check passes without the fix` means the check does not
  detect the fault. Change the check, not the wording of the report.
- An error (the program did not start, the paths hold no fix) proves
  nothing either.

`PROVED` says the first run was red, not why. Read the output it prints for
the run without the fix: the failure must be the fault itself (the assertion
of the new test, the new lint's error). A copy that does not compile because
the old file no longer fits the rest of the tree is red for another reason,
and proves nothing.

When the test and the fix are in the same file, `--without` takes the test
away too: `cargo test <name>` then runs 0 tests, passes, and the verdict is
`NOT PROVED`. A unit test of `page_table.rs` is the usual case. Then show red
and green by hand: with the test written and the fix not yet made, run the
check and keep its output; make the fix; run it again. Paste both outputs
and say that `prove` could not separate them.

A rule added before anything breaks it (a lint, a forbidden call, a protected
path) has no fix to take away. Give it a case in `xtask/src/selftest.rs`: the
file, the fault to plant, the check that has to fail and the words its output
has to contain. `cargo xtask selftest <words of the case's name>` plants it in
a copy of the tree and must print `caught`. Then take the rule away in the
working tree, run the same command, and show that it prints `MISSED`; put the
rule back. CI runs every case on every pull request, so the rule cannot be
removed later without that job failing.

## 4. Report

- Which row of the table, and the path of the new check.
- The verdict line of `prove`, verbatim, and the end of both outputs as it
  printed them.
- `cargo xtask guard-pr`: the protected paths the change touches. Most
  checks live in protected paths, so the pull request waits for the owner.
- The line of CLAUDE.md, under "Not enforced by a machine yet", that the
  check makes unnecessary. Remove it in the same change.
