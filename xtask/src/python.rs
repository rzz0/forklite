//! `cargo xtask python`: the Python package, tested as a user gets it.
//!
//! The wheel is built, installed in a virtual environment that this run
//! made, and tested there. The environment is new every time: one that an
//! earlier run left could still hold the wheel that run installed, and the
//! tests would pass on it.

use crate::run::{self, Exit, Until};
use std::fs::{self, File};
use std::path::{Path, PathBuf};

/// Where the environment and the wheel go, from the root of the repository.
/// The steps name the same directory in their arguments.
pub const WORK: &str = "target/python";
/// The virtual environment.
pub const VENV: &str = "target/python/venv";
/// Where the wheel is built, and the only place it is installed from.
pub const WHEELS: &str = "target/python/wheels";

/// What the tests are told when they run against the installed wheel. One
/// of them then fails if the package it imported is from anywhere else.
pub const TESTS_THE_WHEEL: &str = "FORKLITE_TESTS_THE_WHEEL";

/// The Python that makes the environment: the one of the machine. Windows
/// has no `python3`, and the systems that have one may have no `python`.
const fn python_of_the_machine() -> &'static str {
    if cfg!(windows) { "python" } else { "python3" }
}

/// The Python of the environment.
fn python_of_the_venv(root: &Path) -> PathBuf {
    let venv = root.join(VENV);
    if cfg!(windows) {
        venv.join("Scripts").join("python.exe")
    } else {
        venv.join("bin").join("python")
    }
}

/// Removes what the run before left and makes an empty environment.
pub fn new_venv(root: &Path, log: &mut File, until: Until) -> Exit {
    let work = root.join(WORK);
    if work.exists()
        && let Err(e) = fs::remove_dir_all(&work)
    {
        return Exit::NotRun(format!("cannot clear {}: {e}", work.display()));
    }
    if let Err(e) = fs::create_dir_all(&work) {
        return Exit::NotRun(format!("cannot create {}: {e}", work.display()));
    }
    run::command(root, &[python_of_the_machine(), "-m", "venv", VENV], &[], None, log, until)
}

/// Runs the Python of the environment with `argv`, in the repository.
pub fn in_venv(
    root: &Path,
    argv: &[&str],
    env: &[(&str, &str)],
    log: &mut File,
    until: Until,
) -> Exit {
    let python = python_of_the_venv(root);
    if !python.is_file() {
        return Exit::NotRun(format!(
            "{} is not there: the step that makes the environment did not pass",
            python.display()
        ));
    }
    let Some(python) = python.to_str() else {
        return Exit::NotRun(format!("{} is not valid UTF-8", python.display()));
    };
    let mut words = vec![python];
    words.extend_from_slice(argv);
    run::command(root, &words, env, None, log, until)
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::scratch;

    #[test]
    fn nothing_runs_in_an_environment_that_was_not_made() {
        let root = scratch::dir("python-no-venv");
        let mut log = File::create(root.join("log")).unwrap();
        let exit = in_venv(&root, &["--version"], &[], &mut log, Until::NEVER);
        assert!(matches!(&exit, Exit::NotRun(why) if why.contains("did not pass")), "{exit:?}");
        assert!(!exit.passed());
    }

    #[test]
    fn the_environment_and_the_wheel_are_under_the_directory_that_is_cleared() {
        for inside in [VENV, WHEELS] {
            assert!(inside.starts_with(&format!("{WORK}/")), "{inside}");
        }
    }
}
