//! The suites on a SQLite other than the one the lock file names, and on
//! seeds nobody chose.
//!
//! Connection reuse relies in part on how SQLite behaves and not on what it
//! documents, so the library refuses a version it was not tested with
//! (`TESTED_SQLITE` in `forklite/src/db.rs`). These commands are where a
//! newer version is tested first:
//!
//! - `sqlite-newest`: the newest `rusqlite` and `libsqlite3-sys` the
//!   manifest accepts, which is what `cargo update` gives a user. The update
//!   is made in a copy of the working tree under `target/sqlite-newest`, so
//!   that `Cargo.lock` stays as it is.
//! - `sqlite-trunk`: SQLite as it will be released next, cloned from the
//!   project's mirror, built under `target/sqlite-trunk` and linked in place
//!   of the bundled copy. Linux only.
//! - `seeds`: the long differential run on 64 seeds taken from the clock.
//!
//! The first two run the tests with `FORKLITE_ANY_SQLITE=1`, which takes the
//! library's version check out of the way; a last step of `sqlite-newest`
//! runs without it and fails when the newest version is outside the range
//! the library accepts, which is when a release has to widen it.

use crate::run::{self, Exit, Until};
use std::fs::{self, File};
use std::io::Write as _;
use std::path::{Path, PathBuf};
use std::time::{SystemTime, UNIX_EPOCH};

/// Where SQLite's source is cloned from: the mirror the SQLite project keeps
/// on GitHub.
pub const TRUNK: &str = "https://github.com/sqlite/sqlite";

/// The compile-time options `libsqlite3-sys` builds the bundled SQLite with,
/// those that change what a statement answers or how it is planned. Trunk is
/// built with the same, so that a cell of the matrix that moves has moved
/// because of the version and not because of an option.
const TRUNK_CFLAGS: &str = "-O2 -DSQLITE_DEFAULT_FOREIGN_KEYS=1 -DSQLITE_ENABLE_API_ARMOR \
    -DSQLITE_ENABLE_COLUMN_METADATA -DSQLITE_ENABLE_DBSTAT_VTAB -DSQLITE_ENABLE_FTS3 \
    -DSQLITE_ENABLE_FTS3_PARENTHESIS -DSQLITE_ENABLE_FTS5 -DSQLITE_ENABLE_RTREE \
    -DSQLITE_ENABLE_STAT4 -DSQLITE_SOUNDEX -DSQLITE_THREADSAFE=1 -DSQLITE_USE_URI";

/// The variable of `forklite/tests/differential.rs` that names the first of
/// its 64 seeds.
const FIRST_SEED: &str = "FORKLITE_FIRST_SEED";

fn newest(root: &Path) -> PathBuf {
    root.join("target").join("sqlite-newest")
}

fn trunk(root: &Path) -> PathBuf {
    root.join("target").join("sqlite-trunk")
}

/// A path as an argument or a value of the environment.
fn text(path: &Path) -> Result<&str, Exit> {
    path.to_str().ok_or_else(|| Exit::NotRun(format!("{} is not valid UTF-8", path.display())))
}

/// An empty directory at `dir`, whatever was there.
fn fresh(dir: &Path) -> Result<(), Exit> {
    if dir.exists() {
        fs::remove_dir_all(dir)
            .map_err(|e| Exit::NotRun(format!("cannot clear {}: {e}", dir.display())))?;
    }
    fs::create_dir_all(dir)
        .map_err(|e| Exit::NotRun(format!("cannot create {}: {e}", dir.display())))
}

/// Where a command runs, the command, and what it adds to the environment.
type Line<'a> = (&'a Path, &'a [&'a str], &'a [(&'a str, &'a str)]);

/// Runs the commands in order and stops at the first that does not pass.
fn each(commands: &[Line<'_>], log: &mut File, until: Until) -> Exit {
    for (dir, argv, env) in commands {
        let exit = run::command(dir, argv, env, None, log, until);
        if !exit.passed() {
            return exit;
        }
    }
    Exit::Code(0)
}

/// Copies the working tree as git would commit it, untracked files included
/// and ignored ones left out, to `target/sqlite-newest/tree`. The index of
/// the repository is not touched: the copy is made through one of its own.
pub fn copy_tree(root: &Path, log: &mut File, until: Until) -> Exit {
    let work = newest(root);
    let copy = work.join("tree");
    let index = work.join("index");
    if let Err(exit) = fresh(&copy) {
        return exit;
    }
    let (copy, index) = match (text(&copy), text(&index)) {
        (Ok(copy), Ok(index)) => (copy, index),
        (Err(exit), _) | (_, Err(exit)) => return exit,
    };
    let prefix = format!("--prefix={copy}/");
    let own_index = [("GIT_INDEX_FILE", index)];
    each(
        &[
            (root, &["git", "add", "--all"], &own_index),
            (root, &["git", "checkout-index", "--all", "--force", &prefix], &own_index),
        ],
        log,
        until,
    )
}

/// Runs one command in the copy `copy_tree` made, with its build output in
/// `target/sqlite-newest/target`, which is kept between runs.
pub fn in_copy(
    root: &Path,
    argv: &[&str],
    env: &[(&str, &str)],
    log: &mut File,
    until: Until,
) -> Exit {
    let work = newest(root);
    let copy = work.join("tree");
    if !copy.join("Cargo.toml").is_file() {
        return Exit::NotRun(format!(
            "{} holds no copy of the tree: the step that makes it did not pass",
            copy.display()
        ));
    }
    let target = work.join("target");
    let target = match text(&target) {
        Ok(target) => target,
        Err(exit) => return exit,
    };
    let mut env = env.to_vec();
    env.push(("CARGO_TARGET_DIR", target));
    run::command(&copy, argv, &env, None, log, until)
}

/// Clones SQLite's trunk, builds it with the options of the bundled copy and
/// installs it under `target/sqlite-trunk/install`.
pub fn trunk_build(root: &Path, log: &mut File, until: Until) -> Exit {
    let work = trunk(root);
    let source = work.join("src");
    let install = work.join("install");
    for dir in [&source, &install] {
        if let Err(exit) = fresh(dir) {
            return exit;
        }
    }
    let (source_text, install_text) = match (text(&source), text(&install)) {
        (Ok(source), Ok(install)) => (source, install),
        (Err(exit), _) | (_, Err(exit)) => return exit,
    };
    let prefix = format!("--prefix={install_text}");
    let pkg_config = install.join("lib").join("pkgconfig");
    let pkg_config = match text(&pkg_config) {
        Ok(path) => path,
        Err(exit) => return exit,
    };
    each(
        &[
            (&work, &["git", "clone", "--depth", "1", TRUNK, source_text], &[]),
            // Which commit this run is about.
            (&source, &["git", "log", "-1", "--format=SQLite trunk at %H, %cI"], &[]),
            // Through `sh`, so that the script is found in the directory the
            // command runs in.
            (&source, &["sh", "configure", &prefix], &[("CFLAGS", TRUNK_CFLAGS)]),
            (&source, &["make", "-j4"], &[]),
            (&source, &["make", "install"], &[]),
            (&work, &["pkg-config", "--modversion", "sqlite3"], &[("PKG_CONFIG_PATH", pkg_config)]),
        ],
        log,
        until,
    )
}

/// Runs one command in the repository with the library `trunk_build` made
/// linked in place of the bundled SQLite, and its build output in
/// `target/sqlite-trunk/target`.
pub fn with_trunk(root: &Path, argv: &[&str], log: &mut File, until: Until) -> Exit {
    let work = trunk(root);
    let lib = work.join("install").join("lib");
    let pkg_config = lib.join("pkgconfig");
    if !pkg_config.join("sqlite3.pc").is_file() {
        return Exit::NotRun(format!(
            "{} holds no SQLite: the step that builds it did not pass",
            lib.display()
        ));
    }
    let target = work.join("target");
    let (lib, pkg_config, target) = match (text(&lib), text(&pkg_config), text(&target)) {
        (Ok(lib), Ok(pkg_config), Ok(target)) => (lib, pkg_config, target),
        (Err(exit), _, _) | (_, Err(exit), _) | (_, _, Err(exit)) => return exit,
    };
    let env = [
        // Makes `libsqlite3-sys` link the library pkg-config finds, although
        // the manifest asks for the bundled one.
        ("LIBSQLITE3_SYS_USE_PKG_CONFIG", "1"),
        ("PKG_CONFIG_PATH", pkg_config),
        // The library is shared, and the tests have to find it when they run.
        ("LD_LIBRARY_PATH", lib),
        ("FORKLITE_ANY_SQLITE", "1"),
        ("CARGO_TARGET_DIR", target),
    ];
    run::command(root, argv, &env, None, log, until)
}

/// The first of the 64 seeds of a run that starts at `seconds` after the
/// Unix epoch. Every hour has a block of its own, and no block reaches the
/// seeds the test takes when nobody names one, 1000 to 1063.
pub fn first_seed(seconds: u64) -> u64 {
    let hours = seconds / 3_600;
    hours.saturating_mul(64).saturating_add(1_000_000)
}

/// Runs one command with `FORKLITE_FIRST_SEED` taken from the clock, and
/// says which seed that was.
pub fn new_seeds(root: &Path, argv: &[&str], log: &mut File, until: Until) -> Exit {
    let Ok(now) = SystemTime::now().duration_since(UNIX_EPOCH) else {
        return Exit::NotRun("the clock is set before 1970".to_string());
    };
    let first = first_seed(now.as_secs()).to_string();
    // A failure of the run names its seed; this line is for a run that
    // passes, so that its log says what it covered.
    let _ = writeln!(log, "{FIRST_SEED}={first}");
    run::command(root, argv, &[(FIRST_SEED, &first)], None, log, until)
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::process;
    use crate::scratch;
    use std::process::Stdio;

    #[test]
    fn every_hour_has_seeds_of_its_own() {
        let now = 1_800_000_000;
        let first = first_seed(now);
        // The same hour, the same seeds: a run can be repeated within it.
        assert_eq!(first_seed(now + 59), first_seed(now - now % 3_600));
        // The next hour starts where this one's 64 seeds end.
        assert_eq!(first_seed(now + 3_600), first + 64);
        // The seeds of the test's own default are never taken.
        assert!(first_seed(0) > 1_063);
        // The end of time is not a panic.
        assert_eq!(first_seed(u64::MAX), first_seed(u64::MAX - 1));
    }

    #[test]
    fn the_copy_holds_what_git_would_commit_and_leaves_the_index_alone() {
        let root = scratch::dir("sqlite-copy");
        let git = |args: &[&str]| {
            let output = process::command("git")
                .args(args)
                .current_dir(&root)
                .stdin(Stdio::null())
                .output()
                .unwrap();
            assert!(output.status.success(), "git {args:?}");
            String::from_utf8_lossy(&output.stdout).into_owned()
        };
        git(&["init", "--quiet"]);
        git(&["config", "user.name", "test"]);
        git(&["config", "user.email", "test@example.invalid"]);
        git(&["config", "commit.gpgsign", "false"]);
        git(&["config", "core.autocrlf", "false"]);
        fs::write(root.join("Cargo.toml"), "committed\n").unwrap();
        fs::write(root.join(".gitignore"), "target/\nignored.txt\n").unwrap();
        git(&["add", "--all"]);
        git(&["commit", "--quiet", "-m", "start"]);
        fs::write(root.join("Cargo.toml"), "changed\n").unwrap();
        fs::write(root.join("new.txt"), "untracked\n").unwrap();
        fs::write(root.join("ignored.txt"), "ignored\n").unwrap();
        let staged_before = git(&["diff", "--cached", "--name-only"]);

        fs::create_dir_all(root.join("target")).unwrap();
        let mut log = File::create(root.join("target").join("log")).unwrap();
        // No copy yet: a command for it does not run.
        let early = in_copy(&root, &["git", "--version"], &[], &mut log, Until::NEVER);
        assert!(matches!(early, Exit::NotRun(_)), "{early:?}");

        assert_eq!(copy_tree(&root, &mut log, Until::NEVER), Exit::Code(0));
        let copy = newest(&root).join("tree");
        assert_eq!(fs::read_to_string(copy.join("Cargo.toml")).unwrap(), "changed\n");
        assert_eq!(fs::read_to_string(copy.join("new.txt")).unwrap(), "untracked\n");
        assert!(!copy.join("ignored.txt").exists());
        assert_eq!(git(&["diff", "--cached", "--name-only"]), staged_before);

        // A second copy replaces the first: a file that left the tree leaves
        // the copy.
        fs::remove_file(root.join("new.txt")).unwrap();
        assert_eq!(copy_tree(&root, &mut log, Until::NEVER), Exit::Code(0));
        assert!(!copy.join("new.txt").exists());

        // A command for the copy runs in it.
        assert_eq!(
            in_copy(
                &root,
                &["git", "grep", "--no-index", "--quiet", "changed"],
                &[],
                &mut log,
                Until::NEVER
            ),
            Exit::Code(0)
        );
        drop(log);
        fs::remove_dir_all(&root).unwrap();
    }

    #[test]
    fn nothing_is_linked_with_a_trunk_that_was_not_built() {
        let root = scratch::dir("sqlite-trunk-missing");
        let mut log = File::create(root.join("log")).unwrap();
        let exit = with_trunk(&root, &["cargo", "--version"], &mut log, Until::NEVER);
        assert!(matches!(exit, Exit::NotRun(_)), "{exit:?}");
        assert!(!exit.passed());
        drop(log);
        fs::remove_dir_all(&root).unwrap();
    }
}
