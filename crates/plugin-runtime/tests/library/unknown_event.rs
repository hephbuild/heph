//! A driver that is newer than this heph tells of an event that heph can't decode. The SDK has none to
//! send, so the plugin is made of the protocol's own functions, and linked in.

use super::engine::{made, provides, target};
use super::*;
use hdriver_support::driver_managed::ManagedDriver;
use hengine::engine::engine::PluginDriver;
use hplugin::driver::targetdef::{CacheConfig, TargetDef};
use hplugin::driver::{DriverSchema, RunResponse};
use plugin_abi::agree::{Hello, PluginId};
use plugin_abi::convert::def::target_def_to_pb;
use plugin_abi::convert::run::attached::{Event as RunEvent, event_to_pb};
use plugin_abi::convert::run::{run_from_pb, run_output_to_pb};
use plugin_abi::convert::spec::target_spec_from_pb;
use plugin_abi::convert::value::driver_schema_to_pb;
use plugin_abi::link::{self, Link, PortFns};
use plugin_abi::op::{Nothing, Op, Owned, Remote as _};
use plugin_abi::protocol::ops::{driver, plugin, run};
use plugin_abi::protocol::{PluginProtocol, pb, plugin_hello};
use plugin_abi::session::{self, Cx, Limits, Refs, Session};
use plugin_runtime::load::linked;

#[derive(Debug)]
enum Newer {}

fn hello() -> Hello {
    plugin_hello("newer 1.0", &[]).expect("a hello")
}

impl link::Plugin for Newer {
    fn accept(theirs: &[u8], _: Link, functions: PortFns) -> link::Answer {
        let id = PluginId {
            name: "newer".to_owned(),
            ..PluginId::default()
        };
        let route = |arrived: session::Arrived<'_>| plugin::route(&Arc::new(Root), arrived);
        let limits = Limits::default();
        session::accept::<PluginProtocol>(&hello(), &id, &limits, theirs, functions, route)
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
        _: pb::CreateRequest,
        cx: Cx,
    ) -> anyhow::Result<(pb::CreateReply, Refs)> {
        let line = cx.line();
        let served = driver::Entry::new("tells", Tells).serve(&cx.terms().features);
        let own = line.serve_component(&driver::ABILITIES, &served.implements, served.route)?;
        let mut refs = Refs::default();
        let mut driver = pb::Component::default()
            .with_name(served.name)
            .with_object(refs.push(own));
        let decl = pb::DriverDecl {
            schema: driver_schema_to_pb(&DriverSchema::default())?.into(),
            ..Default::default()
        };
        driver.kind = Some(decl.into());
        let reply = pb::CreateReply {
            agreed: Some(line.agreed().to_vec()),
            components: vec![driver],
            ..Default::default()
        };
        Ok((reply, refs))
    }

    fn set_log_filter(&self, _: pb::SetLogFilterRequest, _: Cx) {}
}

/// Each of its runs passes, and tells of one event. Only the target `known` has one that heph knows.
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
        // Out of heph's call, inside which a plugin may not call heph.
        tokio::task::yield_now().await;
        let asked = run_from_pb(request)?;
        let heph = refs.take(Some(asked.run))?;
        if asked.target.addr.name == "known" {
            run::Handle::new(heph).event(event_to_pb(RunEvent::ClockStarted))?;
        } else {
            // As the SDK, which only logs that heph did not take one.
            let _refused = heph.notify::<Unknown>(pb::event_request::Stopped::default());
        }
        run_output_to_pb(&RunResponse::default())
    }
}

/// `run.event`, whose request is none of the events that the protocol has: it has no byte, as this one
/// that is no `EventRequest` at all.
enum Unknown {}

impl Op<Session> for Unknown {
    const ID: u32 = run::op::Event::ID;
    const NAME: &'static str = run::op::Event::NAME;
    type Request = Owned<pb::event_request::Stopped>;
    type Reply = Nothing;
}

/// The run did something of which heph doesn't know what it means, so heph doesn't say that it passed.
#[tokio::test(flavor = "multi_thread")]
async fn a_run_that_passed_after_an_event_that_heph_does_not_know_fails() {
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
    let loaded = linked::<Newer>(&given("newer", dir.path()), Handle::current());
    let drivers = loaded.expect("a plugin").drivers.into_iter();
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
