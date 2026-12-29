//! What the author of a plugin host writes against.

mod kind;
mod tree;

pub use kind::ComponentKind;
pub use tree::{FileDigest, PluginTree, VerifiedFile};
