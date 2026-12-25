//! A database is created only on a SQLite version the tests ran on.
//!
//! Connection reuse relies in part on behaviour SQLite does not document
//! (docs/correctness.md), so the library accepts the versions it was tested
//! with, every patch release of 3.55, and refuses any other with
//! `Error::UnsupportedSqlite`.
//!
//! The version the check is told about is a hidden option that exists only
//! with the cargo feature `internal-test-variants`, which this crate's tests
//! turn on and the published crate cannot. Without the feature only the last
//! test is compiled.

use forklite::rusqlite::{self, ffi};
use forklite::{Db, Error, Options};

/// `FORKLITE_ANY_SQLITE` is how the tests are run on a SQLite that is not
/// accepted yet. Such a run says nothing about what is accepted.
fn any_sqlite_is_taken() -> bool {
    std::env::var("FORKLITE_ANY_SQLITE").is_ok_and(|value| !value.is_empty() && value != "0")
}

#[cfg(feature = "internal-test-variants")]
fn told(version: i32) -> Options {
    Options { linked_sqlite: Some(version), ..Options::default() }
}

#[cfg(feature = "internal-test-variants")]
#[test]
fn a_version_outside_the_tested_range_is_refused() {
    for version in [3_054_999, 3_056_000, 3_045_001, 4_000_000, 0, i32::MAX] {
        match Db::new(told(version)) {
            Err(Error::UnsupportedSqlite { linked }) => assert_eq!(linked, version),
            Err(other) => panic!("{version} was refused for another reason: {other}"),
            Ok(_) => panic!("a database was created on SQLite {version}"),
        }
    }
}

#[cfg(feature = "internal-test-variants")]
#[test]
fn every_patch_release_of_the_tested_minor_is_accepted() {
    for version in [3_055_000, 3_055_001, 3_055_999] {
        if let Err(why) = Db::new(told(version)) {
            panic!("SQLite {version} was refused: {why}");
        }
    }
}

/// Loading a database is creating one.
#[cfg(feature = "internal-test-variants")]
#[test]
fn an_import_is_refused_like_a_new_database() -> Result<(), Error> {
    let image = {
        let db = Db::new(told(3_055_000))?;
        let ((), filled) = db.head().apply(|tx| tx.execute_batch("CREATE TABLE t(v)"))?;
        filled.export_bytes()
    };
    assert!(Db::import_bytes(&image, told(3_055_000)).is_ok());
    assert!(matches!(
        Db::import_bytes(&image, told(3_056_000)),
        Err(Error::UnsupportedSqlite { linked: 3_056_000 })
    ));
    assert!(matches!(
        Db::import_bytes(&[], told(3_056_000)),
        Err(Error::UnsupportedSqlite { linked: 3_056_000 })
    ));
    Ok(())
}

/// The error says what was found and what would have been accepted, as
/// SQLite writes versions.
#[cfg(feature = "internal-test-variants")]
#[test]
fn the_error_names_both_versions() {
    let Err(refused) = Db::new(told(3_056_001)) else {
        panic!("a database was created on SQLite 3.56.1");
    };
    let text = refused.to_string();
    assert!(text.contains("SQLite 3.56.1 is linked"), "{text}");
    assert!(text.contains("3.55.0 to 3.55.999"), "{text}");
}

/// The SQLite this crate is built with by default is one of the accepted
/// versions, and it is the one whose header the bindings were made from: a
/// library and a header of different versions would make the number checked
/// say little about the code that runs.
///
/// The version found is printed first, for the runs on another SQLite
/// (`cargo xtask sqlite-newest`, `sqlite-trunk`), whose logs have to say
/// which one that was.
#[test]
fn the_bundled_sqlite_is_accepted() {
    let linked = rusqlite::version_number();
    println!("linked SQLite: {} ({linked})", rusqlite::version());
    if any_sqlite_is_taken() {
        return;
    }
    assert_eq!(linked, ffi::SQLITE_VERSION_NUMBER, "the library is not the header's version");
    assert!((3_055_000..=3_055_999).contains(&linked), "the linked SQLite is {linked}");
    if let Err(why) = Db::new(Options::default()) {
        panic!("the default build creates no database: {why}");
    }
}
