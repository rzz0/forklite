//! Public API: [`Db`], [`Snapshot`] and [`Fork`].

use std::cell::Cell;
use std::fmt;
use std::io::{self, Write};
use std::path::Path;
use std::sync::Arc;
use std::sync::atomic::{AtomicU64, AtomicUsize, Ordering};
use std::time::Duration;

use parking_lot::Mutex;
use rusqlite::hooks::{AuthContext, Authorization};
use rusqlite::types::ValueRef;
use rusqlite::{Connection, OpenFlags, TransactionState, ffi};

use crate::deadline::{self, Clock};
use crate::diff::{
    self, Count, Diff, DiffCoverage, DiffPreview, DiffReading, DiffSummary, Held, PreviewLimits,
};
use crate::ffi::conn as raw;
use crate::ffi::vfs::{self, ForkFile};
use crate::page_table::{self, PAGE_SIZE, PageTable};
use crate::policy::{Own, Policy};
use crate::probe::{self, Phase};

mod host;
mod replace;

pub use host::HostFork;

const SQLITE_MAGIC: &[u8; 16] = b"SQLite format 3\0";
/// Header value at bytes 18 and 19 that marks a WAL-mode database.
const WAL_FORMAT: u8 = 2;
/// Offset of the schema cookie in the database header. SQLite increments it
/// on every schema change.
const SCHEMA_COOKIE_OFFSET: u64 = 40;
/// Offset of the file change counter in the database header. SQLite
/// increments it in every transaction that changes the file.
const CHANGE_COUNTER_OFFSET: u64 = 24;
/// Offset of the two bytes of the database header that give the size of a
/// page of SQLite's.
const PAGE_SIZE_OFFSET: u64 = 16;

static LIVE_FORKS: AtomicUsize = AtomicUsize::new(0);
static NEXT_SCHEMA_ID: AtomicU64 = AtomicU64::new(1);

/// Identifies one exact schema: two snapshots with the same id have
/// identical `sqlite_schema` contents. A connection that parsed the schema of
/// one can be pointed at the other without reparsing.
///
/// A child keeps its parent's id when the schema cookie did not change, and
/// gets a fresh id when it did. Ids are never reused, so two branches that
/// each ran DDL get different ids even if their cookies are equal.
///
/// With a virtual table in the schema the id says more. A module keeps what
/// it likes in the connection, and notices that the file moved by means that
/// repeat across siblings, as the cookie does: FTS5 counts the changes of its
/// configuration. So there a child whose transaction changed anything gets a
/// fresh id, and a connection goes from a snapshot to a child it made itself
/// and to no other. That is one line of versions, which is all a module sees
/// on a connection of stock SQLite, so no module has to be known here.
///
/// A snapshot always has one. A pooled connection has `Option<SchemaId>`:
/// `None` is a connection whose parsed schema matches no snapshot, and it is
/// equal to no snapshot's id because it is not an id.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
struct SchemaId(u64);

impl SchemaId {
    /// An id no snapshot has had.
    fn fresh() -> SchemaId {
        SchemaId(NEXT_SCHEMA_ID.fetch_add(1, Ordering::Relaxed))
    }

    /// The id of the schema a snapshot with this cookie has, in the modes
    /// that give every schema a cookie of its own.
    fn of_cookie(cookie: u32) -> SchemaId {
        SchemaId(u64::from(cookie))
    }

    /// The id of the schema with this content hash.
    fn of_hash(hash: u64) -> SchemaId {
        SchemaId(hash)
    }

    /// The cookie this id was made from, as the header stores it. For an id
    /// made any other way these are its low four bytes.
    fn cookie_bytes(self) -> [u8; 4] {
        let [.., a, b, c, d] = self.0.to_be_bytes();
        [a, b, c, d]
    }
}

/// Distance between the cookies handed out by `fresh_unique_cookie`. SQLite
/// adds one to the cookie for every schema-changing statement, so a
/// transaction may run this many of them before its own cookie could reach
/// the next handed-out value.
const UNIQUE_COOKIE_STRIDE: u32 = 1 << 12;
static NEXT_UNIQUE_COOKIE: std::sync::atomic::AtomicU32 =
    std::sync::atomic::AtomicU32::new(0x4000_0000);

/// A schema cookie no other snapshot in the process carries. Used only by
/// [`SchemaIdentity::UniqueCookie`].
fn fresh_unique_cookie() -> u32 {
    NEXT_UNIQUE_COOKIE.fetch_add(UNIQUE_COOKIE_STRIDE, Ordering::Relaxed)
}

/// How a reused connection is made to drop the pages it cached from the
/// snapshot it served before. Experiment switch, not part of the API.
#[doc(hidden)]
#[cfg_attr(not(feature = "internal-test-variants"), allow(dead_code))]
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum CacheReset {
    /// Answer SQLite's next version read with an impossible value. Relies
    /// on how the pager validates its cache, which SQLite does not document.
    /// The default up to 0.1.1; kept for comparison.
    Counter,
    /// Call `SQLITE_FCNTL_RESET_CACHE`, the documented way (default).
    FileControl,
    /// Do nothing. Incorrect; exists to show what goes wrong.
    None,
}

/// How the library purges the cache when nobody chooses: the same with and
/// without the feature `internal-test-variants`.
const DEFAULT_CACHE_RESET: CacheReset = CacheReset::FileControl;

/// The message of the error a call gets when SQLite did not purge the cache
/// of the connection it was about to reuse.
const PURGE_REFUSED: &str = "SQLite did not purge the page cache of a reused connection \
     (SQLITE_FCNTL_RESET_CACHE); the connection was closed";

/// How a reused connection is kept from using a schema it parsed from a
/// different snapshot. Experiment switch, not part of the API.
#[doc(hidden)]
#[cfg_attr(not(feature = "internal-test-variants"), allow(dead_code))]
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum SchemaIdentity {
    /// Schema ids assigned by lineage; a connection only serves snapshots
    /// with the id it parsed (default).
    Lineage,
    /// Lineage ids, but a connection that parsed another schema is not
    /// passed over: it is taken and its schema discarded. A new connection
    /// is opened only when the pool is empty.
    LineageReload,
    /// No identity: any connection serves any snapshot and SQLite's own
    /// schema-cookie check is all there is. Incorrect when branches change
    /// the schema; exists to show what goes wrong.
    CookieOnly,
    /// Any connection serves any snapshot, and its schema is discarded and
    /// parsed again on every reuse.
    AlwaysReload,
    /// Every snapshot whose schema changed gets a process-unique schema
    /// cookie written into its header, and SQLite's own cookie check is
    /// trusted to notice. Any connection serves any snapshot. Incorrect:
    /// SQLite checks a statement's cookie when the statement runs, not the
    /// connection's schema when it is prepared.
    UniqueCookie,
    /// As `UniqueCookie`, and the schema is discarded explicitly whenever
    /// the connection last parsed another cookie. The identity lives in the
    /// file header instead of beside the snapshot.
    UniqueCookieChecked,
    /// The id is a hash of the schema table (root pages included) and of
    /// the page size, encoding and auto-vacuum mode, computed whenever the
    /// cookie changed. Branches that reach the same schema independently
    /// share connections; the price is one pass over the schema per
    /// schema-changing commit.
    ContentHash,
}

impl SchemaIdentity {
    fn rewrites_cookie(self) -> bool {
        matches!(self, SchemaIdentity::UniqueCookie | SchemaIdentity::UniqueCookieChecked)
    }

    /// Whether ids are handed out by lineage, the only modes in which the
    /// state of a virtual table is told apart too.
    fn is_by_lineage(self) -> bool {
        matches!(self, SchemaIdentity::Lineage | SchemaIdentity::LineageReload)
    }
}

/// Hash for [`SchemaIdentity::ContentHash`]: FNV-1a over the schema table
/// and the file-format settings a connection caches.
fn schema_hash(conn: &Connection) -> rusqlite::Result<SchemaId> {
    fn mix(hash: &mut u64, bytes: &[u8]) {
        for byte in bytes.iter().chain(&[0xFF]) {
            *hash = (*hash ^ u64::from(*byte)).wrapping_mul(0x0000_0100_0000_01B3);
        }
    }
    let mut hash = 0xCBF2_9CE4_8422_2325_u64;
    for pragma in ["page_size", "auto_vacuum", "encoding"] {
        let value: rusqlite::types::Value =
            conn.query_row(&format!("PRAGMA {pragma}"), [], |row| row.get(0))?;
        mix(&mut hash, format!("{value:?}").as_bytes());
    }
    let mut stmt = conn.prepare(
        "SELECT type, name, tbl_name, rootpage, coalesce(sql, '') FROM sqlite_schema ORDER BY rowid",
    )?;
    let mut rows = stmt.query([])?;
    while let Some(row) = rows.next()? {
        for column in [0, 1, 2, 4] {
            mix(&mut hash, row.get_ref(column)?.as_bytes()?);
        }
        mix(&mut hash, &row.get::<_, i64>(3)?.to_be_bytes());
    }
    Ok(SchemaId::of_hash(hash))
}

/// One mechanism taken away, to show that a test fails without it. Every
/// variant but `None` makes the library incorrect. Not part of the API: it
/// is selected through `Options::fault`, a field that exists only when the
/// crate is built with the cargo feature `internal-test-variants`, and
/// `tests/faults.rs` says which test has to catch each one.
#[doc(hidden)]
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum Fault {
    /// Nothing is taken away (default).
    None,
    /// A connection returns to the pool without the check that it is clean.
    DirtyConnection,
    /// A reused connection keeps the last rowid of its previous use.
    StaleRowid,
    /// An idle connection stays bound to the snapshot it served, and keeps
    /// its pages alive.
    BoundWhileIdle,
    /// `compare_and_promote` moves the head whatever `expected` is.
    IgnoreExpected,
    /// `apply` gives a snapshot whose schema changed the schema id of its
    /// parent.
    ApplyKeepsSchemaId,
    /// `Fork::snapshot` gives a snapshot whose schema changed the schema id
    /// of the fork's parent.
    ForkKeepsSchemaId,
    /// `Fork::snapshot` freezes a fork that has a write transaction open.
    FreezeInTransaction,
    /// `apply` and `read` open a connection every time and never take one
    /// from the pool. The answers stay right; only the cost changes.
    OpenEveryTime,
    /// The purge of a reused connection's cache is answered as a SQLite
    /// that does not know `SQLITE_FCNTL_RESET_CACHE` answers it. Nothing is
    /// taken away here: the library has to refuse the connection, so every
    /// reuse fails with an error and no stale page is served.
    PurgeRefused,
    /// A transaction that was handed out and then abandoned is not rolled
    /// back before its connection is returned. A connection found inside a
    /// transaction is closed, so the answers stay right; only the cost
    /// changes.
    AbandonKeepsTransaction,
    /// A pooled connection of a database with a policy gets no authorizer,
    /// so its SQL may do anything.
    NoAuthorizer,
}

#[cfg(feature = "internal-test-variants")]
impl Fault {
    /// Every variant, in the order of the declaration. `tests/faults.rs`
    /// fails when one is missing.
    pub const ALL: [Fault; 12] = [
        Fault::None,
        Fault::DirtyConnection,
        Fault::StaleRowid,
        Fault::BoundWhileIdle,
        Fault::IgnoreExpected,
        Fault::ApplyKeepsSchemaId,
        Fault::ForkKeepsSchemaId,
        Fault::FreezeInTransaction,
        Fault::OpenEveryTime,
        Fault::PurgeRefused,
        Fault::AbandonKeepsTransaction,
        Fault::NoAuthorizer,
    ];
}

/// What a pooled call says when the connection opened for it cannot carry
/// the policy of its database.
const HOOK_LEFT_STATE: &str = "`Options::on_connect` left an attached database or a temporary \
    table, view or trigger on the connection, and a policy answers for `main` alone; a pooled \
    connection under a policy can have neither";

/// What a pooled call says when the connection opened for it does not keep
/// what is temporary where the quota of its database counts it.
const HOOK_MOVED_TEMP: &str = "`Options::on_connect` changed `temp_store`, and with \
    `Options::quota_pages` a pooled connection keeps what is temporary in files, where it is \
    counted";

const ROLLED_BACK: &str =
    "the transaction was rolled back during the call, so nothing of the call is kept";

/// Experiment switches. Not part of the API. Some of them make the library
/// incorrect on purpose, so they can be selected only when the crate is
/// built with the cargo feature `internal-test-variants`, which the test
/// matrix and the benchmarks turn on. Without the feature the library always
/// uses the defaults and reads no environment variable.
///
/// With the feature, `FORKLITE_CACHE_RESET` (`fcntl`, `counter`, `none`) and
/// `FORKLITE_SCHEMA_IDENTITY` (`lineage`, `cookie`, `reload`, `unique`,
/// `unique-checked`, `hash`, `lineage-reload`) change the defaults for a
/// whole process, and `FORKLITE_ANY_SQLITE=1` makes the default of
/// `Options::linked_sqlite` a tested version, which takes the check of the
/// SQLite version out of the way.
#[doc(hidden)]
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub struct Experiment {
    pub cache_reset: CacheReset,
    pub schema_identity: SchemaIdentity,
}

impl Default for Experiment {
    #[cfg(not(feature = "internal-test-variants"))]
    fn default() -> Self {
        Experiment { cache_reset: DEFAULT_CACHE_RESET, schema_identity: SchemaIdentity::Lineage }
    }

    #[cfg(feature = "internal-test-variants")]
    fn default() -> Self {
        let var = environment;
        Experiment {
            cache_reset: match var("FORKLITE_CACHE_RESET").as_str() {
                "counter" => CacheReset::Counter,
                "none" => CacheReset::None,
                _ => DEFAULT_CACHE_RESET,
            },
            schema_identity: match var("FORKLITE_SCHEMA_IDENTITY").as_str() {
                "cookie" => SchemaIdentity::CookieOnly,
                "reload" => SchemaIdentity::AlwaysReload,
                "unique" => SchemaIdentity::UniqueCookie,
                "unique-checked" => SchemaIdentity::UniqueCookieChecked,
                "hash" => SchemaIdentity::ContentHash,
                "lineage-reload" => SchemaIdentity::LineageReload,
                _ => SchemaIdentity::Lineage,
            },
        }
    }
}

/// The value of an environment variable, empty when it is not set.
#[cfg(feature = "internal-test-variants")]
#[expect(
    clippy::disallowed_methods,
    reason = "the one place that reads the environment, compiled only with `internal-test-variants`"
)]
fn environment(name: &str) -> String {
    std::env::var(name).unwrap_or_default()
}

/// The SQLite versions connection reuse was tested with, as
/// `sqlite3_libversion_number` writes them: every patch release of 3.55.
///
/// Part of what reuse relies on is how SQLite behaves and not what it
/// documents (docs/correctness.md, assumptions A1 to A3), so a version the
/// tests did not run on is refused.
const TESTED_SQLITE: std::ops::RangeInclusive<i32> = 3_055_000..=3_055_999;

/// `3055001` as `3.55.1`.
fn sqlite_version_text(number: i32) -> String {
    format!("{}.{}.{}", number / 1_000_000, number / 1_000 % 1_000, number % 1_000)
}

/// `Ok` when `linked` is a version the tests ran on.
fn check_sqlite_version(linked: i32) -> Result<(), Error> {
    if TESTED_SQLITE.contains(&linked) { Ok(()) } else { Err(Error::UnsupportedSqlite { linked }) }
}

fn schema_cookie(table: &PageTable) -> u32 {
    let mut raw = [0u8; 4];
    // A short read leaves zeros, which is the cookie of an empty database.
    table.read_at(SCHEMA_COOKIE_OFFSET, &mut raw);
    u32::from_be_bytes(raw)
}

/// The schema cookie and the file change counter, in one read of the header.
fn cookie_and_counter(table: &PageTable) -> (u32, u32) {
    // From the first byte of the counter to the last of the cookie.
    const _: () = assert!(CHANGE_COUNTER_OFFSET + 20 == SCHEMA_COOKIE_OFFSET + 4);
    // Zeros again when there is no header yet.
    let mut raw = [0u8; 20];
    table.read_at(CHANGE_COUNTER_OFFSET, &mut raw);
    let [a, b, c, d, .., e, f, g, h] = raw;
    (u32::from_be_bytes([e, f, g, h]), u32::from_be_bytes([a, b, c, d]))
}

/// Whether the schema of `main` has a virtual table, of any module, or may
/// have one.
///
/// A wrong yes costs a connection. A wrong no can cost an index its content,
/// so the answer is no only when every row is seen to be something else, and
/// whatever is odd is a yes: a row that says two things, one with no
/// statement that is not an index of SQLite's own, an error.
///
/// The caller's `on_connect` came before, and its functions, limits, progress
/// handler and authorizer hold for this statement too. It calls no function,
/// which the hook could have replaced. An authorizer that answers
/// `SQLITE_IGNORE` hides the rows or the columns and is no error, so a schema
/// that shows no statement at all is a yes. That of an empty database is one.
fn has_virtual_table(conn: &Connection) -> bool {
    !matches!(is_seen_plain(conn), Ok(true))
}

/// Whether the schema of `main` shows a statement, and every row of it is
/// plainly a table that is not virtual, an index, a view or a trigger.
fn is_seen_plain(conn: &Connection) -> rusqlite::Result<bool> {
    let mut stmt = conn.prepare("SELECT type, sql FROM main.sqlite_schema")?;
    let mut rows = stmt.query([])?;
    let mut shown = false;
    while let Some(row) = rows.next()? {
        match (row.get_ref(0)?, row.get_ref(1)?) {
            // The index of a `UNIQUE` or a `PRIMARY KEY`.
            (ValueRef::Text(b"index"), ValueRef::Null) => {}
            (ValueRef::Text(kind), ValueRef::Text(sql)) if is_plain(kind, sql) => shown = true,
            _ => return Ok(false),
        }
    }
    Ok(shown)
}

/// Whether `sql` starts as SQLite writes the statement of a `kind` that is
/// not a virtual table. SQLite opens what the statement says: an image that
/// was imported can have a virtual table with a root page, and `TABLE` for
/// its type.
fn is_plain(kind: &[u8], sql: &[u8]) -> bool {
    let starts: &[&[u8]] = match kind {
        b"table" => &[b"CREATE TABLE "],
        b"index" => &[b"CREATE INDEX ", b"CREATE UNIQUE INDEX "],
        b"view" => &[b"CREATE VIEW "],
        b"trigger" => &[b"CREATE TRIGGER "],
        _ => &[],
    };
    starts.iter().any(|start| sql.starts_with(start))
}

/// Runs once on every connection a database opens, after the pragmas this
/// crate sets itself.
pub type ConnectHook = Arc<dyn Fn(&Connection) -> rusqlite::Result<()> + Send + Sync>;

/// Settings applied to every connection a database opens.
///
/// Start from the default and name the fields to change. Any release may add
/// a field, and that is not counted as a breaking change: a literal that ends
/// in `..Options::default()` goes on compiling, and one that names every field
/// does not.
///
/// ```
/// use forklite::{Db, Options};
///
/// let db = Db::new(Options { pool_size: 4, ..Options::default() })?;
/// # drop(db);
/// # Ok::<(), forklite::Error>(())
/// ```
#[derive(Clone)]
pub struct Options {
    /// SQLite page cache size, in pages, for each connection.
    pub cache_pages: u32,
    /// Keep SQLite's per-connection lookaside allocator. Turning it off
    /// saves memory per open connection at some cost in speed.
    pub lookaside: bool,
    /// How many idle connections [`Snapshot::apply`] and [`Snapshot::read`]
    /// keep for reuse. Reuse skips reparsing the schema, which is most of
    /// the cost of a fork. Zero opens a new connection every time.
    pub pool_size: usize,
    /// Connection setup of your own: `PRAGMA recursive_triggers=ON`,
    /// registered functions, and so on. This is the place for it, because
    /// closures passed to [`Snapshot::apply`] and [`Snapshot::read`] run on
    /// reused connections and must not change connection settings. The bundled
    /// SQLite enforces foreign keys unless `PRAGMA foreign_keys=OFF` is run
    /// here.
    ///
    /// A virtual table module registered here may keep what it likes in the
    /// tables made with it. One that is used by its name alone, without
    /// `CREATE VIRTUAL TABLE`, is not in the schema and the library does not
    /// see it: it must keep nothing of the database between statements.
    ///
    /// Set up the connection here and leave the database as it is. What the
    /// hook writes goes to the private copy of the one call, or the fork, that
    /// the connection is opened for. That call sees it, and an `apply` keeps
    /// it; a call on a reused connection has none of it, so what a snapshot
    /// seems to hold would depend on the pool. A hook that changes the schema,
    /// or writes at all where the schema has a virtual table, also costs every
    /// [`Snapshot::read`] a new connection: the one it had no longer fits the
    /// snapshot.
    pub on_connect: Option<ConnectHook>,
    /// What the SQL run by [`Snapshot::apply`], [`Snapshot::read`] and
    /// [`Snapshot::begin`] may do; see [`Policy`]. The default asks
    /// nothing. `on_connect` runs before the policy is in force, and a
    /// [`Fork`] carries none.
    ///
    /// A policy answers for the database alone. Under one that asks,
    /// `on_connect` must leave no database attached and no temporary
    /// table, view or trigger: the SQL of every call would read them. A
    /// pooled call on a connection that has either fails with SQLite's
    /// `SQLITE_MISUSE`.
    ///
    /// What the policy keeps from a schema is replaced on the connection:
    /// the module `dbstat` before `on_connect`, which cannot open such a
    /// table either, and eight functions of SQLite's after it. A
    /// `PRAGMA integrity_check` in the hook opens every virtual table, so it
    /// fails on a database that has one of `dbstat`. A function the hook
    /// registered under one of those names, with as many arguments, is
    /// replaced too; any other stays. An authorizer the hook set is replaced
    /// by that of the policy, for a connection has one.
    ///
    /// ```
    /// use forklite::rusqlite::ErrorCode;
    /// use forklite::{Db, Error, Options, Policy};
    ///
    /// let db = Db::new(Options { policy: Policy::Dml, ..Options::default() })?;
    /// // The schema is the program's own, and a fork carries no policy.
    /// let fork = db.fork()?;
    /// fork.conn().execute_batch("CREATE TABLE t(v); INSERT INTO t VALUES (1);")?;
    /// let base = fork.into_snapshot()?;
    ///
    /// base.apply(|tx| tx.execute_batch("UPDATE t SET v = 2"))?;
    /// let Err(Error::Sqlite(refused)) = base.apply(|tx| tx.execute_batch("DROP TABLE t")) else {
    ///     panic!("the policy lets no table be dropped");
    /// };
    /// assert_eq!(refused.sqlite_error_code(), Some(ErrorCode::AuthorizationForStatementDenied));
    /// # Ok::<(), Error>(())
    /// ```
    pub policy: Policy,
    /// How long one [`Snapshot::apply`] or [`Snapshot::read`] has for its
    /// SQL, and one transaction from [`Snapshot::begin`], on the clock and
    /// from the moment the connection is handed to it. It stops a
    /// statement that runs long. It does not bound the call.
    ///
    /// SQLite asks the clock as a statement runs, once every thousand
    /// instructions of its virtual machine, counted for each prepared
    /// statement over all of its runs. Once the time is up a statement that
    /// is asked fails with SQLite's `SQLITE_INTERRUPT`, an error of the
    /// call's SQL like any other. So:
    ///
    /// - A statement that is running when the time is up is stopped when it
    ///   is next asked. A thousand instructions mostly take microseconds, but
    ///   one of them can take seconds and is not interrupted: a function
    ///   called on a long value, such as `replace` or `instr`, or the step of
    ///   a sort that puts its rows in order. A statement that ends before it
    ///   is asked gives its answer, however late that is.
    /// - A statement the call runs afterwards is stopped when it is first
    ///   asked, and not before. One short enough to end by then completes.
    ///   One that is kept prepared and run again and again fails on the run
    ///   in which it is asked. A call made of short statements alone is not
    ///   stopped, a long script of them included.
    /// - The clock does not stop while the caller's own code runs between
    ///   two statements, so that time counts. The code itself is never
    ///   stopped, only the SQL it runs once the time is up.
    /// - The statements the library runs for itself are not asked: a commit
    ///   or a rollback is never what is stopped.
    ///
    /// A [`Snapshot::diff`] has as long too, and there it is the time of the
    /// whole call: see there.
    ///
    /// With a deadline, a progress handler that `on_connect` set is replaced:
    /// a connection has one.
    ///
    /// `None`, the default, is no deadline. A [`Fork`] has none. The time
    /// is counted in nanoseconds in 64 bits, so a deadline of 2^64
    /// nanoseconds or more, some 584 years, is no deadline either.
    ///
    /// The error is [`Error::Sqlite`], and no variant of its own: an interrupt
    /// of the program's, through a handle of the connection, has the same code,
    /// and the closure meets SQLite's error first.
    ///
    /// ```
    /// use std::time::Duration;
    ///
    /// use forklite::rusqlite::ErrorCode;
    /// use forklite::{Db, Error, Options};
    ///
    /// let deadline = Some(Duration::from_millis(20));
    /// let db = Db::new(Options { deadline, ..Options::default() })?;
    /// let endless = "WITH c(x) AS (SELECT 1 UNION ALL SELECT x + 1 FROM c) SELECT max(x) FROM c";
    /// let Err(Error::Sqlite(stopped)) = db.head().read(|conn| conn.execute_batch(endless)) else {
    ///     panic!("the statement has no end of its own");
    /// };
    /// assert_eq!(stopped.sqlite_error_code(), Some(ErrorCode::OperationInterrupted));
    /// # Ok::<(), Error>(())
    /// ```
    pub deadline: Option<Duration>,
    /// How many 4 KiB pages the files of one [`Snapshot::apply`], one
    /// [`Snapshot::read`] or one transaction from [`Snapshot::begin`] may
    /// hold at one time beyond the pages of the snapshot. `None`, the
    /// default, is no limit, and nothing below applies. A [`Fork`] has
    /// none.
    ///
    /// The files are the private copy the call writes and the temporary
    /// files SQLite opens for it. A page is counted when it is copied from
    /// the snapshot to be written, or added to a file: once, however often
    /// it is written afterwards, and until its file is cut or closed. A
    /// write that needs a page more than the limit fails with SQLite's
    /// `SQLITE_FULL`, an error of the call's SQL like any other. SQLite
    /// undoes the statement, or the transaction when it cannot undo less,
    /// and a call that ends in an error keeps nothing. A transaction from
    /// `begin` has one count, from its start to its commit or rollback, and
    /// a commit that needs more than is left fails and keeps nothing.
    ///
    /// With a limit, and only then:
    ///
    /// - A connection keeps its temporary tables, and the sorts and
    ///   intermediate results that do not fit in SQLite's memory, in files
    ///   of the library, where they are counted (`PRAGMA temp_store=FILE`).
    ///   Without a limit they are in memory SQLite allocates.
    /// - `SAVEPOINT` is refused with SQLite's `SQLITE_AUTH`, under every
    ///   [`Policy`]. Each open savepoint keeps in SQLite's memory the pages
    ///   changed since it, and nothing bounds how many are nested. What
    ///   refuses it is an authorizer, which takes the place of one that
    ///   `on_connect` set.
    /// - [`Options::on_connect`] runs within the count of the call a
    ///   connection is opened for: a hook that allocates more than the
    ///   limit fails that call with `SQLITE_FULL`. A hook that changes
    ///   `temp_store` fails it with `SQLITE_MISUSE`.
    ///
    /// This bounds the pages the library keeps for a call. It does not
    /// bound the memory of the process. SQLite's own memory is not counted:
    /// the page cache of the connection (`cache_pages`), a sort that fits
    /// in the sorter's memory, and the journals, which hold the first
    /// contents of the pages a transaction changes. Neither are the nodes
    /// of the tree above the pages, one for every 32 pages and a path to
    /// each. A file whose pages are smaller than 4 KiB can pass the limit
    /// by one page when it is cut. Under [`Policy::Trusted`] the SQL of a
    /// call can set `temp_store` back, and what is temporary then leaves
    /// the count for the rest of that call; its connection is closed and
    /// serves no other.
    ///
    /// For SQL the program did not write, 16,384 pages (64 MiB) are a place to
    /// start. The error is [`Error::Sqlite`] with SQLite's code, which a
    /// database of the maximum size gives too.
    ///
    /// ```
    /// use forklite::rusqlite::ErrorCode;
    /// use forklite::{Db, Error, Options};
    ///
    /// let db = Db::new(Options { quota_pages: Some(16), ..Options::default() })?;
    /// let (_, base) = db.head().apply(|tx| tx.execute_batch("CREATE TABLE t(v)"))?;
    /// let much = "INSERT INTO t VALUES (zeroblob(1000000))";
    /// let Err(Error::Sqlite(refused)) = base.apply(|tx| tx.execute_batch(much)) else {
    ///     panic!("sixteen pages hold 64 KiB");
    /// };
    /// assert_eq!(refused.sqlite_error_code(), Some(ErrorCode::DiskFull));
    /// assert_eq!(db.stats().quota_refused, 1);
    /// assert!(db.stats().quota_peak_pages <= 16);
    /// # Ok::<(), Error>(())
    /// ```
    pub quota_pages: Option<u64>,
    /// Experiment switches; leave at the default. Present only with the
    /// cargo feature `internal-test-variants`.
    #[cfg(feature = "internal-test-variants")]
    #[doc(hidden)]
    pub experiment: Experiment,
    /// A mechanism to take away; leave at the default. Present only with
    /// the cargo feature `internal-test-variants`.
    #[cfg(feature = "internal-test-variants")]
    #[doc(hidden)]
    pub fault: Fault,
    /// The SQLite version to check in place of the one linked into the
    /// process, as `sqlite3_libversion_number` writes it; `None` checks the
    /// linked one. For testing the check, and for running the tests on a
    /// SQLite that is not accepted yet. Present only with the cargo feature
    /// `internal-test-variants`.
    #[cfg(feature = "internal-test-variants")]
    #[doc(hidden)]
    pub linked_sqlite: Option<i32>,
}

impl Options {
    /// The experiment switches in force: the defaults, unless the crate was
    /// built with the `internal-test-variants` feature.
    fn experiment(&self) -> Experiment {
        #[cfg(feature = "internal-test-variants")]
        {
            self.experiment
        }
        #[cfg(not(feature = "internal-test-variants"))]
        {
            Experiment::default()
        }
    }

    /// The fault selected: none, unless the crate was built with the
    /// `internal-test-variants` feature.
    fn fault(&self) -> Fault {
        #[cfg(feature = "internal-test-variants")]
        {
            self.fault
        }
        #[cfg(not(feature = "internal-test-variants"))]
        {
            Fault::None
        }
    }

    fn has(&self, fault: Fault) -> bool {
        self.fault() == fault
    }

    /// The version the check of the SQLite version is made on: the linked
    /// one, unless the crate was built with the `internal-test-variants`
    /// feature and the options name another.
    fn sqlite_version(&self) -> i32 {
        #[cfg(feature = "internal-test-variants")]
        {
            self.linked_sqlite.unwrap_or_else(rusqlite::version_number)
        }
        #[cfg(not(feature = "internal-test-variants"))]
        {
            rusqlite::version_number()
        }
    }
}

impl Default for Options {
    fn default() -> Self {
        Options {
            cache_pages: 256,
            lookaside: true,
            pool_size: 16,
            on_connect: None,
            policy: Policy::Trusted,
            deadline: None,
            quota_pages: None,
            #[cfg(feature = "internal-test-variants")]
            experiment: Experiment::default(),
            #[cfg(feature = "internal-test-variants")]
            fault: Fault::None,
            #[cfg(feature = "internal-test-variants")]
            linked_sqlite: match environment("FORKLITE_ANY_SQLITE").as_str() {
                "" | "0" => None,
                _ => Some(*TESTED_SQLITE.start()),
            },
        }
    }
}

impl fmt::Debug for Options {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        f.debug_struct("Options")
            .field("cache_pages", &self.cache_pages)
            .field("lookaside", &self.lookaside)
            .field("pool_size", &self.pool_size)
            .field("on_connect", &self.on_connect.as_ref().map(|_| "set"))
            .field("policy", &self.policy)
            .field("deadline", &self.deadline)
            .field("quota_pages", &self.quota_pages)
            .field("experiment", &self.experiment())
            .field("fault", &self.fault())
            .field("sqlite_version", &self.sqlite_version())
            .finish()
    }
}

/// Identifies an open [`Fork`] within the process.
#[derive(Clone, Copy, PartialEq, Eq, Hash, Debug)]
pub struct ForkId(u64);

/// Process-wide memory numbers, plus this database's promotion count and
/// what its connection pool has done.
///
/// More fields may be added in a minor version, so this type cannot be
/// built or matched field by field outside the crate.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
#[non_exhaustive]
pub struct Stats {
    /// 4 KiB pages allocated in this process, across every database.
    pub live_pages: usize,
    /// Nodes that page trees have in this process, across every database.
    pub live_nodes: usize,
    /// Forks open in this process, across every database.
    pub live_forks: usize,
    /// Times the head of this database was moved.
    pub promotions: u64,
    /// Idle connections waiting in this database's pool.
    pub pooled_connections: usize,
    /// Times a pooled call on this database ([`Snapshot::apply`],
    /// [`Snapshot::read`]) had to open a new connection.
    pub pool_opened: u64,
    /// Times a pooled call on this database was served by an idle
    /// connection. Next to `pool_opened` this shows whether the pool helps.
    pub pool_reused: u64,
    /// Times a connection of this database was closed because it was unfit
    /// for reuse: a call left it with temporary objects, an attached
    /// database, an open transaction or a held lock, a `read` changed the
    /// schema, or wrote at all to a database with a virtual table, or SQLite
    /// did not purge its cache. A connection closed because the pool was
    /// full, or has no room at all, is not counted.
    pub pool_discarded: u64,
    /// The most pages the files of one pooled call on this database held at
    /// one time beyond its snapshot, over every call so far. Counted only
    /// with a page quota ([`Options::quota_pages`]), which it never passes
    /// but as that option says.
    pub quota_peak_pages: u64,
    /// Pages the pooled calls on this database wrote to their files, a page
    /// counted each time it was written, by a rollback too. A write that
    /// was refused counts the pages it wrote before the one there was no
    /// room for, and no other. Counted only with a page quota. It says how
    /// much a workload writes; the quota does not look at it.
    pub quota_written_pages: u64,
    /// Pooled calls on this database in which a write was refused because
    /// it needed a page more than the quota.
    pub quota_refused: u64,
}

/// Memory a fork owns exclusively, which dropping it would free.
///
/// More fields may be added in a minor version, so this type cannot be
/// built or matched field by field outside the crate.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
#[non_exhaustive]
pub struct ForkStats {
    /// Pages no snapshot or other fork shares.
    pub unique_pages: usize,
    /// Page tree nodes no snapshot or other fork shares.
    pub unique_nodes: usize,
    /// Size of the fork's database, in 4 KiB pages, shared or not.
    pub total_pages: u64,
}

/// What can go wrong in this crate.
///
/// More variants may be added in a minor version, so a `match` on this type
/// needs a wildcard arm.
#[derive(Debug)]
#[non_exhaustive]
pub enum Error {
    /// SQLite or `rusqlite` reported an error.
    Sqlite(rusqlite::Error),
    /// The fork has a write transaction in progress.
    TransactionOpen,
    /// The bytes are not a database this crate can load: those of an image
    /// that is imported, or those a [`Fork`] or a call holds when a snapshot
    /// is to be made of them. The text says what is wrong, and what to do.
    InvalidImage(&'static str),
    /// The database would exceed the maximum size of 512 GiB.
    TooLarge,
    /// Reading or writing a database file failed.
    Io(std::io::Error),
    /// The SQLite linked into the process is not a version this release was
    /// tested with, so no database is created.
    ///
    /// Connection reuse relies in part on behaviour SQLite does not
    /// document, which the tests establish version by version. The SQLite
    /// that `rusqlite` bundles at the version this crate asks for is always
    /// accepted. A system SQLite linked in its place, or a later
    /// `libsqlite3-sys`, may not be.
    UnsupportedSqlite {
        /// The version found, as `sqlite3_libversion_number` writes it:
        /// `3055000` is 3.55.0.
        linked: i32,
    },
    /// The connection of the fork no longer reads and writes the fork: its
    /// `main` database was replaced, which `sqlite3_deserialize` does. What
    /// the connection holds now is not in the fork, so there is nothing of
    /// it to freeze.
    ///
    /// To load an image, use [`Db::import_bytes`]. To copy a database into
    /// a fork, use SQLite's backup API with the fork's connection as the
    /// destination: it writes through the fork. The source must not be in
    /// WAL mode, which the copy would be in as well.
    MainReplaced,
}

impl fmt::Display for Error {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        match self {
            Error::Sqlite(e) => write!(f, "sqlite: {e}"),
            Error::TransactionOpen => {
                write!(f, "the fork has an open write transaction; commit or roll back first")
            }
            Error::InvalidImage(why) => write!(f, "invalid database image: {why}"),
            Error::TooLarge => write!(f, "database exceeds the maximum size of 512 GiB"),
            Error::Io(e) => write!(f, "io: {e}"),
            Error::MainReplaced => write!(
                f,
                "the main database of the fork's connection was replaced \
                 (sqlite3_deserialize), so the connection no longer reads the fork; load an \
                 image with Db::import_bytes, or copy into the fork with the backup API"
            ),
            Error::UnsupportedSqlite { linked } => write!(
                f,
                "SQLite {} is linked into the process; this version of forklite was tested \
                 with SQLite {} to {} and creates no database on any other",
                sqlite_version_text(*linked),
                sqlite_version_text(*TESTED_SQLITE.start()),
                sqlite_version_text(*TESTED_SQLITE.end()),
            ),
        }
    }
}

impl std::error::Error for Error {
    fn source(&self) -> Option<&(dyn std::error::Error + 'static)> {
        match self {
            Error::Sqlite(e) => Some(e),
            Error::Io(e) => Some(e),
            _ => None,
        }
    }
}

impl From<rusqlite::Error> for Error {
    fn from(e: rusqlite::Error) -> Self {
        Error::Sqlite(e)
    }
}

impl From<std::io::Error> for Error {
    fn from(e: std::io::Error) -> Self {
        Error::Io(e)
    }
}

/// Returned by [`Db::compare_and_promote`] when the head is not the expected
/// snapshot: another promotion won, or that snapshot never was the head.
#[derive(Clone)]
pub struct HeadMoved {
    /// The head at the time of the failed call, as [`Db::head`] gives it.
    pub current: Snapshot,
}

impl fmt::Debug for HeadMoved {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        f.debug_struct("HeadMoved").finish_non_exhaustive()
    }
}

impl fmt::Display for HeadMoved {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        write!(f, "the head changed since the expected snapshot was taken")
    }
}

impl std::error::Error for HeadMoved {}

/// The size of a page that bytes 16 and 17 of a database header give, when
/// it is one SQLite takes: a power of two from 512 to 65536. The largest
/// does not fit in the two bytes, and 1 stands for it.
fn page_size_in_header(bytes: [u8; 2]) -> Option<u32> {
    match u16::from_be_bytes(bytes) {
        1 => Some(65_536),
        size if size >= 512 && size.is_power_of_two() => Some(u32::from(size)),
        _ => None,
    }
}

/// The length in bytes the header of a database image gives the database,
/// when it gives one that SQLite itself goes by.
///
/// Bytes 28 to 31 count the pages. SQLite takes that count only when it is
/// not zero and the change counter (bytes 24 to 27) equals the
/// version-valid-for number (bytes 92 to 95); a file last written by a
/// SQLite older than 3.7.0 does not pass, and SQLite then goes by the length
/// of the file.
fn length_in_header(image: &[u8]) -> Option<u64> {
    let word = |at: usize| Some(u32::from_be_bytes(*image.get(at..)?.first_chunk()?));
    let pages = word(28)?;
    if pages == 0 || word(24)? != word(92)? {
        return None;
    }
    let page = page_size_in_header(*image.get(16..)?.first_chunk()?)?;
    u64::from(page).checked_mul(u64::from(pages))
}

/// Whether the header of a database puts it in WAL mode. SQLite then reads it
/// with a log and shared memory beside it, and a file of the library's VFS
/// has neither.
fn is_wal(header: &[u8]) -> bool {
    header[18] == WAL_FORMAT || header[19] == WAL_FORMAT
}

/// What [`frozen`] says of a file that has bytes and no header.
const NO_HEADER: &str = "SQLite left no header in this database, so nothing could open a snapshot \
     of it. A rollback with `PRAGMA journal_mode=OFF` does that. What was written is lost; roll \
     back only where there is a journal";

/// What [`frozen`] says of a file whose header says WAL mode.
const LEFT_IN_WAL: &str = "this database was put in WAL mode, in which nothing could open a \
     snapshot of it. If a pragma did that, `PRAGMA journal_mode=MEMORY` on the same connection \
     takes it back: on that of a fork now, on that of a call or a transaction only before it \
     ends. If the backup API copied it from a database in WAL mode, run `PRAGMA \
     journal_mode=DELETE` on that one and copy it into a new fork";

/// What [`frozen`] says of a file whose header counts more than it has.
const CUT_SHORT: &str = "the header of this database counts more pages than it has, so nothing \
     could open a snapshot of it. If a commit was refused part way with `PRAGMA \
     journal_mode=OFF`, by a page quota for one, what was written is lost: keep the journal where \
     a write can be refused. If the count was wrong in the image already, and `ROLLBACK TO` took \
     back the first write of a transaction that a `SAVEPOINT` began, `VACUUM` on the same \
     connection puts it right: on that of a fork now, on that of a call or a transaction only \
     before it ends. A transaction that `BEGIN` began does not do that";

/// An image that ends inside its last page, and the file a connection gets
/// for it. See [`to_open`].
struct PartImage {
    /// The bytes that were imported.
    image: PageTable,
    /// The same with the last page whole. Kept so that the file is known
    /// again while nothing was written to it: what is held here is shared, so
    /// a write to the file gives it another root.
    opened: PageTable,
}

/// The file a connection is to have for `table`, and more of it where that is
/// not `table` itself.
///
/// It is another for an image that ends inside a page. Either its header has
/// no length that SQLite goes by, and SQLite takes the page as one it has; or
/// there are bytes after the last page, and SQLite takes their place when the
/// database grows. A transaction that writes then counts the page in the
/// header, but SQLite does not always write it, and makes a file longer only
/// where a whole page is missing. So the connection gets the file with that
/// page whole, and zeros in the rest of it.
///
/// That also keeps two things apart in [`frozen`]. A file that is shorter than
/// its header says when a connection is done with it was never so from the
/// start: something was not written, or SQLite now goes by a count that was
/// wrong before and that it did not go by.
fn to_open(table: PageTable) -> (PageTable, Option<Box<PartImage>>) {
    match with_last_page_whole(&table) {
        Some(opened) => (opened.clone(), Some(Box::new(PartImage { image: table, opened }))),
        None => (table, None),
    }
}

/// `table` with its last page whole, if it ends inside one.
fn with_last_page_whole(table: &PageTable) -> Option<PageTable> {
    let mut field = [0; 2];
    table.read_at(16, &mut field);
    let page = u64::from(page_size_in_header(field)?);
    let size = table.size().checked_next_multiple_of(page)?;
    if size == table.size() {
        return None;
    }
    let mut whole = table.clone();
    // The granules that are missing, fifteen at most, are written and not left
    // as a hole. A rollback writes back every page it has the contents of, and
    // under a page quota that needs no room where the bytes are there already,
    // but in a hole it does. The largest table ends where a page does, so
    // there is room for them.
    let in_part = table.size().checked_next_multiple_of(u64::try_from(PAGE_SIZE).ok()?)?;
    let missing = usize::try_from(size.saturating_sub(in_part)).ok()?;
    whole.write_at(in_part, &vec![0; missing]).ok()?;
    whole.truncate(size).ok()?;
    Some(whole)
}

/// What `file` holds, to make a snapshot of. Every version that SQLite wrote
/// comes through here before anyone is given it.
///
/// `part` is the second of what [`to_open`] gave for this file. If nothing was
/// written since, the answer is the bytes that were imported.
///
/// Fails when the header shows that SQLite could not open the snapshot. It
/// is looked at as [`check_image`] looks at that of an image. A header that
/// is sound is no promise about the pages after it: without a journal, a
/// rollback or a commit that is refused can leave any of them as they were
/// before the transaction, as it wrote them, or in part.
fn frozen(file: &ForkFile, part: Option<&PartImage>) -> Result<PageTable, Error> {
    let table = file.table.lock().clone();
    sound(table, part)
}

/// What [`frozen`] does with what the file held.
fn sound(table: PageTable, part: Option<&PartImage>) -> Result<PageTable, Error> {
    // Nothing was written yet, so there is no header to look at.
    if table.size() == 0 {
        return Ok(table);
    }
    let mut header = [0; 100];
    table.read_at(0, &mut header);
    if !header.starts_with(SQLITE_MAGIC) {
        return Err(Error::InvalidImage(NO_HEADER));
    }
    if is_wal(&header) {
        return Err(Error::InvalidImage(LEFT_IN_WAL));
    }
    if length_in_header(&header).is_some_and(|said| said > table.size()) {
        return Err(Error::InvalidImage(CUT_SHORT));
    }
    if let Some(part) = part
        && part.opened.ptr_eq(&table)
    {
        return Ok(part.image.clone());
    }
    Ok(table)
}

/// Refuses what no import takes, as [`Db::import_bytes`] describes it. No
/// bytes at all are an empty database.
fn check_image(image: &[u8]) -> Result<(), Error> {
    if image.is_empty() {
        return Ok(());
    }
    if image.len() < 100 || &image[..16] != SQLITE_MAGIC {
        return Err(Error::InvalidImage("not a SQLite database file"));
    }
    if is_wal(image) {
        return Err(Error::InvalidImage(
            "database is in WAL mode; run `PRAGMA journal_mode=DELETE` on it first",
        ));
    }
    // SQLite reads the bytes a short file does not have as zeros,
    // and with a few of them missing it returns rows with no error.
    let held = u64::try_from(image.len()).unwrap_or(u64::MAX);
    if length_in_header(image).is_some_and(|said| held < said) {
        return Err(Error::InvalidImage(
            "the image is shorter than its header says: it was cut short, or is still \
             being written",
        ));
    }
    Ok(())
}

/// The least [`table_from`] gives back at a time. With parts of a quarter of
/// this an import of 2 MB took an eighth longer.
const PART: usize = 256 * PAGE_SIZE;

/// The table [`PageTable::from_bytes`] makes of `image`, without the whole
/// of both in memory at any time where the allocator can shrink a block in
/// place. Where it cannot, no more is held than the whole of both.
///
/// It is built from the end of the image to its start, because the end is
/// what a `Vec` can give back. `shrink` is [`Vec::shrink_to_fit`], but in a
/// test that stands in for an allocator that copies.
fn table_from(
    mut image: Vec<u8>,
    mut shrink: impl FnMut(&mut Vec<u8>),
) -> Result<PageTable, page_table::TableFull> {
    let part = image.len().div_ceil(16).next_multiple_of(PAGE_SIZE).max(PART);
    let block = image.as_ptr();
    let mut table = PageTable::new();
    for start in (0..image.len()).step_by(part).rev() {
        // An offset that no `u64` holds is past the largest table.
        let offset = u64::try_from(start).unwrap_or(u64::MAX);
        table.write_at(offset, &image[start..])?;
        image.truncate(start);
        shrink(&mut image);
        if image.as_ptr() != block {
            // The allocator copied what is left, and as much as the whole of
            // both was held for that. Another copy would save nothing.
            table.write_at(0, &image)?;
            break;
        }
    }
    Ok(table)
}

/// Opens a connection on `table`. With a `slot` the connection is one whose
/// calls have a page quota: it is opened on the VFS of the slot, and its
/// files, the temporary ones included, charge to the budget of the slot.
/// `policy` is the one the connection will carry, which `Snapshot::fork`
/// and the like do not take from `opts`. All it does here is keep a module
/// from the connection before the caller's `on_connect` runs.
///
/// With a `clock` the opening is part of a call that has a deadline as a
/// whole: SQLite asks the clock from the first statement on, those of the
/// caller's `on_connect` included, and goes on asking it on the connection
/// that is returned.
fn open_connection(
    table: PageTable,
    opts: &Options,
    policy: Policy,
    slot: Option<&vfs::Slot>,
    clock: Option<&Clock>,
) -> Result<(Connection, Arc<ForkFile>, u64), Error> {
    let _probe = probe::span(Phase::Open);
    let file = match slot {
        Some(slot) => ForkFile::budgeted(table, slot.budget().clone()),
        None => ForkFile::new(table),
    };
    let (id, name) = vfs::publish(file.clone());
    #[expect(
        clippy::disallowed_methods,
        reason = "this is the one function that opens a connection, and it names the forklite VFS"
    )]
    let opened = Connection::open_with_flags_and_vfs(
        &name,
        OpenFlags::SQLITE_OPEN_READ_WRITE
            | OpenFlags::SQLITE_OPEN_CREATE
            | OpenFlags::SQLITE_OPEN_NO_MUTEX,
        slot.map_or(vfs::name(), vfs::Slot::vfs_name),
    );
    vfs::unpublish(id);
    let mut conn = opened?;
    if !opts.lookaside {
        // Before any statement: SQLite refuses the change once the
        // connection has used lookaside.
        raw::disable_lookaside(&conn);
    }
    if let Some(clock) = clock {
        clock.watch(&mut conn)?;
    }
    // The rollback journal must stay in memory: the VFS has no journal
    // files. Durability settings are meaningless here. What is temporary
    // is in memory too, but under a quota: there it goes to files of the
    // VFS, which count their pages.
    conn.execute_batch(&format!(
        "PRAGMA journal_mode=MEMORY;\
         PRAGMA synchronous=OFF;\
         PRAGMA temp_store={};\
         PRAGMA cache_size={};",
        if slot.is_some() { "FILE" } else { "MEMORY" },
        opts.cache_pages
    ))?;
    policy.refuse_page_tables(&conn)?;
    if let Some(hook) = &opts.on_connect {
        hook(&conn)?;
        // The hook is the caller's, and so is the setting, but for a
        // connection with a quota: what is temporary would leave the count.
        if slot.is_some() && !temp_is_in_files(&conn)? {
            return Err(Error::Sqlite(rusqlite::Error::SqliteFailure(
                ffi::Error::new(ffi::SQLITE_MISUSE),
                Some(HOOK_MOVED_TEMP.to_owned()),
            )));
        }
        if let Some(clock) = clock {
            // With the raw handle the hook can set a progress handler of
            // its own, and a connection has one.
            clock.watch(&mut conn)?;
        }
        // A hook that wrote in the exclusive locking mode and left the mode
        // left its lock. The next read lets it go, and in a call that would
        // pass for a rollback. An authorizer of the hook's may refuse this.
        if !file.is_unlocked() {
            conn.execute_batch("PRAGMA schema_version").ok();
        }
    }
    Ok((conn, file, id))
}

/// Whether `conn` keeps what is temporary in files (`PRAGMA temp_store`
/// says 1), which for a pooled connection are files of the library.
fn temp_is_in_files(conn: &Connection) -> rusqlite::Result<bool> {
    conn.prepare_cached("PRAGMA temp_store")
        .and_then(|mut stmt| stmt.query_row([], |row| row.get::<_, i64>(0)))
        .map(|setting| setting == 1)
}

/// A connection borrowed from the pool for one `apply` or `read`.
struct Lease {
    // Declared first so the connection closes before the file is released.
    conn: Connection,
    file: Arc<ForkFile>,
    /// The snapshot the lease is bound to, where it is an image `file` was
    /// given another length than: see [`to_open`].
    part: Option<Box<PartImage>>,
    /// The schema this connection has parsed, or will parse on first use.
    /// `None` when it matches no snapshot.
    schema_id: Option<SchemaId>,
    /// Schema cookie of the snapshot the lease was bound to.
    cookie: u32,
    /// File change counter of the snapshot the lease was bound to.
    counter: u32,
    /// Whether the schema of this connection has a virtual table, once a
    /// call that changed the file made it matter. The answer holds until the
    /// schema changes.
    virtual_tables: Option<bool>,
    /// Says to the authorizer of `conn`, when it has one, that a statement
    /// is the library's own.
    own: Own,
    /// Says to the progress handler of `conn`, when it has one, when the
    /// call this lease serves runs out of time.
    clock: Clock,
    /// The VFS `conn` was opened on and the budget its files charge to,
    /// when the calls of the database have a page quota. Declared after
    /// `conn` and `file`: it is given to another connection once dropped,
    /// and by then this one is closed and its files hold nothing.
    slot: Option<vfs::Slot>,
}

impl Lease {
    /// The committed contents as a snapshot, with the right schema id.
    /// `base` is the id of the snapshot this lease was checked out for.
    fn freeze(&mut self, base: SchemaId, shared: &Arc<Shared>) -> Result<Snapshot, Error> {
        let _probe = probe::span(Phase::Freeze);
        if self.conn.transaction_state(None::<&str>)? == TransactionState::Write {
            return Err(Error::TransactionOpen);
        }
        let mut table = frozen(&self.file, self.part.as_deref())?;
        // What was committed is then not all the call wrote.
        if self.lost_writes(shared.opts.policy) {
            return Err(Error::Sqlite(rusqlite::Error::SqliteFailure(
                ffi::Error::new(ffi::SQLITE_ABORT_ROLLBACK),
                Some(ROLLED_BACK.to_owned()),
            )));
        }
        let (cookie, counter) = cookie_and_counter(&table);
        let identity = shared.opts.experiment().schema_identity;
        debug_assert_eq!(self.schema_id, Some(base));
        let mut schema_id = base;
        if cookie != self.cookie {
            // The closure changed the schema, and this connection has
            // already reloaded it.
            self.cookie = cookie;
            self.virtual_tables = None;
            match identity {
                SchemaIdentity::Lineage | SchemaIdentity::LineageReload => {
                    if !shared.opts.has(Fault::ApplyKeepsSchemaId) {
                        schema_id = SchemaId::fresh();
                        self.schema_id = Some(schema_id);
                    }
                }
                SchemaIdentity::CookieOnly | SchemaIdentity::AlwaysReload => {}
                SchemaIdentity::ContentHash => {
                    schema_id = self.own.speak(|| schema_hash(&self.conn))?;
                    self.schema_id = Some(schema_id);
                }
                SchemaIdentity::UniqueCookie | SchemaIdentity::UniqueCookieChecked => {
                    let unique = fresh_unique_cookie();
                    table
                        .write_at(SCHEMA_COOKIE_OFFSET, &unique.to_be_bytes())
                        .map_err(|_| Error::TooLarge)?;
                    schema_id = SchemaId::of_cookie(unique);
                    // This connection remembers the cookie SQLite wrote,
                    // which no snapshot carries.
                    self.schema_id = None;
                }
            }
        } else if identity.is_by_lineage() && self.moved_virtual_tables(counter) {
            // What the modules keep in this connection is the child's now.
            schema_id = SchemaId::fresh();
            self.schema_id = Some(schema_id);
        }
        self.counter = counter;
        Ok(Snapshot { table, schema_id, shared: shared.clone() })
    }

    /// Whether the file, whose change counter is `counter` now, is not what
    /// the lease was bound to and the schema has a virtual table. The schema
    /// is asked only when the file changed, and once.
    ///
    /// The counter tells. A reused connection starts unlocked, so the first
    /// transaction of a call that changes the file increments it, whatever
    /// the call does to the locking mode. A new one may have the exclusive
    /// mode from `on_connect`, in which the counter moves once: the first
    /// change is the hook's then or the call's, and either is seen, because
    /// `self.counter` is that of the snapshot. Such a connection keeps its
    /// lock and is not reused.
    fn moved_virtual_tables(&mut self, counter: u32) -> bool {
        if counter == self.counter {
            return false;
        }
        let (own, conn) = (&self.own, &self.conn);
        *self.virtual_tables.get_or_insert_with(|| own.speak(|| has_virtual_table(conn)))
    }

    /// Starts the count of pages of the call this lease is handed to, with
    /// room for `quota` of them.
    fn count_from_here(&self, quota: Option<u64>) {
        if let (Some(slot), Some(quota)) = (&self.slot, quota) {
            slot.budget().begin(quota);
        }
    }

    /// Whether the transaction of the call was rolled back once a statement
    /// that writes had begun in it, by SQLite for a statement that failed or
    /// by a `ROLLBACK`. That a transaction is open does not say that it was
    /// not: a `SAVEPOINT` begins one where there is none.
    ///
    /// Under a quota a caller that no policy holds may go on after a `COMMIT`
    /// that was refused, so there the answer is no. A savepoint is refused
    /// there, and the commit fails unless the caller gave a `BEGIN` of its
    /// own. After one it succeeds without what was rolled back.
    fn lost_writes(&self, policy: Policy) -> bool {
        (self.slot.is_none() || policy.asks()) && self.file.was_rolled_back()
    }

    /// True when nothing from the last use can leak into the next one.
    fn is_reusable(&self) -> bool {
        let _probe = probe::span(Phase::Reusable);
        // No lock means no transaction, no running statement and no
        // exclusive locking mode: the pager will revalidate on next use.
        if !self.file.is_unlocked() || !self.conn.is_autocommit() || self.conn.is_busy() {
            return false;
        }
        if raw::has_attached_database(&self.conn) {
            return false;
        }
        // Temporary tables, views and triggers live in the connection.
        if !matches!(self.own.speak(|| has_temp_objects(&self.conn)), Ok(false)) {
            return false;
        }
        // And so does the setting a quota counts on, which a trusted call
        // can change: the call after it would have nothing temporary
        // counted.
        self.slot.is_none() || matches!(self.own.speak(|| temp_is_in_files(&self.conn)), Ok(true))
    }
}

/// Whether `conn` has a temporary table, view or trigger.
fn has_temp_objects(conn: &Connection) -> rusqlite::Result<bool> {
    conn.prepare_cached("SELECT 1 FROM sqlite_temp_schema LIMIT 1")
        .and_then(|mut stmt| stmt.exists([]))
}

/// Refuses a connection that is to carry a policy when the caller's
/// `on_connect` left a database attached to it, or a temporary table, view
/// or trigger on it.
///
/// A policy answers for `main` alone. The SQL of a call can attach nothing
/// and make nothing temporary, and the rule for reads counts on there being
/// neither: SQLite does not always say which database a table it asks about
/// is in. What the hook put there the SQL of every call would read. Such a
/// connection would not be kept by the pool either.
fn refuse_what_the_hook_left(conn: &Connection) -> Result<(), Error> {
    if raw::has_attached_database(conn) || has_temp_objects(conn)? {
        return Err(Error::Sqlite(rusqlite::Error::SqliteFailure(
            ffi::Error::new(ffi::SQLITE_MISUSE),
            Some(HOOK_LEFT_STATE.to_owned()),
        )));
    }
    Ok(())
}

struct Pool {
    idle: Mutex<Vec<Lease>>,
    capacity: usize,
    /// What `Stats` reports: connections opened for a pooled call, pooled
    /// calls served by an idle connection, connections closed as unfit.
    opened: AtomicU64,
    reused: AtomicU64,
    discarded: AtomicU64,
    /// What `Stats` reports of the page quota: the highest peak of a call,
    /// the pages the calls wrote, the calls that had a write refused.
    quota_peak: AtomicU64,
    quota_written: AtomicU64,
    quota_refused: AtomicU64,
}

impl Pool {
    fn new(capacity: usize) -> Pool {
        Pool {
            idle: Mutex::new(Vec::new()),
            capacity,
            opened: AtomicU64::new(0),
            reused: AtomicU64::new(0),
            discarded: AtomicU64::new(0),
            quota_peak: AtomicU64::new(0),
            quota_written: AtomicU64::new(0),
            quota_refused: AtomicU64::new(0),
        }
    }
}

struct Shared {
    opts: Options,
    pool: Pool,
    /// The last schema id a fork found to have no virtual table, or zero,
    /// which is no snapshot's id. It saves every other fork of a database
    /// without one the question.
    plain_schema: AtomicU64,
}

impl Shared {
    /// Whether the schema `id`, which `conn` has, has a virtual table.
    fn has_virtual_table(&self, id: SchemaId, conn: &Connection) -> bool {
        if self.plain_schema.load(Ordering::Relaxed) == id.0 {
            return false;
        }
        let found = has_virtual_table(conn);
        if !found {
            self.plain_schema.store(id.0, Ordering::Relaxed);
        }
        found
    }

    /// A connection bound to `snapshot`: a pooled one that already parsed
    /// the same schema, or a new one.
    fn checkout(&self, snapshot: &Snapshot) -> Result<Lease, Error> {
        let experiment = self.opts.experiment();
        let (table, part) = to_open(snapshot.table.clone());
        let pooled = {
            let _probe = probe::span(Phase::PoolTake);
            let mut idle = self.pool.idle.lock();
            let exact = idle.iter().rposition(|lease| lease.schema_id == Some(snapshot.schema_id));
            let at = match experiment.schema_identity {
                // Any connection is safe: SQLite reloads on a cookie
                // mismatch. An exact match only saves that reload.
                identity if identity.rewrites_cookie() => exact.or(idle.len().checked_sub(1)),
                SchemaIdentity::LineageReload => exact.or(idle.len().checked_sub(1)),
                _ => exact,
            };
            if self.opts.has(Fault::OpenEveryTime) {
                None
            } else {
                at.map(|at| idle.swap_remove(at))
            }
        };
        if let Some(mut lease) = pooled {
            {
                let _probe = probe::span(Phase::Rebind);
                lease.file.rebind(table, experiment.cache_reset == CacheReset::Counter);
                lease.part = part;
            }
            if experiment.cache_reset == CacheReset::FileControl {
                let _probe = probe::span(Phase::CacheReset);
                // The lease is idle, so no transaction is open and SQLite
                // does purge the cache.
                let rc = if self.opts.has(Fault::PurgeRefused) {
                    ffi::SQLITE_NOTFOUND
                } else {
                    raw::reset_page_cache(&lease.conn)
                };
                if rc != ffi::SQLITE_OK {
                    // The cache may still hold pages of the snapshot this
                    // connection served before. Returning here drops the
                    // lease, which closes the connection.
                    self.pool.discarded.fetch_add(1, Ordering::Relaxed);
                    return Err(Error::Sqlite(rusqlite::Error::SqliteFailure(
                        ffi::Error::new(rc),
                        Some(PURGE_REFUSED.to_owned()),
                    )));
                }
            }
            let reload = match experiment.schema_identity {
                SchemaIdentity::AlwaysReload => true,
                SchemaIdentity::UniqueCookieChecked | SchemaIdentity::LineageReload => {
                    lease.schema_id != Some(snapshot.schema_id)
                }
                _ => false,
            };
            if reload {
                let _probe = probe::span(Phase::SchemaReload);
                lease.own.speak(|| lease.conn.execute_batch("PRAGMA writable_schema=RESET"))?;
            }
            if lease.schema_id != Some(snapshot.schema_id) {
                lease.virtual_tables = None;
            }
            lease.schema_id = Some(snapshot.schema_id);
            (lease.cookie, lease.counter) = cookie_and_counter(&snapshot.table);
            if !self.opts.has(Fault::StaleRowid) {
                raw::clear_last_insert_rowid(&lease.conn);
            }
            self.pool.reused.fetch_add(1, Ordering::Relaxed);
            // The time of the call starts here, when the connection is its.
            if let Some(budget) = self.opts.deadline {
                lease.clock.set(budget);
            }
            // And so does its count of pages. The rebind above gave back
            // what the call before had charged.
            lease.count_from_here(self.opts.quota_pages);
            return Ok(lease);
        }
        // Before the connection, so that it is dropped after it on every
        // way out of this function.
        let slot = match self.opts.quota_pages {
            Some(quota) => {
                let slot = vfs::Slot::take().map_err(|rc| {
                    Error::Sqlite(rusqlite::Error::SqliteFailure(
                        ffi::Error::new(rc),
                        Some("could not register a forklite VFS for a connection".to_owned()),
                    ))
                })?;
                // The count of the call starts before its connection is
                // opened. The caller's `on_connect` runs in the opening,
                // and what it allocates is the call's: a VFS that served
                // another connection comes with that one's limit, and a new
                // one with none.
                slot.budget().begin(quota);
                Some(slot)
            }
            None => None,
        };
        let (conn, file, own, clock) = match self.connect(table, slot.as_ref()) {
            Ok(connected) => connected,
            Err(e) => {
                // The call ends here, with no connection. It had a quota
                // all the same, and may have met it in `on_connect`.
                self.account(slot.as_ref());
                return Err(e);
            }
        };
        self.pool.opened.fetch_add(1, Ordering::Relaxed);
        let (cookie, counter) = cookie_and_counter(&snapshot.table);
        Ok(Lease {
            conn,
            file,
            part,
            schema_id: Some(snapshot.schema_id),
            cookie,
            counter,
            virtual_tables: None,
            own,
            clock,
            slot,
        })
    }

    /// Opens a connection on `table` for a pooled call, and puts on it
    /// what a pooled connection carries: the policy, and the clock of the
    /// deadline.
    fn connect(
        &self,
        table: PageTable,
        slot: Option<&vfs::Slot>,
    ) -> Result<(Connection, Arc<ForkFile>, Own, Clock), Error> {
        let (mut conn, file, _) = open_connection(table, &self.opts, self.opts.policy, slot, None)?;
        // From here on SQLite asks the policy about every statement it
        // compiles on this connection, but for those the library says are
        // its own. What `open_connection` ran, the caller's `on_connect`
        // included, was not asked about.
        let own = Own::default();
        let policy = self.opts.policy;
        if policy.asks() {
            // An authorizer the hook set is replaced below, and until then it
            // would answer for the look at what the hook left.
            conn.authorizer(None::<fn(AuthContext<'_>) -> Authorization>)?;
            refuse_what_the_hook_left(&conn)?;
        }
        policy.harden(&conn)?;
        // A quota refuses savepoints, and it does under a policy that asks
        // nothing else too.
        let bounded = slot.is_some();
        if (policy.asks() || bounded) && !self.opts.has(Fault::NoAuthorizer) {
            conn.authorizer(Some(policy.authorizer(own.clone(), bounded)))?;
        }
        // SQLite asks the clock as a statement runs, and stops the
        // statement when the clock says the time of its call is up. The
        // time is for the SQL of the call. A statement of the library's own
        // is never stopped: a commit or a rollback that was would leave
        // the transaction open, and the look at `sqlite_temp_schema` would
        // cost the pool the connection.
        let clock = Clock::new();
        if let Some(budget) = self.opts.deadline {
            let (speaker, handlers) = (own.clone(), clock.clone());
            conn.progress_handler(
                deadline::EVERY,
                Some(move || !speaker.is_speaking() && handlers.is_up()),
            )?;
            clock.set(budget);
        }
        Ok((conn, file, own, clock))
    }

    /// Adds what a call did with its page quota to what `Stats` reports.
    /// Once for each call, when the call is over, with the VFS its
    /// connection was opened on: the budget is read before another
    /// connection can be given it.
    fn account(&self, slot: Option<&vfs::Slot>) {
        let Some(slot) = slot else {
            return;
        };
        let spent = slot.budget().spent();
        self.pool.quota_peak.fetch_max(spent.peak, Ordering::Relaxed);
        self.pool.quota_written.fetch_add(spent.written, Ordering::Relaxed);
        if spent.refused {
            self.pool.quota_refused.fetch_add(1, Ordering::Relaxed);
        }
    }

    /// Returns a connection for reuse, or closes it if it is not clean.
    fn checkin(&self, mut lease: Lease) {
        let _probe = probe::span(Phase::Checkin);
        self.account(lease.slot.as_ref());
        if self.pool.capacity == 0 {
            return;
        }
        if !self.opts.has(Fault::DirtyConnection) && !lease.is_reusable() {
            self.pool.discarded.fetch_add(1, Ordering::Relaxed);
            return;
        }
        // A `read` closure may have changed the schema; `apply` records such
        // a change in `freeze`. The connection then no longer matches the
        // schema id it is filed under.
        let (cookie, counter) = cookie_and_counter(&lease.file.table.lock());
        if cookie != lease.cookie {
            self.pool.discarded.fetch_add(1, Ordering::Relaxed);
            return;
        }
        // Or it wrote, and is thrown away with what it wrote. The modules of
        // the virtual tables would still hold their view of it.
        if self.opts.experiment().schema_identity.is_by_lineage()
            && lease.moved_virtual_tables(counter)
        {
            self.pool.discarded.fetch_add(1, Ordering::Relaxed);
            return;
        }
        // An idle connection must not keep any snapshot's pages alive. Its
        // cache is purged at the next checkout, whichever way is configured.
        if !self.opts.has(Fault::BoundWhileIdle) {
            lease.file.rebind(PageTable::new(), false);
            lease.part = None;
        }
        // Nor pages of its own: a temporary file it still has open would
        // take them from the quota of every call it served from here on.
        if lease.slot.as_ref().is_some_and(|slot| slot.budget().held() > 0) {
            self.pool.discarded.fetch_add(1, Ordering::Relaxed);
            return;
        }
        let evicted = {
            let mut idle = self.pool.idle.lock();
            let evicted = (idle.len() >= self.pool.capacity).then(|| idle.remove(0));
            idle.push(lease);
            evicted
        };
        // Close the evicted connection outside the lock.
        drop(evicted);
    }

    /// Ends the transaction a connection may still be in, and returns the
    /// connection for reuse or closes it. This is how a transaction that
    /// was handed out gives its connection back, committed or not.
    fn release(&self, lease: Lease) {
        if lease.conn.is_autocommit() || self.opts.has(Fault::AbandonKeepsTransaction) {
            return self.checkin(lease);
        }
        match lease.own.speak(|| lease.conn.execute_batch("ROLLBACK")) {
            Ok(()) => self.checkin(lease),
            // The transaction is still open. Returning here drops the
            // lease, which closes the connection, and that ends the
            // transaction and keeps nothing of it.
            Err(_) => {
                self.account(lease.slot.as_ref());
                if self.pool.capacity > 0 {
                    self.pool.discarded.fetch_add(1, Ordering::Relaxed);
                }
            }
        }
    }
}

struct DbInner {
    head: Mutex<(PageTable, SchemaId)>,
    promotions: AtomicU64,
    shared: Arc<Shared>,
}

/// A database: a named pointer to the current [`Snapshot`], the head.
///
/// The head is never modified in place. All work happens in forks, and
/// [`Db::promote`] makes a snapshot the new head.
#[derive(Clone)]
pub struct Db {
    inner: Arc<DbInner>,
}

impl Db {
    /// An empty database.
    pub fn new(opts: Options) -> Result<Db, Error> {
        Self::with_table(PageTable::new(), opts)
    }

    /// Loads an existing SQLite database file into memory.
    ///
    /// The file is read as plain bytes, without SQLite's locks and without
    /// its recovery. It must be at rest: no other process writing to it, and
    /// no `-journal` file left beside it by a crash. A file that is being
    /// written, or that still needs its journal rolled back, loads as an
    /// inconsistent or corrupt database. To take a copy of a database in
    /// use, make it with SQLite first (`VACUUM INTO` or the backup API) and
    /// import the copy. Files in WAL mode are refused, and so is a file
    /// shorter than its header says, as [`Db::import_bytes`] describes.
    ///
    /// The file is read in one go, and what was read is given back while the
    /// database is built from it. The call needs about a sixteenth more memory
    /// than the database it returns, or 1 MiB more when that is larger. With a
    /// global allocator that cannot shrink a block where it is, it needs twice
    /// the memory of the database, and is slower.
    pub fn import_file(path: impl AsRef<Path>, opts: Options) -> Result<Db, Error> {
        #[expect(
            clippy::disallowed_methods,
            reason = "reading the file is what this function is for"
        )]
        let image = std::fs::read(path)?;
        check_image(&image)?;
        let table = table_from(image, Vec::shrink_to_fit).map_err(|_| Error::TooLarge)?;
        Self::with_table(table, opts)
    }

    /// Loads a SQLite database image, as produced by `sqlite3_serialize` or
    /// read from a database file.
    ///
    /// Three things are refused, with [`Error::InvalidImage`]: bytes that are
    /// not a SQLite database, a database in WAL mode, on which `PRAGMA
    /// journal_mode=DELETE` has to be run first, and an image shorter than its
    /// header says, which was cut short or is still being written. No bytes at
    /// all are an empty database. Any other damage loads, and is SQLite's to
    /// report when the database is read; `PRAGMA integrity_check` looks for
    /// it.
    ///
    /// An old file can have no length in its header that SQLite goes by, and
    /// is taken as long as it is. If it ends inside its last page, a
    /// connection reads the rest of that page as zeros. The head has the bytes
    /// of the image and no more, and so does [`Snapshot::export_bytes`]. The
    /// first write gives the header a length, and the snapshot after it has
    /// the last page whole, with those zeros. An image with a few bytes after
    /// its last page is kept as it is too, until the first write makes them a
    /// whole page.
    ///
    /// **What was cut from such an image is lost without a word**, if it was
    /// not zeros: a long value that went on there ends in zeros, and `PRAGMA
    /// integrity_check` can say `ok`. SQLite on the file itself can fail to
    /// read that value, with a "disk I/O error". On the export of a snapshot
    /// that was written to it does not, for the zeros are in the file then.
    pub fn import_bytes(image: &[u8], opts: Options) -> Result<Db, Error> {
        check_image(image)?;
        let table = PageTable::from_bytes(image).map_err(|_| Error::TooLarge)?;
        Self::with_table(table, opts)
    }

    fn with_table(mut table: PageTable, opts: Options) -> Result<Db, Error> {
        check_sqlite_version(opts.sqlite_version())?;
        vfs::register().map_err(|rc| {
            Error::Sqlite(rusqlite::Error::SqliteFailure(
                ffi::Error::new(rc),
                Some("could not register the forklite VFS".to_owned()),
            ))
        })?;
        let pool = Pool::new(opts.pool_size);
        let schema_id = match opts.experiment().schema_identity {
            SchemaIdentity::ContentHash => {
                let (conn, _file, _id) =
                    open_connection(table.clone(), &opts, Policy::Trusted, None, None)?;
                schema_hash(&conn)?
            }
            identity if identity.rewrites_cookie() && table.size() >= 100 => {
                let unique = fresh_unique_cookie();
                table
                    .write_at(SCHEMA_COOKIE_OFFSET, &unique.to_be_bytes())
                    .map_err(|_| Error::TooLarge)?;
                SchemaId::of_cookie(unique)
            }
            // An empty database has cookie zero, which no handed-out
            // cookie equals.
            identity if identity.rewrites_cookie() => SchemaId::of_cookie(0),
            _ => SchemaId::fresh(),
        };
        Ok(Db {
            inner: Arc::new(DbInner {
                head: Mutex::new((table, schema_id)),
                promotions: AtomicU64::new(0),
                shared: Arc::new(Shared { opts, pool, plain_schema: AtomicU64::new(0) }),
            }),
        })
    }

    /// The current head. O(1).
    pub fn head(&self) -> Snapshot {
        let (table, schema_id) = self.inner.head.lock().clone();
        Snapshot { table, schema_id, shared: self.inner.shared.clone() }
    }

    /// Shorthand for `self.head().fork()`.
    pub fn fork(&self) -> Result<Fork, Error> {
        self.head().fork()
    }

    /// Makes `winner` the head unconditionally and returns the previous head.
    ///
    /// `winner` may be a snapshot of another `Db`. The head is then that
    /// version, and a snapshot of this database: the head, the previous one
    /// that is returned, and what is made from either run on connections of
    /// this database, under its [`Options`]. `winner` itself stays with the
    /// database it came from, which may be dropped before this one.
    ///
    /// Nothing in `winner` is read or checked: a schema SQLite cannot read
    /// fails the first call on the head, and not this one. If the schema uses
    /// a function, a collation or a virtual table module that
    /// [`Options::on_connect`] registers, this database has to register it
    /// too, and the same one: an index searched by another collation of that
    /// name can miss rows.
    pub fn promote(&self, winner: &Snapshot) -> Snapshot {
        let (table, schema_id) = std::mem::replace(
            &mut *self.inner.head.lock(),
            (winner.table.clone(), winner.schema_id),
        );
        self.inner.promotions.fetch_add(1, Ordering::Relaxed);
        Snapshot { table, schema_id, shared: self.inner.shared.clone() }
    }

    /// Makes `winner` the head only if the head is still `expected`.
    ///
    /// The two are compared as [`Snapshot::ptr_eq`] compares them, by version
    /// and not by database: `expected` may be a snapshot of another `Db`,
    /// whose version was promoted here. A head that was replaced and then
    /// promoted again is the expected one. `winner` may be of another `Db`
    /// too, and [`Db::promote`] says what that means.
    ///
    /// Here as in [`Db::promote`], a `winner` that is the head already is
    /// promoted all the same, and counts in [`Stats::promotions`].
    pub fn compare_and_promote(
        &self,
        expected: &Snapshot,
        winner: &Snapshot,
    ) -> Result<(), HeadMoved> {
        let mut head = self.inner.head.lock();
        let ignore_expected = self.inner.shared.opts.has(Fault::IgnoreExpected);
        if !ignore_expected && !head.0.ptr_eq(&expected.table) {
            return Err(HeadMoved {
                current: Snapshot {
                    table: head.0.clone(),
                    schema_id: head.1,
                    shared: self.inner.shared.clone(),
                },
            });
        }
        *head = (winner.table.clone(), winner.schema_id);
        self.inner.promotions.fetch_add(1, Ordering::Relaxed);
        Ok(())
    }

    /// Memory in use by the process and the state of this database's pool.
    pub fn stats(&self) -> Stats {
        Stats {
            live_pages: page_table::live_pages(),
            live_nodes: page_table::live_nodes(),
            live_forks: LIVE_FORKS.load(Ordering::Relaxed),
            promotions: self.inner.promotions.load(Ordering::Relaxed),
            pooled_connections: self.inner.shared.pool.idle.lock().len(),
            pool_opened: self.inner.shared.pool.opened.load(Ordering::Relaxed),
            pool_reused: self.inner.shared.pool.reused.load(Ordering::Relaxed),
            pool_discarded: self.inner.shared.pool.discarded.load(Ordering::Relaxed),
            quota_peak_pages: self.inner.shared.pool.quota_peak.load(Ordering::Relaxed),
            quota_written_pages: self.inner.shared.pool.quota_written.load(Ordering::Relaxed),
            quota_refused: self.inner.shared.pool.quota_refused.load(Ordering::Relaxed),
        }
    }
}

/// An immutable version of the database. Cloning and holding one costs a
/// pointer; it keeps alive only the pages that no other version shares.
#[derive(Clone)]
pub struct Snapshot {
    table: PageTable,
    schema_id: SchemaId,
    shared: Arc<Shared>,
}

impl Snapshot {
    /// Opens a writable private copy with its own connection. O(1) in the
    /// size of the database.
    ///
    /// Use this when you need to hold the connection or change its settings.
    /// For one unit of work, [`Snapshot::apply`] is faster because it reuses
    /// connections.
    pub fn fork(&self) -> Result<Fork, Error> {
        let (table, part) = to_open(self.table.clone());
        let (conn, file, id) =
            open_connection(table, &self.shared.opts, Policy::Trusted, None, None)?;
        LIVE_FORKS.fetch_add(1, Ordering::Relaxed);
        Ok(Fork {
            conn,
            file,
            part,
            shared: self.shared.clone(),
            id: ForkId(id),
            schema: Cell::new((schema_cookie(&self.table), self.schema_id)),
            virtual_tables: Cell::new(None),
        })
    }

    /// Forks, runs `f` inside one transaction, commits, and returns the
    /// result with the new snapshot. If `f` fails nothing is kept.
    ///
    /// Nor is anything kept if the transaction is rolled back once a statement
    /// that writes has begun in it, and `f` goes on and returns `Ok`: the call
    /// then fails. A `ROLLBACK` does that, and so can a statement that fails:
    /// `INSERT OR ROLLBACK`, a trigger with `RAISE(ROLLBACK)`, a write that is
    /// interrupted, and at times one with a value that is too long, or one
    /// that finds no room or no memory. SQLite then rolls back the transaction
    /// and not the statement alone.
    ///
    /// The library does not see that where [`Options::on_connect`] or `f` set
    /// `PRAGMA locking_mode=EXCLUSIVE`. If `f` then gives a `SAVEPOINT` or a
    /// `BEGIN` the call succeeds, without what was written before the rollback.
    /// Nor does it look any more once `f` has given a `COMMIT` for what it
    /// wrote: the transactions `f` begins after that are its own.
    ///
    /// The connection may be a reused one. `f` must not change connection
    /// settings (pragmas, registered functions); use [`Snapshot::fork`] for
    /// that. If it does, and the header of what it leaves shows that nothing
    /// could open it, the call fails as [`Fork::snapshot`] does, with
    /// [`Error::InvalidImage`].
    ///
    /// Do not use an interrupt handle of the connection once `f` has returned:
    /// it stops whichever call has the connection then.
    pub fn apply<T>(
        &self,
        f: impl FnOnce(&rusqlite::Transaction<'_>) -> rusqlite::Result<T>,
    ) -> Result<(T, Snapshot), Error> {
        let mut lease = self.shared.checkout(self)?;
        // The transaction is the library's: it begins and ends in SQL that
        // a policy refuses to the closure.
        let own = lease.own.clone();
        let result = {
            let begin = probe::span(Phase::Begin);
            lease.file.watch();
            let tx = own.speak(|| lease.conn.transaction());
            drop(begin);
            match tx {
                Ok(tx) => {
                    let closure = probe::span(Phase::Closure);
                    let out = f(&tx);
                    drop(closure);
                    own.speak(|| match out {
                        Ok(out) => {
                            let _probe = probe::span(Phase::Commit);
                            tx.commit().map(|()| out)
                        }
                        // Dropping the transaction rolls it back.
                        Err(e) => {
                            drop(tx);
                            Err(e)
                        }
                    })
                }
                Err(e) => Err(e),
            }
        };
        // A failed closure has been rolled back by now. `checkin` keeps the
        // connection only if that left it clean, so an ordinary SQL error
        // does not cost the next caller a schema parse.
        let outcome = match result {
            Ok(out) => lease.freeze(self.schema_id, &self.shared).map(|snapshot| (out, snapshot)),
            Err(e) => Err(Error::Sqlite(e)),
        };
        self.shared.checkin(lease);
        outcome
    }

    /// Runs `f` against a private copy and discards any change it makes.
    /// The connection may be a reused one, and the rules for `f` are those of
    /// [`Snapshot::apply`].
    pub fn read<T>(&self, f: impl FnOnce(&Connection) -> rusqlite::Result<T>) -> Result<T, Error> {
        let lease = self.shared.checkout(self)?;
        let closure = probe::span(Phase::Closure);
        let result = f(&lease.conn);
        drop(closure);
        self.shared.checkin(lease);
        Ok(result?)
    }

    /// Opens a transaction on a private copy of this snapshot and hands it
    /// out, for a caller that cannot put its work in a closure. The
    /// connection may be a reused one, as in [`Snapshot::apply`], and the
    /// same rule holds: no change to connection settings. A transaction that
    /// is rolled back is treated as there too.
    ///
    /// Prefer [`Snapshot::apply`]: a transaction that was handed out keeps a
    /// connection out of the pool for as long as it is open.
    ///
    /// ```
    /// use forklite::{Db, Options};
    ///
    /// let db = Db::new(Options::default())?;
    /// let tx = db.head().begin()?;
    /// tx.conn().execute_batch("CREATE TABLE t(v); INSERT INTO t VALUES (1), (2);")?;
    /// // Nothing is in a snapshot before the commit.
    /// let next = tx.commit()?;
    ///
    /// let abandoned = next.begin()?;
    /// abandoned.conn().execute("DELETE FROM t", [])?;
    /// abandoned.rollback();
    /// let rows = |c: &rusqlite::Connection| {
    ///     c.query_row("SELECT count(*) FROM t", [], |row| row.get::<_, i64>(0))
    /// };
    /// assert_eq!(next.read(rows)?, 2);
    /// # Ok::<(), forklite::Error>(())
    /// ```
    pub fn begin(&self) -> Result<OpenTransaction, Error> {
        let lease = self.shared.checkout(self)?;
        let begun = {
            let _probe = probe::span(Phase::Begin);
            lease.file.watch();
            lease.own.speak(|| lease.conn.execute_batch("BEGIN"))
        };
        if let Err(e) = begun {
            self.shared.checkin(lease);
            return Err(Error::Sqlite(e));
        }
        Ok(OpenTransaction {
            lease: Some(lease),
            base: self.schema_id,
            shared: self.shared.clone(),
        })
    }

    /// What `other` holds and this snapshot does not, and the reverse: the
    /// rows of `sqlite_schema` that differ, and for each table the rows
    /// that were inserted, deleted and updated, by key. The snapshots may
    /// be any two, of one database or of two, as long as both store text
    /// in one encoding.
    ///
    /// Two snapshots that share every page hold the same bytes, and the
    /// answer is then empty at the cost of finding that out, which follows
    /// what was written since they were one version. Otherwise both are
    /// attached to a connection opened for this call and compared in SQL,
    /// table by table, at a cost that follows the size of the tables and
    /// not what changed in them. The statistics that `ANALYZE` left in the
    /// snapshots do not change that.
    ///
    /// [`Options::on_connect`] runs on that connection too, and what it
    /// leaves there holds for the comparison. An authorizer that refuses
    /// every pragma, or the function `typeof`, refuses the diff. One that
    /// answers `Ignore` can hide a difference, which is not detected.
    ///
    /// Of two databases it is the hook of the one `diff` is called on that
    /// runs, and never that of `other`. So it is for each call that compares,
    /// and a diff and the one the other way round need not mirror each other:
    ///
    /// - A collation in the key of a table `WITHOUT ROWID` has the meaning it
    ///   has in the first database. Where it has another in the second, the
    ///   rows of that one may not be stored in the order they are looked up
    ///   by. Even a row that both have can then be in the answer, and one key
    ///   be both deleted and updated.
    /// - A diff fails at a table `WITHOUT ROWID` when the first database lacks
    ///   the collation of its key, or that of another column SQLite stores in
    ///   it, unless the table is gone. It does not matter whether the second
    ///   has the collation.
    /// - The comparison itself uses the collation `BINARY` and the function
    ///   `typeof`, and SQLite lets a hook replace both. With a `BINARY` that
    ///   ignores case a diff misses that `'ROW'` became `'row'`, and is empty
    ///   where nothing else differs. Nothing detects that.
    /// - A function that a generated column, a `CHECK` or an index on an
    ///   expression calls is not called, and neither database need have it.
    ///   Where the first has one of that name that SQLite does not take there,
    ///   such as one that is not deterministic for an index, the schema counts
    ///   as malformed and the diff fails.
    /// - What the hook writes to the database is in the first snapshot alone
    ///   while the two are compared, and can be in the answer. That is so
    ///   for two snapshots of one database too.
    ///
    /// Whether two snapshots go by one hook is in
    /// [`DiffCoverage::same_on_connect`]. Nothing is refused where they do not.
    ///
    /// What the first version does not do:
    ///
    /// - Tables are matched by name. A table that was renamed is one table
    ///   removed and another added.
    /// - A table with a rowid is compared by its rowid, also when it
    ///   declares another primary key: SQLite lets several rows have NULL in
    ///   one that is not an integer, so that key does not always tell them
    ///   apart. `VACUUM` can give the rows of such a table new rowids, and
    ///   they then all differ. Two branches can give one rowid to two
    ///   different rows, which counts for whoever writes the changes of one
    ///   into the other.
    /// - A table that is new, or whose `CREATE TABLE` statement is not the
    ///   one it was, is given whole: every row it has is in `inserted`. A
    ///   table that is gone is in `schema_removed` alone.
    /// - A virtual table is not compared. Its shadow tables are.
    /// - A table the diff has to read is one row of `sqlite_schema` and one
    ///   table SQLite lists, under one name. Where a schema that was written
    ///   to by hand has two rows for a table, or its name in another case,
    ///   the call fails and says so: SQLite can then read the table by another
    ///   row in one snapshot than in the other. The call fails so in any
    ///   schema where an authorizer that `on_connect` left hides the tables
    ///   from their list, by the answer `Ignore`. The type of the row may be
    ///   in any case, as SQLite takes it.
    /// - Two snapshots whose text encodings differ (`PRAGMA encoding`) are
    ///   not compared: SQLite attaches no database of another encoding, and
    ///   the call fails with its error. Two snapshots of one [`Db`] can
    ///   differ in this too. A database has no encoding until something is
    ///   made in its schema, a table or a view for one, and each fork of it may
    ///   choose one before that. It stays when all of it is dropped. A
    ///   snapshot in whose schema nothing was ever made counts as any encoding
    ///   when it is `other`. When it is the one `diff` is called on it counts
    ///   as UTF-8, or as what its hook sets with `PRAGMA encoding`. Two page
    ///   sizes are no obstacle.
    /// - A table whose key and columns are more than 2000 together is not
    ///   compared: one with a rowid and 2000 columns, or one whose 1001
    ///   columns are all in its key. A row is given as both, SQLite gives a
    ///   row 2000 values at most, and every diff whose second snapshot has
    ///   such a table fails with its `too many columns in result set`,
    ///   whether or not the table changed.
    /// - Text that is not valid UTF-8 is not given. When a row or a key the
    ///   answer has to hold has such a text, the call fails with an error
    ///   and gives no part of the answer; in rows that do not differ it is
    ///   no obstacle. A query with `CAST(.. AS BLOB)` reads such bytes.
    /// - The answer is held in memory, every changed row of it.
    ///
    /// With an [`Options::deadline`] the call has that long from its start
    /// to its end, and the smaller of the two when the snapshots are of two
    /// databases. Once the time is up it fails with `SQLITE_INTERRUPT`, as
    /// a statement of a call does, and gives no part of the answer. SQLite
    /// asks the clock during the statements that open the connection,
    /// attach and compare, and the library asks it before each row it
    /// takes and before it gives the answer. The call can be late by what
    /// is not asked:
    ///
    /// - finding out which pages the two share, which reads no page: some
    ///   milliseconds for a database of gigabytes;
    /// - compiling a statement, which takes longer the more columns a table
    ///   has, tens of milliseconds for one of 1,900, and the longer their
    ///   names are; and the question what a table is, for which SQLite
    ///   compiles the views, some of them many times. That has no useful
    ///   bound where SQL may create views: a dozen that each join the one
    ///   before with itself took over a second;
    /// - one step of SQLite, such as the comparison of two long values, or
    ///   the sort of the rows one table has in the answer. SQLite sorts them
    ///   for a table `WITHOUT ROWID` whose primary key has columns of both
    ///   directions, `(a, b DESC)`, and for a table that is new when the
    ///   statistics `ANALYZE` left make it prefer another index to the key;
    /// - what [`Options::on_connect`] does between its statements;
    /// - giving back the memory of the rows that were read.
    ///
    /// An interrupt through a handle that [`Options::on_connect`] kept
    /// ([`Connection::get_interrupt_handle`]) ends the call with the same
    /// code, between two statements too. Where it stops SQLite as it opens a
    /// virtual table the text can be that of a module that failed. One that
    /// comes before the hook has returned is forgotten by SQLite if no
    /// statement runs then.
    ///
    /// Two snapshots that share every page are equal before any of this is
    /// looked at. So a snapshot compared with itself gives an empty answer
    /// with no time left, and also where any other diff of that database is
    /// refused for one of the reasons above.
    ///
    /// ```
    /// use forklite::rusqlite::types::Value;
    /// use forklite::{Db, Options};
    ///
    /// let db = Db::new(Options::default())?;
    /// let (_, base) = db.head().apply(|tx| {
    ///     tx.execute_batch(
    ///         "CREATE TABLE item(id INTEGER PRIMARY KEY, name TEXT);
    ///          INSERT INTO item VALUES (1, 'sword'), (2, 'rope'), (3, 'lamp');",
    ///     )
    /// })?;
    /// let (_, next) = base.apply(|tx| {
    ///     tx.execute_batch(
    ///         "DELETE FROM item WHERE id = 1; UPDATE item SET name = 'oil' WHERE id = 3;",
    ///     )
    /// })?;
    ///
    /// let diff = base.diff(&next)?;
    /// let [item] = &diff.tables[..] else { panic!("one table has rows that differ") };
    /// assert_eq!((item.name.as_str(), item.key[0].as_str()), ("item", "rowid"));
    /// assert_eq!(item.columns, ["id", "name"]);
    /// assert_eq!(item.deleted, [[Value::Integer(1)]]);
    /// assert!(item.inserted.is_empty());
    /// assert_eq!(item.updated[0].values, [Value::Integer(3), Value::Text("oil".into())]);
    /// # Ok::<(), forklite::Error>(())
    /// ```
    pub fn diff(&self, other: &Snapshot) -> Result<Diff, Error> {
        self.held_diff(other, &self.clock_with(other), None)
    }

    /// [`Snapshot::diff`] for a caller that bounds the size of the answer.
    /// `count` is told of each row of it before any of the row is copied:
    /// how many values the row has, and how many bytes of text and blob are
    /// in them. An error from `count` ends the call, which returns it and
    /// no part of the answer.
    ///
    /// A row of the schema is one of four values, those of [`SchemaRow`]. A
    /// deleted row is its key, and one inserted or updated its key and its
    /// columns. The names of tables and columns beside the rows are not
    /// counted, and neither is what two snapshots that share every page
    /// have in common: `count` is then not called.
    ///
    /// For the Python package. Not part of the stable API.
    ///
    /// [`SchemaRow`]: crate::SchemaRow
    #[doc(hidden)]
    pub fn diff_counting(
        &self,
        other: &Snapshot,
        mut count: impl FnMut(u64, u64) -> rusqlite::Result<()>,
    ) -> Result<Diff, Error> {
        self.held_diff(other, &self.clock_with(other), Some(&mut count))
    }

    /// The clock of a diff with `other` that starts now: it has the smaller
    /// deadline of the two databases.
    fn clock_with(&self, other: &Snapshot) -> Clock {
        let budgets = [self, other].into_iter().filter_map(|side| side.shared.opts.deadline);
        Clock::started(budgets.min())
    }

    /// The diff, until `clock` is up. It is a parameter for the tests, which
    /// move it to where they want it instead of waiting.
    pub(crate) fn held_diff(
        &self,
        other: &Snapshot,
        clock: &Clock,
        count: Option<Count<'_>>,
    ) -> Result<Diff, Error> {
        Ok(self.read_diff(other, clock, count, true)?.0)
    }

    /// [`Snapshot::diff`] without the reading of the tables that cannot have
    /// changed, and how many tables were read and how many left alone.
    ///
    /// A table is not read when both snapshots have it under one statement
    /// and at one root, and the second shares every page the table has in
    /// the first, overflow pages included: its rows are then the same. To
    /// know which pages those are, every page of the first snapshot is read
    /// once, so the cost still follows the size of the database; what is
    /// saved is the comparison of the rows. Where one table of ten changed
    /// the call took a quarter of the time of a diff, and where nothing
    /// could be left alone a tenth more.
    ///
    /// The rows of a table that is left alone are not read, so nothing that
    /// only the reading of them does is done. With a sound database and a
    /// hook that leaves SQLite's own code and limits on the connection, the
    /// answer is that of [`Snapshot::diff`]. It is not where the reading of
    /// such a row would meet something, of which these were found, and the
    /// list is not closed:
    ///
    /// - an error in a database that is damaged;
    /// - a limit that [`Options::on_connect`] set and a value of the table
    ///   passes, as `SQLITE_LIMIT_LENGTH`: a diff fails and this answers;
    /// - an authorizer the hook left that hides a column of the table in
    ///   one of the two databases: a diff lists every row of it;
    /// - a collation the hook put in the place of the one a key of the table
    ///   is stored by, of another order: a diff then looks rows up where
    ///   they are not, and lists rows of a table that did not change;
    /// - the collation `BINARY` or the function `typeof` replaced by the
    ///   hook with one that calls equal values unequal: a diff lists every
    ///   row of every table;
    /// - memory, under a `PRAGMA hard_heap_limit` of the hook that the
    ///   reading of every table passes;
    /// - the time. A table that is not read takes none, and the question
    ///   which pages are whose takes some, so a deadline can end one of the
    ///   two calls and not the other.
    ///
    /// The call trusts the module `dbstat` of the connection. A hook that
    /// puts another in its place through the raw handle can make it leave
    /// alone a table that changed, and miss the change, which no diff does.
    ///
    /// A table that is left alone is asked what a diff asks any table before
    /// its first row, and fails the call where that fails: one of more than
    /// 2000 values to a row does. Every table is read where the two
    /// snapshots share nothing or do not read a page in one way, where the
    /// database has an object named `dbstat`, where SQLite does not say
    /// which pages are whose, and where [`Options::on_connect`] wrote to the
    /// database or left a transaction open or a statement running: what it
    /// wrote is in the answer, as in that of a diff.
    ///
    /// Not part of the stable API.
    #[doc(hidden)]
    pub fn diff_narrow(&self, other: &Snapshot) -> Result<(Diff, DiffReading), Error> {
        self.read_diff(other, &self.clock_with(other), None, false)
    }

    fn read_diff(
        &self,
        other: &Snapshot,
        clock: &Clock,
        count: Option<Count<'_>>,
        every_table: bool,
    ) -> Result<(Diff, DiffReading), Error> {
        // The walk of the two trees for the pages that changed is not
        // stopped, and its time counts in `beside`.
        let changed =
            if every_table { None } else { diff::Changed::between(&self.table, &other.table) };
        let mut reading = DiffReading::default();
        let compare = |conn: &Connection, as_it_was: bool| {
            // What `on_connect` wrote is in the first database of the
            // connection and in neither page table: no page of it is known
            // to be shared then.
            let mut narrow = diff::Narrow::by(changed.as_ref().filter(|_| as_it_was));
            let diff = diff::compare(conn, &mut Held { clock: clock.clone(), count }, &mut narrow);
            reading = narrow.reading;
            diff
        };
        let diff = self.beside_as_opened(other, clock, compare)?.unwrap_or_default();
        Ok((diff, reading))
    }

    /// How much differs between this snapshot and `other`: for each table how
    /// many rows [`Snapshot::diff`] would list as deleted, inserted and
    /// updated, and how many rows of the schema. The rows are read on a
    /// connection of its own, not sorted, and none is kept, so the memory of
    /// the call does not follow what changed.
    ///
    /// The rows counted are those of the table itself. In a damaged database
    /// an index can have others, and `diff` can read a new table by an index,
    /// by the statistics `ANALYZE` left: its list can then be of another
    /// length.
    ///
    /// The answer lists every table of either snapshot, and says of each that
    /// was not compared why. A virtual table is not, and neither are its
    /// shadow tables, which `diff` does compare. A table whose statement
    /// changed is `Replaced` and has no counts, where `diff` lists all of its
    /// rows as inserted. A table whose rows cannot be told apart, or which
    /// SQLite refuses to compare, is listed with that reason, where `diff`
    /// fails; for a limit under which this call fails too, see
    /// [`NotCompared::Refused`](crate::NotCompared::Refused). With any such
    /// table [`DiffSummary::is_empty`] is false.
    ///
    /// The deadline is that of a diff, and the call can be late by what a
    /// diff can. So it has no useful bound either where SQL may create views,
    /// which SQLite compiles for the list of the tables and is not stopped.
    ///
    /// Two snapshots of one size that share every page are one image, and the
    /// answer says so at once, with nothing counted.
    ///
    /// ```
    /// use forklite::{Db, NotCompared, Options};
    ///
    /// let db = Db::new(Options::default())?;
    /// let make = "CREATE TABLE a(v); CREATE TABLE b(v); INSERT INTO a VALUES (1), (2);";
    /// let (_, base) = db.head().apply(|tx| tx.execute_batch(make))?;
    /// let change = "UPDATE a SET v = 3 WHERE v = 2; ALTER TABLE b ADD COLUMN w;";
    /// let (_, next) = base.apply(|tx| tx.execute_batch(change))?;
    ///
    /// let summary = base.diff_summary(&next)?;
    /// let [a, b] = &summary.tables[..] else { panic!("every table is listed") };
    /// assert_eq!((a.deleted, a.inserted, a.updated), (Some(0), Some(0), Some(1)));
    /// // What a table with other columns has is not counted, and it says so.
    /// assert_eq!((b.updated, b.not_compared), (None, Some(NotCompared::Replaced)));
    /// # Ok::<(), forklite::Error>(())
    /// ```
    pub fn diff_summary(&self, other: &Snapshot) -> Result<DiffSummary, Error> {
        let clock = self.clock_with(other);
        let summary = self.beside(other, &clock, |conn| diff::summarize(conn, &clock))?;
        Ok(summary.unwrap_or_else(|| DiffSummary { same_image: true, ..DiffSummary::default() }))
    }

    /// The first rows that differ between this snapshot and `other`, up to
    /// `limits`, and what of the comparison was finished. It is there to be
    /// looked at, and is no patch: a [`Snapshot::diff`] is.
    ///
    /// Every table of either snapshot is listed by name, and takes from the
    /// limits in that order, after the rows of the schema. A table is given
    /// [`PreviewLimits::max_rows_per_table`] rows at the most, so that the
    /// first does not take all of [`PreviewLimits::max_rows`], within which
    /// that limit is held. [`PreviewLimits`] says how rows and bytes are
    /// counted. A text or a blob that is longer than what is left of
    /// [`PreviewLimits::max_bytes`] is cut: `None` stands in its place and
    /// counts as eight bytes. A row for which there is no room without its
    /// texts and blobs is left out, with those after it in its list. Names are
    /// not counted, so the answer follows the number of tables as well.
    ///
    /// A table is `finished` when it was compared to its end and nothing was
    /// cut, and the preview is when all of it is. Only then does no row mean
    /// no difference: see [`DiffPreview::is_empty`]. A table a summary does
    /// not compare has the same reason here, and is not finished.
    ///
    /// The two versions of a table are read side by side, and the reading
    /// stops when as many rows differ as the limits of rows let it have. So
    /// the cost follows where in the table those are. A table with fewer of
    /// them, or with none, is read to its end, and the deadline is what bounds
    /// that. A table can be read to its end all the same where a limit or an
    /// authorizer that `on_connect` left refuses the queries this takes and
    /// not those of a diff. Nothing is sorted, and no row of a table is held
    /// that is not in the answer.
    ///
    /// The rows of a list are in the order the table is stored in, which is
    /// that of a diff but for a key with a `DESC` column. Do not rely on it, nor
    /// on which rows come first: what is promised is that a diff has them, if
    /// the database is not damaged. In one that is, the call can fail where a
    /// diff answers.
    ///
    /// The call fails as a diff does for a text it has to give that is not
    /// UTF-8. The deadline is that of a diff, and as there it has no useful
    /// bound where SQL may create views. A preview that is out of time fails,
    /// and gives no part of the answer.
    ///
    /// Two snapshots of one size that share every page are one image, and the
    /// answer says so at once.
    ///
    /// ```
    /// use forklite::rusqlite::types::Value;
    /// use forklite::{Db, Options, PreviewLimits};
    ///
    /// let db = Db::new(Options::default())?;
    /// let (_, base) = db.head().apply(|tx| tx.execute_batch("CREATE TABLE t(v)"))?;
    /// let many = "WITH c(x) AS (SELECT 1 UNION ALL SELECT x + 1 FROM c WHERE x < 1000)
    ///             INSERT INTO t SELECT x FROM c";
    /// let (_, next) = base.apply(|tx| tx.execute_batch(many))?;
    ///
    /// let limits = PreviewLimits { max_rows: 3, ..PreviewLimits::default() };
    /// let preview = base.diff_preview(&next, &limits)?;
    /// let t = &preview.tables[0];
    /// assert_eq!((t.inserted.len(), t.finished), (3, false));
    /// assert_eq!(t.inserted[0].values, [Some(Value::Integer(1))]);
    /// # Ok::<(), forklite::Error>(())
    /// ```
    pub fn diff_preview(
        &self,
        other: &Snapshot,
        limits: &PreviewLimits,
    ) -> Result<DiffPreview, Error> {
        let clock = self.clock_with(other);
        let preview = self.beside(other, &clock, |conn| diff::preview(conn, &clock, limits))?;
        let one_image = || DiffPreview { same_image: true, finished: true, ..Default::default() };
        Ok(preview.unwrap_or_else(one_image))
    }

    /// What [`Snapshot::diff`] with `other` looks at and what it does not:
    /// for each table of either snapshot whether its rows are compared and
    /// why not, what the table is, and whether its statement changed; and
    /// what no diff looks at. An empty diff is about the tables listed here
    /// as compared, and this vouches for no other. A table is `Unknown`, and
    /// not said to be compared, when SQLite does not say what it is or when
    /// SQLite and the rows of the schema do not agree on it, whatever `diff`
    /// does with it.
    ///
    /// It asks SQLite to describe the tables and to compile the queries of
    /// the diff, and runs none of them: the cost follows the number of tables
    /// and not their size. It cannot say that a diff will not fail for what
    /// is in a row, such as text that is not UTF-8. The deadline is that of a
    /// diff, and the call can be late as [`Snapshot::diff_summary`] can. Of
    /// two text encodings there is no coverage: the call fails as a diff does.
    ///
    /// Two snapshots of one size that share every page are one image, and the
    /// answer says so at once and lists nothing: that is full coverage. In
    /// every answer is whether the two go by one [`Options::on_connect`].
    ///
    /// ```
    /// use forklite::{Db, NotCompared, Options};
    ///
    /// let db = Db::new(Options::default())?;
    /// let make = "CREATE TABLE t(v); CREATE VIRTUAL TABLE found USING fts5(words);";
    /// let (_, base) = db.head().apply(|tx| tx.execute_batch(make))?;
    /// let (_, next) = base.apply(|tx| tx.execute("INSERT INTO t VALUES (1)", []))?;
    ///
    /// let coverage = base.diff_coverage(&next)?;
    /// let of = |name| coverage.tables.iter().find(|table| table.name == name);
    /// assert_eq!(of("t").unwrap().not_compared, None);
    /// assert_eq!(of("found").unwrap().not_compared, Some(NotCompared::Virtual));
    /// # Ok::<(), forklite::Error>(())
    /// ```
    pub fn diff_coverage(&self, other: &Snapshot) -> Result<DiffCoverage, Error> {
        let clock = self.clock_with(other);
        let same_on_connect = self.has_the_hook_of(other);
        let coverage =
            self.beside(other, &clock, |conn| diff::cover(conn, &clock, same_on_connect))?;
        let one_image =
            || DiffCoverage { same_image: true, same_on_connect, ..DiffCoverage::default() };
        Ok(coverage.unwrap_or_else(one_image))
    }

    /// Whether the databases of the two have one `on_connect` or none. One
    /// database has the hook it has, so it needs no case of its own.
    fn has_the_hook_of(&self, other: &Snapshot) -> bool {
        match (&self.shared.opts.on_connect, &other.shared.opts.on_connect) {
            (Some(first), Some(second)) => Arc::ptr_eq(first, second),
            (None, None) => true,
            _ => false,
        }
    }

    /// What `ask` answers on a connection of its own that has this snapshot
    /// and `other` attached, until `clock` is up. `None` when the two are one
    /// image: nothing is opened then.
    fn beside<T>(
        &self,
        other: &Snapshot,
        clock: &Clock,
        ask: impl FnOnce(&Connection) -> rusqlite::Result<T>,
    ) -> Result<Option<T>, Error> {
        self.beside_as_opened(other, clock, |conn, _| ask(conn))
    }

    /// [`Snapshot::beside`] for a question that is also told whether the
    /// first database of the connection is this snapshot as it was: the
    /// caller's `on_connect` wrote nothing to it and left no transaction
    /// open and no statement running, in which what it wrote would be in
    /// the cache alone.
    fn beside_as_opened<T>(
        &self,
        other: &Snapshot,
        clock: &Clock,
        ask: impl FnOnce(&Connection, bool) -> rusqlite::Result<T>,
    ) -> Result<Option<T>, Error> {
        if self.table.size() == other.table.size() && self.table.shares_every_page(&other.table) {
            return Ok(None);
        }
        // The walk of the two trees is not stopped, and its time counts.
        clock.check()?;
        let (conn, first, _) = open_connection(
            self.table.clone(),
            &self.shared.opts,
            Policy::Trusted,
            None,
            Some(clock),
        )?;
        // The three things `Lease::is_reusable` asks of a connection: a
        // statement the hook left running is no transaction, and has what it
        // wrote in the cache as well.
        let as_it_was = conn.is_autocommit() && !conn.is_busy() && first.is_unlocked() && {
            let opened = first.table.lock();
            opened.size() == self.table.size() && opened.shares_every_page(&self.table)
        };
        other.compared_on(&conn, clock, |conn| ask(conn, as_it_was)).map(Some)
    }

    /// The part of a diff that comes after the caller's `on_connect`, on
    /// `conn`, which is open on the first snapshot. This one is the second.
    fn compared_on<T>(
        &self,
        conn: &Connection,
        clock: &Clock,
        ask: impl FnOnce(&Connection) -> rusqlite::Result<T>,
    ) -> Result<T, Error> {
        // SQLite forgets an interrupt that comes while no statement runs, as
        // between two of the many here. This one runs until the answer is
        // there, and reads nothing. The next statement then ends at once, and
        // after the last of them this one does.
        let mut running = conn.prepare("SELECT 1")?;
        let mut running = running.query([])?;
        running.next()?;
        // The second snapshot is a file of its own under a name that the
        // attach takes, as the open of a connection takes its name.
        let (id, name) = vfs::publish(ForkFile::new(self.table.clone()));
        let attached = conn.execute(&format!("ATTACH DATABASE ?1 AS {}", diff::SECOND), [&name]);
        vfs::unpublish(id);
        // An attach that was stopped says it was unable to open the database,
        // and gives a name nobody outside knows.
        attached.map_err(|why| match why.sqlite_error_code() {
            Some(ffi::ErrorCode::OperationInterrupted) => deadline::interrupted(),
            _ => why,
        })?;
        // Nothing here writes; this makes it a property of the connection.
        conn.execute_batch("PRAGMA query_only=ON")?;
        let answer = ask(conn);
        // After the last row, or where there was none to ask before. Also
        // after a refusal: the module of a virtual table can run a statement
        // of its own, and give one that was stopped there as SQLITE_ERROR.
        if answer.as_ref().err().is_none_or(diff::refuses) {
            running.next()?;
            clock.check()?;
        }
        Ok(answer?)
    }

    /// True when both snapshots are the same version, whichever [`Db`] each
    /// is a snapshot of. Equal bytes are not enough: two imports of one image
    /// are two versions.
    pub fn ptr_eq(&self, other: &Snapshot) -> bool {
        self.table.ptr_eq(&other.table)
    }

    /// A mark of this version, which does not keep it: two marks are equal
    /// exactly where [`Snapshot::ptr_eq`] is true of the snapshots they were
    /// made of, and that stays so when those are gone. O(1).
    ///
    /// For the Python package. Not part of the stable API.
    #[doc(hidden)]
    pub fn mark(&self) -> page_table::VersionMark {
        self.table.mark()
    }

    /// Database size in 4 KiB units. O(1): it is read from the size of the
    /// database.
    pub fn page_count(&self) -> u64 {
        self.table.page_count()
    }

    /// Database size in bytes, the length of what
    /// [`Snapshot::export_bytes`] returns: zero for a database nothing was
    /// written to yet. O(1).
    ///
    /// A database SQLite wrote is as long as its pages, `PRAGMA page_count`
    /// times `PRAGMA page_size`. An imported image can be longer, and can
    /// end inside its last page when its header has no count of pages that
    /// SQLite goes by. What counts here is the bytes there are. A snapshot of
    /// what was written to an image is a number of whole pages.
    ///
    /// ```
    /// use forklite::{Db, Options};
    ///
    /// let empty = Db::new(Options::default())?.head();
    /// assert_eq!((empty.size_bytes(), empty.sqlite_page_size()?), (0, None));
    ///
    /// // A page size other than that of the library, chosen before the first write.
    /// let fork = empty.fork()?;
    /// fork.conn().execute_batch("PRAGMA page_size = 1024; CREATE TABLE t(v)")?;
    /// let small = fork.into_snapshot()?;
    /// assert_eq!(small.sqlite_page_size()?, Some(1024));
    /// assert_eq!(small.size_bytes(), small.export_bytes().len() as u64);
    /// # Ok::<(), forklite::Error>(())
    /// ```
    pub fn size_bytes(&self) -> u64 {
        self.table.size()
    }

    /// The size in bytes SQLite gave a page of this database, read from the
    /// header: a power of two from 512 to 65,536, and `None` for a database
    /// nothing was written to yet, which has no header. O(1).
    ///
    /// The library keeps every database in units of 4 KiB, whatever this
    /// says, and [`Snapshot::page_count`] counts those.
    ///
    /// Fails with [`Error::InvalidImage`] when the header gives a size that
    /// is none SQLite takes, and SQLite then reads nothing from the
    /// database. A damaged image that was imported can have such a header.
    pub fn sqlite_page_size(&self) -> Result<Option<u32>, Error> {
        if self.table.size() == 0 {
            return Ok(None);
        }
        // Both bytes are there: an import refuses an image of fewer than
        // 100, and SQLite writes whole pages.
        let mut bytes = [0; 2];
        self.table.read_at(PAGE_SIZE_OFFSET, &mut bytes);
        match page_size_in_header(bytes) {
            Some(size) => Ok(Some(size)),
            None => Err(Error::InvalidImage("the header gives no page size that SQLite takes")),
        }
    }

    /// How many 4 KiB pages of this snapshot `other` does not share: those
    /// written since the two were one version, and all of them when they
    /// never were. A page that only `other` has, because this database is
    /// shorter, is not a page of this snapshot and is not counted.
    ///
    /// It says what was copied and not what differs: a page written back to
    /// the bytes it had can be counted. No page is read, and the cost
    /// follows what the two do not share, not the size of the database.
    ///
    /// ```
    /// use forklite::{Db, Options};
    ///
    /// let db = Db::new(Options::default())?;
    /// let (_, base) = db.head().apply(|tx| {
    ///     tx.execute_batch(
    ///         "CREATE TABLE t(id INTEGER PRIMARY KEY, v);
    ///          WITH c(x) AS (SELECT 1 UNION ALL SELECT x + 1 FROM c WHERE x < 10000)
    ///          INSERT INTO t SELECT x, 'value' FROM c;",
    ///     )
    /// })?;
    /// let (_, next) = base.apply(|tx| tx.execute("UPDATE t SET v = 'other' WHERE id = 7", []))?;
    /// assert_eq!(base.pages_not_shared_with(&base), 0);
    /// // The branch copied the page of the row and that of the header.
    /// assert_eq!(next.pages_not_shared_with(&base), 2);
    /// assert!(next.page_count() > 20);
    /// # Ok::<(), forklite::Error>(())
    /// ```
    pub fn pages_not_shared_with(&self, other: &Snapshot) -> u64 {
        self.table.count_pages_not_shared_with(&other.table)
    }

    /// The database as a SQLite file image.
    pub fn export_bytes(&self) -> Vec<u8> {
        self.table.to_bytes()
    }

    /// Writes the database to a regular SQLite file, which then holds the
    /// bytes [`Snapshot::export_bytes`] returns.
    ///
    /// The bytes are copied to the file 256 KiB at a time, so the call holds
    /// a buffer of that size at most and no second copy of the database.
    ///
    /// Three things a caller may want of an export are not the same:
    ///
    /// - **It is asked for.** A file is written when this is called and at no
    ///   other time. A version nobody exported is gone when the process ends.
    /// - **It is atomic.** What is at `path` is replaced whole or not at all.
    ///   The bytes go to a new file in the same directory, which is then
    ///   renamed to `path`. Whoever reads `path` meanwhile reads the old
    ///   file or the new one. After an error the old one is as it was, and
    ///   if the process is killed one of the two is there, whole.
    /// - **It is not promised to be durable.** The bytes are synced to the
    ///   disk before the rename, and on Unix the directory after it, but
    ///   after a loss of power the export may not have happened.
    ///
    /// The directory must let the process make a file in it and delete it, and
    /// have room for the old file and the new one. On Windows a directory that
    /// lets files be made and not deleted is refused before anything is
    /// written. On Unix the system says so only at the rename: the call then
    /// fails, and leaves a file that is empty. It does the same on macOS when
    /// the access list of the old file denies deleting it, as an entry
    /// `everyone deny delete` does to all but root. A file there that is named
    /// `fork<four digits>.tmp` is one of those, or is left of a process that
    /// was killed, or on Windows of an export that failed while another
    /// program had it open. It can be deleted, with such an entry after
    /// `chmod -N`.
    ///
    /// # What is refused
    ///
    /// The call fails, and what is there stays, when `path` is
    ///
    /// - a symbolic link, or on Windows a junction. Only the last component
    ///   of the path is looked at. This is a rule about what is replaced, and
    ///   no defence against a program that puts a link there meanwhile;
    /// - a directory, a device, a pipe or a socket, or a path that ends as
    ///   that of a directory does, in a separator;
    /// - a file this process may not write, one marked read-only included,
    ///   nor on Windows or macOS delete, or in a sticky directory such as
    ///   `/tmp` a file of another user;
    /// - on Windows, a file with a `~` in its name, such as `app.db~`, on a
    ///   volume that does not tell the names of its files. It could be the
    ///   short name of another;
    /// - a name with a `-wal` file beside it, or a `-journal` file that is
    ///   not empty, which SQLite could apply to the new file. If nothing has
    ///   the old database open, read it once with SQLite, which applies them
    ///   to it, and delete what is still there, such as the journal that
    ///   `journal_mode=PERSIST` keeps;
    /// - a single file mounted into a container, or on Windows an alternate
    ///   stream of a file. The system does not rename over these. Mount the
    ///   directory, or write what [`export_bytes`](Snapshot::export_bytes)
    ///   returns.
    ///
    /// Every export to a volume that cannot sync a file fails, as one without
    /// `F_FULLFSYNC` on macOS or without `fsync` on Linux.
    ///
    /// # What the new file is
    ///
    /// Another file than the one that was there. A second name of the old
    /// one, a hard link, keeps the old contents. On Windows the file keeps
    /// the name it has in its directory, if `path` gives it in other letters
    /// or by its short name.
    ///
    /// On Unix the new file has the mode of the old one, and its owner and
    /// group where the process may give them. Where it may not give the
    /// group, the group gets no access, and the others get no more than the
    /// group had. Where it may give the owner and not set the mode after
    /// that, as with `CAP_CHOWN` and without `CAP_FOWNER`, the call fails.
    ///
    /// On Linux, macOS and Windows the new file has the access list of the
    /// old one too, entry for entry, before anything is written to it. If the
    /// list cannot be read or set, the call fails. On Linux it also fails for
    /// a file on a server, over NFS or SMB, whose list the server does not
    /// give the new file by itself. On macOS it also fails if the directory
    /// gives new files entries, unless they are the whole list of the old
    /// file. **On any other system, such as FreeBSD, the list is lost**, and
    /// nothing says so. The group of the file may then read what the list
    /// kept from it. To keep a database private with a list there, set it on
    /// a directory and keep the database in that.
    ///
    /// The rest is that of any file the process makes in the directory: on
    /// Unix other attributes, such as the label of SELinux; on Windows the
    /// owner, who may change the list, what is recorded of its use, the
    /// integrity label, and attributes such as hidden or encrypted. The
    /// alternate streams of the old file are lost.
    ///
    /// # When something else has the file open
    ///
    /// Do not replace a database that another connection or process has
    /// open. The journal and the log are looked for before the export is
    /// written and again before the rename, but an open connection need not
    /// have one, or makes it later.
    ///
    /// On Unix the call then succeeds, and the other connection still has the
    /// old file, which no longer has a name. With a rollback journal on disk
    /// its next write fails with `SQLITE_READONLY_DBMOVED`. With
    /// `journal_mode=MEMORY` or `OFF`, or if it began to write after the last
    /// look, **its commits succeed and are lost without an error**. In WAL
    /// mode they go to `<path>-wal`, which SQLite then applies to the new
    /// file. A connection of this process can also lose its locks on the old
    /// file, even if the call fails, because the call opens and closes it.
    ///
    /// On Windows the call fails unless the file was opened to be shared for
    /// writing and for deletion, which SQLite does not do. There, too,
    /// opening `path` or exporting to it at the moment another export
    /// replaces it can fail, and succeeds when it is tried again. An export
    /// that each time it looks finds no file there for that reason gives the
    /// new one the list of its directory; this was never seen.
    pub fn export_file(&self, path: impl AsRef<Path>) -> Result<(), Error> {
        Ok(replace::replace(path.as_ref(), |file| write_pieces(&self.table, file))?)
    }
}

/// How much of a database goes to a file in one write, which is a call to
/// the system. Where it was measured, a write for every page took four times
/// as long as this, and larger pieces gained a few percent.
const PIECE: usize = 64 * PAGE_SIZE;

/// Writes the bytes of `table` to `out`, a [`PIECE`] at a time, up to the
/// first write that fails.
fn write_pieces(table: &PageTable, out: &mut impl Write) -> io::Result<()> {
    let size = table.size();
    // A database smaller than a piece needs a buffer of its size.
    let mut piece = vec![0; usize::try_from(size).unwrap_or(PIECE).min(PIECE)];
    for at in (0..size).step_by(PIECE) {
        // Fewer bytes than a piece only at the end of the database.
        let held = table.read_at(at, &mut piece);
        out.write_all(&piece[..held])?;
    }
    Ok(())
}

/// A transaction open on a private copy of a snapshot, from
/// [`Snapshot::begin`]. [`OpenTransaction::commit`] gives what the copy
/// holds as a snapshot; [`OpenTransaction::rollback`] keeps nothing, and so
/// does dropping the transaction. Either way the transaction has ended, and
/// its connection went through the check every pooled connection goes
/// through before it is used again.
///
/// Both take the transaction, so one that has ended cannot be used:
///
/// ```compile_fail,E0382
/// use forklite::{Db, Options};
///
/// let db = Db::new(Options::default())?;
/// let tx = db.head().begin()?;
/// # let mut tx = tx; // so that the move is the one thing wrong here
/// tx.commit()?;
/// tx.commit()?;
/// # Ok::<(), forklite::Error>(())
/// ```
pub struct OpenTransaction {
    /// The connection the transaction is open on. It is there until the
    /// transaction is committed or dropped, and both end the value.
    lease: Option<Lease>,
    /// The schema id of the snapshot the transaction began on.
    base: SchemaId,
    shared: Arc<Shared>,
}

impl OpenTransaction {
    fn lease(&self) -> &Lease {
        match &self.lease {
            Some(lease) => lease,
            None => unreachable!("only `commit` and `drop` take it, and nothing is called after"),
        }
    }

    /// The connection the transaction is open on. SQL that ends the
    /// transaction, `COMMIT` for one, leaves nothing for
    /// [`OpenTransaction::commit`], which then fails.
    pub fn conn(&self) -> &Connection {
        &self.lease().conn
    }

    /// Whether the transaction was rolled back once a statement that writes
    /// had begun in it, for one that failed or by a `ROLLBACK`, so that a
    /// commit can only fail.
    pub fn was_rolled_back(&self) -> bool {
        self.lease().lost_writes(self.shared.opts.policy)
    }

    /// Commits, and returns what the copy holds as a snapshot. The
    /// transaction has ended whatever the answer, and nothing is kept when
    /// the answer is an error.
    pub fn commit(mut self) -> Result<Snapshot, Error> {
        let Some(mut lease) = self.lease.take() else {
            unreachable!("only this call and `drop` take it, and each comes once")
        };
        let committed = {
            let _probe = probe::span(Phase::Commit);
            lease.own.speak(|| lease.conn.execute_batch("COMMIT"))
        };
        let outcome = match committed {
            Ok(()) => lease.freeze(self.base, &self.shared),
            Err(e) => Err(Error::Sqlite(e)),
        };
        // A commit that failed can leave the transaction open.
        self.shared.release(lease);
        outcome
    }

    /// Rolls back and keeps nothing, as dropping the transaction does.
    pub fn rollback(self) {}
}

impl Drop for OpenTransaction {
    fn drop(&mut self) {
        if let Some(lease) = self.lease.take() {
            self.shared.release(lease);
        }
    }
}

impl fmt::Debug for OpenTransaction {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        f.debug_struct("OpenTransaction").finish_non_exhaustive()
    }
}

/// A writable private copy of a snapshot, with its own SQLite connection.
/// Dropping it discards its changes.
pub struct Fork {
    // Declared first so the connection closes before the file is released.
    conn: Connection,
    file: Arc<ForkFile>,
    /// The snapshot the fork was made of, where it is an image `file` was
    /// given another length than: see [`to_open`].
    part: Option<Box<PartImage>>,
    shared: Arc<Shared>,
    id: ForkId,
    /// Schema cookie and schema id as of the last snapshot taken.
    schema: Cell<(u32, SchemaId)>,
    /// Whether the schema with that id has a virtual table, once a snapshot
    /// was taken of it.
    virtual_tables: Cell<Option<bool>>,
}

impl Fork {
    /// The fork's identifier, unique among the forks open in the process.
    pub fn id(&self) -> ForkId {
        self.id
    }

    /// The fork's SQLite connection.
    pub fn conn(&self) -> &Connection {
        &self.conn
    }

    /// Mutable access, needed for `Connection::transaction`.
    ///
    /// The connection must keep the fork as its `main` database.
    /// `Connection::deserialize` puts an in-memory database in its place:
    /// the connection then reads and writes that one, and
    /// [`Fork::snapshot`] fails with [`Error::MainReplaced`]. The backup
    /// API, with this connection as the destination, copies a database into
    /// the fork, if that database is not in WAL mode.
    pub fn conn_mut(&mut self) -> &mut Connection {
        &mut self.conn
    }

    /// Freezes the committed state of this fork. Fails while a write
    /// transaction is in progress, and when the `main` database of the
    /// connection is no longer the fork ([`Error::MainReplaced`]).
    ///
    /// Fails with [`Error::InvalidImage`] too, when the header of the
    /// database shows that nothing could open the snapshot. The fork itself
    /// then reads nothing either. Five things are known to leave it so:
    ///
    /// - A transaction that is rolled back after `PRAGMA journal_mode=OFF`,
    ///   in a database nothing was written to before, when it was larger than
    ///   the page cache. Discard the fork.
    /// - `PRAGMA journal_mode=WAL` after `PRAGMA locking_mode=EXCLUSIVE`.
    ///   `PRAGMA journal_mode=MEMORY` on the same fork takes it back, with
    ///   its rows. `DELETE` fails: it wants a file for the journal, and a
    ///   fork has none.
    /// - The backup API with a source in WAL mode, which copies the mode as
    ///   well. No journal mode set on the fork takes that back. Run `PRAGMA
    ///   journal_mode=DELETE` on the source and copy it into a new fork.
    /// - A commit that is refused part way, with `PRAGMA journal_mode=OFF`,
    ///   when the header was written and pages it counts were not. A page
    ///   quota refuses writes, and a fork has none: this is known of
    ///   [`Snapshot::apply`] and of a transaction that was handed out, and
    ///   what they wrote is lost.
    /// - An image whose header counts too many pages, where SQLite did not go
    ///   by the count because it was not written with the last change. A
    ///   write puts it right. If that write is the first of a transaction
    ///   that a `SAVEPOINT` began, and `ROLLBACK TO` that savepoint takes it
    ///   back, the wrong count is there again, and the commit makes it one
    ///   that SQLite goes by. It does the same to a file on a disk. `VACUUM`
    ///   on the same fork puts the count right and keeps the rows, and a
    ///   transaction that `BEGIN` began has no such end.
    ///
    /// **Other damage of `journal_mode=OFF` is not noticed.** SQLite does
    /// not say what is in a database after a rollback without a journal, of
    /// a transaction or of one statement that failed, or after a commit that
    /// was refused. Where the header can be read and the file is as long as
    /// it says, the snapshot is made, with some of what was undone in it,
    /// without some of what was not, or with damaged tables or a damaged
    /// schema, of which SQLite then reads nothing. `PRAGMA integrity_check`
    /// can also say `ok` of such a database.
    ///
    /// O(1), but for a look at the schema: a fork that does not know yet
    /// whether its schema has a virtual table reads the rows of
    /// `sqlite_schema` to see. It does so at most once for each schema it
    /// has, and not at all for the one that the last fork of the database
    /// that looked found to have none. The statement runs on [`Fork::conn`]:
    /// an authorizer set there is asked about it, and if it refuses, the
    /// schema counts as one with a virtual table.
    pub fn snapshot(&self) -> Result<Snapshot, Error> {
        let opts = &self.shared.opts;
        // The table frozen below is what the fork's file holds. A connection
        // whose `main` was replaced reads and writes somewhere else, and the
        // snapshot would be a state the caller no longer sees.
        if raw::main_file_id(&self.conn) != Some(self.id.0) {
            return Err(Error::MainReplaced);
        }
        if !opts.has(Fault::FreezeInTransaction)
            && self.conn.transaction_state(None::<&str>)? == TransactionState::Write
        {
            return Err(Error::TransactionOpen);
        }
        let mut table = frozen(&self.file, self.part.as_deref())?;
        let (known_cookie, mut schema_id) = self.schema.get();
        let cookie = schema_cookie(&table);
        let identity = opts.experiment().schema_identity;
        if cookie != known_cookie {
            schema_id = match identity {
                SchemaIdentity::Lineage | SchemaIdentity::LineageReload
                    if opts.has(Fault::ForkKeepsSchemaId) =>
                {
                    schema_id
                }
                SchemaIdentity::Lineage | SchemaIdentity::LineageReload => SchemaId::fresh(),
                SchemaIdentity::CookieOnly | SchemaIdentity::AlwaysReload => schema_id,
                SchemaIdentity::ContentHash => schema_hash(&self.conn)?,
                _ => SchemaId::of_cookie(fresh_unique_cookie()),
            };
            self.schema.set((cookie, schema_id));
            self.virtual_tables.set(None);
        } else if identity.is_by_lineage() {
            let virtual_tables = self
                .virtual_tables
                .get()
                .unwrap_or_else(|| self.shared.has_virtual_table(schema_id, &self.conn));
            self.virtual_tables.set(Some(virtual_tables));
            // Every time, and not only when the fork changed. The change
            // counter does not say: the caller may have set the exclusive
            // locking mode, which increments it once.
            if virtual_tables {
                schema_id = SchemaId::fresh();
                self.schema.set((cookie, schema_id));
            }
        }
        if identity.rewrites_cookie() && SchemaId::of_cookie(cookie) != schema_id {
            // The fork's own file keeps the cookie SQLite wrote; the
            // snapshot carries the unique one.
            table
                .write_at(SCHEMA_COOKIE_OFFSET, &schema_id.cookie_bytes())
                .map_err(|_| Error::TooLarge)?;
        }
        Ok(Snapshot { table, schema_id, shared: self.shared.clone() })
    }

    /// Like [`Fork::snapshot`], then closes the fork.
    pub fn into_snapshot(self) -> Result<Snapshot, Error> {
        self.snapshot()
    }

    /// Shorthand for `self.snapshot()?.fork()`.
    pub fn fork(&self) -> Result<Fork, Error> {
        self.snapshot()?.fork()
    }

    /// Drops the fork and everything only it changed.
    pub fn discard(self) {}

    /// How much of the database this fork owns alone. Walks the part of the
    /// page tree the fork does not share, so the cost grows with how much
    /// the fork has changed.
    pub fn stats(&self) -> ForkStats {
        let stats = self.file.table.lock().stats();
        ForkStats {
            unique_pages: stats.unique_pages,
            unique_nodes: stats.unique_nodes,
            total_pages: stats.total_pages,
        }
    }
}

impl Drop for Fork {
    fn drop(&mut self) {
        LIVE_FORKS.fetch_sub(1, Ordering::Relaxed);
    }
}

#[cfg(test)]
mod tests {
    use rusqlite::hooks::AuthAction;
    use rusqlite::limits::Limit;

    use super::*;

    /// Takes what is written, at most `most` bytes in one call, and refuses
    /// the call numbered `refused` and no other.
    struct Sink {
        taken: Vec<u8>,
        most: usize,
        calls: usize,
        refused: usize,
    }

    impl Write for Sink {
        fn write(&mut self, bytes: &[u8]) -> io::Result<usize> {
            let call = self.calls;
            self.calls = call.saturating_add(1);
            if call == self.refused {
                return Err(io::Error::other("refused"));
            }
            let some = &bytes[..bytes.len().min(self.most)];
            self.taken.extend_from_slice(some);
            Ok(some.len())
        }

        fn flush(&mut self) -> io::Result<()> {
            Ok(())
        }
    }

    fn empty() -> Fork {
        Db::new(Options::default()).unwrap().fork().unwrap()
    }

    /// A database with every kind of object that is not a virtual table, as
    /// SQLite itself writes them.
    fn plain() -> Fork {
        let fork = empty();
        fork.conn
            .execute_batch(
                "CREATE TABLE t(a PRIMARY KEY, b AS (a), c UNIQUE) WITHOUT ROWID;
             create table if not exists \"a b\"(id integer primary key autoincrement, v);
             CREATE TABLE c AS SELECT 1 AS x;
             CREATE TABLE main.s(x INT) STRICT;
             create index i on t(b);
             create unique index u on \"a b\"(v) where v > 0;
             create view w as select * from t;
             create trigger g after insert on c begin select 1; end;
             ALTER TABLE c RENAME TO d;
             ALTER TABLE d ADD COLUMN y;
             ANALYZE;",
            )
            .unwrap();
        fork
    }

    /// The image a lease was bound to has the pages of the snapshot, so it
    /// goes when the lease does no work.
    #[test]
    #[cfg_attr(miri, ignore = "calls into SQLite, which Miri cannot run")]
    fn an_idle_connection_holds_no_image_that_ended_inside_a_page() {
        let mut image = plain().into_snapshot().unwrap().export_bytes();
        image[28..32].fill(0);
        image.pop();
        let db = Db::import_bytes(&image, Options::default()).unwrap();
        let shared = &db.inner.shared;
        let lease = shared.checkout(&db.head()).unwrap();
        assert!(lease.part.as_ref().is_some_and(|part| part.image.ptr_eq(&db.head().table)));
        shared.checkin(lease);
        // Once more, with the connection the pool has now.
        assert_eq!(db.head().apply(|_| Ok(())).unwrap().1.export_bytes(), image);
        let idle = shared.pool.idle.lock();
        assert_eq!(idle.len(), 1);
        assert!(idle.iter().all(|lease| lease.part.is_none()));
    }

    #[test]
    #[cfg_attr(miri, ignore = "calls into SQLite, which Miri cannot run")]
    fn a_virtual_table_is_told_from_everything_sqlite_writes() {
        let conn = &plain().conn;
        assert!(!has_virtual_table(conn));
        for module in ["fts5(a)", "fts4(a)", "rtree(id, low, high)"] {
            conn.execute_batch(&format!("CREATE VIRTUAL TABLE m USING {module};")).unwrap();
            assert!(has_virtual_table(conn), "{module}");
            conn.execute_batch("DROP TABLE m;").unwrap();
            assert!(!has_virtual_table(conn), "{module}, dropped");
        }
        assert!(has_virtual_table(&empty().conn), "nothing to see");
    }

    #[test]
    #[cfg_attr(miri, ignore = "calls into SQLite, which Miri cannot run")]
    fn a_row_that_is_not_plainly_something_else_counts_as_a_virtual_table() {
        for odd in [
            "sql = NULL",
            "sql = 'create table d(x, y)'",
            "sql = 'CREATE/**/VIRTUAL TABLE d USING fts5(x)'",
            "sql = CAST(sql AS BLOB)",
            "type = NULL",
            "type = 'TABLE'",
            "type = 'view'",
            "type = 'index', sql = 'CREATE VIRTUAL TABLE d USING fts5(x)'",
        ] {
            let conn = &plain().conn;
            conn.execute_batch(&format!(
                "PRAGMA writable_schema = ON; UPDATE sqlite_schema SET {odd} WHERE name = 'd';"
            ))
            .unwrap();
            assert!(has_virtual_table(conn), "{odd}");
        }
    }

    /// What `on_connect` can leave on a connection holds for the library's
    /// question too. The question names no function, so none can be put in
    /// the place of one, and what an authorizer or a limit takes from the
    /// answer makes it a yes.
    #[test]
    #[cfg_attr(miri, ignore = "calls into SQLite, which Miri cannot run")]
    fn what_is_hidden_or_refused_counts_as_a_virtual_table() {
        let conn = &mut plain().conn;
        let asked = Arc::new(Mutex::new(Vec::new()));
        let notes = asked.clone();
        conn.authorizer(Some(move |question: AuthContext<'_>| {
            if let AuthAction::Function { function_name } = question.action {
                notes.lock().push(function_name.to_owned());
            }
            Authorization::Allow
        }))
        .unwrap();
        assert!(!has_virtual_table(conn));
        assert_eq!(*asked.lock(), Vec::<String>::new(), "functions a hook can replace");

        type Hides = fn(&AuthAction<'_>) -> bool;
        let hidden: [(&str, Hides); 4] = [
            ("the rows", |action| matches!(action, AuthAction::Select)),
            ("every column", |action| matches!(action, AuthAction::Read { .. })),
            ("the type", |action| matches!(action, AuthAction::Read { column_name: "type", .. })),
            ("the statement", |action| {
                matches!(action, AuthAction::Read { column_name: "sql", .. })
            }),
        ];
        for (what, hides) in hidden {
            for answer in [Authorization::Ignore, Authorization::Deny] {
                conn.authorizer(Some(move |question: AuthContext<'_>| {
                    if hides(&question.action) { answer } else { Authorization::Allow }
                }))
                .unwrap();
                assert!(has_virtual_table(conn), "{what}: {answer:?}");
            }
        }
        conn.authorizer(None::<fn(AuthContext<'_>) -> Authorization>).unwrap();
        assert!(!has_virtual_table(conn));

        // A row longer than the limit of the connection is an error.
        conn.set_limit(Limit::SQLITE_LIMIT_LENGTH, 40).unwrap();
        assert!(has_virtual_table(conn), "a limit");
    }

    /// Three pieces and a little of a fourth, no two of them alike.
    fn image() -> Vec<u8> {
        const LEN: usize = 3 * PIECE + 5;
        let mut image = vec![0; LEN];
        for (piece, mark) in image.chunks_mut(PIECE).zip(1u8..) {
            piece.fill(mark);
        }
        image
    }

    /// The writes after the one that fails would succeed here, so an error
    /// that is not handed on leaves a gap that nothing else tells of.
    #[test]
    fn the_first_write_that_fails_ends_the_copy_with_its_error() {
        let image = image();
        let table = PageTable::from_bytes(&image).unwrap();
        for refused in 0..4 {
            let mut sink = Sink { taken: Vec::new(), most: usize::MAX, calls: 0, refused };
            let error = write_pieces(&table, &mut sink).expect_err("a write was refused");
            assert_eq!(error.to_string(), "refused");
            assert_eq!(sink.calls, refused + 1, "written to after the refusal");
            assert!(sink.taken == image[..refused * PIECE], "other bytes before write {refused}");
        }
    }

    /// A write may take fewer bytes than it is given and say so.
    #[test]
    fn a_writer_that_takes_few_bytes_at_a_time_gets_them_all() {
        let image = image();
        let table = PageTable::from_bytes(&image).unwrap();
        let mut sink = Sink { taken: Vec::new(), most: 10_000, calls: 0, refused: usize::MAX };
        write_pieces(&table, &mut sink).unwrap();
        assert_eq!(sink.taken.len(), image.len());
        assert!(sink.taken == image, "other bytes than the image");
    }

    /// At lengths around one part, around sixteen of the smallest, and past
    /// that, where the parts are larger. No two words of the image are alike,
    /// but for pages of zeros: one inside each of the smallest parts and one on
    /// either side of its edge. They are pages of the tree as any other. The
    /// tree is the same where a shrink moves the buffer, which happens once.
    #[test]
    #[cfg_attr(miri, ignore = "many bytes for Miri, and nothing of it is `unsafe`")]
    fn a_table_built_from_the_end_is_the_one_built_from_the_start() {
        let mut whole: Vec<u8> = (0u32..).flat_map(u32::to_le_bytes).take(33 * PART).collect();
        for part in whole.chunks_mut(PART) {
            for page in [0, 100, 255] {
                part[page * PAGE_SIZE..][..PAGE_SIZE].fill(0);
            }
        }
        let around = [PART, 16 * PART];
        let lengths = around.iter().flat_map(|&n| [n - 1, n, n + 1, n + PAGE_SIZE, 2 * n + 4097]);
        for len in [0, 1, 100, PAGE_SIZE, PAGE_SIZE + 1].into_iter().chain(lengths) {
            let image = &whole[..len];
            let forward = PageTable::from_bytes(image).unwrap();
            let in_place = table_from(image.to_vec(), Vec::shrink_to_fit).unwrap();
            let mut copies = 0;
            let copied = table_from(image.to_vec(), |left| {
                copies += 1;
                *left = left.to_vec();
            });
            for table in [in_place, copied.unwrap()] {
                assert_eq!(table.size(), forward.size());
                assert_eq!(table.stats(), forward.stats(), "another tree for {len} bytes");
                assert!(table.to_bytes() == image, "other bytes than the {len} of the image");
            }
            assert!(copies <= 1, "{len} bytes were copied {copies} times");
        }
    }

    /// Two snapshots of a database whose diff finds its time up as soon as it
    /// has opened its connection: the hook that runs there moves the clock,
    /// which is given to the diff.
    fn two_with_the_time_up_once_open(first: &str, second: &str) -> (Snapshot, Snapshot, Clock) {
        let clock = Clock::started(None);
        let moved = clock.clone();
        let hook = move |_: &Connection| -> rusqlite::Result<()> {
            moved.set(Duration::ZERO);
            Ok(())
        };
        let db =
            Db::new(Options { on_connect: Some(Arc::new(hook)), ..Options::default() }).unwrap();
        let fork = db.fork().unwrap();
        fork.conn().execute_batch(first).unwrap();
        let before = fork.snapshot().unwrap();
        fork.conn().execute_batch(second).unwrap();
        let after = fork.into_snapshot().unwrap();
        // Every connection the database opened until now had the hook too.
        clock.set(Duration::from_secs(3600));
        (before, after, clock)
    }

    fn is_interrupted<T>(result: &Result<T, Error>) -> bool {
        matches!(result, Err(Error::Sqlite(why))
            if why.sqlite_error_code() == Some(ffi::ErrorCode::OperationInterrupted))
    }

    /// The attach reads the whole schema of the second snapshot. The last
    /// row of this one is damaged, so an attach that is not stopped fails
    /// with that.
    #[test]
    #[cfg_attr(miri, ignore = "calls into SQLite, which Miri cannot run")]
    fn a_diff_whose_time_is_up_is_stopped_in_its_attach() {
        let tables: String = (0..200).map(|i| format!("CREATE TABLE t{i}(a, b);")).collect();
        let (first, second, clock) = two_with_the_time_up_once_open(
            "CREATE TABLE t(v)",
            &format!(
                "{tables} CREATE VIEW w AS SELECT 1; PRAGMA writable_schema=ON;
                 UPDATE sqlite_schema SET sql = 'damaged' WHERE name = 'w'"
            ),
        );
        let alone = (first.table.stats(), second.table.stats());
        let stopped = first.held_diff(&second, &clock, None);
        assert!(is_interrupted(&stopped), "{stopped:?}");
        // And not that a database could not be opened.
        assert_eq!(stopped.unwrap_err().to_string(), "sqlite: interrupted");
        assert_eq!((first.table.stats(), second.table.stats()), alone, "something holds the pages");
        let damaged = first.held_diff(&second, &Clock::started(None), None).unwrap_err();
        assert!(damaged.to_string().contains("malformed database schema"), "{damaged}");
    }

    /// No table and no row of the schema comes after the opening here, and
    /// every statement is over before SQLite would ask for the time.
    #[test]
    #[cfg_attr(miri, ignore = "calls into SQLite, which Miri cannot run")]
    fn a_diff_does_not_give_an_answer_when_its_time_is_up() {
        let (first, second, clock) =
            two_with_the_time_up_once_open("PRAGMA user_version=1", "PRAGMA user_version=2");
        // With no time left after the walk nothing is opened: the hook, which
        // would move its clock, does not run.
        let up = Clock::started(Some(Duration::ZERO));
        assert!(is_interrupted(&first.held_diff(&second, &up, None)));
        assert!(!clock.is_up(), "a connection was opened");
        let late = first.held_diff(&second, &clock, None);
        assert!(is_interrupted(&late), "{late:?}");
        clock.set(Duration::from_secs(3600));
        let late = first.beside(&second, &clock, |conn| diff::summarize(conn, &Clock::new()));
        assert!(is_interrupted(&late), "{late:?}");
        assert!(first.held_diff(&second, &Clock::started(None), None).unwrap().is_empty());
    }

    /// The diff of two snapshots on a connection to which `leaves` did what
    /// a hook can do with the raw handle.
    fn diff_after(
        both: &(Snapshot, Snapshot),
        leaves: impl FnOnce(&mut Connection) -> rusqlite::Result<()>,
    ) -> Result<diff::Diff, Error> {
        let mut held = Held { clock: Clock::started(None), count: None };
        asked_after(both, leaves, |conn| {
            diff::compare(conn, &mut held, &mut diff::Narrow::by(None))
        })
    }

    /// What `ask` answers of them there.
    fn asked_after<T>(
        (first, second): &(Snapshot, Snapshot),
        leaves: impl FnOnce(&mut Connection) -> rusqlite::Result<()>,
        ask: impl FnOnce(&Connection) -> rusqlite::Result<T>,
    ) -> Result<T, Error> {
        let table = first.table.clone();
        let (mut conn, _file, _) =
            open_connection(table, &first.shared.opts, Policy::Trusted, None, None)?;
        leaves(&mut conn)?;
        second.compared_on(&conn, &Clock::started(None), ask)
    }

    /// A diff whose second snapshot has no table has nothing to ask of a list
    /// of them, and goes by none.
    #[test]
    #[cfg_attr(miri, ignore = "calls into SQLite, which Miri cannot run")]
    fn a_diff_with_no_table_to_read_does_not_ask_for_the_tables() {
        let unlisted = |second: &str| {
            let both = (snapshot_of("CREATE TABLE old(v)"), snapshot_of(second));
            diff_after(&both, |conn| {
                conn.authorizer(Some(|asked: AuthContext<'_>| match asked.action {
                    AuthAction::Pragma { pragma_name: "table_list", .. } => Authorization::Deny,
                    _ => Authorization::Allow,
                }))
            })
        };
        let diff = unlisted("CREATE VIEW w AS SELECT 1").unwrap();
        assert_eq!((diff.schema_removed.len(), diff.schema_added.len()), (1, 1));
        assert!(unlisted("CREATE TABLE new(v)").is_err());
    }

    /// SQLite passes over a pragma for which an authorizer answers `Ignore`,
    /// and the list a diff goes by then has no table. No diff then says that
    /// nothing differs.
    #[test]
    #[cfg_attr(miri, ignore = "calls into SQLite, which Miri cannot run")]
    fn a_diff_does_not_pass_over_tables_that_an_authorizer_hides_from_their_list() {
        let both = (
            snapshot_of("CREATE TABLE t(v); INSERT INTO t VALUES (1)"),
            snapshot_of("CREATE TABLE t(v); INSERT INTO t VALUES (2)"),
        );
        let hides = |conn: &mut Connection| {
            conn.authorizer(Some(|asked: AuthContext<'_>| match asked.action {
                AuthAction::Pragma { pragma_name: "table_list", .. } => Authorization::Ignore,
                _ => Authorization::Allow,
            }))
        };
        let failed = diff_after(&both, hides).unwrap_err().to_string();
        assert!(failed.contains("table t cannot be compared"), "{failed}");
        let ask = |conn: &Connection| diff::cover(conn, &Clock::started(None), true);
        let coverage = asked_after(&both, hides, ask).unwrap();
        assert_eq!(coverage.tables[0].not_compared, Some(diff::NotCompared::Unknown));
    }

    /// What `on_connect` left on the connection reaches the question which
    /// page is whose, as it reaches the diff. Where it keeps the answer away,
    /// or a part of it, every table is read, and with nothing in the way the
    /// tables that did not change are left alone.
    #[test]
    #[cfg_attr(miri, ignore = "calls into SQLite, which Miri cannot run")]
    fn a_diff_reads_every_table_where_the_connection_does_not_say_whose_a_page_is() {
        type Answer = fn(&AuthAction<'_>) -> Authorization;
        // The module asks the schema for the roots in a statement of its
        // own, after the two that ask for them here. One that is told of
        // none walks no tree, and says of no page that it is of a table.
        static ROOTS_ASKED: AtomicUsize = AtomicUsize::new(0);
        let hooks: [(&str, u64, Answer); 7] = [
            ("the root pages are hidden from the module", 0, |asked| match asked {
                AuthAction::Read { column_name: "rootpage", .. }
                    if ROOTS_ASKED.fetch_add(1, Ordering::Relaxed) >= 2 =>
                {
                    Authorization::Ignore
                }
                _ => Authorization::Allow,
            }),
            ("nothing is refused", 2, |_| Authorization::Allow),
            ("the root pages are refused", 0, |asked| match asked {
                AuthAction::Read { column_name: "rootpage", .. } => Authorization::Deny,
                _ => Authorization::Allow,
            }),
            ("the root pages are hidden", 0, |asked| match asked {
                AuthAction::Read { column_name: "rootpage", .. } => Authorization::Ignore,
                _ => Authorization::Allow,
            }),
            ("the table of pages is refused", 0, |asked| match asked {
                AuthAction::Read { table_name: "dbstat", .. } => Authorization::Deny,
                _ => Authorization::Allow,
            }),
            ("the pages are hidden", 0, |asked| match asked {
                AuthAction::Read { table_name: "dbstat", column_name: "pageno" } => {
                    Authorization::Ignore
                }
                _ => Authorization::Allow,
            }),
            ("the names of the trees are hidden", 0, |asked| match asked {
                AuthAction::Read { table_name: "dbstat", column_name: "name" } => {
                    Authorization::Ignore
                }
                _ => Authorization::Allow,
            }),
        ];
        let tables = "CREATE TABLE a(k INTEGER PRIMARY KEY, v);
             CREATE TABLE b(k INTEGER PRIMARY KEY, v);
             CREATE TABLE c(k INTEGER PRIMARY KEY, v) WITHOUT ROWID;
             WITH n(k) AS (SELECT 1 UNION ALL SELECT k + 1 FROM n WHERE k < 300)
             INSERT INTO a SELECT k, hex(zeroblob(300)) FROM n;
             INSERT INTO b SELECT * FROM a;
             INSERT INTO c SELECT * FROM a";
        let first = snapshot_of(tables);
        let second =
            first.apply(|tx| tx.execute("UPDATE b SET v = 1 WHERE k = 150", [])).unwrap().1;
        let whole = first.diff(&second).unwrap();
        assert_eq!(whole.tables.len(), 1);
        let changed = diff::Changed::between(&first.table, &second.table).unwrap();
        let both = (first, second);
        for (what, alone, answer) in hooks {
            let mut narrow = diff::Narrow::by(Some(&changed));
            let diff = asked_after(
                &both,
                |conn| conn.authorizer(Some(move |asked: AuthContext<'_>| answer(&asked.action))),
                |conn| {
                    let mut held = Held { clock: Clock::started(None), count: None };
                    diff::compare(conn, &mut held, &mut narrow)
                },
            );
            assert_eq!(diff.unwrap(), whole, "{what}");
            let read = (narrow.reading.tables_read, narrow.reading.tables_left_alone);
            assert_eq!(read, (3 - alone, alone), "{what}");
        }
    }

    /// SQLite asks the authorizer while it compiles, where most often no
    /// statement runs, and so forgets an interrupt that comes there.
    #[test]
    #[cfg_attr(miri, ignore = "calls into SQLite, which Miri cannot run")]
    fn an_interrupt_ends_a_diff_whenever_it_comes() {
        type Ask = fn(&Connection) -> rusqlite::Result<()>;
        let calls: [Ask; 4] = [
            |conn| {
                let mut held = Held { clock: Clock::started(None), count: None };
                diff::compare(conn, &mut held, &mut diff::Narrow::by(None)).map(drop)
            },
            |conn| diff::summarize(conn, &Clock::started(None)).map(drop),
            |conn| diff::preview(conn, &Clock::started(None), &PreviewLimits::default()).map(drop),
            |conn| diff::cover(conn, &Clock::started(None), true).map(drop),
        ];
        let both = (
            snapshot_of("CREATE TABLE r(v); INSERT INTO r VALUES (1); CREATE TABLE gone(x)"),
            snapshot_of("CREATE TABLE r(v); INSERT INTO r VALUES (2); CREATE VIEW w AS SELECT 1"),
        );
        for (at, ask) in calls.into_iter().enumerate() {
            // The first question is that of the statement that runs while the
            // others do, and it does not run yet.
            for place in 2.. {
                let asked = Arc::new(AtomicUsize::new(0));
                let seen = Arc::clone(&asked);
                let result = asked_after(
                    &both,
                    |conn| {
                        let handle = conn.get_interrupt_handle();
                        conn.authorizer(Some(move |_: AuthContext<'_>| {
                            if seen.fetch_add(1, Ordering::Relaxed) + 1 == place {
                                handle.interrupt();
                            }
                            Authorization::Allow
                        }))
                    },
                    ask,
                );
                if asked.load(Ordering::Relaxed) < place {
                    result.unwrap();
                    assert!(place > 50, "call {at}: {place}");
                    break;
                }
                assert!(is_interrupted(&result), "call {at}, question {place}: {result:?}");
            }
        }
    }

    fn snapshot_of(sql: &str) -> Snapshot {
        let fork = Db::new(Options::default()).unwrap().fork().unwrap();
        fork.conn().execute_batch(sql).unwrap();
        fork.into_snapshot().unwrap()
    }

    /// SQLite goes by what `ANALYZE` found in a table, and a table that had
    /// one row then it reads whole to find a row in. With the first snapshot
    /// analyzed too early, or the second, or both, a diff still reads each
    /// of its tables a few times, and not once for each row of the other. So
    /// do a summary and a preview, whose queries are not all those of a diff.
    #[test]
    #[cfg_attr(miri, ignore = "calls into SQLite, which Miri cannot run")]
    fn a_diff_reads_a_table_no_more_often_for_what_its_statistics_say() {
        for (table, name, zero) in [
            ("t(id INTEGER PRIMARY KEY, v)", "NULL", "0"),
            ("t(id PRIMARY KEY, v) WITHOUT ROWID", "'t'", "0 0"),
            ("t(id, v, l DEFAULT 1, PRIMARY KEY (l, id)) WITHOUT ROWID", "'t'", "0 0 0"),
            (
                "t(id, v, l DEFAULT 1, m DEFAULT 1, n DEFAULT 1, \
                 PRIMARY KEY (l, m, n, id)) WITHOUT ROWID",
                "'t'",
                "0 0 0 0 0",
            ),
        ] {
            // What is run with one row in the table, and with all of them.
            let by_hand = format!(
                "ANALYZE; DELETE FROM sqlite_stat1;
                 INSERT INTO sqlite_stat1 VALUES ('t', {name}, '{zero}');"
            );
            let analyzed = [("", ""), ("ANALYZE;", ""), ("", "ANALYZE;"), ("", by_hand.as_str())];
            let filled = |(early, late): (&str, &str), v: &str| {
                snapshot_of(&format!(
                    "CREATE TABLE {table};
                     INSERT INTO t(id, v) VALUES (1, 'a');
                     {early}
                     WITH c(x) AS (SELECT 2 UNION ALL SELECT x + 1 FROM c WHERE x < 400)
                     INSERT INTO t(id, v) SELECT x, iif(x = 7, '{v}', 'a') FROM c;
                     {late}"
                ))
            };
            let instructions = |first, second| {
                let both = (filled(first, "a"), filled(second, "b"));
                let ((diff, by_diff), (summary, by_summary)) = (
                    instructions_of(&both, |conn| {
                        let mut held = Held { clock: Clock::started(None), count: None };
                        diff::compare(conn, &mut held, &mut diff::Narrow::by(None))
                    }),
                    instructions_of(&both, |conn| diff::summarize(conn, &Clock::started(None))),
                );
                let of_t = diff.tables.into_iter().find(|table| table.name == "t").unwrap();
                let rows = (of_t.deleted.len(), of_t.inserted.len(), of_t.updated.len());
                assert_eq!(rows, (0, 0, 1));
                let of_t = summary.tables.into_iter().find(|table| table.name == "t").unwrap();
                let rows = [of_t.deleted, of_t.inserted, of_t.updated];
                assert_eq!(rows, [Some(0), Some(0), Some(1)]);
                let (preview, by_preview) = instructions_of(&both, |conn| {
                    diff::preview(conn, &Clock::started(None), &PreviewLimits::default())
                });
                let of_t = preview.tables.into_iter().find(|table| table.name == "t").unwrap();
                assert!(of_t.finished && of_t.updated.len() == 1);
                [by_diff, by_summary, by_preview]
            };
            let most = instructions(("", ""), ("", "")).map(|ran| ran.checked_mul(2).unwrap());
            for first in analyzed {
                for second in analyzed {
                    let ran = instructions(first, second);
                    assert!(
                        ran.iter().zip(&most).all(|(ran, most)| ran < most),
                        "{ran:?} of {most:?}: {table}, {first:?} and {second:?}"
                    );
                }
            }
        }
    }

    /// Where the first rows of a table differ a preview runs as many
    /// instructions for a table twenty times as long, but for the few by which
    /// two plans differ: it reads no row of the rest, and sorts none. In most
    /// cases the rows that differ are of one kind, so that the queries for the
    /// other two would find nothing to stop at.
    #[test]
    #[cfg_attr(miri, ignore = "calls into SQLite, which Miri cannot run")]
    fn a_preview_reads_no_further_than_the_rows_it_gives() {
        const WHOLE: &str = "WITH c(x) AS (SELECT 1 UNION ALL SELECT x + 1 FROM c WHERE x < {n})
                             INSERT INTO t(x, y, v) SELECT x, -x, 'a' FROM c;";
        // `x` counts the rows from where the table begins.
        let tables = [
            "t(x INTEGER PRIMARY KEY, y, v)",
            "t(x, y, v, PRIMARY KEY (x)) WITHOUT ROWID",
            "t(x, y, v, PRIMARY KEY (y DESC)) WITHOUT ROWID",
            "t(x, y, v, l DEFAULT 1, PRIMARY KEY (l, x, y DESC)) WITHOUT ROWID",
        ];
        // What the first has, and what the second makes of it. SQLite may take
        // either index in the place of a table: `i`, the other way round, where
        // the key is enough, and `j` where every value is asked for.
        let same = format!("{WHOLE} CREATE INDEX i ON t(y); CREATE INDEX j ON t(v);");
        let changes = [
            ("updated", same.clone(), "UPDATE t SET v = 'b' WHERE x <= 30".to_owned()),
            ("deleted", same.clone(), "DELETE FROM t WHERE x <= 30".to_owned()),
            ("inserted", format!("{same} DELETE FROM t WHERE x <= 30"), WHOLE.replace("{n}", "30")),
            ("all deleted", same.clone(), "DELETE FROM t".to_owned()),
            // The first row of the second is the last of the first.
            (
                "all but one deleted",
                same.clone(),
                "DELETE FROM t WHERE x < {n}; UPDATE t SET v = 'b'".to_owned(),
            ),
            // The rows deleted and those updated are found by the same steps.
            (
                "mixed",
                same.clone(),
                "DELETE FROM t WHERE x <= 10; UPDATE t SET v = 'b' WHERE x <= 30".to_owned(),
            ),
            ("all inserted", String::new(), same.clone()),
            ("all updated", same.clone(), "UPDATE t SET v = 'b'".to_owned()),
            // By these statistics a diff reads a new table by the index.
            (
                "new",
                "DROP TABLE t".to_owned(),
                format!(
                    "CREATE TABLE {{table}}; CREATE INDEX i ON t(y);
                     INSERT INTO t(x, y, v) VALUES (0, 0, 'a'); ANALYZE; DELETE FROM t; {WHOLE}"
                ),
            ),
        ];
        // Statistics that were true when the table had one row, in either.
        let early = "INSERT INTO t(x, y, v) VALUES (0, 0, 'a'); ANALYZE; DELETE FROM t;";
        for (table, (what, first, second)) in
            tables.iter().flat_map(|table| changes.iter().map(move |change| (table, change)))
        {
            for (analyzed, again) in [("", ""), (early, ""), (early, "ANALYZE"), ("", "ANALYZE")] {
                let ran = |n: &str| {
                    let first = format!("CREATE TABLE {table}; {analyzed} {first}");
                    let first = snapshot_of(&first.replace("{n}", n));
                    let fork = first.fork().unwrap();
                    let second = format!("{second}; {again}");
                    let second = second.replace("{n}", n).replace("{table}", table);
                    fork.conn().execute_batch(&second).unwrap();
                    let both = (first, fork.into_snapshot().unwrap());
                    let limits = PreviewLimits::default();
                    let (preview, ran) = instructions_of(&both, |conn| {
                        diff::preview(conn, &Clock::started(None), &limits)
                    });
                    let of_t = preview.tables.into_iter().find(|table| table.name == "t").unwrap();
                    let rows = [of_t.deleted.len(), of_t.inserted.len(), of_t.updated.len()];
                    assert_eq!((rows.iter().sum::<usize>(), of_t.finished), (20, false), "{what}");
                    ran
                };
                // SQLite may choose another way to read the same few rows. A
                // row read of those that are more would be an instruction at
                // the least, and they are 7,600.
                let (short, long) = (ran("400"), ran("8000"));
                assert!(
                    long.abs_diff(short) < 400,
                    "{short} and {long}: {what}, {table}, {analyzed:?}, {again:?}"
                );
            }
        }
    }

    /// What `ask` answers of two snapshots, and how many instructions SQLite
    /// ran for it.
    fn instructions_of<T>(
        both: &(Snapshot, Snapshot),
        ask: impl FnOnce(&Connection) -> rusqlite::Result<T>,
    ) -> (T, usize) {
        let ran = Arc::new(AtomicUsize::new(0));
        let one_more = ran.clone();
        let count = move || {
            one_more.fetch_add(1, Ordering::Relaxed);
            false
        };
        let answer = asked_after(both, |conn| conn.progress_handler(1, Some(count)), ask);
        (answer.unwrap(), ran.load(Ordering::Relaxed))
    }

    /// Tables a thousand times as long cost a coverage not one instruction
    /// more, so it goes through none of them.
    #[test]
    #[cfg_attr(miri, ignore = "calls into SQLite, which Miri cannot run")]
    fn a_coverage_reads_no_row_of_a_table() {
        let instructions = |rows: u32| {
            let filled = |v: &str| {
                snapshot_of(&format!(
                    "CREATE TABLE r(id INTEGER PRIMARY KEY, v);
                     CREATE TABLE k(a, b, v, PRIMARY KEY (a DESC, b)) WITHOUT ROWID;
                     WITH c(x) AS (SELECT 1 UNION ALL SELECT x + 1 FROM c WHERE x < {rows})
                     INSERT INTO r SELECT x, '{v}' FROM c;
                     INSERT INTO k SELECT id, id, v FROM r;"
                ))
            };
            let both = (filled("a"), filled("b"));
            let (coverage, ran) =
                instructions_of(&both, |conn| diff::cover(conn, &Clock::started(None), true));
            assert_eq!(coverage.tables.len(), 2);
            assert!(coverage.tables.iter().all(|table| table.not_compared.is_none()));
            ran
        };
        assert_eq!(instructions(5_000), instructions(5));
    }

    /// Four times the tables, or four times the rows of the schema under one
    /// name, are four times the instructions in each of the four calls. A list
    /// of the tables for each of them, or a comparison of each such row with
    /// each, would be sixteen times as many.
    #[test]
    #[cfg_attr(miri, ignore = "calls into SQLite, which Miri cannot run")]
    fn the_cost_of_a_diff_follows_the_number_of_tables_and_not_its_square() {
        let tables = |n: u32| (0..n).map(|i| format!("CREATE TABLE t{i}(a, b);")).collect();
        let keyed = |n: u32| {
            let table = |i| format!("CREATE TABLE t{i}(a, b, PRIMARY KEY (a)) WITHOUT ROWID;");
            (0..n).map(table).collect()
        };
        // Only a schema that was written to by hand has these.
        let of_one_name = |n: u32, says: &str| {
            format!(
                "CREATE TABLE t1(a, b); PRAGMA writable_schema=ON;
                 WITH c(x) AS (SELECT 1 UNION ALL SELECT x + 1 FROM c WHERE x < {n})
                 INSERT INTO sqlite_schema
                 SELECT 'view', 'w', 'w', 0, 'CREATE VIEW IF NOT EXISTS w AS SELECT ' || {says}
                 FROM c;"
            )
        };
        let equal = |n: u32| of_one_name(n, "1");
        let unequal = |n: u32| of_one_name(n, "x");
        let schemas: [(&str, &dyn Fn(u32) -> String); 4] = [
            ("tables", &tables),
            ("tables without a rowid", &keyed),
            ("equal rows", &equal),
            ("rows of one name", &unequal),
        ];
        for (what, schema) in schemas {
            let ran = |n: u32| {
                let schema = schema(n);
                let insert = format!("{schema} INSERT INTO t1 VALUES (1, 2);");
                let both = (snapshot_of(&schema), snapshot_of(&insert));
                let clock = Clock::started(None);
                let (diff, by_diff) = instructions_of(&both, |conn| {
                    diff::compare(
                        conn,
                        &mut Held { clock: clock.clone(), count: None },
                        &mut diff::Narrow::by(None),
                    )
                });
                assert!(diff.schema_added.is_empty() && diff.tables[0].inserted.len() == 1);
                let limits = PreviewLimits::default();
                [
                    by_diff,
                    instructions_of(&both, |conn| diff::summarize(conn, &clock)).1,
                    instructions_of(&both, |conn| diff::cover(conn, &clock, true)).1,
                    instructions_of(&both, |conn| diff::preview(conn, &clock, &limits)).1,
                ]
            };
            let (few, many) = (ran(100), ran(400));
            assert!(
                few.iter().zip(&many).all(|(few, many)| *many < few.checked_mul(6).unwrap()),
                "{many:?} instructions of {few:?} for four times the {what}"
            );
        }
    }

    /// What `on_connect` sets on a connection stays while a diff compares on
    /// it. A diff asks an authorizer for no more than it has to, and does
    /// without what it has another way for. What it cannot do without it
    /// does not work around.
    #[test]
    #[cfg_attr(miri, ignore = "calls into SQLite, which Miri cannot run")]
    fn an_authorizer_that_on_connect_leaves_has_its_say_in_a_diff() {
        /// The pragmas a diff cannot do without. The last five say which
        /// tables there are, and the columns and the keys of each.
        const NEEDED: [&str; 6] =
            ["query_only", "table_list", "index_list", "index_xinfo", "table_info", "table_xinfo"];
        fn no_other_pragma(asked: &AuthAction<'_>) -> Authorization {
            match asked {
                AuthAction::Pragma { pragma_name, .. } if !NEEDED.contains(pragma_name) => {
                    Authorization::Deny
                }
                _ => Authorization::Allow,
            }
        }
        fn is_the_rowid_of_a_schema(asked: &AuthAction<'_>) -> bool {
            *asked == AuthAction::Read { table_name: "sqlite_master", column_name: "ROWID" }
        }
        fn no_rowid_of_a_schema(asked: &AuthAction<'_>) -> Authorization {
            if is_the_rowid_of_a_schema(asked) { Authorization::Deny } else { Authorization::Allow }
        }
        fn null_for_it(asked: &AuthAction<'_>) -> Authorization {
            let null = is_the_rowid_of_a_schema(asked);
            if null { Authorization::Ignore } else { Authorization::Allow }
        }
        fn no_function(asked: &AuthAction<'_>) -> Authorization {
            let function = matches!(asked, AuthAction::Function { .. });
            if function { Authorization::Deny } else { Authorization::Allow }
        }
        fn no_pragma(asked: &AuthAction<'_>) -> Authorization {
            let pragma = matches!(asked, AuthAction::Pragma { .. });
            if pragma { Authorization::Deny } else { Authorization::Allow }
        }
        let tables = "CREATE TABLE gone(x);
                      CREATE TABLE r(v); INSERT INTO r VALUES (1), (2), (3);
                      CREATE TABLE k(a, b, v, PRIMARY KEY (a DESC, b)) WITHOUT ROWID;
                      INSERT INTO k VALUES (1, 1, 1), (2, 2, 2);";
        let changed = "DROP TABLE gone; CREATE TABLE new(y); INSERT INTO new VALUES (1);
                       DELETE FROM r WHERE v = 1; UPDATE r SET v = 0 WHERE v = 2;
                       UPDATE k SET v = 0; INSERT INTO k VALUES (3, 3, 3); ANALYZE;";
        let second = snapshot_of(&format!("{tables} {changed}"));
        // A table that is new has nothing to be compared with.
        let compared = (snapshot_of(tables), second.clone());
        let all_new = (snapshot_of("PRAGMA user_version=1"), second);
        let under = |both, answers: fn(&AuthAction<'_>) -> Authorization| {
            diff_after(both, |conn| {
                conn.authorizer(Some(move |asked: AuthContext<'_>| answers(&asked.action)))
            })
            .map_err(|why| why.to_string())
        };
        for both in [&compared, &all_new] {
            let whole = both.0.diff(&both.1).unwrap();
            assert!(whole.tables.len() > 3);
            for answers in [no_other_pragma, no_rowid_of_a_schema, null_for_it] {
                assert_eq!(under(both, answers).as_ref(), Ok(&whole));
            }
            let refused = under(both, no_pragma).unwrap_err();
            assert!(refused.contains("not authorized"), "{refused}");
        }
        // The other three need no more. A table they cannot compare is one
        // they say so of, and a count is no function of SQL.
        let asked_under = |both, answers: fn(&AuthAction<'_>) -> Authorization| {
            let leaves = |conn: &mut Connection| {
                conn.authorizer(Some(move |asked: AuthContext<'_>| answers(&asked.action)))
            };
            let clock = Clock::started(None);
            asked_after(both, leaves, |conn| {
                let preview = diff::preview(conn, &clock, &PreviewLimits::default())?;
                Ok((diff::summarize(conn, &clock)?, diff::cover(conn, &clock, true)?, preview))
            })
            .map_err(|why| why.to_string())
        };
        for both in [&compared, &all_new] {
            let whole = (
                both.0.diff_summary(&both.1).unwrap(),
                both.0.diff_coverage(&both.1).unwrap(),
                both.0.diff_preview(&both.1, &PreviewLimits::default()).unwrap(),
            );
            assert!(whole.2.tables.iter().all(|table| table.finished || table.name == "gone"));
            assert!(whole.2.schema_added.len() > 1);
            for answers in [no_other_pragma, no_rowid_of_a_schema, null_for_it] {
                assert_eq!(asked_under(both, answers).as_ref(), Ok(&whole));
            }
            assert!(asked_under(both, no_pragma).unwrap_err().contains("not authorized"));
            let (summary, coverage, preview) = asked_under(both, no_function).unwrap();
            let refused = Some(diff::NotCompared::Refused);
            for (at, name) in summary.tables.iter().map(|table| table.name.as_str()).enumerate() {
                let both_have_it = ["k", "r"].contains(&name) && std::ptr::eq(both, &compared);
                let is = [summary.tables[at].not_compared, coverage.tables[at].not_compared];
                if both_have_it {
                    assert_eq!(is, [refused; 2], "{name}");
                    assert_eq!(preview.tables[at].not_compared, refused, "{name}");
                } else {
                    assert_eq!(preview.tables[at], whole.2.tables[at]);
                    assert_eq!(summary.tables[at], whole.0.tables[at]);
                    assert_eq!(coverage.tables[at], whole.1.tables[at]);
                }
            }
        }
        // The types of two values are compared with a function.
        let refused = under(&compared, no_function).unwrap_err();
        assert!(refused.contains("not authorized to use function: typeof"), "{refused}");
        assert_eq!(under(&all_new, no_function), Ok(all_new.0.diff(&all_new.1).unwrap()));
    }

    /// A diff calls no function of a schema, so it does not matter which of
    /// two databases has one. That a function is there to be refused by SQLite
    /// is what the first of the two alone can bring about.
    #[test]
    #[cfg_attr(miri, ignore = "calls into SQLite, which Miri cannot run")]
    fn a_diff_needs_no_function_that_a_schema_calls() {
        // Made with a function that every connection has, which the image
        // then calls by a name that none has.
        let calls_up = |rows: &str| {
            let made = snapshot_of(&format!(
                "CREATE TABLE t(id INTEGER PRIMARY KEY, v CHECK (abs(v) > 0),
                                g AS (abs(v)), s AS (abs(v)) STORED);
                 CREATE INDEX i ON t(abs(v));
                 CREATE TABLE k(a, v CHECK (abs(v) > 0), g AS (abs(v)), PRIMARY KEY (a))
                     WITHOUT ROWID;
                 CREATE INDEX j ON k(abs(v));
                 INSERT INTO t(id, v) VALUES {rows}; INSERT INTO k(a, v) SELECT id, v FROM t;"
            ));
            let mut image = made.export_bytes();
            let mut renamed = 0;
            for at in 0..image.len() - 4 {
                if image[at..].starts_with(b"abs(") {
                    image[at..at + 4].copy_from_slice(b"ups(");
                    renamed += 1;
                }
            }
            assert_eq!(renamed, 7);
            image
        };
        let (one, two) = (calls_up("(1, 1), (2, 2)"), calls_up("(2, 3), (3, 3)"));
        let has = |deterministic: bool| -> ConnectHook {
            Arc::new(move |conn| {
                let rc = raw::refuse_function(conn, c"ups", 1, deterministic, c"a diff called it");
                assert_eq!(rc, ffi::SQLITE_OK);
                Ok(())
            })
        };
        let under = |image: &[u8], on_connect: Option<ConnectHook>| {
            Db::import_bytes(image, Options { on_connect, ..Options::default() }).unwrap().head()
        };
        for (first, second) in [(&one, &two), (&two, &one)] {
            let answers = |a, b| {
                let (first, second) = (under(first, a), under(second, b));
                let summary = first.diff_summary(&second)?;
                let coverage = first.diff_coverage(&second)?.tables;
                let preview = first.diff_preview(&second, &PreviewLimits::default())?;
                Ok::<_, Error>((first.diff(&second)?, summary, coverage, preview))
            };
            let neither = answers(None, None).unwrap();
            let lengths =
                |t: &diff::TableDiff| (t.deleted.len(), t.inserted.len(), t.updated.len());
            assert_eq!(neither.0.tables.iter().map(lengths).collect::<Vec<_>>(), [(1, 1, 1); 2]);
            assert!(neither.2.iter().all(|table| table.not_compared.is_none()));
            assert!(neither.3.finished);
            for (a, b) in
                [(Some(has(true)), None), (None, Some(has(true))), (None, Some(has(false)))]
            {
                assert_eq!(answers(a, b).unwrap(), neither);
            }
            // SQLite reads no schema with an index on what may change.
            let malformed = answers(Some(has(false)), None).unwrap_err().to_string();
            assert!(malformed.contains("non-deterministic functions prohibited"), "{malformed}");
        }
    }

    /// Two snapshots can share every page and not be the same bytes: one
    /// ends later, in a part of the file that no page was ever written to.
    /// No SQL is known to make two such snapshots, because every commit
    /// writes the first page, so they are made by hand here.
    ///
    /// The header of both counts the page that only the longer one has.
    /// SQLite reads that one, and refuses the other as damaged, which is
    /// how a diff that did not compare the lengths is told from one that
    /// did: it would call the two equal and never ask SQLite.
    #[test]
    #[cfg_attr(miri, ignore = "calls into SQLite, which Miri cannot run")]
    fn two_snapshots_of_two_lengths_are_not_equal_for_sharing_every_page() {
        let db = Db::new(Options::default()).unwrap();
        let (_, base) = db
            .head()
            .apply(|tx| tx.execute_batch("CREATE TABLE t(v); INSERT INTO t VALUES (1)"))
            .unwrap();
        let of = |table: &PageTable| Snapshot { table: table.clone(), ..base.clone() };
        let mut short = base.table.clone();
        let pages = u32::try_from(short.page_count()).unwrap().checked_add(1).unwrap();
        short.write_at(28, &pages.to_be_bytes()).unwrap();
        let mut long = short.clone();
        long.truncate(u64::from(pages).checked_mul(4096).unwrap()).unwrap();
        assert!(long.shares_every_page(&short) && long.size() > short.size());

        let (long, short) = (of(&long), of(&short));
        let rows = |c: &Connection| c.query_row("SELECT count(*) FROM t", [], |r| r.get(0));
        assert_eq!(long.read::<i64>(rows).unwrap(), 1);
        for (first, second) in [(&long, &short), (&short, &long)] {
            let Err(Error::Sqlite(why)) = first.diff(second) else {
                panic!("two snapshots of two lengths were called equal");
            };
            assert_eq!(why.sqlite_error_code(), Some(ffi::ErrorCode::DatabaseCorrupt), "{why}");
        }
        // Of one length and with every page shared they are equal, and no
        // row is read: SQLite would refuse this one with itself too.
        assert!(short.diff(&short.clone()).unwrap().is_empty());
    }
}
