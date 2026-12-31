//! A plugin's assets (`AssetRequest` and `AssetReply` in `heph.proto`).
//!
//! The types here say what the messages say. `HostAssetTree` does not say
//! whether an asset is a file or a directory: the one file of a file asset has
//! the asset's name, and so can the one file in a directory. The code that reads
//! the asset for heph knows which it is, and makes an [`Asset`].

use super::{check_relative, each, required, required_msg};
use crate::protocol::pb;
use anyhow::{Context as _, bail};
use std::path::{Path, PathBuf};

/// One asset, on heph's disk.
#[derive(Debug, Clone, PartialEq, Eq)]
pub enum Asset {
    File {
        /// Absolute.
        path: PathBuf,
        facts: Facts,
    },
    Directory {
        /// Absolute.
        root: PathBuf,
        /// Every file in it, in the order of the bytes of their paths.
        files: Vec<Entry>,
    },
}

/// One file of an [`Asset::Directory`].
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct Entry {
    /// Relative to the asset's root.
    pub path: String,
    pub facts: Facts,
}

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub struct Facts {
    /// Of its content. `None`: the file is the user's own and can change, so
    /// the plugin hashes it itself.
    pub sha256: Option<[u8; 32]>,
    pub executable: bool,
}

/// The name as the plugin's manifest has it.
pub fn asset_request_to_pb(name: &str) -> pb::AssetRequest {
    pb::AssetRequest {
        name: Some(name.to_owned()),
        __buffa_unknown_fields: Default::default(),
    }
}

pub fn asset_request_from_pb(r: pb::AssetRequest) -> anyhow::Result<String> {
    let pb::AssetRequest {
        name,
        __buffa_unknown_fields: _,
    } = r;
    required(name, "AssetRequest.name")
}

pub fn asset_to_pb(a: Asset) -> anyhow::Result<pb::AssetReply> {
    use pb::asset_reply::{self as m, Asset as Arm};
    let asset = match a {
        Asset::File { path, facts } => Arm::from(m::File {
            path: Some(path_to_pb(&path, FILE_PATH)?),
            facts: facts_to_pb(facts).into(),
            __buffa_unknown_fields: Default::default(),
        }),
        Asset::Directory { root, files } => {
            check_files(&files)?;
            Arm::from(m::Directory {
                root: Some(path_to_pb(&root, ROOT)?),
                files: files.into_iter().map(entry_to_pb).collect(),
                __buffa_unknown_fields: Default::default(),
            })
        }
    };
    Ok(pb::AssetReply {
        asset: Some(asset),
        __buffa_unknown_fields: Default::default(),
    })
}

pub fn asset_from_pb(r: pb::AssetReply) -> anyhow::Result<Asset> {
    use pb::asset_reply::{self as m, Asset as Arm};
    let pb::AssetReply {
        asset,
        __buffa_unknown_fields: _,
    } = r;
    Ok(match required(asset, "AssetReply.asset")? {
        Arm::File(file) => {
            let m::File {
                path,
                facts,
                __buffa_unknown_fields: _,
            } = *file;
            Asset::File {
                path: path_from_pb(path, FILE_PATH)?,
                facts: facts_from_pb(required_msg(facts, "AssetReply.File.facts")?)?,
            }
        }
        Arm::Directory(directory) => {
            let m::Directory {
                root,
                files,
                __buffa_unknown_fields: _,
            } = *directory;
            let root = path_from_pb(root, ROOT)?;
            let files: Vec<Entry> = each(files, FILES, entry_from_pb)?;
            check_files(&files)?;
            Asset::Directory { root, files }
        }
    })
}

const FILE_PATH: &str = "AssetReply.File.path";
const ROOT: &str = "AssetReply.Directory.root";
const FILES: &str = "AssetReply.Directory.files";
const ENTRY_PATH: &str = "AssetReply.Directory.Entry.path";

fn entry_to_pb(e: Entry) -> pb::asset_reply::directory::Entry {
    let Entry { path, facts } = e;
    pb::asset_reply::directory::Entry {
        path: Some(path),
        facts: facts_to_pb(facts).into(),
        __buffa_unknown_fields: Default::default(),
    }
}

fn entry_from_pb(e: pb::asset_reply::directory::Entry) -> anyhow::Result<Entry> {
    let pb::asset_reply::directory::Entry {
        path,
        facts,
        __buffa_unknown_fields: _,
    } = e;
    Ok(Entry {
        path: required(path, ENTRY_PATH)?,
        facts: facts_from_pb(required_msg(facts, "AssetReply.Directory.Entry.facts")?)?,
    })
}

/// No path leaves the root, and they are sorted, so none is there twice.
fn check_files(files: &[Entry]) -> anyhow::Result<()> {
    for file in files {
        check_relative(&file.path, ENTRY_PATH)?;
    }
    let unsorted = files
        .iter()
        .zip(files.iter().skip(1))
        .find(|(a, b)| a.path >= b.path);
    if let Some((a, b)) = unsorted {
        bail!("{FILES} has {:?} before {:?}", a.path, b.path);
    }
    Ok(())
}

fn facts_to_pb(f: Facts) -> pb::asset_reply::FileFacts {
    let Facts { sha256, executable } = f;
    pb::asset_reply::FileFacts {
        sha256: sha256.map(|hash| hash.to_vec()),
        executable: Some(executable),
        __buffa_unknown_fields: Default::default(),
    }
}

fn facts_from_pb(f: pb::asset_reply::FileFacts) -> anyhow::Result<Facts> {
    let pb::asset_reply::FileFacts {
        sha256,
        executable,
        __buffa_unknown_fields: _,
    } = f;
    let hash = |bytes: Vec<u8>| {
        <[u8; 32]>::try_from(bytes).map_err(|bytes| {
            let len = bytes.len();
            anyhow::anyhow!("AssetReply.FileFacts.sha256 has {len} bytes, and it has 32")
        })
    };
    Ok(Facts {
        sha256: sha256.map(hash).transpose()?,
        executable: required(executable, "AssetReply.FileFacts.executable")?,
    })
}

fn path_to_pb(path: &Path, field: &'static str) -> anyhow::Result<String> {
    let text = path
        .to_str()
        .with_context(|| format!("{field} is {}, which is not UTF-8", path.display()))?;
    check_absolute(path, field)?;
    Ok(text.to_owned())
}

fn path_from_pb(path: Option<String>, field: &'static str) -> anyhow::Result<PathBuf> {
    let path = PathBuf::from(required(path, field)?);
    check_absolute(&path, field)?;
    Ok(path)
}

fn check_absolute(path: &Path, field: &'static str) -> anyhow::Result<()> {
    if !path.is_absolute() {
        bail!("{field} is {}, which is not absolute", path.display());
    }
    Ok(())
}

#[cfg(test)]
mod tests {
    use super::super::testing::{refused, sent};
    use super::*;

    fn entry(path: &str, sha256: Option<[u8; 32]>, executable: bool) -> Entry {
        let facts = Facts { sha256, executable };
        Entry {
            path: path.to_owned(),
            facts,
        }
    }

    fn directory(files: Vec<Entry>) -> Asset {
        Asset::Directory {
            root: PathBuf::from("/store/é x"),
            files,
        }
    }

    #[test]
    fn an_asset_comes_back() {
        let facts = Facts {
            sha256: Some([7; 32]),
            executable: true,
        };
        let assets = [
            Asset::File {
                path: PathBuf::from("/store/tool"),
                facts,
            },
            directory(vec![]),
            // One file with the asset's own name: still a directory.
            directory(vec![entry("tool", Some([0; 32]), false)]),
            // The order of the bytes, not of the parts: `-` is before `/`.
            directory(vec![
                entry("B", None, false),
                entry("a-b", None, true),
                entry("a/b", None, false),
            ]),
        ];
        for asset in assets {
            let message = asset_to_pb(asset.clone()).expect("writes");
            assert_eq!(asset_from_pb(sent(&message)).expect("reads"), asset);
        }
        let name = asset_request_from_pb(sent(&asset_request_to_pb("tool"))).expect("reads");
        assert_eq!(name, "tool");
    }

    #[test]
    fn a_directory_is_sorted_and_holds_its_files_on_both_sides() {
        let cases = [
            (vec!["b", "a"], format!("{FILES} has \"b\" before \"a\"")),
            (vec!["a", "a"], format!("{FILES} has \"a\" before \"a\"")),
            (
                vec!["a/../../x"],
                format!(
                    "{ENTRY_PATH} is \"a/../../x\", and a relative path has no empty part, no `.` \
                     and no `..`"
                ),
            ),
        ];
        for (paths, says) in cases {
            let files: Vec<_> = paths.iter().map(|p| entry(p, None, false)).collect();
            refused(asset_to_pb(directory(files.clone())), &says);
            let mut message = asset_to_pb(directory(vec![])).expect("writes");
            let Some(pb::asset_reply::Asset::Directory(d)) = &mut message.asset else {
                panic!("a directory");
            };
            d.files = files.into_iter().map(entry_to_pb).collect();
            refused(asset_from_pb(message), &says);
        }
    }

    #[test]
    fn a_message_says_what_the_schema_requires() {
        refused(
            asset_request_from_pb(Default::default()),
            "AssetRequest.name is missing",
        );
        refused(
            asset_from_pb(Default::default()),
            "AssetReply.asset is missing",
        );
        type Change = fn(&mut pb::asset_reply::File);
        let cases: [(Change, &str); 5] = [
            (|f| f.path = None, "File.path is missing"),
            (
                |f| f.path = Some("x".to_owned()),
                "File.path is x, which is not absolute",
            ),
            (|f| f.facts = Default::default(), "File.facts is missing"),
            (
                |f| f.facts.get_or_insert_default().sha256 = Some(vec![0; 31]),
                "FileFacts.sha256 has 31 bytes, and it has 32",
            ),
            (
                |f| f.facts.get_or_insert_default().executable = None,
                "FileFacts.executable is missing",
            ),
        ];
        for (change, says) in cases {
            let facts = Facts {
                sha256: None,
                executable: false,
            };
            let path = PathBuf::from("/x");
            let mut message = asset_to_pb(Asset::File { path, facts }).expect("writes");
            let Some(pb::asset_reply::Asset::File(file)) = &mut message.asset else {
                panic!("a file");
            };
            change(file);
            refused(asset_from_pb(message), &format!("AssetReply.{says}"));
        }
    }
}
