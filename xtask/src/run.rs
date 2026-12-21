//! Running a step and keeping what it printed.

use crate::steps::{Action, Step};
use std::fs::{self, File};
use std::io::Write;
use std::path::Path;
use std::process::{Command, Stdio};

/// How a step ended. Only `Code(0)` is a pass.
#[derive(Clone, Debug, PartialEq, Eq)]
pub enum Exit {
    Code(i32),
    /// Ended by a signal, so there is no exit code.
    Killed,
    /// Did not run, or stopped before its last command. A step that could
    /// not run has not passed.
    NotRun(String),
}

impl Exit {
    pub fn passed(&self) -> bool {
        *self == Exit::Code(0)
    }
}

/// Runs one step with its output, both streams, appended to `log`.
pub fn step(root: &Path, step: &Step, log: &Path) -> Exit {
    let mut log = match File::create(log) {
        Ok(file) => file,
        Err(e) => return Exit::NotRun(format!("cannot create the log: {e}")),
    };
    match &step.action {
        Action::Command { argv, env } => command(root, argv, env, None, &mut log),
        Action::PackagedCrate => packaged_crate(root, &mut log),
    }
}

/// Runs one program in `root` and waits for it.
fn command(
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
/// as a stray member of this workspace.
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

    let unpacked = std::env::temp_dir().join("forklite-packaged-crate");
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

    let manifest = unpacked.join(name).join("Cargo.toml");
    let Some(manifest) = manifest.to_str() else {
        return Exit::NotRun(format!("{} is not valid UTF-8", manifest.display()));
    };
    // Built under the repository's target directory, so that a second run
    // does not compile SQLite again. Run from the repository, so that the
    // pinned toolchain applies.
    let target = root.join("target").join("verify").join("packaged-crate");
    let Some(target) = target.to_str() else {
        return Exit::NotRun(format!("{} is not valid UTF-8", target.display()));
    };
    command(
        root,
        &["cargo", "test", "--manifest-path", manifest],
        &[("CARGO_TARGET_DIR", target)],
        None,
        log,
    )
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
