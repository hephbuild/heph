//! All Rust code of one protocol, and that of a checkout: the plugin protocol's, and the toy's that
//! `plugin-abi`'s tests use. No commit has it; `gen` writes it.

use crate::stamp::{self, GENERATED, SOURCES};
use crate::tree::{Tree, generate};
use crate::{Protocol, check, codec, descriptor, load_unrecorded, ops, reshape};
use anyhow::Context;
use std::collections::BTreeMap;
use std::path::Path;

/// The first line of each file. The `mod` lines have `rustfmt::skip` too, but rustfmt doesn't see
/// them when it is given the file itself, as by an editor on saving it.
const UNFORMATTED: &str = "#![cfg_attr(rustfmt, rustfmt_skip)]\n";

/// The files of a checked protocol, by name. `set` is what it was read from.
pub fn files(
    set: &[u8],
    package: &str,
    protocol: &Protocol,
) -> anyhow::Result<BTreeMap<&'static str, String>> {
    let mut files = BTreeMap::new();
    for tree in [Tree::Pb, Tree::Wire] {
        files.extend(generate(set, package, protocol, tree)?);
    }
    files.extend(codec::generate(protocol));
    files.extend([reshape::generate(protocol), ops::generate(protocol)]);
    for text in files.values_mut() {
        text.insert_str(0, UNFORMATTED);
    }
    Ok(files)
}

/// Writes all generated code of the checkout at `root` and stamps it. Returns the files that were
/// not as they had to be, by their paths below `root`; no other is touched. Nothing is written
/// before both schemas are read and checked, and the stamp comes last: it has the hash of each
/// file, so whatever an interrupted run leaves doesn't fit it.
pub fn checkout(root: &Path) -> anyhow::Result<Vec<String>> {
    let schema = load_unrecorded(root)?;
    let protocol = files(&schema.set, crate::PACKAGE, &schema.protocol)?;
    let toy = toy(root)?;
    let mut written = Vec::new();
    for (dir, files) in GENERATED.into_iter().zip([protocol, toy]) {
        let names = write(&root.join(dir), &files)?;
        written.extend(names.iter().map(|name| format!("{dir}/{name}")));
    }
    stamp::write(root).context("stamping the generated code")?;
    Ok(written)
}

fn toy(root: &Path) -> anyhow::Result<BTreeMap<&'static str, String>> {
    let [path, ..] = SOURCES;
    let schema =
        std::fs::read_to_string(root.join(path)).with_context(|| format!("reading {path}"))?;
    let set = descriptor::build_toy(root, &schema)?;
    let protocol = Protocol::read(&set, "heph.toy").with_context(|| format!("reading {path}"))?;
    check::schema(&protocol).with_context(|| format!("checking {path}"))?;
    files(&set, "heph.toy", &protocol)
}

/// Makes `files` the Rust files of `dir`. Returns the names of those it wrote or removed.
fn write(dir: &Path, files: &BTreeMap<&'static str, String>) -> anyhow::Result<Vec<String>> {
    std::fs::create_dir_all(dir).with_context(|| format!("creating {}", dir.display()))?;
    let mut written = Vec::new();
    for (name, text) in files {
        let path = dir.join(name);
        if std::fs::read(&path).is_ok_and(|old| old == text.as_bytes()) {
            continue;
        }
        std::fs::write(&path, text).with_context(|| format!("writing {}", path.display()))?;
        written.push((*name).to_owned());
    }
    for entry in std::fs::read_dir(dir).with_context(|| format!("listing {}", dir.display()))? {
        let entry = entry.with_context(|| format!("listing {}", dir.display()))?;
        if let Ok(name) = entry.file_name().into_string()
            && name.ends_with(".rs")
            && !files.contains_key(name.as_str())
        {
            let path = entry.path();
            std::fs::remove_file(&path).with_context(|| format!("removing {}", path.display()))?;
            written.push(name);
        }
    }
    Ok(written)
}
