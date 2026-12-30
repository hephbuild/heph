//! What can be said at each protocol number, and every payload that converters can reach: what the
//! tables in `chain.rs` and `failures.rs` go through.

use super::crossing::allocations;
use super::failures::Erring;
use super::numbers::at;
use super::ops::{driver, executor, heph, hook, runner};
use super::session::{Bytes, Refs, Session};
use super::{reshapes, wire};
use buffa::{Message as _, MessageView as _, OwnedView};
use plugin_abi::codec::{Newest, Past};
use plugin_abi::op::{
    Buffer, Encoded, MessageReply, MessageRequest, Op, Owned, Removed, Reply, Request, Terms,
    Viewable, Viewed, WithRefs,
};
use plugin_abi::positions::Refs as _;
use plugin_abi::reshape::{Carried, Direction, Hop, Refuse, Removal, RemovalReply, Steps, Way};
use std::collections::{BTreeMap, BTreeSet};
use std::fmt::Debug;

/// A message in all its forms.
pub trait Forms: Past + Clone + PartialEq + Debug + 'static {
    const NAME: &'static str;

    /// Every combination of values, with the elements of all numbers in it. What a number does not
    /// have, and references that do not fit, [`forms`] leaves out.
    fn all() -> Vec<Self>;

    /// What of it is in a cache key. `None`: it holds nothing of the kind.
    fn keyed(&self) -> Option<Vec<u8>> {
        None
    }
}

/// Those that a side at this number can send.
pub fn forms<M: Forms>(number: u32) -> Vec<M> {
    let terms = at(number);
    let mut all = M::all();
    all.retain(|m| m.check(number, &terms.features).is_ok() && references(m).is_some());
    all
}

/// How many references the message comes with. `None`: no number of them fits it.
pub fn references(message: &(impl Past + Clone)) -> Option<usize> {
    let mut named = kept(&mut message.clone());
    let count = named.len();
    named.sort_unstable();
    named.into_iter().eq(0..count).then_some(count)
}

/// Numbers the references anew, and gives the positions that they had, in the order of the fields.
pub fn kept(message: &mut impl Past) -> Vec<usize> {
    let mut kept = Vec::new();
    message.renumber(&mut kept);
    kept
}

/// Each of `forms`, with each of the `values` in it.
fn each<M: Clone, V: Clone>(forms: &[M], values: &[V], set: impl Fn(&mut M, V)) -> Vec<M> {
    let with = |form: &M| {
        let made = values.iter().map(|value| {
            let mut form = form.clone();
            set(&mut form, value.clone());
            form
        });
        made.collect::<Vec<_>>()
    };
    forms.iter().flat_map(with).collect()
}

type Field<M> = buffa::MessageField<M, buffa::Inline<M>>;

/// A field that is not set, and one with each of the messages.
fn fields<M: Default>(messages: Vec<M>) -> Vec<Field<M>> {
    let set = messages.into_iter().map(Field::from);
    std::iter::once(Field::default()).chain(set).collect()
}

/// No element, each of `values`, and each pair of `pairs`.
fn lists<T: Clone>(values: &[T], pairs: &[T]) -> Vec<Vec<T>> {
    let one = values.iter().map(|value| vec![value.clone()]);
    let two = pairs.iter().flat_map(|first| {
        pairs
            .iter()
            .map(|second| vec![first.clone(), second.clone()])
    });
    std::iter::once(Vec::new()).chain(one).chain(two).collect()
}

fn strings(values: &[&str]) -> Vec<String> {
    values.iter().copied().map(str::to_owned).collect()
}

fn text(value: &str) -> [Option<String>; 2] {
    [None, Some(value.to_owned())]
}

fn map<M: FromIterator<(String, String)> + Default>() -> [M; 2] {
    let entries = [("b", "1"), ("a", "2")].map(|(k, v)| (k.to_owned(), v.to_owned()));
    [M::default(), entries.into_iter().collect()]
}

fn artifacts() -> Vec<Vec<wire::Artifact>> {
    let all = wire::Artifact::all();
    let nameless = all.iter().filter(|artifact| artifact.name.is_none());
    lists(&all, &nameless.cloned().collect::<Vec<_>>())
}

fn names() -> Vec<Vec<String>> {
    let names = strings(&["", "n"]);
    lists(&names, &names)
}

const COLOURS: [i32; 3] = [
    wire::COLOUR_UNSPECIFIED,
    wire::COLOUR_RED,
    wire::COLOUR_BLUE,
];
const FLAG: [Option<bool>; 3] = [None, Some(false), Some(true)];
const NUMBER: [Option<u32>; 3] = [None, Some(0), Some(7)];
/// Of a reference.
const POSITION: [Option<u32>; 3] = [None, Some(0), Some(1)];

macro_rules! forms {
    ($($message:ident {
        $($field:ident: $values:expr,)*
        $(; keyed $keyed:expr)?
    })+) => {$(
        impl Forms for wire::$message {
            const NAME: &'static str = <Self as buffa::MessageName>::NAME;

            fn all() -> Vec<Self> {
                let all = vec![Self::default()];
                $(let all = each(&all, &$values, |m: &mut Self, value| m.$field = value);)*
                all
            }

            $(fn keyed(&self) -> Option<Vec<u8>> {
                let keyed: fn(&Self) -> Option<Vec<u8>> = $keyed;
                keyed(self)
            })?
        }
    )+

        /// Each message in the table.
        fn each_message(visit: &mut impl FnMut(&'static str, Vec<Vec<u8>>, bool)) {
            $({
                let all = wire::$message::all();
                let is_keyed = all.iter().any(|m| m.keyed().is_some());
                visit(wire::$message::NAME, all.iter().map(encoded).collect(), is_keyed);
            })+
        }
    };
}

forms! {
    Artifact {
        name: text("n"),
        content: POSITION,
        path: text("/p"),
        file: fields(wire::LocalFile::all()),
    }
    Addr {
        package: text("p"),
        name: text("n"),
        args: map(),
    }
    AdviseReply {
        taken: [None, Some(0), Some(1), Some(2)],
    }
    AdviseRequest {
        targets: names(),
        sample: POSITION,
    }
    Asker {
        executor: POSITION,
    }
    BannerReply {
        text: text("t"),
    }
    BannerRequest {}
    BeepRequest {
        times: NUMBER,
    }
    Def {
        hash: text("h"),
        labels: map(),
        pty: FLAG,
        timeout_ms: [None, Some(0), Some(5)],
        note: text("n"),
        terminal: fields(wire::Terminal::all()),
        ; keyed |def| {
            let keyed = wire::Def {
                hash: def.hash.clone(),
                labels: def.labels.clone(),
                timeout_ms: def.timeout_ms,
                ..Default::default()
            };
            Some(keyed.encode_to_vec())
        }
    }
    EndedReply {
        note: text("n"),
    }
    EndedRequest {
        target: text("t"),
        error: text("e"),
        terminal: fields(wire::Terminal::all()),
    }
    ExecReply {
        pid: NUMBER,
        host: text("h"),
    }
    ExecRequest {
        argv: [&[][..], &["sh", "-c", "l"], &["sh", "-c"], &["", "-c", "l"], &["l"]].map(strings),
    }
    FilesReply {
        artifacts: artifacts(),
    }
    FilesRequest {
        addrs: lists(&wire::Addr::all(), &[wire::Addr::default()]),
    }
    FinishedReply {}
    FinishedRequest {
        addr: text("t"),
        terminal: fields(wire::Terminal::all()),
    }
    HintReply {
        taken: FLAG,
    }
    HintRequest {
        target: [None, Some(String::new()), Some("t".to_owned())],
        sample: POSITION,
    }
    LocalFile {
        path: text("/p"),
        modified: text("m"),
    }
    LocalReply {
        artifact: fields(wire::Artifact::all()),
    }
    LocalRequest {
        addr: fields(wire::Addr::all()),
    }
    PaletteReply {
        colours: lists(&COLOURS, &COLOURS),
        terminal: fields(wire::Terminal::all()),
    }
    PaletteRequest {
        terminal: fields(wire::Terminal::all()),
        sample: POSITION,
    }
    ParseReply {
        def: fields(wire::Def::all()),
        ; keyed |reply| reply.def.keyed()
    }
    ParseRequest {
        addr: fields(vec![wire::Addr::default()]),
        executor: POSITION,
        r#type: text("t"),
        trace: POSITION,
        asker: fields(wire::Asker::all()),
    }
    PauseReply {}
    PauseRequest {}
    PreflightRequest {
        def: fields(wire::Def::all()),
        ; keyed |request| request.def.keyed()
    }
    ResizeReply {
        rows: NUMBER,
    }
    ResizeRequest {
        rows: NUMBER,
    }
    ResultReply {
        artifacts: artifacts(),
    }
    ResultRequest {
        addr: fields(vec![wire::Addr::default()]),
        output: [None, Some(String::new()), Some("o".to_owned())],
        outputs: names(),
    }
    SettledReply {
        notes: names(),
    }
    SettledRequest {
        targets: names(),
        error: text("e"),
        terminal: fields(wire::Terminal::all()),
    }
    ShellReply {
        pid: NUMBER,
    }
    ShellRequest {
        command: [None, Some(String::new()), Some("l".to_owned())],
    }
    Terminal {
        // The value 0 is no unknown one: every number has it.
        kind: [None, Some(0), Some(wire::TERMINAL_KIND_NONE), Some(wire::TERMINAL_KIND_PTY)],
        pty: FLAG,
    }
}

/// The payloads where ops took over from one another. One that is missing here does not compile.
macro_rules! lines {
    ($($line:ident { $($op:ident,)+ })+) => {$(
        impl Forms for reshapes::$line {
            const NAME: &'static str = stringify!($line);

            fn all() -> Vec<Self> {
                let mut all = Vec::new();
                $(all.extend(Forms::all().into_iter().map(Self::$op));)+
                all
            }

            fn keyed(&self) -> Option<Vec<u8>> {
                match self {
                    $(Self::$op(m) => m.keyed(),)+
                }
            }
        }
    )+};
}

lines! {
    ExecutorAdviseReply { Hint, Advise, }
    ExecutorAdviseRequest { Hint, Advise, }
    ExecutorFilesReply { Local, Files, }
    ExecutorFilesRequest { Local, Files, }
    HookSettledReply { Finished, Ended, Settled, }
    HookSettledRequest { Finished, Ended, Settled, }
    RunnerExecReply { Shell, Exec, }
    RunnerExecRequest { Shell, Exec, }
}

/// One payload that is read, with converters or without.
pub trait Reads: 'static {
    /// What reading it allocates, checks included, and what one plain decode of its message does.
    fn once(data: Bytes, refs: Refs, terms: &Terms) -> anyhow::Result<(usize, usize)>;
}

fn both<T, E: Into<anyhow::Error>>(
    read: impl FnOnce() -> anyhow::Result<()>,
    decode: impl FnOnce() -> Result<T, E>,
) -> anyhow::Result<(usize, usize)> {
    let ((count, read), (plain, decoded)) = (allocations(read), allocations(decode));
    read?;
    decoded.map_err(Into::into)?;
    Ok((count, plain))
}

/// One payload of an op, and what a session does with it. The steps are those that its converters
/// are run by.
pub trait Half: Reads {
    type Carried: Carried + Forms;
    /// `request` or `reply`.
    const SIDE: &'static str;
    const STEPS: Steps<Self::Carried>;
    /// The number whose messages this side has.
    const HERE: u32;
    /// The newest number of a peer.
    const LAST: u32;
    /// Which ways the payload can go.
    const WAYS: &'static [Direction];
    /// The same with converters that can make a mistake.
    type Broken: Half<Carried = Self::Carried>;

    fn send(message: Self::Carried, refs: Refs, terms: &Terms) -> anyhow::Result<(Bytes, Refs)>;
    fn receive(data: Bytes, refs: Refs, terms: &Terms) -> anyhow::Result<(Self::Carried, Refs)>;

    /// What the op does with what came. It differs from [`receive`](Half::receive) where a converter
    /// answers.
    fn taken(data: Bytes, refs: Refs, terms: &Terms) -> anyhow::Result<()> {
        Self::receive(data, refs, terms).map(drop)
    }

    /// The last step of a request that a converter answers.
    fn answered(_: Self::Carried, _: &mut Hop<'_>) -> Result<(), Refuse> {
        Ok(())
    }
}

/// The request of an op.
pub struct Asked<P>(P);
/// The reply.
pub struct Answered<P>(P);

pub type RequestOf<O> = Asked<<O as Op<Session>>::Request>;
pub type ReplyOf<O> = Answered<<O as Op<Session>>::Reply>;

const BOTH: &[Direction] = &[Direction::Up, Direction::Down];

fn encoded(message: &impl Carried) -> Vec<u8> {
    let (mut sizes, mut data) = (buffa::SizeCache::new(), Vec::new());
    message.size(&mut sizes);
    message.write(&mut sizes, &mut data);
    data
}

impl<M: Newest + 'static, W: Way<M>> Reads for Asked<Owned<M, W>> {
    fn once(data: Bytes, refs: Refs, terms: &Terms) -> anyhow::Result<(usize, usize)> {
        let read = <Owned<M, W> as MessageRequest<Session>>::read_with;
        both(
            || read(&data, &mut (), refs, terms).map(drop),
            || M::decode_from_slice(&data),
        )
    }
}

impl<M: Newest + Send + 'static, W: Way<M>> Reads for Answered<Owned<M, W>> {
    fn once(data: Bytes, refs: Refs, terms: &Terms) -> anyhow::Result<(usize, usize)> {
        let came = data.clone();
        let read = || {
            let read = <Owned<M, W> as MessageReply<Session>>::read_with;
            let (reply, refs) = read(came, refs, terms)?;
            <Owned<M, W> as MessageReply<Session>>::check_with(&reply, refs.len(), terms)
        };
        both(read, || M::decode_from_slice(&data))
    }
}

impl<M: Viewable, W: Way<M>> Reads for Asked<Viewed<M, W>> {
    fn once(data: Bytes, refs: Refs, terms: &Terms) -> anyhow::Result<(usize, usize)> {
        let mut room = Vec::new();
        let read = <Viewed<M, W> as MessageRequest<Session>>::read_with;
        both(
            || read(&data, &mut room, refs, terms).map(drop),
            || M::decode_view(&data).map(drop),
        )
    }
}

impl<M: Viewable, W: Way<M>> Reads for Answered<Viewed<M, W>> {
    fn once(data: Bytes, refs: Refs, terms: &Terms) -> anyhow::Result<(usize, usize)> {
        let came = data.clone();
        let read = || {
            let read = <Viewed<M, W> as MessageReply<Session>>::read_with;
            let (reply, refs) = read(came, refs, terms)?;
            <Viewed<M, W> as MessageReply<Session>>::check_with(&reply, refs.len(), terms)
        };
        // With the box for the owner of the session's bytes.
        both(read, || {
            OwnedView::<M::View<'static>>::decode(Bytes::from_owner(data))
        })
    }
}

/// Without the answer, which is the converter's.
impl<W: Removal> Reads for Asked<Removed<W>> {
    fn once(data: Bytes, refs: Refs, terms: &Terms) -> anyhow::Result<(usize, usize)> {
        let read = <Removed<Echo<W>> as Request<Session>>::read;
        // The list of the references that stay.
        let list = usize::from(!refs.is_empty());
        let (count, plain) = both(
            || read(&data, &mut (), refs, terms).map(drop),
            || W::Request::read(terms.number, &data, &terms.decode),
        )?;
        Ok((count, plain + list))
    }
}

impl<W: RemovalReply> Reads for Answered<Removed<W>> {
    fn once(_: Bytes, _: Refs, _: &Terms) -> anyhow::Result<(usize, usize)> {
        anyhow::bail!("nobody reads it")
    }
}

impl<M: Newest + 'static, W: Way<M, Carried: Forms>> Half for Asked<Owned<M, W>> {
    type Carried = W::Carried;
    const SIDE: &'static str = "request";
    const STEPS: Steps<W::Carried> = W::STEPS;
    const HERE: u32 = super::features::NEWEST;
    const LAST: u32 = Self::HERE;
    const WAYS: &'static [Direction] = BOTH;
    type Broken = Asked<Owned<M, Erring<W>>>;

    fn send(message: W::Carried, refs: Refs, terms: &Terms) -> anyhow::Result<(Bytes, Refs)> {
        let (message, mut buffer) = (message.try_into()?, Buffer::default());
        let sent = <Owned<M, W> as MessageRequest<Session>>::write_with;
        let (data, refs) = sent(message, refs, terms, &mut buffer)?;
        Ok((data.to_vec().into(), refs))
    }

    fn receive(data: Bytes, refs: Refs, terms: &Terms) -> anyhow::Result<(W::Carried, Refs)> {
        let read = <Owned<M, W> as MessageRequest<Session>>::read_with;
        let (message, refs) = read(&data, &mut (), refs, terms)?;
        Ok((message.into(), refs))
    }
}

impl<M: Newest + Send + 'static, W: Way<M, Carried: Forms>> Half for Answered<Owned<M, W>> {
    type Carried = W::Carried;
    const SIDE: &'static str = "reply";
    const STEPS: Steps<W::Carried> = W::STEPS;
    const HERE: u32 = super::features::NEWEST;
    const LAST: u32 = Self::HERE;
    const WAYS: &'static [Direction] = BOTH;
    type Broken = Answered<Owned<M, Erring<W>>>;

    fn send(message: W::Carried, refs: Refs, terms: &Terms) -> anyhow::Result<(Bytes, Refs)> {
        <Owned<M, W> as MessageReply<Session>>::write_with(message.try_into()?, refs, terms)
    }

    fn receive(data: Bytes, refs: Refs, terms: &Terms) -> anyhow::Result<(W::Carried, Refs)> {
        let read = <Owned<M, W> as MessageReply<Session>>::read_with;
        let (message, refs) = read(data, refs, terms)?;
        <Owned<M, W> as MessageReply<Session>>::check_with(&message, refs.len(), terms)?;
        Ok((message.into(), refs))
    }
}

impl<M: Viewable, W: Way<M, Carried: Forms>> Half for Asked<Viewed<M, W>> {
    type Carried = W::Carried;
    const SIDE: &'static str = "request";
    const STEPS: Steps<W::Carried> = W::STEPS;
    const HERE: u32 = super::features::NEWEST;
    const LAST: u32 = Self::HERE;
    const WAYS: &'static [Direction] = BOTH;
    type Broken = Asked<Viewed<M, Erring<W>>>;

    fn send(message: W::Carried, refs: Refs, terms: &Terms) -> anyhow::Result<(Bytes, Refs)> {
        let (bytes, mut buffer) = (encoded(&message), Buffer::default());
        let view = M::decode_view(&bytes)?;
        let sent = <Viewed<M, W> as MessageRequest<Session>>::write_with;
        let (data, refs) = sent(view, refs, terms, &mut buffer)?;
        Ok((data.to_vec().into(), refs))
    }

    fn receive(data: Bytes, refs: Refs, terms: &Terms) -> anyhow::Result<(W::Carried, Refs)> {
        let mut room = Vec::new();
        let read = <Viewed<M, W> as MessageRequest<Session>>::read_with;
        let (view, refs) = read(&data, &mut room, refs, terms)?;
        Ok((view.to_owned_message()?.into(), refs))
    }
}

impl<M: Viewable, W: Way<M, Carried: Forms>> Half for Answered<Viewed<M, W>> {
    type Carried = W::Carried;
    const SIDE: &'static str = "reply";
    const STEPS: Steps<W::Carried> = W::STEPS;
    const HERE: u32 = super::features::NEWEST;
    const LAST: u32 = Self::HERE;
    const WAYS: &'static [Direction] = BOTH;
    type Broken = Answered<Viewed<M, Erring<W>>>;

    fn send(message: W::Carried, refs: Refs, terms: &Terms) -> anyhow::Result<(Bytes, Refs)> {
        let bytes = encoded(&message);
        let reply = Encoded::of(M::decode_view(&bytes)?, terms)?;
        <Viewed<M, W> as MessageReply<Session>>::write_with(reply, refs, terms)
    }

    fn receive(data: Bytes, refs: Refs, terms: &Terms) -> anyhow::Result<(W::Carried, Refs)> {
        let read = <Viewed<M, W> as MessageReply<Session>>::read_with;
        let (reply, refs) = read(data, refs, terms)?;
        <Viewed<M, W> as MessageReply<Session>>::check_with(&reply, refs.len(), terms)?;
        Ok((reply.as_ref().to_owned_message().into(), refs))
    }
}

macro_rules! with_refs {
    ($half:ident) => {
        impl<P: 'static> Reads for $half<WithRefs<P>>
        where
            $half<P>: Reads,
        {
            fn once(data: Bytes, refs: Refs, terms: &Terms) -> anyhow::Result<(usize, usize)> {
                <$half<P> as Reads>::once(data, refs, terms)
            }
        }

        impl<P: 'static> Half for $half<WithRefs<P>>
        where
            $half<P>: Half,
        {
            type Carried = <$half<P> as Half>::Carried;
            const SIDE: &'static str = <$half<P> as Half>::SIDE;
            const STEPS: Steps<Self::Carried> = <$half<P> as Half>::STEPS;
            const HERE: u32 = <$half<P> as Half>::HERE;
            const LAST: u32 = <$half<P> as Half>::LAST;
            const WAYS: &'static [Direction] = <$half<P> as Half>::WAYS;
            type Broken = <$half<P> as Half>::Broken;

            fn send(
                message: Self::Carried,
                refs: Refs,
                terms: &Terms,
            ) -> anyhow::Result<(Bytes, Refs)> {
                <$half<P> as Half>::send(message, refs, terms)
            }

            fn receive(
                data: Bytes,
                refs: Refs,
                terms: &Terms,
            ) -> anyhow::Result<(Self::Carried, Refs)> {
                <$half<P> as Half>::receive(data, refs, terms)
            }
        }
    };
}
with_refs!(Asked);
with_refs!(Answered);

/// A removal that answers with the request, to see what arrived.
struct Echo<W>(W);

impl<W: Removal> Removal for Echo<W> {
    type Request = W::Request;
    type Reply = W::Request;
    const REQUEST: Steps<W::Request> = W::REQUEST;
    const UNTIL: u32 = W::UNTIL;

    fn answer(request: W::Request, _: &mut Hop<'_>) -> Result<W::Request, Refuse> {
        Ok(request)
    }
}

/// Of an op that is gone. Only an older peer sends one, and its references end here.
impl<W: Removal<Request: Forms>> Half for Asked<Removed<W>> {
    type Carried = W::Request;
    const SIDE: &'static str = "request";
    const STEPS: Steps<W::Request> = W::REQUEST;
    const HERE: u32 = W::UNTIL;
    const LAST: u32 = W::UNTIL - 1;
    const WAYS: &'static [Direction] = &[Direction::Up];
    type Broken = Asked<Removed<Erring<W>>>;

    fn send(_: W::Request, _: Refs, _: &Terms) -> anyhow::Result<(Bytes, Refs)> {
        anyhow::bail!("nobody sends it")
    }

    fn receive(data: Bytes, refs: Refs, terms: &Terms) -> anyhow::Result<(W::Request, Refs)> {
        let read = <Removed<Echo<W>> as Request<Session>>::read;
        Ok((read(&data, &mut (), refs, terms)?, Refs::default()))
    }

    fn taken(data: Bytes, refs: Refs, terms: &Terms) -> anyhow::Result<()> {
        <Removed<W> as Request<Session>>::read(&data, &mut (), refs, terms).map(drop)
    }

    fn answered(request: W::Request, hop: &mut Hop<'_>) -> Result<(), Refuse> {
        W::answer(request, hop).map(drop)
    }
}

/// What a converter answered. Only an older peer gets one.
impl<W: RemovalReply<Request: Forms, Reply: Forms>> Half for Answered<Removed<W>> {
    type Carried = W::Reply;
    const SIDE: &'static str = "reply";
    const STEPS: Steps<W::Reply> = W::REPLY;
    const HERE: u32 = W::UNTIL;
    const LAST: u32 = W::UNTIL - 1;
    const WAYS: &'static [Direction] = &[Direction::Down];
    type Broken = Answered<Removed<Erring<W>>>;

    /// It names no references, so there are none to send.
    fn send(message: W::Reply, _: Refs, terms: &Terms) -> anyhow::Result<(Bytes, Refs)> {
        <Removed<W> as Reply<Session>>::write(message, terms)
    }

    fn receive(_: Bytes, _: Refs, _: &Terms) -> anyhow::Result<(W::Reply, Refs)> {
        anyhow::bail!("nobody receives it")
    }
}

/// What a table does with each payload.
pub trait Visit {
    fn half<H: Half>(&mut self);
}

/// Every payload that converters can reach: those with a way in `ops.rs`.
pub fn each_half(visit: &mut impl Visit) {
    visit.half::<RequestOf<driver::op::Parse>>();
    visit.half::<ReplyOf<driver::op::Parse>>();
    visit.half::<RequestOf<driver::op::Preflight>>();
    visit.half::<RequestOf<executor::op::Result>>();
    visit.half::<ReplyOf<executor::op::Result>>();
    visit.half::<RequestOf<executor::op::Files>>();
    visit.half::<ReplyOf<executor::op::Files>>();
    visit.half::<RequestOf<executor::op::Advise>>();
    visit.half::<ReplyOf<executor::op::Advise>>();
    visit.half::<RequestOf<heph::op::Palette>>();
    visit.half::<ReplyOf<heph::op::Palette>>();
    visit.half::<RequestOf<heph::op::Beep>>();
    visit.half::<RequestOf<heph::op::Banner>>();
    visit.half::<ReplyOf<heph::op::Banner>>();
    visit.half::<RequestOf<hook::op::Settled>>();
    visit.half::<ReplyOf<hook::op::Settled>>();
    visit.half::<RequestOf<runner::op::Exec>>();
    visit.half::<ReplyOf<runner::op::Exec>>();
    visit.half::<RequestOf<runner::op::Resize>>();
    visit.half::<ReplyOf<runner::op::Resize>>();
    visit.half::<RequestOf<runner::op::Pause>>();
    visit.half::<ReplyOf<runner::op::Pause>>();
}

/// The elements of `text` that begin with `start`: what is between that and the first `end`.
pub fn between<'a>(text: &'a str, start: &'a str, end: &'a str) -> impl Iterator<Item = &'a str> {
    let after = text.split(start).skip(1);
    after.filter_map(move |rest| rest.split_once(end).map(|(found, _)| found))
}

/// Both payloads of every op: `driver.parse request`, and the type that `ops.rs` gives it.
pub fn payloads() -> impl Iterator<Item = (String, &'static str)> {
    let ops = include_str!("generated/ops.rs");
    let ops = between(ops, "const NAME: &'static str = \"", "\n        }");
    ops.flat_map(|op| {
        let (name, types) = op.split_once('"').expect("a name");
        [("request", "type Request = "), ("reply", "type Reply = ")].map(|(side, start)| {
            let payload = between(types, start, ";").next().expect("both");
            (format!("{name} {side}"), payload)
        })
    })
}

/// Nobody can add a payload, a field or a cache key to the schema and leave it out of the tables.
#[test]
fn nothing_is_left_out() {
    #[derive(Default)]
    struct Listed(BTreeSet<String>);
    impl Visit for Listed {
        fn half<H: Half>(&mut self) {
            let listed = self.0.insert(format!("{} {}", H::STEPS.op, H::SIDE));
            assert!(listed, "{} {} is there twice", H::STEPS.op, H::SIDE);
        }
    }
    let mut listed = Listed::default();
    each_half(&mut listed);
    let with_way = payloads().filter(|(_, payload)| payload.contains("reshapes::"));
    let with_way: BTreeSet<_> = with_way.map(|(name, _)| name).collect();
    assert_eq!(listed.0, with_way);

    // Of each message in the `wire` tree, its own lines.
    let wire = include_str!("generated/wire.rs");
    let structs = between(wire, "\npub struct ", "\n}");
    let structs: BTreeMap<_, _> = structs.filter_map(|m| m.split_once(" {")).collect();
    let mut keyed = BTreeSet::from(["Def"]);
    loop {
        let holds = |lines: &str| keyed.iter().any(|m| lines.contains(&format!("<{m}")));
        let more = structs.iter().filter(|(_, lines)| holds(lines));
        let more: BTreeSet<_> = more.map(|(name, _)| *name).chain(["Def"]).collect();
        if more == keyed {
            break;
        }
        keyed = more;
    }
    each_message(&mut |name, forms, is_keyed| {
        let lines = structs.get(name).expect("a message");
        let fields = between(lines, "/// Field ", ":").map(|number| number.parse().expect("one"));
        let mut set = BTreeSet::new();
        for form in forms {
            // It has no fields, so it says of every one that it is unknown.
            let form = wire::PauseRequest::decode_from_slice(&form).expect("a message");
            set.extend(form.__buffa_unknown_fields.iter().map(|field| field.number));
        }
        assert_eq!(set, fields.collect(), "{name} has fields that no form sets");
        assert_eq!(is_keyed, keyed.contains(name), "{name} and cache keys");
    });
}

pub fn bytes(message: &impl Carried) -> Bytes {
    encoded(message).into()
}
