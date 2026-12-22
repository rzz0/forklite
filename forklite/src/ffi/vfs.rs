//! SQLite VFS that stores each database file in a [`PageTable`].
//!
//! It holds no logic of its own: every callback forwards to the safe page
//! table or to the platform's default VFS.
//!
//! A main database file is addressed by name, `forklite-<id>`. The creator
//! registers the file under that id and opens one connection. The open takes
//! the name away, so the connection owns the only handle there can be.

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
        base.xRandomness = Some(fake_randomness);
        base.xSleep = Some(fake_sleep);
        base.xCurrentTime = Some(fake_time);
        base.xCurrentTimeInt64 = Some(fake_time_int64);
        base.xGetLastError = Some(fake_last_error);
        assert_eq!(
            forwarded(base),
            ((4, [7; 4]), 250, (ffi::SQLITE_OK, 2_461_000.5), (ffi::SQLITE_OK, 42), 9)
        );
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
        // SAFETY: the name is a NUL-terminated static string.
        let found = unsafe { ffi::sqlite3_vfs_find(VFS_NAME_C.as_ptr()) };
        assert!(!found.is_null());
        // SAFETY: SQLite returned the struct `register` leaked, which is
        // never freed.
        let vfs = unsafe { &*found };
        assert_eq!(usize::try_from(vfs.szOsFile).unwrap(), size_of::<CowFile>());
        assert_eq!(vfs.mxPathname, MAX_PATHNAME);
        assert!(!vfs.pAppData.is_null(), "the platform's VFS is where the callbacks expect it");
        // It is not the default: plain connections stay on the platform's.
        // SAFETY: a null name asks for the default VFS.
        let default = unsafe { ffi::sqlite3_vfs_find(ptr::null()) };
        assert!(!ptr::eq(default, found));
    }
}
