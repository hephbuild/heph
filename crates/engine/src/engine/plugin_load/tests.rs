//! Loading plugins as the config lists them: in which order, what is downloaded and what comes from
//! the store, and how a load fails. The downloads are from a server in the test.

use std::sync::Arc;
use std::sync::atomic::{AtomicUsize, Ordering};
use std::time::Duration;

use hcore::hmemoizer::downcast_chain_ref;
use serde_json::json;

use super::*;
use crate::engine::PluginParts;
use crate::engine::plugin_host::tests::{FakeHost, Returns, parts};
use crate::engine::plugin_host::{HostDef, HostedSource, TreeHold};
use crate::engine::plugin_manifest::EntryKind::{Drivers, Functions, Providers};

mod server;
use server::{Resp, serve, serve_slow};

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

/// The progress line names the manifest's file, without the url's secrets.
#[test]
fn manifest_label_hides_secrets() {
    for (url, want) in [
        ("https://h/r/p.json", "p.json"),
        ("https://u:s3cret@h/r/p.json?sig=s3cret/s3cret", "p.json"),
        ("https://u:s3cret?w@h/p.json", "<redacted>"),
    ] {
        assert_eq!(
            assets::manifest_label(url),
            format!("plugin manifest {want}")
        );
    }
}

/// The dylib cache of older hephs, keyed by url, is removed whole. A missing one
/// is no error.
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

/// Stores `bytes` as an `identity` file asset and drops the hold: an entry
/// nothing holds, as a previous run leaves it.
fn store_file(e: &Env, bytes: &[u8]) -> hplugin_store::StoreKey {
    let src = e.dir.path().join(format!("src-{}", hex::encode(bytes)));
    std::fs::write(&src, bytes).expect("write source");
    let variant = hplugin_store::Variant {
        encoding: hplugin_store::Encoding::Identity,
        executable: false,
        checksum: hplugin_store::Checksum::parse(&sum(bytes)).expect("checksum"),
    };
    let held = e
        .load
        .store
        .ensure(&variant, &hplugin_store::FileSource::new(&src), &|| false)
        .expect("store");
    held.key()
}

/// Plugin `p` with start-up asset `lib` and lazy asset `data`, both beside
/// its `path:` manifest (so stored, not used in place).
fn lib_and_data(e: &Env) -> PathBuf {
    let dir = e.dir.path().join("p");
    write_files(&dir, &[("lib.bin", b"lib"), ("data.bin", b"data")]);
    write_manifest(
        &dir,
        &manifest(
            "p",
            "a.f",
            json!({"functions": "lib"}),
            json!({"lib": url_asset("lib.bin", b"lib"), "data": url_asset("data.bin", b"data")}),
        ),
    )
}

/// `resolve-plugins --force` removes the assets the workspace references,
/// start-up or lazy, and nothing else; the start-up asset the loaded plugin
/// holds is skipped and named with its holder.
#[test]
fn force_reports_held_assets() {
    let mut e = env();
    let (a, _) = two_hosts(&mut e);
    let m = lib_and_data(&e);
    e.load(&[path_spec(&m)]).expect("loads");
    a.calls().clear();
    let data = store_file(&e, b"data");
    let other = store_file(&e, b"other");

    let removal = e.load.force(&[path_spec(&m)], &e.ws()).expect("force");
    assert_eq!(removal.removed, vec![data]);
    assert_eq!(
        removal.skipped,
        vec![hplugin_store::Skipped {
            key: file_key(b"lib"),
            holder: hplugin_store::Holder::ThisProcess,
        }]
    );
    let line = removal.skipped[0].to_string();
    assert_eq!(
        line,
        format!("{}: skipped, held by this process", file_key(b"lib"))
    );
    assert!(
        e.load.store.entry_dir(&other).exists(),
        "an asset the workspace does not reference is not touched"
    );
}

/// `tool gc` keeps what the workspace references, whatever its age, and
/// removes an old unreferenced asset; a `url:` manifest's own entry counts
/// as referenced.
#[test]
fn gc_keeps_what_the_workspace_references() {
    let mut e = env();
    two_hosts(&mut e);
    let m = lib_and_data(&e);
    let v = manifest(
        "q",
        "a.f",
        json!({"functions": "lib"}),
        json!({"lib": url_asset("qlib", b"qlib")}),
    );
    let bytes = v.to_string().into_bytes();
    let srv = serve(vec![
        ("/q.json", vec![Resp::Body(bytes.clone())]),
        ("/qlib", vec![Resp::Body(b"qlib".to_vec())]),
    ]);
    let specs = [path_spec(&m), url_spec(&srv.url("/q.json"), &sum(&bytes))];
    e.load(&specs).expect("loads");
    // The next run: nothing of this workspace is held.
    e.next_run(2);
    let data = store_file(&e, b"data");
    let other = store_file(&e, b"other");

    let later = std::time::SystemTime::now() + Duration::from_secs(31 * 24 * 60 * 60);
    let removal = e.load.gc(&specs, &e.ws(), later).expect("gc");
    assert_eq!(removal.removed, vec![other]);
    assert!(removal.skipped.is_empty(), "{:?}", removal.skipped);
    for key in [file_key(b"lib"), data, file_key(b"qlib"), file_key(&bytes)] {
        assert!(e.load.store.entry_dir(&key).exists(), "{key} kept");
    }
    assert_eq!(
        srv.hits("/q.json"),
        1,
        "the manifest is read from the store"
    );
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
    env_on(Platform::new("linux", "amd64"))
}

fn env_on(platform: Platform) -> Env {
    let rt = crate::engine::test_rt_enter();
    let dir = hcore::fsutil::tempdir().expect("tempdir");
    let engine = engine_at(&dir.path().join("ws"));
    let load = PluginLoad::new(&dir.path().join("store"), platform);
    Env {
        engine,
        load,
        dir,
        _rt: rt,
    }
}

fn engine_at(root: &Path) -> Engine {
    std::fs::create_dir_all(root).expect("mkdir ws");
    Engine::new(crate::engine::Config::for_tests(root)).expect("engine")
}

impl Env {
    /// A fresh engine on its own workspace, sharing this one's store: the
    /// next `heph` run.
    fn next_run(&mut self, n: usize) {
        self.engine = engine_at(&self.dir.path().join(format!("ws{n}")));
    }

    fn ws(&self) -> PathBuf {
        self.dir.path().join("ws")
    }
}

fn path_spec(path: &Path) -> config_yaml::PluginSpec {
    config_yaml::PluginSpec {
        identifier: config_yaml::PluginIdentifier::Path(path.display().to_string()),
        options: config_yaml::Options::new(),
        checksum: None,
        remote_cache_writes: false,
    }
}

fn builtin_spec(name: &str) -> config_yaml::PluginSpec {
    config_yaml::PluginSpec {
        identifier: config_yaml::PluginIdentifier::Builtin(name.to_owned()),
        options: config_yaml::Options::new(),
        checksum: None,
        remote_cache_writes: false,
    }
}

fn url_spec(url: &str, checksum: &str) -> config_yaml::PluginSpec {
    config_yaml::PluginSpec {
        identifier: config_yaml::PluginIdentifier::Url(url.to_owned()),
        options: config_yaml::Options::new(),
        checksum: Some(checksum.to_owned()),
        remote_cache_writes: false,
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
    let manifest = e.dir.path().join("plugin-types.json");
    std::fs::write(
        &manifest,
        br#"{"manifest": 1, "name": "types", "version": "1.0.0",
            "host": {"name": "core.native", "requires": {"protocol": [1, 1]}},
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

/// A plugin released before heph's plugin protocol: the error names it and the
/// config file its entry is in, and is typed.
#[test]
fn a_plugin_from_before_the_protocol_says_what_to_do() {
    use hplugin_abi::agree::{Reason, Refused};

    let mut e = env();
    let bytes = include_bytes!("manifest/testdata/released_before_protocol.json");
    let srv = serve(vec![("/old.json", vec![Resp::Body(bytes.to_vec())])]);
    let url = srv.url("/old.json");
    let path = e.dir.path().join("old.json");
    std::fs::write(&path, bytes).expect("write");
    let name = serde_json::from_slice::<serde_json::Value>(bytes).expect("json")["name"].clone();
    let version = "v1.0.0-alpha-build.675.4635+g0a5ff686";
    let before = "was built before heph's plugin protocol.";
    for (spec, src, help) in [
        (
            url_spec(&url, &sum(bytes)),
            url.clone(),
            "Replace its entry in .hephconfig: heph tool plugin add <url of a release made for \
             this heph>",
        ),
        (
            path_spec(&path),
            path.display().to_string(),
            "Rebuild or repack it.",
        ),
    ] {
        let loaded = e.engine.register_plugins_with(&[spec], &e.load);
        let err = loaded.expect_err("from before the protocol");
        let refused = downcast_chain_ref::<Refused>(&err).expect("typed");
        assert_eq!(refused.reason, Reason::BuiltBeforeProtocol);
        assert_eq!(
            format!("{err:#}"),
            format!("plugin {name} {version} (manifest {src}) {before} {help}")
        );
    }
}

/// Four entries that fail at four stages (a builtin, reading, checking, loading)
/// and two good ones give one error, in the config's order whatever the stage,
/// and the good ones still load. An engine that leaves refused plugins out has
/// the good ones.
#[test]
fn every_stage_is_in_one_error_and_the_good_go_on() {
    let mut e = env();
    let lib: &[u8] = b"the library";
    let write = |e: &Env, name: &str, h: &str, extra: serde_json::Value| {
        let dir = e.dir.path().join(name);
        write_files(&dir, &[("lib.bin", lib)]);
        let assets = json!({"lib": [{"url": "lib.bin", "checksum": sum(lib)}]});
        let mut m = manifest(name, h, json!({"functions": "lib"}), assets);
        if !extra.is_null() {
            m["host"] = extra;
        }
        path_spec(&write_manifest(&dir, &m))
    };
    let old = e.dir.path().join("old.json");
    let bytes = include_bytes!("manifest/testdata/released_before_protocol.json");
    std::fs::write(&old, bytes).expect("write");
    let too_new = json!({"name": "core.native", "requires": {"protocol": [900, 901], "needs": []}});
    let refused = [
        write(&e, "broken", "a.broken", json!(null)),
        write(&e, "newer", "", too_new),
        path_spec(&old),
    ];
    let good = [
        write(&e, "first", "a.good", json!(null)),
        write(&e, "last", "a.good", json!(null)),
    ];
    let [broken, newer, old] = refused;
    let [first, last] = good;
    let specs = [first, broken, newer, builtin_spec("nope"), old, last];

    let with_hosts = |e: &mut Env| {
        let good = FakeHost::echo("a.good", &[Functions]);
        let broken: Returns = Box::new(|_| Err(plugin_id("broken").broken("no table").into()));
        let broken = FakeHost::new("a.broken", &[Functions], broken);
        e.hosts("a", vec![("good", good), ("broken", broken)]);
    };
    with_hosts(&mut e);
    let err = e.load(&specs).expect_err("four are bad");
    let all = downcast_chain_ref::<hcore::hmemoizer::MultiError>(&err);
    let all: Vec<_> = (all.expect("one error for all").0.iter())
        .map(|why| format!("{why:#}"))
        .collect();
    let starts = [
        "plugin \"broken\"",
        "plugin \"newer\"",
        "apply builtin plugin `nope`",
        "plugin \"go\"",
    ];
    assert_eq!(all.len(), starts.len(), "{all:#?}");
    for (why, start) in all.iter().zip(starts) {
        assert!(why.starts_with(start), "{why:?} is not of {start:?}");
    }

    // Without the entry whose fault is no refusal.
    e.next_run(1);
    with_hosts(&mut e);
    e.engine.leave_out_refused_plugins();
    let specs: Vec<_> = (specs.into_iter())
        .filter(|spec| !matches!(spec.identifier, config_yaml::PluginIdentifier::Builtin(_)))
        .collect();
    e.load(&specs).expect("the refused ones are left out");
    let out: Vec<_> = (e.engine.refused_plugins().iter())
        .map(|p| (p.name.as_str(), p.reason()))
        .collect();
    let expected = [
        ("broken", "broken"),
        ("newer", "plugin_too_new"),
        ("go", "built_before_protocol"),
    ];
    assert_eq!(out, expected);
    for name in ["first", "last"] {
        assert!(e.engine.plugin_tree(name).is_some(), "{name} is loaded");
    }
}

/// A plugin is found by the name in its manifest and not by its file's: with its
/// options and an absolute path, or its refusal. One that cannot be read is an
/// error only for a name that no other has.
#[test]
fn a_configured_plugin_is_found_by_its_name() {
    let e = env();
    let root = e.dir.path();
    let assets = json!({"lib": [{"local": "lib"}]});
    let m = manifest("acme", "a.f", json!({"functions": "lib"}), assets).to_string();
    write_files(&root.join("elsewhere"), &[("plugin.json", m.as_bytes())]);
    let old = include_bytes!("manifest/testdata/released_before_protocol.json");
    std::fs::write(root.join("old.json"), old).expect("write");
    let mut acme = path_spec(Path::new("elsewhere/plugin.json"));
    acme.options.insert("color".to_owned(), "red".into());
    let mut specs = vec![
        builtin_spec("fs"),
        path_spec(Path::new("old.json")),
        path_spec(Path::new("gone.json")),
        acme,
    ];

    let find = |specs: &[_], name| e.load.configured(specs, root, name);
    let found = find(&specs, "acme").expect("read").expect("configured");
    let found = found.expect("not refused");
    assert_eq!(found.manifest.name, "acme");
    let path = root.join("elsewhere/plugin.json").display().to_string();
    let config_yaml::PluginIdentifier::Path(at) = &found.spec.identifier else {
        panic!("{:?}", found.spec);
    };
    assert_eq!(*at, path);
    assert_eq!(found.spec.options.len(), 1);

    let refused = find(&specs, "go").expect("read").expect("configured");
    let refused = refused.expect_err("from before the protocol");
    assert_eq!(refused.reason(), "built_before_protocol");
    assert_eq!(
        refused.manifest(),
        root.join("old.json").display().to_string()
    );

    let unread = find(&specs, "elsewhere").expect_err("gone.json might be it");
    assert!(format!("{unread:#}").contains("gone.json"), "{unread:#}");
    specs.remove(2);
    for name in ["elsewhere", "fs", "acm"] {
        assert!(find(&specs, name).expect("read").is_none(), "{name}");
    }
}

fn plugin_id(name: &str) -> hplugin_abi::agree::PluginId {
    hplugin_abi::agree::PluginId {
        name: name.to_owned(),
        ..Default::default()
    }
}

/// The plugin that has the host is refused, so the one that runs on it is refused
/// for that reason, whichever is listed first. A host that no plugin has stays
/// the fault of the plugin that names it.
#[test]
fn a_plugin_on_a_refused_host_says_whose_fault_it_is() {
    let mut e = env();
    let assets = json!({"lib": [{"url": "lib.bin", "checksum": sum(b"lib")}]});
    let on = |e: &Env, name: &str, h: serde_json::Value| {
        let mut m = manifest(name, "", json!({"functions": "lib"}), assets.clone());
        m["host"] = h;
        path_spec(&write_manifest(&e.dir.path().join(name), &m))
    };
    let too_new = json!({"name": "core.native", "requires": {"protocol": [900, 901], "needs": []}});
    let guest = on(&e, "guest", host("wasm.module"));
    let provider = on(&e, "wasm", too_new);
    let says = "runs on host \"wasm.module\", whose plugin \"wasm\" is not loaded. Nothing is known \
                to be wrong with \"guest\" itself: fix \"wasm\" first.";
    let entries = [guest.clone(), provider];
    let err = e.load(&entries).expect_err("both are refused");
    let all = downcast_chain_ref::<hcore::hmemoizer::MultiError>(&err).expect("both");
    let guests = format!("{:#}", all.0[0]);
    assert!(guests.ends_with(says), "{guests}");
    let providers = format!("{:#}", all.0[1]);
    assert!(providers.contains("needs protocol 900"), "{providers}");

    // `tool plugin add` and `list`, which the user repairs the config with, still
    // work.
    e.next_run(1);
    e.engine.leave_out_refused_plugins();
    e.load(&entries).expect("both are left out");
    let out: Vec<_> = (e.engine.refused_plugins().iter())
        .map(|p| (p.name.as_str(), p.reason()))
        .collect();
    assert_eq!(out, [("guest", "host_refused"), ("wasm", "plugin_too_new")]);

    // A builtin that could not be applied has no hosts either.
    e.next_run(2);
    e.engine
        .register_plugin_factory("wasm", |_, _| anyhow::bail!("a wrong option"))
        .expect("a factory");
    let entries = [guest.clone(), builtin_spec("wasm")];
    let err = format!("{:#}", e.load(&entries).expect_err("neither loads"));
    assert!(
        err.contains(says) && err.contains("a wrong option"),
        "{err}"
    );

    e.next_run(3);
    e.engine.leave_out_refused_plugins();
    let err = e
        .load(std::slice::from_ref(&guest))
        .expect_err("nobody has the host");
    let err = format!("{err:#}");
    assert!(
        err.contains("entries.functions needs host \"wasm.module\", which is not registered"),
        "{err}"
    );

    // An entry with no checksum is not read, so it may be the host's plugin's.
    e.next_run(4);
    e.engine.leave_out_refused_plugins();
    let mut bare = url_spec("http://127.0.0.1:1/p.json", "");
    bare.checksum = None;
    e.load(&[guest, bare]).expect("both are left out");
    let [guest] = e.engine.refused_plugins() else {
        panic!("{:?}", e.engine.refused_plugins());
    };
    assert!(guest.message().ends_with(says), "{}", guest.message());
}

/// Host `a.f` (functions) and `b.d` (drivers), echoing their entries.
fn two_hosts(e: &mut Env) -> (Arc<FakeHost>, Arc<FakeHost>) {
    let a = FakeHost::echo("a.f", &[Functions]);
    let b = FakeHost::echo("b.d", &[Drivers]);
    e.hosts("a", vec![("f", Arc::clone(&a))]);
    e.hosts("b", vec![("d", Arc::clone(&b))]);
    (a, b)
}

/// A file asset at `url` holding `bytes`.
fn url_asset(url: &str, bytes: &[u8]) -> serde_json::Value {
    json!([{"url": url, "checksum": sum(bytes)}])
}

/// The plugin names of the registered providers, in registration order.
fn provider_plugins(engine: &Engine) -> Vec<String> {
    engine
        .providers
        .iter()
        .filter_map(|p| {
            let plugin = p.name.split('.').next()?;
            ["n1", "s", "n2"]
                .contains(&plugin)
                .then(|| plugin.to_owned())
        })
        .collect()
}

/// With `[n1 on a.n, s on b.s, n2 on a.n]`, the first listed instantiating
/// slowest, the plugins are still registered in `.hephconfig` order.
#[test]
fn registration_order_is_config_order() {
    let mut e = env();
    // The version says how long instantiating takes: n1 slowest.
    let slow = || -> Returns {
        Box::new(|s: &HostedSource| {
            let ms = match s.version.as_str() {
                "3.0.0" => 80,
                "2.0.0" => 40,
                _ => 0,
            };
            std::thread::sleep(Duration::from_millis(ms));
            Ok(parts(&[Providers], None))
        })
    };
    e.hosts("a", vec![("n", FakeHost::new("a.n", &[Providers], slow()))]);
    e.hosts("b", vec![("s", FakeHost::new("b.s", &[Providers], slow()))]);
    let dir = e.dir.path().join("plugins");
    write_files(&dir, &[("lib.txt", b"lib")]);
    let specs: Vec<_> = [
        ("n1", "a.n", "3.0.0"),
        ("s", "b.s", "2.0.0"),
        ("n2", "a.n", "1.0.0"),
    ]
    .into_iter()
    .map(|(name, h, version)| {
        let mut v = manifest(
            name,
            h,
            json!({"providers": "lib"}),
            json!({"lib": [{"local": "lib.txt"}]}),
        );
        v["version"] = json!(version);
        path_spec(&write_manifest(&dir, &v))
    })
    .collect();
    e.load(&specs).expect("loads");
    assert_eq!(provider_plugins(&e.engine), ["n1", "s", "n2"]);
}

/// A start-up asset is fetched at load, a lazy one is not; once fetched, an
/// entry that names no regular file is refused.
#[test]
fn startup_assets_fetched_at_load() {
    let mut e = env();
    let (a, _) = two_hosts(&mut e);
    let srv = serve(vec![
        ("/lib", vec![Resp::Body(b"lib".to_vec())]),
        ("/templates", vec![Resp::Body(b"templates".to_vec())]),
        ("/protoc", vec![Resp::Body(b"protoc".to_vec())]),
    ]);
    let dir = e.dir.path().join("p");
    let m = write_manifest(
        &dir,
        &manifest(
            "p",
            "a.f",
            json!({"functions": "lib"}),
            json!({
                "lib": url_asset(&srv.url("/lib"), b"lib"),
                "templates": url_asset(&srv.url("/templates"), b"templates"),
                "protoc": url_asset(&srv.url("/protoc"), b"protoc"),
            }),
        ),
    );
    e.load(&[path_spec(&m)]).expect("loads");
    assert_eq!(srv.hits("/lib"), 1);
    assert_eq!(srv.total(), 1, "lazy assets are not fetched at load");
    let calls = a.calls();
    assert_eq!(calls[0].tree.names().collect::<Vec<_>>(), ["lib"]);
    drop(calls);

    // A directory where the entry wants a file.
    let dir = e.dir.path().join("q");
    std::fs::create_dir_all(dir.join("tree").join("sub")).expect("mkdir");
    let m = write_manifest(
        &dir,
        &manifest(
            "q",
            "a.f",
            json!({"functions": "tree/sub"}),
            json!({"tree": [{"local": "tree"}]}),
        ),
    );
    let err = format!("{:#}", e.load(&[path_spec(&m)]).expect_err("not a file"));
    assert!(
        err.contains("entries.functions names tree/sub, which is not a regular file"),
        "{err}"
    );
    assert!(e.engine.plugin_tree("q").is_none());
}

/// A start-up asset with no variant for this platform is refused before any
/// request, whatever the platform; a platform-less asset beside it does not
/// hide it.
#[test]
fn startup_asset_missing_variant_at_load() {
    let platforms = [("linux", "amd64"), ("linux", "arm64"), ("darwin", "arm64")];
    for (os, arch) in platforms {
        let mut e = env_on(Platform::new(os, arch));
        two_hosts(&mut e);
        let srv = serve(vec![]);
        let others: Vec<_> = platforms
            .iter()
            .filter(|p| **p != (os, arch))
            .map(|(o, a)| {
                json!({"os": o, "arch": a, "url": srv.url("/lib"), "checksum": sum(b"lib")})
            })
            .collect();
        let dir = e.dir.path().join("go");
        let mut v = manifest(
            "go",
            "a.f",
            json!({"functions": "lib", "drivers": {"host": host("b.d"), "path": "docs"}}),
            json!({"lib": others, "docs": url_asset(&srv.url("/docs"), b"docs")}),
        );
        v["version"] = json!("0.42.0");
        let m = write_manifest(&dir, &v);
        let err = format!("{:#}", e.load(&[path_spec(&m)]).expect_err("no variant"));
        assert!(
            err.contains(&format!(
                "plugin \"go\" 0.42.0 (manifest {}) has no asset lib for {os}/{arch}",
                m.display()
            )),
            "{err}"
        );
        assert_eq!(srv.total(), 0, "{os}/{arch}: nothing fetched");
    }
}

/// The next run, with the host gone, loads from the store with no request.
#[test]
fn plugin_offline_second_run() {
    let mut e = env();
    two_hosts(&mut e);
    let v = manifest(
        "p",
        "a.f",
        json!({"functions": "lib"}),
        json!({"lib": url_asset("lib", b"lib")}),
    );
    let bytes = v.to_string().into_bytes();
    let srv = serve(vec![
        ("/p.json", vec![Resp::Body(bytes.clone())]),
        ("/lib", vec![Resp::Body(b"lib".to_vec())]),
    ]);
    let spec = url_spec(&srv.url("/p.json"), &sum(&bytes));
    e.load(std::slice::from_ref(&spec)).expect("loads");
    assert_eq!(srv.total(), 2);

    srv.go_down();
    e.next_run(2);
    two_hosts(&mut e);
    e.load(&[spec]).expect("loads offline");
    assert_eq!(srv.total(), 2, "no request on the second run");
}

/// One asset named by entries on two hosts: one fetch, one hold, the same
/// tree for both.
#[test]
fn shared_startup_asset_fetched_once() {
    let mut e = env();
    let (a, b) = two_hosts(&mut e);
    let srv = serve(vec![("/lib", vec![Resp::Body(b"lib".to_vec())])]);
    let m = write_manifest(
        &e.dir.path().join("p"),
        &manifest(
            "p",
            "a.f",
            json!({"functions": "lib", "drivers": {"host": host("b.d"), "path": "lib"}}),
            json!({"lib": url_asset(&srv.url("/lib"), b"lib")}),
        ),
    );
    e.load(&[path_spec(&m)]).expect("loads");
    assert_eq!(srv.hits("/lib"), 1);
    let (a, b) = (a.calls(), b.calls());
    assert!(Arc::ptr_eq(&a[0].tree, &b[0].tree));
    assert_eq!(a[0].tree.names().count(), 1);
}

/// Two hosts, two start-up assets and a lazy one: one `instantiate` per host,
/// one fetch per start-up asset; the next run fetches nothing.
#[test]
fn startup_counters_two_hosts() {
    let mut e = env();
    let (a, b) = two_hosts(&mut e);
    let srv = serve(vec![
        ("/lib", vec![Resp::Body(b"lib".to_vec())]),
        ("/lib2", vec![Resp::Body(b"lib2".to_vec())]),
        ("/extra", vec![Resp::Body(b"extra".to_vec())]),
    ]);
    let m = write_manifest(
        &e.dir.path().join("p"),
        &manifest(
            "p",
            "a.f",
            json!({"functions": "lib", "drivers": {"host": host("b.d"), "path": "lib2"}}),
            json!({
                "lib": url_asset(&srv.url("/lib"), b"lib"),
                "lib2": url_asset(&srv.url("/lib2"), b"lib2"),
                "extra": url_asset(&srv.url("/extra"), b"extra"),
            }),
        ),
    );
    e.load(&[path_spec(&m)]).expect("loads");
    assert_eq!((a.calls().len(), b.calls().len()), (1, 1));
    assert_eq!(
        (srv.hits("/lib"), srv.hits("/lib2"), srv.total()),
        (1, 1, 2)
    );
    assert_eq!(e.engine.plugin_tree("p").expect("tree").names().count(), 2);

    e.next_run(2);
    let (a2, b2) = two_hosts(&mut e);
    e.load(&[path_spec(&m)]).expect("loads warm");
    assert_eq!((a2.calls().len(), b2.calls().len()), (1, 1));
    assert_eq!(srv.total(), 2, "a warm store fetches nothing");
}

/// A `url:` manifest answered by a redirect: its relative asset resolves
/// against the url `.hephconfig` pins, never the redirect target.
#[test]
fn relative_url_base_is_pinned_url() {
    let mut e = env();
    two_hosts(&mut e);
    let v = manifest(
        "p",
        "a.f",
        json!({"functions": "lib"}),
        json!({"lib": url_asset("lib", b"lib")}),
    );
    let bytes = v.to_string().into_bytes();
    let srv = serve(vec![
        ("/rel/p.json", vec![Resp::Redirect("/other/p.json")]),
        ("/other/p.json", vec![Resp::Body(bytes.clone())]),
        ("/rel/lib", vec![Resp::Body(b"lib".to_vec())]),
        ("/other/lib", vec![Resp::Status("404 Not Found")]),
    ]);
    e.load(&[url_spec(&srv.url("/rel/p.json"), &sum(&bytes))])
        .expect("loads");
    assert_eq!(srv.hits("/other/p.json"), 1, "the redirect was followed");
    assert_eq!((srv.hits("/rel/lib"), srv.hits("/other/lib")), (1, 0));
}

/// A relative url in a `path:` manifest is read beside it, checksummed and
/// stored, never used in place; wrong bytes fail with the checksum error.
#[test]
fn relative_url_in_path_manifest() {
    let mut e = env();
    let (a, _) = two_hosts(&mut e);
    let dir = e.dir.path().join("p");
    write_files(&dir, &[("lib.bin", b"lib")]);
    let v = manifest(
        "p",
        "a.f",
        json!({"functions": "lib"}),
        json!({"lib": url_asset("lib.bin", b"lib")}),
    );
    e.load(&[path_spec(&write_manifest(&dir, &v))])
        .expect("loads");
    let calls = a.calls();
    let Some(TreeHold::Stored(held)) = calls[0].tree.get("lib") else {
        panic!("lib is stored, not used in place");
    };
    assert_eq!(held.key(), file_key(b"lib"));
    drop(calls);

    let mut e = env();
    two_hosts(&mut e);
    let dir = e.dir.path().join("p");
    write_files(&dir, &[("lib.bin", b"not the lib")]);
    let err = e
        .load(&[path_spec(&write_manifest(&dir, &v))])
        .expect_err("wrong bytes");
    assert!(
        downcast_chain_ref::<hplugin_store::ChecksumMismatch>(&err).is_some(),
        "{err:#}"
    );
    assert!(!e.load.store.entry_dir(&file_key(b"lib")).exists());
}

/// A relative `path:` resolves against the workspace root (the test's cwd is
/// elsewhere), and a symlinked manifest directory is kept as written.
#[test]
fn path_manifest_relative_base() {
    let mut e = env();
    two_hosts(&mut e);
    let real = e.ws().join("plugins").join("real");
    write_files(&real, &[("lib.bin", b"lib")]);
    write_manifest(
        &real,
        &manifest(
            "p",
            "a.f",
            json!({"functions": "lib"}),
            json!({"lib": url_asset("lib.bin", b"lib")}),
        ),
    );
    let link = e.ws().join("plugins").join("link");
    std::os::unix::fs::symlink(&real, &link).expect("symlink");
    assert!(!std::env::current_dir().expect("cwd").starts_with(e.ws()));

    e.load(&[path_spec(Path::new("plugins/link/p.json"))])
        .expect("loads");
    let source = &e.engine.plugins["p"].source;
    assert!(
        source.contains(&link.join("p.json").display().to_string()),
        "{source}"
    );
}

/// On a warm store the file beside a `path:` manifest is never read:
/// deleting it, or changing its bytes, changes nothing.
#[test]
fn relative_url_warm_no_read() {
    let mut e = env();
    two_hosts(&mut e);
    let dir = e.dir.path().join("p");
    write_files(&dir, &[("lib.bin", b"lib")]);
    let m = write_manifest(
        &dir,
        &manifest(
            "p",
            "a.f",
            json!({"functions": "lib"}),
            json!({"lib": url_asset("lib.bin", b"lib")}),
        ),
    );
    e.load(&[path_spec(&m)]).expect("loads");

    std::fs::remove_file(dir.join("lib.bin")).expect("rm");
    e.next_run(2);
    two_hosts(&mut e);
    e.load(&[path_spec(&m)]).expect("loads with the file gone");

    write_files(&dir, &[("lib.bin", b"changed")]);
    e.next_run(3);
    two_hosts(&mut e);
    e.load(&[path_spec(&m)])
        .expect("loads with the file changed");
}

/// The same manifest bytes under two bases: once the asset is gone from the
/// store, the second `url:` fetches it from its own base, although its
/// manifest comes from the store by checksum.
#[test]
fn resolved_urls_not_cached_by_checksum() {
    let mut e = env();
    two_hosts(&mut e);
    let v = manifest(
        "p",
        "a.f",
        json!({"functions": "lib"}),
        json!({"lib": url_asset("lib", b"lib")}),
    );
    let bytes = v.to_string().into_bytes();
    let srv = serve(vec![
        ("/a/p.json", vec![Resp::Body(bytes.clone())]),
        ("/b/p.json", vec![Resp::Body(bytes.clone())]),
        ("/a/lib", vec![Resp::Body(b"lib".to_vec())]),
        ("/b/lib", vec![Resp::Body(b"lib".to_vec())]),
    ]);
    e.load(&[url_spec(&srv.url("/a/p.json"), &sum(&bytes))])
        .expect("loads from a");
    e.next_run(2);
    two_hosts(&mut e);
    let removal = e.load.store.force([file_key(b"lib")]).expect("force");
    assert!(removal.skipped.is_empty(), "{:?}", removal.skipped);

    e.load(&[url_spec(&srv.url("/b/p.json"), &sum(&bytes))])
        .expect("loads from b");
    assert_eq!(
        srv.hits("/b/p.json"),
        0,
        "the manifest is stored by checksum"
    );
    assert_eq!((srv.hits("/a/lib"), srv.hits("/b/lib")), (1, 1));
}

/// A `url:` entry with no checksum is refused before any request.
#[test]
fn url_entry_without_checksum_refused() {
    let mut e = env();
    let srv = serve(vec![]);
    let mut spec = url_spec(&srv.url("/p.json"), "");
    spec.checksum = None;
    let err = format!("{:#}", e.load(&[spec]).expect_err("no checksum"));
    let url = srv.url("/p.json");
    assert_eq!(
        err,
        format!(
            "plugins entry {url} has no checksum; run heph tool plugin add {url}, or copy the \
             checksum from the release's .sha256 file, or remove the entry"
        )
    );
    assert_eq!(srv.total(), 0);
}

/// `list`'s engine keeps such an entry as one that failed, unread.
#[test]
fn url_entry_without_checksum_is_listed_as_failed() {
    let srv = serve(vec![]);
    let mut bare = url_spec(&srv.url("/p.json"), "");
    bare.checksum = None;
    let mut e = env();
    e.engine.leave_out_failed_plugins();
    e.load(&[bare]).expect("left out");
    let [failed] = e.engine.failed_plugins() else {
        panic!("{:?}", e.engine.failed_plugins());
    };
    assert!(failed.error().contains("has no checksum"), "{failed:?}");
    assert_eq!(srv.total(), 0);
}

/// Many plugins' start-up assets at once: the server never sees more than
/// the store's 8 downloads at a time.
#[test]
fn asset_count_and_concurrency() {
    let mut e = env();
    two_hosts(&mut e);
    let names: Vec<String> = (0..12).map(|i| format!("p{i}")).collect();
    let routes: Vec<(String, Vec<Resp>)> = names
        .iter()
        .map(|n| (format!("/{n}"), vec![Resp::Body(n.as_bytes().to_vec())]))
        .collect();
    let srv = serve_slow(
        routes
            .iter()
            .map(|(p, r)| (p.as_str(), r.clone()))
            .collect(),
        Duration::from_millis(50),
    );
    let dir = e.dir.path().join("plugins");
    let specs: Vec<_> = names
        .iter()
        .map(|n| {
            path_spec(&write_manifest(
                &dir,
                &manifest(
                    n,
                    "a.f",
                    json!({"functions": "lib"}),
                    json!({"lib": url_asset(&srv.url(&format!("/{n}")), n.as_bytes())}),
                ),
            ))
        })
        .collect();
    e.load(&specs).expect("loads");
    assert_eq!(srv.total(), 12);
    assert!(srv.peak() <= 8, "peak {}", srv.peak());
}

/// The download path a stored asset takes (`assets::ProgressSource` into the
/// store), on a local server: progress, retries and failures.
mod downloads {
    use std::io::Write;
    use std::sync::{Arc, Mutex, PoisonError};
    use std::time::Duration;

    use hfetch::progress::DownloadUi;
    use hplugin_store::{Checksum, Encoding, HeldAsset, Store, Variant};

    use super::super::assets::{ProgressSource, read_url_manifest};
    use super::server::{Resp, Server, serve};
    use super::sum;

    const LIB: &[u8] = b"library bytes";

    /// No waits between retries: three retries, four attempts.
    const NO_WAIT: &[Duration] = &[Duration::ZERO; 3];

    fn variant() -> Variant {
        Variant {
            encoding: Encoding::Identity,
            executable: false,
            checksum: Checksum::parse(&sum(LIB)).expect("checksum"),
        }
    }

    fn fetch(store: &Store, srv: &Server, ui: &DownloadUi) -> anyhow::Result<HeldAsset> {
        let url = srv.url("/lib");
        let source = ProgressSource {
            url: &url,
            label: "plugin demo lib".to_owned(),
            downloads: ui,
            backoff: NO_WAIT,
        };
        store.ensure(&variant(), &source, &|| false)
    }

    fn quiet(store: &Store, srv: &Server) -> anyhow::Result<HeldAsset> {
        fetch(store, srv, &DownloadUi::new(None))
    }

    /// Whether the store holds the asset: `force` removes only what exists.
    fn stored(store: &Store) -> bool {
        !store
            .force([variant().key()])
            .expect("force")
            .removed
            .is_empty()
    }

    fn busy() -> Resp {
        Resp::Status("503 Service Unavailable")
    }

    /// A terminal stand-in: everything drawn, readable afterwards.
    #[derive(Clone, Default)]
    struct Screen(Arc<Mutex<Vec<u8>>>);

    impl Write for Screen {
        fn write(&mut self, data: &[u8]) -> std::io::Result<usize> {
            self.0
                .lock()
                .unwrap_or_else(PoisonError::into_inner)
                .extend_from_slice(data);
            Ok(data.len())
        }
        fn flush(&mut self) -> std::io::Result<()> {
            Ok(())
        }
    }

    impl Screen {
        fn text(&self) -> String {
            String::from_utf8_lossy(&self.0.lock().unwrap_or_else(PoisonError::into_inner))
                .into_owned()
        }
    }

    /// A download is on the line while it runs, a retry says why and when,
    /// and the line is gone once loading ends.
    #[test]
    fn a_download_shows_on_the_line_and_is_wiped() {
        let dir = tempfile::tempdir().expect("tempdir");
        let store = Store::new(dir.path());
        let srv = serve(vec![("/lib", vec![busy(), Resp::Body(LIB.to_vec())])]);
        let screen = Screen::default();
        let ui = DownloadUi::new(Some(Box::new(screen.clone())));
        drop(fetch(&store, &srv, &ui).expect("loads after retrying"));
        drop(ui);

        let text = screen.text();
        assert!(text.contains("downloading plugin demo"), "{text:?}");
        assert!(text.contains("HTTP 503, retrying in 0s"), "{text:?}");
        assert!(
            text.ends_with("\r\x1b[K"),
            "the line must be wiped: {text:?}"
        );
    }

    /// The line names a `url:` manifest's file, and not the url's query, which
    /// may hold a token.
    #[test]
    fn a_manifests_line_shows_no_query() {
        let dir = tempfile::tempdir().expect("tempdir");
        let store = Store::new(dir.path());
        let path = "/demo.json?token=s3cret";
        let srv = serve(vec![(path, vec![Resp::Body(LIB.to_vec())])]);
        let screen = Screen::default();
        let ui = DownloadUi::new(Some(Box::new(screen.clone())));
        read_url_manifest(&store, &ui, &srv.url(path), &sum(LIB)).expect("loads");
        drop(ui);

        let text = screen.text();
        assert!(
            text.contains("downloading plugin manifest demo.json"),
            "{text:?}"
        );
        assert!(
            !text.contains("token") && !text.contains("s3cret"),
            "{text:?}"
        );
    }

    /// A 404 is the server's answer: no retry, and the error names the url
    /// and the status.
    #[test]
    fn a_404_fails_at_once_naming_url_and_status() {
        let dir = tempfile::tempdir().expect("tempdir");
        let store = Store::new(dir.path());
        let srv = serve(vec![(
            "/lib",
            vec![Resp::Status("404 Not Found"), Resp::Body(LIB.to_vec())],
        )]);
        let err = quiet(&store, &srv).expect_err("404 fails");
        let msg = format!("{err:#}");
        assert!(msg.contains(&srv.url("/lib")), "{msg}");
        assert!(msg.contains("404"), "{msg}");
        assert_eq!(srv.hits("/lib"), 1, "a 404 is not retried");
        assert!(!stored(&store), "nothing is stored");
    }

    #[test]
    fn two_503s_then_a_200_loads_after_retrying() {
        let dir = tempfile::tempdir().expect("tempdir");
        let store = Store::new(dir.path());
        let srv = serve(vec![(
            "/lib",
            vec![busy(), busy(), Resp::Body(LIB.to_vec())],
        )]);
        let held = quiet(&store, &srv).expect("loads after retrying");
        let file = held.file(hplugin_store::FILE_TOKEN).expect("one file");
        assert_eq!(std::fs::read(held.path_of(file)).expect("read"), LIB);
        assert_eq!(srv.hits("/lib"), 3);
    }

    /// Retries are bounded: a host that keeps answering 503 fails after the
    /// last one, with the status and the attempt count.
    #[test]
    fn a_persistent_503_gives_up() {
        let dir = tempfile::tempdir().expect("tempdir");
        let store = Store::new(dir.path());
        let srv = serve(vec![("/lib", vec![busy(), busy(), busy(), busy(), busy()])]);
        let err = quiet(&store, &srv).expect_err("gives up");
        let msg = format!("{err:#}");
        assert!(msg.contains("503"), "{msg}");
        assert!(msg.contains("gave up after 4 attempts"), "{msg}");
        assert_eq!(srv.hits("/lib"), 4);
    }

    /// An asset already in the store is not downloaded, and nothing is drawn.
    #[test]
    fn a_stored_asset_draws_nothing() {
        let dir = tempfile::tempdir().expect("tempdir");
        let store = Store::new(dir.path());
        let srv = serve(vec![("/lib", vec![Resp::Body(LIB.to_vec())])]);
        drop(quiet(&store, &srv).expect("loads"));

        let screen = Screen::default();
        let ui = DownloadUi::new(Some(Box::new(screen.clone())));
        drop(fetch(&store, &srv, &ui).expect("stored"));
        drop(ui);
        assert_eq!(srv.hits("/lib"), 1);
        assert_eq!(screen.text(), "");
    }
}
