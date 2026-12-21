use crate::pluginbuildfile::checks::targets::CheckKind;
use crate::pluginbuildfile::matrix;
use crate::pluginbuildfile::meta;
use crate::pluginbuildfile::provider::{PackageList, Provider};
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
use starlark::values::{Heap, UnpackValue, Value, ValueOfUnchecked};
use std::collections::{HashMap, HashSet};
use std::path::{Path, PathBuf};
use std::sync::{Arc, Mutex, OnceLock};

/// Build the Starlark globals: the static `starlark_module` builtins, the static
/// `heph.core` host/platform namespace, plus a dynamic `heph.<provider>.<fn>`
/// namespace for every function the providers expose. Built once per
/// buildfile-provider lifetime (the registry is fixed after the engine injects it).
/// One `heph.core.<fn>` builtin, for LSP member completion/hover: bare name, a
/// one-line signature for the completion detail, and the full rendered doc.
pub(crate) struct CoreMember {
    pub name: String,
    pub detail: String,
    pub doc: String,
}

/// Enumerate the `heph.core` namespace's functions from the globals doc. These
/// are static `#[starlark_module]` builtins (not provider-registry functions),
/// so the proxy can't get them from the registry — it reads this list instead.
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
/// Both builtins take a raw `args: &Arguments`, so the stock server can only
/// render the meaningless `def name(*args, **kwargs)` prototype. We render a
/// meaningful one instead: `target`'s recognized base arguments (from
/// [`target_base_fields`], so the two never drift) and `provider_state`'s
/// `provider`, keeping each builtin's real docstring.
///
/// The point of rendering per call rather than once at startup is the rest: when
/// the call names a `driver` (or a `provider`) whose schema resolves, that
/// schema's fields *replace* the `**config` / `**state` catch-all, each with its
/// type, its required-ness and its doc. The hover then describes the keys this
/// particular target accepts and nothing else — the generic prototype could only
/// say "and some more keyword arguments". Only the docstrings are held here;
/// rendering is a handful of allocations and runs once per hover.
pub(crate) struct BuiltinHovers {
    target_doc: Option<starlark::docs::DocString>,
    provider_state_doc: Option<starlark::docs::DocString>,
}

/// One schema field as the hover renderer needs it — the shape a driver's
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
        // The builtin's real docstring, pulled from the globals doc so it never
        // drifts from the `#[starlark_module]` definition.
        let docstring = |name: &str| match globals_doc.members.get(name) {
            Some(DocItem::Member(DocMember::Function(f))) => f.docs.clone(),
            _ => None,
        };
        BuiltinHovers {
            target_doc: docstring("target"),
            provider_state_doc: docstring("provider_state"),
        }
    }

    /// `target(name, driver, …, **config) -> str`, or — with `driver` resolved to
    /// its schema — that driver's config fields in place of the catch-all.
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

    /// `provider_state(provider, **state) -> None`, narrowed the same way once
    /// the named provider's state schema resolves.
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
/// `schema` is the resolved driver/provider — `(name, its fields, what it is,
/// what the fields are called)`. Present, its fields take the place of the
/// `**{catch_all}` parameter and a closing line attributes them, so a reader who
/// wonders where `cmd` came from can see it. Absent, the catch-all stands: the
/// remaining keys exist but nothing here knows them.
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

    // `required` controls whether a `= None` default — the optional convention —
    // is shown; the field's own doc becomes the parameter's, which is what puts
    // it in the rendered `#### Parameters` list.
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
        // Keyword-only, which is what these builtins actually are — they reject
        // positional arguments outright. It also keeps the prototype well-formed
        // once a schema is spliced in: a driver's required `cmd` lands after the
        // optional base args, which reads as invalid syntax without the `*`.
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

    // Say which half is which. The list above blends two sources — the
    // builtin's own spec-level fields, then the selected schema's — and a
    // reader who can't tell them apart can't tell what changes if they swap the
    // driver.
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

pub(crate) fn build_globals(
    registry: &FunctionRegistry,
    kwargs: &crate::pluginbuildfile::types::DriverKwargs,
) -> Globals {
    heph_globals(kwargs, |hb| {
        // One `heph.<plugin>` namespace per plugin with functions; each
        // function becomes a native callable bridging into its async `PluginFn`.
        for (provider, fns) in registry.plugins() {
            hb.namespace(provider, |nb| {
                for (name, rf) in fns {
                    // Each plugin function carries per-fn state (its async
                    // `PluginFn` + declared signature), so it's registered as a
                    // custom callable value rather than `set_function` (whose
                    // 0.14 `NativeFuncFn` is a stateless `fn` pointer). The
                    // engine-side validator in `invoke` is the canonical guard
                    // for arity/types/return; the LSP proxy renders hover and
                    // completion for these from the registry.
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
    })
}

/// The globals every BUILD file sees: the static `starlark_module` builtins
/// (`target`, …), `heph.core` and `heph.types` (with `kwargs`, each driver's
/// `heph.types.<driver>.Kwargs`), plus whatever `plugins` adds to the `heph`
/// namespace. Evaluation adds callable plugin functions ([`build_globals`]);
/// the lint check adds opaque stand-ins by name, so both see the same static
/// surface.
pub(crate) fn heph_globals(
    kwargs: &crate::pluginbuildfile::types::DriverKwargs,
    plugins: impl Fn(&mut GlobalsBuilder),
) -> Globals {
    // `Typing` is starlark's `typing` namespace (`typing.Any`, `typing.Never`,
    // `typing.Iterable`, `typing.Callable[[str], str]`) plus `isinstance` and
    // `eval_type`: without it a `def` parameter that takes a function, or one
    // that takes anything, has no type to annotate it with.
    GlobalsBuilder::extended_by(&[starlark::environment::LibraryExtension::Typing])
        .with(starlark_module)
        .with_namespace("heph", |hb| {
            // Static `heph.core` host/platform builtins.
            hb.namespace("core", heph_core_module);
            // `heph.types`: aliases for `target()`'s fields, and the
            // per-driver kwargs types.
            hb.namespace(crate::pluginbuildfile::types::NAMESPACE, |tb| {
                crate::pluginbuildfile::types::register(tb, kwargs)
            });
            plugins(hb);
        })
        .build()
}

/// Whether a top-level name of a loaded module is exported: everything but a
/// `_`-prefixed name. The one rule shared by evaluation's directory-load merge
/// ([`merge_pkg_results`]) and the lint check's merge of the same files'
/// interfaces, so the two cannot disagree on what a `load("//dir")` sees.
pub(crate) fn is_exported(name: &str) -> bool {
    !name.starts_with('_')
}

/// Map a [`ParamType`] to the Starlark `Ty` used for native param/return typing
/// (and, for the LSP, to render hover signatures with Starlark type names).
pub(crate) fn param_type_to_ty(t: &ParamType) -> starlark::typing::Ty {
    use starlark::typing::Ty;
    match t {
        // Starlark types have no string literals; the set is checked by
        // `FnSignature::validate_args` at the call.
        ParamType::String | ParamType::Literal(_) => Ty::string(),
        ParamType::Bool => Ty::bool(),
        // htvalue distinguishes Int/Uint but Starlark has a single int type.
        ParamType::Int | ParamType::Uint => Ty::int(),
        ParamType::Float => Ty::float(),
        ParamType::Null => Ty::none(),
        ParamType::List(inner) => Ty::list(param_type_to_ty(inner)),
        ParamType::Map(value) => Ty::dict(Ty::string(), param_type_to_ty(value)),
        ParamType::Union(types) => Ty::unions(types.iter().map(param_type_to_ty).collect()),
        // Starlark has no record type; model a struct as a string-keyed dict
        // whose value type is the union of the field types.
        ParamType::Struct(fields) => Ty::dict(
            Ty::string(),
            Ty::unions(fields.iter().map(|f| param_type_to_ty(&f.ty)).collect()),
        ),
    }
}

/// A `heph.<provider>.<fn>` callable: a custom Starlark value holding the
/// provider's async [`PluginFn`] and declared signature. Registered via
/// `GlobalsBuilder::set` — 0.14's `set_function` takes a stateless `fn` pointer
/// that can't carry this per-function state. The Starlark eval is synchronous,
/// so the async handler is driven with `futures::executor::block_on` —
/// runtime-agnostic, works under `#[test]`, inline eval, and `block_in_place`.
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
        let extra = eval
            .extra
            .expect("evaluator extra must be set before calling a plugin function")
            .downcast_ref::<Extra>()
            .expect("evaluator extra must be of type Extra");

        // No public accessor returns an arbitrary positional slice; read up to a
        // fixed cap and let the signature validator enforce the real arity. Eight
        // is far beyond any plugin function (the widest takes one positional);
        // more than that trips Starlark's own too-many-args error first.
        //
        // The `_kwargs` variant, deliberately: the plain `parse_positional`
        // begins with `no_named_args()`, which rejects **every** keyword argument
        // before the declared signature is ever consulted. That made a
        // `FnSignature`'s `named` params unreachable — `heph.go.gocache_addr(goos
        // = …)` and every `heph.auth.*` constructor — with a Starlark-level
        // "extra named parameter" rather than anything naming the function's own
        // parameter list. Named args are read from `names_map` below and checked
        // by `validate_args`, which is where an unknown keyword genuinely belongs.
        let (_, optional, _kwargs) =
            starlark::__derive_refs::parse_args::parse_positional_kwargs_alloc::<0, 8>(
                args,
                eval.heap(),
            )?;
        let positional: Vec<htvalue::Value> = optional
            .iter()
            .flatten()
            .map(starlark_to_rust)
            .collect::<anyhow::Result<_>>()
            .map_err(starlark::Error::new_other)?;
        let named: HashMap<String, htvalue::Value> = args
            .names_map()?
            .iter()
            .map(|(k, v)| Ok((k.as_str().to_string(), starlark_to_rust(v)?)))
            .collect::<anyhow::Result<_>>()
            .map_err(starlark::Error::new_other)?;

        // Enforce the declared signature: hard-fail on bad arity, missing
        // required, unknown named, or wrong type; substitute optional defaults.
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

        // A plugin function may declare targets / provider-state (a "build-file
        // plugin" wrapping a driver). Everything is checked before anything is
        // merged, so a call either lands whole or not at all. Declarations go
        // through the same checks and sinks as the `target()` / `provider_state()`
        // builtins, so a declared target is indistinguishable from a hand-written
        // one. Call-site provenance is captured once (when enabled) and stamped on
        // every declared target, so tooling traces them back to the
        // `heph.<plugin>.<fn>(…)` call.

        // This is where declarations stop being the function's and become the
        // package's, so the host takes them apart here.
        let (value, mut declared, mut states) = outcome.into_parts();

        // Native `return_type` is documentation-only for native fns, so validate
        // the actual return value here.
        self.signature
            .validate_return(&self.display, &value)
            .map_err(starlark::Error::new_other)?;

        // Declaration order is the function's (often a `HashMap` walk), but
        // package order reaches downstream def hashes: fix it here.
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
        // Two states for one provider are read last-wins, so which one applies
        // would be decided by the function's iteration order — the package would
        // be configured differently between runs of the same tree, each
        // configuration hashing as if intended. A BUILD file calling
        // `provider_state()` twice is fixed by source order; a declaration has
        // no such order, so refuse it.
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
                // The check `retry_from` runs on a `target()` call's.
                if let Some(retry) = &dt.retry {
                    retry
                        .check()
                        .with_context(|| format!("target {:?}", dt.name))?;
                }
                // The same check as `target()`'s keywords (I11).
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
                    retry: dt.retry,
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
            // As `target()`: a shadowed check's call site, for `heph validate`.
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

/// Convert a [`htvalue::Value`] back into a Starlark value — the inverse of
/// [`starlark_to_rust`].
fn rust_to_starlark<'v>(heap: starlark::values::Heap<'v>, v: &htvalue::Value) -> Value<'v> {
    match v {
        htvalue::Value::Null() => Value::new_none(),
        htvalue::Value::String(s) => heap.alloc(s.as_str()),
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
const TARGET_DECL_KEYS: &[&str] = &[
    "name",
    "driver",
    "labels",
    "transitive",
    "approval",
    "retry",
];

/// Whether `key` is a `target()` argument, not a driver option: one of
/// [`TARGET_DECL_KEYS`], or the target's metadata (`doc`, `params`, `attach`,
/// `debug`: [`META_KEYS`], carried beside the spec so no driver ever receives
/// them, I1; the engine refuses a driver that declares one).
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
/// BUILD file wrote `target()` or a plugin function declared it — a declared
/// target must not be able to carry what a hand-written one cannot.
fn validate_target_decl(name: &str, labels: &[String]) -> anyhow::Result<()> {
    // Here, where the BUILD file is still in the error; the engine checks
    // every provider's spec again (a cdylib provider does not come here).
    hmodel::htaddr::check_name(name)?;
    // Reject a label outside the grammar here, where the BUILD file and
    // target name are still in the error, rather than letting it become a
    // tag no `label(...)` query can ever name.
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
    /// `retry = …`, checked: the target's own retry policy, `None` when it
    /// declares none. Engine-owned, never hashed nor handed to a driver (I1).
    pub retry: Option<hplugin::provider::RetrySpec>,
    pub config: HashMap<String, htvalue::Value>,
    /// `doc`/`params`/`attach`/`debug`, checked. Returned beside the spec
    /// (`GetResponse.meta`) and never folded into it, so none of it reaches a
    /// hash (I1). `None` when the target declares none of them.
    pub meta: Option<Arc<TargetMeta>>,
    /// Source call sites that produced this target (innermost `target()` call
    /// first). See [`hplugin::provider::ProvenanceFrame`].
    pub provenance: Vec<ProvenanceFrame>,
    /// Where it was declared, for the error two diverging declarations of one
    /// name raise. Never reaches the `TargetSpec` (I1).
    pub site: DeclSite,
}

/// The call that declared a target: the `target()` (or plugin function) call
/// and the matrix cell it ran in, if any. Captured on every declaration (one
/// span clone, unlike [`capture_provenance`]'s stack walk), rendered only when a
/// duplicate needs naming.
#[derive(Debug, Clone, Default)]
pub(crate) struct DeclSite {
    pub span: Option<starlark::codemap::FileSpan>,
    pub cell: Option<Arc<str>>,
    /// The same call as the spec reports it ([`TargetSpec::source`]): the
    /// workspace-relative file and the call's span, and what evaluation knew
    /// of them ([`Evaluated`]): the file's digest and whether the call is a
    /// `target()` call (`args`). `None` for a call outside the workspace (a
    /// builtin module's) or with no span. The innermost frame, so a macro's
    /// `target()` call points into the `.bzl`.
    ///
    /// [`TargetSpec::source`]: hplugin::provider::TargetSpec::source
    /// [`Evaluated`]: hplugin::provider::Evaluated
    pub source: Option<SpecSource>,
}

impl DeclSite {
    /// The declaring call: the innermost frame's, whose arguments are
    /// `args` (the `target()` builtin's own call, or a plugin function's).
    fn capture(eval: &Evaluator, extra: &Extra, args: CallArgs) -> Self {
        let span = eval.call_stack_top_location();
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
    fn render(&self, root: &Path) -> String {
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
/// 1-based line:col, columns in chars as starlark counts them; and what this
/// evaluation knows of it ([`Evaluated`]): the digest of the very text it
/// evaluated (the span's own source, digested once per file) and `args`.
/// `None` when the file is outside the workspace or not UTF-8.
fn spec_source(
    extra: &Extra,
    span: &starlark::codemap::FileSpan,
    args: CallArgs,
) -> Option<SpecSource> {
    let (file, content) = {
        let mut files = extra.source_file.borrow_mut();
        match files.get(span.filename()) {
            Some((rel, content)) => (Arc::clone(rel), *content),
            None => {
                // The span's file is a `str`, so the relative path is UTF-8
                // whenever the prefix strips.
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
/// (`driver`, `config.url`, `labels`, `transitive.deps`, `approval`, `retry`,
/// `doc`, `params`, `attach`, `debug`); empty
/// when they are identical. Compares the normalized fields that become the
/// `TargetSpec`, never their `Debug` or serde output (whose map order would make
/// one file pass one run and fail the next); provenance and site are not part
/// of a declaration. Floats compare by bits, so `-0.0` and `0.0` diverge, and an
/// omitted driver diverges from the explicit default.
///
/// The payload, the sandbox and the approval are destructured without `..`,
/// so a field added to any of them fails to compile here until it is decided
/// whether it is part of a declaration. Tools, deps and env compare with their
/// derived `PartialEq`, which covers a new field on its own; config values with
/// [`htvalue::Value::same`].
fn diverging_fields(a: &OnTargetPayload, b: &OnTargetPayload) -> Vec<String> {
    let OnTargetPayload {
        name: _,
        driver: driver_a,
        labels: labels_a,
        transitive: transitive_a,
        approval: approval_a,
        retry: retry_a,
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
        retry: retry_b,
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
    if !same_retry(retry_a.as_ref(), retry_b.as_ref()) {
        out.push("retry".to_string());
    }
    // The metadata is part of a declaration even though it never reaches the
    // spec: two declarations with different docs would make which one a
    // client shows depend on which was kept.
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

/// Whether two declarations' `retry` are the same policy. Destructured
/// without `..`, so a field added to the policy is decided here; the
/// multiplier compares by bits, as config floats do.
fn same_retry(
    a: Option<&hplugin::provider::RetrySpec>,
    b: Option<&hplugin::provider::RetrySpec>,
) -> bool {
    use hplugin::provider::{RetryBackoff, RetrySpec};
    let parts = |s: &RetrySpec| {
        let RetrySpec {
            enabled,
            max_retries,
            backoff:
                RetryBackoff {
                    initial_ms,
                    max_ms,
                    multiplier,
                },
        } = *s;
        (
            enabled,
            max_retries,
            initial_ms,
            max_ms,
            multiplier.map(f64::to_bits),
        )
    };
    a.map(parts) == b.map(parts)
}

/// Parse a BUILD-file `approval` value into an [`Approval`]. Two spellings:
/// - `approval = True` / `False` — bare required flag, no notice.
/// - `approval = {"required": True, "notice": ["group", ...]}` — explicit form.
///   `required` defaults to `False`; `notice` to `[]`. Unknown keys are an error
///   (typos must fail loudly, not silently disable the gate).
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

/// The keys a `retry` map takes, and its `backoff` map's.
const RETRY_KEYS: &[&str] = &["enabled", "max_retries", "backoff"];
const RETRY_BACKOFF_KEYS: &[&str] = &["initial", "max", "multiplier"];

/// The refusal of a `retry` value of the wrong type.
const RETRY_SHAPES: &str =
    "retry must be True, False, an int, or a map {enabled, max_retries, backoff}";

/// What kind of value `v` is, for an error that refuses it.
fn value_kind(v: &htvalue::Value) -> &'static str {
    match v {
        htvalue::Value::Null() => "None",
        htvalue::Value::String(_) => "a string",
        htvalue::Value::Bool(_) => "a bool",
        htvalue::Value::Int(_) | htvalue::Value::Uint(_) => "an int",
        htvalue::Value::Float(_) => "a float",
        htvalue::Value::List(_) => "a list",
        htvalue::Value::Map(_) => "a map",
    }
}

/// Parse a BUILD-file `retry` value into the target's own [`RetrySpec`]
/// (D6), `None` when it declares none (`retry = None` is the field left out):
/// - `retry = True` / `False`: on with every field inherited, or off even
///   over a driver's default;
/// - `retry = n`: `{"max_retries": n}`;
/// - `retry = {"enabled": …, "max_retries": …, "backoff": {"initial": …,
///   "max": …, "multiplier": …}}`: each key optional (a map that leaves out
///   `enabled` is on). Durations take
///   `timeout`'s grammar (`"30s"`, `"1h30m"`, a bare number of seconds) and
///   are kept as whole milliseconds.
///
/// Unknown keys are refused by name (a typo must not silently keep the
/// default), and the result goes through [`RetrySpec::check`], the check every
/// declarer's policy passes.
///
/// [`RetrySpec`]: hplugin::provider::RetrySpec
/// [`RetrySpec::check`]: hplugin::provider::RetrySpec::check
fn retry_from(v: htvalue::Value) -> anyhow::Result<Option<hplugin::provider::RetrySpec>> {
    use hplugin::provider::{RetryBackoff, RetrySpec};
    let spec = match v {
        htvalue::Value::Null() => return Ok(None),
        htvalue::Value::Bool(true) => RetrySpec::on(),
        htvalue::Value::Bool(false) => RetrySpec::off(),
        n @ (htvalue::Value::Int(_) | htvalue::Value::Uint(_)) => {
            RetrySpec::retries(retry_count(&n)?)
        }
        htvalue::Value::Map(mut m) => {
            let enabled = match m.remove("enabled") {
                None => None,
                Some(htvalue::Value::Bool(b)) => Some(b),
                Some(other) => anyhow::bail!(
                    "retry: `enabled` must be True or False, got {}",
                    value_kind(&other)
                ),
            };
            let max_retries = m
                .remove("max_retries")
                .map(|n| retry_count(&n))
                .transpose()?;
            let backoff = m
                .remove("backoff")
                .map(retry_backoff_from)
                .transpose()?
                .unwrap_or_default();
            if !m.is_empty() {
                if m.contains_key("on_log") {
                    anyhow::bail!(
                        "retry: `on_log` is not a key of `retry`; write `retry_on_log = [...]` \
                         on this exec/bash target"
                    );
                }
                let mut keys: Vec<String> = m.into_keys().collect();
                keys.sort_unstable();
                return Err(anyhow::Error::new(hplugin::htspec::UnknownOptions {
                    keys,
                    known: RETRY_KEYS,
                })
                .context("retry"));
            }
            RetrySpec {
                enabled,
                max_retries,
                backoff,
            }
        }
        other => anyhow::bail!("{RETRY_SHAPES}, got {}", value_kind(&other)),
    };
    spec.check()?;
    return Ok(Some(spec));

    /// `max_retries`, or `retry = n`: a whole number, not negative.
    fn retry_count(v: &htvalue::Value) -> anyhow::Result<u32> {
        let too_many = |n: &dyn std::fmt::Display| {
            anyhow::anyhow!(
                "retry: `max_retries` must be at most {}, got {n}",
                RetrySpec::MAX_RETRIES
            )
        };
        match *v {
            htvalue::Value::Int(n) if n < 0 => {
                anyhow::bail!("retry: `max_retries` must not be negative, got {n}")
            }
            htvalue::Value::Int(n) => u32::try_from(n).map_err(|_overflow| too_many(&n)),
            htvalue::Value::Uint(n) => u32::try_from(n).map_err(|_overflow| too_many(&n)),
            ref other => anyhow::bail!(
                "retry: `max_retries` must be an int, got {}",
                value_kind(other)
            ),
        }
    }

    fn retry_backoff_from(v: htvalue::Value) -> anyhow::Result<RetryBackoff> {
        let mut m = match v {
            htvalue::Value::Map(m) => m,
            other => anyhow::bail!(
                "retry: `backoff` must be a map {{initial, max, multiplier}}, got {}",
                value_kind(&other)
            ),
        };
        let initial_ms = m
            .remove("initial")
            .map(|v| retry_duration_ms("initial", &v))
            .transpose()?;
        let max_ms = m
            .remove("max")
            .map(|v| retry_duration_ms("max", &v))
            .transpose()?;
        let multiplier = match m.remove("multiplier") {
            None => None,
            Some(htvalue::Value::Float(f)) => Some(f),
            // An int is a float exactly enough for a multiplier, and `check`
            // bounds it below by 1.
            Some(htvalue::Value::Int(n)) => Some(n as f64),
            Some(htvalue::Value::Uint(n)) => Some(n as f64),
            Some(other) => anyhow::bail!(
                "retry: `backoff.multiplier` must be a number, got {}",
                value_kind(&other)
            ),
        };
        if !m.is_empty() {
            let mut keys: Vec<String> = m.into_keys().collect();
            keys.sort_unstable();
            return Err(anyhow::Error::new(hplugin::htspec::UnknownOptions {
                keys,
                known: RETRY_BACKOFF_KEYS,
            })
            .context("retry backoff"));
        }
        Ok(RetryBackoff {
            initial_ms,
            max_ms,
            multiplier,
        })
    }

    /// A `backoff` duration, read as `timeout` is ([`parse_duration`], or a
    /// bare number of seconds), in whole milliseconds.
    ///
    /// [`parse_duration`]: hcore::units::parse_duration
    fn retry_duration_ms(key: &str, v: &htvalue::Value) -> anyhow::Result<u64> {
        let d = match *v {
            htvalue::Value::String(ref s) => hcore::units::parse_duration(s)
                .with_context(|| format!("retry: `backoff.{key}` {s:?}"))?,
            htvalue::Value::Int(n) => {
                std::time::Duration::from_secs(u64::try_from(n).map_err(|_negative| {
                    anyhow::anyhow!("retry: `backoff.{key}` must not be negative, got {n}")
                })?)
            }
            htvalue::Value::Uint(n) => std::time::Duration::from_secs(n),
            ref other => anyhow::bail!(
                "retry: `backoff.{key}` must be a duration such as \"1s\" or a number of \
                 seconds, got {}",
                value_kind(other)
            ),
        };
        duration_whole_ms(d).with_context(|| format!("retry: `backoff.{key}`"))
    }
}

/// `d` in whole milliseconds, any sub-millisecond remainder dropped. A
/// non-zero duration under 1ms is refused rather than read as zero, which
/// would mean "no wait".
fn duration_whole_ms(d: std::time::Duration) -> anyhow::Result<u64> {
    if !d.is_zero() && d < std::time::Duration::from_millis(1) {
        anyhow::bail!("{d:?} is under 1ms; write 0 or at least 1ms");
    }
    u64::try_from(d.as_millis()).map_err(|_overflow| anyhow::anyhow!("{d:?} is too long"))
}

/// A parsed `{group: [dep]}` attribute, ordered by group name.
///
/// `parse_map_string_strings` returns a `HashMap`, whose iteration order is
/// randomized per instance — so anything derived from that order differs between
/// two parses of the same BUILD file, in the same process or across processes.
/// Everything built below reaches a dependent's def hash (dep/tool ids become
/// `Input::origin_id`), so it has to be derived from the content, never from the
/// map's order.
fn sorted_groups(m: &HashMap<String, Vec<String>>) -> Vec<(&String, &Vec<String>)> {
    let mut groups: Vec<(&String, &Vec<String>)> = m.iter().collect();
    groups.sort_by(|a, b| a.0.cmp(b.0));
    groups
}

/// The keys [`sandbox_from`] accepts. Anything else is refused before any is
/// parsed, so the parser cannot take a key this list (and so [`transitive_ty`],
/// which a test holds to it) does not name.
const SANDBOX_KEYS: &[&str] = &["deps", "env", "tools", "pass_env", "runtime_pass_env"];

/// Parse a BUILD-file `sandbox`/`transitive` value (Starlark → `htvalue`) into a
/// [`Sandbox`]. Free function rather than an inherent `impl` because `Sandbox`
/// now lives in the `heph-plugin` contract crate (orphan rule).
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
    /// Private so nothing can change it after `name_index` was built from it:
    /// read through [`Self::targets`] or [`Self::target`].
    targets: Vec<OnTargetPayload>,
    pub states: Vec<OnStatePayload>,
    /// Frozen Starlark module for this BUILD file. Exposes top-level symbols so that
    /// other BUILD files can import them via `load("//pkg", "sym")`. Empty when the
    /// package has no BUILD file matching the configured patterns.
    pub module: FrozenModule,
    /// Whether a BUILD file was evaluated: false only for a package whose
    /// directory is missing, escapes the workspace or holds no matching file.
    /// What decides that the package gets the check targets.
    pub has_build_file: bool,
    /// Indices into `targets`, sorted by name and, for equal names, by
    /// index. Built on the first [`Self::target`] call, so a result that is
    /// only listed (or is one file's part of a package) never pays for it.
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

    /// The first target in `targets` named `name`: the one a linear scan
    /// would find, in `O(log T)` once the index is built.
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

/// Merge the results of a package's BUILD files (in file order) into the
/// package's. Two declarations of one name with diverging configs fail, naming
/// both sites and the fields that differ (I9, D19); identical ones collapse to
/// the first, which keeps its position, so target order stays stable.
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
        // Re-export every public symbol of each frozen part so `load("//pkg", sym)`
        // sees the whole package's symbols. `import_public_symbols` can't be used —
        // it imports them *private* (not re-exported). The safe `owned_value` ties
        // the value to a borrow of `module`, which would block the later freeze, so
        // we reference the part's heap into this module's heap and take the owned
        // `FrozenValue` directly.
        for part in parts {
            module
                .frozen_heap()
                .add_reference(part.module.frozen_heap());
            for name in part.module.names() {
                let name_str = name.as_str();
                // Skip underscore-prefixed (private) symbols — never re-exportable.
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

#[derive(ProvidesStaticType)]
pub(crate) struct Extra<'a> {
    pub pkg: &'a str,
    pub root: &'a Path,
    /// The cell being run while a `heph.core.matrix()` cell function runs
    /// (`go="1.23", race=True`), else `None`: stamped on what the cell declares,
    /// for the duplicate-declaration error, and how a nested matrix is refused.
    pub cell: std::cell::RefCell<Option<Arc<str>>>,
    pub on_state: Box<dyn Fn(OnStatePayload) -> anyhow::Result<()>>,
    pub on_target: Box<dyn Fn(OnTargetPayload) -> anyhow::Result<()>>,
    /// Every package in the workspace (dir with a matching BUILD file, plus its
    /// ancestors), pruning `fs.skip`ped subtrees, **sorted**. Backs
    /// `heph.core.packages()`; served from a shared [`PackageList`], so the tree
    /// is walked once rather than once per call and the order — which reaches the
    /// def hash — is the same for every caller. See [`PackageList`] for why that
    /// matters.
    pub list_packages: Box<dyn Fn() -> anyhow::Result<Arc<Vec<String>>>>,
    /// Capture each target's source call-stack provenance. Off on the normal
    /// build path (walking `eval.call_stack()` per `target()` call is needless
    /// overhead there); on only for the LSP, which needs it to map a source
    /// position back to the targets a symbol produced.
    pub capture_provenance: bool,
    /// Each file a declaration was made in, as its span names it, its
    /// workspace-relative path and the digest of the text evaluated: what
    /// [`DeclSite::source`] points at, shared by that file's targets rather
    /// than built (and the file digested) once per target, however BUILD and
    /// macro declarations interleave. One evaluation sees few files.
    /// An `FxHashMap`: every declaration hashes its file's absolute path.
    pub source_file: std::cell::RefCell<rustc_hash::FxHashMap<String, SourceFile>>,
    /// The registered drivers' `Kwargs` and deferrable fields: `target()`
    /// refuses a `${param:…}` in a driver option that takes no deferred
    /// value, at the call (I4).
    pub kwargs: &'a crate::pluginbuildfile::types::DriverKwargs,
}

/// A file declarations were made in ([`Extra::source_file`]): its
/// workspace-relative path and the digest of the text evaluated.
type SourceFile = (Arc<str>, [u8; 16]);

/// Unsupported starlark value types (not str/bool/int/float/list/dict) are a
/// BUILD-file authoring error (e.g. passing a namespace or a native function
/// value where a plain value is expected) — never a programming error, so
/// this must return an error rather than panic: it runs inside the LSP, which
/// must survive a malformed BUILD file rather than crash the whole server.
pub(crate) fn starlark_to_rust(v: &Value) -> anyhow::Result<htvalue::Value> {
    if v.is_none() {
        return Ok(htvalue::Value::Null());
    }

    if let Some(s) = v.unpack_str() {
        return Ok(htvalue::Value::String(s.to_string()));
    }

    if let Some(b) = v.unpack_bool() {
        return Ok(htvalue::Value::Bool(b));
    }

    if let Some(i) = v.unpack_i32() {
        return Ok(htvalue::Value::Int(i as i64));
    }

    if let Ok(Some(UnpackFloat(f))) = UnpackFloat::unpack_value(*v) {
        return Ok(htvalue::Value::Float(f));
    }

    if let Some(l) = ListRef::from_value(*v) {
        return Ok(htvalue::Value::List(
            l.content()
                .iter()
                .map(starlark_to_rust)
                .collect::<anyhow::Result<_>>()?,
        ));
    }

    if let Some(d) = DictRef::from_value(*v) {
        // A non-string key is refused rather than dropped: dropping it turned
        // `{1: 4}` into `{}`, which every consumer then read as "nothing said".
        let map = d
            .iter()
            .map(|(k, val)| {
                let Some(k) = k.unpack_str() else {
                    anyhow::bail!(
                        "dict key {} is a {}; config dict keys must be strings",
                        k,
                        k.get_type()
                    );
                };
                Ok((k.to_string(), starlark_to_rust(&val)?))
            })
            .collect::<anyhow::Result<_>>()?;
        return Ok(htvalue::Value::Map(map));
    }

    Err(anyhow::anyhow!(
        "unsupported starlark value type: {} (expected None/str/bool/int/float/list/dict)",
        v.get_type()
    ))
}

/// Returns `path` prefixed with the current package and lexically normalized
/// (e.g. `"./src/main.rs"` from pkg `"foo/bar"` becomes `"foo/bar/src/main.rs"`).
/// If `abs` is true, returns `path` unchanged; at the workspace root the package
/// prefix is empty but the path is still normalized. Errors when a `..` segment
/// would escape the workspace root.
fn resolve_fs_path(eval: &Evaluator, path: &str, abs: bool) -> anyhow::Result<String> {
    resolve_fs_path_with(eval, path, abs, |pkg| std::borrow::Cow::Borrowed(pkg))
}

/// [`resolve_fs_path`] for a glob `pattern`: only the user's part is pattern
/// text, so the package goes in through [`hbuiltins::pluginfs::escape_fs_literal`].
/// Unescaped, `glob("*.ts")` in package `app/[slug]` read `[slug]` as a
/// character class and staged nothing. An ordinary package escapes to itself.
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
    let extra = eval
        .extra
        .expect("evaluator extra must be set")
        .downcast_ref::<Extra>()
        .expect("evaluator extra must be of type Extra");
    // `..` pops whole components and escaping never adds a `/`, so an escaped
    // package joins exactly as the literal one would.
    hmodel::htpkg::join_rel_checked(&pkg_prefix(extra.pkg), path)
        .with_context(|| format!("resolving fs path {path:?} in package {}", extra.pkg))
}

/// Snapshot the Starlark call stack at the moment `target()` runs into a chain of
/// [`ProvenanceFrame`]s — the innermost frame is the `target()` call site, outer
/// frames are the macro/loop call sites that led there. Frames without a source
/// location (native-only calls) are dropped. Lines/columns are converted from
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

/// `string | list[string]`: what `parse_strings` takes, which is what the
/// spec decoding of a `Vec<String>` takes.
fn strs() -> ParamType {
    <Vec<String> as hplugin::htspec::FromSpecValue>::spec_param_type()
}

/// The `transitive` value, key for key what [`sandbox_from`] accepts:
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

/// The `retry` value, shape for shape what [`retry_from`] accepts: a bool, an
/// int, or a map of [`RETRY_KEYS`] whose `backoff` is a map of
/// [`RETRY_BACKOFF_KEYS`]; a duration is a string or a number of seconds.
fn retry_ty() -> ParamType {
    let duration = || ParamType::union(vec![ParamType::String, ParamType::Int]);
    ParamType::union(vec![
        ParamType::Bool,
        ParamType::Int,
        ParamType::strukt(vec![
            ("enabled", ParamType::Bool),
            ("max_retries", ParamType::Int),
            (
                "backoff",
                ParamType::strukt(vec![
                    ("initial", duration()),
                    ("max", duration()),
                    (
                        "multiplier",
                        ParamType::union(vec![ParamType::Int, ParamType::Float]),
                    ),
                ]),
            ),
        ]),
    ])
}

const RETRY_DOC: &str = "Retry the run when its driver reports a retryable failure (a \
     transient network error, a matched `retry_on_log` line, a timeout). `True` turns it on \
     with the driver's or the engine's defaults (3 retries, backoff 1s doubling up to 30s), \
     `False` turns a driver's default off, `n` allows `n` retries (at most 100), and \
     `{enabled, max_retries, backoff: {initial, max, multiplier}}` sets each field, the rest \
     inherited. Never reaches a hash.";

/// The driver-independent keyword arguments the `target()` builtin always
/// accepts, for BUILD-file LSP completion. Kept next to the `target()` builtin
/// (below) so the two don't drift. Driver-specific config args come from the
/// driver's own schema and are merged in by the LSP — `resources` among them:
/// it is driver config (a driver whose schema derives from `Spec` lists it),
/// not a field of `target()`, so it is not listed here, where it would also be
/// offered on the drivers that refuse it.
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
             (a variable name or a list of them).",
            false,
        ),
        f(
            "approval",
            ParamType::union(vec![
                ParamType::Bool,
                ParamType::strukt(vec![("required", ParamType::Bool), ("notice", strs())]),
            ]),
            "Require explicit approval before executing: `True`, or `{required, notice}` where `notice` lists input groups shown to the user.",
            false,
        ),
        f("retry", retry_ty(), RETRY_DOC, false),
        // The metadata keywords. None of them reaches the driver or any hash.
        // `heph.core.param()` and `heph.core.attach(...)` values have no
        // `ParamType`; each is described by the shape of its arguments.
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
    /// `name` is required. `driver` selects which driver builds it (falls back to
    /// the provider's `defaultDriver` when omitted). `labels` and `transitive`
    /// (sandbox `deps`/`tools`/`env`) are recognized, `approval` gates the run
    /// on the user's approval, `retry` retries a failure the driver reports
    /// as retryable (`True`, `False`, a number of retries, or
    /// `{enabled, max_retries, backoff}`; never hashed), and so are `doc`,
    /// `params`, `attach` and `debug`, the target's metadata, which no driver
    /// receives; every other keyword argument becomes driver-specific config.
    /// Returns the target's `//pkg:name` address.
    ///
    /// One config key the builtin drivers that run something read:
    /// `resources`, what the target
    /// reserves from the engine's pools while it runs, e.g.
    /// `resources = {"cpu": 2, "memory": "4G"}` (default: 1 cpu). It is driver
    /// config, not a keyword of `target()`: it reaches the driver untouched and
    /// never a hash. See `docs/RESOURCES.md`.
    fn target<'v>(
        eval: &mut Evaluator<'v, '_, '_>,
        args: &Arguments<'v, '_>,
    ) -> starlark::Result<String> {
        args.no_positional_args(eval.heap())?;
        let extra = eval
            .extra
            .expect("evaluator extra must be set before calling target()")
            .downcast_ref::<Extra>()
            .expect("evaluator extra must be of type Extra");

        let m = args.names_map()?;

        let mut name = String::new();
        let mut driver = String::new();
        let mut labels: Vec<String> = vec![];
        let mut transitive: Sandbox = Default::default();
        let mut approval: Approval = Default::default();
        let mut retry = None;
        let mut transitive_raw = htvalue::Value::Null();
        // Parsed once the name is known, so every error names the target.
        let mut meta_values: [Option<Value>; 4] = [None; 4];
        let mut config: HashMap<String, htvalue::Value> = HashMap::with_capacity(m.len());
        for (key, value) in m.iter() {
            match key.as_str() {
                "name" => {
                    // A non-string name was dropped, and reported as an empty
                    // one (EVAL-23).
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
                    // `None` is the field left out, as `heph.types.Labels`
                    // promises: a wrapper passes its `labels = None` through.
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
                    // Parsed after the loop: whether a `${param:…}` in it is
                    // refused depends on `params`, which may come later.
                    transitive_raw = starlark_to_rust(value)?;
                }
                "approval" => {
                    approval =
                        approval_from(starlark_to_rust(value)?).with_context(|| "approval")?;
                }
                // Each error of `retry_from` names `retry` itself.
                "retry" => retry = retry_from(starlark_to_rust(value)?)?,
                "doc" => meta_values[0] = Some(*value),
                "params" => meta_values[1] = Some(*value),
                "attach" => meta_values[2] = Some(*value),
                "endpoints" => meta_values[3] = Some(*value),
                key => {
                    config.insert(key.to_string(), starlark_to_rust(value)?);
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
            // A target named like a check shadows it, and `heph validate`
            // names where it was declared (I2). Rare, so worth the walk.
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
            retry,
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
        let resolved = resolve_fs_path(eval, path, abs)?;
        Ok(hbuiltins::pluginfs::file_addr(&resolved).format())
    }

    /// Reference files matching a glob `pattern` (with optional `exclude`) as a
    /// dependency address. Package-relative unless `abs = True`. Returns an `fs`
    /// provider address.
    ///
    /// `exclude` resolves exactly like `pattern` — the fs driver matches both
    /// against workspace-root-relative paths, so a package-relative pattern with
    /// a raw exclude would silently exclude nothing.
    fn glob<'v>(
        eval: &mut Evaluator<'v, '_, '_>,
        pattern: &str,
        exclude: Option<Value<'v>>,
        #[starlark(require = named, default = false)] abs: bool,
    ) -> starlark::Result<String> {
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
    /// Opts out of the engine's auto-exclusion of the requesting provider so the
    /// query sees sibling BUILD-file targets (the common intent in a BUILD file).
    fn query<'v>(eval: &mut Evaluator<'v, '_, '_>, expr: &str) -> starlark::Result<String> {
        use hplugin_query::pluginquery;
        let extra = eval
            .extra
            .expect("evaluator extra must be set before calling query()")
            .downcast_ref::<Extra>()
            .expect("evaluator extra must be of type Extra");
        Ok(
            pluginquery::query_addr(expr, extra.pkg, &[pluginquery::NO_PROVIDER_EXCLUSION])
                .format(),
        )
    }

    /// Write the values, joined by spaces, to heph's debug log with this
    /// call's file and line (`p/BUILD:12`); seen with debug logging on,
    /// silent otherwise. It runs when the file is evaluated, so a run that
    /// reuses an evaluation prints nothing again. It has no effect on any
    /// target.
    fn print<'v>(
        #[starlark(args)] args: starlark::values::tuple::UnpackTuple<Value<'v>>,
        eval: &mut Evaluator<'v, '_, '_>,
    ) -> starlark::Result<starlark::values::none::NoneType> {
        // Joined as starlark's own `print` does: a string bare, anything
        // else in its repr.
        let mut text = String::new();
        for (i, v) in args.items.iter().enumerate() {
            if i > 0 {
                text.push(' ');
            }
            text.push_str(&v.to_str());
        }
        let span = eval.call_stack_top_location();
        let site = match eval.extra.and_then(|e| e.downcast_ref::<Extra>()) {
            Some(extra) => render_span(extra.root, span.as_ref()),
            None => render_span(Path::new(""), span.as_ref()),
        };
        // The user's text is the message; shown escaped, never obeyed (D2).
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
        let extra = eval
            .extra
            .expect("evaluator extra must be set before calling provider_state()")
            .downcast_ref::<Extra>()
            .expect("evaluator extra must be of type Extra");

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
                    kwargs.insert(key.to_string(), starlark_to_rust(value)?);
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

/// `heph.core.resource(name)`: the same host reads the engine's default `cpu`
/// and `memory` capacities come from, so the value and the pool agree on an
/// unconfigured run. Only those two pools have a host value.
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

/// The evaluation's [`Extra`], for a builtin that reads it.
fn extra_of<'a>(eval: &Evaluator<'_, 'a, '_>, builtin: &str) -> starlark::Result<&'a Extra<'a>> {
    eval.extra
        .and_then(|e| e.downcast_ref::<Extra>())
        .ok_or_else(|| {
            starlark::Error::new_other(anyhow::anyhow!(
                "{builtin} needs a BUILD-file evaluation (no evaluator extra is set)"
            ))
        })
}

#[starlark_module]
fn heph_core_module(builder: &mut GlobalsBuilder) {
    /// Host operating system in canonical (Go/OCI) naming, e.g. `linux`, `darwin`.
    fn os() -> starlark::Result<String> {
        Ok(hcore::htplatform::os().to_string())
    }

    /// Host architecture in canonical (Go/OCI) naming, e.g. `amd64`, `arm64`.
    fn arch() -> starlark::Result<String> {
        Ok(hcore::htplatform::arch().to_string())
    }

    /// Host operating system as Rust reports it, e.g. `linux`, `macos`.
    fn os_raw() -> starlark::Result<String> {
        Ok(hcore::htplatform::os_raw().to_string())
    }

    /// Host architecture as Rust reports it, e.g. `x86_64`, `aarch64`.
    fn arch_raw() -> starlark::Result<String> {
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
    /// - `default`: only when `default` names a cell (a dict giving a value for
    ///   every axis): that cell's `value`. A dict naming no cell fails the
    ///   call. Without `default` there is no such attribute
    ///   (`hasattr(m, "default")` is false).
    ///
    /// `axes` maps each axis name (any string) to a list of values (any
    /// Starlark values, passed to `cell` as they are). Values within an axis
    /// must differ, and `exclude`, `include` and `default` match cells by
    /// equality. `exclude` removes cells of the cross product (each entry names
    /// a subset of the axes and must match a cell); `include` adds cells after
    /// it (each names every axis). At most 1,024 cells, and a cell may not call
    /// `heph.core.matrix()`.
    ///
    /// The matrix declares nothing: a target a cell declares is exactly what
    /// the cell called. See `docs/MATRIX.md`.
    fn matrix<'v>(
        eval: &mut Evaluator<'v, '_, '_>,
        #[starlark(require = named)] axes: ValueOfUnchecked<'v, matrix::AxesTy>,
        #[starlark(require = named)] cell: Option<ValueOfUnchecked<'v, matrix::CellTy<'v>>>,
        #[starlark(require = named)] default: Option<ValueOfUnchecked<'v, matrix::DefaultTy>>,
        #[starlark(require = named)] exclude: Option<ValueOfUnchecked<'v, matrix::EntriesTy>>,
        #[starlark(require = named)] include: Option<ValueOfUnchecked<'v, matrix::EntriesTy>>,
    ) -> starlark::Result<Value<'v>> {
        let extra = extra_of(eval, "heph.core.matrix()")?;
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

    /// One of a target's `params`: `heph.core.param()` is required (a target
    /// with a required param is a family, which no selection runs), and
    /// `heph.core.param(default = "…")` optional. `${param:<name>}` in a
    /// driver option is the address's value for it, e.g.
    /// `params = {"test": heph.core.param()}` and
    /// `run = ["pytest", "${param:test}"]`, run as `//p:t@test=…`.
    fn param(#[starlark(require = named)] default: Option<&str>) -> starlark::Result<meta::Param> {
        Ok(meta::Param {
            default: default.map(str::to_owned),
        })
    }

    /// One of a target's `attach` entries beyond a plain glob. `files` is a
    /// package-relative path or glob, or a list of them.
    ///
    /// - `line = N`: a fixed 1-based line of one file.
    /// - `pattern = r"…"`: every line of a matching file the regex matches;
    ///   its one capture group, if any, is the symbol.
    /// - `bind = {"<param>": "<template>"}`: each match binds the target's
    ///   params, from `{file}`, `{symbol}`, `{symbols}` (`|re` escapes them).
    fn attach<'v>(
        #[starlark(require = pos)] files: Value<'v>,
        #[starlark(require = named)] pattern: Option<&str>,
        #[starlark(require = named)] bind: Option<Value<'v>>,
        #[starlark(require = named)] line: Option<i32>,
    ) -> starlark::Result<meta::Attach> {
        meta::attach_from(files, pattern, bind, line).map_err(starlark::Error::new_other)
    }

    /// One of a target's `endpoints`: what it serves for a client to connect
    /// to, e.g. `endpoints = {"debug": heph.core.endpoint(protocol = "delve",
    /// port = 2345)}`. `protocol` is a label heph never reads, which tells a
    /// client how to attach; `port` the default a run binds when the client
    /// names none (`--endpoint debug=P`); `program` a dep whose single output
    /// is the program a client debugs. `${endpoint:debug}` in a driver option
    /// is `127.0.0.1:<port>`.
    fn endpoint(
        #[starlark(require = named)] protocol: &str,
        #[starlark(require = named)] port: i32,
        #[starlark(require = named)] program: Option<&str>,
    ) -> starlark::Result<meta::Endpoint> {
        Ok(meta::Endpoint {
            protocol: protocol.to_owned(),
            port: i64::from(port),
            program: program.map(str::to_owned),
        })
    }

    /// The number of CPUs available to the process, falling back to 1 when the
    /// host count can't be determined.
    fn num_cpu() -> starlark::Result<i32> {
        let n = hcore::sysres::host_cpus();
        // `host_cpus` returns a `usize`; clamp into Starlark's `i32`
        // so an implausibly large host count can't overflow.
        Ok(i32::try_from(n).unwrap_or(i32::MAX))
    }

    /// One pool's host capacity as the engine reads it: `resource("cpu")` is
    /// the CPUs this process may use, a float in cores (the engine's default
    /// parallelism); `resource("memory")` the memory it may use, an int in
    /// bytes (the cgroup limit on Linux when one is set, else physical memory).
    /// The host's numbers, not this run's: `-j` and `--resource` leave them
    /// alone. A custom pool has no host value, so any other name is an error.
    ///
    /// Meant for `resources = {"cpu": heph.core.resource("cpu")}` (one target
    /// at the machine's full width) or a fraction of it: `resources` stays out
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

    /// `value` as a compact JSON string. `None` is `null`, a list or tuple an
    /// array, a dict an object with its keys in insertion order (an int key is
    /// written as its decimal string), so the same value always encodes to the
    /// same string. A value with no JSON form (a function, a target) is an
    /// error.
    fn json_encode(#[starlark(require = pos)] value: Value) -> starlark::Result<String> {
        value
            .to_json()
            .context("heph.core.json_encode: the value has no JSON form")
            .map_err(starlark::Error::new_other)
    }

    /// The value a JSON string `s` holds: `null` is `None`, an array a list, an
    /// object a dict with its keys sorted (not in the document's order; a
    /// repeated key keeps its last value), a number an int when it has no
    /// fraction or exponent (of any size), else a float. Malformed JSON is an
    /// error.
    fn json_decode<'v>(
        #[starlark(require = pos)] s: &str,
        heap: Heap<'v>,
    ) -> starlark::Result<Value<'v>> {
        let value: serde_json::Value = serde_json::from_str(s)
            .context("heph.core.json_decode: invalid JSON")
            .map_err(starlark::Error::new_other)?;
        Ok(heap.alloc(value))
    }

    /// The package currently being evaluated.
    fn pkg<'v>(eval: &mut Evaluator<'v, '_, '_>) -> starlark::Result<String> {
        let extra = eval
            .extra
            .expect("evaluator extra must be set before calling heph.core.pkg()")
            .downcast_ref::<Extra>()
            .expect("evaluator extra must be of type Extra");
        Ok(extra.pkg.to_string())
    }

    /// The workspace packages matching `matcher`, as a sorted list of package
    /// paths (no leading `//`). `matcher` is a heph query string (`//foo`,
    /// `//foo/...`, combined with `&&`/`||`/`!`; relative `./x`/`..`/`.` resolve
    /// against the current package). It is evaluated per package, so only
    /// package-level matchers work — one that needs target/label info (e.g.
    /// `label(x)` or `//pkg:name`) errors rather than silently matching nothing.
    ///
    /// The result is a snapshot of the workspace taken once per run, and passing
    /// it to a `target(...)` puts it in that target's def hash: adding or
    /// removing a matched package rebuilds the target, and a package created
    /// while the run is already going is not seen until the next one.
    fn packages<'v>(
        eval: &mut Evaluator<'v, '_, '_>,
        matcher: &str,
    ) -> starlark::Result<Value<'v>> {
        use hmodel::htmatcher::MatchResult;
        let extra = eval
            .extra
            .expect("evaluator extra must be set before calling heph.core.packages()")
            .downcast_ref::<Extra>()
            .expect("evaluator extra must be of type Extra");
        let base = PkgBuf::from(extra.pkg);
        let m = hmodel::htquery::parse(matcher, &base)
            .map_err(|e| anyhow::anyhow!("heph.core.packages: invalid matcher `{matcher}`: {e}"))?;
        // `.context`, not a formatted `map_err`: flattening the chain here drops
        // the cause, so an EACCES from the walk surfaces without its
        // "Permission denied".
        let pkgs = (extra.list_packages)()
            .context("heph.core.packages: enumerating packages")
            .map_err(starlark::Error::new_other)?;

        let mut matched: Vec<&str> = Vec::new();
        for pkg in pkgs.iter() {
            // A synthetic package-only addr (empty target name): package matchers
            // decide Yes/No; target-level matchers return Shrug, which we reject.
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

        // `pkgs` arrives sorted (see `PackageList`), so `matched` is too — and the
        // order this returns lands in the calling target's def hash.
        let heap = eval.heap();
        Ok(heap.alloc(AllocList(matched.iter().map(|p| heap.alloc(*p)))))
    }
}

/// Concurrent whole-package Starlark evaluations.
///
/// [`hcore::blocking`] is `2 * cores` run slots behind one FIFO semaphore,
/// shared by four classes of work with no reserve between them:
/// sub-millisecond manifest reads, tar-and-copy into the cache, gzip (already
/// self-capped at the core count by the remote cache's `CODEC_SLOTS`) — and
/// this, the single heaviest synchronous unit in a build, at hundreds of
/// milliseconds per package.
///
/// The slots are arrival-fair and work-conserving, so an unbounded fan-out of
/// package evaluations does not *starve* the short jobs, it puts them behind a
/// queue of long ones. `run_pkg` is the only class that can occupy every slot
/// for that long, and it was the only one not bounded.
///
/// The core count, for the same reason `CODEC_SLOTS` uses it: the work is
/// CPU-bound, so more concurrent evaluations than cores buys nothing, and half
/// the slots stay free for the short jobs that were queueing behind them. It is
/// a cap on this class, not a reserve for the others — with gzip also at its own
/// core-count cap, a build that peaks on both at once can still fill the slots.
/// Guaranteeing a reserve is a change to `hcore::blocking` itself.
static PKG_EVAL_SLOTS: std::sync::LazyLock<tokio::sync::Semaphore> =
    std::sync::LazyLock::new(|| {
        let slots = pkg_eval_slots();
        // `LoadRegistry`'s cross-chain claim parks its blocking job on a condvar
        // while the claim's holder evaluates inside a blocking job of its own.
        // That is deadlock-free only while every holder can actually be running —
        // i.e. while the number of concurrent evaluations stays strictly below
        // `hcore::blocking`'s concurrency limit, so a claim holder can always
        // take a run slot. (Thread supply is not the binding resource anymore —
        // tokio's blocking pool is capped at `8 * cores + 64` — the run slots
        // are.) The two constants live in different crates and nothing ties
        // their formulas together, so enforce the invariant where the slots are
        // minted.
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
    /// Kept for the provider's life (see `pkg_cache`).
    Evaluated(Arc<RunResult>),
    /// Kept only for the request that saw it (#703): the BUILD file is broken
    /// *now*, and the user is about to fix it. A long-lived engine (the
    /// BUILD-file LSP, a watch loop) that kept the failure would answer every
    /// later request with the old error. Within the request it stays, so a
    /// broken package is evaluated once per request rather than once per
    /// lookup.
    ///
    /// What holds is weaker than "one answer per request": a request that
    /// joined another's in-flight evaluation, or raced one that re-evaluated,
    /// can see the package fail and then succeed — never succeed and then
    /// fail, because only `Failed` is ever evicted. That is safe only because
    /// a failed package never reaches a key: the engine's `states_under` and
    /// query are all-or-nothing. A path that tolerated a failed package could
    /// hash two views of it in one request.
    Failed {
        request_id: Arc<str>,
        err: Arc<anyhow::Error>,
    },
}

impl Provider {
    /// Tests drive the provider without an engine, so without a request.
    #[cfg(test)]
    pub(crate) async fn run_pkg(&self, pkg: &str) -> anyhow::Result<Arc<RunResult>> {
        self.run_pkg_for(pkg, "test").await
    }

    /// Evaluate `pkg` for the request `request_id`: the provider-lifetime
    /// result if it evaluated, the failure if *this* request already saw one,
    /// and otherwise a fresh evaluation (see [`PkgEval::Failed`]).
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
                // Another request's failure: evict exactly that entry (a
                // concurrent request may already have replaced it) and
                // evaluate again below.
                Ok(PkgEval::Failed { err: stale, .. }) => self.pkg_cache.evict_if(
                    pkg,
                    |v| matches!(v, Ok(PkgEval::Failed { err, .. }) if Arc::ptr_eq(err, &stale)),
                ),
                Err(err) => return Err(unwrap_arc_err(err)),
            }
        }
        match self.eval_pkg(pkg, request_id).await? {
            PkgEval::Evaluated(res) => Ok(res),
            // Possibly another request's, when this call joined its in-flight
            // evaluation — which may have read the file before this request
            // began. Shared all the same, as a success is: re-evaluating would
            // cost a second evaluation to close a window that only an edit
            // landing mid-evaluation opens, and the next request closes it.
            PkgEval::Failed { err, .. } => Err(unwrap_arc_err(err)),
        }
    }

    /// The miss path of [`Self::run_pkg_for`]: everything here exists only to
    /// build the closure `once` runs — a `PathBuf` clone, a full clone of the
    /// function registry, five `Arc` bumps and a `String` — so a completed
    /// entry is answered by the caller's `peek` before any of it is paid.
    ///
    /// That is not a marginal saving, because the call rate is not bounded by
    /// the number of packages. `probe` calls this for every package whose
    /// `provider_state` ancestry is consulted, and each top-level target with a
    /// `codegen = in_place` output re-runs its whole resolution under a *fresh*
    /// `RequestState` whose probe memo starts empty
    /// (`Engine::new_hash_only_state`). Measured on a fully cached `run lint
    /// //go/large/...` over 2000 Go packages: **12.27 million** calls, 11.4M of
    /// them from `probe` — against 13 BUILD files in the tree. The evaluation
    /// itself was already memoized; the preamble was not, and it was ~4% of
    /// the run's CPU.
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
                    // Bound the fan-out before queueing: see `PKG_EVAL_SLOTS`.
                    // A closed semaphore, like a panic (which `once` turns into
                    // an `Err`), is a bug rather than a fact about the BUILD
                    // file, so both stay a sticky outer `Err`.
                    // Waited for here rather than inside the closure so the wait
                    // happens in async-land, not inside a blocking job — parking
                    // a run slot to wait for a run slot is the deadlock.
                    let slot = PKG_EVAL_SLOTS
                        .acquire()
                        .await
                        .context("acquiring a package-evaluation slot")?;
                    // Starlark evaluation of a whole package: the single heaviest
                    // synchronous unit in a build, and one per package. On a runtime
                    // worker it stops that worker polling anything at all — see
                    // `hcore::blocking`.
                    let eval = hcore::blocking::run(move || -> anyhow::Result<Arc<RunResult>> {
                        // The permit rides *into* the job rather than being held
                        // across the await. `PKG_EVAL_SLOTS` is a static, so the
                        // guard is already `'static`, and this costs nothing.
                        //
                        // It matters because a permit held across an await is
                        // released only by a poll of this future — and plain
                        // futures can stop being polled without being dropped
                        // (a `buffered(K)` walk whose consumer parks, the shape
                        // `Engine::query` used to have). Moved into the job's
                        // closure, the permit has exactly two fates, neither of
                        // which needs the caller polled: the job runs to
                        // completion even when its awaiter is gone (detached,
                        // `hcore::blocking::run`) and releases at job end, or
                        // the closure is dropped un-run with the future and
                        // releases then. This body is also a memoized *task*
                        // (`pkg_cache` spawns it), so it is either polled by the
                        // runtime or aborted-and-dropped — never parked forever
                        // mid-await holding the permit.
                        let _slot = slot;
                        let loader =
                            BuildFileLoader::new(root, patterns, file_cache, dir_cache, registry, kwargs, globals, walker, packages, loads);
                        // No `pkg:` context: the engine's frames name the
                        // package, and an evaluation failure is a diagnostic
                        // naming its file.
                        loader.load_pkg(&key)
                    })
                    .await;
                    // A failed evaluation is a value of the cell, tagged with
                    // its request, so the next request can tell it is not its
                    // own and evaluate again (see `PkgEval::Failed`).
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
/// referenced BUILD files. Shared caches ensure a file/dir is parsed at most once
/// even when reached via different load paths or via top-level `run_pkg`.
pub(crate) struct BuildFileLoader {
    root: PathBuf,
    patterns: Vec<glob::Pattern>,
    file_cache: Arc<Mutex<HashMap<PathBuf, Arc<RunResult>>>>,
    dir_cache: Arc<Mutex<HashMap<PathBuf, Arc<RunResult>>>>,
    /// Files/dirs currently being evaluated on this call chain — guards against `load()` cycles.
    in_flight: Mutex<HashSet<PathBuf>>,
    /// Every file and dir this evaluation read, cached or not, so a failed
    /// package can forget them (see [`Self::load_pkg`]).
    read: Mutex<Vec<PathBuf>>,
    /// Plugin functions exposed as `heph.<plugin>.<fn>`. Used to build `globals`,
    /// and to check every `heph.<plugin>.<fn>` a BUILD file names.
    registry: Arc<FunctionRegistry>,
    /// Every driver's `heph.types.<driver>.Kwargs`. Used to build `globals`, and
    /// to check every `heph.types.<…>` a BUILD file names. Every loader sharing
    /// one `globals` must be given the same set: the globals are built once,
    /// from whichever loader gets there first.
    kwargs: Arc<crate::pluginbuildfile::types::DriverKwargs>,
    /// Lazily-built, provider-lifetime Starlark globals (shared across loaders so
    /// the registry-driven namespace is built at most once).
    globals: Arc<OnceLock<Globals>>,
    /// Shared cross-run fs-walk cache. `find_build_files` lists each package dir
    /// through it, so an unchanged dir skips the `readdir` syscall.
    walker: Arc<CachedWalker>,
    /// The sorted workspace package list backing `heph.core.packages()`, bound to
    /// the root/patterns/skip/walker it is walked from. Scoped to whatever built
    /// it: the engine shares one per provider (a loader is built per package
    /// evaluation, so the tree is walked once for the whole run and both the
    /// Starlark and `Provider::list_packages` paths see one order), while the LSP
    /// deliberately builds a fresh one per loader.
    packages: Arc<PackageList>,
    /// Single-flights the evaluation of a `load()`ed file across concurrent
    /// package evaluations.
    loads: Arc<LoadRegistry>,
    /// This loader's identity in [`LoadRegistry`]'s wait-for graph.
    chain: u64,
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
        }
    }

    /// The Starlark globals for this loader, built once from the function
    /// registry and the driver kwargs.
    fn globals(&self) -> &Globals {
        self.globals
            .get_or_init(|| build_globals(&self.registry, &self.kwargs))
    }

    /// Top-level entry: evaluate every BUILD file in `pkg`'s directory matching the
    /// configured patterns and merge their targets/states/symbols. Returns an empty
    /// result if the directory is missing, escapes the workspace root, or has no
    /// matching file — this is the path used by `Provider::list`/`get`/`probe`,
    /// where unknown packages should surface as empty/`NotFound` rather than hard
    /// errors. Use `load_dir` directly (via the `FileLoader` impl) for the
    /// `load(...)` path, which is strict.
    ///
    /// `pkg` reaches here from an `Addr`/`PkgBuf` that the address parser does not
    /// itself bound to the workspace (a package segment may contain `..`), so this
    /// is the chokepoint that keeps `root.join(pkg)` from walking outside the
    /// workspace for a crafted address like `//../../etc:x`.
    ///
    /// A failed package forgets every file and dir it read from `file_cache`
    /// and `dir_cache` (#703). Each of them may have evaluated fine and still
    /// be the cause: a target declared twice is refused only when the files
    /// are merged, and a macro in a `load()`ed helper fails only when the
    /// package calls it. Kept, they would hand the next evaluation the same
    /// stale parse after the user fixed it. Packages that already evaluated
    /// keep what they have; this only decides what the next evaluation reads.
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

    /// Drop every path this evaluation read from the shared caches. Runs only
    /// on the way out of a failure, so a poisoned lock is skipped rather than
    /// raised: the package's own error is the one worth reporting, and a
    /// poisoned cache fails the next evaluation anyway.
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
        // A cached dir answers without reaching `load_file`, so its files are
        // recorded here as well as the dir.
        self.record_read(std::iter::once(dir).chain(files.iter().map(PathBuf::as_path)))?;
        if let Some(cached) = self
            .dir_cache
            .lock()
            .map_err(|_e| anyhow::anyhow!("dir_cache lock poisoned"))?
            .get(dir)
        {
            return Ok(cached.clone());
        }

        // Cycle guard on the dir entry itself so that load("//a") -> load("//a") is caught
        // even before we recurse into the same files.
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
            // No context: a failed evaluation is a diagnostic that already
            // names the file, workspace-relative.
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

            // Own-chain cycle, checked before the cross-chain claim: this one is
            // local knowledge and needs no shared state.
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

            // Another package may be evaluating this very file — see
            // `LoadRegistry`. Wait for it rather than repeating the work.
            let _claim = match self.loads.claim(file_path, self.chain)? {
                Claim::Owned => ClaimGuard {
                    registry: &self.loads,
                    path: file_path.to_path_buf(),
                },
                // The other chain finished: re-check the cache. If it *failed*,
                // the cache is still empty and this chain takes its turn.
                Claim::Retry => continue,
                Claim::Cycle => return Err(load_cycle(&self.root, file_path)),
            };
            // Owning the path does not mean nobody evaluated it: the chain that
            // did may have cached it and released between this chain's cache
            // check above and its claim, leaving no holder to wait on. Its insert
            // happens before its release, so the cache shows it now.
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
                // Only the innermost file is typed: a file that failed because
                // one it loads did is not itself the broken one (its error
                // already carries the loaded file's, under `load() at …`).
                if hcore::hmemoizer::downcast_chain_ref::<hplugin::error::FileEvalFailed>(&e)
                    .is_some()
                {
                    return e;
                }
                // A file outside the workspace (a load through an absolute or
                // external path) keeps its absolute path, deliberately: there
                // is no root-relative name for it, and the absolute one still
                // tells the user which file broke.
                let rel = file_path.strip_prefix(&self.root).unwrap_or(file_path);
                // Nested: its empty frame is then dropped from `{:#}` too
                // (`write_chain`), so the text reads as the diagnostic's.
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

/// Single-flights the evaluation of a `load()`ed file across concurrently-evaluating
/// packages.
///
/// `file_cache` is a plain check-then-insert, so N packages that all `load()` the
/// same shared build-file helper each evaluate it: K-fold duplicate work on exactly
/// the file that is shared the most. Serial discovery hides this — there is only ever
/// one package in flight — so it is a latent bug that goes live the moment
/// discovery runs wide.
///
/// It has to block rather than merely deduplicate opportunistically: the whole
/// point is that K-1 chains *wait* instead of repeating the evaluation. And
/// blocking is what introduces the hazard this type exists to handle.
///
/// **The wait-for graph.** Each evaluating chain holds the paths it is inside and
/// blocks on at most one path held by another chain, so an edge in the wait-for
/// graph is always a real `load()` edge. A cycle in it is therefore exactly a
/// genuine `load()` cycle spread across two chains — which the per-loader
/// `in_flight` set cannot see, because neither chain is cyclic on its own. Left
/// alone that hangs; detected, it reports the same `load() cycle` error a
/// single-chain cycle already does.
#[derive(Default)]
pub(crate) struct LoadRegistry {
    state: Mutex<LoadRegistryState>,
    progress: std::sync::Condvar,
    next_chain: std::sync::atomic::AtomicU64,
    /// Evaluations actually started: claims granted whose post-claim cache
    /// check missed. The number this type exists to keep at one per file
    /// however many packages want it.
    started: std::sync::atomic::AtomicU64,
    /// Runs once, in the chain that reaches the claim for this path, between its
    /// cache miss and its claim: the window another chain can finish in.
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
    /// This chain owns it; evaluate, then `release`.
    Owned,
    /// Another chain finished (or failed) it — re-check the cache and retry.
    Retry,
    /// The owner is (transitively) waiting on this chain: a `load()` cycle
    /// spread across two chains. The caller raises [`load_cycle`].
    Cycle,
}

impl LoadRegistry {
    /// A fresh chain identity. One per [`BuildFileLoader`], which is one per
    /// package evaluation and stays on a single thread, so a chain is exactly a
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
            // Follow the wait-for edges from the owner. Reaching this chain means
            // the two are waiting on each other, which can only happen through a
            // real `load()` cycle.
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
            // The owner is done — cached on success, absent on failure. Either
            // way the caller re-checks the cache, so hand it back rather than
            // silently taking over.
            if !state.holder.contains_key(path) {
                state.waiting.remove(&chain);
                return Ok(Claim::Retry);
            }
        }
    }

    /// Counts an evaluation the claiming chain is about to run, after its
    /// post-claim cache check missed.
    fn evaluation_started(&self) {
        self.started
            .fetch_add(1, std::sync::atomic::Ordering::Relaxed);
    }

    /// Evaluations started since this registry was created.
    ///
    /// Only the single-flight tests read this; the counter itself is always
    /// maintained so the two paths cannot drift.
    #[cfg(test)]
    pub(crate) fn started(&self) -> u64 {
        self.started.load(std::sync::atomic::Ordering::Relaxed)
    }

    /// Arms the hook `load_file` runs between its cache miss for `path` and its
    /// claim on it.
    #[cfg(test)]
    fn set_before_claim_hook(&self, path: PathBuf, hook: impl FnOnce() + Send + 'static) {
        *self.before_claim.lock().unwrap() = Some((path, Box::new(hook)));
    }

    #[cfg(test)]
    fn run_before_claim_hook(&self, path: &Path) {
        // Taken under the lock, run outside it: the hook evaluates packages,
        // which reach this function again.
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

/// Releases a [`LoadRegistry`] claim however the evaluation ends — including a
/// Starlark evaluation that returns `Err` partway down a `load()` chain.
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

/// Per-eval [`FileLoader`] view that knows which package the calling BUILD file lives in,
/// so `load("./foo.BUILD")` and `load("../other/foo.BUILD")` resolve relative to that
/// package rather than the workspace root.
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

/// What one `load()` argument reads: the single source of truth for both
/// evaluation ([`BuildFileLoader`]) and the parse-only load walk
/// (`checks::loads`), so the two cannot disagree on which files a load names.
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
/// Owns the path rules ([`resolve_load_target`]), the file/directory decision,
/// the BUILD-pattern listing of a directory ([`find_build_files`]), the package
/// each resolved file is evaluated in, and the error text of each, which names
/// paths relative to `root`. A symlinked file is followed for the decision but
/// keeps its link path (and so the link's package).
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

/// The error for a `load()` that re-enters a file or directory still being
/// loaded on the same chain. Evaluation and the load walk both raise it, so a
/// cycle reads the same from either.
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
/// ([`hxstarlark_fmt::DIALECT`]). The one parse both evaluation and the load
/// walk go through.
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

/// `file`'s failed evaluation as the user's [`Diagnostic`] (`Stage::Eval`):
/// starlark's own message, at a workspace-relative `file:line:col` taken from
/// its span, with the spanned source lines as the snippet. Starlark's own
/// `-->`/`|` layout is not kept: the renderer frames the snippet itself.
///
/// - A `load()` whose file failed carries that file's diagnostic, which is the
///   culprit: it is returned with a `load() at <site>` line appended to its
///   message (each load in a chain adds one, innermost first).
/// - An error with no span is located at `file` alone
///   ([`SourceLoc::file_only`]).
/// - An error that is not starlark's (the function-reference check, a freeze)
///   is not rewritten: a diagnostic located at `file` alone goes over it,
///   saying only that the file did not evaluate, and the error's own frames
///   stay under it as its causes. Any path in them is the renderer's to show
///   workspace-relative.
///
/// A file outside the workspace has no location (a location is
/// workspace-relative by contract): its path is the diagnostic's text.
///
/// Starlark's own error is replaced by its diagnostic: nothing below it is
/// kept, as starlark's wrapper already hid it from a typed lookup.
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

    let at = se.span().map(|span| {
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

    let mut message = match se.kind() {
        ErrorKind::Other(inner) | ErrorKind::Native(inner) => {
            hcore::hmemoizer::chain_message(inner)
        }
        kind => format!("{kind:#}"),
    };
    // Starlark's traceback, as it writes it, with each file workspace-relative:
    // the calls (a macro's, a matrix cell's) that led to the error.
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
    let loaded = match se.kind() {
        ErrorKind::Other(inner) | ErrorKind::Native(inner) => find_diagnostic(inner).cloned(),
        _ => None,
    };
    if let Some(mut d) = loaded
        && let ErrorKind::Other(inner) | ErrorKind::Native(inner) = se.into_kind()
    {
        // The load site rides in the loaded file's message, as a traceback
        // does: a renderer prints the diagnostic alone, so a context naming
        // the site beside it would never be shown. It goes over the loaded
        // file's error, whose typed frames (the file that failed) stay.
        d.message.push_str(&format!("\nload() at {site}"));
        return inner.context(d.bounded());
    }

    let d = match at {
        Some((Ok(loc), _, _, snippet)) => Diagnostic::new(Stage::Eval, message)
            .with_location(loc)
            .with_snippet(snippet),
        // No span at all: the file alone.
        None => at_file(message),
        // Outside the workspace: the position goes in the text, since a
        // location is workspace-relative by contract.
        Some((Err(_), ..)) => Diagnostic::new(Stage::Eval, format!("{site}: {message}")),
    };
    anyhow::Error::new(d.bounded())
}

/// [`parse_build_file`] over source already read, named `name` in spans and
/// errors: the lint check reads a sandbox file and names it by its
/// workspace-relative path. Same dialect as evaluation.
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
/// Uses [`hmodel::htpkg::join_rel_checked`] — the same boundary check `fs.file`/
/// `fs.glob` apply — so a `..`-laden path (e.g. `load("../../../../etc/hosts")`)
/// errors instead of escaping the workspace and being parsed as Starlark.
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
    // `join_rel_checked` preserves a trailing slash so `fs.glob` can tell a directory
    // path from a file path; `load()` has no such distinction, and a trailing slash on
    // a path that names a real file makes `std::fs::metadata` reject it as not-a-directory.
    Ok(root.join(rel_from_root.trim_end_matches('/')))
}

/// Enumerate every file in `dir` whose name matches any of `patterns`.
/// Result is sorted for deterministic ordering across runs. Propagates IO errors,
/// including "directory does not exist".
pub(crate) fn find_build_files(
    walker: &CachedWalker,
    dir: &Path,
    patterns: &[glob::Pattern],
) -> anyhow::Result<Vec<PathBuf>> {
    // Read through the shared walker: an unchanged package dir skips `readdir`.
    // The listing is already sorted by name, and only regular files are matched
    // (mirroring the prior `file_type().is_file()` — a symlinked BUILD is not a
    // build file here).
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
    // Normal build path: provenance capture off (walking the call stack per
    // target() is needless overhead unless tooling asks for it).
    eval_ast(ast, pkg, loader, false)
}

/// Parse `content` as a BUILD file named `filename` and evaluate it. Used by the
/// LSP to evaluate in-editor (possibly unsaved) buffers; `capture_provenance` is
/// enabled so each target records its source call sites.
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

/// [`eval_source`] over a buffer the caller has already parsed: the LSP
/// keeps the AST for its own analysis and hands evaluation a clone, which is
/// cheaper than lexing and parsing the buffer again.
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

/// Every `heph.<plugin>.<fn>` a BUILD file names must exist. Checked against the
/// registry before evaluation, so an unknown plugin or function fails with the
/// file and line and what does exist — an agent recovers from the text alone,
/// instead of reading Starlark's "object has no attribute". heph's static
/// namespaces ([`STATIC_NAMESPACES`](hplugin::function::STATIC_NAMESPACES)) are
/// not a plugin's: `heph.types.<alias>` and `heph.types.<driver…>.Kwargs` are
/// checked against the aliases and `kwargs`, and `heph.core.*` is left to
/// evaluation. A file that binds `heph` itself is left alone.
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
    // `heph.types.a.b.c` → `["a", "b", "c"]`; `None` for anything else,
    // `heph.types` alone included. The chain is judged before anything is
    // allocated: every `Dot` node of the file comes through here.
    fn types_path(e: &starlark::syntax::ast::AstExpr) -> Option<Vec<&str>> {
        // Down to the root: how deep, and the segment right after it.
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
    // `heph.<plugin>` → the plugin; `heph.<plugin>.<fn>` → also the function.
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
            // The outermost node of a `heph.types.…` chain is visited first,
            // so the whole path is judged before any prefix of it.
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
            let display = match func {
                Some(f) => format!("heph.{plugin}.{f}"),
                None => format!("heph.{plugin}"),
            };
            let Some((_, fns)) = registry.plugins().find(|(p, _)| *p == plugin) else {
                let known: Vec<&str> = registry.plugins().map(|(p, _)| p).collect();
                let hint = closest(plugin, known.iter().copied())
                    .map(|c| format!(" (did you mean \"{c}\"?)"))
                    .unwrap_or_default();
                problem = Some(format!(
                    "{at}: {display}: no plugin named \"{plugin}\"{hint}; plugins with \
                     functions: {}. See `heph inspect functions`",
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

    // 0.14 modules are scoped to a temp heap: eval into the module and freeze it
    // inside the closure, returning the frozen result. The `targets`/`states`
    // sinks are owned outside so they survive after the closure drops `extra`.
    let frozen = Module::with_temp_heap(|module| -> anyhow::Result<FrozenModule> {
        let extra = Extra {
            pkg,
            root: &loader.root,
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
                // Owned clone so the closure outlives this borrow of `loader`.
                let packages = Arc::clone(&loader.packages);
                Box::new(move || packages.get())
            },
        };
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
            retry: None,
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
        // A near-miss prefix is not a match, either way round.
        assert_eq!(result.target("ab").map(|t| t.driver.as_str()), Some("d1"));
        // A duplicate name answers with the first declared, as a scan would.
        assert_eq!(result.target("a").map(|t| t.driver.as_str()), Some("d3"));
        assert_eq!(result.target("b").map(|t| t.driver.as_str()), Some("d2"));
        assert_eq!(result.target("").map(|t| t.driver.as_str()), Some("d5"));
        assert_eq!(result.target("é").map(|t| t.driver.as_str()), Some("d6"));
        for missing in ["abc", "A", "c", "aa", " a", "e"] {
            assert!(result.target(missing).is_none(), "{missing:?} matched");
        }
        // Listing order is untouched by the index.
        let order: Vec<&str> = result.targets.iter().map(|t| t.driver.as_str()).collect();
        assert_eq!(order, ["d1", "d2", "d3", "d4", "d5", "d6"]);
    }

    #[test]
    fn target_lookup_on_empty_and_merged_results() {
        assert!(result_of(vec![]).target("a").is_none());

        // Across a package's files, an identical repeat collapses into the
        // earlier file's target, which keeps its position.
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

        // A diverging one fails the package (D19).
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

        // With nothing selected: real args, the `**config` catch-all, and the
        // address return — not the stock `def target(*args, **kwargs) -> None`.
        let target = hovers.target(None);
        assert!(target.contains("name"), "names base arg: {target}");
        assert!(target.contains("driver"), "names driver arg: {target}");
        assert!(target.contains("**config"), "shows config kwargs: {target}");
        assert!(!target.contains("**kwargs"), "no raw kwargs: {target}");
        // The real docstring carries through.
        assert!(target.contains("Declare a build target"), "doc: {target}");
        // Base fields document themselves.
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

        // The driver's fields stand in for the catch-all, in the prototype and
        // in the parameter docs, with required-ness carried across.
        assert!(!md.contains("**config"), "catch-all replaced: {md}");
        assert!(md.contains("cmd"), "prototype names the field: {md}");
        assert!(md.contains("Command line to run."), "field doc: {md}");
        assert!(md.contains("Echo the command."), "optional field doc: {md}");
        assert!(md.contains("verbose"), "optional field: {md}");
        // A driver narrows the config keys; it never displaces `target`'s own
        // spec-level fields. Every one of them is still there, documented.
        for base in target_base_fields() {
            assert!(
                md.contains(&base.name),
                "keeps base arg {}: {md}",
                base.name
            );
            assert!(md.contains(&base.doc), "keeps base doc {}: {md}", base.name);
        }
        // Which half is which: the reader must be able to tell `name` (always
        // there) from `cmd` (there because this target picked `exec`).
        assert!(
            md.contains("*The fields above are `target`'s own, then the `exec` driver's config.*"),
            "attributes each half of the blend: {md}"
        );
    }

    #[test]
    fn builtin_call_hovers_say_so_when_a_driver_takes_no_config() {
        // A config-less driver (`DriverSchema::default()`, what several real
        // drivers return) must read as "no keys", not as a hover that broke —
        // and must still show `target`'s own fields.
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
            "requierd".to_string(), // typo must fail, not silently disable the gate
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

    /// Two packages loading the same shared file at once must evaluate it once
    /// between them.
    ///
    /// `file_cache` is check-then-insert, so before this every concurrent
    /// package re-evaluated every shared macro file — K-fold duplicate work on
    /// precisely the file that is shared the most. Serial discovery hid it: only
    /// one package was ever in flight.
    ///
    /// Counted at the registry, because the evaluation count is the whole claim
    /// — `file_cache` holds every file the run touched, so its size says nothing
    /// about how many times any one of them was evaluated.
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
        // Three files exist — `a/BUILD`, `b/BUILD`, `shared.BUILD` — so three
        // evaluations is one apiece. Four would be the shared file evaluated
        // twice, which is the defect.
        assert_eq!(
            provider.loads.started(),
            3,
            "the shared file must be evaluated once, not once per package",
        );
    }

    /// A shared file evaluated and released by another chain between this
    /// chain's cache miss and its claim must not be evaluated again.
    ///
    /// The claim finds no holder — the other chain is gone — so it is granted,
    /// and before the post-claim cache check the file was evaluated a second
    /// time: wasted work, and two packages seeing two snapshots of it if it
    /// changed in between. `concurrent_packages_evaluate_a_shared_load_once`
    /// cannot see it, because its slow shared file keeps the window shut; a
    /// trivial one hit it under load on CI. The hook runs package `b` to
    /// completion inside package `a`'s window, so this is deterministic.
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

        // `a` misses the cache for the shared file; before it claims, `b`
        // evaluates it, caches it and releases it.
        provider.loads.set_before_claim_hook(
            shared.clone(),
            enclose!((provider) move || {
                run_pkg_blocking(&provider, "b").expect("evaluate package b");
            }),
        );
        run_pkg_blocking(&provider, "a").expect("evaluate package a");

        // `a/BUILD`, `b/BUILD` and `shared.BUILD` once each. Four is the shared
        // file evaluated by both packages.
        assert_eq!(
            provider.loads.started(),
            3,
            "the shared file must be evaluated once, not again by the chain that missed before it was cached",
        );
    }

    /// A `load()` cycle split across two chains must still report a cycle.
    ///
    /// Neither chain is cyclic on its own, so the per-loader `in_flight` set
    /// cannot see it: `a.BUILD` loads `b.BUILD` and `b.BUILD` loads `a.BUILD`, with one
    /// chain starting at each. Without the wait-for graph check the two block on
    /// each other forever — a hang where the serial code reported an error.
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
                    // The receiver outlives the scope, so a send error is
                    // impossible; ignore it rather than panicking in a thread.
                    let _sent = tx.send(run_pkg_blocking(&provider, pkg).is_err());
                }));
            }
            drop(tx);
            // Both must answer; a hang here is the bug.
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
            // The provider's own registry, not a fresh one: two concurrent
            // `run_pkg` calls share it, and that sharing is the point.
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

    /// #703, at the provider: the request that saw a package fail keeps that
    /// failure (one evaluation per request, not per lookup), and another
    /// request evaluates the package again. Each case breaks `p` a different
    /// way, each one a stage where the cause could outlive the failure in a
    /// provider-lifetime cache: an evaluation error (never cached), a merge
    /// error after every file evaluated (each file cached), and a macro in a
    /// `load()`ed helper that evaluated fine (the helper cached).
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

    /// A package that evaluated is kept for the provider's life, whatever the
    /// request: only a failure is scoped to one.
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

    /// Registry exposing the real `fs` plugin functions, so `heph.fs.glob` works
    /// in these unit tests (which run the buildfile provider without an engine).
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
        // A user macro that emits two targets, plus one direct target(). Each
        // produced target must record the chain of call sites that led to it:
        // the inner target() call and (for the macro ones) the macro call site.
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

        // Each target carries at least one provenance frame, all pointing at this BUILD.
        for t in &result.targets {
            assert!(
                !t.provenance.is_empty(),
                "target {} has no provenance",
                t.name
            );
            assert!(t.provenance.iter().all(|f| f.file == "BUILD"));
        }

        // The macro-produced targets carry a frame inside `my_macro` (the target()
        // call) AND a frame at module level (the `my_macro("m")` call site, line 6).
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
        // eval_file (normal build path) must not pay for provenance capture.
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
        // `find_build_files` now lists each package dir through the shared
        // CachedWalker. With a real (enabled) walker backing it, package
        // discovery must still find the BUILD file and evaluate its targets.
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

    /// A label outside `[A-Za-z0-9_-]+` fails at declaration, naming the
    /// target — not silently becoming a tag `label(...)` can never select.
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
        // Wire the fs provider's functions so `heph.fs.glob` resolves in tests.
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
        // A Starlark evaluation error must convert (via into_anyhow) into an
        // error whose chain names the offending symbol and the BUILD file.
        let tmp_dir = tempdir().unwrap();
        let pkg = tmp_dir.path().join("p");
        fs::create_dir_all(&pkg).unwrap();
        // Reference to an undefined symbol → eval error.
        fs::write(pkg.join("BUILD"), "X = undefined_symbol\n").unwrap();
        let provider = make_provider(&tmp_dir);
        let err = run_pkg_blocking(&provider, "p").unwrap_err();

        let chain = format!("{err:#}");
        assert!(
            chain.contains("undefined_symbol"),
            "eval error must name the offending symbol: {chain}"
        );
    }

    /// D2 / F2: a BUILD file that does not evaluate fails with one `Eval`
    /// diagnostic at a workspace-relative `file:line:col`, carrying starlark's
    /// message once, the spanned line as its snippet, and none of the old
    /// `pkg:` / `file:` / `evaluating` frames or the absolute path.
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

    /// A `load()` of a file that does not evaluate is blamed on that file: the
    /// loaded file's diagnostic is the one found, not the load statement's.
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
        // The load site rides in the diagnostic, which a renderer prints
        // alone: a context beside it would be lost.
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

    /// The four other branches of `eval_diagnostic`, each to one `Eval`
    /// diagnostic with no absolute path.
    fn assert_no_abs(err: &anyhow::Error, root: &Path) {
        let chain = format!("{err:#}");
        let abs = root.display().to_string();
        assert!(!chain.contains(abs.as_str()), "{chain}");
    }

    /// A `def` called from BUILD fails: the message carries starlark's
    /// traceback, each frame's file workspace-relative.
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

    /// An error with no span (a BUILD file that is not UTF-8 fails to read)
    /// is located at the file alone, starlark's message its own.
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

    /// An error that is not starlark's (the function-reference check): a
    /// diagnostic located at the file alone, with a message of its own, over
    /// the error, whose frames stay under it whole. Nothing in them is cut or
    /// rewritten: an absolute path is the renderer's to show relative.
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

    /// A span in a file outside the workspace: no location (a location is
    /// workspace-relative by contract), the position in the text.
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

    /// `transitive_ty` lists exactly `SANDBOX_KEYS`, and every listed key reaches
    /// a parser branch: a map holding all of them, each with a value its schema
    /// type takes, parses. A near-miss key is refused.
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
        // None is not a valid starlark value here; expect error or default
        // starlark doesn't have None by default in our globals, so this should error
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
        // Each dep in the group gets its own id. The id names the per-input list
        // file the exec driver reads back to build `$SRC_<group>`, and that
        // lookup takes the *first* input with a matching id — so two deps
        // sharing one id makes both answer with the same (shared) list file and
        // every path lands in `$SRC_G` twice.
        let ids: Vec<&str> = sandbox.deps.iter().map(|d| d.id.as_str()).collect();
        assert_eq!(ids, vec!["dep|g|0", "dep|g|1"], "ids must be per-dep");
    }

    /// `deps`/`tools` parse into a `HashMap` whose iteration order is randomized
    /// per instance, so an id derived from that order differs between two parses
    /// of the same BUILD file — and every id reaches a dependent's def hash
    /// through `Input::origin_id`. Two groups are enough to fire it; one is
    /// always index 0, which is why the single-group fixtures above never did.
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
        // Keyed by ref so the comparison is order-independent: what must be
        // stable is the id each dep gets, not the order they were pushed in.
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

    /// Whole-package Starlark evaluation is the heaviest synchronous unit in a
    /// build and it shares one unbounded FIFO with sub-millisecond manifest
    /// reads. Fanned out without a cap it fills every thread of
    /// `hcore::blocking` with hundreds-of-milliseconds jobs, and the short work
    /// queued behind them — the pool is arrival-fair, so this is head-of-line
    /// latency rather than starvation.
    ///
    /// Asserted by holding every slot: an evaluation must wait for one, so it
    /// cannot be reaching the pool while the cap is exhausted.
    ///
    /// Note it borrows a process-wide semaphore, so it briefly delays any other
    /// test in this binary that evaluates a package.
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

    /// `LoadRegistry::claim` parks its blocking job on a condvar until the
    /// claim's holder — another evaluation, in another blocking job — finishes
    /// the file. Every holder must therefore be able to run, which requires
    /// strictly fewer concurrent evaluations than `hcore::blocking` run slots.
    /// The formulas live in different crates (`pkg_eval_slots` here,
    /// `concurrency_limit` in `hcore`), so pin the inequality; the
    /// `PKG_EVAL_SLOTS` initializer asserts it at runtime for non-test
    /// binaries.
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

    /// [`run_target_config`] for a BUILD file expected to fail: returns the full
    /// error chain, so a test can assert on the cause rather than the top frame.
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

    /// `resources` as a BUILD file writes it, through `target()`'s
    /// `starlark_to_rust` and into the SDK helper a driver's `parse` calls.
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
            // Rounded half up to the micro-CPU; below half a step is refused.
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
            (r#"{"cpu": 18446744073709551616}"#, Fails),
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
            // Memory, through the same parser `.hephconfig` uses.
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
            // The BUILD bridge refuses a few values before the parser sees
            // them; the expected message is named, since an eval traceback
            // quotes the source line and so always "mentions" `resources`.
            if let BridgeRefuses(want) = want {
                let msg = format!("{:#}", evaluated.expect_err("the bridge refuses it"));
                assert!(msg.contains(want), "{expr}: {msg}");
                continue;
            }
            let evaluated = evaluated.unwrap_or_else(|e| panic!("{expr}: BUILD eval: {e:#}"));
            // Then parsed in each pool's default unit, as the engine does at
            // link for a pool the config does not give another unit.
            let got = Resources::from_config(&evaluated.targets[0].config)
                .and_then(|r| r.parse(|p| Some(hcore::capacity::Unit::default_for(p))));
            match (&want, got) {
                // The parser's own error, which names the key it refused.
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
        // run_target_config runs in pkg "mypkg" — file("src/main.rs") should resolve
        // to "mypkg/src/main.rs".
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

    // The fs driver matches pattern and excludes against the same
    // workspace-root-relative paths, so a package-relative `exclude` must be
    // prefixed exactly like the pattern — left raw, `vendor/**` in `//mypkg`
    // matches `vendor/x.go` at the root and excludes nothing from the glob.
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

    // `**/…` keeps matching anywhere under the package: the prefixed
    // `mypkg/**/*.pb.go` still matches `mypkg/x.pb.go` (`**` spans zero
    // components), so the common idiom is unaffected.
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

    // `abs = True` governs both sides: neither pattern nor excludes are
    // prefixed, so a workspace-rooted exclude stays writable.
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

    // A `..` in an exclude escapes the workspace root exactly as it does in the
    // pattern, rather than being silently accepted and matching nothing.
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
        // lib dir exists but contains no file matching the patterns.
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

    /// `pkg` comes from an `Addr`'s package segment, which the address parser does
    /// not itself bound to the workspace root — a package like `"../secret"` reaches
    /// `Provider::get`/`list`/`probe` (and therefore `load_pkg`) unchecked. Without a
    /// boundary check here, `root.join(pkg)` would walk outside the workspace and
    /// parse whatever BUILD file lives there, the same class of escape `load()`
    /// resolution is guarded against elsewhere in this file.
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
        // load("//lib", ...) evaluates lib's BUILD under pkg "lib" — heph.core.pkg()
        // there returns "lib", not the caller's package.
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
            // Host CPU count is machine-dependent, so assert only the invariant:
            // it's a positive integer.
            Some(htvalue::Value::Int(i)) => assert!(*i >= 1, "num_cpu should be >= 1, got {i}"),
            other => panic!("expected num_cpu int, got {other:?}"),
        }
    }

    /// `json_encode` keeps a dict's insertion order and maps each Starlark
    /// type to its JSON form; `json_decode` of that string gives the value
    /// back, and reads a document's nesting, a repeated key (last wins) and an
    /// int past 64 bits, with an object's keys sorted.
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

    /// D14: each value is the host read the engine's default capacity comes
    /// from, and it lands in a target's `resources` as a declaration the SDK
    /// helper accepts (memory over 2^31 included).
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

    /// A custom pool has no host value: the error names the name asked for
    /// and the two that are valid, and a near-miss of a real one is refused
    /// rather than matched.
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

    /// Lay down `foo`, `foo/bar`, `other` packages (each a dir with a BUILD) and
    /// evaluate `heph.core.packages("//foo/...")` from `foo`.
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
        // `//foo/...` = the prefix `foo`: matches `foo` and `foo/bar`, not `other`
        // (nor the root package).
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
    /// every run: the list goes straight into the calling target's config and so
    /// into its **def hash**. The walk accumulates into a `HashSet` whose
    /// iteration order is reseeded per instance, so the sort in `PackageList` is
    /// the only thing between an unchanged tree and a definition that changes
    /// identity run to run.
    ///
    /// Asserted against the exact expected vector, not "is sorted": the point is
    /// that the order is *this* one — byte-lexicographic, the same one shipped
    /// today — so nobody's cache is invalidated by this change either.
    #[test]
    fn test_heph_core_packages_order_is_stable_across_runs() {
        let tmp = tempdir().unwrap();
        let root = tmp.path();
        // Enough packages that a `HashSet` happening to iterate in sorted order
        // is not an outcome worth worrying about (40! orderings).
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
            // A fresh provider per run means a fresh `HashSet` seed — which is
            // exactly what differs between two real runs over the same tree.
            let provider = make_provider(&tmp);
            let result = run_pkg_blocking(&provider, "w").expect("eval w");
            assert_eq!(packages_config(&result), expected, "run {run}");
        }
    }

    /// The package list is walked once and then frozen for the provider's
    /// lifetime. Two packages evaluated in the same run must observe the same
    /// set even if the tree changes in between (a codegen target writing into the
    /// workspace, say) — otherwise a target's def hash would depend on the order
    /// packages happened to be evaluated in, which under concurrent discovery is
    /// not even stable within one machine.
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
        // A fully bypassing walker, so what this test observes is the package
        // list's own freeze and not the walker's mtime-keyed listing cache.
        let provider = Provider {
            root: root.to_path_buf(),
            ..Provider::default()
        }
        .with_walker(Arc::new(CachedWalker::bypassing()));

        let first = packages_config(&run_pkg_blocking(&provider, "w/a").expect("eval w/a"));
        assert_eq!(first, vec!["w", "w/a", "w/b"]);

        // A package appearing mid-run must not change what a later evaluation
        // sees.
        let late = root.join("w/c");
        fs::create_dir_all(&late).unwrap();
        fs::write(late.join("BUILD"), "").unwrap();

        let second = packages_config(&run_pkg_blocking(&provider, "w/b").expect("eval w/b"));
        assert_eq!(second, first);
    }

    /// A target-level matcher (`label(...)`) can't be decided from a package path,
    /// so `heph.core.packages` errors rather than silently returning nothing.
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
        // A workspace root at `tmp/root`, with a secret file just outside it at
        // `tmp/secret.BUILD`. `../secret.BUILD` from the root package's directory
        // resolves (on disk) to that outside file — load() must refuse to follow
        // it rather than parsing whatever lives outside the workspace.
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
        // A trailing slash is meaningless for load() (unlike fs.glob's dir-vs-file
        // distinction) and must not survive into the filesystem path, or `stat` on a
        // path naming a real file fails with "not a directory".
        assert_eq!(
            resolve_load_target(root, "a", "./sub/").unwrap(),
            root.join("a/sub")
        );
    }

    #[test]
    fn resolve_load_target_contains_leading_slash_smuggling() {
        // `//` + a leading `/` in the remainder (e.g. `load("///etc/passwd")`) must not
        // let `Path::join` treat the joined path as absolute and discard the root.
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
        // Loading another package's BUILD file evaluates it; any target() calls
        // it makes register against THAT package, not the loader's package.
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

        // Lib was parsed via the load() and cached; re-querying lib should return
        // the targets defined there without re-eval.
        let lib_res = run_pkg_blocking(&provider, "lib").unwrap();
        assert_eq!(lib_res.targets.len(), 1);
        assert_eq!(lib_res.targets[0].name, "t_in_lib");
    }

    #[test]
    fn test_target_unsupported_kwarg_type_errors_instead_of_panicking() {
        // Passing a namespace value (e.g. the bare `heph.fs` provider namespace,
        // rather than calling one of its functions) as a target() kwarg used to
        // panic in starlark_to_rust, which aborts the whole LSP process instead
        // of reporting a BUILD-file error.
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
        // BUILD + a.txt; nested/ is a directory and must be filtered out.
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

    /// A "build-file plugin" function: called from a BUILD file, it declares a
    /// fully-configured `exec` target plus package provider-state, and returns the
    /// new target's address. This is the wrapper pattern a tool author ships instead
    /// of a cdylib.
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
        // The call's return value — the declared target's address — is usable by
        // the rest of the BUILD file.
        fs::write(
            pkg.join("BUILD"),
            r#"a = heph.codegen.rule(name = "gen_a")
target(name = "use", driver = "d", dep = a)"#,
        )
        .unwrap();

        let provider = provider_with_fn(&tmp_dir, "rule", Arc::new(CodegenFn));
        let result = run_pkg_blocking(&provider, "mypkg").unwrap();

        // The declared target lands in the calling package as if hand-written.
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

        // The declared provider_state lands in the package too.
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

    /// D3: what evaluation records of a declaring call ([`Evaluated`]): the
    /// digest of the very text evaluated, and whether the call's arguments
    /// are the target's options. A `target()` call's are, a plugin
    /// function's are its own.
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

    /// T16: two declarations of one address with diverging configs fail the
    /// package, wherever they are; identical ones collapse to the first (D19).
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

        // Identical, with config dicts built in different orders: one target,
        // the first occurrence keeping its position.
        let ok = run_declaring(
            "target(name = \"t\", driver = \"d\", m = {\"a\": 1, \"b\": [2.5]}, n = 1)\ntarget(name = \"u\", driver = \"d\")\ntarget(n = 1, driver = \"d\", name = \"t\", m = {\"b\": [2.5], \"a\": 1})\n",
            none,
        )
        .expect("identical declarations collapse");
        let names: Vec<&str> = ok.targets.iter().map(|t| t.name.as_str()).collect();
        assert_eq!(names, ["t", "u"]);
        // ...and with deps, tools, env, labels and approval.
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

        // -0.0 and 0.0 diverge; so do an omitted driver and an explicit one.
        let e = err(
            "target(name = \"t\", driver = \"d\", f = 0.0)\ntarget(name = \"t\", driver = \"d\", f = -0.0)\n",
        );
        assert!(e.contains("They differ in config.f."), "{e}");
        let e = err("target(name = \"t\")\ntarget(name = \"t\", driver = \"exec\")\n");
        assert!(e.contains("They differ in driver."), "{e}");

        // A plugin function and a `target()` declaring one address.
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
        // ...and identical ones collapse.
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

    /// A plugin function returning an empty target name must fail loudly, mirroring
    /// the `target()` builtin's own guard — a wrapper bug must not emit a nameless
    /// target.
    #[test]
    fn test_provider_function_empty_target_name_errors() {
        let chain = declaring_err(|| declared(vec![exec_target("")], vec![]));
        assert!(chain.contains("heph.codegen.rule"), "{chain}");
        assert!(chain.contains("name cannot be empty"), "{chain}");
    }

    /// A declared target is held to the same label grammar as `target()`: a
    /// label no `label(...)` query can name must not slip in through a plugin.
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

    /// A key `target()` consumes itself can't be smuggled in as a driver option.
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

    /// Two declarations of one name would silently shadow each other (`get`
    /// takes the first); fail at the call instead.
    #[test]
    fn test_provider_function_duplicate_declared_target_errors() {
        let chain = declaring_err(|| declared(vec![exec_target("x"), exec_target("x")], vec![]));
        assert!(
            chain.contains("declared target \"x\" more than once"),
            "{chain}"
        );
    }

    /// Two states for one provider are read last-wins, so a function's
    /// iteration order would decide how the package is configured — tests on in
    /// one run and off in the next, each hashing as if intended.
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

    /// Package order reaches downstream def hashes, so it must not depend on how
    /// the function happened to order its declarations (a `HashMap` walk, say).
    /// The call's targets still land at the call site relative to hand-written
    /// ones.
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
    /// hashed, ids are deterministic. A typed sandbox would have let a plugin
    /// declare an unhashed transitive dep — a stale cache hit for every consumer.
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

    /// A plugin function's declared **named** parameters must actually be
    /// callable.
    ///
    /// They were not: the dispatch began with Starlark's `no_named_args()`, which
    /// rejects every keyword argument before the function's own signature is
    /// consulted — so `heph.go.gocache_addr(goos = "linux")` and every
    /// `heph.auth.*` constructor failed with a Starlark-level "extra named
    /// parameter" naming nothing useful, and a `FnSignature`'s `named` list was
    /// unreachable surface.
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

    /// …and an *undeclared* keyword is still rejected — now by the function's own
    /// signature, which can name what it does accept, rather than by Starlark
    /// before it ever looked.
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

        // make_provider wires only the `fs` namespace, so `heph.nope` is undefined.
        let provider = make_provider(&tmp_dir);
        let err = run_pkg_blocking(&provider, "mypkg").unwrap_err();
        let chain = format!("{err:#}");
        assert!(
            chain.contains("nope"),
            "expected error to name `nope`: {chain}"
        );
    }

    /// Evaluate a BUILD whose `target` reads `expr`, returning the eval error chain.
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
        // Two positionals for a one-arg function.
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
        // `join` is variadic over strings; a non-string element is rejected.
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

    /// `transitive`'s schema is what `sandbox_from` takes, shape for shape: the
    /// LSP must not flag a valid sandbox, and must flag the key it refuses.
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

    /// `approval`'s schema takes the bare-string `notice` `approval_from` does.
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

    /// `target(name = "t", driver = "d", retry = <value>)`'s parsed policy.
    fn parsed_retry(value: &str) -> anyhow::Result<Option<hplugin::provider::RetrySpec>> {
        let build = format!("target(name = \"t\", driver = \"d\", retry = {value})\n");
        let ok = run_declaring(&build, no_declarations)?;
        let t = ok.target("t").context("no target t")?;
        if t.config.contains_key("retry") {
            anyhow::bail!("`retry` is the target's, never driver config");
        }
        Ok(t.retry.clone())
    }

    /// The error `retry = <value>` fails with.
    fn retry_err(value: &str) -> String {
        format!(
            "{:#}",
            parsed_retry(value).expect_err(&format!("retry = {value} is refused"))
        )
    }

    /// D6: each accepted shape, as the policy it declares. A map that leaves
    /// out `enabled` leaves it to resolution (on); `{}` is on with every field
    /// inherited; `None` is no declaration at all.
    #[test]
    fn retry_accepts_true_false_int_and_map() {
        use hplugin::provider::{RetryBackoff, RetrySpec};
        assert_eq!(parsed_retry("True").expect("True"), Some(RetrySpec::on()));
        assert_eq!(
            parsed_retry("False").expect("False"),
            Some(RetrySpec::off())
        );
        assert_eq!(parsed_retry("5").expect("5"), Some(RetrySpec::retries(5)));
        assert_eq!(parsed_retry("0").expect("0"), Some(RetrySpec::retries(0)));
        assert_eq!(
            parsed_retry("100").expect("100"),
            Some(RetrySpec::retries(100))
        );
        assert_eq!(parsed_retry("None").expect("None"), None);
        assert_eq!(parsed_retry("{}").expect("{}"), Some(RetrySpec::default()));
        assert_eq!(
            parsed_retry(
                r#"{"enabled": False, "max_retries": 3, "backoff": {"initial": "1s", "max": "1m", "multiplier": 2}}"#
            )
            .expect("full map"),
            Some(RetrySpec {
                enabled: Some(false),
                max_retries: Some(3),
                backoff: RetryBackoff {
                    initial_ms: Some(1000),
                    max_ms: Some(60_000),
                    multiplier: Some(2.0),
                },
            })
        );
        // A zero initial wait; a bare number is seconds, as for `timeout`; a
        // float multiplier.
        let spec = parsed_retry(r#"{"backoff": {"initial": 0, "max": 90, "multiplier": 1.5}}"#)
            .expect("numbers")
            .expect("declared");
        assert_eq!(spec.enabled, None, "a map leaves `enabled` to resolution");
        assert_eq!(spec.backoff.initial_ms, Some(0));
        assert_eq!(spec.backoff.max_ms, Some(90_000));
        assert_eq!(
            spec.backoff.multiplier.map(f64::to_bits),
            Some(1.5f64.to_bits())
        );
        // Absent: no declaration.
        let ok = run_declaring("target(name = \"t\", driver = \"d\")\n", no_declarations)
            .expect("evaluates");
        assert_eq!(ok.target("t").expect("t").retry, None);
    }

    /// D1's driver defaults are 500ms: a BUILD file writes the same in `ms`,
    /// alone or in a compound, and `initial <= max` compares milliseconds.
    #[test]
    fn retry_backoff_takes_milliseconds() {
        let spec = parsed_retry(r#"{"backoff": {"initial": "500ms", "max": "1s500ms"}}"#)
            .expect("ms")
            .expect("declared");
        assert_eq!(spec.backoff.initial_ms, Some(500));
        assert_eq!(spec.backoff.max_ms, Some(1_500));
        let e = retry_err(r#"{"backoff": {"initial": "1500ms", "max": "1s"}}"#);
        assert!(
            e.contains("`backoff.initial` (1500ms) must not be longer than `backoff.max` (1000ms)"),
            "{e}"
        );
    }

    /// A value of the wrong type is refused with the shapes `retry` takes.
    #[test]
    fn retry_wrong_type_lists_the_shapes() {
        for (value, kind) in [
            ("\"yes\"", "a string"),
            ("[1]", "a list"),
            ("1.5", "a float"),
        ] {
            let e = retry_err(value);
            assert!(
                e.contains(&format!(
                    "retry must be True, False, an int, or a map {{enabled, max_retries, \
                     backoff}}, got {kind}"
                )),
                "{value}: {e}"
            );
        }
        let e = retry_err(r#"{"enabled": 1}"#);
        assert!(
            e.contains("`enabled` must be True or False, got an int"),
            "{e}"
        );
        let e = retry_err(r#"{"max_retries": "3"}"#);
        assert!(
            e.contains("`max_retries` must be an int, got a string"),
            "{e}"
        );
        let e = retry_err(r#"{"backoff": "1s"}"#);
        assert!(e.contains("`backoff` must be a map"), "{e}");
        let e = retry_err(r#"{"backoff": {"multiplier": "2"}}"#);
        assert!(e.contains("`backoff.multiplier` must be a number"), "{e}");
    }

    /// An unknown key is refused by name, in the map and in its `backoff`,
    /// with the near name it was probably meant to be.
    #[test]
    fn retry_unknown_key_is_named() {
        let e = retry_err(r#"{"max_retry": 3}"#);
        assert!(e.contains("retry: unknown option `max_retry`"), "{e}");
        let e = retry_err(r#"{"backoff": {"inital": "1s"}}"#);
        assert!(e.contains("retry backoff: unknown option `inital`"), "{e}");
    }

    /// `on_log` belongs to exec, as `retry_on_log`: the refusal says where.
    #[test]
    fn retry_on_log_redirects_to_retry_on_log() {
        let e = retry_err(r#"{"on_log": ["timeout"]}"#);
        assert!(
            e.contains("write `retry_on_log = [...]` on this exec/bash target"),
            "{e}"
        );
    }

    /// At most 100 retries (user), and never a negative count.
    #[test]
    fn retry_max_retries_101_refused() {
        for value in ["101", r#"{"max_retries": 101}"#, "2147483647"] {
            let e = retry_err(value);
            assert!(
                e.contains("`max_retries` must be at most 100"),
                "{value}: {e}"
            );
        }
        let e = retry_err("-1");
        assert!(e.contains("`max_retries` must not be negative"), "{e}");
    }

    /// `initial` may not be longer than `max`; equal is fine.
    #[test]
    fn retry_initial_over_max_refused() {
        let e = retry_err(r#"{"backoff": {"initial": "1m", "max": "30s"}}"#);
        assert!(
            e.contains(
                "`backoff.initial` (60000ms) must not be longer than `backoff.max` (30000ms)"
            ),
            "{e}"
        );
        parsed_retry(r#"{"backoff": {"initial": "30s", "max": "30s"}}"#).expect("equal");
    }

    /// The multiplier is finite and at least 1; exactly 1 is a constant wait.
    #[test]
    fn retry_multiplier_must_be_finite_and_at_least_one() {
        for value in ["float(\"inf\")", "float(\"nan\")", "0.5", "0"] {
            let e = retry_err(&format!(r#"{{"backoff": {{"multiplier": {value}}}}}"#));
            assert!(
                e.contains("`backoff.multiplier` must be a finite number of at least 1"),
                "{value}: {e}"
            );
        }
        parsed_retry(r#"{"backoff": {"multiplier": 1}}"#).expect("1");
    }

    /// Durations take `timeout`'s grammar: anything it refuses, `retry`
    /// refuses, naming the key.
    #[test]
    fn retry_bad_duration_refused() {
        for (value, want) in [
            (
                r#"{"backoff": {"initial": "1.5s"}}"#,
                "`backoff.initial` \"1.5s\"",
            ),
            (r#"{"backoff": {"max": "5y"}}"#, "`backoff.max` \"5y\""),
            (r#"{"backoff": {"max": ""}}"#, "`backoff.max` \"\""),
            (
                r#"{"backoff": {"initial": -1}}"#,
                "`backoff.initial` must not be negative",
            ),
            (
                r#"{"backoff": {"initial": [1]}}"#,
                "`backoff.initial` must be a duration",
            ),
        ] {
            let e = retry_err(value);
            assert!(e.contains(want), "{value}: {e}");
        }
    }

    /// Whole milliseconds: a remainder is dropped, but a non-zero wait under
    /// 1ms is refused rather than read as no wait. `parse_duration`'s finest
    /// unit is `ms`, so it cannot produce one; the conversion holds anyway.
    #[test]
    fn retry_duration_under_a_millisecond_refused() {
        use std::time::Duration;
        assert_eq!(duration_whole_ms(Duration::ZERO).expect("zero"), 0);
        assert_eq!(
            duration_whole_ms(Duration::from_micros(1500)).expect("1.5ms"),
            1
        );
        assert_eq!(duration_whole_ms(Duration::from_secs(2)).expect("2s"), 2000);
        let e = format!(
            "{:#}",
            duration_whole_ms(Duration::from_micros(500)).unwrap_err()
        );
        assert!(e.contains("under 1ms"), "{e}");
    }

    /// `retry`'s schema, for the editor, takes what `retry_from` takes and
    /// flags the unknown key it refuses.
    #[test]
    fn retry_schema_matches_what_retry_from_accepts() {
        use htvalue::Value;
        let ty = base_field_ty("retry");
        let m = |pairs: Vec<(&str, Value)>| {
            Value::Map(pairs.into_iter().map(|(k, v)| (k.to_string(), v)).collect())
        };
        let accepted = [
            Value::Bool(true),
            Value::Int(3),
            m(vec![]),
            m(vec![
                ("enabled", Value::Bool(true)),
                ("max_retries", Value::Int(2)),
                (
                    "backoff",
                    m(vec![
                        ("initial", Value::String("1s".to_string())),
                        ("max", Value::Int(30)),
                        ("multiplier", Value::Int(2)),
                    ]),
                ),
            ]),
            m(vec![(
                "backoff",
                m(vec![("multiplier", Value::Float(1.5))]),
            )]),
        ];
        for v in accepted {
            retry_from(v.clone()).unwrap_or_else(|e| panic!("{v:?}: {e:#}"));
            assert!(
                ty.matches(&v),
                "{v:?} parses but {} refuses it",
                ty.render()
            );
        }
        for refused in [
            m(vec![("max_retry", Value::Int(1))]),
            m(vec![("backoff", m(vec![("inital", Value::Int(1))]))]),
            Value::String("yes".to_string()),
        ] {
            retry_from(refused.clone()).expect_err("refused");
            assert!(!ty.matches(&refused), "{refused:?}");
        }
    }

    /// A plugin function's declared target carries its `retry` into the
    /// package, as `target(retry = …)` does.
    #[test]
    fn declared_retry_is_carried() {
        let ok = run_declaring("heph.codegen.rule(name = \"x\")\n", || {
            declared(
                vec![DeclaredTarget {
                    retry: Some(hplugin::provider::RetrySpec::retries(2)),
                    ..exec_target("x")
                }],
                vec![],
            )
        })
        .expect("evaluates");
        assert_eq!(
            ok.target("x").expect("x").retry,
            Some(hplugin::provider::RetrySpec::retries(2))
        );
    }

    /// `retry` is a field of the declaration: a plugin function cannot pass
    /// it as a driver option, and its policy goes through `target()`'s check.
    #[test]
    fn declared_retry_in_config_is_refused() {
        let chain = declaring_err(|| {
            let mut t = exec_target("x");
            t.config
                .insert("retry".to_string(), htvalue::Value::Bool(true));
            declared(vec![t], vec![])
        });
        assert!(
            chain.contains("`retry` is a field of the declaration, not a driver option"),
            "{chain}"
        );
        let chain = declaring_err(|| {
            declared(
                vec![DeclaredTarget {
                    retry: Some(hplugin::provider::RetrySpec::retries(101)),
                    ..exec_target("x")
                }],
                vec![],
            )
        });
        assert!(
            chain.contains("`max_retries` must be at most 100"),
            "{chain}"
        );
        assert!(chain.contains("\"x\""), "names the target: {chain}");
    }

    /// Two declarations of one name that differ only in `retry` diverge, and
    /// the error names `retry`, a `target()` call against a plugin
    /// function's declaration too; identical policies collapse.
    #[test]
    fn declared_retry_diverging_duplicate_names_retry() {
        let err = |build: &str, f: fn() -> FnOutcome| {
            format!("{:#}", run_declaring(build, f).unwrap_err())
        };
        for (a, b) in [
            ("retry = True", "retry = 2"),
            ("retry = True", ""),
            ("retry = {\"max_retries\": 2}", "retry = 2"),
            (
                "retry = {\"backoff\": {\"multiplier\": 2}}",
                "retry = {\"backoff\": {\"multiplier\": 3}}",
            ),
        ] {
            let e = err(
                &format!(
                    "target(name = \"t\", driver = \"d\", {a})\ntarget(name = \"t\", driver = \"d\", {b})\n"
                ),
                no_declarations,
            );
            assert!(
                e.contains("They differ in retry. If both"),
                "{a} vs {b}: {e}"
            );
        }
        let e = err(
            "target(name = \"x\", driver = \"exec\", retry = True)\nheph.codegen.rule(name = \"x\")\n",
            || declared(vec![exec_target("x")], vec![]),
        );
        assert!(e.contains("They differ in retry. If both"), "{e}");
        let ok = run_declaring(
            "target(name = \"t\", driver = \"d\", retry = {\"backoff\": {\"multiplier\": 2}})\n\
             target(name = \"t\", driver = \"d\", retry = {\"backoff\": {\"multiplier\": 2.0}})\n",
            no_declarations,
        )
        .expect("the same policy collapses");
        assert_eq!(ok.targets.len(), 1);
    }

    /// The four metadata keywords become the target's checked `meta`, and
    /// none of them reaches its driver config (I1).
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
        // Normalized with a warning, never refused (D21).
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

        // `None` is each keyword left out, as for `labels`.
        let ok = run_declaring(
            "target(name = \"t\", driver = \"d\", doc = None, params = None, attach = None, endpoints = None)\n",
            no_declarations,
        )
        .expect("evaluates");
        assert!(ok.target("t").expect("t").meta.is_none());
        // An empty doc is none.
        let ok = run_declaring(
            "target(name = \"t\", driver = \"d\", doc = \"  \\n \")\n",
            no_declarations,
        )
        .expect("evaluates");
        assert!(ok.target("t").expect("t").meta.is_none());
    }

    /// `endpoint_has_no_dial` (ED20): `heph.core.endpoint` takes `protocol`,
    /// `port` and `program` only; `dial` is an unknown argument.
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

    /// `endpoint_builder_typed`, the evaluation half: `endpoints = {}` is
    /// none declared, as `params = {}` is; a bool or a string port is refused
    /// by the builder's `port: int` before any check.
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

    /// Each keyword and builder refuses what the one check refuses, with an
    /// error naming the target.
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

    /// `${param:…}` in `labels` is refused with its own message (not the label
    /// grammar's), and in `transitive` only in a target that declares params.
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
        // No params: never walked, so bash's `${param:offset}` survives.
        run_declaring(
            "target(name = \"t\", driver = \"d\", transitive = {\"env\": {\"A\": \"${param:1}\"}})\n",
            no_declarations,
        )
        .expect("a target without params keeps its text");
    }

    /// A plugin function's declaration goes through the same check as a
    /// `target()` call (I11), and may not pass the keywords as driver config.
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
