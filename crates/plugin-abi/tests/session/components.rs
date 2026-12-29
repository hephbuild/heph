//! Components: each has its own abilities, and a list that is wrong closes the connection.

use super::create::{SHUT, request, shake, sides};
use super::handshake::{Accept, Sides, Toy};
use super::ops::plugin::op::Create;
use super::ops::{driver, runner};
use super::session::{Answer, Arrived, Cx, Line, Open, Own, Refs, Remote};
use super::setup::{Objects, block_on, line};
use super::{features, pb};
use pb::component::Kind;
use plugin_abi::ability::{Served, With};
use plugin_abi::agree::Relay;
use plugin_abi::feature::{BadAbility, Fault, Feature, Features, Why};
use plugin_abi::op::{Arrived as _, Remote as _, Starts as _};
use std::sync::Arc;

const LOCATE: &Feature = &features::DRIVER_LOCATE;
const PREFLIGHT: &Feature = &features::DRIVER_PREFLIGHT;
const ROUTES: &Feature = &features::RUNNER_ROUTES;

struct Compile;
impl driver::Driver for Compile {
    type Abilities = With<driver::ability::Preflight, With<driver::ability::Locate>>;

    async fn parse(&self, _: pb::ParseRequest, _: Refs, cx: Cx) -> anyhow::Result<pb::ParseReply> {
        told(&cx, [true, true])
    }

    async fn events(&self, _: pb::EventsRequest, _: Cx) -> anyhow::Result<pb::EventsReply> {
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

impl driver::Locate for Compile {
    async fn locate(&self, _: pb::LocateRequest, _: Cx) -> anyhow::Result<pb::LocateReply> {
        Ok(pb::LocateReply::default().with_path("here"))
    }
}

struct Link;
impl driver::Driver for Link {
    type Abilities = ();

    async fn parse(&self, _: pb::ParseRequest, _: Refs, cx: Cx) -> anyhow::Result<pb::ParseReply> {
        told(&cx, [false, false])
    }

    async fn events(&self, _: pb::EventsRequest, _: Cx) -> anyhow::Result<pb::EventsReply> {
        Ok(pb::EventsReply::default())
    }
}

/// An answer, if the plugin knows which abilities its own component has.
fn told(cx: &Cx, expected: [bool; 2]) -> anyhow::Result<pb::ParseReply> {
    let has = [LOCATE, PREFLIGHT].map(|ability| cx.terms().features.has(ability));
    anyhow::ensure!(has == expected, "{has:?}");
    Ok(pb::ParseReply::default())
}

/// What a plugin puts into the reply to `create`.
#[derive(Default)]
struct Offered {
    components: Vec<pb::Component>,
    refs: Refs,
}

impl Offered {
    fn push(&mut self, name: &str, implements: &[&str], kind: impl Into<Kind>, own: Own) {
        let mut component = pb::Component::default()
            .with_name(name)
            .with_object(self.refs.push(own));
        component.implements = implements.iter().map(|&name| name.to_owned()).collect();
        component.kind = Some(kind.into());
        self.components.push(component);
    }

    fn driver<Route>(&mut self, line: &Line, served: Served<Route>) -> anyhow::Result<()>
    where
        Route: Fn(Arrived<'_>) -> Answer + Send + Sync + 'static,
    {
        let Served {
            name,
            implements,
            route,
            ..
        } = served;
        let own = line.serve_component(&driver::ABILITIES, &implements, route)?;
        self.push(&name, &implements, pb::DriverDecl::default(), own);
        Ok(())
    }
}

/// The plugin's side: answers `create` with what `offer` makes for the line and the features of the
/// connection.
fn offering(
    sides: &Sides,
    offer: impl Fn(&Line, &Features) -> Offered + Send + Sync + 'static,
) -> Accept {
    sides.serving::<Toy>(move |arrived| {
        arrived.start::<Create>(|_, cx, answer| {
            let Offered { components, refs } = offer(cx.line(), &cx.terms().features);
            let reply = pb::CreateReply {
                agreed: Some(cx.line().agreed().to_vec()),
                components,
                ..Default::default()
            };
            answer.with(async move { Ok((reply, refs)) })
        })
    })
}

/// heph's check, as the first real one will be: each component by its kind and its list, and then
/// its details. `DriverDecl.shape` stands for those of `driver.preflight` where `details` says so.
fn components(
    (reply, mut refs): (pb::CreateReply, Refs),
    details: bool,
) -> anyhow::Result<Vec<Remote>> {
    let judge = |component: pb::Component| {
        let abilities: &[&Feature] = match &component.kind {
            Some(Kind::Driver(_)) => &driver::ABILITIES,
            Some(Kind::Runner(_)) => &runner::ABILITIES,
            _ => &[],
        };
        let remote = refs.take(component.object)?;
        let remote = remote.component(abilities, &component.implements)?;
        if let (true, Some(Kind::Driver(driver))) = (details, &component.kind) {
            remote.check_details(PREFLIGHT, driver.shape.is_set())?;
        }
        Ok(remote)
    };
    reply.components.into_iter().map(judge).collect()
}

fn open(sides: &Sides, accept: Accept) -> (Open, Vec<Remote>) {
    let (handshake, _root) = shake(sides, accept);
    let created = handshake.create::<Create, _>(request, |reply| components(reply, false));
    block_on(created).expect("a connection")
}

fn why(features: &Features, feature: &'static Feature) -> Option<Why> {
    features.absent(feature).map(|absent| absent.why)
}

/// Two drivers of one plugin, from what their authors wrote to what heph calls.
#[test]
fn a_component_has_its_own_abilities() {
    let sides = sides();
    let accept = offering(&sides, |line, connection| {
        let mut offered = Offered::default();
        let compile = driver::Entry::new("compile", Compile).serve(connection);
        offered.driver(line, compile).expect("its own list");
        let link = driver::Entry::new("link", Link).serve(connection);
        offered.driver(line, link).expect("its own list");
        offered
    });
    let (open, components) = open(&sides, accept);
    let handles: Vec<_> = components.into_iter().map(driver::Handle::new).collect();
    let [compile, link] = &handles[..] else {
        panic!("two components");
    };

    assert!(compile.has_preflight() && compile.has_locate());
    let done = block_on(compile.preflight(pb::PreflightRequest::default()));
    assert_eq!(done.expect("a reply").done, Some(true));
    let place = compile.locate(pb::LocateRequest::default());
    let place = block_on(place.expect("it is there")).expect("a reply");
    assert_eq!(place.path.as_deref(), Some("here"));

    assert!(!link.has_preflight() && !link.has_locate());
    let done = block_on(link.preflight(pb::PreflightRequest::default()));
    assert_eq!(done.expect("the stated one").done, Some(false));

    // The plugin sees it alike, and the connection has all of them.
    for driver in &handles {
        let parsed = block_on(driver.parse(pb::ParseRequest::default(), Refs::default()));
        parsed.expect("what the plugin knows");
    }
    assert!(open.root().terms().features.has(PREFLIGHT));
    drop((handles, open));
    assert_eq!(sides.roots.held(), 0);
}

/// What `create` fails with for a driver that lists these, and whose declaration has the details of
/// `driver.preflight`, if anybody asks for them. Nothing of the connection is left.
fn refused(
    sides: &Sides,
    implements: &[&'static str],
    has_details: bool,
    details: bool,
) -> Option<String> {
    let (objects, implements) = (Arc::new(Objects::default()), implements.to_vec());
    let held = objects.clone();
    let accept = offering(sides, move |line, _| {
        let mut offered = Offered::default();
        let declared = pb::DriverDecl {
            shape: has_details.then(pb::Shape::default).into(),
            ..Default::default()
        };
        // One that is good stands before it.
        offered.push("link", &[], pb::DriverDecl::default(), held.own(line));
        offered.push("compile", &implements, declared, held.own(line));
        offered
    });
    let (handshake, root) = shake(sides, accept);
    let created = handshake.create::<Create, _>(request, |reply| components(reply, details));
    let error = block_on(created).map(drop).err();
    if error.is_some() {
        assert_eq!(root.note_dep().expect_err("it is shut"), SHUT);
    }
    drop(root);
    assert_eq!((sides.roots.held(), objects.held()), (0, 0));
    let bad = |error: anyhow::Error| error.downcast::<BadAbility>().expect("its type");
    error.map(|error| bad(error).to_string())
}

#[test]
fn bad_implements_fails_create() {
    let (locate, preflight) = (LOCATE.name, PREFLIGHT.name);
    let sides = sides();
    let wrong = [
        (
            vec![preflight, preflight],
            r#"the ability "driver.preflight" is listed twice"#,
        ),
        (
            vec![preflight, locate],
            r#"the ability "driver.locate" is not listed in its order"#,
        ),
        (
            vec!["driver.locatf", preflight],
            r#"there is no ability "driver.locatf""#,
        ),
        (vec![""], r#"there is no ability """#),
        (
            vec![ROUTES.name],
            r#""runner.routes" is no ability of this kind of component"#,
        ),
        // A feature, and nobody's ability.
        (
            vec!["driver"],
            r#""driver" is no ability of this kind of component"#,
        ),
    ];
    for (implements, expected) in wrong {
        let told = refused(&sides, &implements, false, false);
        assert_eq!(told.as_deref(), Some(expected));
    }
    assert_eq!(refused(&sides, &[locate, preflight], false, false), None);
    // The hello of this plugin does not have it.
    let mut older = Sides::newest();
    older.plugin.provides.retain(|name| name != locate);
    assert_eq!(
        refused(&older, &[locate, preflight], false, false).as_deref(),
        Some(
            "the ability \"driver.locate\" is off on this connection: the plugin said that it was built \
             without it"
        )
    );
}

/// The plugin's side has the same judge.
#[test]
fn a_component_is_not_served_with_a_wrong_list() {
    let objects = Objects::default();
    let held = objects.hold();
    let served = line().serve_component(&runner::ABILITIES, &[LOCATE.name], move |arrived| {
        let _held = &held;
        arrived.unknown()
    });
    let bad = served.map(drop).expect_err("a driver's ability");
    let (name, fault) = (LOCATE.name.to_owned(), Fault::Foreign);
    assert_eq!(bad, BadAbility { name, fault });
    assert_eq!(objects.held(), 0);
}

#[test]
fn ability_needs_its_details() {
    let (sides, preflight) = (sides(), PREFLIGHT.name);
    assert_eq!(
        refused(&sides, &[preflight], false, true).as_deref(),
        Some(r#"the ability "driver.preflight" is listed without its details"#)
    );
    // The good one before it has neither.
    assert_eq!(
        refused(&sides, &[], true, true).as_deref(),
        Some(r#"the details of the ability "driver.preflight" are there, and it is not listed"#)
    );
    assert_eq!(refused(&sides, &[preflight], true, true), None);
}

/// Behind a relay that does not carry it, a guest lists its ability and does not know better. heph
/// takes the component and does without.
#[test]
fn a_guest_may_list_what_its_relay_lacks() {
    let sides = sides();
    let (own, _) = shake(&sides, offering(&sides, |_, _| Offered::default()));
    let relay = Relay {
        name: "wasm.module",
        carries: &["runner".to_owned()].into(),
        own: own.agreement(),
    };
    let accept = offering(&sides, |line, _| {
        let mut offered = Offered::default();
        let own = line
            .serve_component(&runner::ABILITIES, &[ROUTES.name], |arrived| {
                arrived.unknown()
            })
            .expect("the guest has it");
        offered.push("local", &[ROUTES.name], pb::RunnerDecl::default(), own);
        offered
    });
    let handshake =
        sides.open_with::<Toy>(Some(relay), accept, |arrived| arrived.unknown(), |_| ());
    let created = handshake
        .expect("a handshake")
        .create::<Create, _>(request, |reply| components(reply, false));
    let (_open, mut components) = block_on(created).expect("a connection");
    let runner = components.pop().expect("a runner");
    let sending = &runner.terms().features;
    assert_eq!(why(sending, ROUTES), Some(Why::HostCannotCarry));
    // What it said about itself is not wrong for that.
    runner.check_details(ROUTES, true).expect("it is listed");
    assert!(!runner::Handle::new(runner).has_routes());
}
