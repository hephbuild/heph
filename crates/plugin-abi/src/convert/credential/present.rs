//! The calls of a presenter: what heph asks it and what it answers.
//!
//! What a presenter does not read is left out of its request, and only its
//! declaration says what it reads. So the sender of such a request passes the
//! declaration. The receiver gets heph's empty value for what was left out, and
//! knows why, because the declaration is its own.

use super::super::addr::{addr_from_pb, addr_to_pb};
use super::super::runner::{loopback_from_pb, loopback_to_pb};
use super::super::value::{
    Templates, json_of_value, text_value, value_from_pb, value_of_json, value_to_pb,
};
use super::super::{each, from_msg, missing, required};
use super::{
    accepted_field_from_pb, accepted_field_to_pb, claim_from_pb, claim_to_pb, config_from_pb,
    config_to_pb, material_from_pb, material_to_pb, path_to_pb, paths_from_pb, paths_to_pb,
};
use crate::protocol::pb;
use crate::secret::Shown;
use anyhow::{Context as _, bail};
use buffa::{MessageField, ProtoBox};
use hcore::htvalue::Value;
use hcore::references::{Part, ReferenceKind, Template};
use hcore::template::{Substituted, SubstitutedPart};
use hmodel::htaddr::{Addr, parse_addr};
use hplugin::credential::{
    AcceptedField, Admission, CheckRequest, Claim, ConfigSection, HelperCall, ListenerHandle,
    Material, MergePart, MergeRequest, Merged, PresentRequest, PresenterDecl, Rendered,
    RespondRequest, ServeRequest, ServeResponse, credential_shim,
};
use std::collections::BTreeMap;
use std::path::PathBuf;

/// A presenter's config may hold split references.
const SPLIT: Templates = Templates::Allowed;

/// A credential's address, which is a text in heph's types.
fn credential_to_pb(credential: &str, field: &'static str) -> anyhow::Result<pb::Addr> {
    parse_addr(credential)
        .and_then(|addr| addr_to_pb(&addr))
        .context(field)
}

fn credential_from_pb(
    credential: MessageField<pb::Addr, impl ProtoBox<pb::Addr>>,
    field: &'static str,
) -> anyhow::Result<String> {
    Ok(from_msg(credential, field, addr_from_pb)?.format())
}

// ---- accepts ----

pub fn accepts_request_to_pb(config: &serde_json::Value) -> anyhow::Result<pb::AcceptsRequest> {
    Ok(pb::AcceptsRequest {
        config: config_to_pb(config, "AcceptsRequest.config", SPLIT)?.into(),
        __buffa_unknown_fields: Default::default(),
    })
}

pub fn accepts_request_from_pb(r: pb::AcceptsRequest) -> anyhow::Result<serde_json::Value> {
    let pb::AcceptsRequest {
        config,
        __buffa_unknown_fields: _,
    } = r;
    config_from_pb(config, "AcceptsRequest.config", SPLIT)
}

pub fn accepts_reply_to_pb(fields: Vec<AcceptedField>) -> anyhow::Result<pb::AcceptsReply> {
    Ok(pb::AcceptsReply {
        fields: each(fields, "AcceptsReply.fields", accepted_field_to_pb)?,
        __buffa_unknown_fields: Default::default(),
    })
}

pub fn accepts_reply_from_pb(r: pb::AcceptsReply) -> anyhow::Result<Vec<AcceptedField>> {
    let pb::AcceptsReply {
        fields,
        __buffa_unknown_fields: _,
    } = r;
    each(fields, "AcceptsReply.fields", accepted_field_from_pb)
}

// ---- check ----

pub fn check_request_to_pb(r: &CheckRequest) -> anyhow::Result<pb::CheckRequest> {
    take_apart!(let CheckRequest {
        credential,
        config,
        env,
        files,
    } = r);
    let texts = |texts: &BTreeMap<String, String>| {
        texts
            .iter()
            .map(|(name, text)| Ok((name.clone(), value_to_pb(&text_value(text, SPLIT), SPLIT)?)))
            .collect::<anyhow::Result<_>>()
    };
    Ok(pb::CheckRequest {
        credential: credential_to_pb(credential, "CheckRequest.credential")?.into(),
        config: config_to_pb(config, "CheckRequest.config", SPLIT)?.into(),
        env: texts(env)?,
        files: texts(files)?,
        __buffa_unknown_fields: Default::default(),
    })
}

pub fn check_request_from_pb(r: pb::CheckRequest) -> anyhow::Result<CheckRequest> {
    let pb::CheckRequest {
        credential,
        config,
        env,
        files,
        __buffa_unknown_fields: _,
    } = r;
    Ok(made!(CheckRequest::new(
        credential: credential_from_pb(credential, "CheckRequest.credential")?,
        config: config_from_pb(config, "CheckRequest.config", SPLIT)?,
    ) {
        env: texts_from_pb(env, "CheckRequest.env")?,
        files: texts_from_pb(files, "CheckRequest.files")?,
    }))
}

/// Values that are a text or a template each, as the text.
fn texts_from_pb(
    values: BTreeMap<String, pb::Value>,
    field: &'static str,
) -> anyhow::Result<BTreeMap<String, String>> {
    let text = |v| match value_from_pb(v, SPLIT)? {
        Value::String(s) => Ok(s),
        Value::Template(t) => Ok(t.text().to_owned()),
        _ => bail!("it is neither a text nor a template"),
    };
    values
        .into_iter()
        .map(|(name, v)| {
            let v = text(v).with_context(|| format!("{field}[{name:?}]"))?;
            Ok((name, v))
        })
        .collect()
}

pub fn check_reply_to_pb(claims: Vec<Claim>) -> pb::CheckReply {
    pb::CheckReply {
        claims: claims.into_iter().map(claim_to_pb).collect(),
        __buffa_unknown_fields: Default::default(),
    }
}

pub fn check_reply_from_pb(r: pb::CheckReply) -> anyhow::Result<Vec<Claim>> {
    let pb::CheckReply {
        claims,
        __buffa_unknown_fields: _,
    } = r;
    each(claims, "CheckReply.claims", claim_from_pb)
}

// ---- present ----

/// What a presentation is made from. heph's own type for it is
/// [`PresentRequest`], which differs in two ways:
///
/// - It has the values of the references by the address of each. A plugin can't
///   look them up, because only heph reads what a reference names.
/// - It leaves it to the presenter to make the names of the credential's own
///   executables.
///
/// It has no `Debug`: the templates' values may be secrets.
pub struct Present {
    pub credential: Addr,
    pub material: Material,
    /// The templates in it are split.
    pub config: Value,
    /// One for each distinct text among the templates of `config`.
    pub templates: Vec<ResolvedTemplate>,
    pub dir: PathBuf,
    pub files: BTreeMap<String, PathBuf>,
    pub helper: Option<HelperCall>,
    pub listener: Option<ListenerHandle>,
    /// By the name in [`PresenterDecl::credential_shims`], the executable's.
    pub credential_shims: BTreeMap<String, String>,
}

/// What the references of one template stand for, in a presenter's config or in
/// a run's target, where heph has it as a [`Substituted`]. Its `Debug` shows how
/// long a value is and never the value.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct ResolvedTemplate {
    pub text: String,
    pub parts: Vec<ResolvedPart>,
}

#[derive(Clone, PartialEq, Eq)]
pub enum ResolvedPart {
    Text(String),
    /// A reference as it was written, and what it stands for.
    Reference {
        text: String,
        value: String,
    },
}

impl std::fmt::Debug for ResolvedPart {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        match self {
            Self::Text(text) => f.debug_tuple("Text").field(text).finish(),
            Self::Reference { text, value } => f
                .debug_struct("Reference")
                .field("text", text)
                .field("value", &Shown(value))
                .finish(),
        }
    }
}

impl ResolvedPart {
    /// The part as the author wrote it.
    fn text(&self) -> &str {
        match self {
            // `..` is the value, which the author did not write and may be a secret.
            Self::Text(text) | Self::Reference { text, .. } => text,
        }
    }
}

impl ResolvedTemplate {
    /// `text`, a run's option with references, as heph resolved it to `value`.
    ///
    /// Refused if `value` isn't made of `text`'s own parts. That is so for a
    /// value of which heph knows only the whole. A plugin would take such a
    /// value for a part of the option that the author wrote.
    pub fn of(text: &str, value: &Substituted) -> anyhow::Result<Self> {
        let parts: Vec<ResolvedPart> = value
            .parts()
            .map(|part| match part {
                SubstitutedPart::Text(text) => ResolvedPart::Text(text.to_owned()),
                SubstitutedPart::Reference { written, value } => ResolvedPart::Reference {
                    text: written.to_owned(),
                    value: value.to_owned(),
                },
            })
            .collect();
        let written: String = parts.iter().map(ResolvedPart::text).collect();
        if written != text {
            bail!("heph doesn't know which parts of {text:?} are values: a bug in heph");
        }
        Ok(Self {
            text: text.to_owned(),
            parts,
        })
    }

    /// The text with every value in it.
    pub fn value(&self) -> String {
        let parts = self.parts.iter().map(|p| match p {
            ResolvedPart::Text(text) => text.as_str(),
            ResolvedPart::Reference { text: _, value } => value.as_str(),
        });
        parts.collect()
    }
}

/// The templates in `v`, by their texts.
fn templates_of<'v>(v: &'v Value, into: &mut BTreeMap<&'v str, &'v Template>) {
    match v {
        Value::Template(t) => {
            into.insert(t.text(), t);
        }
        Value::List(items) => items.iter().for_each(|v| templates_of(v, into)),
        Value::Map(entries) => entries.values().for_each(|v| templates_of(v, into)),
        Value::String(_)
        | Value::Bool(_)
        | Value::Float(_)
        | Value::Int(_)
        | Value::Uint(_)
        | Value::Null() => {}
        #[cfg(not(feature = "in-tree"))]
        _ => {}
    }
}

impl Present {
    /// `req` for the presenter that declared `decl`.
    pub fn of(req: PresentRequest, decl: &PresenterDecl) -> anyhow::Result<Self> {
        take_apart!(let PresentRequest {
            credential,
            package,
            material,
            config,
            deferred,
            dir,
            files,
            helper,
            listener,
            credential_shims: _,
        } = req);
        let addr = parse_addr(&credential).context("PresentRequest.credential")?;
        if addr.package.as_str() != package {
            bail!("the package of {credential} is said to be {package:?}");
        }
        let config = value_of_json(&config, SPLIT).context("PresentRequest.config")?;
        let mut templates = BTreeMap::new();
        templates_of(&config, &mut templates);
        let templates = templates
            .into_values()
            .map(|t| resolve(t, &deferred))
            .collect::<anyhow::Result<_>>()?;
        let shims = decl.credential_shims.iter();
        Ok(Self {
            material,
            config,
            templates,
            dir,
            files,
            helper,
            listener,
            credential_shims: shims
                .map(|name| (name.clone(), credential_shim(name, &credential)))
                .collect(),
            credential: addr,
        })
    }

    /// The same as a presenter's author reads it: the values by the full
    /// address of each producer, and only those that the config refers to.
    pub fn into_request(self) -> anyhow::Result<PresentRequest> {
        let Self {
            credential,
            material,
            config,
            templates,
            dir,
            files,
            helper,
            listener,
            credential_shims,
        } = self;
        let parts = templates.into_iter().flat_map(|t| t.parts);
        let values: BTreeMap<String, String> = parts
            .filter_map(|p| match p {
                ResolvedPart::Reference { text, value } => Some((text, value)),
                ResolvedPart::Text(_) => None,
            })
            .collect();
        let mut used = BTreeMap::new();
        templates_of(&config, &mut used);
        let mut deferred = BTreeMap::new();
        for r in used.values().flat_map(|t| t.references()) {
            let producer = parse_addr(r.arg()).with_context(|| r.text().to_owned())?;
            if let Some(value) = values.get(r.text()) {
                deferred.insert(producer.format(), value.clone());
            }
        }
        Ok(made!(PresentRequest::new(
            credential: credential.format(),
            package: credential.package.to_string(),
            material,
            config: json_of_value(config).context("PresentRequest.config")?,
            dir,
        ) {
            deferred,
            files,
            helper,
            listener,
            credential_shims,
        }))
    }
}

/// `t` with the values that heph has by the full address of each producer. Every
/// reference has a full address, because heph splits no relative one.
fn resolve(t: &Template, deferred: &BTreeMap<String, String>) -> anyhow::Result<ResolvedTemplate> {
    let parts = t.parts().iter().map(|p| {
        let r = match p {
            Part::Text(text) => return Ok(ResolvedPart::Text(text.clone())),
            Part::Reference(r) => r,
        };
        if r.kind() != ReferenceKind::Read {
            bail!("a presentation can't have `{}`", r.text());
        }
        let producer = parse_addr(r.arg())
            .with_context(|| r.text().to_owned())?
            .format();
        match deferred.get(&producer) {
            Some(value) => Ok(ResolvedPart::Reference {
                text: r.text().to_owned(),
                value: value.clone(),
            }),
            None => bail!("`{}` has no value", r.text()),
        }
    });
    Ok(ResolvedTemplate {
        text: t.text().to_owned(),
        parts: parts.collect::<anyhow::Result<_>>()?,
    })
}

pub fn present_request_to_pb(p: Present) -> anyhow::Result<pb::PresentRequest> {
    let Present {
        credential,
        material,
        config,
        templates,
        dir,
        files,
        helper,
        listener,
        credential_shims,
    } = p;
    let listener = listener.map(listener_handle_to_pb).transpose();
    Ok(pb::PresentRequest {
        credential: addr_to_pb(&credential)
            .context("PresentRequest.credential")?
            .into(),
        material: material_to_pb(material)
            .context("PresentRequest.material")?
            .into(),
        config: value_to_pb(&config, SPLIT)
            .context("PresentRequest.config")?
            .into(),
        templates: templates.into_iter().map(resolved_template_to_pb).collect(),
        dir: Some(path_to_pb(&dir, "PresentRequest.dir")?),
        files: paths_to_pb(&files, "PresentRequest.files")?,
        helper: helper.map(helper_call_to_pb).transpose()?.into(),
        listener: listener.context("PresentRequest.listener")?.into(),
        credential_shims,
        __buffa_unknown_fields: Default::default(),
    })
}

pub fn present_request_from_pb(p: pb::PresentRequest) -> anyhow::Result<Present> {
    let pb::PresentRequest {
        credential,
        material,
        config,
        templates,
        dir,
        files,
        helper,
        listener,
        credential_shims,
        __buffa_unknown_fields: _,
    } = p;
    let config = from_msg(config, "PresentRequest.config", |v| value_from_pb(v, SPLIT))?;
    let templates: Vec<_> = each(
        templates,
        "PresentRequest.templates",
        resolved_template_from_pb,
    )?;
    check_resolved(&config, &templates).context("PresentRequest.templates")?;
    let listener = listener.into_option().map(listener_handle_from_pb);
    Ok(Present {
        credential: from_msg(credential, "PresentRequest.credential", addr_from_pb)?,
        material: from_msg(material, "PresentRequest.material", |m| {
            Ok(material_from_pb(m))
        })?,
        config,
        templates,
        dir: required(dir, "PresentRequest.dir")?.into(),
        files: paths_from_pb(files),
        helper: helper.into_option().map(helper_call_from_pb).transpose()?,
        listener: listener.transpose().context("PresentRequest.listener")?,
        credential_shims,
    })
}

/// Every template of `config` is resolved once and nothing else is, and the
/// parts are the template's own. Texts next to each other may have been cut
/// anywhere, as in [`Template::received`]. No value is in an error.
fn check_resolved(config: &Value, resolved: &[ResolvedTemplate]) -> anyhow::Result<()> {
    let mut templates = BTreeMap::new();
    templates_of(config, &mut templates);
    for r in resolved {
        let Some(t) = templates.remove(r.text.as_str()) else {
            bail!("{:?} is there twice, or is in no config", r.text);
        };
        let written: String = r.parts.iter().map(ResolvedPart::text).collect();
        let references = r.parts.iter().filter_map(|p| match p {
            ResolvedPart::Reference { text, value: _ } => Some(text.as_str()),
            ResolvedPart::Text(_) => None,
        });
        if written != r.text || !references.eq(t.references().map(|r| r.text())) {
            bail!("the parts of {:?} are not those of the template", r.text);
        }
    }
    if let Some(text) = templates.into_keys().next() {
        bail!("{text:?} is missing");
    }
    Ok(())
}

pub(in crate::convert) fn resolved_template_to_pb(t: ResolvedTemplate) -> pb::ResolvedTemplate {
    use pb::resolved_part::Part;
    let ResolvedTemplate { text, parts } = t;
    let part = |p| match p {
        ResolvedPart::Text(text) => Part::Text(text),
        ResolvedPart::Reference { text, value } => Part::from(pb::ResolvedReference {
            text: Some(text),
            value: Some(value),
            __buffa_unknown_fields: Default::default(),
        }),
    };
    pb::ResolvedTemplate {
        text: Some(text),
        parts: parts
            .into_iter()
            .map(|p| pb::ResolvedPart {
                part: Some(part(p)),
                __buffa_unknown_fields: Default::default(),
            })
            .collect(),
        __buffa_unknown_fields: Default::default(),
    }
}

/// The parts are taken as they came. Only a caller that also has the template can
/// check that they are its parts.
pub(in crate::convert) fn resolved_template_from_pb(
    t: pb::ResolvedTemplate,
) -> anyhow::Result<ResolvedTemplate> {
    use pb::resolved_part::Part;
    let pb::ResolvedTemplate {
        text,
        parts,
        __buffa_unknown_fields: _,
    } = t;
    Ok(ResolvedTemplate {
        text: required(text, "ResolvedTemplate.text")?,
        parts: each(parts, "ResolvedTemplate.parts", |p| {
            let pb::ResolvedPart {
                part,
                __buffa_unknown_fields: _,
            } = p;
            Ok(match required(part, "ResolvedPart.part")? {
                Part::Text(text) => ResolvedPart::Text(text),
                Part::Reference(r) => {
                    let pb::ResolvedReference {
                        text,
                        value,
                        __buffa_unknown_fields: _,
                    } = *r;
                    ResolvedPart::Reference {
                        text: required(text, "ResolvedReference.text")?,
                        value: required(value, "ResolvedReference.value")?,
                    }
                }
            })
        })?,
    })
}

fn helper_call_to_pb(h: HelperCall) -> anyhow::Result<pb::HelperCall> {
    take_apart!(let HelperCall { command, args } = h);
    Ok(pb::HelperCall {
        command: Some(path_to_pb(&command, "HelperCall.command")?),
        args,
        __buffa_unknown_fields: Default::default(),
    })
}

fn helper_call_from_pb(h: pb::HelperCall) -> anyhow::Result<HelperCall> {
    let pb::HelperCall {
        command,
        args,
        __buffa_unknown_fields: _,
    } = h;
    Ok(made!(HelperCall::new(
        command: required(command, "HelperCall.command")?,
        args,
    )))
}

/// heph's type has the address as `127.0.0.1:<port>`.
fn listener_handle_to_pb(l: ListenerHandle) -> anyhow::Result<pb::ListenerHandle> {
    take_apart!(let ListenerHandle { address, secret } = l);
    let address = address
        .parse()
        .map_err(anyhow::Error::from)
        .and_then(loopback_to_pb)
        .with_context(|| format!("it listens at {address:?}"))?;
    Ok(pb::ListenerHandle {
        address: address.into(),
        secret: Some(secret),
        __buffa_unknown_fields: Default::default(),
    })
}

fn listener_handle_from_pb(l: pb::ListenerHandle) -> anyhow::Result<ListenerHandle> {
    let pb::ListenerHandle {
        address,
        secret,
        __buffa_unknown_fields: _,
    } = l;
    let address = from_msg(address, "ListenerHandle.address", loopback_from_pb)?;
    Ok(made!(ListenerHandle::new(
        address: address.to_string(),
        secret: required(secret, "ListenerHandle.secret")?,
    )))
}

/// `credential_shims` is [`Present::credential_shims`] of the call this
/// answers. heph's type has the names of the executables. The message has the
/// names that the presenter declared.
pub fn present_reply_to_pb(
    r: Rendered,
    credential_shims: &BTreeMap<String, String>,
) -> anyhow::Result<pb::PresentReply> {
    take_apart!(let Rendered {
        env,
        files,
        shims,
        sections,
        netrc_file,
    } = r);
    let declared = |shim: String| {
        if let Some(made) = credential_shims.get(&shim) {
            bail!("{shim:?} is declared once per credential, and this credential's is {made:?}");
        }
        let mut names = credential_shims.iter();
        let name = names.find(|(_, made)| **made == shim);
        Ok(name.map_or(shim, |(name, _)| name.clone()))
    };
    Ok(pb::PresentReply {
        env,
        files,
        shims: each(shims, "PresentReply.shims", declared)?,
        sections: sections.into_iter().map(config_section_to_pb).collect(),
        netrc_file,
        __buffa_unknown_fields: Default::default(),
    })
}

pub fn present_reply_from_pb(
    r: pb::PresentReply,
    credential_shims: &BTreeMap<String, String>,
) -> anyhow::Result<Rendered> {
    let pb::PresentReply {
        env,
        files,
        shims,
        sections,
        netrc_file,
        __buffa_unknown_fields: _,
    } = r;
    let made = |name: String| {
        if let Some((declared, _)) = credential_shims.iter().find(|(_, made)| **made == name) {
            bail!("{name:?} is what heph made of the name {declared:?}, which goes here");
        }
        Ok(credential_shims.get(&name).cloned().unwrap_or(name))
    };
    Ok(made!(Rendered::default() {
        env,
        files,
        shims: each(shims, "PresentReply.shims", made)?,
        sections: each(sections, "PresentReply.sections", config_section_from_pb)?,
        netrc_file,
    }))
}

fn config_section_to_pb(s: ConfigSection) -> pb::ConfigSection {
    take_apart!(let ConfigSection { claims, entries } = s);
    let entry = |(key, value)| pb::ConfigEntry {
        key: Some(key),
        value: Some(value),
        __buffa_unknown_fields: Default::default(),
    };
    pb::ConfigSection {
        claims,
        entries: entries.into_iter().map(entry).collect(),
        __buffa_unknown_fields: Default::default(),
    }
}

fn config_section_from_pb(s: pb::ConfigSection) -> anyhow::Result<ConfigSection> {
    let pb::ConfigSection {
        claims,
        entries,
        __buffa_unknown_fields: _,
    } = s;
    Ok(made!(ConfigSection::new(
        claims,
        entries: each(entries, "ConfigSection.entries", |e| {
            let pb::ConfigEntry {
                key,
                value,
                __buffa_unknown_fields: _,
            } = e;
            let key = required(key, "ConfigEntry.key")?;
            let value = required(value, "ConfigEntry.value").with_context(|| key.clone())?;
            Ok((key, value))
        })?,
    )))
}

// ---- merge ----

const NO_PARTS: &str = "MergeRequest.parts is empty, and there is nothing to merge";

pub fn merge_request_to_pb(r: MergeRequest) -> anyhow::Result<pb::MergeRequest> {
    take_apart!(let MergeRequest { dir, parts } = r);
    if parts.is_empty() {
        bail!(NO_PARTS);
    }
    Ok(pb::MergeRequest {
        dir: Some(path_to_pb(&dir, "MergeRequest.dir")?),
        parts: each(parts, "MergeRequest.parts", |p| {
            take_apart!(let MergePart {
                credential,
                sections,
            } = p);
            Ok(pb::merge_request::Part {
                credential: credential_to_pb(&credential, "MergeRequest.Part.credential")?.into(),
                sections: sections.into_iter().map(config_section_to_pb).collect(),
                __buffa_unknown_fields: Default::default(),
            })
        })?,
        __buffa_unknown_fields: Default::default(),
    })
}

pub fn merge_request_from_pb(r: pb::MergeRequest) -> anyhow::Result<MergeRequest> {
    let pb::MergeRequest {
        dir,
        parts,
        __buffa_unknown_fields: _,
    } = r;
    if parts.is_empty() {
        bail!(NO_PARTS);
    }
    Ok(made!(MergeRequest::new(
        dir: required(dir, "MergeRequest.dir")?,
        parts: each(parts, "MergeRequest.parts", |p| {
            let pb::merge_request::Part {
                credential,
                sections,
                __buffa_unknown_fields: _,
            } = p;
            Ok(made!(MergePart::new(
                credential: credential_from_pb(credential, "MergeRequest.Part.credential")?,
                sections: each(
                    sections,
                    "MergeRequest.Part.sections",
                    config_section_from_pb,
                )?,
            )))
        })?,
    )))
}

pub fn merge_reply_to_pb(m: Merged) -> pb::MergeReply {
    take_apart!(let Merged { files, env } = m);
    pb::MergeReply {
        files,
        env,
        __buffa_unknown_fields: Default::default(),
    }
}

pub fn merge_reply_from_pb(m: pb::MergeReply) -> Merged {
    let pb::MergeReply {
        files,
        env,
        __buffa_unknown_fields: _,
    } = m;
    made!(Merged::default() { files, env })
}

// ---- respond ----

/// `v`, or `None` if the presenter does not read it. heph does not read it then
/// either, so it must be empty.
fn if_read<T>(v: T, reads: bool, is_empty: bool, what: &str) -> anyhow::Result<Option<T>> {
    match reads {
        true => Ok(Some(v)),
        false if is_empty => Ok(None),
        false => bail!("there is {what}, which the presenter does not read"),
    }
}

/// `decl` is the presenter's declaration.
pub fn respond_request_to_pb(
    r: RespondRequest,
    decl: &PresenterDecl,
) -> anyhow::Result<pb::RespondRequest> {
    take_apart!(let RespondRequest {
        operation,
        stdin,
        material,
        config,
    } = r);
    let config = config.with_context(|| missing("RespondRequest.config"))?;
    let none = stdin.is_empty();
    Ok(pb::RespondRequest {
        operation,
        input: if_read(stdin, decl.reads_request, none, "a request on stdin")?,
        material: material_to_pb(material)
            .context("RespondRequest.material")?
            .into(),
        config: config_to_pb(&config, "RespondRequest.config", SPLIT)?.into(),
        __buffa_unknown_fields: Default::default(),
    })
}

pub fn respond_request_from_pb(r: pb::RespondRequest) -> anyhow::Result<RespondRequest> {
    let pb::RespondRequest {
        operation,
        input,
        material,
        config,
        __buffa_unknown_fields: _,
    } = r;
    Ok(made!(RespondRequest::new(
        stdin: input.unwrap_or_default(),
        material: from_msg(material, "RespondRequest.material", |m| {
            Ok(material_from_pb(m))
        })?,
    ) {
        operation,
        config: Some(config_from_pb(config, "RespondRequest.config", SPLIT)?),
    }))
}

pub fn respond_reply_to_pb(output: Vec<u8>) -> pb::RespondReply {
    pb::RespondReply {
        output: Some(output),
        __buffa_unknown_fields: Default::default(),
    }
}

pub fn respond_reply_from_pb(r: pb::RespondReply) -> anyhow::Result<Vec<u8>> {
    let pb::RespondReply {
        output,
        __buffa_unknown_fields: _,
    } = r;
    required(output, "RespondReply.output")
}

// ---- admit and serve ----

/// What `admit` and `serve` get alike. heph has one type for both.
struct Asked {
    request: pb::HttpRequest,
    secret: String,
    config: pb::Value,
    material: Option<Material>,
    material_error: Option<String>,
}

fn asked(r: ServeRequest, decl: &PresenterDecl, config: &'static str) -> anyhow::Result<Asked> {
    take_apart!(let ServeRequest {
        method,
        path,
        query,
        headers,
        body,
        secret,
        material,
        material_error,
        config: settings,
    } = r);
    let reads = decl.listener.as_ref().is_some_and(|l| l.body);
    let none = body.is_empty();
    Ok(Asked {
        request: pb::HttpRequest {
            method: Some(method),
            path: Some(path),
            query,
            headers,
            body: if_read(body, reads, none, "a request body")?,
            __buffa_unknown_fields: Default::default(),
        },
        secret,
        config: config_to_pb(&settings, config, SPLIT)?,
        material,
        material_error,
    })
}

/// heph's request from what the two messages have alike, without material.
fn served(
    request: pb::HttpRequest,
    secret: String,
    config: serde_json::Value,
) -> anyhow::Result<ServeRequest> {
    let pb::HttpRequest {
        method,
        path,
        query,
        headers,
        body,
        __buffa_unknown_fields: _,
    } = request;
    Ok(made!(ServeRequest::new(
        method: required(method, "HttpRequest.method")?,
        path: required(path, "HttpRequest.path")?,
    ) {
        query,
        headers,
        body: body.unwrap_or_default(),
        secret,
        material: None,
        material_error: None,
        config,
    }))
}

/// `decl` is the presenter's declaration.
pub fn admit_request_to_pb(
    r: ServeRequest,
    decl: &PresenterDecl,
) -> anyhow::Result<pb::AdmitRequest> {
    let Asked {
        request,
        secret,
        config,
        material,
        material_error,
    } = asked(r, decl, "AdmitRequest.config")?;
    if material.is_some() || material_error.is_some() {
        bail!("a request that is not admitted yet has material, or an error about it");
    }
    Ok(pb::AdmitRequest {
        request: request.into(),
        secret: Some(secret),
        config: config.into(),
        __buffa_unknown_fields: Default::default(),
    })
}

pub fn admit_request_from_pb(r: pb::AdmitRequest) -> anyhow::Result<ServeRequest> {
    let pb::AdmitRequest {
        request,
        secret,
        config,
        __buffa_unknown_fields: _,
    } = r;
    let secret = required(secret, "AdmitRequest.secret")?;
    let config = config_from_pb(config, "AdmitRequest.config", SPLIT)?;
    from_msg(request, "AdmitRequest.request", |r| {
        served(r, secret, config)
    })
}

pub fn admit_reply_to_pb(a: Admission) -> pb::AdmitReply {
    use pb::admit_reply::{Admitted, Verdict};
    pb::AdmitReply {
        verdict: Some(match a {
            Admission::Admit => Verdict::from(Admitted {
                __buffa_unknown_fields: Default::default(),
            }),
            Admission::Refuse(answer) => Verdict::from(http_response_to_pb(answer)),
            #[cfg(not(feature = "in-tree"))]
            _ => return pb::AdmitReply::default(),
        }),
        __buffa_unknown_fields: Default::default(),
    }
}

pub fn admit_reply_from_pb(r: pb::AdmitReply) -> anyhow::Result<Admission> {
    use pb::admit_reply::{Admitted, Verdict};
    let pb::AdmitReply {
        verdict,
        __buffa_unknown_fields: _,
    } = r;
    Ok(match required(verdict, "AdmitReply.verdict")? {
        Verdict::Admitted(a) => {
            let Admitted {
                __buffa_unknown_fields: _,
            } = *a;
            Admission::Admit
        }
        Verdict::Refused(answer) => {
            Admission::Refuse(http_response_from_pb(*answer).context("AdmitReply.refused")?)
        }
    })
}

/// `decl` is the presenter's declaration.
pub fn serve_request_to_pb(
    r: ServeRequest,
    decl: &PresenterDecl,
) -> anyhow::Result<pb::ServeRequest> {
    use pb::serve_request::Outcome;
    let Asked {
        request,
        secret,
        config,
        material,
        material_error,
    } = asked(r, decl, "ServeRequest.config")?;
    let outcome = match (material, material_error) {
        (Some(m), None) => Outcome::from(material_to_pb(m).context("ServeRequest.material")?),
        (None, Some(why)) => Outcome::MaterialError(why),
        (None, None) => bail!("an admitted request has no material and no error about it"),
        (Some(_), Some(_)) => bail!("an admitted request has material and an error about it"),
    };
    Ok(pb::ServeRequest {
        request: request.into(),
        secret: Some(secret),
        config: config.into(),
        outcome: Some(outcome),
        __buffa_unknown_fields: Default::default(),
    })
}

pub fn serve_request_from_pb(r: pb::ServeRequest) -> anyhow::Result<ServeRequest> {
    use pb::serve_request::Outcome;
    let pb::ServeRequest {
        request,
        secret,
        config,
        outcome,
        __buffa_unknown_fields: _,
    } = r;
    let secret = required(secret, "ServeRequest.secret")?;
    let config = config_from_pb(config, "ServeRequest.config", SPLIT)?;
    let mut request = from_msg(request, "ServeRequest.request", |r| {
        served(r, secret, config)
    })?;
    match required(outcome, "ServeRequest.outcome")? {
        Outcome::Material(m) => request.material = Some(material_from_pb(*m)),
        Outcome::MaterialError(why) => request.material_error = Some(why),
    }
    Ok(request)
}

pub fn serve_reply_to_pb(r: ServeResponse) -> pb::ServeReply {
    pb::ServeReply {
        response: http_response_to_pb(r).into(),
        __buffa_unknown_fields: Default::default(),
    }
}

pub fn serve_reply_from_pb(r: pb::ServeReply) -> anyhow::Result<ServeResponse> {
    let pb::ServeReply {
        response,
        __buffa_unknown_fields: _,
    } = r;
    from_msg(response, "ServeReply.response", http_response_from_pb)
}

fn http_response_to_pb(r: ServeResponse) -> pb::HttpResponse {
    take_apart!(let ServeResponse {
        status,
        headers,
        body,
    } = r);
    let header = |(name, value)| pb::http_response::Header {
        name: Some(name),
        value: Some(value),
        __buffa_unknown_fields: Default::default(),
    };
    pb::HttpResponse {
        status: Some(status.into()),
        headers: headers.into_iter().map(header).collect(),
        body: (!body.is_empty()).then_some(body),
        __buffa_unknown_fields: Default::default(),
    }
}

fn http_response_from_pb(r: pb::HttpResponse) -> anyhow::Result<ServeResponse> {
    let pb::HttpResponse {
        status,
        headers,
        body,
        __buffa_unknown_fields: _,
    } = r;
    let status = required(status, "HttpResponse.status")?;
    Ok(made!(ServeResponse::new(
        status: u16::try_from(status)
            .ok()
            .with_context(|| format!("HttpResponse.status is {status}, which is no status"))?,
    ) {
        headers: each(headers, "HttpResponse.headers", |h| {
            let pb::http_response::Header {
                name,
                value,
                __buffa_unknown_fields: _,
            } = h;
            let name = required(name, "HttpResponse.Header.name")?;
            let value =
                required(value, "HttpResponse.Header.value").with_context(|| name.clone())?;
            Ok((name, value))
        })?,
        body: body.unwrap_or_default(),
    }))
}

#[cfg(test)]
mod tests;
