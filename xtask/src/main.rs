//! Repository tasks, run as `cargo xtask <command>` or through the `justfile`.
//!
//! Everything that needs a condition, an environment variable or a loop lives
//! here and not in a shell script, so that it behaves the same on Windows and
//! on Linux. The crate uses only `std`.

mod evidence;
mod guard;
mod json;
mod run;
mod steps;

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
  miri            Miri over the page table
  asan            the tests under AddressSanitizer (Linux x86-64 only)
  tsan            the threaded tests under ThreadSanitizer (Linux x86-64 only)
  guard-bash      the hook that reads a shell command before an agent runs it

`verify` and `evidence` write target/verify/evidence.md and one log per step
under target/verify/logs/; the others do the same under target/verify/<name>/.
The exit code is 0 only when every step exited with 0.";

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
        _ => None,
    }
}

fn main() -> ExitCode {
    let args: Vec<String> = std::env::args().skip(1).collect();
    let args: Vec<&str> = args.iter().map(String::as_str).collect();
    if args.as_slice() == ["guard-bash"] {
        return guard_bash();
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

/// The hook's answer that puts the command to the person at the keyboard.
fn ask(refusal: &guard::Refusal) -> String {
    let reason = format!("{} (rule `{}` of this repository's guard)", refusal.why, refusal.rule);
    format!(
        "{{\"hookSpecificOutput\":{{\"hookEventName\":\"PreToolUse\",\"permissionDecision\":\"ask\",\"permissionDecisionReason\":{}}}}}",
        json::quote(&reason)
    )
}

/// The repository, found from where this crate was compiled.
fn repo_root() -> PathBuf {
    Path::new(env!("CARGO_MANIFEST_DIR"))
        .parent()
        .map_or_else(|| PathBuf::from("."), Path::to_path_buf)
}

fn verify(mode: Mode, print_evidence: bool) -> ExitCode {
    let root = repo_root();
    let dir = match mode {
        Mode::Fast | Mode::Full => root.join("target").join("verify"),
        other => root.join("target").join("verify").join(other.name()),
    };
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
    if evidence::passed(&rows) { ExitCode::SUCCESS } else { ExitCode::FAILURE }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn every_mode_has_a_command_and_nothing_else_parses() {
        let commands: [&[&str]; 7] = [
            &["verify"],
            &["verify", "--full"],
            &["evidence"],
            &["msrv"],
            &["miri"],
            &["asan"],
            &["tsan"],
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
            assert!(parse(&words[2..]).is_some(), "`{line}` is not a command of xtask");
            recipes += 1;
        }
        assert!(recipes >= 6, "found only {recipes} recipe lines in {path}");
    }

    /// A job that the gate does not wait for could fail without failing the
    /// one check that branch protection requires.
    #[test]
    fn the_gate_needs_every_other_job() {
        let path = concat!(env!("CARGO_MANIFEST_DIR"), "/../.github/workflows/ci.yml");
        // A Windows checkout may have CRLF line ends.
        let text = fs::read_to_string(path).unwrap().replace("\r\n", "\n");
        let after_jobs = text.split_once("\njobs:\n").expect("a `jobs:` key").1;
        // Job names are the keys indented by exactly two spaces.
        let jobs: Vec<&str> = after_jobs
            .lines()
            .filter(|line| line.starts_with("  ") && !line.starts_with("   "))
            .filter_map(|line| line.trim().strip_suffix(':'))
            .collect();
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
    }
}
