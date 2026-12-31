//! The bytes that a cache key is the hash of, format `k4`.
//!
//! `docs/CACHE_KEYS.md` has the table. Every number is 8 bytes, the lowest
//! first. The length of every text and every list is written before it, so no
//! two keys write the same bytes. A change of any byte here moves every key of
//! every user: it is a new format, with a new [`KEY_FORMAT_NAME`].

use super::keyed_entries;
use crate::engine::driver::TargetAddr;
use crate::engine::driver::targetdef::path::{Content, Path};
use crate::engine::driver::targetdef::{Input, InputMode, Output};
use crate::engine::key_record::{KEY_FORMAT_NAME, KeyPathKind, KeyReferenceKind};
use crate::engine::result::ExtendedTargetDef;
use anyhow::Context as _;
use hcore::references::{Reference, ReferenceKind};
use hmodel::htaddr::Addr;
use hplugin::driver::input_facts::{InputFacts, Role, Staging};
use hplugin::eresult::{ArtifactMeta, MetaKind};
use std::collections::{BTreeMap, BTreeSet};

/// A declared path's [`Content`].
const PATH_FILE: u8 = 0;
const PATH_DIR: u8 = 1;
const PATH_GLOB: u8 = 2;

/// An input's [`InputMode`].
const MODE_STANDARD: u8 = 0;
const MODE_LINK: u8 = 1;
const MODE_TOOL: u8 = 2;

/// An entry's [`MetaKind`]. [`MetaKind::Opaque`] has none, since it never
/// reaches a key ([`keyed_entries`]).
pub(super) const KIND_OUTPUT: u8 = 0;
pub(super) const KIND_SUPPORT: u8 = 1;

/// A number as a key holds it.
pub(super) fn num(n: usize) -> [u8; 8] {
    (n as u64).to_le_bytes()
}

fn put_num(buf: &mut Vec<u8>, n: usize) {
    buf.extend_from_slice(&num(n));
}

pub(super) fn put_bytes(buf: &mut Vec<u8>, bytes: &[u8]) {
    put_num(buf, bytes.len());
    buf.extend_from_slice(bytes);
}

fn put_opt(buf: &mut Vec<u8>, text: Option<&str>) {
    match text {
        None => buf.push(0),
        Some(text) => {
            buf.push(1);
            put_bytes(buf, text.as_bytes());
        }
    }
}

/// What a key holds of its target itself, without the records of its inputs.
/// It is sorted as in the key, and leaves out what is in no key.
///
/// [`write_key`](super::write_key) is given this and no def, and
/// [`KeyReport`](crate::engine::key_record::KeyReport) destructures it. So a
/// new fact in a key must be a field here, and does not compile until
/// `heph inspect hashin --inputs` shows it.
#[derive(Debug)]
pub(crate) struct KeyParts<'a> {
    pub driver: &'a str,
    pub def_hash: &'a [u8],
    /// Each kind of reference in the target's options, by the word its author
    /// wrote. The set says which kinds this heph resolves there, so a heph
    /// that reads `${word://…}` as plain text writes other bytes. How often a
    /// reference is there, and where, is in the def hash and the records.
    pub references: BTreeSet<ReferencePart<'a>>,
    /// The paths of each output group, by the group's name. A group that
    /// several outputs share is one list.
    pub outputs: BTreeMap<&'a str, Vec<PathPart<'a>>>,
    pub support_files: Vec<PathPart<'a>>,
}

/// A reference, ordered by its word, then its text.
#[derive(Debug, Clone, Copy, PartialEq, Eq, PartialOrd, Ord)]
pub(crate) struct ReferencePart<'a> {
    /// The text of `kind` in the key.
    pub word: &'static str,
    /// Empty for one that names a target.
    pub text: &'a str,
    pub kind: KeyReferenceKind,
}

/// A declared path, ordered by its fields.
#[derive(Debug, Clone, Copy, PartialEq, Eq, PartialOrd, Ord)]
pub(crate) struct PathPart<'a> {
    pub kind: KeyPathKind,
    pub path: &'a str,
    pub collect: bool,
}

impl<'a> KeyParts<'a> {
    pub(crate) fn of(def: &'a ExtendedTargetDef) -> Self {
        let target_def = &*def.target_def;
        let mut outputs: BTreeMap<&str, Vec<PathPart>> = BTreeMap::new();
        for Output { group, paths } in &target_def.outputs {
            let paths = paths.iter().map(PathPart::of);
            outputs.entry(group).or_default().extend(paths);
        }
        outputs.values_mut().for_each(|paths| paths.sort_unstable());
        let mut support_files: Vec<_> = target_def.support_files.iter().map(PathPart::of).collect();
        support_files.sort_unstable();
        Self {
            driver: &def.driver,
            def_hash: &target_def.hash,
            references: def.references.iter().map(ReferencePart::of).collect(),
            outputs,
            support_files,
        }
    }

    /// Part 8: the fields that the format did not have when it was made. There
    /// are none, so every field is ignored here: another part writes it.
    ///
    /// The key of a credential does not hold what a later part says of an
    /// input ([`LaterPart`]).
    pub(super) fn later(&self) -> Vec<LaterPart> {
        let Self {
            driver: _,
            def_hash: _,
            references: _,
            outputs: _,
            support_files: _,
        } = self;
        Vec::new()
    }
}

impl<'a> ReferencePart<'a> {
    /// A new kind does not compile until it has its word here, and a decision
    /// on its text. A kind that names a target has no text: the text holds the
    /// address, and renaming a producer must move no key. The content it
    /// brings is in its input's record.
    fn of(reference: &'a Reference) -> Self {
        use KeyReferenceKind as Kind;
        let (word, text, kind) = match reference.kind() {
            ReferenceKind::Read => ("read", "", Kind::Read),
            ReferenceKind::RuntimeRead => ("runtime_read", "", Kind::RuntimeRead),
            ReferenceKind::Src => ("src", "", Kind::Src),
            ReferenceKind::Resource => ("resource", reference.text(), Kind::Resource),
            ReferenceKind::Endpoint => ("endpoint", reference.text(), Kind::Endpoint),
        };
        Self { word, text, kind }
    }
}

impl<'a> PathPart<'a> {
    fn of(path: &'a Path) -> Self {
        // Destructured, so that a new field is decided on here. The codegen
        // mode is in no key: it says what heph does with a file after the run,
        // and heph reads it from the def it has then.
        let Path {
            content,
            codegen_tree: _,
            collect,
        } = path;
        let (kind, path) = match content {
            Content::FilePath(path) => (KeyPathKind::File, path),
            Content::DirPath(path) => (KeyPathKind::Dir, path),
            Content::Glob(path) => (KeyPathKind::Glob, path),
        };
        Self {
            kind,
            path,
            collect: *collect,
        }
    }
}

/// Parts 1 to 3: the format's name and a zero, the driver's name and its def
/// hash. The driver is in there because two may give a def the same hash.
pub(super) fn put_driver(buf: &mut Vec<u8>, driver: &str, def_hash: &[u8]) {
    buf.extend_from_slice(KEY_FORMAT_NAME.as_bytes());
    buf.push(0);
    put_bytes(buf, driver.as_bytes());
    put_bytes(buf, def_hash);
}

/// Part 4.
pub(super) fn put_references(buf: &mut Vec<u8>, references: &BTreeSet<ReferencePart<'_>>) {
    put_num(buf, references.len());
    for ReferencePart {
        word,
        text,
        kind: _,
    } in references
    {
        put_bytes(buf, word.as_bytes());
        put_bytes(buf, text.as_bytes());
    }
}

/// Part 5.
pub(super) fn put_outputs(buf: &mut Vec<u8>, outputs: &BTreeMap<&str, Vec<PathPart<'_>>>) {
    put_num(buf, outputs.len());
    for (group, paths) in outputs {
        put_bytes(buf, group.as_bytes());
        put_paths(buf, paths);
    }
}

/// One group's paths, or the support files (part 6): a sorted list. Without
/// it, a driver that forgets a path in its def hash is served an entry that
/// lacks the file.
pub(super) fn put_paths(buf: &mut Vec<u8>, paths: &[PathPart<'_>]) {
    put_num(buf, paths.len());
    for PathPart {
        kind,
        path,
        collect,
    } in paths
    {
        buf.push(match kind {
            KeyPathKind::File => PATH_FILE,
            KeyPathKind::Dir => PATH_DIR,
            KeyPathKind::Glob => PATH_GLOB,
        });
        put_bytes(buf, path.as_bytes());
        buf.push(u8::from(*collect));
    }
}

/// A fact that the format did not know when it was made, by a name that no
/// part had before, and its bytes. Only a target that uses the fact has it, so
/// the keys of all others stay.
///
/// **Only a `hashin` has these.** The key of a credential is made of the
/// records of its producer's inputs ([`key_record`](super::key_record)) and
/// of no later part. So a part that says something of an input must be written
/// there too (`ProducerInputKey` in `credential.rs`). Otherwise heph serves a
/// credential that was made without it.
pub(super) type LaterPart = (&'static str, Vec<u8>);

/// Part 8, after the last record. Their number is not written: the number
/// before the records says where the records end.
pub(super) fn put_later_parts(buf: &mut Vec<u8>, mut parts: Vec<LaterPart>) {
    parts.sort_unstable();
    for (name, content) in &parts {
        put_bytes(buf, name.as_bytes());
        put_bytes(buf, content);
    }
}

/// Buffers [`put_record`] reuses from one record to the next.
#[derive(Default)]
pub(super) struct RecordScratch<'a> {
    filters: Vec<&'a str>,
    entries: Vec<&'a ArtifactMeta>,
}

/// What a key holds of an input itself, without its producer's entries.
///
/// As with [`KeyParts`], [`put_record`] writes these fields and nothing else of
/// the input. [`KeyRecord`](crate::engine::key_record::KeyRecord) destructures
/// them, so a new field does not compile until it is shown.
pub(crate) struct InputParts<'a, Own> {
    pub origin_id: &'a str,
    /// The key holds the whole address when `source_map` is true, only the
    /// package for a tool, and otherwise nothing.
    pub producer: &'a Addr,
    pub source_map: bool,
    pub staged: bool,
    pub mode: &'a InputMode,
    pub staging: Staging,
    pub unpack_root: Option<&'a str>,
    pub role: Role,
    /// The driver's own annotations, sorted by name.
    pub own: Own,
    /// The group it selects.
    pub group: Option<&'a str>,
    /// In no order.
    pub filters: &'a [String],
}

/// The [`InputParts`] of `input`. What they leave out: the tool hint, `origin`
/// and `dep_name`, which are for the user.
pub(crate) fn input_parts(
    input: &Input,
) -> anyhow::Result<InputParts<'_, impl Iterator<Item = (&str, &str)> + Clone>> {
    // Destructured, so that a new field is decided on here.
    let Input {
        r#ref: r,
        mode,
        origin_id,
        annotations: _,
        hashed: _,
        runtime: staged,
        origin: _,
        dep_name: _,
    } = input;
    let TargetAddr {
        r#ref: producer,
        output,
        filters,
    } = r;
    let facts = InputFacts::of(input).with_context(|| format!("the input {r}"))?;
    Ok(InputParts {
        origin_id,
        producer,
        source_map: facts.source_map,
        staged: *staged,
        mode,
        // An input that does not say is keyed as copied: the run gets the same
        // files.
        staging: facts.staging.unwrap_or(Staging::Copied),
        unpack_root: facts.unpack_root,
        role: facts.role,
        own: facts.own(),
        group: output.as_deref(),
        filters,
    })
}

/// Appends the record of `input` (part 7), whose producer's result is `meta`:
/// its [`InputParts`] and its [`keyed_entries`].
pub(super) fn put_record<'a>(
    buf: &mut Vec<u8>,
    scratch: &mut RecordScratch<'a>,
    input: &'a Input,
    meta: &'a [ArtifactMeta],
) -> anyhow::Result<()> {
    let InputParts {
        origin_id,
        producer,
        source_map,
        staged,
        mode,
        staging,
        unpack_root,
        role,
        own,
        group,
        filters,
    } = input_parts(input)?;

    put_bytes(buf, origin_id.as_bytes());
    if source_map {
        buf.push(1);
        put_bytes(buf, producer.package.as_str().as_bytes());
        put_bytes(buf, producer.name.as_bytes());
        put_num(buf, producer.args.len());
        for (key, value) in &producer.args {
            put_bytes(buf, key.as_bytes());
            put_bytes(buf, value.as_bytes());
        }
    } else {
        buf.push(0);
    }
    buf.push(u8::from(staged));
    match mode {
        InputMode::Standard => buf.push(MODE_STANDARD),
        InputMode::Link => buf.push(MODE_LINK),
        InputMode::Tool => {
            // The run is told where the tool's package begins, and no content
            // hash holds that.
            buf.push(MODE_TOOL);
            put_bytes(buf, producer.package.as_str().as_bytes());
        }
    }
    buf.push(staging.number());
    put_opt(buf, unpack_root);
    buf.push(role.number());
    put_num(buf, own.clone().count());
    for (name, value) in own {
        put_bytes(buf, name.as_bytes());
        put_bytes(buf, value.as_bytes());
    }
    put_opt(buf, group);

    scratch.filters.clear();
    scratch.filters.extend(filters.iter().map(String::as_str));
    scratch.filters.sort_unstable();
    put_num(buf, scratch.filters.len());
    for filter in &scratch.filters {
        put_bytes(buf, filter.as_bytes());
    }

    scratch.entries.clear();
    scratch.entries.extend(keyed_entries(&input.r#ref, meta)?);
    scratch.entries.sort_unstable_by(|a, b| {
        (a.hashout.as_str(), a.group.as_str(), a.kind).cmp(&(
            b.hashout.as_str(),
            b.group.as_str(),
            b.kind,
        ))
    });
    put_num(buf, scratch.entries.len());
    for m in &scratch.entries {
        buf.push(match m.kind {
            MetaKind::Output => KIND_OUTPUT,
            MetaKind::Support => KIND_SUPPORT,
            MetaKind::Opaque => {
                anyhow::bail!("dep {producer}: an opaque artifact reached its key")
            }
        });
        put_bytes(buf, m.group.as_bytes());
        put_bytes(buf, m.hashout.as_bytes());
    }
    Ok(())
}
