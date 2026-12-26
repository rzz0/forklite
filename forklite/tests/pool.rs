//! The connection pool behind `Snapshot::apply` and `Snapshot::read`: a
//! reused connection must behave like a new one.

use std::collections::BTreeMap;
use std::sync::atomic::{AtomicUsize, Ordering};
use std::sync::{Arc, Mutex, MutexGuard, PoisonError};
use std::time::Duration;

use forklite::rusqlite::Connection;
use forklite::rusqlite::limits::Limit;
use forklite::{ConnectHook, Db, Error, OpenTransaction, Options, Policy, Snapshot};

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
            conn.execute_batch("PRAGMA foreign_keys=OFF")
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

    // Pooled connections take the row, which they would refuse without the
    // hook, however often they are reused.
    for _ in 0..20 {
        base.apply(|tx| tx.execute(orphan, []))?;
        base.apply(|tx| tx.execute("INSERT INTO child VALUES (1, 1)", []))?;
    }
    assert_eq!(opened.load(Ordering::Relaxed), 1, "the pooled connection was reopened");

    // So does a dedicated fork, which opens its own connection.
    let _forks = forks();
    let fork = base.fork()?;
    fork.conn().execute(orphan, [])?;
    assert_eq!(opened.load(Ordering::Relaxed), 2);
    Ok(())
}

/// The bundled SQLite enforces foreign keys from the start, where most builds
/// do not, and the documentation says so. No hook asks for it here.
#[test]
fn foreign_keys_are_enforced_unless_a_fork_turns_them_off() -> Result<(), Error> {
    let _forks = forks();
    let enforced = |c: &Connection| {
        c.query_row("PRAGMA foreign_keys", [], |row| row.get::<_, i64>(0)).map(|on| on == 1)
    };
    let orphan = "INSERT INTO child VALUES (999)";
    for policy in [Policy::Trusted, Policy::ReadOnly, Policy::Dml, Policy::DmlDdl] {
        for pool_size in [0, 1] {
            let case = format!("{policy:?}, a pool of {pool_size}");
            let db = Db::new(Options { policy, pool_size, ..Options::default() })?;
            let fork = db.fork()?;
            fork.conn().execute_batch(
                "CREATE TABLE parent(id INTEGER PRIMARY KEY);
                 CREATE TABLE child(parent REFERENCES parent(id));",
            )?;
            let base = fork.snapshot()?;
            let held = |snapshot: &Snapshot| -> Result<(), Error> {
                assert!(snapshot.read(enforced)?, "{case}");
                let why = snapshot.apply(|tx| tx.execute(orphan, [])).err().unwrap().to_string();
                let refused = match policy {
                    Policy::ReadOnly => "not authorized",
                    _ => "FOREIGN KEY constraint failed",
                };
                assert!(why.contains(refused), "{case}: {why}");
                Ok(())
            };
            held(&base)?;
            assert!(enforced(fork.conn())?, "{case}");
            assert!(fork.conn().execute(orphan, []).is_err(), "{case}");

            fork.conn().execute_batch("PRAGMA foreign_keys = OFF")?;
            assert!(!enforced(fork.conn())?, "{case}");
            assert_eq!(fork.conn().execute(orphan, [])?, 1, "{case}");
            // The row stays, and the setting does not leave the fork.
            let loose = fork.snapshot()?;
            let broken = "SELECT count(*) FROM pragma_foreign_key_check";
            assert_eq!(loose.read(|c| c.query_row(broken, [], |r| r.get::<_, i64>(0)))?, 1);
            held(&loose)?;
            assert!(enforced(loose.fork()?.conn())?, "{case}");

            // Inside a transaction SQLite ignores the statement, where the
            // policy lets it through.
            let asked = base.apply(|tx| tx.execute_batch("PRAGMA foreign_keys = OFF"));
            assert_eq!(asked.is_ok(), policy == Policy::Trusted, "{case}");
            held(&base)?;
            let stats = db.stats();
            assert_eq!(stats.pool_reused > 0, pool_size > 0, "{case}");

            // A hook turns them off for every connection.
            let hook: ConnectHook = Arc::new(|c| c.execute_batch("PRAGMA foreign_keys = OFF"));
            let on_connect = Some(hook);
            let db = Db::new(Options { policy, pool_size, on_connect, ..Options::default() })?;
            assert!(!db.head().read(enforced)?, "{case}");
            assert!(!enforced(db.fork()?.conn())?, "{case}");
        }
    }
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

/// A database with an FTS5 table of `rows` rows that all have the word
/// `cat`. Its pages are small, so that the list of one word takes many.
fn db_with_fts5(opts: Options, rows: i64) -> Result<(Db, Snapshot), Error> {
    let db = Db::new(opts)?;
    let (_, base) = db.head().apply(|tx| {
        tx.execute_batch(
            "CREATE VIRTUAL TABLE ft USING fts5(title, body);
             INSERT INTO ft(ft, rank) VALUES ('pgsz', 64);",
        )?;
        tx.execute(
            "WITH RECURSIVE s(i) AS (SELECT 1 UNION ALL SELECT i + 1 FROM s WHERE i < ?1)
             INSERT INTO ft(rowid, title, body)
             SELECT i, 'cat', iif(i % 50 = 0, 'dog', '') FROM s",
            [rows],
        )
    })?;
    Ok((db, base))
}

fn pool_of(pool_size: usize) -> Options {
    Options { pool_size, ..Options::default() }
}

fn after(parent: &Snapshot, sql: &str) -> Result<Snapshot, Error> {
    Ok(parent.apply(|tx| tx.execute_batch(sql))?.1)
}

fn text(conn: &Connection, sql: &str) -> forklite::rusqlite::Result<String> {
    conn.query_row(sql, [], |row| row.get(0))
}

const CHECK: &str = "PRAGMA integrity_check";

/// Two rows that the weights of the columns put in one order or the other.
const TWO_ROWS: &str = "INSERT INTO ft VALUES ('cat', 'dog dog dog'), ('dog', 'cat cat cat cat');";

/// Two siblings of `base`, which has the table `ft` with [`TWO_ROWS`], each
/// with a weight of its own, are asked for the best row in turn. Each
/// changes the configuration of the table once, so FTS5 counts one change in
/// both and cannot tell one from the other.
fn siblings_rank_apart(base: &Snapshot) -> Result<(), Error> {
    let weigh =
        |how: &str| after(base, &format!("INSERT INTO ft(ft, rank) VALUES ('rank', '{how}');"));
    let (title, body) = (weigh("bm25(100.0, 1.0)")?, weigh("bm25(1.0, 100.0)")?);
    let best = "SELECT title FROM ft WHERE ft MATCH 'dog' ORDER BY rank LIMIT 1";
    for _ in 0..2 {
        assert_eq!(title.read(|c| text(c, best))?, "dog");
        assert_eq!(body.read(|c| text(c, best))?, "cat");
    }
    Ok(())
}

#[test]
fn siblings_rank_by_their_own_setting_of_fts5() -> Result<(), Error> {
    let (_db, base) = db_with_fts5(pool_of(1), 0)?;
    siblings_rank_apart(&after(&base, TWO_ROWS)?)
}

/// SQLite opens a table as its statement in the schema says. An image can
/// give a virtual table a root page, and write its type in capitals, and the
/// table works.
#[test]
fn an_image_whose_schema_lies_about_a_virtual_table_is_not_believed() -> Result<(), Error> {
    let _forks = forks();
    for lie in ["rootpage = 2", "type = 'TABLE'", "rootpage = 2, type = 'Table'"] {
        let (_db, base) = db_with_fts5(pool_of(0), 0)?;
        let fork = after(&base, TWO_ROWS)?.fork()?;
        fork.conn().execute_batch(&format!(
            "PRAGMA writable_schema = ON;
             UPDATE sqlite_schema SET {lie} WHERE name = 'ft';"
        ))?;
        let image = fork.snapshot()?.export_bytes();
        siblings_rank_apart(&Db::import_bytes(&image, pool_of(1))?.head())?;
    }
    Ok(())
}

/// A policy refuses to open a table of `dbstat`, and says what a statement
/// may read. Neither hides a virtual table from the library.
#[test]
fn a_policy_does_not_hide_a_virtual_table() -> Result<(), Error> {
    let _forks = forks();
    let fork = Db::new(pool_of(0))?.fork()?;
    fork.conn().execute_batch(&format!(
        "CREATE VIRTUAL TABLE pages USING dbstat;
         CREATE VIRTUAL TABLE ft USING fts5(title, body); {TWO_ROWS}"
    ))?;
    let image = fork.snapshot()?.export_bytes();
    for policy in [Policy::Trusted, Policy::Dml, Policy::DmlDdl] {
        let opts = Options { policy, ..pool_of(1) };
        siblings_rank_apart(&Db::import_bytes(&image, opts)?.head())?;
    }
    Ok(())
}

/// A limit set in `on_connect` holds for the library's own look at the
/// schema, which here meets a statement longer than the limit.
#[test]
fn a_limit_of_the_hook_does_not_hide_a_virtual_table() -> Result<(), Error> {
    let _forks = forks();
    let fork = Db::new(pool_of(0))?.fork()?;
    let long = "x".repeat(3000);
    fork.conn().execute_batch(&format!(
        "CREATE TABLE wide({long}); CREATE VIRTUAL TABLE ft USING fts5(title, body); {TWO_ROWS}"
    ))?;
    let image = fork.snapshot()?.export_bytes();
    let hook = Arc::new(|conn: &Connection| {
        // Has SQLite read the schema while it can.
        conn.query_row("SELECT count(*) FROM wide", [], |_| Ok(()))?;
        conn.set_limit(Limit::SQLITE_LIMIT_LENGTH, 2000).map(|_| ())
    });
    let opts = Options { on_connect: Some(hook), ..pool_of(1) };
    siblings_rank_apart(&Db::import_bytes(&image, opts)?.head())
}

/// Two changes of the configuration, as many as `secure-delete` and the first
/// delete under it make.
const TWO_SETTINGS: &str = "INSERT INTO ft(ft, rank) VALUES ('automerge', 4);
                            INSERT INTO ft(ft, rank) VALUES ('usermerge', 4);";

/// An index of FTS5 in which a delete was made with the configuration of a
/// sibling.
fn cut_beside_a_secure_sibling(base: &Snapshot) -> Result<Snapshot, Error> {
    let plain = after(base, TWO_SETTINGS)?;
    // The first such delete writes the version of the format, which is the
    // second change of the configuration here.
    let _secure = after(
        base,
        "INSERT INTO ft(ft, rank) VALUES ('secure-delete', 1);
         DELETE FROM ft WHERE rowid = 5;",
    )?;
    after(&plain, "DELETE FROM ft WHERE rowid >= 54;")
}

const LAST: &str = "SELECT group_concat(rowid) FROM \
                    (SELECT rowid FROM ft WHERE ft MATCH 'cat' ORDER BY rowid DESC LIMIT 3)";

#[test]
fn a_write_to_a_sibling_leaves_its_fts5_index_sound() -> Result<(), Error> {
    let _forks = forks();
    for pool_size in [0, 1, 16] {
        let (_db, base) = db_with_fts5(pool_of(pool_size), 100)?;
        let fork = cut_beside_a_secure_sibling(&base)?.fork()?;
        assert_eq!(text(fork.conn(), LAST)?, "53,52,51", "pool of {pool_size}");
        assert_eq!(text(fork.conn(), CHECK)?, "ok", "pool of {pool_size}");
    }
    Ok(())
}

/// The other way round: the index is sound, and read as if no delete in it had
/// been made under `secure-delete`. No check of the index tells.
#[test]
fn a_search_of_a_secure_sibling_finds_its_own_rows() -> Result<(), Error> {
    let (_db, base) = db_with_fts5(pool_of(1), 100)?;
    let secure = after(
        &base,
        "INSERT INTO ft(ft, rank) VALUES ('secure-delete', 1);
         DELETE FROM ft WHERE rowid >= 54;",
    )?;
    let _plain = after(&base, TWO_SETTINGS)?;
    assert_eq!(secure.read(|c| text(c, LAST))?, "53,52,51");
    Ok(())
}

/// `secure-delete` takes a deleted word out of the index. A connection that
/// goes by the settings of a sibling marks the row as deleted and leaves the
/// word, and no answer tells.
#[test]
fn a_delete_on_a_secure_sibling_leaves_no_word_in_its_index() -> Result<(), Error> {
    let _forks = forks();
    let (_db, base) = db_with_fts5(pool_of(1), 100)?;
    let base = after(&base, "INSERT INTO ft VALUES ('zebra', '');")?;
    let secure = after(
        &base,
        "INSERT INTO ft(ft, rank) VALUES ('secure-delete', 1);
         DELETE FROM ft WHERE rowid = 5;",
    )?;
    let _plain = after(&base, TWO_SETTINGS)?;
    let gone = after(&secure, "DELETE FROM ft WHERE title = 'zebra';")?;
    let blocks = "SELECT count(*) || '' FROM ft_data
                  WHERE instr(block, CAST('zebra' AS BLOB)) > 0";
    assert_eq!(text(secure.fork()?.conn(), blocks)?, "1");
    assert_eq!(text(gone.fork()?.conn(), blocks)?, "0");
    Ok(())
}

/// What the changelog tells a user of 0.1.0 and 0.1.1 to do. The mode that
/// goes by the schema cookie alone does what those versions did. The published
/// crate has no such mode, so there this test is left out.
#[cfg(feature = "internal-test-variants")]
#[test]
fn a_rebuild_repairs_the_index_that_0_1_1_damaged() -> Result<(), Error> {
    use forklite::{Experiment, SchemaIdentity};

    let _forks = forks();
    let old = Experiment { schema_identity: SchemaIdentity::CookieOnly, ..Experiment::default() };
    let (_db, base) = db_with_fts5(Options { experiment: old, ..pool_of(1) }, 100)?;
    let fork = cut_beside_a_secure_sibling(&base)?.fork()?;
    let content = "SELECT group_concat(rowid || title || body) FROM ft";
    let before = text(fork.conn(), content)?;
    assert_eq!(text(fork.conn(), LAST)?, "0,53,52");
    assert_ne!(text(fork.conn(), CHECK)?, "ok");
    fork.conn().execute_batch("INSERT INTO ft(ft) VALUES ('rebuild');")?;
    assert_eq!(text(fork.conn(), LAST)?, "53,52,51");
    assert_eq!(text(fork.conn(), CHECK)?, "ok");
    assert_eq!(text(fork.conn(), content)?, before);

    // A table that keeps no content has nothing to rebuild from.
    fork.conn().execute_batch("CREATE VIRTUAL TABLE bare USING fts5(a, content = '');")?;
    assert!(fork.conn().execute_batch("INSERT INTO bare(bare) VALUES ('rebuild');").is_err());
    Ok(())
}

#[test]
fn the_integrity_check_of_a_sibling_reads_its_own_fts5_index() -> Result<(), Error> {
    let _forks = forks();
    let (_db, base) = db_with_fts5(pool_of(1), 3)?;
    // No setting changes here. FTS5 keeps the list of the segments of its
    // index, and its integrity check does not ask whether the file moved.
    let one = after(&base, "INSERT INTO ft(ft) VALUES ('optimize');")?;
    let two = after(&base, "INSERT INTO ft VALUES ('bird', '');")?;
    for _ in 0..2 {
        assert_eq!(one.read(|c| text(c, CHECK))?, "ok");
        assert_eq!(two.read(|c| text(c, CHECK))?, "ok");
    }
    // Nor after a `read` that wrote and looked at what it wrote, which is
    // thrown away.
    base.read(|c| {
        c.execute_batch("INSERT INTO ft VALUES ('bird', '');")?;
        text(c, "SELECT title FROM ft WHERE ft MATCH 'bird'")
    })?;
    assert_eq!(base.read(|c| text(c, CHECK))?, "ok");

    // The same between two snapshots of one fork. In the exclusive locking
    // mode the change counter of the file moves once and then stays.
    let fork = base.fork()?;
    fork.conn()
        .execute_batch("PRAGMA locking_mode = EXCLUSIVE; INSERT INTO ft VALUES ('ant', '');")?;
    let first = fork.snapshot()?;
    fork.conn().execute_batch("INSERT INTO ft(ft) VALUES ('optimize');")?;
    let second = fork.snapshot()?;
    for snapshot in [&first, &second, &first] {
        assert_eq!(snapshot.read(|c| text(c, CHECK))?, "ok");
    }
    Ok(())
}

/// Whether the schema has a virtual table is asked once and remembered. The
/// answer must not outlive the schema it is about.
#[test]
fn a_virtual_table_made_or_dropped_later_is_noticed() -> Result<(), Error> {
    let _forks = forks();
    const MAKE: &str = "CREATE VIRTUAL TABLE ft USING fts5(title, body);";
    let db = Db::new(pool_of(1))?;
    let plain = after(&db.head(), "CREATE TABLE t(v);")?;
    let asked = after(&plain, "INSERT INTO t VALUES (1);")?;
    siblings_rank_apart(&after(&asked, &format!("{MAKE} {TWO_ROWS}"))?)?;

    let fork = plain.fork()?;
    let snapshot_after = |sql: &str| -> Result<Snapshot, Error> {
        fork.conn().execute_batch(sql)?;
        fork.snapshot()
    };
    snapshot_after("INSERT INTO t VALUES (1);")?;
    snapshot_after(&format!("{MAKE} {TWO_ROWS}"))?;
    let one = snapshot_after("INSERT INTO ft VALUES ('ant', '');")?;
    let two = snapshot_after("INSERT INTO ft(ft) VALUES ('optimize');")?;
    for snapshot in [&one, &two, &one] {
        assert_eq!(snapshot.read(|c| text(c, CHECK))?, "ok");
    }

    // With the last one gone, one connection serves all that follow.
    let bare = snapshot_after("DROP TABLE ft;")?;
    let more = snapshot_after("INSERT INTO t VALUES (2);")?;
    let (opened, ..) = pool_counts(&db);
    for snapshot in [&bare, &more, &bare] {
        snapshot.read(|c| text(c, CHECK))?;
    }
    assert_eq!(pool_counts(&db).0, opened + 1);
    Ok(())
}

/// Forks share the last schema that one of them found to have no virtual
/// table. A schema that has one must not be taken for it by the next fork.
#[test]
fn a_second_fork_of_one_version_knows_of_the_virtual_table() -> Result<(), Error> {
    let _forks = forks();
    let (_db, base) = db_with_fts5(pool_of(1), 3)?;
    base.fork()?.snapshot()?;
    let fork = base.fork()?;
    fork.conn().execute_batch("INSERT INTO ft(ft) VALUES ('optimize');")?;
    let one = fork.snapshot()?;
    fork.conn().execute_batch("INSERT INTO ft VALUES ('bird', '');")?;
    let two = fork.snapshot()?;
    for snapshot in [&one, &two, &one] {
        assert_eq!(snapshot.read(|c| text(c, CHECK))?, "ok");
    }
    Ok(())
}

#[test]
fn with_a_virtual_table_a_connection_follows_one_line_of_versions() -> Result<(), Error> {
    let (db, base) = db_with_fts5(pool_of(16), 3)?;
    assert_eq!(pool_counts(&db), (1, 0, 0));
    // Down the line it made, on a transaction handed out too, and again and
    // again on one version: no other connection is opened.
    let mut last = base.clone();
    for _ in 0..5 {
        last = after(&last, "INSERT INTO ft VALUES ('ant', '');")?;
        let mut tx = last.begin()?;
        tx.conn().unwrap().execute_batch("DELETE FROM ft WHERE title = 'ant';")?;
        last = tx.commit()?;
        assert!(last.apply(|tx| tx.execute_batch("DELETE FROM ft; SELECT * FROM none")).is_err());
        assert_eq!(last.read(|c| text(c, CHECK))?, "ok");
    }
    assert_eq!(pool_counts(&db), (1, 20, 0));
    // A version it left behind needs another, and keeps it.
    for _ in 0..3 {
        assert_eq!(base.read(|c| text(c, CHECK))?, "ok");
    }
    assert_eq!(pool_counts(&db), (2, 22, 0));
    // A `read` that wrote costs its connection.
    base.read(|c| c.execute_batch("INSERT INTO ft VALUES ('ant', '');"))?;
    assert_eq!(pool_counts(&db), (2, 23, 1));
    // Once the last virtual table is gone, one connection serves them all.
    let plain = after(&last, "DROP TABLE ft; CREATE TABLE t(v);")?;
    let children: Vec<Snapshot> = (0..4)
        .map(|n| after(&plain, &format!("INSERT INTO t VALUES ({n});")))
        .collect::<Result<_, _>>()?;
    for child in &children {
        assert_eq!(child.read(|c| text(c, "SELECT count(*) || '' FROM t"))?, "1");
    }
    assert_eq!(pool_counts(&db), (2, 32, 1));
    Ok(())
}

/// What a step of the walk below runs, `?` being a number under 100. The
/// first half changes what a module keeps in memory, the second the rows.
const STEPS: [&str; 18] = [
    "INSERT INTO ft(ft, rank) VALUES ('rank', 'bm25(100.0, 1.0)');",
    "INSERT INTO ft(ft, rank) VALUES ('rank', 'bm25(1.0, 100.0)');",
    "INSERT INTO ft(ft, rank) VALUES ('secure-delete', 1);",
    "INSERT INTO ft(ft, rank) VALUES ('secure-delete', 1); DELETE FROM ft WHERE rowid = ?;",
    "INSERT INTO ft(ft, rank) VALUES ('usermerge', 4);",
    "INSERT INTO ft(ft, rank) VALUES ('crisismerge', 3);",
    "INSERT INTO ft(ft, rank) VALUES ('pgsz', 40 + ?);",
    "INSERT INTO ft(ft) VALUES ('optimize');",
    "INSERT INTO f4(f4) VALUES ('automerge=2');",
    "DELETE FROM ft WHERE rowid >= ?;",
    "DELETE FROM ft WHERE rowid % 9 = ? % 9;",
    "UPDATE ft SET body = 'dog cow' WHERE rowid % 7 = ? % 7;",
    "INSERT INTO ft(title, body) SELECT 'dog', 'cat ' || id FROM rt WHERE id > ?;",
    "INSERT INTO ft(title, body) SELECT 'cat cat', 'dog' FROM rt LIMIT ?;",
    "INSERT INTO f4 SELECT 'cat ' || id FROM rt WHERE id < ?;",
    "DELETE FROM f4 WHERE docid % 5 = ? % 5;",
    "INSERT OR REPLACE INTO rt SELECT id + ?, low + ?, high + 100 FROM rt WHERE id < 40;",
    "DELETE FROM rt WHERE id % 11 = ? % 11;",
];

/// What every snapshot of the walk is asked, each an answer of one text.
const QUESTIONS: [&str; 5] = [
    CHECK,
    "SELECT ifnull(group_concat(rowid || ':' || round(rank, 4)), '') FROM \
     (SELECT rowid, rank FROM ft WHERE ft MATCH 'dog' ORDER BY rank LIMIT 4)",
    "SELECT ifnull(group_concat(rowid), '') FROM \
     (SELECT rowid FROM ft WHERE ft MATCH 'cat' ORDER BY rowid DESC)",
    "SELECT ifnull(group_concat(docid), '') FROM f4 WHERE f4 MATCH 'cat'",
    "SELECT count(*) || ifnull(sum(id), '') FROM rt WHERE low < 60 AND high > 30",
];

/// A tree of siblings whose modules are configured and written to at random,
/// built twice: through a small pool, and with a connection for each call.
/// What a pooled call answers, and what a snapshot made by one holds on a
/// connection of its own, is what the second tree says.
#[test]
fn siblings_with_virtual_tables_answer_as_on_connections_of_their_own() -> Result<(), Error> {
    let _forks = forks();
    let answer = |c: &Connection, sql: &str| text(c, sql).unwrap_or_else(|why| why.to_string());
    let mut wrong: BTreeMap<&str, (u32, String)> = BTreeMap::new();
    for seed in 1..=13_u64 {
        // The generator of Lehmer, with the modulus 2^31 - 1.
        let mut state = seed * 48_271;
        let mut below = |n: usize| {
            state = state * 48_271 % 0x7fff_ffff;
            usize::try_from(state).unwrap() % n
        };
        let make = |pool_size| {
            let (_, base) = db_with_fts5(pool_of(pool_size), 100)?;
            after(
                &base,
                "CREATE VIRTUAL TABLE f4 USING fts4(a);
                 CREATE VIRTUAL TABLE rt USING rtree(id, low, high);
                 WITH RECURSIVE s(i) AS (SELECT 1 UNION ALL SELECT i + 1 FROM s WHERE i < 80)
                 INSERT INTO rt SELECT i, i, i + 5 FROM s;",
            )
        };
        let mut tree = vec![(make(1 + below(3))?, make(0)?)];
        for step in 0..30 {
            let mut sql = String::new();
            for _ in 0..=below(3) {
                sql += &STEPS[below(STEPS.len())].replace('?', &below(100).to_string());
            }
            let (pooled, alone) = &tree[below(tree.len())];
            let mut hold = |what, got: String, want: &str| {
                if got != want {
                    let how = format!("seed {seed}, step {step}, `{sql}`: {got}, not {want}");
                    wrong.entry(what).or_insert((0, how)).0 += 1;
                }
            };
            match below(6) {
                0 => {
                    let failing = format!("{sql} SELECT * FROM none;");
                    assert!(after(pooled, &failing).is_err());
                }
                1 => pooled.read(|c| c.execute_batch(&sql))?,
                _ => {
                    let made = (after(pooled, &sql)?, after(alone, &sql)?);
                    let fork = made.0.fork()?;
                    let kept = QUESTIONS.map(|question| answer(fork.conn(), question));
                    let want =
                        made.1.read(|c| Ok(QUESTIONS.map(|question| answer(c, question))))?;
                    for (kept, want) in kept.into_iter().zip(&want) {
                        hold("kept", kept, want);
                    }
                    tree.push(made);
                }
            }
            for _ in 0..3 {
                let (pooled, alone) = &tree[below(tree.len())];
                let question = QUESTIONS[below(QUESTIONS.len())];
                let want = alone.read(|c| Ok(answer(c, question)))?;
                let got = pooled.read(|c| Ok(answer(c, question)))?;
                hold(if question == CHECK { "checked" } else { "read" }, got, &want);
            }
        }
    }
    assert!(wrong.is_empty(), "{wrong:#?}");
    Ok(())
}

/// The value of the row `id`, read on the connection of a transaction that
/// is open.
fn seen_inside(tx: &OpenTransaction, id: i64) -> i64 {
    let conn = tx.conn().expect("the transaction is open");
    conn.query_row("SELECT v FROM t WHERE id = ?1", [id], |r| r.get(0)).unwrap()
}

#[test]
fn a_transaction_that_is_handed_out_commits_to_a_new_snapshot() -> Result<(), Error> {
    let (db, base) = db_with_pool(1)?;
    let mut tx = base.begin()?;
    let conn = tx.conn().expect("a transaction that was just begun is open");
    assert!(!conn.is_autocommit());
    conn.execute("UPDATE t SET v = v + 5 WHERE id = 1", [])?;
    assert_eq!(seen_inside(&tx, 1), 15);
    // Nobody else sees it before the commit, and the pool has given its
    // one connection away.
    assert_eq!(db.stats().pooled_connections, 0);
    assert_eq!(sum(&base)?, 60);

    let next = tx.commit()?;
    assert_eq!(sum(&next)?, 65);
    assert_eq!(sum(&base)?, 60);
    assert!(!next.ptr_eq(&base));

    // It has ended: no connection, and nothing more to commit.
    assert!(tx.conn().is_none());
    let Err(again) = tx.commit() else { panic!("a transaction was committed twice") };
    assert!(again.to_string().contains("the transaction has ended"), "{again}");
    tx.rollback();
    drop(tx);
    assert_eq!(sum(&next)?, 65);
    Ok(())
}

#[test]
fn a_transaction_that_is_abandoned_keeps_nothing_and_returns_its_connection() -> Result<(), Error> {
    let (db, base) = db_with_pool(1)?;
    assert_eq!(pool_counts(&db), (1, 0, 0));
    for n in 0..10 {
        let mut tx = base.begin()?;
        tx.conn().expect("open").execute("UPDATE t SET v = -1", [])?;
        assert_eq!(seen_inside(&tx, 2), -1);
        if n % 2 == 0 {
            drop(tx);
        } else {
            tx.rollback();
            assert!(tx.conn().is_none());
        }
        // The connection is back, and it was rolled back, not closed.
        assert_eq!(db.stats().pooled_connections, 1);
    }
    assert_eq!(pool_counts(&db), (1, 10, 0));
    assert_eq!(sum(&base)?, 60);
    assert_eq!(pool_counts(&db), (1, 11, 0));
    Ok(())
}

#[test]
fn a_transaction_begins_on_a_connection_that_tells_nothing_of_its_last_user() -> Result<(), Error> {
    let (db, base) = db_with_pool(1)?;
    base.apply(|tx| tx.execute("INSERT INTO t VALUES (99, 0)", []))?;
    let tx = base.begin()?;
    let conn = tx.conn().expect("open");
    assert_eq!(conn.last_insert_rowid(), 0);
    assert_eq!(seen_inside(&tx, 1), 10);
    // It is the connection that made the insert.
    assert_eq!(pool_counts(&db), (1, 2, 0));
    Ok(())
}

#[test]
fn a_transaction_that_leaves_its_connection_unfit_costs_a_connection() -> Result<(), Error> {
    let (db, base) = db_with_pool(1)?;

    // A temporary table lives in the connection, which is closed after the
    // commit that kept the table.
    let mut tx = base.begin()?;
    tx.conn().expect("open").execute_batch(
        "CREATE TEMP TABLE scratch(x); INSERT INTO scratch VALUES (1); UPDATE t SET v = v + 1;",
    )?;
    let next = tx.commit()?;
    assert_eq!(pool_counts(&db), (1, 1, 1));
    assert_eq!(sum(&next)?, 63);
    assert_eq!(pool_counts(&db), (2, 1, 1));
    assert!(next.read(|c| c.prepare("SELECT * FROM scratch").map(|_| ())).is_err());

    // A transaction that is abandoned takes its temporary table with it,
    // because the rollback undoes that too, and the connection is kept.
    let tx = base.begin()?;
    tx.conn().expect("open").execute_batch("CREATE TEMP TABLE scratch(x)")?;
    drop(tx);
    assert_eq!(pool_counts(&db), (2, 3, 1));
    assert!(base.read(|c| c.prepare("SELECT * FROM scratch").map(|_| ())).is_err());
    assert_eq!(pool_counts(&db), (2, 4, 1));

    // One made after the caller ended the transaction itself stays, and
    // the connection goes.
    let tx = base.begin()?;
    tx.conn().expect("open").execute_batch("ROLLBACK; CREATE TEMP TABLE scratch(x);")?;
    drop(tx);
    assert_eq!(pool_counts(&db), (2, 5, 2));
    assert_eq!(sum(&base)?, 60);
    assert_eq!(pool_counts(&db), (3, 5, 2));
    Ok(())
}

#[test]
fn a_transaction_the_caller_ended_itself_commits_nothing() -> Result<(), Error> {
    let (db, base) = db_with_pool(1)?;
    let mut tx = base.begin()?;
    tx.conn().expect("open").execute_batch("UPDATE t SET v = 0; COMMIT; UPDATE t SET v = 1;")?;
    assert!(matches!(tx.commit(), Err(Error::Sqlite(_))));
    assert!(tx.conn().is_none());
    assert_eq!(sum(&base)?, 60);
    // Nothing the caller did made the connection unfit: the transaction
    // and the read after it both used the one connection there is.
    assert_eq!(pool_counts(&db), (1, 2, 0));
    Ok(())
}

#[test]
fn a_commit_that_sqlite_refuses_keeps_nothing_and_the_connection() -> Result<(), Error> {
    let db = Db::new(Options {
        pool_size: 1,
        on_connect: Some(Arc::new(|conn| conn.execute_batch("PRAGMA foreign_keys=ON"))),
        ..Options::default()
    })?;
    let (_, base) = db.head().apply(|tx| {
        tx.execute_batch(
            "CREATE TABLE parent(id INTEGER PRIMARY KEY);
             CREATE TABLE child(id INTEGER PRIMARY KEY,
                 p REFERENCES parent(id) DEFERRABLE INITIALLY DEFERRED);
             INSERT INTO parent VALUES (1);",
        )
    })?;
    let children = |s: &Snapshot| {
        s.read(|c| c.query_row("SELECT count(*) FROM child", [], |r| r.get::<_, i64>(0)))
    };

    // The constraint is checked at the commit, which fails and leaves the
    // transaction open in SQLite.
    let mut tx = base.begin()?;
    tx.conn().expect("open").execute("INSERT INTO child VALUES (1, 999)", [])?;
    let Err(refused) = tx.commit() else { panic!("a row without its parent was committed") };
    assert!(refused.to_string().contains("FOREIGN KEY"), "{refused}");
    assert!(tx.conn().is_none());
    assert_eq!(children(&base)?, 0);
    // The transaction was rolled back, so the connection was kept.
    assert_eq!(pool_counts(&db), (1, 2, 0));

    // The same connection commits the next transaction.
    let mut tx = base.begin()?;
    tx.conn().expect("open").execute("INSERT INTO child VALUES (1, 1)", [])?;
    let next = tx.commit()?;
    assert_eq!(children(&next)?, 1);
    assert_eq!(children(&base)?, 0);
    Ok(())
}

#[test]
fn a_schema_changed_in_a_transaction_reaches_only_its_own_branch() -> Result<(), Error> {
    let (db, base) = db_with_pool(2)?;
    let mut tx = base.begin()?;
    tx.conn().expect("open").execute_batch(
        "CREATE TABLE added(a); INSERT INTO added VALUES (7); ALTER TABLE t ADD COLUMN w;",
    )?;
    let altered = tx.commit()?;
    for _ in 0..3 {
        let a: i64 = altered.read(|c| c.query_row("SELECT a FROM added", [], |r| r.get(0)))?;
        assert_eq!(a, 7);
        assert!(base.read(|c| c.prepare("SELECT * FROM added").map(|_| ())).is_err());
        assert!(base.read(|c| c.prepare("SELECT w FROM t").map(|_| ())).is_err());
        assert_eq!(sum(&base)?, 60);
    }

    // The same change, abandoned: the connection has parsed a schema that
    // no snapshot has, and must not serve the base with it.
    let tx = base.begin()?;
    tx.conn().expect("open").execute_batch("CREATE TABLE never(a)")?;
    drop(tx);
    for _ in 0..3 {
        assert!(base.read(|c| c.prepare("SELECT * FROM never").map(|_| ())).is_err());
        assert!(altered.read(|c| c.prepare("SELECT * FROM never").map(|_| ())).is_err());
    }
    assert!(db.stats().pooled_connections <= 2);
    Ok(())
}

#[test]
fn transactions_open_at_once_do_not_see_each_other() -> Result<(), Error> {
    let (db, base) = db_with_pool(2)?;
    let mut first = base.begin()?;
    let mut second = base.begin()?;
    first.conn().expect("open").execute("UPDATE t SET v = 100 WHERE id = 1", [])?;
    second.conn().expect("open").execute("UPDATE t SET v = 200 WHERE id = 1", [])?;
    assert_eq!(seen_inside(&first, 1), 100);
    assert_eq!(seen_inside(&second, 1), 200);
    let (a, b) = (first.commit()?, second.commit()?);
    assert_eq!((sum(&a)?, sum(&b)?, sum(&base)?), (150, 250, 60));
    assert_eq!(db.stats().pooled_connections, 2);

    // A transaction outlives the snapshot it began on and the database.
    let mut tx = a.begin()?;
    drop((db, base, a, b));
    tx.conn().expect("open").execute("UPDATE t SET v = v + 1 WHERE id = 1", [])?;
    assert_eq!(sum(&tx.commit()?)?, 151);
    Ok(())
}

/// A table with an index a second 1 breaks, and a trigger that rolls back.
const ONES: &str = "CREATE TABLE ones(a UNIQUE); INSERT INTO ones VALUES (1);
     CREATE TRIGGER no BEFORE INSERT ON ones WHEN new.a = -1
     BEGIN SELECT raise(ROLLBACK, 'no'); END;
     CREATE TABLE plain(a);";
/// One byte more than SQLite takes in a value, and more than a policy lets it.
const TOO_LONG: &str = "INSERT INTO plain VALUES (zeroblob(1000000001))";
const CONFLICT: &str = "INSERT OR ROLLBACK INTO ones VALUES (1)";
const TRIGGER: &str = "INSERT INTO ones VALUES (-1)";
/// Finds no row, for far longer than the deadline a test gives it.
const ENDLESS: &str = "INSERT INTO ones WITH RECURSIVE c(x) AS
     (SELECT 100 UNION ALL SELECT x + 1 FROM c LIMIT 1000000000) SELECT x FROM c WHERE x < 0";
/// More than the quota a test gives it.
const LARGE: &str = "INSERT INTO ones VALUES (zeroblob(1000000))";
const THREE: &str = "INSERT INTO ones VALUES (3)";

fn soon() -> Options {
    Options { deadline: Some(Duration::from_millis(100)), ..Options::default() }
}

/// The snapshot of `sql`, in a database with `opts`.
fn snapshot_with(sql: &str, opts: Options) -> (Db, Snapshot) {
    let db = Db::new(opts).unwrap();
    let fork = db.fork().unwrap();
    fork.conn().execute_batch(sql).unwrap();
    let made = fork.into_snapshot().unwrap();
    (db, made)
}

fn ones(snapshot: &Snapshot) -> String {
    let all = "SELECT group_concat(a) FROM (SELECT a FROM ones ORDER BY a)";
    snapshot.read(|c| c.query_row(all, [], |r| r.get(0))).unwrap()
}

/// A write, a statement that fails and takes the transaction with it, and
/// then `after`, each of whose statements may fail too.
fn goes_on(conn: &Connection, fails: &str, after: &[&str]) {
    conn.execute_batch("INSERT INTO ones VALUES (2)").unwrap();
    assert!(conn.execute_batch(fails).is_err());
    assert!(conn.is_autocommit(), "`{fails}` left the transaction open");
    for sql in after {
        conn.execute_batch(sql).ok();
    }
}

/// Makes the call by `apply` and by `begin`, and holds both to an error that
/// has `says` in it.
fn keeps_nothing(base: &Snapshot, fails: &str, after: &[&str], says: &str) {
    let what = format!("`{fails}`, then {after:?}");
    let applied = base.apply(|tx| {
        goes_on(tx, fails, after);
        Ok(())
    });
    let mut open = base.begin().unwrap();
    goes_on(open.conn().unwrap(), fails, after);
    for made in [applied.map(|((), made)| made), open.commit()] {
        match made {
            Ok(made) => panic!("{what}: committed {}", ones(&made)),
            Err(e) => assert!(e.to_string().contains(says), "{what}: {e}"),
        }
    }
}

const ROLLED_BACK: &str = "the transaction was rolled back during the call";
const NONE_OPEN: &str = "no transaction is active";

#[test]
fn a_call_whose_transaction_sqlite_rolled_back_keeps_nothing() {
    let _forks = forks();
    let policy = || Options { policy: Policy::Dml, ..Options::default() };
    for (fails, opts) in [
        (CONFLICT, Options::default()),
        (CONFLICT, policy()),
        (TRIGGER, Options::default()),
        (TRIGGER, policy()),
        (TOO_LONG, Options::default()),
        (TOO_LONG, policy()),
        (ENDLESS, soon()),
    ] {
        let trusted = opts.policy == Policy::Trusted;
        let (_db, base) = snapshot_with(ONES, opts);
        keeps_nothing(&base, fails, &[THREE], NONE_OPEN);
        keeps_nothing(&base, fails, &["SAVEPOINT s", THREE], ROLLED_BACK);
        let twice = ["SAVEPOINT s", "RELEASE s", "SAVEPOINT s", THREE];
        keeps_nothing(&base, fails, &twice, ROLLED_BACK);
        if trusted {
            keeps_nothing(&base, fails, &["BEGIN", THREE], ROLLED_BACK);
        }
    }
    // The closure's own is no different.
    let (_db, base) = snapshot_with(ONES, Options::default());
    let made = base.apply(|tx| {
        tx.execute_batch("INSERT INTO ones VALUES (2); ROLLBACK; BEGIN")?;
        tx.execute_batch(THREE)
    });
    assert!(made.is_err_and(|e| e.to_string().contains(ROLLED_BACK)));
}

/// The library does not look for a rollback there, because it need not.
#[test]
fn under_a_quota_no_savepoint_hides_a_rollback() {
    let _forks = forks();
    for policy in [Policy::Trusted, Policy::Dml] {
        for fails in [CONFLICT, TRIGGER, TOO_LONG, ENDLESS, LARGE] {
            let quota = Options { quota_pages: Some(40), cache_pages: 5, policy, ..soon() };
            let (_db, base) = snapshot_with(ONES, quota);
            let refused = base.apply(|tx| tx.execute_batch("SAVEPOINT s"));
            assert!(refused.is_err_and(|e| e.to_string().contains("not authorized")));
            keeps_nothing(&base, fails, &["SAVEPOINT s", THREE], NONE_OPEN);
        }
    }
}

/// None of these takes back a write, and SQLite lets a write lock go in most.
#[test]
fn a_transaction_the_caller_committed_or_kept_is_no_rollback() {
    let _forks = forks();
    let with_a_key =
        format!("{ONES} CREATE TABLE child(p REFERENCES ones(a) DEFERRABLE INITIALLY DEFERRED);");
    let two = "INSERT INTO ones VALUES (2)";
    for script in [
        &[two, "COMMIT", "BEGIN"][..],
        &["COMMIT", "BEGIN", two],
        // What fails or is rolled back after the caller's commit is its own.
        &[two, "COMMIT", "INSERT INTO ones VALUES (1)", "BEGIN"],
        &[two, "COMMIT", CONFLICT, "SAVEPOINT s"],
        &[two, "COMMIT", "BEGIN IMMEDIATE", "ROLLBACK", "BEGIN"],
        &[two, "COMMIT", "BEGIN", THREE, "ROLLBACK", "BEGIN"],
        // A commit of nothing, with a lock and without.
        &["DELETE FROM ones WHERE a = 7", "COMMIT", "BEGIN", two],
        &["ROLLBACK", "BEGIN", two],
        &["SELECT * FROM ones", "ROLLBACK", "PRAGMA journal_mode=OFF", "BEGIN", two],
        // The savepoint that began a transaction, and one inside another.
        &["COMMIT", "SAVEPOINT s", two, "RELEASE s", "BEGIN"],
        &[two, "SAVEPOINT s", THREE, "ROLLBACK TO s"],
        // SQLite runs a `VACUUM` in a transaction of its own.
        &["COMMIT", "VACUUM", "BEGIN", two],
        &[two, "COMMIT", "VACUUM", "SAVEPOINT s"],
        &[two, "VACUUM"],
        // A statement that fails alone, and a `COMMIT` a key refuses.
        &[two, "INSERT INTO ones VALUES (1)", "SAVEPOINT s"],
        &["INSERT INTO child VALUES (9)", "COMMIT", "DELETE FROM child", two],
        // What is temporary or attached is not of the snapshot.
        &["CREATE TEMP TABLE x(a UNIQUE)", "INSERT INTO x VALUES (1)", two],
        &["COMMIT", "CREATE TEMP TABLE x(a)", "BEGIN", "DELETE FROM x", "ROLLBACK", "BEGIN", two],
        &[
            "COMMIT",
            "ATTACH ':memory:' AS other",
            "CREATE TABLE other.o(a UNIQUE)",
            "BEGIN",
            "INSERT INTO o VALUES (1)",
            "INSERT OR ROLLBACK INTO o VALUES (1)",
            "BEGIN",
            two,
        ],
    ] {
        // A database for each: one of them changes a setting.
        let (_db, base) = snapshot_with(&with_a_key, Options::default());
        let run = |conn: &Connection| {
            for sql in script {
                conn.execute_batch(sql).ok();
            }
        };
        let applied = base.apply(|tx| {
            run(tx);
            Ok(())
        });
        let mut open = base.begin().unwrap();
        run(open.conn().unwrap());
        for made in [applied.map(|((), made)| made), open.commit()] {
            let made = made.unwrap_or_else(|e| panic!("{script:?}: {e}"));
            assert_eq!(ones(&made), "1,2", "{script:?}");
        }
    }
}

/// The limits of what the library sees: it goes by the first write lock that
/// is let go, and a `COMMIT` before any write has none.
#[test]
fn a_call_can_be_refused_though_it_was_rolled_back_with_nothing_in_it() {
    let _forks = forks();
    let (_db, base) = snapshot_with(ONES, Options::default());
    for script in [
        &[CONFLICT, "SAVEPOINT s", THREE][..],
        &["DELETE FROM ones WHERE a = 7", "ROLLBACK", "BEGIN", THREE],
        &["COMMIT", "BEGIN IMMEDIATE", "ROLLBACK", "BEGIN", THREE],
    ] {
        let made = base.apply(|tx| {
            for sql in script {
                tx.execute_batch(sql).ok();
            }
            Ok(())
        });
        assert!(made.is_err_and(|e| e.to_string().contains(ROLLED_BACK)), "{script:?}");
    }
}

/// The hook commits in the exclusive locking mode, where SQLite keeps the lock,
/// and leaves the mode. Neither the commit nor the lock is the call's.
#[test]
fn what_on_connect_committed_does_not_hide_a_rollback() {
    let _forks = forks();
    let hook = |c: &Connection| {
        c.execute_batch("PRAGMA locking_mode=EXCLUSIVE; PRAGMA user_version=7")?;
        c.execute_batch("PRAGMA locking_mode=NORMAL")
    };
    // With no pool each call is the first of its connection.
    let opts = Options { pool_size: 0, on_connect: Some(Arc::new(hook)), ..Options::default() };
    let (_db, base) = snapshot_with(ONES, opts);
    keeps_nothing(&base, CONFLICT, &["SAVEPOINT s", THREE], ROLLED_BACK);
    // The lock the hook left is let go by a call that only reads, too.
    let ((), read) = base.apply(|tx| tx.execute_batch("SELECT * FROM ones")).unwrap();
    let ((), wrote) = base.apply(|tx| tx.execute_batch(THREE)).unwrap();
    assert_eq!((ones(&read), ones(&wrote)), ("1".to_owned(), "1,3".to_owned()));
}

/// The refused call has committed what came after the rollback to its private
/// copy. The next calls see none of it, with a schema it changed and with a
/// module that keeps what it read in the connection.
#[test]
fn a_connection_is_sound_after_a_call_whose_writes_were_rolled_back() {
    let _forks = forks();
    let fts =
        format!("{ONES} CREATE VIRTUAL TABLE f USING fts5(body); INSERT INTO f VALUES ('first');");
    let words = |snapshot: &Snapshot, word: &str| -> i64 {
        let sql = "SELECT count(*) FROM f WHERE f MATCH ?1";
        snapshot.read(|c| c.query_row(sql, [word], |r| r.get(0))).unwrap()
    };
    let lost = "INSERT INTO f VALUES ('lost')";
    for (schema, after, closed) in [
        (ONES, &["SAVEPOINT s", THREE][..], 0),
        (ONES, &["SAVEPOINT s", "CREATE TABLE lost(a)", THREE], 1),
        (&fts, &["SAVEPOINT s", lost, THREE], 1),
    ] {
        let (db, base) = snapshot_with(schema, Options { pool_size: 1, ..Options::default() });
        assert_eq!(ones(&base), "1");
        for _ in 0..3 {
            let before = db.stats().pool_discarded;
            let refused = base.apply(|tx| {
                goes_on(tx, CONFLICT, after);
                Ok(())
            });
            assert!(refused.is_err_and(|e| e.to_string().contains(ROLLED_BACK)), "{after:?}");
            assert_eq!(db.stats().pool_discarded - before, closed, "{after:?}");

            let ((), next) = base
                .apply(|tx| {
                    if closed == 1 && schema != ONES {
                        tx.execute_batch("INSERT INTO f VALUES ('second')")?;
                    }
                    tx.execute_batch("CREATE TABLE more(a); INSERT INTO ones VALUES (4)")
                })
                .unwrap();
            assert_eq!((ones(&base), ones(&next)), ("1".to_owned(), "1,4".to_owned()), "{after:?}");
            if schema != ONES {
                let found = |s| ["first", "second", "lost"].map(|word| words(s, word));
                assert_eq!((found(&base), found(&next)), ([1, 0, 0], [1, 1, 0]));
            }
            for snapshot in [&base, &next] {
                let check = "PRAGMA integrity_check";
                let said = snapshot.read(|c| c.query_row(check, [], |r| r.get::<_, String>(0)));
                assert_eq!(said.unwrap(), "ok", "{after:?}");
            }
        }
    }
}
