//! Bytes from outside as a database image: `Db::import_bytes` and what a
//! caller does next.
//!
//! An error is a fine answer to a damaged image. A panic, a read outside a
//! buffer or a hang is not. Two kinds of input, chosen by the first byte:
//!
//! - The rest of the input as the image. Nearly all of these stop at the
//!   check of the header, which is the point: that check is the first thing
//!   outside bytes meet.
//! - A sound image with bytes of the input written over it. The header
//!   stays plausible, so the damage reaches SQLite through the VFS: page
//!   numbers that point past the end, a page size that changed, a schema
//!   that no longer parses.
//!
//! What is imported is then checked, read, exported, forked and written to.
//! A crash inside SQLite's own C code would show here too; it is to be
//! recorded and reported, and is not a forklite bug by default.

use forklite::rusqlite::Connection;
use forklite::{Db, Options};
use std::sync::OnceLock;

/// A database with a table, an index, and rows long enough for overflow
/// pages, as `export_bytes` gives it.
pub fn sound_image() -> &'static [u8] {
    static IMAGE: OnceLock<Vec<u8>> = OnceLock::new();
    IMAGE.get_or_init(|| {
        let db = Db::new(Options::default()).expect("a new database");
        let fork = db.fork().expect("a fork of an empty database");
        fork.conn()
            .execute_batch(
                "CREATE TABLE t(id INTEGER PRIMARY KEY, k INTEGER, pad TEXT);
                 CREATE INDEX t_k ON t(k);
                 WITH RECURSIVE n(i) AS (SELECT 1 UNION ALL SELECT i + 1 FROM n WHERE i < 120)
                 INSERT INTO t(k, pad) SELECT i % 7, hex(zeroblob(i * 40)) FROM n;",
            )
            .expect("the rows of the sound image");
        fork.into_snapshot().expect("a snapshot of the sound image").export_bytes()
    })
}

/// The sound image with the input written over it: four bytes at a time,
/// three for where and one for what.
pub fn damaged(input: &[u8]) -> Vec<u8> {
    let mut image = sound_image().to_vec();
    let len = image.len();
    for &[high, mid, low, what] in input.as_chunks::<4>().0 {
        let at = usize::from(high) << 16 | usize::from(mid) << 8 | usize::from(low);
        image[at % len] = what;
    }
    image
}

/// Reads the way an application would. What comes back does not matter.
fn read(conn: &Connection) -> forklite::rusqlite::Result<()> {
    let _: String = conn.query_row("PRAGMA integrity_check", [], |row| row.get(0))?;
    let _: i64 = conn.query_row("SELECT count(*) FROM sqlite_schema", [], |row| row.get(0))?;
    let mut rows = conn.prepare("SELECT k, length(pad) FROM t ORDER BY k LIMIT 64")?;
    let mut rows = rows.query([])?;
    while rows.next()?.is_some() {}
    Ok(())
}

/// One input.
pub fn run(data: &[u8]) {
    let Some((kind, rest)) = data.split_first() else { return };
    let image = if kind % 2 == 0 { rest.to_vec() } else { damaged(rest) };
    let Ok(db) = Db::import_bytes(&image, Options::default()) else { return };
    let head = db.head();
    let _ = head.read(read);
    // Reading changes nothing: the export is as long as what came in.
    assert_eq!(head.export_bytes().len(), image.len(), "a read changed the size of the image");
    let Ok(fork) = db.fork() else { return };
    let _ = fork.conn().execute_batch(
        "CREATE TABLE IF NOT EXISTS t(id INTEGER PRIMARY KEY, k INTEGER, pad TEXT);
         INSERT INTO t(k, pad) VALUES (1, hex(zeroblob(3000)));
         DELETE FROM t WHERE k = 2;",
    );
    if let Ok(snapshot) = fork.into_snapshot() {
        let _ = snapshot.read(read);
        let _ = db.promote(&snapshot);
    }
}
