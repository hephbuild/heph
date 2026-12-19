//! The result of executing a target: the artifacts it produced. This is the
//! data the engine hands back and that `ProviderExecutor` returns; the cache
//! read/compute machinery that builds it stays in the engine.

use hcore::hartifactcontent::Content;
use std::sync::Arc;

/// What a dependent can see of an artifact, and so how it reaches a
/// dependent's cache key.
///
/// Exhaustive on purpose: a new kind changes what a key means, so it comes
/// with a key-format bump, and every `match` over it in key code must decide
/// what the new kind keys. A plugin that matches on it breaks at compile time
/// then, which is the intended prompt.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Hash, PartialOrd, Ord)]
pub enum MetaKind {
    /// An artifact of an output group: keyed by a dependent that selected
    /// its group, or that selected none.
    Output,
    /// A support file: keyed by every hashed dependent, whatever it selected.
    Support,
    /// A hashout whose group and type its producer did not know (a plugin-side
    /// result). It can never reach a key: keying one is an error.
    Opaque,
}

/// One artifact of a target's revision, as its dependents' keys see it.
///
/// `#[non_exhaustive]`: build one with [`ArtifactMeta::output`],
/// [`ArtifactMeta::support`] or [`ArtifactMeta::opaque`].
#[derive(Debug, Clone, PartialEq, Eq)]
#[non_exhaustive]
pub struct ArtifactMeta {
    pub hashout: String,
    /// The output group the artifact belongs to. Empty for an
    /// [`MetaKind::Opaque`] entry.
    pub group: String,
    pub kind: MetaKind,
}

impl ArtifactMeta {
    /// An artifact of the output group `group`.
    pub fn output(hashout: impl Into<String>, group: impl Into<String>) -> Self {
        Self {
            hashout: hashout.into(),
            group: group.into(),
            kind: MetaKind::Output,
        }
    }

    /// A support file declared under the output group `group`.
    pub fn support(hashout: impl Into<String>, group: impl Into<String>) -> Self {
        Self {
            hashout: hashout.into(),
            group: group.into(),
            kind: MetaKind::Support,
        }
    }

    /// A hashout whose group and type are unknown to whoever built it: what a
    /// plugin-side result carries. Never keyed.
    pub fn opaque(hashout: impl Into<String>) -> Self {
        Self {
            hashout: hashout.into(),
            group: String::new(),
            kind: MetaKind::Opaque,
        }
    }
}

#[derive(Clone, Default)]
pub struct EResult {
    pub artifacts: Vec<Arc<dyn Content>>,
    /// Auxiliary artifacts a dependent target materializes into its sandbox
    /// without surfacing in SRC/list env routing. Sourced from the producing
    /// target's `support_files` declaration; never filtered by output group.
    pub support_artifacts: Vec<Arc<dyn Content>>,
    /// Every Output and SupportFile of the revision, whatever this caller
    /// selected: what a dependent's key folds (each dependent keeps the
    /// entries its selection sees). Built once per revision and shared.
    pub artifacts_meta: Arc<[ArtifactMeta]>,
}
