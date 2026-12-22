//! Windows has no POSIX ACLs, `chattr` flags or `user.*` attributes. What a copy must keep
//! besides the data are the hidden, system and archive attributes.

use std::io;
use std::path::Path;

pub fn copy_all(source: &Path, target: &Path) -> io::Result<()> {
    let attributes = crate::sys::attributes_of(&std::fs::symlink_metadata(source)?);
    crate::sys::set_attributes(target, attributes.unwrap_or(0))
}

pub fn has_extended_acl(_path: &Path) -> bool {
    false
}
