//! The references of a message, typed by which side they belong to.

use super::{Line, Remote};
use crate::link::{self, Ref};
use crate::positions;
use anyhow::Context;
use std::sync::Arc;

/// The objects that a message names by position. Those that are left when it is dropped are ended.
#[derive(Debug, Default)]
pub struct Refs {
    entries: link::Refs,
    /// The line that the references came in over. `None` for references that this side sends.
    line: Option<Line>,
}

impl Refs {
    pub(super) fn arrived(entries: link::Refs, line: &Line) -> Self {
        let line = (!entries.is_empty()).then(|| line.clone());
        Self { entries, line }
    }

    pub(super) fn into_entries(self) -> link::Refs {
        self.entries
    }

    /// Lets the other side call an object of this side. Returns the position, for the field that names
    /// the object.
    pub fn push(&mut self, own: Own) -> u32 {
        self.entries.push(Ref::Local(own.0))
    }

    /// Gives an object back to the side it belongs to, as a value and not to be called.
    pub fn give_back(&mut self, remote: Remote) -> anyhow::Result<u32> {
        let remote = remote.into_link().context("giving an object back")?;
        Ok(self.entries.push(Ref::Remote(remote)))
    }

    /// Takes the other side's object at `position`. It can be taken only once.
    pub fn take(&mut self, position: Option<u32>) -> anyhow::Result<Remote> {
        let position = position.context("the message names no object")?;
        let remote = self.entries.take_remote(position)?;
        let line = self.line.clone();
        let line = line.context("the message was not received")?;
        Ok(Remote::object(remote, line.holding_root()?))
    }

    /// Takes the object of this side at `position`, which came back. It can be taken only once.
    pub fn take_own(&mut self, position: Option<u32>) -> anyhow::Result<Own> {
        let position = position.context("the message names no object")?;
        Ok(Own(self.entries.take_local(position)?))
    }
}

impl From<Own> for Refs {
    /// The object gets position 0.
    fn from(own: Own) -> Self {
        [own].into_iter().collect()
    }
}

impl FromIterator<Own> for Refs {
    fn from_iter<I: IntoIterator<Item = Own>>(own: I) -> Self {
        let entries = own.into_iter().map(|own| Ref::Local(own.0)).collect();
        let line = None;
        Self { entries, line }
    }
}

impl positions::Refs for Refs {
    fn len(&self) -> usize {
        self.entries.len()
    }

    fn arrange(self, positions: &[usize]) -> Self {
        Self {
            entries: self.entries.arrange(positions),
            line: self.line,
        }
    }
}

/// An object of this side that the other side may call. A clone is the same object. It is dropped
/// once neither side holds it.
#[derive(Clone)]
pub struct Own(pub(super) Arc<dyn link::Object>);

impl Own {
    /// Whether both are the same object. It is for checking an object that came back.
    pub fn is(&self, other: &Self) -> bool {
        std::ptr::addr_eq(Arc::as_ptr(&self.0), Arc::as_ptr(&other.0))
    }

    /// The object in the form that a link takes as its root object.
    pub fn into_object(self) -> Arc<dyn link::Object> {
        self.0
    }
}

/// Makes a root object, which a session made for a link, into one that is sent as a reference
/// instead. It is for the root of a guest, and for heph's root for a guest.
impl From<Arc<dyn link::Object>> for Own {
    fn from(object: Arc<dyn link::Object>) -> Self {
        Self(object)
    }
}

impl std::fmt::Debug for Own {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        f.write_str("Own")
    }
}
