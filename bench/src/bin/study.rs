//! Experiments behind docs/benchmarks.md, from "Where the time of one step goes" on.
//!
//! Every experiment prints tab-separated `key=value` rows that start with
//! `ROW`; bench/study/analyze.py reads them.
//! Cells are run in a shuffled order inside each round, so that drift in
//! the machine's load spreads over all of them.
//!
//! ```text
//! study info
//! study schema <rounds>
//! study schema-stat <rounds>
//! study reset <db> <rounds>
//! study decompose <db> <rounds> <block>
//! study ddl <db> <rounds> <expansions>
//! study pool <db> <rounds> <expansions-per-thread>
//! study breakeven <db> <rounds>
//! study work <db> <rounds>
//! study stmtcache <db> <rounds> <expansions>
//! ```
//!
//! Build with `--features probe` to get the per-phase timers of
//! `forklite::probe`; without it the phase columns are zero.

use std::hint::black_box;
use std::sync::Arc;
use std::time::{Duration, Instant};

use forklite::probe::{self, ALL, PHASES};
use forklite::rusqlite::{self, Connection, MAIN_DB};
use forklite::{CacheReset, Db, Experiment, Options, SchemaIdentity, Snapshot};
use forklite_bench::{Rng, Shape, disable_memory_accounting, expand_node, point_read, shape_of};

const PROBED: bool = cfg!(feature = "probe");

// ---------------------------------------------------------------------------
// Variants, sampling, output
// ---------------------------------------------------------------------------

/// Library configurations under study. `fcntl` is the library default;
/// `reuse`, the forged read, was the default up to 0.1.1.
fn options(variant: &str, pool_size: usize, statement_cache: usize) -> Options {
    use CacheReset::{Counter, FileControl};
    let (pool_size, cache_reset, schema_identity) = match variant {
        "new" => (0, Counter, SchemaIdentity::Lineage),
        "reuse" => (pool_size, Counter, SchemaIdentity::Lineage),
        "fcntl" => (pool_size, FileControl, SchemaIdentity::Lineage),
        "reload" => (pool_size, FileControl, SchemaIdentity::AlwaysReload),
        "lineage-reload" => (pool_size, FileControl, SchemaIdentity::LineageReload),
        "hash" => (pool_size, FileControl, SchemaIdentity::ContentHash),
        "unique-checked" => (pool_size, FileControl, SchemaIdentity::UniqueCookieChecked),
        other => panic!("unknown variant {other}"),
    };
    Options {
        pool_size,
        on_connect: Some(Arc::new(move |conn: &Connection| {
            conn.set_prepared_statement_cache_capacity(statement_cache);
            Ok(())
        })),
        experiment: Experiment { cache_reset, schema_identity },
        ..Options::default()
    }
}

fn nanos(since: Instant) -> u64 {
    since.elapsed().as_nanos() as u64
}

/// Runs `op` until `budget` is spent, at least `min` and at most `max`
/// times, after `warm` unrecorded runs. `op` returns its own duration, so
/// that it can leave setup out.
fn sample(
    warm: usize,
    budget: Duration,
    min: usize,
    max: usize,
    mut op: impl FnMut() -> u64,
) -> Vec<u64> {
    for _ in 0..warm {
        op();
    }
    let mut out = Vec::with_capacity(min);
    let started = Instant::now();
    while out.len() < max && (out.len() < min || started.elapsed() < budget) {
        out.push(op());
    }
    out
}

fn percentile(sorted: &[u64], p: f64) -> u64 {
    let at = ((sorted.len() - 1) as f64 * p).round() as usize;
    sorted[at]
}

/// Summary fields of a set of durations.
fn summary(samples: &mut [u64]) -> String {
    samples.sort_unstable();
    let mean = samples.iter().sum::<u64>() as f64 / samples.len() as f64;
    format!(
        "n={}\tp50={}\tmean={:.0}\tp95={}\tp99={}\tp999={}\tmin={}\tmax={}",
        samples.len(),
        percentile(samples, 0.50),
        mean,
        percentile(samples, 0.95),
        percentile(samples, 0.99),
        percentile(samples, 0.999),
        samples[0],
        samples[samples.len() - 1],
    )
}

fn shuffle<T>(items: &mut [T], rng: &mut Rng) {
    for i in (1..items.len()).rev() {
        items.swap(i, rng.below(i as u64 + 1) as usize);
    }
}

fn phase_fields(nanos: &[u64; PHASES], calls: &[u64; PHASES], per: u64) -> String {
    ALL.iter()
        .map(|phase| {
            let at = *phase as usize;
            format!(
                "ns_{phase:?}={:.1}\tcalls_{phase:?}={:.3}",
                nanos[at] as f64 / per as f64,
                calls[at] as f64 / per as f64
            )
        })
        .collect::<Vec<_>>()
        .join("\t")
}

/// A search frontier of bounded size: pick a random live node, expand it,
/// keep the child, evict a random node when over the cap.
struct Frontier {
    nodes: Vec<Snapshot>,
    cap: usize,
}

impl Frontier {
    fn new(root: Snapshot, cap: usize) -> Frontier {
        Frontier { nodes: vec![root], cap }
    }

    fn pick(&self, rng: &mut Rng) -> Snapshot {
        self.nodes[rng.below(self.nodes.len() as u64) as usize].clone()
    }

    /// Returns the evicted node, if any, so that the caller can time its
    /// release.
    fn keep(&mut self, child: Snapshot, rng: &mut Rng) -> Option<Snapshot> {
        self.nodes.push(child);
        if self.nodes.len() > self.cap {
            let evict = rng.below(self.nodes.len() as u64) as usize;
            return Some(self.nodes.swap_remove(evict));
        }
        None
    }
}

fn load(path: &str) -> (Vec<u8>, Shape) {
    let image = std::fs::read(path).unwrap_or_else(|e| panic!("cannot read {path}: {e}"));
    let conn = Connection::open(path).expect("open dataset");
    let shape = shape_of(&conn).expect("dataset shape");
    (image, shape)
}

fn file_name(path: &str) -> &str {
    path.rsplit(['/', '\\']).next().unwrap_or(path)
}

// ---------------------------------------------------------------------------
// schema: cost against schema complexity
// ---------------------------------------------------------------------------

#[derive(Clone, Copy)]
struct SchemaSpec {
    tables: u32,
    /// Columns per table, `id` and `v` included.
    columns: u32,
    /// Indexes per table.
    indexes: u32,
    /// One view per table.
    views: bool,
    /// One trigger per table.
    triggers: bool,
    /// One foreign key per table.
    foreign_keys: bool,
    rows: u32,
    /// 0: no statistics. 1: `ANALYZE`. 2: `ANALYZE`, then the samples of
    /// `sqlite_stat4` deleted, leaving what a build without STAT4 has.
    analyze: u8,
}

const CENTER: SchemaSpec = SchemaSpec {
    tables: 30,
    columns: 4,
    indexes: 0,
    views: false,
    triggers: false,
    foreign_keys: false,
    rows: 200,
    analyze: 0,
};

fn build(spec: SchemaSpec) -> Vec<u8> {
    let mut conn = Connection::open_in_memory().unwrap();
    let mut sql = String::from("BEGIN;");
    let mut inserts = String::new();
    for t in 0..spec.tables {
        let mut columns =
            vec!["id INTEGER PRIMARY KEY".to_owned(), "v INTEGER NOT NULL".to_owned()];
        let mut values = vec!["i".to_owned(), "i % 1000".to_owned()];
        for c in 2..spec.columns {
            if c % 2 == 0 {
                columns.push(format!("c{c} TEXT"));
                values.push("'r' || i".to_owned());
            } else {
                columns.push(format!("c{c} INTEGER"));
                values.push("i * 7".to_owned());
            }
        }
        if spec.foreign_keys {
            columns.push(format!("parent INTEGER REFERENCES t{}(id)", (t + 1) % spec.tables));
            values.push("NULL".to_owned());
        }
        sql += &format!("CREATE TABLE t{t}({});", columns.join(", "));
        for i in 0..spec.indexes {
            let column = match i % (spec.columns - 1).max(1) {
                0 => "v".to_owned(),
                k => format!("c{}", k + 1),
            };
            sql += &format!("CREATE INDEX t{t}_i{i} ON t{t}({column}, id);");
        }
        if spec.views {
            sql += &format!("CREATE VIEW vw{t} AS SELECT id, v FROM t{t} WHERE v > 10;");
        }
        if spec.triggers {
            sql += &format!(
                "CREATE TRIGGER tr{t} AFTER DELETE ON t{t} BEGIN DELETE FROM t{t} WHERE id = -1; END;"
            );
        }
        // Rows go in after every table exists: this build of SQLite
        // enforces foreign keys by default.
        inserts += &format!(
            "WITH RECURSIVE n(i) AS (SELECT 1 UNION ALL SELECT i + 1 FROM n WHERE i < {}) \
             INSERT INTO t{t} SELECT {} FROM n;",
            spec.rows,
            values.join(", ")
        );
    }
    sql += &inserts;
    sql += "COMMIT;";
    if spec.analyze > 0 {
        sql += "ANALYZE;";
    }
    if spec.analyze == 2 {
        sql += "DELETE FROM sqlite_stat4;";
    }
    conn.execute_batch(&sql).unwrap();
    conn.serialize(MAIN_DB).unwrap().to_vec()
}

/// The statistics configurations alone, with and without `sqlite_stat4`.
fn statistics_specs() -> Vec<(String, SchemaSpec)> {
    let mut specs = Vec::new();
    for (tables, indexes) in [(30, 1), (30, 4), (300, 4)] {
        for analyze in [0, 2, 1] {
            specs
                .push(("statistics".to_owned(), SchemaSpec { tables, indexes, analyze, ..CENTER }));
        }
    }
    specs
}

/// Statistics against the number of rows per table: how many samples
/// `ANALYZE` stores per index, and what they cost to load.
fn sample_specs() -> Vec<(String, SchemaSpec)> {
    let mut specs = Vec::new();
    for rows in [20, 200, 2_000, 20_000] {
        for analyze in [0, 1] {
            specs.push((
                "samples".to_owned(),
                SchemaSpec { tables: 30, indexes: 4, rows, analyze, ..CENTER },
            ));
        }
    }
    specs
}

fn cmd_schema(rounds: usize, mode: &str) {
    let statistics_only = mode != "schema";
    let experiment = match mode {
        "schema" => "schema",
        "schema-stat" => "schema_stat",
        _ => "schema_rows",
    };
    let mut specs: Vec<(String, SchemaSpec)> = Vec::new();
    let mut add = |factor: &str, spec: SchemaSpec| specs.push((factor.to_owned(), spec));
    for tables in [1, 3, 10, 30, 100, 300, 1000] {
        add("tables", SchemaSpec { tables, ..CENTER });
    }
    for columns in [2, 16, 64] {
        add("columns", SchemaSpec { columns, ..CENTER });
    }
    for indexes in [1, 4] {
        add("indexes", SchemaSpec { indexes, ..CENTER });
    }
    add("views", SchemaSpec { views: true, ..CENTER });
    add("triggers", SchemaSpec { triggers: true, ..CENTER });
    add("foreign_keys", SchemaSpec { foreign_keys: true, ..CENTER });
    for rows in [20_000, 400_000] {
        add("rows", SchemaSpec { rows, ..CENTER });
    }
    add("analyze", SchemaSpec { indexes: 1, analyze: 1, ..CENTER });
    add("analyze", SchemaSpec { indexes: 4, analyze: 1, ..CENTER });
    add("analyze", SchemaSpec { indexes: 4, analyze: 1, tables: 300, ..CENTER });
    add("analyze", SchemaSpec { indexes: 4, tables: 300, ..CENTER });
    // Everything at once, to test whether the single-factor costs add up.
    add(
        "combined",
        SchemaSpec {
            tables: 100,
            columns: 16,
            indexes: 4,
            views: true,
            triggers: true,
            foreign_keys: true,
            rows: 200,
            analyze: 1,
        },
    );
    if statistics_only {
        specs = if mode == "schema-stat" { statistics_specs() } else { sample_specs() };
    }

    struct Config {
        label: String,
        shape: Shape,
        fresh: Snapshot,
        reload: Snapshot,
        reuse: Snapshot,
        _dbs: [Db; 3],
    }
    let mut configs = Vec::new();
    for (factor, spec) in &specs {
        let image = build(*spec);
        let (objects, schema_bytes): (i64, i64) = {
            let mut conn = Connection::open_in_memory().unwrap();
            conn.deserialize_read_exact(MAIN_DB, &image[..], image.len(), true).unwrap();
            conn.query_row(
                "SELECT count(*), sum(length(coalesce(sql, '')) + length(name) + length(tbl_name)) FROM sqlite_schema",
                [],
                |r| Ok((r.get(0)?, r.get(1)?)),
            )
            .unwrap()
        };
        if statistics_only {
            let mut conn = Connection::open_in_memory().unwrap();
            conn.deserialize_read_exact(MAIN_DB, &image[..], image.len(), true).unwrap();
            let count = |table: &str| -> i64 {
                conn.query_row(&format!("SELECT count(*) FROM {table}"), [], |r| r.get(0))
                    .unwrap_or(0)
            };
            println!(
                "INFO\tstatistics\ttables={}\tindexes={}\trows={}\tanalyze={}\tstat1_rows={}\tstat4_rows={}",
                spec.tables,
                spec.indexes,
                spec.rows,
                spec.analyze,
                count("sqlite_stat1"),
                count("sqlite_stat4")
            );
        }
        let label = format!(
            "factor={factor}\ttables={}\tcolumns={}\tindexes={}\tviews={}\ttriggers={}\tfks={}\trows={}\tanalyze={}\tobjects={objects}\tschema_bytes={schema_bytes}\tdb_bytes={}",
            spec.tables,
            spec.columns,
            spec.indexes,
            u8::from(spec.views),
            u8::from(spec.triggers),
            u8::from(spec.foreign_keys),
            spec.rows,
            spec.analyze,
            image.len()
        );
        let dbs = ["new", "reload", "reuse"]
            .map(|v| Db::import_bytes(&image, options(v, 16, 16)).unwrap());
        configs.push(Config {
            label,
            // One hot table, so that the statement cache always hits and
            // the cost of the schema is not mixed with statement misses.
            shape: Shape { tables: 1, rows: u64::from(spec.rows) },
            fresh: dbs[0].head(),
            reload: dbs[1].head(),
            reuse: dbs[2].head(),
            _dbs: dbs,
        });
    }

    const METRICS: [&str; 9] = [
        "bare_open",
        "open_first",
        "expand_new",
        "expand_reload",
        "expand_reuse",
        "fork_drop",
        "parse_warm",
        "prepare2",
        "sql_only",
    ];
    let mut order_rng = Rng::new(2026);
    for round in 0..rounds {
        let mut cells: Vec<(usize, &str)> =
            (0..configs.len()).flat_map(|c| METRICS.iter().map(move |m| (c, *m))).collect();
        shuffle(&mut cells, &mut order_rng);
        for (at, metric) in cells {
            let config = &configs[at];
            let shape = config.shape;
            let mut rng = Rng::new(7 + round as u64);
            let budget = Duration::from_millis(120);
            let mut samples = match metric {
                "open_first" => sample(3, budget, 20, 3000, || {
                    let t = Instant::now();
                    black_box(config.fresh.read(|c| point_read(c, shape, &mut rng)).unwrap());
                    nanos(t)
                }),
                "expand_new" | "expand_reload" | "expand_reuse" => {
                    let snap = match metric {
                        "expand_new" => &config.fresh,
                        "expand_reload" => &config.reload,
                        _ => &config.reuse,
                    };
                    sample(3, budget, 20, 3000, || {
                        let t = Instant::now();
                        black_box(snap.apply(|tx| expand_node(tx, shape, &mut rng)).unwrap());
                        nanos(t)
                    })
                }
                // Opening and closing a connection to an empty stock
                // in-memory database: no schema, no pragmas, no query.
                "bare_open" => sample(3, budget, 20, 3000, || {
                    let t = Instant::now();
                    drop(black_box(Connection::open_in_memory().unwrap()));
                    nanos(t)
                }),
                "fork_drop" => sample(3, budget, 20, 3000, || {
                    let t = Instant::now();
                    drop(black_box(config.fresh.fork().unwrap()));
                    nanos(t)
                }),
                "parse_warm" => {
                    let fork = config.fresh.fork().unwrap();
                    sample(3, budget, 20, 3000, || {
                        fork.conn().execute_batch("PRAGMA writable_schema=RESET").unwrap();
                        let t = Instant::now();
                        drop(black_box(
                            fork.conn().prepare("SELECT 1 FROM sqlite_schema LIMIT 0").unwrap(),
                        ));
                        nanos(t)
                    })
                }
                "prepare2" => {
                    let fork = config.fresh.fork().unwrap();
                    fork.conn().execute_batch("SELECT 1 FROM sqlite_schema LIMIT 0").unwrap();
                    sample(3, budget, 20, 3000, || {
                        let t = Instant::now();
                        drop(black_box(
                            fork.conn().prepare("SELECT v FROM t0 WHERE id = ?1").unwrap(),
                        ));
                        drop(black_box(
                            fork.conn().prepare("UPDATE t0 SET v = ?1 WHERE id = ?2").unwrap(),
                        ));
                        nanos(t)
                    })
                }
                "sql_only" => {
                    let mut fork = config.fresh.fork().unwrap();
                    sample(3, budget, 20, 3000, || {
                        let t = Instant::now();
                        let tx = fork.conn_mut().transaction().unwrap();
                        black_box(expand_node(&tx, shape, &mut rng).unwrap());
                        tx.commit().unwrap();
                        nanos(t)
                    })
                }
                _ => unreachable!(),
            };
            println!(
                "ROW\texp={experiment}\tround={round}\t{}\tmetric={metric}\t{}",
                config.label,
                summary(&mut samples)
            );
        }
    }
}

// ---------------------------------------------------------------------------
// decompose: where one expansion's time goes
// ---------------------------------------------------------------------------

/// `expand_node` with the statement lookups, the reads and the writes timed
/// apart. Same statements, same random draws.
fn expand_split(
    conn: &Connection,
    shape: Shape,
    rng: &mut Rng,
    parts: &mut [u64; 3],
) -> rusqlite::Result<i64> {
    let table = rng.below(shape.tables);
    let mut score = 0i64;
    let t = Instant::now();
    let mut read = conn.prepare_cached(&format!("SELECT v FROM t{table} WHERE id = ?1"))?;
    let mut write = conn.prepare_cached(&format!("UPDATE t{table} SET v = ?1 WHERE id = ?2"))?;
    parts[0] += nanos(t);
    let t = Instant::now();
    for _ in 0..5 {
        let id = rng.below(shape.rows) as i64 + 1;
        score += read.query_row([id], |r| r.get::<_, i64>(0))?;
    }
    parts[1] += nanos(t);
    let t = Instant::now();
    for _ in 0..2 {
        let id = rng.below(shape.rows) as i64 + 1;
        let value = rng.below(1_000) as i64;
        write.execute([value, id])?;
        score += value;
    }
    parts[2] += nanos(t);
    Ok(score)
}

fn cmd_decompose(path: &str, rounds: usize, block: usize) {
    let (image, shape) = load(path);
    const VARIANTS: [&str; 4] = ["new", "reload", "fcntl", "reuse"];
    let mut state: Vec<(Db, Frontier, Rng, Vec<u64>)> = VARIANTS
        .iter()
        .map(|v| {
            let db = Db::import_bytes(&image, options(v, 16, 16)).unwrap();
            let frontier = Frontier::new(db.head(), 1000);
            (db, frontier, Rng::new(13), Vec::new())
        })
        .collect();
    let mut order_rng = Rng::new(99);
    for round in 0..rounds {
        let mut order: Vec<usize> = (0..VARIANTS.len()).collect();
        shuffle(&mut order, &mut order_rng);
        for at in order {
            let (_db, frontier, rng, all) = &mut state[at];
            // A new connection costs about a thousand times a reused one;
            // keep the blocks comparable in wall time.
            let n = if VARIANTS[at] == "new" { (block / 8).max(50) } else { block };
            let mut parts = [0u64; 3];
            let (mut select, mut discard) = (0u64, 0u64);
            probe::take();
            let started = Instant::now();
            for _ in 0..n {
                let op = Instant::now();
                let t = Instant::now();
                let parent = frontier.pick(rng);
                select += nanos(t);
                let (_, child) =
                    parent.apply(|tx| expand_split(tx, shape, rng, &mut parts)).unwrap();
                let t = Instant::now();
                drop(parent);
                drop(frontier.keep(child, rng));
                discard += nanos(t);
                all.push(nanos(op));
            }
            let wall = nanos(started);
            let (phase_nanos, phase_calls) = probe::take();
            let n = n as u64;
            println!(
                "ROW\texp=decompose\tprobe={}\tdb={}\tround={round}\tvariant={}\tn={n}\twall={:.1}\tselect={:.1}\tdiscard={:.1}\tstmt_lookup={:.1}\treads={:.1}\twrites={:.1}\t{}",
                u8::from(PROBED),
                file_name(path),
                VARIANTS[at],
                wall as f64 / n as f64,
                select as f64 / n as f64,
                discard as f64 / n as f64,
                parts[0] as f64 / n as f64,
                parts[1] as f64 / n as f64,
                parts[2] as f64 / n as f64,
                phase_fields(&phase_nanos, &phase_calls, n)
            );
        }
    }
    for (at, (_, _, _, all)) in state.iter_mut().enumerate() {
        println!(
            "ROW\texp=latency\tprobe={}\tdb={}\tvariant={}\t{}",
            u8::from(PROBED),
            file_name(path),
            VARIANTS[at],
            summary(all)
        );
    }
}

// ---------------------------------------------------------------------------
// ddl: what schema changes do to connection reuse
// ---------------------------------------------------------------------------

/// A small schema change: create one of four side tables, or drop it if it
/// is there. Different branches reach different sets of side tables.
fn toggle_side_table(conn: &Connection, rng: &mut Rng) -> rusqlite::Result<()> {
    let j = rng.below(4);
    if conn.execute_batch(&format!("CREATE TABLE side{j}(a, b)")).is_err() {
        conn.execute_batch(&format!("DROP TABLE side{j}"))?;
    }
    Ok(())
}

fn cmd_ddl(path: &str, rounds: usize, expansions: usize) {
    let (image, shape) = load(path);
    const VARIANTS: [&str; 6] =
        ["new", "reuse", "reload", "lineage-reload", "hash", "unique-checked"];
    // Schema-changing expansions per thousand.
    const RATES: [u64; 6] = [0, 1, 10, 50, 250, 1000];
    let mut order_rng = Rng::new(4242);
    for round in 0..rounds {
        let mut cells: Vec<(&str, u64)> =
            VARIANTS.iter().flat_map(|v| RATES.iter().map(move |r| (*v, *r))).collect();
        shuffle(&mut cells, &mut order_rng);
        for (variant, rate) in cells {
            let db = Db::import_bytes(&image, options(variant, 16, 16)).unwrap();
            let mut frontier = Frontier::new(db.head(), 1000);
            let mut rng = Rng::new(13);
            let n = if variant == "new" { (expansions / 8).max(100) } else { expansions };
            // Fill the frontier first, so that the measured part starts
            // from a spread of schemas.
            let warm = n / 4;
            let mut started = Instant::now();
            for i in 0..warm + n {
                if i == warm {
                    probe::take();
                    started = Instant::now();
                }
                let parent = frontier.pick(&mut rng);
                let (_, child) = parent
                    .apply(|tx| {
                        if rng.below(1000) < rate {
                            toggle_side_table(tx, &mut rng)?;
                        }
                        expand_node(tx, shape, &mut rng)
                    })
                    .unwrap();
                frontier.keep(child, &mut rng);
            }
            let wall = nanos(started);
            let (phase_nanos, phase_calls) = probe::take();
            println!(
                "ROW\texp=ddl\tprobe={}\tdb={}\tround={round}\tvariant={variant}\trate={rate}\tn={n}\tper_op={:.1}\tnodes_per_s={:.0}\t{}",
                u8::from(PROBED),
                file_name(path),
                wall as f64 / n as f64,
                n as f64 / (wall as f64 / 1e9),
                phase_fields(&phase_nanos, &phase_calls, n as u64)
            );
        }
    }
}

// ---------------------------------------------------------------------------
// pool: pool size against threads
// ---------------------------------------------------------------------------

fn cmd_pool(path: &str, rounds: usize, per_thread: usize) {
    let (image, shape) = load(path);
    const POOLS: [usize; 5] = [0, 1, 4, 16, 64];
    const THREADS: [usize; 5] = [1, 2, 4, 6, 12];
    const RATES: [u64; 2] = [0, 50];
    let mut order_rng = Rng::new(777);
    for round in 0..rounds {
        let mut cells = Vec::new();
        for pool in POOLS {
            for threads in THREADS {
                for rate in RATES {
                    cells.push((pool, threads, rate, "reuse"));
                    if rate > 0 && pool > 0 {
                        cells.push((pool, threads, rate, "lineage-reload"));
                    }
                }
            }
        }
        shuffle(&mut cells, &mut order_rng);
        for (pool, threads, rate, variant) in cells {
            let db = Db::import_bytes(&image, options(variant, pool, 16)).unwrap();
            let n = if pool == 0 { (per_thread / 8).max(100) } else { per_thread };
            let started = Instant::now();
            std::thread::scope(|scope| {
                for thread in 0..threads {
                    let db = db.clone();
                    scope.spawn(move || {
                        let mut frontier = Frontier::new(db.head(), 200);
                        let mut rng = Rng::new(1000 + thread as u64);
                        for _ in 0..n {
                            let parent = frontier.pick(&mut rng);
                            let (_, child) = parent
                                .apply(|tx| {
                                    if rng.below(1000) < rate {
                                        toggle_side_table(tx, &mut rng)?;
                                    }
                                    expand_node(tx, shape, &mut rng)
                                })
                                .unwrap();
                            frontier.keep(child, &mut rng);
                        }
                    });
                }
            });
            let wall = nanos(started);
            println!(
                "ROW\texp=pool\tdb={}\tround={round}\tvariant={variant}\tpool={pool}\tthreads={threads}\trate={rate}\tn={}\tnodes_per_s={:.0}",
                file_name(path),
                n * threads,
                (n * threads) as f64 / (wall as f64 / 1e9)
            );
        }
    }
}

// ---------------------------------------------------------------------------
// breakeven: state management against work done outside the database
// ---------------------------------------------------------------------------

/// Stands in for whatever a node costs outside the database.
fn external(duration: Duration, pollute: Option<&mut Vec<u64>>) {
    if duration.is_zero() {
        return;
    }
    let started = Instant::now();
    match pollute {
        // Touch more memory than the caches hold, as real work would.
        Some(buffer) => {
            let mut i = 0usize;
            while started.elapsed() < duration {
                for _ in 0..512 {
                    i = (i + 4099) % buffer.len();
                    buffer[i] = buffer[i].wrapping_add(i as u64);
                }
            }
        }
        None => {
            while started.elapsed() < duration {
                std::hint::spin_loop();
            }
        }
    }
}

fn cmd_breakeven(path: &str, rounds: usize) {
    let (image, shape) = load(path);
    const ENGINES: [&str; 3] = ["reuse", "new", "copy"];
    const EXTERNAL_US: [u64; 6] = [0, 1, 10, 100, 1_000, 10_000];
    let mut buffer = vec![0u64; 2 << 20];
    let mut order_rng = Rng::new(31337);
    for round in 0..rounds {
        let mut cells = Vec::new();
        for engine in ENGINES {
            for us in EXTERNAL_US {
                cells.push((engine, us, false));
                if us >= 100 {
                    cells.push((engine, us, true));
                }
            }
        }
        shuffle(&mut cells, &mut order_rng);
        for (engine, us, pollute) in cells {
            let pause = Duration::from_micros(us);
            let mut rng = Rng::new(13);
            let budget = Duration::from_millis(400);
            let mut samples = if engine == "copy" {
                // A full copy in, a full copy out, as a naive caller of
                // sqlite3_deserialize and sqlite3_serialize would do.
                let mut ring: Vec<Arc<Vec<u8>>> = vec![Arc::new(image.clone())];
                sample(2, budget, 12, 2000, || {
                    let t = Instant::now();
                    let parent = ring[rng.below(ring.len() as u64) as usize].clone();
                    let mut conn = Connection::open_in_memory().unwrap();
                    conn.deserialize_read_exact(MAIN_DB, &parent[..], parent.len(), false).unwrap();
                    let tx = conn.transaction().unwrap();
                    black_box(expand_node(&tx, shape, &mut rng).unwrap());
                    tx.commit().unwrap();
                    let child = Arc::new(conn.serialize(MAIN_DB).unwrap().to_vec());
                    if ring.len() < 4 {
                        ring.push(child);
                    } else {
                        let at = rng.below(4) as usize;
                        ring[at] = child;
                    }
                    external(pause, pollute.then_some(&mut buffer));
                    nanos(t)
                })
            } else {
                let db = Db::import_bytes(&image, options(engine, 16, 16)).unwrap();
                let mut frontier = Frontier::new(db.head(), 100);
                sample(50, budget, 12, 20_000, || {
                    let t = Instant::now();
                    let parent = frontier.pick(&mut rng);
                    let (_, child) = parent.apply(|tx| expand_node(tx, shape, &mut rng)).unwrap();
                    frontier.keep(child, &mut rng);
                    external(pause, pollute.then_some(&mut buffer));
                    nanos(t)
                })
            };
            println!(
                "ROW\texp=breakeven\tdb={}\tround={round}\tengine={engine}\texternal_us={us}\tpollute={}\t{}",
                file_name(path),
                u8::from(pollute),
                summary(&mut samples)
            );
        }
    }
}

// ---------------------------------------------------------------------------
// work: transaction size against what the storage layer costs
// ---------------------------------------------------------------------------

fn work(
    conn: &Connection,
    shape: Shape,
    rng: &mut Rng,
    reads: u64,
    writes: u64,
    scan: u64,
) -> rusqlite::Result<i64> {
    let table = rng.below(shape.tables);
    let mut score = 0i64;
    if reads > 0 {
        let mut read = conn.prepare_cached(&format!("SELECT v FROM t{table} WHERE id = ?1"))?;
        for _ in 0..reads {
            let id = rng.below(shape.rows) as i64 + 1;
            score += read.query_row([id], |r| r.get::<_, i64>(0))?;
        }
    }
    if writes > 0 {
        let mut write =
            conn.prepare_cached(&format!("UPDATE t{table} SET v = ?1 WHERE id = ?2"))?;
        for _ in 0..writes {
            let id = rng.below(shape.rows) as i64 + 1;
            let value = rng.below(1_000) as i64;
            write.execute([value, id])?;
            score += value;
        }
    }
    if scan > 0 {
        let low = rng.below(shape.rows - scan) as i64 + 1;
        let mut range = conn
            .prepare_cached(&format!("SELECT sum(v) FROM t{table} WHERE id BETWEEN ?1 AND ?2"))?;
        score += range.query_row([low, low + scan as i64 - 1], |r| r.get::<_, i64>(0))?;
    }
    Ok(score)
}

/// (reads, writes, rows scanned) of one transaction.
const WORKLOADS: [(u64, u64, u64); 13] = [
    (5, 2, 0),
    (0, 1, 0),
    (0, 4, 0),
    (0, 16, 0),
    (0, 64, 0),
    (0, 256, 0),
    (0, 1024, 0),
    (1, 0, 0),
    (16, 0, 0),
    (256, 0, 0),
    (4096, 0, 0),
    (0, 0, 1_000),
    (0, 0, 20_000),
];

fn cmd_work(path: &str, rounds: usize) {
    let (image, shape) = load(path);
    // Each pass of the cross-system sweep is a process of its own; the
    // script gives every pass another order.
    let order_seed: u64 =
        std::env::var("STUDY_ORDER_SEED").ok().and_then(|s| s.parse().ok()).unwrap_or(55);
    let mut order_rng = Rng::new(order_seed);
    for round in 0..rounds {
        let mut cells: Vec<(&str, (u64, u64, u64))> = ["reuse", "new", "nofork", "stock"]
            .iter()
            .flat_map(|v| WORKLOADS.iter().map(move |w| (*v, *w)))
            .collect();
        shuffle(&mut cells, &mut order_rng);
        for (variant, (reads, writes, scan)) in cells {
            let pooled = if matches!(variant, "nofork" | "stock") { "reuse" } else { variant };
            let db = Db::import_bytes(&image, options(pooled, 16, 64)).unwrap();
            let mut frontier = Frontier::new(db.head(), 100);
            // The baseline with no fork at all: one connection on one
            // writable fork, every transaction committed on top of the last.
            let mut single = db.head().fork().unwrap();
            // The baseline with none of this library: SQLite's own in-memory
            // database holding a copy of the dataset, the same pragmas and
            // statement cache.
            let mut stock = (variant == "stock").then(|| {
                let mut conn = Connection::open_in_memory().unwrap();
                conn.deserialize_read_exact(MAIN_DB, image.as_slice(), image.len(), false).unwrap();
                conn.execute_batch(
                    "PRAGMA journal_mode=MEMORY; PRAGMA synchronous=OFF; PRAGMA temp_store=MEMORY; PRAGMA cache_size=256;",
                )
                .unwrap();
                conn.set_prepared_statement_cache_capacity(64);
                conn
            });
            let mut rng = Rng::new(13);
            let mut op = || {
                let t = Instant::now();
                if let Some(conn) = stock.as_mut() {
                    let tx = conn.transaction().unwrap();
                    black_box(work(&tx, shape, &mut rng, reads, writes, scan).unwrap());
                    tx.commit().unwrap();
                } else if variant == "nofork" {
                    let tx = single.conn_mut().transaction().unwrap();
                    black_box(work(&tx, shape, &mut rng, reads, writes, scan).unwrap());
                    tx.commit().unwrap();
                } else {
                    let parent = frontier.pick(&mut rng);
                    let (_, child) =
                        parent.apply(|tx| work(tx, shape, &mut rng, reads, writes, scan)).unwrap();
                    frontier.keep(child, &mut rng);
                }
                nanos(t)
            };
            for _ in 0..30 {
                op();
            }
            probe::take();
            let mut samples = sample(0, Duration::from_millis(300), 30, 20_000, &mut op);
            let (phase_nanos, phase_calls) = probe::take();
            let n = samples.len() as u64;
            println!(
                "ROW\texp=work\tsystem=forklite-{variant}\tprobe={}\tdb={}\tround={round}\treads={reads}\twrites={writes}\tscan={scan}\t{}\t{}",
                u8::from(PROBED),
                file_name(path),
                summary(&mut samples),
                phase_fields(&phase_nanos, &phase_calls, n)
            );
        }
    }
    // What one reading of the clock costs: every sample contains one pair.
    let started = Instant::now();
    let mut sink = 0u64;
    for _ in 0..1_000_000 {
        sink = sink.wrapping_add(nanos(Instant::now()));
    }
    black_box(sink);
    println!(
        "INFO\tforklite\tclock\tns_per_pair={:.1}\torder_seed={order_seed}",
        started.elapsed().as_nanos() as f64 / 1e6
    );
}

// ---------------------------------------------------------------------------
// reset: state reset between tests on a large preloaded database
// ---------------------------------------------------------------------------

/// One "unit test" in the shape of the published workload this experiment
/// imitates: a filtered read, a conditional delete or a conditional update.
fn unit_test(conn: &Connection, shape: Shape, rng: &mut Rng, kind: &str) -> rusqlite::Result<i64> {
    let table = rng.below(shape.tables);
    let low = rng.below(shape.rows - 200) as i64 + 1;
    match kind {
        "select" => conn
            .prepare_cached(&format!("SELECT count(*) + coalesce(sum(v), 0) FROM t{table} WHERE id BETWEEN ?1 AND ?2 AND v % 2 = 0"))?
            .query_row((low, low + 99), |row| row.get(0)),
        "delete" => {
            let n = conn
                .prepare_cached(&format!("DELETE FROM t{table} WHERE id BETWEEN ?1 AND ?2 AND v % 2 = 0"))?
                .execute((low, low + 19))?;
            Ok(n as i64)
        }
        _ => {
            let n = conn
                .prepare_cached(&format!("UPDATE t{table} SET v = v + 1 WHERE id BETWEEN ?1 AND ?2 AND v % 2 = 0"))?
                .execute((low, low + 19))?;
            Ok(n as i64)
        }
    }
}

/// Every test starts from the same preloaded state. Arms:
///
/// * `fork-reuse`, `fork-new`: one fork per test, committed and dropped;
/// * `fork-discard`: one fork per test on a pooled connection, the
///   transaction rolled back and no child kept (fork without commit);
/// * `rollback`: one stock in-memory connection, `BEGIN ... ROLLBACK`;
/// * `rollback-vfs`: the same on one connection of this library;
/// * `commit`: one stock in-memory connection, `BEGIN ... COMMIT`. It does
///   not reset anything: it is the cost of committing instead of rolling
///   back, with no fork, so that the two can be told apart;
/// * `copy`: a full copy of the image into a new connection per test.
fn cmd_reset(path: &str, rounds: usize) {
    let (image, shape) = load(path);
    const ARMS: [&str; 7] =
        ["fork-reuse", "fork-new", "fork-discard", "rollback", "rollback-vfs", "commit", "copy"];
    const KINDS: [&str; 3] = ["select", "delete", "update"];
    let mut order_rng = Rng::new(4242);
    for round in 0..rounds {
        let mut cells: Vec<(&str, &str)> =
            ARMS.iter().flat_map(|a| KINDS.iter().map(move |k| (*a, *k))).collect();
        shuffle(&mut cells, &mut order_rng);
        for (arm, kind) in cells {
            let mut rng = Rng::new(13);
            let budget = Duration::from_millis(400);
            let mut samples = match arm {
                "fork-reuse" | "fork-new" => {
                    let db = Db::import_bytes(
                        &image,
                        options(if arm == "fork-new" { "new" } else { "reuse" }, 16, 64),
                    )
                    .unwrap();
                    let root = db.head();
                    sample(50, budget, 12, 20_000, || {
                        let t = Instant::now();
                        black_box(root.apply(|tx| unit_test(tx, shape, &mut rng, kind)).unwrap());
                        nanos(t)
                    })
                }
                "fork-discard" => {
                    let db = Db::import_bytes(&image, options("reuse", 16, 64)).unwrap();
                    let root = db.head();
                    sample(50, budget, 12, 20_000, || {
                        let t = Instant::now();
                        let outcome = root.apply(|tx| {
                            black_box(unit_test(tx, shape, &mut rng, kind)?);
                            Err::<(), _>(rusqlite::Error::InvalidQuery)
                        });
                        assert!(outcome.is_err());
                        nanos(t)
                    })
                }
                "rollback" | "commit" => {
                    let mut conn = Connection::open_in_memory().unwrap();
                    conn.deserialize_read_exact(MAIN_DB, &image[..], image.len(), false).unwrap();
                    conn.set_prepared_statement_cache_capacity(64);
                    sample(50, budget, 12, 20_000, || {
                        let t = Instant::now();
                        let tx = conn.transaction().unwrap();
                        black_box(unit_test(&tx, shape, &mut rng, kind).unwrap());
                        if arm == "commit" {
                            tx.commit().unwrap();
                        } else {
                            tx.rollback().unwrap();
                        }
                        nanos(t)
                    })
                }
                "rollback-vfs" => {
                    let db = Db::import_bytes(&image, options("reuse", 16, 64)).unwrap();
                    let mut fork = db.head().fork().unwrap();
                    sample(50, budget, 12, 20_000, || {
                        let t = Instant::now();
                        let tx = fork.conn_mut().transaction().unwrap();
                        black_box(unit_test(&tx, shape, &mut rng, kind).unwrap());
                        tx.rollback().unwrap();
                        nanos(t)
                    })
                }
                _ => sample(1, budget, 5, 2000, || {
                    let t = Instant::now();
                    let mut conn = Connection::open_in_memory().unwrap();
                    conn.deserialize_read_exact(MAIN_DB, &image[..], image.len(), false).unwrap();
                    let tx = conn.transaction().unwrap();
                    black_box(unit_test(&tx, shape, &mut rng, kind).unwrap());
                    tx.commit().unwrap();
                    nanos(t)
                }),
            };
            println!(
                "ROW\texp=reset\tdb={}\tbytes={}\tround={round}\tarm={arm}\tkind={kind}\t{}",
                file_name(path),
                image.len(),
                summary(&mut samples)
            );
        }
    }
}

// ---------------------------------------------------------------------------
// stmtcache: the statement cache of a reused connection
// ---------------------------------------------------------------------------

fn cmd_stmtcache(path: &str, rounds: usize, expansions: usize) {
    let (image, shape) = load(path);
    let mut order_rng = Rng::new(808);
    for round in 0..rounds {
        let mut cells: Vec<(&str, usize)> =
            vec![("reuse", 0), ("reuse", 16), ("reuse", 64), ("reuse", 1024), ("new", 16)];
        shuffle(&mut cells, &mut order_rng);
        for (variant, capacity) in cells {
            let db = Db::import_bytes(&image, options(variant, 16, capacity)).unwrap();
            let mut frontier = Frontier::new(db.head(), 1000);
            let mut rng = Rng::new(13);
            let n = if variant == "new" { (expansions / 8).max(100) } else { expansions };
            for _ in 0..n / 4 {
                let parent = frontier.pick(&mut rng);
                let (_, child) = parent.apply(|tx| expand_node(tx, shape, &mut rng)).unwrap();
                frontier.keep(child, &mut rng);
            }
            let started = Instant::now();
            for _ in 0..n {
                let parent = frontier.pick(&mut rng);
                let (_, child) = parent.apply(|tx| expand_node(tx, shape, &mut rng)).unwrap();
                frontier.keep(child, &mut rng);
            }
            let wall = nanos(started);
            println!(
                "ROW\texp=stmtcache\tdb={}\tround={round}\tvariant={variant}\tcapacity={capacity}\ttables={}\tn={n}\tper_op={:.1}\tnodes_per_s={:.0}",
                file_name(path),
                shape.tables,
                wall as f64 / n as f64,
                n as f64 / (wall as f64 / 1e9)
            );
        }
    }
}

/// Prints what a fair comparison has to match.
fn cmd_info() {
    let db = Db::new(Options::default()).unwrap();
    let fork = db.fork().unwrap();
    for sql in [
        "SELECT sqlite_version()",
        "SELECT sqlite_source_id()",
        "PRAGMA compile_options",
        "PRAGMA page_size",
        "PRAGMA cache_size",
        "PRAGMA journal_mode",
        "PRAGMA synchronous",
        "PRAGMA foreign_keys",
        "PRAGMA temp_store",
        "PRAGMA locking_mode",
        "PRAGMA auto_vacuum",
    ] {
        let mut stmt = fork.conn().prepare(sql).unwrap();
        let values: Vec<String> = stmt
            .query_map([], |row| row.get::<_, rusqlite::types::Value>(0))
            .unwrap()
            .map(|value| match value.unwrap() {
                rusqlite::types::Value::Text(text) => text,
                other => format!("{other:?}"),
            })
            .collect();
        println!("INFO\tforklite\t{sql}\t[{}]", values.join(" "));
    }
}

fn main() {
    disable_memory_accounting();
    let args: Vec<String> = std::env::args().skip(1).collect();
    let number = |at: usize| -> usize {
        args.get(at)
            .and_then(|a| a.parse().ok())
            .unwrap_or_else(|| panic!("argument {at} must be a number"))
    };
    match args.first().map(String::as_str) {
        Some("info") => cmd_info(),
        Some("reset") => cmd_reset(&args[1], number(2)),
        Some("schema") => cmd_schema(number(1), "schema"),
        Some("schema-stat") => cmd_schema(number(1), "schema-stat"),
        Some("schema-rows") => cmd_schema(number(1), "schema-rows"),
        Some("decompose") => cmd_decompose(&args[1], number(2), number(3)),
        Some("ddl") => cmd_ddl(&args[1], number(2), number(3)),
        Some("pool") => cmd_pool(&args[1], number(2), number(3)),
        Some("breakeven") => cmd_breakeven(&args[1], number(2)),
        Some("work") => cmd_work(&args[1], number(2)),
        Some("stmtcache") => cmd_stmtcache(&args[1], number(2), number(3)),
        _ => {
            eprintln!(
                "usage: study info | schema <rounds> | schema-stat <rounds> | decompose <db> <rounds> <block> | ddl <db> <rounds> <n> | pool <db> <rounds> <n> | breakeven <db> <rounds> | work <db> <rounds> | reset <db> <rounds> | stmtcache <db> <rounds> <n>"
            );
            std::process::exit(2);
        }
    }
}
