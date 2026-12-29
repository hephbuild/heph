//! What the author of a plugin host writes against.
//!
//! A host runs other plugins, its guests: a guest's manifest names the host in `host`. An author
//! implements [`Adapter`], which turns the files of a [`Guest`] into [`Components`].
//!
//! It goes into every plugin that is written with `plugin-sdk`, so it has nothing of heph's own side.

mod adapter;
mod asset;
mod components;
mod guest;
mod hashed;
mod kind;
mod tree;

pub use adapter::{Adapter, AdapterInfo, RequiresError, Revision};
pub use asset::GuestAsset;
pub use components::{Components, GuestCode};
pub use guest::{Guest, GuestFiles, WalkIgnore};
pub use kind::ComponentKind;
pub use tree::{FileDigest, NoSuchFile, PluginTree, VerifiedFile};

/// For heph and the SDK alone.
#[doc(hidden)]
pub use {
    adapter::AdapterHost, adapter::check_lengths, asset::Directory, components::ComponentParts,
};
