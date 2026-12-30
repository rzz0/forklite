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
//!
//! `cargo xtask python-sdist` does for the source distribution what `python`
//! does for the wheel: it is built, installed in an environment of its own,
//! which compiles it, and tested there.
//!
//! `cargo xtask mcp` builds the MCP server of `forklite-mcp/` and tests it
//! with the wheel that `python` built.
//!
//! `cargo xtask python-tag` reads, from the name of a Linux wheel, which
//! systems will install it.

use crate::evidence;
use crate::run::{self, Exit, Until};
use std::ffi::OsStr;
use std::fs::{self, File};
use std::io::Write as _;
use std::path::{Path, PathBuf};

/// Where the wheel is built, and the only place it is installed from. It is
/// in the directory of `Venv::Built`, so the run that builds a wheel starts
/// by removing the one before it.
pub const WHEELS: &str = "target/python/wheels";

/// Where the source distribution is built, and the only place it is installed
/// from.
pub const SDISTS: &str = "target/python-sdist/dist";

/// Where the wheel of the MCP server is built, and the only place it is
/// installed from.
pub const MCP_WHEELS: &str = "target/mcp/wheels";

/// The oldest glibc a Linux wheel is for, named here and nowhere else. A
/// test holds the texts that state it to this. A wheel that asks for a newer
/// one fails `python-tag`.
pub const OLDEST_GLIBC: (u32, u32) = (2, 28);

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
    /// The one of `python-sdist`, where the package is compiled from its
    /// source distribution.
    Sdist,
    /// The one of `mcp`, where the MCP server is installed beside the wheel
    /// of `python`.
    Mcp,
}

impl Venv {
    /// Where the run works, from the root of the repository. It is removed
    /// when the run starts.
    const fn work(self) -> &'static str {
        match self {
            Venv::Built => "target/python",
            Venv::Oldest => "target/python-oldest",
            Venv::Sdist => "target/python-sdist",
            Venv::Mcp => "target/mcp",
        }
    }

    /// The environment itself, in that directory.
    pub const fn dir(self) -> &'static str {
        match self {
            Venv::Built => "target/python/venv",
            Venv::Oldest => "target/python-oldest/venv",
            Venv::Sdist => "target/python-sdist/venv",
            Venv::Mcp => "target/mcp/venv",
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

/// The PATH `path` with the directory of `program` first.
fn path_from(program: &Path, path: &OsStr) -> Result<String, String> {
    let first = program.parent().map(Path::to_path_buf);
    let joined = std::env::join_paths(first.into_iter().chain(std::env::split_paths(path)))
        .map_err(|e| format!("cannot put {} on the PATH: {e}", program.display()))?;
    joined.into_string().map_err(|_| "the PATH is not valid UTF-8".to_string())
}

/// Runs the Python of the environment with `argv`, in the repository. The
/// programs of the environment come first on the PATH, as when it is
/// activated: pip compiles the source distribution through the `maturin`
/// that it finds there.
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
    let path = match path_from(&python, &std::env::var_os("PATH").unwrap_or_default()) {
        Ok(path) => path,
        Err(why) => return Exit::NotRun(why),
    };
    let Some(python) = python.to_str() else {
        return Exit::NotRun(format!("{} is not valid UTF-8", python.display()));
    };
    let mut env = env.to_vec();
    env.push(("PATH", &path));
    let mut words = vec![python];
    words.extend_from_slice(argv);
    run::command(root, &words, &env, None, log, until)
}

/// The glibc that a platform tag of a wheel asks for, or `None` when the tag
/// is not one of manylinux. The three names from before the version was in
/// the tag stand for the versions their definitions give.
fn glibc_of(tag: &str) -> Option<(u32, u32)> {
    for (name, glibc) in
        [("manylinux1_", (2, 5)), ("manylinux2010_", (2, 12)), ("manylinux2014_", (2, 17))]
    {
        if tag.starts_with(name) {
            return Some(glibc);
        }
    }
    let mut parts = tag.strip_prefix("manylinux_")?.splitn(3, '_');
    let glibc = (parts.next()?.parse().ok()?, parts.next()?.parse().ok()?);
    // What is left is the processor.
    parts.next().map(|_| glibc)
}

/// Why the Linux wheel of this file name cannot be given to people whose
/// system has the glibc `oldest`, if it cannot.
///
/// maturin writes in the tag the oldest glibc that has every symbol the
/// extension asks for, so another compiler or another runner can move it.
/// When it finds no such glibc it warns, passes, and tags the wheel
/// `linux_*`: a package index takes no such wheel, and pip installs it on
/// any Linux, where it may not load.
fn not_for(oldest: (u32, u32), wheel: &str) -> Option<String> {
    let Some((_, platform)) = wheel.strip_suffix(".whl").and_then(|name| name.rsplit_once('-'))
    else {
        return Some(format!("`{wheel}` is not the name of a wheel"));
    };
    // One wheel may carry several tags, the same thing under an older name.
    platform.split('.').find_map(|tag| match glibc_of(tag) {
        None => Some(format!(
            "`{wheel}` is tagged `{tag}`, which is not a manylinux tag: it does not say which \
             glibc the wheel needs, and a package index does not take it"
        )),
        Some((major, minor)) if (major, minor) > oldest => Some(format!(
            "`{wheel}` needs glibc {major}.{minor}, and the Linux wheels are for glibc {}.{} and \
             newer",
            oldest.0, oldest.1
        )),
        Some(_) => None,
    })
}

/// Holds the tag of the wheel that `python` built to `OLDEST_GLIBC`.
pub fn wheel_tag(root: &Path, log: &mut File) -> Exit {
    let dir = root.join(WHEELS);
    let entries = match fs::read_dir(&dir) {
        Ok(entries) => entries,
        Err(e) => return Exit::NotRun(format!("no wheel was built: {}: {e}", dir.display())),
    };
    let wheels: Vec<String> = entries
        .filter_map(|entry| entry.ok()?.file_name().into_string().ok())
        .filter(|name| name.ends_with(".whl"))
        .collect();
    let [wheel] = wheels.as_slice() else {
        return Exit::NotRun(format!("expected one wheel in {WHEELS}, found {}", wheels.len()));
    };
    match not_for(OLDEST_GLIBC, wheel) {
        Some(why) => {
            let _ = writeln!(log, "{why}");
            Exit::Code(1)
        }
        None => {
            let _ =
                writeln!(log, "{wheel}: for glibc {}.{} and newer", OLDEST_GLIBC.0, OLDEST_GLIBC.1);
            Exit::Code(0)
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::scratch;

    #[test]
    fn nothing_runs_in_an_environment_that_was_not_made() {
        let root = scratch::dir("python-no-venv");
        let mut log = File::create(root.join("log")).unwrap();
        for venv in [Venv::Built, Venv::Oldest, Venv::Sdist, Venv::Mcp] {
            let exit = in_venv(&root, venv, &["--version"], &[], &mut log, Until::NEVER);
            assert!(matches!(&exit, Exit::NotRun(why) if why.contains("did not pass")), "{exit:?}");
            assert!(!exit.passed());
        }
    }

    #[test]
    fn the_programs_of_the_environment_come_first_on_the_path() {
        let of = |parts: &[&str]| std::env::join_paths(parts).unwrap();
        let program = Path::new("venv").join("bin").join("python");
        let bin = program.parent().unwrap().to_str().unwrap();
        let path = path_from(&program, &of(&["one", "two"])).unwrap();
        assert_eq!(OsStr::new(&path), of(&[bin, "one", "two"]));
    }

    #[test]
    fn the_environment_and_the_wheel_are_under_the_directory_that_is_cleared() {
        let under = |inside: &str, venv: Venv| inside.starts_with(&format!("{}/", venv.work()));
        for venv in [Venv::Built, Venv::Oldest, Venv::Sdist, Venv::Mcp] {
            assert!(under(venv.dir(), venv), "{venv:?}");
        }
        assert!(under(WHEELS, Venv::Built));
        assert!(under(SDISTS, Venv::Sdist));
        assert!(under(MCP_WHEELS, Venv::Mcp));
        // The run on the oldest Python installs the wheel, and so does that of
        // the MCP server. Neither may begin by removing it.
        assert!(!under(WHEELS, Venv::Oldest) && !under(WHEELS, Venv::Mcp));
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

    #[test]
    fn a_linux_wheel_that_asks_for_a_newer_glibc_or_names_none_is_refused() {
        let named = |platform: &str| format!("forklite-0.1.1-cp311-abi3-{platform}.whl");
        for platform in [
            "manylinux_2_34_x86_64",
            "manylinux_2_34_aarch64",
            "manylinux_2_28_x86_64",
            "manylinux_2_17_x86_64.manylinux2014_x86_64",
            "manylinux2014_aarch64",
        ] {
            assert_eq!(not_for((2, 34), &named(platform)), None, "{platform}");
        }
        for (platform, says) in [
            ("linux_x86_64", "not a manylinux tag"),
            ("linux_aarch64", "not a manylinux tag"),
            ("musllinux_1_2_x86_64", "not a manylinux tag"),
            ("win_amd64", "not a manylinux tag"),
            ("manylinux_2_x86_64", "not a manylinux tag"),
            ("manylinux_2_34", "not a manylinux tag"),
            ("manylinux_2_35_x86_64", "needs glibc 2.35"),
            // Numbers and not text, by which 2.4 is after 2.34 and 2.100
            // before it.
            ("manylinux_2_100_x86_64", "needs glibc 2.100"),
            ("manylinux_3_0_x86_64", "needs glibc 3.0"),
            // Each tag of a wheel is one that a system may install it by.
            ("manylinux_2_28_x86_64.linux_x86_64", "not a manylinux tag"),
            ("manylinux_2_28_x86_64.manylinux_2_39_x86_64", "needs glibc 2.39"),
        ] {
            let why = not_for((2, 34), &named(platform)).unwrap_or_default();
            assert!(why.contains(says), "{platform}: {why}");
        }
        assert_eq!(not_for((2, 4), &named("manylinux_2_4_x86_64")), None);
        assert!(not_for((2, 28), &named("manylinux_2_34_x86_64")).is_some());
        assert!(not_for((2, 34), "forklite.tar.gz").is_some());
    }

    #[test]
    fn the_tag_is_that_of_the_one_wheel_that_was_built() {
        let root = scratch::dir("python-tag");
        let mut log = File::create(root.join("log")).unwrap();
        assert!(matches!(wheel_tag(&root, &mut log), Exit::NotRun(_)), "no directory");
        let dir = root.join(WHEELS);
        fs::create_dir_all(&dir).unwrap();
        assert!(matches!(wheel_tag(&root, &mut log), Exit::NotRun(_)), "no wheel");
        let (major, minor) = OLDEST_GLIBC;
        let good =
            dir.join(format!("forklite-0.1.1-cp311-abi3-manylinux_{major}_{minor}_x86_64.whl"));
        File::create(&good).unwrap();
        assert_eq!(wheel_tag(&root, &mut log), Exit::Code(0));
        File::create(dir.join("forklite-0.1.1-cp311-abi3-linux_x86_64.whl")).unwrap();
        assert!(matches!(wheel_tag(&root, &mut log), Exit::NotRun(_)), "two wheels");
        fs::remove_file(&good).unwrap();
        assert_eq!(wheel_tag(&root, &mut log), Exit::Code(1));
        let said = fs::read_to_string(root.join("log")).unwrap();
        assert!(said.contains("is tagged `linux_x86_64`"), "{said}");
        fs::remove_dir_all(&root).unwrap();
    }

    /// What a person reads before installing a wheel is what the check holds.
    #[test]
    fn the_texts_state_the_glibc_the_wheels_are_held_to() {
        let (major, minor) = OLDEST_GLIBC;
        let stated = format!("glibc {major}.{minor} or newer");
        for file in ["python/README.md", ".github/workflows/wheels.yml"] {
            let path = format!("{}/../{file}", env!("CARGO_MANIFEST_DIR"));
            let text = fs::read_to_string(path).unwrap();
            assert!(text.contains(&stated), "{file} does not say `{stated}`");
        }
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
