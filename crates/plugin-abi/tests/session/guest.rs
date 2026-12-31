//! Two sessions over one connection: the session of a guest beside the session of its host.
//!
//! The toy protocol has no ops for a host, so two others stand in on the host's root. `driver.parse`
//! brings the host heph's root for a guest, and `executor.result` gives heph the guest's root.

use super::create::{SHUT, create, reply, request};
use super::features;
use super::handshake::{Sides, Toy, hello, id};
use super::ops::driver::op::Parse;
use super::ops::executor::op::{NoteDep, Result as Results};
use super::ops::heph::op::Log;
use super::ops::plugin::op::Create;
use super::pb;
use super::session::{self, Answer, Arrived, Connected, Cx, Handshake, Limits, NotConnected};
use super::session::{Open, OpenError, Own, Protocol as _, Refs, Remote};
use super::setup::{Objects, block_on};
use plugin_abi::agree::{Over, Reason, Refused};
use plugin_abi::feature::Side;
use plugin_abi::link::{self, ConnectError, Failure, Link, Object};
use plugin_abi::op::{Arrived as _, Encoded, Op as _, Remote as _, Starts as _};
use std::sync::atomic::{AtomicUsize, Ordering};
use std::sync::{Arc, Barrier, Mutex, MutexGuard, PoisonError, mpsc};

const ENDED: &str = "the connection is shut: heph has ended this plugin";

fn locked<T>(mutex: &Mutex<T>) -> MutexGuard<'_, T> {
    mutex.lock().unwrap_or_else(PoisonError::into_inner)
}

/// A host that carries everything that its own link carries.
fn over() -> Over<'static> {
    Toy::over(Link::C { layer: 1 })
}

/// What the host's plugin does with heph's root for a guest.
type Opens = Box<dyn FnOnce(Remote) -> anyhow::Result<link::Answer> + Send>;

/// The host's plugin.
#[derive(Default)]
struct Hosting {
    /// How it opens the next guest.
    next: Mutex<Option<Opens>>,
    /// The root of the guest that it has opened.
    root: Mutex<Option<Own>>,
    /// How many calls its own root got.
    called: AtomicUsize,
}

impl Hosting {
    fn route(self: &Arc<Self>, arrived: Arrived<'_>) -> Answer {
        let hosting = self.clone();
        match arrived.op() {
            NoteDep::ID => note_dep(arrived, |_| {
                hosting.called.fetch_add(1, Ordering::Relaxed);
            }),
            Parse::ID => arrived.start::<Parse>(|(asked, mut refs), _, answer| {
                answer.with(async move {
                    let heph = refs.take(asked.asker.executor)?;
                    let open = locked(&hosting.next).take().expect("a test that says how");
                    *locked(&hosting.root) = open(heph)?.root.map(Own::from);
                    Ok(pb::ParseReply::default())
                })
            }),
            Results::ID => arrived.start::<Results>(|_, cx, answer| {
                answer.with(async move {
                    let root = locked(&hosting.root).take();
                    let artifact = pb::ArtifactView {
                        content: root.is_some().then_some(0),
                        ..Default::default()
                    };
                    let reply = pb::ResultReplyView {
                        artifacts: vec![artifact].into(),
                        ..Default::default()
                    };
                    Ok((Encoded::of(reply, cx.terms())?, root.into_iter().collect()))
                })
            }),
            _ => arrived.start::<Create>(|_, cx, answer| {
                let agreed = cx.line().agreed();
                answer.with(async move { Ok((reply(&agreed, 0), Refs::default())) })
            }),
        }
    }
}

fn note_dep(arrived: Arrived<'_>, told: impl FnOnce(Cx)) -> Answer {
    arrived.call::<NoteDep>(|_, cx| {
        told(cx);
        Ok(pb::NoteDepReply::default())
    })
}

/// Calls an object, whatever it is.
fn call(remote: &Remote) -> anyhow::Result<()> {
    let noted = remote.call::<NoteDep>(pb::NoteDepRequestView::default());
    noted.map(drop)
}

/// A host that heph has open.
struct Host {
    sides: Sides,
    open: Arc<Open>,
    plugin: Arc<Hosting>,
    /// How many calls heph's root for the host got.
    heph_called: Arc<AtomicUsize>,
}

impl Host {
    fn open(sides: Sides) -> Self {
        let (plugin, heph_called) = (Arc::<Hosting>::default(), Arc::<AtomicUsize>::default());
        let (hosting, called) = (plugin.clone(), heph_called.clone());
        let accept = sides.serving::<Toy>(move |arrived| hosting.route(arrived));
        let route = move |arrived: Arrived<'_>| {
            note_dep(arrived, |_| {
                called.fetch_add(1, Ordering::Relaxed);
            })
        };
        let handshake = sides.open_with::<Toy>(accept, route, |_| ());
        let (open, _) = create(handshake.expect("a handshake")).expect("a connection");
        Self {
            sides,
            open: Arc::new(open),
            plugin,
            heph_called,
        }
    }

    fn newest() -> Self {
        Self::open(Sides::newest())
    }

    /// Hands heph's `root` for a guest to the host, which does `opens` with it.
    fn asked(&self, root: Arc<dyn Object>, opens: Opens) -> anyhow::Result<()> {
        *locked(&self.plugin.next) = Some(opens);
        let mut refs = Refs::default();
        let asker = pb::Asker {
            executor: Some(refs.push(Own::from(root))),
            ..Default::default()
        };
        let request = pb::ParseRequest {
            asker: asker.into(),
            ..Default::default()
        };
        block_on(self.open.root().start::<Parse>((request, refs))).map(drop)
    }

    /// Gets the root of the guest that the host has opened.
    fn opened(&self) -> anyhow::Result<Remote> {
        let asked = pb::ResultRequestView::default();
        let (reply, mut refs) = block_on(self.open.root().start::<Results>(asked))?;
        refs.take(reply.artifacts().iter().next().and_then(|a| a.content))
    }

    fn handshake(&self, guest: &Guest) -> Result<Handshake, NotConnected> {
        self.handshake_seeing(guest, |_| ())
    }

    /// heph opens `guest`. `see` gets heph's root for it first.
    fn handshake_seeing(
        &self,
        guest: &Guest,
        see: impl FnOnce(&Arc<dyn Object>),
    ) -> Result<Handshake, NotConnected> {
        let failed = |error| OpenError::Host {
            host: "wasm.module".to_owned(),
            error,
        };
        let connect = |hello: &[u8], root: Arc<dyn Object>, _: link::ErrorEncoder| {
            see(&root);
            self.asked(root, guest.opens(hello)).map_err(failed)?;
            let own = guest.sides.plugin.encode();
            let Ok(root) = self.opened() else {
                let refused = guest.said();
                return Err(ConnectError::Refused { hello: refused }.into());
            };
            Connected::guest(root, self.open.clone(), own).map_err(failed)
        };
        let route = guest.heph();
        guest.sides.reach::<Toy, _, _>(over(), route, connect)
    }

    fn guest(&self, guest: &Guest) -> (Open, Refs) {
        create(self.handshake(guest).expect("a handshake")).expect("a guest")
    }

    /// Checks that the host's own session still works, and that no guest left anything in its
    /// connection.
    #[track_caller]
    fn is_fine(&self) {
        call(&self.open.root()).expect("the host answers");
        assert_eq!(self.sides.roots.held(), 2);
    }
}

/// What both ends of a guest's session did.
#[derive(Default)]
struct Seen {
    /// How many calls heph's root for the guest got, and how many the guest's root got.
    heph: AtomicUsize,
    guest: AtomicUsize,
    /// For each side, the other side's root, as the last call showed it.
    hephs_root: Mutex<Option<Remote>>,
    guests_root: Mutex<Option<Remote>>,
    /// The protocol number that the guest's plugin was served with.
    number: AtomicUsize,
    /// The guest's objects, in the order in which heph ended them.
    ended: Mutex<Vec<&'static str>>,
    /// An object of heph's that the guest's plugin keeps for a task of its own.
    kept: Mutex<Option<Remote>>,
}

impl Seen {
    fn calls(&self) -> (usize, usize) {
        let load = |count: &AtomicUsize| count.load(Ordering::Relaxed);
        (load(&self.heph), load(&self.guest))
    }

    /// heph's root as the guest's plugin has it, and the guest's as heph has it.
    fn roots(&self) -> (Remote, Remote) {
        let take = |root: &Mutex<Option<Remote>>| locked(root).take().expect("a root");
        (take(&self.hephs_root), take(&self.guests_root))
    }
}

/// Records its name in `Seen::ended` when it is dropped.
struct Told(&'static str, Arc<Seen>);
impl Drop for Told {
    fn drop(&mut self) {
        locked(&self.1.ended).push(self.0);
    }
}

/// A plugin that runs on a host. It has one hook.
struct Guest {
    sides: Sides,
    hooks: Arc<Objects>,
    seen: Arc<Seen>,
}

impl Guest {
    fn new(sides: Sides) -> Self {
        Self {
            sides,
            hooks: Arc::default(),
            seen: Arc::default(),
        }
    }

    fn newest() -> Self {
        Self::new(Sides::newest())
    }

    /// How its host opens it, for a heph that says `hello`.
    fn opens(&self, hello: &[u8]) -> Opens {
        let (own, hello) = (self.sides.plugin.clone(), hello.to_vec());
        let (route, limits) = (self.plugin(), Limits::default());
        Box::new(move |heph| {
            session::accept_guest::<Toy>(&own, &id(), &limits, &hello, heph, route)
        })
    }

    /// The hello of a guest that refuses.
    fn said(&self) -> link::Payload {
        session::refuse(&self.sides.plugin, "it does not fit").into()
    }

    /// The guest's root. It calls heph's root inside `create`.
    fn plugin(&self) -> impl Fn(Arrived<'_>) -> Answer + Send + Sync + 'static {
        let (seen, hooks, held) = (
            self.seen.clone(),
            self.hooks.clone(),
            self.sides.roots.hold(),
        );
        let told = Told("root", seen.clone());
        move |arrived| {
            let (_held, _told) = (&held, &told);
            let (seen, hooks) = (seen.clone(), hooks.clone());
            match arrived.op() {
                NoteDep::ID => note_dep(arrived, |_| {
                    seen.guest.fetch_add(1, Ordering::Relaxed);
                }),
                Parse::ID => arrived.start::<Parse>(|(asked, mut refs), _, answer| {
                    answer.with(async move {
                        *locked(&seen.kept) = Some(refs.take(asked.asker.executor)?);
                        Ok(pb::ParseReply::default())
                    })
                }),
                _ => arrived.start::<Create>(|_, cx, answer| {
                    answer.with(async move {
                        super::setup::polled_again().await;
                        call(&cx.peer())?;
                        *locked(&seen.hephs_root) = Some(cx.peer());
                        let number = cx.terms().number as usize;
                        seen.number.store(number, Ordering::Relaxed);
                        let told = Told("hook", seen.clone());
                        let hook = hooks.serving(cx.line(), move |arrived| {
                            let _told = &told;
                            note_dep(arrived, |_| ())
                        });
                        Ok((reply(&cx.line().agreed(), 1), hook.into()))
                    })
                }),
            }
        }
    }

    /// heph's root for the guest.
    fn heph(&self) -> impl Fn(Arrived<'_>) -> Answer + Send + Sync + 'static {
        let seen = self.seen.clone();
        move |arrived| {
            note_dep(arrived, |cx| {
                seen.heph.fetch_add(1, Ordering::Relaxed);
                *locked(&seen.guests_root) = Some(cx.peer());
            })
        }
    }

    #[track_caller]
    fn is_gone(&self) {
        assert_eq!((self.sides.roots.held(), self.hooks.held()), (0, 0));
    }
}

/// One guest is older than its host and one is newer. Both run over the same connection at once.
#[test]
fn a_guest_has_its_own_agreement() {
    let host = Host::open(Sides::new(1..=15, 1..=12));
    let old = Guest::new(Sides::new(1..=15, 3..=9));
    let mut sides = Sides::new(1..=15, 1..=15);
    // The host's session has this feature.
    sides.heph.provides.retain(|name| name != "target.timeout");
    let new = Guest::new(sides);
    let guests = [&old, &new].map(|guest| host.guest(guest));
    let has = |open: &Open, side, name| open.agreement().agreed().is_on(side, name);
    let told = |open: &Open| {
        let number = open.agreement().agreed().number();
        assert_eq!(open.root().terms().number, number);
        let timeout = has(open, Side::Heph, "target.timeout");
        (number, has(open, Side::Heph, "log.target"), timeout)
    };
    assert_eq!(told(&host.open), (12, true, true));
    let [(old_open, mut old_refs), (new_open, mut new_refs)] = guests;
    assert_eq!(told(&old_open), (9, false, true));
    assert_eq!(told(&new_open), (15, true, false));
    let served = |guest: &Guest| guest.seen.number.load(Ordering::Relaxed);
    assert_eq!((served(&old), served(&new)), (9, 15));
    // An object that a guest's message brings belongs to the guest's line, not to the host's.
    let hooks = [&mut old_refs, &mut new_refs].map(|refs| refs.take(Some(0)).expect("a hook"));
    assert_eq!(hooks.each_ref().map(|hook| hook.terms().number), [9, 15]);
    let has_timeout = |hook: &Remote| hook.terms().features.has(&features::TARGET_TIMEOUT);
    assert_eq!(hooks.each_ref().map(has_timeout), [true, false]);
    for hook in &hooks {
        call(hook).expect("a reply");
    }
    drop((hooks, old_open, new_open));
    old.is_gone();
    new.is_gone();
    host.is_fine();
}

/// Each side of a guest's session reaches the other side's root of that session, also through a handle
/// that it kept.
#[test]
fn a_guest_calls_its_own_root() {
    let (host, one, two) = (Host::newest(), Guest::newest(), Guest::newest());
    let (one_open, _one_refs) = host.guest(&one);
    let (two_open, _two_refs) = host.guest(&two);
    // Each guest called heph once inside `create`.
    assert_eq!((one.seen.calls(), two.seen.calls()), ((1, 0), (1, 0)));
    let (hephs, guests) = one.seen.roots();
    call(&hephs).expect("heph answers");
    assert_eq!((one.seen.calls(), two.seen.calls()), ((2, 0), (1, 0)));
    call(&guests).expect("the guest answers");
    call(&one_open.root()).expect("the guest answers");
    assert_eq!((one.seen.calls(), two.seen.calls()), ((2, 2), (1, 0)));
    call(&two_open.root()).expect("the guest answers");
    assert_eq!((one.seen.calls(), two.seen.calls()), ((2, 2), (1, 1)));
    // None of these calls reached the host's root, or heph's root for the host.
    assert_eq!(host.plugin.called.load(Ordering::Relaxed), 0);
    assert_eq!(host.heph_called.load(Ordering::Relaxed), 0);
}

/// Each side keeps a handle to the other side's root after the guest has ended. heph also keeps one to
/// an object of the guest.
#[test]
fn a_late_call_of_an_ended_guest_is_answered() {
    let (host, guest) = (Host::newest(), Guest::newest());
    let (open, mut refs) = host.guest(&guest);
    let hook = refs.take(Some(0)).expect("a hook");
    let (hephs, guests) = guest.seen.roots();
    let (own, untaken) = (open.root(), host.guest(&guest));
    drop(open);
    let told = |remote: &Remote| call(remote).expect_err("it has ended");
    for late in [&own, &guests, &hook] {
        assert_eq!(told(late).to_string(), ENDED);
        let started = late.start::<Parse>((pb::ParseRequest::default(), Refs::default()));
        assert_eq!(block_on(started).expect_err("too late").to_string(), ENDED);
    }
    // The hook keeps the roots alive, so heph itself answers that the guest has ended.
    assert_eq!(told(&hephs).to_string(), ENDED);
    drop(hook);
    // The roots have ended, so their ids may not be called. From here on nothing reaches the link.
    let gone = |error: anyhow::Error| matches!(error.downcast_ref(), Some(Failure::Gone));
    assert!(gone(told(&hephs)));
    let started = hephs.start::<Parse>((pb::ParseRequest::default(), Refs::default()));
    assert!(gone(block_on(started).map(drop).expect_err("too late")));
    let log = hephs.notify::<Log>(pb::LogRequestView::default());
    log.expect("a one-way op is lost without a word");

    // heph cannot take an object that came with a reply either.
    let (open, mut refs) = untaken;
    drop(open);
    let late = refs.take(Some(0)).expect_err("it has ended");
    assert_eq!(late.to_string(), ENDED);
    drop(refs);
    guest.is_gone();
    host.is_fine();
}

/// The host has its own reference to heph's root for the guest, and heph cannot take it back. So heph
/// must refuse the calls that come through it.
#[test]
fn a_host_that_keeps_hephs_root_reaches_nothing() {
    let (host, guest) = (Host::newest(), Guest::newest());
    let kept = Arc::new(Mutex::new(None));
    let keep = kept.clone();
    let handshake = host.handshake_seeing(&guest, |root| {
        let keep: Opens = Box::new(move |heph| {
            *locked(&keep) = Some(heph);
            let (hello, root) = Default::default();
            Ok(link::Answer { hello, root })
        });
        host.asked(root.clone(), keep).expect("the host has it");
    });
    let kept = locked(&kept).take().expect("heph's root");
    let told = || call(&kept).expect_err("it is refused").to_string();
    assert_eq!(told(), "the connection is not open yet");
    let (open, refs) = create(handshake.expect("a handshake")).expect("a guest");
    let before = guest.seen.calls();
    call(&kept).expect("the guest is there");
    assert_eq!(guest.seen.calls(), (before.0 + 1, before.1));

    drop((open, refs));
    assert_eq!(told(), ENDED);
    let started = kept.start::<Parse>((pb::ParseRequest::default(), Refs::default()));
    assert_eq!(block_on(started).expect_err("refused").to_string(), ENDED);
    assert_eq!(guest.seen.calls(), (before.0 + 1, before.1));
    // Only what the host keeps is left.
    assert_eq!(guest.sides.roots.held(), 1);
    drop(kept);
    guest.is_gone();
    host.is_fine();
}

/// The guest's root ends after the guest's other objects. An object of heph's that the guest's plugin
/// still holds does not delay it.
#[test]
fn the_root_goes_last() {
    let (host, guest) = (Host::newest(), Guest::newest());
    let (open, mut refs) = host.guest(&guest);
    let hook = refs.take(Some(0)).expect("a hook");
    let (executors, mut sent) = (Objects::default(), Refs::default());
    let asker = pb::Asker {
        executor: Some(sent.push(executors.own(open.line()))),
        ..Default::default()
    };
    let request = pb::ParseRequest {
        asker: asker.into(),
        ..Default::default()
    };
    block_on(open.root().start::<Parse>((request, sent))).expect("the guest keeps it");
    let ended = || locked(&guest.seen.ended).clone();
    drop(open);
    assert!(ended().is_empty(), "{:?}", ended());
    drop(hook);
    assert_eq!(ended(), ["hook", "root"]);
    // heph's root for the guest has ended too, although the guest still holds an object of heph's.
    guest.is_gone();
    assert_eq!(executors.held(), 1);
    drop(locked(&guest.seen.kept).take());
    assert_eq!(executors.held(), 0);
    host.is_fine();
}

/// Two threads drop the connection and the hook at once. The last drop ends the root, and always after
/// the hook.
#[test]
fn the_root_goes_last_from_two_threads() {
    let host = Host::newest();
    for _ in 0..if cfg!(miri) { 3 } else { 50 } {
        let guest = Guest::newest();
        let (open, mut refs) = host.guest(&guest);
        let hook = refs.take(Some(0)).expect("a hook");
        let both = Barrier::new(2);
        std::thread::scope(|scope| {
            scope.spawn(|| {
                both.wait();
                drop(open);
            });
            scope.spawn(|| {
                both.wait();
                drop(hook);
            });
        });
        assert_eq!(*locked(&guest.seen.ended), ["hook", "root"]);
        guest.is_gone();
    }
    host.is_fine();
}

/// A thread of the guest calls heph while the guest ends. Each call gets an answer. After the first
/// call that is refused, every later call is refused.
#[test]
fn a_guest_may_end_while_it_calls() {
    let host = Host::newest();
    for _ in 0..if cfg!(miri) { 3 } else { 50 } {
        let guest = Guest::newest();
        let opened = host.guest(&guest);
        let (hephs, _) = guest.seen.roots();
        let (calling, called) = mpsc::channel();
        std::thread::scope(|scope| {
            let caller = scope.spawn(move || {
                while call(&hephs).is_ok() {
                    // The receiver may already be dropped.
                    let _sent = calling.send(());
                }
                call(&hephs).expect_err("it is over for good");
            });
            called.recv().expect("a call went through");
            drop(opened);
            let at_the_end = guest.seen.calls();
            caller.join().expect("it ends by itself");
            // One call can have been accepted just before the end.
            let after = guest.seen.calls().0 - at_the_end.0;
            assert!(after <= 1, "{after} calls came after the end");
        });
        guest.is_gone();
    }
    host.is_fine();
}

#[test]
fn a_host_stays_for_as_long_as_its_guest() {
    let (host, guest) = (Host::newest(), Guest::newest());
    let guests = host.guest(&guest);
    let Host { sides, open, .. } = host;
    drop(open);
    assert_eq!(sides.roots.held(), 2);
    call(&guests.0.root()).expect("the guest answers");
    drop(guests);
    guest.is_gone();
    assert_eq!(sides.roots.held(), 0);
}

/// While there is no `Open` yet, the handshake ends the guest.
#[test]
fn a_guest_whose_create_fails_is_shut() {
    let (host, guest) = (Host::newest(), Guest::newest());
    let handshake = host.handshake(&guest).expect("a handshake");
    let kept = guest.seen.clone();
    let judge = |(_, mut refs): (_, Refs)| -> anyhow::Result<()> {
        *locked(&kept.guests_root) = Some(refs.take(Some(0))?);
        anyhow::bail!("a wrong component")
    };
    let failed = block_on(handshake.create::<Create, _>(request, judge));
    assert_eq!(
        failed.expect_err("a failure").to_string(),
        "a wrong component"
    );
    let (hephs, hook) = guest.seen.roots();
    for remote in [&hephs, &hook] {
        assert_eq!(call(remote).expect_err("it is shut").to_string(), SHUT);
    }
    drop(hook);
    guest.is_gone();
    host.is_fine();
}

#[test]
fn a_guest_that_does_not_fit_is_refused() {
    let mut sides = Sides::new(5..=9, 1..=4);
    sides.plugin = hello(Side::Plugin, 1..=4);
    let (host, guest) = (Host::newest(), Guest::new(sides));
    let error = anyhow::Error::from(host.handshake(&guest).expect_err("a refusal"));
    let refused = error.downcast_ref::<Refused>().expect("a refusal");
    assert_eq!(refused.reason, Reason::PluginTooOld);
    guest.is_gone();
    host.is_fine();
}

/// The error keeps what the host said, and blames neither the guest nor the link.
#[test]
fn a_host_that_fails_to_open_is_named() {
    let (host, guest) = (Host::newest(), Guest::newest());
    let connect = |_: &[u8], root: Arc<dyn Object>, _: link::ErrorEncoder| {
        let fails: Opens = Box::new(|_| anyhow::bail!("no memory for it"));
        let asked = host.asked(root, fails);
        let error = asked.expect_err("it fails").context(Failure::BadObject);
        Err::<Connected, _>(OpenError::Host {
            host: "wasm.module".to_owned(),
            error,
        })
    };
    let shaken = (guest.sides).reach::<Toy, _, _>(over(), guest.heph(), connect);
    let error = anyhow::Error::from(shaken.expect_err("no guest"));
    assert_eq!(
        format!("{error:#}"),
        "plugin \"toy\" runs on host \"wasm.module\", which did not open it: the other side does not \
         know this object: no memory for it"
    );
    assert!(error.downcast_ref::<Refused>().is_none());
    let typed = error.downcast_ref::<Failure>();
    assert!(matches!(typed, Some(Failure::BadObject)), "{typed:?}");
    guest.is_gone();
    host.is_fine();
}
