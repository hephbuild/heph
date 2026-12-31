//! Messages between protocol numbers.
//!
//! A number that changes what is there, a *reshape*, comes with one converter file,
//! `revs/rNNNN.rs`: two functions for each message it changed, `up` from the number before to this
//! one and `down` for the way back. The generator writes the trait that the file implements, so a
//! message without its functions does not compile. It also writes the walk that finds every such
//! message at any depth, and the list of the numbers whose reshapes a payload can hold.
//!
//! A connection at an older number converts a payload on this side: `down`, newest reshape first,
//! before it is sent, and `up`, oldest first, after it was received. In both directions, while the
//! converter of a message runs, the messages inside it are at the newer number. So `up` begins with
//! the innermost message, and `down` with the outermost.
//!
//! A message is checked against the numbers that it passes:
//! - before a converter runs, so that the converter only sees what its number has;
//! - after it runs, so that the error names a converter that forgot something.
//!
//! **A converter never numbers a reference.** It moves the field that names one, or clears it. After
//! the last converter the references that are still named get new positions, and the others are
//! ended.

use crate::codec::{Bad, Newest, Past};
use crate::feature::Features;
use crate::op::Terms;
use crate::positions::{Positions, Refs};
use anyhow::Context;
use buffa::{DecodeError, DecodeOptions, SizeCache};
use std::borrow::Cow;

/// Why a converter does not take a message.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct Refuse {
    message: &'static str,
    why: Cow<'static, str>,
}

impl Refuse {
    /// The other number has no way to say this: `"a terminal with no kind"`.
    pub fn malformed(why: impl Into<Cow<'static, str>>) -> Self {
        let (message, why) = ("", why.into());
        Self { message, why }
    }

    #[doc(hidden)]
    #[must_use]
    pub fn of(self, message: &'static str) -> Self {
        Self { message, ..self }
    }
}

/// What a converter can ask, besides the message.
#[derive(Debug)]
pub struct Hop<'a> {
    terms: &'a Terms,
}

impl<'a> Hop<'a> {
    #[doc(hidden)]
    pub fn of(terms: &'a Terms) -> Self {
        Self { terms }
    }
}

impl Hop<'_> {
    /// The features of the connection, or of the component that the op is sent to.
    pub fn features(&self) -> &Features {
        &self.terms.features
    }
}

/// Which way a message went.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum Direction {
    /// To this number, from the one before.
    Up,
    /// From this number, to the one before.
    Down,
}

/// A converter refused a message, or did not do its job. Either way the call fails.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct Failed {
    /// `driver.parse`.
    pub op: &'static str,
    /// The number of the reshape.
    pub number: u32,
    pub direction: Direction,
    pub why: Why,
}

#[derive(Debug, Clone, PartialEq, Eq)]
pub enum Why {
    Refused(Refuse),
    /// What the converter left is not a message of the number it converts to: a bug in it.
    Left(Bad),
}

impl std::fmt::Display for Failed {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        let (op, number, before) = (self.op, self.number, self.number.saturating_sub(1));
        let (from, to) = match self.direction {
            Direction::Up => (before, number),
            Direction::Down => (number, before),
        };
        write!(f, "{op}: from protocol {from} to {to}: ")?;
        match &self.why {
            Why::Refused(Refuse { message, why }) => write!(f, "{message} cannot be said: {why}"),
            Why::Left(bad) => write!(f, "the conversion went wrong: {bad}"),
        }
    }
}

impl std::error::Error for Failed {}

/// A message that a reshape changes, or one with such a message in it. Generated.
#[doc(hidden)]
pub trait Reshaped: Past {
    /// Converts the message and everything inside it from the number before `number` to `number`.
    fn up(&mut self, number: u32, hop: &mut Hop<'_>) -> Result<(), Refuse>;
    /// Converts the message and everything inside it from `number` to the number before.
    fn down(&mut self, number: u32, hop: &mut Hop<'_>) -> Result<(), Refuse>;
}

/// A message on its way between numbers. This is usually a message of the `wire` tree. Where one op
/// took over from another, it is an enum of their messages, which the generator writes.
#[doc(hidden)]
pub trait Carried: Past + Sized {
    /// Reads the message that a peer at `number` sends.
    fn read(number: u32, data: &[u8], options: &DecodeOptions) -> Result<Self, DecodeError>;
    fn size(&self, sizes: &mut SizeCache) -> u32;
    fn write(&self, sizes: &mut SizeCache, data: &mut Vec<u8>);
}

impl<M: Past + buffa::Message> Carried for M {
    fn read(_: u32, data: &[u8], options: &DecodeOptions) -> Result<Self, DecodeError> {
        options.decode_from_slice(data)
    }

    fn size(&self, sizes: &mut SizeCache) -> u32 {
        self.compute_size(sizes)
    }

    fn write(&self, sizes: &mut SizeCache, data: &mut Vec<u8>) {
        self.write_to(sizes, data);
    }
}

/// Writes the enum for the message of an op that took over from others. Its value is the message of
/// the op that the number has. Only generated code uses it.
///
/// The newest op comes first. The others follow, the oldest first, each with the number that
/// retired it. `pb::EndedReply = ` before the first one names the message of the newest number. An
/// op that is gone has no such message, so it leaves this out.
#[doc(hidden)]
#[macro_export]
macro_rules! line {
    (
        $(#[$doc:meta])*
        $name:ident: $last:ident($last_message:ty),
        $($old:ident($old_message:ty) until $until:literal,)+
    ) => {
        $(#[$doc])*
        #[derive(Debug, Clone, PartialEq)]
        pub enum $name {
            $($old($old_message),)+
            $last($last_message),
        }

        impl $crate::codec::Past for $name {
            fn check(
                &self,
                number: u32,
                features: &$crate::feature::Features,
            ) -> Result<(), $crate::codec::Bad> {
                // The message must be of the op that the number has, as in `read`. The message of
                // another op would cross under the id of this one.
                let is_of_number = 'has: {
                    $(
                        if number < $until {
                            break 'has matches!(self, Self::$old(_));
                        }
                    )+
                    matches!(self, Self::$last(_))
                };
                let (at, checked) = match self {
                    $(Self::$old(m) => (
                        stringify!($old),
                        $crate::codec::Past::check(m, number, features),
                    ),)+
                    Self::$last(m) => (
                        stringify!($last),
                        $crate::codec::Past::check(m, number, features),
                    ),
                };
                if !is_of_number {
                    let what = $crate::codec::What::NotLive(number);
                    return Err($crate::codec::Bad { at, what });
                }
                checked
            }

            fn positions(&self, positions: &mut $crate::positions::Positions) {
                match self {
                    $(Self::$old(m) => $crate::codec::Past::positions(m, positions),)+
                    Self::$last(m) => $crate::codec::Past::positions(m, positions),
                }
            }

            fn renumber(&mut self, kept: &mut Vec<usize>) {
                match self {
                    $(Self::$old(m) => $crate::codec::Past::renumber(m, kept),)+
                    Self::$last(m) => $crate::codec::Past::renumber(m, kept),
                }
            }
        }

        impl $crate::reshape::Carried for $name {
            fn read(
                number: u32,
                data: &[u8],
                options: &::buffa::DecodeOptions,
            ) -> Result<Self, ::buffa::DecodeError> {
                $(
                    if number < $until {
                        return Ok(Self::$old($crate::reshape::Carried::read(number, data, options)?));
                    }
                )+
                Ok(Self::$last($crate::reshape::Carried::read(number, data, options)?))
            }

            fn size(&self, sizes: &mut ::buffa::SizeCache) -> u32 {
                match self {
                    $(Self::$old(m) => $crate::reshape::Carried::size(m, sizes),)+
                    Self::$last(m) => $crate::reshape::Carried::size(m, sizes),
                }
            }

            fn write(&self, sizes: &mut ::buffa::SizeCache, data: &mut Vec<u8>) {
                match self {
                    $(Self::$old(m) => $crate::reshape::Carried::write(m, sizes, data),)+
                    Self::$last(m) => $crate::reshape::Carried::write(m, sizes, data),
                }
            }
        }
    };
    (
        $(#[$doc:meta])*
        $name:ident: $newest:ty = $last:ident($last_message:ty),
        $($old:ident($old_message:ty) until $until:literal,)+
    ) => {
        $crate::line! {
            $(#[$doc])*
            $name: $last($last_message),
            $($old($old_message) until $until,)+
        }

        impl From<$newest> for $name {
            fn from(m: $newest) -> Self {
                Self::$last(m.into())
            }
        }

        impl TryFrom<$name> for $newest {
            type Error = $crate::codec::Bad;

            fn try_from(m: $name) -> Result<Self, $crate::codec::Bad> {
                match m {
                    $name::$last(m) => m.try_into(),
                    // Every step up to the newest number has run.
                    $($name::$old(_) => Err($crate::codec::retired(stringify!($old))),)+
                }
            }
        }
    };
}

/// Converts between `number` and the number before it, in one direction.
pub type Step<C> = fn(&mut C, number: u32, hop: &mut Hop<'_>) -> Result<(), Refuse>;

/// The numbers that a payload passes through.
#[derive(Debug)]
pub struct Steps<C> {
    /// `driver.parse`.
    pub op: &'static str,
    /// The numbers whose reshapes change the message or something in it, the oldest first.
    pub reshapes: &'static [u32],
    pub up: Step<C>,
    pub down: Step<C>,
}

impl<C> Steps<C> {
    /// The steps of a payload that no reshape has changed.
    pub const fn none(op: &'static str) -> Self {
        Self {
            op,
            reshapes: &[],
            up: |_, _, _| Ok(()),
            down: |_, _, _| Ok(()),
        }
    }
}

/// How a payload of an op with the message `M` is converted to older numbers and back. Generated
/// for each payload that a reshape changes.
pub trait Way<M: Newest>: 'static {
    type Carried: Carried + From<M> + TryInto<M, Error = Bad>;
    const STEPS: Steps<Self::Carried>;
    /// A peer at this number, or above it, gets the message as it is.
    const BELOW: u32 = newest(Self::STEPS.reshapes);
}

const fn newest(reshapes: &[u32]) -> u32 {
    match reshapes {
        [.., newest] => *newest,
        [] => 0,
    }
}

/// The [`Way`] of a message that no reshape has changed: it is the same at every number.
#[derive(Debug)]
pub enum Same {}

impl<M: Newest> Way<M> for Same {
    type Carried = M::Wire;
    const STEPS: Steps<M::Wire> = Steps::none("");
}

/// An op that a number took away with nothing in its place. An older peer still calls it, and its
/// converter answers. Generated.
#[doc(hidden)]
pub trait Removal: 'static {
    type Request: Carried;
    /// `()` for a one-way op.
    type Reply;
    const REQUEST: Steps<Self::Request>;
    /// The number that took it away. The converter gets the request, and gives the reply, as that
    /// number has their messages.
    const UNTIL: u32;

    fn answer(request: Self::Request, hop: &mut Hop<'_>) -> Result<Self::Reply, Refuse>;
}

/// A [`Removal`] of an op that has a reply.
#[doc(hidden)]
pub trait RemovalReply: Removal<Reply: Carried + Send + 'static> {
    const REPLY: Steps<Self::Reply>;
}

/// Converts a message of the newest number, ready to be sent, for a peer below [`Way::BELOW`].
pub(crate) fn send<M: Newest, W: Way<M>, R: Refs>(
    message: M,
    refs: R,
    terms: &Terms,
) -> anyhow::Result<(W::Carried, R)> {
    leave(message.into(), &W::STEPS, refs, terms)
}

/// Reads a request of an op that is gone, and has its converter answer it. The references of the
/// request end here, because nothing uses them after that.
pub(crate) fn answer<W: Removal, R: Refs>(
    data: &[u8],
    refs: R,
    terms: &Terms,
) -> anyhow::Result<W::Reply> {
    let (request, _) = arrive(data, &W::REQUEST, refs, terms)?;
    let answered = W::answer(request, &mut Hop { terms });
    Ok(answered.map_err(|refuse| Failed {
        op: W::REQUEST.op,
        number: W::UNTIL,
        direction: Direction::Up,
        why: Why::Refused(refuse),
    })?)
}

/// Converts the reply that [`answer`] gave to the number of the peer.
pub(crate) fn answered<W: RemovalReply, R: Refs>(
    reply: W::Reply,
    terms: &Terms,
) -> anyhow::Result<(W::Reply, R)> {
    // Nothing has checked the reply of the converter yet. The reply has no references to name.
    after(&reply, Ok(()), W::UNTIL, 0, terms).map_err(|why| Failed {
        op: W::REPLY.op,
        number: W::UNTIL,
        direction: Direction::Up,
        why,
    })?;
    leave(reply, &W::REPLY, R::default(), terms)
}

/// Converts a message down to the peer's number.
fn leave<C: Carried, R: Refs>(
    mut message: C,
    steps: &Steps<C>,
    refs: R,
    terms: &Terms,
) -> anyhow::Result<(C, R)> {
    let mut checked = None;
    let hops = steps.reshapes.iter().rev();
    for &number in hops.take_while(|number| **number > terms.number) {
        if checked != Some(number) {
            check(&message, steps.op, number, terms)?;
        }
        let converted = (steps.down)(&mut message, number, &mut Hop { terms });
        let to = number.saturating_sub(1);
        after(&message, converted, to, refs.len(), terms).map_err(|why| Failed {
            op: steps.op,
            number,
            direction: Direction::Down,
            why,
        })?;
        checked = Some(to);
    }
    if checked != Some(terms.number) {
        check(&message, steps.op, terms.number, terms)?;
    }
    let refs = settle(&mut message, refs);
    Ok((message, refs))
}

/// Reads a message from a peer below [`Way::BELOW`], and converts it to the newest number. The
/// features that it uses are checked, and its references fit it.
pub(crate) fn receive<M: Newest, W: Way<M>, R: Refs>(
    data: &[u8],
    refs: R,
    terms: &Terms,
) -> anyhow::Result<(M, R)> {
    let (message, refs) = arrive(data, &W::STEPS, refs, terms)?;
    // The check at the last reshape has already refused everything that is retired.
    let message = message.try_into().with_context(|| W::STEPS.op)?;
    Ok((message, refs))
}

/// Reads a message of the peer's number, and converts it up to the newest.
fn arrive<C: Carried, R: Refs>(
    data: &[u8],
    steps: &Steps<C>,
    refs: R,
    terms: &Terms,
) -> anyhow::Result<(C, R)> {
    let message = C::read(terms.number, data, &terms.decode);
    let mut message = message.with_context(|| at(steps.op, terms.number))?;
    // The first converter needs no other check: no number before its own takes anything away.
    check(&message, steps.op, terms.number, terms)?;
    fit(&message, steps.op, refs.len(), terms)?;

    let hops = steps.reshapes.iter();
    for &number in hops.skip_while(|number| **number <= terms.number) {
        let converted = (steps.up)(&mut message, number, &mut Hop { terms });
        after(&message, converted, number, refs.len(), terms).map_err(|why| Failed {
            op: steps.op,
            number,
            direction: Direction::Up,
            why,
        })?;
    }
    let refs = settle(&mut message, refs);
    Ok((message, refs))
}

fn at(op: &'static str, number: u32) -> String {
    format!("{op}: a message of protocol {number}")
}

fn check(message: &impl Past, op: &'static str, number: u32, terms: &Terms) -> anyhow::Result<()> {
    let checked = message.check(number, &terms.features);
    checked.with_context(|| at(op, number))
}

/// Checks that exactly one field names each reference.
fn fit(
    message: &impl Past,
    op: &'static str,
    references: usize,
    terms: &Terms,
) -> anyhow::Result<()> {
    let mut positions = Positions::default();
    message.positions(&mut positions);
    let fit = positions.check(references);
    fit.with_context(|| at(op, terms.number))
}

/// Checks what a converter left: a message of its number, which names only references that exist.
fn after(
    message: &impl Past,
    converted: Result<(), Refuse>,
    number: u32,
    references: usize,
    terms: &Terms,
) -> Result<(), Why> {
    converted.map_err(Why::Refused)?;
    let mut positions = Positions::default();
    message.positions(&mut positions);
    let checked = message.check(number, &terms.features);
    let checked = checked.and_then(|()| positions.check_named(references));
    checked.map_err(Why::Left)
}

/// Gives the references that the message still names their new positions, and ends the others.
fn settle<R: Refs>(message: &mut impl Past, refs: R) -> R {
    if refs.is_empty() {
        return refs;
    }
    let mut kept = Vec::with_capacity(refs.len());
    message.renumber(&mut kept);
    if kept.iter().copied().eq(0..refs.len()) {
        return refs;
    }
    refs.arrange(&kept)
}
