//! What `gen` leaves beside the generated code: a hash of each file it read and of each it wrote.
//! `crates/plugin-abi/build.rs` compiles this file too and compares them with the checkout, so that
//! a build after a forgotten or an interrupted `gen` says so, instead of failing somewhere inside
//! the generated code. It compares content, since a copied checkout has other modification times.
//!
//! This file uses the standard library only: `plugin-abi` would have to build any other crate for
//! its build script.

use std::collections::BTreeMap;
use std::path::Path;
use std::{fs, io};

/// Below the checkout: the code of the plugin protocol, and that of the toy its tests use.
pub const GENERATED: [&str; 2] = [
    "crates/plugin-abi/src/protocol/generated",
    "crates/plugin-abi/tests/toy/generated",
];

/// What they are made from. buffa's own generator is here by the exact version in `Cargo.toml`.
pub const SOURCES: [&str; 4] = [
    "crates/plugin-abi/tests/toy/toy.proto",
    "proto/protocol",
    "tools/protogen/Cargo.toml",
    "tools/protogen/src",
];

pub const STAMP: &str = "crates/plugin-abi/src/protocol/generated/stamp";

/// Records the checkout at `root` as it is now. An unchanged stamp isn't written again.
pub fn write(root: &Path) -> io::Result<()> {
    let text: String = state(root)?
        .iter()
        .map(|(path, hash)| format!("{hash:016x} {path}\n"))
        .collect();
    let stamp = root.join(STAMP);
    if fs::read(&stamp).is_ok_and(|old| old == text.as_bytes()) {
        return Ok(());
    }
    fs::write(stamp, text)
}

/// `Err` with one line for whoever builds, unless every file is as the last `gen` left it.
pub fn check(root: &Path) -> Result<(), String> {
    let what = match difference(root) {
        Ok(None) => return Ok(()),
        Ok(Some(what)) => what,
        Err(error) => format!("can't be compared with its schema: {error}"),
    };
    Err(format!(
        "the plugin protocol's generated code {what}. Run `gen`, in a new `devenv shell` if this \
         one is older than the checkout"
    ))
}

fn difference(root: &Path) -> io::Result<Option<String>> {
    let stamp = match fs::read_to_string(root.join(STAMP)) {
        Err(error) if error.kind() == io::ErrorKind::NotFound => {
            return Ok(Some("is missing".to_owned()));
        }
        stamp => stamp?,
    };
    let mut stamped: BTreeMap<&str, &str> = stamp
        .lines()
        .filter_map(|line| line.split_once(' '))
        .map(|(hash, path)| (path, hash))
        .collect();
    for (path, hash) in state(root)? {
        let what = match stamped.remove(path.as_str()) {
            Some(old) if old == format!("{hash:016x}") => continue,
            Some(_) => "has changed",
            None => "is new",
        };
        return Ok(Some(format!("is out of date: {path} {what}")));
    }
    let gone = stamped.keys().next();
    Ok(gone.map(|path| format!("is out of date: {path} is gone")))
}

/// The hash of each file in [`SOURCES`] and [`GENERATED`], by its path below `root`.
fn state(root: &Path) -> io::Result<BTreeMap<String, u64>> {
    let mut state = BTreeMap::new();
    for path in SOURCES.iter().chain(&GENERATED) {
        add(root, (*path).to_owned(), &mut state)?;
    }
    Ok(state)
}

fn add(root: &Path, path: String, state: &mut BTreeMap<String, u64>) -> io::Result<()> {
    let full = root.join(&path);
    let bytes = match fs::read_dir(&full) {
        Ok(entries) => {
            for entry in entries {
                let name = entry?.file_name();
                let name = name.to_string_lossy();
                // Neither the stamp itself, nor what an editor or the Finder leaves behind.
                let counts = !name.starts_with('.')
                    && (name.ends_with(".rs") || name.ends_with(".proto") || !name.contains('.'));
                if counts && format!("{path}/{name}") != STAMP {
                    add(root, format!("{path}/{name}"), state)?;
                }
            }
            return Ok(());
        }
        Err(error) if error.kind() == io::ErrorKind::NotFound => return Ok(()),
        Err(error) if error.kind() == io::ErrorKind::NotADirectory => fs::read(&full),
        Err(error) => Err(error),
    };
    let bytes = bytes.map_err(|error| io::Error::new(error.kind(), format!("{path}: {error}")))?;
    state.insert(path, fnv(&bytes));
    Ok(())
}

/// FNV-1a. It only has to notice that a file is another one.
fn fnv(bytes: &[u8]) -> u64 {
    bytes.iter().fold(0xcbf2_9ce4_8422_2325, |hash, byte| {
        (hash ^ u64::from(*byte)).wrapping_mul(0x0100_0000_01b3)
    })
}
