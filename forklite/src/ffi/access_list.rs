//! The access list of a file on Windows, which says who may do what with it.
//! The standard library neither reads one nor sets one.
//!
//! A list is copied as the system gives it, and what is in it is not looked
//! at. The calls used are those that do no more than that: `SetSecurityInfo`
//! would work out again what a file inherits, from the directory it is in
//! now, and could let in whom the old file kept out.
//!
//! Each function borrows an open file for one call, or makes a file and
//! owns it, and every buffer it hands over is its own. That is why they are
//! safe functions.

use std::ffi::c_void;
use std::fs::File;
use std::io;
use std::os::windows::ffi::OsStrExt;
use std::os::windows::io::{AsHandle, BorrowedHandle, HandleOrInvalid, OwnedHandle};
use std::path::Path;
use std::ptr;

// The values and the declarations are those of the Windows SDK.
const GENERIC_WRITE: u32 = 0x4000_0000;
const DELETE: u32 = 0x0001_0000;
const WRITE_DAC: u32 = 0x0004_0000;
const CREATE_NEW: u32 = 1;
const FILE_ATTRIBUTE_NORMAL: u32 = 0x80;
const FILE_FLAG_OPEN_REPARSE_POINT: u32 = 0x0020_0000;
const FILE_PERSISTENT_ACLS: u32 = 0x8;
const DACL_SECURITY_INFORMATION: u32 = 0x4;
const ERROR_INSUFFICIENT_BUFFER: i32 = 122;

// Of the control bits of a security descriptor, which are the upper half of
// its first four bytes.
const SE_DACL_PRESENT: u32 = 0x0004 << 16;
const SE_DACL_AUTO_INHERIT_REQ: u32 = 0x0100 << 16;
const SE_DACL_AUTO_INHERITED: u32 = 0x0400 << 16;
const SE_DACL_PROTECTED: u32 = 0x1000 << 16;
const SE_SELF_RELATIVE: u32 = 0x8000 << 16;

/// A security descriptor whose access list has no entry, so that it lets
/// nobody in, and takes none from the directory. It is revision 1, the
/// control bits, no owner, no group, no audit list, and the list 20 bytes
/// from the start: revision 2, 8 bytes long, 0 entries.
static NOBODY: [u32; 7] =
    [1 | SE_DACL_PRESENT | SE_DACL_PROTECTED | SE_SELF_RELATIVE, 0, 0, 0, 20, 2 | (8 << 16), 0];

/// `SECURITY_ATTRIBUTES`.
#[repr(C)]
struct SecurityAttributes {
    length: u32,
    descriptor: *const c_void,
    inherit_handle: i32,
}

#[link(name = "kernel32")]
unsafe extern "system" {
    fn CreateFileW(
        name: *const u16,
        access: u32,
        share: u32,
        security: *const SecurityAttributes,
        disposition: u32,
        flags: u32,
        template: *const c_void,
    ) -> HandleOrInvalid;

    fn GetVolumeInformationByHandleW(
        file: BorrowedHandle<'_>,
        name: *mut u16,
        name_length: u32,
        serial: *mut u32,
        component_length: *mut u32,
        flags: *mut u32,
        system: *mut u16,
        system_length: u32,
    ) -> i32;
}

#[link(name = "advapi32")]
unsafe extern "system" {
    fn GetKernelObjectSecurity(
        object: BorrowedHandle<'_>,
        information: u32,
        descriptor: *mut c_void,
        length: u32,
        needed: *mut u32,
    ) -> i32;

    fn SetKernelObjectSecurity(
        object: BorrowedHandle<'_>,
        information: u32,
        descriptor: *const c_void,
    ) -> i32;
}

/// An access list, in the security descriptor the system gave it in. That
/// is one block with offsets and no pointers in it, and has to be aligned to
/// four bytes.
#[derive(PartialEq, Eq)]
pub(crate) struct AccessList(Vec<u32>);

impl AccessList {
    /// The access list of `file`, or none if its volume keeps no lists, as
    /// one with FAT does not. The right to read it comes with that to write.
    pub(crate) fn of(file: &File) -> io::Result<Option<AccessList>> {
        if !keeps_lists(file) {
            return Ok(None);
        }
        let mut descriptor: Vec<u32> = Vec::new();
        loop {
            let length = u32::try_from(size_of_val(descriptor.as_slice()));
            let length = length.map_err(io::Error::other)?;
            let mut needed = 0;
            // SAFETY: the handle is open for as long as `file` is borrowed.
            // `descriptor` is `length` bytes that may be written, aligned as
            // a descriptor has to be, and the call writes no more. `needed`
            // is a `u32` of this function.
            let done = unsafe {
                GetKernelObjectSecurity(
                    file.as_handle(),
                    DACL_SECURITY_INFORMATION,
                    descriptor.as_mut_ptr().cast(),
                    length,
                    &mut needed,
                )
            };
            if done != 0 {
                break;
            }
            let error = io::Error::last_os_error();
            // The list can have grown since its length was asked for. It is
            // asked again as long as that is so.
            if error.raw_os_error() != Some(ERROR_INSUFFICIENT_BUFFER) || needed <= length {
                return Err(error);
            }
            let words = usize::try_from(needed.div_ceil(4)).map_err(io::Error::other)?;
            descriptor.resize(words, 0);
        }
        // Whether the list was worked out from the directory is kept only if
        // that is asked for with it.
        if let Some(control) = descriptor.first_mut()
            && *control & SE_DACL_AUTO_INHERITED != 0
        {
            *control |= SE_DACL_AUTO_INHERIT_REQ;
        }
        Ok(Some(AccessList(descriptor)))
    }

    /// Makes this the access list of `file`, which has to be open with the
    /// right to change it, as one of [`create_closed`] is. Entries that were
    /// inherited stay marked so, from whatever directory they came.
    pub(crate) fn set_on(&self, file: &File) -> io::Result<()> {
        // SAFETY: the handle is open for as long as `file` is borrowed. The
        // descriptor is one the system wrote, whole and aligned, with one
        // control bit set that has no bearing on its layout. The call reads
        // it and keeps no pointer.
        let done = unsafe {
            SetKernelObjectSecurity(
                file.as_handle(),
                DACL_SECURITY_INFORMATION,
                self.0.as_ptr().cast(),
            )
        };
        if done == 0 { Err(io::Error::last_os_error()) } else { Ok(()) }
    }
}

/// Whether the volume of `file` keeps access lists. One that does not say is
/// taken to, and reading the list tells.
fn keeps_lists(file: &File) -> bool {
    let mut flags = 0;
    // SAFETY: the handle is open for as long as `file` is borrowed. `flags`
    // is a `u32` of this function. The other pointers are null, with a length
    // of zero where there is one, which leaves out what they are for.
    let done = unsafe {
        GetVolumeInformationByHandleW(
            file.as_handle(),
            ptr::null_mut(),
            0,
            ptr::null_mut(),
            ptr::null_mut(),
            &mut flags,
            ptr::null_mut(),
            0,
        )
    };
    done == 0 || flags & FILE_PERSISTENT_ACLS != 0
}

/// Makes a file at `path`, an absolute path where nothing is, that is closed
/// to everybody: its access list is empty from the start. The handle has the
/// right to write, to change the list and to delete the file all the same.
/// Once the file has another list, whom that lets in can open it, but not to
/// write or to delete it until the handle is dropped.
///
/// To share the file with nobody is not enough. Windows lets a file be
/// opened in spite of that for the right to change its list or to take it
/// over, which in the moment it had the list of its directory many may have,
/// and could use later. And since the file lets nobody write when it is
/// made, this handle does not keep readers out, which was seen on NTFS.
pub(crate) fn create_closed(path: &Path) -> io::Result<File> {
    let name = system_name(path)?;
    let security = SecurityAttributes {
        length: u32::try_from(size_of::<SecurityAttributes>()).map_err(io::Error::other)?,
        descriptor: NOBODY.as_ptr().cast(),
        inherit_handle: 0,
    };
    // SAFETY: `name` ends with a zero and has no other. `security` and the
    // descriptor it points to outlive the call, which only reads them, and
    // the descriptor is well formed, aligned and `static`. There is no
    // template. What is returned is a handle nobody else has, or the value
    // `HandleOrInvalid` is there for.
    let handle = unsafe {
        CreateFileW(
            name.as_ptr(),
            GENERIC_WRITE | WRITE_DAC | DELETE,
            0,
            &security,
            CREATE_NEW,
            FILE_ATTRIBUTE_NORMAL | FILE_FLAG_OPEN_REPARSE_POINT,
            ptr::null(),
        )
    };
    match OwnedHandle::try_from(handle) {
        Ok(handle) => Ok(File::from(handle)),
        Err(_) => Err(io::Error::last_os_error()),
    }
}

/// `path` for a call to the system: ended by a zero, and in the form that
/// begins with `\\?\` and may be longer than 260 characters, which the
/// standard library gives a long path as well.
fn system_name(path: &Path) -> io::Result<Vec<u16>> {
    let wide = |text: &str| text.encode_utf16().collect::<Vec<u16>>();
    let given: Vec<u16> = path.as_os_str().encode_wide().collect();
    if given.contains(&0) {
        return Err(io::Error::new(io::ErrorKind::InvalidInput, "a path with a zero in it"));
    }
    let mut name = Vec::new();
    if given.starts_with(&wide(r"\\?\")) || given.starts_with(&wide(r"\\.\")) {
        name.extend(given);
    } else if let Some(share) = given.strip_prefix(wide(r"\\").as_slice()) {
        name.extend(wide(r"\\?\UNC\"));
        name.extend(share);
    } else {
        name.extend(wide(r"\\?\"));
        name.extend(given);
    }
    name.push(0);
    Ok(name)
}

/// Lists written as text, in the language Windows has for them (SDDL).
#[cfg(test)]
#[expect(clippy::disallowed_methods, reason = "opens the files of tests")]
pub(crate) mod text {
    use super::*;
    use std::fs::{self, OpenOptions};
    use std::os::windows::fs::OpenOptionsExt;
    use std::process::Command;
    use std::slice;

    const READ_CONTROL: u32 = 0x0002_0000;

    #[link(name = "advapi32")]
    unsafe extern "system" {
        fn ConvertSecurityDescriptorToStringSecurityDescriptorW(
            descriptor: *const c_void,
            revision: u32,
            information: u32,
            text: *mut *mut u16,
            length: *mut u32,
        ) -> i32;

        fn ConvertStringSecurityDescriptorToSecurityDescriptorW(
            text: *const u16,
            revision: u32,
            descriptor: *mut *mut c_void,
            size: *mut u32,
        ) -> i32;
    }

    #[link(name = "kernel32")]
    unsafe extern "system" {
        fn LocalFree(memory: *mut c_void) -> *mut c_void;
    }

    impl AccessList {
        pub(crate) fn text(&self) -> String {
            let (mut text, mut length) = (ptr::null_mut(), 0);
            // SAFETY: the descriptor is whole and aligned, and the two
            // pointers are to variables of this function.
            let done = unsafe {
                ConvertSecurityDescriptorToStringSecurityDescriptorW(
                    self.0.as_ptr().cast(),
                    1,
                    DACL_SECURITY_INFORMATION,
                    &mut text,
                    &mut length,
                )
            };
            assert_ne!(done, 0, "{}", io::Error::last_os_error());
            // SAFETY: the call that succeeded put `length` characters there,
            // which nobody else has.
            let copy = String::from_utf16(unsafe { slice::from_raw_parts(text, length as usize) });
            // SAFETY: the text was allocated for this function, which has a
            // copy and does not use it again.
            unsafe { LocalFree(text.cast()) };
            copy.unwrap().trim_end_matches('\0').to_owned()
        }

        /// `ME` in `text` is the user this process runs as.
        pub(crate) fn from_text(text: &str) -> AccessList {
            let text = text.replace("ME", &me());
            let wide: Vec<u16> = text.encode_utf16().chain([0]).collect();
            let (mut descriptor, mut size) = (ptr::null_mut::<c_void>(), 0);
            // SAFETY: the text ends with a zero, and the two pointers are to
            // variables of this function.
            let done = unsafe {
                ConvertStringSecurityDescriptorToSecurityDescriptorW(
                    wide.as_ptr(),
                    1,
                    &mut descriptor,
                    &mut size,
                )
            };
            assert_ne!(done, 0, "{text}: {}", io::Error::last_os_error());
            let bytes = descriptor.cast::<u8>();
            // SAFETY: the call that succeeded put `size` bytes there, which
            // nobody else has.
            let mut copy = unsafe { slice::from_raw_parts(bytes, size as usize) }.to_vec();
            // SAFETY: the descriptor was allocated for this function, which
            // has a copy and does not use it again.
            unsafe { LocalFree(descriptor) };
            copy.resize(copy.len().next_multiple_of(4), 0);
            let words = copy.as_chunks().0.iter().map(|word| u32::from_ne_bytes(*word));
            let mut words: Vec<u32> = words.collect();
            if words[0] & SE_DACL_AUTO_INHERITED != 0 {
                words[0] |= SE_DACL_AUTO_INHERIT_REQ;
            }
            AccessList(words)
        }
    }

    fn me() -> String {
        let user = Command::new("whoami").args(["/user", "/fo", "csv", "/nh"]).output().unwrap();
        let user = String::from_utf8_lossy(&user.stdout).into_owned();
        user.trim().trim_matches('"').rsplit('"').next().unwrap().to_owned()
    }

    /// The list of the file or directory at `path`, as text.
    pub(crate) fn list_at(path: &Path) -> String {
        AccessList::of(&open(path, READ_CONTROL).unwrap()).unwrap().unwrap().text()
    }

    /// Makes `text` the whole list. `icacls` changes the one that is there,
    /// where entries can be that a test does not know of.
    pub(crate) fn set_at(path: &Path, text: &str) {
        AccessList::from_text(text).set_on(&open(path, WRITE_DAC).unwrap()).unwrap();
    }

    /// Removes the directory of a test, which may have been left with a list
    /// that lets nobody do that.
    pub(crate) fn remove_all(directory: &Path) {
        if fs::remove_dir_all(directory).is_err()
            && let Ok(opened) = open(directory, WRITE_DAC)
        {
            AccessList::from_text("D:P(A;OICI;FA;;;ME)").set_on(&opened).ok();
            drop(opened);
            fs::remove_dir_all(directory).ok();
        }
    }

    fn open(path: &Path, access: u32) -> io::Result<File> {
        const FILE_FLAG_BACKUP_SEMANTICS: u32 = 0x0200_0000;
        let mut options = OpenOptions::new();
        // The flag is what opens a directory.
        options.access_mode(access).custom_flags(FILE_FLAG_BACKUP_SEMANTICS);
        options.open(path)
    }
}

#[cfg(test)]
#[expect(clippy::disallowed_methods, reason = "these tests are of what is done to files")]
mod tests {
    use super::text::{list_at, remove_all, set_at};
    use super::*;
    use crate::ffi::open_file;
    use std::fs::{self, OpenOptions};
    use std::io::{ErrorKind, Write};
    use std::os::windows::fs::OpenOptionsExt;
    use std::path::PathBuf;

    /// A directory that lets everybody do everything with the files made in
    /// it, removed with what is in it.
    struct Open(PathBuf);

    impl Open {
        fn new(name: &str) -> Open {
            let name = format!("forklite-list-{name}-{}", std::process::id());
            let path = std::env::temp_dir().join(name);
            fs::remove_dir_all(&path).ok();
            fs::create_dir(&path).unwrap();
            set_at(&path, "D:PAI(A;OICI;FA;;;WD)(A;OICI;FA;;;ME)");
            Open(path)
        }
    }

    impl Drop for Open {
        fn drop(&mut self) {
            remove_all(&self.0);
        }
    }

    /// Opens a file with the right to read and to change its list.
    fn open(path: &Path) -> File {
        OpenOptions::new().access_mode(GENERIC_WRITE | WRITE_DAC).open(path).unwrap()
    }

    /// Its list lets nobody delete it, and neither does the directory.
    #[test]
    fn a_closed_file_is_removed_by_who_made_it() {
        let scratch = Open::new("removed");
        let path = scratch.0.join("new");
        set_at(&scratch.0, "D:P(A;;0x1301bf;;;ME)");
        let made = create_closed(&path).unwrap();
        let by_name = fs::remove_file(&path).unwrap_err();
        open_file::remove(&made).unwrap();
        drop(made);
        set_at(&scratch.0, "D:P(A;;FA;;;ME)");
        assert_eq!(by_name.kind(), ErrorKind::PermissionDenied);
        assert!(!path.exists());
    }

    #[test]
    fn a_list_is_copied_as_it_is() {
        let scratch = Open::new("copied");
        let (old, new) = (scratch.0.join("old"), scratch.0.join("new"));
        let many = (0..500).map(|n| format!("(A;;FR;;;S-1-5-21-1-2-3-{n})")).collect::<String>();
        let shapes = [
            // Set on the file and not inherited; nothing is inherited.
            "D:P(A;;FA;;;ME)",
            "D:PAI(A;;FA;;;ME)(A;;FR;;;S-1-5-21-1-2-3-4)",
            // Inherited from another directory than the one it is in, with
            // an entry of its own and without.
            "D:AI(D;;FW;;;BG)(A;;FA;;;ME)(A;ID;FR;;;BU)",
            "D:AI(A;ID;FA;;;ME)(A;ID;FR;;;BU)",
            // The same from a program that does not say what is inherited.
            "D:(A;;FA;;;ME)(A;ID;FR;;;BU)",
            // Nobody, and everybody: a list without entries, and no list.
            "D:P",
            "D:NO_ACCESS_CONTROL",
            &format!("D:P(A;;FA;;;ME){many}"),
        ];
        let inherited = {
            fs::write(&old, "old").unwrap();
            list_at(&old)
        };
        assert_eq!(inherited.matches(";ID;").count(), 2, "{inherited}");
        for shape in [&[inherited.as_str()], &shapes[..]].concat() {
            fs::write(&old, "old").unwrap();
            let from = open(&old);
            AccessList::from_text(shape).set_on(&from).unwrap();
            let list = AccessList::of(&from).unwrap().unwrap();
            if !shape.contains("ME") {
                assert_eq!(list.text(), shape);
            }

            let to = create_closed(&new).unwrap();
            assert_eq!(AccessList::of(&to).unwrap().unwrap().text(), "D:P");
            list.set_on(&to).unwrap();
            let copied = AccessList::of(&to).unwrap().unwrap();
            assert_eq!(copied.text(), list.text());
            assert!(copied == list, "{shape}");
            // So that they can be removed.
            for file in [from, to] {
                AccessList::from_text("D:P(A;;FA;;;ME)").set_on(&file).unwrap();
            }
            fs::remove_file(&old).unwrap();
            fs::remove_file(&new).unwrap();
        }
    }

    /// Though the directory would let everybody do everything with it. With
    /// another list the file is opened as that says, and still not to write
    /// or to delete it.
    #[test]
    fn a_closed_file_is_opened_by_nobody() {
        const READ_CONTROL: u32 = 0x0002_0000;
        const WRITE_OWNER: u32 = 0x0008_0000;
        const GENERIC_READ: u32 = 0x8000_0000;
        const ERROR_ACCESS_DENIED: i32 = 5;
        const ERROR_SHARING_VIOLATION: i32 = 32;
        let scratch = Open::new("closed");
        let path = scratch.0.join("closed");
        let error = |right| {
            let opened = OpenOptions::new().access_mode(right).open(&path);
            opened.err().map(|error| error.raw_os_error().unwrap())
        };
        let mut file = create_closed(&path).unwrap();
        file.write_all(b"written").unwrap();
        for right in [GENERIC_READ, GENERIC_WRITE, DELETE, WRITE_DAC, WRITE_OWNER, READ_CONTROL] {
            assert_eq!(error(right), Some(ERROR_ACCESS_DENIED), "{right:#x}");
        }
        AccessList::from_text("D:(A;;FA;;;WD)").set_on(&file).unwrap();
        for right in [GENERIC_WRITE, DELETE] {
            assert_eq!(error(right), Some(ERROR_SHARING_VIOLATION), "{right:#x}");
        }
        drop(file);
        assert_eq!(fs::read(&path).unwrap(), b"written");
    }

    #[test]
    fn a_file_that_is_there_is_not_made_again() {
        let scratch = Open::new("there");
        let path = scratch.0.join("there");
        fs::write(&path, "there").unwrap();
        assert_eq!(create_closed(&path).unwrap_err().kind(), ErrorKind::AlreadyExists);
        assert_eq!(fs::read(&path).unwrap(), b"there");
        // To the system the name would end at the zero.
        let error = create_closed(&scratch.0.join("new\0")).unwrap_err();
        assert_eq!(error.kind(), ErrorKind::InvalidInput);
        assert_eq!(fs::read_dir(&scratch.0).unwrap().count(), 1);
    }

    /// The file system of pipes stands for FAT here: it keeps no lists, says
    /// so in the same way, and is on every machine.
    #[test]
    fn where_no_lists_are_kept_there_is_none() {
        let (reader, _writer) = io::pipe().unwrap();
        let pipe = File::from(OwnedHandle::from(reader));
        assert!(AccessList::of(&pipe).unwrap().is_none());
    }

    #[test]
    fn a_path_is_given_to_the_system_without_its_limit() {
        for (path, name) in [
            (r"C:\a\b", r"\\?\C:\a\b"),
            (r"\\server\share\b", r"\\?\UNC\server\share\b"),
            (r"\\?\C:\a\b", r"\\?\C:\a\b"),
            (r"\\.\C:\a\b", r"\\.\C:\a\b"),
        ] {
            let given = system_name(Path::new(path)).unwrap();
            assert_eq!(String::from_utf16(&given).unwrap(), format!("{name}\0"));
        }
        let scratch = Open::new("long");
        let directory = scratch.0.join("d".repeat(200));
        fs::create_dir(&directory).unwrap();
        let path = directory.join("f".repeat(200));
        drop(create_closed(&path).unwrap());
        assert_eq!(fs::read_dir(&directory).unwrap().count(), 1);
    }
}
