//! Repository tasks, run as `cargo xtask <command>` or through the `justfile`.
//!
//! Everything that needs a condition, an environment variable or a loop lives
//! here and not in a shell script, so that it behaves the same on Windows and
//! on Linux. The crate uses only `std`.

mod evidence;
mod run;
mod steps;

use std::fs;
use std::io::Write as _;
use std::path::{Path, PathBuf};
use std::process::ExitCode;
use std::time::Instant;
use steps::Mode;

const USAGE: &str = "\
usage: cargo xtask <command>

  verify          format, lints and the quick tests
  verify --full   everything one machine can check
  evidence        verify --full, then print the evidence file

Every run writes target/verify/evidence.md and one log per step under
target/verify/logs/. The exit code is 0 only when every step exited with 0.";

fn main() -> ExitCode {
    let args: Vec<String> = std::env::args().skip(1).collect();
    let args: Vec<&str> = args.iter().map(String::as_str).collect();
    match args.as_slice() {
        ["verify"] => verify(Mode::Fast, false),
        ["verify", "--full"] => verify(Mode::Full, false),
        ["evidence"] => verify(Mode::Full, true),
        _ => {
            eprintln!("{USAGE}");
            ExitCode::from(2)
        }
    }
}

/// The repository, found from where this crate was compiled.
fn repo_root() -> PathBuf {
    Path::new(env!("CARGO_MANIFEST_DIR"))
        .parent()
        .map_or_else(|| PathBuf::from("."), Path::to_path_buf)
}

fn verify(mode: Mode, print_evidence: bool) -> ExitCode {
    let root = repo_root();
    let dir = root.join("target").join("verify");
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
    if evidence::passed(&rows) { ExitCode::SUCCESS } else { ExitCode::FAILURE }
}
