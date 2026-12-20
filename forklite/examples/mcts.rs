//! Monte Carlo tree search where every tree node owns a database snapshot.
//!
//! Nine jobs run one after another on one machine. A job earns its value
//! only if it finishes by its deadline. Find an order that earns the most.
//!
//! Run with `cargo run --release --example mcts`.

use forklite::rusqlite::{self, Connection};
use forklite::{Db, Error, Options, Snapshot};

const ITERATIONS: usize = 3_000;

struct Node {
    state: Snapshot,
    parent: Option<usize>,
    job: i64,
    children: Vec<usize>,
    untried: Vec<i64>,
    visits: f64,
    total: f64,
}

/// xorshift64: enough randomness for an example, and reproducible.
struct Rng(u64);

impl Rng {
    fn below(&mut self, n: usize) -> usize {
        self.0 ^= self.0 << 13;
        self.0 ^= self.0 >> 7;
        self.0 ^= self.0 << 17;
        (self.0 % n as u64) as usize
    }
}

fn run_job(conn: &Connection, job: i64) -> rusqlite::Result<()> {
    conn.execute("UPDATE clock SET now = now + (SELECT duration FROM job WHERE id = ?1)", [job])?;
    conn.execute("UPDATE job SET done_at = (SELECT now FROM clock) WHERE id = ?1", [job])?;
    Ok(())
}

fn pending(conn: &Connection) -> rusqlite::Result<Vec<i64>> {
    conn.prepare_cached("SELECT id FROM job WHERE done_at IS NULL ORDER BY id")?
        .query_map([], |row| row.get(0))?
        .collect()
}

/// Share of the total value earned by jobs that met their deadline.
fn reward(conn: &Connection) -> rusqlite::Result<f64> {
    conn.query_row(
        "SELECT coalesce(sum(value) FILTER (WHERE done_at <= deadline), 0) * 1.0 / sum(value)
         FROM job",
        [],
        |row| row.get(0),
    )
}

fn main() -> Result<(), Error> {
    let db = Db::new(Options::default())?;
    let (_, start) = db.head().apply(|tx| {
        tx.execute_batch(
            "CREATE TABLE clock(now INTEGER);
             INSERT INTO clock VALUES (0);
             CREATE TABLE job(id INTEGER PRIMARY KEY, duration INTEGER, deadline INTEGER,
                              value INTEGER, done_at INTEGER);
             INSERT INTO job(duration, deadline, value) VALUES
               (4, 6, 5), (2, 4, 3), (6, 20, 8), (3, 9, 4), (5, 12, 6),
               (1, 3, 2), (7, 30, 9), (2, 8, 3), (4, 16, 5);",
        )
    })?;

    let mut rng = Rng(0x9E37_79B9_7F4A_7C15);
    let untried = start.read(pending)?;
    let mut tree = vec![Node {
        state: start,
        parent: None,
        job: 0,
        children: vec![],
        untried,
        visits: 0.0,
        total: 0.0,
    }];

    let mut best: (f64, Vec<i64>) = (-1.0, Vec::new());
    for _ in 0..ITERATIONS {
        // Selection: walk down by UCB1 until a node still has a job to try.
        let mut at = 0;
        while tree[at].untried.is_empty() && !tree[at].children.is_empty() {
            let log_parent = tree[at].visits.ln();
            at = *tree[at]
                .children
                .iter()
                .max_by(|a, b| {
                    let ucb = |n: &Node| n.total / n.visits + 1.4 * (log_parent / n.visits).sqrt();
                    ucb(&tree[**a]).total_cmp(&ucb(&tree[**b]))
                })
                .unwrap();
        }

        // Expansion: the child is a fork of its parent with one more job run.
        if !tree[at].untried.is_empty() {
            let pick = rng.below(tree[at].untried.len());
            let job = tree[at].untried.swap_remove(pick);
            let (untried, state) = tree[at].state.apply(|tx| {
                run_job(tx, job)?;
                pending(tx)
            })?;
            let child = Node {
                state,
                parent: Some(at),
                job,
                children: vec![],
                untried,
                visits: 0.0,
                total: 0.0,
            };
            tree.push(child);
            let child_at = tree.len() - 1;
            tree[at].children.push(child_at);
            at = child_at;
        }

        // Rollout: finish the schedule at random on a throwaway copy.
        // `read` discards whatever the closure writes.
        let mut rest = tree[at].untried.clone();
        let mut tail = Vec::new();
        let score = tree[at].state.read(|conn| {
            while !rest.is_empty() {
                let job = rest.swap_remove(rng.below(rest.len()));
                run_job(conn, job)?;
                tail.push(job);
            }
            reward(conn)
        })?;
        if score > best.0 {
            // Remember the whole schedule: the path to this node, then the rollout.
            let mut order = Vec::new();
            let mut up = at;
            while let Some(parent) = tree[up].parent {
                order.push(tree[up].job);
                up = parent;
            }
            order.reverse();
            order.extend(tail);
            best = (score, order);
        }

        // Backpropagation.
        let mut up = Some(at);
        while let Some(n) = up {
            tree[n].visits += 1.0;
            tree[n].total += score;
            up = tree[n].parent;
        }
    }

    // Replay the best schedule from the start and make it the head.
    let (_, winner) =
        tree[0].state.apply(|tx| best.1.iter().try_for_each(|job| run_job(tx, *job)))?;
    db.promote(&winner);

    let stats = db.stats();
    println!("{} tree nodes, each holding its own version of the database", tree.len());
    println!(
        "live memory: {} pages of 4 KiB and {} tree nodes",
        stats.live_pages, stats.live_nodes
    );
    println!("best order found: {:?}", best.1);
    let earned = db.head().read(reward)?;
    println!("value earned: {:.0}% of the total", earned * 100.0);
    Ok(())
}
