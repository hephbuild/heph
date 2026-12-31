//! Starlark plugins (`buildfile.starlark`) loaded from a `.hephconfig`
//! `plugins:` manifest through the real loader, over the engine `heph`
//! builds (`commands::bootstrap`): a public def is `heph.<plugin>.<fn>` in
//! every BUILD file and declares into its caller's package.
//!
//! The fixture is plugin `node`: asset `src` (the `functions` entry
//! `src/functions.star`, plus `src/scripts/build.sh` and an unreferenced
//! `src/README.md`), `local` unless a test installs it from a `url`.

use std::path::{Path, PathBuf};
use std::sync::Arc;

use hcore::events::CacheOutcomeKind;
use heph::commands::bootstrap;
use heph::engine::config_yaml;
use heph::engine::event::BuildEventKind;
use heph::engine::plugin_host::{ComponentKind, HostDef, HostedSource, PluginHost};
use heph::engine::plugin_manifest::Platform;
use heph::engine::{
    ConfigYamlExt as _, Engine, HomeDir, OutputMatcher, PluginDriver, PluginInit, PluginLoad,
    PluginParts, ResultOptions,
};
use heph::htaddr::parse_addr;
use heph::htmatcher::Matcher;
use heph::pluginexec;
use hplugin::load_error::{PluginFileError, PluginsNotLoaded};
use serde_json::{Value, json};

use crate::common::{artifact_string, drain, run_drain_events};
use crate::plugin_files::server::{self, Resp};

/// The entry: `app` declares a textfile target saying where it was
/// declared, and returns its relative address.
const FUNCTIONS: &str = r#"def app(name, extra = ""):
    target(name = name, driver = "textfile", text = heph.core.pkg() + ":" + name + extra)
    return ":" + name
"#;

const CONFIG: &str = "plugins:\n  - builtin: buildfile\n  - builtin: bash\n  \
                      - path: node/plugin.json\ntelemetry:\n  enabled: false\n";

/// Plugin `node`'s manifest, its `src` asset `src`.
fn manifest(version: &str, src: Value) -> Value {
    json!({
        "manifest": 1, "name": "node", "version": version,
        "host": {"name": "buildfile.starlark", "requires": 1},
        "entries": {"functions": "src/functions.star"},
        "assets": {"src": [src]},
    })
}

struct Ws {
    dir: hcore::fsutil::TempDir,
    root: PathBuf,
}

impl Ws {
    /// A workspace whose `.hephconfig` loads `node` from `node/plugin.json`,
    /// a `local` plugin over `node/src/` holding `functions`; plus `files`.
    fn new(functions: &str, files: &[(&str, &str)]) -> Self {
        let dir = hcore::fsutil::tempdir().expect("tempdir");
        let root = dir.path().join("ws");
        let ws = Self { dir, root };
        ws.write(".hephconfig", CONFIG);
        ws.write("node/src/functions.star", functions);
        ws.write("node/src/README.md", "readme\n");
        ws.write("node/src/scripts/build.sh", "#!/bin/sh\necho built\n");
        ws.chmod_x("node/src/scripts/build.sh");
        ws.write_manifest(&manifest("1.0.0", json!({"local": "src"})));
        for (path, text) in files {
            ws.write(path, text);
        }
        ws
    }

    fn write(&self, path: &str, text: &str) {
        let abs = self.root.join(path);
        std::fs::create_dir_all(abs.parent().expect("parent")).expect("mkdir");
        std::fs::write(&abs, text).expect("write");
    }

    fn chmod_x(&self, path: &str) {
        use std::os::unix::fs::PermissionsExt as _;
        std::fs::set_permissions(self.root.join(path), std::fs::Permissions::from_mode(0o755))
            .expect("chmod");
    }

    fn write_manifest(&self, m: &Value) {
        self.write("node/plugin.json", &m.to_string());
    }

    fn store(&self) -> PathBuf {
        self.dir.path().join("store")
    }

    /// The engine `heph` builds over the workspace, its home under `home`
    /// (the workspace's own by default) and the plugin store at `store`.
    fn engine_at(
        &self,
        home: Option<&Path>,
        store: &Path,
        extra: impl FnOnce(&mut Engine),
    ) -> anyhow::Result<Arc<Engine>> {
        let file = config_yaml::load_from_root(&self.root)?;
        let mut config = file.resolve(&self.root)?;
        if home.is_some() {
            config.home_dir = HomeDir::resolve(&self.root, home)?;
        }
        let home = config.home_dir.to_path_buf();
        let mut e = Engine::new(config)?;
        bootstrap::register_builtin_plugins(&mut e, &home)?;
        bootstrap::register_builtin_factories(&mut e, &home)?;
        extra(&mut e);
        e.register_plugins_with(&file.plugins, &PluginLoad::new(store, Platform::host()))?;
        Ok(Arc::new(e))
    }

    fn engine(&self) -> Arc<Engine> {
        self.engine_at(None, &self.store(), |_| {}).expect("engine")
    }

    /// Why building the engine fails, `{:#}`.
    fn load_error(&self) -> String {
        let err = self
            .engine_at(None, &self.store(), |_| {})
            .err()
            .expect("the plugin is refused");
        format!("{err:#}")
    }
}

/// Runs `addr` on its own request: its output, or the failure.
async fn run(e: &Arc<Engine>, addr: &str) -> anyhow::Result<String> {
    let addr = parse_addr(addr).expect("parse addr");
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

/// `addr`'s def hash.
async fn def_hash(e: &Arc<Engine>, addr: &str) -> Vec<u8> {
    let addr = parse_addr(addr).expect("parse addr");
    Arc::clone(e)
        .get_def(e.new_state(), &addr)
        .await
        .expect("def")
        .target_def
        .hash
        .clone()
}

/// One def called from two packages declares into each, as the package's
/// own `target()` would; and as a `heph.core.matrix` cell, each cell's
/// target in the calling package.
#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn hosted_function_declares_into_caller() {
    let ws = Ws::new(
        FUNCTIONS,
        &[
            ("a/BUILD", "heph.node.app(name = \"web\")\n"),
            (
                "b/BUILD",
                "X = heph.node.app(name = \"web\")\nheph.node.app(name = \"ret\", extra = X)\n",
            ),
            (
                "m/BUILD",
                "heph.core.matrix(axes = {\"v\": [\"1\", \"2\"]}, \
                 cell = lambda v: heph.node.app(name = \"c_\" + v))\n",
            ),
        ],
    );
    let e = ws.engine();
    assert_eq!(run(&e, "//a:web").await.expect("a"), "a:web");
    assert_eq!(run(&e, "//b:web").await.expect("b"), "b:web");
    assert_eq!(
        run(&e, "//b:ret").await.expect("ret"),
        "b:ret:web",
        "the def's return value reaches the caller"
    );
    assert_eq!(run(&e, "//m:c_1").await.expect("c_1"), "m:c_1");
    assert_eq!(run(&e, "//m:c_2").await.expect("c_2"), "m:c_2");
}

/// The tar of `src` as a `url` install serves it: the files of
/// `node/src/` (`functions.star`, `README.md`, `scripts/build.sh`).
fn src_tar(ws: &Ws) -> Vec<u8> {
    let mut b = tar::Builder::new(Vec::new());
    for (path, mode) in [
        ("functions.star", 0o644),
        ("README.md", 0o644),
        ("scripts/build.sh", 0o755),
    ] {
        let data = std::fs::read(ws.root.join("node/src").join(path)).expect("read");
        let mut h = tar::Header::new_gnu();
        h.set_size(data.len() as u64);
        h.set_mode(mode);
        h.set_entry_type(tar::EntryType::Regular);
        b.append_data(&mut h, path, data.as_slice())
            .expect("tar file");
    }
    b.into_inner().expect("tar")
}

fn sum(bytes: &[u8]) -> String {
    use sha2::Digest as _;
    format!("sha256:{}", hex::encode(sha2::Sha256::digest(bytes)))
}

/// Nothing about where or how a plugin is installed reaches a hash. The def
/// hash of a target that a plugin declares is the same under two homes and
/// stores, for a `local` and a `url` install, and across a version bump with an
/// edit to a file that nothing references. No config holds a store path or a
/// plugin path.
#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn hosted_plugin_def_hash_stable() {
    let tool = r#"def app(name):
    target(name = name, driver = "bash", run = "build.sh > $OUT", out = "o.txt",
           tools = [heph.plugin.file("src/scripts/build.sh")])
"#;
    let ws = Ws::new(tool, &[("a/BUILD", "heph.node.app(name = \"t\")\n")]);
    let mut hashes = Vec::new();

    // `local`, two homes and two stores.
    for n in ["1", "2"] {
        let home = ws.dir.path().join(format!("home{n}"));
        let store = ws.dir.path().join(format!("store{n}"));
        let e = ws.engine_at(Some(&home), &store, |_| {}).expect("engine");
        hashes.push(("local", def_hash(&e, "//a:t").await));
        let spec = Arc::clone(&e)
            .get_spec(e.new_state(), &parse_addr("//a:t").expect("addr"))
            .await
            .expect("spec");
        for (key, value) in &spec.config {
            let text = value.render();
            for path in [&home, &store, &ws.root.join("node")] {
                let path = path.display().to_string();
                assert!(!text.contains(&path), "config {key} holds {path}: {text}");
            }
        }
    }

    // A version bump, and an edit to a file nothing references.
    ws.write_manifest(&manifest("1.0.1", json!({"local": "src"})));
    ws.write("node/src/README.md", "readme, edited\n");
    hashes.push(("bumped", def_hash(&ws.engine(), "//a:t").await));

    // `url`: the same tree as a tar.
    let tar = src_tar(&ws);
    let srv = server::serve(vec![("/src.tar", vec![Resp::Body(tar.clone())])]);
    ws.write_manifest(&manifest(
        "1.0.1",
        json!({"url": srv.url("/src.tar"), "encoding": "tar", "checksum": sum(&tar)}),
    ));
    let store = ws.dir.path().join("store_url");
    let e = ws.engine_at(None, &store, |_| {}).expect("url engine");
    hashes.push(("url", def_hash(&e, "//a:t").await));
    assert_eq!(run(&e, "//a:t").await.expect("runs"), "built\n");

    let first = hashes[0].1.clone();
    for (what, h) in &hashes {
        assert_eq!(h, &first, "{what}: {hashes:?}");
    }
}

/// An edit under a `local` directory shows on the next engine, and so does a
/// rename: the entry moved to a new name loads from there, and the old name
/// is refused.
#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn local_directory_is_live() {
    let ws = Ws::new(FUNCTIONS, &[("a/BUILD", "heph.node.app(name = \"web\")\n")]);
    assert_eq!(run(&ws.engine(), "//a:web").await.expect("a"), "a:web");
    ws.write(
        "node/src/functions.star",
        &FUNCTIONS.replace("\":\" + name", "\"/\" + name"),
    );
    assert_eq!(run(&ws.engine(), "//a:web").await.expect("edited"), "a/web");

    std::fs::rename(
        ws.root.join("node/src/functions.star"),
        ws.root.join("node/src/main.star"),
    )
    .expect("rename");
    let mut m = manifest("1.0.0", json!({"local": "src"}));
    m["entries"]["functions"] = json!("src/main.star");
    ws.write_manifest(&m);
    assert_eq!(
        run(&ws.engine(), "//a:web").await.expect("renamed"),
        "a/web"
    );

    ws.write_manifest(&manifest("1.0.0", json!({"local": "src"})));
    let text = ws.load_error();
    assert!(
        text.contains("entries.functions names src/functions.star, which is not a regular file"),
        "{text}"
    );
}

/// An entry spelled `src/Functions.star` for `functions.star` on disk is
/// refused on every filesystem. On a case-sensitive one the loader finds no
/// such file; on one that folds case (APFS) the file opens, and the plugin's
/// byte-for-byte read refuses it, naming the manifest and not the asset's
/// directory.
#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn local_entry_case_variant_refused() {
    let ws = Ws::new(FUNCTIONS, &[("a/BUILD", "heph.node.app(name = \"web\")\n")]);
    let mut m = manifest("1.0.0", json!({"local": "src"}));
    m["entries"]["functions"] = json!("src/Functions.star");
    ws.write_manifest(&m);
    let text = ws.load_error();
    assert!(text.contains("plugin \"node\""), "{text}");
    if ws.root.join("node/src/Functions.star").exists() {
        assert!(
            text.contains("plugin \"node\" has no file src/Functions.star"),
            "{text}"
        );
        let src = ws.root.join("node/src").display().to_string();
        assert!(!text.contains(&src), "{text}");
    } else {
        assert!(
            text.contains(
                "entries.functions names src/Functions.star, which is not a regular file"
            ),
            "{text}"
        );
    }
}

/// A `load()` into an asset outside the start-up tree (a lazy asset the
/// manifest declares) is refused when the plugin is loaded, naming the
/// asset.
#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn load_into_lazy_asset_refused() {
    let ws = Ws::new(
        "load(\"//docs/x.star\", _x = \"x\")\ndef app():\n    pass\n",
        &[("node/docs/x.star", "def x():\n    pass\n")],
    );
    let mut m = manifest("1.0.0", json!({"local": "src"}));
    m["assets"]["docs"] = json!([{"local": "docs"}]);
    ws.write_manifest(&m);
    let text = ws.load_error();
    assert!(text.contains("reaches asset \"docs\""), "{text}");
}

/// An editor marks these places when plugins do not load. Beside its text, the
/// engine's error carries each error's place in a plugin's file. For an error
/// without such a place, it carries the plugin's entry in the config file.
#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn a_load_error_carries_its_places() {
    let ws = Ws::new(FUNCTIONS, &[]);
    let failed = || {
        let built = ws.engine_at(None, &ws.store(), |_| {});
        built.err().expect("the plugin is refused")
    };
    let entry = config_yaml::PluginIdentifier::Path("node/plugin.json".to_owned());

    ws.write(
        "node/src/functions.star",
        "\nload(\"./no.star\", _x = \"x\")\n",
    );
    let e = failed();
    let places = PluginFileError::all(&e);
    let [place] = places.as_slice() else {
        panic!("one place, not {places:?}");
    };
    assert_eq!(place.plugin, "node");
    let file = ws.root.join("node/src/functions.star");
    let same = |a: &Path, b: &Path| a.canonicalize().ok() == b.canonicalize().ok();
    assert!(same(&place.file, &file), "{place:?}");
    assert_eq!(place.begin, (1, 5), "{place:?}");
    let not_loaded = PluginsNotLoaded::of(&e).expect("the entries");
    let [of_node] = not_loaded.entries.as_slice() else {
        panic!("one entry, not {not_loaded:?}");
    };
    assert!(of_node.in_a_file, "{not_loaded:?}");
    let watched = |f: &Path| not_loaded.local_paths.iter().any(|p| f.starts_with(p));
    assert!(watched(&file), "{not_loaded:?}");

    // A manifest that does not parse, then one whose asset is missing.
    for (manifest, names) in [
        ("{".to_owned(), "node/plugin.json"),
        (
            manifest("1.0.0", json!({"local": "gone"})).to_string(),
            "plugin \"node\"",
        ),
    ] {
        ws.write("node/plugin.json", &manifest);
        let e = failed();
        assert!(PluginFileError::all(&e).is_empty(), "{e:#}");
        let not_loaded = PluginsNotLoaded::of(&e).expect("the entries");
        let [of_node] = not_loaded.entries.as_slice() else {
            panic!("one entry, not {not_loaded:?}");
        };
        assert!(!of_node.in_a_file);
        assert_eq!(of_node.entry, entry);
        assert!(of_node.message.contains(names), "{not_loaded:?}");
        let manifest = ws.root.join("node/plugin.json");
        assert!(
            not_loaded
                .local_paths
                .iter()
                .any(|p| manifest.starts_with(p)),
            "{not_loaded:?}"
        );
    }
}

/// `heph validate` evaluates every plugin, so it reports a plugin whose top
/// level fails even when no BUILD file calls it. A plugin that a BUILD file
/// calls is reported once, not by both the link walk and the plugin check.
#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn validate_evaluates_plugins() {
    let broken = "def app(name):\n    pass\nX = 1 // 0\n";
    let ws = Ws::new(broken, &[("a/BUILD", "heph.web.app(name = \"t\")\n")]);
    ws.write(
        ".hephconfig",
        &CONFIG.replace(
            "  - path: node/plugin.json\n",
            "  - path: node/plugin.json\n  - path: web/plugin.json\n",
        ),
    );
    ws.write("web/src/functions.star", broken);
    let mut m = manifest("1.0.0", json!({"local": "src"}));
    m["name"] = json!("web");
    ws.write("web/plugin.json", &m.to_string());

    let validated = heph::commands::validate::validate_workspace_at(&ws.root)
        .await
        .expect("validate");
    let problems = &validated.view.problems;
    let about = |plugin: &str| {
        problems
            .iter()
            .filter(|p| {
                p.error
                    .contains(&format!("plugin \"{plugin}\" 1.0.0 failed to evaluate"))
            })
            .collect::<Vec<_>>()
    };
    let node = about("node");
    let [node] = node.as_slice() else {
        panic!("node, which no BUILD file calls, once: {problems:#?}");
    };
    assert_eq!(node.check, heph::commands::validate::Check::Plugin);
    let web = about("web");
    let [web] = web.as_slice() else {
        panic!("web, which a BUILD file calls, once: {problems:#?}");
    };
    // Another check's walk through `a/BUILD` meets it first, but it is still
    // the plugin check's problem.
    assert_eq!(web.check, heph::commands::validate::Check::Plugin);
}

/// A host running `drivers` entries: a bash driver, whatever its asset
/// holds.
struct BashHost;

impl PluginHost for BashHost {
    fn check_requires(&self, _: &str, _: &Value) -> anyhow::Result<()> {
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
                pluginexec::Driver::new_bash().with_host_path(),
            ))],
            ..Default::default()
        })
    }
}

/// One manifest has `drivers` on an in-process test host and `functions` on
/// `buildfile.starlark`. A BUILD call declares a target on the plugin's own
/// driver, with a `heph.plugin.file(...)` tool. That is the address the SDK's
/// `plugin_file` gives. The target builds, and the second run is a cache hit.
#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn mixed_plugin_paved_road() {
    let functions = r#"TOOL = heph.plugin.file("src/scripts/build.sh")

def app(name):
    target(name = name, driver = "node.bash", run = "build.sh > $OUT", out = "o.txt", tools = [TOOL])

def tool():
    return TOOL
"#;
    let ws = Ws::new(
        functions,
        &[
            ("a/BUILD", "heph.node.app(name = \"t\")\n"),
            (
                "b/BUILD",
                "target(name = \"addr\", driver = \"textfile\", text = heph.node.tool())\n",
            ),
            ("node/lib.txt", "lib"),
        ],
    );
    let mut m = manifest("1.0.0", json!({"local": "src"}));
    m["host"] = json!({"name": "dev.d", "requires": 1});
    m["entries"] = json!({
        "drivers": "lib",
        "functions": {"host": {"name": "buildfile.starlark", "requires": 1},
                      "path": "src/functions.star"},
    });
    m["assets"]["lib"] = json!([{"local": "lib.txt"}]);
    ws.write_manifest(&m);
    let engine = || {
        ws.engine_at(None, &ws.store(), |e| {
            e.register_plugin("dev", |_| {
                Ok(PluginParts {
                    hosts: vec![HostDef {
                        local: "d".to_owned(),
                        host: Arc::new(BashHost),
                    }],
                    ..Default::default()
                })
            })
            .expect("dev host");
        })
        .expect("engine")
    };

    let e = engine();
    assert_eq!(
        run(&e, "//b:addr").await.expect("addr"),
        hplugin_sdk::plugin_file_in("node", "src/scripts/build.sh")
            .expect("plugin_file")
            .to_string(),
        "heph.plugin.file and the SDK's plugin_file give one address"
    );
    let t = Matcher::Addr(parse_addr("//a:t").expect("addr"));
    let outcome = |events: &[heph::engine::event::BuildEvent]| {
        events
            .iter()
            .filter_map(|ev| match &ev.kind {
                BuildEventKind::CacheOutcome { addr, outcome, .. } if addr == "//a:t" => {
                    Some(*outcome)
                }
                _ => None,
            })
            .collect::<Vec<_>>()
    };
    let (res, events) = run_drain_events(&e, &t).await;
    let res = res.expect("runs");
    assert!(res.errors.is_empty(), "{:?}", res.errors);
    assert_eq!(outcome(&events), [CacheOutcomeKind::Miss]);
    drop(e);

    let e = engine();
    let (res, events) = run_drain_events(&e, &t).await;
    assert!(res.expect("runs").errors.is_empty());
    assert_eq!(outcome(&events), [CacheOutcomeKind::LocalHit]);
    assert_eq!(run(&e, "//a:t").await.expect("output"), "built\n");
}
