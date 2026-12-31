use crate::engine::Engine;
use crate::engine::driver::targetdef::TargetDef;
use crate::engine::error::{Culprit, CycleError, TargetFailure};
use crate::engine::meta::ResultMeta;
use crate::engine::provider::{State, TargetSpec};
use crate::engine::resource_pool::sampler::PoolSampler;
use crate::engine::result::{
    ExecutedArtifacts, ExtendedTargetDef, LockedResolution, OutputMatcher, ParsedDef,
};
use crate::engine::spec::EngineTargetSpec;
use crate::engine::superseded::BusyHome;
use hcore::hasync::StdCancellationToken;
use hcore::hmemoizer::{Memoizer, MultiError, find};
use hmodel::htaddr::{Addr, AddrInner};
use hmodel::htpkg::PkgBuf;
use parking_lot::Mutex;
use rustc_hash::{FxHashMap, FxHashSet};
use std::collections::HashSet;
use std::ops::Deref;
use std::sync::atomic::Ordering;
use std::sync::{Arc, Weak};
use std::time::Duration;

type ArcErr = Arc<anyhow::Error>;
type ExecuteCacheResult = Result<ExecutedArtifacts, ArcErr>;
type ProbeStatesResult = Result<Arc<Vec<State>>, ArcErr>;

/// The pools a `RequestConfig` announces: each one's capacity (`None`:
/// unbounded) and its unit's name, keyed by pool name.
#[derive(Debug, Default)]
pub struct PoolAnnouncement {
    pub capacities: std::collections::BTreeMap<String, Option<u64>>,
    pub units: std::collections::BTreeMap<String, String>,
}

/// Process-local memoizer key for an `Addr`.
///
/// `Addr` is interned, so `Addr::PartialEq` compares pointers. `Addr::Hash`
/// walks the package, the name and every arg, because that impl also feeds
/// driver def hashes, and so the persisted cache key (see the comment on
/// `impl Hash for Addr` in `htaddr/addr.rs`). Memoizer maps are per-request and
/// never persisted, so they can hash the pointer instead.
///
/// Both hashes give the same lookup results, because equality is by pointer
/// either way. The pointer hash is 7.1x cheaper per lookup (10.2 ns), measured
/// on realistic addresses.
///
/// `Debug` renders the `Addr`, so the SIGQUIT memoizer inventory and the stall
/// diagnostics name targets rather than pointers.
#[derive(Clone)]
pub struct AddrKey(pub Addr);

impl From<Addr> for AddrKey {
    #[inline]
    fn from(addr: Addr) -> Self {
        Self(addr)
    }
}

impl PartialEq for AddrKey {
    #[inline]
    fn eq(&self, other: &Self) -> bool {
        // `Addr::PartialEq` is already `Arc::ptr_eq`.
        self.0 == other.0
    }
}

impl Eq for AddrKey {}

impl std::hash::Hash for AddrKey {
    #[inline]
    fn hash<H: std::hash::Hasher>(&self, state: &mut H) {
        let inner: &AddrInner = self.0.deref();
        (inner as *const AddrInner as usize).hash(state);
    }
}

impl std::fmt::Debug for AddrKey {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        std::fmt::Debug::fmt(&self.0, f)
    }
}

/// Pointer-keyed map entry for `DepDag` nodes.
///
/// `Addr` is interned via the sharded table in `src/htaddr/addr.rs`: content-equal
/// `Addr`s share the same `Arc<AddrInner>`, and `Addr::PartialEq` is `Arc::ptr_eq`.
/// The DAG is process-local and never persisted, so pointer identity is a correct
/// key here, and the cheapest one. `Addr`'s public `Hash` impl is content-based
/// because it flows into disk cache keys.
#[derive(Copy, Clone, Eq, PartialEq, Hash, Debug)]
struct AddrPtrKey(usize);

fn ptr_key(addr: &Addr) -> AddrPtrKey {
    let inner: &AddrInner = addr.deref();
    AddrPtrKey(inner as *const AddrInner as usize)
}

/// Pack a directed edge into one key for [`DepDag::edges`]. Node indices are
/// `u32`, so the two halves never collide.
const fn edge_key(from: u32, to: u32) -> u64 {
    ((from as u64) << 32) | to as u64
}

/// Online cycle-detecting DAG built with Pearce & Kelly's incremental topological
/// ordering (2006). Per-edge work is amortized O(δ), where δ is the size of the
/// "affected region" between the endpoints. δ is typically 0 for forward edges,
/// the common case in a build DAG: the parent is inserted before its children.
///
/// Cycle errors are returned synchronously as `CycleError`, so the engine can
/// downcast them in `engine::query` to skip cycle-inducing providers.
#[derive(Debug, Default)]
pub struct DepDag {
    nodes: Vec<Addr>,
    succ: Vec<Vec<u32>>,
    pred: Vec<Vec<u32>>,
    ord: Vec<u32>,
    index_of: FxHashMap<AddrPtrKey, u32>,
    /// Membership index over the same edges held in `succ`/`pred`, used *only*
    /// for the already-present short-circuit in [`DepDag::add_dep`].
    ///
    /// `succ`/`pred` are dense `Vec`s because the Pearce-Kelly reorder scans
    /// whole adjacency lists, and a sequential read is cheaper than a walk of a
    /// hash set. A membership test on them is expensive: `succ[f].contains(&t)`
    /// is a linear scan under the `DepDag` mutex, over the *whole* list on a
    /// miss. To fill a node to out-degree D would cost Θ(D²/2) even with no
    /// repeats, and each repeat would cost D. Repeats are common: a transparent
    /// group's re-inline (`result.rs`, before `mem_result.once`) re-walks all D
    /// of the group's deps once per parent that reaches it. K parents would
    /// make the scan Θ(K·D²), measured at 250 ms for D=100k.
    ///
    /// Two invariants:
    ///
    /// - An edge is inserted here only *after* `add_dep` has committed it. If
    ///   an edge that the cycle check then rejects were recorded, the next
    ///   identical `add_dep` would short-circuit to `Ok` and accept the cycle.
    /// - The index and the adjacency lists are written together, by
    ///   [`DepDag::commit_edge`] alone. No edge is ever removed:
    ///   `RequestState::speculative` keeps a rejected candidate from recording
    ///   an edge at all. Code that removes an edge must remove it from both
    ///   sides, or the cycle check misses a live edge.
    ///
    /// Keys are packed `(from, to)` rather than a tuple, so the hash is one
    /// `FxHasher` round instead of two, at identical size.
    edges: FxHashSet<u64>,
    /// Buffers for [`DepDag::reorder`], kept across back-edges so a reorder
    /// under the request-wide `dep_dag` lock does not allocate once they have
    /// grown.
    pk: PkScratch,
    /// The nodes the request asked for (its matched selection, or the one
    /// address of a single-target run): where a failure's path starts.
    /// Held here rather than beside the graph so a walk reads it under the
    /// `dep_dag` lock alone. No other lock is taken under that one.
    requested: FxHashSet<u32>,
    /// The targets a provider's `get` or `list` can be waiting on: those it
    /// builds through its executor, and what such a build reaches where no
    /// edge says so (a speculative one). Recorded from the request's start,
    /// only with a credentialed remote cache ([`RequestState::needs_built`]).
    graph_roots: FxHashSet<u32>,
    /// Per node, the graph root it was first reached from, or [`UNSEEN`]:
    /// the targets some provider may be waiting on. `None` until the first
    /// [`DepDag::listen`], so a request that never waits on a closure walk
    /// pays nothing for it. From then on [`DepDag::commit_edge`] and
    /// [`DepDag::add_graph_root`] keep it up to date. It is never cleared
    /// within the request.
    needed: Option<Vec<u32>>,
    /// Who to tell, with the root, once a node becomes needed.
    mark_listeners: FxHashMap<u32, Vec<tokio::sync::oneshot::Sender<Addr>>>,
}

/// Whether a target is needed by a provider ([`DepDag::listen`]).
#[derive(Debug)]
pub(crate) enum Needed {
    /// It is: the target the provider asked for that reaches it.
    By(Addr),
    /// Not so far: receives that target if it comes to be.
    NotYet(tokio::sync::oneshot::Receiver<Addr>),
}

/// Unvisited, in the dense per-node tables of a [`DepDag`] walk.
const UNSEEN: u32 = u32::MAX;

/// Working buffers for one Pearce-Kelly reorder. Contents are meaningless
/// between reorders; only the capacity carries over.
#[derive(Debug, Default)]
struct PkScratch {
    delta_plus: Vec<u32>,
    delta_minus: Vec<u32>,
    stack: Vec<u32>,
    positions: Vec<u32>,
    /// Visited set of the current walk: `mark[n] == epoch` iff `n` was
    /// visited. Bumping `epoch` empties it without touching `mark`.
    mark: Vec<u32>,
    epoch: u32,
}

impl PkScratch {
    /// Start a walk over a graph of `nodes` nodes with nothing visited.
    fn new_walk(&mut self, nodes: usize) {
        self.mark.resize(nodes, 0);
        self.epoch = self.epoch.wrapping_add(1);
        if self.epoch == 0 {
            // Wrapped: a stale mark could equal a reused epoch. 0 is never an
            // epoch, so clearing to 0 empties every mark.
            self.mark.fill(0);
            self.epoch = 1;
        }
    }

    /// Mark `n` visited; `true` iff it was not already.
    #[expect(
        clippy::indexing_slicing,
        reason = "new_walk sized `mark` to the node count, and callers pass node indices"
    )]
    fn visit(&mut self, n: u32) -> bool {
        let m = &mut self.mark[n as usize];
        let fresh = *m != self.epoch;
        *m = self.epoch;
        fresh
    }
}

impl DepDag {
    fn new() -> Self {
        Self::default()
    }

    #[expect(
        clippy::indexing_slicing,
        reason = "all u32 indices are valid NodeIndex values produced by get_or_insert and bound to the vectors' lengths"
    )]
    pub fn add_dep(&mut self, from: &Addr, to: &Addr) -> Result<(), CycleError> {
        let f = self.get_or_insert(from);
        let t = self.get_or_insert(to);

        if f == t {
            return Err(CycleError {
                path: vec![from.clone(), to.clone()],
            });
        }

        if self.edges.contains(&edge_key(f, t)) {
            return Ok(());
        }

        let from_ord = self.ord[f as usize];
        let to_ord = self.ord[t as usize];

        if from_ord < to_ord {
            self.commit_edge(f, t);
            return Ok(());
        }

        // Taken out for the reorder and put back on every exit, the cycle
        // rejection included, so the buffers' capacity is never lost.
        let mut pk = std::mem::take(&mut self.pk);
        let acyclic = self.reorder(f, t, &mut pk);
        self.pk = pk;
        if !acyclic {
            return Err(CycleError {
                path: self.cycle_path(f, t),
            });
        }

        self.commit_edge(f, t);
        Ok(())
    }

    /// The cycle the rejected edge `f → t` would close, from `t`: `t`, the
    /// committed edges back to `f`, then `t` again. `t` is the member the
    /// walk reached first, so the path reads from the outside in. The walk is
    /// breadth-first, so the path is a shortest one. It runs only on a
    /// rejection.
    #[expect(
        clippy::indexing_slicing,
        reason = "all u32 indices are valid NodeIndex values produced by get_or_insert and bound to the vectors' lengths"
    )]
    fn cycle_path(&self, f: u32, t: u32) -> Vec<Addr> {
        let mut prev: FxHashMap<u32, u32> = FxHashMap::default();
        let mut queue = std::collections::VecDeque::from([t]);
        'walk: while let Some(n) = queue.pop_front() {
            for &w in &self.succ[n as usize] {
                if w != t && !prev.contains_key(&w) {
                    prev.insert(w, n);
                    if w == f {
                        break 'walk;
                    }
                    queue.push_back(w);
                }
            }
        }
        // `reorder` found `f` from `t`, so the walk reaches it.
        let mut back = vec![f];
        let mut cur = f;
        while let Some(&p) = prev.get(&cur) {
            back.push(p);
            cur = p;
        }
        let mut path: Vec<Addr> = back
            .iter()
            .rev()
            .map(|&n| self.nodes[n as usize].clone())
            .collect();
        path.push(self.nodes[t as usize].clone());
        path
    }

    /// Pearce-Kelly reorder for the back-edge `f → t` (`ord[f] >= ord[t]`)
    /// over the affected region `[ord[t], ord[f]]`. δ⁺ = forward reach from
    /// `t`; δ⁻ = backward reach from `f`. Cycle iff δ⁺ touches `f`: then
    /// returns `false` without having rewritten any `ord`.
    #[expect(
        clippy::indexing_slicing,
        reason = "all u32 indices are valid NodeIndex values produced by get_or_insert and bound to the vectors' lengths"
    )]
    fn reorder(&mut self, f: u32, t: u32, pk: &mut PkScratch) -> bool {
        let upper = self.ord[f as usize];
        let lower = self.ord[t as usize];
        // A cycle bail leaves these partly filled; only the capacity is kept.
        pk.delta_plus.clear();
        pk.delta_minus.clear();
        pk.stack.clear();
        pk.positions.clear();

        pk.new_walk(self.nodes.len());
        pk.visit(t);
        pk.delta_plus.push(t);
        pk.stack.push(t);
        while let Some(n) = pk.stack.pop() {
            for &w in &self.succ[n as usize] {
                if w == f {
                    return false;
                }
                if self.ord[w as usize] <= upper && pk.visit(w) {
                    pk.delta_plus.push(w);
                    pk.stack.push(w);
                }
            }
        }

        pk.new_walk(self.nodes.len());
        pk.visit(f);
        pk.delta_minus.push(f);
        pk.stack.push(f);
        while let Some(n) = pk.stack.pop() {
            for &w in &self.pred[n as usize] {
                if self.ord[w as usize] >= lower && pk.visit(w) {
                    pk.delta_minus.push(w);
                    pk.stack.push(w);
                }
            }
        }

        // An unstable sort is safe here: `ord` is a permutation, so no two nodes
        // share a key.
        pk.delta_minus
            .sort_unstable_by_key(|&n| self.ord[n as usize]);
        pk.delta_plus
            .sort_unstable_by_key(|&n| self.ord[n as usize]);

        pk.positions
            .extend(pk.delta_minus.iter().map(|&n| self.ord[n as usize]));
        pk.positions
            .extend(pk.delta_plus.iter().map(|&n| self.ord[n as usize]));
        pk.positions.sort_unstable();

        for (&n, &p) in pk
            .delta_minus
            .iter()
            .chain(&pk.delta_plus)
            .zip(&pk.positions)
        {
            self.ord[n as usize] = p;
        }
        true
    }

    /// Append `f → t` to the adjacency lists and record it in the membership
    /// index. The single writer of [`DepDag::edges`], so the index cannot drift
    /// from `succ`/`pred`. Both call sites are in `add_dep`, after every
    /// rejection path (see [`DepDag::edges`]).
    #[expect(
        clippy::indexing_slicing,
        reason = "callers pass node indices already bound to the vectors' lengths by get_or_insert"
    )]
    fn commit_edge(&mut self, f: u32, t: u32) {
        self.succ[f as usize].push(t);
        self.pred[t as usize].push(f);
        self.edges.insert(edge_key(f, t));
        if let Some(needed) = &self.needed {
            let root = needed[f as usize];
            if root != UNSEEN {
                self.mark_needed(t, root);
            }
        }
    }

    /// Record `addr` as a graph root (see [`DepDag::graph_roots`]). Adds no
    /// edge: the cycle check, the failure paths and the counts never see it.
    pub(crate) fn add_graph_root(&mut self, addr: &Addr) {
        let n = self.get_or_insert(addr);
        if self.graph_roots.insert(n) {
            self.mark_needed(n, n);
        }
    }

    /// Whether `addr` is needed by a provider, answered or subscribed to in
    /// one step under the graph's lock: a root or an edge recorded after this
    /// reaches the receiver.
    pub(crate) fn listen(&mut self, addr: &Addr) -> Needed {
        let n = self.get_or_insert(addr);
        if self.needed.is_none() {
            self.needed = Some(vec![UNSEEN; self.nodes.len()]);
            let mut roots: Vec<u32> = self.graph_roots.iter().copied().collect();
            // Set iteration order must not pick which root is reported.
            roots.sort_unstable();
            for root in roots {
                self.mark_needed(root, root);
            }
        }
        if let Some(&root) = self.needed.as_ref().and_then(|v| v.get(n as usize))
            && let Some(root) = self.nodes.get(root as usize)
        {
            return Needed::By(root.clone());
        }
        let (tx, rx) = tokio::sync::oneshot::channel();
        let listeners = self.mark_listeners.entry(n).or_default();
        // Forget the listeners that stopped waiting, only when the list would
        // grow, and leave room for as many again as are left. The pushes since
        // the last scan pay for the next one, so `n` listens cost O(n).
        if listeners.len() == listeners.capacity() {
            listeners.retain(|tx| !tx.is_closed());
            listeners.reserve(listeners.len().max(4));
        }
        listeners.push(tx);
        Needed::NotYet(rx)
    }

    /// Mark `n`, and everything it reaches that is not marked yet, as needed
    /// by `root`, and tell their listeners. Does nothing before the first
    /// [`DepDag::listen`]. A marked node's successors are always marked, so
    /// each node is visited once per request.
    #[expect(
        clippy::indexing_slicing,
        reason = "`needed` grows with the nodes in get_or_insert, and callers pass node indices"
    )]
    fn mark_needed(&mut self, n: u32, root: u32) {
        let Some(needed) = &mut self.needed else {
            return;
        };
        let mut stack = vec![n];
        while let Some(n) = stack.pop() {
            if needed[n as usize] != UNSEEN {
                continue;
            }
            needed[n as usize] = root;
            for tx in self.mark_listeners.remove(&n).into_iter().flatten() {
                // A listener that stopped waiting is expected.
                drop(tx.send(self.nodes[root as usize].clone()));
            }
            stack.extend_from_slice(&self.succ[n as usize]);
        }
    }

    fn get_or_insert(&mut self, addr: &Addr) -> u32 {
        let key = ptr_key(addr);
        if let Some(&idx) = self.index_of.get(&key) {
            return idx;
        }
        let idx = self.nodes.len() as u32;
        self.nodes.push(addr.clone());
        self.succ.push(Vec::new());
        self.pred.push(Vec::new());
        self.ord.push(idx);
        if let Some(needed) = &mut self.needed {
            needed.push(UNSEEN);
        }
        self.index_of.insert(key, idx);
        idx
    }

    fn index(&self, addr: &Addr) -> Option<u32> {
        self.index_of.get(&ptr_key(addr)).copied()
    }

    /// Record `addr` as one the request asked for.
    pub fn mark_requested(&mut self, addr: &Addr) {
        let n = self.get_or_insert(addr);
        self.requested.insert(n);
    }

    /// The shortest path from a requested target to `culprit`, inclusive:
    /// `[culprit]` when it was itself requested, empty when no requested
    /// target reaches it (or it is not in the graph).
    ///
    /// A predecessor BFS from the culprit, level by level, that stops at the
    /// first level holding a requested target. Ties go by address byte order:
    /// each level is visited sorted. So a node's next hop toward the culprit
    /// is its smallest-addressed neighbour one step closer, and the path
    /// starts at the smallest requested address at the shortest distance.
    /// The same graph gives the same path, whatever order its edges came in.
    /// Each node is visited at most once, and formatted once for the sort.
    ///
    /// This walk serves one culprit, when its failure is claimed and the graph
    /// still grows. It visits every ancestor nearer than the nearest requested
    /// target, so a culprit under a wide layer costs that layer. The request
    /// end asks for every culprit at once through
    /// [`culprit_paths`](Self::culprit_paths), in one pass whatever the count.
    pub fn culprit_path(&self, culprit: &Addr) -> Vec<Addr> {
        self.culprit_path_with(culprit, Addr::clone)
    }

    /// [`culprit_path`](Self::culprit_path) formatted, for an event's `path`.
    /// Each address is formatted straight from the graph, with no `Vec<Addr>`
    /// in between.
    pub fn culprit_path_strings(&self, culprit: &Addr) -> Vec<String> {
        self.culprit_path_with(culprit, Addr::format)
    }

    #[expect(
        clippy::indexing_slicing,
        reason = "node indices come from index_of or the adjacency lists, both bound to the vectors' lengths"
    )]
    fn culprit_path_with<T>(&self, culprit: &Addr, each: impl Fn(&Addr) -> T) -> Vec<T> {
        let Some(c) = self.index(culprit) else {
            return Vec::new();
        };
        if self.requested.contains(&c) {
            return vec![each(culprit)];
        }
        // Each visited node's next hop toward the culprit (`UNSEEN` at it).
        let mut next: FxHashMap<u32, u32> = FxHashMap::default();
        next.insert(c, UNSEEN);
        let mut level = vec![c];
        let mut above = Vec::new();
        while !level.is_empty() {
            above.clear();
            for &v in &level {
                for &p in &self.pred[v as usize] {
                    if let std::collections::hash_map::Entry::Vacant(e) = next.entry(p) {
                        e.insert(v);
                        above.push(p);
                    }
                }
            }
            above.sort_by_cached_key(|&n| self.nodes[n as usize].format());
            if let Some(&start) = above.iter().find(|n| self.requested.contains(n)) {
                let mut path = Vec::new();
                let mut n = start;
                while n != UNSEEN {
                    path.push(each(&self.nodes[n as usize]));
                    n = next.get(&n).copied().unwrap_or(UNSEEN);
                }
                return path;
            }
            std::mem::swap(&mut level, &mut above);
        }
        Vec::new()
    }

    /// The [`culprit_path`](Self::culprit_path) of each of `culprits`, in
    /// their order, from one pass over the graph. The request end calls it,
    /// once the graph is complete.
    ///
    /// One multi-source BFS forward from every requested target, level by
    /// level. Level 0 is the requested targets by address. Each later level
    /// is sorted by (its parent's position, its address), and a node's
    /// parent is the first node of the level above that leads to it. So a
    /// node's path through its parent is a shortest one, and of those the
    /// smallest hop by hop from the requested end. It starts at the smallest
    /// requested address at the shortest distance, then takes at each hop the
    /// smallest address still on a shortest path. `culprit_path` picks the
    /// same path.
    ///
    /// The pass costs O(nodes + edges) plus the level sorts, with each node
    /// formatted once, however many culprits there are. Each path then costs
    /// its own length. Memory is two `u32` per node.
    #[expect(
        clippy::indexing_slicing,
        reason = "node indices come from index_of or the adjacency lists, and every parent is one, all bound to the vectors' lengths"
    )]
    pub fn culprit_paths<'a>(
        &self,
        culprits: impl IntoIterator<Item = &'a Addr>,
    ) -> Vec<Vec<Addr>> {
        /// A requested target's parent: where a path starts.
        const START: u32 = UNSEEN - 1;
        let mut parent = vec![UNSEEN; self.nodes.len()];
        let mut rank = vec![UNSEEN; self.nodes.len()];
        let mut order: Vec<u32> = self.requested.iter().copied().collect();
        for &r in &order {
            parent[r as usize] = START;
        }
        order.sort_by_cached_key(|&n| self.nodes[n as usize].format());
        let mut start = 0;
        while start < order.len() {
            let end = order.len();
            for (i, &n) in order[start..].iter().enumerate() {
                rank[n as usize] = (start + i) as u32;
            }
            for i in start..end {
                let v = order[i];
                for &s in &self.succ[v as usize] {
                    if parent[s as usize] == UNSEEN {
                        parent[s as usize] = v;
                        order.push(s);
                    }
                }
            }
            let (_, level) = order.split_at_mut(end);
            level.sort_by_cached_key(|&n| {
                (
                    rank[parent[n as usize] as usize],
                    self.nodes[n as usize].format(),
                )
            });
            start = end;
        }
        culprits
            .into_iter()
            .map(|culprit| {
                let Some(mut n) = self.index(culprit) else {
                    return Vec::new();
                };
                let mut path = Vec::new();
                if parent[n as usize] == UNSEEN {
                    return path;
                }
                loop {
                    path.push(self.nodes[n as usize].clone());
                    match parent[n as usize] {
                        START => break,
                        p => n = p,
                    }
                }
                path.reverse();
                path
            })
            .collect()
    }

    /// The request-end pass: for each of `skipped` that reaches one of
    /// `culprits` (each a culprit and the node it is recorded at: the target,
    /// or for a file the address that led into it), its nearest culprit, the
    /// path from it to that culprit, and how many *other* culprits it reaches.
    ///
    /// One multi-source BFS from every culprit over predecessor edges, level
    /// by level, each level sorted by (root, address). A node takes its root
    /// and next hop from the first neighbour one step closer. So its root is
    /// the smallest culprit (by its text's byte order) at the shortest
    /// distance, and its next hop the smallest address leading there. Then
    /// one pass in reverse topological order ORs each node's successors'
    /// culprit bitsets into its own, for an exact count.
    ///
    /// The cost is O(nodes + edges) plus the sorts, once per failed request.
    /// Memory is one bitset of `culprits / 64` words per node that reaches a
    /// culprit.
    #[expect(
        clippy::indexing_slicing,
        reason = "node indices come from index_of or the adjacency lists and dense positions from `pos`, all bound to their tables' lengths"
    )]
    pub fn skipped_report<'a>(
        &self,
        culprits: impl IntoIterator<Item = (Culprit, &'a Addr)>,
        skipped: impl IntoIterator<Item = &'a Addr>,
    ) -> SkippedReport {
        let mut ranked: Vec<(String, Culprit, u32)> = culprits
            .into_iter()
            .filter_map(|(c, at)| Some((c.to_string(), c, self.index(at)?)))
            .collect();
        ranked.sort_by(|a, b| a.0.cmp(&b.0));
        ranked.dedup_by(|a, b| a.1 == b.1);

        let mut root = vec![UNSEEN; self.nodes.len()];
        let mut next = vec![UNSEEN; self.nodes.len()];
        let mut seen: Vec<u32> = Vec::new();
        for (k, (_, _, n)) in ranked.iter().enumerate() {
            if root[*n as usize] == UNSEEN {
                root[*n as usize] = k as u32;
                seen.push(*n);
            }
        }
        seen.sort_by_cached_key(|&n| (root[n as usize], self.nodes[n as usize].format()));
        let mut start = 0;
        while start < seen.len() {
            let end = seen.len();
            for i in start..end {
                let v = seen[i];
                for &p in &self.pred[v as usize] {
                    if root[p as usize] == UNSEEN {
                        root[p as usize] = root[v as usize];
                        next[p as usize] = v;
                        seen.push(p);
                    }
                }
            }
            let (_, level) = seen.split_at_mut(end);
            level.sort_by_cached_key(|&n| (root[n as usize], self.nodes[n as usize].format()));
            start = end;
        }

        // Dense position of each visited node, for the bitsets and the report.
        let mut pos = vec![UNSEEN; self.nodes.len()];
        for (i, &n) in seen.iter().enumerate() {
            pos[n as usize] = i as u32;
        }
        let words = ranked.len().div_ceil(64);
        let mut bits = vec![0u64; seen.len() * words];
        for (k, (_, _, n)) in ranked.iter().enumerate() {
            bits[pos[*n as usize] as usize * words + k / 64] |= 1 << (k % 64);
        }
        let mut topo = seen.clone();
        topo.sort_unstable_by_key(|&n| std::cmp::Reverse(self.ord[n as usize]));
        let mut more = vec![0u32; seen.len()];
        for &u in &topo {
            let pu = pos[u as usize] as usize;
            for &s in &self.succ[u as usize] {
                let ps = pos[s as usize];
                if ps == UNSEEN {
                    continue;
                }
                for w in 0..words {
                    let from = bits[ps as usize * words + w];
                    bits[pu * words + w] |= from;
                }
            }
            let reached: u32 = bits[pu * words..(pu + 1) * words]
                .iter()
                .map(|w| w.count_ones())
                .sum();
            more[pu] = reached.saturating_sub(1);
        }

        let mut index = FxHashMap::default();
        for addr in skipped {
            if let Some(n) = self.index(addr)
                && pos[n as usize] != UNSEEN
            {
                index.insert(ptr_key(addr), pos[n as usize]);
            }
        }
        SkippedReport {
            culprits: ranked.into_iter().map(|(_, c, _)| c).collect(),
            addrs: seen
                .iter()
                .map(|&n| self.nodes[n as usize].clone())
                .collect(),
            next: seen
                .iter()
                .map(|&n| match next[n as usize] {
                    UNSEEN => UNSEEN,
                    hop => pos[hop as usize],
                })
                .collect(),
            root: seen.iter().map(|&n| root[n as usize]).collect(),
            more,
            index,
            bitset_words: bits.len(),
        }
    }
}

/// What the request-end pass ([`DepDag::skipped_report`]) found for the
/// skipped targets it was asked about. Owns what it read, so it outlives the
/// `dep_dag` lock it was computed under.
#[derive(Debug, Default)]
pub struct SkippedReport {
    /// The culprits, in byte order of their text: what `root` indexes.
    culprits: Vec<Culprit>,
    /// Every node that reaches a culprit, by dense position.
    addrs: Vec<Addr>,
    /// Each node's next hop toward its root (`UNSEEN` at a culprit).
    next: Vec<u32>,
    root: Vec<u32>,
    more: Vec<u32>,
    /// The asked-about skipped targets that reach a culprit, keyed by
    /// pointer (the `addrs` above keep each interned address alive).
    index: FxHashMap<AddrPtrKey, u32>,
    /// How many `u64` words the pass's culprit bitsets took. The bitsets are
    /// freed when the pass returns; the cost test reads this number.
    bitset_words: usize,
}

/// One skipped target's entry in a [`SkippedReport`].
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct SkippedRecord {
    /// Its nearest culprit; ties by byte order.
    pub root: Culprit,
    /// From the skipped target to the address `root` is recorded at,
    /// inclusive both ends.
    pub path: Vec<Addr>,
    /// The exact count of culprits other than `root` it reaches.
    pub more: usize,
}

impl SkippedReport {
    /// `addr`'s record, when it was asked about and reaches a culprit.
    pub fn get(&self, addr: &Addr) -> Option<SkippedRecord> {
        let i = *self.index.get(&ptr_key(addr))?;
        let root = self
            .culprits
            .get(*self.root.get(i as usize)? as usize)?
            .clone();
        let mut path = Vec::new();
        let mut n = i;
        while let Some(a) = self.addrs.get(n as usize) {
            path.push(a.clone());
            n = self.next.get(n as usize).copied().unwrap_or(UNSEEN);
        }
        Some(SkippedRecord {
            root,
            path,
            more: self.more.get(i as usize).copied().unwrap_or(0) as usize,
        })
    }

    /// How many asked-about targets have a record.
    pub fn len(&self) -> usize {
        self.index.len()
    }

    pub fn is_empty(&self) -> bool {
        self.index.is_empty()
    }

    /// How many `u64` words the pass's culprit bitsets took at their peak:
    /// `ceil(culprits / 64)` for each node that reaches a culprit.
    pub fn bitset_words(&self) -> usize {
        self.bitset_words
    }
}

/// The targets that failed because of one root failure: the first few by
/// name, in the order they failed, and how many in all.
#[derive(Debug, Clone, Default, PartialEq, Eq)]
pub struct TookDown {
    pub named: Vec<String>,
    pub total: usize,
}

impl TookDown {
    /// How many a root keeps by name; the report says `+N more` past them.
    pub const NAMED: usize = 5;
}

/// One source file's index as its provider gave it, `None` included, loaded
/// at most once ([`RequestState::load_source_index`]).
type SourceIndexCell = Arc<tokio::sync::OnceCell<Option<Arc<dyn hplugin::provider::SourceIndex>>>>;

/// [`RequestStateData::source_indexes`]: (provider name, file) → index.
type SourceIndexes = FxHashMap<(String, Arc<str>), SourceIndexCell>;

/// The values a request's targets were handed to scrub
/// ([`RequestStateData::scrubs`]).
#[derive(Default)]
struct Scrubs {
    by_addr: FxHashMap<Addr, crate::engine::failure_record::Scrub>,
    /// Which of `by_addr`'s values are which refreshed credential's
    /// ([`RequestState::rotate_scrub`]); empty until a refresh.
    history: FxHashMap<Addr, hdriver_support::redact::MaterialHistory>,
    /// [`RequestStateData::known_scrub`]'s: built by the first failure after
    /// a change, dropped by the next change of `by_addr`.
    all: Option<KnownScrub>,
}

/// Every value of [`Scrubs::by_addr`] and of `live` together, with their
/// scrubber.
#[derive(Clone)]
struct KnownScrub {
    /// The process's table as it was when this was built. A change of the
    /// table makes a new `Arc`, which [`KnownScrub::has`] compares.
    live: Option<Arc<hdriver_support::redact::Needles>>,
    scrub: Arc<crate::engine::failure_record::Scrub>,
}

impl KnownScrub {
    /// Whether it still has what `live` has.
    fn has(&self, live: Option<&Arc<hdriver_support::redact::Needles>>) -> bool {
        self.live.as_ref().map(Arc::as_ptr) == live.map(Arc::as_ptr)
    }
}

/// A culprit met under a remote cache credential's fetch: its failure, and
/// what recording it as the run's own takes.
pub(crate) struct FetchFailure {
    pub failure: Arc<TargetFailure>,
    /// Its failure slot's write, as a recorded failure's; `None` when that
    /// one would make none.
    pub claim: Option<crate::engine::failure_slot::ClaimWrite>,
    pub detail: crate::engine::event::ErrorDetail,
    /// The log said it already ([`RequestState::say_fetch_failure`]).
    pub said: bool,
}

/// The credentials a cycle check met below a target.
type CredentialsMet = Result<Arc<[Addr]>, ArcErr>;

/// The mutable state of a request, shared by all its child [`RequestState`]s.
pub struct RequestStateData {
    pub engine: Weak<Engine>,
    pub request_id: String,
    pub ctoken: StdCancellationToken,
    pub dep_dag: Mutex<DepDag>,
    /// Counts the speculative `RequestState`s alive on this request: each one
    /// holds a clone of it. See [`RequestState::speculative_live`].
    speculative_live: Arc<()>,
    /// The queries reported to leave out a target for a cycle
    /// ([`RequestState::first_report`]). A few at most.
    reported_queries: Mutex<Vec<ReportedQuery>>,
    // Key includes `is_top`: a top-level frame surfaces a failure as the run's own
    // (`surface_top`) where a dependency frame reports it as collateral. The two
    // results are not interchangeable, so they must not share a cell. The codegen
    // tree write-back does not depend on `is_top`: it single-flights on
    // `mem_codegen_tree`.
    pub(crate) mem_result: Memoizer<
        (AddrKey, OutputMatcher, bool),
        Result<Arc<crate::engine::result::MemoResult>, ArcErr>,
    >,
    pub(crate) mem_execute_cache: Memoizer<(AddrKey, String), ExecuteCacheResult>,
    /// The approval of a run that needs one, keyed as the run. Apart from
    /// `mem_execute_cache` because that one computes again after a query's
    /// cycle ([`RequestState::memoized`]), and nobody is asked twice.
    pub(crate) mem_approval: Memoizer<(AddrKey, String), Result<(), ArcErr>>,
    /// Single-flights the per-addr result lock and the cache fetch or execute
    /// under it, keyed by `Addr` alone (not `is_top`/`outputs`). The
    /// `(outputs, is_top)` `mem_result` cells all await this, share its one read
    /// guard, then filter outputs. The guard is held only weakly here: it lives
    /// as long as the artifacts carrying it (see `result::GuardSlot`).
    ///
    /// The per-addr lock is not reentrant. With a wider key, two sibling
    /// computations of one addr could both take it and deadlock.
    pub(crate) mem_locked_result: Memoizer<AddrKey, Result<Arc<LockedResolution>, ArcErr>>,
    /// Single-flights the codegen tree write-back, keyed by `Addr` alone. Every
    /// frame that resolves the target offers it: the top-level one, each
    /// dependent that reads an output group, and the `meta` walk that only hashes
    /// it. Exactly one performs it, so the tree is written once per addr per
    /// request, however the target was reached. The in_place write-back guard and
    /// the fixpoint registration are inside it for the same reason: one write, one
    /// guard, one fixpoint.
    ///
    /// Not through [`RequestState::memoized`]: no cycle that a look met can end
    /// up here. The target has its result by then, so what the guard resolves is
    /// in its cells already. The fixpoint resolves on a request of its own and
    /// fails nothing.
    pub(crate) mem_codegen_tree: Memoizer<AddrKey, Result<(), ArcErr>>,
    /// Single-flights a credential's first fetch sandbox within the request,
    /// keyed by the credential's address and its source's config key.
    /// Concurrent first fetches build the tools and stage them once, on edges
    /// in this request's DepDag. The value is the sandbox the engine kept,
    /// which another request may have installed first.
    pub(crate) mem_credential_sandbox:
        Memoizer<String, Result<Arc<crate::engine::credential_sandbox::KeptSandbox>, ArcErr>>,
    /// Single-flights a cache credential's first fetch within the request,
    /// keyed by the credential's address and how many times a lapse handed its
    /// caches back. Every target outside the credential's closure set that
    /// misses at once waits on one fetch, and a lapse lets the request fetch
    /// again.
    ///
    /// Not through [`RequestState::memoized`]: a fetch starts once the
    /// credential's closure walk is done. That walk resolved, under no look,
    /// all that the fetch reaches, with every look on the way. A cycle that a
    /// fetch still meets is in the graph itself, whoever asks.
    pub(crate) mem_cache_fetch: Memoizer<String, Result<(), ArcErr>>,
    /// Each cache credential's closure set on this request, keyed by the
    /// credential. Per request, so a long-lived engine (the LSP's) walks again
    /// after a BUILD edit.
    pub(crate) cache_closures: crate::engine::cache_credential::CacheClosures,
    /// The credentials each producer target's dependency closure uses, and
    /// where, by producer: every consumer of a producer-sourced credential in
    /// the request keys on one walk. Per request, so an edited BUILD file is
    /// walked again.
    pub(crate) mem_producer_closure:
        Memoizer<AddrKey, Result<Arc<[crate::engine::credential::ClosureCredential]>, ArcErr>>,
    /// The targets whose whole graph was walked for a cycle before a build
    /// that may need them took its lock (`Engine::refuse_build_cycle`). The
    /// `bool` says whether the walk was under a query's look: a look records no
    /// edge in `dep_dag`, so its walk does not replace the build's own. The
    /// value is the credentials met.
    pub(crate) mem_build_graph: Memoizer<(AddrKey, bool), CredentialsMet>,
    /// Everything a fetch of a credential can reach, by credential, for the
    /// same check.
    pub(crate) mem_fetch_closure: Memoizer<AddrKey, Result<Arc<FxHashSet<Addr>>, ArcErr>>,
    /// Each sign-in state's generation as this request read it, by state
    /// digest: read once per run, so every consumer has the same key.
    pub(crate) sign_in_generations: crate::engine::credential::SignInGenerations,
    /// Single-flights the lazy pull of one remote blob, keyed by
    /// `(addr, hashin, blob name)`. Two `outputs` cells of the same addr both need
    /// its support files. Without this they would download the same blob twice,
    /// and two writers would race on one cache key.
    pub(crate) mem_remote_blob: Memoizer<(AddrKey, String, String), Result<bool, ArcErr>>,
    pub mem_meta: Memoizer<AddrKey, Result<ResultMeta, ArcErr>>,
    /// What each target of this request adds to the `ResultMeta::realize` of
    /// its dependents, recorded beside its `mem_meta` value.
    pub(crate) realize_sets: crate::engine::realize::RealizeSets,
    /// The targets of some `ResultMeta::realize` this request has run, or
    /// found in the local cache (see the `realize` module).
    pub(crate) realized: Mutex<FxHashSet<Addr>>,
    /// Whether the runner of a target keyed on its inputs may run it
    /// (`Engine::refuse_unhashed_runner_env`), asked once per target however
    /// many dependents realize it at once. No entry for one without a runner.
    pub(crate) mem_runner_env: Memoizer<AddrKey, Result<(), ArcErr>>,
    /// A credential's walk, once per request per `(address, chain keys)`: its
    /// source, its runners, its nested credentials and its producer.
    pub(crate) mem_credential_walk:
        Memoizer<(String, Vec<String>), Result<Arc<crate::engine::credential::Resolution>, ArcErr>>,
    pub mem_spec: Memoizer<AddrKey, Result<Arc<EngineTargetSpec>, ArcErr>>,
    pub mem_def: Memoizer<AddrKey, Result<Arc<ExtendedTargetDef>, ArcErr>>,
    own_spec: OwnCopies<AddrKey, Arc<EngineTargetSpec>>,
    own_def: OwnCopies<AddrKey, Arc<ExtendedTargetDef>>,
    /// The parse half of a def ([`Engine::parse_def`]) of each target a query
    /// target looked at the definition of. Only that look fills it, so a
    /// target no query looked at keeps no second def. The def itself starts
    /// from it, so none is parsed again. Its computation resolves no target,
    /// so it can neither meet a cycle nor wait on another cell.
    pub(crate) mem_parsed: Memoizer<AddrKey, Result<Arc<ParsedDef>, ArcErr>>,
    pub(crate) mem_expanded_inputs:
        Memoizer<AddrKey, Result<Arc<crate::engine::expand::ExpandedInputs>, ArcErr>>,
    pub mem_packages: Memoizer<String, Result<Arc<Vec<String>>, ArcErr>>,
    /// Outer memoizer for `Engine::probe_segments`. Keyed by the target package;
    /// the cached value is the flat accumulation of every provider's probe across
    /// every parent package.
    pub mem_probe: Memoizer<PkgBuf, ProbeStatesResult>,
    /// Inner memoizer for `Engine::probe_segments`. Keyed by `(provider_name, pkg)`
    /// so a given provider's probe of a given package runs at most once per request.
    pub mem_probe_inner: Memoizer<(String, PkgBuf), ProbeStatesResult>,
    /// Memoizer for `ProviderExecutor::states_under`. Keyed by the subtree prefix,
    /// so the package walk and probes for a given prefix run at most once per
    /// request. The walk can cover the whole workspace, and a `list` can call it
    /// once per package (e.g. the go go_src query).
    pub mem_states_under: Memoizer<PkgBuf, ProbeStatesResult>,
    /// When false, fanout sites await every concurrent child instead of
    /// short-circuiting on the first error, and aggregate the errors into a
    /// `MultiError`. Defaults to true.
    pub fail_fast: bool,
    /// How many trailing lines of a failing target's process log to show in its
    /// diagnostic box (`heph run --log-lines`). The full log is always saved as
    /// the `log.txt` artifact; this only bounds the rendered tail.
    pub log_tail_lines: usize,
    /// Whether this request's walks act on listed facts: `Engine::query`'s walk
    /// and the query-target walk (`EngineProviderExecutor::query`). Never read
    /// by `states_under`, `Engine::states`, `get_spec` or `Selection::selects`.
    pub listed_facts_trust: crate::engine::listed::ListedFactsTrust,
    /// Optional one-way build-progress event stream. Lives in the shared
    /// `Arc<RequestStateData>`, so `with_parent` / `with_skip_provider` children
    /// inherit it.
    pub events: Option<crate::engine::event::EventSender>,
    /// Build-event hooks registered on the engine, fanned out from [`emit`].
    /// Cloned from `engine.hooks()` once per top-level request; shared via the
    /// `Arc<RequestStateData>` so `with_parent`/`with_skip_provider` children
    /// inherit them. Usually empty (a no-op slice walk on the emit hot path).
    ///
    /// [`emit`]: RequestState::emit
    pub hooks: Vec<Arc<dyn crate::engine::hook::Hook>>,
    /// `--frozen`: this run verifies the codegen tree instead of writing it.
    ///
    /// Request-scoped, not per-call, because the `copy` write-back also runs on
    /// dependency frames, and those resolve with `ResultOptions::default()`. The
    /// flag on `ResultOptions` reaches only the frame the user's options were
    /// built for, the top-level one. That frame sets this before it resolves any
    /// dependency, so every frame beneath it reads the run's real mode.
    pub(crate) frozen: std::sync::atomic::AtomicBool,
    /// Keys the fs plugin's codegen reports have already fired for in this
    /// run ([`CodegenReport::first_in_run`]): a `Modified` warning, an
    /// unrecorded-match warning and a `CodegenExcluded` event each fire once
    /// per path per request.
    ///
    /// [`CodegenReport::first_in_run`]: hbuiltins::pluginfs::CodegenReport::first_in_run
    pub(crate) codegen_reported: Mutex<FxHashSet<String>>,
    /// Guards the one-shot `RequestConfig` announcement so it fires once per request
    /// regardless of which entry point (`result` / `result_addr`) is hit first.
    pub workers_announced: std::sync::atomic::AtomicBool,
    /// The `PoolUsage` sampler, started by this request's first admission
    /// ([`RequestState::sample_pool`]) and finished when the request's data
    /// drops, before the hooks close. Empty for a request that admits nothing.
    pool_sampler: std::sync::OnceLock<Arc<PoolSampler>>,
    /// Guards the `Matched` stream so only the first/top-level `result` (or the
    /// single-addr entry in `run`) announces the matched set. Inner `result`
    /// invocations sharing this request's data must stay silent. A second
    /// announcement would inflate the client's matched total and set its
    /// `complete` marker too early.
    pub matched_announced: std::sync::atomic::AtomicBool,
    /// Sandbox cleanups this request enqueued that are not finished (queued or
    /// running on the global cleaner thread). Each cleanup job carries the
    /// counter, and the cleaner decrements it on completion. The shutdown path
    /// keeps the TUI open and the process alive until it is zero.
    ///
    /// **Wait on this only after releasing the request.** `RequestStateData`'s
    /// drop submits the request's last background work, its [`DeferredTrims`]
    /// batch. A waiter that keeps its `Arc<RequestState>` alive can see zero
    /// while a trim is still to come. `heph run` has the right order: the
    /// drain loops in `tui::backend` run after the app future, which owns the
    /// request, has returned.
    ///
    /// The counter never counts work that the cleaner does not have yet. If it
    /// did, a request that something keeps alive would stop the process from
    /// exiting, instead of only leaking: see [`sandbox_cleaner::enqueue`].
    ///
    /// [`sandbox_cleaner::enqueue`]: crate::engine::sandbox_cleaner::enqueue
    pub bg_pending: crate::engine::sandbox_cleaner::PendingCounter,
    /// This request's sandbox removals that still hold a `sandbox` pool slot:
    /// one per queued removal, dropped once its slot is back. The last
    /// `PoolUsage` waits for it (bounded), so the report a request ends on
    /// shows the slots its runs freed.
    sandbox_removals: crate::engine::sandbox_cleaner::PendingCounter,
    /// Per-request registry of culprits, keyed by what is to blame (a target,
    /// or a provider's source file that did not evaluate). Populated by the `result_addr`
    /// classifier (first-writer-wins dedup) and drained once at the end of
    /// execution for rendering. Shared via `Arc<RequestStateData>`, so
    /// `with_parent` / `with_skip_provider` children record into the same map.
    pub failures: Mutex<indexmap::IndexMap<Culprit, Arc<TargetFailure>>>,
    /// The culprits met under a remote cache credential's fetch, first
    /// writer wins. Not failures of the run yet: one moves to `failures` when
    /// a target of the run fails for it ([`RequestState::take_fetch_failure`]).
    fetch_failures: Mutex<FxHashMap<Culprit, FetchFailure>>,
    /// The secret values each target was handed this request: its
    /// credentials' material when it ran, never a deferred value. They are
    /// scrubbed from its recorded failure
    /// ([`compact`](crate::engine::failure_record::compact)). Request state
    /// only: never on a def, never hashed, dropped with the request. Written
    /// only by a target that has some to scrub, read only on a failure.
    scrubs: Mutex<Scrubs>,
    /// Each source file's index, by (provider, workspace-relative file), as
    /// the provider gave it ([`Provider::source_index`](hplugin::provider::Provider::source_index)),
    /// `None` included: asked once per file per request, however many
    /// diagnostics point into it. The map's lock is held only to get or
    /// insert a file's cell, so files load in parallel. Filled only on a
    /// failure, read only by [`RequestState::decl_field_loc`]; never reaches
    /// a hash.
    source_indexes: Mutex<SourceIndexes>,
    /// Each package's target names, listed once per request for a target
    /// not found in it ([`Engine::load_not_found`]). Filled only on a
    /// failure, read only by its record's suggestions; never reaches a hash.
    not_found_listings: Mutex<FxHashMap<PkgBuf, crate::engine::not_found::ListingCell>>,
    /// How many times a provider was asked for a source index this request:
    /// one per file is the budget ([`RequestState::source_index_loads`]).
    source_index_loads: std::sync::atomic::AtomicUsize,
    /// How many request-end passes ([`RequestState::skipped_report`]) ran:
    /// one per failed request is the budget.
    report_passes: std::sync::atomic::AtomicUsize,
    /// How many request-end path passes ([`DepDag::culprit_paths`]) ran: one
    /// per handing-out of the failures, however many there are.
    path_passes: std::sync::atomic::AtomicUsize,
    /// What each root failure took down, keyed by the root's formatted addr:
    /// the targets whose `ResultEnd` named it as `upstream_of`. Read by the
    /// interactive failure report's `took down:` row.
    took_down: Mutex<FxHashMap<String, TookDown>>,
    /// The targets whose failing `ResultEnd` was a stop, not a failure
    /// ([`RequestState::end_is_cancelled`]), by formatted addr: roots and
    /// what they took down. The report leaves them out.
    cancelled: Mutex<FxHashSet<String>>,
    /// The targets that started and did not end yet, though they failed or
    /// were dropped ([`RequestState::withhold_end`]). Almost always none.
    withheld_ends: Mutex<Vec<(Addr, Option<crate::engine::event::FetchScope>)>>,
    /// What `--fail-fast` stopped, for the report's `stopped by --fail-fast`
    /// lines. Written only under `--fail-fast`.
    fail_fast_log: Mutex<FailFastLog>,
    /// Decision maker for `approval`-gated targets. `None` in non-interactive
    /// contexts that never set one (gc, tests): a target requiring approval then
    /// fails with a clear error. Shared via `Arc<RequestStateData>`, so child
    /// states inherit it.
    pub approval: Option<Arc<dyn crate::engine::approval::ApprovalHandler>>,
    /// This request may hash, probe and read, but must never take the exclusive
    /// per-addr result lock.
    ///
    /// Set only by [`Engine::new_hash_only_state`], which re-reads the tree from
    /// *inside* an in-flight resolution: the in_place write-back guard and the
    /// fixpoint recompute. Such a nested request shares the engine's one
    /// `ResultLock` with its outer request, but not its `mem_locked_result`, the
    /// memoizer that makes a request take each per-addr lock only once. A nested
    /// write acquire would wait for the outer request's read guard, which is held
    /// until the nested call returns: a deadlock.
    ///
    /// A cacheable miss therefore answers [`HashUnknownError`] instead of
    /// building. Targets that take no lock at all (`@heph/fs`, see
    /// `resolve_locked_inner`'s `skip_lock`) still execute normally, because
    /// these requests exist to re-read the tree.
    pub hash_only: bool,
    /// When the root request started, as unix milliseconds on the engine's
    /// wall clock. The age of a `max_age_local` entry is measured to this
    /// moment, so an entry is fresh or expired for the whole of one run. A
    /// nested hash-only request carries its enclosing request's.
    pub(crate) started_at_ms: i64,
    /// What `--force` / `--no-scratch` on a selector run reach. Set at most once,
    /// by `Engine::result` before its walk starts; see [`Selection`].
    ///
    /// Per `RequestStateData`, so every `with_parent` / speculative child of the
    /// request sees it. A [`hash_only`](Self::hash_only) request is a separate
    /// `RequestStateData`, so it never does.
    selection: std::sync::OnceLock<Selection>,
    /// The front end binds params with `--param` (`heph run`). When the params
    /// of a requested address refuse it (a family left unbound, an undeclared
    /// arg), the error says to bind with `--param`, rather than in the address.
    /// See [`RequestState::offer_run_param`].
    run_param: std::sync::atomic::AtomicBool,
    /// `--shell=ADDR`: the one target of this request that is entered instead of
    /// run, and the terminal handed to it. See [`ShellTarget`].
    ///
    /// Fixed when the request is constructed and never changed: "does this
    /// frame shell?" must be a pure function of the addr for the request's whole
    /// lifetime, so no frame can resolve before it is known.
    shell: Option<ShellTarget>,
    /// Post-write `cache.history` trims held back until this request's cache
    /// read guards are gone.
    ///
    /// **Must stay the last field**: fields drop in declaration order. See
    /// [`DeferredTrims`].
    deferred_trims: DeferredTrims,
}

/// One deferred post-write trim: how many revisions of a target to keep, and
/// the revision this request wrote (which the trim must never delete).
#[derive(Debug)]
struct PendingTrim {
    keep: u32,
    hashin: String,
}

/// The request's post-write `cache.history` trims, submitted once the request
/// state, and every cache read guard it holds, is gone.
///
/// Trimming deletes revisions, so it needs the target's **write** lock. The
/// lock is per-addr, not per-revision, and `gc.rs` documents why a read is not
/// enough. A trim run inline, where `cache_locally` finishes, never succeeds:
/// the request can hold the addr's read guard until it ends, because every
/// artifact handed out carries it. The trim's non-blocking `try_write` would
/// always fail, and only the next `heph gc` would enforce `cache.history`.
///
/// So the decision is recorded here when the revision is written, and executed
/// afterwards on the background cleaner lane.
///
/// **This must stay the last field of [`RequestStateData`].** Rust drops a
/// struct's fields in declaration order *after* its own `Drop::drop` returns.
/// As the last field, this one submits the trims once every memoizer, and every
/// read guard it holds, has dropped. In an earlier position the trims would
/// fail silently.
struct DeferredTrims {
    engine: Weak<Engine>,
    bg_pending: crate::engine::sandbox_cleaner::PendingCounter,
    /// Keyed by addr, one entry per addr: `execute_and_cache_inner` runs inside
    /// the addr-keyed `mem_locked_result` cell, so one request writes at most
    /// one revision per addr.
    ///
    /// The in_place fixpoint (`maybe_store_fixpoint` →
    /// `duplicate_cache_revision`) does file two revisions under one addr, but
    /// never reaches here. The trim keeps its duplicate for two reasons: the
    /// duplicate is stamped strictly newer than the primary, and an in_place
    /// def's `cache.history` is doubled. If either changes, the trim can delete
    /// a revision that is still wanted.
    trims: Mutex<FxHashMap<Addr, PendingTrim>>,
    /// Revisions this request wrote over an earlier build of them, whose blobs
    /// are due (see [`superseded`](crate::engine::superseded)). Kept apart from
    /// `trims`: they are due whatever the history budget, and a fixpoint is a
    /// second revision of its addr. Deleted after the trims, which may delete
    /// the whole revision.
    superseded: Mutex<FxHashSet<(Addr, String)>>,
    /// Set by the `heph gc` sweep for the request state that resolves its
    /// targets (phase 1). The sweep itself trims in phase 2. Background trims
    /// from phase 1 would race phase 2's write locks, make `GcStats` report
    /// whichever ran first, and print a contended-lock notice that names this
    /// same process as the holder.
    suppressed: std::sync::atomic::AtomicBool,
    /// The batch's retry delay, in nanoseconds.
    ///
    /// A field, not the constant from `gc`, so a test can widen it.
    /// `the_exit_gate_is_held_across_the_trim_retry` times the drain to prove
    /// that the retry runs *inside* the cleaner job, under the counter that
    /// gates process exit. With the 25ms production value, a loaded machine
    /// could make that test pass for the wrong reason.
    retry_delay_nanos: std::sync::atomic::AtomicU64,
    /// Set as the request ends, when it leaves superseded blobs to delete.
    cleanup: CleanupToken,
}

/// Stops the deletion of a request's superseded blobs on a Ctrl-C.
///
/// The request's own token cannot do it: the request's end cancels and
/// unregisters that token, and the deletion starts after the end. This one takes
/// its place among the engine's [`request_ctokens`](Engine::request_ctokens)
/// until it drops. The default is registered nowhere.
#[derive(Default)]
struct CleanupToken {
    ctoken: StdCancellationToken,
    registered: Option<(Weak<Engine>, String)>,
}

impl CleanupToken {
    /// Take over from `request`, the token of the ending request `id`. Call it
    /// before the request's end cancels that token. The new token is registered
    /// first and then compared, so that no Ctrl-C falls between the two.
    fn take_over(engine: &Weak<Engine>, id: &str, request: &StdCancellationToken) -> Self {
        let ctoken = StdCancellationToken::new();
        let key = format!("{id} cleanup");
        if let Some(engine) = engine.upgrade()
            && let Ok(mut tokens) = engine.request_ctokens.lock()
        {
            tokens.insert(key.clone(), ctoken.clone());
        }
        if request.is_cancelled() {
            ctoken.cancel();
        }
        Self {
            ctoken,
            registered: Some((Weak::clone(engine), key)),
        }
    }

    fn is_cancelled(&self) -> bool {
        self.ctoken.is_cancelled()
    }
}

impl Drop for CleanupToken {
    fn drop(&mut self) {
        if let Some((engine, key)) = self.registered.take()
            && let Some(engine) = engine.upgrade()
            && let Ok(mut tokens) = engine.request_ctokens.lock()
        {
            tokens.remove(&key);
        }
    }
}

impl DeferredTrims {
    fn push(&self, addr: &Addr, keep: u32, hashin: String) {
        if self.suppressed.load(std::sync::atomic::Ordering::Relaxed) {
            return;
        }
        self.trims
            .lock()
            .insert(addr.clone(), PendingTrim { keep, hashin });
    }

    fn push_superseded(&self, addr: &Addr, hashin: String) {
        if self.suppressed.load(std::sync::atomic::Ordering::Relaxed) {
            return;
        }
        self.superseded.lock().insert((addr.clone(), hashin));
    }
}

impl Drop for DeferredTrims {
    fn drop(&mut self) {
        let trims = std::mem::take(&mut *self.trims.lock());
        // This request holds the home lock nowhere at this point: each hold lives
        // in the frame of a resolution, which holds the request too.
        let superseded = std::mem::take(&mut *self.superseded.lock());
        let cleanup = std::mem::take(&mut self.cleanup);
        if trims.is_empty() && superseded.is_empty() {
            return;
        }
        let Some(engine) = self.engine.upgrade() else {
            tracing::debug!(
                trims = trims.len(),
                "engine dropped before its deferred cache-history trims ran"
            );
            return;
        };
        // The read guards that block the batch's trims are held by artifacts, not
        // by memoized values (see `result::GuardSlot`). `deferred_trims` is the
        // last field of `RequestStateData`, so the request's memoizers are gone
        // when this drop runs. The tasks they aborted may still hold artifacts,
        // and with them a read, until the runtime processes the aborts. So the
        // batch below probes, probes again, and retries once.

        // One job for the batch: `try_trim_after_write` is non-blocking and
        // short, and a job per target would allocate a boxed closure per written
        // revision. With one job, the batch also waits once, not once per target.
        //
        // Bookkeeping lane, never the reclaim one. At request-state drop the
        // reclaim backlog is at its longest: every sandbox the run finished with
        // is still queued for `remove_dir_all`. On a shared queue the batch would
        // wait for all of them, each a removal of 5k-50k inodes. Process exit
        // waits on `bg_pending`, which both lanes feed, so it would take the
        // removals *plus* the trim instead of the longer of the two.
        //
        // The retry's one sleep is in the bookkeeping lane too, so it never delays
        // a reclaim. Neither does the deletion of superseded blobs, which follows
        // the trims: it has a retry sleep of its own, a short pause per hold, and
        // waits for its deletes to commit. It stops when the home is busy twice,
        // and between two holds once the run is cancelled.
        //
        // The retries run *inside* this job, so the `bg_pending` slot taken by
        // `enqueue` is held across them and the process cannot exit during a
        // retry. On a thread of their own, the slot would be released after the
        // first pass.
        let delay = Duration::from_nanos(
            self.retry_delay_nanos
                .load(std::sync::atomic::Ordering::Relaxed),
        );
        crate::engine::sandbox_cleaner::enqueue(
            crate::engine::sandbox_cleaner::Lane::Bookkeeping,
            format!("gc trim {} target(s)", trims.len()),
            Box::new(move || {
                let report = engine.run_trim_batch_with_delay(
                    trims.into_iter().map(|(addr, t)| (addr, t.keep, t.hashin)),
                    delay,
                );
                // Say what the batch did. Without this, a batch that trimmed
                // nothing looks the same as one that worked.
                tracing::debug!(
                    batch = report.batch,
                    retried = report.retried,
                    delayed = report.delayed,
                    still_contended = report.still_contended,
                    failed = report.failed,
                    removed = report.removed,
                    bytes = report.bytes,
                    "deferred cache-history trims drained",
                );
                // When *every* target is still contended, the read guards were
                // probably never released: `deferred_trims` is not the last field
                // of `RequestStateData`, or a memoizer retains a guard. Then
                // `cache.history` is never enforced, and at `debug` nobody would
                // see it.
                if report.batch > 0 && report.still_contended == report.batch {
                    tracing::warn!(
                        batch = report.batch,
                        "every deferred cache-history trim lost its lock; \
                         cache.history was not enforced by this run",
                    );
                }
                if report.failed > 0 {
                    tracing::warn!(
                        failed = report.failed,
                        batch = report.batch,
                        "deferred cache-history trims failed; those targets keep their stale revisions",
                    );
                }
                let mut blobs = 0;
                if !superseded.is_empty() {
                    let reclaimed = engine.reclaim_superseded(
                        superseded.into_iter().collect(),
                        BusyHome::Leave,
                        delay,
                        &|| !cleanup.is_cancelled(),
                    );
                    tracing::debug!(?reclaimed, "superseded cache blobs drained");
                    blobs = reclaimed.blobs;
                }
                // Either one freed pages inside cache.db: give them back to the
                // filesystem when due. In this job, not a thread of its own, so
                // the `bg_pending` slot covers it like the retries above. It is
                // bounded by its time budget and never fails the run.
                if report.removed > 0 || blobs > 0 {
                    engine.reclaim_cache_db_after_trim();
                }
                Ok(())
            }),
            Arc::clone(&self.bg_pending),
        );
    }
}

/// The target `--shell=ADDR` named, and the terminal it gets.
///
/// Request-scoped rather than carried in `ResultOptions`, because a
/// `ResultOptions` does not reach every frame:
///
/// - Only selection and group inlining pass it down. Dependency resolution
///   resets it (`ResultOptions::default()`) and `meta` has no `opts` in scope.
///   So `--shell=` would do nothing, silently, for an addr reached as a
///   dependency.
/// - `mem_locked_result` is keyed by `Addr` alone. If the *frame's* options
///   decided whether to enter a shell, an addr reached both as a selected target
///   and as a dependency would keep the answer of whichever frame came first.
///   Read from the request, the answer depends on the addr alone, so every frame
///   agrees.
///
/// At most one target may get the terminal. `Engine::result` and the
/// transparent-group gate enforce that for bare `--shell`. Here exactly one
/// address matches, and every other frame resolves with no terminal.
pub struct ShellTarget {
    /// The address to enter. Matched by equality against every addr the request
    /// resolves.
    pub addr: Addr,
    /// `None` when the client has no terminal to hand over. The request is then
    /// refused at the start: a build without the shell would ignore the flag.
    pub terminal: Option<crate::engine::result::InteractiveWrapper>,
}

impl std::fmt::Debug for ShellTarget {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        // `InteractiveWrapper` is an `Arc<dyn Fn>`, which has no `Debug`: print
        // only whether there is one.
        f.debug_struct("ShellTarget")
            .field("addr", &self.addr)
            .field("terminal", &self.terminal.is_some())
            .finish()
    }
}

/// One frame of the live resolution path (the breadcrumb chain). Built as an
/// `Arc` cons-list so `with_parent` forks it with a single allocation and child
/// subtrees share ancestors without copying. Used for cycle detection on the
/// *speculative* path (see [`RequestState::speculative`] / [`RequestState::track_dep`]).
struct Crumb {
    addr: Addr,
    parent: Option<Arc<Crumb>>,
    /// How many looks it was made under ([`Speculation::depth`]).
    looks: u32,
    /// Whether it is built, or resolved for one that is, under the innermost
    /// of those looks.
    built: bool,
}

/// What a look computed for itself, because the request's one computation waits
/// for that look and so cannot be waited on ([`RequestState::memoized_or_own`]).
/// Keyed by the look's [`Speculation::id`], 0 for what no look led to.
type OwnCopies<K, T> = Memoizer<(u64, K), Result<T, ArcErr>>;

/// One query's look at one candidate ([`RequestState::speculative`]), and the
/// look it was made under. Two looks are compared by the address of this value.
#[derive(Debug)]
struct Speculation {
    /// Unique in the process, and never 0.
    id: u64,
    parent: Option<Arc<Speculation>>,
    /// 1 for a look made under no other.
    depth: u32,
    state: Mutex<LookState>,
    /// For a [probe](RequestState::probe), the cycles met directly under it.
    rings: Option<Mutex<Vec<Ring>>>,
    /// See [`RequestState::speculative_live`].
    _live: Arc<()>,
}

/// See [`RequestState::first_report`].
struct ReportedQuery {
    made_by: Option<Addr>,
    by: Addr,
    query: hmodel::htmatcher::Matcher,
}

/// Whether a cycle a query meets under a look may end that look, rather than
/// be skipped by the query ([`RequestState::hand_up`]).
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub(crate) enum LookState {
    /// It may not: what is looked at is known to match, or nobody asked.
    Closed,
    /// It may: whether what is looked at matches is not known yet.
    Open,
    /// It did: every query under the look fails with the cycles it meets. For
    /// a [probe](RequestState::probe): the probe was given up.
    HandedUp,
    /// It did, and then the look ended with something other than a cycle. What
    /// was resolved under it is not valid, and the look has to be made again.
    Redo,
}

/// A cycle met under a [probe](RequestState::probe).
#[derive(Debug, Clone)]
pub(crate) struct Ring {
    pub(crate) path: Vec<Addr>,
    /// [`Crumb::looks`] of the target it leads back to.
    looks: u32,
    /// Whether it was met by a build.
    built: bool,
}

/// A mark on a [`CycleError`] that leaves a memo cell computed under a
/// speculative state. The look itself may close the cycle, and a look is no
/// dependency, so the cycle holds for that look and nobody else
/// ([`RequestState::memoized`]). The failures a [probe](RequestState::probe)
/// met together carry it too.
///
/// `None`: computed under no look, whatever an inner mark says. It prints
/// nothing, because it is not a cause. It is weak because an error is kept for
/// the whole request, and the look ends long before.
#[derive(Debug)]
struct FoundUnder(Option<Weak<Speculation>>);

impl FoundUnder {
    fn new(look: Option<&Arc<Speculation>>) -> Self {
        Self(look.map(Arc::downgrade))
    }
}

/// Mark `e`, what a memo cell computed under `look` failed with, if it is a
/// cycle or has a mark already. The outermost mark is then always the cell's
/// own; an error no look touched is left as it is.
fn mark_cycle(e: anyhow::Error, look: Option<Arc<Speculation>>) -> anyhow::Error {
    let marked = find::<FoundUnder>(&e).is_some();
    if !marked && (look.is_none() || find::<CycleError>(&e).is_none()) {
        return e;
    }
    e.context(FoundUnder::new(look.as_ref()))
}

/// Whether `e` holds for the look it was found under only.
fn found_under_a_look(e: &anyhow::Error) -> bool {
    matches!(find::<FoundUnder>(e), Some(FoundUnder(Some(_))))
}

impl std::fmt::Display for FoundUnder {
    fn fmt(&self, _: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        Ok(())
    }
}

impl std::error::Error for FoundUnder {}

/// The targets `--force` / `--no-scratch` reach on a selector run: every target
/// the run's selector matches, in a package the run's walk enumerates.
///
/// Force is a property of the request and the target, not of the call path. The
/// lock-and-execute step is single-flighted per addr and keeps the `force` of
/// its first caller, and a dependency is always asked for unforced. A selected
/// target can be reached as a dependency first: from another selected target, or
/// from the walk (e.g. a provider's `get` that builds a target to answer a label
/// check). A per-caller flag would then serve it from cache, and the top-level
/// forced call would come too late. This is asked wherever the target is first
/// resolved, so every caller of one addr gets the same answer.
///
/// Only packages the walk can enumerate count. `//...` matches every address by
/// prefix, including targets the walk never lists (the go stdlib and third-party
/// modules under `@heph/go/...`). Without the package check, `--force //...`
/// would rebuild the Go standard library and re-download every module.
///
/// The check is per package, not per listed target. Inside a package the walk
/// enumerates, a target the selector matches is selected even when the provider
/// resolves it without listing it (go's `_lint-analyze@…` and `_go_mod`, reached
/// as dependencies). A check per listed target would be async and fallible: it
/// needs a memoized `list` per package. The cost of the wider check is rebuild
/// time on a forced package selector, never a wrong result.
///
/// Not covered: members of a forced transparent group, which inherit `force`
/// through the call path.
#[derive(Debug)]
pub(crate) struct Selection {
    matcher: hmodel::htmatcher::Matcher,
    /// Each provider's package list for the walk, as
    /// `Engine::provider_packages` returns them: sorted byte-lexicographically,
    /// so membership is a binary search. A provider whose listing failed has no
    /// entry; the walk reports that failure itself.
    packages: Vec<Arc<Vec<String>>>,
    force: bool,
    no_scratch: bool,
}

impl Selection {
    pub(crate) fn new(
        matcher: hmodel::htmatcher::Matcher,
        packages: Vec<Arc<Vec<String>>>,
        force: bool,
        no_scratch: bool,
    ) -> Self {
        Self {
            matcher,
            packages,
            force,
            no_scratch,
        }
    }

    /// Whether the selector picks this target. Checks in the walk's order
    /// (address, then spec, then def), on values the caller already holds, so it
    /// costs no resolution and cannot fail.
    pub(crate) fn selects(&self, addr: &Addr, spec: &TargetSpec, def: &TargetDef) -> bool {
        use hmodel::htmatcher::MatchResult;
        // The address alone rejects most dependencies of a scoped selector, so
        // it goes before the package search.
        let by_addr = self.matcher.matches_addr(addr);
        if by_addr == MatchResult::MatchNo {
            return false;
        }
        let pkg = addr.package.as_str();
        let enumerated = self
            .packages
            .iter()
            .any(|pkgs| pkgs.binary_search_by(|p| p.as_str().cmp(pkg)).is_ok());
        if !enumerated {
            return false;
        }
        if by_addr == MatchResult::MatchYes {
            return true;
        }
        match crate::engine::matcher_spec::match_spec(&self.matcher, spec) {
            MatchResult::MatchYes => true,
            MatchResult::MatchNo => false,
            MatchResult::MatchShrug => {
                crate::engine::matcher_target::match_target(&self.matcher, spec, def)
                    == MatchResult::MatchYes
            }
        }
    }

    /// The `(force, no_scratch)` a target is resolved with, given what its
    /// caller asked for. Only consults the selector when it would change the
    /// answer, so an unforced run, or a caller already forcing, pays nothing.
    pub(crate) fn effective(
        &self,
        force: bool,
        no_scratch: bool,
        addr: &Addr,
        spec: &TargetSpec,
        def: &TargetDef,
    ) -> (bool, bool) {
        let adds = (self.force && !force) || (self.no_scratch && !no_scratch);
        if !adds || !self.selects(addr, spec, def) {
            return (force, no_scratch);
        }
        tracing::debug!(
            %addr,
            force = self.force,
            no_scratch = self.no_scratch,
            "target is in the forced selection"
        );
        (force || self.force, no_scratch || self.no_scratch)
    }
}

/// Per-invocation state. `with_parent` forks it cheaply: a fork shares the same
/// [`RequestStateData`].
pub struct RequestState {
    pub data: Arc<RequestStateData>,
    /// Provider names excluded from query iteration for this request subtree.
    pub skip_providers: Arc<HashSet<String>>,
    /// The ancestor chain of this invocation (parent first), mirroring the
    /// `with_parent` stack. Always maintained so a [`speculative`] fork can seed
    /// its cycle check from the real ancestors at the fork point. Its head is
    /// [`parent`](RequestState::parent).
    ///
    /// [`speculative`]: RequestState::speculative
    crumbs: Option<Arc<Crumb>>,
    /// When set, this subtree is a *speculative* inspection: a query resolves a
    /// candidate's spec/def only to evaluate its matcher, not as a real
    /// dependency. [`track_dep`] then checks the breadcrumb for ancestor
    /// reentry, so the query can skip candidates that cause a cycle. It does
    /// **not** commit edges to the shared [`DepDag`], because an edge that is no
    /// real dependency would close a false cycle later.
    ///
    /// [`track_dep`]: RequestState::track_dep
    speculative: Option<Arc<Speculation>>,
    /// Set under a target being *built* from a speculative state (a provider
    /// asked for it through its executor), with a credentialed cache. Its
    /// waits are real, but [`track_dep`] records no edge for them, so it
    /// records each dependency as a graph root instead
    /// ([`DepDag::graph_roots`]).
    ///
    /// Set by [`for_build`], inherited by forks, cleared by [`speculative`]:
    /// nothing waits on a candidate that is only inspected. If every candidate
    /// of a `label()` query were marked, each of them would skip the cache.
    ///
    /// [`track_dep`]: RequestState::track_dep
    /// [`for_build`]: RequestState::for_build
    /// [`speculative`]: RequestState::speculative
    speculative_build: bool,
    /// The cache credentials whose closure walk this subtree runs under.
    /// A target a provider's executor builds during the walk is resolved
    /// under the walk's state, so it inherits this and joins those
    /// credentials' closure sets. `None` almost always.
    closure_walks: Option<Arc<[Addr]>>,
    /// The remote cache credential whose first fetch this subtree runs
    /// under. Every event it emits carries it, so a consumer can tell the
    /// fetch's tool builds from the requested work. Inherited by every fork.
    /// `None` almost always.
    fetch: Option<Arc<crate::engine::event::FetchScope>>,
    /// Children this state has already committed to the shared [`DepDag`].
    ///
    /// Resolving one target walks its input list three times: `link` calls
    /// `get_def` per input, `collect_transitive_deps` calls `get_spec` per
    /// input, and `inputs_result_meta` calls `result_addr` per input. All
    /// three run against *this* `RequestState`, so each one offers the engine
    /// the same `parent → input` edge. `DepDag::add_dep` treats the second and
    /// third as no-ops, but only after taking the request-wide `dep_dag` mutex
    /// to look them up. Without this set, a profile of a fully-cached Go corpus
    /// put 10.4% of all CPU in `track_dep`: 91% of that was acquiring the lock,
    /// and under 4% was the work of `add_dep`.
    ///
    /// The set belongs to the `RequestState`, not to the request, so it holds
    /// only this target's own children and is freed with the state. A
    /// request-wide set would duplicate `DepDag::edges` for the whole build.
    ///
    /// Only *successful* edges are recorded. A rejected one must stay
    /// unrecorded, so that an identical later attempt is checked and rejected
    /// again. `add_dep` follows the same rule for `DepDag::edges`.
    tracked: Mutex<FxHashSet<AddrKey>>,
}

/// Sets `flag`, returning `true` to exactly one caller: the one that set it.
///
/// Loads before it swaps. Once the flag is set, every later call is a shared
/// read. An exclusive write would move the cache line between cores on each
/// call, and there is one call per edge, from every worker.
fn once(flag: &std::sync::atomic::AtomicBool) -> bool {
    use std::sync::atomic::Ordering::Relaxed;
    !flag.load(Relaxed) && !flag.swap(true, Relaxed)
}

/// What `--fail-fast` stopped, as the request saw it ([`RequestState::fail_fast_stopped`]).
#[derive(Debug, Default)]
struct FailFastLog {
    /// The executes open now, by formatted addr.
    open: FxHashSet<String>,
    /// `open` when the first failure stopped the request; `None` until then.
    running_at_stop: Option<FxHashSet<String>>,
    /// Every target the stop itself ended, running or still waiting, in end
    /// order. Excludes a target that failed because of a recorded root.
    stopped_roots: indexmap::IndexSet<String>,
}

/// An execute [`RequestState::fail_fast_stopped`] may find running: open
/// until dropped.
pub struct OpenExecute {
    data: Arc<RequestStateData>,
    addr: String,
}

impl std::fmt::Debug for OpenExecute {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        f.debug_struct("OpenExecute")
            .field("addr", &self.addr)
            .finish_non_exhaustive()
    }
}

impl Drop for OpenExecute {
    fn drop(&mut self) {
        self.data.fail_fast_log.lock().open.remove(&self.addr);
    }
}

/// What `--fail-fast` stopped once a target failed.
#[derive(Debug, Clone, Default, PartialEq, Eq)]
pub struct FailFastStopped {
    /// The targets that were running, by formatted addr, sorted.
    pub running: Vec<String>,
    /// How many stopped targets had not started.
    pub queued: usize,
}

/// A [`RequestState`] that does not keep its request alive. A task detached
/// from every frame (a cache credential's closure walk) holds it between its
/// steps. Built by [`RequestState::for_closure_walk`].
///
/// Of the state it was made from, it carries only the request, the walks it
/// runs under and the skipped providers. [`RequestState::for_closure_walk`]
/// says why.
pub(crate) struct WeakRequestState {
    data: Weak<RequestStateData>,
    skip_providers: Arc<HashSet<String>>,
    closure_walks: Option<Arc<[Addr]>>,
}

impl WeakRequestState {
    /// The state, while its request lives; `None` once every frame, and the
    /// request's owner, dropped it. It has no parent, because the holder is no
    /// frame. Apart from what [`WeakRequestState`] carries, it is like a
    /// request's own first state.
    pub(crate) fn upgrade(&self) -> Option<Arc<RequestState>> {
        Some(Arc::new(RequestState {
            data: self.data.upgrade()?,
            skip_providers: Arc::clone(&self.skip_providers),
            crumbs: None,
            speculative: None,
            speculative_build: false,
            closure_walks: self.closure_walks.clone(),
            fetch: None,
            tracked: Mutex::new(FxHashSet::default()),
        }))
    }

    /// The request's shared data, weakly.
    pub(crate) fn data(&self) -> &Weak<RequestStateData> {
        &self.data
    }
}

impl RequestState {
    pub fn request_id(&self) -> &String {
        &self.data.request_id
    }

    pub fn ctoken(&self) -> &StdCancellationToken {
        &self.data.ctoken
    }

    /// Whether the first failure ends the work. Never for what a
    /// [probe](Self::probe) resolves itself, because a probe looks for every
    /// cycle.
    pub fn fail_fast(&self) -> bool {
        self.data.fail_fast
            && (self.head_built() || self.speculative.as_ref().is_none_or(|l| l.rings.is_none()))
    }

    /// Whether this request's query walks trust listed facts.
    pub fn listed_facts_trust(&self) -> crate::engine::listed::ListedFactsTrust {
        self.data.listed_facts_trust
    }

    /// Trailing process-log lines to render in a failure box (see
    /// [`RequestStateData::log_tail_lines`]).
    pub fn log_tail_lines(&self) -> usize {
        self.data.log_tail_lines
    }

    /// The request's in-flight sandbox-cleanup counter. Clone to hand to
    /// `sandbox_cleaner::enqueue`, or to the renderer so it can poll for drain.
    pub fn bg_pending(&self) -> crate::engine::sandbox_cleaner::PendingCounter {
        Arc::clone(&self.data.bg_pending)
    }

    /// The request's count of sandbox removals still holding a `sandbox`
    /// slot, for the teardown whose removal carries one.
    pub(crate) fn sandbox_removals(&self) -> crate::engine::sandbox_cleaner::PendingCounter {
        Arc::clone(&self.data.sandbox_removals)
    }

    /// Record a post-write `cache.history` trim for `addr`, to run once this
    /// request's cache read guards are released. `hashin` is the revision just
    /// written, which the trim will preserve. See [`DeferredTrims`] for why it
    /// cannot run inline.
    ///
    /// A [`hash_only`](RequestStateData::hash_only) request is refused. It drops
    /// *inside* the resolution it is nested in, while that outer request still
    /// holds the addr's read guard, so its trim could never take the lock. Its
    /// `bg_pending` is also a private counter that no drain loop reads. Such a
    /// request cannot build a cacheable target, so this is unreachable, and the
    /// assertion keeps it so.
    pub(crate) fn defer_trim(&self, addr: &Addr, keep: u32, hashin: String) {
        debug_assert!(
            !self.hash_only(),
            "a hash_only request must never write a cacheable revision"
        );
        if self.hash_only() {
            tracing::debug!(%addr, "hash_only request: post-write trim not deferred");
            return;
        }
        self.data.deferred_trims.push(addr, keep, hashin);
    }

    /// Record that this request's write of `(addr, hashin)` left superseded
    /// blobs. They are deleted once the request is gone, after its history
    /// trims. Refused for a hash-only request, like
    /// [`defer_trim`](Self::defer_trim).
    pub(crate) fn defer_superseded(&self, addr: &Addr, hashin: String) {
        if !self.hash_only() {
            self.data.deferred_trims.push_superseded(addr, hashin);
        }
    }

    /// Stop this request recording post-write trims. Used by the `heph gc`
    /// sweep for its phase-1 resolution state: see [`DeferredTrims::suppressed`].
    pub(crate) fn suppress_deferred_trims(&self) {
        self.data
            .deferred_trims
            .suppressed
            .store(true, std::sync::atomic::Ordering::Relaxed);
    }

    /// Widen this request's deferred-trim retry delay. Tests only: see
    /// [`DeferredTrims::retry_delay_nanos`].
    #[cfg(test)]
    pub(crate) fn set_trim_retry_delay(&self, delay: Duration) {
        self.data.deferred_trims.retry_delay_nanos.store(
            delay.as_nanos() as u64,
            std::sync::atomic::Ordering::Relaxed,
        );
    }

    /// True when this request may hash, probe and read but must never take the
    /// exclusive per-addr result lock. See [`RequestStateData::hash_only`].
    pub fn hash_only(&self) -> bool {
        self.data.hash_only
    }

    /// The selector a forced selector run applies to, if one is installed. See
    /// [`Selection`].
    pub(crate) fn selection(&self) -> Option<&Selection> {
        self.data.selection.get()
    }

    /// Install the request's [`Selection`]. The first install wins: a nested
    /// `Engine::result` sharing this request must not re-scope a run that is
    /// already resolving targets under the first one. Refused on a
    /// [`hash_only`](Self::hash_only) request: there the force branch would
    /// re-execute a dependency and rewrite its blobs after dependents have
    /// hashed its first output.
    pub(crate) fn install_selection(&self, selection: Selection) {
        if self.hash_only() {
            return;
        }
        if let Err(ignored) = self.data.selection.set(selection) {
            tracing::debug!(
                kept = %self.selection().map_or_else(String::new, |s| hmodel::htquery::format(&s.matcher)),
                ignored = %hmodel::htquery::format(&ignored.matcher),
                "request already carries a selection; keeping the first"
            );
        }
    }

    /// True when this run verifies the codegen tree instead of writing it
    /// (`--frozen`). See [`RequestStateData::frozen`].
    pub fn frozen(&self) -> bool {
        // Acquire/Release, not Relaxed: the top-level frame stores this before
        // spawning the dependency work that reads it. On a weakly-ordered
        // target (aarch64) a relaxed pair does not order that store against the
        // dependency's load. A dep could then read `false` on a frozen run and
        // write the tree.
        self.data.frozen.load(std::sync::atomic::Ordering::Acquire)
    }

    /// Record the run's `--frozen` mode. Called by the top-level frame only, from
    /// the options the user's command built.
    pub(crate) fn set_frozen(&self, frozen: bool) {
        self.data
            .frozen
            .store(frozen, std::sync::atomic::Ordering::Release);
    }

    /// Records a culprit's full diagnostic. First-writer-wins: if `culprit`
    /// already has an entry (e.g. shared via the memoizer to multiple
    /// waiters, or a broken source file reached through several of its
    /// targets), the existing one is kept. Returns whether this call recorded
    /// it: only that caller announces the failure.
    pub fn record_failure(&self, culprit: impl Into<Culprit>, failure: Arc<TargetFailure>) -> bool {
        // A failure under a remote cache credential's fetch is not the run's
        // until a target of the run fails for it: one source of the
        // credential may fail and the next one work. It is kept apart
        // ([`Self::keep_fetch_failure`]). If no target claims it, the report
        // neither shows nor counts it.
        if self.fetch.is_some() {
            return false;
        }
        match self.data.failures.lock().entry(culprit.into()) {
            indexmap::map::Entry::Occupied(_) => false,
            indexmap::map::Entry::Vacant(v) => {
                v.insert(failure);
                true
            }
        }
    }

    /// Keep `failure`, met under a remote cache credential's fetch, for the
    /// target of the run that fails for it.
    pub(crate) fn keep_fetch_failure(&self, culprit: Culprit, failure: FetchFailure) {
        self.data
            .fetch_failures
            .lock()
            .entry(culprit)
            .or_insert(failure);
    }

    /// `culprit` failed for an upload, which fails no target. Returns the target
    /// it failed under (itself, unless it is a source file) and its slot's
    /// write, for the one caller that says so in the log. `None` when the log
    /// said it already, or when it is a failure of the run.
    pub(crate) fn say_fetch_failure(
        &self,
        culprit: &Culprit,
    ) -> Option<(Addr, Option<crate::engine::failure_slot::ClaimWrite>)> {
        let mut kept = self.data.fetch_failures.lock();
        let failure = kept.get_mut(culprit)?;
        (!std::mem::replace(&mut failure.said, true))
            .then(|| (failure.failure.addr.clone(), failure.claim.take()))
    }

    /// Record `culprit`'s kept failure as the run's own. Its caller announces
    /// what is returned. `None` when there is nothing to record: no fetch met
    /// it, another target recorded it, or this subtree is itself a fetch's.
    pub(crate) fn take_fetch_failure(&self, culprit: &Culprit) -> Option<FetchFailure> {
        if self.fetch.is_some() {
            return None;
        }
        // The lock is held until the failure is recorded, so a target that finds
        // nothing kept finds it recorded.
        let mut kept = self.data.fetch_failures.lock();
        let failure = kept.remove(culprit)?;
        self.record_failure(culprit.clone(), Arc::clone(&failure.failure))
            .then_some(failure)
    }

    /// Scrub `values` out of `addr`'s recorded failure, and out of any
    /// failure reached through it. A value under
    /// [`REDACT_MIN_LEN`](hplugin::driver::REDACT_MIN_LEN) is never scrubbed
    /// (it would corrupt ordinary text), so it is not kept. With no values to
    /// keep, `addr` gets no entry.
    pub(crate) fn add_scrub(&self, addr: &Addr, values: impl IntoIterator<Item = String>) {
        let mut values = values
            .into_iter()
            .filter(|v| v.len() >= hplugin::driver::REDACT_MIN_LEN)
            .peekable();
        if values.peek().is_none() {
            return;
        }
        let mut scrubs = self.data.scrubs.lock();
        if scrubs
            .by_addr
            .entry(addr.clone())
            .or_default()
            .add_new(values)
        {
            scrubs.all = None;
        }
    }

    /// [`Self::add_scrub`] for values that no refresh takes out
    /// ([`Self::rotate_scrub`]): one can be material too, as a bearer token is.
    pub(crate) fn pin_scrub(&self, addr: &Addr, values: &[&str]) {
        self.data
            .scrubs
            .lock()
            .history
            .entry(addr.clone())
            .or_default()
            .pin(values.iter().copied());
        self.add_scrub(addr, values.iter().map(|v| (*v).to_owned()));
    }

    /// Scrub `new`, the material that replaced `held` mid-run for the
    /// credential resolved under `key`, out of `addr`'s recorded failure as
    /// [`Self::add_scrub`] does. Stop scrubbing the values of that
    /// credential's material that is [`KEPT_MATERIALS`] refreshes old.
    /// `held` counts as kept from the first refresh on, so the value
    /// registered when the credential was acquired is dropped in its turn.
    ///
    /// [`KEPT_MATERIALS`]: hdriver_support::redact::KEPT_MATERIALS
    pub(crate) fn rotate_scrub<'a>(
        &self,
        addr: &Addr,
        key: &str,
        held: impl IntoIterator<Item = &'a str>,
        new: impl IntoIterator<Item = &'a str>,
    ) {
        let mut scrubs = self.data.scrubs.lock();
        let scrubs = &mut *scrubs;
        let history = match scrubs.history.get_mut(addr) {
            Some(h) => h,
            None => scrubs.history.entry(addr.clone()).or_default(),
        };
        let rotated = history.rotate(key, held, new);
        if rotated.is_empty() {
            return;
        }
        scrubs
            .by_addr
            .entry(addr.clone())
            .or_default()
            .rotate(&rotated.added, &rotated.removed);
        scrubs.all = None;
    }

    /// How many values `addr`'s failure is scrubbed of.
    #[cfg(test)]
    pub(crate) fn scrub_count(&self, addr: &Addr) -> usize {
        self.data
            .scrubs
            .lock()
            .by_addr
            .get(addr)
            .map_or(0, |s| s.len())
    }

    /// Every value `addrs` were handed to scrub, together. It scrubs a failure
    /// recorded against one of them and entered through another. Empty when
    /// none has any.
    pub(crate) fn scrub_for(&self, addrs: &[&Addr]) -> crate::engine::failure_record::Scrub {
        let guard = self.data.scrubs.lock();
        let scrubs = &guard.by_addr;
        let mut out = crate::engine::failure_record::Scrub::default();
        if scrubs.is_empty() {
            return out;
        }
        let mut seen: Vec<&Addr> = Vec::with_capacity(addrs.len());
        for addr in addrs {
            if seen.contains(addr) {
                continue;
            }
            seen.push(addr);
            if let Some(s) = scrubs.get(*addr) {
                out.extend_from(s);
            }
        }
        out
    }

    /// Wrap `e`, a failure resolving `dep`, which `declarer` declared in
    /// `declared` ([`MissingDep::wrap_or`](hplugin::error::MissingDep::wrap_or)).
    /// When `e` is `dep`'s not-found, it gets a
    /// [`MissingDep`](hplugin::error::MissingDep) located at that option
    /// ([`decl_field_loc`](Self::decl_field_loc) of [`DeclaredIn::field`]),
    /// which names the option as `origin_id` reads. Otherwise `otherwise`
    /// wraps it.
    ///
    /// Every `MissingDep` site locates the declaration through this, so none
    /// can look it up in an index it never loaded.
    ///
    /// [`DeclaredIn::field`]: crate::engine::expand::DeclaredIn::field
    pub(crate) async fn missing_dep_or(
        self: &Arc<Self>,
        e: anyhow::Error,
        dep: &Addr,
        declarer: &Addr,
        declared: crate::engine::expand::DeclaredIn,
        option: impl FnOnce() -> Option<&'static str>,
        otherwise: impl FnOnce(anyhow::Error) -> anyhow::Error,
    ) -> anyhow::Error {
        use hplugin::error::MissingDep;
        if !MissingDep::names(&e, dep) {
            return otherwise(e);
        }
        let at = self.decl_field_loc(declarer, declared.field()).await;
        MissingDep::wrap_or(e, dep, declarer, option, |_| at, otherwise)
    }

    /// Where `addr` declared option `field`, for a diagnostic about it: the
    /// span its provider's [`SourceIndex`](hplugin::provider::SourceIndex)
    /// finds in the declaring call, else that call's start (its spec's
    /// [`SpecSource`](hplugin::provider::SpecSource)). A `field` of `None` is
    /// the call. The location is marked changed when the index finds that the
    /// file does not hold the call as evaluated. Error path only: it loads the
    /// file's index first ([`load_source_index`](Self::load_source_index)).
    ///
    /// Never resolves anything: a spec not yet resolved, resolved with an
    /// error, or whose provider reported no source has no location here.
    pub(crate) async fn decl_field_loc(
        &self,
        addr: &Addr,
        field: Option<&str>,
    ) -> Option<hplugin::provider::DeclAt> {
        self.load_source_index(addr).await;
        self.loaded_decl_field_loc(addr, field)
    }

    /// [`decl_field_loc`](Self::decl_field_loc) without the load, for a
    /// caller that cannot await. It never asks the provider. When the request
    /// did not load the file's index, the location is the call. Its one reader
    /// is the record of a failure that `get_def` raised after loading the index
    /// (a refused parse, an unknown driver).
    pub(crate) fn loaded_decl_field_loc(
        &self,
        addr: &Addr,
        field: Option<&str>,
    ) -> Option<hplugin::provider::DeclAt> {
        let spec = self.resolved_spec(addr)?;
        let source = spec.spec.source.as_ref()?;
        let located = self
            .source_index(&spec.provider, source.file_arc())
            .map_or(hplugin::provider::Located::Call, |index| {
                index.locate(source, field)
            });
        Some(hplugin::provider::DeclAt::new(source, located))
    }

    /// `provider`'s index of `file`, when [`load_source_index`]
    /// (Self::load_source_index) loaded it.
    fn source_index(
        &self,
        provider: &str,
        file: &Arc<str>,
    ) -> Option<Arc<dyn hplugin::provider::SourceIndex>> {
        let indexes = self.data.source_indexes.lock();
        indexes
            .get(&(provider.to_owned(), Arc::clone(file)))?
            .get()
            .cloned()
            .flatten()
    }

    /// Load the source index of the file `addr` was declared in, for a
    /// diagnostic about one of its options ([`decl_field_loc`]
    /// (Self::decl_field_loc)) that the caller is about to build. Error
    /// path only.
    ///
    /// The provider is asked at most once per file per request, on the
    /// blocking pool, because it may read and parse the file. Concurrent
    /// diagnostics on one file wait for that one call, and different files load
    /// in parallel. Like `decl_field_loc`, it never resolves anything.
    pub(crate) async fn load_source_index(&self, addr: &Addr) {
        let Some(spec) = self.resolved_spec(addr) else {
            return;
        };
        let Some(source) = spec.spec.source.as_ref() else {
            return;
        };
        let cell = Arc::clone(
            self.data
                .source_indexes
                .lock()
                .entry((spec.provider.clone(), Arc::clone(source.file_arc())))
                .or_default(),
        );
        cell.get_or_init(|| async {
            let provider = Arc::clone(
                self.data
                    .engine
                    .upgrade()?
                    .providers_by_name
                    .get(&spec.provider)?,
            );
            self.data.source_index_loads.fetch_add(1, Ordering::Relaxed);
            let file = Arc::clone(source.file_arc());
            hcore::blocking::run(move || provider.provider.source_index(&file)).await
        })
        .await;
    }

    /// `pkg`'s cell in [`RequestStateData::not_found_listings`], created
    /// empty on first use. The map's lock is held only to get or insert it.
    pub(crate) fn not_found_cell(&self, pkg: &PkgBuf) -> crate::engine::not_found::ListingCell {
        Arc::clone(
            self.data
                .not_found_listings
                .lock()
                .entry(pkg.clone())
                .or_default(),
        )
    }

    /// `pkg`'s listing, when [`Engine::load_not_found`] loaded it this
    /// request: `Some(None)` for a listing that failed. Never lists.
    pub(crate) fn not_found_listing(&self, pkg: &PkgBuf) -> Option<Option<Arc<[String]>>> {
        self.data.not_found_listings.lock().get(pkg)?.get().cloned()
    }

    /// How many source indexes providers were asked for this request
    /// ([`decl_field_loc`](Self::decl_field_loc)): at most one per file.
    pub fn source_index_loads(&self) -> usize {
        self.data.source_index_loads.load(Ordering::Relaxed)
    }

    /// `addr`'s spec, when this request already resolved it. Never
    /// resolves anything.
    pub(crate) fn resolved_spec(&self, addr: &Addr) -> Option<Arc<EngineTargetSpec>> {
        self.data.mem_spec.peek(&AddrKey(addr.clone()))?.ok()
    }

    /// Clear `addr`'s failure slot, and the source file slots its resolved
    /// spec says evaluated again (`FailureSlots::clear`).
    pub(crate) async fn clear_failure(
        &self,
        slots: &crate::engine::failure_slot::FailureSlots,
        addr: &Addr,
    ) {
        slots.clear(addr, || self.resolved_spec(addr)).await;
    }

    /// Drains and returns all recorded failures in insertion order, leaving the
    /// registry empty. Called once at the end of execution to render. Each
    /// failure's [`path`](TargetFailure::path) is read from the graph at this
    /// call ([`with_final_paths`](Self::with_final_paths)).
    pub fn take_failures(&self) -> Vec<Arc<TargetFailure>> {
        let failures = std::mem::take(&mut *self.data.failures.lock())
            .into_values()
            .collect();
        self.with_final_paths(failures)
    }

    /// Every recorded failure, in insertion order, leaving the registry as
    /// it is. `run --json` reads them at request end, before `finalize`
    /// takes them. Paths as [`take_failures`](Self::take_failures) gives them.
    pub fn failures(&self) -> Vec<Arc<TargetFailure>> {
        let failures = self.data.failures.lock().values().cloned().collect();
        self.with_final_paths(failures)
    }

    /// [`failures`](Self::failures) without the path pass: each failure's
    /// [`path`](TargetFailure::path) is the one read when it was recorded.
    /// For a reader that never looks at the paths, such as the culprits
    /// handed to [`skipped_report`](Self::skipped_report), which walks the
    /// graph itself.
    pub fn failures_unpathed(&self) -> Vec<Arc<TargetFailure>> {
        self.data.failures.lock().values().cloned().collect()
    }

    /// `failures`, each [`path`](TargetFailure::path) recomputed on the
    /// current graph. The path recorded with a failure depends on what had
    /// resolved by then, because the scheduler was still adding edges. At
    /// request end the graph is complete, and the shortest path is the same on
    /// every run. A failure whose path did not change keeps its `Arc`.
    ///
    /// Call it with the failures lock released: that lock and `dep_dag` are
    /// never held together. It makes one pass over the graph for all of them
    /// ([`DepDag::culprit_paths`]), counted by
    /// [`path_passes`](Self::path_passes). A walk per failure would cost
    /// failures × ancestors under the lock.
    fn with_final_paths(&self, failures: Vec<Arc<TargetFailure>>) -> Vec<Arc<TargetFailure>> {
        if failures.is_empty() {
            return failures;
        }
        self.data.path_passes.fetch_add(1, Ordering::Relaxed);
        let paths = self
            .data
            .dep_dag
            .lock()
            .culprit_paths(failures.iter().map(|f| &f.addr));
        failures
            .into_iter()
            .zip(paths)
            .map(|(f, path)| {
                // Like the path, what it took down is complete only at request
                // end.
                let took_down = Some(self.took_down(&f.addr.format()))
                    .filter(|t| t.total > 0)
                    .map(|t| hcore::events::TookDownData {
                        named: t.named,
                        total: u64::try_from(t.total).unwrap_or(u64::MAX),
                    });
                if f.path == path && f.record.took_down == took_down {
                    f
                } else {
                    // The record has the same path as its failure.
                    let mut record = f.record.as_ref().clone();
                    record.path = path.iter().map(Addr::format).collect();
                    record.took_down = took_down;
                    Arc::new(
                        f.as_ref()
                            .clone()
                            .with_path(path)
                            .with_record(Arc::new(record)),
                    )
                }
            })
            .collect()
    }

    /// [`take_failures`](Self::take_failures), each failure saying whether
    /// the engine can open its log ([`TargetFailure::log_readable`]). That
    /// asks the log API over local sources and never fetches. The log of a
    /// remote hit counts as readable, because `heph log` fetches it.
    ///
    /// The report and the CI box use the answer to decide whether to print
    /// `heph log <addr>`, so they print it exactly when `heph log` would find
    /// a log. When the engine is gone, the failures are returned without an
    /// answer.
    pub async fn take_failures_with_logs(&self) -> Vec<Arc<TargetFailure>> {
        self.take_failures_with_logs_where(|_| true).await
    }

    /// [`take_failures_with_logs`](Self::take_failures_with_logs), asking
    /// only for the failures `wanted` picks. The rest are returned without an
    /// answer. The end of a CI run asks only for the failures it is about to
    /// print: those already printed had the answer when they failed.
    pub async fn take_failures_with_logs_where(
        &self,
        wanted: impl Fn(&TargetFailure) -> bool,
    ) -> Vec<Arc<TargetFailure>> {
        use futures::StreamExt as _;
        let failures = self.take_failures();
        let Some(engine) = self.data.engine.upgrade() else {
            return failures;
        };
        futures::stream::iter(failures)
            .map(|f| {
                let (engine, wanted) = (&engine, &wanted);
                async move {
                    // A run that wrote nothing has no log to point at, so do
                    // not ask for one.
                    if !wanted(&f) || f.wrote_nothing {
                        return f;
                    }
                    let readable = engine.log_readable(&f.addr).await;
                    // The record gets the answer too, because the box reads only
                    // the record.
                    let mut record = f.record.as_ref().clone();
                    record.left_behind.get_or_insert_default().log_readable = Some(readable);
                    Arc::new(
                        f.as_ref()
                            .clone()
                            .with_log_readable(readable)
                            .with_record(Arc::new(record)),
                    )
                }
            })
            .buffered(crate::engine::fanout::discovery_concurrency())
            .collect()
            .await
    }

    /// Non-draining lookup of a single recorded failure by addr. Used by the
    /// outermost `result_addr` frame to give its direct caller the full
    /// root-cause diagnostic in place of the `UpstreamFailed` marker.
    pub fn get_failure(&self, addr: &Addr) -> Option<Arc<TargetFailure>> {
        self.get_culprit_failure(&Culprit::Target(addr.clone()))
    }

    /// [`get_failure`](Self::get_failure) for any culprit, a file included.
    pub fn get_culprit_failure(&self, culprit: &Culprit) -> Option<Arc<TargetFailure>> {
        self.data.failures.lock().get(culprit).cloned()
    }

    /// Record `addr` as one this request asked for: where a failure's
    /// [`culprit_path`](Self::culprit_path) starts. Called for each matched
    /// target of the top-level selection, and for the one address of a
    /// single-target run.
    pub fn mark_requested(&self, addr: &Addr) {
        self.data.dep_dag.lock().mark_requested(addr);
    }

    /// The shortest path from a requested target to `addr` (a culprit, or
    /// the address that led into a broken file), inclusive; see
    /// [`DepDag::culprit_path`]. Takes only the `dep_dag` lock, never under
    /// the failures lock.
    pub fn culprit_path(&self, addr: &Addr) -> Vec<Addr> {
        self.data.dep_dag.lock().culprit_path(addr)
    }

    /// [`culprit_path`](Self::culprit_path), formatted: an event's `path`.
    pub fn culprit_path_strings(&self, addr: &Addr) -> Vec<String> {
        self.data.dep_dag.lock().culprit_path_strings(addr)
    }

    /// The request-end pass over `failures` (what the run recorded, e.g.
    /// from [`take_failures`](Self::take_failures)). For each of `skipped`, it
    /// finds the nearest culprit, the path to it and the count of other
    /// culprits reached: see [`DepDag::skipped_report`]. Run it once, after the
    /// scheduler stopped adding edges. [`report_passes`](Self::report_passes)
    /// counts the calls.
    pub fn skipped_report<'a>(
        &self,
        failures: impl IntoIterator<Item = &'a TargetFailure>,
        skipped: impl IntoIterator<Item = &'a Addr>,
    ) -> SkippedReport {
        self.data.report_passes.fetch_add(1, Ordering::Relaxed);
        self.data.dep_dag.lock().skipped_report(
            failures.into_iter().map(|f| (f.culprit(), &f.addr)),
            skipped,
        )
    }

    /// How many request-end passes this request ran.
    pub fn report_passes(&self) -> usize {
        self.data.report_passes.load(Ordering::Relaxed)
    }

    /// How many request-end path passes this request ran: one per
    /// [`take_failures`](Self::take_failures) or
    /// [`failures`](Self::failures) that had failures to hand out.
    pub fn path_passes(&self) -> usize {
        self.data.path_passes.load(Ordering::Relaxed)
    }

    /// Commit `from → to` to the request's graph as a real resolution would.
    /// For tests that build a large graph without running it.
    #[cfg(any(test, feature = "test-support"))]
    pub fn add_dep_for_test(&self, from: &Addr, to: &Addr) -> Result<(), CycleError> {
        self.data.dep_dag.lock().add_dep(from, to)
    }

    /// Whether the request's graph holds the edge `from → to`.
    #[cfg(any(test, feature = "test-support"))]
    pub fn has_edge_for_test(&self, from: &Addr, to: &Addr) -> bool {
        let dag = self.data.dep_dag.lock();
        match (dag.index(from), dag.index(to)) {
            (Some(f), Some(t)) => dag.edges.contains(&edge_key(f, t)),
            _ => false,
        }
    }

    /// Note that `addr` failed only because `root` did. Bounded per root: the
    /// first [`TookDown::NAMED`] addrs and a count, so a root that takes
    /// down thousands costs no more than one that takes down a few.
    pub fn record_took_down(&self, root: &str, addr: &str) {
        let mut map = self.data.took_down.lock();
        let entry = map.entry(root.to_owned()).or_default();
        entry.total = entry.total.saturating_add(1);
        if entry.named.len() < TookDown::NAMED {
            entry.named.push(addr.to_owned());
        }
    }

    /// What `root` took down, as [`record_took_down`](Self::record_took_down)
    /// noted it; empty when it took down nothing.
    pub fn took_down(&self, root: &str) -> TookDown {
        self.data
            .took_down
            .lock()
            .get(root)
            .cloned()
            .unwrap_or_default()
    }

    /// Whether `addr`'s failing end, described by `d`, is a stop rather than
    /// a failure, and remember it if so. Decided once per end, here, so the
    /// event, the line and the report agree.
    ///
    /// A root is a stop when a [`CancelledError`](hplugin::error::CancelledError)
    /// is on its chain. Otherwise `execute` decided, once, before filling a
    /// failure slot. A run it kept ([`ErrorDetail::kept`]) failed, even if the
    /// token is cancelled: fail-fast may cancel it between that decision and
    /// this end. An error that never reached that decision gets the rule that
    /// `execute` applies: it is a stop when the request's token is cancelled
    /// and the run did not time out. A driver may report a stop as a bare
    /// `cancelled` of its own.
    ///
    /// [`ErrorDetail::kept`]: crate::engine::event::ErrorDetail::kept
    ///
    /// A target that failed only because a dependency did is a stop when that
    /// root was one. If the root failed before the stop, its dependents are
    /// failures too. A root's end always precedes its dependents' (they end
    /// on its result), so the set is filled before they ask.
    pub fn end_is_cancelled(&self, addr: &str, d: &crate::engine::event::ErrorDetail) -> bool {
        let mut set = self.data.cancelled.lock();
        // A stop on its own chain, whether or not it names the target it
        // waited for.
        let own = d.cancelled || d.upstream_of.is_none();
        let cancelled = d.cancelled
            || match &d.upstream_of {
                Some(root) => set.contains(root),
                None => !d.kept && self.ctoken().is_cancelled() && d.timed_out.is_none(),
            };
        if cancelled {
            set.insert(addr.to_owned());
        }
        drop(set);
        if cancelled && own && self.fail_fast() {
            self.data
                .fail_fast_log
                .lock()
                .stopped_roots
                .insert(addr.to_owned());
        }
        cancelled
    }

    /// Whether `addr`'s failure was a stop ([`end_is_cancelled`](Self::end_is_cancelled)).
    pub fn was_cancelled(&self, addr: &str) -> bool {
        self.data.cancelled.lock().contains(addr)
    }

    /// Stop the request because a target failed under `--fail-fast`: note
    /// which executes were running (the report's `(was running)` lines),
    /// then cancel the token, which signals them.
    pub fn stop_for_fail_fast(&self) {
        {
            let mut log = self.data.fail_fast_log.lock();
            if log.running_at_stop.is_none() {
                log.running_at_stop = Some(log.open.clone());
            }
        }
        self.ctoken().cancel();
    }

    /// Mark `addr`'s execute as open until the guard drops, so that
    /// [`stop_for_fail_fast`](Self::stop_for_fail_fast) finds it running.
    /// `None`, at no cost, without `--fail-fast`.
    pub fn open_execute(&self, addr: &str) -> Option<OpenExecute> {
        if !self.fail_fast() {
            return None;
        }
        self.data.fail_fast_log.lock().open.insert(addr.to_owned());
        Some(OpenExecute {
            data: Arc::clone(&self.data),
            addr: addr.to_owned(),
        })
    }

    /// What `--fail-fast` stopped once a target failed: the targets that were
    /// running, sorted, and how many never started.
    /// `None` when fail-fast stopped nothing (no failure, or no fail-fast).
    pub fn fail_fast_stopped(&self) -> Option<FailFastStopped> {
        let log = self.data.fail_fast_log.lock();
        let at_stop = log.running_at_stop.as_ref()?;
        let (mut running, queued): (Vec<&String>, Vec<&String>) =
            log.stopped_roots.iter().partition(|a| at_stop.contains(*a));
        if running.is_empty() && queued.is_empty() {
            return None;
        }
        running.sort_unstable();
        Some(FailFastStopped {
            running: running.into_iter().cloned().collect(),
            queued: queued.len(),
        })
    }

    /// heph's home, while the engine is alive. Sandboxes live under it. No
    /// screen or report shows this path.
    pub fn heph_home(&self) -> Option<std::path::PathBuf> {
        self.data.engine.upgrade().map(|e| e.home.to_path_buf())
    }

    /// The workspace root, while the engine is alive. The messages of a report
    /// name paths relative to it.
    pub fn workspace_root(&self) -> Option<std::path::PathBuf> {
        self.data.engine.upgrade().map(|e| e.root().to_path_buf())
    }

    /// The first recorded failure in insertion order, if any. A command falls
    /// back to it when the root that the error marker names was not recorded
    /// itself. For example, a link-time resolution error that aggregates causes
    /// has them recorded against the individual deps.
    pub fn first_failure(&self) -> Option<Arc<TargetFailure>> {
        self.data
            .failures
            .lock()
            .first()
            .map(|(_, v)| Arc::clone(v))
    }

    /// Stamp the server timestamp on `kind` and emit it on the event stream, if any.
    pub fn emit(&self, kind: crate::engine::event::BuildEventKind) {
        // Nobody listens: do not build the event. This is the common case for
        // non-`run` commands, which have no renderer and no hooks. Usage
        // telemetry is a registered hook too (the built-in `TelemetryHook`, set
        // up in `bootstrap` when enabled), so an opt-out leaves `hooks` empty
        // and pays nothing.
        if self.data.events.is_none() && self.data.hooks.is_empty() {
            return;
        }
        let event = crate::engine::event::BuildEvent {
            at_unix_ms: crate::engine::event::now_unix_ms(),
            kind,
            fetch: self.fetch_scope(),
        };
        self.data.dispatch(event);
    }

    /// Whether anything receives this request's events: a stream or a hook.
    /// Event data that costs something to build is built only when it does.
    pub fn has_listeners(&self) -> bool {
        self.data.events.is_some() || !self.data.hooks.is_empty()
    }

    /// Start this request's `PoolUsage` sampler, once, on its first admission.
    /// Call it before the acquire, so that the admission is the first change it
    /// sends. A request that nobody listens to starts none.
    pub(crate) fn sample_pool(&self, pool: &Arc<crate::engine::resource_pool::ResourcePool>) {
        if self.data.pool_sampler.get().is_some() || !self.has_listeners() {
            return;
        }
        let mut started = false;
        let sampler = self.data.pool_sampler.get_or_init(|| {
            started = true;
            PoolSampler::new(Arc::clone(pool))
        });
        if !started {
            return;
        }
        // Weak: the ticks must not keep the request alive, or its stream
        // would never end.
        let data = Arc::downgrade(&self.data);
        sampler.spawn(move |sampler| {
            let Some(data) = data.upgrade() else {
                return std::ops::ControlFlow::Break(());
            };
            for kind in sampler.sample() {
                data.dispatch(crate::engine::event::BuildEvent {
                    fetch: None,
                    at_unix_ms: crate::engine::event::now_unix_ms(),
                    kind,
                });
            }
            std::ops::ControlFlow::Continue(())
        });
    }

    /// The shared request data, for a consumer that must dispatch an event when
    /// it cannot borrow `self`. The end-of-scope drop guard of
    /// [`emit_scope`](crate::engine::event::emit_scope) is one: it runs after the
    /// scoped future, which borrowed the `RequestState`, was dropped.
    pub(crate) fn data(&self) -> Arc<RequestStateData> {
        Arc::clone(&self.data)
    }

    /// Emit the `RequestConfig` announcement at most once per request. Safe to
    /// call from every top-level entry point (`result`, `result_addr`): only the
    /// first call emits, so dep recursion never announces again.
    ///
    /// `count` is the cpu capacity in CPUs. `pools` returns every pool's
    /// capacity (`None`: unbounded) and unit. Only the call that announces
    /// calls it.
    pub fn announce_request_config(
        &self,
        count: usize,
        scratch_disabled: bool,
        pools: impl FnOnce() -> PoolAnnouncement,
    ) {
        if once(&self.data.workers_announced) {
            let pools = pools();
            self.emit(crate::engine::event::BuildEventKind::RequestConfig {
                max_workers: count,
                fail_fast: self.data.fail_fast,
                scratch_disabled,
                resources: pools.capacities,
                units: pools.units,
            });
        }
    }

    /// Claims ownership of the `Matched` stream for the calling `result`
    /// invocation. Returns `true` exactly once per request, for the first,
    /// top-level call. Every later call gets `false` and must not emit
    /// `Matched`. That includes the inner `result`s that share this request's
    /// data.
    pub fn claim_matched_stream(&self) -> bool {
        once(&self.data.matched_announced)
    }

    /// The target `--shell=ADDR` named, if any. `None` for bare `--shell`:
    /// `Engine::result` and the transparent-group gate enforce its
    /// single-target rule. Fixed at construction
    /// ([`Engine::new_state_with_shell`]).
    pub fn shell_target(&self) -> Option<&ShellTarget> {
        self.data.shell.as_ref()
    }

    /// Say that the front end binds params with `--param`. `heph run` calls this
    /// before it resolves anything.
    ///
    /// The params of a target can refuse an address that this request asked for
    /// itself: a family left unbound, or an undeclared arg. The record of that
    /// failure then gets a `heph run --param` hint. Every other reader gets the
    /// address form ([`FamilyUnbound::hints`], [`ParamError::hints`]). Only the
    /// words of the hint change; nothing resolves differently.
    ///
    /// [`FamilyUnbound::hints`]: hplugin::error::FamilyUnbound::hints
    /// [`ParamError::hints`]: crate::engine::params::ParamError::hints
    pub fn offer_run_param(&self) {
        self.data
            .run_param
            .store(true, std::sync::atomic::Ordering::Relaxed);
    }

    /// See [`offer_run_param`](Self::offer_run_param).
    pub(crate) fn run_param(&self) -> bool {
        self.data
            .run_param
            .load(std::sync::atomic::Ordering::Relaxed)
    }

    /// Hands a cloned sender to `emit_scope`'s drop-guard.
    pub(crate) fn events_sender(&self) -> Option<crate::engine::event::EventSender> {
        self.data.events.clone()
    }

    /// The target that triggered this invocation, used for cycle detection in
    /// `result_addr`: the head of the breadcrumb chain.
    pub fn parent(&self) -> Option<&Addr> {
        self.crumbs.as_deref().map(|c| &c.addr)
    }

    /// Returns a child RequestState sharing the same data but with a new parent.
    pub fn with_parent(&self, parent: Addr) -> Arc<RequestState> {
        self.child(parent, self.speculative_build, self.head_built())
    }

    /// How many looks this state is under.
    fn looks(&self) -> u32 {
        self.speculative.as_ref().map_or(0, |look| look.depth)
    }

    /// Whether the query of a target made the innermost look this state is
    /// under. Such a query reports what it leaves out. The walk of a selection
    /// makes its looks for no target, so they do not count.
    pub(crate) fn under_a_targets_look(&self) -> bool {
        let looks = self.looks();
        std::iter::successors(self.crumbs.as_deref(), |c| c.parent.as_deref())
            .any(|c| c.looks < looks)
    }

    /// Hold back the end event of `addr`, which started, and then failed for a
    /// look only or was dropped before it was done. A consumer reads the first
    /// end of a target as its outcome. So it gets none until `addr` is built
    /// again, by a scope that [takes this one over](Self::take_over_withheld).
    ///
    /// If no scope does, the end of the request closes it, whether the request
    /// ran to its end or was stopped. That end is no success, because nothing
    /// was made, and no failure, because no target failed from it. So it is
    /// `cancelled`. It is `duplicate` as well, because the CI report counts an
    /// end that is only `cancelled` as a failure.
    pub(crate) fn withhold_end(&self, addr: Addr) {
        let withheld = (addr, self.fetch_scope());
        self.data.withheld_ends.lock().push(withheld);
    }

    /// Whether a scope of `addr` that starts now continues a
    /// [withheld](Self::withhold_end) one. The start event of that one is sent
    /// already, and the end of the new scope closes it.
    pub(crate) fn take_over_withheld(&self, addr: &Addr) -> bool {
        let mut withheld = self.data.withheld_ends.lock();
        // An end carries the same fetch as its start.
        let fetch = self.fetch.as_deref();
        let at = withheld
            .iter()
            .position(|(a, f)| a == addr && f.as_ref() == fetch);
        at.map(|at| withheld.swap_remove(at)).is_some()
    }

    /// [`Crumb::built`] of what is resolved right now, under the innermost look.
    fn head_built(&self) -> bool {
        let looks = self.looks();
        self.crumbs
            .as_ref()
            .is_some_and(|c| c.looks == looks && c.built)
    }

    /// [`with_parent`](Self::with_parent) for a target being built, not only
    /// resolved. `credentialed` says that a remote cache names a credential. A
    /// build under a speculative state then records what it waits on (see
    /// `speculative_build`).
    pub(crate) fn for_build(&self, target: Addr, credentialed: bool) -> Arc<RequestState> {
        self.child(
            target,
            self.speculative_build || (self.speculative.is_some() && credentialed),
            true,
        )
    }

    fn child(&self, parent: Addr, speculative_build: bool, built: bool) -> Arc<RequestState> {
        let crumbs = Some(Arc::new(Crumb {
            addr: parent,
            parent: self.crumbs.clone(),
            looks: self.looks(),
            built,
        }));
        Arc::new(RequestState {
            data: Arc::clone(&self.data),
            skip_providers: Arc::clone(&self.skip_providers),
            crumbs,
            speculative: self.speculative.clone(),
            speculative_build,
            closure_walks: self.closure_walks.clone(),
            fetch: self.fetch.clone(),
            tracked: Mutex::new(FxHashSet::default()),
        })
    }

    /// The same state, with its events scoped to `credential`'s first fetch as a
    /// remote cache credential. The events of what the fetch resolves (its
    /// tools) carry the scope as
    /// [`BuildEvent::fetch`](crate::engine::event::BuildEvent).
    pub(crate) fn for_cache_fetch(&self, credential: &Addr) -> Arc<RequestState> {
        Arc::new(RequestState {
            data: Arc::clone(&self.data),
            skip_providers: Arc::clone(&self.skip_providers),
            crumbs: self.crumbs.clone(),
            speculative: self.speculative.clone(),
            speculative_build: self.speculative_build,
            closure_walks: self.closure_walks.clone(),
            fetch: Some(Arc::new(crate::engine::event::FetchScope {
                credential: credential.format(),
            })),
            tracked: Mutex::new(FxHashSet::default()),
        })
    }

    /// The remote cache credential fetch this subtree runs under, if any. Its
    /// events carry it as [`BuildEvent::fetch`](crate::engine::event::BuildEvent).
    pub(crate) fn fetch_scope(&self) -> Option<crate::engine::event::FetchScope> {
        self.fetch.as_deref().cloned()
    }

    /// A state for the walk of a cache credential's closure.
    ///
    /// It has no parent, so the walk's `get_spec`/`get_def` record no edge from
    /// the target that started it. It is marked with `credential`, so a target
    /// that a provider's executor builds under the walk joins its closure set.
    /// The speculative mode and the fetch scope belong to the target that
    /// started the walk, and the closure set belongs to the request. So those
    /// two are not carried over.
    ///
    /// The skipped providers are carried over, because the specs the walk
    /// resolves are shared with the request. Take a walk that starts inside a
    /// provider's nested build and does not skip that provider. It would
    /// resolve the provider's targets through a query, join a `get` in flight
    /// that waits for that same build, and hang. The cost is a shorter dep
    /// list: a query target that such a walk resolves first has, for the whole
    /// request, no targets of the skipped provider. The same happens when the
    /// nested build resolves it first.
    ///
    /// Weak, because the walk is a task detached from every frame, and must not
    /// keep the request alive between its steps. Each step upgrades it.
    pub(crate) fn for_closure_walk(&self, credential: &Addr) -> WeakRequestState {
        let walks: Arc<[Addr]> = match &self.closure_walks {
            None => Arc::from([credential.clone()]),
            Some(w) => w.iter().chain([credential]).cloned().collect(),
        };
        WeakRequestState {
            data: Arc::downgrade(&self.data),
            skip_providers: Arc::clone(&self.skip_providers),
            closure_walks: Some(walks),
        }
    }

    /// Whether this subtree runs under `credential`'s closure walk.
    pub(crate) fn under_closure_walk(&self, credential: &Addr) -> bool {
        self.closure_walks
            .as_deref()
            .is_some_and(|w| w.contains(credential))
    }

    /// Returns a child RequestState with the given provider name added to skip_providers.
    pub fn with_skip_provider(&self, name: &str) -> Arc<RequestState> {
        let mut set = (*self.skip_providers).clone();
        set.insert(name.to_string());
        Arc::new(RequestState {
            data: Arc::clone(&self.data),
            skip_providers: Arc::new(set),
            crumbs: self.crumbs.clone(),
            speculative: self.speculative.clone(),
            speculative_build: self.speculative_build,
            closure_walks: self.closure_walks.clone(),
            fetch: self.fetch.clone(),
            tracked: Mutex::new(FxHashSet::default()),
        })
    }

    /// Forks this state into a *speculative* inspection subtree. It has the same
    /// ancestors and parent, but resolutions under it check the breadcrumb for
    /// cycles instead of recording edges into the shared [`DepDag`].
    ///
    /// Query matching uses it, because it calls `get_spec`/`get_def` on a
    /// candidate only to evaluate the matcher. A candidate that does not match
    /// must record no edge, or that edge would later close a false cycle (see
    /// [`track_dep`]).
    ///
    /// [`track_dep`]: RequestState::track_dep
    pub fn speculative(&self) -> Arc<RequestState> {
        self.look(LookState::Closed, None)
    }

    /// [`speculative`](Self::speculative) for a candidate not known to match.
    /// A query under it may end this look with a cycle ([`hand_up`]), until
    /// [`settle_look`] closes the look and returns its state.
    ///
    /// [`hand_up`]: Self::hand_up
    /// [`settle_look`]: Self::settle_look
    pub(crate) fn undecided_look(&self) -> Arc<RequestState> {
        self.look(LookState::Open, None)
    }

    /// [`speculative`](Self::speculative) for a candidate that failed with
    /// cycles, to learn every cycle it leads to ([`rings`](Self::rings)). A
    /// cycle already found under a look around this one is found again here.
    pub(crate) fn probe(&self) -> Arc<RequestState> {
        self.look(LookState::Closed, Some(Mutex::default()))
    }

    fn look(&self, state: LookState, rings: Option<Mutex<Vec<Ring>>>) -> Arc<RequestState> {
        static LOOKS: std::sync::atomic::AtomicU64 = std::sync::atomic::AtomicU64::new(1);
        Arc::new(RequestState {
            data: Arc::clone(&self.data),
            skip_providers: Arc::clone(&self.skip_providers),
            crumbs: self.crumbs.clone(),
            speculative: Some(Arc::new(Speculation {
                id: LOOKS.fetch_add(1, Ordering::Relaxed),
                parent: self.speculative.clone(),
                depth: self.looks() + 1,
                state: Mutex::new(state),
                rings,
                _live: Arc::clone(&self.data.speculative_live),
            })),
            speculative_build: false,
            closure_walks: self.closure_walks.clone(),
            fetch: self.fetch.clone(),
            tracked: Mutex::new(FxHashSet::default()),
        })
    }

    /// Whether a cycle may still end the look this state is directly under.
    pub(crate) fn look_is_open(&self) -> bool {
        self.speculative
            .as_ref()
            .is_some_and(|look| *look.state.lock() == LookState::Open)
    }

    /// End the look this state is directly under, if it is still open. The
    /// cycle a query met goes through that look. A look is no dependency, so
    /// the look is skipped, and not what the query found. From here on, every
    /// query under the look fails with a cycle rather than answer without the
    /// target ([`under_handed_look`](Self::under_handed_look)).
    pub(crate) fn hand_up(&self) {
        if let Some(look) = &self.speculative {
            let mut state = look.state.lock();
            if *state == LookState::Open {
                *state = LookState::HandedUp;
            }
        }
    }

    /// The [probe](Self::probe) this state is under, however deep.
    fn probe_around(&self) -> Option<&Speculation> {
        std::iter::successors(self.speculative.as_deref(), |look| look.parent.as_deref())
            .find(|look| look.rings.is_some())
    }

    /// Whether this resolves for a [probe](Self::probe), which starts no build.
    pub(crate) fn probing(&self) -> bool {
        self.probe_around().is_some()
    }

    /// End the probe this state is under. It needs a build that it may not
    /// start, so it cannot find every cycle. It ends like a look that was
    /// [handed up](Self::hand_up): everything that goes on under it fails, and
    /// what a provider answers from that failure is not kept.
    pub(crate) fn give_up_probe(&self) {
        if let Some(probe) = self.probe_around() {
            let mut state = probe.state.lock();
            if *state == LookState::Closed {
                *state = LookState::HandedUp;
            }
        }
    }

    /// End the look this state is directly under, and return its state. A look
    /// that is still open becomes closed.
    pub(crate) fn settle_look(&self) -> LookState {
        let Some(look) = &self.speculative else {
            return LookState::Closed;
        };
        let mut state = look.state.lock();
        if *state == LookState::Open {
            *state = LookState::Closed;
        }
        *state
    }

    fn handed_looks(&self) -> impl Iterator<Item = &Speculation> {
        std::iter::successors(self.speculative.as_deref(), |look| look.parent.as_deref())
            .filter(|look| matches!(*look.state.lock(), LookState::HandedUp | LookState::Redo))
    }

    /// The targets this state was forked for, the innermost first.
    pub(crate) fn ancestors(&self) -> impl Iterator<Item = &Addr> {
        std::iter::successors(self.crumbs.as_deref(), |c| c.parent.as_deref()).map(|c| &c.addr)
    }

    /// Whether nothing was reported yet of the query `m` that this state's
    /// target makes for `by`. The target is part of the key, because two
    /// targets that ask the same `m` can ask different providers.
    pub(crate) fn first_report(&self, by: &Addr, m: &hmodel::htmatcher::Matcher) -> bool {
        let mut reported = self.data.reported_queries.lock();
        let made_by = self.parent();
        let first = !reported
            .iter()
            .any(|r| r.made_by.as_ref() == made_by && r.by == *by && r.query == *m);
        if first {
            reported.push(ReportedQuery {
                made_by: made_by.cloned(),
                by: by.clone(),
                query: m.clone(),
            });
        }
        first
    }

    /// Whether a cycle ended any look this state is under. An answer made here
    /// would be kept, but without that look the answer can be different.
    pub(crate) fn under_handed_look(&self) -> bool {
        self.handed_looks().next().is_some()
    }

    /// Mark every [handed up](Self::hand_up) look around this state to be made
    /// again. Something under it continued in spite of the failure that the
    /// ended look gave.
    pub(crate) fn redo_looks(&self) {
        for look in self.handed_looks() {
            *look.state.lock() = LookState::Redo;
        }
    }

    /// For a [probe](Self::probe), the cycles met directly under it. The `bool`
    /// says whether there is one, no build met any of them, and each leads back
    /// to the target that made the look around the prober.
    pub(crate) fn rings(&self) -> (Vec<Ring>, bool) {
        let Some(look) = &self.speculative else {
            return (Vec::new(), false);
        };
        let rings = look.rings.as_ref().map(|r| r.lock().clone());
        let rings = rings.unwrap_or_default();
        let through =
            !rings.is_empty() && rings.iter().all(|r| !r.built && r.looks + 2 == look.depth);
        (rings, through)
    }

    /// How many looks are alive on this request right now. A look is alive for
    /// as long as any state forked under it is.
    ///
    /// The `MatchShrug` arm of `Engine::query` depends on "at most one
    /// speculative chain at a time". One walk cannot overlap itself, because its
    /// arm sits in the consumer of its own fan-out. Nothing in the code stops two
    /// walks on one request from overlapping each other. With this counter, a
    /// test can see it when they do.
    pub fn speculative_live(&self) -> usize {
        // The request itself holds one clone.
        Arc::strong_count(&self.data.speculative_live) - 1
    }

    /// Whether this state is part of a query's look, which records no edge.
    pub(crate) fn is_speculative(&self) -> bool {
        self.speculative.is_some()
    }

    /// Record that a provider waits on `addr`'s build ([`DepDag::graph_roots`]).
    /// From here on, `addr` and all it depends on never wait on the closure walk
    /// of a cache credential, because that walk may wait on that provider.
    pub(crate) fn needs_built(&self, addr: &Addr) {
        self.data.dep_dag.lock().add_graph_root(addr);
    }

    /// Whether a provider waits on `addr`, through any number of targets. If
    /// none does yet, how to learn that one does ([`DepDag::listen`]).
    pub(crate) fn listen_needed(&self, addr: &Addr) -> Needed {
        self.data.dep_dag.lock().listen(addr)
    }

    /// [`Memoizer::once`] on one of the request's tables whose computation
    /// resolves targets under this state.
    ///
    /// The tables are keyed by addr and shared by every chain of the request.
    /// But a cycle that a query's look met may exist for that look only: the
    /// edge from the query to its candidate is not in the graph. So a cycle
    /// found under a look that this state is not part of is not its answer, and
    /// it computes its own. This loop ends, because a cell that this call
    /// creates runs under this same state.
    ///
    /// Another caller may already compute `key` and wait for this state's
    /// target in turn. Then neither would ever end. That is a cycle through
    /// this target, and it fails as one for this caller, not for the caller
    /// that computes `key`.
    ///
    /// The answer is the same when `key` is asked for first and nothing else
    /// runs: it leads to this target, which then asks for its own ancestor and
    /// gets the cycle. For the cells of a build this holds for every input,
    /// because a build cannot do without an input. That includes an input that
    /// is only hashed, or only present at run, which no definition waits for. A
    /// `get` that builds may have another way to answer, and takes it when it
    /// gets the cycle.
    pub(crate) async fn memoized<K, T, F, Fut>(
        &self,
        memo: &Memoizer<K, Result<T, ArcErr>>,
        key: K,
        compute: impl Fn() -> F,
    ) -> Result<T, ArcErr>
    where
        K: std::hash::Hash + Eq + Send + Sync + 'static + std::fmt::Debug + Clone,
        T: Clone + Send + Sync + 'static,
        F: FnOnce() -> Fut + Send + 'static,
        Fut: Future<Output = anyhow::Result<T>> + Send + 'static,
    {
        self.memoized_or_own(memo, None, key, compute).await
    }

    /// The spec of `addr`, computed by `compute` if nobody has.
    pub(crate) async fn memoized_spec<F, Fut>(
        &self,
        addr: &Addr,
        compute: impl Fn() -> F,
    ) -> Result<Arc<EngineTargetSpec>, ArcErr>
    where
        F: FnOnce() -> Fut + Send + 'static,
        Fut: Future<Output = anyhow::Result<Arc<EngineTargetSpec>>> + Send + 'static,
    {
        let (memo, own) = (&self.data.mem_spec, &self.data.own_spec);
        self.memoized_or_own(memo, Some(own), AddrKey(addr.clone()), compute)
            .await
    }

    /// [`memoized_spec`](Self::memoized_spec), for the definition.
    pub(crate) async fn memoized_def<F, Fut>(
        &self,
        addr: &Addr,
        compute: impl Fn() -> F,
    ) -> Result<Arc<ExtendedTargetDef>, ArcErr>
    where
        F: FnOnce() -> Fut + Send + 'static,
        Fut: Future<Output = anyhow::Result<Arc<ExtendedTargetDef>>> + Send + 'static,
    {
        let (memo, own) = (&self.data.mem_def, &self.data.own_def);
        self.memoized_or_own(memo, Some(own), AddrKey(addr.clone()), compute)
            .await
    }

    /// [`memoized`](Self::memoized), where a second computation does no harm.
    /// The request's own computation may wait for this state's target. That does
    /// not decide the answer yet, because a provider that meets the cycle leaves
    /// `key` to the next provider. So this state computes its own copy of `key`,
    /// and meets the cycle itself.
    ///
    /// The result of that copy becomes the answer of the request
    /// ([`Memoizer::settle`]), as if this state had been the first to ask. The
    /// computation it could not wait for ends, and every caller that waits for
    /// that one gets this answer. So a key has one answer in a request, and no
    /// definition, cache key or output is ever made from another. A cycle found
    /// under a look is not an answer, and stays with that look.
    ///
    /// Timing decides which of two chains is refused. If a target can be
    /// answered in more than one way, timing also decides its answer, just as
    /// the order does when the chains ask one after the other. Two chains of one
    /// look that share a copy do not change that. The copy fails with a cycle
    /// only if `key` leads to a target that leads back to `key`. Every caller
    /// that asks for `key` meets that cycle too, unless one of its targets can
    /// be answered in more than one way.
    ///
    /// This always ends. A look has at most one copy of a key, shared by all
    /// that is resolved under it. A wait for a copy is a wait like any other: if
    /// it closes a cycle it is refused, and there is no third copy. That does
    /// not bound the number of looks, because a query met in a copy makes its
    /// own.
    async fn memoized_or_own<K, T, F, Fut>(
        &self,
        memo: &Memoizer<K, Result<T, ArcErr>>,
        own: Option<&OwnCopies<K, T>>,
        key: K,
        compute: impl Fn() -> F,
    ) -> Result<T, ArcErr>
    where
        K: std::hash::Hash + Eq + Send + Sync + 'static + std::fmt::Debug + Clone,
        T: Clone + Send + Sync + 'static,
        F: FnOnce() -> Fut + Send + 'static,
        Fut: Future<Output = anyhow::Result<T>> + Send + 'static,
    {
        // The common case, answered without the box below or a copy of the key.
        if let Some(Ok(v)) = memo.peek(&key) {
            return Ok(v);
        }
        // This is under a probe in a fail-fast request. It continued past the
        // first failure, so the failures it met together are an answer for
        // nobody else.
        let went_on = self.data.fail_fast && !self.fail_fast();
        let marked = || {
            let (look, compute) = (self.speculative.clone(), compute());
            move || {
                let fut = Box::pin(compute());
                async move {
                    fut.await.map_err(|e| {
                        if went_on && find::<MultiError>(&e).is_some() {
                            return e.context(FoundUnder::new(look.as_ref()));
                        }
                        mark_cycle(e, look)
                    })
                }
            }
        };
        loop {
            // Both futures are boxed for their size. Every caller up the stack
            // holds this one, and the first poll of the computation runs on
            // the stack of its caller.
            let res = match Box::pin(memo.try_once(key.clone(), marked())).await {
                Ok(res) => res,
                Err(refused) => {
                    let copy = match own {
                        Some(own) => {
                            let look = self.speculative.as_ref().map_or(0, |look| look.id);
                            Box::pin(own.try_once((look, key.clone()), marked())).await
                        }
                        None => Err(refused),
                    };
                    return match copy {
                        Err(refused) => Err(Arc::new(self.cycle_of(refused))),
                        Ok(Err(e)) if found_under_a_look(&e) => Err(e),
                        Ok(res) => memo.settle(
                            &key,
                            res,
                            |there| matches!(there, Err(e) if self.is_others_cycle(e)),
                        ),
                    };
                }
            };
            match &res {
                Err(e) if self.is_others_cycle(e) => {
                    // Only this error: another caller may have recomputed.
                    memo.evict_if(&key, |v| matches!(v, Err(cached) if Arc::ptr_eq(cached, e)));
                }
                _ => return res,
            }
        }
    }

    /// The cycle error for a wait that was refused because the other side waits
    /// for this state's target.
    fn cycle_of(&self, refused: hcore::hmemoizer::WaitCycle) -> anyhow::Error {
        match self.parent() {
            Some(at) => {
                tracing::debug!(%at, "what computes it waits for this very wait: a cycle");
                CycleError::through(at.clone()).into()
            }
            // Nothing waits on what no target asked for.
            None => refused.into(),
        }
    }

    /// Whether `e` is a cycle found under a look this state is not part of.
    /// The outermost mark is the look the cell itself was computed under. A
    /// [probe](Self::probe) is part of no other look: it meets each cycle
    /// itself.
    fn is_others_cycle(&self, e: &anyhow::Error) -> bool {
        let Some(FoundUnder(Some(found))) = hcore::hmemoizer::find::<FoundUnder>(e) else {
            return false;
        };
        let mut mine = self.speculative.as_ref();
        while let Some(look) = mine {
            if std::ptr::eq(Arc::as_ptr(look), found.as_ptr()) {
                return false;
            }
            if look.rings.is_some() {
                return true;
            }
            mine = look.parent.as_ref();
        }
        true
    }

    /// Record that the current `parent` depends on `addr`, returning a
    /// [`CycleError`] if that closes a cycle.
    ///
    /// Real (non-speculative) resolution commits `parent → addr` to the shared
    /// [`DepDag`]. That graph catches cross-task cycles before the memoizer would
    /// deadlock.
    ///
    /// A speculative inspection walks the breadcrumb chain instead. If `addr` is
    /// already an ancestor, that is a cycle, and the candidate is skipped.
    /// Otherwise it proceeds and records no edge, so a rejected candidate leaves
    /// nothing in the shared graph. Under a target being built from a
    /// speculative state, `addr` is recorded as a graph root, with no edge.
    pub fn track_dep(&self, addr: &Addr) -> Result<(), CycleError> {
        self.track(addr, false)
    }

    /// [`track_dep`](Self::track_dep) for `addr` being built.
    pub(crate) fn track_build(&self, addr: &Addr) -> Result<(), CycleError> {
        self.track(addr, true)
    }

    fn track(&self, addr: &Addr, build: bool) -> Result<(), CycleError> {
        if let Some(look) = &self.speculative {
            let mut cur = self.crumbs.as_deref();
            let mut back: Vec<&Addr> = Vec::new();
            while let Some(crumb) = cur {
                back.push(&crumb.addr);
                if crumb.addr == *addr {
                    // `back` runs from the parent up to `addr`'s crumb.
                    let mut path: Vec<Addr> = back.into_iter().rev().cloned().collect();
                    path.push(addr.clone());
                    if let Some(rings) = &look.rings {
                        rings.lock().push(Ring {
                            path: path.clone(),
                            looks: crumb.looks,
                            built: build || self.head_built(),
                        });
                    }
                    return Err(CycleError { path });
                }
                cur = crumb.parent.as_deref();
            }
            if self.speculative_build {
                self.needs_built(addr);
            }
            Ok(())
        } else if let Some(parent) = self.parent() {
            // For an edge already committed from this state, `add_dep` would find
            // it in `DepDag::edges` and return `Ok(())` unchanged. Answer it here
            // instead of waiting for the shared lock. See `tracked`.
            //
            // `tracked` is locked once and held across the `dep_dag` lock, not
            // locked once to check and again to insert. A repeated edge, two
            // calls in three, costs one uncontended lock. A first offer costs two
            // locks rather than three.
            //
            // The lock order is always `tracked`, then `dep_dag`: only this
            // function takes both together, and `add_dep` touches nothing but the
            // `DepDag` it is called on. To hold `tracked` during the wait for
            // `dep_dag` costs a sibling nothing. A sibling resolves a *different*
            // input, so its own check would miss and wait for `dep_dag` anyway.
            let mut tracked = self.tracked.lock();
            let key = AddrKey(addr.clone());
            if tracked.contains(&key) {
                return Ok(());
            }
            // `?` before the insert: a rejected edge must stay unrecorded, so
            // that an identical later attempt is checked and rejected again.
            self.data.dep_dag.lock().add_dep(parent, addr)?;
            tracked.insert(key);
            Ok(())
        } else {
            Ok(())
        }
    }
}

impl RequestStateData {
    /// Every secret heph knows. These are the values any target of this request
    /// was handed to scrub, and the credential material this process holds
    /// ([`live_needles`](hplugin_runtime::logs::live_needles)). The second set
    /// includes a remote cache's credential, which no target is handed.
    ///
    /// The text of a failure goes through this before anything cuts or escapes
    /// it. A target can quote a secret that another target wrote down, and a
    /// provider can quote one that it read by itself.
    ///
    /// Called on the failure path only. It is built once, and again only when a
    /// secret is added or removed.
    pub(crate) fn known_scrub(&self) -> Arc<crate::engine::failure_record::Scrub> {
        let live = hplugin_runtime::logs::live_needles();
        let scrubs = &mut *self.scrubs.lock();
        if let Some(known) = scrubs.all.as_ref().filter(|k| k.has(live.as_ref())) {
            return Arc::clone(&known.scrub);
        }
        let mut all = crate::engine::failure_record::Scrub::default();
        for s in scrubs.by_addr.values() {
            all.extend_from(s);
        }
        all.extend_live(live.as_deref());
        let scrub = Arc::new(all);
        scrubs.all = Some(KnownScrub {
            live,
            scrub: Arc::clone(&scrub),
        });
        scrub
    }

    /// `text`, an event's `error`, scrubbed of every secret heph knows
    /// ([`Self::known_scrub`]), and cut to the message cap of a failure record.
    /// Events reach `events.ndjson`, the session store and hook plugins, so
    /// every error text of an event must go through this function.
    pub(crate) fn scrub_event_text(&self, text: &str) -> String {
        crate::engine::failure_record::scrub_line(text, &self.known_scrub())
    }

    /// [`Self::scrub_event_text`], for `tests/teardown_alloc.rs`: the one test
    /// that counts allocations needs its own binary and global allocator.
    #[cfg(feature = "test-support")]
    #[doc(hidden)]
    pub fn scrub_event_text_for_tests(&self, text: &str) -> String {
        self.scrub_event_text(text)
    }

    /// Send a complete event to every registered hook and to the event channel,
    /// both best-effort. [`RequestState::emit`] and the drop guard of
    /// [`emit_scope`](crate::engine::event::emit_scope) share this one delivery
    /// path, so that paired `*End` events reach the hooks too.
    pub(crate) fn dispatch(&self, event: crate::engine::event::BuildEvent) {
        for hook in &self.hooks {
            hook.on_event(&event);
        }
        if let Some(tx) = &self.events {
            // The receiver may be closed because the consumer ended. Events are
            // best-effort, so the send result is dropped on purpose.
            drop(tx.send(event));
        }
    }
}

impl RequestStateData {
    /// Hand the event stream to a task that reports the slots that sandbox
    /// removals return after the request ends ([`PoolSampler::trail`]). Without
    /// it, the last report would show slots that the removals still held, not
    /// the final state of the pool.
    ///
    /// The stream stays open for at most [`REMOVALS_WAIT`] more. Hooks close at
    /// the request's end without that wait, so they see the state at that
    /// moment. With nothing pending, no stream, or no runtime to wait on, the
    /// stream ends here.
    ///
    /// [`REMOVALS_WAIT`]: crate::engine::resource_pool::sampler::REMOVALS_WAIT
    fn trail_removals(&mut self, sampler: &Arc<PoolSampler>) {
        use crate::engine::resource_pool::sampler::REMOVALS_WAIT;
        if self.sandbox_removals.load(Ordering::Acquire) == 0 {
            return;
        }
        let runtime = tokio::runtime::Handle::try_current()
            .ok()
            .or_else(|| self.engine.upgrade().map(|e| e.runtime.clone()));
        let Some(runtime) = runtime else {
            return;
        };
        let Some(tx) = self.events.take() else {
            return;
        };
        let sampler = Arc::clone(sampler);
        let removals = Arc::clone(&self.sandbox_removals);
        runtime.spawn(async move {
            sampler
                .trail(&removals, REMOVALS_WAIT, |kinds| {
                    for kind in kinds {
                        // Best-effort, as every send on this stream.
                        drop(tx.send(crate::engine::event::BuildEvent {
                            fetch: None,
                            at_unix_ms: crate::engine::event::now_unix_ms(),
                            kind,
                        }));
                    }
                })
                .await;
        });
    }
}

impl Drop for RequestStateData {
    fn drop(&mut self) {
        for (addr, fetch) in std::mem::take(self.withheld_ends.get_mut()) {
            self.dispatch(crate::engine::event::BuildEvent {
                fetch,
                at_unix_ms: crate::engine::event::now_unix_ms(),
                kind: crate::engine::result::never_built(addr),
            });
        }
        // Send the pool's last change since the sampler's last tick before the
        // stream ends.
        if let Some(sampler) = self.pool_sampler.get().cloned() {
            for kind in sampler.finish() {
                self.dispatch(crate::engine::event::BuildEvent {
                    fetch: None,
                    at_unix_ms: crate::engine::event::now_unix_ms(),
                    kind,
                });
            }
            self.trail_removals(&sampler);
        }
        if !self.deferred_trims.superseded.lock().is_empty() {
            self.deferred_trims.cleanup =
                CleanupToken::take_over(&self.engine, &self.request_id, &self.ctoken);
        }
        self.ctoken.cancel();
        // Signal end-of-stream to each hook so it can flush its final state. The
        // host awaits the actual flush separately, at command teardown
        // (`Hook::drain`, from `bootstrap::block_on`).
        for hook in &self.hooks {
            hook.on_close();
        }
        if let Some(engine) = self.engine.upgrade() {
            if let Ok(mut requests) = engine.requests.lock() {
                requests.remove(&self.request_id);
            }
            if let Ok(mut tokens) = engine.request_ctokens.lock() {
                tokens.remove(&self.request_id);
            }
        }
        // The fs plugin keeps its per-request memos in process-wide tables. Drop
        // this request's buckets even when the engine is already gone.
        hbuiltins::pluginfs::forget_request(&self.request_id);
    }
}

/// The engine's live root requests, by id ([`Engine::requests`]).
pub type RequestRegistry =
    Arc<std::sync::Mutex<std::collections::HashMap<String, Weak<RequestState>>>>;

/// Where the fs plugin's codegen reads report (see
/// [`hbuiltins::pluginfs::CodegenReport`]). An event goes on the stream of the
/// request whose id it names, and a key is reported once per request. A read
/// may have no request (a source file's `heph.fs.glob`, as the buildfile
/// provider evaluates it), or its request may be gone. Such a read emits
/// nothing, and its key is reported once per engine.
///
/// Holds the request registry, not the engine: the fs driver that holds this
/// is owned by the engine, so a strong engine reference would be a cycle.
pub(crate) struct EngineCodegenReport {
    requests: RequestRegistry,
    /// Keys reported with no live request, for the engine's lifetime.
    unscoped: Mutex<FxHashSet<String>>,
}

impl EngineCodegenReport {
    pub(crate) fn new(requests: RequestRegistry) -> Self {
        Self {
            requests,
            unscoped: Mutex::new(FxHashSet::default()),
        }
    }

    fn request(&self, request_id: Option<&str>) -> Option<Arc<RequestState>> {
        let id = request_id?;
        let requests = self.requests.lock().ok()?;
        requests.get(id).and_then(Weak::upgrade)
    }
}

impl hbuiltins::pluginfs::CodegenReport for EngineCodegenReport {
    fn emit(&self, request_id: Option<&str>, kind: crate::engine::event::BuildEventKind) {
        if let Some(rs) = self.request(request_id) {
            rs.emit(kind);
        }
    }

    fn first_in_run(&self, request_id: Option<&str>, key: &str) -> bool {
        let first = |set: &Mutex<FxHashSet<String>>| {
            let mut set = set.lock();
            !set.contains(key) && set.insert(key.to_owned())
        };
        match self.request(request_id) {
            Some(rs) => first(&rs.data.codegen_reported),
            None => first(&self.unscoped),
        }
    }
}

/// How a request built by `Engine::new_state_inner` behaves beyond its
/// front-end options.
#[derive(Debug)]
struct RequestMode {
    /// See [`RequestStateData::hash_only`].
    hash_only: bool,
    listed_facts_trust: crate::engine::listed::ListedFactsTrust,
    /// See [`RequestStateData::shell`].
    shell: Option<ShellTarget>,
    /// The root request's start, for a request nested in one. `None` starts
    /// the clock at construction. See [`RequestStateData::started_at_ms`].
    started_at_ms: Option<i64>,
}

impl Engine {
    pub fn new_state(self: &Arc<Self>) -> Arc<RequestState> {
        self.new_state_with_fail_fast(true)
    }

    /// Default number of trailing process-log lines shown in a failure box when a
    /// caller (e.g. `gc`, non-`run` commands) does not override it. The read is
    /// also capped at 256 KiB, whichever is less
    /// ([`hplugin::error::TAIL_MAX_BYTES`]).
    pub const DEFAULT_LOG_TAIL_LINES: usize = 1000;

    pub fn new_state_with_fail_fast(self: &Arc<Self>, fail_fast: bool) -> Arc<RequestState> {
        self.new_state_with_events(fail_fast, None)
    }

    pub fn new_state_with_events(
        self: &Arc<Self>,
        fail_fast: bool,
        events: Option<crate::engine::event::EventSender>,
    ) -> Arc<RequestState> {
        self.new_state_full(
            fail_fast,
            events,
            hcore::pending::Pending::new_counter(),
            Self::DEFAULT_LOG_TAIL_LINES,
            None,
        )
    }

    /// Like [`new_state_with_events`] but with a caller-supplied background-work
    /// counter, so the renderer that owns the other clone can watch this
    /// request's sandbox cleanups drain during shutdown. `approval` decides for
    /// the front end on targets that need an `approval`. With `None`, any such
    /// target fails.
    pub fn new_state_full(
        self: &Arc<Self>,
        fail_fast: bool,
        events: Option<crate::engine::event::EventSender>,
        bg_pending: crate::engine::sandbox_cleaner::PendingCounter,
        log_tail_lines: usize,
        approval: Option<Arc<dyn crate::engine::approval::ApprovalHandler>>,
    ) -> Arc<RequestState> {
        self.new_state_with_shell(
            fail_fast,
            events,
            bg_pending,
            log_tail_lines,
            approval,
            None,
        )
    }

    /// [`new_state_full`](Self::new_state_full) for a request that may name a
    /// `--shell=ADDR` target.
    ///
    /// The shell target is an argument of construction, because it must stay
    /// constant for the lifetime of the request. Whether a frame enters a shell
    /// then depends on the addr alone, and every `mem_result` cell of one addr
    /// gives the addr-keyed `mem_locked_result` cell the same answer (see
    /// [`ShellTarget`]). If the shell target were set later, the request could
    /// resolve a frame before that.
    pub fn new_state_with_shell(
        self: &Arc<Self>,
        fail_fast: bool,
        events: Option<crate::engine::event::EventSender>,
        bg_pending: crate::engine::sandbox_cleaner::PendingCounter,
        log_tail_lines: usize,
        approval: Option<Arc<dyn crate::engine::approval::ApprovalHandler>>,
        shell: Option<ShellTarget>,
    ) -> Arc<RequestState> {
        self.new_state_inner(
            fail_fast,
            events,
            bg_pending,
            log_tail_lines,
            approval,
            RequestMode {
                hash_only: false,
                listed_facts_trust: self.cfg.listed_facts_trust,
                shell,
                started_at_ms: None,
            },
        )
    }

    /// [`new_state`](Self::new_state) with this request's listed-facts trust
    /// chosen by the caller rather than taken from the engine's config.
    pub fn new_state_with_listed_facts_trust(
        self: &Arc<Self>,
        trust: crate::engine::listed::ListedFactsTrust,
    ) -> Arc<RequestState> {
        self.new_state_inner(
            true,
            None,
            hcore::pending::Pending::new_counter(),
            Self::DEFAULT_LOG_TAIL_LINES,
            None,
            RequestMode {
                hash_only: false,
                listed_facts_trust: trust,
                shell: None,
                started_at_ms: None,
            },
        )
    }

    /// A request that re-reads the tree from *inside* an in-flight resolution.
    ///
    /// `parent` is the addr being resolved. It is not optional, because `meta`'s
    /// dep walk derives `is_top` from `RequestState::parent`. Without a parent,
    /// every direct dep would become a top-level frame. Each would run its own
    /// in_place write-back guard, which starts one more nested request per
    /// level.
    ///
    /// The returned request is [`hash_only`](RequestStateData::hash_only). It may
    /// not build, so it can never wait for the per-addr result lock that its own
    /// caller holds.
    ///
    /// `listed_facts_trust` is the one of the enclosing request. A query target
    /// that the nested request resolves again must see the same dep set as the
    /// outer request.
    ///
    /// Its clock starts at this call. A request nested inside a running one uses
    /// [`new_nested_hash_only_state`](Self::new_nested_hash_only_state).
    pub fn new_hash_only_state(
        self: &Arc<Self>,
        parent: Addr,
        listed_facts_trust: crate::engine::listed::ListedFactsTrust,
    ) -> Arc<RequestState> {
        self.hash_only_state(parent, listed_facts_trust, None)
    }

    /// [`new_hash_only_state`](Self::new_hash_only_state) inside `outer`. It takes
    /// the listed-facts trust and the start
    /// ([`RequestStateData::started_at_ms`]) of `outer`. So a `max_age_local`
    /// entry that the outer request found fresh does not read as expired here.
    pub(crate) fn new_nested_hash_only_state(
        self: &Arc<Self>,
        outer: &RequestState,
        parent: Addr,
    ) -> Arc<RequestState> {
        self.hash_only_state(
            parent,
            outer.listed_facts_trust(),
            Some(outer.data.started_at_ms),
        )
    }

    fn hash_only_state(
        self: &Arc<Self>,
        parent: Addr,
        listed_facts_trust: crate::engine::listed::ListedFactsTrust,
        started_at_ms: Option<i64>,
    ) -> Arc<RequestState> {
        self.new_state_inner(
            true,
            None,
            hcore::pending::Pending::new_counter(),
            Self::DEFAULT_LOG_TAIL_LINES,
            None,
            RequestMode {
                hash_only: true,
                listed_facts_trust,
                // A hash-only request never builds, so it never enters anything.
                shell: None,
                started_at_ms,
            },
        )
        .with_parent(parent)
    }

    fn new_state_inner(
        self: &Arc<Self>,
        fail_fast: bool,
        events: Option<crate::engine::event::EventSender>,
        bg_pending: crate::engine::sandbox_cleaner::PendingCounter,
        log_tail_lines: usize,
        approval: Option<Arc<dyn crate::engine::approval::ApprovalHandler>>,
        RequestMode {
            hash_only,
            listed_facts_trust,
            shell,
            started_at_ms,
        }: RequestMode,
    ) -> Arc<RequestState> {
        let started_at_ms = started_at_ms.unwrap_or_else(|| self.wall_clock.now_ms());
        // The engine is shared by now, so plugin registration is over. Every
        // request starts with the function registry sealed, whichever provider
        // path leads it to the evaluation of a source file.
        self.seal_functions();
        // Unique per top-level request. The children that `with_parent` and
        // `with_skip_provider` make share this `RequestStateData`, and so this
        // id. A request subtree then uses one bucket of any per-request cache
        // (e.g. pluginfs's exclude-`Any` cache, pruned in `Drop`).
        static NEXT_REQUEST_ID: std::sync::atomic::AtomicU64 = std::sync::atomic::AtomicU64::new(0);
        let n = NEXT_REQUEST_ID.fetch_add(1, std::sync::atomic::Ordering::Relaxed);
        let request_id = format!("req-{n}");
        let data = Arc::new(RequestStateData {
            engine: Arc::downgrade(self),
            request_id: request_id.clone(),
            ctoken: StdCancellationToken::new(),
            dep_dag: Mutex::new(DepDag::new()),
            speculative_live: Arc::default(),
            reported_queries: Mutex::default(),
            mem_execute_cache: Memoizer::with_tag_task("execute_cache", self.runtime.clone()),
            mem_approval: Memoizer::with_tag_task("approval", self.runtime.clone()),
            mem_locked_result: Memoizer::with_tag_task("locked_result", self.runtime.clone()),
            mem_codegen_tree: Memoizer::with_tag_task("codegen_tree", self.runtime.clone()),
            mem_credential_sandbox: Memoizer::with_tag_task(
                "credential_sandbox",
                self.runtime.clone(),
            ),
            mem_cache_fetch: Memoizer::with_tag_task("cache_fetch", self.runtime.clone()),
            cache_closures: Default::default(),
            mem_producer_closure: Memoizer::with_tag_task("producer_closure", self.runtime.clone()),
            mem_build_graph: Memoizer::with_tag_task("build_graph", self.runtime.clone()),
            mem_fetch_closure: Memoizer::with_tag_task("fetch_closure", self.runtime.clone()),
            sign_in_generations: Default::default(),
            mem_remote_blob: Memoizer::with_tag_task("remote_blob", self.runtime.clone()),
            mem_result: Memoizer::with_tag_task("result", self.runtime.clone()),
            mem_meta: Memoizer::with_tag_task("meta", self.runtime.clone()),
            realize_sets: Default::default(),
            realized: Default::default(),
            mem_runner_env: Memoizer::with_tag_task("runner_env", self.runtime.clone()),
            mem_credential_walk: Memoizer::with_tag_task("credential_walk", self.runtime.clone()),
            mem_spec: Memoizer::with_tag_task("spec", self.runtime.clone()),
            mem_def: Memoizer::with_tag_task("def", self.runtime.clone()),
            own_spec: Memoizer::with_tag_task("own_spec", self.runtime.clone()),
            own_def: Memoizer::with_tag_task("own_def", self.runtime.clone()),
            mem_parsed: Memoizer::with_tag_task("parsed", self.runtime.clone()),
            mem_expanded_inputs: Memoizer::with_tag_task("expanded_inputs", self.runtime.clone()),
            mem_packages: Memoizer::with_tag_task("packages", self.runtime.clone()),
            mem_probe: Memoizer::with_tag_task("probe", self.runtime.clone()),
            mem_probe_inner: Memoizer::with_tag_task("probe_inner", self.runtime.clone()),
            mem_states_under: Memoizer::with_tag_task("states_under", self.runtime.clone()),
            fail_fast,
            log_tail_lines,
            listed_facts_trust,
            events,
            hooks: self.hooks(),
            frozen: std::sync::atomic::AtomicBool::new(false),
            codegen_reported: Mutex::new(FxHashSet::default()),
            workers_announced: std::sync::atomic::AtomicBool::new(false),
            pool_sampler: std::sync::OnceLock::new(),
            matched_announced: std::sync::atomic::AtomicBool::new(false),
            bg_pending: Arc::clone(&bg_pending),
            sandbox_removals: crate::engine::sandbox_cleaner::PendingCounter::default(),
            failures: Mutex::new(indexmap::IndexMap::new()),
            fetch_failures: Mutex::new(FxHashMap::default()),
            scrubs: Mutex::new(Scrubs::default()),
            source_indexes: Mutex::new(FxHashMap::default()),
            not_found_listings: Mutex::new(FxHashMap::default()),
            source_index_loads: std::sync::atomic::AtomicUsize::new(0),
            report_passes: std::sync::atomic::AtomicUsize::new(0),
            path_passes: std::sync::atomic::AtomicUsize::new(0),
            took_down: Mutex::new(FxHashMap::default()),
            cancelled: Mutex::new(FxHashSet::default()),
            withheld_ends: Mutex::default(),
            fail_fast_log: Mutex::default(),
            approval,
            hash_only,
            started_at_ms,
            selection: std::sync::OnceLock::new(),
            run_param: std::sync::atomic::AtomicBool::new(false),
            shell,
            deferred_trims: DeferredTrims {
                engine: Arc::downgrade(self),
                bg_pending,
                trims: Mutex::new(FxHashMap::default()),
                superseded: Mutex::default(),
                suppressed: std::sync::atomic::AtomicBool::new(false),
                retry_delay_nanos: std::sync::atomic::AtomicU64::new(
                    crate::engine::gc::TRIM_RETRY_DELAY.as_nanos() as u64,
                ),
                cleanup: CleanupToken::default(),
            },
        });

        let state = Arc::new(RequestState {
            data: Arc::clone(&data),
            skip_providers: Arc::new(HashSet::new()),
            crumbs: None,
            speculative: None,
            speculative_build: false,
            closure_walks: None,
            fetch: None,
            tracked: Mutex::new(FxHashSet::default()),
        });

        if let Ok(mut tokens) = self.request_ctokens.lock() {
            tokens.insert(request_id.clone(), data.ctoken.clone());
        }
        if let Ok(mut requests) = self.requests.lock() {
            requests.insert(request_id, Arc::downgrade(&state));
        }

        state
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::engine::Config;
    use hmodel::htpkg::PkgBuf;

    fn addr(name: &str) -> Addr {
        Addr::new(PkgBuf::from("pkg"), name.to_string(), Default::default())
    }

    /// However many workers race on a once-flag, exactly one claims it.
    #[test]
    fn once_flag_is_claimed_exactly_once() {
        let flag = std::sync::atomic::AtomicBool::new(false);
        let claims = std::thread::scope(|s| {
            let handles: Vec<_> = (0..16).map(|_| s.spawn(|| once(&flag))).collect();
            handles
                .into_iter()
                .map(|h| h.join().expect("worker panicked"))
                .filter(|claimed| *claimed)
                .count()
        });
        assert_eq!(claims, 1);
        assert!(!once(&flag), "a set flag is never claimed again");
    }

    /// A failure is scrubbed of every value each named target was handed. A
    /// target named twice counts once, and a value too short to scrub is not
    /// kept.
    #[test]
    fn scrub_for_unions_the_named_targets_values() -> anyhow::Result<()> {
        let (_dir, engine) = test_engine()?;
        let rs = engine.new_state();
        let (a, b, c) = (addr("a"), addr("b"), addr("c"));
        rs.add_scrub(&a, ["secret-of-a".to_owned(), "short".to_owned()]);
        rs.add_scrub(&b, ["secret-of-b".to_owned()]);
        rs.add_scrub(&c, ["secret-of-c".to_owned()]);
        rs.add_scrub(&c, std::iter::empty());

        let scrub = rs.scrub_for(&[&a, &b, &a]);
        assert_eq!(format!("{scrub:?}"), "Scrub(2 values)");
        let e = anyhow::anyhow!("secret-of-a secret-of-b secret-of-c short");
        let culprit = Culprit::Target(a.clone());
        let rec = crate::engine::failure_record::compact(&e, &culprit, &a, &scrub);
        assert_eq!(
            rec.diagnostic.message,
            "[redacted] [redacted] secret-of-c short"
        );
        assert!(rs.scrub_for(&[&addr("d")]).is_empty());
        Ok(())
    }

    /// The union that every event is scrubbed with is built once. A value added
    /// after that is scrubbed from the next event on.
    #[test]
    fn event_text_is_scrubbed_of_a_value_added_later() -> anyhow::Result<()> {
        let (_dir, engine) = test_engine()?;
        let rs = engine.new_state();
        assert_eq!(rs.data.scrub_event_text("secret-of-a"), "secret-of-a");
        rs.add_scrub(&addr("a"), ["secret-of-a".to_owned()]);
        let text = "secret-of-a secret-of-b";
        assert_eq!(rs.data.scrub_event_text(text), "[redacted] secret-of-b");
        let built = rs.data.scrubs.lock().all.clone().expect("built");
        assert_eq!(rs.data.scrub_event_text(text), "[redacted] secret-of-b");
        let again = rs.data.scrubs.lock().all.clone().expect("kept");
        // Another test of this process may have added a secret of its own.
        let same = Arc::ptr_eq(&built.scrub, &again.scrub);
        assert!(same || !built.has(again.live.as_ref()), "built once");
        rs.add_scrub(&addr("b"), ["secret-of-b".to_owned()]);
        assert_eq!(rs.data.scrub_event_text(text), "[redacted] [redacted]");
        Ok(())
    }

    /// A node's index in the DAG's parallel vectors, for white-box assertions.
    fn idx(dag: &DepDag, a: &Addr) -> usize {
        *dag.index_of.get(&ptr_key(a)).expect("addr not in dag") as usize
    }

    /// Build an `Engine` rooted at a unique temp dir so the sqlite cache db
    /// never collides across parallel tests (a shared path locks the db).
    /// The returned `TempDir` must be held alive for the test's duration.
    fn test_engine() -> anyhow::Result<(tempfile::TempDir, Arc<Engine>)> {
        let dir = tempfile::tempdir().expect("tempdir");
        let _rt = crate::engine::test_rt_enter();
        let engine = Arc::new(Engine::new(Config {
            parallelism: None,
            ..Config::for_tests(dir.path())
        })?);
        Ok((dir, engine))
    }

    fn bg_state(
        engine: &Arc<Engine>,
    ) -> (
        hcore::pending::PendingCounter,
        Arc<crate::engine::request_state::RequestState>,
    ) {
        let bg = hcore::pending::Pending::new_counter();
        let rs = engine.new_state_full(
            true,
            None,
            Arc::clone(&bg),
            Engine::DEFAULT_LOG_TAIL_LINES,
            None,
        );
        (bg, rs)
    }

    async fn wait_drained(bg: &hcore::pending::Pending) {
        tokio::time::timeout(std::time::Duration::from_secs(30), bg.wait_drained())
            .await
            .expect("background work never drained");
    }

    /// Recording a trim must *not* take a background slot: the slot is taken
    /// when the batch is handed to the cleaner, which is what `Drop` does.
    ///
    /// Both TUI backends wait for `bg_pending` in a loop with no timeout before
    /// the process exits, and an abandoned memoizer cell can keep a
    /// `RequestStateData` alive forever. If a slot were held for work that is not
    /// submitted yet, that leak would give a process that never exits.
    #[tokio::test]
    async fn recording_a_trim_takes_no_background_slot() -> anyhow::Result<()> {
        use std::sync::atomic::Ordering;

        let (_dir, engine) = test_engine()?;
        let (bg, rs) = bg_state(&engine);

        rs.defer_trim(&addr("t"), 1, "h1".to_string());
        rs.defer_trim(&addr("u"), 1, "h1".to_string());
        assert_eq!(
            bg.load(Ordering::Acquire),
            0,
            "an unsubmitted batch must not gate shutdown"
        );

        drop(rs);
        // Submitted on drop, released by the cleaner once it has run.
        wait_drained(&bg).await;
        Ok(())
    }

    /// The background slot must be held across the trim batch's *delayed*
    /// attempt, not just its first pass.
    ///
    /// `bg_pending` keeps the TUI open and the process alive. If the retries ran
    /// in a spawned task that sleeps, to keep the cleaner lane free, the slot
    /// would be released after the first pass. The process could then exit in the
    /// middle of a retry. No other test here would show it: they only assert
    /// that the counter reaches zero in the end, which it still would.
    ///
    /// The test asserts that the drain takes at least one delay. That has no
    /// upper bound, so a slow runner cannot fail it. The delay is set far above
    /// the production 25ms, so that a loaded runner cannot take that long
    /// without the retry.
    #[tokio::test]
    async fn the_exit_gate_is_held_across_the_trim_retry() -> anyhow::Result<()> {
        let (_dir, engine) = test_engine()?;
        let (bg, rs) = bg_state(&engine);
        let a = addr("t");

        // Two cache entries put the trim over its `keep = 1` budget, so that it
        // reaches the lock. The count before the lock returns early for a target
        // with nothing to delete.
        //
        // `exists` below waits for each write to land. `writer` hands the bytes
        // to the sqlite write-behind queue, and the batch enumerates on a read
        // connection that does not wait for that queue. Without the wait, the
        // batch can see *one* revision, which is within budget. It then ends in
        // a few ms without asking for the lock, and this test fails for a reason
        // it does not check.
        for hashin in ["h1", "h2"] {
            let mut w = engine
                .local_cache
                .writer(&a, hashin, crate::engine::local_cache::MANIFEST_V1)
                .expect("manifest writer");
            std::io::Write::write_all(&mut w, b"x").expect("write");
            w.commit().expect("commit");
            assert!(
                engine
                    .local_cache
                    .exists(&a, hashin, crate::engine::local_cache::MANIFEST_V1)
                    .expect("exists"),
                "revision {hashin} must have landed before the batch enumerates",
            );
        }

        // Held for the whole batch: every pass finds the lock taken, so the batch
        // always reaches its one delay and waits it out.
        let _held = engine
            .result_lock()
            .try_lock_target(&a)
            .expect("try_lock_target")
            .expect("lock free");

        let delay = Duration::from_millis(500);
        rs.set_trim_retry_delay(delay);
        rs.defer_trim(&a, 1, "h2".to_string());

        let started = std::time::Instant::now();
        drop(rs);
        wait_drained(&bg).await;

        assert!(
            started.elapsed() >= delay,
            "the slot was released before the delayed attempt could have run: {:?}",
            started.elapsed(),
        );
        Ok(())
    }

    /// A request that never wrote a cacheable revision must not enqueue anything.
    #[tokio::test]
    async fn no_deferred_trim_means_no_background_work() -> anyhow::Result<()> {
        use std::sync::atomic::Ordering;

        let (_dir, engine) = test_engine()?;
        let (bg, rs) = bg_state(&engine);
        drop(rs);
        assert_eq!(bg.load(Ordering::Acquire), 0);
        Ok(())
    }

    /// The `heph gc` sweep suppresses the trims of the state it resolves with in
    /// its first phase. The sweep does the trim itself, and a background trim
    /// would race the write locks of its second phase.
    #[tokio::test]
    async fn suppressed_request_records_no_trims() -> anyhow::Result<()> {
        use std::sync::atomic::Ordering;

        let (_dir, engine) = test_engine()?;
        let (bg, rs) = bg_state(&engine);
        rs.suppress_deferred_trims();
        rs.defer_trim(&addr("t"), 1, "h1".to_string());
        drop(rs);
        assert_eq!(
            bg.load(Ordering::Acquire),
            0,
            "a suppressed request must enqueue nothing"
        );
        Ok(())
    }

    /// Dropping the engine before the request must release the batch rather than
    /// enqueue work that can never run.
    #[tokio::test]
    async fn engine_dropped_first_discards_the_batch() -> anyhow::Result<()> {
        use std::sync::atomic::Ordering;

        let (_dir, engine) = test_engine()?;
        let (bg, rs) = bg_state(&engine);
        rs.defer_trim(&addr("t"), 1, "h1".to_string());
        drop(engine);
        drop(rs);
        assert_eq!(
            bg.load(Ordering::Acquire),
            0,
            "no slot may be left outstanding when the engine is gone"
        );
        Ok(())
    }

    /// Speculative states are counted while alive, so that a test can observe "at
    /// most one speculative chain at a time".
    ///
    /// The `MatchShrug` arm of `Engine::query` resolves candidates on a
    /// speculative state. Its cycle check walks the breadcrumbs of one chain
    /// instead of the shared `DepDag`, which is sound for only one chain at a
    /// time. One walk never overlaps itself, but nothing in the code stops two
    /// walks on one request. So `heph validate` awaits its three walks one at a
    /// time (`src/commands/validate.rs`).
    #[test]
    fn speculative_states_are_counted_while_alive() -> anyhow::Result<()> {
        let (_dir, engine) = test_engine()?;
        let root = engine.new_state();
        assert_eq!(root.speculative_live(), 0, "no chain to begin with");

        {
            let a = root.speculative();
            assert_eq!(root.speculative_live(), 1);
            {
                // Two at once is the error that the counter exists to show.
                let b = root.speculative();
                assert_eq!(
                    root.speculative_live(),
                    2,
                    "overlapping chains must be visible, not silent"
                );
                drop(b);
            }
            assert_eq!(root.speculative_live(), 1, "the inner chain released");
            drop(a);
        }
        assert_eq!(root.speculative_live(), 0, "every chain released");

        // Sequential use, as in `validate`, never exceeds one.
        for _ in 0..3 {
            let s = root.speculative();
            assert_eq!(root.speculative_live(), 1);
            drop(s);
        }
        assert_eq!(root.speculative_live(), 0);

        // A child of an ordinary state is not counted.
        let child = root.with_parent(addr("a"));
        assert_eq!(root.speculative_live(), 0, "ordinary states are not chains");
        drop(child);

        // States forked under a look count as that one look, until all of them end.
        let look = root.speculative();
        let (one, other) = (look.with_parent(addr("a")), look.with_parent(addr("b")));
        assert_eq!(root.speculative_live(), 1);
        drop((look, one));
        assert_eq!(root.speculative_live(), 1);
        drop(other);
        assert_eq!(root.speculative_live(), 0);
        Ok(())
    }

    #[test]
    fn test_dep_dag_acyclic() {
        let mut dag = DepDag::new();
        assert!(dag.add_dep(&addr("a"), &addr("b")).is_ok());
        assert!(dag.add_dep(&addr("b"), &addr("c")).is_ok());
    }

    #[test]
    fn test_dep_dag_direct_cycle() {
        let mut dag = DepDag::new();
        assert!(dag.add_dep(&addr("a"), &addr("b")).is_ok());
        assert!(dag.add_dep(&addr("b"), &addr("a")).is_err());
    }

    #[test]
    fn test_dep_dag_indirect_cycle() {
        let mut dag = DepDag::new();
        assert!(dag.add_dep(&addr("a"), &addr("b")).is_ok());
        assert!(dag.add_dep(&addr("b"), &addr("c")).is_ok());
        assert!(dag.add_dep(&addr("c"), &addr("a")).is_err());
    }

    #[test]
    fn test_dep_dag_self_loop() {
        let mut dag = DepDag::new();
        let a = addr("a");
        assert!(dag.add_dep(&a, &a).is_err());
    }

    /// Listeners that stopped waiting do not accumulate, and to drop them loses
    /// none that still waits.
    #[test]
    fn listeners_that_left_are_forgotten_and_the_live_ones_told() {
        let mut dag = DepDag::new();
        let mut live = subscribe(&mut dag, "t");
        for _ in 0..10_000 {
            drop(subscribe(&mut dag, "t"));
        }
        let kept: usize = dag.mark_listeners.values().map(Vec::len).sum();
        assert!(kept <= 16, "{kept} listeners kept for one that waits");
        dag.add_graph_root(&addr("t"));
        assert_eq!(live.try_recv().expect("told").name, "t");
    }

    /// The name of the root that needs `target` right now, if any.
    fn needed_by(dag: &mut DepDag, target: &str) -> Option<String> {
        match dag.listen(&addr(target)) {
            Needed::By(root) => Some(root.name.clone()),
            Needed::NotYet(_) => None,
        }
    }

    fn subscribe(dag: &mut DepDag, target: &str) -> tokio::sync::oneshot::Receiver<Addr> {
        match dag.listen(&addr(target)) {
            Needed::NotYet(rx) => rx,
            Needed::By(root) => panic!("{target} is already needed by {root}"),
        }
    }

    /// The first `listen` finds, transitively, the roots and edges recorded
    /// before it. A node that no root reaches is not marked.
    #[test]
    fn a_root_recorded_before_the_first_listen_marks_what_it_reaches() -> anyhow::Result<()> {
        let mut dag = DepDag::new();
        dag.add_dep(&addr("root"), &addr("mid"))?;
        dag.add_graph_root(&addr("root"));
        dag.add_dep(&addr("mid"), &addr("leaf"))?;
        dag.add_dep(&addr("top"), &addr("root"))?;
        assert!(dag.needed.is_none(), "nothing computed until asked");
        assert_eq!(needed_by(&mut dag, "leaf").as_deref(), Some("root"));
        assert_eq!(needed_by(&mut dag, "root").as_deref(), Some("root"));
        assert_eq!(needed_by(&mut dag, "top"), None, "a consumer of the root");
        assert_eq!(needed_by(&mut dag, "unknown"), None);
        Ok(())
    }

    /// A root recorded after the first `listen` fires the listeners of every
    /// node it reaches, and only those. Each listener gets the root.
    #[test]
    fn a_root_recorded_after_the_first_listen_fires_the_listeners() -> anyhow::Result<()> {
        let mut dag = DepDag::new();
        dag.add_dep(&addr("root"), &addr("mid"))?;
        dag.add_dep(&addr("mid"), &addr("leaf"))?;
        let mut leaf = subscribe(&mut dag, "leaf");
        let mut leaf_again = subscribe(&mut dag, "leaf");
        let mut other = subscribe(&mut dag, "other");
        assert!(leaf.try_recv().is_err());
        dag.add_graph_root(&addr("root"));
        assert_eq!(leaf.try_recv()?.name, "root");
        assert_eq!(leaf_again.try_recv()?.name, "root", "every listener");
        assert!(other.try_recv().is_err(), "nothing needs it");
        assert_eq!(needed_by(&mut dag, "leaf").as_deref(), Some("root"));
        Ok(())
    }

    /// An edge out of a marked node marks its target and every node that target
    /// reaches. That includes nodes added to the graph after the marks were
    /// computed.
    #[test]
    fn an_edge_added_later_fires_the_listeners() -> anyhow::Result<()> {
        let mut dag = DepDag::new();
        dag.add_graph_root(&addr("root"));
        let mut leaf = subscribe(&mut dag, "leaf");
        dag.add_dep(&addr("new"), &addr("leaf"))?;
        assert!(leaf.try_recv().is_err(), "an unmarked node's edge");
        dag.add_dep(&addr("root"), &addr("new"))?;
        assert_eq!(leaf.try_recv()?.name, "root");
        Ok(())
    }

    /// A node keeps the first root that reached it. A second root still marks
    /// the nodes that only it reaches.
    #[test]
    fn a_marked_node_keeps_its_root() -> anyhow::Result<()> {
        let mut dag = DepDag::new();
        dag.add_graph_root(&addr("first"));
        dag.add_dep(&addr("first"), &addr("shared"))?;
        assert_eq!(needed_by(&mut dag, "shared").as_deref(), Some("first"));
        let mut own = subscribe(&mut dag, "own");
        dag.add_dep(&addr("second"), &addr("shared"))?;
        dag.add_dep(&addr("second"), &addr("own"))?;
        dag.add_graph_root(&addr("second"));
        assert_eq!(needed_by(&mut dag, "shared").as_deref(), Some("first"));
        assert_eq!(own.try_recv()?.name, "second");
        Ok(())
    }

    /// An edge the cycle check refuses marks nothing.
    #[test]
    fn a_rejected_edge_marks_nothing() -> anyhow::Result<()> {
        let mut dag = DepDag::new();
        dag.add_dep(&addr("a"), &addr("root"))?;
        dag.add_graph_root(&addr("root"));
        assert_eq!(needed_by(&mut dag, "a"), None);
        assert!(dag.add_dep(&addr("root"), &addr("a")).is_err());
        assert_eq!(needed_by(&mut dag, "a"), None);
        Ok(())
    }

    /// What a speculative build waits on is recorded as roots, with no edge, so
    /// the shared cycle check does not see it. A candidate that is only
    /// inspected (`speculative`), under such a build or not, is not recorded at
    /// all.
    #[test]
    fn a_speculative_build_records_roots_and_no_edges() -> anyhow::Result<()> {
        let (_dir, engine) = test_engine()?;
        let root = engine.new_state();
        let spec = root.speculative();
        spec.with_parent(addr("candidate"))
            .track_dep(&addr("inspected"))?;
        spec.for_build(addr("uncredentialed"), false)
            .track_dep(&addr("inspected"))?;

        let build = spec.for_build(addr("built"), true);
        build.track_dep(&addr("dep"))?;
        build
            .with_skip_provider("p")
            .with_parent(addr("dep"))
            .track_dep(&addr("dep_of_dep"))?;
        build
            .speculative()
            .with_parent(addr("candidate"))
            .track_dep(&addr("inspected"))?;
        root.for_build(addr("real"), true)
            .track_dep(&addr("real_dep"))?;

        let mut dag = root.data.dep_dag.lock();
        assert_eq!(needed_by(&mut dag, "dep").as_deref(), Some("dep"));
        assert_eq!(
            needed_by(&mut dag, "dep_of_dep").as_deref(),
            Some("dep_of_dep")
        );
        assert_eq!(needed_by(&mut dag, "inspected"), None);
        assert_eq!(needed_by(&mut dag, "real_dep"), None, "an edge, no root");
        // If `built → dep` were an edge, this would close a cycle.
        dag.add_dep(&addr("dep"), &addr("built"))?;
        Ok(())
    }

    fn cycle() -> anyhow::Error {
        CycleError {
            path: vec![addr("a"), addr("b"), addr("a")],
        }
        .into()
    }

    /// One memo cell asked for through [`RequestState::memoized`], and how
    /// many times it was computed.
    struct Cell {
        memo: Memoizer<&'static str, Result<(), ArcErr>>,
        runs: Arc<std::sync::atomic::AtomicUsize>,
    }

    impl Cell {
        fn new() -> Self {
            Self {
                memo: Memoizer::with_tag_task("test", tokio::runtime::Handle::current()),
                runs: Arc::default(),
            }
        }

        fn runs(&self) -> usize {
            self.runs.load(Ordering::SeqCst)
        }

        /// Ask under `rs`, with a computation that ends in `found`'s error
        /// once it returns. The time is bounded, so a call that asks again
        /// without end fails the test.
        async fn ask<Fut>(
            &self,
            rs: &RequestState,
            found: impl Fn() -> Fut + Clone + Send + 'static,
        ) -> Result<(), ArcErr>
        where
            Fut: Future<Output = anyhow::Result<()>> + Send + 'static,
        {
            let asked = rs.memoized(&self.memo, "cell", || {
                let (runs, found) = (Arc::clone(&self.runs), found.clone());
                move || async move {
                    runs.fetch_add(1, Ordering::SeqCst);
                    found().await
                }
            });
            tokio::time::timeout(Duration::from_secs(20), Box::pin(asked))
                .await
                .expect("computes for ever")
        }

        async fn ask_cyclic(&self, rs: &RequestState) -> bool {
            let res = self.ask(rs, || async { Err(cycle()) }).await;
            res.is_err_and(|e| hcore::hmemoizer::find::<CycleError>(&e).is_some())
        }
    }

    /// A cycle found under a look holds for that look and the looks made inside
    /// it. It does not hold for a look beside it, or for the look around it.
    #[tokio::test]
    async fn a_looks_cycle_is_the_answer_of_the_looks_inside_it_only() -> anyhow::Result<()> {
        let (_dir, engine) = test_engine()?;
        let root = engine.new_state();
        let outer = root.speculative();
        // A state forked from a look is still part of that look.
        let inner = outer.with_parent(addr("t")).speculative();
        let beside = root.speculative();

        let cell = Cell::new();
        assert!(cell.ask_cyclic(&outer).await);
        assert!(cell.ask_cyclic(&outer.with_parent(addr("t"))).await);
        assert!(cell.ask_cyclic(&inner).await);
        assert_eq!(cell.runs(), 1, "the outer look's cycle is the inner's");
        assert!(cell.ask_cyclic(&beside).await);
        assert_eq!(cell.runs(), 2, "and not the one's beside it");

        let cell = Cell::new();
        assert!(cell.ask_cyclic(&inner).await);
        assert!(cell.ask_cyclic(&outer).await);
        assert_eq!(cell.runs(), 2, "the inner look's cycle is not the outer's");

        // Computed again, with a value. Every state then gets that value.
        cell.ask(&root, || async { Ok(()) })
            .await
            .map_err(hcore::hmemoizer::unwrap_arc_err)?;
        assert!(!cell.ask_cyclic(&beside).await);
        assert_eq!(cell.runs(), 3);
        Ok(())
    }

    /// A probe does not accept the cycle of any other look, not even of a look
    /// around it. It shares its own cycles with what it resolves.
    #[tokio::test]
    async fn a_probe_meets_every_cycle_itself() -> anyhow::Result<()> {
        let (_dir, engine) = test_engine()?;
        let outer = engine.new_state().speculative();
        let probe = outer.with_parent(addr("t")).probe();
        let cell = Cell::new();
        assert!(cell.ask_cyclic(&outer).await);
        assert!(cell.ask_cyclic(&probe).await);
        assert_eq!(cell.runs(), 2, "found again");
        assert!(cell.ask_cyclic(&probe.with_parent(addr("c"))).await);
        assert!(cell.ask_cyclic(&probe.speculative()).await);
        assert_eq!(cell.runs(), 2, "once");
        Ok(())
    }

    /// A provider with a cache of its own can keep a failure that a probe met,
    /// and fail a cell with it. That failure is then the cell's answer. Without
    /// this, the cell would be computed again without end, because each result
    /// has the probe's mark.
    #[tokio::test]
    async fn a_kept_failure_of_a_probe_is_an_answer() -> anyhow::Result<()> {
        let (_dir, engine) = test_engine()?;
        let root = engine.new_state();
        let failed = || async {
            let both = ["one", "two"].map(|e| anyhow::anyhow!(e));
            Err(MultiError(Vec::from(both)).into())
        };
        let probed = Cell::new().ask(&root.probe(), failed).await;
        let kept = probed.expect_err("it failed");
        assert!(root.is_others_cycle(&kept), "it has the probe's mark");

        for rs in [&root, &root.speculative()] {
            let cell = Cell::new();
            let (runs, kept) = (Arc::clone(&cell.runs), Arc::clone(&kept));
            let again = move || {
                let (runs, kept) = (Arc::clone(&runs), Arc::clone(&kept));
                async move {
                    anyhow::ensure!(runs.load(Ordering::SeqCst) < 10, "computed for ever");
                    Err(hcore::hmemoizer::unwrap_arc_err(kept))
                }
            };
            assert!(cell.ask(rs, again).await.is_err());
            assert_eq!(cell.runs(), 1);
        }
        Ok(())
    }

    /// `asks` looks at `seen`, and `built` is built for `seen`. The query of
    /// `built` probes.
    #[tokio::test]
    async fn a_probe_tells_whose_look_its_cycles_go_through() -> anyhow::Result<()> {
        let (_dir, engine) = test_engine()?;
        let look = engine
            .new_state()
            .for_build(addr("asks"), false)
            .undecided_look();
        let built = look
            .with_parent(addr("seen"))
            .for_build(addr("built"), false);
        let through = |meet: &dyn Fn(&RequestState)| {
            let probe = built.probe();
            meet(&probe.with_parent(addr("match")));
            probe.rings().1
        };
        let dep = |rs: &RequestState, a: &str| drop(rs.track_dep(&addr(a)));

        assert!(!through(&|_| {}), "no cycle");
        assert!(through(&|rs| dep(rs, "asks")));
        // A cycle that does not go through the look, alone or together with one
        // that does.
        assert!(!through(&|rs| dep(rs, "built")));
        assert!(!through(&|rs| {
            dep(rs, "asks");
            dep(rs, "built");
        }));
        // A cycle that a build met, directly or below it.
        assert!(!through(&|rs| drop(rs.track_build(&addr("asks")))));
        assert!(!through(&|rs| dep(&rs.for_build(addr("x"), false), "asks")));
        // A cycle that a query below the probe met belongs to that query.
        assert!(!through(&|rs| dep(&rs.speculative(), "asks")));

        // With one more look between the probe and the look of `asks`, the cycle
        // does not count.
        let further = built.undecided_look().with_parent(addr("seen2"));
        let probe = further.probe();
        dep(&probe.with_parent(addr("match")), "asks");
        assert!(!probe.rings().1);
        Ok(())
    }

    #[tokio::test]
    async fn a_look_is_handed_up_only_while_it_is_open() -> anyhow::Result<()> {
        let (_dir, engine) = test_engine()?;
        let root = engine.new_state();
        let closed = root.speculative();
        closed.hand_up();
        assert!(!closed.under_handed_look());

        let look = root.undecided_look();
        let below = look.with_parent(addr("t")).speculative();
        assert!(look.look_is_open() && !below.look_is_open());
        look.with_parent(addr("t")).hand_up();
        assert!(below.under_handed_look(), "whatever is under it");
        assert!(!root.under_handed_look());
        assert_eq!(look.settle_look(), LookState::HandedUp);
        below.redo_looks();
        assert_eq!(look.settle_look(), LookState::Redo);
        assert!(below.under_handed_look(), "until it is made anew");

        let settled = root.undecided_look();
        settled.settle_look();
        settled.hand_up();
        assert!(!settled.under_handed_look(), "decided before");
        Ok(())
    }

    /// One target has two scopes, one withheld and one that ends well, in either
    /// order. A third scope takes the withheld one over, or there is none. In
    /// every case there are as many ends as starts, and only what was built ends
    /// as built.
    #[tokio::test]
    async fn a_withheld_scope_ends_once() -> anyhow::Result<()> {
        use crate::engine::event::{BuildEventKind, emit_scope_with};
        let (_dir, engine) = test_engine()?;
        for (withheld_first, again) in [(true, true), (true, false), (false, true), (false, false)]
        {
            let (tx, mut events) = tokio::sync::mpsc::unbounded_channel();
            let rs = engine.new_state_with_events(true, Some(tx));
            let gates = [(); 2].map(|()| Arc::new(tokio::sync::Semaphore::new(0)));
            let scope = |withhold: bool, gate: &Arc<tokio::sync::Semaphore>| {
                let (rs, end_rs, gate) = (Arc::clone(&rs), Arc::clone(&rs), Arc::clone(gate));
                let start =
                    (!rs.take_over_withheld(&addr("t"))).then(|| BuildEventKind::ResultStart {
                        addr: addr("t").format(),
                    });
                let end = move |_| {
                    if withhold {
                        end_rs.withhold_end(addr("t"));
                        return None;
                    }
                    Some(crate::engine::result::bare_end(addr("t"), None))
                };
                async move {
                    let run = async { gate.acquire().await.map(drop).map_err(Into::into) };
                    let plain = |e| (e, None::<std::future::Ready<()>>);
                    emit_scope_with(&rs, start, end, plain, run).await
                }
            };
            let mut first = Box::pin(scope(withheld_first, &gates[0]));
            let mut second = Box::pin(scope(!withheld_first, &gates[1]));
            assert!(futures::poll!(first.as_mut()).is_pending());
            assert!(futures::poll!(second.as_mut()).is_pending());
            gates[0].add_permits(1);
            first.await?;
            gates[1].add_permits(1);
            second.await?;
            if again {
                scope(false, &gates[0]).await?;
            }
            drop(rs);

            let (mut starts, mut built, mut neither) = (0, 0, 0);
            while let Ok(event) = events.try_recv() {
                match event.kind {
                    BuildEventKind::ResultStart { .. } => starts += 1,
                    BuildEventKind::ResultEnd { error: None, .. } => built += 1,
                    BuildEventKind::ResultEnd {
                        cancelled: true,
                        duplicate: true,
                        ..
                    } => neither += 1,
                    _ => {}
                }
            }
            let want = if again { (2, 2, 0) } else { (2, 1, 1) };
            assert_eq!((starts, built, neither), want, "{withheld_first}, {again}");
        }
        Ok(())
    }

    /// A probe must find every cycle, so it does not fail fast. A build or
    /// another look under it does.
    #[tokio::test]
    async fn a_probe_does_not_stop_at_the_first_failure() -> anyhow::Result<()> {
        let (_dir, engine) = test_engine()?;
        let probe = engine.new_state().probe();
        assert!(!probe.fail_fast());
        assert!(!probe.with_parent(addr("t")).fail_fast());
        assert!(probe.for_build(addr("t"), false).fail_fast());
        assert!(probe.speculative().fail_fast());
        Ok(())
    }

    /// A cell computed under no look can fail with a cycle found under a look.
    /// It then has its own mark on top, so its answer holds for every state.
    #[tokio::test]
    async fn the_mark_of_the_cell_itself_counts_not_one_inside_it() -> anyhow::Result<()> {
        let (_dir, engine) = test_engine()?;
        let root = engine.new_state();
        let (look, other) = (root.speculative(), root.speculative());

        let under_look = || mark_cycle(cycle(), look.speculative.clone());
        assert!(!look.is_others_cycle(&under_look()));
        assert!(root.is_others_cycle(&under_look()));
        assert!(other.is_others_cycle(&under_look()));

        let under_none = mark_cycle(under_look(), None);
        for rs in [&root, &look, &other] {
            assert!(!rs.is_others_cycle(&under_none));
        }
        // With the mark of one look over the mark of another, the outer one
        // decides.
        let under_other = mark_cycle(under_look(), other.speculative.clone());
        assert!(!other.is_others_cycle(&under_other));
        assert!(look.is_others_cycle(&under_other));

        // Only a cycle is marked, and only one that was found under a look.
        let marked = |e: &anyhow::Error| hcore::hmemoizer::find::<FoundUnder>(e).is_some();
        assert!(marked(&under_look()));
        assert!(!marked(&mark_cycle(cycle(), None)));
        let failed = mark_cycle(anyhow::anyhow!("failed"), look.speculative.clone());
        assert!(!marked(&failed));

        // The same through the cells.
        let (outside, inside) = (Cell::new(), Arc::new(Cell::new()));
        let through_look = {
            let (inside, look) = (Arc::clone(&inside), Arc::clone(&look));
            move || {
                let (inside, look) = (Arc::clone(&inside), Arc::clone(&look));
                async move {
                    inside
                        .ask(&look, || async { Err(cycle()) })
                        .await
                        .map_err(hcore::hmemoizer::unwrap_arc_err)
                }
            }
        };
        assert!(outside.ask(&root, through_look).await.is_err());
        assert!(outside.ask_cyclic(&other).await);
        assert_eq!(outside.runs(), 1);
        Ok(())
    }

    /// A caller that joined a look's cell before the cell failed computes its own
    /// answer. A caller that finds the failure afterwards does the same.
    #[tokio::test]
    async fn a_caller_that_joined_a_looks_cell_computes_its_own() -> anyhow::Result<()> {
        let (_dir, engine) = test_engine()?;
        let root = engine.new_state();
        let look = root.speculative();
        let gate = Arc::new(tokio::sync::Semaphore::new(0));
        let cell = Cell::new();

        let held = {
            let gate = Arc::clone(&gate);
            move || {
                let gate = Arc::clone(&gate);
                async move {
                    drop(gate.acquire().await?);
                    Err(cycle())
                }
            }
        };
        let mut looking = Box::pin(cell.ask(&look, held));
        assert!(futures::poll!(looking.as_mut()).is_pending());
        let mut joined = Box::pin(cell.ask(&root, || async { Ok(()) }));
        assert!(futures::poll!(joined.as_mut()).is_pending());
        assert_eq!(cell.runs(), 1, "one cell, joined");

        gate.add_permits(1);
        let (looked, joined) = tokio::join!(looking, joined);
        assert!(looked.is_err(), "the look's answer is its cycle");
        joined.map_err(hcore::hmemoizer::unwrap_arc_err)?;
        assert_eq!(cell.runs(), 2);
        Ok(())
    }

    /// The caller's own computation finds a cycle of the graph itself again. It
    /// returns the cycle after that one computation, and the request keeps it.
    #[tokio::test]
    async fn a_genuine_cycle_is_returned_after_one_more_computation() -> anyhow::Result<()> {
        let (_dir, engine) = test_engine()?;
        let root = engine.new_state();
        let look = root.speculative();
        let cell = Cell::new();
        assert!(cell.ask_cyclic(&look).await);
        assert!(cell.ask_cyclic(&root).await);
        assert_eq!(cell.runs(), 2);
        assert!(cell.ask_cyclic(&root).await);
        assert!(cell.ask_cyclic(&look).await);
        assert_eq!(cell.runs(), 2, "found under no look: everybody's");
        Ok(())
    }

    /// The state of a closure walk carries only the skipped providers of the
    /// state that started it. It does not count as a speculative state.
    #[test]
    fn a_closure_walks_state_carries_only_its_starters_skipped_providers() -> anyhow::Result<()> {
        let (_dir, engine) = test_engine()?;
        let root = engine.new_state();
        let credential = addr("credential");
        let weak = root
            .speculative()
            .with_skip_provider("p")
            .for_cache_fetch(&addr("other"))
            .for_build(addr("t"), true)
            .for_closure_walk(&credential);
        let live = root.speculative_live();
        let walk = weak.upgrade().ok_or_else(|| anyhow::anyhow!("gone"))?;
        assert_eq!(*walk.skip_providers, HashSet::from(["p".to_string()]));
        assert!(walk.speculative.is_none() && !walk.speculative_build);
        assert!(walk.fetch_scope().is_none());
        assert!(walk.parent().is_none());
        assert!(walk.under_closure_walk(&credential));
        drop(walk);
        assert_eq!(root.speculative_live(), live);
        Ok(())
    }

    fn cycle_names(e: &CycleError) -> Vec<String> {
        e.path.iter().map(|a| a.name.clone()).collect()
    }

    /// The rejection names the whole cycle, from the edge's target, along a
    /// shortest path: the side branch `b → x → y → d` is not taken.
    #[test]
    fn dep_dag_cycle_names_the_whole_shortest_path() {
        let mut dag = DepDag::new();
        for (f, t) in [
            ("a", "b"),
            ("b", "x"),
            ("x", "y"),
            ("y", "d"),
            ("b", "c"),
            ("c", "d"),
        ] {
            assert!(dag.add_dep(&addr(f), &addr(t)).is_ok(), "{f} → {t}");
        }
        let Err(e) = dag.add_dep(&addr("d"), &addr("b")) else {
            panic!("d → b closes a cycle");
        };
        assert_eq!(cycle_names(&e), ["b", "c", "d", "b"]);
        let Err(e) = dag.add_dep(&addr("a"), &addr("a")) else {
            panic!("a self-cycle");
        };
        assert_eq!(cycle_names(&e), ["a", "a"]);
    }

    /// A speculative state names the cycle from its breadcrumbs.
    #[test]
    fn speculative_cycle_names_the_breadcrumbs() -> anyhow::Result<()> {
        let (_dir, engine) = test_engine()?;
        let rs = engine
            .new_state()
            .speculative()
            .with_parent(addr("a"))
            .with_parent(addr("b"))
            .with_parent(addr("c"));
        let Err(e) = rs.track_dep(&addr("b")) else {
            panic!("c → b closes a cycle");
        };
        assert_eq!(cycle_names(&e), ["b", "c", "b"]);
        Ok(())
    }

    #[test]
    fn test_dep_dag_duplicate_edge_idempotent() {
        let mut dag = DepDag::new();
        let a = addr("a");
        let b = addr("b");
        assert!(dag.add_dep(&a, &b).is_ok());
        assert!(dag.add_dep(&a, &b).is_ok());
    }

    /// `track_dep` answers a repeated edge from the per-state `tracked` set
    /// instead of the shared `DepDag`. So that set must hold only edges that the
    /// DAG accepted. Otherwise a cycle would be rejected once and accepted on
    /// every later attempt.
    #[test]
    fn track_dep_caches_accepted_edges_but_never_rejected_ones() -> anyhow::Result<()> {
        let (_dir, engine) = test_engine()?;
        let root = engine.new_state();

        let a = addr("a");
        let b = addr("b");

        // From A: A→B is accepted, and repeats stay accepted. `link`,
        // `collect_transitive_deps` and `inputs_result_meta` each offer it once.
        let from_a = root.with_parent(a.clone());
        for _ in 0..3 {
            assert!(from_a.track_dep(&b).is_ok(), "A→B must stay accepted");
        }

        // From B: B→A closes the cycle. It must be rejected every time: a
        // rejection recorded in `tracked` would read as "already tracked".
        let from_b = root.with_parent(b.clone());
        for i in 0..3 {
            assert!(
                from_b.track_dep(&a).is_err(),
                "B→A closes a cycle and must stay rejected (attempt {i})"
            );
        }

        // A self-loop is rejected before the DAG records anything, so it must
        // not be recorded as accepted either.
        for i in 0..3 {
            assert!(
                from_a.track_dep(&a).is_err(),
                "A→A is a self-loop and must stay rejected (attempt {i})"
            );
        }
        Ok(())
    }

    /// What a target only looks at is not its dep, so an edge the other way
    /// closes no cycle.
    #[test]
    fn a_looks_edge_closes_no_cycle_with_a_dep_the_other_way() -> anyhow::Result<()> {
        let (_dir, engine) = test_engine()?;
        let root = engine.new_state();
        let [a, b] = ["a", "b"].map(addr);
        root.with_parent(a.clone()).speculative().track_dep(&b)?;
        root.with_parent(b).track_dep(&a)?;
        Ok(())
    }

    #[test]
    fn test_dep_dag_rejected_edge_is_not_recorded() {
        // The membership index must hold only edges that `add_dep` committed. If
        // an edge rejected for a cycle were recorded, the second attempt would
        // short-circuit to Ok and the cycle would be accepted.
        let mut dag = DepDag::new();
        let a = addr("a");
        let b = addr("b");
        let c = addr("c");
        assert!(dag.add_dep(&a, &b).is_ok());
        assert!(dag.add_dep(&b, &c).is_ok());

        for _ in 0..3 {
            assert!(
                dag.add_dep(&c, &a).is_err(),
                "a rejected edge must stay rejected on every retry"
            );
        }
        // Self-loops return earlier, at `f == t`. They must not be recorded
        // either.
        for _ in 0..3 {
            assert!(dag.add_dep(&a, &a).is_err());
        }

        // A rejection must also leave the ordering usable. It returns from inside
        // the δ⁺ walk, before any `ord` is rewritten, so a later valid reorder
        // must still produce a topological order. If a rejection corrupted
        // `ord`, the only symptom would be a wrong verdict on some unrelated
        // later edge.
        let d = addr("d");
        assert!(dag.add_dep(&d, &a).is_ok());
        let (ai, bi, ci, di) = (idx(&dag, &a), idx(&dag, &b), idx(&dag, &c), idx(&dag, &d));
        assert!(dag.ord[di] < dag.ord[ai]);
        assert!(dag.ord[ai] < dag.ord[bi]);
        assert!(dag.ord[bi] < dag.ord[ci]);
    }

    #[test]
    fn test_dep_dag_duplicate_check_does_not_scan_adjacency_lists() {
        // White-box: the check for an edge already present must read the
        // membership index, not the adjacency lists. The test empties the lists
        // directly, and a known edge must not look new after that. A
        // `succ[f].contains(&t)` scan would miss, take the forward branch, and
        // push into both lists again.
        let mut dag = DepDag::new();
        let hub = addr("hub");
        let leaf = addr("leaf");
        assert!(dag.add_dep(&hub, &leaf).is_ok());

        let (hi, li) = (idx(&dag, &hub), idx(&dag, &leaf));
        dag.succ[hi].clear();
        dag.pred[li].clear();
        assert!(dag.add_dep(&hub, &leaf).is_ok());
        assert!(
            dag.succ[hi].is_empty() && dag.pred[li].is_empty(),
            "duplicate add must neither scan nor re-push the adjacency lists"
        );
    }

    #[test]
    fn test_dep_dag_wide_node_repeat_edges_never_rescan() {
        // The transparent-group re-inline (`result.rs`, before
        // `mem_result.once`) re-walks a group's whole dep list once per parent
        // that reaches it, so the same D edges are offered many times. Each
        // repeat offer must be answered from the membership index alone.
        //
        // The test measures no time: it empties `succ[hub]` between the passes.
        // An implementation that scans the adjacency list then misses, takes the
        // forward branch, and rebuilds the list to D entries. D is wide enough to
        // look like such a group, and small enough to keep the test cheap.
        const D: usize = 2_000;

        let hub = addr("hub");
        let leaves: Vec<Addr> = (0..D).map(|i| addr(&format!("wide_leaf{i}"))).collect();

        let mut dag = DepDag::new();
        for leaf in &leaves {
            dag.add_dep(&hub, leaf).unwrap();
        }
        let hi = idx(&dag, &hub);
        assert_eq!(dag.succ[hi].len(), D);

        dag.succ[hi].clear();
        for leaf in &leaves {
            dag.add_dep(&hub, leaf).unwrap();
        }
        assert!(
            dag.succ[hi].is_empty(),
            "re-offering {D} known edges rescanned (and rebuilt) the adjacency list"
        );
    }

    #[test]
    fn test_dep_dag_pk_reorder() {
        // Insert a→c, then b→c, then b→a. The last edge forces a reorder, because
        // b was inserted after a but must precede it.
        let mut dag = DepDag::new();
        let a = addr("a");
        let b = addr("b");
        let c = addr("c");
        assert!(dag.add_dep(&a, &c).is_ok());
        assert!(dag.add_dep(&b, &c).is_ok());
        assert!(dag.add_dep(&b, &a).is_ok());

        let (ai, bi, ci) = (idx(&dag, &a), idx(&dag, &b), idx(&dag, &c));
        assert!(dag.ord[bi] < dag.ord[ai]);
        assert!(dag.ord[ai] < dag.ord[ci]);
        assert!(dag.ord[bi] < dag.ord[ci]);

        // b→a was committed through the reorder branch, the second of
        // `add_dep`'s two commit sites. A repeat offer must short-circuit on the
        // membership index, exactly like a forward-path edge. After the reorder,
        // ord[b] < ord[a] holds. So a repeat offer that missed the index would
        // take the forward branch and push a duplicate into both adjacency
        // lists. Nothing else would show that, because a duplicate only costs an
        // extra visit in the δ walks.
        let (succ_b, pred_a) = (dag.succ[bi].len(), dag.pred[ai].len());
        for _ in 0..3 {
            assert!(dag.add_dep(&b, &a).is_ok());
        }
        assert_eq!(dag.succ[bi].len(), succ_b);
        assert_eq!(dag.pred[ai].len(), pred_a);

        // The same white-box check as for the forward path: with the lists
        // emptied, the index must still answer for an edge that the reorder
        // branch committed.
        dag.succ[bi].clear();
        dag.pred[ai].clear();
        assert!(dag.add_dep(&b, &a).is_ok());
        assert!(dag.succ[bi].is_empty() && dag.pred[ai].is_empty());
    }

    /// `ord` is a permutation of the node indices and orders every committed
    /// edge forwards.
    fn assert_topological(dag: &DepDag) {
        let mut seen = vec![false; dag.ord.len()];
        for &o in &dag.ord {
            assert!(
                !std::mem::replace(&mut seen[o as usize], true),
                "ord repeats {o}"
            );
        }
        for (u, succ) in dag.succ.iter().enumerate() {
            for &v in succ {
                assert!(
                    dag.ord[u] < dag.ord[v as usize],
                    "edge {u}→{v} runs backwards: ord {} ≥ {}",
                    dag.ord[u],
                    dag.ord[v as usize]
                );
            }
        }
    }

    /// Whether `to` is reachable from `from` over committed edges.
    fn reaches(dag: &DepDag, from: u32, to: u32) -> bool {
        let mut seen = vec![false; dag.nodes.len()];
        let mut stack = vec![from];
        while let Some(n) = stack.pop() {
            if n == to {
                return true;
            }
            if !std::mem::replace(&mut seen[n as usize], true) {
                stack.extend(&dag.succ[n as usize]);
            }
        }
        false
    }

    #[test]
    fn test_dep_dag_interleaved_reorders_and_rejections_keep_a_topological_order() {
        // Back-edges, rejected cycles and forward edges are interleaved on one
        // DAG. So each reorder starts from buffers left by an earlier reorder, or
        // by a rejection that returned in the middle of a walk. The epoch starts
        // just before it wraps, so the visited marks also go through the reset.
        let names: Vec<Addr> = (0..40).map(|i| addr(&format!("n{i}"))).collect();
        let mut dag = DepDag::new();
        dag.pk.epoch = u32::MAX - 3;
        let (mut reorders, mut rejections) = (0, 0);
        let mut rng = 0x2545_f491_4f6c_dd1d_u64;
        for _ in 0..3000 {
            rng ^= rng << 13;
            rng ^= rng >> 7;
            rng ^= rng << 17;
            let (a, b) = (
                &names[(rng % 40) as usize],
                &names[((rng >> 8) % 40) as usize],
            );
            let (ai, bi) = (dag.get_or_insert(a), dag.get_or_insert(b));
            let cycle = ai == bi || reaches(&dag, bi, ai);
            let back = dag.ord[ai as usize] >= dag.ord[bi as usize];
            let res = dag.add_dep(a, b);
            assert_eq!(res.is_err(), cycle, "{a} → {b}: wrong verdict");
            if cycle {
                rejections += 1;
            } else if back {
                reorders += 1;
            }
            assert_topological(&dag);
        }
        assert!(
            reorders > 10 && rejections > 10,
            "{reorders} reorders, {rejections} rejections"
        );
        assert!(dag.pk.epoch < u32::MAX - 3, "the epoch never wrapped");
    }

    #[test]
    fn test_dep_dag_concurrent_stress() {
        // 64 threads each add 100 acyclic edges, and each also attempts the same
        // edge that closes a chain. All the acyclic inserts must succeed, and
        // the closing edge must be rejected on *every* attempt. If a rejected
        // edge were recorded in the membership index, a later attempt would
        // short-circuit to Ok and the cycle would be accepted. The attempts are
        // interleaved with 6400 concurrent inserts, which force reorders,
        // because the verdict must not depend on what else landed in between.
        use std::sync::atomic::{AtomicUsize, Ordering};

        let dag = Arc::new(Mutex::new(DepDag::new()));
        // Seed a chain a0 → a1 → ... → a9 so the closing edge a9 → a0 is a cycle.
        {
            let mut g = dag.lock();
            for i in 0..9 {
                g.add_dep(&addr(&format!("a{i}")), &addr(&format!("a{}", i + 1)))
                    .unwrap();
            }
        }
        let closing_attempts = Arc::new(AtomicUsize::new(0));
        let ok_count = Arc::new(AtomicUsize::new(0));
        let err_count = Arc::new(AtomicUsize::new(0));

        let threads: Vec<_> = (0..64)
            .map(|tid| {
                let dag = Arc::clone(&dag);
                let closing_attempts = Arc::clone(&closing_attempts);
                let ok_count = Arc::clone(&ok_count);
                let err_count = Arc::clone(&err_count);
                std::thread::spawn(move || {
                    for i in 0..100 {
                        let from = addr(&format!("t{tid}_{i}"));
                        let to = addr(&format!("t{tid}_{}", i + 1));
                        let res = dag.lock().add_dep(&from, &to);
                        assert!(res.is_ok());
                    }
                    // Every thread tries to close the seed chain into a cycle.
                    closing_attempts.fetch_add(1, Ordering::SeqCst);
                    let res = dag.lock().add_dep(&addr("a9"), &addr("a0"));
                    match res {
                        Ok(()) => ok_count.fetch_add(1, Ordering::SeqCst),
                        Err(_) => err_count.fetch_add(1, Ordering::SeqCst),
                    };
                })
            })
            .collect();
        for t in threads {
            t.join().unwrap();
        }

        assert_eq!(closing_attempts.load(Ordering::SeqCst), 64);
        assert_eq!(ok_count.load(Ordering::SeqCst), 0);
        assert_eq!(err_count.load(Ordering::SeqCst), 64);
    }

    /// Resolves each of `targets` (an address and its deps) under a state of
    /// its own, spread over `threads` threads that start together, and returns
    /// every edge's verdict.
    fn track_at_once<'a>(
        root: &Arc<RequestState>,
        targets: &'a [(Addr, Vec<Addr>)],
        threads: usize,
    ) -> Vec<(&'a Addr, &'a Addr, Result<(), CycleError>)> {
        let start = std::sync::Barrier::new(threads);
        std::thread::scope(|s| {
            let running: Vec<_> = (0..threads)
                .map(|t| {
                    let start = &start;
                    s.spawn(move || {
                        let mine: Vec<_> = targets
                            .iter()
                            .skip(t)
                            .step_by(threads)
                            .map(|(from, deps)| (from, deps, root.with_parent(from.clone())))
                            .collect();
                        let mut verdicts = Vec::new();
                        start.wait();
                        for (from, deps, state) in mine {
                            verdicts.extend(deps.iter().map(|to| (from, to, state.track_dep(to))));
                        }
                        verdicts
                    })
                })
                .collect();
            running
                .into_iter()
                .flat_map(|t| t.join().unwrap())
                .collect()
        })
    }

    /// Every edge of a cycle is offered at the same moment, each by a different
    /// thread. The one that comes last is refused, with the whole cycle, and no
    /// other is. If none were refused, the build would hang.
    #[test]
    fn a_cycle_whose_edges_arrive_at_once_loses_exactly_one() -> anyhow::Result<()> {
        let (_dir, engine) = test_engine()?;
        for (len, rounds) in [(2, 1000), (3, 500), (8, 300), (100, 50)] {
            let names: Vec<Addr> = (0..len).map(|i| addr(&format!("n{i}"))).collect();
            let targets: Vec<_> = (0..len)
                .map(|i| (names[i].clone(), vec![names[(i + 1) % len].clone()]))
                .collect();
            for round in 0..rounds {
                let root = engine.new_state();
                let refused: Vec<_> = track_at_once(&root, &targets, len.min(8))
                    .into_iter()
                    .filter_map(|(_, _, verdict)| verdict.err())
                    .collect();
                assert_eq!(refused.len(), 1, "length {len}, round {round}");
                assert_eq!(refused[0].path.len(), len + 1, "length {len}");
            }
        }
        Ok(())
    }

    /// Many threads add random edges. The graph never holds a cycle, every
    /// accepted edge is in it, and every refused one would close a cycle in it.
    /// Edges are only ever added, so an edge that would close a cycle when it was
    /// refused still would at the end.
    #[test]
    fn racing_edges_get_the_verdict_their_graph_gives() -> anyhow::Result<()> {
        let (_dir, engine) = test_engine()?;
        let names: Vec<Addr> = (0..60).map(|i| addr(&format!("n{i}"))).collect();
        let mut rng = 0x9E37_79B9_7F4A_7C15_u64;
        let mut refusals = 0;
        for _ in 0..100 {
            let mut pick = || {
                rng ^= rng << 13;
                rng ^= rng >> 7;
                rng ^= rng << 17;
                names[(rng % 60) as usize].clone()
            };
            let targets: Vec<_> = (0..60)
                .map(|_| (pick(), (0..4).map(|_| pick()).collect()))
                .collect();
            let root = engine.new_state();
            let verdicts = track_at_once(&root, &targets, 8);
            let dag = root.data.dep_dag.lock();
            assert_topological(&dag);
            for (from, to, verdict) in verdicts {
                let (f, t) = (idx(&dag, from) as u32, idx(&dag, to) as u32);
                match verdict {
                    Ok(()) => assert!(dag.edges.contains(&edge_key(f, t)), "{from} → {to}"),
                    Err(_) => {
                        refusals += 1;
                        assert!(reaches(&dag, t, f), "{from} → {to} closes no cycle");
                    }
                }
            }
        }
        assert!(refusals > 100, "{refusals} refusals");
        Ok(())
    }

    /// A target with no known dependency gets one while it runs. If that closes a
    /// cycle, the cycle is found, through that edge and through a later one.
    #[test]
    fn a_dependency_found_during_a_run_closes_a_cycle_through_a_former_leaf() -> anyhow::Result<()>
    {
        let (_dir, engine) = test_engine()?;
        let root = engine.new_state();
        let [top, mid, leaf] = ["top", "mid", "leaf"].map(addr);
        let from_top = root.with_parent(top.clone());
        let from_mid = from_top.with_parent(mid.clone());
        let from_leaf = from_mid.with_parent(leaf.clone());
        from_top.track_dep(&mid)?;
        from_mid.track_dep(&leaf)?;

        let err = from_leaf.track_dep(&top).expect_err("leaf → top closes it");
        assert_eq!(err.path, [top.clone(), mid, leaf, top]);

        let late = addr("late");
        from_leaf.track_dep(&late)?;
        let from_late = from_leaf.with_parent(late);
        assert!(from_late.track_dep(&addr("top")).is_err());
        assert!(from_late.track_dep(&addr("other")).is_ok());
        Ok(())
    }

    #[tokio::test]
    async fn test_request_state_tracking() -> anyhow::Result<()> {
        let (_tmp, engine) = test_engine()?;

        let rs = engine.new_state();
        let request_id = rs.request_id().to_string();

        {
            let requests = engine.requests.lock().unwrap();
            assert!(requests.contains_key(&request_id));
            let weak = requests.get(&request_id).unwrap();
            assert!(weak.upgrade().is_some());
        }

        drop(rs);

        {
            let requests = engine.requests.lock().unwrap();
            assert!(!requests.contains_key(&request_id));
        }

        Ok(())
    }

    /// A failure can be recorded while the graph still grows. It is handed out
    /// with the shortest path of the complete graph, not the one known when it
    /// was recorded. Without this, the end report would depend on scheduling,
    /// because a shorter edge can resolve later.
    #[tokio::test]
    async fn handed_out_failures_carry_the_final_shortest_path() -> anyhow::Result<()> {
        let (_tmp, engine) = test_engine()?;
        let rs = engine.new_state();
        let (r, a, b, c) = (addr("r"), addr("a"), addr("b"), addr("c"));
        rs.mark_requested(&r);
        rs.add_dep_for_test(&r, &a)?;
        rs.add_dep_for_test(&a, &b)?;
        rs.add_dep_for_test(&b, &c)?;
        let early = rs.culprit_path(&c);
        assert_eq!(
            early,
            [r.clone(), a, b, c.clone()],
            "the partial graph's path"
        );
        rs.record_failure(
            c.clone(),
            Arc::new(TargetFailure::new(c.clone()).with_path(early)),
        );
        // The shorter edge resolves after the failure was recorded.
        rs.add_dep_for_test(&r, &c)?;

        let final_path = [r, c];
        let [seen] = <[_; 1]>::try_from(rs.failures()).expect("one failure");
        assert_eq!(seen.path, final_path, "failures() reads the final graph");
        let [taken] = <[_; 1]>::try_from(rs.take_failures()).expect("one failure");
        assert_eq!(
            taken.path, final_path,
            "take_failures() reads the final graph"
        );
        Ok(())
    }

    /// 2000 culprits are under a 17,997-wide layer, with 20k nodes in all. A walk
    /// per culprit would visit the whole layer each time. That is 36M visits
    /// under the `dep_dag` lock, measured at 10 s in a debug build. The request
    /// end makes one pass per hand-out instead, and each path is its own four
    /// hops.
    #[tokio::test]
    async fn final_paths_are_one_pass_for_2000_culprits() -> anyhow::Result<()> {
        const WIDE: usize = 17_997;
        const CULPRITS: usize = 2_000;
        let (_tmp, engine) = test_engine()?;
        let rs = engine.new_state_with_fail_fast(false);
        let (r, hub) = (addr("r"), addr("hub"));
        let wide: Vec<Addr> = (0..WIDE).map(|i| addr(&format!("m{i:05}"))).collect();
        let culprits: Vec<Addr> = (0..CULPRITS).map(|i| addr(&format!("c{i:04}"))).collect();
        rs.mark_requested(&r);
        for m in &wide {
            rs.add_dep_for_test(&r, m)?;
        }
        for m in &wide {
            rs.add_dep_for_test(m, &hub)?;
        }
        for c in &culprits {
            rs.add_dep_for_test(&hub, c)?;
            rs.record_failure(c.clone(), Arc::new(TargetFailure::new(c.clone())));
        }
        assert_eq!(rs.path_passes(), 0, "recording walks nothing");

        let seen = rs.failures();
        assert_eq!(rs.path_passes(), 1, "one pass for {CULPRITS} failures");
        let taken = rs.take_failures();
        assert_eq!(rs.path_passes(), 2, "one more for the drain");
        for fs in [&seen, &taken] {
            assert_eq!(fs.len(), CULPRITS);
            for (f, c) in fs.iter().zip(&culprits) {
                assert_eq!(
                    f.path,
                    [r.clone(), wide[0].clone(), hub.clone(), c.clone()],
                    "through the smallest of the wide layer"
                );
            }
            let total: usize = fs.iter().map(|f| f.path.len()).sum();
            assert_eq!(total, 4 * CULPRITS);
        }
        assert!(rs.take_failures().is_empty());
        assert_eq!(rs.path_passes(), 2, "nothing to hand out walks nothing");
        Ok(())
    }

    #[tokio::test]
    async fn test_cancel_all_requests_cancels_live_tokens() -> anyhow::Result<()> {
        let (_tmp, engine) = test_engine()?;

        let rs = engine.new_state();
        assert!(!rs.ctoken().is_cancelled());

        engine.cancel_all_requests();
        assert!(rs.ctoken().is_cancelled());

        // Idempotent: a second call must not panic or change state.
        engine.cancel_all_requests();
        assert!(rs.ctoken().is_cancelled());

        Ok(())
    }

    /// At exit, the command has returned and dropped its root state, but a remote
    /// upload can still hold a child of it. A Ctrl-C must still reach the token
    /// of that upload, or heph waits until the upload's deadline. So the token
    /// entry is removed with the request data, not with the root state.
    #[tokio::test]
    async fn cancel_all_requests_reaches_work_outliving_the_root_state() -> anyhow::Result<()> {
        let (_tmp, engine) = test_engine()?;
        let rs = engine.new_state();
        let id = rs.request_id().to_string();
        let child = rs.with_parent(hmodel::htaddr::parse_addr("//app:dep")?);
        drop(rs);
        assert!(!child.ctoken().is_cancelled());

        engine.cancel_all_requests();
        assert!(
            child.ctoken().is_cancelled(),
            "the child's work is cancelled"
        );

        drop(child);
        assert!(
            !engine
                .request_ctokens
                .lock()
                .map_err(|_poisoned| anyhow::anyhow!("poisoned"))?
                .contains_key(&id),
            "the token goes with the data"
        );
        Ok(())
    }

    /// A failing end is a stop when Ctrl-C cancelled the request and the target
    /// did not time out. That includes a driver's bare `cancelled`. The end of a
    /// dependent is a stop only when the end of its root was. A root that failed
    /// before the stop keeps what it took down.
    #[tokio::test]
    async fn end_is_cancelled_tells_a_stop_from_a_failure() -> anyhow::Result<()> {
        use crate::engine::event::ErrorDetail;
        let (_tmp, engine) = test_engine()?;
        let rs = engine.new_state();
        let detail = |upstream_of: Option<&str>| ErrorDetail {
            message: "boom".into(),
            upstream_of: upstream_of.map(str::to_owned),
            ..ErrorDetail::default()
        };

        assert!(!rs.end_is_cancelled("//p:early", &detail(None)));
        assert!(
            rs.end_is_cancelled(
                "//p:typed",
                &ErrorDetail::from_error(&anyhow::Error::new(hplugin::error::CancelledError)),
            ),
            "a CancelledError is a stop whatever the token says"
        );

        engine.cancel_all_requests();
        let timed_out = ErrorDetail {
            timed_out: Some(hcore::events::TimedOutData {
                timeout_ms: 1,
                abandoned: false,
            }),
            ..detail(None)
        };
        assert!(
            !rs.end_is_cancelled("//p:slow", &timed_out),
            "a timeout fails"
        );
        assert!(
            !rs.end_is_cancelled(
                "//p:kept",
                &ErrorDetail {
                    kept: true,
                    ..detail(None)
                }
            ),
            "execute kept it as a failure before the cancel: it stays one"
        );
        assert!(rs.end_is_cancelled("//p:bare", &detail(None)));
        assert!(rs.end_is_cancelled("//p:behind", &detail(Some("//p:bare"))));
        assert!(
            !rs.end_is_cancelled("//p:down", &detail(Some("//p:early"))),
            "collateral of a real root stays collateral"
        );
        assert!(rs.was_cancelled("//p:bare") && rs.was_cancelled("//p:behind"));
        assert!(!rs.was_cancelled("//p:early") && !rs.was_cancelled("//p:down"));
        Ok(())
    }

    #[tokio::test]
    async fn fail_fast_defaults_true_overridable() -> anyhow::Result<()> {
        let (_tmp, engine) = test_engine()?;

        assert!(engine.new_state().fail_fast());
        assert!(engine.new_state_with_fail_fast(true).fail_fast());
        assert!(!engine.new_state_with_fail_fast(false).fail_fast());
        Ok(())
    }

    #[tokio::test]
    async fn test_skip_provider_child_does_not_cancel_token() -> anyhow::Result<()> {
        let (_tmp, engine) = test_engine()?;

        let rs = engine.new_state();
        assert!(!rs.ctoken().is_cancelled());

        {
            let child = rs.with_skip_provider("some_provider");
            assert!(!child.ctoken().is_cancelled());
        } // child drops here

        assert!(
            !rs.ctoken().is_cancelled(),
            "child drop must not cancel parent token"
        );

        Ok(())
    }

    // A registered hook gets every event that `emit` sends, even with no renderer
    // channel. It gets `on_close` when the request state drops.
    #[test]
    fn emit_fans_out_to_hooks_and_closes_on_drop() -> anyhow::Result<()> {
        use crate::engine::hook::Hook;
        use hcore::events::{BuildEvent, BuildEventKind};
        use std::sync::atomic::{AtomicBool, Ordering};

        #[derive(Default)]
        struct Rec {
            seen: Mutex<Vec<String>>,
            closed: AtomicBool,
        }
        impl Hook for Rec {
            fn name(&self) -> String {
                "rec".into()
            }
            fn on_event(&self, ev: &BuildEvent) {
                if let BuildEventKind::ResultStart { addr } = &ev.kind {
                    self.seen.lock().push(addr.clone());
                }
            }
            fn on_close(&self) {
                self.closed.store(true, Ordering::Release);
            }
        }

        let dir = tempfile::tempdir().expect("tempdir");
        let _rt = crate::engine::test_rt_enter();
        let mut e = Engine::new(Config {
            parallelism: None,
            ..Config::for_tests(dir.path())
        })?;
        let rec = Arc::new(Rec::default());
        e.register_hook(Arc::clone(&rec) as Arc<dyn Hook>)?;
        let engine = Arc::new(e);

        // No renderer channel (events = None); the hook still receives events.
        let state = engine.new_state_with_events(true, None);
        state.emit(BuildEventKind::ResultStart {
            addr: "//a:b".into(),
        });
        assert_eq!(rec.seen.lock().clone(), vec!["//a:b".to_string()]);
        assert!(
            !rec.closed.load(Ordering::Acquire),
            "not closed mid-request"
        );

        drop(state);
        assert!(
            rec.closed.load(Ordering::Acquire),
            "on_close fires when the request state drops"
        );
        Ok(())
    }

    // The `*End` event of an `emit_scope` reaches registered hooks, not only the
    // renderer channel. Without this, a hook of a loaded plugin (e.g. the GHA
    // status plugin) sees every `*Start` but no `*End`, and counts `done` and
    // `built` as zero. The test has no renderer channel (events = None), so the
    // hook is the only way out for the event.
    #[tokio::test]
    async fn emit_scope_end_reaches_hooks_without_renderer() -> anyhow::Result<()> {
        use crate::engine::hook::Hook;
        use hcore::events::{BuildEvent, BuildEventKind};

        #[derive(Default)]
        struct Rec {
            ends: Mutex<Vec<Addr>>,
        }
        impl Hook for Rec {
            fn name(&self) -> String {
                "rec".into()
            }
            fn on_event(&self, ev: &BuildEvent) {
                if let BuildEventKind::ResultEnd { addr, .. } = &ev.kind {
                    self.ends.lock().push(addr.clone());
                }
            }
            fn on_close(&self) {}
        }

        let dir = tempfile::tempdir().expect("tempdir");
        let _rt = crate::engine::test_rt_enter();
        let mut e = Engine::new(Config {
            parallelism: None,
            ..Config::for_tests(dir.path())
        })?;
        let rec = Arc::new(Rec::default());
        e.register_hook(Arc::clone(&rec) as Arc<dyn Hook>)?;
        let engine = Arc::new(e);

        // No renderer channel (events = None): the hook is the only consumer.
        let state = engine.new_state_with_events(true, None);
        crate::engine::event::emit_scope(
            &state,
            BuildEventKind::ResultStart {
                addr: "//a:b".into(),
            },
            |error: Option<crate::engine::event::ErrorDetail>| BuildEventKind::ResultEnd {
                failure: None,
                duplicate: false,
                left_behind: None,
                cancelled: false,
                addr: hmodel::htaddr::parse_addr("//a:b").expect("addr"),
                error: error.map(crate::engine::event::ErrorDetail::into_message),
                upstream_of: None,
                upstream_file: None,
                path: Vec::new(),
                exit_status: None,
                exit_code: None,
                log_tail: None,
                timed_out: None,
            },
            async { anyhow::Ok(()) },
        )
        .await?;

        assert_eq!(
            rec.ends.lock().clone(),
            vec![hmodel::htaddr::parse_addr("//a:b").expect("addr")],
            "the *End event must reach the hook even with no renderer channel"
        );
        Ok(())
    }

    /// Two content-equal `Addr`s are ONE memoizer key.
    ///
    /// The pointer hash of `AddrKey` depends on this, and so does
    /// `Addr::PartialEq`, which is `Arc::ptr_eq`. Interning provides it: there is
    /// one `Arc` per distinct content. Without that, every addr-keyed memoizer
    /// would compute twice. For `mem_locked_result` that is worse than slow: it
    /// must stop two sibling computations of one addr from both taking the
    /// non-reentrant per-addr lock.
    #[test]
    fn content_equal_addrs_are_one_addr_key() {
        let a = addr("t");
        let b = addr("t");
        let c = addr("u");

        let mut m: FxHashMap<AddrKey, u32> = FxHashMap::default();
        m.insert(AddrKey(a.clone()), 1);
        m.insert(AddrKey(b.clone()), 2);
        m.insert(AddrKey(c.clone()), 3);

        assert_eq!(m.len(), 2, "content-equal addrs must share one cell");
        assert_eq!(
            m.get(&AddrKey(b)),
            Some(&2),
            "the second insert addressed the same entry"
        );
        assert_eq!(m.get(&AddrKey(c)), Some(&3));
        assert!(
            !m.contains_key(&AddrKey(addr("other"))),
            "a distinct addr must not alias an existing cell"
        );
        drop(a);
    }

    /// `Hash` agrees with `Eq`, which a `HashMap` requires of its keys.
    #[test]
    fn addr_key_hash_agrees_with_eq() {
        use std::hash::{Hash, Hasher};

        fn h(k: &AddrKey) -> u64 {
            let mut hasher = rustc_hash::FxHasher::default();
            k.hash(&mut hasher);
            hasher.finish()
        }

        let a = AddrKey(addr("t"));
        let b = AddrKey(addr("t"));
        assert_eq!(a, b);
        assert_eq!(h(&a), h(&b), "equal keys must hash equal");
    }

    /// The memoizer inventory and the stall diagnostics render the key with
    /// `Debug`. If it printed a pointer, nobody could tell which target is stuck.
    /// So `AddrKey` forwards to `Addr`.
    #[test]
    fn addr_key_debug_names_the_target() {
        let a = addr("t");
        assert_eq!(format!("{:?}", AddrKey(a.clone())), format!("{a:?}"));
    }

    /// The `DepDag` walks behind a failure's `path`, `root` and `more`.
    mod walks {
        use super::*;

        fn dag(edges: &[(&str, &str)], requested: &[&str]) -> DepDag {
            let mut dag = DepDag::new();
            for (from, to) in edges {
                dag.add_dep(&addr(from), &addr(to))
                    .expect("acyclic fixture");
            }
            for r in requested {
                dag.mark_requested(&addr(r));
            }
            dag
        }

        fn names(path: &[Addr]) -> Vec<String> {
            path.iter().map(|a| a.name.to_string()).collect()
        }

        fn report(dag: &DepDag, culprits: &[&str], skipped: &[&str]) -> SkippedReport {
            let culprits: Vec<Addr> = culprits.iter().map(|c| addr(c)).collect();
            let skipped: Vec<Addr> = skipped.iter().map(|s| addr(s)).collect();
            dag.skipped_report(
                culprits.iter().map(|c| (Culprit::from(c.clone()), c)),
                &skipped,
            )
        }

        fn record(r: &SkippedReport, s: &str) -> (String, Vec<String>, usize) {
            let rec = r.get(&addr(s)).expect("a skipped target with a record");
            (rec.root.to_string(), names(&rec.path), rec.more)
        }

        #[test]
        fn requested_culprit_path_is_itself() {
            let d = dag(&[("top", "c")], &["top", "c"]);
            assert_eq!(names(&d.culprit_path(&addr("c"))), ["c"]);
        }

        #[test]
        fn shortest_path_wins_over_a_longer_one() {
            let d = dag(&[("r", "a"), ("a", "b"), ("b", "c"), ("r", "c")], &["r"]);
            assert_eq!(names(&d.culprit_path(&addr("c"))), ["r", "c"]);
        }

        /// Of the diamond's two equal paths, the walk takes the one through the
        /// smaller address, whichever edge came first.
        #[test]
        fn diamond_path_goes_through_the_smaller_neighbour() {
            let right_first = dag(
                &[
                    ("top", "right"),
                    ("top", "left"),
                    ("right", "leaf"),
                    ("left", "leaf"),
                ],
                &["top"],
            );
            let left_first = dag(
                &[
                    ("left", "leaf"),
                    ("right", "leaf"),
                    ("top", "left"),
                    ("top", "right"),
                ],
                &["top"],
            );
            for d in [&right_first, &left_first] {
                assert_eq!(
                    names(&d.culprit_path(&addr("leaf"))),
                    ["top", "left", "leaf"]
                );
            }
        }

        #[test]
        fn several_requested_at_equal_distance_start_at_the_smallest() {
            let d = dag(&[("q2", "x"), ("q1", "x"), ("x", "c")], &["q2", "q1"]);
            assert_eq!(names(&d.culprit_path(&addr("c"))), ["q1", "x", "c"]);
        }

        /// Distance first: a larger requested address one hop away beats a
        /// smaller one two hops away.
        #[test]
        fn a_nearer_requested_target_beats_a_smaller_farther_one() {
            let d = dag(&[("z", "c"), ("a", "m"), ("m", "c")], &["z", "a"]);
            assert_eq!(names(&d.culprit_path(&addr("c"))), ["z", "c"]);
        }

        #[test]
        fn unrequested_culprit_has_no_path() {
            let d = dag(&[("p", "c")], &[]);
            assert!(d.culprit_path(&addr("c")).is_empty());
            assert!(
                d.culprit_path(&addr("absent")).is_empty(),
                "an address the graph never saw has no path"
            );
        }

        /// The graph is acyclic by construction: a rejected back-edge is never
        /// recorded, so a walk over what remains terminates with the same
        /// answer as before the attempt.
        #[test]
        fn a_rejected_cycle_edge_leaves_the_walks_unchanged() {
            let mut d = dag(&[("r", "a"), ("a", "c")], &["r"]);
            assert!(d.add_dep(&addr("c"), &addr("r")).is_err());
            assert_eq!(names(&d.culprit_path(&addr("c"))), ["r", "a", "c"]);
            let r = report(&d, &["c"], &["r", "a"]);
            assert_eq!(
                record(&r, "r"),
                ("//pkg:c".into(), names_of(&["r", "a", "c"]), 0)
            );
        }

        fn names_of(n: &[&str]) -> Vec<String> {
            n.iter().map(|s| (*s).to_string()).collect()
        }

        #[test]
        fn skipped_nearest_culprit_is_its_root() {
            // s reaches c2 in one hop and c1 in two.
            let d = dag(&[("s", "c2"), ("s", "m"), ("m", "c1")], &["s"]);
            let r = report(&d, &["c1", "c2"], &["s", "m"]);
            assert_eq!(
                record(&r, "s"),
                ("//pkg:c2".into(), names_of(&["s", "c2"]), 1)
            );
            assert_eq!(
                record(&r, "m"),
                ("//pkg:c1".into(), names_of(&["m", "c1"]), 0)
            );
        }

        #[test]
        fn equal_distance_culprits_tie_by_byte_order() {
            // Inserted larger-first, so neither edge order nor insertion
            // order can be what picks c1.
            let d = dag(&[("s", "y"), ("y", "c2"), ("s", "x"), ("x", "c1")], &["s"]);
            let r = report(&d, &["c2", "c1"], &["s"]);
            assert_eq!(
                record(&r, "s"),
                ("//pkg:c1".into(), names_of(&["s", "x", "c1"]), 1)
            );
        }

        /// The tie-break by root wins over the tie-break by next hop. Here `a`
        /// leads to the larger culprit, and `b` to the smaller.
        #[test]
        fn root_tie_beats_the_hops_address_order() {
            let d = dag(&[("s", "a"), ("a", "c2"), ("s", "b"), ("b", "c1")], &["s"]);
            let r = report(&d, &["c1", "c2"], &["s"]);
            assert_eq!(
                record(&r, "s"),
                ("//pkg:c1".into(), names_of(&["s", "b", "c1"]), 1)
            );
        }

        #[test]
        fn diamond_counts_its_one_culprit_once() {
            let d = dag(
                &[
                    ("top", "right"),
                    ("top", "left"),
                    ("right", "leaf"),
                    ("left", "leaf"),
                ],
                &["top"],
            );
            let r = report(&d, &["leaf"], &["top", "left", "right"]);
            assert_eq!(
                record(&r, "top"),
                ("//pkg:leaf".into(), names_of(&["top", "left", "leaf"]), 0)
            );
            assert_eq!(r.len(), 3);
        }

        /// A culprit reached through two branches counts once; a second one
        /// below just one branch counts too.
        #[test]
        fn more_is_an_exact_count_of_distinct_culprits() {
            let d = dag(
                &[
                    ("s", "a"),
                    ("a", "c1"),
                    ("s", "b"),
                    ("b", "c1"),
                    ("b", "c2"),
                ],
                &["s"],
            );
            let r = report(&d, &["c1", "c2"], &["s", "a", "b"]);
            assert_eq!(record(&r, "s").2, 1);
            assert_eq!(record(&r, "a").2, 0);
            assert_eq!(record(&r, "b").2, 1);
        }

        /// Past 64 culprits the bitset spans several words.
        #[test]
        fn more_counts_past_one_bitset_word() {
            let names: Vec<String> = (0..70).map(|i| format!("c{i:02}")).collect();
            let edges: Vec<(&str, &str)> = names.iter().map(|c| ("s", c.as_str())).collect();
            let d = dag(&edges, &["s"]);
            let culprits: Vec<&str> = names.iter().map(String::as_str).collect();
            let r = report(&d, &culprits, &["s"]);
            assert_eq!(
                record(&r, "s"),
                ("//pkg:c00".into(), names_of(&["s", "c00"]), 69)
            );
        }

        /// 2000 culprits are under an 18k chain. `more` stays exact across all 32
        /// words of each bitset. The bitsets cost 32 words per node that reaches
        /// a culprit, 5.1 MB here, held only while the pass runs. The cost grows
        /// as nodes × culprits / 64 (63 MB at 100k × 5k). An exact count needs
        /// that, and `docs/JSON_OUTPUT.md` defines `more` as how many other
        /// culprits a target reaches, not as a bound.
        #[test]
        fn more_is_exact_and_bitsets_bounded_at_2000_culprits() {
            const CHAIN: usize = 18_000;
            const CULPRITS: usize = 2_000;
            let mut d = DepDag::new();
            let chain: Vec<Addr> = (0..CHAIN).map(|i| addr(&format!("s{i:05}"))).collect();
            let culprits: Vec<Addr> = (0..CULPRITS).map(|k| addr(&format!("c{k:04}"))).collect();
            for w in chain.windows(2) {
                if let [from, to] = w {
                    d.add_dep(from, to).expect("acyclic");
                }
            }
            // `s_i` fails directly through `c_(i mod 2000)`: below `s_i` the
            // chain reaches the culprits of every later residue.
            for (i, s) in chain.iter().enumerate() {
                d.add_dep(s, &culprits[i % CULPRITS]).expect("acyclic");
            }
            let r = d.skipped_report(
                culprits.iter().map(|c| (Culprit::from(c.clone()), c)),
                &chain,
            );
            assert_eq!(r.len(), CHAIN);
            let reached = CHAIN + CULPRITS;
            let words_per_node = CULPRITS.div_ceil(64);
            assert_eq!(words_per_node, 32);
            assert_eq!(r.bitset_words(), reached * words_per_node);
            assert!(
                r.bitset_words() * 8 <= 6 * 1024 * 1024,
                "{} bytes",
                r.bitset_words() * 8
            );
            let more = |i: usize| r.get(&chain[i]).expect("a record").more;
            assert_eq!(more(0), CULPRITS - 1, "the top reaches all of them");
            assert_eq!(more(16_000), CULPRITS - 1, "the last 2000 still do");
            assert_eq!(more(17_000), 999, "residues 1000..2000");
            assert_eq!(more(17_937), 62, "inside one word");
            assert_eq!(more(CHAIN - 1), 0);
            let last = r.get(&chain[CHAIN - 1]).expect("a record");
            assert_eq!(names(&last.path), ["s17999", "c1999"]);
        }

        #[test]
        fn a_target_reaching_no_culprit_has_no_record() {
            let d = dag(&[("s", "c"), ("other", "fine")], &["s", "other"]);
            let r = report(&d, &["c"], &["s", "other", "never-seen"]);
            assert!(r.get(&addr("other")).is_none());
            assert!(r.get(&addr("never-seen")).is_none());
            assert_eq!(r.len(), 1);
        }

        /// A file culprit is recorded at the address that led into it: the
        /// path ends there and the root is the file.
        #[test]
        fn file_culprit_path_ends_at_its_entry() {
            let d = dag(&[("s", "entry")], &["s"]);
            let entry = addr("entry");
            let skipped = [addr("s")];
            let r = d.skipped_report([(Culprit::File(Arc::from("d/BUILD")), &entry)], &skipped);
            assert_eq!(
                record(&r, "s"),
                ("d/BUILD".into(), names_of(&["s", "entry"]), 0)
            );
        }

        /// For every node, the one pass at the request end picks the same path as
        /// the walk made when a failure is claimed. The test uses three kinds of
        /// graph: the fixtures above, one where a tie-break by the requested end
        /// and one by the culprit end differ, and a seeded random DAG whose
        /// address order does not follow its topological order.
        #[test]
        fn culprit_paths_agree_with_culprit_path() {
            // A tie-break by the culprit end would take `b → x` (x < y). By the
            // requested end, `a` comes first.
            let ties = dag(
                &[
                    ("r", "a"),
                    ("r", "b"),
                    ("a", "y"),
                    ("b", "x"),
                    ("x", "c"),
                    ("y", "c"),
                ],
                &["r"],
            );
            assert_eq!(
                names(&ties.culprit_paths([&addr("c")])[0]),
                ["r", "a", "y", "c"]
            );

            const N: usize = 300;
            let name = |i: usize| format!("n{:03}", (i * 7919) % N);
            let mut seed: u64 = 0x9e37_79b9_7f4a_7c15;
            let mut rand = move || {
                seed = seed
                    .wrapping_mul(6_364_136_223_846_793_005)
                    .wrapping_add(1_442_695_040_888_963_407);
                (seed >> 33) as usize
            };
            let mut edges = Vec::new();
            for i in 0..N {
                for _ in 0..4 {
                    let j = i + 1 + rand() % 40;
                    if j < N {
                        edges.push((name(i), name(j)));
                    }
                }
            }
            let edges: Vec<(&str, &str)> = edges
                .iter()
                .map(|(a, b)| (a.as_str(), b.as_str()))
                .collect();
            let requested = [name(0), name(3), name(17), name(150)];
            let requested: Vec<&str> = requested.iter().map(String::as_str).collect();
            let random = dag(&edges, &requested);

            let fixtures = [
                dag(&[("r", "a"), ("a", "b"), ("b", "c"), ("r", "c")], &["r"]),
                dag(&[("q2", "x"), ("q1", "x"), ("x", "c")], &["q2", "q1"]),
                dag(&[("z", "c"), ("a", "m"), ("m", "c")], &["z", "a"]),
                dag(&[("p", "c")], &[]),
                ties,
                random,
            ];
            let mut deep = 0;
            for d in &fixtures {
                let all: Vec<Addr> = d.nodes.iter().cloned().chain([addr("absent")]).collect();
                let once = d.culprit_paths(&all);
                for (a, path) in all.iter().zip(&once) {
                    assert_eq!(path, &d.culprit_path(a), "{}", a.format());
                    deep += usize::from(path.len() > 3);
                }
            }
            assert!(
                deep > 100,
                "the random DAG has deep paths to compare: {deep}"
            );
        }
    }
}
