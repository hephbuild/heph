//! The result of executing a target: the artifacts it produced. This is the
//! data the engine hands back and that `ProviderExecutor` returns; the cache
//! read/compute machinery that builds it stays in the engine.

use anyhow::Context as _;
use hcore::hartifactcontent::Content;
use std::sync::Arc;

/// What a dependent can see of an artifact, and so how it reaches a
/// dependent's cache key.
///
/// A new kind changes what a key means, so it comes with a key-format bump, and
/// every `match` over it in heph's key code must decide what the new kind keys:
/// inside heph's tree none has a `_` arm. A plugin's has one, and no key is made
/// there.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Hash, PartialOrd, Ord)]
#[cfg_attr(not(feature = "in-tree"), non_exhaustive)]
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
#[cfg_attr(not(feature = "in-tree"), non_exhaustive)]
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

impl EResult {
    pub fn new(
        artifacts: Vec<Arc<dyn Content>>,
        support_artifacts: Vec<Arc<dyn Content>>,
        artifacts_meta: impl Into<Arc<[ArtifactMeta]>>,
    ) -> Self {
        Self {
            artifacts,
            support_artifacts,
            artifacts_meta: artifacts_meta.into(),
        }
    }

    /// The output group of each of `artifacts`, all of them of groups that
    /// `among` holds for. `artifacts_meta` has it, in an order of its own and
    /// also for outputs that are not among them: the hash says which is which.
    pub fn output_groups(&self, among: impl Fn(&str) -> bool) -> anyhow::Result<Vec<&str>> {
        let metas = self.artifacts_meta.iter();
        let mut left: Vec<&ArtifactMeta> = metas
            .filter(|m| m.kind == MetaKind::Output && among(&m.group))
            .collect();
        // Mostly the first that is left is the one.
        left.reverse();
        let groups = self.artifacts.iter().map(|content| {
            let hashout = content.hashout().ok();
            let found = left
                .iter()
                .rposition(|meta| Some(&meta.hashout) == hashout.as_ref());
            if let Some(found) = found {
                return Ok(left.remove(found).group.as_str());
            }
            // No hash, but there is no doubt either.
            let meta = left.last().filter(|_| hashout.is_none());
            let meta = meta.filter(|meta| left.iter().all(|other| other.group == meta.group));
            meta.map(|meta| meta.group.as_str())
                .context("heph does not know which output group an artifact belongs to")
        });
        groups.collect()
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use hcore::hartifactcontent::WalkEntry;

    struct Hashed(Option<&'static str>);

    impl Content for Hashed {
        fn reader(&self) -> anyhow::Result<Box<dyn std::io::Read>> {
            Ok(Box::new(std::io::empty()))
        }

        fn walk(&self) -> anyhow::Result<Box<dyn Iterator<Item = anyhow::Result<WalkEntry>> + '_>> {
            Ok(Box::new(std::iter::empty()))
        }

        fn hashout(&self) -> anyhow::Result<String> {
            Ok(self.0.context("no hash")?.to_owned())
        }
    }

    /// heph lists what it passes through before what it caches, and a merged target's outputs also
    /// where nobody chose them.
    #[test]
    fn an_artifact_has_the_group_of_its_hash() {
        let among = |chosen: &str, hashes: &[Option<&'static str>], metas: &[(&str, &str)]| {
            let contents = hashes.iter().map(|&hash| Arc::new(Hashed(hash)) as _);
            let metas = metas.iter().map(|(hash, group)| match *group {
                "support" => ArtifactMeta::support(*hash, ""),
                group => ArtifactMeta::output(*hash, group),
            });
            let result = EResult {
                artifacts: contents.collect(),
                support_artifacts: Vec::new(),
                artifacts_meta: metas.collect(),
            };
            let groups = result.output_groups(|group| chosen.contains(group));
            let groups = groups.map(|groups| groups.join(","));
            groups.map_err(|why| why.to_string())
        };
        let of = |hashes: &[_], metas: &[_]| among("xyz", hashes, metas);
        let (a, b, none) = (Some("a"), Some("b"), None);
        let metas = [("a", "x"), ("s", "support"), ("b", "y"), ("a", "z")];
        assert_eq!(of(&[a, b, a], &metas).as_deref(), Ok("x,y,z"));
        assert_eq!(of(&[b, a], &metas).as_deref(), Ok("y,x"));
        // The same bytes are in a group that nobody chose.
        assert_eq!(among("yz", &[b, a], &metas).as_deref(), Ok("y,z"));
        assert_eq!(
            of(&[a, none], &[("a", "x"), ("b", "y")]).as_deref(),
            Ok("x,y")
        );
        let unknown = Err("heph does not know which output group an artifact belongs to");
        assert_eq!(
            of(&[none], &metas).as_deref().map_err(|e| e.as_str()),
            unknown
        );
        assert_eq!(
            of(&[Some("s")], &metas).as_deref().map_err(|e| e.as_str()),
            unknown
        );
    }
}
