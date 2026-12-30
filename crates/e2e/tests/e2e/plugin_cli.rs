//! `heph tool plugin list|pack|add|check` over real workspaces: the listing
//! of a loaded engine, and the publishing commands' files read back through
//! the real loader.

use std::path::{Path, PathBuf};
use std::sync::Arc;

use heph::commands::bootstrap;
use heph::commands::inspect::functions as inspect_functions;
use heph::commands::tool::plugin::{add, check, list, pack};
use heph::engine::config_yaml;
use heph::engine::plugin_host::{ComponentKind, HostDef, HostedSource, PluginHost};
use heph::engine::plugin_manifest::{Encoding, Platform};
use heph::engine::plugin_pack::{self, DirEncoding, PackOptions};
use heph::engine::{
    ConfigYamlExt as _, Engine, OutputMatcher, PluginDriver, PluginInit, PluginLoad, PluginParts,
    ResultOptions,
};
use heph::htaddr::parse_addr;
use heph::pluginexec;
use serde_json::{Value, json};

use crate::common::{artifact_string, drain};
use crate::plugin_files::server::{self, Resp};

const CONFIG: &str = "plugins:\n  - builtin: buildfile\n  - path: node/plugin.json\n\
                      telemetry:\n  enabled: false\n";

/// `app` declares a textfile target; `use` a bash target reading the lazy
/// asset `data`.
const FUNCTIONS: &str = r#"def app(name):
    target(name = name, driver = "textfile", text = heph.core.pkg() + ":" + name)

def use(name):
    target(name = name, driver = "bash", run = "cat $SRC > $OUT", out = name + ".txt",
           deps = [heph.plugin.file("data")])
"#;

pub(crate) struct Ws {
    pub(crate) dir: hcore::fsutil::TempDir,
    pub(crate) root: PathBuf,
}

impl Ws {
    /// A workspace whose `.hephconfig` loads `node` from `node/plugin.json`;
    /// `node/src/functions.star` holds [`FUNCTIONS`], plus `files`.
    pub(crate) fn new(files: &[(&str, &str)]) -> Self {
        let dir = hcore::fsutil::tempdir().expect("tempdir");
        let root = dir.path().join("ws");
        let ws = Self { dir, root };
        ws.write(".hephconfig", CONFIG);
        ws.write("node/src/functions.star", FUNCTIONS);
        for (path, text) in files {
            ws.write(path, text);
        }
        ws
    }

    pub(crate) fn write(&self, path: &str, text: &str) {
        let abs = self.root.join(path);
        std::fs::create_dir_all(abs.parent().expect("parent")).expect("mkdir");
        std::fs::write(&abs, text).expect("write");
    }

    pub(crate) fn write_manifest(&self, m: &Value) {
        self.write("node/plugin.json", &m.to_string());
    }

    pub(crate) fn store(&self) -> PathBuf {
        self.dir.path().join("store")
    }

    /// The engine `heph` builds over the workspace, `extra` registering
    /// test plugins first.
    pub(crate) fn engine_with(
        &self,
        extra: impl FnOnce(&mut Engine),
    ) -> anyhow::Result<Arc<Engine>> {
        let file = config_yaml::load_from_root(&self.root)?;
        let config = file.resolve(&self.root)?;
        let home = config.home_dir.to_path_buf();
        let mut e = Engine::new(config)?;
        bootstrap::register_builtin_plugins(&mut e, &home)?;
        bootstrap::register_builtin_factories(&mut e, &home)?;
        extra(&mut e);
        e.register_plugins_with(
            &file.plugins,
            &PluginLoad::new(&self.store(), Platform::host()),
        )?;
        Ok(Arc::new(e))
    }

    pub(crate) fn engine(&self) -> Arc<Engine> {
        self.engine_with(|_| {}).expect("engine")
    }
}

/// Runs `addr` on its own request: its output, or the failure.
pub(crate) async fn run(e: &Arc<Engine>, addr: &str) -> anyhow::Result<String> {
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

pub(crate) fn sum(bytes: &[u8]) -> String {
    use sha2::Digest as _;
    format!("sha256:{}", hex::encode(sha2::Sha256::digest(bytes)))
}

/// A tar of `files` (`(path, mode, bytes)`).
pub(crate) fn tar_of(files: &[(&str, u32, &[u8])]) -> Vec<u8> {
    let mut b = tar::Builder::new(Vec::new());
    for (path, mode, data) in files {
        let mut h = tar::Header::new_gnu();
        h.set_size(data.len() as u64);
        h.set_mode(*mode);
        h.set_entry_type(tar::EntryType::Regular);
        b.append_data(&mut h, path, *data).expect("tar file");
    }
    b.into_inner().expect("tar")
}

/// The listing as `--json` prints it, and as text.
fn listing(e: &Engine) -> (Value, Vec<String>) {
    let rows = list::rows(e);
    let json = serde_json::to_value(&rows).expect("rows serialize");
    (json, list::render_text(&rows))
}

fn row<'a>(doc: &'a Value, name: &str) -> &'a Value {
    doc.as_array()
        .expect("rows")
        .iter()
        .find(|r| r["name"] == name)
        .expect("a row of that name")
}

/// A host serving `drivers` with the bash driver.
struct DriverHost;

impl PluginHost for DriverHost {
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

fn register_dev_host(e: &mut Engine) {
    e.register_plugin("dev", |_| {
        Ok(PluginParts {
            hosts: vec![HostDef {
                local: "d".to_owned(),
                host: Arc::new(DriverHost),
            }],
            ..Default::default()
        })
    })
    .expect("dev host");
}

/// A plugin on two hosts lists one row per host, sorted by name, each with
/// the kinds it runs; a builtin runs on none, and lists the host it provides;
/// every asset row has `url` and `platform`; nothing is at top level but today's keys and the new ones.
#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn plugin_list_json_hosts() {
    let ws = Ws::new(&[("node/lib.txt", "lib")]);
    ws.write_manifest(&json!({
        "manifest": 1, "name": "node", "version": "1.0.0",
        "host": {"name": "dev.d", "requires": {"level": 1}},
        "entries": {
            "drivers": "lib",
            "functions": {"host": {"name": "buildfile.starlark", "requires": 1},
                          "path": "src/functions.star"},
        },
        "assets": {"lib": [{"local": "lib.txt"}], "src": [{"local": "src"}]},
    }));
    let e = ws.engine_with(register_dev_host).expect("engine");
    let (doc, text) = listing(&e);
    let node = row(&doc, "node");
    assert_eq!(
        node["runs_on"],
        json!([
            {"name": "buildfile.starlark", "plugin": "buildfile", "version": null, "requires": 1,
             "kinds": ["functions"], "protocol": null, "features": null},
            {"name": "dev.d", "plugin": "dev", "version": null, "requires": {"level": 1},
             "kinds": ["drivers"], "protocol": null, "features": null},
        ])
    );
    assert_eq!(node["hosts"], json!([]));
    let buildfile = row(&doc, "buildfile");
    assert_eq!(buildfile["runs_on"], json!([]));
    assert_eq!(buildfile["hosts"], json!([{"name": "buildfile.starlark"}]));
    assert_eq!(buildfile["version"], json!(null));
    for asset in node["assets"].as_array().expect("assets") {
        let keys: Vec<&String> = asset.as_object().expect("asset").keys().collect();
        assert_eq!(keys, ["fetched", "name", "platform", "startup", "url"]);
    }
    for r in doc.as_array().expect("rows") {
        let mut keys: Vec<&str> = r
            .as_object()
            .expect("row")
            .keys()
            .map(String::as_str)
            .collect();
        keys.sort_unstable();
        assert_eq!(
            keys,
            [
                "assets",
                "cache_backends",
                "description",
                "drivers",
                "error",
                "functions",
                "hooks",
                "hosts",
                "local",
                "manifest",
                "name",
                "presenters",
                "provider",
                "refused",
                "runners",
                "runs_on",
                "skipped_entries",
                "source",
                "sources",
                "status",
                "version"
            ],
            "no top-level host or kinds"
        );
    }
    assert_eq!(node["drivers"], json!(["node.bash"]));
    assert_eq!(node["functions"], json!(["heph.node.app", "heph.node.use"]));
    assert_eq!(node["manifest"], json!("node/plugin.json"));
    for line in [
        "  runs on    dev.d  requires {\"level\":1}",
        "  driver     node.bash  (on dev.d)",
        "  function   heph.node.app  (on buildfile.starlark)",
        "  host       buildfile.starlark",
    ] {
        assert!(text.iter().any(|l| l == line), "{line}: {text:#?}");
    }
}

/// Start-up or lazy, fetched or not: a lazy `url` asset is not fetched at
/// load and is after a run used it; a `local` asset has `fetched: null`.
#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn plugin_list_asset_states() {
    let ws = Ws::new(&[("node/data.txt", "data\n")]);
    ws.write_manifest(&json!({
        "manifest": 1, "name": "node", "version": "1.0.0",
        "host": {"name": "buildfile.starlark", "requires": 1},
        "entries": {"functions": "src/functions.star"},
        "assets": {"src": [{"local": "src"}], "data": [{"local": "data.txt"}]},
    }));
    let (doc, text) = listing(&ws.engine());
    assert_eq!(
        row(&doc, "node")["assets"],
        json!([
            {"name": "data", "startup": false, "fetched": null, "url": null, "platform": null},
            {"name": "src", "startup": true, "fetched": null, "url": null, "platform": null},
        ])
    );
    assert_eq!(row(&doc, "node")["local"], json!(true));
    assert!(
        text.iter()
            .any(|l| l == "  manifest   node/plugin.json, local (live)"),
        "{text:#?}"
    );

    // The same plugin from a server.
    let src = tar_of(&[("functions.star", 0o644, FUNCTIONS.as_bytes())]);
    let data = b"data\n".to_vec();
    let srv = server::serve(vec![
        ("/src.tar", vec![Resp::Body(src.clone())]),
        ("/data", vec![Resp::Body(data.clone())]),
    ]);
    ws.write_manifest(&json!({
        "manifest": 1, "name": "node", "version": "1.0.0",
        "host": {"name": "buildfile.starlark", "requires": 1},
        "entries": {"functions": "src/functions.star"},
        "assets": {
            "src": [{"url": srv.url("/src.tar"), "encoding": "tar", "checksum": sum(&src)}],
            "data": [{"url": srv.url("/data"), "checksum": sum(&data)}],
        },
    }));
    let e = ws.engine();
    let (doc, text) = listing(&e);
    let states = |doc: &Value| {
        row(doc, "node")["assets"]
            .as_array()
            .expect("assets")
            .iter()
            .map(|a| {
                (
                    a["name"].clone(),
                    a["startup"].clone(),
                    a["fetched"].clone(),
                )
            })
            .collect::<Vec<_>>()
    };
    assert_eq!(
        states(&doc),
        [
            (json!("data"), json!(false), json!(false)),
            (json!("src"), json!(true), json!(true)),
        ]
    );
    assert_eq!(row(&doc, "node")["local"], json!(false));
    assert_eq!(
        row(&doc, "node")["assets"][0]["url"],
        json!(srv.url("/data"))
    );
    assert!(
        text.iter().any(|l| l
            == &format!(
                "  asset      data  {}  not downloaded yet",
                srv.url("/data")
            )),
        "{text:#?}"
    );
    assert_eq!(srv.hits("/data"), 0, "listing fetches nothing");

    // A requested plugin file is fetched as a consumer's staging would.
    run(&e, "//@heph/plugin/node:file@path=data")
        .await
        .expect("fetches");
    assert_eq!(srv.hits("/data"), 1);
    let (doc, text) = listing(&e);
    assert_eq!(
        states(&doc),
        [
            (json!("data"), json!(false), json!(true)),
            (json!("src"), json!(true), json!(true)),
        ]
    );
    assert!(
        text.iter()
            .any(|l| l == &format!("  asset      data  {}  downloaded", srv.url("/data"))),
        "{text:#?}"
    );
}

/// The dev manifest of a Starlark plugin `node` whose functions are in
/// `src`, plus `assets`.
fn dev_manifest(src: &str, entry: &str, assets: &Value) -> Value {
    let mut all = assets.as_object().expect("assets").clone();
    all.insert("src".to_owned(), json!([{"local": src}]));
    json!({
        "manifest": 1, "name": "node", "version": "1.0.0",
        "host": {"name": "buildfile.starlark", "requires": 1},
        "entries": {"functions": entry},
        "assets": all,
    })
}

fn pack_opts(out: PathBuf, dir_encoding: DirEncoding, base_url: Option<&str>) -> PackOptions {
    PackOptions {
        out,
        dir_encoding,
        version: None,
        base_url: base_url.map(str::to_owned),
    }
}

/// The file names under `dir`, sorted.
fn names(dir: &Path) -> Vec<String> {
    let mut names: Vec<String> = std::fs::read_dir(dir)
        .expect("read out dir")
        .map(|e| e.expect("entry").file_name().to_string_lossy().into_owned())
        .collect();
    names.sort_unstable();
    names
}

fn read_json(path: &Path) -> Value {
    serde_json::from_slice(&std::fs::read(path).expect("read manifest")).expect("manifest json")
}

/// Every variant of the published manifest `m`: all-`url`, no `local`.
fn variants(m: &Value) -> Vec<&Value> {
    let vs: Vec<&Value> = m["assets"]
        .as_object()
        .expect("assets")
        .values()
        .flat_map(|v| v.as_array().expect("variants"))
        .collect();
    for v in &vs {
        assert!(v.get("local").is_none(), "all-url: {v}");
        assert!(v["url"].is_string(), "all-url: {v}");
    }
    vs
}

/// The paths in an uncompressed tar.
fn tar_paths(bytes: &[u8]) -> Vec<String> {
    let mut a = tar::Archive::new(bytes);
    a.entries()
        .expect("tar entries")
        .map(|e| {
            e.expect("tar entry")
                .path()
                .expect("tar path")
                .to_string_lossy()
                .into_owned()
        })
        .collect()
}

/// A server for every file in `out`, at `/<name>`.
fn serve_dir(out: &Path) -> server::Server {
    let routes: Vec<(String, Vec<Resp>)> = names(out)
        .into_iter()
        .map(|n| {
            let body = std::fs::read(out.join(&n)).expect("read packed file");
            (format!("/{n}"), vec![Resp::Body(body)])
        })
        .collect();
    server::serve(
        routes
            .iter()
            .map(|(p, r)| (p.as_str(), r.clone()))
            .collect(),
    )
}

/// `.hephconfig` loading `node` from `url`, pinned by the `.sha256` `pack`
/// wrote beside it.
fn pin_url(ws: &Ws, url: &str, sidecar: &Path) {
    let checksum = std::fs::read_to_string(sidecar).expect("read sidecar");
    ws.write(
        ".hephconfig",
        &format!(
            "plugins:\n  - builtin: buildfile\n  - url: {url}\n    checksum: {}\n\
             telemetry:\n  enabled: false\n",
            checksum.trim_end()
        ),
    );
}

fn functions_of(e: &Engine) -> Value {
    row(&listing(e).0, "node")["functions"].clone()
}

/// A key heph does not know, at any level: a plugin loads as if it were not
/// there, and `pack` refuses it by its path and writes nothing.
#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn an_unknown_key_loads_and_is_not_packed() {
    let tool = json!([{"url": "https://h/tool", "checksum": format!("sha256:{}", "0".repeat(64))}]);
    let plain = dev_manifest("src", "src/functions.star", &json!({ "tool": tool }));
    let mut own = plain.clone();
    let host = own.as_object_mut().expect("manifest").remove("host");
    own["entries"]["functions"] = json!({"host": host, "path": "src/functions.star"});
    for (manifest, parent, key, path) in [
        (&plain, "", "dependencies", "dependencies"),
        (&plain, "/host", "config", "host.config"),
        (&plain, "/assets/src/0", "encodng", "assets.src[0].encodng"),
        (&plain, "/assets/tool/0", "path", "assets.tool[0].path"),
        (&own, "/entries/functions", "args", "entries.functions.args"),
        (
            &own,
            "/entries/functions/host",
            "config",
            "entries.functions.host.config",
        ),
    ] {
        let ws = Ws::new(&[("node/src/functions.star", FUNCTIONS)]);
        let mut m = manifest.clone();
        m.pointer_mut(parent).expect(path)[key] = json!({"a": [1]});
        ws.write_manifest(&m);
        assert_eq!(
            functions_of(&ws.engine()),
            json!(["heph.node.app", "heph.node.use"]),
            "{path}"
        );

        let node = ws.root.join("node");
        let out = node.join("dist");
        let opts = pack_opts(out.clone(), DirEncoding::TarZstd, None);
        let err = plugin_pack::pack(&node.join("plugin.json"), &opts)
            .expect_err(path)
            .to_string();
        assert!(
            err.ends_with(&format!(
                "key \"{path}\" is not known to this heph, which ignores it at load; correct or \
                 remove it, or use a heph that knows it"
            )),
            "{err}"
        );
        assert!(!out.exists(), "{path}: nothing written");
    }
}

/// `pack` of a `local` Starlark plugin whose `src` is `.`: `src` published
/// under its own name (`tar+zstd`, or `tar` under `--encoding tar`) without
/// the manifest or `pack`'s own output, `entries` unchanged, all-`url`; the
/// published manifest loaded from a counting server gives the same
/// functions.
#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn plugin_pack_roundtrip() {
    let ws = Ws::new(&[]);
    let dev = dev_manifest(".", "src/src/functions.star", &json!({}));
    ws.write_manifest(&dev);
    let local = functions_of(&ws.engine());
    assert_eq!(local, json!(["heph.node.app", "heph.node.use"]));

    let node = ws.root.join("node");
    let out = node.join("dist");
    let manifest = plugin_pack::find_manifest(&node).expect("find manifest");
    assert_eq!(manifest, node.join("plugin.json"));

    // `--encoding tar`: the tree holds neither the manifest nor `dist/`, even
    // on a second pack once `dist/` exists.
    for _ in 0..2 {
        let packed = plugin_pack::pack(&manifest, &pack_opts(out.clone(), DirEncoding::Tar, None))
            .expect("pack --encoding tar");
        assert_eq!(packed.manifest, out.join("plugin-node.json"));
        let paths = tar_paths(&std::fs::read(out.join("plugin-node-src.tar")).expect("read tar"));
        assert!(paths.iter().any(|p| p == "src/functions.star"), "{paths:?}");
        assert!(
            paths
                .iter()
                .all(|p| p != "plugin.json" && !p.starts_with("dist")),
            "{paths:?}"
        );
        let published = read_json(&packed.manifest);
        assert_eq!(variants(&published)[0]["encoding"], json!("tar"));
    }
    std::fs::remove_dir_all(&out).expect("clear dist");

    let packed = plugin_pack::pack(
        &manifest,
        &pack_opts(out.clone(), DirEncoding::TarZstd, None),
    )
    .expect("pack");
    assert_eq!(
        names(&out),
        [
            "plugin-node-src.tar.zst",
            "plugin-node.json",
            "plugin-node.json.sha256",
        ]
    );
    let published = read_json(&packed.manifest);
    assert_eq!(published["entries"], dev["entries"], "entries unchanged");
    assert_eq!(published["host"], dev["host"]);
    let vs = variants(&published);
    assert_eq!(vs.len(), 1);
    assert_eq!(vs[0]["url"], json!("plugin-node-src.tar.zst"));
    assert_eq!(vs[0]["encoding"], json!("tar+zstd"));
    assert_eq!(
        vs[0]["checksum"],
        json!(sum(
            &std::fs::read(out.join("plugin-node-src.tar.zst")).expect("read")
        ))
    );
    assert_eq!(
        packed.checksum,
        sum(&std::fs::read(&packed.manifest).expect("read"))
    );

    let srv = serve_dir(&out);
    pin_url(
        &ws,
        &srv.url("/plugin-node.json"),
        &out.join("plugin-node.json.sha256"),
    );
    let e = ws.engine();
    assert_eq!(functions_of(&e), local, "the same functions");
    assert_eq!(srv.hits("/plugin-node.json"), 1);
    assert_eq!(srv.hits("/plugin-node-src.tar.zst"), 1);
}

/// Per-platform variants are named `plugin-<plugin>-<asset>_<os>_<arch>.<ext>`,
/// urls are relative to the manifest, `--base-url` makes them absolute, and
/// the packed directory loads through `path:` (D44).
#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn pack_writes_relative_urls() {
    let platforms = [("linux", "amd64"), ("linux", "arm64"), ("darwin", "arm64")];
    let mut files: Vec<(String, String)> = Vec::new();
    let mut data = Vec::new();
    for (os, arch) in platforms {
        files.push((format!("node/data-{os}-{arch}.txt"), format!("{os}/{arch}")));
        data.push(json!({"os": os, "arch": arch, "local": format!("data-{os}-{arch}.txt")}));
    }
    let files: Vec<(&str, &str)> = files
        .iter()
        .map(|(p, t)| (p.as_str(), t.as_str()))
        .collect();
    let ws = Ws::new(&files);
    ws.write_manifest(&dev_manifest(
        "src",
        "src/functions.star",
        &json!({"data": data}),
    ));
    let manifest = ws.root.join("node/plugin.json");
    let out = ws.dir.path().join("rel");
    let packed = plugin_pack::pack(
        &manifest,
        &pack_opts(out.clone(), DirEncoding::TarZstd, None),
    )
    .expect("pack");
    assert_eq!(
        names(&out),
        [
            "plugin-node-data_darwin_arm64.zst",
            "plugin-node-data_linux_amd64.zst",
            "plugin-node-data_linux_arm64.zst",
            "plugin-node-src.tar.zst",
            "plugin-node.json",
            "plugin-node.json.sha256",
        ]
    );
    let published = read_json(&packed.manifest);
    let urls: Vec<&str> = variants(&published)
        .iter()
        .map(|v| v["url"].as_str().expect("url"))
        .collect();
    assert_eq!(
        urls,
        [
            "plugin-node-data_darwin_arm64.zst",
            "plugin-node-data_linux_amd64.zst",
            "plugin-node-data_linux_arm64.zst",
            "plugin-node-src.tar.zst",
        ]
    );
    assert_eq!(published["assets"]["data"][0]["os"], json!("darwin"));

    // The packed directory loads through `path:`, and a lazy per-platform
    // asset resolves beside it.
    ws.write(
        ".hephconfig",
        &format!(
            "plugins:\n  - builtin: buildfile\n  - path: {}\ntelemetry:\n  enabled: false\n",
            packed.manifest.display()
        ),
    );
    let e = ws.engine();
    assert_eq!(functions_of(&e), json!(["heph.node.app", "heph.node.use"]));
    let host = Platform::host();
    assert_eq!(
        run(&e, "//@heph/plugin/node:file@path=data")
            .await
            .expect("data"),
        format!("{}/{}", host.os, host.arch)
    );

    // `--base-url` writes absolute urls, with or without a trailing slash.
    for base in ["https://dl.example/v1", "https://dl.example/v1/"] {
        let abs = ws.dir.path().join("abs");
        let packed = plugin_pack::pack(
            &manifest,
            &pack_opts(abs.clone(), DirEncoding::TarZstd, Some(base)),
        )
        .expect("pack --base-url");
        let published = read_json(&packed.manifest);
        assert_eq!(
            published["assets"]["src"][0]["url"],
            json!("https://dl.example/v1/plugin-node-src.tar.zst")
        );
        assert_eq!(
            published["assets"]["data"][1]["url"],
            json!("https://dl.example/v1/plugin-node-data_linux_amd64.zst")
        );
    }
}

/// Two outputs with one file name are refused, naming both assets, and
/// nothing is written; the extension follows the encoding; the manifest is
/// `plugin-<plugin>.json` with `sha256:<hex>` in its `.sha256` sidecar.
#[test]
fn pack_output_name_collision() {
    let ws = Ws::new(&[("node/b.txt", "b"), ("node/b2.txt", "b2")]);
    ws.write_manifest(&dev_manifest(
        "src",
        "src/functions.star",
        &json!({
            "b": [{"os": "linux", "arch": "amd64", "local": "b.txt"}],
            "b_linux_amd64": [{"local": "b2.txt"}],
        }),
    ));
    let out = ws.dir.path().join("out");
    let err = plugin_pack::pack(
        &ws.root.join("node/plugin.json"),
        &pack_opts(out.clone(), DirEncoding::TarZstd, None),
    )
    .expect_err("a collision");
    assert_eq!(
        format!("{err:#}"),
        "pack: assets b and b_linux_amd64 both write plugin-node-b_linux_amd64.zst; rename one"
    );
    assert!(!out.exists(), "nothing written");

    let linux = Platform {
        os: "linux".to_owned(),
        arch: "amd64".to_owned(),
    };
    for (encoding, platform, name) in [
        (Encoding::Zstd, None, "plugin-p-a.zst"),
        (Encoding::TarZstd, None, "plugin-p-a.tar.zst"),
        (Encoding::Tar, None, "plugin-p-a.tar"),
        (Encoding::Zstd, Some(&linux), "plugin-p-a_linux_amd64.zst"),
        (
            Encoding::TarZstd,
            Some(&linux),
            "plugin-p-a_linux_amd64.tar.zst",
        ),
    ] {
        assert_eq!(
            plugin_pack::asset_file_name("p", "a", platform, encoding),
            name
        );
    }
    assert_eq!(plugin_pack::manifest_file_name("p"), "plugin-p.json");

    ws.write_manifest(&dev_manifest("src", "src/functions.star", &json!({})));
    let packed = plugin_pack::pack(
        &ws.root.join("node/plugin.json"),
        &pack_opts(out.clone(), DirEncoding::TarZstd, None),
    )
    .expect("pack");
    let bytes = std::fs::read(out.join("plugin-node.json")).expect("read manifest");
    assert_eq!(
        std::fs::read_to_string(out.join("plugin-node.json.sha256")).expect("read sidecar"),
        format!("{}\n", sum(&bytes))
    );
    assert_eq!(packed.checksum, sum(&bytes));

    // What the command prints: every file, then the upload line; `--json`
    // one record with the checksum to pin and each file's role.
    let text = pack::render_text(&packed);
    let shown = |name: &str| out.join(name).display().to_string();
    assert_eq!(
        text,
        [
            shown("plugin-node-src.tar.zst"),
            shown("plugin-node.json"),
            shown("plugin-node.json.sha256"),
            "upload these together with the manifest".to_owned(),
        ]
    );
    let report = serde_json::to_value(pack::PackReport::new(&packed)).expect("report");
    assert_eq!(report["checksum"], json!(sum(&bytes)));
    assert_eq!(report["manifest"], json!(shown("plugin-node.json")));
    assert_eq!(
        report["files"],
        json!([
            {"path": shown("plugin-node-src.tar.zst"), "kind": "asset", "asset": "src",
             "platform": null, "encoding": "tar+zstd",
             "checksum": sum(&std::fs::read(out.join("plugin-node-src.tar.zst")).expect("read"))},
            {"path": shown("plugin-node.json"), "kind": "manifest", "asset": null,
             "platform": null, "encoding": null, "checksum": sum(&bytes)},
            {"path": shown("plugin-node.json.sha256"), "kind": "checksum", "asset": null,
             "platform": null, "encoding": null, "checksum": null},
        ])
    );
}

/// Every regular file under `dir` whose bytes are `want`, with its mode.
fn files_holding(dir: &Path, want: &[u8]) -> Vec<(PathBuf, u32)> {
    use std::os::unix::fs::PermissionsExt as _;
    let mut found = Vec::new();
    let Ok(entries) = std::fs::read_dir(dir) else {
        return found;
    };
    for entry in entries {
        let entry = entry.expect("entry");
        let meta = std::fs::symlink_metadata(entry.path()).expect("stat");
        if meta.is_dir() {
            found.extend(files_holding(&entry.path(), want));
        } else if meta.is_file() && std::fs::read(entry.path()).is_ok_and(|b| b == want) {
            found.push((entry.path(), meta.permissions().mode() & 0o777));
        }
    }
    found
}

/// A native dev manifest's `lib`, a `local` file of mode 0755, is published
/// as `zstd` with `executable: true` and `entries` kept. DEVIATION: the
/// spec's "loads through `core.native`" needs a real cdylib, which
/// `crates/e2e` cannot build; here the published manifest loads up to
/// `core.native`'s `dlopen` of the decoded library, which the store holds
/// executable. `crates/bin-e2e`'s native tests `dlopen` a real one.
#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn plugin_pack_native_lib() {
    use std::os::unix::fs::PermissionsExt as _;
    let ws = Ws::new(&[]);
    // The header of a library for Linux on RISC-V: `pack` takes what the
    // manifest says of one that this machine cannot open.
    let lib = b"\x7fELF\x02\x01\x01\0\0\0\0\0\0\0\0\0\x03\0\xf3\0".to_vec();
    let lib_path = ws.root.join("native/libnative.so");
    std::fs::create_dir_all(lib_path.parent().expect("parent")).expect("mkdir");
    std::fs::write(&lib_path, &lib).expect("write lib");
    std::fs::set_permissions(&lib_path, std::fs::Permissions::from_mode(0o755)).expect("chmod");
    let dev = json!({
        "manifest": 1, "name": "native", "version": "2.0.0",
        "host": {"name": "core.native", "requires": {"protocol": [1, 1]}},
        "entries": {"drivers": "lib", "functions": "lib"},
        "assets": {"lib": [{"local": "libnative.so"}]},
    });
    ws.write("native/plugin.json", &dev.to_string());
    let out = ws.dir.path().join("out");
    let packed = plugin_pack::pack(
        &ws.root.join("native/plugin.json"),
        &pack_opts(out.clone(), DirEncoding::TarZstd, None),
    )
    .expect("pack");
    let published = read_json(&packed.manifest);
    assert_eq!(published["entries"], dev["entries"], "entries kept");
    assert_eq!(published["host"], dev["host"]);
    let lib_variant = &published["assets"]["lib"][0];
    assert_eq!(lib_variant["encoding"], json!("zstd"));
    assert_eq!(lib_variant["executable"], json!(true));
    assert_eq!(lib_variant["url"], json!("plugin-native-lib.zst"));

    // A file of mode 0644 publishes without `executable`.
    std::fs::set_permissions(&lib_path, std::fs::Permissions::from_mode(0o644)).expect("chmod");
    let plain = plugin_pack::pack(
        &ws.root.join("native/plugin.json"),
        &pack_opts(ws.dir.path().join("plain"), DirEncoding::TarZstd, None),
    )
    .expect("pack 0644");
    assert!(
        read_json(&plain.manifest)["assets"]["lib"][0]
            .get("executable")
            .is_none()
    );

    let srv = serve_dir(&out);
    ws.write(
        ".hephconfig",
        &format!(
            "plugins:\n  - url: {}\n    checksum: {}\ntelemetry:\n  enabled: false\n",
            srv.url("/plugin-native.json"),
            packed.checksum
        ),
    );
    let err = ws
        .engine_with(|_| {})
        .err()
        .expect("not a real library: the load fails");
    let msg = format!("{err:#}");
    assert_eq!(srv.hits("/plugin-native-lib.zst"), 1, "fetched: {msg}");
    let held = files_holding(&ws.store(), &lib);
    assert_eq!(held.len(), 1, "the decoded library in the store: {held:?}");
    assert_eq!(held[0].1, 0o555, "executable in the store");
    // The failure is core.native's dlopen of that file, not anything before.
    assert!(
        msg.contains(&held[0].0.display().to_string()),
        "dlopen of the stored library: {msg}"
    );
}

/// A Starlark plugin with a `src` directory and a `local` file asset
/// `tools` publishes both under their own names, all-`url`; the published
/// plugin serves `tools` as a plugin file.
#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn plugin_pack_local_extra_asset() {
    let ws = Ws::new(&[("node/bin/tools.sh", "#!/bin/sh\necho tools\n")]);
    ws.write_manifest(&dev_manifest(
        "src",
        "src/functions.star",
        &json!({"tools": [{"local": "bin/tools.sh"}]}),
    ));
    let out = ws.dir.path().join("out");
    let packed = plugin_pack::pack(
        &ws.root.join("node/plugin.json"),
        &pack_opts(out.clone(), DirEncoding::TarZstd, None),
    )
    .expect("pack");
    assert_eq!(
        names(&out),
        [
            "plugin-node-src.tar.zst",
            "plugin-node-tools.zst",
            "plugin-node.json",
            "plugin-node.json.sha256",
        ]
    );
    let published = read_json(&packed.manifest);
    assert_eq!(variants(&published).len(), 2);
    assert_eq!(
        published["assets"]["tools"][0]["url"],
        json!("plugin-node-tools.zst")
    );
    assert_eq!(published["assets"]["tools"][0]["encoding"], json!("zstd"));
    assert_eq!(published["assets"]["src"][0]["encoding"], json!("tar+zstd"));

    let srv = serve_dir(&out);
    pin_url(
        &ws,
        &srv.url("/plugin-node.json"),
        &out.join("plugin-node.json.sha256"),
    );
    let e = ws.engine();
    assert_eq!(srv.hits("/plugin-node-tools.zst"), 0, "tools is lazy");
    assert_eq!(
        run(&e, "//@heph/plugin/node:file@path=tools")
            .await
            .expect("tools"),
        "#!/bin/sh\necho tools\n"
    );
}

/// `check` of a local plugin whose module fails at top level reports the
/// failing statement as `@<name>/<relpath>:<line>`, in the report and as
/// its error.
#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn plugin_check_reports_eval_error() {
    let ws = Ws::new(&[(
        "node/src/functions.star",
        "def app(name):\n    pass\n\nfail(\"broken at load\")\n",
    )]);
    ws.write_manifest(&dev_manifest("src", "src/functions.star", &json!({})));
    let load = PluginLoad::new(&ws.store(), Platform::host());
    let node = ws.root.join("node");
    let checked = check::check(node.to_str().expect("utf-8"), &load, None)
        .await
        .expect("the manifest checks");
    let report = serde_json::to_value(&checked.report).expect("report");
    assert_eq!(report["error"]["at"], json!("@node/src/functions.star:4"));
    assert_eq!(report["error"]["module"], json!("@node/src/functions.star"));
    let failure = format!("{:#}", checked.failure.as_ref().expect("a failure"));
    assert!(failure.contains("@node/src/functions.star:4"), "{failure}");
    assert!(failure.contains("broken at load"), "{failure}");
    assert!(
        !check::render_text(&checked)
            .iter()
            .any(|l| l.contains("every module evaluates"))
    );

    // Fixed, it loads and evaluates.
    ws.write("node/src/functions.star", FUNCTIONS);
    let checked = check::check(node.to_str().expect("utf-8"), &load, None)
        .await
        .expect("checks");
    assert!(checked.failure.is_none());
    assert_eq!(
        check::render_text(&checked).last().map(String::as_str),
        Some("loads, and every module evaluates")
    );
}

/// A manifest listing a kind of component this heph does not know loads, and
/// `check` names what it skips instead of refusing the plugin.
#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn plugin_check_names_skipped_kinds() {
    let ws = Ws::new(&[("node/src/functions.star", FUNCTIONS)]);
    let mut m = dev_manifest("src", "src/functions.star", &json!({}));
    m["entries"]["widgets"] = json!({"host": {"name": "nope.host"}, "path": "ui/w", "v": 2});
    ws.write_manifest(&m);
    let load = PluginLoad::new(&ws.store(), Platform::host());
    let checked = check::check(ws.root.join("node").to_str().expect("utf-8"), &load, None)
        .await
        .expect("checks");
    assert!(checked.failure.is_none(), "{:?}", checked.failure);
    let report = serde_json::to_value(&checked.report).expect("report");
    assert_eq!(report["skipped_entries"], json!(["widgets"]));
    let text = check::render_text(&checked);
    assert_eq!(text[2], "  runs on  buildfile.starlark  requires 1");
    assert_eq!(
        text[3],
        "  skipped  \"widgets\"  a kind of component this heph does not know; upgrade heph to \
         use it"
    );
    assert_eq!(
        text.last().map(String::as_str),
        Some("loads, and every module evaluates")
    );
}

/// `check` lists the platforms each asset covers; on a `url` manifest it
/// fetches the start-up assets and no lazy one; it refuses `arch: aarch64`,
/// `os: Linux` and an unknown encoding. DEVIATION: the spec puts this test
/// in a unit layer; it loads through a real engine and the `crates/e2e`
/// server fixture, so it lives here.
#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn plugin_check_lists_platforms() {
    let ws = Ws::new(&[]);
    let src = tar_of(&[("functions.star", 0o644, FUNCTIONS.as_bytes())]);
    let data = b"data\n".to_vec();
    let platforms = [("darwin", "arm64"), ("linux", "amd64"), ("linux", "arm64")];
    let mut routes = vec![("/src.tar".to_owned(), vec![Resp::Body(src.clone())])];
    for (os, arch) in platforms {
        routes.push((format!("/data-{os}-{arch}"), vec![Resp::Body(data.clone())]));
    }
    let srv = server::serve(
        routes
            .iter()
            .map(|(p, r)| (p.as_str(), r.clone()))
            .collect(),
    );
    let data_variants = |os_key: &str, arch: &str, encoding: &str| -> Value {
        platforms
            .iter()
            .map(|(os, a)| {
                json!({
                    "os": if *os == "linux" { os_key } else { os },
                    "arch": if *a == "arm64" && *os == "linux" { arch } else { a },
                    "url": srv.url(&format!("/data-{os}-{a}")),
                    "checksum": sum(&data),
                    "encoding": encoding,
                })
            })
            .collect()
    };
    let manifest = |data: Value| {
        json!({
            "manifest": 1, "name": "node", "version": "1.0.0",
            "host": {"name": "buildfile.starlark", "requires": 1},
            "entries": {"functions": "src/functions.star"},
            "assets": {
                "src": [{"url": srv.url("/src.tar"), "encoding": "tar", "checksum": sum(&src)}],
                "data": data,
            },
        })
    };
    let published = manifest(data_variants("linux", "arm64", "identity"));
    srv.set(
        "/plugin-node.json",
        vec![Resp::Body(published.to_string().into_bytes())],
    );
    let load = PluginLoad::new(&ws.store(), Platform::host());
    let checked = check::check(&srv.url("/plugin-node.json"), &load, None)
        .await
        .expect("checks");
    assert!(checked.failure.is_none(), "{:?}", checked.failure);
    let report = serde_json::to_value(&checked.report).expect("report");
    assert_eq!(
        report["assets"],
        json!([
            {"name": "data", "startup": false,
             "platforms": ["darwin/arm64", "linux/amd64", "linux/arm64"]},
            {"name": "src", "startup": true, "platforms": ["all"]},
        ])
    );
    assert_eq!(
        report["checksum"],
        json!(sum(published.to_string().as_bytes()))
    );
    assert_eq!(srv.hits("/src.tar"), 1, "the start-up asset is fetched");
    for (os, arch) in platforms {
        assert_eq!(srv.hits(&format!("/data-{os}-{arch}")), 0, "no lazy asset");
    }
    let here = Platform::host().to_string();
    let others = platforms.map(|(os, arch)| format!("{os}/{arch}"));
    let others: Vec<&str> = (others.iter().map(String::as_str))
        .filter(|platform| *platform != here)
        .collect();
    let (file, others) = (here.replace('/', "-"), others.join(", "));
    let text = check::render_text(&checked);
    let text: Vec<&String> = (text.iter())
        .filter(|line| line.starts_with("  code") || line.starts_with("  asset"))
        .collect();
    let want = [
        "  code  src.tar  downloaded".to_owned(),
        format!(
            "  asset  data  data-{file}  {here} (this machine)  not downloaded yet  also {others}"
        ),
    ];
    assert_eq!(text, want.iter().collect::<Vec<_>>());

    // The publisher's lists, on a path manifest.
    for (data, refused) in [
        (data_variants("linux", "aarch64", "identity"), "\"aarch64\""),
        (data_variants("Linux", "arm64", "identity"), "\"Linux\""),
        (data_variants("linux", "arm64", "brotli"), "\"brotli\""),
    ] {
        ws.write_manifest(&manifest(data));
        let err = check::check(
            ws.root.join("node/plugin.json").to_str().expect("utf-8"),
            &load,
            None,
        )
        .await
        .expect_err("refused");
        let msg = format!("{err:#}");
        assert!(msg.contains(refused), "{msg}");
    }
}

/// `add` writes a `url:` entry whose checksum is the manifest's, prints the
/// hosts with what runs on them, what this heph skips and the trust
/// statement, and fetches no
/// asset; the plugin then loads from the pin. A manifest it refuses, or a
/// plugin already loaded, leaves `.hephconfig` byte-identical.
#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn plugin_add_writes_pin() {
    let ws = Ws::new(&[]);
    let config = "# the workspace\nplugins:\n  - builtin: buildfile\n\
                  telemetry:\n  enabled: false\n";
    ws.write(".hephconfig", config);
    let src = tar_of(&[("functions.star", 0o644, FUNCTIONS.as_bytes())]);
    let data = b"data\n".to_vec();
    let published = json!({
        "manifest": 1, "name": "node", "version": "1.2.0",
        "host": {"name": "buildfile.starlark", "requires": 1},
        "entries": {"functions": "src/functions.star", "widgets": "src/w.star"},
        "assets": {
            "src": [{"url": "plugin-node-src.tar", "encoding": "tar", "checksum": sum(&src)}],
            "data": [{"url": "node-data", "checksum": sum(&data)}],
        },
    })
    .to_string()
    .into_bytes();
    let mut refused = serde_json::from_slice::<Value>(&published).expect("json");
    refused["name"] = json!("other");
    refused["host"]["requires"] = json!(99);
    let mut unknown_host = refused.clone();
    unknown_host["host"] = json!({"name": "nope.host", "requires": 1});
    let srv = server::serve(vec![
        ("/v1/plugin-node.json", vec![Resp::Body(published.clone())]),
        ("/v1/plugin-node-src.tar", vec![Resp::Body(src.clone())]),
        ("/v1/node-data", vec![Resp::Body(data.clone())]),
        (
            "/v1/plugin-other.json",
            vec![Resp::Body(refused.to_string().into_bytes())],
        ),
        (
            "/v1/plugin-nope.json",
            vec![Resp::Body(unknown_host.to_string().into_bytes())],
        ),
    ]);
    let url = srv.url("/v1/plugin-node.json");

    let added = add::add(&ws.engine(), &ws.root, &url).await.expect("adds");
    assert_eq!(srv.hits("/v1/plugin-node-src.tar"), 0, "no asset fetched");
    assert_eq!(srv.hits("/v1/node-data"), 0, "no asset fetched");
    let file = config_yaml::load_from_root(&ws.root).expect("config parses");
    let pin = file.plugins.last().expect("an entry");
    assert_eq!(
        pin.identifier,
        config_yaml::PluginIdentifier::Url(url.clone())
    );
    assert_eq!(pin.checksum.as_deref(), Some(sum(&published).as_str()));
    assert_eq!(file.plugins.len(), 2);
    let written = std::fs::read_to_string(ws.root.join(".hephconfig")).expect("read");
    assert!(
        written.starts_with("# the workspace\nplugins:\n"),
        "{written}"
    );
    assert!(
        written.ends_with("telemetry:\n  enabled: false\n"),
        "{written}"
    );
    let text = add::render_text(&added);
    assert_eq!(
        text,
        [
            "plugin node 1.2.0".to_owned(),
            "  runs on  buildfile.starlark  functions".to_owned(),
            "  skipped  \"widgets\"  a kind of component this heph does not know; upgrade heph to \
             use it"
                .to_owned(),
            add::TRUST.to_owned(),
            format!(
                "added to {}: url {url}, checksum {}",
                ws.root.join(".hephconfig").display(),
                sum(&published)
            ),
        ]
    );

    // The pin loads.
    let e = ws.engine();
    assert_eq!(functions_of(&e), json!(["heph.node.app", "heph.node.use"]));

    // Already loaded: refused, nothing written.
    let err = add::add(&e, &ws.root, &url).await.expect_err("refused");
    assert!(
        format!("{err:#}").contains("plugin node is already installed"),
        "{err:#}"
    );
    assert_eq!(
        std::fs::read_to_string(ws.root.join(".hephconfig")).expect("read"),
        written
    );

    // A manifest this heph refuses: nothing written.
    for (path, want) in [
        ("/v1/plugin-other.json", "99"),
        (
            "/v1/plugin-nope.json",
            "\"nope.host\", which is not registered",
        ),
    ] {
        let err = add::add(&e, &ws.root, &srv.url(path))
            .await
            .expect_err("refused");
        let msg = format!("{err:#}");
        assert!(msg.contains(want), "{msg}");
        assert_eq!(
            std::fs::read_to_string(ws.root.join(".hephconfig")).expect("read"),
            written
        );
    }
    assert_eq!(srv.hits("/v1/node-data"), 0, "never a lazy asset");
}

/// `inspect functions --json` of workspace `ws`.
fn function_rows(ws: &Ws) -> Value {
    serde_json::to_value(inspect_functions::rows(&ws.engine())).expect("rows serialize")
}

/// Each function carries `plugin`, `version`, `host`, `source` and `local`;
/// rows are sorted by plugin, then name; the output is the same in two
/// workspaces with their own roots and stores, and holds no path on disk.
/// A builtin's function has no version, host or source.
#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn inspect_functions_json() {
    let local = |ws: &Ws| ws.write_manifest(&dev_manifest("src", "src/functions.star", &json!({})));
    let (a, b) = (Ws::new(&[]), Ws::new(&[]));
    local(&a);
    local(&b);
    let doc = function_rows(&a);
    assert_eq!(doc, function_rows(&b), "same across workspaces and stores");
    assert_eq!(doc, function_rows(&a), "same across runs");

    let rows = doc.as_array().expect("rows");
    let keys: Vec<(&str, &str)> = rows
        .iter()
        .map(|r| {
            (
                r["plugin"].as_str().expect("plugin"),
                r["name"].as_str().expect("name"),
            )
        })
        .collect();
    let mut sorted = keys.clone();
    sorted.sort_unstable();
    assert_eq!(keys, sorted);
    let node: Vec<&Value> = rows.iter().filter(|r| r["plugin"] == "node").collect();
    assert_eq!(
        node,
        [
            &json!({"plugin": "node", "name": "app", "signature": "app(name: any) -> any",
                    "version": "1.0.0", "host": "buildfile.starlark",
                    "source": "@node/src/functions.star:1", "local": true}),
            &json!({"plugin": "node", "name": "use", "signature": "use(name: any) -> any",
                    "version": "1.0.0", "host": "buildfile.starlark",
                    "source": "@node/src/functions.star:4", "local": true}),
        ]
    );
    let builtin = rows
        .iter()
        .find(|r| r["plugin"] != "node")
        .expect("a builtin function");
    assert_eq!(
        (
            &builtin["version"],
            &builtin["host"],
            &builtin["source"],
            &builtin["local"]
        ),
        (&Value::Null, &Value::Null, &Value::Null, &json!(false)),
        "{builtin}"
    );
    let text = doc.to_string();
    for dir in [a.dir.path(), b.dir.path()] {
        let dir = dir.to_str().expect("utf-8");
        assert!(!text.contains(dir), "no path on disk: {text}");
    }

    // The same plugin from a url pin: not local, otherwise the same.
    let src = tar_of(&[("functions.star", 0o644, FUNCTIONS.as_bytes())]);
    let srv = server::serve(vec![("/src.tar", vec![Resp::Body(src.clone())])]);
    let published = json!({
        "manifest": 1, "name": "node", "version": "1.0.0",
        "host": {"name": "buildfile.starlark", "requires": 1},
        "entries": {"functions": "src/functions.star"},
        "assets": {"src": [{"url": srv.url("/src.tar"), "encoding": "tar", "checksum": sum(&src)}]},
    });
    let sidecar = a.dir.path().join("plugin-node.json.sha256");
    std::fs::write(&sidecar, sum(published.to_string().as_bytes())).expect("write sidecar");
    srv.set(
        "/plugin-node.json",
        vec![Resp::Body(published.to_string().into_bytes())],
    );
    pin_url(&a, &srv.url("/plugin-node.json"), &sidecar);
    let served = function_rows(&a);
    let flip = |mut d: Value| {
        for r in d.as_array_mut().expect("rows") {
            if r["plugin"] == "node" {
                r["local"] = json!(false);
            }
        }
        d
    };
    assert_eq!(served, flip(doc));
}
