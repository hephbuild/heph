//! Credentials (`credential.proto`): what a presenter and a plugin declare
//! about them, and the material and the config that both services use. The
//! calls of a presenter are in [`present`], those of a source in [`source`].
//!
//! A secret is in heph's own types on both sides, whose `Debug` shows none,
//! or in a message, whose `Debug` shows none either. No error of this module
//! quotes one.

pub mod present;
pub mod source;

use super::value::{Templates, param_type_from_pb, param_type_to_pb, value_from_pb, value_to_pb};
use super::{each, from_msg, not_empty, once, required, unless_empty};
use crate::protocol::pb;
use anyhow::{Context as _, bail};
use buffa::{MessageField, ProtoBox};
use hcore::htvalue::Value;
use hcore::htvalue::signature::ParamType;
use hcore::references::Template;
use hplugin::credential::source::MaterialKindDecl;
use hplugin::credential::{
    AcceptedField, CiDetector, Claim, EnvClaim, EnvName, HelperField, HelperFieldType,
    IdTokenProvider, ListenerDecl, Material, PluginCredentialDecl, PresenterDecl,
};
use std::collections::BTreeMap;
use std::path::{Path, PathBuf};

// ---- What everything here uses ----

/// A path of this machine. It is never a secret, so the error shows it.
fn path_to_pb(p: &Path, field: &'static str) -> anyhow::Result<String> {
    match p.to_str() {
        Some(s) => Ok(s.to_owned()),
        None => bail!("{field} is {p:?}, which is no UTF-8"),
    }
}

fn paths_to_pb(
    paths: &BTreeMap<String, PathBuf>,
    field: &'static str,
) -> anyhow::Result<BTreeMap<String, String>> {
    paths
        .iter()
        .map(|(name, path)| {
            let path = path_to_pb(path, field).with_context(|| name.clone())?;
            Ok((name.clone(), path))
        })
        .collect()
}

fn paths_from_pb(paths: BTreeMap<String, String>) -> BTreeMap<String, PathBuf> {
    let paths = paths.into_iter();
    paths.map(|(name, path)| (name, path.into())).collect()
}

/// A config, which is JSON in heph's types, as the value it was made from.
///
/// Where templates have a place, a string that heph splits is one: heph made
/// the JSON's text from a template, and splitting it gives the same one back.
/// Elsewhere every string is a text.
pub fn config_value(config: &serde_json::Value, templates: Templates) -> anyhow::Result<Value> {
    use serde_json::Value as J;
    Ok(match config {
        J::Null => Value::Null(),
        J::Bool(b) => Value::Bool(*b),
        J::Number(n) => match (n.as_i64(), n.as_u64(), n.as_f64()) {
            (Some(i), _, _) => Value::Int(i),
            (None, Some(u), _) => Value::Uint(u),
            (None, None, Some(f)) => Value::Float(f),
            (None, None, None) => bail!("{n} is no number that a message can hold"),
        },
        J::String(s) => text_value(s, templates),
        J::Array(items) => Value::List(each(items, "the list", |v| config_value(v, templates))?),
        J::Object(entries) => Value::Map(
            entries
                .iter()
                .map(|(k, v)| {
                    let v = config_value(v, templates).with_context(|| k.clone())?;
                    Ok((k.clone(), v))
                })
                .collect::<anyhow::Result<_>>()?,
        ),
    })
}

fn text_value(s: &str, templates: Templates) -> Value {
    let template = match templates {
        Templates::Allowed => Template::of(s),
        Templates::Refused => None,
    };
    match template {
        Some(t) => Value::Template(Box::new(t)),
        None => Value::String(s.to_owned()),
    }
}

/// The JSON a config is decoded from: a template is its text, and an object
/// has its keys in order.
fn config_json(config: Value) -> anyhow::Result<serde_json::Value> {
    use serde_json::Value as J;
    Ok(match config {
        Value::Null() => J::Null,
        Value::Bool(b) => J::Bool(b),
        Value::Int(i) => J::from(i),
        Value::Uint(u) => J::from(u),
        Value::Float(f) => match serde_json::Number::from_f64(f) {
            Some(n) => J::Number(n),
            None => bail!("{f} has no JSON form"),
        },
        Value::String(s) => J::String(s),
        Value::Template(t) => J::String(t.text().to_owned()),
        Value::List(items) => J::Array(each(items, "the list", config_json)?),
        Value::Map(entries) => {
            let sorted: BTreeMap<_, _> = entries.into_iter().collect();
            sorted
                .into_iter()
                .map(|(k, v)| {
                    let v = config_json(v).with_context(|| k.clone())?;
                    Ok((k, v))
                })
                .collect::<anyhow::Result<_>>()
                .map(J::Object)?
        }
        #[cfg(not(feature = "in-tree"))]
        _ => bail!("a value of a kind that this plugin does not know"),
    })
}

fn config_to_pb(
    config: &serde_json::Value,
    field: &'static str,
    templates: Templates,
) -> anyhow::Result<pb::Value> {
    config_value(config, templates)
        .and_then(|v| value_to_pb(&v, templates))
        .context(field)
}

fn config_from_pb(
    config: MessageField<pb::Value, impl ProtoBox<pb::Value>>,
    field: &'static str,
    templates: Templates,
) -> anyhow::Result<serde_json::Value> {
    from_msg(config, field, |v| config_json(value_from_pb(v, templates)?))
}

/// Material as a presenter gets it. What a source said about where it came
/// from ([`Material::env_digest`], [`Material::expiry_note`]) is for heph
/// alone, and only `Acquired` has a place for it.
pub fn material_to_pb(m: Material) -> anyhow::Result<pb::Material> {
    take_apart!(let Material {
        fields,
        files,
        expires_at,
        env_digest: _,
        expiry_note: _,
    } = m);
    Ok(pb::Material {
        fields,
        files: paths_to_pb(&files, "Material.files")?,
        expires_at_unix_s: expires_at,
        __buffa_unknown_fields: Default::default(),
    })
}

pub fn material_from_pb(m: pb::Material) -> Material {
    let pb::Material {
        fields,
        files,
        expires_at_unix_s,
        __buffa_unknown_fields: _,
    } = m;
    made!(Material::default() {
        fields,
        files: paths_from_pb(files),
        expires_at: expires_at_unix_s,
        env_digest: None,
        expiry_note: None,
    })
}

// ---- Kinds of material ----

const KIND_FIELDS: &str = "MaterialKind.fields";

pub fn material_kind_to_pb(k: &MaterialKindDecl) -> anyhow::Result<pb::MaterialKind> {
    take_apart!(let MaterialKindDecl {
        name,
        fields,
        optional,
        aliases,
    } = k);
    once(k.all_fields(), KIND_FIELDS).with_context(|| name.clone())?;
    if let Some(field) = aliases.keys().find(|a| !k.all_fields().any(|f| f == *a)) {
        bail!("{name}: the aliases are of the field {field:?}, which the kind doesn't have");
    }
    let field = |f: &String, required: bool| pb::material_kind::Field {
        name: Some(f.clone()),
        required: required.then_some(true),
        aliases: aliases.get(f).cloned().unwrap_or_default(),
        __buffa_unknown_fields: Default::default(),
    };
    let fields = fields.iter().map(|f| field(f, true));
    Ok(pb::MaterialKind {
        name: Some(name.clone()),
        fields: fields
            .chain(optional.iter().map(|f| field(f, false)))
            .collect(),
        __buffa_unknown_fields: Default::default(),
    })
}

/// The required fields in the order they came in, and so the optional ones.
pub fn material_kind_from_pb(k: pb::MaterialKind) -> anyhow::Result<MaterialKindDecl> {
    let pb::MaterialKind {
        name,
        fields,
        __buffa_unknown_fields: _,
    } = k;
    let name = required(name, "MaterialKind.name")?;
    let names = fields.iter().filter_map(|f| f.name.as_deref());
    once(names, KIND_FIELDS).with_context(|| name.clone())?;
    let mut kind = made!(MaterialKindDecl::default() {
        name,
        fields: vec![],
        optional: vec![],
        aliases: BTreeMap::new(),
    });
    for f in fields {
        let pb::material_kind::Field {
            name,
            required: always,
            aliases,
            __buffa_unknown_fields: _,
        } = f;
        let name = required(name, "MaterialKind.Field.name").with_context(|| kind.name.clone())?;
        if !aliases.is_empty() {
            kind.aliases.insert(name.clone(), aliases);
        }
        match always.unwrap_or(false) {
            true => kind.fields.push(name),
            false => kind.optional.push(name),
        }
    }
    Ok(kind)
}

fn accepted_field_to_pb(f: AcceptedField) -> anyhow::Result<pb::AcceptedField> {
    take_apart!(let AcceptedField {
        name,
        spellings,
        required,
        hint,
    } = f);
    check_spellings(&name, &spellings)?;
    Ok(pb::AcceptedField {
        name: Some(name),
        spellings,
        required: required.then_some(true),
        hint,
        __buffa_unknown_fields: Default::default(),
    })
}

fn accepted_field_from_pb(f: pb::AcceptedField) -> anyhow::Result<AcceptedField> {
    let pb::AcceptedField {
        name,
        spellings,
        required: always,
        hint,
        __buffa_unknown_fields: _,
    } = f;
    let name = required(name, "AcceptedField.name")?;
    check_spellings(&name, &spellings)?;
    Ok(made!(AcceptedField::new(
        name,
        spellings,
        required: always.unwrap_or(false),
    ) {
        hint,
    }))
}

fn check_spellings(name: &str, spellings: &[String]) -> anyhow::Result<()> {
    if spellings.is_empty() {
        bail!("{name}: AcceptedField.spellings is empty, and it has at least one");
    }
    Ok(())
}

// ---- What a presenter declares ----

/// Fails for a declaration that the schema has no place for. Whether its
/// names are allowed is checked where every presenter is registered.
pub fn presenter_decl_to_pb(d: PresenterDecl) -> anyhow::Result<pb::PresenterDecl> {
    take_apart!(let PresenterDecl {
        env,
        files,
        subdir,
        config_keys,
        merged_files,
        merges,
        shims,
        credential_shims,
        accepts,
        responds,
        reads_request,
        templated,
        kinds,
        content_selectors,
        env_prefixes,
        owned_names,
        uniform_claims,
        env_claim,
        helper_fields,
        listener,
    } = d);
    if templated {
        bail!("it is templated, which only a presenter within heph can be");
    }
    let merge =
        (merges || !config_keys.is_empty() || !merged_files.is_empty()).then(|| pb::MergeDecl {
            config_keys,
            files: merged_files,
            __buffa_unknown_fields: Default::default(),
        });
    let helper = match responds {
        true => Some(pb::HelperDecl {
            reads_request: reads_request.then_some(true),
            __buffa_unknown_fields: Default::default(),
        }),
        false if reads_request => bail!("it reads a helper's request and does not respond to one"),
        false => None,
    };
    Ok(pb::PresenterDecl {
        env: env.into_iter().map(env_name_to_pb).collect(),
        files,
        subdir,
        shims,
        credential_shims,
        accepts: each(accepts, "PresenterDecl.accepts", accepted_field_to_pb)?,
        kinds: each(&kinds, "PresenterDecl.kinds", material_kind_to_pb)?,
        content_selectors,
        env_prefixes,
        owned_names,
        uniform_claims: uniform_claims.then_some(true),
        env_claim: env_claim.map(env_claim_to_pb).into(),
        merge: merge.into(),
        helper: helper.into(),
        listener: listener.map(listener_decl_to_pb).into(),
        settings: each(helper_fields, "PresenterDecl.settings", helper_field_to_pb)?,
        __buffa_unknown_fields: Default::default(),
    })
}

pub fn presenter_decl_from_pb(d: pb::PresenterDecl) -> anyhow::Result<PresenterDecl> {
    let pb::PresenterDecl {
        env,
        files,
        subdir,
        shims,
        credential_shims,
        accepts,
        kinds,
        content_selectors,
        env_prefixes,
        owned_names,
        uniform_claims,
        env_claim,
        merge,
        helper,
        listener,
        settings,
        __buffa_unknown_fields: _,
    } = d;
    let merge = merge.into_option();
    let any_merge = merge.is_some();
    let pb::MergeDecl {
        config_keys,
        files: merged_files,
        __buffa_unknown_fields: _,
    } = merge.unwrap_or_default();
    let helper = helper.into_option();
    let responds = helper.is_some();
    let pb::HelperDecl {
        reads_request,
        __buffa_unknown_fields: _,
    } = helper.unwrap_or_default();
    Ok(made!(PresenterDecl::default() {
        env: each(env, "PresenterDecl.env", env_name_from_pb)?,
        files,
        subdir,
        merges: any_merge && config_keys.is_empty() && merged_files.is_empty(),
        config_keys,
        merged_files,
        shims,
        credential_shims,
        accepts: each(accepts, "PresenterDecl.accepts", accepted_field_from_pb)?,
        responds,
        reads_request: reads_request.unwrap_or(false),
        templated: false,
        kinds: each(kinds, "PresenterDecl.kinds", material_kind_from_pb)?,
        content_selectors,
        env_prefixes,
        owned_names,
        uniform_claims: uniform_claims.unwrap_or(false),
        env_claim: env_claim
            .into_option()
            .map(|c| env_claim_from_pb(c).context("PresenterDecl.env_claim"))
            .transpose()?,
        helper_fields: each(settings, "PresenterDecl.settings", helper_field_from_pb)?,
        listener: listener.into_option().map(listener_decl_from_pb),
    }))
}

fn env_name_to_pb(n: EnvName) -> pb::EnvName {
    use pb::env_name::Name;
    pb::EnvName {
        name: Some(match n {
            EnvName::Exact(n) => Name::Exact(n),
            EnvName::Indexed(n) => Name::Indexed(n),
            #[cfg(not(feature = "in-tree"))]
            _ => return pb::EnvName::default(),
        }),
        __buffa_unknown_fields: Default::default(),
    }
}

fn env_name_from_pb(n: pb::EnvName) -> anyhow::Result<EnvName> {
    use pb::env_name::Name;
    let pb::EnvName {
        name,
        __buffa_unknown_fields: _,
    } = n;
    Ok(match required(name, "EnvName.name")? {
        Name::Exact(n) => EnvName::Exact(n),
        Name::Indexed(n) => EnvName::Indexed(n),
    })
}

/// The allowed texts are written as they are, one alone or a union of them.
/// [`ParamType::one_of`] would sort them out, and a config is checked against
/// what the plugin declared.
fn helper_field_to_pb(f: HelperField) -> anyhow::Result<pb::SettingDecl> {
    take_apart!(let HelperField { name, ty } = f);
    let ty = match ty {
        HelperFieldType::String => ParamType::String,
        HelperFieldType::Bool => ParamType::Bool,
        HelperFieldType::Int => ParamType::Int,
        HelperFieldType::Strings => ParamType::List(Box::new(ParamType::String)),
        HelperFieldType::OneOf(texts) => {
            let mut texts: Vec<_> = texts.into_iter().map(ParamType::Literal).collect();
            match texts.pop() {
                Some(only) if texts.is_empty() => only,
                last => ParamType::Union(texts.into_iter().chain(last).collect()),
            }
        }
        #[cfg(not(feature = "in-tree"))]
        _ => bail!("{name}: a setting of a kind that this plugin does not know"),
    };
    Ok(pb::SettingDecl {
        ty: param_type_to_pb(&ty).with_context(|| name.clone())?.into(),
        name: Some(name),
        __buffa_unknown_fields: Default::default(),
    })
}

fn helper_field_from_pb(f: pb::SettingDecl) -> anyhow::Result<HelperField> {
    let pb::SettingDecl {
        name,
        ty,
        __buffa_unknown_fields: _,
    } = f;
    let name = required(name, "SettingDecl.name")?;
    let ty = from_msg(ty, "SettingDecl.ty", param_type_from_pb).with_context(|| name.clone())?;
    let ty = match ty {
        ParamType::String => HelperFieldType::String,
        ParamType::Bool => HelperFieldType::Bool,
        ParamType::Int => HelperFieldType::Int,
        ParamType::List(ref of) if **of == ParamType::String => HelperFieldType::Strings,
        ParamType::Literal(text) => HelperFieldType::OneOf(vec![text]),
        ParamType::Union(ref of) => match of.iter().map(literal).collect() {
            Some(texts) => HelperFieldType::OneOf(texts),
            None => return other_type(&name, &ty),
        },
        ty => return other_type(&name, &ty),
    };
    Ok(made!(HelperField::new(name, ty)))
}

fn literal(t: &ParamType) -> Option<String> {
    match t {
        ParamType::Literal(text) => Some(text.clone()),
        _ => None,
    }
}

fn other_type(name: &str, ty: &ParamType) -> anyhow::Result<HelperField> {
    bail!(
        "{name}: SettingDecl.ty is `{}`, and a presenter's setting is a string, a bool, an int, a \
         list of strings or one of some texts",
        ty.render()
    )
}

fn listener_decl_to_pb(l: ListenerDecl) -> pb::ListenerDecl {
    take_apart!(let ListenerDecl {
        headers,
        body,
        unreachable_hint,
    } = l);
    pb::ListenerDecl {
        headers,
        body: body.then_some(true),
        unreachable_hint: unless_empty(&unreachable_hint),
        __buffa_unknown_fields: Default::default(),
    }
}

fn listener_decl_from_pb(l: pb::ListenerDecl) -> ListenerDecl {
    let pb::ListenerDecl {
        headers,
        body,
        unreachable_hint,
        __buffa_unknown_fields: _,
    } = l;
    made!(ListenerDecl::default() {
        headers,
        body: body.unwrap_or(false),
        unreachable_hint: unreachable_hint.unwrap_or_default(),
    })
}

fn claim_to_pb(c: Claim) -> pb::Claim {
    take_apart!(let Claim { key, label, clash } = c);
    pb::Claim {
        key: Some(key),
        label: Some(label),
        clash: Some(clash),
        __buffa_unknown_fields: Default::default(),
    }
}

fn claim_from_pb(c: pb::Claim) -> anyhow::Result<Claim> {
    let pb::Claim {
        key,
        label,
        clash,
        __buffa_unknown_fields: _,
    } = c;
    Ok(made!(Claim::new(
        key: required(key, "Claim.key")?,
        label: required(label, "Claim.label")?,
        clash: required(clash, "Claim.clash")?,
    )))
}

fn env_claim_to_pb(c: EnvClaim) -> pb::EnvClaim {
    take_apart!(let EnvClaim { names, claim, why } = c);
    pb::EnvClaim {
        names,
        claim: claim.map(claim_to_pb).into(),
        why: Some(why),
        __buffa_unknown_fields: Default::default(),
    }
}

fn env_claim_from_pb(c: pb::EnvClaim) -> anyhow::Result<EnvClaim> {
    let pb::EnvClaim {
        names,
        claim,
        why,
        __buffa_unknown_fields: _,
    } = c;
    let claim = claim.into_option().map(claim_from_pb).transpose();
    Ok(made!(EnvClaim::new(
        names,
        why: required(why, "EnvClaim.why")?,
    ) {
        claim: claim.context("EnvClaim.claim")?,
    }))
}

// ---- What a plugin declares beside its components ----

pub fn credential_decl_to_pb(d: PluginCredentialDecl) -> pb::CredentialDecl {
    take_apart!(let PluginCredentialDecl {
        ci_detectors,
        id_token_providers,
    } = d);
    pb::CredentialDecl {
        ci_detectors: ci_detectors.into_iter().map(ci_detector_to_pb).collect(),
        id_token_providers: id_token_providers
            .into_iter()
            .map(id_token_provider_to_pb)
            .collect(),
        __buffa_unknown_fields: Default::default(),
    }
}

pub fn credential_decl_from_pb(d: pb::CredentialDecl) -> anyhow::Result<PluginCredentialDecl> {
    let pb::CredentialDecl {
        ci_detectors,
        id_token_providers,
        __buffa_unknown_fields: _,
    } = d;
    Ok(made!(PluginCredentialDecl::default() {
        ci_detectors: each(
            ci_detectors,
            "CredentialDecl.ci_detectors",
            ci_detector_from_pb,
        )?,
        id_token_providers: each(
            id_token_providers,
            "CredentialDecl.id_token_providers",
            id_token_provider_from_pb,
        )?,
    }))
}

/// heph's empty local name is "named as the plugin alone", which the schema
/// says by leaving the name out.
fn local_name(name: Option<String>, field: &'static str) -> anyhow::Result<String> {
    match name {
        None => Ok(String::new()),
        name => not_empty(name, field),
    }
}

fn ci_detector_to_pb(d: CiDetector) -> pb::CiDetector {
    take_apart!(let CiDetector { name, env, value } = d);
    pb::CiDetector {
        name: unless_empty(&name),
        env: Some(env),
        value,
        __buffa_unknown_fields: Default::default(),
    }
}

fn ci_detector_from_pb(d: pb::CiDetector) -> anyhow::Result<CiDetector> {
    let pb::CiDetector {
        name,
        env,
        value,
        __buffa_unknown_fields: _,
    } = d;
    Ok(made!(CiDetector::new(
        name: &local_name(name, "CiDetector.name")?,
        env: &required(env, "CiDetector.env")?,
    ) {
        value,
    }))
}

fn id_token_provider_to_pb(p: IdTokenProvider) -> pb::IdTokenProvider {
    take_apart!(let IdTokenProvider { name, function } = p);
    pb::IdTokenProvider {
        name: unless_empty(&name),
        function: Some(function),
        __buffa_unknown_fields: Default::default(),
    }
}

fn id_token_provider_from_pb(p: pb::IdTokenProvider) -> anyhow::Result<IdTokenProvider> {
    let pb::IdTokenProvider {
        name,
        function,
        __buffa_unknown_fields: _,
    } = p;
    Ok(made!(IdTokenProvider::new(
        name: &local_name(name, "IdTokenProvider.name")?,
        function: &required(function, "IdTokenProvider.function")?,
    )))
}

#[cfg(test)]
mod tests;
