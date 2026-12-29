//! A session in memory: both sides in one process, nothing between them but the bytes. It brings
//! what the generated `ops.rs` asks of a session, and counts what crosses.

use plugin_abi::feature::Features;
use plugin_abi::op::{
    self, Buffer, Op, Reply, ReplyIn, ReplyOut, Request, RequestIn, RequestOut, Terms,
};
use std::cell::RefCell;
use std::future::Future;
use std::marker::PhantomData;
use std::pin::Pin;
use std::sync::Arc;
use std::sync::atomic::{AtomicUsize, Ordering};
use std::task::Poll;

pub enum Session {}

impl op::Session for Session {
    type Bytes = Bytes;
    type Refs = Refs;
}

pub type Bytes = buffa::bytes::Bytes;

type Message = (Bytes, Refs);

/// The objects a message names by position.
#[derive(Debug, Default)]
pub struct Refs(Vec<Option<Remote>>);

impl Refs {
    pub fn of(remote: Remote) -> Self {
        Self(vec![Some(remote)])
    }

    pub fn take(&mut self, position: Option<u32>) -> anyhow::Result<Remote> {
        let position = position.and_then(|at| usize::try_from(at).ok());
        let entry = position.and_then(|at| self.0.get_mut(at)?.take());
        entry.ok_or_else(|| anyhow::anyhow!("the message has no such reference"))
    }
}

impl FromIterator<Remote> for Refs {
    fn from_iter<I: IntoIterator<Item = Remote>>(remotes: I) -> Self {
        Self(remotes.into_iter().map(Some).collect())
    }
}

impl plugin_abi::positions::Refs for Refs {
    fn len(&self) -> usize {
        self.0.len()
    }

    fn arrange(mut self, positions: &[usize]) -> Self {
        let mut take = |at: &usize| self.0.get_mut(*at).and_then(Option::take);
        Self(positions.iter().map(&mut take).collect())
    }
}

/// What a served method gets besides its request.
#[derive(Debug, Clone)]
pub struct Cx {
    terms: Arc<Terms>,
}

impl Cx {
    pub fn terms(&self) -> &Terms {
        &self.terms
    }
}

pub type Serve = dyn Fn(Arrived<'_>) -> Answer + Send + Sync;

/// An object that ops can be sent to.
#[derive(Clone)]
pub struct Remote {
    serve: Arc<Serve>,
    terms: Arc<Terms>,
    crossed: Arc<AtomicUsize>,
    asked: Arc<AtomicUsize>,
}

impl std::fmt::Debug for Remote {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        f.write_str("Remote")
    }
}

impl Remote {
    pub fn new(
        features: Features,
        serve: impl Fn(Arrived<'_>) -> Answer + Send + Sync + 'static,
    ) -> Self {
        Self::at(super::features::NEWEST, features, serve)
    }

    /// Between two sides that agreed on this protocol number.
    pub fn at(
        number: u32,
        features: Features,
        serve: impl Fn(Arrived<'_>) -> Answer + Send + Sync + 'static,
    ) -> Self {
        let terms = Terms {
            number,
            features,
            decode: buffa::DecodeOptions::new(),
            longest: 1 << 20,
            longest_raw: 1 << 16,
        };
        Self {
            serve: Arc::new(serve),
            terms: Arc::new(terms),
            crossed: Arc::default(),
            asked: Arc::default(),
        }
    }

    /// How often a handle wanted the terms.
    pub fn asked(&self) -> usize {
        self.asked.load(Ordering::Relaxed)
    }

    /// How many ops reached the other side.
    pub fn crossed(&self) -> usize {
        self.crossed.load(Ordering::Relaxed)
    }

    /// An op the generated code has no method for.
    pub fn send_unknown(&self, id: u32) -> Answer {
        self.cross(id, &[], Refs::default())
    }

    /// An op as the other side wrote it.
    pub fn cross(&self, op: u32, data: &[u8], refs: Refs) -> Answer {
        self.crossed.fetch_add(1, Ordering::Relaxed);
        let terms = self.terms.clone();
        (self.serve)(Arrived {
            op,
            data,
            refs,
            cx: Cx { terms },
        })
    }

    fn send<O: Op<Session>>(&self, request: RequestOut<'_, O, Session>) -> anyhow::Result<Answer> {
        thread_local! {
            static BUFFER: RefCell<Buffer> = RefCell::default();
        }
        // Taken out, since what serves the op may send ops itself.
        let mut buffer = BUFFER.take();
        let written = <O::Request as Request<Session>>::write(request, &self.terms, &mut buffer);
        let answer = written.map(|(data, refs)| self.cross(O::id(self.terms.number), data, refs));
        BUFFER.set(buffer);
        answer
    }
}

fn receive<O: Op<Session>>(
    answer: anyhow::Result<Message>,
    terms: &Terms,
) -> anyhow::Result<ReplyIn<O, Session>> {
    let (bytes, refs) = answer?;
    let reply = <O::Reply as Reply<Session>>::read(bytes, refs, terms)?;
    <O::Reply as Reply<Session>>::check(&reply, terms)?;
    Ok(reply)
}

impl op::Remote<Session> for Remote {
    type Pending<O: Op<Session>> = Pending<O>;

    fn terms(&self) -> &Terms {
        self.asked.fetch_add(1, Ordering::Relaxed);
        &self.terms
    }

    fn call<O: Op<Session>>(
        &self,
        request: RequestOut<'_, O, Session>,
    ) -> anyhow::Result<ReplyIn<O, Session>> {
        match self.send::<O>(request)? {
            Answer::Now(answer) => receive::<O>(answer, &self.terms),
            Answer::Later(_) => anyhow::bail!("{} did not answer at once", O::NAME),
        }
    }

    fn start<O: Op<Session>>(&self, request: RequestOut<'_, O, Session>) -> Pending<O> {
        let answer = self.send::<O>(request);
        Pending {
            answer: answer.unwrap_or_else(|error| Answer::Now(Err(error))),
            terms: self.terms.clone(),
            of: PhantomData,
        }
    }

    fn notify<O: Op<Session>>(&self, request: RequestOut<'_, O, Session>) -> anyhow::Result<()> {
        self.send::<O>(request).map(drop)
    }
}

/// The reply of a started op.
pub struct Pending<O> {
    answer: Answer,
    terms: Arc<Terms>,
    of: PhantomData<fn() -> O>,
}

impl<O: Op<Session>> Future for Pending<O> {
    type Output = anyhow::Result<ReplyIn<O, Session>>;

    fn poll(mut self: Pin<&mut Self>, cx: &mut std::task::Context<'_>) -> Poll<Self::Output> {
        let answer = match &mut self.answer {
            Answer::Now(answer) => {
                std::mem::replace(answer, Err(anyhow::anyhow!("answered before")))
            }
            Answer::Later(future) => std::task::ready!(future.as_mut().poll(cx)),
        };
        Poll::Ready(receive::<O>(answer, &self.terms))
    }
}

/// What an object says to an op.
pub enum Answer {
    Now(anyhow::Result<Message>),
    Later(Pin<Box<dyn Future<Output = anyhow::Result<Message>> + Send>>),
}

/// An op that came in.
pub struct Arrived<'r> {
    op: u32,
    data: &'r [u8],
    refs: Refs,
    cx: Cx,
}

pub type Room<O> = <<O as Op<Session>>::Request as Request<Session>>::Room;

impl<'r> Arrived<'r> {
    fn read<'a, O: Op<Session>>(
        self,
        room: &'a mut Room<O>,
    ) -> anyhow::Result<(RequestIn<'a, O, Session>, Cx)>
    where
        'r: 'a,
    {
        let Self { data, refs, cx, .. } = self;
        let request = <O::Request as Request<Session>>::read(data, room, refs, &cx.terms)?;
        Ok((request, cx))
    }
}

/// Of one started op.
pub struct Starts<O> {
    terms: Arc<Terms>,
    of: PhantomData<fn() -> O>,
}

impl<O: Op<Session>> op::Starts<O, Session> for Starts<O> {
    type Answer = Answer;

    fn with<F>(self, reply: F) -> Answer
    where
        F: Future<Output = anyhow::Result<ReplyOut<O, Session>>> + Send + 'static,
    {
        Answer::Later(Box::pin(
            async move { answer::<O>(reply.await, &self.terms) },
        ))
    }
}

fn answer<O: Op<Session>>(
    reply: anyhow::Result<ReplyOut<O, Session>>,
    terms: &Terms,
) -> anyhow::Result<Message> {
    <O::Reply as Reply<Session>>::write(reply?, terms)
}

impl<'r> op::Arrived<'r, Session> for Arrived<'r> {
    type Cx = Cx;
    type Answer = Answer;
    type Starts<O: Op<Session>> = Starts<O>;

    fn op(&self) -> u32 {
        self.op
    }

    fn number(&self) -> u32 {
        self.cx.terms.number
    }

    fn call<O: Op<Session>>(
        self,
        serve: impl for<'a> FnOnce(
            RequestIn<'a, O, Session>,
            Cx,
        ) -> anyhow::Result<ReplyOut<O, Session>>,
    ) -> Answer {
        let terms = self.cx.terms.clone();
        let mut room = Room::<O>::default();
        let served = self.read::<O>(&mut room);
        Answer::Now(served.and_then(|(request, cx)| answer::<O>(serve(request, cx), &terms)))
    }

    fn start<O: Op<Session>>(
        self,
        serve: impl for<'a> FnOnce(RequestIn<'a, O, Session>, Cx, Starts<O>) -> Answer,
    ) -> Answer {
        let (terms, of) = (self.cx.terms.clone(), PhantomData);
        let mut room = Room::<O>::default();
        match self.read::<O>(&mut room) {
            Err(error) => Answer::Now(Err(error)),
            Ok((request, cx)) => serve(request, cx, Starts { terms, of }),
        }
    }

    fn notify<O: Op<Session>>(
        self,
        serve: impl for<'a> FnOnce(RequestIn<'a, O, Session>, Cx),
    ) -> Answer {
        let mut room = Room::<O>::default();
        let read = self.read::<O>(&mut room);
        Answer::Now(read.map(|(request, cx)| {
            serve(request, cx);
            Message::default()
        }))
    }

    fn unknown(self) -> Answer {
        Answer::Now(Err(anyhow::anyhow!("no such op: {}", self.op)))
    }
}

/// A message that no converter reads or writes is decoded once, into what the op gives out, whatever
/// number the peer has: in between there is no message of the `wire` tree.
// `doctest.rs` has this file, too, and none of the modules that are named here.
#[test]
fn no_second_tree_without_converter() {
    use super::crossing::{addr, components, events, log};
    use super::failures::CONVERTED;
    use super::forms::{
        Half, Reads, ReplyOf, RequestOf, Visit, bytes, each_half, forms, payloads, references,
    };
    use super::numbers::at;
    use super::ops::{artifact, driver, executor, heph, plugin, runner};
    use super::references::Objects;
    use super::{features, pb};
    use buffa::Message;
    use plugin_abi::codec::{Bad, Past as _, What};
    use plugin_abi::reshape::Direction;
    use std::collections::{BTreeMap, BTreeSet};

    /// Each payload, and the most that a plain decode of one allocated.
    #[derive(Default)]
    struct Decoded(BTreeMap<String, usize>);

    impl Decoded {
        fn one<P: Reads>(&mut self, name: &str, data: Bytes, count: usize, terms: &Terms) {
            let (refs, before) = (Objects::default().refs(count), CONVERTED.get());
            let (read, plain) = P::once(data, refs, terms).expect(name);
            assert_eq!(read, plain, "{name} at {}", terms.number);
            assert_eq!(CONVERTED.get(), before, "{name} at {}", terms.number);
            let most = self.0.entry(name.to_owned()).or_default();
            *most = plain.max(*most);
        }

        /// A `wire` message can become a newer one without an allocation, since what it holds moves.
        /// But what is wrong with one comes inside an error with the op and the number.
        fn in_place<P: Reads>(name: &str, data: &Bytes, count: usize, terms: &Terms) {
            // Field 99 is the number 1.
            let more = [&data[..], &[0x98, 0x06, 0x01]].concat();
            let read = P::once(more.into(), Objects::default().refs(count), terms);
            let error = read.expect_err(name);
            let what = error.downcast_ref::<Bad>().map(|bad| &bad.what);
            assert_eq!(what, Some(&What::UnknownField(99)), "{name}: {error}");
            assert_eq!(error.chain().count(), 1, "{name}: {error}");
        }

        /// Of an op without a way: at every number, with every feature on.
        fn plain<P: Reads>(&mut self, name: String, message: &impl Message, count: usize) {
            for number in 1..=features::NEWEST {
                let terms = Terms {
                    number,
                    ..at(features::NEWEST)
                };
                let data = message.encode_to_vec().into();
                Self::in_place::<P>(&name, &data, count, &terms);
                self.one::<P>(&name, data, count, &terms);
            }
        }

        fn request<O: Op<Session>>(&mut self, message: &impl Message)
        where
            RequestOf<O>: Reads,
        {
            self.plain::<RequestOf<O>>(format!("{} request", O::NAME), message, 0);
        }

        fn reply<O: Op<Session>>(&mut self, message: &impl Message)
        where
            ReplyOf<O>: Reads,
        {
            self.plain::<ReplyOf<O>>(format!("{} reply", O::NAME), message, 0);
        }
    }

    impl Visit for Decoded {
        fn half<H: Half>(&mut self) {
            let name = format!("{} {}", H::STEPS.op, H::SIDE);
            // Whoever has the number of the last reshape has the messages of the newest one.
            let last = H::STEPS.reshapes.last().copied().unwrap_or(1);
            if H::WAYS.contains(&Direction::Up) {
                self.0.insert(name.clone(), 0);
            }
            for terms in (last..=H::LAST).map(at) {
                if H::WAYS.contains(&Direction::Up) {
                    for form in forms::<H::Carried>(terms.number) {
                        let count = references(&form).expect("they fit");
                        let data = bytes(&form);
                        // An op that is gone has its message in the `wire` tree alone.
                        if H::LAST == H::HERE {
                            Self::in_place::<H::Broken>(&name, &data, count, &terms);
                        }
                        self.one::<H::Broken>(&name, data, count, &terms);
                    }
                }
                if H::WAYS.contains(&Direction::Down) {
                    let mut newest = forms::<H::Carried>(H::HERE);
                    newest.retain(|form| form.check(H::HERE, &terms.features).is_ok());
                    for form in newest {
                        let refs = Objects::default().refs(references(&form).expect("they fit"));
                        let before = CONVERTED.get();
                        H::Broken::send(form, refs, &terms).expect(&name);
                        assert_eq!(CONVERTED.get(), before, "{name} to {}", terms.number);
                    }
                }
            }
        }
    }

    let mut decoded = Decoded::default();
    each_half(&mut decoded);
    decoded.request::<artifact::op::Read>(&pb::ReadRequest::default());
    decoded.reply::<artifact::op::Write>(&pb::WriteReply::default());
    decoded.request::<driver::op::Events>(&events());
    decoded.reply::<driver::op::Events>(&pb::EventsReply::default());
    decoded.reply::<driver::op::Preflight>(&pb::PreflightReply::default().with_done(true));
    decoded.request::<driver::op::Locate>(&pb::LocateRequest::default().with_addr("a"));
    decoded.reply::<driver::op::Locate>(&pb::LocateReply::default().with_path("/p"));
    let note = pb::NoteDepRequest {
        addr: addr().into(),
        ..Default::default()
    };
    decoded.request::<executor::op::NoteDep>(&note);
    decoded.reply::<executor::op::NoteDep>(&pb::NoteDepReply::default());
    decoded.request::<heph::op::Log>(&log());
    decoded.request::<heph::op::Asset>(&pb::AssetRequest::default().with_name("n"));
    decoded.reply::<heph::op::Asset>(&pb::AssetReply::default().with_path("/p"));
    decoded.request::<heph::op::Uptime>(&pb::UptimeRequest::default());
    decoded.reply::<heph::op::Uptime>(&pb::UptimeReply::default().with_seconds(1));
    let agreed = pb::CreateRequest::default().with_agreed(vec![1]);
    decoded.request::<plugin::op::Create>(&agreed);
    let mut created = components();
    for (component, object) in created.components.iter_mut().zip(0..) {
        component.object = Some(object);
    }
    let (name, count) = ("plugin.create reply".to_owned(), created.components.len());
    decoded.plain::<ReplyOf<plugin::op::Create>>(name, &created, count);
    decoded.request::<runner::op::Prepare>(&pb::PrepareRequest::default().with_addr("a"));
    let prepared = pb::PrepareReply {
        argv: vec!["sh".into()],
        ..Default::default()
    };
    decoded.reply::<runner::op::Prepare>(&prepared);
    decoded.request::<runner::op::OpenRoute>(&pb::RouteRequest::default().with_port(1));
    decoded.reply::<runner::op::OpenRoute>(&pb::RouteReply::default().with_url("u"));
    decoded.request::<runner::op::CloseRoute>(&pb::CloseRouteRequest::default().with_url("u"));
    decoded.reply::<runner::op::CloseRoute>(&pb::CloseRouteReply::default());

    // Every payload with a message that somebody reads: the reply of an op that is gone only leaves.
    let is_read = |name: &str, payload: &str| {
        payload.contains("pb::") || (payload.contains("Removed<") && name.ends_with(" request"))
    };
    let read = payloads().filter(|(name, payload)| is_read(name, payload));
    let read: BTreeSet<_> = read.map(|(name, _)| name).collect();
    let seen: BTreeSet<_> = decoded.0.keys().cloned().collect();
    assert_eq!(seen, read);
    // A second decode would not show for these: they are empty, or hold one number. And whoever sends
    // `heph.palette` needs a converter.
    let free = decoded.0.iter().filter(|(_, most)| **most == 0);
    let free: Vec<_> = free.map(|(name, _)| name.as_str()).collect();
    let expected = [
        "artifact.read request",
        "artifact.write reply",
        "driver.events reply",
        "driver.preflight reply",
        "executor.note_dep reply",
        "heph.banner request",
        "heph.beep request",
        "heph.palette request",
        "heph.uptime reply",
        "heph.uptime request",
        "runner.close_route reply",
        "runner.open_route request",
        "runner.pause request",
        "runner.resize request",
    ];
    assert_eq!(free, expected);
}
