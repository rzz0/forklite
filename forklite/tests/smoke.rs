//! End-to-end checks that SQLite works on top of the copy-on-write VFS.

use std::fs;
use std::path::{Path, PathBuf};
use std::sync::Arc;
use std::sync::atomic::{AtomicBool, AtomicU32, AtomicUsize, Ordering};
use std::time::{Duration, Instant};

use forklite::rusqlite::limits::Limit;
use forklite::rusqlite::{self, Connection};
use forklite::{ConnectHook, Db, Error, Options, Snapshot};

fn integrity_ok(conn: &Connection) -> rusqlite::Result<()> {
    let verdict: String = conn.query_row("PRAGMA integrity_check", [], |r| r.get(0))?;
    assert_eq!(verdict, "ok");
    Ok(())
}

fn sum_v(conn: &Connection) -> rusqlite::Result<i64> {
    conn.query_row("SELECT COALESCE(SUM(v), 0) FROM t", [], |r| r.get(0))
}

fn count(conn: &Connection) -> rusqlite::Result<i64> {
    conn.query_row("SELECT COUNT(*) FROM t", [], |r| r.get(0))
}

/// A database with `rows` rows, a secondary index and enough data to span
/// many pages.
fn seeded(rows: i64) -> Result<(Db, Snapshot), Error> {
    let db = Db::new(Options::default())?;
    let (_, snap) = db.head().apply(|tx| {
        tx.execute_batch(
            "CREATE TABLE t(id INTEGER PRIMARY KEY, v INTEGER NOT NULL, pad TEXT NOT NULL);
             CREATE INDEX t_v ON t(v);",
        )?;
        let mut insert = tx.prepare("INSERT INTO t(id, v, pad) VALUES (?1, ?2, ?3)")?;
        for id in 0..rows {
            insert.execute((id, id % 97, "x".repeat(200)))?;
        }
        Ok(())
    })?;
    db.promote(&snap);
    Ok((db, snap))
}

#[test]
fn create_insert_select_on_a_fork() -> Result<(), Error> {
    let db = Db::new(Options::default())?;
    let fork = db.fork()?;
    let conn = fork.conn();
    conn.execute_batch(
        "CREATE TABLE t(id INTEGER PRIMARY KEY, v INTEGER NOT NULL);
         INSERT INTO t VALUES (1, 10), (2, 20), (3, 30);",
    )?;
    assert_eq!(sum_v(conn)?, 60);
    let mode: String = conn.query_row("PRAGMA journal_mode", [], |r| r.get(0))?;
    assert_eq!(mode, "memory");
    integrity_ok(conn)?;
    Ok(())
}

#[test]
fn rollback_restores_the_fork() -> Result<(), Error> {
    let (_db, base) = seeded(2_000)?;
    let mut fork = base.fork()?;
    let before = sum_v(fork.conn())?;
    {
        let tx = fork.conn_mut().transaction()?;
        tx.execute("UPDATE t SET v = v + 1", [])?;
        tx.execute("DELETE FROM t WHERE id % 2 = 0", [])?;
        // Dropped without commit: rolls back.
    }
    assert_eq!(sum_v(fork.conn())?, before);
    assert_eq!(count(fork.conn())?, 2_000);
    integrity_ok(fork.conn())?;
    Ok(())
}

#[test]
fn rollback_after_cache_spill_restores_the_fork() -> Result<(), Error> {
    // A tiny page cache forces dirty pages to be written to the VFS in the
    // middle of the transaction, so rollback must restore them from the
    // in-memory journal.
    let db = Db::new(Options { cache_pages: 8, ..Options::default() })?;
    let (_, base) = db.head().apply(|tx| {
        tx.execute_batch("CREATE TABLE t(id INTEGER PRIMARY KEY, v INTEGER NOT NULL, pad TEXT);")?;
        let mut insert = tx.prepare("INSERT INTO t VALUES (?1, ?2, ?3)")?;
        for id in 0..3_000i64 {
            insert.execute((id, 1i64, "y".repeat(300)))?;
        }
        Ok(())
    })?;
    let mut fork = base.fork()?;
    {
        let tx = fork.conn_mut().transaction()?;
        tx.execute("UPDATE t SET v = 2, pad = pad || pad", [])?;
        assert_eq!(sum_v(&tx)?, 6_000);
    }
    assert_eq!(sum_v(fork.conn())?, 3_000);
    integrity_ok(fork.conn())?;
    // The snapshot the fork came from never saw any of it.
    assert_eq!(base.read(sum_v)?, 3_000);
    Ok(())
}

#[test]
fn failed_statement_leaves_the_fork_unchanged() -> Result<(), Error> {
    let (_db, base) = seeded(500)?;
    let fork = base.fork()?;
    let before = sum_v(fork.conn())?;
    // Fails on the primary key part-way through a multi-row statement.
    let err = fork.conn().execute("INSERT INTO t SELECT id + 250, v, pad FROM t", []);
    assert!(err.is_err());
    assert_eq!(sum_v(fork.conn())?, before);
    assert_eq!(count(fork.conn())?, 500);
    integrity_ok(fork.conn())?;
    Ok(())
}

#[test]
fn sibling_forks_are_isolated() -> Result<(), Error> {
    let (_db, base) = seeded(1_000)?;
    let base_sum = base.read(sum_v)?;

    let a = base.fork()?;
    let b = base.fork()?;
    a.conn().execute("UPDATE t SET v = v + 1000 WHERE id < 10", [])?;
    b.conn().execute("DELETE FROM t WHERE id >= 500", [])?;

    assert_eq!(sum_v(a.conn())?, base_sum + 10_000);
    assert_eq!(count(a.conn())?, 1_000);
    assert_eq!(count(b.conn())?, 500);
    assert_eq!(base.read(sum_v)?, base_sum);
    assert_eq!(base.read(count)?, 1_000);
    integrity_ok(a.conn())?;
    integrity_ok(b.conn())?;
    Ok(())
}

#[test]
fn fork_of_a_fork_and_parent_keeps_writing() -> Result<(), Error> {
    let (_db, base) = seeded(300)?;
    let parent = base.fork()?;
    parent.conn().execute("UPDATE t SET v = 1", [])?;
    let child = parent.fork()?;
    parent.conn().execute("UPDATE t SET v = 2", [])?;
    child.conn().execute("UPDATE t SET v = 3 WHERE id = 0", [])?;

    assert_eq!(sum_v(parent.conn())?, 600);
    assert_eq!(sum_v(child.conn())?, 302);
    integrity_ok(parent.conn())?;
    integrity_ok(child.conn())?;
    Ok(())
}

#[test]
fn snapshot_refuses_an_open_write_transaction() -> Result<(), Error> {
    let (_db, base) = seeded(10)?;
    let fork = base.fork()?;
    fork.conn().execute_batch("BEGIN; UPDATE t SET v = 0;")?;
    assert!(matches!(fork.snapshot(), Err(Error::TransactionOpen)));
    fork.conn().execute_batch("COMMIT;")?;
    let snap = fork.snapshot()?;
    assert_eq!(snap.read(sum_v)?, 0);
    Ok(())
}

#[test]
fn promote_and_compare_and_promote() -> Result<(), Error> {
    let (db, base) = seeded(100)?;
    assert!(db.head().ptr_eq(&base));

    let (_, a) = base.apply(|tx| tx.execute("UPDATE t SET v = 5", []))?;
    let (_, b) = base.apply(|tx| tx.execute("UPDATE t SET v = 7", []))?;

    db.compare_and_promote(&base, &a).expect("head is still base");
    assert_eq!(db.head().read(sum_v)?, 500);

    // A second promotion based on the stale head loses and learns the winner.
    let moved = db.compare_and_promote(&base, &b).expect_err("head moved");
    assert!(moved.current.ptr_eq(&a));
    assert_eq!(db.head().read(sum_v)?, 500);

    // The unconditional form always wins and hands back the old head.
    let previous = db.promote(&b);
    assert!(previous.ptr_eq(&a));
    assert_eq!(db.head().read(sum_v)?, 700);
    // Older snapshots are untouched by promotions.
    assert_eq!(a.read(sum_v)?, 500);
    assert_eq!(db.stats().promotions, 3);
    Ok(())
}

#[test]
fn apply_keeps_nothing_when_the_closure_fails() -> Result<(), Error> {
    let (_db, base) = seeded(50)?;
    let failed = base.apply(|tx| {
        tx.execute("UPDATE t SET v = 99", [])?;
        tx.execute("INSERT INTO no_such_table VALUES (1)", [])
    });
    assert!(matches!(failed, Err(Error::Sqlite(_))));
    assert_eq!(base.read(sum_v)?, (0..50).map(|i| i % 97).sum::<i64>());
    Ok(())
}

#[test]
fn export_opens_in_stock_sqlite_and_import_round_trips() -> Result<(), Error> {
    let (_db, base) = seeded(1_500)?;
    let image = base.export_bytes();

    // Stock SQLite reads the exported image.
    let scratch = Scratch::new("smoke");
    let path = &scratch.0;
    base.export_file(path)?;
    let stock = Connection::open(path)?;
    assert_eq!(count(&stock)?, 1_500);
    assert_eq!(sum_v(&stock)?, base.read(sum_v)?);
    integrity_ok(&stock)?;
    drop(stock);

    // A file written by stock SQLite loads back.
    let reloaded = Db::import_file(path, Options::default())?;
    assert_eq!(reloaded.head().read(count)?, 1_500);
    assert_eq!(reloaded.head().export_bytes(), image);
    Ok(())
}

/// A path in the temporary directory for one test, with nothing there. What
/// the test leaves there is removed.
struct Scratch(PathBuf);

impl Scratch {
    fn new(name: &str) -> Self {
        let path = std::env::temp_dir().join(format!("forklite-{name}-{}.db", std::process::id()));
        fs::remove_file(&path).ok();
        Scratch(path)
    }
}

impl Drop for Scratch {
    fn drop(&mut self) {
        fs::remove_file(&self.0).ok();
    }
}

/// Exports `snapshot` to `path` and holds the file to `export_bytes`: the
/// same length and every byte. A failure says where they part, and does not
/// print either.
fn exported_whole(snapshot: &Snapshot, path: &Path) -> Result<(), Error> {
    snapshot.export_file(path)?;
    let (file, image) = (fs::read(path)?, snapshot.export_bytes());
    let parts_at = file.iter().zip(&image).position(|(a, b)| a != b);
    assert!(
        file.len() == image.len() && parts_at.is_none(),
        "an image of {} bytes gave a file of {}, and the first byte that differs is {parts_at:?}",
        image.len(),
        file.len()
    );
    Ok(())
}

/// The bytes of a sound database, and after its last page bytes that differ
/// from place to place, up to `len`. An import keeps what is after the last
/// page, so an image of any length can be had, and a part of it that is left
/// out or written twice does not look like the part that belongs there.
fn image_of(len: usize) -> Result<Vec<u8>, Error> {
    let (_db, base) = seeded(10)?;
    let mut image = base.export_bytes();
    assert!(image.len() < len);
    image.extend((image.len()..len).map(|at| (at / 4).to_le_bytes()[at % 4]));
    Ok(image)
}

#[test]
fn an_exported_file_is_the_image_whatever_its_length() -> Result<(), Error> {
    let scratch = Scratch::new("lengths");
    // Around every power of two from 64 KiB to 2 MiB, one of which is the
    // size of the pieces the file is written in, or divides it.
    let sizes = (16..=21).map(|bits| 1usize << bits);
    let lengths: Vec<usize> =
        sizes.flat_map(|n| [n - 1, n, n + 1, n + 4096, 2 * n + 4097]).collect();
    let image = image_of(*lengths.iter().max().unwrap())?;
    for len in lengths {
        let db = Db::import_bytes(&image[..len], Options::default())?;
        let head = db.head();
        assert_eq!(head.export_bytes().len(), len);
        exported_whole(&head, &scratch.0)?;
    }
    Ok(())
}

#[test]
fn an_export_replaces_what_the_file_held_and_keeps_the_file() -> Result<(), Error> {
    let (scratch, other_name) = (Scratch::new("replaced"), Scratch::new("replaced-link"));
    let path = &scratch.0;
    let longer = vec![0xA5; 3 << 20];

    // Longer than the image, which is written over it and is all there is.
    let head = Db::import_bytes(&image_of(700_001)?, Options::default())?.head();
    fs::write(path, &longer)?;
    exported_whole(&head, path)?;

    // A database nothing was written to is an image of no bytes.
    let empty = Db::new(Options::default())?.head();
    assert_eq!(empty.export_bytes().len(), 0);
    exported_whole(&empty, path)?;

    // The file that was there is written, and no other put in its place:
    // its second name shows the same bytes.
    fs::write(path, &longer)?;
    fs::hard_link(path, &other_name.0)?;
    exported_whole(&head, path)?;
    assert!(fs::read(&other_name.0)? == head.export_bytes(), "the second name kept other bytes");
    Ok(())
}

/// Not run on Windows, where making a symbolic link takes a right that an
/// account does not have by default.
#[cfg(unix)]
#[test]
fn an_export_writes_through_a_symbolic_link() -> Result<(), Error> {
    let (target, link) = (Scratch::new("link-target"), Scratch::new("link"));
    let (_db, base) = seeded(1_500)?;
    fs::write(&target.0, "what was there")?;
    std::os::unix::fs::symlink(&target.0, &link.0)?;
    exported_whole(&base, &link.0)?;
    assert!(fs::symlink_metadata(&link.0)?.file_type().is_symlink());
    assert!(fs::read(&target.0)? == base.export_bytes(), "the target holds other bytes");
    Ok(())
}

/// SQLite does not write the pages of rows that are gone before the commit,
/// so the database has none there. They read as zeros.
#[test]
fn the_pages_a_database_does_not_have_are_zeros_in_the_file() -> Result<(), Error> {
    let scratch = Scratch::new("holes");
    let fork = Db::new(Options { cache_pages: 4096, ..Options::default() })?.fork()?;
    fork.conn().execute_batch(
        "BEGIN;
         CREATE TABLE before(x); INSERT INTO before VALUES (hex(randomblob(500000)));
         CREATE TABLE gone(x); INSERT INTO gone VALUES (hex(randomblob(500000)));
         CREATE TABLE after(x); INSERT INTO after VALUES (hex(randomblob(500000)));
         DELETE FROM gone;
         COMMIT;",
    )?;
    let stats = fork.stats();
    let missing = stats.total_pages - stats.unique_pages as u64;
    assert!(missing > 200, "{missing} of {} pages are not there", stats.total_pages);
    exported_whole(&fork.snapshot()?, &scratch.0)
}

/// Neither one of the pool, which its counters would show, nor one of its
/// own, which would run the hook.
#[test]
fn an_export_uses_no_connection() -> Result<(), Error> {
    let scratch = Scratch::new("no-connection");
    let opened = Arc::new(AtomicUsize::new(0));
    let hook = opened.clone();
    let on_connect: ConnectHook = Arc::new(move |_| {
        hook.fetch_add(1, Ordering::Relaxed);
        Ok(())
    });
    let options = Options { on_connect: Some(on_connect), ..Options::default() };
    let db = Db::import_bytes(&seeded(50)?.1.export_bytes(), options)?;
    let head = db.head();
    let used = || {
        let pool = db.stats();
        let counters = (pool.pool_opened, pool.pool_reused, pool.pool_discarded);
        (opened.load(Ordering::Relaxed), counters, pool.pooled_connections)
    };
    // One connection is idle, so an export that took one would find it.
    head.read(count)?;
    assert_eq!(used(), (1, (1, 0, 0), 1));
    exported_whole(&head, &scratch.0)?;
    assert_eq!(used(), (1, (1, 0, 0), 1));
    Ok(())
}

/// The error of the system, as `std::fs::write` gives it for the same path.
#[test]
fn an_export_to_where_no_file_can_be_fails_as_a_plain_write_does() -> Result<(), Error> {
    let (_db, base) = seeded(10)?;
    let directory = std::env::temp_dir();
    for path in [directory.join("forklite-no-such-directory").join("out.db"), directory] {
        let plain = fs::write(&path, "x").unwrap_err();
        let Err(Error::Io(refused)) = base.export_file(&path) else {
            panic!("the export to {} did not fail with `Error::Io`", path.display());
        };
        assert_eq!(refused.raw_os_error(), plain.raw_os_error(), "{refused}, {plain}");
        assert_eq!(refused.kind(), plain.kind());
    }
    Ok(())
}

/// A file that opens and takes no byte: the device that is always full on
/// Linux, a file another handle has locked on Windows. No other system has
/// one that needs neither a right nor a call the standard library lacks.
#[cfg(any(target_os = "linux", windows))]
#[test]
fn an_export_fails_when_a_write_does() -> Result<(), Error> {
    let scratch = Scratch::new("refused");
    #[cfg(windows)]
    let (path, _held) = {
        let held = fs::File::create(&scratch.0)?;
        held.lock()?;
        (&scratch.0, held)
    };
    #[cfg(target_os = "linux")]
    let (path, _unused) = (Path::new("/dev/full"), &scratch);

    // One write is all the first needs, and the second needs several.
    for len in [50_000, 3_000_000] {
        let plain = fs::write(path, "x").unwrap_err();
        let head = Db::import_bytes(&image_of(len)?, Options::default())?.head();
        let Err(Error::Io(refused)) = head.export_file(path) else {
            panic!("no byte of {len} was written and the export did not say so");
        };
        assert_eq!(refused.raw_os_error(), plain.raw_os_error(), "{refused}, {plain}");
    }
    Ok(())
}

#[test]
fn import_rejects_garbage_and_wal_databases() {
    assert!(matches!(
        Db::import_bytes(&[1u8; 4096], Options::default()),
        Err(Error::InvalidImage(_))
    ));
    let mut wal = vec![0u8; 4096];
    wal[..16].copy_from_slice(b"SQLite format 3\0");
    wal[18] = 2;
    wal[19] = 2;
    assert!(matches!(Db::import_bytes(&wal, Options::default()), Err(Error::InvalidImage(_))));
}

#[test]
fn import_refuses_an_image_shorter_than_its_header_says() -> Result<(), Error> {
    let (_db, base) = seeded(1_500)?;
    let image = base.export_bytes();
    let whole = image.len();
    // The first two cuts are inside the last page. SQLite reads the missing
    // bytes as zeros and, with one byte gone, answers every query and passes
    // its own integrity check.
    for kept in [whole - 1, whole - 500, whole - 4096, whole / 2, 4096, 100] {
        assert!(
            matches!(
                Db::import_bytes(&image[..kept], Options::default()),
                Err(Error::InvalidImage(_))
            ),
            "{kept} bytes of {whole} were imported"
        );
    }
    let path = std::env::temp_dir().join(format!("forklite-cut-{}.db", std::process::id()));
    std::fs::write(&path, &image[..whole - 1])?;
    let from_file = Db::import_file(&path, Options::default());
    std::fs::remove_file(&path).ok();
    assert!(matches!(from_file, Err(Error::InvalidImage(_))));

    // Bytes after the last page are not what the check is about.
    let mut longer = image.clone();
    longer.extend_from_slice(&[0; 4096]);
    assert_eq!(Db::import_bytes(&longer, Options::default())?.head().read(count)?, 1_500);

    // The page size is read from the header, in each way it is written:
    // 1 stands for 65536.
    for page_size in [512, 1024, 65_536] {
        let mut stock = Connection::open_in_memory()?;
        stock.execute_batch(&format!(
            "PRAGMA page_size={page_size};
             CREATE TABLE t(id INTEGER PRIMARY KEY, v INTEGER NOT NULL);
             WITH RECURSIVE n(i) AS (SELECT 1 UNION ALL SELECT i + 1 FROM n WHERE i < 3000)
             INSERT INTO t SELECT i, i FROM n;"
        ))?;
        let image = stock.serialize("main")?.to_vec();
        assert_eq!(image.len() % page_size, 0);
        assert_eq!(Db::import_bytes(&image, Options::default())?.head().read(count)?, 3_000);
        for kept in [image.len() - 1, image.len() - page_size] {
            assert!(
                matches!(
                    Db::import_bytes(&image[..kept], Options::default()),
                    Err(Error::InvalidImage(_))
                ),
                "page size {page_size}: {kept} bytes of {} were imported",
                image.len()
            );
        }
    }
    Ok(())
}

#[test]
fn import_goes_by_the_length_of_the_file_where_sqlite_does() -> Result<(), Error> {
    let (_db, base) = seeded(1_500)?;
    let sound = base.export_bytes();
    let read = |image: &[u8]| -> Result<i64, Error> {
        let head = Db::import_bytes(image, Options::default())?.head();
        head.read(integrity_ok)?;
        head.read(count)
    };

    // A count of pages the file does not have, which SQLite goes by.
    let mut image = sound.clone();
    image[28..32].copy_from_slice(&u32::MAX.to_be_bytes());
    assert!(matches!(read(&image), Err(Error::InvalidImage(_))));

    // The same count in a header SQLite does not take it from: the
    // version-valid-for number is not the change counter, as in a file last
    // written by a SQLite older than 3.7.0.
    let stale = u32::from_be_bytes([image[24], image[25], image[26], image[27]]).wrapping_add(1);
    image[92..96].copy_from_slice(&stale.to_be_bytes());
    assert_eq!(read(&image)?, 1_500);

    // And a count of zero, which the same old files have.
    let mut image = sound.clone();
    image[28..32].copy_from_slice(&[0; 4]);
    assert_eq!(read(&image)?, 1_500);

    // A page size that is none, with a count that would refuse the image:
    // what the header means is then SQLite's to say, on the first read.
    let mut image = sound;
    image[16..18].copy_from_slice(&3000_u16.to_be_bytes());
    image[28..32].copy_from_slice(&u32::MAX.to_be_bytes());
    let imported = Db::import_bytes(&image, Options::default())?;
    assert!(imported.head().read(count).is_err());
    Ok(())
}

/// What stock SQLite says of an image: the size of a page, and the bytes
/// of all the pages.
fn stock_says(image: &[u8]) -> rusqlite::Result<(u32, u64)> {
    let mut stock = Connection::open_in_memory()?;
    stock.deserialize_read_exact("main", image, image.len(), true)?;
    // This one reads the header, and fails when SQLite does not take it.
    stock.query_row("SELECT COUNT(*) FROM sqlite_schema", [], |r| r.get::<_, i64>(0))?;
    let size: u32 = stock.query_row("PRAGMA page_size", [], |r| r.get(0))?;
    let count: u32 = stock.query_row("PRAGMA page_count", [], |r| r.get(0))?;
    Ok((size, u64::from(size) * u64::from(count)))
}

#[test]
fn the_size_in_bytes_and_the_page_size_are_those_stock_sqlite_gives() -> Result<(), Error> {
    for page_size in [512, 1024, 2048, 4096, 8192, 16_384, 32_768, 65_536] {
        let mut stock = Connection::open_in_memory()?;
        stock.execute_batch(&format!("PRAGMA page_size={page_size}; CREATE TABLE t(v);"))?;
        // One page for the schema and one for the table.
        let two_pages = 2 * u64::from(page_size);
        let image = stock.serialize("main")?.to_vec();
        assert_eq!(stock_says(&image)?, (page_size, two_pages));

        let base = Db::import_bytes(&image, Options::default())?.head();
        assert_eq!(base.sqlite_page_size()?, Some(page_size));
        assert_eq!(base.size_bytes(), two_pages, "pages of {page_size}");
        // The unit of the library is another: 1024 bytes are in one of 4096.
        assert_eq!(base.page_count(), two_pages.div_ceil(4096));

        // A write that makes the database longer gives a longer snapshot,
        // and leaves the one it was made on.
        let grow = "INSERT INTO t VALUES (zeroblob(200000))";
        let (_, child) = base.apply(|tx| tx.execute(grow, []))?;
        stock.execute(grow, [])?;
        assert_eq!(child.sqlite_page_size()?, Some(page_size));
        assert_eq!(child.size_bytes(), stock.serialize("main")?.len() as u64);
        assert_eq!(stock_says(&child.export_bytes())?, (page_size, child.size_bytes()));
        assert_eq!(base.size_bytes(), two_pages);

        // An image that ends inside its last page, with no count of pages
        // in the header that would say so.
        let mut shorter = image.clone();
        shorter.pop();
        shorter[28..32].fill(0);
        let head = Db::import_bytes(&shorter, Options::default())?.head();
        assert_eq!(stock_says(&shorter)?, (page_size, two_pages));
        assert_eq!(head.size_bytes(), two_pages - 1);

        // Bytes after the last page are none of SQLite's, and are kept.
        let mut longer = image;
        longer.extend_from_slice(&[0; 100]);
        let head = Db::import_bytes(&longer, Options::default())?.head();
        assert_eq!(stock_says(&longer)?, (page_size, two_pages));
        assert_eq!(head.size_bytes(), two_pages + 100);
        assert_eq!(head.export_bytes().len() as u64, two_pages + 100);
        assert_eq!(head.sqlite_page_size()?, Some(page_size));
    }
    Ok(())
}

#[test]
fn a_database_nothing_was_written_to_has_no_bytes_and_no_page_size() -> Result<(), Error> {
    let new = Db::new(Options::default())?.head();
    let imported = Db::import_bytes(&[], Options::default())?.head();
    let (_, looked_at) = new.apply(|tx| tx.query_row("SELECT 1", [], |_| Ok(())))?;
    // A size that was only asked for is in no header yet.
    let fork = new.fork()?;
    fork.conn().execute_batch("PRAGMA page_size=512")?;
    for empty in [&new, &imported, &looked_at, &fork.snapshot()?] {
        assert_eq!((empty.size_bytes(), empty.page_count()), (0, 0));
        assert_eq!(empty.sqlite_page_size()?, None);
    }

    fork.conn().execute_batch("PRAGMA user_version=1")?;
    let written = fork.snapshot()?;
    assert_eq!((written.size_bytes(), written.page_count()), (512, 1));
    assert_eq!(written.sqlite_page_size()?, Some(512));
    assert_eq!((new.size_bytes(), new.sqlite_page_size()?), (0, None));
    Ok(())
}

#[test]
fn a_page_size_sqlite_does_not_take_is_an_error_and_not_an_absence() -> Result<(), Error> {
    // One page with no table in it, which SQLite reads whatever size of a
    // page it is told.
    let mut stock = Connection::open_in_memory()?;
    stock.execute_batch("PRAGMA page_size=4096; PRAGMA user_version=1;")?;
    let sound = stock.serialize("main")?.to_vec();
    assert_eq!(sound.len(), 4096);
    // The image with these two bytes for the size of a page, and this count
    // of pages. With a count of zero SQLite goes by the length of the file.
    let labelled = |field: u16, pages: u32| {
        let mut image = sound.clone();
        image[16..18].copy_from_slice(&field.to_be_bytes());
        image[28..32].copy_from_slice(&pages.to_be_bytes());
        image
    };

    // Zero, every power of two, every sum of two of them, and three more.
    // The bytes of each size the wrong way round are a power of two too.
    let fields = |field: &u16| field.count_ones() <= 2 || [511, 3000, u16::MAX].contains(field);
    let (mut taken, mut refused) = (Vec::new(), 0);
    for field in (0..=u16::MAX).filter(fields) {
        let image = labelled(field, 0);
        let head = Db::import_bytes(&image, Options::default())?.head();
        assert_eq!(head.size_bytes(), 4096);
        // The shortest image an import takes is a header, and says the same.
        let shortest = Db::import_bytes(&image[..100], Options::default())?.head();
        assert_eq!(shortest.size_bytes(), 100);
        assert_eq!(shortest.sqlite_page_size().ok(), head.sqlite_page_size().ok());
        let loads = |pages| match Db::import_bytes(&labelled(field, pages), Options::default()) {
            Ok(_) => Ok(true),
            Err(Error::InvalidImage(_)) => Ok(false),
            Err(other) => Err(other),
        };
        match (stock_says(&image), head.sqlite_page_size()) {
            (Ok((size, _)), Ok(Some(ours))) => {
                assert_eq!(ours, size, "the field {field}");
                taken.push(ours);
                // The import goes by the same size: it refuses an image
                // with fewer bytes than its pages have.
                assert_eq!(loads(1)?, size <= 4096, "one page, the field {field}");
                assert!(!loads(u32::MAX)?, "the field {field}");
            }
            (Err(rusqlite::Error::SqliteFailure(e, _)), Err(Error::InvalidImage(_)))
                if e.code == rusqlite::ErrorCode::NotADatabase =>
            {
                refused += 1;
                // A count of pages of no size says nothing of the length.
                assert!(loads(u32::MAX)?, "the field {field}");
                // SQLite reads nothing here, so nothing is derived from it.
                assert!(head.fork().is_err() && head.apply(|_| Ok(())).is_err());
            }
            (stock, ours) => panic!("the field {field}: SQLite says {stock:?}, we say {ours:?}"),
        }
    }
    taken.sort_unstable();
    assert_eq!(taken, [512, 1024, 2048, 4096, 8192, 16_384, 32_768, 65_536]);
    assert!(refused > 100, "{refused} sizes were refused");
    Ok(())
}

/// The same error with no import. With its journal off SQLite has nothing
/// to undo a transaction with, and leaves in the file the pages that went
/// there when the cache was full. The first page was not one of them.
#[test]
fn a_rollback_with_no_journal_can_leave_a_header_with_no_page_size() -> Result<(), Error> {
    let fork = Db::new(Options { cache_pages: 5, ..Options::default() })?.fork()?;
    fork.conn().execute_batch(
        "PRAGMA journal_mode=OFF;
         BEGIN;
         CREATE TABLE t(v);
         WITH RECURSIVE n(i) AS (SELECT 1 UNION ALL SELECT i + 1 FROM n WHERE i < 200)
         INSERT INTO t SELECT zeroblob(1000) FROM n;
         ROLLBACK;",
    )?;
    let left = fork.snapshot()?;
    assert!(left.size_bytes() > 4096, "{} bytes", left.size_bytes());
    assert_eq!(left.export_bytes()[..100], [0; 100]);
    assert!(matches!(left.sqlite_page_size(), Err(Error::InvalidImage(_))));
    // SQLite finds no database there either.
    assert!(left.fork().is_err() && left.apply(|_| Ok(())).is_err());
    Ok(())
}

#[test]
fn a_vacuum_to_another_page_size_is_seen_in_the_snapshot_after_it() -> Result<(), Error> {
    let (_db, base) = seeded(1_500)?;
    let before = base.size_bytes();
    let fork = base.fork()?;
    // The last is none SQLite takes: it keeps the one there is.
    for (asked, given) in [(512, 512), (65_536, 65_536), (1024, 1024), (3000, 1024)] {
        fork.conn().execute_batch(&format!("PRAGMA page_size={asked}; VACUUM;"))?;
        let after = fork.snapshot()?;
        assert_eq!(after.sqlite_page_size()?, Some(given), "asked for {asked}");
        assert_eq!(stock_says(&after.export_bytes())?, (given, after.size_bytes()));
        assert_eq!(after.read(count)?, 1_500);
    }
    assert_eq!((base.sqlite_page_size()?, base.size_bytes()), (Some(4096), before));
    Ok(())
}

/// One row in a table `t`, in a database that is not a fork.
fn one_row_elsewhere() -> rusqlite::Result<Connection> {
    let stock = Connection::open_in_memory()?;
    stock.execute_batch(
        "CREATE TABLE t(id INTEGER PRIMARY KEY, v INTEGER NOT NULL);
         INSERT INTO t VALUES (1, 77);",
    )?;
    Ok(stock)
}

#[test]
fn a_fork_whose_main_was_replaced_is_not_frozen() -> Result<(), Error> {
    let (_db, base) = seeded(10)?;
    let mut stock = one_row_elsewhere()?;
    let image = stock.serialize("main")?.to_vec();

    let mut fork = base.fork()?;
    fork.snapshot()?;
    fork.conn_mut().deserialize_read_exact("main", image.as_slice(), image.len(), false)?;
    // The connection now reads the image, and the fork's file still holds
    // the ten rows: a snapshot of it would be a state the caller left.
    assert_eq!(count(fork.conn())?, 1);
    assert!(matches!(fork.snapshot(), Err(Error::MainReplaced)));
    assert!(matches!(fork.fork(), Err(Error::MainReplaced)));
    assert!(matches!(fork.into_snapshot(), Err(Error::MainReplaced)));
    assert_eq!(base.read(count)?, 10);
    Ok(())
}

#[test]
fn a_database_is_copied_into_a_fork_with_the_backup_api() -> Result<(), Error> {
    let (_db, base) = seeded(10)?;
    let stock = one_row_elsewhere()?;
    let mut fork = base.fork()?;
    {
        let backup = rusqlite::backup::Backup::new(&stock, fork.conn_mut())?;
        backup.run_to_completion(64, std::time::Duration::ZERO, None)?;
    }
    // The copy went through the fork's file, so it is in the snapshot.
    assert_eq!(sum_v(fork.conn())?, 77);
    let copied = fork.into_snapshot()?;
    assert_eq!(copied.read(sum_v)?, 77);
    copied.read(integrity_ok)?;
    assert_eq!(base.read(count)?, 10);
    Ok(())
}

/// A file of the disk as SQLite takes it in a URI, with the VFS of the
/// operating system named: a statement on a fork opens files with the
/// fork's VFS unless told otherwise.
fn uri_on_disk(path: &std::path::Path) -> String {
    let path = path.to_str().expect("a temporary path that is text").replace('\\', "/");
    let path = path.replace('%', "%25").replace(' ', "%20").replace('#', "%23").replace('?', "%3f");
    let vfs = if cfg!(windows) { "win32" } else { "unix" };
    format!("file:///{}?vfs={vfs}", path.trim_start_matches('/'))
}

fn cannot_open<T>(result: rusqlite::Result<T>) -> bool {
    matches!(
        result,
        Err(rusqlite::Error::SqliteFailure(e, _)) if e.code == rusqlite::ErrorCode::CannotOpen
    )
}

/// What the README says of `ATTACH` and `VACUUM INTO`, held to it.
#[test]
fn a_file_of_the_disk_is_reached_by_a_uri_and_not_by_a_plain_path() -> Result<(), Error> {
    let dir = std::env::temp_dir();
    let other = dir.join(format!("forklite-attach-{}.db", std::process::id()));
    let copy = dir.join(format!("forklite-vacuum-{}.db", std::process::id()));
    std::fs::remove_file(&other).ok();
    std::fs::remove_file(&copy).ok();
    Connection::open(&other)?.execute_batch("CREATE TABLE h(x); INSERT INTO h VALUES (7);")?;
    let plain = |path: &std::path::Path| path.to_str().expect("a path that is text").to_owned();

    let (_db, base) = seeded(10)?;
    let fork = base.fork()?;
    let conn = fork.conn();

    // A plain path is opened with the VFS of the fork, which has no such
    // file: on a fork, and on a pooled connection.
    assert!(cannot_open(conn.execute("ATTACH DATABASE ?1 AS other", [plain(&other)])));
    assert!(cannot_open(conn.execute("VACUUM INTO ?1", [plain(&copy)])));
    assert!(!copy.exists());
    let pooled = base.read(|conn| conn.execute("ATTACH DATABASE ?1 AS other", [plain(&other)]));
    let Err(Error::Sqlite(refused)) = pooled else { panic!("a plain path was attached") };
    assert!(cannot_open::<()>(Err(refused)));

    // What holds no file attaches as in any SQLite.
    conn.execute_batch(
        "ATTACH ':memory:' AS mem; DETACH mem; ATTACH '' AS scratch; DETACH scratch;",
    )?;

    // The URI names the operating system's VFS, and the file is read and
    // written.
    conn.execute("ATTACH DATABASE ?1 AS other", [uri_on_disk(&other)])?;
    assert_eq!(conn.query_row("SELECT x FROM other.h", [], |row| row.get::<_, i64>(0))?, 7);
    conn.execute_batch("INSERT INTO other.h SELECT COUNT(*) FROM t; DETACH other;")?;
    conn.execute("VACUUM INTO ?1", [uri_on_disk(&copy)])?;
    drop(fork);

    let sum = |path: &std::path::Path, sql: &str| -> rusqlite::Result<i64> {
        Connection::open(path)?.query_row(sql, [], |row| row.get(0))
    };
    let written = sum(&other, "SELECT SUM(x) FROM h");
    let copied = sum(&copy, "SELECT COUNT(*) FROM t");
    std::fs::remove_file(&other).ok();
    std::fs::remove_file(&copy).ok();
    assert_eq!(written?, 17);
    assert_eq!(copied?, 10);
    Ok(())
}

#[test]
fn json_and_fts5_work_through_the_vfs() -> Result<(), Error> {
    let db = Db::new(Options::default())?;
    let fork = db.fork()?;
    let conn = fork.conn();
    conn.execute_batch(
        "CREATE VIRTUAL TABLE docs USING fts5(body);
         INSERT INTO docs VALUES ('copy on write fork'), ('plain memcpy clone');",
    )?;
    let hits: i64 =
        conn.query_row("SELECT COUNT(*) FROM docs WHERE docs MATCH 'fork'", [], |r| r.get(0))?;
    assert_eq!(hits, 1);
    let field: i64 =
        conn.query_row("SELECT json_extract('{\"a\":{\"b\":7}}', '$.a.b')", [], |r| r.get(0))?;
    assert_eq!(field, 7);
    integrity_ok(conn)?;
    Ok(())
}

#[test]
fn forks_run_on_other_threads() -> Result<(), Error> {
    let (_db, base) = seeded(400)?;
    let handles: Vec<_> = (0..8i64)
        .map(|n| {
            let base = base.clone();
            std::thread::spawn(move || -> Result<i64, Error> {
                let (_, snap) = base.apply(|tx| tx.execute("UPDATE t SET v = ?1", [n]))?;
                snap.read(sum_v)
            })
        })
        .collect();
    for (n, handle) in handles.into_iter().enumerate() {
        assert_eq!(handle.join().expect("thread panicked")?, 400 * n as i64);
    }
    Ok(())
}

const HOUR: Option<Duration> = Some(Duration::from_secs(3600));

/// The bytes of a database `sql` makes.
fn image_from(sql: &str) -> Result<Vec<u8>, Error> {
    let fork = Db::new(Options::default())?.fork()?;
    fork.conn().execute_batch(sql)?;
    Ok(fork.into_snapshot()?.export_bytes())
}

/// `image` as a database of its own, whose diffs have `deadline`.
fn within(image: &[u8], deadline: Option<Duration>) -> Result<Snapshot, Error> {
    Ok(Db::import_bytes(image, Options { deadline, ..Options::default() })?.head())
}

/// Rows `1..=n` of a table `t`, with `v` in the column of that name.
fn filled(n: u32, v: &str) -> String {
    format!(
        "CREATE TABLE t(id INTEGER PRIMARY KEY, v);
         WITH RECURSIVE c(x) AS (SELECT 1 UNION ALL SELECT x + 1 FROM c WHERE x < {n})
         INSERT INTO t SELECT x, {v} FROM c;"
    )
}

fn is_interrupt<T>(result: &Result<T, Error>) -> bool {
    matches!(result, Err(Error::Sqlite(why))
        if why.sqlite_error_code() == Some(rusqlite::ErrorCode::OperationInterrupted))
}

/// The two hold the same rows and share no page, so the diff reads all of
/// both and never has a row of an answer to stop at: it is SQLite that has
/// to be stopped.
#[test]
fn a_diff_of_two_large_snapshots_is_stopped_when_its_time_is_up() -> Result<(), Error> {
    let image = image_from(&filled(200_000, "'the same'"))?;
    let short = Some(Duration::from_millis(5));
    let stopped = within(&image, short)?.diff(&within(&image, short)?);
    assert!(is_interrupt(&stopped), "{:?}", stopped.map(|diff| diff.is_empty()));
    assert!(within(&image, HOUR)?.diff(&within(&image, HOUR)?)?.is_empty());
    Ok(())
}

/// Wherever the time runs out, what comes back is the whole answer or the
/// error, and nothing between the two.
#[test]
fn a_diff_that_is_stopped_gives_no_part_of_its_answer() -> Result<(), Error> {
    let first = image_from(&(filled(9_000, "x") + "CREATE TABLE gone(x);"))?;
    let second = image_from(
        &(filled(12_000, "x")
            + "DELETE FROM t WHERE id <= 3000;
               UPDATE t SET v = -v WHERE id <= 6000;
               CREATE TABLE u(x); INSERT INTO u SELECT v FROM t;"),
    )?;
    let started = Instant::now();
    let whole = within(&first, None)?.diff(&within(&second, None)?)?;
    let took = started.elapsed();
    let of_t = &whole.tables[0];
    assert_eq!((of_t.deleted.len(), of_t.inserted.len(), of_t.updated.len()), (3000, 3000, 3000));

    let mut stopped = 0;
    for part in 0..20 {
        let first = within(&first, Some(took * part / 20))?;
        match first.diff(&within(&second, None)?) {
            Ok(diff) => assert!(diff == whole, "a part of the answer after {part}/20 of its time"),
            late => {
                assert!(is_interrupt(&late), "{part}/20: {:?}", late.map(|_| ()));
                stopped += 1;
            }
        }
    }
    assert!(stopped > 0);
    Ok(())
}

#[test]
fn a_diff_of_two_databases_has_the_smaller_of_their_deadlines() -> Result<(), Error> {
    let (first, second) = (image_from(&filled(3, "x"))?, image_from(&filled(4, "x"))?);
    let none_left = Some(Duration::ZERO);
    for (a, b, enough) in [
        (None, None, true),
        (HOUR, None, true),
        (None, HOUR, true),
        (HOUR, HOUR, true),
        (none_left, None, false),
        (None, none_left, false),
        (none_left, HOUR, false),
        (HOUR, none_left, false),
    ] {
        let (first, second) = (within(&first, a)?, within(&second, b)?);
        let result = first.diff(&second);
        if enough {
            assert_eq!(result?.tables[0].inserted.len(), 1, "{a:?} and {b:?}");
        } else {
            assert!(is_interrupt(&result), "{a:?} and {b:?}: {result:?}");
            // Pages that are all shared are equal however little time there is.
            assert!(first.diff(&first.clone())?.is_empty());
            assert!(second.diff(&second)?.is_empty());
        }
    }
    // No row and no table to look at the time before.
    let (one, two) = (image_from("PRAGMA user_version=1")?, image_from("PRAGMA user_version=2")?);
    assert!(within(&one, HOUR)?.diff(&within(&two, HOUR)?)?.is_empty());
    assert!(is_interrupt(&within(&one, none_left)?.diff(&within(&two, None)?)));
    Ok(())
}

/// The caller's `on_connect` is part of opening the connection of a diff,
/// and the longest part when the caller makes it so. Its SQL is stopped,
/// and the time of its own code counts.
#[test]
fn the_opening_of_its_connection_is_in_the_time_of_a_diff() -> Result<(), Error> {
    const BUDGET: Duration = Duration::from_secs(1);
    /// What the hook does: nothing, long SQL, or something else for long.
    static DOES: AtomicU32 = AtomicU32::new(0);
    static SQL_ENDED: AtomicBool = AtomicBool::new(false);
    let on_connect: ConnectHook = Arc::new(|conn| {
        match DOES.load(Ordering::Relaxed) {
            0 => {}
            1 => {
                // Ends by itself, but after many times the budget.
                conn.execute_batch(
                    "WITH RECURSIVE c(x) AS (SELECT 1 UNION ALL SELECT x + 1 FROM c \
                     WHERE x < 60000000) SELECT count(*) FROM c",
                )?;
                SQL_ENDED.store(true, Ordering::Relaxed);
            }
            _ => std::thread::sleep(BUDGET + Duration::from_millis(50)),
        }
        Ok(())
    });
    let opts =
        Options { deadline: Some(BUDGET), on_connect: Some(on_connect), ..Options::default() };
    let fork = Db::new(opts)?.fork()?;
    let empty = fork.snapshot()?;
    fork.conn().execute_batch("PRAGMA user_version=1")?;
    let numbered = fork.snapshot()?;
    fork.conn().execute_batch(&filled(3, "x"))?;
    let first = fork.snapshot()?;
    fork.conn().execute_batch("DELETE FROM t WHERE id = 2")?;
    let second = fork.into_snapshot()?;

    let whole = first.diff(&second)?;
    assert_eq!(whole.tables[0].deleted.len(), 1);
    for does in [1, 2] {
        DOES.store(does, Ordering::Relaxed);
        let stopped = first.diff(&second);
        assert!(is_interrupt(&stopped), "{does}: {stopped:?}");
        assert!(!SQL_ENDED.load(Ordering::Relaxed), "the SQL of the hook ran to its end");
        // The next diff has a time of its own, and so has the next call.
        DOES.store(0, Ordering::Relaxed);
        assert_eq!(first.diff(&second)?, whole);
        assert_eq!(second.read(count)?, 2);
    }
    // With no row and no table to read after the opening, the answer is
    // late all the same.
    assert!(empty.diff(&numbered)?.is_empty());
    DOES.store(2, Ordering::Relaxed);
    let late = empty.diff(&numbered);
    assert!(is_interrupt(&late), "{late:?}");
    Ok(())
}

/// The query that no statistics slow down is the deeper expression. Where
/// `on_connect` allows none that deep, the other one answers.
#[test]
fn a_limit_that_on_connect_sets_is_no_more_in_the_way_of_a_diff_for_its_statistics()
-> Result<(), Error> {
    // What SQLite recommends for a database that is not trusted.
    let shallow: ConnectHook = Arc::new(|conn| {
        conn.set_limit(Limit::SQLITE_LIMIT_EXPR_DEPTH, 10)?;
        Ok(())
    });
    let columns = (0..14).map(|i| format!(", c{i}")).collect::<String>();
    let filled = |v: &str| {
        image_from(&format!(
            "CREATE TABLE t(id INTEGER PRIMARY KEY, v{columns});
             INSERT INTO t(id, v) VALUES (1, 'a'); ANALYZE;
             INSERT INTO t(id, v) VALUES (2, 'a'), (3, '{v}');"
        ))
    };
    let (first, second) = (filled("a")?, filled("b")?);
    let whole = within(&first, None)?.diff(&within(&second, None)?)?;
    assert_eq!(whole.tables.len(), 1);
    let under = |image: &[u8]| {
        let on_connect = Some(shallow.clone());
        Ok::<_, Error>(
            Db::import_bytes(image, Options { on_connect, ..Options::default() })?.head(),
        )
    };
    assert_eq!(under(&first)?.diff(&under(&second)?)?, whole);
    Ok(())
}
