//! A guest that is slow to start: heph's log says that it waits, while it does.

use super::hosted::{entries, hosts, known_as};
use super::kept::Late;
use super::*;
use plugin_abi::agree::PluginId;
use plugin_abi::link::{self, Link, PortFns};
use plugin_abi::protocol::ops::{host, plugin};
use plugin_abi::protocol::{PluginProtocol, pb, plugin_hello};
use plugin_abi::session::{self, Cx, Limits, Refs};
use plugin_runtime::components::host::RemoteHost;
use plugin_runtime::load::linked;
use serde_json::json;
use tokio::sync::Semaphore;

/// What heph's log has of the guest `name`, in order: `still starting`, and `opened` or `not opened`
/// once its host has answered.
fn said(name: &str) -> Vec<&'static str> {
    let lines = LINES.lock().expect("the lines");
    let waits = format!("still starting plugin {name:?} on host ");
    let opened = format!("host.open plugin={name} ");
    let said = lines.iter().filter_map(|(level, _, line)| {
        if line.starts_with(&waits) {
            assert_eq!(*level, Level::INFO);
            return Some("still starting");
        }
        let line = line.strip_prefix(&opened)?;
        Some(match line.contains("opened=true") {
            true => "opened",
            false => "not opened",
        })
    });
    said.collect()
}

async fn until_said(name: &str, last: &[&str]) {
    let says = async {
        while !said(name).ends_with(last) {
            tokio::time::sleep(Duration::from_millis(1)).await;
        }
    };
    let says = tokio::time::timeout(LONG, says).await;
    assert!(says.is_ok(), "{:?}", said(name));
}

/// Starts the guest `name` of `code` on a thread of its own, and is told at once if that takes longer
/// than no time at all.
fn starts(
    host: &Arc<RemoteHost>,
    name: &str,
    code: &str,
) -> tokio::task::JoinHandle<anyhow::Result<()>> {
    let (load, all) = known_as(name, code, &Default::default());
    let (host, on) = (host.clone(), Handle::current());
    tokio::task::spawn_blocking(move || {
        let _all = all;
        let started = host.guest_slow_after(&load, &json!(1), &entries(), on, Duration::ZERO);
        started.map(drop)
    })
}

/// `create` is at its gate once the host has opened the guest, and a line that comes then is of it.
#[tokio::test(flavor = "multi_thread")]
async fn a_slow_create_of_a_guest_is_named() {
    listen();
    let (host, _own) = hosts(&Default::default());
    let late = Late::new();
    let code = format!("waits_at {}", late.file().display());
    let started = starts(&Arc::new(host), "slow_to_create", &code);
    late.begins().await;
    until_said("slow_to_create", &["opened", "still starting"]).await;
    late.heard().await;
    started.await.expect("no panic").expect("a guest");
}

/// Lets [`Gated`] say that it opens nothing.
static GOES_ON: Semaphore = Semaphore::const_new(0);

/// Lets [`Gated`] say that it can run a plugin.
static ANSWERS: Semaphore = Semaphore::const_new(0);

/// A host that can run every plugin and opens none, and says so once it may. It is by hand, since
/// nothing of an [`Adapter`](plugin_sdk::host::Adapter)'s author runs in `open`.
struct Gated;

impl host::Host for Gated {
    type Abilities = ();

    async fn check_requires(
        &self,
        _: pb::CheckRequiresRequest,
        _: Cx,
    ) -> anyhow::Result<pb::CheckRequiresReply> {
        let _answers = ANSWERS.acquire().await?;
        let fits = pb::check_requires_reply::Fits::default();
        Ok(pb::CheckRequiresReply {
            answer: Some(fits.into()),
            ..Default::default()
        })
    }

    async fn open(
        &self,
        _: pb::OpenRequest,
        _: Refs,
        _: Cx,
    ) -> anyhow::Result<(pb::OpenReply, Refs)> {
        let _goes_on = GOES_ON.acquire().await?;
        anyhow::bail!("it opens nothing")
    }
}

/// The plugin that has it.
struct ByHand;

impl ByHand {
    fn id() -> PluginId {
        PluginId {
            name: "by_hand 1".to_owned(),
            ..PluginId::default()
        }
    }
}

impl plugin::Plugin for ByHand {
    async fn create(
        &self,
        _: pb::CreateRequest,
        cx: Cx,
    ) -> anyhow::Result<(pb::CreateReply, Refs)> {
        let served = host::Entry::new("gated", Gated).serve(&cx.terms().features);
        let line = cx.line();
        let own = line.serve_component(&host::ABILITIES, &served.implements, served.route)?;
        let mut refs = Refs::default();
        let decl = pb::HostDecl {
            runs: Some(pb::host_decl::EveryKind::default().into()),
            ..Default::default()
        };
        let component = pb::Component {
            name: Some(served.name),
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
        let root = Arc::new(Self);
        let route = move |arrived: session::Arrived<'_>| plugin::route(&root, arrived);
        let limits = Limits::default();
        session::accept::<PluginProtocol>(&own, &Self::id(), &limits, theirs, functions, route)
    }

    fn refuse(why: &str) -> Vec<u8> {
        session::refuse(&plugin_hello("by_hand 1", &[]).expect("a hello"), why)
    }

    fn error(text: &str) -> Vec<u8> {
        session::encode_error::<PluginProtocol>(text)
    }
}

#[tokio::test(flavor = "multi_thread")]
async fn a_slow_open_of_a_guest_is_named() {
    listen();
    let home = tempfile::tempdir().expect("a home");
    let own = linked::<ByHand>(&given("by_hand", home.path()), Handle::current());
    // Kept: a host alone does not keep its plugin's processes, and then opens nothing.
    let mut own = own.expect("a plugin");
    let host = own.hosts.remove(0);
    let started = starts(&Arc::new(host), "slow_to_open", "runs");
    until_said("slow_to_open", &["still starting"]).await;
    GOES_ON.add_permits(1);
    let why = started.await.expect("no panic").expect_err("no guest");
    let why = format!("{why:#}");
    assert!(why.ends_with("it opens nothing"), "{why}");
    assert_eq!(said("slow_to_open"), ["still starting", "not opened"]);
}

/// The first question to a host, which is asked before it opens anything.
#[tokio::test(flavor = "multi_thread")]
async fn a_host_that_is_slow_to_say_what_it_can_run_is_named() {
    listen();
    let home = tempfile::tempdir().expect("a home");
    let own = linked::<ByHand>(&given("by_hand", home.path()), Handle::current());
    let host = Arc::new(own.expect("a plugin").hosts.remove(0));
    let asked = tokio::task::spawn_blocking({
        let host = host.clone();
        move || host.check_requires_slow_after("slow_to_fit", &json!(1), Duration::ZERO)
    });
    until_said("slow_to_fit", &["still starting"]).await;
    ANSWERS.add_permits(1);
    asked.await.expect("no panic").expect("it fits");
    assert_eq!(said("slow_to_fit"), ["still starting"]);
    let line = r#"still starting plugin "slow_to_fit" on host "by_hand.gated""#;
    let lines = LINES.lock().expect("the lines").clone();
    assert!(lines.iter().any(|(_, _, said)| said == line), "{lines:?}");

    let in_time = host.check_requires("fits_in_time", &json!(1));
    in_time.expect("it fits");
    assert_eq!(said("fits_in_time"), [""; 0]);
}
