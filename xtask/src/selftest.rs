//! `cargo xtask selftest`: the verification, checked against faults it must
//! catch.
//!
//! A rule that no change has broken yet has only ever been seen to pass.
//! Each case here breaks one rule on purpose and names the check that has to
//! fail and what its output has to say.
//!
//! Nothing is planted in the working tree. Git's view of it is written to
//! `target/selftest/tree` through an index of its own, and that copy becomes
//! a small repository with one commit, tagged `sound`. A case is one more
//! commit on top of it, so the guard of pull requests is run as CI runs it,
//! on a range of commits, and the copy is put back with a reset.
//!
//! Every check is first run on a commit that breaks no rule, where it must
//! pass: a check that fails on a sound tree would "catch" everything. A case
//! is then caught only when its check fails and the output names the fault,
//! because a check can also fail for a reason that has nothing to do with it.
//!
//! The cases are data, in [`CASES`], and not patch files: a patch that no
//! longer applies says so only when it is run. A unit test holds each case
//! to a file and a place that exist, so a case the code has moved away from
//! fails the quick verification.

use crate::process;
use crate::prove;
use crate::steps::{self, Action};
use std::ffi::OsStr;
use std::fs;
use std::path::{Path, PathBuf};
use std::process::Stdio;

/// What is done to a file to break a rule.
#[derive(Clone, Copy, Debug)]
pub enum Plant {
    /// The text is added at the end of the file.
    Append(&'static str),
    /// The first text, which must be in the file exactly once, is replaced
    /// by the second.
    Replace(&'static str, &'static str),
    /// The file is deleted.
    Delete,
    /// A dependency on a git repository is added to the `[dependencies]`
    /// table of the file. The repository is one the run makes on this
    /// machine, so nothing is fetched from anywhere.
    GitDependency,
}

#[derive(Clone, Copy)]
pub struct Case {
    /// The rule that is broken, as a phrase.
    pub name: &'static str,
    /// The file the fault goes in, from the root of the repository.
    pub file: &'static str,
    pub plant: Plant,
    /// Who the commit that carries the fault is by.
    pub author: &'static str,
    /// The message of that commit.
    pub message: &'static str,
    /// The check that has to fail.
    pub check: &'static [&'static str],
    /// What the output of the check has to contain, all of it.
    pub says: &'static [&'static str],
}

/// The owner of the copy, as its guard is told: the author of every commit
/// there but the one that tests the author.
const OWNER: &str = "the-owner";
/// The tag of the commit with nothing planted.
const SOUND: &str = "sound";

/// A case whose commit is the owner's and says nothing in particular.
const fn case(
    name: &'static str,
    file: &'static str,
    plant: Plant,
    check: &'static [&'static str],
    says: &'static [&'static str],
) -> Case {
    Case { name, file, plant, author: OWNER, message: "Plant a fault", check, says }
}

const CLIPPY_LIB: &[&str] =
    &["cargo", "clippy", "-p", "forklite", "--lib", "--locked", "--", "-D", "warnings"];
const FMT: &[&str] = &["cargo", "fmt", "--all", "--", "--check"];
const POLICY: &[&str] = &["cargo", "test", "-p", "forklite", "--locked", "--test", "policy"];
const BUILD_TESTS: &[&str] = &["cargo", "check", "-p", "forklite", "--tests", "--locked"];
const GATE_NEEDS: &[&str] =
    &["cargo", "test", "-p", "xtask", "--locked", "the_gate_needs_every_other_job"];
const LABEL_EVENTS: &[&str] =
    &["cargo", "test", "-p", "xtask", "--locked", "a_label_starts_the_guard_and_nothing_else"];
const MACOS_WHEEL: &[&str] =
    &["cargo", "test", "-p", "xtask", "--locked", "no_macos_wheel_is_built_for_a_pull_request"];
const OLDEST_PYTHON: &[&str] = &[
    "cargo",
    "test",
    "-p",
    "xtask",
    "--locked",
    "each_wheel_is_tested_on_the_oldest_python_before_it_is_kept",
];
const WHEEL_TAG_READ: &[&str] = &[
    "cargo",
    "test",
    "-p",
    "xtask",
    "--locked",
    "the_tag_of_each_linux_wheel_is_read_before_it_is_kept",
];
const SDIST: &[&str] = &[
    "cargo",
    "test",
    "-p",
    "xtask",
    "--locked",
    "the_source_distribution_is_tested_before_it_is_kept",
];
const WHEEL_IMAGE: &[&str] = &[
    "cargo",
    "test",
    "-p",
    "xtask",
    "--locked",
    "the_linux_wheels_are_built_in_an_image_with_the_glibc_they_are_for",
];
const WHEEL_TAG: &[&str] = &[
    "cargo",
    "test",
    "-p",
    "xtask",
    "--locked",
    "a_linux_wheel_that_asks_for_a_newer_glibc_or_names_none_is_refused",
];
const ACTIONS: &[&str] =
    &["cargo", "test", "-p", "xtask", "--locked", "every_action_is_of_github_and_held_to_a_commit"];
const MACOS_LIBRARY: &[&str] = &[
    "cargo",
    "test",
    "-p",
    "xtask",
    "--locked",
    "the_library_is_tested_on_macos_weekly_and_not_for_a_pull_request",
];
const CLIPPY_XTASK: &[&str] =
    &["cargo", "clippy", "-p", "xtask", "--all-targets", "--locked", "--", "-D", "warnings"];
const GIT_VARIABLES: &[&str] = &[
    "cargo",
    "test",
    "-p",
    "xtask",
    "--locked",
    "the_tests_leave_alone_the_repository_that_git_hands_down",
];
const PACKING_AGAIN: &[&str] = &["cargo", "test", "-p", "xtask", "--locked", "packing_is_"];
const TIME_LIMIT_STEP: &[&str] =
    &["cargo", "test", "-p", "xtask", "--locked", "a_step_is_held_to_the_limit_it_names"];
const TIME_LIMIT_TREE: &[&str] =
    &["cargo", "test", "-p", "xtask", "--locked", "ending_a_command_ends_the_processes_it_started"];
const TIME_LIMIT_NAMED: &[&str] = &[
    "cargo",
    "test",
    "-p",
    "xtask",
    "--locked",
    "every_step_that_runs_tests_has_a_time_limit_and_no_other_has",
];
const TIME_LIMIT_EXIT: &[&str] = &[
    "cargo",
    "test",
    "-p",
    "xtask",
    "--locked",
    "a_run_that_timed_out_exits_with_a_code_of_its_own",
];
const TIME_LIMIT_PROVE: &[&str] = &[
    "cargo",
    "test",
    "-p",
    "xtask",
    "--locked",
    "a_check_that_ran_out_of_time_is_an_error_and_not_a_failure",
];
const RULESET_RECORD: &[&str] = &[
    "cargo",
    "test",
    "-p",
    "xtask",
    "--locked",
    "the_ruleset_on_record_requires_the_gate_and_the_guard",
];
const GUARD_FROM_BASE: &[&str] = &[
    "cargo",
    "test",
    "-p",
    "xtask",
    "--locked",
    "the_guard_runs_from_the_branch_a_pull_request_targets",
];
/// Without `--locked`, unlike the step of `cargo xtask deny`: the lock file
/// of the copy has to follow the planted dependency for the check to see it.
const DENY_SOURCES: &[&str] = &["cargo", "deny", "check", "sources"];
/// The same for the lock file of the Python extension.
const DENY_SOURCES_PYTHON: &[&str] =
    &["cargo", "deny", "--manifest-path", "python/Cargo.toml", "check", "sources"];
/// The guard of pull requests, on the commits after [`SOUND`].
const GUARD_PR: &[&str] = &["cargo", "xtask", "guard-pr"];

/// A change no rule is about. Every check has to pass with it.
const FREE: Case = case(
    "a change that breaks no rule",
    "CHANGELOG.md",
    Plant::Append("\nA line that no rule is about.\n"),
    &[],
    &[],
);

/// One call of each method `forklite/clippy.toml` forbids, except
/// `Arc::from_raw`, which needs `unsafe` and has a case of its own.
const FORBIDDEN_CALLS: &str = r#"
pub(crate) fn planted_forbidden_calls() {
    let flags = rusqlite::OpenFlags::default();
    drop(rusqlite::Connection::open("planted"));
    drop(rusqlite::Connection::open_in_memory());
    drop(rusqlite::Connection::open_with_flags("planted", flags));
    drop(rusqlite::Connection::open_with_flags_and_vfs("planted", flags, "unix"));
    drop(rusqlite::Connection::open_in_memory_with_flags(flags));
    drop(rusqlite::Connection::open_in_memory_with_flags_and_vfs(flags, "unix"));
    drop(std::env::var("PLANTED"));
    drop(std::env::var_os("PLANTED"));
    drop(std::env::vars());
    drop(std::env::vars_os());
    drop(std::fs::read("planted"));
    drop(std::fs::read_to_string("planted"));
    drop(std::fs::write("planted", "x"));
    drop(std::fs::remove_file("planted"));
    drop(std::fs::File::open("planted"));
    drop(std::fs::File::create("planted"));
    drop(std::fs::OpenOptions::new().open("planted"));
    drop(Box::leak(Box::new(1_u8)));
    std::mem::forget(String::new());
    drop(std::sync::Arc::into_raw(std::sync::Arc::new(1_u8)));
    std::thread::sleep(std::time::Duration::ZERO);
}
"#;

pub const CASES: &[Case] = &[
    // The lints of the library.
    case(
        "a call of each method the library promises not to make",
        "forklite/src/db.rs",
        Plant::Append(FORBIDDEN_CALLS),
        CLIPPY_LIB,
        &[
            "disallowed method `rusqlite::Connection::open`",
            "disallowed method `rusqlite::Connection::open_in_memory`",
            "disallowed method `rusqlite::Connection::open_with_flags`",
            "disallowed method `rusqlite::Connection::open_with_flags_and_vfs`",
            "disallowed method `rusqlite::Connection::open_in_memory_with_flags`",
            "disallowed method `rusqlite::Connection::open_in_memory_with_flags_and_vfs`",
            "disallowed method `std::env::var`",
            "disallowed method `std::env::var_os`",
            "disallowed method `std::env::vars`",
            "disallowed method `std::env::vars_os`",
            "disallowed method `std::fs::read`",
            "disallowed method `std::fs::read_to_string`",
            "disallowed method `std::fs::write`",
            "disallowed method `std::fs::remove_file`",
            "disallowed method `std::fs::File::open`",
            "disallowed method `std::fs::File::create`",
            "disallowed method `std::fs::OpenOptions::open`",
            "disallowed method `std::boxed::Box::leak`",
            "disallowed method `std::mem::forget`",
            "disallowed method `std::sync::Arc::into_raw`",
            "disallowed method `std::thread::sleep`",
        ],
    ),
    case(
        "a forbidden call in the VFS that no longer says why it is made",
        "forklite/src/ffi/vfs.rs",
        Plant::Replace(
            "#[expect(clippy::disallowed_methods, reason = \"the reference x_open handed to SQLite\")]",
            "",
        ),
        CLIPPY_LIB,
        &["disallowed method `std::sync::Arc::from_raw`"],
    ),
    case(
        "an `unsafe` block outside the ffi module",
        "forklite/src/db.rs",
        Plant::Append(
            "\npub(crate) fn planted_unsafe(p: *const u8) -> u8 {\n    // SAFETY: planted.\n    \
             unsafe { *p }\n}\n",
        ),
        CLIPPY_LIB,
        &["usage of an `unsafe` block"],
    ),
    case(
        "an `unsafe` block outside the ffi module, with the lint switched off above it",
        "forklite/src/db.rs",
        Plant::Append(
            "\n#[allow(unsafe_code)]\npub(crate) fn planted_unsafe(p: *const u8) -> u8 {\n    \
             // SAFETY: planted.\n    unsafe { *p }\n}\n",
        ),
        POLICY,
        &[
            "unsafe_is_written_only_in_the_listed_files ... FAILED",
            "the_lint_is_named_only_where_it_is_set ... FAILED",
        ],
    ),
    case(
        "an `unsafe` block with no SAFETY comment",
        "forklite/src/ffi/conn.rs",
        Plant::Append("\npub(crate) fn planted_read(p: *const u8) -> u8 {\n    unsafe { *p }\n}\n"),
        CLIPPY_LIB,
        &["unsafe block missing a safety comment"],
    ),
    case(
        "an `unwrap` in the library",
        "forklite/src/db.rs",
        Plant::Append("\npub(crate) fn planted_unwrap(x: Option<u8>) -> u8 {\n    x.unwrap()\n}\n"),
        CLIPPY_LIB,
        &["used `unwrap()` on an `Option` value"],
    ),
    case(
        "a `println!` in the library",
        "forklite/src/db.rs",
        Plant::Append("\npub(crate) fn planted_print() {\n    println!(\"planted\");\n}\n"),
        CLIPPY_LIB,
        &["use of `println!`"],
    ),
    case(
        "an addition in the page table that can overflow",
        "forklite/src/page_table.rs",
        Plant::Append("\nfn planted_sum(a: u64, b: u64) -> u64 {\n    a + b\n}\n"),
        CLIPPY_LIB,
        &["arithmetic operation that can potentially result in unexpected side-effects"],
    ),
    case(
        "a cast in the page table that can truncate",
        "forklite/src/page_table.rs",
        Plant::Append("\nfn planted_cast(a: u64) -> u32 {\n    a as u32\n}\n"),
        CLIPPY_LIB,
        &["casting `u64` to `u32` may truncate the value"],
    ),
    case(
        "a public function with no documentation",
        "forklite/src/lib.rs",
        Plant::Append("\npub fn planted_undocumented() {}\n"),
        CLIPPY_LIB,
        &["missing documentation for a function"],
    ),
    // The Python extension, held to the same levels.
    case(
        "an `unwrap` in the Python extension",
        "python/src/lib.rs",
        Plant::Append("\npub fn planted_unwrap(x: Option<u8>) -> u8 {\n    x.unwrap()\n}\n"),
        steps::PYTHON_CLIPPY,
        &["used `unwrap()` on an `Option` value", "could not compile `forklite-python`"],
    ),
    case(
        "an `unsafe` block in the Python extension, with the lint switched off above it",
        "python/src/lib.rs",
        Plant::Append(
            "\n#[allow(unsafe_code)]\npub fn planted_unsafe(p: *const u8) -> u8 {\n    \
             // SAFETY: planted.\n    unsafe { *p }\n}\n",
        ),
        POLICY,
        &[
            "unsafe_is_written_only_in_the_listed_files ... FAILED",
            "the_lint_is_named_only_where_it_is_set ... FAILED",
            "python/src/lib.rs: 1",
        ],
    ),
    // The public surface and the format.
    case(
        "a public method of `Db` made private",
        "forklite/src/db.rs",
        Plant::Replace(
            "    pub fn promote(&self, winner: &Snapshot) -> Snapshot {",
            "    fn promote(&self, winner: &Snapshot) -> Snapshot {",
        ),
        BUILD_TESTS,
        &["method `promote` is private"],
    ),
    case(
        "a file that is not formatted",
        "forklite/src/db.rs",
        Plant::Append("\nfn   planted_format( ){}\n"),
        FMT,
        &["Diff in"],
    ),
    // The dependencies.
    case(
        "a dependency taken from a git repository",
        "forklite/Cargo.toml",
        Plant::GitDependency,
        DENY_SOURCES,
        &["source-not-allowed"],
    ),
    case(
        "a dependency the lock file does not have",
        "forklite/Cargo.toml",
        Plant::GitDependency,
        CLIPPY_LIB,
        &["Cargo.lock because --locked was passed"],
    ),
    case(
        "a dependency of the Python extension taken from a git repository",
        "python/Cargo.toml",
        Plant::GitDependency,
        DENY_SOURCES_PYTHON,
        &["source-not-allowed"],
    ),
    // The gate.
    case(
        "a job the gate no longer waits for",
        ".github/workflows/ci.yml",
        Plant::Replace(
            "needs: [verify, msrv, miri, asan, tsan, deny, selftest, python]",
            "needs: [verify, msrv, asan, tsan, deny, selftest, python]",
        ),
        GATE_NEEDS,
        &["the_gate_needs_every_other_job ... FAILED"],
    ),
    // The guard is a workflow of its own, which the gate does not wait for:
    // what a label starts, and what the ruleset requires beside the gate.
    case(
        "a label that runs every job of ci.yml again",
        ".github/workflows/ci.yml",
        Plant::Replace(
            "types: [opened, synchronize, reopened]",
            "types: [opened, synchronize, reopened, labeled, unlabeled]",
        ),
        LABEL_EVENTS,
        &["a_label_starts_the_guard_and_nothing_else ... FAILED"],
    ),
    case(
        "a guard that a label no longer starts",
        ".github/workflows/guard.yml",
        Plant::Replace(
            "types: [opened, synchronize, reopened, labeled, unlabeled]",
            "types: [opened, synchronize, reopened]",
        ),
        LABEL_EVENTS,
        &["a_label_starts_the_guard_and_nothing_else ... FAILED"],
    ),
    case(
        "a guard that a new commit no longer starts",
        ".github/workflows/guard.yml",
        Plant::Replace(
            "types: [opened, synchronize, reopened, labeled, unlabeled]",
            "types: [labeled, unlabeled]",
        ),
        LABEL_EVENTS,
        &["a_label_starts_the_guard_and_nothing_else ... FAILED"],
    ),
    case(
        "a guard that runs from the pull request it judges",
        ".github/workflows/guard.yml",
        Plant::Replace(
            "ref: ${{ github.base_ref }}",
            "ref: ${{ github.event.pull_request.head.sha }}",
        ),
        GUARD_FROM_BASE,
        &["the_guard_runs_from_the_branch_a_pull_request_targets ... FAILED"],
    ),
    case(
        "the guard taken off the checks the ruleset requires",
        ".github/rulesets/main.json",
        Plant::Replace("\"context\": \"guard\"", "\"context\": \"gate\""),
        RULESET_RECORD,
        &["the_ruleset_on_record_requires_the_gate_and_the_guard ... FAILED"],
    ),
    // What a pull request does not wait for and is not marked by.
    case(
        "a macOS wheel built for a pull request again",
        ".github/workflows/wheels.yml",
        Plant::Replace("&& 'macos-arm64' || 'none'", "&& 'none' || 'none'"),
        MACOS_WHEEL,
        &["no_macos_wheel_is_built_for_a_pull_request ... FAILED"],
    ),
    // What a wheel that is kept was tested on, and what the workflow runs.
    case(
        "a wheel kept without a run on the oldest Python",
        ".github/workflows/wheels.yml",
        Plant::Replace("run: cargo xtask python-oldest", "run: cargo xtask verify"),
        OLDEST_PYTHON,
        &["each_wheel_is_tested_on_the_oldest_python_before_it_is_kept ... FAILED"],
    ),
    case(
        "a source distribution kept without being tested",
        ".github/workflows/wheels.yml",
        Plant::Replace("run: cargo xtask python-sdist", "run: cargo xtask verify"),
        SDIST,
        &["the_source_distribution_is_tested_before_it_is_kept ... FAILED"],
    ),
    case(
        "a Linux wheel kept without its tag being read",
        ".github/workflows/wheels.yml",
        Plant::Replace("run: cargo xtask python-tag", "run: cargo xtask verify"),
        WHEEL_TAG_READ,
        &["the_tag_of_each_linux_wheel_is_read_before_it_is_kept ... FAILED"],
    ),
    case(
        "a Linux wheel built in an image held to a tag that can move",
        ".github/workflows/wheels.yml",
        Plant::Replace(
            "manylinux_2_28_x86_64@sha256:bebc4d849e2a03ded5255f6ab2bc20accf34e892eb2f2e5d9d8341acf8836058",
            "manylinux_2_28_x86_64:latest",
        ),
        WHEEL_IMAGE,
        &["the_linux_wheels_are_built_in_an_image_with_the_glibc_they_are_for ... FAILED"],
    ),
    case(
        "a Linux wheel for a newer glibc than it may ask for",
        "xtask/src/python.rs",
        Plant::Replace("if (major, minor) > oldest", "if (major, minor) > (9, 9)"),
        WHEEL_TAG,
        &["a_linux_wheel_that_asks_for_a_newer_glibc_or_names_none_is_refused ... FAILED"],
    ),
    case(
        "an action held to a tag that can move",
        ".github/workflows/wheels.yml",
        Plant::Replace(
            "actions/setup-python@6d4fd22b20465ccc0f7354476588e8df7c9ca0e0",
            "actions/setup-python@v7",
        ),
        ACTIONS,
        &["every_action_is_of_github_and_held_to_a_commit ... FAILED"],
    ),
    case(
        "the library tested on macOS for a pull request again",
        ".github/workflows/weekly.yml",
        Plant::Replace("github.event_name != 'pull_request'", "always()"),
        MACOS_LIBRARY,
        &["the_library_is_tested_on_macos_weekly_and_not_for_a_pull_request ... FAILED"],
    ),
    case(
        "a macOS job that got no runner and is not reported",
        ".github/workflows/weekly.yml",
        Plant::Replace("(failure() || needs.macos.result != 'success')", "failure()"),
        MACOS_LIBRARY,
        &["the_library_is_tested_on_macos_weekly_and_not_for_a_pull_request ... FAILED"],
    ),
    // The one step that is run again, and the one reason it is.
    case(
        "a packed crate that is packed again whatever made it fail",
        "xtask/src/run.rs",
        Plant::Replace(
            "if exit.passed() || !index_did_not_resolve(output) {",
            "if exit.passed() {",
        ),
        PACKING_AGAIN,
        &["packing_is_not_run_again_for_another_reason ... FAILED"],
    ),
    case(
        "a packed crate that is not packed again when the index did not resolve",
        "xtask/src/run.rs",
        Plant::Replace("INDEX_PAUSES.get(again).copied()", "None"),
        PACKING_AGAIN,
        &["packing_is_run_again_when_the_index_did_not_resolve ... FAILED"],
    ),
    // The time limit of a step that runs tests. The first of these waits
    // for the program that hangs to end by itself, which takes 20 seconds.
    case(
        "a step that is waited for past its time limit",
        "xtask/src/run.rs",
        Plant::Replace("Until::from_now(step.limit);", "Until::from_now(None);"),
        TIME_LIMIT_STEP,
        &["a_step_is_held_to_the_limit_it_names ... FAILED"],
    ),
    case(
        "a step ended at its time limit that leaves what it started running",
        "xtask/src/run.rs",
        Plant::Replace("end_descendants(child.id(), log);", "let _ = &log;"),
        TIME_LIMIT_TREE,
        &["ending_a_command_ends_the_processes_it_started ... FAILED"],
    ),
    case(
        "a step that runs tests and names no time limit",
        "xtask/src/steps.rs",
        Plant::Replace("limit: minutes(45),", "limit: None,"),
        TIME_LIMIT_NAMED,
        &["every_step_that_runs_tests_has_a_time_limit_and_no_other_has ... FAILED"],
    ),
    case(
        "a run past a time limit that exits as one whose tests failed",
        "xtask/src/main.rs",
        Plant::Replace(
            "(false, true) => ExitCode::from(run::TIMED_OUT_CODE),",
            "(false, true) => ExitCode::FAILURE,",
        ),
        TIME_LIMIT_EXIT,
        &["a_run_that_timed_out_exits_with_a_code_of_its_own ... FAILED"],
    ),
    case(
        "a check past a time limit that `prove` takes for a failure",
        "xtask/src/prove.rs",
        Plant::Replace("== Some(i32::from(crate::run::TIMED_OUT_CODE))", "== None"),
        TIME_LIMIT_PROVE,
        &["a_check_that_ran_out_of_time_is_an_error_and_not_a_failure ... FAILED"],
    ),
    // What git hands down to what it starts. The first is a command that
    // skips the one place, the second that place letting everything through.
    // The repository the second one's tests write to is one they made.
    case(
        "a program that xtask starts with the variables git hands down",
        "xtask/src/evidence.rs",
        Plant::Replace("process::command(program)", "std::process::Command::new(program)"),
        CLIPPY_XTASK,
        &["disallowed method `std::process::Command::new`"],
    ),
    case(
        "the variables git hands down left in place",
        "xtask/src/process.rs",
        Plant::Replace("command.env_remove(name);", "let _ = name;"),
        GIT_VARIABLES,
        &[
            "the tests wrote to a repository that is not theirs",
            "the_tests_leave_alone_the_repository_that_git_hands_down ... FAILED",
        ],
    ),
    // The guard of pull requests: what waits for the owner.
    case(
        "a workflow edited",
        ".github/workflows/ci.yml",
        Plant::Append("# planted\n"),
        GUARD_PR,
        &["Protected paths touched:", "  .github/workflows/ci.yml"],
    ),
    case(
        "a lint taken off the library",
        "forklite/src/lib.rs",
        Plant::Replace("    clippy::unwrap_used,", ""),
        GUARD_PR,
        &["Protected paths touched:", "  forklite/src/lib.rs"],
    ),
    case(
        "a method taken off the list of forbidden calls",
        "forklite/clippy.toml",
        Plant::Replace("std::thread::sleep", "std::thread::yield_now"),
        GUARD_PR,
        &["Protected paths touched:", "  forklite/clippy.toml"],
    ),
    case(
        "a scenario taken out of the schema-reuse oracle",
        "forklite/tests/schema_reuse.rs",
        Plant::Replace("    (\"16 residual state\", s16_residual_state),", ""),
        GUARD_PR,
        &["Protected paths touched:", "  forklite/tests/schema_reuse.rs"],
    ),
    case(
        "a long run of the oracles cut to one seed",
        "forklite/tests/seeds/mod.rs",
        Plant::Replace("pub const SEEDS: u64 = 64;", "pub const SEEDS: u64 = 1;"),
        GUARD_PR,
        &["Protected paths touched:", "  forklite/tests/seeds/mod.rs"],
    ),
    case(
        "a recorded failure of the page table deleted",
        "forklite/proptest-regressions/page_table.txt",
        Plant::Delete,
        GUARD_PR,
        &["Protected paths touched:", "  forklite/proptest-regressions/page_table.txt"],
    ),
    case(
        "a manifest edited",
        "forklite/Cargo.toml",
        Plant::Append("\n[package.metadata.planted]\nfault = true\n"),
        GUARD_PR,
        &["Protected paths touched:", "  forklite/Cargo.toml"],
    ),
    case(
        "a threshold of the benchmark gate relaxed",
        "bench/gate.toml",
        Plant::Replace("pooled_step_at_least = 2.0", "pooled_step_at_least = 1.0"),
        GUARD_PR,
        &["Protected paths touched:", "  bench/gate.toml"],
    ),
    case(
        "a path taken off the list of protected paths",
        ".github/protected-paths.txt",
        Plant::Replace("forklite/src/lib.rs", "forklite/src/nothing.rs"),
        GUARD_PR,
        &["Protected paths touched:", "  .github/protected-paths.txt"],
    ),
    Case {
        author: "someone-else",
        ..case(
            "a commit that is not the owner's",
            "CHANGELOG.md",
            Plant::Append("\nPlanted.\n"),
            GUARD_PR,
            &["is written by `someone-else`; the owner, `the-owner`, is the only author"],
        )
    },
    Case {
        message: "Plant a fault\n\nCo-authored-by: Someone Else <someone@example.invalid>",
        ..case(
            "a commit that names a second author",
            "CHANGELOG.md",
            Plant::Append("\nPlanted.\n"),
            GUARD_PR,
            &["has a `Co-authored-by` line"],
        )
    },
];

/// The file with the fault in it, `None` when the fault is that the file is
/// gone, or why the case no longer fits the file.
pub fn planted(source: &str, plant: Plant, repository: &str) -> Result<Option<String>, String> {
    let replaced = |find: &str, with: &str| match source.matches(find).count() {
        1 => Ok(Some(source.replacen(find, with, 1))),
        0 => Err(format!("the text to replace is not in the file: `{find}`")),
        n => Err(format!("the text to replace is in the file {n} times: `{find}`")),
    };
    match plant {
        Plant::Append(text) => Ok(Some(format!("{source}{text}"))),
        Plant::Replace(find, with) => replaced(find, with),
        Plant::Delete => Ok(None),
        Plant::GitDependency => {
            let table = "[dependencies]";
            replaced(table, &format!("{table}\nplanted = {{ git = \"{repository}\" }}"))
        }
    }
}

#[derive(Clone, Debug, PartialEq, Eq)]
pub enum Verdict {
    /// The check failed and said what it had to.
    Caught,
    /// The check passed with the fault in the tree.
    Missed,
    /// The check failed without saying this: it may have failed for
    /// something else.
    WrongReason(String),
}

/// What a run of the check on the planted tree shows.
pub fn judge(check_passed: bool, output: &str, says: &[&str]) -> Verdict {
    if check_passed {
        return Verdict::Missed;
    }
    match says.iter().find(|needle| !output.contains(**needle)) {
        Some(missing) => Verdict::WrongReason((*missing).to_string()),
        None => Verdict::Caught,
    }
}

/// Runs git in `dir` as `author`, whatever this machine's own settings say
/// about names and signatures.
fn git(dir: &Path, author: &str, args: &[&str]) -> Result<(), String> {
    let name = format!("user.name={author}");
    let output = process::command("git")
        .args(["-c", name.as_str(), "-c", "user.email=selftest@example.invalid"])
        .args(["-c", "commit.gpgsign=false", "-c", "tag.gpgsign=false"])
        .args(args)
        .current_dir(dir)
        .stdin(Stdio::null())
        .output()
        .map_err(|e| format!("cannot start git: {e}"))?;
    if output.status.success() {
        Ok(())
    } else {
        Err(format!(
            "`git {}` failed in {}: {}",
            args.join(" "),
            dir.display(),
            String::from_utf8_lossy(&output.stderr).trim()
        ))
    }
}

/// An empty directory at `dir`.
fn emptied(dir: &Path) -> Result<(), String> {
    if dir.exists() {
        fs::remove_dir_all(dir).map_err(|e| format!("cannot clear {}: {e}", dir.display()))?;
    }
    fs::create_dir_all(dir).map_err(|e| format!("cannot create {}: {e}", dir.display()))
}

fn written(path: &Path, text: &str) -> Result<(), String> {
    fs::write(path, text).map_err(|e| format!("cannot write {}: {e}", path.display()))
}

/// The copy of the tree the faults are planted in, and what goes with it.
struct Tree {
    dir: PathBuf,
    target: PathBuf,
    logs: PathBuf,
    /// The address of the repository a planted dependency comes from.
    repository: String,
}

impl Tree {
    /// Git's view of the working tree of `root`, as a repository of its own
    /// with one commit.
    fn of(root: &Path, work: &Path) -> Result<Self, String> {
        let planted = work.join("planted");
        let copy = Self {
            dir: work.join("tree"),
            target: work.join("target"),
            logs: work.join("logs"),
            repository: address(&planted),
        };
        emptied(&copy.dir)?;
        emptied(&copy.logs)?;

        // An index of its own: the index of the repository is not touched.
        let index = work.join("index");
        let prefix = format!("--prefix={}/", copy.dir.display());
        for args in [&["add", "--all"][..], &["checkout-index", "--all", "--force", &prefix][..]] {
            let output = process::command("git")
                .args(args)
                .current_dir(root)
                .env("GIT_INDEX_FILE", &index)
                .stdin(Stdio::null())
                .output()
                .map_err(|e| format!("cannot start git: {e}"))?;
            if !output.status.success() {
                return Err(format!(
                    "`git {}` failed: {}",
                    args.join(" "),
                    String::from_utf8_lossy(&output.stderr).trim()
                ));
            }
        }
        git(&copy.dir, OWNER, &["init", "--quiet"])?;
        git(&copy.dir, OWNER, &["add", "--all"])?;
        git(&copy.dir, OWNER, &["commit", "--quiet", "-m", "The tree with nothing planted"])?;
        git(&copy.dir, OWNER, &["tag", SOUND])?;

        // A crate in a repository on this machine, for the dependency that
        // must not come from git.
        emptied(&planted)?;
        emptied(&planted.join("src"))?;
        written(
            &planted.join("Cargo.toml"),
            "[package]\nname = \"planted\"\nversion = \"0.0.0\"\nedition = \"2021\"\n",
        )?;
        written(&planted.join("src").join("lib.rs"), "")?;
        git(&planted, OWNER, &["init", "--quiet"])?;
        git(&planted, OWNER, &["add", "--all"])?;
        git(&planted, OWNER, &["commit", "--quiet", "-m", "A crate to depend on"])?;
        Ok(copy)
    }

    /// Commits the fault of `case` on top of the sound tree. The inner error
    /// is a case that no longer fits its file.
    fn plant(&self, case: &Case) -> Result<Result<(), String>, String> {
        let path = self.dir.join(case.file);
        let source = fs::read_to_string(&path)
            .map_err(|e| format!("cannot read {}: {e}", path.display()))?;
        match planted(&source, case.plant, &self.repository) {
            Err(stale) => return Ok(Err(stale)),
            Ok(Some(broken)) => written(&path, &broken)?,
            Ok(None) => fs::remove_file(&path)
                .map_err(|e| format!("cannot delete {}: {e}", path.display()))?,
        }
        git(&self.dir, case.author, &["add", "--all"])?;
        git(&self.dir, case.author, &["commit", "--quiet", "-m", case.message])?;
        Ok(Ok(()))
    }

    /// Back to the tree with nothing planted.
    fn restore(&self) -> Result<(), String> {
        git(&self.dir, OWNER, &["reset", "--quiet", "--hard", SOUND])?;
        git(&self.dir, OWNER, &["clean", "--quiet", "--force", "-d"])
    }

    /// Runs a check in the copy, as the guard of a pull request from
    /// [`SOUND`] to the planted commit. Returns whether it passed and what
    /// it printed.
    fn check(&self, argv: &[&str], log: &str) -> Result<(bool, String), String> {
        let argv: Vec<String> = argv.iter().map(|word| (*word).to_string()).collect();
        let log = self.logs.join(log);
        let env: [(&str, &OsStr); 5] = [
            ("CARGO_TARGET_DIR", self.target.as_os_str()),
            ("GUARD_BASE", OsStr::new(SOUND)),
            ("GUARD_HEAD", OsStr::new("HEAD")),
            ("GUARD_OWNER", OsStr::new(OWNER)),
            // Empty is unset: no case is approved.
            ("GUARD_APPROVED", OsStr::new("")),
        ];
        let passed = prove::check(&self.dir, &argv, &env, &log)?;
        Ok((passed, fs::read_to_string(&log).unwrap_or_default()))
    }
}

/// A directory as the address of a git repository.
fn address(dir: &Path) -> String {
    let path = dir.display().to_string().replace('\\', "/");
    if path.starts_with('/') { format!("file://{path}") } else { format!("file:///{path}") }
}

/// The last lines of what a check printed.
fn tail(output: &str, lines: usize) -> String {
    let all: Vec<&str> = output.lines().collect();
    all.get(all.len().saturating_sub(lines)..).unwrap_or_default().join("\n")
}

/// Runs the cases whose name contains `filter`, or all of them. Prints one
/// line per case. `Ok(true)` when every one was caught.
pub fn run(root: &Path, filter: Option<&str>) -> Result<bool, String> {
    let cases: Vec<&Case> =
        CASES.iter().filter(|case| filter.is_none_or(|f| case.name.contains(f))).collect();
    if cases.is_empty() {
        return Err("no case has that in its name".to_string());
    }
    let mut checks: Vec<&'static [&'static str]> = Vec::new();
    for case in &cases {
        if !checks.contains(&case.check) {
            checks.push(case.check);
        }
    }
    let copy = Tree::of(root, &root.join("target").join("selftest"))?;

    // The version of cargo-deny that the `deny` command uses, installed the
    // way that command installs it.
    if checks.contains(&DENY_SOURCES) || checks.contains(&DENY_SOURCES_PYTHON) {
        let install = steps::all()
            .into_iter()
            .find_map(|step| match step.action {
                Action::Command { argv, .. } if step.name == "deny-tool" => Some(argv),
                _ => None,
            })
            .ok_or("no step named `deny-tool` installs cargo-deny")?;
        let (passed, output) = copy.check(install, "deny-tool.log")?;
        if !passed {
            return Err(format!("cargo-deny could not be installed:\n{}", tail(&output, 20)));
        }
    }

    // Each check passes on a change that breaks no rule, or it shows nothing.
    copy.plant(&FREE)??;
    for (n, check) in checks.iter().enumerate() {
        let (passed, output) = copy.check(check, &format!("free-{n:02}.log"))?;
        if !passed {
            println!("`{}` fails on {}:", check.join(" "), FREE.name);
            println!("{}", tail(&output, 30));
            return Ok(false);
        }
        println!("passes   `{}`, on {}", check.join(" "), FREE.name);
    }
    copy.restore()?;

    let mut all_caught = true;
    for (n, case) in cases.iter().enumerate() {
        let fits = copy.plant(case)?;
        let verdict = match fits {
            Err(stale) => Err(stale),
            Ok(()) => {
                let (passed, output) = copy.check(case.check, &format!("case-{n:02}.log"))?;
                Ok(judge(passed, &output, case.says))
            }
        };
        copy.restore()?;
        match verdict {
            Ok(Verdict::Caught) => println!("caught   {}", case.name),
            Ok(Verdict::Missed) => {
                all_caught = false;
                println!("MISSED   {}: `{}` passed", case.name, case.check.join(" "));
            }
            Ok(Verdict::WrongReason(missing)) => {
                all_caught = false;
                println!(
                    "MISSED   {}: `{}` failed without saying \"{missing}\"",
                    case.name,
                    case.check.join(" ")
                );
            }
            Err(stale) => {
                all_caught = false;
                println!("STALE    {}: {stale}", case.name);
            }
        }
    }
    println!("logs: {}", copy.logs.strip_prefix(root).unwrap_or(&copy.logs).display());
    Ok(all_caught)
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn appending_adds_at_the_end() {
        assert_eq!(planted("a\n", Plant::Append("b\n"), "").unwrap().unwrap(), "a\nb\n");
    }

    #[test]
    fn replacing_needs_the_text_exactly_once() {
        let once = planted("one two", Plant::Replace("two", "2"), "").unwrap();
        assert_eq!(once.unwrap(), "one 2");
        let none = planted("one two", Plant::Replace("three", "3"), "").unwrap_err();
        assert!(none.contains("is not in the file"), "{none}");
        let twice = planted("two two", Plant::Replace("two", "2"), "").unwrap_err();
        assert!(twice.contains("2 times"), "{twice}");
    }

    #[test]
    fn deleting_leaves_no_file() {
        assert_eq!(planted("a\n", Plant::Delete, "").unwrap(), None);
    }

    #[test]
    fn a_git_dependency_goes_in_the_table_of_dependencies() {
        let manifest = "[package]\n[dependencies]\na = \"1\"\n[dev-dependencies]\nb = \"1\"\n";
        let with = planted(manifest, Plant::GitDependency, "file:///r").unwrap().unwrap();
        assert_eq!(
            with,
            "[package]\n[dependencies]\nplanted = { git = \"file:///r\" }\na = \"1\"\n\
             [dev-dependencies]\nb = \"1\"\n"
        );
        assert!(planted("[package]\n", Plant::GitDependency, "file:///r").is_err());
    }

    #[test]
    fn a_directory_is_addressed_as_a_file_url() {
        assert_eq!(address(Path::new("/home/a/planted")), "file:///home/a/planted");
        assert_eq!(address(Path::new("C:\\a\\planted")), "file:///C:/a/planted");
    }

    #[test]
    fn a_check_that_passes_missed_the_fault() {
        assert_eq!(judge(true, "error: the fault", &["the fault"]), Verdict::Missed);
    }

    #[test]
    fn a_check_that_fails_for_something_else_did_not_catch_it() {
        assert_eq!(
            judge(false, "error: another thing", &["the fault"]),
            Verdict::WrongReason("the fault".to_string())
        );
        // All of what it has to say, not some of it.
        assert_eq!(
            judge(false, "error: one", &["one", "two"]),
            Verdict::WrongReason("two".to_string())
        );
    }

    #[test]
    fn a_check_that_fails_and_names_the_fault_caught_it() {
        assert_eq!(judge(false, "error: one\nerror: two", &["one", "two"]), Verdict::Caught);
    }

    #[test]
    fn the_tail_is_the_last_lines() {
        assert_eq!(tail("a\nb\nc", 2), "b\nc");
        assert_eq!(tail("a", 2), "a");
        assert_eq!(tail("", 2), "");
    }

    /// The repository, one level above this crate's manifest.
    fn root() -> PathBuf {
        Path::new(env!("CARGO_MANIFEST_DIR")).parent().unwrap().to_path_buf()
    }

    #[test]
    fn every_case_still_fits_its_file() {
        for case in CASES.iter().chain([&FREE]) {
            let path = root().join(case.file);
            let source = fs::read_to_string(&path)
                .unwrap_or_else(|e| panic!("{}: cannot read {}: {e}", case.name, case.file));
            if let Err(stale) = planted(&source, case.plant, "file:///planted") {
                panic!("{}: {stale}", case.name);
            }
        }
    }

    #[test]
    fn every_case_names_a_check_and_what_it_says() {
        for case in CASES {
            assert!(!case.check.is_empty(), "{}: no check", case.name);
            assert!(!case.says.is_empty(), "{}: nothing the check has to say", case.name);
        }
    }

    #[test]
    fn case_names_are_distinct() {
        for (n, case) in CASES.iter().enumerate() {
            assert!(
                CASES.iter().skip(n + 1).all(|other| other.name != case.name),
                "two cases are named `{}`",
                case.name
            );
        }
    }

    #[test]
    fn the_change_that_breaks_no_rule_is_in_no_protected_path() {
        let list = fs::read_to_string(root().join(crate::guard_pr::LIST)).unwrap();
        let patterns = crate::guard_pr::patterns(&list);
        let touched = crate::guard_pr::protected(&patterns, &[FREE.file.to_string()]);
        assert!(touched.is_empty(), "{touched:?}");
    }

    #[test]
    fn every_forbidden_method_has_a_planted_call() {
        // One line of `forklite/clippy.toml` per forbidden method, and each
        // must be among what a case requires the lint to say.
        let config = fs::read_to_string(root().join("forklite/clippy.toml")).unwrap();
        let said: Vec<&str> = CASES.iter().flat_map(|case| case.says.iter().copied()).collect();
        let mut methods = 0;
        for line in config.lines() {
            let Some(rest) = line.trim().strip_prefix("{ path = \"") else {
                continue;
            };
            let method = rest.split('"').next().unwrap();
            methods += 1;
            let wanted = format!("disallowed method `{method}`");
            assert!(said.contains(&wanted.as_str()), "no case plants a call of `{method}`");
        }
        assert!(methods > 20, "found only {methods} forbidden methods in clippy.toml");
    }
}
