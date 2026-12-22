//! No connection can reach the file of another by its name.
//!
//! A connection opens its database through the forklite VFS under a name,
//! `forklite-<id>`, and SQL that runs on a connection can name a file too:
//! `ATTACH` opens it through the same VFS. If that worked, two connections
//! would write one file, each under the other's page cache. A name is taken
//! by the open that it was published for, so there is nothing to attach.
//!
//! This file asks that of SQL on connections that are open and at rest. It
//! fails when a name outlives its open, and it did not need the open to take
//! the name for that: the creator of a connection takes the name away right
//! after the open, which is enough once the open is over. What it cannot
//! reach is an `ATTACH` that comes during the open, from another thread. The
//! unit tests of `src/ffi/vfs.rs` are what hold the VFS to one open of a
//! name.

use forklite::rusqlite::Connection;
use forklite::{Db, Error, Options};

/// The ids are handed out in order from 1, one to a connection, so this is
/// every name this process has published and many it has not.
const NAMES: u64 = 2_000;

fn attach(conn: &Connection, name: &str) -> forklite::rusqlite::Result<()> {
    let attached = conn.execute("ATTACH DATABASE ?1 AS other", [name]);
    if attached.is_ok() {
        conn.execute_batch("DETACH DATABASE other")?;
    }
    attached.map(|_| ())
}

#[test]
fn no_published_name_can_be_attached() -> Result<(), Error> {
    let db = Db::new(Options::default())?;
    let (_, base) =
        db.head().apply(|tx| tx.execute_batch("CREATE TABLE t(v); INSERT INTO t VALUES (1);"))?;
    // Connections of every kind, open at once: pooled and idle, pooled and
    // in a transaction, and those of two forks.
    let (first, second) = (base.fork()?, base.fork()?);
    let tx = base.begin()?;
    let inside = tx.conn().expect("the transaction is open");
    for conn in [first.conn(), second.conn(), inside] {
        for id in 0..NAMES {
            let name = format!("forklite-{id}");
            assert!(attach(conn, &name).is_err(), "{name} was attached");
        }
    }
    base.read(|conn| {
        for id in 0..NAMES {
            assert!(attach(conn, &format!("forklite-{id}")).is_err(), "forklite-{id}");
        }
        Ok(())
    })?;

    // Nothing was disturbed, and a database of its own is still a
    // connection's to attach.
    first.conn().execute("UPDATE t SET v = 2", [])?;
    let seen: i64 = second.conn().query_row("SELECT v FROM t", [], |r| r.get(0))?;
    assert_eq!(seen, 1);
    assert!(attach(first.conn(), ":memory:").is_ok());
    assert!(attach(first.conn(), "").is_ok());
    Ok(())
}
