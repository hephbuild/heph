//! What a provider says about a target: its spec, what it passes on, what it
//! is for, and a package's states (`spec.proto`, and `State` of
//! `common.proto`).

use super::addr::{addr_from_pb, addr_to_pb, target_addr_from_pb, target_addr_to_pb};
use super::value::{Templates, values_from_pb, values_to_pb};
use super::{each, from_msg, not_empty, required, unless_empty};
use crate::protocol::pb;
use anyhow::{Context as _, bail};
use buffa::MessageField;
use hmodel::htaddr::Addr;
use hmodel::htmatcher::{ListedFacts, MAX_LISTED_DRIVER_LEN};
use hplugin::diagnostic::Span;
use hplugin::driver::sandbox::{Dep, Env, EnvValue, Mode, Sandbox, SandboxParts, Tool};
use hplugin::provider::{
    Approval, AttachDecl, EndpointDecl, MetaDecl, SpecSource, State, TargetMeta, TargetSpec,
};
use std::sync::Arc;

// ---- States ----

pub fn state_to_pb(s: &State) -> anyhow::Result<pb::State> {
    take_apart!(let State {
        package,
        provider,
        state,
    } = s);
    Ok(pb::State {
        package: Some(super::addr::package_to_pb(package, "State.package")?),
        provider: Some(provider.clone()),
        state: values_to_pb(state, "State.state", Templates::Refused)?,
        __buffa_unknown_fields: Default::default(),
    })
}

pub fn state_from_pb(s: pb::State) -> anyhow::Result<State> {
    let pb::State {
        package,
        provider,
        state,
        __buffa_unknown_fields: _,
    } = s;
    let package = required(package, "State.package")?;
    Ok(made!(State::new(
        package: super::addr::package_from_pb(package, "State.package")?,
        provider: required(provider, "State.provider")?,
    ) {
        state: values_from_pb(state, "State.state", Templates::Refused)?,
    }))
}

// ---- What a target passes on ----

/// Fails for two things that heph's type can hold and this protocol cannot: a
/// dep that is a link, and a variable that is appended to. Nothing in heph
/// makes or reads either.
pub fn sandbox_to_pb(s: &Sandbox) -> anyhow::Result<pb::Transitive> {
    let SandboxParts { tools, deps, env } = s.parts();
    Ok(pb::Transitive {
        tools: each(tools, "Transitive.tools", tool_to_pb)?,
        deps: each(deps, "Transitive.deps", dep_to_pb)?,
        env: env
            .iter()
            .map(|(k, v)| {
                let v = env_to_pb(v).with_context(|| format!("Transitive.env[{k:?}]"))?;
                Ok((k.clone(), v))
            })
            .collect::<anyhow::Result<_>>()?,
        __buffa_unknown_fields: Default::default(),
    })
}

/// Two entries for one output and one group become one, as everywhere that heph
/// makes a sandbox. The result is hashed if either entry is, and runtime if
/// either entry is.
pub fn sandbox_from_pb(s: pb::Transitive) -> anyhow::Result<Sandbox> {
    let pb::Transitive {
        tools,
        deps,
        env,
        __buffa_unknown_fields: _,
    } = s;
    let mut out = Sandbox::default();
    for tool in each(tools, "Transitive.tools", tool_from_pb)? {
        out.push_tool(tool);
    }
    for dep in each(deps, "Transitive.deps", dep_from_pb)? {
        out.push_dep(dep);
    }
    out.env = env
        .into_iter()
        .map(|(k, v)| {
            let v = env_from_pb(v).with_context(|| format!("Transitive.env[{k:?}]"))?;
            Ok((k, v))
        })
        .collect::<anyhow::Result<_>>()?;
    Ok(out)
}

fn tool_to_pb(t: &Tool) -> anyhow::Result<pb::Tool> {
    take_apart!(let Tool {
        r#ref,
        group,
        hash,
        id,
    } = t);
    Ok(pb::Tool {
        r#ref: target_addr_to_pb(r#ref).context("Tool.ref")?.into(),
        group: unless_empty(group),
        hashed: Some(*hash),
        id: unless_empty(id),
        __buffa_unknown_fields: Default::default(),
    })
}

fn tool_from_pb(t: pb::Tool) -> anyhow::Result<Tool> {
    let pb::Tool {
        r#ref,
        group,
        hashed,
        id,
        __buffa_unknown_fields: _,
    } = t;
    Ok(made!(Tool::new(
        r#ref: from_msg(r#ref, "Tool.ref", target_addr_from_pb)?,
        id: id.unwrap_or_default(),
    ) {
        group: group.unwrap_or_default(),
        hash: required(hashed, "Tool.hashed")?,
    }))
}

fn dep_to_pb(d: &Dep) -> anyhow::Result<pb::Dep> {
    take_apart!(let Dep {
        r#ref,
        mode,
        group,
        runtime,
        hash,
        id,
    } = d);
    match mode {
        Mode::None => {}
        Mode::Link => bail!("a dep that is a link does not cross"),
        #[cfg(not(feature = "in-tree"))]
        _ => bail!("a dep of a kind that this plugin does not know"),
    }
    Ok(pb::Dep {
        r#ref: target_addr_to_pb(r#ref).context("Dep.ref")?.into(),
        group: unless_empty(group),
        staged: Some(*runtime),
        hashed: Some(*hash),
        id: unless_empty(id),
        __buffa_unknown_fields: Default::default(),
    })
}

fn dep_from_pb(d: pb::Dep) -> anyhow::Result<Dep> {
    let pb::Dep {
        r#ref,
        group,
        staged,
        hashed,
        id,
        __buffa_unknown_fields: _,
    } = d;
    Ok(made!(Dep::new(
        r#ref: from_msg(r#ref, "Dep.ref", target_addr_from_pb)?,
        id: id.unwrap_or_default(),
    ) {
        mode: Mode::None,
        group: group.unwrap_or_default(),
        runtime: staged.unwrap_or(false),
        hash: required(hashed, "Dep.hashed")?,
    }))
}

fn env_to_pb(e: &Env) -> anyhow::Result<pb::Env> {
    take_apart!(let Env {
        value,
        hash,
        append,
        append_prefix,
    } = e);
    if *append || !append_prefix.is_empty() {
        bail!("a variable that is appended to does not cross");
    }
    let value = match value {
        EnvValue::Literal(s) => pb::env::Value::Literal(s.clone()),
        EnvValue::Pass => pb::env::Value::from(pb::env::Pass {
            __buffa_unknown_fields: Default::default(),
        }),
        #[cfg(not(feature = "in-tree"))]
        _ => bail!("a variable of a kind that this plugin does not know"),
    };
    Ok(pb::Env {
        value: Some(value),
        hashed: Some(*hash),
        __buffa_unknown_fields: Default::default(),
    })
}

fn env_from_pb(e: pb::Env) -> anyhow::Result<Env> {
    let pb::Env {
        value,
        hashed,
        __buffa_unknown_fields: _,
    } = e;
    Ok(made!(Env::new(
        value: match required(value, "Env.value")? {
            pb::env::Value::Literal(s) => EnvValue::Literal(s),
            pb::env::Value::Pass(_) => EnvValue::Pass,
        },
    ) {
        hash: required(hashed, "Env.hashed")?,
        append: false,
        append_prefix: String::new(),
    }))
}

// ---- Specs ----

/// The spec as a provider answers with it. One of heph's references, such as
/// `${read://…}`, is plain text in it, and heph finds it there.
pub fn target_spec_to_pb(t: &TargetSpec) -> anyhow::Result<pb::TargetSpec> {
    spec_to_pb(
        t,
        Templates::Refused,
        t.source.as_ref().map(spec_source_to_pb),
    )
}

/// The spec as heph sends it to a driver. The references are split. The place
/// where it was declared is left out, because that must not change a def.
pub fn target_spec_to_pb_without_source(t: &TargetSpec) -> anyhow::Result<pb::TargetSpec> {
    spec_to_pb(t, Templates::Allowed, None)
}

fn spec_to_pb(
    t: &TargetSpec,
    templates: Templates,
    source: Option<pb::SpecSource>,
) -> anyhow::Result<pb::TargetSpec> {
    take_apart!(let TargetSpec {
        addr,
        driver,
        config,
        labels,
        transitive,
        approval,
        source: _,
    } = t);
    (|| {
        anyhow::Ok(pb::TargetSpec {
            addr: addr_to_pb(addr).context("TargetSpec.addr")?.into(),
            driver: Some(driver.clone()),
            config: values_to_pb(config, "TargetSpec.config", templates)?,
            labels: labels.clone(),
            transitive: match transitive.empty() {
                true => MessageField::none(),
                false => sandbox_to_pb(transitive)
                    .context("TargetSpec.transitive")?
                    .into(),
            },
            approval: approval_to_pb(approval).into(),
            source: source.into(),
            __buffa_unknown_fields: Default::default(),
        })
    })()
    .with_context(|| format!("the spec of {addr}"))
}

/// A spec that a provider sent.
pub fn target_spec_from_pb(t: pb::TargetSpec) -> anyhow::Result<TargetSpec> {
    spec_from_pb(t, Templates::Refused, |source, addr| {
        super::addr::check_addr(addr).context("TargetSpec.addr")?;
        Ok(source.and_then(|s| spec_source_from_pb(s, addr)))
    })
}

/// A spec that heph sent to a driver. One that says where it was declared is
/// refused: a driver that hashes its spec would hash that too.
pub fn target_spec_from_pb_without_source(t: pb::TargetSpec) -> anyhow::Result<TargetSpec> {
    spec_from_pb(t, Templates::Allowed, |source, _| match source {
        None => Ok(None),
        Some(_) => bail!("TargetSpec.source is set, and a driver is never sent it"),
    })
}

fn spec_from_pb(
    t: pb::TargetSpec,
    templates: Templates,
    read_source: impl FnOnce(Option<pb::SpecSource>, &Addr) -> anyhow::Result<Option<SpecSource>>,
) -> anyhow::Result<TargetSpec> {
    let pb::TargetSpec {
        addr,
        driver,
        config,
        labels,
        transitive,
        approval,
        source,
        __buffa_unknown_fields: _,
    } = t;
    let addr = from_msg(addr, "TargetSpec.addr", addr_from_pb)?;
    (|| {
        anyhow::Ok(made!(TargetSpec::new(
            addr: addr.clone(),
            driver: not_empty(driver, "TargetSpec.driver")?,
        ) {
            config: values_from_pb(config, "TargetSpec.config", templates)?,
            labels,
            transitive: match transitive.into_option() {
                None => Sandbox::default(),
                Some(s) => sandbox_from_pb(s).context("TargetSpec.transitive")?,
            },
            approval: approval_from_pb(approval.into_option())?,
            source: read_source(source.into_option(), &addr)?,
        }))
    })()
    .with_context(|| format!("the spec of {addr}"))
}

/// What the provider recorded when it evaluated the file does not cross. Only
/// the provider's own index reads that, and the other side has no such index.
fn spec_source_to_pb(s: &SpecSource) -> pb::SpecSource {
    let Span {
        start_line,
        start_col,
        end_line,
        end_col,
    } = s.call();
    pb::SpecSource {
        file: Some(s.file().to_owned()),
        start_line: Some(start_line),
        start_col: Some(start_col),
        end_line: Some(end_line),
        end_col: Some(end_col),
        __buffa_unknown_fields: Default::default(),
    }
}

/// `None` for a source that breaks a rule or misses a field. A source is only
/// shown, so a bad one does not fail the spec around it.
fn spec_source_from_pb(s: pb::SpecSource, addr: &Addr) -> Option<SpecSource> {
    let pb::SpecSource {
        file,
        start_line,
        start_col,
        end_line,
        end_col,
        __buffa_unknown_fields: _,
    } = s;
    // 0 is no line and no column, so `checked` refuses what is missing.
    let call = Span {
        start_line: start_line.unwrap_or(0),
        start_col: start_col.unwrap_or(0),
        end_line: end_line.unwrap_or(0),
        end_col: end_col.unwrap_or(0),
    };
    SpecSource::checked(Arc::from(file.unwrap_or_default()), call)
        .inspect_err(|why| {
            tracing::debug!(%addr, %why, "dropped where a spec says it was declared");
        })
        .ok()
}

/// Absent for the default, which needs no approval.
pub fn approval_to_pb(a: &Approval) -> Option<pb::Approval> {
    take_apart!(let Approval { required, notice } = a);
    (*a != Approval::default()).then(|| pb::Approval {
        required: Some(*required),
        notice: notice.clone(),
        __buffa_unknown_fields: Default::default(),
    })
}

pub fn approval_from_pb(a: Option<pb::Approval>) -> anyhow::Result<Approval> {
    let Some(a) = a else {
        return Ok(Approval::default());
    };
    let pb::Approval {
        required: is_required,
        notice,
        __buffa_unknown_fields: _,
    } = a;
    Ok(made!(Approval::default() {
        required: required(is_required, "Approval.required")?,
        notice,
    }))
}

// ---- What a target is for ----

/// Sends the declaration that `m` was checked from, never the checked form.
/// heph runs the same check on what it receives as on a BUILD file.
pub fn target_meta_to_pb(m: &TargetMeta) -> pb::TargetMeta {
    take_apart!(let MetaDecl {
        doc,
        params,
        attach,
        endpoints,
        listed_args,
    } = m.to_decl());
    pb::TargetMeta {
        doc: doc
            .map(|text| pb::TargetDoc {
                text: Some(text),
                __buffa_unknown_fields: Default::default(),
            })
            .into(),
        params: params.into_iter().map(meta_param_to_pb).collect(),
        attach: attach.into_iter().map(attach_decl_to_pb).collect(),
        endpoints: endpoints.into_iter().map(endpoint_decl_to_pb).collect(),
        listed_args,
        __buffa_unknown_fields: Default::default(),
    }
}

/// `None` where nothing is declared. A declaration that breaks a rule fails
/// the `get`, with [`MetaError`](hplugin::provider::MetaError) in the chain.
/// What the check changes in a doc is not reported here: the sender was told
/// when it made the meta.
pub fn target_meta_from_pb(
    m: Option<pb::TargetMeta>,
    addr: &Addr,
) -> anyhow::Result<Option<Arc<TargetMeta>>> {
    let Some(m) = m else {
        return Ok(None);
    };
    let pb::TargetMeta {
        doc,
        params,
        attach,
        endpoints,
        listed_args,
        __buffa_unknown_fields: _,
    } = m;
    let decl = (|| {
        anyhow::Ok(made!(MetaDecl::default() {
            doc: doc
                .into_option()
                .map(|d| {
                    let pb::TargetDoc {
                        text,
                        __buffa_unknown_fields: _,
                    } = d;
                    required(text, "TargetDoc.text")
                })
                .transpose()?,
            params: each(params, "TargetMeta.params", meta_param_from_pb)?,
            attach: attach.into_iter().map(attach_decl_from_pb).collect(),
            endpoints: each(endpoints, "TargetMeta.endpoints", endpoint_decl_from_pb)?,
            listed_args,
        }))
    })()
    .with_context(|| format!("the metadata of {addr}"))?;
    let checked = TargetMeta::check(&decl)
        .with_context(|| format!("target {addr} declares invalid metadata"))?;
    Ok(checked.meta.map(Arc::new))
}

pub fn meta_param_to_pb((name, default): (String, Option<String>)) -> pb::MetaParam {
    pb::MetaParam {
        name: Some(name),
        default,
        __buffa_unknown_fields: Default::default(),
    }
}

pub fn meta_param_from_pb(p: pb::MetaParam) -> anyhow::Result<(String, Option<String>)> {
    let pb::MetaParam {
        name,
        default,
        __buffa_unknown_fields: _,
    } = p;
    Ok((required(name, "MetaParam.name")?, default))
}

pub fn attach_decl_to_pb(a: AttachDecl) -> pb::AttachEntry {
    take_apart!(let AttachDecl {
        files,
        line,
        pattern,
        bind,
    } = a);
    pb::AttachEntry {
        files,
        line,
        pattern,
        bind: bind.into_iter().collect(),
        __buffa_unknown_fields: Default::default(),
    }
}

/// As declared. The rules between the fields are [`TargetMeta::check`]'s.
pub fn attach_decl_from_pb(a: pb::AttachEntry) -> AttachDecl {
    let pb::AttachEntry {
        files,
        line,
        pattern,
        bind,
        __buffa_unknown_fields: _,
    } = a;
    made!(AttachDecl::default() {
        files,
        line,
        pattern,
        bind: bind.into_iter().collect(),
    })
}

pub fn endpoint_decl_to_pb(e: EndpointDecl) -> pb::EndpointDecl {
    take_apart!(let EndpointDecl {
        name,
        protocol,
        port,
        program,
    } = e);
    pb::EndpointDecl {
        name: Some(name),
        protocol: Some(protocol),
        port: Some(port),
        program_addr: program,
        __buffa_unknown_fields: Default::default(),
    }
}

pub fn endpoint_decl_from_pb(e: pb::EndpointDecl) -> anyhow::Result<EndpointDecl> {
    let pb::EndpointDecl {
        name,
        protocol,
        port,
        program_addr,
        __buffa_unknown_fields: _,
    } = e;
    Ok(made!(EndpointDecl::new(
        name: required(name, "EndpointDecl.name")?,
        protocol: required(protocol, "EndpointDecl.protocol")?,
        port: required(port, "EndpointDecl.port")?,
    ) {
        program: program_addr,
    }))
}

// ---- What a list says of a target ----

/// Absent when nothing is known. A fact that is not known is left out, and
/// never sent as an empty one.
pub fn listed_facts_to_pb(f: &ListedFacts) -> Option<pb::ListedFacts> {
    let set = |values: &[String]| pb::StringSet {
        values: values.to_vec(),
        __buffa_unknown_fields: Default::default(),
    };
    // The fields of `ListedFacts` are private, so the compiler does not report
    // a new one that is missing here.
    (!f.is_unknown()).then(|| pb::ListedFacts {
        labels: f.labels().map(set).into(),
        driver: f.driver().map(str::to_owned),
        has_codegen: f.has_codegen(),
        attach_hint: f.attach_hint().map(set).into(),
        family: f.family(),
        has_copy: f.has_copy(),
        __buffa_unknown_fields: Default::default(),
    })
}

/// A fact that is absent stays unknown, and so does a driver of more than
/// [`MAX_LISTED_DRIVER_LEN`] bytes. `shared` gives the one `Arc` of a driver's
/// name, so that a list holds each name once.
pub fn listed_facts_from_pb(
    f: Option<pb::ListedFacts>,
    shared: impl FnOnce(String) -> Arc<str>,
) -> anyhow::Result<ListedFacts> {
    let mut known = ListedFacts::UNKNOWN;
    let Some(f) = f else {
        return Ok(known);
    };
    let pb::ListedFacts {
        labels,
        driver,
        has_codegen,
        attach_hint,
        family,
        has_copy,
        __buffa_unknown_fields: _,
    } = f;
    let set = |set: pb::StringSet| {
        let pb::StringSet {
            values,
            __buffa_unknown_fields: _,
        } = set;
        values
    };
    if let Some(labels) = labels.into_option() {
        known = known.with_labels(set(labels));
    }
    if driver.is_some() {
        let driver = not_empty(driver, "ListedFacts.driver")?;
        if driver.len() <= MAX_LISTED_DRIVER_LEN {
            known = known.with_driver(shared(driver));
        }
    }
    if let Some(has_codegen) = has_codegen {
        known = known.with_has_codegen(has_codegen);
    }
    if let Some(hint) = attach_hint.into_option() {
        known = known.with_attach_hint(set(hint));
    }
    if let Some(family) = family {
        known = known.with_family(family);
    }
    if let Some(has_copy) = has_copy {
        known = known.with_has_copy(has_copy);
    }
    Ok(known)
}

#[cfg(test)]
mod tests {
    use super::super::addr::tests::{addr, rich_target_addr};
    use super::super::testing::{refused, sent};
    use super::*;
    use hcore::htvalue::Value;
    use hcore::references::Template;
    use hmodel::htpkg::PkgBuf;
    use hplugin::driver::TargetAddr;
    use hplugin::provider::MetaError;
    use std::collections::HashMap;

    fn env(value: EnvValue, hash: bool) -> Env {
        Env {
            value,
            hash,
            append: false,
            append_prefix: String::new(),
        }
    }

    fn rich_sandbox() -> Sandbox {
        let mut s = Sandbox::default();
        s.push_tool(Tool {
            r#ref: rich_target_addr(),
            group: "g".to_owned(),
            hash: true,
            id: "i".to_owned(),
        });
        let bare = TargetAddr {
            r#ref: addr("", "t", &[]),
            ..Default::default()
        };
        s.push_tool(Tool {
            r#ref: bare.clone(),
            ..Default::default()
        });
        s.push_dep(Dep {
            r#ref: rich_target_addr(),
            mode: Mode::None,
            group: "g".to_owned(),
            runtime: true,
            hash: true,
            id: "i".to_owned(),
        });
        s.push_dep(Dep {
            r#ref: bare,
            ..Default::default()
        });
        s.env = HashMap::from([
            ("A".to_owned(), env(EnvValue::Literal(String::new()), true)),
            ("B".to_owned(), env(EnvValue::Pass, false)),
        ]);
        s
    }

    fn spec(addr: Addr) -> TargetSpec {
        TargetSpec {
            addr,
            driver: "exec".to_owned(),
            ..Default::default()
        }
    }

    fn rich_spec() -> TargetSpec {
        TargetSpec {
            addr: super::super::addr::tests::rich_addr(),
            driver: "exec".to_owned(),
            config: HashMap::from([
                ("run".to_owned(), Value::String("${read://a:b}".to_owned())),
                ("n".to_owned(), Value::Uint(3)),
            ]),
            labels: vec!["b".to_owned(), "a".to_owned(), "b".to_owned()],
            transitive: rich_sandbox(),
            approval: Approval {
                required: true,
                notice: vec!["plan".to_owned(), "deps".to_owned()],
            },
            source: Some(source("p/BUILD", 3)),
        }
    }

    fn source(file: &str, line: u32) -> SpecSource {
        let call = Span {
            start_line: line,
            start_col: 1,
            end_line: 9,
            end_col: 2,
        };
        SpecSource::checked(file.into(), call).expect("a source")
    }

    /// Everything a spec says, in an order of its own, so that two of them
    /// can be compared.
    fn shown(t: &TargetSpec) -> String {
        let sorted = |s: &HashMap<String, Env>| {
            let mut env: Vec<_> = s.iter().map(|(k, v)| format!("{k}={v:?}")).collect();
            env.sort();
            env
        };
        let mut config: Vec<_> = t.config.iter().collect();
        config.sort_by_key(|(k, _)| k.as_str());
        let SandboxParts { tools, deps, env } = t.transitive.parts();
        format!(
            "{} {} {config:?} {:?} {tools:?} {deps:?} {:?} {:?} {:?}",
            t.addr,
            t.driver,
            t.labels,
            sorted(env),
            t.approval,
            t.source
        )
    }

    /// Unusual values that heph accepts from a provider that is linked into it.
    fn odd_spec() -> TargetSpec {
        let list = |items: &[&str]| items.iter().map(|&s| s.to_owned()).collect::<Vec<_>>();
        let r#ref = TargetAddr {
            r#ref: addr("a b/é", "..", &[("k", "a=b,\n\0")]),
            output: Some(String::new()),
            filters: list(&["", "../*", "/"]),
        };
        let mut transitive = Sandbox::default();
        for id in ["", "", "a|b/c"] {
            transitive.push_tool(Tool {
                r#ref: r#ref.clone(),
                group: "linux/arm64".to_owned(),
                id: id.to_owned(),
                ..Default::default()
            });
            transitive.push_dep(Dep {
                r#ref: r#ref.clone(),
                group: " g\n".to_owned(),
                id: id.to_owned(),
                ..Default::default()
            });
        }
        transitive.env = HashMap::from([
            ("=C:".to_owned(), env(EnvValue::Pass, true)),
            (
                "a b".to_owned(),
                env(EnvValue::Literal("\0\n".to_owned()), false),
            ),
        ]);
        let empty = vec![
            Value::Null(),
            Value::List(vec![]),
            Value::Map(HashMap::new()),
        ];
        let deep = Value::Map(HashMap::from([(String::new(), Value::List(empty))]));
        TargetSpec {
            addr: r#ref.r#ref,
            driver: "My driver/v2".to_owned(),
            config: HashMap::from([
                (String::new(), Value::String("${read:} ${ \0".to_owned())),
                ("min".to_owned(), Value::Int(i64::MIN)),
                ("max".to_owned(), Value::Uint(u64::MAX)),
                ("zero".to_owned(), Value::Float(-0.0)),
                ("nan".to_owned(), Value::Float(f64::NAN)),
                ("inf".to_owned(), Value::Float(f64::INFINITY)),
                ("deep".to_owned(), deep),
            ]),
            labels: list(&["", "a b", "//x:y", "é\n"]),
            transitive,
            approval: Approval {
                required: false,
                notice: list(&["", "\n"]),
            },
            source: Some(source("a b/é.py", 9)),
        }
    }

    #[test]
    fn a_provider_s_spec_comes_back_the_same() {
        for t in [rich_spec(), odd_spec(), spec(addr("", "t", &[]))] {
            let out = target_spec_to_pb(&t).expect("goes out");
            let back = target_spec_from_pb(sent(&out)).expect("comes back");
            assert_eq!(shown(&back), shown(&t));
        }
    }

    /// Everything that the spec does not have is absent from the message.
    #[test]
    fn an_empty_spec_goes_out_with_two_fields() {
        let out = target_spec_to_pb(&spec(addr("", "t", &[]))).expect("goes out");
        let bare = pb::TargetSpec {
            addr: addr_to_pb(&addr("", "t", &[])).expect("goes out").into(),
            driver: Some("exec".to_owned()),
            ..Default::default()
        };
        assert_eq!(out, bare);
    }

    /// Nothing of a target's `doc`, `params`, `attach` and `endpoints` is in its key, so no driver may
    /// receive it: the driver's def could depend on it. Each field is named here, so that a new one
    /// does not compile until somebody has decided that it is none of those.
    #[test]
    fn parse_request_has_no_place_for_meta() {
        let pb::ParseRequest {
            request_id: _,
            target_spec,
            __buffa_unknown_fields: _,
        } = pb::ParseRequest {
            target_spec: target_spec_to_pb_without_source(&rich_spec())
                .expect("goes out")
                .into(),
            ..Default::default()
        };
        let pb::TargetSpec {
            addr: _,
            driver: _,
            config: _,
            labels: _,
            transitive: _,
            approval: _,
            source,
            __buffa_unknown_fields: _,
        } = target_spec.into_option().expect("a spec");
        assert!(source.is_unset(), "where it was declared is not in it");
    }

    #[test]
    fn a_driver_gets_the_references_split_and_no_source() {
        let mut t = rich_spec();
        let split = Template::of("${read://a:b}").expect("a template");
        t.config
            .insert("run".to_owned(), Value::Template(Box::new(split)));
        let out = target_spec_to_pb_without_source(&t).expect("goes out");
        let back = target_spec_from_pb_without_source(sent(&out)).expect("comes back");
        assert!(matches!(back.config.get("run"), Some(Value::Template(_))));
        t.source = None;
        assert_eq!(shown(&back), shown(&t));

        let split = "TargetSpec.config[\"run\"]: Value.template is set, and a split reference of \
                     heph's has no place here";
        let of = format!("the spec of {}", t.addr);
        refused(target_spec_to_pb(&t), &format!("{of}: {split}"));
        refused(target_spec_from_pb(out), &format!("{of}: {split}"));
        let told = target_spec_to_pb(&rich_spec()).expect("goes out");
        refused(
            target_spec_from_pb_without_source(told),
            &format!("{of}: TargetSpec.source is set, and a driver is never sent it"),
        );
    }

    #[test]
    fn an_approval_that_asks_nobody_keeps_its_notice() {
        let a = Approval {
            required: false,
            notice: vec!["plan".to_owned()],
        };
        let back = approval_from_pb(approval_to_pb(&a)).expect("comes back");
        assert_eq!(back, a);
        assert_eq!(approval_to_pb(&Approval::default()), None);
    }

    #[test]
    fn a_source_that_breaks_a_rule_is_dropped_and_the_spec_kept() {
        let at = |file: Option<&str>, start_line| pb::SpecSource {
            file: file.map(str::to_owned),
            start_line,
            start_col: Some(1),
            end_line: Some(9),
            end_col: Some(2),
            ..Default::default()
        };
        for s in [
            at(None, Some(3)),
            at(Some("/ws/p/BUILD"), Some(3)),
            at(Some("../BUILD"), Some(3)),
            at(Some(""), Some(3)),
            at(Some("p/\x1bBUILD"), Some(3)),
            at(Some("p/BUILD"), None),
            at(Some("p/BUILD"), Some(0)),
            at(Some("p/BUILD"), Some(10)),
        ] {
            let mut t = target_spec_to_pb(&rich_spec()).expect("goes out");
            t.source = s.clone().into();
            let back = target_spec_from_pb(sent(&t)).expect("the spec is kept");
            assert_eq!(back.source, None, "{s:?}");
        }
    }

    #[test]
    fn entries_that_are_there_twice_become_one() {
        let dep = |runtime, hash, id: &str| pb::Dep {
            r#ref: target_addr_to_pb(&rich_target_addr())
                .expect("goes out")
                .into(),
            staged: Some(runtime),
            hashed: Some(hash),
            id: Some(id.to_owned()),
            ..Default::default()
        };
        let s = sandbox_from_pb(pb::Transitive {
            deps: vec![dep(false, true, "a"), dep(true, false, "b")],
            ..Default::default()
        })
        .expect("a sandbox");
        let [one] = s.deps() else {
            panic!("one dep: {:?}", s.deps());
        };
        assert_eq!((one.runtime, one.hash, one.id.as_str()), (true, true, "a"));
    }

    #[test]
    fn a_dep_that_does_not_say_whether_it_is_staged_is_not() {
        let dep = pb::Dep {
            r#ref: target_addr_to_pb(&rich_target_addr())
                .expect("goes out")
                .into(),
            hashed: Some(true),
            ..Default::default()
        };
        let got = dep_from_pb(sent(&dep)).expect("a dep");
        assert!(!got.runtime && got.hash);
        assert_eq!((got.group.as_str(), got.id.as_str()), ("", ""));
    }

    #[test]
    fn what_heph_has_and_the_protocol_does_not_fails_on_the_way_out() {
        let mut s = Sandbox::default();
        s.push_dep(Dep {
            mode: Mode::Link,
            ..Default::default()
        });
        refused(
            sandbox_to_pb(&s),
            "Transitive.deps[0]: a dep that is a link does not cross",
        );
        for (append, append_prefix) in [(true, ""), (false, ":")] {
            let mut s = Sandbox::default();
            let e = Env {
                append,
                append_prefix: append_prefix.to_owned(),
                ..env(EnvValue::Pass, true)
            };
            s.env.insert("A".to_owned(), e);
            refused(
                sandbox_to_pb(&s),
                "Transitive.env[\"A\"]: a variable that is appended to does not cross",
            );
        }
    }

    #[test]
    fn what_a_spec_is_refused_for() {
        type Break = fn(&mut pb::TargetSpec);
        let of = format!("the spec of {}: ", rich_spec().addr);
        let cases: [(Break, &str); 16] = [
            (|t| t.driver = None, "TargetSpec.driver is missing"),
            (
                |t| t.driver = Some(String::new()),
                "TargetSpec.driver is empty",
            ),
            (
                |t| {
                    t.config.insert("k".to_owned(), pb::Value::default());
                },
                "TargetSpec.config[\"k\"]: Value.kind is missing",
            ),
            (
                |t| t.approval = pb::Approval::default().into(),
                "Approval.required is missing",
            ),
            (
                |t| sandbox(t).tools[1].r#ref = MessageField::none(),
                "TargetSpec.transitive: Transitive.tools[1]: Tool.ref is missing",
            ),
            (
                |t| sandbox(t).tools[0].r#ref = pb::TargetAddr::default().into(),
                "TargetSpec.transitive: Transitive.tools[0]: Tool.ref: TargetAddr.ref is missing",
            ),
            (
                |t| sandbox(t).tools[0].hashed = None,
                "TargetSpec.transitive: Transitive.tools[0]: Tool.hashed is missing",
            ),
            (
                |t| sandbox(t).deps[0].r#ref = MessageField::none(),
                "TargetSpec.transitive: Transitive.deps[0]: Dep.ref is missing",
            ),
            (
                |t| sandbox(t).deps[1].hashed = None,
                "TargetSpec.transitive: Transitive.deps[1]: Dep.hashed is missing",
            ),
            (
                |t| variable(t).value = None,
                "TargetSpec.transitive: Transitive.env[\"A\"]: Env.value is missing",
            ),
            (
                |t| variable(t).hashed = None,
                "TargetSpec.transitive: Transitive.env[\"A\"]: Env.hashed is missing",
            ),
            // The fields that may be absent, one at a time.
            (|t| t.transitive = MessageField::none(), ""),
            (|t| t.approval = MessageField::none(), ""),
            (|t| sandbox(t).tools[0].group = None, ""),
            (|t| sandbox(t).tools[0].id = None, ""),
            (|t| sandbox(t).deps[0].staged = None, ""),
        ];
        for (break_it, says) in cases {
            let mut t = target_spec_to_pb(&rich_spec()).expect("goes out");
            break_it(&mut t);
            match says {
                "" => drop(target_spec_from_pb(t).expect("may be absent")),
                _ => refused(target_spec_from_pb(t), &format!("{of}{says}")),
            }
        }
        refused(
            target_spec_from_pb(pb::TargetSpec::default()),
            "TargetSpec.addr is missing",
        );
    }

    fn sandbox(t: &mut pb::TargetSpec) -> &mut pb::Transitive {
        t.transitive.as_option_mut().expect("a sandbox")
    }

    fn variable(t: &mut pb::TargetSpec) -> &mut pb::Env {
        sandbox(t).env.get_mut("A").expect("a variable")
    }

    #[test]
    fn a_state_comes_back_the_same() {
        let s = State {
            package: PkgBuf::from("a/b"),
            provider: "go".to_owned(),
            state: HashMap::from([("k".to_owned(), Value::Int(-1))]),
        };
        let out = state_to_pb(&s).expect("goes out");
        let back = state_from_pb(sent(&out)).expect("comes back");
        assert_eq!(format!("{back:?}"), format!("{s:?}"));

        for (s, says) in [
            (pb::State::default(), "State.package is missing"),
            (
                pb::State {
                    provider: None,
                    ..out.clone()
                },
                "State.provider is missing",
            ),
            (
                pb::State {
                    package: Some("/a".to_owned()),
                    ..out.clone()
                },
                "State.package is \"/a\", and it is relative and stays in the workspace",
            ),
            (
                pb::State {
                    state: [("k".to_owned(), pb::Value::default())].into(),
                    ..out
                },
                "State.state[\"k\"]: Value.kind is missing",
            ),
        ] {
            refused(state_from_pb(s), says);
        }
    }

    fn rich_meta() -> TargetMeta {
        let endpoint = |name: &str, port, program: Option<&str>| EndpointDecl {
            name: name.to_owned(),
            protocol: "gdb-remote".to_owned(),
            port,
            program: program.map(str::to_owned),
        };
        let decl = MetaDecl {
            doc: Some("Run one test\n\nIn your terminal.".to_owned()),
            params: vec![
                ("test".to_owned(), None),
                ("port".to_owned(), Some("41234".to_owned())),
            ],
            attach: vec![
                AttachDecl {
                    files: vec!["db/seed.sql".to_owned()],
                    line: Some(3),
                    ..Default::default()
                },
                AttachDecl {
                    files: vec!["*_test.go".to_owned(), "a.go".to_owned()],
                    pattern: Some(r"^func (Test\w*)\(".to_owned()),
                    bind: [("test".to_owned(), "^{symbol}$".to_owned())].into(),
                    ..Default::default()
                },
            ],
            endpoints: vec![
                endpoint("debug", 1234, Some("//parser:test_bin")),
                endpoint("other", 65535, None),
            ],
            listed_args: vec!["v".to_owned()],
        };
        let checked = TargetMeta::check(&decl).expect("valid");
        checked.meta.expect("declares something")
    }

    #[test]
    fn a_meta_comes_back_the_same() {
        let at = addr("p", "t", &[]);
        let meta = rich_meta();
        let out = target_meta_to_pb(&meta);
        let back = target_meta_from_pb(Some(sent(&out)), &at).expect("comes back");
        assert_eq!(back.as_deref(), Some(&meta));
        for nothing in [None, Some(pb::TargetMeta::default())] {
            assert_eq!(target_meta_from_pb(nothing, &at).expect("nothing"), None);
        }
    }

    #[test]
    fn what_a_meta_is_refused_for() {
        type Break = fn(&mut pb::TargetMeta);
        let at = addr("p", "t", &[]);
        let missing: [(Break, &str); 5] = [
            (
                |m| m.doc = pb::TargetDoc::default().into(),
                "TargetDoc.text is missing",
            ),
            (
                |m| m.params[1].name = None,
                "TargetMeta.params[1]: MetaParam.name is missing",
            ),
            (
                |m| m.endpoints[0].name = None,
                "TargetMeta.endpoints[0]: EndpointDecl.name is missing",
            ),
            (
                |m| m.endpoints[0].protocol = None,
                "TargetMeta.endpoints[0]: EndpointDecl.protocol is missing",
            ),
            (
                |m| m.endpoints[1].port = None,
                "TargetMeta.endpoints[1]: EndpointDecl.port is missing",
            ),
        ];
        for (break_it, says) in missing {
            let mut m = target_meta_to_pb(&rich_meta());
            break_it(&mut m);
            let says = format!("the metadata of //p:t: {says}");
            refused(target_meta_from_pb(Some(m), &at), &says);
        }
        // The same check as for a BUILD file refuses these, with its typed error.
        let invalid: [Break; 5] = [
            |m| m.attach[0].files.clear(),
            |m| m.attach[1].files = vec!["../a".to_owned()],
            |m| m.endpoints[0].port = Some(65536),
            |m| m.params[1].name = Some("port".to_owned()),
            |m| m.params[0].default = Some(String::new()),
        ];
        for break_it in invalid {
            let mut m = target_meta_to_pb(&rich_meta());
            break_it(&mut m);
            let e = target_meta_from_pb(Some(m), &at).expect_err("invalid");
            assert_eq!(e.to_string(), "target //p:t declares invalid metadata");
            assert!(e.chain().any(|c| c.is::<MetaError>()), "{e:#}");
        }
    }

    fn listed(f: Option<pb::ListedFacts>) -> anyhow::Result<ListedFacts> {
        // Inside a `ListedTarget`, as in a real list, because there an empty
        // message differs from an absent one.
        let target = pb::ListedTarget {
            addr: addr_to_pb(&addr("p", "t", &[]))?.into(),
            facts: f.into(),
            ..Default::default()
        };
        listed_facts_from_pb(sent(&target).facts.into_option(), Arc::from)
    }

    /// Each fact alone, also as an empty list where it is a list, and all of them together.
    fn all_facts() -> Vec<ListedFacts> {
        let none = Vec::<String>::new;
        let unknown = || ListedFacts::UNKNOWN;
        vec![
            unknown(),
            unknown().with_labels(none()),
            unknown().with_labels(["b", "a", "b"]),
            unknown().with_driver("exec"),
            unknown().with_driver("x".repeat(MAX_LISTED_DRIVER_LEN)),
            unknown().with_has_codegen(false),
            unknown().with_has_codegen(true),
            unknown().with_attach_hint(none()),
            unknown().with_attach_hint(["*_test.go", "a_test.go"]),
            unknown().with_family(false),
            unknown().with_family(true),
            unknown().with_has_copy(false),
            unknown().with_has_copy(true),
            unknown()
                .with_labels(["b", "a"])
                .with_driver("exec")
                .with_has_codegen(true)
                .with_has_copy(false)
                .with_attach_hint(["b", "a"])
                .with_family(true),
        ]
    }

    /// A fact that is not known must not come back as "none", nor "none" as not known.
    #[test]
    fn listed_facts_come_back_the_same() {
        for facts in all_facts() {
            let out = listed_facts_to_pb(&facts);
            assert_eq!(out.is_none(), facts.is_unknown(), "{facts:?}");
            assert_eq!(listed(out).expect("comes back"), facts);
        }
    }

    #[test]
    fn what_a_list_does_not_know_stays_unknown() {
        let driver = |name: String| {
            let f = pb::ListedFacts {
                driver: Some(name),
                family: Some(false),
                ..Default::default()
            };
            Some(f)
        };
        let nothing = listed(Some(pb::ListedFacts::default()));
        assert_eq!(nothing.expect("comes in"), ListedFacts::UNKNOWN);
        // A driver's name that is too long is not shared with the rest of the list either.
        let long = driver("x".repeat(MAX_LISTED_DRIVER_LEN + 1));
        let long = listed_facts_from_pb(long, |name| panic!("{name} is shared"));
        let family = ListedFacts::UNKNOWN.with_family(false);
        assert_eq!(long.expect("comes in"), family);
        refused(listed(driver(String::new())), "ListedFacts.driver is empty");
    }

    /// Facts that cannot be read must not read as "unknown", because a query would believe that. So
    /// the whole page fails.
    #[test]
    fn a_page_with_facts_that_cannot_be_read_fails() {
        use buffa::Message as _;
        let page = pb::ListReply {
            targets: vec![pb::ListedTarget {
                addr: addr_to_pb(&addr("a", "b", &[])).expect("out").into(),
                facts: pb::ListedFacts {
                    has_codegen: Some(true),
                    ..Default::default()
                }
                .into(),
                ..Default::default()
            }],
            ..Default::default()
        };
        // Decodes with the options that a session uses.
        let read = |bytes: &[u8]| -> Result<pb::ListReply, _> {
            crate::limits::decode_options().decode_from_slice(bytes)
        };
        let mut bytes = page.encode_to_vec();
        assert_eq!(read(&bytes).expect("as it was sent"), page);
        // 0xff says that another byte of the value of `has_codegen` follows, and the message ends.
        assert_eq!(bytes.pop(), Some(1));
        bytes.push(0xff);
        read(&bytes).expect_err("facts that break off");
    }
}
