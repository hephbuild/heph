//! `heph run --copy-out DIR`: the selected targets' outputs, in one directory.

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
    let sources = sources(results);
    refuse_clashes(&sources)?;
    std::fs::create_dir_all(dst).with_context(|| format!("create --copy-out dir {dst:?}"))?;
    for source in &sources {
        unpack::unpack(source.content, dst, None, None)
            .with_context(|| format!("copy output into {dst:?}"))?;
    }
    Ok(())
}

/// The artifacts to copy, by target so that an error is the same on every run:
/// results come in the order they finished. One that an earlier target gave
/// already is left out, neither listed nor copied again.
fn sources(results: &[(Addr, Arc<EResult>)]) -> Vec<Source<'_>> {
    let mut selected: Vec<_> = results.iter().map(|(addr, r)| (addr, r)).collect();
    selected.sort_by_cached_key(|(addr, _)| addr.format());
    let all: Vec<(usize, Source)> = selected
        .into_iter()
        .enumerate()
        .flat_map(|(nth, (target, r))| r.artifacts.iter().map(move |c| (nth, target, c)))
        .enumerate()
        .map(|(index, (nth, target, content))| {
            let source = Source {
                index,
                target,
                content: content.as_ref(),
                origin: content.origin(),
            };
            (nth, source)
        })
        .collect();
    let mut first: HashMap<&Origin, usize> = HashMap::new();
    let new: Vec<bool> = all
        .iter()
        .map(|(nth, source)| match &source.origin {
            Some(origin) => first.entry(origin).or_insert(*nth) == nth,
            None => true,
        })
        .collect();
    all.into_iter()
        .zip(new)
        .filter_map(|((_, source), new)| new.then_some(source))
        .collect()
}

/// One artifact to copy.
struct Source<'a> {
    index: usize,
    target: &'a Addr,
    content: &'a dyn Content,
    origin: Option<Origin>,
}

impl Source<'_> {
    /// The selected target, and the one that made the file when that is
    /// another: a member of a selected `group`.
    fn describe(&self) -> String {
        let target = self.target.format();
        let mut origin = self.origin.as_ref();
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
/// another: the copy would keep whichever came last.
///
/// Lists each artifact's paths. Only an artifact that shares a path with
/// another is read, once.
fn refuse_clashes(sources: &[Source]) -> anyhow::Result<()> {
    let mut claimed: BTreeMap<PathBuf, &Source> = BTreeMap::new();
    // Path → the source that has it first, and the others that do.
    let mut shared: BTreeMap<PathBuf, (&Source, Vec<&Source>)> = BTreeMap::new();
    for source in sources {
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
                    if first.index != source.index {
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

    if let Some([(file, owner), (path, source)]) = hcore::paths::first_nested(&claimed) {
        anyhow::bail!(
            "--copy-out: '{}' of {} is a file, and {} has '{}' under it. {ADVICE}",
            file.display(),
            owner.describe(),
            source.describe(),
            path.display(),
        );
    }

    if hcore::case_clash::refused_here() {
        refuse_one_file_on_a_mac(&claimed)?;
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

/// Refuse two paths that are one file on a Mac, because the second copy would
/// replace the first. They can come from two targets, or from two outputs of one
/// target that was built on Linux.
fn refuse_one_file_on_a_mac(claimed: &BTreeMap<PathBuf, &Source>) -> anyhow::Result<()> {
    let paths = claimed.keys().map(|p| p.as_os_str().as_encoded_bytes());
    let Some(clash) = hcore::case_clash::find(paths) else {
        return Ok(());
    };
    let of = |name: &str| {
        let source = claimed.iter().find(|(path, _)| path.starts_with(name));
        source.map_or_else(String::new, |(_, source)| {
            format!(" of {}", source.describe())
        })
    };
    let places = [&*of(&clash.first), &*of(&clash.second)];
    anyhow::bail!(
        "--copy-out: the directory {}. Nothing was copied",
        clash.held_in(places, "copy each target into a directory of its own")
    )
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::hartifactcontent::WalkEntry;
    use std::sync::atomic::{AtomicUsize, Ordering};

    /// One file `f`, counting how often it is listed and walked.
    #[derive(Default)]
    struct Counted {
        listed: AtomicUsize,
        walked: AtomicUsize,
    }

    impl Content for Counted {
        fn reader(&self) -> anyhow::Result<Box<dyn std::io::Read>> {
            anyhow::bail!("not read")
        }

        fn walk(&self) -> anyhow::Result<Box<dyn Iterator<Item = anyhow::Result<WalkEntry>> + '_>> {
            self.walked.fetch_add(1, Ordering::Relaxed);
            Ok(Box::new(std::iter::once(Ok(WalkEntry {
                path: PathBuf::from("f"),
                kind: WalkEntryKind::File {
                    data: Box::new(&b"x"[..]),
                    x: false,
                    size: 1,
                },
            }))))
        }

        fn hashout(&self) -> anyhow::Result<String> {
            Ok("h".to_string())
        }

        fn entry_paths(&self) -> anyhow::Result<Vec<PathBuf>> {
            self.listed.fetch_add(1, Ordering::Relaxed);
            Ok(vec![PathBuf::from("f")])
        }

        fn origin(&self) -> Option<Origin> {
            Some(Origin::View {
                source: Box::new(Origin::Cache {
                    addr: "//a:t".to_string(),
                    revision: "r".to_string(),
                    hashout: "h".to_string(),
                }),
                paths: vec![(PathBuf::from("g"), PathBuf::from("f"))],
            })
        }
    }

    /// Calls the check that only a Mac runs, so that Linux tests it too. The
    /// error names both paths and the target of each.
    #[test]
    fn two_names_of_one_file_on_a_mac_are_not_both_copied() {
        let content = Counted::default();
        let targets = ["//a:t", "//b:t"].map(|a| crate::htaddr::parse_addr(a).expect("addr"));
        let sources = [0, 1].map(|index| Source {
            index,
            target: &targets[index],
            content: &content,
            origin: None,
        });
        let claimed = |paths: [&str; 2]| {
            let claimed = paths.into_iter().map(PathBuf::from).zip(&sources).collect();
            refuse_one_file_on_a_mac(&claimed).map_err(|e| e.to_string())
        };
        let why = claimed(["p/A", "p/a/x"]).expect_err("one name");
        assert!(
            why.contains("holds p/A of //a:t and p/a of //b:t, which are one name"),
            "{why}"
        );
        assert_eq!(claimed(["p/A", "p/ab"]), Ok(()));
    }

    /// A relocate selected beside a group that holds it is one artifact, not
    /// two whose every file is compared.
    #[test]
    fn an_artifact_reached_through_two_targets_is_copied_once() {
        let content = Arc::new(Counted::default());
        let results = ["//a:all", "//a:etc"].map(|addr| {
            let result = EResult {
                artifacts: vec![content.clone()],
                support_artifacts: vec![],
                artifacts_meta: Arc::new([]),
            };
            let addr = crate::htaddr::parse_addr(addr).expect("addr");
            (addr, Arc::new(result))
        });
        let dir = tempfile::tempdir().expect("tempdir");
        copy_out(&results, dir.path()).expect("copied");
        let bytes = std::fs::read(dir.path().join("f")).expect("f");
        assert_eq!(bytes, b"x");
        assert_eq!(content.listed.load(Ordering::Relaxed), 1);
        assert_eq!(content.walked.load(Ordering::Relaxed), 1);
    }
}
