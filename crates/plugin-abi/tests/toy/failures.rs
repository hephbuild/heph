//! Where a payload fails between protocol numbers: what a broken converter does is blamed on its
//! number, and what a converter does not take arrives as the error that it is.

use super::chain::{RESHAPES, stepped};
use super::forms::{Forms as _, Half, Visit, between, bytes, each_half, forms, kept, references};
use super::numbers::at;
use super::references::Objects;
use super::session::{Bytes, Refs};
use plugin_abi::codec::{Bad, Newest, Past, What};
use plugin_abi::op::Terms;
use plugin_abi::reshape::{
    Carried as _, Direction, Failed, Hop, Refuse, Removal, RemovalReply, Step, Steps, Way, Why,
};
use std::cell::Cell;
use std::collections::BTreeSet;

/// What a converter can do wrong, whatever its message is.
#[derive(Debug, Clone, Copy, PartialEq, Eq, PartialOrd, Ord)]
enum Mistake {
    /// To refuse what can be said.
    Refuses,
    /// To leave the message as it was. If an op took over from another at this number, that is a step
    /// that does not turn the op.
    Forgets,
    /// To name references that there are not.
    Numbers,
}

const MISTAKES: [Mistake; 3] = [Mistake::Refuses, Mistake::Forgets, Mistake::Numbers];

thread_local! {
    /// The number whose converter makes a mistake, and which.
    static MISTAKE: Cell<Option<(Mistake, u32)>> = const { Cell::new(None) };
    /// Whether it made any difference.
    static MADE: Cell<bool> = const { Cell::new(false) };
    /// How many converters have run.
    pub static CONVERTED: Cell<usize> = const { Cell::new(0) };
}

/// The converters of a payload, which make the mistake that [`MISTAKE`] says.
pub struct Erring<W>(W);

fn err<C: Past + Clone + PartialEq>(
    right: Step<C>,
    message: &mut C,
    number: u32,
    hop: &mut Hop<'_>,
) -> Result<(), Refuse> {
    CONVERTED.set(CONVERTED.get() + 1);
    let before = message.clone();
    right(message, number, hop)?;
    let mistake = MISTAKE.get().filter(|(_, at)| *at == number);
    let made = match mistake.map(|(mistake, _)| mistake) {
        None => return Ok(()),
        Some(Mistake::Refuses) => {
            MADE.set(true);
            return Err(Refuse::malformed("no"));
        }
        Some(Mistake::Forgets) => {
            let changed = *message != before;
            *message = before;
            changed
        }
        Some(Mistake::Numbers) => {
            let mut kept = vec![0; 9];
            message.renumber(&mut kept);
            kept.len() > 9
        }
    };
    MADE.set(made);
    Ok(())
}

impl<M: Newest, W: Way<M, Carried: Clone + PartialEq>> Way<M> for Erring<W> {
    type Carried = W::Carried;
    const STEPS: Steps<W::Carried> = Steps {
        up: |m, number, hop| err(W::STEPS.up, m, number, hop),
        down: |m, number, hop| err(W::STEPS.down, m, number, hop),
        ..W::STEPS
    };
}

impl<W: Removal<Request: Clone + PartialEq>> Removal for Erring<W> {
    type Request = W::Request;
    type Reply = W::Reply;
    const REQUEST: Steps<W::Request> = Steps {
        up: |m, number, hop| err(W::REQUEST.up, m, number, hop),
        down: |m, number, hop| err(W::REQUEST.down, m, number, hop),
        ..W::REQUEST
    };
    const UNTIL: u32 = W::UNTIL;

    fn answer(request: W::Request, hop: &mut Hop<'_>) -> Result<W::Reply, Refuse> {
        CONVERTED.set(CONVERTED.get() + 1);
        W::answer(request, hop)
    }
}

impl<W> RemovalReply for Erring<W>
where
    W: RemovalReply<Request: Clone + PartialEq, Reply: Clone + PartialEq>,
{
    const REPLY: Steps<W::Reply> = Steps {
        up: |m, number, hop| err(W::REPLY.up, m, number, hop),
        down: |m, number, hop| err(W::REPLY.down, m, number, hop),
        ..W::REPLY
    };
}

/// Every message that can go between this side and a peer of each number, either way. What is off
/// there has a fallback, or is refused before: that is no converter's.
fn each_case<H: Half>(mut case: impl FnMut(Direction, u32, &H::Carried)) {
    let newest = forms::<H::Carried>(H::HERE);
    for peer in 1..=H::LAST {
        for way in H::WAYS {
            match way {
                Direction::Up => {
                    let older = forms::<H::Carried>(peer);
                    older.iter().for_each(|form| case(*way, peer, form));
                }
                Direction::Down => {
                    let features = at(peer).features;
                    let can = newest
                        .iter()
                        .filter(|m| m.check(H::HERE, &features).is_ok());
                    can.for_each(|form| case(*way, peer, form));
                }
            }
        }
    }
}

/// One message, over the wire or to it.
fn cross<H: Half>(
    way: Direction,
    message: &H::Carried,
    refs: Refs,
    terms: &Terms,
) -> anyhow::Result<()> {
    match way {
        Direction::Up => H::taken(bytes(message), refs, terms),
        Direction::Down => H::send(message.clone(), refs, terms).map(drop),
    }
}

/// The [`Failed`] that an error is. It says which op, which step and why, and nothing else.
fn failed<'a>(error: &'a anyhow::Error, case: &str) -> &'a Failed {
    let failed = error.downcast_ref::<Failed>().expect(case);
    let (op, number) = (failed.op, failed.number);
    let step = match failed.direction {
        Direction::Up => format!("{op}: from protocol {} to {number}: ", number - 1),
        Direction::Down => format!("{op}: from protocol {number} to {}: ", number - 1),
    };
    let text = error.to_string();
    let why = text.strip_prefix(&step).expect(case);
    match &failed.why {
        Why::Refused(_) => assert!(why.contains(" cannot be said: "), "{case}: {why}"),
        Why::Left(bad) => assert_eq!(why, format!("the conversion went wrong: {bad}"), "{case}"),
    }
    failed
}

struct Blamed;

impl Visit for Blamed {
    fn half<H: Half>(&mut self) {
        let (op, side) = (H::STEPS.op, H::SIDE);
        let (mut names, mut blamed) = (false, BTreeSet::new());
        each_case::<H>(|way, peer, form| {
            let (terms, count) = (at(peer), references(form).expect("they fit"));
            names |= count > 0;
            let hops = H::STEPS.reshapes.iter().filter(|hop| **hop > peer);
            for (hop, mistake) in hops.flat_map(|hop| MISTAKES.map(|mistake| (*hop, mistake))) {
                let case = format!("{op} {side}, {mistake:?}, {way:?} {hop}, {peer}: {form:?}");
                let objects = Objects::default();
                MADE.set(false);
                MISTAKE.set(Some((mistake, hop)));
                let crossed = cross::<H::Broken>(way, form, objects.refs(count), &terms);
                MISTAKE.set(None);
                assert_eq!(objects.held(), 0, "{case}");
                if !MADE.get() {
                    // At most a converter does not take the message.
                    if let Err(error) = crossed {
                        let why = &failed(&error, &case).why;
                        assert!(matches!(why, Why::Refused(_)), "{case}: {error}");
                    }
                    continue;
                }
                let error = crossed.expect_err(&case);
                let failed = failed(&error, &case);
                let named = (failed.op, failed.number, failed.direction);
                assert_eq!(named, (op, hop, way), "{case}: {error}");
                let as_made = match (&failed.why, mistake) {
                    (Why::Refused(why), Mistake::Refuses) => *why == Refuse::malformed("no"),
                    (Why::Left(bad), Mistake::Forgets) => matches!(bad.what, What::NotLive(_)),
                    (Why::Left(bad), Mistake::Numbers) => matches!(bad.what, What::NoReference(_)),
                    _ => false,
                };
                assert!(as_made, "{case}: {error}");
                blamed.insert((way == Direction::Up, hop, mistake));
            }
        });
        // Each mistake has made a difference at each number.
        for way in H::WAYS {
            for hop in H::STEPS.reshapes {
                let made = |m: &Mistake| blamed.contains(&(*way == Direction::Up, *hop, *m));
                let made: Vec<_> = MISTAKES.into_iter().filter(made).collect();
                let can = MISTAKES.get(..if names { 3 } else { 2 });
                assert_eq!(Some(&*made), can, "{op} {side}, {way:?} {hop}");
            }
        }
    }
}

/// A converter that does not do its job is what the error names, by its number. Every reference is
/// ended.
#[test]
fn a_broken_converter_is_blamed() {
    each_half(&mut Blamed);
}

/// The removed ops whose reply can be one that the number which took them away does not have.
#[derive(Default)]
struct Misanswered(BTreeSet<&'static str>);

impl Visit for Misanswered {
    fn half<H: Half>(&mut self) {
        let op = H::STEPS.op;
        // Only the reply of a removed op is a converter's from the start.
        if H::WAYS != [Direction::Down] {
            return;
        }
        for peer in 1..=H::LAST {
            let terms = at(peer);
            for form in H::Carried::all() {
                let Err(bad) = form.check(H::HERE, &terms.features) else {
                    continue;
                };
                let case = format!("{op} at {peer}: {form:?}");
                let error = H::send(form, Refs::default(), &terms).expect_err(&case);
                let blamed = Failed {
                    op,
                    number: H::HERE,
                    direction: Direction::Up,
                    why: Why::Left(bad),
                };
                assert_eq!(*failed(&error, &case), blamed, "{case}");
                self.0.insert(op);
            }
        }
    }
}

/// Nobody but the converter has made the reply of an op that is gone. So the converter is what the
/// error names if it answers as an older number would have, with what is off, or as an op from before
/// the one that is gone: a hint, not advice.
#[test]
fn a_wrong_answer_is_the_converters() {
    let mut wrong = Misanswered::default();
    each_half(&mut wrong);
    assert_eq!(wrong.0, BTreeSet::from(["executor.advise", "heph.palette"]));
}

/// What the real converters do not take.
#[derive(Default)]
struct Refusals {
    /// Which payload, and the whole error.
    rows: BTreeSet<String>,
    /// The number of the converter, and why.
    whys: BTreeSet<(u32, String)>,
}

impl Visit for Refusals {
    fn half<H: Half>(&mut self) {
        let (op, side) = (H::STEPS.op, H::SIDE);
        each_case::<H>(|way, peer, form| {
            let (terms, objects) = (at(peer), Objects::default());
            let refused = stepped(form, &H::STEPS, way, peer).and_then(|message| {
                let answered = H::answered(message, &mut Hop::of(&terms));
                answered.map_err(|refuse| (H::HERE, refuse))
            });
            let case = format!("{op} {side}, {way:?} at {peer}: {form:?}");
            let refs = objects.refs(references(form).expect("they fit"));
            let crossed = cross::<H>(way, form, refs, &terms);
            assert_eq!(objects.held(), 0, "{case}");
            let Err((number, refuse)) = refused else {
                return crossed.expect(&case);
            };
            let error = crossed.expect_err(&case);
            let expected = Failed {
                op,
                number,
                direction: way,
                why: Why::Refused(refuse),
            };
            assert_eq!(*failed(&error, &case), expected, "{case}");
            let error = error.to_string();
            let (_, why) = error.split_once(" cannot be said: ").expect(&case);
            self.whys.insert((number, why.to_owned()));
            self.rows.insert(format!("{side}, {error}"));
        });
    }
}

/// Each payload that a converter does not take, with the number of that converter.
#[rustfmt::skip]
const REFUSALS: &[&str] = &[
    "reply, driver.parse: from protocol 11 to 12: Terminal cannot be said: a terminal of an unknown kind",
    "reply, driver.parse: from protocol 5 to 4: Def cannot be said: a terminal without a known kind",
    "reply, executor.advise: from protocol 14 to 13: AdviseReply cannot be said: more than one that is taken",
    "reply, executor.files: from protocol 12 to 11: Artifact cannot be said: a file without a path",
    "reply, executor.files: from protocol 12 to 11: FilesReply cannot be said: more than one artifact",
    "reply, executor.result: from protocol 12 to 11: Artifact cannot be said: a file without a path",
    "reply, hook.settled: from protocol 12 to 11: EndedReply cannot be said: a note",
    "reply, hook.settled: from protocol 14 to 13: SettledReply cannot be said: more than one note",
    "reply, runner.exec: from protocol 12 to 11: ExecReply cannot be said: another host",
    "request, driver.parse: from protocol 12 to 11: ParseRequest cannot be said: nobody who asks",
    "request, driver.preflight: from protocol 11 to 12: Terminal cannot be said: a terminal of an unknown kind",
    "request, driver.preflight: from protocol 5 to 4: Def cannot be said: a terminal without a known kind",
    "request, executor.advise: from protocol 14 to 15: AdviseRequest cannot be said: a target without a name",
    "request, executor.files: from protocol 12 to 11: FilesRequest cannot be said: more than one target",
    "request, executor.result: from protocol 12 to 11: ResultRequest cannot be said: more than one output",
    "request, heph.palette: from protocol 11 to 12: PaletteRequest cannot be said: a palette of no terminal",
    "request, heph.palette: from protocol 11 to 12: Terminal cannot be said: a terminal of an unknown kind",
    "request, hook.settled: from protocol 11 to 12: Terminal cannot be said: a terminal of an unknown kind",
    "request, hook.settled: from protocol 12 to 11: EndedRequest cannot be said: why a target failed",
    "request, hook.settled: from protocol 14 to 13: SettledRequest cannot be said: more than one target",
    "request, runner.exec: from protocol 12 to 11: ExecRequest cannot be said: a command that is no line for `sh`",
    "request, runner.pause: from protocol 14 to 15: PauseRequest cannot be said: a run is not paused any more",
];

/// A refusal arrives as the error of the first step that refuses, whatever other steps there are,
/// and every reference is ended. The table has each refusal of the toy's converters.
#[test]
fn a_refusal_arrives_as_it_is() {
    let mut refusals = Refusals::default();
    each_half(&mut refusals);
    let rows: Vec<_> = refusals.rows.iter().collect();
    assert_eq!(rows, REFUSALS, "{rows:#?}");

    let files = [
        include_str!("revs/r0005.rs"),
        include_str!("revs/r0012.rs"),
        include_str!("revs/r0013.rs"),
        include_str!("revs/r0014.rs"),
        include_str!("revs/r0015.rs"),
    ];
    assert_eq!(files.len(), RESHAPES.len());
    let mut whys = BTreeSet::new();
    for (number, text) in RESHAPES.iter().zip(files) {
        let refused = between(text, "Refuse::malformed(\"", "\"");
        whys.extend(refused.map(|why| (*number, why.to_owned())));
    }
    // It would take 2^32 of them.
    assert!(whys.remove(&(15, "too many targets".to_owned())));
    // In a call the fallback of `artifact.modified` has taken it out before.
    assert!(whys.remove(&(12, "a file that says when it was made".to_owned())));
    assert_eq!(refusals.whys, whys);
}

/// Whether a payload of a peer at this number goes through converters.
fn is_converted<H: Half>(peer: u32) -> bool {
    // A converter answers the request of an op that is gone, whatever came before.
    let is_gone = H::LAST < H::HERE;
    is_gone || H::STEPS.reshapes.iter().any(|number| *number > peer)
}

/// What is wrong with bytes that no converter may see. Every reference is ended.
fn stopped<H: Half>(data: Bytes, count: usize, terms: &Terms, case: &str) -> Bad {
    let (objects, before) = (Objects::default(), CONVERTED.get());
    let taken = H::Broken::taken(data, objects.refs(count), terms);
    let error = taken.expect_err(case);
    assert_eq!(CONVERTED.get(), before, "{case}: {error}");
    assert_eq!(objects.held(), 0, "{case}: {error}");
    let text = format!("{}: a message of protocol {}", H::STEPS.op, terms.number);
    assert_eq!(error.to_string(), text, "{case}");
    error.downcast_ref::<Bad>().expect(case).clone()
}

#[derive(Default)]
struct Stopped {
    /// Which element came from a peer whose number does not have it.
    newer: BTreeSet<(&'static str, u32)>,
    /// Whether a position was past the end, and whether two fields named one.
    past: bool,
    shared: bool,
}

impl Visit for Stopped {
    fn half<H: Half>(&mut self) {
        if !H::WAYS.contains(&Direction::Up) {
            return;
        }
        let all = H::Carried::all();
        for peer in (1..=H::LAST).filter(|peer| is_converted::<H>(*peer)) {
            let terms = at(peer);
            let hops = H::STEPS.reshapes.iter().filter(|number| **number > peer);
            let converters = hops.count() + usize::from(H::LAST < H::HERE);
            for form in &all {
                let case = format!("{} {}, {peer}: {form:?}", H::STEPS.op, H::SIDE);
                let (data, named) = (bytes(form), kept(&mut form.clone()).len());
                if let Err(bad) = form.check(peer, &terms.features) {
                    // Of another op than the number has: its bytes are something else there, or nothing.
                    let read = H::Carried::read(peer, &data, &terms.decode);
                    if !read.is_ok_and(|read| read == *form) {
                        continue;
                    }
                    if let What::NotLive(number) = bad.what {
                        self.newer.insert((bad.at, number));
                    }
                    assert_eq!(stopped::<H>(data, named, &terms, &case), bad, "{case}");
                    continue;
                }
                let Some(count) = references(form) else {
                    let bad = stopped::<H>(data, named, &terms, &case);
                    let past = matches!(bad.what, What::NoReference(_));
                    let shared = matches!(bad.what, What::SharedReference(_));
                    assert!(past || shared, "{case}: {bad}");
                    self.past |= past;
                    self.shared |= shared;
                    continue;
                };

                // It is good, and stops with anything more.
                let bad = stopped::<H>(data.clone(), count + 1, &terms, &case);
                let unnamed = u32::try_from(count).expect("a few");
                assert_eq!(bad.what, What::UnnamedReference(unnamed), "{case}");
                // Field 99 is the number 1.
                let more = [&data[..], &[0x98, 0x06, 0x01]].concat();
                let bad = stopped::<H>(more.into(), count, &terms, &case);
                assert_eq!(bad.what, What::UnknownField(99), "{case}");
                let (objects, before) = (Objects::default(), CONVERTED.get());
                let taken = H::Broken::taken(data, objects.refs(count), &terms);
                // By itself it reaches them all, or those up to the one that refuses it.
                let fewest = if taken.is_ok() { converters } else { 1 };
                let ran = CONVERTED.get() - before;
                assert!((fewest..=converters).contains(&ran), "{case}: {ran}");
            }
        }
    }
}

/// What the peer's own number does not have is the peer's fault, and no converter sees it. Nor does
/// one see a message that its references do not fit.
#[test]
fn a_newer_element_stops_before_any_converter() {
    let mut stopped = Stopped::default();
    each_half(&mut stopped);
    assert!(stopped.past && stopped.shared);

    // Each element that came with a converter has come from a peer of the number before.
    let checks = include_str!("generated/codec.rs");
    let mut newer = BTreeSet::new();
    for live in between(checks, "codec::live(\"", ")?;") {
        let [element, _, since, _] = live.split(", ").collect::<Vec<_>>()[..] else {
            panic!("{live}");
        };
        let since: u32 = since.parse().expect("a number");
        if RESHAPES.contains(&since) {
            newer.insert((element.trim_end_matches('"'), since - 1));
        }
    }
    assert!(newer.len() >= 5, "{newer:?}");
    let unseen: Vec<_> = newer.difference(&stopped.newer).collect();
    assert!(unseen.is_empty(), "{unseen:?}");
}
