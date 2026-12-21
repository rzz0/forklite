//! The public API against a naive model, on random lists of operations
//! that shrink.
//!
//! `differential.rs` grows one tree of forks from a seed. This file draws a
//! list of operations instead, so that a failure shrinks to the few
//! operations that cause it, and it covers what that file leaves out: forks
//! that stay open across other operations, transactions left open on them,
//! the head and its two ways of moving, export and import. The model and the
//! operations are in `common/model.rs`.
//!
//! One test, because the live-object counters are process-wide and each test
//! file is its own process.

mod common;
#[path = "common/model.rs"]
mod harness;

use forklite::Options;
use proptest::prelude::*;
use proptest::test_runner::FileFailurePersistence;

proptest! {
    // 256 cases unless `PROPTEST_CASES` says otherwise; the quick
    // verification runs 16. A failure shrinks, and its seed is written to
    // `proptest-regressions/model.txt`, which every later run replays first.
    #![proptest_config(ProptestConfig {
        failure_persistence: Some(Box::new(FileFailurePersistence::Direct(
            "proptest-regressions/model.txt",
        ))),
        max_shrink_iters: 4096,
        ..ProptestConfig::default()
    })]

    #[test]
    fn the_api_matches_the_model(input in harness::input()) {
        harness::run(&input, &Options::default()).map_err(TestCaseError::fail)?;
    }
}
