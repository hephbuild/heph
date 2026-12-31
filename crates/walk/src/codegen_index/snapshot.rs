//! The in-process view of the index. Base, overlay, publish, reload, fold and
//! region are defined in the vocabulary in [`super`].
//!
//! A [`Snapshot`] holds an immutable [`Base`] and a small [`Overlay`], each in
//! an `Arc`. The base is the rows as of one reload, with a fold multimap and
//! an addr map. The overlay is the rows this process published since, with
//! deletions as tombstones. Each overlay entry is tagged with its commit's
//! `gen` and a process-local publish sequence. A lookup takes the higher `gen`
//! of the two, the overlay winning a tie.
//!
//! [`State`] is the current pair plus `loaded_through` and the generations
//! this process published above it. The index keeps it behind an `RwLock`
//! held only to clone or swap; the rules for changing it live here, so they
//! can be tested without a db:
//!
//! - **publish** writes its own entries into a persistent copy of the
//!   overlay (never a deep clone, never the base), takes the next sequence,
//!   and advances `loaded_through` contiguously;
//! - **reload install** replaces the base, keeps every overlay entry whose
//!   `gen` is above the reload's generation, then advances contiguously;
//! - **fold install** replaces the base with base + the overlay as copied at
//!   sequence `S`, and keeps every overlay entry published after the copy
//!   (sequence ≥ `S`). It compares sequences, not `gen`s, because publishes
//!   can arrive out of `gen` order.

use super::fs::IndexFs;
use super::section::Section;
use super::store::Row;
use rustc_hash::{FxHashMap, FxHashSet};
use std::collections::BTreeSet;
use std::path::PathBuf;
use std::sync::{Arc, OnceLock};

/// The rows as of one reload (or a fold of one).
#[derive(Debug, Default, Clone)]
pub struct Base {
    rows: FxHashMap<Vec<u8>, Row>,
    /// `fold → [path]`. May list a path whose row has gone (a fold applies a
    /// tombstone without pruning it): readers resolve each path through
    /// [`Snapshot::row`].
    fold: FxHashMap<u64, Vec<Vec<u8>>>,
    /// `addr → [path]` of `rows`, built on the first call that asks. A
    /// write-back's check asks ([`Snapshot::rows_for_addr`]) and a glob never
    /// does, so a reload for a glob does not pay for it. A fold starts it
    /// empty again.
    by_addr: OnceLock<FxHashMap<String, Vec<Vec<u8>>>>,
    /// Paths a fold deleted since the reload, with the deleting `gen`: a
    /// late publish below it must not bring the row back (see
    /// [`State::publish`]). Disjoint from `rows`; a reload starts it empty.
    tombs: FxHashMap<Vec<u8>, u64>,
    /// The generation the rows were loaded at.
    generation: u64,
}

impl Base {
    /// The base a reload at `generation` builds from the rows it read.
    pub fn from_rows(generation: u64, rows: Vec<Row>) -> Self {
        let mut base = Self {
            rows: FxHashMap::with_capacity_and_hasher(rows.len(), Default::default()),
            generation,
            ..Self::default()
        };
        for row in rows {
            base.index(&row);
            base.rows.insert(row.path.clone(), row);
        }
        base
    }

    fn index(&mut self, row: &Row) {
        self.fold
            .entry(row.fold)
            .or_default()
            .push(row.path.clone());
    }

    fn by_addr(&self) -> &FxHashMap<String, Vec<Vec<u8>>> {
        self.by_addr.get_or_init(|| {
            let mut m: FxHashMap<String, Vec<Vec<u8>>> = FxHashMap::default();
            for (path, row) in &self.rows {
                m.entry(row.addr.clone()).or_default().push(path.clone());
            }
            m
        })
    }

    /// The `gen` an overlay entry at `path` must reach to win: the base row's,
    /// or a folded deletion's.
    fn floor(&self, path: &[u8]) -> Option<u64> {
        match self.rows.get(path) {
            Some(r) => Some(r.generation),
            None => self.tombs.get(path).copied(),
        }
    }

    /// This base with `overlay` applied, entry by entry under the merge rule.
    fn folded(&self, overlay: &Overlay) -> Self {
        let mut base = self.clone();
        for (path, e) in &overlay.entries {
            let wins = base.floor(path).is_none_or(|g| e.generation >= g);
            if !wins {
                continue;
            }
            let old = base.rows.remove(path);
            let Some(row) = &e.row else {
                base.tombs.insert(path.clone(), e.generation);
                continue;
            };
            // Index a path only where it is not listed already (a folded
            // deletion leaves its path listed under its fold key).
            let tomb = base.tombs.remove(path.as_slice());
            if old.is_none() && tomb.is_none() {
                base.fold.entry(row.fold).or_default().push(path.clone());
            }
            base.rows.insert(path.clone(), row.clone());
        }
        base.by_addr = OnceLock::new();
        base
    }

    pub fn len(&self) -> usize {
        self.rows.len()
    }

    pub fn is_empty(&self) -> bool {
        self.rows.is_empty()
    }
}

/// One published change: the row, or `None` for a deletion.
#[derive(Debug, Clone)]
struct OverlayEntry {
    row: Option<Row>,
    generation: u64,
    seq: u64,
}

/// A persistent hash map: a clone is two pointer copies, an insert into a
/// clone path-copies the trie nodes on the way to its key and shares the rest.
type PMap<K, V> = rpds::HashTrieMapSync<K, V, rustc_hash::FxBuildHasher>;

/// The rows this process published since its base.
///
/// Both maps are persistent, so a publish costs the entries it writes and
/// never the overlay it extends. A snapshot reading the previous overlay
/// keeps its own root, and the new one shares every untouched node with it.
/// With a `FxHashMap` here, every publish would deep-clone the overlay, and
/// the cost of a run of write-backs would be quadratic until the fold.
#[derive(Default, Clone)]
pub struct Overlay {
    entries: PMap<Vec<u8>, OverlayEntry>,
    /// `fold → [path]` of the overlay's rows; stale like [`Base::fold`]. A
    /// bucket is the paths sharing one fold key, so copying it to push one is
    /// a copy of a path or two, not of the overlay.
    fold: PMap<u64, Vec<Vec<u8>>>,
}

// By hand: `FxBuildHasher` has no `Debug`.
impl std::fmt::Debug for Overlay {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        f.debug_map()
            .entries(
                self.entries
                    .iter()
                    .map(|(p, e)| (String::from_utf8_lossy(p), e)),
            )
            .finish()
    }
}

impl Overlay {
    pub fn len(&self) -> usize {
        self.entries.size()
    }

    pub fn is_empty(&self) -> bool {
        self.entries.is_empty()
    }

    /// Add one change, unless the overlay already holds a later `gen` for
    /// the path (publishes can arrive out of `gen` order). Returns whether it
    /// added the change.
    fn put(&mut self, path: &[u8], row: Option<&Row>, generation: u64, seq: u64) -> bool {
        let old = self.entries.get(path);
        if old.is_some_and(|e| e.generation > generation) {
            return false;
        }
        if let Some(row) = row
            && old.is_none()
        {
            self.index_fold(row.fold, path);
        }
        self.entries.insert_mut(
            path.to_vec(),
            OverlayEntry {
                row: row.cloned(),
                generation,
                seq,
            },
        );
        true
    }

    fn index_fold(&mut self, fold: u64, path: &[u8]) {
        let mut paths = self.fold.get(&fold).cloned().unwrap_or_default();
        paths.push(path.to_vec());
        self.fold.insert_mut(fold, paths);
    }

    /// The entries `keep` selects, with their fold index.
    fn retain(&self, keep: impl Fn(&OverlayEntry) -> bool) -> Self {
        let mut out = Self::default();
        for (path, e) in self.entries.iter().filter(|(_, e)| keep(e)) {
            if let Some(row) = &e.row {
                out.index_fold(row.fold, path);
            }
            out.entries.insert_mut(path.clone(), e.clone());
        }
        out
    }
}

/// The current pair and its generation accounting.
///
/// **Directories loaded on their own** (`regions`). A glob reads one
/// directory's rows ([`super::store::Store::load_under`]) instead of the
/// whole index. Each region is a [`Base`] of those rows at the generation
/// `R` it was read at. A snapshot of a region pairs it with the shared
/// overlay and ignores the overlay's entries at or below `R`: the region was
/// read at `R`, so it holds those commits or something newer. This is sound
/// because:
///
/// - A region is installed beside the others only when no foreign commit lies
///   between `R` and `loaded_through`. Above `R` there are then only this
///   process's publishes. All of them are in the overlay, because the loader
///   holds the single-flight that a fold needs.
/// - A region read above `loaded_through` resets the state, as a reload does
///   ([`Self::install_region`]).
/// - A reload or a fold drops every region: a reload keeps only the overlay
///   above its own generation, a fold drops what it folded into the base.
///
/// When the last reset was not a full reload, `full` is false, and `base`
/// holds only what this process published and folded since that reset.
#[derive(Debug, Default)]
pub struct State {
    pub(super) base: Arc<Base>,
    pub(super) overlay: Arc<Overlay>,
    /// Whether `base` holds every row: the last reset was a full reload.
    full: bool,
    /// The directories loaded on their own since the last reset, by their
    /// root-relative path as asked.
    regions: FxHashMap<Vec<u8>, Arc<Base>>,
    /// Every committed row with `gen` at or below this is in base + overlay
    /// (with `full`; else in each region + overlay, for its directory).
    pub(super) loaded_through: u64,
    /// Generations this process published above `loaded_through`.
    published_above: BTreeSet<u64>,
    next_seq: u64,
}

impl State {
    /// While the generation right after `loaded_through` is one this process
    /// published, move onto it. A generation it did not publish is a foreign
    /// commit: `loaded_through` stops below it until a reload.
    fn advance(&mut self) {
        while self.published_above.remove(&(self.loaded_through + 1)) {
            self.loaded_through += 1;
        }
        let lt = self.loaded_through;
        self.published_above.retain(|g| *g > lt);
    }

    /// Publish one commit's rows and deletions. Copies only the entries it
    /// writes, never the rest of the overlay nor the base: the overlay's
    /// maps share every other node with the one snapshots still hold.
    /// Returns how many entries it wrote.
    ///
    /// **Why a deletion's overlay entry can go.** A fold applies a tombstone
    /// by removing the base row, and a reload never sees the row at all. The
    /// overlay entry that carried the deletion's `gen` is gone either way. A
    /// later publish with a lower `gen` for the same path could then bring
    /// the row back. Three rules prevent that:
    ///
    /// - Every delete names its addr (`DELETE … WHERE path AND addr`) and is
    ///   committed and published under that addr's codegen lock. So no
    ///   publish of *that* addr's rows can still be in flight behind it.
    /// - Another addr's publish can still be in flight: B commits `p` at `g`,
    ///   A takes `p` over at `g' > g` and deletes it at `G`, and B publishes
    ///   `g` after that. For this case a fold keeps each deletion's `gen` in
    ///   [`Base`]'s tombs, and an overlay entry with a lower `gen` loses to it.
    /// - A publish at or below the base's reload generation is skipped
    ///   here. The rows were read at that generation, so they already hold
    ///   that commit or something newer (a deletion included).
    pub fn publish(&mut self, generation: u64, rows: &[Row], tombstones: &[Vec<u8>]) -> usize {
        if generation <= self.base.generation {
            // Already in the base; `loaded_through` is at or above it.
            return 0;
        }
        let mut overlay = Overlay::clone(&self.overlay);
        let mut written = 0;
        let seq = self.next_seq;
        self.next_seq += 1;
        let upserted: FxHashSet<&[u8]> = rows.iter().map(|r| r.path.as_slice()).collect();
        for path in tombstones {
            if !upserted.contains(path.as_slice()) {
                written += usize::from(overlay.put(path, None, generation, seq));
            }
        }
        for row in rows {
            written += usize::from(overlay.put(&row.path, Some(row), generation, seq));
        }
        self.overlay = Arc::new(overlay);
        if generation > self.loaded_through {
            self.published_above.insert(generation);
        }
        self.advance();
        written
    }

    /// Install a reload's base: keep every overlay entry above its generation
    /// (a publish that landed during the reload), then advance.
    pub fn install_reload(&mut self, base: Base) {
        self.reset(base);
        self.full = true;
    }

    /// The base becomes `base`, read at its generation `r`: the overlay
    /// keeps what was published above `r`, every region goes.
    fn reset(&mut self, base: Base) {
        let r = base.generation;
        self.overlay = Arc::new(self.overlay.retain(|e| e.generation > r));
        self.base = Arc::new(base);
        self.regions.clear();
        // Above `r`, only this process's own publishes can have moved it, and
        // those are all in the overlay just kept.
        self.loaded_through = self.loaded_through.max(r);
        self.advance();
    }

    /// Install directory `dir`'s rows, read in one transaction at
    /// `region.generation`. The caller holds the single-flight, so no fold
    /// or reload ran since it last saw `loaded_through`.
    ///
    /// A region read above `loaded_through` holds a commit this process did
    /// not publish, or has not published yet. Everything else loaded is then
    /// stale, so the state resets to an empty base at that generation. From
    /// there only this process's publishes fill it. For a region read at or
    /// below `loaded_through`, every generation between the two is a publish
    /// of this process, in the overlay.
    pub fn install_region(&mut self, dir: Vec<u8>, region: Base) {
        let r = region.generation;
        if r > self.loaded_through {
            self.reset(Base {
                generation: r,
                ..Base::default()
            });
            self.full = false;
        }
        self.regions.insert(dir, Arc::new(region));
    }

    /// Whether a snapshot of `dir` needs no load: the base is full, or `dir`
    /// is at or under a loaded region.
    pub fn covers(&self, dir: &[u8]) -> bool {
        self.full || self.region_of(dir).is_some()
    }

    /// The region `dir` is at or under: `dir`'s, or its nearest loaded
    /// ancestor's. A region holds every row whose fold is under its own
    /// (both folds of [`super::fold::fold_bytes`]), and an ancestor's folds
    /// are prefixes of `dir`'s, so it holds all `dir`'s.
    fn region_of(&self, dir: &[u8]) -> Option<&Arc<Base>> {
        let mut d = dir;
        loop {
            if let Some(r) = self.regions.get(d) {
                return Some(r);
            }
            d = d.get(..d.iter().rposition(|&b| b == b'/')?)?;
        }
    }

    pub fn is_full(&self) -> bool {
        self.full
    }

    pub fn region_count(&self) -> usize {
        self.regions.len()
    }

    /// What a fold builds from: the pair and the sequence it was copied at.
    pub fn fold_copy(&self) -> (Arc<Base>, Arc<Overlay>, u64) {
        (
            Arc::clone(&self.base),
            Arc::clone(&self.overlay),
            self.next_seq,
        )
    }

    /// Build the folded base off any lock; see [`Self::install_fold`].
    pub fn build_fold(base: &Base, overlay: &Overlay) -> Base {
        base.folded(overlay)
    }

    /// Install a fold copied at sequence `s`: every entry published since the
    /// copy stays in the overlay. `loaded_through` and the published set are
    /// unchanged.
    pub fn install_fold(&mut self, base: Base, s: u64) {
        self.overlay = Arc::new(self.overlay.retain(|e| e.seq >= s));
        self.base = Arc::new(base);
        // A region read below a folded entry no longer finds it in the
        // overlay.
        self.regions.clear();
    }

    /// The snapshot of the base: every row when [`Self::is_full`].
    pub fn snapshot(&self, section: Arc<Section>, env: Arc<LookupEnv>) -> Snapshot {
        self.snapshot_of(Arc::clone(&self.base), None, section, env)
    }

    /// The snapshot that answers for paths at or under `dir`, `None` when
    /// nothing loaded covers it.
    pub fn snapshot_under(
        &self,
        dir: &[u8],
        section: Arc<Section>,
        env: Arc<LookupEnv>,
    ) -> Option<Snapshot> {
        if self.full {
            return Some(self.snapshot(section, env));
        }
        let region = Arc::clone(self.region_of(dir)?);
        Some(self.snapshot_of(region, Some(dir.into()), section, env))
    }

    fn snapshot_of(
        &self,
        base: Arc<Base>,
        scope: Option<Arc<[u8]>>,
        section: Arc<Section>,
        env: Arc<LookupEnv>,
    ) -> Snapshot {
        Snapshot {
            base,
            overlay: Arc::clone(&self.overlay),
            loaded_through: self.loaded_through,
            scope,
            section,
            env,
        }
    }

    pub fn loaded_through(&self) -> u64 {
        self.loaded_through
    }

    pub fn overlay_len(&self) -> usize {
        self.overlay.len()
    }
}

/// The rows and section one glob, `file()` lookup, guard pass or command
/// reads. Holds `Arc`s, never a lock.
#[derive(Debug, Clone)]
pub struct Snapshot {
    /// The full base, or a region's ([`State`]).
    base: Arc<Base>,
    overlay: Arc<Overlay>,
    loaded_through: u64,
    /// The directory a region snapshot answers for; `None`: every path.
    scope: Option<Arc<[u8]>>,
    section: Arc<Section>,
    env: Arc<LookupEnv>,
}

/// What a lookup needs besides the rows: the root its paths are relative to,
/// and the filesystem it stats and hashes through. One per index.
pub struct LookupEnv {
    pub(crate) root: PathBuf,
    pub(crate) fs: Arc<dyn IndexFs>,
}

impl LookupEnv {
    pub fn new(root: PathBuf, fs: Arc<dyn IndexFs>) -> Self {
        Self { root, fs }
    }
}

impl std::fmt::Debug for LookupEnv {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        f.debug_struct("LookupEnv")
            .field("root", &self.root)
            .finish_non_exhaustive()
    }
}

impl Snapshot {
    /// The root and filesystem lookups go through.
    pub(crate) fn env(&self) -> &LookupEnv {
        &self.env
    }

    /// The row at `path`: the higher `gen` of base and overlay, the overlay
    /// winning a tie. A winning tombstone is no row, and neither is an
    /// overlay row below a folded deletion.
    pub fn row(&self, path: &[u8]) -> Option<&Row> {
        self.debug_assert_in_scope(path);
        match self.overlay.entries.get(path) {
            Some(o)
                if self.applies(o) && self.base.floor(path).is_none_or(|g| o.generation >= g) =>
            {
                o.row.as_ref()
            }
            _ => self.base.rows.get(path),
        }
    }

    /// Whether an overlay entry is newer than what the base was read at. For a
    /// full base every entry is: a reload keeps only what is above it, and a
    /// publish at or below it is skipped. A region can be read later than the
    /// overlay's oldest entries, and it already holds those.
    fn applies(&self, o: &OverlayEntry) -> bool {
        o.generation > self.base.generation
    }

    /// A region snapshot holds only its directory's rows: asking it about
    /// another path would answer `Source` for a generated file.
    fn debug_assert_in_scope(&self, path: &[u8]) {
        if cfg!(debug_assertions)
            && let Some(dir) = &self.scope
        {
            use super::fold::{ascii_fold, fold_bytes};
            let under = |d: Vec<u8>, p: Vec<u8>| {
                p.strip_prefix(d.as_slice())
                    .is_some_and(|rest| rest.is_empty() || rest.first() == Some(&b'/'))
            };
            assert!(
                under(fold_bytes(dir), fold_bytes(path))
                    || under(ascii_fold(dir), fold_bytes(path)),
                "{} looked up in a snapshot of {} only",
                String::from_utf8_lossy(path),
                String::from_utf8_lossy(dir),
            );
        }
    }

    /// Whether this snapshot answers for every path, not one directory's.
    pub fn is_whole(&self) -> bool {
        self.scope.is_none()
    }

    /// Whether any row has a fold key at all: a fold probe is skipped when not.
    pub fn has_fold_entries(&self) -> bool {
        !self.base.fold.is_empty() || !self.overlay.fold.is_empty()
    }

    /// The rows whose path folds to `fold`: other casings or normalisations
    /// of a path. A caller must still check that the row's recorded path and
    /// the file it looks up have the same `(dev, ino)`.
    pub fn fold_candidates(&self, fold: u64) -> Vec<&Row> {
        let paths = self
            .base
            .fold
            .get(&fold)
            .into_iter()
            .chain(self.overlay.fold.get(&fold))
            .flatten();
        self.resolve(paths, |r| r.fold == fold)
    }

    /// One target's rows. A whole snapshot only.
    pub fn rows_for_addr(&self, addr: &str) -> Vec<&Row> {
        debug_assert!(self.is_whole(), "rows_for_addr on a directory's snapshot");
        let overlay = self
            .overlay
            .entries
            .iter()
            .filter(|(_, e)| e.row.as_ref().is_some_and(|r| r.addr == addr))
            .map(|(p, _)| p);
        let paths = self
            .base
            .by_addr()
            .get(addr)
            .into_iter()
            .flatten()
            .chain(overlay);
        self.resolve(paths, |r| r.addr == addr)
    }

    /// Each distinct path's merged row, kept when `keep` holds.
    fn resolve<'a>(
        &'a self,
        paths: impl Iterator<Item = &'a Vec<u8>>,
        keep: impl Fn(&Row) -> bool,
    ) -> Vec<&'a Row> {
        let mut seen = FxHashSet::default();
        paths
            .filter(|p| seen.insert(p.as_slice()))
            .filter_map(|p| self.row(p))
            .filter(|r| keep(r))
            .collect()
    }

    /// Every row, merged. A whole snapshot only.
    pub fn rows(&self) -> impl Iterator<Item = &Row> {
        debug_assert!(self.is_whole(), "rows on a directory's snapshot");
        let base = self
            .base
            .rows
            .iter()
            .filter(|(p, b)| {
                self.overlay
                    .entries
                    .get(*p)
                    .is_none_or(|o| !self.applies(o) || o.generation < b.generation)
            })
            .map(|(_, b)| b);
        let overlay = self
            .overlay
            .entries
            .iter()
            .filter(|(p, o)| {
                self.applies(o) && self.base.floor(p).is_none_or(|g| o.generation >= g)
            })
            .filter_map(|(_, o)| o.row.as_ref());
        base.chain(overlay)
    }

    /// No row at all.
    pub fn is_empty(&self) -> bool {
        self.rows().next().is_none()
    }

    /// The managed section as of this snapshot.
    pub fn section(&self) -> &Section {
        &self.section
    }

    /// Every committed row with `gen` at or below this is in the snapshot.
    pub fn loaded_through(&self) -> u64 {
        self.loaded_through
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::codegen_index::store::RowKind;

    fn row(path: &str, addr: &str, generation: u64) -> Row {
        let mut r = Row::new(path.as_bytes().to_vec(), addr, RowKind::File);
        r.generation = generation;
        r
    }

    fn snap(st: &State) -> Snapshot {
        let env = LookupEnv::new(
            PathBuf::from("/nonexistent"),
            Arc::new(crate::codegen_index::testfs::TestFs::default()),
        );
        st.snapshot(Arc::new(Section::empty()), Arc::new(env))
    }

    fn paths(rows: Vec<&Row>) -> Vec<String> {
        let mut v: Vec<_> = rows
            .into_iter()
            .map(|r| String::from_utf8(r.path.clone()).unwrap())
            .collect();
        v.sort();
        v
    }

    #[test]
    fn merged_lookup_takes_the_higher_gen_overlay_winning_ties() {
        let mut st = State::default();
        st.install_reload(Base::from_rows(
            5,
            vec![
                row("a", "//x:a", 5),
                row("b", "//x:a", 5),
                row("c", "//x:a", 3),
            ],
        ));
        // A stale publish (gen 4 < base's 5) does not hide the base row.
        st.publish(4, &[row("a", "//x:old", 4)], &[]);
        st.publish(6, &[row("b", "//x:b", 6)], &[]);
        st.publish(7, &[], &[b"c".to_vec()]);
        let s = snap(&st);
        assert_eq!(s.row(b"a").unwrap().addr, "//x:a");
        assert_eq!(s.row(b"b").unwrap().addr, "//x:b");
        assert!(s.row(b"c").is_none(), "tombstone");
        assert_eq!(paths(s.rows_for_addr("//x:a")), ["a"]);
        assert_eq!(paths(s.rows().collect()), ["a", "b"]);
        assert_eq!(s.loaded_through(), 7);
    }

    #[test]
    fn merged_lookup_overlay_wins_a_tie_with_a_folded_row() {
        let mut st = State::default();
        st.install_reload(Base::from_rows(0, vec![]));
        st.publish(1, &[row("a", "//x:a", 1)], &[]);
        let (b, o, s) = st.fold_copy();
        let folded = State::build_fold(&b, &o);
        // Republished at the same gen after the copy (not a real sequence,
        // the merge rule's tie-break).
        st.publish(1, &[row("a", "//x:b", 1)], &[]);
        st.install_fold(folded, s);
        assert_eq!(snap(&st).row(b"a").unwrap().addr, "//x:b");
    }

    #[test]
    fn out_of_order_publishes_reach_the_last_contiguous_generation() {
        let mut st = State::default();
        st.install_reload(Base::from_rows(8, vec![]));
        st.publish(10, &[row("a", "//a:a", 10)], &[]);
        assert_eq!(st.loaded_through(), 8, "9 is not ours yet");
        st.publish(9, &[row("a", "//a:a", 9)], &[]);
        assert_eq!(st.loaded_through(), 10);
        assert_eq!(
            snap(&st).row(b"a").unwrap().generation,
            10,
            "the later generation stays"
        );
        // A gap (foreign 11) stops the advance.
        st.publish(12, &[], &[]);
        assert_eq!(st.loaded_through(), 10);
    }

    #[test]
    fn fold_keeps_entries_published_after_the_copy() {
        let mut st = State::default();
        st.install_reload(Base::from_rows(0, vec![]));
        st.publish(2, &[row("b", "//b:b", 2)], &[]);
        let (base, overlay, s) = st.fold_copy();
        let folded = State::build_fold(&base, &overlay);
        // Lands between the copy and the install, out of gen order.
        st.publish(1, &[row("a", "//a:a", 1)], &[]);
        st.install_fold(folded, s);
        assert_eq!(st.overlay_len(), 1, "only the post-copy publish");
        let sn = snap(&st);
        assert_eq!(paths(sn.rows().collect()), ["a", "b"]);
        assert_eq!(sn.loaded_through(), 2);
    }

    /// The by-target map is built on first use; a fold that moves a path to
    /// another target, after a lookup filled the map, is seen by the next.
    #[test]
    fn rows_for_addr_after_a_fold_sees_the_folded_rows() {
        let mut st = State::default();
        st.install_reload(Base::from_rows(
            1,
            vec![row("p", "//x:a", 1), row("q", "//x:a", 1)],
        ));
        assert_eq!(paths(snap(&st).rows_for_addr("//x:a")), ["p", "q"]);
        st.publish(
            2,
            &[row("p", "//x:b", 2), row("r", "//x:b", 2)],
            &[b"q".to_vec()],
        );
        let (b, o, s) = st.fold_copy();
        let folded = State::build_fold(&b, &o);
        st.install_fold(folded, s);
        assert!(snap(&st).overlay.is_empty(), "the fold took the overlay");
        assert!(snap(&st).rows_for_addr("//x:a").is_empty());
        assert_eq!(paths(snap(&st).rows_for_addr("//x:b")), ["p", "r"]);
    }

    /// B commits `p` at 1 and is slow to publish. A takes `p` over at 2 and
    /// deletes it at 3, both under A's lock and both published, and the
    /// overlay folds. B's publish of 1 then lands: the row stays deleted.
    #[test]
    fn late_publish_below_a_folded_tombstone_stays_deleted() {
        let mut st = State::default();
        st.install_reload(Base::from_rows(0, vec![]));
        st.publish(2, &[row("p", "//x:a", 2)], &[]);
        st.publish(3, &[], &[b"p".to_vec()]);
        let (b, o, s) = st.fold_copy();
        let folded = State::build_fold(&b, &o);
        st.install_fold(folded, s);
        st.publish(1, &[row("p", "//x:b", 1)], &[]);
        assert!(snap(&st).row(b"p").is_none(), "B's stale row came back");
        assert!(snap(&st).rows().next().is_none());
        assert!(snap(&st).rows_for_addr("//x:b").is_empty());
        // A later commit at the path is a row again, through a fold too.
        st.publish(4, &[row("p", "//x:c", 4)], &[]);
        assert_eq!(snap(&st).row(b"p").unwrap().addr, "//x:c");
        let (b, o, s) = st.fold_copy();
        let folded = State::build_fold(&b, &o);
        st.install_fold(folded, s);
        assert_eq!(snap(&st).row(b"p").unwrap().addr, "//x:c");
        assert_eq!(st.loaded_through(), 4);
    }

    /// The same, across a reload: the db read at 3 has no `p`, and B's
    /// publish of 1 is older than everything the base reflects.
    #[test]
    fn late_publish_at_or_below_the_reload_is_already_in_the_base() {
        let mut st = State::default();
        st.install_reload(Base::from_rows(3, vec![row("q", "//x:a", 3)]));
        st.publish(1, &[row("p", "//x:b", 1)], &[]);
        st.publish(2, &[], &[b"q".to_vec()]);
        let s = snap(&st);
        assert!(s.row(b"p").is_none(), "B's stale row came back");
        assert_eq!(s.row(b"q").unwrap().addr, "//x:a");
        assert_eq!(st.overlay_len(), 0);
    }

    #[test]
    fn fold_candidates_resolve_through_the_merge() {
        let mut st = State::default();
        st.install_reload(Base::from_rows(1, vec![row("p/A.go", "//p:a", 1)]));
        st.publish(2, &[row("p/a.go", "//p:a", 2)], &[b"p/A.go".to_vec()]);
        let fold = crate::codegen_index::fold_hash(b"p/a.go");
        assert!(snap(&st).has_fold_entries());
        assert_eq!(paths(snap(&st).fold_candidates(fold)), ["p/a.go"]);
        let (b, o, s) = st.fold_copy();
        let folded = State::build_fold(&b, &o);
        st.install_fold(folded, s);
        assert_eq!(paths(snap(&st).fold_candidates(fold)), ["p/a.go"]);
    }
}
