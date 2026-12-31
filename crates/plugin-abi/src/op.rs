//! What an op is to Rust, between the generated code and the session that carries it.
//!
//! The generator writes one type per op, which implements [`Op`]: its id, its name, and the kinds of
//! its request and its reply. A session is generic over those types and never names one of them. It
//! gives the generated code a [`Remote`] to send ops through and an [`Arrived`] for each op that
//! comes in; the generated handles and `route` functions are written against exactly these two.
//!
//! | A payload is | A caller gives, a server gets | A server answers, a caller gets |
//! |---|---|---|
//! | [`Owned`] | the message | the message |
//! | [`Viewed`] | a borrowed view | [`Encoded`], and buffa's owned view |
//! | [`Raw`] | `&[u8]` | the session's bytes, and the same |
//! | [`Nothing`] | | `()` |
//! | [`WithRefs`] | any of these and its references | the same |
//! | [`Removed`] | nobody gives; the converter's reply | the same, and nobody gets |
//!
//! # What is allocated
//!
//! References and the fields that name them have to fit each other, or the call fails: see
//! [`positions`]. That holds for every payload, whether its message can name one or not.
//!
//! A request is written into a [`Buffer`] that the session keeps, and read where the caller put it.
//! A reply is one allocation of its exact size. A viewed reply takes one more where it is read, a
//! small one that ties the view to its bytes. Raw payloads are never copied. The strings, lists and
//! maps of the messages themselves are allocated too, and so are buffa's boxes: one for each message
//! inside another.
//!
//! A peer at an older number costs a second message where a payload has changed since: see
//! [`reshape`]. A view that has to be converted is also copied, once out of the bytes and once
//! back into some. A peer at the newest number costs one comparison.

use crate::codec::{Bad, Newest, Refused};
use crate::feature::{Features, Side};
use crate::link::guarded;
use crate::positions::{self, Named, Refs};
use crate::reshape::{self, Carried, Removal, RemovalReply, Same};
use anyhow::{Context, bail, ensure};
use buffa::bytes::Bytes;
use buffa::{DecodeError, DecodeOptions, HasMessageView, OwnedView, SizeCache};
use std::convert::Infallible;
use std::future::Future;
use std::marker::PhantomData;
use std::pin::Pin;
use std::task::Poll;

/// The types in which a session holds what crosses.
pub trait Session: Sized + 'static {
    /// The bytes of a reply, wherever they are.
    type Bytes: AsRef<[u8]> + From<Vec<u8>> + From<&'static [u8]> + Send + 'static;
    /// The references of a message.
    type Refs: Refs;
}

/// One op of the protocol. Generated.
pub trait Op<S: Session>: 'static {
    const ID: u32;
    /// `driver.parse`.
    const NAME: &'static str;
    type Request: Request<S>;
    type Reply: Reply<S>;

    /// The id to send where both sides agreed on the protocol number `number`. At a number below the
    /// one that added [`ID`](Self::ID), it is the id of the op that this one replaced.
    fn id(number: u32) -> u32 {
        let _ = number;
        Self::ID
    }
}

/// What the generated `EVERY` says of an op: for a test that goes through all of them.
#[derive(Debug, Clone, Copy)]
pub struct Listed {
    /// [`Op::ID`].
    pub id: u32,
    /// [`Op::NAME`].
    pub name: &'static str,
    /// Who serves it.
    pub to: Side,
    pub sent: Sent,
}

/// How an op is sent.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum Sent {
    /// It is answered at once.
    Call,
    /// It may wait.
    Start,
    /// It has no answer.
    OneWay,
}

/// What the caller of an op gives.
pub type RequestOut<'a, O, S> = <<O as Op<S>>::Request as Request<S>>::Out<'a>;
/// What the server of an op gets.
pub type RequestIn<'a, O, S> = <<O as Op<S>>::Request as Request<S>>::In<'a>;
/// What the server of an op answers.
pub type ReplyOut<O, S> = <<O as Op<S>>::Reply as Reply<S>>::Out;
/// What the caller of an op gets back.
pub type ReplyIn<O, S> = <<O as Op<S>>::Reply as Reply<S>>::In;

/// What both sides hold a payload to.
#[derive(Debug, Clone)]
pub struct Terms {
    /// The protocol number that both sides agreed on. Where a message has changed since, what
    /// crosses is the form that it had at this number.
    pub number: u32,
    /// Of the connection, or of the component that the op is sent to.
    pub features: Features,
    /// How long and how deep a message may be that is read.
    pub decode: DecodeOptions,
    /// How long a message may be that is written.
    pub longest: u32,
    /// How long a [`Raw`] payload may be, both ways.
    pub longest_raw: usize,
}

impl Terms {
    /// `data` in pieces that each fit in one [`Raw`] payload, in order. Empty `data` gives no piece.
    pub fn pieces<'a>(&self, data: &'a [u8]) -> impl ExactSizeIterator<Item = &'a [u8]> + use<'a> {
        data.chunks(self.longest_raw.max(1))
    }
}

/// Where a request is written before it is sent. One can be used for any number of them.
#[derive(Debug, Default)]
pub struct Buffer {
    data: Vec<u8>,
    sizes: SizeCache,
}

impl Buffer {
    /// Gives the memory back if it is more than `most` bytes.
    pub(crate) fn trim(&mut self, most: usize) {
        if self.data.capacity() > most {
            *self = Self::default();
        }
    }
}

/// The kind of a request.
pub trait Request<S: Session> {
    type Out<'a>;
    type In<'a>;
    /// Holds what a request borrows when it does not borrow from the bytes that came in. A session
    /// gives an empty one to [`read`](Self::read) and keeps it for as long as the request.
    type Room: Default;

    /// Applies the fallbacks, checks, and writes. What comes back is good until the buffer is used
    /// again. An element that may not be left out fails with an error that holds the typed
    /// [`Absent`](crate::feature::Absent).
    fn write<'b, 'a: 'b>(
        request: Self::Out<'a>,
        terms: &Terms,
        buffer: &'b mut Buffer,
    ) -> anyhow::Result<(&'b [u8], S::Refs)>;

    /// Reads and checks.
    fn read<'a>(
        data: &'a [u8],
        room: &'a mut Self::Room,
        refs: S::Refs,
        terms: &Terms,
    ) -> anyhow::Result<Self::In<'a>>;
}

/// The kind of a reply.
pub trait Reply<S: Session> {
    type Out: Send + 'static;
    type In: Send + 'static;

    /// Applies the fallbacks, checks, and writes.
    fn write(reply: Self::Out, terms: &Terms) -> anyhow::Result<(S::Bytes, S::Refs)>;

    /// Reads. The only check is for references that nothing in the reply could name.
    fn read(bytes: S::Bytes, refs: S::Refs, terms: &Terms) -> anyhow::Result<Self::In>;

    /// Checks what [`read`](Self::read) gave. The reply that a schema states for a feature that is
    /// off is not checked: it did not cross.
    fn check(reply: &Self::In, terms: &Terms) -> anyhow::Result<()>;
}

/// A request with a message in it. [`WithRefs`] adds its references.
#[doc(hidden)]
pub trait MessageRequest<S: Session>: Request<S> {
    fn write_with<'b, 'a: 'b>(
        request: Self::Out<'a>,
        refs: S::Refs,
        terms: &Terms,
        buffer: &'b mut Buffer,
    ) -> anyhow::Result<(&'b [u8], S::Refs)>;

    fn read_with<'a>(
        data: &'a [u8],
        room: &'a mut Self::Room,
        refs: S::Refs,
        terms: &Terms,
    ) -> anyhow::Result<(Self::In<'a>, S::Refs)>;
}

/// A reply with a message in it. [`WithRefs`] adds its references.
#[doc(hidden)]
pub trait MessageReply<S: Session>: Reply<S> {
    fn write_with(
        reply: Self::Out,
        refs: S::Refs,
        terms: &Terms,
    ) -> anyhow::Result<(S::Bytes, S::Refs)>;

    fn read_with(
        bytes: S::Bytes,
        refs: S::Refs,
        terms: &Terms,
    ) -> anyhow::Result<(Self::In, S::Refs)>;

    fn check_with(reply: &Self::In, references: usize, terms: &Terms) -> anyhow::Result<()>;
}

/// A message that is taken apart into owned values. `W` is its [`Way`](reshape::Way) to a peer at an
/// older number.
#[derive(Debug)]
pub struct Owned<M, W = Same>(PhantomData<(M, W)>);

/// A message that is read where it lies: in the payload, or, where converters made it for a peer at
/// an older number, in the [`Request::Room`]. `W` is as in [`Owned`].
#[derive(Debug)]
pub struct Viewed<M, W = Same>(PhantomData<(M, W)>);

/// Bytes with no message around them.
#[derive(Debug)]
pub enum Raw {}

/// The reply of a one-way op.
#[derive(Debug)]
pub enum Nothing {}

/// Both payloads of an op that was removed, which only an older peer calls. The converter of its
/// request makes the reply while the request is read. A server gets that reply, and hands it back.
#[derive(Debug)]
pub struct Removed<W>(PhantomData<W>);

/// A payload with a message that names references by their position.
#[derive(Debug)]
pub struct WithRefs<P>(PhantomData<P>);

fn write_to_vec(
    size: impl FnOnce(&mut SizeCache) -> u32,
    write: impl FnOnce(&mut SizeCache, &mut Vec<u8>),
    longest: u32,
) -> anyhow::Result<Vec<u8>> {
    let mut sizes = SizeCache::new();
    let size = size(&mut sizes);
    ensure!(
        size <= longest,
        "a message of {size} bytes is too long to send"
    );
    let mut data = Vec::with_capacity(usize::try_from(size).unwrap_or(0));
    write(&mut sizes, &mut data);
    Ok(data)
}

fn encode<'b>(
    message: &impl buffa::Message,
    terms: &Terms,
    buffer: &'b mut Buffer,
) -> anyhow::Result<&'b [u8]> {
    let Buffer { data, sizes } = buffer;
    data.clear();
    message
        .try_encode_bounded_with_cache(terms.longest, sizes, data)
        .context("writing the request")?;
    Ok(data)
}

/// What converters left of a request.
fn encode_converted<'b>(
    message: &impl Carried,
    terms: &Terms,
    buffer: &'b mut Buffer,
) -> anyhow::Result<&'b [u8]> {
    let Buffer { data, sizes } = buffer;
    data.clear();
    sizes.clear();
    let (size, longest) = (message.size(sizes), terms.longest);
    ensure!(
        size <= longest,
        "a request of {size} bytes is too long to send"
    );
    message.write(sizes, data);
    Ok(data)
}

/// What converters left of a reply.
fn converted_to_vec(message: &impl Carried, terms: &Terms) -> anyhow::Result<Vec<u8>> {
    write_to_vec(
        |sizes| message.size(sizes),
        |sizes, data| message.write(sizes, data),
        terms.longest,
    )
}

impl<S: Session, M: Newest, W: reshape::Way<M>> Request<S> for Owned<M, W> {
    type Out<'a> = M;
    type In<'a> = M;
    type Room = ();

    fn write<'b, 'a: 'b>(
        request: M,
        terms: &Terms,
        buffer: &'b mut Buffer,
    ) -> anyhow::Result<(&'b [u8], S::Refs)> {
        <Self as MessageRequest<S>>::write_with(request, S::Refs::default(), terms, buffer)
    }

    fn read(data: &[u8], room: &mut (), refs: S::Refs, terms: &Terms) -> anyhow::Result<M> {
        let (request, _) = <Self as MessageRequest<S>>::read_with(data, room, refs, terms)?;
        Ok(request)
    }
}

impl<S: Session, M: Newest, W: reshape::Way<M>> MessageRequest<S> for Owned<M, W> {
    fn write_with<'b, 'a: 'b>(
        mut request: M,
        refs: S::Refs,
        terms: &Terms,
        buffer: &'b mut Buffer,
    ) -> anyhow::Result<(&'b [u8], S::Refs)> {
        let refs = request.outgoing_named(&terms.features)?.apply(refs)?;
        if terms.number < W::BELOW {
            let (request, refs) = reshape::send::<M, W, _>(request, refs, terms)?;
            return Ok((encode_converted(&request, terms, buffer)?, refs));
        }
        Ok((encode(&request, terms, buffer)?, refs))
    }

    fn read_with(
        data: &[u8],
        (): &mut (),
        refs: S::Refs,
        terms: &Terms,
    ) -> anyhow::Result<(M, S::Refs)> {
        if terms.number < W::BELOW {
            return reshape::receive::<M, W, _>(data, refs, terms);
        }
        let request: M = terms
            .decode
            .decode_from_slice(data)
            .context("reading the request")?;
        request.incoming_with(refs.len(), &terms.features)?;
        Ok((request, refs))
    }
}

impl<S: Session, M: Newest + Send + 'static, W: reshape::Way<M>> Reply<S> for Owned<M, W> {
    type Out = M;
    type In = M;

    fn write(reply: M, terms: &Terms) -> anyhow::Result<(S::Bytes, S::Refs)> {
        <Self as MessageReply<S>>::write_with(reply, S::Refs::default(), terms)
    }

    fn read(bytes: S::Bytes, refs: S::Refs, terms: &Terms) -> anyhow::Result<M> {
        let (reply, refs) = <Self as MessageReply<S>>::read_with(bytes, refs, terms)?;
        positions::none(&refs)?;
        Ok(reply)
    }

    fn check(reply: &M, terms: &Terms) -> anyhow::Result<()> {
        <Self as MessageReply<S>>::check_with(reply, 0, terms)
    }
}

/// The limit for a message that does not cross: only protobuf's own.
const ANY_LENGTH: u32 = i32::MAX.unsigned_abs();

fn encode_to_vec(message: &impl buffa::Message, longest: u32) -> anyhow::Result<Vec<u8>> {
    write_to_vec(
        |sizes| message.compute_size(sizes),
        |sizes, data| message.write_to(sizes, data),
        longest,
    )
}

impl<S: Session, M: Newest + Send + 'static, W: reshape::Way<M>> MessageReply<S> for Owned<M, W> {
    fn write_with(
        mut reply: M,
        refs: S::Refs,
        terms: &Terms,
    ) -> anyhow::Result<(S::Bytes, S::Refs)> {
        let refs = reply.outgoing_named(&terms.features)?.apply(refs)?;
        if terms.number < W::BELOW {
            let (reply, refs) = reshape::send::<M, W, _>(reply, refs, terms)?;
            return Ok((converted_to_vec(&reply, terms)?.into(), refs));
        }
        Ok((encode_to_vec(&reply, terms.longest)?.into(), refs))
    }

    /// From an older number the reply is checked here, since only a good one can be converted.
    fn read_with(bytes: S::Bytes, refs: S::Refs, terms: &Terms) -> anyhow::Result<(M, S::Refs)> {
        if terms.number < W::BELOW {
            return reshape::receive::<M, W, _>(bytes.as_ref(), refs, terms);
        }
        let reply = terms.decode.decode_from_slice(bytes.as_ref());
        Ok((reply.context("reading the reply")?, refs))
    }

    fn check_with(reply: &M, references: usize, terms: &Terms) -> anyhow::Result<()> {
        Ok(reply.incoming_with(references, &terms.features)?)
    }
}

/// A message with a borrowed view. The generator implements it for each of them.
pub trait Viewable: HasMessageView + Newest + Send + 'static {
    #[doc(hidden)]
    fn outgoing(view: &mut Self::View<'_>, features: &Features) -> Result<Named, Refused>;
    #[doc(hidden)]
    fn incoming(view: &Self::View<'_>, references: usize, features: &Features) -> Result<(), Bad>;
    #[doc(hidden)]
    fn size(view: &Self::View<'_>, sizes: &mut SizeCache) -> u32;
    #[doc(hidden)]
    fn write(view: &Self::View<'_>, sizes: &mut SizeCache, data: &mut Vec<u8>);
    #[doc(hidden)]
    fn check(reply: &Self::ViewHandle, references: usize, features: &Features) -> Result<(), Bad>;
    #[doc(hidden)]
    fn owned(view: &Self::View<'_>) -> Result<Self, DecodeError>;
}

/// `impl Viewable`, for generated code. It is no blanket `impl`: rustc cannot tell the bounds that one
/// would need on `View<'a>` from those that `HasMessageView` has on it.
#[doc(hidden)]
#[macro_export]
macro_rules! viewable {
    ($message:ty) => {
        impl $crate::op::Viewable for $message {
            fn outgoing(
                view: &mut Self::View<'_>,
                features: &$crate::feature::Features,
            ) -> Result<$crate::positions::Named, $crate::codec::Refused> {
                $crate::codec::Message::outgoing_named(view, features)
            }

            fn incoming(
                view: &Self::View<'_>,
                references: usize,
                features: &$crate::feature::Features,
            ) -> Result<(), $crate::codec::Bad> {
                $crate::codec::Message::incoming_with(view, references, features)
            }

            fn size(view: &Self::View<'_>, sizes: &mut ::buffa::SizeCache) -> u32 {
                ::buffa::ViewEncode::compute_size(view, sizes)
            }

            fn write(view: &Self::View<'_>, sizes: &mut ::buffa::SizeCache, data: &mut Vec<u8>) {
                ::buffa::ViewEncode::write_to(view, sizes, data);
            }

            fn check(
                reply: &Self::ViewHandle,
                references: usize,
                features: &$crate::feature::Features,
            ) -> Result<(), $crate::codec::Bad> {
                $crate::codec::Message::incoming_with(reply.view(), references, features)
            }

            fn owned(view: &Self::View<'_>) -> Result<Self, ::buffa::DecodeError> {
                ::buffa::MessageView::to_owned_message(view)
            }
        }
    };
}

/// For bytes that this side wrote itself: only what crosses has to keep to the length.
fn of_any_length(terms: &Terms) -> DecodeOptions {
    let longest = DecodeOptions::new().max_message_size();
    terms.decode.clone().with_max_message_size(longest)
}

impl<S: Session, M: Viewable, W: reshape::Way<M>> Request<S> for Viewed<M, W> {
    type Out<'a> = M::View<'a>;
    type In<'a> = M::View<'a>;
    /// The converted request. Empty, and nothing allocated, where the peer needs no conversion.
    type Room = Vec<u8>;

    fn write<'b, 'a: 'b>(
        request: M::View<'a>,
        terms: &Terms,
        buffer: &'b mut Buffer,
    ) -> anyhow::Result<(&'b [u8], S::Refs)> {
        <Self as MessageRequest<S>>::write_with(request, S::Refs::default(), terms, buffer)
    }

    fn read<'a>(
        data: &'a [u8],
        room: &'a mut Vec<u8>,
        refs: S::Refs,
        terms: &Terms,
    ) -> anyhow::Result<M::View<'a>> {
        let (request, _) = <Self as MessageRequest<S>>::read_with(data, room, refs, terms)?;
        Ok(request)
    }
}

impl<S: Session, M: Viewable, W: reshape::Way<M>> MessageRequest<S> for Viewed<M, W> {
    fn write_with<'b, 'a: 'b>(
        mut request: M::View<'a>,
        refs: S::Refs,
        terms: &Terms,
        buffer: &'b mut Buffer,
    ) -> anyhow::Result<(&'b [u8], S::Refs)> {
        let refs = <M as Viewable>::outgoing(&mut request, &terms.features)?.apply(refs)?;
        if terms.number < W::BELOW {
            let request = <M as Viewable>::owned(&request).context("copying the request")?;
            let (request, refs) = reshape::send::<M, W, _>(request, refs, terms)?;
            return Ok((encode_converted(&request, terms, buffer)?, refs));
        }
        let Buffer { data, sizes } = buffer;
        data.clear();
        sizes.clear();
        let size = M::size(&request, sizes);
        ensure!(
            size <= terms.longest,
            "a request of {size} bytes is too long to send"
        );
        <M as Viewable>::write(&request, sizes, data);
        Ok((data, refs))
    }

    fn read_with<'a>(
        data: &'a [u8],
        room: &'a mut Vec<u8>,
        refs: S::Refs,
        terms: &Terms,
    ) -> anyhow::Result<(M::View<'a>, S::Refs)> {
        if terms.number < W::BELOW {
            let (request, refs) = reshape::receive::<M, W, _>(data, refs, terms)?;
            *room = encode_to_vec(&request, ANY_LENGTH)?;
            let request = M::decode_view_with_options(room, &of_any_length(terms));
            return Ok((request.context("reading the converted request")?, refs));
        }
        let request = M::decode_view_with_options(data, &terms.decode);
        let request = request.context("reading the request")?;
        <M as Viewable>::incoming(&request, refs.len(), &terms.features)?;
        Ok((request, refs))
    }
}

/// A reply that was written from a borrowed view, so that a server can answer with what it only
/// borrows itself.
///
/// ```ignore
/// Ok(Encoded::of(pb::ResultReplyView { artifacts, ..Default::default() }, cx.terms())?)
/// ```
pub struct Encoded<M> {
    data: Vec<u8>,
    /// What the message said about its references, which come after it.
    named: Named,
    of: PhantomData<fn() -> M>,
}

impl<M> std::fmt::Debug for Encoded<M> {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        write!(f, "Encoded({} bytes)", self.data.len())
    }
}

impl<M: Viewable> Encoded<M> {
    /// Applies the fallbacks, checks, and writes.
    pub fn of(mut view: M::View<'_>, terms: &Terms) -> anyhow::Result<Self> {
        let named = <M as Viewable>::outgoing(&mut view, &terms.features)?;
        let data = write_to_vec(
            |sizes| M::size(&view, sizes),
            |sizes, data| <M as Viewable>::write(&view, sizes, data),
            terms.longest,
        )?;
        let of = PhantomData;
        Ok(Self { data, named, of })
    }
}

impl<S: Session, M: Viewable, W: reshape::Way<M>> Reply<S> for Viewed<M, W> {
    type Out = Encoded<M>;
    type In = M::ViewHandle;

    fn write(reply: Encoded<M>, terms: &Terms) -> anyhow::Result<(S::Bytes, S::Refs)> {
        <Self as MessageReply<S>>::write_with(reply, S::Refs::default(), terms)
    }

    fn read(bytes: S::Bytes, refs: S::Refs, terms: &Terms) -> anyhow::Result<M::ViewHandle> {
        let (reply, refs) = <Self as MessageReply<S>>::read_with(bytes, refs, terms)?;
        positions::none(&refs)?;
        Ok(reply)
    }

    fn check(reply: &M::ViewHandle, terms: &Terms) -> anyhow::Result<()> {
        <Self as MessageReply<S>>::check_with(reply, 0, terms)
    }
}

impl<S: Session, M: Viewable, W: reshape::Way<M>> MessageReply<S> for Viewed<M, W> {
    /// What the server has written is in the newest form, so for an older peer it is read again.
    fn write_with(
        reply: Encoded<M>,
        refs: S::Refs,
        terms: &Terms,
    ) -> anyhow::Result<(S::Bytes, S::Refs)> {
        let refs = reply.named.apply(refs)?;
        if terms.number < W::BELOW {
            let reply: M = of_any_length(terms)
                .decode_from_slice(&reply.data)
                .context("reading the reply again")?;
            let (reply, refs) = reshape::send::<M, W, _>(reply, refs, terms)?;
            return Ok((converted_to_vec(&reply, terms)?.into(), refs));
        }
        Ok((reply.data.into(), refs))
    }

    /// From an older number the reply is checked here, since only a good one can be converted.
    fn read_with(
        bytes: S::Bytes,
        refs: S::Refs,
        terms: &Terms,
    ) -> anyhow::Result<(M::ViewHandle, S::Refs)> {
        if terms.number < W::BELOW {
            let (reply, refs) = reshape::receive::<M, W, _>(bytes.as_ref(), refs, terms)?;
            let bytes = encode_to_vec(&reply, ANY_LENGTH)?.into();
            let reply = OwnedView::decode_with_options(bytes, &of_any_length(terms));
            let reply: OwnedView<M::View<'static>> =
                reply.context("reading the converted reply")?;
            return Ok((reply.into(), refs));
        }
        // The view points into the session's own bytes: no copy, and one small box for their owner.
        let bytes = Bytes::from_owner(bytes);
        let reply = OwnedView::<M::View<'static>>::decode_with_options(bytes, &terms.decode);
        Ok((reply.context("reading the reply")?.into(), refs))
    }

    fn check_with(reply: &M::ViewHandle, references: usize, terms: &Terms) -> anyhow::Result<()> {
        Ok(M::check(reply, references, &terms.features)?)
    }
}

fn check_raw(data: &[u8], terms: &Terms) -> anyhow::Result<()> {
    let (length, longest) = (data.len(), terms.longest_raw);
    ensure!(
        length <= longest,
        "{length} bytes are too many for one payload, which takes {longest}"
    );
    Ok(())
}

impl<S: Session> Request<S> for Raw {
    type Out<'a> = &'a [u8];
    type In<'a> = &'a [u8];
    type Room = ();

    fn write<'b, 'a: 'b>(
        request: &'a [u8],
        terms: &Terms,
        _: &'b mut Buffer,
    ) -> anyhow::Result<(&'b [u8], S::Refs)> {
        check_raw(request, terms)?;
        Ok((request, S::Refs::default()))
    }

    fn read<'a>(
        data: &'a [u8],
        (): &'a mut (),
        refs: S::Refs,
        terms: &Terms,
    ) -> anyhow::Result<&'a [u8]> {
        positions::none(&refs)?;
        check_raw(data, terms)?;
        Ok(data)
    }
}

impl<S: Session> Reply<S> for Raw {
    type Out = S::Bytes;
    type In = S::Bytes;

    fn write(reply: S::Bytes, terms: &Terms) -> anyhow::Result<(S::Bytes, S::Refs)> {
        check_raw(reply.as_ref(), terms)?;
        Ok((reply, S::Refs::default()))
    }

    fn read(bytes: S::Bytes, refs: S::Refs, _: &Terms) -> anyhow::Result<S::Bytes> {
        positions::none(&refs)?;
        Ok(bytes)
    }

    fn check(reply: &S::Bytes, terms: &Terms) -> anyhow::Result<()> {
        check_raw(reply.as_ref(), terms)
    }
}

impl<S: Session> Reply<S> for Nothing {
    type Out = ();
    type In = ();

    fn write((): (), _: &Terms) -> anyhow::Result<(S::Bytes, S::Refs)> {
        Ok((S::Bytes::from(&[][..]), S::Refs::default()))
    }

    fn read(_: S::Bytes, refs: S::Refs, _: &Terms) -> anyhow::Result<()> {
        Ok(positions::none(&refs)?)
    }

    fn check((): &(), _: &Terms) -> anyhow::Result<()> {
        Ok(())
    }
}

impl<S: Session, W: Removal> Request<S> for Removed<W> {
    type Out<'a> = Infallible;
    type In<'a> = W::Reply;
    type Room = ();

    fn write<'b, 'a: 'b>(
        request: Infallible,
        _: &Terms,
        _: &'b mut Buffer,
    ) -> anyhow::Result<(&'b [u8], S::Refs)> {
        match request {}
    }

    fn read(data: &[u8], (): &mut (), refs: S::Refs, terms: &Terms) -> anyhow::Result<W::Reply> {
        reshape::answer::<W, _>(data, refs, terms)
    }
}

impl<S: Session, W: RemovalReply> Reply<S> for Removed<W> {
    type Out = W::Reply;
    type In = Infallible;

    fn write(reply: W::Reply, terms: &Terms) -> anyhow::Result<(S::Bytes, S::Refs)> {
        let (reply, refs) = reshape::answered::<W, _>(reply, terms)?;
        Ok((converted_to_vec(&reply, terms)?.into(), refs))
    }

    fn read(_: S::Bytes, _: S::Refs, _: &Terms) -> anyhow::Result<Infallible> {
        bail!("{} is gone, so nobody can have called it", W::REPLY.op)
    }

    fn check(reply: &Infallible, _: &Terms) -> anyhow::Result<()> {
        match *reply {}
    }
}

impl<S: Session, P: MessageRequest<S>> Request<S> for WithRefs<P> {
    type Out<'a> = (P::Out<'a>, S::Refs);
    type In<'a> = (P::In<'a>, S::Refs);
    type Room = P::Room;

    fn write<'b, 'a: 'b>(
        (request, refs): Self::Out<'a>,
        terms: &Terms,
        buffer: &'b mut Buffer,
    ) -> anyhow::Result<(&'b [u8], S::Refs)> {
        P::write_with(request, refs, terms, buffer)
    }

    fn read<'a>(
        data: &'a [u8],
        room: &'a mut P::Room,
        refs: S::Refs,
        terms: &Terms,
    ) -> anyhow::Result<Self::In<'a>> {
        P::read_with(data, room, refs, terms)
    }
}

impl<S: Session, P: MessageReply<S>> Reply<S> for WithRefs<P> {
    type Out = (P::Out, S::Refs);
    type In = (P::In, S::Refs);

    fn write((reply, refs): Self::Out, terms: &Terms) -> anyhow::Result<(S::Bytes, S::Refs)> {
        P::write_with(reply, refs, terms)
    }

    fn read(bytes: S::Bytes, refs: S::Refs, terms: &Terms) -> anyhow::Result<Self::In> {
        P::read_with(bytes, refs, terms)
    }

    fn check((reply, refs): &Self::In, terms: &Terms) -> anyhow::Result<()> {
        P::check_with(reply, refs.len(), terms)
    }
}

/// An object of the other side, as a session gives it to a generated `Handle`.
///
/// A request is borrowed until the method returns: it is written, or handed on, before that.
pub trait Remote<S: Session> {
    /// The reply of a started op. A session's own type can also be cancelled.
    type Pending<O: Op<S>>: Future<Output = anyhow::Result<ReplyIn<O, S>>> + Send + Unpin;

    /// For a component, its features are those of [`Features::of_component`].
    fn terms(&self) -> &Terms;

    /// Runs an op that the other side answers from memory.
    fn call<O: Op<S>>(&self, request: RequestOut<'_, O, S>) -> anyhow::Result<ReplyIn<O, S>>;

    /// Begins an op. One that could not be sent answers why.
    fn start<O: Op<S>>(&self, request: RequestOut<'_, O, S>) -> Self::Pending<O>;

    /// Sends a one-way op. An error says that it was not sent. The caller never learns whether it
    /// arrived.
    fn notify<O: Op<S>>(&self, request: RequestOut<'_, O, S>) -> anyhow::Result<()>;
}

/// One op that came in. A generated `route` hands it to the method that serves it.
///
/// Each method reads and checks the request, and answers without `serve` where that fails. `serve`
/// takes a request of any lifetime: one may lie in the bytes that came in, which live for `'r`, or
/// in a [`Request::Room`] on the stack of the method.
pub trait Arrived<'r, S: Session>: Sized {
    /// What a served method gets besides its request.
    type Cx;
    type Answer;
    type Starts<O: Op<S>>: Starts<O, S, Answer = Self::Answer>;

    fn op(&self) -> u32;

    /// The connection's protocol number, [`Terms::number`]. An op is served only at the numbers that
    /// have it.
    fn number(&self) -> u32;

    /// Whether it is an `O`.
    fn is<O: Op<S>>(&self) -> bool {
        self.op() == O::id(self.number())
    }

    fn call<O: Op<S>>(
        self,
        serve: impl for<'a> FnOnce(RequestIn<'a, O, S>, Self::Cx) -> anyhow::Result<ReplyOut<O, S>>,
    ) -> Self::Answer;

    /// `serve` must not wait; the future that it gives to [`Starts::with`] may.
    fn start<O: Op<S>>(
        self,
        serve: impl for<'a> FnOnce(RequestIn<'a, O, S>, Self::Cx, Self::Starts<O>) -> Self::Answer,
    ) -> Self::Answer;

    fn notify<O: Op<S>>(
        self,
        serve: impl for<'a> FnOnce(RequestIn<'a, O, S>, Self::Cx),
    ) -> Self::Answer;

    /// The object has no such op.
    fn unknown(self) -> Self::Answer;
}

/// Makes the answer to a started op out of the future that serves it.
///
/// `serve` cannot return the future itself. To rustc the type of
/// `fn result(self: Arc<Self>, request: View<'_>) -> impl Future + 'static` still names the
/// request's lifetime, so for a request of any lifetime there is no one type. Here the type stays
/// inside the closure.
pub trait Starts<O: Op<S>, S: Session> {
    type Answer;

    /// `reply` is polled once right here, so it has begun when the caller gets its future back, even
    /// if the caller polls that later. So what `reply` does before it first waits runs inside the
    /// other side's `start`, on the other side's thread. It may use one-way ops there and no others,
    /// and should do no more than hand the work to a thread of its own.
    fn with<F>(self, reply: F) -> Self::Answer
    where
        F: Future<Output = anyhow::Result<ReplyOut<O, S>>> + Send + 'static;
}

/// The reply of an op that does not always cross: where its feature is off, the schema states the
/// answer.
#[must_use = "a future does nothing until it is awaited"]
pub struct OrStated<F: Future>(Way<F>);

enum Way<F: Future> {
    /// `None` once it was given.
    Stated(Option<F::Output>),
    Crossing(F),
}

impl<F: Future> OrStated<F> {
    /// The op that is on its way to the other side, for whoever wants to cancel it. `None`: nothing
    /// crosses.
    pub fn crossing(&mut self) -> Option<&mut F> {
        match &mut self.0 {
            Way::Stated(_) => None,
            Way::Crossing(future) => Some(future),
        }
    }

    #[doc(hidden)]
    pub fn cross(future: F) -> Self {
        Self(Way::Crossing(future))
    }

    #[doc(hidden)]
    pub fn stated(reply: F::Output) -> Self {
        Self(Way::Stated(Some(reply)))
    }
}

impl<F: Future> std::fmt::Debug for OrStated<F> {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        f.write_str(match self.0 {
            Way::Stated(_) => "Stated",
            Way::Crossing(_) => "Crossing",
        })
    }
}

/// The future is the only part that is pinned, and it is `Unpin` itself.
impl<F: Future + Unpin> Unpin for OrStated<F> {}

impl<F: Future + Unpin> Future for OrStated<F> {
    type Output = F::Output;

    /// Panics when it is polled again after its answer, as futures may.
    #[expect(
        clippy::panic,
        reason = "the contract of `Future`: a finished one is not polled"
    )]
    fn poll(mut self: Pin<&mut Self>, cx: &mut std::task::Context<'_>) -> Poll<F::Output> {
        match &mut self.0 {
            Way::Stated(reply) => match reply.take() {
                Some(reply) => Poll::Ready(reply),
                None => panic!("a stated reply was polled after its answer"),
            },
            Way::Crossing(future) => Pin::new(future).poll(cx),
        }
    }
}

/// Runs converters for this side's own caller. A converter's panic reaches that caller as an error.
pub(crate) fn caught<R>(f: impl FnOnce() -> anyhow::Result<R>) -> anyhow::Result<R> {
    guarded(f).unwrap_or_else(|panic| Err(anyhow::Error::msg(panic)))
}

/// The reply that the schema states, from its bytes.
#[doc(hidden)]
pub fn stated<O: Op<S>, S: Session>(
    bytes: &'static [u8],
    terms: &Terms,
) -> anyhow::Result<ReplyIn<O, S>> {
    caught(|| <O::Reply as Reply<S>>::read(bytes.into(), S::Refs::default(), terms))
        .with_context(|| format!("reading the stated reply of {}", O::NAME))
}
