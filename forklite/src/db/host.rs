//! A fork whose connection is of a SQLite the program brings.

use std::sync::Arc;
use std::sync::atomic::Ordering;

use parking_lot::Mutex;

use super::{Error, LIVE_FORKS, PartImage, SchemaId, Shared, Snapshot, sound, to_open};
use crate::ffi::vfs::{self, ForkFile};

/// A writable branch of a snapshot, for a connection that the library neither
/// opens nor sees: one of another SQLite in the program, which was given the
/// VFS (`ffi/host.rs`).
///
/// It has one connection at a time. Once that is closed another can be opened,
/// and finds what the one before committed, as in a file.
///
/// Nothing of the pool is involved: the connection is opened for this fork and
/// is never pointed at another snapshot.
///
/// **What is not seen here is a `main` that was replaced**, as
/// `sqlite3_deserialize` does: that closes the file, and what the connection
/// holds from then on is not in the fork. [`HostFork::is_open`] is false then,
/// and only who holds the connection can tell it from one that is closed.
pub struct HostFork {
    file: Arc<ForkFile>,
    part: Option<Box<PartImage>>,
    shared: Arc<Shared>,
    /// The number the file was published under last. Locked for the length of
    /// each call, so that of two that publish one finds the file in use.
    published: Mutex<Option<u64>>,
}

impl Snapshot {
    /// A writable branch for a connection of another SQLite. O(1).
    #[doc(hidden)]
    pub fn host_fork(&self) -> HostFork {
        let (table, part) = to_open(self.table.clone());
        LIVE_FORKS.fetch_add(1, Ordering::Relaxed);
        HostFork {
            file: ForkFile::new(table),
            part,
            shared: self.shared.clone(),
            published: Mutex::new(None),
        }
    }
}

impl HostFork {
    /// The name of the VFS in the other SQLite.
    pub fn vfs_name() -> String {
        vfs::host_name().to_string_lossy().into_owned()
    }

    /// The name to open the database by, once and as `main`. `None` while a
    /// connection has it open, or can still open it by an earlier name.
    ///
    /// The connection has to set `journal_mode=MEMORY` before it writes: the
    /// VFS has no file for a journal, and a write fails without it.
    pub fn publish(&self) -> Option<String> {
        let mut published = self.published.lock();
        if self.is_open() {
            return None;
        }
        let (id, name) = vfs::publish(self.file.clone());
        *published = Some(id);
        Some(name)
    }

    /// Takes the last name back, if nothing opened it.
    pub fn unpublish(&self) {
        if let Some(id) = self.published.lock().take() {
            vfs::unpublish(id);
        }
    }

    /// Whether a connection has the file open, or a name to open it by is
    /// out. SQLite's handle holds a reference to the file, and so does the
    /// name.
    pub fn is_open(&self) -> bool {
        Arc::strong_count(&self.file) > 1
    }

    /// Freezes what was committed. Fails with [`Error::TransactionOpen`]
    /// while a transaction that writes is open, and in the exclusive locking
    /// mode, where SQLite does not say that one has ended.
    ///
    /// The snapshot has a schema of its own to the pool, also when nothing was
    /// changed: what the other SQLite did to it is not known.
    pub fn snapshot(&self) -> Result<Snapshot, Error> {
        let table = self.file.committed().ok_or(Error::TransactionOpen)?;
        let table = sound(table, self.part.as_deref())?;
        Ok(Snapshot { table, schema_id: SchemaId::fresh(), shared: self.shared.clone() })
    }
}

impl Drop for HostFork {
    fn drop(&mut self) {
        self.unpublish();
        LIVE_FORKS.fetch_sub(1, Ordering::Relaxed);
    }
}

#[cfg(test)]
mod tests {
    //! With the SQLite this crate brings in the place of the other one: its
    //! VFS opens the same names. The Python package has the tests on a host's.

    use rusqlite::{Connection, OpenFlags};

    use super::*;
    use crate::{Db, Options};

    /// Opens `name` as the other SQLite does, without the library.
    #[expect(clippy::disallowed_methods, reason = "stands in for a connection of another SQLite")]
    fn opened(name: String) -> rusqlite::Result<Connection> {
        Connection::open_with_flags_and_vfs(name, OpenFlags::SQLITE_OPEN_READ_WRITE, vfs::name())
    }

    fn open(fork: &HostFork) -> Connection {
        let conn = opened(fork.publish().unwrap()).unwrap();
        fork.unpublish();
        conn.execute_batch("PRAGMA journal_mode=MEMORY").unwrap();
        conn
    }

    fn count(snapshot: &Snapshot) -> i64 {
        snapshot.read(|conn| conn.query_row("SELECT count(*) FROM t", [], |r| r.get(0))).unwrap()
    }

    fn base() -> Snapshot {
        let db = Db::new(Options::default()).unwrap();
        db.head()
            .apply(|tx| tx.execute_batch("CREATE TABLE t(a); INSERT INTO t VALUES (1);"))
            .unwrap()
            .1
    }

    #[test]
    #[cfg_attr(miri, ignore = "runs SQLite")]
    fn a_snapshot_has_what_was_committed() {
        let base = base();
        let fork = base.host_fork();
        assert!(fork.snapshot().unwrap().ptr_eq(&base));
        let conn = open(&fork);
        assert!(fork.is_open());
        assert!(fork.publish().is_none(), "one connection at a time");
        conn.execute_batch("BEGIN; INSERT INTO t VALUES (2);").unwrap();
        assert!(matches!(fork.snapshot(), Err(Error::TransactionOpen)));
        conn.execute_batch("COMMIT").unwrap();
        assert_eq!(count(&fork.snapshot().unwrap()), 2);
        conn.execute_batch("BEGIN; DELETE FROM t;").unwrap();
        drop(conn);
        assert!(!fork.is_open());
        assert_eq!(count(&fork.snapshot().unwrap()), 2);
        let conn = open(&fork);
        conn.execute_batch("DELETE FROM t").unwrap();
        assert_eq!(count(&fork.snapshot().unwrap()), 0);
        assert_eq!(count(&base), 1);

        // In this mode SQLite keeps its lock after a commit.
        conn.execute_batch("PRAGMA locking_mode=EXCLUSIVE; INSERT INTO t VALUES (3);").unwrap();
        assert!(matches!(fork.snapshot(), Err(Error::TransactionOpen)));
        drop(conn);
        assert_eq!(count(&fork.snapshot().unwrap()), 1);
    }

    #[test]
    #[cfg_attr(miri, ignore = "runs SQLite")]
    fn a_fork_nobody_wrote_to_gives_back_the_bytes_of_an_image_cut_in_a_page() {
        let mut image = base().export_bytes();
        image.extend_from_slice(&[7; 100]);
        let odd = Db::import_bytes(&image, Options::default()).unwrap().head();
        let fork = odd.host_fork();
        assert_eq!(fork.snapshot().unwrap().export_bytes(), image);
        let conn = open(&fork);
        conn.execute_batch("INSERT INTO t VALUES (2)").unwrap();
        assert_eq!(count(&fork.snapshot().unwrap()), 2);
    }

    #[test]
    #[cfg_attr(miri, ignore = "runs SQLite")]
    fn a_name_that_is_taken_back_opens_nothing() {
        let fork = base().host_fork();
        let name = fork.publish().unwrap();
        assert!(fork.is_open());
        fork.unpublish();
        assert!(!fork.is_open());
        assert!(opened(name).is_err());
    }
}
