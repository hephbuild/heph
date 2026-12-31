//! A target's `doc`, `params`, `attach` and `endpoints`, as a BUILD file
//! writes them. This module holds the `heph.core.param()`,
//! `heph.core.attach()` and `heph.core.endpoint()` values, and parses the four
//! `target()` keywords into a [`MetaDecl`]. It then calls
//! [`TargetMeta::check`], the one check for every provider's metadata.
//!
//! The result travels beside the spec (`GetResponse.meta`), never in it, so
//! nothing here reaches a hash.

use allocative::Allocative;
use anyhow::Context;
use hcore::htvalue;
use hplugin::provider::{AttachDecl, EndpointDecl, MetaDecl, TargetMeta};
use starlark::any::ProvidesStaticType;
use starlark::values::dict::DictRef;
use starlark::values::list::{ListRef, UnpackList};
use starlark::values::{NoSerialize, StarlarkValue, UnpackValue, Value, ValueLike, starlark_value};
use std::collections::BTreeMap;
use std::sync::Arc;

/// The start of a reference to a param. The host substitutes references in
/// driver config only.
const PARAM_REF: &str = "${param:";

/// `heph.core.param(default = ?)`: one declared param, the value of a
/// `params` dict entry.
#[derive(Debug, Clone, ProvidesStaticType, NoSerialize, Allocative)]
pub(crate) struct Param {
    pub(crate) default: Option<String>,
}

impl std::fmt::Display for Param {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        match &self.default {
            Some(d) => write!(f, "heph.core.param(default = {d:?})"),
            None => f.write_str("heph.core.param()"),
        }
    }
}

starlark::starlark_simple_value!(Param);

#[starlark_value(type = "Param")]
impl<'v> StarlarkValue<'v> for Param {}

/// `heph.core.attach(files, pattern = ?, bind = ?, line = ?)`: one `attach`
/// entry beyond a plain file or glob.
#[derive(Debug, Clone, ProvidesStaticType, NoSerialize, Allocative)]
pub(crate) struct Attach {
    #[allocative(skip)]
    pub(crate) decl: AttachDecl,
}

impl std::fmt::Display for Attach {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        write!(f, "heph.core.attach({:?}", self.decl.files)?;
        if let Some(p) = &self.decl.pattern {
            write!(f, ", pattern = {p:?}")?;
        }
        if !self.decl.bind.is_empty() {
            write!(f, ", bind = {:?}", self.decl.bind)?;
        }
        if let Some(l) = self.decl.line {
            write!(f, ", line = {l}")?;
        }
        f.write_str(")")
    }
}

starlark::starlark_simple_value!(Attach);

#[starlark_value(type = "Attach")]
impl<'v> StarlarkValue<'v> for Attach {}

/// `heph.core.attach`'s arguments as Starlark passes them.
pub(crate) fn attach_from<'v>(
    files: Value<'v>,
    pattern: Option<&str>,
    bind: Option<Value<'v>>,
    line: Option<i32>,
) -> anyhow::Result<Attach> {
    let files = strings(files).context("heph.core.attach() `files`")?;
    let bind = match bind {
        None => BTreeMap::new(),
        Some(v) if v.is_none() => BTreeMap::new(),
        Some(v) => string_dict(v).context("heph.core.attach() `bind`")?,
    };
    let line = line
        .map(|l| {
            u32::try_from(l).map_err(|_negative| {
                anyhow::anyhow!("heph.core.attach() `line` is {l}; a line is 1-based")
            })
        })
        .transpose()?;
    Ok(Attach {
        decl: AttachDecl {
            files,
            line,
            pattern: pattern.map(str::to_owned),
            bind,
        },
    })
}

/// A string or a list of strings.
fn strings(v: Value<'_>) -> anyhow::Result<Vec<String>> {
    if let Some(s) = v.unpack_str() {
        return Ok(vec![s.to_owned()]);
    }
    Ok(UnpackList::<String>::unpack_value_err(v)
        .map_err(|e| anyhow::anyhow!("{e}"))?
        .items)
}

/// A dict of string to string, in key order.
fn string_dict(v: Value<'_>) -> anyhow::Result<BTreeMap<String, String>> {
    let d = DictRef::from_value(v)
        .ok_or_else(|| anyhow::anyhow!("must be a dict, not {} `{v}`", v.get_type()))?;
    d.iter()
        .map(|(k, val)| {
            let k = k
                .unpack_str()
                .ok_or_else(|| anyhow::anyhow!("key `{k}` must be a string"))?;
            let val = val
                .unpack_str()
                .ok_or_else(|| anyhow::anyhow!("`{k}` must be a string, not `{val}`"))?;
            Ok((k.to_owned(), val.to_owned()))
        })
        .collect()
}

/// `doc = "…"`; `None` is the keyword left out.
pub(crate) fn doc_from(v: Value<'_>) -> anyhow::Result<Option<String>> {
    if v.is_none() {
        return Ok(None);
    }
    v.unpack_str()
        .map(|s| Some(s.to_owned()))
        .ok_or_else(|| anyhow::anyhow!("doc must be a string, not {} `{v}`", v.get_type()))
}

/// `params = {"name": heph.core.param(…)}`, in declaration order.
pub(crate) fn params_from(v: Value<'_>) -> anyhow::Result<Vec<(String, Option<String>)>> {
    if v.is_none() {
        return Ok(Vec::new());
    }
    let d = DictRef::from_value(v).ok_or_else(|| {
        anyhow::anyhow!(
            "params must be a dict of name to `heph.core.param()`, not {} `{v}`",
            v.get_type()
        )
    })?;
    d.iter()
        .map(|(k, val)| {
            let name = k
                .unpack_str()
                .ok_or_else(|| anyhow::anyhow!("params: key `{k}` must be a string"))?;
            let p = val.downcast_ref::<Param>().ok_or_else(|| {
                anyhow::anyhow!(
                    "params: `{name}` must be `heph.core.param()` or \
                     `heph.core.param(default = \"…\")`, not {} `{val}`",
                    val.get_type()
                )
            })?;
            Ok((name.to_owned(), p.default.clone()))
        })
        .collect()
}

/// `attach = ["glob", heph.core.attach(…), …]`: a plain string is always a
/// path or a glob, never `path:line`.
pub(crate) fn attach_entries_from(v: Value<'_>) -> anyhow::Result<Vec<AttachDecl>> {
    if v.is_none() {
        return Ok(Vec::new());
    }
    let list = ListRef::from_value(v).ok_or_else(|| {
        anyhow::anyhow!(
            "attach must be a list of globs and `heph.core.attach(...)`, not {} `{v}`",
            v.get_type()
        )
    })?;
    list.iter()
        .map(|e| {
            if let Some(s) = e.unpack_str() {
                Ok(AttachDecl::file(s))
            } else if let Some(a) = e.downcast_ref::<Attach>() {
                Ok(a.decl.clone())
            } else {
                Err(anyhow::anyhow!(
                    "attach: an entry must be a glob or `heph.core.attach(...)`, not {} `{e}`",
                    e.get_type()
                ))
            }
        })
        .collect()
}

/// `heph.core.endpoint(protocol, port, program = ?)`: one endpoint, the
/// value of an `endpoints` dict entry. There is no `dial` argument: the target
/// always listens, and the client connects.
#[derive(Debug, Clone, ProvidesStaticType, NoSerialize, Allocative)]
pub(crate) struct Endpoint {
    pub(crate) protocol: String,
    pub(crate) port: i64,
    pub(crate) program: Option<String>,
}

impl std::fmt::Display for Endpoint {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        write!(
            f,
            "heph.core.endpoint(protocol = {:?}, port = {}",
            self.protocol, self.port
        )?;
        if let Some(p) = &self.program {
            write!(f, ", program = {p:?}")?;
        }
        f.write_str(")")
    }
}

starlark::starlark_simple_value!(Endpoint);

#[starlark_value(type = "Endpoint")]
impl<'v> StarlarkValue<'v> for Endpoint {}

/// `endpoints = {"name": heph.core.endpoint(…)}`, in declaration order; only
/// `heph.core.endpoint` values. A relative `program` (`:bin`) is resolved
/// against `pkg`, as a dep is.
pub(crate) fn endpoints_from(v: Value<'_>, pkg: &str) -> anyhow::Result<Vec<EndpointDecl>> {
    if v.is_none() {
        return Ok(Vec::new());
    }
    let d = DictRef::from_value(v).ok_or_else(|| {
        anyhow::anyhow!(
            "endpoints must be a dict of name to `heph.core.endpoint(...)`, not {} `{v}`",
            v.get_type()
        )
    })?;
    d.iter()
        .map(|(k, val)| {
            let name = k
                .unpack_str()
                .ok_or_else(|| anyhow::anyhow!("endpoints: key `{k}` must be a string"))?;
            let e = val.downcast_ref::<Endpoint>().ok_or_else(|| {
                anyhow::anyhow!(
                    "endpoints: `{name}` must be `heph.core.endpoint(protocol = …, port = …)`, \
                     not {} `{val}`",
                    val.get_type()
                )
            })?;
            Ok(EndpointDecl {
                name: name.to_owned(),
                protocol: e.protocol.clone(),
                port: e.port,
                program: e.program.as_deref().map(|p| resolve_program(p, pkg)),
            })
        })
        .collect()
}

/// `p` made absolute against `pkg` when it parses as an address there.
/// Otherwise `p` as written, so that the check's refusal names it.
pub(crate) fn resolve_program(p: &str, pkg: &str) -> String {
    hmodel::htaddr::parse_addr_with_base(p, &hmodel::htpkg::PkgBuf::from(pkg))
        .map_or_else(|_| p.to_owned(), |a| a.format())
}

/// The four keywords of one declaration, raw.
#[derive(Debug, Default)]
pub(crate) struct RawMeta {
    pub doc: Option<String>,
    pub params: Vec<(String, Option<String>)>,
    pub attach: Vec<AttachDecl>,
    pub endpoints: Vec<EndpointDecl>,
}

impl RawMeta {
    /// `target()`'s `doc`, `params`, `attach` and `endpoints` arguments, in
    /// that order, each `None` when left out.
    pub(crate) fn from_values(
        [doc, params, attach, endpoints]: [Option<Value<'_>>; 4],
        pkg: &str,
    ) -> anyhow::Result<Self> {
        Ok(Self {
            doc: doc.map(doc_from).transpose()?.flatten(),
            params: params.map(params_from).transpose()?.unwrap_or_default(),
            attach: attach
                .map(attach_entries_from)
                .transpose()?
                .unwrap_or_default(),
            endpoints: endpoints
                .map(|v| endpoints_from(v, pkg))
                .transpose()?
                .unwrap_or_default(),
        })
    }
}

/// Passes `raw` through [`TargetMeta::check`], for target `name`. A doc that
/// the check normalizes gives a warning, never an error. `None` when nothing is
/// declared.
pub(crate) fn check(
    name: &str,
    pkg: &str,
    raw: RawMeta,
) -> anyhow::Result<Option<Arc<TargetMeta>>> {
    let RawMeta {
        doc,
        params,
        attach,
        endpoints,
    } = raw;
    let decl = MetaDecl {
        doc,
        params,
        attach,
        endpoints,
        // A BUILD target is listed with no args.
        listed_args: Vec::new(),
    };
    let checked = TargetMeta::check(&decl).with_context(|| format!("target {name:?}"))?;
    for warning in &checked.warnings {
        tracing::warn!(package = pkg, target = name, %warning, "target doc normalized");
    }
    Ok(checked.meta.map(Arc::new))
}

/// The host substitutes `${param:…}` in driver config only. Labels shape
/// selection, so a reference there is refused in every target. In `transitive`
/// it is refused only in a target that declares params. A target with none is
/// never walked, so bash's `${param:offset}` stays as written there.
pub(crate) fn check_param_refs(
    name: &str,
    labels: &[String],
    transitive: &htvalue::Value,
    declares_params: bool,
) -> anyhow::Result<()> {
    if let Some(l) = labels.iter().find(|l| l.contains(PARAM_REF)) {
        anyhow::bail!(
            "target {name:?} labels: `{l}` references a param; `${{param:…}}` is substituted \
             only in driver options, and labels must be known without binding one"
        );
    }
    if declares_params && let Some(s) = param_ref_in(transitive) {
        anyhow::bail!(
            "target {name:?} transitive: `{s}` references a param; `${{param:…}}` is \
             substituted only in driver options, never in what a dependent inherits"
        );
    }
    Ok(())
}

/// Refuses `${param:<name>}` in an option of `driver` that takes no deferred
/// value. The check runs at the `target()` call so that the error has its
/// location. The engine checks the same rule
/// ([`refused_outside_deferrable`](hplugin::param_ref::refused_outside_deferrable))
/// after `get`, for every provider. Called only for a target that declares
/// params. An empty or unregistered `driver` is left to the engine, which
/// knows the default driver and reports an unknown one.
pub(crate) fn check_deferrable_refs(
    name: &str,
    driver: &str,
    config: &std::collections::HashMap<String, htvalue::Value>,
    kwargs: &crate::pluginbuildfile::types::DriverKwargs,
) -> anyhow::Result<()> {
    if driver.is_empty() {
        return Ok(());
    }
    let Some(deferrable) = kwargs.deferrable(driver) else {
        return Ok(());
    };
    // Sorted, as the engine reports: the same field for the same target.
    let mut keys: Vec<&String> = config
        .keys()
        .filter(|k| !deferrable.contains(k.as_str()))
        .collect();
    keys.sort_unstable();
    for key in keys {
        let reference = match hplugin::param_ref::claimed_in(key) {
            Some(r) => Some((key.clone(), r.to_owned())),
            None => config
                .get(key)
                .and_then(|v| hplugin::param_ref::refused_outside_deferrable(v, key)),
        };
        if let Some((at, r)) = reference {
            anyhow::bail!(
                "target {name:?}: `{at}` holds `{r}`, and a param can only be substituted into \
                 a driver option that takes deferred values; `{key}` of driver `{driver}` \
                 shapes the target"
            );
        }
    }
    Ok(())
}

/// The first string in `v` that holds a `${param:` reference.
fn param_ref_in(v: &htvalue::Value) -> Option<&str> {
    match v {
        htvalue::Value::String(s) => s.contains(PARAM_REF).then_some(s.as_str()),
        htvalue::Value::Template(t) => t.text().contains(PARAM_REF).then_some(t.text()),
        htvalue::Value::List(l) => l.iter().find_map(param_ref_in),
        htvalue::Value::Map(m) => m.iter().find_map(|(k, v)| {
            if k.contains(PARAM_REF) {
                Some(k.as_str())
            } else {
                param_ref_in(v)
            }
        }),
        htvalue::Value::Null()
        | htvalue::Value::Bool(_)
        | htvalue::Value::Int(_)
        | htvalue::Value::Uint(_)
        | htvalue::Value::Float(_) => None,
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    fn s(v: &str) -> htvalue::Value {
        htvalue::Value::String(v.to_owned())
    }

    #[test]
    fn param_ref_outside_config() {
        let none = htvalue::Value::Null();
        // Labels: refused whether or not the target declares params.
        for declares in [false, true] {
            let err = check_param_refs("t", &["${param:x}".to_owned()], &none, declares)
                .expect_err("a param in labels");
            let msg = format!("{err:#}");
            assert!(msg.contains("labels"), "{msg}");
            assert!(msg.contains("\"t\""), "names the target: {msg}");
        }
        // Transitive: refused in a target with params, anywhere in the value
        // (an env value, a dep list, a map key).
        let env = htvalue::Value::Map(
            [(
                "env".to_owned(),
                htvalue::Value::Map([("A".to_owned(), s("${param:x}"))].into()),
            )]
            .into(),
        );
        let deps = htvalue::Value::Map(
            [(
                "deps".to_owned(),
                htvalue::Value::List(vec![s("//a:b"), s("//a:c@v=${param:x}")]),
            )]
            .into(),
        );
        let key = htvalue::Value::Map(
            [(
                "env".to_owned(),
                htvalue::Value::Map([("${param:x}".to_owned(), s("v"))].into()),
            )]
            .into(),
        );
        for t in [&env, &deps, &key] {
            let err = check_param_refs("t", &[], t, true).expect_err("a param in transitive");
            assert!(format!("{err:#}").contains("transitive"), "{err:#}");
            // A target without params is never walked: bash's
            // `${param:offset}` stays as written there.
            check_param_refs("t", &[], t, false).expect("no params, not walked");
        }
        // Text that merely looks close is not a reference.
        check_param_refs("t", &["param".to_owned()], &s("$param:x {param:x}"), true)
            .expect("not a reference");
    }
}
