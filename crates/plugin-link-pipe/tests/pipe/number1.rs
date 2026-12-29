//! Protocol number 1 over this link: the tests of `plugin-abi`, with a plugin that serves the frames in
//! threads of its own.

#[path = "../../../plugin-host/tests/library/links/asked.rs"]
mod asked;
#[path = "../../../plugin-host/fixture/defines.rs"]
mod defines;
#[path = "../../../plugin-abi/tests/number1/heph.rs"]
mod heph;
#[path = "../../../plugin-abi/tests/number1/needy.rs"]
mod needy;
#[path = "../../../plugin-abi/tests/number1/plugin.rs"]
mod plugin;

use crate::kit::{eventually, stream};
use anyhow::Context as _;
use futures::executor::block_on;
use needy::{LINKED, Needy};
use plugin_abi::agree::Reason;
use plugin_abi::convert1::spec::{sandbox_to_pb, target_spec_to_pb};
use plugin_abi::link::{Link, Plugin};
use plugin_abi::op::ReplyIn;
use plugin_abi::protocol::ops::driver;
use plugin_abi::protocol::ops::plugin::op as plugin_op;
use plugin_abi::protocol::pb;
use plugin_abi::session::Session;
use plugin_link_pipe::{connect, serve};
use plugin_sdk::{CreateCx, Exported, Library, PluginDef};
use std::sync::{Arc, Mutex, PoisonError};
use std::thread;

fn side() -> heph::Side {
    side_of::<plugin::Fixture>()
}

/// The plugin counts for all of its connections, so the tests that run in one process take turns.
fn side_of<P: Plugin>() -> heph::Side {
    static TURN: Mutex<()> = Mutex::new(());
    let turn = TURN.lock().unwrap_or_else(PoisonError::into_inner);
    eventually("the end of the last test's plugin", || plugin::alive() == 0);
    heph::Side {
        link: Link::Pipe,
        connect: Box::new(|hello, root, error| {
            let (to_plugin, from_heph) = stream(1 << 16);
            let (to_heph, from_plugin) = stream(1 << 16);
            thread::spawn(move || serve::<P>(from_heph, to_heph));
            let (connected, _running) = connect(from_plugin, to_plugin, hello, root, error)?;
            Ok(connected)
        }),
        alive: Box::new(plugin::alive),
        _held: Box::new(turn),
    }
}

/// Reads one of its own files while it is built.
fn reads(cx: CreateCx) -> anyhow::Result<plugin_sdk::Plugin> {
    let read = block_on(cx.assets.asset("tool"));
    read.map(|_| plugin_sdk::Plugin::new())
}

#[derive(Debug)]
enum Needs {}

impl Exported for Needs {
    const DEF: PluginDef = PluginDef::new(reads).needs(&[plugin_sdk::heph::PLUGIN_ASSETS]);
    const SOFTWARE: &'static str = "needs 1.0.0";
}

#[derive(Debug)]
enum Asks {}

impl Exported for Asks {
    const DEF: PluginDef = PluginDef::new(reads);
    const SOFTWARE: &'static str = "asks 1.0.0";
}

/// No entrypoint: a pipe does not carry `run.attached`, and the plugin's side refuses such a def.
const OVER_A_PIPE: defines::Defines = defines::Defines { entrypoint: false };

#[derive(Debug)]
enum Defines {}

impl Exported for Defines {
    const DEF: PluginDef =
        PluginDef::new(|_| Ok(plugin_sdk::Plugin::new().driver(Arc::new(OVER_A_PIPE))));
    const SOFTWARE: &'static str = "defines 1.0.0";
}

fn request(agreed: [u8; 16]) -> pb::CreateRequest {
    pb::CreateRequest {
        agreed: Some(agreed.into()),
        config: pb::CreateConfig::default()
            .with_name("fixture")
            .with_workspace_root("/workspace")
            .with_state_dir("/state")
            .into(),
        ..Default::default()
    }
}

/// The plugin's one driver.
fn one_driver(
    (reply, mut refs): ReplyIn<plugin_op::Create, Session>,
) -> anyhow::Result<driver::Handle> {
    let [component] = <[_; 1]>::try_from(reply.components)
        .map_err(|all| anyhow::anyhow!("{} components", all.len()))?;
    let remote = refs.take(component.object).context("the driver")?;
    let driver = remote.component(&driver::ABILITIES, &component.implements)?;
    Ok(driver::Handle::new(driver))
}

/// A key does not know how heph reached the driver that made the def: it is the one that the driver gives
/// linked in. `plugin-host` has the same test for the native link.
#[test]
fn defs_equal_across_links() {
    let side = side_of::<Library<Defines>>();
    let handshake = heph::shake(&side, &Arc::default()).expect("a handshake");
    let created = handshake.create::<plugin_op::Create, _>(request, one_driver);
    let (_open, driver) = block_on(created).expect("a plugin");

    let spec = asked::spec();
    let parse = driver.parse(pb::ParseRequest {
        target_spec: target_spec_to_pb(&spec).expect("a spec").into(),
        ..Default::default()
    });
    let parsed = block_on(parse).expect("an answer").target_def;
    let apply = driver.apply_transitive(pb::ApplyTransitiveRequest {
        target_def: parsed.clone(),
        transitive: sandbox_to_pb(&spec.transitive).expect("a sandbox").into(),
        ..Default::default()
    });
    let applied = block_on(apply).expect("an answer").target_def;
    let over = [parsed, applied].map(|def| def.into_option().expect("a def"));

    let linked_in = block_on(asked::asked(&OVER_A_PIPE));
    asked::assert_same(&over, &linked_in.expect("the driver's own"));
}

/// A plugin written with the SDK. One that says that it needs its files is refused before it is built.
/// One that only asks is told that the link is why.
#[test]
fn a_plugin_over_the_pipe_has_no_files() {
    let side = side_of::<Library<Needs>>();
    let refused = heph::shake(&side, &Arc::default()).expect_err("a refusal");
    assert_eq!(
        refused.message,
        "plugin \"fixture\" needs \"plugin.assets\", which its connection to heph does not carry."
    );
    assert_eq!(refused.reason, Reason::HostLacksFeature);
    drop(side);

    let side = side_of::<Library<Asks>>();
    let handshake = heph::shake(&side, &Arc::default()).expect("a handshake");
    let created = handshake.create::<plugin_op::Create, ()>(request, |_| Ok(()));
    let why = block_on(created).err();
    let why = format!("{:#}", why.expect("it has no files"));
    let says = "reading asset \"tool\": the plugin's connection cannot carry `plugin.assets`: a \
                plugin cannot read the assets that its manifest lists; an upgrade of heph or of the \
                plugin does not help";
    assert!(why.contains(says), "{why}");
}

/// Natively each of them connects. Both sides are of one build, so nobody has to upgrade.
#[test]
fn a_plugin_that_needs_what_the_pipe_lacks_is_refused() {
    fn refused<const FEATURE: usize>() {
        let side = side_of::<Needy<FEATURE>>();
        let refused = heph::shake(&side, &Arc::default()).expect_err("a refusal");
        let name = LINKED[FEATURE].name;
        assert_eq!(
            refused.message,
            format!(
                "plugin \"fixture\" needs \"{name}\", which its connection to heph does not carry."
            )
        );
        assert_eq!(refused.reason, Reason::HostLacksFeature);
        assert_eq!(refused.feature.as_deref(), Some(name));
        assert_eq!(refused.upgrade, None);
        eventually("the end of the plugin", || plugin::alive() == 0);
    }
    refused::<0>();
    refused::<1>();
    refused::<2>();
}
