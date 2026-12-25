//! Running a step and keeping what it printed.

use crate::process;
use crate::python;
use crate::sqlite;
use crate::steps::{Action, Step};
use std::fs::{self, File};
use std::io::Write;
use std::path::{Path, PathBuf};
use std::process::{Child, ExitStatus, Stdio};
use std::time::{Duration, Instant, SystemTime};

/// How a step ended. Only `Code(0)` is a pass.
#[derive(Clone, Debug, PartialEq, Eq)]
pub enum Exit {
    Code(i32),
    /// Ended by a signal that was not this program's, so there is no exit
    /// code.
    Killed,
    /// Still running when the time its step has was over, and ended by this
    /// program with the processes it had started. The time is the limit.
    TimedOut(Duration),
    /// Did not run, stopped before its last command, or ran tests of which
    /// none passed. A step that could not run has not passed.
    NotRun(String),
}

impl Exit {
    pub fn passed(&self) -> bool {
        *self == Exit::Code(0)
    }
}

/// The exit code of this program when a step ran out of time, and of
/// `timeout` of the GNU tools. A run that ends with it has not shown that
/// anything fails: `prove` does not count it as a failure of its check.
pub const TIMED_OUT_CODE: u8 = 124;

/// When what is running has to be over: the end of the time a step has, or
/// never. One step may run several commands, and all of them share it.
///
/// The end is a moment of the monotonic clock, so setting the clock of the
/// machine neither ends a step nor lets it run on.
#[derive(Clone, Copy, Debug)]
pub struct Until(Option<(Duration, Instant)>);

impl Until {
    /// No limit: a command is waited for however long it takes.
    #[cfg(test)]
    pub const NEVER: Until = Until(None);

    /// `limit` from this moment on, and never when there is none.
    pub fn from_now(limit: Option<Duration>) -> Until {
        // A moment the clock cannot count to is never reached.
        Until(limit.and_then(|limit| Some((limit, Instant::now().checked_add(limit)?))))
    }

    /// The limit, when there is one and it is over.
    fn over(self) -> Option<Duration> {
        self.0.filter(|(_, ends)| Instant::now() >= *ends).map(|(limit, _)| limit)
    }

    /// `pause`, or what is left of the time when that is less.
    fn at_most(self, pause: Duration) -> Duration {
        self.0.map_or(pause, |(_, ends)| pause.min(ends.saturating_duration_since(Instant::now())))
    }
}

/// A time limit as the evidence writes it: `10 min`, and seconds when it is
/// not whole minutes.
pub fn limit_text(limit: Duration) -> String {
    let seconds = limit.as_secs();
    if seconds >= 60 && seconds.is_multiple_of(60) && limit.subsec_nanos() == 0 {
        format!("{} min", seconds / 60)
    } else {
        format!("{:.1} s", limit.as_secs_f64())
    }
}

/// What a step is told when its commands exited with 0 and no test passed.
const NO_TEST_PASSED: &str = "exited with 0 and no test passed: its filter selects no test";

/// Runs one step with its output, both streams, appended to `log`. The time
/// the step has, when it has a limit, starts here.
pub fn step(root: &Path, step: &Step, log: &Path) -> Exit {
    let log_path = log;
    let until = Until::from_now(step.limit);
    let exit = match File::create(log) {
        Ok(mut log) => match &step.action {
            Action::Command { argv, env } => command(root, argv, env, None, &mut log, until),
            Action::PackagedCrate => packaged_crate(root, &mut log, log_path, until),
            Action::CopyTree => sqlite::copy_tree(root, &mut log, until),
            Action::InCopy { argv, env } => sqlite::in_copy(root, argv, env, &mut log, until),
            Action::TrunkBuild => sqlite::trunk_build(root, &mut log, until),
            Action::WithTrunk { argv } => sqlite::with_trunk(root, argv, &mut log, until),
            Action::NewSeeds { argv } => sqlite::new_seeds(root, argv, &mut log, until),
            Action::WheelTag => python::wheel_tag(root, &mut log),
            Action::NewVenv { venv } => python::new_venv(root, *venv, &mut log, until),
            Action::InVenv { venv, argv, env } => {
                python::in_venv(root, *venv, argv, env, &mut log, until)
            }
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

/// Runs one program in `root` and waits for it, until `until` at the most.
///
/// A program that is still running then is ended, with every process that
/// descends from it, and the step has timed out: a test that hangs where it
/// should fail would otherwise hold the run for as long as the machine lets
/// it. What the program printed up to that moment stays in the log, followed
/// by a line that says what was ended.
pub fn command(
    root: &Path,
    argv: &[&str],
    env: &[(&str, &str)],
    stdin: Option<File>,
    log: &mut File,
    until: Until,
) -> Exit {
    let Some((program, args)) = argv.split_first() else {
        return Exit::NotRun("empty command".to_string());
    };
    // The command line goes into the log first, so that the log reads on its
    // own. A failure to write it is not a reason to skip the command.
    let _ = writeln!(log, "$ {}", argv.join(" "));
    // The commands before this one took all the time the step has.
    if let Some(limit) = until.over() {
        let _ = writeln!(
            log,
            "xtask: not started: the step was over its limit of {}",
            limit_text(limit)
        );
        return Exit::TimedOut(limit);
    }
    let (out, err) = match (log.try_clone(), log.try_clone()) {
        (Ok(out), Ok(err)) => (out, err),
        (Err(e), _) | (_, Err(e)) => return Exit::NotRun(format!("cannot share the log: {e}")),
    };
    let mut child = process::command(program);
    child.args(args).current_dir(root).stdout(out).stderr(err);
    child.stdin(stdin.map_or_else(Stdio::null, Stdio::from));
    for (key, value) in env {
        child.env(key, value);
    }
    let mut child = match child.spawn() {
        Ok(child) => child,
        Err(e) => return Exit::NotRun(format!("cannot start `{program}`: {e}")),
    };
    match wait(&mut child, until) {
        Ok(Waited::Ended(status)) => status.code().map_or(Exit::Killed, Exit::Code),
        Ok(Waited::Over(limit)) => {
            let _ = writeln!(
                log,
                "xtask: over the limit of {}: ending `{program}` (process {}) and the processes \
                 it started",
                limit_text(limit),
                child.id()
            );
            end_tree(&mut child, log);
            Exit::TimedOut(limit)
        }
        Err(e) => {
            // Not known to be over, so not left behind.
            end_tree(&mut child, log);
            Exit::NotRun(format!("cannot wait for `{program}`: {e}"))
        }
    }
}

/// What waiting for a program came to.
enum Waited {
    Ended(ExitStatus),
    /// It was still running when the time was over. The time is the limit.
    Over(Duration),
}

/// The longest this program sleeps between two looks at a program it waits
/// for under a limit. It is what a limit can add to the time of a command.
const LONGEST_LOOK: Duration = Duration::from_millis(100);

/// Waits for `child` to end, and with a limit not past its end.
///
/// The standard library has no wait with a time, so under a limit this looks
/// and sleeps, a few milliseconds at first and then `LONGEST_LOOK`. Without a
/// limit it is the wait there always was.
fn wait(child: &mut Child, until: Until) -> std::io::Result<Waited> {
    if until.0.is_none() {
        return child.wait().map(Waited::Ended);
    }
    let mut pause = Duration::from_millis(5);
    loop {
        if let Some(status) = child.try_wait()? {
            return Ok(Waited::Ended(status));
        }
        if let Some(limit) = until.over() {
            return Ok(Waited::Over(limit));
        }
        std::thread::sleep(until.at_most(pause));
        pause = pause.saturating_mul(2).min(LONGEST_LOOK);
    }
}

/// Ends `child` and every process that descends from it, and writes to `log`
/// what the system says of it.
///
/// A step is `cargo`, which starts the compiler or a test program, which may
/// start more. Ending `cargo` alone would leave the program that hangs
/// running, with the files of the build open. The processes are found by who
/// started whom, as the system lists it at this moment: `taskkill /T` on
/// Windows, `ps` elsewhere. No process is named that the step did not start,
/// so nothing else on the machine is touched.
///
/// What this cannot reach: a process whose parent has already ended, which
/// the system no longer lists under the step, and one that is started in the
/// instant between the listing and the end. Process groups would close both
/// on Unix and job objects on Windows. The first takes the step out of the
/// reach of Ctrl-C at the terminal, which this program cannot pass on, and
/// the second needs `unsafe` calls, which this crate forbids.
fn end_tree(child: &mut Child, log: &mut File) {
    end_descendants(child.id(), log);
    // The program itself, through its handle and not its number: the number
    // cannot have gone to another process while the handle is held.
    let _ = child.kill();
    let _ = child.wait();
}

/// Ends the processes that descend from the process `root`, which is still
/// running or not yet waited for, so that its number is its own.
fn end_descendants(root: u32, log: &mut File) {
    if cfg!(windows) {
        // It ends the tree, the root included, and names each process.
        let pid = root.to_string();
        if let Err(why) = helper(&["taskkill", "/PID", &pid, "/T", "/F"], log) {
            let _ = writeln!(log, "xtask: {why}: only process {root} is ended");
        }
    } else {
        match listed_processes() {
            Ok(listing) => {
                let below = descendants(root, &processes(&listing));
                for (pid, name) in &below {
                    let _ = writeln!(log, "xtask: ending process {pid} ({name})");
                }
                if !below.is_empty() {
                    let mut argv = vec!["kill".to_string(), "-KILL".to_string()];
                    argv.extend(below.iter().map(|(pid, _)| pid.to_string()));
                    let argv: Vec<&str> = argv.iter().map(String::as_str).collect();
                    // A process that ended by itself in the meantime makes
                    // `kill` fail, and is no reason to say more.
                    let _ = helper(&argv, log);
                }
            }
            Err(why) => {
                let _ = writeln!(log, "xtask: {why}: only process {root} is ended");
            }
        }
    }
}

/// Runs a program of the system that ends processes, with its output in
/// `log`. `Err` when it could not be started.
fn helper(argv: &[&str], log: &File) -> Result<(), String> {
    let (program, args) = argv.split_first().ok_or("no program")?;
    let (out, err) = match (log.try_clone(), log.try_clone()) {
        (Ok(out), Ok(err)) => (Stdio::from(out), Stdio::from(err)),
        _ => (Stdio::null(), Stdio::null()),
    };
    process::command(program)
        .args(args)
        .stdin(Stdio::null())
        .stdout(out)
        .stderr(err)
        .status()
        .map(|_| ())
        .map_err(|e| format!("cannot start `{program}`: {e}"))
}

/// Every process of the machine as `ps` lists it: its number, the number of
/// the process that started it, and its name, with no heading.
fn listed_processes() -> Result<String, String> {
    let output = process::command("ps")
        .args(["-A", "-o", "pid=", "-o", "ppid=", "-o", "comm="])
        .stdin(Stdio::null())
        .stderr(Stdio::null())
        .output()
        .map_err(|e| format!("cannot start `ps`: {e}"))?;
    if !output.status.success() {
        return Err("`ps` could not list the processes".to_string());
    }
    Ok(String::from_utf8_lossy(&output.stdout).into_owned())
}

/// The lines of `listed_processes` as numbers and names. A line that is not
/// two numbers and a name is passed over.
fn processes(listing: &str) -> Vec<(u32, u32, &str)> {
    listing
        .lines()
        .filter_map(|line| {
            let line = line.trim_start();
            let (pid, rest) = line.split_once(char::is_whitespace)?;
            let rest = rest.trim_start();
            let (parent, name) = rest.split_once(char::is_whitespace).unwrap_or((rest, ""));
            Some((pid.parse().ok()?, parent.parse().ok()?, name.trim()))
        })
        .collect()
}

/// The processes of `table` that descend from `root`, each with its name.
/// The root is not among them.
fn descendants(root: u32, table: &[(u32, u32, &str)]) -> Vec<(u32, String)> {
    let mut found: Vec<(u32, String)> = Vec::new();
    let mut parents = vec![root];
    while let Some(parent) = parents.pop() {
        for (pid, of, name) in table {
            // A process is never its own descendant, whatever the table
            // says, and none is taken twice: the walk ends.
            let new = *pid != root && found.iter().all(|(seen, _)| seen != pid);
            if *of == parent && new {
                found.push((*pid, (*name).to_string()));
                parents.push(*pid);
            }
        }
    }
    found
}

/// The pauses before `cargo package` is run again when the index of
/// crates.io did not resolve: two more runs, after 15 and 45 seconds.
const INDEX_PAUSES: [Duration; 2] = [Duration::from_secs(15), Duration::from_secs(45)];

/// Whether what `cargo package` printed says that the name of the index of
/// crates.io did not resolve.
///
/// `cargo package` asks the index before it writes the lock file of the
/// archive. On the machine this is developed on, `index.crates.io` stopped
/// resolving for moments at a time, at least four times on 2026-12-21 and
/// 22. Each time a full verification ended in this step, and the step
/// passed when it was run again. cargo tries again by itself, seconds
/// apart, and all of its tries fell inside the failure.
///
/// Nothing else is run again. A lock file that does not match, a manifest
/// that does not pack and a network error of another kind are not known to
/// pass the second time, and a step that is run until it passes says less.
fn index_did_not_resolve(output: &str) -> bool {
    output
        .lines()
        .any(|line| line.contains("Could not resolve host") && line.contains("index.crates.io"))
}

/// How long to wait before `cargo package` is run again, after it ended in
/// `exit` having printed `output` and having been run again `again` times
/// already. `None` when it is not run again: it passed, it failed for
/// another reason than the index, or the pauses are used up.
fn pause_before_another_run(exit: &Exit, output: &str, again: usize) -> Option<Duration> {
    // A run that was ended for its time has no time left for another.
    if matches!(exit, Exit::TimedOut(_)) {
        return None;
    }
    if exit.passed() || !index_did_not_resolve(output) {
        return None;
    }
    INDEX_PAUSES.get(again).copied()
}

/// Runs `cargo package` through `run`, which gives how it ended and what it
/// printed, and runs it again after each pause `pause_before_another_run`
/// asks for. Each run that is made again is written to `log`, so that a step
/// that took a minute longer says why. `wait` is given the pause to sit out.
fn until_the_index_resolves(
    log: &mut File,
    run: &mut dyn FnMut(&mut File) -> (Exit, String),
    wait: &mut dyn FnMut(Duration),
) -> Exit {
    let mut again = 0;
    loop {
        let (exit, printed) = run(log);
        let Some(pause) = pause_before_another_run(&exit, &printed, again) else {
            return exit;
        };
        again += 1;
        let _ = writeln!(
            log,
            "index.crates.io did not resolve: `cargo package` is run again in {} s ({again} of {})",
            pause.as_secs(),
            INDEX_PAUSES.len()
        );
        wait(pause);
    }
}

/// What the file at `path` holds from byte `from` on: what a command wrote
/// to a log that was `from` bytes long when it started. Empty when the file
/// cannot be read, and what cannot be read is not run again.
fn written_since(path: &Path, from: u64) -> String {
    let Ok(bytes) = fs::read(path) else {
        return String::new();
    };
    let from = usize::try_from(from).map_or(bytes.len(), |from| from.min(bytes.len()));
    String::from_utf8_lossy(&bytes[from..]).into_owned()
}

/// Packs the library, unpacks it in the temporary directory and runs its
/// tests there. Inside the repository cargo would treat the unpacked crate
/// as a stray member of this workspace. `unpacked_dir` says which directory.
/// `log_path` is where `log` is, to read back what `cargo package` printed.
fn packaged_crate(root: &Path, log: &mut File, log_path: &Path, until: Until) -> Exit {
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
    //
    // It is the one command here that needs the network, and it is run again
    // when the index did not resolve: see `index_did_not_resolve`.
    let packed = until_the_index_resolves(
        log,
        &mut |log| {
            let from = log.metadata().map_or(u64::MAX, |log| log.len());
            let exit = command(
                root,
                &["cargo", "package", "-p", "forklite", "--locked", "--no-verify", "--allow-dirty"],
                &[],
                None,
                log,
                until,
            );
            (exit, written_since(log_path, from))
        },
        // Not past the end of the step: the run after the pause would not
        // be started then.
        &mut |pause| std::thread::sleep(until.at_most(pause)),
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
    let extracted = command(&unpacked, &["tar", "-xzf", "-"], &[], Some(input), log, until);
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
        until,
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
        let exit = command(&dir, &["forklite-no-such-program"], &[], None, &mut log, Until::NEVER);
        assert!(matches!(exit, Exit::NotRun(_)), "{exit:?}");
        assert!(!exit.passed());
    }

    #[test]
    fn the_exit_code_and_the_output_are_kept() {
        let dir = scratch("codes");
        let mut log = File::create(dir.join("log")).unwrap();
        let version = command(&dir, &["cargo", "--version"], &[], None, &mut log, Until::NEVER);
        assert_eq!(version, Exit::Code(0));
        let bad = command(&dir, &["cargo", "--no-such-flag"], &[], None, &mut log, Until::NEVER);
        assert!(matches!(bad, Exit::Code(code) if code != 0), "{bad:?}");
        assert!(!bad.passed());
        let text = fs::read_to_string(dir.join("log")).unwrap();
        assert!(text.contains("$ cargo --version\ncargo "), "{text}");
        assert!(text.contains("$ cargo --no-such-flag"), "{text}");
    }

    /// What `cargo package` printed on 2026-12-22 when the step failed with
    /// every other step of the full verification passed, with the path of
    /// the checkout made short. It exited with 101.
    const INDEX_NOT_RESOLVED: &str = "$ cargo package -p forklite --locked --no-verify --allow-dirty
   Packaging forklite v0.1.1 (C:\\checkout\\forklite)
    Updating crates.io index
warning: spurious network error (3 tries remaining): [6] Could not resolve hostname (Could not resolve host: index.crates.io)
warning: spurious network error (2 tries remaining): [6] Could not resolve hostname (Could not resolve host: index.crates.io)
warning: spurious network error (1 try remaining): [6] Could not resolve hostname (Could not resolve host: index.crates.io)
error: failed to prepare local package for uploading

Caused by:
  download of config.json failed

Caused by:
  [6] Could not resolve hostname (Could not resolve host: index.crates.io)
";

    /// What it prints when the lock file does not follow the manifest, as
    /// cargo 1.100.1 printed it for a crate made for the purpose. It exits
    /// with 101 then too, and a second run ends the same way.
    const LOCK_FILE_BEHIND: &str = "$ cargo package -p forklite --locked --no-verify --allow-dirty
error: cannot update the lock file C:\\checkout\\Cargo.lock because --locked was passed to prevent this
help: to generate the lock file without accessing the network, remove the --locked flag and use --offline instead.
";

    /// `until_the_index_resolves` over runs that end as `answers` say, one
    /// after the other: how it ended, how many runs were made, the seconds
    /// it was told to wait between them, and its log. A run past the last
    /// answer is a failure of the test.
    fn packed(name: &str, answers: &[(Exit, &str)]) -> (Exit, usize, Vec<u64>, String) {
        let path = scratch(name).join("log");
        let mut log = File::create(&path).unwrap();
        let mut runs = 0;
        let mut waited = Vec::new();
        let exit = until_the_index_resolves(
            &mut log,
            &mut |_| {
                let (exit, printed) = &answers[runs];
                runs += 1;
                (exit.clone(), (*printed).to_string())
            },
            &mut |pause| waited.push(pause.as_secs()),
        );
        (exit, runs, waited, fs::read_to_string(&path).unwrap())
    }

    #[test]
    fn packing_is_run_again_when_the_index_did_not_resolve() {
        let failed = Exit::Code(101);
        // It resolves the second time: one pause, and the step goes on.
        let (exit, runs, waited, log) =
            packed("index-once", &[(failed.clone(), INDEX_NOT_RESOLVED), (Exit::Code(0), "")]);
        assert_eq!((exit, runs, waited), (Exit::Code(0), 2, vec![15]));
        assert!(log.contains("`cargo package` is run again in 15 s (1 of 2)"), "{log}");
        // It never resolves: two more runs, and the failure is the step's.
        let never = [0; 3].map(|_| (failed.clone(), INDEX_NOT_RESOLVED));
        let (exit, runs, waited, log) = packed("index-never", &never);
        assert_eq!((exit, runs, waited), (failed, 3, vec![15, 45]));
        assert!(log.contains("`cargo package` is run again in 45 s (2 of 2)"), "{log}");
    }

    #[test]
    fn packing_is_not_run_again_for_another_reason() {
        let failed = Exit::Code(101);
        let once = |name: &str, exit: &Exit, printed: &str| {
            let (ended, runs, waited, log) = packed(name, &[(exit.clone(), printed)]);
            assert_eq!((&ended, runs, waited), (exit, 1, vec![]), "{name}");
            assert!(!log.contains("run again"), "{name}: {log}");
        };
        once("lock-behind", &failed, LOCK_FILE_BEHIND);
        once("no-output", &failed, "");
        once("killed", &Exit::Killed, INDEX_NOT_RESOLVED.replace("index.crates.io", "x").as_str());
        once("not-started", &Exit::NotRun("cannot start `cargo`".to_string()), "");
        // Another host that does not resolve is another failure.
        let other_host = INDEX_NOT_RESOLVED.replace("index.crates.io", "static.crates.io");
        once("other-host", &failed, &other_host);
        // A try of cargo's own that failed, in a run that then passed.
        once("passed", &Exit::Code(0), INDEX_NOT_RESOLVED);
    }

    #[test]
    fn what_a_command_printed_is_read_from_where_it_started() {
        let dir = scratch("written-since");
        let path = dir.join("log");
        let mut log = File::create(&path).unwrap();
        let version = command(&dir, &["cargo", "--version"], &[], None, &mut log, Until::NEVER);
        assert_eq!(version, Exit::Code(0));
        let from = log.metadata().unwrap().len();
        assert!(from > 0, "the first command wrote nothing");
        let bad = command(&dir, &["cargo", "--no-such-flag"], &[], None, &mut log, Until::NEVER);
        assert!(!bad.passed());
        let printed = written_since(&path, from);
        assert!(printed.starts_with("$ cargo --no-such-flag\n"), "{printed}");
        assert!(!printed.contains("--version"), "{printed}");
        // Past the end, and a file that is not there: nothing, and so no
        // reason to run anything again.
        assert_eq!(written_since(&path, u64::MAX), "");
        assert_eq!(written_since(&dir.join("no-such-log"), 0), "");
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
            let action = Action::Command { argv, env: &[] };
            let step = Step { name, action, modes: &[], limit: None };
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

    /// Set for `the_program_that_hangs`: the file it writes to while it runs.
    const BEATS: &str = "XTASK_TEST_BEATS";
    /// Set as well when it is to start a second one, which is then the one
    /// that writes.
    const STARTS_ANOTHER: &str = "XTASK_TEST_STARTS_ANOTHER";
    /// How long the program hangs when nothing ends it.
    const HANGS_FOR: Duration = Duration::from_secs(20);

    /// The words that start this test program again as the program that
    /// hangs: every machine that runs these tests has it, and no other
    /// program that sleeps is the same on Windows and on Linux.
    fn hanging_program() -> Vec<String> {
        let program = std::env::current_exe().unwrap();
        [program.to_str().unwrap(), "run::tests::the_program_that_hangs", "--exact", "--ignored"]
            .map(str::to_string)
            .to_vec()
    }

    /// Not a check of anything: the program the tests of the time limit run.
    /// A plain run leaves it out, and without the variable it ends at once.
    ///
    /// It appends a byte to a file every few milliseconds, so that a test can
    /// tell whether it is still running. It ends by itself after twenty
    /// seconds, and at once when a test tells it to: see `Released`.
    #[test]
    #[ignore = "the program that the tests of the time limit run; it checks nothing"]
    fn the_program_that_hangs() {
        let Some(beats) = std::env::var_os(BEATS) else { return };
        if std::env::var_os(STARTS_ANOTHER).is_some() {
            // As `cargo test` is to the program of a test: it starts the one
            // that hangs and waits.
            let words = hanging_program();
            let mut other = process::command(&words[0]);
            other.args(&words[1..]).env_remove(STARTS_ANOTHER).stdin(Stdio::null());
            let _ = other.spawn().unwrap().wait();
            return;
        }
        let told_to_end = Path::new(&beats).with_extension("end");
        let started = Instant::now();
        while started.elapsed() < HANGS_FOR && !told_to_end.exists() {
            let mut file = File::options().append(true).create(true).open(&beats).unwrap();
            file.write_all(b".").unwrap();
            drop(file);
            std::thread::sleep(Duration::from_millis(20));
        }
    }

    /// Tells the program that writes this file to end, when the test that
    /// holds it is over, however it ended. A test that fails because the
    /// program was left running would otherwise leave it running, and on
    /// Windows a program that runs holds its file: the next build of these
    /// tests could not replace it. A test that passed has removed the
    /// directory, and there is nobody to tell.
    struct Released(PathBuf);

    impl Drop for Released {
        fn drop(&mut self) {
            if fs::write(self.0.with_extension("end"), "").is_ok() {
                std::thread::sleep(Duration::from_millis(200));
            }
        }
    }

    /// How much the program that hangs has written.
    fn beats(file: &Path) -> u64 {
        fs::metadata(file).map_or(0, |written| written.len())
    }

    /// Whether nothing writes `file` any more: not a byte in the time of
    /// twenty.
    fn has_stopped(file: &Path) -> bool {
        let before = beats(file);
        std::thread::sleep(Duration::from_millis(400));
        beats(file) == before
    }

    #[test]
    fn a_command_still_running_at_its_limit_is_ended_and_has_timed_out() {
        let dir = scratch("limit");
        let file = dir.join("beats");
        let _released = Released(file.clone());
        let words = hanging_program();
        let argv: Vec<&str> = words.iter().map(String::as_str).collect();
        let env = [(BEATS, file.to_str().unwrap())];
        let mut log = File::create(dir.join("log")).unwrap();
        let limit = Duration::from_secs(1);
        let until = Until::from_now(Some(limit));

        let started = Instant::now();
        let exit = command(&dir, &argv, &env, None, &mut log, until);
        let took = started.elapsed();
        // Not a failure of the program, not a signal of another's, and not
        // a program that could not be started.
        assert_eq!(exit, Exit::TimedOut(limit));
        assert!(!exit.passed());
        // At the limit, and long before the program would have ended.
        assert!(took >= limit && took < HANGS_FOR / 2, "{took:?}");
        assert!(has_stopped(&file), "the program is still running");
        let written = beats(&file);

        // The step has no time left: its next command is not started.
        let next = command(&dir, &argv, &env, None, &mut log, until);
        assert_eq!(next, Exit::TimedOut(limit));
        assert!(has_stopped(&file) && beats(&file) == written, "the next command ran");

        let text = fs::read_to_string(dir.join("log")).unwrap();
        // The log says what ran, what was ended and why.
        assert!(text.starts_with(&format!("$ {}\n", argv.join(" "))), "{text}");
        assert!(text.contains("xtask: over the limit of 1.0 s: ending `"), "{text}");
        assert!(
            text.contains("xtask: not started: the step was over its limit of 1.0 s"),
            "{text}"
        );
        // And what the program printed before it was ended is still there.
        // A program that wrote to its file had printed this line before.
        if written > 0 {
            assert!(text.contains("running 1 test"), "{text}");
        }
        drop(log);
        fs::remove_dir_all(&dir).unwrap();
    }

    /// The step itself, as `cargo xtask verify` runs it: the limit is the
    /// one the step names, and it starts when the step does.
    #[test]
    fn a_step_is_held_to_the_limit_it_names() {
        let dir = scratch("limit-step");
        let file = dir.join("beats");
        let _released = Released(file.clone());
        // A step is made of words that live as long as the program. These
        // are made here, so they are leaked: once, in a test.
        let words: Vec<&'static str> =
            hanging_program().into_iter().map(|word| &*word.leak()).collect();
        let argv: &'static [&'static str] = words.leak();
        let beats: &'static str = file.to_str().unwrap().to_string().leak();
        let env: &'static [(&'static str, &'static str)] = vec![(BEATS, beats)].leak();
        let limit = Duration::from_secs(1);
        let hanging = Step {
            name: "hangs",
            action: Action::Command { argv, env },
            modes: &[],
            limit: Some(limit),
        };

        let log = dir.join("hangs.log");
        let started = Instant::now();
        let exit = super::step(&dir, &hanging, &log);
        let took = started.elapsed();
        assert_eq!(exit, Exit::TimedOut(limit));
        assert!(took >= limit && took < HANGS_FOR / 2, "{took:?}");
        assert!(has_stopped(&file), "the program is still running");
        let text = fs::read_to_string(&log).unwrap();
        assert!(text.contains("xtask: over the limit of 1.0 s: ending `"), "{text}");
        fs::remove_dir_all(&dir).unwrap();
    }

    #[test]
    fn a_command_that_ends_within_its_limit_is_judged_as_one_without() {
        let dir = scratch("limit-kept");
        let mut log = File::create(dir.join("log")).unwrap();
        let until = Until::from_now(Some(Duration::from_secs(600)));
        assert_eq!(
            command(&dir, &["cargo", "--version"], &[], None, &mut log, until),
            Exit::Code(0)
        );
        let bad = command(&dir, &["cargo", "--no-such-flag"], &[], None, &mut log, until);
        assert!(matches!(bad, Exit::Code(code) if code != 0), "{bad:?}");
        let missing = command(&dir, &["forklite-no-such-program"], &[], None, &mut log, until);
        assert!(matches!(missing, Exit::NotRun(_)), "{missing:?}");
        let text = fs::read_to_string(dir.join("log")).unwrap();
        assert!(text.contains("$ cargo --version\ncargo "), "{text}");
        assert!(!text.contains("xtask:"), "{text}");
    }

    /// `cargo test` is ended, and the program of the test that hangs is the
    /// one it started. With that one left running, the limit would end the
    /// step and leave the hang behind, holding the files of the build.
    #[test]
    fn ending_a_command_ends_the_processes_it_started() {
        let dir = scratch("limit-tree");
        let file = dir.join("beats");
        let _released = Released(file.clone());
        let words = hanging_program();
        let mut log = File::create(dir.join("log")).unwrap();
        let mut first = process::command(&words[0]);
        first.args(&words[1..]).env(BEATS, &file).env(STARTS_ANOTHER, "1").stdin(Stdio::null());
        first.stdout(log.try_clone().unwrap()).stderr(log.try_clone().unwrap());
        let mut first = first.spawn().unwrap();
        // Only the second program writes, so this is it running. Nothing
        // here depends on how fast the machine starts a program.
        let started = Instant::now();
        while beats(&file) == 0 {
            assert!(started.elapsed() < HANGS_FOR, "the second program never wrote");
            std::thread::sleep(Duration::from_millis(10));
        }

        end_tree(&mut first, &mut log);

        assert!(matches!(first.try_wait(), Ok(Some(_))), "the first program is still running");
        let text = fs::read_to_string(dir.join("log")).unwrap();
        assert!(has_stopped(&file), "the program it started is still running\n{text}");
        drop(log);
        fs::remove_dir_all(&dir).unwrap();
    }

    #[test]
    fn the_processes_below_one_are_found_by_who_started_whom() {
        // As `ps -A -o pid= -o ppid= -o comm=` prints: numbers padded on the
        // left, and a name that may hold spaces or be missing.
        let listing = "    1     0 init\n  100     1 cargo\n  101   100 rustc\n  \
                       102   100 /a path/with spaces\n  103   102 sh\n  200     1 other\n  \
                       201   200 cargo\nnot a line\n  104   103\n    0     0 kernel\n";
        let table = processes(listing);
        assert_eq!(table.len(), 9, "{table:?}");
        assert!(table.contains(&(102, 100, "/a path/with spaces")), "{table:?}");
        assert!(table.contains(&(104, 103, "")), "{table:?}");

        let mut below = descendants(100, &table);
        below.sort_unstable();
        let numbers: Vec<u32> = below.iter().map(|(pid, _)| *pid).collect();
        // Its own, however deep, and none of another's: not the process
        // itself, not its parent, not a second `cargo` beside it.
        assert_eq!(numbers, [101, 102, 103, 104]);
        assert_eq!(below[1].1, "/a path/with spaces");
        assert!(descendants(201, &table).is_empty());
        // A process listed as its own parent does not make the walk go on
        // for ever, and is not below itself.
        let numbers = |root| descendants(root, &table).len();
        assert_eq!((numbers(0), numbers(1)), (8, 7));
    }

    #[test]
    fn a_limit_is_written_in_minutes_when_it_is_whole_minutes() {
        assert_eq!(limit_text(Duration::from_secs(600)), "10 min");
        assert_eq!(limit_text(Duration::from_secs(60)), "1 min");
        assert_eq!(limit_text(Duration::from_secs(90)), "90.0 s");
        assert_eq!(limit_text(Duration::from_millis(1_500)), "1.5 s");
        assert_eq!(limit_text(Duration::ZERO), "0.0 s");
        // No limit is never over, and neither is one too far away to count.
        assert_eq!(Until::NEVER.over(), None);
        assert_eq!(Until::from_now(None).over(), None);
        assert_eq!(Until::from_now(Some(Duration::MAX)).over(), None);
        assert_eq!(Until::from_now(Some(Duration::ZERO)).over(), Some(Duration::ZERO));
        // A pause never runs past the end.
        let pause = Duration::from_secs(45);
        assert_eq!(Until::NEVER.at_most(pause), pause);
        assert!(Until::from_now(Some(Duration::from_secs(1))).at_most(pause) <= pause / 45);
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
