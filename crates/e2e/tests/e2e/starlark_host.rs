//! The host `buildfile.starlark`, in the engine that `heph` builds. It is
//! written the way a third party writes a host. The tests cover what an author
//! who edits a script sees, and which kinds of entry the host refuses.

use std::path::PathBuf;
use std::sync::Arc;

use heph::commands::bootstrap;
use heph::engine::config_yaml;
use heph::engine::plugin_manifest::Platform;
use heph::engine::{ConfigYamlExt as _, Engine, OutputMatcher, PluginLoad, ResultOptions};
use heph::htaddr::parse_addr;
use heph::pluginbuildfile::scripted::{self, ScriptedPlugin};
use serde_json::{Value, json};

use crate::common::artifact_string;

struct Ws {
    dir: hcore::fsutil::TempDir,
}

impl Ws {
    /// The plugin `node`, whose manifest is changed by `edit`.
    fn new(edit: impl FnOnce(&mut Value)) -> Self {
        let ws = Self {
            dir: hcore::fsutil::tempdir().expect("tempdir"),
        };
        ws.write(
            ".hephconfig",
            "plugins:\n  - builtin: buildfile\n  - path: node/plugin.json\n\
             telemetry:\n  enabled: false\n",
        );
        let mut manifest = json!({
            "manifest": 1, "name": "node", "version": "1.0.0",
            "host": {"name": "buildfile.starlark", "requires": 1},
            "entries": {"functions": "src/functions.star"},
            "assets": {"src": [{"local": "src"}]},
        });
        edit(&mut manifest);
        ws.write("node/plugin.json", &manifest.to_string());
        ws
    }

    fn root(&self) -> PathBuf {
        self.dir.path().join("ws")
    }

    fn write(&self, path: &str, text: &str) {
        let path = self.root().join(path);
        std::fs::create_dir_all(path.parent().expect("parent")).expect("mkdir");
        std::fs::write(path, text).expect("write");
    }

    fn engine(&self) -> anyhow::Result<Arc<Engine>> {
        let file = config_yaml::load_from_root(&self.root())?;
        let config = file.resolve(&self.root())?;
        let home = config.home_dir.to_path_buf();
        let mut e = Engine::new(config)?;
        bootstrap::register_builtin_plugins(&mut e, &home)?;
        bootstrap::register_builtin_factories(&mut e, &home)?;
        let store = self.dir.path().join("store");
        e.register_plugins_with(&file.plugins, &PluginLoad::new(&store, Platform::host()))?;
        Ok(Arc::new(e))
    }
}

async fn run(e: &Arc<Engine>, addr: &str) -> String {
    let addr = parse_addr(addr).expect("parse addr");
    let options = ResultOptions::default();
    let result = Arc::clone(e).result_addr(e.new_state(), &addr, OutputMatcher::All, &options);
    let result = result.await.expect("a result");
    artifact_string(&result)
}

/// The plugin as the editor finds it among an engine's functions.
fn edited(e: &Engine) -> Arc<ScriptedPlugin> {
    let registry = e.function_registry();
    let plugin = scripted::plugins(&registry).next().expect("the plugin");
    Arc::clone(plugin)
}

/// An author edits a script while an engine lives, as an editor's engine does.
/// That engine keeps what it has parsed, and the next one in the same process
/// has the edit. The editor finds the files in both. Beside the scripts are a
/// symlink and a file whose name could not be published.
#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn an_edited_script_is_read_again_in_the_same_process() {
    let ws = Ws::new(|_| {});
    let script = |text: &str| {
        format!(
            "load(\"./lib.star\", _suffix = \"suffix\")\n\ndef app(name):\n    \
             target(name = name, driver = \"textfile\", text = \"{text}\" + _suffix())\n"
        )
    };
    ws.write("node/src/functions.star", &script("one"));
    ws.write("node/src/lib.star", "def suffix():\n    return \"!\"\n");
    ws.write("node/src/a\\b", "");
    let link = ws.root().join("node/src/node_modules");
    std::os::unix::fs::symlink("/", link).expect("symlink");
    ws.write("a/BUILD", "heph.node.app(name = \"t\")\n");
    ws.write("b/BUILD", "heph.node.app(name = \"t\")\n");

    let entry = ws.root().join("node/src/functions.star");
    let entry = entry.canonicalize().expect("the entry");
    let lib = entry.with_file_name("lib.star");
    let finds = |e: &Engine, line: usize| {
        let plugin = edited(e);
        assert_eq!(plugin.definition("app"), Some((entry.as_path(), line)));
        assert_eq!(plugin.module_at(&lib), Some("src/lib.star"));
        let load = plugin.load_file("src/functions.star", "./lib.star");
        assert_eq!(load.as_deref(), Some(lib.as_path()));
    };

    let first = ws.engine().expect("an engine");
    assert_eq!(run(&first, "//a:t").await, "one!");
    finds(&first, 3);

    ws.write("node/src/functions.star", &format!("\n{}", script("two")));
    ws.write("node/src/lib.star", "def suffix():\n    return \"?\"\n");
    // The first engine has not evaluated this package yet.
    assert_eq!(run(&first, "//b:t").await, "one!");
    finds(&first, 3);

    let second = ws.engine().expect("an engine beside the first");
    assert_eq!(run(&second, "//b:t").await, "two?");
    finds(&second, 4);
}

/// A kind that the host does not run is refused before anything is fetched. No
/// server has the asset, and the message does not mention a failed download.
#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn other_kinds_are_refused() {
    for kind in ["drivers", "providers", "hooks", "runners", "hosts"] {
        let ws = Ws::new(|manifest| {
            manifest["entries"][kind] = json!("src/functions.star");
            manifest["assets"]["src"] = json!([{
                "url": "http://127.0.0.1:1/src.tar",
                "encoding": "tar",
                "checksum": format!("sha256:{}", "07".repeat(32)),
            }]);
        });
        let why = ws.engine().err().expect("refused");
        let why = format!("{why:#}");
        let said = format!(
            "entries.{kind} runs on host \"buildfile.starlark\", which provides only: functions"
        );
        assert!(why.contains(&said), "{why}");
        assert!(!why.contains("127.0.0.1"), "{why}");
    }
}
