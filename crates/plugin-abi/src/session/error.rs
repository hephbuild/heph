//! How a failure crosses: an [`anyhow::Error`] as the schema's `Error` message, and back.
//!
//! The message has the text of every error of the chain. One of them may keep its type and cross in a
//! typed arm. The errors above it are then `frames`, and those below it `causes`. The schema defines
//! the arms and the error that each stands for, in [`ErrorMessage`].
//!
//! Neither direction can fail. A typed error that the other side doesn't know crosses as its text. A
//! message that can't be read becomes an error that says so.
//!
//! An error is shown to the user, and its text comes from the other side. So the receiver escapes the
//! characters that a terminal would act on, and both sides cut long texts.

use crate::codec;
use crate::feature::Features;
use crate::limits::{ERROR_CAUSES_MAX, ERROR_FRAMES_MAX, ERROR_TEXT_MAX_BYTES, decode_options};
use std::error::Error as StdError;
use std::fmt::{Debug, Display, Write};

const ELLIPSIS: &str = "…";

/// The arm for an error, if it is of the type that the arm stands for.
pub type Arm<T> = fn(&Link<'_>) -> Option<T>;

/// The `Error` message of a schema.
pub trait ErrorMessage: codec::Message + buffa::Message {
    /// The arms of its oneof.
    type Typed;

    /// One function for each arm, which finds the error that the arm stands for. If a chain has
    /// several such errors, the first arm of this list that the other side knows is sent. The other
    /// errors cross as text.
    ///
    /// If an arm can't reproduce the text of an error, leave that error as text.
    const ARMS: &'static [Arm<Self::Typed>];

    fn from_parts(parts: Parts<Self::Typed>) -> Self;

    fn into_parts(self) -> Parts<Self::Typed>;

    /// The error that an arm stands for, with its causes below it: see [`over`]. An arm that says
    /// nothing gives `causes` back.
    fn raise(typed: Self::Typed, causes: Option<anyhow::Error>) -> Option<anyhow::Error>;

    /// The texts in an arm. A schema whose arms have texts must list them all. A text that is missing
    /// here reaches [`raise`](Self::raise) at its full length, with its control characters.
    fn words(typed: &mut Self::Typed) -> Words<'_> {
        let _ = typed;
        Words::default()
    }

    /// The errors of a chain, the outermost first. A schema overrides this if one of its errors holds
    /// other chains, which [`anyhow::Error::chain`] doesn't show.
    fn links(error: &anyhow::Error) -> Vec<Link<'_>> {
        let links = error.chain().map(|item| Link::new(error, item));
        links.collect()
    }
}

/// The words of an arm. Their length counts towards the limit for the text of the whole error.
#[derive(Debug, Default)]
pub struct Words<'m> {
    /// The texts that may be escaped, and cut.
    pub texts: Vec<&'m mut String>,
    /// How many bytes the other texts have. Those stay as they are here: only the arm cuts or refuses
    /// them.
    pub whole: usize,
}

/// What an `Error` message holds.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct Parts<T> {
    /// The texts above the typed error, the outermost first. All the texts if there is no typed
    /// error.
    pub frames: Vec<String>,
    pub typed: Option<T>,
    /// The texts below the typed error, the outermost first.
    pub causes: Vec<String>,
}

impl<T> Parts<T> {
    fn typed(typed: T) -> Self {
        Self {
            frames: Vec::new(),
            typed: Some(typed),
            causes: Vec::new(),
        }
    }
}

/// One error of a chain.
#[derive(Debug, Clone, Copy)]
pub struct Link<'e> {
    level: &'e anyhow::Error,
    item: &'e (dyn StdError + 'static),
}

impl<'e> Link<'e> {
    /// `item` must be an error in the chain of `level`.
    pub fn new(level: &'e anyhow::Error, item: &'e (dyn StdError + 'static)) -> Self {
        Self { level, item }
    }

    /// The error as a `T`, whether it was raised as one, is the source of another, or was added as a
    /// context. If several contexts of one `anyhow::Error` are a `T`, only the outermost is found.
    ///
    /// Ask from the outermost link inwards, and take the first answer. A zero-sized context can share
    /// its address with the error below it, and that error then gives the same answer again.
    pub fn downcast_ref<T: StdError + Send + Sync + 'static>(&self) -> Option<&'e T> {
        if let Some(found) = self.item.downcast_ref::<T>() {
            return Some(found);
        }
        let found = self.context_ref::<T>()?;
        // `Err(T).context(..)` holds the context and the `T` in one object. That object is the link of
        // the context, and the `T` is its source, which has a link of its own.
        let source = self.item.source().and_then(|source| source.downcast_ref());
        let is_source = source.is_some_and(|source: &T| std::ptr::eq(source, found));
        (!is_source).then_some(found)
    }

    /// Like [`downcast_ref`](Self::downcast_ref), for a `T` that is no [`std::error::Error`]. Such a
    /// `T` can only be a context or a message.
    ///
    /// `anyhow` wraps those in private types of its own, so a downcast of `item` can't find them. A
    /// downcast of the [`anyhow::Error`] finds the `T`, but doesn't say where in the chain it is. The
    /// `T` belongs to the error whose memory it lies in.
    pub fn context_ref<T: Display + Debug + Send + Sync + 'static>(&self) -> Option<&'e T> {
        let found = self.level.downcast_ref::<T>()?;
        let item = std::ptr::from_ref(self.item).cast::<()>().addr();
        let at = std::ptr::from_ref(found).addr();
        // Both ends are included, because a zero-sized `T` may lie at either.
        let inside = at >= item && at + size_of::<T>() <= item + size_of_val(self.item);
        inside.then_some(found)
    }

    fn text(&self) -> String {
        let mut text = String::new();
        // `to_string` panics if a `Display` fails. This keeps what the `Display` wrote until then.
        if write!(text, "{}", self.item).is_err() {
            text.push_str(ELLIPSIS);
        }
        text
    }
}

/// `error` with `causes` below it. [`anyhow::Error::downcast_ref`] finds `error` with or without
/// causes.
pub fn over<T>(causes: Option<anyhow::Error>, error: T) -> anyhow::Error
where
    T: Display + Debug + Send + Sync + 'static,
{
    match causes {
        None => anyhow::Error::msg(error),
        Some(causes) => causes.context(error),
    }
}

/// `error` for a peer with these features, as bytes.
pub fn write<M: ErrorMessage>(error: &anyhow::Error, features: &Features) -> Vec<u8> {
    to_message::<M>(error, features).encode_to_vec()
}

/// Like [`write`], for a failure that is only a text, such as a panic.
pub fn write_text<M: ErrorMessage>(text: &str) -> Vec<u8> {
    pack::<M>(vec![text.to_owned()], None, Vec::new()).encode_to_vec()
}

/// `error` for a peer with these features.
pub fn to_message<M: ErrorMessage>(error: &anyhow::Error, features: &Features) -> M {
    to_message_with(error, features, M::ARMS, None)
}

/// Takes out of a text what the other side must not read.
pub type Blank<'b> = &'b dyn Fn(&mut String);

/// Like [`to_message`], for a side that sends only some of [`ErrorMessage::ARMS`]. The errors of the
/// other arms cross as text.
///
/// `blank` gets each text whole, before it is cut, and also the [words](ErrorMessage::words) of the
/// arm. It changes nothing else in the arm.
pub fn to_message_with<M: ErrorMessage>(
    error: &anyhow::Error,
    features: &Features,
    arms: &[Arm<M::Typed>],
    blank: Option<Blank<'_>>,
) -> M {
    let links = M::links(error);
    let mut arms = arms.iter().flat_map(|arm| {
        let of_link = |(at, link)| Some((at, arm(link)?));
        links.iter().enumerate().filter_map(of_link)
    });
    let sent = arms.find_map(|(at, typed)| Some((at, for_peer::<M>(typed, features)?)));

    let mut frames: Vec<String> = links.iter().map(Link::text).collect();
    if let Some(blank) = blank {
        frames.iter_mut().for_each(blank);
    }
    let Some((at, mut typed)) = sent else {
        return pack(frames, None, Vec::new());
    };
    if let Some(blank) = blank {
        M::words(&mut typed).texts.into_iter().for_each(blank);
    }
    // The text of the typed error is skipped, because the arm holds it.
    let causes = frames.drain(at..).skip(1).collect();
    pack(frames, Some(typed), causes)
}

/// The arm as the peer may see it, or `None` if the peer may not see it.
fn for_peer<M: ErrorMessage>(typed: M::Typed, features: &Features) -> Option<M::Typed> {
    let mut alone = M::from_parts(Parts::typed(typed));
    alone.outgoing(features).ok()?;
    alone.into_parts().typed
}

fn pack<M: ErrorMessage>(frames: Vec<String>, typed: Option<M::Typed>, causes: Vec<String>) -> M {
    let mut parts = Parts {
        frames,
        typed,
        causes,
    };
    cut::<M>(&mut parts);
    M::from_parts(parts)
}

/// The error in `bytes`, from a peer with these features.
pub fn read<M: ErrorMessage>(bytes: &[u8], features: &Features) -> anyhow::Error {
    match decode_options().decode_from_slice::<M>(bytes) {
        Ok(message) => from_message(message, features),
        Err(error) => {
            anyhow::Error::new(error).context("the call failed, and its error is unreadable")
        }
    }
}

/// The error in `message`, from a peer with these features.
pub fn from_message<M: ErrorMessage>(mut message: M, features: &Features) -> anyhow::Error {
    // This takes out what belongs to a feature that is off. It fails for an arm that needs such a
    // feature, and the arm is then dropped.
    let fits = message.fit(features).is_ok();
    let mut parts = message.into_parts();
    parts.typed = parts.typed.filter(|_| fits);
    // The texts are cut before the escaping, so that only what is shown is escaped. They are cut again
    // after it, because escaping makes them longer.
    cut::<M>(&mut parts);
    let words = parts.typed.as_mut().map(M::words).unwrap_or_default();
    let around = parts.frames.iter_mut().chain(&mut parts.causes);
    for text in around.chain(words.texts) {
        escape(text);
    }
    cut::<M>(&mut parts);

    let Parts {
        frames,
        typed,
        causes,
    } = parts;
    let mut error = chain(causes, None);
    if let Some(typed) = typed {
        error = M::raise(typed, error);
    }
    chain(frames, error)
        .unwrap_or_else(|| anyhow::Error::msg("the call failed, and its error says nothing"))
}

fn chain(texts: Vec<String>, below: Option<anyhow::Error>) -> Option<anyhow::Error> {
    let inner_first = texts.into_iter().rev();
    inner_first.fold(below, |below, text| Some(over(below, text)))
}

/// Escapes every control character except newlines and tabs, and every character that changes how the
/// text around it is drawn. They become text such as `\x1b` or `\u{202e}`. heph escapes the same
/// characters in every text of a plugin.
fn escape(text: &mut String) {
    let acts = |c| {
        matches!(
            c,
            '\0'..='\x08'
                | '\x0b'..='\x1f'
                | '\x7f'..='\u{9f}'
                | '\u{61c}'
                | '\u{200e}'
                | '\u{200f}'
                | '\u{2028}'..='\u{202e}'
                | '\u{2066}'..='\u{2069}'
                | '\u{feff}'
        )
    };
    if !text.contains(acts) {
        return;
    }
    let mut out = String::with_capacity(text.len() + 8);
    for c in text.chars() {
        let written = match c {
            c if !acts(c) => out.write_char(c),
            c if c.is_ascii() => write!(out, "\\x{:02x}", u32::from(c)),
            c => write!(out, "\\u{{{:x}}}", u32::from(c)),
        };
        // Writing to a `String` cannot fail.
        written.unwrap_or_default();
    }
    *text = out;
}

/// Cuts an error to its limits: the number of texts, and the length of all of them together, with
/// those of the arm. A single text has no limit of its own, because it may be the whole output of a
/// compiler.
fn cut<M: ErrorMessage>(parts: &mut Parts<M::Typed>) {
    let Parts {
        frames,
        typed,
        causes,
    } = parts;
    cut_list(frames, ERROR_FRAMES_MAX);
    cut_list(causes, ERROR_CAUSES_MAX);
    let mut words = typed.as_mut().map(M::words).unwrap_or_default();
    words.texts.extend(frames.iter_mut().chain(causes));
    cut_together(words);
}

/// Cuts the longest of the texts until all of them fit.
fn cut_together(Words { texts, whole }: Words<'_>) {
    let left = ERROR_TEXT_MAX_BYTES.saturating_sub(whole);
    let lengths = texts.iter().map(|text| text.len()).collect();
    let Some(longest) = longest_text(lengths, left) else {
        return;
    };
    for text in texts {
        cut_text(text, longest);
    }
}

/// Keeps the outer and the inner texts, and puts a text between them that says how many are gone.
fn cut_list(texts: &mut Vec<String>, max: usize) {
    if texts.len() <= max {
        return;
    }
    let outer = max / 2;
    let inner = texts.len() - (max - outer - 1);
    let gone = format!("{ELLIPSIS} {} more errors {ELLIPSIS}", inner - outer);
    texts.splice(outer..inner, [gone]);
}

/// How long a text may be so that all of them fit into `left` bytes, or `None` if they fit already.
/// The long texts share the bytes that the short ones leave.
fn longest_text(mut lengths: Vec<usize>, mut left: usize) -> Option<usize> {
    lengths.sort_unstable();
    let count = lengths.len();
    for (shorter, length) in lengths.into_iter().enumerate() {
        let share = left / (count - shorter);
        if length > share {
            return Some(share);
        }
        left -= length;
    }
    None
}

/// Cuts the middle out of a text, and keeps its start and its end.
fn cut_text(text: &mut String, max: usize) {
    if text.len() <= max {
        return;
    }
    let half = max.saturating_sub(ELLIPSIS.len()) / 2;
    let end = text.split_off(text.ceil_char_boundary(text.len() - half));
    text.truncate(text.floor_char_boundary(half));
    text.push_str(ELLIPSIS);
    text.push_str(&end);
}

#[cfg(test)]
mod tests;
