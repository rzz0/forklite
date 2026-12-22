//! What each command runs, as data.
//!
//! One list serves every command, so that the quick run cannot drift into
//! checking something the full run does not, and so that the toolchains the
//! slower checks need are named in one place.

/// The nightly that Miri and the sanitizers run on, named here and nowhere
/// else. Stable comes from `rust-toolchain.toml`; `cargo +name` takes
/// precedence over that file.
macro_rules! nightly {
    () => {
        "nightly-2026-12-20"
    };
}

/// The minimum supported Rust version. A test holds it equal to
/// `rust-version` in the workspace manifest.
macro_rules! msrv {
    () => {
        "1.95"
    };
}

/// The version of cargo-deny that reads `deny.toml`, named here and nowhere
/// else. The `deny` command installs it when it is not there.
macro_rules! cargo_deny {
    () => {
        "0.22.3"
    };
}

/// The version of cargo-mutants that `mutants` runs, named here and nowhere
/// else. The command installs it when it is not there.
macro_rules! cargo_mutants {
    () => {
        "27.1.0"
    };
}

/// The version of cargo-fuzz that `fuzz` runs, named here and nowhere else.
/// The command installs it when it is not there.
macro_rules! cargo_fuzz {
    () => {
        "0.13.2"
    };
}

/// How long `fuzz` runs a target, as libFuzzer takes it. Five minutes show
/// that the target builds and find what is easy to find; a longer run is
/// `cargo fuzz run <target>` by hand.
macro_rules! fuzz_time {
    () => {
        "-max_total_time=300"
    };
}

/// The seconds libFuzzer gives one input before it calls it a hang. Its own
/// default is twenty minutes, which a job would sit through in silence.
macro_rules! fuzz_hang {
    () => {
        "-timeout=60"
    };
}

#[cfg(test)]
pub const MSRV: &str = msrv!();
const SANITIZER_TARGET: &str = "x86_64-unknown-linux-gnu";

/// What a command of this program runs.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum Mode {
    /// Format, lints and the quick tests. The budget is 30 seconds on a warm
    /// build.
    Fast,
    /// Everything one machine can check on the pinned toolchain.
    Full,
    /// The library builds with the oldest toolchain the manifest declares.
    Msrv,
    /// Miri over the page table, which is pure safe Rust. The property test
    /// is skipped because it is too slow there.
    Miri,
    /// AddressSanitizer over the Rust side of the VFS shim and the tests
    /// that drive SQLite through it.
    Asan,
    /// ThreadSanitizer over the tests that use several threads. SQLite is C
    /// and is not instrumented, so this checks the Rust side.
    Tsan,
    /// The dependencies against `deny.toml`: known advisories, licences,
    /// where a crate comes from, and two versions of one crate. It reads the
    /// advisory database from the network.
    Deny,
    /// Every change cargo-mutants can make to the page table, each against
    /// the tests of the page table. One that no test notices fails the run.
    Mutants,
    /// The fuzz target of `fuzz/` for five minutes, under AddressSanitizer.
    Fuzz,
}

impl Mode {
    #[cfg(test)]
    pub const ALL: [Mode; 9] = [
        Mode::Fast,
        Mode::Full,
        Mode::Msrv,
        Mode::Miri,
        Mode::Asan,
        Mode::Tsan,
        Mode::Deny,
        Mode::Mutants,
        Mode::Fuzz,
    ];

    pub fn name(self) -> &'static str {
        match self {
            Mode::Fast => "fast",
            Mode::Full => "full",
            Mode::Msrv => "msrv",
            Mode::Miri => "miri",
            Mode::Asan => "asan",
            Mode::Tsan => "tsan",
            Mode::Deny => "deny",
            Mode::Mutants => "mutants",
            Mode::Fuzz => "fuzz",
        }
    }

    /// Why this mode cannot run on the given system, if it cannot. A check
    /// that cannot run must say so and fail; it never passes by not running.
    pub fn unsupported(self, os: &str, arch: &str) -> Option<String> {
        match self {
            Mode::Asan | Mode::Tsan if os != "linux" || arch != "x86_64" => Some(format!(
                "`{}` builds the standard library with a sanitizer for {SANITIZER_TARGET} and runs \
                 only on Linux x86-64. This machine is {os} {arch}. Run it in CI, or in WSL with a \
                 Linux distribution installed.",
                self.name()
            )),
            Mode::Fuzz if os != "linux" => Some(format!(
                "`fuzz` runs the targets of fuzz/ with libFuzzer under AddressSanitizer, which \
                 this repository sets up on Linux only. This machine is {os} {arch}. Run it in \
                 CI, or in WSL with a Linux distribution installed."
            )),
            _ => None,
        }
    }
}

pub struct Step {
    /// Short and safe as a file name: it names the step's log.
    pub name: &'static str,
    pub action: Action,
    pub modes: &'static [Mode],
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

const BOTH: &[Mode] = &[Mode::Fast, Mode::Full];

pub fn all() -> Vec<Step> {
    vec![
        Step {
            name: "fmt",
            action: command(&["cargo", "fmt", "--all", "--", "--check"]),
            modes: BOTH,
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
            modes: BOTH,
        },
        Step {
            // The library as an application gets it: no feature turned on.
            name: "clippy-lib",
            action: command(&[
                "cargo", "clippy", "-p", "forklite", "--lib", "--locked", "--", "-D", "warnings",
            ]),
            modes: BOTH,
        },
        Step {
            // The phase counters are compiled only with their feature, and
            // nothing else builds the library with it.
            name: "clippy-lib-probe",
            action: command(&[
                "cargo",
                "clippy",
                "-p",
                "forklite",
                "--lib",
                "--features",
                "probe",
                "--locked",
                "--",
                "-D",
                "warnings",
            ]),
            modes: BOTH,
        },
        Step {
            // Unit tests and the integration files that finish in seconds.
            // The full run replaces this step with every test. The model
            // oracle runs 16 of its random cases here and 256 there; no
            // other test reads `PROPTEST_CASES`.
            name: "test-quick",
            action: Action::Command {
                argv: &[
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
                    "--test",
                    "policy",
                    "--test",
                    "model",
                    "--test",
                    "model_concurrent",
                ],
                env: &[("PROPTEST_CASES", "16")],
            },
            modes: &[Mode::Fast],
        },
        Step {
            name: "test",
            action: command(&["cargo", "test", "--workspace", "--locked"]),
            modes: &[Mode::Full],
        },
        Step {
            // What operations cost, on counters. `cargo test --workspace`
            // leaves this file out: it needs the feature that counts.
            name: "cost",
            action: command(&[
                "cargo",
                "test",
                "-p",
                "forklite",
                "--locked",
                "--features",
                "probe",
                "--test",
                "cost",
            ]),
            modes: &[Mode::Full],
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
            modes: &[Mode::Full],
        },
        Step {
            name: "doc",
            action: Action::Command {
                argv: &["cargo", "doc", "-p", "forklite", "--no-deps", "--locked"],
                env: &[("RUSTDOCFLAGS", "-D warnings")],
            },
            modes: &[Mode::Full],
        },
        Step { name: "packaged-crate", action: Action::PackagedCrate, modes: &[Mode::Full] },
        Step {
            name: "msrv-toolchain",
            action: command(&["rustup", "toolchain", "install", msrv!(), "--profile", "minimal"]),
            modes: &[Mode::Msrv],
        },
        Step {
            name: "msrv-check",
            action: command(&[
                "cargo",
                concat!("+", msrv!()),
                "check",
                "-p",
                "forklite",
                "--lib",
                "--locked",
            ]),
            modes: &[Mode::Msrv],
        },
        Step {
            name: "miri-toolchain",
            action: command(&[
                "rustup",
                "toolchain",
                "install",
                nightly!(),
                "--profile",
                "minimal",
                "--component",
                "miri",
            ]),
            modes: &[Mode::Miri],
        },
        Step {
            // Every unit test of the library: the page table, and the
            // callbacks of the VFS called directly. A unit test that calls
            // into SQLite cannot run here and says so with
            // `#[cfg_attr(miri, ignore = "...")]`; one that does not say so
            // fails this step, which is how a new one is noticed.
            name: "miri-lib",
            action: command(&[
                "cargo",
                concat!("+", nightly!()),
                "miri",
                "test",
                "-p",
                "forklite",
                "--lib",
                "--locked",
            ]),
            modes: &[Mode::Miri],
        },
        Step {
            name: "sanitizer-toolchain",
            action: command(&[
                "rustup",
                "toolchain",
                "install",
                nightly!(),
                "--profile",
                "minimal",
                "--component",
                "rust-src",
            ]),
            modes: &[Mode::Asan, Mode::Tsan],
        },
        Step {
            name: "asan-tests",
            action: Action::Command {
                argv: &[
                    "cargo",
                    concat!("+", nightly!()),
                    "test",
                    "-p",
                    "forklite",
                    "--locked",
                    "-Zbuild-std",
                    "--target",
                    SANITIZER_TARGET,
                ],
                env: &[
                    ("RUSTFLAGS", "-Zsanitizer=address"),
                    ("RUSTDOCFLAGS", "-Zsanitizer=address"),
                ],
            },
            modes: &[Mode::Asan],
        },
        Step {
            name: "tsan-tests",
            action: Action::Command {
                argv: &[
                    "cargo",
                    concat!("+", nightly!()),
                    "test",
                    "-p",
                    "forklite",
                    "--locked",
                    "-Zbuild-std",
                    "--target",
                    SANITIZER_TARGET,
                    "--test",
                    "stress",
                    "--test",
                    "promotion",
                    "--test",
                    "pool",
                    "--test",
                    "smoke",
                    "--test",
                    "model_concurrent",
                ],
                env: &[("RUSTFLAGS", "-Zsanitizer=thread")],
            },
            modes: &[Mode::Tsan],
        },
        Step {
            // Does nothing when this version is already installed. A first
            // install compiles the tool, which takes minutes.
            name: "deny-tool",
            action: command(&[
                "cargo",
                "install",
                "cargo-deny",
                "--locked",
                "--version",
                cargo_deny!(),
            ]),
            modes: &[Mode::Deny],
        },
        Step {
            name: "deny",
            action: command(&[
                "cargo",
                "deny",
                "--locked",
                "check",
                "advisories",
                "bans",
                "licenses",
                "sources",
            ]),
            modes: &[Mode::Deny],
        },
        Step {
            // Does nothing when this version is already installed. A first
            // install compiles the tool, which takes minutes.
            name: "mutants-tool",
            action: command(&[
                "cargo",
                "install",
                "cargo-mutants",
                "--locked",
                "--version",
                cargo_mutants!(),
            ]),
            modes: &[Mode::Mutants],
        },
        Step {
            // The page table is the one file where every mutant is asked
            // for: it is safe Rust with a model beside it, and its tests run
            // in seconds. The tests after `--` are its unit tests and the
            // model; `.cargo/mutants.toml` lists the mutants left out and
            // says why each changes nothing a test could see. The tool exits
            // with 0 only when no mutant was missed and none timed out.
            name: "mutants-page-table",
            action: command(&[
                "cargo",
                "mutants",
                "--package",
                "forklite",
                "--file",
                "forklite/src/page_table.rs",
                "--output",
                "target",
                "--no-shuffle",
                "--jobs",
                "2",
                "--colors",
                "never",
                "--",
                "--locked",
                "--lib",
                "--test",
                "page_table_model",
            ]),
            modes: &[Mode::Mutants],
        },
        Step {
            name: "fuzz-toolchain",
            action: command(&[
                "rustup",
                "toolchain",
                "install",
                nightly!(),
                "--profile",
                "minimal",
            ]),
            modes: &[Mode::Fuzz],
        },
        Step {
            // Does nothing when this version is already installed.
            name: "fuzz-tool",
            action: command(&[
                "cargo",
                "install",
                "cargo-fuzz",
                "--locked",
                "--version",
                cargo_fuzz!(),
            ]),
            modes: &[Mode::Fuzz],
        },
        Step {
            name: "fuzz-import",
            action: command(&[
                "cargo",
                concat!("+", nightly!()),
                "fuzz",
                "run",
                "import",
                "--",
                fuzz_time!(),
                fuzz_hang!(),
            ]),
            modes: &[Mode::Fuzz],
        },
    ]
}

pub fn for_mode(mode: Mode) -> Vec<Step> {
    all().into_iter().filter(|step| step.modes.contains(&mode)).collect()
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
    fn every_step_runs_somewhere_and_every_mode_runs_something() {
        for step in all() {
            assert!(!step.modes.is_empty(), "{} never runs", step.name);
        }
        for mode in Mode::ALL {
            assert!(!for_mode(mode).is_empty(), "{} runs nothing", mode.name());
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

    #[test]
    fn msrv_is_the_rust_version_of_the_manifest() {
        let manifest = concat!(env!("CARGO_MANIFEST_DIR"), "/../Cargo.toml");
        let text = std::fs::read_to_string(manifest).unwrap();
        let declared: Vec<&str> =
            text.lines().filter(|line| line.trim_start().starts_with("rust-version")).collect();
        assert_eq!(declared, [format!("rust-version = \"{MSRV}\"")], "in {manifest}");
    }

    #[test]
    fn a_step_on_another_toolchain_installs_it_first() {
        for mode in [Mode::Msrv, Mode::Miri, Mode::Asan, Mode::Tsan] {
            let steps = for_mode(mode);
            let Action::Command { argv: first, .. } = &steps[0].action else {
                panic!("{} does not start with a command", mode.name());
            };
            assert_eq!(first[..3], ["rustup", "toolchain", "install"], "{}", mode.name());
            let toolchain = first[3];
            for step in &steps[1..] {
                let Action::Command { argv, .. } = &step.action else { continue };
                assert_eq!(argv[1], format!("+{toolchain}"), "{} in {}", step.name, mode.name());
            }
        }
    }

    #[test]
    fn the_sanitizers_refuse_to_run_where_they_cannot() {
        for mode in [Mode::Asan, Mode::Tsan] {
            assert!(mode.unsupported("linux", "x86_64").is_none());
            for (os, arch) in [("windows", "x86_64"), ("macos", "aarch64"), ("linux", "aarch64")] {
                let why = mode.unsupported(os, arch).unwrap();
                assert!(why.contains(mode.name()) && why.contains(os), "{why}");
            }
        }
        for mode in [Mode::Fast, Mode::Full, Mode::Msrv, Mode::Miri, Mode::Deny, Mode::Mutants] {
            assert!(mode.unsupported("windows", "x86_64").is_none(), "{}", mode.name());
        }
        assert!(Mode::Fuzz.unsupported("linux", "x86_64").is_none());
        assert!(Mode::Fuzz.unsupported("linux", "aarch64").is_none());
        let why = Mode::Fuzz.unsupported("windows", "x86_64").unwrap();
        assert!(why.contains("fuzz") && why.contains("windows"), "{why}");
    }

    #[test]
    fn every_fuzz_target_of_the_manifest_has_a_step() {
        // A target nobody runs stops building without anyone noticing.
        let manifest = concat!(env!("CARGO_MANIFEST_DIR"), "/../fuzz/Cargo.toml");
        let text = std::fs::read_to_string(manifest).unwrap();
        let mut declared: Vec<&str> = text
            .lines()
            .filter_map(|line| line.strip_prefix("path = \"fuzz_targets/")?.strip_suffix(".rs\""))
            .collect();
        declared.sort_unstable();
        let nightly = concat!("+", nightly!());
        let mut run: Vec<&str> = for_mode(Mode::Fuzz)
            .iter()
            .filter_map(|step| match &step.action {
                Action::Command { argv, .. } if argv[2] == "fuzz" => {
                    assert_eq!(argv[..4], ["cargo", nightly, "fuzz", "run"], "{}", step.name);
                    assert_eq!(argv[5..], ["--", fuzz_time!(), fuzz_hang!()], "{}", step.name);
                    Some(argv[4])
                }
                _ => None,
            })
            .collect();
        run.sort_unstable();
        assert!(!declared.is_empty(), "no target was read from {manifest}");
        assert_eq!(run, declared, "the steps of `fuzz` and the targets of {manifest}");
    }
}
