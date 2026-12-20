//! Five candidate migrations for one change request, each tried on its own
//! branch of the same database.
//!
//! The request: `order_item.price` holds dollars as a REAL and must become
//! `price_cents`, an INTEGER, with nothing else changed. Every candidate
//! runs against the whole database, on its own thread, and the same checks
//! judge every result. The first candidate that passes becomes the head.
//! The candidates are fixed scripts here; in practice they come from a
//! person, a code generator or an agent.
//!
//! The checks cover what this request can break in this schema. They are
//! not a general verifier of migrations: the tables have no triggers, views,
//! `CHECK` or `UNIQUE` constraints, and none is looked at.
//!
//! Run with `cargo run --release --example candidates`. An argument sets the
//! number of orders: `cargo run --release --example candidates -- 1000000`.

use std::time::{Duration, Instant};

use forklite::rusqlite::{self, Connection};
use forklite::{Db, Error, Options, Snapshot};

/// `ALTER COLUMN ... SET NOT NULL` needs SQLite 3.53 or later; the bundled
/// one is newer.
const CANDIDATES: [(&str, &str); 5] = [
    (
        "cast",
        "ALTER TABLE order_item ADD COLUMN price_cents INTEGER;
         UPDATE order_item SET price_cents = CAST(price * 100 AS INTEGER);
         ALTER TABLE order_item ALTER COLUMN price_cents SET NOT NULL;
         ALTER TABLE order_item DROP COLUMN price;",
    ),
    (
        "strict",
        "ALTER TABLE order_item ADD COLUMN price_cents INTEGER NOT NULL;
         UPDATE order_item SET price_cents = CAST(round(price * 100) AS INTEGER);
         ALTER TABLE order_item DROP COLUMN price;",
    ),
    (
        "default",
        "ALTER TABLE order_item ADD COLUMN price_cents INTEGER NOT NULL DEFAULT 0;
         UPDATE order_item SET price_cents = CAST(round(price * 100) AS INTEGER);
         ALTER TABLE order_item DROP COLUMN price;",
    ),
    (
        "rebuild",
        "CREATE TABLE item_new(
             id INTEGER PRIMARY KEY,
             order_id INTEGER NOT NULL REFERENCES orders(id),
             sku TEXT NOT NULL,
             qty INTEGER NOT NULL,
             price_cents INTEGER NOT NULL);
         INSERT INTO item_new
             SELECT id, order_id, sku, qty, CAST(round(price * 100) AS INTEGER) FROM order_item;
         DROP TABLE order_item;
         ALTER TABLE item_new RENAME TO order_item;",
    ),
    (
        "backfill",
        "ALTER TABLE order_item ADD COLUMN price_cents INTEGER;
         UPDATE order_item SET price_cents = CAST(round(price * 100) AS INTEGER);
         ALTER TABLE order_item ALTER COLUMN price_cents SET NOT NULL;
         ALTER TABLE order_item DROP COLUMN price;",
    ),
];

enum Outcome {
    /// The script ran and every check held.
    Passed,
    /// The script ran and a check found a problem.
    Rejected(String),
    /// The script did not run to the end; nothing of it was kept.
    Failed(String),
}

struct Trial {
    name: &'static str,
    outcome: Outcome,
    /// The database as the candidate left it, if its script ran.
    state: Option<Snapshot>,
    elapsed: Duration,
}

/// xorshift64: enough randomness for an example, and reproducible.
struct Rng(u64);

impl Rng {
    fn below(&mut self, n: i64) -> i64 {
        self.0 ^= self.0 << 13;
        self.0 ^= self.0 >> 7;
        self.0 ^= self.0 << 17;
        (self.0 % n as u64) as i64
    }
}

struct Order {
    customer: i64,
    day: String,
    /// (sku, quantity, price in cents), between $1.00 and $199.99.
    items: Vec<(String, i64, i64)>,
}

/// The data of a shop, made outside the database: one customer for every
/// ten orders, one to four items an order. Prices are whole cents here; the
/// database stores them as dollars.
fn generate(orders: i64) -> Vec<Order> {
    let customers = (orders / 10).max(1);
    let mut rng = Rng(0x5EED);
    (0..orders)
        .map(|_| {
            let day = format!("2026-{:02}-{:02}", 1 + rng.below(12), 1 + rng.below(28));
            let customer = 1 + rng.below(customers);
            let items = (0..1 + rng.below(4))
                .map(|_| {
                    let sku = format!("sku-{:04}", rng.below(5_000));
                    let cents = 100 + rng.below(19_900);
                    (sku, 1 + rng.below(5), cents)
                })
                .collect();
            Order { customer, day, items }
        })
        .collect()
}

fn seed(db: &Db, orders: &[Order]) -> Result<Snapshot, Error> {
    let (_, base) = db.head().apply(|tx| {
        tx.execute_batch(
            "CREATE TABLE customer(id INTEGER PRIMARY KEY, name TEXT NOT NULL);
             CREATE TABLE orders(
                 id INTEGER PRIMARY KEY,
                 customer_id INTEGER NOT NULL REFERENCES customer(id),
                 placed_on TEXT NOT NULL);
             CREATE TABLE order_item(
                 id INTEGER PRIMARY KEY,
                 order_id INTEGER NOT NULL REFERENCES orders(id),
                 sku TEXT NOT NULL,
                 qty INTEGER NOT NULL,
                 price REAL NOT NULL);
             CREATE INDEX order_item_order ON order_item(order_id);",
        )?;
        let mut customer = tx.prepare("INSERT INTO customer VALUES (?1, ?2)")?;
        for id in 1..=(orders.len() as i64 / 10).max(1) {
            customer.execute((id, format!("customer {id}")))?;
        }
        let mut insert_order = tx.prepare("INSERT INTO orders VALUES (?1, ?2, ?3)")?;
        let mut insert_item = tx
            .prepare("INSERT INTO order_item(order_id, sku, qty, price) VALUES (?1, ?2, ?3, ?4)")?;
        for (id, order) in (1..).zip(orders) {
            insert_order.execute((id, order.customer, &order.day))?;
            for (sku, qty, cents) in &order.items {
                insert_item.execute((id, sku, qty, *cents as f64 / 100.0))?;
            }
        }
        Ok(())
    })?;
    Ok(base)
}

fn strings(conn: &Connection, sql: &str) -> rusqlite::Result<Vec<String>> {
    conn.prepare(sql)?.query_map([], |row| row.get(0))?.collect()
}

/// The table has the columns the request asks for, declared as the old
/// ones were, and still points at `orders`.
fn check_schema(candidate: &Snapshot) -> Result<Option<String>, Error> {
    let columns = candidate.read(|conn| {
        strings(
            conn,
            "SELECT name || ' ' || type
                 || CASE WHEN pk THEN ' PRIMARY KEY' ELSE '' END
                 || CASE WHEN \"notnull\" THEN ' NOT NULL' ELSE '' END
                 || CASE WHEN dflt_value IS NULL THEN '' ELSE ' DEFAULT ' || dflt_value END
             FROM pragma_table_info('order_item') ORDER BY cid",
        )
    })?;
    let wanted = [
        "id INTEGER PRIMARY KEY",
        "order_id INTEGER NOT NULL",
        "sku TEXT NOT NULL",
        "qty INTEGER NOT NULL",
        "price_cents INTEGER NOT NULL",
    ];
    let name = |column: &str| column.split(' ').next().unwrap_or_default().to_owned();
    if !columns.iter().map(|column| name(column)).eq(wanted.iter().map(|column| name(column))) {
        let names: Vec<_> = columns.iter().map(|column| name(column)).collect();
        return Ok(Some(format!("the columns are now {names:?}")));
    }
    if let Some((got, want)) = columns.iter().zip(wanted).find(|(got, want)| got != want) {
        return Ok(Some(format!("column `{got}` should be `{want}`")));
    }
    let parents = candidate.read(|conn| {
        strings(
            conn,
            "SELECT \"table\" || '.' || \"to\" FROM pragma_foreign_key_list('order_item')
             WHERE \"from\" = 'order_id'",
        )
    })?;
    if parents != ["orders.id"] {
        return Ok(Some("order_id no longer refers to orders(id)".into()));
    }
    Ok(None)
}

/// An item without its amount: id, order, product, quantity.
type Item = (i64, i64, String, i64);

fn items(conn: &Connection, amount: &str) -> rusqlite::Result<Vec<(Item, f64)>> {
    conn.prepare(&format!("SELECT id, order_id, sku, qty, {amount} FROM order_item ORDER BY id"))?
        .query_map([], |row| {
            Ok(((row.get(0)?, row.get(1)?, row.get(2)?, row.get(3)?), row.get(4)?))
        })?
        .collect()
}

/// Every item is still there with the same order, product and quantity, and
/// its amount is a whole number within half a cent of the old price. This
/// reads the database before and after: the base stays queryable, with its
/// old schema, while the candidates exist.
fn check_rows(base: &Snapshot, candidate: &Snapshot) -> Result<Option<String>, Error> {
    let before = base.read(|conn| items(conn, "price"))?;
    let after = candidate.read(|conn| items(conn, "price_cents"))?;
    if before.len() != after.len() {
        return Ok(Some(format!("{} items became {}", before.len(), after.len())));
    }
    let moved: Vec<_> =
        before.iter().zip(&after).filter(|((old, _), (new, _))| old != new).collect();
    if let Some(((old, _), (new, _))) = moved.first() {
        return Ok(Some(format!(
            "{} of {} items changed outside the price; item {}: {:?} became {:?}",
            moved.len(),
            before.len(),
            old.0,
            (old.1, &old.2, old.3),
            (new.1, &new.2, new.3)
        )));
    }
    // A column declared INTEGER still stores 13814.25 if it is given that.
    let (fractions, first): (i64, Option<i64>) = candidate.read(|conn| {
        conn.query_row(
            "SELECT count(*), min(id) FROM order_item WHERE typeof(price_cents) <> 'integer'",
            [],
            |row| Ok((row.get(0)?, row.get(1)?)),
        )
    })?;
    if let Some(item) = first {
        return Ok(Some(format!(
            "{fractions} of {} amounts are not stored as integers; the first is item {item}",
            before.len()
        )));
    }
    let wrong: Vec<_> = before
        .iter()
        .zip(&after)
        .filter(|((_, price), (_, cents))| (cents - price * 100.0).abs() >= 0.5)
        .collect();
    if let Some(((item, price), (_, cents))) = wrong.first() {
        return Ok(Some(format!(
            "{} of {} amounts are more than half a cent off; item {}: ${price:.2} became {cents} cents",
            wrong.len(),
            before.len(),
            item.0
        )));
    }
    Ok(None)
}

/// No row points at a parent that does not exist.
fn check_foreign_keys(candidate: &Snapshot) -> Result<Option<String>, Error> {
    let orphans: i64 = candidate.read(|conn| {
        conn.query_row("SELECT count(*) FROM pragma_foreign_key_check", [], |row| row.get(0))
    })?;
    Ok((orphans > 0).then(|| format!("{orphans} rows break a foreign key")))
}

/// The query the application runs for one order still finds its items
/// through an index on `order_id`, instead of reading the whole table.
fn check_plan(candidate: &Snapshot) -> Result<Option<String>, Error> {
    let plan: Vec<String> = candidate.read(|conn| {
        conn.prepare(
            "EXPLAIN QUERY PLAN SELECT sum(qty * price_cents) FROM order_item WHERE order_id = 1",
        )?
        .query_map([], |row| row.get("detail"))?
        .collect()
    })?;
    let searched =
        plan.len() == 1 && plan[0].starts_with("SEARCH") && plan[0].contains("(order_id=?)");
    Ok((!searched).then(|| {
        format!("the total of one order is no longer an index search: {}", plan.join("; "))
    }))
}

/// What a migration has to get right, or the first reason it did not.
fn check(base: &Snapshot, candidate: &Snapshot) -> Result<Option<String>, Error> {
    if let Some(problem) = check_schema(candidate)? {
        return Ok(Some(problem));
    }
    if let Some(problem) = check_rows(base, candidate)? {
        return Ok(Some(problem));
    }
    if let Some(problem) = check_foreign_keys(candidate)? {
        return Ok(Some(problem));
    }
    check_plan(candidate)
}

fn try_one(base: &Snapshot, name: &'static str, script: &str) -> Trial {
    let started = Instant::now();
    // A script that fails leaves nothing behind: `apply` keeps a change only
    // if the whole closure succeeds.
    let (outcome, state) = match base.apply(|tx| tx.execute_batch(script)) {
        Err(error) => (Outcome::Failed(error.to_string()), None),
        Ok(((), state)) => match check(base, &state) {
            Ok(None) => (Outcome::Passed, Some(state)),
            Ok(Some(problem)) => (Outcome::Rejected(problem), Some(state)),
            Err(error) => (Outcome::Failed(error.to_string()), Some(state)),
        },
    };
    Trial { name, outcome, state, elapsed: started.elapsed() }
}

/// Runs every candidate from the same base, each on its own thread.
fn try_all(base: &Snapshot) -> Vec<Trial> {
    std::thread::scope(|scope| {
        let running: Vec<_> = CANDIDATES
            .iter()
            .map(|&(name, script)| scope.spawn(move || try_one(base, name, script)))
            .collect();
        running.into_iter().map(|thread| thread.join().expect("candidate thread")).collect()
    })
}

fn options() -> Options {
    Options {
        on_connect: Some(std::sync::Arc::new(|conn: &Connection| {
            conn.execute_batch("PRAGMA foreign_keys = ON")
        })),
        ..Options::default()
    }
}

const MIB: f64 = 1024.0 * 1024.0;

fn main() -> Result<(), Error> {
    let orders = std::env::args().nth(1).and_then(|arg| arg.parse().ok()).unwrap_or(200_000);
    let db = Db::new(options())?;
    let started = Instant::now();
    let base = seed(&db, &generate(orders))?;
    db.promote(&base);
    let size = base.page_count() as f64 * 4096.0 / MIB;
    println!("{orders} orders, {size:.1} MiB, loaded in {} ms\n", started.elapsed().as_millis());

    let pages_before = db.stats().live_pages;
    let started = Instant::now();
    let trials = try_all(&base);
    let elapsed = started.elapsed();

    for trial in &trials {
        let (verdict, detail) = match &trial.outcome {
            Outcome::Passed => ("passed", ""),
            Outcome::Rejected(problem) => ("rejected", problem.as_str()),
            Outcome::Failed(error) => ("failed", error.as_str()),
        };
        println!("{:<8} {verdict:<9} {:>5} ms  {detail}", trial.name, trial.elapsed.as_millis());
    }
    let extra = (db.stats().live_pages - pages_before) as f64 * 4096.0 / MIB;
    let alive = trials.iter().filter(|trial| trial.state.is_some()).count();
    println!(
        "\n{} candidates in {} ms; {alive} results alive next to the base hold {extra:.1} MiB of pages of their own",
        trials.len(),
        elapsed.as_millis()
    );

    let Some(winner) = trials.iter().find(|trial| matches!(trial.outcome, Outcome::Passed)) else {
        println!("no candidate passed; the head is unchanged");
        return Ok(());
    };
    db.promote(winner.state.as_ref().expect("a candidate that passed has a state"));
    let head_total: i64 = db.head().read(|conn| {
        conn.query_row("SELECT sum(qty * price_cents) FROM order_item", [], |r| r.get(0))
    })?;
    // The base is still the database as it was, old column included.
    let base_total: f64 = base
        .read(|conn| conn.query_row("SELECT sum(qty * price) FROM order_item", [], |r| r.get(0)))?;
    println!(
        "promoted {}: the head totals {head_total} cents, the base still answers ${base_total:.2}",
        winner.name
    );
    Ok(())
}

#[cfg(test)]
mod tests {
    use super::*;

    fn small() -> (Db, Snapshot, Vec<Order>) {
        let db = Db::new(options()).unwrap();
        let orders = generate(400);
        let base = seed(&db, &orders).unwrap();
        (db, base, orders)
    }

    fn problem(trial: &Trial) -> &str {
        match &trial.outcome {
            Outcome::Rejected(text) | Outcome::Failed(text) => text,
            Outcome::Passed => "",
        }
    }

    fn cents(trial: &Trial) -> Vec<i64> {
        trial
            .state
            .as_ref()
            .unwrap()
            .read(|conn| {
                conn.prepare("SELECT price_cents FROM order_item ORDER BY id")?
                    .query_map([], |row| row.get(0))?
                    .collect()
            })
            .unwrap()
    }

    #[test]
    fn only_the_backfill_migration_passes() {
        let (_db, base, _) = small();
        let verdicts: Vec<_> = try_all(&base)
            .iter()
            .map(|trial| match trial.outcome {
                Outcome::Passed => (trial.name, "passed"),
                Outcome::Rejected(_) => (trial.name, "rejected"),
                Outcome::Failed(_) => (trial.name, "failed"),
            })
            .collect();
        assert_eq!(
            verdicts,
            [
                ("cast", "rejected"),
                ("strict", "failed"),
                ("default", "rejected"),
                ("rebuild", "rejected"),
                ("backfill", "passed")
            ]
        );
    }

    #[test]
    fn each_problem_is_reported_for_what_it_is() {
        let (_db, base, _) = small();
        let trials = try_all(&base);
        assert!(problem(&trials[0]).contains("half a cent off"), "{}", problem(&trials[0]));
        assert!(problem(&trials[1]).contains("NOT NULL"), "{}", problem(&trials[1]));
        assert!(problem(&trials[2]).contains("NOT NULL DEFAULT 0`"), "{}", problem(&trials[2]));
        assert!(problem(&trials[3]).contains("SCAN order_item"), "{}", problem(&trials[3]));
        // The script that failed kept nothing.
        assert!(trials[1].state.is_none());
    }

    /// The checks are judged against data they did not produce: the cents
    /// the shop was generated from, which were never in the database.
    #[test]
    fn the_winner_holds_the_cents_the_data_was_made_from() {
        let (_db, base, orders) = small();
        let made: Vec<i64> =
            orders.iter().flat_map(|order| order.items.iter().map(|item| item.2)).collect();
        let trials = try_all(&base);
        assert_eq!(cents(&trials[4]), made);

        // The truncating candidate is wrong exactly where it differs from
        // them, and the check counted those rows.
        let differing = cents(&trials[0]).iter().zip(&made).filter(|(a, b)| a != b).count();
        assert!(differing > 0);
        let report = format!("{differing} of {} amounts", made.len());
        assert!(problem(&trials[0]).starts_with(&report), "{}", problem(&trials[0]));
    }

    /// Migrations that convert every price correctly and break something
    /// else. Each must be rejected, and for its own reason.
    #[test]
    fn migrations_that_break_something_else_are_rejected() {
        let (_db, base, _) = small();
        let convert = "ALTER TABLE order_item ADD COLUMN price_cents INTEGER;
                       UPDATE order_item SET price_cents = CAST(round(price * 100) AS INTEGER);
                       ALTER TABLE order_item ALTER COLUMN price_cents SET NOT NULL;";
        let drop = "ALTER TABLE order_item DROP COLUMN price;";
        let rebuild = |table: &str| {
            format!(
                "CREATE TABLE item_new({table});
                 INSERT INTO item_new
                     SELECT id, order_id, sku, qty, CAST(round(price * 100) AS INTEGER)
                     FROM order_item;
                 DROP TABLE order_item;
                 ALTER TABLE item_new RENAME TO order_item;
                 CREATE INDEX order_item_order ON order_item(order_id);"
            )
        };
        let cases = [
            ("keeps the old column", convert.to_string(), "the columns are now"),
            (
                "zeroes the quantities",
                format!("{convert} {drop} UPDATE order_item SET qty = 0;"),
                "items changed outside the price",
            ),
            (
                "loses items",
                format!("{convert} {drop} DELETE FROM order_item WHERE id % 7 = 0;"),
                "items became",
            ),
            (
                "swaps the index for one that does not help",
                format!(
                    "{convert} {drop} DROP INDEX order_item_order;
                     CREATE INDEX order_item_wrong ON order_item(qty, price_cents, order_id);"
                ),
                "SCAN order_item USING COVERING INDEX order_item_wrong",
            ),
            (
                "drops the foreign key",
                rebuild(
                    "id INTEGER PRIMARY KEY, order_id INTEGER NOT NULL, sku TEXT NOT NULL,
                     qty INTEGER NOT NULL, price_cents INTEGER NOT NULL",
                ),
                "no longer refers to orders(id)",
            ),
            (
                "drops the primary key",
                rebuild(
                    "id INTEGER, order_id INTEGER NOT NULL REFERENCES orders(id),
                     sku TEXT NOT NULL, qty INTEGER NOT NULL, price_cents INTEGER NOT NULL",
                ),
                "column `id INTEGER` should be `id INTEGER PRIMARY KEY`",
            ),
            (
                "lets the quantity be missing",
                rebuild(
                    "id INTEGER PRIMARY KEY, order_id INTEGER NOT NULL REFERENCES orders(id),
                     sku TEXT NOT NULL, qty INTEGER, price_cents INTEGER NOT NULL",
                ),
                "column `qty INTEGER` should be `qty INTEGER NOT NULL`",
            ),
            (
                "stores a fraction of a cent",
                format!(
                    "{convert} {drop}
                     UPDATE order_item SET price_cents = price_cents + 0.25 WHERE id = 18;"
                ),
                "1 of 1005 amounts are not stored as integers; the first is item 18",
            ),
        ];
        for (name, script, reason) in cases {
            let trial = try_one(&base, "case", &script);
            assert!(matches!(trial.outcome, Outcome::Rejected(_)), "{name} was not rejected");
            assert!(problem(&trial).contains(reason), "{name}: {}", problem(&trial));
        }
    }

    #[test]
    fn base_and_candidates_keep_their_own_schema() {
        let (db, base, _) = small();
        db.promote(&base);
        let trials = try_all(&base);
        let columns = |snapshot: &Snapshot| -> Vec<String> {
            snapshot
                .read(|conn| {
                    strings(conn, "SELECT name FROM pragma_table_info('order_item') ORDER BY cid")
                })
                .unwrap()
        };
        let old = ["id", "order_id", "sku", "qty", "price"];
        let new = ["id", "order_id", "sku", "qty", "price_cents"];
        // Reading the candidates and the base in turn reuses connections
        // across schemas; each must still see its own.
        for _ in 0..3 {
            for trial in trials.iter().filter(|trial| trial.state.is_some()) {
                assert_eq!(columns(trial.state.as_ref().unwrap()), new, "{}", trial.name);
                assert_eq!(columns(&base), old);
            }
        }
        assert_eq!(columns(&db.head()), old);
        db.promote(trials[4].state.as_ref().unwrap());
        assert_eq!(columns(&db.head()), new);
        assert_eq!(columns(&base), old);
    }

    /// Why the default is a defect and not a detail: the table used to
    /// refuse an item without a price. The probe runs on a branch of each
    /// state, so nothing has to be cleaned up.
    #[test]
    fn a_default_changes_what_the_table_accepts() {
        let (_db, base, _) = small();
        let trials = try_all(&base);
        let accepts_an_item_without_a_price = |state: &Snapshot| {
            let insert = "INSERT INTO order_item(order_id, sku, qty) VALUES (1, 'sku-0000', 1)";
            state.apply(|tx| tx.execute(insert, [])).is_ok()
        };
        assert!(!accepts_an_item_without_a_price(&base));
        assert!(accepts_an_item_without_a_price(trials[2].state.as_ref().unwrap()));
        assert!(!accepts_an_item_without_a_price(trials[4].state.as_ref().unwrap()));
    }

    #[test]
    fn a_rejected_candidate_can_still_be_queried() {
        let (_db, base, _) = small();
        let trials = try_all(&base);
        let total = |trial: &Trial| cents(trial).iter().sum::<i64>();
        assert!(total(&trials[0]) < total(&trials[4]), "truncation can only lose cents");
    }
}
