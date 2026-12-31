//! `create`: what each side may send and serve before it, and what is refused after it failed.

use super::handshake::{Accept, Narrow, Sides, Toy};
use super::ops::executor::op::NoteDep;
use super::ops::plugin::op::Create;
use super::session::{Answer, Arrived, Cx, Handshake, Open, Own, Refs};
use super::setup::{Nothing, Objects, SCHEMA, block_on, connect, line, polled_again, without};
use super::{features, pb};
use buffa::Message as _;
use plugin_abi::agree::{Reason, Refused};
use plugin_abi::feature::Why;
use plugin_abi::link::{self, Connection, Failure, Message, Object, PortFns, Ref};
use plugin_abi::op::{Arrived as _, Op, Remote as _, Starts as _};
use std::future::Future;
use std::pin::pin;
use std::sync::atomic::{AtomicUsize, Ordering};
use std::sync::{Arc, Barrier, Mutex};
use std::task::{Context, Waker};

const NOT_YET: &str = "the connection is not open yet";
pub const SHUT: &str = "the connection is shut: `create` failed";
const BROKEN_HEPH: &str = "this heph is broken: it and the plugin agreed on different things";
const BROKEN_PLUGIN: &str = "plugin \"toy\" is not a usable heph plugin: it and this heph agreed on \
                             different things. Use another release of \"toy\", or report this to its \
                             author. If you build it yourself, correct it and rebuild it.";

pub fn request(agreed: [u8; 16]) -> pb::CreateRequest {
    pb::CreateRequest {
        agreed: Some(agreed.into()),
        ..Default::default()
    }
}

/// A reply to `create` with this many hooks.
pub fn reply(agreed: &[u8], hooks: u32) -> pb::CreateReply {
    let hook = |object| {
        let mut component = pb::Component::default().with_object(object);
        component.kind = Some(pb::HookDecl::default().into());
        component
    };
    pb::CreateReply {
        agreed: Some(agreed.to_vec()),
        components: (0..hooks).map(hook).collect(),
        ..Default::default()
    }
}

/// Serves `create` with one hook, and `note_dep`. It counts the ops that reach it.
fn route(
    objects: &Arc<Objects>,
    served: &Arc<AtomicUsize>,
) -> impl Fn(Arrived<'_>) -> Answer + Send + Sync + 'static {
    let (objects, served) = (objects.clone(), served.clone());
    move |arrived| {
        served.fetch_add(1, Ordering::Relaxed);
        if arrived.op() == NoteDep::ID {
            return note_dep(arrived);
        }
        arrived.start::<Create>(|_, cx, answer| {
            let created = (reply(&cx.line().agreed(), 1), objects.refs(cx.line(), 1));
            answer.with(async move { Ok(created) })
        })
    }
}

fn note_dep(arrived: Arrived<'_>) -> Answer {
    arrived.call::<NoteDep>(|_, _| Ok(pb::NoteDepReply::default()))
}

/// A connection to an object of this process that has no session on the caller's side.
pub struct Raw(Connection);

impl Raw {
    fn of(object: Arc<dyn Object>) -> Self {
        Self(connect(object, Arc::new(Nothing)))
    }

    /// The text of the error, if it is one.
    fn told(answer: Result<Message, Failure>) -> Result<Message, String> {
        answer.map_err(|failure| match failure {
            Failure::Error(message) => {
                let error = (SCHEMA.read_error)(&message.data, &without(&[]));
                format!("{error:#}")
            }
            failure => failure.to_string(),
        })
    }

    pub fn note_dep(&self) -> Result<Message, String> {
        let peer = self.0.peer();
        Self::told(peer.call(NoteDep::ID, &[], link::Refs::none()))
    }

    fn create(&self, request: &[u8]) -> Result<Message, String> {
        self.create_with(request, link::Refs::none())
    }

    fn create_with(&self, request: &[u8], refs: link::Refs) -> Result<Message, String> {
        Self::told(block_on(self.0.peer().start(Create::ID, request, refs)))
    }
}

/// heph's side of the handshake, and a second connection to heph's root object.
pub fn shake(sides: &Sides, accept: Accept) -> (Handshake, Raw) {
    let mut root = None;
    let shaken = sides.open_with::<Toy>(accept, note_dep, |object| {
        root = Some(Raw::of(object.clone()));
    });
    (shaken.expect("a handshake"), root.expect("a root"))
}

pub fn create(handshake: Handshake) -> anyhow::Result<(Open, Refs)> {
    let check = |(_, refs): (_, Refs)| Ok(refs);
    block_on(handshake.create::<Create, _>(request, check))
}

/// The plugin's root as `accept` makes it, for a heph that said `hello`.
fn plugin_root(sides: &Sides, accept: Accept) -> Raw {
    let answer = accept(&sides.heph.encode(), PortFns::default());
    Raw::of(answer.root.expect("a root"))
}

pub fn sides() -> Sides {
    Sides::newest()
}

/// The digest of the agreement between two sides that both have everything.
fn agreed() -> [u8; 16] {
    let sides = sides();
    let (handshake, _) = shake(&sides, sides.serving::<Toy>(|arrived| arrived.unknown()));
    handshake.agreement().agreed().digest()
}

#[test]
fn heph_opens_in_two_steps() {
    let sides = sides();
    // The plugin calls heph inside `create`, because a plugin logs and asks for assets there.
    let during = Arc::new(Mutex::new(None));
    let asked = during.clone();
    let accept = sides.serving::<Toy>(move |arrived| {
        let asked = asked.clone();
        arrived.start::<Create>(move |_, cx: Cx, answer| {
            answer.with(async move {
                polled_again().await;
                let noted = cx.peer().call::<NoteDep>(pb::NoteDepRequestView::default());
                *asked.lock().expect("a lock") = Some(noted.is_ok());
                Ok((reply(&cx.line().agreed(), 0), Refs::default()))
            })
        })
    });
    let mut before = None;
    let handshake = sides.open_with::<Toy>(accept, note_dep, |root| {
        let root = Raw::of(root.clone());
        assert_eq!(root.note_dep().expect_err("no agreement"), NOT_YET);
        before = Some(root);
    });
    let (handshake, root) = (handshake.expect("a handshake"), before.expect("a root"));
    assert_eq!(root.note_dep().expect_err("nothing was sent"), NOT_YET);
    let (open, _) = create(handshake).expect("a connection");
    assert_eq!(*during.lock().expect("a lock"), Some(true));
    root.note_dep().expect("it is open");
    // Only the handshake may send `create`.
    let again = open.root().start::<Create>(request(agreed()));
    let refused = block_on(again).expect_err("a refusal");
    assert_eq!(
        refused.to_string(),
        "`plugin.create` is only sent to open a connection"
    );
    drop((open, root));
    assert_eq!(sides.roots.held(), 0);
}

#[test]
fn an_open_connection_goes_both_ways() {
    let (sides, objects, served) = (sides(), Arc::default(), Arc::default());
    let accept = sides.serving::<Toy>(route(&objects, &served));
    let (handshake, _root) = shake(&sides, accept);
    let (open, mut refs) = create(handshake).expect("a connection");
    let hook = refs.take(Some(0)).expect("a hook");
    let noted = open
        .root()
        .call::<NoteDep>(pb::NoteDepRequestView::default());
    noted.expect("a reply");
    assert_eq!((objects.held(), served.load(Ordering::Relaxed)), (1, 2));
    drop((hook, open));
    assert_eq!(objects.held(), 0);
}

/// heph cannot use a component of the reply while the check runs. If the check fails, the connection
/// closes.
#[test]
fn the_check_comes_before_the_connection_is_open() {
    let (sides, objects, served) = (sides(), Arc::default(), Arc::default());
    let accept = sides.serving::<Toy>(route(&objects, &served));
    let (handshake, root) = shake(&sides, accept);
    let judge = |(_, mut refs): (_, Refs)| -> anyhow::Result<()> {
        let hook = refs.take(Some(0))?;
        let early = hook.call::<NoteDep>(pb::NoteDepRequestView::default());
        assert_eq!(early.expect_err("too early").to_string(), NOT_YET);
        anyhow::bail!("a wrong component")
    };
    let failed = block_on(handshake.create::<Create, _>(request, judge));
    assert_eq!(
        failed.expect_err("a failure").to_string(),
        "a wrong component"
    );
    assert_eq!(root.note_dep().expect_err("it is shut"), SHUT);
    drop(root);
    assert_eq!((sides.roots.held(), objects.held()), (0, 0));
}

#[test]
fn an_abandoned_create_closes_the_connection() {
    let sides = sides();
    let accept = sides.serving::<Toy>(|arrived| {
        arrived.start::<Create>(|_, _, answer| answer.with(std::future::pending()))
    });
    let (handshake, root) = shake(&sides, accept);
    {
        let mut creating = pin!(handshake.create::<Create, _>(request, |_| Ok(())));
        let mut cx = Context::from_waker(Waker::noop());
        assert!(creating.as_mut().poll(&mut cx).is_pending());
        root.note_dep().expect("it is served meanwhile");
    }
    assert_eq!(root.note_dep().expect_err("it is shut"), SHUT);
    drop(root);
    assert_eq!(sides.roots.held(), 0);
}

/// Answers every op with these bytes and one hook.
struct Says(Vec<u8>, Own);

impl Object for Says {
    fn start(self: Arc<Self>, _: u32, _: link::Request<'_>, _: &link::Start) -> link::Started {
        let hook = Ref::Local(self.1.clone().into_object());
        let refs: link::Refs = [hook].into_iter().collect();
        link::Started::Ready(Ok(Message::new(self.0.clone(), refs)))
    }
}

/// The error that heph finds in a reply to `create` with these bytes.
fn heph_finds(bytes: &[u8]) -> Option<anyhow::Error> {
    let (sides, objects) = (sides(), Objects::default());
    let says = Says(bytes.to_vec(), objects.own(&line()));
    let hello = sides.plugin.encode();
    let accept: Accept = Box::new(move |_, _| link::Answer {
        hello,
        root: Some(Arc::new(says)),
    });
    let (handshake, root) = shake(&sides, accept);
    match create(handshake) {
        Ok(_open) => {
            root.note_dep().expect("it is open");
            None
        }
        Err(error) => {
            assert_eq!(root.note_dep().expect_err("it is shut"), SHUT);
            drop(root);
            assert_eq!((sides.roots.held(), objects.held()), (0, 0));
            Some(error)
        }
    }
}

/// The error that the plugin finds in a request of `create` with these bytes.
fn plugin_finds(bytes: &[u8]) -> Option<String> {
    let (sides, objects, served) = (sides(), Arc::default(), Arc::default());
    let root = plugin_root(&sides, sides.serving::<Toy>(route(&objects, &served)));
    assert_eq!(
        root.note_dep().expect_err("nothing before `create`"),
        NOT_YET
    );
    let error = root.create(bytes).err();
    if error.as_deref() == Some(BROKEN_HEPH) {
        // The connection stays shut, even for a correct `create`.
        assert_eq!(root.note_dep().expect_err("it is shut"), SHUT);
        assert_eq!(
            root.create(&request(agreed()).encode_to_vec())
                .expect_err("shut"),
            SHUT
        );
        assert_eq!(served.load(Ordering::Relaxed), 0, "it got to the route");
    }
    error
}

#[test]
fn mismatch_fails_create() {
    // heph finds the mismatch in the reply.
    let error = heph_finds(&reply(&[7; 16], 1).encode_to_vec()).expect("a mismatch");
    let refused = error.downcast_ref::<Refused>().expect("a refusal");
    assert_eq!(
        (refused.reason, &*refused.message),
        (Reason::Broken, BROKEN_PLUGIN)
    );

    // The plugin finds the mismatch in the request, and ends the objects that came with it.
    let error = plugin_finds(&request([7; 16]).encode_to_vec());
    assert_eq!(error.as_deref(), Some(BROKEN_HEPH));
    let (sides, objects) = (sides(), Objects::default());
    let root = plugin_root(&sides, sides.serving::<Toy>(|arrived| arrived.unknown()));
    let own = objects.own(&line()).into_object();
    let refs: link::Refs = [Ref::Local(own)].into_iter().collect();
    root.create_with(&[], refs).expect_err("a mismatch");
    assert_eq!(objects.held(), 0);

    // Both sides are correct here, but something between them edits heph's hello. So the plugin
    // agrees on less than heph does.
    let mut edited = sides.heph.clone();
    edited.provides.retain(|name| name != "target.timeout");
    let accept = sides.serving::<Toy>(route(&Arc::default(), &Arc::default()));
    let accept: Accept = Box::new(move |_, functions| accept(&edited.encode(), functions));
    let (handshake, root) = shake(&sides, accept);
    let error = create(handshake).map(drop).expect_err("a mismatch");
    assert_eq!(error.to_string(), BROKEN_HEPH);
    assert_eq!(root.note_dep().expect_err("it is shut"), SHUT);
}

#[test]
fn agreed_is_read_first_and_alone() {
    let bytes = |value: &[u8]| [&[1 << 3 | 2, value.len() as u8], value].concat();
    let (good, wrong) = (bytes(&agreed()), bytes(&[7; 16]));
    let varint = vec![1 << 3, 1];
    let components = &reply(&[], 1).encode_to_vec()[2..];
    let mismatches = [
        ("missing", vec![]),
        ("wrong", wrong.clone()),
        ("the last one is wrong", [&good[..], &wrong].concat()),
        ("bytes then a varint", [&good[..], &varint].concat()),
        ("a varint then bytes", [&varint[..], &good].concat()),
        ("0 bytes", bytes(&[])),
        ("15 bytes", bytes(&agreed()[..15])),
        ("17 bytes", bytes(&[&agreed()[..], &[0]].concat())),
        ("cut short", good[..17].to_vec()),
        (
            "cut short behind a good one",
            [&good[..], &good[..17]].concat(),
        ),
        (
            "another field cut short",
            [&good[..], &[2 << 3 | 2, 9]].concat(),
        ),
        // The other fault is not reported, because the digest is wrong.
        (
            "wrong, and more is wrong",
            [&wrong[..], &[99 << 3 & 0x7f, 1]].concat(),
        ),
    ];
    for (what, message) in mismatches {
        let told = plugin_finds(&message).expect(what);
        assert_eq!(told, BROKEN_HEPH, "{what}");
        let told = heph_finds(&[&message[..], components].concat()).expect(what);
        assert_eq!(told.to_string(), BROKEN_PLUGIN, "{what}");
    }
    for message in [good.clone(), [&wrong[..], &good].concat()] {
        assert_eq!(plugin_finds(&message), None);
        let error = heph_finds(&[&message[..], components].concat());
        assert!(error.is_none(), "{error:?}");
    }
    // With the right digest, the rest is checked by the rules of any other message.
    let unknown = [&good[..], &[15 << 3, 1]].concat();
    let told = plugin_finds(&unknown).expect("an unknown field");
    assert!(told.starts_with("the request of plugin.create: "), "{told}");
    let told = heph_finds(&[&unknown[..], components].concat()).expect("an unknown field");
    assert_eq!(told.to_string(), "the reply of plugin.create");
}

/// One connection is one instance of the plugin.
#[test]
fn second_create_is_refused() {
    let (sides, objects, served) = (sides(), Arc::default(), Arc::default());
    let root = plugin_root(&sides, sides.serving::<Toy>(route(&objects, &served)));
    let right = request(agreed()).encode_to_vec();
    let created = root.create(&right).expect("a reply");
    for again in [&right[..], &[]] {
        let told = root.create(again).expect_err("a second one");
        assert_eq!(told, "this connection was created before");
    }
    assert_eq!(served.load(Ordering::Relaxed), 1);
    // The refused `create` does not harm the open connection.
    root.note_dep().expect("it is still open");
    assert_eq!(objects.held(), 1);
    drop(created);
    assert_eq!(objects.held(), 0);
}

/// heph does not use a feature that the link cannot carry. The plugin does not know about the limit, so
/// it may send the feature, and heph accepts it.
#[test]
fn heph_takes_what_it_would_not_send() {
    let sides = sides();
    let accept = sides.serving::<Toy>(route(&Arc::default(), &Arc::default()));
    let handshake = sides.open_with::<Narrow>(accept, note_dep, |_| ());
    let (open, refs) = create(handshake.expect("a handshake")).expect("a hook is taken");
    assert_eq!(plugin_abi::positions::Refs::len(&refs), 1);
    let root = open.root();
    let sending = &root.terms().features;
    let why = |feature| sending.absent(feature).map(|absent| absent.why);
    assert_eq!(why(&features::HOOK), Some(Why::HostCannotCarry));
    assert_eq!(why(&features::DRIVER), None);
}

/// Two `create` ops arrive at once. The first one decides, and the other one changes nothing.
#[test]
fn second_create_at_the_same_time_is_refused() {
    let sides = sides();
    let right = request(agreed()).encode_to_vec();
    // A long message without a digest. The plugin needs time to find that out, which makes an
    // overlap likely.
    let wrong = [0x10, 0].repeat(if cfg!(miri) { 20 } else { 50_000 });
    for _ in 0..if cfg!(miri) { 5 } else { 50 } {
        let accept = sides.serving::<Toy>(route(&Arc::default(), &Arc::default()));
        let root = plugin_root(&sides, accept);
        let both = Barrier::new(2);
        let [created, broken] = std::thread::scope(|scope| {
            let create = |bytes| {
                let (both, root) = (&both, &root);
                scope.spawn(move || {
                    both.wait();
                    root.create(bytes).map(drop)
                })
            };
            let threads = [create(&right[..]), create(&wrong)];
            threads.map(|thread| thread.join().expect("it does not panic"))
        });
        if created.is_ok() {
            assert_eq!(broken, Err("this connection was created before".into()));
            root.note_dep().expect("it is still open");
        } else {
            assert_eq!(broken, Err(BROKEN_HEPH.into()));
            assert_eq!(created, Err(SHUT.into()));
        }
    }
}
