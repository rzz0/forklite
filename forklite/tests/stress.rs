//! Many threads forking, writing, reading and discarding against one shared
//! pool of snapshots. This file holds a single test because the live-object
//! counters it checks at the end are process-wide.
//!
//! Set `FORKLITE_STRESS_SECS` to run for that many seconds instead of a
//! fixed number of iterations.

use std::sync::Mutex;
use std::sync::atomic::{AtomicU64, Ordering};
use std::time::{Duration, Instant};

use forklite::page_table::{live_nodes, live_pages};
use forklite::{Db, Error, Options, Snapshot};

const ROWS: i64 = 4_000;

/// A snapshot with what it must contain: the sum of `v` and the row count.
#[derive(Clone)]
struct Node {
    snapshot: Snapshot,
    sum: i64,
    rows: i64,
}

struct Rng(u64);

impl Rng {
    fn below(&mut self, n: u64) -> u64 {
        self.0 = self.0.wrapping_add(0x9E37_79B9_7F4A_7C15);
        let mut z = self.0;
        z = (z ^ (z >> 30)).wrapping_mul(0xBF58_476D_1CE4_E5B9);
        z = (z ^ (z >> 27)).wrapping_mul(0x94D0_49BB_1331_11EB);
        (z ^ (z >> 31)) % n
    }
}

fn verify(node: &Node, full: bool) {
    let (sum, rows, check) = node
        .snapshot
        .read(|c| {
            let (sum, rows): (i64, i64) =
                c.query_row("SELECT sum(v), count(*) FROM t", [], |r| Ok((r.get(0)?, r.get(1)?)))?;
            let check: String = if full {
                c.query_row("PRAGMA integrity_check", [], |r| r.get(0))?
            } else {
                "ok".to_owned()
            };
            Ok((sum, rows, check))
        })
        .unwrap();
    assert_eq!((sum, rows), (node.sum, node.rows), "a snapshot changed under its owner");
    assert_eq!(check, "ok");
}

/// One random expansion of `parent`, through the pool or a dedicated fork.
fn expand(parent: &Node, rng: &mut Rng) -> Node {
    let delta = rng.below(100) as i64 + 1;
    let id = rng.below(ROWS as u64) as i64;
    let insert = rng.below(4) == 0;
    let (sum, rows) = if insert {
        (parent.sum + delta, parent.rows + 1)
    } else {
        (parent.sum + delta, parent.rows)
    };
    let snapshot = if rng.below(5) == 0 {
        let fork = parent.snapshot.fork().unwrap();
        if insert {
            fork.conn().execute("INSERT INTO t(v, pad) VALUES (?1, 'new')", [delta]).unwrap();
        } else {
            fork.conn().execute("UPDATE t SET v = v + ?1 WHERE id = ?2", [delta, id]).unwrap();
        }
        fork.into_snapshot().unwrap()
    } else {
        parent
            .snapshot
            .apply(|tx| {
                if insert {
                    tx.execute("INSERT INTO t(v, pad) VALUES (?1, 'new')", [delta])
                } else {
                    tx.execute("UPDATE t SET v = v + ?1 WHERE id = ?2", [delta, id])
                }
            })
            .unwrap()
            .1
    };
    Node { snapshot, sum, rows }
}

#[test]
fn threads_fork_write_and_discard_without_interfering() -> Result<(), Error> {
    let threads = std::thread::available_parallelism().map_or(4, |n| n.get());
    let iterations = 1_500;
    let deadline = std::env::var("FORKLITE_STRESS_SECS")
        .ok()
        .and_then(|secs| secs.parse().ok())
        .map(|secs| Instant::now() + Duration::from_secs(secs));
    let expansions = AtomicU64::new(0);
    assert_eq!((live_pages(), live_nodes()), (0, 0));
    {
        let db = Db::new(Options { pool_size: threads / 2, ..Options::default() })?;
        let (_, base) = db.head().apply(|tx| {
            tx.execute_batch("CREATE TABLE t(id INTEGER PRIMARY KEY, v INTEGER, pad TEXT);")?;
            let mut insert = tx.prepare("INSERT INTO t VALUES (?1, 0, ?2)")?;
            for id in 0..ROWS {
                insert.execute((id, "s".repeat(200)))?;
            }
            Ok(())
        })?;
        db.promote(&base);
        let loaded = live_pages();
        let shared = Mutex::new(vec![Node { snapshot: base, sum: 0, rows: ROWS }]);

        std::thread::scope(|scope| {
            for worker in 0..threads {
                let (db, shared, expansions) = (&db, &shared, &expansions);
                scope.spawn(move || {
                    let mut rng = Rng(worker as u64 + 1);
                    for n in 0u64.. {
                        let more = match deadline {
                            Some(deadline) => Instant::now() < deadline,
                            None => n < iterations,
                        };
                        if !more {
                            break;
                        }
                        expansions.fetch_add(1, Ordering::Relaxed);
                        let parent = {
                            let nodes = shared.lock().unwrap();
                            nodes[rng.below(nodes.len() as u64) as usize].clone()
                        };
                        verify(&parent, n % 97 == 0);
                        let child = expand(&parent, &mut rng);
                        // The parent is untouched by its child's write.
                        verify(&parent, false);
                        verify(&child, false);
                        if rng.below(50) == 0 {
                            db.promote(&child.snapshot);
                        }
                        let mut nodes = shared.lock().unwrap();
                        nodes.push(child);
                        while nodes.len() > 64 {
                            let at = rng.below(nodes.len() as u64) as usize;
                            nodes.swap_remove(at);
                        }
                    }
                });
            }
        });

        println!("{threads} threads, {} expansions", expansions.load(Ordering::Relaxed));
        let nodes = shared.into_inner().unwrap();
        for node in &nodes {
            verify(node, true);
        }
        // The head is one of the promoted nodes and is still consistent.
        let rows: i64 =
            db.head().read(|c| c.query_row("SELECT count(*) FROM t", [], |r| r.get(0)))?;
        assert!(rows >= ROWS);
        assert_eq!(db.stats().live_forks, 0);
        assert!(db.stats().pooled_connections <= threads / 2);

        // With every node gone only the head remains, and the idle pool
        // keeps no pages alive.
        drop(nodes);
        let head_only = live_pages();
        assert!(head_only < loaded + 4_000, "head holds {head_only} pages, loaded {loaded}");
    }
    assert_eq!((live_pages(), live_nodes()), (0, 0));
    Ok(())
}
