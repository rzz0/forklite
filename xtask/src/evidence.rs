//! The evidence file: what ran, on which tree, and how each step ended.

use crate::run::Exit;
use crate::steps::Mode;
use std::fmt::Write as _;
use std::path::Path;
use std::process::Command;

/// Lines of a failing step's output that the evidence quotes.
pub const TAIL_LINES: usize = 40;

/// What the steps ran on.
pub struct Context {
    pub mode: Mode,
    pub commit: String,
    pub subject: String,
    pub tree: String,
    /// `git status --porcelain`, one entry per path. Empty when clean.
    pub changed: Vec<String>,
    pub tools: Vec<String>,
    pub host: String,
}

pub struct Row {
    pub name: String,
    pub command: String,
    pub exit: Exit,
    pub seconds: f64,
    /// The end of the step's output. Quoted only when the step failed.
    pub tail: String,
}

impl Context {
    pub fn gather(root: &Path, mode: Mode) -> Context {
        let unknown = || "unknown".to_string();
        Context {
            mode,
            commit: capture(root, &["git", "rev-parse", "HEAD"]).unwrap_or_else(unknown),
            subject: capture(root, &["git", "log", "-1", "--format=%s"]).unwrap_or_else(unknown),
            tree: capture(root, &["git", "rev-parse", "HEAD^{tree}"]).unwrap_or_else(unknown),
            changed: capture(root, &["git", "status", "--porcelain"])
                .map(|text| text.lines().map(str::to_string).collect())
                .unwrap_or_else(|| vec!["unknown: git status failed".to_string()]),
            tools: [
                &["rustc", "--version"][..],
                &["cargo", "--version"],
                &["cargo", "clippy", "--version"],
                &["cargo", "fmt", "--version"],
            ]
            .iter()
            .map(|argv| {
                capture(root, argv).unwrap_or_else(|| format!("{}: not found", argv.join(" ")))
            })
            .collect(),
            host: format!("{} {}", std::env::consts::OS, std::env::consts::ARCH),
        }
    }
}

/// The trimmed standard output of a command, or `None` if it did not succeed.
pub fn capture(root: &Path, argv: &[&str]) -> Option<String> {
    let (program, args) = argv.split_first()?;
    let output = Command::new(program).args(args).current_dir(root).output().ok()?;
    if !output.status.success() {
        return None;
    }
    Some(String::from_utf8_lossy(&output.stdout).trim_end().to_string())
}

/// True when there is at least one step and every step exited with 0. A run
/// of no steps has verified nothing.
pub fn passed(rows: &[Row]) -> bool {
    !rows.is_empty() && rows.iter().all(|row| row.exit.passed())
}

/// One line that says how the run ended.
pub fn verdict(rows: &[Row]) -> String {
    if rows.is_empty() {
        return "FAILED: no step ran".to_string();
    }
    let failed: Vec<&str> =
        rows.iter().filter(|row| !row.exit.passed()).map(|row| row.name.as_str()).collect();
    if failed.is_empty() {
        format!("PASSED: {} of {} steps", rows.len(), rows.len())
    } else {
        format!(
            "FAILED: {} ({} of {} steps passed)",
            failed.join(", "),
            rows.len() - failed.len(),
            rows.len()
        )
    }
}

pub fn exit_text(exit: &Exit) -> String {
    match exit {
        Exit::Code(code) => format!("exit {code}"),
        Exit::Killed => "killed by a signal".to_string(),
        Exit::TimedOut(limit) => format!("timed out (limit {})", crate::run::limit_text(*limit)),
        Exit::NotRun(why) => format!("did not run: {why}"),
    }
}

/// True when a step was ended for running past its limit. Such a run has
/// failed, and has not shown that a test fails: it says so with an exit code
/// of its own.
pub fn timed_out(rows: &[Row]) -> bool {
    rows.iter().any(|row| matches!(row.exit, Exit::TimedOut(_)))
}

/// The last `lines` lines of `text`.
pub fn tail(text: &str, lines: usize) -> String {
    let all: Vec<&str> = text.lines().collect();
    all[all.len().saturating_sub(lines)..].join("\n")
}

pub fn render(context: &Context, rows: &[Row]) -> String {
    let mut out = String::new();
    // Writing to a String cannot fail.
    let _ = writeln!(out, "# Verification evidence\n");
    let _ = writeln!(out, "- verdict: {}", verdict(rows));
    let _ = writeln!(out, "- mode: {}", context.mode.name());
    let _ = writeln!(out, "- commit: {} ({})", context.commit, context.subject);
    let _ = writeln!(out, "- tree: {}", context.tree);
    if context.changed.is_empty() {
        let _ = writeln!(out, "- working tree: clean");
    } else {
        let _ = writeln!(
            out,
            "- working tree: {} paths differ from the commit, so the commit alone does not identify what ran",
            context.changed.len()
        );
        for path in context.changed.iter().take(20) {
            let _ = writeln!(out, "  - `{path}`");
        }
        if context.changed.len() > 20 {
            let _ = writeln!(out, "  - and {} more", context.changed.len() - 20);
        }
    }
    let _ = writeln!(out, "- host: {}", context.host);
    for tool in &context.tools {
        let _ = writeln!(out, "- {tool}");
    }

    let _ = writeln!(out, "\n| step | result | seconds | command |");
    let _ = writeln!(out, "|---|---|---:|---|");
    for row in rows {
        let _ = writeln!(
            out,
            "| {} | {} | {:.0} | `{}` |",
            row.name,
            exit_text(&row.exit),
            row.seconds,
            row.command
        );
    }

    for row in rows.iter().filter(|row| !row.exit.passed()) {
        let _ = writeln!(out, "\n## {}: {}\n", row.name, exit_text(&row.exit));
        let _ = writeln!(out, "Last {TAIL_LINES} lines of its output:\n");
        let _ = writeln!(out, "```text\n{}\n```", row.tail);
    }
    out
}

#[cfg(test)]
mod tests {
    use super::*;

    fn row(name: &str, exit: Exit) -> Row {
        Row {
            name: name.to_string(),
            command: format!("cargo {name}"),
            exit,
            seconds: 1.4,
            tail: format!("output of {name}"),
        }
    }

    fn context(changed: &[&str]) -> Context {
        Context {
            mode: Mode::Full,
            commit: "abc123".to_string(),
            subject: "A change".to_string(),
            tree: "def456".to_string(),
            changed: changed.iter().map(|s| (*s).to_string()).collect(),
            tools: vec!["rustc 1.100.1".to_string()],
            host: "linux x86_64".to_string(),
        }
    }

    #[test]
    fn all_steps_passing_is_a_pass() {
        let rows = [row("fmt", Exit::Code(0)), row("test", Exit::Code(0))];
        assert!(passed(&rows));
        assert_eq!(verdict(&rows), "PASSED: 2 of 2 steps");
    }

    #[test]
    fn one_failing_step_fails_the_run_and_is_named() {
        let rows =
            [row("fmt", Exit::Code(0)), row("clippy", Exit::Code(101)), row("test", Exit::Code(0))];
        assert!(!passed(&rows));
        assert_eq!(verdict(&rows), "FAILED: clippy (2 of 3 steps passed)");
    }

    #[test]
    fn a_step_that_did_not_run_fails_the_run() {
        for exit in [Exit::NotRun("cannot start `tar`".to_string()), Exit::Killed] {
            let rows = [row("fmt", Exit::Code(0)), row("packaged-crate", exit)];
            assert!(!passed(&rows));
            assert!(verdict(&rows).starts_with("FAILED: packaged-crate"));
        }
    }

    /// A step that was ended at its limit fails the run, and the evidence
    /// says which step, what it ran, how long it ran, the limit and that the
    /// limit is why: it is told from a test that failed and from a step
    /// another program killed.
    #[test]
    fn a_step_that_timed_out_fails_the_run_and_says_its_limit() {
        use std::time::Duration;

        let mut slow = row("test", Exit::TimedOut(Duration::from_secs(600)));
        slow.seconds = 600.2;
        let rows = [row("fmt", Exit::Code(0)), slow];
        assert!(!passed(&rows));
        assert!(timed_out(&rows));
        assert_eq!(verdict(&rows), "FAILED: test (1 of 2 steps passed)");
        let text = render(&context(&[]), &rows);
        assert!(
            text.contains("| test | timed out (limit 10 min) | 600 | `cargo test` |"),
            "{text}"
        );
        assert!(text.contains("## test: timed out (limit 10 min)"), "{text}");
        // What it printed before it was ended is quoted like any failure's.
        assert!(text.contains("output of test"), "{text}");

        // The other ways a step does not pass are not a timeout.
        for exit in [Exit::Code(101), Exit::Killed, Exit::NotRun("cannot start `tar`".to_string())]
        {
            let text = exit_text(&exit);
            assert!(!timed_out(&[row("test", exit)]), "{text}");
            assert!(!text.contains("timed out"), "{text}");
        }
        assert!(!timed_out(&[]));
        // A limit that is not whole minutes is not rounded to them.
        assert_eq!(
            exit_text(&Exit::TimedOut(Duration::from_millis(1_500))),
            "timed out (limit 1.5 s)"
        );
    }

    #[test]
    fn no_steps_is_not_a_pass() {
        assert!(!passed(&[]));
        assert_eq!(verdict(&[]), "FAILED: no step ran");
    }

    #[test]
    fn the_report_quotes_output_only_for_failures() {
        let rows = [row("fmt", Exit::Code(0)), row("clippy", Exit::Code(101))];
        let text = render(&context(&[]), &rows);
        assert!(text.contains("- verdict: FAILED: clippy (1 of 2 steps passed)"), "{text}");
        assert!(text.contains("- commit: abc123 (A change)"));
        assert!(text.contains("- tree: def456"));
        assert!(text.contains("- working tree: clean"));
        assert!(text.contains("| clippy | exit 101 | 1 | `cargo clippy` |"), "{text}");
        assert!(text.contains("## clippy: exit 101"));
        assert!(text.contains("output of clippy"));
        assert!(!text.contains("output of fmt"));
    }

    #[test]
    fn the_report_says_when_the_tree_is_not_the_commit() {
        let text = render(
            &context(&[" M forklite/src/db.rs", "?? notes.txt"]),
            &[row("fmt", Exit::Code(0))],
        );
        assert!(text.contains("- working tree: 2 paths differ from the commit"), "{text}");
        assert!(text.contains("  - ` M forklite/src/db.rs`"));
        assert!(!text.contains("working tree: clean"));
    }

    #[test]
    fn tail_keeps_the_last_lines() {
        assert_eq!(tail("a\nb\nc\nd", 2), "c\nd");
        assert_eq!(tail("a\nb", 5), "a\nb");
        assert_eq!(tail("", 5), "");
    }
}
