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
mod kind;
#[cfg(feature = "unstable-relay")]
mod relay;
mod tree;

pub use adapter::{Adapter, AdapterInfo, RequiresError};
pub use asset::GuestAsset;
pub use components::Components;
pub use guest::{Guest, GuestFiles, WalkIgnore};
pub use kind::ComponentKind;
#[cfg(feature = "unstable-relay")]
pub use relay::{GuestEnd, HephEnd, Relay, RelayInfo};
pub use tree::{FileDigest, NoSuchFile, PluginTree, VerifiedFile};

/// For heph and the SDK alone.
#[doc(hidden)]
pub use {
    adapter::AdapterHost, adapter::check_summary, asset::Directory, components::ComponentParts,
};
