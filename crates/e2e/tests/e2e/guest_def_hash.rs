//! A driver has the same def hash and the same cache key on a plugin host as without one: heph adds
//! nothing of a host or of a guest to them.

use std::path::Path;
use std::sync::{Arc, Mutex};

use hcore::hasync::Cancellable;
use heph::engine::config_yaml::Options;
use heph::engine::driver::{
    ApplyTransitiveRequest, ApplyTransitiveResponse, ConfigRequest, ConfigResponse, DriverSchema,
    ParseRequest, ParseResponse,
};
use heph::engine::driver_managed::{ManagedDriver, ManagedRunRequest, ManagedRunResponse};
use heph::engine::plugin_host::{
    ComponentKind, HostDef, HostedSource, PendingPlugin, PluginAssets, PluginHost, StartupFetch,
};
use heph::engine::plugin_manifest::{
    Manifest, ManifestBase, ManifestOrigin, Platform, Selected, parse_manifest_bytes,
};
use heph::engine::{
    Config, Engine, InvokeRequest, OutputMatcher, PluginDriver, PluginInit, PluginParts,
    ResultOptions,
};
use heph::htaddr::parse_addr;
use heph::pluginexec;

use crate::common::buildfile_provider;

/// What the guest's driver was given and gave: the operation and the def hash.
type Seen = Arc<Mutex<Vec<(&'static str, Vec<u8>)>>>;

/// The bash driver, and what def hash it sees.
struct Guest {
    bash: pluginexec::Driver,
    seen: Seen,
}

impl Guest {
    fn parts(seen: &Seen) -> PluginParts {
        PluginParts {
            drivers: vec![PluginDriver::Managed(Box::new(Self {
                bash: pluginexec::Driver::new_bash().with_host_path(),
                seen: Arc::clone(seen),
            }))],
            ..Default::default()
        }
    }

    fn note(&self, op: &'static str, hash: &[u8]) {
        self.seen.lock().expect("seen").push((op, hash.to_vec()));
    }
}

#[async_trait::async_trait]
impl ManagedDriver for Guest {
    fn config(&self, req: ConfigRequest) -> anyhow::Result<ConfigResponse> {
        self.bash.config(req)
    }
    fn schema(&self) -> DriverSchema {
        self.bash.schema()
    }
    async fn parse(
        &self,
        req: ParseRequest,
        token: &(dyn Cancellable + Send + Sync),
    ) -> anyhow::Result<ParseResponse> {
        let parsed = self.bash.parse(req, token).await?;
        self.note("parsed", &parsed.target_def.hash);
        Ok(parsed)
    }
    async fn apply_transitive(
        &self,
        req: ApplyTransitiveRequest,
        token: &(dyn Cancellable + Send + Sync),
    ) -> anyhow::Result<ApplyTransitiveResponse> {
        self.note("apply_transitive", &req.target_def.hash);
        let applied = self.bash.apply_transitive(req, token).await?;
        self.note("applied", &applied.target_def.hash);
        Ok(applied)
    }
    async fn run<'a, 'io>(
        &self,
        req: ManagedRunRequest<'a, 'io>,
        token: &(dyn Cancellable + Send + Sync),
    ) -> anyhow::Result<ManagedRunResponse> {
        self.note("run", req.request.target.hash);
        self.bash.run(req, token).await
    }
}

/// Whatever plugin it runs has the driver [`Guest`].
struct Host(Seen);

impl PluginHost for Host {
    fn check_requires(&self, _: &str, _: &serde_json::Value) -> anyhow::Result<()> {
        Ok(())
    }
    fn components(&self) -> &[ComponentKind] {
        &[ComponentKind::Drivers]
    }
    fn requires_summary(&self) -> String {
        "anything".to_owned()
    }
    fn instantiate(&self, _: &PluginInit, _: HostedSource) -> anyhow::Result<PluginParts> {
        Ok(Guest::parts(&self.0))
    }
}

struct NoFetch;

impl StartupFetch for NoFetch {
    fn fetch(&self, _: &Manifest, _: &[Selected<'_>]) -> anyhow::Result<PluginAssets> {
        Ok(PluginAssets::default())
    }
}

/// The plugin `guest`, on the host `top.s`.
fn on_a_host() -> PendingPlugin {
    let sum = format!("sha256:{}", "0".repeat(64));
    let manifest = serde_json::json!({
        "manifest": 1, "name": "guest", "version": "1.0.0",
        "host": {"name": "top.s", "requires": 1},
        "entries": {"drivers": "code"},
        "assets": {"code": [{"url": "code", "checksum": sum}]},
    });
    let bytes = manifest.to_string();
    PendingPlugin {
        manifest: parse_manifest_bytes(bytes.as_bytes(), "m.json", ManifestOrigin::Url)
            .expect("manifest"),
        base: ManifestBase::Url("https://h/p.json".to_owned()),
        options: Options::new(),
        remote_cache_writes: false,
    }
}

/// An engine over `root` with the plugin `guest`, which is on a host or a builtin.
fn engine(root: &Path, hosted: bool) -> (Arc<Engine>, Seen) {
    let seen = Seen::default();
    let mut e = Engine::new(Config::for_tests(root.to_path_buf())).expect("engine");
    let dir = root.to_path_buf();
    e.register_provider(move |init| buildfile_provider(dir, init))
        .expect("buildfile");
    e.register_managed_driver(|_| Box::new(pluginexec::Driver::new_bash().with_host_path()))
        .expect("bash");
    if hosted {
        let host = HostDef {
            local: "s".to_owned(),
            host: Arc::new(Host(Arc::clone(&seen))),
        };
        let top = PluginParts {
            hosts: vec![host],
            ..Default::default()
        };
        e.register_plugin("top", |_| Ok(top)).expect("the host");
        let platform = Platform::new("linux", "amd64");
        e.load_manifest_plugins(vec![on_a_host()], &platform, &NoFetch)
            .expect("the guest");
    } else {
        let parts = Guest::parts(&seen);
        e.register_plugin("guest", |_| Ok(parts)).expect("no guest");
    }
    let e = Arc::new(e);
    e.install_exec_runner_host();
    (e, seen)
}

const BUILD: &str = r#"
target(name = "lib", driver = "bash", out = "l", run = ["echo lib > l"],
       transitive = {"env": {"X": "1"}})
target(name = "t", driver = "guest.bash", out = "o", run = ["echo t > o"])
target(name = "deep", driver = "guest.bash", out = "o", deps = [":lib"], run = ["echo deep > o"])
target(name = "tool", driver = "guest.bash", entrypoint = True, deps = [":lib"], run = ["true"])
"#;

/// Builds or invokes `//p:<name>` in a workspace of its own. What its driver saw, and its cache key.
async fn made(name: &str, hosted: bool) -> (Vec<(&'static str, Vec<u8>)>, String) {
    let ws = hcore::fsutil::tempdir().expect("tempdir");
    std::fs::create_dir(ws.path().join("p")).expect("mkdir");
    std::fs::write(ws.path().join("p/BUILD"), BUILD).expect("BUILD");
    let (e, seen) = engine(ws.path(), hosted);
    let addr = parse_addr(&format!("//p:{name}")).expect("addr");
    if name == "tool" {
        let req = InvokeRequest::new(addr.clone(), ws.path(), Vec::new());
        let ended = Arc::clone(&e).invoke(e.new_state(), req).await;
        let ended = format!("{:?}", ended.expect("invoked"));
        assert!(ended.contains("Code(0)"), "{ended}");
    } else {
        let options = ResultOptions::default();
        let built = Arc::clone(&e).result_addr(e.new_state(), &addr, OutputMatcher::All, &options);
        built.await.expect(name);
    }
    let saw = seen.lock().expect("seen").clone();

    // What everybody else reads is what the driver gave last.
    let own = saw.iter().rfind(|(op, _)| *op != "run").expect("a hash");
    let def = Arc::clone(&e).get_def(e.new_state(), &addr).await;
    assert_eq!(def.expect("a def").target_def.hash, own.1, "{name}");
    let key = Arc::clone(&e).key_report(e.new_state(), &addr).await;
    let key = key.expect("a key");
    assert_eq!(key.def_hash, hex::encode(&own.1), "{name}");
    (saw, key.hashin)
}

/// The driver gets the hash that it made: as its transitive deps are applied, in a build's run and in an
/// invocation's.
#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn a_guest_has_the_def_hash_and_the_key_that_it_has_without_a_host() {
    for (name, ops) in [
        ("t", &["parsed", "run"][..]),
        ("deep", &["parsed", "apply_transitive", "applied", "run"]),
        ("tool", &["parsed", "apply_transitive", "applied", "run"]),
    ] {
        let (saw, key) = made(name, true).await;
        let got: Vec<_> = saw.iter().map(|(op, _)| *op).collect();
        assert_eq!(got, ops, "{name}");
        // What an operation was given is what the one before it gave.
        for pair in saw.chunks(2) {
            let [(gave, before), (given, after)] = pair else {
                panic!("{name}: pairs of operations")
            };
            assert_eq!(before, after, "{name}: from {gave} to {given}");
        }
        assert_eq!(
            (saw, key),
            made(name, false).await,
            "{name}: without a host"
        );
    }
}
