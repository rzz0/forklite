//! The one place that makes a command for another program.
//!
//! Git hands variables of its own to what it starts: a hook, the command of
//! `git rebase --exec`, an alias. With `GIT_DIR` among them, git works on the
//! repository it names and not on the one of the directory it runs in. The
//! tests of this crate make repositories in scratch directories, and started
//! that way they wrote the settings and the commits of those into the
//! repository of the person who had started them.
//!
//! So a program started from here is given none of those variables, whatever
//! this program was given, and the directory alone says which repository it
//! works on. It holds for every program and not for git alone: `cargo test`
//! starts tests, and those start git. A caller that needs one of the
//! variables, as an index of its own, sets it on the command it gets.
//!
//! `clippy.toml` of this crate forbids `Command::new` anywhere else.

use std::ffi::OsStr;
use std::process::Command;

/// The variables a program is started without.
///
/// The variables that say where git finds a person's settings, how it reaches
/// a network or what it traces are left: they name no repository, and
/// somebody has set them for every command.
const NOT_HANDED_DOWN: &[&str] = &[
    // What `git rev-parse --local-env-vars` lists: a repository, its parts,
    // and the settings given to one command with `git -c`. A test holds this
    // to the git of the machine.
    "GIT_ALTERNATE_OBJECT_DIRECTORIES",
    "GIT_CONFIG",
    "GIT_CONFIG_PARAMETERS",
    "GIT_CONFIG_COUNT",
    "GIT_OBJECT_DIRECTORY",
    "GIT_DIR",
    "GIT_WORK_TREE",
    "GIT_IMPLICIT_WORK_TREE",
    "GIT_GRAFT_FILE",
    "GIT_INDEX_FILE",
    "GIT_NO_REPLACE_OBJECTS",
    "GIT_REPLACE_REF_BASE",
    "GIT_PREFIX",
    "GIT_SHALLOW_FILE",
    "GIT_COMMON_DIR",
    // In that list up to git 2.39, which is still in use.
    "GIT_INTERNAL_SUPER_PREFIX",
    // Not in that list. It says where the branches are, and may name those of
    // another repository.
    "GIT_REFERENCE_BACKEND",
    // Who a commit is by. They win over `user.name`, with which the tests and
    // the self-test say whose the commits of their repositories are.
    "GIT_AUTHOR_NAME",
    "GIT_AUTHOR_EMAIL",
    "GIT_AUTHOR_DATE",
    "GIT_COMMITTER_NAME",
    "GIT_COMMITTER_EMAIL",
    "GIT_COMMITTER_DATE",
];

/// A command that runs `program`, without the variables git hands down.
#[expect(clippy::disallowed_methods, reason = "the one place that takes the variables away")]
pub fn command(program: impl AsRef<OsStr>) -> Command {
    let mut command = Command::new(program);
    for name in NOT_HANDED_DOWN {
        command.env_remove(name);
    }
    command
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::scratch;
    use std::collections::BTreeMap;
    use std::fs;
    use std::path::{Path, PathBuf};

    /// Git runs in `dir` and succeeds. Returns what it printed.
    fn git(dir: &Path, args: &[&str]) -> String {
        let output = command("git").args(args).current_dir(dir).output().unwrap();
        assert!(output.status.success(), "git {args:?}: {output:?}");
        String::from_utf8_lossy(&output.stdout).into_owned()
    }

    /// Every file below `dir`, those of git included, with its contents.
    fn files(dir: &Path) -> BTreeMap<PathBuf, Vec<u8>> {
        let mut found = BTreeMap::new();
        for entry in fs::read_dir(dir).unwrap() {
            let path = entry.unwrap().path();
            if path.is_dir() {
                found.extend(files(&path));
            } else {
                let contents = fs::read(&path).unwrap();
                found.insert(path, contents);
            }
        }
        found
    }

    /// The tests of this crate, run again as git would start them, with
    /// variables that name a repository none of them made. That repository is
    /// one this test made for it: a failure here must not cost anybody theirs.
    #[test]
    fn the_tests_leave_alone_the_repository_that_git_hands_down() {
        let root = scratch::dir("bystander");
        git(&root, &["init", "--quiet"]);
        fs::write(root.join("a.txt"), "one\n").unwrap();
        git(&root, &["add", "--all"]);
        let who = ["-c", "user.name=bystander", "-c", "user.email=bystander@example.invalid"];
        let commit = ["-c", "commit.gpgsign=false", "commit", "--quiet", "-m", "start"];
        git(&root, &[&who[..], &commit[..]].concat());
        let before = files(&root);

        let own = root.join(".git");
        let output = command(std::env::current_exe().unwrap())
            // Not this test, which would start itself, nor those of `run`,
            // which make no repository and are held to the clock.
            .args(["--skip", "process::tests::", "--skip", "run::tests::"])
            .env("GIT_DIR", &own)
            .env("GIT_COMMON_DIR", &own)
            .env("GIT_WORK_TREE", &root)
            .env("GIT_INDEX_FILE", own.join("index"))
            .env("GIT_OBJECT_DIRECTORY", own.join("objects"))
            .env("GIT_PREFIX", "")
            .env("GIT_CONFIG_PARAMETERS", "'core.bare'='true'")
            .env("GIT_AUTHOR_NAME", "bystander")
            .env("GIT_AUTHOR_EMAIL", "bystander@example.invalid")
            .env("GIT_COMMITTER_NAME", "bystander")
            .env("GIT_COMMITTER_EMAIL", "bystander@example.invalid")
            .output()
            .unwrap();

        let after = files(&root);
        let changed: Vec<&PathBuf> = before
            .keys()
            .chain(after.keys().filter(|path| !before.contains_key(*path)))
            .filter(|path| before.get(*path) != after.get(*path))
            .collect();
        assert!(
            changed.is_empty(),
            "the tests wrote to a repository that is not theirs: {changed:?}\nits settings are \
             now:\n{}",
            fs::read_to_string(own.join("config")).unwrap_or_default()
        );
        let said = String::from_utf8_lossy(&output.stdout);
        assert!(output.status.success(), "the tests fail when git starts them:\n{said}");
        // Those that make a repository were among them.
        for module in ["guard_pr", "prove", "sqlite", "stop_hook"] {
            assert!(said.contains(&format!("test {module}::tests::")), "{module}:\n{said}");
        }
        fs::remove_dir_all(&root).unwrap();
    }

    /// The names git lists change with its version. One that is not here is a
    /// gap in the list, so a git that has one more fails this on purpose.
    #[test]
    fn every_variable_that_git_says_names_a_repository_is_taken_away() {
        let listed = git(&std::env::temp_dir(), &["rev-parse", "--local-env-vars"]);
        assert!(listed.lines().any(|name| name == "GIT_DIR"), "{listed}");
        for name in listed.lines() {
            assert!(NOT_HANDED_DOWN.contains(&name), "`{name}` is handed down");
        }
    }
}
