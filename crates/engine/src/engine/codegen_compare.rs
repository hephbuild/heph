//! Comparing a codegen target's files with the workspace tree.
//!
//! [`Generated::diff`] is the only code that decides whether a file differs
//! from the tree. The write-back and the frozen check use it. So does a cache
//! hit, which first asks whether the write-back would do anything at all
//! ([`Compared::of`]).

use crate::engine::driver::targetdef::TargetDef;
use crate::engine::driver::targetdef::path::CodegenMode;
use crate::engine::local_cache::ManifestArtifactType;
use crate::engine::result::{ResultArtifact, codegen_group_modes, codegen_rel};
use anyhow::Context as _;
use hcore::hartifactcontent::{WalkEntry, WalkEntryKind};
use std::os::unix::fs::PermissionsExt as _;
use std::path::{Path, PathBuf};

/// One entry of a codegen output, read whole.
pub(crate) enum Generated {
    File { bytes: Vec<u8>, x: bool },
    Symlink(PathBuf),
}

/// How the tree differs from a [`Generated`] entry.
#[derive(Debug, Default)]
pub(crate) struct EntryDiff {
    /// The bytes, or a symlink's target.
    pub content: bool,
    /// The exec bit. It is part of the (content, exec bit) hash `@heph/fs`
    /// gives a file, so a difference in it alone is a real one.
    pub exec: bool,
    /// The tree file's bytes, empty when it has none.
    pub old: Vec<u8>,
}

impl EntryDiff {
    pub(crate) fn any(&self) -> bool {
        self.content || self.exec
    }
}

impl Generated {
    pub(crate) fn read(path: &Path, kind: WalkEntryKind) -> anyhow::Result<Self> {
        Ok(match kind {
            WalkEntryKind::File { mut data, x, .. } => {
                let mut bytes = Vec::new();
                std::io::Read::read_to_end(&mut data, &mut bytes)
                    .with_context(|| format!("read generated file {path:?}"))?;
                Self::File { bytes, x }
            }
            WalkEntryKind::Symlink { target } => Self::Symlink(target),
        })
    }

    /// How the tree differs from this entry at `dest`.
    ///
    /// The write-back replaces whatever it cannot read. A frozen check only
    /// reports: a missing file counts as an empty one, a file it cannot read is
    /// an error, and symlinks are skipped.
    pub(crate) fn diff(&self, dest: &Path, frozen: bool) -> anyhow::Result<EntryDiff> {
        match self {
            Self::File { bytes, x } => {
                let old = match std::fs::read(dest) {
                    Ok(old) => Some(old),
                    Err(_) if !frozen => None,
                    Err(e) if e.kind() == std::io::ErrorKind::NotFound => Some(Vec::new()),
                    Err(e) => {
                        return Err(e)
                            .with_context(|| format!("read tree file {dest:?} for frozen check"));
                    }
                };
                let exec =
                    std::fs::metadata(dest).is_ok_and(|m| m.permissions().mode() & 0o111 != 0);
                Ok(EntryDiff {
                    content: old.as_ref() != Some(bytes),
                    exec: exec != *x,
                    old: old.unwrap_or_default(),
                })
            }
            Self::Symlink(_) if frozen => Ok(EntryDiff::default()),
            Self::Symlink(target) => Ok(EntryDiff {
                content: !std::fs::read_link(dest).is_ok_and(|now| now == *target),
                ..Default::default()
            }),
        }
    }
}

/// What a write-back would do through a target's `in_place` outputs or, on a
/// frozen run, report of all its codegen outputs.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub(crate) enum Compared {
    /// It would write a file, or report a difference. Also the answer when
    /// nothing was compared.
    Differs,
    /// It would do nothing. This holds for the whole request: the write-back
    /// skips these outputs, so an edit made after the comparison is kept.
    Same,
}

impl Compared {
    /// Compare the `in_place` outputs in `cached` with the tree, or on a
    /// `frozen` run every codegen output, as the write-back would. `skips` says
    /// which paths an `in_place` output leaves to their owner.
    pub(crate) fn of(
        target: &TargetDef,
        cached: &[ResultArtifact],
        root: &Path,
        frozen: bool,
        skips: &dyn Fn(&[u8]) -> anyhow::Result<bool>,
    ) -> anyhow::Result<Self> {
        let modes = codegen_group_modes(target);
        for artifact in cached {
            let group = artifact.group.as_str();
            let in_place = match modes.get(group) {
                Some(CodegenMode::InPlace { .. }) => true,
                Some(_) if frozen => false,
                _ => continue,
            };
            if artifact.r#type != ManifestArtifactType::Output {
                continue;
            }
            let walker = artifact
                .content
                .walk()
                .with_context(|| format!("walk codegen output to compare it: {group}"))?;
            for entry in walker {
                let WalkEntry { path, kind } =
                    entry.with_context(|| format!("read codegen entry to compare it: {group}"))?;
                if frozen && matches!(kind, WalkEntryKind::Symlink { .. }) {
                    continue;
                }
                if in_place && skips(&codegen_rel(root, &path)?)? {
                    continue;
                }
                let generated = Generated::read(&path, kind)?;
                if generated.diff(&root.join(&path), frozen)?.any() {
                    return Ok(Self::Differs);
                }
            }
        }
        Ok(Self::Same)
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    /// The write-back and the frozen check agree on every difference except the
    /// ones that the docs of [`Generated::diff`] name.
    #[test]
    fn an_entry_differs_by_content_or_exec_bit() -> anyhow::Result<()> {
        let root = hcore::fsutil::tempdir()?;
        let at = |name: &str| root.path().join(name);
        std::fs::write(at("same"), "new")?;
        std::fs::write(at("other"), "old")?;
        std::fs::write(at("exec"), "new")?;
        std::fs::set_permissions(at("exec"), std::fs::Permissions::from_mode(0o755))?;
        std::os::unix::fs::symlink("same", at("link"))?;
        let file = |bytes: &str| Generated::File {
            bytes: bytes.into(),
            x: false,
        };
        let link = |to: &str| Generated::Symlink(to.into());
        // (entry, path, differs by content, by exec bit), written then frozen.
        for (new, path, write, frozen) in [
            (file("new"), "same", (false, false), (false, false)),
            (file("new"), "other", (true, false), (true, false)),
            (file("new"), "exec", (false, true), (false, true)),
            (file("new"), "missing", (true, false), (true, false)),
            (file(""), "missing", (true, false), (false, false)),
            (link("same"), "link", (false, false), (false, false)),
            (link("other"), "link", (true, false), (false, false)),
            (link("same"), "missing", (true, false), (false, false)),
        ] {
            for (is_frozen, want) in [(false, write), (true, frozen)] {
                let d = new.diff(&at(path), is_frozen)?;
                assert_eq!((d.content, d.exec), want, "{path} frozen={is_frozen}");
            }
        }
        assert!(file("new").diff(root.path(), true).is_err());
        assert!(file("new").diff(root.path(), false)?.content);
        Ok(())
    }
}
