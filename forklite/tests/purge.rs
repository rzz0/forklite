//! A connection whose page cache SQLite did not purge is not reused.
//!
//! The purge is `SQLITE_FCNTL_RESET_CACHE`. A SQLite that does not know the
//! opcode hands it to the VFS, which answers `SQLITE_NOTFOUND`, and the
//! cache then still holds pages of the snapshot the connection served
//! before. The bundled SQLite knows the opcode, so the refusal is made with
//! `Fault::PurgeRefused`, which exists only with the cargo feature
//! `internal-test-variants`; without the feature this file is empty.
#![cfg(feature = "internal-test-variants")]

use forklite::{CacheReset, Db, Error, Experiment, Fault, Options, SchemaIdentity, Snapshot};

fn value(snapshot: &Snapshot) -> Result<i64, Error> {
    snapshot.read(|c| c.query_row("SELECT v FROM t", [], |row| row.get(0)))
}

/// A database with a pool of one, whose purge is answered as `fault` says.
fn database(fault: Fault) -> Result<(Db, Snapshot), Error> {
    let experiment = Experiment {
        cache_reset: CacheReset::FileControl,
        schema_identity: SchemaIdentity::Lineage,
    };
    let db = Db::new(Options { pool_size: 1, experiment, fault, ..Options::default() })?;
    // The first call opens the connection, so nothing is purged yet.
    let ((), base) = db
        .head()
        .apply(|tx| tx.execute_batch("CREATE TABLE t(v INTEGER); INSERT INTO t VALUES (1);"))?;
    Ok((db, base))
}

#[test]
fn a_refused_purge_is_an_error_and_closes_the_connection() -> Result<(), Error> {
    let (db, base) = database(Fault::PurgeRefused)?;
    assert_eq!(db.stats().pooled_connections, 1);

    // The second call would reuse the connection of the first.
    let refused = match base.apply(|tx| tx.execute("UPDATE t SET v = 2", [])) {
        Ok(_) => panic!("a connection whose cache was not purged was used"),
        Err(e) => e,
    };
    let text = refused.to_string();
    assert!(text.contains("SQLITE_FCNTL_RESET_CACHE"), "the error does not name the purge: {text}");
    match refused {
        Error::Sqlite(rusqlite::Error::SqliteFailure(code, _)) => {
            assert_eq!(code.extended_code.get(), rusqlite::ffi::SQLITE_NOTFOUND);
        }
        other => panic!("not SQLite's result code: {other:?}"),
    }
    // The connection was closed, not returned, and the pool says so.
    let stats = db.stats();
    assert_eq!(stats.pooled_connections, 0);
    assert_eq!((stats.pool_opened, stats.pool_reused, stats.pool_discarded), (1, 0, 1));

    // The call after that opens a connection of its own and answers right:
    // the refused update changed nothing.
    assert_eq!(value(&base)?, 1);
    assert_eq!(db.stats().pooled_connections, 1);

    // And the one after that meets the refusal again, on `read` as well.
    assert!(value(&base).is_err());
    assert_eq!(db.stats().pooled_connections, 0);
    Ok(())
}

/// The same calls with nothing refused, so that the test above cannot pass
/// because every second call fails for another reason.
#[test]
fn a_purge_that_succeeds_keeps_the_connection() -> Result<(), Error> {
    let (db, base) = database(Fault::None)?;
    let (changed, next) = base.apply(|tx| tx.execute("UPDATE t SET v = 2", []))?;
    assert_eq!(changed, 1);
    assert_eq!((value(&base)?, value(&next)?), (1, 2));
    assert_eq!(db.stats().pooled_connections, 1);
    Ok(())
}
