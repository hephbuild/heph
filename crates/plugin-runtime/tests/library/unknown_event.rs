//! A driver that is newer than this heph sends an event that heph cannot decode. The SDK has no such event
//! to send, so the plugin here uses the functions of the protocol directly. It is linked into the test.

use super::engine::{made, provides, target};
use super::hosted::{Gone, entries, known_as};
use super::*;
use hdriver_support::driver_managed::ManagedDriver;
use hengine::engine::engine::PluginDriver;
use hplugin::driver::targetdef::{CacheConfig, TargetDef};
use hplugin::driver::{DriverSchema, RunResponse};
use plugin_abi::agree::{Hello, PluginId};
use plugin_abi::capi::Entry;
use plugin_abi::convert::def::target_def_to_pb;
use plugin_abi::convert::run::attached::{Event as RunEvent, event_to_pb};
use plugin_abi::convert::run::{run_from_pb, run_output_to_pb};
use plugin_abi::convert::spec::target_spec_from_pb;
use plugin_abi::convert::value::driver_schema_to_pb;
use plugin_abi::link::relay::{pass_on, pass_on_to};
use plugin_abi::link::{self, Link, PortFns};
use plugin_abi::op::{Nothing, Op, Owned, Remote as _};
use plugin_abi::protocol::ops::{driver, host, plugin, run};
use plugin_abi::protocol::{PluginProtocol, pb, plugin_hello};
use plugin_abi::session::{self, Cx, Limits, Own, Refs, Session};
use plugin_runtime::load::linked;
use serde_json::json;

/// The newer plugin. It has the driver [`Tells`]. When it is loaded under the name `adapts` or `relays`, it
/// has a host instead, and the guests of the host have the driver.
#[derive(Debug)]
enum Newer {}

fn hello() -> Hello {
    plugin_hello("newer 1.0", &[]).expect("a hello")
}

fn id() -> PluginId {
    PluginId {
        name: "newer".to_owned(),
        ..PluginId::default()
    }
}

fn route(arrived: session::Arrived<'_>) -> session::Answer {
    plugin::route(&Arc::new(Root), arrived)
}

impl link::Plugin for Newer {
    fn accept(theirs: &[u8], _: Link, functions: PortFns) -> link::Answer {
        let limits = Limits::default();
        session::accept::<PluginProtocol>(&hello(), &id(), &limits, theirs, functions, route)
    }

    fn refuse(why: &str) -> Vec<u8> {
        session::refuse(&hello(), why)
    }

    fn error(text: &str) -> Vec<u8> {
        session::encode_error::<PluginProtocol>(text)
    }
}

struct Root;

impl plugin::Plugin for Root {
    async fn create(
        &self,
        request: pb::CreateRequest,
        cx: Cx,
    ) -> anyhow::Result<(pb::CreateReply, Refs)> {
        let mut refs = Refs::default();
        let component = match request.config.name.as_deref() {
            Some("adapts") => Hosts::Adapts.component(&cx, &mut refs)?,
            Some("relays") => Hosts::Relays.component(&cx, &mut refs)?,
            _ => tells(&cx, &mut refs)?,
        };
        let reply = pb::CreateReply {
            agreed: Some(cx.line().agreed().to_vec()),
            components: vec![component],
            ..Default::default()
        };
        Ok((reply, refs))
    }

    fn set_log_filter(&self, _: pb::SetLogFilterRequest, _: Cx) {}
}

fn tells(cx: &Cx, refs: &mut Refs) -> anyhow::Result<pb::Component> {
    let served = driver::Entry::new("tells", Tells).serve(&cx.terms().features);
    let line = cx.line();
    let own = line.serve_component(&driver::ABILITIES, &served.implements, served.route)?;
    let mut driver = pb::Component::default()
        .with_name(served.name)
        .with_object(refs.push(own));
    let decl = pb::DriverDecl {
        schema: driver_schema_to_pb(&DriverSchema::default())?.into(),
        ..Default::default()
    };
    driver.kind = Some(decl.into());
    Ok(driver)
}

/// A driver whose runs all pass, and send one event each. heph knows only the event of the target `known`.
struct Tells;

impl driver::Driver for Tells {
    type Abilities = ();

    async fn parse(&self, request: pb::ParseRequest, _: Cx) -> anyhow::Result<pb::ParseReply> {
        let spec = target_spec_from_pb(request.target_spec.into_option().expect("a spec"))?;
        let def = TargetDef {
            addr: spec.addr,
            hash: b"def".to_vec(),
            cache: CacheConfig::on(false),
            ..TargetDef::default()
        };
        Ok(pb::ParseReply {
            target_def: target_def_to_pb(&def)?.into(),
            ..Default::default()
        })
    }

    async fn apply_transitive(
        &self,
        _: pb::ApplyTransitiveRequest,
        _: Cx,
    ) -> anyhow::Result<pb::ApplyTransitiveReply> {
        anyhow::bail!("nobody passes anything on")
    }

    async fn run(
        &self,
        request: pb::RunRequest,
        mut refs: Refs,
        _: Cx,
    ) -> anyhow::Result<pb::RunReply> {
        // Leave heph's call first. A plugin may not call heph from inside it.
        tokio::task::yield_now().await;
        let asked = run_from_pb(request)?;
        let heph = refs.take(Some(asked.run))?;
        if asked.target.addr.name == "known" {
            run::Handle::new(heph).event(event_to_pb(RunEvent::ClockStarted))?;
        } else {
            // Ignore the refusal, as the SDK does: it only logs that heph did not take an event.
            let _refused = heph.notify::<Unknown>(pb::event_request::Stopped::default());
        }
        run_output_to_pb(&RunResponse::default())
    }
}

/// `run.event` with a request that holds none of the protocol's events. The request type is not
/// `EventRequest`, but its default value has no bytes, so heph reads an `EventRequest` without an event.
enum Unknown {}

impl Op<Session> for Unknown {
    const ID: u32 = run::op::Event::ID;
    const NAME: &'static str = run::op::Event::NAME;
    type Request = Owned<pb::event_request::Stopped>;
    type Reply = Nothing;
}

/// A host that implements the protocol itself and works like the hosts of the SDK. It is as new as its
/// guest.
#[derive(Clone, Copy, PartialEq)]
enum Hosts {
    /// It makes the guest's components itself.
    Adapts,
    /// It reaches the guest over a connection of its own, and passes on what the two sides say.
    Relays,
}

impl Hosts {
    fn component(self, cx: &Cx, refs: &mut Refs) -> anyhow::Result<pb::Component> {
        let served = host::Entry::new("runs", self).serve(&cx.terms().features);
        let line = cx.line();
        let own = line.serve_component(&host::ABILITIES, &served.implements, served.route)?;
        let drivers = pb::host_decl::KindList {
            names: vec!["driver".to_owned()],
            ..Default::default()
        };
        let decl = pb::HostDecl {
            runs: Some(match self {
                Self::Adapts => drivers.into(),
                Self::Relays => pb::host_decl::EveryKind::default().into(),
            }),
            answers_for_guests: Some(self == Self::Adapts),
            ..Default::default()
        };
        let mut component = pb::Component::default()
            .with_name(served.name)
            .with_object(refs.push(own));
        component.kind = Some(decl.into());
        Ok(component)
    }
}

impl host::Host for Hosts {
    type Abilities = ();

    async fn check_requires(
        &self,
        _: pb::CheckRequiresRequest,
        _: Cx,
    ) -> anyhow::Result<pb::CheckRequiresReply> {
        anyhow::bail!("nobody asks")
    }

    async fn open(
        &self,
        request: pb::OpenRequest,
        mut refs: Refs,
        _: Cx,
    ) -> anyhow::Result<(pb::OpenReply, Refs)> {
        let theirs = request.hello.unwrap_or_default();
        let heph = refs.take(request.heph)?;
        let (hello, root) = match self {
            Self::Adapts => {
                let (id, limits) = (id(), Limits::default());
                let answer = session::accept_guest::<PluginProtocol>(
                    &hello(),
                    &id,
                    &limits,
                    &theirs,
                    heph,
                    route,
                )?;
                (answer.hello, answer.root)
            }
            Self::Relays => {
                let error = session::encode_error::<PluginProtocol>;
                let heph = pass_on(Arc::new(heph.into_link()?), error);
                let guest = Entry::of::<Newer>().connect(&theirs, heph, error)?;
                let root = pass_on_to(guest.connection.peer(), guest.connection, error);
                (guest.hello.to_vec(), Some(root))
            }
        };
        let mut refs = Refs::default();
        let reply = pb::OpenReply {
            hello: Some(hello),
            root: root.map(|root| refs.push(Own::from(root))),
            ..Default::default()
        };
        Ok((reply, refs))
    }
}

/// heph does not know what the event means for the run, so it must not report that the run passed.
#[tokio::test(flavor = "multi_thread")]
async fn a_run_that_passed_after_an_event_that_heph_does_not_know_fails() {
    let home = tempfile::tempdir().expect("a home");
    let loaded = linked::<Newer>(&given("newer", home.path()), Handle::current());
    fails_and_stores_nothing(loaded.expect("a plugin")).await;
}

/// The run also fails when the plugin runs on a host. The host knows the event, but heph does not.
#[tokio::test(flavor = "multi_thread")]
async fn a_guests_run_fails_after_such_an_event_too() {
    for name in ["adapts", "relays"] {
        let home = tempfile::tempdir().expect("a home");
        let own = linked::<Newer>(&given(name, home.path()), Handle::current());
        let own = own.expect("the host's plugin");
        let host = own.hosts.first().expect("the host");
        assert_eq!(host.answers_for_guests(), name == "adapts");
        let (load, _functions) = known_as("newer", "", &Gone::default());
        let guest = host.guest(&load, &json!(1), &entries(), Handle::current());
        fails_and_stores_nothing(guest.expect("a guest")).await;
    }
}

async fn fails_and_stores_nothing(loaded: Loaded) {
    let dir = hcore::fsutil::tempdir().expect("a directory");
    let mut engine = Engine::new(Config::for_tests(dir.path())).expect("an engine");
    let targets = ["//a:known", "//a:unknown"].map(|addr| {
        let mut spec = target(addr, &[]);
        spec.driver = "newer.tells".to_owned();
        spec
    });
    let addrs = targets.each_ref().map(|spec| spec.addr.clone());
    let specs = |_: &PluginInit| Ok(provides(targets.into()));
    engine.register_plugin("specs", specs).expect("the targets");
    let drivers = loaded.drivers.into_iter();
    let of_engine = |driver: Box<dyn ManagedDriver>| PluginDriver::Managed(driver);
    let parts = |_: &PluginInit| {
        Ok(PluginParts {
            drivers: drivers.map(|(_, driver)| of_engine(driver)).collect(),
            ..PluginParts::default()
        })
    };
    engine.register_plugin("newer", parts).expect("a plugin");
    let engine = Arc::new(engine);

    let [known, unknown] = addrs;
    let stored = |addr| engine.output_listing(addr, None).expect("a listing");
    made(engine.clone(), "//a:known").await.expect("it passes");
    assert!(stored(&known).is_some(), "it is in the cache");

    let why = made(engine.clone(), "//a:unknown").await;
    let why = format!("{:#}", why.expect_err("a failure"));
    let unknown_event = "the driver told of an event in the run that this heph does not know";
    assert!(why.contains(unknown_event), "{why}");
    assert!(stored(&unknown).is_none(), "nothing of it is in the cache");
}
