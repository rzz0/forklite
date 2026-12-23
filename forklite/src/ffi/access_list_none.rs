//! For the systems whose access lists the library cannot read, such as the
//! BSDs. A list is lost there, and nothing says that there was one.

use std::fs::File;
use std::io;

#[derive(Clone, PartialEq, Eq)]
pub(crate) struct AccessList;

impl AccessList {
    pub(crate) fn of(_file: &File) -> io::Result<AccessList> {
        Ok(AccessList)
    }

    pub(crate) fn set_on(&self, _file: &File) -> io::Result<()> {
        Ok(())
    }

    pub(crate) fn mode(&self) -> Option<u32> {
        None
    }

    pub(crate) fn without_the_group(self) -> io::Result<AccessList> {
        Ok(self)
    }
}
