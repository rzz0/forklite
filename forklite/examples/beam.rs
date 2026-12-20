//! Beam search where every candidate state is a database snapshot.
//!
//! Nine sites hold stock and each should end with ten units. A move takes
//! surplus from one site to a site that is short, and costs its distance.
//! Find a good plan of at most six moves.
//!
//! Run with `cargo run --release --example beam`.

use forklite::rusqlite::{self, Connection};
use forklite::{Db, Error, Options, Snapshot};

const WIDTH: usize = 20;
const DEPTH: usize = 6;

/// Lower is better: units in the wrong place, plus what the moves cost.
fn cost(conn: &Connection) -> rusqlite::Result<i64> {
    conn.query_row(
        "SELECT (SELECT 4 * sum(abs(qty - target)) FROM stock)
              + (SELECT coalesce(sum(units * abs(src - dst)), 0) FROM move)",
        [],
        |row| row.get(0),
    )
}

/// Every (surplus site, short site) pair.
fn candidates(conn: &Connection) -> rusqlite::Result<Vec<(i64, i64)>> {
    conn.prepare_cached(
        "SELECT a.site, b.site FROM stock a, stock b
         WHERE a.qty > a.target AND b.qty < b.target",
    )?
    .query_map([], |row| Ok((row.get(0)?, row.get(1)?)))?
    .collect()
}

/// Moves as much as both sites can use and returns the new cost.
fn transfer(conn: &Connection, src: i64, dst: i64) -> rusqlite::Result<i64> {
    let units: i64 = conn.query_row(
        "SELECT min(a.qty - a.target, b.target - b.qty)
         FROM stock a, stock b WHERE a.site = ?1 AND b.site = ?2",
        [src, dst],
        |row| row.get(0),
    )?;
    conn.execute("UPDATE stock SET qty = qty - ?2 WHERE site = ?1", [src, units])?;
    conn.execute("UPDATE stock SET qty = qty + ?2 WHERE site = ?1", [dst, units])?;
    conn.execute("INSERT INTO move(src, dst, units) VALUES (?1, ?2, ?3)", [src, dst, units])?;
    cost(conn)
}

fn main() -> Result<(), Error> {
    let db = Db::new(Options::default())?;
    let (_, start) = db.head().apply(|tx| {
        tx.execute_batch(
            "CREATE TABLE stock(site INTEGER PRIMARY KEY, qty INTEGER, target INTEGER);
             CREATE TABLE move(n INTEGER PRIMARY KEY, src INTEGER, dst INTEGER, units INTEGER);",
        )?;
        for (site, qty) in [30, 2, 9, 0, 14, 1, 25, 3, 6].into_iter().enumerate() {
            tx.execute("INSERT INTO stock VALUES (?1, ?2, 10)", [site as i64, qty])?;
        }
        Ok(())
    })?;
    db.promote(&start);

    let mut best: (i64, Snapshot) = (start.read(cost)?, start);
    println!("start: cost {}", best.0);
    let mut beam = vec![best.clone()];
    let mut expanded = 0;
    for depth in 1..=DEPTH {
        let mut children = Vec::new();
        for (_, state) in &beam {
            for (src, dst) in state.read(candidates)? {
                // A child is a private copy of its parent, changed and
                // scored in one transaction. The parent is untouched.
                children.push(state.apply(|tx| transfer(tx, src, dst))?);
                expanded += 1;
            }
        }
        if children.is_empty() {
            break;
        }
        children.sort_by_key(|(cost, _)| *cost);
        // Dropping a snapshot is the whole cost of discarding a state.
        children.truncate(WIDTH);
        println!("depth {depth}: best cost {}, kept {} states", children[0].0, children.len());
        if children[0].0 < best.0 {
            best = children[0].clone();
        }
        beam = children;
    }

    // The winner becomes the database everyone else sees.
    db.promote(&best.1);
    println!("\nexpanded {expanded} states; plan with cost {}:", best.0);
    db.head().read(|conn| {
        let mut plan = conn.prepare("SELECT src, dst, units FROM move ORDER BY n")?;
        let mut rows = plan.query([])?;
        while let Some(row) = rows.next()? {
            let (src, dst, units): (i64, i64, i64) = (row.get(0)?, row.get(1)?, row.get(2)?);
            println!("  move {units:>2} units from site {src} to site {dst}");
        }
        Ok(())
    })
}
