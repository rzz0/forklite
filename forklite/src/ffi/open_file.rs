//! What Windows does with a file by its handle, and the standard library only
//! by its name.
//!
//! The one function borrows an open file for one call, and hands over a byte
//! of its own. That is why it is a safe function.

use std::ffi::c_void;
use std::fs::File;
use std::io;
use std::os::windows::io::{AsHandle, BorrowedHandle};

// The value and the declaration are those of the Windows SDK.
const FILE_DISPOSITION_INFO: i32 = 4;

#[link(name = "kernel32")]
unsafe extern "system" {
    fn SetFileInformationByHandle(
        file: BorrowedHandle<'_>,
        kind: i32,
        information: *const c_void,
        length: u32,
    ) -> i32;
}

/// Removes `file`, once the last handle to it is dropped. The handle has to
/// have the right to delete it. Whoever makes a file is given that right if
/// it is asked for then, though neither the list of the file nor the directory
/// may give it to anybody.
pub(crate) fn remove(file: &File) -> io::Result<()> {
    let delete = 1_u8;
    // SAFETY: the handle is open for as long as `file` is borrowed. This kind
    // of information is one byte that is 0 or 1, and `delete` is that byte.
    // The call reads it and keeps no pointer.
    let done = unsafe {
        SetFileInformationByHandle(
            file.as_handle(),
            FILE_DISPOSITION_INFO,
            (&raw const delete).cast(),
            1,
        )
    };
    if done == 0 { Err(io::Error::last_os_error()) } else { Ok(()) }
}
