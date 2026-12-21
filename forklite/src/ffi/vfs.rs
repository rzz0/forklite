//! SQLite VFS that stores each database file in a [`PageTable`].
//!
//! It holds no logic of its own: every callback forwards to the safe page
//! table or to the platform's default VFS.
//!
//! A main database file is addressed by name, `forklite-<id>`. The creator
//! registers the file under that id, opens one connection, and unregisters
//! it; the connection then owns the only handle.

use std::collections::HashMap;
use std::ffi::{CStr, c_char, c_int, c_void};
use std::ptr;
use std::sync::atomic::{AtomicBool, AtomicI32, AtomicU64, Ordering};
use std::sync::{Arc, Once, OnceLock};

use parking_lot::Mutex;
use rusqlite::ffi;

use crate::page_table::{PAGE_SIZE, PageTable};

/// Name the VFS is registered under.
pub(crate) const VFS_NAME: &str = "forklite";
const VFS_NAME_C: &CStr = c"forklite";
const FILE_PREFIX: &str = "forklite-";
const MAX_PATHNAME: c_int = 512;
/// The page size, as the sector size SQLite asks for.
const SECTOR_SIZE: c_int = 4096;
const _: () = assert!(PAGE_SIZE == 4096);

/// One database file. Shared between the SQLite file handle and the `Fork`
/// that owns the connection, which reads it to take snapshots.
pub(crate) struct ForkFile {
    pub(crate) table: Mutex<PageTable>,
    /// Set by `rebind`. Makes SQLite discard its page cache at the start of
    /// the next transaction; see `x_read`.
    force_cache_reset: AtomicBool,
    /// Highest file lock the connection holds, as SQLite last reported it.
    lock_level: AtomicI32,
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
        Arc::new(ForkFile {
            table: Mutex::new(table),
            force_cache_reset: AtomicBool::new(false),
            lock_level: AtomicI32::new(ffi::SQLITE_LOCK_NONE),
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
        self.force_cache_reset.store(forge_version, Ordering::Release);
    }

    /// True when the connection holds no file lock: no transaction and no
    /// statement in progress, and not in exclusive locking mode.
    pub(crate) fn is_unlocked(&self) -> bool {
        self.lock_level.load(Ordering::Acquire) == ffi::SQLITE_LOCK_NONE
    }
}

static NEXT_ID: AtomicU64 = AtomicU64::new(1);

fn registry() -> &'static Mutex<HashMap<u64, Arc<ForkFile>>> {
    static REGISTRY: OnceLock<Mutex<HashMap<u64, Arc<ForkFile>>>> = OnceLock::new();
    REGISTRY.get_or_init(|| Mutex::new(HashMap::new()))
}

/// Makes `file` openable and returns the file name to pass to SQLite.
pub(crate) fn publish(file: Arc<ForkFile>) -> (u64, String) {
    let id = NEXT_ID.fetch_add(1, Ordering::Relaxed);
    registry().lock().insert(id, file);
    (id, format!("{FILE_PREFIX}{id}"))
}

/// Removes the name. An already open connection keeps working.
pub(crate) fn unpublish(id: u64) {
    registry().lock().remove(&id);
}

/// Registers the VFS with SQLite once per process. Not the default VFS.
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
        let rc = if default_vfs.is_null() {
            ffi::SQLITE_ERROR
        } else if let Ok(os_file_size) = c_int::try_from(size_of::<CowFile>()) {
            // SAFETY: an all-zero sqlite3_vfs is valid (null pointers, no
            // callbacks).
            let mut vfs: ffi::sqlite3_vfs = unsafe { std::mem::zeroed() };
            vfs.iVersion = 2;
            vfs.szOsFile = os_file_size;
            vfs.mxPathname = MAX_PATHNAME;
            vfs.zName = VFS_NAME_C.as_ptr();
            vfs.pAppData = default_vfs.cast();
            vfs.xOpen = Some(x_open);
            vfs.xDelete = Some(x_delete);
            vfs.xAccess = Some(x_access);
            vfs.xFullPathname = Some(x_full_pathname);
            vfs.xRandomness = Some(x_randomness);
            vfs.xSleep = Some(x_sleep);
            vfs.xCurrentTime = Some(x_current_time);
            vfs.xGetLastError = Some(x_get_last_error);
            vfs.xCurrentTimeInt64 = Some(x_current_time_int64);
            // Extension loading goes straight to the platform VFS.
            // SAFETY: `default_vfs` is not null and points to a VFS that is
            // never freed. One field is read through the raw pointer.
            vfs.xDlOpen = unsafe { (*default_vfs).xDlOpen };
            // SAFETY: as for xDlOpen.
            vfs.xDlError = unsafe { (*default_vfs).xDlError };
            // SAFETY: as for xDlOpen.
            vfs.xDlSym = unsafe { (*default_vfs).xDlSym };
            // SAFETY: as for xDlOpen.
            vfs.xDlClose = unsafe { (*default_vfs).xDlClose };
            // SAFETY: the struct is fully initialised and is leaked, because
            // SQLite keeps the pointer for the life of the process. `zName`
            // points to a static string.
            unsafe { ffi::sqlite3_vfs_register(Box::leak(Box::new(vfs)), 0) }
        } else {
            ffi::SQLITE_ERROR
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
/// `vfs` must be the struct registered by `register`.
unsafe fn default_vfs(vfs: *mut ffi::sqlite3_vfs) -> *mut ffi::sqlite3_vfs {
    // SAFETY: pAppData was set to the default VFS at registration.
    unsafe { (*vfs).pAppData.cast() }
}

fn parse_file_id(name: &CStr) -> Option<u64> {
    name.to_str().ok()?.strip_prefix(FILE_PREFIX)?.parse().ok()
}

unsafe extern "C" fn x_open(
    _vfs: *mut ffi::sqlite3_vfs,
    name: ffi::sqlite3_filename,
    file: *mut ffi::sqlite3_file,
    flags: c_int,
    out_flags: *mut c_int,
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
        match id.and_then(|id| registry().lock().get(&id).cloned()) {
            Some(target) => target,
            None => return ffi::SQLITE_CANTOPEN,
        }
    } else if name.is_null() {
        // Anonymous temporary file, private to this handle.
        ForkFile::new(PageTable::new())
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
    let mut table = unsafe { fork_file(file) }.table.lock();
    match table.write_at(at, data) {
        Ok(()) => ffi::SQLITE_OK,
        Err(_) => ffi::SQLITE_FULL,
    }
}

unsafe extern "C" fn x_truncate(file: *mut ffi::sqlite3_file, size: ffi::sqlite3_int64) -> c_int {
    // A negative size is refused.
    let Ok(size) = u64::try_from(size) else {
        return ffi::SQLITE_IOERR_TRUNCATE;
    };
    // SAFETY: `file` is an open CowFile.
    let mut table = unsafe { fork_file(file) }.table.lock();
    match table.truncate(size) {
        Ok(()) => ffi::SQLITE_OK,
        Err(_) => ffi::SQLITE_FULL,
    }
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
// is recorded because it tells whether the connection is idle.
unsafe extern "C" fn x_lock(file: *mut ffi::sqlite3_file, level: c_int) -> c_int {
    // SAFETY: `file` is an open CowFile.
    unsafe { fork_file(file) }.lock_level.fetch_max(level, Ordering::AcqRel);
    ffi::SQLITE_OK
}

unsafe extern "C" fn x_unlock(file: *mut ffi::sqlite3_file, level: c_int) -> c_int {
    // SAFETY: `file` is an open CowFile.
    unsafe { fork_file(file) }.lock_level.store(level, Ordering::Release);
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
    _file: *mut ffi::sqlite3_file,
    _op: c_int,
    _arg: *mut c_void,
) -> c_int {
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
    // SAFETY: `vfs` is the struct `register` registered.
    let base = unsafe { default_vfs(vfs) };
    // SAFETY: `base` is the platform's VFS, which is never freed. One field
    // is read through the raw pointer.
    match unsafe { (*base).xRandomness } {
        // SAFETY: the platform's own callback, called with the platform's
        // VFS and the arguments SQLite passed, unchanged.
        Some(f) => unsafe { f(base, len, out) },
        None => 0,
    }
}

unsafe extern "C" fn x_sleep(vfs: *mut ffi::sqlite3_vfs, micros: c_int) -> c_int {
    // SAFETY: `vfs` is the struct `register` registered.
    let base = unsafe { default_vfs(vfs) };
    // SAFETY: `base` is the platform's VFS, which is never freed. One field
    // is read through the raw pointer.
    match unsafe { (*base).xSleep } {
        // SAFETY: the platform's own callback, called with the platform's
        // VFS and the argument SQLite passed, unchanged.
        Some(f) => unsafe { f(base, micros) },
        None => 0,
    }
}

unsafe extern "C" fn x_current_time(vfs: *mut ffi::sqlite3_vfs, out: *mut f64) -> c_int {
    // SAFETY: `vfs` is the struct `register` registered.
    let base = unsafe { default_vfs(vfs) };
    // SAFETY: `base` is the platform's VFS, which is never freed. One field
    // is read through the raw pointer.
    match unsafe { (*base).xCurrentTime } {
        // SAFETY: the platform's own callback, called with the platform's
        // VFS and the argument SQLite passed, unchanged.
        Some(f) => unsafe { f(base, out) },
        None => ffi::SQLITE_ERROR,
    }
}

unsafe extern "C" fn x_current_time_int64(
    vfs: *mut ffi::sqlite3_vfs,
    out: *mut ffi::sqlite3_int64,
) -> c_int {
    // SAFETY: `vfs` is the struct `register` registered.
    let base = unsafe { default_vfs(vfs) };
    // SAFETY: `base` is the platform's VFS, which is never freed. One field
    // is read through the raw pointer.
    match unsafe { (*base).xCurrentTimeInt64 } {
        // SAFETY: the platform's own callback, called with the platform's
        // VFS and the argument SQLite passed, unchanged.
        Some(f) => unsafe { f(base, out) },
        None => ffi::SQLITE_ERROR,
    }
}

unsafe extern "C" fn x_get_last_error(
    vfs: *mut ffi::sqlite3_vfs,
    len: c_int,
    out: *mut c_char,
) -> c_int {
    // SAFETY: `vfs` is the struct `register` registered.
    let base = unsafe { default_vfs(vfs) };
    // SAFETY: `base` is the platform's VFS, which is never freed. One field
    // is read through the raw pointer.
    match unsafe { (*base).xGetLastError } {
        // SAFETY: the platform's own callback, called with the platform's
        // VFS and the arguments SQLite passed, unchanged.
        Some(f) => unsafe { f(base, len, out) },
        None => 0,
    }
}
