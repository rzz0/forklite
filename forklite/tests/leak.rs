//! Discard must free everything. This file holds a single test because the
//! live-object counters are process-wide and each test file is its own
//! process.

use std::collections::HashSet;

use forklite::page_table::{live_nodes, live_pages};
use forklite::{Db, Error, Options, rusqlite};

#[test]
fn dropping_everything_frees_every_page_and_node() -> Result<(), Error> {
    assert_eq!((live_pages(), live_nodes()), (0, 0));
    // Marks of versions, which outlive all of these and both databases.
    let mut marks = HashSet::new();
    {
        let db = Db::new(Options::default())?;
        let (_, base) = db.head().apply(|tx| {
            tx.execute_batch("CREATE TABLE t(id INTEGER PRIMARY KEY, v INTEGER, pad TEXT);")?;
            let mut insert = tx.prepare("INSERT INTO t VALUES (?1, ?2, ?3)")?;
            for id in 0..5_000i64 {
                insert.execute((id, id, "z".repeat(250)))?;
            }
            Ok(())
        })?;
        db.promote(&base);
        let loaded = live_pages();
        assert!(loaded > 300, "expected a multi-page database, got {loaded} pages");

        // A tree of snapshots: 20 children, each with 5 grandchildren.
        let mut frontier = Vec::new();
        for n in 0..20i64 {
            let (_, child) =
                base.apply(|tx| tx.execute("UPDATE t SET v = v + 1 WHERE id = ?1", [n]))?;
            for m in 0..5i64 {
                let (_, grandchild) = child
                    .apply(|tx| tx.execute("UPDATE t SET v = v + 1 WHERE id = ?1", [1_000 + m]))?;
                frontier.push(grandchild);
            }
            frontier.push(child);
        }
        marks.insert(base.mark());
        marks.extend(frontier.iter().map(forklite::Snapshot::mark));
        assert_eq!(marks.len(), 121, "one for each version");
        // Small writes share almost everything with the base.
        assert!(live_pages() < loaded + 120 * 8, "forks copied too much: {}", live_pages());

        // Forks that are dropped mid-transaction and after large writes.
        for _ in 0..50 {
            let fork = base.fork()?;
            fork.conn().execute_batch("BEGIN; UPDATE t SET pad = pad || 'more';")?;
        }
        let big = base.fork()?;
        big.conn().execute("UPDATE t SET pad = pad || pad", [])?;
        drop(big);

        // Dropping the frontier returns to the loaded size.
        drop(frontier);
        assert_eq!(live_pages(), loaded);
        assert_eq!(db.stats().live_forks, 0);

        // Soak: fork, write, discard, many times. The idle pool holds
        // connections but no pages, and SQLite's own memory stays flat.
        let nodes_loaded = live_nodes();
        let mut sqlite_bytes = 0;
        for cycle in 0..20_000i64 {
            if cycle % 10 == 0 {
                let fork = base.fork()?;
                fork.conn().execute("UPDATE t SET v = v + 1 WHERE id = ?1", [cycle % 5_000])?;
                fork.discard();
            } else {
                let (_, child) = base.apply(|tx| {
                    tx.execute("UPDATE t SET v = v + 1 WHERE id = ?1", [cycle % 5_000])
                })?;
                // A version that is gone at once, and had no mark before.
                assert!(cycle % 10 != 1 || marks.insert(child.mark()), "cycle {cycle}");
            }
            if cycle == 1_000 {
                // SAFETY: reads a counter; no preconditions.
                sqlite_bytes = unsafe { rusqlite::ffi::sqlite3_memory_used() };
            }
            if cycle % 1_000 == 0 {
                assert_eq!((live_pages(), live_nodes()), (loaded, nodes_loaded), "cycle {cycle}");
            }
        }
        assert_eq!((live_pages(), live_nodes()), (loaded, nodes_loaded));
        // SAFETY: as above.
        let grown = unsafe { rusqlite::ffi::sqlite3_memory_used() } - sqlite_bytes;
        assert!(grown < 256 * 1024, "SQLite memory grew by {grown} bytes over the soak");
        assert!(db.stats().pooled_connections >= 1);

        // Another database takes the head in: no page and no node is copied,
        // and what both hold is freed with the last of them.
        let other = Db::new(Options::default())?;
        let alone = (live_pages(), live_nodes());
        let empty = other.promote(&base);
        assert_eq!((live_pages(), live_nodes()), alone);
        drop((db, base, empty));
        assert_eq!(live_pages(), loaded);
        let read = |c: &rusqlite::Connection| {
            c.query_row("SELECT count(*) FROM t", [], |row| row.get::<_, i64>(0))
        };
        assert_eq!(other.head().read(read)?, 5_000);
        assert!(marks.contains(&other.head().mark()), "the version that was marked first");
    }
    assert_eq!((live_pages(), live_nodes()), (0, 0));
    assert_eq!(marks.len(), 121 + 2_000);
    Ok(())
}
