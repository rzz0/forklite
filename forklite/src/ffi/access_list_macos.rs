//! The access list of a file on macOS, which is asked before its mode. The
//! standard library neither reads one nor sets one.
//!
//! The calls are those that copy a list as it is, with the entries that were
//! inherited marked so. `fcopyfile` with `COPYFILE_ACL` would be one call for
//! all of it, and does something else: it leaves out what the old file had
//! inherited, and takes in its place what the directory gives now. So a file
//! that was moved there could lose the entry that kept somebody out.
//!
//! Each function borrows an open file for one call or owns what it hands
//! over. That is why they are safe functions.

use std::ffi::{c_int, c_uint, c_void};
use std::fs::File;
use std::io;
use std::os::fd::{AsFd, BorrowedFd};
use std::ptr::NonNull;

/// The one kind of list there is.
const ACL_TYPE_EXTENDED: c_uint = 0x100;

// The declarations are those of `sys/acl.h`. An `acl_t` is a pointer to what
// only the system knows.
unsafe extern "C" {
    fn acl_get_fd_np(file: BorrowedFd<'_>, kind: c_uint) -> Option<NonNull<c_void>>;
    fn acl_set_fd_np(file: BorrowedFd<'_>, list: NonNull<c_void>, kind: c_uint) -> c_int;
    fn acl_size(list: NonNull<c_void>) -> isize;
    fn acl_copy_ext_native(bytes: *mut c_void, list: NonNull<c_void>, size: isize) -> isize;
    fn acl_copy_int_native(bytes: *const c_void) -> Option<NonNull<c_void>>;
    fn acl_free(list: NonNull<c_void>) -> c_int;
}

/// A list the system allocated, given back when it is dropped.
struct Allocated(NonNull<c_void>);

impl Drop for Allocated {
    fn drop(&mut self) {
        // SAFETY: the system allocated it for this value, which is the only
        // one to have it and is not used again.
        unsafe { acl_free(self.0) };
    }
}

/// The access list of a file, of which most have none, as the bytes the
/// system writes for it. That is one block without pointers, and has to be
/// aligned to four bytes.
#[derive(Clone, PartialEq, Eq)]
pub(crate) struct AccessList(Option<Vec<u32>>);

impl AccessList {
    pub(crate) fn of(file: &File) -> io::Result<AccessList> {
        // SAFETY: the descriptor is open for as long as `file` is borrowed.
        let list = unsafe { acl_get_fd_np(file.as_fd(), ACL_TYPE_EXTENDED) };
        let Some(list) = list.map(Allocated) else {
            let error = io::Error::last_os_error();
            // So it says that there is no list, whether or not the volume
            // keeps any.
            let none = error.kind() == io::ErrorKind::NotFound;
            return if none { Ok(AccessList(None)) } else { Err(error) };
        };
        // SAFETY: the list is one the system gave, and is not freed yet.
        let size = unsafe { acl_size(list.0) };
        let length = usize::try_from(size).map_err(|_| io::Error::last_os_error())?;
        let mut bytes = vec![0; length.div_ceil(4)];
        // SAFETY: the list is one the system gave, and is not freed yet.
        // `bytes` is at least `size` bytes that may be written, aligned as
        // they have to be, and the call writes no more.
        let written = unsafe { acl_copy_ext_native(bytes.as_mut_ptr().cast(), list.0, size) };
        if written < 0 { Err(io::Error::last_os_error()) } else { Ok(AccessList(Some(bytes))) }
    }

    /// Makes this the list of `file`, which has none yet or this one.
    ///
    /// A directory can have entries for the files made in it, and those are
    /// asked before the mode. If they are not the ones of this list, others
    /// can have opened the file since it was made, and would still have it
    /// open when it is written.
    pub(crate) fn set_on(&self, file: &File) -> io::Result<()> {
        let now = AccessList::of(file)?;
        if now == *self {
            return Ok(());
        }
        let (AccessList(None), AccessList(Some(bytes))) = (now, self) else {
            return Err(io::Error::new(
                io::ErrorKind::Unsupported,
                "the directory gives new files another access list than the old file has",
            ));
        };
        // SAFETY: the bytes are those the system wrote for a list, whole and
        // aligned. The call reads as many as they say they are.
        let list = unsafe { acl_copy_int_native(bytes.as_ptr().cast()) };
        let list = Allocated(list.ok_or_else(io::Error::last_os_error)?);
        // SAFETY: the descriptor is open for as long as `file` is borrowed.
        // The list is one the system gave, and is not freed yet.
        let done = unsafe { acl_set_fd_np(file.as_fd(), list.0, ACL_TYPE_EXTENDED) };
        if done == 0 { Ok(()) } else { Err(io::Error::last_os_error()) }
    }

    /// The list says nothing of the mode, nor the mode of it.
    pub(crate) fn mode(&self) -> Option<u32> {
        None
    }

    /// The entries name their users and groups, so the list means the same
    /// whatever group the file has.
    pub(crate) fn without_the_group(self) -> io::Result<AccessList> {
        Ok(self)
    }
}
