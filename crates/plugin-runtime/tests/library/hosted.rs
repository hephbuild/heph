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

/// The names of the plugins whose heph root has been dropped, in that order.
pub(super) type Gone = Arc<Mutex<Vec<String>>>;

/// The files of one plugin: `code`, which says how it starts. They are dropped with heph's root for the
/// plugin. That happens when the plugin's connection is closed, or when its host drops the reference.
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

/// heph's function `x.whose` for one plugin. It returns the plugin's name.
struct Whose(String);

#[async_trait::async_trait]
impl PluginFn for Whose {
    async fn call(&self, _: &FnCallContext<'_>, _: FnArgs) -> anyhow::Result<FnOutcome> {
        Ok(Value::String(self.0.clone()).into())
    }
}

/// What to load the plugin `name` with. Its `x.whose` returns `name` for as long as the caller keeps the
/// registry.
pub(super) fn known_as(name: &str, code: &str, gone: &Gone) -> (Load, Arc<FunctionRegistry>) {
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

/// A plugin, and the functions that its calls to heph find.
pub(super) type Known = (Loaded, Arc<FunctionRegistry>);

/// The fixture's host, and the plugin that it comes from.
pub(super) fn hosts(gone: &Gone) -> (RemoteHost, Known) {
    let (given, all) = known_as("hosts", "", gone);
    let mut loaded = load(&library(), &given, Handle::current()).expect("the host");
    (loaded.hosts.remove(0), (loaded, all))
}

pub(super) fn entries() -> Vec<HostedEntry> {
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

pub(super) fn provider_of((loaded, _): &Known) -> &RemoteProvider {
    loaded.provider.as_ref().expect("a provider")
}

pub(super) async fn called((loaded, _): &Known, name: &str, args: Vec<Value>) -> Value {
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

/// The name of the plugin whose heph answers when `plugin` calls a function.
pub(super) async fn whose(plugin: &Known) -> Value {
    let whose = ["x", "whose"].map(|it| Value::String(it.to_owned()));
    called(plugin, "relays", whose.into()).await
}

pub(super) fn text(text: &str) -> Value {
    Value::String(text.to_owned())
}

pub(super) async fn until_gone(gone: &Gone, names: &[&str]) {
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
    let kinds = host.kinds();
    for kind in [
        ComponentKind::Providers,
        ComponentKind::Functions,
        ComponentKind::Hooks,
    ] {
        assert!(kinds.contains(&kind), "{kind}");
    }
    assert_eq!(kinds.len(), 3);
    let guest = guest(&host, "guest", &gone);
    let seven = called(&guest, "echoes", vec![Value::Int(7)]).await;
    assert_eq!(seven, Value::Int(7));
    let found = get(provider_of(&guest), "//a:thread").await;
    let found = found.expect("a target");
    assert_eq!(says(&found), Some("heph-plugin-worker"));
}

/// The error has what the author's host says of a guest that it cannot run. Nothing of the guest is left,
/// and the host goes on.
#[tokio::test(flavor = "multi_thread")]
async fn a_guest_that_its_host_or_its_create_refuses_is_not_loaded() {
    init_with_sink(Box::new(Supervisor));
    let gone = Gone::default();
    let (host, own) = hosts(&gone);
    let why = started(&host, "guest", "fails", &gone).expect_err("its code");
    let why = format!("{why:#}");
    assert_eq!(why, "starting the plugin \"guest\": no such code");
    until_gone(&gone, &["guest"]).await;

    // A process that the guest had started by then ends too.
    let dir = tempfile::tempdir().expect("a directory");
    let left = dir.path().join("left");
    std::fs::write(&left, "").expect("a file");
    let code = format!("leaves {}", left.display());
    started(&host, "other", &code, &gone).expect_err("its code");
    until_gone(&gone, &["guest", "other"]).await;
    runs::until(&left, "ended").await;
    assert_eq!(whose(&own).await, text("hosts"));
}

/// The error says which method of the host panicked, and for which guest. It blames the plugin that provides
/// the host, and not the guest. A guest that already runs notices nothing, and new guests can still open.
#[tokio::test(flavor = "multi_thread")]
async fn a_panic_in_an_adapter_fails_the_guest() {
    let gone = Gone::default();
    let (host, own) = hosts(&gone);
    let before = guest(&host, "before", &gone);

    // Without a host there is no guest. The host above is of the same library.
    let why = loaded("host_panics_in_info").expect_err("no plugin");
    let why = format!("{why:#}");
    let says = "starting the plugin \"host_panics_in_info\": plugin `host_panics_in_info` panicked in \
                a host during info: a panic in its info";
    assert!(why.starts_with(says), "{why}");

    let why = host.check_requires("other", &json!(99));
    let why = why.expect_err("a panic").to_string();
    assert!(why.starts_with("plugin \"hosts\" 1.2.3"), "{why}");
    let says = "its host \"here\" did not say whether it can run the plugin \"other\": plugin `hosts` \
                panicked in host `hosts.here` during check_requires(other): a panic in check_requires";
    assert!(why.contains(says), "{why}");

    let why = started(&host, "other", "panics", &gone).expect_err("a panic");
    let why = format!("{why:#}");
    let says = "starting the plugin \"other\": plugin `hosts` panicked in host `hosts.here` during \
                start(other): a panic in start";
    assert!(why.starts_with(says), "{why}");
    until_gone(&gone, &["other"]).await;

    host.check_requires("after", &json!(1)).expect("it fits");
    let after = guest(&host, "after", &gone);
    for (plugin, name) in [(&before, "before"), (&after, "after"), (&own, "hosts")] {
        assert_eq!(whose(plugin).await, text(name));
    }
}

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
}

/// The calls of each, and the processes that each starts, go to its own heph root.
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

/// heph drops everything that it has of the host first. The host's connection still stays open until heph
/// drops the last component of the guest, and closes only after the guest has ended.
#[tokio::test(flavor = "multi_thread")]
async fn a_host_is_there_for_as_long_as_its_guest() {
    let gone = Gone::default();
    let (host, own) = hosts(&gone);
    let guest = guest(&host, "guest", &gone);
    let dir = tempfile::tempdir().expect("a directory");
    let stays = dir.path().join("stays");
    std::fs::write(&stays, "").expect("a file");
    let args = [("file".to_owned(), stays.display().to_string())];
    let mut staying = request("//a:a");
    staying.addr = Addr::new("a".into(), "stays".to_owned(), args.into());
    let token = StdCancellationToken::new();
    let staying = provider_of(&guest).get(staying, &token).await;
    staying.expect("a target");

    drop((host, own));
    // The guest still answers after the drop, so the host cannot have gone before that.
    assert_eq!(whose(&guest).await, text("guest"));
    until_gone(&gone, &[]).await;

    // One component of the guest is enough to keep the host.
    let (loaded, _all) = guest;
    let provider = only(loaded);
    get(&provider, "//a:thread").await.expect("a target");
    until_gone(&gone, &[]).await;
    assert_eq!(std::fs::read_to_string(&stays).expect("a file"), "");
    drop(provider);
    until_gone(&gone, &["guest", "hosts"]).await;
    runs::until(&stays, "gone").await;
}

/// A hook hears the end of the build after heph has dropped everything else. A process that the host's
/// plugin has started may run the guest, so heph keeps that process until the hook has ended.
#[tokio::test(flavor = "multi_thread")]
async fn a_guests_hook_holds_the_hosts_processes() {
    init_with_sink(Box::new(Supervisor));
    let gone = Gone::default();
    let (host, own) = hosts(&gone);
    let dir = tempfile::tempdir().expect("a directory");
    let file = dir.path().join("heard");
    std::fs::write(&file, "").expect("the hook's file");
    let (mut load, all) = known_as("guest", "runs", &gone);
    let path = file.to_str().expect("its path").to_owned();
    load.options.insert("file".to_owned(), path.into());
    let loaded = host.guest(&load, &json!(1), &entries(), Handle::current());
    drop(load);
    let mut guest = (loaded.expect("a guest"), all);

    let by_host = Left::by(provider_of(&own), "leaves", &dir.path().join("hosts")).await;
    let by_guest = Left::by(provider_of(&guest), "leaves", &dir.path().join("guest")).await;
    let (_, hook) = guest.0.hooks.remove(0);
    drop((guest, host, own));
    by_host.lives().await;
    by_guest.lives().await;
    until_gone(&gone, &[]).await;

    hook.on_close();
    let drained = tokio::time::timeout(LONG, hook.drain()).await;
    drained.expect("it is drained");
    by_guest.ends().await;
    by_host.ends().await;
    until_gone(&gone, &["guest", "hosts"]).await;
}

/// Two guests open at the same time, and work at the same time. One of them goes, with the processes that
/// it has started, while the other still works.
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

    // The host can run another guest with the name of one that is gone.
    let again = guest(&host, "one", &gone);
    assert_eq!(whose(&again).await, text("one"));
    drop((again, host, own));
    by_two.lives().await;
    drop(two);
    by_two.ends().await;
    until_gone(&gone, &["one", "one", "two", "hosts"]).await;
}
