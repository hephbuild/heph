//! Tests the guests of a host that is linked into this process and goes through the protocol: when they
//! end, which features heph holds back from them, and a host that breaks the protocol.
//!
//! This is a separate test binary, because a plugin that is linked in shares heph's statics.

use hcore::events::BuildEvent;
use hcore::htvalue::signature::{FnSignature, ParamType};
use hmodel::plugin_path::PluginPath;
use hplugin::function::{FnArgs, FnCallContext, FnOutcome, FunctionSlot, PluginFn, PluginFnDef};
use plugin_abi::agree::{OffReason, PluginId, Refused, Switch, Switches};
use plugin_abi::limits::DIGEST_BYTES;
use plugin_abi::link::{self, Link, PortFns};
use plugin_abi::protocol::ops::{hook, host, plugin};
use plugin_abi::protocol::pb::{build_event::Kind, target_end::outcome::Kind as Outcome};
use plugin_abi::protocol::{PluginProtocol, heph_hello, pb, plugin_hello};
use plugin_abi::session::{self, Cx, Limits, Own, Refs, Remote};
use plugin_runtime::assets::{HostAssetFile, HostAssetTree, HostAssets};
use plugin_runtime::components::host::RemoteHost;
use plugin_runtime::host::{HostedEntry, HostedSource, PluginHost};
use plugin_runtime::load::{Load, Loaded, linked};
use plugin_runtime::parts::{ComponentKind, PluginInit};
use plugin_sdk::host::{Adapter, AdapterInfo, Components, Guest, RequiresError};
use plugin_sdk::{BoxFuture, Exported, Library, Plugin, PluginDef, async_trait};
use serde_json::json;
use std::path::Path;
use std::sync::{Arc, Mutex};
use std::time::Duration;
use tokio::runtime::Handle;

const LONG: Duration = Duration::from_secs(30);

/// The parts of the tests' plugins that have ended, in order, each as `<test> <what>`.
static ENDED: Mutex<Vec<String>> = Mutex::new(Vec::new());

/// Adds its text to [`ENDED`] when it is dropped.
struct Ends(String);

impl Drop for Ends {
    fn drop(&mut self) {
        ENDED.lock().expect("the names").push(self.0.clone());
    }
}

/// What has ended of `test`.
fn ended(test: &str) -> Vec<String> {
    let all = ENDED.lock().expect("the names");
    let of_it = all.iter().filter_map(|it| it.strip_prefix(test));
    of_it.map(|it| it.trim_start().to_owned()).collect()
}

async fn until_ended(test: &str, count: usize) -> Vec<String> {
    let all = async {
        while ended(test).len() < count {
            tokio::time::sleep(Duration::from_millis(1)).await;
        }
    };
    let all = tokio::time::timeout(LONG, all).await;
    assert!(all.is_ok(), "{test}: {:?}", ended(test));
    ended(test)
}

/// A host whose guests have the functions `a` and `b`, which never answer. It holds the test's name.
struct Here(String);

impl Adapter for Here {
    fn info(&self) -> AdapterInfo {
        let kinds = [ComponentKind::Functions];
        AdapterInfo::new("here", &kinds, "nothing")
    }

    fn check_requires(&self, _: &str, _: &serde_json::Value) -> Result<(), RequiresError> {
        Ok(())
    }

    fn start(&self, _: Guest) -> anyhow::Result<Components> {
        let test = &self.0;
        let mut made = Components::default();
        for name in ["a", "b"] {
            let hangs = Hangs(test.clone(), Ends(format!("{test} {name}")));
            let signature = FnSignature::returning(ParamType::String);
            let function = PluginFnDef::new(name, signature, Arc::new(hangs));
            made.functions.push(function);
        }
        Ok(made)
    }
}

struct Hangs(
    String,
    #[expect(dead_code, reason = "it says when it goes")] Ends,
);

#[async_trait]
impl PluginFn for Hangs {
    async fn call(&self, _: &FnCallContext<'_>, _: FnArgs) -> anyhow::Result<FnOutcome> {
        let _call = Ends(format!("{} call", self.0));
        drop(Ends(format!("{} called", self.0)));
        std::future::pending().await
    }
}

struct Hosting;

impl Exported for Hosting {
    const DEF: PluginDef = PluginDef::new(|cx| {
        let host = Here(cx.name.to_string());
        Ok(Plugin::new().adapter(Arc::new(host)))
    });
    const SOFTWARE: &'static str = "hosting 1.2.3";
}

/// The one file of a plugin. It is dropped with heph's root object for the plugin, which is dropped when
/// the plugin's connection is closed or when its host ends the reference. So its drop shows the order in
/// which heph ends plugins. The `Drop`s of a plugin author's types show no order, because they run on
/// threads of their own.
struct Code(#[expect(dead_code, reason = "it says when it goes")] Ends);

impl HostAssets for Code {
    fn asset(&self, name: &str) -> BoxFuture<'static, anyhow::Result<HostAssetTree>> {
        let tree = HostAssetTree {
            root: std::env::current_exe().expect("a file"),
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

/// The plugin `name` of `test`.
fn load(test: &str, name: &str, home: &Path) -> Load {
    Load {
        name: name.to_owned(),
        version: None,
        manifest: None,
        options: Default::default(),
        workspace_root: "/workspace".into(),
        home: home.to_owned(),
        skip_dirs: Vec::new(),
        skip_globs: Vec::new(),
        functions: Default::default(),
        assets: Some(Arc::new(Code(Ends(format!("{test} root of {name}"))))),
        switches: Default::default(),
    }
}

fn entries() -> Vec<HostedEntry> {
    let path = PluginPath::parse("code").expect("a path");
    let kind = ComponentKind::Functions;
    vec![HostedEntry { kind, path }]
}

/// The host, the rest of what heph has of its plugin, and a guest of the host. The plugin is named after
/// the test.
fn started(test: &str, home: &Path) -> (RemoteHost, Loaded, Loaded) {
    let own = linked::<Library<Hosting>>(&load(test, test, home), Handle::current());
    let mut own = own.expect("the host's plugin");
    let host = own.hosts.remove(0);
    let load = load(test, "guest", home);
    let guest = host.guest(&load, &json!(1), &entries(), Handle::current());
    (host, own, guest.expect("a guest"))
}

/// All orders of `count` things.
fn orders(count: usize) -> Vec<Vec<usize>> {
    let Some(last) = count.checked_sub(1) else {
        return vec![Vec::new()];
    };
    let shorter = orders(last);
    let all = shorter.iter().flat_map(|order| {
        (0..count).map(move |at| {
            let mut order = order.clone();
            order.insert(at, last);
            order
        })
    });
    all.collect()
}

/// In whatever order heph drops its parts, the host ends after its guest.
#[tokio::test(flavor = "multi_thread")]
async fn guests_end_before_their_host() {
    let home = tempfile::tempdir().expect("a home");
    let orders = orders(5);
    assert_eq!(orders.len(), 120);
    for (at, order) in orders.into_iter().enumerate() {
        let test = format!("order_{at}_");
        let (host, own, mut guest) = started(&test, home.path());
        let mut functions = std::mem::take(&mut guest.functions).into_iter();
        let mut held: [Option<Box<dyn std::any::Any + Send>>; 5] = [
            Some(Box::new(host)),
            Some(Box::new(own)),
            Some(Box::new(functions.next().expect("a"))),
            Some(Box::new(functions.next().expect("b"))),
            Some(Box::new(guest)),
        ];
        for which in &order {
            drop(held[*which].take().expect("dropped once"));
        }
        let ended = until_ended(&test, 4).await;
        assert_eq!(
            roots(&ended),
            ["root of guest", &format!("root of {test}")],
            "{order:?}"
        );
        assert!(["a", "b"].iter().all(|it| ended.iter().any(|e| e == it)));
    }
}

fn roots(ended: &[String]) -> Vec<&str> {
    let ended = ended.iter().map(String::as_str);
    ended.filter(|it| it.starts_with("root")).collect()
}

/// The engine is dropped while a call to the guest hangs. Neither the guest nor the host ends before the
/// call is given up. Then the guest ends first.
#[tokio::test(flavor = "multi_thread")]
async fn a_hung_call_holds_the_guest_and_its_host() {
    let home = tempfile::tempdir().expect("a home");
    let (host, own, mut guest) = started("hung", home.path());
    let function = guest.functions.remove(0).func;
    let call = tokio::spawn(async move {
        let root = Path::new("/workspace");
        let ctx = FnCallContext { pkg: "a", root };
        function.call(&ctx, FnArgs::default()).await.map(drop)
    });
    assert_eq!(until_ended("hung", 1).await, ["called"]);
    drop((host, own, guest));
    // Nothing holds the function `b` any more. The call still holds `a`.
    assert_eq!(until_ended("hung", 2).await, ["called", "b"]);
    assert!(!call.is_finished());
    call.abort();
    let all = until_ended("hung", 6).await;
    assert_eq!(roots(&all), ["root of guest", "root of hung"]);
    // heph does not wait for the call to stop. The function still outlives the call.
    let at = |what: &str| all.iter().position(|it| it == what).expect(what);
    assert!(at("call") < at("a"), "{all:?}");
}

/// A feature that `HEPH_PROTOCOL_WITHOUT` holds back from the host's plugin is also held back from its
/// guests, although both the host and the guest have it.
#[tokio::test(flavor = "multi_thread")]
async fn what_heph_holds_back_is_held_back_from_guests() {
    let instantiated = |without: Option<&str>| {
        let home = tempfile::tempdir().expect("a home");
        let full = heph_hello("heph").expect("heph's hello");
        let without = without.map(std::ffi::OsStr::new);
        let load = Load {
            switches: Switches::parse(None, without, &full).expect("a value"),
            ..load("switched", "switched", home.path())
        };
        let own = linked::<Library<Hosting>>(&load, Handle::current());
        let mut own = own.expect("the host's plugin");
        let source = source(Code(Ends("switched guest".to_owned())));
        let parts = own.hosts.remove(0).instantiate(&init(home.path()), source);
        parts.expect("a guest")
    };
    let feature = "run.attached";
    let of = |without| {
        let parts = instantiated(without);
        assert_eq!(parts.functions.len(), 2);
        let mut connections = parts.connections.into_iter();
        connections.next().expect("the guest's").1
    };
    let all = of(None);
    assert!(all.on.iter().any(|on| on == feature), "{:?}", all.on);
    let held_back = of(Some(feature));
    assert!(!held_back.on.iter().any(|on| on == feature));
    let off = held_back.off.iter().find(|off| off.name == feature);
    let reason = off.expect("it is off").reason;
    assert_eq!(reason, OffReason::Switch(Switch::Without));
}

/// A guest as the engine has it from its manifest.
fn source(code: Code) -> HostedSource {
    HostedSource {
        version: "1.2.3".to_owned(),
        requires: json!(1),
        tree: Arc::default(),
        entries: entries(),
        options: Default::default(),
        manifest: "plugin.json".to_owned(),
        assets: Arc::new(code),
    }
}

fn init(home: &Path) -> PluginInit {
    let walker = Arc::<hwalk::CachedWalker>::default();
    let fs = Arc::new(hwalk::codegen_index::RealFs::new(Arc::clone(&walker)));
    let index = hwalk::codegen_index::CodegenIndex::unopened(home, home, fs);
    PluginInit {
        name: "guest".to_owned(),
        root: home.to_owned(),
        home: hconfig::HomeDir::resolve(home, Some(&home.join("home"))).expect("a home"),
        skip_dirs: Vec::new(),
        skip_globs: Vec::new(),
        walker,
        codegen_index: Arc::new(index),
        runtime: Handle::current(),
        functions: FunctionSlot::new(),
        drivers: Arc::default(),
    }
}

/// A host written without the SDK, because the SDK breaks no rule. The name of the plugin that it is
/// asked about selects what is wrong with its answer.
struct Silent;

impl host::Host for Silent {
    type Abilities = ();

    async fn check_requires(
        &self,
        request: pb::CheckRequiresRequest,
        _: Cx,
    ) -> anyhow::Result<pb::CheckRequiresReply> {
        anyhow::ensure!(request.plugin.as_deref() != Some("fails"), "no such thing");
        Ok(pb::CheckRequiresReply::default())
    }

    async fn open(
        &self,
        request: pb::OpenRequest,
        mut refs: Refs,
        _: Cx,
    ) -> anyhow::Result<(pb::OpenReply, Refs)> {
        if let Some("older" | "first") = request.plugin.as_deref() {
            return connected(&request, refs.take(request.heph)?);
        }
        let root = match request.plugin.as_deref() {
            Some("rootless") => None,
            _ => Some(7),
        };
        let reply = pb::OpenReply {
            hello: Some(plugin_hello("guest 1", &[])?.encode()),
            root,
            ..Default::default()
        };
        Ok((reply, Refs::default()))
    }
}

/// A guest written without the SDK. `older` acts as if it was built without functions, and `first` as if
/// it was built with protocol number 1 only.
fn connected(request: &pb::OpenRequest, heph: Remote) -> anyhow::Result<(pb::OpenReply, Refs)> {
    let mut own = plugin_hello("guest 1", &[])?;
    if request.plugin.as_deref() == Some("first") {
        own.max = own.min;
        own.digests.truncate(DIGEST_BYTES);
    } else {
        own.provides.retain(|name| name != "function");
    }
    let theirs = request.hello.as_deref().unwrap_or_default();
    let (id, limits) = (PluginId::default(), Limits::default());
    let root = Arc::new(ByHand);
    let route = move |arrived: session::Arrived<'_>| plugin::route(&root, arrived);
    let answer = session::accept_guest::<PluginProtocol>(&own, &id, &limits, theirs, heph, route)?;
    let mut refs = Refs::default();
    let reply = pb::OpenReply {
        hello: Some(answer.hello),
        root: answer.root.map(|root| refs.push(Own::from(root))),
        ..Default::default()
    };
    Ok((reply, refs))
}

/// The logs of failed runs that the guest `first` was told of.
static TOLD: Mutex<Vec<pb::FailureLog>> = Mutex::new(Vec::new());

struct Hears;

impl hook::Hook for Hears {
    type Abilities = ();

    async fn events(&self, request: pb::EventsRequest, _: Cx) -> anyhow::Result<pb::EventsReply> {
        for event in request.events {
            if let Some(Kind::TargetEnd(end)) = event.kind
                && let Some(Outcome::Failed(failure)) = &end.outcome.kind
            {
                TOLD.lock().expect("the logs").push((*failure.log).clone());
            }
        }
        Ok(pb::EventsReply::default())
    }

    async fn close(&self, _: pb::CloseRequest, _: Cx) -> anyhow::Result<pb::CloseReply> {
        Ok(pb::CloseReply::default())
    }
}

/// The plugin that provides the host [`Silent`]. It is also the guests of [`connected`]: `older` has no
/// component, and `first` has a hook.
struct ByHand;

impl plugin::Plugin for ByHand {
    async fn create(
        &self,
        request: pb::CreateRequest,
        cx: Cx,
    ) -> anyhow::Result<(pb::CreateReply, Refs)> {
        let name = request.config.name.as_deref();
        let nameless = name == Some("nameless");
        let line = cx.line();
        let mut refs = Refs::default();
        if let Some("older" | "first") = name {
            let mut reply = pb::CreateReply {
                agreed: Some(line.agreed().into()),
                ..Default::default()
            };
            if name == Some("first") {
                let served = hook::Entry::new("hears", Hears).serve(&cx.terms().features);
                let own = line.serve_component(&hook::ABILITIES, &served.implements, served.route);
                reply.components.push(pb::Component {
                    name: Some(served.name),
                    object: Some(refs.push(own?)),
                    kind: Some(pb::HookDecl::default().into()),
                    ..Default::default()
                });
            }
            return Ok((reply, refs));
        }
        let served = host::Entry::new("silent", Silent).serve(&cx.terms().features);
        let own = line.serve_component(&host::ABILITIES, &served.implements, served.route)?;
        let answers = name == Some("adapts");
        let some = pb::host_decl::KindList {
            names: vec!["function".to_owned()],
            ..Default::default()
        };
        let decl = pb::HostDecl {
            runs: Some(match answers {
                true => some.into(),
                false => pb::host_decl::EveryKind::default().into(),
            }),
            answers_for_guests: Some(answers),
            ..Default::default()
        };
        let component = pb::Component {
            name: (!nameless).then_some(served.name),
            object: Some(refs.push(own)),
            kind: Some(decl.into()),
            ..Default::default()
        };
        let reply = pb::CreateReply {
            agreed: Some(line.agreed().into()),
            components: vec![component],
            ..Default::default()
        };
        Ok((reply, refs))
    }

    fn set_log_filter(&self, _: pb::SetLogFilterRequest, _: Cx) {}
}

impl link::Plugin for ByHand {
    fn accept(theirs: &[u8], _: Link, functions: PortFns) -> link::Answer {
        let own = plugin_hello("by_hand 1", &[]).expect("a hello");
        let id = PluginId {
            name: "by_hand 1".to_owned(),
            ..PluginId::default()
        };
        let root = Arc::new(Self);
        let route = move |arrived: session::Arrived<'_>| plugin::route(&root, arrived);
        let limits = Limits::default();
        session::accept::<PluginProtocol>(&own, &id, &limits, theirs, functions, route)
    }

    fn refuse(why: &str) -> Vec<u8> {
        session::refuse(&plugin_hello("by_hand 1", &[]).expect("a hello"), why)
    }

    fn error(text: &str) -> Vec<u8> {
        session::encode_error::<PluginProtocol>(text)
    }
}

/// The error blames the host, not the plugin that asks for it.
#[tokio::test(flavor = "multi_thread")]
async fn a_check_requires_without_an_answer_blames_the_host() {
    let home = tempfile::tempdir().expect("a home");
    let (host, _own) = by_hand("by_hand", home.path()).expect("a plugin");
    for (plugin, says) in [
        (
            "greet",
            "the reply of host.check_requires: CheckRequiresReply.answer is not set to anything",
        ),
        ("fails", "no such thing"),
    ] {
        let why = host.check_requires(plugin, &json!(1));
        let why = why.expect_err("it says nothing");
        assert!(why.is::<Refused>(), "{why:#}");
        let what = format!("whether it can run the plugin {plugin:?}");
        assert_eq!(format!("{why:#}"), broken(&what, says));
    }
}

/// The host of the plugin [`ByHand`], known as `name`, and the rest of that plugin.
fn by_hand(name: &str, home: &Path) -> anyhow::Result<(RemoteHost, Loaded)> {
    let load = load("by_hand", name, home);
    let own = linked::<ByHand>(&load, Handle::current());
    own.map(|mut own| (own.hosts.remove(0), own))
}

/// When the engine is closed, the rest of the plugin is dropped, but something may still hold the host.
#[tokio::test(flavor = "multi_thread")]
async fn a_host_does_not_keep_its_plugins_processes() {
    let home = tempfile::tempdir().expect("a home");
    let (host, own, guest) = started("closed", home.path());
    drop(own);
    let load = load("closed", "second", home.path());
    let open = || host.guest(&load, &json!(1), &entries(), Handle::current());
    drop(open().expect("the first guest keeps them"));
    drop(guest);
    let why = open().map(drop).expect_err("they have ended");
    let says = "host \"closed.here\" of plugin \"closed\" has ended";
    assert_eq!(format!("{why:#}"), says);
}

/// The error that refuses the host's plugin because the host did not say `what`.
fn broken(what: &str, why: &str) -> String {
    format!(
        "plugin \"by_hand\" is not a usable heph plugin: its host \"silent\" did not say {what}: \
         {why}. Use another release of \"by_hand\", or report this to its author. If you build it \
         yourself, correct it and rebuild it."
    )
}

/// The error does not blame a guest when its host gives an unusable answer.
#[tokio::test(flavor = "multi_thread")]
async fn an_open_without_a_root_blames_the_host() {
    let home = tempfile::tempdir().expect("a home");
    let (host, _own) = by_hand("by_hand", home.path()).expect("a plugin");
    let missing = "OpenReply.root is missing, and the plugin's hello refuses nothing";
    let unsent = "the reply of host.open: OpenReply.root names the reference 7, which there is not";
    for (guest, says) in [
        (
            "rootless",
            broken("who the plugin \"rootless\" is", missing),
        ),
        ("misrooted", unsent.to_owned()),
    ] {
        let load = load("by_hand", guest, home.path());
        let opened = host.guest(&load, &json!(1), &entries(), Handle::current());
        let why = format!("{:#}", opened.map(drop).expect_err(guest));
        let before = format!(
            "plugin {guest:?} (on host \"by_hand.silent\" of plugin \"by_hand\"): the host could \
             not start it: "
        );
        assert_eq!(why, before + &says);
    }
}

/// A guest lacks a kind that its manifest lists. If the host makes the guests' components, a newer guest
/// would not help, so the error asks for a newer host.
#[tokio::test(flavor = "multi_thread")]
async fn an_adapters_guest_asks_for_a_newer_host() {
    let home = tempfile::tempdir().expect("a home");
    for (name, who, newer) in [
        (
            "adapts",
            "host \"adapts.silent\" of plugin \"adapts\"",
            "plugin \"adapts\"",
        ),
        ("relays", "the plugin", "the plugin"),
    ] {
        let (host, _own) = by_hand(name, home.path()).expect("a plugin");
        assert_eq!(host.answers_for_guests(), name == "adapts");
        let source = source(Code(Ends(format!("by_hand {name}"))));
        let init = PluginInit {
            name: "older".to_owned(),
            ..init(home.path())
        };
        let parts = host.instantiate(&init, source).expect("a guest");
        let [(kind, why)] = &parts.left_out[..] else {
            panic!("one kind: {:?}", parts.left_out);
        };
        assert_eq!(*kind, ComponentKind::Functions);
        let lacks = format!("{who} was built without `function`: ");
        assert!(why.starts_with(&lacks), "{why}");
        let help = format!("; install a newer release of {newer}");
        assert!(why.ends_with(&help), "{why}");
    }
}

/// The host speaks the newest protocol number and the guest speaks number 1. The guest is told of a
/// failed run's log only what number 1 has, so without the id.
#[tokio::test(flavor = "multi_thread")]
async fn an_adapters_guest_of_number_1_hears_what_that_has() {
    let home = tempfile::tempdir().expect("a home");
    let (host, own) = by_hand("adapts", home.path()).expect("a plugin");
    let picked = |it: &Loaded| it.connection.as_ref().expect("it").spoken.picked;
    let failed: BuildEvent = serde_json::from_value(json!({"at_unix_ms": 1, "kind": {
        "type": "ResultEnd", "addr": "//a:t", "error": "m", "failure": {
            "diagnostic": {"stage": "run", "message": "m"},
            "log": {"path": "log.txt", "fill_id": "mine"},
        },
    }}))
    .expect("an event");
    let mut entries = entries();
    entries[0].kind = ComponentKind::Hooks;
    let load = load("by_hand", "first", home.path());
    let guest = host.guest(&load, &json!(1), &entries, Handle::current());
    let guest = guest.expect("a guest");
    let newest = heph_hello("heph").expect("heph's hello").max;
    assert_eq!((picked(&own), picked(&guest)), (newest, 1));
    let (_, hook) = guest.hooks.first().expect("its hook");
    hook.on_event(&failed);
    let drained = tokio::time::timeout(LONG, hook.drain()).await;
    drained.expect("it is drained");
    let log = pb::FailureLog {
        path: Some("log.txt".to_owned()),
        ..Default::default()
    };
    assert_eq!(*TOLD.lock().expect("the logs"), [log]);
}

/// No manifest could name such a host.
#[tokio::test(flavor = "multi_thread")]
async fn a_host_without_a_name_refuses_its_plugin() {
    let home = tempfile::tempdir().expect("a home");
    let why = by_hand("nameless", home.path()).expect_err("no name");
    assert!(why.is::<Refused>(), "{why:#}");
    let why = format!("{why:#}");
    let says = "plugin \"nameless\" is not a usable heph plugin: a host has no name";
    assert!(why.starts_with(says), "{why}");
}
