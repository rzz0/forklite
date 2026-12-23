//! Every `unsafe` block of the library.
//!
//! The crate denies `unsafe_code`, and this module is the one place that
//! lifts it. `tests/policy.rs` fails when the keyword appears in any other
//! file. What leaves this module is safe to call: [`vfs`] is the SQLite VFS
//! over the page table, [`conn`] wraps the calls into SQLite that rusqlite
//! does not offer, and `access_list` those into Windows that the standard
//! library does not.

#![expect(unsafe_code, reason = "the one module that talks to a C interface")]

#[cfg(windows)]
pub(crate) mod access_list;
pub(crate) mod conn;
pub(crate) mod vfs;
