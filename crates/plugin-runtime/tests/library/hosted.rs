//! Plugins that run on another one, their host. The host is `fixture/hosts.rs`.

use super::*;
use hcore::htvalue::signature::{FnSignature, ParamType};
use hmodel::plugin_path::PluginPath;
use hplugin::function::{
    FnArgs, FnCallContext, FnOutcome, FunctionRegistry, FunctionSlot, PluginFn, PluginFnDef,
};
use plugin_runtime::assets::{HostAssetFile, HostAssetTree, HostAssets};
use plugin_runtime::components::host::RemoteHost;
use plugin_runtime::host::HostedEntry;
use plugin_runtime::parts::ComponentKind;
use plugin_sdk::host::RequiresError;
use serde_json::json;
use tempfile::TempDir;

/// The names of the plugins whose root of heph's has gone, in this order.
type Gone = Arc<Mutex<Vec<String>>>;

/// The files of one plugin: `code`, which says how it starts. They go with heph's root for the plugin,
/// which goes as the plugin's connection is closed or its host ends the reference.
struct Of {
    name: String,
    dir: TempDir,
    gone: Gone,
}

impl HostAssets for Of {
    fn asset(&self, _: &str) -> BoxFuture<'static, anyhow::Result<HostAssetTree>> {
        let tree = HostAssetTree {
            root: self.dir.path().to_owned(),
            is_file: false,
            files: vec![HostAssetFile {
                relpath: "code".to_owned(),
                sha256: String::new(),
                executable: false,
            }],
        };
        Box::pin(async move { Ok(tree) })
    }
}

impl Drop for Of {
    fn drop(&mut self) {
        let mut gone = self.gone.lock().expect("the names");
        gone.push(self.name.clone());
    }
}

/// heph's function `x.whose`, for one plugin: its name.
struct Whose(String);

#[async_trait::async_trait]
impl PluginFn for Whose {
    async fn call(&self, _: &FnCallContext<'_>, _: FnArgs) -> anyhow::Result<FnOutcome> {
        Ok(Value::String(self.0.clone()).into())
    }
}

/// The plugin `name`, whose `x.whose` says so. The registry has to be kept for that.
fn known_as(name: &str, code: &str, gone: &Gone) -> (Load, Arc<FunctionRegistry>) {
    let dir = tempfile::tempdir().expect("a directory");
    std::fs::write(dir.path().join("code"), code).expect("an asset");
    let slot = FunctionSlot::new();
    let whose = PluginFnDef {
        name: "whose".to_owned(),
        signature: FnSignature {
            positional: Vec::new(),
            named: Vec::new(),
            variadic: None,
            returns: ParamType::String,
        },
        doc: String::new(),
        func: Arc::new(Whose(name.to_owned())),
    };
    let mut all = FunctionRegistry::default();
    all.insert("x", vec![whose]).expect("heph's function");
    let all = Arc::new(all);
    assert!(slot.seal(&all));
    let load = Load {
        functions: slot,
        version: Some("1.2.3".to_owned()),
        ..given(name, dir.path())
    };
    let assets = Of {
        name: name.to_owned(),
        dir,
        gone: gone.clone(),
    };
    let assets = Some(Arc::new(assets) as _);
    (Load { assets, ..load }, all)
}

/// A plugin, and what its calls of heph find.
type Known = (Loaded, Arc<FunctionRegistry>);

/// The fixture as a host, and the rest of what it has.
fn hosts(gone: &Gone) -> (RemoteHost, Known) {
    let (given, all) = known_as("hosts", "", gone);
    let mut loaded = load(&library(), &given, Handle::current()).expect("the host");
    (loaded.hosts.remove(0), (loaded, all))
}

fn entries() -> Vec<HostedEntry> {
    let path = PluginPath::parse("src/code").expect("a path");
    let kind = ComponentKind::Providers;
    vec![HostedEntry { kind, path }]
}

fn started(host: &RemoteHost, name: &str, code: &str, gone: &Gone) -> anyhow::Result<Known> {
    let (load, all) = known_as(name, code, gone);
    let loaded = host.guest(&load, &json!(1), &entries(), Handle::current())?;
    Ok((loaded, all))
}

fn guest(host: &RemoteHost, name: &str, gone: &Gone) -> Known {
    started(host, name, "runs", gone).expect("a guest")
}

fn provider_of((loaded, _): &Known) -> &RemoteProvider {
    loaded.provider.as_ref().expect("a provider")
}

async fn called((loaded, _): &Known, name: &str, args: Vec<Value>) -> Value {
    let mut functions = loaded.functions.iter();
    let function = functions.find(|it| it.name == name).expect("the function");
    let ctx = FnCallContext {
        pkg: "a",
        root: Path::new("/workspace"),
    };
    let args = FnArgs {
        positional: args,
        ..Default::default()
    };
    let outcome = function.func.call(&ctx, args).await;
    outcome.expect("an answer").value().clone()
}

/// Whose functions of heph's the plugin calls.
async fn whose(plugin: &Known) -> Value {
    let whose = ["x", "whose"].map(|it| Value::String(it.to_owned()));
    called(plugin, "relays", whose.into()).await
}

fn text(text: &str) -> Value {
    Value::String(text.to_owned())
}

async fn until_gone(gone: &Gone, names: &[&str]) {
    let all = async {
        while gone.lock().expect("the names").len() < names.len() {
            tokio::time::sleep(Duration::from_millis(1)).await;
        }
    };
    let all = tokio::time::timeout(LONG, all).await;
    let gone = gone.lock().expect("the names").clone();
    assert!(all.is_ok(), "{gone:?}");
    assert_eq!(gone, names);
}

#[tokio::test(flavor = "multi_thread")]
async fn a_guest_is_created_and_its_function_answers() {
    let gone = Gone::default();
    let (host, _own) = hosts(&gone);
    assert_eq!((host.name(), host.full_name()), ("here", "hosts.here"));
    let kinds = [ComponentKind::Providers, ComponentKind::Functions];
    assert_eq!(host.kinds(), kinds);
    let guest = guest(&host, "guest", &gone);
    let seven = called(&guest, "echoes", vec![Value::Int(7)]).await;
    assert_eq!(seven, Value::Int(7));
    let found = get(provider_of(&guest), "//a:thread").await;
    let found = found.expect("a target");
    assert_eq!(says(&found), Some("heph-plugin-worker"));
}

/// What the author's host says of a guest that it cannot run is in the error, and nothing of the guest
/// is left. The host goes on.
#[tokio::test(flavor = "multi_thread")]
async fn a_guest_that_its_host_or_its_create_refuses_is_not_loaded() {
    let gone = Gone::default();
    let (host, own) = hosts(&gone);
    let why = started(&host, "guest", "fails", &gone).expect_err("its code");
    let why = format!("{why:#}");
    assert_eq!(why, "starting the plugin \"guest\": no such code");
    until_gone(&gone, &["guest"]).await;

    let why = started(&host, "other", "panics", &gone).expect_err("its code");
    let why = format!("{why:#}");
    let says = "starting the plugin \"other\": plugin `hosts` panicked in host `hosts.here` during \
                start(other): a panic in start";
    assert!(why.starts_with(says), "{why}");
    until_gone(&gone, &["guest", "other"]).await;
    assert_eq!(whose(&own).await, text("hosts"));
}

/// A host that panics is what is broken, and not the plugin that it was asked about.
#[tokio::test(flavor = "multi_thread")]
async fn a_host_says_what_it_can_run() {
    let (host, _own) = hosts(&Gone::default());
    let check = |requires| host.check_requires("guest", &requires);
    check(json!(1)).expect("it fits");
    let typed = |requires| check(requires).expect_err("no").downcast::<RequiresError>();
    assert_eq!(
        typed(json!(2)).expect("typed"),
        RequiresError::Unmet("requires level 2; this host has 1".to_owned())
    );
    assert_eq!(
        typed(json!({"level": 1})).expect("typed"),
        RequiresError::Misshapen("host.requires must be a number".to_owned())
    );
    let why = check(json!(99)).expect_err("a panic").to_string();
    assert!(why.starts_with("plugin \"hosts\" 1.2.3"), "{why}");
    assert!(why.contains("a panic in check_requires"), "{why}");
}

/// What each asks heph for, and the processes that it starts, go to its own root of heph's.
#[tokio::test(flavor = "multi_thread")]
async fn a_guest_and_its_host_have_each_their_own_heph() {
    init_with_sink(Box::new(Supervisor));
    let gone = Gone::default();
    let (host, own) = hosts(&gone);
    let guest = guest(&host, "guest", &gone);
    assert_eq!(whose(&own).await, text("hosts"));
    assert_eq!(whose(&guest).await, text("guest"));

    let dir = tempfile::tempdir().expect("a directory");
    let by_host = Left::by(provider_of(&own), "leaves", &dir.path().join("hosts")).await;
    let by_guest = Left::by(provider_of(&guest), "leaves", &dir.path().join("guest")).await;
    drop(guest);
    by_guest.ends().await;
    by_host.lives().await;
    drop((host, own));
    by_host.ends().await;
}

/// Everything that heph has of the host goes first. The host's connection is closed with the last thing
/// of the guest, and after the guest has ended.
#[tokio::test(flavor = "multi_thread")]
async fn a_host_is_there_for_as_long_as_its_guest() {
    let gone = Gone::default();
    let (host, own) = hosts(&gone);
    let guest = guest(&host, "guest", &gone);
    drop((host, own));
    // The guest still answers after it, and the host can't have gone before that.
    assert_eq!(whose(&guest).await, text("guest"));
    until_gone(&gone, &[]).await;
    drop(guest);
    until_gone(&gone, &["guest", "hosts"]).await;
}

/// Two are opened at the same time, and work at the same time. One of them goes, with what it has started,
/// while the other is at work.
#[tokio::test(flavor = "multi_thread")]
async fn two_guests_at_once_are_kept_apart() {
    init_with_sink(Box::new(Supervisor));
    let gone = Gone::default();
    let (host, own) = hosts(&gone);
    let on = Handle::current();
    let open = |name: &'static str| {
        let _on = on.enter();
        guest(&host, name, &gone)
    };
    let (one, two) = tokio::task::block_in_place(|| {
        std::thread::scope(|scope| {
            let one = scope.spawn(|| open("one"));
            let two = scope.spawn(|| open("two"));
            (one.join().expect("one"), two.join().expect("two"))
        })
    });
    let asks = async |plugin: &Known, name: &str| {
        for _ in 0..200 {
            assert_eq!(whose(plugin).await, text(name));
        }
    };
    futures::join!(asks(&one, "one"), asks(&two, "two"), asks(&own, "hosts"));

    let dir = tempfile::tempdir().expect("a directory");
    let by = async |plugin: &Known, name: &str| {
        Left::by(provider_of(plugin), "leaves", &dir.path().join(name)).await
    };
    let (by_one, by_two) = (by(&one, "one").await, by(&two, "two").await);
    futures::join!(asks(&two, "two"), async { drop(one) });
    until_gone(&gone, &["one"]).await;
    by_one.ends().await;
    by_two.lives().await;

    // Another of the same name, on the host that has run one before.
    let again = guest(&host, "one", &gone);
    assert_eq!(whose(&again).await, text("one"));
    drop((again, host, own));
    by_two.lives().await;
    drop(two);
    by_two.ends().await;
    until_gone(&gone, &["one", "one", "two", "hosts"]).await;
}
