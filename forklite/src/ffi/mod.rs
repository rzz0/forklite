//! Every `unsafe` block of the library.
//!
//! The crate denies `unsafe_code`, and this module is the one place that
//! lifts it. `tests/policy.rs` fails when the keyword appears in any other
//! file. What leaves this module is safe to call: [`vfs`] is the SQLite VFS
//! over the page table, [`conn`] wraps the calls into SQLite that rusqlite
//! does not offer, [`host`] gives the VFS to a SQLite of the program's own, and
//! [`access_list`] and `open_file` wrap the calls into the system that the
//! standard library does not offer.

#![expect(unsafe_code, reason = "the one module that talks to a C interface")]

#[cfg(windows)]
pub(crate) mod access_list;
#[cfg(any(target_os = "linux", target_os = "android"))]
#[path = "access_list_linux.rs"]
pub(crate) mod access_list;
#[cfg(target_vendor = "apple")]
#[path = "access_list_macos.rs"]
pub(crate) mod access_list;
#[cfg(all(unix, not(any(target_os = "linux", target_os = "android", target_vendor = "apple"))))]
#[path = "access_list_none.rs"]
pub(crate) mod access_list;
pub(crate) mod conn;
pub(crate) mod host;
#[cfg(windows)]
pub(crate) mod open_file;
pub(crate) mod vfs;
