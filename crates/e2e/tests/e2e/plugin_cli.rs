//! `heph tool plugin list|pack|add|check` over real workspaces: the listing
//! of a loaded engine, and the publishing commands' files read back through
//! the real loader.

use std::path::PathBuf;
use std::sync::Arc;

use heph::commands::bootstrap;
use heph::commands::tool::plugin::list;
use heph::engine::config_yaml;
use heph::engine::plugin_host::{ComponentKind, HostDef, HostedSource, PluginHost};
use heph::engine::plugin_manifest::Platform;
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
            {"name": "buildfile.starlark", "requires": 1, "kinds": ["functions"]},
            {"name": "dev.d", "requires": {"level": 1}, "kinds": ["drivers"]},
        ])
    );
    assert_eq!(node["hosts"], json!([]));
    let buildfile = row(&doc, "buildfile");
    assert_eq!(buildfile["runs_on"], json!([]));
    assert_eq!(buildfile["hosts"], json!(["buildfile.starlark"]));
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
                "drivers",
                "functions",
                "hooks",
                "hosts",
                "local",
                "manifest",
                "name",
                "presenters",
                "provider",
                "runners",
                "runs_on",
                "source",
                "sources",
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
        text.iter()
            .any(|l| l.starts_with("  asset      data  lazy, not fetched")),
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
            .any(|l| l.starts_with("  asset      data  lazy, fetched")),
        "{text:#?}"
    );
}
