//! How the engine uses plugin hosts, tested with fake hosts that a test builtin
//! registers.

use std::collections::BTreeMap;
use std::sync::Mutex;
use std::sync::atomic::{AtomicUsize, Ordering};

use serde_json::json;

use super::*;
use crate::engine::Config;
use crate::engine::driver::{
    ApplyTransitiveRequest, ApplyTransitiveResponse, ConfigRequest, ConfigResponse, DriverSchema,
    ParseRequest, ParseResponse, RunRequest, RunResponse,
};
use crate::engine::plugin_manifest::{ManifestOrigin, parse_manifest_bytes};
use hcore::hasync::Cancellable;
use hcore::htvalue::signature::FnSignature;
use hplugin::function::{FnArgs, FnCallContext, FnOutcome, PluginFn, PluginFnDef};

mod chain;
mod loading;

const SRC: &str = "m.json";
const SUM: &str = "sha256:0000000000000000000000000000000000000000000000000000000000000000";

/// Counts drops of the component it is part of.
struct DropCount(Option<Arc<AtomicUsize>>);

impl Drop for DropCount {
    fn drop(&mut self) {
        if let Some(n) = &self.0 {
            n.fetch_add(1, Ordering::SeqCst);
        }
    }
}

struct NullFn(#[expect(dead_code, reason = "held for its Drop")] DropCount);

#[async_trait::async_trait]
impl PluginFn for NullFn {
    async fn call(&self, _: &FnCallContext<'_>, _: FnArgs) -> anyhow::Result<FnOutcome> {
        Ok(hcore::htvalue::Value::Null().into())
    }
}

struct NamedDriver;

#[async_trait::async_trait]
impl hplugin::driver::Driver for NamedDriver {
    fn config(&self, _req: ConfigRequest) -> anyhow::Result<ConfigResponse> {
        Ok(ConfigResponse {
            name: String::new(),
        })
    }
    fn schema(&self) -> DriverSchema {
        DriverSchema::default()
    }
    async fn parse(
        &self,
        _req: ParseRequest,
        _ctoken: &(dyn Cancellable + Send + Sync),
    ) -> anyhow::Result<ParseResponse> {
        anyhow::bail!("not under test")
    }
    async fn apply_transitive(
        &self,
        _req: ApplyTransitiveRequest,
        _ctoken: &(dyn Cancellable + Send + Sync),
    ) -> anyhow::Result<ApplyTransitiveResponse> {
        anyhow::bail!("not under test")
    }
    async fn run<'a, 'io>(
        &self,
        _req: RunRequest<'a, 'io>,
        _ctoken: &(dyn Cancellable + Send + Sync),
    ) -> anyhow::Result<RunResponse> {
        anyhow::bail!("not under test")
    }
    async fn run_shell<'a, 'io>(
        &self,
        _req: RunRequest<'a, 'io>,
        _ctoken: &(dyn Cancellable + Send + Sync),
    ) -> anyhow::Result<RunResponse> {
        anyhow::bail!("not under test")
    }
}

/// Parts holding exactly `kinds` (providers, drivers or functions); each
/// function counts its drop into `drops`.
pub(crate) fn parts(kinds: &[ComponentKind], drops: Option<&Arc<AtomicUsize>>) -> PluginParts {
    let mut parts = PluginParts::default();
    for kind in kinds {
        match kind {
            ComponentKind::Drivers => parts = parts.with_driver(Box::new(NamedDriver)),
            ComponentKind::Functions => {
                parts.functions.push(PluginFnDef {
                    name: "f".to_owned(),
                    signature: FnSignature {
                        positional: vec![],
                        named: vec![],
                        variadic: None,
                        returns: hcore::htvalue::signature::ParamType::String,
                    },
                    doc: String::new(),
                    func: Arc::new(NullFn(DropCount(drops.cloned()))),
                });
            }
            ComponentKind::Providers => {
                parts = parts.with_provider(Box::new(
                    crate::engine::fault_provider::FaultProvider::new(
                        vec![],
                        crate::engine::fault_provider::Faults::default(),
                    )
                    .expect("provider"),
                ));
            }
            ComponentKind::Presenters => {
                parts = parts.with_presenters(vec![Arc::new(NullPresenter)]);
            }
            ComponentKind::Sources => parts = parts.with_sources(vec![Arc::new(NullSource)]),
            ComponentKind::CacheBackends => {
                parts = parts.with_cache_backends(vec![Arc::new(
                    crate::engine::cache_backend_registry::tests::DeclOnly {
                        name: "b",
                        schemes: vec!["fake".to_owned()],
                        accepts: Vec::new(),
                    },
                )]);
            }
            ComponentKind::Runners => parts.runners.push(Arc::new(NullRunner)),
            // Each test has hosts of its own.
            ComponentKind::Hosts => {}
            other => panic!("no fake for {other}"),
        }
    }
    parts
}

/// A runner that changes nothing.
struct NullRunner;

#[async_trait::async_trait]
impl hexecrunner::registry::ExecRunner for NullRunner {
    fn name(&self) -> &str {
        "null"
    }
    async fn prepare(
        &self,
        _: &hexecrunner::registry::RunnerCtx<'_>,
        spec: hexecrunner::SpecRewrite,
    ) -> anyhow::Result<hexecrunner::SpecRewrite> {
        Ok(spec)
    }
}

/// A presenter that renders nothing.
struct NullPresenter;

#[async_trait::async_trait]
impl hplugin::credential::CredentialPresenter for NullPresenter {
    fn name(&self) -> &str {
        "p"
    }
    fn declaration(&self) -> hplugin::credential::PresenterDecl {
        hplugin::credential::PresenterDecl::default()
    }
    async fn present(
        &self,
        _: &hplugin::credential::PresentRequest,
    ) -> anyhow::Result<hplugin::credential::Rendered> {
        Ok(hplugin::credential::Rendered::default())
    }
}

/// A source that never applies.
struct NullSource;

#[async_trait::async_trait]
impl hplugin::credential::source::CredentialSource for NullSource {
    fn name(&self) -> &str {
        "s"
    }
    async fn yields(
        &self,
        _: &serde_json::Value,
        _: &[hplugin::credential::source::MaterialKindDecl],
    ) -> anyhow::Result<hplugin::credential::source::Yield> {
        Ok(hplugin::credential::source::Yield::Deferred)
    }
    async fn probe(
        &self,
        _: &dyn hplugin::credential::source::SourceContext,
        _: &serde_json::Value,
    ) -> anyhow::Result<hplugin::credential::source::ProbeOutcome> {
        anyhow::bail!("never probed")
    }
    async fn acquire(
        &self,
        _: &dyn hplugin::credential::source::SourceContext,
        _: &serde_json::Value,
    ) -> anyhow::Result<hplugin::credential::source::Acquired> {
        anyhow::bail!("never acquired")
    }
}

/// What one `instantiate` received.
pub(crate) struct Call {
    pub(crate) plugin: String,
    entries: Vec<(ComponentKind, String)>,
    options: Options,
    version: String,
    manifest: String,
    pub(crate) tree: Arc<PluginAssets>,
}

pub(crate) type Returns = Box<dyn Fn(&HostedSource) -> anyhow::Result<PluginParts> + Send + Sync>;

/// A host producing `components`, accepting `requires` 1 only, returning what
/// `returns` builds, and recording each call (and its name into `order`).
pub(crate) struct FakeHost {
    name: String,
    components: Vec<ComponentKind>,
    returns: Returns,
    calls: Mutex<Vec<Call>>,
    order: Arc<Mutex<Vec<String>>>,
}

impl FakeHost {
    pub(crate) fn new(name: &str, components: &[ComponentKind], returns: Returns) -> Arc<Self> {
        Self::ordered(name, components, returns, &Arc::default())
    }

    pub(crate) fn ordered(
        name: &str,
        components: &[ComponentKind],
        returns: Returns,
        order: &Arc<Mutex<Vec<String>>>,
    ) -> Arc<Self> {
        Arc::new(Self {
            name: name.to_owned(),
            components: components.to_vec(),
            returns,
            calls: Mutex::default(),
            order: Arc::clone(order),
        })
    }

    /// Returns exactly the kinds of the entries it is given.
    pub(crate) fn echo(name: &str, components: &[ComponentKind]) -> Arc<Self> {
        Self::new(name, components, echo())
    }

    pub(crate) fn calls(&self) -> std::sync::MutexGuard<'_, Vec<Call>> {
        self.calls.lock().expect("calls")
    }
}

pub(crate) fn echo() -> Returns {
    Box::new(|s: &HostedSource| {
        let kinds: Vec<_> = s.entries.iter().map(|e| e.kind).collect();
        Ok(parts(&kinds, None))
    })
}

fn returns(kinds: &'static [ComponentKind]) -> Returns {
    Box::new(move |_: &HostedSource| Ok(parts(kinds, None)))
}

impl PluginHost for FakeHost {
    fn check_requires(&self, _plugin: &str, requires: &serde_json::Value) -> anyhow::Result<()> {
        match requires.as_u64() {
            Some(1) => Ok(()),
            Some(n) => anyhow::bail!(
                "requires {} level {n}; this heph provides 1. Upgrade heph",
                self.name
            ),
            None => anyhow::bail!(
                "requires {} level {requires}, which is not a number",
                self.name
            ),
        }
    }

    fn components(&self) -> &[ComponentKind] {
        &self.components
    }

    fn requires_summary(&self) -> String {
        "level 1".to_owned()
    }

    fn instantiate(&self, init: &PluginInit, source: HostedSource) -> anyhow::Result<PluginParts> {
        self.order.lock().expect("order").push(self.name.clone());
        let out = (self.returns)(&source);
        self.calls().push(Call {
            plugin: init.name.clone(),
            entries: source
                .entries
                .iter()
                .map(|e| (e.kind, e.path.as_str().to_owned()))
                .collect(),
            options: source.options,
            version: source.version,
            manifest: source.manifest,
            tree: source.tree,
        });
        out
    }
}

/// Counts every fetch; returns an empty tree.
#[derive(Default)]
struct CountingFetch(AtomicUsize);

impl StartupFetch for CountingFetch {
    fn fetch(&self, _: &Manifest, _: &[Selected<'_>]) -> anyhow::Result<PluginAssets> {
        self.0.fetch_add(1, Ordering::SeqCst);
        Ok(PluginAssets::default())
    }
}

struct Fixture {
    engine: Engine,
    _dir: tempfile::TempDir,
    _rt: tokio::runtime::EnterGuard<'static>,
}

/// An engine with builtin plugins `a` and `b` registering the given hosts
/// as `a.<local>` / `b.<local>`.
fn fixture(hosts: Vec<(&str, &str, Arc<FakeHost>)>) -> Fixture {
    let rt = crate::engine::test_rt_enter();
    let dir = tempfile::tempdir().expect("tempdir");
    let mut engine = Engine::new(Config::for_tests(dir.path())).expect("engine");
    let mut by_plugin: BTreeMap<&str, Vec<HostDef>> = BTreeMap::new();
    for (plugin, local, host) in hosts {
        by_plugin.entry(plugin).or_default().push(HostDef {
            local: local.to_owned(),
            host,
        });
    }
    for (plugin, defs) in by_plugin {
        engine
            .register_plugin(plugin, |_| {
                Ok(PluginParts {
                    hosts: defs,
                    ..Default::default()
                })
            })
            .expect("register host plugin");
    }
    Fixture {
        engine,
        _dir: dir,
        _rt: rt,
    }
}

fn host(name: &str) -> serde_json::Value {
    json!({"name": name, "requires": 1})
}

/// Plugin `name` with a file asset `lib`, entries as given, default host `h`.
fn manifest(name: &str, h: Option<&str>, entries: serde_json::Value) -> Manifest {
    let mut v = json!({
        "manifest": 1, "name": name, "version": "1.0.0",
        "entries": entries,
        "assets": {"lib": [{"url": "lib", "checksum": SUM}]}
    });
    if let Some(h) = h {
        v["host"] = host(h);
    }
    parse_manifest_bytes(v.to_string().as_bytes(), SRC, ManifestOrigin::Url).expect("manifest")
}

fn pending(manifest: Manifest) -> PendingPlugin {
    PendingPlugin {
        manifest,
        base: ManifestBase::Url("https://h/p.json".to_owned()),
        options: Options::new(),
        remote_cache_writes: false,
    }
}

impl Fixture {
    fn load(&mut self, manifests: Vec<Manifest>, fetch: &CountingFetch) -> anyhow::Result<()> {
        self.engine.load_manifest_plugins(
            manifests.into_iter().map(pending).collect(),
            &Platform::new("linux", "amd64"),
            fetch,
        )
    }

    fn load_err(&mut self, manifests: Vec<Manifest>) -> (String, usize) {
        let fetch = CountingFetch::default();
        let err = self
            .load(manifests, &fetch)
            .expect_err("load should be refused");
        (format!("{err:#}"), fetch.0.load(Ordering::SeqCst))
    }

    /// Whether anything of plugin `x` is registered.
    fn registered(&self, plugin: &str) -> bool {
        self.engine.plugins.contains_key(plugin)
            || self.engine.plugin_trees.contains_key(plugin)
            || self.engine.drivers_by_name.contains_key(plugin)
            || self.engine.providers_by_name.contains_key(plugin)
    }
}

use ComponentKind::{Drivers, Functions, Providers};

fn pre(rest: &str) -> String {
    format!("plugin \"x\" 1.0.0 (manifest {SRC}): {rest}")
}

#[test]
fn host_checks_before_fetch() {
    let only_functions = || FakeHost::echo("a.s", &[Functions]);
    let mut f = fixture(vec![("a", "s", only_functions())]);

    // Unknown host name.
    let (err, fetched) = f.load_err(vec![manifest(
        "x",
        Some("b.nope"),
        json!({"functions": "lib"}),
    )]);
    assert_eq!(
        err,
        pre(
            "entries.functions needs host \"b.nope\", which is not registered. Add the plugin \"b\" to .hephconfig, before or after this one"
        )
    );
    assert_eq!(fetched, 0);

    // A requires the host refuses.
    let mut m = manifest("x", Some("a.s"), json!({"functions": "lib"}));
    m.host.as_mut().expect("host").requires = json!(2);
    m.entries[0].host.requires = json!(2);
    let (err, fetched) = f.load_err(vec![m]);
    assert_eq!(
        err,
        format!(
            "plugin \"x\" 1.0.0 (manifest {SRC}) requires a.s level 2; this heph provides 1. \
             Upgrade heph"
        )
    );
    assert_eq!(fetched, 0);

    // A requires of the wrong JSON type.
    let mut m = manifest("x", Some("a.s"), json!({"functions": "lib"}));
    m.entries[0].host.requires = json!("1");
    let (err, fetched) = f.load_err(vec![m]);
    assert_eq!(
        err,
        format!(
            "plugin \"x\" 1.0.0 (manifest {SRC}) requires a.s level \"1\", which is not a number"
        )
    );
    assert_eq!(fetched, 0);

    // A known kind the host cannot produce.
    let (err, fetched) = f.load_err(vec![manifest(
        "x",
        Some("a.s"),
        json!({"providers": "lib", "functions": "lib"}),
    )]);
    assert_eq!(
        err,
        pre("entries.providers runs on host \"a.s\", which provides only: functions")
    );
    assert_eq!(fetched, 0);

    // A duplicate plugin name: against a builtin, and between manifests.
    let (err, fetched) = f.load_err(vec![manifest(
        "a",
        Some("a.s"),
        json!({"functions": "lib"}),
    )]);
    assert!(
        err.starts_with("plugin name \"a\" is taken twice: by builtin plugin \"a\""),
        "{err}"
    );
    assert_eq!(fetched, 0);
    let (err, fetched) = f.load_err(vec![
        manifest("x", Some("a.s"), json!({"functions": "lib"})),
        manifest("x", Some("a.s"), json!({"functions": "lib"})),
    ]);
    assert_eq!(
        err,
        format!(
            "plugin name \"x\" is taken twice: by plugin \"x\" 1.0.0 (manifest {SRC}), and by \
             plugin \"x\" 1.0.0 (manifest {SRC}). Plugin names are unique across builtins and \
             cdylibs; rename one of them"
        )
    );
    // Nothing is wrong with the first, so it goes on; the second is not fetched.
    assert_eq!(fetched, 1);
    assert!(f.registered("x"));
}

/// An entry of a kind this heph does not know is skipped: its host, which
/// this heph does not have either, is never asked for, and the plugin's other
/// entry loads.
#[test]
fn unknown_kind_is_skipped_and_the_rest_loads() {
    let a = FakeHost::echo("a.s", &[Functions]);
    let mut f = fixture(vec![("a", "s", Arc::clone(&a))]);
    let m = manifest(
        "x",
        Some("a.s"),
        json!({
            "functions": "lib",
            "widgets": {"host": host("b.nope"), "path": "lib"}
        }),
    );
    f.load(vec![m], &CountingFetch::default()).expect("load");
    assert!(f.registered("x"));
    assert_eq!(a.calls()[0].entries, vec![(Functions, "lib".to_owned())]);
}

/// A plugin with only kinds this heph does not know loads and provides
/// nothing: no host runs, even one that is not registered here.
#[test]
fn only_unknown_kinds_load_as_an_empty_plugin() {
    let a = FakeHost::echo("a.s", &[Functions]);
    let mut f = fixture(vec![("a", "s", Arc::clone(&a))]);
    f.load(
        vec![
            manifest("x", Some("b.nope"), json!({"widgets": "lib"})),
            manifest("y", Some("a.s"), json!({"functions": "lib"})),
        ],
        &CountingFetch::default(),
    )
    .expect("load");
    assert!(f.registered("x") && f.registered("y"));
    let calls = a.calls();
    assert_eq!(calls.len(), 1, "only y runs on a host");
    assert_eq!(calls[0].plugin, "y");
}

/// A kind that this heph does not know, or that is off on the connection, is not
/// reported as missing. Of the kinds that are on, every one that differs is
/// named.
#[test]
fn kinds_compared_over_on() {
    use ComponentKind::Hooks;
    let load = |left_out: &'static [ComponentKind]| {
        let returns: Returns = Box::new(move |_: &HostedSource| {
            let mut parts = parts(&[Functions], None);
            parts.left_out = left_out.iter().map(|k| (*k, "off".to_owned())).collect();
            Ok(parts)
        });
        let host = FakeHost::new("a.s", &[Functions, Drivers, Hooks], returns);
        let mut f = fixture(vec![("a", "s", host)]);
        let listed = json!({
            "functions": "lib", "drivers": "lib", "hooks": "lib", "of_a_later_heph": {"any": 1},
        });
        let why = f
            .load(
                vec![manifest("x", Some("a.s"), listed)],
                &CountingFetch::default(),
            )
            .err()
            .map(|why| why.to_string());
        assert_eq!(f.registered("x"), why.is_none());
        why
    };
    assert_eq!(load(&[Drivers, Hooks]), None);
    let missing = |kinds: &str| {
        Some(pre(&format!(
            "entries.{kinds} runs on a.s, which returned none"
        )))
    };
    assert_eq!(load(&[Hooks]), missing("drivers"));
    assert_eq!(load(&[]), missing("drivers, hooks"));
}

#[test]
fn returned_parts_exact_both_ways() {
    // Returns drivers for entries listing only functions.
    let mut f = fixture(vec![(
        "a",
        "s",
        FakeHost::new("a.s", &[Functions, Drivers], returns(&[Functions, Drivers])),
    )]);
    let (err, _) = f.load_err(vec![manifest(
        "x",
        Some("a.s"),
        json!({"functions": "lib"}),
    )]);
    assert_eq!(
        err,
        format!(
            "plugin \"x\" (host a.s, manifest {SRC}) returned drivers, which none of its entries \
             on a.s lists"
        )
    );
    assert!(!f.registered("x"));

    // Returns no functions for entries listing functions.
    let mut f = fixture(vec![(
        "a",
        "s",
        FakeHost::new("a.s", &[Functions, Drivers], returns(&[Drivers])),
    )]);
    let (err, _) = f.load_err(vec![manifest(
        "x",
        Some("a.s"),
        json!({"drivers": "lib", "functions": "lib"}),
    )]);
    assert_eq!(
        err,
        pre("entries.functions runs on a.s, which returned none")
    );
    assert!(!f.registered("x"));
}

/// The credential and cache-backend kinds must match their entries exactly, as
/// the others must: returned and unlisted is refused, listed and not returned
/// is refused, listed and returned loads.
#[test]
fn returned_parts_exact_both_ways_credential_and_cache_kinds() {
    use ComponentKind::{CacheBackends, Presenters, Sources};
    for kind in [Presenters, Sources, CacheBackends] {
        let both: &'static [ComponentKind] = match kind {
            Presenters => &[Functions, Presenters],
            Sources => &[Functions, Sources],
            _ => &[Functions, CacheBackends],
        };

        // Returns `kind` for entries listing only functions.
        let mut f = fixture(vec![("a", "s", FakeHost::new("a.s", both, returns(both)))]);
        let (err, _) = f.load_err(vec![manifest(
            "x",
            Some("a.s"),
            json!({"functions": "lib"}),
        )]);
        assert_eq!(
            err,
            format!(
                "plugin \"x\" (host a.s, manifest {SRC}) returned {}, which none of its entries \
                 on a.s lists",
                kind.key()
            )
        );
        assert!(!f.registered("x"));

        // Returns no `kind` for entries listing it.
        let mut f = fixture(vec![(
            "a",
            "s",
            FakeHost::new("a.s", both, returns(&[Functions])),
        )]);
        let mut entries = json!({"functions": "lib"});
        entries[kind.key()] = json!("lib");
        let (err, _) = f.load_err(vec![manifest("x", Some("a.s"), entries.clone())]);
        assert_eq!(
            err,
            pre(&format!(
                "entries.{} runs on a.s, which returned none",
                kind.key()
            ))
        );
        assert!(!f.registered("x"));

        // Listed and returned: loads.
        let mut f = fixture(vec![("a", "s", FakeHost::echo("a.s", both))]);
        f.load(
            vec![manifest("x", Some("a.s"), entries)],
            &CountingFetch::default(),
        )
        .unwrap_or_else(|e| panic!("{}: {e:#}", kind.key()));
        assert!(f.registered("x"), "{}", kind.key());
    }
}

/// A library returning only a credential declaration has nothing an
/// `entries` key lists: it is refused by name, not as a missing entry.
#[test]
fn credential_declaration_alone_refused() {
    let decl_only: Returns = Box::new(|_: &HostedSource| {
        let mut p = PluginParts::default();
        p.credential_decl
            .ci_detectors
            .push(hplugin::credential::CiDetector {
                name: "ci".to_owned(),
                env: "CI".to_owned(),
                value: None,
            });
        Ok(p)
    });
    let mut f = fixture(vec![(
        "a",
        "s",
        FakeHost::new("a.s", &[Functions], decl_only),
    )]);
    let (err, _) = f.load_err(vec![manifest(
        "x",
        Some("a.s"),
        json!({"functions": "lib"}),
    )]);
    assert_eq!(
        err,
        format!(
            "plugin \"x\" (host a.s, manifest {SRC}) returned only a credential declaration; a \
             declaration rides with a component its entries list, and the plugin returned none"
        )
    );
    assert!(!f.registered("x"));
}

/// A plugin that is checked clashes with those checked before it, though none is
/// inserted, and one that is then left out leaves nothing behind.
#[test]
fn a_checked_plugin_claims_its_names_and_leaves_none_behind() {
    use crate::engine::plugin_claims::Claimant;
    use hplugin::credential::{CiDetector, PluginCredentialDecl};

    let mut f = fixture(vec![]);
    let claims = || {
        parts(&[ComponentKind::CacheBackends], None).with_credential_decl(PluginCredentialDecl {
            ci_detectors: vec![CiDetector::new("ci", "X_CI")],
            ..Default::default()
        })
    };
    let mut shared = f.engine.shared_names();
    let mut check = |name: &str, parts| {
        let by = Claimant::loaded(name);
        (f.engine).prepare_plugin(by, name.to_owned(), parts, Vec::new(), &mut shared)
    };
    let left_out = check("one", claims()).expect("nothing clashes");
    let err = check("two", claims()).err().expect("the scheme is taken");
    let err = format!("{err:#}");
    assert!(err.contains("fake") && err.contains("one"), "{err}");
    let other = parts(&[], None).with_credential_decl(PluginCredentialDecl {
        ci_detectors: vec![CiDetector::new("ci", "Y_CI")],
        ..Default::default()
    });
    let other = check("other", other).expect("nothing clashes");
    assert!(!f.registered("one") && !f.registered("other"));

    drop(left_out);
    f.engine.insert_prepared(other).expect("inserted");
    assert!(f.registered("other") && !f.registered("one"));
    let detectors = f.engine.presenters.reservations().ci_detectors().len();
    assert_eq!(detectors, 1, "only that of the inserted plugin");
    assert!(f.engine.remote_caches.cache_backends.get("fake").is_none());
}

/// A plugin is registered entirely or not at all, also when it comes after the
/// exec runners were handed out but before the functions were.
#[test]
fn a_plugin_that_is_too_late_leaves_nothing_behind() {
    use ComponentKind::Runners;
    let mut leaves_out = parts(&[Functions], None);
    leaves_out.left_out = vec![(Runners, "it is off".to_owned())];
    for late in [parts(&[Functions, Drivers, Runners], None), leaves_out] {
        let mut f = fixture(vec![]);
        let given_away = Arc::clone(&f.engine.exec_runners);
        let err = f.engine.register_plugin("x", |_| Ok(late));
        let err = format!("{:#}", err.expect_err("too late"));
        let why = "builtin plugin \"x\" registered after the engine handed out its exec runners";
        assert_eq!(err, why);
        drop(given_away);
        assert!(!f.registered("x"));
        // The refused plugin left nothing, so the same name registers.
        let again = f
            .engine
            .register_plugin("x", |_| Ok(parts(&[Functions, Runners], None)));
        again.expect("registered");
    }
}

/// A host is reachable by `<plugin>.<local>` alone, its plugin's own name too.
#[test]
fn a_host_has_a_local_name() {
    let host = |local: &str| HostDef {
        local: local.to_owned(),
        host: FakeHost::echo("h", &[Functions]),
    };
    let named = named_hosts("a", &[host("a"), host("b")]).expect("two names");
    let names: Vec<_> = named.iter().map(|it| it.name.as_str()).collect();
    assert_eq!(names, ["a.a", "a.b"]);
    for (hosts, want) in [
        (vec![host("")], "local name \"\""),
        (vec![host("b.c")], "local name \"b.c\""),
        (vec![host("b"), host("b")], "registers host \"a.b\" twice"),
    ] {
        let err = named_hosts("a", &hosts).err().expect("refused");
        assert!(format!("{err:#}").contains(want), "{err:#}");
    }
}

/// A plugin from a manifest counts as a loaded one, whatever host runs it. It
/// may not claim a name that is heph's, but a builtin may.
#[test]
fn a_manifest_plugin_may_not_claim_a_name_of_hephs() {
    let backend = || {
        let kind = crate::engine::cache_backend_registry::tests::DeclOnly {
            name: "b",
            schemes: vec!["heph-new".to_owned()],
            accepts: Vec::new(),
        };
        PluginParts::default().with_cache_backends(vec![Arc::new(kind)])
    };
    let of_heph: Returns = Box::new(move |_: &HostedSource| Ok(backend()));
    let host = FakeHost::new("a.s", &[ComponentKind::CacheBackends], of_heph);
    let mut f = fixture(vec![("a", "s", host)]);
    let entries = json!({"cache_backends": "lib"});
    let (err, _) = f.load_err(vec![manifest("x", Some("a.s"), entries)]);
    let refused = "plugin \"x\" cannot be loaded: its cache backend `x.b` claims the scheme \
                   `heph-new://`";
    assert!(err.contains(refused), "{err}");
    assert!(!f.registered("x"));
    f.engine
        .register_plugin("own", |_| Ok(backend()))
        .expect("heph's own");
}

#[test]
fn instantiate_error_context() {
    let fails: Returns = Box::new(|_: &HostedSource| anyhow::bail!("module src/f.star is broken"));
    let mut f = fixture(vec![("a", "s", FakeHost::new("a.s", &[Functions], fails))]);
    let (err, _) = f.load_err(vec![manifest(
        "x",
        Some("a.s"),
        json!({"functions": "lib"}),
    )]);
    assert_eq!(
        err,
        format!(
            "instantiating plugin \"x\" (host a.s, manifest {SRC}): module src/f.star is broken"
        )
    );
}

/// Two entries on one host: one `instantiate`, holding both kinds.
#[test]
fn host_runs_once_per_plugin() {
    let h = FakeHost::echo("a.s", &[Drivers, Functions]);
    let mut f = fixture(vec![("a", "s", Arc::clone(&h))]);
    f.load(
        vec![manifest(
            "x",
            Some("a.s"),
            json!({"drivers": "lib", "functions": "lib"}),
        )],
        &CountingFetch::default(),
    )
    .expect("load");
    let calls = h.calls();
    assert_eq!(calls.len(), 1);
    assert_eq!(
        calls[0].entries,
        vec![(Drivers, "lib".to_owned()), (Functions, "lib".to_owned())]
    );
    assert!(f.registered("x"));
}

/// Host A returns a kind its entries don't give it, though host B's do; host
/// B returns none of its kind. Both are refused, and nothing is registered.
#[test]
fn per_host_exact_kinds() {
    let entries = json!({
        "drivers": "lib",
        "functions": {"host": host("b.t"), "path": "lib"},
    });
    // a.s runs drivers, but returns functions too (b.t's kind).
    let mut f = fixture(vec![
        (
            "a",
            "s",
            FakeHost::new("a.s", &[Drivers, Functions], returns(&[Drivers, Functions])),
        ),
        ("b", "t", FakeHost::echo("b.t", &[Functions])),
    ]);
    let (err, _) = f.load_err(vec![manifest("x", Some("a.s"), entries.clone())]);
    assert_eq!(
        err,
        format!(
            "plugin \"x\" (host a.s, manifest {SRC}) returned functions, which none of its \
             entries on a.s lists"
        )
    );
    assert!(!f.registered("x"));

    // b.t returns nothing.
    let mut f = fixture(vec![
        ("a", "s", FakeHost::echo("a.s", &[Drivers])),
        ("b", "t", FakeHost::new("b.t", &[Functions], returns(&[]))),
    ]);
    let (err, _) = f.load_err(vec![manifest("x", Some("a.s"), entries)]);
    assert_eq!(
        err,
        pre("entries.functions runs on b.t, which returned none")
    );
    assert!(!f.registered("x"));
}

/// Host A succeeds, host B fails: nothing of the plugin is visible, and the
/// error names B. When both fail, name order decides which one is reported, so
/// every run reports the same one.
#[test]
fn second_host_failure_registers_nothing() {
    let fails = |msg: &'static str| -> Returns { Box::new(move |_| anyhow::bail!(msg)) };
    let entries = json!({
        "providers": "lib",
        "drivers": "lib",
        "functions": {"host": host("b.t"), "path": "lib"},
    });
    let mut f = fixture(vec![
        ("a", "s", FakeHost::echo("a.s", &[Providers, Drivers])),
        (
            "b",
            "t",
            FakeHost::new("b.t", &[Functions], fails("b broke")),
        ),
    ]);
    let (err, _) = f.load_err(vec![manifest("x", Some("a.s"), entries.clone())]);
    assert_eq!(
        err,
        format!("instantiating plugin \"x\" (host b.t, manifest {SRC}): b broke")
    );
    assert!(!f.registered("x"));
    assert!(f.engine.providers.iter().all(|p| p.name != "x"));
    assert!(f.engine.drivers.iter().all(|d| d.name != "x"));

    for _ in 0..3 {
        let mut f = fixture(vec![
            (
                "a",
                "s",
                FakeHost::new("a.s", &[Providers, Drivers], fails("a broke")),
            ),
            (
                "b",
                "t",
                FakeHost::new("b.t", &[Functions], fails("b broke")),
            ),
        ]);
        let (err, _) = f.load_err(vec![manifest("x", Some("a.s"), entries.clone())]);
        assert_eq!(
            err,
            format!("instantiating plugin \"x\" (host a.s, manifest {SRC}): a broke")
        );
    }
}

/// Both hosts get the same name, options, version, manifest and tree.
#[test]
fn hosts_share_one_plugin() {
    let a = FakeHost::echo("a.s", &[Drivers]);
    let b = FakeHost::echo("b.t", &[Functions]);
    let mut f = fixture(vec![("a", "s", Arc::clone(&a)), ("b", "t", Arc::clone(&b))]);
    let mut p = pending(manifest(
        "x",
        Some("a.s"),
        json!({"drivers": "lib", "functions": {"host": host("b.t"), "path": "lib"}}),
    ));
    p.options
        .insert("k".to_owned(), serde_yaml::Value::from("v"));
    f.engine
        .load_manifest_plugins(
            vec![p],
            &Platform::new("linux", "amd64"),
            &CountingFetch::default(),
        )
        .expect("load");
    let (a, b) = (a.calls(), b.calls());
    let (a, b) = (&a[0], &b[0]);
    assert_eq!((a.plugin.as_str(), b.plugin.as_str()), ("x", "x"));
    assert_eq!(a.options, b.options);
    assert_eq!(a.options.get("k"), Some(&serde_yaml::Value::from("v")));
    assert_eq!((&a.version, &a.manifest), (&b.version, &b.manifest));
    assert!(Arc::ptr_eq(&a.tree, &b.tree));
    assert!(Arc::ptr_eq(
        &a.tree,
        f.engine.plugin_tree("x").expect("tree kept")
    ));
}

/// What each of a plugin's hosts holds is kept until the engine ends.
#[test]
fn every_hosts_hold_is_kept_to_the_engines_end() {
    let drops = Arc::new(AtomicUsize::new(0));
    let holding = |name, kind| {
        let drops = Arc::clone(&drops);
        FakeHost::new(
            name,
            &[kind],
            Box::new(move |_| {
                let mut parts = parts(&[kind], None);
                parts
                    .holds
                    .push(Arc::new(DropCount(Some(Arc::clone(&drops)))));
                Ok(parts)
            }),
        )
    };
    let mut f = fixture(vec![
        ("a", "s", holding("a.s", Drivers)),
        ("b", "t", holding("b.t", Functions)),
    ]);
    let m = manifest(
        "x",
        Some("a.s"),
        json!({"drivers": "lib", "functions": {"host": host("b.t"), "path": "lib"}}),
    );
    f.load(vec![m], &CountingFetch::default()).expect("load");
    assert_eq!(drops.load(Ordering::SeqCst), 0);
    f.engine.ending().close_blocking();
    assert_eq!(drops.load(Ordering::SeqCst), 2);
}

/// `a.x` succeeds (its parts count their drop), `b.y` fails: `a.x`'s parts
/// are dropped. Reversed, `b.y` never runs.
#[test]
fn host_fail_fast_drops_parts() {
    let drops = Arc::new(AtomicUsize::new(0));
    let counted: Returns = {
        let drops = Arc::clone(&drops);
        Box::new(move |_| Ok(parts(&[Functions], Some(&drops))))
    };
    let entries = json!({
        "functions": "lib",
        "drivers": {"host": host("b.y"), "path": "lib"},
    });
    let mut f = fixture(vec![
        ("a", "x", FakeHost::new("a.x", &[Functions], counted)),
        (
            "b",
            "y",
            FakeHost::new("b.y", &[Drivers], Box::new(|_| anyhow::bail!("b.y broke"))),
        ),
    ]);
    let (err, _) = f.load_err(vec![manifest("p", Some("a.x"), entries.clone())]);
    assert!(err.contains("(host b.y,"), "{err}");
    assert_eq!(drops.load(Ordering::SeqCst), 1, "a.x's parts are dropped");
    assert!(f.engine.plugin_tree("p").is_none());

    // Reversed: a.x fails, b.y is never called.
    let b = FakeHost::echo("b.y", &[Drivers]);
    let mut f = fixture(vec![
        (
            "a",
            "x",
            FakeHost::new(
                "a.x",
                &[Functions],
                Box::new(|_| anyhow::bail!("a.x broke")),
            ),
        ),
        ("b", "y", Arc::clone(&b)),
    ]);
    let (err, _) = f.load_err(vec![manifest("p", Some("a.x"), entries)]);
    assert!(err.contains("(host a.x,"), "{err}");
    assert!(b.calls().is_empty());
}

/// Registered `z.h` before `a.h`: `instantiate` runs `a.h` first.
#[test]
fn host_order_bytewise() {
    let order = Arc::new(Mutex::new(Vec::new()));
    let z = FakeHost::ordered("z.h", &[Drivers], echo(), &order);
    let a = FakeHost::ordered("a.h", &[Functions], echo(), &order);
    let rt = crate::engine::test_rt_enter();
    let dir = tempfile::tempdir().expect("tempdir");
    let mut engine = Engine::new(Config::for_tests(dir.path())).expect("engine");
    for (plugin, host) in [("z", z), ("a", a)] {
        engine
            .register_plugin(plugin, |_| {
                Ok(PluginParts {
                    hosts: vec![HostDef {
                        local: "h".to_owned(),
                        host,
                    }],
                    ..Default::default()
                })
            })
            .expect("register");
    }
    assert_eq!(
        engine.hosts.names().collect::<Vec<_>>(),
        [CORE_NATIVE, "z.h", "a.h"]
    );
    let mut f = Fixture {
        engine,
        _dir: dir,
        _rt: rt,
    };
    f.load(
        vec![manifest(
            "x",
            Some("z.h"),
            json!({"drivers": "lib", "functions": {"host": host("a.h"), "path": "lib"}}),
        )],
        &CountingFetch::default(),
    )
    .expect("load");
    assert_eq!(*order.lock().expect("order"), ["a.h", "z.h"]);
}

/// Plain-path entries run on the top-level host, object entries on their
/// own. Each host receives exactly its entries.
#[test]
fn entry_host_default_and_override() {
    let a = FakeHost::echo("a.s", &[Providers, Drivers, Functions]);
    let b = FakeHost::echo("b.t", &[Providers, Drivers, Functions]);
    let mut f = fixture(vec![("a", "s", Arc::clone(&a)), ("b", "t", Arc::clone(&b))]);
    f.load(
        vec![manifest(
            "x",
            Some("a.s"),
            json!({
                "providers": "lib",
                "drivers": {"host": host("b.t"), "path": "lib"},
                "functions": "lib",
            }),
        )],
        &CountingFetch::default(),
    )
    .expect("load");
    assert_eq!(
        a.calls()[0].entries,
        vec![(Providers, "lib".to_owned()), (Functions, "lib".to_owned())]
    );
    assert_eq!(b.calls()[0].entries, vec![(Drivers, "lib".to_owned())]);
    let info = &f.engine.plugins["x"];
    assert_eq!(info.provider.as_deref(), Some("x.faulty"));
    assert_eq!(info.drivers, ["x"]);
    assert_eq!(info.functions, ["heph.x.f"]);
}

/// `core.native` is registered with every engine and judges its `requires`
/// before any fetch: a form it does not read is a manifest error, a protocol
/// this heph does not have names the plugin's version.
#[test]
fn core_native_requires_checked_before_fetch() {
    let mut f = fixture(vec![]);
    let native = |requires: serde_json::Value| {
        let v = json!({
            "manifest": 1, "name": "x", "version": "1.0.0",
            "host": {"name": CORE_NATIVE, "requires": requires},
            "entries": {"functions": "lib"},
            "assets": {"lib": [{"url": "lib", "checksum": SUM}]}
        });
        parse_manifest_bytes(v.to_string().as_bytes(), SRC, ManifestOrigin::Url).expect("manifest")
    };
    // What a later heph's form could be: the manifest parses, and the host
    // refuses it, naming the upgrade.
    let (err, fetched) = f.load_err(vec![native(json!({"later": 1}))]);
    let form = "host.requires for core.native must be an object like {\"protocol\": [1, 1]";
    assert!(err.starts_with(&pre(form)), "{err}");
    assert!(err.ends_with("if so, upgrade heph"), "{err}");
    assert_eq!(fetched, 0);

    // The object that this heph reads, with a key that it does not know. The
    // message is the whole error, as a library's own refusal is.
    for (requires, needs) in [
        (
            json!({"protocol": [900, 901], "later": [1]}),
            "protocol 900 or newer; this heph speaks up to ",
        ),
        (
            json!({"protocol": [1, 900], "needs": ["later.thing"], "later": {}}),
            "\"later.thing\", which this heph does not have. ",
        ),
    ] {
        let (err, fetched) = f.load_err(vec![native(requires)]);
        let start = format!("plugin \"x\" 1.0.0 (manifest {SRC}) needs {needs}");
        assert!(err.starts_with(&start), "{err}");
        let end = "Upgrade heph, or use an older release of \"x\".";
        assert!(err.ends_with(end), "{err}");
        assert_eq!(fetched, 0);
    }
    let (_, fetched) = f.load_err(vec![native(json!({"protocol": [1, 1], "later": 1}))]);
    assert_eq!(fetched, 1, "accepted, so fetched; what comes is no library");
}
