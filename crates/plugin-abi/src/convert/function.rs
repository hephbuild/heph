//! Functions (`function.proto`, and the call of another one in `heph.proto`):
//! what one takes and returns, a call, and what it answers and declares.

use super::addr::package_from_pb;
use super::spec::{
    approval_from_pb, approval_to_pb, attach_decl_from_pb, attach_decl_to_pb,
    endpoint_decl_from_pb, endpoint_decl_to_pb, meta_param_from_pb, meta_param_to_pb,
};
use super::value::{
    Templates, param_type_from_pb, param_type_to_pb, value_from_pb, value_to_pb, values_from_pb,
    values_to_pb,
};
use super::{each, from_msg, not_empty, once, required, unless_empty};
use crate::protocol::pb;
use anyhow::{Context as _, bail};
use hcore::htvalue::Value;
use hcore::htvalue::signature::{FnSignature, Param};
use hmodel::htpkg::PkgBuf;
use hplugin::function::{DeclaredState, DeclaredTarget, FnArgs, FnOutcome, PluginFn, PluginFnDef};
use std::collections::BTreeSet;
use std::sync::{Arc, Mutex, PoisonError};

/// No value of this file may hold a split reference: a function's answer goes
/// through the BUILD file, where a reference is still a text.
const NONE: Templates = Templates::Refused;

// ---- What a function says about itself ----

/// The name of a function, what it says about itself, and what runs it.
pub fn plugin_fn_to_pb(
    f: PluginFnDef,
) -> anyhow::Result<(String, pb::FunctionDecl, Arc<dyn PluginFn>)> {
    take_apart!(let PluginFnDef {
        name,
        signature,
        doc,
        func,
    } = f);
    Ok((name, function_decl_to_pb(&signature, &doc)?, func))
}

/// The signature and the doc of a [`PluginFnDef`]. Its name is
/// `Component.name`, and an empty doc is no doc.
pub fn function_decl_to_pb(signature: &FnSignature, doc: &str) -> anyhow::Result<pb::FunctionDecl> {
    Ok(pb::FunctionDecl {
        signature: fn_signature_to_pb(signature)?.into(),
        doc: unless_empty(doc),
        __buffa_unknown_fields: Default::default(),
    })
}

pub fn function_decl_from_pb(d: pb::FunctionDecl) -> anyhow::Result<(FnSignature, String)> {
    let pb::FunctionDecl {
        signature,
        doc,
        __buffa_unknown_fields: _,
    } = d;
    let signature = from_msg(signature, "FunctionDecl.signature", fn_signature_from_pb)?;
    Ok((signature, doc.unwrap_or_default()))
}

const VARIADIC_DEFAULT: &str = "FnSignature.variadic has a default, and it can have none";

pub fn fn_signature_to_pb(s: &FnSignature) -> anyhow::Result<pb::FnSignature> {
    take_apart!(let FnSignature {
        positional,
        named,
        variadic,
        returns,
    } = s);
    once(named.iter().map(|p| p.name), "FnSignature.named")?;
    if variadic.as_ref().is_some_and(|p| p.default.is_some()) {
        bail!(VARIADIC_DEFAULT);
    }
    Ok(pb::FnSignature {
        positional: each(positional, "FnSignature.positional", param_to_pb)?,
        named: each(named, "FnSignature.named", param_to_pb)?,
        variadic: variadic
            .as_ref()
            .map(|p| param_to_pb(p).context("FnSignature.variadic"))
            .transpose()?
            .into(),
        returns: param_type_to_pb(returns)
            .context("FnSignature.returns")?
            .into(),
        __buffa_unknown_fields: Default::default(),
    })
}

pub fn fn_signature_from_pb(s: pb::FnSignature) -> anyhow::Result<FnSignature> {
    let pb::FnSignature {
        positional,
        named,
        variadic,
        returns,
        __buffa_unknown_fields: _,
    } = s;
    let names = named.iter().filter_map(|p| p.name.as_deref());
    once(names, "FnSignature.named")?;
    let variadic = variadic
        .into_option()
        .map(|p| param_from_pb(p).context("FnSignature.variadic"))
        .transpose()?;
    if variadic.as_ref().is_some_and(|p| p.default.is_some()) {
        bail!(VARIADIC_DEFAULT);
    }
    Ok(made!(FnSignature::returning(
        returns: from_msg(returns, "FnSignature.returns", param_type_from_pb)?,
    ) {
        positional: each(positional, "FnSignature.positional", param_from_pb)?,
        named: each(named, "FnSignature.named", param_from_pb)?,
        variadic,
    }))
}

fn param_to_pb(p: &Param) -> anyhow::Result<pb::Param> {
    take_apart!(let Param { name, ty, default } = p);
    Ok(pb::Param {
        name: Some((*name).to_owned()),
        ty: param_type_to_pb(ty).context(*name)?.into(),
        default: default
            .as_ref()
            .map(|v| value_to_pb(v, NONE).with_context(|| format!("the default of {name}")))
            .transpose()?
            .into(),
        __buffa_unknown_fields: Default::default(),
    })
}

fn param_from_pb(p: pb::Param) -> anyhow::Result<Param> {
    let pb::Param {
        name,
        ty,
        default,
        __buffa_unknown_fields: _,
    } = p;
    let name = required(name, "Param.name")?;
    let ty = from_msg(ty, "Param.ty", param_type_from_pb).with_context(|| name.clone())?;
    let default = default
        .into_option()
        .map(|v| value_from_pb(v, NONE).with_context(|| format!("the default of {name}")))
        .transpose()?;
    Ok(made!(Param::required(name: kept_name(name), ty) { default }))
}

/// `name` for as long as the process lives, which is what [`Param::name`]
/// takes. The same name is kept once, however often a plugin is loaded.
fn kept_name(name: String) -> &'static str {
    static NAMES: Mutex<BTreeSet<&'static str>> = Mutex::new(BTreeSet::new());
    let mut names = NAMES.lock().unwrap_or_else(PoisonError::into_inner);
    if let Some(kept) = names.get(name.as_str()) {
        return kept;
    }
    let kept: &'static str = Box::leak(name.into_boxed_str());
    names.insert(kept);
    kept
}

// ---- A call ----

/// What a function is called with. heph's own type for it,
/// [`FnCallContext`](hplugin::function::FnCallContext), borrows the package,
/// and has the workspace root from `CreateRequest`.
pub struct Call {
    pub request_id: Option<String>,
    pub package: PkgBuf,
    pub args: FnArgs,
}

pub fn call_to_pb(c: Call) -> anyhow::Result<pb::CallRequest> {
    let Call {
        request_id,
        package,
        args,
    } = c;
    take_apart!(let FnArgs { positional, named } = args);
    Ok(pb::CallRequest {
        request_id,
        package: Some(package.as_str().to_owned()),
        positional: each(&positional, "CallRequest.positional", |v| {
            value_to_pb(v, NONE)
        })?,
        named: values_to_pb(&named, "CallRequest.named", NONE)?,
        __buffa_unknown_fields: Default::default(),
    })
}

pub fn call_from_pb(c: pb::CallRequest) -> anyhow::Result<Call> {
    let pb::CallRequest {
        request_id,
        package,
        positional,
        named,
        __buffa_unknown_fields: _,
    } = c;
    let package = required(package, "CallRequest.package")?;
    Ok(Call {
        request_id,
        package: package_from_pb(package, "CallRequest.package")?,
        args: made!(FnArgs::default() {
            positional: each(positional, "CallRequest.positional", |v| {
                value_from_pb(v, NONE)
            })?,
            named: values_from_pb(named, "CallRequest.named", NONE)?,
        }),
    })
}

/// A call that a plugin makes, of the function `heph.<plugin>.<function>`.
pub struct CallOther {
    pub plugin: String,
    pub function: String,
    pub call: Call,
}

pub fn call_other_to_pb(c: CallOther) -> anyhow::Result<pb::CallFunctionRequest> {
    let CallOther {
        plugin,
        function,
        call: Call {
            request_id,
            package,
            args,
        },
    } = c;
    take_apart!(let FnArgs { positional, named } = args);
    Ok(pb::CallFunctionRequest {
        request_id,
        plugin: Some(plugin),
        function: Some(function),
        package: Some(package.as_str().to_owned()),
        positional: each(&positional, "CallFunctionRequest.positional", |v| {
            value_to_pb(v, NONE)
        })?,
        named: values_to_pb(&named, "CallFunctionRequest.named", NONE)?,
        __buffa_unknown_fields: Default::default(),
    })
}

pub fn call_other_from_pb(c: pb::CallFunctionRequest) -> anyhow::Result<CallOther> {
    let pb::CallFunctionRequest {
        request_id,
        plugin,
        function,
        package,
        positional,
        named,
        __buffa_unknown_fields: _,
    } = c;
    let package = required(package, "CallFunctionRequest.package")?;
    Ok(CallOther {
        plugin: required(plugin, "CallFunctionRequest.plugin")?,
        function: required(function, "CallFunctionRequest.function")?,
        call: Call {
            request_id,
            package: package_from_pb(package, "CallFunctionRequest.package")?,
            args: made!(FnArgs::default() {
                positional: each(positional, "CallFunctionRequest.positional", |v| {
                    value_from_pb(v, NONE)
                })?,
                named: values_from_pb(named, "CallFunctionRequest.named", NONE)?,
            }),
        },
    })
}

// ---- What it answers ----

pub fn outcome_to_pb(o: FnOutcome) -> anyhow::Result<pb::CallReply> {
    let (value, targets, states) = o.into_parts();
    Ok(pb::CallReply {
        value: value_to_pb(&value, NONE).context("CallReply.value")?.into(),
        targets: each(targets, "CallReply.targets", declared_target_to_pb)?,
        states: each(states, "CallReply.states", declared_state_to_pb)?,
        __buffa_unknown_fields: Default::default(),
    })
}

/// As the function answered. What the schema says about several declarations,
/// two of one name for one, is checked where they are put into the package,
/// with those of the functions that heph has in itself.
pub fn outcome_from_pb(r: pb::CallReply) -> anyhow::Result<FnOutcome> {
    let pb::CallReply {
        value,
        targets,
        states,
        __buffa_unknown_fields: _,
    } = r;
    Ok(FnOutcome::from_parts(
        from_msg(value, "CallReply.value", |v| value_from_pb(v, NONE))?,
        each(targets, "CallReply.targets", declared_target_from_pb)?,
        each(states, "CallReply.states", declared_state_from_pb)?,
    ))
}

pub fn outcome_of_other_to_pb(o: FnOutcome) -> anyhow::Result<pb::CallFunctionReply> {
    let pb::CallReply {
        value,
        targets,
        states,
        __buffa_unknown_fields: _,
    } = outcome_to_pb(o)?;
    Ok(pb::CallFunctionReply {
        value,
        targets,
        states,
        __buffa_unknown_fields: Default::default(),
    })
}

pub fn outcome_of_other_from_pb(r: pb::CallFunctionReply) -> anyhow::Result<FnOutcome> {
    let pb::CallFunctionReply {
        value,
        targets,
        states,
        __buffa_unknown_fields: _,
    } = r;
    outcome_from_pb(pb::CallReply {
        value,
        targets,
        states,
        __buffa_unknown_fields: Default::default(),
    })
}

fn declared_target_to_pb(t: DeclaredTarget) -> anyhow::Result<pb::DeclaredTarget> {
    take_apart!(let DeclaredTarget {
        name,
        driver,
        labels,
        transitive,
        approval,
        config,
        doc,
        params,
        attach,
        endpoints,
    } = t);
    let transitive = match transitive {
        Value::Null() => None,
        v => Some(value_to_pb(&v, NONE).with_context(|| format!("{name}: transitive"))?),
    };
    Ok(pb::DeclaredTarget {
        driver: unless_empty(&driver),
        labels,
        transitive: transitive.into(),
        approval: approval_to_pb(&approval).into(),
        config: values_to_pb(&config, "DeclaredTarget.config", NONE)
            .with_context(|| name.clone())?,
        doc,
        params: params.into_iter().map(meta_param_to_pb).collect(),
        attach: attach.into_iter().map(attach_decl_to_pb).collect(),
        endpoints: endpoints.into_iter().map(endpoint_decl_to_pb).collect(),
        name: Some(name),
        __buffa_unknown_fields: Default::default(),
    })
}

fn declared_target_from_pb(t: pb::DeclaredTarget) -> anyhow::Result<DeclaredTarget> {
    let pb::DeclaredTarget {
        name,
        driver,
        labels,
        transitive,
        approval,
        config,
        doc,
        params,
        attach,
        endpoints,
        __buffa_unknown_fields: _,
    } = t;
    let name = required(name, "DeclaredTarget.name")?;
    let said = name.clone();
    (|| {
        anyhow::Ok(made!(DeclaredTarget::new(name) {
            driver: match driver {
                // heph's empty name is the package's default.
                None => String::new(),
                driver => not_empty(driver, "DeclaredTarget.driver")?,
            },
            labels,
            transitive: match transitive.into_option() {
                None => Value::Null(),
                Some(v) => value_from_pb(v, NONE).context("DeclaredTarget.transitive")?,
            },
            approval: approval_from_pb(approval.into_option())?,
            config: values_from_pb(config, "DeclaredTarget.config", NONE)?,
            doc,
            params: each(params, "DeclaredTarget.params", meta_param_from_pb)?,
            attach: attach.into_iter().map(attach_decl_from_pb).collect(),
            endpoints: each(endpoints, "DeclaredTarget.endpoints", endpoint_decl_from_pb)?,
        }))
    })()
    .context(said)
}

fn declared_state_to_pb(s: DeclaredState) -> anyhow::Result<pb::DeclaredState> {
    take_apart!(let DeclaredState { provider, args } = s);
    Ok(pb::DeclaredState {
        state: values_to_pb(&args, "DeclaredState.state", NONE)
            .with_context(|| provider.clone())?,
        provider: Some(provider),
        __buffa_unknown_fields: Default::default(),
    })
}

fn declared_state_from_pb(s: pb::DeclaredState) -> anyhow::Result<DeclaredState> {
    let pb::DeclaredState {
        provider,
        state,
        __buffa_unknown_fields: _,
    } = s;
    let provider = required(provider, "DeclaredState.provider")?;
    let args =
        values_from_pb(state, "DeclaredState.state", NONE).with_context(|| provider.clone())?;
    Ok(made!(DeclaredState::new(provider) { args }))
}

#[cfg(test)]
mod tests;
