//! End-to-end checks that SQLite works on top of the copy-on-write VFS.

use forklite::rusqlite::{self, Connection};
use forklite::{Db, Error, Options, Snapshot};

fn integrity_ok(conn: &Connection) -> rusqlite::Result<()> {
    let verdict: String = conn.query_row("PRAGMA integrity_check", [], |r| r.get(0))?;
    assert_eq!(verdict, "ok");
    Ok(())
}

fn sum_v(conn: &Connection) -> rusqlite::Result<i64> {
    conn.query_row("SELECT COALESCE(SUM(v), 0) FROM t", [], |r| r.get(0))
}

fn count(conn: &Connection) -> rusqlite::Result<i64> {
    conn.query_row("SELECT COUNT(*) FROM t", [], |r| r.get(0))
}

/// A database with `rows` rows, a secondary index and enough data to span
/// many pages.
fn seeded(rows: i64) -> Result<(Db, Snapshot), Error> {
    let db = Db::new(Options::default())?;
    let (_, snap) = db.head().apply(|tx| {
        tx.execute_batch(
            "CREATE TABLE t(id INTEGER PRIMARY KEY, v INTEGER NOT NULL, pad TEXT NOT NULL);
             CREATE INDEX t_v ON t(v);",
        )?;
        let mut insert = tx.prepare("INSERT INTO t(id, v, pad) VALUES (?1, ?2, ?3)")?;
        for id in 0..rows {
            insert.execute((id, id % 97, "x".repeat(200)))?;
        }
        Ok(())
    })?;
    db.promote(&snap);
    Ok((db, snap))
}

#[test]
fn create_insert_select_on_a_fork() -> Result<(), Error> {
    let db = Db::new(Options::default())?;
    let fork = db.fork()?;
    let conn = fork.conn();
    conn.execute_batch(
        "CREATE TABLE t(id INTEGER PRIMARY KEY, v INTEGER NOT NULL);
         INSERT INTO t VALUES (1, 10), (2, 20), (3, 30);",
    )?;
    assert_eq!(sum_v(conn)?, 60);
    let mode: String = conn.query_row("PRAGMA journal_mode", [], |r| r.get(0))?;
    assert_eq!(mode, "memory");
    integrity_ok(conn)?;
    Ok(())
}

#[test]
fn rollback_restores_the_fork() -> Result<(), Error> {
    let (_db, base) = seeded(2_000)?;
    let mut fork = base.fork()?;
    let before = sum_v(fork.conn())?;
    {
        let tx = fork.conn_mut().transaction()?;
        tx.execute("UPDATE t SET v = v + 1", [])?;
        tx.execute("DELETE FROM t WHERE id % 2 = 0", [])?;
        // Dropped without commit: rolls back.
    }
    assert_eq!(sum_v(fork.conn())?, before);
    assert_eq!(count(fork.conn())?, 2_000);
    integrity_ok(fork.conn())?;
    Ok(())
}

#[test]
fn rollback_after_cache_spill_restores_the_fork() -> Result<(), Error> {
    // A tiny page cache forces dirty pages to be written to the VFS in the
    // middle of the transaction, so rollback must restore them from the
    // in-memory journal.
    let db = Db::new(Options { cache_pages: 8, ..Options::default() })?;
    let (_, base) = db.head().apply(|tx| {
        tx.execute_batch("CREATE TABLE t(id INTEGER PRIMARY KEY, v INTEGER NOT NULL, pad TEXT);")?;
        let mut insert = tx.prepare("INSERT INTO t VALUES (?1, ?2, ?3)")?;
        for id in 0..3_000i64 {
            insert.execute((id, 1i64, "y".repeat(300)))?;
        }
        Ok(())
    })?;
    let mut fork = base.fork()?;
    {
        let tx = fork.conn_mut().transaction()?;
        tx.execute("UPDATE t SET v = 2, pad = pad || pad", [])?;
        assert_eq!(sum_v(&tx)?, 6_000);
    }
    assert_eq!(sum_v(fork.conn())?, 3_000);
    integrity_ok(fork.conn())?;
    // The snapshot the fork came from never saw any of it.
    assert_eq!(base.read(sum_v)?, 3_000);
    Ok(())
}

#[test]
fn failed_statement_leaves_the_fork_unchanged() -> Result<(), Error> {
    let (_db, base) = seeded(500)?;
    let fork = base.fork()?;
    let before = sum_v(fork.conn())?;
    // Fails on the primary key part-way through a multi-row statement.
    let err = fork.conn().execute("INSERT INTO t SELECT id + 250, v, pad FROM t", []);
    assert!(err.is_err());
    assert_eq!(sum_v(fork.conn())?, before);
    assert_eq!(count(fork.conn())?, 500);
    integrity_ok(fork.conn())?;
    Ok(())
}

#[test]
fn sibling_forks_are_isolated() -> Result<(), Error> {
    let (_db, base) = seeded(1_000)?;
    let base_sum = base.read(sum_v)?;

    let a = base.fork()?;
    let b = base.fork()?;
    a.conn().execute("UPDATE t SET v = v + 1000 WHERE id < 10", [])?;
    b.conn().execute("DELETE FROM t WHERE id >= 500", [])?;

    assert_eq!(sum_v(a.conn())?, base_sum + 10_000);
    assert_eq!(count(a.conn())?, 1_000);
    assert_eq!(count(b.conn())?, 500);
    assert_eq!(base.read(sum_v)?, base_sum);
    assert_eq!(base.read(count)?, 1_000);
    integrity_ok(a.conn())?;
    integrity_ok(b.conn())?;
    Ok(())
}

#[test]
fn fork_of_a_fork_and_parent_keeps_writing() -> Result<(), Error> {
    let (_db, base) = seeded(300)?;
    let parent = base.fork()?;
    parent.conn().execute("UPDATE t SET v = 1", [])?;
    let child = parent.fork()?;
    parent.conn().execute("UPDATE t SET v = 2", [])?;
    child.conn().execute("UPDATE t SET v = 3 WHERE id = 0", [])?;

    assert_eq!(sum_v(parent.conn())?, 600);
    assert_eq!(sum_v(child.conn())?, 302);
    integrity_ok(parent.conn())?;
    integrity_ok(child.conn())?;
    Ok(())
}

#[test]
fn snapshot_refuses_an_open_write_transaction() -> Result<(), Error> {
    let (_db, base) = seeded(10)?;
    let fork = base.fork()?;
    fork.conn().execute_batch("BEGIN; UPDATE t SET v = 0;")?;
    assert!(matches!(fork.snapshot(), Err(Error::TransactionOpen)));
    fork.conn().execute_batch("COMMIT;")?;
    let snap = fork.snapshot()?;
    assert_eq!(snap.read(sum_v)?, 0);
    Ok(())
}

#[test]
fn promote_and_compare_and_promote() -> Result<(), Error> {
    let (db, base) = seeded(100)?;
    assert!(db.head().ptr_eq(&base));

    let (_, a) = base.apply(|tx| tx.execute("UPDATE t SET v = 5", []))?;
    let (_, b) = base.apply(|tx| tx.execute("UPDATE t SET v = 7", []))?;

    db.compare_and_promote(&base, &a).expect("head is still base");
    assert_eq!(db.head().read(sum_v)?, 500);

    // A second promotion based on the stale head loses and learns the winner.
    let moved = db.compare_and_promote(&base, &b).expect_err("head moved");
    assert!(moved.current.ptr_eq(&a));
    assert_eq!(db.head().read(sum_v)?, 500);

    // The unconditional form always wins and hands back the old head.
    let previous = db.promote(&b);
    assert!(previous.ptr_eq(&a));
    assert_eq!(db.head().read(sum_v)?, 700);
    // Older snapshots are untouched by promotions.
    assert_eq!(a.read(sum_v)?, 500);
    assert_eq!(db.stats().promotions, 3);
    Ok(())
}

#[test]
fn apply_keeps_nothing_when_the_closure_fails() -> Result<(), Error> {
    let (_db, base) = seeded(50)?;
    let failed = base.apply(|tx| {
        tx.execute("UPDATE t SET v = 99", [])?;
        tx.execute("INSERT INTO no_such_table VALUES (1)", [])
    });
    assert!(matches!(failed, Err(Error::Sqlite(_))));
    assert_eq!(base.read(sum_v)?, (0..50).map(|i| i % 97).sum::<i64>());
    Ok(())
}

#[test]
fn export_opens_in_stock_sqlite_and_import_round_trips() -> Result<(), Error> {
    let (_db, base) = seeded(1_500)?;
    let image = base.export_bytes();

    // Stock SQLite reads the exported image.
    let path = std::env::temp_dir().join(format!("forklite-smoke-{}.db", std::process::id()));
    base.export_file(&path)?;
    let stock = Connection::open(&path)?;
    assert_eq!(count(&stock)?, 1_500);
    assert_eq!(sum_v(&stock)?, base.read(sum_v)?);
    integrity_ok(&stock)?;
    drop(stock);

    // A file written by stock SQLite loads back.
    let reloaded = Db::import_file(&path, Options::default())?;
    assert_eq!(reloaded.head().read(count)?, 1_500);
    assert_eq!(reloaded.head().export_bytes(), image);
    std::fs::remove_file(&path).ok();
    Ok(())
}

#[test]
fn import_rejects_garbage_and_wal_databases() {
    assert!(matches!(
        Db::import_bytes(&[1u8; 4096], Options::default()),
        Err(Error::InvalidImage(_))
    ));
    let mut wal = vec![0u8; 4096];
    wal[..16].copy_from_slice(b"SQLite format 3\0");
    wal[18] = 2;
    wal[19] = 2;
    assert!(matches!(Db::import_bytes(&wal, Options::default()), Err(Error::InvalidImage(_))));
}

#[test]
fn json_and_fts5_work_through_the_vfs() -> Result<(), Error> {
    let db = Db::new(Options::default())?;
    let fork = db.fork()?;
    let conn = fork.conn();
    conn.execute_batch(
        "CREATE VIRTUAL TABLE docs USING fts5(body);
         INSERT INTO docs VALUES ('copy on write fork'), ('plain memcpy clone');",
    )?;
    let hits: i64 =
        conn.query_row("SELECT COUNT(*) FROM docs WHERE docs MATCH 'fork'", [], |r| r.get(0))?;
    assert_eq!(hits, 1);
    let field: i64 = conn.query_row("SELECT json_extract('{\"a\":{\"b\":7}}', '$.a.b')", [], |r| {
        r.get(0)
    })?;
    assert_eq!(field, 7);
    integrity_ok(conn)?;
    Ok(())
}

#[test]
fn forks_run_on_other_threads() -> Result<(), Error> {
    let (_db, base) = seeded(400)?;
    let handles: Vec<_> = (0..8i64)
        .map(|n| {
            let base = base.clone();
            std::thread::spawn(move || -> Result<i64, Error> {
                let (_, snap) =
                    base.apply(|tx| tx.execute("UPDATE t SET v = ?1", [n]))?;
                snap.read(sum_v)
            })
        })
        .collect();
    for (n, handle) in handles.into_iter().enumerate() {
        assert_eq!(handle.join().expect("thread panicked")?, 400 * n as i64);
    }
    Ok(())
}
