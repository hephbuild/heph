//! Converts heph's own Rust types to and from the messages of the plugin
//! protocol ([`crate::protocol::pb`]) at its newest protocol number. The
//! conversions between two numbers are in `src/revs`. A message of an older
//! number goes through them before it gets here. Both sides of a connection use
//! these functions, and none of them needs a session.
//!
//! `proto/protocol/*.proto` says what each message means, and what its absent
//! fields mean. The functions here follow these rules:
//!
//! - **A forgotten field does not compile.** Both types are taken apart without
//!   `..` and built without a default. So a new field on either side stops the
//!   build here until somebody decides how it crosses. The arms of an enum are
//!   listed for the same reason.
//! - **Nothing is guessed.** A required field that is missing, a value that is
//!   not known, and a number out of range are errors. Each error names the field
//!   as `Message.field`.
//! - **A value that goes out and comes back is equal.** It is equal to the byte
//!   wherever a cache key covers it. Every map of a message is sorted by its keys.
//!
//! These functions do not look for unknown fields, or for arms of a feature that
//! is off. The session checks for them with [`crate::codec::Message::incoming`]
//! before anything here runs.
//!
//! In a plugin author's build heph's types are `#[non_exhaustive]`, so code here
//! cannot take one apart without `..` or build one with a literal.
//! `take_apart!`, `variant!` and `made!` handle that build. In heph's own build,
//! which has the feature `in-tree`, they enforce the first rule above. A `match`
//! has an arm for the rest under `cfg(not(feature = "in-tree"))`. That arm is
//! never reached, because whoever adds a variant builds this with the feature.

/// `let Type { every, field } = value;`
macro_rules! take_apart {
    (let $ty:ident { $($field:ident $(: $pat:pat)?),* $(,)? } = $value:expr) => {
        #[cfg(feature = "in-tree")]
        let $ty { $($field $(: $pat)?),* } = $value;
        #[cfg(not(feature = "in-tree"))]
        let $ty { $($field $(: $pat)?,)* .. } = $value;
    };
}

/// The pattern `Enum::Variant { every, field }`. To build a variant, call its
/// constructor, which names every field too.
#[cfg(feature = "in-tree")]
macro_rules! variant {
    ($enum:ident::$variant:ident { $($field:ident $(: $pat:pat)?),* $(,)? }) => {
        $enum::$variant { $($field $(: $pat)?),* }
    };
}
#[cfg(not(feature = "in-tree"))]
macro_rules! variant {
    ($enum:ident::$variant:ident { $($field:ident $(: $pat:pat)?),* $(,)? }) => {
        $enum::$variant { $($field $(: $pat)?,)* .. }
    };
}

/// `Type { every: field }`, made by the constructor `Type::new(every: field)`
/// and then `{ the: others }`.
///
/// It proves that each field is named. It does not prove that an argument fills
/// the field whose name it has here. Two arguments of one type can be swapped,
/// and only a round trip shows that.
macro_rules! made {
    (@value $field:ident) => { $field };
    (@value $field:ident $value:expr) => { $value };
    ($ty:ident::$new:ident($($arg:ident $(: $given:expr)?),* $(,)?)) => {{
        let made = $ty::$new($(made!(@value $arg $($given)?)),*);
        #[cfg(feature = "in-tree")]
        let $ty { $($arg: _),* } = &made;
        made
    }};
    ($ty:ident::$new:ident($($arg:ident $(: $given:expr)?),* $(,)?)
        { $($field:ident $(: $value:expr)?),* $(,)? }
    ) => {{
        let mut made = $ty::$new($(made!(@value $arg $($given)?)),*);
        $(made.$field = made!(@value $field $($value)?);)*
        #[cfg(feature = "in-tree")]
        let $ty { $($arg: _,)* $($field: _),* } = &made;
        made
    }};
}

pub mod addr;
pub mod asset;
pub mod backend;
pub mod credential;
pub mod def;
pub mod diag;
pub mod event;
pub mod function;
pub mod input;
pub mod network_check;
pub mod run;
pub mod runner;
pub mod spec;
pub mod value;

use anyhow::{Context as _, bail};
use buffa::{EnumValue, Enumeration, MessageField, ProtoBox};

/// A field that the schema requires.
fn required<T>(v: Option<T>, field: &'static str) -> anyhow::Result<T> {
    v.with_context(|| missing(field))
}

/// A message that the schema requires.
fn required_msg<T: Default, P: ProtoBox<T>>(
    v: MessageField<T, P>,
    field: &'static str,
) -> anyhow::Result<T> {
    required(v.into_option(), field)
}

/// A text that the schema requires and calls "never empty".
fn not_empty(v: Option<String>, field: &'static str) -> anyhow::Result<String> {
    let v = required(v, field)?;
    if v.is_empty() {
        bail!("{field} is empty");
    }
    Ok(v)
}

/// A message that the schema requires, converted by `f`.
fn from_msg<T: Default, P: ProtoBox<T>, U>(
    v: MessageField<T, P>,
    field: &'static str,
    f: impl FnOnce(T) -> anyhow::Result<U>,
) -> anyhow::Result<U> {
    f(required_msg(v, field)?).context(field)
}

/// The rule for every relative path of the schema (the header of
/// `value.proto`). The path of a directory may end in a `/`, which the caller
/// removes first.
fn check_relative(path: &str, field: &'static str) -> anyhow::Result<()> {
    if path.split('/').any(|part| matches!(part, "" | "." | "..")) {
        bail!("{field} is {path:?}, and a relative path has no empty part, no `.` and no `..`");
    }
    Ok(())
}

/// The rule for a path that an author may have written: it is relative and never
/// leaves the workspace. `./x`, `a//b`, `a/../b` and `x/` pass. They cross
/// unchanged, because a key may hold the text. heph applies the same rule when it
/// collects the files (`check_declared_path` of `driver-support`).
fn check_inside(path: &[u8], field: &'static str) -> anyhow::Result<()> {
    let mut depth = Some(0_usize);
    for part in path.split(|b| *b == b'/') {
        depth = match part {
            b"" | b"." => depth,
            b".." => depth.and_then(|d| d.checked_sub(1)),
            _ => depth.map(|d| d.saturating_add(1)),
        };
    }
    if path.starts_with(b"/") || depth.is_none() {
        bail!(
            "{field} is {:?}, and it is relative and stays in the workspace",
            String::from_utf8_lossy(path)
        );
    }
    Ok(())
}

/// The error for a missing field. An enum's value 0 gets the same error, because
/// the schema treats it as an absent value.
fn missing(field: &'static str) -> String {
    format!("{field} is missing")
}

/// A value of a closed enum that this build knows. The caller's `match` still has
/// an arm for the enum's value 0, and answers it with [`missing`].
pub(crate) fn known<E: Enumeration>(v: EnumValue<E>, field: &'static str) -> anyhow::Result<E> {
    match v {
        EnumValue::Known(e) => Ok(e),
        EnumValue::Unknown(n) => bail!("{field} has the value {n}, which is unknown"),
    }
}

/// A value of a closed enum that the schema requires.
fn required_enum<E: Enumeration>(
    v: Option<EnumValue<E>>,
    field: &'static str,
) -> anyhow::Result<E> {
    known(required(v, field)?, field)
}

/// For a text that is empty in heph's type when there is none. The schema leaves
/// the field out instead.
fn unless_empty(s: &str) -> Option<String> {
    (!s.is_empty()).then(|| s.to_owned())
}

/// Converts each item. An error says which item failed, counted from 0.
///
/// The list has room for the items and no more, because heph keeps the lists of
/// every target. A `collect` into a `Result` would grow it by doubling.
fn each<T, U>(
    items: impl IntoIterator<Item = T>,
    field: &'static str,
    mut f: impl FnMut(T) -> anyhow::Result<U>,
) -> anyhow::Result<Vec<U>> {
    let items = items.into_iter();
    let mut all = Vec::with_capacity(items.size_hint().0);
    for (i, item) in items.enumerate() {
        all.push(f(item).with_context(|| format!("{field}[{i}]"))?);
    }
    Ok(all)
}

/// Fails if a name is there twice, where the schema allows it once.
fn once<'a>(names: impl IntoIterator<Item = &'a str>, field: &'static str) -> anyhow::Result<()> {
    let mut seen = std::collections::BTreeSet::new();
    for name in names {
        if !seen.insert(name) {
            bail!("{field} has {name:?} twice");
        }
    }
    Ok(())
}

#[cfg(test)]
mod testing {
    use crate::feature::Features;
    use buffa::Message;

    /// `m` as its receiver reads it. It goes through bytes, and through the check
    /// that a session makes first, with every feature on.
    pub fn sent<M: Message + crate::codec::Message>(m: &M) -> M {
        let got = M::decode_from_slice(&m.encode_to_vec()).expect("decodes");
        got.incoming(&Features::new(crate::protocol::features::ALL, |_| None))
            .expect("passes the check");
        got
    }

    /// `result` failed, and its whole chain reads `says`.
    #[track_caller]
    pub fn refused<T>(result: anyhow::Result<T>, says: &str) {
        let e = result.err().expect(says);
        assert_eq!(format!("{e:#}"), says);
    }
}
