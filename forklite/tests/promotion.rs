//! Promotion is atomic: a reader sees the old head or the new one, never a
//! mixture, and concurrent promotions have exactly one winner.

use std::sync::atomic::{AtomicBool, AtomicU64, Ordering};
use std::sync::{Barrier, Mutex};

use forklite::{Db, Error, Options, Snapshot};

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
