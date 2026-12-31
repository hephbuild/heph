//! Where in the `.proto` files an element stands, by the name that the digest's lines give it.

use crate::PACKAGE;
use anyhow::Context;
use buffa_descriptor::DescriptorPool;
use buffa_descriptor::generated::descriptor::{
    DescriptorProto, EnumDescriptorProto, FileDescriptorProto,
};
use std::collections::BTreeMap;
use std::path::{Path, PathBuf};

/// The schema, below the checkout.
pub(crate) const SCHEMA: &str = "proto/protocol";

/// The places of one schema's elements.
#[derive(Debug)]
pub(crate) struct Places {
    /// By `message M`, `field M.3` or `value E.3`: a file below `proto`, and a line.
    elements: BTreeMap<String, (String, usize)>,
    /// The files of the schema, for what only an annotation names.
    texts: Vec<(PathBuf, String)>,
}

impl Places {
    /// Reads the places in the schema of the checkout at `root`, which was compiled to `set`.
    pub(crate) fn read(root: &Path, set: &[u8]) -> anyhow::Result<Self> {
        let pool = DescriptorPool::decode(set).context("decoding the schema's descriptors")?;
        let mut elements = BTreeMap::new();
        for file in pool.files() {
            if file.package.as_deref() != Some(PACKAGE) {
                continue;
            }
            let name = file.name.clone().unwrap_or_default();
            let locations = file.source_code_info.as_option().map(|info| &info.location);
            for location in locations.into_iter().flatten() {
                let (Some(key), Some(line)) = (key(file, &location.path), location.span.first())
                else {
                    continue;
                };
                let line = usize::try_from(*line).unwrap_or_default();
                elements.insert(key, (name.clone(), line.saturating_add(1)));
            }
        }
        let dir = root.join(SCHEMA);
        let mut texts = Vec::new();
        let entries =
            std::fs::read_dir(&dir).with_context(|| format!("listing {}", dir.display()))?;
        for entry in entries {
            let entry = entry.with_context(|| format!("listing {}", dir.display()))?;
            let text = crate::read_file(&entry.path())?;
            texts.push((Path::new(SCHEMA).join(entry.file_name()), text));
        }
        texts.sort();
        Ok(Self { elements, texts })
    }

    /// The file, below the checkout, and the line of the element that a digest's line is about.
    pub(crate) fn of(&self, line: &str) -> Option<(PathBuf, usize)> {
        let mut words = line.split_whitespace();
        let mut kind = words.next()?;
        if kind == "retire" {
            kind = words.next()?;
        }
        let name = words.next()?;
        // Of these two the number and the name are in an annotation.
        let wanted = match kind {
            "op" => format!("id: {name}"),
            "feature" => format!("name: \"{name}\""),
            _ => {
                let (file, line) = self.elements.get(&format!("{kind} {name}"))?;
                return Some((Path::new("proto").join(file), *line));
            }
        };
        self.texts.iter().find_map(|(file, text)| {
            let at = text.lines().position(|line| has_word(line, &wanted))?;
            Some((file.clone(), at.saturating_add(1)))
        })
    }
}

/// Whether `line` has `wanted` outside a comment, and no digit right behind it.
fn has_word(line: &str, wanted: &str) -> bool {
    let code = line.split_once("//").map_or(line, |(code, _)| code);
    code.split_once(wanted)
        .is_some_and(|(_, rest)| !rest.starts_with(|c: char| c.is_ascii_digit()))
}

/// The name of what stands at `path`, whose steps are field numbers of `descriptor.proto` and
/// indices.
fn key(file: &FileDescriptorProto, path: &[i32]) -> Option<String> {
    let at = |i: &i32| usize::try_from(*i).ok();
    match path {
        [4, message, rest @ ..] => in_message(file.message_type.get(at(message)?)?, "", rest),
        [5, e, 2, value] => value_key(file.enum_type.get(at(e)?)?, "", at(value)?),
        _ => None,
    }
}

fn in_message(message: &DescriptorProto, outer: &str, path: &[i32]) -> Option<String> {
    let at = |i: &i32| usize::try_from(*i).ok();
    let name = format!("{outer}{}", message.name.as_deref()?);
    match path {
        [] => Some(format!("message {name}")),
        [2, field] => {
            let number = message.field.get(at(field)?)?.number?;
            Some(format!("field {name}.{number}"))
        }
        [3, nested, rest @ ..] => {
            let nested = message.nested_type.get(at(nested)?)?;
            in_message(nested, &format!("{name}."), rest)
        }
        [4, e, 2, value] => {
            let e = message.enum_type.get(at(e)?)?;
            value_key(e, &format!("{name}."), at(value)?)
        }
        _ => None,
    }
}

fn value_key(e: &EnumDescriptorProto, outer: &str, value: usize) -> Option<String> {
    let (name, number) = (e.name.as_deref()?, e.value.get(value)?.number?);
    Some(format!("value {outer}{name}.{number}"))
}
