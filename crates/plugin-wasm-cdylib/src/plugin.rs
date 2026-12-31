//! The plugin `wasm`. It has one host, `module`, whose guests are WebAssembly modules that provide
//! functions ([`crate::module`]).
//!
//! This is a proof of concept. It may change or be removed.

use crate::module::{Module, Type, VERSION};
use plugin_sdk::anyhow::{self, Context as _, bail};
use plugin_sdk::config::deny_unknown;
use plugin_sdk::function::{FnArgs, FnCallContext, FnOutcome, PluginFn, PluginFnDef};
use plugin_sdk::host::{Adapter, AdapterInfo, ComponentKind, Components, Guest, RequiresError};
use plugin_sdk::serde_json::{self, Value as Json};
use plugin_sdk::value::{FnSignature, Param, ParamType, Value};
use plugin_sdk::{CreateCx, Plugin, PluginDef, async_trait};
use std::sync::Arc;

/// For `export!`. The plugin's library uses it, and so does the library that the tests load.
pub const DEF: PluginDef = PluginDef::new(build);

pub fn build(cx: CreateCx) -> anyhow::Result<Plugin> {
    deny_unknown(&cx.name, &cx.options, &[])?;
    Ok(Plugin::new().adapter(Arc::new(Modules)))
}

/// The host `module`.
struct Modules;

impl Adapter for Modules {
    fn info(&self) -> AdapterInfo {
        AdapterInfo::new(
            "module",
            &[ComponentKind::Functions],
            format!("version {VERSION} of what a module exports"),
        )
    }

    fn check_requires(&self, _: &str, requires: &Json) -> Result<(), RequiresError> {
        match requires.as_u64() {
            Some(VERSION) => Ok(()),
            Some(version) if version > VERSION => Err(RequiresError::Unmet(format!(
                "requires version {version} of what a module exports; this host has {VERSION}"
            ))),
            _ => Err(RequiresError::Misshapen(format!(
                "host.requires must be {VERSION}, the version of what a module exports"
            ))),
        }
    }

    fn start(&self, guest: Guest) -> anyhow::Result<Components> {
        deny_unknown(guest.name(), &guest.options, &[])?;
        let file = guest.entry(ComponentKind::Functions)?;
        let module = Module::load(&guest.files.read(file)?);
        let module = Arc::new(module.with_context(|| format!("the module {file:?}"))?);
        let functions = module.functions().iter().map(|(name, function)| {
            let params = function.params.iter();
            let params = params.map(|(name, ty)| Param::required(name.clone(), param_type(*ty)));
            let signature =
                FnSignature::returning(param_type(function.returns)).with_named(params.collect());
            let call = Call {
                module: module.clone(),
                function: name.clone(),
            };
            PluginFnDef::new(name, signature, Arc::new(call)).with_doc(&function.doc)
        });
        let mut made = Components::default();
        made.functions.extend(functions);
        Ok(made)
    }
}

/// A function of a guest.
struct Call {
    module: Arc<Module>,
    function: String,
}

#[async_trait]
impl PluginFn for Call {
    // This call has no `await`, so nothing can cancel it. The module's limits make sure that it ends.
    async fn call(&self, _: &FnCallContext<'_>, args: FnArgs) -> anyhow::Result<FnOutcome> {
        if !args.positional.is_empty() {
            bail!("it takes named arguments only");
        }
        let named = args.named.into_iter().map(|(name, value)| {
            let value = to_json(value).with_context(|| format!("argument {name:?}"))?;
            Ok((name, value))
        });
        let named = named.collect::<anyhow::Result<serde_json::Map<_, _>>>()?;
        let answer = self.module.call(&self.function, &named)?;
        Ok(from_json(answer)?.into())
    }
}

fn param_type(ty: Type) -> ParamType {
    match ty {
        Type::String => ParamType::String,
        Type::Int => ParamType::Int,
        Type::Bool => ParamType::Bool,
        Type::Any => ParamType::Any,
    }
}

fn to_json(value: Value) -> anyhow::Result<Json> {
    Ok(match value {
        Value::Null() => Json::Null,
        Value::Bool(it) => it.into(),
        Value::Int(it) => it.into(),
        Value::Uint(it) => it.into(),
        Value::Float(it) => {
            let number = serde_json::Number::from_f64(it);
            Json::Number(number.with_context(|| format!("JSON has no number {it}"))?)
        }
        Value::String(it) => it.into(),
        Value::List(items) => {
            let items = items.into_iter().map(to_json);
            Json::Array(items.collect::<anyhow::Result<_>>()?)
        }
        Value::Map(entries) => {
            let entries = entries.into_iter().map(|(k, v)| Ok((k, to_json(v)?)));
            Json::Object(entries.collect::<anyhow::Result<_>>()?)
        }
        // A later version of heph may have more kinds of value.
        other => bail!("JSON has no {}", other.render()),
    })
}

fn from_json(json: Json) -> anyhow::Result<Value> {
    Ok(match json {
        Json::Null => Value::Null(),
        Json::Bool(it) => Value::Bool(it),
        Json::Number(it) => match (it.as_i64(), it.as_u64(), it.as_f64()) {
            (Some(it), _, _) => Value::Int(it),
            (None, Some(it), _) => Value::Uint(it),
            (None, None, Some(it)) => Value::Float(it),
            (None, None, None) => bail!("the number {it} is too big"),
        },
        Json::String(it) => Value::String(it),
        Json::Array(items) => {
            let items = items.into_iter().map(from_json);
            Value::List(items.collect::<anyhow::Result<_>>()?)
        }
        Json::Object(entries) => {
            let entries = entries.into_iter().map(|(k, v)| Ok((k, from_json(v)?)));
            Value::Map(entries.collect::<anyhow::Result<_>>()?)
        }
    })
}
