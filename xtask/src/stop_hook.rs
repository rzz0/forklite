//! The hook that runs when an agent is about to end its turn.
//!
//! A turn that changed the tree should not end on a red one without the agent
//! being told, and a turn that changed nothing should cost nothing. So the
//! hook asks git which tree would be recorded if everything not ignored were
//! committed now, and runs the quick verification only when that tree is not
//! the one the last green run saw.
//!
//! It tells the agent once. When the agent stops again after being told, the
//! hook lets it: the agent may have a reason, and must say it. The hook
//! informs; what merges is decided by CI.

use std::fs;
use std::path::{Path, PathBuf};
use std::process::{Command, Stdio};

/// How many lines of the verification's output the agent is shown.
const SHOWN_LINES: usize = 60;

/// One run of the quick verification.
pub struct Run {
    pub passed: bool,
    pub output: String,
}

#[derive(Debug, PartialEq, Eq)]
pub enum Decision {
    /// The agent is already continuing because this hook told it to.
    AlreadyTold,
    /// The tree is the one the last green run saw. Nothing ran.
    Unchanged,
    /// The verification ran and passed.
    Green,
    /// The verification ran and failed. The text is what the agent is told.
    Red(String),
}

impl Decision {
    /// The reason the turn may not end yet, when there is one.
    pub fn blocks(&self) -> Option<&str> {
        match self {
            Decision::Red(reason) => Some(reason),
            _ => None,
        }
    }
}

/// Decides whether the turn may end. `run` is called only when the answer
/// depends on it.
pub fn decide(
    already_told: bool,
    tree: Option<&str>,
    last_green: Option<&str>,
    run: impl FnOnce() -> Run,
) -> Decision {
    if already_told {
        return Decision::AlreadyTold;
    }
    // A tree that could not be read is never taken as unchanged.
    if tree.is_some() && tree == last_green {
        return Decision::Unchanged;
    }
    let run = run();
    if run.passed { Decision::Green } else { Decision::Red(reason(&run.output)) }
}

fn reason(output: &str) -> String {
    format!(
        "`cargo xtask verify` fails on the tree as it is now. Fix what it reports, or end the \
         turn by saying that the tree is red and why. Its output ends with:\n\n{}",
        crate::evidence::tail(output, SHOWN_LINES)
    )
}

fn state_dir(root: &Path) -> PathBuf {
    root.join("target").join("verify")
}

/// The tree git would record if every file it does not ignore were committed
/// now, tracked or not. It is built in an index of its own, kept between
/// calls so that unchanged files are not read again, and the index of the
/// repository is not touched. The contents of changed files are written to
/// git's object store, where they stay unreachable until git prunes them.
pub fn tree(root: &Path) -> Option<String> {
    let dir = state_dir(root);
    fs::create_dir_all(&dir).ok()?;
    let index = dir.join("stop-index");
    let git = |args: &[&str]| -> Option<String> {
        let output = Command::new("git")
            .args(args)
            .current_dir(root)
            .env("GIT_INDEX_FILE", &index)
            .stdin(Stdio::null())
            .stderr(Stdio::null())
            .output()
            .ok()?;
        output.status.success().then(|| String::from_utf8_lossy(&output.stdout).trim().to_string())
    };
    git(&["add", "--all"])?;
    git(&["write-tree"]).filter(|tree| !tree.is_empty())
}

fn marker(root: &Path) -> PathBuf {
    state_dir(root).join("last-green")
}

/// The tree the last green verification saw, if there was one.
pub fn last_green(root: &Path) -> Option<String> {
    let text = fs::read_to_string(marker(root)).ok()?;
    Some(text.trim().to_string()).filter(|tree| !tree.is_empty())
}

/// Records what a verification of `tree` found. A red run, or one whose tree
/// could not be read, forgets the last green tree: after it nothing is known
/// to be green.
pub fn record(root: &Path, tree: Option<&str>, passed: bool) {
    let marker = marker(root);
    let written = match tree {
        Some(tree) if passed => fs::write(&marker, format!("{tree}\n")).is_ok(),
        _ => false,
    };
    if !written {
        // If neither the write nor the removal works, an old marker could
        // name this tree as green; `tree` being unreadable makes that moot,
        // and a failed write to `target/` will fail the next run louder.
        let _ = fs::remove_file(&marker);
    }
}

/// Runs the quick verification as a process of its own, so that its output is
/// captured and not printed by the hook. That process records the tree.
pub fn run_verify(root: &Path) -> Run {
    let failed = |why: String| Run { passed: false, output: why };
    let program = match std::env::current_exe() {
        Ok(program) => program,
        Err(e) => return failed(format!("the stop hook cannot find its own program: {e}")),
    };
    match Command::new(program).arg("verify").current_dir(root).stdin(Stdio::null()).output() {
        Ok(output) => Run {
            passed: output.status.success(),
            output: format!(
                "{}{}",
                String::from_utf8_lossy(&output.stdout),
                String::from_utf8_lossy(&output.stderr)
            ),
        },
        Err(e) => failed(format!("the stop hook cannot start the verification: {e}")),
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use std::time::{SystemTime, UNIX_EPOCH};

    fn must_not_run() -> Run {
        panic!("the verification must not run here")
    }

    fn green() -> Run {
        Run { passed: true, output: "PASSED: 4 of 4 steps".to_string() }
    }

    #[test]
    fn an_agent_already_told_is_let_go_without_a_run() {
        assert_eq!(decide(true, Some("a"), Some("b"), must_not_run), Decision::AlreadyTold);
        assert_eq!(decide(true, None, None, must_not_run), Decision::AlreadyTold);
    }

    #[test]
    fn an_unchanged_tree_costs_no_run() {
        assert_eq!(decide(false, Some("a"), Some("a"), must_not_run), Decision::Unchanged);
    }

    #[test]
    fn a_changed_tree_is_verified() {
        assert_eq!(decide(false, Some("b"), Some("a"), green), Decision::Green);
        assert_eq!(decide(false, Some("b"), None, green), Decision::Green);
        // Not knowing the tree is not the same as knowing it is unchanged.
        assert_eq!(decide(false, None, None, green), Decision::Green);
    }

    #[test]
    fn a_red_tree_blocks_with_the_end_of_the_output() {
        let output: String = (1..=200).map(|n| format!("line {n}\n")).collect();
        let decision =
            decide(false, Some("b"), Some("a"), || Run { passed: false, output: output.clone() });
        let reason = decision.blocks().expect("a red run blocks");
        assert!(reason.contains("cargo xtask verify"));
        assert!(reason.ends_with("line 200"));
        assert!(reason.contains("line 141\n") && !reason.contains("line 140\n"));
        for allowed in [Decision::AlreadyTold, Decision::Unchanged, Decision::Green] {
            assert_eq!(allowed.blocks(), None);
        }
    }

    /// A directory of its own under the system's temporary one.
    fn scratch(name: &str) -> PathBuf {
        let nanos = SystemTime::now().duration_since(UNIX_EPOCH).unwrap().as_nanos();
        let dir = std::env::temp_dir().join(format!("xtask-{name}-{}-{nanos}", std::process::id()));
        fs::create_dir_all(&dir).unwrap();
        dir
    }

    #[test]
    fn the_last_green_tree_is_kept_until_a_red_run() {
        let root = scratch("marker");
        assert_eq!(last_green(&root), None);
        fs::create_dir_all(state_dir(&root)).unwrap();
        record(&root, Some("abc"), true);
        assert_eq!(last_green(&root).as_deref(), Some("abc"));
        record(&root, Some("def"), false);
        assert_eq!(last_green(&root), None);
        record(&root, Some("abc"), true);
        record(&root, None, true);
        assert_eq!(last_green(&root), None);
        fs::remove_dir_all(&root).unwrap();
    }

    #[test]
    fn the_tree_follows_the_files_git_does_not_ignore() {
        let root = scratch("tree");
        let git = Command::new("git").args(["init", "--quiet"]).current_dir(&root).status();
        assert!(git.unwrap().success(), "git init");
        fs::write(root.join(".gitignore"), "/target\n*.log\n").unwrap();
        fs::write(root.join("a.txt"), "one\n").unwrap();
        let first = tree(&root).expect("a tree");
        assert_eq!(tree(&root).as_deref(), Some(first.as_str()), "the same files, the same tree");

        fs::write(root.join("a.txt"), "two\n").unwrap();
        let edited = tree(&root).expect("a tree");
        assert_ne!(edited, first, "an edit");
        fs::write(root.join("a.txt"), "one\n").unwrap();
        assert_eq!(tree(&root).as_deref(), Some(first.as_str()), "the edit undone");

        fs::write(root.join("new.txt"), "x\n").unwrap();
        assert_ne!(tree(&root).unwrap(), first, "a file git does not track yet");
        fs::remove_file(root.join("new.txt")).unwrap();
        assert_eq!(tree(&root).as_deref(), Some(first.as_str()), "the new file removed");

        fs::write(root.join("build.log"), "x\n").unwrap();
        assert_eq!(tree(&root).as_deref(), Some(first.as_str()), "an ignored file");
        fs::remove_dir_all(&root).unwrap();
    }

    #[test]
    fn outside_a_repository_there_is_no_tree() {
        let root = scratch("no-repo");
        // The temporary directory could itself sit inside a repository.
        let inside = Command::new("git")
            .args(["rev-parse", "--is-inside-work-tree"])
            .current_dir(&root)
            .stderr(Stdio::null())
            .output()
            .is_ok_and(|output| output.status.success());
        if !inside {
            assert_eq!(tree(&root), None);
        }
        fs::remove_dir_all(&root).unwrap();
    }
}
