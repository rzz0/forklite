//! `cargo xtask python`: the Python package, tested as a user gets it.
//!
//! The wheel is built, installed in a virtual environment that this run
//! made, and tested there. The environment is new every time: one that an
//! earlier run left could still hold the wheel that run installed, and the
//! tests would pass on it.
//!
//! `cargo xtask python-oldest` installs that same wheel on the oldest Python
//! the package declares. One wheel serves every Python from there on, so it
//! is not built again: what is tested is the file a user of that Python gets.

use crate::evidence;
use crate::run::{self, Exit, Until};
use std::fs::{self, File};
use std::io::Write as _;
use std::path::{Path, PathBuf};

/// Where the wheel is built, and the only place it is installed from. It is
/// in the directory of `Venv::Built`, so the run that builds a wheel starts
/// by removing the one before it.
pub const WHEELS: &str = "target/python/wheels";

/// The manifest that declares which Pythons the package is for.
const MANIFEST: &str = "python/pyproject.toml";

/// A virtual environment that a run makes. Each has a directory of its own,
/// so that a run leaves alone what another run built.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum Venv {
    /// The one of `python`: the wheel is built with it and tested in it.
    Built,
    /// The one of `python-oldest`, of the oldest Python the package declares.
    Oldest,
}

impl Venv {
    /// Where the run works, from the root of the repository. It is removed
    /// when the run starts.
    const fn work(self) -> &'static str {
        match self {
            Venv::Built => "target/python",
            Venv::Oldest => "target/python-oldest",
        }
    }

    /// The environment itself, in that directory.
    pub const fn dir(self) -> &'static str {
        match self {
            Venv::Built => "target/python/venv",
            Venv::Oldest => "target/python-oldest/venv",
        }
    }
}

/// What the tests are told when they run against the installed wheel. One
/// of them then fails if the package it imported is from anywhere else.
pub const TESTS_THE_WHEEL: &str = "FORKLITE_TESTS_THE_WHEEL";

/// The Python that makes the environment: the one of the machine. Windows
/// has no `python3`, and the systems that have one may have no `python`.
const fn python_of_the_machine() -> &'static str {
    if cfg!(windows) { "python" } else { "python3" }
}

/// The Python of the environment.
fn python_of_the_venv(root: &Path, venv: Venv) -> PathBuf {
    let venv = root.join(venv.dir());
    if cfg!(windows) {
        venv.join("Scripts").join("python.exe")
    } else {
        venv.join("bin").join("python")
    }
}

/// The oldest Python that `manifest` declares, as `3.11`: what its line
/// `requires-python = ">=3.11"` says.
pub fn oldest_declared(manifest: &str) -> Option<&str> {
    manifest
        .lines()
        .find_map(|line| line.strip_prefix("requires-python = \">=")?.trim_end().strip_suffix('"'))
}

/// Why `found`, the Python of the machine, is not the one that `manifest`
/// declares as its oldest. The tests on a newer one would pass and say
/// nothing of the oldest, so nothing is run on it.
fn not_the_oldest(found: &str, manifest: &str) -> Option<String> {
    let Some(oldest) = oldest_declared(manifest) else {
        return Some(format!("{MANIFEST} has no line `requires-python = \">=X.Y\"`"));
    };
    let wanted = format!("cpython {oldest}");
    (found != wanted).then(|| {
        format!(
            "`{}` is {found}, and the oldest Python the package declares is {wanted}: put that \
             one first on the PATH",
            python_of_the_machine()
        )
    })
}

/// Checks that the Python of the machine is the oldest the package declares.
fn on_the_oldest(root: &Path, log: &mut File) -> Result<(), Exit> {
    let manifest = fs::read_to_string(root.join(MANIFEST))
        .map_err(|e| Exit::NotRun(format!("cannot read {MANIFEST}: {e}")))?;
    let version = "import sys; print(sys.implementation.name, '%d.%d' % (sys.version_info[0], sys.version_info[1]))";
    let found = evidence::capture(root, &[python_of_the_machine(), "-c", version])
        .ok_or_else(|| Exit::NotRun(format!("cannot run `{}`", python_of_the_machine())))?;
    let _ = writeln!(log, "the Python of the machine: {found}");
    not_the_oldest(&found, &manifest).map_or(Ok(()), |why| Err(Exit::NotRun(why)))
}

/// Removes what the run before left and makes an empty environment.
pub fn new_venv(root: &Path, venv: Venv, log: &mut File, until: Until) -> Exit {
    let work = root.join(venv.work());
    if work.exists()
        && let Err(e) = fs::remove_dir_all(&work)
    {
        return Exit::NotRun(format!("cannot clear {}: {e}", work.display()));
    }
    // Only now: with the environment of an earlier run still there, the steps
    // after a refusal would run in it.
    if venv == Venv::Oldest
        && let Err(exit) = on_the_oldest(root, log)
    {
        return exit;
    }
    if let Err(e) = fs::create_dir_all(&work) {
        return Exit::NotRun(format!("cannot create {}: {e}", work.display()));
    }
    run::command(root, &[python_of_the_machine(), "-m", "venv", venv.dir()], &[], None, log, until)
}

/// Runs the Python of the environment with `argv`, in the repository.
pub fn in_venv(
    root: &Path,
    venv: Venv,
    argv: &[&str],
    env: &[(&str, &str)],
    log: &mut File,
    until: Until,
) -> Exit {
    let python = python_of_the_venv(root, venv);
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
        for venv in [Venv::Built, Venv::Oldest] {
            let exit = in_venv(&root, venv, &["--version"], &[], &mut log, Until::NEVER);
            assert!(matches!(&exit, Exit::NotRun(why) if why.contains("did not pass")), "{exit:?}");
            assert!(!exit.passed());
        }
    }

    #[test]
    fn the_environment_and_the_wheel_are_under_the_directory_that_is_cleared() {
        let under = |inside: &str, venv: Venv| inside.starts_with(&format!("{}/", venv.work()));
        for venv in [Venv::Built, Venv::Oldest] {
            assert!(under(venv.dir(), venv), "{venv:?}");
        }
        assert!(under(WHEELS, Venv::Built));
        // The run on the oldest Python installs the wheel, and must not
        // begin by removing it.
        assert!(!under(WHEELS, Venv::Oldest));
    }

    #[test]
    fn a_python_that_is_not_the_oldest_declared_is_refused() {
        let manifest = "[project]\nname = \"x\"\nrequires-python = \">=3.11\"\n";
        assert_eq!(oldest_declared(manifest), Some("3.11"));
        assert_eq!(not_the_oldest("cpython 3.11", manifest), None);
        for other in ["cpython 3.12", "cpython 3.10", "cpython 3.1", "pypy 3.11", ""] {
            let why = not_the_oldest(other, manifest).unwrap();
            assert!(why.contains("cpython 3.11") && why.contains(other), "{why}");
        }
        assert!(not_the_oldest("cpython 3.11", "[project]\n").unwrap().contains("requires-python"));
    }

    /// The wheel is built for the stable ABI from one Python on, which is a
    /// feature of a dependency, and the oldest Python that may install it is
    /// a line of another manifest. With the first above the second, that
    /// Python is offered no wheel.
    #[test]
    fn the_stable_abi_starts_at_the_oldest_python_declared() {
        let root = concat!(env!("CARGO_MANIFEST_DIR"), "/..");
        let read = |file: &str| fs::read_to_string(format!("{root}/{file}")).unwrap();
        let manifest = read(MANIFEST);
        let oldest = oldest_declared(&manifest).expect("a `requires-python` line");
        let feature = format!("\"abi3-py{}\"", oldest.replace('.', ""));
        assert!(read("python/Cargo.toml").contains(&feature), "no {feature} in python/Cargo.toml");
    }
}
