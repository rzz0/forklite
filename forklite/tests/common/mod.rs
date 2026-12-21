//! What the oracle tests share: random SQL, and the comparison of a
//! forklite database with a stock SQLite one.
//!
//! `differential.rs` and `model.rs` both run the same random scripts on a
//! forklite snapshot and on its twin, a stock in-memory SQLite database, and
//! compare what the two hold. The generator and the comparison live here so
//! that the two files cannot drift apart.

use forklite::rusqlite::backup::Backup;
use forklite::rusqlite::types::Value;
use forklite::rusqlite::{self, Connection};

/// SplitMix64. Deterministic, so a failing seed reproduces.
pub struct Rng(pub u64);

impl Rng {
    pub fn next(&mut self) -> u64 {
        self.0 = self.0.wrapping_add(0x9E37_79B9_7F4A_7C15);
        let mut z = self.0;
        z = (z ^ (z >> 30)).wrapping_mul(0xBF58_476D_1CE4_E5B9);
        z = (z ^ (z >> 27)).wrapping_mul(0x94D0_49BB_1331_11EB);
        z ^ (z >> 31)
    }

    pub fn below(&mut self, n: u64) -> u64 {
        self.next() % n
    }

    pub fn chance(&mut self, percent: u64) -> bool {
        self.below(100) < percent
    }
}

const TABLE_SLOTS: u64 = 5;

pub fn create_table(n: u64) -> String {
    format!(
        "CREATE TABLE IF NOT EXISTS t{n}(\
         id INTEGER PRIMARY KEY, k INTEGER, u INTEGER UNIQUE, v INTEGER, pad TEXT)"
    )
}

/// Payload length: mostly small, sometimes large enough for overflow pages.
fn pad_len(rng: &mut Rng) -> u64 {
    if rng.chance(8) { 1_500 + rng.below(3_000) } else { rng.below(200) }
}

/// One random statement. Statements may fail (missing table, unique
/// violation halfway through); the twin must fail in the same way.
fn statement(rng: &mut Rng) -> String {
    let t = rng.below(TABLE_SLOTS);
    let (m, r) = (2 + rng.below(40), rng.below(4));
    match rng.below(100) {
        0..=29 => format!(
            "INSERT INTO t{t}(k, u, v, pad) VALUES ({}, {}, {}, hex(zeroblob({})))",
            rng.below(50),
            rng.below(1_000_000_000),
            rng.below(1_000),
            pad_len(rng)
        ),
        30..=49 => format!("UPDATE t{t} SET v = v + {} WHERE id % {m} = {r}", 1 + rng.below(9)),
        50..=61 => {
            format!("UPDATE t{t} SET pad = hex(zeroblob({})) WHERE id % {m} = {r}", pad_len(rng))
        }
        62..=73 => format!("DELETE FROM t{t} WHERE id % {m} = {r}"),
        // Changes some rows and then hits the UNIQUE index: SQLite has to
        // undo the statement's partial work.
        74..=78 => format!("UPDATE t{t} SET u = {} WHERE id % {m} = {r}", rng.below(1_000_000)),
        79..=83 => format!(
            "INSERT INTO t{t}(k, u, v, pad) SELECT k, u + {}, v, pad FROM t{} WHERE id % {m} = {r}",
            rng.below(3) * 500_000_000,
            rng.below(TABLE_SLOTS)
        ),
        84..=87 => create_table(t),
        88..=89 => format!("DROP TABLE IF EXISTS t{t}"),
        90..=93 => format!("CREATE INDEX IF NOT EXISTS i{t}_v ON t{t}(v, k)"),
        94..=95 => format!("DROP INDEX IF EXISTS i{t}_v"),
        96..=97 => format!("ALTER TABLE t{t} ADD COLUMN extra{} INTEGER DEFAULT 7", rng.below(3)),
        _ => format!("CREATE INDEX IF NOT EXISTS i{t}_k ON t{t}(k)"),
    }
}

/// A unit of work: statements, some of them inside a rolled-back savepoint.
pub fn script(rng: &mut Rng) -> Vec<String> {
    let mut out = Vec::new();
    for _ in 0..1 + rng.below(6) {
        if rng.chance(15) {
            out.push("SAVEPOINT sp".to_owned());
            for _ in 0..1 + rng.below(3) {
                out.push(statement(rng));
            }
            out.push("ROLLBACK TO sp".to_owned());
            out.push("RELEASE sp".to_owned());
        } else {
            out.push(statement(rng));
        }
    }
    out
}

/// Runs each statement and records which ones failed.
pub fn run(conn: &Connection, script: &[String]) -> Vec<bool> {
    script.iter().map(|sql| conn.execute_batch(sql).is_ok()).collect()
}

fn rows(conn: &Connection, sql: &str) -> rusqlite::Result<Vec<Vec<Value>>> {
    let mut stmt = conn.prepare(sql)?;
    let width = stmt.column_count();
    let mut rows = stmt.query([])?;
    let mut out = Vec::new();
    while let Some(row) = rows.next()? {
        out.push((0..width).map(|i| row.get::<_, Value>(i)).collect::<rusqlite::Result<_>>()?);
    }
    Ok(out)
}

/// Schema plus the ordered contents of every table.
pub type Dump = Vec<(String, Vec<Vec<Value>>)>;

pub fn dump(conn: &Connection) -> rusqlite::Result<Dump> {
    let schema =
        rows(conn, "SELECT type, name, tbl_name, sql FROM sqlite_schema ORDER BY type, name")?;
    let mut out = Vec::new();
    for object in &schema {
        if let (Value::Text(kind), Value::Text(name)) = (&object[0], &object[1])
            && kind == "table"
        {
            out.push((name.clone(), rows(conn, &format!("SELECT * FROM \"{name}\" ORDER BY id"))?));
        }
    }
    out.push(("sqlite_schema".to_owned(), schema));
    Ok(out)
}

pub fn integrity(conn: &Connection) -> rusqlite::Result<String> {
    conn.query_row("PRAGMA integrity_check", [], |r| r.get(0))
}

/// A stock in-memory SQLite database holding what `twin` holds, copied with
/// the backup API.
pub fn deep_copy(twin: &Connection) -> Connection {
    let mut copy = Connection::open_in_memory().unwrap();
    Backup::new(twin, &mut copy).unwrap().step(-1).unwrap();
    copy
}
