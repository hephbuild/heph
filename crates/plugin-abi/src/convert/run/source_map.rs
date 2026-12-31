//! Which target a file of the sandbox came from: a record of
//! `RunRequest.source_map_file` (`records.proto`).

use crate::convert::addr::{addr_from_pb, addr_to_pb};
use crate::convert::{check_inside, required, required_msg};
use crate::protocol::pb;
use anyhow::Context as _;
use hmodel::htaddr::Addr;
use std::ffi::OsString;
use std::os::unix::ffi::{OsStrExt as _, OsStringExt as _};
use std::path::{Path, PathBuf};

/// `path` is relative to the sandbox's workspace. It can hold any bytes that a
/// file system accepts.
pub fn source_map_entry_to_pb(path: &Path, addr: &Addr) -> anyhow::Result<pb::SourceMapEntry> {
    check_path(path)?;
    Ok(pb::SourceMapEntry {
        path: Some(path.as_os_str().as_bytes().to_vec()),
        addr: addr_to_pb(addr).context("SourceMapEntry.addr")?.into(),
        __buffa_unknown_fields: Default::default(),
    })
}

pub fn source_map_entry_from_pb(entry: pb::SourceMapEntry) -> anyhow::Result<(PathBuf, Addr)> {
    let pb::SourceMapEntry {
        path,
        addr,
        __buffa_unknown_fields: _,
    } = entry;
    let path = PathBuf::from(OsString::from_vec(required(path, "SourceMapEntry.path")?));
    check_path(&path)?;
    let addr = required_msg(addr, "SourceMapEntry.addr")?;
    Ok((path, addr_from_pb(addr).context("SourceMapEntry.addr")?))
}

/// The target that made the file declared this path, so the rule for a declared
/// path applies.
fn check_path(path: &Path) -> anyhow::Result<()> {
    check_inside(path.as_os_str().as_bytes(), "SourceMapEntry.path")
}

#[cfg(test)]
mod tests {
    use super::*;
    use hmodel::htaddr::parse_addr;

    #[test]
    fn a_path_crosses_whatever_its_bytes() {
        let addr = parse_addr("//a:b@k=v").expect("an address");
        // `app/./x` is what a target with `out = "./x"` makes.
        for path in [
            &b"a/b c"[..],
            b"a/\xff",
            b"..a/.b",
            b"app/./x",
            b"a//b",
            b"a/../b",
        ] {
            let path = PathBuf::from(OsString::from_vec(path.to_vec()));
            let entry = source_map_entry_to_pb(&path, &addr).expect("a record");
            let got = source_map_entry_from_pb(entry).expect("an entry");
            // This compares the text, because two `Path`s that differ only in a `.` are equal.
            assert_eq!(got.0.as_os_str(), path.as_os_str());
            assert_eq!(got.1, addr);
        }
    }

    #[test]
    fn a_path_that_leads_elsewhere_is_refused() {
        let addr = parse_addr("//a:b").expect("an address");
        for path in ["/a", "..", "../a", "a/../../a"] {
            source_map_entry_to_pb(Path::new(path), &addr).expect_err(path);
            let entry = pb::SourceMapEntry {
                path: Some(path.into()),
                addr: addr_to_pb(&addr).expect("an address").into(),
                ..Default::default()
            };
            source_map_entry_from_pb(entry).expect_err(path);
        }
    }
}
