//! Repository tasks, run as `cargo xtask <command>` or through the `justfile`.
//!
//! Everything that needs a condition, an environment variable or a loop lives
//! here and not in a shell script, so that it behaves the same on Windows and
//! on Linux. The crate uses only `std`.

#![forbid(unsafe_code)]

mod bench_gate;
mod evidence;
mod gate;
mod guard;
mod guard_pr;
mod json;
mod process;
mod prove;
mod python;
mod run;
#[cfg(test)]
mod scratch;
mod selftest;
mod sqlite;
mod steps;
mod stop_hook;

use std::fs;
use std::io::{Read as _, Write as _};
use std::path::{Path, PathBuf};
use std::process::ExitCode;
use std::time::Instant;
use steps::Mode;

const USAGE: &str = "\
usage: cargo xtask <command>

  verify          format, lints and the quick tests
  verify --full   everything one machine can check on the pinned toolchain
  evidence        verify --full, then print the evidence file
  msrv            the library builds with the oldest supported toolchain
  miri            Miri over the library's unit tests
  asan            the tests under AddressSanitizer (Linux x86-64 only)
  tsan            the threaded tests under ThreadSanitizer (Linux x86-64 only)
  deny            the dependencies against deny.toml (needs the network)
  mutants         every mutant of the page table against its tests; minutes
  fuzz            the fuzz target of fuzz/ for five minutes (Linux only)
  sqlite-newest   the tests on the newest SQLite `cargo update` reaches, in a
                  copy of the tree (needs the network)
  sqlite-trunk    the tests on SQLite's trunk, cloned and built here (Linux
                  only, needs the network)
  seeds           the long differential run on seeds taken from the clock
  python          the Python package: lints, the wheel built, installed in a
                  new virtual environment and tested there (needs a Python
                  from 3.11 on, and the network)
  python-oldest   the wheel `python` built, installed on the oldest Python the
                  package declares and tested there (that one has to be the
                  Python of the machine; needs the network)
  python-tag      the tag of the wheel `python` built: manylinux, and for no
                  newer glibc than the wheels are meant for (Linux only)
  python-sdist    the source distribution of the Python package: built, compiled
                  in a new virtual environment and tested there (needs what
                  `python` needs)
  mcp             the MCP server of forklite-mcp/: built, installed beside the
                  wheel `python` built and tested there (needs the network)
  guard-bash      the hook that reads a shell command before an agent runs it
  stop-hook       the hook that verifies a changed tree when an agent ends its turn
  guard-pr        the protected paths a branch touches, and whose its commits are
  gate            in CI: every job the gate waits for ended in success
  prove           a check fails without its fix and passes with it (prove --help)
  selftest        one fault planted per rule, each caught by its check;
                  `selftest <words>` runs the cases with that in their name
  bench-gate      the timing claims as ratios, against bench/gate.toml; minutes

`verify` and `evidence` write target/verify/evidence.md and one log per step
under target/verify/logs/; the others do the same under target/verify/<name>/.
The exit code is 0 only when every step exited with 0. A step that runs
tests has a time limit (xtask/src/steps.rs); one still running then is ended
with the processes it started, the run fails, and its exit code is 124.";

/// What the command line asked for: what to run, and whether to print the
/// evidence file afterwards.
fn parse(args: &[&str]) -> Option<(Mode, bool)> {
    match args {
        ["verify"] => Some((Mode::Fast, false)),
        ["verify", "--full"] => Some((Mode::Full, false)),
        ["evidence"] => Some((Mode::Full, true)),
        ["msrv"] => Some((Mode::Msrv, false)),
        ["miri"] => Some((Mode::Miri, false)),
        ["asan"] => Some((Mode::Asan, false)),
        ["tsan"] => Some((Mode::Tsan, false)),
        ["deny"] => Some((Mode::Deny, false)),
        ["mutants"] => Some((Mode::Mutants, false)),
        ["fuzz"] => Some((Mode::Fuzz, false)),
        ["sqlite-newest"] => Some((Mode::NewestSqlite, false)),
        ["sqlite-trunk"] => Some((Mode::TrunkSqlite, false)),
        ["seeds"] => Some((Mode::Seeds, false)),
        ["python"] => Some((Mode::Python, false)),
        ["python-oldest"] => Some((Mode::PythonOldest, false)),
        ["python-tag"] => Some((Mode::PythonTag, false)),
        ["python-sdist"] => Some((Mode::PythonSdist, false)),
        ["mcp"] => Some((Mode::Mcp, false)),
        _ => None,
    }
}

fn main() -> ExitCode {
    let args: Vec<String> = std::env::args().skip(1).collect();
    let args: Vec<&str> = args.iter().map(String::as_str).collect();
    if args.as_slice() == ["guard-bash"] {
        return guard_bash();
    }
    if args.as_slice() == ["stop-hook"] {
        return stop_hook();
    }
    if args.as_slice() == ["guard-pr"] {
        return guard_pr();
    }
    if args.as_slice() == ["gate"] {
        return gate();
    }
    if let Some((&"prove", rest)) = args.split_first() {
        return prove(rest);
    }
    if let Some((&"selftest", rest)) = args.split_first() {
        return selftest(rest);
    }
    if args.as_slice() == ["bench-gate"] {
        return bench_gate();
    }
    let Some((mode, print_evidence)) = parse(&args) else {
        eprintln!("{USAGE}");
        return ExitCode::from(2);
    };
    if let Some(why) = mode.unsupported(std::env::consts::OS, std::env::consts::ARCH) {
        eprintln!("{why}");
        return ExitCode::FAILURE;
    }
    verify(mode, print_evidence)
}

/// The `PreToolUse` hook for shell commands (`.claude/settings.json`). It
/// reads the hook's JSON on standard input and answers the way the hook
/// protocol asks: exit 0 and no output to let the command run, exit 2 with the
/// reason on standard error to refuse it, or a JSON decision of "ask" to put
/// it to the person at the keyboard. When the input cannot be read the
/// command is refused, because a guard that fails open is not one.
fn guard_bash() -> ExitCode {
    let refused = |why: String| {
        eprintln!("{why}");
        ExitCode::from(2)
    };
    let mut input = String::new();
    if let Err(e) = std::io::stdin().read_to_string(&mut input) {
        return refused(format!("guard: cannot read the hook input: {e}"));
    }
    let input = match json::Json::parse(&input) {
        Ok(input) => input,
        Err(e) => return refused(format!("guard: the hook input is not JSON: {e}")),
    };
    let command =
        input.get("tool_input").and_then(|tool| tool.get("command")).and_then(json::Json::as_str);
    let Some(command) = command else {
        return refused("guard: the hook input has no `tool_input.command`".to_string());
    };
    // The command will run in the session's directory, so that is where the
    // branch and the clone's configuration are read.
    let dir = input
        .get("cwd")
        .and_then(json::Json::as_str)
        .map(PathBuf::from)
        .filter(|dir| dir.is_dir())
        .unwrap_or_else(repo_root);
    match guard::check(command, &guard::GitRepo { dir }) {
        Ok(()) => ExitCode::SUCCESS,
        Err(refusal) if refusal.asks_the_owner() => {
            println!("{}", ask(&refusal));
            ExitCode::SUCCESS
        }
        Err(refusal) => refused(format!(
            "Refused by this repository's guard (rule `{}`): {}. This is not a failure to work \
             around: say what was refused and let the owner decide.",
            refusal.rule, refusal.why
        )),
    }
}

/// The `Stop` hook (`.claude/settings.json`). Exit 0 lets the turn end; exit
/// 2 keeps it going, with standard error as the reason the agent is given.
/// Input that cannot be read ends the turn unchecked, with exit 1 so that the
/// person sees it: a hook that blocked on it would block every time.
fn stop_hook() -> ExitCode {
    let mut input = String::new();
    let read = std::io::stdin().read_to_string(&mut input).map_err(|e| e.to_string());
    let already_told = match read.and_then(|_| json::Json::parse(&input)) {
        Ok(input) => input.get("stop_hook_active") == Some(&json::Json::Bool(true)),
        Err(e) => {
            eprintln!("stop hook: the hook input cannot be read ({e}); the tree was not verified");
            return ExitCode::FAILURE;
        }
    };
    let root = repo_root();
    let tree = stop_hook::tree(&root);
    let last_green = stop_hook::last_green(&root);
    let decision = stop_hook::decide(already_told, tree.as_deref(), last_green.as_deref(), || {
        stop_hook::run_verify(&root)
    });
    match decision.blocks() {
        Some(reason) => {
            eprintln!("{reason}");
            ExitCode::from(2)
        }
        None => ExitCode::SUCCESS,
    }
}

/// The guard on a pull request (`xtask/src/guard_pr.rs`). CI says what to
/// compare and who the owner is through the environment; run by hand it
/// compares the checked-out commit with `origin/main` and does not check the
/// author.
fn guard_pr() -> ExitCode {
    let setting = |name: &str| std::env::var(name).ok().filter(|value| !value.is_empty());
    let base = setting("GUARD_BASE").unwrap_or_else(|| "origin/main".to_string());
    let head = setting("GUARD_HEAD").unwrap_or_else(|| "HEAD".to_string());
    let owner = setting("GUARD_OWNER");
    let approved = setting("GUARD_APPROVED").as_deref() == Some("true");
    match guard_pr::check(&repo_root(), &base, &head, owner.as_deref(), approved) {
        Ok(note) => {
            println!("{note}");
            ExitCode::SUCCESS
        }
        Err(why) => {
            eprintln!("{why}");
            ExitCode::FAILURE
        }
    }
}

/// The `gate` job of ci.yml: the results of the jobs it needs arrive as JSON
/// in `GATE_NEEDS`. Without the variable there is nothing to pass on.
fn gate() -> ExitCode {
    let Ok(needs) = std::env::var("GATE_NEEDS") else {
        eprintln!("gate: GATE_NEEDS is not set; this command is for the `gate` job of ci.yml");
        return ExitCode::FAILURE;
    };
    println!("{needs}");
    match gate::check(&needs) {
        Ok(note) => {
            println!("{note}");
            ExitCode::SUCCESS
        }
        Err(why) => {
            eprintln!("{why}");
            ExitCode::FAILURE
        }
    }
}

/// `cargo xtask prove`: the check after `--` fails with the named paths as
/// they are at the base, and passes on the tree as it is. Exit 0 only then.
fn prove(args: &[&str]) -> ExitCode {
    if args == ["--help"] {
        println!("{}", prove::USAGE);
        return ExitCode::SUCCESS;
    }
    let request = match prove::parse(args) {
        Ok(request) => request,
        Err(why) => {
            eprintln!("prove: {why}\n{}", prove::USAGE);
            return ExitCode::from(2);
        }
    };
    let outcome = match prove::run(&repo_root(), &request) {
        Ok(outcome) => outcome,
        Err(why) => {
            eprintln!("prove: {why}\nNOT PROVED: a run that could not be made proves nothing");
            return ExitCode::FAILURE;
        }
    };
    let check = request.check.join(" ");
    println!("$ {check}");
    println!("--- without the fix ({} as at {}):", request.without.join(", "), request.base);
    println!("{}", prove::tail(&outcome.without_log, 20));
    println!("--- with the fix (the working tree):");
    println!("{}", prove::tail(&outcome.with_log, 20));
    println!("--- logs: {} and {}", outcome.without_log.display(), outcome.with_log.display());
    println!("{}", outcome.verdict.line());
    if outcome.verdict == prove::Verdict::Proved { ExitCode::SUCCESS } else { ExitCode::FAILURE }
}

/// The hook's answer that puts the command to the person at the keyboard.
fn ask(refusal: &guard::Refusal) -> String {
    let reason = format!("{} (rule `{}` of this repository's guard)", refusal.why, refusal.rule);
    format!(
        "{{\"hookSpecificOutput\":{{\"hookEventName\":\"PreToolUse\",\"permissionDecision\":\"ask\",\"permissionDecisionReason\":{}}}}}",
        json::quote(&reason)
    )
}

/// The repository, found from where this crate was compiled.
/// Runs the cases of the self-test, all of them or those named.
fn selftest(args: &[&str]) -> ExitCode {
    let filter = (!args.is_empty()).then(|| args.join(" "));
    match selftest::run(&repo_root(), filter.as_deref()) {
        Ok(true) => {
            println!("PASSED: every planted fault was caught");
            ExitCode::SUCCESS
        }
        Ok(false) => {
            println!("FAILED: the verification let a planted fault through");
            ExitCode::FAILURE
        }
        Err(why) => {
            eprintln!(
                "selftest: {why}
FAILED: a run that could not be made shows nothing"
            );
            ExitCode::FAILURE
        }
    }
}

/// Measures the ratios of `bench/gate.toml` and holds each to its threshold.
fn bench_gate() -> ExitCode {
    let root = repo_root();
    let outcome = fs::read_to_string(root.join(bench_gate::THRESHOLDS))
        .map_err(|e| format!("cannot read {}: {e}", bench_gate::THRESHOLDS))
        .and_then(|text| bench_gate::thresholds(&text))
        .and_then(|thresholds| {
            let measured = bench_gate::measure(&root)?;
            Ok((measured, bench_gate::verdicts(&measured, &thresholds)))
        });
    match outcome {
        Ok((measured, verdicts)) => {
            println!("{}", bench_gate::report(&measured, &verdicts));
            if verdicts.iter().all(|verdict| verdict.holds) {
                ExitCode::SUCCESS
            } else {
                ExitCode::FAILURE
            }
        }
        Err(why) => {
            eprintln!("bench-gate: {why}\nFAILED: a run that could not be made shows nothing");
            ExitCode::FAILURE
        }
    }
}

fn repo_root() -> PathBuf {
    Path::new(env!("CARGO_MANIFEST_DIR"))
        .parent()
        .map_or_else(|| PathBuf::from("."), Path::to_path_buf)
}

/// Where a run writes its logs and its evidence file. The run the stop hook
/// starts has a directory of its own: it can start while a run by hand is
/// still going, and each run clears its logs first.
fn output_dir(root: &Path, mode: Mode, for_stop_hook: bool) -> PathBuf {
    let verify = root.join("target").join("verify");
    match mode {
        Mode::Fast | Mode::Full if for_stop_hook => verify.join("stop-hook"),
        Mode::Fast | Mode::Full => verify,
        other => verify.join(other.name()),
    }
}

fn verify(mode: Mode, print_evidence: bool) -> ExitCode {
    let root = repo_root();
    let for_stop_hook = std::env::var_os(stop_hook::RUN_BY_HOOK).is_some();
    let dir = output_dir(&root, mode, for_stop_hook);
    let logs = dir.join("logs");
    // Logs of an earlier run must not be mistaken for this one's.
    if logs.exists()
        && let Err(e) = fs::remove_dir_all(&logs)
    {
        eprintln!("cannot clear {}: {e}", logs.display());
        return ExitCode::FAILURE;
    }
    if let Err(e) = fs::create_dir_all(&logs) {
        eprintln!("cannot create {}: {e}", logs.display());
        return ExitCode::FAILURE;
    }

    let context = evidence::Context::gather(&root, mode);
    // Read before the steps run, so that an edit made while they run is not
    // recorded as verified.
    let tree = matches!(mode, Mode::Fast | Mode::Full).then(|| stop_hook::tree(&root));
    let mut rows = Vec::new();
    let mut failed_logs = Vec::new();
    for (index, step) in steps::for_mode(mode).iter().enumerate() {
        print!("{:<18} ", step.name);
        let _ = std::io::stdout().flush();
        let log = logs.join(format!("{:02}-{}.log", index + 1, step.name));
        let started = Instant::now();
        let exit = run::step(&root, step, &log);
        let seconds = started.elapsed().as_secs_f64();
        println!("{:<12} {seconds:>5.0}s", evidence::exit_text(&exit));
        let tail = fs::read(&log)
            .map(|bytes| evidence::tail(&String::from_utf8_lossy(&bytes), evidence::TAIL_LINES))
            .unwrap_or_default();
        if !exit.passed() {
            failed_logs.push((step.name, log.clone()));
        }
        rows.push(evidence::Row {
            name: step.name.to_string(),
            command: step.command_line(),
            exit,
            seconds,
            tail,
        });
    }

    // Both sizes of `verify` contain the quick one, which is what the stop
    // hook would run.
    if let Some(tree) = &tree {
        stop_hook::record(&root, tree.as_deref(), evidence::passed(&rows));
    }

    let report = evidence::render(&context, &rows);
    let file = dir.join("evidence.md");
    if let Err(e) = fs::write(&file, &report) {
        // Without the file there is no evidence, whatever the steps did.
        eprintln!("cannot write {}: {e}", file.display());
        return ExitCode::FAILURE;
    }

    if print_evidence {
        println!("\n{report}");
    } else {
        for row in rows.iter().filter(|row| !row.exit.passed()) {
            println!("\n--- {}: {}\n{}", row.name, evidence::exit_text(&row.exit), row.tail);
        }
        println!("\n{}", evidence::verdict(&rows));
        println!("evidence: {}", file.display());
    }
    // On a CI runner nobody can open the log files afterwards, so the whole
    // output of each failed step goes to the job's log, folded.
    if std::env::var_os("GITHUB_ACTIONS").is_some() {
        for (name, log) in &failed_logs {
            let text = fs::read(log).map(|b| String::from_utf8_lossy(&b).into_owned());
            println!("::group::Full output of {name}");
            println!("{}", text.unwrap_or_else(|e| format!("cannot read {}: {e}", log.display())));
            println!("::endgroup::");
        }
    }
    exit_code(evidence::passed(&rows), evidence::timed_out(&rows))
}

/// How a run of steps exits: 0 when every step passed, and a code of its own
/// when a step was ended at its time limit, whatever the other steps did.
/// Such a run was cut short, and `prove` takes it for a run that could not
/// be made and not for a check that failed.
fn exit_code(passed: bool, timed_out: bool) -> ExitCode {
    match (passed, timed_out) {
        (true, _) => ExitCode::SUCCESS,
        (false, true) => ExitCode::from(run::TIMED_OUT_CODE),
        (false, false) => ExitCode::FAILURE,
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn every_mode_has_a_command_and_nothing_else_parses() {
        let commands: [&[&str]; 18] = [
            &["verify"],
            &["verify", "--full"],
            &["evidence"],
            &["msrv"],
            &["miri"],
            &["asan"],
            &["tsan"],
            &["deny"],
            &["mutants"],
            &["fuzz"],
            &["sqlite-newest"],
            &["sqlite-trunk"],
            &["seeds"],
            &["python"],
            &["python-oldest"],
            &["python-tag"],
            &["python-sdist"],
            &["mcp"],
        ];
        let reached: Vec<Mode> = commands.iter().map(|args| parse(args).unwrap().0).collect();
        for mode in Mode::ALL {
            assert!(reached.contains(&mode), "no command runs {}", mode.name());
        }
        for bad in [&[][..], &["verify", "--fast"], &["verify", "--full", "x"], &["test"]] {
            assert!(parse(bad).is_none(), "{bad:?}");
        }
    }

    #[test]
    fn a_run_that_timed_out_exits_with_a_code_of_its_own() {
        assert_eq!(exit_code(true, false), ExitCode::SUCCESS);
        assert_eq!(exit_code(false, false), ExitCode::FAILURE);
        // Also when another step failed in the usual way: the run was cut
        // short, and is not what a complete one would have been.
        assert_eq!(exit_code(false, true), ExitCode::from(124));
        assert_ne!(ExitCode::from(run::TIMED_OUT_CODE), ExitCode::FAILURE);
        assert!(USAGE.contains(&format!("its exit code is {}", run::TIMED_OUT_CODE)));
    }

    #[test]
    fn no_two_kinds_of_run_share_an_output_directory() {
        let root = Path::new("repo");
        let mut seen = vec![output_dir(root, Mode::Fast, true)];
        assert_eq!(seen[0], output_dir(root, Mode::Full, true));
        // Both sizes of `verify` by hand share one, as before.
        seen.push(output_dir(root, Mode::Fast, false));
        assert_eq!(seen[1], output_dir(root, Mode::Full, false));
        for mode in Mode::ALL {
            if !matches!(mode, Mode::Fast | Mode::Full) {
                seen.push(output_dir(root, mode, false));
            }
        }
        for (index, dir) in seen.iter().enumerate() {
            assert!(!seen[..index].contains(dir), "{} is used twice", dir.display());
        }
    }

    #[test]
    fn the_answer_that_asks_is_the_json_the_hook_protocol_names() {
        let refusal = guard::Refusal { rule: "cloud", why: "only with the \"owner\"".to_string() };
        let answer = json::Json::parse(&ask(&refusal)).unwrap();
        let decision = answer.get("hookSpecificOutput").unwrap();
        let field = |name| decision.get(name).and_then(json::Json::as_str);
        assert_eq!(field("hookEventName"), Some("PreToolUse"));
        assert_eq!(field("permissionDecision"), Some("ask"));
        assert_eq!(
            field("permissionDecisionReason"),
            Some("only with the \"owner\" (rule `cloud` of this repository's guard)")
        );
    }

    /// `just` is not needed to check the `justfile`: every recipe line must
    /// be a command this program accepts, so a recipe cannot name a command
    /// that was renamed or removed. CI calls `cargo xtask` directly.
    #[test]
    fn every_recipe_is_one_xtask_command() {
        let path = concat!(env!("CARGO_MANIFEST_DIR"), "/../justfile");
        let text = fs::read_to_string(path).unwrap();
        let mut recipes = 0;
        for line in text.lines().filter(|line| line.starts_with("    ")) {
            let line = line.trim();
            if line == "@just --list" {
                continue;
            }
            let words: Vec<&str> = line.split_whitespace().collect();
            assert_eq!(words[..2], ["cargo", "xtask"], "`{line}` in {path}");
            // These two are not lists of steps, so `parse` does not know them.
            let known = parse(&words[2..]).is_some()
                || words[2..] == ["selftest"]
                || words[2..] == ["bench-gate"];
            assert!(known, "`{line}` is not a command of xtask");
            recipes += 1;
        }
        assert!(recipes >= 6, "found only {recipes} recipe lines in {path}");
    }

    /// A file of `.github/`, with the line ends of a Windows checkout taken
    /// for what they are.
    fn github_file(name: &str) -> String {
        let path = format!("{}/../.github/{name}", env!("CARGO_MANIFEST_DIR"));
        fs::read_to_string(&path).unwrap_or_else(|e| panic!("{path}: {e}")).replace("\r\n", "\n")
    }

    /// What follows `jobs:` in a workflow, and the names of its jobs: the
    /// keys indented by exactly two spaces.
    fn jobs_of(workflow: &str) -> (&str, Vec<&str>) {
        let after_jobs = workflow.split_once("\njobs:\n").expect("a `jobs:` key").1;
        let jobs = after_jobs
            .lines()
            .filter(|line| line.starts_with("  ") && !line.starts_with("   "))
            .filter_map(|line| line.trim().strip_suffix(':'))
            .collect();
        (after_jobs, jobs)
    }

    /// The events of pull requests a workflow starts on, as its one line
    /// `types: [..]` lists them.
    fn pull_request_types(workflow: &str) -> Vec<&str> {
        let mut lists = workflow.lines().filter_map(|line| line.trim().strip_prefix("types: ["));
        let list = lists.next().and_then(|rest| rest.strip_suffix(']')).expect("`types: [..]`");
        assert!(lists.next().is_none(), "more than one `types: [..]` line");
        list.split(',').map(str::trim).collect()
    }

    /// A job that the gate does not wait for could fail without failing the
    /// check that branch protection requires of ci.yml.
    #[test]
    fn the_gate_needs_every_other_job() {
        let text = github_file("workflows/ci.yml");
        let (after_jobs, jobs) = jobs_of(&text);
        assert!(jobs.contains(&"gate") && jobs.len() > 1, "jobs found: {jobs:?}");
        let gate = after_jobs.split_once("\n  gate:\n").expect("a `gate` job").1;
        let needs = gate
            .lines()
            .find_map(|line| line.trim().strip_prefix("needs: ["))
            .and_then(|rest| rest.strip_suffix(']'))
            .expect("`needs: [..]` on one line in the gate job");
        let needed: Vec<&str> = needs.split(',').map(str::trim).collect();
        let others: Vec<&str> = jobs.iter().copied().filter(|job| *job != "gate").collect();
        assert_eq!(needed, others, "the gate must need every other job, in order");
        assert!(gate.contains("if: always()"), "the gate must run when a job it needs failed");
        // The decision is `gate::check`, which passes on `success` alone. An
        // expression in the workflow that lists the results that fail passed
        // a job GitHub had abandoned.
        assert!(
            gate.contains("GATE_NEEDS: ${{ toJSON(needs) }}") && gate.contains("cargo xtask gate"),
            "the gate must hand every result to `cargo xtask gate`"
        );
        assert!(!gate.contains("contains(needs"), "the gate decides in xtask, not in the workflow");
    }

    /// The owner's label on a pull request is read by one job, `guard`. While
    /// ci.yml started on a label for that job's sake, the label ran every
    /// other job again on commits that had not changed. And a guard that
    /// started on a label alone would leave a commit pushed after the label
    /// without the check the ruleset requires.
    #[test]
    fn a_label_starts_the_guard_and_nothing_else() {
        let ci = github_file("workflows/ci.yml");
        assert_eq!(
            pull_request_types(&ci),
            ["opened", "synchronize", "reopened"],
            "ci.yml must start when the commits of a pull request change, and on no label"
        );
        let (_, ci_jobs) = jobs_of(&ci);
        assert!(!ci_jobs.contains(&"guard"), "`guard` is a workflow of its own: {ci_jobs:?}");

        let guard = github_file("workflows/guard.yml");
        assert_eq!(
            pull_request_types(&guard),
            ["opened", "synchronize", "reopened", "labeled", "unlabeled"],
            "guard.yml must start when the commits or the labels of a pull request change"
        );
        let (job, guard_jobs) = jobs_of(&guard);
        // The name of the job is the name of the check the ruleset requires.
        assert_eq!(guard_jobs, ["guard"], "guard.yml is one job, named as the required check");
        assert!(job.contains("run: cargo xtask guard-pr"), "the guard decides in xtask");
        assert!(
            job.contains("contains(github.event.pull_request.labels.*.name, 'owner-approved')"),
            "the guard must be told whether the owner's label is on the pull request"
        );
    }

    /// While the guard ran from the pull request's own checkout, a pull
    /// request that rewrote `guard_pr.rs` was judged by what it had written.
    /// The job checks out the branch the pull request targets, and is told
    /// the commits of the pull request as a commit to read.
    #[test]
    fn the_guard_runs_from_the_branch_a_pull_request_targets() {
        let guard = github_file("workflows/guard.yml");
        let (job, _) = jobs_of(&guard);
        let checked_out: Vec<&str> =
            job.lines().filter_map(|line| line.trim().strip_prefix("ref: ")).collect();
        assert_eq!(
            checked_out,
            ["${{ github.base_ref }}"],
            "the guard must check out the branch the pull request targets, and nothing else"
        );
        assert!(
            job.contains("GUARD_BASE: origin/${{ github.base_ref }}")
                && job.contains("GUARD_HEAD: ${{ github.event.pull_request.head.sha }}"),
            "the guard must be told the two commits to compare"
        );
        assert!(
            job.contains("git fetch --no-tags origin \"+refs/pull/${NUMBER}/head:"),
            "the commits of a pull request from a fork are not in a checkout of the base"
        );
    }

    /// A hosted macOS runner is not always assigned, and a job that waited
    /// for one ended as cancelled: a red mark on a pull request that no merge
    /// waited for. The macOS wheel is built every week and by hand.
    #[test]
    fn no_macos_wheel_is_built_for_a_pull_request() {
        let wheels = github_file("workflows/wheels.yml");
        let (job, jobs) = jobs_of(&wheels);
        assert_eq!(jobs, ["wheel"], "wheels.yml is one job, a matrix of platforms");
        assert!(
            job.contains("platform: [linux-x86_64, linux-aarch64, windows-x86_64, macos-arm64]"),
            "the four platforms a wheel is for, macOS among them"
        );
        // What takes the macOS entry out, and for a pull request alone.
        let exclude =
            "- platform: ${{ github.event_name == 'pull_request' && 'macos-arm64' || 'none' }}";
        assert!(job.contains(exclude), "the matrix must leave macOS out on a pull request");
        // GitHub applies `include` after `exclude`, so an entry it names is
        // put back whatever was left out.
        let keys: Vec<&str> = job
            .lines()
            .map(str::trim)
            .filter(|line| !line.starts_with('#'))
            .filter_map(|line| line.strip_suffix(':'))
            .collect();
        assert!(!keys.contains(&"include"), "an `include` would put the macOS entry back");
        // Left out of pull requests, it is still built: weekly and on demand.
        let events = wheels.split_once("\njobs:\n").unwrap().0;
        assert!(events.contains("\n  schedule:\n"), "the weekly run builds the four wheels");
        assert!(events.contains("\n  workflow_dispatch:\n"), "and so does a run by hand");
    }

    /// The steps of a job in their order: what each uses, or the one line it
    /// runs. A step that runs several lines is `|`.
    fn steps_of(job: &str) -> Vec<&str> {
        job.lines()
            .map(|line| line.trim().trim_start_matches("- "))
            .filter_map(|line| line.strip_prefix("uses: ").or_else(|| line.strip_prefix("run: ")))
            .collect()
    }

    /// Where the first step of `steps` that starts with `what` is.
    fn first(steps: &[&str], what: &str) -> usize {
        let found = steps.iter().position(|step| step.starts_with(what));
        found.unwrap_or_else(|| panic!("no step `{what}` in {steps:?}"))
    }

    /// The Linux wheels are built where the oldest glibc they are for is the
    /// only one there is, and tested there. The image that has it comes from
    /// outside the repository, so it is held to its content and not to a tag,
    /// which PyPA moves with every new image.
    #[test]
    fn the_linux_wheels_are_built_in_an_image_with_the_glibc_they_are_for() {
        let wheels = github_file("workflows/wheels.yml");
        let (job, _) = jobs_of(&wheels);
        let line = job
            .lines()
            .find_map(|line| line.strip_prefix("    container: "))
            .expect("`container:` on one line in the job");
        // An empty text is no container. Without it the other platforms would
        // be given a null, which the runner does not take.
        let images = line
            .strip_prefix("${{ fromJSON('")
            .and_then(|rest| rest.strip_suffix("')[matrix.platform] || '' }}"))
            .expect("the image of each platform, or an empty text");
        let Ok(json::Json::Object(images)) = json::Json::parse(images) else {
            panic!("not a JSON object: {images}");
        };
        let platforms: Vec<&str> = images.iter().map(|(name, _)| name.as_str()).collect();
        assert_eq!(platforms, ["linux-x86_64", "linux-aarch64"], "the Linux platforms, no other");
        let (major, minor) = python::OLDEST_GLIBC;
        for (platform, image) in &images {
            let arch = platform.strip_prefix("linux-").unwrap();
            let named = format!("quay.io/pypa/manylinux_{major}_{minor}_{arch}@sha256:");
            let digest = image.as_str().and_then(|image| image.strip_prefix(&named));
            assert!(
                digest.is_some_and(|d| d.len() == 64 && d.chars().all(|c| c.is_ascii_hexdigit())),
                "{platform}: the image must be `{named}` and a digest"
            );
        }
        // And what is run to install Rust there is held to its content too.
        assert!(job.contains("| sha256sum --check"), "rustup-init is run without being checked");
    }

    /// The wheel is built once and says that it serves every Python from the
    /// oldest one declared on. While the tests ran on the Python of the
    /// runner alone, nothing had tried it on the oldest.
    #[test]
    fn each_wheel_is_tested_on_the_oldest_python_before_it_is_kept() {
        let wheels = github_file("workflows/wheels.yml");
        let (job, _) = jobs_of(&wheels);
        let steps = steps_of(job);
        // Built with the Python the job starts with, and only then the oldest
        // one is put on the PATH.
        let built = steps.iter().position(|step| *step == "cargo xtask python").unwrap();
        let other = first(&steps, "actions/setup-python@");
        let oldest = first(&steps, "cargo xtask python-oldest");
        let kept = first(&steps, "actions/upload-artifact@");
        assert!(built < other && other < oldest && oldest < kept, "{steps:?}");

        let manifest = concat!(env!("CARGO_MANIFEST_DIR"), "/../python/pyproject.toml");
        let manifest = fs::read_to_string(manifest).unwrap();
        let declared = python::oldest_declared(&manifest).expect("a `requires-python` line");
        assert!(
            job.contains(&format!("\n          python-version: \"{declared}\"\n")),
            "the workflow must ask for {declared}, the oldest Python the package declares"
        );
        // The image of the Linux jobs has it, under the name of its ABI.
        let abi = format!("cp{}", declared.replace('.', ""));
        assert!(
            job.contains(&format!(
                "run: echo \"/opt/python/{abi}-{abi}/bin\" >> \"$GITHUB_PATH\"\n"
            )),
            "the Linux jobs must put {declared} on the PATH"
        );
    }

    /// The Linux wheels are tested on the newest Python of the image too.
    /// Which one is the newest no test here can tell, but the texts that say
    /// what a wheel was tested on name the one the workflow takes.
    #[test]
    fn the_texts_state_the_newer_python_of_the_linux_wheels() {
        let wheels = github_file("workflows/wheels.yml");
        let (job, _) = jobs_of(&wheels);
        let (before, _) = job.split_once("\n      - run: cargo xtask python\n").unwrap();
        let mut paths = before.lines().filter_map(|line| line.split_once("/opt/python/"));
        let path = paths.next().expect("a Python of the image on the PATH").1;
        assert!(paths.next().is_none(), "one Python builds the wheel");
        let abi = path.split('/').next().unwrap();
        // The free-threaded one has a `t` at its end and takes no such wheel.
        let (python, same) = abi.split_once('-').unwrap();
        assert_eq!(python, same, "the CPython with the interpreter lock");
        let minor: u32 = python.strip_prefix("cp3").and_then(|minor| minor.parse().ok()).unwrap();
        let version = format!("3.{minor}");

        let manifest = concat!(env!("CARGO_MANIFEST_DIR"), "/../python/pyproject.toml");
        let manifest = fs::read_to_string(manifest).unwrap();
        let oldest = python::oldest_declared(&manifest).expect("a `requires-python` line");
        assert_ne!(oldest, version, "the wheel is tested on two Pythons");

        let words = |text: &str| {
            let words = text.split_whitespace().filter(|word| *word != "#");
            words.collect::<Vec<_>>().join(" ")
        };
        let readme = concat!(env!("CARGO_MANIFEST_DIR"), "/../python/README.md");
        let readme = words(&fs::read_to_string(readme).unwrap());
        let head = words(wheels.split_once("\non:\n").unwrap().0);
        for (file, text, says) in [
            ("python/README.md", &readme, format!("on one more: {version} for Linux")),
            ("wheels.yml", &head, format!("for Linux, the {version} of the image")),
            ("wheels.yml", &head, format!("several CPythons, {oldest} and {version} among them")),
        ] {
            assert!(text.contains(&says), "{file} does not say `{says}`");
        }
    }

    /// Who has no wheel for their system is given the source distribution, so
    /// one that is kept was compiled and tested. It is of sources alone, for
    /// any platform, and one job is enough.
    #[test]
    fn the_source_distribution_is_tested_before_it_is_kept() {
        let wheels = github_file("workflows/wheels.yml");
        let (job, _) = jobs_of(&wheels);
        let on = "\n      - if: matrix.platform == 'linux-x86_64'\n        ";
        let tested = job.find(&format!("{on}run: cargo xtask python-sdist\n"));
        let kept = job.find(&format!("{on}uses: actions/upload-artifact@"));
        assert!(tested.is_some() && tested < kept, "tested at {tested:?}, kept at {kept:?}");
        assert!(job.contains("\n          path: target/python-sdist/dist/*.tar.gz\n"));
    }

    /// maturin gives a wheel that fits no glibc a tag that no package index
    /// takes, and passes. So the tag of each Linux wheel is read before the
    /// wheel is kept, on every platform of the matrix that is Linux.
    #[test]
    fn the_tag_of_each_linux_wheel_is_read_before_it_is_kept() {
        let wheels = github_file("workflows/wheels.yml");
        let (job, _) = jobs_of(&wheels);
        let steps = steps_of(job);
        let built = steps.iter().position(|step| *step == "cargo xtask python").unwrap();
        let read = first(&steps, "cargo xtask python-tag");
        let kept = first(&steps, "actions/upload-artifact@");
        assert!(built < read && read < kept, "{steps:?}");
        assert!(
            job.contains(
                "\n      - if: runner.os == 'Linux'\n        run: cargo xtask python-tag\n"
            ),
            "the step must run on every Linux runner"
        );
    }

    /// What a workflow runs from outside the repository: actions of GitHub
    /// itself, each at a commit. A tag can be moved to another commit, so the
    /// version is a comment for a person and not what is run.
    #[test]
    fn every_action_is_of_github_and_held_to_a_commit() {
        let dir = concat!(env!("CARGO_MANIFEST_DIR"), "/../.github/workflows");
        let mut used = 0;
        for entry in fs::read_dir(dir).unwrap() {
            let name = entry.unwrap().file_name().into_string().unwrap();
            let workflow = github_file(&format!("workflows/{name}"));
            let lines = workflow.lines().map(|line| line.trim().trim_start_matches("- "));
            for action in lines.filter_map(|line| line.strip_prefix("uses: ")) {
                let (what, version) = action.split_once(" # ").unwrap_or((action, ""));
                let (of, commit) = what.split_once('@').unwrap_or((what, ""));
                assert!(of.starts_with("actions/"), "{name}: `{of}` is not GitHub's own");
                assert!(
                    commit.len() == 40 && commit.chars().all(|c| c.is_ascii_hexdigit()),
                    "{name}: `{action}` is not held to a commit"
                );
                assert!(version.starts_with('v'), "{name}: `{action}` does not say its version");
                used += 1;
            }
        }
        assert!(used >= 10, "found only {used} actions");
    }

    /// The library's tests run on macOS every week and by hand. For a pull
    /// request they do not, for the reason above, and so no job of ci.yml,
    /// which the gate waits for, is on macOS.
    #[test]
    fn the_library_is_tested_on_macos_weekly_and_not_for_a_pull_request() {
        // Which workflows name a macOS runner, comments left out.
        let dir = concat!(env!("CARGO_MANIFEST_DIR"), "/../.github/workflows");
        let mut on_macos: Vec<String> = fs::read_dir(dir)
            .unwrap()
            .map(|entry| entry.unwrap().file_name().into_string().unwrap())
            .filter(|name| {
                github_file(&format!("workflows/{name}"))
                    .lines()
                    .any(|line| !line.trim().starts_with('#') && line.contains("macos-"))
            })
            .collect();
        on_macos.sort();
        assert_eq!(on_macos, ["weekly.yml", "wheels.yml"], "workflows with a job on macOS");

        let weekly = github_file("workflows/weekly.yml");
        let (after_jobs, jobs) = jobs_of(&weekly);
        let after = after_jobs.split_once("\n  macos:\n").expect("a `macos` job").1;
        let (job, rest) = after.split_once("\n\n").expect("a job after `macos`");
        assert!(job.contains("\n    runs-on: macos-latest\n"), "the job runs on macOS");
        assert!(
            job.contains("\n    if: github.event_name != 'pull_request'\n"),
            "the macOS job must not run for a pull request"
        );
        assert!(
            job.contains("run: cargo xtask evidence\n"),
            "it runs what the `verify` job of ci.yml runs"
        );
        let before = after_jobs.split_once("\n  macos:\n").unwrap().0;
        for others in [before, rest] {
            assert!(!others.contains("runs-on: macos"), "one job of weekly.yml is on macOS");
        }
        let events = weekly.split_once("\njobs:\n").unwrap().0;
        assert!(events.contains("\n  schedule:\n"), "it runs every week");
        assert!(events.contains("\n  workflow_dispatch:\n"), "and when started by hand");

        // Nobody watches a weekly run. The issue it opens covers every job,
        // and a macOS job that got no runner, which `failure()` does not.
        let report = after_jobs.split_once("\n  report:\n").expect("a `report` job").1;
        let others: Vec<&str> = jobs.iter().copied().filter(|job| *job != "report").collect();
        assert!(
            report.contains(&format!("needs: [{}]\n", others.join(", "))),
            "the report must need every other job, in order: {others:?}"
        );
        assert!(
            report.contains("(failure() || needs.macos.result != 'success')"),
            "a macOS job that did not run must be reported"
        );
    }

    /// The gate does not wait for `guard`, so only the ruleset makes a merge
    /// wait for it. What this holds is the record in the repository; that the
    /// ruleset on GitHub equals its record is the owner's to keep.
    #[test]
    fn the_ruleset_on_record_requires_the_gate_and_the_guard() {
        let ruleset = json::Json::parse(&github_file("rulesets/main.json")).unwrap();
        let Some(json::Json::Array(rules)) = ruleset.get("rules") else {
            panic!("no `rules` array in the ruleset");
        };
        let checks = rules
            .iter()
            .find(|rule| {
                rule.get("type").and_then(json::Json::as_str) == Some("required_status_checks")
            })
            .and_then(|rule| rule.get("parameters"))
            .and_then(|parameters| parameters.get("required_status_checks"));
        let Some(json::Json::Array(checks)) = checks else {
            panic!("no list of required checks in the ruleset");
        };
        let contexts: Vec<Option<&str>> =
            checks.iter().map(|check| check.get("context").and_then(json::Json::as_str)).collect();
        assert_eq!(contexts, [Some("gate"), Some("guard")]);
    }
}
