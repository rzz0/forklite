//! Benchmark driver for forklite and its copy-based baselines.
//!
//! ```text
//! forklite-bench gen <size_mb> <tables>
//! forklite-bench baseline <db>
//! forklite-bench floor <db>
//! forklite-bench fork <db>
//! forklite-bench search <forklite|replay|memcpy|backup|savepoint> <beam|mcts|dfs> <db> <frontier> <expansions>
//! forklite-bench verify <forklite|replay|memcpy> <beam|mcts|dfs> <db> <frontier> <expansions>
//! forklite-bench parallel <db> <threads> <expansions_per_thread>
//! forklite-bench extra <db>
//! ```
//!
//! `FORKLITE_POOL=<n>` sets the connection pool size of the forklite engine;
//! 0 opens a new connection for every expansion.

use std::collections::hash_map::Entry;
use std::collections::{HashMap, VecDeque};
use std::path::Path;
use std::rc::Rc;
use std::time::{Duration, Instant};

use forklite::{Db, Options, Snapshot};
use forklite_bench::{
    CountingAlloc, Rng, Samples, Shape, dataset_path, expand_node, fmt_bytes, fmt_ns, generate,
    live_bytes, planned_writes, point_read, replay_writes, shape_of,
};
use rusqlite::backup::Backup;
use rusqlite::{Connection, MAIN_DB, OpenFlags};

#[global_allocator]
static ALLOC: CountingAlloc = CountingAlloc;

type AnyResult<T> = Result<T, Box<dyn std::error::Error>>;

/// Pragmas every engine applies to a fresh connection, so all pay the same.
const PRAGMAS: &str =
    "PRAGMA journal_mode=MEMORY; PRAGMA synchronous=OFF; PRAGMA temp_store=MEMORY;";

fn main() -> AnyResult<()> {
    let args: Vec<String> = std::env::args().skip(1).collect();
    let arg = |i: usize| -> &str { args.get(i).map(String::as_str).unwrap_or("") };
    match arg(0) {
        "gen" => cmd_gen(arg(1).parse()?, arg(2).parse()?),
        "baseline" => cmd_baseline(Path::new(arg(1))),
        "floor" => cmd_floor(Path::new(arg(1))),
        "fork" => cmd_fork(Path::new(arg(1))),
        "search" => cmd_search(arg(1), arg(2), Path::new(arg(3)), arg(4).parse()?, arg(5).parse()?),
        "verify" => cmd_verify(arg(1), arg(2), Path::new(arg(3)), arg(4).parse()?, arg(5).parse()?),
        "extra" => cmd_extra(Path::new(arg(1))),
        "parallel" => cmd_parallel(Path::new(arg(1)), arg(2).parse()?, arg(3).parse()?),
        _ => {
            eprintln!(
                "usage: forklite-bench <gen|baseline|floor|fork|search|verify|parallel|extra> ..."
            );
            std::process::exit(2);
        }
    }
}

/// Engine options, with the pool size taken from `FORKLITE_POOL` if set.
fn options() -> Options {
    let mut opts = Options::default();
    if let Some(size) = std::env::var("FORKLITE_POOL").ok().and_then(|v| v.parse().ok()) {
        opts.pool_size = size;
    }
    opts
}

fn file_size(path: &Path) -> AnyResult<u64> {
    Ok(std::fs::metadata(path)?.len())
}

/// How many samples a copy-sized operation gets, by database size.
fn copy_samples(bytes: u64) -> usize {
    match bytes >> 20 {
        0..=16 => 300,
        17..=200 => 40,
        _ => 8,
    }
}

fn cmd_gen(size_mb: u64, tables: u64) -> AnyResult<()> {
    let path = dataset_path(size_mb, tables);
    let started = Instant::now();
    let shape = generate(&path, size_mb * 1024 * 1024, tables)?;
    println!(
        "generated {} : {} tables x {} rows, {} in {:.1} s",
        path.display(),
        shape.tables,
        shape.rows,
        fmt_bytes(file_size(&path)? as usize),
        started.elapsed().as_secs_f64()
    );
    Ok(())
}

/// A stock in-memory connection holding a private copy of the file's bytes.
/// It is backed by SQLite's memdb, so `serialize` can hand out its buffer
/// without copying.
fn load_stock(path: &Path) -> AnyResult<Connection> {
    let image = std::fs::read(path)?;
    let mut conn = Connection::open_in_memory()?;
    conn.deserialize_read_exact(MAIN_DB, &image[..], image.len(), false)?;
    conn.execute_batch(PRAGMAS)?;
    Ok(conn)
}

/// Fork by memcpy: borrow the parent's buffer, copy it into a new connection.
fn memcpy_fork(parent: &mut Connection) -> AnyResult<Connection> {
    let mut child = Connection::open_in_memory()?;
    let data = parent.serialize(MAIN_DB)?;
    assert!(
        matches!(data, rusqlite::serialize::Data::Shared(_)),
        "baseline expects a zero-copy serialize so that the fork is exactly one memcpy"
    );
    child.deserialize_read_exact(MAIN_DB, &data[..], data.len(), false)?;
    drop(data);
    child.execute_batch(PRAGMAS)?;
    Ok(child)
}

/// Fork through the SQLite online backup API, memory to memory.
fn backup_fork(parent: &Connection) -> AnyResult<Connection> {
    let mut child = Connection::open_in_memory()?;
    Backup::new(parent, &mut child)?.step(-1)?;
    child.execute_batch(PRAGMAS)?;
    Ok(child)
}

fn cmd_baseline(path: &Path) -> AnyResult<()> {
    let bytes = file_size(path)?;
    let n = copy_samples(bytes);
    let mut root = load_stock(path)?;
    let shape = shape_of(&root)?;
    let mut rng = Rng::new(1);
    println!("# baseline {} ({}, {:?})", path.display(), fmt_bytes(bytes as usize), shape);

    let (mut fork, mut total) = (Samples::default(), Samples::default());
    for _ in 0..n {
        let t0 = Instant::now();
        let child = memcpy_fork(&mut root)?;
        fork.push(t0.elapsed());
        point_read(&child, shape, &mut rng)?;
        total.push(t0.elapsed());
    }
    println!("serialize+deserialize  fork          {}", fork.summary());
    println!("serialize+deserialize  fork+query    {}", total.summary());

    let (mut fork, mut total) = (Samples::default(), Samples::default());
    for _ in 0..n {
        let t0 = Instant::now();
        let child = backup_fork(&root)?;
        fork.push(t0.elapsed());
        point_read(&child, shape, &mut rng)?;
        total.push(t0.elapsed());
    }
    println!("backup API             fork          {}", fork.summary());
    println!("backup API             fork+query    {}", total.summary());

    let copy_path = std::env::temp_dir().join(format!("forklite-copy-{}.db", std::process::id()));
    let (mut fork, mut total) = (Samples::default(), Samples::default());
    for _ in 0..n {
        let t0 = Instant::now();
        std::fs::copy(path, &copy_path)?;
        let child = Connection::open(&copy_path)?;
        child.execute_batch(PRAGMAS)?;
        fork.push(t0.elapsed());
        point_read(&child, shape, &mut rng)?;
        total.push(t0.elapsed());
        drop(child);
    }
    std::fs::remove_file(&copy_path).ok();
    println!("file copy              fork          {}", fork.summary());
    println!("file copy              fork+query    {}", total.summary());

    let mut savepoint = Samples::default();
    for _ in 0..2_000 {
        let t0 = Instant::now();
        root.execute_batch("SAVEPOINT s")?;
        expand_node(&root, shape, &mut rng)?;
        root.execute_batch("ROLLBACK TO s; RELEASE s")?;
        savepoint.push(t0.elapsed());
    }
    println!("SAVEPOINT              expand+rollback {}", savepoint.summary());

    steady_state("stock memdb", &root, shape)?;
    Ok(())
}

/// Reads and single-row write transactions per second on one connection.
fn steady_state(label: &str, conn: &Connection, shape: Shape) -> AnyResult<()> {
    let mut rng = Rng::new(7);
    let reads = 200_000u32;
    let t0 = Instant::now();
    for _ in 0..reads {
        point_read(conn, shape, &mut rng)?;
    }
    let read_rate = reads as f64 / t0.elapsed().as_secs_f64();

    let writes = 50_000u32;
    let t0 = Instant::now();
    for _ in 0..writes {
        let table = rng.below(shape.tables);
        let id = rng.below(shape.rows) as i64 + 1;
        conn.prepare_cached(&format!("UPDATE t{table} SET v = ?1 WHERE id = ?2"))?
            .execute((rng.below(1_000) as i64, id))?;
    }
    let write_rate = writes as f64 / t0.elapsed().as_secs_f64();
    println!(
        "{label:<22} steady state  {read_rate:>10.0} point reads/s  {write_rate:>10.0} update txns/s"
    );
    Ok(())
}

/// Cost of a connection on stock SQLite with no copy at all: a second
/// connection to a shared in-memory database.
fn cmd_floor(path: &Path) -> AnyResult<()> {
    let uri = "file:/forklite_floor?vfs=memdb";
    let mut holder = Connection::open(uri)?;
    {
        let source = Connection::open(path)?;
        Backup::new(&source, &mut holder)?.step(-1)?;
    }
    let shape = shape_of(&holder)?;
    println!("# floor {} ({:?})", path.display(), shape);
    let mut rng = Rng::new(3);
    let (mut open, mut pragmas, mut prepare, mut query, mut total) = (
        Samples::default(),
        Samples::default(),
        Samples::default(),
        Samples::default(),
        Samples::default(),
    );
    for _ in 0..2_000 {
        let table = rng.below(shape.tables);
        let id = rng.below(shape.rows) as i64 + 1;
        let t0 = Instant::now();
        let conn = Connection::open(uri)?;
        let t1 = Instant::now();
        conn.execute_batch(PRAGMAS)?;
        let t2 = Instant::now();
        let mut stmt = conn.prepare(&format!("SELECT v FROM t{table} WHERE id = ?1"))?;
        let t3 = Instant::now();
        stmt.query_row([id], |r| r.get::<_, i64>(0))?;
        let t4 = Instant::now();
        open.push(t1 - t0);
        pragmas.push(t2 - t1);
        prepare.push(t3 - t2);
        query.push(t4 - t3);
        total.push(t4 - t0);
    }
    println!("stock shared memdb     open          {}", open.summary());
    println!("stock shared memdb     pragmas       {}", pragmas.summary());
    println!("stock shared memdb     prepare       {}", prepare.summary());
    println!("stock shared memdb     first query   {}", query.summary());
    println!("stock shared memdb     total         {}", total.summary());
    Ok(())
}

fn cmd_fork(path: &Path) -> AnyResult<()> {
    let bytes = file_size(path)?;
    let before = live_bytes();
    let t0 = Instant::now();
    let db = Db::import_file(path, options())?;
    let import = t0.elapsed();
    let base = db.head();
    let shape = base.read(shape_of)?;
    println!(
        "# forklite {} ({}, {:?}, pool {})",
        path.display(),
        fmt_bytes(bytes as usize),
        shape,
        options().pool_size
    );
    println!(
        "import                 {} , resident {}",
        fmt_ns(import.as_nanos() as u64),
        fmt_bytes(live_bytes() - before)
    );

    // B1: the timer is too coarse for one call, so report a mean.
    let rounds = 1_000_000u32;
    let t0 = Instant::now();
    for _ in 0..rounds {
        std::hint::black_box(db.head());
    }
    println!(
        "snapshot (head)        mean {} per call",
        fmt_ns((t0.elapsed().as_nanos() / rounds as u128) as u64)
    );

    // B2: fork to first query, by phase.
    let mut rng = Rng::new(5);
    let (mut fork, mut prepare, mut query, mut total) =
        (Samples::default(), Samples::default(), Samples::default(), Samples::default());
    for _ in 0..2_000 {
        let table = rng.below(shape.tables);
        let id = rng.below(shape.rows) as i64 + 1;
        let t0 = Instant::now();
        let f = base.fork()?;
        let t1 = Instant::now();
        let mut stmt = f.conn().prepare(&format!("SELECT v FROM t{table} WHERE id = ?1"))?;
        let t2 = Instant::now();
        stmt.query_row([id], |r| r.get::<_, i64>(0))?;
        let t3 = Instant::now();
        fork.push(t1 - t0);
        prepare.push(t2 - t1);
        query.push(t3 - t2);
        total.push(t3 - t0);
    }
    println!("fork (open+pragmas)    {}", fork.summary());
    println!("prepare                {}", prepare.summary());
    println!("first query            {}", query.summary());
    println!("fork to first query    {}", total.summary());

    // B3: fork, one-row update, freeze.
    let mut commit = Samples::default();
    for _ in 0..2_000 {
        let table = rng.below(shape.tables);
        let id = rng.below(shape.rows) as i64 + 1;
        let t0 = Instant::now();
        let f = base.fork()?;
        f.conn().execute(&format!("UPDATE t{table} SET v = 1 WHERE id = ?1"), [id])?;
        std::hint::black_box(f.into_snapshot()?);
        commit.push(t0.elapsed());
    }
    println!("fork to first commit   {}", commit.summary());

    // The unit of the search workload: one node expansion, kept and dropped.
    let (mut expand, mut discard) = (Samples::default(), Samples::default());
    for _ in 0..2_000 {
        let t0 = Instant::now();
        let (_, child) = base.apply(|tx| expand_node(tx, shape, &mut rng))?;
        expand.push(t0.elapsed());
        let t1 = Instant::now();
        drop(child);
        discard.push(t1.elapsed());
    }
    println!("expand node (apply)    {}", expand.summary());
    println!("discard snapshot       {}", discard.summary());

    // One point query on a snapshot, connection attach included.
    let mut read = Samples::default();
    for _ in 0..2_000 {
        let t0 = Instant::now();
        std::hint::black_box(base.read(|c| point_read(c, shape, &mut rng))?);
        read.push(t0.elapsed());
    }
    println!("read one row (read)    {}", read.summary());

    // B6: memory held by 1,000 retained snapshots, by amount written.
    for rows in [1u64, 10, 100, 1_000] {
        // Fewer snapshots for the largest write, to stay inside memory.
        let count = if rows == 1_000 { 100 } else { 1_000 };
        let before = live_bytes();
        let mut kept: Vec<Snapshot> = Vec::with_capacity(count);
        for _ in 0..count {
            let (_, snap) = base.apply(|tx| {
                let table = rng.below(shape.tables);
                let mut stmt = tx.prepare(&format!("UPDATE t{table} SET v = ?1 WHERE id = ?2"))?;
                for _ in 0..rows {
                    stmt.execute((rng.below(1_000) as i64, rng.below(shape.rows) as i64 + 1))?;
                }
                Ok(())
            })?;
            kept.push(snap);
        }
        println!(
            "memory per snapshot    {:>4} random-row update(s): {}",
            rows,
            fmt_bytes((live_bytes() - before) / kept.len())
        );
    }

    // Memory of an open, idle fork (connection included).
    let before = live_bytes();
    let idle: Vec<_> = (0..200).map(|_| base.fork()).collect::<Result<_, _>>()?;
    println!("memory per idle fork   {}", fmt_bytes((live_bytes() - before) / idle.len()));
    drop(idle);

    let f = base.fork()?;
    steady_state("forklite fork", f.conn(), shape)?;
    Ok(())
}

/// A search engine: how a node is represented and how a child is derived.
trait Engine {
    type Node;
    fn root(&mut self) -> AnyResult<Self::Node>;
    fn expand(&mut self, parent: &mut Self::Node, rng: &mut Rng) -> AnyResult<(i64, Self::Node)>;
    /// Runs `f` on the state of `node`. Used by `verify`, outside timed work.
    fn inspect<T>(
        &mut self,
        node: &mut Self::Node,
        f: impl FnOnce(&Connection) -> rusqlite::Result<T>,
    ) -> AnyResult<T>;
}

struct ForkliteEngine {
    db: Db,
    shape: Shape,
}

impl Engine for ForkliteEngine {
    type Node = Snapshot;

    fn root(&mut self) -> AnyResult<Snapshot> {
        Ok(self.db.head())
    }

    fn expand(&mut self, parent: &mut Snapshot, rng: &mut Rng) -> AnyResult<(i64, Snapshot)> {
        let shape = self.shape;
        Ok(parent.apply(|tx| expand_node(tx, shape, rng))?)
    }

    fn inspect<T>(
        &mut self,
        node: &mut Snapshot,
        f: impl FnOnce(&Connection) -> rusqlite::Result<T>,
    ) -> AnyResult<T> {
        Ok(node.read(f)?)
    }
}

struct CopyEngine<'a> {
    path: &'a Path,
    shape: Shape,
    use_backup: bool,
}

impl Engine for CopyEngine<'_> {
    type Node = Connection;

    fn root(&mut self) -> AnyResult<Connection> {
        load_stock(self.path)
    }

    fn expand(&mut self, parent: &mut Connection, rng: &mut Rng) -> AnyResult<(i64, Connection)> {
        let mut child = if self.use_backup { backup_fork(parent)? } else { memcpy_fork(parent)? };
        let tx = child.transaction()?;
        let score = expand_node(&tx, self.shape, rng)?;
        tx.commit()?;
        Ok((score, child))
    }

    fn inspect<T>(
        &mut self,
        node: &mut Connection,
        f: impl FnOnce(&Connection) -> rusqlite::Result<T>,
    ) -> AnyResult<T> {
        Ok(f(node)?)
    }
}

/// One decision on a path: the generator state its expansion started from,
/// which is enough to repeat its writes.
struct Step {
    parent: Option<Rc<Step>>,
    id: u64,
    depth: usize,
    rng: Rng,
}

/// Keeps decisions instead of states. One stock connection holds the only
/// copy of the database, with one savepoint per step of the path it is on.
/// To reach another node it rolls back to the deepest state the two paths
/// share and repeats the writes of the rest. No change is ever committed:
/// the outermost savepoint opens the transaction, and when the search goes
/// back to the root that transaction ends with nothing in it.
struct ReplayEngine {
    conn: Connection,
    shape: Shape,
    /// Step ids of the path the connection is on, root first.
    current: Vec<u64>,
    steps: u64,
    replayed: u64,
    deepest: usize,
    /// A defect for the tests of `verify`: forget the writes of earlier steps.
    #[cfg(test)]
    forgetful: bool,
}

impl ReplayEngine {
    fn new(conn: Connection, shape: Shape) -> Self {
        ReplayEngine {
            conn,
            shape,
            current: Vec::new(),
            steps: 0,
            replayed: 0,
            deepest: 0,
            #[cfg(test)]
            forgetful: false,
        }
    }

    /// Puts the connection in the state of `node` and returns its depth.
    fn seek(&mut self, node: &Option<Rc<Step>>) -> AnyResult<usize> {
        let mut path = Vec::new();
        let mut at = node.as_ref();
        while let Some(step) = at {
            path.push(step);
            at = step.parent.as_ref();
        }
        path.reverse();

        let shared =
            self.current.iter().zip(&path).take_while(|(id, step)| **id == step.id).count();
        if self.current.len() > shared {
            let first = shared + 1;
            self.conn.execute_batch(&format!("ROLLBACK TO s{first}; RELEASE s{first}"))?;
            self.current.truncate(shared);
        }
        for step in &path[shared..] {
            self.conn.execute_batch(&format!("SAVEPOINT s{}", step.depth))?;
            #[cfg(test)]
            let repeat = !self.forgetful;
            #[cfg(not(test))]
            let repeat = true;
            if repeat {
                replay_writes(&self.conn, self.shape, &mut step.rng.clone())?;
            }
            self.current.push(step.id);
            self.replayed += 1;
        }
        Ok(path.len())
    }
}

impl Engine for ReplayEngine {
    type Node = Option<Rc<Step>>;

    fn root(&mut self) -> AnyResult<Self::Node> {
        Ok(None)
    }

    fn expand(&mut self, parent: &mut Self::Node, rng: &mut Rng) -> AnyResult<(i64, Self::Node)> {
        let depth = self.seek(parent)? + 1;
        let seed = rng.clone();
        self.conn.execute_batch(&format!("SAVEPOINT s{depth}"))?;
        let score = expand_node(&self.conn, self.shape, rng)?;
        self.steps += 1;
        self.current.push(self.steps);
        self.deepest = self.deepest.max(depth);
        let child = Step { parent: parent.clone(), id: self.steps, depth, rng: seed };
        Ok((score, Some(Rc::new(child))))
    }

    fn inspect<T>(
        &mut self,
        node: &mut Self::Node,
        f: impl FnOnce(&Connection) -> rusqlite::Result<T>,
    ) -> AnyResult<T> {
        self.seek(node)?;
        Ok(f(&self.conn)?)
    }
}

/// What one expansion wrote, linked to what its ancestors wrote.
struct Trail {
    parent: Option<Rc<Trail>>,
    writes: [(u64, i64, i64); 2],
}

/// Wraps an engine and checks the states it produces against what the
/// workload is known to write. Before every expansion it reads the parent
/// back through the engine: every row an ancestor wrote must hold the value
/// of the last write on the path, and rows that other nodes wrote lately
/// must hold what the database file holds.
struct Checked<'a, E: Engine> {
    engine: E,
    shape: Shape,
    /// The dataset on disk, which no engine writes to.
    file: &'a Connection,
    /// Rows written by the latest expansions, whoever made them.
    recent: VecDeque<(u64, i64)>,
    own_rows: u64,
    other_rows: u64,
    expansions: u64,
}

const RECENT_ROWS: usize = 64;

fn value_of(conn: &Connection, table: u64, id: i64) -> rusqlite::Result<i64> {
    conn.prepare_cached(&format!("SELECT v FROM t{table} WHERE id = ?1"))?
        .query_row([id], |row| row.get(0))
}

impl<'a, E: Engine> Checked<'a, E> {
    fn new(engine: E, shape: Shape, file: &'a Connection) -> Self {
        Checked {
            engine,
            shape,
            file,
            recent: VecDeque::new(),
            own_rows: 0,
            other_rows: 0,
            expansions: 0,
        }
    }
}

impl<E: Engine> Engine for Checked<'_, E> {
    type Node = (E::Node, Option<Rc<Trail>>);

    fn root(&mut self) -> AnyResult<Self::Node> {
        Ok((self.engine.root()?, None))
    }

    fn expand(&mut self, parent: &mut Self::Node, rng: &mut Rng) -> AnyResult<(i64, Self::Node)> {
        // Deepest first, so the last write to a row is the one recorded.
        let mut expected: HashMap<(u64, i64), i64> = HashMap::new();
        let mut at = parent.1.as_ref();
        while let Some(trail) = at {
            for &(table, id, value) in trail.writes.iter().rev() {
                expected.entry((table, id)).or_insert(value);
            }
            at = trail.parent.as_ref();
        }
        let own = expected.len();
        for &(table, id) in &self.recent {
            if let Entry::Vacant(slot) = expected.entry((table, id)) {
                slot.insert(value_of(self.file, table, id)?);
            }
        }

        let rows: Vec<((u64, i64), i64)> = expected.into_iter().collect();
        let found = self.engine.inspect(&mut parent.0, |conn| {
            rows.iter()
                .map(|&((table, id), _)| value_of(conn, table, id))
                .collect::<Result<Vec<_>, _>>()
        })?;
        for (&((table, id), want), got) in rows.iter().zip(found) {
            if want != got {
                return Err(format!(
                    "expansion {}: row {id} of t{table} holds {got}, expected {want}",
                    self.expansions + 1
                )
                .into());
            }
        }
        self.own_rows += own as u64;
        self.other_rows += (rows.len() - own) as u64;
        self.expansions += 1;

        let writes = planned_writes(self.shape, &mut rng.clone());
        let (score, child) = self.engine.expand(&mut parent.0, rng)?;
        for (table, id, _) in writes {
            self.recent.push_back((table, id));
            if self.recent.len() > RECENT_ROWS {
                self.recent.pop_front();
            }
        }
        Ok((score, (child, Some(Rc::new(Trail { parent: parent.1.clone(), writes })))))
    }

    fn inspect<T>(
        &mut self,
        node: &mut Self::Node,
        f: impl FnOnce(&Connection) -> rusqlite::Result<T>,
    ) -> AnyResult<T> {
        self.engine.inspect(&mut node.0, f)
    }
}

struct Run {
    expansions: u64,
    peak_bytes: usize,
    elapsed: Duration,
    /// Sum of all node scores. Two engines that ran the same workload on
    /// the same data print the same value.
    checksum: i64,
}

struct Meter {
    expansions: u64,
    peak_bytes: usize,
    started: Instant,
    checksum: i64,
}

impl Meter {
    fn new() -> Self {
        Meter { expansions: 0, peak_bytes: live_bytes(), started: Instant::now(), checksum: 0 }
    }

    fn tick(&mut self, score: i64) {
        self.expansions += 1;
        self.checksum = self.checksum.wrapping_add(score);
        self.peak_bytes = self.peak_bytes.max(live_bytes());
    }

    fn finish(self) -> Run {
        Run {
            expansions: self.expansions,
            peak_bytes: self.peak_bytes,
            elapsed: self.started.elapsed(),
            checksum: self.checksum,
        }
    }
}

/// Beam search: every node of the frontier gets `BRANCH` children and the
/// best `width` children become the next frontier.
fn beam<E: Engine>(engine: &mut E, width: usize, expansions: u64) -> AnyResult<Run> {
    const BRANCH: u64 = 4;
    let mut rng = Rng::new(11);
    let mut frontier = vec![engine.root()?];
    let mut meter = Meter::new();
    while meter.expansions < expansions {
        let mut next: Vec<(i64, E::Node)> = Vec::with_capacity(width);
        for parent in &mut frontier {
            for _ in 0..BRANCH {
                let (score, child) = engine.expand(parent, &mut rng)?;
                if next.len() < width {
                    next.push((score, child));
                } else {
                    let worst = (0..next.len()).min_by_key(|&i| next[i].0).unwrap();
                    if score > next[worst].0 {
                        next[worst] = (score, child);
                    }
                }
                meter.tick(score);
            }
        }
        frontier = next.into_iter().map(|(_, node)| node).collect();
    }
    Ok(meter.finish())
}

/// MCTS-shaped: expand a random live node, keep the child, evict a random
/// node once the frontier is full.
fn mcts<E: Engine>(engine: &mut E, frontier_cap: usize, expansions: u64) -> AnyResult<Run> {
    let mut rng = Rng::new(13);
    let mut nodes = vec![engine.root()?];
    let mut meter = Meter::new();
    while meter.expansions < expansions {
        let pick = rng.below(nodes.len() as u64) as usize;
        let (score, child) = engine.expand(&mut nodes[pick], &mut rng)?;
        nodes.push(child);
        if nodes.len() > frontier_cap {
            let evict = rng.below(nodes.len() as u64) as usize;
            nodes.swap_remove(evict);
        }
        meter.tick(score);
    }
    Ok(meter.finish())
}

/// Depth-first with backtracking: only the current path is alive.
fn dfs<E: Engine>(
    engine: &mut E,
    node: &mut E::Node,
    depth: u32,
    rng: &mut Rng,
    meter: &mut Meter,
) -> AnyResult<()> {
    const BRANCH: u32 = 4;
    for _ in 0..BRANCH {
        let (score, mut child) = engine.expand(node, rng)?;
        meter.tick(score);
        if depth > 1 {
            dfs(engine, &mut child, depth - 1, rng, meter)?;
        }
    }
    Ok(())
}

/// The same depth-first walk on one stock connection using savepoints.
fn dfs_savepoint(
    conn: &Connection,
    shape: Shape,
    depth: u32,
    rng: &mut Rng,
    meter: &mut Meter,
) -> AnyResult<()> {
    const BRANCH: u32 = 4;
    for _ in 0..BRANCH {
        conn.execute_batch("SAVEPOINT node")?;
        let score = expand_node(conn, shape, rng)?;
        meter.tick(score);
        if depth > 1 {
            dfs_savepoint(conn, shape, depth - 1, rng, meter)?;
        }
        conn.execute_batch("ROLLBACK TO node; RELEASE node")?;
    }
    Ok(())
}

const DFS_DEPTH: u32 = 5;

fn run_shape<E: Engine>(
    engine: &mut E,
    shape: &str,
    frontier: usize,
    expansions: u64,
) -> AnyResult<Run> {
    match shape {
        "beam" => beam(engine, frontier, expansions),
        "mcts" => mcts(engine, frontier, expansions),
        "dfs" => {
            let mut root = engine.root()?;
            let mut meter = Meter::new();
            dfs(engine, &mut root, DFS_DEPTH, &mut Rng::new(17), &mut meter)?;
            Ok(meter.finish())
        }
        other => Err(format!("unknown shape {other}").into()),
    }
}

fn cmd_search(
    engine: &str,
    shape_name: &str,
    path: &Path,
    frontier: usize,
    expansions: u64,
) -> AnyResult<()> {
    let bytes = file_size(path)?;
    let idle = live_bytes();
    let mut replay = None;
    let (run, loaded) = match engine {
        "forklite" => {
            let db = Db::import_file(path, options())?;
            let shape = db.head().read(shape_of)?;
            let loaded = live_bytes() - idle;
            let mut engine = ForkliteEngine { db, shape };
            (run_shape(&mut engine, shape_name, frontier, expansions)?, loaded)
        }
        "memcpy" | "backup" => {
            let shape = shape_of(&Connection::open(path)?)?;
            let mut engine = CopyEngine { path, shape, use_backup: engine == "backup" };
            (run_shape(&mut engine, shape_name, frontier, expansions)?, bytes as usize)
        }
        "replay" => {
            let conn = load_stock(path)?;
            let shape = shape_of(&conn)?;
            let mut engine = ReplayEngine::new(conn, shape);
            let run = run_shape(&mut engine, shape_name, frontier, expansions)?;
            replay = Some((engine.replayed, engine.deepest));
            (run, bytes as usize)
        }
        "savepoint" => {
            if shape_name != "dfs" {
                return Err("savepoints can only express the dfs shape".into());
            }
            let conn = load_stock(path)?;
            let shape = shape_of(&conn)?;
            let mut meter = Meter::new();
            dfs_savepoint(&conn, shape, DFS_DEPTH, &mut Rng::new(17), &mut meter)?;
            (meter.finish(), bytes as usize)
        }
        other => return Err(format!("unknown engine {other}").into()),
    };
    let pool = if engine == "forklite" {
        format!("  pool {}", options().pool_size)
    } else {
        String::new()
    };
    println!(
        "search {engine:<9} {shape_name:<4} {:<18} frontier {frontier:>5}  {:>6} expansions  {:>9.0} nodes/s  peak {:>10}  (database {}){pool}  checksum {}",
        path.file_name().unwrap().to_string_lossy(),
        run.expansions,
        run.expansions as f64 / run.elapsed.as_secs_f64(),
        fmt_bytes(run.peak_bytes - idle),
        fmt_bytes(loaded),
        run.checksum,
    );
    if let Some((replayed, deepest)) = replay {
        println!(
            "       replay    {shape_name:<4} {:<18} repeated {replayed} earlier steps, {:.1} for each expansion; deepest path {deepest}",
            path.file_name().unwrap().to_string_lossy(),
            replayed as f64 / run.expansions as f64,
        );
    }
    Ok(())
}

/// The dataset on disk, read-only, inside one read transaction for the whole
/// run so that each lookup does not lock the file again.
fn open_file(path: &Path) -> AnyResult<Connection> {
    let file = Connection::open_with_flags(path, OpenFlags::SQLITE_OPEN_READ_ONLY)?;
    file.execute_batch("BEGIN")?;
    Ok(file)
}

/// Runs a search with every state checked against what the workload is known
/// to have written (see [`Checked`]). Not timed; fails on the first row that
/// holds an unexpected value.
fn cmd_verify(
    engine: &str,
    shape_name: &str,
    path: &Path,
    frontier: usize,
    expansions: u64,
) -> AnyResult<()> {
    let file = open_file(path)?;
    let shape = shape_of(&file)?;
    let (run, own, other) = match engine {
        "forklite" => {
            let db = Db::import_file(path, options())?;
            let mut checked = Checked::new(ForkliteEngine { db, shape }, shape, &file);
            let run = run_shape(&mut checked, shape_name, frontier, expansions)?;
            (run, checked.own_rows, checked.other_rows)
        }
        "replay" => {
            let mut checked =
                Checked::new(ReplayEngine::new(load_stock(path)?, shape), shape, &file);
            let run = run_shape(&mut checked, shape_name, frontier, expansions)?;
            (run, checked.own_rows, checked.other_rows)
        }
        "memcpy" => {
            let copies = CopyEngine { path, shape, use_backup: false };
            let mut checked = Checked::new(copies, shape, &file);
            let run = run_shape(&mut checked, shape_name, frontier, expansions)?;
            (run, checked.own_rows, checked.other_rows)
        }
        other => return Err(format!("unknown engine {other}").into()),
    };
    println!(
        "verify {engine:<9} {shape_name:<4} {:<18} frontier {frontier:>5}  {:>6} expansions  {own:>8} rows written by ancestors and {other:>8} written by other nodes read back as expected  checksum {}",
        path.file_name().unwrap().to_string_lossy(),
        run.expansions,
        run.checksum,
    );
    Ok(())
}

/// B9: every thread runs its own MCTS-shaped search (100 live nodes) from
/// the same head, so all of them share the base pages and tree nodes.
fn cmd_parallel(path: &Path, threads: usize, per_thread: u64) -> AnyResult<()> {
    forklite_bench::disable_memory_accounting();
    let db = Db::import_file(path, options())?;
    let base = db.head();
    let shape = base.read(shape_of)?;
    let started = Instant::now();
    std::thread::scope(|scope| {
        for worker in 0..threads {
            let base = base.clone();
            scope.spawn(move || {
                let mut rng = Rng::new(100 + worker as u64);
                let mut nodes = vec![base];
                for _ in 0..per_thread {
                    let pick = rng.below(nodes.len() as u64) as usize;
                    let (_, child) =
                        nodes[pick].apply(|tx| expand_node(tx, shape, &mut rng)).unwrap();
                    nodes.push(child);
                    if nodes.len() > 100 {
                        let evict = rng.below(nodes.len() as u64) as usize;
                        nodes.swap_remove(evict);
                    }
                }
            });
        }
    });
    let elapsed = started.elapsed();
    let total = threads as u64 * per_thread;
    println!(
        "parallel {:<18} pool {:>2}  threads {threads:>2}  {total:>7} expansions  {:>9.0} nodes/s  ({:.0} per thread)",
        path.file_name().unwrap().to_string_lossy(),
        options().pool_size,
        total as f64 / elapsed.as_secs_f64(),
        per_thread as f64 / elapsed.as_secs_f64(),
    );
    Ok(())
}

fn one_row_update(conn: &Connection, shape: Shape, rng: &mut Rng) -> rusqlite::Result<usize> {
    let table = rng.below(shape.tables);
    conn.prepare_cached(&format!("UPDATE t{table} SET v = ?1 WHERE id = ?2"))?
        .execute((rng.below(1_000) as i64, rng.below(shape.rows) as i64 + 1))
}

/// Depth-first walk of a 10-way tree that keeps only the current path.
fn tree_dfs(
    node: &Snapshot,
    depth: u32,
    shape: Shape,
    rng: &mut Rng,
    peak: &mut usize,
) -> AnyResult<u64> {
    let mut expanded = 0;
    for _ in 0..10 {
        let (_, child) = node.apply(|tx| one_row_update(tx, shape, rng))?;
        *peak = (*peak).max(live_bytes());
        expanded += 1;
        if depth > 1 {
            expanded += tree_dfs(&child, depth - 1, shape, rng, peak)?;
        }
    }
    Ok(expanded)
}

/// Times one statement twice on the same connection: cold cache, then warm.
fn scan_twice(conn: &Connection) -> AnyResult<(Duration, Duration)> {
    let run = || -> AnyResult<Duration> {
        let t0 = Instant::now();
        conn.query_row("SELECT count(*), sum(length(payload)) FROM t0", [], |r| {
            r.get::<_, i64>(0)
        })?;
        Ok(t0.elapsed())
    };
    Ok((run()?, run()?))
}

/// The rest of the benchmark plan: B4, B5, B7 (batch), B8 (scan) and B10.
fn cmd_extra(path: &Path) -> AnyResult<()> {
    let db = Db::import_file(path, options())?;
    let base = db.head();
    let shape = base.read(shape_of)?;
    let mut rng = Rng::new(23);
    println!("# extra {} ({:?}, pool {})", path.display(), shape, options().pool_size);

    // B4: a chain of 1,000 versions, each forked from the one before, all kept.
    let before = live_bytes();
    let t0 = Instant::now();
    let mut chain = vec![base.clone()];
    for _ in 0..1_000 {
        let (_, next) = chain.last().unwrap().apply(|tx| one_row_update(tx, shape, &mut rng))?;
        chain.push(next);
    }
    println!(
        "chain of 1000 forks    total {} , memory {}",
        fmt_ns(t0.elapsed().as_nanos() as u64),
        fmt_bytes(live_bytes() - before)
    );
    for (label, at) in [("1", 1usize), ("1000", 1_000)] {
        let mut read = Samples::default();
        for _ in 0..2_000 {
            let t0 = Instant::now();
            std::hint::black_box(chain[at].read(|c| point_read(c, shape, &mut rng))?);
            read.push(t0.elapsed());
        }
        println!("read at chain depth {label:<4} {}", read.summary());
    }
    drop(chain);

    // B5: a tree with branching factor 10 and depth 3, every node alive.
    let before = live_bytes();
    let t0 = Instant::now();
    let mut all = Vec::new();
    let mut level = vec![base.clone()];
    for _ in 0..3 {
        let mut next = Vec::new();
        for parent in &level {
            for _ in 0..10 {
                next.push(parent.apply(|tx| one_row_update(tx, shape, &mut rng))?.1);
            }
        }
        all.append(&mut level);
        level = next;
    }
    all.append(&mut level);
    println!(
        "tree 10x10x10 alive    {} forks, total {} , memory {}",
        all.len() - 1,
        fmt_ns(t0.elapsed().as_nanos() as u64),
        fmt_bytes(live_bytes() - before)
    );
    drop(all);

    // B5: the same tree walked depth-first, discarding on the way back.
    let before = live_bytes();
    let mut peak = before;
    let t0 = Instant::now();
    let expanded = tree_dfs(&base, 3, shape, &mut rng, &mut peak)?;
    println!(
        "tree 10x10x10 dfs      {expanded} forks, total {} , peak memory {}",
        fmt_ns(t0.elapsed().as_nanos() as u64),
        fmt_bytes(peak - before)
    );

    // B7: one transaction that updates many rows.
    let rows = shape.rows.min(10_000) as i64;
    let batch = "UPDATE t0 SET v = v + 1 WHERE id <= ?1";
    let fork = base.fork()?;
    let t0 = Instant::now();
    fork.conn().execute(batch, [rows])?;
    let ours = rows as f64 / t0.elapsed().as_secs_f64();
    let stock = load_stock(path)?;
    stock.execute_batch("PRAGMA cache_size=256")?;
    let t0 = Instant::now();
    stock.execute(batch, [rows])?;
    let theirs = rows as f64 / t0.elapsed().as_secs_f64();
    println!("batch update           forklite {ours:.0} rows/s , stock {theirs:.0} rows/s");
    drop(fork);

    // B8: a full scan of one table, first with a cold cache and then again.
    let fork = base.fork()?;
    let (cold, warm) = scan_twice(fork.conn())?;
    let (stock_cold, stock_warm) = scan_twice(&stock)?;
    println!(
        "full scan of t0        forklite cold {} warm {} , stock cold {} warm {}",
        fmt_ns(cold.as_nanos() as u64),
        fmt_ns(warm.as_nanos() as u64),
        fmt_ns(stock_cold.as_nanos() as u64),
        fmt_ns(stock_warm.as_nanos() as u64)
    );
    drop((fork, stock));

    // B10: discard a snapshot that owns many pages. Updating an indexed
    // column over a range of ids dirties about one page per 20 rows; the count
    // printed is the
    // number of pages the snapshot really owned.
    for (target, samples) in [(10u64, 200), (1_000, 30), (100_000, 3)] {
        let mut discard = Samples::default();
        let mut owned = 0;
        for _ in 0..samples {
            let fork = base.fork()?;
            let mut budget = target * 20;
            for table in 0..shape.tables {
                let take = budget.min(shape.rows);
                fork.conn().execute(
                    &format!("UPDATE t{table} SET v = v + 1 WHERE id <= ?1"),
                    [take as i64],
                )?;
                budget -= take;
                if budget == 0 {
                    break;
                }
            }
            owned = fork.stats().unique_pages;
            let snapshot = fork.into_snapshot()?;
            let t0 = Instant::now();
            drop(snapshot);
            discard.push(t0.elapsed());
        }
        println!("discard {owned:>6} pages   {}", discard.summary());
    }
    Ok(())
}

#[cfg(test)]
mod tests {
    use super::*;

    const SHAPES: [(&str, usize, u64); 3] = [("beam", 12, 400), ("mcts", 40, 400), ("dfs", 0, 0)];

    /// A database small enough that some expansions of every search read a
    /// row an ancestor changed (23 of 404 in the beam below).
    fn small(name: &str) -> std::path::PathBuf {
        let path =
            std::env::temp_dir().join(format!("forklite-bench-{name}-{}.db", std::process::id()));
        generate(&path, 200 * 1024, 2).unwrap();
        path
    }

    /// The three ways of keeping search states read the same scores: their
    /// checksums are equal. On a database this small a few expansions in a
    /// hundred read a row an ancestor changed, enough for a wrong state to
    /// show in the sum; on a large one none does, which is what the state
    /// check below is for.
    #[test]
    fn replay_and_copies_read_the_scores_forklite_reads() {
        let path = small("checksum");
        for (shape_name, frontier, expansions) in SHAPES {
            let db = Db::import_file(&path, Options::default()).unwrap();
            let shape = db.head().read(shape_of).unwrap();
            let mut forklite = ForkliteEngine { db, shape };
            let expected = run_shape(&mut forklite, shape_name, frontier, expansions).unwrap();

            let mut replay = ReplayEngine::new(load_stock(&path).unwrap(), shape);
            let replayed = run_shape(&mut replay, shape_name, frontier, expansions).unwrap();
            assert_eq!(replayed.expansions, expected.expansions, "{shape_name}");
            assert_eq!(replayed.checksum, expected.checksum, "{shape_name}");

            let mut copies = CopyEngine { path: &path, shape, use_backup: false };
            let copied = run_shape(&mut copies, shape_name, frontier, expansions).unwrap();
            assert_eq!(copied.checksum, expected.checksum, "{shape_name}");
        }
        std::fs::remove_file(&path).unwrap();
    }

    /// Every state of every engine holds what its path wrote and nothing
    /// that another path wrote.
    #[test]
    fn every_engine_passes_the_state_check() {
        let path = small("verify");
        let file = open_file(&path).unwrap();
        let shape = shape_of(&file).unwrap();
        for (shape_name, frontier, expansions) in SHAPES {
            let db = Db::import_file(&path, Options::default()).unwrap();
            let mut forklite = Checked::new(ForkliteEngine { db, shape }, shape, &file);
            run_shape(&mut forklite, shape_name, frontier, expansions).unwrap();
            assert!(forklite.own_rows > 0 && forklite.other_rows > 0, "{shape_name}");

            let replay = ReplayEngine::new(load_stock(&path).unwrap(), shape);
            let mut replay = Checked::new(replay, shape, &file);
            run_shape(&mut replay, shape_name, frontier, expansions).unwrap();
            assert_eq!(replay.own_rows, forklite.own_rows, "{shape_name}");

            let copies = CopyEngine { path: &path, shape, use_backup: false };
            let mut copies = Checked::new(copies, shape, &file);
            run_shape(&mut copies, shape_name, frontier, expansions).unwrap();
            assert_eq!(copies.own_rows, forklite.own_rows, "{shape_name}");
        }
        drop(file);
        std::fs::remove_file(&path).unwrap();
    }

    /// The state check notices a replay that forgets earlier writes, on a
    /// beam and on an MCTS. A depth-first walk never replays, so it cannot.
    #[test]
    fn the_state_check_catches_a_replay_that_forgets_writes() {
        let path = small("forgetful");
        let file = open_file(&path).unwrap();
        let shape = shape_of(&file).unwrap();
        for (shape_name, frontier, expansions) in &SHAPES[..2] {
            let mut replay = ReplayEngine::new(load_stock(&path).unwrap(), shape);
            replay.forgetful = true;
            let mut checked = Checked::new(replay, shape, &file);
            let outcome = run_shape(&mut checked, shape_name, *frontier, *expansions);
            let message = outcome.err().expect("a forgetful replay must fail").to_string();
            assert!(message.contains("expected"), "{shape_name}: {message}");
        }
        drop(file);
        std::fs::remove_file(&path).unwrap();
    }

    /// The same on the datasets of the recorded runs, with the searches of
    /// `run_replay.sh`. It also reports whether the checksum alone would
    /// have told the forgetful replay from the right one. Run with
    /// `cargo test --release -p forklite-bench -- --ignored --nocapture`.
    #[test]
    #[ignore = "needs the datasets of run_matrix.sh in data/"]
    fn the_state_check_catches_a_forgetful_replay_on_the_recorded_datasets() {
        for name in ["10mb_5t", "100mb_20t", "1000mb_20t"] {
            let path =
                Path::new(env!("CARGO_MANIFEST_DIR")).join("../data").join(format!("{name}.db"));
            let file = open_file(&path).unwrap();
            let shape = shape_of(&file).unwrap();
            for (shape_name, frontier, expansions) in
                [("beam", 100, 20_000), ("mcts", 1000, 20_000)]
            {
                let mut right = ReplayEngine::new(load_stock(&path).unwrap(), shape);
                let right = run_shape(&mut right, shape_name, frontier, expansions).unwrap();

                let mut forgetful = ReplayEngine::new(load_stock(&path).unwrap(), shape);
                forgetful.forgetful = true;
                let wrong = run_shape(&mut forgetful, shape_name, frontier, expansions).unwrap();

                let mut forgetful = ReplayEngine::new(load_stock(&path).unwrap(), shape);
                forgetful.forgetful = true;
                let mut checked = Checked::new(forgetful, shape, &file);
                let outcome = run_shape(&mut checked, shape_name, frontier, expansions);
                let message = outcome.err().expect("a forgetful replay must fail").to_string();
                println!(
                    "{name:<11} {shape_name:<4} checksum {} with the defect, {} without: {}; state check: {message}",
                    wrong.checksum,
                    right.checksum,
                    if wrong.checksum == right.checksum { "the same" } else { "different" },
                );
            }
        }
    }
}
