//! End-to-end checks that SQLite works on top of the copy-on-write VFS.

#[expect(dead_code, reason = "the random SQL is used here, and the comparison with a twin is not")]
mod common;

use std::collections::{BTreeMap, BTreeSet};
use std::fs;
use std::io::ErrorKind;
use std::path::{Path, PathBuf};
use std::process::{Child, Command, Stdio};
use std::sync::atomic::{AtomicBool, AtomicU32, AtomicUsize, Ordering};
use std::sync::{Arc, Mutex};
use std::thread;
use std::time::{Duration, Instant};

use forklite::rusqlite::limits::Limit;
use forklite::rusqlite::types::Value;
use forklite::rusqlite::{self, Connection};
use forklite::{
    ConnectHook, Db, Diff, DiffCoverage, DiffPreview, DiffRow, Error, Fork, NotCompared, Options,
    PreviewLimits, PreviewRow, PreviewSchemaRow, SchemaRow, Snapshot, TableClass, TableSummary,
};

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

/// An empty directory for one test, removed with what the test leaves in it.
struct ScratchDirectory(PathBuf);

impl ScratchDirectory {
    fn new(name: &str) -> Self {
        let path = std::env::temp_dir().join(format!("forklite-{name}-{}", std::process::id()));
        fs::remove_dir_all(&path).ok();
        fs::create_dir(&path).unwrap();
        ScratchDirectory(path)
    }

    /// The names of what is there, in order.
    fn names(&self) -> Vec<String> {
        let mut names: Vec<String> = fs::read_dir(&self.0)
            .unwrap()
            .map(|entry| entry.unwrap().file_name().into_string().unwrap())
            .collect();
        names.sort();
        names
    }
}

impl Drop for ScratchDirectory {
    fn drop(&mut self) {
        if fs::remove_dir_all(&self.0).is_err() && cfg!(windows) {
            // A test can have left an access list that lets nobody do that.
            let me = format!("{}:(OI)(CI)F", std::env::var("USERNAME").unwrap_or_default());
            let mut icacls = Command::new("icacls");
            icacls.arg(&self.0).args(["/grant", &me, "/T", "/C", "/Q"]).output().ok();
            fs::remove_dir_all(&self.0).ok();
        }
    }
}

/// Holds an export to `path` to being refused by a rule of the library, and
/// gives what it said.
fn refused(snapshot: &Snapshot, path: &Path) -> String {
    match snapshot.export_file(path) {
        Err(Error::Io(e)) if e.kind() == ErrorKind::InvalidInput => e.to_string(),
        other => panic!("the export to {} gave {other:?}", path.display()),
    }
}

/// Set for a test that a test starts again in a process of its own.
const AGAIN: &str = "FORKLITE_TEST_AGAIN";

/// What starts this program again with nothing but the test `name`, in
/// `directory`, where the test finds [`AGAIN`] set.
fn again(name: &str, directory: &Path) -> Command {
    let mut command = Command::new(std::env::current_exe().unwrap());
    command.args([name, "--exact", "--nocapture"]).current_dir(directory).env(AGAIN, "1");
    command
}

fn is_again() -> bool {
    std::env::var_os(AGAIN).is_some()
}

/// A process that does not outlive the test that started it, however the
/// test ends.
struct Ended(Child);

impl Drop for Ended {
    fn drop(&mut self) {
        self.0.kill().ok();
        self.0.wait().ok();
    }
}

#[test]
fn an_export_replaces_what_the_file_held_and_not_the_file() -> Result<(), Error> {
    let scratch = ScratchDirectory::new("replaced");
    let (path, other_name) = (&scratch.0.join("out.db"), &scratch.0.join("other-name.db"));
    let longer = vec![0xA5; 3 << 20];

    // Longer than the image, which is all there is afterwards.
    let head = Db::import_bytes(&image_of(700_001)?, Options::default())?.head();
    fs::write(path, &longer)?;
    exported_whole(&head, path)?;

    // A database nothing was written to is an image of no bytes.
    let empty = Db::new(Options::default())?.head();
    assert_eq!(empty.export_bytes().len(), 0);
    exported_whole(&empty, path)?;

    // Another file is put in the place of the one that was there, which its
    // second name still shows.
    fs::write(path, &longer)?;
    fs::hard_link(path, other_name)?;
    exported_whole(&head, path)?;
    assert!(fs::read(other_name)? == longer, "the file that was replaced was written to");
    assert_eq!(scratch.names(), ["other-name.db", "out.db"]);
    Ok(())
}

/// A file name alone is a path in the working directory, and which one that
/// is the export asks once. Only a process of its own can choose it and
/// change it.
#[test]
fn an_export_to_a_name_alone_goes_to_the_working_directory() -> Result<(), Error> {
    if is_again() {
        let (_db, base) = seeded(50)?;
        exported_whole(&base, Path::new("out.db"))?;
        exported_whole(&base, Path::new("out.db"))?;
        let here = std::env::current_dir()?;
        let exporting = AtomicBool::new(true);
        return thread::scope(|threads| {
            threads.spawn(|| {
                while exporting.load(Ordering::Relaxed) {
                    std::env::set_current_dir(here.join("elsewhere")).unwrap();
                    std::env::set_current_dir(&here).unwrap();
                }
            });
            let exported = (0..100).try_for_each(|_| base.export_file("out.db"));
            exporting.store(false, Ordering::Relaxed);
            exported
        });
    }
    let scratch = ScratchDirectory::new("name-alone");
    let elsewhere = scratch.0.join("elsewhere");
    fs::create_dir(&elsewhere)?;
    let name = "an_export_to_a_name_alone_goes_to_the_working_directory";
    let done = again(name, &scratch.0).output()?;
    assert!(done.status.success(), "{}", String::from_utf8_lossy(&done.stderr));
    fs::remove_file(elsewhere.join("out.db")).ok();
    fs::remove_dir(&elsewhere)?;
    assert_eq!(scratch.names(), ["out.db"]);
    Ok(())
}

/// A process on Unix can have a limit on the length of a file, and the test
/// runs again in one that has it. For Windows, which has none, a test in
/// `db/replace.rs` fails the write itself.
#[cfg(unix)]
#[test]
fn an_export_that_fails_partway_leaves_the_file_that_was_there() -> Result<(), Error> {
    if is_again() {
        let head = Db::import_bytes(&image_of(3 << 20)?, Options::default())?.head();
        let Err(Error::Io(error)) = head.export_file("out.db") else {
            panic!("a file longer than the limit was exported");
        };
        assert_eq!(error.kind(), ErrorKind::FileTooLarge, "{error}");
        return Ok(());
    }
    let scratch = ScratchDirectory::new("partway");
    let (path, old) = (scratch.0.join("out.db"), seeded(50)?.1.export_bytes());
    fs::write(&path, &old)?;
    // Without the trap the system ends the process that writes too much. A
    // block is 512 bytes, or 1024 in some shells: 1 MiB or 2, of 3 MB.
    let again = again("an_export_that_fails_partway_leaves_the_file_that_was_there", &scratch.0);
    let done = Command::new("sh")
        .args(["-c", "trap '' XFSZ && ulimit -f 2048 && exec \"$@\"", "sh"])
        .arg(again.get_program())
        .args(again.get_args())
        .current_dir(&scratch.0)
        .env(AGAIN, "1")
        .output()?;
    assert!(done.status.success(), "{}", String::from_utf8_lossy(&done.stderr));
    let left = fs::read(&path)?;
    assert!(left == old, "{} bytes are left of a file of {}", left.len(), old.len());
    assert_eq!(scratch.names(), ["out.db"], "the temporary file is still there");
    Ok(())
}

/// A temporary file can be seen, and the next one of the process has the next
/// number. An export goes to that name, to the same in capitals, which some
/// systems take for it, and to the short name that Windows gives a file whose
/// own is long. Whoever looks at the destination finds the whole image or
/// nothing, and not a file that is empty either.
#[test]
fn an_export_to_a_name_of_its_temporary_file_is_never_found_unfinished() -> Result<(), Error> {
    let name = "an_export_to_a_name_of_its_temporary_file_is_never_found_unfinished";
    if !is_again() {
        // In a process of its own, where no other test exports.
        let scratch = ScratchDirectory::new("own-name");
        let done = again(name, &scratch.0).output()?;
        assert!(done.status.success(), "{}", String::from_utf8_lossy(&done.stderr));
        return Ok(());
    }
    let image = image_of(1 << 20)?;
    let head = Db::import_bytes(&image, Options::default())?.head();
    let watched = |path: &Path, look: &(dyn Fn() + Sync)| {
        let exporting = AtomicBool::new(true);
        thread::scope(|threads| {
            threads.spawn(|| {
                while exporting.load(Ordering::Relaxed) {
                    look();
                }
            });
            let exported = head.export_file(path);
            exporting.store(false, Ordering::Relaxed);
            exported
        })
    };
    fs::create_dir("first")?;
    for round in 0..150 {
        let seen = Mutex::new(None);
        // One is seen in the first of these, or in the next few.
        for _ in 0..1000 {
            if seen.lock().unwrap().is_some() {
                break;
            }
            watched(Path::new("first/out.db"), &|| {
                let names = fs::read_dir("first").unwrap().map(|file| file.unwrap().file_name());
                let temporary = names.map(|name| name.into_string().unwrap());
                if let Some(name) = temporary.into_iter().find(|name| name.ends_with(".tmp")) {
                    *seen.lock().unwrap() = Some(name);
                }
            })?;
        }
        let seen = seen.into_inner().unwrap().expect("no temporary file beside the destination");
        let seen = seen.trim_end_matches(".tmp");
        // Its number is the last one in it.
        let before = seen.trim_end_matches(|c: char| c.is_ascii_digit());
        let digits = seen.len() - before.len();
        let next = seen[before.len()..].parse::<u64>().unwrap() + 1;
        let next = format!("{before}{next:0digits$}.tmp");
        let name = match round % 3 {
            0 => next,
            1 => next.to_uppercase(),
            _ => format!("{}~1.TMP", next.to_uppercase().split_at(6).0),
        };
        let directory = Path::new("round").join(round.to_string());
        fs::create_dir_all(&directory)?;
        let path = &directory.join(name);
        // The length is known even if the file cannot be opened.
        watched(path, &|| {
            if let Ok(found) = fs::symlink_metadata(path) {
                assert_eq!(found.len(), image.len() as u64, "{} was found", path.display());
            }
        })?;
        assert!(fs::read(path)? == image);
    }
    Ok(())
}

/// The process has no say in this, so it holds for a crash as well.
#[test]
fn a_process_that_is_killed_while_it_exports_leaves_a_whole_file() -> Result<(), Error> {
    if is_again() {
        let head = Db::import_file("image", Options::default())?.head();
        // Until this process is killed, and not for ever if it is not.
        let begun = Instant::now();
        while begun.elapsed() < Duration::from_secs(60) {
            head.export_file("out.db")?;
        }
        return Ok(());
    }
    let scratch = ScratchDirectory::new("killed");
    let (path, image) = (scratch.0.join("out.db"), image_of(16 << 20)?);
    let old = seeded(50)?.1.export_bytes();
    fs::write(scratch.0.join("image"), &image)?;
    // A process can end its export before it is killed. Such a round is done
    // again.
    let mut inside = 0;
    for round in 0..50 {
        fs::write(&path, &old)?;
        let name = "a_process_that_is_killed_while_it_exports_leaves_a_whole_file";
        let started =
            again(name, &scratch.0).stdout(Stdio::null()).stderr(Stdio::null()).spawn()?;
        let mut exporting = Ended(started);
        // Killed as soon as a file is seen with some of the bytes in it.
        let is_part = |name: &String| {
            let length = fs::metadata(scratch.0.join(name)).map_or(0, |file| file.len());
            name != "image" && ![0, old.len(), image.len()].contains(&(length as usize))
        };
        let begun = Instant::now();
        while !scratch.names().iter().any(is_part) {
            assert!(begun.elapsed() < Duration::from_secs(60), "no export was seen");
            assert!(exporting.0.try_wait()?.is_none(), "the exports ended");
        }
        drop(exporting);
        let left = fs::read(&path)?;
        assert!(left == old || left == image, "round {round} left {} bytes", left.len());
        // What it leaves says what it is.
        for name in scratch.names() {
            if name.starts_with("fork") && name.ends_with(".tmp") {
                fs::remove_file(scratch.0.join(name))?;
                inside += 1;
            }
        }
        assert_eq!(scratch.names(), ["image", "out.db"]);
        if inside == 5 {
            break;
        }
    }
    assert_eq!(inside, 5, "exports that were killed before they ended");
    exported_whole(&seeded(50)?.1, &path)
}

/// Two images, told apart by their length and by every row.
fn two_images() -> Result<[Snapshot; 2], Error> {
    let (_db, small) = seeded(1_000)?;
    let (_, large) = small.apply(|tx| {
        tx.execute_batch(
            "UPDATE t SET pad = pad || 'y';
             INSERT INTO t SELECT id + 1000, v, pad FROM t;",
        )
    })?;
    Ok([small, large])
}

/// Whether Windows gives `error` for a file that is being replaced: for a
/// moment the name is that of a file on its way out, or of none. Opening it
/// fails then, and so does replacing it a second time. No other system does
/// this. A reader here cannot tell it from an export that takes the old file
/// away first: a test in `db/replace.rs` does.
fn is_of_the_moment(error: &std::io::Error) -> bool {
    cfg!(windows) && matches!(error.kind(), ErrorKind::PermissionDenied | ErrorKind::NotFound)
}

/// What is read is always whole. That there is always something to read holds
/// on Unix.
#[test]
fn a_reader_finds_one_whole_file_or_the_other_while_exports_replace_it() -> Result<(), Error> {
    let scratch = ScratchDirectory::new("readers");
    let path = &scratch.0.join("out.db");
    let snapshots = two_images()?;
    let images = snapshots.each_ref().map(Snapshot::export_bytes);
    snapshots[0].export_file(path)?;
    let (exporting, reads) = (AtomicBool::new(true), AtomicUsize::new(0));
    thread::scope(|threads| {
        for _ in 0..2 {
            threads.spawn(|| {
                while exporting.load(Ordering::Relaxed) {
                    let file = fs::read(path);
                    if file.as_ref().is_err_and(is_of_the_moment) {
                        continue;
                    }
                    if !file.as_ref().is_ok_and(|file| images.contains(file)) {
                        // Ends the exports too, so that the test ends.
                        exporting.store(false, Ordering::Relaxed);
                        panic!("a reader found {:?} bytes, and no image", file.map(|f| f.len()));
                    }
                    reads.fetch_add(1, Ordering::Relaxed);
                }
            });
        }
        // As many as it takes for the readers to have been there.
        let mut exports = 0;
        while exporting.load(Ordering::Relaxed)
            && (exports < 100 || reads.load(Ordering::Relaxed) < 100)
        {
            let exported = snapshots[exports % 2].export_file(path);
            if exported.is_err() {
                exporting.store(false, Ordering::Relaxed);
            }
            exported?;
            exports += 1;
        }
        exporting.store(false, Ordering::Relaxed);
        Ok(())
    })
}

#[test]
fn threads_that_export_to_one_file_leave_one_whole_image() -> Result<(), Error> {
    let scratch = ScratchDirectory::new("threads");
    let path = &scratch.0.join("out.db");
    let snapshots = two_images()?;
    let images = snapshots.each_ref().map(Snapshot::export_bytes);
    for _ in 0..10 {
        thread::scope(|threads| {
            let exporting: Vec<_> = (0..4)
                .map(|thread| {
                    let snapshot = &snapshots[thread % 2];
                    threads.spawn(move || {
                        (0..5).try_for_each(|_| match snapshot.export_file(path) {
                            Err(Error::Io(e)) if is_of_the_moment(&e) => Ok(()),
                            exported => exported,
                        })
                    })
                })
                .collect();
            exporting.into_iter().try_for_each(|thread| thread.join().unwrap())
        })?;
        let left = fs::read(path)?;
        assert!(images.contains(&left), "{} bytes, which are neither image", left.len());
        assert_eq!(scratch.names(), ["out.db"]);
        // The next round begins where nothing is.
        fs::remove_file(path)?;
    }
    Ok(())
}

#[cfg(unix)]
#[test]
fn an_export_refuses_a_symbolic_link() -> Result<(), Error> {
    let scratch = ScratchDirectory::new("link");
    let (target, link) = (scratch.0.join("target"), scratch.0.join("link"));
    let (_db, base) = seeded(50)?;
    std::os::unix::fs::symlink(&target, &link)?;
    // To nothing, then to a file, then to a directory.
    assert!(refused(&base, &link).contains("is a link"));
    fs::write(&target, "what was there")?;
    assert!(refused(&base, &link).contains("is a link"));
    assert_eq!(fs::read(&target)?, b"what was there");
    fs::remove_file(&target)?;
    fs::create_dir(&target)?;
    assert!(refused(&base, &link).contains("is a link"));
    assert!(fs::symlink_metadata(&link)?.file_type().is_symlink());
    assert_eq!(scratch.names(), ["link", "target"]);
    // Only the last component is looked at.
    exported_whole(&base, &link.join("out.db"))
}

/// A rename puts the file in the place of a junction, which would leave the
/// directory it names without a name. A symbolic link takes a right to make
/// that an account does not have by default; where it can be made it is held
/// to the same.
#[cfg(windows)]
#[test]
fn an_export_refuses_a_junction_and_a_symbolic_link() -> Result<(), Error> {
    let scratch = ScratchDirectory::new("link");
    let (_db, base) = seeded(50)?;
    let (directory, junction) = (scratch.0.join("directory"), scratch.0.join("junction"));
    fs::create_dir(&directory)?;
    let made = Command::new("cmd")
        .args(["/c", "mklink", "/J", "junction", "directory"])
        .current_dir(&scratch.0)
        .output()?;
    assert!(made.status.success(), "{}", String::from_utf8_lossy(&made.stderr));
    assert!(refused(&base, &junction).contains("is a link"));
    assert!(fs::symlink_metadata(&junction)?.file_type().is_symlink());
    assert_eq!(scratch.names(), ["directory", "junction"]);

    let (target, link) = (scratch.0.join("target"), scratch.0.join("link"));
    fs::write(&target, "what was there")?;
    match std::os::windows::fs::symlink_file(&target, &link) {
        // ERROR_PRIVILEGE_NOT_HELD
        Err(e) if e.raw_os_error() == Some(1314) => {}
        made => {
            made?;
            assert!(refused(&base, &link).contains("is a link"));
            assert!(fs::symlink_metadata(&link)?.file_type().is_symlink());
        }
    }
    assert_eq!(fs::read(&target)?, b"what was there");
    // Only the last component is looked at.
    exported_whole(&base, &junction.join("out.db"))
}

/// A rename would put an ordinary file in the place of each.
#[cfg(unix)]
#[test]
fn an_export_refuses_a_pipe_a_socket_and_a_device() -> Result<(), Error> {
    use std::os::unix::fs::FileTypeExt;
    let scratch = ScratchDirectory::new("devices");
    let (_db, base) = seeded(50)?;
    let (pipe, socket) = (scratch.0.join("pipe"), scratch.0.join("socket"));
    assert!(Command::new("mkfifo").arg(&pipe).status()?.success());
    // Open at both ends, so that a library that opens it does not wait.
    let _ends = fs::File::options().read(true).write(true).open(&pipe)?;
    assert!(refused(&base, &pipe).contains("is not a regular file"));
    assert!(fs::symlink_metadata(&pipe)?.file_type().is_fifo());
    let _listener = std::os::unix::net::UnixListener::bind(&socket)?;
    assert!(refused(&base, &socket).contains("is not a regular file"));
    assert_eq!(scratch.names(), ["pipe", "socket"]);
    // Last, because a library that failed above and is run by root would
    // take these from the whole system.
    let mut devices = vec!["/dev/null"];
    if cfg!(target_os = "linux") {
        devices.push("/dev/full");
    }
    for device in devices {
        assert!(refused(&base, Path::new(device)).contains("is not a regular file"));
        assert!(fs::symlink_metadata(device)?.file_type().is_char_device());
    }
    Ok(())
}

/// The path of a device is in no directory, so no file can take its place.
#[cfg(windows)]
#[test]
fn an_export_refuses_a_device() -> Result<(), Error> {
    let (_db, base) = seeded(50)?;
    for device in ["NUL", r"\\.\NUL"] {
        fs::write(device, "x")?;
        assert!(matches!(base.export_file(device), Err(Error::Io(_))), "{device}");
    }
    Ok(())
}

#[test]
fn an_export_does_not_replace_a_file_that_is_read_only() -> Result<(), Error> {
    let scratch = ScratchDirectory::new("read-only");
    let path = &scratch.0.join("out.db");
    let (_db, base) = seeded(50)?;
    fs::write(path, "what was there")?;
    let writable = fs::metadata(path)?.permissions();
    let mut read_only = writable.clone();
    read_only.set_readonly(true);
    fs::set_permissions(path, read_only)?;
    match fs::write(path, "x") {
        // The root user of a Unix system writes to it all the same.
        Ok(()) => exported_whole(&base, path)?,
        Err(plain) => {
            let Err(Error::Io(refused)) = base.export_file(path) else {
                panic!("a file that is read-only was replaced");
            };
            assert_eq!(refused.raw_os_error(), plain.raw_os_error(), "{refused}, {plain}");
            assert_eq!(fs::read(path)?, b"what was there");
        }
    }
    assert!(fs::metadata(path)?.permissions().readonly());
    assert_eq!(scratch.names(), ["out.db"]);
    // Windows removes no file that is read-only.
    fs::set_permissions(path, writable)?;
    Ok(())
}

/// Who may read a new file is up to the process. A file that was there says
/// it for the one that takes its place.
#[cfg(unix)]
#[test]
fn an_exported_file_has_the_mode_of_the_one_it_replaces() -> Result<(), Error> {
    use std::os::unix::fs::PermissionsExt;
    let scratch = ScratchDirectory::new("mode");
    let (path, plain) = (&scratch.0.join("out.db"), &scratch.0.join("plain"));
    let mode = |path: &Path| fs::metadata(path).map(|file| file.permissions().mode() & 0o7777);
    let (_db, base) = seeded(50)?;
    fs::write(plain, "x")?;
    exported_whole(&base, path)?;
    assert_eq!(mode(path)?, mode(plain)?, "a new file is not as any other new file");
    // Less than a new file has, and more.
    for wanted in [0o600, 0o666, 0o640, 0o604] {
        fs::set_permissions(path, fs::Permissions::from_mode(wanted))?;
        exported_whole(&base, path)?;
        assert_eq!(mode(path)?, wanted, "{:o} became {:o}", wanted, mode(path)?);
    }
    Ok(())
}

/// Runs `icacls` on what is at `path`, in the scratch directory.
#[cfg(windows)]
fn icacls(scratch: &ScratchDirectory, path: &Path, arguments: &[&str]) {
    let mut command = Command::new("icacls");
    let done = command.arg(path).args(arguments).current_dir(&scratch.0).output().unwrap();
    assert!(done.status.success(), "{arguments:?}: {}", String::from_utf8_lossy(&done.stdout));
}

/// The access list of what is at `path`, as `icacls` saves it.
#[cfg(windows)]
fn access_list(scratch: &ScratchDirectory, path: &Path) -> String {
    icacls(scratch, path, &["/save", "saved"]);
    let saved = fs::read(scratch.0.join("saved")).unwrap();
    let units = saved.as_chunks().0.iter().map(|unit| u16::from_le_bytes(*unit));
    String::from_utf16(&units.collect::<Vec<_>>()).unwrap()
}

/// Gives the directory at `path` a list of these `entries` and no other. The
/// first call is for the ones it was made with: they are not marked as
/// inherited if the directory it is in hands none down, and the second would
/// leave them. One for the administrators lets a test that runs as one do
/// what it is not to.
#[cfg(windows)]
fn let_only(scratch: &ScratchDirectory, path: &Path, entries: &[&str]) {
    icacls(scratch, path, &["/reset"]);
    icacls(scratch, path, &[&["/inheritance:r", "/grant:r"], entries].concat());
    let list = access_list(scratch, path);
    assert_eq!(list.matches("(").count(), entries.len(), "{list}");
}

/// In a directory that lets everybody do everything with its files. The list
/// is compared as `icacls` saves it, with what is inherited and whether
/// anything is.
#[cfg(windows)]
#[test]
fn an_exported_file_has_the_access_list_of_the_one_it_replaces() -> Result<(), Error> {
    let scratch = ScratchDirectory::new("access-list");
    let (open, elsewhere) = (scratch.0.join("open"), scratch.0.join("elsewhere"));
    let path = &open.join("out.db");
    let list = |path: &Path| access_list(&scratch, path);
    fs::create_dir(&open)?;
    fs::create_dir(&elsewhere)?;
    let user = std::env::var("USERNAME").unwrap();
    let (me, all_for_me) = (&format!("{user}:F"), &format!("{user}:(OI)(CI)F"));
    // S-1-1-0 is everybody, S-1-5-32-545 the users of the machine.
    let_only(&scratch, &open, &[all_for_me, "*S-1-1-0:(OI)(CI)F"]);
    let_only(&scratch, &elsewhere, &[all_for_me, "*S-1-5-32-545:(OI)(CI)R"]);

    let (_db, base) = seeded(50)?;
    let shapes: [(&str, &[&str]); 4] = [
        ("inherited", &[]),
        ("inherited, and an entry of its own", &["/deny", "*S-1-5-32-546:W"]),
        ("a copy of what was inherited", &["/inheritance:d"]),
        ("for one user", &["/inheritance:r", "/grant:r", me]),
    ];
    for (shape, arguments) in shapes {
        // A file that is moved keeps the list it had, so what is inherited
        // is not from the directory it is in.
        let made = elsewhere.join("out.db");
        fs::write(&made, "what was there")?;
        if !arguments.is_empty() {
            icacls(&scratch, &made, arguments);
        }
        fs::rename(made, path)?;
        let old = list(path);
        exported_whole(&base, path)?;
        assert_eq!(list(path), old, "{shape}");
        assert!(!old.contains(";;;WD)"), "{old}");
        fs::remove_file(path)?;
    }
    // Where nothing is, the directory says it.
    exported_whole(&base, path)?;
    let new = list(path);
    assert!(new.contains(";;;WD)"), "{new}");
    Ok(())
}

/// As a plain write is, whether or not there is a file of that name. An
/// export that made one would look for a journal of another name.
#[test]
fn an_export_to_a_path_that_ends_as_a_directory_does_is_refused() -> Result<(), Error> {
    let scratch = ScratchDirectory::new("ends-as-directory");
    let (_db, base) = seeded(50)?;
    let ends: &[&str] = if cfg!(windows) { &["/", "\\"] } else { &["/", "/."] };
    for file in ["out.db", "new.db"] {
        fs::write(scratch.0.join("out.db"), "what was there")?;
        for end in ends {
            let path = format!("{}{end}", scratch.0.join(file).display());
            assert!(fs::write(&path, "x").is_err(), "{path}");
            assert!(matches!(base.export_file(&path), Err(Error::Io(_))), "{path}");
            assert_eq!(scratch.names(), ["out.db"]);
            assert_eq!(fs::read(scratch.0.join("out.db"))?, b"what was there");
        }
    }
    Ok(())
}

/// Windows finds a file by its short name too. The export does with it what
/// a plain write does: the file keeps its own name, which is also that of
/// its log.
#[cfg(windows)]
#[test]
fn an_export_to_the_short_name_of_a_file_leaves_it_its_own() -> Result<(), Error> {
    let scratch = ScratchDirectory::new("short-name");
    let (_db, base) = seeded(50)?;
    let (own, short) = ("a long name of a database.db", scratch.0.join("ALONGN~1.DB"));
    fs::write(scratch.0.join(own), "what was there")?;
    if !short.exists() {
        // Volumes can be set to give none. The one these tests run on for a
        // pull request is not.
        assert!(std::env::var_os("CI").is_none(), "no short names here");
        eprintln!("not tested, for want of short names");
        return Ok(());
    }
    fs::write(scratch.0.join(format!("{own}-wal")), "a log")?;
    assert!(refused(&base, &short).contains(&format!("{own}-wal")));
    assert_eq!(fs::read(scratch.0.join(own))?, b"what was there");
    fs::remove_file(scratch.0.join(format!("{own}-wal")))?;
    // By the short name, by the own one in capitals, and by a second one.
    fs::hard_link(scratch.0.join(own), scratch.0.join("another name of it.db"))?;
    for path in [short.clone(), scratch.0.join(own.to_uppercase()), short] {
        exported_whole(&base, &path)?;
        assert_eq!(scratch.names(), [own, "another name of it.db"]);
    }
    exported_whole(&base, &scratch.0.join("Another Name of it.db"))?;
    assert_eq!(scratch.names(), [own, "another name of it.db"]);
    Ok(())
}

/// Runs a line of Python, which can read and set the attributes that hold
/// an access list, with the rest of `arguments`.
#[cfg(target_os = "linux")]
fn python(line: &str, arguments: &[&std::ffi::OsStr]) -> Result<String, String> {
    let done = Command::new("python3").args(["-c", line]).args(arguments).output();
    let done = done.map_err(|e| e.to_string())?;
    let (out, err) = (String::from_utf8_lossy(&done.stdout), String::from_utf8_lossy(&done.stderr));
    if done.status.success() { Ok(out.trim().to_owned()) } else { Err(err.into_owned()) }
}

/// The group in the mode of a file with an access list is the most that the
/// entries of the list let anybody do. Without the list it is what the group
/// may do, and the list here gives the group nothing. A directory can have a
/// list for new files, which a file that had none must not end with.
#[cfg(target_os = "linux")]
#[test]
fn an_exported_file_has_the_access_list_of_the_one_it_replaces() -> Result<(), Error> {
    use std::os::unix::fs::PermissionsExt;
    // Entries for the owner, for the user 12345, for the group, the mask and
    // an entry for the others: a kind, three bits and a number.
    const SET: &str = "import os, struct, sys
entries = [(1, 6), (2, int(sys.argv[3])), (4, 0), (16, int(sys.argv[3])), (32, 0)]
entries = [struct.pack('<HHI', kind, may, 12345 if kind == 2 else 2**32 - 1) for kind, may in entries]
os.setxattr(sys.argv[1], sys.argv[2], struct.pack('<I', 2) + b''.join(entries))";
    const GET: &str = "import os, sys
name = 'system.posix_acl_access'
print(os.getxattr(sys.argv[1], name).hex() if name in os.listxattr(sys.argv[1]) else 'none')";
    let scratch = ScratchDirectory::new("access-list");
    let path = &scratch.0.join("out.db");
    let set = |path: &Path, name: &str, may: &str| {
        python(SET, &[path.as_os_str(), name.as_ref(), may.as_ref()])
    };
    let list = |path: &Path| python(GET, &[path.as_os_str()]).unwrap();
    let mode = |path: &Path| fs::metadata(path).unwrap().permissions().mode() & 0o777;
    let (_db, base) = seeded(50)?;

    fs::write(path, "what was there")?;
    if let Err(why) = set(path, "system.posix_acl_access", "4") {
        // The machine that runs the tests for a pull request has both.
        assert!(std::env::var_os("CI").is_none(), "no Python or no access lists here: {why}");
        eprintln!("not tested, for want of Python or of access lists: {why}");
        return Ok(());
    }
    let old = list(path);
    assert_eq!((old.len(), mode(path)), (88, 0o640));
    exported_whole(&base, path)?;
    assert_eq!((list(path), mode(path)), (old.clone(), 0o640));

    // From here on the directory has a list for new files.
    set(&scratch.0, "system.posix_acl_default", "6").unwrap();
    exported_whole(&base, path)?;
    assert_eq!((list(path), mode(path)), (old, 0o640));
    fs::remove_file(path)?;
    exported_whole(&base, path)?;
    let plain = scratch.0.join("plain");
    fs::write(&plain, "x")?;
    assert_ne!(list(&plain), "none");
    assert_eq!((list(path), mode(path)), (list(&plain), mode(&plain)), "a new file");

    let moved = scratch.0.with_extension("moved");
    fs::write(&moved, "what was there")?;
    fs::set_permissions(&moved, fs::Permissions::from_mode(0o640))?;
    fs::rename(&moved, path)?;
    assert_eq!(list(path), "none");
    exported_whole(&base, path)?;
    assert_eq!((list(path).as_str(), mode(path)), ("none", 0o640));
    assert_eq!(scratch.names(), ["out.db", "plain"]);
    Ok(())
}

/// The list of macOS is asked before the mode, and `chmod` sets it.
#[cfg(target_os = "macos")]
#[test]
fn an_exported_file_has_the_access_list_of_the_one_it_replaces() -> Result<(), Error> {
    let scratch = ScratchDirectory::new("access-list");
    let path = &scratch.0.join("out.db");
    let chmod = |path: &Path, arguments: &[&str]| {
        assert!(Command::new("chmod").args(arguments).arg(path).status().unwrap().success());
    };
    let list = |path: &Path| {
        let listed = Command::new("ls").arg("-le").arg(path).output().unwrap();
        let listed = String::from_utf8(listed.stdout).unwrap();
        listed.lines().skip(1).map(str::trim).collect::<Vec<_>>().join(", ")
    };
    let (_db, base) = seeded(50)?;
    fs::write(path, "what was there")?;
    chmod(path, &["+a", "user:daemon deny read"]);
    chmod(path, &["+ai", "user:nobody allow read"]);
    let old = list(path);
    assert!(old.contains("deny read") && old.contains("inherited allow read"), "{old}");
    exported_whole(&base, path)?;
    assert_eq!(list(path), old);

    // The entries of the directory are on a new file from the start.
    chmod(&scratch.0, &["+a", "user:nobody allow read,file_inherit"]);
    assert!(matches!(base.export_file(path), Err(Error::Io(_))));
    assert_eq!(list(path), old);
    fs::remove_file(path)?;
    exported_whole(&base, path)?;
    let inherited = list(path);
    assert!(inherited.contains("inherited allow read"), "{inherited}");
    exported_whole(&base, path)?;
    assert_eq!(list(path), inherited);
    assert_eq!(scratch.names(), ["out.db"]);
    Ok(())
}

/// As a directory for backups can be. A plain write worked there. The rename
/// cannot, and that is known before the image is written.
#[cfg(windows)]
#[test]
fn an_export_to_where_files_are_made_and_not_deleted_leaves_nothing() -> Result<(), Error> {
    let scratch = ScratchDirectory::new("not-deleted");
    let directory = scratch.0.join("kept");
    fs::create_dir(&directory)?;
    let me = std::env::var("USERNAME").unwrap();
    let_only(&scratch, &directory, &[&format!("{me}:(OI)(CI)(RX,W)")]);
    let (_db, base) = seeded(50)?;
    for _ in 0..2 {
        let Err(Error::Io(error)) = base.export_file(directory.join("out.db")) else {
            let list = access_list(&scratch, &directory);
            panic!("a file was renamed where none may be deleted: {list}");
        };
        assert_eq!(error.kind(), ErrorKind::PermissionDenied);
        let left: Vec<_> = fs::read_dir(&directory)?.collect();
        assert!(left.is_empty(), "{left:?}");
    }
    Ok(())
}

/// What another program left beside the file, SQLite applies to whatever
/// file has the name.
#[test]
fn an_export_is_refused_beside_a_log_or_a_journal() -> Result<(), Error> {
    let scratch = ScratchDirectory::new("beside");
    let (path, other) = (&scratch.0.join("out.db"), &scratch.0.join("other.db"));
    let beside = |suffix: &str| scratch.0.join(format!("out.db{suffix}"));
    let (_db, base) = seeded(1_500)?;
    let stock_count = |path: &Path| Connection::open(path).and_then(|stock| count(&stock));

    // The log and the journal of a database of 9 rows, as a crash leaves
    // them: copied while the connection that writes them is at work.
    let small = seeded(9)?.1;
    small.export_file(other)?;
    let writer = Connection::open(other)?;
    writer.execute_batch("PRAGMA journal_mode=WAL; UPDATE t SET v = 1;")?;
    let log = fs::read(scratch.0.join("other.db-wal"))?;
    writer.execute_batch(
        "PRAGMA journal_mode=DELETE; PRAGMA cache_size=1; PRAGMA cache_spill=1;
         BEGIN; UPDATE t SET v = 2; INSERT INTO t SELECT id + 9, v, hex(zeroblob(9000)) FROM t;",
    )?;
    let journal = fs::read(scratch.0.join("other.db-journal"))?;
    drop(writer);

    for (suffix, left) in [("-wal", &log), ("-journal", &journal)] {
        assert_ne!(left[0], 0);
        // With no file there, and with one.
        fs::remove_file(path).ok();
        fs::write(beside(suffix), left)?;
        assert!(refused(&base, path).contains(suffix));
        assert!(!path.exists());
        fs::write(path, "what was there")?;
        assert!(refused(&base, path).contains(suffix));
        assert_eq!(fs::read(path)?, b"what was there");
        assert!(&fs::read(beside(suffix))? == left, "the {suffix} file was written to");

        // Why: the image put there all the same is not what SQLite reads.
        fs::write(path, base.export_bytes())?;
        assert!(!matches!(stock_count(path), Ok(1_500)), "SQLite ignores the {suffix} file");
        fs::remove_file(beside(suffix)).ok();

        // One that starts with zeros holds nothing yet, and is refused too.
        // So is a log with nothing in it, but not a journal.
        let mut zeros = left.clone();
        zeros[..28].fill(0);
        for nothing in [&zeros[..], b""] {
            fs::write(beside(suffix), nothing)?;
            // What SQLite did above with what the file held is in the image.
            fs::write(path, base.export_bytes())?;
            if suffix == "-journal" && nothing.is_empty() {
                exported_whole(&base, path)?;
            } else {
                assert!(refused(&base, path).contains(suffix));
            }
            assert!(fs::read(beside(suffix))? == nothing);
            fs::remove_file(beside(suffix))?;
        }
    }
    Ok(())
}

/// The journals that connections leave when they close, and what the
/// documentation says to do about the one that is in the way.
#[test]
fn an_export_beside_a_journal_that_is_kept() -> Result<(), Error> {
    let scratch = ScratchDirectory::new("kept");
    let (path, journal) = (&scratch.0.join("out.db"), scratch.0.join("out.db-journal"));
    let (_db, base) = seeded(50)?;
    for (mode, stays) in [("TRUNCATE", false), ("PERSIST", true)] {
        base.export_file(path)?;
        Connection::open(path)?
            .execute_batch(&format!("PRAGMA journal_mode={mode}; UPDATE t SET v = 1;"))?;
        assert_eq!(fs::metadata(&journal)?.len() > 0, stays, "{mode}");
        if stays {
            assert!(refused(&base, path).contains("-journal"));
            assert_eq!(sum_v(&Connection::open(path)?)?, 50);
            fs::remove_file(&journal)?;
        }
        exported_whole(&base, path)?;
    }
    Ok(())
}

/// The name of a journal, or of a log too, is then longer than the system
/// takes, and SQLite has none there.
#[test]
fn an_export_to_a_name_too_long_for_a_journal_beside_it() -> Result<(), Error> {
    let (_db, base) = seeded(50)?;
    for length in [251, 255] {
        let scratch = ScratchDirectory::new("long-name");
        let name = "n".repeat(length);
        assert!(fs::write(scratch.0.join(format!("{name}-journal")), "").is_err());
        exported_whole(&base, &scratch.0.join(&name))?;
        exported_whole(&base, &scratch.0.join(&name))?;
        assert_eq!(scratch.names(), [name]);
    }
    Ok(())
}

/// Windows does not rename over a file that is open and not shared for that,
/// and SQLite does not share it. Unix does, and whoever has the old file open
/// reads it. SQLite sees that it has no name when it is to make a journal on
/// disk for it, and with none it does not look.
#[test]
fn an_export_over_a_database_that_is_open_elsewhere() -> Result<(), Error> {
    let (_db, base) = seeded(50)?;
    for (mode, told) in [("DELETE", true), ("MEMORY", false), ("OFF", false)] {
        let scratch = ScratchDirectory::new("open");
        let path = &scratch.0.join("out.db");
        seeded(9)?.1.export_file(path)?;
        let stock = Connection::open(path)?;
        stock.execute_batch(&format!("PRAGMA journal_mode={mode}"))?;
        assert_eq!(count(&stock)?, 9);
        let exported = base.export_file(path);
        let written = stock.execute_batch("INSERT INTO t VALUES (100, 0, '')");
        if cfg!(windows) {
            assert!(matches!(exported, Err(Error::Io(_))), "{exported:?}");
            written?;
            assert_eq!(count(&Connection::open(path)?)?, 10);
        } else {
            exported?;
            let code = written.err().and_then(|error| error.sqlite_extended_error_code());
            assert_eq!(code, told.then_some(rusqlite::ffi::SQLITE_READONLY_DBMOVED), "{mode}");
            assert_eq!(count(&stock)?, if told { 9 } else { 10 });
            assert_eq!(count(&Connection::open(path)?)?, 50);
        }
        assert_eq!(scratch.names(), ["out.db"]);
    }
    Ok(())
}

/// SQLite does not look for the name of the file again once it has made the
/// journal, so on Unix the commit would go to a file without one.
#[test]
fn an_export_over_a_database_in_a_transaction_is_refused() -> Result<(), Error> {
    let scratch = ScratchDirectory::new("open-transaction");
    let path = &scratch.0.join("out.db");
    seeded(9)?.1.export_file(path)?;
    let (_db, base) = seeded(50)?;
    let stock = Connection::open(path)?;
    stock.execute_batch("BEGIN; INSERT INTO t VALUES (100, 0, '')")?;
    assert_eq!(fs::read(scratch.0.join("out.db-journal"))?[0], 0);
    assert!(refused(&base, path).contains("-journal"));
    stock.execute_batch("COMMIT")?;
    assert_eq!(count(&Connection::open(path)?)?, 10);
    assert_eq!(scratch.names(), ["out.db"]);
    Ok(())
}

/// A connection in WAL mode has a log, if an empty one, and the export sees
/// that before it opens the database. On Unix a process that closes a file
/// loses its locks on it: another process would then take its connection for
/// the last one and delete the log of this one.
#[test]
fn an_export_over_a_database_in_wal_mode_takes_no_lock_from_it() -> Result<(), Error> {
    if is_again() {
        assert_eq!(count(&Connection::open("out.db")?)?, 9);
        return Ok(());
    }
    let scratch = ScratchDirectory::new("open-wal");
    let (path, log) = (&scratch.0.join("out.db"), scratch.0.join("out.db-wal"));
    seeded(9)?.1.export_file(path)?;
    let (_db, base) = seeded(50)?;
    let stock = Connection::open(path)?;
    stock.execute_batch("PRAGMA journal_mode=WAL; PRAGMA wal_checkpoint(TRUNCATE);")?;
    assert_eq!(fs::metadata(&log)?.len(), 0);
    assert!(refused(&base, path).contains("-wal"));

    let name = "an_export_over_a_database_in_wal_mode_takes_no_lock_from_it";
    let done = again(name, &scratch.0).output()?;
    assert!(done.status.success(), "{}", String::from_utf8_lossy(&done.stderr));
    assert!(log.exists(), "another process deleted the log of a connection that is open");

    stock.execute_batch("INSERT INTO t VALUES (100, 0, '')")?;
    assert_ne!(fs::metadata(&log)?.len(), 0);
    assert!(refused(&base, path).contains("-wal"));
    // The last connection takes the log with it.
    drop(stock);
    assert_eq!(count(&Connection::open(path)?)?, 10);
    exported_whole(&base, path)
}

/// A connection makes its log when it first reads. One that has not, or that
/// opens the database while the export runs, is not seen. On Unix its log is
/// then beside the new file, as the documentation says.
#[test]
fn an_export_does_not_see_a_connection_in_wal_mode_that_has_not_read() -> Result<(), Error> {
    let scratch = ScratchDirectory::new("open-unread");
    let path = &scratch.0.join("out.db");
    seeded(9)?.1.export_file(path)?;
    let (_db, base) = seeded(50)?;
    Connection::open(path)?.execute_batch("PRAGMA journal_mode=WAL")?;
    let stock = Connection::open(path)?;
    assert_eq!(scratch.names(), ["out.db"]);
    let exported = base.export_file(path);
    stock.execute_batch("INSERT INTO t VALUES (100, 0, '')")?;
    drop(stock);
    if cfg!(windows) {
        assert!(matches!(exported, Err(Error::Io(_))), "{exported:?}");
        assert_eq!(count(&Connection::open(path)?)?, 10);
        return Ok(());
    }
    exported?;
    assert!(refused(&base, path).contains("-wal"));
    let read = Connection::open(path).and_then(|stock| count(&stock));
    assert!(!matches!(read, Ok(50)), "SQLite ignores the log");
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

/// What an import gave: the bytes of the database, or the text of the error.
fn outcome(imported: Result<Db, Error>) -> Result<Vec<u8>, String> {
    imported.map(|db| db.head().export_bytes()).map_err(|error| error.to_string())
}

/// `import_file` gives back what it read while it builds the database, and
/// `import_bytes` cannot. A file of up to 16 MiB is taken in parts of 1 MiB,
/// whose edges are edges of its pages whatever their size. With 20,000,001
/// bytes more the parts are larger, and with pages of 65536 some of their
/// edges lie inside one.
#[test]
fn a_file_is_imported_as_its_bytes_are() -> Result<(), Error> {
    let scratch = Scratch::new("imported");
    let path = &scratch.0;
    let hold = |file: &[u8], what: &str| -> Result<bool, Error> {
        fs::write(path, file)?;
        let from_file = outcome(Db::import_file(path, Options::default()));
        let from_bytes = outcome(Db::import_bytes(file, Options::default()));
        assert!(from_file == from_bytes, "{what}: {:?}", from_file.err().or(from_bytes.err()));
        assert!(from_file.as_ref().is_ok_and(|held| held == file) || from_file.is_err(), "{what}");
        Ok(from_file.is_ok())
    };
    assert!(hold(&[], "an empty file")?);
    assert!(!hold(&[7; 5_000], "a file of something else")?);

    for page_size in [512, 4096, 65_536] {
        let mut stock = Connection::open_in_memory()?;
        stock.execute_batch(&format!(
            "PRAGMA page_size={page_size};
             CREATE TABLE t(id INTEGER PRIMARY KEY, v INTEGER NOT NULL, b BLOB);
             WITH RECURSIVE n(i) AS (SELECT 1 UNION ALL SELECT i + 1 FROM n WHERE i < 3000)
             INSERT INTO t SELECT i, i, randomblob(1000) FROM n;"
        ))?;
        let image = stock.serialize("main")?.to_vec();
        let whole = image.len();
        assert!(whole > 3_000_000);
        assert!(hold(&image, "a sound file")?);
        Db::import_file(path, Options::default())?.head().read(integrity_ok)?;

        for kept in [99, 100, page_size, 1 << 20, whole - page_size, whole - 1] {
            assert!(!hold(&image[..kept], &format!("{kept} bytes of {whole}"))?);
        }
        for more in [1, 4095, 4096, 1 << 20, 20_000_001] {
            let mut longer = image.clone();
            longer.extend((0..more).map(|at| at as u8));
            assert!(hold(&longer, &format!("{more} bytes more than {whole}"))?);
        }
        // The magic, the page size, the two marks of WAL mode, the change
        // counter by which SQLite takes or leaves the count of pages, that
        // count, and a byte no import looks at.
        for (at, loads) in [
            (3, false),
            (16, true),
            (18, false),
            (19, false),
            (27, true),
            (28, false),
            (whole / 2, true),
        ] {
            let mut damaged = image.clone();
            damaged[at] = if at == 18 || at == 19 { 2 } else { damaged[at] ^ 0x5A };
            let what = format!("byte {at} of {whole}, page size {page_size}");
            assert_eq!(hold(&damaged, &what)?, loads, "{what}");
            // The same in a file that was cut as well.
            hold(&damaged[..whole - 1], &format!("{what}, cut"))?;
        }
    }
    Ok(())
}

#[test]
fn a_file_that_cannot_be_read_is_not_imported() {
    let scratch = Scratch::new("absent");
    for path in [scratch.0.as_path(), &std::env::temp_dir()] {
        let plain = fs::read(path).unwrap_err();
        let Err(Error::Io(error)) = Db::import_file(path, Options::default()) else {
            panic!("{} was imported", path.display());
        };
        assert_eq!(error.raw_os_error(), plain.raw_os_error(), "{error}, {plain}");
    }
}

/// Stock SQLite on a copy of `image`, which it may write to.
fn stock_on(image: &[u8]) -> rusqlite::Result<Connection> {
    let mut stock = Connection::open_in_memory()?;
    stock.deserialize_read_exact("main", image, image.len(), false)?;
    Ok(stock)
}

/// The rows of one query, or the error SQLite has for it.
type Rows = Result<Vec<Vec<Value>>, String>;

/// Every row of the schema and of two tables, and what the integrity check
/// says. Two databases of one content give one answer, damaged or not.
fn all_of(conn: &Connection) -> Vec<Rows> {
    let rows_of = |sql: &str| -> rusqlite::Result<Vec<Vec<Value>>> {
        let mut stmt = conn.prepare(sql)?;
        let columns = stmt.column_count();
        stmt.query_map([], |row| (0..columns).map(|at| row.get(at)).collect())?.collect()
    };
    ["SELECT * FROM sqlite_schema", "SELECT * FROM t", "SELECT * FROM u", "PRAGMA integrity_check"]
        .map(|sql| rows_of(sql).map_err(|error| error.to_string()))
        .to_vec()
}

/// Images whose header has no count of pages that SQLite goes by, and that
/// end inside a page, each written to in every way there is. A connection
/// reads the bytes they lack as zeros, so the twin is stock SQLite on the
/// image with the zeros there. Where bytes that were not zeros were cut the image is damaged,
/// and the twin is damaged as much.
#[test]
fn an_image_that_ends_inside_its_last_page_is_whole_after_a_write() -> Result<(), Error> {
    // They change the first page alone, a page in the middle, the last one,
    // the number of pages up and down, and the schema.
    let writes = [
        "PRAGMA user_version = 5",
        "UPDATE t SET v = zeroblob(10) WHERE id = 3",
        "INSERT INTO u VALUES (zeroblob(300000))",
        "DELETE FROM u",
        "CREATE TABLE w(a, b); INSERT INTO w VALUES (1, 2)",
        "DROP TABLE t",
    ];
    let (mut grown, mut sound, mut damaged) = (0, 0, 0);
    for page_size in [512_usize, 1024, 2048, 4096, 8192, 16_384, 32_768, 65_536] {
        let mut stock = Connection::open_in_memory()?;
        stock.execute_batch(&format!(
            "PRAGMA page_size={page_size};
             CREATE TABLE t(id INTEGER PRIMARY KEY, v); CREATE TABLE u(v);
             WITH RECURSIVE n(i) AS (SELECT 1 UNION ALL SELECT i + 1 FROM n WHERE i < 9)
             INSERT INTO t SELECT i, zeroblob({page_size} / 3) FROM n;
             INSERT INTO u VALUES (zeroblob({page_size} * 2));"
        ))?;
        let full = stock.serialize("main")?.to_vec();
        let whole = full.len();
        // No count, and one that is not of the last change. Then cut by a
        // byte, in the middle of the page and after its first byte; and with
        // bytes after the last page, which are a page to SQLite then.
        let unsaid: [fn(&mut Vec<u8>); 2] =
            [|image| image[28..32].fill(0), |image| image[92..96].fill(0xEE)];
        for unsay in unsaid {
            for len in [whole - 1, whole - page_size / 2, whole - page_size + 1, whole + 100] {
                let mut image = full.clone();
                unsay(&mut image);
                image.resize(len, 0);
                let mut padded = image.clone();
                padded.resize(len.next_multiple_of(page_size), 0);

                let db = Db::import_bytes(&image, Options::default())?;
                let base = db.head();
                let what = format!("pages of {page_size}, {len} bytes of {whole}");
                // Nothing was written, so nothing is added, by a fork either.
                let (_, read) = base.apply(|tx| tx.query_row("SELECT 1", [], |_| Ok(())))?;
                for same in [&base, &read, &base.fork()?.into_snapshot()?] {
                    assert!(same.export_bytes() == image, "{what}: other bytes than the image");
                }

                for sql in writes {
                    let twin = stock_on(&padded)?;
                    let expected = twin.execute_batch(sql).map_err(|error| error.to_string());
                    let fork = base.fork()?;
                    let on_fork = fork.conn().execute_batch(sql).map_err(|e| e.to_string());
                    assert_eq!(on_fork, expected, "{what}: {sql}");
                    if expected.is_err() {
                        continue;
                    }
                    let begun = base.begin()?;
                    begun.conn().execute_batch(sql)?;
                    let from_fork = fork.snapshot()?;
                    assert!(from_fork.ptr_eq(&fork.snapshot()?), "{what}: {sql}: two versions");
                    let made =
                        [from_fork, base.apply(|tx| tx.execute_batch(sql))?.1, begun.commit()?];
                    let content = all_of(&twin);
                    for after in &made {
                        let bytes = after.export_bytes();
                        assert_eq!(bytes.len() % page_size, 0, "{what}: {sql}");
                        assert_eq!(after.size_bytes(), bytes.len() as u64);
                        assert_eq!(stock_says(&bytes)?, (page_size as u32, after.size_bytes()));
                        let again = Db::import_bytes(&bytes, Options::default())?.head();
                        assert!(
                            again.read(|conn| Ok(all_of(conn)))? == content,
                            "{what}: {sql}: imported again"
                        );
                        assert!(
                            after.read(|conn| Ok(all_of(conn)))? == content,
                            "{what}: {sql}: the snapshot"
                        );
                        assert!(all_of(&stock_on(&bytes)?) == content, "{what}: {sql}: exported");
                    }
                    // And the next write starts from there.
                    let (_, next) =
                        made[1].apply(|tx| tx.execute_batch("PRAGMA user_version = 6"))?;
                    Db::import_bytes(&next.export_bytes(), Options::default())?;
                    grown += 1;
                    let ok = Ok(vec![vec![Value::Text("ok".to_owned())]]);
                    if content.last() == Some(&ok) {
                        sound += 1;
                    } else {
                        damaged += 1;
                    }
                }
                assert!(base.export_bytes() == image, "{what}: the base was written to");
            }
        }
    }
    assert!(sound > 100 && damaged > 50, "{grown}: {sound} sound and {damaged} damaged");
    Ok(())
}

/// The twin on a disk of an image that lost the end of a long value. SQLite
/// can fail to read that value there, where a connection of the library reads
/// zeros. On the export of what was written to it nothing fails, and nothing
/// says that the value is not the one there was.
#[test]
fn a_value_that_lost_its_end_reads_as_zeros_and_no_check_says_so() -> Result<(), Error> {
    let scratch = ScratchDirectory::new("cut-value");
    let value = |conn: &Connection| conn.query_row("SELECT v FROM t", [], |r| r.get(0));
    let on_disk = |name: &str, image: &[u8]| -> Result<Connection, Error> {
        let path = scratch.0.join(name);
        fs::write(&path, image).expect("the scratch directory takes a file");
        Ok(Connection::open(path)?)
    };
    for page_size in [512_usize, 4096, 65_536] {
        let mut stock = Connection::open_in_memory()?;
        stock.execute_batch(&format!("PRAGMA page_size={page_size}; CREATE TABLE t(v);"))?;
        stock.execute("INSERT INTO t VALUES (?1)", [vec![7_u8; page_size * 3]])?;
        let mut image = stock.serialize("main")?.to_vec();
        image[28..32].fill(0);
        // The last page has the end of the value and is not full of it.
        image.truncate(image.len() - page_size + 100);

        let base = Db::import_bytes(&image, Options::default())?.head();
        let cut: Vec<u8> = base.read(value)?;
        let kept = cut.iter().position(|&byte| byte != 7).expect("the end is lost");
        assert_eq!(cut.len(), page_size * 3);
        assert!(cut[kept..].iter().all(|&byte| byte == 0), "pages of {page_size}");
        base.read(integrity_ok)?;

        // SQLite says the same of the file, or cannot read the value.
        let file = on_disk(&format!("{page_size}.db"), &image)?;
        integrity_ok(&file)?;
        match value(&file) {
            Ok(same) => assert!(cut == same, "pages of {page_size}"),
            Err(error) => {
                let code = error.sqlite_error_code();
                assert_eq!(code, Some(rusqlite::ErrorCode::SystemIoFailure), "{error}");
            }
        }

        let (_, written) = base.apply(|tx| tx.execute_batch("PRAGMA user_version = 5"))?;
        let file = on_disk(&format!("{page_size}-written.db"), &written.export_bytes())?;
        integrity_ok(&file)?;
        assert!(value(&file)? == cut && written.read(value)? == cut, "pages of {page_size}");
    }
    Ok(())
}

/// What makes the last page whole is the rest of one page of SQLite's, held
/// by the connection and by what was written on it, and not by the image.
#[test]
fn the_end_of_a_last_page_is_held_by_what_was_written() -> Result<(), Error> {
    let mut stock = Connection::open_in_memory()?;
    stock.execute_batch("PRAGMA page_size=65536; CREATE TABLE t(v); CREATE TABLE u(v);")?;
    let mut image = stock.serialize("main")?.to_vec();
    let whole = image.len() as u64;
    image[28..32].fill(0);
    image.truncate(2 * 65_536 + 1);
    let base = Db::import_bytes(&image, Options::default())?.head();
    let fork = base.fork()?;
    fork.conn().execute_batch("PRAGMA user_version = 5")?;
    let after = fork.snapshot()?;
    assert_eq!((base.size_bytes(), after.size_bytes()), (2 * 65_536 + 1, whole));
    // The first page of SQLite's was written, which is sixteen of these, and
    // fifteen were missing at the end.
    assert_eq!(after.pages_not_shared_with(&base), 16 + 15);
    // They are made for each connection. After a write there are none to make.
    let ((), other) = base.apply(|tx| tx.execute_batch("PRAGMA user_version = 5"))?;
    assert_eq!(other.pages_not_shared_with(&after), 16 + 15);
    let ((), next) = after.apply(|tx| tx.execute_batch("PRAGMA user_version = 6"))?;
    assert_eq!(next.pages_not_shared_with(&after), 16);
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
        // Also in a snapshot of a fork, and an import takes what a write to
        // such a database gives.
        assert!(head.fork()?.into_snapshot()?.export_bytes() == longer);
        // SQLite counts a page where they are if the database grew over them,
        // and need not write it: here it is free again before the commit.
        // Every write makes whole pages of the file, this one and the next.
        let (_, freed) = head.apply(|tx| {
            tx.execute_batch(&format!(
                "INSERT INTO t VALUES (zeroblob({page_size} * 3 / 4)); DELETE FROM t"
            ))
        })?;
        Db::import_bytes(&freed.export_bytes(), Options::default())?.head().read(integrity_ok)?;
        let (_, written) = head.apply(|tx| tx.execute_batch("PRAGMA user_version = 5"))?;
        assert_eq!(written.size_bytes(), two_pages + u64::from(page_size));
        let (_, written) = head.apply(|tx| tx.execute(grow, []))?;
        let again = Db::import_bytes(&written.export_bytes(), Options::default())?.head();
        assert_eq!(again.read(count)?, 1);
        again.read(integrity_ok)?;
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

/// What a refusal to make a snapshot says, which is what no import takes.
fn no_snapshot<T>(made: Result<T, Error>) -> &'static str {
    match made {
        Err(Error::InvalidImage(why)) => why,
        Err(other) => panic!("another error: {other}"),
        Ok(_) => panic!("a snapshot was made"),
    }
}

/// The code SQLite gives a statement that reads the schema, if it fails.
fn cannot_read(conn: &Connection) -> Option<rusqlite::ErrorCode> {
    conn.query_row("SELECT COUNT(*) FROM sqlite_schema", [], |_| Ok(()))
        .err()
        .and_then(|error| error.sqlite_error_code())
}

/// A few rows in a table `t`, more than a cache of five pages holds.
const MORE_THAN_THE_CACHE: &str = "CREATE TABLE t(v);
     WITH RECURSIVE n(i) AS (SELECT 1 UNION ALL SELECT i + 1 FROM n WHERE i < 200)
     INSERT INTO t SELECT zeroblob(1000) FROM n;";

/// With its journal off SQLite has nothing to undo a transaction with, and
/// leaves in the file the pages that went there when the cache was full. The
/// first page, with the header, was not one of them.
#[test]
fn a_fork_a_rollback_left_with_no_header_is_not_frozen() -> Result<(), Error> {
    let db = Db::new(Options { cache_pages: 5, ..Options::default() })?;
    for page_size in [512, 4096, 65_536] {
        let begun = |journal: &str| -> Result<Fork, Error> {
            let fork = db.fork()?;
            fork.conn().execute_batch(&format!(
                "PRAGMA page_size={page_size}; PRAGMA journal_mode={journal};
                 BEGIN; {MORE_THAN_THE_CACHE}"
            ))?;
            Ok(fork)
        };
        let fork = begun("OFF")?;
        fork.conn().execute_batch("ROLLBACK")?;
        assert!(fork.stats().total_pages > 0, "nothing had left the cache");
        assert!(no_snapshot(fork.snapshot()).contains("journal_mode=OFF"));
        assert!(no_snapshot(fork.fork()).contains("journal_mode=OFF"));
        // SQLite finds no database there either, and a journal set now does
        // not bring one back.
        assert_eq!(cannot_read(fork.conn()), Some(rusqlite::ErrorCode::NotADatabase));
        assert!(fork.conn().execute_batch("PRAGMA journal_mode=MEMORY").is_err());
        assert!(no_snapshot(fork.into_snapshot()).contains("What was written is lost"));

        // It is the rollback that does it, and that only without a journal.
        let fork = begun("OFF")?;
        fork.conn().execute_batch("COMMIT")?;
        let kept = fork.snapshot()?;
        kept.read(integrity_ok)?;
        assert_eq!(kept.read(count)?, 200);
        let fork = begun("MEMORY")?;
        fork.conn().execute_batch("ROLLBACK")?;
        assert_eq!(cannot_read(fork.snapshot()?.fork()?.conn()), None);
    }
    Ok(())
}

/// SQLite takes the mode where the lock is exclusive, for it then needs no
/// shared memory, and finds out at the next statement that it has no log.
#[test]
fn a_fork_in_wal_mode_is_not_frozen_until_it_is_taken_out_of_it() -> Result<(), Error> {
    const INTO_WAL: &str = "PRAGMA locking_mode=EXCLUSIVE; PRAGMA journal_mode=WAL;";
    for page_size in [512, 4096, 65_536] {
        let fork = Db::new(Options::default())?.fork()?;
        fork.conn().execute_batch(&format!(
            "PRAGMA page_size={page_size}; CREATE TABLE t(v); INSERT INTO t VALUES (7);"
        ))?;
        let before = fork.snapshot()?;
        fork.conn().execute_batch(INTO_WAL)?;
        assert!(no_snapshot(fork.snapshot()).contains("WAL mode"));
        assert!(no_snapshot(fork.fork()).contains("WAL mode"));
        assert_eq!(cannot_read(fork.conn()), Some(rusqlite::ErrorCode::CannotOpen));

        // What the error says to do does it, and what one would try first
        // does not.
        assert!(fork.conn().execute_batch("PRAGMA journal_mode=DELETE").is_err());
        assert!(no_snapshot(fork.snapshot()).contains("`PRAGMA journal_mode=MEMORY`"));
        fork.conn().execute_batch("PRAGMA journal_mode=MEMORY")?;
        assert_eq!(fork.snapshot()?.read(sum_v)?, 7);
        fork.conn().execute_batch("INSERT INTO t VALUES (8)")?;
        let after = fork.into_snapshot()?;
        after.read(integrity_ok)?;
        assert_eq!((before.read(sum_v)?, after.read(sum_v)?), (7, 15));
        let again = Db::import_bytes(&after.export_bytes(), Options::default())?;
        assert_eq!(again.head().read(sum_v)?, 15);
    }
    // A database nothing was written to gets its header from the mode.
    let fork = Db::new(Options::default())?.fork()?;
    fork.conn().execute_batch(INTO_WAL)?;
    assert!(no_snapshot(fork.into_snapshot()).contains("WAL mode"));
    Ok(())
}

/// The backup API copies the header with the rest, and with it the mode.
#[test]
fn a_copy_of_a_database_in_wal_mode_is_not_frozen() -> Result<(), Error> {
    let scratch = ScratchDirectory::new("backup-of-wal");
    let source = Connection::open(scratch.0.join("app.db"))?;
    source
        .execute_batch("PRAGMA journal_mode=WAL; CREATE TABLE t(v); INSERT INTO t VALUES (7);")?;
    let copied = || -> Result<Fork, Error> {
        let mut fork = Db::new(Options::default())?.fork()?;
        rusqlite::backup::Backup::new(&source, fork.conn_mut())?.step(-1)?;
        Ok(fork)
    };
    let fork = copied()?;
    assert!(no_snapshot(fork.snapshot()).contains("backup API"));
    assert_eq!(cannot_read(fork.conn()), Some(rusqlite::ErrorCode::CannotOpen));
    // Here no mode set on the fork helps: its connection never went into
    // WAL mode, so there is nothing for it to leave.
    for mode in ["MEMORY", "OFF", "DELETE"] {
        fork.conn().execute_batch(&format!("PRAGMA journal_mode={mode}")).ok();
        assert!(no_snapshot(fork.snapshot()).contains("on that one"), "{mode}");
    }

    source.execute_batch("PRAGMA journal_mode=DELETE")?;
    assert_eq!(copied()?.into_snapshot()?.read(sum_v)?, 7);
    Ok(())
}

/// A closure is not to do any of this, and one that ends the transaction it
/// was given can.
#[test]
fn a_call_that_leaves_what_nothing_could_open_gives_no_snapshot() -> Result<(), Error> {
    let off: ConnectHook = Arc::new(|conn| conn.execute_batch("PRAGMA journal_mode=OFF"));
    let without_a_journal = Options { cache_pages: 5, on_connect: Some(off), ..Options::default() };
    let rolled_back = format!("{MORE_THAN_THE_CACHE} ROLLBACK; BEGIN;");
    let into_wal = "COMMIT; PRAGMA locking_mode=EXCLUSIVE; PRAGMA journal_mode=WAL; BEGIN;";
    for (opts, sql, says) in [
        (without_a_journal, rolled_back.as_str(), "journal_mode=OFF"),
        (Options::default(), into_wal, "WAL mode"),
    ] {
        let db = Db::new(opts)?;
        let base = db.head();
        assert!(no_snapshot(base.apply(|tx| tx.execute_batch(sql))).contains(says));
        let transaction = base.begin()?;
        transaction.conn().execute_batch(sql)?;
        assert!(no_snapshot(transaction.commit()).contains(says));

        // The calls after it have the version they ask for.
        for _ in 0..3 {
            let make = "CREATE TABLE t(v); INSERT INTO t VALUES (7);";
            let ((), next) = base.apply(|tx| tx.execute_batch(make))?;
            next.read(integrity_ok)?;
            assert_eq!(next.read(sum_v)?, 7);
            assert_eq!(base.read(|conn| Ok(cannot_read(conn)))?, None);
        }
    }
    Ok(())
}

/// A closure that gets itself into WAL mode can get out of it, as the refusal
/// says: before it ends.
#[test]
fn a_call_that_left_wal_mode_before_it_ended_gives_a_snapshot() -> Result<(), Error> {
    let (_, base) = seeded(3)?;
    let there_and_back = "COMMIT; PRAGMA locking_mode=EXCLUSIVE; PRAGMA journal_mode=WAL;
         PRAGMA journal_mode=MEMORY; BEGIN; DELETE FROM t WHERE id = 1;";
    let ((), after) = base.apply(|tx| tx.execute_batch(there_and_back))?;
    assert_eq!((base.read(count)?, after.read(count)?), (3, 2));
    after.read(integrity_ok)
}

/// A quota refuses a commit part way, and without a journal SQLite cannot
/// take back what it wrote until then: the header, which counts every page,
/// and some of the pages. At every quota there is either nothing, or all of
/// it. With pages larger than 4 KiB the file can end inside the last one the
/// header counts, and that is no image that came so.
#[test]
fn a_commit_a_quota_refused_without_a_journal_gives_no_snapshot() -> Result<(), Error> {
    let value = vec![7_u8; 90_000];
    let read =
        |conn: &Connection| conn.query_row("SELECT v FROM t", [], |r| r.get::<_, Vec<u8>>(0));
    // In pages of the library, of which this takes some 24 to 48.
    let (mut whole, mut inside, mut between) = (0, 0, 0);
    for page_size in [512, 4096, 16_384, 65_536] {
        // A new database, and an image that ends inside its last page and has
        // no length in its header: with its last page in part, at a length
        // the refused commit leaves too.
        let mut stock = Connection::open_in_memory()?;
        stock.execute_batch(&format!("PRAGMA page_size={page_size}; CREATE TABLE u(v);"))?;
        let mut image = stock.serialize("main")?.to_vec();
        image[28..32].fill(0);
        image.truncate(page_size + (page_size / 2).min(4096));
        for (image, quota) in [Vec::new(), image].iter().flat_map(|i| (1..60).map(move |q| (i, q)))
        {
            let off: ConnectHook = Arc::new(move |conn| {
                conn.execute_batch(&format!(
                    "PRAGMA page_size={page_size}; PRAGMA journal_mode=OFF;"
                ))
            });
            let opts =
                Options { quota_pages: Some(quota), on_connect: Some(off), ..Options::default() };
            let base = Db::import_bytes(image, opts)?.head();
            let write = |conn: &Connection| -> rusqlite::Result<bool> {
                conn.execute_batch("CREATE TABLE t(v)")?;
                conn.execute("INSERT INTO t VALUES (?1)", [&value])?;
                let kept = conn.execute_batch("COMMIT").is_ok();
                if !conn.is_autocommit() {
                    conn.execute_batch("ROLLBACK")?;
                }
                conn.execute_batch("BEGIN")?;
                Ok(kept)
            };
            let transaction = base.begin()?;
            let kept = write(transaction.conn())?;
            let what = format!("pages of {page_size}, quota of {quota}, {} bytes", image.len());
            for made in [transaction.commit(), base.apply(|tx| write(tx)).map(|(_, made)| made)] {
                if kept {
                    let made = made?;
                    assert!(made.read(read)? == value, "{what}");
                    made.read(integrity_ok)?;
                    whole += 1;
                } else {
                    assert!(no_snapshot(made).contains("more pages than it has"), "{what}");
                    if page_size > 4096 { inside += 1 } else { between += 1 }
                }
            }
            assert!(base.export_bytes() == *image, "{what}: the base was written to");
        }
    }
    assert!(whole > 50 && inside > 50 && between > 50, "{whole}, {inside}, {between}");
    Ok(())
}

/// A count in the header that SQLite did not go by, as it was not written with
/// the last change, is one it goes by after a commit. The first write puts it
/// right, and the savepoint that began the transaction takes that back. The
/// twin is stock SQLite on a file on a disk, which is as damaged.
#[test]
fn a_wrong_count_that_a_savepoint_brought_back_gives_no_snapshot() -> Result<(), Error> {
    let scratch = ScratchDirectory::new("wrong-count");
    let taken_back = "SAVEPOINT a; UPDATE t SET v = 8; ROLLBACK TO a; RELEASE a;";
    let corrupt = Some(rusqlite::ErrorCode::DatabaseCorrupt);
    for (page_size, more) in [(512, 1), (4096, 1), (4096, 5000), (65_536, 1)] {
        let what = format!("pages of {page_size}, {more} too many");
        let mut stock = Connection::open_in_memory()?;
        stock.execute_batch(&format!(
            "PRAGMA page_size={page_size}; CREATE TABLE t(v); INSERT INTO t VALUES (7);"
        ))?;
        let mut image = stock.serialize("main")?.to_vec();
        image[28..32].copy_from_slice(&(2_u32 + more).to_be_bytes());
        image[92..96].fill(0xEE);

        let path = scratch.0.join(format!("{page_size}-{more}.db"));
        fs::write(&path, &image).expect("the scratch directory takes a file");
        let file = Connection::open(&path)?;
        assert_eq!(sum_v(&file)?, 7, "{what}");
        file.execute_batch(taken_back)?;
        drop(file);
        assert_eq!(cannot_read(&Connection::open(&path)?), corrupt, "{what}");

        let base = Db::import_bytes(&image, Options::default())?.head();
        let fork = base.fork()?;
        fork.conn().execute_batch(taken_back)?;
        assert_eq!(cannot_read(fork.conn()), corrupt, "{what}");
        assert!(no_snapshot(fork.snapshot()).contains("more pages than it has"), "{what}");
        // The message says what takes it back.
        fork.conn().execute_batch("VACUUM")?;
        let after = fork.snapshot()?;
        assert_eq!(after.read(sum_v)?, 7, "{what}");
        after.read(integrity_ok)?;

        // A call has a transaction, so its savepoints do not begin one, unless
        // it ends that first.
        let ((), after) = base.apply(|tx| tx.execute_batch(taken_back))?;
        assert_eq!(after.read(sum_v)?, 7, "{what}");
        after.read(integrity_ok)?;
        let ended = format!("COMMIT; {taken_back} BEGIN;");
        assert!(
            no_snapshot(base.apply(|tx| tx.execute_batch(&ended)))
                .contains("more pages than it has"),
            "{what}"
        );
        let put_right = format!("COMMIT; {taken_back} VACUUM; BEGIN;");
        let ((), after) = base.apply(|tx| tx.execute_batch(&put_right))?;
        assert_eq!(after.read(sum_v)?, 7, "{what}");
        after.read(integrity_ok)?;
        let transaction = base.begin()?;
        transaction.conn().execute_batch(&ended)?;
        assert!(no_snapshot(transaction.commit()).contains("more pages than it has"), "{what}");

        // The connection of a `read` can do that to its own copy alone.
        let read = base.read(|conn| {
            conn.execute_batch(taken_back)?;
            Ok(cannot_read(conn))
        })?;
        assert_eq!(read, corrupt, "{what}");
        assert_eq!(base.read(sum_v)?, 7, "{what}");
        assert!(base.export_bytes() == image, "{what}: the image was written to");
    }
    Ok(())
}

/// With its journal SQLite takes back what a refused commit wrote, and needs
/// no room under the quota to do that, also in the part of the last page an
/// image came without. That page is the first one put back here: where it
/// cannot be, the row of `t` stays changed.
#[test]
fn a_commit_a_quota_refused_is_rolled_back_where_an_image_was_cut() -> Result<(), Error> {
    let mut stock = Connection::open_in_memory()?;
    stock.execute_batch(
        "PRAGMA page_size=65536; CREATE TABLE t(v); CREATE TABLE u(v);
         INSERT INTO t VALUES (7);",
    )?;
    let mut image = stock.serialize("main")?.to_vec();
    image[28..32].fill(0);
    // The last page is that of `u`, which has no row: all after its first
    // bytes is zeros.
    image.truncate(2 * 65_536 + 100);
    let mut kept = [0; 2];
    for quota in 1..80 {
        let opts = Options { quota_pages: Some(quota), ..Options::default() };
        let base = Db::import_bytes(&image, opts)?.head();
        let (done, after) = base.apply(|tx| {
            let done = tx.execute_batch(
                "INSERT INTO u VALUES (1); UPDATE t SET v = 8; CREATE TABLE w(v);
                 INSERT INTO w VALUES (CAST(replace(hex(zeroblob(75000)), '0', 'x') AS BLOB));
                 COMMIT",
            );
            if !tx.is_autocommit() {
                tx.execute_batch("ROLLBACK")?;
            }
            tx.execute_batch("BEGIN")?;
            Ok(done.is_ok())
        })?;
        after.read(integrity_ok)?;
        let rows = after.read(|conn| conn.query_row("SELECT COUNT(*) FROM u", [], |r| r.get(0)))?;
        let expected = if done { (8, 1) } else { (7, 0) };
        assert_eq!((after.read(sum_v)?, rows), expected, "quota of {quota}");
        kept[usize::from(done)] += 1;
    }
    assert!(kept.iter().all(|&times| times > 5), "{kept:?}");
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

/// The 4 KiB pages of `ours` whose bytes are not those of `theirs`.
fn pages_that_differ(ours: &Snapshot, theirs: &Snapshot) -> u64 {
    let (ours, theirs) = (ours.export_bytes(), theirs.export_bytes());
    let mut theirs = theirs.chunks(4096);
    ours.chunks(4096).filter(|page| Some(*page) != theirs.next()).count() as u64
}

#[test]
fn a_snapshot_counts_its_own_pages_that_another_does_not_share() -> Result<(), Error> {
    let db = Db::new(Options::default())?;
    let fork = db.fork()?;
    fork.conn().execute_batch(
        "PRAGMA auto_vacuum=FULL;
         CREATE TABLE t(id INTEGER PRIMARY KEY, v);
         WITH RECURSIVE c(n) AS (SELECT 1 UNION ALL SELECT n + 1 FROM c WHERE n < 200)
         INSERT INTO t SELECT n, zeroblob(4000) FROM c;",
    )?;
    let base = fork.snapshot()?;
    assert_eq!(base.pages_not_shared_with(&base.clone()), 0);

    let ((), child) = base.apply(|tx| tx.execute_batch("UPDATE t SET v = 1 WHERE id = 7"))?;
    let changed = child.pages_not_shared_with(&base);
    assert!(changed >= 2, "{changed} pages");
    assert!((pages_that_differ(&child, &base)..10).contains(&changed), "{changed} pages");

    // The database gets shorter: of the pages that were cut off the base has
    // each, and the child none.
    let ((), short) = base.apply(|tx| tx.execute_batch("DELETE FROM t"))?;
    let (left, had) = (short.page_count(), base.page_count());
    assert!(left < 10 && had > 200, "{left} pages of {had}");
    let changed = short.pages_not_shared_with(&base);
    assert!((pages_that_differ(&short, &base)..=left).contains(&changed), "{changed} of {left}");
    assert_eq!(base.pages_not_shared_with(&short), changed + had - left);

    // Two databases share nothing, whatever they hold.
    let other = Db::import_bytes(&base.export_bytes(), Options::default())?.head();
    assert_eq!(pages_that_differ(&other, &base), 0);
    assert_eq!(other.pages_not_shared_with(&base), had);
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

/// The hook of a database is given each connection of it, and can keep what
/// interrupts it. A caller then ends a diff from another thread, or as here
/// from the function that counts the rows of the answer. That one is called
/// between two statements as well as within one.
#[test]
fn an_interrupt_at_any_row_of_the_answer_ends_the_diff() -> Result<(), Error> {
    let handle = Arc::new(Mutex::new(None));
    let kept = Arc::clone(&handle);
    let on_connect: ConnectHook = Arc::new(move |conn| {
        *kept.lock().unwrap() = Some(conn.get_interrupt_handle());
        Ok(())
    });
    let db = Db::new(Options { on_connect: Some(on_connect), ..Options::default() })?;
    let fork = db.fork()?;
    fork.conn().execute_batch(
        "CREATE TABLE gone(x); CREATE TABLE r(v); INSERT INTO r VALUES (1), (2), (3)",
    )?;
    let first = fork.snapshot()?;
    fork.conn().execute_batch(
        "DROP TABLE gone; CREATE TABLE new(y); DELETE FROM r WHERE v = 1;
         UPDATE r SET v = 'x' WHERE v = 2; INSERT INTO r VALUES (4)",
    )?;
    let second = fork.into_snapshot()?;
    let interrupted_at = |last: usize| {
        let mut rows = 0;
        let result = first.diff_counting(&second, |_, _| {
            rows += 1;
            if rows == last {
                handle.lock().unwrap().as_ref().unwrap().interrupt();
            }
            Ok(())
        });
        (result, rows)
    };
    let (whole, rows) = interrupted_at(0);
    assert_eq!((whole?, rows), (first.diff(&second)?, 5));
    for last in 1..=rows {
        let (result, _) = interrupted_at(last);
        assert!(is_interrupt(&result), "row {last}: {result:?}");
        assert_eq!(result.unwrap_err().to_string(), "sqlite: interrupted", "row {last}");
    }
    Ok(())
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

/// What a diff asks of all tables at once is a short statement, and no more in
/// the way of such a hook than the others.
#[test]
fn a_limit_on_the_length_of_a_statement_that_takes_a_diff_takes_its_list_of_tables()
-> Result<(), Error> {
    let short: ConnectHook = Arc::new(|conn| {
        conn.set_limit(Limit::SQLITE_LIMIT_SQL_LENGTH, 100)?;
        Ok(())
    });
    let first = image_from("CREATE TABLE old(v)")?;
    let second = image_from("CREATE TABLE new(v); INSERT INTO new VALUES (1)")?;
    let of = |hook: Option<&ConnectHook>| {
        hooked(&first, hook)?.head().diff(&hooked(&second, hook)?.head())
    };
    let whole = of(None)?;
    assert_eq!((whole.schema_removed.len(), whole.tables.len()), (1, 1));
    assert_eq!(of(Some(&short))?, whole);
    Ok(())
}

// ---------------------------------------------------------------------
// `Snapshot::diff_summary`, `Snapshot::diff_coverage` and
// `Snapshot::diff_preview`.

/// What `setup` makes, and what `change` makes of it.
fn two(setup: &str, change: &str) -> Result<(Snapshot, Snapshot), Error> {
    let fork = Db::new(Options::default())?.fork()?;
    fork.conn().execute_batch(setup)?;
    let first = fork.snapshot()?;
    fork.conn().execute_batch(change)?;
    Ok((first, fork.into_snapshot()?))
}

/// The tables of a snapshot, by name, and the statement of each.
fn statements(of: &Snapshot) -> Result<BTreeMap<String, String>, Error> {
    of.read(|conn| {
        conn.prepare("SELECT name, sql FROM sqlite_schema WHERE type = 'table'")?
            .query_map([], |row| Ok((row.get(0)?, row.get(1)?)))?
            .collect()
    })
}

fn counts(of: &TableSummary) -> [Option<u64>; 3] {
    [of.deleted, of.inserted, of.updated]
}

/// The name of a table, and its counts or why it has none.
type Told = (String, Result<[u64; 3], NotCompared>);

/// Each table of a summary.
fn told(first: &Snapshot, second: &Snapshot) -> Result<Vec<Told>, Error> {
    let summary = first.diff_summary(second)?;
    Ok(summary
        .tables
        .iter()
        .map(|table| match (counts(table), table.not_compared) {
            ([Some(deleted), Some(inserted), Some(updated)], None) => {
                (table.name.clone(), Ok([deleted, inserted, updated]))
            }
            ([None, None, None], Some(why)) => (table.name.clone(), Err(why)),
            other => panic!("{}: {other:?}", table.name),
        })
        .collect())
}

/// Each table of a coverage, as words: its name, its class with its virtual
/// table, whether its statement changed, and why it is not compared.
fn covered(coverage: &DiffCoverage) -> Vec<String> {
    let word = |table: &forklite::TableCoverage| {
        let of = table.virtual_table.as_ref().map_or(String::new(), |of| format!(" of {of}"));
        let changed = if table.statement_changed { ", changed" } else { "" };
        let not = table.not_compared.map_or(String::new(), |why| format!(", not compared: {why}"));
        format!("{}: {}{of}{changed}{not}", table.name, table.class)
    };
    coverage.tables.iter().map(word).collect()
}

/// A row of a preview: the values of its key, and of its columns.
type Cells = Vec<Option<Value>>;

fn limited(max_rows: u64, max_rows_per_table: u64, max_bytes: u64) -> PreviewLimits {
    PreviewLimits { max_rows, max_rows_per_table, max_bytes }
}

fn in_one(row: &PreviewRow) -> Cells {
    row.key.iter().chain(&row.values).cloned().collect()
}

fn pairs(rows: &[PreviewRow]) -> Vec<(Cells, Cells)> {
    rows.iter().map(|row| (row.key.clone(), row.values.clone())).collect()
}

fn cells_of_schema(rows: &[PreviewSchemaRow]) -> Vec<Cells> {
    let cells =
        |row: &PreviewSchemaRow| [&row.kind, &row.name, &row.table, &row.sql].map(Clone::clone);
    rows.iter().map(|row| cells(row).to_vec()).collect()
}

fn of_schema(rows: &[SchemaRow]) -> Vec<Vec<Value>> {
    let text = |text: &String| Value::Text(text.clone());
    let sql = |row: &SchemaRow| row.sql.as_ref().map_or(Value::Null, text);
    rows.iter()
        .map(|row| vec![text(&row.kind), text(&row.name), text(&row.table), sql(row)])
        .collect()
}

fn of_table(rows: &[DiffRow]) -> Vec<Vec<Value>> {
    rows.iter().map(|row| row.key.iter().chain(&row.values).cloned().collect()).collect()
}

/// The bytes of a text or a blob.
fn length(value: &Value) -> usize {
    match value {
        Value::Text(text) => text.len(),
        Value::Blob(blob) => blob.len(),
        _ => 0,
    }
}

/// What a preview has used of its limits so far.
struct Used {
    limits: PreviewLimits,
    rows: u64,
    bytes: u64,
}

impl Used {
    /// Holds the lists of one table to those of a diff, where they are
    /// `in_order` the beginnings of them. Gives whether nothing is missing.
    fn part_of(
        &mut self,
        lists: [Vec<Cells>; 3],
        whole: [Vec<Vec<Value>>; 3],
        in_order: bool,
    ) -> bool {
        let room = self.limits.max_rows_per_table.min(self.limits.max_rows - self.rows);
        let (mut given, mut all, mut cut) = (0, 0, false);
        for (list, whole) in lists.iter().zip(&whole) {
            let is = |row: &Cells, of: &Vec<Value>| {
                row.len() == of.len()
                    && row.iter().zip(of).all(|(ours, of)| match ours {
                        Some(ours) => ours == of,
                        None => length(of) > 0,
                    })
            };
            assert!(list.len() <= whole.len());
            for (at, row) in list.iter().enumerate() {
                let found = whole.iter().position(|of| is(row, of));
                assert!(found.is_some() && (!in_order || is(row, &whole[at])), "{row:?}");
                self.bytes += 8 * row.len() as u64;
                self.bytes += row.iter().flatten().map(length).sum::<usize>() as u64;
                cut |= row.contains(&None);
            }
            // None twice, where they can be told apart.
            let twice = (1..list.len()).any(|at| list[..at].contains(&list[at]));
            assert!(!twice || cut);
            given += list.len() as u64;
            all += whole.len() as u64;
        }
        self.rows += given;
        assert!(given <= room && self.bytes <= self.limits.max_bytes);
        // It ends early for a reason and for no other.
        let widest = whole.iter().flatten().map(Vec::len).max().unwrap_or(0) as u64;
        let is_full = given == room || self.limits.max_bytes - self.bytes < 8 * widest;
        assert!(given == all || is_full, "{given} of {all} rows");
        given == all && given < room && !cut
    }
}

/// Holds a preview to the diff and the summary of the same two snapshots.
fn is_part(
    preview: &DiffPreview,
    limits: PreviewLimits,
    diff: &Diff,
    summary: &forklite::DiffSummary,
) {
    let mut used = Used { limits, rows: 0, bytes: 0 };
    let schema =
        [cells_of_schema(&preview.schema_removed), cells_of_schema(&preview.schema_added), vec![]];
    let whole = [of_schema(&diff.schema_removed), of_schema(&diff.schema_added), vec![]];
    let mut finished = used.part_of(schema, whole, true);
    assert_eq!(preview.tables.len(), summary.tables.len());
    for (table, counted) in preview.tables.iter().zip(&summary.tables) {
        assert_eq!((&table.name, table.not_compared), (&counted.name, counted.not_compared));
        let mut lists = [table.deleted.clone(), vec![], vec![]];
        lists[1] = table.inserted.iter().map(in_one).collect();
        lists[2] = table.updated.iter().map(in_one).collect();
        let nothing = lists.iter().all(Vec::is_empty);
        assert_eq!((table.key.is_empty(), table.columns.is_empty()), (nothing, nothing));
        if table.not_compared.is_some() {
            assert!(nothing && !table.finished);
            finished = false;
            continue;
        }
        let by_diff = diff.tables.iter().find(|of| of.name == table.name);
        let whole = by_diff.map_or_else(Default::default, |of| {
            assert!(nothing || (&table.key, &table.columns) == (&of.key, &of.columns));
            [of.deleted.clone(), of_table(&of.inserted), of_table(&of.updated)]
        });
        // The key of `m` goes both ways, and a diff sorts its rows.
        let is_whole = used.part_of(lists, whole, table.name != "m");
        assert_eq!(table.finished, is_whole, "{}", table.name);
        finished &= is_whole;
    }
    assert_eq!(preview.finished, finished);
    assert_eq!(preview.is_empty(), finished && summary.is_empty());
}

/// Holds a summary and a coverage of two snapshots to their diff, and to
/// what the statements of their tables say, and previews to the diff and the
/// summary. Gives the reasons it met, and whether a table that was compared
/// had rows of each kind.
fn agrees(first: &Snapshot, second: &Snapshot, what: &str) -> Result<BTreeSet<String>, Error> {
    let (diff, summary) = (first.diff(second)?, first.diff_summary(second)?);
    let coverage = first.diff_coverage(second)?;
    let schema = (diff.schema_removed.len() as u64, diff.schema_added.len() as u64);
    assert_eq!((summary.schema_removed, summary.schema_added), schema, "{what}");
    assert_eq!(summary.same_image, coverage.same_image, "{what}");
    if summary.same_image {
        assert!(first.export_bytes() == second.export_bytes(), "{what}");
        assert!(diff.is_empty() && summary.is_empty(), "{what}");
        assert!(summary.tables.is_empty() && coverage.tables.is_empty(), "{what}");
        assert!(coverage.outside.is_empty(), "{what}");
        let preview = first.diff_preview(second, &limited(0, 0, 0))?;
        assert!(preview.same_image && preview.finished && preview.is_empty(), "{what}");
        assert!(preview.tables.is_empty(), "{what}");
        return Ok(BTreeSet::from(["one image".to_owned()]));
    }
    assert!(!coverage.outside.is_empty(), "{what}");

    let (was, is) = (statements(first)?, statements(second)?);
    let names: BTreeSet<&String> = was.keys().chain(is.keys()).collect();
    let listed: Vec<&String> = summary.tables.iter().map(|table| &table.name).collect();
    assert_eq!(listed, names.iter().copied().collect::<Vec<_>>(), "{what}");
    let listed: Vec<&String> = coverage.tables.iter().map(|table| &table.name).collect();
    assert_eq!(listed, names.iter().copied().collect::<Vec<_>>(), "{what}");

    let mut met = BTreeSet::new();
    for (ours, by_diff) in summary.tables.iter().zip(&coverage.tables) {
        let what = format!("{what}, table {}", ours.name);
        let of_docs = ours.name.starts_with("docs");
        let replaced = match (was.get(&ours.name), is.get(&ours.name)) {
            (Some(was), Some(is)) => was != is,
            _ => false,
        };
        let ordinary = if replaced {
            Some(NotCompared::Replaced)
        } else if is.contains_key(&ours.name) {
            None
        } else {
            Some(NotCompared::Removed)
        };
        let (reason, reason_of_diff) = match ours.name.as_str() {
            "docs" => (Some(NotCompared::Virtual), Some(NotCompared::Virtual)),
            _ if of_docs => (Some(NotCompared::Shadow), ordinary),
            _ => (ordinary, ordinary),
        };
        assert_eq!(ours.not_compared, reason, "{what}");
        assert_eq!(by_diff.not_compared, reason_of_diff, "{what}");
        assert_eq!(by_diff.statement_changed, replaced, "{what}");
        assert_eq!(by_diff.virtual_table.is_some(), of_docs && ours.name != "docs", "{what}");
        let in_the_diff = diff.tables.iter().find(|table| table.name == ours.name);
        let lengths = in_the_diff.map_or([0; 3], |table| {
            [table.deleted.len(), table.inserted.len(), table.updated.len()].map(|n| n as u64)
        });
        if reason.is_none() {
            assert_eq!(counts(ours), lengths.map(Some), "{what}");
            for (kind, n) in ["deleted", "inserted", "updated"].iter().zip(lengths) {
                if n > 0 {
                    met.insert((*kind).to_owned());
                }
            }
        } else {
            assert_eq!(counts(ours), [None; 3], "{what}");
        }
        if matches!(reason_of_diff, Some(NotCompared::Virtual | NotCompared::Removed)) {
            assert!(in_the_diff.is_none(), "{what}");
        }
        met.extend(reason.map(|why| why.to_string()));
    }
    let all_compared = summary.tables.iter().all(|table| table.not_compared.is_none());
    assert_eq!(summary.is_empty(), all_compared && diff.is_empty(), "{what}");
    if summary.is_empty() {
        met.insert("empty".to_owned());
    }
    let all = limited(u64::MAX, u64::MAX, u64::MAX);
    for limits in [all, PreviewLimits::default(), limited(9, 3, 300), limited(40, 40, 90)] {
        let preview = first.diff_preview(second, &limits)?;
        is_part(&preview, limits, &diff, &summary);
        assert_eq!(first.diff_preview(second, &limits)?, preview, "{what}");
        if limits == all {
            assert_eq!(preview.finished, all_compared, "{what}");
        } else if preview.finished && !preview.is_empty() {
            met.insert("finished".to_owned());
        }
    }
    Ok(met)
}

/// Trees of snapshots that grow by the random SQL of the oracle tests, half
/// of them with a virtual table, tables of more shapes, and statistics that
/// were true once.
#[test]
fn a_summary_counts_the_rows_a_diff_lists_and_a_preview_begins_them() -> Result<(), Error> {
    let mut met = BTreeSet::new();
    for seed in 1..=10 {
        let mut rng = common::Rng(seed);
        let fork = Db::new(Options::default())?.fork()?;
        for n in 0..4 {
            fork.conn().execute_batch(&common::create_table(n))?;
            fork.conn().execute_batch(&format!(
                "WITH c(x) AS (SELECT 1 UNION ALL SELECT x + 1 FROM c WHERE x < 60)
                 INSERT INTO t{n} SELECT x, x % 50, x, x, '' FROM c"
            ))?;
        }
        fork.conn().execute_batch(
            "CREATE TABLE m(a, b COLLATE NOCASE, v, PRIMARY KEY (a DESC, b)) WITHOUT ROWID;
             CREATE TABLE s(id INTEGER PRIMARY KEY AUTOINCREMENT, r REAL, a ANY) STRICT;",
        )?;
        if seed % 2 == 0 {
            fork.conn().execute_batch("CREATE VIRTUAL TABLE docs USING fts5(body)")?;
        }
        let mut nodes = vec![fork.into_snapshot()?];
        for step in 0..20 {
            let parent = rng.below(nodes.len() as u64) as usize;
            let fork = nodes[parent].fork()?;
            common::run(fork.conn(), &common::script(&mut rng));
            let n = rng.below(30);
            let more = [
                format!("REPLACE INTO m VALUES ({}, 'k{n}', {n})", n % 3),
                format!("DELETE FROM m WHERE a = {}", n % 3),
                format!("INSERT INTO s(r, a) VALUES ({n}, '{n}'), (0.5, {n})"),
                format!("UPDATE s SET a = CAST(a AS TEXT) WHERE id % 3 = {}", n % 3),
                format!("INSERT INTO docs VALUES ('word{n} and more')"),
                "ANALYZE".to_owned(),
                "VACUUM".to_owned(),
                "PRAGMA user_version = 7".to_owned(),
            ];
            let picked: Vec<String> = more.into_iter().filter(|_| rng.chance(25)).collect();
            common::run(fork.conn(), &picked);
            nodes.push(fork.into_snapshot()?);
            let child = nodes.len() - 1;
            let other = rng.below(nodes.len() as u64) as usize;
            for (from, to) in [(parent, child), (child, parent), (other, child)] {
                let what = format!("seed {seed}, step {step}, from {from} to {to}");
                met.extend(agrees(&nodes[from], &nodes[to], &what)?);
            }
        }
    }
    let every = [
        "deleted",
        "empty",
        "finished",
        "inserted",
        "one image",
        "removed",
        "replaced",
        "shadow",
        "updated",
        "virtual",
    ];
    assert_eq!(met.iter().map(String::as_str).collect::<Vec<_>>(), every);
    Ok(())
}

#[test]
fn a_coverage_says_what_each_table_is_and_whether_a_diff_compares_it() -> Result<(), Error> {
    let (first, second) = two(
        "CREATE TABLE kept(id INTEGER PRIMARY KEY AUTOINCREMENT, v);
         INSERT INTO kept(v) VALUES ('a');
         CREATE TABLE wider(v); INSERT INTO wider VALUES (1), (2);
         CREATE TABLE gone(v); INSERT INTO gone VALUES (1);
         CREATE TABLE strict(i INTEGER, a ANY) STRICT; INSERT INTO strict VALUES (1, 1);
         CREATE VIRTUAL TABLE docs USING fts5(body);
         INSERT INTO docs VALUES ('one');
         CREATE VIRTUAL TABLE old USING rtree(id, a, b);
         CREATE TABLE docs_of_mine(v);",
        "UPDATE strict SET a = 1.0;
         ALTER TABLE wider ADD COLUMN w;
         DROP TABLE gone;
         DROP TABLE old;
         INSERT INTO docs VALUES ('two');
         CREATE TABLE made(v); INSERT INTO made VALUES (1), (2), (3);",
    )?;
    let coverage = first.diff_coverage(&second)?;
    assert_eq!(
        covered(&coverage),
        [
            "docs: virtual, not compared: virtual",
            "docs_config: shadow of docs",
            "docs_content: shadow of docs",
            "docs_data: shadow of docs",
            "docs_docsize: shadow of docs",
            "docs_idx: shadow of docs",
            "docs_of_mine: application",
            "gone: application, not compared: removed",
            "kept: application",
            "made: application",
            "old: virtual, not compared: virtual",
            "old_node: shadow of old, not compared: removed",
            "old_parent: shadow of old, not compared: removed",
            "old_rowid: shadow of old, not compared: removed",
            "sqlite_sequence: sqlite",
            "strict: application",
            "wider: application, changed, not compared: replaced",
        ]
    );
    use NotCompared::{Removed, Replaced, Shadow, Virtual};
    let summary = first.diff_summary(&second)?;
    // `wider` is in both counts. `gone` and the four tables of `old` are in the
    // first, and `made` in the second.
    assert_eq!((summary.schema_removed, summary.schema_added), (6, 2));
    assert!(!summary.is_empty());
    let of_docs = ["config", "content", "data", "docsize", "idx"];
    let of_old = ["node", "parent", "rowid"];
    let shadows = |of: &str, words: &[&str]| -> Vec<_> {
        words.iter().map(|word| (format!("{of}_{word}"), Err(Shadow))).collect()
    };
    let mut expected = vec![("docs".to_owned(), Err(Virtual))];
    expected.extend(shadows("docs", &of_docs));
    expected.extend(
        [
            ("docs_of_mine", Ok([0, 0, 0])),
            ("gone", Err(Removed)),
            ("kept", Ok([0, 0, 0])),
            ("made", Ok([0, 3, 0])),
            ("old", Err(Virtual)),
        ]
        .map(|(name, told)| (name.to_owned(), told)),
    );
    expected.extend(shadows("old", &of_old));
    expected.extend(
        [
            ("sqlite_sequence", Ok([0, 0, 0])),
            // 1 became 1.0 in a column of any type.
            ("strict", Ok([0, 0, 1])),
            ("wider", Err(Replaced)),
        ]
        .map(|(name, told)| (name.to_owned(), told)),
    );
    assert_eq!(told(&first, &second)?, expected);

    // A change that only a virtual table saw is not in the counts, and the
    // answer does not say that there is none.
    let (_, third) = second.apply(|tx| tx.execute("DELETE FROM docs WHERE rowid = 1", []))?;
    let summary = second.diff_summary(&third)?;
    assert!(summary.tables.iter().all(|table| counts(table).iter().all(|n| n.unwrap_or(0) == 0)));
    assert!(!summary.is_empty());
    // One image is equal, virtual tables and all, and nothing is listed.
    let (summary, coverage) = (third.diff_summary(&third)?, third.diff_coverage(&third.clone())?);
    assert!(summary.same_image && summary.is_empty() && summary.tables.is_empty());
    assert!(coverage.same_image && coverage.tables.is_empty() && coverage.outside.is_empty());
    Ok(())
}

/// `image` as a database of its own that has this hook.
fn hooked(image: &[u8], on_connect: Option<&ConnectHook>) -> Result<Db, Error> {
    let on_connect = on_connect.cloned();
    Db::import_bytes(image, Options { on_connect, ..Options::default() })
}

#[test]
fn a_coverage_says_whether_two_snapshots_have_one_on_connect() -> Result<(), Error> {
    let nothing = || -> ConnectHook { Arc::new(|_| Ok(())) };
    let (hook, equal) = (nothing(), nothing());
    let (one, two) = (image_from(&filled(2, "x"))?, image_from(&filled(3, "x"))?);
    for (a, b, same) in [
        (None, None, true),
        (Some(&hook), Some(&hook), true),
        (Some(&hook), Some(&equal), false),
        (Some(&hook), None, false),
        (None, Some(&hook), false),
    ] {
        let (first, second) = (hooked(&one, a)?, hooked(&two, b)?);
        let said = |first: &Snapshot, second: &Snapshot| {
            let coverage = first.diff_coverage(second)?;
            let tables = if coverage.same_image { &[][..] } else { &["t: application"] };
            assert_eq!(covered(&coverage), tables);
            Ok::<_, Error>((coverage.same_image, coverage.same_on_connect))
        };
        assert_eq!(said(&first.head(), &second.head())?, (false, same));
        // Nothing is refused where it is not the same.
        assert_eq!(told(&first.head(), &second.head())?, [("t".to_owned(), Ok([0, 1, 0]))]);
        // The same of two snapshots of one database.
        let (_, longer) = first.head().apply(|tx| tx.execute("INSERT INTO t(v) VALUES (3)", []))?;
        assert_eq!(said(&first.head(), &longer)?, (false, true));
        assert_eq!(said(&longer, &longer)?, (true, true));
        // A head that was promoted is of the database it is the head of, and
        // is one image with the snapshot it was.
        second.promote(&first.head());
        assert_eq!(said(&first.head(), &second.head())?, (true, same));
    }
    Ok(())
}

/// A hook that writes shows whose hook ran: a row more in the first snapshot
/// of each call.
#[test]
fn a_comparison_goes_by_the_on_connect_of_its_first_database() -> Result<(), Error> {
    let writes: ConnectHook = Arc::new(|conn| conn.execute_batch("INSERT INTO seen VALUES (1)"));
    let image = image_from("CREATE TABLE seen(v)")?;
    let (with, without) = (hooked(&image, Some(&writes))?.head(), hooked(&image, None)?.head());
    for (first, second, rows) in [(&with, &without, 1), (&without, &with, 0)] {
        let deleted = |diff: &Diff| diff.tables.iter().map(|t| t.deleted.len()).sum::<usize>();
        assert_eq!(deleted(&first.diff(second)?), rows);
        assert_eq!(told(first, second)?, [("seen".to_owned(), Ok([rows as u64, 0, 0]))]);
        let preview = first.diff_preview(second, &PreviewLimits::default())?;
        assert_eq!((preview.tables[0].deleted.len(), preview.finished), (rows, true));
        assert!(!first.diff_coverage(second)?.same_on_connect);
    }
    // It is so for two snapshots of one database, here of one fork, whose
    // connection ran the hook once.
    let fork = with.fork()?;
    fork.conn().execute_batch("CREATE TABLE t(v)")?;
    let one = fork.snapshot()?;
    fork.conn().execute_batch("INSERT INTO t VALUES (1)")?;
    let other = fork.into_snapshot()?;
    for (first, second) in [(&one, &other), (&other, &one)] {
        assert!(told(first, second)?.contains(&("seen".to_owned(), Ok([1, 0, 0]))));
    }
    Ok(())
}

/// One name for two orders of text. The rows of a table are stored in the
/// order of its own database and looked up in that of the first of the two.
#[test]
fn a_collation_means_what_it_does_in_the_first_database() -> Result<(), Error> {
    type Order = fn(&str, &str) -> std::cmp::Ordering;
    let of = |order: Option<Order>, rows: &str| {
        let hook = order.map(|order| -> ConnectHook {
            Arc::new(move |conn| conn.create_collation("word", order))
        });
        let fork = Db::new(Options { on_connect: hook, ..Options::default() })?.fork()?;
        fork.conn().execute_batch(&format!(
            "CREATE TABLE t(k TEXT PRIMARY KEY COLLATE word, v) WITHOUT ROWID;
             INSERT INTO t VALUES {rows}"
        ))?;
        fork.into_snapshot()
    };
    let any_case: Order = |a, b| a.to_lowercase().cmp(&b.to_lowercase());
    let backwards: Order = |a, b| b.cmp(a);
    let all_agree = |first: &Snapshot, second: &Snapshot, rows: [u64; 3]| {
        let diff = first.diff(second)?;
        let t = &diff.tables[0];
        assert_eq!(
            [&t.deleted.len(), &t.inserted.len(), &t.updated.len()],
            rows.map(|n| n as usize).each_ref()
        );
        assert_eq!(told(first, second)?, [("t".to_owned(), Ok(rows))]);
        assert!(first.diff_preview(second, &PreviewLimits::default())?.finished);
        let coverage = first.diff_coverage(second)?;
        assert_eq!(covered(&coverage), ["t: application"]);
        assert!(!coverage.same_on_connect);
        Ok::<_, Error>(())
    };
    // One key in the eyes of the first database, and two in those of the other.
    let (loose, exact) = (of(Some(any_case), "('a', 1)")?, of(Some(str::cmp), "('A', 1)")?);
    all_agree(&loose, &exact, [0, 0, 1])?;
    all_agree(&exact, &loose, [1, 1, 0])?;
    // The same rows, stored the other way round: most are not found.
    let rows = "('a', 1), ('b', 1), ('c', 1), ('d', 1), ('e', 1)";
    let (up, down) = (of(Some(str::cmp), rows)?, of(Some(backwards), rows)?);
    all_agree(&up, &down, [4, 0, 0])?;
    all_agree(&down, &up, [4, 0, 0])?;
    // Only one of the two has it.
    let none = Db::import_bytes(&exact.export_bytes(), Options::default())?.head();
    all_agree(&loose, &none, [0, 0, 1])?;
    let why = none.diff(&loose).unwrap_err().to_string();
    assert!(why.contains("no such collation sequence: word"), "{why}");
    assert_eq!(told(&none, &loose)?, [("t".to_owned(), Err(NotCompared::Refused))]);
    assert!(!none.diff_coverage(&loose)?.same_on_connect);
    Ok(())
}

#[test]
fn two_page_sizes_are_compared_and_two_text_encodings_are_refused() -> Result<(), Error> {
    let of = |setting: &str, rows: &str| {
        let sql = format!("PRAGMA {setting}; CREATE TABLE t(v); INSERT INTO t VALUES {rows}");
        within(&image_from(&sql)?, None)
    };
    let (one, two) = ("('a'), ('b')", "('a'), ('c'), ('d')");
    let whole = of("page_size=4096", one)?.diff(&of("page_size=4096", two)?)?;
    let limits = PreviewLimits::default();
    for (a, b) in [(512, 4096), (4096, 512), (1024, 65_536), (65_536, 1024)] {
        let first = of(&format!("page_size={a}"), one)?;
        let second = of(&format!("page_size={b}"), two)?;
        assert_eq!((first.sqlite_page_size()?, second.sqlite_page_size()?), (Some(a), Some(b)));
        assert_eq!(first.diff(&second)?, whole);
        assert_eq!(told(&first, &second)?, [("t".to_owned(), Ok([0, 1, 1]))]);
        assert!(first.diff_preview(&second, &limits)?.finished);
        let coverage = first.diff_coverage(&second)?;
        assert!(coverage.same_on_connect);
        assert_eq!(covered(&coverage), ["t: application"]);
    }
    // SQLite attaches no database of another encoding, and each call says so.
    let (utf8, utf16) = (of("encoding='UTF-8'", one)?, of("encoding='UTF-16le'", one)?);
    let nothing_made = within(&image_from("PRAGMA user_version=1")?, None)?;
    // A view alone gives a database its encoding, and what is dropped leaves
    // it. Where nothing was ever made there is none.
    let (_, dropped) = utf16.apply(|tx| tx.execute_batch("DROP TABLE t"))?;
    let view = image_from("PRAGMA encoding='UTF-16le'; CREATE VIEW w AS SELECT 1")?;
    let view = within(&view, None)?;
    let refused = [
        (&utf8, &utf16),
        (&utf16, &utf8),
        (&nothing_made, &utf16),
        (&utf8, &dropped),
        (&utf8, &view),
    ];
    for (first, second) in refused {
        for refused in [
            first.diff(second).err(),
            first.diff_summary(second).err(),
            first.diff_coverage(second).err(),
            first.diff_preview(second, &limits).err(),
        ] {
            let why = refused.expect("two encodings were compared").to_string();
            assert!(why.contains("same text encoding"), "{why}");
        }
    }
    assert_eq!(
        covered(&utf16.diff_coverage(&nothing_made)?),
        ["t: application, not compared: removed"]
    );
    Ok(())
}

/// A name SQLite did not ask the module about is no name of the
/// application's, and one that fits two virtual tables has no owner.
#[test]
fn a_table_that_may_be_a_shadow_table_is_not_counted_as_one_of_the_application() -> Result<(), Error>
{
    let filled = "CREATE TABLE lost_data(v); INSERT INTO lost_data VALUES (1);
                  CREATE TABLE lostdata(v);
                  PRAGMA writable_schema=ON;
                  INSERT INTO sqlite_schema VALUES
                      ('table', 'Lost', 'Lost', 0, 'CREATE VIRTUAL TABLE Lost USING no_such(x)');
                  PRAGMA writable_schema=RESET;";
    for (setup, change) in [(filled, "INSERT INTO lost_data VALUES (2)"), ("", filled)] {
        let (first, second) = two(&format!("CREATE TABLE t(v); {setup}"), change)?;
        let coverage = first.diff_coverage(&second)?;
        assert_eq!(
            covered(&coverage),
            [
                "Lost: virtual, not compared: virtual",
                "lost_data: unknown, not compared: unknown",
                "lostdata: application",
                "t: application",
            ]
        );
        assert_eq!(first.diff(&second)?.tables[0].name, "lost_data");
        let summary = first.diff_summary(&second)?;
        let lost = summary.tables.iter().find(|table| table.name == "lost_data").unwrap();
        assert_eq!((counts(lost), lost.not_compared), ([None; 3], Some(NotCompared::Unknown)));
        assert!(!summary.is_empty());
    }
    // One that is not known in one of the two does not count as compared,
    // whatever it is in the other. Where a diff fails that is said instead.
    let missing = |name: &str| {
        format!(
            "PRAGMA writable_schema=ON;
             DELETE FROM sqlite_schema WHERE name = 'lost';
             INSERT INTO sqlite_schema VALUES
                 ('table', '{name}', '{name}', 0, 'CREATE VIRTUAL TABLE {name} USING no_such(x)');
             PRAGMA writable_schema=RESET;"
        )
    };
    let wide = (0..2000).map(|i| format!("c{i}")).collect::<Vec<_>>().join(", ");
    let (first, second) = two(
        &format!(
            "CREATE TABLE lost_changed(v); CREATE TABLE lost_gone(v); CREATE TABLE lost_same(v);
             CREATE TABLE lost_hidden(rowid, _rowid_, oid); CREATE TABLE lost_wide({wide});
             CREATE TABLE lost_x(v); {}",
            missing("lost")
        ),
        &format!(
            "DROP TABLE lost_x; {} DROP TABLE lost_gone;
             ALTER TABLE lost_changed ADD COLUMN w;",
            missing("lost_x")
        ),
    )?;
    for (from, to, class, x) in [
        (&first, &second, "application", "virtual, changed, not compared: virtual"),
        (&second, &first, "unknown", "unknown, changed, not compared: unknown"),
    ] {
        assert_eq!(
            covered(&from.diff_coverage(to)?),
            [
                "lost: virtual, not compared: virtual".to_owned(),
                format!("lost_changed: {class}, changed, not compared: unknown"),
                "lost_gone: unknown, not compared: unknown".to_owned(),
                format!("lost_hidden: {class}, not compared: no_key"),
                format!("lost_same: {class}, not compared: unknown"),
                format!("lost_wide: {class}, not compared: refused"),
                format!("lost_x: {x}"),
            ]
        );
    }
    // `a_b_data` is of `a_b`, and SQLite does not say that it is not of `a`.
    let (first, second) = two(
        "CREATE VIRTUAL TABLE a USING fts5(x); CREATE VIRTUAL TABLE a_b USING fts5(x)",
        "PRAGMA user_version = 1",
    )?;
    let coverage = first.diff_coverage(&second)?;
    let of = |name: &str| coverage.tables.iter().find(|table| table.name == name).unwrap();
    assert_eq!(
        (of("a_data").class, of("a_b_data").class),
        (TableClass::Shadow, TableClass::Shadow)
    );
    assert_eq!(of("a_data").virtual_table.as_deref(), Some("a"));
    assert_eq!(of("a_b_data").virtual_table, None);
    // Each snapshot is asked about its own virtual tables.
    let (first, second) = two(
        "CREATE VIRTUAL TABLE y USING rtree(id, a, b); CREATE TABLE y_mine(v)",
        "DROP TABLE y",
    )?;
    for (from, to) in [(&first, &second), (&second, &first)] {
        assert!(covered(&from.diff_coverage(to)?).contains(&"y_mine: application".to_owned()));
    }
    // A table can be the application's in one snapshot and a shadow table in
    // the other, under one statement. It is told as the second has it, and a
    // summary does not count what is a shadow table in either.
    let (first, second) = two(
        "CREATE TABLE x_content(v)",
        "CREATE VIRTUAL TABLE x USING fts5(b, content=''); INSERT INTO x_content VALUES (1)",
    )?;
    for (from, to, class) in [(&first, &second, "shadow of x"), (&second, &first, "application")] {
        let of_x = format!("x_content: {class}");
        assert!(covered(&from.diff_coverage(to)?).contains(&of_x), "{class}");
        let of_x = ("x_content".to_owned(), Err(NotCompared::Shadow));
        assert!(told(from, to)?.contains(&of_x), "{class}");
    }
    Ok(())
}

fn text(of: &str) -> Option<Value> {
    Some(Value::Text(of.to_owned()))
}

fn int(of: i64) -> Option<Value> {
    Some(Value::Integer(of))
}

/// What does not fit is told apart from every value there is, NULL among them,
/// and the rows after it are given.
#[test]
fn a_value_a_preview_has_no_room_for_is_cut_and_told() -> Result<(), Error> {
    let (first, second) = two(
        "CREATE TABLE a(k INTEGER PRIMARY KEY, v, w); CREATE TABLE b(v);
         INSERT INTO a VALUES (1, 1, 1);",
        "INSERT INTO a VALUES (2, zeroblob(1000), NULL), (3, 'abc', '');
         UPDATE a SET v = printf('%1001d', 7) WHERE k = 1;
         INSERT INTO b VALUES ('defg');",
    )?;
    let summary = first.diff_summary(&second)?;
    let diff = first.diff(&second)?;
    // Four rows: three of four values and one of two, which are 112 bytes.
    let of = |max_bytes| {
        let limits = limited(100, 20, max_bytes);
        let preview = first.diff_preview(&second, &limits)?;
        is_part(&preview, limits, &diff, &summary);
        Ok::<_, Error>(preview)
    };
    let whole = of(112 + 1000 + 3 + 1001 + 4)?;
    assert!(whole.finished && whole.tables.iter().all(|table| table.finished));
    // One byte less, and the last text is not there.
    let short = of(112 + 1000 + 3 + 1001 + 3)?;
    assert_eq!(short.tables[0], whole.tables[0]);
    assert_eq!(pairs(&short.tables[1].inserted), [(vec![int(1)], vec![None])]);
    assert!(!short.finished && !short.tables[1].finished);
    // The two long values are over this limit, each by itself.
    let cut = of(999)?;
    assert_eq!(
        pairs(&cut.tables[0].inserted),
        [
            (vec![int(2)], vec![int(2), None, Some(Value::Null)]),
            (vec![int(3)], vec![int(3), text("abc"), text("")]),
        ]
    );
    assert_eq!(pairs(&cut.tables[0].updated), [(vec![int(1)], vec![int(1), None, int(1)])]);
    assert!(!cut.tables[0].finished && cut.tables[1].finished && !cut.finished);
    // No room for the values of one more row, and room for a shorter one.
    let narrow = of(32 + 16)?;
    assert_eq!(narrow.tables[0].inserted.len(), 1);
    assert_eq!(pairs(&narrow.tables[1].inserted), [(vec![int(1)], vec![None])]);

    // A statement of the schema is cut in the same way.
    let (first, second) = two("", &format!("CREATE TABLE t(v); -- {}", "x".repeat(50)))?;
    let row = |sql| vec![vec![text("table"), text("t"), text("t"), sql]];
    let sql = "CREATE TABLE t(v)";
    for (max_bytes, sql) in [(32 + 7 + 17, text(sql)), (32 + 7 + 16, None)] {
        let preview = first.diff_preview(&second, &limited(100, 20, max_bytes))?;
        assert_eq!(preview.finished, sql.is_some());
        assert!(preview.tables[0].finished);
        assert_eq!(cells_of_schema(&preview.schema_added), row(sql));
    }
    Ok(())
}

/// Neither the schema nor the first table takes what the others have, and a
/// limit that is reached is told as one also where nothing was left.
#[test]
fn each_table_of_a_preview_has_a_limit_of_its_own() -> Result<(), Error> {
    let tables: String = (0..4)
        .map(|n| {
            format!(
                "CREATE TABLE t{n}(v); WITH c(x) AS (SELECT 1 UNION ALL SELECT x + 1 FROM c \
                 WHERE x < 5) INSERT INTO t{n} SELECT x FROM c;"
            )
        })
        .collect();
    let (first, second) = two("", &(tables + "CREATE TABLE u(v)"))?;
    let given = |max_rows, max_rows_per_table| {
        let preview =
            first.diff_preview(&second, &limited(max_rows, max_rows_per_table, 1 << 20))?;
        let tables = preview.tables.iter().map(|table| (table.inserted.len(), table.finished));
        Ok::<_, Error>((preview.schema_added.len(), tables.collect::<Vec<_>>(), preview.finished))
    };
    let (some, all) = ((3, false), (5, true));
    assert_eq!(given(100, 3)?, (3, vec![some, some, some, some, (0, true)], false));
    assert_eq!(given(10, 3)?, (3, vec![some, some, (1, false), (0, false), (0, false)], false));
    assert_eq!(given(100, 6)?, (5, vec![all, all, all, all, (0, true)], true));
    // Five rows of five, and nobody looked for a sixth.
    let full = (5, false);
    assert_eq!(given(100, 5)?, (5, vec![full, full, full, full, (0, true)], false));
    assert_eq!(given(0, 0)?, (0, vec![(0, false); 5], false));
    // A limit for a table above that of the whole is held to it.
    let none = (0, false);
    assert_eq!(given(3, 4)?, (3, vec![none; 5], false));
    let mut limits = PreviewLimits::default();
    assert_eq!(
        (limits.max_rows, limits.max_rows_per_table, limits.max_bytes),
        (100, 20, 1_048_576)
    );
    limits.max_rows = 8;
    let few = first.diff_preview(&second, &limits)?;
    let rows = few.tables.iter().map(|table| table.inserted.len()).collect::<Vec<_>>();
    assert_eq!((few.schema_added.len(), rows, few.finished), (5, vec![3, 0, 0, 0, 0], false));
    Ok(())
}

/// How deep an expression may be is a limit SQLite recommends to set. At each
/// a preview gives what a diff does or says that the table was refused, also
/// where the question it goes through the table by is the one too deep.
#[test]
fn a_preview_under_a_limit_of_on_connect_answers_where_a_diff_does() -> Result<(), Error> {
    let of = |table: &str| {
        two(
            &format!(
                "CREATE TABLE {table};
                 INSERT INTO t(a, b, c) VALUES (1, 1, 1), (2, 2, 2), (3, 3, 3), (4, 4, 4);"
            ),
            "DELETE FROM t WHERE a = 2; UPDATE t SET c = 'c' WHERE a = 3;
             INSERT INTO t(a, b, c) VALUES (5, 5, 5)",
        )
    };
    let by_key = of("t(a, b, c, PRIMARY KEY (a, b DESC)) WITHOUT ROWID")?;
    let by_rowid = of("t(a INTEGER PRIMARY KEY, b, c, d, e, f)")?;
    let mut answered = BTreeSet::new();
    // A statement of too many instructions SQLite refuses as it does one it
    // has no memory for.
    let deepest = (3..20).map(|most| (Limit::SQLITE_LIMIT_EXPR_DEPTH, most));
    let longest = (10..200).step_by(10).map(|most| (Limit::SQLITE_LIMIT_VDBE_OP, most));
    let limits = deepest.chain(longest);
    for ((limit, most), (first, second)) in
        limits.flat_map(|limit| [&by_key, &by_rowid].map(|both| (limit, both)))
    {
        let held = |snapshot: &Snapshot| {
            let on_connect: ConnectHook =
                Arc::new(move |conn| conn.set_limit(limit, most).map(|_| ()));
            let opts = Options { on_connect: Some(on_connect), ..Options::default() };
            Ok::<_, Error>(Db::import_bytes(&snapshot.export_bytes(), opts)?.head())
        };
        let (first, second) = (held(first)?, held(second)?);
        let limits = PreviewLimits::default();
        let preview = first.diff_preview(&second, &limits);
        match first.diff(&second) {
            Ok(diff) => {
                let preview = preview?;
                assert!(preview.finished, "{limit:?} {most}");
                is_part(&preview, limits, &diff, &first.diff_summary(&second)?);
                answered.insert((limit as i32, true));
            }
            // At some no question about a table can be asked.
            Err(_) => {
                let Ok(preview) = preview else { continue };
                answered.insert((limit as i32, false));
                let refused = Some(NotCompared::Refused);
                assert_eq!(preview.tables[0].not_compared, refused);
                assert!(!preview.finished && !preview.is_empty());
                assert_eq!(first.diff_summary(&second)?.tables[0].not_compared, refused);
                assert_eq!(first.diff_coverage(&second)?.tables[0].not_compared, refused);
            }
        }
    }
    assert_eq!(answered.len(), 4);
    Ok(())
}

#[test]
fn a_preview_has_the_deadline_of_a_diff() -> Result<(), Error> {
    let image = image_from(&filled(200_000, "'the same'"))?;
    let short = Some(Duration::from_millis(5));
    let (first, second) = (within(&image, short)?, within(&image, None)?);
    let limits = PreviewLimits::default();
    for (a, b) in [(&first, &second), (&second, &first)] {
        let stopped = a.diff_preview(b, &limits);
        assert!(is_interrupt(&stopped), "{stopped:?}");
    }
    assert!(within(&image, HOUR)?.diff_preview(&second, &limits)?.is_empty());
    let none_left = within(&image, Some(Duration::ZERO))?;
    assert!(is_interrupt(&none_left.diff_preview(&second, &limits)));
    assert!(none_left.diff_preview(&none_left, &limits)?.is_empty());
    Ok(())
}

/// Where a diff fails, the others say at which table and for what.
#[test]
fn a_table_no_diff_can_compare_is_told_and_the_others_are_counted() -> Result<(), Error> {
    let wide = (0..2000).map(|i| format!("c{i}")).collect::<Vec<_>>().join(", ");
    let (first, second) = two(
        &format!(
            "CREATE TABLE hidden(rowid, _rowid_, oid); CREATE TABLE t(v); CREATE TABLE w({wide});"
        ),
        "INSERT INTO t VALUES (1), (2)",
    )?;
    assert!(first.diff(&second).is_err());
    assert_eq!(
        covered(&first.diff_coverage(&second)?),
        [
            "hidden: application, not compared: no_key",
            "t: application",
            "w: application, not compared: refused",
        ]
    );
    assert_eq!(
        told(&first, &second)?,
        [
            ("hidden".to_owned(), Err(NotCompared::NoKey)),
            ("t".to_owned(), Ok([0, 2, 0])),
            ("w".to_owned(), Err(NotCompared::Refused)),
        ]
    );
    let preview = first.diff_preview(&second, &PreviewLimits::default())?;
    let rows = |table: &forklite::TablePreview| (table.inserted.len(), table.finished);
    let t = preview.tables.iter().map(rows).collect::<Vec<_>>();
    assert_eq!(t, [(0, false), (2, true), (0, false)]);
    // Text that is no UTF-8 cannot be given, and can be counted. Where it is
    // not reached, or cut, it is not in the way.
    let (first, second) =
        two("CREATE TABLE t(v)", "INSERT INTO t VALUES (1), (CAST(x'ff' AS TEXT))")?;
    assert!(first.diff(&second).is_err());
    assert_eq!(told(&first, &second)?, [("t".to_owned(), Ok([0, 2, 0]))]);
    let failed = first.diff_preview(&second, &PreviewLimits::default()).unwrap_err().to_string();
    assert!(failed.contains("invalid utf-8"), "{failed}");
    assert_eq!(first.diff_preview(&second, &limited(1, 1, 99))?.tables[0].inserted.len(), 1);
    assert_eq!(first.diff_preview(&second, &limited(9, 9, 32))?.tables[0].inserted.len(), 2);
    Ok(())
}

/// Two images whose schemas were written to by hand, from the SQL that makes
/// each and an edit of its `sqlite_schema`.
fn edited(images: [(&str, &str); 2]) -> Result<[Snapshot; 2], Error> {
    let [first, second] = images.map(|(sql, edit)| {
        let fork = Db::new(Options::default())?.fork()?;
        fork.conn().execute_batch(&format!("{sql}; PRAGMA writable_schema=ON; {edit}"))?;
        fork.into_snapshot()
    });
    Ok([first?, second?])
}

/// What is done with a name between two looks at the clock follows its
/// length. Any SQL that may make a table can make one with this name, and
/// copying for each `_` all that comes before it takes a minute here. There is
/// no deadline, because where one would stop the call is not certain.
#[test]
fn a_long_name_takes_no_longer_than_its_length() -> Result<(), Error> {
    let table = format!("CREATE TABLE \"{}\"(v);", "_".repeat(60_000));
    let and_virtual =
        format!("{table} CREATE VIRTUAL TABLE \"{}\" USING rtree(id, a, b)", "_".repeat(24_000));
    for (sql, tables) in [(&table, 1), (&and_virtual, 5)] {
        let (first, second) = two("", sql)?;
        let started = Instant::now();
        assert_eq!(first.diff_coverage(&second)?.tables.len(), tables);
        assert_eq!(first.diff_summary(&second)?.tables.len(), tables);
        let took = started.elapsed();
        assert!(took < Duration::from_secs(10), "{tables} tables took {took:?}");
    }
    Ok(())
}

/// SQLite takes the type of a row of the schema in any case, and up to a zero
/// byte. There is no doubt which table such a row is for, and all four calls
/// compare it.
#[test]
fn a_table_whose_type_is_written_in_capitals_is_compared_like_any_other() -> Result<(), Error> {
    let made = |change: &str| {
        format!(
            "CREATE TABLE k(a, b, PRIMARY KEY (b)) WITHOUT ROWID; INSERT INTO k VALUES (1, 1);
             CREATE TABLE t(v); INSERT INTO t VALUES (1), (2); {change}"
        )
    };
    let (one, two) = (made(""), made("UPDATE t SET v = 7 WHERE v = 1; DELETE FROM k"));
    let whole = {
        let [first, second] = edited([(&one, ""), (&two, "")])?;
        first.diff(&second)?
    };
    assert_eq!(whole.tables.len(), 2);
    for typed in ["'TABLE'", "'tAbLe'", "'table' || char(0)", "'TABLE' || char(0) || 'view'"] {
        let typed = format!("UPDATE sqlite_schema SET type = {typed}");
        let [first, second] = edited([(&one, &typed), (&two, &typed)])?;
        assert_eq!(first.diff(&second)?, whole, "{typed}");
        let tables = ["k: application", "t: application"];
        assert_eq!(covered(&first.diff_coverage(&second)?), tables, "{typed}");
        let counts = [("k".to_owned(), Ok([1, 0, 0])), ("t".to_owned(), Ok([0, 0, 1]))];
        assert_eq!(told(&first, &second)?, counts, "{typed}");
        let (limits, summary) = (PreviewLimits::default(), first.diff_summary(&second)?);
        is_part(&first.diff_preview(&second, &limits)?, limits, &whole, &summary);
        // In one of the two alone it is another row of the schema, and the
        // table is given whole, as one whose statement changed.
        for (images, inserted) in
            [([(&one, typed.as_str()), (&two, "")], 2), ([(&one, ""), (&two, typed.as_str())], 2)]
        {
            let [first, second] = edited(images.map(|(sql, edit)| (sql.as_str(), edit)))?;
            let diff = first.diff(&second)?;
            assert_eq!((diff.schema_removed.len(), diff.schema_added.len()), (2, 2), "{typed}");
            let of_t: Vec<_> = diff.tables.iter().map(|t| (&*t.name, t.inserted.len())).collect();
            assert_eq!(of_t, [("t", inserted)], "{typed}");
            let replaced = |name| format!("{name}: application, changed, not compared: replaced");
            assert_eq!(covered(&first.diff_coverage(&second)?), ["k", "t"].map(replaced));
        }
    }
    Ok(())
}

/// Where SQLite lists another table than the rows of the schema say, a diff
/// that would have to read it fails and says so, and the other calls say of the
/// table that it is not known.
#[test]
fn a_table_on_which_sqlite_and_the_schema_do_not_agree_is_not_known() -> Result<(), Error> {
    let of_t = |change: &str| {
        format!("CREATE TABLE t(v); INSERT INTO t VALUES (1); CREATE TABLE u(v); {change}")
    };
    // Two rows for one table, of which SQLite takes the one it reads first.
    let twice = |a: &str, b: &str| {
        format!(
            "CREATE TABLE a{a}; CREATE TABLE b{b}; CREATE TABLE u(v);
             INSERT INTO a(v) VALUES (1); INSERT INTO b(v) VALUES (1)"
        )
    };
    let as_one = "UPDATE sqlite_schema SET name = 't', tbl_name = 't',
                      sql = 'CREATE TABLE IF NOT EXISTS t' || substr(sql, 15)
                  WHERE name IN ('a', 'b');";
    let one = of_t("");
    let (longer, shorter) = (twice("(v, w DEFAULT 7)", "(v)"), twice("(v)", "(v, w DEFAULT 7)"));
    let gone = "CREATE TABLE u(v)".to_owned();
    let named_t = "UPDATE sqlite_schema SET name = 'T', tbl_name = 'T' WHERE name = 't';";
    let longer_name =
        "UPDATE sqlite_schema SET sql = 'CREATE TABLE IF NOT EXISTS t(v)' WHERE name = 't';";
    let beside = &format!(
        "{as_one} UPDATE sqlite_schema SET type = 'TABLE' WHERE name = 't' AND rowid = 1;"
    );
    let zero_beside = &beside.replace("'TABLE'", "'table' || char(0)");
    let other_name = &format!("{as_one} UPDATE sqlite_schema SET name = 'T' WHERE rowid = 1;");
    let unknown = |name: &str| format!("{name}: unknown, not compared: unknown");
    let changed = |name: &str| format!("{name}: unknown, changed, not compared: unknown");
    let known_in_second = "t: application, changed, not compared: unknown".to_owned();
    let u = "u: application".to_owned();
    // The last says at which table a diff fails and in which snapshot, or how
    // many rows it gives.
    for (images, tables, answer) in [
        // Of these two SQLite reads one by the first row and one by the other.
        ([(&longer, as_one), (&shorter, as_one)], vec![unknown("t"), u.clone()], Err("t second")),
        ([(&longer, as_one), (&longer, as_one)], vec![unknown("t"), u.clone()], Err("t second")),
        ([(&longer, beside), (&shorter, beside)], vec![changed("t"), u.clone()], Err("t second")),
        (
            [(&longer, zero_beside), (&shorter, zero_beside)],
            vec![changed("t"), u.clone()],
            Err("t second"),
        ),
        // The first has a row more than the second, which has one like the
        // other.
        (
            [(&longer, as_one), (&one, longer_name)],
            vec![known_in_second.clone(), u.clone()],
            Err("t first"),
        ),
        ([(&one, longer_name), (&longer, as_one)], vec![changed("t"), u.clone()], Err("t second")),
        // Nothing of the first is read here, and nothing is left out.
        ([(&longer, as_one), (&one, "")], vec![known_in_second, u.clone()], Ok(1)),
        ([(&longer, as_one), (&gone, "")], vec![unknown("t"), u.clone()], Ok(0)),
        (
            [(&one, named_t), (&one, named_t)],
            vec![unknown("T"), unknown("t"), u.clone()],
            Err("T second"),
        ),
        (
            [(&longer, other_name), (&longer, other_name)],
            vec![unknown("T"), unknown("t"), u.clone()],
            Err("T second"),
        ),
    ] {
        let what = format!("{images:?}");
        let [first, second] = edited(images.map(|(sql, edit)| (sql.as_str(), edit)))?;
        // Two images made alike share no page, so nothing says they are one.
        assert_eq!(covered(&first.diff_coverage(&second)?), tables, "{what}");
        let unknown = tables[..tables.len() - 1]
            .iter()
            .map(|table| (table.split(':').next().unwrap().to_owned(), Err(NotCompared::Unknown)));
        let expected: Vec<Told> = unknown.chain([("u".to_owned(), Ok([0; 3]))]).collect();
        assert_eq!(told(&first, &second)?, expected, "{what}");
        assert!(!first.diff_summary(&second)?.is_empty(), "{what}");
        assert!(!first.diff_preview(&second, &PreviewLimits::default())?.finished, "{what}");
        match (first.diff(&second), answer) {
            (Ok(diff), Ok(rows)) => {
                let given: usize = diff.tables.iter().map(|table| table.inserted.len()).sum();
                assert_eq!(given, rows, "{what}");
                assert_eq!(diff.schema_removed.len(), 2, "{what}");
            }
            (Err(Error::Sqlite(why)), Err(at)) => {
                let (table, snapshot) = at.split_once(' ').unwrap();
                let said = why.to_string();
                assert!(said.starts_with(&format!("table {table} cannot be compared")), "{said}");
                assert!(said.contains(&format!("in the {snapshot} snapshot")), "{said}");
                assert_eq!(why.sqlite_error_code(), Some(rusqlite::ErrorCode::Unknown), "{said}");
            }
            (given, _) => panic!("{what}: {given:?}"),
        }
    }
    // A view that comes first is what the name means, and SQLite lists it.
    let both = "CREATE TABLE a(v); CREATE VIEW b AS SELECT 1 AS v; CREATE TABLE u(v)";
    let table_first = "UPDATE sqlite_schema SET name = 't', tbl_name = 't',
                           sql = CASE type WHEN 'view' THEN 'CREATE VIEW IF NOT EXISTS t AS SELECT 1'
                                           ELSE 'CREATE TABLE IF NOT EXISTS t(v)' END
                       WHERE name IN ('a', 'b');";
    let view_first =
        &format!("{table_first} UPDATE sqlite_schema SET rowid = -1 WHERE type = 'view';");
    let [first, second] = edited([(both, table_first), (both, view_first)])?;
    // SQLite does not compare a table with a view, which says more.
    let refused = "t: application, not compared: refused".to_owned();
    for (from, to, snapshot, t) in
        [(&first, &second, "second", unknown("t")), (&second, &first, "first", refused)]
    {
        assert_eq!(covered(&from.diff_coverage(to)?), [t, u.clone()]);
        assert!(!from.diff_summary(to)?.is_empty());
        let failed = from.diff(to).unwrap_err().to_string();
        assert!(failed.contains(&format!("in the {snapshot} snapshot")), "{failed}");
    }
    // With this setting SQLite does not hold a row of what it attaches to its
    // statement, and lists a table that no row says there is.
    let lax: ConnectHook = Arc::new(|conn| conn.execute_batch("PRAGMA writable_schema=ON"));
    let an_index = "UPDATE sqlite_schema SET type = 'index' WHERE name = 't';";
    let alone = "CREATE TABLE t(v); INSERT INTO t VALUES (1)".to_owned();
    for with_t in [&one, &alone] {
        let [first, second] = edited([(&gone, ""), (with_t, an_index)])?;
        let first = hooked(&first.export_bytes(), Some(&lax))?.head();
        assert_eq!(covered(&first.diff_coverage(&second)?)[0], unknown("t"));
        let failed = first.diff(&second).unwrap_err().to_string();
        assert!(failed.contains("table t cannot be compared"), "{failed}");
    }
    Ok(())
}

/// A count is that of the rows of the table. SQLite can read a table by an
/// index that has all its columns, and in a damaged database that index can
/// lack a row. The count is still the length of the list of a diff that read
/// the table, and is not that of one that read the index.
#[test]
fn a_count_is_that_of_the_table_in_a_damaged_database_too() -> Result<(), Error> {
    let by_hand =
        |sql: &str| format!("PRAGMA writable_schema=ON; {sql}; PRAGMA writable_schema=RESET;");
    let damage = by_hand("UPDATE sqlite_schema SET sql = sql || ' WHERE v < 3' WHERE name = 'i'")
        + "REINDEX i;"
        + &by_hand("UPDATE sqlite_schema SET sql = 'CREATE INDEX i ON t(v)' WHERE name = 'i'");
    let more = "INSERT INTO t VALUES (2, 2), (3, 3)";
    for (table, listed) in [
        // A diff reads the table by its key. The index is the shorter one: it
        // is without the generated column, which no diff asks for.
        (
            format!(
                "CREATE TABLE t(k INTEGER PRIMARY KEY, v, g AS (hex(v) || '{}') STORED);
                 CREATE INDEX i ON t(v);
                 INSERT INTO t VALUES (1, 1); {more};",
                "x".repeat(40)
            ),
            3,
        ),
        // By these statistics a diff reads the index, and sorts.
        (
            format!(
                "CREATE TABLE t(k INTEGER PRIMARY KEY, v) WITHOUT ROWID; CREATE INDEX i ON t(v);
                 INSERT INTO t VALUES (1, 1); ANALYZE; {more};
                 ANALYZE sqlite_autoindex_t_1;"
            ),
            2,
        ),
    ] {
        let (first, second) = two("", &format!("{table} {damage}"))?;
        let diff = first.diff(&second)?;
        let of_t = diff.tables.iter().find(|table| table.name == "t").unwrap();
        assert_eq!(of_t.inserted.len(), listed, "{table}");
        let told = told(&first, &second)?;
        assert!(told.contains(&("t".to_owned(), Ok([0, 3, 0]))), "{table}: {told:?}");
    }
    // The same for rows that were updated, whichever side is the damaged one.
    let table = format!(
        "CREATE TABLE t(k INTEGER PRIMARY KEY, v, g AS (hex(v) || '{}') STORED) WITHOUT ROWID;
         CREATE INDEX i ON t(v);
         INSERT INTO t VALUES (1, 1), (2, 2), (3, 3);",
        "x".repeat(40)
    );
    let (first, second) = two(&table, &format!("UPDATE t SET v = v * 2; {damage}"))?;
    for (from, to) in [(&first, &second), (&second, &first)] {
        assert_eq!(from.diff(to)?.tables[0].updated.len(), 3);
        assert_eq!(told(from, to)?, [("t".to_owned(), Ok([0, 0, 3]))]);
    }
    Ok(())
}

/// A limit on the length of a statement can refuse the query of a diff, and
/// take the shorter one that counts its rows.
#[test]
fn a_table_is_not_counted_where_only_the_count_is_not_refused() -> Result<(), Error> {
    let column = "c".repeat(1000);
    let (first, second) = two("", &format!("CREATE TABLE t({column}); INSERT INTO t VALUES (1)"))?;
    let mut seen = BTreeSet::new();
    for longest in 1040..1080 {
        let held = |snapshot: &Snapshot| {
            let on_connect: ConnectHook = Arc::new(move |conn| {
                conn.set_limit(Limit::SQLITE_LIMIT_SQL_LENGTH, longest).map(|_| ())
            });
            let opts = Options { on_connect: Some(on_connect), ..Options::default() };
            Ok::<_, Error>(Db::import_bytes(&snapshot.export_bytes(), opts)?.head())
        };
        let (first, second) = (held(&first)?, held(&second)?);
        let Ok(told) = told(&first, &second) else { continue };
        let counted = told == [("t".to_owned(), Ok([0, 1, 0]))];
        assert_eq!(counted, first.diff(&second).is_ok(), "{longest}: {told:?}");
        seen.insert(counted);
    }
    assert_eq!(seen.len(), 2);
    Ok(())
}

/// Each thing a coverage lists as outside every diff is one two snapshots
/// can differ in and have an empty diff.
#[test]
fn what_is_outside_every_diff_is_in_none() -> Result<(), Error> {
    let setup = "CREATE TABLE t(id INTEGER PRIMARY KEY, v, g AS (v + 1) STORED);
                 INSERT INTO t VALUES (1, 0.0), (2, 5);
                 CREATE INDEX i ON t(v);";
    let by_hand =
        |sql: &str| format!("PRAGMA writable_schema=ON; {sql}; PRAGMA writable_schema=RESET;");
    // The word that finds each in the list, and a change of nothing else.
    let cases = [
        ("header", "PRAGMA user_version = 7; PRAGMA application_id = 8;".to_owned()),
        // A row of the index is taken out behind the back of the table.
        (
            "indexes",
            by_hand(
                "UPDATE sqlite_schema SET sql = 'CREATE INDEX i ON t(v) WHERE v < 3' WHERE name = 'i'",
            ) + "REINDEX i;"
                + &by_hand(
                    "UPDATE sqlite_schema SET sql = 'CREATE INDEX i ON t(v)' WHERE name = 'i'",
                ),
        ),
        // The values stay as they were stored under the other expression.
        (
            "generated",
            by_hand(
                "UPDATE sqlite_schema SET sql = replace(sql, 'v + 1', 'v + 2') WHERE name = 't'",
            ) + "UPDATE t SET v = v;"
                + &by_hand(
                    "UPDATE sqlite_schema SET sql = replace(sql, 'v + 2', 'v + 1') WHERE name = 't'",
                ),
        ),
        ("zero", "UPDATE t SET v = -0.0 WHERE id = 1".to_owned()),
        (
            "free pages",
            "CREATE TABLE u(v); INSERT INTO u VALUES (zeroblob(9000)); DROP TABLE u;".to_owned(),
        ),
    ];
    for (word, change) in &cases {
        let (first, second) = two(setup, change)?;
        assert!(first.export_bytes() != second.export_bytes(), "{word}: nothing changed");
        let diff = first.diff(&second)?;
        assert!(diff.is_empty(), "{word}: {diff:?}");
        let (summary, coverage) = (first.diff_summary(&second)?, first.diff_coverage(&second)?);
        assert!(summary.is_empty() && !summary.same_image && !coverage.same_image, "{word}");
        assert_eq!(coverage.outside.iter().filter(|said| said.contains(word)).count(), 1, "{word}");
        assert_eq!(coverage.outside.len(), cases.len());
    }
    // What the changes were for is there to be seen without a diff.
    let read = |change: &str, sql: &str| {
        two(setup, change)?.1.read(|conn| conn.query_row(sql, [], |row| row.get::<_, String>(0)))
    };
    let damaged = "SELECT group_concat(integrity_check) FROM pragma_integrity_check";
    assert!(read(&cases[1].1, damaged)?.contains("missing from index i"));
    assert_eq!(read(&cases[2].1, "SELECT group_concat(g) FROM t")?, "2.0,7");
    let zero: f64 = two(setup, &cases[3].1)?
        .1
        .read(|conn| conn.query_row("SELECT v FROM t", [], |r| r.get(0)))?;
    assert!(zero == 0.0 && zero.is_sign_negative());
    Ok(())
}

#[test]
fn a_summary_and_a_coverage_have_the_deadline_of_a_diff() -> Result<(), Error> {
    let image = image_from(&filled(200_000, "'the same'"))?;
    let short = Some(Duration::from_millis(5));
    let (first, second) = (within(&image, short)?, within(&image, None)?);
    for (a, b) in [(&first, &second), (&second, &first)] {
        let stopped = a.diff_summary(b);
        assert!(is_interrupt(&stopped), "{stopped:?}");
    }
    assert!(within(&image, HOUR)?.diff_summary(&second)?.is_empty());

    let none_left = within(&image, Some(Duration::ZERO))?;
    assert!(is_interrupt(&none_left.diff_coverage(&second)));
    assert!(is_interrupt(&second.diff_coverage(&none_left)));
    // One image is one image however little time there is.
    assert!(none_left.diff_summary(&none_left)?.is_empty());
    assert!(none_left.diff_coverage(&none_left)?.same_image);
    // Wherever the time runs out the answer is whole or there is none: a
    // table that was not reached is not told as one SQLite refused.
    let tables: String = (0..60).map(|i| format!("CREATE TABLE t{i}(a, b);")).collect();
    let (first, second) = (image_from(&tables)?, image_from(&(tables + "DELETE FROM t1"))?);
    let (first, second) = (within(&first, None)?, within(&second, None)?);
    let started = Instant::now();
    let whole = first.diff_coverage(&second)?;
    let took = started.elapsed();
    assert!(whole.tables.len() == 60 && whole.tables.iter().all(|t| t.not_compared.is_none()));
    let mut stopped = 0;
    for part in 0..20 {
        let first = within(&first.export_bytes(), Some(took * part / 20))?;
        match first.diff_coverage(&second) {
            Ok(coverage) => assert_eq!(coverage, whole, "after {part}/20 of its time"),
            late => {
                assert!(is_interrupt(&late), "{part}/20: {late:?}");
                stopped += 1;
            }
        }
    }
    assert!(stopped > 0);
    Ok(())
}
