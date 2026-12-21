//! What `verify` runs, as data.
//!
//! One list serves both sizes, so that the quick run cannot drift into
//! checking something the full run does not.

/// The two sizes of `verify`.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum Mode {
    /// Format, lints and the quick tests. The budget is 30 seconds on a warm
    /// build.
    Fast,
    /// Everything one machine can check.
    Full,
}

impl Mode {
    pub fn name(self) -> &'static str {
        match self {
            Mode::Fast => "fast",
            Mode::Full => "full",
        }
    }
}

pub struct Step {
    /// Short and safe as a file name: it names the step's log.
    pub name: &'static str,
    pub action: Action,
    pub fast: bool,
    pub full: bool,
}

pub enum Action {
    /// One program with its arguments and extra environment.
    Command { argv: &'static [&'static str], env: &'static [(&'static str, &'static str)] },
    /// The crate as crates.io would receive it: packed, unpacked outside the
    /// workspace, and tested there. This is the only step that tests the
    /// library without the features the repository turns on for itself.
    PackagedCrate,
}

impl Step {
    /// The step as a person would type it.
    pub fn command_line(&self) -> String {
        match &self.action {
            Action::Command { argv, env } => {
                let mut words: Vec<String> =
                    env.iter().map(|(k, v)| format!("{k}=\"{v}\"")).collect();
                words.extend(argv.iter().map(|w| (*w).to_string()));
                words.join(" ")
            }
            Action::PackagedCrate => {
                "cargo package -p forklite, unpacked outside the workspace, cargo test".to_string()
            }
        }
    }
}

const fn command(argv: &'static [&'static str]) -> Action {
    Action::Command { argv, env: &[] }
}

pub fn all() -> Vec<Step> {
    vec![
        Step {
            name: "fmt",
            action: command(&["cargo", "fmt", "--all", "--", "--check"]),
            fast: true,
            full: true,
        },
        Step {
            name: "clippy",
            action: command(&[
                "cargo",
                "clippy",
                "--workspace",
                "--all-targets",
                "--locked",
                "--",
                "-D",
                "warnings",
            ]),
            fast: true,
            full: true,
        },
        Step {
            // The library as an application gets it: no feature turned on.
            name: "clippy-lib",
            action: command(&[
                "cargo", "clippy", "-p", "forklite", "--lib", "--locked", "--", "-D", "warnings",
            ]),
            fast: true,
            full: true,
        },
        Step {
            // Unit tests and the integration files that finish in seconds.
            // The full run replaces this step with every test.
            name: "test-quick",
            action: command(&[
                "cargo",
                "test",
                "--locked",
                "-p",
                "forklite",
                "-p",
                "xtask",
                "--lib",
                "--bins",
                "--test",
                "smoke",
                "--test",
                "pool",
                "--test",
                "promotion",
                "--test",
                "leak",
            ]),
            fast: true,
            full: false,
        },
        Step {
            name: "test",
            action: command(&["cargo", "test", "--workspace", "--locked"]),
            fast: false,
            full: true,
        },
        Step {
            name: "differential-long",
            action: command(&[
                "cargo",
                "test",
                "-p",
                "forklite",
                "--release",
                "--locked",
                "--test",
                "differential",
                "ten_thousand_random_steps",
                "--",
                "--ignored",
            ]),
            fast: false,
            full: true,
        },
        Step {
            name: "doc",
            action: Action::Command {
                argv: &["cargo", "doc", "-p", "forklite", "--no-deps", "--locked"],
                env: &[("RUSTDOCFLAGS", "-D warnings")],
            },
            fast: false,
            full: true,
        },
        Step { name: "packaged-crate", action: Action::PackagedCrate, fast: false, full: true },
    ]
}

pub fn for_mode(mode: Mode) -> Vec<Step> {
    all()
        .into_iter()
        .filter(|step| match mode {
            Mode::Fast => step.fast,
            Mode::Full => step.full,
        })
        .collect()
}

#[cfg(test)]
mod tests {
    use super::*;
    use std::collections::HashSet;

    #[test]
    fn names_are_unique_and_safe_as_file_names() {
        let mut seen = HashSet::new();
        for step in all() {
            assert!(seen.insert(step.name), "{} is listed twice", step.name);
            assert!(
                step.name.chars().all(|c| c.is_ascii_lowercase() || c == '-'),
                "{} would not be a safe file name",
                step.name
            );
        }
    }

    #[test]
    fn every_step_belongs_to_a_mode() {
        for step in all() {
            assert!(step.fast || step.full, "{} never runs", step.name);
        }
    }

    #[test]
    fn the_full_run_has_every_static_check_of_the_fast_one() {
        // A lint that only the quick run enforced would pass CI when broken.
        let full: HashSet<_> = for_mode(Mode::Full).iter().map(|s| s.name).collect();
        for step in for_mode(Mode::Fast) {
            if step.name != "test-quick" {
                assert!(full.contains(step.name), "{} is missing from the full run", step.name);
            }
        }
        assert!(full.contains("test"), "the full run must run every test");
    }

    #[test]
    fn the_command_line_shows_the_environment_it_sets() {
        let doc = all().into_iter().find(|s| s.name == "doc").unwrap();
        assert_eq!(
            doc.command_line(),
            "RUSTDOCFLAGS=\"-D warnings\" cargo doc -p forklite --no-deps --locked"
        );
    }
}
