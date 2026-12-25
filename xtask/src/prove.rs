//! `cargo xtask prove`: a check fails without the change it is for, and
//! passes with it.
//!
//! A new test or lint that has only ever been seen to pass has shown nothing:
//! it may pass because the code is right, or because it checks nothing. This
//! command runs the check twice. Once on a copy of the working tree in which
//! the paths that hold the fix are as they were at a base commit, where it
//! must fail. Once on the working tree as it is, where it must pass.
//!
//! ```text
//! cargo xtask prove --without forklite/src/page_table.rs -- \
//!     cargo test -p forklite --lib a_write_whose_end_overflows
//! ```
//!
//! The copy is made from git's view of the working tree, untracked files
//! included and ignored ones left out, under `target/prove/tree`. Its build
//! output goes to `target/prove/target`, which is kept between runs.

use crate::process;
use std::ffi::OsStr;
use std::fs::{self, File};
use std::path::{Path, PathBuf};
use std::process::Stdio;

pub const USAGE: &str = "\
usage: cargo xtask prove [--base <commit>] --without <path>... -- <program> [<argument>...]

  --without <path>   a path that holds the fix; may be given more than once
  --base <commit>    where those paths are taken from for the first run (default: HEAD)
  -- <program> ...   the check: it must fail without the fix and pass with it

A check that exits with 124, as `cargo xtask verify` does when a step ran past
its time limit and as `timeout` does, was cut short: it proves nothing.";

/// What the command line asked for.
#[derive(Debug, PartialEq, Eq)]
pub struct Request {
    /// The paths that hold the fix, relative to the repository.
    pub without: Vec<String>,
    /// The commit those paths are taken from for the run without the fix.
    pub base: String,
    /// The check: a program and its arguments.
    pub check: Vec<String>,
}

pub fn parse(args: &[&str]) -> Result<Request, String> {
    let mut without = Vec::new();
    let mut base = "HEAD".to_string();
    let mut rest = args.iter();
    let check: Vec<String> = loop {
        match rest.next().copied() {
            Some("--without") => match rest.next() {
                Some(path) if !path.starts_with('-') => without.push((*path).to_string()),
                _ => return Err("`--without` needs a path".to_string()),
            },
            Some("--base") => match rest.next() {
                Some(commit) if !commit.starts_with('-') => base = (*commit).to_string(),
                _ => return Err("`--base` needs a commit".to_string()),
            },
            Some("--") => break rest.map(|word| (*word).to_string()).collect(),
            Some(other) => return Err(format!("unexpected `{other}` before `--`")),
            None => return Err("no `--` and no check after it".to_string()),
        }
    };
    if without.is_empty() {
        return Err("no `--without <path>`: say which paths hold the fix".to_string());
    }
    if check.is_empty() {
        return Err("no check after `--`".to_string());
    }
    Ok(Request { without, base, check })
}

/// How the two runs ended.
#[derive(Debug, PartialEq, Eq)]
pub enum Verdict {
    /// It failed without the fix and passed with it.
    Proved,
    /// It passed without the fix: it does not detect what the fix is for.
    PassesWithoutTheFix,
    /// It failed with the fix: the tree is red, whatever the first run did.
    FailsWithTheFix,
}

impl Verdict {
    pub fn of(without_passed: bool, with_passed: bool) -> Verdict {
        match (without_passed, with_passed) {
            (_, false) => Verdict::FailsWithTheFix,
            (true, true) => Verdict::PassesWithoutTheFix,
            (false, true) => Verdict::Proved,
        }
    }

    pub fn line(&self) -> &'static str {
        match self {
            Verdict::Proved => "PROVED: the check fails without the fix and passes with it",
            Verdict::PassesWithoutTheFix => {
                "NOT PROVED: the check passes without the fix, so it does not detect the fault"
            }
            Verdict::FailsWithTheFix => "NOT PROVED: the check fails on the tree as it is",
        }
    }
}

/// What a run of `prove` leaves behind.
pub struct Outcome {
    pub verdict: Verdict,
    /// The output of the check without the fix, and with it.
    pub without_log: PathBuf,
    pub with_log: PathBuf,
}

/// Runs the check of `request` twice and says what the two runs show. `Err`
/// is a run that could not be made, which proves nothing.
pub fn run(root: &Path, request: &Request) -> Result<Outcome, String> {
    let work = root.join("target").join("prove");
    let copy = work.join("tree");
    if copy.exists() {
        fs::remove_dir_all(&copy).map_err(|e| format!("cannot clear {}: {e}", copy.display()))?;
    }
    fs::create_dir_all(&copy).map_err(|e| format!("cannot create {}: {e}", copy.display()))?;

    // An index of its own: the index of the repository is not touched.
    let index = work.join("index");
    let git = |args: &[&str]| -> Result<String, String> {
        let output = process::command("git")
            .args(args)
            .current_dir(root)
            .env("GIT_INDEX_FILE", &index)
            .stdin(Stdio::null())
            .output()
            .map_err(|e| format!("cannot start git: {e}"))?;
        if output.status.success() {
            Ok(String::from_utf8_lossy(&output.stdout).trim().to_string())
        } else {
            Err(format!(
                "`git {}` failed: {}",
                args.join(" "),
                String::from_utf8_lossy(&output.stderr).trim()
            ))
        }
    };

    // The working tree as git would commit it, then the same with the paths
    // of the fix as they are at the base. A path the base does not have
    // leaves the copy.
    git(&["add", "--all"])?;
    let with_fix = git(&["write-tree"])?;
    let mut reset = vec!["reset", "--quiet", request.base.as_str(), "--"];
    reset.extend(request.without.iter().map(String::as_str));
    git(&reset)?;
    let without_fix = git(&["write-tree"])?;
    if with_fix == without_fix {
        return Err(format!(
            "the paths given are the same in the working tree and at `{}`: there is no fix to \
             take away",
            request.base
        ));
    }
    let prefix = format!("--prefix={}/", copy.display());
    git(&["checkout-index", "--all", "--force", &prefix])?;

    let without_log = work.join("without-the-fix.log");
    let with_log = work.join("with-the-fix.log");
    let target = work.join("target");
    let in_its_own_target = [("CARGO_TARGET_DIR", target.as_os_str())];
    let without_passed = check(&copy, &request.check, &in_its_own_target, &without_log)?;
    let with_passed = check(root, &request.check, &[], &with_log)?;
    Ok(Outcome { verdict: Verdict::of(without_passed, with_passed), without_log, with_log })
}

/// Runs the check in `dir` with both streams in `log`. `Ok(true)` is exit
/// code 0. A check that could not be started is an error, not a failure:
/// "the program is not installed" must not count as red.
///
/// Nor must "it was ended for its time". Exit code 124 is how `cargo xtask
/// verify` ends when a step ran past its limit, and how `timeout` of the GNU
/// tools ends when the program it runs did. Without the fix that would read
/// as the failure the fix is for, when the machine was slow or the check hung
/// for another reason; so it is an error on either side.
pub fn check(
    dir: &Path,
    argv: &[String],
    env: &[(&str, &OsStr)],
    log: &Path,
) -> Result<bool, String> {
    let (program, args) = argv.split_first().ok_or("no check to run")?;
    let out = File::create(log).map_err(|e| format!("cannot create {}: {e}", log.display()))?;
    let err = out.try_clone().map_err(|e| format!("cannot share {}: {e}", log.display()))?;
    let mut child = process::command(program);
    child.args(args).current_dir(dir).stdin(Stdio::null()).stdout(out).stderr(err);
    child.envs(env.iter().copied());
    let status = child.status().map_err(|e| format!("cannot start `{program}`: {e}"))?;
    if status.code() == Some(i32::from(crate::run::TIMED_OUT_CODE)) {
        return Err(format!(
            "`{program}` exited with {}: it was ended at a time limit, or a step of the \
             verification it ran was. A run that was cut short has shown neither that the check \
             fails nor that it passes. Its output is in {}",
            crate::run::TIMED_OUT_CODE,
            log.display()
        ));
    }
    Ok(status.success())
}

/// The last lines of a log, for the report.
pub fn tail(log: &Path, lines: usize) -> String {
    let text = fs::read_to_string(log).unwrap_or_default();
    let all: Vec<&str> = text.lines().collect();
    all[all.len().saturating_sub(lines)..].join("\n")
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::scratch;

    fn request(args: &[&str]) -> Request {
        parse(args).unwrap()
    }

    #[test]
    fn the_command_line_names_the_fix_and_the_check() {
        assert_eq!(
            request(&["--without", "a.rs", "--without", "b/", "--", "cargo", "test", "--", "x"]),
            Request {
                without: vec!["a.rs".to_string(), "b/".to_string()],
                base: "HEAD".to_string(),
                // Everything after the first `--` is the check, a second
                // `--` included.
                check: ["cargo", "test", "--", "x"].map(str::to_string).to_vec(),
            }
        );
        assert_eq!(request(&["--base", "main", "--without", "a", "--", "true"]).base, "main");
    }

    #[test]
    fn a_command_line_that_names_no_fix_or_no_check_is_refused() {
        for bad in [
            &[][..],
            &["--", "cargo", "test"],
            &["--without", "a.rs"],
            &["--without", "a.rs", "--"],
            &["--without", "--", "cargo"],
            &["--without"],
            &["--base", "--without", "a", "--", "x"],
            &["a.rs", "--", "cargo", "test"],
            &["--without", "a.rs", "cargo", "test"],
        ] {
            assert!(parse(bad).is_err(), "{bad:?}");
        }
    }

    #[test]
    fn only_red_then_green_is_proof() {
        assert_eq!(Verdict::of(false, true), Verdict::Proved);
        assert_eq!(Verdict::of(true, true), Verdict::PassesWithoutTheFix);
        assert_eq!(Verdict::of(false, false), Verdict::FailsWithTheFix);
        assert_eq!(Verdict::of(true, false), Verdict::FailsWithTheFix);
        for verdict in [Verdict::PassesWithoutTheFix, Verdict::FailsWithTheFix] {
            assert!(verdict.line().starts_with("NOT PROVED"));
        }
        assert!(Verdict::Proved.line().starts_with("PROVED"));
    }

    /// A repository with one commit: `code.txt` says "broken", and a check
    /// file exists. The working tree then fixes the code, and adds a file
    /// that is not committed.
    fn repository(name: &str) -> PathBuf {
        let root = scratch::dir(name);
        let git = |args: &[&str]| {
            let status = process::command("git")
                .args(args)
                .current_dir(&root)
                .stdout(Stdio::null())
                .stderr(Stdio::null())
                .status()
                .unwrap();
            assert!(status.success(), "git {args:?}");
        };
        git(&["init", "--quiet"]);
        git(&["config", "user.name", "test"]);
        git(&["config", "user.email", "test@example.invalid"]);
        git(&["config", "commit.gpgsign", "false"]);
        fs::write(root.join("code.txt"), "broken\n").unwrap();
        fs::write(root.join(".gitignore"), "target/\n").unwrap();
        git(&["add", "--all"]);
        git(&["commit", "--quiet", "-m", "start"]);
        fs::write(root.join("code.txt"), "fixed\n").unwrap();
        fs::write(root.join("new.txt"), "fixed too\n").unwrap();
        root
    }

    /// A check that passes when `file` holds the word "fixed". `git grep`
    /// is the one program every machine that runs these tests has.
    fn holds_fixed(file: &str) -> Vec<&str> {
        vec!["--", "git", "grep", "--no-index", "--quiet", "fixed", "--", file]
    }

    fn prove<'a>(
        root: &Path,
        mut args: Vec<&'a str>,
        check: Vec<&'a str>,
    ) -> Result<Outcome, String> {
        args.extend(check);
        run(root, &request(&args))
    }

    #[test]
    fn a_check_that_needs_the_fix_is_proved() {
        let root = repository("prove-proved");
        let outcome = prove(&root, vec!["--without", "code.txt"], holds_fixed("code.txt")).unwrap();
        assert_eq!(outcome.verdict, Verdict::Proved);
        // The copy has the code of the base and the rest of the working
        // tree, the file that is not committed included.
        let copy = root.join("target").join("prove").join("tree");
        assert_eq!(fs::read_to_string(copy.join("code.txt")).unwrap().trim(), "broken");
        assert_eq!(fs::read_to_string(copy.join("new.txt")).unwrap().trim(), "fixed too");
        // The working tree and the index of the repository are as they were.
        assert_eq!(fs::read_to_string(root.join("code.txt")).unwrap().trim(), "fixed");
        let staged = process::command("git")
            .args(["diff", "--cached", "--name-only"])
            .current_dir(&root)
            .output()
            .unwrap();
        assert!(staged.stdout.is_empty(), "the index of the repository was touched");
        fs::remove_dir_all(&root).unwrap();
    }

    #[test]
    fn a_fix_that_is_a_new_file_is_taken_away() {
        let root = repository("prove-new-file");
        let outcome = prove(&root, vec!["--without", "new.txt"], holds_fixed("new.txt")).unwrap();
        assert_eq!(outcome.verdict, Verdict::Proved);
        assert!(!root.join("target").join("prove").join("tree").join("new.txt").exists());
        fs::remove_dir_all(&root).unwrap();
    }

    #[test]
    fn a_check_that_passes_without_the_fix_proves_nothing() {
        let root = repository("prove-blind");
        // The fix named is `code.txt`, and the check looks at another file.
        let outcome = prove(&root, vec!["--without", "code.txt"], holds_fixed("new.txt")).unwrap();
        assert_eq!(outcome.verdict, Verdict::PassesWithoutTheFix);
        fs::remove_dir_all(&root).unwrap();
    }

    #[test]
    fn a_check_that_fails_with_the_fix_proves_nothing() {
        let root = repository("prove-red");
        let check = vec!["--", "git", "grep", "--no-index", "--quiet", "absent", "--", "code.txt"];
        let outcome = prove(&root, vec!["--without", "code.txt"], check).unwrap();
        assert_eq!(outcome.verdict, Verdict::FailsWithTheFix);
        fs::remove_dir_all(&root).unwrap();
    }

    #[test]
    fn a_run_that_cannot_be_made_is_an_error_and_not_a_failure() {
        let root = repository("prove-errors");
        // A path that does not differ from the base holds no fix.
        let why = prove(&root, vec!["--without", ".gitignore"], holds_fixed("code.txt"))
            .err()
            .expect("no fix to take away");
        assert!(why.contains("no fix to take away"), "{why}");
        // A program that is not there has not failed the check.
        let why = prove(
            &root,
            vec!["--without", "code.txt"],
            vec!["--", "a-program-that-does-not-exist-anywhere"],
        )
        .err()
        .expect("cannot start");
        assert!(why.contains("cannot start"), "{why}");
        // A base that is not a commit.
        let why = prove(
            &root,
            vec!["--base", "no-such-commit", "--without", "code.txt"],
            holds_fixed("code.txt"),
        )
        .err()
        .expect("unknown base");
        assert!(why.contains("git reset"), "{why}");
        fs::remove_dir_all(&root).unwrap();
    }

    /// A check that exits as a run does when it was ended at a time limit.
    /// Git runs an alias that starts with `!` in a shell, on Windows too.
    const OUT_OF_TIME: [&str; 5] =
        ["--", "git", "-c", "alias.out-of-time=!exit 124", "out-of-time"];

    /// Without the fix a check that timed out would read as the red run the
    /// proof needs. It is a run that could not be made, on either side.
    #[test]
    fn a_check_that_ran_out_of_time_is_an_error_and_not_a_failure() {
        let root = repository("prove-out-of-time");
        let why = prove(&root, vec!["--without", "code.txt"], OUT_OF_TIME.to_vec())
            .err()
            .expect("a check that timed out proves nothing");
        assert!(why.contains("exited with 124") && why.contains("time limit"), "{why}");
        assert!(why.contains("without-the-fix.log"), "{why}");

        // The same from `check` itself, which is told from a plain failure
        // and from a pass.
        let log = root.join("log");
        let words = |argv: &[&str]| argv.iter().map(|word| (*word).to_string()).collect::<Vec<_>>();
        assert!(check(&root, &words(&OUT_OF_TIME[1..]), &[], &log).is_err());
        let failed = ["git", "-c", "alias.red=!exit 1", "red"];
        assert_eq!(check(&root, &words(&failed), &[], &log), Ok(false));
        assert_eq!(check(&root, &words(&["git", "--version"]), &[], &log), Ok(true));
        fs::remove_dir_all(&root).unwrap();
    }

    #[test]
    fn the_tail_is_the_end_of_the_log() {
        let dir = scratch::dir("prove-tail");
        let log = dir.join("log");
        fs::write(&log, "one\ntwo\nthree\n").unwrap();
        assert_eq!(tail(&log, 2), "two\nthree");
        assert_eq!(tail(&log, 9), "one\ntwo\nthree");
        assert_eq!(tail(&dir.join("absent"), 2), "");
        fs::remove_dir_all(&dir).unwrap();
    }
}
