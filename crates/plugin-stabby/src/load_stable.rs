//! Host side of the native (mux-free) stable transport: wrap a loaded plugin's
//! [`DynProvider`] / [`DynManagedDriver`] as `hplugin::Provider` /
//! `hdriver_support::ManagedDriver`, so the engine drives them through its normal
//! traits. Each cold method is a direct stabby call; `get` passes the engine's
//! executor across natively (`HostExecutor`) so callbacks are direct.

use crate::abi::{
    CREATE_SYMBOL, CreateFn, DynExecutor, DynHook, DynItemStream, DynManagedDriver,
    DynPluginFunctions, DynProvider, NamedDriver, NamedFunction, SET_LOG_FILTER_SYMBOL,
    SET_LOG_SINK_SYMBOL, SET_RUNNER_HOST_SYMBOL, SET_SUPERVISOR_SYMBOL, SetLogFilterFn,
    SetLogSinkFn, SetRunnerHostFn, SetSupervisorFn, StableCancelDyn, StableHookDyn,
    StableItemStreamDyn, StableManagedDriverDyn, StableMetaDyn, StablePluginFunctionsDyn,
    StableProviderDyn,
};
use crate::host::HostExecutor;
use crate::library::Hold;
use crate::seam::{encode_svec, item_stream};
use async_trait::async_trait;
use futures::future::BoxFuture;
use hcore::hasync::Cancellable;
use hdriver_support::driver_managed::{
    ManagedDriver, ManagedRunInput, ManagedRunRequest, ManagedRunResponse,
};
use hmodel::htpkg::PkgBuf;
use hplugin::diagnostic::Stage;
use hplugin::driver::{
    ApplyTransitiveRequest, ApplyTransitiveResponse, ConfigRequest as DriverConfigRequest,
    ConfigResponse as DriverConfigResponse, DriverSchema, ParseRequest, ParseResponse, RunStdio,
    inputartifact,
};
use hplugin::function::{FnArgs, FnCallContext, FnOutcome, FunctionSlot, PluginFn, PluginFnDef};
use hplugin::hook::Hook;
use hplugin::provider::{
    ConfigRequest, ConfigResponse, GetError, GetRequest, GetResponse, ListPackageResponse,
    ListPackagesRequest, ListRequest, ListResponse, ProbeRequest, ProbeResponse, Provider,
    StateSchema,
};
use plugin_abi::convert_stabby::{required, required_msg};
use plugin_abi::pb::frame::Body;
use plugin_abi::{convert_stabby, pb};
use stabby::vec::Vec as SVec;
use std::sync::Arc;

/// Wrap the engine executor for the seam, choosing the spawn mode explicitly.
///
/// Production always reaches this on the engine runtime (these methods are
/// engine-driven futures), so callback bodies spawn there. The `Err` arm is
/// the in-process test harnesses (`futures::executor`-driven, no tokio
/// runtime): there the *caller* is the driver of every future involved, so
/// inline execution on the polling thread is exactly right — and there is no
/// host reactor a callback body could touch. The fork is explicit here, at
/// the one layer that serves both, rather than a silent probe inside `wrap`.
fn wrap_executor(exec: &Arc<dyn hplugin::provider::ProviderExecutor>) -> DynExecutor {
    match tokio::runtime::Handle::try_current() {
        Ok(handle) => HostExecutor::wrap(Arc::clone(exec), handle),
        Err(_) => HostExecutor::wrap_inline(Arc::clone(exec)),
    }
}

/// A loaded plugin's host-side handles.
pub struct LoadedComponents {
    pub provider: Option<StableRemoteProvider>,
    pub drivers: Vec<(String, StableRemoteManagedDriver)>,
    /// The plugin's BUILD-file functions, metadata decoded, each calling through
    /// the plugin's one functions handle.
    pub functions: Vec<PluginFnDef>,
    pub hooks: Vec<(String, StableRemoteHook)>,
    /// Exec runners the plugin implements, ready to register beside the
    /// builtins. Empty for a plugin that only names one in its `runner.json`.
    pub runners: Vec<std::sync::Arc<dyn hexecrunner::registry::ExecRunner>>,
    /// Credential presenters, each with the declaration it reported at load.
    pub presenters: Vec<std::sync::Arc<dyn hplugin::credential::CredentialPresenter>>,
    /// What the plugin declares about credentials as a whole.
    pub credential_decl: hplugin::credential::PluginCredentialDecl,
    /// Credential source kinds.
    pub sources: Vec<std::sync::Arc<dyn hplugin::credential::source::CredentialSource>>,
    /// Remote cache backend kinds, each with the declaration it reported at
    /// load.
    pub cache_backends: Vec<std::sync::Arc<dyn hplugin::cache_backend::CacheBackendFactory>>,
    /// Keeps the processes the plugin starts alive, shared with its
    /// [`hooks`](Self::hooks): the last one dropped ends them. `None` for a
    /// library that takes no supervisor, and so has no way to report a
    /// process.
    pub hold: Option<Arc<Hold>>,
    /// The plugin ABI version the library exports (`heph_plugin_abi_semver`),
    /// accepted by [`check_plugin_abi`]: what a release manifest's
    /// `core.native` `requires` states.
    pub abi: String,
}

/// The text a create entry that fails stabby's structural check gets: the
/// plugin was built against a different `PluginComponents` / `CreateFn` layout,
/// which is what an ABI break changes. The version check ([`check_plugin_abi`])
/// runs first; this catches a plugin whose reported version is accepted but
/// whose layout still differs.
pub fn abi_mismatch_hint(path: &std::path::Path) -> String {
    abi_refusal(path, format_args!("host {}", plugin_abi::ABI_SEMVER))
}

/// The one shape every ABI refusal takes, so a user learns the same fix
/// whichever check caught the plugin.
fn abi_refusal(path: &std::path::Path, detail: std::fmt::Arguments<'_>) -> String {
    format!(
        "plugin {} was built against a different heph ABI ({detail}); rebuild it against \
         this heph, or reinstall plugins from the same release as this heph",
        path.display(),
    )
}

/// The ABI version this plugin exported, or `None` when it exports none.
///
/// Called before anything else in the plugin: the symbol is a plain C function
/// precisely so that reading it trusts no stabby layout.
fn plugin_abi_version(lib: &libloading::Library) -> Option<String> {
    use crate::abi::{ABI_SEMVER_SYMBOL, AbiSemverFn};
    // SAFETY: `ABI_SEMVER_SYMBOL`'s type is fixed by contract (never renamed or
    // retyped, see `abi.rs`): `unsafe extern "C" fn() -> *const c_char`.
    let entry = unsafe { lib.get::<AbiSemverFn>(ABI_SEMVER_SYMBOL) }.ok()?;
    // SAFETY: the entry takes no arguments and returns a pointer to a
    // `'static` string, by the same contract.
    let ptr = unsafe { entry() };
    if ptr.is_null() {
        return Some(String::new());
    }
    // SAFETY: non-null, and NUL-terminated and `'static` by contract; copied out
    // before anything else runs.
    let reported = unsafe { std::ffi::CStr::from_ptr(ptr) };
    Some(reported.to_string_lossy().into_owned())
}

/// The plugin ABI versions this host loads: `^MIN_PLUGIN_ABI`. Pre-1.0 that is
/// one minor's lane (`^0.28.0` = `>=0.28.0, <0.29.0`): a patch is additive, so
/// a plugin a few patches newer or older than the host loads; a minor is a
/// break, which raises `MIN_PLUGIN_ABI` to the new `x.y.0`.
pub fn accepted_plugin_abi() -> anyhow::Result<semver::VersionReq> {
    use anyhow::Context as _;
    semver::VersionReq::parse(&format!("^{}", plugin_abi::MIN_PLUGIN_ABI))
        .context("parsing MIN_PLUGIN_ABI")
}

/// Refuse a plugin whose reported ABI version (`None`: it reports none, so it
/// predates 0.17.0, when the version started being read) does not match
/// [`accepted_plugin_abi`]. Versions compare as semver, never as strings.
///
/// A plugin from a later minor is refused like an older one: this host cannot
/// know what that break changed.
pub fn check_plugin_abi(path: &std::path::Path, reported: Option<&str>) -> anyhow::Result<()> {
    use anyhow::Context as _;
    use semver::Version;
    let host = Version::parse(plugin_abi::ABI_SEMVER).context("parsing the host's ABI_SEMVER")?;
    let req = accepted_plugin_abi()?;
    let accepts = format!("host {host}, which loads {req}");
    let Some(reported) = reported else {
        anyhow::bail!(abi_refusal(
            path,
            format_args!("it reports no ABI version, so it predates 0.17.0; {accepts}")
        ));
    };
    let plugin = match Version::parse(reported) {
        Ok(v) => v,
        Err(_) => anyhow::bail!(abi_refusal(
            path,
            format_args!("it reports ABI version {reported:?}, which is not a version; {accepts}")
        )),
    };
    if req.matches(&plugin) {
        return Ok(());
    }
    if plugin > host {
        anyhow::bail!(abi_refusal(
            path,
            format_args!("plugin {plugin}, newer than this heph, which is unsupported; {accepts}")
        ));
    }
    anyhow::bail!(abi_refusal(
        path,
        format_args!("plugin {plugin}; {accepts}")
    ))
}

/// Hand a plugin the host's supervisor client, which [`load`] started, through
/// its `set_supervisor` entry point.
///
/// Returns the hold that keeps what the library starts from here on alive.
fn hand_supervisor(set_supervisor: SetSupervisorFn) -> Arc<Hold> {
    // The entry's own address is one in the library's image.
    let hold = Hold::on(set_supervisor as *const () as usize);
    set_supervisor(hold.supervisor());
    Arc::new(hold)
}

/// An optional entry point. `None`, silently, when the plugin does not export
/// `symbol` (an SDK that predates it); `None` with a `warn!` when it exports one
/// whose stabby type report does not match ours — a skewed plugin, whose
/// capability would otherwise just vanish without a word.
fn optional_entry<'l, T: stabby::IStable>(
    lib: &'l libloading::Library,
    symbol: &[u8],
    path: &std::path::Path,
) -> Option<stabby::libloading::Symbol<'l, T>> {
    use stabby::libloading::StabbyLibrary;
    // SAFETY: only probes that the symbol exists; nothing is called through
    // this pointer type.
    if unsafe { lib.get::<*const ()>(symbol) }.is_err() {
        return None;
    }
    // SAFETY: get_stabbied checks the symbol's stabby type report against `T`
    // before returning it.
    match unsafe { lib.get_stabbied::<T>(symbol) } {
        Ok(entry) => Some(entry),
        Err(e) => {
            tracing::warn!(
                plugin = %path.display(),
                symbol = %String::from_utf8_lossy(symbol),
                error = %e,
                "plugin exports this entry point with a type that does not match this heph; \
                 skipping it. Rebuild the plugin against the same heph release"
            );
            None
        }
    }
}

/// A plugin's exported drivers as host-side drivers, each under the local name
/// it was exported with — the name the engine registers it by (prefixed with
/// the plugin's). The plugin-side driver's own `config()` is never asked. Fails
/// on a driver whose schema does not decode.
pub fn decode_drivers(
    drivers: impl IntoIterator<Item = NamedDriver>,
) -> anyhow::Result<Vec<(String, StableRemoteManagedDriver)>> {
    drivers
        .into_iter()
        .map(|nd| {
            let name = nd.name.to_string();
            let driver = StableRemoteManagedDriver::new(nd.driver, name.clone())?;
            Ok((name, driver))
        })
        .collect()
}

/// Decode a plugin's exported function metadata into host-side defs, each
/// calling through `handle`. Fails — naming the plugin and the function — on
/// undecodable metadata, a missing signature, a name that disagrees with its
/// metadata, or functions without a handle: a dropped function would surface
/// later as a confusing "no function" in some BUILD file.
pub fn decode_functions(
    plugin: &str,
    functions: Vec<NamedFunction>,
    handle: Option<DynPluginFunctions>,
) -> anyhow::Result<Vec<PluginFnDef>> {
    use anyhow::Context;
    if functions.is_empty() {
        return Ok(Vec::new());
    }
    let handle = Arc::new(handle.ok_or_else(|| {
        anyhow::anyhow!(
            "plugin {plugin:?} exports {} function(s) but no function handle to call them through",
            functions.len()
        )
    })?);
    functions
        .into_iter()
        .map(|nf| {
            let name = nf.name.to_string();
            let def = plugin_abi::decode::<pb::FunctionDef>(&nf.meta[..])
                .with_context(|| format!("decoding the metadata of function {plugin}.{name}"))?;
            let def_name = required(def.name, "FunctionDef.name")
                .with_context(|| format!("function {plugin}.{name}"))?;
            if def_name != name {
                anyhow::bail!(
                    "plugin {plugin:?} exports function {name:?} whose metadata names {def_name:?}"
                );
            }
            let signature = required_msg(def.signature, "FunctionDef.signature")
                .and_then(convert_stabby::fn_signature_from_pb)
                .with_context(|| format!("the signature of function {plugin}.{name}"))?;
            Ok(PluginFnDef {
                signature,
                doc: def.doc.unwrap_or_default(),
                func: Arc::new(StableRemoteFn {
                    handle: Arc::clone(&handle),
                    name: name.clone(),
                    plugin: plugin.to_owned(),
                }),
                name,
            })
        })
        .collect::<anyhow::Result<Vec<_>>>()
        .with_context(|| format!("loading the functions of plugin {plugin:?}"))
}

/// Load a plugin cdylib and construct the host-side handles. The library's ABI is
/// verified against ours via stabby's type reports (`get_stabbied`); a mismatch
/// (different stabby version, or drifted boundary types) is a hard error, reported
/// with [`abi_mismatch_hint`]. The `Library` is intentionally leaked: the returned
/// trait objects' vtables live in the dylib's code, which must stay mapped for
/// the process lifetime.
///
/// `cfg` is what the plugin's create entry receives. Its `name` is the plugin's
/// name, from its manifest: its provider and functions are named after it; the
/// binary reports no name.
///
/// `runtime` is the engine's: host-side bodies the plugin calls into (the
/// runner host's `prepare`, the function registry's `call_registered`) are
/// spawned there. It is passed rather than probed because `load` runs on rayon
/// workers, where `Handle::try_current()` always fails — a probe would silently
/// hand every production plugin the inline, runtime-less handle meant for test
/// harnesses.
///
/// `functions` is the loading engine's function slot. The plugin's create entry
/// gets a registry handle resolving through it — this instance's own, so two
/// engines in one process never see each other's functions.
///
/// `assets` answers the plugin's `ctx.asset` calls through that same handle:
/// `None` for a library loaded with no manifest, whose every `asset` call
/// fails saying so.
pub fn load(
    path: &std::path::Path,
    cfg: &convert_stabby::CreateConfig,
    runtime: tokio::runtime::Handle,
    functions: Arc<FunctionSlot>,
    assets: Option<Arc<dyn hplugin_runtime::assets::HostAssets>>,
) -> anyhow::Result<LoadedComponents> {
    use crate::abi::PluginComponents;
    use anyhow::Context;
    use stabby::libloading::StabbyLibrary;

    let name = cfg.name.as_str();
    // The create config crosses as protobuf bytes so its fields are additive;
    // the options ride it as structured values (no nested encode).
    let cfg = encode_svec(&convert_stabby::create_config_to_pb(cfg));

    // The host starts its supervisor lazily, before its own first child. A
    // library runs code from the moment it is opened, and what that starts is
    // reported only once it exists, so the start cannot wait for the report.
    hproc::process_supervisor::ensure_started()
        .context("starting the process supervisor for a plugin")?;

    // SAFETY: loading a plugin dylib runs its initializers; the path is operator-
    // controlled config. The ABI of what we call is checked below via get_stabbied.
    let lib = unsafe { libloading::Library::new(path) }
        .with_context(|| format!("dlopen plugin {}", path.display()))?;

    // The plugin's ABI version, before anything else in it is called: a plugin
    // from another ABI is refused here, once, rather than failing each call
    // with whatever the skew happens to break (a wire-only break passes
    // stabby's structural check below).
    let reported_abi = plugin_abi_version(&lib);
    check_plugin_abi(path, reported_abi.as_deref())?;

    // From before `create`, which may start processes: a load that fails after
    // this ends them by dropping it.
    let mut hold = None;
    // Scope the symbol borrow so the library can be leaked after the call.
    let comps: PluginComponents = {
        // Install the host log sink and supervisor *before* `create` runs: `create`
        // is exactly where plugin construction can fail, and a `tracing::error!`
        // logged during that failure needs a subscriber already installed or it is
        // silently dropped — right before the ABI seam turns any panic into a
        // non-unwinding abort with no diagnostic at all. Optional: a plugin built
        // against an older SDK simply won't export these symbols; that is not an
        // error — but one exported with a mismatched type is warned about.
        if let Some(set_sink) = optional_entry::<SetLogSinkFn>(&lib, SET_LOG_SINK_SYMBOL, path) {
            set_sink(crate::host::HostLogSink::wrap());
        }
        // Then the host's log filter, so the plugin drops what the host would
        // discard instead of forwarding every event. Same older-SDK tolerance; a
        // plugin without it, or a host that set no filter, forwards everything.
        let set_filter = optional_entry::<SetLogFilterFn>(&lib, SET_LOG_FILTER_SYMBOL, path);
        if let (Some(set_filter), Some(filter)) =
            (set_filter, hplugin_runtime::logs::plugin_log_filter())
        {
            // The new interface's message has the old one's fields and numbers.
            let bytes = buffa::Message::encode_to_vec(&filter);
            set_filter(stabby::vec::Vec::from(bytes.as_slice()));
        }
        // Hand the plugin the host's supervisor client. The plugin's own copy of
        // the `proc` crate has an uninitialised tracker (statics are not shared
        // across the dylib boundary), so without this every child it spawns goes
        // unregistered — no reaping on a hard kill of the host, and a warning per
        // spawn. Same older-SDK tolerance as the log sink.
        if let Some(set_supervisor) =
            optional_entry::<SetSupervisorFn>(&lib, SET_SUPERVISOR_SYMBOL, path)
        {
            hold = Some(hand_supervisor(*set_supervisor));
        }
        // Hand the plugin a handle to the host's exec-runner registry. Same
        // reason as the supervisor: this cdylib links its own `execrunner`,
        // whose registry `Engine::install_exec_runner_host` never reached, so
        // without this a driver in here whose target names a runner fails with
        // "no runner host is installed in this component". It does not degrade
        // to a local spawn — that would run the target outside the environment
        // its cache key claims. Same older-SDK tolerance as the two above.
        if let Some(set_runner) =
            optional_entry::<SetRunnerHostFn>(&lib, SET_RUNNER_HOST_SYMBOL, path)
        {
            set_runner(crate::host::HostRunnerHost::wrap(runtime.clone()));
        }
        // SAFETY: get_stabbied verifies the symbol's stabby type report matches
        // `CreateFn` before returning it; calling it is then ABI-sound.
        let create = unsafe { lib.get_stabbied::<CreateFn>(CREATE_SYMBOL) }
            .map_err(|e| anyhow::anyhow!("stabby ABI check failed: {e}"))
            .with_context(|| abi_mismatch_hint(path))?;
        // This instance's registry handle: resolved through this engine's slot,
        // on this engine's runtime.
        create(
            cfg,
            crate::host::HostFunctionRegistry::wrap_with_assets(functions, runtime, assets),
        )
    };
    // Keep the dylib mapped for the process lifetime (the returned trait objects'
    // vtables point into its code); leaking the handle is intentional.
    let _: &'static mut libloading::Library = Box::leak(Box::new(lib));

    let PluginComponents {
        provider,
        drivers,
        functions,
        function_handle,
        hooks,
        runners,
        presenters,
        credential_decl,
        sources,
        cache_backends,
        meta,
    } = comps;
    // A create that failed (an error, or a panic the SDK caught) says so in
    // `meta` (since 0.22.0, which every plugin loaded here is): the load
    // fails with it, and the components it handed back are dropped.
    if let Some(err) = convert_stabby::create_error_from_meta(&meta, name)
        .with_context(|| format!("loading plugin {name:?}"))?
    {
        return Err(err.context(format!("plugin {name:?} failed to create")));
    }
    let functions = decode_functions(
        name,
        functions.into_iter().collect(),
        function_handle.into(),
    )?;
    // `provider` is optional: hook-only / driver-only plugins export `None`.
    let provider: std::option::Option<DynProvider> = provider.into();
    let host_provider = provider
        .map(|p| StableRemoteProvider::new(p, name))
        .transpose()
        .with_context(|| format!("loading plugin {name:?}"))?;

    let host_drivers = decode_drivers(drivers)
        .with_context(|| format!("loading plugin {name:?}"))?
        .into_iter()
        .map(|(local, d)| (local, d.with_plugin(name)))
        .collect();

    let mut host_hooks = Vec::new();
    for nh in hooks {
        let name = nh.name.to_string();
        let hook = StableRemoteHook::new(nh.hook, name.clone()).holding(hold.clone());
        host_hooks.push((name, hook));
    }
    let mut host_runners: Vec<std::sync::Arc<dyn hexecrunner::registry::ExecRunner>> = Vec::new();
    for nr in runners {
        let name = nr.name.to_string();
        host_runners.push(std::sync::Arc::new(crate::runner::PluginRunner::new(
            name, nr.runner,
        )));
    }
    let mut host_presenters: Vec<std::sync::Arc<dyn hplugin::credential::CredentialPresenter>> =
        Vec::with_capacity(presenters.len());
    for np in presenters {
        let presenter =
            crate::credential::PluginPresenter::new(name, np.name.to_string(), np.presenter)
                .with_context(|| format!("loading plugin {name:?}"))?;
        host_presenters.push(std::sync::Arc::new(presenter));
    }
    let credential_decl = if credential_decl.is_empty() {
        hplugin::credential::PluginCredentialDecl::default()
    } else {
        serde_json::from_slice(&credential_decl[..]).with_context(|| {
            format!("loading plugin {name:?}: decoding its credential declaration")
        })?
    };
    let host_sources = sources
        .into_iter()
        .map(|ns| {
            std::sync::Arc::new(crate::credential::PluginSource::new(
                name,
                ns.name.to_string(),
                ns.source,
            )) as std::sync::Arc<dyn hplugin::credential::source::CredentialSource>
        })
        .collect();
    let mut host_backends: Vec<std::sync::Arc<dyn hplugin::cache_backend::CacheBackendFactory>> =
        Vec::with_capacity(cache_backends.len());
    for nb in cache_backends {
        let backend = crate::backend::PluginBackend::new(name, nb.name.to_string(), nb.backend)
            .with_context(|| format!("loading plugin {name:?}"))?;
        host_backends.push(std::sync::Arc::new(backend));
    }
    Ok(LoadedComponents {
        provider: host_provider,
        drivers: host_drivers,
        functions,
        hooks: host_hooks,
        runners: host_runners,
        presenters: host_presenters,
        credential_decl,
        sources: host_sources,
        cache_backends: host_backends,
        hold,
        abi: reported_abi.unwrap_or_default(),
    })
}

fn decode_unary(bytes: &[u8]) -> anyhow::Result<Body> {
    use anyhow::Context as _;
    let frame =
        plugin_abi::decode::<pb::Frame>(bytes).context("decoding a stable response frame")?;
    required(frame.body, "Frame.body")
}

/// Host-side lazy adapter over a plugin response stream: each `next` pulls one
/// frame across the seam (`StableItemStream::next`) and decodes it, so items flow
/// incrementally and the full set is never buffered. `Send` (the stream handle is
/// `Send + Sync`, `decode` is a fn pointer) so it satisfies the engine's `Provider`
/// iterator bound.
struct ItemStreamIter<D> {
    stream: DynItemStream,
    decode: D,
    done: bool,
    /// The plugin the stream comes from: the host, not the plugin, names it
    /// on a diagnostic the stream ends with.
    plugin: String,
}

impl<T, D: FnMut(&[u8]) -> anyhow::Result<T>> Iterator for ItemStreamIter<D> {
    type Item = anyhow::Result<T>;

    fn next(&mut self) -> Option<Self::Item> {
        if self.done {
            return None;
        }
        let bytes = self.stream.next();
        // Empty == the stream is exhausted cleanly.
        if bytes.is_empty() {
            self.done = true;
            return None;
        }
        let frame = match plugin_abi::decode::<pb::Frame>(&bytes[..]) {
            Ok(f) => f,
            Err(e) => {
                self.done = true;
                return Some(Err(anyhow::anyhow!("stream frame decode: {e}")));
            }
        };
        match frame.body {
            Some(Body::StreamItem(si)) => match si.item {
                Some(item) => Some((self.decode)(&item)),
                None => {
                    self.done = true;
                    Some(Err(anyhow::anyhow!("missing field StreamItem.item")))
                }
            },
            // Only a provider's listings stream: a diagnostic that names no
            // stage is a spec's.
            Some(Body::StreamEnd(se)) => {
                self.done = true;
                se.error.into_option().map(|e| {
                    Err(convert_stabby::error_from_pb_of(
                        e,
                        Stage::Spec,
                        Some(self.plugin.as_str()),
                    ))
                })
            }
            Some(Body::Error(e)) => {
                self.done = true;
                Some(Err(convert_stabby::error_from_pb_of(
                    *e,
                    Stage::Spec,
                    Some(self.plugin.as_str()),
                )))
            }
            _ => {
                self.done = true;
                None
            }
        }
    }
}

/// One `list` call's decoder. Interns driver names for the call, so a package
/// of a thousand entries holds each driver once rather than once per entry.
fn list_item_decoder() -> impl FnMut(&[u8]) -> anyhow::Result<ListResponse> + Send {
    let mut drivers: std::collections::HashMap<String, Arc<str>> = Default::default();
    move |b| {
        decode_list_item(b, &mut |d: String| {
            Arc::clone(
                drivers
                    .entry(d)
                    .or_insert_with_key(|d| Arc::from(d.as_str())),
            )
        })
    }
}

/// A malformed `ListedFacts` fails the whole item, and so the provider's
/// `list` — nested messages decode eagerly. An absent one (a plugin older than
/// ABI 0.13, or `addr_only`) is every fact unknown, never a prune. A missing
/// `addr` fails the item too: there is no target to list.
fn decode_list_item(
    b: &[u8],
    intern: &mut impl FnMut(String) -> Arc<str>,
) -> anyhow::Result<ListResponse> {
    use anyhow::Context as _;
    let lr = plugin_abi::decode::<pb::ListResponse>(b).context("decoding a listed target")?;
    let addr = convert_stabby::addr_field(lr.addr, "ListResponse.addr")?;
    let facts = convert_stabby::listed_facts_from_pb(lr.facts.into_option(), intern)
        .with_context(|| format!("the listed facts of {}", addr.format()))?;
    Ok(ListResponse::with_facts(addr, facts))
}

fn decode_list_package_item(b: &[u8]) -> anyhow::Result<ListPackageResponse> {
    use anyhow::Context as _;
    let lpr =
        plugin_abi::decode::<pb::ListPackageResponse>(b).context("decoding a listed package")?;
    Ok(ListPackageResponse {
        pkg: PkgBuf::from(required(lpr.pkg, "ListPackageResponse.pkg")?),
    })
}

/// How many relayed chunks may wait for the run's sinks before the drain
/// thread stops reading the plugin's stream. A chunk is one `FrameSink`
/// write, so this bounds the host's buffering per run to a few of them.
const RELAY_QUEUE: usize = 64;

/// Which of the target's two streams a forwarded chunk belongs to.
enum Chunk {
    Stdout(Vec<u8>),
    Stderr(Vec<u8>),
    /// Not a chunk: the tool stopped itself (`RunOutFrame.stopped`). On the same
    /// channel so it arrives in order with the output before it.
    Stopped,
}

/// Drain a bidi `run` response stream to its terminal result, forwarding the
/// driver's stdout/stderr chunks to `chunks` as they arrive. Blocking (called on
/// a dedicated thread) because the stream's `next` blocks on subprocess output.
///
/// The chunks go out on a channel rather than being written here: the caller
/// owns the target's stdio sinks, which are async and borrowed from the run
/// request. Forwarding them as they arrive rather than at the end is the whole
/// point — an image build or a `go build` should print while it runs,
/// not in one burst after it finishes.
///
/// The channel is bounded ([`RELAY_QUEUE`]): a full queue blocks this thread,
/// which stops reading the plugin's stream, so the plugin's `FrameSink`
/// waits instead of the host's memory growing behind a slow sink.
///
/// `on_exit` is the run's [`Foreground::on_exit`](hplugin::driver::Foreground::on_exit),
/// fired here, on reading the plugin's `exited` frame: the earliest the host
/// learns its tool was reaped. A driver that waits some other way never sends
/// one, and leaves the mark to the run's return.
fn drain_run(
    stream: DynItemStream,
    chunks: &tokio::sync::mpsc::Sender<Chunk>,
    plugin: Option<&str>,
    on_exit: Option<hplugin::driver::ToolExited>,
) -> anyhow::Result<ManagedRunResponse> {
    loop {
        let bytes = stream.next();
        if bytes.is_empty() {
            anyhow::bail!("run stream ended without a result");
        }
        let frame = {
            use anyhow::Context as _;
            plugin_abi::decode::<pb::RunOutFrame>(&bytes[..]).context("decoding a run frame")?
        };
        match frame.msg {
            Some(pb::run_out_frame::Msg::Response(r)) => {
                // The list is validated again on this side of the seam: a
                // plugin's own check is not the host's.
                let host_paths = {
                    use anyhow::Context as _;
                    hplugin::driver::HostPath::list(&r.host_paths)
                        .context("decoding the run's host_paths")?
                };
                return Ok(ManagedRunResponse {
                    artifacts: r
                        .artifacts
                        .into_iter()
                        .map(convert_stabby::output_artifact_from_pb)
                        .collect::<anyhow::Result<_>>()?,
                    host_paths,
                });
            }
            // The message is the plugin's whole rendered chain, unchanged; a
            // structured exit status rides with it when the failure is a
            // process's exit, readable through `hplugin::error::process_exit`,
            // and its artifacts (the log) as the same `FailureArtifacts` the
            // plugin attached. The plugin shares this process, so their paths
            // are ours.
            Some(pb::run_out_frame::Msg::Failure(f)) => {
                return Err(convert_stabby::run_failure_from_pb_of(*f, plugin));
            }
            // A dropped receiver means the caller stopped reading; keep draining
            // so the run still reaches its result. A plain thread, never a
            // runtime worker, so blocking on a full queue is allowed here.
            Some(pb::run_out_frame::Msg::StdoutChunk(b)) => {
                drop(chunks.blocking_send(Chunk::Stdout(b)));
            }
            Some(pb::run_out_frame::Msg::StderrChunk(b)) => {
                drop(chunks.blocking_send(Chunk::Stderr(b)));
            }
            Some(pb::run_out_frame::Msg::Stopped(_)) => {
                drop(chunks.blocking_send(Chunk::Stopped));
            }
            // Fires once, whatever the plugin sends; a captured run has no hook.
            Some(pb::run_out_frame::Msg::Exited(_)) => {
                if let Some(on_exit) = &on_exit {
                    on_exit.fire();
                }
            }
            None => {}
        }
    }
}

/// Await `fut`, but if `ct` fires first, run `on_cancel` (signal the plugin to
/// cancel this request) and keep awaiting — the call then returns its cancelled
/// result. The plugin trips the token it gave the provider/driver, so a long `get`
/// or a running subprocess stops, exactly as for an in-process target.
///
/// `on_cancel` borrows what it names (the request id, the run's key): it runs
/// at most once, and a call that is never cancelled copies nothing for it.
async fn await_with_cancel<T>(
    ct: &(dyn Cancellable + Send + Sync),
    on_cancel: impl FnOnce() + Send,
    fut: impl std::future::Future<Output = T> + Send,
) -> T {
    use futures::future::Either;
    futures::pin_mut!(fut);
    match futures::future::select(fut, ct.cancelled()).await {
        Either::Left((out, _)) => out,
        Either::Right(((), fut)) => {
            on_cancel();
            fut.await
        }
    }
}

/// Host handle to a loaded plugin's provider. `Clone` (cheap — shares the loaded
/// component) so the engine's provider factory can mint handles.
#[derive(Clone)]
pub struct StableRemoteProvider {
    inner: Arc<DynProvider>,
    name: String,
    /// Decoded once, at load: `state_schema` has no error channel, and the
    /// plugin's answer never changes.
    state_schema: Option<Arc<StateSchema>>,
    /// Decoded once, at load, for the same reason.
    address_args: Vec<String>,
}

impl StableRemoteProvider {
    /// Wrap a loaded provider, reading its state schema. A schema that does not
    /// decode fails here — at load, naming the provider — like undecodable
    /// function metadata, rather than reading as "no schema" on every call.
    pub fn new(inner: DynProvider, name: impl Into<String>) -> anyhow::Result<Self> {
        use anyhow::Context as _;
        let name = name.into();
        // An empty SVec encodes `None`; any encoded `Schema` (even fields-empty)
        // encodes `Some`.
        let state_schema =
            decode_state_schema(&inner.meta(pb::ProviderMethod::StateSchema as u32)[..])
                .with_context(|| format!("decoding the state schema of provider {name:?}"))?
                .map(Arc::new);
        let address_args =
            decode_address_args(&inner.meta(pb::ProviderMethod::AddressArgs as u32)[..])
                .with_context(|| format!("decoding the address args of provider {name:?}"))?;
        Ok(Self {
            inner: Arc::new(inner),
            name,
            state_schema,
            address_args,
        })
    }

    pub fn name(&self) -> &str {
        &self.name
    }
}

impl Provider for StableRemoteProvider {
    fn config(&self, _req: ConfigRequest) -> anyhow::Result<ConfigResponse> {
        Ok(ConfigResponse {
            name: self.name.clone(),
        })
    }

    fn list<'a>(
        &'a self,
        req: ListRequest,
        _ct: &'a (dyn Cancellable + Send + Sync),
    ) -> BoxFuture<'a, anyhow::Result<Box<dyn Iterator<Item = anyhow::Result<ListResponse>> + Send>>>
    {
        Box::pin(async move {
            let pb_req = pb::ListRequest {
                request_id: Some(req.request_id),
                package: Some(req.package.as_str().to_string()),
                states: req.states.iter().map(convert_stabby::state_to_pb).collect(),
                ..Default::default()
            };
            // Server-streaming **with** the executor, so the plugin's `list` can
            // call back (e.g. the go module variant universe via `states_under`).
            // Items still stream lazily across the seam.
            let exec: DynExecutor = wrap_executor(&req.executor);
            let stream = self
                .inner
                .invoke_exec_server_stream(
                    pb::ProviderMethod::List as u32,
                    encode_svec(&pb_req),
                    exec,
                )
                .await;
            Ok(Box::new(ItemStreamIter {
                stream,
                decode: list_item_decoder(),
                done: false,
                plugin: self.name.clone(),
            })
                as Box<
                    dyn Iterator<Item = anyhow::Result<ListResponse>> + Send,
                >)
        })
    }

    fn list_packages<'a>(
        &'a self,
        req: ListPackagesRequest,
        _ct: &'a (dyn Cancellable + Send + Sync),
    ) -> BoxFuture<
        'a,
        anyhow::Result<Box<dyn Iterator<Item = anyhow::Result<ListPackageResponse>> + Send>>,
    > {
        Box::pin(async move {
            let pb_req = pb::ListPackagesRequest {
                prefix: Some(req.prefix.as_str().to_string()),
                ..Default::default()
            };
            let stream = self
                .inner
                .invoke_server_stream(
                    pb::ProviderMethod::ListPackages as u32,
                    encode_svec(&pb_req),
                )
                .await;
            Ok(Box::new(ItemStreamIter {
                stream,
                decode: decode_list_package_item,
                done: false,
                plugin: self.name.clone(),
            })
                as Box<
                    dyn Iterator<Item = anyhow::Result<ListPackageResponse>> + Send,
                >)
        })
    }

    fn get<'a>(
        &'a self,
        req: GetRequest,
        ct: &'a (dyn Cancellable + Send + Sync),
    ) -> BoxFuture<'a, std::result::Result<GetResponse, GetError>> {
        Box::pin(async move {
            let pb_req = pb::GetRequest {
                request_id: Some(req.request_id.clone()),
                addr: convert_stabby::addr_to_pb(&req.addr).into(),
                states: req.states.iter().map(convert_stabby::state_to_pb).collect(),
                ..Default::default()
            };
            let exec: DynExecutor = wrap_executor(&req.executor);
            let fut =
                self.inner
                    .invoke_exec(pb::ProviderMethod::Get as u32, encode_svec(&pb_req), exec);
            let cancel = || self.inner.cancel(req.request_id.as_str().into());
            let bytes = await_with_cancel(ct, cancel, fut).await;
            let body = decode_unary(&bytes).map_err(GetError::Other)?;
            match body {
                Body::GetResp(gr) => Ok(GetResponse {
                    // Checked here, with BUILD evaluation's own check (I11):
                    // an invalid meta fails the `get`, naming the target.
                    meta: convert_stabby::target_meta_from_pb(gr.meta.into_option(), &req.addr)
                        .map_err(GetError::Other)?,
                    target_spec: required_msg(gr.target_spec, "GetResponse.target_spec")
                        .and_then(convert_stabby::target_spec_from_pb)
                        .map_err(GetError::Other)?,
                }),
                Body::GetErr(ge) => Err(convert_stabby::get_error_from_pb(
                    *ge,
                    &req.addr,
                    Some(self.name.as_str()),
                )),
                other => Err(GetError::Other(anyhow::anyhow!(
                    "unexpected get response: {other:?}"
                ))),
            }
        })
    }

    fn probe<'a>(
        &'a self,
        req: ProbeRequest,
        ct: &'a (dyn Cancellable + Send + Sync),
    ) -> BoxFuture<'a, anyhow::Result<ProbeResponse>> {
        Box::pin(async move {
            let request_id = req.request_id.clone();
            let pb_req = pb::ProbeRequest {
                request_id: Some(req.request_id),
                package: Some(req.package.as_str().to_string()),
                ..Default::default()
            };
            let fut = self
                .inner
                .invoke(pb::ProviderMethod::Probe as u32, encode_svec(&pb_req));
            let cancel = || self.inner.cancel(request_id.as_str().into());
            let bytes = await_with_cancel(ct, cancel, fut).await;
            match decode_unary(&bytes)? {
                Body::ProbeResp(pr) => Ok(ProbeResponse {
                    states: convert_stabby::states_from_pb(pr.states)?,
                }),
                Body::Error(e) => Err(convert_stabby::error_from_pb_of(
                    *e,
                    Stage::Spec,
                    Some(self.name.as_str()),
                )),
                other => anyhow::bail!("unexpected probe response: {other:?}"),
            }
        })
    }

    fn state_schema(&self) -> Option<StateSchema> {
        self.state_schema.as_deref().cloned()
    }

    fn address_args(&self) -> Vec<String> {
        self.address_args.clone()
    }
}

/// Proxy handler for a cdylib plugin function: each call encodes its args and
/// the `FnCallContext`, dispatches `FUNCTION_METHOD_CALL` through the plugin's
/// one functions handle, and decodes the reply into an [`FnOutcome`] — value
/// plus whatever the plugin declared. The host merges the declarations at the
/// call site, so a cdylib function stands up targets exactly as an in-process
/// one does.
struct StableRemoteFn {
    handle: Arc<DynPluginFunctions>,
    name: String,
    /// The plugin exporting the function, named on its diagnostics.
    plugin: String,
}

#[async_trait]
impl PluginFn for StableRemoteFn {
    async fn call(&self, ctx: &FnCallContext<'_>, args: FnArgs) -> anyhow::Result<FnOutcome> {
        let (positional, named) = convert_stabby::fn_args_to_pb(&args);
        let pb_req = pb::CallFunctionRequest {
            name: Some(self.name.clone()),
            pkg: Some(ctx.pkg.to_string()),
            root: Some(ctx.root.to_string_lossy().into_owned()),
            positional,
            named,
            // The host merges declarations into the package being evaluated.
            accepts_declarations: Some(true),
            ..Default::default()
        };
        let bytes = self
            .handle
            .invoke(
                pb::FunctionMethod::Call as u32,
                self.name.as_str().into(),
                encode_svec(&pb_req),
            )
            .await;
        match decode_unary(&bytes)? {
            Body::CallFunctionResp(r) => convert_stabby::fn_outcome_from_pb(*r),
            Body::Error(e) => Err(convert_stabby::error_from_pb_of(
                *e,
                Stage::Eval,
                Some(self.plugin.as_str()),
            )),
            other => anyhow::bail!("unexpected call_function response: {other:?}"),
        }
    }
}

/// Host handle to a loaded plugin's managed driver. `Clone` (shares the loaded
/// component) for the engine's driver factory.
#[derive(Clone)]
pub struct StableRemoteManagedDriver {
    inner: Arc<DynManagedDriver>,
    name: String,
    /// The plugin exporting the driver (`name` is the driver's own), named on
    /// its diagnostics. `None` until [`with_plugin`](Self::with_plugin).
    plugin: Option<String>,
    /// Decoded once, at load: `schema` has no error channel, and the plugin's
    /// answer never changes.
    schema: Arc<DriverSchema>,
}

impl StableRemoteManagedDriver {
    /// Wrap a loaded driver, reading its config schema. A schema that does not
    /// decode fails here — at load, naming the driver — rather than reading as
    /// the empty schema on every call, which would flag each of the driver's
    /// keys as unknown.
    pub fn new(inner: DynManagedDriver, name: impl Into<String>) -> anyhow::Result<Self> {
        use anyhow::Context as _;
        let name = name.into();
        let schema = decode_driver_schema(&inner.meta(pb::DriverMethod::Schema as u32)[..])
            .with_context(|| format!("decoding the schema of driver {name:?}"))?;
        Ok(Self {
            inner: Arc::new(inner),
            name,
            plugin: None,
            schema: Arc::new(schema),
        })
    }

    /// The plugin exporting this driver: the host names it on a diagnostic
    /// the driver returns, whatever the plugin wrote there.
    #[must_use]
    pub fn with_plugin(mut self, plugin: impl Into<String>) -> Self {
        self.plugin = Some(plugin.into());
        self
    }
}

/// A fresh `ManagedRunRequest.cancel_key`: unique in this process, so across
/// every engine and plugin in it, and never reused, so a cancel that arrives
/// after its run ended can name nothing else.
fn mint_cancel_key() -> String {
    use std::sync::atomic::{AtomicU64, Ordering};
    // Only uniqueness is needed; no other memory is published through it.
    static NEXT: AtomicU64 = AtomicU64::new(0);
    format!(
        "{}{}",
        plugin_abi::CANCEL_KEY_PREFIX,
        NEXT.fetch_add(1, Ordering::Relaxed)
    )
}

/// A provider's `StateSchema` meta answer. Empty bytes are "no schema"; any
/// encoded `Schema` (even fields-empty) is one.
fn decode_state_schema(bytes: &[u8]) -> anyhow::Result<Option<StateSchema>> {
    if bytes.is_empty() {
        return Ok(None);
    }
    convert_stabby::state_schema_from_pb(plugin_abi::decode::<pb::Schema>(bytes)?).map(Some)
}

/// A provider's `AddressArgs` meta answer: a `StringSet`, or empty bytes for
/// none.
fn decode_address_args(bytes: &[u8]) -> anyhow::Result<Vec<String>> {
    if bytes.is_empty() {
        return Ok(Vec::new());
    }
    Ok(plugin_abi::decode::<pb::StringSet>(bytes)?.values)
}

/// The `ParseRequest` a cdylib driver gets, **without** `TargetSpec.source`.
/// Where a target was declared is diagnostics only (I1), and the engine
/// computes every location itself, so no driver needs it. Leaving it out makes
/// I1 structural for an out-of-tree driver too: one that keys its def on the
/// spec's bytes cannot rebuild when a declaration moves, and one cannot carry
/// the location into its run. Field 7 travels only provider to host.
fn parse_request_to_pb(req: ParseRequest, driver: &str) -> pb::ParseRequest {
    let spec = convert_stabby::target_spec_to_pb_without_source(req.target_spec.as_ref());
    pb::ParseRequest {
        request_id: Some(req.request_id),
        target_spec: spec.into(),
        driver: Some(driver.to_owned()),
        ..Default::default()
    }
}

/// A driver's `Schema` meta answer.
fn decode_driver_schema(bytes: &[u8]) -> anyhow::Result<DriverSchema> {
    convert_stabby::driver_schema_from_pb(plugin_abi::decode::<pb::Schema>(bytes)?)
}

#[async_trait]
impl ManagedDriver for StableRemoteManagedDriver {
    fn config(&self, _req: DriverConfigRequest) -> anyhow::Result<DriverConfigResponse> {
        Ok(DriverConfigResponse {
            name: self.name.clone(),
        })
    }

    fn schema(&self) -> DriverSchema {
        DriverSchema::clone(&self.schema)
    }

    async fn parse(
        &self,
        req: ParseRequest,
        ct: &(dyn Cancellable + Send + Sync),
    ) -> anyhow::Result<ParseResponse> {
        let request_id = req.request_id.clone();
        let pb_req = parse_request_to_pb(req, &self.name);
        let fut = self
            .inner
            .invoke(pb::DriverMethod::Parse as u32, encode_svec(&pb_req));
        let cancel = || self.inner.cancel(request_id.as_str().into());
        let bytes = await_with_cancel(ct, cancel, fut).await;
        match decode_unary(&bytes)? {
            Body::ParseResp(pr) => Ok(ParseResponse {
                target_def: convert_stabby::target_def_from_pb(required_msg(
                    pr.target_def,
                    "ParseResponse.target_def",
                )?)?,
            }),
            Body::Error(e) => Err(convert_stabby::error_from_pb_of(
                *e,
                Stage::Parse,
                self.plugin.as_deref(),
            )),
            other => anyhow::bail!("unexpected parse response: {other:?}"),
        }
    }

    async fn apply_transitive(
        &self,
        req: ApplyTransitiveRequest,
        ct: &(dyn Cancellable + Send + Sync),
    ) -> anyhow::Result<ApplyTransitiveResponse> {
        let request_id = req.request_id.clone();
        let pb_req = pb::ApplyTransitiveRequest {
            request_id: Some(req.request_id),
            target_def: convert_stabby::target_def_to_pb(&req.target_def)?.into(),
            sandbox: convert_stabby::sandbox_to_pb(&req.sandbox).into(),
            driver: Some(self.name.clone()),
            ..Default::default()
        };
        let fut = self.inner.invoke(
            pb::DriverMethod::ApplyTransitive as u32,
            encode_svec(&pb_req),
        );
        let cancel = || self.inner.cancel(request_id.as_str().into());
        let bytes = await_with_cancel(ct, cancel, fut).await;
        match decode_unary(&bytes)? {
            Body::ApplyTransitiveResp(r) => Ok(ApplyTransitiveResponse {
                target_def: convert_stabby::target_def_from_pb(required_msg(
                    r.target_def,
                    "ApplyTransitiveResponse.target_def",
                )?)?,
            }),
            Body::Error(e) => Err(convert_stabby::error_from_pb_of(
                *e,
                Stage::Link,
                self.plugin.as_deref(),
            )),
            other => anyhow::bail!("unexpected apply_transitive response: {other:?}"),
        }
    }

    fn streams_log(&self) -> bool {
        // Every plugin this host loads reads `ManagedRunRequest.log_capture`.
        true
    }

    fn supports_shell(&self) -> bool {
        // Report no native shell so the host's ManagedDriverBridge dispatches
        // `--shell` to its pluginexec fallback (an interactive bash in the
        // already-materialized sandbox) instead of forwarding `run_shell` across
        // the ABI. The stable ABI exposes no `supports_shell`, and no external
        // plugin implements an interactive `run_shell` — forwarding only reaches
        // the driver's default `run_shell`, which bails ("the bridge must
        // dispatch to the shell fallback"). Returning false makes `--shell` work
        // uniformly for every external managed driver (e.g. go_compile).
        false
    }

    async fn run<'a, 'io>(
        &self,
        req: ManagedRunRequest<'a, 'io>,
        ct: &(dyn Cancellable + Send + Sync),
    ) -> anyhow::Result<ManagedRunResponse> {
        self.dispatch_run(req, false, ct).await
    }

    async fn run_shell<'a, 'io>(
        &self,
        req: ManagedRunRequest<'a, 'io>,
        ct: &(dyn Cancellable + Send + Sync),
    ) -> anyhow::Result<ManagedRunResponse> {
        self.dispatch_run(req, true, ct).await
    }
}

impl StableRemoteManagedDriver {
    async fn dispatch_run(
        &self,
        mut req: ManagedRunRequest<'_, '_>,
        shell: bool,
        ct: &(dyn Cancellable + Send + Sync),
    ) -> anyhow::Result<ManagedRunResponse> {
        let request_id = req.request.request_id.clone();
        // This run's own cancel key. The message's `request_id` is the run's
        // id: a plugin sends it back to ask for a runner, whatever SDK it was
        // built with, and keys nothing else on it.
        let cancel_key = mint_cancel_key();
        let deferred = convert_stabby::deferred_to_pb(&req.request.deferred)?;
        // N9 is enforced here, at the seam: options for a def that declared no
        // entrypoint are refused rather than sent (the engine is the sender and
        // never should; a plugin that predates them would run a build with them).
        let options =
            convert_stabby::run_options_to_pb(req.request.target.whole()?, &req.request.options)?;
        // The relay's receiving end, for a run in the caller's terminal: its
        // signals become `RunInFrame.signal` on the request stream.
        // A run on a PTY also has its stops and continues, and the slave's
        // ownership leaves with the message: held here until right before
        // `invoke_bidi`, so anything that bails first closes it.
        // Its exit hook stays here, fired when the plugin's `exited` frame
        // arrives (0.22.0): the hook itself never crosses.
        let (signals, on_exit, pty) = match std::mem::take(&mut req.request.options.stdio) {
            RunStdio::Captured => (None, None, None),
            RunStdio::Inherit(fg) => (Some(fg.signals), fg.on_exit, None),
            RunStdio::Pty(p) => (
                Some(p.foreground.signals),
                p.foreground.on_exit,
                Some((p.slave, p.stops, p.continues)),
            ),
            other => anyhow::bail!("run stdio {other:?} cannot cross the plugin seam"),
        };
        let (slave, stops, continues) = match pty {
            Some((slave, stops, continues)) => (Some(slave), Some(stops), Some(continues)),
            None => (None, None, None),
        };
        // Collecting into a `Result` would not know how many there are.
        let mut inputs = Vec::with_capacity(req.inputs.len());
        for input in &req.inputs {
            inputs.push(managed_input_to_pb(input)?);
        }
        let pmrr = pb::ManagedRunRequest {
            options: options.into(),
            request_id: Some(req.request.run_id.to_string()),
            target: convert_stabby::target_def_to_pb(req.request.target.whole()?)?.into(),
            tree_root_path: Some(req.request.tree_root_path.to_string_lossy().into_owned()),
            // This interface has always said `""` for none, and a plugin refuses
            // a request without the field.
            hashin: Some(req.request.hashin.unwrap_or_default().to_owned()),
            sandbox_dir: Some(req.sandbox_dir.to_string_lossy().into_owned()),
            sandbox_ws_dir: Some(req.sandbox_ws_dir.to_string_lossy().into_owned()),
            sandbox_pkg_dir: Some(req.sandbox_pkg_dir.to_string_lossy().into_owned()),
            inputs,
            shell: Some(shell),
            driver: Some(self.name.clone()),
            scratch: req
                .request
                .scratch
                .iter()
                .map(convert_stabby::scratch_mount_to_pb)
                .collect(),
            credentials: req
                .request
                .credentials
                .iter()
                .map(convert_stabby::credential_mount_to_pb)
                .collect(),
            deferred,
            allotment: req
                .request
                .allotment
                .as_ref()
                .map(convert_stabby::allotment_to_pb)
                .unwrap_or_default(),
            // `req.request.endpoints` is deliberately not sent (EP5, ED15):
            // the host's managed layer completed every `${endpoint:…}` before
            // this, so the plugin reads only finished values.
            cancel_key: Some(cancel_key.clone()),
            // Only when set: absent reads as `false` on the plugin's side.
            log_capture: req.request.log_capture.then_some(true),
            ..Default::default()
        };
        // `run` is bidi: the request stream carries the run request (RunInFrame),
        // the response stream carries the result (RunOutFrame). `shell` rides pmrr.
        let in_frame = encode_svec(&pb::RunInFrame {
            msg: Some(pb::run_in_frame::Msg::from(pmrr)),
            ..Default::default()
        });
        // The request stream is live (N11): `in_tx` is held until the run's
        // terminal frame has been read — by the relay below, or by this frame
        // for a run that has none — and only its drop ends the stream. A plugin
        // never waits for that end before answering.
        let (in_tx, in_rx) = std::sync::mpsc::channel::<SVec<u8>>();
        {
            use anyhow::Context as _;
            in_tx
                .send(in_frame)
                .context("queueing the run's start frame")?;
        }
        // The move the message promised: nothing between here and the call can
        // bail, and from here the plugin's decoder owns it. One that fails before
        // decoding the options (a start frame it cannot read, a method it does not
        // know) answers with an error and never takes the number, so the slave
        // stays open until heph exits: one fd, and a drain that ends at its limit
        // rather than at EOF. Closing it here could double-close against a plugin
        // that did decode it, which is the worse failure.
        let _moved = slave.map(std::os::fd::IntoRawFd::into_raw_fd);
        let resp_stream = self
            .inner
            .invoke_bidi(
                pb::DriverMethod::Run as u32,
                host_channel_item_stream(in_rx),
            )
            .await;
        // The response stream's `next` blocks (on subprocess output), so drain it on
        // a dedicated thread and bridge the result back — while watching `ct` so a
        // cancel trips the plugin's run token (which stops the subprocess).
        let (tx, rx) = futures::channel::oneshot::channel();
        let (chunk_tx, mut chunk_rx) = tokio::sync::mpsc::channel::<Chunk>(RELAY_QUEUE);
        let plugin = self.plugin.clone();
        std::thread::spawn(move || {
            // Receiver dropped only if the caller gave up; ignore send failure.
            drop(tx.send(drain_run(
                resp_stream,
                &chunk_tx,
                plugin.as_deref(),
                on_exit,
            )));
            // `chunk_tx` drops here, after the result is sent: that close is
            // what tells the pump every chunk before the terminal frame is in.
        });

        // Relay the driver's output to the target's own stdio while the run is
        // still going. The sinks belong to the request, so this has to happen
        // here rather than on the drain thread.
        let mut stdout = req.request.stdout.take();
        let mut stderr = req.request.stderr.take();
        let driver = self.name.as_str();
        let pump = async {
            use tokio::io::AsyncWriteExt as _;
            // The first sink error, kept to warn about once: a sink that fails
            // keeps being written (it may be a tee whose other half still
            // works), and the run is not failed for it.
            let mut first_error: Option<(&'static str, std::io::Error)> = None;
            let mut unwritten: usize = 0;
            while let Some(chunk) = chunk_rx.recv().await {
                let (stream, sink, bytes) = match chunk {
                    Chunk::Stdout(b) => ("stdout", stdout.as_deref_mut(), b),
                    Chunk::Stderr(b) => ("stderr", stderr.as_deref_mut(), b),
                    Chunk::Stopped => {
                        if let Some(stops) = &stops {
                            let _reported = stops.send(());
                        }
                        continue;
                    }
                };
                let Some(w) = sink else { continue };
                let wrote = match w.write_all(&bytes).await {
                    Ok(()) => w.flush().await,
                    Err(e) => Err(e),
                };
                if let Err(e) = wrote {
                    unwritten = unwritten.saturating_add(bytes.len());
                    first_error.get_or_insert((stream, e));
                }
            }
            // The drain thread dropped its sender after the terminal frame, so
            // every chunk the plugin wrote before it has been relayed.
            if let Some((stream, error)) = first_error {
                tracing::warn!(
                    driver,
                    request_id = %request_id,
                    stream,
                    %error,
                    unwritten_bytes = unwritten,
                    "a plugin run's output did not all reach its sink"
                );
            }
        };

        // Forward each relayed signal as a frame. Parks, holding `in_tx`, once
        // the host's relay closes: the stream must stay open until the terminal
        // frame, so only the select below ending may drop it.
        let relay = async move {
            let mut signals = signals;
            let mut continues = continues;
            loop {
                let msg = tokio::select! {
                    sig = async { signals.as_mut()?.recv().await }, if signals.is_some() => {
                        match sig {
                            Some(sig) => pb::run_in_frame::Msg::Signal(sig.as_raw()),
                            None => {
                                signals = None;
                                continue;
                            }
                        }
                    }
                    cont = async { continues.as_mut()?.recv().await }, if continues.is_some() => {
                        match cont {
                            Some(()) => pb::run_in_frame::Msg::Cont(true),
                            None => {
                                continues = None;
                                continue;
                            }
                        }
                    }
                    else => break,
                };
                let frame = encode_svec(&pb::RunInFrame {
                    msg: Some(msg),
                    ..Default::default()
                });
                // The plugin dropped its end: nothing more is read.
                if in_tx.send(frame).is_err() {
                    break;
                }
            }
            std::future::pending::<std::convert::Infallible>().await
        };

        let result = {
            // By the run's own key when it has one: `ct` is this run's token
            // (a timed run's own, a request cancel forwarded into it), so its
            // firing names this run, not every run of the request. The plugin
            // registered the key before `invoke_bidi` above resolved, and this
            // is the first point a cancel can be sent, so it is never early.
            // It runs once `ct` has fired, so `ct`'s reason is settled: a run
            // the engine stopped at its `timeout` is cancelled as timed out, so
            // the plugin's token reads what `ct` does.
            let cancel = || {
                if ct.timed_out() {
                    self.inner.cancel_timed_out(cancel_key.as_str().into())
                } else {
                    self.inner.cancel(cancel_key.as_str().into())
                }
            };
            let run = await_with_cancel(ct, cancel, rx);
            // The run's result and the pump's end, together: the pump ends
            // only once the drain thread has sent the result and closed the
            // queue, so the run returns after every chunk queued before its
            // terminal frame reached the sinks — not with some still queued.
            let drained = futures::future::join(run, pump);
            futures::pin_mut!(drained, relay);
            // `relay` never completes; the drained run ends the select, which
            // drops `relay` and with it `in_tx`, ending the request stream
            // after the terminal frame (N11).
            match futures::future::select(drained, relay).await {
                futures::future::Either::Left(((out, ()), _)) => out,
                // `relay` resolves to `Infallible`, so this arm is
                // uninhabited: only the drained run can win the select.
                futures::future::Either::Right((never, _)) => match never {},
            }
        };
        match result {
            Ok(result) => result,
            Err(_canceled) => anyhow::bail!("run drain thread dropped"),
        }
    }
}

/// Host-side request stream backed by a channel: each `next` blocks until the
/// host pushes the next event frame (or all senders drop == clean end). The guest
/// pulls it on a blocking thread, so the blocking `recv` is sound (mirrors how the
/// guest drains run output on a blocking task).
fn host_channel_item_stream(rx: std::sync::mpsc::Receiver<SVec<u8>>) -> DynItemStream {
    item_stream(rx.into_iter())
}

/// One build event, framed as the envelope `StreamItem` carrying its serde-JSON
/// bytes (the wire form a hook plugin pulls and deserializes).
fn event_frame(ev: &hcore::events::BuildEvent) -> SVec<u8> {
    let item = serde_json::to_vec(ev).unwrap_or_default();
    encode_svec(&pb::Frame {
        id: Some(0),
        body: Some(Body::from(pb::StreamItem {
            item: Some(item),
            ..Default::default()
        })),
        ..Default::default()
    })
}

/// Lazily-opened state for a remote hook's event stream.
#[derive(Default)]
struct HookStreamState {
    started: bool,
    /// Pushes event frames to the in-flight client-stream; `None` once closed.
    tx: Option<std::sync::mpsc::Sender<SVec<u8>>>,
    /// The task driving the plugin's `invoke_client_stream` to its ack.
    join: Option<tokio::task::JoinHandle<()>>,
    /// Keeps the processes the plugin started alive for as long as the hook has
    /// work: here until the stream opens, then with the task in `join`, which
    /// outlives this handle when the engine is dropped without a drain. `None`
    /// once ended, as nothing reopens the stream.
    hold: Option<Arc<Hold>>,
}

/// Host handle to a loaded plugin's hook. Forwards each engine `BuildEvent` across
/// the seam by client-streaming it into the plugin (`HOOK_METHOD_ON_EVENTS`). The
/// stream opens lazily on the first event; [`on_close`](Hook::on_close) ends it;
/// [`drain`](Hook::drain) awaits the plugin's ack so its final flush completes
/// before the host exits. The processes the plugin started live until that ack at
/// least ([`holding`](Self::holding)).
pub struct StableRemoteHook {
    inner: Arc<DynHook>,
    name: String,
    state: std::sync::Mutex<HookStreamState>,
    /// Set once the stream has been ended by `on_close` / `drain`.
    ///
    /// Read before encoding so a closed hook costs an atomic load per event
    /// instead of a serialization. The hook is engine-level while `on_close`
    /// fires per *request*, so in a long-lived host (the LSP) every event after
    /// the first request ends would otherwise be encoded only to be dropped.
    closed: std::sync::atomic::AtomicBool,
}

impl StableRemoteHook {
    pub fn new(inner: DynHook, name: impl Into<String>) -> Self {
        Self {
            inner: Arc::new(inner),
            name: name.into(),
            state: std::sync::Mutex::new(HookStreamState::default()),
            closed: std::sync::atomic::AtomicBool::new(false),
        }
    }

    /// Has the hook hold its plugin's library until its last event is handled.
    #[must_use]
    pub fn holding(self, hold: Option<Arc<Hold>>) -> Self {
        self.state.lock().unwrap_or_else(|e| e.into_inner()).hold = hold;
        self
    }

    /// Ends the stream, so that the plugin's pull sees its end and flushes.
    fn end_stream(&self) {
        self.closed
            .store(true, std::sync::atomic::Ordering::Release);
        let unused = {
            let mut st = self.state.lock().unwrap_or_else(|e| e.into_inner());
            st.tx = None;
            st.hold.take()
        };
        // Outside the lock: it may end the plugin's processes.
        drop(unused);
    }
}

impl Hook for StableRemoteHook {
    fn name(&self) -> String {
        self.name.clone()
    }

    fn on_event(&self, ev: &hcore::events::BuildEvent) {
        // The stream is one-shot: once ended, nothing reopens it, so there is
        // nothing to encode for.
        if self.closed.load(std::sync::atomic::Ordering::Acquire) {
            return;
        }
        // Encode BEFORE taking the lock. This is the engine's emit chokepoint —
        // every event of every target passes through it — and `event_frame` is a
        // serde-JSON render plus a protobuf encode. Holding the state mutex across
        // that serializes all emitters behind the slowest one, which is exactly
        // what `hplugin::hook`'s contract says a hook must not do. The lock only
        // guards the lazily-opened stream handle; it does not order frames (the
        // channel does), so encoding outside it changes nothing observable.
        let frame = event_frame(ev);
        let mut st = self.state.lock().unwrap_or_else(|e| e.into_inner());
        // Ended while this event was encoded: a stream opened now would have
        // nothing holding the plugin's processes.
        if self.closed.load(std::sync::atomic::Ordering::Acquire) {
            return;
        }
        if !st.started {
            st.started = true;
            // Open the client-stream once: the host pushes frames into `tx`, the
            // plugin pulls them and acks when the stream closes. Spawned because
            // the call runs for the whole request, concurrent with event flow.
            let (tx, rx) = std::sync::mpsc::channel::<SVec<u8>>();
            let stream = host_channel_item_stream(rx);
            let inner = Arc::clone(&self.inner);
            let hold = st.hold.take();
            let join = tokio::spawn(async move {
                // First, so dropped last, also when the task is cancelled.
                let _hold = hold;
                drop(
                    inner
                        .invoke_client_stream(pb::HookMethod::OnEvents as u32, stream)
                        .await,
                );
            });
            st.tx = Some(tx);
            st.join = Some(join);
        }
        if let Some(tx) = &st.tx {
            // Plugin gone / stream closed => receiver dropped; best-effort.
            drop(tx.send(frame));
        }
    }

    fn on_close(&self) {
        self.end_stream();
    }

    fn drain(&self) -> BoxFuture<'_, ()> {
        Box::pin(async move {
            // Ensure the stream is closed, then await the plugin's ack so its final
            // write lands before the host exits.
            self.end_stream();
            let join = self
                .state
                .lock()
                .unwrap_or_else(|e| e.into_inner())
                .join
                .take();
            if let Some(j) = join {
                drop(j.await);
            }
        })
    }
}

fn managed_input_to_pb(mi: &ManagedRunInput) -> anyhow::Result<pb::ManagedRunInput> {
    let ty = match mi.input.artifact.r#type {
        inputartifact::Type::Dep => pb::InputArtifactType::Dep,
        inputartifact::Type::Support => pb::InputArtifactType::Support,
    };
    let list_path = mi.list_path.as_ref().map(|list| {
        list.file().ok_or_else(|| {
            anyhow::anyhow!(
                "the input from {} has no list file, which this plugin's interface needs",
                mi.input.source_addr.format()
            )
        })
    });
    let list_path = list_path.transpose()?;
    Ok(pb::ManagedRunInput {
        r#type: Some(ty.into()),
        origin_id: Some(mi.input.origin_id.clone()),
        source_addr: convert_stabby::addr_to_pb(&mi.input.source_addr).into(),
        filters: mi.input.filters.clone(),
        annotations: mi
            .input
            .annotations
            .iter()
            .map(|(k, v)| (k.clone(), v.clone()))
            .collect(),
        unpack_root: Some(mi.unpack_root.to_string_lossy().into_owned()),
        list_path: list_path.map(|p| p.to_string_lossy().into_owned()),
        // Absent when the host could not read one (or the artifact has none),
        // rather than failing the run: most drivers never read it, and one that
        // does must refuse a missing hashout anyway.
        //
        // Also of an input for which `RunInput::hashout` has none: this
        // interface's SDK knows an input's files by it. So a plugin loaded
        // over this one can still make two outputs under one key. It goes
        // with the interface.
        hashout: mi
            .input
            .artifact
            .content
            .hashout()
            .ok()
            .and_then(|h| convert_stabby::absent_if_empty(&h)),
        ..Default::default()
    })
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::vtable::dynify;
    use buffa::Message;

    fn refusal(reported: Option<&str>) -> String {
        let path = std::path::Path::new("/p/libdrift.so");
        format!(
            "{:#}",
            check_plugin_abi(path, reported).expect_err("must be refused")
        )
    }

    /// The host's own version is in its lane. A break that bumps the minor
    /// without raising `MIN_PLUGIN_ABI` (or raises MIN past the host) fails
    /// here, rather than shipping a host that refuses its own plugins.
    #[test]
    fn the_host_abi_is_in_its_own_lane() {
        let host = semver::Version::parse(plugin_abi::ABI_SEMVER).expect("ABI_SEMVER");
        let req = accepted_plugin_abi().expect("MIN_PLUGIN_ABI");
        assert!(req.matches(&host), "ABI_SEMVER {host} does not match {req}");
        let min = semver::Version::parse(plugin_abi::MIN_PLUGIN_ABI).expect("MIN_PLUGIN_ABI");
        assert_eq!(min.patch, 0, "MIN_PLUGIN_ABI is the break's x.y.0");
    }

    /// Patches are additive: any patch in the host's minor loads, older or
    /// newer than the host.
    #[test]
    fn a_plugin_in_the_accepted_lane_loads() {
        let path = std::path::Path::new("/p/libok.so");
        let host = semver::Version::parse(plugin_abi::ABI_SEMVER).expect("ABI_SEMVER");
        let newer_patch = format!("{}.{}.{}", host.major, host.minor, host.patch + 7);
        for v in [
            plugin_abi::ABI_SEMVER,
            plugin_abi::MIN_PLUGIN_ABI,
            &newer_patch,
        ] {
            check_plugin_abi(path, Some(v)).unwrap_or_else(|e| panic!("{v} in lane: {e:#}"));
        }
    }

    /// A plugin built before sources could sign in themselves (method
    /// `SOURCE_SIGN_IN`, 0.26.0) is refused at load, naming both versions:
    /// never loaded to fail mid-login on a method it does not know (D-S2).
    #[test]
    fn a_plugin_before_source_sign_in_is_refused_at_load() {
        let text = refusal(Some("0.25.3"));
        assert!(
            text.contains("plugin 0.25.3") && text.contains(plugin_abi::ABI_SEMVER),
            "{text}"
        );
        assert!(
            !accepted_plugin_abi()
                .expect("MIN_PLUGIN_ABI")
                .matches(&semver::Version::new(0, 25, 99)),
            "the sign-in methods raised MIN_PLUGIN_ABI past 0.25"
        );
    }

    /// **P14 / U40: a plugin from before create errors is refused.** A 0.21
    /// create reports a failure by logging and returning an empty bundle, or
    /// aborts on a panic, and leaves `PluginComponents.meta` empty, which this
    /// host reads as success. So the 0.22 minimum refuses every 0.21 patch at
    /// load, naming both versions, rather than loading a plugin whose failed
    /// create would read as a working one.
    #[test]
    fn a_plugin_from_before_create_errors_is_refused() {
        for old in ["0.21.0", "0.21.1", "0.21.2", "0.21.3"] {
            let msg = refusal(Some(old));
            assert!(
                msg.contains(&format!(
                    "(plugin {old}; host {}, which loads ^{})",
                    plugin_abi::ABI_SEMVER,
                    plugin_abi::MIN_PLUGIN_ABI,
                )),
                "{msg}"
            );
        }
    }

    /// **D9: a plugin from before `${runtime_read://}` is refused.** A 0.22
    /// cdylib compiled in its own list of the kinds heph resolves, without
    /// `runtime_read`, so its spec decoder would let the reference through a
    /// plain `String` field as literal text and its managed run would leave it
    /// unsubstituted. The 0.23 minimum (raised since) refuses every 0.22 patch
    /// at load.
    #[test]
    fn abi_minor_bump_refuses_an_old_cdylib() {
        for old in ["0.22.0", "0.22.1", "0.22.9"] {
            let msg = refusal(Some(old));
            assert!(
                msg.contains(&format!(
                    "(plugin {old}; host {}, which loads ^{})",
                    plugin_abi::ABI_SEMVER,
                    plugin_abi::MIN_PLUGIN_ABI,
                )),
                "{msg}"
            );
        }
        let min = semver::Version::parse(plugin_abi::MIN_PLUGIN_ABI).expect("MIN_PLUGIN_ABI");
        assert!(min >= semver::Version::new(0, 23, 0), "{min}");
    }

    /// This host loads the 0.28 lane (`ctx.asset`) and nothing else. A 0.27
    /// plugin's registry vtable has no `asset`, and a 0.29 one is a break this
    /// host cannot know. And the other way: a 0.27 host's lane refuses this
    /// ABI, so an old heph never hands a 0.28 plugin a registry without
    /// `asset`.
    #[test]
    fn abi_lane_0_28() {
        let path = std::path::Path::new("/p/libok.so");
        for ok in ["0.28.0", "0.28.1", "0.28.9"] {
            check_plugin_abi(path, Some(ok)).unwrap_or_else(|e| panic!("{ok}: {e:#}"));
        }
        for refused in ["0.26.2", "0.27.0", "0.27.1", "0.27.9", "0.29.0"] {
            assert!(
                check_plugin_abi(path, Some(refused)).is_err(),
                "{refused} must be refused"
            );
        }
        let old_host = semver::VersionReq::parse("^0.27.0").expect("req");
        let this = semver::Version::parse(plugin_abi::ABI_SEMVER).expect("ABI_SEMVER");
        assert!(!old_host.matches(&this), "a 0.27 host refuses {this}");
    }

    /// A later minor is a break: refused, as newer than this heph.
    #[test]
    fn a_plugin_from_the_next_minor_is_refused() {
        let host = semver::Version::parse(plugin_abi::ABI_SEMVER).expect("ABI_SEMVER");
        let next = format!("{}.{}.0", host.major, host.minor + 1);
        let msg = refusal(Some(&next));
        assert!(
            msg.contains(&format!(
                "plugin {next}, newer than this heph, which is unsupported"
            )),
            "{msg}"
        );
        assert!(
            msg.contains(&format!("which loads ^{}", plugin_abi::MIN_PLUGIN_ABI)),
            "{msg}"
        );
    }

    #[test]
    fn a_plugin_without_a_version_is_refused_as_predating_the_check() {
        let msg = refusal(None);
        for want in [
            "plugin /p/libdrift.so was built against a different heph ABI",
            "it reports no ABI version, so it predates 0.17.0",
            &format!("host {}", plugin_abi::ABI_SEMVER),
            "rebuild it against this heph",
        ] {
            assert!(msg.contains(want), "missing {want:?}: {msg}");
        }
    }

    #[test]
    fn an_older_or_newer_plugin_is_refused_naming_both_versions() {
        let msg = refusal(Some("0.16.0"));
        for want in [
            "plugin /p/libdrift.so",
            "(plugin 0.16.0; host ",
            plugin_abi::ABI_SEMVER,
            "rebuild it against this heph",
        ] {
            assert!(msg.contains(want), "missing {want:?}: {msg}");
        }
        let msg = refusal(Some("1.0.0"));
        assert!(
            msg.contains("plugin 1.0.0, newer than this heph, which is unsupported"),
            "{msg}"
        );
    }

    /// Semver, not strings: "0.9.0" sorts after "0.17.0" as text, and a
    /// pre-release of the minimum is below it.
    #[test]
    fn versions_compare_as_semver() {
        assert!(refusal(Some("0.9.0")).contains("(plugin 0.9.0; host "));
        let pre = format!("{}-rc.1", plugin_abi::MIN_PLUGIN_ABI);
        assert!(refusal(Some(&pre)).contains(&format!("(plugin {pre}; host ")));
    }

    /// Keys are unique and carry the prefix a plugin tells them apart by.
    #[test]
    fn minted_cancel_keys_are_unique_and_prefixed() {
        let (a, b) = (mint_cancel_key(), mint_cancel_key());
        assert_ne!(a, b);
        for k in [a, b] {
            assert!(k.starts_with(plugin_abi::CANCEL_KEY_PREFIX), "{k}");
        }
    }

    /// A schema is decoded once, at load, and one that does not decode fails
    /// the load instead of reading as "no schema" (every driver key unknown).
    #[test]
    fn an_undecodable_schema_is_an_error_not_a_default() {
        let string = || {
            convert_stabby::param_type_to_pb(&hcore::htvalue::signature::ParamType::String)
                .expect("encode")
                .into()
        };
        let unnamed_field = pb::Schema {
            fields: vec![pb::SchemaField {
                ty: string(),
                ..Default::default()
            }],
            ..Default::default()
        }
        .encode_to_vec();
        for bytes in [&[0xff][..], &unnamed_field[..]] {
            decode_driver_schema(bytes).expect_err("driver schema");
            decode_state_schema(bytes).expect_err("state schema");
        }
        assert!(decode_state_schema(&[]).expect("empty").is_none());
        let named = pb::Schema {
            fields: vec![pb::SchemaField {
                name: Some("args".into()),
                ty: string(),
                ..Default::default()
            }],
            ..Default::default()
        }
        .encode_to_vec();
        assert_eq!(
            decode_driver_schema(&named).expect("decodes").fields.len(),
            1
        );
        assert!(decode_state_schema(&named).expect("decodes").is_some());
    }

    #[test]
    fn an_unparsable_version_is_refused() {
        for bad in ["", "0.17", "v0.17.0", "zero"] {
            let msg = refusal(Some(bad));
            assert!(
                msg.contains(&format!(
                    "reports ABI version {bad:?}, which is not a version"
                )),
                "{msg}"
            );
        }
    }

    /// A functions handle no test calls: D11 fails before any call.
    struct NeverCalled;

    impl crate::abi::StablePluginFunctions for NeverCalled {
        extern "C" fn invoke<'a>(
            &'a self,
            method: u32,
            _name: stabby::string::String,
            _req: SVec<u8>,
        ) -> stabby::future::DynFutureUnsync<'a, SVec<u8>> {
            dynify(stabby::boxed::Box::new(async move {
                panic!("method {method} called on a plugin whose load must have failed")
            }))
        }
    }

    fn handle() -> Option<DynPluginFunctions> {
        Some(dynify(stabby::boxed::Box::new(NeverCalled)))
    }

    fn named(name: &str, meta: &[u8]) -> NamedFunction {
        NamedFunction {
            name: name.into(),
            meta: SVec::from(meta),
        }
    }

    fn signature() -> pb::FnSignature {
        convert_stabby::fn_signature_to_pb(&hcore::htvalue::signature::FnSignature {
            positional: vec![],
            named: vec![],
            variadic: None,
            returns: hcore::htvalue::signature::ParamType::String,
        })
        .expect("encode")
    }

    /// D11: metadata the host cannot decode fails the plugin's load, naming the
    /// plugin and the function — it used to be dropped, and the function then
    /// surfaced as "no function" in some BUILD file.
    #[test]
    fn undecodable_function_metadata_fails_load() {
        let err = decode_functions("gen", vec![named("rule", &[0xff, 0xff, 0xff])], handle())
            .err()
            .expect("undecodable metadata must fail the load");
        let msg = format!("{err:#}");
        assert!(msg.contains("plugin \"gen\""), "{msg}");
        assert!(msg.contains("gen.rule"), "{msg}");
    }

    /// D11: a function whose metadata carries no signature fails the load too;
    /// the host cannot validate a call against nothing.
    #[test]
    fn function_without_signature_fails_load() {
        let meta = pb::FunctionDef {
            name: Some("rule".into()),
            ..Default::default()
        }
        .encode_to_vec();
        let err = decode_functions("gen", vec![named("rule", &meta)], handle())
            .err()
            .expect("a missing signature must fail the load");
        let msg = format!("{err:#}");
        assert!(msg.contains("gen.rule"), "{msg}");
        assert!(msg.contains("missing field FunctionDef.signature"), "{msg}");

        // Functions without a handle to call them through fail as well.
        let meta = pb::FunctionDef {
            name: Some("rule".into()),
            signature: signature().into(),
            ..Default::default()
        }
        .encode_to_vec();
        let err = decode_functions("gen", vec![named("rule", &meta)], None)
            .err()
            .expect("functions without a handle must fail the load");
        assert!(format!("{err:#}").contains("no function handle"), "{err:#}");

        // The well-formed case decodes, signature and all.
        let defs = decode_functions("gen", vec![named("rule", &meta)], handle()).expect("decodes");
        assert_eq!(defs.len(), 1);
        assert_eq!(defs[0].signature.render("rule"), "rule() -> string");
    }

    /// A run input's hashout crosses to the guest. Without it a guest driver
    /// reading `content.hashout()` sees `""`, which in-process tests never do.
    #[test]
    fn a_managed_input_sends_its_hashout() {
        struct Hashed;
        impl hcore::hartifactcontent::Content for Hashed {
            fn reader(&self) -> anyhow::Result<Box<dyn std::io::Read>> {
                anyhow::bail!("unused")
            }
            fn walk(
                &self,
            ) -> anyhow::Result<
                Box<dyn Iterator<Item = anyhow::Result<hcore::hartifactcontent::WalkEntry>> + '_>,
            > {
                anyhow::bail!("unused")
            }
            fn hashout(&self) -> anyhow::Result<String> {
                Ok("abc123".to_string())
            }
        }
        let mi = ManagedRunInput {
            input: hplugin::driver::RunInput {
                artifact: inputartifact::InputArtifact {
                    r#type: inputartifact::Type::Dep,
                    origin_id: "image".to_string(),
                    content: Arc::new(Hashed),
                },
                // Its own hash crosses whatever this says.
                hash: hplugin::driver::InputHash::KeyedOnInputs("hashin:1".into()),
                origin_id: "image".to_string(),
                source_addr: hmodel::htaddr::parse_addr("//app:img").expect("addr"),
                filters: vec![],
                annotations: Default::default(),
            },
            list_path: None,
            unpack_root: std::path::PathBuf::from("/unused"),
            stage: None,
        };
        let wire = managed_input_to_pb(&mi).expect("an input");
        assert_eq!(wire.hashout.as_deref(), Some("abc123"));
        // No file list (a Support input's shape) crosses as absent, not `""`,
        // which the guest refuses as malformed.
        assert_eq!(wire.list_path, None);
    }

    /// A cdylib driver never sees where its target was declared (I1, E8):
    /// moving the declaration leaves the bytes it parses unchanged.
    #[test]
    fn a_driver_parse_request_carries_no_spec_source() {
        let at = |line: u32| {
            let mut spec = hplugin::provider::TargetSpec {
                addr: hmodel::htaddr::parse_addr("//p:t").expect("addr"),
                driver: "exec".to_string(),
                ..Default::default()
            };
            let span = hplugin::diagnostic::Span {
                start_line: line,
                start_col: 1,
                end_line: line + 2,
                end_col: 2,
            };
            spec.source = Some(
                hplugin::provider::SpecSource::checked("p/BUILD".into(), span).expect("source"),
            );
            let spec = Arc::new(spec);
            // The provider-to-host form keeps it: that direction is D3's.
            assert!(convert_stabby::target_spec_to_pb(&spec).source.is_set());
            parse_request_to_pb(
                ParseRequest {
                    request_id: "r".to_string(),
                    target_spec: spec,
                },
                "exec",
            )
        };
        let first = at(3);
        let wire = first.target_spec.as_option().expect("target_spec");
        assert!(
            !wire.source.is_set(),
            "source left out of the parse request"
        );
        assert_eq!(wire.driver.as_deref(), Some("exec"));
        assert_eq!(first.driver.as_deref(), Some("exec"));
        assert_eq!(
            encode_svec(&first).as_slice(),
            encode_svec(&at(9)).as_slice(),
            "a moved declaration sends the same bytes"
        );
    }

    /// `parse_request_never_carries_meta` (I1), the wire half: the parse
    /// request a cdylib driver gets has the request id, the spec and the
    /// driver's name, and no field for the metadata. Both destructurings are
    /// exhaustive, so a field added to either `ParseRequest` stops this
    /// compiling. The spec it carries has no metadata either: `TargetMeta`
    /// travels on `GetResponse`, which only a provider answers.
    #[test]
    fn parse_request_never_carries_meta() {
        let spec = Arc::new(hplugin::provider::TargetSpec {
            addr: hmodel::htaddr::Addr::new(PkgBuf::from("p"), "t".into(), Default::default()),
            driver: "exec".into(),
            ..Default::default()
        });
        let req = ParseRequest {
            request_id: "r".to_string(),
            target_spec: Arc::clone(&spec),
        };
        let ParseRequest {
            request_id: _,
            target_spec: _,
        } = &req;
        let wire = parse_request_to_pb(req, "exec");
        let pb::ParseRequest {
            request_id: _,
            target_spec,
            driver: _,
            __buffa_unknown_fields: _,
        } = &wire;
        assert!(target_spec.as_option().is_some(), "the spec crosses");
        // Nothing else on the wire: no unknown field a newer host could have
        // slipped the metadata into.
        let back =
            plugin_abi::decode::<pb::ParseRequest>(encode_svec(&wire).as_slice()).expect("decode");
        assert!(back.__buffa_unknown_fields.is_empty());
        drop(spec);
    }

    fn addr() -> pb::Addr {
        pb::Addr {
            package: Some("p".into()),
            name: Some("t".into()),
            ..Default::default()
        }
    }

    /// A plugin built before ABI 0.13 sends no `facts`: every fact must decode
    /// as unknown, never as "no labels", or every label selection would
    /// silently skip its targets. One driver name decodes to one shared `Arc`
    /// across a `list` call.
    #[test]
    fn old_plugin_listing_decodes_unknown_and_drivers_are_interned() {
        let mut decode = list_item_decoder();
        let old = pb::ListResponse {
            addr: addr().into(),
            ..Default::default()
        };
        let item = decode(&old.encode_to_vec()).expect("decoding a ListResponse");
        assert!(item.facts.is_unknown());

        let with = |driver: &str| pb::ListResponse {
            addr: addr().into(),
            facts: pb::ListedFacts {
                labels: pb::StringSet::default().into(),
                driver: Some(driver.to_string()),
                has_codegen: Some(false),
                ..Default::default()
            }
            .into(),
            ..Default::default()
        };
        let a = decode(&with("bash").encode_to_vec()).expect("decode");
        let b = decode(&with("bash").encode_to_vec()).expect("decode");
        assert_eq!(a.facts.labels(), Some(&[][..]));
        assert_eq!(a.facts.has_codegen(), Some(false));
        let (Some(da), Some(db)) = (a.facts.driver(), b.facts.driver()) else {
            panic!("driver should be known");
        };
        // Both borrow from the same allocation: one `Arc` per driver name.
        assert!(
            std::ptr::eq(da.as_ptr(), db.as_ptr()),
            "one Arc per driver name per list call"
        );
    }

    /// C33: a malformed nested `ListedFacts` fails the item, so the `list`.
    #[test]
    fn malformed_listed_facts_fails_the_item() {
        // Field 1 (`addr`), then field 4 (`facts`) two bytes long:
        // `has_codegen`'s tag, then a varint running past the message's end.
        use buffa::encoding::{Tag, WireType};
        use buffa::types::put_len_delimited_header;
        let addr = addr().encode_to_vec();
        let mut wire = Vec::new();
        put_len_delimited_header(1, addr.len() as u64, &mut wire);
        wire.extend_from_slice(&addr);
        let mut facts = Vec::new();
        Tag::new(3, WireType::Varint).encode(&mut facts);
        facts.push(0xFF); // a continuation bit with nothing after it
        put_len_delimited_header(4, facts.len() as u64, &mut wire);
        wire.extend_from_slice(&facts);
        assert!(list_item_decoder()(&wire).is_err());
    }

    /// A listing with no `addr` lists no target: an error, not the root
    /// package's empty-named target.
    #[test]
    fn a_listing_without_an_addr_fails_the_item() {
        let err = list_item_decoder()(&pb::ListResponse::default().encode_to_vec())
            .err()
            .expect("no addr");
        assert!(
            format!("{err:#}").contains("missing field ListResponse.addr"),
            "{err:#}"
        );
    }

    /// Env var naming the fake supervisor binary for
    /// [`supervisor_first_child_process`]; unset under a normal run.
    const SUPERVISOR_FIRST_CHILD_ENV: &str = "HEPH_TEST_SUPERVISOR_FIRST_CHILD";

    /// The child half of the test below: a host process whose supervisor is set
    /// up but not started (it starts lazily, at the first child), loading a
    /// library. Its own process, because the supervisor is a process-global.
    #[test]
    fn supervisor_first_child_process() {
        let Some(exe) = std::env::var_os(SUPERVISOR_FIRST_CHILD_ENV) else {
            return;
        };
        hproc::process_supervisor::init_with_exe(exe.into()).expect("init");
        assert_eq!(
            hproc::process_supervisor::sidecar_pid(),
            None,
            "init must not start the supervisor"
        );
        // There is no such library, so the open is where the load ends: what is
        // started by then was started before it.
        let runtime = tokio::runtime::Runtime::new().expect("runtime");
        let missing = std::path::Path::new("/nonexistent/plugin");
        let err = load(
            missing,
            &convert_stabby::CreateConfig::new("/", "/", "p", Default::default()),
            runtime.handle().clone(),
            FunctionSlot::new(),
            None,
        )
        .err()
        .expect("there is no such library");
        assert!(format!("{err:#}").contains("dlopen plugin"), "{err:#}");
        assert!(
            hproc::process_supervisor::sidecar_pid().is_some(),
            "the library was opened before the supervisor was started"
        );
        println!("SUPERVISOR_FIRST_DONE");
    }

    /// A library runs code as it is opened, and may start a process from there
    /// on. The host sees such a process only once it is reported, so its lazy
    /// supervisor must run before the first library is opened, not at the
    /// host's own first child, which may come later.
    #[test]
    fn the_supervisor_runs_before_a_library_is_opened() {
        use std::os::unix::fs::PermissionsExt as _;
        let dir = tempfile::tempdir().expect("tempdir");
        let exe = dir.path().join("fake-supervisor");
        // Stands in for `heph __supervisor --ipc-fd N`: holds its socket end
        // until the host's end closes.
        std::fs::write(&exe, "#!/bin/sh\neval \"exec cat <&$3 >/dev/null\"\n")
            .expect("write fake supervisor");
        std::fs::set_permissions(&exe, std::fs::Permissions::from_mode(0o755))
            .expect("chmod fake supervisor");
        let out = std::process::Command::new(std::env::current_exe().expect("current_exe"))
            .args([
                "--exact",
                "load_stable::tests::supervisor_first_child_process",
                "--nocapture",
                "--test-threads=1",
            ])
            .env(SUPERVISOR_FIRST_CHILD_ENV, &exe)
            .env_remove("heph_DISABLE_REAPER")
            .stdin(std::process::Stdio::null())
            .output()
            .expect("run the child");
        let stdout = String::from_utf8_lossy(&out.stdout);
        let stderr = String::from_utf8_lossy(&out.stderr);
        assert!(
            out.status.success() && stdout.contains("SUPERVISOR_FIRST_DONE"),
            "the child failed ({}):\nstdout:\n{stdout}\nstderr:\n{stderr}",
            out.status
        );
    }

    /// A plugin's `exited` frame fires the run's exit hook the moment the
    /// host reads it, before the run's result arrives, and only once however
    /// many such frames the plugin sends.
    #[test]
    fn drain_run_fires_the_exit_hook_once_on_the_exited_frame() {
        let exited = pb::RunOutFrame {
            msg: Some(pb::run_out_frame::Msg::Exited(true)),
            ..Default::default()
        };
        let fires = std::sync::Arc::new(std::sync::atomic::AtomicUsize::new(0));
        // How many times the hook had fired when the stream reached frame `i`.
        let seen = std::sync::Arc::new(std::sync::Mutex::new(Vec::new()));
        let hook = {
            let fires = std::sync::Arc::clone(&fires);
            hplugin::driver::ToolExited::new(move || {
                fires.fetch_add(1, std::sync::atomic::Ordering::SeqCst);
            })
        };
        let frames = vec![
            exited.clone(),
            exited,
            pb::RunOutFrame {
                msg: Some(pb::ManagedRunResponse::default().into()),
                ..Default::default()
            },
        ];
        let stream = item_stream(frames.into_iter().map({
            let (fires, seen) = (std::sync::Arc::clone(&fires), std::sync::Arc::clone(&seen));
            move |f| {
                seen.lock()
                    .expect("lock")
                    .push(fires.load(std::sync::atomic::Ordering::SeqCst));
                encode_svec(&f)
            }
        }));
        let (tx, _rx) = tokio::sync::mpsc::channel(RELAY_QUEUE);
        drain_run(stream, &tx, None, Some(hook)).expect("the run's result");
        // Fired on reading the first frame, before the result; never again.
        assert_eq!(*seen.lock().expect("lock"), vec![0, 1, 1]);
        assert_eq!(fires.load(std::sync::atomic::Ordering::SeqCst), 1);
    }

    /// A run response's `host_paths` is validated again on the host side of
    /// the seam: a plugin that skips the SDK's check, or one built against
    /// another version of it, cannot hand the engine a list of the wrong
    /// shape. Each refused list fails the run with what is wrong with it; an
    /// accepted one arrives deduplicated and sorted.
    #[test]
    fn drain_run_refuses_a_bad_host_path_list() {
        fn drain(host_paths: Vec<String>) -> anyhow::Result<ManagedRunResponse> {
            let frame = pb::RunOutFrame {
                msg: Some(
                    pb::ManagedRunResponse {
                        host_paths,
                        ..Default::default()
                    }
                    .into(),
                ),
                ..Default::default()
            };
            let (tx, _rx) = tokio::sync::mpsc::channel(RELAY_QUEUE);
            drain_run(
                item_stream(std::iter::once(encode_svec(&frame))),
                &tx,
                None,
                None,
            )
        }

        let many = |k: usize| (0..k).map(|i| format!("/nix/store/p{i}")).collect();
        // (case, list, what the error says)
        let refused: Vec<(&str, Vec<String>, &str)> = vec![
            ("relative", vec!["nix/store/x".into()], "is not absolute"),
            (
                "dot-dot",
                vec!["/nix/store/x/../y".into()],
                "is not normalized",
            ),
            ("empty", vec![String::new()], "is empty"),
            ("NUL byte", vec!["/nix/store/x\0y".into()], "NUL byte"),
            (
                "65 paths",
                many(hplugin::driver::MAX_HOST_PATHS + 1),
                "65 host paths declared, at most 64",
            ),
        ];
        for (case, list, says) in refused {
            let Err(err) = drain(list) else {
                panic!("{case}: accepted");
            };
            let msg = format!("{err:#}");
            assert!(
                msg.contains("decoding the run's host_paths") && msg.contains(says),
                "{case}: expected {says:?} in {msg}"
            );
        }

        let ok = drain(vec![
            "/nix/store/b".into(),
            "/nix/store/a/".into(),
            "/nix/store/b".into(),
        ])
        .expect("a good list decodes");
        let got: Vec<&str> = ok.host_paths.iter().map(|p| p.as_str()).collect();
        assert_eq!(got, ["/nix/store/a", "/nix/store/b"]);
    }
}
