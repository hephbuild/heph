//! The hellos of both sides: which side refuses the other, and with which words.

use super::create::request;
use super::features::{self, NEWEST};
use super::ops::plugin::op::Create;
use super::pb;
use super::session::{
    self, Answer, Arrived, Connected, Handshake, Limits, NotConnected, OpenError,
};
use super::session::{Protocol, Refs, Schema};
use super::setup::{Objects, SCHEMA, block_on, line};
use plugin_abi::agree::{self, Class, Hello, Offer, Over, PluginId, Reason, Refused, Switches};
use plugin_abi::capi::Entry;
use plugin_abi::feature::{Feature, Features, Side};
use plugin_abi::limits::DIGEST_BYTES;
use plugin_abi::link::{self, ErrorEncoder, Object, PortFns};
use plugin_abi::op::{Arrived as _, Op as _, Remote as _, Starts as _};
use std::cell::RefCell;
use std::ffi::OsStr;
use std::ops::RangeInclusive;
use std::sync::{Arc, mpsc};

#[derive(Debug)]
pub struct Toy;
impl Protocol for Toy {
    const SCHEMA: &'static Schema = &Schema {
        create: Create::ID,
        ..SCHEMA
    };
}

pub type Accept = Box<dyn FnOnce(&[u8], PortFns) -> link::Answer>;

thread_local! {
    static ACCEPT: RefCell<Option<Accept>> = const { RefCell::new(None) };
}

/// Answers with the `Accept` that [`Sides::open_with`] was given on this thread.
struct Told;
impl link::Plugin for Told {
    fn accept(hello: &[u8], _: link::Link, functions: PortFns) -> link::Answer {
        let accept = ACCEPT.take().expect("a test that says how");
        accept(hello, functions)
    }
    fn refuse(why: &str) -> Vec<u8> {
        session::refuse(&hello(Side::Plugin, 1..=NEWEST), why)
    }
    fn error(text: &str) -> Vec<u8> {
        session::encode_error::<Toy>(text)
    }
}

/// The hello of a build that speaks these numbers and has every feature up to the highest of them.
pub fn hello(side: Side, numbers: RangeInclusive<u32>) -> Hello {
    let (min, max) = numbers.clone().into_inner();
    let has = |f: &&&Feature| f.side == side && f.since <= max;
    Hello {
        min,
        max,
        digests: numbers.flat_map(|n| [n as u8; DIGEST_BYTES]).collect(),
        provides: features::ALL
            .iter()
            .filter(has)
            .map(|f| f.name.to_owned())
            .collect(),
        ..Hello::default()
    }
}

/// The toy's features, but `runner.routes` and `hook` depend on the link. So the tests have an ability
/// and a kind of component that a link may be unable to carry.
fn known() -> Vec<&'static Feature> {
    static ROUTES: Feature = Feature {
        class: Class::Link,
        ..features::RUNNER_ROUTES
    };
    static HOOK: Feature = Feature {
        class: Class::Link,
        ..features::HOOK
    };
    let of_link = |feature: &&'static Feature| match feature.index {
        index if index == ROUTES.index => &ROUTES,
        index if index == HOOK.index => &HOOK,
        _ => *feature,
    };
    features::ALL.iter().map(of_link).collect()
}

/// The toy over a link that cannot carry the features in `NARROW`. A port over it cannot either.
pub struct Narrow;
impl Protocol for Narrow {
    const SCHEMA: &'static Schema = &Schema {
        carries: |feature, _| !NARROW.contains(&feature.name),
        crosses: |feature, _| !NARROW.contains(&feature.name),
        ..*Toy::SCHEMA
    };
}
const NARROW: [&str; 3] = ["runner.routes", "hook", "artifact.local_path"];

pub fn id() -> PluginId {
    PluginId {
        name: "toy".to_owned(),
        ..PluginId::default()
    }
}

pub fn refused(why: NotConnected) -> Refused {
    let why = anyhow::Error::from(why).downcast();
    why.expect("a refusal")
}

/// Connects two sides whose roots serve nothing, and counts them.
pub struct Sides {
    pub heph: Hello,
    pub plugin: Hello,
    /// What the environment variables turn off in this heph.
    pub switches: Switches,
    pub roots: Arc<Objects>,
}

impl Sides {
    /// Two builds that both speak every number.
    pub fn newest() -> Self {
        Self::new(1..=NEWEST, 1..=NEWEST)
    }

    pub fn new(heph: RangeInclusive<u32>, plugin: RangeInclusive<u32>) -> Self {
        Self {
            heph: hello(Side::Heph, heph),
            plugin: hello(Side::Plugin, plugin),
            switches: Switches::default(),
            roots: Arc::default(),
        }
    }

    /// The plugin's own answer, with a root that serves nothing.
    fn accept<P: Protocol>(&self) -> Accept {
        self.serving::<P>(|arrived| arrived.unknown())
    }

    /// The plugin's own answer, with a root that serves `route`.
    pub fn serving<P: Protocol>(
        &self,
        route: impl Fn(Arrived<'_>) -> Answer + Send + Sync + 'static,
    ) -> Accept {
        let (own, held) = (self.plugin.clone(), self.roots.hold());
        Box::new(move |hello, functions| {
            let limits = Limits::default();
            session::accept::<P>(&own, &id(), &limits, hello, functions, move |arrived| {
                let _held = &held;
                route(arrived)
            })
        })
    }

    pub fn open<P: Protocol>(&self, accept: Accept) -> Result<Handshake, Refused> {
        self.open_with::<P>(accept, |arrived| arrived.unknown(), |_| ())
    }

    /// `route` serves heph's root, and `see` gets the same root object that the link gets.
    pub fn open_with<P: Protocol>(
        &self,
        accept: Accept,
        route: impl Fn(Arrived<'_>) -> Answer + Send + Sync + 'static,
        see: impl FnOnce(&Arc<dyn Object>),
    ) -> Result<Handshake, Refused> {
        ACCEPT.set(Some(accept));
        let over = P::over(Entry::of::<Told>().link());
        let connect = |hello: &[u8], root, error| {
            see(&root);
            Entry::of::<Told>().connect(hello, root, error)
        };
        self.reach::<P, _, _>(over, route, connect).map_err(refused)
    }

    /// heph's side of the handshake, over the connection that `connect` opens.
    pub fn reach<P: Protocol, C: Into<Connected>, E: Into<OpenError>>(
        &self,
        over: Over,
        route: impl Fn(Arrived<'_>) -> Answer + Send + Sync + 'static,
        connect: impl FnOnce(&[u8], Arc<dyn Object>, ErrorEncoder) -> Result<C, E>,
    ) -> Result<Handshake, NotConnected> {
        let offer = Offer {
            full: &self.heph,
            features: &known(),
            switches: &self.switches,
            over,
        };
        let held = self.roots.hold();
        let route = move |arrived: Arrived<'_>| {
            let _held = &held;
            route(arrived)
        };
        session::connect::<P, C, E>(&id(), &offer, &Limits::default(), route, connect)
    }

    fn connect(&self) -> Result<Handshake, Refused> {
        self.open::<Toy>(self.accept::<Toy>())
    }

    /// The refusals of both sides: the plugin's words, and heph's refusal after it got that answer.
    fn refused(&self) -> (String, Refused) {
        let accept = self.accept::<Toy>();
        let answer = accept(&self.heph.encode(), PortFns::default());
        assert!(answer.root.is_none(), "the plugin has to refuse");
        let said = Hello::decode(&answer.hello).expect("a whole hello");
        let words = said.refusal.clone();
        let own = Hello {
            refusal: words.clone(),
            ..self.plugin.clone()
        };
        assert_eq!(said, own);

        let by_both = self.connect().expect_err("a refusal");
        assert_eq!(self.roots.held(), 0);
        // If a plugin accepts where it should refuse, heph refuses it.
        let (hello, held) = (self.plugin.encode(), self.roots.clone());
        let lax: Accept = Box::new(move |_, _| {
            let root = Some(held.own(&line()).into_object());
            link::Answer { hello, root }
        });
        let by_heph = self.open::<Toy>(lax).expect_err("a refusal");
        assert_eq!(by_heph, by_both);
        assert_eq!(self.roots.held(), 0);
        (words, by_heph)
    }
}

#[test]
fn a_handshake_passes() {
    let sides = Sides::new(1..=NEWEST, 3..=9);
    let handshake = sides.connect().expect("a connection");
    let agreed = handshake.agreement().agreed();
    assert_eq!(agreed.number(), 9);
    assert!(agreed.is_on(agree::Side::Heph, "target.timeout"));
    assert!(!agreed.is_on(agree::Side::Heph, "heph.uptime"));
    assert_eq!(sides.roots.held(), 2);
    drop(handshake);
    assert_eq!(sides.roots.held(), 0);
}

/// Two hellos that break a rule, the reason of the refusal, and the message that a user reads.
type Broken = (fn() -> Sides, Reason, &'static str);

const REFUSED: &[Broken] = &[
    (
        || {
            let mut sides = Sides::newest();
            sides.plugin.provides.push("Runner".to_owned());
            sides
        },
        Reason::Broken,
        "plugin \"toy\" is not a usable heph plugin: its hello is wrong: \"Runner\" in `provides` is \
         not the name of a feature. Use another release of \"toy\", or report this to its author. If \
         you build it yourself, correct it and rebuild it.",
    ),
    (
        || {
            // A fixed range, not the newest: the message holds the number of bytes of its digests.
            let mut sides = Sides::new(1..=12, 1..=12);
            sides.heph.digests.pop();
            sides
        },
        Reason::Broken,
        "plugin \"toy\" cannot be used: heph's own hello is wrong: 95 bytes of digests for a range \
         that takes 96. This is a bug in heph: report it, or use another release of heph.",
    ),
    (
        || Sides::new(1..=4, 5..=NEWEST),
        Reason::PluginTooNew,
        "plugin \"toy\" needs protocol 5 or newer; this heph speaks up to 4. Upgrade heph, or use an \
         older release of \"toy\".",
    ),
    (
        || Sides::new(5..=NEWEST, 1..=4),
        Reason::PluginTooOld,
        "plugin \"toy\" speaks up to protocol 4; this heph needs 5 or newer. Install a newer release \
         of \"toy\".",
    ),
    (
        || {
            let mut sides = Sides::new(1..=1, 1..=1);
            sides.plugin.digests.fill(0);
            sides
        },
        Reason::NothingShared,
        "plugin \"toy\" and this heph were built from trees that share no protocol version. Build \
         both from one commit, or use a released plugin.",
    ),
    (
        || {
            let mut sides = Sides::new(1..=9, 1..=NEWEST);
            sides.plugin.needs.push("heph.uptime".to_owned());
            sides
        },
        Reason::HephLacksFeature,
        "plugin \"toy\" needs \"heph.uptime\", which this heph does not have. Upgrade heph, or use an \
         older release of \"toy\".",
    ),
    (
        || {
            let mut sides = Sides::new(1..=NEWEST, 1..=8);
            sides.heph.needs.push("event.finished".to_owned());
            sides
        },
        Reason::PluginLacksFeature,
        "this heph needs \"event.finished\", which plugin \"toy\" does not have. Install a newer \
         release of \"toy\".",
    ),
];

#[test]
fn each_side_refuses_by_the_same_rules() {
    for (sides, reason, message) in REFUSED {
        let (words, refused) = sides().refused();
        assert_eq!(refused.message, *message);
        assert_eq!(refused.reason, *reason);
        assert_eq!(words, *message);
    }
}

/// The message that a user reads if `what` is wrong with the toy.
fn broken(what: &str) -> String {
    format!(
        "plugin \"toy\" is not a usable heph plugin: {what}. Use another release of \"toy\", or \
         report this to its author. If you build it yourself, correct it and rebuild it."
    )
}

/// A plugin that answers any hello with these bytes.
fn says(hello: impl Into<Vec<u8>>, root: Option<session::Own>) -> Accept {
    let hello = hello.into();
    let root = root.map(session::Own::into_object);
    Box::new(|_, _| link::Answer { hello, root })
}

#[test]
fn a_hello_that_cannot_be_decoded_is_refused() {
    const CUT_SHORT: [u8; 2] = [3 << 3 | 2, 9];
    let sides = Sides::newest();
    let wrong = broken("its hello is wrong: a hello that cannot be decoded");
    // With a root the plugin accepts, and without one it refuses.
    let root = sides.roots.own(&line());
    for root in [Some(root), None] {
        let refused = sides.open::<Toy>(says(CUT_SHORT, root));
        assert_eq!(refused.expect_err("a refusal").message, wrong);
        assert_eq!(sides.roots.held(), 0);
    }

    let accept = sides.accept::<Toy>();
    let answer = accept(&CUT_SHORT, PortFns::default());
    assert!(answer.root.is_none());
    let said = Hello::decode(&answer.hello).expect("a whole hello");
    let words = "this heph is broken: its hello is wrong: a hello that cannot be decoded";
    assert_eq!(said.refusal, words);
    // heph itself finds nothing wrong, so it shows the plugin's words.
    let refused = sides.open::<Toy>(says(answer.hello, None));
    let refused = refused.expect_err("a refusal");
    let shown = (Reason::Broken, broken(words));
    assert_eq!((refused.reason, refused.message), shown);
    assert_eq!(sides.roots.held(), 0);
}

/// If heph has a reason of its own, it shows that one and not the plugin's words. If the plugin gave no
/// words, the message says so.
#[test]
fn a_refusal_is_told_in_the_words_that_help() {
    let old = Sides::new(5..=NEWEST, 1..=4);
    let told = |sides: &Sides, words: &str| {
        let own = sides.plugin.clone();
        let refusal = words.to_owned();
        let hello = Hello { refusal, ..own }.encode();
        let refused = sides.open::<Toy>(says(hello, None));
        refused.expect_err("a refusal").message
    };
    assert!(told(&old, "no").contains("this heph needs 5 or newer"));
    let fine = Sides::newest();
    assert_eq!(told(&fine, "a word."), broken("a word"));
    let silent = "it refused to connect and gave no reason";
    assert_eq!(told(&fine, ""), broken(silent));

    // A refusal that is too long for a hello is cut, and still arrives.
    let long = session::refuse(&fine.plugin, &"a".repeat(2 << 20));
    let refused = fine.open::<Toy>(says(long, None));
    assert!(refused.expect_err("a refusal").message.contains("aaa"));
    // A refusal that the link makes reaches the user in the same way.
    let panics: Accept = Box::new(|_, _| panic!("no luck"));
    let refused = fine.open::<Toy>(panics).expect_err("a refusal");
    let panicked = "the plugin panicked while it was connecting: no luck";
    assert_eq!(refused.message, broken(panicked));
    assert_eq!(fine.roots.held(), 0);
}

/// The toy, but two of its features need a function that no port has.
struct Functions;
impl Protocol for Functions {
    const SCHEMA: &'static Schema = &Schema {
        carries: |feature, _| !["plugin.assets", "runner"].contains(&feature.name),
        ..SCHEMA
    };
}

#[test]
fn a_feature_that_is_on_needs_its_function() {
    let sides = Sides::newest();
    let refused = sides.open::<Functions>(sides.accept::<Toy>());
    let refused = refused.expect_err("heph refuses");
    let what = "`runner` is on, and its port has no function for it";
    assert_eq!(refused.message, broken(what));
    assert_eq!(refused.reason, Reason::Broken);
    assert_eq!(sides.roots.held(), 0);

    let refused = sides.open::<Toy>(sides.accept::<Functions>());
    let refused = refused.expect_err("the plugin refuses");
    let what = "this heph is broken: `plugin.assets` is on, and its port has no function for it";
    assert_eq!(refused.message, broken(what));
    assert_eq!(sides.roots.held(), 0);

    // A feature that is off needs no function.
    let mut sides = Sides::newest();
    sides.plugin.provides.retain(|name| name != "runner");
    sides.heph.provides.retain(|name| name != "plugin.assets");
    let handshake = sides.open::<Functions>(sides.accept::<Functions>());
    handshake.expect("a connection");
}

/// A plugin's feature that the link cannot carry stays on in the agreement, because the plugin computes
/// the same agreement. heph does not use the feature, so the plugin's port needs no function for it.
#[test]
fn a_port_may_lack_what_heph_does_not_use() {
    let sides = Sides::newest();
    let handshake = sides.open::<Narrow>(sides.accept::<Toy>());
    let handshake = handshake.expect("a connection");
    let agreement = handshake.agreement();
    let hook = (agree::Side::Plugin, "hook");
    assert!(agreement.agreed().is_on(hook.0, hook.1));
    assert!(!agreement.usable(hook.0, hook.1));
    // A feature of heph's that the link cannot carry is off for both sides.
    let local = (agree::Side::Heph, "artifact.local_path");
    assert!(!agreement.agreed().is_on(local.0, local.1));
}

/// The toy of a plugin whose port to heph cannot open an artifact by its local path.
struct Apart;
impl Protocol for Apart {
    const SCHEMA: &'static Schema = &Schema {
        carries: |feature, _| feature.name != "artifact.local_path",
        ..SCHEMA
    };
}

/// The plugin checks that the port it gets has a function for every feature that is on.
#[test]
fn a_port_has_what_heph_says_it_carries() {
    let sides = Sides::newest();
    let handshake = sides.open::<Narrow>(sides.accept::<Apart>());
    let handshake = handshake.expect("the plugin does without");
    let agreed = handshake.agreement().agreed();
    assert!(!agreed.is_on(agree::Side::Heph, "artifact.local_path"));
    drop(handshake);

    let held = sides.roots.held();
    let refused = sides.open::<Toy>(sides.accept::<Apart>());
    let refused = refused.expect_err("the plugin refuses");
    let what =
        "this heph is broken: `artifact.local_path` is on, and its port has no function for it";
    assert_eq!(refused.message, broken(what));
    assert_eq!(refused.reason, Reason::Broken);
    assert_eq!(sides.roots.held(), held);
}

/// The messages for a use of `feature`, which is off on this connection: heph's, then the plugin's.
fn told(sides: &Sides, feature: &'static Feature) -> [String; 2] {
    let (tell, hear) = mpsc::channel();
    let says = move |features: &Features| features.absent(feature).expect("it is off").to_string();
    let accept = sides.serving::<Toy>(move |arrived| {
        arrived.start::<Create>(|_, cx, answer| {
            tell.send(says(&cx.terms().features)).expect("the test");
            let agreed = Some(cx.line().agreed().to_vec());
            let reply = pb::CreateReply {
                agreed,
                ..Default::default()
            };
            answer.with(async move { Ok((reply, Refs::default())) })
        })
    });
    let handshake = sides.open::<Toy>(accept).expect("a handshake");
    let created = handshake.create::<Create, _>(request, |_| Ok(()));
    let (open, ()) = block_on(created).expect("a connection");
    let by_heph = says(&open.root().terms().features);
    [by_heph, hear.recv().expect("the plugin's")]
}

/// Each message names what turned the feature off: a side, a build or an environment variable.
#[test]
fn what_is_off_is_told_with_what_helps() {
    use features::{EVENT_FINISHED as FINISHED, HEPH_UPTIME as UPTIME, LOG_TARGET};

    let old_plugin = || Sides::new(1..=NEWEST, 1..=8);
    let old_heph = || Sides::new(1..=8, 1..=NEWEST);
    // This plugin has other digests from number 8 on, as if built from another source tree.
    let mut trees = Sides::newest();
    let digests = trees.plugin.digests.iter_mut();
    digests.skip(7 * DIGEST_BYTES).for_each(|byte| *byte = 0);
    let mut without = Sides::newest();
    without.plugin.provides.retain(|name| name != FINISHED.name);
    let held_back = |max: Option<&str>, without: Option<&str>| {
        let mut sides = Sides::newest();
        let switches = Switches::parse(max.map(OsStr::new), without.map(OsStr::new), &sides.heph);
        sides.switches = switches.expect("good values");
        sides
    };

    let mut wrong = Vec::new();
    for (sides, feature, by_heph, by_plugin) in [
        // The message blames the older side, whichever side provides the feature.
        (
            old_plugin(),
            &FINISHED,
            "the plugin is older than `event.finished`: the plugin does not learn that a target \
             finished; install a newer release of the plugin",
            None,
        ),
        (
            old_plugin(),
            &LOG_TARGET,
            "the plugin is older than `log.target`: log lines do not link to a target; install a \
             newer release of the plugin",
            None,
        ),
        (
            old_heph(),
            &FINISHED,
            "this heph is older than `event.finished`: the plugin does not learn that a target \
             finished; upgrade heph",
            None,
        ),
        (
            old_heph(),
            &UPTIME,
            "this heph is older than `heph.uptime`: heph seems to have just started; upgrade heph",
            None,
        ),
        (
            trees,
            &FINISHED,
            "this heph and the plugin were built from different source trees, which turns off \
             `event.finished`: the plugin does not learn that a target finished; build both from \
             one commit, or use a released plugin",
            None,
        ),
        (
            without,
            &FINISHED,
            "the plugin was built without `event.finished`: the plugin does not learn that a target \
             finished; install a newer release of the plugin",
            None,
        ),
        // The plugin does not see the variable, only a heph that has less.
        (
            held_back(None, Some("heph.uptime")),
            &UPTIME,
            "the environment variable HEPH_PROTOCOL_WITHOUT turns off `heph.uptime`: heph seems to \
             have just started; unset it",
            Some(
                "the plugin's connection cannot carry `heph.uptime`: heph seems to have just \
                 started; an upgrade of heph or of the plugin does not help",
            ),
        ),
        (
            held_back(Some("8"), None),
            &UPTIME,
            "the environment variable HEPH_PROTOCOL_MAX turns off `heph.uptime`: heph seems to have \
             just started; unset it",
            Some(
                "this heph is older than `heph.uptime`: heph seems to have just started; upgrade \
                 heph",
            ),
        ),
    ] {
        let wanted = [by_heph, by_plugin.unwrap_or(by_heph)];
        let told = told(&sides, feature);
        if told != wanted {
            wrong.push((told, wanted));
        }
    }
    assert!(wrong.is_empty(), "{wrong:#?}");
}
