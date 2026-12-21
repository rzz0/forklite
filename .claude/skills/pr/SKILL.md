---
name: pr
description: Open a pull request for the current branch with the evidence of its verification in the description. Only when the owner types /pr.
argument-hint: "[--dry-run]"
disable-model-invocation: true
allowed-tools: Bash(cargo xtask evidence), Bash(cargo xtask guard-pr), Bash(git status *), Bash(git log *), Bash(git push -u origin *), Bash(gh pr create *), Bash(gh pr view *)
---

# pr

Opens one pull request from the current branch to `main`. It does not merge,
does not set a label and does not touch `main`.

With `--dry-run` in `$ARGUMENTS`, do steps 1 to 4, print the title and the
description, and stop. Push nothing.

## 1. Preconditions

Stop and say which one failed:

- The branch is not `main` and is not one this clone keeps local
  (`git config --get-all xtask.localonly`).
- `git status --short` shows no tracked change that is not committed. The
  evidence must be of the commits that will be pushed.
- `git log --format='%an | %s' origin/main..HEAD` shows one commit per step,
  every one by the repository's owner. No commit and no description carries
  a co-author line or a "generated with" line.

## 2. Evidence

`cargo xtask evidence`, on the tip. For a branch with more than one commit,
on each commit checked out alone, and say which run is which.

If the verdict is not `PASSED`, stop. Report the failing step and its
output. Do not open the pull request.

## 3. Protected paths

`cargo xtask guard-pr`. Keep its output. Exit 1 with a list of paths is not
an error of this skill: it means the pull request will wait for the owner's
`owner-approved` label. Do not create or set that label.

## 4. Description

Fill `.github/pull_request_template.md`, in English:

- **What changes**: what a reader would otherwise need the diff for. For a
  branch with several commits, one entry per commit.
- **What this is and is not**: the limits of the change, and what it leaves
  undone.
- **Protected paths**: the output of step 3, verbatim.
- **Evidence**: the evidence file of each run, verbatim, each inside
  `<details>`. Anything tried by hand, as what was done and what happened.
- **Not verified**: what no run here covered. At least: the oldest
  toolchain, Miri and the sanitizers when the change touches the library;
  Linux and macOS when the run was on Windows.

Write the description to a file and pass it with `--body-file`.

## 5. Open it

```text
git push -u origin <branch>
gh pr create --base main --head <branch> --title "<title>" --body-file <file>
```

The title says what the change does, in the imperative, without a prefix.

## 6. Report

- The URL.
- The verdict line of each run.
- The protected paths, and that the pull request waits for the label when
  there are any.
- That merging is the owner's decision. The repository merges by rebase, at
  the commit CI passed:
  `gh pr merge <n> --rebase --delete-branch --match-head-commit <sha>`.
  Run it only when the owner says so for this pull request.
