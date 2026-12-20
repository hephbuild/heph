use std::sync::Arc;
use std::sync::atomic::{AtomicUsize, Ordering};

use serde_json::json;

use super::*;
use crate::engine::PluginParts;
use crate::engine::plugin_host::HostDef;
use crate::engine::plugin_host::tests::{FakeHost, Returns, parts};
use crate::engine::plugin_manifest::EntryKind::{Drivers, Functions};

#[test]
fn resolve_path_expands_tilde_and_anchors_relatives() {
    let base = Path::new("/base");
    let home = std::env::var_os("HOME").map(PathBuf::from).expect("HOME");
    // `~/` and bare `~` expand to $HOME (absolute → base ignored).
    assert_eq!(
        resolve_path("~/.heph/plugins/go.json", base),
        home.join(".heph/plugins/go.json")
    );
    assert_eq!(resolve_path("~", base), home);
    // Absolute stays as-is; `~user`/embedded `~` are not tilde-expanded.
    assert_eq!(resolve_path("/abs/path", base), PathBuf::from("/abs/path"));
    // Relative (incl. `~user`) anchors onto base.
    assert_eq!(resolve_path("rel/path", base), base.join("rel/path"));
    assert_eq!(resolve_path("~bob/x", base), base.join("~bob/x"));
}

/// The old URL-keyed dylib cache goes, whole; a missing one is no error.
#[test]
fn legacy_plugin_cache_removed() {
    let dir = tempfile::tempdir().expect("tempdir");
    let legacy = dir.path().join("plugins").join(format!(
        "{}-{}",
        std::env::consts::OS,
        std::env::consts::ARCH
    ));
    std::fs::create_dir_all(legacy.join("checksum-stamps")).expect("mkdir");
    std::fs::write(legacy.join("0123-demo.so"), b"x").expect("write");
    let store = dir.path().join("plugins").join("store");
    std::fs::create_dir_all(&store).expect("mkdir store");

    assert!(remove_legacy_plugin_cache_in(dir.path()).expect("remove"));
    assert!(!legacy.exists());
    assert!(store.exists(), "the store is not the legacy cache");
    assert!(!remove_legacy_plugin_cache_in(dir.path()).expect("again"));
}

/// An engine on a temp workspace, with a temp plugin store selecting
/// linux/amd64 and drawing nothing.
struct Env {
    engine: Engine,
    load: PluginLoad,
    dir: hcore::fsutil::TempDir,
    _rt: tokio::runtime::EnterGuard<'static>,
}

fn env() -> Env {
    let rt = crate::engine::test_rt_enter();
    let dir = hcore::fsutil::tempdir().expect("tempdir");
    let engine =
        Engine::new(crate::engine::Config::for_tests(dir.path().join("ws"))).expect("engine");
    let load = PluginLoad::new(
        &dir.path().join("store"),
        Platform::new("linux", "amd64"),
        DownloadUi::new(None),
    );
    Env {
        engine,
        load,
        dir,
        _rt: rt,
    }
}

fn path_spec(path: &Path) -> config_yaml::PluginSpec {
    config_yaml::PluginSpec {
        identifier: config_yaml::PluginIdentifier::Path(path.display().to_string()),
        options: config_yaml::Options::new(),
        checksum: None,
    }
}

fn builtin_spec(name: &str) -> config_yaml::PluginSpec {
    config_yaml::PluginSpec {
        identifier: config_yaml::PluginIdentifier::Builtin(name.to_owned()),
        options: config_yaml::Options::new(),
        checksum: None,
    }
}

/// `sha256:<hex>` of `bytes`.
fn sum(bytes: &[u8]) -> String {
    use sha2::Digest as _;
    format!("sha256:{}", hex::encode(sha2::Sha256::digest(bytes)))
}

/// The store key of an `identity`, non-executable file asset of `bytes`.
fn file_key(bytes: &[u8]) -> hplugin_store::StoreKey {
    hplugin_store::Variant {
        encoding: hplugin_store::Encoding::Identity,
        executable: false,
        checksum: hplugin_store::Checksum::parse(&sum(bytes)).expect("checksum"),
    }
    .key()
}

/// Writes `files` (name, bytes) into `dir`, creating it.
fn write_files(dir: &Path, files: &[(&str, &[u8])]) {
    std::fs::create_dir_all(dir).expect("mkdir");
    for (name, bytes) in files {
        std::fs::write(dir.join(name), bytes).expect("write");
    }
}

/// Writes manifest `v` to `dir/<name>.json` and returns its path.
fn write_manifest(dir: &Path, v: &serde_json::Value) -> PathBuf {
    std::fs::create_dir_all(dir).expect("mkdir");
    let name = v["name"].as_str().expect("name");
    let path = dir.join(format!("{name}.json"));
    std::fs::write(&path, v.to_string()).expect("write manifest");
    path
}

impl Env {
    /// Registers builtin plugin `plugin` (applied in `register_plugin`
    /// order) providing `hosts` as `<plugin>.<local>`.
    fn hosts(&mut self, plugin: &str, hosts: Vec<(&str, Arc<FakeHost>)>) {
        let defs = hosts_of(hosts);
        self.engine
            .register_plugin(plugin, |_| {
                Ok(PluginParts {
                    hosts: defs,
                    ..Default::default()
                })
            })
            .expect("register host plugin");
    }

    fn load(&mut self, specs: &[config_yaml::PluginSpec]) -> anyhow::Result<()> {
        self.engine.register_plugins_with(specs, &self.load)
    }
}

fn hosts_of(hosts: Vec<(&str, Arc<FakeHost>)>) -> Vec<HostDef> {
    hosts
        .into_iter()
        .map(|(local, host)| HostDef {
            local: local.to_owned(),
            host,
        })
        .collect()
}

fn host(name: &str) -> serde_json::Value {
    json!({"name": name, "requires": 1})
}

/// Plugin `name` on host `h`, entries as given, assets as given.
fn manifest(
    name: &str,
    h: &str,
    entries: serde_json::Value,
    assets: serde_json::Value,
) -> serde_json::Value {
    json!({
        "manifest": 1, "name": name, "version": "1.0.0",
        "host": host(h), "entries": entries, "assets": assets,
    })
}

/// A builtin host listed after the plugin it hosts in `plugins:` still runs
/// it: builtins are applied before any manifest plugin loads.
#[test]
fn host_listed_after_plugin() {
    let mut e = env();
    let late = FakeHost::echo("late.h", &[Functions]);
    let defs = hosts_of(vec![("h", Arc::clone(&late))]);
    e.engine
        .register_plugin_factory("late", move |_, _| {
            Ok(PluginParts {
                hosts: defs,
                ..Default::default()
            })
        })
        .expect("factory");
    let dir = e.dir.path().join("p");
    write_files(&dir, &[("lib.txt", b"lib")]);
    let m = write_manifest(
        &dir,
        &manifest(
            "p",
            "late.h",
            json!({"functions": "lib"}),
            json!({"lib": [{"local": "lib.txt"}]}),
        ),
    );
    e.load(&[path_spec(&m), builtin_spec("late")])
        .expect("loads");
    assert_eq!(late.calls().len(), 1);
    assert!(e.engine.plugin_tree("p").is_some());
}

/// `a.x` succeeds and `b.y` fails: `a.x`'s parts are dropped, and nothing
/// holds the start-up asset any more, so the store can remove it.
#[test]
fn host_fail_fast_drops_parts() {
    let mut e = env();
    let drops = Arc::new(AtomicUsize::new(0));
    let counted: Returns = {
        let drops = Arc::clone(&drops);
        Box::new(move |_| Ok(parts(&[Functions], Some(&drops))))
    };
    let a = FakeHost::new("a.x", &[Functions], counted);
    e.hosts("a", vec![("x", Arc::clone(&a))]);
    let b = FakeHost::new("b.y", &[Drivers], Box::new(|_| anyhow::bail!("b.y broke")));
    e.hosts("b", vec![("y", Arc::clone(&b))]);
    let lib: &[u8] = b"the library";
    let dir = e.dir.path().join("p");
    write_files(&dir, &[("lib.bin", lib)]);
    let m = write_manifest(
        &dir,
        &manifest(
            "p",
            "a.x",
            json!({"functions": "lib", "drivers": {"host": host("b.y"), "path": "lib"}}),
            json!({"lib": [{"url": "lib.bin", "checksum": sum(lib)}]}),
        ),
    );
    let err = format!("{:#}", e.load(&[path_spec(&m)]).expect_err("b.y fails"));
    assert!(err.contains("(host b.y,"), "{err}");
    assert_eq!(drops.load(Ordering::SeqCst), 1, "a.x's parts are dropped");
    assert!(e.engine.plugin_tree("p").is_none());

    // The fake records each call's tree; a real host keeps it only through
    // the parts it returned, which are gone.
    a.calls().clear();
    b.calls().clear();
    let key = file_key(lib);
    assert!(
        e.load.store.entry_dir(&key).exists(),
        "the asset was stored"
    );
    let removal = e.load.store.force([key]).expect("force");
    assert!(removal.skipped.is_empty(), "{:?}", removal.skipped);
    assert_eq!(removal.removed, vec![key]);
}

/// A manifest named `types` is refused before anything is loaded: `heph.types`
/// is heph's own namespace, like `heph.core`.
#[test]
fn types_name_reserved() {
    let mut e = env();
    let manifest = e.dir.path().join("types-plugin.json");
    std::fs::write(
        &manifest,
        br#"{"manifest": 1, "name": "types", "version": "1.0.0",
            "host": {"name": "core.native", "requires": "0.0.0"},
            "entries": {"drivers": "lib"},
            "assets": {"lib": [{"os": "linux", "arch": "amd64", "local": "lib.so"}]}}"#,
    )
    .expect("write");
    let err = e
        .engine
        .register_plugins_with(&[path_spec(&manifest)], &e.load)
        .expect_err("types is reserved");
    let msg = format!("{err:#}");
    assert!(msg.contains("\"types\" is reserved"), "{msg}");
    assert!(msg.contains(&manifest.display().to_string()), "{msg}");
}
