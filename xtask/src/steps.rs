//! What each command runs, as data.
//!
//! One list serves every command, so that the quick run cannot drift into
//! checking something the full run does not, and so that the toolchains the
//! slower checks need are named in one place.

use crate::python::Venv;
use std::time::Duration;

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

/// The version of maturin that builds the wheel, named here and nowhere
/// else.
macro_rules! maturin {
    () => {
        "maturin==1.16.0"
    };
}

/// The version of pytest that runs the tests of the Python package, named
/// here and nowhere else.
macro_rules! pytest {
    () => {
        "pytest==9.2.0"
    };
}

/// The version of hypothesis that draws the cases of those tests, named here
/// and nowhere else.
macro_rules! hypothesis {
    () => {
        "hypothesis==6.177.1"
    };
}

/// The version of pytest-xdist that a few of those tests start workers with,
/// named here and nowhere else.
macro_rules! pytest_xdist {
    () => {
        "pytest-xdist==3.9.0"
    };
}

/// The version of flit_core that builds the package of the MCP server, named
/// here and nowhere else.
macro_rules! flit_core {
    () => {
        "flit_core==4.2.0"
    };
}

/// The version of the MCP SDK its tests run on, named here and nowhere else.
/// Whoever installs the server gets the newest that its manifest accepts.
macro_rules! mcp_sdk {
    () => {
        "mcp==2.4.1"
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
    /// Miri over the unit tests of the library. Most of them are of safe
    /// Rust; those of the VFS call its callbacks, the `unsafe` code, directly,
    /// because Miri cannot run SQLite. The property tests of the page table
    /// run there too, on a few small cases.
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
    /// The tests on the newest `rusqlite` and `libsqlite3-sys` the manifest
    /// accepts, in a copy of the tree. It reads the registry from the
    /// network.
    NewestSqlite,
    /// The tests on SQLite's trunk, cloned from the network and built here.
    TrunkSqlite,
    /// The long differential run on seeds taken from the clock.
    Seeds,
    /// The Python package: the extension formatted and linted, the wheel
    /// built, installed in a new virtual environment and tested there. It
    /// needs a Python from 3.11 on, and the network for the two tools it
    /// installs in the environment.
    Python,
    /// The wheel `python` built, installed on the oldest Python the package
    /// declares and tested there. That Python has to be the one of the
    /// machine: another is refused.
    PythonOldest,
    /// The tag of the Linux wheel `python` built: which systems install it.
    PythonTag,
    /// The source distribution of the Python package: built, compiled and
    /// installed from in a new virtual environment, and tested there. It
    /// needs what `Python` needs.
    PythonSdist,
    /// The MCP server of `forklite-mcp/`: its wheel built, installed in a new
    /// virtual environment beside the wheel of forklite that `python` built,
    /// and tested there. It needs a Python from 3.11 on, and the network for
    /// the SDK and the tools.
    Mcp,
}

impl Mode {
    #[cfg(test)]
    pub const ALL: [Mode; 17] = [
        Mode::Fast,
        Mode::Full,
        Mode::Msrv,
        Mode::Miri,
        Mode::Asan,
        Mode::Tsan,
        Mode::Deny,
        Mode::Mutants,
        Mode::Fuzz,
        Mode::NewestSqlite,
        Mode::TrunkSqlite,
        Mode::Seeds,
        Mode::Python,
        Mode::PythonOldest,
        Mode::PythonTag,
        Mode::PythonSdist,
        Mode::Mcp,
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
            Mode::NewestSqlite => "sqlite-newest",
            Mode::TrunkSqlite => "sqlite-trunk",
            Mode::Seeds => "seeds",
            Mode::Python => "python",
            Mode::PythonOldest => "python-oldest",
            Mode::PythonTag => "python-tag",
            Mode::PythonSdist => "python-sdist",
            Mode::Mcp => "mcp",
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
            Mode::TrunkSqlite if os != "linux" => Some(format!(
                "`sqlite-trunk` builds SQLite from source with its configure script and links \
                 it through pkg-config, which this repository sets up on Linux only. This \
                 machine is {os} {arch}. Run it in CI, or in WSL with a Linux distribution \
                 installed."
            )),
            Mode::PythonTag if os != "linux" => Some(format!(
                "`python-tag` reads which glibc a Linux wheel asks for, and the wheel `python` \
                 builds is for the system it runs on. This machine is {os} {arch}. Run it in CI, \
                 or in WSL with a Linux distribution installed."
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
    /// The time the step has, from its first command to its last, the build
    /// of what it runs included. `None` is no limit.
    ///
    /// A step that runs tests has one. A test that hangs where it should
    /// fail holds a run until somebody ends it by hand, and a job in CI for
    /// the six hours GitHub lets it. A step still running at its limit is
    /// ended with the processes it started, and the run says that it timed
    /// out, which is not the same as a test that failed.
    ///
    /// A limit is there to end a hang, not to hold a step to a time: each is
    /// at least two and a half times the slowest green run seen in CI when
    /// it was set (2026-12-23, builds from nothing), rounded up to five
    /// minutes. A step that comes near its limit while it passes needs the
    /// limit raised, with the run that shows it.
    ///
    /// The other steps have none: a lint, a build or an install ends by
    /// itself or fails, and `fuzz-import` and `mutants-page-table` are held
    /// to a time by their own tools.
    pub limit: Option<Duration>,
}

pub enum Action {
    /// One program with its arguments and extra environment.
    Command { argv: &'static [&'static str], env: &'static [(&'static str, &'static str)] },
    /// The crate as crates.io would receive it: packed, unpacked outside the
    /// workspace, and tested there. This is the only step that tests the
    /// library without the features the repository turns on for itself.
    PackagedCrate,
    /// The working tree as git would commit it, copied under
    /// `target/sqlite-newest`, so that a step can change `Cargo.lock` there
    /// and leave the repository's as it is.
    CopyTree,
    /// One program in the copy `CopyTree` made.
    InCopy { argv: &'static [&'static str], env: &'static [(&'static str, &'static str)] },
    /// SQLite's trunk, cloned and built under `target/sqlite-trunk`.
    TrunkBuild,
    /// One program in the repository, with the SQLite `TrunkBuild` made
    /// linked in place of the bundled one and the library's version check
    /// out of the way.
    WithTrunk { argv: &'static [&'static str] },
    /// One program with `FORKLITE_FIRST_SEED` taken from the clock.
    NewSeeds { argv: &'static [&'static str] },
    /// The name of the wheel `python` built, held to the oldest glibc the
    /// Linux wheels are for (`python::OLDEST_GLIBC`).
    WheelTag,
    /// A new virtual environment, in place of what the run before left in its
    /// directory: for `Venv::Built`, the environment and the wheel it built.
    NewVenv { venv: Venv },
    /// The Python of that environment with these arguments.
    InVenv {
        venv: Venv,
        argv: &'static [&'static str],
        env: &'static [(&'static str, &'static str)],
    },
}

/// A command with what it sets in the environment before it.
fn typed(argv: &[&str], env: &[(&str, &str)]) -> String {
    let mut words: Vec<String> = env.iter().map(|(k, v)| format!("{k}=\"{v}\"")).collect();
    words.extend(argv.iter().map(|w| (*w).to_string()));
    words.join(" ")
}

/// A limit of so many minutes.
const fn minutes(minutes: u64) -> Option<Duration> {
    Some(Duration::from_secs(minutes.saturating_mul(60)))
}

impl Step {
    /// The step as a person would type it.
    pub fn command_line(&self) -> String {
        match &self.action {
            Action::Command { argv, env } => typed(argv, env),
            Action::PackagedCrate => {
                "cargo package -p forklite, unpacked outside the workspace, cargo test".to_string()
            }
            Action::CopyTree => {
                "the working tree as git would commit it, copied to target/sqlite-newest/tree"
                    .to_string()
            }
            Action::InCopy { argv, env } => {
                format!("in target/sqlite-newest/tree: {}", typed(argv, env))
            }
            Action::TrunkBuild => format!(
                "git clone --depth 1 {}, configure, make, make install under target/sqlite-trunk",
                crate::sqlite::TRUNK
            ),
            Action::WithTrunk { argv } => {
                format!("linked with target/sqlite-trunk/install: {}", typed(argv, &[]))
            }
            Action::NewSeeds { argv } => {
                format!("FORKLITE_FIRST_SEED=<from the clock> {}", typed(argv, &[]))
            }
            Action::WheelTag => {
                let (major, minor) = crate::python::OLDEST_GLIBC;
                format!(
                    "the tag of the wheel in {}: manylinux, and no newer glibc than {major}.{minor}",
                    crate::python::WHEELS
                )
            }
            Action::NewVenv { venv } => {
                let of = if *venv == Venv::Oldest {
                    ", of the oldest Python the package declares"
                } else {
                    ""
                };
                format!("a new virtual environment in {}{of}", venv.dir())
            }
            Action::InVenv { venv, argv, env } => {
                let mut words = vec!["python"];
                words.extend_from_slice(argv);
                format!("in {}: {}", venv.dir(), typed(&words, env))
            }
        }
    }
}

const fn command(argv: &'static [&'static str]) -> Action {
    Action::Command { argv, env: &[] }
}

const BOTH: &[Mode] = &[Mode::Fast, Mode::Full];

/// What builds the Python package and what tests it, each at one version.
const INSTALL_THE_TOOLS: &[&str] = &[
    "-m",
    "pip",
    "install",
    "--disable-pip-version-check",
    maturin!(),
    pytest!(),
    hypothesis!(),
    pytest_xdist!(),
];

/// Installs the wheel `python` built. From its directory and from nowhere
/// else, so what is installed is what that run built.
const INSTALL_THE_WHEEL: &[&str] = &[
    "-m",
    "pip",
    "install",
    "--disable-pip-version-check",
    "--no-index",
    "--find-links",
    crate::python::WHEELS,
    "forklite",
];

/// The tests of the Python package, on what the environment has installed.
const TEST_WHAT_IS_INSTALLED: &[&str] = &["-m", "pytest", "-p", "no:cacheprovider", "python/tests"];

/// The lints of the Python extension. The selftest plants a fault for it.
pub const PYTHON_CLIPPY: &[&str] = &[
    "cargo",
    "clippy",
    "--manifest-path",
    "python/Cargo.toml",
    "--locked",
    "--",
    "-D",
    "warnings",
];

pub fn all() -> Vec<Step> {
    vec![
        Step {
            name: "fmt",
            action: command(&["cargo", "fmt", "--all", "--", "--check"]),
            modes: BOTH,
            limit: None,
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
            limit: None,
        },
        Step {
            // The library as an application gets it: no feature turned on.
            name: "clippy-lib",
            action: command(&[
                "cargo", "clippy", "-p", "forklite", "--lib", "--locked", "--", "-D", "warnings",
            ]),
            modes: BOTH,
            limit: None,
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
            limit: None,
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
                    "sandbox",
                    "--test",
                    "model",
                    "--test",
                    "model_concurrent",
                ],
                env: &[("PROPTEST_CASES", "16")],
            },
            modes: &[Mode::Fast],
            // Not run in CI. 22 s where it was measured, on a build from
            // nothing.
            limit: minutes(5),
        },
        Step {
            name: "test",
            action: command(&["cargo", "test", "--workspace", "--locked"]),
            modes: &[Mode::Full],
            // The slowest green run seen: 200 s, on Windows.
            limit: minutes(10),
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
            // The slowest green run seen: 5 s.
            limit: minutes(5),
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
            // The slowest green run seen: 84 s.
            limit: minutes(5),
        },
        Step {
            // The long run of `tests/diff.rs`: 64 trees of snapshots.
            name: "diff-long",
            action: command(&[
                "cargo",
                "test",
                "-p",
                "forklite",
                "--release",
                "--locked",
                "--test",
                "diff",
                "many_trees",
                "--",
                "--ignored",
            ]),
            modes: &[Mode::Full],
            // The slowest green run seen: 60 s.
            limit: minutes(5),
        },
        Step {
            name: "doc",
            action: Action::Command {
                argv: &["cargo", "doc", "-p", "forklite", "--no-deps", "--locked"],
                env: &[("RUSTDOCFLAGS", "-D warnings")],
            },
            modes: &[Mode::Full],
            limit: None,
        },
        Step {
            name: "packaged-crate",
            action: Action::PackagedCrate,
            modes: &[Mode::Full],
            // The slowest green run seen: 179 s, and up to 60 s of pauses for the index.
            limit: minutes(10),
        },
        Step {
            name: "msrv-toolchain",
            action: command(&["rustup", "toolchain", "install", msrv!(), "--profile", "minimal"]),
            modes: &[Mode::Msrv],
            limit: None,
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
            limit: None,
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
            limit: None,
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
            // The slowest green run seen: 337 s.
            limit: minutes(15),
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
            limit: None,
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
            // The slowest green run seen: 990 s.
            limit: minutes(45),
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
            // The slowest green run seen: 121 s.
            limit: minutes(15),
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
            limit: None,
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
            limit: None,
        },
        Step {
            // The Python extension is a crate outside the workspace, with a
            // lock file of its own and crates the workspace does not have.
            // The same rules: cargo-deny finds `deny.toml` in the directory
            // above the manifest.
            name: "deny-python",
            action: command(&[
                "cargo",
                "deny",
                "--manifest-path",
                "python/Cargo.toml",
                "--locked",
                "check",
                "advisories",
                "bans",
                "licenses",
                "sources",
            ]),
            modes: &[Mode::Deny],
            limit: None,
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
            limit: None,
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
            limit: None,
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
            limit: None,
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
            limit: None,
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
            limit: None,
        },
        Step {
            name: "newest-sqlite-copy",
            action: Action::CopyTree,
            modes: &[Mode::NewestSqlite],
            limit: None,
        },
        Step {
            // What `cargo update` gives a user of the library: the newest
            // versions the manifest accepts, and with them the newest SQLite
            // that is bundled. A `rusqlite` with a new minor version is out
            // of reach here and needs a change to the manifest.
            name: "newest-sqlite-update",
            action: Action::InCopy {
                argv: &["cargo", "update", "rusqlite", "libsqlite3-sys"],
                env: &[],
            },
            modes: &[Mode::NewestSqlite],
            limit: None,
        },
        Step {
            // Every test of the library, the variant matrix against its
            // record included, whatever the version.
            name: "newest-sqlite-tests",
            action: Action::InCopy {
                argv: &["cargo", "test", "-p", "forklite"],
                env: &[("FORKLITE_ANY_SQLITE", "1")],
            },
            modes: &[Mode::NewestSqlite],
            // The slowest green run seen: 208 s.
            limit: minutes(10),
        },
        Step {
            name: "newest-sqlite-cost",
            action: Action::InCopy {
                argv: &["cargo", "test", "-p", "forklite", "--features", "probe", "--test", "cost"],
                env: &[("FORKLITE_ANY_SQLITE", "1")],
            },
            modes: &[Mode::NewestSqlite],
            // The slowest green run seen: 3 s.
            limit: minutes(5),
        },
        Step {
            // Last, and with the variable off: prints the version that was
            // tested above, and fails when the library refuses it. Users who
            // update are then refused too, until a release widens
            // `TESTED_SQLITE`. Off and not left out: a step is given the
            // environment of whoever runs the command, and the way to run
            // the suites on a new SQLite by hand is to set the variable.
            name: "newest-sqlite-accepted",
            action: Action::InCopy {
                argv: &[
                    "cargo",
                    "test",
                    "-p",
                    "forklite",
                    "--test",
                    "sqlite_version",
                    "--",
                    "--nocapture",
                ],
                env: &[("FORKLITE_ANY_SQLITE", "0")],
            },
            modes: &[Mode::NewestSqlite],
            // The slowest green run seen: under a second.
            limit: minutes(5),
        },
        Step {
            name: "trunk-sqlite-build",
            action: Action::TrunkBuild,
            modes: &[Mode::TrunkSqlite],
            limit: None,
        },
        Step {
            // First, so that the log says which SQLite the tests below ran
            // on: the file prints the version it finds.
            name: "trunk-sqlite-version",
            action: Action::WithTrunk {
                argv: &[
                    "cargo",
                    "test",
                    "-p",
                    "forklite",
                    "--locked",
                    "--test",
                    "sqlite_version",
                    "--",
                    "--nocapture",
                ],
            },
            modes: &[Mode::TrunkSqlite],
            // The slowest green run seen: 8 s.
            limit: minutes(5),
        },
        Step {
            name: "trunk-sqlite-tests",
            action: Action::WithTrunk { argv: &["cargo", "test", "-p", "forklite", "--locked"] },
            modes: &[Mode::TrunkSqlite],
            // The slowest green run seen: 124 s.
            limit: minutes(10),
        },
        Step {
            name: "trunk-sqlite-cost",
            action: Action::WithTrunk {
                argv: &[
                    "cargo",
                    "test",
                    "-p",
                    "forklite",
                    "--locked",
                    "--features",
                    "probe",
                    "--test",
                    "cost",
                ],
            },
            modes: &[Mode::TrunkSqlite],
            // The slowest green run seen: 3 s.
            limit: minutes(5),
        },
        Step {
            // The run of `differential-long`, on seeds no earlier run took.
            // `--nocapture` puts the seeds in the log.
            name: "seeds-differential",
            action: Action::NewSeeds {
                argv: &[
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
                    "--nocapture",
                ],
            },
            modes: &[Mode::Seeds],
            // The slowest green run seen: 84 s.
            limit: minutes(5),
        },
        Step {
            name: "python-fmt",
            action: command(&[
                "cargo",
                "fmt",
                "--manifest-path",
                "python/Cargo.toml",
                "--",
                "--check",
            ]),
            modes: &[Mode::Python],
            limit: None,
        },
        Step {
            // The extension starts with the lint levels of the library.
            name: "python-clippy",
            action: command(PYTHON_CLIPPY),
            modes: &[Mode::Python],
            limit: None,
        },
        Step {
            name: "python-venv",
            action: Action::NewVenv { venv: Venv::Built },
            modes: &[Mode::Python],
            limit: None,
        },
        Step {
            name: "python-tools",
            action: Action::InVenv { venv: Venv::Built, argv: INSTALL_THE_TOOLS, env: &[] },
            modes: &[Mode::Python],
            limit: None,
        },
        Step {
            // The wheel a user gets: optimized, from the lock file.
            name: "python-wheel",
            action: Action::InVenv {
                venv: Venv::Built,
                argv: &[
                    "-m",
                    "maturin",
                    "build",
                    "--release",
                    "--locked",
                    "--manifest-path",
                    "python/Cargo.toml",
                    "--out",
                    crate::python::WHEELS,
                ],
                env: &[],
            },
            modes: &[Mode::Python],
            limit: None,
        },
        Step {
            name: "python-install",
            action: Action::InVenv { venv: Venv::Built, argv: INSTALL_THE_WHEEL, env: &[] },
            modes: &[Mode::Python],
            limit: None,
        },
        Step {
            name: "python-test",
            action: Action::InVenv {
                venv: Venv::Built,
                argv: TEST_WHAT_IS_INSTALLED,
                env: &[(crate::python::TESTS_THE_WHEEL, "1")],
            },
            modes: &[Mode::Python],
            // The slowest green run seen: 199 s. Ten minutes would do by that, but
            // a slow runner took 282 s for a run in which one test failed.
            limit: minutes(15),
        },
        Step {
            name: "wheel-tag",
            action: Action::WheelTag,
            modes: &[Mode::PythonTag],
            limit: None,
        },
        Step {
            name: "oldest-venv",
            action: Action::NewVenv { venv: Venv::Oldest },
            modes: &[Mode::PythonOldest],
            limit: None,
        },
        Step {
            // What the tests need and no more: nothing is built here.
            name: "oldest-tools",
            action: Action::InVenv {
                venv: Venv::Oldest,
                argv: &[
                    "-m",
                    "pip",
                    "install",
                    "--disable-pip-version-check",
                    pytest!(),
                    hypothesis!(),
                    pytest_xdist!(),
                ],
                env: &[],
            },
            modes: &[Mode::PythonOldest],
            limit: None,
        },
        Step {
            // The wheel that `python` built, from the directory it is in.
            name: "oldest-install",
            action: Action::InVenv { venv: Venv::Oldest, argv: INSTALL_THE_WHEEL, env: &[] },
            modes: &[Mode::PythonOldest],
            limit: None,
        },
        Step {
            name: "oldest-test",
            action: Action::InVenv {
                venv: Venv::Oldest,
                argv: TEST_WHAT_IS_INSTALLED,
                env: &[(crate::python::TESTS_THE_WHEEL, "1")],
            },
            modes: &[Mode::PythonOldest],
            // That of `python-test`: the same tests on the same machines.
            limit: minutes(15),
        },
        Step {
            name: "sdist-venv",
            action: Action::NewVenv { venv: Venv::Sdist },
            modes: &[Mode::PythonSdist],
            limit: None,
        },
        Step {
            name: "sdist-tools",
            action: Action::InVenv { venv: Venv::Sdist, argv: INSTALL_THE_TOOLS, env: &[] },
            modes: &[Mode::PythonSdist],
            limit: None,
        },
        Step {
            // maturin puts the library in the archive too, and the manifest
            // of the workspace the library takes its versions from.
            name: "sdist-build",
            action: Action::InVenv {
                venv: Venv::Sdist,
                argv: &[
                    "-m",
                    "maturin",
                    "sdist",
                    "--manifest-path",
                    "python/Cargo.toml",
                    "--out",
                    crate::python::SDISTS,
                ],
                env: &[],
            },
            modes: &[Mode::PythonSdist],
            limit: None,
        },
        Step {
            // pip unpacks the archive in the temporary directory of the
            // system and compiles it there, where nothing of the repository
            // is above it: a file left out of the archive is missed. With no
            // cache, because pip would keep the wheel it makes and install
            // that one the next time. The maturin is the one of the
            // environment, held to a version, and not the newest.
            name: "sdist-install",
            action: Action::InVenv {
                venv: Venv::Sdist,
                argv: &[
                    "-m",
                    "pip",
                    "install",
                    "--disable-pip-version-check",
                    "--no-cache-dir",
                    "--no-build-isolation",
                    "--no-binary",
                    "forklite",
                    "--no-index",
                    "--find-links",
                    crate::python::SDISTS,
                    "forklite",
                ],
                env: &[],
            },
            modes: &[Mode::PythonSdist],
            limit: None,
        },
        Step {
            name: "sdist-test",
            action: Action::InVenv {
                venv: Venv::Sdist,
                argv: TEST_WHAT_IS_INSTALLED,
                env: &[(crate::python::TESTS_THE_WHEEL, "1")],
            },
            modes: &[Mode::PythonSdist],
            // That of `python-test`, for the same reason.
            limit: minutes(15),
        },
        Step {
            name: "mcp-venv",
            action: Action::NewVenv { venv: Venv::Mcp },
            modes: &[Mode::Mcp],
            limit: None,
        },
        Step {
            name: "mcp-tools",
            action: Action::InVenv {
                venv: Venv::Mcp,
                argv: &[
                    "-m",
                    "pip",
                    "install",
                    "--disable-pip-version-check",
                    pytest!(),
                    flit_core!(),
                    mcp_sdk!(),
                ],
                env: &[],
            },
            modes: &[Mode::Mcp],
            limit: None,
        },
        Step {
            // The forklite of this commit, and not the published one: a change
            // that breaks the server is found with the change.
            name: "mcp-forklite",
            action: Action::InVenv { venv: Venv::Mcp, argv: INSTALL_THE_WHEEL, env: &[] },
            modes: &[Mode::Mcp],
            limit: None,
        },
        Step {
            name: "mcp-wheel",
            action: Action::InVenv {
                venv: Venv::Mcp,
                argv: &[
                    "-m",
                    "pip",
                    "wheel",
                    "--disable-pip-version-check",
                    "--no-deps",
                    "--no-build-isolation",
                    "--no-cache-dir",
                    "--wheel-dir",
                    crate::python::MCP_WHEELS,
                    "./forklite-mcp",
                ],
                env: &[],
            },
            modes: &[Mode::Mcp],
            limit: None,
        },
        Step {
            // With no index: what the package says it needs has to be what the
            // steps before installed.
            name: "mcp-install",
            action: Action::InVenv {
                venv: Venv::Mcp,
                argv: &[
                    "-m",
                    "pip",
                    "install",
                    "--disable-pip-version-check",
                    "--no-index",
                    "--find-links",
                    crate::python::MCP_WHEELS,
                    "forklite-mcp",
                ],
                env: &[],
            },
            modes: &[Mode::Mcp],
            limit: None,
        },
        Step {
            name: "mcp-test",
            action: Action::InVenv {
                venv: Venv::Mcp,
                argv: &["-m", "pytest", "-p", "no:cacheprovider", "forklite-mcp/tests"],
                env: &[],
            },
            modes: &[Mode::Mcp],
            // Five seconds on Linux. No run in CI was seen when it was set.
            limit: minutes(5),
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

    /// The tests of the Python package mean something only on the wheel the
    /// run built: in an environment made by the run, with the wheel
    /// installed from the directory it was built in and from no index, and
    /// told so, so that the test of where the package came from runs.
    #[test]
    fn the_python_tests_run_on_the_wheel_the_run_built() {
        let steps = for_mode(Mode::Python);
        let at = |name: &str| steps.iter().position(|s| s.name == name).unwrap();
        let argv = |name: &str| match &steps[at(name)].action {
            Action::InVenv { argv, .. } => *argv,
            _ => panic!("{name} does not run in the environment"),
        };
        assert!(matches!(steps[at("python-venv")].action, Action::NewVenv { venv: Venv::Built }));
        let order =
            ["python-venv", "python-tools", "python-wheel", "python-install", "python-test"];
        assert!(order.windows(2).all(|pair| at(pair[0]) < at(pair[1])), "{order:?}");

        let wheels = crate::python::WHEELS;
        let wheel = argv("python-wheel");
        assert!(wheel.windows(2).any(|pair| pair == ["--out", wheels]), "{wheel:?}");
        assert!(wheel.contains(&"--locked") && wheel.contains(&"--release"), "{wheel:?}");
        let install = argv("python-install");
        assert!(install.windows(2).any(|pair| pair == ["--find-links", wheels]), "{install:?}");
        assert!(install.contains(&"--no-index"), "{install:?}");

        let Action::InVenv { env, .. } = &steps[at("python-test")].action else { unreachable!() };
        assert_eq!(*env, [(crate::python::TESTS_THE_WHEEL, "1")]);
        assert_eq!(
            steps[at("python-test")].command_line(),
            "in target/python/venv: FORKLITE_TESTS_THE_WHEEL=\"1\" python -m pytest -p \
             no:cacheprovider python/tests"
        );
        assert_eq!(
            steps[at("python-install")].command_line(),
            "in target/python/venv: python -m pip install --disable-pip-version-check --no-index \
             --find-links target/python/wheels forklite"
        );
        // Each tool the run installs is held to one version.
        for tool in argv("python-tools").iter().filter(|word| !word.starts_with('-')).skip(2) {
            assert!(tool.contains("=="), "{tool} is not held to a version");
        }
    }

    /// The run on the oldest Python is of the wheel `python` built, and not of
    /// one built with that Python: the two would be alike only if nothing in
    /// the build asked which Python it has.
    #[test]
    fn the_oldest_python_is_given_the_wheel_that_was_built_and_builds_none() {
        let steps = for_mode(Mode::PythonOldest);
        let names: Vec<&str> = steps.iter().map(|step| step.name).collect();
        assert_eq!(names, ["oldest-venv", "oldest-tools", "oldest-install", "oldest-test"]);
        assert!(matches!(steps[0].action, Action::NewVenv { venv: Venv::Oldest }));
        for step in &steps[1..] {
            let Action::InVenv { venv, argv, .. } = &step.action else {
                panic!("{} does not run in an environment", step.name);
            };
            assert_eq!(*venv, Venv::Oldest, "{}", step.name);
            assert!(!argv.iter().any(|word| word.contains("maturin")), "{}", step.name);
        }
        // Installed and tested with the words of the run that built it.
        let built = for_mode(Mode::Python);
        for (oldest, name) in [(&steps[2], "python-install"), (&steps[3], "python-test")] {
            let same = built.iter().find(|step| step.name == name).unwrap();
            assert_eq!(
                oldest.command_line(),
                same.command_line().replace(Venv::Built.dir(), Venv::Oldest.dir())
            );
        }
    }

    /// What the tests of the source distribution run on was compiled from the
    /// archive the run made: not from an index, not from a wheel, and not a
    /// build pip kept from another day.
    #[test]
    fn the_source_distribution_is_compiled_and_then_tested() {
        let steps = for_mode(Mode::PythonSdist);
        let names: Vec<&str> = steps.iter().map(|step| step.name).collect();
        let order = ["sdist-venv", "sdist-tools", "sdist-build", "sdist-install", "sdist-test"];
        assert_eq!(names, order);
        assert!(matches!(steps[0].action, Action::NewVenv { venv: Venv::Sdist }));
        for step in &steps[1..] {
            assert!(
                matches!(step.action, Action::InVenv { venv: Venv::Sdist, .. }),
                "{} does not run in the environment of the run",
                step.name
            );
        }
        let has = |step: &Step, words: &[&str]| {
            argv(step).unwrap().windows(words.len()).any(|found| found == words)
        };
        let sdists = crate::python::SDISTS;
        assert!(has(&steps[2], &["maturin", "sdist"]) && has(&steps[2], &["--out", sdists]));
        for words in [
            &["--no-index"][..],
            &["--find-links", sdists],
            &["--no-binary", "forklite"],
            &["--no-cache-dir"],
        ] {
            assert!(has(&steps[3], words), "{words:?}");
        }
        let built = for_mode(Mode::Python);
        let same = built.iter().find(|step| step.name == "python-test").unwrap();
        assert_eq!(
            steps[4].command_line(),
            same.command_line().replace(Venv::Built.dir(), Venv::Sdist.dir())
        );
    }

    /// The server is tested as it is installed, with the forklite of the same
    /// commit, and every tool the run installs is held to one version.
    #[test]
    fn the_mcp_server_is_tested_on_the_forklite_that_was_built() {
        let steps = for_mode(Mode::Mcp);
        let names: Vec<&str> = steps.iter().map(|step| step.name).collect();
        let order =
            ["mcp-venv", "mcp-tools", "mcp-forklite", "mcp-wheel", "mcp-install", "mcp-test"];
        assert_eq!(names, order);
        assert!(matches!(steps[0].action, Action::NewVenv { venv: Venv::Mcp }));
        for step in &steps[1..] {
            assert!(
                matches!(step.action, Action::InVenv { venv: Venv::Mcp, .. }),
                "{} does not run in the environment of the run",
                step.name
            );
        }
        let tools = argv(&steps[1]).unwrap();
        for tool in tools.iter().filter(|word| !word.starts_with('-')).skip(2) {
            assert!(tool.contains("=="), "{tool} is not held to a version");
        }
        assert_eq!(argv(&steps[2]).unwrap(), INSTALL_THE_WHEEL);
        let wheels = crate::python::MCP_WHEELS;
        assert!(argv(&steps[3]).unwrap().windows(2).any(|pair| pair == ["--wheel-dir", wheels]));
        let install = argv(&steps[4]).unwrap();
        assert!(install.windows(2).any(|pair| pair == ["--find-links", wheels]), "{install:?}");
        assert!(install.contains(&"--no-index"), "{install:?}");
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
        for mode in [
            Mode::Fast,
            Mode::Full,
            Mode::Msrv,
            Mode::Miri,
            Mode::Deny,
            Mode::Mutants,
            Mode::NewestSqlite,
            Mode::Seeds,
            Mode::Python,
            Mode::PythonOldest,
            Mode::PythonSdist,
            Mode::Mcp,
        ] {
            assert!(mode.unsupported("windows", "x86_64").is_none(), "{}", mode.name());
        }
        assert!(Mode::TrunkSqlite.unsupported("linux", "x86_64").is_none());
        assert!(Mode::TrunkSqlite.unsupported("linux", "aarch64").is_none());
        for os in ["windows", "macos"] {
            let why = Mode::TrunkSqlite.unsupported(os, "x86_64").unwrap();
            assert!(why.contains("sqlite-trunk") && why.contains(os), "{why}");
        }
        assert!(Mode::PythonTag.unsupported("linux", "x86_64").is_none());
        assert!(Mode::PythonTag.unsupported("linux", "aarch64").is_none());
        let why = Mode::PythonTag.unsupported("windows", "x86_64").unwrap();
        assert!(why.contains("python-tag") && why.contains("windows"), "{why}");
        assert!(Mode::Fuzz.unsupported("linux", "x86_64").is_none());
        assert!(Mode::Fuzz.unsupported("linux", "aarch64").is_none());
        let why = Mode::Fuzz.unsupported("windows", "x86_64").unwrap();
        assert!(why.contains("fuzz") && why.contains("windows"), "{why}");
    }

    /// The two runs on another SQLite take the library's version check out
    /// of the way, or every test would end at the refusal and say nothing.
    /// One step of the newest version leaves it in, and that step comes
    /// last: it is the one that says whether users who update are refused.
    #[test]
    fn the_runs_on_another_sqlite_say_which_one_and_get_past_the_check() {
        let bypass = ("FORKLITE_ANY_SQLITE", "1");
        let newest = for_mode(Mode::NewestSqlite);
        assert!(matches!(newest[0].action, Action::CopyTree), "the copy is made first");
        let mut checked = Vec::new();
        for step in &newest[1..] {
            let Action::InCopy { argv, env } = &step.action else {
                panic!("{} does not run in the copy", step.name);
            };
            // The lock file of the copy has just been changed.
            assert!(!argv.contains(&"--locked"), "{}", step.name);
            if argv[1] == "test" && !env.contains(&bypass) {
                checked.push(step.name);
            }
        }
        assert_eq!(checked, ["newest-sqlite-accepted"]);
        assert_eq!(newest.last().map(|step| step.name), Some("newest-sqlite-accepted"));
        // And it says so itself: a variable the step does not name is the
        // caller's, who may have set it to run the suites by hand.
        let Some(Action::InCopy { env, .. }) = newest.last().map(|step| &step.action) else {
            panic!("the last step does not run in the copy");
        };
        assert_eq!(env, &[("FORKLITE_ANY_SQLITE", "0")]);

        let trunk = for_mode(Mode::TrunkSqlite);
        assert!(matches!(trunk[0].action, Action::TrunkBuild), "the build is made first");
        for step in &trunk[1..] {
            let Action::WithTrunk { argv } = &step.action else {
                panic!("{} is not linked with the trunk build", step.name);
            };
            // The repository's own lock file: only SQLite differs.
            assert!(argv.contains(&"--locked"), "{}", step.name);
        }
        let prints: Vec<&str> = newest
            .iter()
            .chain(&trunk)
            .filter(|step| step.command_line().contains("sqlite_version -- --nocapture"))
            .map(|step| step.name)
            .collect();
        assert_eq!(prints, ["newest-sqlite-accepted", "trunk-sqlite-version"]);
    }

    /// The seeds of the weekly run are those of the full run's test, on
    /// other numbers.
    #[test]
    fn the_run_on_new_seeds_is_the_long_differential_run() {
        let long = all().into_iter().find(|step| step.name == "differential-long").unwrap();
        let Action::Command { argv: fixed, .. } = long.action else {
            panic!("differential-long is not a command");
        };
        let [seeds] = for_mode(Mode::Seeds).try_into().ok().unwrap();
        let Action::NewSeeds { argv } = seeds.action else {
            panic!("{} takes no seed from the clock", seeds.name);
        };
        assert_eq!(argv[..fixed.len()], *fixed);
        assert_eq!(argv[fixed.len()..], ["--nocapture"]);
        assert!(seeds.command_line().starts_with("FORKLITE_FIRST_SEED=<from the clock> cargo "));
    }

    /// The words of a step that is one program, as the step gives them.
    fn argv(step: &Step) -> Option<&'static [&'static str]> {
        match step.action {
            Action::Command { argv, .. }
            | Action::InCopy { argv, .. }
            | Action::InVenv { argv, .. }
            | Action::WithTrunk { argv }
            | Action::NewSeeds { argv } => Some(argv),
            Action::PackagedCrate
            | Action::CopyTree
            | Action::TrunkBuild
            | Action::WheelTag
            | Action::NewVenv { .. } => None,
        }
    }

    /// A long run is one test by its name, of those a plain run leaves out:
    /// `cargo test --test <file> <name> -- --ignored`. When no test of the
    /// file has the name, or the one that has it is no longer marked
    /// `#[ignore]`, that command runs nothing and exits with 0. The runner
    /// fails such a step when it runs, which is in the full run and in the
    /// weekly one; this fails in the quick one, and says which step it is.
    #[test]
    fn a_step_that_runs_ignored_tests_names_one_that_is_there_and_ignored() {
        let mut found = Vec::new();
        for step in all() {
            let Some(argv) = argv(&step) else { continue };
            let Some(dashes) = argv.iter().position(|word| *word == "--") else { continue };
            if !argv[dashes..].contains(&"--ignored") {
                continue;
            }
            let name = step.name;
            let &[.., "--test", file, test] = &argv[..dashes] else {
                panic!("{name}: `--test <file> <name>` must be what comes right before `--`");
            };
            assert!(argv.windows(2).any(|pair| pair == ["-p", "forklite"]), "{name}: {argv:?}");
            let path = format!("{}/../forklite/tests/{file}.rs", env!("CARGO_MANIFEST_DIR"));
            let text = std::fs::read_to_string(&path)
                .unwrap_or_else(|e| panic!("{name}: cannot read {path}: {e}"));
            let lines: Vec<&str> = text.lines().map(str::trim).collect();
            let declared = format!("fn {test}(");
            let Some(at) = lines.iter().position(|line| line.starts_with(&declared)) else {
                panic!("{name}: no function `{test}` in {path}, so the step would run nothing");
            };
            // The attributes of a function, and its comments, are the lines
            // right above it.
            let above: Vec<&str> = lines[..at]
                .iter()
                .rev()
                .copied()
                .take_while(|line| line.starts_with("#[") || line.starts_with("//"))
                .collect();
            assert!(above.contains(&"#[test]"), "{name}: `{test}` in {path} is not a test");
            assert!(
                above.iter().any(|line| line.starts_with("#[ignore")),
                "{name}: `{test}` in {path} is not marked `#[ignore]`, so `--ignored` leaves it \
                 out and the step would run nothing"
            );
            found.push(name);
        }
        assert_eq!(found, ["differential-long", "diff-long", "seeds-differential"]);
    }

    /// Whether a step runs tests: `cargo test` on any toolchain, under Miri
    /// or not, pytest, or the tests of the packed crate.
    fn runs_tests(step: &Step) -> bool {
        match argv(step) {
            Some(argv) => {
                let cargo_test = argv[0] == "cargo" && argv.iter().take(4).any(|w| *w == "test");
                cargo_test || argv.contains(&"pytest")
            }
            None => matches!(step.action, Action::PackagedCrate),
        }
    }

    /// A step that runs tests can hang, so it has a limit; a new one that is
    /// added without a limit fails here. No other step has one.
    #[test]
    fn every_step_that_runs_tests_has_a_time_limit_and_no_other_has() {
        let steps = all();
        let limited: Vec<&str> =
            steps.iter().filter(|step| step.limit.is_some()).map(|step| step.name).collect();
        let testing: Vec<&str> =
            steps.iter().filter(|step| runs_tests(step)).map(|step| step.name).collect();
        assert_eq!(limited, testing);
        assert!(testing.len() >= 17, "{testing:?}");
        for step in &steps {
            let Some(limit) = step.limit else { continue };
            // Whole minutes, at least five and under the hour: long enough
            // for a build from nothing on a slow machine, and a hang is ended
            // long before GitHub ends the job.
            let seconds = limit.as_secs();
            let whole = seconds.is_multiple_of(60) && limit.subsec_nanos() == 0;
            assert!(whole && (300..3_600).contains(&seconds), "{}: {limit:?}", step.name);
        }
        // The quick run, which the stop hook waits for, and the full one.
        let limit = |name: &str| steps.iter().find(|step| step.name == name).unwrap().limit;
        assert_eq!(limit("test-quick"), minutes(5));
        assert_eq!(limit("test"), Some(Duration::from_secs(600)));
        assert_eq!(limit("clippy"), None);
        // What holds itself to a time is left to its tool.
        assert_eq!(limit("fuzz-import"), None);
        assert_eq!(limit("mutants-page-table"), None);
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
