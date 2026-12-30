//! SQLite VFS that stores each database file in a [`PageTable`].
//!
//! It holds no logic of its own: every callback forwards to the safe page
//! table or to the platform's default VFS.
//!
//! A main database file is addressed by name, `forklite-<id>`. The creator
//! registers the file under that id and opens one connection. The open takes
//! the name away, so the connection owns the only handle there can be.
//!
//! A connection whose files share a [`Budget`] is opened on a VFS of its
//! own, a copy of this one under another name: see [`BudgetedVfs`].

use std::cell::UnsafeCell;
use std::collections::HashMap;
use std::ffi::{CStr, CString, c_char, c_int, c_void};
use std::ptr;
use std::sync::atomic::{AtomicBool, AtomicI32, AtomicU8, AtomicU64, Ordering};
use std::sync::{Arc, Once, OnceLock};

use parking_lot::Mutex;
use rusqlite::ffi;

use crate::page_table::{PAGE_SIZE, PageTable};

const FILE_PREFIX: &str = "forklite-";
const MAX_PATHNAME: c_int = 512;
/// The page size, as the sector size SQLite asks for.
const SECTOR_SIZE: c_int = 4096;
const _: () = assert!(PAGE_SIZE == 4096);

/// How many granules the files of one connection may hold that no snapshot
/// shares, and how many they hold.
///
/// A database with a quota gives each of its pooled connections one. The
/// connection's main file and the nameless files SQLite opens for it, for a
/// temporary table or a sort that does not fit in memory, charge to it each
/// granule they allocate: one copied from the snapshot to be written, or one
/// added to a file. A write that needs a granule more than the limit fails.
/// What a file charged is given back when the file is cut, closed, or
/// pointed at other contents.
///
/// The files of a connection do not always charge in turn. With worker
/// threads (`PRAGMA threads`) SQLite's sorter writes its runs from several
/// threads at once, each to a nameless file of the connection. So the
/// counts are behind one lock, and a write holds it from its look at the
/// room that is left to its charge: two writes cannot both take the last
/// granule. The lock is taken with a file's own lock held, or with none,
/// and never the other way round.
pub(crate) struct Budget {
    counts: Mutex<Counts>,
}

struct Counts {
    limit: u64,
    held: u64,
    peak: u64,
    written: u64,
    refused: bool,
}

impl Counts {
    /// Granules a write may still allocate.
    fn room(&self) -> u64 {
        self.limit.saturating_sub(self.held)
    }

    fn take(&mut self, granules: u64) {
        self.held = self.held.saturating_add(granules);
        self.peak = self.peak.max(self.held);
    }

    fn give_back(&mut self, granules: u64) {
        self.held = self.held.saturating_sub(granules);
    }
}

/// What one call did with its budget.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub(crate) struct Spent {
    /// The most granules the files held at one time.
    pub(crate) peak: u64,
    /// Granules the writes wrote to, counted each time one was written. A
    /// write that was refused counts those it wrote before the one there
    /// was no room for.
    pub(crate) written: u64,
    /// Whether a write was refused for want of room.
    pub(crate) refused: bool,
}

impl Budget {
    fn new() -> Arc<Self> {
        Arc::new(Budget {
            counts: Mutex::new(Counts {
                limit: u64::MAX,
                held: 0,
                peak: 0,
                written: 0,
                refused: false,
            }),
        })
    }

    /// Begins a call with room for `limit` granules: what the call before
    /// reached is forgotten. Its files hold nothing by now, unless a
    /// temporary file of its is still open.
    pub(crate) fn begin(&self, limit: u64) {
        let mut counts = self.counts.lock();
        counts.limit = limit;
        counts.peak = counts.held;
        counts.written = 0;
        counts.refused = false;
    }

    /// Granules the files hold now.
    pub(crate) fn held(&self) -> u64 {
        self.counts.lock().held
    }

    /// What the call did since `begin`.
    pub(crate) fn spent(&self) -> Spent {
        let counts = self.counts.lock();
        Spent { peak: counts.peak, written: counts.written, refused: counts.refused }
    }

    fn take(&self, granules: u64) {
        self.counts.lock().take(granules);
    }

    fn give_back(&self, granules: u64) {
        self.counts.lock().give_back(granules);
    }
}

/// The transaction the library began may still be open.
const WATCHED: u8 = 0;
/// It was rolled back, with what was written in it.
const ROLLED_BACK: u8 = 1;
/// It was committed, or none was begun yet.
const NOT_WATCHED: u8 = 2;

/// One database file. Shared between the SQLite file handle and the `Fork`
/// that owns the connection, which reads it to take snapshots.
pub(crate) struct ForkFile {
    pub(crate) table: Mutex<PageTable>,
    /// Set by `rebind`. Makes SQLite discard its page cache at the start of
    /// the next transaction; see `x_read`.
    force_cache_reset: AtomicBool,
    /// Highest file lock the connection holds, as SQLite last reported it.
    lock_level: AtomicI32,
    /// What became of the transaction the library began last: `WATCHED`,
    /// `ROLLED_BACK` or `NOT_WATCHED`; see `x_unlock`.
    transaction: AtomicU8,
    /// What the granules this file allocates are charged to, if anything.
    budget: Option<Arc<Budget>>,
    /// Granules this file has charged and not given back.
    charged: AtomicU64,
}

/// Where SQLite's pager reads the 16 "file version" bytes it compares with
/// its own copy at the start of every transaction (`CKVERS` in pager.c). A
/// mismatch makes it drop every cached page.
const VERSION_OFFSET: ffi::sqlite3_int64 = 24;
const VERSION_LEN: c_int = 16;

/// Returned once for the version read after a rebind. The pager's own copy
/// always comes from a real page 1 (or is all 0x00 or all 0xFF), and no real
/// header can hold these values: bytes 4..8 would be a page count beyond what
/// the page table can store. So the comparison always fails, which is the
/// point.
const IMPOSSIBLE_VERSION: [u8; VERSION_LEN as usize] = [
    0xF0, 0x4B, 0x11, 0x7E, 0xFF, 0xFF, 0xFF, 0xFE, 0xFF, 0xFF, 0xFF, 0xFD, 0xFF, 0xFF, 0xFF, 0xFC,
];

impl ForkFile {
    pub(crate) fn new(table: PageTable) -> Arc<Self> {
        Self::with(table, None)
    }

    /// A file that charges the granules it allocates to `budget`. The
    /// granules `table` has now are not charged: they are a snapshot's.
    pub(crate) fn budgeted(table: PageTable, budget: Arc<Budget>) -> Arc<Self> {
        Self::with(table, Some(budget))
    }

    fn with(table: PageTable, budget: Option<Arc<Budget>>) -> Arc<Self> {
        Arc::new(ForkFile {
            table: Mutex::new(table),
            force_cache_reset: AtomicBool::new(false),
            lock_level: AtomicI32::new(ffi::SQLITE_LOCK_NONE),
            transaction: AtomicU8::new(NOT_WATCHED),
            budget,
            charged: AtomicU64::new(0),
        })
    }

    /// Points an open, idle connection at different contents.
    ///
    /// The caller must have checked [`ForkFile::is_unlocked`]: SQLite only
    /// revalidates its page cache when it goes from no lock to a shared
    /// lock, so swapping the file under a locked connection would leave
    /// stale pages in its cache.
    ///
    /// With `forge_version` the next version read is answered with a value
    /// that makes SQLite drop its page cache. Without it the caller is
    /// responsible for the cache.
    pub(crate) fn rebind(&self, table: PageTable, forge_version: bool) {
        *self.table.lock() = table;
        // The granules the file allocated went with the old contents, or
        // are a snapshot's now.
        self.settle();
        self.force_cache_reset.store(forge_version, Ordering::Release);
    }

    /// Gives back to the budget everything this file charged.
    fn settle(&self) {
        if let Some(budget) = &self.budget {
            budget.give_back(self.charged.swap(0, Ordering::Relaxed));
        }
    }

    /// `xWrite`: within the budget, when the file has one.
    fn write(&self, at: u64, data: &[u8]) -> c_int {
        let mut table = self.table.lock();
        let Some(budget) = &self.budget else {
            return match table.write_at(at, data) {
                Ok(()) => ffi::SQLITE_OK,
                Err(_) => ffi::SQLITE_FULL,
            };
        };
        // Held until the write is charged: another file of the connection,
        // written by another thread, waits here and then sees what is left.
        let mut counts = budget.counts.lock();
        let room = counts.room();
        let mut left = room;
        let done = table.write_counting(at, data, &mut left);
        let took = room.saturating_sub(left);
        self.charged.fetch_add(took, Ordering::Relaxed);
        counts.take(took);
        match done {
            Ok((whole, written)) => {
                // Only what was written: the pages of a write that was
                // refused, from the one there was no room for, are not.
                counts.written = counts.written.saturating_add(written);
                if whole {
                    ffi::SQLITE_OK
                } else {
                    counts.refused = true;
                    ffi::SQLITE_FULL
                }
            }
            Err(_) => ffi::SQLITE_FULL,
        }
    }

    /// `xTruncate`. A file with a budget gives back the granules the cut
    /// freed, and is charged for the one a cut inside a shared granule
    /// copies.
    ///
    /// A granule the file never allocated can be the file's alone: one of a
    /// snapshot that was dropped while the file was bound to it, which a
    /// transaction from `begin` allows. Such a granule was never charged,
    /// and the page table does not say which of the freed ones were. So the
    /// file gives back the fewest it can have been charged for, as if the
    /// cut had taken the uncharged ones first. The count is then never
    /// under what the file holds, and may stay over it until the file is
    /// bound again or closed.
    fn truncate(&self, size: u64) -> c_int {
        let mut table = self.table.lock();
        let alone =
            |table: &PageTable| u64::try_from(table.stats().unique_pages).unwrap_or(u64::MAX);
        let before = self.budget.as_ref().map(|_| alone(&table));
        let rc = match table.truncate(size) {
            Ok(()) => ffi::SQLITE_OK,
            Err(_) => ffi::SQLITE_FULL,
        };
        if let (Some(budget), Some(before)) = (&self.budget, before) {
            let after = alone(&table);
            if after >= before {
                let took = after.saturating_sub(before);
                self.charged.fetch_add(took, Ordering::Relaxed);
                budget.take(took);
            } else {
                let charged = self.charged.load(Ordering::Relaxed);
                let never_charged = before.saturating_sub(charged);
                let freed = before.saturating_sub(after).saturating_sub(never_charged);
                self.charged.store(charged.saturating_sub(freed), Ordering::Relaxed);
                budget.give_back(freed);
            }
        }
        rc
    }

    /// True when the connection holds no file lock: no transaction and no
    /// statement in progress, and not in exclusive locking mode.
    pub(crate) fn is_unlocked(&self) -> bool {
        self.lock_level.load(Ordering::Acquire) == ffi::SQLITE_LOCK_NONE
    }

    /// What the file holds, when no transaction is writing to it, for a file
    /// whose connection the library does not have.
    ///
    /// The level is read with the table locked. SQLite takes a write lock
    /// before the first write of a transaction and lets it go after the last,
    /// and each write locks the table. So a level below that says that nothing
    /// in the table is of a transaction that has not ended, and the next one
    /// cannot begin to write before the table is copied.
    ///
    /// In the exclusive locking mode SQLite keeps the lock, and after the
    /// first write there is nothing to be had until the connection closes.
    pub(crate) fn committed(&self) -> Option<PageTable> {
        let table = self.table.lock();
        let writing = self.lock_level.load(Ordering::Acquire) >= ffi::SQLITE_LOCK_RESERVED;
        (!writing).then(|| table.clone())
    }

    /// To be called before the library begins the transaction of a call. What
    /// ended before, in the last call or in the caller's `on_connect`, has no
    /// say in the answer of `was_rolled_back` from here on.
    pub(crate) fn watch(&self) {
        self.transaction.store(WATCHED, Ordering::Relaxed);
    }

    /// Whether the transaction begun after `watch` was rolled back once a
    /// statement that writes had begun in it.
    pub(crate) fn was_rolled_back(&self) -> bool {
        self.transaction.load(Ordering::Relaxed) == ROLLED_BACK
    }
}

impl Drop for ForkFile {
    /// A file that is closed holds nothing.
    fn drop(&mut self) {
        self.settle();
    }
}

static NEXT_ID: AtomicU64 = AtomicU64::new(1);

fn registry() -> &'static Mutex<HashMap<u64, Arc<ForkFile>>> {
    static REGISTRY: OnceLock<Mutex<HashMap<u64, Arc<ForkFile>>>> = OnceLock::new();
    REGISTRY.get_or_init(|| Mutex::new(HashMap::new()))
}

/// Makes `file` openable, once, and returns the file name to pass to
/// SQLite. Opening the name takes it away (`x_open`), so two connections
/// never end up on one file.
pub(crate) fn publish(file: Arc<ForkFile>) -> (u64, String) {
    let id = NEXT_ID.fetch_add(1, Ordering::Relaxed);
    registry().lock().insert(id, file);
    (id, format!("{FILE_PREFIX}{id}"))
}

/// Removes the name, if it was never opened: an open that fails early does
/// not reach `x_open`. A connection that opened it keeps working.
pub(crate) fn unpublish(id: u64) {
    registry().lock().remove(&id);
}

/// The name the VFS is registered under, which no other copy of this crate
/// in the process has.
///
/// A program can hold several: two versions of the crate, or one version from
/// two places. Those that link one SQLite share its list of VFSes, where a
/// name finds the VFS that was registered under it last. The files are not
/// shared: each copy has a `registry` and counts its ids from 1. So under one
/// name a copy would look for its file among those of another, and find none,
/// or the one of another database that has the same id at that moment.
///
/// What no other copy has is the address of `NEXT_ID`. Every copy has a
/// static of its own, two of one version too, and a static that is written
/// to shares its place with nothing. The version is there for whoever reads
/// the name. A copy of 0.1 is registered as `forklite` alone.
///
/// The name lives in a static that is set once, so SQLite can keep a pointer
/// to it.
pub(crate) fn name() -> &'static CStr {
    static NAME: OnceLock<CString> = OnceLock::new();
    NAME.get_or_init(|| {
        let version = env!("CARGO_PKG_VERSION");
        // Neither a version nor an address has a NUL in it, which is all
        // that `new` refuses.
        CString::new(format!("forklite-{version}-{:p}", &raw const NEXT_ID)).unwrap_or_default()
    })
}

/// The name the VFS has in a SQLite that is not the one this crate is linked
/// with: see `ffi/host.rs`. It is another than [`name`], for a program where
/// the two turn out to be one.
pub(crate) fn host_name() -> &'static CStr {
    static NAME: OnceLock<CString> = OnceLock::new();
    NAME.get_or_init(|| {
        CString::new(format!("{}-host", name().to_string_lossy())).unwrap_or_default()
    })
}

/// The forklite VFS to be registered with another SQLite, whose default VFS
/// is `default_vfs`. `None` when that is null. The struct is leaked, as that
/// SQLite is to keep the pointer.
///
/// # Safety
/// `default_vfs` is null, or the default VFS of one SQLite, and lasts as long as
/// that SQLite is loaded. The struct is registered with it and with no other. Its callbacks go on to
/// `default_vfs`, and only that SQLite calls them, so they run only while it is
/// loaded.
pub(crate) unsafe fn for_host(default_vfs: *mut ffi::sqlite3_vfs) -> Option<*mut ffi::sqlite3_vfs> {
    let mut vfs = forklite_vfs(default_vfs)?;
    vfs.zName = host_name().as_ptr();
    vfs.xOpen = Some(x_open);
    #[expect(
        clippy::disallowed_methods,
        reason = "the registered struct is leaked on purpose: SQLite keeps the pointer"
    )]
    let vfs = Box::leak(Box::new(vfs));
    Some(vfs)
}

/// Registers the VFS with SQLite, once for this copy of the crate. Not the
/// default VFS.
pub(crate) fn register() -> Result<(), c_int> {
    static ONCE: Once = Once::new();
    static RESULT: OnceLock<c_int> = OnceLock::new();
    ONCE.call_once(|| {
        // SAFETY: a null name asks for the default VFS. SQLite returns null
        // or a pointer to a VFS it keeps for the life of the process.
        let default_vfs = unsafe { ffi::sqlite3_vfs_find(ptr::null()) };
        #[expect(
            clippy::disallowed_methods,
            reason = "the registered struct is leaked on purpose: SQLite keeps the pointer"
        )]
        let rc = match forklite_vfs(default_vfs) {
            Some(mut vfs) => {
                vfs.zName = name().as_ptr();
                vfs.xOpen = Some(x_open);
                // SAFETY: the struct is fully initialised and is leaked,
                // because SQLite keeps the pointer for the life of the
                // process. `zName` points to a string in a static that is
                // set once.
                unsafe { ffi::sqlite3_vfs_register(Box::leak(Box::new(vfs)), 0) }
            }
            None => ffi::SQLITE_ERROR,
        };
        // `call_once` runs this closure once, so the cell is still empty.
        RESULT.get_or_init(|| rc);
    });
    match RESULT.get().copied() {
        Some(ffi::SQLITE_OK) => Ok(()),
        Some(rc) => Err(rc),
        None => Err(ffi::SQLITE_ERROR),
    }
}

/// The forklite VFS over `default_vfs`, the default VFS of the SQLite it is to
/// be registered with, but for its name and its `xOpen`, which whoever
/// registers it sets. `None` when that is null.
fn forklite_vfs(default_vfs: *mut ffi::sqlite3_vfs) -> Option<ffi::sqlite3_vfs> {
    if default_vfs.is_null() {
        return None;
    }
    // SAFETY: an all-zero sqlite3_vfs is valid (null pointers, no
    // callbacks).
    let mut vfs: ffi::sqlite3_vfs = unsafe { std::mem::zeroed() };
    vfs.iVersion = 2;
    vfs.szOsFile = c_int::try_from(size_of::<CowFile>()).ok()?;
    vfs.mxPathname = MAX_PATHNAME;
    vfs.pAppData = default_vfs.cast();
    vfs.xDelete = Some(x_delete);
    vfs.xAccess = Some(x_access);
    vfs.xFullPathname = Some(x_full_pathname);
    vfs.xRandomness = Some(x_randomness);
    vfs.xSleep = Some(x_sleep);
    vfs.xCurrentTime = Some(x_current_time);
    vfs.xGetLastError = Some(x_get_last_error);
    vfs.xCurrentTimeInt64 = Some(x_current_time_int64);
    // Extension loading goes straight to the platform VFS.
    // SAFETY: `default_vfs` is not null and is the default VFS of a SQLite
    // that is loaded, and lasts as long. One field is read through the raw pointer.
    vfs.xDlOpen = unsafe { (*default_vfs).xDlOpen };
    // SAFETY: as for xDlOpen.
    vfs.xDlError = unsafe { (*default_vfs).xDlError };
    // SAFETY: as for xDlOpen.
    vfs.xDlSym = unsafe { (*default_vfs).xDlSym };
    // SAFETY: as for xDlOpen.
    vfs.xDlClose = unsafe { (*default_vfs).xDlClose };
    Some(vfs)
}

/// The VFS a connection with a budget is opened on: the forklite VFS under a
/// name of its own, with the budget beside it.
///
/// SQLite does not say which connection it opens a nameless file for. It
/// does open the file on the connection's VFS, so a VFS that one connection
/// uses says it: `x_open_budgeted` is the `xOpen` of these and of no other
/// VFS, and gives every nameless file the budget of its VFS.
///
/// One of these is never freed and never changed once SQLite has it, like
/// the VFS it copies. A connection that is closed gives its VFS back to be
/// used by the next one (`Slot`), so there are as many as there were
/// connections with a budget open at one time. Because nothing is freed, a
/// connection that outlived its `Slot` would count its granules against
/// another connection's budget and nothing worse.
#[repr(C)]
struct BudgetedVfs {
    /// First, so that the pointer SQLite passes to `xOpen` points to this
    /// struct. In a cell, because SQLite links its VFSes through a field of
    /// it while the library holds a shared reference.
    base: UnsafeCell<ffi::sqlite3_vfs>,
    /// What `base.zName` points into.
    name: CString,
    budget: Arc<Budget>,
}

impl BudgetedVfs {
    /// The pointer SQLite knows this VFS by. It is made from the whole
    /// struct and points to its first field, so that `x_open_budgeted`,
    /// which is handed it back, may read the budget through it. A pointer
    /// made from `base` alone would be good for `base` and nothing else.
    fn as_sqlite(&self) -> *mut ffi::sqlite3_vfs {
        ptr::from_ref(self).cast::<ffi::sqlite3_vfs>().cast_mut()
    }
}

// SAFETY: `name` and `budget` are not changed after the struct is made, and
// `Budget` is all atomics. `base` is read and written by SQLite alone, under
// the mutex of its VFS list; the library never looks into it again.
unsafe impl Sync for BudgetedVfs {}
// SAFETY: as for `Sync`: nothing in it belongs to a thread.
unsafe impl Send for BudgetedVfs {}

/// The budgeted VFSes no connection is using.
fn free_slots() -> &'static Mutex<Vec<&'static BudgetedVfs>> {
    static FREE: OnceLock<Mutex<Vec<&'static BudgetedVfs>>> = OnceLock::new();
    FREE.get_or_init(|| Mutex::new(Vec::new()))
}

/// A budgeted VFS in use by one connection, and its budget. Dropping it
/// lets another connection have the VFS, so it is dropped after the
/// connection that was opened on it is closed.
pub(crate) struct Slot(&'static BudgetedVfs);

impl Slot {
    /// A VFS for one connection: one that is free, or a new one.
    pub(crate) fn take() -> Result<Slot, c_int> {
        if let Some(free) = free_slots().lock().pop() {
            return Ok(Slot(free));
        }
        register()?;
        // SAFETY: the name is a NUL-terminated string that is never freed.
        // SQLite returns null or the VFS `register` leaked, which is never
        // freed either: nobody else registers one under this name.
        let main = unsafe { ffi::sqlite3_vfs_find(name().as_ptr()) };
        if main.is_null() {
            return Err(ffi::SQLITE_ERROR);
        }
        // The platform VFS the forklite VFS was registered over, so that
        // both forward to the same one.
        // SAFETY: `main` is not null and points to the struct `register`
        // leaked. One field is read, which nothing writes once the struct
        // is registered: SQLite changes only the link to the next VFS.
        let default_vfs = unsafe { (*main).pAppData };
        let Some(mut base) = forklite_vfs(default_vfs.cast()) else {
            return Err(ffi::SQLITE_ERROR);
        };
        let id = NEXT_ID.fetch_add(1, Ordering::Relaxed);
        let Ok(name) = CString::new(format!("{}-budget-{id}", name().to_string_lossy())) else {
            return Err(ffi::SQLITE_ERROR);
        };
        // The bytes of a `CString` do not move when the `CString` does.
        base.zName = name.as_ptr();
        base.xOpen = Some(x_open_budgeted);
        #[expect(
            clippy::disallowed_methods,
            reason = "the registered struct is leaked on purpose: SQLite keeps the pointer"
        )]
        let vfs: &'static BudgetedVfs = Box::leak(Box::new(BudgetedVfs {
            base: UnsafeCell::new(base),
            name,
            budget: Budget::new(),
        }));
        // SAFETY: the struct is fully initialised and is never freed or
        // moved. `zName` points into `name`, which lives as long. SQLite
        // writes through the pointer only the link to the next VFS, which
        // is in the cell.
        let rc = unsafe { ffi::sqlite3_vfs_register(vfs.as_sqlite(), 0) };
        if rc != ffi::SQLITE_OK {
            return Err(rc);
        }
        Ok(Slot(vfs))
    }

    /// The name to open the connection with.
    pub(crate) fn vfs_name(&self) -> &CStr {
        &self.0.name
    }

    /// What the files of the connection charge to.
    pub(crate) fn budget(&self) -> &Arc<Budget> {
        &self.0.budget
    }
}

impl Drop for Slot {
    fn drop(&mut self) {
        free_slots().lock().push(self.0);
    }
}

/// What SQLite allocates for each open file: `szOsFile` bytes, base first.
#[repr(C)]
struct CowFile {
    base: ffi::sqlite3_file,
    file: *const ForkFile,
}

static IO_METHODS: ffi::sqlite3_io_methods = ffi::sqlite3_io_methods {
    iVersion: 1,
    xClose: Some(x_close),
    xRead: Some(x_read),
    xWrite: Some(x_write),
    xTruncate: Some(x_truncate),
    xSync: Some(x_sync),
    xFileSize: Some(x_file_size),
    xLock: Some(x_lock),
    xUnlock: Some(x_unlock),
    xCheckReservedLock: Some(x_check_reserved_lock),
    xFileControl: Some(x_file_control),
    xSectorSize: Some(x_sector_size),
    xDeviceCharacteristics: Some(x_device_characteristics),
    xShmMap: None,
    xShmLock: None,
    xShmBarrier: None,
    xShmUnmap: None,
    xFetch: None,
    xUnfetch: None,
};

/// # Safety
/// `file` must be a `CowFile` that `x_open` initialised and `x_close` has not
/// yet released.
unsafe fn fork_file<'a>(file: *mut ffi::sqlite3_file) -> &'a ForkFile {
    // SAFETY: guaranteed by the caller: `file` is a CowFile that x_open
    // initialised.
    let raw = unsafe { (*file.cast::<CowFile>()).file };
    // SAFETY: x_open stored a pointer from Arc::into_raw, and the reference
    // it stands for keeps the ForkFile alive until x_close.
    unsafe { &*raw }
}

/// # Safety
/// `vfs` must be a struct `forklite_vfs` made, on its own or as the first field
/// of a [`BudgetedVfs`].
unsafe fn default_vfs(vfs: *mut ffi::sqlite3_vfs) -> *mut ffi::sqlite3_vfs {
    // SAFETY: `forklite_vfs` set pAppData to the default VFS of the SQLite the
    // struct was then registered with.
    unsafe { (*vfs).pAppData.cast() }
}

/// The number a file name of this VFS was published under.
pub(crate) fn parse_file_id(name: &CStr) -> Option<u64> {
    name.to_str().ok()?.strip_prefix(FILE_PREFIX)?.parse().ok()
}

unsafe extern "C" fn x_open(
    _vfs: *mut ffi::sqlite3_vfs,
    name: ffi::sqlite3_filename,
    file: *mut ffi::sqlite3_file,
    flags: c_int,
    out_flags: *mut c_int,
) -> c_int {
    // SAFETY: the arguments are passed on as SQLite gave them.
    unsafe { open(name, file, flags, out_flags, None) }
}

/// `xOpen` of a [`BudgetedVfs`], and of no other VFS.
unsafe extern "C" fn x_open_budgeted(
    vfs: *mut ffi::sqlite3_vfs,
    name: ffi::sqlite3_filename,
    file: *mut ffi::sqlite3_file,
    flags: c_int,
    out_flags: *mut c_int,
) -> c_int {
    // SAFETY: SQLite passes the VFS the file is opened on, and this
    // callback is set only in the `base` of a `BudgetedVfs`: the first
    // field of a `repr(C)` struct, in a cell that has the layout of what it
    // holds. SQLite was given the pointer `BudgetedVfs::as_sqlite` makes,
    // which is to the whole struct. So `vfs` points to a `BudgetedVfs`,
    // which is never freed, and `budget` is not changed after the struct is
    // made.
    let budget = unsafe { &(*vfs.cast::<BudgetedVfs>()).budget };
    // SAFETY: the arguments are passed on as SQLite gave them.
    unsafe { open(name, file, flags, out_flags, Some(budget)) }
}

/// What `xOpen` does. With a budget, the nameless files charge to it; a
/// main file was made with its budget by whoever published it.
///
/// # Safety
/// `name`, `file`, `flags` and `out_flags` are the arguments of an `xOpen`
/// call by SQLite.
unsafe fn open(
    name: ffi::sqlite3_filename,
    file: *mut ffi::sqlite3_file,
    flags: c_int,
    out_flags: *mut c_int,
    budget: Option<&Arc<Budget>>,
) -> c_int {
    let cow = file.cast::<CowFile>();
    // SAFETY: SQLite passes szOsFile writable bytes. pMethods must be null
    // on failure so SQLite does not call xClose.
    unsafe { (*cow).base.pMethods = ptr::null() };
    // SAFETY: the same allocation.
    unsafe { (*cow).file = ptr::null() };
    let target = if flags & ffi::SQLITE_OPEN_MAIN_DB != 0 {
        if name.is_null() {
            return ffi::SQLITE_CANTOPEN;
        }
        // SAFETY: a non-null name is a NUL-terminated string owned by SQLite.
        let id = parse_file_id(unsafe { CStr::from_ptr(name) });
        // The name is taken as it is opened. A second open of it finds
        // nothing: an `ATTACH` in somebody's SQL, for example, which would
        // otherwise put two connections on one file, each writing under the
        // other's page cache.
        match id.and_then(|id| registry().lock().remove(&id)) {
            Some(target) => target,
            None => return ffi::SQLITE_CANTOPEN,
        }
    } else if name.is_null() {
        // Anonymous temporary file, private to this handle.
        ForkFile::with(PageTable::new(), budget.cloned())
    } else {
        // Named journals and WAL files are not supported: the connection
        // must stay in journal_mode=MEMORY.
        return ffi::SQLITE_CANTOPEN;
    };
    // SAFETY: same allocation as above. The reference `into_raw` hands over
    // is given back in x_close.
    #[expect(clippy::disallowed_methods, reason = "SQLite's file handle owns one reference")]
    unsafe {
        (*cow).file = Arc::into_raw(target)
    };
    // SAFETY: same allocation. From here on SQLite calls xClose.
    unsafe { (*cow).base.pMethods = &IO_METHODS };
    if !out_flags.is_null() {
        // SAFETY: a non-null `out_flags` is a valid out pointer.
        unsafe { *out_flags = flags };
    }
    ffi::SQLITE_OK
}

unsafe extern "C" fn x_close(file: *mut ffi::sqlite3_file) -> c_int {
    let cow = file.cast::<CowFile>();
    // SAFETY: `file` is the CowFile x_open initialised.
    let raw = unsafe { (*cow).file };
    if !raw.is_null() {
        // SAFETY: x_open stored a pointer from Arc::into_raw; it is released
        // exactly once, here, and nulled below.
        #[expect(clippy::disallowed_methods, reason = "the reference x_open handed to SQLite")]
        drop(unsafe { Arc::from_raw(raw) });
        // SAFETY: the same allocation as the read above.
        unsafe { (*cow).file = ptr::null() };
    }
    ffi::SQLITE_OK
}

unsafe extern "C" fn x_read(
    file: *mut ffi::sqlite3_file,
    buf: *mut c_void,
    amount: c_int,
    offset: ffi::sqlite3_int64,
) -> c_int {
    // A negative amount or offset is refused.
    let (Ok(len), Ok(at)) = (usize::try_from(amount), u64::try_from(offset)) else {
        return ffi::SQLITE_IOERR_READ;
    };
    // SAFETY: SQLite guarantees `buf` points to `amount` writable bytes.
    let buf = unsafe { std::slice::from_raw_parts_mut(buf.cast::<u8>(), len) };
    // SAFETY: `file` is an open CowFile.
    let target = unsafe { fork_file(file) };
    let _probe = crate::probe::span(crate::probe::Phase::VfsRead);
    if offset == VERSION_OFFSET
        && amount == VERSION_LEN
        && target.force_cache_reset.swap(false, Ordering::AcqRel)
    {
        buf.copy_from_slice(&IMPOSSIBLE_VERSION);
        return ffi::SQLITE_OK;
    }
    let table = target.table.lock();
    let got = table.read_at(at, buf);
    if got < buf.len() {
        // SQLite requires the unread tail to be zero-filled.
        buf[got..].fill(0);
        return ffi::SQLITE_IOERR_SHORT_READ;
    }
    ffi::SQLITE_OK
}

unsafe extern "C" fn x_write(
    file: *mut ffi::sqlite3_file,
    buf: *const c_void,
    amount: c_int,
    offset: ffi::sqlite3_int64,
) -> c_int {
    // A negative amount or offset is refused.
    let (Ok(len), Ok(at)) = (usize::try_from(amount), u64::try_from(offset)) else {
        return ffi::SQLITE_IOERR_WRITE;
    };
    // SAFETY: SQLite guarantees `buf` points to `amount` readable bytes.
    let data = unsafe { std::slice::from_raw_parts(buf.cast::<u8>(), len) };
    let _probe = crate::probe::span(crate::probe::Phase::VfsWrite);
    // SAFETY: `file` is an open CowFile.
    unsafe { fork_file(file) }.write(at, data)
}

unsafe extern "C" fn x_truncate(file: *mut ffi::sqlite3_file, size: ffi::sqlite3_int64) -> c_int {
    // A negative size is refused.
    let Ok(size) = u64::try_from(size) else {
        return ffi::SQLITE_IOERR_TRUNCATE;
    };
    // SAFETY: `file` is an open CowFile.
    unsafe { fork_file(file) }.truncate(size)
}

unsafe extern "C" fn x_sync(_file: *mut ffi::sqlite3_file, _flags: c_int) -> c_int {
    ffi::SQLITE_OK
}

unsafe extern "C" fn x_file_size(
    file: *mut ffi::sqlite3_file,
    size: *mut ffi::sqlite3_int64,
) -> c_int {
    // SAFETY: `file` is an open CowFile.
    let bytes = unsafe { fork_file(file) }.table.lock().size();
    // The page table holds at most 512 GiB, far below what SQLite's signed
    // size can say.
    let Ok(bytes) = ffi::sqlite3_int64::try_from(bytes) else {
        return ffi::SQLITE_IOERR_FSTAT;
    };
    // SAFETY: `size` is a valid out pointer.
    unsafe { *size = bytes };
    ffi::SQLITE_OK
}

// One connection per file, so file locks have nothing to exclude. The level
// is recorded because it tells whether the connection is idle, and because the
// first write lock that is let go tells how the transaction of a call ended:
// with a commit, which SQLite announced (`x_file_control`), or rolled back.
// In the exclusive locking mode SQLite keeps its lock, and nothing is seen.
unsafe extern "C" fn x_lock(file: *mut ffi::sqlite3_file, level: c_int) -> c_int {
    // SAFETY: `file` is an open CowFile.
    unsafe { fork_file(file) }.lock_level.fetch_max(level, Ordering::AcqRel);
    ffi::SQLITE_OK
}

unsafe extern "C" fn x_unlock(file: *mut ffi::sqlite3_file, level: c_int) -> c_int {
    // SAFETY: `file` is an open CowFile.
    let file = unsafe { fork_file(file) };
    // Loads and stores and no exchange: one thread at a time uses a connection.
    if file.lock_level.load(Ordering::Relaxed) > ffi::SQLITE_LOCK_SHARED
        && file.transaction.load(Ordering::Relaxed) == WATCHED
    {
        file.transaction.store(ROLLED_BACK, Ordering::Relaxed);
    }
    file.lock_level.store(level, Ordering::Release);
    ffi::SQLITE_OK
}

unsafe extern "C" fn x_check_reserved_lock(
    _file: *mut ffi::sqlite3_file,
    out: *mut c_int,
) -> c_int {
    // SAFETY: `out` is a valid out pointer.
    unsafe { *out = 0 };
    ffi::SQLITE_OK
}

unsafe extern "C" fn x_file_control(
    file: *mut ffi::sqlite3_file,
    op: c_int,
    _arg: *mut c_void,
) -> c_int {
    // SQLite sends this once a transaction is committed, before it lets the
    // lock go, and goes on when it is not known. The transaction of the call
    // is over then, and what the caller begins after it is the caller's.
    if op == ffi::SQLITE_FCNTL_COMMIT_PHASETWO {
        // SAFETY: `file` is an open CowFile.
        let file = unsafe { fork_file(file) };
        if file.transaction.load(Ordering::Relaxed) == WATCHED {
            file.transaction.store(NOT_WATCHED, Ordering::Relaxed);
        }
    }
    ffi::SQLITE_NOTFOUND
}

unsafe extern "C" fn x_sector_size(_file: *mut ffi::sqlite3_file) -> c_int {
    SECTOR_SIZE
}

unsafe extern "C" fn x_device_characteristics(_file: *mut ffi::sqlite3_file) -> c_int {
    // Same set SQLite's own in-memory VFS reports.
    ffi::SQLITE_IOCAP_ATOMIC
        | ffi::SQLITE_IOCAP_POWERSAFE_OVERWRITE
        | ffi::SQLITE_IOCAP_SAFE_APPEND
        | ffi::SQLITE_IOCAP_SEQUENTIAL
}

unsafe extern "C" fn x_delete(
    _vfs: *mut ffi::sqlite3_vfs,
    _name: *const c_char,
    _sync_dir: c_int,
) -> c_int {
    ffi::SQLITE_OK
}

unsafe extern "C" fn x_access(
    _vfs: *mut ffi::sqlite3_vfs,
    _name: *const c_char,
    _flags: c_int,
    out: *mut c_int,
) -> c_int {
    // No journal, WAL or other side file ever exists.
    // SAFETY: `out` is a valid out pointer.
    unsafe { *out = 0 };
    ffi::SQLITE_OK
}

unsafe extern "C" fn x_full_pathname(
    _vfs: *mut ffi::sqlite3_vfs,
    name: *const c_char,
    out_len: c_int,
    out: *mut c_char,
) -> c_int {
    // SAFETY: `name` is a NUL-terminated string owned by SQLite.
    let bytes = unsafe { CStr::from_ptr(name) }.to_bytes_with_nul();
    // A negative length is refused, like one that is too short.
    let Ok(room) = usize::try_from(out_len) else {
        return ffi::SQLITE_CANTOPEN;
    };
    if bytes.len() > room {
        return ffi::SQLITE_CANTOPEN;
    }
    // SAFETY: `out` has `out_len` writable bytes, which the check above
    // found to be at least `bytes.len()`, and it is a buffer SQLite
    // allocated for the result, apart from `name`.
    unsafe { ptr::copy_nonoverlapping(bytes.as_ptr().cast::<c_char>(), out, bytes.len()) };
    ffi::SQLITE_OK
}

unsafe extern "C" fn x_randomness(
    vfs: *mut ffi::sqlite3_vfs,
    len: c_int,
    out: *mut c_char,
) -> c_int {
    // SAFETY: `vfs` is a struct `forklite_vfs` made, whoever registered it.
    let base = unsafe { default_vfs(vfs) };
    // SAFETY: `base` is the VFS our struct was made over, which lasts as
    // long as the SQLite that calls this. One field is read through the raw pointer.
    match unsafe { (*base).xRandomness } {
        // SAFETY: the callback of that VFS, called with it and with the
        // arguments SQLite passed, unchanged.
        Some(f) => unsafe { f(base, len, out) },
        None => 0,
    }
}

unsafe extern "C" fn x_sleep(vfs: *mut ffi::sqlite3_vfs, micros: c_int) -> c_int {
    // SAFETY: `vfs` is a struct `forklite_vfs` made, whoever registered it.
    let base = unsafe { default_vfs(vfs) };
    // SAFETY: `base` is the VFS our struct was made over, which lasts as
    // long as the SQLite that calls this. One field is read through the raw pointer.
    match unsafe { (*base).xSleep } {
        // SAFETY: the callback of that VFS, called with it and with the
        // argument SQLite passed, unchanged.
        Some(f) => unsafe { f(base, micros) },
        None => 0,
    }
}

unsafe extern "C" fn x_current_time(vfs: *mut ffi::sqlite3_vfs, out: *mut f64) -> c_int {
    // SAFETY: `vfs` is a struct `forklite_vfs` made, whoever registered it.
    let base = unsafe { default_vfs(vfs) };
    // SAFETY: `base` is the VFS our struct was made over, which lasts as
    // long as the SQLite that calls this. One field is read through the raw pointer.
    match unsafe { (*base).xCurrentTime } {
        // SAFETY: the callback of that VFS, called with it and with the
        // argument SQLite passed, unchanged.
        Some(f) => unsafe { f(base, out) },
        None => ffi::SQLITE_ERROR,
    }
}

unsafe extern "C" fn x_current_time_int64(
    vfs: *mut ffi::sqlite3_vfs,
    out: *mut ffi::sqlite3_int64,
) -> c_int {
    // SAFETY: `vfs` is a struct `forklite_vfs` made, whoever registered it.
    let base = unsafe { default_vfs(vfs) };
    // SAFETY: `base` is the VFS our struct was made over, which lasts as
    // long as the SQLite that calls this. The version is read through the raw pointer.
    if unsafe { (*base).iVersion } < 2 {
        // It has no such field. That of the platform has, and an application
        // can have made another the default.
        return ffi::SQLITE_ERROR;
    }
    // SAFETY: as for the version, which says that the field is there.
    match unsafe { (*base).xCurrentTimeInt64 } {
        // SAFETY: the callback of that VFS, called with it and with the
        // argument SQLite passed, unchanged.
        Some(f) => unsafe { f(base, out) },
        None => ffi::SQLITE_ERROR,
    }
}

unsafe extern "C" fn x_get_last_error(
    vfs: *mut ffi::sqlite3_vfs,
    len: c_int,
    out: *mut c_char,
) -> c_int {
    // SAFETY: `vfs` is a struct `forklite_vfs` made, whoever registered it.
    let base = unsafe { default_vfs(vfs) };
    // SAFETY: `base` is the VFS our struct was made over, which lasts as
    // long as the SQLite that calls this. One field is read through the raw pointer.
    match unsafe { (*base).xGetLastError } {
        // SAFETY: the callback of that VFS, called with it and with the
        // arguments SQLite passed, unchanged.
        Some(f) => unsafe { f(base, len, out) },
        None => 0,
    }
}

/// The callbacks called the way SQLite calls them, with no SQLite: on a
/// buffer the size of a `CowFile`, through the table of methods `x_open`
/// leaves in it. Nothing here runs C code, so Miri can run all of it but
/// the one test that registers the VFS, and its leak check holds `x_close`
/// to giving back the reference `x_open` took.
#[cfg(test)]
mod tests {
    use super::*;
    use std::ffi::CString;
    use std::mem::MaybeUninit;

    const MAIN: c_int = ffi::SQLITE_OPEN_MAIN_DB | ffi::SQLITE_OPEN_READWRITE;
    const TEMP: c_int = ffi::SQLITE_OPEN_TEMP_DB | ffi::SQLITE_OPEN_READWRITE;

    /// What SQLite holds for an open file: `szOsFile` bytes of its own. They
    /// start uninitialised here, so that a callback that read them before
    /// `x_open` wrote them would be an error under Miri.
    struct Handle {
        memory: Box<MaybeUninit<CowFile>>,
    }

    impl Handle {
        /// Calls `x_open`. The name is given as bytes so that one that is
        /// not UTF-8 can be passed too.
        fn open(name: Option<&[u8]>, flags: c_int) -> (c_int, Handle) {
            let mut handle = Handle { memory: Box::new(MaybeUninit::uninit()) };
            let name = name.map(|name| CString::new(name).unwrap());
            let name = name.as_ref().map_or(ptr::null(), |name| name.as_ptr());
            let mut out_flags = -1;
            // SAFETY: `name` is null or a NUL-terminated string that outlives
            // the call, the file is a buffer of the size of a `CowFile`, and
            // `out_flags` is a valid out pointer. The callback does not read
            // its first argument.
            let rc = unsafe { x_open(ptr::null_mut(), name, handle.raw(), flags, &mut out_flags) };
            if rc == ffi::SQLITE_OK {
                assert_eq!(out_flags, flags);
            }
            (rc, handle)
        }

        fn opened(name: Option<&[u8]>, flags: c_int) -> Handle {
            let (rc, handle) = Handle::open(name, flags);
            assert_eq!(rc, ffi::SQLITE_OK);
            assert!(handle.methods().is_some());
            handle
        }

        /// Opens a nameless file as SQLite does for a connection that was
        /// opened on `vfs`: with the `xOpen` of a budgeted VFS.
        fn opened_on(vfs: &BudgetedVfs) -> Handle {
            let mut handle = Handle { memory: Box::new(MaybeUninit::uninit()) };
            let mut out_flags = -1;
            // SAFETY: the first argument is the pointer SQLite is given to
            // a `BudgetedVfs`, as it is when SQLite calls this. The name is
            // null, the file is a buffer of the size of a `CowFile`, and
            // `out_flags` is a valid out pointer.
            let rc = unsafe {
                x_open_budgeted(vfs.as_sqlite(), ptr::null(), handle.raw(), TEMP, &mut out_flags)
            };
            assert_eq!((rc, out_flags), (ffi::SQLITE_OK, TEMP));
            handle
        }

        fn raw(&mut self) -> *mut ffi::sqlite3_file {
            self.memory.as_mut_ptr().cast()
        }

        /// The table of methods, as SQLite reads it from the start of the
        /// buffer. `None` is how SQLite knows not to call `xClose`.
        fn methods(&self) -> Option<&'static ffi::sqlite3_io_methods> {
            // SAFETY: `x_open` wrote this field before anything else, on
            // every path, and a `Handle` exists only after `x_open` ran.
            let methods = unsafe { (*self.memory.as_ptr()).base.pMethods };
            // SAFETY: when it is not null it points to `IO_METHODS`, a
            // static.
            unsafe { methods.as_ref() }
        }

        /// The methods of a file that is open.
        fn io(&self) -> &'static ffi::sqlite3_io_methods {
            self.methods().unwrap()
        }

        fn close(&mut self) -> c_int {
            let close = self.io().xClose.unwrap();
            // SAFETY: the file is one `x_open` initialised.
            unsafe { close(self.raw()) }
        }

        /// Reads `len` bytes at `offset` into a buffer that held 0xAA.
        fn read(&mut self, offset: i64, len: usize) -> (c_int, Vec<u8>) {
            let mut buf = vec![0xAA; len];
            let read = self.io().xRead.unwrap();
            let amount = c_int::try_from(len).unwrap();
            // SAFETY: the file is open, and `buf` has `amount` writable
            // bytes.
            let rc = unsafe { read(self.raw(), buf.as_mut_ptr().cast(), amount, offset) };
            (rc, buf)
        }

        /// `xRead` with an amount that is not the length of a buffer.
        fn read_amount(&mut self, offset: i64, amount: c_int) -> c_int {
            let mut buf = [0xAA_u8; 8];
            let read = self.io().xRead.unwrap();
            // SAFETY: the file is open. The amounts passed here are
            // negative, or go with a negative offset, and the callback
            // refuses both before it touches the buffer.
            unsafe { read(self.raw(), buf.as_mut_ptr().cast(), amount, offset) }
        }

        fn write(&mut self, offset: i64, data: &[u8]) -> c_int {
            let write = self.io().xWrite.unwrap();
            let amount = c_int::try_from(data.len()).unwrap();
            // SAFETY: the file is open, and `data` has `amount` readable
            // bytes.
            unsafe { write(self.raw(), data.as_ptr().cast(), amount, offset) }
        }

        /// `xWrite` with a negative amount, which is refused before the
        /// buffer is read.
        fn write_amount(&mut self, offset: i64, amount: c_int) -> c_int {
            let data = [0_u8; 8];
            let write = self.io().xWrite.unwrap();
            // SAFETY: the file is open; see above for the buffer.
            unsafe { write(self.raw(), data.as_ptr().cast(), amount, offset) }
        }

        fn truncate(&mut self, size: i64) -> c_int {
            let truncate = self.io().xTruncate.unwrap();
            // SAFETY: the file is open.
            unsafe { truncate(self.raw(), size) }
        }

        fn size(&mut self) -> i64 {
            let mut size = -1;
            let file_size = self.io().xFileSize.unwrap();
            // SAFETY: the file is open, and `size` is a valid out pointer.
            let rc = unsafe { file_size(self.raw(), &mut size) };
            assert_eq!(rc, ffi::SQLITE_OK);
            size
        }

        fn lock(&mut self, level: c_int) -> c_int {
            let lock = self.io().xLock.unwrap();
            // SAFETY: the file is open.
            unsafe { lock(self.raw(), level) }
        }

        fn unlock(&mut self, level: c_int) -> c_int {
            let unlock = self.io().xUnlock.unwrap();
            // SAFETY: the file is open.
            unsafe { unlock(self.raw(), level) }
        }
    }

    impl Drop for Handle {
        /// SQLite calls `xClose` on every file whose methods are set, and so
        /// does a test that ends early.
        fn drop(&mut self) {
            if self.methods().is_some() {
                self.close();
            }
        }
    }

    /// A published file with `len` bytes of a pattern, and the bytes.
    fn published(len: usize) -> (Arc<ForkFile>, u64, CString, Vec<u8>) {
        let bytes: Vec<u8> = (0..len).map(|i| u8::try_from(i % 251).unwrap()).collect();
        let file = ForkFile::new(PageTable::from_bytes(&bytes).unwrap());
        let (id, name) = publish(file.clone());
        (file, id, CString::new(name).unwrap(), bytes)
    }

    #[test]
    fn a_published_file_opens_by_name_and_close_gives_the_reference_back() {
        let (file, id, name, bytes) = published(100);
        assert_eq!(Arc::strong_count(&file), 2, "the test and the registry");
        let mut handle = Handle::opened(Some(name.as_bytes()), MAIN);
        assert_eq!(Arc::strong_count(&file), 2, "the test and SQLite's handle");
        assert_eq!(handle.read(0, 100), (ffi::SQLITE_OK, bytes));

        // The name went with the open, so taking it away changes nothing,
        // and the open handle keeps working on the same file.
        unpublish(id);
        assert_eq!(Arc::strong_count(&file), 2);
        assert_eq!(Handle::open(Some(name.as_bytes()), MAIN).0, ffi::SQLITE_CANTOPEN);
        assert_eq!(handle.write(100, b"more"), ffi::SQLITE_OK);
        assert_eq!(file.table.lock().size(), 104);

        assert_eq!(handle.close(), ffi::SQLITE_OK);
        assert_eq!(Arc::strong_count(&file), 1, "close gave the reference back");
        // A second close finds nothing to release.
        assert_eq!(handle.close(), ffi::SQLITE_OK);
        assert_eq!(Arc::strong_count(&file), 1);
    }

    #[test]
    fn a_published_name_opens_once() {
        let (file, id, name, _) = published(0);
        let mut one = Handle::opened(Some(name.as_bytes()), MAIN);
        // The name is still "published" as far as its publisher knows, and
        // nobody else can open the file by it.
        let (rc, two) = Handle::open(Some(name.as_bytes()), MAIN);
        assert_eq!(rc, ffi::SQLITE_CANTOPEN);
        assert!(two.methods().is_none());
        assert_eq!(Arc::strong_count(&file), 2, "the test and the one handle");
        assert_eq!(one.write(0, b"mine"), ffi::SQLITE_OK);
        assert_eq!(one.read(0, 4), (ffi::SQLITE_OK, b"mine".to_vec()));
        unpublish(id);
        drop(one);
        assert_eq!(Arc::strong_count(&file), 1);
    }

    #[test]
    fn a_name_that_was_never_opened_is_given_back() {
        let (file, id, name, _) = published(0);
        assert_eq!(Arc::strong_count(&file), 2, "the test and the registry");
        unpublish(id);
        assert_eq!(Arc::strong_count(&file), 1);
        assert_eq!(Handle::open(Some(name.as_bytes()), MAIN).0, ffi::SQLITE_CANTOPEN);
    }

    #[test]
    fn a_name_nobody_published_does_not_open() {
        let (_file, id, name, _) = published(0);
        unpublish(id);
        let names: [Option<&[u8]>; 7] = [
            Some(name.as_bytes()),
            Some(b"forklite-"),
            Some(b"forklite-x"),
            Some(b"forklite--1"),
            Some(b"other-1"),
            Some(b"forklite-\xFF"),
            None,
        ];
        for name in names {
            let (rc, handle) = Handle::open(name, MAIN);
            assert_eq!(rc, ffi::SQLITE_CANTOPEN, "{name:?}");
            // SQLite must not call xClose on what did not open.
            assert!(handle.methods().is_none(), "{name:?}");
        }
    }

    #[test]
    fn a_file_without_a_name_is_private_and_a_named_side_file_is_refused() {
        let mut temp = Handle::opened(None, TEMP);
        let mut other = Handle::opened(None, TEMP);
        assert_eq!(temp.write(0, b"scratch"), ffi::SQLITE_OK);
        assert_eq!(temp.read(0, 7), (ffi::SQLITE_OK, b"scratch".to_vec()));
        assert_eq!(other.size(), 0);
        // Miri's leak check is what says the file is freed here.
        assert_eq!(temp.close(), ffi::SQLITE_OK);

        let journal = ffi::SQLITE_OPEN_MAIN_JOURNAL | ffi::SQLITE_OPEN_READWRITE;
        let (rc, handle) = Handle::open(Some(b"forklite-1-journal"), journal);
        assert_eq!(rc, ffi::SQLITE_CANTOPEN);
        assert!(handle.methods().is_none());
    }

    #[test]
    fn a_read_past_the_end_is_short_and_filled_with_zeros() {
        let (_file, id, name, bytes) = published(5_000);
        let mut handle = Handle::opened(Some(name.as_bytes()), MAIN);
        unpublish(id);
        assert_eq!(handle.size(), 5_000);
        assert_eq!(handle.read(4_090, 10), (ffi::SQLITE_OK, bytes[4_090..4_100].to_vec()));

        // Across the end: what exists, then zeros where the buffer held 0xAA.
        let (rc, buf) = handle.read(4_990, 50);
        assert_eq!(rc, ffi::SQLITE_IOERR_SHORT_READ);
        assert_eq!(buf[..10], bytes[4_990..]);
        assert_eq!(buf[10..], [0; 40]);
        // Wholly past the end.
        assert_eq!(handle.read(9_000, 16), (ffi::SQLITE_IOERR_SHORT_READ, vec![0; 16]));
        // Nothing asked for, nothing missing.
        assert_eq!(handle.read(5_000, 0), (ffi::SQLITE_OK, Vec::new()));
    }

    #[test]
    fn a_write_lands_where_it_was_aimed_and_grows_the_file() {
        let mut handle = Handle::opened(None, TEMP);
        let page = vec![0x5A; PAGE_SIZE];
        assert_eq!(handle.write(i64::try_from(3 * PAGE_SIZE).unwrap(), &page), ffi::SQLITE_OK);
        assert_eq!(handle.size(), i64::try_from(4 * PAGE_SIZE).unwrap());
        // The hole before it reads as zeros.
        assert_eq!(handle.read(100, 8), (ffi::SQLITE_OK, vec![0; 8]));
        // A write across a page boundary.
        let at = i64::try_from(PAGE_SIZE).unwrap() - 2;
        assert_eq!(handle.write(at, b"span"), ffi::SQLITE_OK);
        assert_eq!(handle.read(at - 1, 6), (ffi::SQLITE_OK, b"\0span\0".to_vec()));
    }

    #[test]
    fn truncate_shortens_and_extends() {
        let (_file, id, name, bytes) = published(9_000);
        let mut handle = Handle::opened(Some(name.as_bytes()), MAIN);
        unpublish(id);
        assert_eq!(handle.truncate(4_500), ffi::SQLITE_OK);
        assert_eq!(handle.size(), 4_500);
        assert_eq!(handle.truncate(6_000), ffi::SQLITE_OK);
        assert_eq!(handle.size(), 6_000);
        let (rc, buf) = handle.read(4_490, 20);
        assert_eq!(rc, ffi::SQLITE_OK);
        assert_eq!(buf[..10], bytes[4_490..4_500]);
        // What was cut off does not come back with the length.
        assert_eq!(buf[10..], [0; 10]);
        assert_eq!(handle.truncate(0), ffi::SQLITE_OK);
        assert_eq!(handle.size(), 0);
    }

    /// A budgeted VFS as `Slot::take` makes one, but for SQLite: it is not
    /// registered, and only its budget is read.
    fn budgeted_vfs(limit: u64) -> BudgetedVfs {
        // SAFETY: an all-zero sqlite3_vfs is valid: null pointers and no
        // callbacks.
        let base: ffi::sqlite3_vfs = unsafe { std::mem::zeroed() };
        let vfs = BudgetedVfs {
            base: UnsafeCell::new(base),
            name: c"unregistered".into(),
            budget: Budget::new(),
        };
        vfs.budget.begin(limit);
        vfs
    }

    fn page_at(n: usize) -> i64 {
        i64::try_from(n.checked_mul(PAGE_SIZE).unwrap()).unwrap()
    }

    fn spent(peak: u64, written: u64, refused: bool) -> Spent {
        Spent { peak, written, refused }
    }

    /// SQLite's sorter writes its runs from worker threads, each to a file
    /// of its own, and the files of a connection share one budget.
    #[test]
    #[cfg_attr(
        all(miri, windows),
        ignore = "a thread that waits for the lock parks, which Miri cannot do on Windows"
    )]
    fn files_written_from_several_threads_never_hold_more_than_the_limit() {
        const THREADS: usize = 8;
        let (limit, pages, rounds) = if cfg!(miri) { (5, 3, 2) } else { (64, 40, 200) };
        let vfs = budgeted_vfs(limit);
        let budget = &vfs.budget;
        let page = vec![0x5A; PAGE_SIZE];
        for _ in 0..rounds {
            // No file is closed before every write is over: a closed file
            // gives its pages back, and they would be allocated again.
            let all_written = std::sync::Barrier::new(THREADS);
            let (allocated, most) = std::thread::scope(|scope| {
                let writers: Vec<_> = (0..THREADS)
                    .map(|_| {
                        scope.spawn(|| {
                            let mut file = Handle::opened_on(&vfs);
                            let (mut mine, mut most) = (0_u64, 0_u64);
                            for n in 0..pages {
                                if file.write(page_at(n), &page) == ffi::SQLITE_OK {
                                    mine += 1;
                                }
                                most = most.max(budget.held());
                            }
                            // Nothing above fails the test: a thread that
                            // did not come here would leave the others
                            // waiting for it.
                            all_written.wait();
                            // The file is closed with the handle, and gives
                            // back what it allocated.
                            (mine, most)
                        })
                    })
                    .collect();
                writers
                    .into_iter()
                    .map(|writer| writer.join().unwrap())
                    .fold((0_u64, 0_u64), |(allocated, most), (mine, seen)| {
                        (allocated + mine, most.max(seen))
                    })
            });
            // Every writer wanted more than its share, so the limit was
            // reached and never passed, and a page was charged once.
            assert!(most <= limit, "the files held {most} pages with a limit of {limit}");
            assert_eq!(allocated, limit, "pages the files allocated, against the limit");
            assert_eq!(budget.spent().peak, limit);
            assert_eq!(budget.held(), 0, "every file is closed");
            budget.begin(limit);
        }
    }

    #[test]
    fn a_nameless_file_of_a_budgeted_vfs_charges_the_pages_it_allocates() {
        let vfs = budgeted_vfs(4);
        let budget = &vfs.budget;
        let mut file = Handle::opened_on(&vfs);
        let page = vec![0x5A; PAGE_SIZE];
        for n in 0..3 {
            assert_eq!(file.write(page_at(n), &page), ffi::SQLITE_OK);
        }
        assert_eq!((budget.held(), budget.spent()), (3, spent(3, 3, false)));
        // Written again, whole and in part: the pages are the file's
        // already. The writes are counted and the pages are not.
        assert_eq!(file.write(page_at(1), &vec![0xA5; PAGE_SIZE]), ffi::SQLITE_OK);
        assert_eq!(file.write(page_at(2) + 9, b"part"), ffi::SQLITE_OK);
        assert_eq!((budget.held(), budget.spent()), (3, spent(3, 5, false)));
        // Two pages more with room for one: the first is written, and the
        // file ends after it. The second is not, and is not counted as
        // written.
        assert_eq!(file.write(page_at(3), &vec![0x11; 2 * PAGE_SIZE]), ffi::SQLITE_FULL);
        assert_eq!((budget.held(), budget.spent()), (4, spent(4, 6, true)));
        assert_eq!(file.size(), page_at(4));
        assert_eq!(file.read(page_at(3), 4), (ffi::SQLITE_OK, vec![0x11; 4]));
        // With no room a page the file has is still written, and no other.
        assert_eq!(file.write(page_at(0), &vec![0x22; PAGE_SIZE]), ffi::SQLITE_OK);
        assert_eq!(file.write(page_at(9), b"x"), ffi::SQLITE_FULL);
        assert_eq!(file.size(), page_at(4));
        // A cut gives back the pages it frees, and a second file of the
        // connection has that room.
        assert_eq!(file.truncate(page_at(1)), ffi::SQLITE_OK);
        assert_eq!(budget.held(), 1);
        let mut other = Handle::opened_on(&vfs);
        assert_eq!(other.write(0, &vec![0x33; 3 * PAGE_SIZE]), ffi::SQLITE_OK);
        assert_eq!(other.write(page_at(3), &page), ffi::SQLITE_FULL);
        assert_eq!(budget.held(), 4);
        // A file that is closed holds nothing.
        assert_eq!(other.close(), ffi::SQLITE_OK);
        assert_eq!(budget.held(), 1);
        assert_eq!(file.close(), ffi::SQLITE_OK);
        // Ten pages were written to: the two writes that were refused
        // whole wrote none.
        assert_eq!((budget.held(), budget.spent()), (0, spent(4, 10, true)));
        // The next call starts its own count, with the room it is given.
        budget.begin(2);
        assert_eq!((budget.held(), budget.spent()), (0, spent(0, 0, false)));
        let mut file = Handle::opened_on(&vfs);
        assert_eq!(file.write(0, &vec![0x44; 2 * PAGE_SIZE]), ffi::SQLITE_OK);
        assert_eq!(file.write(page_at(2), &page), ffi::SQLITE_FULL);
        // A file left open across calls keeps what it holds, and the count
        // of the call after starts from there.
        budget.begin(3);
        assert_eq!((budget.held(), budget.spent()), (2, spent(2, 0, false)));
        assert_eq!(file.write(page_at(2), &page), ffi::SQLITE_OK);
        assert_eq!(file.write(page_at(3), &page), ffi::SQLITE_FULL);
    }

    #[test]
    fn a_main_file_charges_what_it_copies_from_its_snapshot_until_it_is_rebound() {
        let budget = Budget::new();
        budget.begin(2);
        let bytes: Vec<u8> = (0..4 * PAGE_SIZE).map(|i| u8::try_from(i % 251).unwrap()).collect();
        let snapshot = PageTable::from_bytes(&bytes).unwrap();
        let file = ForkFile::budgeted(snapshot.clone(), budget.clone());
        let (id, name) = publish(file.clone());
        let mut handle = Handle::opened(Some(name.as_bytes()), MAIN);
        unpublish(id);
        // The pages of the snapshot are not the file's: none is charged.
        assert_eq!(budget.held(), 0);
        // The bytes a page of the snapshot holds, written back: the page
        // stays the snapshot's. A rollback does this with no room left.
        assert_eq!(handle.write(page_at(1), &bytes[PAGE_SIZE..2 * PAGE_SIZE]), ffi::SQLITE_OK);
        assert_eq!((budget.held(), budget.spent()), (0, spent(0, 1, false)));
        // Other bytes copy the page, once.
        assert_eq!(handle.write(page_at(0) + 5, b"changed"), ffi::SQLITE_OK);
        assert_eq!(handle.write(page_at(0) + 50, b"again"), ffi::SQLITE_OK);
        assert_eq!(handle.write(page_at(1), &vec![1; PAGE_SIZE]), ffi::SQLITE_OK);
        assert_eq!((budget.held(), budget.spent()), (2, spent(2, 4, false)));
        assert_eq!(handle.write(page_at(2), &vec![2; PAGE_SIZE]), ffi::SQLITE_FULL);
        // The page that was refused is the snapshot's still, here and
        // there, and what a rollback writes to it goes through.
        assert_eq!(handle.read(page_at(2), 8).1, bytes[2 * PAGE_SIZE..][..8]);
        assert_eq!(handle.write(page_at(2), &bytes[2 * PAGE_SIZE..3 * PAGE_SIZE]), ffi::SQLITE_OK);
        assert_eq!(handle.write(page_at(1), &bytes[PAGE_SIZE..2 * PAGE_SIZE]), ffi::SQLITE_OK);
        assert_eq!(snapshot.to_bytes(), bytes);
        assert_eq!((budget.held(), budget.spent()), (2, spent(2, 6, true)));
        // A cut in the middle of a page of the snapshot copies the page to
        // clear its end: it is charged, with room or without.
        assert_eq!(handle.truncate(page_at(3) + 100), ffi::SQLITE_OK);
        assert_eq!(budget.held(), 3);
        assert_eq!(handle.truncate(page_at(3)), ffi::SQLITE_OK);
        assert_eq!(budget.held(), 2);
        // Pointed at other contents, the file holds nothing of its own.
        file.rebind(PageTable::new(), false);
        assert_eq!(budget.held(), 0);
        file.rebind(snapshot.clone(), false);
        budget.begin(1);
        assert_eq!(handle.write(page_at(3), &vec![3; PAGE_SIZE]), ffi::SQLITE_OK);
        assert_eq!(budget.held(), 1);
        // Closed by SQLite, and then let go by the connection's owner.
        assert_eq!(handle.close(), ffi::SQLITE_OK);
        assert_eq!(budget.held(), 1);
        drop(file);
        assert_eq!(budget.held(), 0);
        assert_eq!(snapshot.to_bytes(), bytes);
    }

    #[test]
    fn a_cut_gives_back_no_more_than_the_file_was_charged() {
        let budget = Budget::new();
        budget.begin(10);
        let snapshot = PageTable::from_bytes(&vec![7; 4 * PAGE_SIZE]).unwrap();
        let file = ForkFile::budgeted(snapshot.clone(), budget.clone());
        assert_eq!(file.write(0, &[1; PAGE_SIZE]), ffi::SQLITE_OK);
        // Another file of the connection holds two pages.
        let other = ForkFile::with(PageTable::new(), Some(budget.clone()));
        assert_eq!(other.write(0, &[2; 2 * PAGE_SIZE]), ffi::SQLITE_OK);
        assert_eq!(budget.held(), 3);
        // The snapshot goes, and its pages are the file's alone without
        // having been charged. Cutting them all gives back the one that
        // was, and leaves what the other file holds.
        drop(snapshot);
        assert_eq!(file.truncate(0), ffi::SQLITE_OK);
        assert_eq!(budget.held(), 2);
        drop(other);
        assert_eq!(budget.held(), 0);
    }

    #[test]
    fn a_cut_after_the_snapshot_is_gone_keeps_the_charge_of_a_page_that_stays() {
        let budget = Budget::new();
        budget.begin(10);
        let snapshot = PageTable::from_bytes(&vec![7; 4 * PAGE_SIZE]).unwrap();
        let file = ForkFile::budgeted(snapshot.clone(), budget.clone());
        assert_eq!(file.write(0, &[1; PAGE_SIZE]), ffi::SQLITE_OK);
        assert_eq!(budget.held(), 1);
        // The three other pages are the file's alone and were never
        // charged. A cut that frees them frees nothing that was.
        drop(snapshot);
        assert_eq!(file.truncate(u64::try_from(PAGE_SIZE).unwrap()), ffi::SQLITE_OK);
        assert_eq!(budget.held(), 1, "the page the file allocated is still in it");
        // The page that was charged goes with the next cut.
        assert_eq!(file.truncate(0), ffi::SQLITE_OK);
        assert_eq!(budget.held(), 0);
    }

    #[test]
    fn a_cut_that_cannot_tell_what_it_freed_errs_on_the_side_of_holding() {
        let budget = Budget::new();
        budget.begin(10);
        let snapshot = PageTable::from_bytes(&vec![7; 4 * PAGE_SIZE]).unwrap();
        let file = ForkFile::budgeted(snapshot.clone(), budget.clone());
        let last = u64::try_from(3 * PAGE_SIZE).unwrap();
        assert_eq!(file.write(last, &[1; PAGE_SIZE]), ffi::SQLITE_OK);
        drop(snapshot);
        // The page that was charged is the one that is cut. The file cannot
        // know, and keeps the charge until it is bound again.
        assert_eq!(file.truncate(last), ffi::SQLITE_OK);
        assert_eq!(budget.held(), 1);
        file.rebind(PageTable::new(), false);
        assert_eq!(budget.held(), 0);
    }

    #[test]
    fn a_file_without_a_budget_is_not_counted() {
        let vfs = budgeted_vfs(1);
        // Opened with the `xOpen` of the forklite VFS: no budget.
        let mut plain = Handle::opened(None, TEMP);
        assert_eq!(plain.write(0, &vec![1; 3 * PAGE_SIZE]), ffi::SQLITE_OK);
        assert_eq!(plain.truncate(0), ffi::SQLITE_OK);
        assert_eq!((vfs.budget.held(), vfs.budget.spent()), (0, spent(0, 0, false)));
    }

    #[test]
    #[cfg_attr(miri, ignore = "calls into SQLite, which Miri cannot run")]
    fn a_slot_is_a_registered_vfs_of_its_own_and_is_used_again_once_given_back() {
        let (one, other) = (Slot::take().unwrap(), Slot::take().unwrap());
        assert_ne!(one.vfs_name(), other.vfs_name());
        assert!(!Arc::ptr_eq(one.budget(), other.budget()));
        for slot in [&one, &other] {
            let name = slot.vfs_name();
            // The part no other copy of the crate has is in it.
            assert!(name.to_bytes().starts_with(super::name().to_bytes()), "{name:?}");
            // SAFETY: the name is a NUL-terminated string.
            let found = unsafe { ffi::sqlite3_vfs_find(name.as_ptr()) };
            assert_eq!(found, slot.0.as_sqlite());
            // SAFETY: SQLite returned the struct `Slot::take` leaked, which
            // is never freed.
            let vfs = unsafe { &*found };
            assert_eq!(usize::try_from(vfs.szOsFile).unwrap(), size_of::<CowFile>());
            assert!(vfs.xOpen.is_some_and(|open| ptr::fn_addr_eq(open, x_open_budgeted as XOpen)));
            assert!(vfs.xRandomness.is_some() && !vfs.pAppData.is_null());
            // SAFETY: `zName` points into the name the struct holds.
            assert_eq!(unsafe { CStr::from_ptr(vfs.zName) }, name);
        }
        // The forklite VFS itself opens without a budget.
        // SAFETY: the name is a NUL-terminated string.
        let main = unsafe { ffi::sqlite3_vfs_find(name().as_ptr()) };
        // SAFETY: `register` leaked the struct, which is never freed.
        let open = unsafe { (*main).xOpen };
        assert!(open.is_some_and(|open| ptr::fn_addr_eq(open, x_open as XOpen)));

        let names = [one.vfs_name().to_owned(), other.vfs_name().to_owned()];
        drop((one, other));
        // No other test of this binary takes a slot, so these are the two.
        let again = (Slot::take().unwrap(), Slot::take().unwrap());
        let mut got = [again.0.vfs_name().to_owned(), again.1.vfs_name().to_owned()];
        got.sort();
        let mut names = names;
        names.sort();
        assert_eq!(got, names);
    }

    /// The type of `xOpen`.
    type XOpen = unsafe extern "C" fn(
        *mut ffi::sqlite3_vfs,
        ffi::sqlite3_filename,
        *mut ffi::sqlite3_file,
        c_int,
        *mut c_int,
    ) -> c_int;

    #[test]
    fn negative_amounts_offsets_and_sizes_are_refused() {
        let mut handle = Handle::opened(None, TEMP);
        assert_eq!(handle.write(0, b"12345678"), ffi::SQLITE_OK);
        assert_eq!(handle.read_amount(0, -1), ffi::SQLITE_IOERR_READ);
        assert_eq!(handle.read_amount(-1, 8), ffi::SQLITE_IOERR_READ);
        assert_eq!(handle.write_amount(0, -1), ffi::SQLITE_IOERR_WRITE);
        assert_eq!(handle.write_amount(-1, 8), ffi::SQLITE_IOERR_WRITE);
        assert_eq!(handle.truncate(-1), ffi::SQLITE_IOERR_TRUNCATE);
        // Nothing of it reached the file.
        assert_eq!(handle.read(0, 8), (ffi::SQLITE_OK, b"12345678".to_vec()));
        assert_eq!(handle.size(), 8);
    }

    #[test]
    fn a_file_larger_than_the_table_holds_is_full() {
        let mut handle = Handle::opened(None, TEMP);
        assert_eq!(handle.write(i64::MAX - 8, b"x"), ffi::SQLITE_FULL);
        assert_eq!(handle.write(i64::MAX, b"x"), ffi::SQLITE_FULL);
        assert_eq!(handle.truncate(i64::MAX), ffi::SQLITE_FULL);
        assert_eq!(handle.size(), 0);
    }

    #[test]
    fn the_lock_level_says_when_the_connection_is_idle() {
        let (file, id, name, _) = published(0);
        let mut handle = Handle::opened(Some(name.as_bytes()), MAIN);
        unpublish(id);
        assert!(file.is_unlocked());
        assert_eq!(handle.lock(ffi::SQLITE_LOCK_SHARED), ffi::SQLITE_OK);
        assert!(!file.is_unlocked());
        assert_eq!(handle.lock(ffi::SQLITE_LOCK_EXCLUSIVE), ffi::SQLITE_OK);
        // Asking again for a lower lock does not give the higher one up.
        assert_eq!(handle.lock(ffi::SQLITE_LOCK_SHARED), ffi::SQLITE_OK);
        assert_eq!(file.lock_level.load(Ordering::Acquire), ffi::SQLITE_LOCK_EXCLUSIVE);
        assert_eq!(handle.unlock(ffi::SQLITE_LOCK_SHARED), ffi::SQLITE_OK);
        assert!(!file.is_unlocked());
        assert_eq!(handle.unlock(ffi::SQLITE_LOCK_NONE), ffi::SQLITE_OK);
        assert!(file.is_unlocked());
    }

    #[test]
    fn the_first_write_lock_let_go_tells_a_rollback_from_a_commit() {
        let (file, id, name, _) = published(0);
        let mut handle = Handle::opened(Some(name.as_bytes()), MAIN);
        unpublish(id);
        let control = handle.io().xFileControl.unwrap();
        let commit = Some(ffi::SQLITE_FCNTL_COMMIT_PHASETWO);
        for (watch, held, op, expected) in [
            // Nothing is watched before the first call.
            (false, ffi::SQLITE_LOCK_RESERVED, None, false),
            (true, ffi::SQLITE_LOCK_SHARED, None, false),
            (false, ffi::SQLITE_LOCK_RESERVED, None, true),
            // No later commit takes that back, and the next call does.
            (false, ffi::SQLITE_LOCK_RESERVED, commit, true),
            (true, ffi::SQLITE_LOCK_RESERVED, commit, false),
            // What follows a commit is not of the transaction of the call.
            (false, ffi::SQLITE_LOCK_RESERVED, None, false),
            // And a commit says nothing for the next call.
            (true, ffi::SQLITE_LOCK_EXCLUSIVE, Some(ffi::SQLITE_FCNTL_SYNC), true),
        ] {
            if watch {
                file.watch();
            }
            assert_eq!(handle.lock(held), ffi::SQLITE_OK);
            if let Some(op) = op {
                // SAFETY: an open file, and neither code has an argument here.
                let rc = unsafe { control(handle.raw(), op, ptr::null_mut()) };
                assert_eq!(rc, ffi::SQLITE_NOTFOUND);
            }
            assert_eq!(handle.unlock(ffi::SQLITE_LOCK_SHARED), ffi::SQLITE_OK);
            assert_eq!(handle.unlock(ffi::SQLITE_LOCK_NONE), ffi::SQLITE_OK);
            assert_eq!(file.was_rolled_back(), expected, "{watch}, {held}, {op:?}");
        }
    }

    #[test]
    fn the_version_read_after_a_rebind_is_forged_once() {
        let (file, id, name, old) = published(200);
        let mut handle = Handle::opened(Some(name.as_bytes()), MAIN);
        unpublish(id);
        let version = |bytes: &[u8]| bytes[24..40].to_vec();
        assert_eq!(handle.read(VERSION_OFFSET, 16), (ffi::SQLITE_OK, version(&old)));

        let new: Vec<u8> = old.iter().map(|byte| byte ^ 0xFF).collect();
        file.rebind(PageTable::from_bytes(&new).unwrap(), true);
        // Any other read sees the new contents and leaves the forgery
        // waiting.
        assert_eq!(handle.read(0, 100), (ffi::SQLITE_OK, new[..100].to_vec()));
        assert_eq!(handle.read(VERSION_OFFSET, 8), (ffi::SQLITE_OK, new[24..32].to_vec()));
        assert_eq!(handle.read(VERSION_OFFSET, 16), (ffi::SQLITE_OK, IMPOSSIBLE_VERSION.to_vec()));
        // Once: the pager then reads the real page 1.
        assert_eq!(handle.read(VERSION_OFFSET, 16), (ffi::SQLITE_OK, version(&new)));

        // A rebind that leaves the cache to the caller forges nothing.
        file.rebind(PageTable::from_bytes(&old).unwrap(), false);
        assert_eq!(handle.read(VERSION_OFFSET, 16), (ffi::SQLITE_OK, version(&old)));
    }

    #[test]
    fn no_real_header_holds_the_forged_version() {
        // Bytes 4..8 of the version are the page count of the header, at
        // offset 28 of the file. The forged one is more pages than the
        // table can hold.
        let pages = u32::from_be_bytes([
            IMPOSSIBLE_VERSION[4],
            IMPOSSIBLE_VERSION[5],
            IMPOSSIBLE_VERSION[6],
            IMPOSSIBLE_VERSION[7],
        ]);
        assert!(u64::from(pages) > crate::page_table::MAX_PAGES);
        assert_ne!(IMPOSSIBLE_VERSION, [0x00; 16]);
        assert_ne!(IMPOSSIBLE_VERSION, [0xFF; 16]);
    }

    #[test]
    fn the_callbacks_that_have_nothing_to_do_say_so() {
        let mut handle = Handle::opened(None, TEMP);
        let io = handle.io();
        // SAFETY: the file is open.
        assert_eq!(unsafe { io.xSync.unwrap()(handle.raw(), 0) }, ffi::SQLITE_OK);
        let mut reserved = -1;
        // SAFETY: the file is open, and `reserved` is a valid out pointer.
        let rc = unsafe { io.xCheckReservedLock.unwrap()(handle.raw(), &mut reserved) };
        assert_eq!((rc, reserved), (ffi::SQLITE_OK, 0));
        // SAFETY: the file is open. The callback reads no argument.
        let rc = unsafe { io.xFileControl.unwrap()(handle.raw(), 0, ptr::null_mut()) };
        assert_eq!(rc, ffi::SQLITE_NOTFOUND);
        // SAFETY: the file is open.
        assert_eq!(unsafe { io.xSectorSize.unwrap()(handle.raw()) }, 4096);
        // SAFETY: the file is open.
        let device = unsafe { io.xDeviceCharacteristics.unwrap()(handle.raw()) };
        assert_ne!(device & ffi::SQLITE_IOCAP_ATOMIC, 0);
        // No shared memory and no memory mapping: version 1 of the methods.
        assert_eq!(io.iVersion, 1);
        assert!(io.xShmMap.is_none() && io.xFetch.is_none());
    }

    #[test]
    fn no_side_file_exists_and_deleting_one_succeeds() {
        let name = c"forklite-1-journal";
        let mut exists = -1;
        // SAFETY: `exists` is a valid out pointer. The callback reads no
        // other argument.
        let rc = unsafe { x_access(ptr::null_mut(), name.as_ptr(), 0, &mut exists) };
        assert_eq!((rc, exists), (ffi::SQLITE_OK, 0));
        // SAFETY: the callback reads no argument.
        assert_eq!(unsafe { x_delete(ptr::null_mut(), name.as_ptr(), 0) }, ffi::SQLITE_OK);
    }

    /// `x_full_pathname` on a buffer of `room` bytes that held 0x55.
    fn full_pathname(name: &CStr, room: usize, out_len: c_int) -> (c_int, Vec<u8>) {
        let mut out = vec![0x55_u8; room];
        // SAFETY: `name` is NUL-terminated, and `out` has `room` writable
        // bytes, which every caller makes at least `out_len` when that is
        // not negative.
        let rc = unsafe {
            x_full_pathname(ptr::null_mut(), name.as_ptr(), out_len, out.as_mut_ptr().cast())
        };
        (rc, out)
    }

    #[test]
    fn a_full_pathname_is_the_name_when_it_fits() {
        let name = c"forklite-12";
        let exact = name.to_bytes_with_nul().len();
        let (rc, out) = full_pathname(name, exact + 4, c_int::try_from(exact + 4).unwrap());
        assert_eq!(rc, ffi::SQLITE_OK);
        assert_eq!(out[..exact], *name.to_bytes_with_nul());
        // Nothing past the terminator was written.
        assert_eq!(out[exact..], [0x55; 4]);

        let (rc, out) = full_pathname(name, exact, c_int::try_from(exact).unwrap());
        assert_eq!((rc, out.as_slice()), (ffi::SQLITE_OK, name.to_bytes_with_nul()));

        // One byte short, no room at all, a negative length: refused, and
        // the buffer is as it was.
        for out_len in [c_int::try_from(exact).unwrap() - 1, 0, -1] {
            let (rc, out) = full_pathname(name, exact, out_len);
            assert_eq!(rc, ffi::SQLITE_CANTOPEN, "{out_len}");
            assert_eq!(out, vec![0x55; exact], "{out_len}");
        }
    }

    unsafe extern "C" fn fake_randomness(
        _vfs: *mut ffi::sqlite3_vfs,
        len: c_int,
        out: *mut c_char,
    ) -> c_int {
        // SAFETY: the test passes a buffer of `len` bytes.
        unsafe { out.write_bytes(7, usize::try_from(len).unwrap()) };
        len
    }

    unsafe extern "C" fn fake_sleep(_vfs: *mut ffi::sqlite3_vfs, micros: c_int) -> c_int {
        micros
    }

    unsafe extern "C" fn fake_time(_vfs: *mut ffi::sqlite3_vfs, out: *mut f64) -> c_int {
        // SAFETY: the test passes a valid out pointer.
        unsafe { *out = 2_461_000.5 };
        ffi::SQLITE_OK
    }

    unsafe extern "C" fn fake_time_int64(
        _vfs: *mut ffi::sqlite3_vfs,
        out: *mut ffi::sqlite3_int64,
    ) -> c_int {
        // SAFETY: the test passes a valid out pointer.
        unsafe { *out = 42 };
        ffi::SQLITE_OK
    }

    unsafe extern "C" fn fake_last_error(
        _vfs: *mut ffi::sqlite3_vfs,
        _len: c_int,
        _out: *mut c_char,
    ) -> c_int {
        9
    }

    /// What the callbacks that forward answered: randomness, sleep, time as
    /// days and as milliseconds, the last error.
    type Forwarded = ((c_int, [u8; 4]), c_int, (c_int, f64), (c_int, i64), c_int);

    /// Calls each forwarding callback on a VFS registered over `base`.
    fn forwarded(mut base: ffi::sqlite3_vfs) -> Forwarded {
        // SAFETY: an all-zero sqlite3_vfs is valid: null pointers and no
        // callbacks.
        let mut vfs: ffi::sqlite3_vfs = unsafe { std::mem::zeroed() };
        vfs.pAppData = (&raw mut base).cast();
        let vfs = &raw mut vfs;
        let mut random = [0_u8; 4];
        // SAFETY: `vfs` holds the base VFS where `register` puts it, and
        // `random` has four writable bytes.
        let rc = unsafe { x_randomness(vfs, 4, random.as_mut_ptr().cast()) };
        let randomness = (rc, random);
        // SAFETY: `vfs` as above.
        let slept = unsafe { x_sleep(vfs, 250) };
        let mut days = 0.0;
        // SAFETY: `vfs` as above, and `days` is a valid out pointer.
        let rc = unsafe { x_current_time(vfs, &mut days) };
        let time = (rc, days);
        let mut millis = 0;
        // SAFETY: `vfs` as above, and `millis` is a valid out pointer.
        let rc = unsafe { x_current_time_int64(vfs, &mut millis) };
        let time_int64 = (rc, millis);
        // SAFETY: `vfs` as above. The fake reads no buffer.
        let last_error = unsafe { x_get_last_error(vfs, 0, ptr::null_mut()) };
        (randomness, slept, time, time_int64, last_error)
    }

    #[test]
    fn time_sleep_and_randomness_go_to_the_platform_vfs() {
        // SAFETY: an all-zero sqlite3_vfs is valid.
        let mut base: ffi::sqlite3_vfs = unsafe { std::mem::zeroed() };
        base.iVersion = 2;
        base.xRandomness = Some(fake_randomness);
        base.xSleep = Some(fake_sleep);
        base.xCurrentTime = Some(fake_time);
        base.xCurrentTimeInt64 = Some(fake_time_int64);
        base.xGetLastError = Some(fake_last_error);
        assert_eq!(
            forwarded(base),
            ((4, [7; 4]), 250, (ffi::SQLITE_OK, 2_461_000.5), (ffi::SQLITE_OK, 42), 9)
        );
        // One of the first version ends before the time in milliseconds.
        base.iVersion = 1;
        assert_eq!(forwarded(base).3, (ffi::SQLITE_ERROR, 0));
    }

    #[test]
    fn a_platform_vfs_without_a_callback_is_not_called() {
        // SAFETY: an all-zero sqlite3_vfs is valid.
        let base: ffi::sqlite3_vfs = unsafe { std::mem::zeroed() };
        assert_eq!(
            forwarded(base),
            ((0, [0; 4]), 0, (ffi::SQLITE_ERROR, 0.0), (ffi::SQLITE_ERROR, 0), 0)
        );
    }

    #[test]
    fn file_ids_are_what_follows_the_prefix_and_nothing_else() {
        assert_eq!(parse_file_id(c"forklite-17"), Some(17));
        assert_eq!(parse_file_id(c"forklite-18446744073709551615"), Some(u64::MAX));
        for name in [
            c"forklite-18446744073709551616",
            c"forklite-",
            c"forklite-1 ",
            c"forklite--1",
            c"forklite-0x1",
            c"FORKLITE-1",
            c"1",
            c"",
        ] {
            assert_eq!(parse_file_id(name), None, "{name:?}");
        }
    }

    #[test]
    #[cfg_attr(miri, ignore = "calls into SQLite, which Miri cannot run")]
    fn registering_twice_registers_one_vfs_of_the_right_size() {
        assert_eq!(register(), Ok(()));
        assert_eq!(register(), Ok(()));
        // SAFETY: the name is a NUL-terminated string.
        let found = unsafe { ffi::sqlite3_vfs_find(name().as_ptr()) };
        assert!(!found.is_null());
        // SAFETY: SQLite returned the struct `register` leaked, which is
        // never freed.
        let vfs = unsafe { &*found };
        assert_eq!(usize::try_from(vfs.szOsFile).unwrap(), size_of::<CowFile>());
        assert_eq!(vfs.mxPathname, MAX_PATHNAME);
        // Two copies of one version have names that differ in this alone.
        let address = format!("{:p}", &raw const NEXT_ID);
        assert!(name().to_str().unwrap().ends_with(&address), "{:?}", name());
        assert!(!vfs.pAppData.is_null(), "the platform's VFS is where the callbacks expect it");
        // It is not the default: plain connections stay on the platform's.
        // SAFETY: a null name asks for the default VFS.
        let default = unsafe { ffi::sqlite3_vfs_find(ptr::null()) };
        assert!(!ptr::eq(default, found));
    }
}
