use crate::pluginbuildfile::checks::targets::CheckKind;
use crate::pluginbuildfile::matrix;
use crate::pluginbuildfile::meta;
use crate::pluginbuildfile::provider::{PackageList, Provider};
use crate::pluginbuildfile::scripted::evaluate::{CancelCheck, PluginEvalFailed};
use crate::pluginbuildfile::scripted::{ScriptedFn, ScriptedPlugin, module_name};
use crate::pluginbuildfile::source_index;
use anyhow::Context;
use enclose::enclose;
use hcore::hmemoizer::unwrap_arc_err;
use hcore::htvalue::signature::{FnSignature, ParamType};
use hcore::htvalue::{self, parse_map_string_string, parse_map_string_strings, parse_strings};
use hmodel::htaddr;
use hmodel::htpkg::PkgBuf;
use hplugin::diagnostic::Span;
use hplugin::driver::sandbox::{Dep, Env, EnvValue, Mode, Sandbox, SandboxParts, Tool};
use hplugin::driver::{DriverSchema, TargetAddr};
use hplugin::function::{FnArgs, FnCallContext, FunctionRegistry, PluginFn};
use hplugin::provider::{Approval, CallArgs, Evaluated, ProvenanceFrame, SpecSource, TargetMeta};
use hwalk::{CachedWalker, EntryKind};
use starlark::any::ProvidesStaticType;
use starlark::environment::{FrozenModule, Globals, GlobalsBuilder, Module};
use starlark::eval::{Arguments, Evaluator, FileLoader};
use starlark::starlark_module;
use starlark::syntax::AstModule;
use starlark::values::dict::DictRef;
use starlark::values::float::UnpackFloat;
use starlark::values::list::{AllocList, ListRef, UnpackList};
use starlark::values::typing::StarlarkCallable;
use starlark::values::{UnpackValue, Value, ValueOfUnchecked};
use std::collections::{HashMap, HashSet};
use std::path::{Path, PathBuf};
use std::sync::{Arc, Mutex, OnceLock};

/// One `heph.core.<fn>` builtin, for the LSP's member completion and hover: its
/// bare name, a one-line signature for the completion detail, and the full
/// rendered doc.
pub(crate) struct CoreMember {
    pub name: String,
    pub detail: String,
    pub doc: String,
}

/// Enumerate the functions of the `heph.core` namespace from the globals doc.
/// They are static `#[starlark_module]` builtins and are not in the function
/// registry, so the LSP reads this list instead.
pub(crate) fn heph_core_members(globals_doc: &starlark::docs::DocModule) -> Vec<CoreMember> {
    use starlark::docs::markdown::render_doc_item_no_link;
    use starlark::docs::{DocItem, DocMember};

    // Navigate `heph` → `core`; both are namespaces (nested `DocModule`s).
    let nested = |item: &DocItem, key: &str| -> Option<DocItem> {
        match item {
            DocItem::Module(m) => m.members.get(key).cloned(),
            _ => None,
        }
    };
    let Some(heph) = globals_doc.members.get("heph") else {
        return vec![];
    };
    let core = match nested(heph, "core") {
        Some(DocItem::Module(m)) => m.members,
        _ => return vec![],
    };

    core.iter()
        .map(|(name, item)| {
            let detail = match item {
                DocItem::Member(DocMember::Function(f)) => {
                    let params = f
                        .params
                        .pos_only
                        .iter()
                        .chain(f.params.pos_or_named.iter())
                        .chain(f.params.named_only.iter())
                        .map(|p| format!("{}: {}", p.name, p.typ))
                        .collect::<Vec<_>>()
                        .join(", ");
                    format!("{name}({params}) -> {}", f.ret.typ)
                }
                _ => String::new(),
            };
            CoreMember {
                name: name.clone(),
                detail,
                doc: render_doc_item_no_link(name, item),
            }
        })
        .collect()
}

/// Hover markdown for the `target` and `provider_state` builtins, rendered on
/// demand so each prototype can be narrowed to what the call site selects.
///
/// Both builtins take a raw `args: &Arguments`, so starlark's own doc renderer
/// can only show `def name(*args, **kwargs)`. This one shows `target`'s base
/// arguments (from [`target_base_fields`], so the two cannot differ) and
/// `provider_state`'s `provider`, with each builtin's real docstring.
///
/// It renders per call because the call can name a `driver` or a `provider`
/// whose schema resolves. The fields of that schema then *replace* the
/// `**config` / `**state` catch-all, each with its type, its doc and whether it
/// is required. The hover then lists exactly the keys that this target accepts.
/// Only the docstrings are held here. Rendering costs a few allocations and
/// runs once per hover.
pub(crate) struct BuiltinHovers {
    target_doc: Option<starlark::docs::DocString>,
    provider_state_doc: Option<starlark::docs::DocString>,
}

/// One schema field as the hover renderer needs it: what a driver's
/// `DriverField` and a provider's `StateField` have in common.
struct HoverField<'a> {
    name: &'a str,
    ty: &'a ParamType,
    doc: &'a str,
    required: bool,
}

impl BuiltinHovers {
    pub(crate) fn new(globals_doc: &starlark::docs::DocModule) -> BuiltinHovers {
        use starlark::docs::{DocItem, DocMember};
        // Take the docstring from the globals doc, so it always matches the
        // `#[starlark_module]` definition.
        let docstring = |name: &str| match globals_doc.members.get(name) {
            Some(DocItem::Member(DocMember::Function(f))) => f.docs.clone(),
            _ => None,
        };
        BuiltinHovers {
            target_doc: docstring("target"),
            provider_state_doc: docstring("provider_state"),
        }
    }

    /// `target(name, driver, …, **config) -> str`. When `driver` resolves to its
    /// schema, that driver's config fields take the place of the catch-all.
    pub(crate) fn target(&self, driver: Option<(&str, &DriverSchema)>) -> String {
        let fields = driver.map(|(name, schema)| {
            let fields: Vec<HoverField<'_>> = schema
                .fields
                .iter()
                .map(|f| HoverField {
                    name: &f.name,
                    ty: &f.ty,
                    doc: &f.doc,
                    required: f.required,
                })
                .collect();
            (name, fields, "driver", "config")
        });
        let base = target_base_fields();
        let base: Vec<HoverField<'_>> = base
            .iter()
            .map(|f| HoverField {
                name: &f.name,
                ty: &f.ty,
                doc: &f.doc,
                required: f.required,
            })
            .collect();
        render_builtin_hover(
            "target",
            &self.target_doc,
            &base,
            fields
                .as_ref()
                .map(|(n, f, k, c)| (*n, f.as_slice(), *k, *c)),
            "config",
            starlark::typing::Ty::string(),
        )
    }

    /// `provider_state(provider, **state) -> None`, narrowed the same way when
    /// the state schema of the named provider resolves.
    pub(crate) fn provider_state(
        &self,
        provider: Option<(&str, &hplugin::provider::StateSchema)>,
    ) -> String {
        let fields = provider.map(|(name, schema)| {
            let fields: Vec<HoverField<'_>> = schema
                .fields
                .iter()
                .map(|f| HoverField {
                    name: &f.name,
                    ty: &f.ty,
                    doc: &f.doc,
                    required: f.required,
                })
                .collect();
            (name, fields, "provider", "state")
        });
        let base = [HoverField {
            name: "provider",
            ty: &ParamType::String,
            doc: "Provider whose state this sets.",
            required: true,
        }];
        render_builtin_hover(
            "provider_state",
            &self.provider_state_doc,
            &base,
            fields
                .as_ref()
                .map(|(n, f, k, c)| (*n, f.as_slice(), *k, *c)),
            "state",
            starlark::typing::Ty::none(),
        )
    }
}

/// Render one builtin's hover: its prototype, docstring, and a `#### Parameters`
/// section for every field that documents itself.
///
/// `schema` is the resolved driver or provider: `(name, its fields, what it is,
/// what the fields are called)`. When it is present, its fields take the place of
/// the `**{catch_all}` parameter, and a closing line says which schema they come
/// from. When it is absent, the catch-all stays, because the other keys are
/// unknown here.
fn render_builtin_hover(
    name: &str,
    docs: &Option<starlark::docs::DocString>,
    base: &[HoverField<'_>],
    schema: Option<(&str, &[HoverField<'_>], &str, &str)>,
    catch_all: &str,
    ret: starlark::typing::Ty,
) -> String {
    use starlark::docs::markdown::render_doc_item_no_link;
    use starlark::docs::{
        DocFunction, DocItem, DocMember, DocParam, DocParams, DocReturn, DocString, DocStringKind,
    };

    // An optional field shows a `= None` default. A field's own doc becomes the
    // parameter's doc, which puts it in the rendered `#### Parameters` list.
    let param = |f: &HoverField<'_>| DocParam {
        name: f.name.to_string(),
        docs: DocString::from_docstring(DocStringKind::Starlark, f.doc),
        typ: param_type_to_ty(f.ty),
        default_value: (!f.required).then(|| "None".to_string()),
    };

    let params = DocParams {
        pos_only: Vec::new(),
        pos_or_named: Vec::new(),
        args: None,
        // Keyword-only, because these builtins reject positional arguments. It
        // also keeps the prototype valid when a schema is added: a driver's
        // required `cmd` comes after the optional base args, which is invalid
        // syntax without the `*`.
        named_only: base
            .iter()
            .chain(schema.iter().flat_map(|(_, fields, _, _)| fields.iter()))
            .map(param)
            .collect(),
        // A `**name` catch-all of arbitrary type, only while the schema behind it
        // is unknown.
        kwargs: schema.is_none().then(|| DocParam {
            name: catch_all.to_string(),
            docs: None,
            typ: starlark::typing::Ty::any(),
            default_value: None,
        }),
    };

    let item = DocItem::Member(DocMember::Function(DocFunction {
        docs: docs.clone(),
        params,
        ret: DocReturn {
            docs: None,
            typ: ret,
        },
    }));
    let mut md = render_doc_item_no_link(name, &item);

    // The list above holds the builtin's own fields, then those of the selected
    // schema. Say so, because only the second group changes with the driver.
    if let Some((schema_name, fields, kind, field_kind)) = schema {
        md.push_str("\n\n");
        if fields.is_empty() {
            md.push_str(&format!(
                "*The fields above are `{name}`'s own; the `{schema_name}` {kind} takes no {field_kind}.*"
            ));
        } else {
            md.push_str(&format!(
                "*The fields above are `{name}`'s own, then the `{schema_name}` {kind}'s {field_kind}.*"
            ));
        }
    }
    md
}

/// Build the Starlark globals: the static `starlark_module` builtins, the static
/// `heph.core` namespace, and a `heph.<plugin>.<fn>` namespace for every function
/// the plugins expose. Built once per buildfile provider, because the registry
/// does not change after the engine injects it.
pub(crate) fn build_globals(
    registry: &FunctionRegistry,
    kwargs: &crate::pluginbuildfile::types::DriverKwargs,
) -> Globals {
    heph_globals(kwargs, |hb| register_plugin_fns(hb, registry, true))
}

/// The globals that the modules of a Starlark plugin see. They are those of a
/// BUILD file with these differences:
/// - no `heph.core.num_cpu` and no `heph.core.resource`;
/// - no namespace of any Starlark plugin, its own included;
/// - `heph.plugin`, bound to `plugin`.
pub(crate) fn plugin_globals(
    registry: &FunctionRegistry,
    kwargs: &crate::pluginbuildfile::types::DriverKwargs,
    plugin: &str,
) -> Globals {
    globals_with(kwargs, false, |hb| {
        register_plugin_fns(hb, registry, false);
        hb.namespace(PLUGIN_NAMESPACE, |pb| {
            pb.set(
                "file",
                PluginFileFn {
                    plugin: plugin.to_owned(),
                },
            );
        });
    })
}

/// `heph.plugin`: how a plugin's module refers to its own plugin. Only the
/// modules of a Starlark plugin have it.
pub(crate) const PLUGIN_NAMESPACE: &str = "plugin";

/// One `heph.<plugin>` namespace per plugin with functions. Each function
/// becomes a native callable that calls its async `PluginFn`. Without
/// `scripted`, the namespaces of Starlark plugins are left out, because a
/// Starlark plugin may not call another one.
fn register_plugin_fns(hb: &mut GlobalsBuilder, registry: &FunctionRegistry, scripted: bool) {
    for (provider, fns) in registry.plugins() {
        if !scripted && fns.values().any(|rf| is_scripted(rf.func.as_ref())) {
            continue;
        }
        hb.namespace(provider, |nb| {
            for (name, rf) in fns {
                // A Starlark plugin's def runs in the caller's evaluator.
                if let Some(f) = rf
                    .func
                    .as_any()
                    .and_then(|a| a.downcast_ref::<ScriptedFn>())
                {
                    nb.set(
                        name.as_str(),
                        ScriptedCall {
                            display: format!("heph.{provider}.{name}"),
                            plugin: Arc::clone(&f.plugin),
                            name: f.name.clone(),
                        },
                    );
                    continue;
                }
                // Each plugin function has its own state (its async `PluginFn`
                // and its declared signature), so it is registered as a custom
                // callable value. `set_function` takes a stateless `fn` pointer.
                // `invoke` checks the arity, the types and the return value.
                // The LSP renders hover and completion from the registry.
                nb.set(
                    name.as_str(),
                    ProviderNativeFn {
                        display: format!("heph.{provider}.{name}"),
                        signature: Arc::clone(&rf.signature),
                        func: Arc::clone(&rf.func),
                    },
                );
            }
        });
    }
}

/// Whether `func` is a Starlark plugin's def.
fn is_scripted(func: &dyn PluginFn) -> bool {
    func.as_any().is_some_and(|a| a.is::<ScriptedFn>())
}

/// `heph.<plugin>.<fn>` of a Starlark plugin. The first call evaluates the
/// plugin's modules ([`ScriptedPlugin::evaluated`]). The frozen def then runs in
/// the caller's evaluator, so what it declares belongs to the caller, with the
/// caller's matrix cell and traceback.
#[derive(ProvidesStaticType, starlark::values::NoSerialize, allocative::Allocative)]
struct ScriptedCall {
    display: String,
    #[allocative(skip)]
    plugin: Arc<ScriptedPlugin>,
    name: String,
}

impl std::fmt::Debug for ScriptedCall {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        f.debug_struct("ScriptedCall")
            .field("display", &self.display)
            .finish_non_exhaustive()
    }
}

impl std::fmt::Display for ScriptedCall {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        f.write_str(&self.display)
    }
}

starlark::starlark_simple_value!(ScriptedCall);

#[starlark::values::starlark_value(type = "provider_function")]
impl<'v> starlark::values::StarlarkValue<'v> for ScriptedCall {
    fn invoke(
        &self,
        _me: Value<'v>,
        args: &Arguments<'v, '_>,
        eval: &mut Evaluator<'v, '_, '_>,
    ) -> starlark::Result<Value<'v>> {
        let extra = package_of(eval, &format!("{}()", self.display))?;
        let module = self
            .plugin
            .evaluated(extra.registry, extra.kwargs, extra.cancel)
            .map_err(|e| starlark::Error::new_other(e.into_error()))?;
        let def = module
            .get(&self.name)
            .with_context(|| format!("{}: the plugin's entry does not define it", self.display))
            .map_err(starlark::Error::new_other)?;
        // SAFETY: `owned_frozen_value` makes the evaluator's frozen heap keep
        // the plugin's heap alive, so the def outlives every value of this
        // evaluation. `owned_value` does the same, but it ties the value to the
        // borrow of the evaluator's heap instead of to `'v`.
        let def = unsafe { def.owned_frozen_value(eval.frozen_heap()) }.to_value();
        // The parse found a def of this name, but the file can assign another
        // value to that name afterwards.
        if <StarlarkCallable>::unpack_value_opt(def).is_none() {
            return Err(starlark::Error::new_other(anyhow::anyhow!(
                "{}: \"{}\" is a value of type {} once {} ran, not a function (this is the \
                 plugin, not your BUILD file)",
                self.display,
                self.name,
                def.get_type(),
                module_name(self.plugin.name(), &self.plugin.entry)
            )));
        }
        let positional: Vec<Value<'v>> = args.positions(eval.heap())?.collect();
        let named = args.names_map()?;
        let named: Vec<(&str, Value<'v>)> = named.iter().map(|(k, v)| (k.as_str(), *v)).collect();
        eval.eval_function(def, &positional, &named)
    }
}

/// `heph.plugin.file(path)`: the address of file `path` of the plugin,
/// `//@heph/plugin/<plugin>:file@path="<path>"`.
#[derive(Debug, ProvidesStaticType, starlark::values::NoSerialize, allocative::Allocative)]
struct PluginFileFn {
    plugin: String,
}

impl std::fmt::Display for PluginFileFn {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        f.write_str("heph.plugin.file")
    }
}

starlark::starlark_simple_value!(PluginFileFn);

#[starlark::values::starlark_value(type = "function")]
impl<'v> starlark::values::StarlarkValue<'v> for PluginFileFn {
    fn invoke(
        &self,
        _me: Value<'v>,
        args: &Arguments<'v, '_>,
        eval: &mut Evaluator<'v, '_, '_>,
    ) -> starlark::Result<Value<'v>> {
        args.no_named_args()?;
        let path = args.positional1(eval.heap())?;
        let Some(path) = path.unpack_str() else {
            return Err(starlark::Error::new_other(anyhow::anyhow!(
                "heph.plugin.file: the path must be a string, got {}",
                path.get_type()
            )));
        };
        Ok(eval
            .heap()
            .alloc(htaddr::plugin_file_addr(&self.plugin, path).format()))
    }
}

/// The globals every BUILD file sees: the static `starlark_module` builtins
/// (`target`, …), `heph.core` and `heph.types` (with `kwargs`, each driver's
/// `heph.types.<driver>.Kwargs`), plus what `plugins` adds to the `heph`
/// namespace. Evaluation adds callable plugin functions ([`build_globals`]).
/// The lint check adds opaque placeholders by name, so both see the same static
/// builtins.
pub(crate) fn heph_globals(
    kwargs: &crate::pluginbuildfile::types::DriverKwargs,
    plugins: impl Fn(&mut GlobalsBuilder),
) -> Globals {
    globals_with(kwargs, true, plugins)
}

/// [`heph_globals`], with or without the host numbers of `heph.core`. The
/// globals of a Starlark plugin do not have them.
fn globals_with(
    kwargs: &crate::pluginbuildfile::types::DriverKwargs,
    host_numbers: bool,
    plugins: impl Fn(&mut GlobalsBuilder),
) -> Globals {
    // `Typing` is starlark's `typing` namespace (`typing.Any`, `typing.Never`,
    // `typing.Iterable`, `typing.Callable[[str], str]`) plus `isinstance` and
    // `eval_type`. Without it, a BUILD file has no type annotation for a `def`
    // parameter that takes a function or any value.
    GlobalsBuilder::extended_by(&[starlark::environment::LibraryExtension::Typing])
        .with(starlark_module)
        .with_namespace("heph", |hb| {
            hb.namespace("core", |cb| {
                heph_core_module(cb);
                if host_numbers {
                    heph_core_host_numbers(cb);
                }
            });
            // `heph.types`: aliases for `target()`'s fields, and the
            // per-driver kwargs types.
            hb.namespace(crate::pluginbuildfile::types::NAMESPACE, |tb| {
                crate::pluginbuildfile::types::register(tb, kwargs)
            });
            plugins(hb);
        })
        .build()
}

/// Whether a top-level name of a loaded module is exported: every name without a
/// `_` prefix. Evaluation's merge of a directory load ([`merge_pkg_results`]) and
/// the lint check's merge of the interfaces of the same files both use this rule,
/// so they agree on what a `load("//dir")` sees. The functions of a Starlark
/// plugin follow it too.
pub(crate) fn is_exported(name: &str) -> bool {
    !name.starts_with('_')
}

/// Map a [`ParamType`] to the Starlark `Ty` used to type native parameters and
/// return values. The LSP uses it to show Starlark type names in hovers.
pub(crate) fn param_type_to_ty(t: &ParamType) -> starlark::typing::Ty {
    use starlark::typing::Ty;
    match t {
        // Starlark types have no string literals. `FnSignature::validate_args`
        // checks the set at the call.
        ParamType::String | ParamType::Literal(_) => Ty::string(),
        ParamType::Bool => Ty::bool(),
        // htvalue distinguishes Int/Uint but Starlark has a single int type.
        ParamType::Int | ParamType::Uint => Ty::int(),
        ParamType::Float => Ty::float(),
        ParamType::Null => Ty::none(),
        ParamType::Any => Ty::any(),
        ParamType::List(inner) => Ty::list(param_type_to_ty(inner)),
        ParamType::Map(value) => Ty::dict(Ty::string(), param_type_to_ty(value)),
        ParamType::Union(types) => Ty::unions(types.iter().map(param_type_to_ty).collect()),
        ParamType::Named { fallback, .. } => param_type_to_ty(fallback),
        // Starlark has no record type; model a struct as a string-keyed dict
        // whose value type is the union of the field types.
        ParamType::Struct(fields) => Ty::dict(
            Ty::string(),
            Ty::unions(fields.iter().map(|f| param_type_to_ty(&f.ty)).collect()),
        ),
    }
}

/// A `heph.<provider>.<fn>` callable: a custom Starlark value that holds the
/// provider's async [`PluginFn`] and its declared signature. It is registered
/// with `GlobalsBuilder::set`, because `set_function` takes a stateless `fn`
/// pointer. Starlark evaluation is synchronous, so
/// `futures::executor::block_on` drives the async handler. It needs no particular
/// runtime, so it works in a `#[test]`, inline and under `block_in_place`.
#[derive(ProvidesStaticType, starlark::values::NoSerialize, allocative::Allocative)]
struct ProviderNativeFn {
    /// `heph.<provider>.<fn>`, used in validation error messages.
    display: String,
    #[allocative(skip)]
    signature: Arc<FnSignature>,
    #[allocative(skip)]
    func: Arc<dyn PluginFn>,
}

impl std::fmt::Debug for ProviderNativeFn {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        f.debug_struct("ProviderNativeFn")
            .field("display", &self.display)
            .finish_non_exhaustive()
    }
}

impl std::fmt::Display for ProviderNativeFn {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        write!(f, "{}", self.display)
    }
}

starlark::starlark_simple_value!(ProviderNativeFn);

#[starlark::values::starlark_value(type = "provider_function")]
impl<'v> starlark::values::StarlarkValue<'v> for ProviderNativeFn {
    fn invoke(
        &self,
        _me: Value<'v>,
        args: &Arguments<'v, '_>,
        eval: &mut Evaluator<'v, '_, '_>,
    ) -> starlark::Result<Value<'v>> {
        let extra = package_of(eval, &format!("{}()", self.display))?;

        // No public accessor returns a positional slice of any length. Read up to
        // eight, and let the signature validator enforce the real arity. Eight is
        // more than any plugin function takes. Above it, Starlark raises its own
        // error for too many arguments.
        //
        // Use the `_kwargs` variant: the plain `parse_positional` starts with
        // `no_named_args()`, which rejects **every** keyword argument before the
        // declared signature is checked. The `named` params of a `FnSignature`,
        // such as `heph.go.gocache_addr(goos = …)`, would then always fail with
        // Starlark's "extra named parameter". Named args are read from
        // `names_map` below, and `validate_args` rejects an unknown keyword.
        let (_, optional, _kwargs) =
            starlark::__derive_refs::parse_args::parse_positional_kwargs_alloc::<0, 8>(
                args,
                eval.heap(),
            )?;
        let positional: Vec<htvalue::Value> = optional
            .iter()
            .flatten()
            .enumerate()
            .map(|(i, v)| {
                starlark_to_rust(v).map_err(|refused| {
                    let param = self.signature.positional.get(i);
                    refused.at(|path| match param.or(self.signature.variadic.as_ref()) {
                        Some(p) => format!("{}: argument `{}{path}`", self.display, p.name),
                        None => format!("{}: positional argument {}{path}", self.display, i + 1),
                    })
                })
            })
            .collect::<anyhow::Result<_>>()
            .map_err(starlark::Error::new_other)?;
        let named: HashMap<String, htvalue::Value> = args
            .names_map()?
            .iter()
            .map(|(k, v)| {
                let k = k.as_str();
                let v = starlark_to_rust(v).map_err(|refused| {
                    refused.at(|path| format!("{}: argument `{k}{path}`", self.display))
                })?;
                Ok((k.to_string(), v))
            })
            .collect::<anyhow::Result<_>>()
            .map_err(starlark::Error::new_other)?;

        // Enforce the declared signature: fail on a wrong arity, a missing required
        // argument, an unknown name or a wrong type. Fill in optional defaults.
        let (positional, named) = self
            .signature
            .validate_args(&self.display, positional, named)
            .map_err(starlark::Error::new_other)?;

        let ctx = FnCallContext {
            pkg: extra.pkg,
            root: extra.root,
        };
        let fn_args = FnArgs { positional, named };

        let outcome = futures::executor::block_on(self.func.call(&ctx, fn_args))
            .map_err(starlark::Error::new_other)?;

        // A plugin function may declare targets and provider states. Everything is
        // checked before anything is merged, so a call adds all of its
        // declarations or none. Declarations go through the same checks and sinks
        // as the `target()` and `provider_state()` builtins, so a declared target
        // is the same as a hand-written one. Call-site provenance is captured once
        // and set on every declared target, so tools can trace each one back to
        // the `heph.<plugin>.<fn>(…)` call.
        let (value, mut declared, mut states) = outcome.into_parts();

        // Starlark does not check the `return_type` of a native function, so
        // validate the returned value here.
        self.signature
            .validate_return(&self.display, &value)
            .map_err(starlark::Error::new_other)?;

        // The function chooses the declaration order, often by walking a
        // `HashMap`. The order in the package reaches downstream def hashes, so
        // sort here.
        declared.sort_by(|a, b| a.name.cmp(&b.name));
        if let Some([a, _]) = declared
            .windows(2)
            .find(|w| matches!(w, [a, b] if a.name == b.name))
        {
            return Err(starlark::Error::new_other(anyhow::anyhow!(
                "{}: declared target {:?} more than once",
                self.display,
                a.name
            )));
        }
        // When one provider has two states, the last one applies. In a BUILD file,
        // the source order decides which is last. A function's declarations have
        // no stable order, so two runs on the same tree could configure the
        // package differently. Refuse them.
        states.sort_by(|a, b| a.provider.cmp(&b.provider));
        if let Some([a, _]) = states
            .windows(2)
            .find(|w| matches!(w, [a, b] if a.provider == b.provider))
        {
            return Err(starlark::Error::new_other(anyhow::anyhow!(
                "{}: declared provider_state for {:?} more than once",
                self.display,
                a.provider
            )));
        }

        let pkg = PkgBuf::from(extra.pkg);
        let targets = declared
            .into_iter()
            .map(|dt| -> anyhow::Result<_> {
                meta::check_param_refs(
                    &dt.name,
                    &dt.labels,
                    &dt.transitive,
                    !dt.params.is_empty(),
                )?;
                if !dt.params.is_empty() {
                    meta::check_deferrable_refs(&dt.name, &dt.driver, &dt.config, extra.kwargs)?;
                }
                validate_target_decl(&dt.name, &dt.labels)?;
                if let Some(k) = dt.config.keys().find(|k| is_target_reserved_key(k)) {
                    anyhow::bail!(
                        "target {:?}: `{k}` is a field of the declaration, not a driver option",
                        dt.name
                    );
                }
                let transitive = sandbox_from(dt.transitive, &pkg)
                    .with_context(|| format!("target {:?} transitive", dt.name))?;
                // The same check as for the keywords of `target()`.
                let meta = meta::check(
                    &dt.name,
                    extra.pkg,
                    meta::RawMeta {
                        doc: dt.doc,
                        params: dt.params,
                        attach: dt.attach,
                        endpoints: dt
                            .endpoints
                            .into_iter()
                            .map(|mut e| {
                                e.program = e.program.map(|p| meta::resolve_program(&p, extra.pkg));
                                e
                            })
                            .collect(),
                    },
                )?;
                Ok(OnTargetPayload {
                    name: dt.name,
                    driver: dt.driver,
                    labels: dt.labels,
                    transitive,
                    approval: dt.approval,
                    config: dt.config,
                    meta,
                    provenance: Vec::new(),
                    site: DeclSite::default(),
                })
            })
            .collect::<anyhow::Result<Vec<_>>>()
            .with_context(|| format!("{}: declared target", self.display))
            .map_err(starlark::Error::new_other)?;
        for ds in &states {
            validate_state_decl(&ds.provider)
                .with_context(|| format!("{}: declared provider_state", self.display))
                .map_err(starlark::Error::new_other)?;
        }

        if !targets.is_empty() {
            // As in `target()`, always capture the call site of a target that
            // takes the name of a check. `heph validate` reports it.
            let provenance = if extra.capture_provenance
                || targets
                    .iter()
                    .any(|t| CheckKind::from_name(&t.name).is_some())
            {
                capture_provenance(eval)
            } else {
                Vec::new()
            };
            let site = DeclSite::capture(eval, extra, CallArgs::Other);
            for mut t in targets {
                t.provenance = provenance.clone();
                t.site = site.clone();
                (extra.on_target)(t).map_err(starlark::Error::new_other)?;
            }
        }
        for ds in states {
            (extra.on_state)(OnStatePayload {
                provider: ds.provider,
                args: ds.args,
            })
            .map_err(starlark::Error::new_other)?;
        }

        Ok(rust_to_starlark(eval.heap(), &value))
    }
}

/// Convert a [`htvalue::Value`] into a Starlark value. The inverse of
/// [`starlark_to_rust`].
fn rust_to_starlark<'v>(heap: starlark::values::Heap<'v>, v: &htvalue::Value) -> Value<'v> {
    match v {
        htvalue::Value::Null() => Value::new_none(),
        htvalue::Value::String(s) => heap.alloc(s.as_str()),
        htvalue::Value::Template(t) => heap.alloc(t.text()),
        htvalue::Value::Bool(b) => Value::new_bool(*b),
        htvalue::Value::Int(i) => heap.alloc(*i),
        htvalue::Value::Uint(u) => heap.alloc(*u),
        htvalue::Value::Float(f) => heap.alloc(*f),
        htvalue::Value::List(l) => {
            heap.alloc(AllocList(l.iter().map(|e| rust_to_starlark(heap, e))))
        }
        htvalue::Value::Map(m) => heap
            .alloc(starlark::values::dict::AllocDict(m.iter().map(
                |(k, val)| (heap.alloc(k.as_str()), rust_to_starlark(heap, val)),
            ))),
    }
}

/// The `target()` arguments it consumes itself rather than passing to the
/// driver as config, besides the target's metadata.
const TARGET_DECL_KEYS: &[&str] = &["name", "driver", "labels", "transitive", "approval"];

/// Whether `key` is a `target()` argument and not a driver option: one of
/// [`TARGET_DECL_KEYS`], or one of [`META_KEYS`] (`doc`, `params`, `attach`,
/// `endpoints`). The metadata is carried beside the spec, so no driver receives
/// it. The engine refuses a driver that declares one of these keys.
///
/// [`META_KEYS`]: hplugin::provider::META_KEYS
fn is_target_reserved_key(key: &str) -> bool {
    TARGET_DECL_KEYS.contains(&key) || hplugin::provider::META_KEYS.contains(&key)
}

/// The check a provider_state must pass, whether a BUILD file wrote
/// `provider_state()` or a plugin function declared it.
fn validate_state_decl(provider: &str) -> anyhow::Result<()> {
    if provider.is_empty() {
        anyhow::bail!("provider_state: missing provider");
    }
    Ok(())
}

/// The checks a target must pass before it reaches the package, whether a
/// BUILD file wrote `target()` or a plugin function declared it.
fn validate_target_decl(name: &str, labels: &[String]) -> anyhow::Result<()> {
    // Check here so that the error names the BUILD file. The engine checks the
    // spec of every provider again, because a cdylib provider does not come here.
    hmodel::htaddr::check_name(name)?;
    // Reject a label outside the grammar here, so that the error names the BUILD
    // file and the target. No `label(...)` query could match such a label.
    for l in labels {
        hmodel::htlabel::validate(l).with_context(|| format!("target {name:?} labels"))?;
    }
    Ok(())
}

#[derive(Debug, Clone)]
pub(crate) struct OnTargetPayload {
    pub name: String,
    pub driver: String,
    pub labels: Vec<String>,
    pub transitive: Sandbox,
    pub approval: Approval,
    pub config: HashMap<String, htvalue::Value>,
    /// `doc`/`params`/`attach`/`endpoints`, checked. Returned beside the spec
    /// (`GetResponse.meta`) and never merged into it, so none of it reaches a
    /// hash. `None` when the target declares none of them.
    pub meta: Option<Arc<TargetMeta>>,
    /// Source call sites that produced this target (innermost `target()` call
    /// first). See [`hplugin::provider::ProvenanceFrame`].
    pub provenance: Vec<ProvenanceFrame>,
    /// Where it was declared, for the error that two different declarations of
    /// one name raise. [`diverging_fields`] ignores it.
    pub site: DeclSite,
}

/// The call that declared a target: the `target()` (or plugin function) call
/// and the matrix cell it ran in, if any. Every declaration captures it, because
/// it costs one span clone and no stack walk as in [`capture_provenance`]. It is
/// rendered only when an error names a duplicate.
#[derive(Debug, Clone, Default)]
pub(crate) struct DeclSite {
    pub span: Option<starlark::codemap::FileSpan>,
    pub cell: Option<Arc<str>>,
    /// The same call as the spec reports it ([`TargetSpec::source`]): the
    /// workspace-relative file and the span of the call. It also holds what
    /// evaluation knew of them ([`Evaluated`]): the digest of the file, and
    /// whether the call is a `target()` call (`args`). `None` for a call outside
    /// the workspace (one in a builtin module) or with no span. It is the
    /// innermost frame, so a macro's `target()` call points into the `.bzl`.
    ///
    /// [`TargetSpec::source`]: hplugin::provider::TargetSpec::source
    /// [`Evaluated`]: hplugin::provider::Evaluated
    pub source: Option<SpecSource>,
}

impl DeclSite {
    /// The declaring call: the call of the innermost frame, whose arguments are
    /// `args` (the `target()` builtin's own call, or a plugin function's).
    ///
    /// The user cannot fix a call inside a Starlark plugin's def. There, the
    /// site is the nearest frame outside the plugin's modules: the user's call
    /// of `heph.<plugin>.<fn>`, whose arguments are not those of `target()`.
    fn capture(eval: &Evaluator, extra: &PackageEval, args: CallArgs) -> Self {
        use crate::pluginbuildfile::scripted::is_module_name;
        let mut span = eval.call_stack_top_location();
        let mut args = args;
        if span.as_ref().is_some_and(|s| is_module_name(s.filename())) {
            // Skip the plugin's frames, and the frame where Rust called its def
            // (it has no location), to reach the user's call.
            if let Some(user) = (1..eval.call_stack_count())
                .filter_map(|n| eval.call_stack_nth_location(n))
                .find(|s| !is_module_name(s.filename()))
            {
                span = Some(user);
                args = CallArgs::Other;
            }
        }
        let source = span
            .as_ref()
            .and_then(|span| spec_source(extra, span, args));
        Self {
            span,
            cell: extra.cell.borrow().clone(),
            source,
        }
    }

    /// `p/BUILD:12 (cell go="1.23", race=True)`.
    pub(crate) fn render(&self, root: &Path) -> String {
        let mut out = render_span(root, self.span.as_ref());
        if let Some(cell) = &self.cell {
            out.push_str(" (cell ");
            out.push_str(cell);
            out.push(')');
        }
        out
    }
}

/// `span` as a [`SpecSource`]: its file relative to the workspace root (one
/// `Arc` per file, kept in [`Extra::source_file`]) and its start and end as
/// 1-based line:col. Columns count chars, as starlark does. It also holds what
/// this evaluation knows ([`Evaluated`]): `args`, and the digest of the text that
/// was evaluated (the span's own source, digested once per file).
/// `None` when the file is outside the workspace or not UTF-8.
fn spec_source(
    extra: &PackageEval,
    span: &starlark::codemap::FileSpan,
    args: CallArgs,
) -> Option<SpecSource> {
    let (file, content) = {
        let mut files = extra.source_file.borrow_mut();
        match files.get(span.filename()) {
            Some((rel, content)) => (Arc::clone(rel), *content),
            None => {
                // The span's file is a `str`, so the relative path is always
                // UTF-8.
                let Some(rel) = Path::new(span.filename())
                    .strip_prefix(extra.root)
                    .ok()
                    .and_then(Path::to_str)
                else {
                    tracing::debug!(
                        file = span.filename(),
                        root = %extra.root.display(),
                        "no declaration site: the file is not under the workspace root \
                         (outside it, or a root that is not UTF-8)"
                    );
                    return None;
                };
                let rel: Arc<str> = rel.into();
                let content = source_index::content_digest(span.file.source());
                files.insert(span.filename().to_owned(), (Arc::clone(&rel), content));
                (rel, content)
            }
        }
    };
    let rs = span.resolve_span();
    let one_based = |n: usize| u32::try_from(n).unwrap_or(u32::MAX - 1).saturating_add(1);
    SpecSource::checked(
        file,
        Span {
            start_line: one_based(rs.begin.line),
            start_col: one_based(rs.begin.column),
            end_line: one_based(rs.end.line),
            end_col: one_based(rs.end.column),
        },
    )
    .inspect_err(|why| tracing::debug!(file = span.filename(), %why, "no declaration site"))
    .ok()
    .map(|source| source.with_evaluated(Evaluated { content, args }))
}

/// `p/BUILD:12`: a span as errors name it, its file relative to the workspace
/// root and its line 1-based.
pub(crate) fn render_span(root: &Path, span: Option<&starlark::codemap::FileSpan>) -> String {
    match span {
        Some(span) => format!(
            "{}:{}",
            rel_display(root, Path::new(span.filename())),
            span.resolve_span().begin.line + 1
        ),
        None => "<unknown>".to_string(),
    }
}

/// The fields two declarations of one name differ in, as the user wrote them
/// (`driver`, `config.url`, `labels`, `transitive.deps`, `approval`, `doc`,
/// `params`, `attach`, `endpoints`). Empty when they are identical.
///
/// It compares the normalized fields that become the `TargetSpec`, never their
/// `Debug` or serde output: the map order of that output changes between runs, so
/// the same file could pass once and then fail. Provenance and site are not part
/// of a declaration. Floats compare by bits, so `-0.0` and `0.0` differ. An
/// omitted driver differs from the explicit default.
///
/// The payload, the sandbox and the approval are destructured without `..`, so a
/// new field on any of them fails to compile here until someone decides whether
/// it is part of a declaration. Tools, deps and env compare with their derived
/// `PartialEq`, which covers a new field by itself. Config values compare with
/// [`htvalue::Value::same`].
fn diverging_fields(a: &OnTargetPayload, b: &OnTargetPayload) -> Vec<String> {
    let OnTargetPayload {
        name: _,
        driver: driver_a,
        labels: labels_a,
        transitive: transitive_a,
        approval: approval_a,
        config: config_a,
        meta: meta_a,
        provenance: _,
        site: _,
    } = a;
    let OnTargetPayload {
        name: _,
        driver: driver_b,
        labels: labels_b,
        transitive: transitive_b,
        approval: approval_b,
        config: config_b,
        meta: meta_b,
        provenance: _,
        site: _,
    } = b;
    let mut out = Vec::new();
    if driver_a != driver_b {
        out.push("driver".to_string());
    }
    let mut keys: Vec<&String> = config_a.keys().chain(config_b.keys()).collect();
    keys.sort_unstable();
    keys.dedup();
    for k in keys {
        let same = match (config_a.get(k), config_b.get(k)) {
            (Some(x), Some(y)) => x.same(y),
            (Some(_), None) | (None, Some(_)) | (None, None) => false,
        };
        if !same {
            out.push(format!("config.{k}"));
        }
    }
    if labels_a != labels_b {
        out.push("labels".to_string());
    }
    let SandboxParts {
        tools: tools_a,
        deps: deps_a,
        env: env_a,
    } = transitive_a.parts();
    let SandboxParts {
        tools: tools_b,
        deps: deps_b,
        env: env_b,
    } = transitive_b.parts();
    if tools_a != tools_b {
        out.push("transitive.tools".to_string());
    }
    if deps_a != deps_b {
        out.push("transitive.deps".to_string());
    }
    if env_a != env_b {
        out.push("transitive.env".to_string());
    }
    let Approval {
        required: required_a,
        notice: notice_a,
    } = approval_a;
    let Approval {
        required: required_b,
        notice: notice_b,
    } = approval_b;
    if required_a != required_b || notice_a != notice_b {
        out.push("approval".to_string());
    }
    // The metadata is part of a declaration, although it never reaches the spec.
    // Otherwise, for two declarations with different docs, the doc that a client
    // shows would depend on which declaration was kept.
    let empty = TargetMeta::default();
    let TargetMeta {
        doc: doc_a,
        params: params_a,
        attach: attach_a,
        endpoints: endpoints_a,
        listed_args: _,
    } = meta_a.as_deref().unwrap_or(&empty);
    let TargetMeta {
        doc: doc_b,
        params: params_b,
        attach: attach_b,
        endpoints: endpoints_b,
        listed_args: _,
    } = meta_b.as_deref().unwrap_or(&empty);
    if doc_a != doc_b {
        out.push("doc".to_string());
    }
    if params_a != params_b {
        out.push("params".to_string());
    }
    if attach_a != attach_b {
        out.push("attach".to_string());
    }
    if endpoints_a != endpoints_b {
        out.push("endpoints".to_string());
    }
    out
}

/// Parse a BUILD-file `approval` value into an [`Approval`]. Two spellings:
/// - `approval = True` / `False`: only the required flag, no notice.
/// - `approval = {"required": True, "notice": ["name", ...]}`: the explicit form.
///   `required` defaults to `False` and `notice` to `[]`. An unknown key is an
///   error, because a typo would otherwise turn the approval off silently.
fn approval_from(v: htvalue::Value) -> anyhow::Result<Approval> {
    match v {
        htvalue::Value::Null() => Ok(Approval::default()),
        htvalue::Value::Bool(required) => Ok(Approval {
            required,
            notice: vec![],
        }),
        htvalue::Value::Map(mut m) => {
            let required = match m.remove("required") {
                Some(htvalue::Value::Bool(b)) => b,
                None => false,
                Some(other) => {
                    anyhow::bail!("approval `required` must be a bool, got {other:?}")
                }
            };
            let notice = match m.remove("notice") {
                Some(v) => parse_strings(&v).with_context(|| "approval `notice`")?,
                None => vec![],
            };
            if !m.is_empty() {
                let mut keys: Vec<String> = m.into_keys().collect();
                keys.sort_unstable();
                return Err(anyhow::Error::new(hplugin::htspec::UnknownOptions {
                    keys,
                    known: &["required", "notice"],
                })
                .context("approval"));
            }
            Ok(Approval { required, notice })
        }
        other => anyhow::bail!("approval must be a bool or map, got {other:?}"),
    }
}

/// A parsed `{group: [dep]}` attribute, ordered by group name.
///
/// `parse_map_string_strings` returns a `HashMap`, whose iteration order is
/// random per instance. Two parses of the same BUILD file give different orders,
/// even in one process. Everything built below reaches a dependent's def hash
/// (dep and tool ids become `Input::origin_id`), so it must come from the
/// content and never from the order of the map.
fn sorted_groups(m: &HashMap<String, Vec<String>>) -> Vec<(&String, &Vec<String>)> {
    let mut groups: Vec<(&String, &Vec<String>)> = m.iter().collect();
    groups.sort_by(|a, b| a.0.cmp(b.0));
    groups
}

/// The keys [`sandbox_from`] accepts. Any other key is refused before parsing
/// starts, so the parser cannot accept a key that is missing here. A test checks
/// that [`transitive_ty`] names the same keys.
const SANDBOX_KEYS: &[&str] = &["deps", "env", "tools", "pass_env", "runtime_pass_env"];

/// Parse a BUILD-file `sandbox`/`transitive` value, already converted to
/// `htvalue`, into a [`Sandbox`]. It is a free function because `Sandbox` belongs
/// to another crate, which rules out an inherent `impl`.
fn sandbox_from(m: htvalue::Value, pkg: &PkgBuf) -> anyhow::Result<Sandbox> {
    let m = match m {
        htvalue::Value::Map(m) => m,
        htvalue::Value::Null() => {
            return Ok(Default::default());
        }
        _ => anyhow::bail!("Expected map, got {:?}", m),
    };

    let mut m: HashMap<&str, &htvalue::Value> = m.iter().map(|(k, v)| (k.as_str(), v)).collect();
    let mut unknown_keys: Vec<String> = m
        .keys()
        .filter(|k| !SANDBOX_KEYS.contains(k))
        .map(|k| (*k).to_owned())
        .collect();
    if !unknown_keys.is_empty() {
        unknown_keys.sort_unstable();
        anyhow::bail!(hplugin::htspec::UnknownOptions {
            keys: unknown_keys,
            known: SANDBOX_KEYS,
        })
    }

    let mut sandbox = Sandbox::default();

    if let Some(v) = m.remove("deps") {
        let parsed = parse_map_string_strings(v).with_context(|| "parse `deps`")?;
        for (k, ss) in sorted_groups(&parsed) {
            for (i, s) in ss.iter().enumerate() {
                sandbox.push_dep(Dep {
                    r#ref: TargetAddr::parse(s, pkg).with_context(|| "parse `deps`")?,
                    mode: Mode::None,
                    group: k.to_string(),
                    runtime: true,
                    hash: true,
                    id: format!("dep|{}|{}", k, i),
                });
            }
        }
    }

    if let Some(v) = m.remove("env") {
        sandbox.env = parse_map_string_string(v)
            .with_context(|| "parse `env`")?
            .into_iter()
            .map(|(k, v)| {
                (
                    k,
                    Env {
                        value: EnvValue::Literal(v),
                        hash: true,
                        append: false,
                        append_prefix: "".to_string(),
                    },
                )
            })
            .collect::<HashMap<_, _>>();
    }

    if let Some(v) = m.remove("tools") {
        let parsed = parse_map_string_strings(v).with_context(|| "parse `tools`")?;
        for (k, ss) in sorted_groups(&parsed) {
            for (i, s) in ss.iter().enumerate() {
                sandbox.push_tool(Tool {
                    r#ref: TargetAddr::parse(s, pkg).with_context(|| "parse `tools`")?,
                    group: k.to_string(),
                    hash: true,
                    id: format!("tool|{}|{}", k, i),
                });
            }
        }
    }

    if let Some(v) = m.remove("pass_env") {
        for name in parse_strings(v).with_context(|| "parse `pass_env`")? {
            sandbox.env.insert(
                name,
                Env {
                    value: EnvValue::Pass,
                    hash: true,
                    append: false,
                    append_prefix: "".to_string(),
                },
            );
        }
    }

    if let Some(v) = m.remove("runtime_pass_env") {
        for name in parse_strings(v).with_context(|| "parse `runtime_pass_env`")? {
            sandbox.env.insert(
                name,
                Env {
                    value: EnvValue::Pass,
                    hash: false,
                    append: false,
                    append_prefix: "".to_string(),
                },
            );
        }
    }

    if !m.is_empty() {
        // A key in `SANDBOX_KEYS` that no branch above consumed.
        let unhandled: Vec<&str> = m.into_keys().collect();
        anyhow::bail!("listed sandbox entries not handled: {:?}", unhandled)
    }

    Ok(sandbox)
}

#[derive(Debug, Clone)]
pub(crate) struct OnStatePayload {
    pub provider: String,
    pub args: HashMap<String, htvalue::Value>,
}

#[derive(Debug)]
pub(crate) struct RunResult {
    /// Private, so that nothing can change it after `name_index` is built from
    /// it. Read it through [`Self::targets`] or [`Self::target`].
    targets: Vec<OnTargetPayload>,
    pub states: Vec<OnStatePayload>,
    /// Frozen Starlark module for this BUILD file. Exposes top-level symbols so that
    /// other BUILD files can import them via `load("//pkg", "sym")`. Empty when the
    /// package has no BUILD file matching the configured patterns.
    pub module: FrozenModule,
    /// Whether a BUILD file was evaluated: false only for a package whose
    /// directory is missing, is outside the workspace or holds no matching file.
    /// Only a package with a BUILD file gets the check targets.
    pub has_build_file: bool,
    /// Indices into `targets`, sorted by name and, for equal names, by
    /// index. Built on the first [`Self::target`] call, because a result that is
    /// only listed, or that covers one file of a package, does not need it.
    name_index: OnceLock<Box<[usize]>>,
}

impl RunResult {
    /// The result of evaluating one or more BUILD files.
    fn new(
        targets: Vec<OnTargetPayload>,
        states: Vec<OnStatePayload>,
        module: FrozenModule,
    ) -> Self {
        Self {
            targets,
            states,
            module,
            has_build_file: true,
            name_index: OnceLock::new(),
        }
    }

    /// Every target the evaluation declared, in declaration order.
    pub(crate) fn targets(&self) -> &[OnTargetPayload] {
        &self.targets
    }

    /// The first target in `targets` named `name`, as a linear scan would find
    /// it. Costs `O(log T)` after the index is built.
    pub(crate) fn target(&self, name: &str) -> Option<&OnTargetPayload> {
        let index = self.name_index.get_or_init(|| {
            let mut index: Box<[usize]> = (0..self.targets.len()).collect();
            // Stable, so equal names keep their index order and the lowest
            // index comes first.
            index.sort_by_key(|&i| self.targets.get(i).map(|t| t.name.as_str()));
            index
        });
        let at =
            index.partition_point(|&i| self.targets.get(i).is_some_and(|t| t.name.as_str() < name));
        index
            .get(at)
            .and_then(|&i| self.targets.get(i))
            .filter(|t| t.name == name)
    }
}

fn empty_run_result() -> anyhow::Result<RunResult> {
    let module = Module::with_temp_heap(|m| m.freeze()).map_err(anyhow::Error::from)?;
    Ok(RunResult {
        has_build_file: false,
        ..RunResult::new(vec![], vec![], module)
    })
}

/// Merge the results of a package's BUILD files, in file order, into one result
/// for the package. Two different declarations of one name fail, and the error
/// names both sites and the fields that differ. Of identical declarations, the
/// first is kept at its position, so the target order is stable.
fn merge_pkg_results(
    root: &Path,
    pkg: &str,
    parts: &[Arc<RunResult>],
) -> anyhow::Result<RunResult> {
    let declared: usize = parts.iter().map(|p| p.targets.len()).sum();
    let mut targets: Vec<OnTargetPayload> = Vec::with_capacity(declared);
    let mut states = vec![];
    let mut seen: HashMap<&str, usize> = HashMap::with_capacity(declared);
    for part in parts {
        for t in &part.targets {
            let Some(&first) = seen.get(t.name.as_str()) else {
                seen.insert(t.name.as_str(), targets.len());
                targets.push(t.clone());
                continue;
            };
            let Some(kept) = targets.get(first) else {
                continue;
            };
            let fields = diverging_fields(kept, t);
            if !fields.is_empty() {
                anyhow::bail!(
                    "{} is declared twice with different configs: {} and {}. They differ in {}. \
                     If both come from a matrix cell, put the cell's axis values in the target \
                     name; otherwise remove one declaration, or make them identical",
                    htaddr::Addr::new(PkgBuf::from(pkg), t.name.clone(), Default::default())
                        .format(),
                    kept.site.render(root),
                    t.site.render(root),
                    fields.join(", "),
                );
            }
        }
        states.extend(part.states.iter().cloned());
    }
    let frozen = Module::with_temp_heap(|module| -> anyhow::Result<FrozenModule> {
        // Re-export every public symbol of each frozen part, so that
        // `load("//pkg", sym)` sees the symbols of the whole package.
        // `import_public_symbols` does not work, because it imports them *private*
        // (not re-exported). The safe `owned_value` ties the value to a borrow of
        // `module`, which would block the later freeze. So make this module's heap
        // reference the part's heap, and take the owned `FrozenValue` directly.
        for part in parts {
            module
                .frozen_heap()
                .add_reference(part.module.frozen_heap());
            for name in part.module.names() {
                let name_str = name.as_str();
                if !is_exported(name_str) {
                    continue;
                }
                if let Some(owned) = part.module.get_option(name_str)? {
                    // SAFETY: the part's frozen heap is referenced into `module`'s
                    // frozen heap just above, so the value stays alive for the
                    // module's lifetime (and the resulting frozen module's).
                    let frozen_value = unsafe { owned.unchecked_frozen_value() };
                    module.set(name_str, frozen_value.to_value());
                }
            }
        }
        module.freeze().map_err(anyhow::Error::from)
    })?;
    Ok(RunResult::new(targets, states, frozen))
}

/// What is being evaluated: a package's BUILD file (and the files it loads), or
/// the top level of a Starlark plugin's module. Every builtin that needs a
/// package reads it through [`package_of`]. A plugin's top level has no package,
/// so there each of them fails with "call this inside a def".
#[derive(ProvidesStaticType)]
pub(crate) enum Extra<'a> {
    Package(PackageEval<'a>),
    /// The top level of the modules of plugin `plugin`. It only defines things
    /// and calls nothing of the host. A def it defines runs later in a caller's
    /// evaluator, whose extra is that caller's [`Extra::Package`].
    PluginTop {
        plugin: &'a str,
    },
}

/// A package evaluation's context ([`Extra::Package`]).
pub(crate) struct PackageEval<'a> {
    pub pkg: &'a str,
    pub root: &'a Path,
    /// The plugin functions the globals were built from. The first call of a
    /// Starlark plugin builds that plugin's globals from them.
    pub registry: &'a FunctionRegistry,
    /// Stops a Starlark plugin's evaluation that a call started.
    pub cancel: &'a CancelCheck,
    /// The current cell while a `heph.core.matrix()` cell function runs
    /// (`go="1.23", race=True`), else `None`. What the cell declares records it,
    /// for the error about duplicate declarations. It also serves to refuse a
    /// nested matrix.
    pub cell: std::cell::RefCell<Option<Arc<str>>>,
    pub on_state: Box<dyn Fn(OnStatePayload) -> anyhow::Result<()>>,
    pub on_target: Box<dyn Fn(OnTargetPayload) -> anyhow::Result<()>>,
    /// Every package in the workspace, **sorted**: each directory with a matching
    /// BUILD file, plus its ancestors, without the subtrees that `fs.skip`
    /// excludes. `heph.core.packages()` returns it. It comes from a shared
    /// [`PackageList`], so the tree is walked once for all calls. Every caller
    /// gets the same order, which matters because the order reaches the def hash.
    pub list_packages: Box<dyn Fn() -> anyhow::Result<Arc<Vec<String>>>>,
    /// Capture the source call stack of each target. Off in a normal build, which
    /// does not need it and would pay for a walk of `eval.call_stack()` per
    /// `target()` call. On only for the LSP, which uses it to map a source
    /// position to the targets that a symbol produced.
    pub capture_provenance: bool,
    /// Each file that holds a declaration, keyed by the name its span gives it.
    /// The value is the file's workspace-relative path and the digest of the text
    /// evaluated, which [`DeclSite::source`] refers to. All targets of a file
    /// share it, so the file is digested once and not once per target. One
    /// evaluation sees few files. It is an `FxHashMap` because every declaration
    /// hashes the absolute path of its file.
    pub source_file: std::cell::RefCell<rustc_hash::FxHashMap<String, SourceFile>>,
    /// The `Kwargs` and the deferrable fields of the registered drivers. With
    /// them, the `target()` call itself refuses a `${param:…}` in a driver option
    /// that takes no deferred value.
    pub kwargs: &'a crate::pluginbuildfile::types::DriverKwargs,
}

/// A file that holds declarations ([`Extra::source_file`]): its
/// workspace-relative path and the digest of the text evaluated.
type SourceFile = (Arc<str>, [u8; 16]);

/// A value that [`starlark_to_rust`] refuses.
#[derive(Debug)]
pub(crate) struct Refused {
    /// Which part of the value it is about, as written after the name of the
    /// value: `.PORT[3]`. Empty for the value itself.
    path: String,
    why: anyhow::Error,
}

impl Refused {
    /// The same refusal, for the value that holds this one at `step`.
    fn inside(mut self, step: &str) -> Self {
        self.path.insert_str(0, step);
        self
    }

    /// The error, with the place that `place` makes from the path as context.
    fn at(self, place: impl FnOnce(&str) -> String) -> anyhow::Error {
        self.why.context(place(&self.path))
    }
}

impl From<anyhow::Error> for Refused {
    fn from(why: anyhow::Error) -> Self {
        let path = String::new();
        Self { path, why }
    }
}

/// The step to the value of `key`: `.key`, or `["a key"]` for one that isn't an
/// identifier.
fn key_step(key: &str) -> String {
    let part = |c: char| c == '_' || c.is_ascii_alphanumeric();
    if key.chars().all(part) && !key.is_empty() && !key.starts_with(|c: char| c.is_ascii_digit()) {
        format!(".{key}")
    } else {
        format!("[{key:?}]")
    }
}

/// [`starlark_to_rust`] for the value of the argument `name`. An error says
/// which part of the value is wrong, as `` `name.key[3]` ``.
fn starlark_field(name: &str, v: &Value) -> anyhow::Result<htvalue::Value> {
    starlark_to_rust(v).map_err(|refused| refused.at(|path| format!("`{name}{path}`")))
}

/// Convert a Starlark value into a [`htvalue::Value`].
///
/// A value of an unsupported type (not str/bool/int/float/list/dict) is a mistake
/// in the BUILD file, for example a namespace or a native function where a plain
/// value is expected. This must return an error and never panic, because it also
/// runs inside the LSP, which must survive a malformed BUILD file.
pub(crate) fn starlark_to_rust(v: &Value) -> Result<htvalue::Value, Refused> {
    if v.is_none() {
        return Ok(htvalue::Value::Null());
    }

    if let Some(s) = v.unpack_str() {
        return Ok(htvalue::Value::String(s.to_string()));
    }

    if let Some(b) = v.unpack_bool() {
        return Ok(htvalue::Value::Bool(b));
    }

    // An error means an int that does not fit. `None` means not an int.
    match i64::unpack_value(*v) {
        Ok(Some(i)) => return Ok(htvalue::Value::Int(i)),
        Ok(None) => {}
        Err(_over_i64) => {
            return match u64::unpack_value(*v) {
                Ok(Some(u)) => Ok(htvalue::Value::Uint(u)),
                Ok(None) | Err(_) => Err(over_64_bits(v).into()),
            };
        }
    }

    if let Ok(Some(UnpackFloat(f))) = UnpackFloat::unpack_value(*v) {
        return Ok(htvalue::Value::Float(f));
    }

    if let Some(l) = ListRef::from_value(*v) {
        return Ok(htvalue::Value::List(
            l.content()
                .iter()
                .enumerate()
                .map(|(i, v)| starlark_to_rust(v).map_err(|e| e.inside(&format!("[{i}]"))))
                .collect::<Result<_, Refused>>()?,
        ));
    }

    if let Some(d) = DictRef::from_value(*v) {
        // Refuse a key that is not a string. Dropping it would turn `{1: 4}` into
        // `{}`, which every consumer reads as an option that is not set.
        let map = d
            .iter()
            .map(|(k, val)| {
                let Some(k) = k.unpack_str() else {
                    return Err(Refused::from(anyhow::anyhow!(
                        "dict key {} is a {}; config dict keys must be strings",
                        k,
                        k.get_type()
                    )));
                };
                let val = starlark_to_rust(&val).map_err(|e| e.inside(&key_step(k)))?;
                Ok((k.to_string(), val))
            })
            .collect::<Result<_, Refused>>()?;
        return Ok(htvalue::Value::Map(map));
    }

    Err(Refused::from(anyhow::anyhow!(
        "unsupported starlark value type: {} (expected None/str/bool/int/float/list/dict)",
        v.get_type()
    )))
}

/// The error for a whole number that no [`htvalue::Value`] can hold. A float
/// would round it to a different number than the one written.
fn over_64_bits(v: &Value) -> anyhow::Error {
    /// The most characters of the number the message repeats.
    const SHOWN: usize = 40;
    let number = v.to_string();
    let range = format!(
        "a whole number is at least {} and at most {}",
        i64::MIN,
        u64::MAX
    );
    if number.chars().count() > SHOWN {
        let start: String = number.chars().take(SHOWN).collect();
        return anyhow::anyhow!("{start}… does not fit 64 bits: {range}. Write it as text");
    }
    anyhow::anyhow!("{number} does not fit 64 bits: {range}. Write it as text: \"{number}\"")
}

/// Returns `path` prefixed with the current package and lexically normalized
/// (e.g. `"./src/main.rs"` from pkg `"foo/bar"` becomes `"foo/bar/src/main.rs"`).
/// If `abs` is true, returns `path` unchanged. At the workspace root the package
/// prefix is empty, but the path is still normalized. Fails when a `..` segment
/// would leave the workspace root.
fn resolve_fs_path(eval: &Evaluator, path: &str, abs: bool) -> anyhow::Result<String> {
    resolve_fs_path_with(eval, path, abs, |pkg| std::borrow::Cow::Borrowed(pkg))
}

/// [`resolve_fs_path`] for a glob `pattern`. Only the user's part is a pattern,
/// so [`hbuiltins::pluginfs::escape_fs_literal`] escapes the package. Without
/// this, `glob("*.ts")` in package `app/[slug]` reads `[slug]` as a character
/// class and stages nothing. A package without glob characters does not change.
fn resolve_fs_glob(eval: &Evaluator, pattern: &str, abs: bool) -> anyhow::Result<String> {
    resolve_fs_path_with(eval, pattern, abs, |pkg| {
        std::borrow::Cow::Owned(hbuiltins::pluginfs::escape_fs_literal(pkg))
    })
}

fn resolve_fs_path_with(
    eval: &Evaluator,
    path: &str,
    abs: bool,
    pkg_prefix: impl for<'p> Fn(&'p str) -> std::borrow::Cow<'p, str>,
) -> anyhow::Result<String> {
    if abs {
        return Ok(path.to_string());
    }
    let extra = package_of(eval, "a package-relative path").map_err(StarlarkError::into_anyhow)?;
    // `..` removes whole components and escaping never adds a `/`, so an escaped
    // package joins exactly as the literal one does.
    hmodel::htpkg::join_rel_checked(&pkg_prefix(extra.pkg), path)
        .with_context(|| format!("resolving fs path {path:?} in package {}", extra.pkg))
}

/// Copy the Starlark call stack at the moment `target()` runs into a chain of
/// [`ProvenanceFrame`]s. The innermost frame is the `target()` call site. The
/// outer frames are the macro call sites that led there. Frames without a source
/// location (native calls) are dropped. Lines and columns are converted from
/// starlark's 0-based positions to 1-based.
fn capture_provenance(eval: &Evaluator) -> Vec<ProvenanceFrame> {
    eval.call_stack()
        .frames
        .iter()
        .filter_map(|frame| {
            let span = frame.location.as_ref()?;
            let rs = span.resolve_span();
            Some(ProvenanceFrame {
                fn_name: frame.name.clone(),
                file: span.filename().to_string(),
                line_start: rs.begin.line as u32 + 1,
                col_start: rs.begin.column as u32 + 1,
                line_end: rs.end.line as u32 + 1,
                col_end: rs.end.column as u32 + 1,
            })
        })
        .collect()
}

/// `string | list[string]`: what `parse_strings` accepts, and what a driver
/// spec accepts for a `Vec<String>`.
fn strs() -> ParamType {
    <Vec<String> as hplugin::htspec::FromSpecValue>::spec_param_type()
}

/// The type of the `transitive` value, with the keys that [`sandbox_from`] accepts:
/// `deps`/`tools` through `parse_map_string_strings` (a bare address, a list, or
/// a `{group: addr | [addr]}` map), `env` through `parse_map_string_string`, and
/// the two pass-through lists through `parse_strings`. Any other key is refused.
fn transitive_ty() -> ParamType {
    let groups = || ParamType::union(vec![strs(), ParamType::map(strs())]);
    ParamType::strukt(vec![
        ("deps", groups()),
        ("tools", groups()),
        ("env", ParamType::map(ParamType::String)),
        ("pass_env", strs()),
        ("runtime_pass_env", strs()),
    ])
}

/// The driver-independent keyword arguments the `target()` builtin always
/// accepts, for BUILD-file LSP completion. Keep it in step with the `target()`
/// builtin below. The LSP adds the config arguments of the driver from the
/// driver's own schema. `resources` is one of those, not a field of `target()`: a
/// driver whose schema derives from `Spec` lists it. If it were listed here, the
/// LSP would also offer it for drivers that refuse it.
pub(crate) fn target_base_fields() -> Vec<hplugin::driver::DriverField> {
    use hplugin::driver::DriverField;
    let f = |name: &str, ty: ParamType, doc: &str, required: bool| DriverField {
        name: name.to_string(),
        ty,
        doc: doc.to_string(),
        required,
        deferred: false,
    };
    vec![
        f("name", ParamType::String, "Target name (required).", true),
        f(
            "driver",
            ParamType::String,
            "Driver that builds this target; falls back to the provider's `defaultDriver`.",
            false,
        ),
        f(
            "labels",
            ParamType::union(vec![ParamType::String, ParamType::list(ParamType::String)]),
            "Labels for querying/filtering this target.",
            false,
        ),
        f(
            "transitive",
            transitive_ty(),
            "Sandbox applied transitively: `deps` and `tools` (an address, a list of them, or a \
             `{group: [addr, …]}` map), `env` (map[string]), and `pass_env`/`runtime_pass_env` \
             (a variable name or a list of them). Refused on an entrypoint, which nothing can \
             depend on.",
            false,
        ),
        f(
            "approval",
            ParamType::union(vec![
                ParamType::Bool,
                ParamType::strukt(vec![("required", ParamType::Bool), ("notice", strs())]),
            ]),
            "Require explicit approval before executing: `True`, or `{required, notice}` where \
             `notice` lists input groups shown to the user. Refused on an entrypoint, which runs \
             without asking: gate a target it depends on.",
            false,
        ),
        // The metadata keywords. None of them reaches the driver or any hash.
        // `heph.core.param()` and `heph.core.attach(...)` values have no
        // `ParamType`, so the shape of its arguments describes each one.
        f(
            "doc",
            ParamType::String,
            "What the target is for, as a docstring: a title line, a blank line, a body. \
             Shown by editors and `heph inspect file`; never reaches a hash.",
            false,
        ),
        f(
            "params",
            ParamType::map(ParamType::strukt(vec![("default", ParamType::String)])),
            "The address args the target takes, name to `heph.core.param()` (required) or \
             `heph.core.param(default = \"…\")`. `${param:<name>}` in a driver option is the \
             value. A target with a required param is a family: no selection runs it.",
            false,
        ),
        f(
            "attach",
            ParamType::list(ParamType::union(vec![
                ParamType::String,
                ParamType::strukt(vec![
                    ("files", ParamType::union(vec![ParamType::String, strs()])),
                    ("pattern", ParamType::String),
                    ("bind", ParamType::map(ParamType::String)),
                    ("line", ParamType::Int),
                ]),
            ])),
            "The source files the target belongs to: package-relative globs, or \
             `heph.core.attach(files, pattern = …, bind = {…}, line = N)`.",
            false,
        ),
        f(
            "endpoints",
            ParamType::map(ParamType::strukt(vec![
                ("protocol", ParamType::String),
                ("port", ParamType::Int),
                ("program", ParamType::String),
            ])),
            "What the target serves for a client to connect to (a debugger), name to \
             `heph.core.endpoint(protocol = …, port = N, program = …)`. `${endpoint:<name>}` \
             in a driver option is `127.0.0.1:<port>`, the port `--endpoint <name>=P` names \
             or the default.",
            false,
        ),
    ]
}

#[starlark_module]
fn starlark_module(builder: &mut GlobalsBuilder) {
    /// Declare a build target.
    ///
    /// `name` is required. `driver` selects which driver builds the target. When
    /// it is omitted, the provider's `defaultDriver` applies. `labels` and
    /// `transitive` (sandbox `deps`/`tools`/`env`) are recognized. So are `doc`,
    /// `params`, `attach` and `endpoints`, the target's metadata, which no driver
    /// receives. Every other keyword argument becomes driver-specific config.
    /// Returns the target's `//pkg:name` address.
    ///
    /// The builtin drivers that run something read the config key `resources`:
    /// what the target reserves from the engine's pools while it runs, e.g.
    /// `resources = {"cpu": 2, "memory": "4G"}` (default: 1 cpu). It is driver
    /// config, not a keyword of `target()`: it reaches the driver unchanged and
    /// never reaches a hash. See `docs/RESOURCES.md`.
    fn target<'v>(
        eval: &mut Evaluator<'v, '_, '_>,
        args: &Arguments<'v, '_>,
    ) -> starlark::Result<String> {
        args.no_positional_args(eval.heap())?;
        let extra = package_of(eval, "target()")?;

        let m = args.names_map()?;

        let mut name = String::new();
        let mut driver = String::new();
        let mut labels: Vec<String> = vec![];
        let mut transitive: Sandbox = Default::default();
        let mut approval: Approval = Default::default();
        let mut transitive_raw = htvalue::Value::Null();
        // Parsed once the name is known, so every error names the target.
        let mut meta_values: [Option<Value>; 4] = [None; 4];
        let mut config: HashMap<String, htvalue::Value> = HashMap::with_capacity(m.len());
        for (key, value) in m.iter() {
            match key.as_str() {
                "name" => {
                    // Without this check, a name that is not a string would be
                    // reported as an empty name.
                    let Some(s) = value.unpack_str() else {
                        return Err(starlark::Error::new_other(anyhow::anyhow!(
                            "target() `name` must be a string, not {} `{value}`",
                            value.get_type()
                        )));
                    };
                    name = s.to_string();
                }
                "driver" => {
                    if let Some(s) = value.unpack_str() {
                        driver = s.to_string();
                    }
                }
                "labels" => {
                    // `None` means that the field is omitted, as
                    // `heph.types.Labels` promises. A wrapper can then pass its
                    // own `labels = None` on.
                    if value.is_none() {
                        labels = vec![];
                    } else if let Some(s) = value.unpack_str() {
                        labels = vec![s.to_string()];
                    } else {
                        labels = UnpackList::<String>::unpack_value_err(*value)
                            .map_err(|e| anyhow::anyhow!("{e}"))?
                            .items;
                    }
                }
                "transitive" => {
                    // Parsed after the loop, because `params` decides whether a
                    // `${param:…}` in it is refused, and `params` may come later.
                    transitive_raw = starlark_field("transitive", value)?;
                }
                "approval" => {
                    let value = starlark_field("approval", value)?;
                    approval = approval_from(value).with_context(|| "approval")?;
                }
                "doc" => meta_values[0] = Some(*value),
                "params" => meta_values[1] = Some(*value),
                "attach" => meta_values[2] = Some(*value),
                "endpoints" => meta_values[3] = Some(*value),
                key => {
                    let value = starlark_field(key, value)?;
                    config.insert(key.to_string(), value);
                }
            }
        }

        let raw_meta = meta::RawMeta::from_values(meta_values, extra.pkg)
            .with_context(|| format!("target {name:?}"))
            .map_err(starlark::Error::new_other)?;
        meta::check_param_refs(&name, &labels, &transitive_raw, !raw_meta.params.is_empty())
            .map_err(starlark::Error::new_other)?;
        if !raw_meta.params.is_empty() {
            meta::check_deferrable_refs(&name, &driver, &config, extra.kwargs)
                .map_err(starlark::Error::new_other)?;
        }
        validate_target_decl(&name, &labels).map_err(starlark::Error::new_other)?;
        if !matches!(transitive_raw, htvalue::Value::Null()) {
            transitive = sandbox_from(transitive_raw, &PkgBuf::from(extra.pkg))
                .with_context(|| "transitive")?;
        }
        let meta = meta::check(&name, extra.pkg, raw_meta).map_err(starlark::Error::new_other)?;
        // An empty driver is allowed here: the provider resolves it against the
        // configured `defaultDriver` (and errors if neither is set).

        let provenance = if extra.capture_provenance || CheckKind::from_name(&name).is_some() {
            // A target with the name of a check replaces that check, and
            // `heph validate` reports where the target is declared. This is rare,
            // so the stack walk is acceptable.
            capture_provenance(eval)
        } else {
            Vec::new()
        };

        let p = OnTargetPayload {
            name: name.clone(),
            driver,
            labels,
            transitive,
            approval,
            config,
            meta,
            provenance,
            site: DeclSite::capture(eval, extra, CallArgs::Options),
        };

        (extra.on_target)(p)?;

        Ok(htaddr::Addr::new(PkgBuf::from(extra.pkg), name, Default::default()).format())
    }

    /// Reference a single file as a dependency address. Resolved relative to the
    /// current package unless `abs = True`. Returns an `fs` provider address.
    fn file<'v>(
        eval: &mut Evaluator<'v, '_, '_>,
        path: &str,
        #[starlark(require = named, default = false)] abs: bool,
    ) -> starlark::Result<String> {
        not_at_plugin_top(eval, "file()")?;
        let resolved = resolve_fs_path(eval, path, abs)?;
        Ok(hbuiltins::pluginfs::file_addr(&resolved).format())
    }

    /// Reference files matching a glob `pattern` (with optional `exclude`) as a
    /// dependency address. Package-relative unless `abs = True`. Returns an `fs`
    /// provider address.
    ///
    /// `exclude` resolves exactly like `pattern`, because the fs driver matches
    /// both against paths from the workspace root. An `exclude` that was not
    /// resolved would silently exclude nothing.
    fn glob<'v>(
        eval: &mut Evaluator<'v, '_, '_>,
        pattern: &str,
        exclude: Option<Value<'v>>,
        #[starlark(require = named, default = false)] abs: bool,
    ) -> starlark::Result<String> {
        not_at_plugin_top(eval, "glob()")?;
        let resolved = resolve_fs_glob(eval, pattern, abs)?;
        let excludes: Vec<String> = match exclude {
            Some(v) => {
                if let Some(s) = v.unpack_str() {
                    vec![s.to_string()]
                } else {
                    UnpackList::<String>::unpack_value_err(v)
                        .map_err(|e| anyhow::anyhow!("{e}"))?
                        .items
                }
            }
            None => vec![],
        };
        let excludes = excludes
            .iter()
            .map(|e| resolve_fs_glob(eval, e, abs))
            .collect::<anyhow::Result<Vec<String>>>()?;
        let excludes_ref: Vec<&str> = excludes.iter().map(String::as_str).collect();
        Ok(hbuiltins::pluginfs::glob_addr(&resolved, &excludes_ref).format())
    }

    /// Reference every target matching a query `expr` as a dependency address.
    /// Uses the heph query language (the same one `heph run -e` accepts):
    /// `&&`, `||`, `!`, parentheses, the `label()`/`tree_output()` functions,
    /// and `//pkg` / `//pkg/...` / `//pkg:name` patterns. Relative patterns
    /// (`./x`, `..`, `.`) resolve against the current package. Returns a
    /// `@heph/query` provider address that expands to the matched group.
    ///
    /// By default the engine leaves the targets of the requesting provider out of
    /// a query. This query includes them, so it sees other BUILD-file targets.
    fn query<'v>(eval: &mut Evaluator<'v, '_, '_>, expr: &str) -> starlark::Result<String> {
        use hplugin_query::pluginquery;
        let extra = package_of(eval, "query()")?;
        Ok(
            pluginquery::query_addr(expr, extra.pkg, &[pluginquery::NO_PROVIDER_EXCLUSION])
                .format(),
        )
    }

    /// Write the values, joined by spaces, to heph's debug log with this
    /// call's file and line (`p/BUILD:12`). They show only when debug logging is
    /// on. It runs when the file is evaluated, so a run that reuses an
    /// evaluation does not print again. It has no effect on any target.
    fn print<'v>(
        #[starlark(args)] args: starlark::values::tuple::UnpackTuple<Value<'v>>,
        eval: &mut Evaluator<'v, '_, '_>,
    ) -> starlark::Result<starlark::values::none::NoneType> {
        // Join the values as starlark's own `print` does: a string without
        // quotes, any other value as its repr.
        let mut text = String::new();
        for (i, v) in args.items.iter().enumerate() {
            if i > 0 {
                text.push(' ');
            }
            text.push_str(&v.to_str());
        }
        let span = eval.call_stack_top_location();
        let site = match eval.extra.and_then(|e| e.downcast_ref::<Extra>()) {
            Some(Extra::Package(extra)) => render_span(extra.root, span.as_ref()),
            // A plugin module's span names its plugin path, never a file on disk.
            Some(Extra::PluginTop { .. }) | None => render_span(Path::new(""), span.as_ref()),
        };
        // The message is the user's text. Escape its control characters, so that
        // the terminal shows them and does not act on them.
        tracing::debug!(site = %site, "{}", hcore::diagnostic::escape_control(&text));
        Ok(starlark::values::none::NoneType)
    }

    /// Build a struct (dict) from keyword arguments, for nested target config.
    fn r#struct<'v>(
        eval: &mut Evaluator<'v, '_, '_>,
        args: &Arguments<'v, '_>,
    ) -> starlark::Result<Value<'v>> {
        args.no_positional_args(eval.heap())?;
        let m = args.names_map()?;
        let pairs: Vec<(&str, Value<'v>)> = m.iter().map(|(k, v)| (k.as_str(), *v)).collect();
        Ok(eval.heap().alloc(starlark::values::dict::AllocDict(pairs)))
    }

    /// Declare package-level provider state, read by the named `provider` when it
    /// resolves targets in this package. Remaining keyword arguments form the state.
    fn provider_state<'v>(
        eval: &mut Evaluator<'v, '_, '_>,
        args: &Arguments<'v, '_>,
    ) -> starlark::Result<starlark::values::none::NoneType> {
        args.no_positional_args(eval.heap())?;
        let extra = package_of(eval, "provider_state()")?;

        let m = args.names_map()?;

        let mut provider = String::new();
        let mut kwargs: HashMap<String, htvalue::Value> = HashMap::with_capacity(m.len());
        for (key, value) in m.iter() {
            match key.as_str() {
                "provider" => {
                    if let Some(s) = value.unpack_str() {
                        provider = s.to_string();
                    }
                }
                key => {
                    let value = starlark_field(key, value)?;
                    kwargs.insert(key.to_string(), value);
                }
            }
        }

        validate_state_decl(&provider).map_err(starlark::Error::new_other)?;

        (extra.on_state)(OnStatePayload {
            provider,
            args: kwargs,
        })?;

        Ok(starlark::values::none::NoneType)
    }
}

/// A host capacity `heph.core.resource` reports, in the pool's BUILD-file unit.
#[derive(Debug, PartialEq)]
enum HostAmount {
    Cores(f64),
    Bytes(u64),
}

/// `heph.core.resource(name)`. It reads the host in the same way as the engine
/// does for the default `cpu` and `memory` capacities. So the value and the pool
/// agree in a run without configuration. Only those two pools have a host value.
fn host_resource(name: &str) -> anyhow::Result<HostAmount> {
    use hplugin::provider::PoolName;
    match name {
        PoolName::CPU => {
            #[expect(clippy::cast_precision_loss, reason = "a core count is far below 2^53")]
            let cpu = hcore::sysres::host_cpus() as f64;
            Ok(HostAmount::Cores(cpu))
        }
        PoolName::MEMORY => Ok(HostAmount::Bytes(hcore::sysres::host_memory_bytes())),
        other => anyhow::bail!(
            "heph.core.resource: {other:?} has no host capacity; valid names are \"{}\" and \"{}\" \
             (a custom pool's capacity comes from .hephconfig or --resource, not the host)",
            PoolName::CPU,
            PoolName::MEMORY,
        ),
    }
}

/// The package being evaluated, for a builtin that needs one. Fails when the
/// evaluator has no extra. Fails with "call this inside a def" at a plugin's top
/// level, which has no package.
pub(crate) fn package_of<'a>(
    eval: &Evaluator<'_, 'a, '_>,
    builtin: &str,
) -> starlark::Result<&'a PackageEval<'a>> {
    match eval.extra.and_then(|e| e.downcast_ref::<Extra>()) {
        Some(Extra::Package(p)) => Ok(p),
        Some(Extra::PluginTop { plugin }) => Err(top_level_call(builtin, plugin)),
        None => Err(starlark::Error::new_other(anyhow::anyhow!(
            "{builtin} needs a BUILD-file evaluation (no evaluator extra is set)"
        ))),
    }
}

/// Refuses `builtin` at a plugin's top level, and allows it anywhere else. It is
/// for a builtin that reads no package, such as `heph.core.os()`: a plugin's top
/// level may call nothing of the host.
fn not_at_plugin_top(eval: &Evaluator, builtin: &str) -> starlark::Result<()> {
    match eval.extra.and_then(|e| e.downcast_ref::<Extra>()) {
        Some(Extra::PluginTop { plugin }) => Err(top_level_call(builtin, plugin)),
        _ => Ok(()),
    }
}

fn top_level_call(builtin: &str, plugin: &str) -> starlark::Error {
    starlark::Error::new_other(anyhow::anyhow!(
        "{builtin} at the top level of plugin \"{plugin}\", which has no package; \
         call this inside a def"
    ))
}

#[starlark_module]
fn heph_core_module(builder: &mut GlobalsBuilder) {
    /// Host operating system in canonical (Go/OCI) naming, e.g. `linux`, `darwin`.
    fn os<'v>(eval: &mut Evaluator<'v, '_, '_>) -> starlark::Result<String> {
        not_at_plugin_top(eval, "heph.core.os()")?;
        Ok(hcore::htplatform::os().to_string())
    }

    /// Host architecture in canonical (Go/OCI) naming, e.g. `amd64`, `arm64`.
    fn arch<'v>(eval: &mut Evaluator<'v, '_, '_>) -> starlark::Result<String> {
        not_at_plugin_top(eval, "heph.core.arch()")?;
        Ok(hcore::htplatform::arch().to_string())
    }

    /// Host operating system as Rust reports it, e.g. `linux`, `macos`.
    fn os_raw<'v>(eval: &mut Evaluator<'v, '_, '_>) -> starlark::Result<String> {
        not_at_plugin_top(eval, "heph.core.os_raw()")?;
        Ok(hcore::htplatform::os_raw().to_string())
    }

    /// Host architecture as Rust reports it, e.g. `x86_64`, `aarch64`.
    fn arch_raw<'v>(eval: &mut Evaluator<'v, '_, '_>) -> starlark::Result<String> {
        not_at_plugin_top(eval, "heph.core.arch_raw()")?;
        Ok(hcore::htplatform::arch_raw().to_string())
    }

    /// The cross product of `axes`: call `cell` once per cell, with one
    /// keyword argument per axis (an axis name that cannot be a parameter,
    /// like `go-version`, reaches a `**kwargs` cell). Returns a value with
    /// these attributes:
    ///
    /// - `cells`: a list, in cell order (the cross product, last axis fastest,
    ///   minus `exclude`, then `include`), of structs with `axes` (a dict of
    ///   axis name to value, in axis order) and `value` (what `cell` returned,
    ///   unchanged; without `cell`, the `axes` dict).
    /// - `default`: the `value` of the cell that the `default` argument names (a
    ///   dict with a value for every axis). A dict that names no cell fails the
    ///   call. Without the argument there is no such attribute
    ///   (`hasattr(m, "default")` is false).
    ///
    /// `axes` maps each axis name (any string) to a list of values (any
    /// Starlark values, passed to `cell` as they are). Values within an axis
    /// must differ, and `exclude`, `include` and `default` match cells by
    /// equality. `exclude` removes cells of the cross product (each entry names
    /// a subset of the axes and must match a cell). `include` adds cells after
    /// it (each names every axis). A matrix has at most 1,024 cells, and a cell
    /// may not call `heph.core.matrix()`.
    ///
    /// The matrix itself declares nothing: only the calls in `cell` declare
    /// targets. See `docs/MATRIX.md`.
    fn matrix<'v>(
        eval: &mut Evaluator<'v, '_, '_>,
        #[starlark(require = named)] axes: ValueOfUnchecked<'v, matrix::AxesTy>,
        #[starlark(require = named)] cell: Option<ValueOfUnchecked<'v, matrix::CellTy<'v>>>,
        #[starlark(require = named)] default: Option<ValueOfUnchecked<'v, matrix::DefaultTy>>,
        #[starlark(require = named)] exclude: Option<ValueOfUnchecked<'v, matrix::EntriesTy>>,
        #[starlark(require = named)] include: Option<ValueOfUnchecked<'v, matrix::EntriesTy>>,
    ) -> starlark::Result<Value<'v>> {
        let extra = package_of(eval, "heph.core.matrix()")?;
        matrix::matrix(
            eval,
            extra,
            matrix::Args {
                axes: axes.get(),
                cell: cell.map(|v| v.get()),
                default: default.map(|v| v.get()),
                exclude: exclude.map(|v| v.get()),
                include: include.map(|v| v.get()),
            },
        )
    }

    /// One of a target's `params`. `heph.core.param()` is a required param. A
    /// target with a required param is a family, which no selection runs.
    /// `heph.core.param(default = "…")` is an optional param. `${param:<name>}`
    /// in a driver option is the value that the address gives it, e.g.
    /// `params = {"test": heph.core.param()}` and
    /// `run = ["pytest", "${param:test}"]`, run as `//p:t@test=…`.
    fn param<'v>(
        eval: &mut Evaluator<'v, '_, '_>,
        #[starlark(require = named)] default: Option<&str>,
    ) -> starlark::Result<meta::Param> {
        not_at_plugin_top(eval, "heph.core.param()")?;
        Ok(meta::Param {
            default: default.map(str::to_owned),
        })
    }

    /// One of a target's `attach` entries beyond a plain glob. `files` is a
    /// package-relative path or glob, or a list of them.
    ///
    /// - `line = N`: a fixed 1-based line of one file.
    /// - `pattern = r"…"`: every line that the regex matches in a matching file.
    ///   Its one capture group, if any, is the symbol.
    /// - `bind = {"<param>": "<template>"}`: each match binds the target's
    ///   params, from `{file}`, `{symbol}`, `{symbols}` (`|re` escapes them).
    fn attach<'v>(
        eval: &mut Evaluator<'v, '_, '_>,
        #[starlark(require = pos)] files: Value<'v>,
        #[starlark(require = named)] pattern: Option<&str>,
        #[starlark(require = named)] bind: Option<Value<'v>>,
        #[starlark(require = named)] line: Option<i32>,
    ) -> starlark::Result<meta::Attach> {
        not_at_plugin_top(eval, "heph.core.attach()")?;
        meta::attach_from(files, pattern, bind, line).map_err(starlark::Error::new_other)
    }

    /// One of a target's `endpoints`: what it serves for a client to connect
    /// to, e.g. `endpoints = {"debug": heph.core.endpoint(protocol = "delve",
    /// port = 2345)}`. `protocol` tells a client how to attach, and heph itself
    /// never reads it. `port` is the port a run binds when the client names none
    /// (`--endpoint debug=P`). `program` is a dep whose single output is the
    /// program a client debugs. `${endpoint:debug}` in a driver option is
    /// `127.0.0.1:<port>`.
    fn endpoint<'v>(
        eval: &mut Evaluator<'v, '_, '_>,
        #[starlark(require = named)] protocol: &str,
        #[starlark(require = named)] port: i32,
        #[starlark(require = named)] program: Option<&str>,
    ) -> starlark::Result<meta::Endpoint> {
        not_at_plugin_top(eval, "heph.core.endpoint()")?;
        Ok(meta::Endpoint {
            protocol: protocol.to_owned(),
            port: i64::from(port),
            program: program.map(str::to_owned),
        })
    }

    /// `value` as a compact JSON string. `None` becomes `null`, a list or tuple
    /// becomes an array, and a dict becomes an object with its keys in insertion
    /// order. An int key is written as its decimal string. The same value always
    /// encodes to the same string. A value with no JSON form (a function, a
    /// target) is an error.
    fn json_encode<'v>(
        eval: &mut Evaluator<'v, '_, '_>,
        #[starlark(require = pos)] value: Value<'v>,
    ) -> starlark::Result<String> {
        not_at_plugin_top(eval, "heph.core.json_encode()")?;
        value
            .to_json()
            .context("heph.core.json_encode: the value has no JSON form")
            .map_err(starlark::Error::new_other)
    }

    /// The value that the JSON string `s` holds. `null` becomes `None`, and an
    /// array becomes a list. An object becomes a dict with its keys sorted, not
    /// in the document's order, and a repeated key keeps its last value. A number
    /// without a fraction or exponent becomes an int of any size, and any other
    /// number a float. Malformed JSON is an error.
    fn json_decode<'v>(
        eval: &mut Evaluator<'v, '_, '_>,
        #[starlark(require = pos)] s: &str,
    ) -> starlark::Result<Value<'v>> {
        not_at_plugin_top(eval, "heph.core.json_decode()")?;
        let value: serde_json::Value = serde_json::from_str(s)
            .context("heph.core.json_decode: invalid JSON")
            .map_err(starlark::Error::new_other)?;
        Ok(eval.heap().alloc(value))
    }

    /// The package currently being evaluated.
    fn pkg<'v>(eval: &mut Evaluator<'v, '_, '_>) -> starlark::Result<String> {
        let extra = package_of(eval, "heph.core.pkg()")?;
        Ok(extra.pkg.to_string())
    }

    /// The workspace packages matching `matcher`, as a sorted list of package
    /// paths (no leading `//`). `matcher` is a heph query string (`//foo`,
    /// `//foo/...`, combined with `&&`/`||`/`!`; relative `./x`/`..`/`.` resolve
    /// against the current package). It is evaluated per package, so only
    /// package-level matchers work. One that needs a target or a label (e.g.
    /// `label(x)` or `//pkg:name`) is an error.
    ///
    /// The result is a snapshot of the workspace, taken once per run. A package
    /// created during a run is not seen until the next run. Passing the result to
    /// a `target(...)` puts it in that target's def hash, so adding or removing a
    /// matched package rebuilds the target.
    fn packages<'v>(
        eval: &mut Evaluator<'v, '_, '_>,
        matcher: &str,
    ) -> starlark::Result<Value<'v>> {
        use hmodel::htmatcher::MatchResult;
        let extra = package_of(eval, "heph.core.packages()")?;
        let base = PkgBuf::from(extra.pkg);
        let m = hmodel::htquery::parse(matcher, &base)
            .map_err(|e| anyhow::anyhow!("heph.core.packages: invalid matcher `{matcher}`: {e}"))?;
        // Use `.context` and not a formatted `map_err`, which drops the cause: an
        // EACCES from the walk would lose its "Permission denied".
        let pkgs = (extra.list_packages)()
            .context("heph.core.packages: enumerating packages")
            .map_err(starlark::Error::new_other)?;

        let mut matched: Vec<&str> = Vec::new();
        for pkg in pkgs.iter() {
            // An addr with only a package (empty target name). A package matcher
            // answers Yes or No. A target-level matcher returns Shrug, which is
            // rejected.
            let addr = htaddr::Addr::new(
                PkgBuf::from(pkg.as_str()),
                String::new(),
                Default::default(),
            );
            match m.matches_addr(&addr) {
                MatchResult::MatchYes => matched.push(pkg.as_str()),
                MatchResult::MatchNo => {}
                MatchResult::MatchShrug => {
                    return Err(anyhow::anyhow!(
                        "heph.core.packages: matcher `{matcher}` needs target-level info \
                         (labels/output paths); only package matchers (//pkg, //pkg/...) \
                         are supported"
                    )
                    .into());
                }
            }
        }

        // `pkgs` is sorted (see `PackageList`), so `matched` is sorted too. This
        // matters because the order reaches the def hash of the calling target.
        let heap = eval.heap();
        Ok(heap.alloc(AllocList(matched.iter().map(|p| heap.alloc(*p)))))
    }
}

/// The host numbers of `heph.core`. A BUILD file sees them, but a Starlark plugin
/// does not: a shared function that writes one into a command would give every
/// machine different keys.
#[starlark_module]
fn heph_core_host_numbers(builder: &mut GlobalsBuilder) {
    /// The number of CPUs available to the process, or 1 when the host does not
    /// report it.
    fn num_cpu() -> starlark::Result<i32> {
        let n = hcore::sysres::host_cpus();
        Ok(i32::try_from(n).unwrap_or(i32::MAX))
    }

    /// The host capacity of one pool, as the engine reads it. `resource("cpu")`
    /// is the CPUs this process may use, a float in cores (the engine's default
    /// parallelism). `resource("memory")` is the memory it may use, an int in
    /// bytes (the cgroup limit on Linux when one is set, else physical memory).
    /// These are the numbers of the host, so `-j` and `--resource` do not change
    /// them. A custom pool has no host value, so any other name is an error.
    ///
    /// Use it for `resources = {"cpu": heph.core.resource("cpu")}` (one target
    /// that takes the whole machine) or a fraction of it: `resources` stays out
    /// of every def hash. Any other use (an `env` value, an argument, a file's
    /// contents) puts a per-machine number into driver config and so into the
    /// def hash of every consumer, and `heph validate` cannot catch it.
    fn resource<'v>(
        eval: &mut Evaluator<'v, '_, '_>,
        #[starlark(require = pos)] name: &str,
    ) -> starlark::Result<Value<'v>> {
        let heap = eval.heap();
        match host_resource(name).map_err(starlark::Error::new_other)? {
            HostAmount::Cores(c) => Ok(heap.alloc(c)),
            HostAmount::Bytes(b) => Ok(heap.alloc(b)),
        }
    }
}

/// Limits how many packages Starlark evaluates at the same time.
///
/// [`hcore::blocking`] has `2 * cores` run slots behind one FIFO semaphore. Four
/// kinds of work share them, and none has slots reserved: manifest reads (under a
/// millisecond), tar-and-copy into the cache, gzip (which the remote cache's
/// `CODEC_SLOTS` limits to the core count), and package evaluation. A package
/// evaluation is the longest of them, at hundreds of milliseconds. Without a
/// limit, evaluations could fill every slot, and the short jobs would wait behind
/// a queue of long ones.
///
/// The limit is the core count, as for `CODEC_SLOTS`. The work is CPU-bound, so
/// more evaluations than cores gain nothing, and half the slots stay free for
/// other work. This limits package evaluation only and reserves nothing for the
/// others: when gzip is also at its limit, the two together can still fill the
/// slots. A reserve would need a change to `hcore::blocking` itself.
static PKG_EVAL_SLOTS: std::sync::LazyLock<tokio::sync::Semaphore> =
    std::sync::LazyLock::new(|| {
        let slots = pkg_eval_slots();
        // In `LoadRegistry`, a blocking job that needs a file another load chain
        // has claimed waits on a condvar. The holder of the claim evaluates in a
        // blocking job of its own. This cannot deadlock only if every holder can
        // run. So the number of concurrent evaluations must stay strictly below
        // the concurrency limit of `hcore::blocking`, and a holder can always take
        // a run slot. The run slots are the limit here, not the threads: tokio's
        // blocking pool allows `8 * cores + 64`. The two limits are computed in
        // different crates, so check them here, where the slots are created.
        assert!(
            slots < hcore::blocking::concurrency_limit(),
            "PKG_EVAL_SLOTS ({slots}) must stay strictly below \
         hcore::blocking::concurrency_limit() ({}): a LoadRegistry claim waiter \
         parks its run slot while its holder needs one",
            hcore::blocking::concurrency_limit()
        );
        tokio::sync::Semaphore::new(slots)
    });

fn pkg_eval_slots() -> usize {
    std::thread::available_parallelism()
        .map(|p| p.get())
        .unwrap_or(8)
}

/// One package evaluation, as `Provider::pkg_cache` keeps it.
#[derive(Clone)]
pub(crate) enum PkgEval {
    /// Kept for the life of the provider (see `pkg_cache`).
    Evaluated(Arc<RunResult>),
    /// Kept only for the request that saw it, because the user can fix the BUILD
    /// file before the next request. If a long-lived engine (the BUILD-file LSP, a
    /// watch loop) kept the failure, it would answer every later request with the
    /// old error. Within the request it stays, so a broken package is evaluated
    /// once per request and not once per lookup.
    /// See <https://github.com/hephbuild/heph/issues/703>.
    ///
    /// One request can still get two answers. When it joins the evaluation of
    /// another request, or races with a request that evaluates again, it can see
    /// the package fail and then succeed. It never sees the package succeed and
    /// then fail, because only `Failed` is evicted. This is safe only because a
    /// failed package never reaches a key: in the engine's `states_under`,
    /// `states_at` and query, any probe error fails the whole call. Code that
    /// tolerated a failed package could hash two views of it in one request.
    Failed {
        request_id: Arc<str>,
        err: Arc<anyhow::Error>,
    },
}

impl Provider {
    /// For tests, which drive the provider without an engine and so have no
    /// request.
    #[cfg(test)]
    pub(crate) async fn run_pkg(&self, pkg: &str) -> anyhow::Result<Arc<RunResult>> {
        self.run_pkg_for(pkg, "test").await
    }

    /// Evaluate `pkg` for the request `request_id`. Returns the kept result if the
    /// package has evaluated, or the failure if *this* request already saw one.
    /// Otherwise it evaluates the package again (see [`PkgEval::Failed`]).
    pub(crate) async fn run_pkg_for(
        &self,
        pkg: &str,
        request_id: &str,
    ) -> anyhow::Result<Arc<RunResult>> {
        if let Some(hit) = self.pkg_cache.peek(pkg) {
            match hit {
                Ok(PkgEval::Evaluated(res)) => return Ok(res),
                Ok(PkgEval::Failed {
                    request_id: seen,
                    err,
                }) if *seen == *request_id => {
                    return Err(unwrap_arc_err(err));
                }
                // The failure of another request. Evict exactly that entry,
                // because a concurrent request may already have replaced it,
                // and evaluate again below.
                Ok(PkgEval::Failed { err: stale, .. }) => self.pkg_cache.evict_if(
                    pkg,
                    |v| matches!(v, Ok(PkgEval::Failed { err, .. }) if Arc::ptr_eq(err, &stale)),
                ),
                Err(err) => return Err(unwrap_arc_err(err)),
            }
        }
        match self.eval_pkg(pkg, request_id).await? {
            PkgEval::Evaluated(res) => Ok(res),
            // This can be the failure of another request, when this call joined
            // its evaluation. That evaluation may have read the file before this
            // request began. Return it anyway, as for a success: it is stale only
            // when the file changes during the evaluation, and the next request
            // evaluates again.
            PkgEval::Failed { err, .. } => Err(unwrap_arc_err(err)),
        }
    }

    /// The miss path of [`Self::run_pkg_for`]. The code before `once` only builds
    /// the closure that `once` runs: a `PathBuf` clone, a full clone of the
    /// function registry, `Arc` clones and a `String`. The caller's `peek` answers
    /// a completed entry first, so a hit pays for none of it.
    ///
    /// This matters because the number of calls does not depend on the number of
    /// packages. `probe` calls [`Self::run_pkg_for`] for every package whose
    /// `provider_state` ancestry is consulted. Each top-level target with a
    /// `codegen = in_place` output also resolves again under a *fresh*
    /// `RequestState`, whose probe memo is empty (`Engine::new_hash_only_state`).
    /// A fully cached `run lint //go/large/...` over 2000 Go packages, with 13
    /// BUILD files in the tree, made **12.27 million** calls, 11.4M of them from
    /// `probe`. Without the `peek`, this code took about 4% of that run's CPU.
    async fn eval_pkg(&self, pkg: &str, request_id: &str) -> anyhow::Result<PkgEval> {
        let key = pkg.to_string();
        let request_id: Arc<str> = Arc::from(request_id);
        let root = self.root.clone();
        let patterns = self.build_file_patterns.clone();
        let file_cache = self.file_cache.clone();
        let dir_cache = self.dir_cache.clone();
        let registry = self
            .functions
            .registry()
            .context("building the `heph.<plugin>.<fn>` namespace for BUILD evaluation")?;
        let kwargs = self
            .drivers
            .kwargs()
            .context("building `heph.types.<driver>.Kwargs` for BUILD evaluation")?;
        let globals = self.globals.clone();
        let walker = self.walker.clone();
        let packages = self.packages();
        let loads = self.loads.clone();
        self.pkg_cache
            .once(
                key.clone(),
                enclose!((key) move || async move {
                    // Limit the number of evaluations: see `PKG_EVAL_SLOTS`.
                    // Wait here, in async code, and not inside the blocking job: a
                    // job that holds a run slot while it waits for another one can
                    // deadlock.
                    // A closed semaphore is a bug and not a fact about the BUILD
                    // file. So is a panic, which `once` turns into an `Err`. Both
                    // stay in the cache as an outer `Err`.
                    let slot = PKG_EVAL_SLOTS
                        .acquire()
                        .await
                        .context("acquiring a package-evaluation slot")?;
                    // The evaluation of a package is long synchronous work. On a
                    // runtime worker, it would stop that worker from polling any
                    // other task. See `hcore::blocking`.
                    let eval = hcore::blocking::run(move || -> anyhow::Result<Arc<RunResult>> {
                        // Move the permit into the job. Do not hold it across the
                        // await: only a poll of this future would then release it,
                        // and a future can stop being polled without being
                        // dropped, for example in a `buffered(K)` stream whose
                        // consumer waits.
                        //
                        // In the closure, the permit is always released without a
                        // poll of the caller. Either the job runs to its end, even
                        // when nothing awaits it (`hcore::blocking::run`), or the
                        // closure is dropped with the future before it runs. This
                        // body is also a memoized *task* that `pkg_cache` spawns,
                        // so the runtime polls it or drops it.
                        let _slot = slot;
                        let loader =
                            BuildFileLoader::new(root, patterns, file_cache, dir_cache, registry, kwargs, globals, walker, packages, loads);
                        // Add no `pkg:` context: the engine's frames name the
                        // package, and an evaluation failure is a diagnostic
                        // that names its file.
                        loader.load_pkg(&key)
                    })
                    .await;
                    // A failed evaluation is a value of the cell, with the ID of
                    // its request. The next request sees that the failure is not
                    // its own and evaluates again (see `PkgEval::Failed`).
                    Ok(match eval {
                        Ok(res) => PkgEval::Evaluated(res),
                        Err(err) => PkgEval::Failed {
                            request_id,
                            err: Arc::new(err),
                        },
                    })
                }),
            )
            .await
            .map_err(unwrap_arc_err)
    }
}

/// Resolves `load(...)` paths against the workspace root and recursively evaluates
/// the files they name. With the shared caches, a file or directory is parsed at
/// most once, even when several load paths or `run_pkg` itself reach it.
pub(crate) struct BuildFileLoader {
    root: PathBuf,
    patterns: Vec<glob::Pattern>,
    file_cache: Arc<Mutex<HashMap<PathBuf, Arc<RunResult>>>>,
    dir_cache: Arc<Mutex<HashMap<PathBuf, Arc<RunResult>>>>,
    /// The files and dirs that this call chain is evaluating. Detects `load()` cycles.
    in_flight: Mutex<HashSet<PathBuf>>,
    /// Every file and dir this evaluation read, cached or not, so a failed
    /// package can forget them (see [`Self::load_pkg`]).
    read: Mutex<Vec<PathBuf>>,
    /// Plugin functions exposed as `heph.<plugin>.<fn>`. Used to build `globals`,
    /// and to check every `heph.<plugin>.<fn>` a BUILD file names.
    registry: Arc<FunctionRegistry>,
    /// Every driver's `heph.types.<driver>.Kwargs`. Used to build `globals`, and
    /// to check every `heph.types.<…>` a BUILD file names. All loaders that share
    /// one `globals` must get the same set, because the first loader that needs
    /// the globals builds them for all.
    kwargs: Arc<crate::pluginbuildfile::types::DriverKwargs>,
    /// The Starlark globals, built on first use and kept for the life of the
    /// provider. Loaders share them, so they are built at most once.
    globals: Arc<OnceLock<Globals>>,
    /// Cache of directory listings, shared across runs. `find_build_files` lists
    /// each package dir through it, so an unchanged dir needs no `readdir`.
    walker: Arc<CachedWalker>,
    /// The sorted list of workspace packages that `heph.core.packages()` returns,
    /// bound to the root, patterns, skip and walker it is walked from. The engine
    /// shares one list per provider, although each package evaluation builds a
    /// loader. So the tree is walked once per run, and Starlark and
    /// `Provider::list_packages` see the same order. The LSP builds a new list
    /// per loader.
    packages: Arc<PackageList>,
    /// Makes concurrent package evaluations share one evaluation of a
    /// `load()`ed file.
    loads: Arc<LoadRegistry>,
    /// This loader's identity in [`LoadRegistry`]'s wait-for graph.
    chain: u64,
    /// Whether the evaluation is cancelled. It stops the evaluation of a Starlark
    /// plugin that a function call started. The default never cancels
    /// ([`Self::with_cancel`] sets it).
    cancel: CancelCheck,
}

impl BuildFileLoader {
    #[expect(clippy::too_many_arguments, reason = "loader threads provider fields")]
    pub(crate) fn new(
        root: PathBuf,
        patterns: Vec<glob::Pattern>,
        file_cache: Arc<Mutex<HashMap<PathBuf, Arc<RunResult>>>>,
        dir_cache: Arc<Mutex<HashMap<PathBuf, Arc<RunResult>>>>,
        registry: Arc<FunctionRegistry>,
        kwargs: Arc<crate::pluginbuildfile::types::DriverKwargs>,
        globals: Arc<OnceLock<Globals>>,
        walker: Arc<CachedWalker>,
        packages: Arc<PackageList>,
        loads: Arc<LoadRegistry>,
    ) -> Self {
        let chain = loads.new_chain();
        Self {
            root,
            patterns,
            file_cache,
            dir_cache,
            in_flight: Mutex::new(HashSet::new()),
            read: Mutex::new(Vec::new()),
            registry,
            kwargs,
            globals,
            walker,
            packages,
            loads,
            chain,
            cancel: Arc::new(|| false),
        }
    }

    /// Stops the evaluation of a Starlark plugin, started by a function call in
    /// this loader's packages, when `cancel` returns true. Only tests set it. All
    /// requests for a package share one evaluation (`run_pkg_for`), so the token
    /// of one request must not cancel it for the others.
    #[cfg(test)]
    pub(crate) fn with_cancel(mut self, cancel: CancelCheck) -> Self {
        self.cancel = cancel;
        self
    }

    /// The Starlark globals for this loader, built once from the function
    /// registry and the driver kwargs.
    fn globals(&self) -> &Globals {
        self.globals
            .get_or_init(|| build_globals(&self.registry, &self.kwargs))
    }

    /// Evaluate every BUILD file in `pkg`'s directory that matches the configured
    /// patterns, and merge their targets, states and symbols. Returns an empty
    /// result if the directory is missing, is outside the workspace root or has no
    /// matching file. `Provider::list`/`get`/`probe` use this, and for them an
    /// unknown package is empty or `NotFound`, not an error. A `load(...)` is
    /// strict: it goes through the `FileLoader` impl to `load_dir`.
    ///
    /// `pkg` comes from an `Addr`/`PkgBuf`. The address parser accepts a `..`
    /// segment in a package, so this function must keep `root.join(pkg)` inside
    /// the workspace for an address like `//../../etc:x`.
    ///
    /// When a package fails, `file_cache` and `dir_cache` forget every file and
    /// dir it read. Each of them can evaluate without an error and still be the
    /// cause: a target declared twice is refused only when the files are merged,
    /// and a macro in a `load()`ed helper fails only when the package calls it. If
    /// they stayed, the next evaluation would use the old parse after the user
    /// fixed the file. Packages that already evaluated keep their results.
    /// See <https://github.com/hephbuild/heph/issues/703>.
    pub(crate) fn load_pkg(&self, pkg: &str) -> anyhow::Result<Arc<RunResult>> {
        let res = self.load_pkg_inner(pkg);
        if res.is_err() {
            self.forget_read();
        }
        res
    }

    /// Note paths this evaluation read, for [`Self::forget_read`].
    fn record_read<'p>(&self, paths: impl Iterator<Item = &'p Path>) -> anyhow::Result<()> {
        self.read
            .lock()
            .map_err(|_e| anyhow::anyhow!("read-set lock poisoned"))?
            .extend(paths.map(Path::to_path_buf));
        Ok(())
    }

    /// Drop every path this evaluation read from the shared caches. It runs only
    /// after a failure, so it skips a poisoned lock and raises no error: the
    /// user needs the package's own error, and a poisoned cache fails the next
    /// evaluation anyway.
    fn forget_read(&self) {
        let Ok(read) = self.read.lock() else { return };
        if let Ok(mut files) = self.file_cache.lock() {
            for path in read.iter() {
                files.remove(path);
            }
        }
        if let Ok(mut dirs) = self.dir_cache.lock() {
            for path in read.iter() {
                dirs.remove(path);
            }
        }
    }

    fn load_pkg_inner(&self, pkg: &str) -> anyhow::Result<Arc<RunResult>> {
        if hmodel::htpkg::join_rel_checked("", pkg).is_err() {
            return Ok(Arc::new(empty_run_result()?));
        }
        let dir = self.root.join(pkg);
        if !dir.is_dir() {
            return Ok(Arc::new(empty_run_result()?));
        }
        let files = find_build_files(&self.walker, &dir, &self.patterns)?;
        if files.is_empty() {
            return Ok(Arc::new(empty_run_result()?));
        }
        self.load_dir(&dir, pkg, &files)
    }

    /// Evaluate the package in `dir` from its BUILD `files`, as listed by
    /// [`find_build_files`] (non-empty, sorted).
    fn load_dir(&self, dir: &Path, pkg: &str, files: &[PathBuf]) -> anyhow::Result<Arc<RunResult>> {
        // A cached dir returns before `load_file`, so record its files here
        // together with the dir.
        self.record_read(std::iter::once(dir).chain(files.iter().map(PathBuf::as_path)))?;
        if let Some(cached) = self
            .dir_cache
            .lock()
            .map_err(|_e| anyhow::anyhow!("dir_cache lock poisoned"))?
            .get(dir)
        {
            return Ok(cached.clone());
        }

        // Check the dir itself for a cycle, so that load("//a") -> load("//a") is
        // detected before the same files are evaluated again.
        {
            let mut in_flight = self
                .in_flight
                .lock()
                .map_err(|_e| anyhow::anyhow!("in_flight lock poisoned"))?;
            if !in_flight.insert(dir.to_path_buf()) {
                return Err(load_cycle(&self.root, dir));
            }
        }
        let _guard = InFlightGuard {
            set: &self.in_flight,
            path: dir.to_path_buf(),
        };

        let mut parts = Vec::with_capacity(files.len());
        for file in files {
            // Add no context: a failed evaluation is a diagnostic that already
            // names the file, relative to the workspace.
            parts.push(self.load_file(file, pkg)?);
        }

        let merged = Arc::new(merge_pkg_results(&self.root, pkg, &parts)?);
        self.dir_cache
            .lock()
            .map_err(|_e| anyhow::anyhow!("dir_cache lock poisoned"))?
            .insert(dir.to_path_buf(), merged.clone());
        Ok(merged)
    }

    fn load_file(&self, file_path: &Path, pkg: &str) -> anyhow::Result<Arc<RunResult>> {
        self.record_read(std::iter::once(file_path))?;
        loop {
            if let Some(cached) = self
                .file_cache
                .lock()
                .map_err(|_e| anyhow::anyhow!("file_cache lock poisoned"))?
                .get(file_path)
            {
                return Ok(cached.clone());
            }

            // Look for a cycle in this chain before the claim, because this check
            // needs no shared state.
            {
                let mut in_flight = self
                    .in_flight
                    .lock()
                    .map_err(|_e| anyhow::anyhow!("in_flight lock poisoned"))?;
                if !in_flight.insert(file_path.to_path_buf()) {
                    return Err(load_cycle(&self.root, file_path));
                }
            }
            let _guard = InFlightGuard {
                set: &self.in_flight,
                path: file_path.to_path_buf(),
            };

            #[cfg(test)]
            self.loads.run_before_claim_hook(file_path);

            // Another package may be evaluating this same file (see
            // `LoadRegistry`). Wait for it and do not repeat the work.
            let _claim = match self.loads.claim(file_path, self.chain)? {
                Claim::Owned => ClaimGuard {
                    registry: &self.loads,
                    path: file_path.to_path_buf(),
                },
                // The other chain finished, so check the cache again. If it
                // *failed*, the cache is still empty and this chain evaluates.
                Claim::Retry => continue,
                Claim::Cycle => return Err(load_cycle(&self.root, file_path)),
            };
            // Check the cache again after the claim. Another chain may have cached
            // the file and released it between the cache check above and this
            // claim, so there was no holder to wait for. It inserts before it
            // releases, so the cache has the file here.
            if let Some(cached) = self
                .file_cache
                .lock()
                .map_err(|_e| anyhow::anyhow!("file_cache lock poisoned"))?
                .get(file_path)
            {
                return Ok(cached.clone());
            }
            self.loads.evaluation_started();

            let result = Arc::new(eval_file(file_path, pkg, self).map_err(|e| {
                let e = eval_diagnostic(&self.root, file_path, e);
                // Only the innermost file gets a `FileEvalFailed`. A file that
                // failed because a file it loads failed is not the broken one.
                // Its error already carries that of the loaded file, under
                // `load() at …`.
                if hcore::hmemoizer::downcast_chain_ref::<hplugin::error::FileEvalFailed>(&e)
                    .is_some()
                {
                    return e;
                }
                // A file outside the workspace has no path relative to the root.
                // It keeps its absolute path, which still tells the user which
                // file is broken.
                let rel = file_path.strip_prefix(&self.root).unwrap_or(file_path);
                // `nest` makes `{:#}` leave out the empty text of this frame too
                // (`write_chain`), so only the text of the diagnostic shows.
                hcore::hmemoizer::nest(e.context(hplugin::error::FileEvalFailed {
                    file: Arc::from(rel.to_string_lossy().as_ref()),
                }))
            })?);
            self.file_cache
                .lock()
                .map_err(|_e| anyhow::anyhow!("file_cache lock poisoned"))?
                .insert(file_path.to_path_buf(), result.clone());
            return Ok(result);
        }
    }
}

/// Makes concurrent package evaluations share one evaluation of a `load()`ed file.
///
/// `file_cache` only checks and then inserts. Without this type, N packages that
/// `load()` the same helper at the same time would each evaluate it. Here, one
/// chain evaluates the file and the others *wait*. Waiting can deadlock, so this
/// type also detects cycles.
///
/// **The wait-for graph.** Each evaluating chain holds the paths it is inside, and
/// waits for at most one path that another chain holds. So an edge in the wait-for
/// graph is always a real `load()` edge, and a cycle in it is a real `load()`
/// cycle spread across several chains. The `in_flight` set of a loader cannot see
/// it, because no chain has the whole cycle. Without the check, those chains would
/// wait forever. With it, they report the same `load() cycle` error as a cycle
/// within one chain.
#[derive(Default)]
pub(crate) struct LoadRegistry {
    state: Mutex<LoadRegistryState>,
    progress: std::sync::Condvar,
    next_chain: std::sync::atomic::AtomicU64,
    /// How many evaluations started: the granted claims whose second cache check
    /// missed. This type keeps it at one per file, however many packages load the
    /// file.
    started: std::sync::atomic::AtomicU64,
    /// Runs once, in the chain that reaches the claim for this path, between its
    /// cache miss and its claim. Another chain can finish at that point.
    #[cfg(test)]
    before_claim: Mutex<Option<BeforeClaimHook>>,
}

#[cfg(test)]
type BeforeClaimHook = (PathBuf, Box<dyn FnOnce() + Send>);

#[derive(Default)]
struct LoadRegistryState {
    /// Path → the chain currently evaluating it.
    holder: HashMap<PathBuf, u64>,
    /// Chain → the path it is blocked on, if any.
    waiting: HashMap<u64, PathBuf>,
}

/// Outcome of trying to take ownership of a path's evaluation.
enum Claim {
    /// This chain owns the path. Evaluate it, then `release` it.
    Owned,
    /// Another chain finished it or failed. Check the cache again and retry.
    Retry,
    /// The owner waits for this chain, directly or through other chains: a
    /// `load()` cycle spread across chains. The caller raises [`load_cycle`].
    Cycle,
}

impl LoadRegistry {
    /// A new chain ID. There is one per [`BuildFileLoader`], so one per package
    /// evaluation. An evaluation stays on one thread, so a chain is exactly one
    /// `load()` call stack.
    pub(crate) fn new_chain(&self) -> u64 {
        self.next_chain
            .fetch_add(1, std::sync::atomic::Ordering::Relaxed)
    }

    fn claim(&self, path: &Path, chain: u64) -> anyhow::Result<Claim> {
        let mut state = self
            .state
            .lock()
            .map_err(|_e| anyhow::anyhow!("load registry lock poisoned"))?;
        loop {
            let Some(&owner) = state.holder.get(path) else {
                state.holder.insert(path.to_path_buf(), chain);
                state.waiting.remove(&chain);
                return Ok(Claim::Owned);
            };
            // Follow the wait-for edges from the owner. If they lead to this
            // chain, the chains wait for each other, which only a real `load()`
            // cycle can cause.
            let mut at = owner;
            loop {
                if at == chain {
                    state.waiting.remove(&chain);
                    return Ok(Claim::Cycle);
                }
                match state.waiting.get(&at).and_then(|p| state.holder.get(p)) {
                    Some(&next) => at = next,
                    None => break,
                }
            }
            state.waiting.insert(chain, path.to_path_buf());
            state = self
                .progress
                .wait(state)
                .map_err(|_e| anyhow::anyhow!("load registry condvar poisoned"))?;
            // The owner is done. The file is in the cache if it succeeded, and
            // absent if it failed. Do not take the claim here: in both cases the
            // caller must check the cache again.
            if !state.holder.contains_key(path) {
                state.waiting.remove(&chain);
                return Ok(Claim::Retry);
            }
        }
    }

    /// Counts an evaluation that the claiming chain is about to run, after its
    /// second cache check missed.
    fn evaluation_started(&self) {
        self.started
            .fetch_add(1, std::sync::atomic::Ordering::Relaxed);
    }

    /// Evaluations started since this registry was created.
    ///
    /// Only tests read this. The counter is kept in every build, so that tests
    /// run the same code as production.
    #[cfg(test)]
    pub(crate) fn started(&self) -> u64 {
        self.started.load(std::sync::atomic::Ordering::Relaxed)
    }

    /// Sets the hook that `load_file` runs between its cache miss for `path` and
    /// its claim on it.
    #[cfg(test)]
    fn set_before_claim_hook(&self, path: PathBuf, hook: impl FnOnce() + Send + 'static) {
        *self.before_claim.lock().unwrap() = Some((path, Box::new(hook)));
    }

    #[cfg(test)]
    fn run_before_claim_hook(&self, path: &Path) {
        // Take the hook under the lock, but run it outside the lock: the hook
        // evaluates packages, which reach this function again.
        let hook = {
            let mut armed = self.before_claim.lock().unwrap();
            match armed.take() {
                Some((p, hook)) if p == path => Some(hook),
                other => {
                    *armed = other;
                    None
                }
            }
        };
        if let Some(hook) = hook {
            hook();
        }
    }

    fn release(&self, path: &Path) {
        if let Ok(mut state) = self.state.lock() {
            state.holder.remove(path);
        }
        self.progress.notify_all();
    }
}

/// Releases a [`LoadRegistry`] claim however the evaluation ends, also when it
/// returns `Err` in the middle of a `load()` chain.
struct ClaimGuard<'a> {
    registry: &'a LoadRegistry,
    path: PathBuf,
}

impl Drop for ClaimGuard<'_> {
    fn drop(&mut self) {
        self.registry.release(&self.path);
    }
}

struct InFlightGuard<'a> {
    set: &'a Mutex<HashSet<PathBuf>>,
    path: PathBuf,
}

impl Drop for InFlightGuard<'_> {
    fn drop(&mut self) {
        if let Ok(mut s) = self.set.lock() {
            s.remove(&self.path);
        }
    }
}

/// The [`FileLoader`] of one evaluation. It knows the package of the calling BUILD
/// file, so `load("./foo.BUILD")` and `load("../other/foo.BUILD")` resolve relative
/// to that package and not to the workspace root.
struct ScopedLoader<'a> {
    inner: &'a BuildFileLoader,
    current_pkg: &'a str,
}

impl FileLoader for ScopedLoader<'_> {
    fn load(&self, path: &str) -> starlark::Result<FrozenModule> {
        self.inner
            .load_resolved(path, self.current_pkg)
            .map_err(starlark::Error::new_other)
    }
}

impl BuildFileLoader {
    fn load_resolved(&self, path: &str, current_pkg: &str) -> anyhow::Result<FrozenModule> {
        let result =
            match resolve_load(&self.root, &self.walker, current_pkg, path, &self.patterns)? {
                Resolved::File { path, pkg } => self.load_file(&path, &pkg)?,
                Resolved::Dir { dir, pkg, files } => self.load_dir(&dir, &pkg, &files)?,
            };
        Ok(result.module.clone())
    }
}

/// What one `load()` argument reads. Evaluation ([`BuildFileLoader`]) and the
/// parse-only load walk (`checks::loads`) both use it, so they agree on which
/// files a load names.
#[derive(Debug, Clone, PartialEq, Eq)]
pub(crate) enum Resolved {
    /// `load("//pkg/defs.star")`: one file, evaluated in `pkg`, the
    /// workspace-relative directory holding it.
    File { path: PathBuf, pkg: String },
    /// `load("//pkg")`: every file in `dir` matching the BUILD patterns
    /// (sorted, non-empty), evaluated in `pkg` and merged.
    Dir {
        dir: PathBuf,
        pkg: String,
        files: Vec<PathBuf>,
    },
}

/// Resolve the `load()` argument `path`, written in a file of `current_pkg`,
/// to the files it reads.
///
/// It applies the path rules ([`resolve_load_target`]) and decides between a file
/// and a directory. It lists the BUILD files of a directory
/// ([`find_build_files`]) and sets the package each file is evaluated in. Its
/// errors name paths relative to `root`. It follows a symlink to decide between
/// file and directory, but a symlinked file keeps the path of the link, and so
/// the package of the link.
pub(crate) fn resolve_load(
    root: &Path,
    walker: &CachedWalker,
    current_pkg: &str,
    path: &str,
    patterns: &[glob::Pattern],
) -> anyhow::Result<Resolved> {
    let candidate = resolve_load_target(root, current_pkg, path)?;
    let meta = std::fs::metadata(&candidate)
        .with_context(|| format!("stat load path {}", rel_display(root, &candidate)))?;
    if meta.is_file() {
        let pkg = candidate
            .parent()
            .and_then(|p| p.strip_prefix(root).ok())
            .map(|p| p.to_string_lossy().to_string())
            .unwrap_or_default();
        Ok(Resolved::File {
            path: candidate,
            pkg,
        })
    } else if meta.is_dir() {
        let pkg = candidate
            .strip_prefix(root)
            .map(|p| p.to_string_lossy().to_string())
            .unwrap_or_default();
        let files = find_build_files(walker, &candidate, patterns)?;
        if files.is_empty() {
            let pats: Vec<&str> = patterns.iter().map(glob::Pattern::as_str).collect();
            anyhow::bail!(
                "no BUILD file in {} matching patterns {:?}",
                rel_display(root, &candidate),
                pats
            );
        }
        Ok(Resolved::Dir {
            dir: candidate,
            pkg,
            files,
        })
    } else {
        anyhow::bail!(
            "load() path {} is neither file nor directory",
            rel_display(root, &candidate)
        )
    }
}

/// The error for a `load()` of a file or directory that is still being loaded.
/// Evaluation and the load walk both raise it, so both report a cycle with the
/// same text.
pub(crate) fn load_cycle(root: &Path, at: &Path) -> anyhow::Error {
    anyhow::anyhow!("load() cycle detected at {}", rel_display(root, at))
}

/// `path` relative to the workspace `root` for an error message; `.` for the
/// root itself, and the path unchanged when it is outside the root.
pub(crate) fn rel_display(root: &Path, path: &Path) -> String {
    match path.strip_prefix(root) {
        Ok(rel) if rel.as_os_str().is_empty() => ".".to_string(),
        Ok(rel) => rel.display().to_string(),
        Err(_) => path.display().to_string(),
    }
}

/// Parse a BUILD (or `load()`ed) file in heph's dialect
/// ([`hxstarlark_fmt::DIALECT`]). Evaluation and the load walk both use it.
pub(crate) fn parse_build_file(path: &Path) -> anyhow::Result<AstModule> {
    AstModule::parse_file(path, &hxstarlark_fmt::DIALECT).map_err(StarlarkError::into_anyhow)
}

/// A starlark parse or evaluation error, kept typed inside `anyhow` so the
/// loader can read its span when it reports the failure ([`eval_diagnostic`]).
/// It displays and chains exactly as `starlark::Error::into_anyhow` does.
struct StarlarkError(starlark::Error);

impl StarlarkError {
    fn into_anyhow(e: starlark::Error) -> anyhow::Error {
        anyhow::Error::new(Self(e))
    }
}

/// The starlark error inside `e`, when [`eval_parsed`] raised `e`.
pub(crate) fn starlark_error(e: &anyhow::Error) -> Option<&starlark::Error> {
    e.downcast_ref::<StarlarkError>().map(|e| &e.0)
}

/// The message of `e`, without its place and its traceback.
pub(crate) fn error_text(e: &starlark::Error) -> String {
    match e.kind() {
        starlark::ErrorKind::Other(inner) | starlark::ErrorKind::Native(inner) => {
            hcore::hmemoizer::chain_message(inner)
        }
        kind => format!("{kind:#}"),
    }
}

impl std::fmt::Display for StarlarkError {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        std::fmt::Display::fmt(&self.0, f)
    }
}

impl std::fmt::Debug for StarlarkError {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        std::fmt::Debug::fmt(&self.0, f)
    }
}

impl std::error::Error for StarlarkError {
    fn source(&self) -> Option<&(dyn std::error::Error + 'static)> {
        self.0.kind().source()
    }
}

/// The failed evaluation of `file` as the user's [`Diagnostic`] (`Stage::Eval`):
/// starlark's own message, at a workspace-relative `file:line:col` taken from
/// its span, with the source lines of the span as the snippet. Starlark's own
/// `-->`/`|` layout is not kept, because the renderer frames the snippet itself.
///
/// - When a `load()`ed file failed, the error carries the diagnostic of that
///   file. That diagnostic is returned, with a `load() at <site>` line added to
///   its message. Each load in a chain adds one, innermost first.
/// - An error with no span is located at `file` alone
///   ([`SourceLoc::file_only`]).
/// - An error that is not starlark's (the function-reference check, a freeze)
///   is not rewritten. It gets a diagnostic located at `file` alone, which says
///   only that the file did not evaluate. The error's own frames stay under it
///   as its causes, and the renderer makes the paths in them relative to the
///   workspace.
///
/// A location is always relative to the workspace, so a file outside the
/// workspace has none: the text of the diagnostic holds its path.
///
/// The diagnostic replaces starlark's own error and keeps nothing below it. A
/// typed lookup cannot see through starlark's wrapper in any case.
fn eval_diagnostic(root: &Path, file: &Path, e: anyhow::Error) -> anyhow::Error {
    use hplugin::diagnostic::{Diagnostic, SourceLoc, Stage, find_diagnostic};
    use starlark::ErrorKind;

    let rel = rel_display(root, file);
    // `message` at `file` alone: a typed location when `file` is in the
    // workspace, else its path in the text.
    let at_file = |message: String| match SourceLoc::file_only(rel.clone()) {
        Ok(loc) => Diagnostic::new(Stage::Eval, message).with_location(loc),
        Err(_) => Diagnostic::new(Stage::Eval, format!("{rel}: {message}")),
    };
    let se = match e.downcast::<StarlarkError>() {
        Ok(StarlarkError(se)) => se,
        Err(e) => {
            if find_diagnostic(&e).is_some() {
                return e;
            }
            return e.context(at_file("evaluation failed".to_owned()).bounded());
        }
    };

    // An error inside a Starlark plugin's code is located at the user's call
    // that led into it, because that is the code the user can fix. The message
    // starts with the plugin's own site, named `@<plugin>/<path>`, and the
    // traceback keeps every frame.
    let is_plugin = |s: &starlark::codemap::FileSpan| {
        crate::pluginbuildfile::scripted::is_module_name(s.filename())
    };
    let (span, plugin_site) = match se.span() {
        Some(own) if is_plugin(own) => (
            se.call_stack()
                .frames
                .iter()
                .rev()
                .filter_map(|f| f.location.as_ref())
                .find(|l| !is_plugin(l))
                .cloned(),
            Some(format!("{}:{}", own.filename(), own.resolve_span().begin)),
        ),
        own => (own.cloned(), None),
    };
    let at = span.as_ref().map(|span| {
        let resolved = span.resolve_span();
        let line = |l: usize| u32::try_from(l + 1).unwrap_or(u32::MAX);
        let span_file = rel_display(root, Path::new(span.filename()));
        let loc = SourceLoc::checked(
            span_file.clone(),
            line(resolved.begin.line),
            line(resolved.begin.column),
        );
        let snippet = (resolved.begin.line..=resolved.end.line)
            .map_while(|l| span.file.line_span_opt(l))
            .map(|s| span.file.source_span(s).trim_end_matches(['\n', '\r']))
            .collect::<Vec<_>>()
            .join("\n");
        (loc, span_file, resolved.begin, snippet)
    });

    let mut message = error_text(&se);
    if let Some(site) = plugin_site {
        message = format!("{site}: {message}");
    }
    // The calls that led to the error, such as those of a macro or a matrix
    // cell. The layout is that of starlark's traceback, with each file relative
    // to the workspace.
    let frames = &se.call_stack().frames;
    if !frames.is_empty() {
        message.push_str("\nTraceback (most recent call last):");
        let mut caller = "<module>";
        for frame in frames {
            let entry = match &frame.location {
                Some(loc) => {
                    let at = loc.resolve().begin_file_line();
                    let file = rel_display(root, Path::new(&at.file));
                    let line = loc.file.source_line_at_pos(loc.span.begin()).trim();
                    format!("\n  * {file}:{}, in {caller}\n      {line}", at.line + 1)
                }
                None => format!("\n  File <builtin>, in {caller}"),
            };
            message.push_str(&entry);
            caller = &frame.name;
        }
    }
    let site = match &at {
        Some((Ok(loc), ..)) => loc.to_string(),
        Some((Err(_), span_file, begin, _)) => format!("{span_file}:{begin}"),
        None => rel.clone(),
    };
    let (loaded, plugin, cancelled) = match se.kind() {
        ErrorKind::Other(inner) | ErrorKind::Native(inner) => (
            find_diagnostic(inner).cloned(),
            hcore::hmemoizer::downcast_chain_ref::<PluginEvalFailed>(inner).is_some(),
            hplugin::error::is_cancelled(inner),
        ),
        _ => (None, false, false),
    };
    // A cancelled call, such as the evaluation of a plugin, stays a
    // cancellation. When a plugin does not evaluate, return the plugin's own
    // error, whichever BUILD file called it first. The run keeps one record of
    // it, which then has the same text in every run.
    let se = if cancelled || plugin {
        match se.into_kind() {
            ErrorKind::Other(inner) | ErrorKind::Native(inner) => return inner,
            kind => starlark::Error::new_kind(kind),
        }
    } else {
        se
    };
    if let Some(mut d) = loaded
        && let ErrorKind::Other(inner) | ErrorKind::Native(inner) = se.into_kind()
    {
        // Put the load site in the message of the loaded file, as a traceback
        // is. A renderer prints only the diagnostic, so it would never show a
        // context that names the site. The new diagnostic wraps the loaded
        // file's error, so its typed frames (the file that failed) stay.
        d.message.push_str(&format!("\nload() at {site}"));
        return inner.context(d.bounded());
    }

    let d = match at {
        Some((Ok(loc), _, _, snippet)) => Diagnostic::new(Stage::Eval, message)
            .with_location(loc)
            .with_snippet(snippet),
        // No span at all: the file alone.
        None => at_file(message),
        // Outside the workspace: the position goes in the text, because a
        // location is always relative to the workspace.
        Some((Err(_), ..)) => Diagnostic::new(Stage::Eval, format!("{site}: {message}")),
    };
    anyhow::Error::new(d.bounded())
}

/// [`parse_build_file`] for source that is already read, named `name` in spans
/// and errors. The lint check reads a sandbox file and names it by its
/// workspace-relative path. The dialect is the same as for evaluation.
pub(crate) fn parse_build_source(name: &str, src: String) -> anyhow::Result<AstModule> {
    AstModule::parse(name, src, &hxstarlark_fmt::DIALECT).map_err(starlark::Error::into_anyhow)
}

/// Resolve a `load()` path argument to an absolute filesystem path, rejecting
/// any path that would resolve outside the workspace root.
///
/// Accepts:
///   `//pkg/...`     absolute, relative to workspace root
///   `./rel/...`     relative to `current_pkg`'s directory
///   `../rel/...`    relative to `current_pkg`'s directory (walks up via `..`)
///
/// Uses [`hmodel::htpkg::join_rel_checked`], the same boundary check as `fs.file`
/// and `fs.glob`. So a path such as `load("../../../../etc/hosts")` fails and no
/// file outside the workspace is parsed as Starlark.
pub(crate) fn resolve_load_target(
    root: &Path,
    current_pkg: &str,
    path: &str,
) -> anyhow::Result<PathBuf> {
    let rel_from_root = if let Some(rel) = path.strip_prefix("//") {
        if rel.is_empty() {
            anyhow::bail!("load() path must not be empty after `//`");
        }
        hmodel::htpkg::join_rel_checked("", rel)
    } else if path.starts_with("./") || path.starts_with("../") {
        hmodel::htpkg::join_rel_checked(current_pkg, path)
    } else {
        anyhow::bail!("load() path must start with `//`, `./`, or `../`, got `{path}`");
    }
    .with_context(|| format!("resolving load() path `{path}`"))?;
    // `join_rel_checked` keeps a trailing slash, so that `fs.glob` can tell a directory
    // path from a file path. `load()` does not need that. With a trailing slash on the
    // path of a file, `std::fs::metadata` fails with "not a directory".
    Ok(root.join(rel_from_root.trim_end_matches('/')))
}

/// List every file in `dir` whose name matches any of `patterns`. The result is
/// sorted, so the order is the same in every run. Returns IO errors, including
/// "directory does not exist".
pub(crate) fn find_build_files(
    walker: &CachedWalker,
    dir: &Path,
    patterns: &[glob::Pattern],
) -> anyhow::Result<Vec<PathBuf>> {
    // Read through the shared walker: an unchanged package dir needs no `readdir`.
    // The listing is already sorted by name. Only regular files match, so a
    // symlinked BUILD is not a build file here.
    let listing = walker
        .read_dir(dir)
        .with_context(|| format!("reading {}", dir.display()))?;
    Ok(listing
        .entries
        .iter()
        .filter(|e| e.kind == EntryKind::File)
        .filter(|e| patterns.iter().any(|p| p.matches(&e.name)))
        .map(|e| dir.join(&e.name))
        .collect())
}

fn eval_file(path: &Path, pkg: &str, loader: &BuildFileLoader) -> anyhow::Result<RunResult> {
    let ast = parse_build_file(path)?;
    // A normal build does not capture provenance, because that walks the call
    // stack for each target().
    eval_ast(ast, pkg, loader, false)
}

/// Parse `content` as a BUILD file named `filename` and evaluate it. The LSP uses
/// it to evaluate editor buffers, which may be unsaved. `capture_provenance` is
/// on, so each target records its source call sites.
pub(crate) fn eval_source(
    filename: &str,
    content: String,
    pkg: &str,
    loader: &BuildFileLoader,
) -> anyhow::Result<RunResult> {
    let ast: AstModule = AstModule::parse(filename, content, &hxstarlark_fmt::DIALECT)
        .map_err(starlark::Error::into_anyhow)?;
    eval_parsed(ast, pkg, loader)
}

/// [`eval_source`] for a buffer that the caller has already parsed. The LSP keeps
/// the AST for its own analysis and passes a clone to evaluation, which is
/// cheaper than parsing the buffer again.
pub(crate) fn eval_parsed(
    ast: AstModule,
    pkg: &str,
    loader: &BuildFileLoader,
) -> anyhow::Result<RunResult> {
    eval_ast(ast, pkg, loader, true)
}

/// The name closest to `name` among `candidates`, if any is a plausible typo.
pub(crate) fn closest<'a>(
    name: &str,
    candidates: impl Iterator<Item = &'a str>,
) -> Option<&'a str> {
    candidates
        .map(|c| (strsim::levenshtein(name, c), c))
        .filter(|(d, c)| *d <= 2.max(name.len().max(c.len()) / 3))
        .min()
        .map(|(_, c)| c)
}

/// Every `heph.<plugin>.<fn>` a BUILD file names must exist. This is checked
/// against the registry before evaluation, so the error for an unknown plugin or
/// function gives the file, the line and the names that exist. Starlark itself
/// would only say "object has no attribute".
///
/// The static namespaces
/// ([`STATIC_NAMESPACES`](hplugin::function::STATIC_NAMESPACES)) belong to no
/// plugin. `heph.types.<alias>` and `heph.types.<driver…>.Kwargs` are checked
/// against the aliases and `kwargs`. Evaluation checks `heph.core.*`. A file that
/// binds `heph` itself is not checked.
pub(crate) fn check_function_refs(
    ast: &AstModule,
    registry: &FunctionRegistry,
    kwargs: &crate::pluginbuildfile::types::DriverKwargs,
) -> anyhow::Result<()> {
    use crate::pluginbuildfile::ast::{bound_names, walk_expr};
    use crate::pluginbuildfile::types;
    use starlark::syntax::ast::Expr;

    if bound_names(ast).contains("heph") {
        return Ok(());
    }
    // `heph.types.a.b.c` → `["a", "b", "c"]`. `None` for anything else, and for
    // `heph.types` alone. It checks the chain before it allocates, because every
    // `Dot` node of the file comes through here.
    fn types_path(e: &starlark::syntax::ast::AstExpr) -> Option<Vec<&str>> {
        // Go down to the root. Record the depth and the segment right after the
        // root.
        let mut depth = 0usize;
        let mut first = None;
        let mut cur = e;
        while let Expr::Dot(inner, name) = &cur.node {
            depth += 1;
            first = Some(name.node.as_str());
            cur = inner;
        }
        match &cur.node {
            Expr::Identifier(id) if id.node.ident == "heph" => {}
            _ => return None,
        }
        if depth < 2 || first != Some(types::NAMESPACE) {
            return None;
        }
        let mut segs = Vec::with_capacity(depth - 1);
        let mut cur = e;
        while let Expr::Dot(inner, name) = &cur.node {
            if matches!(&inner.node, Expr::Dot(..)) {
                segs.push(name.node.as_str());
            }
            cur = inner;
        }
        segs.reverse();
        Some(segs)
    }
    // The plugin that `heph.<plugin>` names.
    fn plugin_ref(e: &starlark::syntax::ast::AstExpr) -> Option<&str> {
        match &e.node {
            Expr::Dot(inner, plugin) => match &inner.node {
                Expr::Identifier(id) if id.node.ident == "heph" => Some(plugin.node.as_str()),
                _ => None,
            },
            _ => None,
        }
    }
    let mut problem: Option<String> = None;
    ast.statement().visit_expr(|top| {
        walk_expr(top, &mut |e| {
            if problem.is_some() {
                return;
            }
            // The outermost node of a `heph.types.…` chain is visited first, so
            // the whole path is checked before any prefix of it.
            if let Some(path) = types_path(e) {
                if let Some(why) = kwargs.unknown_member(&path) {
                    let at = ast.file_span(e.span);
                    problem = Some(format!(
                        "{at}: heph.{}.{}: {why}",
                        types::NAMESPACE,
                        path.join(".")
                    ));
                }
                return;
            }
            let (plugin, func, span) = match &e.node {
                Expr::Dot(inner, func) if plugin_ref(inner).is_some() => {
                    (plugin_ref(inner), Some(func.node.as_str()), e.span)
                }
                _ => (plugin_ref(e), None, e.span),
            };
            let Some(plugin) = plugin else {
                return;
            };
            if hplugin::function::STATIC_NAMESPACES.contains(&plugin) {
                return;
            }
            let at = ast.file_span(span);
            // Only the modules of a plugin have `heph.plugin`, never a BUILD
            // file.
            if plugin == PLUGIN_NAMESPACE {
                problem = Some(format!(
                    "{at}: heph.{PLUGIN_NAMESPACE} is only defined inside a plugin module"
                ));
                return;
            }
            let display = match func {
                Some(f) => format!("heph.{plugin}.{f}"),
                None => format!("heph.{plugin}"),
            };
            let Some((_, fns)) = registry.plugins().find(|(p, _)| *p == plugin) else {
                if let Some(why) = registry.why_left_out(plugin) {
                    problem = Some(format!("{at}: {display}: {why}"));
                    return;
                }
                let known: Vec<&str> = registry.plugins().map(|(p, _)| p).collect();
                let hint = closest(plugin, known.iter().copied())
                    .map(|c| format!(" (did you mean \"{c}\"?)"))
                    .unwrap_or_default();
                problem = Some(format!(
                    "{at}: {display}: no plugin named \"{plugin}\"{hint}; plugins with \
                     functions: {}. A plugin's functions exist once the workspace configures \
                     it: add its entry to `plugins:` in `.hephconfig`. See `heph inspect \
                     functions`",
                    if known.is_empty() {
                        "(none)".to_string()
                    } else {
                        known.join(", ")
                    }
                ));
                return;
            };
            if let Some(func) = func
                && !fns.contains_key(func)
            {
                let known: Vec<&str> = fns.keys().map(String::as_str).collect();
                let hint = closest(func, known.iter().copied())
                    .map(|c| format!(" Did you mean \"{c}\"?"))
                    .unwrap_or_default();
                problem = Some(format!(
                    "{at}: {display}: plugin \"{plugin}\" has no function \"{func}\"; \
                     available: {}.{hint}",
                    known.join(", ")
                ));
            }
        });
    });
    match problem {
        Some(p) => Err(anyhow::anyhow!(p)),
        None => Ok(()),
    }
}

fn eval_ast(
    ast: AstModule,
    pkg: &str,
    loader: &BuildFileLoader,
    capture_provenance: bool,
) -> anyhow::Result<RunResult> {
    check_function_refs(&ast, &loader.registry, &loader.kwargs)?;
    let globals = loader.globals();

    let targets = std::rc::Rc::new(std::cell::RefCell::new(vec![]));
    let states = std::rc::Rc::new(std::cell::RefCell::new(vec![]));

    // A starlark module lives in a temp heap: evaluate into the module, freeze it
    // inside the closure and return the frozen result. The `targets` and `states`
    // sinks are owned outside, so they stay after the closure drops `extra`.
    let frozen = Module::with_temp_heap(|module| -> anyhow::Result<FrozenModule> {
        let extra = Extra::Package(PackageEval {
            pkg,
            root: &loader.root,
            registry: &loader.registry,
            cancel: &loader.cancel,
            cell: std::cell::RefCell::new(None),
            capture_provenance,
            source_file: std::cell::RefCell::default(),
            kwargs: &loader.kwargs,
            on_target: {
                let targets = targets.clone();
                Box::new(move |p| {
                    targets.borrow_mut().push(p);

                    Ok(())
                })
            },
            on_state: {
                let states = states.clone();
                Box::new(move |p| {
                    states.borrow_mut().push(p);

                    Ok(())
                })
            },
            list_packages: {
                let packages = Arc::clone(&loader.packages);
                Box::new(move || packages.get())
            },
        });
        let scoped = ScopedLoader {
            inner: loader,
            current_pkg: pkg,
        };
        let mut eval = Evaluator::new(&module);
        eval.extra = Some(&extra);
        eval.set_loader(&scoped);

        eval.eval_module(ast, globals)
            .map_err(StarlarkError::into_anyhow)?;
        // Drop the evaluator (and its borrow of `module`) before freezing.
        drop(eval);
        module
            .freeze()
            .map_err(anyhow::Error::from)
            .context("freezing starlark module")
    })?;

    let targets = std::rc::Rc::try_unwrap(targets)
        .map_err(|_rc| anyhow::anyhow!("targets Rc still has outstanding references after eval"))?
        .into_inner();
    let states = std::rc::Rc::try_unwrap(states)
        .map_err(|_rc| anyhow::anyhow!("states Rc still has outstanding references after eval"))?
        .into_inner();

    Ok(RunResult::new(targets, states, frozen))
}

#[cfg(test)]
pub(crate) mod tests {
    use super::*;
    use crate::pluginbuildfile::provider::FunctionSource;
    use hcore::htvalue::signature::Param;
    use hplugin::function::{DeclaredState, DeclaredTarget, FnOutcome};
    use std::fs;
    use tempfile::tempdir;

    fn named(name: &str, driver: &str) -> OnTargetPayload {
        OnTargetPayload {
            name: name.to_string(),
            driver: driver.to_string(),
            labels: vec![],
            transitive: Sandbox::default(),
            approval: Approval::default(),
            config: HashMap::new(),
            meta: None,
            provenance: vec![],
            site: DeclSite::default(),
        }
    }

    fn result_of(targets: Vec<OnTargetPayload>) -> RunResult {
        let mut result = empty_run_result().expect("empty result");
        result.targets = targets;
        result
    }

    #[test]
    fn target_lookup_matches_the_first_exact_name() {
        let result = result_of(vec![
            named("ab", "d1"),
            named("b", "d2"),
            named("a", "d3"),
            named("a", "d4"),
            named("", "d5"),
            named("é", "d6"),
        ]);
        // A name that is a prefix of another does not match it, and the reverse.
        assert_eq!(result.target("ab").map(|t| t.driver.as_str()), Some("d1"));
        // For a duplicate name, the first declared target is found, as by a scan.
        assert_eq!(result.target("a").map(|t| t.driver.as_str()), Some("d3"));
        assert_eq!(result.target("b").map(|t| t.driver.as_str()), Some("d2"));
        assert_eq!(result.target("").map(|t| t.driver.as_str()), Some("d5"));
        assert_eq!(result.target("é").map(|t| t.driver.as_str()), Some("d6"));
        for missing in ["abc", "A", "c", "aa", " a", "e"] {
            assert!(result.target(missing).is_none(), "{missing:?} matched");
        }
        // The index does not change the listing order.
        let order: Vec<&str> = result.targets.iter().map(|t| t.driver.as_str()).collect();
        assert_eq!(order, ["d1", "d2", "d3", "d4", "d5", "d6"]);
    }

    #[test]
    fn target_lookup_on_empty_and_merged_results() {
        assert!(result_of(vec![]).target("a").is_none());

        // When two files of a package declare an identical target, the target of
        // the earlier file is kept at its position.
        let parts = [
            Arc::new(result_of(vec![named("x", "d"), named("y", "y")])),
            Arc::new(result_of(vec![named("w", "w"), named("x", "d")])),
        ];
        let merged = merge_pkg_results(Path::new("/"), "p", &parts).expect("merge");
        assert_eq!(merged.target("x").map(|t| t.driver.as_str()), Some("d"));
        assert_eq!(merged.target("w").map(|t| t.driver.as_str()), Some("w"));
        assert_eq!(merged.target("y").map(|t| t.driver.as_str()), Some("y"));
        assert!(merged.target("z").is_none());
        let order: Vec<&str> = merged.targets.iter().map(|t| t.name.as_str()).collect();
        assert_eq!(order, ["x", "y", "w"]);

        // A different declaration of the same name fails the package.
        let parts = [
            Arc::new(result_of(vec![named("x", "first")])),
            Arc::new(result_of(vec![named("x", "second")])),
        ];
        let err = merge_pkg_results(Path::new("/"), "p", &parts).unwrap_err();
        assert!(
            format!("{err:#}").contains("//p:x is declared twice with different configs"),
            "{err:#}"
        );
    }

    fn hovers() -> BuiltinHovers {
        BuiltinHovers::new(
            &build_globals(
                &FunctionRegistry::default(),
                &crate::pluginbuildfile::types::DriverKwargs::default(),
            )
            .documentation(),
        )
    }

    #[test]
    fn builtin_call_hovers_render_real_signatures() {
        let hovers = hovers();

        // Without a driver, the hover shows the real args, the `**config`
        // catch-all and the returned address. Starlark's own rendering would be
        // `def target(*args, **kwargs) -> None`.
        let target = hovers.target(None);
        assert!(target.contains("name"), "names base arg: {target}");
        assert!(target.contains("driver"), "names driver arg: {target}");
        assert!(target.contains("**config"), "shows config kwargs: {target}");
        assert!(!target.contains("**kwargs"), "no raw kwargs: {target}");
        // The hover keeps the real docstring.
        assert!(target.contains("Declare a build target"), "doc: {target}");
        // Each base field shows its own doc.
        assert!(
            target.contains("Target name (required)."),
            "base field doc: {target}"
        );

        let ps = hovers.provider_state(None);
        assert!(ps.contains("provider"), "names provider arg: {ps}");
        assert!(ps.contains("**state"), "shows state kwargs: {ps}");
        assert!(!ps.contains("**kwargs"), "no raw kwargs: {ps}");
    }

    #[test]
    fn builtin_call_hovers_narrow_to_the_selected_driver() {
        let schema = DriverSchema {
            accepts_deferred: false,
            fields: vec![
                hplugin::driver::DriverField {
                    name: "cmd".to_string(),
                    ty: ParamType::String,
                    doc: "Command line to run.".to_string(),
                    required: true,
                    deferred: false,
                },
                hplugin::driver::DriverField {
                    name: "verbose".to_string(),
                    ty: ParamType::Bool,
                    doc: "Echo the command.".to_string(),
                    required: false,
                    deferred: false,
                },
            ],
        };
        let md = hovers().target(Some(("exec", &schema)));

        // The driver's fields replace the catch-all in the prototype and in the
        // parameter docs, and show whether they are required.
        assert!(!md.contains("**config"), "catch-all replaced: {md}");
        assert!(md.contains("cmd"), "prototype names the field: {md}");
        assert!(md.contains("Command line to run."), "field doc: {md}");
        assert!(md.contains("Echo the command."), "optional field doc: {md}");
        assert!(md.contains("verbose"), "optional field: {md}");
        // A driver only narrows the config keys. Every field of `target` itself
        // is still there, with its doc.
        for base in target_base_fields() {
            assert!(
                md.contains(&base.name),
                "keeps base arg {}: {md}",
                base.name
            );
            assert!(md.contains(&base.doc), "keeps base doc {}: {md}", base.name);
        }
        // The reader must be able to tell `name`, which is always there, from
        // `cmd`, which is there because this target uses `exec`.
        assert!(
            md.contains("*The fields above are `target`'s own, then the `exec` driver's config.*"),
            "attributes each half of the blend: {md}"
        );
    }

    #[test]
    fn builtin_call_hovers_say_so_when_a_driver_takes_no_config() {
        // Several real drivers take no config and return
        // `DriverSchema::default()`. The hover must say so, and must still show
        // the fields of `target` itself.
        let md = hovers().target(Some(("bare", &DriverSchema::default())));
        assert!(!md.contains("**config"), "catch-all replaced: {md}");
        assert!(md.contains("name"), "keeps base args: {md}");
        assert!(
            md.contains("`bare` driver takes no config"),
            "says the driver takes nothing: {md}"
        );
    }

    #[test]
    fn builtin_call_hovers_narrow_to_the_selected_provider() {
        let schema = hplugin::provider::StateSchema {
            fields: vec![hplugin::provider::StateField {
                name: "go_codegen_root".to_string(),
                ty: ParamType::Bool,
                doc: "Treat this package as a codegen root.".to_string(),
                required: false,
            }],
        };
        let md = hovers().provider_state(Some(("go", &schema)));
        assert!(!md.contains("**state"), "catch-all replaced: {md}");
        assert!(md.contains("go_codegen_root"), "names the field: {md}");
        assert!(
            md.contains("Treat this package as a codegen root."),
            "field doc: {md}"
        );
        assert!(md.contains("provider"), "keeps the base arg: {md}");
        assert!(
            md.contains(
                "*The fields above are `provider_state`'s own, then the `go` provider's state.*"
            ),
            "attributes each half of the blend: {md}"
        );
    }

    #[test]
    fn approval_bool_shorthand() {
        let on = approval_from(htvalue::Value::Bool(true)).expect("parse");
        assert!(on.required);
        assert!(on.notice.is_empty());

        let off = approval_from(htvalue::Value::Bool(false)).expect("parse");
        assert!(!off.required);
    }

    #[test]
    fn approval_absent_defaults_off() {
        let a = approval_from(htvalue::Value::Null()).expect("parse");
        assert_eq!(a, Approval::default());
        assert!(!a.required);
    }

    #[test]
    fn approval_map_form_with_notice() {
        let v = htvalue::Value::Map(HashMap::from([
            ("required".to_string(), htvalue::Value::Bool(true)),
            (
                "notice".to_string(),
                htvalue::Value::List(vec![
                    htvalue::Value::String("plan".to_string()),
                    htvalue::Value::String("diff".to_string()),
                ]),
            ),
        ]));
        let a = approval_from(v).expect("parse");
        assert!(a.required);
        assert_eq!(a.notice, vec!["plan".to_string(), "diff".to_string()]);
    }

    #[test]
    fn approval_map_required_defaults_false() {
        let v = htvalue::Value::Map(HashMap::from([(
            "notice".to_string(),
            htvalue::Value::List(vec![htvalue::Value::String("plan".to_string())]),
        )]));
        let a = approval_from(v).expect("parse");
        assert!(!a.required);
        assert_eq!(a.notice, vec!["plan".to_string()]);
    }

    #[test]
    fn approval_unknown_key_is_rejected() {
        let v = htvalue::Value::Map(HashMap::from([(
            "requierd".to_string(), // a typo must fail, not turn the approval off
            htvalue::Value::Bool(true),
        )]));
        let err = approval_from(v).unwrap_err();
        assert_eq!(
            format!("{err:#}"),
            "approval: unknown option `requierd`; did you mean `required`? \
             (valid options: required, notice)"
        );
    }

    #[test]
    fn approval_required_wrong_type_is_rejected() {
        let v = htvalue::Value::Map(HashMap::from([(
            "required".to_string(),
            htvalue::Value::String("yes".to_string()),
        )]));
        assert!(approval_from(v).is_err());
    }

    /// Two packages that load the same shared file at the same time must evaluate
    /// it only once.
    ///
    /// `file_cache` only checks and then inserts. Without [`LoadRegistry`], every
    /// concurrent package would evaluate every shared macro file again. The test
    /// counts evaluations at the registry, because the size of `file_cache` does
    /// not show how many times a file was evaluated.
    #[test]
    fn concurrent_packages_evaluate_a_shared_load_once() {
        let dir = tempdir().unwrap();
        let root = dir.path();
        // The shared file is slow enough that both packages are inside
        // `load_file` at the same time, which is the case being tested.
        fs::write(
            root.join("shared.BUILD"),
            "N = len([x for x in range(400000)])\n",
        )
        .unwrap();
        for pkg in ["a", "b"] {
            let p = root.join(pkg);
            fs::create_dir_all(&p).unwrap();
            fs::write(
                p.join("BUILD"),
                "load(\"//shared.BUILD\", \"N\")\ntarget(name = \"t\", driver = \"d\")\n",
            )
            .unwrap();
        }

        let provider = Arc::new(Provider {
            root: root.to_path_buf(),
            build_file_patterns: vec![glob::Pattern::new("BUILD").unwrap()],
            ..Provider::default()
        });

        // Both loaders share the provider's caches and load registry, exactly as
        // two concurrent `run_pkg` calls do.
        std::thread::scope(|s| {
            for pkg in ["a", "b"] {
                s.spawn(enclose!((provider) move || {
                    run_pkg_blocking(&provider, pkg).expect("evaluate package");
                }));
            }
        });

        assert!(
            provider
                .file_cache
                .lock()
                .unwrap()
                .contains_key(&root.join("shared.BUILD")),
            "the shared file must be cached",
        );
        // There are three files: `a/BUILD`, `b/BUILD` and `shared.BUILD`. Three
        // evaluations means one for each. Four means that the shared file was
        // evaluated twice.
        assert_eq!(
            provider.loads.started(),
            3,
            "the shared file must be evaluated once, not once per package",
        );
    }

    /// Another chain can evaluate and release a shared file between this chain's
    /// cache miss and its claim. The file must not be evaluated again.
    ///
    /// The claim is granted, because the other chain is gone and nothing holds the
    /// file. Without a second cache check after the claim, the file is evaluated
    /// twice. If it changed in between, two packages see two versions of it.
    ///
    /// `concurrent_packages_evaluate_a_shared_load_once` does not cover this,
    /// because its shared file is slow. Here a hook runs package `b` to its end
    /// between the cache miss and the claim of package `a`, so the test does not
    /// depend on timing.
    #[test]
    fn a_shared_load_finished_between_miss_and_claim_is_not_evaluated_again() {
        let dir = tempdir().unwrap();
        let root = dir.path();
        let shared = root.join("shared.BUILD");
        fs::write(&shared, "N = 1\n").unwrap();
        for pkg in ["a", "b"] {
            let p = root.join(pkg);
            fs::create_dir_all(&p).unwrap();
            fs::write(
                p.join("BUILD"),
                "load(\"//shared.BUILD\", \"N\")\ntarget(name = \"t\", driver = \"d\")\n",
            )
            .unwrap();
        }

        let provider = Arc::new(Provider {
            root: root.to_path_buf(),
            build_file_patterns: vec![glob::Pattern::new("BUILD").unwrap()],
            ..Provider::default()
        });

        // `a` misses the cache for the shared file. Before `a` claims the file,
        // `b` evaluates it, caches it and releases it.
        provider.loads.set_before_claim_hook(
            shared.clone(),
            enclose!((provider) move || {
                run_pkg_blocking(&provider, "b").expect("evaluate package b");
            }),
        );
        run_pkg_blocking(&provider, "a").expect("evaluate package a");

        // `a/BUILD`, `b/BUILD` and `shared.BUILD`, once each. Four means that
        // both packages evaluated the shared file.
        assert_eq!(
            provider.loads.started(),
            3,
            "the shared file must be evaluated once, not again by the chain that missed before it was cached",
        );
    }

    /// A `load()` cycle split across two chains must still report a cycle.
    ///
    /// `a.BUILD` loads `b.BUILD` and `b.BUILD` loads `a.BUILD`, with one chain
    /// starting at each. Neither chain has the whole cycle, so the `in_flight` set
    /// of a loader cannot see it. Without the check of the wait-for graph, the two
    /// chains wait for each other forever.
    #[test]
    fn a_load_cycle_across_two_chains_reports_a_cycle_rather_than_hanging() {
        let dir = tempdir().unwrap();
        let root = dir.path();
        fs::write(root.join("a.BUILD"), "load(\"//b.BUILD\", \"B\")\nA = B\n").unwrap();
        fs::write(root.join("b.BUILD"), "load(\"//a.BUILD\", \"A\")\nB = A\n").unwrap();
        for (pkg, first) in [("pa", "a"), ("pb", "b")] {
            let p = root.join(pkg);
            fs::create_dir_all(&p).unwrap();
            fs::write(
                p.join("BUILD"),
                format!(
                    "load(\"//{first}.BUILD\", \"{}\")\ntarget(name = \"t\", driver = \"d\")\n",
                    first.to_uppercase()
                ),
            )
            .unwrap();
        }

        let provider = Arc::new(Provider {
            root: root.to_path_buf(),
            build_file_patterns: vec![glob::Pattern::new("BUILD").unwrap()],
            ..Provider::default()
        });

        let (tx, rx) = std::sync::mpsc::channel();
        std::thread::scope(|s| {
            for pkg in ["pa", "pb"] {
                s.spawn(enclose!((provider, tx) move || {
                    // The receiver outlives the scope, so the send cannot fail.
                    // Ignore the result, so that the thread never panics.
                    let _sent = tx.send(run_pkg_blocking(&provider, pkg).is_err());
                }));
            }
            drop(tx);
            // Both must answer. A timeout here means that they deadlocked.
            for _ in 0..2 {
                let errored = rx
                    .recv_timeout(std::time::Duration::from_secs(60))
                    .expect("a cross-chain load cycle must error, not deadlock");
                assert!(errored, "a load cycle must be reported as an error");
            }
        });
    }

    fn run_pkg_blocking(provider: &Provider, pkg: &str) -> anyhow::Result<Arc<RunResult>> {
        let registry = provider.functions.registry()?;
        let loader = BuildFileLoader::new(
            provider.root.clone(),
            provider.build_file_patterns.clone(),
            provider.file_cache.clone(),
            provider.dir_cache.clone(),
            registry,
            provider.drivers.kwargs()?,
            provider.globals.clone(),
            provider.walker.clone(),
            provider.packages(),
            // Use the provider's own registry and not a new one, because two
            // concurrent `run_pkg` calls share it.
            provider.loads.clone(),
        );
        loader.load_pkg(pkg)
    }

    /// A provider over `root` whose packages are `BUILD` files.
    fn build_provider(root: &Path) -> Provider {
        Provider {
            root: root.to_path_buf(),
            build_file_patterns: vec![glob::Pattern::new("BUILD").unwrap()],
            ..Provider::default()
        }
    }

    /// The request that saw a package fail keeps that failure, so it evaluates the
    /// package once and not once per lookup. Another request evaluates the package
    /// again. Without this, a long-lived engine reports the old error after the
    /// user fixed the file.
    ///
    /// Each case breaks `p` at a different stage, because the caches of the
    /// provider could keep the cause:
    /// - an evaluation error: the file is never cached;
    /// - a merge error after every file evaluated: each file is cached;
    /// - a macro in a `load()`ed helper that evaluated: the helper is cached.
    ///
    /// See <https://github.com/hephbuild/heph/issues/703>.
    #[tokio::test]
    async fn a_failed_package_is_kept_for_its_request_and_evaluated_again_by_the_next() {
        let fixed = r#"target(name = "t", driver = "d")"#;
        let cases: [(&str, &str, &str, &str); 3] = [
            ("parse error", "this is not starlark @#$", "", ""),
            (
                "declared twice",
                "target(name = \"t\", driver = \"d\", url = \"a\")\n\
                 target(name = \"t\", driver = \"d\", url = \"b\")\n",
                "",
                "",
            ),
            (
                "broken helper",
                "load(\"//defs.BUILD\", \"mk\")\nmk()\n",
                "def mk():\n    fail(\"broken macro\")\n",
                "def mk():\n    target(name = \"t\", driver = \"d\")\n",
            ),
        ];
        for (case, broken, helper, helper_fixed) in cases {
            let dir = tempdir().unwrap();
            let root = dir.path();
            fs::create_dir_all(root.join("p")).unwrap();
            fs::write(root.join("p/BUILD"), broken).unwrap();
            fs::write(root.join("defs.BUILD"), helper).unwrap();
            let provider = build_provider(root);

            assert!(
                provider.run_pkg_for("p", "req-1").await.is_err(),
                "{case}: fails"
            );

            fs::write(root.join("defs.BUILD"), helper_fixed).unwrap();
            if helper_fixed.is_empty() {
                fs::write(root.join("p/BUILD"), fixed).unwrap();
            }

            assert!(
                provider.run_pkg_for("p", "req-1").await.is_err(),
                "{case}: the request that saw the failure keeps it",
            );
            let res = provider
                .run_pkg_for("p", "req-2")
                .await
                .unwrap_or_else(|e| panic!("{case}: the next request sees the fix: {e:#}"));
            assert!(
                res.target("t").is_some(),
                "{case}: evaluated the fixed file"
            );
        }
    }

    /// A package that evaluated is kept for the life of the provider and shared by
    /// all requests. Only a failure belongs to one request.
    #[tokio::test]
    async fn an_evaluated_package_is_shared_across_requests() {
        let dir = tempdir().unwrap();
        let root = dir.path();
        fs::create_dir_all(root.join("p")).unwrap();
        fs::write(root.join("p/BUILD"), r#"target(name = "t", driver = "d")"#).unwrap();
        let provider = build_provider(root);

        let first = provider.run_pkg_for("p", "req-1").await.unwrap();
        let second = provider.run_pkg_for("p", "req-2").await.unwrap();
        assert!(Arc::ptr_eq(&first, &second), "one evaluation serves both");
    }

    /// A registry with the real `fs` plugin functions, so `heph.fs.glob` works in
    /// these unit tests, which run the buildfile provider without an engine.
    fn fs_registry() -> Arc<FunctionRegistry> {
        let mut reg = FunctionRegistry::default();
        reg.insert(
            "fs",
            hbuiltins::pluginfs::functions(
                &Arc::new(hwalk::Ignore::default()),
                &Arc::new(CachedWalker::disabled()),
            ),
        )
        .expect("register the fs functions");
        Arc::new(reg)
    }

    pub(crate) fn source_loader(root: PathBuf) -> BuildFileLoader {
        source_loader_with(root, crate::pluginbuildfile::types::DriverKwargs::empty())
    }

    /// [`source_loader`] whose BUILD files see `registry`'s functions.
    pub(crate) fn registry_loader(
        root: PathBuf,
        registry: Arc<FunctionRegistry>,
    ) -> BuildFileLoader {
        let patterns = vec![glob::Pattern::new("BUILD").unwrap()];
        let walker = Arc::new(CachedWalker::disabled());
        BuildFileLoader::new(
            root.clone(),
            patterns.clone(),
            Arc::new(Mutex::new(HashMap::new())),
            Arc::new(Mutex::new(HashMap::new())),
            registry,
            crate::pluginbuildfile::types::DriverKwargs::empty(),
            Arc::new(OnceLock::new()),
            Arc::clone(&walker),
            Arc::new(PackageList::new(
                root,
                patterns,
                Arc::new(hwalk::Ignore::default()),
                walker,
            )),
            Arc::default(),
        )
    }

    /// [`source_loader`], exposing `kwargs` as `heph.types.<driver>.Kwargs`.
    pub(crate) fn source_loader_with(
        root: PathBuf,
        kwargs: Arc<crate::pluginbuildfile::types::DriverKwargs>,
    ) -> BuildFileLoader {
        let patterns = vec![glob::Pattern::new("BUILD").unwrap()];
        let walker = Arc::new(CachedWalker::disabled());
        BuildFileLoader::new(
            root.clone(),
            patterns.clone(),
            Arc::new(Mutex::new(HashMap::new())),
            Arc::new(Mutex::new(HashMap::new())),
            Arc::new(FunctionRegistry::default()),
            kwargs,
            Arc::new(OnceLock::new()),
            Arc::clone(&walker),
            Arc::new(PackageList::new(
                root,
                patterns,
                Arc::new(hwalk::Ignore::default()),
                walker,
            )),
            Arc::default(),
        )
    }

    #[test]
    fn test_provenance_captures_macro_and_target_call_sites() {
        // A user macro declares two targets, and the file declares one directly.
        // Each target must record the call sites that led to it: the inner
        // target() call and, for the macro's targets, the macro call site.
        let tmp = tempdir().unwrap();
        let loader = source_loader(tmp.path().to_path_buf());
        let content = r#"
def my_macro(prefix):
    target(name = prefix + "_a", driver = "exec")
    target(name = prefix + "_b", driver = "exec")

my_macro("m")
target(name = "direct", driver = "exec")
"#;
        let result =
            eval_source("BUILD", content.to_string(), "pkg", &loader).expect("eval_source");

        let by_name: HashMap<&str, &OnTargetPayload> = result
            .targets
            .iter()
            .map(|t| (t.name.as_str(), t))
            .collect();
        assert_eq!(by_name.len(), 3);

        // Each target has at least one provenance frame, and all of them name this BUILD.
        for t in &result.targets {
            assert!(
                !t.provenance.is_empty(),
                "target {} has no provenance",
                t.name
            );
            assert!(t.provenance.iter().all(|f| f.file == "BUILD"));
        }

        // The macro's targets have a frame inside `my_macro` (the target() call) and
        // a frame at module level (the `my_macro("m")` call site, line 6).
        let m_a = by_name["m_a"];
        assert!(
            m_a.provenance.iter().any(|f| f.fn_name == "my_macro"),
            "m_a missing my_macro frame: {:?}",
            m_a.provenance
        );
        assert!(
            m_a.provenance.iter().any(|f| f.line_start == 6),
            "m_a missing macro call site at line 6: {:?}",
            m_a.provenance
        );

        // The direct target's innermost frame is its own call site (line 7), and it
        // is NOT attributed to my_macro.
        let direct = by_name["direct"];
        assert!(direct.provenance.iter().any(|f| f.line_start == 7));
        assert!(direct.provenance.iter().all(|f| f.fn_name != "my_macro"));
    }

    #[test]
    fn test_provenance_off_on_normal_eval() {
        // `eval_file`, the path of a normal build, must not pay for provenance
        // capture.
        let tmp = tempdir().unwrap();
        let pkg_dir = tmp.path().join("p");
        fs::create_dir_all(&pkg_dir).unwrap();
        fs::write(
            pkg_dir.join("BUILD"),
            "target(name=\"t\", driver=\"exec\")\n",
        )
        .unwrap();
        let loader = source_loader(tmp.path().to_path_buf());
        let result = loader.load_pkg("p").unwrap();
        assert_eq!(result.targets.len(), 1);
        assert!(result.targets[0].provenance.is_empty());
    }

    /// f-strings parse and evaluate in a BUILD file and in a file it loads:
    /// both go through [`parse_build_file`], so both are in heph's dialect.
    #[test]
    fn f_strings_evaluate_in_build_and_loaded_files() {
        let tmp = tempdir().unwrap();
        let lib = tmp.path().join("lib");
        fs::create_dir_all(&lib).unwrap();
        fs::write(
            lib.join("defs.star"),
            "def name_of(base, v):\n    return f\"{base}-{v}\"\n",
        )
        .unwrap();
        let pkg = tmp.path().join("p");
        fs::create_dir_all(&pkg).unwrap();
        fs::write(
            pkg.join("BUILD"),
            r#"load("//lib/defs.star", "name_of")
xs = ["a", "b"]
target(name = name_of("tool", 2), driver = "exec")
target(name = f"{xs[0]}_{len(xs)}_{{lit}}", driver = "exec")
"#,
        )
        .unwrap();
        let loader = source_loader(tmp.path().to_path_buf());
        let result = loader.load_pkg("p").expect("load_pkg");
        let mut names: Vec<&str> = result.targets.iter().map(|t| t.name.as_str()).collect();
        names.sort_unstable();
        assert_eq!(names, ["a_2_{lit}", "tool-2"]);
    }

    #[test]
    fn find_build_files_through_enabled_walker_finds_build() {
        // `find_build_files` lists each package directory through the shared
        // `CachedWalker`. This test gives it a walker with its cache enabled.
        let tmp = tempdir().unwrap();
        let dbdir = tempdir().unwrap();
        let pkg = "p";
        let pkg_dir = tmp.path().join(pkg);
        fs::create_dir_all(&pkg_dir).unwrap();
        fs::write(pkg_dir.join("BUILD"), "target(name=\"t\", driver=\"d\")\n").unwrap();

        let provider = Provider {
            root: tmp.path().to_path_buf(),
            walker: Arc::new(CachedWalker::open(&dbdir.path().join("fswalk.db"))),
            ..Provider::default()
        };

        let result = run_pkg_blocking(&provider, pkg).unwrap();
        assert_eq!(result.targets.len(), 1);
        assert_eq!(result.targets[0].name, "t");
    }

    /// A label outside `[A-Za-z0-9_-]+` fails at declaration, and the error names
    /// the target. Without this, the target gets a label that `label(...)` can
    /// never select.
    #[test]
    fn label_outside_the_grammar_fails_the_package() {
        for bad in [
            r#"["//team:foo"]"#,
            r#"["needs review"]"#,
            r#"[""]"#,
            r#""a&b""#,
        ] {
            let tmp_dir = tempdir().unwrap();
            let pkg_path = tmp_dir.path().join("mypkg");
            fs::create_dir_all(&pkg_path).unwrap();
            fs::write(
                pkg_path.join("BUILD"),
                format!(r#"target(name = "t", driver = "d", labels = {bad})"#),
            )
            .unwrap();

            let provider = Provider {
                root: tmp_dir.path().to_path_buf(),
                ..Provider::default()
            };
            let err = run_pkg_blocking(&provider, "mypkg")
                .err()
                .unwrap_or_else(|| panic!("labels = {bad} should not evaluate"));
            let chain = format!("{err:#}");
            assert!(chain.contains("label"), "labels = {bad}: {chain}");
            assert!(
                chain.contains("\"t\""),
                "error must name the target: {chain}"
            );
        }
    }

    #[test]
    fn test_run_file_inner() {
        let tmp_dir = tempdir().unwrap();
        let pkg_name = "mypkg".to_string();
        let pkg_path = tmp_dir.path().join(&pkg_name);
        fs::create_dir_all(&pkg_path).unwrap();

        let build_content = r#"
target(
    name = "mytarget",
    driver = "mydriver",
    labels = ["label1", "label2"],
    config_str = "hello",
    config_int = 42,
    config_bool = True,
    config_float = 1.5,
    config_list = ["a", 1],
)
"#;
        let filename = "BUILD".to_string();
        fs::write(pkg_path.join(&filename), build_content).unwrap();

        let provider = Provider {
            root: tmp_dir.path().to_path_buf(),
            ..Provider::default()
        };

        let result = run_pkg_blocking(&provider, &pkg_name).unwrap();

        assert_eq!(result.targets.len(), 1);
        let target = &result.targets[0];
        assert_eq!(target.name, "mytarget");
        assert_eq!(target.driver, "mydriver");
        assert_eq!(
            target.labels,
            vec!["label1".to_string(), "label2".to_string()]
        );

        if let Some(htvalue::Value::String(s)) = target.config.get("config_str") {
            assert_eq!(s, "hello");
        } else {
            panic!(
                "Expected string for config_str, got {:?}",
                target.config.get("config_str")
            );
        }

        if let Some(htvalue::Value::Int(i)) = target.config.get("config_int") {
            assert_eq!(*i, 42);
        } else {
            panic!(
                "Expected int for config_int, got {:?}",
                target.config.get("config_int")
            );
        }

        if let Some(htvalue::Value::Bool(b)) = target.config.get("config_bool") {
            assert!(*b);
        } else {
            panic!(
                "Expected bool for config_bool, got {:?}",
                target.config.get("config_bool")
            );
        }

        if let Some(htvalue::Value::Float(f)) = target.config.get("config_float") {
            assert_eq!(f.to_bits(), 1.5_f64.to_bits());
        } else {
            panic!(
                "Expected float for config_float, got {:?}",
                target.config.get("config_float")
            );
        }

        if let Some(htvalue::Value::List(l)) = target.config.get("config_list") {
            assert_eq!(l.len(), 2);
            if let htvalue::Value::String(s) = &l[0] {
                assert_eq!(s, "a");
            } else {
                panic!("Expected string in list");
            }
            if let htvalue::Value::Int(i) = &l[1] {
                assert_eq!(*i, 1);
            } else {
                panic!("Expected int in list");
            }
        } else {
            panic!("Expected list for config_list");
        }
    }

    fn make_provider(tmp_dir: &tempfile::TempDir) -> Provider {
        let mut p = Provider {
            root: tmp_dir.path().to_path_buf(),
            ..Provider::default()
        };
        // The functions of the fs plugin, so that `heph.fs.glob` resolves in tests.
        p.functions = FunctionSource::Fixed(fs_registry());
        p
    }

    fn run_transitive(build_content: &str) -> anyhow::Result<Sandbox> {
        let tmp_dir = tempdir().unwrap();
        let pkg_name = "mypkg";
        let pkg_path = tmp_dir.path().join(pkg_name);
        fs::create_dir_all(&pkg_path).unwrap();
        fs::write(pkg_path.join("BUILD"), build_content).unwrap();
        let provider = make_provider(&tmp_dir);
        let result = run_pkg_blocking(&provider, pkg_name)?;
        Ok(result
            .targets
            .first()
            .map(|t| t.transitive.clone())
            .unwrap_or_default())
    }

    #[test]
    fn starlark_eval_error_surfaces_location_and_cause() {
        // The error chain of a Starlark evaluation error must name the symbol
        // that caused it.
        let tmp_dir = tempdir().unwrap();
        let pkg = tmp_dir.path().join("p");
        fs::create_dir_all(&pkg).unwrap();
        fs::write(pkg.join("BUILD"), "X = undefined_symbol\n").unwrap();
        let provider = make_provider(&tmp_dir);
        let err = run_pkg_blocking(&provider, "p").unwrap_err();

        let chain = format!("{err:#}");
        assert!(
            chain.contains("undefined_symbol"),
            "eval error must name the offending symbol: {chain}"
        );
    }

    /// A BUILD file that does not evaluate fails with one `Eval` diagnostic at a
    /// workspace-relative `file:line:col`. It holds starlark's message once, and
    /// the line of the span as its snippet. The error has no `pkg:`, `file:` or
    /// `evaluating` frame, and no absolute path.
    #[test]
    fn eval_error_is_a_diagnostic_at_a_workspace_relative_location() {
        use hplugin::diagnostic::{Stage, find_diagnostic};
        let tmp_dir = tempdir().unwrap();
        let pkg = tmp_dir.path().join("p");
        fs::create_dir_all(&pkg).unwrap();
        fs::write(pkg.join("BUILD"), "A = 1\nX = undefined_symbol\n").unwrap();
        let provider = make_provider(&tmp_dir);
        let err = run_pkg_blocking(&provider, "p").unwrap_err();

        let d = find_diagnostic(&err).unwrap_or_else(|| panic!("a diagnostic: {err:#}"));
        assert_eq!(d.stage, Stage::Eval);
        assert_eq!(d.addr, None, "a file culprit has no target");
        let loc = d.location.as_ref().expect("a location");
        assert_eq!(
            *loc,
            hplugin::diagnostic::SourceLoc::checked("p/BUILD".into(), 2, 5).expect("relative")
        );
        assert_eq!(d.snippet.as_deref(), Some("X = undefined_symbol"));
        assert_eq!(
            d.message.matches("undefined_symbol").count(),
            1,
            "{}",
            d.message
        );

        let chain = format!("{err:#}");
        let abs = tmp_dir.path().display().to_string();
        for leak in ["pkg: `", "file: ", "evaluating", "-->", abs.as_str()] {
            assert!(!chain.contains(leak), "{leak:?} in {chain}");
        }
        assert!(chain.starts_with("p/BUILD:2:5: "), "{chain}");
    }

    /// When a loaded file does not evaluate, the diagnostic is at the error in that
    /// file, and not at the `load()` statement.
    #[test]
    fn failed_load_is_a_diagnostic_in_the_loaded_file() {
        use hplugin::diagnostic::find_diagnostic;
        let tmp_dir = tempdir().unwrap();
        let root = tmp_dir.path();
        fs::write(root.join("defs.BUILD"), "\nN = nope\n").unwrap();
        let pkg = root.join("p");
        fs::create_dir_all(&pkg).unwrap();
        fs::write(pkg.join("BUILD"), "load(\"//defs.BUILD\", \"N\")\n").unwrap();
        let provider = make_provider(&tmp_dir);
        let err = run_pkg_blocking(&provider, "p").unwrap_err();

        let d = find_diagnostic(&err).unwrap_or_else(|| panic!("a diagnostic: {err:#}"));
        let loc = d.location.as_ref().expect("a location");
        assert_eq!(
            *loc,
            hplugin::diagnostic::SourceLoc::checked("defs.BUILD".into(), 2, 5).expect("relative")
        );
        assert!(d.message.contains("nope"), "{}", d.message);
        // The load site is in the message of the diagnostic. A renderer prints
        // only the diagnostic, so an anyhow context around it would be lost.
        let last = d.message.lines().last().unwrap_or_default();
        assert!(last.starts_with("load() at p/BUILD:1:"), "{}", d.message);
        assert_eq!(
            hplugin::diagnostic::cause_frames(&err),
            [d.to_string()],
            "the diagnostic is the whole cause"
        );
    }

    /// A load chain names every load site, innermost first.
    #[test]
    fn a_nested_failed_load_names_each_load_site() {
        use hplugin::diagnostic::find_diagnostic;
        let tmp_dir = tempdir().unwrap();
        let root = tmp_dir.path();
        fs::write(root.join("inner.BUILD"), "N = nope\n").unwrap();
        fs::write(
            root.join("outer.BUILD"),
            "load(\"//inner.BUILD\", \"N\")\nM = N\n",
        )
        .unwrap();
        let pkg = root.join("p");
        fs::create_dir_all(&pkg).unwrap();
        fs::write(pkg.join("BUILD"), "load(\"//outer.BUILD\", \"M\")\n").unwrap();
        let provider = make_provider(&tmp_dir);
        let err = run_pkg_blocking(&provider, "p").unwrap_err();

        let d = find_diagnostic(&err).unwrap_or_else(|| panic!("a diagnostic: {err:#}"));
        let loc = d.location.as_ref().expect("a location");
        assert_eq!(loc.file, "inner.BUILD");
        let sites: Vec<&str> = d
            .message
            .lines()
            .filter(|l| l.starts_with("load() at "))
            .collect();
        assert_eq!(sites.len(), 2, "{}", d.message);
        assert!(
            sites[0].starts_with("load() at outer.BUILD:1:"),
            "{sites:?}"
        );
        assert!(sites[1].starts_with("load() at p/BUILD:1:"), "{sites:?}");
    }

    /// Asserts that the error chain does not hold the absolute path `root`.
    fn assert_no_abs(err: &anyhow::Error, root: &Path) {
        let chain = format!("{err:#}");
        let abs = root.display().to_string();
        assert!(!chain.contains(abs.as_str()), "{chain}");
    }

    /// When a `def` called from a BUILD file fails, the message holds starlark's
    /// traceback. The file of each frame is workspace-relative.
    #[test]
    fn eval_error_in_a_called_def_carries_a_relative_traceback() {
        use hplugin::diagnostic::{Stage, find_diagnostic};
        let tmp_dir = tempdir().unwrap();
        let pkg = tmp_dir.path().join("p");
        fs::create_dir_all(&pkg).unwrap();
        fs::write(pkg.join("BUILD"), "def f():\n    fail(\"boom\")\n\nf()\n").unwrap();
        let provider = make_provider(&tmp_dir);
        let err = run_pkg_blocking(&provider, "p").unwrap_err();

        let d = find_diagnostic(&err).unwrap_or_else(|| panic!("a diagnostic: {err:#}"));
        assert_eq!(d.stage, Stage::Eval);
        let loc = d.location.as_ref().expect("a location");
        assert_eq!(
            (loc.file.as_str(), loc.at.map(|at| at.line)),
            ("p/BUILD", Some(2))
        );
        assert!(
            d.message.contains("Traceback (most recent call last):"),
            "{}",
            d.message
        );
        assert!(
            d.message.contains("* p/BUILD:4, in <module>"),
            "{}",
            d.message
        );
        assert_no_abs(&err, tmp_dir.path());
    }

    /// An error with no span is located at the file alone, and its message does
    /// not repeat the file. A BUILD file that is not UTF-8 gives such an error.
    #[test]
    fn eval_error_without_a_span_is_located_at_the_file() {
        use hplugin::diagnostic::{SourceLoc, Stage, find_diagnostic};
        let tmp_dir = tempdir().unwrap();
        let pkg = tmp_dir.path().join("p");
        fs::create_dir_all(&pkg).unwrap();
        fs::write(pkg.join("BUILD"), b"X = \"\xff\xfe\"\n").unwrap();
        let provider = make_provider(&tmp_dir);
        let err = run_pkg_blocking(&provider, "p").unwrap_err();

        let d = find_diagnostic(&err).unwrap_or_else(|| panic!("a diagnostic: {err:#}"));
        assert_eq!(d.stage, Stage::Eval);
        assert_eq!(
            d.location,
            Some(SourceLoc::file_only("p/BUILD".into()).expect("relative")),
            "{d:?}"
        );
        assert!(!d.message.starts_with("p/BUILD"), "{}", d.message);
        assert_no_abs(&err, tmp_dir.path());
    }

    /// An error that does not come from starlark, such as one of the check of
    /// function references, gets a diagnostic located at the file alone. The
    /// diagnostic has its own message, and all frames of the error stay under it.
    /// Nothing in them is cut or rewritten: the renderer is what makes an
    /// absolute path relative.
    #[test]
    fn eval_error_from_outside_starlark_keeps_its_frames_under_the_file() {
        use hplugin::diagnostic::{Diagnostic, SourceLoc, Stage, find_diagnostic};
        let tmp_dir = tempdir().unwrap();
        let pkg = tmp_dir.path().join("p");
        fs::create_dir_all(&pkg).unwrap();
        fs::write(pkg.join("BUILD"), "heph.nope.x()\n").unwrap();
        let provider = make_provider(&tmp_dir);
        let err = run_pkg_blocking(&provider, "p").unwrap_err();

        let d = find_diagnostic(&err).unwrap_or_else(|| panic!("a diagnostic: {err:#}"));
        assert_eq!(d.stage, Stage::Eval);
        assert_eq!(
            d.location,
            Some(SourceLoc::file_only("p/BUILD".into()).expect("relative")),
            "{d:?}"
        );
        assert_eq!(d.message, "evaluation failed");
        let causes: Vec<String> = hcore::hmemoizer::frames(&err)
            .into_iter()
            .skip_while(|f| f.downcast_ref::<Diagnostic>().is_none())
            .skip(1)
            .map(|f| f.error().to_string())
            .collect();
        let abs = pkg.join("BUILD").display().to_string();
        assert_eq!(causes.len(), 1, "{causes:?}");
        assert!(causes[0].starts_with(&format!("{abs}:1:")), "{causes:?}");
        assert!(
            causes[0].contains("heph.nope.x: no plugin named \"nope\""),
            "{causes:?}"
        );
    }

    /// A plugin that is loaded without its functions is still configured. So the
    /// error gives the reason they are left out, and does not say that the plugin
    /// is missing.
    #[test]
    fn a_function_that_is_left_out_says_why() {
        let tmp_dir = tempdir().unwrap();
        let pkg = tmp_dir.path().join("p");
        fs::create_dir_all(&pkg).unwrap();
        fs::write(pkg.join("BUILD"), "heph.toy.x()\n").unwrap();
        let mut provider = make_provider(&tmp_dir);
        let mut registry = FunctionRegistry::default();
        registry.leave_out("toy", "the reason".to_owned());
        provider.functions = FunctionSource::Fixed(Arc::new(registry));
        let err = run_pkg_blocking(&provider, "p").unwrap_err();
        let err = format!("{err:#}");
        assert!(err.contains(": heph.toy.x: the reason"), "{err}");
        assert!(!err.contains("no plugin named"), "{err}");
    }

    /// A location is always workspace-relative. So an error in a file outside the
    /// workspace has no location, and its message starts with the position.
    #[test]
    fn eval_error_outside_the_workspace_has_its_site_in_the_text() {
        use hplugin::diagnostic::{Stage, find_diagnostic};
        let ws = tempdir().unwrap();
        let elsewhere = tempdir().unwrap();
        let file = elsewhere.path().join("BUILD");
        fs::write(&file, "target(name = \n").unwrap();
        let name = file.display().to_string();
        let e = parse_build_file(&file).expect_err("does not parse");
        let err = eval_diagnostic(ws.path(), &file, e);

        let d = find_diagnostic(&err).unwrap_or_else(|| panic!("a diagnostic: {err:#}"));
        assert_eq!(d.stage, Stage::Eval);
        assert_eq!(d.location, None, "{d:?}");
        assert!(
            d.message.starts_with(&format!("{name}:2:1: ")),
            "{}",
            d.message
        );
        assert!(d.message.contains("Parse error"), "{}", d.message);
    }

    /// A parse error is a diagnostic too, at the offending token.
    #[test]
    fn parse_error_is_a_diagnostic_with_a_location() {
        use hplugin::diagnostic::find_diagnostic;
        let tmp_dir = tempdir().unwrap();
        let pkg = tmp_dir.path().join("p");
        fs::create_dir_all(&pkg).unwrap();
        fs::write(pkg.join("BUILD"), "target(name = \n").unwrap();
        let provider = make_provider(&tmp_dir);
        let err = run_pkg_blocking(&provider, "p").unwrap_err();

        let d = find_diagnostic(&err).unwrap_or_else(|| panic!("a diagnostic: {err:#}"));
        let loc = d.location.as_ref().expect("a location");
        assert_eq!(loc.file, "p/BUILD");
        assert!(!d.message.contains("-->"), "{}", d.message);
    }

    /// `transitive_ty` lists exactly `SANDBOX_KEYS`, and the parser handles every
    /// listed key: a map with all of them, each with a value of its schema type,
    /// parses. A key that is almost right is refused.
    #[test]
    fn transitive_schema_lists_exactly_the_keys_sandbox_from_accepts() {
        let ParamType::Struct(fields) = transitive_ty() else {
            panic!("transitive is a struct");
        };
        let mut schema: Vec<&str> = fields.iter().map(|f| f.name.as_str()).collect();
        schema.sort_unstable();
        let mut keys = SANDBOX_KEYS.to_vec();
        keys.sort_unstable();
        assert_eq!(schema, keys);

        let address = htvalue::Value::String("//p:x".to_string());
        let env = htvalue::Value::Map(HashMap::from([(
            "A".to_string(),
            htvalue::Value::String("x".to_string()),
        )]));
        let all: HashMap<String, htvalue::Value> = fields
            .iter()
            .map(|f| {
                let v = if f.ty.matches(&address) {
                    address.clone()
                } else {
                    env.clone()
                };
                assert!(f.ty.matches(&v), "{}: no sample value", f.name);
                (f.name.clone(), v)
            })
            .collect();
        let pkg = PkgBuf::from("p");
        sandbox_from(htvalue::Value::Map(all), &pkg).expect("every listed key parses");

        let near_miss = htvalue::Value::Map(HashMap::from([("dep".to_string(), address)]));
        let err = sandbox_from(near_miss, &pkg).expect_err("an unlisted key");
        assert!(
            format!("{err:#}").contains("unknown option `dep`; did you mean `deps`?"),
            "{err:#}"
        );
    }

    #[test]
    fn test_sandbox_empty_by_default() {
        let sandbox = run_transitive(r#"target(name="t", driver="d")"#).unwrap();
        assert!(sandbox.deps.is_empty());
        assert!(sandbox.tools.is_empty());
        assert!(sandbox.env.is_empty());
    }

    #[test]
    fn test_sandbox_null_transitive() {
        let sandbox = run_transitive(r#"target(name="t", driver="d", transitive=None)"#);
        // `None` counts as `transitive` left out. The test accepts an error too.
        assert!(sandbox.is_err() || sandbox.unwrap().empty());
    }

    #[test]
    fn test_sandbox_deps_parsed() {
        let content = r#"
target(
    name = "t",
    driver = "d",
    transitive = {
        "deps": {"group1": ["//mypkg:other"]},
    },
)
"#;
        let sandbox = run_transitive(content).unwrap();
        assert_eq!(sandbox.deps.len(), 1);
        let dep = &sandbox.deps[0];
        assert_eq!(dep.group, "group1");
        assert!(dep.runtime);
        assert!(dep.hash);
        assert_eq!(dep.r#ref.r#ref.name, "other");
        assert_eq!(dep.id, "dep|group1|0");
    }

    #[test]
    fn test_sandbox_multiple_deps() {
        let content = r#"
target(
    name = "t",
    driver = "d",
    transitive = {
        "deps": {"g": ["//mypkg:a", "//mypkg:b"]},
    },
)
"#;
        let sandbox = run_transitive(content).unwrap();
        assert_eq!(sandbox.deps.len(), 2);
        let names: Vec<_> = sandbox
            .deps
            .iter()
            .map(|d| d.r#ref.r#ref.name.as_str())
            .collect();
        assert!(names.contains(&"a"));
        assert!(names.contains(&"b"));
        // An id is unique in its sandbox, so two deps of one group do not share
        // one.
        let ids: Vec<&str> = sandbox.deps.iter().map(|d| d.id.as_str()).collect();
        assert_eq!(ids, vec!["dep|g|0", "dep|g|1"], "ids must be per-dep");
    }

    /// `deps` and `tools` parse into a `HashMap`, whose iteration order is random
    /// for each instance. An id that came from that order would differ between two
    /// parses of the same BUILD file. The check for duplicate targets compares the
    /// ids, so it would then refuse two identical declarations. The test needs
    /// several groups, because one group has only one order.
    #[test]
    fn test_sandbox_ids_stable_across_group_order() {
        let content = r#"
target(
    name = "t",
    driver = "d",
    transitive = {
        "deps": {"a": ["//mypkg:a"], "b": ["//mypkg:b"], "c": ["//mypkg:c"],
                 "d": ["//mypkg:d"], "e": ["//mypkg:e"], "f": ["//mypkg:f"]},
        "tools": {"ta": ["//mypkg:ta"], "tb": ["//mypkg:tb"], "tc": ["//mypkg:tc"],
                  "td": ["//mypkg:td"], "te": ["//mypkg:te"], "tf": ["//mypkg:tf"]},
    },
)
"#;
        // Sorted by ref, because this test is about the id that each dep gets and
        // not about the order of the deps.
        let ids = |sb: &Sandbox| -> Vec<(String, String)> {
            let mut v: Vec<(String, String)> = sb
                .deps()
                .iter()
                .map(|d| (d.r#ref.r#ref.name.clone(), d.id.clone()))
                .chain(
                    sb.tools()
                        .iter()
                        .map(|t| (t.r#ref.r#ref.name.clone(), t.id.clone())),
                )
                .collect();
            v.sort();
            v
        };

        let first = ids(&run_transitive(content).unwrap());
        for i in 0..8 {
            let again = ids(&run_transitive(content).unwrap());
            assert_eq!(
                first,
                again,
                "ids differ between parse 0 and parse {}",
                i + 1
            );
        }
    }

    #[test]
    fn test_sandbox_tools_parsed() {
        let content = r#"
target(
    name = "t",
    driver = "d",
    transitive = {
        "tools": {"toolgroup": ["//mypkg:mytool"]},
    },
)
"#;
        let sandbox = run_transitive(content).unwrap();
        assert_eq!(sandbox.tools.len(), 1);
        let tool = &sandbox.tools[0];
        assert_eq!(tool.group, "toolgroup");
        assert!(tool.hash);
        assert_eq!(tool.r#ref.r#ref.name, "mytool");
        assert_eq!(tool.id, "tool|toolgroup|0");
    }

    #[test]
    fn test_sandbox_env_parsed() {
        let content = r#"
target(
    name = "t",
    driver = "d",
    transitive = {
        "env": {"MY_VAR": "my_value"},
    },
)
"#;
        let sandbox = run_transitive(content).unwrap();
        assert_eq!(sandbox.env.len(), 1);
        let env = sandbox.env.get("MY_VAR").unwrap();
        assert!(env.hash);
        assert!(!env.append);
        assert!(env.append_prefix.is_empty());
        match &env.value {
            EnvValue::Literal(s) => assert_eq!(s, "my_value"),
            _ => panic!("expected literal"),
        }
    }

    #[test]
    fn test_sandbox_all_fields() {
        let content = r#"
target(
    name = "t",
    driver = "d",
    transitive = {
        "deps": {"dg": ["//mypkg:dep1"]},
        "tools": {"tg": ["//mypkg:tool1"]},
        "env": {"K": "V"},
    },
)
"#;
        let sandbox = run_transitive(content).unwrap();
        assert_eq!(sandbox.deps.len(), 1);
        assert_eq!(sandbox.tools.len(), 1);
        assert_eq!(sandbox.env.len(), 1);
    }

    #[test]
    fn test_sandbox_unknown_key_errors() {
        let content = r#"
target(
    name = "t",
    driver = "d",
    transitive = {
        "unknown_key": "value",
    },
)
"#;
        assert!(run_transitive(content).is_err());
    }

    #[test]
    fn test_sandbox_not_map_errors() {
        let content = r#"
target(
    name = "t",
    driver = "d",
    transitive = "bad",
)
"#;
        assert!(run_transitive(content).is_err());
    }

    /// The evaluation of a package takes hundreds of milliseconds. It shares the
    /// FIFO queue of `hcore::blocking` with manifest reads, which take less than
    /// one. Without a limit, evaluations fill every run slot, and the short jobs
    /// wait behind them. They wait longer but still run, because the queue serves
    /// jobs in the order they arrive.
    ///
    /// The test holds every evaluation slot, and an evaluation must then wait.
    /// The semaphore belongs to the whole process, so this briefly delays any
    /// other test in the same process that evaluates a package.
    #[tokio::test]
    async fn package_evaluation_waits_for_a_slot() {
        let tmp_dir = tempdir().unwrap();
        let pkg_name = "mypkg".to_string();
        let pkg_path = tmp_dir.path().join(&pkg_name);
        fs::create_dir_all(&pkg_path).unwrap();
        fs::write(
            pkg_path.join("BUILD"),
            r#"target(name = "t", driver = "d")"#,
        )
        .unwrap();

        let provider = Provider {
            root: tmp_dir.path().to_path_buf(),
            build_file_patterns: vec![glob::Pattern::new("BUILD").unwrap()],
            ..Provider::default()
        };

        let held = PKG_EVAL_SLOTS
            .acquire_many(u32::try_from(pkg_eval_slots()).unwrap())
            .await
            .expect("hold every evaluation slot");

        let eval = provider.run_pkg(&pkg_name);
        tokio::pin!(eval);
        assert!(
            tokio::time::timeout(std::time::Duration::from_millis(250), &mut eval)
                .await
                .is_err(),
            "an evaluation must not reach a blocking job while every slot is held",
        );

        drop(held);
        let result = tokio::time::timeout(std::time::Duration::from_secs(30), eval)
            .await
            .expect("releasing the slots must let the evaluation through")
            .unwrap();
        assert_eq!(result.targets.len(), 1);
    }

    /// `LoadRegistry::claim` blocks its job on a condvar until the holder of the
    /// claim finishes the file. The holder is another evaluation, in another
    /// blocking job. Every holder must be able to run, so there must be strictly
    /// fewer concurrent evaluations than run slots of `hcore::blocking`.
    ///
    /// The two numbers come from different crates: `pkg_eval_slots` here and
    /// `concurrency_limit` in `hcore`. Outside tests, the initializer of
    /// `PKG_EVAL_SLOTS` asserts the same thing at runtime.
    #[test]
    fn eval_slots_stay_strictly_below_the_blocking_limit() {
        assert!(
            pkg_eval_slots() < hcore::blocking::concurrency_limit(),
            "pkg_eval_slots ({}) must stay strictly below hcore::blocking::concurrency_limit ({})",
            pkg_eval_slots(),
            hcore::blocking::concurrency_limit()
        );
    }

    #[tokio::test]
    async fn test_run_pkg_inner_multiple_patterns() {
        let tmp_dir = tempdir().unwrap();
        let pkg_name = "mypkg".to_string();
        let pkg_path = tmp_dir.path().join(&pkg_name);
        fs::create_dir_all(&pkg_path).unwrap();

        let build_content = r#"
target(
    name = "mytarget",
    driver = "mydriver",
)
"#;
        let filename = "BUILD.heph".to_string();
        fs::write(pkg_path.join(&filename), build_content).unwrap();

        let provider = Provider {
            root: tmp_dir.path().to_path_buf(),
            build_file_patterns: vec![
                glob::Pattern::new("BUILD").unwrap(),
                glob::Pattern::new("BUILD.heph").unwrap(),
            ],
            ..Provider::default()
        };

        let result = provider.run_pkg(&pkg_name).await.unwrap();

        assert_eq!(result.targets.len(), 1);
        assert_eq!(result.targets[0].name, "mytarget");
    }

    fn run_target_config(build_content: &str) -> HashMap<String, htvalue::Value> {
        let tmp_dir = tempdir().unwrap();
        let pkg_name = "mypkg";
        let pkg_path = tmp_dir.path().join(pkg_name);
        fs::create_dir_all(&pkg_path).unwrap();
        fs::write(pkg_path.join("BUILD"), build_content).unwrap();
        let provider = make_provider(&tmp_dir);
        let result = run_pkg_blocking(&provider, pkg_name).unwrap();
        result.targets.first().unwrap().config.clone()
    }

    /// [`run_target_config`] for a BUILD file that must fail. It returns the full
    /// error chain, so that a test can assert on the cause and not only on the top
    /// frame.
    fn run_target_config_err(build_content: &str) -> String {
        let tmp_dir = tempdir().unwrap();
        let pkg_name = "mypkg";
        let pkg_path = tmp_dir.path().join(pkg_name);
        fs::create_dir_all(&pkg_path).unwrap();
        fs::write(pkg_path.join("BUILD"), build_content).unwrap();
        let provider = make_provider(&tmp_dir);
        let err =
            run_pkg_blocking(&provider, pkg_name).expect_err("expected BUILD evaluation to fail");
        format!("{err:#}")
    }

    /// The smallest and largest whole numbers arrive exactly: as `Int` up to
    /// `i64::MAX`, and as `Uint` above it. A float stays a float, even when its
    /// value is whole.
    #[test]
    fn whole_numbers_arrive_exactly() {
        use htvalue::Value::{Float, Int, Uint};
        for (expr, want) in [
            ("5", Int(5)),
            ("2147483647", Int(2_147_483_647)),
            ("2147483648", Int(2_147_483_648)),
            ("9007199254740993", Int(9_007_199_254_740_993)),
            ("9223372036854775807", Int(i64::MAX)),
            ("9223372036854775808", Uint(9_223_372_036_854_775_808)),
            ("18446744073709551615", Uint(u64::MAX)),
            ("-2147483649", Int(-2_147_483_649)),
            ("-9223372036854775808", Int(i64::MIN)),
            ("2147483648.0", Float(2_147_483_648.0)),
            ("1e3", Float(1000.0)),
        ] {
            let content = format!(
                r#"target(name = "t", driver = "d", n = {expr}, l = [{expr}], m = {{"k": {expr}}})"#
            );
            let config = run_target_config(&content);
            assert_eq!(config.get("n"), Some(&want), "{expr}");
            let list = htvalue::Value::List(vec![want.clone()]);
            assert_eq!(config.get("l"), Some(&list), "[{expr}]");
            let map = htvalue::Value::Map([("k".to_string(), want)].into());
            assert_eq!(config.get("m"), Some(&map), "{{k: {expr}}}");
        }
    }

    /// A whole number over 64 bits is refused wherever a BUILD file passes one.
    /// The error gives the line and the field.
    #[test]
    fn whole_numbers_over_64_bits_are_refused() {
        const OVER: &str = "18446744073709551616";
        const UNDER: &str = "-9223372036854775809";
        let why = |n: &str| {
            format!(
                "{n} does not fit 64 bits: a whole number is at least -9223372036854775808 and \
                 at most 18446744073709551615. Write it as text: \"{n}\""
            )
        };
        for (call, field, n) in [
            (
                format!(r#"target(name = "t", driver = "d", size = {OVER})"#),
                "`size`: ",
                OVER,
            ),
            (
                format!(r#"target(name = "t", driver = "d", size = {UNDER})"#),
                "`size`: ",
                UNDER,
            ),
            (
                format!(r#"target(name = "t", driver = "d", resources = {{"cpu": {OVER}}})"#),
                "`resources.cpu`: ",
                OVER,
            ),
            (
                format!(r#"target(name = "t", driver = "d", args = [1, 2, 3, {OVER}])"#),
                "`args[3]`: ",
                OVER,
            ),
            (
                format!(r#"target(name = "t", driver = "d", deps = [{{}}, {{"a": [{OVER}]}}])"#),
                "`deps[1].a[0]`: ",
                OVER,
            ),
            // A key is quoted when it would otherwise read as another path.
            (
                format!(r#"target(name = "t", driver = "d", env = {{"a.b": {{"": {OVER}}}}})"#),
                r#"`env["a.b"][""]`: "#,
                OVER,
            ),
            (
                format!(
                    r#"heph.core.matrix(axes = {{"n": [1, {OVER}]}}, cell = lambda n: target(name = "t%s" % n, driver = "d", env = {{"PORT": n}}))"#
                ),
                "`env.PORT`: ",
                OVER,
            ),
            (
                format!(
                    "def f(args = [1, {OVER}]): target(name = 't', driver = 'd', args = args)\nf()"
                ),
                "`args[1]`: ",
                OVER,
            ),
            (
                format!(r#"target(name = "t", driver = "d", transitive = {{"env": {OVER}}})"#),
                "`transitive.env`: ",
                OVER,
            ),
            (
                format!(r#"target(name = "t", driver = "d", approval = {{"notice": {OVER}}})"#),
                "`approval.notice`: ",
                OVER,
            ),
            (
                format!(r#"provider_state(provider = "p", size = {OVER})"#),
                "`size`: ",
                OVER,
            ),
            (
                format!("heph.fs.glob({OVER})"),
                "heph.fs.glob: argument `pattern`: ",
                OVER,
            ),
            (
                format!(r#"heph.fs.glob("*", exclude = {OVER})"#),
                "heph.fs.glob: argument `exclude`: ",
                OVER,
            ),
            (
                format!(r#"heph.fs.glob("*", exclude = ["a", {OVER}])"#),
                "heph.fs.glob: argument `exclude[1]`: ",
                OVER,
            ),
        ] {
            let err = run_target_config_err(&format!("# a comment\n{call}"));
            let want = format!("{field}{}", why(n));
            assert!(err.contains(&want), "{call}: {err}");
            assert!(err.contains("mypkg/BUILD:2:"), "{call}: {err}");
        }
        // The error does not repeat a very long number in full.
        let long = run_target_config_err(r#"target(name = "t", driver = "d", size = 1 << 4000)"#);
        assert!(long.contains("… does not fit 64 bits"), "{long}");
        assert!(long.len() < 2000, "{long}");
    }

    /// Passes `resources`, as a BUILD file writes it, through the
    /// `starlark_to_rust` of `target()` and into the SDK helper that a driver's
    /// `parse` calls.
    #[test]
    fn resources_parse_table() {
        use hplugin::driver::Resources;

        #[derive(Debug, PartialEq)]
        enum Want {
            Fails,
            BridgeRefuses(&'static str),
            Empty,
            Parses,
            Pool(&'static str, u64),
        }
        use Want::*;
        const M: u64 = 1_000_000;
        const G: u64 = 1 << 30;

        let key64 = format!("\"{}\"", "a".repeat(64));
        let key65 = format!("\"{}\"", "a".repeat(65));
        let pools = |n: usize| {
            let body = (0..n)
                .map(|i| format!("\"p{i}\": 1"))
                .collect::<Vec<_>>()
                .join(", ");
            format!("{{{body}}}")
        };
        let rows: Vec<(String, Want)> = [
            (r#"{"cpu": 2}"#, Pool("cpu", 2 * M)),
            (r#"{"cpu": 0}"#, Pool("cpu", 0)),
            (r#"{"cpu": -1}"#, Fails),
            (r#"{"cpu": 1.5}"#, Pool("cpu", 1_500_000)),
            (r#"{"cpu": 0.5}"#, Pool("cpu", 500_000)),
            (r#"{"cpu": 0.3}"#, Pool("cpu", 300_000)),
            (r#"{"cpu": 0.00001}"#, Pool("cpu", 10)),
            // Rounded half up to the micro-CPU. Less than half of one is refused.
            (r#"{"cpu": 0.0000005}"#, Pool("cpu", 1)),
            (r#"{"cpu": 0.0000004}"#, Fails),
            (r#"{"cpu": -0.5}"#, Fails),
            // A string is the amount as written, in the pool's unit.
            (r#"{"cpu": "2"}"#, Pool("cpu", 2 * M)),
            (r#"{"cpu": "0.5"}"#, Pool("cpu", 500_000)),
            (r#"{"cpu": "2G"}"#, Fails),
            (r#"{"gpu": "1.5"}"#, Fails),
            (r#"{"cpu": True}"#, Fails),
            (r#"{"cpu": None}"#, Fails),
            (r#"{"cpu": {"n": 1}}"#, Fails),
            (r#"{"cpu": 2147483648}"#, Pool("cpu", (1 << 31) * M)),
            (r#"{"cpu": 1099511627776}"#, Pool("cpu", (1 << 40) * M)),
            // 2^53 + 1, which no float holds.
            (
                r#"{"gpu": 9007199254740993}"#,
                Pool("gpu", 9_007_199_254_740_993),
            ),
            (r#"{"gpu": 18446744073709551615}"#, Pool("gpu", u64::MAX)),
            (
                r#"{"cpu": 18446744073709551616}"#,
                BridgeRefuses("does not fit 64 bits"),
            ),
            (r#"{"cpu": float("nan")}"#, Fails),
            (r#"{"cpu": float("inf")}"#, Fails),
            (r#"{"cpu": 1e30}"#, Fails),
            (
                r#"{1: 4}"#,
                BridgeRefuses("config dict keys must be strings"),
            ),
            (
                r#"{None: 1}"#,
                BridgeRefuses("config dict keys must be strings"),
            ),
            (r#"{"Memory": 1}"#, Fails),
            (r#"{"cpu ": 1}"#, Fails),
            (r#"{"": 1}"#, Fails),
            (r#"{"gpu": 1}"#, Pool("gpu", 1)),
            (r#"{}"#, Empty),
            (r#"None"#, Empty),
            (r#"True"#, Fails),
            (r#"[1]"#, Fails),
            // Memory goes through the parser that `.hephconfig` uses.
            (r#"{"memory": "4G"}"#, Pool("memory", 4 * G)),
            (r#"{"memory": "4g"}"#, Pool("memory", 4 * G)),
            (r#"{"memory": "4GiB"}"#, Pool("memory", 4 * G)),
            (r#"{"memory": "4GB"}"#, Pool("memory", 4 * G)),
            (r#"{"memory": "4096M"}"#, Pool("memory", 4 * G)),
            (r#"{"memory": "4096"}"#, Pool("memory", 4096)),
            (r#"{"memory": 4096}"#, Pool("memory", 4096)),
            (r#"{"memory": 4294967296}"#, Pool("memory", 4 * G)),
            (r#"{"memory": 0}"#, Pool("memory", 0)),
            (r#"{"memory": 1.5}"#, Fails),
            (r#"{"memory": "4 G"}"#, Fails),
            (r#"{"memory": "4.5G"}"#, Fails),
            (r#"{"memory": "4G\n"}"#, Fails),
            (r#"{"memory": "17179869184G"}"#, Fails),
        ]
        .into_iter()
        .map(|(e, w)| (e.to_string(), w))
        .chain([
            (format!("{{{key64}: 1}}"), Parses),
            (format!("{{{key65}: 1}}"), Fails),
            (pools(16), Parses),
            (pools(17), Fails),
        ])
        .collect();

        for (expr, want) in rows {
            let tmp_dir = tempdir().unwrap();
            let pkg_path = tmp_dir.path().join("mypkg");
            fs::create_dir_all(&pkg_path).unwrap();
            fs::write(
                pkg_path.join("BUILD"),
                format!("target(name = \"t\", driver = \"d\", resources = {expr})"),
            )
            .unwrap();
            let provider = make_provider(&tmp_dir);
            let evaluated = run_pkg_blocking(&provider, "mypkg");
            // The conversion from Starlark refuses a few values before the parser
            // sees them. The case names the message it expects, because an eval
            // traceback quotes the source line and so always holds `resources`.
            if let BridgeRefuses(want) = want {
                let msg = format!("{:#}", evaluated.expect_err("the bridge refuses it"));
                assert!(msg.contains(want), "{expr}: {msg}");
                continue;
            }
            let evaluated = evaluated.unwrap_or_else(|e| panic!("{expr}: BUILD eval: {e:#}"));
            // Parsed in the default unit of each pool. The engine does the same at
            // link for a pool whose unit the config does not change.
            let got = Resources::from_config(&evaluated.targets[0].config)
                .and_then(|r| r.parse(|p| Some(hcore::capacity::Unit::default_for(p))));
            match (&want, got) {
                // The error of the parser names the key that it refused.
                (Fails, Err(e)) => {
                    let msg = format!("{e:#}");
                    assert!(msg.contains("resources"), "{expr}: off-topic error {msg}");
                }
                (Fails | BridgeRefuses(_), Ok(r)) => panic!("{expr}: want an error, got {r:?}"),
                (_, Err(e)) => panic!("{expr}: want {want:?}, got error {e:#}"),
                (Empty, Ok(r)) => assert!(r.is_empty(), "{expr}: {r:?}"),
                (Parses, Ok(_)) => {}
                (Pool(p, n), Ok(r)) => {
                    assert_eq!(r.declared(p), Some(*n), "{expr}: {r:?}")
                }
            }
        }
    }

    #[test]
    fn test_starlark_file_pkg_relative_by_default() {
        // `run_target_config` evaluates in the package `mypkg`.
        let content = r#"
target(
    name = "t",
    driver = "d",
    src = file("src/main.rs"),
)
"#;
        let config = run_target_config(content);
        let expected = hbuiltins::pluginfs::file_addr("mypkg/src/main.rs").format();
        match config.get("src") {
            Some(htvalue::Value::String(s)) => assert_eq!(s, &expected),
            other => panic!("expected file addr string, got {:?}", other),
        }
    }

    #[test]
    fn test_starlark_file_abs_skips_pkg_prefix() {
        let content = r#"
target(
    name = "t",
    driver = "d",
    src = file("vendor/x.rs", abs = True),
)
"#;
        let config = run_target_config(content);
        let expected = hbuiltins::pluginfs::file_addr("vendor/x.rs").format();
        match config.get("src") {
            Some(htvalue::Value::String(s)) => assert_eq!(s, &expected),
            other => panic!("expected file addr string, got {:?}", other),
        }
    }

    #[test]
    fn test_starlark_glob_pkg_relative_by_default() {
        let content = r#"
target(
    name = "t",
    driver = "d",
    srcs = glob("src/**/*.rs"),
)
"#;
        let config = run_target_config(content);
        let expected = hbuiltins::pluginfs::glob_addr("mypkg/src/**/*.rs", &[]).format();
        match config.get("srcs") {
            Some(htvalue::Value::String(s)) => assert_eq!(s, &expected),
            other => panic!("expected glob addr string, got {:?}", other),
        }
    }

    // The fs driver matches the pattern and the excludes against the same paths,
    // relative to the workspace root. So a package-relative `exclude` gets the
    // same prefix as the pattern. Without it, `vendor/**` in `//mypkg` matches
    // `vendor/x.go` at the root and excludes nothing from the glob.
    #[test]
    fn test_starlark_glob_with_exclude_pkg_relative() {
        let content = r#"
target(
    name = "t",
    driver = "d",
    srcs = glob("**/*.go", exclude = ["vendor/**", "./gen/**"]),
)
"#;
        let config = run_target_config(content);
        let expected =
            hbuiltins::pluginfs::glob_addr("mypkg/**/*.go", &["mypkg/vendor/**", "mypkg/gen/**"])
                .format();
        match config.get("srcs") {
            Some(htvalue::Value::String(s)) => assert_eq!(s, &expected),
            other => panic!("expected glob addr string, got {:?}", other),
        }
    }

    // A bare-string `exclude` takes the same path as the list form.
    #[test]
    fn test_starlark_glob_with_string_exclude_pkg_relative() {
        let content = r#"
target(
    name = "t",
    driver = "d",
    srcs = glob("**/*.go", exclude = "vendor/**"),
)
"#;
        let config = run_target_config(content);
        let expected =
            hbuiltins::pluginfs::glob_addr("mypkg/**/*.go", &["mypkg/vendor/**"]).format();
        match config.get("srcs") {
            Some(htvalue::Value::String(s)) => assert_eq!(s, &expected),
            other => panic!("expected glob addr string, got {:?}", other),
        }
    }

    // `**/…` matches anywhere under the package. The prefixed `mypkg/**/*.pb.go`
    // also matches `mypkg/x.pb.go`, because `**` can match zero components.
    #[test]
    fn test_starlark_glob_exclude_doublestar_prefixed() {
        let content = r#"
target(
    name = "t",
    driver = "d",
    srcs = glob("**/*.go", exclude = ["**/*.pb.go"]),
)
"#;
        let config = run_target_config(content);
        let expected =
            hbuiltins::pluginfs::glob_addr("mypkg/**/*.go", &["mypkg/**/*.pb.go"]).format();
        match config.get("srcs") {
            Some(htvalue::Value::String(s)) => assert_eq!(s, &expected),
            other => panic!("expected glob addr string, got {:?}", other),
        }
    }

    #[test]
    fn test_starlark_glob_abs_skips_pkg_prefix() {
        let content = r#"
target(
    name = "t",
    driver = "d",
    srcs = glob("**/*.rs", abs = True),
)
"#;
        let config = run_target_config(content);
        let expected = hbuiltins::pluginfs::glob_addr("**/*.rs", &[]).format();
        match config.get("srcs") {
            Some(htvalue::Value::String(s)) => assert_eq!(s, &expected),
            other => panic!("expected glob addr string, got {:?}", other),
        }
    }

    // With `abs = True`, neither the pattern nor the excludes get the prefix. So
    // an exclude can be relative to the workspace root.
    #[test]
    fn test_starlark_glob_abs_skips_pkg_prefix_for_exclude() {
        let content = r#"
target(
    name = "t",
    driver = "d",
    srcs = glob("**/*.rs", exclude = ["vendor/**"], abs = True),
)
"#;
        let config = run_target_config(content);
        let expected = hbuiltins::pluginfs::glob_addr("**/*.rs", &["vendor/**"]).format();
        match config.get("srcs") {
            Some(htvalue::Value::String(s)) => assert_eq!(s, &expected),
            other => panic!("expected glob addr string, got {:?}", other),
        }
    }

    // An exclude that leaves the workspace root through `..` is an error, as it is
    // for the pattern. Without this, it would match nothing and nobody would know.
    #[test]
    fn test_starlark_glob_exclude_escaping_root_errors() {
        let content = r#"
target(
    name = "t",
    driver = "d",
    srcs = glob("**/*.go", exclude = ["../../../etc/**"]),
)
"#;
        let err = run_target_config_err(content);
        assert!(
            err.contains("escapes workspace root"),
            "expected escape error, got: {err}"
        );
    }

    #[test]
    fn test_load_package() {
        let tmp_dir = tempdir().unwrap();
        let root = tmp_dir.path();

        let lib = root.join("lib");
        fs::create_dir_all(&lib).unwrap();
        fs::write(
            lib.join("BUILD"),
            r#"
MY_DRIVER = "shared_driver"
MY_LABELS = ["a", "b"]
"#,
        )
        .unwrap();

        let app = root.join("app");
        fs::create_dir_all(&app).unwrap();
        fs::write(
            app.join("BUILD"),
            r#"
load("//lib", "MY_DRIVER", "MY_LABELS")
target(
    name = "t",
    driver = MY_DRIVER,
    labels = MY_LABELS,
)
"#,
        )
        .unwrap();

        let provider = make_provider(&tmp_dir);
        let result = run_pkg_blocking(&provider, "app").unwrap();
        assert_eq!(result.targets.len(), 1);
        assert_eq!(result.targets[0].driver, "shared_driver");
        assert_eq!(result.targets[0].labels, vec!["a", "b"]);
    }

    #[test]
    fn test_load_file_explicit() {
        let tmp_dir = tempdir().unwrap();
        let root = tmp_dir.path();

        let lib = root.join("lib");
        fs::create_dir_all(&lib).unwrap();
        fs::write(
            lib.join("macros.BUILD"),
            r#"
def make_name():
    return "from_macro"
"#,
        )
        .unwrap();

        let app = root.join("app");
        fs::create_dir_all(&app).unwrap();
        fs::write(
            app.join("BUILD"),
            r#"
load("//lib/macros.BUILD", "make_name")
target(
    name = make_name(),
    driver = "d",
)
"#,
        )
        .unwrap();

        let provider = make_provider(&tmp_dir);
        let result = run_pkg_blocking(&provider, "app").unwrap();
        assert_eq!(result.targets.len(), 1);
        assert_eq!(result.targets[0].name, "from_macro");
    }

    #[test]
    fn test_load_missing_symbol_errors() {
        let tmp_dir = tempdir().unwrap();
        let root = tmp_dir.path();

        let lib = root.join("lib");
        fs::create_dir_all(&lib).unwrap();
        fs::write(lib.join("BUILD"), "X = 1\n").unwrap();

        let app = root.join("app");
        fs::create_dir_all(&app).unwrap();
        fs::write(app.join("BUILD"), r#"load("//lib", "DOES_NOT_EXIST")"#).unwrap();

        let provider = make_provider(&tmp_dir);
        assert!(run_pkg_blocking(&provider, "app").is_err());
    }

    #[test]
    fn test_load_missing_package_errors() {
        let tmp_dir = tempdir().unwrap();
        let root = tmp_dir.path();

        let app = root.join("app");
        fs::create_dir_all(&app).unwrap();
        fs::write(app.join("BUILD"), r#"load("//nonexistent", "X")"#).unwrap();

        let provider = make_provider(&tmp_dir);
        assert!(run_pkg_blocking(&provider, "app").is_err());
    }

    #[test]
    fn test_load_cycle_detected() {
        let tmp_dir = tempdir().unwrap();
        let root = tmp_dir.path();

        let a = root.join("a");
        fs::create_dir_all(&a).unwrap();
        fs::write(
            a.join("BUILD"),
            r#"load("//b", "Y")
X = Y
"#,
        )
        .unwrap();

        let b = root.join("b");
        fs::create_dir_all(&b).unwrap();
        fs::write(
            b.join("BUILD"),
            r#"load("//a", "X")
Y = X
"#,
        )
        .unwrap();

        let provider = make_provider(&tmp_dir);
        let err = run_pkg_blocking(&provider, "a").unwrap_err();
        let chain = err
            .chain()
            .map(|c| c.to_string())
            .collect::<Vec<_>>()
            .join(" | ");
        assert!(chain.contains("cycle"), "{chain}");
    }

    #[test]
    fn test_pkg_with_multiple_build_files_merged() {
        let tmp_dir = tempdir().unwrap();
        let root = tmp_dir.path();

        let pkg = root.join("mypkg");
        fs::create_dir_all(&pkg).unwrap();
        fs::write(
            pkg.join("BUILD"),
            r#"
target(name = "a", driver = "d")
SHARED_A = "from_a"
"#,
        )
        .unwrap();
        fs::write(
            pkg.join("more.BUILD"),
            r#"
target(name = "b", driver = "d")
SHARED_B = "from_b"
"#,
        )
        .unwrap();

        let provider = Provider {
            root: root.to_path_buf(),
            build_file_patterns: vec![
                glob::Pattern::new("BUILD").unwrap(),
                glob::Pattern::new("*.BUILD").unwrap(),
            ],
            ..Provider::default()
        };
        let result = run_pkg_blocking(&provider, "mypkg").unwrap();
        let names: Vec<&str> = result.targets.iter().map(|t| t.name.as_str()).collect();
        assert!(names.contains(&"a"), "{names:?}");
        assert!(names.contains(&"b"), "{names:?}");
        assert_eq!(result.targets.len(), 2);
    }

    #[test]
    fn test_load_merged_symbols_from_multi_file_pkg() {
        let tmp_dir = tempdir().unwrap();
        let root = tmp_dir.path();

        let lib = root.join("lib");
        fs::create_dir_all(&lib).unwrap();
        fs::write(lib.join("BUILD"), "FOO = \"foo\"\n").unwrap();
        fs::write(lib.join("more.BUILD"), "BAR = \"bar\"\n").unwrap();

        let app = root.join("app");
        fs::create_dir_all(&app).unwrap();
        fs::write(
            app.join("BUILD"),
            r#"
load("//lib", "FOO", "BAR")
target(name = "t", driver = FOO + BAR)
"#,
        )
        .unwrap();

        let provider = Provider {
            root: root.to_path_buf(),
            build_file_patterns: vec![
                glob::Pattern::new("BUILD").unwrap(),
                glob::Pattern::new("*.BUILD").unwrap(),
            ],
            ..Provider::default()
        };
        let result = run_pkg_blocking(&provider, "app").unwrap();
        assert_eq!(result.targets.len(), 1);
        assert_eq!(result.targets[0].driver, "foobar");
    }

    #[test]
    fn test_load_missing_dir_errors() {
        let tmp_dir = tempdir().unwrap();
        let root = tmp_dir.path();
        let app = root.join("app");
        fs::create_dir_all(&app).unwrap();
        fs::write(app.join("BUILD"), r#"load("//does/not/exist", "X")"#).unwrap();

        let provider = make_provider(&tmp_dir);
        assert!(run_pkg_blocking(&provider, "app").is_err());
    }

    #[test]
    fn test_load_dir_with_no_matching_pattern_errors() {
        let tmp_dir = tempdir().unwrap();
        let root = tmp_dir.path();
        // `lib` exists but holds no file that matches the patterns.
        let lib = root.join("lib");
        fs::create_dir_all(&lib).unwrap();
        fs::write(lib.join("README"), "not a build file").unwrap();

        let app = root.join("app");
        fs::create_dir_all(&app).unwrap();
        fs::write(app.join("BUILD"), r#"load("//lib", "X")"#).unwrap();

        let provider = make_provider(&tmp_dir);
        let err = run_pkg_blocking(&provider, "app").unwrap_err();
        let chain = err
            .chain()
            .map(|c| c.to_string())
            .collect::<Vec<_>>()
            .join(" | ");
        assert!(chain.contains("no BUILD file"), "{chain}");
    }

    #[test]
    fn test_run_pkg_missing_dir_returns_empty() {
        let tmp_dir = tempdir().unwrap();
        let provider = make_provider(&tmp_dir);
        let r = run_pkg_blocking(&provider, "nope").unwrap();
        assert!(r.targets.is_empty());
        assert!(r.states.is_empty());
    }

    /// `pkg` is the package segment of an `Addr`, and the address parser does not
    /// check that it stays in the workspace. A package such as `"../secret"`
    /// reaches `Provider::get`, `list` and `probe`, and so `load_pkg`, unchecked.
    /// Without a check here, `root.join(pkg)` would leave the workspace and parse a
    /// BUILD file that is there. The resolution of `load()` has its own check
    /// against the same escape.
    #[test]
    fn test_run_pkg_escaping_package_addr_returns_empty() {
        let tmp_dir = tempdir().unwrap();
        let root = tmp_dir.path().join("root");
        fs::create_dir_all(&root).unwrap();
        let secret = tmp_dir.path().join("secret");
        fs::create_dir_all(&secret).unwrap();
        fs::write(
            secret.join("BUILD"),
            r#"target(name = "t", driver = "leaked")"#,
        )
        .unwrap();

        let provider = Provider {
            root,
            ..Provider::default()
        };
        let r = run_pkg_blocking(&provider, "../secret").unwrap();
        assert!(r.targets.is_empty(), "{:?}", r.targets);
    }

    #[test]
    fn test_run_pkg_dir_without_match_returns_empty() {
        let tmp_dir = tempdir().unwrap();
        let pkg = tmp_dir.path().join("empty");
        fs::create_dir_all(&pkg).unwrap();
        fs::write(pkg.join("README"), "").unwrap();
        let provider = make_provider(&tmp_dir);
        let r = run_pkg_blocking(&provider, "empty").unwrap();
        assert!(r.targets.is_empty());
    }

    #[test]
    fn test_stdlib_type_builtin() {
        let content = r#"
deps_kind = type(["a", "b"])
str_kind = type("x")
target(name = "t", driver = "d", deps_kind = deps_kind, str_kind = str_kind)
"#;
        let config = run_target_config(content);
        match config.get("deps_kind") {
            Some(htvalue::Value::String(s)) => assert_eq!(s, "list"),
            other => panic!("expected list type string, got {other:?}"),
        }
        match config.get("str_kind") {
            Some(htvalue::Value::String(s)) => assert_eq!(s, "string"),
            other => panic!("expected string type string, got {other:?}"),
        }
    }

    #[test]
    fn test_stdlib_type_used_in_conditional() {
        let content = r#"
def coerce(deps):
    if type(deps) != "list":
        return [deps]
    return deps

target(name = "t", driver = "d", deps = coerce("single"))
"#;
        let config = run_target_config(content);
        match config.get("deps") {
            Some(htvalue::Value::List(l)) => {
                assert_eq!(l.len(), 1);
                match &l[0] {
                    htvalue::Value::String(s) => assert_eq!(s, "single"),
                    other => panic!("expected string in list, got {other:?}"),
                }
            }
            other => panic!("expected list, got {other:?}"),
        }
    }

    #[test]
    fn test_heph_core_pkg_returns_current_pkg() {
        let tmp_dir = tempdir().unwrap();
        let pkg = tmp_dir.path().join("some").join("pkg");
        fs::create_dir_all(&pkg).unwrap();
        fs::write(
            pkg.join("BUILD"),
            r#"target(name = "t", driver = "d", here = heph.core.pkg())"#,
        )
        .unwrap();
        let provider = make_provider(&tmp_dir);
        let result = run_pkg_blocking(&provider, "some/pkg").unwrap();
        assert_eq!(result.targets.len(), 1);
        match result.targets[0].config.get("here") {
            Some(htvalue::Value::String(s)) => assert_eq!(s, "some/pkg"),
            other => panic!("expected pkg string, got {other:?}"),
        }
    }

    #[test]
    fn test_heph_core_pkg_in_loaded_file_reports_loader_pkg() {
        // `load("//lib", ...)` evaluates the BUILD file of `lib` in the package
        // `lib`. So `heph.core.pkg()` returns "lib" there, and not the package of
        // the caller.
        let tmp_dir = tempdir().unwrap();
        let root = tmp_dir.path();
        let lib = root.join("lib");
        fs::create_dir_all(&lib).unwrap();
        fs::write(lib.join("BUILD"), r#"WHERE = heph.core.pkg()"#).unwrap();
        let app = root.join("app");
        fs::create_dir_all(&app).unwrap();
        fs::write(
            app.join("BUILD"),
            r#"
load("//lib", "WHERE")
target(name = "t", driver = "d", loaded_from = WHERE, here = heph.core.pkg())
"#,
        )
        .unwrap();
        let provider = make_provider(&tmp_dir);
        let result = run_pkg_blocking(&provider, "app").unwrap();
        let cfg = &result.targets[0].config;
        match cfg.get("loaded_from") {
            Some(htvalue::Value::String(s)) => assert_eq!(s, "lib"),
            other => panic!("expected lib, got {other:?}"),
        }
        match cfg.get("here") {
            Some(htvalue::Value::String(s)) => assert_eq!(s, "app"),
            other => panic!("expected app, got {other:?}"),
        }
    }

    #[test]
    fn test_provider_state_records_payload() {
        let tmp_dir = tempdir().unwrap();
        let pkg = tmp_dir.path().join("p");
        fs::create_dir_all(&pkg).unwrap();
        fs::write(
            pkg.join("BUILD"),
            r#"
provider_state(provider = "go", root = "src", strict = True)
target(name = "t", driver = "d")
"#,
        )
        .unwrap();
        let provider = make_provider(&tmp_dir);
        let result = run_pkg_blocking(&provider, "p").unwrap();
        assert_eq!(result.targets.len(), 1);
        assert_eq!(result.states.len(), 1);
        let s = &result.states[0];
        assert_eq!(s.provider, "go");
        assert_eq!(
            s.args.get("root"),
            Some(&htvalue::Value::String("src".to_string()))
        );
        assert_eq!(s.args.get("strict"), Some(&htvalue::Value::Bool(true)));
        assert!(!s.args.contains_key("provider"));
    }

    #[test]
    fn test_provider_state_requires_provider_kwarg() {
        let tmp_dir = tempdir().unwrap();
        let pkg = tmp_dir.path().join("p");
        fs::create_dir_all(&pkg).unwrap();
        fs::write(pkg.join("BUILD"), "provider_state(root = \"x\")\n").unwrap();
        let provider = make_provider(&tmp_dir);
        let err = run_pkg_blocking(&provider, "p").expect_err("must error");
        assert!(format!("{err:#}").contains("missing provider"), "{err:#}");
    }

    #[test]
    fn test_struct_builtin_returns_dict() {
        let content = r#"
s = struct(name = "n", driver = "d", count = 3)
target(
    name = s["name"],
    driver = s["driver"],
    cfg = s,
)
"#;
        let config = run_target_config(content);
        match config.get("cfg") {
            Some(htvalue::Value::Map(m)) => {
                match m.get("name") {
                    Some(htvalue::Value::String(s)) => assert_eq!(s, "n"),
                    other => panic!("expected name string, got {other:?}"),
                }
                match m.get("driver") {
                    Some(htvalue::Value::String(s)) => assert_eq!(s, "d"),
                    other => panic!("expected driver string, got {other:?}"),
                }
                match m.get("count") {
                    Some(htvalue::Value::Int(i)) => assert_eq!(*i, 3),
                    other => panic!("expected count int, got {other:?}"),
                }
            }
            other => panic!("expected dict, got {other:?}"),
        }
    }

    #[test]
    fn test_heph_core_host_builtins() {
        let content = r#"
target(
    name = "t",
    driver = "d",
    os = heph.core.os(),
    arch = heph.core.arch(),
    os_raw = heph.core.os_raw(),
    arch_raw = heph.core.arch_raw(),
)
"#;
        let config = run_target_config(content);
        let expect = |key: &str, want: &str| match config.get(key) {
            Some(htvalue::Value::String(s)) => assert_eq!(s, want, "for {key}"),
            other => panic!("expected {key} string, got {other:?}"),
        };
        expect("os", hcore::htplatform::os());
        expect("arch", hcore::htplatform::arch());
        expect("os_raw", std::env::consts::OS);
        expect("arch_raw", std::env::consts::ARCH);
    }

    #[test]
    fn test_heph_core_num_cpu() {
        let content = r#"target(name = "t", driver = "d", n = heph.core.num_cpu())"#;
        let config = run_target_config(content);
        match config.get("n") {
            // The CPU count depends on the machine, so assert only that it is a
            // positive integer.
            Some(htvalue::Value::Int(i)) => assert!(*i >= 1, "num_cpu should be >= 1, got {i}"),
            other => panic!("expected num_cpu int, got {other:?}"),
        }
    }

    /// `json_encode` keeps the insertion order of a dict and maps each Starlark
    /// type to its JSON form. `json_decode` of that string gives the value back.
    /// It also reads nested values, a repeated key (the last one wins) and an int
    /// over 64 bits. It sorts the keys of an object.
    #[test]
    fn core_json_encode_and_decode_round_trip() {
        let content = r#"
v = {"b": [1, None, True, 1.5, ("t", -2)], "a": "x\"y", "é": {}}
enc = heph.core.json_encode(v)
doc = heph.core.json_decode('{"z": {"k": [null, false]}, "a": 1, "a": 2, "n": 123456789012345678901234567890, "f": 2.5e0}')
target(
    name = "t",
    driver = "d",
    enc = enc,
    round_trip = heph.core.json_decode(enc) == {"b": [1, None, True, 1.5, ["t", -2]], "a": "x\"y", "é": {}},
    keys = list(doc.keys()),
    doc_ok = doc == {"z": {"k": [None, False]}, "a": 2, "n": 123456789012345678901234567890, "f": 2.5},
    scalar = heph.core.json_decode(" \"s\" "),
    null_is_none = heph.core.json_decode("null") == None,
    int_key = heph.core.json_encode({1: 2}),
)
"#;
        let config = run_target_config(content);
        let string = |key: &str| match config.get(key) {
            Some(htvalue::Value::String(s)) => s.clone(),
            other => panic!("{key}: expected a string, got {other:?}"),
        };
        let truth = |key: &str| match config.get(key) {
            Some(htvalue::Value::Bool(b)) => assert!(*b, "{key} is false"),
            other => panic!("{key}: expected a bool, got {other:?}"),
        };
        assert_eq!(
            string("enc"),
            r#"{"b":[1,null,true,1.5,["t",-2]],"a":"x\"y","é":{}}"#
        );
        truth("round_trip");
        truth("doc_ok");
        truth("null_is_none");
        assert_eq!(string("scalar"), "s");
        assert_eq!(string("int_key"), r#"{"1":2}"#);
        match config.get("keys") {
            Some(htvalue::Value::List(keys)) => {
                let keys: Vec<_> = keys
                    .iter()
                    .map(|k| match k {
                        htvalue::Value::String(s) => s.as_str(),
                        other => panic!("key {other:?}"),
                    })
                    .collect();
                assert_eq!(keys, ["a", "f", "n", "z"]);
            }
            other => panic!("keys: expected a list, got {other:?}"),
        }
    }

    /// A value with no JSON form and malformed JSON fail the evaluation, and
    /// the error names the builtin.
    #[test]
    fn core_json_errors_name_the_builtin() {
        for (expr, want) in [
            (
                "heph.core.json_encode([heph.core.os])",
                "heph.core.json_encode",
            ),
            (
                "heph.core.json_decode('{')",
                "heph.core.json_decode: invalid JSON",
            ),
            (
                "heph.core.json_decode('')",
                "heph.core.json_decode: invalid JSON",
            ),
            (
                "heph.core.json_decode('[1] x')",
                "heph.core.json_decode: invalid JSON",
            ),
        ] {
            let err =
                run_target_config_err(&format!(r#"target(name = "t", driver = "d", v = {expr})"#));
            assert!(err.contains(want), "{expr}: {err}");
        }
    }

    /// Each value is the number of the host from which the engine takes its default
    /// capacity. The SDK helper accepts it in the `resources` of a target, memory
    /// over 2^31 included.
    #[test]
    fn core_resource_matches_the_engine_host_reads() {
        let content = r#"
cpu = heph.core.resource("cpu")
memory = heph.core.resource("memory")
target(name = "t", driver = "d", cpu = cpu, memory = memory, resources = {"cpu": cpu, "memory": memory})
"#;
        let config = run_target_config(content);
        let cpus = hcore::sysres::host_cpus();
        let memory = hcore::sysres::host_memory_bytes();
        match config.get("cpu") {
            Some(htvalue::Value::Float(f)) => assert_eq!(*f, cpus as f64),
            other => panic!("cpu should be a float, got {other:?}"),
        }
        match config.get("memory") {
            Some(htvalue::Value::Int(i)) => assert_eq!(u64::try_from(*i).ok(), Some(memory)),
            Some(htvalue::Value::Float(f)) => assert_eq!(*f, memory as f64),
            other => panic!("memory should be a number, got {other:?}"),
        }
        let declared = hplugin::driver::Resources::from_config(&config)
            .and_then(|r| r.parse(|p| Some(hcore::capacity::Unit::default_for(p))))
            .expect("valid resources");
        assert_eq!(
            declared.declared("cpu"),
            Some(cpus as u64 * hplugin::driver::Resources::MICROS_PER_CPU)
        );
        assert_eq!(declared.declared("memory"), Some(memory));
    }

    /// A custom pool has no host value. The error gives the name that was asked for
    /// and the two valid names. A name that is almost right is refused too.
    #[test]
    fn core_resource_unknown_name_names_the_valid_ones() {
        for name in ["docker", "cpus", "CPU", ""] {
            let err = run_target_config_err(&format!(
                r#"target(name = "t", driver = "d", n = heph.core.resource("{name}"))"#
            ));
            assert!(err.contains(&format!("{name:?}")), "{name:?}: {err}");
            assert!(
                err.contains(r#""cpu""#) && err.contains(r#""memory""#),
                "{name:?}: {err}"
            );
        }
    }

    /// Creates the packages `foo`, `foo/bar` and `other`, and evaluates
    /// `heph.core.packages("//foo/...")` from `foo`.
    #[test]
    fn test_heph_core_packages_prefix() {
        let tmp = tempdir().unwrap();
        let root = tmp.path();
        for p in ["foo", "foo/bar", "other"] {
            let d = root.join(p);
            fs::create_dir_all(&d).unwrap();
            fs::write(d.join("BUILD"), "").unwrap();
        }
        fs::write(
            root.join("foo/BUILD"),
            r#"target(name = "t", driver = "d", pkgs = heph.core.packages("//foo/..."))"#,
        )
        .unwrap();
        let provider = make_provider(&tmp);
        let result = run_pkg_blocking(&provider, "foo").expect("eval foo");
        let cfg = &result.targets[0].config;
        let names: Vec<&str> = match cfg.get("pkgs").unwrap() {
            htvalue::Value::List(v) => v
                .iter()
                .map(|e| match e {
                    htvalue::Value::String(s) => s.as_str(),
                    other => panic!("expected string pkg, got {other:?}"),
                })
                .collect(),
            other => panic!("expected pkgs list, got {other:?}"),
        };
        // `//foo/...` is the prefix `foo`. It matches `foo` and `foo/bar`, but not
        // `other` or the root package.
        assert_eq!(names, vec!["foo", "foo/bar"]);
    }

    /// The `pkgs` config value a BUILD file built from `heph.core.packages(...)`.
    fn packages_config(result: &RunResult) -> Vec<String> {
        match result.targets[0].config.get("pkgs").expect("pkgs config") {
            htvalue::Value::List(v) => v
                .iter()
                .map(|e| match e {
                    htvalue::Value::String(s) => s.clone(),
                    other => panic!("expected string pkg, got {other:?}"),
                })
                .collect(),
            other => panic!("expected pkgs list, got {other:?}"),
        }
    }

    /// `heph.core.packages()` must return the same packages in the same order on
    /// every run. The list goes into the config of the calling target, and so into
    /// its def hash. The walk collects into a `HashSet`, whose iteration order is
    /// random for each instance. Without the sort in `PackageList`, the def hash
    /// would change from run to run on an unchanged tree.
    ///
    /// The test compares with the exact list, because the order must stay
    /// byte-lexicographic: any other order, even a stable one, changes the def
    /// hashes that existing caches hold.
    #[test]
    fn test_heph_core_packages_order_is_stable_across_runs() {
        let tmp = tempdir().unwrap();
        let root = tmp.path();
        // With 40 packages (40! orders), a `HashSet` does not iterate in sorted
        // order by chance.
        let names: Vec<String> = (0..40).map(|i| format!("w/p{i:02}")).collect();
        for p in &names {
            let d = root.join(p);
            fs::create_dir_all(&d).unwrap();
            fs::write(d.join("BUILD"), "").unwrap();
        }
        fs::write(
            root.join("w/BUILD"),
            r#"target(name = "t", driver = "d", pkgs = heph.core.packages("//w/..."))"#,
        )
        .unwrap();

        let mut expected = vec!["w".to_string()];
        expected.extend(names.iter().cloned());

        for run in 0..5 {
            // A new provider gives a new `HashSet` seed. That is what differs
            // between two real runs over the same tree.
            let provider = make_provider(&tmp);
            let result = run_pkg_blocking(&provider, "w").expect("eval w");
            assert_eq!(packages_config(&result), expected, "run {run}");
        }
    }

    /// The provider walks the tree for the package list once and keeps the list for
    /// its lifetime. Two packages evaluated in one run must see the same list, even
    /// if the tree changes in between, for example when a codegen target writes
    /// into the workspace. Otherwise the def hash of a target would depend on the
    /// order in which packages are evaluated. With concurrent discovery, that order
    /// changes from run to run.
    #[test]
    fn test_heph_core_packages_frozen_within_a_run() {
        let tmp = tempdir().unwrap();
        let root = tmp.path();
        let build = r#"target(name = "t", driver = "d", pkgs = heph.core.packages("//w/..."))"#;
        for p in ["w/a", "w/b"] {
            let d = root.join(p);
            fs::create_dir_all(&d).unwrap();
            fs::write(d.join("BUILD"), build).unwrap();
        }
        // This walker caches nothing. So the test sees the package list being
        // kept, and not the walker's cache of listings, which is keyed by mtime.
        let provider = Provider {
            root: root.to_path_buf(),
            ..Provider::default()
        }
        .with_walker(Arc::new(CachedWalker::bypassing()));

        let first = packages_config(&run_pkg_blocking(&provider, "w/a").expect("eval w/a"));
        assert_eq!(first, vec!["w", "w/a", "w/b"]);

        // A package that appears during the run must not change what a later
        // evaluation sees.
        let late = root.join("w/c");
        fs::create_dir_all(&late).unwrap();
        fs::write(late.join("BUILD"), "").unwrap();

        let second = packages_config(&run_pkg_blocking(&provider, "w/b").expect("eval w/b"));
        assert_eq!(second, first);
    }

    /// A package path is not enough to decide a matcher on targets, such as
    /// `label(...)`. So `heph.core.packages` fails on one. An empty list would hide
    /// the mistake.
    #[test]
    fn test_heph_core_packages_rejects_target_level_matcher() {
        let tmp = tempdir().unwrap();
        let pkg = tmp.path().join("p");
        fs::create_dir_all(&pkg).unwrap();
        fs::write(pkg.join("BUILD"), r#"X = heph.core.packages("label(foo)")"#).unwrap();
        let provider = make_provider(&tmp);
        let err = run_pkg_blocking(&provider, "p").unwrap_err();
        assert!(
            err.to_string().contains("target-level info")
                || format!("{err:#}").contains("target-level info"),
            "expected target-level-info error, got: {err:#}"
        );
    }

    #[test]
    fn test_struct_builtin_rejects_positional() {
        let tmp_dir = tempdir().unwrap();
        let pkg = tmp_dir.path().join("p");
        fs::create_dir_all(&pkg).unwrap();
        fs::write(
            pkg.join("BUILD"),
            r#"
s = struct("positional")
target(name = "t", driver = "d")
"#,
        )
        .unwrap();
        let provider = make_provider(&tmp_dir);
        assert!(run_pkg_blocking(&provider, "p").is_err());
    }

    #[test]
    fn test_load_relative_dot_file_same_pkg() {
        let tmp_dir = tempdir().unwrap();
        let root = tmp_dir.path();
        let pkg = root.join("mypkg");
        fs::create_dir_all(&pkg).unwrap();
        fs::write(pkg.join("go.BUILD2"), "go_install = \"installed\"\n").unwrap();
        fs::write(
            pkg.join("BUILD"),
            r#"
load("./go.BUILD2", "go_install")
target(name = "t", driver = go_install)
"#,
        )
        .unwrap();

        let provider = make_provider(&tmp_dir);
        let result = run_pkg_blocking(&provider, "mypkg").unwrap();
        assert_eq!(result.targets.len(), 1);
        assert_eq!(result.targets[0].driver, "installed");
    }

    #[test]
    fn test_load_relative_parent_dir() {
        let tmp_dir = tempdir().unwrap();
        let root = tmp_dir.path();

        let lib = root.join("lib");
        fs::create_dir_all(&lib).unwrap();
        fs::write(lib.join("shared.BUILD"), "FOO = \"shared\"\n").unwrap();

        let app = root.join("app");
        fs::create_dir_all(&app).unwrap();
        fs::write(
            app.join("BUILD"),
            r#"
load("../lib/shared.BUILD", "FOO")
target(name = "t", driver = FOO)
"#,
        )
        .unwrap();

        let provider = make_provider(&tmp_dir);
        let result = run_pkg_blocking(&provider, "app").unwrap();
        assert_eq!(result.targets.len(), 1);
        assert_eq!(result.targets[0].driver, "shared");
    }

    #[test]
    fn test_load_relative_parent_dir_escaping_root_is_rejected() {
        // The workspace root is `tmp/root`, and `tmp/secret.BUILD` is outside it.
        // From the root package, `../secret.BUILD` is that file on disk. `load()`
        // must refuse it, and must not parse a file outside the workspace.
        let tmp_dir = tempdir().unwrap();
        let root = tmp_dir.path().join("root");
        fs::create_dir_all(&root).unwrap();
        fs::write(tmp_dir.path().join("secret.BUILD"), "SECRET = \"leaked\"\n").unwrap();
        fs::write(
            root.join("BUILD"),
            r#"
load("../secret.BUILD", "SECRET")
target(name = "t", driver = SECRET)
"#,
        )
        .unwrap();

        let provider = Provider {
            root: root.clone(),
            ..Provider::default()
        };
        let err = run_pkg_blocking(&provider, "").unwrap_err();
        let chain = err
            .chain()
            .map(|c| c.to_string())
            .collect::<Vec<_>>()
            .join(" | ");
        assert!(chain.contains("escapes workspace root"), "{chain}");
    }

    #[test]
    fn test_load_absolute_path_escaping_root_is_rejected() {
        let tmp_dir = tempdir().unwrap();
        let root = tmp_dir.path().join("root");
        fs::create_dir_all(&root).unwrap();
        fs::write(
            root.join("BUILD"),
            r#"load("//../../../../etc/hosts", "X")"#,
        )
        .unwrap();

        let provider = Provider {
            root,
            ..Provider::default()
        };
        let err = run_pkg_blocking(&provider, "").unwrap_err();
        let chain = err
            .chain()
            .map(|c| c.to_string())
            .collect::<Vec<_>>()
            .join(" | ");
        assert!(chain.contains("escapes workspace root"), "{chain}");
    }

    #[test]
    fn resolve_load_target_rejects_escape_from_nested_package() {
        let root = Path::new("/workspace");
        let err = resolve_load_target(root, "a/b", "../../../etc/hosts").unwrap_err();
        assert!(
            format!("{err:#}").contains("escapes workspace root"),
            "{err:#}"
        );
    }

    #[test]
    fn resolve_load_target_allows_in_bounds_paths() {
        let root = Path::new("/workspace");
        assert_eq!(
            resolve_load_target(root, "a/b", "../c/d.BUILD").unwrap(),
            root.join("a/c/d.BUILD")
        );
        assert_eq!(
            resolve_load_target(root, "a", "//lib/shared.BUILD").unwrap(),
            root.join("lib/shared.BUILD")
        );
        // A trailing slash has no meaning for `load()`, unlike for `fs.glob`, where
        // it tells a directory from a file. It must not stay in the filesystem
        // path: `stat` of a real file with a trailing slash fails with "not a
        // directory".
        assert_eq!(
            resolve_load_target(root, "a", "./sub/").unwrap(),
            root.join("a/sub")
        );
    }

    #[test]
    fn resolve_load_target_contains_leading_slash_smuggling() {
        // In `load("///etc/passwd")`, the text after `//` starts with `/`.
        // `Path::join` must not take it for an absolute path and drop the root.
        let root = Path::new("/workspace");
        assert_eq!(
            resolve_load_target(root, "", "///etc/passwd").unwrap(),
            root.join("etc/passwd")
        );
    }

    #[test]
    fn test_load_bare_path_rejected() {
        let tmp_dir = tempdir().unwrap();
        let root = tmp_dir.path();
        let pkg = root.join("p");
        fs::create_dir_all(&pkg).unwrap();
        fs::write(pkg.join("BUILD"), r#"load("foo.BUILD", "X")"#).unwrap();
        let provider = make_provider(&tmp_dir);
        let err = run_pkg_blocking(&provider, "p").unwrap_err();
        let chain = err
            .chain()
            .map(|c| c.to_string())
            .collect::<Vec<_>>()
            .join(" | ");
        assert!(chain.contains("must start with"), "{chain}");
    }

    #[test]
    fn test_load_target_in_other_package_registers_there() {
        // Loading the BUILD file of another package evaluates it. Its `target()`
        // calls register targets in that package, not in the package that loads it.
        let tmp_dir = tempdir().unwrap();
        let root = tmp_dir.path();

        let lib = root.join("lib");
        fs::create_dir_all(&lib).unwrap();
        fs::write(
            lib.join("BUILD"),
            r#"
target(name = "t_in_lib", driver = "d")
SHARED = "s"
"#,
        )
        .unwrap();

        let app = root.join("app");
        fs::create_dir_all(&app).unwrap();
        fs::write(
            app.join("BUILD"),
            r#"
load("//lib", "SHARED")
target(name = "t_in_app", driver = SHARED)
"#,
        )
        .unwrap();

        let provider = make_provider(&tmp_dir);
        let app_res = run_pkg_blocking(&provider, "app").unwrap();
        assert_eq!(app_res.targets.len(), 1);
        assert_eq!(app_res.targets[0].name, "t_in_app");
        assert_eq!(app_res.targets[0].driver, "s");

        // The `load()` evaluated `lib` and cached it. A query of `lib` returns the
        // targets defined there.
        let lib_res = run_pkg_blocking(&provider, "lib").unwrap();
        assert_eq!(lib_res.targets.len(), 1);
        assert_eq!(lib_res.targets[0].name, "t_in_lib");
    }

    #[test]
    fn test_target_unsupported_kwarg_type_errors_instead_of_panicking() {
        // A `target()` argument can be a namespace by mistake: `heph.fs` instead of
        // a call to one of its functions. That must be an error of the BUILD file.
        // A panic in `starlark_to_rust` would abort the whole LSP process.
        let tmp_dir = tempdir().unwrap();
        let pkg = tmp_dir.path().join("p");
        fs::create_dir_all(&pkg).unwrap();
        fs::write(
            pkg.join("BUILD"),
            r#"target(name = "t", driver = "d", bad = heph.fs)"#,
        )
        .unwrap();

        let provider = make_provider(&tmp_dir);
        let err = run_pkg_blocking(&provider, "p").expect_err("must error, not panic");
        assert!(
            format!("{err:#}").contains("unsupported starlark value type"),
            "{err:#}"
        );
    }

    fn expect_string_list(v: Option<&htvalue::Value>) -> Vec<String> {
        match v {
            Some(htvalue::Value::List(l)) => l
                .iter()
                .map(|e| match e {
                    htvalue::Value::String(s) => s.clone(),
                    other => panic!("expected string in list, got {other:?}"),
                })
                .collect(),
            other => panic!("expected list, got {other:?}"),
        }
    }

    #[test]
    fn test_heph_fs_glob_returns_pkg_relative_paths() {
        let tmp_dir = tempdir().unwrap();
        let pkg = tmp_dir.path().join("mypkg");
        fs::create_dir_all(pkg.join("src")).unwrap();
        fs::write(pkg.join("src").join("a.yaml"), "").unwrap();
        fs::write(pkg.join("src").join("b.yaml"), "").unwrap();
        fs::write(pkg.join("src").join("c.txt"), "").unwrap();
        fs::write(
            pkg.join("BUILD"),
            r#"target(name = "t", driver = "d", srcs = heph.fs.glob("src/*.yaml"))"#,
        )
        .unwrap();

        let provider = make_provider(&tmp_dir);
        let result = run_pkg_blocking(&provider, "mypkg").unwrap();
        let mut srcs = expect_string_list(result.targets[0].config.get("srcs"));
        srcs.sort();
        assert_eq!(
            srcs,
            vec!["src/a.yaml".to_string(), "src/b.yaml".to_string()]
        );
    }

    #[test]
    fn test_heph_fs_glob_no_matches_returns_empty_list() {
        let tmp_dir = tempdir().unwrap();
        let pkg = tmp_dir.path().join("mypkg");
        fs::create_dir_all(&pkg).unwrap();
        fs::write(
            pkg.join("BUILD"),
            r#"target(name = "t", driver = "d", srcs = heph.fs.glob("src/*.yaml"))"#,
        )
        .unwrap();

        let provider = make_provider(&tmp_dir);
        let result = run_pkg_blocking(&provider, "mypkg").unwrap();
        let srcs = expect_string_list(result.targets[0].config.get("srcs"));
        assert!(srcs.is_empty(), "expected empty list, got {srcs:?}");
    }

    #[test]
    fn test_heph_fs_glob_skips_directories() {
        let tmp_dir = tempdir().unwrap();
        let pkg = tmp_dir.path().join("mypkg");
        fs::create_dir_all(pkg.join("nested")).unwrap();
        fs::write(pkg.join("a.txt"), "").unwrap();
        fs::write(pkg.join("nested").join("b.txt"), "").unwrap();
        fs::write(
            pkg.join("BUILD"),
            r#"target(name = "t", driver = "d", srcs = heph.fs.glob("*"))"#,
        )
        .unwrap();

        let provider = make_provider(&tmp_dir);
        let result = run_pkg_blocking(&provider, "mypkg").unwrap();
        let srcs = expect_string_list(result.targets[0].config.get("srcs"));
        // `nested` is a directory, so the glob leaves it out.
        assert!(srcs.contains(&"a.txt".to_string()), "{srcs:?}");
        assert!(srcs.contains(&"BUILD".to_string()), "{srcs:?}");
        assert!(!srcs.iter().any(|s| s == "nested"), "{srcs:?}");
    }

    #[test]
    fn test_heph_fs_glob_at_workspace_root_returns_unprefixed() {
        let tmp_dir = tempdir().unwrap();
        let root = tmp_dir.path();
        fs::write(root.join("a.yaml"), "").unwrap();
        fs::write(root.join("b.yaml"), "").unwrap();
        fs::write(
            root.join("BUILD"),
            r#"target(name = "t", driver = "d", srcs = heph.fs.glob("*.yaml"))"#,
        )
        .unwrap();

        let provider = make_provider(&tmp_dir);
        let result = run_pkg_blocking(&provider, "").unwrap();
        let mut srcs = expect_string_list(result.targets[0].config.get("srcs"));
        srcs.sort();
        assert_eq!(srcs, vec!["a.yaml".to_string(), "b.yaml".to_string()]);
    }

    struct EchoFn;
    #[async_trait::async_trait]
    impl PluginFn for EchoFn {
        async fn call(&self, ctx: &FnCallContext<'_>, args: FnArgs) -> anyhow::Result<FnOutcome> {
            let arg = match args.positional.first() {
                Some(htvalue::Value::String(s)) => s.clone(),
                _ => anyhow::bail!("echo expects a string"),
            };
            Ok(htvalue::Value::String(format!("{}:{}", ctx.pkg, arg)).into())
        }
    }

    #[test]
    fn test_provider_function_exposed_as_heph_namespace() {
        let tmp_dir = tempdir().unwrap();
        let pkg = tmp_dir.path().join("mypkg");
        fs::create_dir_all(&pkg).unwrap();
        fs::write(
            pkg.join("BUILD"),
            r#"target(name = "t", driver = "d", v = heph.myprov.echo("hi"))"#,
        )
        .unwrap();

        let mut provider = Provider {
            root: tmp_dir.path().to_path_buf(),
            ..Provider::default()
        };
        let mut reg = FunctionRegistry::default();
        reg.insert(
            "myprov",
            vec![hplugin::function::PluginFnDef {
                name: "echo".to_string(),
                signature: FnSignature {
                    positional: vec![Param::required("v", ParamType::String)],
                    named: vec![],
                    variadic: None,
                    returns: ParamType::String,
                },
                doc: String::new(),
                func: Arc::new(EchoFn),
            }],
        )
        .expect("insert");
        provider.functions = FunctionSource::Fixed(Arc::new(reg));

        let result = run_pkg_blocking(&provider, "mypkg").unwrap();
        match result.targets[0].config.get("v") {
            Some(htvalue::Value::String(s)) => assert_eq!(s, "mypkg:hi"),
            other => panic!("expected echoed string, got {other:?}"),
        }
    }

    /// A plugin function that declares targets. When a BUILD file calls it, it
    /// declares a configured `exec` target and provider state for the package, and
    /// returns the address of the target. The author of a tool can ship such a
    /// wrapper instead of a cdylib.
    struct CodegenFn;
    #[async_trait::async_trait]
    impl PluginFn for CodegenFn {
        async fn call(&self, ctx: &FnCallContext<'_>, args: FnArgs) -> anyhow::Result<FnOutcome> {
            let name = match args.named.get("name") {
                Some(htvalue::Value::String(s)) => s.clone(),
                _ => anyhow::bail!("codegen expects a string `name`"),
            };
            let addr = format!("//{}:{}", ctx.pkg, name);
            let mut config = HashMap::new();
            config.insert(
                "run".to_string(),
                htvalue::Value::List(vec![
                    htvalue::Value::String("gen".to_string()),
                    htvalue::Value::String("$OUT".to_string()),
                ]),
            );
            let mut outcome = FnOutcome::from(htvalue::Value::String(addr));
            outcome
                .declare_target(DeclaredTarget {
                    name,
                    driver: "exec".to_string(),
                    config,
                    ..Default::default()
                })
                .declare_state(DeclaredState {
                    provider: "codegen".to_string(),
                    args: HashMap::from([(
                        "toolchain".to_string(),
                        htvalue::Value::String("v1".to_string()),
                    )]),
                });
            Ok(outcome)
        }
    }

    fn provider_with_fn(tmp_dir: &tempfile::TempDir, name: &str, f: Arc<dyn PluginFn>) -> Provider {
        let mut provider = Provider {
            root: tmp_dir.path().to_path_buf(),
            ..Provider::default()
        };
        let mut reg = FunctionRegistry::default();
        reg.insert(
            "codegen",
            vec![hplugin::function::PluginFnDef {
                name: name.to_string(),
                signature: FnSignature {
                    positional: vec![],
                    named: vec![Param::required("name", ParamType::String)],
                    variadic: None,
                    returns: ParamType::String,
                },
                doc: String::new(),
                func: f,
            }],
        )
        .expect("insert");
        provider.functions = FunctionSource::Fixed(Arc::new(reg));
        provider
    }

    #[test]
    fn test_provider_function_declares_target() {
        let tmp_dir = tempdir().unwrap();
        let pkg = tmp_dir.path().join("mypkg");
        fs::create_dir_all(&pkg).unwrap();
        // The call returns the address of the declared target, and the rest of the
        // BUILD file can use it.
        fs::write(
            pkg.join("BUILD"),
            r#"a = heph.codegen.rule(name = "gen_a")
target(name = "use", driver = "d", dep = a)"#,
        )
        .unwrap();

        let provider = provider_with_fn(&tmp_dir, "rule", Arc::new(CodegenFn));
        let result = run_pkg_blocking(&provider, "mypkg").unwrap();

        // The declared target is in the calling package, like a hand-written one.
        assert_eq!(result.targets.len(), 2, "declared + hand-written");
        assert_eq!(
            result.targets[1].config.get("dep"),
            Some(&htvalue::Value::String("//mypkg:gen_a".to_string()))
        );
        let t = &result.targets[0];
        assert_eq!(t.name, "gen_a");
        assert_eq!(t.driver, "exec");
        assert_eq!(
            expect_string_list(t.config.get("run")),
            vec!["gen".to_string(), "$OUT".to_string()]
        );

        // The declared `provider_state` is in the package too.
        assert_eq!(result.states.len(), 1, "one declared state");
        assert_eq!(result.states[0].provider, "codegen");
        assert_eq!(
            result.states[0].args.get("toolchain"),
            Some(&htvalue::Value::String("v1".to_string()))
        );
    }

    /// A declaring function whose whole outcome is fixed by the test.
    struct DeclareFn(fn() -> FnOutcome);
    #[async_trait::async_trait]
    impl PluginFn for DeclareFn {
        async fn call(&self, _ctx: &FnCallContext<'_>, _args: FnArgs) -> anyhow::Result<FnOutcome> {
            Ok((self.0)())
        }
    }

    fn declared(targets: Vec<DeclaredTarget>, states: Vec<DeclaredState>) -> FnOutcome {
        FnOutcome::from_parts(
            htvalue::Value::String("//mypkg:x".to_string()),
            targets,
            states,
        )
    }

    fn exec_target(name: &str) -> DeclaredTarget {
        DeclaredTarget {
            name: name.to_string(),
            driver: "exec".to_string(),
            ..Default::default()
        }
    }

    /// Evaluate `BUILD` in `mypkg` with `heph.codegen.rule` bound to `f`.
    fn run_declaring(build: &str, f: fn() -> FnOutcome) -> anyhow::Result<Arc<RunResult>> {
        let tmp_dir = tempdir().unwrap();
        let pkg = tmp_dir.path().join("mypkg");
        fs::create_dir_all(&pkg).unwrap();
        fs::write(pkg.join("BUILD"), build).unwrap();
        let provider = provider_with_fn(&tmp_dir, "rule", Arc::new(DeclareFn(f)));
        run_pkg_blocking(&provider, "mypkg")
    }

    /// Evaluation records two things about a call that declares a target
    /// ([`Evaluated`]). One is the digest of the text that was evaluated. The other
    /// is whether the arguments of the call are the options of the target. They are
    /// for a `target()` call, but not for a plugin function.
    #[test]
    fn a_declaration_records_what_was_evaluated() {
        let build = "target(name = \"t\", driver = \"d\")\nheph.codegen.rule(name = \"x\")\n";
        let ok =
            run_declaring(build, || declared(vec![exec_target("x")], vec![])).expect("evaluates");
        let evaluated = |name: &str| {
            ok.targets
                .iter()
                .find(|t| t.name == name)
                .and_then(|t| t.site.source.as_ref())
                .and_then(SpecSource::evaluated)
                .unwrap_or_else(|| panic!("{name} records its evaluation"))
        };
        let content = source_index::content_digest(build);
        assert_eq!(
            evaluated("t"),
            Evaluated {
                content,
                args: CallArgs::Options
            }
        );
        assert_eq!(
            evaluated("x"),
            Evaluated {
                content,
                args: CallArgs::Other
            }
        );
    }

    /// Two declarations of one address with different configs fail the package,
    /// wherever they are. Of identical declarations, the first is kept.
    #[test]
    fn duplicate_target_diverging_configs() {
        let none = || declared(vec![], vec![]);
        let err = |build: &str| format!("{:#}", run_declaring(build, none).unwrap_err());

        let e = err(
            "target(name = \"t\", driver = \"d\", url = \"a\")\ntarget(name = \"t\", driver = \"d\", url = \"b\", labels = [\"x\"])\n",
        );
        assert!(
            e.contains(
                "//mypkg:t is declared twice with different configs: mypkg/BUILD:1 and \
                 mypkg/BUILD:2. They differ in config.url, labels. If both come from a matrix \
                 cell, put the cell's axis values in the target name; otherwise remove one \
                 declaration, or make them identical"
            ),
            "{e}"
        );

        // Each declared field on its own.
        for (a, b, field) in [
            ("labels = [\"x\"]", "labels = [\"y\"]", "labels"),
            (
                "transitive = {\"deps\": {\"g\": [\":a\"]}}",
                "transitive = {\"deps\": {\"g\": [\":b\"]}}",
                "transitive.deps",
            ),
            (
                "transitive = {\"tools\": {\"g\": [\":a\"]}}",
                "transitive = {\"tools\": {\"g\": [\":b\"]}}",
                "transitive.tools",
            ),
            (
                "transitive = {\"env\": {\"A\": \"1\"}}",
                "transitive = {\"env\": {\"A\": \"2\"}}",
                "transitive.env",
            ),
            ("approval = True", "approval = False", "approval"),
            (
                "approval = {\"required\": True, \"notice\": [\"a\"]}",
                "approval = {\"required\": True, \"notice\": [\"b\"]}",
                "approval",
            ),
            ("doc = \"A\"", "doc = \"B\"", "doc"),
            ("doc = \"A\"", "", "doc"),
            (
                "params = {\"x\": heph.core.param()}",
                "params = {\"x\": heph.core.param(default = \"1\")}",
                "params",
            ),
            ("attach = [\"a.go\"]", "attach = [\"b.go\"]", "attach"),
            (
                "attach = [heph.core.attach(\"a.go\", line = 1)]",
                "attach = [heph.core.attach(\"a.go\", line = 2)]",
                "attach",
            ),
            (
                "endpoints = {\"debug\": heph.core.endpoint(protocol = \"delve\", port = 1)}",
                "endpoints = {\"debug\": heph.core.endpoint(protocol = \"delve\", port = 2)}",
                "endpoints",
            ),
        ] {
            let e = err(&format!(
                "target(name = \"t\", driver = \"d\", {a})\ntarget(name = \"t\", driver = \"d\", {b})\n"
            ));
            assert!(
                e.contains(&format!("They differ in {field}. If both")),
                "{a} vs {b}: {e}"
            );
        }

        // Identical declarations, with config dicts built in different orders, give
        // one target, at the position of the first.
        let ok = run_declaring(
            "target(name = \"t\", driver = \"d\", m = {\"a\": 1, \"b\": [2.5]}, n = 1)\ntarget(name = \"u\", driver = \"d\")\ntarget(n = 1, driver = \"d\", name = \"t\", m = {\"b\": [2.5], \"a\": 1})\n",
            none,
        )
        .expect("identical declarations collapse");
        let names: Vec<&str> = ok.targets.iter().map(|t| t.name.as_str()).collect();
        assert_eq!(names, ["t", "u"]);
        // The same with deps, tools, env, labels and approval.
        let full = "driver = \"d\", deps = [\":a\", \":b\"], tools = [\":t\"], labels = [\"l\"], \
                    approval = True, transitive = {\"deps\": {\"g\": [\":c\"]}, \"tools\": {\"g\": [\":u\"]}, \"env\": {\"A\": \"1\"}}";
        let ok = run_declaring(
            &format!("target(name = \"t\", {full})\ntarget(name = \"t\", {full})\n"),
            none,
        )
        .expect("identical declarations with deps and tools collapse");
        assert_eq!(ok.targets.len(), 1);
        assert!(!ok.targets[0].transitive.deps().is_empty());
        assert!(!ok.targets[0].transitive.tools().is_empty());

        // -0.0 and 0.0 are different. So are an omitted driver and an explicit one.
        let e = err(
            "target(name = \"t\", driver = \"d\", f = 0.0)\ntarget(name = \"t\", driver = \"d\", f = -0.0)\n",
        );
        assert!(e.contains("They differ in config.f."), "{e}");
        let e = err("target(name = \"t\")\ntarget(name = \"t\", driver = \"exec\")\n");
        assert!(e.contains("They differ in driver."), "{e}");

        // A plugin function and a `target()` declare one address.
        let e = format!(
            "{:#}",
            run_declaring(
                "target(name = \"x\", driver = \"bash\")\nheph.codegen.rule(name = \"x\")\n",
                || declared(vec![exec_target("x")], vec![]),
            )
            .unwrap_err()
        );
        assert!(
            e.contains("//mypkg:x is declared twice with different configs: mypkg/BUILD:1 and mypkg/BUILD:2. They differ in driver."),
            "{e}"
        );
        // Identical ones give one target.
        let ok = run_declaring(
            "target(name = \"x\", driver = \"exec\")\nheph.codegen.rule(name = \"x\")\n",
            || declared(vec![exec_target("x")], vec![]),
        )
        .expect("identical plugin declaration");
        assert_eq!(ok.targets.len(), 1);

        // Across two BUILD files of one package.
        let tmp_dir = tempdir().unwrap();
        let pkg = tmp_dir.path().join("mypkg");
        fs::create_dir_all(&pkg).unwrap();
        fs::write(
            pkg.join("BUILD"),
            "target(name = \"t\", driver = \"d\", v = 1)\n",
        )
        .unwrap();
        fs::write(
            pkg.join("more.BUILD"),
            "\ntarget(name = \"t\", driver = \"d\", v = 2)\n",
        )
        .unwrap();
        let provider = Provider {
            root: tmp_dir.path().to_path_buf(),
            build_file_patterns: vec![
                glob::Pattern::new("BUILD").unwrap(),
                glob::Pattern::new("*.BUILD").unwrap(),
            ],
            ..Provider::default()
        };
        let e = format!("{:#}", run_pkg_blocking(&provider, "mypkg").unwrap_err());
        assert!(
            e.contains("mypkg/BUILD:1 and mypkg/more.BUILD:2. They differ in config.v."),
            "{e}"
        );
    }

    fn declaring_err(f: fn() -> FnOutcome) -> String {
        let err = run_declaring(r#"heph.codegen.rule(name = "x")"#, f).unwrap_err();
        format!("{err:#}")
    }

    /// A plugin function that returns an empty target name is an error, as it is for
    /// the `target()` builtin. Otherwise a bug in a wrapper would declare a target
    /// with no name.
    #[test]
    fn test_provider_function_empty_target_name_errors() {
        let chain = declaring_err(|| declared(vec![exec_target("")], vec![]));
        assert!(chain.contains("heph.codegen.rule"), "{chain}");
        assert!(chain.contains("name cannot be empty"), "{chain}");
    }

    /// A declared target follows the same label grammar as `target()`. Otherwise a
    /// plugin could add a label that no `label(...)` query can name.
    #[test]
    fn test_provider_function_declared_target_label_is_validated() {
        let chain = declaring_err(|| {
            let mut t = exec_target("x");
            t.labels = vec!["has space".to_string()];
            declared(vec![t], vec![])
        });
        assert!(chain.contains("heph.codegen.rule"), "{chain}");
        assert!(chain.contains("invalid label"), "{chain}");
    }

    /// A plugin function cannot pass a key that `target()` reads itself as a driver
    /// option.
    #[test]
    fn test_provider_function_declared_reserved_config_key_errors() {
        let chain = declaring_err(|| {
            let mut t = exec_target("x");
            t.config.insert(
                "labels".to_string(),
                htvalue::Value::String("l".to_string()),
            );
            declared(vec![t], vec![])
        });
        assert!(
            chain.contains("`labels` is a field of the declaration"),
            "{chain}"
        );
    }

    #[test]
    fn test_provider_function_declared_state_without_provider_errors() {
        let chain = declaring_err(|| declared(vec![], vec![DeclaredState::default()]));
        assert!(chain.contains("heph.codegen.rule"), "{chain}");
        assert!(chain.contains("missing provider"), "{chain}");
    }

    /// One call that declares a name twice is an error. Otherwise the second target
    /// would be hidden without a message, because `get` takes the first.
    #[test]
    fn test_provider_function_duplicate_declared_target_errors() {
        let chain = declaring_err(|| declared(vec![exec_target("x"), exec_target("x")], vec![]));
        assert!(
            chain.contains("declared target \"x\" more than once"),
            "{chain}"
        );
    }

    /// Of two states for one provider, the last one wins. So the iteration order of
    /// a function would decide how the package is configured. Tests could be on in
    /// one run and off in the next, and no hash would show a mistake.
    #[test]
    fn test_provider_function_duplicate_declared_state_errors() {
        let chain = declaring_err(|| {
            let dup = || DeclaredState {
                provider: "go".to_string(),
                ..Default::default()
            };
            declared(vec![], vec![dup(), dup()])
        });
        assert!(
            chain.contains("declared provider_state for \"go\" more than once"),
            "{chain}"
        );
    }

    /// The order of the targets in a package reaches the def hashes of other
    /// targets. So it must not depend on the order in which the function declares
    /// them, which can come from a walk of a `HashMap`. Among the hand-written
    /// targets, the declared ones are at the position of the call.
    #[test]
    fn test_provider_function_declarations_are_ordered_by_name() {
        let result = run_declaring(
            "target(name = \"first\", driver = \"d\")\n\
             heph.codegen.rule(name = \"x\")\n\
             target(name = \"last\", driver = \"d\")",
            || {
                declared(
                    vec![exec_target("b"), exec_target("a")],
                    vec![
                        DeclaredState {
                            provider: "zed".to_string(),
                            ..Default::default()
                        },
                        DeclaredState {
                            provider: "alpha".to_string(),
                            ..Default::default()
                        },
                    ],
                )
            },
        )
        .unwrap();
        let names: Vec<&str> = result.targets.iter().map(|t| t.name.as_str()).collect();
        assert_eq!(names, ["first", "a", "b", "last"]);
        let providers: Vec<&str> = result.states.iter().map(|s| s.provider.as_str()).collect();
        assert_eq!(providers, ["alpha", "zed"]);
    }

    /// A declared `transitive` is parsed exactly as `target(transitive = …)` is:
    /// relative addresses resolve against the calling package, every dep is
    /// hashed, and ids are deterministic. A declaration does not hold a typed
    /// `Sandbox`, because a plugin could then declare a transitive dep that is not
    /// hashed. Every consumer would get stale cache hits from it.
    #[test]
    fn test_provider_function_declared_transitive_matches_hand_written() {
        let result = run_declaring(
            r#"
heph.codegen.rule(name = "x")
target(name = "hand", driver = "exec", transitive = {"deps": {"g": [":sib", "//other:t"], "a": [":one"]}})
"#,
            || {
                let mut t = exec_target("decl");
                t.transitive = htvalue::Value::Map(
                    [(
                        "deps".to_string(),
                        htvalue::Value::Map(
                            [
                                (
                                    "g".to_string(),
                                    htvalue::Value::List(vec![
                                        htvalue::Value::String(":sib".to_string()),
                                        htvalue::Value::String("//other:t".to_string()),
                                    ]),
                                ),
                                (
                                    "a".to_string(),
                                    htvalue::Value::List(vec![htvalue::Value::String(
                                        ":one".to_string(),
                                    )]),
                                ),
                            ]
                            .into(),
                        ),
                    )]
                    .into(),
                );
                declared(vec![t], vec![])
            },
        )
        .unwrap();
        let by_name = |n: &str| {
            result
                .targets
                .iter()
                .find(|t| t.name == n)
                .unwrap_or_else(|| panic!("no target {n}"))
        };
        let (decl, hand) = (by_name("decl"), by_name("hand"));
        assert_eq!(decl.transitive.deps.len(), 3);
        assert!(decl.transitive.deps.iter().all(|d| d.hash && d.runtime));
        assert_eq!(
            format!("{:?}", decl.transitive.deps),
            format!("{:?}", hand.transitive.deps)
        );
    }

    /// A BUILD file can pass the **named** parameters that a plugin function
    /// declares. The dispatch must not call Starlark's `no_named_args()`, which
    /// rejects every keyword argument before the function's own signature is read.
    /// With it, `heph.go.gocache_addr(goos = "linux")` and every `heph.auth.*`
    /// constructor fail with Starlark's "extra named parameter".
    #[test]
    fn a_provider_function_accepts_its_declared_named_arguments() {
        struct SuffixFn;
        #[async_trait::async_trait]
        impl PluginFn for SuffixFn {
            async fn call(
                &self,
                _ctx: &FnCallContext<'_>,
                args: FnArgs,
            ) -> anyhow::Result<FnOutcome> {
                let base = match args.positional.first() {
                    Some(htvalue::Value::String(s)) => s.clone(),
                    _ => anyhow::bail!("expected a string"),
                };
                let suffix = match args.named.get("suffix") {
                    Some(htvalue::Value::String(s)) => s.clone(),
                    _ => String::new(),
                };
                Ok(htvalue::Value::String(format!("{base}{suffix}")).into())
            }
        }

        let tmp_dir = tempdir().unwrap();
        let pkg = tmp_dir.path().join("mypkg");
        fs::create_dir_all(&pkg).unwrap();
        fs::write(
            pkg.join("BUILD"),
            r#"target(name = "t", driver = "d", v = heph.myprov.tag("a", suffix = "-b"))"#,
        )
        .unwrap();

        let mut provider = Provider {
            root: tmp_dir.path().to_path_buf(),
            ..Provider::default()
        };
        let mut reg = FunctionRegistry::default();
        reg.insert(
            "myprov",
            vec![hplugin::function::PluginFnDef {
                name: "tag".to_string(),
                signature: FnSignature {
                    positional: vec![Param::required("base", ParamType::String)],
                    named: vec![Param::optional(
                        "suffix",
                        ParamType::String,
                        htvalue::Value::String(String::new()),
                    )],
                    variadic: None,
                    returns: ParamType::String,
                },
                doc: String::new(),
                func: Arc::new(SuffixFn),
            }],
        )
        .expect("insert");
        provider.functions = FunctionSource::Fixed(Arc::new(reg));

        let result = run_pkg_blocking(&provider, "mypkg").unwrap();
        match result.targets[0].config.get("v") {
            Some(htvalue::Value::String(s)) => assert_eq!(s, "a-b"),
            other => panic!("expected the named argument to be applied, got {other:?}"),
        }
    }

    /// The function's own signature rejects a keyword that it does not declare. Its
    /// error can name the keywords that the function accepts, which Starlark's
    /// error cannot.
    #[test]
    fn an_undeclared_keyword_argument_is_rejected_by_the_functions_own_signature() {
        let tmp_dir = tempdir().unwrap();
        let pkg = tmp_dir.path().join("mypkg");
        fs::create_dir_all(&pkg).unwrap();
        fs::write(
            pkg.join("BUILD"),
            r#"target(name = "t", driver = "d", v = heph.myprov.echo("hi", nope = 1))"#,
        )
        .unwrap();

        let mut provider = Provider {
            root: tmp_dir.path().to_path_buf(),
            ..Provider::default()
        };
        let mut reg = FunctionRegistry::default();
        reg.insert(
            "myprov",
            vec![hplugin::function::PluginFnDef {
                name: "echo".to_string(),
                signature: FnSignature {
                    positional: vec![Param::required("v", ParamType::String)],
                    named: vec![],
                    variadic: None,
                    returns: ParamType::String,
                },
                doc: String::new(),
                func: Arc::new(EchoFn),
            }],
        )
        .expect("insert");
        provider.functions = FunctionSource::Fixed(Arc::new(reg));

        let err = run_pkg_blocking(&provider, "mypkg").unwrap_err();
        let msg = format!("{err:#}");
        assert!(
            msg.contains("unknown keyword argument `nope`"),
            "the function's own validator must be the one that answers: {msg}"
        );
    }

    #[test]
    fn test_unknown_provider_function_errors() {
        let tmp_dir = tempdir().unwrap();
        let pkg = tmp_dir.path().join("mypkg");
        fs::create_dir_all(&pkg).unwrap();
        fs::write(
            pkg.join("BUILD"),
            r#"target(name = "t", driver = "d", v = heph.nope.bar())"#,
        )
        .unwrap();

        // `make_provider` registers only the `fs` functions, so `heph.nope` is
        // undefined.
        let provider = make_provider(&tmp_dir);
        let err = run_pkg_blocking(&provider, "mypkg").unwrap_err();
        let chain = format!("{err:#}");
        assert!(
            chain.contains("nope"),
            "expected error to name `nope`: {chain}"
        );
    }

    /// Evaluates a BUILD file whose `target` reads `call`, and returns the error
    /// chain.
    fn eval_expr_err(call: &str) -> String {
        let tmp_dir = tempdir().unwrap();
        let pkg = tmp_dir.path().join("mypkg");
        fs::create_dir_all(&pkg).unwrap();
        fs::write(
            pkg.join("BUILD"),
            format!(r#"target(name = "t", driver = "d", v = {call})"#),
        )
        .unwrap();
        let provider = make_provider(&tmp_dir);
        let err = run_pkg_blocking(&provider, "mypkg").unwrap_err();
        format!("{err:#}")
    }

    #[test]
    fn provider_fn_missing_required_arg_errors() {
        let msg = eval_expr_err("heph.fs.glob()");
        assert!(msg.contains("pattern"), "{msg}");
    }

    #[test]
    fn provider_fn_wrong_arg_type_errors() {
        let msg = eval_expr_err("heph.fs.glob(123)");
        assert!(msg.contains("heph.fs.glob"), "{msg}");
        assert!(msg.contains("expected string"), "{msg}");
    }

    #[test]
    fn provider_fn_too_many_positional_errors() {
        let msg = eval_expr_err(r#"heph.fs.glob("a", "b")"#);
        assert!(
            msg.contains("at most 1 positional") || msg.contains("too many"),
            "{msg}"
        );
    }

    #[test]
    fn provider_fn_unknown_kwarg_errors() {
        let msg = eval_expr_err(r#"heph.fs.glob("*.rs", bogus = 1)"#);
        assert!(msg.contains("bogus"), "{msg}");
    }

    #[test]
    fn provider_fn_join_rejects_non_string_variadic() {
        // `join` takes any number of strings, and nothing else.
        let msg = eval_expr_err(r#"heph.fs.join("a", 1)"#);
        assert!(msg.contains("expected string"), "{msg}");
    }

    #[test]
    fn provider_fn_join_accepts_variadic() {
        let tmp_dir = tempdir().unwrap();
        let pkg = tmp_dir.path().join("mypkg");
        fs::create_dir_all(&pkg).unwrap();
        fs::write(
            pkg.join("BUILD"),
            r#"target(name = "t", driver = "d", v = heph.fs.join("a", "b", "c"))"#,
        )
        .unwrap();
        let provider = make_provider(&tmp_dir);
        let result = run_pkg_blocking(&provider, "mypkg").unwrap();
        match result.targets[0].config.get("v") {
            Some(htvalue::Value::String(s)) => assert_eq!(s, "a/b/c"),
            other => panic!("expected joined path, got {other:?}"),
        }
    }

    fn base_field_ty(name: &str) -> ParamType {
        target_base_fields()
            .into_iter()
            .find(|f| f.name == name)
            .unwrap_or_else(|| panic!("no base field {name}"))
            .ty
    }

    /// The schema of `transitive` accepts exactly the shapes that `sandbox_from`
    /// takes. The LSP must not flag a valid sandbox, and must flag a key that
    /// `sandbox_from` refuses.
    #[test]
    fn transitive_schema_matches_what_sandbox_from_accepts() {
        use htvalue::Value;
        let s = |v: &str| Value::String(v.to_string());
        let l = |vs: &[&str]| Value::List(vs.iter().map(|v| s(v)).collect());
        let m = |pairs: Vec<(&str, Value)>| {
            Value::Map(pairs.into_iter().map(|(k, v)| (k.to_string(), v)).collect())
        };
        let ty = base_field_ty("transitive");
        let pkg = PkgBuf::from("p");
        let accepted = [
            m(vec![("deps", s("//a:b"))]),
            m(vec![("deps", l(&["//a:b", "//a:c"]))]),
            m(vec![(
                "tools",
                m(vec![("go", s("//t:go")), ("cc", l(&["//t:cc"]))]),
            )]),
            m(vec![("env", m(vec![("K", s("v"))]))]),
            m(vec![
                ("pass_env", s("HOME")),
                ("runtime_pass_env", l(&["TERM"])),
            ]),
        ];
        for v in accepted {
            sandbox_from(v.clone(), &pkg).unwrap_or_else(|e| panic!("{v:?}: {e:#}"));
            assert!(
                ty.matches(&v),
                "{v:?} parses but {} refuses it",
                ty.render()
            );
        }
        let refused = m(vec![("runtime_env", m(vec![("K", s("v"))]))]);
        sandbox_from(refused.clone(), &pkg).expect_err("runtime_env is not a transitive key");
        assert!(!ty.matches(&refused));
        let doc = target_base_fields()
            .into_iter()
            .find(|f| f.name == "transitive")
            .expect("transitive")
            .doc;
        assert!(!doc.contains("runtime_env"), "{doc}");
    }

    /// The schema of `approval` accepts `notice` as a bare string, as
    /// `approval_from` does.
    #[test]
    fn approval_schema_matches_what_approval_from_accepts() {
        use htvalue::Value;
        let ty = base_field_ty("approval");
        let v = Value::Map(HashMap::from([
            ("required".to_string(), Value::Bool(true)),
            ("notice".to_string(), Value::String("srcs".to_string())),
        ]));
        approval_from(v.clone()).expect("bare-string notice parses");
        assert!(ty.matches(&v), "{}", ty.render());
        assert!(ty.matches(&Value::Bool(true)));
        let typo = Value::Map(HashMap::from([("requred".to_string(), Value::Bool(true))]));
        approval_from(typo.clone()).expect_err("unknown key");
        assert!(!ty.matches(&typo));
    }

    fn no_declarations() -> FnOutcome {
        declared(vec![], vec![])
    }

    /// The four metadata keywords become the target's checked `meta`. None of them
    /// reaches its driver config, so none can reach a hash.
    #[test]
    fn target_metadata_keywords_parse() {
        use hplugin::provider::EntryKind;
        let ok = run_declaring(
            r##"
target(name = "plain", driver = "d")
target(name = "t", driver = "d", entrypoint = True,
    doc = """# Run test

    One test, uncached.""",
    params = {"test": heph.core.param(), "port": heph.core.param(default = "5678")},
    endpoints = {
        "debug": heph.core.endpoint(protocol = "debugpy", port = 5678, program = ":bin"),
    },
    attach = [
        "migrations/*.sql",
        heph.core.attach("fixtures.yaml", line = 1),
        heph.core.attach(["a_test.py", "b_test.py"], pattern = r"^def (test_\w+)\(",
            bind = {"test": "{file}::{symbol}"}),
    ],
)
"##,
            no_declarations,
        )
        .expect("evaluates");
        let plain = ok.target("plain").expect("plain");
        assert!(plain.meta.is_none(), "nothing declared costs one None");

        let t = ok.target("t").expect("t");
        for k in ["doc", "params", "attach", "endpoints"] {
            assert!(!t.config.contains_key(k), "{k} is not driver config");
        }
        assert!(t.config.contains_key("entrypoint"));
        let meta = t.meta.as_deref().expect("meta");
        let doc = meta.doc.as_ref().expect("doc");
        // A doc is normalized, with a warning, and never refused.
        assert_eq!(doc.title().as_ref(), "Run test");
        assert_eq!(doc.body().as_ref(), "One test, uncached.");
        let params: Vec<(&str, Option<&str>)> = meta
            .params
            .iter()
            .map(|(n, p)| (n.as_str(), p.default.as_ref().map(|d| d.as_str())))
            .collect();
        assert_eq!(params, [("port", Some("5678")), ("test", None)]);
        assert!(meta.is_family());
        let [debug] = &meta.endpoints[..] else {
            panic!("one endpoint: {:?}", meta.endpoints)
        };
        assert_eq!(debug.name.as_str(), "debug");
        assert_eq!(debug.protocol.as_ref(), "debugpy");
        assert_eq!(debug.port.get(), 5678);
        // A relative program resolves against the package, as a dep does.
        assert_eq!(
            debug.program.as_ref().map(|a| a.format()).as_deref(),
            Some("//mypkg:bin")
        );
        let kinds: Vec<&EntryKind> = meta.attach.iter().map(|e| e.kind()).collect();
        assert!(matches!(kinds[..], [
            EntryKind::File,
            EntryKind::Line(l),
            EntryKind::Pattern(_)
        ] if l.get() == 1));
        assert_eq!(
            meta.attach_hint(),
            [
                "a_test.py",
                "b_test.py",
                "fixtures.yaml",
                "migrations/*.sql"
            ]
        );

        // `None` counts as the keyword left out, as for `labels`.
        let ok = run_declaring(
            "target(name = \"t\", driver = \"d\", doc = None, params = None, attach = None, endpoints = None)\n",
            no_declarations,
        )
        .expect("evaluates");
        assert!(ok.target("t").expect("t").meta.is_none());
        // An empty doc counts as no doc.
        let ok = run_declaring(
            "target(name = \"t\", driver = \"d\", doc = \"  \\n \")\n",
            no_declarations,
        )
        .expect("evaluates");
        assert!(ok.target("t").expect("t").meta.is_none());
    }

    /// `heph.core.endpoint` takes only `protocol`, `port` and `program`. `dial` is
    /// an unknown argument.
    #[test]
    fn endpoint_has_no_dial() {
        let err = run_declaring(
            "target(name = \"t\", driver = \"d\", endpoints = {\"debug\": \
             heph.core.endpoint(protocol = \"delve\", port = 2345, dial = True)})\n",
            no_declarations,
        )
        .err()
        .unwrap_or_else(|| panic!("dial is refused"));
        let chain = format!("{err:#}");
        assert!(chain.contains("dial"), "{chain}");
    }

    /// `endpoints = {}` declares no endpoint, as `params = {}` declares no param.
    /// The `port: int` of the builder refuses a bool, a string or a float, before
    /// any other check.
    #[test]
    fn endpoint_builder_typed() {
        let ok = run_declaring(
            "target(name = \"t\", driver = \"d\", endpoints = {})\n",
            no_declarations,
        )
        .expect("evaluates");
        assert!(ok.target("t").expect("t").meta.is_none());
        for port in ["True", "\"2345\"", "2345.0"] {
            let build = format!(
                "target(name = \"t\", driver = \"d\", endpoints = {{\"debug\": \
                 heph.core.endpoint(protocol = \"delve\", port = {port})}})\n"
            );
            let chain = format!(
                "{:#}",
                run_declaring(&build, no_declarations)
                    .err()
                    .unwrap_or_else(|| panic!("port = {port} evaluates"))
            );
            assert!(chain.contains("port"), "{port}: {chain}");
        }
    }

    /// Each keyword and builder refuses what the shared check refuses, and the error
    /// names the target.
    #[test]
    fn target_metadata_refused() {
        for (args, want) in [
            ("doc = 1".to_string(), "doc must be a string"),
            (r#"params = ["x"]"#.to_string(), "params must be a dict"),
            (r#"params = {"x": "y"}"#.to_string(), "heph.core.param()"),
            (
                r#"params = {"Bad": heph.core.param()}"#.to_string(),
                "params",
            ),
            (
                r#"params = {"x": heph.core.param(default = "-x")}"#.to_string(),
                "param `x` default",
            ),
            (
                format!(
                    "params = {{{}}}",
                    (0..9)
                        .map(|i| format!("\"p{i}\": heph.core.param()"))
                        .collect::<Vec<_>>()
                        .join(", ")
                ),
                "at most 8",
            ),
            (r#"attach = "a.go""#.to_string(), "attach must be a list"),
            ("attach = [1]".to_string(), "an entry must be a glob"),
            (r#"attach = ["../a.go"]"#.to_string(), "attach"),
            (r#"attach = ["a:1"]"#.to_string(), "attach"),
            (
                r#"attach = [heph.core.attach("*.go", line = 3)]"#.to_string(),
                "attach",
            ),
            (
                r#"attach = [heph.core.attach("a.go", line = -1)]"#.to_string(),
                "1-based",
            ),
            (
                r#"attach = [heph.core.attach("a.go", line = 0)]"#.to_string(),
                "attach",
            ),
            (
                r#"attach = [heph.core.attach("a.go", pattern = "(a)(b)")]"#.to_string(),
                "attach",
            ),
            (
                r#"attach = [heph.core.attach("a.go", pattern = "^(x)", bind = {"y": "{symbol}"})]"#
                    .to_string(),
                "bind `y` is not a declared param",
            ),
            (
                r#"attach = [heph.core.attach("a.go", bind = 1)]"#.to_string(),
                "bind",
            ),
            (
                r#"endpoints = {"debug": {"protocol": "delve", "port": 1}}"#.to_string(),
                "must be `heph.core.endpoint(",
            ),
            (
                r#"endpoints = [heph.core.endpoint(protocol = "delve", port = 1)]"#.to_string(),
                "endpoints must be a dict",
            ),
            (
                r#"endpoints = {"debug": heph.core.endpoint(protocol = "delve")}"#.to_string(),
                "port",
            ),
            (
                r#"endpoints = {"debug": heph.core.endpoint(protocol = "DAP!", port = 1)}"#
                    .to_string(),
                "protocol",
            ),
            (
                r#"endpoints = {"Debug": heph.core.endpoint(protocol = "delve", port = 1)}"#
                    .to_string(),
                "`Debug` is not an endpoint name",
            ),
            (
                r#"endpoints = {"debug": heph.core.endpoint(protocol = "delve", port = 0)}"#
                    .to_string(),
                "port 0 is not a port",
            ),
            (
                r#"endpoints = {"debug": heph.core.endpoint(protocol = "delve", port = 1, program = "a b")}"#
                    .to_string(),
                "is not a target address",
            ),
        ] {
            let build = format!("target(name = \"t\", driver = \"d\", {args})\n");
            let err = run_declaring(&build, no_declarations)
                .err()
                .unwrap_or_else(|| panic!("{args} should not evaluate"));
            let chain = format!("{err:#}");
            assert!(chain.contains(want), "{args}: want {want:?} in {chain}");
            assert!(chain.contains("\"t\""), "{args}: names the target: {chain}");
        }
    }

    /// `${param:…}` in `labels` is refused with its own message, not with the one of
    /// the label grammar. In `transitive`, it is refused only when the target
    /// declares params.
    #[test]
    fn param_ref_outside_config_at_evaluation() {
        let err = |build: &str| format!("{:#}", run_declaring(build, no_declarations).unwrap_err());
        let e = err("target(name = \"t\", driver = \"d\", labels = [\"${param:x}\"])\n");
        assert!(e.contains("references a param"), "{e}");
        let e = err(
            "target(name = \"t\", driver = \"d\", params = {\"x\": heph.core.param()}, transitive = {\"env\": {\"A\": \"${param:x}\"}})\n",
        );
        assert!(
            e.contains("transitive") && e.contains("references a param"),
            "{e}"
        );
        // Without params, nothing looks for references, so bash's
        // `${param:offset}` stays as it is.
        run_declaring(
            "target(name = \"t\", driver = \"d\", transitive = {\"env\": {\"A\": \"${param:1}\"}})\n",
            no_declarations,
        )
        .expect("a target without params keeps its text");
    }

    /// A declaration of a plugin function goes through the same check as a
    /// `target()` call. It may not pass the metadata keywords as driver config.
    #[test]
    fn declared_target_metadata_is_checked() {
        let ok = run_declaring("heph.codegen.rule(name = \"x\")\n", || {
            declared(
                vec![DeclaredTarget {
                    doc: Some("Generate\n\nThe code.".to_string()),
                    params: vec![("v".to_string(), Some("1".to_string()))],
                    attach: vec![hplugin::provider::AttachDecl::file("gen.yaml")],
                    ..exec_target("x")
                }],
                vec![],
            )
        })
        .expect("evaluates");
        let meta = ok
            .target("x")
            .and_then(|t| t.meta.as_deref())
            .expect("meta");
        assert_eq!(meta.doc.as_ref().expect("doc").title().as_ref(), "Generate");
        assert!(!meta.is_family());

        for (f, want) in [
            (
                (|| {
                    declared(
                        vec![DeclaredTarget {
                            endpoints: vec![hplugin::provider::EndpointDecl {
                                name: "debug".to_string(),
                                protocol: "delve".to_string(),
                                port: 70000,
                                program: None,
                            }],
                            ..exec_target("x")
                        }],
                        vec![],
                    )
                }) as fn() -> FnOutcome,
                "port 70000 is not a port",
            ),
            (
                || {
                    declared(
                        vec![DeclaredTarget {
                            labels: vec!["${param:v}".to_string()],
                            ..exec_target("x")
                        }],
                        vec![],
                    )
                },
                "references a param",
            ),
            (
                || {
                    declared(
                        vec![DeclaredTarget {
                            config: [("doc".to_string(), htvalue::Value::String("d".into()))]
                                .into(),
                            ..exec_target("x")
                        }],
                        vec![],
                    )
                },
                "`doc` is a field of the declaration",
            ),
        ] {
            let e = format!(
                "{:#}",
                run_declaring("heph.codegen.rule(name = \"x\")\n", f).unwrap_err()
            );
            assert!(e.contains(want), "want {want:?}: {e}");
            assert!(e.contains("\"x\""), "names the target: {e}");
        }
    }
}
