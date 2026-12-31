//! Tests what the SDK does for a relay, from heph's side. No guest starts here, so the messages can be
//! any bytes.

use super::*;
use crate::serve::{CreateCx, Exported, Library, Plugin, PluginDef};
use futures::executor::block_on;
use futures::future::BoxFuture;
use host_api::{GuestFiles, RequiresError};
use plugin_abi::agree::{Offer, PluginId};
use plugin_abi::capi::Entry;
use plugin_abi::link::ConnectError;
use plugin_abi::op::Arrived as _;
use plugin_abi::protocol::ops::plugin::op::Create;
use plugin_abi::protocol::{features, heph_hello};
use plugin_abi::session::{Limits, Open, Protocol as _};
use std::sync::Mutex;
use std::sync::mpsc::{Receiver, Sender, channel};

/// Not a valid hello, and not UTF-8. Code that reads a hello on its way would fail on it.
const HEPHS: &[u8] = b"\xff\0heph's";
const GUESTS: &[u8] = b"\xfe\0a guest's";

/// Sends a message when it is dropped.
struct Told(Sender<()>);

impl Drop for Told {
    fn drop(&mut self) {
        // The test may have dropped the receiver already.
        let _nobody = self.0.send(());
    }
}

impl Object for Told {}

/// An object, and a receiver that gets a message when the last reference to the object is dropped.
fn told() -> (Arc<dyn Object>, Receiver<()>) {
    let (tell, heard) = channel();
    (Arc::new(Told(tell)), heard)
}

/// What the relay's `open` does next.
type Next = Box<dyn FnOnce(GuestFiles, HephEnd) -> Opening + Send>;
type Opening = BoxFuture<'static, anyhow::Result<GuestEnd>>;
static NEXT: Mutex<Option<Next>> = Mutex::new(None);
/// A test holds this while it uses [`NEXT`].
static ONE: Mutex<()> = Mutex::new(());

struct Passes;

#[async_trait::async_trait]
impl Relay for Passes {
    fn info(&self) -> RelayInfo {
        RelayInfo::new("passes", "a level", &[features::PLUGIN_ASSETS.name])
    }

    fn check_requires(&self, _: &str, _: &serde_json::Value) -> Result<(), RequiresError> {
        Err(RequiresError::Unmet("requires more".to_owned()))
    }

    async fn open(&self, guest: GuestFiles, heph: HephEnd) -> anyhow::Result<GuestEnd> {
        let next = NEXT.lock().expect("the next one").take();
        next.expect("a test that says how")(guest, heph).await
    }
}

struct Toy;

impl Exported for Toy {
    const DEF: PluginDef = PluginDef::new(|_: CreateCx| Ok(Plugin::new().relay(Arc::new(Passes))));
    const SOFTWARE: &'static str = "toy 1.2.3";
}

/// The open plugin, the declaration of its host, and heph's handle to that host.
fn host() -> (Open, pb::HostDecl, host::Handle) {
    let id = PluginId {
        name: "toy".to_owned(),
        ..PluginId::default()
    };
    let full = heph_hello("heph").expect("a hello");
    let entry = Entry::of::<Library<Toy>>();
    let offer = Offer {
        full: &full,
        features: features::ALL,
        switches: &Default::default(),
        over: PluginProtocol::over(entry.link()),
    };
    let nothing = |arrived: session::Arrived<'_>| arrived.unknown();
    let connect = |hello: &[u8], root, error| entry.connect(hello, root, error);
    let limits = Limits::default();
    let connected =
        session::connect::<PluginProtocol, _, ConnectError>(&id, &offer, &limits, nothing, connect);
    let there = |path: &str| Some(path.to_owned());
    let create = |agreed: [u8; 16]| pb::CreateRequest {
        agreed: Some(agreed.into()),
        config: pb::CreateConfig {
            name: there("toy"),
            workspace_root: there("/workspace"),
            state_dir: there("/state"),
            ..Default::default()
        }
        .into(),
        ..Default::default()
    };
    let created =
        connected
            .expect("a connection")
            .create::<Create, _>(create, |(mut reply, mut refs)| {
                let host = reply.components.pop().context("a component")?;
                let remote = refs.take(host.object)?;
                let remote = remote.component(&host::ABILITIES, &host.implements)?;
                Ok((host.kind.context("its kind")?, host::Handle::new(remote)))
            });
    let (open, (kind, handle)) = block_on(created).expect("a plugin");
    let pb::component::Kind::Host(decl) = kind else {
        panic!("{kind:?}")
    };
    (open, *decl, handle)
}

fn request(heph: Arc<dyn Object>) -> (pb::OpenRequest, Refs) {
    let mut refs = Refs::default();
    let entry = |kind: &str| pb::open_request::Entry {
        kind: Some(kind.to_owned()),
        asset: Some("code".to_owned()),
        ..Default::default()
    };
    let request = pb::OpenRequest {
        hello: Some(HEPHS.to_vec()),
        heph: Some(refs.push(Own::from(heph))),
        plugin: Some("guest".to_owned()),
        requires: Some("1".to_owned()),
        entries: ["drivers", "kinds_of_a_later_heph"].map(entry).into(),
        ..Default::default()
    };
    (request, refs)
}

fn next(opens: impl FnOnce(GuestFiles, HephEnd) -> Opening + Send + 'static) {
    let before = NEXT.lock().expect("the next one").replace(Box::new(opens));
    assert!(before.is_none());
}

#[test]
fn a_relay_says_what_it_is() {
    let (_open, decl, handle) = host();
    let expected = pb::HostDecl {
        requires_summary: Some("a level".to_owned()),
        runs: Some(pb::host_decl::EveryKind::default().into()),
        carries: vec!["plugin.assets".to_owned()],
        answers_for_guests: Some(false),
        ..Default::default()
    };
    assert_eq!(decl, expected);
    let request = pb::CheckRequiresRequest {
        plugin: Some("guest".to_owned()),
        requires: Some("1".to_owned()),
        ..Default::default()
    };
    let said = block_on(handle.check_requires(request)).expect("an answer");
    let unmet = pb::check_requires_reply::Answer::Unmet("requires more".to_owned());
    assert_eq!(said.answer, Some(unmet));
}

/// Entries of kinds that this SDK does not know arrive too. Only the guest and heph need to know them.
#[test]
fn both_hellos_arrive_byte_for_byte() {
    let _one = ONE.lock().expect("the only test");
    let (_open, _, handle) = host();
    let (seen, sees) = channel();
    for accepts in [true, false] {
        let seen = seen.clone();
        let (theirs, theirs_gone) = told();
        next(move |guest, heph| {
            let entries = guest.keyed_entries().map(|(kind, _)| kind.to_owned());
            let entries: Vec<_> = entries.collect();
            seen.send((heph.hello, entries)).expect("the test");
            let root = accepts.then_some(theirs);
            Box::pin(async move { Ok(GuestEnd::new(GUESTS.to_vec(), root)) })
        });
        let (hephs, hephs_gone) = told();
        let (request, refs) = request(hephs);
        let (reply, mut refs) = block_on(handle.open(request, refs)).expect("an answer");
        assert_eq!(reply.hello.as_deref(), Some(GUESTS));
        assert_eq!(reply.root.is_some(), accepts);
        let (hello, entries) = sees.recv().expect("it was opened");
        assert_eq!(hello, HEPHS);
        assert_eq!(entries, ["drivers", "kinds_of_a_later_heph"]);
        if accepts {
            assert!(theirs_gone.try_recv().is_err(), "heph has it");
            drop(refs.take(reply.root).expect("the guest's root"));
        }
        theirs_gone.recv().expect("nobody has it");
        hephs_gone.recv().expect("the relay kept nothing of it");
    }
}

/// heph gives up while `open` runs: it cancels the call, or drops it.
#[test]
fn an_open_that_is_given_up_leaves_nothing() {
    let _one = ONE.lock().expect("the only test");
    let (_open, _, handle) = host();
    for cancels in [true, false] {
        let (begun, begins) = channel();
        let (started, started_gone) = told();
        next(move |_, heph| {
            Box::pin(async move {
                let _all = (heph, started);
                begun.send(()).expect("the test");
                std::future::pending().await
            })
        });
        let (hephs, hephs_gone) = told();
        let (request, refs) = request(hephs);
        let mut opened = handle.open(request, refs);
        // The first poll sends the call, and the files are read before the author's code runs. So
        // another thread must poll the call while this one waits for that code to begin.
        std::thread::scope(|threads| {
            let (stop, stops) = futures::channel::oneshot::channel::<()>();
            let opened = threads.spawn(move || {
                let open = async {
                    let first = select(&mut opened, stops).await;
                    assert!(matches!(first, Either::Right(_)), "it ended by itself");
                    if cancels {
                        opened.cancel(session::cancel::Reason::Request);
                        let why = opened.await.map(drop).expect_err("cancelled");
                        assert!(hplugin::error::is_cancelled(&why), "{why:#}");
                    }
                };
                block_on(open);
            });
            begins.recv().expect("it runs");
            stop.send(()).expect("it waits");
            opened.join().expect("no panic");
        });
        started_gone.recv().expect("the author's future has ended");
        hephs_gone.recv().expect("heph's root is free");
    }
}
