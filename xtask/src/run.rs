//! Running a step and keeping what it printed.

use crate::python;
use crate::sqlite;
use crate::steps::{Action, Step};
use std::fs::{self, File};
use std::io::Write;
use std::path::{Path, PathBuf};
use std::process::{Command, Stdio};
use std::time::SystemTime;

/// How a step ended. Only `Code(0)` is a pass.
#[derive(Clone, Debug, PartialEq, Eq)]
pub enum Exit {
    Code(i32),
    /// Ended by a signal, so there is no exit code.
    Killed,
    /// Did not run, stopped before its last command, or ran tests of which
    /// none passed. A step that could not run has not passed.
    NotRun(String),
}

impl Exit {
    pub fn passed(&self) -> bool {
        *self == Exit::Code(0)
    }
}

/// What a step is told when its commands exited with 0 and no test passed.
const NO_TEST_PASSED: &str = "exited with 0 and no test passed: its filter selects no test";

/// Runs one step with its output, both streams, appended to `log`.
pub fn step(root: &Path, step: &Step, log: &Path) -> Exit {
    let exit = match File::create(log) {
        Ok(mut log) => match &step.action {
            Action::Command { argv, env } => command(root, argv, env, None, &mut log),
            Action::PackagedCrate => packaged_crate(root, &mut log),
            Action::CopyTree => sqlite::copy_tree(root, &mut log),
            Action::InCopy { argv, env } => sqlite::in_copy(root, argv, env, &mut log),
            Action::TrunkBuild => sqlite::trunk_build(root, &mut log),
            Action::WithTrunk { argv } => sqlite::with_trunk(root, argv, &mut log),
            Action::NewSeeds { argv } => sqlite::new_seeds(root, argv, &mut log),
            Action::NewVenv => python::new_venv(root, &mut log),
            Action::InVenv { argv, env } => python::in_venv(root, argv, env, &mut log),
        },
        Err(e) => return Exit::NotRun(format!("cannot create the log: {e}")),
    };
    if !exit.passed() {
        return exit;
    }
    // The exit code is not all of it: see `no_test_passed`.
    match fs::read(log) {
        Ok(output) if no_test_passed(&String::from_utf8_lossy(&output)) => {
            Exit::NotRun(NO_TEST_PASSED.to_string())
        }
        Ok(_) => exit,
        Err(e) => Exit::NotRun(format!("cannot read the log: {e}")),
    }
}

/// Whether `output` is that of test programs in none of which a test passed.
///
/// `cargo test <name> -- --ignored` exits with 0 when no test has that name,
/// and when the test that has it is no longer marked `#[ignore]`: it prints
/// "running 0 tests" and a result with "0 passed". A step that runs one test
/// by its name would pass from then on having run nothing, and it is the long
/// runs that are named this way.
///
/// Every test program ends with a line `test result: ok. <n> passed; ...`.
/// With such lines and no test passed in any of them, nothing was tested.
/// One program with no test among others that have some is what a workspace
/// looks like, so one line with a test passed is enough. Output with no such
/// line is not that of tests and is not judged here. A count that cannot be
/// read is no test passed: if the line changes its form, every step that
/// runs tests fails and says so, where reading on would pass them all again.
fn no_test_passed(output: &str) -> bool {
    let results: Vec<u64> = output
        .lines()
        .filter_map(|line| line.split_once("test result: "))
        .map(|(_, result)| {
            result
                .split_once(" passed")
                .and_then(|(before, _)| before.rsplit(' ').next())
                .and_then(|count| count.parse().ok())
                .unwrap_or(0)
        })
        .collect();
    !results.is_empty() && results.iter().all(|passed| *passed == 0)
}

/// Runs one program in `root` and waits for it.
pub fn command(
    root: &Path,
    argv: &[&str],
    env: &[(&str, &str)],
    stdin: Option<File>,
    log: &mut File,
) -> Exit {
    let Some((program, args)) = argv.split_first() else {
        return Exit::NotRun("empty command".to_string());
    };
    // The command line goes into the log first, so that the log reads on its
    // own. A failure to write it is not a reason to skip the command.
    let _ = writeln!(log, "$ {}", argv.join(" "));
    let (out, err) = match (log.try_clone(), log.try_clone()) {
        (Ok(out), Ok(err)) => (out, err),
        (Err(e), _) | (_, Err(e)) => return Exit::NotRun(format!("cannot share the log: {e}")),
    };
    let mut child = Command::new(program);
    child.args(args).current_dir(root).stdout(out).stderr(err);
    child.stdin(stdin.map_or_else(Stdio::null, Stdio::from));
    for (key, value) in env {
        child.env(key, value);
    }
    match child.status() {
        Ok(status) => status.code().map_or(Exit::Killed, Exit::Code),
        Err(e) => Exit::NotRun(format!("cannot start `{program}`: {e}")),
    }
}

/// Packs the library, unpacks it in the temporary directory and runs its
/// tests there. Inside the repository cargo would treat the unpacked crate
/// as a stray member of this workspace. `unpacked_dir` says which directory.
fn packaged_crate(root: &Path, log: &mut File) -> Exit {
    let packages = root.join("target").join("package");
    // Archives of earlier versions would make "the archive" ambiguous.
    for path in archives(&packages) {
        if let Err(e) = fs::remove_file(&path) {
            return Exit::NotRun(format!("cannot remove {}: {e}", path.display()));
        }
    }
    // The build that `cargo package` does to verify is the one `cargo test`
    // does below, so it is not done twice. What is packed is the working
    // tree, changed files included, because that is what the other steps
    // checked; the evidence says when the tree is not the commit.
    let packed = command(
        root,
        &["cargo", "package", "-p", "forklite", "--locked", "--no-verify", "--allow-dirty"],
        &[],
        None,
        log,
    );
    if !packed.passed() {
        return packed;
    }
    let found = archives(&packages);
    let [archive] = found.as_slice() else {
        return Exit::NotRun(format!(
            "expected one forklite archive in {}, found {}",
            packages.display(),
            found.len()
        ));
    };
    let Some(name) = archive.file_stem().and_then(|stem| stem.to_str()) else {
        return Exit::NotRun(format!("unexpected archive name {}", archive.display()));
    };

    let unpacked = unpacked_dir(&std::env::temp_dir(), root);
    if unpacked.exists()
        && let Err(e) = fs::remove_dir_all(&unpacked)
    {
        return Exit::NotRun(format!("cannot clear {}: {e}", unpacked.display()));
    }
    if let Err(e) = fs::create_dir_all(&unpacked) {
        return Exit::NotRun(format!("cannot create {}: {e}", unpacked.display()));
    }
    // The archive goes to tar on standard input and tar runs in the target
    // directory, so no path is passed to it. GNU tar reads a Windows path
    // such as `C:\x` as a remote host, and bsdtar does not know the flag
    // that turns that off.
    let input = match File::open(archive) {
        Ok(file) => file,
        Err(e) => return Exit::NotRun(format!("cannot open {}: {e}", archive.display())),
    };
    let extracted = command(&unpacked, &["tar", "-xzf", "-"], &[], Some(input), log);
    if !extracted.passed() {
        return extracted;
    }

    // `cargo package` gives every file in the archive one fixed date, and
    // cargo decides what to rebuild by dates. Unpacked as they are, the files
    // of today's archive look as old as those of the first one ever tested
    // here, and the build kept under `target` from that day is run again in
    // their place. Dated now, they are newer than any build.
    if let Err(e) = stamp(&unpacked, SystemTime::now()) {
        return Exit::NotRun(format!("cannot date the unpacked files: {e}"));
    }

    let manifest = unpacked.join(name).join("Cargo.toml");
    let Some(manifest) = manifest.to_str() else {
        return Exit::NotRun(format!("{} is not valid UTF-8", manifest.display()));
    };
    // Built under the repository's target directory, so that a second run
    // does not compile SQLite again: the dependencies are kept, and the
    // crate itself is built every time, because of the dates above. Run
    // from the repository, so that the pinned toolchain applies.
    let target = root.join("target").join("verify").join("packaged-crate");
    let Some(target) = target.to_str() else {
        return Exit::NotRun(format!("{} is not valid UTF-8", target.display()));
    };
    let tested = command(
        root,
        &["cargo", "test", "--manifest-path", manifest],
        &[("CARGO_TARGET_DIR", target)],
        None,
        log,
    );
    // A checkout that is deleted never runs again to clear its directory,
    // and worktrees come and go. After a pass there is nothing left to read
    // in the files, so they go now; after a failure they stay, and the next
    // run of this checkout clears them. Not removing them fails nothing.
    if tested.passed()
        && let Err(e) = fs::remove_dir_all(&unpacked)
    {
        let _ = writeln!(log, "left {} behind: {e}", unpacked.display());
    }
    tested
}

/// Where the archive of the checkout at `root` is unpacked: a directory of
/// `temp` that no other checkout uses.
///
/// Several checkouts of this repository run the full verification on one
/// machine at the same time, one worktree each. With one name for all of
/// them, a run that started deleted the files another was compiling, and
/// that one failed on a crate with no source in it.
///
/// The name comes from the path of the checkout and not from the process, so
/// a checkout has one directory however often it runs: a run clears what the
/// one before it left, including one that was killed, and nothing piles up.
/// Two runs in one checkout share it, as they share `target/verify`.
fn unpacked_dir(temp: &Path, root: &Path) -> PathBuf {
    // FNV-1a, 64 bits, written out: the standard library does not promise
    // the same hash from one release to the next, and a name that changed
    // with the toolchain would leave the old directory behind.
    let mut hash: u64 = 0xcbf2_9ce4_8422_2325;
    for byte in root.as_os_str().as_encoded_bytes() {
        hash = (hash ^ u64::from(*byte)).wrapping_mul(0x0000_0100_0000_01b3);
    }
    temp.join(format!("forklite-packaged-crate-{hash:016x}"))
}

/// Sets the modification time of every file under `dir` to `when`. Returns
/// how many files that was.
fn stamp(dir: &Path, when: SystemTime) -> std::io::Result<usize> {
    let mut files = 0usize;
    for entry in fs::read_dir(dir)? {
        let path = entry?.path();
        if path.is_dir() {
            files = files.saturating_add(stamp(&path, when)?);
        } else {
            File::options().write(true).open(&path)?.set_modified(when)?;
            files = files.saturating_add(1);
        }
    }
    Ok(files)
}

/// The `forklite-<version>.crate` files in `dir`. None when `dir` is missing.
fn archives(dir: &Path) -> Vec<std::path::PathBuf> {
    let Ok(entries) = fs::read_dir(dir) else {
        return Vec::new();
    };
    entries
        .filter_map(Result::ok)
        .map(|entry| entry.path())
        .filter(|path| {
            path.extension().is_some_and(|ext| ext == "crate")
                && path
                    .file_name()
                    .and_then(|name| name.to_str())
                    .is_some_and(|name| name.starts_with("forklite-"))
        })
        .collect()
}

#[cfg(test)]
mod tests {
    use super::*;

    fn scratch(name: &str) -> std::path::PathBuf {
        let dir = std::env::temp_dir().join(format!("xtask-test-{}-{name}", std::process::id()));
        let _ = fs::remove_dir_all(&dir);
        fs::create_dir_all(&dir).unwrap();
        dir
    }

    /// Two checkouts of the repository on one machine, each running the
    /// full verification, as the worktrees under `.claude/worktrees` do.
    #[test]
    fn each_checkout_unpacks_into_a_directory_of_its_own() {
        let temp = Path::new("tmp");
        let main = Path::new("repo");
        let worktrees = main.join(".claude").join("worktrees");
        let roots = [main.to_path_buf(), worktrees.join("one"), worktrees.join("two")];
        let dirs: Vec<PathBuf> = roots.iter().map(|root| unpacked_dir(temp, root)).collect();

        for (at, dir) in dirs.iter().enumerate() {
            for other in dirs.iter().skip(at.saturating_add(1)) {
                assert_ne!(dir, other, "two checkouts share a directory");
            }
            // Straight under the temporary directory, so inside no checkout:
            // there cargo would take it for a member of the workspace.
            assert_eq!(dir.parent(), Some(temp), "{}", dir.display());
            for root in &roots {
                assert!(!dir.starts_with(root), "{} is inside {}", dir.display(), root.display());
            }
        }
        // The same checkout gets the same directory every time, which is how
        // a run clears what an earlier one left.
        for (root, dir) in roots.iter().zip(&dirs) {
            assert_eq!(&unpacked_dir(temp, root), dir);
        }
    }

    #[test]
    fn stamping_dates_every_file_however_deep() {
        use std::time::Duration;

        let dir = scratch("stamp");
        let deep = dir.join("crate").join("src").join("ffi");
        fs::create_dir_all(&deep).unwrap();
        let files = [dir.join("crate").join("Cargo.toml"), deep.join("vfs.rs")];
        // The date `cargo package` writes is decades old.
        let archived = SystemTime::UNIX_EPOCH + Duration::from_secs(1_153_704_088);
        for file in &files {
            fs::write(file, "x").unwrap();
            File::options().write(true).open(file).unwrap().set_modified(archived).unwrap();
            assert_eq!(fs::metadata(file).unwrap().modified().unwrap(), archived);
        }

        let now = SystemTime::UNIX_EPOCH + Duration::from_secs(1_800_000_000);
        assert_eq!(stamp(&dir, now).unwrap(), 2);
        for file in &files {
            assert_eq!(fs::metadata(file).unwrap().modified().unwrap(), now, "{}", file.display());
            assert_eq!(fs::read_to_string(file).unwrap(), "x");
        }
        fs::remove_dir_all(&dir).unwrap();
    }

    #[test]
    fn stamping_a_directory_that_is_not_there_is_an_error() {
        let dir = scratch("stamp-missing").join("nothing");
        assert!(stamp(&dir, SystemTime::now()).is_err());
    }

    #[test]
    fn a_program_that_does_not_exist_is_not_a_pass() {
        let dir = scratch("missing");
        let mut log = File::create(dir.join("log")).unwrap();
        let exit = command(&dir, &["forklite-no-such-program"], &[], None, &mut log);
        assert!(matches!(exit, Exit::NotRun(_)), "{exit:?}");
        assert!(!exit.passed());
    }

    #[test]
    fn the_exit_code_and_the_output_are_kept() {
        let dir = scratch("codes");
        let mut log = File::create(dir.join("log")).unwrap();
        assert_eq!(command(&dir, &["cargo", "--version"], &[], None, &mut log), Exit::Code(0));
        let bad = command(&dir, &["cargo", "--no-such-flag"], &[], None, &mut log);
        assert!(matches!(bad, Exit::Code(code) if code != 0), "{bad:?}");
        assert!(!bad.passed());
        let text = fs::read_to_string(dir.join("log")).unwrap();
        assert!(text.contains("$ cargo --version\ncargo "), "{text}");
        assert!(text.contains("$ cargo --no-such-flag"), "{text}");
    }

    /// What `cargo test -p forklite --test differential zz_no_such_test --
    /// --ignored` prints, after it compiled. It exits with 0.
    const NOTHING_SELECTED: &str =
        "     Running tests\\differential.rs (target\\debug\\deps\\differential-0123.exe)

running 0 tests

test result: ok. 0 passed; 0 failed; 0 ignored; 0 measured; 8 filtered out; finished in 0.00s
";

    #[test]
    fn tests_of_which_none_passed_are_told_from_tests_that_ran() {
        assert!(no_test_passed(NOTHING_SELECTED));
        // The name is right and `--ignored` was left out: the test is listed
        // and not run.
        let ignored = "running 1 test\ntest ten_thousand_random_steps ... ignored, takes minutes\n\n\
                       test result: ok. 0 passed; 0 failed; 1 ignored; 0 measured; 7 filtered out\n";
        assert!(no_test_passed(ignored));
        // A line that is not in the form this reads is not a pass.
        assert!(no_test_passed("test result: ok, all of the 3 tests\n"));

        let one =
            NOTHING_SELECTED.replace("0 passed", "1 passed").replace("8 filtered", "7 filtered");
        assert!(!no_test_passed(&one));
        // A workspace: a program with no test beside one that has some.
        let workspace = format!(
            "{NOTHING_SELECTED}\nrunning 12 tests\n\ntest result: ok. 12 passed; 0 failed; 0 \
             ignored; 0 measured; 0 filtered out; finished in 1.02s\n"
        );
        assert!(!no_test_passed(&workspace));
        // With `--nocapture` a test's own output can share the line.
        assert!(!no_test_passed("seeds 1000 to 1063test result: ok. 1 passed; 0 failed\n"));
        // A command that runs no tests is judged by its exit code alone.
        assert!(!no_test_passed("$ cargo fmt --all -- --check\n"));
        assert!(!no_test_passed("    Checking forklite v0.1.1\n    Finished `dev` profile\n"));
        assert!(!no_test_passed(""));
    }

    /// The step itself, with git in the place of cargo: `--sq-quote` prints
    /// its argument and exits with 0, in a repository or outside one.
    #[test]
    fn a_step_that_exits_with_0_and_ran_no_test_has_not_passed() {
        let dir = scratch("no-test");
        let printing = |name: &'static str, argv: &'static [&'static str]| {
            let step = Step { name, action: Action::Command { argv, env: &[] }, modes: &[] };
            let log = dir.join(format!("{name}.log"));
            (super::step(&dir, &step, &log), fs::read_to_string(&log).unwrap())
        };

        let none: &[&str] =
            &["git", "rev-parse", "--sq-quote", "test result: ok. 0 passed; 8 filtered out"];
        let (exit, log) = printing("none", none);
        assert!(log.contains("'test result: ok. 0 passed; 8 filtered out'"), "{log}");
        assert_eq!(exit, Exit::NotRun(NO_TEST_PASSED.to_string()));
        assert!(!exit.passed());

        let one: &[&str] =
            &["git", "rev-parse", "--sq-quote", "test result: ok. 1 passed; 7 filtered out"];
        assert_eq!(printing("one", one).0, Exit::Code(0));
        let other: &[&str] = &["git", "rev-parse", "--sq-quote", "nothing about tests"];
        assert_eq!(printing("other", other).0, Exit::Code(0));
        fs::remove_dir_all(&dir).unwrap();
    }

    #[test]
    fn only_forklite_archives_are_listed() {
        let dir = scratch("archives");
        for name in ["forklite-0.1.1.crate", "forklite-0.1.1", "other-1.0.0.crate", "notes.txt"] {
            File::create(dir.join(name)).unwrap();
        }
        let found = archives(&dir);
        assert_eq!(found, vec![dir.join("forklite-0.1.1.crate")]);
        assert!(archives(&dir.join("missing")).is_empty());
    }
}
