//! Comparing a codegen target's files with the workspace tree.
//!
//! [`Generated::diff`] is the one answer to "does this file differ from the
//! tree", for the write-back, for the frozen check, and for the question a hit
//! asks before either: would the write-back do anything at all
//! ([`Compared::of`])? When it would not, the answer keeps what it saw
//! ([`TreeMatch`]), and the write-back that follows checks each file's stat
//! instead of reading both sides again.

use crate::engine::driver::targetdef::TargetDef;
use crate::engine::driver::targetdef::path::CodegenMode;
use crate::engine::local_cache::ManifestArtifactType;
use crate::engine::plugin_load::FileVersion;
use crate::engine::result::{ResultArtifact, codegen_group_modes, codegen_rel};
use anyhow::Context as _;
use hcore::hartifactcontent::{WalkEntry, WalkEntryKind};
use std::os::unix::fs::PermissionsExt as _;
use std::path::{Path, PathBuf};
use std::time::SystemTime;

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
    /// The write-back replaces whatever it cannot read. A frozen check reports
    /// to a reader instead: a file that is missing is an empty one, one it
    /// cannot read is an error, and symlinks are passed over.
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

/// Whether a write-back of some codegen outputs would do anything.
pub(crate) enum Compared {
    /// It would write a file, or a frozen one would report a difference.
    Differs,
    /// It would do nothing. With what that rests on, when it can be checked
    /// again more cheaply than by comparing.
    Same(Option<TreeMatch>),
}

impl Compared {
    /// Compare the `in_place` outputs in `cached` with the tree, or on a
    /// `frozen` run every codegen output, as the write-back will. `skips` says
    /// which paths an `in_place` output leaves to their owner. `clock` was read
    /// before this call.
    pub(crate) fn of(
        target: &TargetDef,
        cached: &[ResultArtifact],
        root: &Path,
        frozen: bool,
        clock: SystemTime,
        skips: &dyn Fn(&[u8]) -> anyhow::Result<bool>,
    ) -> anyhow::Result<Self> {
        let modes = codegen_group_modes(target);
        let mut entries = Vec::new();
        let mut settled = true;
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
                let link = matches!(kind, WalkEntryKind::Symlink { .. });
                if link && frozen {
                    continue;
                }
                let seen = if in_place && skips(&codegen_rel(root, &path)?)? {
                    Seen::Skipped
                } else {
                    let dest = root.join(&path);
                    // Before the bytes are read: a write after this moves it.
                    let stat = Stat::of(&dest, link);
                    if Generated::read(&path, kind)?.diff(&dest, frozen)?.any() {
                        return Ok(Self::Differs);
                    }
                    settled &= stat.settled(clock);
                    Seen::Same { link, stat }
                };
                entries.push(Entry {
                    path,
                    in_place,
                    seen,
                });
            }
        }
        Ok(Self::Same(settled.then_some(TreeMatch { entries })))
    }
}

/// Files of a target that were found equal to the tree, each with the stat it
/// had just before it was read.
#[derive(Debug)]
pub(crate) struct TreeMatch {
    entries: Vec<Entry>,
}

#[derive(Debug)]
struct Entry {
    /// Relative to the workspace root.
    path: PathBuf,
    in_place: bool,
    seen: Seen,
}

#[derive(Debug, PartialEq)]
enum Seen {
    /// Left to the target that owns it.
    Skipped,
    /// Equal, with the stat of the file (of the link itself, for a `link`).
    Same { link: bool, stat: Stat },
}

impl TreeMatch {
    /// Whether the tree, as it is now, still equals what was compared: every
    /// file has the stat it had, and is left to an owner or not as it was. No
    /// file is read. `false` says only that they must be compared again.
    pub(crate) fn still_holds(
        &self,
        root: &Path,
        skips: &dyn Fn(&[u8]) -> anyhow::Result<bool>,
    ) -> anyhow::Result<bool> {
        for Entry {
            path,
            in_place,
            seen,
        } in &self.entries
        {
            let skipped = *in_place && skips(&codegen_rel(root, path)?)?;
            let same = match seen {
                Seen::Skipped => skipped,
                Seen::Same { link, stat } => !skipped && Stat::of(&root.join(path), *link) == *stat,
            };
            if !same {
                return Ok(false);
            }
        }
        Ok(true)
    }
}

/// What one look at a path's stat found. A `chmod` moves the version too.
#[derive(Debug, PartialEq)]
enum Stat {
    /// Nothing there, or nothing that can be read.
    Missing,
    At(FileVersion),
    /// There, with times no version can hold.
    Unversioned,
}

impl Stat {
    /// Of `path` itself when it is compared as a `link`, else of the file it
    /// leads to.
    fn of(path: &Path, link: bool) -> Self {
        let meta = if link {
            std::fs::symlink_metadata(path)
        } else {
            std::fs::metadata(path)
        };
        match meta {
            Err(_) => Self::Missing,
            Ok(m) => FileVersion::of(&m).map_or(Self::Unversioned, Self::At),
        }
    }

    /// Whether any change after `clock` makes the next look differ.
    fn settled(&self, clock: SystemTime) -> bool {
        match self {
            Self::Missing => true,
            Self::At(version) => version.settled(clock),
            Self::Unversioned => false,
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::engine::driver::targetdef::Output;
    use crate::engine::driver::targetdef::path::{Content as PathContent, Path as OutPath};
    use hcore::hartifactcontent::Content;
    use std::sync::Arc;
    use std::sync::atomic::{AtomicUsize, Ordering};
    use std::time::Duration;

    /// `f.txt`, not executable, holding `new`; counts its reads.
    struct One(AtomicUsize);

    impl Content for One {
        fn reader(&self) -> anyhow::Result<Box<dyn std::io::Read>> {
            Ok(Box::new(std::io::empty()))
        }
        fn walk(&self) -> anyhow::Result<Box<dyn Iterator<Item = anyhow::Result<WalkEntry>> + '_>> {
            self.0.fetch_add(1, Ordering::Relaxed);
            Ok(Box::new(std::iter::once(Ok(WalkEntry {
                path: PathBuf::from("f.txt"),
                kind: WalkEntryKind::File {
                    data: Box::new(&b"new"[..]),
                    x: false,
                    size: 3,
                },
            }))))
        }
        fn hashout(&self) -> anyhow::Result<String> {
            Ok("h".to_string())
        }
    }

    fn in_place() -> TargetDef {
        TargetDef {
            outputs: vec![Output {
                group: String::new(),
                paths: vec![OutPath {
                    content: PathContent::FilePath("f.txt".to_string()),
                    codegen_tree: CodegenMode::InPlace {
                        write_on_failure: false,
                    },
                    collect: true,
                }],
            }],
            ..Default::default()
        }
    }

    fn never(_: &[u8]) -> anyhow::Result<bool> {
        Ok(false)
    }

    /// The comparison of `in_place()`'s one file, holding `new`, with `root`'s,
    /// made an hour from now unless `clock` says when.
    fn compare(root: &Path, clock: Option<SystemTime>) -> anyhow::Result<Compared> {
        let artifact = ResultArtifact {
            content: Arc::new(One(AtomicUsize::new(0))),
            group: String::new(),
            r#type: ManifestArtifactType::Output,
        };
        let clock = clock.unwrap_or(SystemTime::now() + Duration::from_secs(3600));
        Compared::of(&in_place(), &[artifact], root, false, clock, &never)
    }

    fn matched(root: &Path) -> anyhow::Result<TreeMatch> {
        match compare(root, None)? {
            Compared::Same(Some(m)) => Ok(m),
            _ => anyhow::bail!("want a match that can be checked again"),
        }
    }

    /// A match holds while the file is untouched, and no longer once anything
    /// a write-back would undo happened to it.
    #[test]
    fn a_match_holds_until_the_file_is_touched() -> anyhow::Result<()> {
        use std::fs;
        type Touch = fn(&Path) -> std::io::Result<()>;
        let cases: [(&str, bool, Touch); 7] = [
            ("untouched", true, |_| Ok(())),
            ("edited", false, |f| fs::write(f, "newer")),
            ("edited, same size", false, |f| fs::write(f, "old")),
            ("edited, mtime put back", false, |f| {
                let mtime = fs::metadata(f)?.modified()?;
                fs::write(f, "old")?;
                fs::File::options().write(true).open(f)?.set_modified(mtime)
            }),
            ("made executable", false, |f| {
                fs::set_permissions(f, fs::Permissions::from_mode(0o755))
            }),
            ("removed", false, |f| fs::remove_file(f)),
            ("replaced", false, |f| {
                fs::write(f.with_extension("tmp"), "old")?;
                fs::rename(f.with_extension("tmp"), f)
            }),
        ];
        for (case, holds, touch) in cases {
            let root = hcore::fsutil::tempdir()?;
            let file = root.path().join("f.txt");
            fs::write(&file, "new")?;
            let m = matched(root.path())?;
            // Past the tick the file was written in, as `settled` ensures.
            std::thread::sleep(Duration::from_millis(20));
            touch(&file)?;
            assert_eq!(m.still_holds(root.path(), &never)?, holds, "{case}");
        }
        Ok(())
    }

    /// The write-back after a comparison that found nothing to do reads
    /// neither side again, and writes over an edit made in between.
    #[tokio::test(flavor = "multi_thread")]
    async fn the_write_back_reuses_the_comparison() -> anyhow::Result<()> {
        for (case, edit, reads) in [("untouched", false, 1), ("edited", true, 2)] {
            let (engine, dir) = crate::engine::cache_test_support::test_engine();
            engine.open_codegen_index(&engine.new_state()).await?;
            let root = engine.root();
            let file = root.join("f.txt");
            std::fs::write(&file, "new")?;
            let content = Arc::new(One(AtomicUsize::new(0)));
            let artifact = ResultArtifact {
                content: content.clone(),
                group: String::new(),
                r#type: ManifestArtifactType::Output,
            };
            let clock = SystemTime::now() + Duration::from_secs(3600);
            let cached = Arc::new(vec![artifact]);
            let same = match Compared::of(&in_place(), &cached, root, false, clock, &never)? {
                Compared::Same(Some(m)) => m,
                _ => anyhow::bail!("{case}: want a match that can be checked again"),
            };
            std::thread::sleep(Duration::from_millis(20));
            if edit {
                std::fs::write(&file, "old")?;
            }
            let written = engine
                .write_in_place_only(Arc::new(in_place()), cached, Some(same))
                .await?;
            assert_eq!(content.0.load(Ordering::Relaxed), reads, "{case}");
            assert_eq!(!written.is_empty(), edit, "{case}");
            assert_eq!(std::fs::read(&file)?, b"new", "{case}");
            drop(dir);
        }
        Ok(())
    }

    /// A path another target has claimed since is compared again.
    #[test]
    fn a_match_does_not_outlive_a_change_of_owner() -> anyhow::Result<()> {
        let root = hcore::fsutil::tempdir()?;
        std::fs::write(root.path().join("f.txt"), "new")?;
        let m = matched(root.path())?;
        assert!(m.still_holds(root.path(), &never)?);
        assert!(!m.still_holds(root.path(), &|_| Ok(true))?);
        Ok(())
    }

    /// A file written within the clock's tick of the comparison answers "the
    /// same" with nothing to check again: a later write could leave its stat.
    #[test]
    fn a_file_just_written_is_compared_again() -> anyhow::Result<()> {
        let root = hcore::fsutil::tempdir()?;
        std::fs::write(root.path().join("f.txt"), "new")?;
        let now = compare(root.path(), Some(SystemTime::now()))?;
        assert!(matches!(now, Compared::Same(None)));
        Ok(())
    }

    /// The write-back and the frozen check agree on every difference but the
    /// ones [`Generated::diff`] names.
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
