//! The connection pool behind `Snapshot::apply` and `Snapshot::read`: a
//! reused connection must behave like a new one.

use std::sync::atomic::{AtomicUsize, Ordering};
use std::sync::{Arc, Mutex, MutexGuard, PoisonError};

use forklite::{Db, Error, Options, Snapshot};

fn db_with_pool(pool_size: usize) -> Result<(Db, Snapshot), Error> {
    let db = Db::new(Options { pool_size, ..Options::default() })?;
    let (_, base) = db.head().apply(|tx| {
        tx.execute_batch(
            "CREATE TABLE t(id INTEGER PRIMARY KEY, v INTEGER);
             INSERT INTO t VALUES (1, 10), (2, 20), (3, 30);",
        )
    })?;
    db.promote(&base);
    Ok((db, base))
}

/// `Stats::live_forks` counts the forks of the whole process, and the tests
/// of this file run in parallel. A test that opens a fork or counts forks
/// holds this lock while it does, so that none sees the fork of another.
static FORKS: Mutex<()> = Mutex::new(());

fn forks() -> MutexGuard<'static, ()> {
    FORKS.lock().unwrap_or_else(PoisonError::into_inner)
}

fn sum(snapshot: &Snapshot) -> Result<i64, Error> {
    snapshot.read(|c| c.query_row("SELECT sum(v) FROM t", [], |r| r.get(0)))
}

#[test]
fn one_connection_serves_many_snapshots() -> Result<(), Error> {
    let _forks = forks();
    let (db, base) = db_with_pool(1)?;
    assert_eq!(db.stats().pooled_connections, 1);

    // Siblings start from the same parent, so their file change counters
    // are equal. Only the forced cache reset tells them apart.
    let mut siblings = Vec::new();
    for n in 0..50i64 {
        let (_, child) =
            base.apply(|tx| tx.execute("UPDATE t SET v = v + ?1 WHERE id = 1", [n]))?;
        siblings.push(child);
    }
    for (n, child) in siblings.iter().enumerate() {
        assert_eq!(sum(child)?, 60 + n as i64);
        assert_eq!(sum(&base)?, 60);
    }
    assert_eq!(db.stats().pooled_connections, 1);
    assert_eq!(db.stats().live_forks, 0);
    Ok(())
}

#[test]
fn a_pool_of_zero_opens_a_connection_every_time() -> Result<(), Error> {
    let (db, base) = db_with_pool(0)?;
    let (_, child) = base.apply(|tx| tx.execute("UPDATE t SET v = 0", []))?;
    assert_eq!((sum(&base)?, sum(&child)?), (60, 0));
    assert_eq!(db.stats().pooled_connections, 0);
    Ok(())
}

#[test]
fn branches_with_different_schemas_do_not_share_a_parsed_schema() -> Result<(), Error> {
    let (_db, base) = db_with_pool(1)?;
    // Both branches bump the schema cookie by one, so the cookie alone
    // cannot tell them apart.
    let (_, left) = base.apply(|tx| {
        tx.execute_batch("CREATE TABLE left_only(a TEXT); INSERT INTO left_only VALUES ('L');")
    })?;
    let (_, right) = base.apply(|tx| {
        tx.execute_batch("CREATE TABLE right_only(b, c); INSERT INTO right_only VALUES (1, 2);")
    })?;
    for _ in 0..3 {
        let l: String = left.read(|c| c.query_row("SELECT a FROM left_only", [], |r| r.get(0)))?;
        assert_eq!(l, "L");
        assert!(left.read(|c| c.prepare("SELECT * FROM right_only").map(|_| ())).is_err());
        let r: i64 =
            right.read(|c| c.query_row("SELECT b + c FROM right_only", [], |r| r.get(0)))?;
        assert_eq!(r, 3);
        assert!(right.read(|c| c.prepare("SELECT * FROM left_only").map(|_| ())).is_err());
        assert!(base.read(|c| c.prepare("SELECT * FROM left_only").map(|_| ())).is_err());
    }
    // Children keep working on their own branch's schema.
    let (_, deeper) = left.apply(|tx| tx.execute("INSERT INTO left_only VALUES ('M')", []))?;
    let n: i64 =
        deeper.read(|c| c.query_row("SELECT count(*) FROM left_only", [], |r| r.get(0)))?;
    assert_eq!(n, 2);
    Ok(())
}

#[test]
fn schema_changed_inside_read_does_not_reach_the_next_user() -> Result<(), Error> {
    let (db, base) = db_with_pool(1)?;
    base.read(|c| c.execute_batch("CREATE TABLE scratch(x); DROP TABLE t;"))?;
    // The connection now holds a schema that matches no snapshot.
    assert_eq!(db.stats().pooled_connections, 0);
    assert_eq!(sum(&base)?, 60);
    assert!(base.read(|c| c.prepare("SELECT * FROM scratch").map(|_| ())).is_err());
    Ok(())
}

#[test]
fn connection_state_does_not_leak_between_uses() -> Result<(), Error> {
    let (db, base) = db_with_pool(1)?;

    // The row id of the last insert belongs to the previous user.
    base.apply(|tx| tx.execute("INSERT INTO t VALUES (99, 0)", []))?;
    assert_eq!(db.stats().pooled_connections, 1);
    assert_eq!(base.read(|c| Ok(c.last_insert_rowid()))?, 0);

    // Temporary tables live in the connection, so it is not reused.
    base.read(|c| {
        c.execute_batch("CREATE TEMP TABLE scratch(x); INSERT INTO scratch VALUES (1);")
    })?;
    assert_eq!(db.stats().pooled_connections, 0);
    assert!(base.read(|c| c.prepare("SELECT * FROM scratch").map(|_| ())).is_err());
    assert_eq!(db.stats().pooled_connections, 1);

    // Neither is a connection with another database attached.
    base.read(|c| c.execute_batch("ATTACH ':memory:' AS other"))?;
    assert_eq!(db.stats().pooled_connections, 0);

    // Nor one left inside a transaction.
    base.read(|c| c.execute_batch("BEGIN; UPDATE t SET v = -1;"))?;
    assert_eq!(db.stats().pooled_connections, 0);
    assert_eq!(sum(&base)?, 60);

    // A failed `apply` is rolled back, which leaves the connection clean:
    // it is reused, and nothing of the failed work shows up later.
    assert_eq!(db.stats().pooled_connections, 1);
    for _ in 0..3 {
        let failed = base.apply(|tx| {
            tx.execute_batch("UPDATE t SET v = -1; CREATE TABLE junk(x);")?;
            tx.execute("INSERT INTO t VALUES (1, 1)", [])
        });
        assert!(matches!(failed, Err(Error::Sqlite(_))));
        assert_eq!(db.stats().pooled_connections, 1);
        assert_eq!(sum(&base)?, 60);
        assert!(base.read(|c| c.prepare("SELECT * FROM junk").map(|_| ())).is_err());
    }
    assert_eq!(db.stats().pooled_connections, 1);
    Ok(())
}

#[test]
fn cached_statements_survive_reuse() -> Result<(), Error> {
    let (_db, base) = db_with_pool(1)?;
    let mut node = base;
    for n in 1..=200i64 {
        let (seen, next) = node.apply(|tx| {
            tx.prepare_cached("UPDATE t SET v = v + 1 WHERE id = ?1")?.execute([1 + n % 3])?;
            tx.prepare_cached("SELECT sum(v) FROM t")?.query_row([], |r| r.get::<_, i64>(0))
        })?;
        assert_eq!(seen, 60 + n);
        node = next;
    }
    Ok(())
}

#[test]
fn the_pool_never_grows_past_its_capacity() -> Result<(), Error> {
    let (db, base) = db_with_pool(3)?;
    std::thread::scope(|scope| {
        for worker in 0..8i64 {
            let base = base.clone();
            scope.spawn(move || {
                let mut node = base;
                for _ in 0..200 {
                    let (_, next) = node
                        .apply(|tx| tx.execute("UPDATE t SET v = v + ?1 WHERE id = 2", [worker]))
                        .unwrap();
                    node = next;
                }
                assert_eq!(sum(&node).unwrap(), 60 + 200 * worker);
            });
        }
    });
    assert!(db.stats().pooled_connections <= 3);
    assert_eq!(sum(&base)?, 60);
    Ok(())
}

#[test]
fn the_connect_hook_configures_every_connection_once() -> Result<(), Error> {
    let opened = Arc::new(AtomicUsize::new(0));
    let counter = opened.clone();
    let db = Db::new(Options {
        pool_size: 1,
        on_connect: Some(Arc::new(move |conn| {
            counter.fetch_add(1, Ordering::Relaxed);
            conn.execute_batch("PRAGMA foreign_keys=ON")
        })),
        ..Options::default()
    })?;
    let (_, base) = db.head().apply(|tx| {
        tx.execute_batch(
            "CREATE TABLE parent(id INTEGER PRIMARY KEY);
             CREATE TABLE child(id INTEGER PRIMARY KEY, parent REFERENCES parent(id));
             INSERT INTO parent VALUES (1);",
        )
    })?;
    let orphan = "INSERT INTO child VALUES (1, 999)";

    // Pooled connections enforce the constraint, however often reused.
    for _ in 0..20 {
        assert!(base.apply(|tx| tx.execute(orphan, [])).is_err());
        base.apply(|tx| tx.execute("INSERT INTO child VALUES (1, 1)", []))?;
    }
    assert_eq!(opened.load(Ordering::Relaxed), 1, "the pooled connection was reopened");

    // So does a dedicated fork, which opens its own connection.
    let _forks = forks();
    let fork = base.fork()?;
    assert!(fork.conn().execute(orphan, []).is_err());
    assert_eq!(opened.load(Ordering::Relaxed), 2);
    Ok(())
}

#[test]
fn a_failing_connect_hook_fails_the_fork() -> Result<(), Error> {
    let _forks = forks();
    let db = Db::new(Options {
        on_connect: Some(Arc::new(|conn| conn.execute_batch("PRAGMA no_such_syntax ("))),
        ..Options::default()
    })?;
    assert!(matches!(db.fork(), Err(Error::Sqlite(_))));
    assert!(matches!(db.head().read(|_| Ok(())), Err(Error::Sqlite(_))));
    assert_eq!(db.stats().live_forks, 0);
    Ok(())
}

/// The three counters of `Stats` that say what the pool did, as a tuple:
/// connections opened, calls served by an idle connection, connections
/// closed as unfit.
fn pool_counts(db: &Db) -> (u64, u64, u64) {
    let stats = db.stats();
    (stats.pool_opened, stats.pool_reused, stats.pool_discarded)
}

#[test]
fn the_pool_counts_what_it_opens_and_what_it_reuses() -> Result<(), Error> {
    let db = Db::new(Options { pool_size: 1, ..Options::default() })?;
    assert_eq!(pool_counts(&db), (0, 0, 0));
    let head = db.head();
    for _ in 0..6 {
        head.read(|c| c.query_row("SELECT 1", [], |r| r.get::<_, i64>(0)))?;
    }
    // One connection, opened by the first read and used by the other five.
    assert_eq!(pool_counts(&db), (1, 5, 0));

    // `apply` goes through the same pool, and a failed closure that was
    // rolled back leaves the connection fit for the next call.
    let (_, next) = head.apply(|tx| tx.execute_batch("CREATE TABLE t(v)"))?;
    assert!(next.apply(|tx| tx.execute_batch("SELECT * FROM no_such_table")).is_err());
    assert_eq!(pool_counts(&db), (1, 7, 0));

    // A fork has a connection of its own, which the pool does not count.
    let _forks = forks();
    drop(head.fork()?);
    assert_eq!(pool_counts(&db), (1, 7, 0));
    Ok(())
}

#[test]
fn a_connection_left_unfit_is_counted_as_discarded() -> Result<(), Error> {
    let (db, base) = db_with_pool(1)?;
    let before = pool_counts(&db);
    assert_eq!(before, (1, 0, 0));

    // A temporary table lives in the connection, so the connection is
    // closed after the call and the next call opens another.
    base.read(|c| c.execute_batch("CREATE TEMP TABLE scratch(x)"))?;
    assert_eq!(pool_counts(&db), (1, 1, 1));
    assert_eq!(sum(&base)?, 60);
    assert_eq!(pool_counts(&db), (2, 1, 1));

    // So is one whose `read` changed the schema, and one left in a
    // transaction.
    base.read(|c| c.execute_batch("CREATE TABLE scratch(x)"))?;
    assert_eq!(pool_counts(&db), (2, 2, 2));
    base.read(|c| c.execute_batch("BEGIN; UPDATE t SET v = -1;"))?;
    assert_eq!(pool_counts(&db), (3, 2, 3));
    assert_eq!(sum(&base)?, 60);
    assert_eq!(pool_counts(&db), (4, 2, 3));
    Ok(())
}

#[test]
fn a_pool_of_zero_reuses_nothing_and_discards_nothing() -> Result<(), Error> {
    let (db, base) = db_with_pool(0)?;
    for _ in 0..4 {
        assert_eq!(sum(&base)?, 60);
    }
    // The setup of `db_with_pool` made one call and this test four. Every
    // connection was closed after its call, which is what a pool without
    // room does, and none of them was unfit.
    assert_eq!(pool_counts(&db), (5, 0, 0));
    Ok(())
}

#[test]
fn a_full_pool_closes_a_fit_connection_without_counting_it() -> Result<(), Error> {
    let (db, base) = db_with_pool(1)?;
    // Two calls at once need two connections, and the pool keeps one.
    base.read(|_| sum(&base).map_err(|_| forklite::rusqlite::Error::InvalidQuery))?;
    let stats = db.stats();
    assert_eq!((stats.pool_opened, stats.pool_reused, stats.pool_discarded), (2, 1, 0));
    assert_eq!(stats.pooled_connections, 1);
    Ok(())
}

#[test]
fn every_pooled_call_is_counted_once() -> Result<(), Error> {
    let (db, base) = db_with_pool(3)?;
    let calls_before = {
        let (opened, reused, _) = pool_counts(&db);
        opened + reused
    };
    std::thread::scope(|scope| {
        for _ in 0..4 {
            let base = base.clone();
            scope.spawn(move || {
                for _ in 0..50 {
                    assert_eq!(sum(&base).unwrap(), 60);
                }
            });
        }
    });
    let (opened, reused, discarded) = pool_counts(&db);
    assert_eq!(opened + reused - calls_before, 200);
    assert_eq!(discarded, 0);
    Ok(())
}
