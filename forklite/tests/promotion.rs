//! Promotion is atomic: a reader sees the old head or the new one, never a
//! mixture, and concurrent promotions have exactly one winner.
//!
//! The second half is about a snapshot of another database: what is made of
//! it is on the connections and under the options of the database that
//! promoted it, and its schema and rows are what they were.

mod common;

use std::rc::Rc;
use std::sync::atomic::{AtomicBool, AtomicU64, Ordering};
use std::sync::{Arc, Barrier, Mutex};
use std::time::Duration;

use common::{Dump, Rng, create_table, deep_copy, dump, integrity, run, script};
use forklite::rusqlite::types::Value;
use forklite::rusqlite::{self, Connection};
use forklite::{ConnectHook, Db, Error, Options, Policy, Snapshot};

const ACCOUNTS: i64 = 2_000;

/// A ledger whose balances always sum to zero, plus a version that always
/// equals the number of rows in the transfer log. The three tables sit on
/// different pages, so one promotion replaces many pages at once.
fn ledger() -> Result<Db, Error> {
    let db = Db::new(Options::default())?;
    let (_, base) = db.head().apply(|tx| {
        tx.execute_batch(
            "CREATE TABLE account(id INTEGER PRIMARY KEY, balance INTEGER, pad TEXT);
             CREATE TABLE transfer(n INTEGER PRIMARY KEY, src INTEGER, dst INTEGER, pad TEXT);
             CREATE TABLE meta(version INTEGER);
             INSERT INTO meta VALUES (0);",
        )?;
        let mut insert = tx.prepare("INSERT INTO account VALUES (?1, 0, ?2)")?;
        for id in 0..ACCOUNTS {
            insert.execute((id, "p".repeat(120)))?;
        }
        Ok(())
    })?;
    db.promote(&base);
    Ok(db)
}

/// Moves money between 40 account pairs spread over the whole table.
fn transfer(snapshot: &Snapshot, round: i64) -> Result<Snapshot, Error> {
    let (_, next) = snapshot.apply(|tx| {
        for step in 0..40 {
            let src = (round * 37 + step * 53) % ACCOUNTS;
            let dst = (src + 1 + step * 49) % ACCOUNTS;
            tx.execute("UPDATE account SET balance = balance - 5 WHERE id = ?1", [src])?;
            tx.execute("UPDATE account SET balance = balance + 5 WHERE id = ?1", [dst])?;
            tx.execute(
                "INSERT INTO transfer(src, dst, pad) VALUES (?1, ?2, ?3)",
                (src, dst, "t".repeat(60)),
            )?;
        }
        tx.execute("UPDATE meta SET version = version + 40", [])?;
        Ok(())
    })?;
    Ok(next)
}

/// Returns the version after checking both invariants.
fn check(snapshot: &Snapshot) -> Result<i64, Error> {
    snapshot.read(|c| {
        let (total, moved): (i64, i64) =
            c.query_row("SELECT sum(balance), sum(abs(balance)) FROM account", [], |r| {
                Ok((r.get(0)?, r.get(1)?))
            })?;
        let logged: i64 = c.query_row("SELECT count(*) FROM transfer", [], |r| r.get(0))?;
        let version: i64 = c.query_row("SELECT version FROM meta", [], |r| r.get(0))?;
        assert_eq!(total, 0, "balances do not sum to zero at version {version}");
        assert_eq!(logged, version, "log and version disagree");
        assert!(version == 0 || moved > 0);
        Ok(version)
    })
}

#[test]
fn readers_never_see_a_half_promoted_head() -> Result<(), Error> {
    let db = ledger()?;
    let done = AtomicBool::new(false);
    let reads = AtomicU64::new(0);
    std::thread::scope(|scope| -> Result<(), Error> {
        for _ in 0..6 {
            scope.spawn(|| {
                let mut last = 0;
                while !done.load(Ordering::Relaxed) {
                    let version = check(&db.head()).unwrap();
                    assert!(version >= last, "head went backwards: {last} then {version}");
                    last = version;
                    reads.fetch_add(1, Ordering::Relaxed);
                }
            });
        }
        let mut head = db.head();
        for round in 0..300 {
            head = transfer(&head, round)?;
            db.promote(&head);
        }
        done.store(true, Ordering::Relaxed);
        Ok(())
    })?;
    assert_eq!(check(&db.head())?, 300 * 40);
    assert_eq!(db.stats().promotions, 301);
    assert!(reads.load(Ordering::Relaxed) > 0);
    Ok(())
}

#[test]
fn concurrent_promotions_have_exactly_one_winner() -> Result<(), Error> {
    const THREADS: usize = 8;
    const ROUNDS: usize = 150;
    let db = ledger()?;
    let barrier = Barrier::new(THREADS);
    let wins = Mutex::new(vec![0usize; ROUNDS]);
    std::thread::scope(|scope| {
        for worker in 0..THREADS {
            let (db, barrier, wins) = (&db, &barrier, &wins);
            scope.spawn(move || {
                for round in 0..ROUNDS {
                    barrier.wait();
                    // Everyone starts the round from the same head.
                    let expected = db.head();
                    barrier.wait();
                    let mine = transfer(&expected, (round * THREADS + worker) as i64).unwrap();
                    match db.compare_and_promote(&expected, &mine) {
                        Ok(()) => wins.lock().unwrap()[round] += 1,
                        Err(moved) => {
                            assert!(!moved.current.ptr_eq(&expected));
                            assert!(!moved.current.ptr_eq(&mine));
                            // The loser's work is intact and can be retried.
                            assert_eq!(check(&mine).unwrap(), check(&expected).unwrap() + 40);
                        }
                    }
                    // Hold everyone until the round is decided.
                    barrier.wait();
                }
            });
        }
    });
    assert!(wins.into_inner().unwrap().iter().all(|n| *n == 1));
    assert_eq!(check(&db.head())?, (ROUNDS * 40) as i64);
    Ok(())
}

#[test]
fn old_snapshots_keep_their_content_after_a_promotion() -> Result<(), Error> {
    let db = ledger()?;
    let before = db.head();
    let mut history = vec![before.clone()];
    for round in 0..20 {
        let next = transfer(history.last().unwrap(), round)?;
        let previous = db.promote(&next);
        assert!(previous.ptr_eq(&history[round as usize]));
        history.push(next);
    }
    for (n, snapshot) in history.iter().enumerate() {
        assert_eq!(check(snapshot)?, n as i64 * 40);
    }
    assert_eq!(check(&before)?, 0);

    // Promoting an old snapshot is a rollback of the head.
    db.promote(&history[3]);
    assert_eq!(check(&db.head())?, 120);
    Ok(())
}

#[test]
fn a_stale_expected_head_is_rejected() -> Result<(), Error> {
    let db = ledger()?;
    let stale = db.head();
    let first = transfer(&stale, 1)?;
    db.compare_and_promote(&stale, &first).unwrap();
    let second = transfer(&stale, 2)?;
    let moved = db.compare_and_promote(&stale, &second).unwrap_err();
    assert!(moved.current.ptr_eq(&first));
    assert!(db.head().ptr_eq(&first));
    // Rebase on the head that won and try again.
    let rebased = transfer(&moved.current, 2)?;
    db.compare_and_promote(&moved.current, &rebased).unwrap();
    assert_eq!(check(&db.head())?, 80);
    Ok(())
}

// ---------------------------------------------------------------------
// A snapshot of another database.

/// A database whose head is what `sql` makes of an empty one. It is made on a
/// fork, which no policy and no limit holds.
fn made(opts: Options, sql: &str) -> Result<(Db, Snapshot), Error> {
    let db = Db::new(opts)?;
    let fork = db.fork()?;
    fork.conn().execute_batch(sql)?;
    db.promote(&fork.into_snapshot()?);
    let head = db.head();
    Ok((db, head))
}

fn after(parent: &Snapshot, sql: &str) -> Result<Snapshot, Error> {
    Ok(parent.apply(|tx| tx.execute_batch(sql))?.1)
}

type Rows = Vec<Vec<Value>>;

fn rows(conn: &Connection, sql: &str) -> rusqlite::Result<Rows> {
    let mut stmt = conn.prepare(sql)?;
    let width = stmt.column_count();
    let mut rows = stmt.query([])?;
    let mut out = Vec::new();
    while let Some(row) = rows.next()? {
        out.push((0..width).map(|i| row.get(i)).collect::<rusqlite::Result<_>>()?);
    }
    Ok(out)
}

fn number(conn: &Connection, sql: &str) -> rusqlite::Result<i64> {
    conn.query_row(sql, [], |row| row.get(0))
}

/// What `sql` gives in each kind of pooled call on `snapshot`: its rows, or
/// the words of its error.
fn in_every_call(snapshot: &Snapshot, sql: &str) -> [Result<Rows, String>; 3] {
    let words = |why: Error| why.to_string();
    let begun = snapshot.begin().unwrap();
    [
        snapshot.read(|c| rows(c, sql)).map_err(words),
        snapshot.apply(|tx| rows(tx, sql)).map(|(rows, _)| rows).map_err(words),
        rows(begun.conn().unwrap(), sql).map_err(|why| words(Error::Sqlite(why))),
    ]
}

/// A hook that marks the connections of one database with a number, which
/// [`mark`] reads back. Nothing else here uses the setting.
fn marks(number: i64) -> Option<ConnectHook> {
    Some(Arc::new(move |c: &Connection| {
        c.query_row(&format!("PRAGMA busy_timeout = {number}"), [], |_| Ok(()))
    }))
}

fn mark(conn: &Connection) -> rusqlite::Result<i64> {
    number(conn, "PRAGMA busy_timeout")
}

/// Every way to come by a snapshot from a promotion gives one of the database
/// that promoted. The snapshot the caller had, and what is made from it, stay
/// with the database they were of.
#[test]
fn a_promoted_snapshot_runs_on_the_connections_of_the_database_that_promoted() -> Result<(), Error>
{
    let (one, foreign) = made(Options { on_connect: marks(1), ..Options::default() }, "SELECT 1")?;
    let (two, _) = made(Options { on_connect: marks(2), ..Options::default() }, "SELECT 1")?;
    let with_table = "CREATE TABLE t(v)";
    let foreign = after(&foreign, with_table)?;

    let replaced = two.promote(&foreign);
    let of_two = two.head();
    let moved = two.compare_and_promote(&one.head(), &foreign).unwrap_err();
    let mut open = two.head().begin()?;
    let on_two = [
        ("the head", two.head()),
        ("the head it replaced", replaced),
        ("the head a refusal tells", moved.current),
        ("a child of the head", after(&of_two, "INSERT INTO t VALUES (1)")?),
        ("a transaction of the head", open.commit()?),
        ("a fork of the head", two.fork()?.into_snapshot()?),
    ];
    for (what, snapshot) in &on_two {
        assert_eq!(snapshot.read(mark)?, 2, "{what}");
        assert_eq!(mark(snapshot.fork()?.conn())?, 2, "{what}, a fork");
    }
    for (what, snapshot) in [
        ("the snapshot promoted", foreign.clone()),
        ("its child", after(&foreign, "INSERT INTO t VALUES (1)")?),
        ("the head of its database", one.head()),
    ] {
        assert_eq!(snapshot.read(mark)?, 1, "{what}");
    }
    // As the winner of a comparison, too.
    two.compare_and_promote(&two.head(), &one.head()).unwrap();
    assert_eq!(two.head().read(mark)?, 2);
    Ok(())
}

/// The policy, the deadline and the quota are asked of the holder, in both
/// directions: a database that has one takes a snapshot from one that has
/// none, and the reverse. The counters are those of the holder too.
#[test]
fn the_limits_are_those_of_the_database_that_holds_the_snapshot() -> Result<(), Error> {
    const ROWS: &str = "CREATE TABLE t(v, pad);
        WITH c(x) AS (SELECT 1 UNION ALL SELECT x + 1 FROM c WHERE x < 2000)
        INSERT INTO t SELECT x, hex(zeroblob(100)) FROM c";
    const LONG: &str = "WITH c(x) AS (SELECT 1 UNION ALL SELECT x + 1 FROM c WHERE x < 100000)
        SELECT count(*) FROM c";
    // A small cache, so that the pages reach the file, where they count,
    // before the statement ends.
    let free = Options { cache_pages: 8, ..Options::default() };
    let bounds = [
        (Options { policy: Policy::ReadOnly, ..free.clone() }, "DELETE FROM t", "not authorized"),
        (Options { deadline: Some(Duration::ZERO), ..free.clone() }, LONG, "interrupted"),
        (Options { quota_pages: Some(4), ..free.clone() }, "UPDATE t SET v = 0", "full"),
    ];
    for (bound, sql, words) in bounds {
        let has_quota = bound.quota_pages.is_some();
        let refused = |snapshot: &Snapshot| {
            for said in in_every_call(snapshot, sql) {
                let why = said.expect_err(words);
                assert!(why.contains(words), "`{sql}`: {why}");
            }
        };
        let runs = |snapshot: &Snapshot| {
            for said in in_every_call(snapshot, sql) {
                assert!(said.is_ok(), "`{sql}`: {said:?}");
            }
        };
        // A pool of its own for each: one keeps nothing, one keeps two.
        let (loose, wide) = made(Options { pool_size: 0, ..free.clone() }, ROWS)?;
        let (strict, narrow) = made(Options { pool_size: 2, ..bound }, ROWS)?;
        for _ in 0..2 {
            strict.promote(&wide);
            loose.promote(&narrow);
            refused(&strict.head());
            refused(&narrow);
            runs(&loose.head());
            runs(&wide);
        }
        let (strict, loose) = (strict.stats(), loose.stats());
        // Two snapshots, twice, in three calls each.
        assert_eq!(strict.pool_opened + strict.pool_reused, 12);
        assert_eq!((loose.pool_opened, loose.pool_reused), (12, 0));
        assert_eq!((strict.pooled_connections, loose.pooled_connections), (2, 0));
        let refusals = if has_quota { 12 } else { 0 };
        assert_eq!((strict.quota_refused, loose.quota_refused), (refusals, 0));
    }
    Ok(())
}

/// From the loosest to the strictest.
const POLICIES: [Policy; 4] = [Policy::Trusted, Policy::DmlDdl, Policy::Dml, Policy::ReadOnly];

/// A schema no statement under a preset could have written, taken from a
/// database with no policy. Each statement goes with the strictest policy it
/// runs under, and what it gives is what it gives on the image imported under
/// that policy. The snapshot the caller has is under none.
#[test]
fn a_schema_from_a_loose_database_is_held_as_an_imported_one_is() -> Result<(), Error> {
    const TABLES: &str = "CREATE TABLE t(a); INSERT INTO t VALUES (1), (2); CREATE TABLE log(w);";
    const INSERT: &str = "INSERT INTO t VALUES (3) RETURNING a";
    const READ: &str = "SELECT * FROM s";
    const WRITE: &str = "INSERT INTO s(x) VALUES (3) RETURNING x";
    const FTS5: &str = "CREATE VIRTUAL TABLE s USING fts5(x); INSERT INTO s VALUES ('cat');";
    const DBSTAT: &str = "CREATE VIRTUAL TABLE s USING dbstat;";
    const RTREE: &str = "CREATE VIRTUAL TABLE s USING rtree(x, low, high);";
    let trigger = |does: &str| format!("CREATE TRIGGER g AFTER INSERT ON t BEGIN {does}; END;");
    let table = |column: &str| format!("CREATE TABLE s(x {column}); INSERT INTO s(x) VALUES (1);");
    let refused = "total_changes() IS NOT -1";
    let cases = [
        (trigger("INSERT INTO log SELECT a FROM t; DELETE FROM t"), INSERT, Policy::Dml),
        (trigger("INSERT INTO log VALUES (total_changes())"), INSERT, Policy::Trusted),
        ("CREATE VIEW s AS SELECT upper(a) FROM t;".to_owned(), READ, Policy::ReadOnly),
        ("CREATE VIEW s AS SELECT sqlite_source_id();".to_owned(), READ, Policy::Trusted),
        // Under a preset a statement may ask this, and a view may not.
        (
            "CREATE VIEW s AS SELECT * FROM pragma_table_info('t');".to_owned(),
            READ,
            Policy::Trusted,
        ),
        (String::new(), "SELECT * FROM pragma_table_info('t')", Policy::ReadOnly),
        (table(", y AS (fts5_source_id())"), "SELECT x FROM s", Policy::ReadOnly),
        (table(", y AS (fts5_source_id())"), READ, Policy::Trusted),
        (table(&format!("CHECK ({refused})")), READ, Policy::ReadOnly),
        (table(&format!("CHECK ({refused})")), WRITE, Policy::Trusted),
        // A function that is not innocuous, and is on no list of the library.
        (table("CHECK (x > 0 OR rtreedepth(x))"), "SELECT * FROM t", Policy::ReadOnly),
        (table(", y DEFAULT (sqlite_source_id())"), WRITE, Policy::Trusted),
        (table(", y DEFAULT (7)"), WRITE, Policy::Dml),
        (FTS5.to_owned(), "SELECT * FROM s('cat')", Policy::ReadOnly),
        (FTS5.to_owned(), "INSERT INTO s(x) VALUES ('dog')", Policy::Dml),
        (FTS5.to_owned(), "UPDATE s_data SET block = 1", Policy::Trusted),
        (FTS5.to_owned(), "DROP TABLE s", Policy::Trusted),
        (RTREE.to_owned(), READ, Policy::Dml),
        (DBSTAT.to_owned(), READ, Policy::Trusted),
    ];
    for (schema, sql, strictest) in cases {
        let (_loose, foreign) = made(Options::default(), &format!("{TABLES} {schema}"))?;
        let image = foreign.export_bytes();
        let last = POLICIES.iter().position(|policy| *policy == strictest).unwrap();
        for (at, policy) in POLICIES.into_iter().enumerate() {
            for pool_size in [0, 16] {
                let what = format!("{policy:?}, a pool of {pool_size}: `{sql}` on `{schema}`");
                let opts = Options { policy, pool_size, ..Options::default() };
                // Its own schema has the names of the other, and was read.
                let own = "CREATE TABLE s(x); CREATE TABLE t(a, b); CREATE TABLE log(w)";
                let (db, own) = made(opts.clone(), own)?;
                own.read(|c| rows(c, "SELECT * FROM t"))?;
                db.promote(&foreign);
                let imported = Db::import_bytes(&image, opts)?;
                for _ in 0..2 {
                    let said = in_every_call(&db.head(), sql);
                    assert!(
                        said.iter().all(|said| said.is_ok() == (at <= last)),
                        "{what}: {said:?}"
                    );
                    assert_eq!(said, in_every_call(&imported.head(), sql), "{what}");
                }
            }
        }
        assert!(in_every_call(&foreign, sql).iter().all(Result::is_ok), "`{sql}` on `{schema}`");
    }
    Ok(())
}

/// A promotion reads nothing of the snapshot. What its database let in is
/// there, and what cannot be read is found by the first call that reads it.
#[test]
fn a_promotion_checks_nothing_of_what_it_takes_in() -> Result<(), Error> {
    let unchecked: ConnectHook = Arc::new(|c| c.execute_batch("PRAGMA foreign_keys = OFF"));
    let (_loose, orphan) = made(
        Options { on_connect: Some(unchecked), ..Options::default() },
        "CREATE TABLE p(id PRIMARY KEY); CREATE TABLE c(p REFERENCES p); INSERT INTO c VALUES (1)",
    )?;
    let (db, own) = made(Options::default(), "CREATE TABLE t(v)")?;
    db.promote(&orphan);
    let head = db.head();
    assert_eq!(head.read(|c| number(c, "SELECT count(*) FROM pragma_foreign_key_check"))?, 1);
    let why = after(&head, "INSERT INTO c VALUES (2)").err().unwrap().to_string();
    assert!(why.contains("FOREIGN KEY constraint failed"), "{why}");

    let (_other, damaged) = made(
        Options::default(),
        "CREATE TABLE t(v); PRAGMA writable_schema = ON; UPDATE sqlite_schema SET sql = 'none'",
    )?;
    let replaced = db.promote(&damaged);
    let why = db.head().read(|c| number(c, "SELECT count(*) FROM t")).unwrap_err().to_string();
    assert!(why.contains("malformed database schema"), "{why}");
    // The head before it is as it was, and so is that of the database.
    db.promote(&replaced);
    assert_eq!(db.head().read(|c| number(c, "SELECT count(*) FROM c"))?, 1);
    db.promote(&own);
    assert_eq!(db.head().read(|c| number(c, "SELECT count(*) FROM t"))?, 0);
    Ok(())
}

/// `ptr_eq` is about versions and says nothing of the database. So is the
/// comparison of `compare_and_promote`, with `expected` and `winner` of
/// either database.
#[test]
fn a_comparison_is_of_versions_and_not_of_databases() -> Result<(), Error> {
    let same = "CREATE TABLE t(v); INSERT INTO t VALUES (1)";
    let (one, foreign) = made(Options::default(), same)?;
    let (two, own) = made(Options::default(), same)?;
    let counts = || (one.stats().promotions, two.stats().promotions);
    assert_eq!(counts(), (1, 1));

    // Equal contents are not one version: `expected` has never been here.
    assert_eq!(foreign.export_bytes(), own.export_bytes());
    assert!(!foreign.ptr_eq(&own));
    let moved = two.compare_and_promote(&foreign, &foreign).unwrap_err();
    assert!(moved.current.ptr_eq(&own) && two.head().ptr_eq(&own));
    assert_eq!(counts(), (1, 1));

    // `expected` of this database, `winner` of the other.
    two.compare_and_promote(&own, &foreign).unwrap();
    assert!(two.head().ptr_eq(&foreign) && two.head().ptr_eq(&one.head()));
    assert_eq!(counts(), (1, 2));

    // Now the version of the other database is the head, whoever holds it,
    // and the head that was replaced is not.
    assert!(two.compare_and_promote(&own, &own).is_err());
    let next = after(&two.head(), "INSERT INTO t VALUES (2)")?;
    two.compare_and_promote(&foreign, &next).unwrap();
    assert!(two.head().ptr_eq(&next) && one.head().ptr_eq(&foreign));
    assert_eq!(counts(), (1, 3));

    // Back to a version is that version again.
    two.promote(&foreign);
    two.compare_and_promote(&foreign, &own).unwrap();
    assert!(two.head().ptr_eq(&own));
    // An empty database is no version of another empty one.
    let empty = || Db::new(Options::default());
    assert!(empty()?.compare_and_promote(&empty()?.head(), &own).is_err());
    Ok(())
}

/// Two databases with the same tables under other root pages and an equal
/// schema cookie, and a third with the text of the first and another cookie.
/// SQLite tells none of the first two apart on a connection that has read
/// one. Each version is asked in turn, through a pool of each size.
#[test]
fn schemas_that_sqlite_cannot_tell_apart_are_not_mixed() -> Result<(), Error> {
    let sql = [
        "CREATE TABLE a(v); CREATE TABLE b(v); INSERT INTO a VALUES (1); INSERT INTO b VALUES (2);",
        "CREATE TABLE b(v); CREATE TABLE a(v); INSERT INTO a VALUES (3); INSERT INTO b VALUES (4);",
        "CREATE TABLE c(v); DROP TABLE c; CREATE TABLE a(v); CREATE TABLE b(v);
         INSERT INTO a VALUES (5); INSERT INTO b VALUES (6);",
    ];
    let cookie = |s: &Snapshot| s.read(|c| number(c, "PRAGMA schema_version"));
    let schema = |s: &Snapshot| s.read(|c| rows(c, "SELECT * FROM sqlite_schema ORDER BY name"));
    for pool_size in [0, 1, 2, 16] {
        let versions = sql.map(|sql| made(Options::default(), sql).unwrap().1);
        assert_eq!(cookie(&versions[0])?, cookie(&versions[1])?);
        assert_ne!(schema(&versions[0])?, schema(&versions[1])?);
        assert_ne!(cookie(&versions[0])?, cookie(&versions[2])?);
        assert_eq!(schema(&versions[0])?, schema(&versions[2])?);

        let db = Db::new(Options { pool_size, ..Options::default() })?;
        for round in 0..3 {
            for (version, held) in versions.iter().zip([[1, 2], [3, 4], [5, 6]]) {
                db.promote(version);
                let read = |c: &Connection| {
                    Ok([number(c, "SELECT sum(v) FROM a")?, number(c, "SELECT sum(v) FROM b")?])
                };
                assert_eq!(db.head().read(read)?, held, "pool {pool_size}, round {round}");
                let child = after(&db.head(), "INSERT INTO a VALUES (100)")?;
                assert_eq!(child.read(read)?, [held[0] + 100, held[1]]);
                assert_eq!(integrity(child.fork()?.conn())?, "ok");
            }
        }
        // A promotion costs no connection: a pool with room for the three
        // schemas opens one for each and keeps it.
        if pool_size == 16 {
            let stats = db.stats();
            assert_eq!((stats.pool_opened, stats.pool_discarded), (3, 0));
        }
    }
    Ok(())
}

/// Two versions of another database that set FTS5 each in its own way, which
/// FTS5 counts as one change in both. The head goes from one to the other and
/// to a table of the same name that is this database's own.
#[test]
fn versions_of_another_database_rank_by_their_own_setting_of_fts5() -> Result<(), Error> {
    const TABLE: &str = "CREATE VIRTUAL TABLE ft USING fts5(title, body);
        INSERT INTO ft VALUES ('cat', 'dog dog dog'), ('dog', 'cat cat cat cat');";
    let best = |s: &Snapshot| {
        let sql = "SELECT title FROM ft WHERE ft MATCH 'dog' ORDER BY rank LIMIT 1";
        s.read(|c| c.query_row(sql, [], |row| row.get::<_, String>(0)))
    };
    let weigh = |base: &Snapshot, how: &str| {
        after(base, &format!("INSERT INTO ft(ft, rank) VALUES ('rank', 'bm25({how})')"))
    };
    for pool_size in [1, 16] {
        let opts = Options { pool_size, ..Options::default() };
        let (_one, base) = made(opts.clone(), TABLE)?;
        let (two, own) = made(opts, TABLE)?;
        let title = weigh(&base, "100.0, 1.0")?;
        let versions = [
            (&title, "dog"),
            (&weigh(&base, "1.0, 100.0")?, "cat"),
            (&weigh(&own, "100.0, 1.0")?, "dog"),
            (&weigh(&own, "1.0, 100.0")?, "cat"),
        ];
        for _ in 0..3 {
            for (version, first) in versions {
                two.promote(version);
                assert_eq!(best(&two.head())?, first, "a pool of {pool_size}");
                assert_eq!(best(version)?, first, "a pool of {pool_size}, the caller's");
                // A child keeps the setting, and changes it for itself alone.
                let other = if first == "dog" { "1.0, 100.0" } else { "100.0, 1.0" };
                let child = weigh(&two.head(), other)?;
                assert_ne!(best(&child)?, first, "a pool of {pool_size}, a child");
                assert_eq!(integrity(child.fork()?.conn())?, "ok");
            }
        }
    }
    Ok(())
}

/// The head keeps the pages and nothing else of the other database: neither
/// its connections nor its hook.
#[test]
fn the_head_outlives_the_database_it_came_from() -> Result<(), Error> {
    let hook = marks(1).unwrap();
    let alive = Arc::downgrade(&hook);
    let sql = "CREATE TABLE t(v); INSERT INTO t VALUES (1), (2)";
    let (one, foreign) = made(Options { on_connect: Some(hook), ..Options::default() }, sql)?;
    foreign.read(|c| number(c, "SELECT count(*) FROM t"))?;
    let two = Db::new(Options::default())?;
    two.promote(&foreign);

    // Without its `Db` the caller's snapshot has the connections it had.
    drop(one);
    assert!(alive.upgrade().is_some());
    assert_eq!(foreign.read(mark)?, 1);
    drop(foreign);
    assert!(alive.upgrade().is_none(), "the head holds the database it came from");

    let next = after(&two.head(), "INSERT INTO t VALUES (3); CREATE TABLE u(v)")?;
    assert_eq!(two.head().read(|c| number(c, "SELECT sum(v) FROM t"))?, 3);
    assert_eq!(next.read(|c| number(c, "SELECT sum(v) FROM t"))?, 6);
    assert_eq!(integrity(next.fork()?.conn())?, "ok");
    Ok(())
}

/// Two threads, each with a database of its own, take the head of the other
/// again and again, write to it and promote the outcome, while the other
/// does the same with the same pages.
#[test]
fn two_databases_promote_each_other_on_two_threads() -> Result<(), Error> {
    const ROUNDS: i64 = 200;
    let dbs = [ledger()?, ledger()?];
    // A schema of their own, with the tables of the other.
    dbs[1].promote(&after(&dbs[1].head(), "CREATE INDEX i ON transfer(src, dst)")?);
    let before = dbs.each_ref().map(|db| db.stats().promotions);
    let barrier = Barrier::new(2);
    std::thread::scope(|scope| {
        for (mine, other) in [(&dbs[0], &dbs[1]), (&dbs[1], &dbs[0])] {
            let barrier = &barrier;
            scope.spawn(move || {
                barrier.wait();
                for round in 0..ROUNDS {
                    let taken = other.head();
                    let version = check(&taken).unwrap();
                    let replaced = mine.promote(&taken);
                    check(&replaced).unwrap();
                    // Nobody else moves this head.
                    let next = transfer(&mine.head(), round).unwrap();
                    assert_eq!(check(&next).unwrap(), version + 40);
                    mine.compare_and_promote(&taken, &next).unwrap();
                    assert_eq!(check(&taken).unwrap(), version);
                }
            });
        }
    });
    for (db, before) in dbs.iter().zip(before) {
        assert_eq!(db.stats().promotions - before, 2 * u64::try_from(ROUNDS).unwrap());
        assert_eq!(integrity(db.fork()?.conn())?, "ok");
    }
    Ok(())
}

/// A version and a stock database that ran the same statements.
struct Version {
    /// Two entries have one number when they are one version.
    number: usize,
    snapshot: Snapshot,
    twin: Rc<Connection>,
}

/// The options and the first statements of a database of the walk. It may
/// store text in another encoding and have pages of another size, and half
/// have an FTS5 table.
fn drawn(rng: &mut Rng) -> (Options, String) {
    let policy = [Policy::Trusted, Policy::DmlDdl][rng.below(2) as usize];
    let pool_size = [0, 1, 2, 16][rng.below(4) as usize];
    let mut sql = String::new();
    if rng.chance(30) {
        sql += "PRAGMA encoding = 'UTF-16le'; PRAGMA page_size = 1024;";
    }
    // The same tables under other root pages.
    let first = rng.below(5);
    for n in 0..3 {
        sql += &format!("{};", create_table((first + n) % 5));
    }
    if rng.chance(50) {
        sql += "CREATE VIRTUAL TABLE ft USING fts5(a);";
    }
    (Options { policy, pool_size, ..Options::default() }, sql)
}

/// Statements for the FTS5 table, which fail where there is none.
fn words(rng: &mut Rng) -> Vec<String> {
    let mut out = script(rng);
    for _ in 0..rng.below(3) {
        out.push(match rng.below(3) {
            0 => format!("INSERT INTO ft(ft, rank) VALUES ('rank', 'bm25({}.0)')", rng.below(9)),
            1 => format!("DELETE FROM ft WHERE rowid % 3 = {}", rng.below(3)),
            _ => format!("INSERT INTO ft VALUES ('cat dog{}')", rng.below(4)),
        });
    }
    out
}

/// What a version holds, and how its FTS5 table ranks.
fn whole(conn: &Connection) -> rusqlite::Result<(Dump, Option<Rows>)> {
    let ranked =
        "SELECT rowid, a, round(rank, 6) FROM ft WHERE ft MATCH 'cat' ORDER BY rank, rowid";
    Ok((dump(conn)?, rows(conn, ranked).ok()))
}

/// Three databases that promote, by `promote` and `compare_and_promote`,
/// whatever snapshot of whichever of them, write to it through calls and
/// forks, and are dropped and replaced. After each step the heads and one
/// older version hold what their twins do.
fn walk(seed: u64, steps: usize) -> Result<u64, Error> {
    let mut rng = Rng(seed);
    let mut versions: Vec<Version> = Vec::new();
    let mut next_number = 0;
    let mut open = |rng: &mut Rng, versions: &mut Vec<Version>| -> Result<(Db, usize), Error> {
        let (opts, sql) = drawn(rng);
        let twin = Connection::open_in_memory()?;
        twin.execute_batch(&sql)?;
        let (db, snapshot) = made(opts, &sql)?;
        next_number += 1_000_000;
        versions.push(Version { number: next_number, snapshot, twin: Rc::new(twin) });
        Ok((db, versions.len() - 1))
    };
    // Each with its head, as a place in `versions`, and its promotions.
    let mut dbs = Vec::new();
    for _ in 0..3 {
        let (db, head) = open(&mut rng, &mut versions)?;
        dbs.push((db, head, 1));
    }
    let mut reused = 0;
    for step in 0..steps {
        let what = format!("seed {seed}, step {step}");
        let any = |rng: &mut Rng| rng.below(versions.len() as u64) as usize;
        let (at, at_db) = (any(&mut rng), rng.below(3) as usize);
        match rng.below(10) {
            0..=3 => {
                let sqls = words(&mut rng);
                let parent = &versions[at];
                let twin = deep_copy(&parent.twin);
                twin.execute_batch("BEGIN")?;
                let failed = run(&twin, &sqls);
                twin.execute_batch("COMMIT")?;
                let snapshot = if rng.chance(70) {
                    let (ran, child) = parent.snapshot.apply(|tx| Ok(run(tx, &sqls)))?;
                    assert_eq!(ran, failed, "{what}: {sqls:#?}");
                    child
                } else {
                    let fork = parent.snapshot.fork()?;
                    fork.conn().execute_batch("BEGIN")?;
                    assert_eq!(run(fork.conn(), &sqls), failed, "{what}: {sqls:#?}");
                    fork.conn().execute_batch("COMMIT")?;
                    fork.into_snapshot()?
                };
                // A script that changed nothing gives the version it had.
                let same = snapshot.ptr_eq(&parent.snapshot);
                let number = if same { parent.number } else { versions.len() };
                versions.push(Version { number, snapshot, twin: Rc::new(twin) });
            }
            4 => {
                let sqls = words(&mut rng);
                versions[at].snapshot.read(|c| Ok(run(c, &sqls)))?;
            }
            5 => {
                // A database goes, and what it gave the others stays.
                let (db, head) = open(&mut rng, &mut versions)?;
                reused += dbs[at_db].0.stats().pool_reused;
                dbs[at_db] = (db, head, 1);
            }
            kind => {
                let (db, head, promotions) = &mut dbs[at_db];
                let took = if kind < 8 {
                    let replaced = db.promote(&versions[at].snapshot);
                    assert!(replaced.ptr_eq(&versions[*head].snapshot), "{what}");
                    let (number, twin) = (versions[*head].number, versions[*head].twin.clone());
                    versions.push(Version { number, snapshot: replaced, twin });
                    true
                } else {
                    let expected = if rng.chance(50) { *head } else { any(&mut rng) };
                    let is_head = versions[expected].number == versions[*head].number;
                    let (expected, winner) = (&versions[expected].snapshot, &versions[at].snapshot);
                    let said = db.compare_and_promote(expected, winner);
                    assert_eq!(said.is_ok(), is_head, "{what}");
                    is_head
                };
                if took {
                    *promotions += 1;
                    // The head is of this database from here on.
                    let (number, twin) = (versions[at].number, versions[at].twin.clone());
                    *head = versions.len();
                    versions.push(Version { number, snapshot: db.head(), twin });
                }
            }
        }
        for (db, head, promotions) in &dbs {
            assert!(db.head().ptr_eq(&versions[*head].snapshot), "{what}");
            assert_eq!(db.stats().promotions, *promotions, "{what}");
        }
        let looked = [dbs[at_db].1, rng.below(versions.len() as u64) as usize, versions.len() - 1];
        for at in looked {
            let Version { snapshot, twin, .. } = &versions[at];
            let want = whole(twin)?;
            assert_eq!(snapshot.read(whole)?, want, "{what}, a pooled read");
            let fork = snapshot.fork()?;
            assert_eq!(whole(fork.conn())?, want, "{what}, a fork");
            assert_eq!(integrity(fork.conn())?, "ok", "{what}");
        }
    }
    Ok(reused + dbs.iter().map(|(db, ..)| db.stats().pool_reused).sum::<u64>())
}

#[test]
fn databases_that_promote_each_other_hold_what_stock_databases_do() -> Result<(), Error> {
    const SEEDS: u64 = 24;
    let mut reused = 0;
    for seed in 1..=SEEDS {
        reused += walk(seed, 40)?;
    }
    // With a connection for each call there would be nothing to mix.
    assert!(reused > SEEDS * 20, "{reused} calls on a connection that was used before");
    Ok(())
}
