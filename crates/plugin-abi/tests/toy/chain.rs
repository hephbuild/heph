//! The laws that converters keep, for every payload that they reach, in every form, at every number.
//!
//! For two numbers next to each other, `x` a message of the older and `y` one of the newer:
//! - `down(up(x)) == x`, but for what the newer number took away with nothing in its place
//!   ([`GONE`]), wherever `up` takes `x`;
//! - `up(down(y)) == y`, wherever `down` takes `y`.
//!
//! What a converter does not take is counted in a table. And a payload that crosses several numbers
//! is what the single steps make of it.

use super::forms::{Forms, Half, Visit, between, bytes, each_half, forms, kept, references};
use super::numbers::at;
use super::references::Objects;
use super::session::{Refs, Remote};
use super::wire;
use plugin_abi::codec::Past as _;
use plugin_abi::op::Terms;
use plugin_abi::positions::Refs as _;
use plugin_abi::reshape::{Carried as _, Direction, Hop, Refuse, Reshaped, Step, Steps};
use std::any::Any;
use std::collections::BTreeSet;

/// An element that a number took away with nothing in its place: the number, the element, and what
/// takes it out of a message of the number before. `true`: it was there.
type Gone = (u32, &'static str, fn(&mut dyn Any) -> bool);

/// The one list of exemptions from the first law.
const GONE: &[Gone] = &[(12, "ParseRequest.trace", |m| {
    let request = m.downcast_mut::<wire::ParseRequest>();
    request.is_some_and(|m| m.trace.take().is_some())
})];

/// Takes out what is gone at this number.
fn without_gone<M: Forms>(message: &mut M, number: u32, needed: &mut BTreeSet<&'static str>) {
    for (_, element, take) in GONE.iter().filter(|(by, ..)| *by == number) {
        if take(message) {
            needed.insert(element);
        }
    }
}

/// One step, outside of any op.
pub fn step<M: Clone>(message: &M, step: Step<M>, number: u32, terms: &Terms) -> Result<M, Refuse> {
    let mut message = message.clone();
    step(&mut message, number, &mut Hop::of(terms))?;
    Ok(message)
}

/// Every step between `peer` and the newest number, or the one that a payload ends at. `Err` has the
/// number that refused.
pub fn stepped<M: Clone>(
    message: &M,
    steps: &Steps<M>,
    way: Direction,
    peer: u32,
) -> Result<M, (u32, Refuse)> {
    let terms = at(peer);
    let hops = steps.reshapes.iter().copied().filter(|hop| *hop > peer);
    let one = |message: M, (hop, run)| step(&message, run, hop, &terms).map_err(|why| (hop, why));
    match way {
        Direction::Up => hops
            .map(|hop| (hop, steps.up))
            .try_fold(message.clone(), one),
        Direction::Down => {
            let hops = hops.rev().map(|hop| (hop, steps.down));
            hops.into_iter().try_fold(message.clone(), one)
        }
    }
}

#[derive(Default)]
struct Laws {
    messages: Vec<&'static str>,
    /// What converters did not take.
    refused: Vec<String>,
    /// The exemptions that a message needed.
    needed: BTreeSet<&'static str>,
}

impl Laws {
    /// Both laws of one converter, at each number up to `here`.
    fn hold<M: Forms>(&mut self, name: &str, steps: &Steps<M>, here: u32) {
        for number in 2..=here {
            let (older, newer) = (at(number - 1), at(number));
            let old = forms::<M>(number - 1);
            if !steps.reshapes.contains(&number) {
                // A number that only adds takes nothing away.
                for x in old {
                    let same = x.check(number, &newer.features);
                    assert_eq!(same, Ok(()), "{name}, {number} is no reshape: {x:?}");
                }
                continue;
            }
            let new = forms::<M>(number);
            let [mut up_refused, mut down_refused] = [0; 2];
            for x in &old {
                let Ok(up) = step(x, steps.up, number, &newer) else {
                    up_refused += 1;
                    continue;
                };
                up.check(number, &newer.features).expect("a newer one");
                assert_eq!(up.keyed(), x.keyed(), "{name}, up to {number}: {x:?}");
                let mut left = x.clone();
                without_gone(&mut left, number, &mut self.needed);
                let back = step(&up, steps.down, number, &newer);
                assert_eq!(back, Ok(left), "{name}, up to {number}: {x:?}");
            }
            for y in &new {
                let Ok(down) = step(y, steps.down, number, &newer) else {
                    down_refused += 1;
                    continue;
                };
                down.check(number - 1, &older.features)
                    .expect("an older one");
                assert_eq!(down.keyed(), y.keyed(), "{name}, down from {number}: {y:?}");
                let back = step(&down, steps.up, number, &newer);
                assert_eq!(back.as_ref(), Ok(y), "{name}, down from {number}");
            }
            for (way, refused, all) in
                [("up to", up_refused, old), ("down from", down_refused, new)]
            {
                if refused > 0 {
                    let all = all.len();
                    let row = format!("{name}, {way} {number}: {refused} of {all}");
                    self.refused.push(row);
                }
            }
        }
    }

    /// Of a message with a converter of its own.
    fn message<M: Forms + Reshaped>(&mut self) {
        let steps = Steps {
            op: M::NAME,
            reshapes: RESHAPES,
            up: M::up,
            down: M::down,
        };
        self.messages.push(M::NAME);
        self.hold(M::NAME, &steps, super::features::NEWEST);
    }
}

impl Visit for Laws {
    fn half<H: Half>(&mut self) {
        let name = format!("{} {}", H::STEPS.op, H::SIDE);
        self.hold(&name, &H::STEPS, H::HERE);
    }
}

/// The numbers that changed something.
pub const RESHAPES: &[u32] = &[5, 12, 13, 14, 15];

/// How many forms each converter does not take.
#[rustfmt::skip]
const REFUSED: &[&str] = &[
    // A file without a path, or with a feature's field, which the fallback takes out before.
    "Artifact, down from 12: 12 of 20",
    // A terminal without a kind that is known. The value 0 is, but it says nothing.
    "Def, down from 5: 48 of 120",
    "Def, up to 12: 24 of 120",
    // Nobody who asks.
    "ParseRequest, down from 12: 4 of 12",
    // Two outputs.
    "ResultRequest, down from 12: 8 of 14",
    "Terminal, up to 12: 1 of 4",
    "driver.parse request, down from 12: 4 of 12",
    "driver.parse reply, down from 5: 48 of 121",
    "driver.parse reply, up to 12: 24 of 121",
    "driver.preflight request, down from 5: 48 of 121",
    "driver.preflight request, up to 12: 24 of 121",
    "executor.result request, down from 12: 8 of 14",
    "executor.result reply, down from 12: 117 of 146",
    // Two targets, two artifacts, and two that were taken.
    "executor.files request, down from 12: 1 of 10",
    "executor.files reply, down from 12: 137 of 146",
    "executor.advise request, down from 14: 8 of 14",
    "executor.advise reply, down from 14: 1 of 4",
    // The terminals again.
    "heph.palette request, up to 12: 2 of 10",
    "heph.palette reply, up to 12: 13 of 65",
    "hook.settled request, up to 12: 2 of 10",
    // Why a target failed.
    "hook.settled request, down from 12: 8 of 16",
    // Two targets.
    "hook.settled request, down from 14: 32 of 56",
    // A note, and two of them.
    "hook.settled reply, down from 12: 1 of 2",
    "hook.settled reply, down from 14: 4 of 7",
    // What is no line for `sh`, and another host.
    "runner.exec request, down from 12: 3 of 5",
    "runner.exec reply, down from 12: 3 of 6",
];

#[test]
fn laws() {
    let mut laws = Laws::default();
    // Those with a converter of their own.
    laws.message::<wire::Artifact>();
    laws.message::<wire::Def>();
    laws.message::<wire::ParseRequest>();
    laws.message::<wire::ResultRequest>();
    laws.message::<wire::Terminal>();
    let generated = include_str!("generated/reshapes.rs");
    let reshaped = between(generated, "\nimpl Reshaped for wire::", "\n}\n");
    let own = reshaped.filter(|lines| lines.contains("revs::"));
    let own: Vec<_> = own.filter_map(|lines| lines.split(' ').next()).collect();
    assert_eq!(laws.messages, own);
    let numbers = between(generated, "\npub trait Reshape", " ");
    let numbers = numbers.map(|n| n.parse().expect("a number"));
    let numbers: Vec<u32> = numbers.collect();
    assert_eq!(RESHAPES, numbers);
    each_half(&mut laws);
    assert_eq!(laws.refused, REFUSED, "{:#?}", laws.refused);
    let exempt: BTreeSet<_> = GONE.iter().map(|(_, element, _)| *element).collect();
    assert_eq!(laws.needed, exempt, "an exemption that nothing needs");
}

/// References of a message, and one more handle on each.
fn shared(objects: &Objects, message: &impl Forms) -> (Refs, Vec<Remote>) {
    let count = references(message).expect("they fit");
    let mut refs = objects.refs(count);
    let mine: Vec<_> = (0..)
        .take(count)
        .map(|at| refs.take(Some(at)).expect("that many"))
        .collect();
    (mine.iter().cloned().collect(), mine)
}

/// What came is `expected`, which has the positions that the references had in `mine`: each is with
/// the field that named it, and no other is left.
fn arrived_as<M: Forms>(
    (mut came, mut refs): (M, Refs),
    mut expected: M,
    (objects, mine): (&Objects, &[Remote]),
    case: &str,
) {
    let (now, before) = (kept(&mut came), kept(&mut expected));
    assert_eq!(came, expected, "{case}");
    assert_eq!(
        (now.len(), refs.len()),
        (before.len(), before.len()),
        "{case}"
    );
    assert_eq!(objects.held(), mine.len(), "{case}");
    for (now, before) in now.into_iter().zip(before) {
        let mine = mine.get(before).expect("one of them");
        let crossed = mine.crossed();
        let one = refs.take(u32::try_from(now).ok()).expect("it is there");
        one.send_unknown(1);
        assert_eq!(mine.crossed(), crossed + 1, "{case}");
    }
}

/// What a session gets and gives, against the single steps.
#[derive(Default)]
struct Chain {
    needed: BTreeSet<&'static str>,
}

impl Chain {
    /// From an older peer, and back to it: the bytes that it had sent.
    fn up<H: Half>(&mut self, peer: u32, hops: &[u32], old: H::Carried, case: &str) {
        let Ok(steps) = stepped(&old, &H::STEPS, Direction::Up, peer) else {
            return;
        };
        assert_eq!(steps.keyed(), old.keyed(), "{case}");
        let (objects, terms) = (Objects::default(), at(peer));
        let (refs, mine) = shared(&objects, &old);
        let came = H::receive(bytes(&old), refs, &terms).expect(case);
        let back = came.0.clone();
        if H::LAST < H::HERE {
            // The op is gone. Nobody is left who would want its references.
            let mut steps = steps;
            kept(&mut steps);
            assert_eq!((came.0, objects.held()), (steps, mine.len()), "{case}");
            return;
        }
        arrived_as(came, steps, (&objects, &mine), case);
        let mut left = old;
        for hop in hops {
            without_gone(&mut left, *hop, &mut self.needed);
        }
        if !hops.is_empty() {
            kept(&mut left);
        }
        let (refs, _mine) = shared(&objects, &back);
        let (sent, _) = H::send(back, refs, &terms).expect(case);
        assert_eq!(sent, bytes(&left), "{case}");
    }

    /// To an older peer, and what comes back of it.
    fn down<H: Half>(&mut self, peer: u32, new: &H::Carried, case: &str) {
        let (objects, terms) = (Objects::default(), at(peer));
        // What is off there has a fallback, or is refused: that is no converter's.
        if new.check(H::HERE, &terms.features).is_err() {
            return;
        }
        let Ok(steps) = stepped(new, &H::STEPS, Direction::Down, peer) else {
            return;
        };
        assert_eq!(steps.keyed(), new.keyed(), "{case}");
        let (refs, mine) = shared(&objects, new);
        let (sent, refs) = H::send(new.clone(), refs, &terms).expect(case);
        let read = H::Carried::read(peer, &sent, &terms.decode).expect(case);
        let named = refs.len();
        arrived_as((read, refs), steps, (&objects, &mine), case);
        if H::WAYS.contains(&Direction::Up) {
            let refs = objects.refs(named);
            let mut came = H::receive(sent, refs, &terms).expect(case).0;
            let mut new = new.clone();
            kept(&mut came);
            kept(&mut new);
            assert_eq!(came, new, "{case}");
        }
    }
}

impl Visit for Chain {
    fn half<H: Half>(&mut self) {
        let newest = forms::<H::Carried>(H::HERE);
        for peer in 1..=H::LAST {
            let hops = H::STEPS.reshapes.iter().copied();
            let hops: Vec<_> = hops.filter(|hop| *hop > peer).collect();
            for way in H::WAYS {
                let older = matches!(way, Direction::Up).then(|| forms::<H::Carried>(peer));
                for form in older.as_ref().unwrap_or(&newest) {
                    let (op, side) = (H::STEPS.op, H::SIDE);
                    let case = format!("{op} {side}, {way:?} at {peer}: {form:?}");
                    match way {
                        Direction::Up => self.up::<H>(peer, &hops, form.clone(), &case),
                        Direction::Down => self.down::<H>(peer, form, &case),
                    }
                }
            }
        }
    }
}

/// A payload over several numbers is what the single steps make of it, both ways; what comes back is
/// what was sent; what a cache key covers is the same bytes at every number; and each reference
/// stays with the field that named it, or is ended with it.
#[test]
fn a_chain_equals_its_steps() {
    let mut chain = Chain::default();
    each_half(&mut chain);
    let exempt: BTreeSet<_> = GONE.iter().map(|(_, element, _)| *element).collect();
    assert_eq!(chain.needed, exempt);
}
