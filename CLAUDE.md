# forklite

A Rust library: an in-memory SQLite database that forks in constant time. A
copy-on-write page tree (`forklite/src/page_table.rs`) sits under a custom
SQLite VFS (`ffi/vfs.rs`), and `db.rs` reuses pooled connections across
snapshots.
That reuse is the delicate part: a wrong change still passes
`PRAGMA integrity_check` and reads as correct code. Read
[docs/architecture.md](docs/architecture.md) and
[docs/correctness.md](docs/correctness.md) before touching `db.rs` or
`ffi/`.

## Checking a change

- `cargo xtask verify` (`just verify`): format, lints, quick tests. Seconds.
  Run it before every commit.
- `cargo xtask verify --full` (`just verify-full`): every test, the long
  random run, the docs, the packed crate. About two minutes. Run it before a
  pull request and put `target/verify/evidence.md` in the description.
- Say that something passes only with the output that shows it. CI decides
  what merges, not a statement that it passed.
- When a turn ends on a tree that changed since the last green run, a hook
  runs `cargo xtask verify` and, if it fails, says so once
  (`xtask/src/stop_hook.rs`). Fix it, or end the turn saying the tree is red
  and why.
- The steps are data in `xtask/src/steps.rs`. A new check goes there, and it
  then runs locally and in CI alike.

## How a change lands

- One step, one commit. A pull request is a branch from `main` with one
  step, or the steps of one block of the plan, each verified before the
  next is started.
- `main` changes only through a pull request, merged by rebase.
- The owner is the only author. No co-author line in a commit and no
  "generated with" line in a pull request.
- A pull request that touches a path of `.github/protected-paths.txt` waits
  for the owner's `owner-approved` label. `cargo xtask guard-pr` lists what a
  branch touches; say so in the pull request, and do not set the label.
- Releases, tags, publishing a package, repository settings and cloud
  resources are the owner's acts. Ask; do not do them.
- `.claude/settings.json` runs `cargo xtask guard-bash` before every shell
  command (`xtask/src/guard.rs`). A refusal is a decision to report to the
  owner, not an obstacle to get around.

## Landing work while the owner is away

Only in a session the owner has told, in words, to land work on its own.
In any other, a push, a pull request and a merge each wait for the owner's
word.

- The order is the plan's. A step that needs a decision the plan lists as
  open is skipped with its block, and the question goes in the report.
- Before a pull request is opened, the `step-reviewer` agent
  (`.claude/agents/step-reviewer.md`) reads the branch in a context of its
  own and answers PASS or ESCALATE. An ESCALATE is not argued with: the pull
  request is opened without auto-merge and waits for the owner.
- A pull request that passed and touches no protected path gets
  `gh pr merge <n> --rebase --auto`. One that touches a protected path is
  opened and waits for the label; work that does not build on it goes on.
- A red check is fixed in the code, in a new commit, twice at most. After
  that the pull request stays as it is and is reported.
- When `main` is red after a merge, nothing else is merged until it is
  green: the fix or the revert is the next pull request.
- The day ends with a report to the owner: every pull request merged, with
  its commit and what the reviewer said; every one waiting for the label;
  every decision taken alone, and why; every question that stopped a block.
  A change to `unsafe` code comes first in it.
- Still the owner's, each time: the label, a merge that does not wait for
  the checks, a new dependency, a change to what an oracle recorded, every
  open decision of the plan, and the acts named above.

## When something goes wrong twice

Turn it into a check: a lint level, a `clippy.toml` entry, a test, or a step
in `xtask`. Do not add a sentence here in its place. This file holds only what
no machine enforces yet, and a line leaves when its check exists.

A check that was only ever seen to pass has shown nothing. `cargo xtask
prove --without <paths of the fix> -- <the check>` runs it without the fix,
where it must fail, and with it. `/harden` is the procedure.

## Not enforced by a machine yet

- A lint asks for a `SAFETY` comment on every `unsafe` block and a test
  keeps the blocks in `forklite/src/ffi/`. That the comment is true of the
  block as it is now, and that a function `ffi` offers as safe is safe for
  every caller, are yours to check.
- The lints of `forklite/src/lib.rs` and the calls forbidden in
  `forklite/clippy.toml` are not silenced with `#[allow]`. A site that must
  make a forbidden call takes `#[expect(..., reason = "...")]`, and the pull
  request names it.
- A failing oracle is fixed in the code. Do not relax
  `tests/differential.rs`, `tests/schema_reuse.rs` or a recorded outcome to
  make a run green; if a record has to change, the pull request says why.
- No new dependency without asking the owner first.
- Everything written to the repository is in English.
