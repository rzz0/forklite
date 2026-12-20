//! Tests that all start from the same preloaded database.
//!
//! `transfer` is application code: it opens and commits its own transaction,
//! so a test cannot wrap it in `BEGIN ... ROLLBACK` to undo it afterwards.
//! Here the database is loaded once, and every test gets a private branch of
//! it. Tests commit, open a second connection and run in parallel, and none
//! of them sees what another did.
//!
//! Run the tests with `cargo test --example fixtures`.
//! `cargo run --release --example fixtures` times the same pattern.

use std::sync::LazyLock;
use std::time::Instant;

use forklite::rusqlite::{self, Connection};
use forklite::{Db, Error, Fork, Options, Snapshot};

const ACCOUNTS: i64 = 2_000;
/// Every account starts with this balance, in cents.
const OPENING: i64 = 50_000;

/// Application code. Moves money between two accounts in a transaction of
/// its own. Returns false, and changes nothing, if the amount is not
/// positive, the two accounts are the same, or the payer cannot cover it.
fn transfer(conn: &mut Connection, from: i64, to: i64, cents: i64) -> rusqlite::Result<bool> {
    if cents <= 0 || from == to {
        return Ok(false);
    }
    let tx = conn.transaction()?;
    if balance(&tx, from)? < cents {
        return Ok(false);
    }
    let mut entry = tx.prepare("INSERT INTO entry(account_id, cents, memo) VALUES (?1, ?2, ?3)")?;
    entry.execute((from, -cents, "transfer out"))?;
    entry.execute((to, cents, "transfer in"))?;
    drop(entry);
    tx.commit()?;
    Ok(true)
}

fn balance(conn: &Connection, account: i64) -> rusqlite::Result<i64> {
    conn.query_row(
        "SELECT coalesce(sum(cents), 0) FROM entry WHERE account_id = ?1",
        [account],
        |row| row.get(0),
    )
}

/// The fixture: accounts with a history of 25 ledger entries each.
fn load() -> Result<Snapshot, Error> {
    let options = Options {
        on_connect: Some(std::sync::Arc::new(|conn: &Connection| {
            conn.execute_batch("PRAGMA foreign_keys = ON")
        })),
        ..Options::default()
    };
    let (_, base) = Db::new(options)?.head().apply(|tx| {
        tx.execute_batch(
            "CREATE TABLE account(id INTEGER PRIMARY KEY, owner TEXT NOT NULL);
             CREATE TABLE entry(
                 id INTEGER PRIMARY KEY,
                 account_id INTEGER NOT NULL REFERENCES account(id),
                 cents INTEGER NOT NULL,
                 memo TEXT NOT NULL);
             CREATE INDEX entry_account ON entry(account_id);",
        )?;
        let mut account = tx.prepare("INSERT INTO account VALUES (?1, ?2)")?;
        let mut entry =
            tx.prepare("INSERT INTO entry(account_id, cents, memo) VALUES (?1, ?2, ?3)")?;
        for id in 1..=ACCOUNTS {
            account.execute((id, format!("owner {id}")))?;
            entry.execute((id, OPENING, "opening deposit"))?;
            // Purchases and their refunds: history that nets to zero.
            for n in 1..=12 {
                entry.execute((id, -(n * 250), "purchase"))?;
                entry.execute((id, n * 250, "refund"))?;
            }
        }
        Ok(())
    })?;
    Ok(base)
}

/// Loaded on first use, then shared by every test in the process.
static BASE: LazyLock<Snapshot> = LazyLock::new(|| load().expect("load the fixture"));

/// A private, writable copy of the fixture with its own connection.
fn fixture() -> Fork {
    BASE.fork().expect("fork the fixture")
}

/// The middle of five timings, in the unit the caller chose.
fn median_of_five(mut time_once: impl FnMut() -> Result<f64, Error>) -> Result<f64, Error> {
    let mut rounds = (0..5).map(|_| time_once()).collect::<Result<Vec<_>, _>>()?;
    rounds.sort_by(f64::total_cmp);
    Ok(rounds[2])
}

fn main() -> Result<(), Error> {
    const RUNS: u32 = 2_000;

    let entries: i64 =
        BASE.read(|conn| conn.query_row("SELECT count(*) FROM entry", [], |row| row.get(0)))?;

    // What a suite without a shared fixture pays for every test.
    let load_ms = median_of_five(|| {
        let started = Instant::now();
        load()?;
        Ok(started.elapsed().as_secs_f64() * 1e3)
    })?;

    // What one test does here: take a copy, run code that commits, look at
    // the result, throw the copy away.
    let run_us = median_of_five(|| {
        let started = Instant::now();
        for _ in 0..RUNS {
            let mut db = fixture();
            assert!(transfer(db.conn_mut(), 1, 2, 100)?);
            assert_eq!(balance(db.conn(), 1)?, OPENING - 100);
        }
        Ok(started.elapsed().as_secs_f64() * 1e6 / f64::from(RUNS))
    })?;

    println!("fixture: {entries} ledger entries");
    println!("a run on a copy of its own: {run_us:.0} µs (median of 5 rounds of {RUNS} runs)");
    println!("loading the fixture again:  {load_ms:.1} ms (median of 5 loads)");
    assert_eq!(BASE.read(|conn| balance(conn, 1))?, OPENING, "the fixture itself never changes");
    Ok(())
}

#[cfg(test)]
mod tests {
    use std::sync::Barrier;

    use super::*;

    fn entries(conn: &Connection) -> i64 {
        conn.query_row("SELECT count(*) FROM entry", [], |row| row.get(0)).unwrap()
    }

    // Every test below touches accounts 1 and 2 and asserts exact balances.
    // They run in parallel, so each assertion also shows that no test sees
    // another's commits.

    #[test]
    fn transfer_moves_money() {
        let mut db = fixture();
        assert!(transfer(db.conn_mut(), 1, 2, 12_345).unwrap());
        assert_eq!(balance(db.conn(), 1).unwrap(), OPENING - 12_345);
        assert_eq!(balance(db.conn(), 2).unwrap(), OPENING + 12_345);
    }

    #[test]
    fn transfer_refuses_an_overdraft() {
        let mut db = fixture();
        let before = entries(db.conn());
        assert!(!transfer(db.conn_mut(), 1, 2, OPENING + 1).unwrap());
        assert_eq!(balance(db.conn(), 1).unwrap(), OPENING);
        assert_eq!(entries(db.conn()), before);
    }

    #[test]
    fn transfer_refuses_amounts_and_accounts_that_make_no_sense() {
        let mut db = fixture();
        let before = entries(db.conn());
        assert!(!transfer(db.conn_mut(), 1, 2, 0).unwrap());
        assert!(!transfer(db.conn_mut(), 1, 2, -500).unwrap());
        assert!(!transfer(db.conn_mut(), 1, 1, 500).unwrap());
        assert_eq!(entries(db.conn()), before);
        assert_eq!(balance(db.conn(), 2).unwrap(), OPENING);
    }

    /// The other tests may or may not overlap, as the test runner decides.
    /// Here eight copies exist before any thread starts. Each thread commits
    /// a different transfer between the same two accounts, and once all
    /// have committed each still sees only its own.
    #[test]
    fn copies_alive_at_the_same_moment_do_not_mix() {
        const THREADS: i64 = 8;
        let copies: Vec<Fork> = (0..THREADS).map(|_| fixture()).collect();
        let all_committed = Barrier::new(copies.len());
        std::thread::scope(|scope| {
            for (n, mut db) in (1..).zip(copies) {
                let all_committed = &all_committed;
                scope.spawn(move || {
                    // Nothing is asserted before the barrier: a thread that
                    // stopped there would leave the others waiting for ever.
                    let moved = transfer(db.conn_mut(), 1, 2, n * 100);
                    all_committed.wait();
                    assert!(moved.unwrap());
                    assert_eq!(balance(db.conn(), 1).unwrap(), OPENING - n * 100);
                    assert_eq!(balance(db.conn(), 2).unwrap(), OPENING + n * 100);
                    assert_eq!(entries(db.conn()), ACCOUNTS * 25 + 2);
                });
            }
        });
        assert_eq!(BASE.read(|conn| balance(conn, 1)).unwrap(), OPENING);
    }

    #[test]
    fn an_emptied_account_cannot_pay_again() {
        let mut db = fixture();
        assert!(transfer(db.conn_mut(), 1, 2, OPENING).unwrap());
        assert!(!transfer(db.conn_mut(), 1, 2, 1).unwrap());
        assert!(transfer(db.conn_mut(), 2, 1, 2 * OPENING).unwrap());
        assert_eq!(balance(db.conn(), 1).unwrap(), 2 * OPENING);
    }

    #[test]
    fn a_second_connection_sees_what_was_committed() {
        let mut db = fixture();
        assert!(transfer(db.conn_mut(), 1, 2, 700).unwrap());
        // Another connection on the state this test committed, as a
        // reporting job beside the application would have.
        let mut report = db.fork().unwrap();
        assert_eq!(balance(report.conn(), 2).unwrap(), OPENING + 700);
        // It is a branch of its own: what it writes stays with it.
        assert!(transfer(report.conn_mut(), 2, 1, 700).unwrap());
        assert_eq!(balance(db.conn(), 2).unwrap(), OPENING + 700);
    }

    #[test]
    fn foreign_keys_are_on_in_every_copy() {
        let db = fixture();
        let orphan = db.conn().execute(
            "INSERT INTO entry(account_id, cents, memo) VALUES (?1, 1, 'nobody')",
            [ACCOUNTS + 1],
        );
        assert!(orphan.is_err());
    }

    #[test]
    fn the_fixture_itself_never_changes() {
        let mut db = fixture();
        assert!(transfer(db.conn_mut(), 1, 2, 100).unwrap());
        assert_eq!(BASE.read(|conn| balance(conn, 1)).unwrap(), OPENING);
        assert_eq!(BASE.read(|conn| Ok(entries(conn))).unwrap(), ACCOUNTS * 25);
    }
}
