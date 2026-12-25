//! Which mechanisms the library uses when nobody chooses.
//!
//! The switches are visible only with the cargo feature
//! `internal-test-variants`, which this crate's tests turn on and the
//! published crate cannot, so without it this file is empty. The library
//! takes its default from one constant in both builds; what is read here is
//! that constant.
#![cfg(feature = "internal-test-variants")]

use forklite::{CacheReset, Experiment, Fault, Options, SchemaIdentity};

/// With the feature, two variables change the default for a whole process.
/// A run that sets one is asking for another mechanism, and this file then
/// has nothing to say about it.
fn the_environment_chooses() -> bool {
    ["FORKLITE_CACHE_RESET", "FORKLITE_SCHEMA_IDENTITY"]
        .iter()
        .any(|name| std::env::var_os(name).is_some())
}

/// A reused connection drops its page cache through
/// `SQLITE_FCNTL_RESET_CACHE`, which SQLite documents, and serves only the
/// snapshots whose schema it parsed.
#[test]
fn the_default_is_the_documented_file_control() {
    if the_environment_chooses() {
        return;
    }
    let default = Experiment::default();
    assert_eq!(default.cache_reset, CacheReset::FileControl);
    assert_eq!(default.schema_identity, SchemaIdentity::Lineage);
}

/// `Options::default()` is that default with nothing taken away.
#[test]
fn default_options_carry_the_default() {
    if the_environment_chooses() {
        return;
    }
    let opts = Options::default();
    assert_eq!(opts.experiment, Experiment::default());
    assert_eq!(opts.fault, Fault::None);
}
