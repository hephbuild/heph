//! The write protocol of one `copy` target's write-back. The engine moves the
//! bytes itself, between steps 2 and 4:
//!
//! 1. [`Snapshot::needs_write_back`] takes no lock. It returns `None` when
//!    every landing entry is already recorded, verified, equal and flagged, and
//!    no `written`, `imported` or pending row of the target lies outside the
//!    write-back. **A warm run writes nothing**: no lock, no commit, no
//!    generation move, even once a `dropped` row exists.
//! 2. [`CodegenIndex::begin_write_back`] runs under the target's codegen lock.
//!    It re-reads the target's rows from the db, lstats again, and redoes the
//!    selection with step 1's hashes. Then one commit sets `pending_hash` on
//!    every entry to write, and is published before any byte moves. So a
//!    reader excludes a half-written file, even after a crash. A failed commit
//!    aborts before any byte moves.
//! 3. The engine writes [`WriteBack::writes`].
//! 4. [`WriteBack::settle`] does all file IO first, then one transaction that
//!    only writes rows. The file IO is:
//!    - lstat what was written;
//!    - hash afresh, then unlink, each leftover heph wrote that a current
//!      `copy` output still covers;
//!    - `rmdir` the directories which that left empty below the output's root;
//!    - rewrite the `.clock` probe, whose mtime is the records' `written_at`.
//!
//! Dropping the [`WriteBack`] releases the lock. Dropping it before `settle` is
//! a crash, which the next write-back (or a command's
//! [`CodegenIndex::settle_pending`]) settles.

use super::TargetLockGuard;
use super::fs::{FileStat, IndexFs, StatKind, lstat_opt};
use super::index::CodegenIndex;
use super::lookup::{RECORD_RACY_SLACK_NS, read_link_opt, verify};
use super::paths::rel_path;
use super::section::Section;
use super::snapshot::Snapshot;
use super::store::{Record, Row, RowKind, RowState, Store};
use anyhow::{Context as _, Result, bail, ensure};
use rustc_hash::{FxHashMap, FxHashSet};
use std::borrow::Cow;
use std::path::Path;
use std::sync::Arc;

/// One artifact entry a `copy` write-back puts in the tree.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct Landing {
    /// Root-relative, normalised (`normalize_rel`).
    pub path: Vec<u8>,
    /// The declared output that produces it.
    pub output: String,
    pub content: LandingContent,
}

#[derive(Debug, Clone, PartialEq, Eq)]
pub enum LandingContent {
    /// A regular file: `bytes_hashout` of the bytes about to land, computed
    /// for every entry, including those the byte-mover skips as unchanged.
    File { hash: String, x: bool },
    /// A symlink to `target`.
    Symlink { target: Vec<u8> },
}

impl Landing {
    pub fn kind(&self) -> RowKind {
        match self.content {
            LandingContent::File { .. } => RowKind::File,
            LandingContent::Symlink { .. } => RowKind::Symlink,
        }
    }

    /// What the row records for it: a file's content hash; a symlink's target
    /// hashed as bytes.
    pub fn hash(&self) -> Cow<'_, str> {
        match &self.content {
            LandingContent::File { hash, .. } => Cow::Borrowed(hash),
            LandingContent::Symlink { target } => Cow::Owned(symlink_hash(target)),
        }
    }
}

/// The hash a symlink row records: its target, hashed as bytes.
pub fn symlink_hash(target: &[u8]) -> String {
    crate::bytes_hashout(target, false)
}

/// Step 1's verdict that a write-back has work: what step 2 redoes under the
/// lock.
#[derive(Debug, Clone)]
pub struct Plan {
    addr: String,
    landings: Vec<Landing>,
}

impl Plan {
    pub fn addr(&self) -> &str {
        &self.addr
    }

    pub fn landings(&self) -> &[Landing] {
        &self.landings
    }
}

/// What step 2 decided for one landing entry.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum EntryAction {
    /// Recorded, verified, equal and flagged: nothing.
    Skip,
    /// Bytes and row: marked pending at step 2, recorded at step 4.
    Write,
    /// Only `seen_in_section` turns true, at step 4.
    FlagOnly,
}

#[derive(Debug)]
struct Selected {
    action: EntryAction,
    /// A section line matches the path now.
    matched: bool,
    /// What was on disk differed from the row's record: a hand edit the
    /// write overwrites.
    edited: bool,
}

/// Step 1's selection for one entry against `row` (the row at its path,
/// whoever owns it). Hashes the bytes on disk only through the cached hash,
/// and only when the stat cannot prove the record.
fn select(
    fs: &dyn IndexFs,
    root: &Path,
    section: &Section,
    addr: &str,
    landing: &Landing,
    row: Option<&Row>,
) -> Result<Selected> {
    let matched = section.match_point(&landing.path, false).is_territory();
    let write = |edited| Selected {
        action: EntryAction::Write,
        matched,
        edited,
    };
    let Some(row) = row else {
        return Ok(write(false));
    };
    if row.addr != addr
        || row.pending_hash.is_some()
        || row.kind != landing.kind()
        || row.state != RowState::Written
        || row.output.as_deref() != Some(landing.output.as_str())
    {
        return Ok(write(false));
    }
    let abs = root.join(rel_path(&landing.path));
    let st = lstat_opt(fs, &abs)?;
    if !verify(fs, row, st.as_ref(), &abs)? {
        return Ok(write(st.is_some()));
    }
    let equal = match &landing.content {
        LandingContent::File { hash, .. } => row.record.as_ref().is_some_and(|r| &r.hash == hash),
        LandingContent::Symlink { target } => row.link_target.as_deref() == Some(target.as_slice()),
    };
    if !equal {
        return Ok(write(false));
    }
    Ok(Selected {
        action: if matched && !row.seen_in_section {
            EntryAction::FlagOnly
        } else {
            EntryAction::Skip
        },
        matched,
        edited: false,
    })
}

/// A row of the target that no landing entry produces and that still needs
/// work: `written`, `imported` or pending. `dropped` rows never do.
fn is_leftover(row: &Row, produced: &FxHashSet<&[u8]>) -> bool {
    row.state != RowState::Dropped && !produced.contains(row.path.as_slice())
}

/// The parent of a root-relative path, `None` at the root.
fn parent_dir(path: &[u8]) -> Option<&[u8]> {
    let i = path.iter().rposition(|&b| b == b'/')?;
    path.get(..i)
}

/// Removes, deepest first, each directory between a deleted leftover and the
/// root of its output that the deletions left empty.
///
/// `rmdir(2)` refuses a non-empty directory, so one that still holds anything
/// (a file heph never wrote, a kept leftover, a tool's cache) stays, and so
/// does every directory above it. A directory nothing was deleted from is never
/// a candidate, empty or not. A failed `rmdir` keeps the directory and never
/// fails the write-back.
///
/// `deleted` includes leftovers found already gone, so a crash between the
/// unlinks and the commit (which leaves their rows dangling) still has its
/// directories removed by the next write-back.
fn remove_emptied_dirs<'a>(
    fs: &dyn IndexFs,
    root: &Path,
    deleted: impl Iterator<Item = &'a [u8]>,
    below_copy_output_root: &dyn Fn(&[u8]) -> bool,
) -> Vec<Vec<u8>> {
    let mut candidates: FxHashSet<&[u8]> = FxHashSet::default();
    for path in deleted {
        let mut dir = path;
        // Being below a root is inherited by subdirectories, so the first
        // ancestor outside every root, or one already seen, ends the walk.
        while let Some(parent) = parent_dir(dir) {
            dir = parent;
            if !below_copy_output_root(dir) || !candidates.insert(dir) {
                break;
            }
        }
    }
    if candidates.is_empty() {
        return Vec::new();
    }
    // A child is longer than its parent: longest first is deepest first.
    let mut candidates: Vec<&[u8]> = candidates.into_iter().collect();
    candidates.sort_unstable_by(|a, b| b.len().cmp(&a.len()).then_with(|| a.cmp(b)));

    let mut kept: FxHashSet<&[u8]> = FxHashSet::default();
    let mut removed = Vec::new();
    for dir in candidates {
        if !kept.contains(dir) {
            let abs = root.join(rel_path(dir));
            match fs.rmdir(&abs) {
                Ok(()) => {
                    removed.push(dir.to_vec());
                    continue;
                }
                // Already gone: its parent may be empty now too.
                Err(e) if super::fs::is_absent(&e) => continue,
                Err(e) => {
                    if e.kind() != std::io::ErrorKind::DirectoryNotEmpty {
                        tracing::debug!(dir = %abs.display(), error = %e, "kept a directory a codegen write-back emptied");
                    }
                }
            }
        }
        // A directory kept is a non-empty parent: no `rmdir` for it.
        if let Some(parent) = parent_dir(dir) {
            kept.insert(parent);
        }
    }
    removed
}

impl Snapshot {
    /// Write protocol step 1, no lock: `None` when the write-back has nothing
    /// to do, so the caller takes no lock and commits nothing.
    pub fn needs_write_back(&self, addr: &str, landings: &[Landing]) -> Result<Option<Plan>> {
        let env = self.env();
        let produced: FxHashSet<&[u8]> = landings.iter().map(|l| l.path.as_slice()).collect();
        let mut needs = self
            .rows_for_addr(addr)
            .into_iter()
            .any(|r| is_leftover(r, &produced));
        for landing in landings {
            if needs {
                break;
            }
            let row = self.row(&landing.path);
            let s = select(
                env.fs.as_ref(),
                &env.root,
                self.section(),
                addr,
                landing,
                row,
            )?;
            needs = s.action != EntryAction::Skip;
        }
        Ok(needs.then(|| Plan {
            addr: addr.to_owned(),
            landings: landings.to_vec(),
        }))
    }
}

/// Injectable crash points of a write-back (tests only inject).
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub(crate) enum Fault {
    /// Inside step 2's transaction, before its commit.
    PendingCommit,
    /// After step 4's unlinks, before its transaction.
    AfterUnlink,
    /// Inside step 4's transaction, before its commit.
    SettleCommit,
}

#[derive(Debug)]
struct Entry {
    landing: Landing,
    sel: Selected,
}

/// A write-back between steps 2 and 4: it holds the target's codegen lock
/// until dropped.
#[derive(Debug)]
pub struct WriteBack {
    index: Arc<CodegenIndex>,
    _guard: TargetLockGuard,
    addr: String,
    entries: Vec<Entry>,
    /// The target's rows no entry produces, as read under the lock.
    leftovers: Vec<Row>,
    /// The generation of step 2's commit, if it made one.
    pending_generation: Option<u64>,
    mark_hint: bool,
}

/// What step 4 did, for the engine's messages.
#[derive(Debug, Default, Clone, PartialEq, Eq)]
pub struct SettleReport {
    /// Step 4's commit, if it made one.
    pub generation: Option<u64>,
    /// Paths written over bytes that differed from their record: hand edits.
    pub overwritten_edits: Vec<Vec<u8>>,
    /// Leftovers heph wrote, unlinked, and their rows deleted.
    pub deleted: Vec<Vec<u8>>,
    /// Leftovers whose rows are now `dropped`, files kept.
    pub dropped: Vec<Vec<u8>>,
    /// Directories the deletions left empty, removed, deepest first.
    pub removed_dirs: Vec<Vec<u8>>,
}

/// How a command's settling of one pending row ended.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum PendingOutcome {
    /// The file holds the pending bytes: they are the record now.
    Recorded,
    /// The file holds the recorded bytes: the write never landed.
    Cleared,
    /// Neither (partial bytes, or no file): an interrupted write-back; the
    /// row stays pending until the target is rebuilt.
    Interrupted,
}

#[derive(Debug, Clone, PartialEq, Eq)]
pub struct PendingSettled {
    pub path: Vec<u8>,
    pub outcome: PendingOutcome,
}

/// The current bytes at `abs` hashed the way the row records them, fresh and
/// uncached: a file's content hash, a symlink's target. `None` when nothing
/// of the row's kind is there.
pub(super) fn fresh_row_hash(
    fs: &dyn IndexFs,
    abs: &Path,
    kind: RowKind,
    st: Option<&FileStat>,
) -> Result<Option<(String, Option<Vec<u8>>)>> {
    let Some(st) = st else { return Ok(None) };
    Ok(match (kind, st.kind) {
        (RowKind::File, StatKind::File) => Some((fs.fresh_hash(abs, st.exec())?, None)),
        (RowKind::Symlink, StatKind::Symlink) => {
            read_link_opt(fs, abs)?.map(|t| (symlink_hash(&t), Some(t)))
        }
        _ => None,
    })
}

pub(super) fn record_of(hash: String, st: &FileStat, written_at_ns: i64) -> Record {
    Record {
        hash,
        size: st.size,
        mtime_ns: st.mtime_ns,
        ino: st.ino,
        dev: st.dev,
        mode: st.mode,
        written_at_ns,
    }
}

fn now_ns() -> i64 {
    std::time::SystemTime::now()
        .duration_since(std::time::UNIX_EPOCH)
        .map_or(0, |d| i64::try_from(d.as_nanos()).unwrap_or(i64::MAX))
}

/// The probe file whose mtime is a settle's `written_at`, in the codegen dir.
pub const CLOCK_PROBE: &str = ".clock";

/// `written_at` for the records one settle makes, on the filesystem's clock, as
/// git's racy-clean rule needs. It is the mtime of `<home>/codegen/.clock`,
/// which is rewritten once, on first use, after the bytes landed. A settle that
/// records nothing never writes the probe.
///
/// A record on another device than the probe cannot be compared with the
/// probe's clock. It gets the wall clock minus [`RECORD_RACY_SLACK_NS`]
/// instead, which keeps it racy: always hashed.
pub(super) struct FsClock<'a> {
    index: &'a CodegenIndex,
    probe: Option<FileStat>,
}

impl<'a> FsClock<'a> {
    pub(super) fn new(index: &'a CodegenIndex) -> Self {
        Self { index, probe: None }
    }

    pub(super) fn written_at(&mut self, st: &FileStat) -> Result<i64> {
        let probe = match self.probe {
            Some(p) => p,
            None => {
                let p = self.index.probe_fs_clock()?;
                self.probe = Some(p);
                p
            }
        };
        Ok(if probe.dev == st.dev {
            probe.mtime_ns
        } else {
            now_ns().saturating_sub(RECORD_RACY_SLACK_NS)
        })
    }
}

impl CodegenIndex {
    /// Truncate and write `<codegen dir>/.clock`, then lstat it: its mtime is
    /// "now" on the filesystem's clock.
    fn probe_fs_clock(&self) -> Result<FileStat> {
        let dir = self
            .db_path()
            .parent()
            .context("the codegen db path has no parent directory")?;
        let probe = dir.join(CLOCK_PROBE);
        std::fs::write(&probe, now_ns().to_le_bytes())
            .with_context(|| format!("writing the clock probe {}", probe.display()))?;
        self.fs()
            .lstat(&probe)
            .with_context(|| format!("reading the clock probe {}", probe.display()))
    }

    pub(super) fn require_store(&self) -> Result<&Store> {
        self.open_store()?.with_context(|| {
            format!(
                "no codegen index at {}: a write-back's caller creates it \
                 (create_db, under the import lock) before taking the target lock",
                self.db_path().display()
            )
        })
    }

    /// `meta.no_section_hint_shown`; `false` while no db exists.
    pub fn no_section_hint_shown(&self) -> Result<bool> {
        match self.open_store()? {
            Some(s) => s.no_section_hint_shown(),
            None => Ok(false),
        }
    }

    /// Write protocol step 2, under the target's codegen lock (`guard`, for
    /// `plan`'s addr). The db must exist: a caller that found none took the
    /// import lock, ran [`CodegenIndex::create_db`] and released it first.
    pub fn begin_write_back(
        self: &Arc<Self>,
        guard: TargetLockGuard,
        plan: Plan,
    ) -> Result<WriteBack> {
        ensure!(
            guard.addr() == plan.addr,
            "write-back of {} under the codegen lock of {}",
            plan.addr,
            guard.addr()
        );
        let store = self.require_store()?;
        let section = self.section()?;
        let fs = self.fs().as_ref();
        let root = self.root();
        let addr = plan.addr;
        let mut rows: FxHashMap<Vec<u8>, Row> = store
            .rows_for_addr(&addr)?
            .into_iter()
            .map(|r| (r.path.clone(), r))
            .collect();
        let mut entries = Vec::with_capacity(plan.landings.len());
        for landing in plan.landings {
            let row = match rows.remove(&landing.path) {
                Some(r) => Some(r),
                None => store.row(&landing.path)?,
            };
            let sel = select(fs, root, &section, &addr, &landing, row.as_ref())?;
            entries.push(Entry { landing, sel });
        }
        let leftovers: Vec<Row> = rows
            .into_values()
            .filter(|r| r.state != RowState::Dropped)
            .collect();

        let writes: Vec<&Landing> = entries
            .iter()
            .filter(|e| e.sel.action == EntryAction::Write)
            .map(|e| &e.landing)
            .collect();
        let pending_generation = if writes.is_empty() {
            None
        } else {
            let committed = store.write(|txn| {
                for landing in &writes {
                    let mut row = match txn.row(&landing.path)? {
                        Some(r) if r.addr == addr => r,
                        _ => Row::new(landing.path.clone(), addr.as_str(), landing.kind()),
                    };
                    if row.kind != landing.kind() {
                        row.kind = landing.kind();
                        row.record = None;
                        row.link_target = None;
                    }
                    row.output = Some(landing.output.clone());
                    row.pending_hash = Some(landing.hash().into_owned());
                    txn.put(&row)?;
                }
                self.fault(Fault::PendingCommit)
            })?;
            self.publish_committed(&committed);
            Some(committed.generation)
        };
        Ok(WriteBack {
            index: Arc::clone(self),
            _guard: guard,
            addr,
            entries,
            leftovers,
            pending_generation,
            mark_hint: false,
        })
    }

    /// For a command holding the target's lock (`codegen keep`, `discard`,
    /// `status`): settle each of its pending rows from a fresh hash of the
    /// file. If the file holds the pending bytes, they become the record. If it
    /// holds the recorded bytes, the pending mark is cleared. Anything else is
    /// an interrupted write-back: the row stays pending, and is reported with
    /// the target to rebuild.
    pub fn settle_pending(&self, guard: &TargetLockGuard) -> Result<Vec<PendingSettled>> {
        let Some(store) = self.open_store()? else {
            return Ok(Vec::new());
        };
        let fs = self.fs().as_ref();
        let mut clock = FsClock::new(self);
        let mut out = Vec::new();
        let mut changes = Vec::new();
        for row in store.rows_for_addr(guard.addr())? {
            let Some(pending) = row.pending_hash.as_deref() else {
                continue;
            };
            let abs = self.root().join(rel_path(&row.path));
            let st = lstat_opt(fs, &abs)?;
            let fresh = fresh_row_hash(fs, &abs, row.kind, st.as_ref())?;
            let outcome = match (&fresh, st) {
                (Some((h, _)), Some(_)) if h == pending => PendingOutcome::Recorded,
                (Some((h, _)), _) if row.record.as_ref().is_some_and(|r| &r.hash == h) => {
                    PendingOutcome::Cleared
                }
                _ => PendingOutcome::Interrupted,
            };
            out.push(PendingSettled {
                path: row.path.clone(),
                outcome,
            });
            if let (PendingOutcome::Recorded, Some(st), Some((h, link))) = (outcome, st, fresh) {
                let written_at = clock.written_at(&st)?;
                changes.push((row.path, Some((record_of(h, &st, written_at), link))));
            } else if outcome == PendingOutcome::Cleared {
                changes.push((row.path, None));
            }
        }
        if changes.is_empty() {
            return Ok(out);
        }
        let addr = guard.addr();
        let committed = store.write(|txn| {
            for (path, recorded) in changes {
                let Some(mut row) = txn.row(&path)?.filter(|r| r.addr == addr) else {
                    continue;
                };
                if let Some((record, link)) = recorded {
                    row.record = Some(record);
                    row.state = RowState::Written;
                    if row.kind == RowKind::Symlink {
                        row.link_target = link;
                    }
                }
                row.pending_hash = None;
                txn.put(&row)?;
            }
            Ok(())
        })?;
        self.publish_committed(&committed);
        Ok(out)
    }
}

/// Whether the db's row at `row.path` is still the one step 2 read: the
/// same owner and the same pending mark.
fn still_ours(store: &Store, row: &Row) -> Result<bool> {
    Ok(store
        .row(&row.path)?
        .is_some_and(|now| now.addr == row.addr && now.pending_hash == row.pending_hash))
}

enum LeftoverFate {
    /// Unlinked (or already gone): delete the row by `(path, addr)`.
    Delete,
    /// The file is one of this write-back's landings under another name
    /// (another casing on a case-folding filesystem): delete the row, never
    /// the file, which the landing's row now records.
    SameFileAsLanding,
    /// Keep the file; the row becomes `dropped`, its pending mark settled
    /// when the file proves it (`Some(record)`: the pending bytes landed;
    /// `clear`: the recorded bytes are there).
    Drop {
        record: Option<(Record, Option<Vec<u8>>)>,
        clear_pending: bool,
    },
}

impl WriteBack {
    /// The entries the engine must write at step 3, in landing order.
    pub fn writes(&self) -> impl Iterator<Item = &Landing> {
        self.entries
            .iter()
            .filter(|e| e.sel.action == EntryAction::Write)
            .map(|e| &e.landing)
    }

    /// What step 2 decided for each landing entry, in landing order.
    pub fn actions(&self) -> impl Iterator<Item = (&Landing, EntryAction)> {
        self.entries.iter().map(|e| (&e.landing, e.sel.action))
    }

    /// The generation of step 2's commit; `None` when nothing was marked
    /// pending (nothing to write).
    pub fn pending_generation(&self) -> Option<u64> {
        self.pending_generation
    }

    pub fn addr(&self) -> &str {
        &self.addr
    }

    /// Record `meta.no_section_hint_shown` in step 4's transaction.
    pub fn mark_no_section_hint_shown(&mut self) {
        self.mark_hint = true;
    }

    /// Write protocol step 4. `inside_current_copy_output` says whether a
    /// root-relative path is still covered by one of the target's current
    /// `copy` outputs. A leftover is deleted only if it is covered and heph
    /// wrote it.
    pub fn settle(
        self,
        inside_current_copy_output: &dyn Fn(&[u8]) -> bool,
    ) -> Result<SettleReport> {
        self.settle_with(inside_current_copy_output, &|_| false)
    }

    /// [`settle`](Self::settle), then remove the directories the deleted
    /// leftovers left empty, as `rsync --delete` would.
    ///
    /// Only a directory for which `below_copy_output_root` is true is a
    /// candidate: one strictly below the root of a current `copy` output (a dir
    /// output's directory, a glob's literal prefix). So an output's own
    /// directory and everything above it stay, even empty.
    pub fn settle_with(
        self,
        inside_current_copy_output: &dyn Fn(&[u8]) -> bool,
        below_copy_output_root: &dyn Fn(&[u8]) -> bool,
    ) -> Result<SettleReport> {
        let index = &self.index;
        let fs = index.fs().as_ref();
        let root = index.root();
        let mut clock = FsClock::new(index);
        let mut report = SettleReport::default();

        // File IO first, outside any transaction, so that it never holds the
        // db's write lock.
        let mut recorded: Vec<(&Entry, Record, Option<Vec<u8>>)> = Vec::new();
        for e in self
            .entries
            .iter()
            .filter(|e| e.sel.action == EntryAction::Write)
        {
            let l = &e.landing;
            let abs = root.join(rel_path(&l.path));
            let st = lstat_opt(fs, &abs)?.with_context(|| {
                format!(
                    "settling {}: the file just written is missing",
                    abs.display()
                )
            })?;
            let link = match &l.content {
                LandingContent::File { .. } => {
                    ensure!(
                        st.kind == StatKind::File,
                        "settling {}: not a regular file after the write",
                        abs.display()
                    );
                    None
                }
                LandingContent::Symlink { target } => {
                    let got = read_link_opt(fs, &abs)?;
                    if st.kind != StatKind::Symlink || got.as_deref() != Some(target.as_slice()) {
                        bail!(
                            "settling {}: not the symlink to {} just written",
                            abs.display(),
                            String::from_utf8_lossy(target)
                        );
                    }
                    got
                }
            };
            if e.sel.edited {
                report.overwritten_edits.push(l.path.clone());
            }
            let written_at = clock.written_at(&st)?;
            recorded.push((e, record_of(l.hash().into_owned(), &st, written_at), link));
        }

        // Every landing's `(dev, ino)`, to find a leftover that is the same
        // file as a landing. On APFS, a dir output that produced `gen/A.go`
        // and now produces `gen/a.go` writes into `A.go`, or skips equal
        // bytes. The leftover row `gen/A.go` then names the file just recorded
        // as `gen/a.go`. Unlinking it on its matching hash would delete the
        // only copy, and dropping it would leave a row at the on-disk name.
        //
        // The landing's row keeps the declared name, as on Linux. A lookup of
        // the on-disk casing finds it by fold key and inode, so both hosts
        // answer `Generated` for both names.
        let landed: FxHashSet<(u64, u64)> = if self.leftovers.is_empty() {
            FxHashSet::default()
        } else {
            let mut set: FxHashSet<(u64, u64)> =
                recorded.iter().map(|(_, r, _)| (r.dev, r.ino)).collect();
            for e in self
                .entries
                .iter()
                .filter(|e| e.sel.action != EntryAction::Write)
            {
                let abs = root.join(rel_path(&e.landing.path));
                if let Some(st) = lstat_opt(fs, &abs)? {
                    set.insert((st.dev, st.ino));
                }
            }
            set
        };

        let mut fates: Vec<(&Row, LeftoverFate)> = Vec::with_capacity(self.leftovers.len());
        for row in &self.leftovers {
            let abs = root.join(rel_path(&row.path));
            let Some(st) = lstat_opt(fs, &abs)? else {
                // Dangling: nothing to unlink, the row goes.
                fates.push((row, LeftoverFate::Delete));
                continue;
            };
            if landed.contains(&(st.dev, st.ino)) {
                // Never unlinked, never dropped. A hard link a user made
                // between a leftover and a landing gets here too. Its file is
                // kept, which is safe: heph must not delete a file it may not
                // have written.
                fates.push((row, LeftoverFate::SameFileAsLanding));
                continue;
            }
            let fresh = fresh_row_hash(fs, &abs, row.kind, Some(&st))?;
            let hash = fresh.as_ref().map(|(h, _)| h.as_str());
            let is_pending = hash.is_some() && hash == row.pending_hash.as_deref();
            let is_record = hash.is_some() && row.record.as_ref().map(|r| r.hash.as_str()) == hash;
            // Delete only a file that heph is known to have written: the row is
            // `written`, a fresh hash of the file equals its record or its
            // pending hash, and the path is inside a current output.
            //
            // The row was read at step 2 under this target's lock only. With
            // overlapping outputs, another target may have taken the path
            // since. It may have marked the path pending for these same bytes,
            // so that its mover skips the write. So re-read the row right
            // before the unlink, and keep the file unless the row is still this
            // target's, with the pending mark step 2 saw. The settle
            // transaction below checks the addr again before it changes the row.
            if row.state == RowState::Written
                && (is_record || is_pending)
                && inside_current_copy_output(&row.path)
                && still_ours(index.require_store()?, row)?
            {
                fs.unlink(&abs)
                    .with_context(|| format!("deleting {}", abs.display()))?;
                fates.push((row, LeftoverFate::Delete));
                continue;
            }
            let record = match fresh {
                Some((h, link)) if is_pending => {
                    Some((record_of(h, &st, clock.written_at(&st)?), link))
                }
                _ => None,
            };
            fates.push((
                row,
                LeftoverFate::Drop {
                    record,
                    clear_pending: is_record,
                },
            ));
        }
        report.removed_dirs = remove_emptied_dirs(
            fs,
            root,
            fates
                .iter()
                .filter(|(_, f)| matches!(f, LeftoverFate::Delete))
                .map(|(row, _)| row.path.as_slice()),
            below_copy_output_root,
        );
        index.fault(Fault::AfterUnlink)?;

        let flags: Vec<&[u8]> = self
            .entries
            .iter()
            .filter(|e| e.sel.action == EntryAction::FlagOnly)
            .map(|e| e.landing.path.as_slice())
            .collect();
        if recorded.is_empty() && fates.is_empty() && flags.is_empty() && !self.mark_hint {
            return Ok(report);
        }

        let store = index.require_store()?;
        let addr = self.addr.as_str();
        let committed = store.write(|txn| {
            for (e, record, link) in recorded {
                let l = &e.landing;
                let mut row = match txn.row(&l.path)? {
                    Some(r) if r.addr == addr => r,
                    _ => Row::new(l.path.clone(), addr, l.kind()),
                };
                row.kind = l.kind();
                row.output = Some(l.output.clone());
                row.record = Some(record);
                row.link_target = link;
                row.pending_hash = None;
                row.state = RowState::Written;
                row.seen_in_section |= e.sel.matched;
                txn.put(&row)?;
            }
            for path in flags {
                if let Some(mut row) = txn.row(path)?.filter(|r| r.addr == addr) {
                    row.seen_in_section = true;
                    txn.put(&row)?;
                }
            }
            for (left, fate) in fates {
                match fate {
                    LeftoverFate::Delete => {
                        txn.delete(&left.path, addr)?;
                        report.deleted.push(left.path.clone());
                    }
                    LeftoverFate::SameFileAsLanding => {
                        txn.delete(&left.path, addr)?;
                    }
                    LeftoverFate::Drop {
                        record,
                        clear_pending,
                    } => {
                        let Some(mut row) = txn.row(&left.path)?.filter(|r| r.addr == addr) else {
                            continue;
                        };
                        row.state = RowState::Dropped;
                        if let Some((record, link)) = record {
                            row.record = Some(record);
                            if row.kind == RowKind::Symlink {
                                row.link_target = link;
                            }
                            row.pending_hash = None;
                        } else if clear_pending {
                            row.pending_hash = None;
                        }
                        txn.put(&row)?;
                        report.dropped.push(left.path.clone());
                    }
                }
            }
            if self.mark_hint {
                txn.set_no_section_hint_shown()?;
            }
            index.fault(Fault::SettleCommit)
        })?;
        index.publish_committed(&committed);
        report.generation = Some(committed.generation);
        Ok(report)
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::codegen_index::lookup::{LookupMeta, StatusKind, StatusReason};
    use crate::codegen_index::testfs::{Fake, TestFs, Ws, file_stat, guard, hash, ws, ws_no_db};

    const ADDR: &str = "//p:gen";

    type Rev<'a> = &'a [(&'a str, &'a [u8])];

    fn landings(rev: Rev<'_>) -> Vec<Landing> {
        rev.iter()
            .map(|(p, b)| Landing {
                path: p.as_bytes().to_vec(),
                output: "out".into(),
                content: LandingContent::File {
                    hash: hash(b),
                    x: false,
                },
            })
            .collect()
    }

    /// Every path under `gen/` is inside the target's current copy output.
    fn inside(p: &[u8]) -> bool {
        p.starts_with(b"gen/")
    }

    fn plan(w: &Ws, addr: &str, rev: Rev<'_>) -> Option<Plan> {
        w.snap().needs_write_back(addr, &landings(rev)).unwrap()
    }

    /// Step 3: the engine writes what step 2 selected.
    fn write_bytes(w: &Ws, wb: &WriteBack, rev: Rev<'_>) {
        for l in wb.writes() {
            let (p, b) = rev
                .iter()
                .find(|(p, _)| p.as_bytes() == l.path.as_slice())
                .unwrap();
            w.write(p, b);
        }
    }

    /// A whole write-back of `rev`; `None` when step 1 found nothing to do.
    fn run(w: &Ws, addr: &str, rev: Rev<'_>) -> Option<SettleReport> {
        let plan = plan(w, addr, rev)?;
        let wb = w.index.begin_write_back(guard(addr), plan).unwrap();
        write_bytes(w, &wb, rev);
        Some(wb.settle(&inside).unwrap())
    }

    fn status(w: &Ws, rel: &str) -> (StatusKind, Option<StatusReason>) {
        let s = w.snap();
        let st = s.status(rel.as_bytes(), &LookupMeta::point(false)).unwrap();
        (st.kind, st.reason)
    }

    fn pending(w: &Ws, rel: &str) -> bool {
        w.db_row(rel).is_some_and(|r| r.pending_hash.is_some())
    }

    fn rows(w: &Ws, addr: &str) -> Vec<(String, RowState)> {
        let mut v: Vec<_> = w
            .index
            .store()
            .unwrap()
            .rows_for_addr(addr)
            .unwrap()
            .into_iter()
            .map(|r| (String::from_utf8(r.path).unwrap(), r.state))
            .collect();
        v.sort_by(|a, b| a.0.cmp(&b.0));
        v
    }

    const REV1: Rev<'static> = &[("gen/a", b"a1"), ("gen/b", b"b1")];
    const REV2: Rev<'static> = &[("gen/a", b"a2")];

    #[test]
    fn first_write_back_records_every_entry() {
        let w = ws();
        let r = run(&w, ADDR, REV1).unwrap();
        assert!(r.generation.is_some());
        for p in ["gen/a", "gen/b"] {
            let row = w.db_row(p).unwrap();
            assert!(row.pending_hash.is_none() && row.record.is_some(), "{p}");
            assert_eq!(row.output.as_deref(), Some("out"));
            assert_eq!(
                status(&w, p),
                (StatusKind::Generated, Some(StatusReason::Recorded))
            );
        }
    }

    #[test]
    fn warm_run_writes_nothing_even_with_dropped_rows() {
        let w = ws();
        // An imported row the target no longer produces ends up `dropped`.
        w.write("gen/i", b"imported");
        let mut imported = w.recorded("gen/i", ADDR);
        imported.state = RowState::Imported;
        w.put(&[imported]);
        run(&w, ADDR, REV1).unwrap();
        assert!(rows(&w, ADDR).contains(&("gen/i".into(), RowState::Dropped)));
        let g = w.generation();
        assert!(plan(&w, ADDR, REV1).is_none(), "a warm run has no plan");
        assert!(run(&w, ADDR, REV1).is_none());
        assert_eq!(w.generation(), g, "no commit, no generation move");
    }

    #[test]
    fn pending_row_always_needs_work() {
        let w = ws();
        run(&w, ADDR, REV1).unwrap();
        let mut row = w.db_row("gen/a").unwrap();
        // The bytes and the record are equal: only the pending mark is left.
        row.pending_hash = row.record.as_ref().map(|r| r.hash.clone());
        w.put(&[row]);
        let wb = w
            .index
            .begin_write_back(guard(ADDR), plan(&w, ADDR, REV1).unwrap())
            .unwrap();
        let writes: Vec<_> = wb.writes().map(|l| l.path.clone()).collect();
        assert_eq!(writes, vec![b"gen/a".to_vec()]);
        write_bytes(&w, &wb, REV1);
        wb.settle(&inside).unwrap();
        assert!(!pending(&w, "gen/a"));
        assert!(plan(&w, ADDR, REV1).is_none());
    }

    #[test]
    fn leftover_deleted_only_after_fresh_hash() {
        let w = ws();
        run(
            &w,
            ADDR,
            &[("gen/a", b"a1"), ("gen/b", b"b1"), ("gen/c", b"c1")],
        )
        .unwrap();
        // `gen/b` has the recorded stat but other bytes. A matching stat is not
        // enough to delete a file: only a fresh hash is.
        let rec = w.db_row("gen/b").unwrap().record.unwrap();
        w.write("gen/b", b"XX");
        let st = FileStat {
            kind: StatKind::File,
            size: rec.size,
            mtime_ns: rec.mtime_ns,
            ino: rec.ino,
            dev: rec.dev,
            mode: rec.mode,
        };
        w.fs.fake(&w.abs("gen/b"), Fake::Stat(st));
        let r = run(&w, ADDR, REV2).unwrap();
        assert_eq!(r.deleted, vec![b"gen/c".to_vec()]);
        assert_eq!(r.dropped, vec![b"gen/b".to_vec()]);
        assert_eq!(w.read("gen/b").as_deref(), Some(&b"XX"[..]), "kept");
        assert!(w.read("gen/c").is_none(), "heph's own bytes deleted");
        assert!(w.db_row("gen/c").is_none());
        assert_eq!(w.db_row("gen/b").unwrap().state, RowState::Dropped);
    }

    #[test]
    fn leftover_outside_current_copy_output_is_dropped() {
        let w = ws();
        run(&w, ADDR, &[("gen/a", b"a1"), ("old/x", b"x1")]).unwrap();
        let r = run(&w, ADDR, REV2).unwrap();
        assert_eq!(r.dropped, vec![b"old/x".to_vec()]);
        assert!(w.read("old/x").is_some());
    }

    /// A dir output produced `gen/A.go` and now produces `gen/a.go`. On a
    /// case-folding filesystem the two names are one file, so the leftover
    /// row `gen/A.go` is the landing under its old name. Staged on every host
    /// by giving `gen/A.go` the landing's stat.
    fn casing_rename(bytes: &[u8]) -> (Ws, SettleReport) {
        let w = ws();
        w.section(&["/gen"]);
        run(&w, ADDR, &[("gen/A.go", b"x")]).unwrap();
        let rev: Rev<'_> = &[("gen/a.go", bytes)];
        let wb = w
            .index
            .begin_write_back(guard(ADDR), plan(&w, ADDR, rev).unwrap())
            .unwrap();
        write_bytes(&w, &wb, rev);
        // On a case-sensitive host `gen/A.go` is a second file: give it the
        // landing's bytes too, so a lookup hashing it reads what APFS would.
        w.write("gen/A.go", bytes);
        let landed = crate::codegen_index::fs::lstat(&w.abs("gen/a.go")).unwrap();
        w.fs.fake(&w.abs("gen/A.go"), Fake::Stat(landed));
        let r = wb.settle(&inside).unwrap();
        (w, r)
    }

    /// Overlapping outputs: after A read its leftover `gen/o` at step 2
    /// (under A's lock only), B took the path and marked it pending for the
    /// same bytes, so B's mover will skip the write. A's unlink would leave
    /// B to settle a file that is gone.
    #[test]
    fn leftover_taken_by_another_target_since_step_2_is_not_unlinked() {
        let w = ws();
        run(&w, ADDR, &[("gen/a", b"a1"), ("gen/o", b"o1")]).unwrap();
        let wb = w
            .index
            .begin_write_back(guard(ADDR), plan(&w, ADDR, &[("gen/a", b"a1")]).unwrap())
            .unwrap();
        let mut theirs = w.db_row("gen/o").unwrap();
        theirs.addr = "//p:other".into();
        theirs.pending_hash = Some(hash(b"o1"));
        w.put(&[theirs.clone()]);
        let r = wb.settle(&inside).unwrap();
        assert!(r.deleted.is_empty(), "unlinked another target's file");
        assert_eq!(w.read("gen/o").as_deref(), Some(&b"o1"[..]));
        let row = w.db_row("gen/o").unwrap();
        assert_eq!(row.addr, "//p:other");
        assert_eq!(row.pending_hash, theirs.pending_hash);
        assert_eq!(row.state, RowState::Written);
    }

    #[test]
    fn leftover_that_is_a_landing_under_another_casing_keeps_the_file() {
        for bytes in [&b"x"[..], b"y"] {
            let (w, r) = casing_rename(bytes);
            let what = String::from_utf8_lossy(bytes);
            assert!(r.deleted.is_empty(), "{what}: unlinked the landing");
            assert!(r.dropped.is_empty(), "{what}: dropped the landing");
            assert!(w.db_row("gen/A.go").is_none(), "{what}: old row kept");
            assert_eq!(rows(&w, ADDR), [("gen/a.go".into(), RowState::Written)]);
            assert_eq!(w.read("gen/a.go").as_deref(), Some(bytes), "{what}");
            // Both names read as the landing, as on Linux: the row keeps the
            // declared name, and the on-disk one is a fold hit by inode.
            for p in ["gen/a.go", "gen/A.go"] {
                assert_eq!(status(&w, p).0, StatusKind::Generated, "{what}: {p}");
            }
            assert!(plan(&w, ADDR, &[("gen/a.go", bytes)]).is_none(), "{what}");
        }
    }

    /// The same on the real filesystem; asserts only where it folds case.
    #[test]
    fn casing_rename_on_the_real_fs() {
        let w = ws();
        run(&w, ADDR, &[("gen/A.go", b"x")]).unwrap();
        if !w.abs("gen/a.go").exists() {
            return; // case-sensitive: two files, covered by the test above
        }
        let r = run(&w, ADDR, &[("gen/a.go", b"x")]).unwrap();
        assert!(r.deleted.is_empty(), "unlinked the only file");
        assert_eq!(w.read("gen/a.go").as_deref(), Some(&b"x"[..]));
        assert_eq!(rows(&w, ADDR), [("gen/a.go".into(), RowState::Written)]);
        for p in ["gen/a.go", "gen/A.go"] {
            assert_eq!(status(&w, p).0, StatusKind::Generated, "{p}");
        }
    }

    #[test]
    fn imported_leftover_dropped_not_deleted() {
        let w = ws();
        w.write("gen/i", b"imported");
        let mut imported = w.recorded("gen/i", ADDR);
        imported.state = RowState::Imported;
        imported.output = None;
        w.put(&[imported]);
        let r = run(&w, ADDR, REV2).unwrap();
        assert_eq!(r.dropped, vec![b"gen/i".to_vec()]);
        assert!(r.deleted.is_empty());
        assert_eq!(w.read("gen/i").as_deref(), Some(&b"imported"[..]));
    }

    #[test]
    fn imported_row_produced_again_becomes_written() {
        let w = ws();
        w.write("gen/a", b"a2");
        let mut imported = w.recorded("gen/a", ADDR);
        imported.state = RowState::Imported;
        imported.output = None;
        w.put(&[imported]);
        run(&w, ADDR, REV2).unwrap();
        let row = w.db_row("gen/a").unwrap();
        assert_eq!(row.state, RowState::Written);
        assert_eq!(row.output.as_deref(), Some("out"));
    }

    #[test]
    fn interleaved_write_backs_each_write_one_revision() {
        let rev_a: Rev<'_> = &[("gen/a", b"A1"), ("gen/b", b"B1")];
        let rev_b: Rev<'_> = &[("gen/a", b"A2"), ("gen/c", b"C2")];
        for (first, second) in [(rev_a, rev_b), (rev_b, rev_a)] {
            let w = ws();
            run(&w, ADDR, &[("gen/a", b"A0"), ("gen/d", b"D0")]).unwrap();
            // Both plans from one snapshot, before either takes the lock.
            let p1 = plan(&w, ADDR, first).unwrap();
            let p2 = plan(&w, ADDR, second).unwrap();
            for (p, rev) in [(p1, first), (p2, second)] {
                let wb = w.index.begin_write_back(guard(ADDR), p).unwrap();
                write_bytes(&w, &wb, rev);
                wb.settle(&inside).unwrap();
            }
            // Exactly `second`, never a mix.
            let want: Vec<(String, RowState)> = second
                .iter()
                .map(|(p, _)| ((*p).to_owned(), RowState::Written))
                .collect();
            assert_eq!(rows(&w, ADDR), want);
            for (p, b) in second {
                assert_eq!(w.read(p).as_deref(), Some(*b));
                assert_eq!(status(&w, p).0, StatusKind::Generated);
            }
            for p in ["gen/a", "gen/b", "gen/c", "gen/d"] {
                if !second.iter().any(|(q, _)| *q == p) {
                    assert!(w.read(p).is_none(), "{p} left behind");
                }
            }
            assert!(plan(&w, ADDR, second).is_none());
        }
    }

    #[test]
    fn another_addrs_row_never_touched() {
        let w = ws();
        w.write("gen/z", b"z");
        let other = w.recorded("gen/z", "//q:other");
        w.put(std::slice::from_ref(&other));
        run(&w, ADDR, REV1).unwrap();
        run(&w, ADDR, REV2).unwrap();
        let after = w.db_row("gen/z").unwrap();
        assert_eq!((after.addr, after.record), (other.addr, other.record));
        assert_eq!(w.read("gen/z").as_deref(), Some(&b"z"[..]));
    }

    #[test]
    fn new_section_match_flags_once_then_warm() {
        let w = ws();
        run(&w, ADDR, REV2).unwrap();
        assert!(!w.db_row("gen/a").unwrap().seen_in_section);
        w.section(&["/gen"]);
        let wb = w
            .index
            .begin_write_back(guard(ADDR), plan(&w, ADDR, REV2).unwrap())
            .unwrap();
        assert_eq!(wb.writes().count(), 0);
        assert_eq!(wb.pending_generation(), None, "no step-2 commit");
        assert_eq!(
            wb.actions().map(|(_, a)| a).collect::<Vec<_>>(),
            vec![EntryAction::FlagOnly]
        );
        wb.settle(&inside).unwrap();
        assert!(w.db_row("gen/a").unwrap().seen_in_section);
        assert!(plan(&w, ADDR, REV2).is_none());
    }

    #[test]
    fn hand_edit_is_reported_when_overwritten() {
        let w = ws();
        run(&w, ADDR, REV2).unwrap();
        w.write("gen/a", b"hand edit");
        let r = run(&w, ADDR, REV2).unwrap();
        assert_eq!(r.overwritten_edits, vec![b"gen/a".to_vec()]);
        assert_eq!(w.read("gen/a").as_deref(), Some(&b"a2"[..]));
    }

    /// Writes back `gen/a`, with injected stats for the written file and the
    /// clock probe, then changes the file's bytes without changing its stat.
    /// Returns what a lookup answers, and how many content hashes it took.
    fn clock_case(file: FileStat, probe: FileStat) -> ((StatusKind, Option<StatusReason>), u64) {
        let w = ws();
        let rev: Rev<'_> = &[("gen/a", b"a1")];
        w.section(&["/gen"]);
        let wb = w
            .index
            .begin_write_back(guard(ADDR), plan(&w, ADDR, rev).unwrap())
            .unwrap();
        write_bytes(&w, &wb, rev);
        w.fs.fake(&w.abs("gen/a"), Fake::Stat(file));
        let probe_path = w.index.db_path().parent().unwrap().join(CLOCK_PROBE);
        w.fs.fake(&probe_path, Fake::Stat(probe));
        wb.settle(&inside).unwrap();
        assert!(probe_path.exists(), "settle writes the clock probe");
        let rec = w.db_row("gen/a").unwrap().record.unwrap();
        assert_eq!(rec.mtime_ns, file.mtime_ns);
        w.write("gen/a", b"zz");
        let before = TestFs::count(&w.fs.content_hashes);
        let got = status(&w, "gen/a");
        (got, TestFs::count(&w.fs.content_hashes) - before)
    }

    #[test]
    fn record_from_an_earlier_fs_tick_is_stat_trusted() {
        // The file's mtime is strictly older than the probe's: git's rule
        // trusts the stat, so the changed bytes behind it go unhashed.
        let (got, hashed) = clock_case(
            file_stat(2, 1_000_000_000, 7, 1),
            file_stat(8, 2_000_000_000, 9, 1),
        );
        assert_eq!(got, (StatusKind::Generated, Some(StatusReason::Recorded)));
        assert_eq!(hashed, 0);
    }

    #[test]
    fn record_from_the_probes_fs_tick_is_hashed() {
        // Same tick as the probe: racy, so the lookup hashes and sees the edit.
        let (got, hashed) = clock_case(
            file_stat(2, 1_000_000_000, 7, 1),
            file_stat(8, 1_000_000_000, 9, 1),
        );
        assert_eq!(got, (StatusKind::Modified, Some(StatusReason::Edited)));
        assert_eq!(hashed, 1);
    }

    #[test]
    fn record_on_another_device_than_the_probe_is_hashed() {
        // The probe's clock says nothing about another device: `written_at`
        // falls back behind the wall clock, so a file written now stays racy.
        let now = now_ns();
        let (got, hashed) = clock_case(
            file_stat(2, now, 7, 1),
            file_stat(8, now.saturating_add(5_000_000_000), 9, 2),
        );
        assert_eq!(got, (StatusKind::Modified, Some(StatusReason::Edited)));
        assert_eq!(hashed, 1);
    }

    #[test]
    fn symlink_landing_recorded_by_target() {
        let w = ws();
        let l = vec![Landing {
            path: b"gen/l".to_vec(),
            output: "out".into(),
            content: LandingContent::Symlink {
                target: b"a".to_vec(),
            },
        }];
        let p = w.snap().needs_write_back(ADDR, &l).unwrap().unwrap();
        let wb = w.index.begin_write_back(guard(ADDR), p).unwrap();
        std::fs::create_dir_all(w.abs("gen")).unwrap();
        std::os::unix::fs::symlink("a", w.abs("gen/l")).unwrap();
        wb.settle(&inside).unwrap();
        let row = w.db_row("gen/l").unwrap();
        assert_eq!(row.link_target.as_deref(), Some(&b"a"[..]));
        assert_eq!(status(&w, "gen/l").0, StatusKind::Generated);
        assert!(w.snap().needs_write_back(ADDR, &l).unwrap().is_none());
    }

    #[test]
    fn no_section_hint_recorded_in_settle() {
        let w = ws();
        assert!(!w.index.no_section_hint_shown().unwrap());
        let mut wb = w
            .index
            .begin_write_back(guard(ADDR), plan(&w, ADDR, REV2).unwrap())
            .unwrap();
        wb.mark_no_section_hint_shown();
        write_bytes(&w, &wb, REV2);
        wb.settle(&inside).unwrap();
        assert!(w.index.no_section_hint_shown().unwrap());
    }

    #[test]
    fn write_back_without_db_errors_clearly() {
        let w = ws_no_db();
        let p = w
            .snap()
            .needs_write_back(ADDR, &landings(REV2))
            .unwrap()
            .unwrap();
        let err = format!(
            "{:#}",
            w.index.begin_write_back(guard(ADDR), p).unwrap_err()
        );
        assert!(err.contains("create_db"), "{err}");
    }

    #[test]
    fn write_back_under_another_targets_lock_is_refused() {
        let w = ws();
        let p = plan(&w, ADDR, REV2).unwrap();
        let err = w.index.begin_write_back(guard("//q:other"), p).unwrap_err();
        assert!(format!("{err}").contains("//q:other"), "{err}");
    }

    // Store and crash points.

    #[test]
    fn crash_after_pending_commit_keeps_file_excluded() {
        let w = ws();
        run(&w, ADDR, REV2).unwrap();
        let rev: Rev<'_> = &[("gen/a", b"a3"), ("gen/n", b"n3")];
        let wb = w
            .index
            .begin_write_back(guard(ADDR), plan(&w, ADDR, rev).unwrap())
            .unwrap();
        drop(wb); // crash: no byte moved
        // The old bytes still match the record, but the row is pending.
        assert_eq!(
            status(&w, "gen/a"),
            (StatusKind::Generated, Some(StatusReason::Pending))
        );
        assert!(pending(&w, "gen/a") && pending(&w, "gen/n"));
    }

    #[test]
    fn crash_mid_write_partial_file_excluded() {
        let w = ws();
        let rev: Rev<'_> = &[("gen/a", b"complete bytes")];
        let wb = w
            .index
            .begin_write_back(guard(ADDR), plan(&w, ADDR, rev).unwrap())
            .unwrap();
        w.write("gen/a", b"compl");
        drop(wb);
        assert_eq!(
            status(&w, "gen/a"),
            (StatusKind::Generated, Some(StatusReason::Pending))
        );
        // Another process reads the db, not this one's snapshot.
        let other = CodegenIndex::open(&w.root, &w.root.join(".heph"), w.fs.clone()).unwrap();
        let s = other.snapshot().unwrap();
        let st = s.status(b"gen/a", &LookupMeta::point(false)).unwrap();
        assert_eq!(st.reason, Some(StatusReason::Pending));
    }

    #[test]
    fn crash_before_settle_settled_by_next_write_back() {
        let w = ws();
        let wb = w
            .index
            .begin_write_back(guard(ADDR), plan(&w, ADDR, REV1).unwrap())
            .unwrap();
        write_bytes(&w, &wb, REV1);
        drop(wb); // crash after step 3
        assert!(pending(&w, "gen/a") && pending(&w, "gen/b"));
        run(&w, ADDR, REV1).unwrap();
        assert!(!pending(&w, "gen/a") && !pending(&w, "gen/b"));
        assert_eq!(status(&w, "gen/b").0, StatusKind::Generated);
        assert!(plan(&w, ADDR, REV1).is_none());
    }

    #[test]
    fn crash_after_unlink_leaves_harmless_row() {
        let w = ws();
        run(&w, ADDR, REV1).unwrap();
        w.index.set_fault(|f| {
            if f == Fault::AfterUnlink {
                anyhow::bail!("crash")
            }
            Ok(())
        });
        let wb = w
            .index
            .begin_write_back(guard(ADDR), plan(&w, ADDR, REV2).unwrap())
            .unwrap();
        write_bytes(&w, &wb, REV2);
        wb.settle(&inside).unwrap_err();
        // Unlinked, row still there: a dangling row changes no answer.
        assert!(w.read("gen/b").is_none());
        assert!(w.db_row("gen/b").is_some());
        assert_eq!(status(&w, "gen/b"), (StatusKind::Source, None));
        w.index.set_fault(|_| Ok(()));
        let r = run(&w, ADDR, REV2).unwrap();
        assert_eq!(r.deleted, vec![b"gen/b".to_vec()]);
        assert!(w.db_row("gen/b").is_none());
        assert!(plan(&w, ADDR, REV2).is_none());
    }

    #[test]
    fn failed_pending_commit_aborts_before_bytes_move() {
        let w = ws();
        w.index.set_fault(|f| {
            if f == Fault::PendingCommit {
                anyhow::bail!("disk full")
            }
            Ok(())
        });
        let g = w.generation();
        let err = w
            .index
            .begin_write_back(guard(ADDR), plan(&w, ADDR, REV1).unwrap());
        assert!(err.is_err(), "no WriteBack, so no byte can move");
        assert_eq!(w.generation(), g, "rolled back");
        assert!(w.db_row("gen/a").is_none());
        assert!(w.snap().row(b"gen/a").is_none(), "nothing published");
    }

    #[test]
    fn failed_settle_commit_fails_write_back() {
        let w = ws();
        w.index.set_fault(|f| {
            if f == Fault::SettleCommit {
                anyhow::bail!("disk full")
            }
            Ok(())
        });
        let wb = w
            .index
            .begin_write_back(guard(ADDR), plan(&w, ADDR, REV1).unwrap())
            .unwrap();
        write_bytes(&w, &wb, REV1);
        wb.settle(&inside).unwrap_err();
        // The pending rows stay and keep their files excluded.
        assert!(pending(&w, "gen/a") && pending(&w, "gen/b"));
        assert_eq!(status(&w, "gen/a").1, Some(StatusReason::Pending));
    }

    #[test]
    fn status_settles_pending_rows_under_lock() {
        let w = ws();
        run(&w, ADDR, &[("gen/old", b"old"), ("gen/part", b"p0")]).unwrap();
        let mut rows = Vec::new();
        // The pending bytes landed.
        w.write("gen/landed", b"new");
        let mut landed = Row::new(b"gen/landed".to_vec(), ADDR, RowKind::File);
        landed.pending_hash = Some(hash(b"new"));
        rows.push(landed);
        // The write never landed: the recorded bytes are still there.
        let mut old = w.db_row("gen/old").unwrap();
        old.pending_hash = Some(hash(b"never"));
        rows.push(old);
        // A partial write.
        let mut part = w.db_row("gen/part").unwrap();
        part.pending_hash = Some(hash(b"p1 full"));
        w.write("gen/part", b"p1");
        rows.push(part);
        // No file at all.
        let mut gone = Row::new(b"gen/gone".to_vec(), ADDR, RowKind::File);
        gone.pending_hash = Some(hash(b"g"));
        rows.push(gone);
        w.put(&rows);

        let mut got = w.index.settle_pending(&guard(ADDR)).unwrap();
        got.sort_by(|a, b| a.path.cmp(&b.path));
        let outcomes: Vec<_> = got
            .iter()
            .map(|s| (String::from_utf8_lossy(&s.path).into_owned(), s.outcome))
            .collect();
        assert_eq!(
            outcomes,
            vec![
                ("gen/gone".into(), PendingOutcome::Interrupted),
                ("gen/landed".into(), PendingOutcome::Recorded),
                ("gen/old".into(), PendingOutcome::Cleared),
                ("gen/part".into(), PendingOutcome::Interrupted),
            ]
        );
        let landed = w.db_row("gen/landed").unwrap();
        assert!(landed.pending_hash.is_none());
        assert_eq!(landed.record.map(|r| r.hash), Some(hash(b"new")));
        assert!(!pending(&w, "gen/old"));
        assert!(pending(&w, "gen/part") && pending(&w, "gen/gone"));
        assert_eq!(status(&w, "gen/landed").0, StatusKind::Generated);
        assert_eq!(status(&w, "gen/part").1, Some(StatusReason::Pending));
    }

    #[test]
    fn read_only_index_errors_on_write_back() {
        use std::os::unix::fs::PermissionsExt as _;
        let w = ws();
        let db = w.index.db_path().to_path_buf();
        let p = plan(&w, ADDR, REV1).unwrap();
        for f in [
            db.clone(),
            db.with_extension("db-wal"),
            db.with_extension("db-shm"),
        ] {
            if f.exists() {
                std::fs::set_permissions(&f, std::fs::Permissions::from_mode(0o444)).unwrap();
            }
        }
        if std::fs::OpenOptions::new().write(true).open(&db).is_ok() {
            // Root ignores the mode bits. CI's runners are not root, so a skip
            // there means the test stopped testing anything: fail instead.
            assert!(
                std::env::var_os("CI").is_none(),
                "permissions are not enforced for this user, and CI requires this test to run"
            );
            eprintln!("skipping: permissions are not enforced for this user");
            return;
        }
        let name = db.display().to_string();
        let err = match CodegenIndex::open(&w.root, &w.root.join(".heph"), w.fs.clone()) {
            Err(e) => e,
            Ok(idx) => Arc::new(idx).begin_write_back(guard(ADDR), p).unwrap_err(),
        };
        let err = format!("{err:#}");
        assert!(err.contains(&name), "names the file: {err}");
    }

    /// `remove_emptied_dirs` over a temp tree holding `dirs` (and `files`),
    /// after deleting `deleted`, with every directory below `root_of` (a
    /// `/`-terminated prefix) a candidate.
    fn prune(
        dirs: &[&str],
        files: &[&str],
        deleted: &[&str],
        root_of: &str,
    ) -> (tempfile::TempDir, Vec<String>) {
        let dir = tempfile::tempdir().unwrap();
        for d in dirs {
            std::fs::create_dir_all(dir.path().join(d)).unwrap();
        }
        for f in files {
            std::fs::write(dir.path().join(f), "x").unwrap();
        }
        let fs = TestFs::default();
        let removed = remove_emptied_dirs(
            &fs,
            dir.path(),
            deleted.iter().map(|p| p.as_bytes()),
            &|d: &[u8]| d.starts_with(root_of.as_bytes()),
        );
        let removed = removed
            .into_iter()
            .map(|d| String::from_utf8(d).unwrap())
            .collect();
        (dir, removed)
    }

    /// Siblings emptied by the same write-back take their common parent with
    /// them, whatever order the leftovers came in.
    #[test]
    fn emptied_siblings_remove_their_parent() {
        let (dir, removed) = prune(
            &["nm/a/b", "nm/a/c", "nm/keep"],
            &["nm/keep/f"],
            &["nm/a/b/x", "nm/a/c/y", "nm/a/b/z"],
            "nm/",
        );
        assert_eq!(removed, ["nm/a/b", "nm/a/c", "nm/a"]);
        assert!(dir.path().join("nm/keep/f").exists());
        assert!(dir.path().join("nm").is_dir(), "the root stays");
    }

    /// A directory still holding a file stays, and so does every directory
    /// above it.
    #[test]
    fn non_empty_dir_stops_the_walk() {
        let (dir, removed) = prune(&["nm/a/b/c"], &["nm/a/f"], &["nm/a/b/c/x"], "nm/");
        assert_eq!(removed, ["nm/a/b/c", "nm/a/b"]);
        assert!(dir.path().join("nm/a/f").exists());
    }

    /// The root check is on whole components: `nm/` is no root of `nmx`.
    #[test]
    fn near_miss_root_is_not_a_root() {
        let (dir, removed) = prune(&["nmx/a"], &[], &["nmx/a/x"], "nm/");
        assert!(removed.is_empty(), "{removed:?}");
        assert!(dir.path().join("nmx/a").is_dir());
    }

    /// A leftover at the workspace root has no directory to remove, and an
    /// already-gone directory does not stop its parent from going.
    #[test]
    fn root_level_and_already_gone() {
        let (_dir, removed) = prune(&[], &[], &["x"], "");
        assert!(removed.is_empty());

        let (dir, removed) = prune(&["nm/a"], &[], &["nm/a/gone/x"], "nm/");
        assert_eq!(removed, ["nm/a"]);
        assert!(!dir.path().join("nm/a").exists());
    }

    /// A directory nothing was deleted from is never touched, empty or not.
    #[test]
    fn untouched_empty_dir_stays() {
        let (dir, removed) = prune(&["nm/a", "nm/.vite/deps"], &[], &["nm/a/x"], "nm/");
        assert_eq!(removed, ["nm/a"]);
        assert!(dir.path().join("nm/.vite/deps").is_dir());
    }
}
