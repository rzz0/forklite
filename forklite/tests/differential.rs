//! Isolation between forks, checked against real deep copies.
//!
//! Every forklite snapshot has a twin: a stock in-memory SQLite database made
//! by copying its parent's twin with the backup API. The same random SQL runs on
//! both. A snapshot must always hold exactly what its twin holds, no matter
//! what happened to any other fork since.

mod common;
mod seeds;

use common::{Dump, Rng, create_table, deep_copy, dump, integrity, run, script};
use forklite::rusqlite::Connection;
use forklite::{Db, Options, Policy, Snapshot};
use seeds::{SEEDS, on_each_seed};

struct Node {
    snapshot: Snapshot,
    twin: Connection,
}

struct Harness {
    seed: u64,
    step: u64,
    /// The database has a policy, which the SQL of `apply` and `read` is
    /// held to and the SQL of a fork is not.
    policed: bool,
    nodes: Vec<Node>,
}

impl Harness {
    fn fail(&self, what: &str) -> ! {
        panic!("seed {} step {}: {what}", self.seed, self.step)
    }

    fn compare(&self, what: &str, actual: &Dump, expected: &Dump) {
        if actual == expected {
            return;
        }
        for (a, e) in actual.iter().zip(expected) {
            if a != e {
                self.fail(&format!(
                    "{what}: {} differs from its twin ({} rows against {})",
                    e.0,
                    a.1.len(),
                    e.1.len()
                ));
            }
        }
        self.fail(&format!("{what}: different set of tables"));
    }

    /// A snapshot equals its twin, through a pooled connection and through
    /// a new one, and passes SQLite's integrity check.
    ///
    /// The check runs on the pooled connection, which is the one that can
    /// hold pages of another snapshot. Under a policy it cannot: a policy
    /// refuses `PRAGMA integrity_check` to the SQL of a pooled call, so the
    /// check runs on the new connection, which has no policy.
    fn verify(&self, at: usize) {
        let node = &self.nodes[at];
        let expected = dump(&node.twin).unwrap();
        let (pooled, check) = if self.policed {
            (node.snapshot.read(dump).unwrap(), None)
        } else {
            let (pooled, check) = node.snapshot.read(|c| Ok((dump(c)?, integrity(c)?))).unwrap();
            (pooled, Some(check))
        };
        self.compare(&format!("node {at}, pooled read"), &pooled, &expected);
        let fork = node.snapshot.fork().unwrap();
        let check = check.unwrap_or_else(|| integrity(fork.conn()).unwrap());
        if check != "ok" {
            self.fail(&format!("node {at}: integrity_check says {check}"));
        }
        self.compare(&format!("node {at}, new connection"), &dump(fork.conn()).unwrap(), &expected);
    }

    fn verify_all(&self) {
        for at in 0..self.nodes.len() {
            self.verify(at);
        }
    }

    fn same_outcome(&self, what: &str, ours: &[bool], twin: &[bool], script: &[String]) {
        if let Some(at) = ours.iter().zip(twin).position(|(a, b)| a != b) {
            self.fail(&format!(
                "{what}: `{}` {} here but {} on the twin",
                script[at],
                if ours[at] { "succeeded" } else { "failed" },
                if twin[at] { "succeeded" } else { "failed" },
            ));
        }
    }

    /// `Snapshot::apply`: one transaction on a pooled connection.
    fn apply(&mut self, parent: usize, rng: &mut Rng) {
        let work = script(rng);
        let twin = deep_copy(&self.nodes[parent].twin);
        twin.execute_batch("BEGIN").unwrap();
        let expected = run(&twin, &work);
        twin.execute_batch("COMMIT").unwrap();
        let (outcome, snapshot) =
            self.nodes[parent].snapshot.apply(|tx| Ok(run(tx, &work))).unwrap();
        self.same_outcome("apply", &outcome, &expected, &work);
        self.nodes.push(Node { snapshot, twin });
        self.verify(self.nodes.len() - 1);
    }

    /// A failing `apply` and a writing `read` keep nothing.
    fn discarded_work(&mut self, parent: usize, rng: &mut Rng) {
        let work = script(rng);
        let snapshot = &self.nodes[parent].snapshot;
        if rng.chance(50) {
            let failed = snapshot.apply(|tx| {
                run(tx, &work);
                tx.execute_batch("SELECT * FROM no_such_table")
            });
            assert!(failed.is_err());
        } else {
            snapshot.read(|c| Ok(run(c, &work))).unwrap();
        }
        self.verify(parent);
    }

    /// `Snapshot::fork`: a dedicated connection in autocommit mode, with
    /// explicit transactions, a snapshot in the middle and a child fork.
    fn fork(&mut self, parent: usize, rng: &mut Rng) {
        let fork = self.nodes[parent].snapshot.fork().unwrap();
        let twin = deep_copy(&self.nodes[parent].twin);
        let mut taken = Vec::new();
        for _ in 0..1 + rng.below(3) {
            let work = script(rng);
            let wrap = match rng.below(10) {
                0..=3 => None,
                4..=6 => Some("COMMIT"),
                _ => Some("ROLLBACK"),
            };
            if wrap.is_some() {
                fork.conn().execute_batch("BEGIN").unwrap();
                twin.execute_batch("BEGIN").unwrap();
            }
            let (ours, theirs) = (run(fork.conn(), &work), run(&twin, &work));
            self.same_outcome("fork", &ours, &theirs, &work);
            if let Some(end) = wrap {
                fork.conn().execute_batch(end).unwrap();
                twin.execute_batch(end).unwrap();
            }
            if rng.chance(10) {
                fork.conn().execute_batch("VACUUM").unwrap();
                twin.execute_batch("VACUUM").unwrap();
            }
            // Freeze here and keep writing: the snapshot must not move.
            self.nodes.push(Node { snapshot: fork.snapshot().unwrap(), twin: deep_copy(&twin) });
            taken.push(self.nodes.len() - 1);
            if rng.chance(30) {
                let child = fork.fork().unwrap();
                let child_twin = deep_copy(&twin);
                let work = script(rng);
                let (ours, theirs) = (run(child.conn(), &work), run(&child_twin, &work));
                self.same_outcome("child fork", &ours, &theirs, &work);
                self.nodes
                    .push(Node { snapshot: child.into_snapshot().unwrap(), twin: child_twin });
                taken.push(self.nodes.len() - 1);
            }
        }
        // Leave a transaction open and drop the fork with it.
        if rng.chance(40) {
            fork.conn().execute_batch("BEGIN").unwrap();
            run(fork.conn(), &script(rng));
        }
        drop(fork);
        for at in taken {
            self.verify(at);
        }
        self.verify(parent);
    }

    fn discard(&mut self, rng: &mut Rng) {
        // Node 0 is the root and stays.
        if self.nodes.len() > 1 {
            let at = 1 + rng.below(self.nodes.len() as u64 - 1) as usize;
            self.nodes.swap_remove(at);
        }
    }
}

/// Builds a random tree of forks over a root of about `rows` rows per table
/// and checks every live node against its twin.
fn explore(seed: u64, opts: Options, rows: u64, steps: u64, max_nodes: usize) {
    let mut rng = Rng(seed);
    let policed = opts.policy != Policy::Trusted;
    let db = Db::new(opts).unwrap();
    let twin = Connection::open_in_memory().unwrap();
    let mut setup = Vec::new();
    for t in 0..3 {
        setup.push(create_table(t));
        setup.push(format!("CREATE INDEX i{t}_k ON t{t}(k)"));
        for id in 1..=rows {
            setup.push(format!(
                "INSERT INTO t{t} VALUES ({id}, {}, {}, {}, hex(zeroblob({})))",
                id % 50,
                id * 7 + t,
                rng.below(1_000),
                rng.below(160)
            ));
        }
    }
    twin.execute_batch("BEGIN").unwrap();
    assert!(run(&twin, &setup).iter().all(|ok| *ok));
    twin.execute_batch("COMMIT").unwrap();
    let (loaded, root) = db.head().apply(|tx| Ok(run(tx, &setup))).unwrap();
    assert!(loaded.iter().all(|ok| *ok));
    db.promote(&root);

    let mut h = Harness { seed, step: 0, policed, nodes: vec![Node { snapshot: root, twin }] };
    h.verify(0);
    for step in 1..=steps {
        h.step = step;
        let parent = rng.below(h.nodes.len() as u64) as usize;
        match rng.below(100) {
            0..=49 => h.apply(parent, &mut rng),
            50..=59 => h.discarded_work(parent, &mut rng),
            60..=84 => h.fork(parent, &mut rng),
            _ => h.discard(&mut rng),
        }
        while h.nodes.len() > max_nodes {
            h.discard(&mut rng);
        }
        if step % 20 == 0 {
            h.verify_all();
        }
    }
    h.verify_all();
}

#[test]
fn forks_match_deep_copies_with_a_connection_pool() {
    for seed in 1..=6 {
        explore(
            seed,
            Options { cache_pages: 256, lookaside: true, pool_size: 4, ..Options::default() },
            150,
            160,
            24,
        );
    }
}

#[test]
fn forks_match_deep_copies_with_a_pool_of_one() {
    // Every `apply` and `read` reuses the same connection, so each one has
    // to drop the pages cached by the one before.
    for seed in 11..=14 {
        explore(
            seed,
            Options { cache_pages: 256, lookaside: true, pool_size: 1, ..Options::default() },
            150,
            160,
            24,
        );
    }
}

#[test]
fn forks_match_deep_copies_without_a_pool() {
    for seed in 21..=24 {
        explore(
            seed,
            Options { cache_pages: 256, lookaside: false, pool_size: 0, ..Options::default() },
            150,
            160,
            24,
        );
    }
}

#[test]
fn forks_match_deep_copies_when_the_cache_spills() {
    // Eight pages of cache: dirty pages reach the page table in the middle
    // of a transaction, so rollbacks have to restore them from the journal.
    for seed in 31..=34 {
        explore(
            seed,
            Options { cache_pages: 8, lookaside: true, pool_size: 2, ..Options::default() },
            150,
            160,
            24,
        );
    }
}

#[test]
fn forks_match_deep_copies_on_a_multi_level_tree() {
    // Past 2 MiB the page table has more than one level.
    for seed in 41..=42 {
        explore(
            seed,
            Options { cache_pages: 64, lookaside: true, pool_size: 4, ..Options::default() },
            6_000,
            60,
            12,
        );
    }
}

/// Under the preset that allows the most, every statement of the scripts
/// is one the policy allows: tables, indexes and triggers made and dropped,
/// columns added, rows written, savepoints rolled back. So a script does
/// under the policy what it does on the twin, which has none, statement by
/// statement, and every snapshot equals its twin as it does without one.
///
/// What a policy adds to a pooled call is an authorizer that is asked about
/// each statement, a flag that lets the library's own statements through,
/// and settings made once on the connection. None of it may change what a
/// reused connection reads.
#[test]
fn forks_match_deep_copies_under_a_policy() {
    for seed in 51..=56 {
        let (cache_pages, pool_size) = match seed % 3 {
            0 => (256, 4),
            1 => (256, 1),
            _ => (8, 2),
        };
        let opts = Options {
            cache_pages,
            lookaside: true,
            pool_size,
            policy: Policy::DmlDdl,
            ..Options::default()
        };
        explore(seed, opts, 150, 160, 24);
    }
}

/// The long run: 64 seeds of 160 steps each, spread over all cores. Every
/// step runs at least one random script against a fork and its twin. One
/// seed in seven runs again under `Policy::DmlDdl`.
/// Run with `cargo test --test differential -- --ignored`.
///
/// The seeds are 1000 to 1063 unless `FORKLITE_FIRST_SEED` names another
/// first one, which is how a scheduled run covers new ground. The run prints
/// the seeds it takes, a failure names its own, and that number in
/// `FORKLITE_FIRST_SEED` runs it again.
#[test]
#[ignore = "takes minutes; run explicitly"]
fn ten_thousand_random_steps() {
    let first = seeds::first_seed(1_000);
    on_each_seed(first, |seed| {
        let opts = Options {
            cache_pages: if seed.is_multiple_of(3) { 8 } else { 256 },
            lookaside: seed.is_multiple_of(2),
            pool_size: (seed % 5) as usize,
            ..Options::default()
        };
        explore(seed, opts.clone(), 150, 160, 24);
        // One seed in seven runs a second time under a policy, so the
        // seeds a scheduled run takes cover it too. It is a run more and
        // not one in the place of the first: under a policy the integrity
        // check is not made on the pooled connection.
        if seed.is_multiple_of(7) {
            explore(seed, Options { policy: Policy::DmlDdl, ..opts }, 150, 160, 24);
        }
    });
}

/// The long run takes the seeds it says it takes, each once, whatever the
/// first one is: also the largest first seed there is room for, where the
/// seed after the last is the largest number.
#[test]
fn a_long_run_takes_its_64_seeds_and_no_other() {
    for first in [0, 1_000, u64::MAX - SEEDS - 1, u64::MAX - SEEDS] {
        let taken = std::sync::Mutex::new(Vec::new());
        on_each_seed(first, |seed| {
            assert!(seed >= first && seed - first < SEEDS, "seed {seed} in a run from {first}");
            taken.lock().unwrap().push(seed);
        });
        let mut taken = taken.into_inner().unwrap();
        taken.sort_unstable();
        assert_eq!(taken, (first..first + SEEDS).collect::<Vec<_>>());
    }
    // The largest first seed is the last one with a number after its run.
    assert_eq!(seeds::last_seed(1_000), Some(1_063));
    assert_eq!(seeds::last_seed(u64::MAX - SEEDS), Some(u64::MAX - 1));
    assert_eq!(seeds::last_seed(u64::MAX - SEEDS + 1), None);
    assert_eq!(seeds::last_seed(u64::MAX), None);
}
