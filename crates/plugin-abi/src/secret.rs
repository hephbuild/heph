//! What debug output shows of a field marked `(heph.secret)`: that it is there and how long it is,
//! never what is in it. It shows the keys of a map. It shows nothing of a message, a number or an
//! enum.
//!
//! The generated `Debug` of a message wraps such a field in [`Shown`]. A type without [`Hide`] does
//! not compile there, so no form of a field can be forgotten.

use buffa::{
    EnumValue, Enumeration, MapView, MessageField, MessageFieldView, ProtoBox, RepeatedView,
};
use std::collections::BTreeMap;
use std::fmt::{Debug, Formatter, Result};

/// A secret, in debug output.
pub struct Shown<'a, T: ?Sized>(pub &'a T);

impl<T: Hide + ?Sized> Debug for Shown<'_, T> {
    fn fmt(&self, f: &mut Formatter<'_>) -> Result {
        self.0.hide(f)
    }
}

/// How a value is shown where it may not be. The generator implements it, with this body, for the
/// messages that a secret field holds.
pub trait Hide {
    fn hide(&self, f: &mut Formatter<'_>) -> Result {
        f.write_str("[secret]")
    }
}

macro_rules! hide {
    ($($type:ty),*) => { $(impl Hide for $type {})* };
}
hide!(bool, i32, i64, u32, u64, f32, f64);
impl<E: Enumeration> Hide for EnumValue<E> {}

impl Hide for [u8] {
    fn hide(&self, f: &mut Formatter<'_>) -> Result {
        write!(f, "[secret, {} bytes]", self.len())
    }
}

impl Hide for str {
    fn hide(&self, f: &mut Formatter<'_>) -> Result {
        self.as_bytes().hide(f)
    }
}

impl Hide for String {
    fn hide(&self, f: &mut Formatter<'_>) -> Result {
        self.as_bytes().hide(f)
    }
}

impl Hide for Vec<u8> {
    fn hide(&self, f: &mut Formatter<'_>) -> Result {
        self.as_slice().hide(f)
    }
}

impl<T: Hide + ?Sized> Hide for &T {
    fn hide(&self, f: &mut Formatter<'_>) -> Result {
        (**self).hide(f)
    }
}

impl<T: Hide> Hide for Box<T> {
    fn hide(&self, f: &mut Formatter<'_>) -> Result {
        (**self).hide(f)
    }
}

impl<T: Hide> Hide for Option<T> {
    fn hide(&self, f: &mut Formatter<'_>) -> Result {
        self.as_ref().map(Shown).fmt(f)
    }
}

impl<T: Hide + Default, P: ProtoBox<T>> Hide for MessageField<T, P> {
    fn hide(&self, f: &mut Formatter<'_>) -> Result {
        self.as_option().map(Shown).fmt(f)
    }
}

impl<V: Hide> Hide for MessageFieldView<V> {
    fn hide(&self, f: &mut Formatter<'_>) -> Result {
        self.as_option().map(Shown).fmt(f)
    }
}

impl<T: Hide> Hide for Vec<T> {
    fn hide(&self, f: &mut Formatter<'_>) -> Result {
        f.debug_list().entries(self.iter().map(Shown)).finish()
    }
}

impl<T: Hide> Hide for RepeatedView<'_, T> {
    fn hide(&self, f: &mut Formatter<'_>) -> Result {
        f.debug_list().entries(self.iter().map(Shown)).finish()
    }
}

impl<K: Debug, V: Hide> Hide for BTreeMap<K, V> {
    fn hide(&self, f: &mut Formatter<'_>) -> Result {
        let entries = self.iter().map(|(key, value)| (key, Shown(value)));
        f.debug_map().entries(entries).finish()
    }
}

impl<K: Debug, V: Hide> Hide for MapView<'_, K, V> {
    fn hide(&self, f: &mut Formatter<'_>) -> Result {
        let entries = self.iter().map(|(key, value)| (key, Shown(value)));
        f.debug_map().entries(entries).finish()
    }
}
