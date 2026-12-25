//! `cargo xtask bench-gate`: the timing claims, held as ratios.
//!
//! A shared machine cannot hold an absolute time: the same commit is twice
//! as slow on a busy runner. What the documentation claims is mostly shape,
//! though: a pooled step is several times faster than an unpooled one, a
//! fork does not get slower with the size of the database, a read does not
//! get slower down a chain of versions, a search is several times faster
//! than replaying it. Each of those is a ratio of two numbers measured in
//! one run on one machine, and the thresholds in `bench/gate.toml` are far
//! from the recorded values, so noise does not trip them and a regression of
//! the shape does.
//!
//! The numbers come from `forklite-bench`, the program that produced the
//! recorded results, read from the lines it prints. Each command is run
//! [`RUNS`] times and the best run counts: the fastest time, the highest
//! rate. Noise only ever makes a run slower.
//!
//! This is not a step of `verify` and not a job the gate waits for. The
//! project's own rule is that a difference under 15% on a shared machine
//! means nothing, and a pull request must not fail on weather.

use crate::process;
use std::path::Path;
use std::process::Stdio;

/// Where the thresholds are, from the root of the repository.
pub const THRESHOLDS: &str = "bench/gate.toml";

/// How many times each command is run.
const RUNS: usize = 3;

/// The two datasets: the same twenty tables, ten times the rows.
const SMALL: &str = "data/10mb_20t.db";
const LARGE: &str = "data/100mb_20t.db";

/// What one run of the benchmarks measured. Times are nanoseconds, rates
/// are expansions per second.
#[derive(Clone, Copy, Debug, PartialEq)]
pub struct Measured {
    pub pooled_step: f64,
    pub unpooled_step: f64,
    pub fork_small: f64,
    pub fork_large: f64,
    pub read_shallow: f64,
    pub read_deep: f64,
    pub forklite_rate: f64,
    pub replay_rate: f64,
}

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum Bound {
    AtLeast,
    AtMost,
}

pub struct Ratio {
    /// The name of its threshold in `bench/gate.toml`.
    pub key: &'static str,
    pub what: &'static str,
    pub bound: Bound,
    pub of: fn(&Measured) -> f64,
}

pub const RATIOS: &[Ratio] = &[
    Ratio {
        key: "pooled_step_at_least",
        what: "an expansion on a new connection over one on a pooled connection",
        bound: Bound::AtLeast,
        of: |m| m.unpooled_step / m.pooled_step,
    },
    Ratio {
        key: "fork_by_size_at_most",
        what: "fork to first query at 100 MB over 10 MB, the same tables",
        bound: Bound::AtMost,
        of: |m| m.fork_large / m.fork_small,
    },
    Ratio {
        key: "read_by_depth_at_most",
        what: "a point read 1,000 versions down a chain over one version down",
        bound: Bound::AtMost,
        of: |m| m.read_deep / m.read_shallow,
    },
    Ratio {
        key: "search_over_replay_at_least",
        what: "expansions per second of forklite over replay, the MCTS shape",
        bound: Bound::AtLeast,
        of: |m| m.forklite_rate / m.replay_rate,
    },
];

/// The `name = number` lines of the thresholds file. A `#` starts a comment.
pub fn thresholds(text: &str) -> Result<Vec<(String, f64)>, String> {
    let mut found: Vec<(String, f64)> = Vec::new();
    for line in text.lines() {
        let line = line.split('#').next().unwrap_or_default().trim();
        if line.is_empty() {
            continue;
        }
        let (key, value) =
            line.split_once('=').ok_or_else(|| format!("`{line}` is not `name = number`"))?;
        let key = key.trim();
        let value: f64 = value
            .trim()
            .parse()
            .map_err(|_| format!("the value of `{key}` is not a number: `{}`", value.trim()))?;
        if !value.is_finite() || value <= 0.0 {
            return Err(format!("the value of `{key}` must be a positive number"));
        }
        if found.iter().any(|(other, _)| other == key) {
            return Err(format!("`{key}` is given twice"));
        }
        if !RATIOS.iter().any(|ratio| ratio.key == key) {
            return Err(format!("`{key}` is not the name of a ratio"));
        }
        found.push((key.to_string(), value));
    }
    for ratio in RATIOS {
        if !found.iter().any(|(key, _)| key == ratio.key) {
            return Err(format!("`{}` has no threshold", ratio.key));
        }
    }
    Ok(found)
}

pub struct Verdict {
    pub key: &'static str,
    pub what: &'static str,
    pub bound: Bound,
    pub value: f64,
    pub threshold: f64,
    pub holds: bool,
}

/// Each ratio beside its threshold. A ratio that is not a number does not
/// hold, whatever its bound.
pub fn verdicts(measured: &Measured, thresholds: &[(String, f64)]) -> Vec<Verdict> {
    RATIOS
        .iter()
        .filter_map(|ratio| {
            let threshold = thresholds.iter().find(|(key, _)| key == ratio.key)?.1;
            let value = (ratio.of)(measured);
            let holds = value.is_finite()
                && match ratio.bound {
                    Bound::AtLeast => value >= threshold,
                    Bound::AtMost => value <= threshold,
                };
            Some(Verdict {
                key: ratio.key,
                what: ratio.what,
                bound: ratio.bound,
                value,
                threshold,
                holds,
            })
        })
        .collect()
}

/// The median of the line of `output` that starts with `label`, in
/// nanoseconds: the number and the unit after `p50`.
pub fn p50(output: &str, label: &str) -> Option<f64> {
    let line = output.lines().find(|line| line.starts_with(label))?;
    let mut words = line.split_whitespace().skip_while(|word| *word != "p50").skip(1);
    let number: f64 = words.next()?.parse().ok()?;
    let scale = match words.next()? {
        "ns" => 1.0,
        "us" => 1e3,
        "ms" => 1e6,
        "s" => 1e9,
        _ => return None,
    };
    Some(number * scale)
}

/// The rate of the first `search` line of `output`: the number before
/// `nodes/s`.
pub fn nodes_per_second(output: &str) -> Option<f64> {
    let line = output.lines().find(|line| line.starts_with("search "))?;
    let words: Vec<&str> = line.split_whitespace().collect();
    let at = words.iter().position(|word| *word == "nodes/s")?;
    words.get(at.checked_sub(1)?)?.parse().ok()
}

/// Runs `forklite-bench` with `args` in `root` and returns what it printed.
fn bench(root: &Path, args: &[&str], pool: Option<&str>) -> Result<String, String> {
    let mut command = process::command("cargo");
    command
        .args(["run", "--quiet", "--release", "--locked", "-p", "forklite-bench"])
        .args(["--bin", "forklite-bench", "--"])
        .args(args)
        .current_dir(root)
        .stdin(Stdio::null());
    match pool {
        Some(size) => command.env("FORKLITE_POOL", size),
        // The pool of the library's defaults, whatever the caller has set.
        None => command.env_remove("FORKLITE_POOL"),
    };
    let output = command.output().map_err(|e| format!("cannot start cargo: {e}"))?;
    let text = format!(
        "{}{}",
        String::from_utf8_lossy(&output.stdout),
        String::from_utf8_lossy(&output.stderr)
    );
    if output.status.success() {
        Ok(text)
    } else {
        Err(format!("`forklite-bench {}` failed:\n{text}", args.join(" ")))
    }
}

/// One number read from what a benchmark printed.
type Reading<'a> = &'a dyn Fn(&str) -> Option<f64>;

/// The best of [`RUNS`] runs of one command: for each reading, the lowest
/// value when `lowest`, the highest otherwise.
fn best(
    root: &Path,
    args: &[&str],
    pool: Option<&str>,
    lowest: bool,
    readings: &[Reading<'_>],
) -> Result<Vec<f64>, String> {
    let mut kept: Vec<Option<f64>> = vec![None; readings.len()];
    for _ in 0..RUNS {
        let output = bench(root, args, pool)?;
        for (slot, reading) in kept.iter_mut().zip(readings) {
            let value = reading(&output).ok_or_else(|| {
                format!(
                    "`forklite-bench {}` did not print a line this gate reads:\n{output}",
                    args.join(" ")
                )
            })?;
            *slot = Some(match *slot {
                Some(old) if lowest => old.min(value),
                Some(old) => old.max(value),
                None => value,
            });
        }
    }
    Ok(kept.into_iter().flatten().collect())
}

/// Generates the datasets that are not there and runs the benchmarks.
pub fn measure(root: &Path) -> Result<Measured, String> {
    for (path, megabytes) in [(SMALL, "10"), (LARGE, "100")] {
        if !root.join(path).exists() {
            print!("{}", bench(root, &["gen", megabytes, "20"], None)?);
        }
    }
    let step: Reading<'_> = &|out| p50(out, "expand node (apply)");
    let fork: Reading<'_> = &|out| p50(out, "fork to first query");
    let shallow: Reading<'_> = &|out| p50(out, "read at chain depth 1 ");
    let deep: Reading<'_> = &|out| p50(out, "read at chain depth 1000 ");
    let rate: Reading<'_> = &nodes_per_second;

    let small = best(root, &["fork", SMALL], None, true, &[step, fork])?;
    let unpooled = best(root, &["fork", SMALL], Some("0"), true, &[step])?;
    let large = best(root, &["fork", LARGE], None, true, &[fork])?;
    let chain = best(root, &["extra", SMALL], None, true, &[shallow, deep])?;
    let search = |engine: &str| {
        best(root, &["search", engine, "mcts", SMALL, "1000", "20000"], None, false, &[rate])
    };
    let (forklite, replay) = (search("forklite")?, search("replay")?);

    let reading = |values: &[f64], at: usize| {
        values.get(at).copied().ok_or_else(|| "a reading is missing".to_string())
    };
    Ok(Measured {
        pooled_step: reading(&small, 0)?,
        fork_small: reading(&small, 1)?,
        unpooled_step: reading(&unpooled, 0)?,
        fork_large: reading(&large, 0)?,
        read_shallow: reading(&chain, 0)?,
        read_deep: reading(&chain, 1)?,
        forklite_rate: reading(&forklite, 0)?,
        replay_rate: reading(&replay, 0)?,
    })
}

/// What the command prints: the readings, then each ratio beside its
/// threshold.
pub fn report(measured: &Measured, verdicts: &[Verdict]) -> String {
    let microseconds = |nanoseconds: f64| format!("{:.1} us", nanoseconds / 1e3);
    let mut lines = vec![
        format!("best of {RUNS} runs of each command:"),
        format!(
            "  expansion            pooled {}, unpooled {}",
            microseconds(measured.pooled_step),
            microseconds(measured.unpooled_step)
        ),
        format!(
            "  fork to first query  10 MB {}, 100 MB {}",
            microseconds(measured.fork_small),
            microseconds(measured.fork_large)
        ),
        format!(
            "  point read           depth 1 {}, depth 1000 {}",
            microseconds(measured.read_shallow),
            microseconds(measured.read_deep)
        ),
        format!(
            "  MCTS, expansions/s   forklite {:.0}, replay {:.0}",
            measured.forklite_rate, measured.replay_rate
        ),
        String::new(),
    ];
    for verdict in verdicts {
        let sign = match verdict.bound {
            Bound::AtLeast => ">=",
            Bound::AtMost => "<=",
        };
        lines.push(format!(
            "{}  {:<28} {:>6.2}  {sign} {:<4}  {}",
            if verdict.holds { "holds" } else { "FAILS" },
            verdict.key,
            verdict.value,
            verdict.threshold,
            verdict.what
        ));
    }
    let holding = verdicts.iter().filter(|verdict| verdict.holds).count();
    lines.push(String::new());
    lines.push(if holding == verdicts.len() {
        format!("PASSED: {holding} of {} ratios hold", verdicts.len())
    } else {
        format!("FAILED: {holding} of {} ratios hold", verdicts.len())
    });
    lines.join("\n")
}

#[cfg(test)]
mod tests {
    use super::*;

    const SOUND: Measured = Measured {
        pooled_step: 20_000.0,
        unpooled_step: 150_000.0,
        fork_small: 100_000.0,
        fork_large: 102_000.0,
        read_shallow: 1_800.0,
        read_deep: 1_800.0,
        forklite_rate: 40_000.0,
        replay_rate: 6_000.0,
    };

    fn file() -> Vec<(String, f64)> {
        let path = concat!(env!("CARGO_MANIFEST_DIR"), "/../bench/gate.toml");
        thresholds(&std::fs::read_to_string(path).unwrap()).unwrap()
    }

    #[test]
    fn the_file_in_the_repository_has_a_threshold_for_every_ratio() {
        assert_eq!(file().len(), RATIOS.len());
    }

    #[test]
    fn thresholds_are_names_and_numbers() {
        let text = "# a comment\npooled_step_at_least = 2.0  # recorded 4.6\n\n\
                    fork_by_size_at_most=1.5\nread_by_depth_at_most = 1.3\n\
                    search_over_replay_at_least = 2\n";
        let found = thresholds(text).unwrap();
        assert_eq!(found[0], ("pooled_step_at_least".to_string(), 2.0));
        assert_eq!(found[3], ("search_over_replay_at_least".to_string(), 2.0));
    }

    #[test]
    fn a_thresholds_file_that_is_wrong_is_refused() {
        let whole = "pooled_step_at_least = 2\nfork_by_size_at_most = 1.5\n\
                     read_by_depth_at_most = 1.3\nsearch_over_replay_at_least = 2\n";
        assert!(thresholds(whole).is_ok());
        for (text, why) in [
            ("pooled_step_at_least = 2\n", "has no threshold"),
            (&format!("{whole}another = 1\n"), "is not the name of a ratio"),
            (&format!("{whole}pooled_step_at_least = 3\n"), "is given twice"),
            (&whole.replace("1.5", "fast"), "is not a number"),
            (&whole.replace("1.5", "0"), "must be a positive number"),
            (&whole.replace("1.5", "inf"), "must be a positive number"),
            (&format!("{whole}no equals sign\n"), "is not `name = number`"),
        ] {
            let refused = thresholds(text).unwrap_err();
            assert!(refused.contains(why), "{text:?} gave {refused:?}");
        }
    }

    #[test]
    fn sound_measurements_hold_every_ratio() {
        let verdicts = verdicts(&SOUND, &file());
        assert_eq!(verdicts.len(), RATIOS.len());
        assert!(verdicts.iter().all(|verdict| verdict.holds));
        assert!(report(&SOUND, &verdicts).ends_with("PASSED: 4 of 4 ratios hold"));
    }

    #[test]
    fn each_regression_fails_its_own_ratio_and_no_other() {
        let cases: [(&str, Measured); 4] = [
            // The pool no longer helps.
            ("pooled_step_at_least", Measured { pooled_step: 140_000.0, ..SOUND }),
            // A fork that costs by the size of the database.
            ("fork_by_size_at_most", Measured { fork_large: 1_000_000.0, ..SOUND }),
            // A read that walks the chain.
            ("read_by_depth_at_most", Measured { read_deep: 18_000.0, ..SOUND }),
            // A search no faster than replaying it.
            ("search_over_replay_at_least", Measured { forklite_rate: 7_000.0, ..SOUND }),
        ];
        for (key, measured) in cases {
            let verdicts = verdicts(&measured, &file());
            let failing: Vec<&str> =
                verdicts.iter().filter(|verdict| !verdict.holds).map(|v| v.key).collect();
            assert_eq!(failing, [key]);
            assert!(report(&measured, &verdicts).ends_with("FAILED: 3 of 4 ratios hold"));
        }
    }

    #[test]
    fn a_ratio_that_is_not_a_number_does_not_hold() {
        // Zero over zero, and a number over zero.
        for measured in [
            Measured { read_shallow: 0.0, read_deep: 0.0, ..SOUND },
            Measured { fork_small: 0.0, ..SOUND },
            Measured { replay_rate: 0.0, ..SOUND },
        ] {
            assert!(verdicts(&measured, &file()).iter().any(|verdict| !verdict.holds));
        }
    }

    #[test]
    fn the_median_is_read_with_its_unit() {
        let output = "\
prepare                p50    1.5 us  p99    2.9 us  max   12.1 us  (n=2000)
fork to first query    p50   33.0 us  p99   52.4 us  max  134.4 us  (n=2000)
discard snapshot       p50    420 ns  p99    1.1 us  max   12.1 us  (n=2000)
file copy              fork          p50   2.50 ms  p99   3.10 ms  max   4.00 ms  (n=40)
read at chain depth 1    p50    1.6 us  p99    2.0 us  max   35.1 us  (n=2000)
read at chain depth 1000 p50    2.0 us  p99    2.6 us  max    9.4 us  (n=2000)
";
        let close = |value: Option<f64>, wanted: f64| {
            let value = value.unwrap();
            assert!((value - wanted).abs() < 1e-6 * wanted, "{value} is not {wanted}");
        };
        close(p50(output, "fork to first query"), 33_000.0);
        close(p50(output, "discard snapshot"), 420.0);
        close(p50(output, "file copy"), 2_500_000.0);
        close(p50(output, "read at chain depth 1 "), 1_600.0);
        close(p50(output, "read at chain depth 1000 "), 2_000.0);
        assert_eq!(p50(output, "expand node (apply)"), None);
        assert_eq!(p50("fork to first query    no samples", "fork to first query"), None);
    }

    #[test]
    fn the_rate_is_the_number_before_its_unit() {
        let output = "search forklite  mcts 10mb_20t.db        frontier  1000   20000 expansions      \
                      39648 nodes/s  peak   82.8 MiB  (database 10.2 MiB)  pool 16  checksum 1\n";
        assert_eq!(nodes_per_second(output), Some(39_648.0));
        assert_eq!(nodes_per_second("error: no such file\n"), None);
    }
}
