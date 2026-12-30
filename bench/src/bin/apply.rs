//! Experiment B, timed: what it costs to bring the changes of a branch to
//! a file on disk, by a diff applied row by row (`forklite_bench::apply`),
//! against writing the whole branch out again.
//!
//! `cargo run --release -p forklite-bench --bin apply [-- <MiB>...]`
//!
//! For each size and each number of changed rows it prints one row of a
//! Markdown table, the medians of nine runs in milliseconds.

use std::path::{Path, PathBuf};
use std::time::{Duration, Instant};

use forklite::rusqlite::Connection;
use forklite::{Db, Error, Options, Snapshot};
use forklite_bench::apply::apply;

const RUNS: usize = 9;

/// About 256 bytes a row with its index entry.
const ROWS_PER_MIB: i64 = 4096;

/// A world of `mib` MiB: one table of entities, and nine small tables
/// beside it that no branch writes.
fn world(mib: i64) -> Result<Snapshot, Error> {
    let db = Db::new(Options::default())?;
    let ((), base) = db.head().apply(|tx| {
        tx.execute_batch(
            "CREATE TABLE entity(id INTEGER PRIMARY KEY, kind TEXT NOT NULL, room INTEGER,
                                 hp INTEGER, state BLOB);
             CREATE INDEX entity_room ON entity(room);",
        )?;
        for other in 0..9 {
            tx.execute_batch(&format!(
                "CREATE TABLE other{other}(id INTEGER PRIMARY KEY, v);
                 INSERT INTO other{other} VALUES (1, 'x');"
            ))?;
        }
        tx.execute(
            "WITH RECURSIVE n(i) AS (SELECT 1 UNION ALL SELECT i + 1 FROM n WHERE i < ?1)
             INSERT INTO entity SELECT i, 'kind' || (i % 16), i % 1024, 100, randomblob(200) FROM n",
            [mib * ROWS_PER_MIB],
        )?;
        Ok(())
    })?;
    Ok(base)
}

/// A branch that changed `rows` rows spread over the table: eight in ten
/// updated, one in ten deleted, as many inserted.
fn branch(base: &Snapshot, rows: i64, mib: i64) -> Result<Snapshot, Error> {
    let all = mib * ROWS_PER_MIB;
    let step = (all / rows).max(1);
    let ((), branch) = base.apply(|tx| {
        tx.execute(
            "UPDATE entity SET hp = hp - 1, room = room + 1, state = randomblob(200)
             WHERE id % ?1 = 0 AND id / ?1 % 10 < 8 AND id <= ?1 * ?2",
            [step, rows],
        )?;
        tx.execute(
            "DELETE FROM entity WHERE id % ?1 = 0 AND id / ?1 % 10 = 8 AND id <= ?1 * ?2",
            [step, rows],
        )?;
        tx.execute(
            "WITH RECURSIVE n(i) AS (SELECT 1 UNION ALL SELECT i + 1 FROM n WHERE i < ?1)
             INSERT INTO entity SELECT ?2 + i, 'new', i, 100, randomblob(200) FROM n",
            [(rows / 10).max(1), all],
        )?;
        Ok(())
    })?;
    Ok(branch)
}

fn median(mut times: Vec<Duration>) -> f64 {
    times.sort();
    times[times.len() / 2].as_secs_f64() * 1000.0
}

fn remove(path: &Path) {
    for end in ["", "-journal"] {
        let mut path = path.to_path_buf().into_os_string();
        path.push(end);
        let _ = std::fs::remove_file(path);
    }
}

fn main() -> Result<(), Box<dyn std::error::Error>> {
    let sizes: Vec<i64> = std::env::args().skip(1).map(|a| a.parse()).collect::<Result<_, _>>()?;
    let sizes = if sizes.is_empty() { vec![10, 100] } else { sizes };
    let dir = std::env::temp_dir();
    let at = |name: &str| -> PathBuf {
        dir.join(format!("forklite-apply-bench-{}-{name}.db", std::process::id()))
    };
    let (base_file, target, whole) = (at("base"), at("target"), at("whole"));

    println!(
        "| size | rows changed | diff | apply to a file | apply to a snapshot | export the whole file |"
    );
    println!("|---|---|---|---|---|---|");
    for mib in sizes {
        let base = world(mib)?;
        base.export_file(&base_file)?;
        for rows in [10, 100, 1_000, 10_000, 100_000] {
            if rows > mib * ROWS_PER_MIB / 2 {
                continue;
            }
            let branch = branch(&base, rows, mib)?;
            let mut times: [Vec<Duration>; 4] = Default::default();
            let mut changed = 0;
            for _ in 0..RUNS {
                let start = Instant::now();
                let diff = base.diff(&branch)?;
                times[0].push(start.elapsed());

                std::fs::copy(&base_file, &target)?;
                let conn = Connection::open(&target)?;
                // The first statement reads the schema, which any use of
                // the file pays once.
                conn.query_row("SELECT count(*) FROM other0", [], |_| Ok(()))?;
                let start = Instant::now();
                let applied = apply(&conn, &diff)?;
                times[1].push(start.elapsed());
                changed = applied.deleted + applied.inserted + applied.updated;
                drop(conn);

                let start = Instant::now();
                let (out, _merged) = base.apply(|tx| Ok(apply(tx, &diff)))?;
                out?;
                times[2].push(start.elapsed());

                remove(&whole);
                let start = Instant::now();
                branch.export_file(&whole)?;
                times[3].push(start.elapsed());
            }
            let [diff, file, snapshot, export] = times.map(median);
            println!(
                "| {mib} MiB | {changed} | {diff:.2} | {file:.2} | {snapshot:.2} | {export:.2} |"
            );
        }
    }
    for path in [&base_file, &target, &whole] {
        remove(path);
    }
    Ok(())
}
