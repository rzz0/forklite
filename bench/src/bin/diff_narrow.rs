//! What `Snapshot::diff_narrow` costs, which leaves alone the tables that
//! cannot have changed, beside `Snapshot::diff`, which reads every table.
//!
//! The pairs are those of "A diff" in docs/benchmarks.md, which
//! bench/python/diffs.py measures from Python: one middle pair, 10 MiB in
//! ten tables with rows of about 200 characters and three rows changed in
//! one table, and sweeps that move one thing from it. Here each pair is
//! compared in both ways by one process, in turns, and the two answers are
//! held to be one.
//!
//! ```text
//! diff_narrow [small]
//! ```
//!
//! Prints a table in Markdown. With `small` the 100 MiB pair is left out.

use std::time::{Duration, Instant};

use forklite::rusqlite::{Connection, params};
use forklite::{Db, Options, Snapshot};
use forklite_bench::Rng;

/// A base: `tables` tables of equal length that fill about `mb` MiB, each
/// with an integer key and two indexes.
#[derive(Clone, Copy)]
struct Shape {
    mb: u64,
    tables: u64,
    body: usize,
}

/// A base and what is written to it to make the second snapshot.
#[derive(Clone, Copy)]
struct Pair {
    name: &'static str,
    shape: Shape,
    /// The tables that change.
    tables: u64,
    /// The rows that change in each: so many, or one in so many.
    rows: Rows,
}

#[derive(Clone, Copy)]
enum Rows {
    Count(u64),
    OneIn(u64),
    /// As many as one in so many of the whole base.
    OfBase(u64),
}

const MIDDLE: Shape = Shape { mb: 10, tables: 10, body: 200 };

fn pairs(small: bool) -> Vec<Pair> {
    let of = |name, shape| Pair { name, shape, tables: 1, rows: Rows::Count(3) };
    let mut all = vec![
        of("The middle pair", MIDDLE),
        of("1 MB", Shape { mb: 1, ..MIDDLE }),
        of("100 MB", Shape { mb: 100, ..MIDDLE }),
        of("1 table", Shape { tables: 1, ..MIDDLE }),
        of("100 tables", Shape { tables: 100, ..MIDDLE }),
        of("1,000 tables", Shape { tables: 1000, ..MIDDLE }),
        Pair { tables: 3, ..of("Three rows in each of 3 tables", MIDDLE) },
        Pair { tables: 10, ..of("Three rows in each of all 10", MIDDLE) },
        Pair { rows: Rows::OneIn(100), ..of("One row in a hundred of the table", MIDDLE) },
        Pair {
            rows: Rows::OfBase(100),
            ..of("As many rows as one in a hundred of the base, in one table", MIDDLE)
        },
        of("Rows of 20 characters", Shape { body: 20, ..MIDDLE }),
        of("Rows of 1,000", Shape { body: 1000, ..MIDDLE }),
        of("Rows of 3,000", Shape { body: 3000, ..MIDDLE }),
        of("Rows of 10,000, longer than a page", Shape { body: 10_000, ..MIDDLE }),
    ];
    if small {
        all.retain(|pair| pair.shape.mb < 100);
    }
    all
}

fn pages(conn: &Connection) -> u64 {
    conn.query_row("PRAGMA page_count", [], |row| row.get::<_, i64>(0)).unwrap() as u64
}

/// Fills a base, and gives it with the rows each table has.
fn base(shape: Shape) -> (Snapshot, u64) {
    let db = Db::new(Options::default()).unwrap();
    let fork = db.fork().unwrap();
    let conn = fork.conn();
    let mut rng = Rng::new(1);
    let text: String =
        (0..(1 << 16)).map(|_| char::from(b'a' + (rng.next_u64() % 16) as u8)).collect();
    let body = |rng: &mut Rng| {
        let mut out = String::with_capacity(shape.body);
        while out.len() < shape.body {
            let at = (rng.next_u64() % (1 << 15)) as usize;
            let take = (shape.body - out.len()).min(1 << 15);
            out.push_str(&text[at..at + take]);
        }
        out
    };
    let share = (shape.mb * 256).div_ceil(shape.tables);
    conn.execute_batch("BEGIN").unwrap();
    // The first table says how many rows fill a share; the others get as many.
    let mut rows = 0;
    for table in 0..shape.tables {
        conn.execute_batch(&format!(
            "CREATE TABLE t{table}(id INTEGER PRIMARY KEY, parent INTEGER NOT NULL, \
             n INTEGER NOT NULL, body TEXT NOT NULL);
             CREATE INDEX t{table}_parent ON t{table}(parent);
             CREATE INDEX t{table}_n ON t{table}(n);"
        ))
        .unwrap();
        let mut insert =
            conn.prepare(&format!("INSERT INTO t{table} VALUES (?, ?, ?, ?)")).unwrap();
        let mut row = 0;
        let start = pages(conn);
        loop {
            let full = if table == 0 {
                row % 16 == 0 && row >= 16 && pages(conn) - start >= share
            } else {
                row >= rows
            };
            if full {
                break;
            }
            row += 1;
            let (parent, n) = (1 + rng.next_u64() % row, rng.next_u64() % 1_000_000);
            insert.execute(params![row as i64, parent as i64, n as i64, body(&mut rng)]).unwrap();
        }
        rows = row;
    }
    conn.execute_batch("COMMIT").unwrap();
    (fork.into_snapshot().unwrap(), rows)
}

fn changed(pair: &Pair, first: &Snapshot, rows: u64) -> Snapshot {
    let count = match pair.rows {
        Rows::Count(count) => count,
        Rows::OneIn(part) => rows / part,
        Rows::OfBase(part) => (rows * pair.shape.tables / part).min(rows),
    };
    let write = |tx: &forklite::rusqlite::Transaction<'_>| {
        for table in 0..pair.tables {
            let mut update = tx.prepare(&format!("UPDATE t{table} SET n = n + 1 WHERE id = ?"))?;
            for i in 0..count {
                update.execute([(1 + i * rows / count) as i64])?;
            }
        }
        Ok(count)
    };
    first.apply(write).unwrap().1
}

fn median(mut times: Vec<Duration>) -> Duration {
    times.sort();
    times[times.len() / 2]
}

fn shown(time: Duration) -> String {
    let micros = time.as_secs_f64() * 1e6;
    if micros >= 1000.0 { format!("{:.3} ms", micros / 1000.0) } else { format!("{micros:.0} µs") }
}

fn main() {
    let small = std::env::args().nth(1).as_deref() == Some("small");
    println!(
        "| Pair | Size | `diff` | `diff_narrow` | Times faster | `dbstat` alone | \
         Tables read | Left alone |"
    );
    println!("|---|---|---|---|---|---|---|---|");
    for pair in pairs(small) {
        let (first, rows) = base(pair.shape);
        let second = changed(&pair, &first, rows);
        let whole = first.diff(&second).unwrap();
        let (narrowed, reading) = first.diff_narrow(&second).unwrap();
        assert_eq!(whole, narrowed, "{}", pair.name);
        assert_eq!(whole.tables.len() as u64, pair.tables, "{}", pair.name);
        let rounds = if pair.shape.mb >= 100 { 9 } else { 31 };
        let (mut every, mut alone, mut owners) = (Vec::new(), Vec::new(), Vec::new());
        let fork = first.fork().unwrap();
        for _ in 0..rounds {
            let start = Instant::now();
            first.diff(&second).unwrap();
            every.push(start.elapsed());
            let start = Instant::now();
            first.diff_narrow(&second).unwrap();
            alone.push(start.elapsed());
            let start = Instant::now();
            let mut stmt = fork.conn().prepare("SELECT name, pageno FROM dbstat").unwrap();
            let listed = stmt.query_map([], |row| row.get::<_, i64>(1)).unwrap().count();
            owners.push(start.elapsed());
            assert!(listed > 0);
        }
        let (every, alone) = (median(every), median(alone));
        println!(
            "| {} | {:.1} MiB | {} | {} | {:.1} | {} | {} | {} |",
            pair.name,
            first.size_bytes() as f64 / f64::from(1 << 20),
            shown(every),
            shown(alone),
            every.as_secs_f64() / alone.as_secs_f64(),
            shown(median(owners)),
            reading.tables_read,
            reading.tables_left_alone,
        );
    }
}
