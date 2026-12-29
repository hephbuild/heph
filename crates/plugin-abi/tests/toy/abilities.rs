//! What the author of a component opts into, from the list in its main trait to what heph calls.

use super::calling::{block_on, every_reason, receive};
use super::crossing::{allocations, without};
use super::numbers::at;
use super::ops::{driver, hook, runner};
use super::session::{Answer, Cx, Refs, Remote};
use super::{features, pb, wire};
use buffa::Message as _;
use plugin_abi::ability::With;
use plugin_abi::feature::{Absent, Feature, Features, Why};
use plugin_abi::op::Arrived as _;
use std::sync::{Arc, Mutex};

/// The same driver, with each list that it can have.
macro_rules! drivers {
    ($($name:ident: $abilities:ty,)+) => {$(
        struct $name;

        impl driver::Driver for $name {
            type Abilities = $abilities;

            async fn parse(
                &self,
                _: pb::ParseRequest,
                _: Refs,
                _: Cx,
            ) -> anyhow::Result<pb::ParseReply> {
                Ok(pb::ParseReply::default())
            }

            async fn events(&self, _: pb::EventsRequest, _: Cx) -> anyhow::Result<pb::EventsReply> {
                Ok(pb::EventsReply::default())
            }
        }
    )+};
}

drivers! {
    Plain: (),
    Checks: With<driver::ability::Preflight>,
    // Not in the order of the names.
    Both: With<driver::ability::Preflight, With<driver::ability::Locate>>,
    Again: With<driver::ability::Preflight, With<driver::ability::Preflight>>,
}

macro_rules! preflight {
    ($($name:ident)+) => {$(
        impl driver::Preflight for $name {
            async fn preflight(
                &self,
                _: pb::PreflightRequest,
                _: Cx,
            ) -> anyhow::Result<pb::PreflightReply> {
                Ok(pb::PreflightReply::default().with_done(true))
            }
        }
    )+};
}

preflight!(Checks Both Again);

impl driver::Locate for Both {
    async fn locate(&self, request: pb::LocateRequest, _: Cx) -> anyhow::Result<pb::LocateReply> {
        let addr = request.addr.unwrap_or_default();
        Ok(pb::LocateReply::default().with_path(format!("where {addr} is")))
    }
}

/// heph's side of a driver, on a connection.
fn heph_has<T: driver::Driver>(
    entry: driver::Entry<T>,
    connection: &Features,
) -> (Remote, driver::Handle) {
    let remote = receive(connection, &driver::ABILITIES, entry.serve(connection));
    (remote.clone(), driver::Handle::new(remote))
}

fn implements<T: driver::Driver>(
    entry: driver::Entry<T>,
    connection: &Features,
) -> Vec<&'static str> {
    entry.serve(connection).implements
}

const PREFLIGHT: &Feature = &features::DRIVER_PREFLIGHT;
const LOCATE: &Feature = &features::DRIVER_LOCATE;

/// Per component, sorted, and once each.
#[test]
fn implements_is_what_was_registered() {
    use driver::Entry;
    let on = &without(&[]);
    assert_eq!(implements(Entry::new("a", Plain), on), [""; 0]);
    assert_eq!(implements(Entry::new("a", Checks), on), [PREFLIGHT.name]);
    assert_eq!(implements(Entry::new("a", Again), on), [PREFLIGHT.name]);
    let both = implements(Entry::new("a", Both), on);
    assert_eq!(both, [LOCATE.name, PREFLIGHT.name]);
    let served = Entry::new("compile", Both).serve(on);
    assert_eq!(served.name, "compile");
}

/// The options of a plugin can take an ability back, which its author implements.
#[test]
fn unregistered_impl_is_not_listed() {
    let on = &without(&[]);
    let entry = driver::Entry::new("compile", Both).without_preflight();
    assert_eq!(
        format!("{entry:?}"),
        r#"Entry { name: "compile", abilities: ["driver.locate"], .. }"#
    );
    let served = entry.serve(on);
    assert_eq!(served.implements, [LOCATE.name]);
    let why = served.features.absent(PREFLIGHT).map(|absent| absent.why);
    assert_eq!(why, Some(Why::NotImplemented));
    assert!(served.features.has(LOCATE));
}

/// What the connection lacks is left out, and an op of it is answered like one that never was.
#[test]
fn implements_skips_what_is_off() {
    let off = &without(&[PREFLIGHT]);
    let served = driver::Entry::new("compile", Both).serve(off);
    assert_eq!(served.implements, [LOCATE.name]);
    assert!(!served.features.has(PREFLIGHT) && served.features.has(LOCATE));

    let says = |remote: &Remote, id| match remote.send_unknown(id) {
        Answer::Now(Err(error)) => Some(error.to_string()),
        _ => None,
    };
    let (remote, _) = heph_has(driver::Entry::new("compile", Both), off);
    assert_eq!(says(&remote, 12).as_deref(), Some("no such op: 12"));
    assert_eq!(says(&remote, 99).as_deref(), Some("no such op: 99"));
    assert_eq!(says(&remote, 16), None, "the other ability is there");
    let (remote, _) = heph_has(driver::Entry::new("compile", Plain), &without(&[]));
    assert_eq!(says(&remote, 12).as_deref(), Some("no such op: 12"));
}

/// Each op goes to its own ability.
#[test]
fn both_abilities_are_reached() {
    let on = &without(&[]);
    let (remote, handle) = heph_has(driver::Entry::new("compile", Both), on);
    assert!(handle.has_preflight() && handle.has_locate());
    let done = block_on(handle.preflight(pb::PreflightRequest::default()));
    assert_eq!(done.expect("a reply").done, Some(true));
    let place = handle.locate(pb::LocateRequest::default().with_addr("//a:b"));
    let place = block_on(place.expect("it is there")).expect("a reply");
    assert_eq!(place.path.as_deref(), Some("where //a:b is"));
    block_on(handle.events(pb::EventsRequest::default())).expect("the main trait");
    assert_eq!(remote.crossed(), 3);
}

#[test]
fn unlisted_never_crosses() {
    let (remote, handle) = heph_has(driver::Entry::new("compile", Plain), &without(&[]));
    assert!(!handle.has_preflight() && !handle.has_locate());
    let stated = block_on(handle.preflight(pb::PreflightRequest::default()));
    assert_eq!(stated.expect("a reply").done, Some(false));
    let refused = handle.locate(pb::LocateRequest::default());
    let feature = &features::DRIVER_LOCATE;
    let why = Why::NotImplemented;
    assert_eq!(refused.err(), Some(Absent { feature, why }));
    assert_eq!(remote.crossed(), 0);
}

/// For a `default` and a `refuse`: heph gets the same, whoever lacks it. Only `why` differs.
#[test]
fn fallback_same_for_every_reason() {
    let all = |feature| {
        let unlisted = (Why::NotImplemented, without(&[]));
        every_reason(feature).into_iter().chain([unlisted])
    };
    let mut answers = Vec::new();
    for (_, connection) in all(&features::DRIVER_PREFLIGHT) {
        let entry = driver::Entry::new("compile", Checks);
        let is_on = connection.has(PREFLIGHT);
        let entry = if is_on {
            entry.without_preflight()
        } else {
            entry
        };
        let (remote, handle) = heph_has(entry, &connection);
        let reply = block_on(handle.preflight(pb::PreflightRequest::default()));
        answers.push(reply.expect("a reply"));
        assert_eq!(remote.crossed(), 0);
    }
    let stated = pb::PreflightReply::default().with_done(false);
    assert_eq!(answers, [stated.clone(), stated.clone(), stated]);

    for (why, connection) in all(&features::DRIVER_LOCATE) {
        let entry = driver::Entry::new("compile", Both);
        let is_on = connection.has(LOCATE);
        let entry = if is_on { entry.without_locate() } else { entry };
        let (remote, handle) = heph_has(entry, &connection);
        let refused = handle.locate(pb::LocateRequest::default()).err();
        let feature = &features::DRIVER_LOCATE;
        assert_eq!(refused, Some(Absent { feature, why }));
        assert_eq!(remote.crossed(), 0);
    }
}

/// Two components of one plugin, on one connection.
#[test]
fn components_opt_in_apart() {
    let on = &without(&[]);
    let (_, plain) = heph_has(driver::Entry::new("plain", Plain), on);
    let (_, checks) = heph_has(driver::Entry::new("checks", Checks), on);
    let done = |handle: &driver::Handle| {
        let reply = block_on(handle.preflight(pb::PreflightRequest::default()));
        reply.expect("a reply").done
    };
    assert_eq!((done(&plain), done(&checks)), (Some(false), Some(true)));
}

/// Its author says so already, so that the first ability does not break the code.
#[test]
fn a_kind_without_abilities_has_a_list() {
    struct Quiet;
    impl hook::Hook for Quiet {
        type Abilities = ();

        async fn settled(&self, _: pb::SettledRequest, _: Cx) -> anyhow::Result<pb::SettledReply> {
            Ok(pb::SettledReply::default())
        }
    }
    let on = &without(&[]);
    let served = hook::Entry::new("quiet", Quiet).serve(on);
    assert_eq!(served.implements, [""; 0]);
    let handle = hook::Handle::new(receive(on, &hook::ABILITIES, served));
    block_on(handle.settled(pb::SettledRequest::default())).expect("it is told");
}

/// The way to an ability costs no box beside the one that every served op has.
#[test]
fn an_ability_costs_what_another_op_does() {
    let (_, handle) = heph_has(driver::Entry::new("compile", Both), &without(&[]));
    // The first op makes the buffer.
    drop(handle.events(pb::EventsRequest::default()));
    let (main, _pending) = allocations(|| handle.events(pb::EventsRequest::default()));
    let (ability, _pending) = allocations(|| handle.preflight(pb::PreflightRequest::default()));
    assert_eq!((main, ability), (1, 1));
}

/// The answer lies in the handle: neither the session nor the features are asked for it.
#[test]
fn to_ask_for_an_ability_costs_one_load() {
    let (remote, handle) = heph_has(driver::Entry::new("compile", Checks), &without(&[]));
    // `why` for each ability, and nothing that would lead to it.
    let (whole, session) = (size_of_val(&handle), size_of_val(&remote));
    assert!(whole > session && whole <= session + align_of::<Remote>());

    let asked = remote.asked();
    let (count, has) = allocations(|| (handle.has_preflight(), handle.has_locate()));
    assert_eq!((count, has), (0, (true, false)));
    assert_eq!(remote.asked(), asked);
}

#[test]
fn a_runner_opts_in_as_a_driver_does() {
    struct Local;
    impl runner::Runner for Local {
        type Abilities = ();

        async fn prepare(&self, _: pb::PrepareRequest, _: Cx) -> anyhow::Result<pb::PrepareReply> {
            Ok(pb::PrepareReply::default())
        }
    }
    let on = &without(&[]);
    let served = runner::Entry::new("local", Local).serve(on);
    let remote = receive(on, &runner::ABILITIES, served);
    let handle = runner::Handle::new(remote.clone());
    assert!(!handle.has_routes());
    // One slot, two ops.
    let feature = &features::RUNNER_ROUTES;
    let why = Why::NotImplemented;
    let open = handle.open_route(pb::RouteRequest::default()).err();
    let close = handle.close_route(pb::CloseRouteRequest::default()).err();
    assert_eq!(open, Some(Absent { feature, why }));
    assert_eq!(close, open);
    assert_eq!(remote.crossed(), 0);
}

/// Has an ability of which number 12 replaced one op, and number 14 took another one away.
struct Shelled;

impl runner::Runner for Shelled {
    type Abilities = With<runner::ability::Shell>;

    async fn prepare(&self, _: pb::PrepareRequest, _: Cx) -> anyhow::Result<pb::PrepareReply> {
        Ok(pb::PrepareReply::default())
    }
}

impl runner::Shell for Shelled {
    async fn exec(&self, request: pb::ExecRequest, _: Cx) -> anyhow::Result<pb::ExecReply> {
        anyhow::ensure!(request.argv == ["sh", "-c", "ls"], "another command");
        Ok(pb::ExecReply::default().with_pid(7))
    }
}

/// An ability is the same one at every number, whatever became of its ops: who has it is called
/// with the op of the number, and who does not is not called at all.
#[test]
fn an_ability_outlives_its_ops() {
    for number in 1..=features::NEWEST {
        let connection = at(number).features;
        let served = runner::Entry::new("shelled", Shelled).serve(&connection);
        assert_eq!(served.implements, ["runner.shell"]);
        let of_it = connection.of_component(&runner::ABILITIES, &served.implements);
        let ids = Arc::new(Mutex::new(Vec::new()));
        let (route, seen) = (served.route, ids.clone());
        let remote = Remote::at(number, of_it.expect("a good list"), move |arrived| {
            seen.lock().expect("the lock").push(arrived.op());
            route(arrived)
        });
        let argv = ["sh", "-c", "ls"].map(str::to_owned).into();
        let request = pb::ExecRequest {
            argv,
            ..Default::default()
        };
        let handle = runner::Handle::new(remote.clone());
        let pending = handle.exec(request.clone()).expect("it has the ability");
        let reply = block_on(pending).expect("a reply");
        assert_eq!(reply.pid, Some(7), "at {number}");
        let id = if number < 12 { 26 } else { 27 };
        assert_eq!(*ids.lock().expect("the lock"), [id], "at {number}");

        // The op that is gone, as a peer that still has it calls it.
        let resize = wire::ResizeRequest {
            rows: Some(24),
            ..Default::default()
        };
        let answer = match remote.cross(28, &resize.encode_to_vec(), Refs::default()) {
            Answer::Now(answer) => answer,
            Answer::Later(answer) => block_on(answer),
        };
        if number < 14 {
            let (bytes, _) = answer.expect("an answer");
            let reply = wire::ResizeReply::decode_from_slice(&bytes);
            assert_eq!(reply.expect("a reply").rows, Some(24), "at {number}");
        } else {
            let error = answer.map(drop).expect_err("the number has no such op");
            assert_eq!(error.to_string(), "no such op: 28");
        }

        // One without the ability.
        let none: [&str; 0] = [];
        let without = connection.of_component(&runner::ABILITIES, none);
        let remote = Remote::at(number, without.expect("a good list"), |arrived| {
            arrived.unknown()
        });
        let handle = runner::Handle::new(remote.clone());
        let (feature, why) = (&features::RUNNER_SHELL, Why::NotImplemented);
        assert_eq!(handle.exec(request).err(), Some(Absent { feature, why }));
        assert_eq!(remote.crossed(), 0);
    }
}

/// Of an ability with no op left, a plugin that is behind still says that it has it. That is a good
/// list, and nobody asks for the ability any more. A peer that calls it all the same is refused by
/// the number that took it away.
#[test]
fn an_ability_without_ops_can_still_be_listed() {
    for number in 1..=features::NEWEST {
        let connection = at(number).features;
        let listed = connection.of_component(&runner::ABILITIES, ["runner.pause"]);
        assert!(listed.expect("a good list").has(&features::RUNNER_PAUSE));

        let served = runner::Entry::new("shelled", Shelled).serve(&connection);
        let remote = Remote::at(number, connection, served.route);
        let error = match remote.send_unknown(29) {
            Answer::Now(answer) => answer.map(drop).expect_err("nobody pauses"),
            Answer::Later(_) => panic!("it is refused at once"),
        };
        let says = if number < 15 {
            "runner.pause: from protocol 14 to 15: \
             PauseRequest cannot be said: a run is not paused any more"
        } else {
            "no such op: 29"
        };
        assert_eq!(error.to_string(), says, "at {number}");
    }
}
