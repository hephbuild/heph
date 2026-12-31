//! heph's side, and the tests: the same for every link. The module that includes this file has a
//! `side()` beside it, which says how to reach the plugin in `plugin.rs`.

use super::side;
use anyhow::Context as _;
use hcore::hmemoizer::nest;
use hplugin::diagnostic::{Diagnostic, Stage, find_diagnostic};
use hplugin::error::{CancelledError, Exit, ProcessFailed, is_cancelled, process_exit};
use pb::component::Kind;
use plugin_abi::agree::{Hello, OffReason, Offer, PluginId, Refused, Switches};
use plugin_abi::limits::DIGEST_BYTES;
use plugin_abi::link::{ConnectError, Connected, ErrorEncoder, Link, Object};
use plugin_abi::op::{Encoded, ReplyIn};
use plugin_abi::protocol::ops::{driver, executor, heph, plugin, provider};
use plugin_abi::protocol::{PluginProtocol, features, heph_hello, pb};
use plugin_abi::session::cancel::Reason;
use plugin_abi::session::{self, Cx, Handshake, Limits, Open, Own, Protocol, Refs, Session};
use std::future::Future;
use std::pin::pin;
use std::sync::{Arc, Mutex};
use std::task::{Context, Poll, Wake, Waker};
use std::thread::Thread;
use std::time::{Duration, Instant};

type Connect = dyn Fn(&[u8], Arc<dyn Object>, ErrorEncoder) -> Result<Connected, ConnectError>;

/// The plugin, over one link.
pub struct Side {
    pub link: Link,
    pub connect: Box<Connect>,
    /// How many objects and running calls the plugin has, on all of its connections.
    pub alive: Box<dyn Fn() -> u32>,
    /// What the plugin lives in, or what keeps other tests from being counted.
    pub _held: Box<dyn std::any::Any>,
}

struct Unpark(Thread);

impl Wake for Unpark {
    fn wake(self: Arc<Self>) {
        self.0.unpark();
    }
}

fn block_on<F: Future>(future: F) -> F::Output {
    let mut future = pin!(future);
    let waker = Waker::from(Arc::new(Unpark(std::thread::current())));
    loop {
        if let Poll::Ready(out) = future.as_mut().poll(&mut Context::from_waker(&waker)) {
            return out;
        }
        std::thread::park();
    }
}

/// What heph hears and what it still holds.
#[derive(Default)]
pub struct Heard {
    logs: Texts,
    deps: Texts,
    objects: Arc<()>,
}

type Texts = Mutex<Vec<String>>;

fn hear(heard: &Texts, text: Option<&str>) {
    let text = text.unwrap_or_default().to_owned();
    heard.lock().expect("the texts").push(text);
}

fn take(heard: &Texts) -> Vec<String> {
    std::mem::take(&mut *heard.lock().expect("the texts"))
}

impl Heard {
    fn alive(&self) -> usize {
        Arc::strong_count(&self.objects) - 1
    }
}

/// heph's root object.
struct Root {
    heard: Arc<Heard>,
    _alive: Arc<()>,
}

impl heph::Heph for Root {
    fn log(&self, request: pb::LogRequestView<'_>, _: Cx) {
        hear(&self.heard.logs, request.message);
    }

    async fn call_function(
        &self,
        _: pb::CallFunctionRequest,
        _: Cx,
    ) -> anyhow::Result<pb::CallFunctionReply> {
        anyhow::bail!("nobody calls it")
    }

    async fn asset(&self, _: pb::AssetRequest, _: Cx) -> anyhow::Result<pb::AssetReply> {
        let file = pb::asset_reply::File::default().with_path("/assets/tool");
        Ok(pb::AssetReply {
            asset: Some(file.into()),
            ..Default::default()
        })
    }

    fn track_process(&self, _: pb::TrackProcessRequest, _: Cx) {}

    fn untrack_process(&self, _: pb::UntrackProcessRequest, _: Cx) {}
}

/// What a provider gets to ask heph with, for one call.
struct Executor {
    heard: Arc<Heard>,
    _alive: Arc<()>,
}

impl executor::Executor for Executor {
    fn note_dep(
        &self,
        request: pb::NoteDepRequestView<'_>,
        cx: Cx,
    ) -> anyhow::Result<Encoded<pb::NoteDepReply>> {
        hear(&self.heard.deps, request.addr.name);
        Encoded::of(pb::NoteDepReplyView::default(), cx.terms())
    }

    #[expect(clippy::manual_async_fn, reason = "the request is not for the future")]
    fn result(
        self: Arc<Self>,
        _: pb::ResultRequestView<'_>,
        cx: Cx,
    ) -> impl Future<Output = anyhow::Result<(Encoded<pb::ResultReply>, Refs)>> + Send + 'static
    {
        async move {
            let artifact = pb::ArtifactInfoView {
                path: Some("/cache/artifact.tar"),
                ..Default::default()
            };
            let reply = pb::ResultReplyView {
                artifacts: vec![artifact].into(),
                ..Default::default()
            };
            Ok((Encoded::of(reply, cx.terms())?, Refs::default()))
        }
    }

    async fn query(&self, _: pb::QueryRequest, _: Cx) -> anyhow::Result<pb::QueryReply> {
        // The diagnostic crosses as text only. If it were typed, it would take precedence over the
        // exit.
        let failed = ProcessFailed::new("exit status: 7", Some(Exit::Code(7)));
        let shared = nest(anyhow::Error::new(failed));
        Err(shared.context(Diagnostic::new(Stage::Run, "heph's own")))
    }

    async fn states_under(
        &self,
        _: pb::StatesUnderRequest,
        _: Cx,
    ) -> anyhow::Result<pb::StatesUnderReply> {
        anyhow::bail!("nobody asks for states")
    }

    async fn states_at(&self, _: pb::StatesAtRequest, _: Cx) -> anyhow::Result<pb::StatesAtReply> {
        Err(nest(CancelledError.into()).context("reading the states"))
    }
}

fn full() -> Hello {
    heph_hello("heph 1.0").expect("a hello")
}

pub fn shake(side: &Side, heard: &Arc<Heard>) -> Result<Handshake, Refused> {
    shake_as(side, heard, &full())
}

/// The handshake of a heph whose hello is `full`.
fn shake_as(side: &Side, heard: &Arc<Heard>, full: &Hello) -> Result<Handshake, Refused> {
    let root = Arc::new(Root {
        heard: heard.clone(),
        _alive: heard.objects.clone(),
    });
    let id = PluginId {
        name: "fixture".to_owned(),
        ..PluginId::default()
    };
    let offer = Offer {
        full,
        features: features::ALL,
        switches: &Switches::default(),
        over: PluginProtocol::over(side.link),
    };
    let route = move |arrived: session::Arrived<'_>| heph::route(&root, arrived);
    let limits = Limits::default();
    let shaken =
        session::connect::<PluginProtocol, _, _>(&id, &offer, &limits, route, &side.connect);
    let refused = |why| anyhow::Error::from(why).downcast();
    shaken.map_err(|why| refused(why).expect("no host is there that could fail"))
}

fn request(agreed: [u8; 16]) -> pb::CreateRequest {
    let config = pb::CreateConfig::default().with_name("the fixture");
    pb::CreateRequest {
        agreed: Some(agreed.into()),
        config: config.into(),
        ..Default::default()
    }
}

/// The plugin's one provider and its one driver.
fn components(
    (reply, mut refs): ReplyIn<plugin::op::Create, Session>,
) -> anyhow::Result<(provider::Handle, driver::Handle)> {
    let [provider, driver] = <[_; 2]>::try_from(reply.components)
        .map_err(|all| anyhow::anyhow!("{} components", all.len()))?;
    anyhow::ensure!(
        matches!(provider.kind, Some(Kind::Provider(_))),
        "{:?} is no provider",
        provider.kind
    );
    anyhow::ensure!(
        matches!(driver.kind, Some(Kind::Driver(_))),
        "{:?} is no driver",
        driver.kind
    );
    let remote = refs.take(provider.object).context("the provider")?;
    let provider = remote.component(&provider::ABILITIES, &provider.implements)?;
    let remote = refs.take(driver.object).context("the driver")?;
    let driver = remote.component(&driver::ABILITIES, &driver.implements)?;
    Ok((provider::Handle::new(provider), driver::Handle::new(driver)))
}

/// A plugin that is ready for use, as heph holds it.
struct Ready {
    provider: provider::Handle,
    driver: driver::Handle,
    open: Open,
    heard: Arc<Heard>,
}

fn ready(side: &Side) -> Ready {
    let heard = Arc::new(Heard::default());
    let handshake = shake(side, &heard).expect("a handshake");
    let created = block_on(handshake.create::<plugin::op::Create, _>(request, components));
    let (open, (provider, driver)) = created.expect("a plugin");
    Ready {
        provider,
        driver,
        open,
        heard,
    }
}

impl Ready {
    fn executor(&self) -> Own {
        let executor = Arc::new(Executor {
            heard: self.heard.clone(),
            _alive: self.heard.objects.clone(),
        });
        let line = self.open.line();
        line.serve(move |arrived| executor::route(&executor, arrived))
    }

    fn get(&self, name: &str) -> session::Pending<provider::op::Get> {
        let mut refs = Refs::default();
        let addr = pb::Addr::default().with_package("a").with_name(name);
        let request = pb::GetRequest {
            executor: Some(refs.push(self.executor())),
            addr: addr.into(),
            ..Default::default()
        };
        self.provider.get(request, refs)
    }

    /// A call that has begun and waits to be cancelled.
    fn waits(&self) -> session::Pending<provider::op::Get> {
        let mut waits = self.get("waits");
        assert!(poll(&mut waits).is_pending());
        in_time(|| !self.heard.deps.lock().expect("the texts").is_empty());
        assert_eq!(take(&self.heard.deps), ["begun"]);
        waits
    }

    /// No call is left, and nothing that was made for one: the plugin has its root and its two
    /// components, and heph its root.
    #[track_caller]
    fn rests(&self, side: &Side) {
        assert_alive(side, &self.heard, (3, 1));
    }
}

/// Waits until `is_so` holds, or until a limit that is far longer than that takes. It does not say
/// which: the caller checks the state itself.
fn in_time(is_so: impl Fn() -> bool) {
    let start = Instant::now();
    while !is_so() && start.elapsed() < Duration::from_secs(60) {
        std::thread::sleep(Duration::from_millis(1));
    }
}

/// Checks how many objects and calls the plugin has, and how many heph has. Within one process the
/// counts are right at once. Over a pipe, a side learns that something ended only when it reads the
/// message that says so.
#[track_caller]
fn assert_alive(side: &Side, heard: &Heard, wanted: (u32, usize)) {
    let alive = || ((side.alive)(), heard.alive());
    if side.link == Link::Pipe {
        in_time(|| alive() == wanted);
    }
    assert_eq!(alive(), wanted);
}

fn poll<F: Future + Unpin>(future: &mut F) -> Poll<F::Output> {
    pin!(future).poll(&mut Context::from_waker(Waker::noop()))
}

fn texts<T: std::fmt::Debug>(answer: anyhow::Result<T>) -> Vec<String> {
    let error = answer.expect_err("an error");
    error.chain().map(ToString::to_string).collect()
}

/// Whether the target was found.
fn is_found(reply: &pb::GetReply) -> bool {
    let outcome = reply.outcome.as_ref().expect("an outcome");
    matches!(outcome, pb::get_reply::Outcome::Found(_))
}

#[test]
fn a_provider_answers() {
    let side = side();
    let ready = ready(&side);
    assert_eq!(take(&ready.heard.logs), ["created the fixture"]);
    ready.rests(&side);
    let reply = block_on(ready.get("needs-dep")).expect("an answer");
    let Some(pb::get_reply::Outcome::Found(found)) = reply.outcome else {
        panic!("{reply:?}");
    };
    let addr = &found.spec.addr;
    assert_eq!(addr.package.as_deref(), Some("a"));
    assert_eq!(addr.name.as_deref(), Some("needs-dep"));
    assert_eq!(take(&ready.heard.deps), ["dep"]);
    ready.rests(&side);
    let reply = block_on(ready.get("unknown")).expect("an answer");
    assert!(!is_found(&reply));
    ready.rests(&side);
}

#[test]
fn a_failure_keeps_its_texts() {
    let side = side();
    let ready = ready(&side);
    let failed = texts(block_on(ready.get("fails")));
    assert_eq!(failed, ["reading the target", "no such file"]);
    ready.rests(&side);
}

/// heph finds the exit, the cancellation and the diagnostic in an error of a plugin, as in an error
/// of its own. A plugin finds the same in heph's errors, except the diagnostic: that one crosses only
/// as text, because the plugin would hand it back as its own.
#[test]
fn a_typed_error_crosses_each_way() {
    let side = side();
    let ready = ready(&side);
    let fail = |name| block_on(ready.get(name)).expect_err("an error");
    let exits = fail("exits");
    assert_eq!(process_exit(&exits), Some(Exit::Code(3)));
    assert!(!is_cancelled(&exits));
    let stops = fail("stops");
    assert!(is_cancelled(&stops), "{stops:?}");
    assert_eq!(texts::<()>(Err(stops)), ["building a tool", "cancelled"]);
    let blames = fail("blames");
    let blamed = find_diagnostic(&blames).expect("a diagnostic");
    assert_eq!(blamed.message, "a comma is missing");
    let asked = texts::<()>(Err(fail("asks")));
    assert_eq!(asked, ["Some(Code(7)), a diagnostic: false, a stop: true"]);
    ready.rests(&side);
}

#[test]
fn a_cancelled_call_stops_with_its_reason() {
    let side = side();
    let ready = ready(&side);
    for reason in [Reason::Request, Reason::Timeout, Reason::Shutdown] {
        let mut waits = ready.waits();
        assert_alive(&side, &ready.heard, (4, 2));
        waits.cancel(reason);
        assert_eq!(
            texts(block_on(&mut waits)),
            [format!("stopped for {reason:?}")]
        );
        drop(waits);
        ready.rests(&side);
    }
}

#[test]
fn a_dropped_call_leaves_nothing() {
    let side = side();
    let ready = ready(&side);
    drop(ready.waits());
    ready.rests(&side);
}

/// Several threads call at once, and each call gets its own answer.
#[test]
fn calls_at_the_same_time() {
    let side = side();
    let ready = ready(&side);
    std::thread::scope(|threads| {
        for _ in 0..4 {
            threads.spawn(|| {
                for _ in 0..4 {
                    let found = |name| is_found(&block_on(ready.get(name)).expect("an answer"));
                    assert!(found("needs-dep"));
                    assert!(!found("unknown"));
                    assert_eq!(texts(block_on(ready.get("fails"))).len(), 2);
                }
            });
        }
    });
    assert_eq!(take(&ready.heard.deps), ["dep"; 16]);
    ready.rests(&side);
}

/// The objects of both sides end with the connection, even while heph still holds a handle to one.
#[test]
fn the_end_leaves_nothing() {
    let side = side();
    let Ready {
        provider,
        open,
        heard,
        ..
    } = ready(&side);
    drop(open);
    assert_alive(&side, &heard, (0, 0));
    let late = block_on(provider.get(pb::GetRequest::default(), Refs::default()));
    late.expect_err("the connection is closed");
}

/// The connection ends when its last call has ended.
#[test]
fn the_end_waits_for_a_call() {
    let side = side();
    let ready = ready(&side);
    let mut waits = ready.waits();
    let Ready { open, heard, .. } = ready;
    drop(open);
    assert_alive(&side, &heard, (4, 2));
    waits.cancel(Reason::Shutdown);
    assert_eq!(texts(block_on(waits)), ["stopped for Shutdown"]);
    assert_alive(&side, &heard, (0, 0));
}

/// Nothing is left of a plugin whose components heph does not take.
#[test]
fn a_plugin_that_is_turned_down_leaves_nothing() {
    let side = side();
    let heard = Arc::new(Heard::default());
    let refuse = |created| {
        let _components = components(created)?;
        anyhow::bail!("not this one")
    };
    let handshake = shake(&side, &heard).expect("a handshake");
    let created = block_on(handshake.create::<plugin::op::Create, ()>(request, refuse));
    assert_eq!(texts(created), ["not this one"]);
    assert_alive(&side, &heard, (0, 0));
}

/// The newer heph speaks a number that the plugin does not, and provides something that the plugin
/// does not know. Both sides agree on the same as without these two.
#[test]
fn a_newer_heph_agrees_on_what_both_have() {
    let side = side();
    let agreed = |full: &Hello| {
        let shaken = shake_as(&side, &Arc::default(), full).expect("a handshake");
        shaken.agreement().agreed().clone()
    };
    let same = agreed(&full());
    let mut newer = full();
    newer.max += 1;
    newer.digests.extend([0xab; DIGEST_BYTES]);
    newer.provides.push("toaster".to_owned());
    assert_eq!(agreed(&newer), same);

    let heard = Arc::default();
    let shaken = shake_as(&side, &heard, &newer).expect("a handshake");
    let created = block_on(shaken.create::<plugin::op::Create, _>(request, components));
    let _open = created.expect("a plugin");
    assert_eq!(take(&heard.logs), ["created the fixture"]);
}

/// Both sides know every feature, so a feature is off only because of the link. Over a pipe, the three
/// that need a shared file system or process are off. Over the native link, none is. The test uses each
/// of the three. The use works, or it ends as the schema says for a missing feature, and never in "too
/// old".
#[test]
fn what_the_link_does_not_carry_falls_back() {
    let side = side();
    let carried = match side.link {
        Link::C { .. } => true,
        Link::Pipe => false,
        other => panic!("nobody has said what is off over {other:?}"),
    };
    let linked = ["artifact.local_path", "plugin.assets", "run.attached"];
    let handshake = shake(&side, &Arc::default()).expect("a handshake");
    let agreement = handshake.agreement();
    for feature in features::ALL {
        let on = carried || !linked.contains(&feature.name);
        let agreed = agreement.agreed().is_on(feature.side, feature.name);
        assert_eq!(agreed, on, "{}", feature.name);
        assert_eq!(agreement.usable(feature.side, feature.name), on);
    }
    let off = agreement.off().iter();
    let off: Vec<_> = off.map(|((_, name), why)| (name.as_str(), *why)).collect();
    match carried {
        true => assert_eq!(off, []),
        false => assert_eq!(off, linked.map(|name| (name, OffReason::Host))),
    }
    drop(handshake);
    assert_alive(&side, &Heard::default(), (0, 0));

    let ready = ready(&side);
    let fail = |name| texts(block_on(ready.get(name)));
    let run = |options: Option<pb::RunOptions>| {
        let request = pb::RunRequest {
            options: options.into(),
            ..Default::default()
        };
        texts(block_on(ready.driver.run(request, Refs::default())))
    };
    assert_eq!(run(None), ["attached: false"]);
    let captured = pb::run_options::Captured::default();
    let attached = run(Some(pb::RunOptions {
        stdio: Some(captured.into()),
        ..Default::default()
    }));
    if carried {
        assert_eq!(fail("result"), [r#"[Some("/cache/artifact.tar")]"#]);
        assert_eq!(fail("asset"), [r#"Some("/assets/tool")"#]);
        assert_eq!(attached, ["attached: true"]);
    } else {
        // `drop`: the artifact is there without its path.
        assert_eq!(fail("result"), ["[None]"]);
        // `refuse`: that one use fails, before anything is sent.
        let cannot = "the plugin's connection cannot carry";
        let help = "an upgrade of heph or of the plugin does not help";
        let what = "a plugin cannot read the assets that its manifest lists";
        assert_eq!(
            fail("asset"),
            [format!("{cannot} `plugin.assets`: {what}; {help}")]
        );
        let what = "a target cannot be started in the caller's place, with its terminal, arguments \
                    and environment";
        assert_eq!(
            attached,
            [
                "sending driver.run",
                "RunRequest.options cannot be sent",
                &format!("{cannot} `run.attached`: {what}; {help}")
            ]
        );
    }
    ready.rests(&side);
}
