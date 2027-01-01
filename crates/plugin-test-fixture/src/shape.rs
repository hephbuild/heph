//! What the plain form of every type can hold, as data. The macros of
//! [`crate::plain`] generate it beside the conversions, so the shape of a type
//! cannot differ from what is recorded of it. The conformance tests compare the
//! recordings with it to find what no scenario covers.

use crate::plain::Plain;
use hcore::htvalue::Value;
use hcore::htvalue::signature::ParamType;
use hmodel::htaddr::Addr;
use hmodel::htmatcher::Matcher;
use hmodel::htpkg::PkgBuf;
use hplugin::driver::outputartifact::{Content, ContentFile, ContentPath, ContentRaw};
use hplugin::driver::targetdef::{Entrypoint, RawDef, Workdir};
use hplugin::driver::{Demand, MaxAgeLocal, Resources, Timeout, sandbox};
use hplugin::provider::{CallArgs, ListedFacts, SpecSource};
use serde_json::Value as Json;
use std::borrow::Cow;
use std::collections::{BTreeMap, BTreeSet, HashMap};
use std::path::PathBuf;
use std::sync::Arc;

/// Fields, by the name they are recorded under.
pub type Fields = Vec<(&'static str, Shape)>;

/// Reads a type's plain form and writes it again.
pub type Again = fn(&Json) -> anyhow::Result<Json>;

pub enum Shape {
    /// Always `null`.
    Nothing,
    /// Text, bytes or a number.
    Leaf,
    /// A value with no empty form.
    Solid,
    Bool,
    Opt(Box<Shape>),
    List(Box<Shape>),
    Map(Box<Shape>),
    Pair(Box<(Shape, Shape)>),
    /// [`Value`]'s own form.
    Value,
    Fields(Fields),
    /// Fields that are left out where they have no value.
    Sparse(Fields),
    /// One of [`Shape::Fields`] that a later protocol number added. It is left out where it is not
    /// known, so that the recordings of the older numbers stay as they are.
    Late(Box<Shape>),
    /// An enum's arms. An arm without a body has `None`.
    Arms(Vec<(&'static str, Option<Shape>)>),
    /// A type. It has a name because some types contain themselves. The last
    /// field reads the type, where a script can write it.
    Named(&'static str, fn() -> Shape, Option<Again>),
}

pub trait Shaped {
    fn shape() -> Shape;
    /// The shape of a list of these.
    fn list_shape() -> Shape {
        Shape::List(Box::new(Self::shape()))
    }
}

/// See [`Again`].
pub(crate) fn again<T: Plain>(j: &Json) -> anyhow::Result<Json> {
    Ok(T::from_plain(j)?.to_plain())
}

/// The shape of the field that `_get` reads.
pub(crate) fn field<T, F: Shaped>(_get: fn(&T) -> &F) -> Shape {
    F::shape()
}

/// The shape of what `_get` finds in one arm.
pub(crate) fn body<T, F: Shaped>(_get: fn(&T) -> Option<&F>) -> Shape {
    F::shape()
}

/// Fields written out: `{ "name": Type }`.
#[macro_export]
macro_rules! fields {
    ($($name:literal: $t:ty),* $(,)?) => {
        $crate::shape::Shape::Fields(vec![
            $(($name, <$t as $crate::shape::Shaped>::shape())),*
        ])
    };
}
pub use fields;

macro_rules! shapes {
    ($($shape:expr => $($t:ty),+;)*) => {$($(
        impl Shaped for $t {
            fn shape() -> Shape {
                $shape
            }
        }
    )+)*};
}
shapes! {
    Shape::Leaf => String, Cow<'static, str>, u16, u32, u64, usize, i32, i64, f64, PathBuf,
        std::ffi::OsString, std::time::Duration, Resources, Demand;
    // What the JSON contains is defined by the plugin that wrote it.
    Shape::Leaf => Json;
    // Not `Solid`: the root package is the empty text.
    Shape::Leaf => PkgBuf;
    Shape::Solid => Addr, Timeout, MaxAgeLocal;
    Shape::Leaf => Arc<dyn RawDef>;
    Shape::Bool => bool;
    Shape::Value => Value;
    String::list_shape() => BTreeSet<String>;
    ParamType::shape() => Box<ParamType>;
    Matcher::shape() => Box<Matcher>;
}

/// Types whose plain form is written by hand.
macro_rules! by_hand {
    ($($t:ident: $shape:expr;)*) => {$(
        impl Shaped for $t {
            fn shape() -> Shape {
                Shape::Named(stringify!($t), || $shape, Some(again::<Self>))
            }
        }
    )*};
}
use hplugin::driver::sandbox::Sandbox;
by_hand! {
    Sandbox: fields! {
        "tools": Vec<sandbox::Tool>,
        "deps": Vec<sandbox::Dep>,
        "env": HashMap<String, sandbox::Env>,
    };
    SpecSource: Shape::Fields(vec![
        ("file", Shape::Leaf),
        ("call", u32::list_shape()),
        ("evaluated", Shape::Opt(Box::new(
            fields! { "content": Vec<u8>, "args": CallArgs },
        ))),
    ]);
    ListedFacts: Shape::Fields(vec![
        ("labels", Option::<Vec<String>>::shape()),
        ("driver", Option::<String>::shape()),
        ("has_codegen", Option::<bool>::shape()),
        ("attach_hint", Option::<Vec<String>>::shape()),
        ("family", Option::<bool>::shape()),
        ("has_copy", Shape::Late(Box::new(bool::shape()))),
    ]);
    Entrypoint: fields! { "accepts_args": bool, "workdir": Workdir, "offers_pty": bool };
    Content: Shape::Arms(vec![
        ("File", Some(ContentFile::shape())),
        ("Raw", Some(ContentRaw::shape())),
        ("TarPath", Some(ContentPath::shape())),
        ("CpioPath", Some(ContentPath::shape())),
        ("View", None),
        ("InProcess", None),
    ]);
}

impl Shaped for u8 {
    fn shape() -> Shape {
        Shape::Leaf
    }
    fn list_shape() -> Shape {
        Shape::Leaf
    }
}

impl<T: Shaped> Shaped for Option<T> {
    fn shape() -> Shape {
        Shape::Opt(Box::new(T::shape()))
    }
}

impl<T: Shaped> Shaped for Vec<T> {
    fn shape() -> Shape {
        T::list_shape()
    }
}

impl<T: Shaped> Shaped for Arc<T> {
    fn shape() -> Shape {
        T::shape()
    }
}

impl<A: Shaped, B: Shaped> Shaped for (A, B) {
    fn shape() -> Shape {
        Shape::Pair(Box::new((A::shape(), B::shape())))
    }
}

impl<T: Shaped> Shaped for BTreeMap<String, T> {
    fn shape() -> Shape {
        Shape::Map(Box::new(T::shape()))
    }
}

impl<T: Shaped> Shaped for HashMap<String, T> {
    fn shape() -> Shape {
        Shape::Map(Box::new(T::shape()))
    }
}
