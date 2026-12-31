//! A plugin from a real library, `fixture/plugin.rs`, runs behind a relay. The relay is linked into this
//! process and passes everything on.
//!
//! This test is a separate binary, because a plugin that is linked in shares heph's statics.

use anyhow::{Context as _, anyhow};
use hcore::htvalue::Value;
use hcore::htvalue::signature::{FnSignature, ParamType};
use hmodel::plugin_path::PluginPath;
use hplugin::function::{
    FnArgs, FnCallContext, FnOutcome, FunctionRegistry, FunctionSlot, PluginFn, PluginFnDef,
};
use plugin_abi::agree::{Hello, OffReason};
use plugin_abi::link::{ConnectError, Connected, Connection};
use plugin_runtime::assets::{HostAssetFile, HostAssetTree, HostAssets};
use plugin_runtime::components::host::RemoteHost;
use plugin_runtime::host::HostedEntry;
use plugin_runtime::load::{Load, Loaded, linked};
use plugin_runtime::parts::ComponentKind;
use plugin_sdk::host::{GuestFiles, RequiresError};
use plugin_sdk::relay::{
    GuestEnd, HephEnd, Relay, RelayInfo, encode_error, pass_guest_on, pass_heph_on,
};
use plugin_sdk::{BoxFuture, Exported, Library, Plugin, PluginDef, async_trait, heph};
use serde_json::json;
use std::collections::BTreeMap;
use std::path::{Path, PathBuf};
use std::sync::mpsc::{Receiver, Sender, channel};
use std::sync::{Arc, Mutex, PoisonError, Weak};
use tokio::runtime::Handle;

/// The connections of [`PassesOn`] with its guests, by the name of the guest. A test uses it to close one.
static OPEN: Mutex<BTreeMap<String, Weak<Open>>> = Mutex::new(BTreeMap::new());
type Open = Mutex<Option<Connection>>;

/// A relay that loads the library of its guest. For the guest `refuses` it answers with a refusal, as if
/// the guest had refused this heph.
struct PassesOn;

#[async_trait]
impl Relay for PassesOn {
    fn info(&self) -> RelayInfo {
        let carries = [heph::PLUGIN_ASSETS.name(), heph::RUN_ATTACHED.name()];
        RelayInfo::new("passes", "nothing", &carries)
    }

    fn check_requires(&self, _: &str, _: &serde_json::Value) -> Result<(), RequiresError> {
        Ok(())
    }

    async fn open(&self, guest: GuestFiles, heph: HephEnd) -> anyhow::Result<GuestEnd> {
        let library = guest.assets().next().context("its library")?;
        let library = plugin_link_native::load(library.root())?;
        let root = pass_heph_on(heph.root);
        match library.connect(&heph.hello, root, encode_error) {
            Ok(Connected { hello, .. }) if guest.name() == "refuses" => {
                let own = Hello::decode(&hello).map_err(|why| anyhow!("{why}"))?;
                let refusal = "not this heph".to_owned();
                let hello = Hello { refusal, ..own }.encode();
                Ok(GuestEnd::new(hello, None))
            }
            Ok(Connected { connection, hello }) => {
                let peer = connection.peer();
                let open = Arc::new(Mutex::new(Some(connection)));
                let mut all = OPEN.lock().unwrap_or_else(PoisonError::into_inner);
                all.insert(guest.name().to_owned(), Arc::downgrade(&open));
                let root = pass_guest_on(peer, open);
                Ok(GuestEnd::new(hello.to_vec(), Some(root)))
            }
            Err(ConnectError::Refused { hello }) => Ok(GuestEnd::new(hello.to_vec(), None)),
            Err(broken) => Err(broken.into()),
        }
    }
}

struct Hosting;

impl Exported for Hosting {
    const DEF: PluginDef = PluginDef::new(|_| Ok(Plugin::new().relay(Arc::new(PassesOn))));
    const SOFTWARE: &'static str = "hosting 1.2.3";
}

/// The library that cargo built from `fixture/plugin.rs`.
fn library() -> PathBuf {
    plugin_runtime::built::example("plugin-runtime", "host_fixture").expect("the library")
}

/// The assets of one plugin: the library is the only one. This is dropped together with heph's root for
/// that plugin, and then sends the plugin's name.
struct Assets(&'static str, Sender<&'static str>);

impl HostAssets for Assets {
    fn asset(&self, name: &str) -> BoxFuture<'static, anyhow::Result<HostAssetTree>> {
        let tree = HostAssetTree {
            root: library(),
            is_file: true,
            files: vec![HostAssetFile {
                relpath: name.to_owned(),
                sha256: String::new(),
                executable: false,
            }],
        };
        Box::pin(async move { Ok(tree) })
    }
}

impl Drop for Assets {
    fn drop(&mut self) {
        let _nobody = self.1.send(self.0);
    }
}

/// heph's function `x.whose`, one for each plugin. It returns the name of the plugin that heph made it for.
struct Whose(&'static str);

#[async_trait]
impl PluginFn for Whose {
    async fn call(&self, _: &FnCallContext<'_>, _: FnArgs) -> anyhow::Result<FnOutcome> {
        Ok(Value::String(self.0.to_owned()).into())
    }
}

struct Heph {
    home: tempfile::TempDir,
    ended: Sender<&'static str>,
    /// Keeps the registries alive, because the plugins hold only weak references to them.
    functions: Mutex<Vec<Arc<FunctionRegistry>>>,
}

impl Heph {
    fn new() -> (Self, Receiver<&'static str>) {
        let (ended, ends) = channel();
        let heph = Self {
            home: tempfile::tempdir().expect("a home"),
            ended,
            functions: Mutex::default(),
        };
        (heph, ends)
    }

    fn load(&self, name: &'static str) -> Load {
        let signature = FnSignature::returning(ParamType::String);
        let whose = PluginFnDef::new("whose", signature, Arc::new(Whose(name)));
        let mut all = FunctionRegistry::default();
        all.insert("x", vec![whose]).expect("heph's function");
        let (all, functions) = (Arc::new(all), FunctionSlot::new());
        assert!(functions.seal(&all));
        self.functions.lock().expect("the functions").push(all);
        Load {
            name: name.to_owned(),
            version: None,
            manifest: None,
            options: Default::default(),
            workspace_root: "/workspace".into(),
            home: self.home.path().to_owned(),
            skip_dirs: Vec::new(),
            skip_globs: Vec::new(),
            functions,
            assets: Some(Arc::new(Assets(name, self.ended.clone()))),
            switches: Default::default(),
        }
    }

    fn host(&self) -> (RemoteHost, Loaded) {
        let loaded = linked::<Library<Hosting>>(&self.load("hosting"), Handle::current());
        let mut loaded = loaded.expect("the host");
        (loaded.hosts.remove(0), loaded)
    }

    fn guest(&self, host: &RemoteHost, name: &'static str) -> anyhow::Result<Loaded> {
        let path = PluginPath::parse("library").map_err(|why| anyhow!("{why}"))?;
        let kind = ComponentKind::Functions;
        let entries = [HostedEntry { kind, path }];
        host.guest(&self.load(name), &json!(null), &entries, Handle::current())
    }
}

async fn called(plugin: &Loaded, name: &str, args: Vec<Value>) -> anyhow::Result<Value> {
    let mut functions = plugin.functions.iter();
    let function = functions.find(|it| it.name == name).expect("the function");
    let ctx = FnCallContext::new("a", Path::new("/workspace"));
    let args = FnArgs {
        positional: args,
        ..Default::default()
    };
    let outcome = function.func.call(&ctx, args).await;
    outcome.map(|outcome| outcome.value().clone())
}

/// Asks `plugin` to call `x.whose`. The answer names the plugin whose heph functions it reaches.
async fn whose(plugin: &Loaded) -> Value {
    let whose = ["x", "whose"].map(|it| Value::String(it.to_owned()));
    let whose = called(plugin, "relays", whose.into()).await;
    whose.expect("an answer")
}

fn text(text: &str) -> Value {
    Value::String(text.to_owned())
}

/// Every kind of component works through the relay. Of the features, only those that the relay carries are
/// on. The guest calls the heph functions that were made for it, not those of the host.
#[tokio::test(flavor = "multi_thread")]
async fn a_real_plugin_runs_behind_a_relay() {
    let (heph, ends) = Heph::new();
    let (host, own) = heph.host();
    assert_eq!(host.full_name(), "hosting.passes");
    assert_eq!(host.kinds(), ComponentKind::ALL);
    assert!(!host.answers_for_guests());

    let guest = heph.guest(&host, "guest").expect("a guest");
    let seven = called(&guest, "echoes", vec![Value::Int(7)]).await;
    assert_eq!(seven.expect("an answer"), Value::Int(7));
    assert_eq!(whose(&guest).await, text("guest"));
    assert!(guest.provider.is_some());

    let has = guest.connection.as_ref().expect("a connection");
    for (feature, carried) in [
        (heph::PLUGIN_ASSETS, true),
        (heph::RUN_ATTACHED, true),
        (heph::ARTIFACT_LOCAL_PATH, false),
    ] {
        let name = feature.name();
        assert_eq!(has.on.iter().any(|on| on == name), carried, "{name}");
        let off = has.off.iter().find(|off| off.name == name);
        let why = (!carried).then_some(&OffReason::Host);
        assert_eq!(off.map(|off| &off.reason), why, "{name}");
    }

    // The guest keeps its host, and ends before it.
    drop((host, own));
    assert_eq!(whose(&guest).await, text("guest"));
    drop(guest);
    let gone = tokio::task::spawn_blocking(move || [(); 2].map(|()| ends.recv().expect("an end")));
    assert_eq!(gone.await.expect("both"), ["guest", "hosting"]);
}

#[tokio::test(flavor = "multi_thread")]
async fn a_guest_that_is_gone_or_refuses_leaves_its_host_usable() {
    let (heph, _ends) = Heph::new();
    let (host, _own) = heph.host();
    let gone = heph.guest(&host, "gone").expect("a guest");
    let other = heph.guest(&host, "other").expect("a guest");
    let close = || {
        let open = OPEN.lock().expect("the guests").get("gone")?.upgrade()?;
        open.lock().expect("no panic").take()
    };
    drop(close().expect("it is open"));

    let why = called(&gone, "echoes", vec![Value::Int(7)]).await;
    let why = format!("{:#}", why.expect_err("it is gone"));
    let says = "the plugin's host cannot pass it on: the plugin connection is closed";
    assert!(why.contains(says), "{why}");
    let why = heph.guest(&host, "refuses").expect_err("it says no");
    let why = format!("{why:#}");
    assert!(why.contains("not this heph"), "{why}");

    assert_eq!(whose(&other).await, text("other"));
    let later = heph.guest(&host, "later").expect("another guest");
    assert_eq!(whose(&later).await, text("later"));
}
