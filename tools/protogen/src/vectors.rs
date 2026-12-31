//! What is recorded of each converter, `revs/rNNNN.vectors`: which files there have to be, and the
//! hash of each, which the digest of its number covers. This tool can't run a converter. The test
//! that writes a file, `plugin-abi`'s `protocol::converters_tests`, checks that it has what its
//! converter gives.

use crate::{Problems, Protocol, reshape};
use anyhow::Context;
use sha2::{Digest as _, Sha256};
use std::collections::BTreeMap;
use std::io::ErrorKind;
use std::path::Path;

/// Where the plugin protocol's converters are, below the checkout.
pub const REVS: &str = "crates/plugin-abi/src/revs";

const RECORD: &str = "give it examples in `crates/plugin-abi/src/protocol/converters_tests.rs`, record them with \
     `HEPH_VECTORS_UPDATE=1 cargo test -p plugin-abi --lib converters`, then run `cargo run -p protogen -- seal`";

/// The tests that each converter has in its own file, and what they hold. The vectors record what a
/// converter does, and these say that it is right: that nothing is lost on the way.
const LAWS: [(&str, &str); 2] = [
    (
        "down_up_is_identity",
        "converted up and down again, each old value has to be what it was",
    ),
    (
        "up_down_is_identity",
        "converted down and up again, each new value has to be what it was",
    ),
];

/// The vectors files of a protocol.
#[derive(Debug, Default)]
pub struct Vectors {
    /// The SHA-256 of each converter's file, by its number.
    pub hashes: BTreeMap<u32, [u8; 32]>,
    /// The converters of which something isn't recorded or tested, and the files without a
    /// converter. Not an error of [`read`]: a new converter's file is written by a test, which needs
    /// the generated code, and so a sealed ledger, before there is one.
    pub wrong: Problems,
}

/// Reads the vectors files in `dir`, which needn't exist.
pub fn read(dir: &Path, protocol: &Protocol) -> anyhow::Result<Vectors> {
    let mut files = files(dir)?;
    let mut out = Vectors::default();
    for number in 1..=protocol.top {
        let functions = reshape::functions(protocol, number);
        if functions.is_empty() {
            continue;
        }
        laws(dir, number, &mut out.wrong)?;
        let file = format!("r{number:04}.vectors");
        let Some(bytes) = files.remove(&file) else {
            let what = format!("number {number} has a converter, and nothing records what it does");
            out.wrong.add(file, format_args!("{what}: {RECORD}"));
            continue;
        };
        let text = String::from_utf8_lossy(&bytes);
        for function in functions {
            if !text.lines().any(|line| line == function) {
                let what = format!("nothing records what the converter does for `{function}`");
                out.wrong.add(&file, format_args!("{what}: {RECORD}"));
            }
        }
        out.hashes.insert(number, Sha256::digest(&bytes).into());
    }
    for file in files.keys() {
        out.wrong.add(
            file,
            "no number has a converter that this file would record: delete it, or put the converter's `until` and `since` back into the schema",
        );
    }
    Ok(out)
}

/// Adds the [`LAWS`] that the converter of `number` has no test for. Only a test that always runs
/// counts, as rustfmt writes one: `#[test]`, and `fn` on the next line.
fn laws(dir: &Path, number: u32, wrong: &mut Problems) -> anyhow::Result<()> {
    let file = format!("r{number:04}.rs");
    let path = dir.join(&file);
    let source = match std::fs::read_to_string(&path) {
        Err(err) if err.kind() == ErrorKind::NotFound => String::new(),
        source => source.with_context(|| format!("reading {}", path.display()))?,
    };
    let lines = || source.lines().map(str::trim);
    for (law, what) in LAWS {
        let head = format!("fn {law}()");
        let tested = |(before, line): (&str, &str)| before == "#[test]" && line.starts_with(&head);
        if !lines().zip(lines().skip(1)).any(tested) {
            wrong.add(
                &file,
                format_args!("number {number}'s converter has no test `{law}`: {what}; `r0002.rs` has one to copy from"),
            );
        }
    }
    Ok(())
}

/// The files in `dir` whose names end in `.vectors`.
fn files(dir: &Path) -> anyhow::Result<BTreeMap<String, Vec<u8>>> {
    let mut files = BTreeMap::new();
    let entries = match std::fs::read_dir(dir) {
        Err(err) if err.kind() == ErrorKind::NotFound => return Ok(files),
        entries => entries.with_context(|| format!("listing {}", dir.display()))?,
    };
    for entry in entries {
        let path = entry
            .with_context(|| format!("listing {}", dir.display()))?
            .path();
        if path.extension().is_some_and(|ext| ext == "vectors")
            && let Some(name) = path.file_name()
        {
            let bytes =
                std::fs::read(&path).with_context(|| format!("reading {}", path.display()))?;
            files.insert(name.to_string_lossy().into_owned(), bytes);
        }
    }
    Ok(files)
}
