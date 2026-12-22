//! Every mechanism is load-bearing: take one away and the oracle fails.
//!
//! A test that has only ever passed has shown nothing about what it would
//! catch. This file runs the cases of the model oracle (`common/model.rs`)
//! on the library with one mechanism taken away at a time, and each time one
//! of them must fail within a fixed number of cases. The cases are drawn from
//! a fixed seed, so they are the same on every run and on every machine: a
//! fault is caught at the same case or not at all.
//!
//! What is taken away is a variant of `forklite::Fault`, or one of the two
//! incorrect modes the library keeps for its comparison of mechanisms. Both
//! exist only with the cargo feature `experimental`, which this crate's tests
//! turn on and the published crate cannot.
//!
//! Three things the plan for this file named are not caught here. Two cannot
//! be seen through the public API with lineage ids, the default; the third
//! belongs to another file:
//!
//! - Keeping the work of an `apply` whose closure failed. `apply` returns
//!   the snapshot together with the closure's value, so without the value
//!   there is no snapshot to return, kept or not.
//! - Opening a connection on every call is a variant of `Fault`, but it
//!   changes no answer: `tests/cost.rs` is what has to fail with it.
//! - Skipping the cookie check when a connection returns to the pool. A
//!   connection that changed its schema inside a `read` would be filed under
//!   a schema id whose snapshots all carry the older cookie, and SQLite
//!   reloads the schema by itself when the cookie it parsed is not the
//!   file's. The check is kept; this file cannot show that it is needed.
//!
//! One test runs by default, because the live-object counters are
//! process-wide. The other prints how long each fault survives, for setting
//! the numbers below; run it alone, with `--ignored`.

mod common;
#[path = "common/model.rs"]
mod harness;

use forklite::{CacheReset, Experiment, Fault, Options, SchemaIdentity};
use proptest::test_runner::{Config, RngAlgorithm, TestCaseError, TestError, TestRng, TestRunner};
use std::cell::Cell;

/// The cases the library with no fault must pass here. `model.rs` runs its
/// own, drawn from a new seed each time; these are the ones the faults are
/// measured against.
const SOUND_CASES: u32 = 512;

/// Who has to catch a fault.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
enum Catcher {
    /// Nothing: this is the library as it is.
    Nobody,
    /// The model oracle, within this many cases.
    Model(u32),
    /// `tests/cost.rs`: the answers stay right and only the cost changes, so
    /// the model has nothing to see.
    Cost,
}

/// Where a fault stands in `Fault::ALL`, and who has to catch it.
///
/// The match is exhaustive, so a new variant of `Fault` does not compile
/// until it has a line here, and the line is where it gets its catcher.
/// Today every fault the model catches is caught within the first ten cases
/// (`how_long_each_fault_survives` prints where); the numbers leave room for
/// the operations to change before this test fails.
fn line(fault: Fault) -> (usize, Catcher) {
    match fault {
        Fault::None => (0, Catcher::Nobody),
        Fault::DirtyConnection => (1, Catcher::Model(64)),
        Fault::StaleRowid => (2, Catcher::Model(64)),
        Fault::BoundWhileIdle => (3, Catcher::Model(64)),
        Fault::IgnoreExpected => (4, Catcher::Model(64)),
        Fault::ApplyKeepsSchemaId => (5, Catcher::Model(64)),
        Fault::ForkKeepsSchemaId => (6, Catcher::Model(64)),
        Fault::FreezeInTransaction => (7, Catcher::Model(64)),
        Fault::OpenEveryTime => (8, Catcher::Cost),
        // Every reuse is an error where the model expects an answer.
        Fault::PurgeRefused => (9, Catcher::Model(64)),
    }
}

/// The library with something taken away that the model has to notice: a
/// name, the settings that take it away, and the cases it may survive.
fn broken() -> Vec<(String, Options, u32)> {
    let sound = Experiment {
        cache_reset: CacheReset::FileControl,
        schema_identity: SchemaIdentity::Lineage,
    };
    let mode = |experiment| Options { experiment, ..Options::default() };
    let mut out = vec![
        (
            "CacheReset::None".to_owned(),
            mode(Experiment { cache_reset: CacheReset::None, ..sound }),
            64,
        ),
        (
            "SchemaIdentity::CookieOnly".to_owned(),
            mode(Experiment { schema_identity: SchemaIdentity::CookieOnly, ..sound }),
            64,
        ),
    ];
    for fault in Fault::ALL {
        if let Catcher::Model(cases) = line(fault).1 {
            let opts = Options { fault, experiment: sound, ..Options::default() };
            out.push((format!("Fault::{fault:?}"), opts, cases));
        }
    }
    out
}

/// Runs up to `cases` cases of the model oracle on a library with the
/// settings of `base`. `None` when all of them pass; otherwise the number of
/// the first case that fails, counted from one, and what it said.
fn first_failure(base: &Options, cases: u32) -> Option<(u32, String)> {
    // No shrinking and nothing written: the question is only whether a case
    // fails.
    let config =
        Config { cases, failure_persistence: None, max_shrink_iters: 0, ..Config::default() };
    let rng = TestRng::deterministic_rng(RngAlgorithm::ChaCha);
    let mut runner = TestRunner::new_with_rng(config, rng);
    let ran = Cell::new(0u32);
    let result = runner.run(&harness::input(), |input| {
        ran.set(ran.get() + 1);
        harness::run(&input, base).map_err(TestCaseError::fail)
    });
    match result {
        Ok(()) => None,
        Err(TestError::Fail(why, _)) => Some((ran.get(), why.to_string())),
        Err(TestError::Abort(why)) => panic!("the cases could not be drawn: {why}"),
    }
}

#[test]
fn every_fault_fails_the_model_oracle() {
    // `Fault::ALL` is every variant: each has its own place in it, and the
    // match in `line` cannot leave one out.
    for (at, fault) in Fault::ALL.into_iter().enumerate() {
        assert_eq!(line(fault).0, at, "{fault:?} is not where `Fault::ALL` has it");
    }
    assert_eq!(line(Fault::None).1, Catcher::Nobody);

    // With nothing taken away the same cases pass. Without this, a model
    // that fails on everything would catch every fault.
    let sound = Options::default();
    assert_eq!(sound.fault, Fault::None, "the default takes a mechanism away");
    if let Some((case, why)) = first_failure(&sound, SOUND_CASES) {
        panic!("the library with no fault fails case {case}: {why}");
    }

    let mut survivors = Vec::new();
    for (name, opts, cases) in broken() {
        if first_failure(&opts, cases).is_none() {
            survivors.push(format!("{name} survives {cases} cases"));
        }
    }
    assert!(survivors.is_empty(), "the model oracle does not catch what it has to: {survivors:#?}");
}

/// Prints the case at which each fault is caught, and what the oracle said.
#[test]
#[ignore = "a table for setting the budgets; run alone with --ignored --nocapture"]
fn how_long_each_fault_survives() {
    for (name, opts, cases) in broken() {
        match first_failure(&opts, 4_000) {
            Some((case, why)) => println!("{name}: case {case} of a budget of {cases}: {why}"),
            None => println!("{name}: survives 4000 cases"),
        }
    }
}
