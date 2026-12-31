mod stall;
mod task_cell;
mod wait_graph;

pub use wait_graph::{WaitCtx, WaitCycle, look};

use futures::FutureExt;
use std::collections::HashMap;
use std::fmt;
use std::future::Future;
use std::hash::{Hash, Hasher};
use std::sync::Arc;
use std::sync::atomic::{AtomicU64, Ordering};
use std::sync::{Mutex, OnceLock};
use std::time::Duration;
use xxhash_rust::xxh3::Xxh3Default;

/// Whether the debug cycle detector is on: `HEPH_DEBUG_MEMOIZER_CYCLE=1`. Any
/// other value (unset, `0`, empty) leaves it off. The variable is read once, on
/// first use.
///
/// The detector is the IN_FLIGHT frame stack of each task, the key hashing, and
/// the `tokio::task_local::scope` around every `once` call. It costs CPU on
/// every memoizer call. It is only needed to report a dependency cycle as a
/// typed [`MemoizerCycleError`], which helps when you work on the engine.
fn cycle_detection_enabled() -> bool {
    static ENABLED: OnceLock<bool> = OnceLock::new();
    *ENABLED.get_or_init(|| {
        matches!(
            std::env::var("HEPH_DEBUG_MEMOIZER_CYCLE").as_deref(),
            Ok("1")
        )
    })
}

/// Returned when `Memoizer::once` detects a memoizer cycle. There are two kinds:
///
/// - Self-recursion in one task: the in-flight future would await itself.
/// - A wait-for cycle across tasks: task A waits for cell X owned by task B,
///   which waits for cell Y owned by task A.
///
/// Callers find this error with [`downcast_chain_ref`] or [`find`], and treat it
/// as a dependency cycle.
#[derive(Debug, Clone)]
pub struct MemoizerCycleError {
    pub tag: &'static str,
    pub key: String,
    pub kind: CycleKind,
    /// Frames in the cycle, formatted as `[tag] key`. For self-recursion, they
    /// are the IN_FLIGHT stack of the current task, from the root to the frame
    /// that is entered again. For a cycle across tasks, they are the cells on
    /// the path of waits, up to the one that closes the cycle.
    pub stack: Vec<String>,
}

#[derive(Debug, Clone, PartialEq, Eq)]
pub enum CycleKind {
    SelfRecursion,
    CrossTask,
}

impl fmt::Display for MemoizerCycleError {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        let variant = match self.kind {
            CycleKind::SelfRecursion => "self-recursion",
            CycleKind::CrossTask => "cross-task wait-for cycle",
        };
        write!(
            f,
            "memoizer cycle ({variant}): tag={} key={}",
            self.tag, self.key
        )?;
        if !self.stack.is_empty() {
            writeln!(f, "\nstack (root first):")?;
            for (i, frame) in self.stack.iter().enumerate() {
                write!(f, "  {i:>2}: {frame}")?;
                if i + 1 < self.stack.len() {
                    writeln!(f)?;
                }
            }
        }
        Ok(())
    }
}

impl std::error::Error for MemoizerCycleError {}

/// One (tag, key_hash) that the current call chain is computing. The frames form
/// a linked list of `Arc`s, so a child scope shares the chain of its parent and
/// no `once` call clones a set. Pushing a frame costs one `Arc` allocation.
/// Inheriting the chain costs one reference count.
struct Frame {
    parent: Option<Arc<Frame>>,
    tag: &'static str,
    key_hash: u64,
    /// `format!("{:?}", key)` of the cell key, for the stack in
    /// `MemoizerCycleError`. It costs one allocation per `once` call, so it is
    /// built only when cycle detection is on.
    debug_key: Arc<str>,
    /// Identity of one `once()` call, and the key of the wait-for graph.
    /// `tokio::task::Id` cannot be that key. The engine runs many concurrent
    /// siblings on one task (`try_join_all`, `tokio::join!`). They would all
    /// share one identity, which would hide a cycle within the task.
    invocation_id: u64,
}

tokio::task_local! {
    /// Top of the frame stack of the current call chain. It is set with
    /// `tokio::task_local::scope`, so sibling futures in `try_join_all` do not
    /// see each other's frames. Only the calls made *inside* a `once` inherit
    /// its chain. Entering a (tag, key_hash) that is already in the chain is a
    /// cycle.
    static IN_FLIGHT: Option<Arc<Frame>>;
}

fn compute_key_hash<K: Hash + ?Sized>(k: &K) -> u64 {
    let mut h = Xxh3Default::new();
    k.hash(&mut h);
    h.finish()
}

fn check_recursion(tag: &'static str, key_hash: u64) -> Option<Arc<Frame>> {
    IN_FLIGHT
        .try_with(|f| {
            let mut cur = f.clone();
            while let Some(node) = cur {
                if node.tag == tag && node.key_hash == key_hash {
                    return Some(node);
                }
                cur = node.parent.clone();
            }
            None
        })
        .unwrap_or(None)
}

fn current_frame() -> Option<Arc<Frame>> {
    IN_FLIGHT.try_with(|f| f.clone()).ok().flatten()
}

fn current_parent_invocation_id() -> Option<u64> {
    current_frame().map(|f| f.invocation_id)
}

fn push_frame(
    tag: &'static str,
    key_hash: u64,
    debug_key: Arc<str>,
    invocation_id: u64,
) -> Option<Arc<Frame>> {
    let parent = current_frame();
    Some(Arc::new(Frame {
        parent,
        tag,
        key_hash,
        debug_key,
        invocation_id,
    }))
}

/// Walk the frame chain from root to top, producing one `[tag] key` per level.
fn format_frame_stack(top: &Arc<Frame>) -> Vec<String> {
    let mut items: Vec<String> = Vec::new();
    let mut cur: Option<&Arc<Frame>> = Some(top);
    while let Some(node) = cur {
        items.push(format!("[{}] {}", node.tag, node.debug_key));
        cur = node.parent.as_ref();
    }
    items.reverse();
    items
}

// ---- Phase of each invocation ----
//
// Records what each `once()` invocation is about to await. Call sites such as
// `pluginexec::run_inner` set it. The stall panic and the in-flight report
// print it beside the wait-for graph. It shows where an invocation is stuck
// when it hangs on something other than the memoizer: a semaphore, a file
// operation, a subprocess.
//
// It is off by default, and `HEPH_PHASE_TRACE=1` turns it on. When it is off,
// `set_phase` and `clear_phase` return at once.

const PHASE_TRACE_VAR: &str = "HEPH_PHASE_TRACE";

/// Whether the variable, as `get` reads it, turns the phase trace on. A test
/// cannot set the real variable: [`phase_trace_enabled`] keeps its first answer
/// for the whole process, so the result would depend on which test ran first.
fn phase_trace_from(get: impl Fn(&str) -> Option<String>) -> bool {
    get(PHASE_TRACE_VAR).as_deref() == Some("1")
}

fn phase_trace_enabled() -> bool {
    static FLAG: OnceLock<bool> = OnceLock::new();
    *FLAG.get_or_init(|| phase_trace_from(|name| std::env::var(name).ok()))
}

static PHASES: OnceLock<Mutex<HashMap<u64, &'static str>>> = OnceLock::new();

fn phases() -> &'static Mutex<HashMap<u64, &'static str>> {
    PHASES.get_or_init(|| Mutex::new(HashMap::new()))
}

/// A token for the memoized computation that the caller runs in. It is cancelled
/// once nobody awaits that computation: the last joiner left, so the cell is
/// evicted and its task is aborted. `None` outside a memoized body.
///
/// The abort stops the body at its next yield. A body that holds its thread (a
/// `block_in_place` wait) does not yield while it waits. The work that it
/// started and waits on must then be stopped through this token, by another task
/// that listens to it. Only the body's own task can get the token: a task that
/// the body spawns does not inherit it.
///
/// The cell cannot be abandoned before the body first suspends. During the
/// inline first poll, the caller that polls the body holds an interest of its
/// own. That interest keeps the count above zero until the poll returns, even if
/// others join and leave. So this function first moves the rest of the body off
/// its caller's stack (see `leave_caller_stack`). A body that then holds its
/// thread and waits on the token does so on a task that the abandonment can
/// reach. It never does so inside the caller that would have to abandon it.
pub async fn abandoned_token() -> Option<crate::hasync::StdCancellationToken> {
    leave_caller_stack().await;
    task_cell::current_abandoned_token()
}

/// Whether the memoized computation that the caller runs in was abandoned (see
/// [`abandoned_token`]). `false` outside a memoized body. This does not create
/// the token.
pub fn is_abandoned() -> bool {
    task_cell::current_is_abandoned()
}

/// Move the rest of the memoized body that the caller runs in off its caller's
/// stack and onto the cell's own task. This does nothing outside a memoized
/// body, or on a body that is already on its own task. There is one exception:
/// just after the spawn, before the inline flag is cleared, the body yields once
/// more, which is harmless.
///
/// The body of a cold cell is first polled inline, on the stack of the caller
/// that asked for it. It gets a task of its own only once it suspends. A body can
/// reach a wait that holds the thread before it ever suspends. Every await before
/// that wait only has to be ready, such as a `spawn_blocking` job that finished
/// before its handle was polled.
///
/// The caller is then stuck inside that wait. It cannot see a sibling fail, so it
/// never drops its interest. So the cell is never abandoned, and
/// [`abandoned_token`] is never cancelled. The wait waits on itself.
///
/// If this function runs first, the body suspends once, which costs one task
/// spawn. The caller's poll returns, and the wait runs on a task that the
/// abandonment can reach.
///
/// Only [`abandoned_token`] calls this. So whoever can wait on the token has
/// already left the caller's stack.
///
/// Precondition, not checked at runtime: the `Pending` of the yield must reach
/// the memoizer's inline poll unchanged. Something between the two can poll the
/// future again as soon as it wakes. The body then continues on the same stack.
/// These do so: a `FuturesUnordered`, a `try_join_all` over more than 30 futures
/// (which uses one), and a nested `block_on` on a thread that is not a worker.
/// The precondition holds when the body awaits this directly, through plain
/// awaits, as an execute does.
async fn leave_caller_stack() {
    if task_cell::current_polled_inline() {
        tokio::task::yield_now().await;
    }
}

/// Record `phase`, what the calling invocation is about to await. This does
/// nothing when the phase trace is off, or outside a `once()` scope. Such a
/// scope exists only when `HEPH_DEBUG_MEMOIZER_CYCLE=1` is set too.
pub fn set_phase(phase: &'static str) {
    if !phase_trace_enabled() {
        return;
    }
    let Some(inv) = current_parent_invocation_id() else {
        return;
    };
    phases()
        .lock()
        .expect("phases mutex poisoned")
        .insert(inv, phase);
}

/// Drop the phase of the calling invocation. Call it at the end of a region that
/// called `set_phase`, so that the dump shows only live invocations.
pub fn clear_phase() {
    if !phase_trace_enabled() {
        return;
    }
    let Some(inv) = current_parent_invocation_id() else {
        return;
    };
    phases().lock().expect("phases mutex poisoned").remove(&inv);
}

pub fn dump_phases() -> String {
    if !phase_trace_enabled() {
        return format!("  (phase trace disabled — set {PHASE_TRACE_VAR}=1)");
    }
    format_phases()
}

/// [`dump_phases`] without the check that the phase trace is on. A test cannot
/// turn the trace on, because `phase_trace_enabled` keeps its first answer for
/// the whole process.
fn format_phases() -> String {
    format_phases_from(phases())
}

/// Takes the mutex as a parameter, so that a test can poison a `Mutex` of its
/// own. Poisoning the static would last for the rest of the process, and every
/// other test in the binary locks it too.
fn format_phases_from(m: &Mutex<HashMap<u64, &'static str>>) -> String {
    // `try_lock`, as in `TaskSource::collect`: a diagnostic dump must never block
    // on the process that it dumps. With `HEPH_PHASE_TRACE=1`, every invocation
    // takes this mutex at every change of phase, and std's `Mutex` is not fair.
    // So a blocking `lock()` could wait for as long as the engine stays busy, and
    // the dump of a stuck run would hang too.
    //
    // Ignore poisoning. If another caller panicked in `set_phase` or
    // `clear_phase`, this dump must not panic as well.
    let map = match m.try_lock() {
        Ok(g) => g,
        Err(std::sync::TryLockError::Poisoned(e)) => e.into_inner(),
        Err(std::sync::TryLockError::WouldBlock) => {
            return "  (not sampled — the phase map was busy; the engine is still running)"
                .to_string();
        }
    };
    if map.is_empty() {
        return "  (none)".to_string();
    }
    let mut entries: Vec<_> = map.iter().collect();
    entries.sort_by_key(|(inv, _)| **inv);
    let mut out = String::new();
    for (inv, phase) in entries {
        out.push_str(&format!("    inv {inv} @ {phase}\n"));
    }
    if out.ends_with('\n') {
        out.pop();
    }
    out
}

// ---- Wait-for graph ----

static NEXT_INVOCATION_ID: AtomicU64 = AtomicU64::new(1);

fn fresh_invocation_id() -> u64 {
    NEXT_INVOCATION_ID.fetch_add(1, Ordering::Relaxed)
}

/// Awaits `fut` and does nothing else. The wait-for graph needs no setup at the
/// root of a run, because each `once()` call makes its own id.
pub async fn with_cycle_ctx<F: Future>(fut: F) -> F::Output {
    fut.await
}

type CellId = (&'static str, u64); // (tag, key_hash)

struct CellRecord {
    /// Invocation id of the `once()` call that asked for the cell first. The
    /// computation of the cell runs under that id.
    owner: u64,
    debug_key: Arc<str>,
}

struct WaitGraph {
    /// Live cells: being computed or awaited.
    cells: HashMap<CellId, CellRecord>,
    /// invocation_id → the cells that this invocation is blocked on.
    ///
    /// It is a set, because an invocation can wait on many cells at once. Each
    /// nested `once()` call adds its cell to the set of its parent, and a parent
    /// can run `try_join_all` over N children. The detector must find a cycle
    /// through any of them.
    waiting: HashMap<u64, std::collections::HashSet<CellId>>,
}

impl WaitGraph {
    fn new() -> Self {
        Self {
            cells: HashMap::new(),
            waiting: HashMap::new(),
        }
    }

    fn add_wait(&mut self, inv: u64, cell: CellId) {
        self.waiting.entry(inv).or_default().insert(cell);
    }

    fn remove_wait(&mut self, inv: u64, cell: CellId) {
        if let Some(set) = self.waiting.get_mut(&inv) {
            set.remove(&cell);
            if set.is_empty() {
                self.waiting.remove(&inv);
            }
        }
    }

    /// Depth-first search from `start` over the wait-for graph. Edges:
    ///   invocation `I` -- waiting[I] --> cells C
    ///   cell C -- cells[C].owner --> invocation J
    /// A cycle is an invocation that is already on the current path.
    /// Returns the ids of the cells on that path, root first.
    fn find_cycle(&self, start: u64) -> Option<Vec<CellId>> {
        let mut visited = std::collections::HashSet::new();
        let mut path: Vec<CellId> = Vec::new();
        visited.insert(start);
        if self.dfs(start, &mut visited, &mut path) {
            Some(path)
        } else {
            None
        }
    }

    fn dfs(
        &self,
        cur: u64,
        visited: &mut std::collections::HashSet<u64>,
        path: &mut Vec<CellId>,
    ) -> bool {
        let Some(cells) = self.waiting.get(&cur) else {
            return false;
        };
        // Snapshot to avoid borrowing across the recursive call.
        let cells: Vec<CellId> = cells.iter().copied().collect();
        for cell in cells {
            let Some(rec) = self.cells.get(&cell) else {
                continue;
            };
            path.push(cell);
            if !visited.insert(rec.owner) {
                return true;
            }
            if self.dfs(rec.owner, visited, path) {
                return true;
            }
            visited.remove(&rec.owner);
            path.pop();
        }
        false
    }

    fn format_cycle(&self, path: &[CellId]) -> Vec<String> {
        path.iter()
            .map(|id| match self.cells.get(id) {
                Some(rec) => format!("[{}] {}", id.0, rec.debug_key),
                None => format!("[{}] <key_hash={}>", id.0, id.1),
            })
            .collect()
    }
}

static WAIT_GRAPH: OnceLock<Mutex<WaitGraph>> = OnceLock::new();

fn wait_graph() -> &'static Mutex<WaitGraph> {
    WAIT_GRAPH.get_or_init(|| Mutex::new(WaitGraph::new()))
}

/// Lets several waiters share one `anyhow::Error`. Its `Display` writes the whole
/// chain of the inner error. It has no `source()`, so `anyhow::Error::chain()`
/// stops here. Only [`downcast_chain_ref`] and the error walker ([`walk`]) reach
/// the typed errors inside.
#[derive(Debug)]
struct SharedAnyhow(Arc<anyhow::Error>);

impl fmt::Display for SharedAnyhow {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        // Always write the full inner chain, also for a plain `{}`. anyhow's own
        // chain formatter follows `source()` and writes each link with `{}`.
        // There is no `source()` here, so a cause that is not written here is
        // lost.
        write_chain(f, &self.0)
    }
}

/// Write the cause chain of `e` as anyhow's alternate `{:#}` does: the `Display`
/// of each frame, joined with `": "`. Empty frames are left out.
///
/// A frame with an empty `Display` is not a cause. It is a context that carries
/// data, such as the artifacts of a failure. `{:#}` would write it as `: :`.
/// Every other frame is written whole. If its `Display` already holds the text of
/// its source (as most of object_store's errors do), the text is repeated, as in
/// `{:#}`. See [`chain_frames`].
pub fn write_chain(f: &mut dyn fmt::Write, e: &anyhow::Error) -> fmt::Result {
    for (i, frame) in chain_frames(e).iter().enumerate() {
        if i > 0 {
            f.write_str(": ")?;
        }
        f.write_str(frame)?;
    }
    Ok(())
}

/// The cause chain of `e` as [`write_chain`] writes it, one entry per cause. Only
/// the empty frames are left out. It is for a renderer that filters causes
/// before it joins them.
pub fn chain_frames(e: &anyhow::Error) -> Vec<String> {
    e.chain()
        .map(|c| c.to_string())
        .filter(|s| !s.is_empty())
        .collect()
}

/// [`write_chain`] into a `String`.
pub fn chain_message(e: &anyhow::Error) -> String {
    struct Chain<'a>(&'a anyhow::Error);
    impl fmt::Display for Chain<'_> {
        fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
            write_chain(f, self.0)
        }
    }
    Chain(e).to_string()
}

impl std::error::Error for SharedAnyhow {
    // No `source()`, on purpose. With the inner error as a source, chain
    // formatters (also anyhow's alternate one) would print every cause twice.
    // `downcast_chain_ref` finds the typed errors inside.
}

/// Turn an `Arc<anyhow::Error>` back into an `anyhow::Error`.
///
/// If nobody else holds the `Arc`, this returns the original error, and a plain
/// `downcast_ref` works on it. Otherwise it wraps the shared error in
/// [`SharedAnyhow`], which a plain `downcast_ref` cannot see through. Use
/// [`downcast_chain_ref`], which works in both cases.
pub fn unwrap_arc_err(arc: Arc<anyhow::Error>) -> anyhow::Error {
    Arc::try_unwrap(arc).unwrap_or_else(|arc| anyhow::Error::new(SharedAnyhow(arc)))
}

/// Find a typed error in `e`, also if `e` went through a memoizer and so through
/// [`unwrap_arc_err`].
///
/// Use this and not `e.downcast_ref::<T>()` when the error may come from a
/// [`Memoizer::once`] result. The type of such an error can be the internal
/// `SharedAnyhow` wrapper, and a direct downcast then fails.
pub fn downcast_chain_ref<T: std::error::Error + Send + Sync + 'static>(
    e: &anyhow::Error,
) -> Option<&T> {
    let mut cur = e;
    loop {
        if let Some(t) = cur.downcast_ref::<T>() {
            return Some(t);
        }
        cur = &cur.downcast_ref::<SharedAnyhow>()?.0;
    }
}

// ---- The error walker ----
//
// Every classifier and renderer uses this one walk over an error. So none of
// them sees an error shared by a memoizer as one flat frame. The walk visits the
// anyhow chain, then the inner error of a `SharedAnyhow` (which has no
// `source()`), then the members of a `MultiError` in input order.

/// The errors of concurrent work, kept apart when `RequestState::fail_fast` is
/// off. Each one is written with anyhow's alternate `{:#}`, so its full context
/// chain shows. The walker visits the members, in order.
#[derive(Debug)]
pub struct MultiError(pub Vec<anyhow::Error>);

impl fmt::Display for MultiError {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        writeln!(f, "{} errors:", self.0.len())?;
        for (i, e) in self.0.iter().enumerate() {
            writeln!(f, "  [{}] {:#}", i, e)?;
        }
        Ok(())
    }
}

impl std::error::Error for MultiError {}

/// Puts `e` one level down, in the same wrapper as an error that a memoizer
/// shares. A typed context added over the result is then the only context of its
/// type on its level. So [`ErrorFrame::downcast_ref`] can tell two of them apart.
/// (anyhow's own downcast finds only the outermost one of a type on a level.)
///
/// `Display` and `{:#}` write the same text as for `e`. To find a typed error,
/// use [`downcast_chain_ref`] or the walker, which both look inside.
pub fn nest(e: anyhow::Error) -> anyhow::Error {
    anyhow::Error::new(SharedAnyhow(Arc::new(e)))
}

/// Another handle on `e`, if `e` is a shared error (from [`nest`] or from a
/// memoizer) with no context added over it. `None` otherwise. The handle owns
/// the same inner error. It is for a caller that only borrows a member of an
/// aggregate and must give it to something that takes ownership.
pub fn share(e: &anyhow::Error) -> Option<anyhow::Error> {
    if e.chain().nth(1).is_some() {
        return None;
    }
    let shared = e.downcast_ref::<SharedAnyhow>()?;
    Some(anyhow::Error::new(SharedAnyhow(Arc::clone(&shared.0))))
}

/// Whether [`share`] would return a handle on `e`. This does not make one.
pub fn is_shared(e: &anyhow::Error) -> bool {
    e.chain().nth(1).is_none() && e.downcast_ref::<SharedAnyhow>().is_some()
}

/// One error the walker visits: a frame of an anyhow chain (a context, the
/// error it wraps, or one of that error's `source()`s).
#[derive(Clone, Copy)]
pub struct ErrorFrame<'a> {
    /// The anyhow error whose chain holds `item`.
    level: &'a anyhow::Error,
    item: &'a (dyn std::error::Error + 'static),
}

impl<'a> ErrorFrame<'a> {
    /// The frame as an error: its `Display` is the frame's own text.
    pub fn error(&self) -> &'a (dyn std::error::Error + 'static) {
        self.item
    }

    /// The error whose own chain holds the frame: the walked error, one member of
    /// an aggregate on it, or what a shared wrapper holds. For a member of an
    /// aggregate, this is that failure alone, without its siblings.
    pub fn level(&self) -> &'a anyhow::Error {
        self.level
    }

    /// The frame as a `T`, whether `T` is the error itself, one of its
    /// sources, or a context added with `.context(T)`.
    ///
    /// A context frame is a private anyhow type that std's downcast cannot see
    /// through. anyhow's downcast on the frame's level can, but it returns the
    /// outermost `T` on that level. So its answer counts only if it lies inside
    /// this frame's own object, which is where anyhow stores a context.
    ///
    /// A second `T` on the same level is therefore not found. Code that adds a
    /// `T` calls [`nest`] first, so that each `T` has a level of its own. The
    /// engine's stage frames do this.
    pub fn downcast_ref<T: std::error::Error + Send + Sync + 'static>(&self) -> Option<&'a T> {
        if let Some(t) = self.item.downcast_ref::<T>() {
            return Some(t);
        }
        let t = self.level.downcast_ref::<T>()?;
        let start = std::ptr::from_ref(self.item).cast::<u8>().addr();
        let end = start + std::mem::size_of_val(self.item);
        let at = std::ptr::from_ref(t).addr();
        (at >= start && at + std::mem::size_of::<T>() <= end).then_some(t)
    }
}

impl fmt::Debug for ErrorFrame<'_> {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        f.debug_tuple("ErrorFrame")
            .field(&self.item.to_string())
            .finish()
    }
}

/// The frames of `e`, outermost first. Each error shared by a memoizer is
/// replaced by the frames of its inner error. A [`MultiError`] is one frame here,
/// and its members are not visited. A renderer joins the text of these frames.
pub fn frames(e: &anyhow::Error) -> Vec<ErrorFrame<'_>> {
    let mut out = Vec::new();
    push_frames(e, &mut out);
    out
}

fn push_frames<'a>(level: &'a anyhow::Error, out: &mut Vec<ErrorFrame<'a>>) {
    for item in level.chain() {
        match item.downcast_ref::<SharedAnyhow>() {
            Some(shared) => push_frames(&shared.0, out),
            None => out.push(ErrorFrame { level, item }),
        }
    }
}

/// Visit every frame of `e`: in the order of [`frames`], and after a
/// [`MultiError`] frame, the frames of each member in turn. Stops at the first
/// `Break`.
///
/// It goes into an anyhow error only where a [`SharedAnyhow`] or a [`MultiError`]
/// holds it. An anyhow error can also be the std `source()` of another error, such
/// as the cause of a `TargetFailure` or of a provider's own wrapper. That one is
/// walked as plain std frames: its root error is found, but a typed *context* in
/// it is not. Look in such an error directly (the `source` of the
/// `TargetFailure`).
pub fn walk<'a, B>(
    e: &'a anyhow::Error,
    visit: &mut dyn FnMut(ErrorFrame<'a>) -> std::ops::ControlFlow<B>,
) -> std::ops::ControlFlow<B> {
    for item in e.chain() {
        if let Some(shared) = item.downcast_ref::<SharedAnyhow>() {
            walk(&shared.0, visit)?;
            continue;
        }
        visit(ErrorFrame { level: e, item })?;
        if let Some(multi) = item.downcast_ref::<MultiError>() {
            for member in &multi.0 {
                walk(member, visit)?;
            }
        }
    }
    std::ops::ControlFlow::Continue(())
}

/// Whether every failure in `e` is a `T`. That is so in two cases, and it looks
/// through [`SharedAnyhow`] wrappers as [`walk`] does:
///
/// - The chain of `e` holds a `T`. A context added with `.context(T)` counts, as
///   in [`ErrorFrame::downcast_ref`].
/// - The chain holds a [`MultiError`], and this is true of each of its members. A
///   `MultiError` with no members does not count.
///
/// [`find`] asks "is there a `T`". This asks "is there nothing else". For an
/// aggregate that holds a `T` beside another failure, `find` returns the `T` and
/// this returns `false`.
pub fn only<T: std::error::Error + Send + Sync + 'static>(e: &anyhow::Error) -> bool {
    only_where(e, &|frame| frame.downcast_ref::<T>().is_some())
}

/// [`only`], for frames that satisfy `is`.
pub fn only_where(e: &anyhow::Error, is: &dyn Fn(ErrorFrame<'_>) -> bool) -> bool {
    for item in e.chain() {
        if let Some(shared) = item.downcast_ref::<SharedAnyhow>() {
            return only_where(&shared.0, is);
        }
        if is(ErrorFrame { level: e, item }) {
            return true;
        }
        if let Some(multi) = item.downcast_ref::<MultiError>() {
            return !multi.0.is_empty() && multi.0.iter().all(|member| only_where(member, is));
        }
    }
    false
}

/// The first `T` in walk order: the outermost one.
pub fn find<T: std::error::Error + Send + Sync + 'static>(e: &anyhow::Error) -> Option<&T> {
    walk(e, &mut |f| match f.downcast_ref::<T>() {
        Some(t) => std::ops::ControlFlow::Break(t),
        None => std::ops::ControlFlow::Continue(()),
    })
    .break_value()
}

/// The last `T` in walk order: the innermost one. In a [`MultiError`], it is the
/// innermost one of the last member that holds any.
pub fn innermost<T: std::error::Error + Send + Sync + 'static>(e: &anyhow::Error) -> Option<&T> {
    let mut found = None;
    let std::ops::ControlFlow::Continue(()) = walk::<std::convert::Infallible>(e, &mut |f| {
        if let Some(t) = f.downcast_ref::<T>() {
            found = Some(t);
        }
        std::ops::ControlFlow::Continue(())
    });
    found
}

// ---- Stuck-cell inventory ----
//
// A thread dump says what each *thread* does. That does not help here, because
// the work is in parked futures on the heap. When a build is stuck, every thread
// is idle, and the dump says nothing about the thousands of awaits that are
// stuck. The inventory says *which* cells are incomplete, how many callers wait
// on each, and whether a live task still computes it.
//
// Unlike cycle detection and the phase trace, this is always on, because nobody
// can switch it on after a hang that they did not expect. `src/diag.rs` always
// installs the `SIGQUIT` handler for the same reason. It costs one registration
// for each new `Memoizer` (a few per request, not per target) and nothing per
// `once` call. All other work happens only when somebody asks for a dump.

/// One incomplete cell, as reported by [`inventory`].
#[derive(Debug, Clone)]
pub struct StuckCell {
    /// Which memoizer it belongs to (`result`, `spec`, `def`, …).
    pub tag: &'static str,
    /// `format!("{:?}")` of the cell key. For `mem_result`, this is the addr.
    pub key: String,
    /// How many callers want the value. `None` is for a source that cannot read
    /// this without blocking. The task cell always reports `Some`.
    pub waiters: Option<usize>,
    /// Whether the spawned task is still live. `false` on an incomplete cell
    /// means that it is stranded: the task died without publishing.
    pub has_driver: bool,
    /// How many aborted predecessors this cell's key has had. If the count keeps
    /// growing, the work is aborted and started again, and is not just slow.
    pub restarts: u32,
    /// How long the computation has been in flight. `None` as for `waiters`: the
    /// task cell always reports `Some`.
    pub age: Option<Duration>,
}

impl StuckCell {
    /// Callers wait on this cell, and no live task computes it.
    pub fn is_stranded(&self) -> bool {
        !self.has_driver && self.waiters.is_some_and(|n| n > 0)
    }

    /// Nobody awaits this cell, and it never finished.
    ///
    /// This is normally a short state and not a leak. When the last joiner
    /// leaves, the cell is evicted and its task is aborted, so the snapshot was
    /// taken during that. One such cell in one snapshot is normal. The same cell
    /// in several snapshots in a row means that its teardown is stuck.
    pub fn is_abandoned(&self) -> bool {
        !self.has_driver && self.waiters == Some(0)
    }
}

/// The cells of one `Memoizer`, without its key and value types.
trait CellSource: Send + Sync {
    /// Append this memoizer's incomplete cells. Returns `false` once the
    /// memoizer is gone, so the registry can drop the entry.
    fn collect(&self, out: &mut Vec<StuckCell>) -> bool;
}

static SOURCES: Mutex<Vec<Box<dyn CellSource>>> = Mutex::new(Vec::new());

/// The length of the registry at which its dead entries are next removed. After
/// each removal it is set to twice the entries that are left. So the average cost
/// per registration is constant, and a new `Memoizer` does not walk the whole
/// registry.
static PRUNE_AT: std::sync::atomic::AtomicUsize = std::sync::atomic::AtomicUsize::new(64);

fn sources() -> std::sync::MutexGuard<'static, Vec<Box<dyn CellSource>>> {
    SOURCES.lock().unwrap_or_else(|e| e.into_inner())
}

fn register_source(source: Box<dyn CellSource>) {
    let mut sources = sources();
    sources.push(source);
    // Every request builds its own memoizers. Without this, the registry would
    // grow for the life of the process, although most of its entries are dead.
    if sources.len() >= PRUNE_AT.load(Ordering::Relaxed) {
        let mut scratch = Vec::new();
        sources.retain(|s| s.collect(&mut scratch));
        PRUNE_AT.store(sources.len().saturating_mul(2).max(64), Ordering::Relaxed);
    }
}

/// Every incomplete cell of every live memoizer.
///
/// Stranded cells come first, then abandoned ones, then those with the most
/// waiters. So the start of the list shows best why a build is stuck.
pub fn inventory() -> Vec<StuckCell> {
    let mut out = Vec::new();
    {
        let mut sources = sources();
        sources.retain(|s| s.collect(&mut out));
    }
    out.sort_by(|a, b| {
        b.is_stranded()
            .cmp(&a.is_stranded())
            .then(b.is_abandoned().cmp(&a.is_abandoned()))
            .then(b.waiters.unwrap_or(0).cmp(&a.waiters.unwrap_or(0)))
            .then(a.tag.cmp(b.tag))
            .then(a.key.cmp(&b.key))
    });
    out
}

/// Render an [`inventory`] as text for a person, with at most `limit` cells. No
/// program should parse it.
pub fn render_inventory(cells: &[StuckCell], limit: usize) -> String {
    let mut out = String::new();
    if cells.is_empty() {
        out.push_str("  in-flight    none — no memoizer cell is incomplete\n");
        return out;
    }

    let stranded = cells.iter().filter(|c| c.is_stranded()).count();
    let mut by_tag: Vec<(&'static str, usize)> = Vec::new();
    for cell in cells {
        match by_tag.iter_mut().find(|(t, _)| *t == cell.tag) {
            Some((_, n)) => *n += 1,
            None => by_tag.push((cell.tag, 1)),
        }
    }
    by_tag.sort_by_key(|(_, n)| std::cmp::Reverse(*n));
    let parts: Vec<String> = by_tag.iter().map(|(tag, n)| format!("{n} {tag}")).collect();
    out.push_str(&format!("  in-flight    {}\n", parts.join(", ")));

    if stranded > 0 {
        // This comes first, because these cells never finish. They are not slow.
        out.push_str(&format!(
            "  stranded     {stranded} cell(s) have waiters but no driver — nobody will poll them\n"
        ));
    }

    let abandoned = cells.iter().filter(|c| c.is_abandoned()).count();
    if abandoned > 0 {
        out.push_str(&format!(
            "  abandoned    {abandoned} cell(s) have no awaiters left — teardown should be in \n  \
             {} flight; the same cell abandoned across snapshots is a stall\n",
            " ".repeat(11)
        ));
    }

    for cell in cells.iter().take(limit) {
        let waiters = match cell.waiters {
            Some(n) => n.to_string(),
            None => "?".to_string(),
        };
        let mark = if cell.is_stranded() {
            " STRANDED"
        } else if cell.is_abandoned() {
            " ABANDONED"
        } else {
            ""
        };
        let age = match cell.age {
            Some(a) => format!(" age={:.1}s", a.as_secs_f64()),
            None => String::new(),
        };
        let restarts = if cell.restarts > 0 {
            format!(" restarts={}", cell.restarts)
        } else {
            String::new()
        };
        out.push_str(&format!(
            "    [{}] {} waiters={waiters} driver={}{age}{restarts}{mark}\n",
            cell.tag, cell.key, cell.has_driver
        ));
    }
    if cells.len() > limit {
        out.push_str(&format!("    … and {} more\n", cells.len() - limit));
    }
    out
}

/// One reading of everything that [`render_report`] prints.
///
/// The report has three process-wide sources: [`inventory`],
/// [`dump_wait_graph`] and [`dump_phases`]. Each of them changes while a build
/// runs. So reading them is separate from formatting them. A caller can then
/// render one reading twice, e.g. once with a limit and once in full, and both
/// texts show the same cells.
///
/// The three sources are read one after the other, each under its own lock. So
/// they can disagree by what changed in between, which is fine for a diagnostic.
#[derive(Debug)]
pub struct ReportSnapshot {
    cells: Vec<StuckCell>,
    wait_graph: String,
    phases: String,
}

impl ReportSnapshot {
    /// Build a snapshot from given values, so that a test can check the exact
    /// output of [`render_report`]. A test cannot control what the registry of
    /// the process holds, so it could not reach cases such as an empty inventory
    /// or an abandoned cell. [`capture_report`] reads the live process.
    pub fn from_parts(cells: Vec<StuckCell>, wait_graph: String, phases: String) -> Self {
        Self {
            cells,
            wait_graph,
            phases,
        }
    }

    /// The cells of this snapshot, for a caller that gives the *same* cells to
    /// more than one renderer (`sample_once` of the stall watchdog). A second
    /// call to [`inventory`] could return other cells.
    pub fn cells(&self) -> &[StuckCell] {
        &self.cells
    }
}

/// Read the in-flight state once, for [`render_report`].
pub fn capture_report() -> ReportSnapshot {
    ReportSnapshot {
        cells: inventory(),
        wait_graph: dump_wait_graph(),
        phases: dump_phases(),
    }
}

/// Format a [`capture_report`] snapshot: every incomplete cell, the wait-for
/// graph, and the phase of each invocation.
///
/// It has no limit on the number of cells. The `SIGQUIT` dump and the companion
/// file of the stall watchdog both hold this same text, so a reader learns one
/// format and knows that it is complete. On purpose, no function captures and
/// renders in one call. The two writers could then come to use different
/// functions and disagree.
///
/// A section that is switched off says so. If it were missing, a reader would
/// think that there is nothing to report, and not that nothing was recorded.
pub fn render_report(snapshot: &ReportSnapshot) -> String {
    format!(
        "=== in-flight inventory ({} incomplete cells) ===\n{}\
         === memoizer wait-for graph ===\n{}\n\
         === memoizer phases (invocation -> next await) ===\n{}\n",
        snapshot.cells.len(),
        render_inventory(&snapshot.cells, usize::MAX),
        snapshot.wait_graph,
        snapshot.phases,
    )
}

pub struct Memoizer<K, V> {
    inner: task_cell::TaskInner<K, V>,
}

/// A memoizer await that takes longer than this panics and names its key. A
/// likely deadlock is then visible and does not hang forever. It is off by
/// default. To debug, set `HEPH_MEMOIZER_STALL_SECS=<seconds>`.
///
/// The value is kept in a `OnceLock`, because `std::env::var` takes a global
/// lock. Reading it on every call would serialize all waiters on that lock.
fn stall_threshold() -> Option<Duration> {
    static THRESHOLD: OnceLock<Option<Duration>> = OnceLock::new();
    *THRESHOLD.get_or_init(|| {
        let secs: u64 = std::env::var("HEPH_MEMOIZER_STALL_SECS")
            .ok()
            .as_deref()
            .and_then(|s| s.parse().ok())
            .unwrap_or(0);
        if secs == 0 {
            None
        } else {
            Some(Duration::from_secs(secs))
        }
    })
}

impl<K, V> Memoizer<K, V>
where
    K: std::hash::Hash + Eq + Send + Sync + 'static + fmt::Debug + Clone,
    V: Clone + Send + Sync + 'static,
{
    /// Every computation that suspends runs as a task on `handle`. The handle is
    /// given here and never looked up at spawn time. The module docs of
    /// `task_cell` describe the state machine and its guarantees.
    pub fn with_tag_task(tag: &'static str, handle: tokio::runtime::Handle) -> Self {
        Self {
            inner: task_cell::TaskInner::new(tag, handle),
        }
    }

    fn tag(&self) -> &'static str {
        self.inner.tag()
    }

    /// The memoized value, only if it is already *completed*. `None` if it is in
    /// flight or absent. This inserts nothing and joins no computation. So a
    /// caller can take a cheap path on a hit, e.g. record a dep edge with
    /// `note_dep` and skip a full `result`.
    ///
    /// Takes a borrowed key, as `HashMap::get` does, so that a hit needs no owned
    /// key and so no allocation.
    pub fn peek<Q>(&self, key: &Q) -> Option<V>
    where
        K: std::borrow::Borrow<Q>,
        Q: std::hash::Hash + Eq + ?Sized,
    {
        self.inner.peek(key)
    }

    /// The keys that satisfy `pred` and are being computed. A computation may have
    /// ended by the time the caller acts on its key. This walks the whole table,
    /// so do not use it on a hot path.
    pub fn in_flight_keys(&self, pred: impl Fn(&K) -> bool) -> Vec<K> {
        self.inner.in_flight_keys(pred)
    }

    /// Remove `key` if and only if its computation has completed and its value
    /// satisfies `pred`. The next call then computes it again. An in-flight
    /// computation is never touched. `pred` looks at the stored value, because a
    /// concurrent caller may already have replaced the value that this caller
    /// wants to remove.
    pub fn evict_if<Q>(&self, key: &Q, pred: impl FnOnce(&V) -> bool)
    where
        K: std::borrow::Borrow<Q>,
        Q: std::hash::Hash + Eq + ?Sized,
    {
        self.inner.evict_if(key, pred);
    }

    /// Make `value`, which was computed elsewhere, the value of `key`. If `key`
    /// already has a value, it is replaced only if `over` allows it. Returns the
    /// value that `key` then has, and every other caller gets that same value. A
    /// computation of `key` that is still running is aborted, and its waiters get
    /// that value too.
    pub fn settle(&self, key: &K, value: V, over: impl FnOnce(&V) -> bool) -> V {
        self.inner.settle(key, value, over)
    }

    pub async fn process<F, Fut>(&self, key: K, f: F) -> V
    where
        F: FnOnce() -> Fut,
        Fut: Future<Output = V> + Send + 'static,
    {
        self.inner.process(key, f).await
    }
}

/// Run a memoized computation, and turn a panic into an `Err` for every awaiter.
///
/// Without this, a panic drops the task before it publishes, and the cell is
/// poisoned. The waiters then get an error that does not hold the panic message.
///
/// The waiters must get an error and not a panic. Host workers await calls such
/// as `provider_get`, `provider_list` and `driver_parse` with nothing between
/// them and the `extern "C"` seam. An unwind across that seam aborts the process.
/// Plugin code can panic, because the lints `unwrap_used` and `panic` only warn.
/// `hcore::blocking` turns a panic into an error in the same way.
async fn guard_panics<T, Fut>(fut: Fut) -> Result<T, Arc<anyhow::Error>>
where
    Fut: Future<Output = anyhow::Result<T>>,
{
    match std::panic::AssertUnwindSafe(fut).catch_unwind().await {
        Ok(r) => r.map_err(Arc::new),
        Err(panic) => {
            let msg = crate::panics::panic_text(&*panic);
            Err(Arc::new(anyhow::anyhow!("memoized task panicked: {msg}")))
        }
    }
}

async fn await_with_stall_check<V, K, Fut>(waiter: Fut, key: &K, tag: &'static str) -> V
where
    Fut: Future<Output = V>,
    K: fmt::Debug,
{
    let Some(threshold) = stall_threshold() else {
        return waiter.await;
    };
    // `timeout_without_reactor` needs `Unpin`, and a pinned `&mut` is `Unpin`.
    let waiter = std::pin::pin!(waiter);
    match stall::timeout_without_reactor(threshold, waiter).await {
        Ok(v) => v,
        Err(()) => {
            // Only for debugging (`HEPH_MEMOIZER_STALL_SECS`). The panic reports
            // a likely deadlock with all the state that can help. The wait-for
            // graph is there for a hang across tasks that the cycle detection
            // missed.
            let in_flight = current_frame()
                .map(|f| {
                    format_frame_stack(&f)
                        .into_iter()
                        .enumerate()
                        .map(|(i, l)| format!("    {i:>2}: {l}"))
                        .collect::<Vec<_>>()
                        .join("\n")
                })
                .unwrap_or_else(|| "    (none — task_local not scoped here)".to_string());
            let wait_graph_dump = dump_wait_graph();
            let phases_dump = dump_phases();
            let me = current_parent_invocation_id().unwrap_or(0);
            #[expect(
                clippy::panic,
                reason = "debug-only stall detector; opt-in via env var"
            )]
            {
                panic!(
                    "[memoizer:{tag}] STALLED for {:?} on key={key:?}\n\
                     current invocation id: {me}\n\
                     IN_FLIGHT frames (root first):\n{in_flight}\n\
                     wait-for graph:\n{wait_graph_dump}\n\
                     phases (invocation -> phase):\n{phases_dump}\n\
                     Unset HEPH_MEMOIZER_STALL_SECS to disable this check.",
                    threshold
                );
            }
        }
    }
}

/// Format the full wait-for graph for the stall panic and the in-flight report:
/// every live cell with its owner, and every invocation that waits.
pub fn dump_wait_graph() -> String {
    if !cycle_detection_enabled() {
        return "  (cycle detection disabled — set HEPH_DEBUG_MEMOIZER_CYCLE=1)".to_string();
    }
    format_wait_graph()
}

/// [`dump_wait_graph`] without the check that cycle detection is on. A test
/// cannot turn it on, because `cycle_detection_enabled` keeps its first answer
/// for the whole process.
fn format_wait_graph() -> String {
    format_wait_graph_from(wait_graph())
}

/// Takes the mutex as a parameter, so that a test can poison a `Mutex` of its
/// own and not the static of the process, as for [`format_phases_from`].
fn format_wait_graph_from(m: &Mutex<WaitGraph>) -> String {
    // `try_lock`, and ignore poisoning, for the reasons in `format_phases_from`.
    // With `HEPH_DEBUG_MEMOIZER_CYCLE=1`, every `once()` takes this mutex, so a
    // blocking `lock()` could wait for as long as the engine stays busy.
    let wg = match m.try_lock() {
        Ok(g) => g,
        Err(std::sync::TryLockError::Poisoned(e)) => e.into_inner(),
        Err(std::sync::TryLockError::WouldBlock) => {
            return "  (not sampled — the wait-for graph was busy; the engine is still running)"
                .to_string();
        }
    };
    let mut out = String::new();
    if wg.cells.is_empty() && wg.waiting.is_empty() {
        out.push_str("  (empty)");
        return out;
    }
    out.push_str("  cells (owned):\n");
    if wg.cells.is_empty() {
        out.push_str("    (none)\n");
    } else {
        let mut cells: Vec<_> = wg.cells.iter().collect();
        cells.sort_by_key(|(id, _)| (id.0, id.1));
        for ((tag, key_hash), rec) in cells {
            out.push_str(&format!(
                "    [{tag}] {} (owner={})  key_hash={key_hash:016x}\n",
                rec.debug_key, rec.owner,
            ));
        }
    }
    out.push_str("  waiting (invocation -> cells):\n");
    if wg.waiting.is_empty() {
        out.push_str("    (none)\n");
    } else {
        let mut waits: Vec<_> = wg.waiting.iter().collect();
        waits.sort_by_key(|(inv, _)| **inv);
        for (inv, cells) in waits {
            let mut sorted_cells: Vec<&CellId> = cells.iter().collect();
            sorted_cells.sort_by_key(|c| (c.0, c.1));
            for cell_id in sorted_cells {
                let dk = wg
                    .cells
                    .get(cell_id)
                    .map(|r| r.debug_key.as_ref())
                    .unwrap_or("<missing>");
                out.push_str(&format!(
                    "    inv {inv} -> [{}] {dk}  key_hash={:016x}\n",
                    cell_id.0, cell_id.1,
                ));
            }
        }
    }
    if out.ends_with('\n') {
        out.pop();
    }
    out
}

impl<K, T> Memoizer<K, Result<T, Arc<anyhow::Error>>>
where
    K: std::hash::Hash + Eq + Send + Sync + 'static + fmt::Debug + Clone,
    T: Clone + Send + Sync + 'static,
{
    /// The value of `key`, computed by `f` at most once for all concurrent callers.
    ///
    /// All waiters share an error, so it is in an `Arc`. A caller can look at it
    /// (e.g. with `downcast_ref`) before it makes an `anyhow::Error` of it with
    /// `unwrap_arc_err`.
    ///
    /// With `HEPH_DEBUG_MEMOIZER_CYCLE=1`, a call that closes a cycle returns a
    /// [`MemoizerCycleError`] and does not wait. Callers find it with
    /// [`downcast_chain_ref::<MemoizerCycleError>`] and treat it as a cycle.
    ///
    /// A `MemoizerCycleError` is NOT cached, also when it comes from an inner
    /// memoizer call. It is only true for the current call chain. Its cell is
    /// evicted before this returns, so that a later caller with no cycle computes
    /// the real result.
    ///
    /// A wait that would never end (see [`try_once`](Self::try_once)) is an error
    /// too, a [`WaitCycle`]. Only this caller gets it, and the cell is not
    /// affected.
    pub async fn once<F, Fut>(&self, key: K, f: F) -> Result<T, Arc<anyhow::Error>>
    where
        F: FnOnce() -> Fut + Send + 'static,
        Fut: Future<Output = anyhow::Result<T>> + Send + 'static,
    {
        let done = self.try_once(key, f).await;
        done.unwrap_or_else(|refused| Err(Arc::new(refused.into())))
    }

    /// [`once`](Self::once) for a caller that can do without the value. If the
    /// computation of `key` waits on this caller, the wait is refused with
    /// [`WaitCycle`]. `key` is still computed for everyone else who asked.
    pub async fn try_once<F, Fut>(
        &self,
        key: K,
        f: F,
    ) -> Result<Result<T, Arc<anyhow::Error>>, WaitCycle>
    where
        F: FnOnce() -> Fut + Send + 'static,
        Fut: Future<Output = anyhow::Result<T>> + Send + 'static,
    {
        let tag = self.tag();

        // Fast path. Everything below serves only the debug cycle detector.
        if !cycle_detection_enabled() {
            return self.process_result(key, || guard_panics(f())).await;
        }

        let key_hash = compute_key_hash(&key);
        let debug_key: Arc<str> = Arc::from(format!("{:?}", key));

        // Self-recursion: if this key is already in the IN_FLIGHT chain, this
        // call would await its own in-flight future.
        if let Some(reentry) = check_recursion(tag, key_hash) {
            let stack = format_frame_stack(&reentry);
            return Ok(Err(Arc::new(anyhow::Error::new(MemoizerCycleError {
                tag,
                key: debug_key.to_string(),
                kind: CycleKind::SelfRecursion,
                stack,
            }))));
        }

        let cell_id: CellId = (tag, key_hash);
        let me = fresh_invocation_id();
        let parent = current_parent_invocation_id();

        // Wait-for cycle check. `waiting[I]` is the set of cells that invocation
        // `I` is blocked on. This call adds up to two edges:
        //
        //   * `waiting[parent]` gets the cell, because the parent invocation is
        //     blocked on it through this call. A parent can have many children in
        //     `try_join_all`. Each child adds an edge, so the detector can go
        //     through any of them.
        //   * `waiting[me]` gets the cell, because this call is blocked on it.
        //     The owner of the cell adds no such edge. It would be a loop
        //     (`cell -> me -> cell`) that is not a deadlock. A cycle through the
        //     owner is still found: when the owner's computation calls `once()`
        //     itself, that call adds an edge from its parent, which is the owner.
        //
        // Only a *new waiter* on a cell that somebody else owns looks for a
        // cycle. A new cell waits on nothing yet, so its owner closes no cycle.
        let mut became_owner = false;
        let mut waiter_registered = false;
        {
            let mut wg = wait_graph().lock().expect("wait_graph poisoned");
            match wg.cells.get(&cell_id).map(|c| c.owner) {
                None => {
                    wg.cells.insert(
                        cell_id,
                        CellRecord {
                            owner: me,
                            debug_key: Arc::clone(&debug_key),
                        },
                    );
                    became_owner = true;
                    if let Some(p) = parent {
                        wg.add_wait(p, cell_id);
                    }
                }
                Some(_) => {
                    wg.add_wait(me, cell_id);
                    waiter_registered = true;
                    if let Some(p) = parent {
                        wg.add_wait(p, cell_id);
                    }
                    if let Some(path) = wg.find_cycle(me) {
                        let stack = wg.format_cycle(&path);
                        wg.remove_wait(me, cell_id);
                        if let Some(p) = parent {
                            wg.remove_wait(p, cell_id);
                        }
                        return Ok(Err(Arc::new(anyhow::Error::new(MemoizerCycleError {
                            tag,
                            key: debug_key.to_string(),
                            kind: CycleKind::CrossTask,
                            stack,
                        }))));
                    }
                }
            }
        }

        let frame = push_frame(tag, key_hash, Arc::clone(&debug_key), me);
        let key_for_evict = key.clone();

        // The *cell's* future gets a scope of its own, not only this await.
        //
        // `IN_FLIGHT` is a task-local, and the cell's future does not stay on its
        // creator's task. With this scope, `IN_FLIGHT` is always the call chain
        // that created the cell, whatever task polls it. `check_recursion` needs
        // exactly that chain. With another one, it could report `SelfRecursion`
        // for a graph that has no cycle. The wait-for graph finds the cycles
        // between two chains.
        let creator_frame = frame.clone();
        let result = IN_FLIGHT
            .scope(
                frame,
                self.process_result(key, move || {
                    IN_FLIGHT.scope(creator_frame, guard_panics(f()))
                }),
            )
            .await;

        // Remove only what this call added.
        {
            let mut wg = wait_graph().lock().expect("wait_graph poisoned");
            if waiter_registered {
                wg.remove_wait(me, cell_id);
            }
            if let Some(p) = parent
                && (became_owner || waiter_registered)
            {
                wg.remove_wait(p, cell_id);
            }
            if became_owner {
                wg.cells.remove(&cell_id);
            }
        }

        // Drop the phase that the body recorded under this invocation id. Without
        // this, the map would keep an entry for every completed invocation, and
        // the dump would show phases of work that is not in flight.
        if phase_trace_enabled() {
            phases().lock().expect("phases mutex poisoned").remove(&me);
        }

        if let Ok(Err(arc)) = &result
            && downcast_chain_ref::<MemoizerCycleError>(arc).is_some()
        {
            self.evict_cached_cycle_error(&key_for_evict);
        }
        result
    }

    /// The value of `key`, if it is computed or being computed. In the second case
    /// this waits for it. `None` if nobody computes it. This never computes the
    /// value itself, and leaves nothing behind.
    ///
    /// The wait can close a cycle, like any other wait. A [`look`] in that cycle
    /// is then given up. If the cycle has no look, this wait is refused, and the
    /// result is `None` too.
    pub async fn join(&self, key: &K) -> Option<Result<T, Arc<anyhow::Error>>> {
        task_cell::catch_poison(async { self.inner.join(key).await.transpose() })
            .await
            .transpose()
    }

    /// `try_process`, but a poisoned cell gives an `Err`. A poisoned cell panics
    /// its joiners (`task_cell::wait_done`), and this catches that panic. So a
    /// runtime that shut down, or a panic outside the guard, only fails a target.
    /// It does not unwind into a cdylib seam, which would abort the process. Any
    /// other panic is resumed, so the stall panic for debugging is not hidden.
    async fn process_result<F, Fut>(
        &self,
        key: K,
        f: F,
    ) -> Result<Result<T, Arc<anyhow::Error>>, WaitCycle>
    where
        F: FnOnce() -> Fut + Send + 'static,
        Fut: Future<Output = Result<T, Arc<anyhow::Error>>> + Send + 'static,
    {
        let done = task_cell::catch_poison(async {
            match self.inner.try_process(key, f).await {
                Ok(done) => done.map(Ok),
                Err(refused) => Ok(Err(refused)),
            }
        });
        match done.await {
            Ok(Ok(v)) => Ok(Ok(v)),
            Ok(Err(refused)) => Err(refused),
            Err(e) => Ok(Err(e)),
        }
    }

    /// Evict `key` if and only if its cell completed with a cycle error.
    ///
    /// A cycle error is only true for the call chain that produced it, so it must
    /// not stay memoized. Each of the N waiters that got the error runs this
    /// eviction. From the second one on, a later caller may already have built a
    /// fresh cell under the same key. A plain `remove(key)` could then evict that
    /// cell. If it were in flight, the next caller would compute the value a second
    /// time. If it were completed, its real value would be lost. So this checks the
    /// stored value, and never touches a cell that is in flight.
    fn evict_cached_cycle_error(&self, key: &K) {
        let holds_cycle_error = |v: &Result<T, Arc<anyhow::Error>>| match v {
            Err(e) => downcast_chain_ref::<MemoizerCycleError>(e).is_some(),
            Ok(_) => false,
        };
        self.inner.evict_if(key, holds_cycle_error);
    }
}

// ---- Spawn helpers ----

/// Spawn `fut` on a task that inherits the caller's IN_FLIGHT call chain. A plain
/// `tokio::spawn` does not pass task-locals on. Use this in place of
/// `tokio::spawn` everywhere that `Memoizer::once` can reach.
///
/// The first `once()` on the spawned task then has the caller's invocation as its
/// parent in the wait-for graph. So the cycle detection can follow the spawned
/// work from the caller. The chain exists only with
/// `HEPH_DEBUG_MEMOIZER_CYCLE=1`.
///
/// A wait of the task always counts as a wait of the caller ([`WaitCtx`]). So the
/// caller must wait for the task.
pub fn spawn_with_cycle_ctx<F>(fut: F) -> tokio::task::JoinHandle<F::Output>
where
    F: Future + Send + 'static,
    F::Output: Send + 'static,
{
    let fut = WaitCtx::current().scope(fut);
    if !cycle_detection_enabled() {
        return tokio::spawn(fut);
    }
    let inherited_frame = current_frame();
    tokio::spawn(async move { IN_FLIGHT.scope(inherited_frame, fut).await })
}

/// [`spawn_with_cycle_ctx`] on a given runtime
/// [`Handle`](tokio::runtime::Handle). It is for a caller with no current runtime,
/// such as an `extern "C"` entry point of a plugin. There, a plain `tokio::spawn`
/// would panic, or use whichever runtime is current.
///
/// The task inherits the call chain in the same way. So with
/// `HEPH_DEBUG_MEMOIZER_CYCLE=1`, a cycle through the seam is an error and not a
/// hang. Unlike in [`spawn_with_cycle_ctx`], a wait of the task does not count as
/// a wait of the caller.
pub fn spawn_on_with_cycle_ctx<F>(
    handle: &tokio::runtime::Handle,
    fut: F,
) -> tokio::task::JoinHandle<F::Output>
where
    F: Future + Send + 'static,
    F::Output: Send + 'static,
{
    if !cycle_detection_enabled() {
        return handle.spawn(fut);
    }
    let inherited_frame = current_frame();
    handle.spawn(async move { IN_FLIGHT.scope(inherited_frame, fut).await })
}

/// [`spawn_with_cycle_ctx`] for a task of a `JoinSet`.
pub fn join_set_spawn<F>(set: &mut tokio::task::JoinSet<F::Output>, fut: F)
where
    F: Future + Send + 'static,
    F::Output: Send + 'static,
{
    let fut = WaitCtx::current().scope(fut);
    if !cycle_detection_enabled() {
        set.spawn(fut);
        return;
    }
    let inherited_frame = current_frame();
    set.spawn(async move { IN_FLIGHT.scope(inherited_frame, fut).await });
}

#[cfg(test)]
mod tests {
    /// The runtime that the memoizers of these tests spawn on. Sync and async
    /// tests share it. A caller may join a cell from another runtime.
    fn test_handle() -> tokio::runtime::Handle {
        static RT: OnceLock<tokio::runtime::Runtime> = OnceLock::new();
        RT.get_or_init(|| {
            tokio::runtime::Builder::new_multi_thread()
                // The tests run in parallel on this one runtime. With enough
                // workers, a slow body of one test does not delay the aborts of
                // the others.
                .worker_threads(4)
                .enable_all()
                .build()
                .expect("test runtime")
        })
        .handle()
        .clone()
    }

    /// Wait at most 5 seconds until `pred` is true. A cell is not torn down when
    /// its awaiter is dropped. The abort and the destructors run later, when the
    /// runtime processes them.
    async fn eventually(what: &str, mut pred: impl FnMut() -> bool) {
        let deadline = std::time::Instant::now() + Duration::from_secs(5);
        while !pred() {
            assert!(
                std::time::Instant::now() < deadline,
                "timed out waiting for: {what}"
            );
            tokio::task::yield_now().await;
        }
    }

    use super::*;
    use enclose::enclose;
    use std::sync::Arc;
    use std::sync::atomic::{AtomicUsize, Ordering};
    use tokio::time::{Duration, sleep};

    /// Sets a flag when dropped, so a test can see that an abandoned computation
    /// released what it held.
    struct DropFlag(std::sync::Arc<std::sync::atomic::AtomicBool>);

    impl Drop for DropFlag {
        fn drop(&mut self) {
            self.0.store(true, std::sync::atomic::Ordering::SeqCst);
        }
    }

    /// A value from elsewhere ends a computation that is still running. All its
    /// waiters get that value, and what the computation held is released. A value
    /// that is already there stays, unless `over` allows its replacement.
    #[tokio::test]
    async fn a_key_is_settled_once() {
        let m: Memoizer<&str, u32> = Memoizer::with_tag_task("settle-test", test_handle());
        let dropped = Arc::new(std::sync::atomic::AtomicBool::new(false));
        let held = DropFlag(Arc::clone(&dropped));
        let mut first = Box::pin(m.process("k", move || async move {
            let _held = held;
            futures::future::pending::<u32>().await
        }));
        let mut second = Box::pin(m.process("k", || async { 7 }));
        assert!(futures::poll!(&mut first).is_pending());
        assert!(futures::poll!(&mut second).is_pending());
        assert_eq!(m.settle(&"k", 1, |_| true), 1);
        assert_eq!((first.await, second.await), (1, 1));
        eventually("the body is dropped", || dropped.load(Ordering::SeqCst)).await;

        assert_eq!(m.settle(&"k", 2, |_| false), 1);
        assert_eq!(m.process("k", || async { 7 }).await, 1);
        assert_eq!(m.settle(&"k", 3, |there| *there == 1), 3);
        assert_eq!(m.peek(&"k"), Some(3));
        assert_eq!(m.settle(&"unasked", 4, |_| false), 4);
        assert_eq!(m.process("unasked", || async { 7 }).await, 4);
    }

    /// A computation ended by [`Memoizer::settle`] is dropped before the next one
    /// for its key begins, as an abandoned one is.
    #[tokio::test]
    async fn a_settled_computation_has_no_other_beside_it() {
        let m: Memoizer<&str, u32> = Memoizer::with_tag_task("settle-grave-test", test_handle());
        let dropped = Arc::new(std::sync::atomic::AtomicBool::new(false));
        let held = DropFlag(Arc::clone(&dropped));
        let mut first = Box::pin(m.process("k", move || async move {
            let _held = held;
            futures::future::pending::<u32>().await
        }));
        assert!(futures::poll!(&mut first).is_pending());
        m.settle(&"k", 1, |_| false);
        m.evict_if(&"k", |_| true);
        let over = m.process(
            "k",
            || async move { u32::from(dropped.load(Ordering::SeqCst)) },
        );
        assert_eq!(over.await, 1);
    }

    /// A settled value can come before or after the computation's own value. In
    /// both cases, all callers get the same one.
    #[tokio::test(flavor = "multi_thread", worker_threads = 4)]
    async fn a_value_settled_as_the_computation_ends_is_one_value() {
        for _ in 0..500 {
            let m: Arc<Memoizer<&str, u32>> =
                Arc::new(Memoizer::with_tag_task("settle-race-test", test_handle()));
            let compute = || async {
                tokio::task::yield_now().await;
                1
            };
            let asked = [(), ()].map(|()| {
                let m = Arc::clone(&m);
                tokio::spawn(async move { m.process("k", compute).await })
            });
            let settled = {
                let m = Arc::clone(&m);
                tokio::spawn(async move { m.settle(&"k", 2, |_| false) })
            };
            let settled = settled.await.expect("settles");
            for asked in asked {
                assert_eq!(asked.await.expect("computes"), settled);
            }
            assert_eq!(m.peek(&"k"), Some(settled));
        }
    }

    /// Without the cancellation, a computation that nobody awaits keeps what it
    /// holds, such as a worker permit. Enough of them hold every permit, and the
    /// build stops while it is idle.
    #[tokio::test]
    async fn dropping_the_last_awaiter_cancels_the_computation() {
        let m: Memoizer<String, u32> =
            Memoizer::with_tag_task("abandon-cancel-test", test_handle());
        let dropped = std::sync::Arc::new(std::sync::atomic::AtomicBool::new(false));

        let entered = std::sync::Arc::new(std::sync::atomic::AtomicBool::new(false));
        let mut only = Box::pin(m.process("k".to_string(), {
            let dropped = std::sync::Arc::clone(&dropped);
            let entered = std::sync::Arc::clone(&entered);
            move || async move {
                // In place of a worker permit. It is held across the await, so it
                // is released only if the future itself is dropped.
                let _held = DropFlag(dropped);
                entered.store(true, std::sync::atomic::Ordering::SeqCst);
                futures::future::pending::<u32>().await
            }
        }));
        assert!(futures::poll!(&mut only).is_pending());
        // Wait until the body has started and holds the permit. An abort before
        // its first poll is correct too, but this test would then prove nothing.
        eventually("the body takes the stand-in permit", || {
            entered.load(std::sync::atomic::Ordering::SeqCst)
        })
        .await;
        assert!(
            !dropped.load(std::sync::atomic::Ordering::SeqCst),
            "still awaited, so still wanted"
        );

        drop(only);
        eventually(
            "an abandoned computation is dropped, releasing what it held",
            || dropped.load(std::sync::atomic::Ordering::SeqCst),
        )
        .await;
    }

    /// A cancellation evicts the key, so the next caller builds a fresh cell.
    /// Without the eviction, that caller would join a cell whose task is aborted,
    /// and would never get a value.
    #[tokio::test]
    async fn a_cancelled_key_is_recomputed_by_the_next_caller() {
        let m: Memoizer<String, u32> =
            Memoizer::with_tag_task("abandon-recompute-test", test_handle());

        let mut abandoned = Box::pin(m.process("k".to_string(), || async {
            futures::future::pending::<u32>().await
        }));
        assert!(futures::poll!(&mut abandoned).is_pending());
        drop(abandoned);

        let v = tokio::time::timeout(
            Duration::from_secs(5),
            m.process("k".to_string(), || async { 7 }),
        )
        .await
        .expect("a later caller must not park on the cancelled cell");
        assert_eq!(v, 7);
    }

    /// A computation is abandoned only when its last awaiter leaves. A joiner that
    /// stays keeps it alive and gets its value.
    #[tokio::test]
    async fn a_remaining_awaiter_keeps_the_computation_alive() {
        let m: Memoizer<String, u32> =
            Memoizer::with_tag_task("abandon-joiner-test", test_handle());
        let gate = std::sync::Arc::new(tokio::sync::Notify::new());
        let dropped = std::sync::Arc::new(std::sync::atomic::AtomicBool::new(false));

        let mut leaves = Box::pin(m.process("k".to_string(), {
            let gate = std::sync::Arc::clone(&gate);
            let dropped = std::sync::Arc::clone(&dropped);
            move || async move {
                let _held = DropFlag(dropped);
                gate.notified().await;
                11
            }
        }));
        assert!(futures::poll!(&mut leaves).is_pending());

        // Joins the same cell; its closure is never invoked.
        let mut stays = Box::pin(m.process("k".to_string(), || async { 99 }));
        assert!(futures::poll!(&mut stays).is_pending());

        drop(leaves);
        // Give a wrong cancellation the time to happen.
        for _ in 0..20 {
            tokio::task::yield_now().await;
        }
        assert!(
            !dropped.load(std::sync::atomic::Ordering::SeqCst),
            "a computation someone is still awaiting must not be cancelled"
        );

        // `notify_one` stores a permit. The body may not have registered yet, and
        // it would then miss a `notify_waiters`.
        gate.notify_one();
        let v = tokio::time::timeout(Duration::from_secs(5), &mut stays)
            .await
            .expect("the surviving awaiter must still be served");
        assert_eq!(v, 11, "and served the original computation's value");
    }

    /// An abandoned computation is dropped even if somebody still holds the waker
    /// that it was polled with. Real leaf futures store that waker outside
    /// themselves: a `tokio::sync::oneshot` in its channel, a `Semaphore` in its
    /// wait list, `hcore::blocking::run` in the join slot of its task. If a stored
    /// waker kept the computation alive, it would keep its worker permit forever.
    ///
    /// `futures::future::pending()` never stores its waker, so the tests above
    /// cannot show this.
    #[tokio::test]
    async fn cancellation_survives_a_leaf_that_stores_its_waker() {
        let m: Memoizer<String, u32> = Memoizer::with_tag_task("abandon-waker-test", test_handle());
        let dropped = std::sync::Arc::new(std::sync::atomic::AtomicBool::new(false));
        // In place of the channel or wait list that holds the waker outside the
        // future itself.
        let stash: std::sync::Arc<Mutex<Option<std::task::Waker>>> =
            std::sync::Arc::new(Mutex::new(None));

        let mut only = Box::pin(m.process("k".to_string(), {
            let dropped = std::sync::Arc::clone(&dropped);
            let stash = std::sync::Arc::clone(&stash);
            move || async move {
                let _held = DropFlag(dropped);
                futures::future::poll_fn(move |cx| {
                    *stash.lock().expect("stash") = Some(cx.waker().clone());
                    std::task::Poll::<u32>::Pending
                })
                .await
            }
        }));
        assert!(futures::poll!(&mut only).is_pending());
        // A stored waker also shows that the body started before it is abandoned.
        eventually("the leaf stores its waker", || {
            stash.lock().expect("stash").is_some()
        })
        .await;

        drop(only);
        eventually("a leaf-stored waker does not block cancellation", || {
            dropped.load(std::sync::atomic::Ordering::SeqCst)
        })
        .await;
    }

    /// An outer cell awaits an inner cell that holds a worker permit. When the last
    /// awaiter of the outer cell leaves (fail-fast), both computations are
    /// cancelled. If only the outer one were, the inner one would hold its permit
    /// for the life of the process.
    #[tokio::test]
    async fn abandoning_the_outer_cell_cascades_to_the_inner_computation() {
        let outer: std::sync::Arc<Memoizer<String, u32>> = std::sync::Arc::new(
            Memoizer::with_tag_task("abandon-chain-outer", test_handle()),
        );
        let inner: std::sync::Arc<Memoizer<String, u32>> = std::sync::Arc::new(
            Memoizer::with_tag_task("abandon-chain-inner", test_handle()),
        );
        let dropped = std::sync::Arc::new(std::sync::atomic::AtomicBool::new(false));
        // The test holds the waker of the inner body past the drop, as a oneshot
        // sender or the wait list of a semaphore does.
        let stash: std::sync::Arc<Mutex<Option<std::task::Waker>>> =
            std::sync::Arc::new(Mutex::new(None));

        let mut only = Box::pin(outer.process("addr".to_string(), {
            let inner = std::sync::Arc::clone(&inner);
            let dropped = std::sync::Arc::clone(&dropped);
            let stash = std::sync::Arc::clone(&stash);
            move || async move {
                inner
                    .process("addr".to_string(), move || async move {
                        // Do not use `futures::future::pending()` here. It stores
                        // no waker, so the test could pass when a stored waker
                        // keeps the computation alive.
                        let _permit = DropFlag(dropped);
                        futures::future::poll_fn(move |cx| {
                            *stash.lock().expect("stash") = Some(cx.waker().clone());
                            std::task::Poll::<u32>::Pending
                        })
                        .await
                    })
                    .await
            }
        }));
        assert!(futures::poll!(&mut only).is_pending());
        eventually("the leaf stores its waker", || {
            stash.lock().expect("stash").is_some()
        })
        .await;
        assert!(!dropped.load(std::sync::atomic::Ordering::SeqCst));

        drop(only);
        eventually(
            "the cascade releases what the inner computation holds",
            || dropped.load(std::sync::atomic::Ordering::SeqCst),
        )
        .await;
    }

    /// The engine's chain of cells: `result` awaits `locked_result`, which awaits
    /// `execute_cache`, which holds a semaphore permit. Fail-fast drops the only
    /// awaiter of `result` while the innermost body waits for a blocking job.
    ///
    /// Without a cancellation of every cell in the chain, the permit never comes
    /// back. The build then stops when all permits are held this way. The inner
    /// cells would still look healthy in a report, because each has a waiter.
    ///
    /// The innermost wait stores its waker, as `hcore::blocking::run` does while it
    /// awaits its `JoinHandle`. Do not use `futures::future::pending()` in its
    /// place, because that stores no waker. The check of `stash` below fails if
    /// somebody does.
    #[tokio::test]
    async fn abandoned_chain_returns_the_worker_permit_to_the_semaphore() {
        let mem_result: Arc<Memoizer<String, u32>> =
            Arc::new(Memoizer::with_tag_task("repro-result", test_handle()));
        let mem_locked: Arc<Memoizer<String, u32>> = Arc::new(Memoizer::with_tag_task(
            "repro-locked_result",
            test_handle(),
        ));
        let mem_execute: Arc<Memoizer<String, u32>> = Arc::new(Memoizer::with_tag_task(
            "repro-execute_cache",
            test_handle(),
        ));

        let permits = Arc::new(tokio::sync::Semaphore::new(1));
        // The test holds the waker past the drop, as the join slot in
        // `blocking::run` does. So the job can wake the chain after it is torn
        // down.
        let stash: Arc<Mutex<Option<std::task::Waker>>> = Arc::new(Mutex::new(None));
        let job_done = Arc::new(std::sync::atomic::AtomicBool::new(false));

        let mut outer = Box::pin(mem_result.process("//pkg:tgt".to_string(), {
            enclose!((mem_locked, mem_execute, permits, stash, job_done) move || async move {
                mem_locked
                    .process("//pkg:tgt".to_string(), move || async move {
                        mem_execute
                            .process("//pkg:tgt".to_string(), move || async move {
                                let _permit = permits
                                    .acquire_owned()
                                    .await
                                    .expect("semaphore is never closed");
                                futures::future::poll_fn(move |cx| {
                                    if job_done.load(std::sync::atomic::Ordering::SeqCst) {
                                        return std::task::Poll::Ready(7u32);
                                    }
                                    *stash.lock().expect("stash") = Some(cx.waker().clone());
                                    std::task::Poll::Pending
                                })
                                .await
                            })
                            .await
                    })
                    .await
            })
        }));

        assert!(futures::poll!(&mut outer).is_pending());
        eventually("the parked execute computation holds the permit", || {
            permits.available_permits() == 0
        })
        .await;
        eventually("the leaf stores its waker", || {
            stash.lock().expect("stash").is_some()
        })
        .await;
        let in_flight = |tag: &str| inventory().into_iter().filter(|c| c.tag == tag).count();
        for tag in ["repro-result", "repro-locked_result", "repro-execute_cache"] {
            assert_eq!(
                in_flight(tag),
                1,
                "one in-flight {tag} cell before the drop"
            );
        }

        // Fail-fast drops the only awaiter of the `result` cell.
        drop(outer);

        eventually(
            "the worker permit returns when the chain is abandoned",
            || permits.available_permits() == 1,
        )
        .await;

        // The blocking job finishes *after* the chain is abandoned. Its wake must
        // do no harm.
        job_done.store(true, std::sync::atomic::Ordering::SeqCst);
        if let Some(waker) = stash.lock().expect("stash").take() {
            waker.wake();
        }

        let reacquired =
            tokio::time::timeout(Duration::from_secs(5), Arc::clone(&permits).acquire_owned())
                .await;
        assert!(
            reacquired.is_ok(),
            "a later target must be able to take the permit the abandoned chain held"
        );
        drop(reacquired);

        for tag in ["repro-result", "repro-locked_result", "repro-execute_cache"] {
            assert_eq!(
                in_flight(tag),
                0,
                "the cascade must evict the {tag} layer, not orphan it"
            );
        }

        let v = tokio::time::timeout(
            Duration::from_secs(5),
            mem_result.process("//pkg:tgt".to_string(), || async { 42 }),
        )
        .await
        .expect("a later caller for the abandoned key must not park");
        assert_eq!(v, 42, "the key must be recomputable after the cancellation");
    }

    /// `once` memoizes a value. A body that panics is memoized as an `Err`,
    /// because the panic guard is part of the computation.
    #[tokio::test(flavor = "multi_thread", worker_threads = 2)]
    async fn task_mode_once_memoizes_values_and_guards_panics() {
        type V = Result<Arc<u32>, Arc<anyhow::Error>>;
        let m: Memoizer<String, V> =
            Memoizer::with_tag_task("task-once-test", tokio::runtime::Handle::current());

        let runs = Arc::new(std::sync::atomic::AtomicU32::new(0));
        for _ in 0..2 {
            let v = m
                .once("k".to_string(), {
                    enclose!((runs) move || async move {
                        runs.fetch_add(1, Ordering::SeqCst);
                        Ok(Arc::new(5u32))
                    })
                })
                .await;
            assert_eq!(**v.as_ref().expect("ok"), 5);
        }
        assert_eq!(runs.load(Ordering::SeqCst), 1, "second call is a warm hit");

        let v = m
            .once("p".to_string(), || async { panic!("task body panic") })
            .await;
        let err = v.expect_err("a panicking body memoizes as Err");
        assert!(
            err.to_string().contains("panicked"),
            "the Err carries the panic provenance: {err}"
        );
    }

    /// On a runtime that shut down, `once` returns an `Err`. It must not hang. It
    /// must not unwind either, because inside a cdylib that would abort the
    /// process.
    #[tokio::test]
    async fn task_mode_once_on_a_dead_runtime_returns_err() {
        type V = Result<Arc<u32>, Arc<anyhow::Error>>;
        let rt = tokio::runtime::Builder::new_multi_thread()
            .worker_threads(1)
            .enable_all()
            .build()
            .expect("build runtime");
        let m: Memoizer<String, V> =
            Memoizer::with_tag_task("dead-rt-once-test", rt.handle().clone());
        // A runtime cannot be dropped from async context.
        tokio::task::spawn_blocking(move || drop(rt))
            .await
            .expect("shut down the runtime");

        // The body suspends, so it needs a spawn, and that fails on a dead
        // runtime. A body that completes inline needs no runtime and succeeds
        // (see `task_cell::inline_first`).
        let v = tokio::time::timeout(
            Duration::from_secs(5),
            m.once("k".to_string(), || async {
                tokio::task::yield_now().await;
                Ok(Arc::new(1u32))
            }),
        )
        .await
        .expect("a dead runtime must fail fast, not hang");
        let err = v.expect_err("spawn on a dead runtime memoizes as Err");
        assert!(
            err.to_string().contains("runtime shut down"),
            "the Err names the cause: {err}"
        );
    }

    /// A cached cycle error is evicted, and a real value under the same key is not.
    /// Several waiters can evict one cycle error. A late one must not remove the
    /// value that a later caller computed.
    #[tokio::test(flavor = "multi_thread", worker_threads = 2)]
    async fn task_mode_cycle_error_eviction_spares_an_innocent_recreated_cell() {
        type V = Result<Arc<u32>, Arc<anyhow::Error>>;
        let m: Memoizer<String, V> =
            Memoizer::with_tag_task("task-cycle-evict-test", tokio::runtime::Handle::current());
        let key = "k".to_string();

        let v = m
            .process(key.clone(), || async move {
                Err(Arc::new(anyhow::Error::new(MemoizerCycleError {
                    tag: "task-cycle-evict-test",
                    key: "k".to_string(),
                    kind: CycleKind::SelfRecursion,
                    stack: vec![],
                }))) as V
            })
            .await;
        assert!(v.is_err());
        m.evict_cached_cycle_error(&key);
        assert!(
            m.peek(&key).is_none(),
            "a cached cycle error must be evicted from the task cell map"
        );

        let v = m
            .process(key.clone(), || async move { Ok(Arc::new(5u32)) as V })
            .await;
        assert_eq!(**v.as_ref().expect("ok"), 5);
        m.evict_cached_cycle_error(&key);
        assert!(
            m.peek(&key).is_some(),
            "a real memoized value must survive a stale cycle eviction"
        );
    }

    /// Runs [`task_mode_self_cycle_errors_helper`] in a subprocess of this test
    /// binary. `HEPH_DEBUG_MEMOIZER_CYCLE` is read once per process, so it must be
    /// set when the process starts.
    #[test]
    fn task_mode_cycle_detection_is_intact() {
        let exe = std::env::current_exe().expect("current_exe");
        let out = std::process::Command::new(exe)
            .args([
                "--exact",
                "hmemoizer::tests::task_mode_self_cycle_errors_helper",
                "--ignored",
                "--test-threads=1",
            ])
            .env("HEPH_DEBUG_MEMOIZER_CYCLE", "1")
            .output()
            .expect("spawn helper subprocess");
        assert!(
            out.status.success(),
            "task-mode cycle detection helper failed:\n--- stdout ---\n{}\n--- stderr ---\n{}",
            String::from_utf8_lossy(&out.stdout),
            String::from_utf8_lossy(&out.stderr),
        );
    }

    /// The body of [`task_mode_cycle_detection_is_intact`]. A computation that asks
    /// for its own key gets a `MemoizerCycleError` and does not wait forever. So
    /// the computation sees the `IN_FLIGHT` chain of the call that created it.
    #[tokio::test]
    #[ignore = "driven by task_mode_cycle_detection_is_intact — needs HEPH_DEBUG_MEMOIZER_CYCLE=1 latched at process start"]
    async fn task_mode_self_cycle_errors_helper() {
        assert!(
            cycle_detection_enabled(),
            "helper requires the cycle-detection flag latched on at process start"
        );
        type V = Result<Arc<u32>, Arc<anyhow::Error>>;
        let m: Arc<Memoizer<String, V>> = Arc::new(Memoizer::with_tag_task(
            "task-cycle-detect-test",
            tokio::runtime::Handle::current(),
        ));
        let v = tokio::time::timeout(Duration::from_secs(5), {
            let m2 = Arc::clone(&m);
            m.once("A".to_string(), move || async move {
                let inner = m2
                    .once("A".to_string(), || async { Ok(Arc::new(1u32)) })
                    .await;
                let err = inner.expect_err("self-recursion must error, not recurse");
                assert!(
                    downcast_chain_ref::<MemoizerCycleError>(&err).is_some(),
                    "the inner error must be the typed cycle error: {err}"
                );
                Ok(Arc::new(99u32))
            })
        })
        .await
        .expect("a self-cycle must error, not hang");
        assert_eq!(
            **v.as_ref().expect("outer body completes"),
            99,
            "the outer computation proceeds once the inner cycle errored"
        );
    }

    /// `process` does not have the panic guard of `once`. A body that panics there
    /// poisons its cell, and the joiner panics. The unwinding joiner still evicts
    /// the cell. So the next caller computes the value again, and does not wait on
    /// a dead cell.
    #[tokio::test(flavor = "multi_thread", worker_threads = 2)]
    async fn an_unwinding_awaiter_still_cancels_and_evicts() {
        let m: Memoizer<String, u32> =
            Memoizer::with_tag_task("abandon-unwind-test", test_handle());

        let joined = std::panic::AssertUnwindSafe(m.process("k".to_string(), || async {
            panic!("compute exploded");
        }))
        .catch_unwind()
        .await;
        assert!(
            joined.is_err(),
            "the poisoned cell must fail the joiner loudly"
        );

        let v = tokio::time::timeout(
            Duration::from_secs(5),
            m.process("k".to_string(), || async { 9 }),
        )
        .await
        .expect("a later caller must not park on the panicked cell's remains");
        assert_eq!(v, 9);
    }

    /// One caller joins a key while another abandons it. Nobody hangs, and the
    /// caller that stays gets the value. This tries many schedules by chance and
    /// proves none of them. The tests above each force one schedule.
    #[tokio::test(flavor = "multi_thread", worker_threads = 4)]
    async fn concurrent_joiners_and_abandoners_never_strand_a_survivor() {
        let m: Arc<Memoizer<u64, u64>> = Arc::new(Memoizer::with_tag_task(
            "abandon-stress-test",
            test_handle(),
        ));

        for round in 0u64..200 {
            // A flag and not a `Notify`: a body that has not started yet would
            // miss a notification, but it still sees the flag.
            let gate = Arc::new(std::sync::atomic::AtomicBool::new(false));
            let body = move |gate: Arc<std::sync::atomic::AtomicBool>| async move {
                while !gate.load(std::sync::atomic::Ordering::SeqCst) {
                    tokio::task::yield_now().await;
                }
                round
            };

            // This caller is polled once and then dropped.
            let mut doomed = Box::pin(m.process(round, enclose!((gate) move || body(gate))));
            let _ = futures::poll!(&mut doomed);

            // This caller joins the cell, or builds a new one, during the drop.
            let survivor = tokio::spawn({
                enclose!((m, gate) async move {
                    let fut = m.process(round, enclose!((gate) move || body(gate)));
                    // Open the gate only after this caller joined, so that it
                    // meets a cell in flight and not a completed one.
                    tokio::pin!(fut);
                    let first = futures::poll!(&mut fut);
                    gate.store(true, std::sync::atomic::Ordering::SeqCst);
                    match first {
                        std::task::Poll::Ready(v) => v,
                        std::task::Poll::Pending => fut.await,
                    }
                })
            });
            drop(doomed);
            gate.store(true, std::sync::atomic::Ordering::SeqCst);

            let got = tokio::time::timeout(Duration::from_secs(10), survivor)
                .await
                .unwrap_or_else(|_| panic!("round {round}: the surviving caller hung"))
                .expect("survivor task must not panic");
            assert_eq!(got, round, "round {round}: wrong value for the survivor");
        }
    }

    /// The inventory lists only cells that are still computing. A large build has
    /// tens of thousands of completed cells. In a list of all of them, nobody
    /// would find the few that are stuck.
    #[tokio::test]
    async fn inventory_lists_incomplete_cells_and_drops_completed_ones() {
        let m: Memoizer<String, u32> = Memoizer::with_tag_task("inv-complete-test", test_handle());
        let gate = Arc::new(tokio::sync::Notify::new());

        let held = m.process("stuck".to_string(), {
            let gate = Arc::clone(&gate);
            move || async move {
                gate.notified().await;
                1
            }
        });
        tokio::pin!(held);
        assert!(
            futures::poll!(&mut held).is_pending(),
            "the gated cell must not resolve yet"
        );

        let ours = |tag: &str| -> Vec<StuckCell> {
            inventory().into_iter().filter(|c| c.tag == tag).collect()
        };

        let listed = ours("inv-complete-test");
        assert_eq!(listed.len(), 1, "the in-flight cell must be listed");
        assert!(
            listed[0].key.contains("stuck"),
            "the key names the work: {:?}",
            listed[0].key
        );

        // `notify_one` stores a permit, for a body that has not registered yet.
        gate.notify_one();
        assert_eq!(held.await, 1);
        assert!(
            ours("inv-complete-test").is_empty(),
            "a completed cell is not stuck"
        );
    }

    /// The registry holds only `Weak`s. Otherwise a process that lives long would
    /// keep, and report, the memoizers of every request that it ever ran.
    #[tokio::test]
    async fn inventory_drops_memoizers_that_are_gone() {
        {
            let m: Memoizer<String, u32> =
                Memoizer::with_tag_task("inv-dropped-test", test_handle());
            let mut held = Box::pin(m.process("x".to_string(), || async {
                futures::future::pending::<u32>().await
            }));
            assert!(futures::poll!(&mut held).is_pending());
            assert!(
                inventory().iter().any(|c| c.tag == "inv-dropped-test"),
                "listed while the memoizer is alive"
            );
        }
        assert!(
            !inventory().iter().any(|c| c.tag == "inv-dropped-test"),
            "a dead memoizer must be pruned from the registry"
        );
    }

    /// Only `HEPH_PHASE_TRACE=1` turns the phase trace on. The name in lower case,
    /// `heph_PHASE_TRACE`, does not.
    #[test]
    fn phase_trace_is_opt_in_under_the_canonical_name() {
        let only = |want: &'static str| move |name: &str| (name == want).then(|| "1".to_string());

        assert!(phase_trace_from(only("HEPH_PHASE_TRACE")));
        assert!(
            !phase_trace_from(only("heph_PHASE_TRACE")),
            "the lowercase spelling does not turn it on"
        );
        assert!(!phase_trace_from(|_| None));
        assert!(
            !phase_trace_from(|_| Some("0".to_string())),
            "only an explicit 1 enables it"
        );
        assert!(
            PHASE_TRACE_VAR.starts_with("HEPH_"),
            "the canonical spelling must match HEPH_DEBUG_MEMOIZER_CYCLE et al"
        );
    }

    #[test]
    fn render_inventory_headlines_stranded_cells() {
        let cells = vec![
            StuckCell {
                tag: "result",
                key: "//a:b".to_string(),
                waiters: Some(3),
                has_driver: false,
                restarts: 0,
                age: None,
            },
            StuckCell {
                tag: "spec",
                key: "//c:d".to_string(),
                waiters: Some(1),
                has_driver: true,
                restarts: 0,
                age: None,
            },
        ];
        let text = render_inventory(&cells, 10);
        assert!(text.contains("1 result, 1 spec"), "{text}");
        assert!(text.contains("stranded     1 cell(s)"), "{text}");
        assert!(
            text.contains("[result] //a:b waiters=3 driver=false STRANDED"),
            "{text}"
        );
        assert!(
            !text.contains("[spec] //c:d waiters=1 driver=true STRANDED"),
            "a driven cell must not be marked stranded: {text}"
        );
    }

    /// Renders the full report from a fixed snapshot. The registry of the live
    /// process holds the cells of other tests too, so only a fixed snapshot can
    /// show that the count in the header is right and that every cell is listed.
    #[test]
    fn render_report_counts_what_it_lists_and_never_caps_it() {
        let mut cells = vec![
            StuckCell {
                tag: "result",
                key: "//a:stranded".to_string(),
                waiters: Some(2),
                has_driver: false,
                restarts: 0,
                age: None,
            },
            StuckCell {
                tag: "result",
                key: "//a:abandoned".to_string(),
                waiters: Some(0),
                has_driver: false,
                restarts: 0,
                age: None,
            },
        ];
        // Enough cells to exceed a limit, if somebody adds one.
        cells.extend((0..40).map(|i| StuckCell {
            tag: "spec",
            key: format!("//p:{i}"),
            waiters: Some(1),
            has_driver: true,
            restarts: 0,
            age: None,
        }));

        let text = render_report(&ReportSnapshot::from_parts(
            cells,
            "  GRAPH-SECTION".to_string(),
            "  PHASES-SECTION".to_string(),
        ));

        assert!(
            text.contains("=== in-flight inventory (42 incomplete cells) ==="),
            "the header counts every cell in the snapshot: {text}"
        );
        assert!(
            !text.contains("… and "),
            "the full report has no limit on the number of cells: {text}"
        );
        assert!(
            text.contains("[result] //a:stranded waiters=2 driver=false STRANDED"),
            "{text}"
        );
        assert!(
            text.contains("[result] //a:abandoned waiters=0 driver=false ABANDONED"),
            "{text}"
        );
        assert!(
            text.contains("//p:39"),
            "the last cell is listed too: {text}"
        );
        // These two sections are printed as they are. They say themselves when
        // nothing was recorded.
        assert!(text.contains("  GRAPH-SECTION"), "{text}");
        assert!(text.contains("  PHASES-SECTION"), "{text}");
    }

    /// An empty report must say that no cell is in flight. If the section were
    /// missing, a reader could not tell that from a report that is not complete.
    #[test]
    fn render_report_says_nothing_is_in_flight_rather_than_showing_nothing() {
        let text = render_report(&ReportSnapshot::from_parts(
            Vec::new(),
            "  (empty)".to_string(),
            "  (none)".to_string(),
        ));
        assert!(
            text.contains("=== in-flight inventory (0 incomplete cells) ==="),
            "{text}"
        );
        assert!(
            text.contains("none — no memoizer cell is incomplete"),
            "{text}"
        );
        assert!(text.contains("memoizer wait-for graph"), "{text}");
        assert!(text.contains("memoizer phases"), "{text}");
    }

    /// A held lock must not block the dump. With `HEPH_PHASE_TRACE=1`, a busy
    /// engine takes this lock all the time, and a dump that waits for it could hang
    /// on the very run that somebody wants to diagnose.
    ///
    /// One thread is enough here, because std's `Mutex` is not reentrant.
    /// `try_lock` returns `WouldBlock` for a mutex that the same thread holds.
    #[test]
    fn format_phases_does_not_block_on_a_held_lock() {
        let m: Mutex<HashMap<u64, &'static str>> = Mutex::new(HashMap::new());
        let _held = m.lock().expect("hold the lock");
        let text = format_phases_from(&m);
        assert!(
            text.contains("not sampled"),
            "a busy phase map must yield a note, not block: {text}"
        );
    }

    /// As `format_phases_does_not_block_on_a_held_lock`, for the lock of the
    /// wait-for graph.
    #[test]
    fn format_wait_graph_does_not_block_on_a_held_lock() {
        let m: Mutex<WaitGraph> = Mutex::new(WaitGraph::new());
        let _held = m.lock().expect("hold the lock");
        let text = format_wait_graph_from(&m);
        assert!(
            text.contains("not sampled"),
            "a busy wait-for graph must yield a note, not block: {text}"
        );
    }

    /// If a caller panicked while it held the lock, the dump must still render and
    /// not panic as well. The `Mutex` is private to this test, because poisoning
    /// the static would last for the rest of the process.
    #[test]
    fn format_phases_recovers_from_a_poisoned_lock() {
        let m: Mutex<HashMap<u64, &'static str>> = Mutex::new(HashMap::new());
        drop(std::thread::scope(|scope| {
            scope
                .spawn(|| {
                    let _guard = m.lock().expect("lock for poisoning");
                    panic!("intentional poison for format_phases_recovers_from_a_poisoned_lock");
                })
                .join()
        }));

        let text = format_phases_from(&m);
        assert!(text.contains("(none)") || text.contains("inv "), "{text}");
    }

    /// As `format_phases_recovers_from_a_poisoned_lock`, for the lock of the
    /// wait-for graph.
    #[test]
    fn format_wait_graph_recovers_from_a_poisoned_lock() {
        let m: Mutex<WaitGraph> = Mutex::new(WaitGraph::new());
        drop(std::thread::scope(|scope| {
            scope
                .spawn(|| {
                    let _guard = m.lock().expect("lock for poisoning");
                    panic!(
                        "intentional poison for format_wait_graph_recovers_from_a_poisoned_lock"
                    );
                })
                .join()
        }));

        let text = format_wait_graph_from(&m);
        assert!(
            text.contains("(empty)") || text.contains("cells (owned)"),
            "{text}"
        );
    }

    #[test]
    fn render_inventory_caps_the_listing_but_says_so() {
        let cells: Vec<StuckCell> = (0..5)
            .map(|i| StuckCell {
                tag: "result",
                key: format!("//p:{i}"),
                waiters: Some(1),
                has_driver: true,
                restarts: 0,
                age: None,
            })
            .collect();
        let text = render_inventory(&cells, 2);
        assert!(text.contains("… and 3 more"), "{text}");
    }

    /// A memoizer over a fallible value, shared as the engine shares one.
    type FallibleMemo = Arc<Memoizer<String, Result<Arc<i32>, Arc<anyhow::Error>>>>;

    /// A computation that panics must fail every awaiter with the panic message.
    /// Otherwise one target that panics could hang everything that depends on it.
    /// The `tokio::time::timeout` catches that hang.
    #[tokio::test]
    async fn panic_in_a_memoized_task_fails_every_waiter() {
        let memo: FallibleMemo = Arc::new(Memoizer::with_tag_task("memoizer", test_handle()));
        let key = "boom".to_string();

        // The first caller's computation panics. Three more callers join its cell.
        let waiters: Vec<_> = (0..4)
            .map(|i| {
                let (memo, key) = (Arc::clone(&memo), key.clone());
                tokio::spawn(async move {
                    memo.once(key, move || async move {
                        if i == 0 {
                            sleep(Duration::from_millis(20)).await;
                            panic!("cell exploded");
                        }
                        Ok(Arc::new(1))
                    })
                    .await
                })
            })
            .collect();

        for w in waiters {
            let outcome = tokio::time::timeout(Duration::from_secs(5), w)
                .await
                .expect("a panicking cell must not strand its waiters")
                .expect("waiter task itself must not panic");
            let err = outcome.expect_err("a panicking cell must surface as an error");
            assert!(
                err.to_string().contains("cell exploded"),
                "the panic payload must survive into the error: {err}"
            );
        }
    }

    #[tokio::test]
    async fn test_memoizer() {
        let memo: Memoizer<String, Result<Arc<i32>, Arc<anyhow::Error>>> =
            Memoizer::with_tag_task("memoizer", test_handle());
        let counter = Arc::new(AtomicUsize::new(0));

        let key = "test".to_string();

        let f1 = {
            let memo = &memo;
            enclose!((counter, key) async move {
                memo.once(key, move || async move {
                    sleep(Duration::from_millis(100)).await;
                    counter.fetch_add(1, Ordering::SeqCst);
                    Ok(Arc::new(42))
                }).await
            })
        };

        let f2 = {
            let memo = &memo;
            enclose!((counter, key) async move {
                memo.once(key, move || async move {
                    sleep(Duration::from_millis(100)).await;
                    counter.fetch_add(1, Ordering::SeqCst);
                    Ok(Arc::new(42))
                }).await
            })
        };

        let (res1, res2) = tokio::join!(f1, f2);

        assert_eq!(*res1.unwrap(), 42);
        assert_eq!(*res2.unwrap(), 42);
        assert_eq!(counter.load(Ordering::SeqCst), 1);
    }

    #[derive(Debug, Clone)]
    struct Marker(&'static str);

    impl std::fmt::Display for Marker {
        fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
            write!(f, "marker({})", self.0)
        }
    }

    impl std::error::Error for Marker {}

    /// An error that writes its source into its own `Display`, as most of
    /// object_store's do, joined by `sep`.
    #[derive(Debug)]
    struct Embeds {
        own: &'static str,
        sep: &'static str,
        source: Box<dyn std::error::Error + Send + Sync>,
    }

    impl std::fmt::Display for Embeds {
        fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
            write!(f, "{}{}{}", self.own, self.sep, self.source)
        }
    }

    impl std::error::Error for Embeds {
        fn source(&self) -> Option<&(dyn std::error::Error + 'static)> {
            Some(&*self.source)
        }
    }

    fn embeds(
        own: &'static str,
        sep: &'static str,
        source: impl Into<Box<dyn std::error::Error + Send + Sync>>,
    ) -> Embeds {
        Embeds {
            own,
            sep,
            source: source.into(),
        }
    }

    /// Every frame is written whole, as `{:#}` writes it. A frame that holds the
    /// text of its source (as each object_store layer does) repeats that text,
    /// because no frame may be cut by comparing it with another. Only an empty
    /// frame, which carries data, is left out.
    #[test]
    fn chain_message_writes_every_frame_whole() {
        let retry = embeds("Error performing POST https://t", " - ", "400 Bad Request");
        let token = embeds("Error performing token request", ": ", retry);
        let e = anyhow::Error::new(token).context("open remote object k");
        assert_eq!(
            chain_message(&e),
            "open remote object k: \
             Error performing token request: Error performing POST https://t - 400 Bad Request: \
             Error performing POST https://t - 400 Bad Request: \
             400 Bad Request",
        );

        let e = anyhow::Error::new(embeds("", "", "boom")).context("ctx");
        assert_eq!(chain_message(&e), "ctx: boom: boom");

        let e = anyhow::anyhow!("denied").context("").context("reading x");
        assert_eq!(chain_message(&e), "reading x: denied");
        assert_eq!(chain_frames(&e), ["reading x", "denied"]);
    }

    #[test]
    fn unwrap_arc_err_preserves_type_when_unique() {
        let arc = Arc::new(anyhow::Error::new(Marker("a")));
        let err = unwrap_arc_err(arc);
        assert!(err.downcast_ref::<Marker>().is_some());
    }

    #[test]
    fn unwrap_arc_err_shared_arc_preserves_type_via_chain() {
        let arc = Arc::new(anyhow::Error::new(Marker("b")));
        let _keepalive = Arc::clone(&arc); // makes `try_unwrap` fail
        let err = unwrap_arc_err(arc);
        assert!(err.downcast_ref::<Marker>().is_none());
        assert!(downcast_chain_ref::<Marker>(&err).is_some());
    }

    #[test]
    fn downcast_chain_ref_walks_nested_shared_anyhow() {
        // As with two nested memoizers: the error of the inner one is unwrapped,
        // memoized by the outer one, and unwrapped again.
        let inner_arc = Arc::new(anyhow::Error::new(Marker("nested")));
        let _inner_keep = Arc::clone(&inner_arc);
        let outer_err = unwrap_arc_err(inner_arc);
        let outer_arc = Arc::new(outer_err);
        let _outer_keep = Arc::clone(&outer_arc);
        let err = unwrap_arc_err(outer_arc);

        // The `Marker` is under two `SharedAnyhow` layers.
        assert!(err.downcast_ref::<Marker>().is_none());
        assert!(err.downcast_ref::<SharedAnyhow>().is_some());
        assert!(downcast_chain_ref::<Marker>(&err).is_some());
    }

    /// A typed context that the walker has to find.
    #[derive(Debug)]
    struct Tag(&'static str);

    impl std::fmt::Display for Tag {
        fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
            f.write_str(self.0)
        }
    }

    impl std::error::Error for Tag {}

    /// `e` as a memoizer hands it to a second waiter.
    fn shared(e: anyhow::Error) -> anyhow::Error {
        let arc = Arc::new(e);
        let keep = Arc::clone(&arc);
        let out = unwrap_arc_err(arc);
        drop(keep);
        out
    }

    #[test]
    fn walker_visits_multierror_members_in_order() {
        let multi = anyhow::Error::new(MultiError(vec![
            anyhow::Error::new(Marker("first")).context(Tag("a")),
            shared(anyhow::Error::new(Marker("second"))),
            anyhow::anyhow!("third"),
        ]))
        .context("fanout");
        let mut seen = Vec::new();
        let std::ops::ControlFlow::Continue(()) =
            walk::<std::convert::Infallible>(&multi, &mut |f| {
                if f.downcast_ref::<MultiError>().is_none() {
                    seen.push(f.error().to_string());
                }
                std::ops::ControlFlow::Continue(())
            });
        assert_eq!(
            seen,
            ["fanout", "a", "marker(first)", "marker(second)", "third"]
        );
        assert_eq!(find::<Marker>(&multi).map(|m| m.0), Some("first"));
        assert_eq!(innermost::<Marker>(&multi).map(|m| m.0), Some("second"));
        // `frames` keeps the members inside the one `MultiError` frame.
        assert_eq!(frames(&multi).len(), 2);
        // There is a `Marker`, but also a plain failure beside it.
        assert!(!only::<Marker>(&multi));
    }

    /// `only` looks through contexts, shared wrappers and nested aggregates. It is
    /// `false` if there is one other failure anywhere, or no failure at all.
    #[test]
    fn only_asks_whether_every_failure_is_a_t() {
        let m = |s: &'static str| anyhow::Error::new(Marker(s));
        assert!(only::<Marker>(&m("a").context("ctx")));
        assert!(only::<Marker>(&shared(m("a"))));
        // A `T` added as a context over another error counts as a `T`.
        assert!(only::<Marker>(
            &anyhow::anyhow!("boom").context(Marker("a"))
        ));
        assert!(only::<Marker>(&shared(
            anyhow::anyhow!("boom").context(Marker("a"))
        )));
        let nested = anyhow::Error::new(MultiError(vec![
            m("a"),
            shared(anyhow::Error::new(MultiError(vec![m("b"), m("c")]))),
        ]))
        .context("fanout");
        assert!(only::<Marker>(&nested));
        let deep_other = anyhow::Error::new(MultiError(vec![
            m("a"),
            anyhow::Error::new(MultiError(vec![m("b"), anyhow::anyhow!("boom")])),
        ]));
        assert!(!only::<Marker>(&deep_other));
        assert!(!only::<Marker>(&anyhow::anyhow!("boom")));
        assert!(!only::<Marker>(&anyhow::Error::new(MultiError(Vec::new()))));
    }

    #[test]
    fn walker_tells_nested_contexts_of_one_type_apart() {
        let e = nest(
            nest(anyhow::Error::new(Marker("root")).context(Tag("inner"))).context(Tag("mid")),
        )
        .context(Tag("outer"));
        let e = shared(e);
        let tags: Vec<&str> = frames(&e)
            .iter()
            .filter_map(|f| f.downcast_ref::<Tag>().map(|t| t.0))
            .collect();
        assert_eq!(tags, ["outer", "mid", "inner"]);
        assert_eq!(innermost::<Tag>(&e).map(|t| t.0), Some("inner"));
        assert_eq!(find::<Tag>(&e).map(|t| t.0), Some("outer"));
        // A string context is not a `Tag`, although anyhow's downcast on its level
        // finds the `Tag` under it.
        let plain = anyhow::Error::new(Marker("r"))
            .context(Tag("t"))
            .context("text");
        let first = frames(&plain).into_iter().next().expect("a frame");
        assert!(first.downcast_ref::<Tag>().is_none());
        // `{:#}` writes the same text as without the nesting.
        assert_eq!(format!("{e:#}"), "outer: mid: inner: marker(root)");
    }

    /// A second typed context, of another type than [`Tag`].
    #[derive(Debug)]
    struct Note(&'static str);

    impl std::fmt::Display for Note {
        fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
            f.write_str(self.0)
        }
    }

    impl std::error::Error for Note {}

    /// Tests the range check in `ErrorFrame::downcast_ref`. anyhow's own downcast
    /// finds a `.context(T)` from every frame of its level. The walker must find it
    /// only on the context's own frame. It must not find it on the context above
    /// it, or on the error that it wraps. That error can be behind its own pointer
    /// (an anyhow error) or inline (a std error).
    #[test]
    fn walker_finds_a_context_frame_and_not_its_siblings() {
        let tagged = |e: &anyhow::Error| -> Vec<Option<&'static str>> {
            frames(e)
                .iter()
                .map(|f| f.downcast_ref::<Tag>().map(|t| t.0))
                .collect()
        };

        let boxed = anyhow::Error::new(Marker("root"))
            .context(Tag("ctx"))
            .context(Note("above"));
        assert!(boxed.downcast_ref::<Tag>().is_some(), "anyhow sees it");
        assert_eq!(tagged(&boxed), [None, Some("ctx"), None]);

        use anyhow::Context as _;
        let inline = Err::<(), _>(Marker("inline"))
            .context(Tag("ctx"))
            .expect_err("an error");
        assert_eq!(tagged(&inline), [Some("ctx"), None]);
        let below = frames(&inline);
        assert_eq!(below[1].error().to_string(), "marker(inline)");
        assert!(below[1].downcast_ref::<Marker>().is_some());
    }

    /// `share` gives another handle on the inner error of a nested error. It gives
    /// none if there is a context over it, because the handle would lose that
    /// context.
    #[test]
    fn share_is_another_handle_on_a_nested_error_only() {
        let e = nest(anyhow::Error::new(Marker("m")).context(Tag("t")));
        assert!(is_shared(&e));
        let again = share(&e).expect("a nested error is shared");
        assert_eq!(innermost::<Marker>(&again).map(|m| m.0), Some("m"));
        assert_eq!(format!("{again:#}"), format!("{e:#}"));

        let wrapped = nest(anyhow::Error::new(Marker("m"))).context(Tag("over"));
        assert!(!is_shared(&wrapped));
        assert!(share(&wrapped).is_none());
        let plain = anyhow::Error::new(Marker("m"));
        assert!(!is_shared(&plain));
        assert!(share(&plain).is_none());
    }

    #[test]
    fn shared_anyhow_display_matches_inner() {
        let arc = Arc::new(anyhow::Error::new(Marker("c")));
        let _keepalive = Arc::clone(&arc);
        let err = unwrap_arc_err(arc);
        assert_eq!(format!("{err:#}"), "marker(c)");
    }

    // ---- format_frame_stack ----

    fn mk_frame(parent: Option<Arc<Frame>>, tag: &'static str, key: &str) -> Arc<Frame> {
        Arc::new(Frame {
            parent,
            tag,
            key_hash: 0,
            debug_key: Arc::from(key),
            invocation_id: 0,
        })
    }

    #[test]
    fn format_frame_stack_walks_root_first() {
        let root = mk_frame(None, "spec", "//pkg:a");
        let middle = mk_frame(Some(root), "result", "//pkg:b");
        let top = mk_frame(Some(middle), "def", "//pkg:c");
        let s = format_frame_stack(&top);
        assert_eq!(
            s,
            vec![
                "[spec] //pkg:a".to_string(),
                "[result] //pkg:b".to_string(),
                "[def] //pkg:c".to_string(),
            ]
        );
    }

    // ---- wait-for graph cycle detection ----

    fn mk_record(owner: u64, key: &str) -> CellRecord {
        CellRecord {
            owner,
            debug_key: Arc::from(key),
        }
    }

    #[test]
    fn wait_graph_finds_direct_two_invocation_cycle() {
        // Invocation 1 waits on cell X (owner 2); invocation 2 waits on cell Y (owner 1).
        let mut wg = WaitGraph::new();
        let cell_x: CellId = ("spec", 100);
        let cell_y: CellId = ("spec", 200);
        wg.cells.insert(cell_x, mk_record(2, "X"));
        wg.cells.insert(cell_y, mk_record(1, "Y"));
        wg.add_wait(1, cell_x);
        wg.add_wait(2, cell_y);

        let path = wg.find_cycle(1).expect("cycle expected");
        assert_eq!(path, vec![cell_x, cell_y]);
        let formatted = wg.format_cycle(&path);
        assert_eq!(formatted, vec!["[spec] X", "[spec] Y"]);
    }

    #[test]
    fn wait_graph_no_cycle_when_chain_terminates() {
        // Invocation 1 waits on cell X (owner 2); invocation 2 has no waits.
        let mut wg = WaitGraph::new();
        let cell_x: CellId = ("spec", 100);
        wg.cells.insert(cell_x, mk_record(2, "X"));
        wg.add_wait(1, cell_x);

        assert!(wg.find_cycle(1).is_none());
    }

    #[test]
    fn wait_graph_finds_three_invocation_cycle() {
        // 1 → X(owner 2), 2 → Y(owner 3), 3 → Z(owner 1).
        let mut wg = WaitGraph::new();
        let x: CellId = ("a", 1);
        let y: CellId = ("b", 2);
        let z: CellId = ("c", 3);
        wg.cells.insert(x, mk_record(2, "X"));
        wg.cells.insert(y, mk_record(3, "Y"));
        wg.cells.insert(z, mk_record(1, "Z"));
        wg.add_wait(1, x);
        wg.add_wait(2, y);
        wg.add_wait(3, z);

        let path = wg.find_cycle(1).expect("cycle expected");
        assert_eq!(path, vec![x, y, z]);
    }

    #[test]
    fn wait_graph_no_cycle_when_owner_missing() {
        // The cell has no record, e.g. because its owner is done and removed it.
        let mut wg = WaitGraph::new();
        let x: CellId = ("a", 1);
        wg.add_wait(1, x);

        assert!(wg.find_cycle(1).is_none());
    }

    #[test]
    fn wait_graph_finds_cycle_via_multi_edge_dfs() {
        // Invocation P (id 1) waits on both X and Y, as with `try_join_all`. X is
        // owned by 10, and Y by 20. 10 waits on Z, which P owns. The cycle is
        // P -> X -> 10 -> Z -> P. The edge P -> Y leads nowhere, because 20 waits
        // on nothing. The search must follow both edges.
        let mut wg = WaitGraph::new();
        let x: CellId = ("a", 1);
        let y: CellId = ("a", 2);
        let z: CellId = ("a", 3);
        wg.cells.insert(x, mk_record(10, "X"));
        wg.cells.insert(y, mk_record(20, "Y"));
        wg.cells.insert(z, mk_record(1, "Z"));
        wg.add_wait(1, x);
        wg.add_wait(1, y);
        wg.add_wait(10, z);

        let path = wg
            .find_cycle(1)
            .expect("cycle expected via DFS over multi-edges");
        // The search may visit Y first. The path must hold only the cells of the
        // cycle.
        assert_eq!(path, vec![x, z], "unexpected cycle path: {path:?}");
    }

    // ---- MemoizerCycleError display ----

    #[test]
    fn cycle_error_display_includes_stack() {
        let err = MemoizerCycleError {
            tag: "spec",
            key: "//pkg:a".to_string(),
            kind: CycleKind::SelfRecursion,
            stack: vec!["[spec] //pkg:a".to_string(), "[result] //pkg:b".to_string()],
        };
        let s = format!("{err}");
        assert!(s.contains("self-recursion"));
        assert!(s.contains("//pkg:a"));
        assert!(s.contains("[spec] //pkg:a"));
        assert!(s.contains("[result] //pkg:b"));
    }

    #[test]
    fn cycle_error_display_cross_task_variant() {
        let err = MemoizerCycleError {
            tag: "result",
            key: "X".to_string(),
            kind: CycleKind::CrossTask,
            stack: vec!["[spec] X".to_string(), "[spec] Y".to_string()],
        };
        let s = format!("{err}");
        assert!(s.contains("cross-task"));
    }

    #[test]
    fn fresh_invocation_ids_are_distinct() {
        let a = fresh_invocation_id();
        let b = fresh_invocation_id();
        assert_ne!(a, b);
    }

    // Two concurrent callers of `once(K)` on one task are not a cycle. Each call has
    // its own id. The second caller waits on K, which the first one owns. The first
    // one computes K and waits on nothing.
    #[test]
    fn wait_graph_concurrent_same_cell_callers_no_cycle() {
        let mut wg = WaitGraph::new();
        let k: CellId = ("packages", 42);
        wg.cells.insert(k, mk_record(10, "K"));
        wg.add_wait(11, k);
        assert!(
            wg.find_cycle(11).is_none(),
            "owner has no outgoing waits; DFS must terminate without cycle"
        );
    }

    // An owner must NOT add a wait on its own cell. Otherwise every owner would look
    // like a cycle.
    #[test]
    fn wait_graph_owner_with_no_pending_inner_is_not_a_cycle() {
        let mut wg = WaitGraph::new();
        let x: CellId = ("packages", 42);
        wg.cells.insert(x, mk_record(7, "X"));
        // Invocation 7 computes X and waits on nothing.
        assert!(
            wg.find_cycle(7).is_none(),
            "owner of X must not be flagged as cycling on X"
        );
    }

    #[tokio::test]
    async fn with_cycle_ctx_is_a_no_op_passthrough() {
        let v = with_cycle_ctx(async { 42 }).await;
        assert_eq!(v, 42);
    }

    // The phase trace is read from the environment once per process, so a test
    // cannot turn it on. This one writes to the PHASES map directly.
    #[test]
    fn phase_registry_dump_format() {
        let map = phases();
        {
            let mut g = map.lock().expect("phases");
            g.insert(101, "execute:semaphore_acquire");
            g.insert(202, "pluginexec:wait_subprocess");
        }
        let dump = {
            let g = map.lock().expect("phases");
            let mut entries: Vec<_> = g.iter().collect();
            entries.sort_by_key(|(inv, _)| **inv);
            let mut out = String::new();
            for (inv, phase) in entries {
                out.push_str(&format!("    inv {inv} @ {phase}\n"));
            }
            out
        };
        assert!(
            dump.contains("inv 101 @ execute:semaphore_acquire"),
            "got: {dump}"
        );
        assert!(
            dump.contains("inv 202 @ pluginexec:wait_subprocess"),
            "got: {dump}"
        );
        // Other tests may share the global PHASES map.
        let mut g = map.lock().expect("phases");
        g.remove(&101);
        g.remove(&202);
    }
}
