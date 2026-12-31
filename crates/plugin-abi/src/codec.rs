//! What happens to a message on its way out and in. The generator implements these traits for every
//! message of the protocol. It writes the walks over the fields, and what they share is here.
//!
//! - A sender calls [`Message::outgoing`]: what belongs to a feature that is off is left out, or
//!   the message is refused. Then the message passes the receiver's own check.
//! - A receiver calls [`Message::incoming`]: anything that is off or unknown is an error. So
//!   nothing is lost silently, and two sides that disagree find out.
//! - For a peer at an older number the message goes through the `wire` tree, which
//!   [`Past::check`] checks at any one number.

use crate::feature::{Absent, Fallback, Feature, Features};
use crate::op::Viewable;
use crate::positions::{Named, Positions};
use buffa::{EnumValue, Enumeration, MapView, UnknownFields, UnknownFieldsView};
use std::collections::BTreeMap;

/// A message, or a borrowed view of one, as the newest number has it.
pub trait Message {
    /// Fails if anything in the message is of a feature that is off, or is not known here, or if a
    /// oneof has no arm where one has to be.
    fn incoming(&self, features: &Features) -> Result<(), Bad>;

    /// Readies the message for a peer with these features.
    fn outgoing(&mut self, features: &Features) -> Result<(), Refused> {
        // One left without an arm fails the check.
        self.fit(features)?;
        Ok(self.incoming(features)?)
    }

    /// Applies the fallbacks. `false`: a oneof lost its arm, so whoever holds the message leaves
    /// it out. Has a body only where the message can hold something with a fallback.
    #[doc(hidden)]
    fn fit(&mut self, features: &Features) -> Result<bool, Refused> {
        let _ = features;
        Ok(true)
    }

    /// Every position that a field of the message names. Has a body only where one can.
    #[doc(hidden)]
    fn positions(&self, positions: &mut Positions) {
        let _ = positions;
    }

    /// Numbers those fields anew, in the order of [`positions`](Self::positions), and notes which
    /// positions they had.
    #[doc(hidden)]
    fn renumber(&mut self, kept: &mut Vec<usize>) {
        let _ = kept;
    }

    /// [`incoming`](Self::incoming), for a message that came with so many references.
    #[doc(hidden)]
    fn incoming_with(&self, references: usize, features: &Features) -> Result<(), Bad> {
        self.incoming(features)?;
        let mut positions = Positions::default();
        self.positions(&mut positions);
        positions.check(references)
    }

    /// [`outgoing`](Self::outgoing), and what becomes of the message's references: a field that a
    /// fallback leaves out takes its reference along.
    #[doc(hidden)]
    fn outgoing_named(&mut self, features: &Features) -> Result<Named, Refused> {
        let mut given = Positions::default();
        self.positions(&mut given);
        self.outgoing(features)?;
        let mut kept = None;
        if given.count() > 0 {
            let mut left = Positions::default();
            self.positions(&mut left);
            if left.count() < given.count() {
                self.renumber(kept.insert(Vec::with_capacity(left.count())));
            }
        }
        Ok(Named { given, kept })
    }
}

/// An owned message of the newest number, and what it is in the `wire` tree.
///
/// Nothing is lost on the way there or back: what one of them does not know stays as an unknown
/// field, and the check finds it. The way back fails where a retired element is still set.
pub trait Newest: Message + buffa::Message {
    type Wire: Past + buffa::Message + From<Self> + TryInto<Self, Error = Bad>;
}

/// A message of the `wire` tree, which has every element that ever was.
pub trait Past {
    /// Fails if anything in the message is not part of protocol number `number`, or for one of the
    /// reasons of [`Message::incoming`].
    fn check(&self, number: u32, features: &Features) -> Result<(), Bad>;

    /// As [`Message::positions`], of any number's fields.
    #[doc(hidden)]
    fn positions(&self, positions: &mut Positions) {
        let _ = positions;
    }

    /// As [`Message::renumber`].
    #[doc(hidden)]
    fn renumber(&mut self, kept: &mut Vec<usize>) {
        let _ = kept;
    }
}

/// An enum of the newest number.
pub trait Value: Enumeration {
    /// The feature that a value belongs to.
    fn feature(&self) -> Option<&'static Feature> {
        None
    }
}

/// What is wrong with a message: one of the two sides has a bug, or they disagree about what they
/// agreed on.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct Bad {
    /// `Def.note`, or `Def` for an unknown field.
    pub at: &'static str,
    pub what: What,
}

#[derive(Debug, Clone, PartialEq, Eq)]
pub enum What {
    /// Of this number.
    UnknownField(u32),
    /// Of this number.
    UnknownValue(i32),
    /// The oneof is empty.
    NoArm,
    /// The feature is off on this connection.
    Off(&'static Feature),
    /// The element is not part of this protocol number.
    NotLive(u32),
    /// The newest number does not have the element any more, and no converter took it out.
    Retired,
    /// A sender put a key into a map twice.
    RepeatedKey,
    /// The message came with fewer references than this position.
    NoReference(u32),
    /// Another field names the reference at this position, too.
    SharedReference(u32),
    /// No field names the reference at this position.
    UnnamedReference(u32),
}

impl std::fmt::Display for Bad {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        let at = self.at;
        match &self.what {
            What::UnknownField(number) => write!(f, "{at} has a field {number}, which is unknown"),
            What::UnknownValue(value) => write!(f, "{at} has the value {value}, which is unknown"),
            What::NoArm => write!(f, "{at} is not set to anything"),
            What::Off(feature) => write!(
                f,
                "{at} is set, but `{}` is off on this plugin connection",
                feature.name
            ),
            What::NotLive(number) => {
                write!(f, "{at} is set, but protocol {number} does not have it")
            }
            What::Retired => write!(f, "{at} is set, but was retired"),
            What::RepeatedKey => write!(f, "{at} has a key twice"),
            What::NoReference(position) => {
                write!(f, "{at} names the reference {position}, which there is not")
            }
            What::SharedReference(position) => {
                write!(
                    f,
                    "{at} names the reference {position}, as another field does"
                )
            }
            What::UnnamedReference(position) => {
                write!(f, "{at} has a reference {position}, which no field names")
            }
        }
    }
}

impl std::error::Error for Bad {}

/// Why a message was not sent.
///
/// As an [`anyhow::Error`] it holds the typed [`Absent`], if that is what it is:
/// `error.downcast_ref::<Absent>()`.
#[derive(Debug, Clone, PartialEq, Eq)]
pub enum Refused {
    /// The element needs a feature that is off, and may not be left out.
    Absent { at: &'static str, absent: Absent },
    /// The message itself is wrong.
    Bad(Bad),
}

impl From<Bad> for Refused {
    fn from(bad: Bad) -> Self {
        Self::Bad(bad)
    }
}

impl From<Refused> for anyhow::Error {
    fn from(refused: Refused) -> Self {
        match refused {
            Refused::Absent { at, absent } => {
                Self::msg(absent).context(format!("{at} cannot be sent"))
            }
            Refused::Bad(bad) => Self::new(bad),
        }
    }
}

// The rest is for generated code.

/// What the generated `each_message` shows every message to. For tests.
#[doc(hidden)]
pub trait Each {
    fn message<M>(&mut self, name: &'static str)
    where
        M: Newest<Wire: std::fmt::Debug> + std::fmt::Debug;

    /// After `message`, where the message has a borrowed view. `show` is the view's `Debug`.
    fn view<M: Viewable>(&mut self, name: &'static str, show: fn(&M::View<'_>) -> String);
}

impl Features {
    /// A receiver's question about an element that is set.
    #[doc(hidden)]
    pub fn on(&self, at: &'static str, feature: &'static Feature) -> Result<(), Bad> {
        if self.has(feature) {
            return Ok(());
        }
        let what = What::Off(feature);
        Err(Bad { at, what })
    }

    /// A sender's question about an element that is set: `false` is to leave it out.
    #[doc(hidden)]
    pub fn keeps(&self, at: &'static str, feature: &'static Feature) -> Result<bool, Refused> {
        match self.absent(feature) {
            None => Ok(true),
            Some(_) if feature.fallback == Fallback::Drop => Ok(false),
            Some(absent) => Err(Refused::Absent { at, absent }),
        }
    }
}

#[doc(hidden)]
pub fn live(at: &'static str, number: u32, since: u32, until: u32) -> Result<(), Bad> {
    if (since..until).contains(&number) {
        return Ok(());
    }
    let what = What::NotLive(number);
    Err(Bad { at, what })
}

#[doc(hidden)]
pub fn no_arm(at: &'static str) -> Bad {
    let what = What::NoArm;
    Bad { at, what }
}

#[doc(hidden)]
pub fn retired(at: &'static str) -> Bad {
    let what = What::Retired;
    Bad { at, what }
}

#[doc(hidden)]
pub fn unknown_value(at: &'static str, value: i32) -> Bad {
    let what = What::UnknownValue(value);
    Bad { at, what }
}

#[doc(hidden)]
pub trait Unknown {
    /// The number of the first of them.
    fn first(&self) -> Option<u32>;
}

impl Unknown for UnknownFields {
    fn first(&self) -> Option<u32> {
        self.iter().next().map(|field| field.number)
    }
}

impl Unknown for UnknownFieldsView<'_> {
    fn first(&self) -> Option<u32> {
        if self.is_empty() {
            return None;
        }
        // 0 is the number of no field. It says that there are unknown fields which cannot be
        // read again.
        Some(self.to_owned().ok().and_then(|f| f.first()).unwrap_or(0))
    }
}

#[doc(hidden)]
pub fn no_unknown(at: &'static str, fields: &impl Unknown) -> Result<(), Bad> {
    match fields.first() {
        None => Ok(()),
        Some(number) => {
            let what = What::UnknownField(number);
            Err(Bad { at, what })
        }
    }
}

#[doc(hidden)]
pub fn value<E: Value>(at: &'static str, v: &EnumValue<E>, f: &Features) -> Result<(), Bad> {
    match v {
        EnumValue::Known(known) => known.feature().map_or(Ok(()), |feature| f.on(at, feature)),
        EnumValue::Unknown(number) => Err(unknown_value(at, *number)),
    }
}

#[doc(hidden)]
pub fn fit_value<E: Value>(
    at: &'static str,
    v: &EnumValue<E>,
    f: &Features,
) -> Result<bool, Refused> {
    // An unknown value is kept here, and the check refuses it.
    let feature = v.as_known().and_then(|known| known.feature());
    feature.map_or(Ok(true), |feature| f.keeps(at, feature))
}

/// Runs `keep` until it fails once; what comes after that stays, since nothing is sent.
fn unless_failed<T>(
    failed: &mut Result<(), Refused>,
    mut keep: impl FnMut(&mut T) -> Result<bool, Refused>,
) -> impl FnMut(&mut T) -> bool {
    move |item| {
        if failed.is_err() {
            return true;
        }
        keep(item).unwrap_or_else(|refused| {
            *failed = Err(refused);
            true
        })
    }
}

#[doc(hidden)]
pub fn retain<T>(
    list: &mut Vec<T>,
    keep: impl FnMut(&mut T) -> Result<bool, Refused>,
) -> Result<(), Refused> {
    let mut failed = Ok(());
    list.retain_mut(unless_failed(&mut failed, keep));
    failed
}

#[doc(hidden)]
pub fn retain_values<K: Ord, V>(
    map: &mut BTreeMap<K, V>,
    keep: impl FnMut(&mut V) -> Result<bool, Refused>,
) -> Result<(), Refused> {
    let mut failed = Ok(());
    let mut keep = unless_failed(&mut failed, keep);
    map.retain(|_, v| keep(v));
    drop(keep);
    failed
}

/// [`retain_values`] for a view. A view gives its entries out only by value; the list they are in
/// is used again.
#[doc(hidden)]
pub fn retain_view_values<'a, K, V>(
    map: &mut MapView<'a, K, V>,
    mut keep: impl FnMut(&mut V) -> Result<bool, Refused>,
) -> Result<(), Refused> {
    let mut entries: Vec<(K, V)> = std::mem::take(map).into_iter().collect();
    let kept = retain(&mut entries, |(_, v)| keep(v));
    *map = MapView::new(entries);
    kept
}

/// Changes every value of a view's map.
#[doc(hidden)]
pub fn each_view_value<K, V>(map: &mut MapView<'_, K, V>, mut change: impl FnMut(&mut V)) {
    let mut entries: Vec<(K, V)> = std::mem::take(map).into_iter().collect();
    entries.iter_mut().for_each(|(_, v)| change(v));
    *map = MapView::new(entries);
}

/// Puts a view's entries in the order of their keys, as an owned map has them: equal messages are
/// equal bytes.
#[doc(hidden)]
pub fn sort<K: Ord, V>(at: &'static str, map: &mut MapView<'_, K, V>) -> Result<(), Refused> {
    if map.iter().is_sorted_by(|(a, _), (b, _)| a < b) {
        return Ok(());
    }
    let mut entries: Vec<(K, V)> = std::mem::take(map).into_iter().collect();
    entries.sort_by(|(a, _), (b, _)| a.cmp(b));
    let repeated = !entries.is_sorted_by(|(a, _), (b, _)| a < b);
    *map = MapView::new(entries);
    if repeated {
        let what = What::RepeatedKey;
        return Err(Bad { at, what }.into());
    }
    Ok(())
}
