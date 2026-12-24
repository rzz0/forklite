//! The access list of a file on Linux, which says who may do what with it
//! beyond the owner, the group and the others of its mode. The standard
//! library neither reads one nor sets one.
//!
//! A list is an extended attribute. That of POSIX, which the file systems of
//! a disk have, is copied byte for byte. The kernel sets it and the mode in
//! one step, so no moment is left in which the file has one and not the
//! other. The lists of a file server, over NFS and SMB, are not copied: what
//! the server makes of them is its own, and so is the list it gives a file
//! that is made. They are read, for a file that has another list than it
//! should to be seen.
//!
//! Each function borrows an open file for one call, and every buffer it
//! hands over is its own. That is why they are safe functions.

use std::ffi::{CStr, c_char, c_int, c_void};
use std::fs::File;
use std::io;
use std::os::fd::{AsFd, BorrowedFd};

const POSIX: &CStr = c"system.posix_acl_access";
const OF_A_SERVER: [&CStr; 2] = [c"system.nfs4_acl", c"system.cifs_acl"];

/// That a file has no list, and that its file system keeps none.
const NONE: [i32; 2] = if cfg!(any(target_arch = "sparc", target_arch = "sparc64")) {
    [111, 45]
} else if cfg!(any(
    target_arch = "mips",
    target_arch = "mips64",
    target_arch = "mips32r6",
    target_arch = "mips64r6"
)) {
    [61, 122]
} else {
    [61, 95]
};
const ERANGE: i32 = 34;

// A POSIX list is the number 2 in four bytes and then its entries, of eight
// bytes each: what the entry is for, what it lets do, as three bits, and for
// some a user or a group. All are in the order of bytes the kernel has for
// every machine. These are the entries of which a list has one.
const VERSION: [u8; 4] = [2, 0, 0, 0];
const OWNER: u8 = 0x01;
const GROUP: u8 = 0x04;
const MASK: u8 = 0x10;
const OTHERS: u8 = 0x20;

// The declarations are those of `sys/xattr.h`.
unsafe extern "C" {
    fn fgetxattr(
        file: BorrowedFd<'_>,
        name: *const c_char,
        value: *mut c_void,
        size: usize,
    ) -> isize;

    fn fsetxattr(
        file: BorrowedFd<'_>,
        name: *const c_char,
        value: *const c_void,
        size: usize,
        flags: c_int,
    ) -> c_int;

    fn fremovexattr(file: BorrowedFd<'_>, name: *const c_char) -> c_int;
}

/// The access lists of a file, of which most have none.
#[derive(Clone, PartialEq, Eq)]
pub(crate) struct AccessList {
    posix: Option<Vec<u8>>,
    of_a_server: [Option<Vec<u8>>; 2],
}

impl AccessList {
    pub(crate) fn of(file: &File) -> io::Result<AccessList> {
        let [nfs, smb] = OF_A_SERVER.map(|name| read(file, name));
        Ok(AccessList { posix: read(file, POSIX)?, of_a_server: [nfs?, smb?] })
    }

    /// Makes the POSIX list of `file` this one, or none if this is none: a
    /// file is made with the list its directory has for new files.
    pub(crate) fn set_on(&self, file: &File) -> io::Result<()> {
        let now = read(file, POSIX)?;
        let done = match &self.posix {
            // SAFETY: the descriptor is open for as long as `file` is
            // borrowed. The name ends with a zero. The value is a slice, and
            // its length goes with it. The call reads both and keeps no
            // pointer.
            Some(list) if now.as_ref() != Some(list) => unsafe {
                fsetxattr(file.as_fd(), POSIX.as_ptr(), list.as_ptr().cast(), list.len(), 0)
            },
            // SAFETY: the descriptor is open for as long as `file` is
            // borrowed, and the name ends with a zero.
            None if now.is_some() => unsafe { fremovexattr(file.as_fd(), POSIX.as_ptr()) },
            _ => 0,
        };
        if done == 0 { Ok(()) } else { Err(io::Error::last_os_error()) }
    }

    /// The mode of a file with this list, if the list says it. The part of
    /// the group is then the mask, the most that anybody but the owner and
    /// the others may do.
    pub(crate) fn mode(&self) -> Option<u32> {
        let part = |kind| permissions(self.posix.as_deref()?, kind).map(u32::from);
        Some(part(OWNER)? << 6 | part(MASK).or_else(|| part(GROUP))? << 3 | part(OTHERS)?)
    }

    /// The list for a file that has another group than the one this is of.
    /// The group of the file gets nothing, since it is not the one that was
    /// meant. The members of the old one are among the others now, who get
    /// no more than it had. The entries with a name stay.
    pub(crate) fn without_the_group(mut self) -> io::Result<AccessList> {
        let Some(list) = &mut self.posix else { return Ok(self) };
        let unknown = || io::Error::new(io::ErrorKind::Unsupported, "an access list of a new kind");
        let group = permissions(list, GROUP).ok_or_else(unknown)?;
        let group = group & permissions(list, MASK).unwrap_or(group);
        let (_, entries) = list.split_at_mut(VERSION.len());
        for [kind, _, may, ..] in entries.as_chunks_mut::<8>().0 {
            match *kind {
                GROUP => *may = 0,
                OTHERS => *may &= group,
                _ => {}
            }
        }
        Ok(self)
    }
}

/// What the entry of `kind` lets do, in a POSIX list that has it.
fn permissions(list: &[u8], kind: u8) -> Option<u8> {
    let (entries, _) = list.strip_prefix(&VERSION)?.as_chunks::<8>();
    entries.iter().find(|[of, ..]| *of == kind).map(|[_, _, may, ..]| *may)
}

/// The attribute `name` of `file`, if it has it.
fn read(file: &File, name: &CStr) -> io::Result<Option<Vec<u8>>> {
    let mut value: Vec<u8> = Vec::new();
    loop {
        // SAFETY: the descriptor is open for as long as `file` is borrowed.
        // The name ends with a zero. `value` is as many bytes that may be
        // written as are given for it, and the call writes no more; for none
        // it writes nothing and only says how many it would.
        let length = unsafe {
            fgetxattr(file.as_fd(), name.as_ptr(), value.as_mut_ptr().cast(), value.len())
        };
        match usize::try_from(length) {
            Ok(length) if value.is_empty() && length > 0 => value.resize(length, 0),
            Ok(length) => {
                value.truncate(length);
                return Ok(Some(value));
            }
            Err(_) => {
                let error = io::Error::last_os_error();
                match error.raw_os_error() {
                    Some(none) if NONE.contains(&none) => return Ok(None),
                    // The list has grown since its length was asked for.
                    Some(ERANGE) if !value.is_empty() => value.clear(),
                    _ => return Err(error),
                }
            }
        }
    }
}

/// Lists for the tests of what is done with them.
#[cfg(test)]
#[expect(clippy::disallowed_methods, reason = "opens the directories of tests")]
pub(crate) mod text {
    use super::*;

    /// What a directory gives the files made in it.
    const DEFAULT: &CStr = c"system.posix_acl_default";

    impl AccessList {
        /// `text` is as `getfacl` writes it, with numbers for the names and
        /// a comma between the entries: `u::rw-,u:12345:r--,g::---,...`.
        pub(crate) fn from_text(text: &str) -> AccessList {
            let mut list = VERSION.to_vec();
            for entry in text.split(',') {
                let [kind, who, may] = entry.split(':').collect::<Vec<_>>()[..] else {
                    panic!("{entry}")
                };
                let kind: u8 = match (kind, who) {
                    ("u", "") => OWNER,
                    ("u", _) => 0x02,
                    ("g", "") => GROUP,
                    ("g", _) => 0x08,
                    ("m", _) => MASK,
                    _ => OTHERS,
                };
                let who: u32 = if who.is_empty() { u32::MAX } else { who.parse().unwrap() };
                let bit = |(letter, bit)| if may.contains(letter) { bit } else { 0 };
                list.extend([kind, 0, [('r', 4), ('w', 2), ('x', 1)].map(bit).iter().sum(), 0]);
                list.extend(who.to_le_bytes());
            }
            AccessList { posix: Some(list), of_a_server: [None, None] }
        }

        pub(crate) fn is_none(&self) -> bool {
            self.posix.is_none()
        }
    }

    /// Gives the directory a list for the files made in it. The answer is no
    /// where the file system keeps no lists, which that of a machine that
    /// runs the tests for a pull request does.
    pub(crate) fn set_default(directory: &std::path::Path, text: &str) -> bool {
        let directory = File::open(directory).unwrap();
        let list = AccessList::from_text(text).posix.unwrap();
        // SAFETY: as in `AccessList::set_on`.
        let done = unsafe {
            fsetxattr(directory.as_fd(), DEFAULT.as_ptr(), list.as_ptr().cast(), list.len(), 0)
        };
        let error = io::Error::last_os_error();
        if done == 0 {
            return true;
        }
        assert!(error.raw_os_error().is_some_and(|e| NONE.contains(&e)), "{error}");
        assert!(std::env::var_os("CI").is_none(), "no access lists here: {error}");
        eprintln!("not tested, for want of access lists: {error}");
        false
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn a_list_says_the_mode_of_its_file() {
        for (list, mode) in [
            ("u::rw-,g::r--,o::---", 0o640),
            // The mask, and not what the group may do.
            ("u::rw-,u:12345:rw-,g::---,m::rw-,o::r--", 0o664),
            ("u::r--,g::rw-,g:12345:r--,m::r--,o::---", 0o440),
        ] {
            assert_eq!(AccessList::from_text(list).mode(), Some(mode), "{list}");
        }
        let none = AccessList { posix: None, of_a_server: [None, None] };
        assert_eq!(none.mode(), None);
    }

    /// Nobody may do more than before: not the group the file has now, nor
    /// who was kept out as a member of the one it had.
    #[test]
    fn a_list_without_its_group_lets_nobody_do_more() {
        for (list, without) in [
            ("u::rw-,u:12345:rw-,g::r--,m::rw-,o::---", "u::rw-,u:12345:rw-,g::---,m::rw-,o::---"),
            ("u::rw-,g::---,g:12345:r--,m::r--,o::r--", "u::rw-,g::---,g:12345:r--,m::r--,o::---"),
            // The group had what the mask left it.
            ("u::rw-,u:12345:r--,g::rw-,m::r--,o::rw-", "u::rw-,u:12345:r--,g::---,m::r--,o::r--"),
        ] {
            let is = AccessList::from_text(list).without_the_group().unwrap();
            assert!(is == AccessList::from_text(without), "{list}: {:?}", is.posix);
        }
        let mut unknown = AccessList::from_text("u::rw-,g::r--,o::---");
        unknown.posix.as_mut().unwrap()[0] = 3;
        assert_eq!(unknown.mode(), None);
        assert!(unknown.without_the_group().is_err());
    }
}
