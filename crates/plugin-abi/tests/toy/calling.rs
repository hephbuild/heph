//! Ops through the generated traits and handles, over a session in memory: what crosses, and what
//! happens where a feature is off.

use super::crossing::{allocations, without};
use super::ops::{self, artifact, driver, executor, heph, plugin, runner};
use super::session::{Answer, Arrived, Bytes, Cx, Refs, Remote};
use super::{features, pb};
use plugin_abi::ability::{Served, With};
use plugin_abi::feature::{Absent, Feature, Features, Why};
use plugin_abi::op::{Encoded, Remote as _};
use std::future::Future;
use std::sync::atomic::{AtomicBool, AtomicUsize, Ordering};
use std::sync::{Arc, Mutex};
use std::task::{Context, Poll, Waker};

pub fn block_on<F: Future>(future: F) -> F::Output {
    let mut future = std::pin::pin!(future);
    loop {
        if let Poll::Ready(out) = future
            .as_mut()
            .poll(&mut Context::from_waker(Waker::noop()))
        {
            return out;
        }
    }
}

/// The plugin's side, as an author writes it.
#[derive(Default)]
struct Compile {
    heph: Option<heph::Handle>,
    events: Arc<Mutex<Vec<pb::Event>>>,
}

impl driver::Driver for Compile {
    type Abilities = With<driver::ability::Preflight>;

    async fn parse(
        &self,
        request: pb::ParseRequest,
        mut refs: Refs,
        _: Cx,
    ) -> anyhow::Result<pb::ParseReply> {
        let mut def = pb::Def::default().with_note("a note");
        if let position @ Some(_) = request.asker.executor {
            let executor = executor::Handle::new(refs.take(position)?);
            let addr = pb::AddrView {
                name: Some("dep"),
                ..Default::default()
            };
            let request = pb::ResultRequestView {
                addr: addr.into(),
                ..Default::default()
            };
            let (reply, mut refs) = executor.result(request).await?;
            for output in reply.artifacts().iter() {
                let output = artifact::Handle::new(refs.take(output.content)?);
                let bytes = output.read(pb::ReadRequest::default()).await?;
                def.hash = Some(String::from_utf8(bytes.to_vec())?);
            }
        }
        if let Some(heph) = &self.heph {
            let uptime = heph.uptime(pb::UptimeRequest::default())?;
            def.labels
                .insert("uptime".into(), uptime.seconds.unwrap_or(0).to_string());
            // Without the asset, the driver says so in its own words.
            let asset = match heph.asset(pb::AssetRequest::default().with_name("tool")) {
                Ok(asset) => asset.await?.path.unwrap_or_default(),
                Err(absent) => absent.to_string(),
            };
            def.labels.insert("asset".into(), asset);
        }
        if request.r#type.as_deref() == Some("slow") {
            def.timeout_ms = Some(1);
        }
        Ok(pb::ParseReply {
            def: Some(def).into(),
            ..Default::default()
        })
    }

    async fn events(&self, request: pb::EventsRequest, _: Cx) -> anyhow::Result<pb::EventsReply> {
        let mut events = self.events.lock().expect("no test panics with it");
        events.extend(request.events);
        Ok(pb::EventsReply::default())
    }
}

impl driver::Preflight for Compile {
    async fn preflight(
        &self,
        _: pb::PreflightRequest,
        _: Cx,
    ) -> anyhow::Result<pb::PreflightReply> {
        Ok(pb::PreflightReply::default().with_done(true))
    }
}

struct Shell;

impl runner::Runner for Shell {
    type Abilities = With<runner::ability::Routes>;

    async fn prepare(&self, _: pb::PrepareRequest, _: Cx) -> anyhow::Result<pb::PrepareReply> {
        Ok(pb::PrepareReply::default())
    }
}

impl runner::Routes for Shell {
    async fn open_route(&self, request: pb::RouteRequest, _: Cx) -> anyhow::Result<pb::RouteReply> {
        let port = request.port.unwrap_or_default();
        Ok(pb::RouteReply::default().with_url(format!("http://localhost:{port}")))
    }

    async fn close_route(
        &self,
        _: pb::CloseRouteRequest,
        _: Cx,
    ) -> anyhow::Result<pb::CloseRouteReply> {
        Ok(pb::CloseRouteReply::default())
    }
}

/// heph's side.
#[derive(Default)]
pub struct Host {
    logged: Mutex<Vec<String>>,
}

impl heph::Heph for Host {
    fn log(&self, request: pb::LogRequestView<'_>, _: Cx) {
        let text = request.text.unwrap_or_default().to_owned();
        self.logged
            .lock()
            .expect("no test panics with it")
            .push(text);
    }

    async fn asset(&self, request: pb::AssetRequest, _: Cx) -> anyhow::Result<pb::AssetReply> {
        let name = request.name.unwrap_or_default();
        Ok(pb::AssetReply::default().with_path(format!("/assets/{name}")))
    }

    fn uptime(&self, _: pb::UptimeRequest, _: Cx) -> anyhow::Result<pb::UptimeReply> {
        Ok(pb::UptimeReply::default().with_seconds(7))
    }
}

#[derive(Default)]
pub struct Deps {
    noted: AtomicUsize,
}

impl executor::Executor for Deps {
    fn note_dep(
        &self,
        request: pb::NoteDepRequestView<'_>,
        _: Cx,
    ) -> anyhow::Result<pb::NoteDepReply> {
        anyhow::ensure!(request.addr.name == Some("dep"), "another address");
        self.noted.fetch_add(1, Ordering::Relaxed);
        Ok(pb::NoteDepReply::default())
    }

    fn result(
        self: Arc<Self>,
        request: pb::ResultRequestView<'_>,
        cx: Cx,
    ) -> impl Future<Output = anyhow::Result<(Encoded<pb::ResultReply>, Refs)>> + Send + 'static
    {
        let name = request.addr.name.unwrap_or_default().to_owned();
        async move {
            let reply = pb::ResultReplyView {
                artifacts: vec![artifact_of(&name, 0)].into(),
                ..Default::default()
            };
            Ok((Encoded::of(reply, cx.terms())?, Refs::of(output_at(&cx))))
        }
    }

    fn files(
        &self,
        request: pb::FilesRequestView<'_>,
        cx: Cx,
    ) -> anyhow::Result<(Encoded<pb::FilesReply>, Refs)> {
        let names = request.addrs.iter().map(|addr| addr.name);
        let artifacts = (0..).zip(names);
        let artifacts = artifacts.map(|(at, name)| artifact_of(name.unwrap_or_default(), at));
        let reply = pb::FilesReplyView {
            artifacts: artifacts.collect::<Vec<_>>().into(),
            ..Default::default()
        };
        let refs = request.addrs.iter().map(|_| output_at(&cx));
        Ok((Encoded::of(reply, cx.terms())?, refs.collect()))
    }
}

fn artifact_of(name: &str, content: u32) -> pb::ArtifactView<'_> {
    let file = pb::LocalFileView {
        path: Some("/a/path"),
        ..Default::default()
    };
    pb::ArtifactView {
        name: Some(name),
        content: Some(content),
        file: file.into(),
        ..Default::default()
    }
}

/// The content of an artifact, on the connection that asked for it.
fn output_at(cx: &Cx) -> Remote {
    let output = Arc::new(Content::of(b"the output"));
    let terms = cx.terms();
    Remote::at(terms.number, terms.features.clone(), move |arrived| {
        artifact::route(&output, arrived)
    })
}

struct Content {
    bytes: Bytes,
    /// Where the last bytes that were written lay when they arrived.
    written_at: AtomicUsize,
}

impl Content {
    fn of(bytes: &[u8]) -> Self {
        Self {
            bytes: bytes.to_vec().into(),
            written_at: AtomicUsize::new(0),
        }
    }
}

impl artifact::Artifact for Content {
    async fn read(&self, _: pb::ReadRequest, _: Cx) -> anyhow::Result<Bytes> {
        Ok(self.bytes.clone())
    }

    fn write(
        self: Arc<Self>,
        data: &[u8],
        _: Cx,
    ) -> impl Future<Output = anyhow::Result<pb::WriteReply>> + Send + 'static {
        self.written_at
            .store(data.as_ptr().addr(), Ordering::Relaxed);
        async move { Ok(pb::WriteReply::default()) }
    }
}

/// What heph makes of a component that arrived: its features are the connection's and its list's.
pub fn receive<Route>(
    connection: &Features,
    abilities: &[&'static Feature],
    served: Served<Route>,
) -> Remote
where
    Route: Fn(Arrived<'_>) -> Answer + Send + Sync + 'static,
{
    let features = connection.of_component(abilities, &served.implements);
    Remote::new(features.expect("a good list"), served.route)
}

/// A served driver with its ability, and what heph holds of it.
fn driver_with(compile: Compile, connection: Features) -> (Remote, driver::Handle) {
    let served = driver::Entry::new("compile", compile).serve(&connection);
    let remote = receive(&connection, &driver::ABILITIES, served);
    (remote.clone(), driver::Handle::new(remote))
}

fn heph_with(host: &Arc<Host>, features: Features) -> (Remote, heph::Handle) {
    let host = host.clone();
    let remote = Remote::new(features, move |arrived| heph::route(&host, arrived));
    (remote.clone(), heph::Handle::new(remote))
}

fn runner_with(connection: Features) -> (Remote, runner::Handle) {
    let served = runner::Entry::new("shell", Shell).serve(&connection);
    let remote = receive(&connection, &runner::ABILITIES, served);
    (remote.clone(), runner::Handle::new(remote))
}

fn parsed(handle: &driver::Handle, request: pb::ParseRequest) -> pb::Def {
    let reply = block_on(handle.parse(request, Refs::default())).expect("it parses");
    reply.def.into_option().expect("a def")
}

/// The connections on which a feature can be off: each way has the same answer. The third way, a
/// component that does not have it, is in `abilities.rs`.
pub fn every_reason(feature: &'static Feature) -> [(Why, Features); 2] {
    [Why::Predates, Why::HostCannotCarry].map(|why| {
        (
            why,
            Features::new(features::ALL, |f| (f == feature).then_some(why)),
        )
    })
}

/// A `default`: the stated reply, and nothing crosses.
#[test]
fn absent_default() {
    let (remote, handle) = driver_with(Compile::default(), without(&[]));
    let mut pending = handle.preflight(pb::PreflightRequest::default());
    assert!(pending.crossing().is_some());
    assert_eq!(block_on(pending).expect("a reply").done, Some(true));
    assert_eq!(remote.crossed(), 1);

    for (_, off) in every_reason(&features::DRIVER_PREFLIGHT) {
        let (remote, handle) = driver_with(Compile::default(), off);
        let mut pending = handle.preflight(pb::PreflightRequest::default());
        assert!(pending.crossing().is_none());
        assert_eq!(block_on(pending).expect("a reply").done, Some(false));
        assert_eq!(remote.crossed(), 0);
    }
}

/// A `refuse` on an op: known before anything is awaited, and nothing crosses.
#[test]
fn absent_refuse() {
    let (remote, handle) = runner_with(without(&[]));
    let open = handle.open_route(pb::RouteRequest::default().with_port(80));
    let url = block_on(open.expect("it is there")).expect("a route").url;
    assert_eq!(url.as_deref(), Some("http://localhost:80"));
    assert_eq!(remote.crossed(), 1);

    let feature = &features::RUNNER_ROUTES;
    for (why, off) in every_reason(feature) {
        let (remote, handle) = runner_with(off);
        let open = handle.open_route(pb::RouteRequest::default());
        assert_eq!(open.err(), Some(Absent { feature, why }));
        let close = handle.close_route(pb::CloseRouteRequest::default());
        assert_eq!(close.err(), Some(Absent { feature, why }));
        assert_eq!(remote.crossed(), 0);
        // The rest of the component is as it was.
        block_on(handle.prepare(pb::PrepareRequest::default())).expect("it prepares");
        assert_eq!(remote.crossed(), 1);
    }
}

/// A `refuse` on a field: the call that would send it fails, and says which feature it was.
#[test]
fn absent_refuse_of_a_field() {
    let request = pb::ParseRequest::default().with_type("slow");
    let (_, handle) = driver_with(Compile::default(), without(&[]));
    assert_eq!(parsed(&handle, request.clone()).timeout_ms, Some(1));

    let feature = &features::TARGET_TIMEOUT;
    let (_, handle) = driver_with(Compile::default(), without(&[feature]));
    let failed = block_on(handle.parse(request, Refs::default())).expect_err("no timeouts");
    let why = Why::Predates;
    assert_eq!(
        failed.downcast_ref::<Absent>(),
        Some(&Absent { feature, why })
    );
}

/// A `drop`: the element does not arrive, in either direction, and the rest does.
#[test]
fn absent_drop() {
    let (_, handle) = driver_with(Compile::default(), without(&[]));
    let note = parsed(&handle, pb::ParseRequest::default()).note;
    assert_eq!(note.as_deref(), Some("a note"));
    let (_, handle) = driver_with(Compile::default(), without(&[&features::DEF_NOTE]));
    assert_eq!(parsed(&handle, pb::ParseRequest::default()).note, None);

    let event = |kind| pb::Event {
        kind: Some(kind),
        ..Default::default()
    };
    let started = event(pb::event::Kind::Started("//a:b".into()));
    let finished = event(pb::Finished::default().into());
    let request = pb::EventsRequest {
        events: vec![finished.clone(), started.clone()],
        ..Default::default()
    };
    for (off, arrives) in [
        (without(&[]), vec![finished, started.clone()]),
        (without(&[&features::EVENT_FINISHED]), vec![started]),
    ] {
        let compile = Compile::default();
        let events = compile.events.clone();
        let (_, handle) = driver_with(compile, off);
        block_on(handle.events(request.clone())).expect("they arrive");
        assert_eq!(*events.lock().expect("its events"), arrives);
    }
}

/// A kind of component that is off: the plugin has every other one.
#[test]
fn absent_kind() {
    struct Both;
    impl plugin::Plugin for Both {
        async fn create(
            &self,
            _: pb::CreateRequest,
            _: Cx,
        ) -> anyhow::Result<(pb::CreateReply, Refs)> {
            let component = |kind| pb::Component {
                kind: Some(kind),
                ..Default::default()
            };
            let reply = pb::CreateReply {
                components: vec![
                    component(pb::DriverDecl::default().into()),
                    component(pb::RunnerDecl::default().into()),
                ],
                ..Default::default()
            };
            Ok((reply, Refs::default()))
        }
    }
    let kinds = |features| {
        let both = Arc::new(Both);
        let remote = Remote::new(features, move |arrived| plugin::route(&both, arrived));
        let create = plugin::Handle::new(remote).create(pb::CreateRequest::default());
        let (reply, _) = block_on(create).expect("it is created");
        let kinds = reply.components.into_iter().filter_map(|c| c.kind);
        kinds
            .map(|kind| matches!(kind, pb::component::Kind::Driver(_)))
            .collect::<Vec<_>>()
    };
    assert_eq!(kinds(without(&[])), [true, false]);
    assert_eq!(kinds(without(&[&features::DRIVER])), [false]);
}

/// What a plugin asks of a heph that lacks it.
#[test]
fn callback_absent() {
    let labels = |features: Features| {
        let (remote, handle) = heph_with(&Arc::default(), features);
        let compile = Compile {
            heph: Some(handle),
            ..Default::default()
        };
        let (_, handle) = driver_with(compile, without(&[]));
        let mut labels = parsed(&handle, pb::ParseRequest::default()).labels;
        let mut label = |name| labels.remove(name).unwrap_or_default();
        (label("asset"), label("uptime"), remote.crossed())
    };
    assert_eq!(labels(without(&[])), ("/assets/tool".into(), "7".into(), 2));
    let (asset, uptime, crossed) =
        labels(without(&[&features::PLUGIN_ASSETS, &features::HEPH_UPTIME]));
    assert_eq!(
        asset,
        "this heph is older than `plugin.assets`: the plugin has no assets; upgrade heph"
    );
    assert_eq!((uptime.as_str(), crossed), ("0", 0));
}

/// A `marker` has no element: whoever keeps the convention asks, and no message changes.
#[test]
fn absent_marker() {
    let feature = &features::STAGE_LINKS;
    let def = |features: Features| {
        let (remote, handle) = driver_with(Compile::default(), features);
        let absent = remote.terms().features.absent(feature);
        (absent, parsed(&handle, pb::ParseRequest::default()))
    };
    let (on, with) = def(without(&[]));
    let (off, lacking) = def(without(&[feature]));
    let why = Why::Predates;
    assert_eq!((on, off), (None, Some(Absent { feature, why })));
    assert_eq!(with, lacking);
}

/// A driver uses the object it was given, and what that gives it: views, references and bytes.
#[test]
fn references_go_along() {
    let deps = Arc::new(Deps::default());
    let executor = Remote::new(without(&[]), move |arrived| executor::route(&deps, arrived));
    let (_, handle) = driver_with(Compile::default(), without(&[]));
    let request = pb::ParseRequest {
        asker: pb::Asker::default().with_executor(0).into(),
        ..Default::default()
    };
    let reply = block_on(handle.parse(request, Refs::of(executor))).expect("it parses");
    assert_eq!(reply.def.hash.as_deref(), Some("the output"));
}

/// A viewed reply loses what is off, as an owned one does.
#[test]
fn a_viewed_reply_has_its_fallbacks() {
    for (off, path) in [
        (without(&[]), Some("/a/path")),
        (without(&[&features::ARTIFACT_LOCAL_PATH]), None),
    ] {
        let deps = Arc::new(Deps::default());
        let remote = Remote::new(off, move |arrived| executor::route(&deps, arrived));
        let result = executor::Handle::new(remote).result(pb::ResultRequestView::default());
        let (reply, _) = block_on(result).expect("a result");
        assert_eq!(reply.artifacts().first().expect("one").file.path, path);
    }
}

#[test]
fn raw_payloads_are_not_copied() {
    let content = Arc::new(Content::of(b"some bytes"));
    let served = content.clone();
    let remote = Remote::new(without(&[]), move |arrived| {
        artifact::route(&served, arrived)
    });
    let handle = artifact::Handle::new(remote);
    let sent = b"other bytes".to_vec();
    block_on(handle.write(&sent)).expect("it is written");
    let arrived_at = content.written_at.load(Ordering::Relaxed);
    assert_eq!(arrived_at, sent.as_ptr().addr());

    let read = block_on(handle.read(pb::ReadRequest::default())).expect("it is read");
    assert_eq!(read.as_ptr(), content.bytes.as_ptr());
}

#[test]
fn payloads_have_their_limits() {
    let content = Arc::new(Content::of(&[0; (1 << 16) + 1]));
    let remote = Remote::new(without(&[]), move |arrived| {
        artifact::route(&content, arrived)
    });
    let handle = artifact::Handle::new(remote.clone());
    block_on(handle.write(&[0; (1 << 16) + 1])).expect_err("too long to send");
    assert_eq!(remote.crossed(), 0);
    block_on(handle.read(pb::ReadRequest::default())).expect_err("too long to answer");

    let host = Arc::new(Host::default());
    let (remote, handle) = heph_with(&host, without(&[]));
    let text = "x".repeat(1 << 20);
    let request = pb::LogRequestView {
        text: Some(&text),
        ..Default::default()
    };
    handle.log(request).expect_err("too long to send");
    assert_eq!(remote.crossed(), 0);
}

#[test]
fn a_one_way_op_arrives() {
    let host = Arc::new(Host::default());
    let (_, handle) = heph_with(&host, without(&[]));
    let request = pb::LogRequestView {
        text: Some("hello"),
        ..Default::default()
    };
    handle.log(request).expect("it is sent");
    assert_eq!(*host.logged.lock().expect("the log"), ["hello"]);
}

#[test]
fn an_unknown_op_is_refused() {
    let (remote, _) = heph_with(&Arc::default(), without(&[]));
    let Answer::Now(Err(error)) = remote.send_unknown(99) else {
        panic!("it has to fail at once");
    };
    assert_eq!(error.to_string(), "no such op: 99");
}

#[test]
fn stated_replies_can_be_read() {
    let (remote, _) = heph_with(&Arc::default(), without(&[]));
    ops::read_stated(remote.terms()).expect("each is a reply of its op");
}

/// What a call costs beside its message: nothing here, and in a session what the link takes.
#[test]
fn a_call_allocates_only_its_message() {
    let deps = Arc::new(Deps::default());
    let served = deps.clone();
    let remote = Remote::new(without(&[]), move |arrived| {
        executor::route(&served, arrived)
    });
    let handle = executor::Handle::new(remote);
    let note = || {
        let addr = pb::AddrView {
            package: Some("go/some/package"),
            name: Some("dep"),
            ..Default::default()
        };
        let request = pb::NoteDepRequestView {
            addr: addr.into(),
            ..Default::default()
        };
        handle.note_dep(request).map(drop)
    };
    // The first one makes the buffer.
    note().expect("it is noted");
    let (count, noted) = allocations(note);
    noted.expect("it is noted");
    // buffa boxes the address in the request, on each side.
    assert_eq!(count, 2);
    assert_eq!(deps.noted.load(Ordering::Relaxed), 2);

    let content = Arc::new(Content::of(b"some bytes"));
    let remote = Remote::new(without(&[]), move |arrived| {
        artifact::route(&content, arrived)
    });
    let handle = artifact::Handle::new(remote);
    let (count, read) = allocations(|| handle.read(pb::ReadRequest::default()));
    // The served future, which this session boxes as the link does.
    assert_eq!(count, 1);
    let (count, read) = allocations(|| block_on(read));
    read.expect("it is read");
    // The first clone of `Bytes` that came from a `Vec` makes its counter.
    assert!(count <= 1, "{count}");
}

/// The other side has the request before anybody polls the reply, and works on it when it is polled.
#[test]
fn a_started_op_arrives_at_once() {
    struct Slow(Arc<AtomicBool>);
    impl runner::Runner for Slow {
        type Abilities = ();

        async fn prepare(&self, _: pb::PrepareRequest, _: Cx) -> anyhow::Result<pb::PrepareReply> {
            self.0.store(true, Ordering::Relaxed);
            Ok(pb::PrepareReply::default())
        }
    }
    let ran = Arc::new(AtomicBool::new(false));
    let connection = without(&[]);
    let served = runner::Entry::new("slow", Slow(ran.clone())).serve(&connection);
    let remote = receive(&connection, &runner::ABILITIES, served);
    let prepared = runner::Handle::new(remote.clone()).prepare(pb::PrepareRequest::default());
    assert_eq!(remote.crossed(), 1);
    assert!(!ran.load(Ordering::Relaxed));
    block_on(prepared).expect("it prepares");
    assert!(ran.load(Ordering::Relaxed));
}
