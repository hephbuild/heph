//! `//@heph/plugin/<plugin>:file@path=…` asset targets over the real engine.
//! The hashout of a `url` asset comes from the manifest alone. Its bytes are
//! fetched when a consumer is staged, once per engine, off the async workers.
//! They are staged from the store entry the artifact names.
//!
//! The fixture is plugin `p`, loaded from a `path:` manifest whose assets a
//! local counting HTTP server serves: start-up asset `lib` (the `drivers`
//! entry, run by a fake host), file assets `tool` (executable) and `x`, and
//! archive asset `src` (a plain tar). Consumers name the addresses directly in
//! a BUILD file.

use std::path::{Path, PathBuf};
use std::sync::Arc;
use std::time::{Duration, Instant};

use futures::TryStreamExt as _;
use heph::engine::config_yaml::{Options, PluginIdentifier, PluginSpec};
use heph::engine::plugin_host::{ComponentKind, HostDef, HostedSource, PluginHost};
use heph::engine::plugin_manifest::Platform;
use heph::engine::{
    Config, Discovery, Engine, HomeDir, OutputMatcher, PluginDriver, PluginInit, PluginLoad,
    PluginParts, ResultOptions,
};
use heph::pluginexec;
use hplugin_sdk::Assets;
use plugin_testkit::{Load, Plugin};
use serde_json::{Value, json};

use crate::common::{artifact_string, buildfile_provider, drain};

use server::{Resp, Server};

mod downloads;

const P: &str = "//@heph/plugin/p:file@path=";
const LIB: &[u8] = b"lib";
const TOOL: &[u8] = b"#!/bin/sh\necho from-tool\n";
/// A credential's command: it prints the token as JSON.
const LOGIN: &[u8] = b"#!/bin/sh\necho '{\"token\":\"from-login\"}'\n";
const X: &[u8] = b"x-bytes\n";
const X2: &[u8] = b"x-bytes, release 2\n";

/// Every consumer the tests run.
fn build_file() -> String {
    let dep = |name: &str, path: &str, run: &str| {
        format!(
            "target(name = \"{name}\", driver = \"bash\", run = \"{run}\", out = \"{name}.txt\", \
             deps = [\"{P}{path}\"])\n"
        )
    };
    let cat = "cat $SRC > $OUT";
    [
        dep("c", "x", cat),
        dep("c2", "x", "cat $SRC > $OUT; echo 2 >> $OUT"),
        dep("c3", "x", "cat $SRC > $OUT; echo 3 >> $OUT"),
        dep("build", "src/scripts/build.sh", cat),
        dep("extra", "src/scripts/extra.txt", cat),
        dep("case", "src/scripts/Build.sh", cat),
        dep("dir", "src/scripts/sub", cat),
        dep("nope", "src/nope", cat),
        format!(
            "target(name = \"use\", driver = \"bash\", run = \"tool > $OUT\", out = \"use.txt\", \
             tools = [\"{P}tool\"])\n"
        ),
    ]
    .concat()
}

/// `sha256:<hex>` of `bytes`.
fn sum(bytes: &[u8]) -> String {
    use sha2::Digest as _;
    format!("sha256:{}", hex::encode(sha2::Sha256::digest(bytes)))
}

/// A tar of `scripts/build.sh`, `scripts/extra.txt` and the directory
/// `scripts/sub` holding `f`.
fn src_tar(extra: &[u8]) -> Vec<u8> {
    let mut b = tar::Builder::new(Vec::new());
    let file = |b: &mut tar::Builder<Vec<u8>>, path: &str, data: &[u8]| {
        let mut h = tar::Header::new_gnu();
        h.set_size(data.len() as u64);
        h.set_mode(0o644);
        h.set_entry_type(tar::EntryType::Regular);
        b.append_data(&mut h, path, data).expect("tar file");
    };
    file(&mut b, "scripts/build.sh", b"build\n");
    file(&mut b, "scripts/extra.txt", extra);
    let mut d = tar::Header::new_gnu();
    d.set_size(0);
    d.set_mode(0o755);
    d.set_entry_type(tar::EntryType::Directory);
    b.append_data(&mut d, "scripts/sub/", std::io::empty())
        .expect("tar dir");
    file(&mut b, "scripts/sub/f", b"f\n");
    b.into_inner().expect("tar")
}

/// A host running `drivers` entries: the plugin gets a bash driver, whatever
/// its asset holds.
struct DevHost;

impl PluginHost for DevHost {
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
        Ok(PluginParts {
            drivers: vec![PluginDriver::Managed(Box::new(
                pluginexec::Driver::new_bash(),
            ))],
            ..Default::default()
        })
    }
}

/// Plugin `p`'s manifest, its asset urls under `base` (`""` for relative
/// urls).
fn manifest(base: &str) -> Value {
    json!({
        "manifest": 1, "name": "p", "version": "1.0.0",
        "host": {"name": "dev.d", "requires": 1},
        "entries": {"drivers": "lib"},
        "assets": {
            "lib": [{"url": format!("{base}lib"), "checksum": sum(LIB)}],
            "tool": [{"url": format!("{base}tool"), "checksum": sum(TOOL), "executable": true}],
            "login": [{"url": format!("{base}login"), "checksum": sum(LOGIN), "executable": true}],
            "x": [{"url": format!("{base}x"), "checksum": sum(X)}],
            "src": [{"url": format!("{base}src.tar"), "encoding": "tar",
                     "checksum": sum(&src_tar(b"e1\n"))}],
        },
    })
}

struct Fx {
    dir: hcore::fsutil::TempDir,
    root: PathBuf,
    server: Server,
}

impl Fx {
    /// The workspace and the server, every asset served at `/<name>`.
    fn new() -> Self {
        let dir = hcore::fsutil::tempdir().expect("tempdir");
        let root = dir.path().join("ws");
        std::fs::create_dir_all(root.join("pkg")).expect("mkdir pkg");
        std::fs::write(root.join("pkg/BUILD"), build_file()).expect("write BUILD");
        let server = server::serve(vec![
            ("/lib", vec![Resp::Body(LIB.to_vec())]),
            ("/tool", vec![Resp::Body(TOOL.to_vec())]),
            ("/login", vec![Resp::Body(LOGIN.to_vec())]),
            ("/x", vec![Resp::Body(X.to_vec())]),
            ("/x2", vec![Resp::Body(X2.to_vec())]),
            ("/src.tar", vec![Resp::Body(src_tar(b"e1\n"))]),
            ("/src2.tar", vec![Resp::Body(src_tar(b"e2\n"))]),
        ]);
        Self { dir, root, server }
    }

    /// A `path:` spec for `m`, written as `<name>.json`.
    fn spec(&self, name: &str, m: &Value) -> PluginSpec {
        let path = self.dir.path().join(format!("{name}.json"));
        std::fs::write(&path, m.to_string()).expect("write manifest");
        PluginSpec {
            identifier: PluginIdentifier::Path(path.display().to_string()),
            options: Options::new(),
            checksum: None,
            remote_cache_writes: false,
        }
    }

    /// The default `path:` spec: absolute urls on this server.
    fn default_spec(&self) -> PluginSpec {
        self.spec("p", &manifest(&self.server.url("/")))
    }

    fn store(&self) -> PathBuf {
        self.dir.path().join("store")
    }

    /// An engine over the workspace with the default home and store.
    fn engine(&self, specs: &[PluginSpec]) -> Arc<Engine> {
        self.engine_at(None, &self.store(), specs)
    }

    fn engine_at(&self, home: Option<&Path>, store: &Path, specs: &[PluginSpec]) -> Arc<Engine> {
        Arc::new(self.engine_mut(home, store, specs, |_| {}))
    }

    fn engine_mut(
        &self,
        home: Option<&Path>,
        store: &Path,
        specs: &[PluginSpec],
        extra: impl FnOnce(&mut Engine),
    ) -> Engine {
        let home = HomeDir::resolve(&self.root, home).expect("home");
        self.engine_cfg(Config::new(self.root.clone(), home), store, specs, extra)
    }

    /// An engine with the default home and one read-write `file://` remote
    /// cache at `remote`.
    fn engine_remote(&self, remote: &Path, specs: &[PluginSpec]) -> Arc<Engine> {
        let home = HomeDir::resolve(&self.root, None).expect("home");
        let cfg = Config {
            remote_caches: vec![heph::engine::RemoteCacheDef {
                name: "shared".to_owned(),
                uri: format!("file://{}", remote.display()),
                read: true,
                write: true,
                concurrency: 10,
                endpoint: None,
                region: None,
                credential: None,
            }],
            ..Config::new(self.root.clone(), home)
        };
        Arc::new(self.engine_cfg(cfg, &self.store(), specs, |_| {}))
    }

    /// An engine with every builtin, as the binary registers them, so a
    /// credential's `auth.credential` driver and its exec runner are there.
    fn builtins_engine(&self, specs: &[PluginSpec]) -> Arc<Engine> {
        use heph::commands::bootstrap;
        let home_dir = HomeDir::resolve(&self.root, None).expect("home");
        let home = home_dir.to_path_buf();
        let mut e = Engine::new(Config {
            user_home: Some(home.join("user-home")),
            ..Config::new(self.root.clone(), home_dir)
        })
        .expect("engine");
        bootstrap::register_builtin_plugins(&mut e, &home).expect("builtins");
        bootstrap::register_builtin_factories(&mut e, &home).expect("factories");
        register_dev_host(&mut e);
        let builtins = ["buildfile", "bash"].map(|name| PluginSpec {
            identifier: PluginIdentifier::Builtin(name.to_owned()),
            options: Options::new(),
            checksum: None,
            remote_cache_writes: false,
        });
        e.register_plugins_with(
            &[&builtins[..], specs].concat(),
            &PluginLoad::new(&self.store(), Platform::host()),
        )
        .expect("plugins");
        let e = Arc::new(e);
        e.install_exec_runner_host();
        e
    }

    fn engine_cfg(
        &self,
        cfg: Config,
        store: &Path,
        specs: &[PluginSpec],
        extra: impl FnOnce(&mut Engine),
    ) -> Engine {
        let mut e = Engine::new(cfg).expect("engine");
        e.register_provider(|init| buildfile_provider(init.root.to_path_buf(), init))
            .expect("buildfile provider");
        e.register_managed_driver(|_| Box::new(pluginexec::Driver::new_bash().with_host_path()))
            .expect("bash driver");
        register_dev_host(&mut e);
        extra(&mut e);
        e.register_plugins_with(specs, &PluginLoad::new(store, Platform::host()))
            .expect("plugins");
        e
    }
}

/// The `dev.d` host plugin `p`'s entries name.
fn register_dev_host(e: &mut Engine) {
    e.register_plugin("dev", |_| {
        Ok(PluginParts {
            hosts: vec![HostDef {
                local: "d".to_owned(),
                host: Arc::new(DevHost),
            }],
            ..Default::default()
        })
    })
    .expect("dev host");
}

/// Runs `addr` on its own request: its output, or the failure.
async fn run(e: &Arc<Engine>, addr: &str) -> anyhow::Result<String> {
    let addr = heph::htaddr::parse_addr(addr).expect("parse addr");
    let rs = e.new_state();
    let res = Arc::clone(e)
        .result_addr(
            rs.clone(),
            &addr,
            OutputMatcher::All,
            &ResultOptions::default(),
        )
        .await;
    let out = res.map(|r| artifact_string(&r));
    drain(rs).await;
    out
}

/// The `hashin` `addr` is keyed on, computed without running it.
async fn hashin(e: &Arc<Engine>, addr: &str) -> String {
    let addr = heph::htaddr::parse_addr(addr).expect("parse addr");
    Arc::clone(e)
        .meta(e.new_state(), &addr)
        .await
        .expect("hashin")
        .hashin
}

/// The store entry of an `identity` asset of `bytes`.
fn x_entry(store: &Path, bytes: &[u8]) -> PathBuf {
    let key = hplugin_store::Variant {
        encoding: hplugin_store::Encoding::Identity,
        executable: false,
        checksum: hplugin_store::Checksum::parse(&sum(bytes)).expect("checksum"),
    }
    .key();
    hplugin_store::Store::new(store).entry_dir(&key)
}

/// Removes a store entry, which the store leaves read-only.
fn remove_entry(dir: &Path) {
    let status = std::process::Command::new("chmod")
        .args(["-R", "u+w"])
        .arg(dir)
        .status()
        .expect("chmod");
    assert!(status.success());
    std::fs::remove_dir_all(dir).expect("rm store entry");
}

/// `{err:#}`, for message checks.
fn text(err: &anyhow::Error) -> String {
    format!("{err:#}")
}

/// Loading fetches the start-up asset only, and resolving a consumer fetches
/// nothing. The tool is fetched once, when its first consumer is staged, and
/// runs.
#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn lazy_asset_fetched_on_first_use() {
    let fx = Fx::new();
    let e = fx.engine(&[fx.default_spec()]);
    assert_eq!(fx.server.hits("/lib"), 1, "the start-up asset is fetched");
    assert_eq!(fx.server.total(), 1, "nothing else is fetched at load");
    hashin(&e, "//pkg:use").await;
    assert_eq!(fx.server.hits("/tool"), 0, "resolving fetches nothing");

    assert_eq!(run(&e, "//pkg:use").await.expect("use"), "from-tool\n");
    assert_eq!(fx.server.hits("/tool"), 1);
    assert_eq!(fx.server.total(), 2);
}

/// A consumer's key needs no download, and a cache hit in a second engine
/// downloads nothing. The asset's checksum and the relpath move the key. An
/// unpack version moves it too, through the store key in the hashout:
/// `asset_hashout_pinned` and the store's key tests cover that.
#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn asset_hashout_without_download() {
    let fx = Fx::new();
    fx.server
        .set("/x", vec![Resp::Status("503 Service Unavailable")]);
    let spec = fx.default_spec();
    let e = fx.engine(std::slice::from_ref(&spec));
    let key = hashin(&e, "//pkg:c").await;
    assert_eq!(fx.server.hits("/x"), 0, "the key needs no download");
    assert_ne!(
        hashin(&e, "//pkg:build").await,
        hashin(&e, "//pkg:extra").await,
        "the relpath moves the key"
    );
    assert_eq!(fx.server.hits("/src.tar"), 0);

    fx.server.set("/x", vec![Resp::Body(X.to_vec())]);
    assert_eq!(run(&e, "//pkg:c").await.expect("c"), "x-bytes\n");
    drop(e);

    let total = fx.server.total();
    fx.server.go_down();
    let e = fx.engine(std::slice::from_ref(&spec));
    assert_eq!(run(&e, "//pkg:c").await.expect("cache hit"), "x-bytes\n");
    assert_eq!(hashin(&e, "//pkg:c").await, key);
    assert_eq!(fx.server.total(), total, "a cache hit downloads nothing");
    drop(e);

    let mut m = manifest(&fx.server.url("/"));
    m["assets"]["x"] = json!([{"url": fx.server.url("/x2"), "checksum": sum(X2)}]);
    let e = fx.engine(&[fx.spec("p", &m)]);
    assert_ne!(
        hashin(&e, "//pkg:c").await,
        key,
        "the checksum moves the key"
    );
}

/// The same variant from another url keeps the key and hits the cache.
#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn asset_url_change_keeps_key() {
    let fx = Fx::new();
    let e = fx.engine(&[fx.default_spec()]);
    let key = hashin(&e, "//pkg:c").await;
    run(&e, "//pkg:c").await.expect("c");
    drop(e);

    let mut m = manifest(&fx.server.url("/"));
    m["assets"]["x"] = json!([{"url": fx.server.url("/mirror/x"), "checksum": sum(X)}]);
    let e = fx.engine(&[fx.spec("p", &m)]);
    assert_eq!(hashin(&e, "//pkg:c").await, key);
    assert_eq!(run(&e, "//pkg:c").await.expect("hit"), "x-bytes\n");
    assert_eq!(fx.server.hits("/mirror/x"), 0, "a cache hit");
}

/// The asset target is never cached, and no cache outcome is reported for it.
/// With its store entry gone and the server down, a later engine cannot
/// produce it, but its consumer is a cache hit.
#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn url_asset_target_not_cached() {
    use heph::engine::event::BuildEventKind;
    let fx = Fx::new();
    let spec = fx.default_spec();
    let e = fx.engine(std::slice::from_ref(&spec));
    let m = heph::htmatcher::Matcher::Addr(heph::htaddr::parse_addr("//pkg:c").expect("addr"));
    let (res, events) = crate::common::run_drain_events(&e, &m).await;
    assert!(res.expect("run").errors.is_empty());
    let outcomes: Vec<String> = events
        .iter()
        .filter_map(|ev| match &ev.kind {
            BuildEventKind::CacheOutcome { addr, .. } => Some(addr.clone()),
            _ => None,
        })
        .collect();
    assert_eq!(outcomes, ["//pkg:c"], "only the consumer is cacheable");
    drop(e);

    remove_entry(&x_entry(&fx.store(), X));
    fx.server.go_down();
    let e = fx.engine(std::slice::from_ref(&spec));
    assert_eq!(run(&e, "//pkg:c").await.expect("hit"), "x-bytes\n");
    let asset = format!("{P}x");
    let err = run(&e, &asset).await.expect_err("nothing caches the asset");
    assert!(text(&err).contains("fetching its asset"), "{err:#}");
}

/// A new release of `src` moves the key of a consumer of `scripts/build.sh`,
/// even when that file is unchanged. A consumer of the unchanged file asset
/// `x` keeps its key.
#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn archive_file_rekeyed_by_release() {
    let fx = Fx::new();
    let e = fx.engine(&[fx.default_spec()]);
    let (build, x) = (hashin(&e, "//pkg:build").await, hashin(&e, "//pkg:c").await);
    assert_eq!(run(&e, "//pkg:build").await.expect("build"), "build\n");
    drop(e);

    let mut m = manifest(&fx.server.url("/"));
    m["assets"]["src"] = json!([{"url": fx.server.url("/src2.tar"), "encoding": "tar",
                                 "checksum": sum(&src_tar(b"e2\n"))}]);
    let e = fx.engine(&[fx.spec("p", &m)]);
    assert_ne!(hashin(&e, "//pkg:build").await, build);
    assert_eq!(hashin(&e, "//pkg:c").await, x);
}

/// The engine stages the entry the artifact names, from the manifest read at
/// load. A manifest rewritten after load, naming other bytes already in the
/// store, changes nothing.
#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn staging_uses_planned_entry() {
    let fx = Fx::new();
    let spec = fx.default_spec();
    let e = fx.engine(std::slice::from_ref(&spec));
    let key = hashin(&e, "//pkg:c").await;

    // Release 2's bytes reach the store, and the manifest names them.
    let mut m = manifest(&fx.server.url("/"));
    m["assets"]["x"] = json!([{"url": fx.server.url("/x2"), "checksum": sum(X2)}]);
    let other = fx.engine(&[fx.spec("p", &m)]);
    assert_eq!(
        run(&other, "//pkg:c").await.expect("c"),
        "x-bytes, release 2\n"
    );
    drop(other);
    assert!(x_entry(&fx.store(), X2).exists());

    assert_eq!(run(&e, "//pkg:c").await.expect("c"), "x-bytes\n");
    assert_eq!(hashin(&e, "//pkg:c").await, key);
}

/// Wrong bytes fail the consumer at staging. No other source is tried,
/// nothing is cached, and the plugin stays loaded. The next run fetches again
/// and succeeds.
#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn staging_checksum_mismatch_no_fallback() {
    let fx = Fx::new();
    fx.server.set(
        "/x",
        vec![Resp::Body(b"tampered\n".to_vec()), Resp::Body(X.to_vec())],
    );
    let e = fx.engine(&[fx.default_spec()]);
    let err = run(&e, "//pkg:c").await.expect_err("wrong bytes");
    let msg = text(&err);
    assert!(msg.contains("staging the inputs of //pkg:c"), "{msg}");
    assert!(
        msg.contains("checksum mismatch: the manifest pins"),
        "{msg}"
    );
    assert_eq!(fx.server.hits("/x"), 1, "no fallback");

    assert_eq!(run(&e, "//pkg:c").await.expect("retried"), "x-bytes\n");
    assert_eq!(fx.server.hits("/x"), 2);
}

/// A relpath is looked up byte for byte in the entry's file list and must
/// be a regular file. A case variant, a directory and a missing file fail at
/// staging, before the consumer runs.
#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn staging_relpath_from_file_list() {
    let fx = Fx::new();
    let e = fx.engine(&[fx.default_spec()]);
    for (name, path) in [
        ("case", "src/scripts/Build.sh"),
        ("dir", "src/scripts/sub"),
        ("nope", "src/nope"),
    ] {
        let err = run(&e, &format!("//pkg:{name}")).await.expect_err(name);
        let msg = text(&err);
        assert!(
            msg.contains(&format!("staging the inputs of //pkg:{name}")),
            "{msg}"
        );
        assert!(
            msg.contains(&format!(
                "plugin p has no file \"{path}\": its asset holds no regular file at that path \
                 (paths match byte for byte)"
            )),
            "{msg}"
        );
    }
    assert_eq!(run(&e, "//pkg:build").await.expect("build"), "build\n");
    assert_eq!(fx.server.hits("/src.tar"), 1, "one fetch for every path");
}

/// `heph query //...` lists no `@heph/plugin` target and requests no asset.
#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn query_all_skips_plugin_assets() {
    let fx = Fx::new();
    let e = fx.engine(&[fx.default_spec()]);
    let m = heph::htquery::parse("//...", &heph::htpkg::PkgBuf::from("")).expect("matcher");
    let addrs: Vec<String> = Arc::clone(&e)
        .query(e.new_state(), &m, Discovery::Complete)
        .map_ok(|a| a.format())
        .try_collect()
        .await
        .expect("query");
    assert!(addrs.contains(&"//pkg:c".to_owned()), "{addrs:?}");
    assert!(
        addrs.iter().all(|a| !a.contains("@heph/plugin")),
        "{addrs:?}"
    );
    assert_eq!(fx.server.total(), 1, "the start-up asset only");
}

/// A slow lazy fetch does not block the async workers. On a one-worker
/// runtime, a 1 ms heartbeat continues while a consumer waits on the fetch.
#[tokio::test(flavor = "multi_thread", worker_threads = 1)]
async fn lazy_fetch_does_not_stall_reactor() {
    let fx = Fx::new();
    fx.server.set(
        "/x",
        vec![Resp::Trickle(X.to_vec(), Duration::from_millis(1500))],
    );
    let e = fx.engine(&[fx.default_spec()]);
    // Evaluated before the window, so it measures the wait alone.
    hashin(&e, "//pkg:c").await;
    let running = tokio::spawn({
        let e = Arc::clone(&e);
        async move { run(&e, "//pkg:c").await }
    });
    fx.server.wait_for_hits("/x", 1).await;
    assert_eq!(fx.server.hits("/x"), 1, "the fetch is in flight");

    let start = Instant::now();
    let mut gaps = Vec::new();
    let mut last = Instant::now();
    while start.elapsed() < Duration::from_millis(700) {
        tokio::time::sleep(Duration::from_millis(1)).await;
        let now = Instant::now();
        gaps.push(now.duration_since(last).as_micros());
        last = now;
    }
    let max_us = gaps.iter().copied().max().unwrap_or(0);
    let over_10ms = gaps.iter().filter(|g| **g > 10_000).count();
    assert!(gaps.len() > 100, "{} beats", gaps.len());
    assert!(max_us < 100_000, "max_us {max_us}");
    assert!(over_10ms < 10, "over_10ms {over_10ms}");
    assert_eq!(
        running.await.expect("join").expect("c"),
        "x-bytes\n",
        "the fetch finished"
    );
}

/// Two consumers of one lazy asset in one engine make one fetch.
#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn two_consumers_one_lazy_fetch() {
    let fx = Fx::new();
    fx.server.set(
        "/x",
        vec![Resp::Trickle(X.to_vec(), Duration::from_millis(300))],
    );
    let e = fx.engine(&[fx.default_spec()]);
    let (a, b) = tokio::join!(run(&e, "//pkg:c"), run(&e, "//pkg:c2"));
    assert_eq!(a.expect("c"), "x-bytes\n");
    assert_eq!(b.expect("c2"), "x-bytes\n2\n");
    assert_eq!(fx.server.hits("/x"), 1);
    assert_eq!(e.plugin_file_counters().fetches, 1);
}

/// On a downstream cache hit the plugin store is never reached: no fetch is
/// started, and the asset's entry may be gone. The hashout is built once per
/// path in a request, and resolving the address lists no packages.
#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn asset_warm_run_counters() {
    use heph::engine::fault_provider::{FaultProvider, Faults};
    let fx = Fx::new();
    std::fs::create_dir_all(fx.root.join("two")).expect("mkdir two");
    std::fs::write(
        fx.root.join("two/BUILD"),
        format!(
            "target(name = \"a\", driver = \"bash\", run = \"cat $SRC > $OUT\", out = \"a.txt\", \
             deps = [\"{P}x\"])\n\
             target(name = \"b\", driver = \"bash\", run = \"cat $SRC $SRC > $OUT\", \
             out = \"b.txt\", deps = [\"{P}x\"])\n\
             target(name = \"plain\", driver = \"bash\", run = \"echo > $OUT\", \
             out = \"plain.txt\")\n"
        ),
    )
    .expect("write BUILD");
    let spec = fx.default_spec();
    // Both consumers by address, on one request: no package matcher lists.
    let two = heph::htmatcher::Matcher::Or(
        ["//two:a", "//two:b"]
            .map(|a| heph::htmatcher::Matcher::Addr(heph::htaddr::parse_addr(a).expect("addr")))
            .into(),
    );
    let e = fx.engine(std::slice::from_ref(&spec));
    let (res, _) = crate::common::run_drain_events(&e, &two).await;
    assert!(res.expect("run").errors.is_empty());
    drop(e);

    remove_entry(&x_entry(&fx.store(), X));
    fx.server.go_down();
    let faults = FaultProvider::new(Vec::new(), Faults::default()).expect("provider");
    let listings = faults.list_packages_calls();
    let e = Arc::new(fx.engine_mut(None, &fx.store(), &[spec], |e| {
        e.register_provider(move |_| Box::new(faults))
            .expect("fault provider");
    }));
    let listed = || listings.load(std::sync::atomic::Ordering::SeqCst);
    // What resolving a workspace target of `two` lists, on its own request.
    run(&e, "//two:plain").await.expect("plain");
    let plain = listed();
    run(&e, "//two:a").await.expect("a");
    assert_eq!(
        listed(),
        plain,
        "the plugin address adds no package listing"
    );
    // Both consumers on one request: one artifact, so one hashout.
    let (res, _) = crate::common::run_drain_events(&e, &two).await;
    assert!(res.expect("run").errors.is_empty());
    assert_eq!(
        e.plugin_file_counters(),
        heph::engine::PluginFileCounters {
            artifacts: 2,
            fetches: 0,
        }
    );
}

/// A consumer waiting on another request's fetch of the same asset is
/// cancelled promptly; the fetch goes on for the other one.
#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn lazy_fetch_wait_cancellable() {
    let fx = Fx::new();
    fx.server.set(
        "/x",
        vec![Resp::Trickle(X.to_vec(), Duration::from_millis(2500))],
    );
    let e = fx.engine(&[fx.default_spec()]);
    let first = tokio::spawn({
        let e = Arc::clone(&e);
        async move { run(&e, "//pkg:c").await }
    });
    fx.server.wait_for_hits("/x", 1).await;
    assert_eq!(fx.server.hits("/x"), 1, "the first fetch is in flight");

    let addr = heph::htaddr::parse_addr("//pkg:c2").expect("addr");
    let rs = e.new_state();
    let second = tokio::spawn({
        let (e, rs) = (Arc::clone(&e), Arc::clone(&rs));
        async move {
            Arc::clone(&e)
                .result_addr(rs, &addr, OutputMatcher::All, &ResultOptions::default())
                .await
                .map(|_| ())
        }
    });
    // Time for the second request to join the first's fetch. Nothing
    // observes the join, so on a slow runner it may be cancelled before it
    // joins. The test then passes without exercising the wait.
    tokio::time::sleep(Duration::from_millis(300)).await;
    let cancelled = Instant::now();
    rs.ctoken().cancel();
    let err = second
        .await
        .expect("join")
        .expect_err("the second waiter is cancelled");
    assert!(
        cancelled.elapsed() < Duration::from_millis(1000),
        "{:?}",
        cancelled.elapsed()
    );
    assert!(hplugin::error::is_cancelled(&err), "{err:#}");
    assert!(!first.is_finished(), "the fetch goes on");
    assert_eq!(first.await.expect("join").expect("c"), "x-bytes\n");
    assert_eq!(fx.server.hits("/x"), 1);
}

/// The url of an asset reaches neither the consumer's key nor the store key.
/// The same plugin from a `path:` manifest with absolute urls, and from two
/// `url:` manifests with relative urls under two bases, gives one consumer
/// key and one store entry.
#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn relative_url_hashes_unchanged() {
    let fx = Fx::new();
    let relative = manifest("").to_string().into_bytes();
    let mut routes = Vec::new();
    for base in ["/a/", "/b/"] {
        routes.push((format!("{base}p.json"), relative.clone()));
        routes.push((format!("{base}lib"), LIB.to_vec()));
        routes.push((format!("{base}x"), X.to_vec()));
    }
    for (path, body) in routes {
        fx.server.set(&path, vec![Resp::Body(body)]);
    }
    let absolute = fx.engine(&[fx.default_spec()]);
    let key = hashin(&absolute, "//pkg:c").await;
    run(&absolute, "//pkg:c").await.expect("c");
    drop(absolute);
    // Each engine below finds `x` in the store under the key the first one
    // stored it at: none requests it.
    for base in ["/a/", "/b/"] {
        let spec = PluginSpec {
            identifier: PluginIdentifier::Url(fx.server.url(&format!("{base}p.json"))),
            options: Options::new(),
            checksum: Some(sum(&relative)),
            remote_cache_writes: false,
        };
        let e = fx.engine(&[spec]);
        assert_eq!(hashin(&e, "//pkg:c").await, key, "{base}");
        assert_eq!(run(&e, "//pkg:c3").await.expect("c3"), "x-bytes\n3\n");
    }
    assert_eq!(fx.server.hits("/a/x") + fx.server.hits("/b/x"), 0);
}

/// The consumer key of a `url` and of a `local` asset is the same under two
/// `HOME`s (and two stores).
#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn asset_target_hash_home_independent() {
    let fx = Fx::new();
    let (local, _) = local_spec(&fx, false);
    for spec in [fx.default_spec(), local] {
        let mut keys = Vec::new();
        for n in ["one", "two"] {
            let home = fx.dir.path().join(format!("home-{n}"));
            let e = fx.engine_at(
                Some(&home),
                &fx.dir.path().join(format!("store-{n}")),
                std::slice::from_ref(&spec),
            );
            keys.push((hashin(&e, "//pkg:c").await, hashin(&e, "//pkg:build").await));
        }
        assert_eq!(keys[0], keys[1], "{:?}", spec.identifier);
    }
}

/// Plugin `p` from a `local` manifest in `<tmp>/lp/`: start-up asset `lib`
/// (`lib.txt`), file asset `x` (`x.txt`) and tree asset `src` (`tree/`,
/// holding `scripts/build.sh`). Returns the spec and the plugin's directory.
fn local_spec(fx: &Fx, remote_cache_writes: bool) -> (PluginSpec, PathBuf) {
    let dir = fx.dir.path().join("lp");
    std::fs::create_dir_all(dir.join("tree/scripts")).expect("mkdir tree");
    std::fs::write(dir.join("lib.txt"), LIB).expect("write lib");
    std::fs::write(dir.join("x.txt"), X).expect("write x");
    std::fs::write(dir.join("tree/scripts/build.sh"), b"build\n").expect("write build.sh");
    let m = json!({
        "manifest": 1, "name": "p", "version": "1.0.0",
        "host": {"name": "dev.d", "requires": 1},
        "entries": {"drivers": "lib"},
        "assets": {
            "lib": [{"local": "lib.txt"}],
            "x": [{"local": "x.txt"}],
            "src": [{"local": "tree"}],
        },
    });
    let path = dir.join("plugin.json");
    std::fs::write(&path, m.to_string()).expect("write manifest");
    let spec = PluginSpec {
        identifier: PluginIdentifier::Path(path.display().to_string()),
        options: Options::new(),
        checksum: None,
        remote_cache_writes,
    };
    (spec, dir)
}

/// Editing a `local` asset file's bytes moves its consumer's key, within one
/// engine.
#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn local_asset_content_moves_key() {
    let fx = Fx::new();
    let (spec, dir) = local_spec(&fx, false);
    let e = fx.engine(&[spec]);
    let key = hashin(&e, "//pkg:c").await;
    assert_eq!(hashin(&e, "//pkg:c").await, key, "unedited, the same key");
    std::fs::write(dir.join("x.txt"), X2).expect("edit x");
    assert_ne!(hashin(&e, "//pkg:c").await, key);
    assert_eq!(fx.server.total(), 0, "a local plugin fetches nothing");
}

/// The same bytes with the exec bit flipped move the consumer's key.
#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn local_asset_exec_bit_moves_key() {
    use std::os::unix::fs::PermissionsExt as _;
    let fx = Fx::new();
    let (spec, dir) = local_spec(&fx, false);
    let e = fx.engine(&[spec]);
    let key = hashin(&e, "//pkg:c").await;
    std::fs::set_permissions(dir.join("x.txt"), std::fs::Permissions::from_mode(0o755))
        .expect("chmod");
    assert_ne!(hashin(&e, "//pkg:c").await, key);
}

/// A `local` edit between two runs reruns the consumer with the new bytes.
/// Only the consumer reaches the cache, whether or not the plugin's entry
/// sets `remote_cache_writes`.
#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn local_asset_never_cached() {
    use heph::engine::event::BuildEventKind;
    for opt_in in [false, true] {
        let fx = Fx::new();
        let (spec, dir) = local_spec(&fx, opt_in);
        let e = fx.engine_remote(&fx.dir.path().join("remote"), &[spec]);
        let m = heph::htmatcher::Matcher::Addr(heph::htaddr::parse_addr("//pkg:c").expect("addr"));
        for (bytes, want) in [(X, "x-bytes\n"), (X2, "x-bytes, release 2\n")] {
            std::fs::write(dir.join("x.txt"), bytes).expect("write x");
            let (res, events) = crate::common::run_drain_events(&e, &m).await;
            assert!(res.expect("run").errors.is_empty(), "opt_in {opt_in}");
            let outcomes: Vec<String> = events
                .iter()
                .filter_map(|ev| match &ev.kind {
                    BuildEventKind::CacheOutcome { addr, .. } => Some(addr.clone()),
                    _ => None,
                })
                .collect();
            assert_eq!(outcomes, ["//pkg:c"], "opt_in {opt_in}: only the consumer");
            assert_eq!(
                run(&e, "//pkg:c").await.expect("c"),
                want,
                "opt_in {opt_in}"
            );
        }
    }
}

/// In a `local` tree, two directories whose names are equal after case
/// folding (`scripts`, `Scripts`) are refused when a path through them is
/// reached. So is an NFC/NFD pair. A filesystem that folds the pair into one
/// name cannot hold it, so that case is skipped there.
#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn local_parent_collision_refused() {
    let fx = Fx::new();
    let (spec, dir) = local_spec(&fx, false);
    let tree = dir.join("tree");
    let e = fx.engine(&[spec]);
    assert_eq!(run(&e, "//pkg:build").await.expect("build"), "build\n");

    if std::fs::create_dir(tree.join("Scripts")).is_ok() {
        std::fs::write(tree.join("Scripts/b"), b"b").expect("write b");
        let err = run(&e, "//pkg:build").await.expect_err("parent collision");
        let shown = text(&err);
        assert!(shown.contains("local asset directory src ("), "{shown}");
        assert!(shown.contains("case folding"), "{shown}");
        std::fs::remove_dir_all(tree.join("Scripts")).expect("rm Scripts");
    } else {
        eprintln!("skipping the case pair: this filesystem folds case");
    }

    std::fs::write(tree.join("scripts/caf\u{e9}"), b"nfc").expect("write nfc");
    let nfd = std::fs::OpenOptions::new()
        .write(true)
        .create_new(true)
        .open(tree.join("scripts/cafe\u{301}"));
    if nfd.is_ok() {
        let err = run(&e, "//pkg:build").await.expect_err("leaf collision");
        let shown = text(&err);
        assert!(
            shown.contains("local asset directory src/scripts ("),
            "{shown}"
        );
        assert!(shown.contains("Unicode normalization"), "{shown}");
    } else {
        eprintln!("skipping the NFC/NFD pair: this filesystem normalizes names");
    }
}

/// A plugin loads, and its other assets work, when a `url` asset has a
/// variant for another platform only. A consumer of that asset fails when it
/// is staged, naming the platform, and nothing is fetched for it.
#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn lazy_asset_missing_variant_at_use() {
    let fx = Fx::new();
    let host = Platform::host();
    let (os, arch) = if host.to_string().starts_with("darwin/") {
        ("linux", "amd64")
    } else {
        ("darwin", "arm64")
    };
    let mut m = manifest(&fx.server.url("/"));
    m["assets"]["x"] = json!([{"os": os, "arch": arch, "url": fx.server.url("/x"),
                               "checksum": sum(X)}]);
    let e = fx.engine(&[fx.spec("p", &m)]);
    assert_eq!(run(&e, "//pkg:build").await.expect("build"), "build\n");
    let err = run(&e, "//pkg:c")
        .await
        .expect_err("no variant for this platform");
    // The plugin name quoted, as every manifest message quotes it
    // (`select_asset`'s unit test pins the same form).
    let want = format!("plugin \"p\" has no asset x for {host}");
    assert!(text(&err).contains(&want), "{err:#}");
    assert_eq!(fx.server.hits("/x"), 0);
}

/// A second engine with the server gone makes no request for a lazy asset a
/// first engine fetched, for a consumer that is not cached.
#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn plugin_offline_second_run() {
    let fx = Fx::new();
    let spec = fx.default_spec();
    let e = fx.engine(std::slice::from_ref(&spec));
    run(&e, "//pkg:c").await.expect("c");
    drop(e);

    let total = fx.server.total();
    fx.server.go_down();
    let e = fx.engine(&[spec]);
    assert_eq!(run(&e, "//pkg:c2").await.expect("c2"), "x-bytes\n2\n");
    assert_eq!(fx.server.total(), total, "no request");
}

/// A requested asset target with no consumer is fetched before its result
/// is handed back, so its bytes are readable; it is still not cached.
#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn requested_asset_target_is_fetched() {
    let fx = Fx::new();
    let e = fx.engine(&[fx.default_spec()]);
    assert_eq!(run(&e, &format!("{P}x")).await.expect("x"), "x-bytes\n");
    assert_eq!(
        run(&e, &format!("{P}src/scripts/build.sh"))
            .await
            .expect("build.sh"),
        "build\n"
    );
    assert_eq!(fx.server.hits("/x"), 1);
    let err = run(&e, &format!("{P}src/nope")).await.expect_err("missing");
    assert!(text(&err).contains("reading the outputs of"), "{err:#}");
}

/// The assets a selection (`Engine::result`) hands back are fetched, as for a
/// target requested alone. No pattern matches an asset target, so these are
/// the assets that the matched groups collect. A missing file fails the group
/// that hands it out.
#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn assets_of_selected_groups_are_fetched() {
    let fx = Fx::new();
    std::fs::create_dir_all(fx.root.join("grp")).expect("mkdir grp");
    std::fs::write(
        fx.root.join("grp/BUILD"),
        [
            ("x", "x"),
            ("build", "src/scripts/build.sh"),
            ("nope", "src/nope"),
        ]
        .map(|(name, path)| {
            format!("target(name = \"{name}\", driver = \"group\", deps = [\"{P}{path}\"])\n")
        })
        .concat(),
    )
    .expect("write BUILD");
    let e = fx.builtins_engine(&[fx.default_spec()]);

    let addrs = ["//grp:x", "//grp:build", "//grp:nope"]
        .map(|a| heph::htaddr::parse_addr(a).expect("addr"));
    let groups =
        heph::htmatcher::Matcher::Or(addrs.clone().map(heph::htmatcher::Matcher::Addr).into());
    let (res, _) = crate::common::run_drain_events(&e, &groups).await;
    let res = res.expect("run");
    let failed: Vec<_> = res.errors.iter().map(|(addr, _)| addr).collect();
    assert_eq!(failed, [&addrs[2]]);
    let err = text(&res.errors[0].1);
    assert!(err.contains("reading the outputs of //grp:nope"), "{err}");
    let mut got: Vec<_> = res.ok.iter().map(|(_, r)| artifact_string(r)).collect();
    got.sort_unstable();
    assert_eq!(got, ["build\n", "x-bytes\n"]);
}

/// A `${read://}` value is an asset's content even when nothing staged the
/// asset before the read. The consumer's key needs no download, and neither
/// does its cache hit in a second engine.
#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn asset_read_as_a_value_is_fetched() {
    let fx = Fx::new();
    std::fs::create_dir_all(fx.root.join("val")).expect("mkdir val");
    std::fs::write(
        fx.root.join("val/BUILD"),
        "target(name = \"v\", driver = \"bash\", out = \"v.txt\", \
         run = \"printf '%s' '${read:@P@x}' > $OUT\")\n"
            .replace("@P@", P),
    )
    .expect("write BUILD");
    let spec = fx.default_spec();
    let e = fx.engine(std::slice::from_ref(&spec));
    hashin(&e, "//val:v").await;
    assert_eq!(fx.server.hits("/x"), 0, "resolving fetches nothing");
    assert_eq!(run(&e, "//val:v").await.expect("v").trim(), "x-bytes");
    assert_eq!(fx.server.hits("/x"), 1);
    drop(e);

    remove_entry(&x_entry(&fx.store(), X));
    let e = fx.engine(&[spec]);
    assert_eq!(run(&e, "//val:v").await.expect("v").trim(), "x-bytes");
    assert_eq!(fx.server.hits("/x"), 1, "a hit fetches nothing");
}

/// An entrypoint is invoked, not executed, and its tool is still fetched. The
/// script exits with an error unless the tool printed its line.
#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn asset_as_an_entrypoints_tool_is_fetched() {
    use heph::engine::{InvokeOutcome, InvokeRequest};
    let fx = Fx::new();
    std::fs::create_dir_all(fx.root.join("ep")).expect("mkdir ep");
    std::fs::write(
        fx.root.join("ep/BUILD"),
        "target(name = \"e\", driver = \"bash\", entrypoint = True, tools = [\"@P@tool\"], \
         run = \"test \\\"$(tool)\\\" = from-tool\")\n"
            .replace("@P@", P),
    )
    .expect("write BUILD");
    let e = fx.engine(&[fx.default_spec()]);
    let addr = heph::htaddr::parse_addr("//ep:e").expect("addr");
    let env = vec![("PATH".into(), "/usr/bin:/bin".into())];
    let req = InvokeRequest::new(addr, &fx.root, env);
    let run = Arc::clone(&e).invoke(e.new_state(), req);
    let res = tokio::time::timeout(Duration::from_secs(60), run).await;
    let InvokeOutcome::Exited(exit) = res.expect("in time").expect("invoke") else {
        panic!("the tool did not run");
    };
    assert_eq!(exit, hcore::process::Exit::Code(0));
    assert_eq!(fx.server.hits("/tool"), 1);
}

/// A credential's command runs a tool that is a plugin asset nothing fetched
/// before: it is fetched for the credential's own sandbox.
#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn asset_as_a_credentials_tool_is_fetched() {
    let fx = Fx::new();
    std::fs::create_dir_all(fx.root.join("cred")).expect("mkdir cred");
    std::fs::write(
        fx.root.join("cred/BUILD"),
        r#"
target(name = "c", driver = "auth.credential",
       sources = [heph.auth.exec(["login"], tools = ["@P@login"], fields = {"token": "token"})],
       present = {"env": {"T": "${token}"}})
target(name = "u", driver = "bash", out = "u.txt", cache = False, credentials = [":c"],
       run = "printf '%s' \"$T\" > $OUT")
"#
        .replace("@P@", P),
    )
    .expect("write BUILD");
    let e = fx.builtins_engine(&[fx.default_spec()]);
    assert_eq!(run(&e, "//cred:u").await.expect("u"), "from-login");
    assert_eq!(fx.server.hits("/login"), 1);
}

/// A host running `drivers` entries. It keeps the plugin's
/// [`CreateCx::assets`](plugin_testkit::CreateCx), through which the plugin
/// reads its own assets. Those calls cross the plugin interface, as a loaded
/// library's do.
#[derive(Default)]
struct CtxHost {
    ctx: Arc<std::sync::Mutex<Option<Assets>>>,
}

impl PluginHost for CtxHost {
    fn check_requires(&self, _: &str, _: &serde_json::Value) -> anyhow::Result<()> {
        Ok(())
    }
    fn components(&self) -> &[ComponentKind] {
        &[ComponentKind::Drivers]
    }
    fn requires_summary(&self) -> String {
        "anything".to_owned()
    }
    fn instantiate(&self, init: &PluginInit, source: HostedSource) -> anyhow::Result<PluginParts> {
        let load = Load {
            functions: Arc::clone(&init.functions),
            assets: Some(source.assets),
            ..plugin_testkit::load(&init.name, &init.root, &init.home)
        };
        let ctx = Arc::clone(&self.ctx);
        // The testkit takes the current runtime, and a load has none.
        let _runtime = init.runtime.enter();
        plugin_testkit::parts_with(load, move |cx| {
            *ctx.lock()
                .map_err(|err| anyhow::anyhow!("ctx lock poisoned: {err}"))? = Some(cx.assets);
            Ok(Plugin::new().driver(Arc::new(pluginexec::Driver::new_bash())))
        })
    }
}

/// An engine loading plugin `p` through [`CtxHost`] (host `ctx.c`), its
/// store at `store`. Returns the engine and the plugin's `ctx`.
fn ctx_engine(fx: &Fx, store: &Path) -> (Arc<Engine>, Assets) {
    let mut m = manifest(&fx.server.url("/"));
    m.as_object_mut()
        .expect("manifest object")
        .insert("host".to_owned(), json!({"name": "ctx.c", "requires": 1}));
    let spec = fx.spec("ctx", &m);
    let host = Arc::new(CtxHost::default());
    let e = fx.engine_mut(None, store, &[spec], |e| {
        let host = Arc::clone(&host);
        e.register_plugin("ctx", move |_| {
            Ok(PluginParts {
                hosts: vec![HostDef {
                    local: "c".to_owned(),
                    host,
                }],
                ..Default::default()
            })
        })
        .expect("ctx host");
    });
    let ctx = host.ctx.lock().expect("ctx").clone().expect("instantiated");
    (Arc::new(e), ctx)
}

/// Ten concurrent `ctx.asset("x")` calls make one fetch. Each gets a verified
/// one-file tree named by the asset. A start-up asset needs no fetch. A failed
/// fetch is not kept, so the next call retries. An archive asset's files are
/// verified when read.
#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn ctx_asset_once_per_engine() {
    let fx = Fx::new();
    fx.server.set(
        "/x",
        vec![Resp::Trickle(X.to_vec(), Duration::from_millis(300))],
    );
    let (e, ctx) = ctx_engine(&fx, &fx.store());
    let trees = futures::future::try_join_all((0..10).map(|_| ctx.asset("x")))
        .await
        .expect("x");
    for t in &trees {
        assert_eq!(t.name(), "x");
        assert!(t.is_file());
        assert_eq!(t.files().collect::<Vec<_>>(), ["x"]);
        assert_eq!(t.read("x").expect("read x"), X);
    }
    assert_eq!(fx.server.hits("/x"), 1);
    assert_eq!(e.plugin_file_counters().fetches, 1);

    let lib = ctx.asset("lib").await.expect("lib");
    assert_eq!(lib.read("lib").expect("read lib"), LIB);
    assert_eq!(e.plugin_file_counters().fetches, 1, "a start-up asset");
    assert_eq!(fx.server.hits("/lib"), 1, "fetched at load only");

    let src = ctx.asset("src").await.expect("src");
    assert!(!src.is_file());
    assert_eq!(
        src.read("scripts/build.sh").expect("read build.sh"),
        b"build\n"
    );
    assert_eq!(
        src.files().collect::<Vec<_>>(),
        ["scripts/build.sh", "scripts/extra.txt", "scripts/sub/f"]
    );

    let err = ctx.asset("nope").await.expect_err("no such asset");
    assert!(
        text(&err).contains("plugin p has no asset \"nope\""),
        "{err:#}"
    );

    // A fresh engine and store, whose first fetch of `x` fails.
    fx.server.set(
        "/x",
        vec![Resp::Status("404 Not Found"), Resp::Body(X.to_vec())],
    );
    let hits = fx.server.hits("/x");
    let (_e, ctx) = ctx_engine(&fx, &fx.dir.path().join("store2"));
    ctx.asset("x").await.expect_err("the fetch fails");
    let x = ctx.asset("x").await.expect("the next call retries");
    assert_eq!(x.read("x").expect("read x"), X);
    assert_eq!(fx.server.hits("/x"), hits + 2);
}

/// A cancelled `ctx.asset` caller gets `Cancelled` promptly while the shared
/// fetch goes on for another caller. A fetch that no caller waits on is
/// aborted, so the next call fetches again.
#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn ctx_asset_cancelled() {
    let fx = Fx::new();
    fx.server.set(
        "/x",
        vec![Resp::Trickle(X.to_vec(), Duration::from_millis(2500))],
    );
    let (_e, ctx) = ctx_engine(&fx, &fx.store());
    let waiter = tokio::spawn({
        let ctx = ctx.clone();
        async move { ctx.asset("x").await.map(|t| t.read("x")) }
    });
    // The waiter starts the fetch, so cancelling the other caller can never
    // leave it alone on the fetch and abort it.
    fx.server.wait_for_hits("/x", 1).await;
    assert_eq!(fx.server.hits("/x"), 1, "the fetch is in flight");
    let token = hcore::hasync::StdCancellationToken::new();
    let cancelled = tokio::spawn({
        let (ctx, token) = (ctx.clone(), token.clone());
        async move { ctx.asset_cancellable("x", &token).await.map(|_| ()) }
    });
    // Time for the caller to join the fetch. Nothing observes the join, so
    // on a slow runner it may be cancelled before it joins. The test then
    // passes without exercising the wait.
    tokio::time::sleep(Duration::from_millis(300)).await;
    let at = Instant::now();
    token.cancel();
    let err = cancelled
        .await
        .expect("join")
        .expect_err("the caller is cancelled");
    assert!(
        at.elapsed() < Duration::from_millis(1000),
        "{:?}",
        at.elapsed()
    );
    assert!(hplugin::error::is_cancelled(&err), "{err:#}");
    assert!(!waiter.is_finished(), "the fetch goes on");
    let x = waiter.await.expect("join").expect("x").expect("read x");
    assert_eq!(x, X);
    assert_eq!(fx.server.hits("/x"), 1);

    // Cancelling the only caller aborts its fetch, and the next call fetches.
    fx.server.set(
        "/x",
        vec![
            Resp::Trickle(X.to_vec(), Duration::from_millis(2500)),
            Resp::Body(X.to_vec()),
        ],
    );
    let (_e, ctx) = ctx_engine(&fx, &fx.dir.path().join("store2"));
    let token = hcore::hasync::StdCancellationToken::new();
    let lone = tokio::spawn({
        let (ctx, token) = (ctx.clone(), token.clone());
        async move { ctx.asset_cancellable("x", &token).await.map(|_| ()) }
    });
    fx.server.wait_for_hits("/x", 2).await;
    assert_eq!(fx.server.hits("/x"), 2, "the second fetch is in flight");
    token.cancel();
    let err = lone.await.expect("join").expect_err("cancelled");
    assert!(hplugin::error::is_cancelled(&err), "{err:#}");
    // This call answers at once. Dropping the cancelled caller took the fetch
    // out of the registry, so this call cannot join it, however slowly the
    // fetch ends.
    let at = Instant::now();
    let x = ctx.asset("x").await.expect("x");
    assert_eq!(x.read("x").expect("read x"), X);
    assert_eq!(fx.server.hits("/x"), 3, "the aborted fetch is not joined");
    assert!(
        at.elapsed() < Duration::from_millis(1500),
        "{:?}",
        at.elapsed()
    );
}

/// The file the native plugin's target depends on.
const DECL_PATH: &str = "src/scripts/build.sh";

/// A host running `providers` entries: the plugin's provider answers one
/// target, `//gen:c`, whose dep is the plugin's own file [`DECL_PATH`],
/// addressed through the SDK as a native plugin addresses it.
struct DeclHost;

impl PluginHost for DeclHost {
    fn check_requires(&self, _: &str, _: &serde_json::Value) -> anyhow::Result<()> {
        Ok(())
    }
    fn components(&self) -> &[ComponentKind] {
        &[ComponentKind::Providers]
    }
    fn requires_summary(&self) -> String {
        "anything".to_owned()
    }
    fn instantiate(&self, init: &PluginInit, _: HostedSource) -> anyhow::Result<PluginParts> {
        let dep = hplugin_sdk::plugin_file_in(&init.name, DECL_PATH)?;
        let target = heph::pluginstatictarget::Target {
            addr: "//gen:c".to_owned(),
            driver: "bash".to_owned(),
            run: Some("cat $SRC > $OUT".to_owned()),
            out: std::collections::HashMap::from([(String::new(), vec!["c.txt".to_owned()])]),
            deps: std::collections::HashMap::from([(String::new(), vec![dep.to_string()])]),
            ..Default::default()
        };
        Ok(PluginParts {
            provider: Some(Box::new(heph::pluginstatictarget::Provider::new(vec![
                target,
            ])?)),
            ..Default::default()
        })
    }
}

/// `m` hosted by [`DeclHost`] (host `decl.q`, its `lib` a `providers`
/// entry).
fn decl_manifest(mut m: Value) -> Value {
    let o = m.as_object_mut().expect("manifest object");
    o.insert("host".to_owned(), json!({"name": "decl.q", "requires": 1}));
    o.insert("entries".to_owned(), json!({"providers": "lib"}));
    m
}

/// An engine loading `spec` with [`DeclHost`] registered.
fn decl_engine(fx: &Fx, store: &Path, spec: PluginSpec) -> Arc<Engine> {
    Arc::new(fx.engine_mut(None, store, &[spec], |e| {
        e.register_plugin("decl", |_| {
            Ok(PluginParts {
                hosts: vec![HostDef {
                    local: "q".to_owned(),
                    host: Arc::new(DeclHost),
                }],
                ..Default::default()
            })
        })
        .expect("decl host");
    }))
}

/// A native plugin's dep built with `plugin_file` is the address a BUILD
/// file names (what `heph.plugin.file` gives), and resolves to the asset's
/// file. Its consumer's key moves with a `local` file's bytes and exec bit,
/// and with a `url` asset's checksum.
#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn native_plugin_declares_asset_dep() {
    use std::os::unix::fs::PermissionsExt as _;
    let want = heph::htaddr::parse_addr(&format!("{P}\"{DECL_PATH}\"")).expect("addr");
    assert_eq!(
        hplugin_sdk::plugin_file_in("p", DECL_PATH).expect("plugin_file"),
        want
    );

    // `local`: the consumer runs, and its key follows the file.
    let fx = Fx::new();
    let (spec, dir) = local_spec(&fx, false);
    let path = std::path::PathBuf::from(match &spec.identifier {
        PluginIdentifier::Path(p) => p.clone(),
        other => panic!("{other:?}"),
    });
    let m: Value =
        serde_json::from_slice(&std::fs::read(&path).expect("read manifest")).expect("json");
    std::fs::write(&path, decl_manifest(m).to_string()).expect("write manifest");
    let e = decl_engine(&fx, &fx.store(), spec);
    assert_eq!(run(&e, "//gen:c").await.expect("c"), "build\n");
    let key = hashin(&e, "//gen:c").await;
    assert_eq!(hashin(&e, "//gen:c").await, key, "unedited, the same key");
    let file = dir.join("tree").join(DECL_PATH.trim_start_matches("src/"));
    std::fs::write(&file, b"build, edited\n").expect("edit");
    let edited = hashin(&e, "//gen:c").await;
    assert_ne!(edited, key, "the bytes move the key");
    std::fs::set_permissions(&file, std::fs::Permissions::from_mode(0o755)).expect("chmod");
    assert_ne!(
        hashin(&e, "//gen:c").await,
        edited,
        "the exec bit moves the key"
    );
    assert_eq!(fx.server.total(), 0, "a local plugin fetches nothing");

    // `url`: the same file in a release whose archive checksum moved.
    let fx = Fx::new();
    let base = fx.server.url("/");
    let mut keys = Vec::new();
    for (tar, extra) in [("src.tar", b"e1\n"), ("src2.tar", b"e2\n")] {
        let mut m = decl_manifest(manifest(&base));
        m.as_object_mut()
            .and_then(|o| o.get_mut("assets"))
            .and_then(Value::as_object_mut)
            .expect("assets")
            .insert(
                "src".to_owned(),
                json!([{"url": format!("{base}{tar}"), "encoding": "tar",
                        "checksum": sum(&src_tar(extra))}]),
            );
        let e = decl_engine(&fx, &fx.store(), fx.spec("p", &m));
        assert_eq!(run(&e, "//gen:c").await.expect("c"), "build\n");
        keys.push(hashin(&e, "//gen:c").await);
    }
    assert_ne!(keys[0], keys[1], "the checksum moves the key");
}

/// A local HTTP/1.1 server. Each path answers from its list in order, and
/// repeats the last answer. A path with no list gets a 404. The server records
/// every request's path.
pub(crate) mod server {
    use std::collections::{HashMap, VecDeque};
    use std::io::{Read, Write};
    use std::net::{TcpListener, TcpStream};
    use std::sync::atomic::{AtomicBool, Ordering};
    use std::sync::{Arc, Mutex};
    use std::time::Duration;

    #[derive(Clone, Debug)]
    pub(crate) enum Resp {
        Body(Vec<u8>),
        Status(&'static str),
        /// The body, written in 16 slices spread over the duration.
        Trickle(Vec<u8>, Duration),
    }

    pub(crate) struct Server {
        base: String,
        shared: Arc<Shared>,
    }

    struct Shared {
        routes: Mutex<HashMap<String, VecDeque<Resp>>>,
        hits: Mutex<Vec<String>>,
        down: AtomicBool,
    }

    pub(crate) fn serve(routes: Vec<(&str, Vec<Resp>)>) -> Server {
        let listener = TcpListener::bind("127.0.0.1:0").expect("bind");
        let base = format!("http://{}", listener.local_addr().expect("addr"));
        let shared = Arc::new(Shared {
            routes: Mutex::new(
                routes
                    .into_iter()
                    .map(|(path, answers)| (path.to_owned(), answers.into()))
                    .collect(),
            ),
            hits: Mutex::default(),
            down: AtomicBool::new(false),
        });
        let accepting = Arc::clone(&shared);
        std::thread::spawn(move || {
            for stream in listener.incoming() {
                let Ok(stream) = stream else { return };
                let shared = Arc::clone(&accepting);
                std::thread::spawn(move || answer(&shared, stream));
            }
        });
        Server { base, shared }
    }

    fn answer(shared: &Shared, mut s: TcpStream) {
        let mut req = Vec::new();
        let mut buf = [0u8; 4096];
        while !req.windows(4).any(|w| w == b"\r\n\r\n") {
            match s.read(&mut buf) {
                Ok(0) | Err(_) => break,
                Ok(n) => req.extend_from_slice(buf.get(..n).unwrap_or_default()),
            }
        }
        let head = String::from_utf8_lossy(&req);
        let path = head.split(' ').nth(1).unwrap_or("").to_owned();
        let resp = if shared.down.load(Ordering::SeqCst) {
            Resp::Status("503 Service Unavailable")
        } else {
            let mut routes = shared.routes.lock().expect("routes");
            match routes.get_mut(&path) {
                Some(q) if q.len() > 1 => q.pop_front().expect("answer"),
                Some(q) => q.front().cloned().expect("answer"),
                None => Resp::Status("404 Not Found"),
            }
        };
        shared.hits.lock().expect("hits").push(path);
        let header = |s: &mut TcpStream, len: usize| {
            write!(
                s,
                "HTTP/1.1 200 OK\r\ncontent-length: {len}\r\nconnection: close\r\n\r\n"
            )
        };
        // A client that hung up is no failure of the server's.
        let _written: std::io::Result<()> = match resp {
            Resp::Body(body) => header(&mut s, body.len()).and_then(|()| s.write_all(&body)),
            Resp::Status(status) => write!(
                s,
                "HTTP/1.1 {status}\r\ncontent-length: 4\r\nconnection: close\r\n\r\nnope"
            ),
            Resp::Trickle(body, over) => header(&mut s, body.len()).and_then(|()| {
                let slice = body.len().div_ceil(16).max(1);
                for part in body.chunks(slice) {
                    std::thread::sleep(over / 16);
                    s.write_all(part)?;
                    s.flush()?;
                }
                Ok(())
            }),
        };
    }

    impl Server {
        pub(crate) fn url(&self, path: &str) -> String {
            format!("{}{path}", self.base)
        }

        /// From now on `path` answers `answers`.
        pub(crate) fn set(&self, path: &str, answers: Vec<Resp>) {
            self.shared
                .routes
                .lock()
                .expect("routes")
                .insert(path.to_owned(), answers.into());
        }

        /// Requests for `path` so far.
        pub(crate) fn hits(&self, path: &str) -> usize {
            self.shared
                .hits
                .lock()
                .expect("hits")
                .iter()
                .filter(|p| *p == path)
                .count()
        }

        /// Requests so far, any path.
        pub(crate) fn total(&self) -> usize {
            self.shared.hits.lock().expect("hits").len()
        }

        /// From now on every request gets a 503: the host is gone.
        pub(crate) fn go_down(&self) {
            self.shared.down.store(true, Ordering::SeqCst);
        }

        /// Waits until `path` has had at least `n` requests. A request is
        /// counted when it arrives, before any of its answer is written, so
        /// on return `n` of them are in flight or done. It polls, because on a
        /// slow runner a fixed sleep can end too early. The deadline is long
        /// for the same reason.
        pub(crate) async fn wait_for_hits(&self, path: &str, n: usize) {
            let deadline = std::time::Instant::now() + Duration::from_secs(30);
            loop {
                let seen = self.hits(path);
                if seen >= n {
                    return;
                }
                assert!(
                    std::time::Instant::now() < deadline,
                    "waited 30s for {n} request(s) to {path}, saw {seen}"
                );
                tokio::time::sleep(Duration::from_millis(5)).await;
            }
        }
    }
}
