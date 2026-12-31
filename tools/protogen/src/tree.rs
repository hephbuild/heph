//! The two trees of message types, made by buffa's own generator from the schema's descriptors.
//!
//! [`Tree::Wire`] has every element ever merged. Its enums are bare `i32`s with constants beside
//! them: a `match` on one needs a wildcard arm, so a converter goes on compiling when the enum
//! grows. [`Tree::Pb`] has what is live at the newest number, its enums as
//! `EnumValue<E>`, and a borrowed view beside each message marked `(heph.view)`.
//!
//! Both keep unknown fields, so that a receiver can refuse them, and hold maps as `BTreeMap`s, so
//! that equal messages are equal bytes.

#![allow(
    clippy::let_underscore_must_use,
    reason = "writing into a `String` cannot fail"
)]

use crate::codec::wire_value;
use crate::model::{Label, Life, Protocol};
use anyhow::{Context, bail};
use buffa::Message as _;
use buffa_codegen::idents::make_field_ident;
use buffa_codegen::{CodeGenConfig, GeneratedFileKind, MapRepr};
use buffa_descriptor::generated::descriptor::field_descriptor_proto::Type;
use buffa_descriptor::generated::descriptor::{
    DescriptorProto, EnumDescriptorProto, FieldOptions, FileDescriptorProto, FileDescriptorSet,
    MessageOptions,
};
use std::collections::BTreeMap;
use std::fmt::Write as _;

/// Which of the two.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum Tree {
    Wire,
    Pb,
}

/// One tree's Rust files, by name. `set` is what the protocol was read from.
pub fn generate(
    set: &[u8],
    package: &str,
    protocol: &Protocol,
    tree: Tree,
) -> anyhow::Result<Vec<(&'static str, String)>> {
    let set = FileDescriptorSet::decode_from_slice(set).context("decoding the descriptors")?;
    let mut files: Vec<FileDescriptorProto> = set
        .file
        .into_iter()
        .filter(|file| file.package.as_deref() == Some(package))
        .collect();
    let names: Vec<String> = files.iter().filter_map(|file| file.name.clone()).collect();
    for file in &mut files {
        // This crate handles the annotations and the ops, not buffa.
        file.options = Default::default();
        file.service.clear();
        file.dependency.retain(|name| names.contains(name));
        let mut prune = Prune {
            protocol,
            tree,
            kept: Kept::default(),
        };
        for (at, message) in (0..).zip(&mut file.message_type) {
            prune.message("", vec![MESSAGES, at], message)?;
        }
        for (at, enumeration) in (0..).zip(&mut file.enum_type) {
            prune.enumeration("", vec![ENUMS, at], enumeration);
        }
        if tree == Tree::Wire {
            file.enum_type.clear();
        }
        prune.kept.renumber(file);
    }
    if tree == Tree::Wire {
        let mut wire = rust(&files, &names, false)?;
        wire.push_str("\n// The enums' values.\n");
        for e in protocol.enums.values() {
            for value in &e.values {
                let name = wire_value(&e.name, &value.name);
                wire.push_str(&format!("pub const {name}: i32 = {};\n", value.number));
            }
        }
        return Ok(vec![("wire.rs", wire)]);
    }

    let views = split_views(&mut files, protocol)?;
    let mut pb = rust(&files, &names, false)?;
    let mut out = Vec::new();
    if !views.is_empty() {
        // `super::*` for the enums, which are generated once, in `pb.rs`.
        let text = view_debug(&rust(&files, &views, true)?, protocol)?;
        out.push(("views.rs", format!("use super::*;\n\n{text}")));
        // Public for `codec.rs`, which names the arms of its oneofs.
        pb.push_str(
            "\n#[doc(hidden)]\n#[path = \"views.rs\"]\npub mod viewed;\npub use viewed::*;\n",
        );
    }
    out.push(("pb.rs", pb));
    Ok(out)
}

/// Moves the messages with a borrowed view into files of their own, and says how those are called.
/// buffa makes views for all messages of a run or for none, and views of everything are twice as
/// much code as the messages.
fn split_views(
    files: &mut Vec<FileDescriptorProto>,
    protocol: &Protocol,
) -> anyhow::Result<Vec<String>> {
    let is_view = |message: &DescriptorProto| {
        let name = message.name.as_deref().unwrap_or_default();
        protocol.messages.get(name).is_some_and(|m| m.view)
    };
    let nested = protocol
        .messages
        .values()
        .find(|m| m.view && m.name.contains('.'));
    if let Some(nested) = nested {
        bail!(
            "{}: is marked `view` and sits inside another message; declare it at the top",
            nested.name
        );
    }
    let mut views = Vec::new();
    for file in files.iter_mut() {
        if !file.message_type.iter().any(is_view) {
            continue;
        }
        let mut viewed = file.clone();
        viewed.name = Some(format!(
            "views/{}",
            file.name.as_deref().unwrap_or_default()
        ));
        viewed.enum_type.clear();
        for (file, wanted) in [(&mut *file, false), (&mut viewed, true)] {
            let mut kept = Kept::default();
            kept.retain(vec![MESSAGES], &mut file.message_type, |message| {
                is_view(message) == wanted
            });
            kept.renumber(file);
        }
        views.push(viewed);
    }
    let names = views.iter().filter_map(|file| file.name.clone()).collect();
    files.extend(views);
    Ok(names)
}

fn rust(files: &[FileDescriptorProto], names: &[String], views: bool) -> anyhow::Result<String> {
    let mut config = CodeGenConfig::default();
    config.file_per_package = true;
    config.generate_views = views;
    config.map_fields = vec![(".".to_owned(), MapRepr::BTreeMap)];
    let mut out = buffa_codegen::generate(files, names, &config)
        .context("generating the message types")?
        .into_iter()
        .filter(|file| file.kind == GeneratedFileKind::PackageMod);
    match (out.next(), out.next()) {
        (Some(file), None) => show_secrets(&file.content),
        _ => bail!("buffa did not generate exactly one file"),
    }
}

/// buffa's text for a field that `debug_redact` hides. It says neither how long the field is nor
/// whether it is there.
const HIDDEN: &str = "&::core::format_args!(\"[REDACTED]\")";

/// Puts `plugin_abi::secret::Shown` in the place of each [`HIDDEN`]. The text around it is buffa's,
/// in one of two forms; one that is neither fails the generation, and so does one left over.
fn show_secrets(text: &str) -> anyhow::Result<String> {
    let mut parts = text.split(HIDDEN);
    let mut out = parts.next().unwrap_or_default().to_owned();
    for part in parts {
        let field = out
            .trim_end()
            .strip_suffix("\",")
            .and_then(|before| before.rsplit_once('"'))
            .map(|(_, name)| make_field_ident(name).to_string());
        if let Some(field) = field {
            // `.field("token", HIDDEN)`
            let _ = write!(out, "&::plugin_abi::secret::Shown(&self.{field})");
        } else {
            // `Self::Token(_) => { f.debug_tuple("Token").field(HIDDEN).finish() }`
            let (before, after) = out
                .rsplit_once("(_) =>")
                .filter(|(_, after)| after.contains("debug_tuple(") && !after.contains("=>"))
                .context("buffa hides a field in a form that is not known here")?;
            out = format!("{before}(v) =>{after}&::plugin_abi::secret::Shown(v)");
        }
        out.push_str(part);
    }
    if out.contains("[REDACTED]") {
        bail!("buffa hides a field in a form that is not known here");
    }
    Ok(out)
}

/// Writes the `Debug` of each view that derives it. The derived one prints the bytes of unknown
/// fields, and a peer's newer secret can be among them; buffa's for owned messages leaves them out.
fn view_debug(text: &str, protocol: &Protocol) -> anyhow::Result<String> {
    let mut out = text.to_owned();
    let mut impls = String::new();
    for message in protocol.messages.values().filter(|m| m.view) {
        let name = &message.name;
        let head =
            |derives: &str| format!("#[derive({derives})]\n        pub struct {name}View<'a> {{");
        let derived = head("Clone, Debug, Default");
        if !out.contains(&derived) {
            // One that hides a field: buffa wrote its `Debug`, without unknown fields.
            if out.contains(&format!("::core::fmt::Debug for {name}View<'a>")) {
                continue;
            }
            bail!("{name}: buffa writes its view in a form that is not known here");
        }
        out = out.replace(&derived, &head("Clone, Default"));
        let plain = message.fields.iter().filter(|field| {
            field.life.live_at(protocol.top) && !matches!(field.label, Label::Oneof(_))
        });
        let mut shown = String::new();
        for field in plain.map(|f| f.name.as_str()).chain(message.oneofs()) {
            let ident = make_field_ident(field);
            let _ = write!(shown, "\n            .field({field:?}, &self.{ident})");
        }
        let _ = write!(
            impls,
            "\nimpl ::core::fmt::Debug for {name}View<'_> {{\n    \
             fn fmt(&self, f: &mut ::core::fmt::Formatter<'_>) -> ::core::fmt::Result {{\n        \
             f.debug_struct(\"{name}View\"){shown}\n            .finish()\n    }}\n}}\n"
        );
    }
    Ok(out + &impls)
}

// The field numbers of `descriptor.proto` that make up the path to an element.
const MESSAGES: i32 = 4;
const ENUMS: i32 = 5;
const FIELDS: i32 = 2;
const NESTED: i32 = 3;
const NESTED_ENUMS: i32 = 4;
const VALUES: i32 = 2;

/// Which elements of each list were kept. A comment names its element by position, so it has to
/// follow when one before it goes.
#[derive(Default)]
struct Kept(BTreeMap<Vec<i32>, Vec<i32>>);

impl Kept {
    /// `Vec::retain`, for the list at `path`.
    fn retain<T>(&mut self, path: Vec<i32>, list: &mut Vec<T>, keep: impl Fn(&T) -> bool) {
        let kept = (0..).zip(list.iter()).filter(|(_, item)| keep(item));
        self.0.insert(path, kept.map(|(at, _)| at).collect());
        list.retain(keep);
    }

    fn renumber(&self, file: &mut FileDescriptorProto) {
        file.source_code_info.modify(|info| {
            info.location
                .retain_mut(|location| match self.moved(&location.path) {
                    Some(path) => {
                        location.path = path;
                        true
                    }
                    None => false,
                });
        });
    }

    /// Where the element at `path` is now.
    fn moved(&self, path: &[i32]) -> Option<Vec<i32>> {
        let mut out = Vec::with_capacity(path.len());
        for (depth, at) in path.iter().enumerate() {
            let list = path.get(..depth).and_then(|list| self.0.get(list));
            out.push(match list {
                Some(kept) => i32::try_from(kept.iter().position(|old| old == at)?).ok()?,
                None => *at,
            });
        }
        Some(out)
    }
}

struct Prune<'a> {
    protocol: &'a Protocol,
    tree: Tree,
    kept: Kept,
}

impl Prune<'_> {
    fn message(
        &mut self,
        prefix: &str,
        path: Vec<i32>,
        message: &mut DescriptorProto,
    ) -> anyhow::Result<()> {
        let below = |list: i32, at: Option<i32>| {
            let mut path = path.clone();
            path.push(list);
            path.extend(at);
            path
        };
        let name = format!("{prefix}{}", message.name.as_deref().unwrap_or_default());
        if message.options.is_set() {
            // What a map's entry says about itself has to stay.
            let map_entry = message.options.map_entry;
            message.options = buffa::MessageField::some(MessageOptions {
                map_entry,
                ..Default::default()
            });
        }
        // Entries of maps are messages to a descriptor, and none to the model.
        if let Some(model) = self.protocol.messages.get(&name) {
            let (tree, top) = (self.tree, self.protocol.top);
            let fields = &mut message.field;
            self.kept.retain(below(FIELDS, None), fields, |field| {
                let field = field.name.as_deref().and_then(|name| model.field(name));
                has(tree, top, field.map(|field| &field.life))
            });
        }
        for field in &mut message.field {
            let model = self.protocol.messages.get(&name);
            let model = field.name.as_deref().and_then(|name| model?.field(name));
            field.options = if model.is_some_and(|model| model.secret) {
                buffa::MessageField::some(FieldOptions {
                    debug_redact: Some(true),
                    ..Default::default()
                })
            } else {
                Default::default()
            };
            if self.tree == Tree::Wire && field.r#type == Some(Type::TYPE_ENUM) {
                field.r#type = Some(Type::TYPE_INT32);
                field.type_name = None;
            }
        }
        let inner = format!("{name}.");
        for (at, nested) in (0..).zip(&mut message.nested_type) {
            self.message(&inner, below(NESTED, Some(at)), nested)?;
        }
        for (at, enumeration) in (0..).zip(&mut message.enum_type) {
            self.enumeration(&inner, below(NESTED_ENUMS, Some(at)), enumeration);
        }
        if self.tree == Tree::Wire {
            message.enum_type.clear();
        }
        // A oneof whose last arm is retired would be one without arms, which no descriptor has.
        for (at, oneof) in (0..).zip(&message.oneof_decl) {
            if !message.field.iter().any(|f| f.oneof_index == Some(at)) {
                bail!(
                    "{name}: no arm of {} is left at the newest number, which the generator has \
                     no form for",
                    oneof.name.as_deref().unwrap_or_default()
                );
            }
        }
        Ok(())
    }

    fn enumeration(
        &mut self,
        prefix: &str,
        mut path: Vec<i32>,
        enumeration: &mut EnumDescriptorProto,
    ) {
        let name = enumeration.name.as_deref().unwrap_or_default();
        let model = self.protocol.enums.get(&format!("{prefix}{name}"));
        enumeration.options = Default::default();
        path.push(VALUES);
        let (tree, top) = (self.tree, self.protocol.top);
        self.kept.retain(path, &mut enumeration.value, |value| {
            let number = value.number.unwrap_or_default();
            let value = model.and_then(|e| e.values.iter().find(|v| v.number == number));
            has(tree, top, value.map(|value| &value.life))
        });
        for value in &mut enumeration.value {
            value.options = Default::default();
        }
    }
}

/// Whether the tree has an element. The wire tree has them all.
fn has(tree: Tree, top: u32, life: Option<&Life>) -> bool {
    tree == Tree::Wire || life.is_some_and(|life| life.live_at(top))
}
