//! `heph run --copy-out DIR`: the selected targets' outputs, in one directory.

use std::cell::OnceCell;
use std::collections::btree_map::Entry;
use std::collections::{BTreeMap, BTreeSet, HashMap};
use std::path::{Path, PathBuf};
use std::sync::Arc;

use anyhow::Context as _;
use xxhash_rust::xxh3::Xxh3;

use crate::engine::EResult;
use crate::hartifactcontent::{Content, Origin, WalkEntryKind, unpack};
use crate::htaddr::Addr;

/// Copy every output of `results`, each with the target it was selected as,
/// under `dst`. Writes nothing when two different files would land on one path.
pub(super) fn copy_out(results: &[(Addr, Arc<EResult>)], dst: &Path) -> anyhow::Result<()> {
    refuse_clashes(results)?;
    std::fs::create_dir_all(dst).with_context(|| format!("create --copy-out dir {dst:?}"))?;
    for (_, result) in results {
        for artifact in &result.artifacts {
            unpack::unpack(artifact.as_ref(), dst, None, None)
                .with_context(|| format!("copy output into {dst:?}"))?;
        }
    }
    Ok(())
}

/// One artifact to copy.
struct Source<'a> {
    index: usize,
    target: &'a Addr,
    content: &'a dyn Content,
    origin: OnceCell<Option<Origin>>,
}

impl Source<'_> {
    fn origin(&self) -> Option<&Origin> {
        self.origin.get_or_init(|| self.content.origin()).as_ref()
    }

    /// Whether `other` is the same artifact, reached through another selected
    /// target or another group.
    fn is_same_artifact(&self, other: &Self) -> bool {
        self.origin().is_some() && self.origin() == other.origin()
    }

    /// The selected target, and the one that made the file when that is
    /// another: a member of a selected `group`.
    fn describe(&self) -> String {
        let target = self.target.format();
        let mut origin = self.origin();
        while let Some(Origin::View { source, .. }) = origin {
            origin = Some(source);
        }
        match origin {
            Some(Origin::Cache { addr, .. }) if *addr != target => {
                format!("{target} (made by {addr})")
            }
            _ => target,
        }
    }
}

/// What makes two entries at one path the same file.
#[derive(PartialEq, Eq)]
enum Identity {
    File { x: bool, size: u64, hash: u128 },
    Symlink { target: PathBuf },
}

impl Identity {
    /// Streams a file's bytes, never holding them.
    fn of(kind: WalkEntryKind) -> anyhow::Result<Self> {
        Ok(match kind {
            WalkEntryKind::File { mut data, x, .. } => {
                let mut hash = Xxh3::new();
                let size = std::io::copy(&mut data, &mut hash)?;
                Self::File {
                    x,
                    size,
                    hash: hash.digest128(),
                }
            }
            WalkEntryKind::Symlink { target } => Self::Symlink { target },
        })
    }
}

/// Refuse two different files on one path, or a file under the path of
/// another: the copy would keep whichever came last, and a selection's results
/// come in the order they finished.
///
/// Lists each artifact's paths. Only an artifact that shares a path with a
/// different one is read, once.
fn refuse_clashes(results: &[(Addr, Arc<EResult>)]) -> anyhow::Result<()> {
    let mut selected: Vec<_> = results.iter().map(|(addr, r)| (addr, r)).collect();
    // So that the error is the same on every run.
    selected.sort_by_cached_key(|(addr, _)| addr.format());
    let sources: Vec<Source> = selected
        .into_iter()
        .flat_map(|(target, r)| r.artifacts.iter().map(move |content| (target, content)))
        .enumerate()
        .map(|(index, (target, content))| Source {
            index,
            target,
            content: content.as_ref(),
            origin: OnceCell::new(),
        })
        .collect();

    let mut claimed: BTreeMap<PathBuf, &Source> = BTreeMap::new();
    // Path → the source that has it first, and the others that do.
    let mut shared: BTreeMap<PathBuf, (&Source, Vec<&Source>)> = BTreeMap::new();
    for source in &sources {
        let paths = source
            .content
            .entry_paths()
            .with_context(|| format!("list the outputs of {} for --copy-out", source.target))?;
        for path in paths {
            match claimed.entry(path) {
                Entry::Vacant(e) => {
                    e.insert(source);
                }
                Entry::Occupied(e) => {
                    let first = *e.get();
                    if first.index != source.index && !first.is_same_artifact(source) {
                        shared
                            .entry(e.key().clone())
                            .or_insert_with(|| (first, Vec::new()))
                            .1
                            .push(source);
                    }
                }
            }
        }
    }

    // Paths sort by component, so what is under a path comes right after it.
    let mut above: Option<(&Path, &Source)> = None;
    for (path, source) in &claimed {
        if let Some((file, owner)) = above
            && path.starts_with(file)
        {
            anyhow::bail!(
                "--copy-out: '{}' of {} is a file, and {} has '{}' under it. {ADVICE}",
                file.display(),
                owner.describe(),
                source.describe(),
                path.display(),
            );
        }
        above = Some((path, source));
    }

    let found = identities(&shared)?;
    for (path, (first, others)) in &shared {
        let identity = |source: &Source| found.get(&(path.as_path(), source.index));
        for other in others {
            if identity(first).is_none() || identity(first) != identity(other) {
                anyhow::bail!(
                    "--copy-out: '{}' of {} and '{}' of {} are two different files. {ADVICE}",
                    path.display(),
                    first.describe(),
                    path.display(),
                    other.describe(),
                );
            }
        }
    }
    Ok(())
}

const ADVICE: &str = "Nothing was copied: copy each target into a directory of its own, or give \
                      the files other paths with a `relocate` target";

/// The [`Identity`] of each path of `shared` in each source that has it. One
/// walk per source.
fn identities<'p>(
    shared: &'p BTreeMap<PathBuf, (&Source, Vec<&Source>)>,
) -> anyhow::Result<HashMap<(&'p Path, usize), Identity>> {
    let mut wanted: BTreeMap<usize, (&Source, BTreeSet<&'p Path>)> = BTreeMap::new();
    for (path, (first, others)) in shared {
        for source in std::iter::once(first).chain(others) {
            wanted
                .entry(source.index)
                .or_insert_with(|| (source, BTreeSet::new()))
                .1
                .insert(path);
        }
    }
    let mut found = HashMap::new();
    for (index, (source, paths)) in wanted {
        let reading = || format!("compare the outputs of {} for --copy-out", source.target);
        for entry in source.content.walk().with_context(reading)? {
            let entry = entry.with_context(reading)?;
            if let Some(path) = paths.get(entry.path.as_path()) {
                let identity = Identity::of(entry.kind).with_context(reading)?;
                found.insert((*path, index), identity);
            }
        }
    }
    Ok(found)
}
