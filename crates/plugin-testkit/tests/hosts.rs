//! Tests a host the way its author does: with a guest on it, without the engine.

use hcore::htvalue::Value;
use hcore::htvalue::signature::{FnSignature, ParamType};
use hmodel::plugin_path::PluginPath;
use hplugin::function::{FnArgs, FnCallContext, FnOutcome, PluginFn, PluginFnDef};
use plugin_runtime::adapter::guest_files;
use plugin_runtime::host::{HostedEntry, PluginAssets, TreeHold};
use plugin_sdk::async_trait;
use plugin_sdk::host::{
    Adapter, AdapterInfo, ComponentKind, Components, Guest, GuestAsset, GuestFiles, NoSuchFile,
    RequiresError,
};
use plugin_testkit::{Loaded, Plugin, guest, load, loaded};
use serde_json::json;
use std::path::Path;
use std::sync::{Arc, Mutex, PoisonError};

/// Makes one function from each file in the directory of the entry. The function returns the file's
/// text.
struct Texts;

impl Adapter for Texts {
    fn info(&self) -> AdapterInfo {
        let kinds = [ComponentKind::Functions];
        AdapterInfo::new("texts", &kinds, "1")
    }

    fn check_requires(&self, _: &str, requires: &serde_json::Value) -> Result<(), RequiresError> {
        let fits = *requires == json!(1);
        fits.then_some(())
            .ok_or_else(|| RequiresError::Unmet(format!("requires {requires}; this host has 1")))
    }

    fn start(&self, guest: Guest) -> anyhow::Result<Components> {
        let mut made = Components::default();
        let dir = guest.entry(ComponentKind::Functions)?;
        for path in guest.files.paths()? {
            let Some(name) = path.strip_prefix(dir).and_then(|it| it.strip_prefix('/')) else {
                continue;
            };
            let text = Text(guest.files.read_text(&path)?);
            let name = name.replace('/', "_");
            let signature = FnSignature::returning(ParamType::String);
            let function = PluginFnDef::new(name, signature, Arc::new(text));
            made.functions.push(function);
        }
        Ok(made)
    }
}

struct Text(String);

#[async_trait]
impl PluginFn for Text {
    async fn call(&self, _: &FnCallContext<'_>, _: FnArgs) -> anyhow::Result<FnOutcome> {
        Ok(Value::String(self.0.clone()).into())
    }
}

#[tokio::test(flavor = "multi_thread")]
async fn a_guest_runs_on_a_host_under_test() {
    let (home, files) = (tempfile::tempdir(), tempfile::tempdir());
    let (home, files) = (home.expect("a home"), files.expect("the guest's files"));
    let below = files.path().join("src/more");
    std::fs::create_dir_all(&below).expect("a directory");
    std::fs::write(files.path().join("src/hello"), "Hello").expect("a file");
    std::fs::write(below.join("bye"), "Bye").expect("a file");

    let root = Path::new("/nonexistent");
    let make = |_| Ok(Plugin::new().adapter(Arc::new(Texts)));
    let host = loaded("text", root, home.path(), make).expect("the host");
    let on_it = |requires, entry| {
        let entries = [(ComponentKind::Functions, entry)];
        let load = load("greet", root, home.path());
        guest(&host.hosts[0], load, &requires, &entries, files.path())
    };
    let greet = on_it(json!(1), "src").expect("a guest");
    let ctx = FnCallContext::new("", root);
    let mut said = Vec::new();
    for function in &greet.functions {
        let outcome = function.func.call(&ctx, FnArgs::default()).await;
        let value = outcome.expect("an answer").value().clone();
        said.push((function.name.as_str(), value));
    }
    let text = |text: &str| Value::String(text.to_owned());
    assert_eq!(said, [("hello", text("Hello")), ("more_bye", text("Bye"))]);

    let why = |refused: anyhow::Result<Loaded>| format!("{:#}", refused.expect_err("refused"));
    let unmet = why(on_it(json!(2), "src"));
    assert_eq!(unmet, "requires 2; this host has 1");
    let absent = why(on_it(json!(1), "lib"));
    assert!(absent.contains("the asset \"lib\""), "{absent}");
}

/// Keeps the files of the guest that it was last asked to start.
#[derive(Default)]
struct Keeps(Mutex<Option<GuestFiles>>);

impl Adapter for Keeps {
    fn info(&self) -> AdapterInfo {
        let kinds = [ComponentKind::Functions, ComponentKind::Drivers];
        AdapterInfo::new("keeps", &kinds, "anything")
    }

    fn check_requires(&self, _: &str, _: &serde_json::Value) -> Result<(), RequiresError> {
        Ok(())
    }

    fn start(&self, guest: Guest) -> anyhow::Result<Components> {
        *self.0.lock().unwrap_or_else(PoisonError::into_inner) = Some(guest.files);
        Ok(Components::default())
    }
}

/// A guest gets the same files with the same digests, whether its host is linked into heph or loaded
/// from a library. The guest's driver may put those digests into a def hash.
///
/// The plugin here also has a library that runs on another host. The guest does not get that library,
/// because it differs on each platform.
#[tokio::test(flavor = "multi_thread")]
async fn a_guest_has_the_same_files_on_either_side_of_a_library() {
    let (home, dir) = (tempfile::tempdir(), tempfile::tempdir());
    let (home, dir) = (home.expect("a home"), dir.expect("the plugin's files"));
    std::fs::create_dir(dir.path().join("src")).expect("a directory");
    for file in ["src/main", "src/other", "tool", "lib"] {
        std::fs::write(dir.path().join(file), file).expect("a file");
    }
    let entries = [
        (ComponentKind::Functions, "src/main"),
        (ComponentKind::Drivers, "tool"),
    ];

    let keeps = Arc::new(Keeps::default());
    let adapter = keeps.clone();
    let root = Path::new("/nonexistent");
    let make = move |_| Ok(Plugin::new().adapter(adapter.clone()));
    let host = loaded("text", root, home.path(), make).expect("the host");
    let load = load("mixed", root, home.path());
    guest(&host.hosts[0], load, &json!(1), &entries, dir.path()).expect("a guest");
    let library = keeps.0.lock().expect("the files").take();

    let assets = ["src", "tool", "lib"];
    let assets = assets.map(|name| (name.to_owned(), TreeHold::Local(dir.path().join(name))));
    let assets = Arc::new(PluginAssets::new(assets.into()));
    let entries = entries.map(|(kind, path)| HostedEntry {
        kind,
        path: PluginPath::parse(path).expect("a path"),
    });
    let linked = guest_files("mixed", "1.0.0", json!(1), &entries, &assets).expect("its files");

    let all = [linked, library.expect("it was started")].map(|files| {
        let paths: Vec<_> = files.paths().expect("all files").collect();
        for path in &paths {
            assert_eq!(files.read_text(path).expect("a file"), *path);
        }
        let why = files.read("lib").expect_err("the other host's");
        assert!(why.is::<NoSuchFile>(), "{why:#}");
        let digest = |asset: &GuestAsset| asset.tree()?.digest_of("");
        let digests = files.assets().map(|it| digest(it).expect("a digest"));
        (paths, digests.collect::<Vec<_>>())
    });
    assert_eq!(all[0].0, ["src/main", "src/other", "tool"]);
    assert_eq!(all[0], all[1]);
}
