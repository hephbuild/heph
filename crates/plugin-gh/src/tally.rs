//! Build-status aggregation for the GitHub Actions hook.
//!
//! Folds the engine's [`BuildEvent`] stream into the handful of facts the two
//! renderers need. The shape is driven by one constraint: **a CI run has ~20k
//! targets**, so nothing retained here may be proportional to the graph and
//! nothing rendered from it may be a per-target list.
//!
//! The rules that follow from that, and the reasons they are not negotiable:
//!
//! - **One record per *in-flight* target**, dropped at `ResultEnd`. The previous
//!   design kept `finished` and `cache_hit` as graph-wide `BTreeSet<String>`s but
//!   only ever read them as `matched ∩ …`, retaining ~16 MB at 100k targets of
//!   which ~90% was never read. The TUI reached the same conclusion after
//!   measuring (`crates/tui/src/tui/progress.rs:668`): fold at both edges, keep
//!   no history.
//! - **Counters, not sets**, for everything whose only use is a number.
//! - **Failures are tracked by *root*.** One broken leaf under 20k dependents
//!   produces 20k `ResultEnd`s carrying `dependency failed (root: …)`; counting
//!   them individually renders `failed: 20001` and buries the actual cause. Each
//!   collateral failure increments its root's `blocked` count and a per-package
//!   tally instead of allocating a row.
//! - **Slowest-completed is a bounded top-N heap**, never a map. Retaining a
//!   duration per completed target costs ~118 B each — ~2.4 MB at 20k, ~12 MB at
//!   100k — for a list that only ever shows 20 rows.
//! - **The addr `String` is allocated once**, into a `Box<str>` key on first
//!   sight; every later event for that target is a lookup and a field write.

use std::cmp::Reverse;
use std::collections::BinaryHeap;

use hcore::events::{
    BuildEvent, BuildEventKind, CacheCounts, CacheOutcomeKind, LogRef, LogTailData,
};
use rustc_hash::{FxHashMap, FxHashSet};
use std::borrow::Cow;

/// How many completed targets to retain for the "slowest" table. The heap is
/// capped at this, so the memory is constant regardless of graph size.
pub(crate) const SLOWEST_KEPT: usize = 20;

/// A completed target shorter than this is left out of the "slowest" table: a
/// build of quick targets would otherwise fill it with rows nobody can act on.
pub(crate) const SLOWEST_MIN_MS: u64 = 1_000;

/// Root failures retained with full detail. Beyond this only the count is kept —
/// a build with 200 independent breakages is a catastrophe whose report is the
/// count, not the list.
pub(crate) const ROOTS_KEPT: usize = 10;

/// One long-running phase a target can be in. A target is slow because of a
/// *single* active phase, so the report names which one.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub(crate) enum Phase {
    Execute,
    /// Warming a scratch cache before the target can run — seeding a lineage or
    /// pulling a snapshot from the remote. On the critical path (it holds the
    /// slot guard and precedes the worker permit), so unlike a background upload
    /// it belongs in "running longest".
    ScratchPrepare,
    /// Waiting for a remote cache's credential before the lookup. Not
    /// execution: it moves no counter, only names what the target is on.
    CredentialWait,
    CachePull,
    LocalCacheWrite,
}

impl Phase {
    pub(crate) fn label(self) -> &'static str {
        match self {
            Phase::Execute => "execute",
            Phase::ScratchPrepare => "scratch prepare",
            Phase::CredentialWait => "waiting for the cache credential",
            Phase::CachePull => "cache pull",
            Phase::LocalCacheWrite => "cache write",
        }
    }
}

/// State for a target that is currently in flight. Dropped at `ResultEnd`.
#[derive(Debug, Default)]
struct TargetRec {
    /// First event seen for this target: its `ResultStart`, before its deps
    /// resolve. Only a root failure's duration counts from here.
    started_ms: u64,
    /// The active phase and when it began, or `None` between phases.
    phase: Option<(Phase, u64)>,
    driver: Option<Box<str>>,
    /// When this target's first `ExecuteStart` arrived, or `None` if it never
    /// ran. The slowest table counts from here, never from `started_ms`: a
    /// target is requested before its deps resolve, so `started_ms` would
    /// bill a millisecond `group` for the 47s Go link it waited on.
    exec_started_ms: Option<u64>,
}

/// A completed target retained for the "slowest" table.
#[derive(Debug, Clone, PartialEq, Eq)]
pub(crate) struct Completed {
    pub duration_ms: u64,
    pub addr: String,
    pub driver: Option<String>,
}

// Ordered by duration, then addr, so the heap is deterministic and two runs
// produce diffable output.
impl Ord for Completed {
    fn cmp(&self, other: &Self) -> std::cmp::Ordering {
        self.duration_ms
            .cmp(&other.duration_ms)
            .then_with(|| other.addr.cmp(&self.addr))
    }
}
impl PartialOrd for Completed {
    fn partial_cmp(&self, other: &Self) -> Option<std::cmp::Ordering> {
        Some(self.cmp(other))
    }
}

/// A failure that is *not* downstream of another failure — the thing a human has
/// to fix. Collateral failures are folded into `blocked` / `blocked_by_pkg`.
#[derive(Debug, Clone, Default)]
pub(crate) struct RootFailure {
    /// The culprit target; for a file culprit, the address that led into it.
    pub addr: String,
    /// The workspace-relative source file a provider reported as not
    /// evaluating (e.g. `d/BUILD`), when the culprit is that file rather
    /// than a target: what a reader is shown.
    pub file: Option<String>,
    pub message: String,
    /// The subprocess's exit status, when the failure was a subprocess.
    pub exit_status: Option<String>,
    /// The last lines of the target's log, as an older host's `ResultEnd`
    /// carried them. A current host sends none (P13): [`log`](Self::log)
    /// names the log instead.
    pub log_tail: Option<LogTailData>,
    /// Where the target's log is (the record's reference, never its text):
    /// read when a report is rendered ([`tail`](Self::tail)), never held.
    pub log: Option<LogRef>,
    pub driver: Option<String>,
    pub duration_ms: Option<u64>,
    /// Targets that failed solely because this one did.
    pub blocked: usize,
    /// Where those blocked targets live, for the rollup line. Bounded by package
    /// count (~1–3k), not target count.
    pub blocked_by_pkg: FxHashMap<Box<str>, usize>,
}

impl RootFailure {
    /// What a reader is told failed: the file, for a file culprit, else the
    /// target.
    pub(crate) fn culprit(&self) -> &str {
        self.file.as_deref().unwrap_or(&self.addr)
    }

    /// The last lines of the target's log, at most `max_bytes` of them — the
    /// part that actually says what went wrong, which makes a red build
    /// diagnosable from the report rather than only from the job log. Read
    /// from the failure slot each time a report renders
    /// ([`hcore::failure_log::read_tail`]), so the tally holds a path per
    /// root, never the text; an older host's tail as it sent it. `None` when
    /// there is none, or the slot now holds another run's log.
    pub(crate) fn tail(&self, max_bytes: usize) -> Option<Cow<'_, str>> {
        // An event's own tail comes only from a host that predates
        // `failure.log`: this one sends none, and the tail is read from the
        // log file below. Kept so a plugin-gh newer than the heph running it
        // still renders that heph's tails.
        if let Some(t) = &self.log_tail {
            return Some(Cow::Borrowed(t.text.as_str()));
        }
        let log = self.log.as_ref()?;
        hcore::failure_log::read_tail(log, hcore::failure_log::TAIL_LINES_CAP, max_bytes)
            .map(|t| Cow::Owned(t.text))
    }
}

/// A target whose admission has waited past the notice threshold for what it
/// reserves to fit. `free` is as of the notice.
#[derive(Debug, Clone)]
pub(crate) struct AdmissionWait {
    pub addr: String,
    pub pool: String,
    /// `pool`'s unit, as announced when the wait started.
    pub unit: hcore::capacity::Unit,
    pub need: u64,
    pub free: u64,
    /// On a `sandbox` wait: finished runs whose sandbox was not removed yet.
    pub removals_pending: Option<u64>,
    /// The oldest waiter's need this one is held back for, when it is, with
    /// its pool's unit as announced when the wait started.
    pub yielding_to: Option<(hcore::events::YieldingToData, hcore::capacity::Unit)>,
    pub since_ms: u64,
}

impl AdmissionWait {
    /// ``` `//a:b` waits for cpu 4 (2 free, 41s) ```: the TUI's row, in the
    /// same words, with the address as a code span.
    pub(crate) fn markdown(&self, now_ms: u64) -> String {
        let words = hcore::events::AdmissionWaitWords {
            pool: &self.pool,
            unit: self.unit,
            need: self.need,
            free: self.free,
            yielding_to: self.yielding_to.as_ref().map(|(to, unit)| (to, *unit)),
            removals_pending: self.removals_pending,
        };
        let waited = hcore::units::human_duration(std::time::Duration::from_millis(
            now_ms.saturating_sub(self.since_ms),
        ));
        format!(
            "`{}` waits for {} {}",
            crate::render::addr_cell(&self.addr),
            words.wants(),
            words.detail(Some(&waited))
        )
    }
}

/// A target waiting on the per-addr result lock — the "is it stuck?" signal.
#[derive(Debug, Clone)]
pub(crate) struct LockWait {
    pub addr: String,
    pub since_ms: u64,
    pub holder_pid: Option<u32>,
}

#[derive(Debug, Default, Clone, Copy)]
pub(crate) struct Counters {
    pub executed: usize,
    /// Collateral failures across all roots, including those beyond `ROOTS_KEPT`.
    pub blocked: usize,
    /// Root failures seen, including those beyond `ROOTS_KEPT`.
    pub roots_total: usize,
    /// Per-target cache counts, folded from `CacheOutcome` / `CacheHitRebuilt`.
    pub cache: CacheCounts,
}

/// A count for display and JSON, from the fold's `u64`.
fn count(n: u64) -> usize {
    usize::try_from(n).unwrap_or(usize::MAX)
}

impl Counters {
    /// Targets served from cache.
    pub(crate) fn cached(&self) -> usize {
        count(self.cache.hits())
    }

    pub(crate) fn local_hits(&self) -> usize {
        count(self.cache.local_hits())
    }

    pub(crate) fn remote_hits(&self) -> usize {
        count(self.cache.remote_hits())
    }

    /// Targets that had to be built, rebuilt hits included.
    pub(crate) fn misses(&self) -> usize {
        count(self.cache.misses())
    }

    /// The part of [`misses`](Self::misses) announced as a hit and then rebuilt.
    pub(crate) fn rebuilt(&self) -> usize {
        count(self.cache.rebuilt())
    }

    /// Hit rate over targets the cache was actually consulted for. `None` when it
    /// was never consulted — rendering `0%` there would be a lie.
    pub(crate) fn hit_rate(&self) -> Option<f64> {
        self.cache.hit_rate()
    }
}

/// The folded build status.
#[derive(Debug, Default)]
pub(crate) struct Tally {
    /// Top-level matched targets → whether they have finished. Bounded by what
    /// the user selected, not by the graph, and it is the only exact membership
    /// set retained.
    matched: FxHashMap<Box<str>, bool>,
    matched_done: usize,
    matched_complete: bool,

    /// In-flight targets only. Dropped at `ResultEnd`.
    live: FxHashMap<Box<str>, TargetRec>,

    /// Targets currently waiting on the result lock. Bounded by concurrency.
    lock_waits: FxHashMap<Box<str>, LockWait>,

    /// Targets currently waiting for admission past the notice threshold.
    /// Bounded by the admission queue.
    admission_waits: FxHashMap<Box<str>, AdmissionWait>,

    /// Remote cache uploads started and ended, rendered as one aggregate bar
    /// rather than thousands of per-target rows.
    ///
    /// Counted from the events alone, never from a target's live record: an
    /// upload is a background task that runs *after* the build's critical
    /// path, so its target's `ResultEnd` (which drops the record) can arrive
    /// between its Start and End. And `RemoteCacheWriteStart` is emitted
    /// *before* the upload takes one of the engine's 16 upload slots, so at
    /// 20k targets ~20k are started with 16 actually uploading: a per-target
    /// row would list targets that are queued, not slow.
    uploads_started: usize,
    uploads_done: usize,

    counters: Counters,
    /// Folded from `CacheOutcome` / `CacheHitRebuilt` only.
    cache: CacheCounts,

    /// Roots in first-seen order — never re-sorted, so consecutive renders differ
    /// by appends only and an agent diffing two fetches sees "one new root"
    /// rather than a reshuffled list.
    roots: Vec<RootFailure>,
    root_index: FxHashMap<Box<str>, usize>,

    /// Min-heap of the [`SLOWEST_KEPT`] longest completed targets.
    slowest: BinaryHeap<Reverse<Completed>>,

    /// Cache misses per package, for the rollup that replaces a per-target list.
    misses_by_pkg: FxHashMap<Box<str>, usize>,

    /// Each pool's unit name, from `RequestConfig`, so a wait row shows its
    /// amounts the way the pool's are written.
    pool_units: std::collections::BTreeMap<String, String>,
    /// Whether this invocation stops at the first failure. Reported by the
    /// engine, never inferred here — see `BuildEventKind::RequestConfig`.
    fail_fast: bool,
    scratch_disabled: bool,
    /// Open scratch waits: consumer -> (cache, started at). Drained into
    /// `scratch_waits` when the wait ends.
    scratch_wait_since: FxHashMap<Box<str>, (Box<str>, u64)>,
    /// Finished scratch waits per cache: `(waiters, total ms)`. The total is the
    /// number worth reporting — one target blocked briefly is noise, dozens
    /// blocked between them is why the job was slow.
    scratch_waits: FxHashMap<Box<str>, (u64, u64)>,
    /// Caches restored at a path they were not produced at, so they are present
    /// and inert. Named because nothing else distinguishes this from a hit.
    scratch_inert: FxHashSet<Box<str>>,
    /// Caches dropped for exceeding `max_size` — the targets using them ran cold.
    scratch_dropped: FxHashSet<Box<str>>,
    first_event_ms: Option<u64>,
    last_event_ms: u64,

    /// Set once the event stream closes. The build is over, so the status must
    /// settle: progress counts are not a reliable "finished" signal because a
    /// matched transparent group emits no `ResultEnd`.
    closed: bool,
}

/// A failing `ResultEnd`, borrowed from the event.
///
/// The engine extracts this structure once at the emit site, so the reporter
/// never has to re-derive it from prose. It previously told collateral damage
/// from a root failure by searching the flattened message for
/// `"dependency failed (root: …)"` — a sniff of a `Display` impl that would
/// break silently the moment that wording changed, taking the root/collateral
/// split with it.
#[derive(Clone, Copy)]
pub(crate) struct Failure<'a> {
    /// The file that did not evaluate, for a file culprit.
    pub file: Option<&'a str>,
    pub message: &'a str,
    pub upstream_of: Option<&'a str>,
    pub exit_status: Option<&'a str>,
    pub log_tail: Option<&'a LogTailData>,
    /// The record's log reference, from a current host.
    pub log: Option<&'a LogRef>,
}

/// The package part of `//pkg/sub:name`, or the whole addr if it has no `:`.
fn package_of(addr: &str) -> &str {
    match addr.rfind(':') {
        Some(i) => addr.get(..i).unwrap_or(addr),
        None => addr,
    }
}

impl Tally {
    /// Fold one event.
    ///
    /// This runs on the plugin's event-drain thread for every event — ~160k times
    /// on a 20k-target build — so it must stay allocation-light. In particular it
    /// must never `format!`, and must never allocate a package `String` per
    /// event (hence `get_mut`-then-`insert` on the package maps).
    pub(crate) fn apply(&mut self, ev: &BuildEvent) {
        self.first_event_ms.get_or_insert(ev.at_unix_ms);
        self.last_event_ms = self.last_event_ms.max(ev.at_unix_ms);

        // Exhaustive on purpose: a new `BuildEventKind` must be a compile error
        // here, not a silent drop. The previous `_ => {}` swallowed six kinds,
        // four of which this renderer wants.
        match &ev.kind {
            BuildEventKind::RequestConfig {
                // Not rendered: a busy-worker count did not tell a reader
                // anything the progress bar and the wait rows do not.
                max_workers: _,
                fail_fast,
                scratch_disabled,
                // Pool capacities; the report does not render them yet.
                resources: _,
                units,
            } => {
                self.pool_units.clone_from(units);
                self.fail_fast = *fail_fast;
                self.scratch_disabled = *scratch_disabled;
            }

            BuildEventKind::Matched { addrs, complete } => {
                for a in addrs {
                    // Allocate the key only for genuinely new addrs — `Matched`
                    // arrives incrementally and can repeat an addr.
                    if !self.matched.contains_key(a.as_str()) {
                        self.matched.insert(a.as_str().into(), false);
                    }
                }
                if *complete {
                    self.matched_complete = true;
                }
            }

            BuildEventKind::ResultStart { addr } => {
                self.ensure(addr, ev.at_unix_ms);
            }

            BuildEventKind::ResultEnd {
                addr,
                error,
                upstream_of,
                // The report keys roots by address; the file and the path
                // reach it in a later change.
                upstream_file: _,
                path: _,
                exit_status,
                // `exit_status` already names it.
                exit_code: _,
                log_tail,
                // The message already says it timed out; the report has no
                // separate place for it.
                timed_out: _,
                // CI output is unchanged (two-mode TUI I8): a stop still
                // reports as the failure it did before the field existed.
                cancelled: _,
                // The job summary names the failure; where its log is
                // stays in the step's own output.
                left_behind: _,
                // The summary names the failure by its message; the record's
                // box is the job log's. Its log reference is where the
                // report reads the tail from.
                failure,
                duplicate,
            } => {
                // Rows are keyed by `ResultStart`'s string, the same
                // canonical form.
                let addr = &addr.format();
                // Another end announced this culprit: close the row, count
                // nothing (one root per culprit).
                if *duplicate {
                    self.close(addr);
                    return;
                }
                self.finish(
                    addr,
                    error.as_deref().map(|message| Failure {
                        file: None,
                        message,
                        upstream_of: upstream_of.as_deref(),
                        exit_status: exit_status.as_deref(),
                        log_tail: log_tail.as_ref(),
                        log: failure.as_ref().and_then(|f| f.log.as_ref()),
                    }),
                    ev.at_unix_ms,
                );
            }

            BuildEventKind::ExecuteStart { addr, driver, .. } => {
                let at = ev.at_unix_ms;
                self.ensure(addr, at);
                // A target that executes is no longer waiting at admission. The
                // engine sends `AdmissionWaitEnd` first; this keeps a lost End
                // from leaving a stale `⧗` row in the live comment.
                self.admission_waits.remove(addr.as_str());
                // A hit that rebuilds is taken back by its `CacheHitRebuilt`;
                // nothing to infer here.
                if let Some(rec) = self.live.get_mut(addr.as_str()) {
                    rec.phase = Some((Phase::Execute, at));
                    rec.exec_started_ms.get_or_insert(at);
                    if rec.driver.is_none() {
                        rec.driver = Some(driver.as_str().into());
                    }
                }
            }

            BuildEventKind::ExecuteEnd { addr, error } => {
                self.clear_phase(addr);
                if error.is_none() {
                    self.counters.executed = self.counters.executed.saturating_add(1);
                }
            }

            BuildEventKind::ScratchPrepareStart { addr, .. } => {
                self.start_phase(addr, Phase::ScratchPrepare, ev.at_unix_ms);
            }
            BuildEventKind::ScratchPrepareEnd {
                addr,
                scratch,
                outcome,
                path_mismatch,
                ..
            } => {
                if *path_mismatch {
                    self.scratch_inert.insert(scratch.as_str().into());
                }
                if outcome == "dropped_over_max" {
                    self.scratch_dropped.insert(scratch.as_str().into());
                }
                self.clear_phase(addr);
            }
            BuildEventKind::RemoteCacheCredentialWaitStart { addr, .. } => {
                self.start_phase(addr, Phase::CredentialWait, ev.at_unix_ms);
            }
            BuildEventKind::RemoteCacheReadStart { addr } => {
                self.start_phase(addr, Phase::CachePull, ev.at_unix_ms);
            }
            BuildEventKind::LocalCacheWriteStart { addr } => {
                self.start_phase(addr, Phase::LocalCacheWrite, ev.at_unix_ms);
            }
            BuildEventKind::RemoteCacheWriteStart { .. } => {
                self.uploads_started = self.uploads_started.saturating_add(1);
            }
            BuildEventKind::RemoteCacheWriteEnd { .. } => {
                self.uploads_done = self.uploads_done.saturating_add(1);
            }
            BuildEventKind::RemoteCacheReadEnd { addr, .. }
            | BuildEventKind::RemoteCacheCredentialWaitEnd { addr, .. }
            | BuildEventKind::LocalCacheWriteEnd { addr, .. } => {
                self.clear_phase(addr);
            }

            // Tier events are per tier, not per target — a remote hit is a
            // local miss first — so they count nothing.
            BuildEventKind::LocalCacheHit { addr }
            | BuildEventKind::RemoteCacheHit { addr, .. } => {
                self.ensure(addr, ev.at_unix_ms);
            }
            BuildEventKind::RemoteCacheMiss { .. }
            | BuildEventKind::LocalCacheMiss { .. }
            | BuildEventKind::RemoteCacheSkipped { .. } => {}

            BuildEventKind::CacheOutcome { addr, outcome, .. } => {
                self.cache.apply(&ev.kind);
                if *outcome == CacheOutcomeKind::Miss {
                    self.bump_pkg_miss(addr);
                }
            }
            BuildEventKind::CacheHitRebuilt { addr, .. } => {
                // Only a rebuild the fold counts moves the rollup: one whose
                // `was` this build does not know moves nothing in either.
                if CacheCounts::delta(&ev.kind).is_some() {
                    self.cache.apply(&ev.kind);
                    self.bump_pkg_miss(addr);
                }
            }
            // The miss it follows was counted by its `CacheOutcome`.
            BuildEventKind::StaleOutputChanged { .. } => {}

            BuildEventKind::ResultLockWaitStart {
                addr, holder_pid, ..
            } => {
                self.lock_waits.insert(
                    addr.as_str().into(),
                    LockWait {
                        addr: addr.clone(),
                        since_ms: ev.at_unix_ms,
                        holder_pid: *holder_pid,
                    },
                );
            }
            BuildEventKind::ResultLockWaitEnd { addr } => {
                self.lock_waits.remove(addr.as_str());
            }
            BuildEventKind::AdmissionWaitStart {
                addr,
                pool,
                need,
                free,
                removals_pending,
                yielding_to,
                ..
            } => {
                self.admission_waits.insert(
                    addr.as_str().into(),
                    AdmissionWait {
                        addr: addr.clone(),
                        pool: pool.clone(),
                        unit: hcore::events::unit_of(&self.pool_units, pool),
                        need: *need,
                        free: *free,
                        removals_pending: *removals_pending,
                        yielding_to: yielding_to.as_ref().map(|to| {
                            let unit = hcore::events::unit_of(&self.pool_units, &to.pool);
                            (to.clone(), unit)
                        }),
                        since_ms: ev.at_unix_ms,
                    },
                );
            }
            BuildEventKind::AdmissionWaitEnd { addr } => {
                self.admission_waits.remove(addr.as_str());
            }

            BuildEventKind::ScratchLockWaitStart { addr, scratch, .. } => {
                self.scratch_wait_since.insert(
                    addr.as_str().into(),
                    (scratch.as_str().into(), ev.at_unix_ms),
                );
            }
            BuildEventKind::ScratchLockWaitEnd { addr, .. } => {
                if let Some((scratch, since)) = self.scratch_wait_since.remove(addr.as_str()) {
                    let e = self.scratch_waits.entry(scratch).or_insert((0, 0));
                    e.0 += 1;
                    e.1 += ev.at_unix_ms.saturating_sub(since);
                }
            }

            // Emitted only by `heph tool gc` / `clean`, which this hook does not
            // report on — those commands have their own output.
            BuildEventKind::GcTargetSwept { .. }
            | BuildEventKind::GcFailureLogsSwept { .. }
            | BuildEventKind::GcReplacedBlobsSwept { .. }
            | BuildEventKind::GcCacheDb { .. } => {}

            // The command prints its own "incomplete selection" block; the
            // job summary does not render it yet.
            BuildEventKind::SelectionIncomplete { .. } => {}
            // The job summary does not count skipped families yet.
            BuildEventKind::FamiliesSkipped { .. } => {}
            // heph's own displays only: no plugin is sent them.
            BuildEventKind::PluginAssetDownloadStart { .. }
            | BuildEventKind::PluginAssetDownloadProgress { .. }
            | BuildEventKind::PluginAssetDownloadRetry { .. }
            | BuildEventKind::PluginAssetDownloadEnd { .. }
            | BuildEventKind::PluginAssetWaitStart { .. }
            | BuildEventKind::PluginAssetWaitEnd { .. } => {}
            // A credentialed cache's turn-off and skips reach the user in the
            // run's own summary; the job summary does not render them yet.
            BuildEventKind::RemoteCacheDisabled { .. }
            | BuildEventKind::RemoteCacheSkips { .. } => {}
            // A refresh-ahead step reaches the user as a warning line and in
            // the target's failure report; the job summary does not tally it.
            BuildEventKind::CredentialRefresh(_) => {}

            // Codegen index diagnostics reach the user as log lines; the job
            // summary does not tally them.
            BuildEventKind::CodegenExcluded { .. } | BuildEventKind::CodegenImported { .. } => {}

            // An entrypoint's start: CI's job summary covers builds.
            BuildEventKind::InvocationStart { .. } => {}

            // A live gauge's sample; the summary is written once, at the end.
            BuildEventKind::PoolUsage { .. } => {}

            // A target's output groups, for a viewer's Outputs tab; the
            // summary lists no outputs.
            BuildEventKind::ResultOutputs { .. } => {}

            // An event kind from a host newer than this plugin. Skipping it keeps
            // the rest of the stream flowing; the alternative is a decode failure,
            // which the SDK treats as end-of-stream and would silently truncate
            // everything after it.
            BuildEventKind::Unknown => {}

            // A source file that did not evaluate: one root however many
            // targets reached it, keyed by the address that led into it,
            // which is what the targets it took down name as `upstream_of`.
            BuildEventKind::FileFailed {
                entry,
                error,
                file,
                // The report names no path: the job log's block has it.
                path: _,
                failure: _,
            } => self.record_root(
                &entry.format(),
                Failure {
                    file: Some(file.as_str()),
                    message: error,
                    upstream_of: None,
                    exit_status: None,
                    log_tail: None,
                    log: None,
                },
                None,
                ev.at_unix_ms,
            ),
        }
    }

    /// Ensure a record exists for `addr`, allocating the `Box<str>` key only on
    /// first sight.
    ///
    /// Deliberately does *not* return `&mut TargetRec`: doing so needs either a
    /// conditional-return borrow that current borrowck rejects, or `entry()`,
    /// which takes an owned key and would therefore allocate on every one of
    /// ~160k events. Callers pair this with `live.get_mut`. Two hashes on the hit
    /// path is far cheaper than one allocation.
    fn ensure(&mut self, addr: &str, at: u64) {
        if !self.live.contains_key(addr) {
            self.live.insert(
                addr.into(),
                TargetRec {
                    started_ms: at,
                    ..TargetRec::default()
                },
            );
        }
    }

    fn start_phase(&mut self, addr: &str, phase: Phase, at: u64) {
        self.ensure(addr, at);
        if let Some(rec) = self.live.get_mut(addr) {
            rec.phase = Some((phase, at));
        }
    }

    fn clear_phase(&mut self, addr: &str) {
        if let Some(rec) = self.live.get_mut(addr) {
            rec.phase = None;
        }
    }

    fn bump_pkg_miss(&mut self, addr: &str) {
        let pkg = package_of(addr);
        // `get_mut` first so the package key is allocated only on first sight —
        // otherwise this allocates a `String` on every one of ~160k events.
        if let Some(n) = self.misses_by_pkg.get_mut(pkg) {
            *n = n.saturating_add(1);
            return;
        }
        self.misses_by_pkg.insert(pkg.into(), 1);
    }

    /// Drop `addr`'s in-flight record and mark it done in the matched set.
    fn close(&mut self, addr: &str) -> Option<TargetRec> {
        let rec = self.live.remove(addr);

        // Progress is over the matched top-level set, deduped: the memoizer can
        // emit several `ResultEnd`s for one addr, and `done` must never exceed
        // `total`.
        if let Some(done) = self.matched.get_mut(addr)
            && !*done
        {
            *done = true;
            self.matched_done = self.matched_done.saturating_add(1);
        }
        rec
    }

    fn finish(&mut self, addr: &str, error: Option<Failure<'_>>, at: u64) {
        let rec = self.close(addr);

        // From its own `ExecuteStart` to its `ResultEnd`: the run and its cache
        // write, none of the wait for its deps or for admission.
        if let Some(rec) = &rec
            && error.is_none()
            && let Some(exec_started_ms) = rec.exec_started_ms
        {
            let duration_ms = at.saturating_sub(exec_started_ms);
            // Gate before building the row: most targets finish in under a
            // second, and their addr and driver need not be copied at all.
            self.admit_slowest(duration_ms, || Completed {
                duration_ms,
                addr: addr.to_string(),
                driver: rec.driver.as_deref().map(str::to_string),
            });
        }

        let Some(failure) = error else { return };

        if let Some(root) = failure.upstream_of {
            self.record_collateral(root, addr);
            return;
        }
        self.record_root(addr, failure, rec.as_ref(), at);
    }

    /// Add the row `row` builds to the "slowest" table if a completed target
    /// of `duration_ms` earns one: at least [`SLOWEST_MIN_MS`], and either the
    /// table has room or it is strictly longer than the shortest row kept,
    /// which it then replaces. `row` runs only for a target that gets in.
    fn admit_slowest(&mut self, duration_ms: u64, row: impl FnOnce() -> Completed) {
        if duration_ms < SLOWEST_MIN_MS {
            return;
        }
        if self.slowest.len() >= SLOWEST_KEPT {
            // `peek` on a min-heap of `Reverse` yields the shortest retained
            // duration.
            if self
                .slowest
                .peek()
                .is_none_or(|Reverse(min)| duration_ms <= min.duration_ms)
            {
                return;
            }
            self.slowest.pop();
        }
        self.slowest.push(Reverse(row()));
    }

    fn record_root(&mut self, addr: &str, failure: Failure<'_>, rec: Option<&TargetRec>, at: u64) {
        self.counters.roots_total = self.counters.roots_total.saturating_add(1);
        if self.root_index.contains_key(addr) {
            // Deduped: one addr can produce several `ResultEnd`s.
            self.counters.roots_total = self.counters.roots_total.saturating_sub(1);
            return;
        }
        if self.roots.len() >= ROOTS_KEPT {
            // Beyond the cap only the count is kept.
            return;
        }
        self.root_index.insert(addr.into(), self.roots.len());
        self.roots.push(RootFailure {
            addr: addr.to_string(),
            file: failure.file.map(str::to_string),
            message: failure.message.to_string(),
            exit_status: failure.exit_status.map(str::to_string),
            log_tail: failure.log_tail.cloned(),
            log: failure.log.cloned(),
            driver: rec.and_then(|r| r.driver.as_deref().map(str::to_string)),
            duration_ms: rec.map(|r| at.saturating_sub(r.started_ms)),
            blocked: 0,
            blocked_by_pkg: FxHashMap::default(),
        });
    }

    fn record_collateral(&mut self, root: &str, blocked_addr: &str) {
        self.counters.blocked = self.counters.blocked.saturating_add(1);
        let Some(&idx) = self.root_index.get(root) else {
            // The root is beyond `ROOTS_KEPT`, or its own `ResultEnd` has not
            // arrived yet. The global `blocked` counter above still reflects it.
            return;
        };
        let Some(rf) = self.roots.get_mut(idx) else {
            return;
        };
        rf.blocked = rf.blocked.saturating_add(1);
        let pkg = package_of(blocked_addr);
        if let Some(n) = rf.blocked_by_pkg.get_mut(pkg) {
            *n = n.saturating_add(1);
            return;
        }
        rf.blocked_by_pkg.insert(pkg.into(), 1);
    }

    pub(crate) fn set_closed(&mut self) {
        self.closed = true;
    }

    /// The event stream has ended: the build is over.
    pub(crate) fn is_closed(&self) -> bool {
        self.closed
    }

    pub(crate) fn counters(&self) -> Counters {
        Counters {
            cache: self.cache,
            ..self.counters
        }
    }

    pub(crate) fn roots(&self) -> &[RootFailure] {
        &self.roots
    }

    pub(crate) fn fail_fast(&self) -> bool {
        self.fail_fast
    }

    pub(crate) fn scratch_disabled(&self) -> bool {
        self.scratch_disabled
    }

    /// Caches that were restored but are inert — present, unused, and
    /// indistinguishable from a hit anywhere else in the report.
    pub(crate) fn scratch_inert(&self) -> Vec<&str> {
        let mut v: Vec<&str> = self.scratch_inert.iter().map(|s| &**s).collect();
        v.sort_unstable();
        v
    }

    /// Caches dropped for exceeding their cap. Every target using one ran cold,
    /// which is otherwise indistinguishable from a first build.
    pub(crate) fn scratch_dropped(&self) -> Vec<&str> {
        let mut v: Vec<&str> = self.scratch_dropped.iter().map(|s| &**s).collect();
        v.sort_unstable();
        v
    }

    /// Caches that serialized targets this run, as `(cache, waiters, total ms)`,
    /// worst total first.
    pub(crate) fn scratch_waits(&self) -> Vec<(&str, u64, u64)> {
        let mut v: Vec<(&str, u64, u64)> = self
            .scratch_waits
            .iter()
            .map(|(k, (n, ms))| (&**k, *n, *ms))
            .collect();
        v.sort_by(|a, b| b.2.cmp(&a.2).then_with(|| a.0.cmp(b.0)));
        v
    }

    /// Remote cache uploads as `(done, started)`. `started` grows while the
    /// build runs: it counts every upload queued so far, not a final total.
    pub(crate) fn uploads(&self) -> (usize, usize) {
        (self.uploads_done, self.uploads_started)
    }

    /// `(done, total, total_is_final)` over the matched top-level set.
    pub(crate) fn progress(&self) -> (usize, usize, bool) {
        (self.matched_done, self.matched.len(), self.matched_complete)
    }

    /// Elapsed across the observed event stream. Named "build time" rather than
    /// wall time: the first event is not process start, so this excludes startup
    /// and matcher resolution before the first emit.
    pub(crate) fn elapsed_ms(&self, now_ms: u64) -> u64 {
        let Some(first) = self.first_event_ms else {
            return 0;
        };
        let end = if self.closed {
            self.last_event_ms
        } else {
            now_ms.max(self.last_event_ms)
        };
        end.saturating_sub(first)
    }

    /// Foreground targets past `threshold_ms` in their current phase, longest
    /// first, capped at `limit`. Returns `(rows, total_over_threshold)` so the
    /// renderer can show a sample and an honest count.
    ///
    /// Scans only the in-flight map and never sorts more than `limit` rows: at
    /// 20k targets the previous implementation cloned and sorted every entry past
    /// the threshold on every 30-second render.
    pub(crate) fn running_longest(
        &self,
        now_ms: u64,
        threshold_ms: u64,
        limit: usize,
    ) -> (Vec<(String, &'static str, u64)>, usize) {
        let mut total = 0usize;
        let mut heap: BinaryHeap<Reverse<(u64, &str, &'static str)>> = BinaryHeap::new();
        for (addr, rec) in &self.live {
            let Some((phase, since)) = rec.phase else {
                continue;
            };
            let elapsed = now_ms.saturating_sub(since);
            if elapsed < threshold_ms {
                continue;
            }
            total = total.saturating_add(1);
            if heap.len() < limit {
                heap.push(Reverse((elapsed, addr, phase.label())));
            } else if let Some(Reverse((min, _, _))) = heap.peek()
                && elapsed > *min
            {
                heap.pop();
                heap.push(Reverse((elapsed, addr, phase.label())));
            }
        }
        let mut rows: Vec<(String, &'static str, u64)> = heap
            .into_iter()
            .map(|Reverse((elapsed, addr, phase))| (addr.to_string(), phase, elapsed))
            .collect();
        rows.sort_by_key(|(addr, _, elapsed)| (Reverse(*elapsed), addr.clone()));
        (rows, total)
    }

    /// Open admission waits, longest first (then by addr, so the order is
    /// stable across renders), capped at `limit`, with the total count. Every
    /// one is already past the engine's notice threshold.
    pub(crate) fn admission_waits(&self, limit: usize) -> (Vec<AdmissionWait>, usize) {
        let mut all: Vec<&AdmissionWait> = self.admission_waits.values().collect();
        let total = all.len();
        all.sort_by(|a, b| (a.since_ms, &a.addr).cmp(&(b.since_ms, &b.addr)));
        (all.into_iter().take(limit).cloned().collect(), total)
    }

    /// Lock waits past `threshold_ms`, longest first, capped at `limit`.
    pub(crate) fn lock_waits(
        &self,
        now_ms: u64,
        threshold_ms: u64,
        limit: usize,
    ) -> (Vec<LockWait>, usize) {
        let mut all: Vec<LockWait> = self
            .lock_waits
            .values()
            .filter(|w| now_ms.saturating_sub(w.since_ms) >= threshold_ms)
            .cloned()
            .collect();
        let total = all.len();
        all.sort_by_key(|w| (w.since_ms, w.addr.clone()));
        all.truncate(limit);
        (all, total)
    }

    /// The retained slowest completed targets, longest first.
    pub(crate) fn slowest(&self) -> Vec<Completed> {
        let mut v: Vec<Completed> = self.slowest.iter().map(|Reverse(c)| c.clone()).collect();
        v.sort_by(|a, b| b.cmp(a));
        v
    }

    /// Cache misses per package, most first, capped at `limit`. Returns the rows
    /// and the total package count.
    pub(crate) fn misses_by_package(&self, limit: usize) -> (Vec<(String, usize)>, usize) {
        let total = self.misses_by_pkg.len();
        let mut v: Vec<(String, usize)> = self
            .misses_by_pkg
            .iter()
            .map(|(k, n)| (k.to_string(), *n))
            .collect();
        v.sort_by(|a, b| b.1.cmp(&a.1).then_with(|| a.0.cmp(&b.0)));
        v.truncate(limit);
        (v, total)
    }

    /// ⏳ until the stream closes, then ✅ or ❌. Progress counts do not drive
    /// this: a matched transparent group emits no `ResultEnd`, so `done == total`
    /// is unreliable as a "finished" signal — the stream closing is the
    /// authoritative one.
    pub(crate) fn status_emoji(&self) -> &'static str {
        if !self.closed {
            if self.counters.roots_total > 0 {
                "❌"
            } else {
                "⏳"
            }
        } else if self.counters.roots_total == 0 {
            "✅"
        } else {
            "❌"
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    use hcore::events::CacheHitKind;

    fn outcome(addr: &str, outcome: CacheOutcomeKind) -> BuildEventKind {
        BuildEventKind::CacheOutcome {
            addr: addr.into(),
            outcome,
            reason: None,
            stale_host_path: None,
        }
    }

    fn rebuilt(addr: &str, was: CacheHitKind) -> BuildEventKind {
        BuildEventKind::CacheHitRebuilt {
            addr: addr.into(),
            was,
        }
    }

    fn ev(at: u64, kind: BuildEventKind) -> BuildEvent {
        BuildEvent {
            fetch: None,
            at_unix_ms: at,
            kind,
        }
    }

    fn matched(t: &mut Tally, addrs: &[&str], complete: bool) {
        t.apply(&ev(
            0,
            BuildEventKind::Matched {
                addrs: addrs.iter().map(|s| (*s).to_string()).collect(),
                complete,
            },
        ));
    }

    fn exec(t: &mut Tally, addr: &str, start: u64, end: u64) {
        t.apply(&ev(
            start,
            BuildEventKind::ExecuteStart {
                output_groups: Vec::new(),
                log_not_streamed: false,
                addr: addr.into(),
                driver: "exec".into(),
                cache: false,
                declared: None,
                reserved: None,
                queued_ms: None,
                admitted: None,
            },
        ));
        t.apply(&ev(
            end,
            BuildEventKind::ExecuteEnd {
                addr: addr.into(),
                error: None,
            },
        ));
        t.apply(&ev(
            end,
            BuildEventKind::ResultEnd {
                failure: None,
                duplicate: false,
                upstream_file: None,
                path: Vec::new(),
                left_behind: None,
                cancelled: false,
                timed_out: None,
                addr: hcore::events::test_support::addr(addr),
                error: None,
                upstream_of: None,
                exit_status: None,
                exit_code: None,
                log_tail: None,
            },
        ));
    }

    #[test]
    fn collateral_failures_fold_into_their_root() {
        // One broken leaf under 4k dependents must render as ONE failure with a
        // blocked count — not 4001 failures. This is the 20k-scale case.
        let mut t = Tally::default();
        t.apply(&ev(
            10,
            BuildEventKind::ResultEnd {
                failure: None,
                duplicate: false,
                upstream_file: None,
                path: Vec::new(),
                left_behind: None,
                cancelled: false,
                timed_out: None,
                addr: hcore::events::test_support::addr("//base:proto"),
                error: Some("execute //base:proto: process exited with status 1".into()),
                upstream_of: None,
                exit_status: None,
                exit_code: None,
                log_tail: None,
            },
        ));
        for i in 0..4_000 {
            t.apply(&ev(
                20,
                BuildEventKind::ResultEnd {
                    failure: None,
                    duplicate: false,
                    upstream_file: None,
                    path: Vec::new(),
                    left_behind: None,
                    cancelled: false,
                    timed_out: None,
                    addr: hcore::events::test_support::addr(&format!("//services/api:t{i}")),
                    error: Some("dependency failed".into()),
                    upstream_of: Some("//base:proto".into()),
                    exit_status: None,
                    exit_code: None,
                    log_tail: None,
                },
            ));
        }

        let c = t.counters();
        assert_eq!(c.roots_total, 1, "one root failure, not 4001");
        assert_eq!(c.blocked, 4_000, "collateral counted, not listed");
        assert_eq!(t.roots().len(), 1);
        let root = t.roots().first().expect("root");
        assert_eq!(root.addr, "//base:proto");
        assert_eq!(root.blocked, 4_000);
        assert_eq!(
            root.blocked_by_pkg.get("//services/api").copied(),
            Some(4_000),
            "blocked targets rolled up by package"
        );
    }

    /// A Ctrl-C that stopped one run is one entry of the report, with the
    /// targets that waited for it blocked behind it, not an entry each.
    #[test]
    fn a_stopped_target_blocks_those_that_waited_for_it() {
        let mut t = Tally::default();
        for (addr, upstream_of) in [
            ("//base:slow", None),
            ("//app:lib", Some("//base:slow")),
            ("//app:bin", Some("//base:slow")),
        ] {
            t.apply(&ev(
                10,
                BuildEventKind::ResultEnd {
                    failure: None,
                    duplicate: false,
                    upstream_file: None,
                    path: Vec::new(),
                    left_behind: None,
                    cancelled: true,
                    timed_out: None,
                    addr: hcore::events::test_support::addr(addr),
                    error: Some("cancelled".into()),
                    upstream_of: upstream_of.map(str::to_owned),
                    exit_status: None,
                    exit_code: None,
                    log_tail: None,
                },
            ));
        }

        let c = t.counters();
        assert_eq!((c.roots_total, c.blocked), (1, 2));
        let [root] = t.roots() else {
            panic!("one root, got {:?}", t.roots());
        };
        assert_eq!((root.addr.as_str(), root.blocked), ("//base:slow", 2));
        let doc = crate::report::full_document(&t, &c, 20, "run //...", None);
        assert_eq!(doc["failures"][0]["addr"], "//base:slow");
        assert_eq!(doc["failures"].as_array().map(Vec::len), Some(1));
    }

    /// A broken source file is one root however many requested targets live in
    /// it: its `FileFailed` is the root, keyed by the address that led into
    /// it, the targets it took down count against that root, and a
    /// non-announcing end closes its row without a second root. That end
    /// carries the file in `upstream_file` with no `upstream_of`, as the
    /// engine sends it, and the entry's own duplicate end (its `FileFailed`
    /// first) counts nothing either.
    #[test]
    fn tally_counts_file_culprit_once() {
        let mut t = Tally::default();
        matched(&mut t, &["//d:t1", "//d:t2", "//a:x"], true);
        t.apply(&ev(
            9,
            BuildEventKind::ResultStart {
                addr: "//d:t1".into(),
            },
        ));
        t.apply(&ev(
            10,
            BuildEventKind::FileFailed {
                failure: None,
                file: "d/BUILD".into(),
                entry: hcore::events::test_support::addr("//d:t1"),
                error: "evaluating d/BUILD: name 'nope' is not defined".into(),
                path: vec!["//d:t1".into()],
            },
        ));
        let end =
            |addr: &str, upstream_of: Option<&str>, duplicate: bool| BuildEventKind::ResultEnd {
                failure: None,
                duplicate,
                upstream_file: Some("d/BUILD".into()),
                path: Vec::new(),
                left_behind: None,
                cancelled: false,
                timed_out: None,
                addr: hcore::events::test_support::addr(addr),
                error: Some("evaluating d/BUILD: name 'nope' is not defined".into()),
                upstream_of: upstream_of.map(str::to_owned),
                exit_status: None,
                exit_code: None,
                log_tail: None,
            };
        t.apply(&ev(10, end("//d:t1", None, true)));
        t.apply(&ev(
            11,
            BuildEventKind::ResultStart {
                addr: "//a:x".into(),
            },
        ));
        t.apply(&ev(12, end("//a:x", Some("//d:t1"), false)));
        t.apply(&ev(
            13,
            BuildEventKind::ResultStart {
                addr: "//d:t2".into(),
            },
        ));
        t.apply(&ev(14, end("//d:t2", None, true)));

        let c = t.counters();
        assert_eq!(c.roots_total, 1, "one root for the file");
        assert_eq!(c.blocked, 1);
        let [root] = t.roots() else {
            panic!("one root: {:?}", t.roots());
        };
        assert_eq!(root.addr, "//d:t1");
        assert_eq!(root.file.as_deref(), Some("d/BUILD"));
        assert!(root.message.contains("d/BUILD"), "{}", root.message);
        assert_eq!(root.blocked, 1);
        let (done, total, _) = t.progress();
        assert_eq!(
            (done, total),
            (3, 3),
            "the duplicate ends closed //d:t1 and //d:t2"
        );

        // Every surface names the file as what failed: the comment's
        // headings, the annotation's title, and the JSON beside the address.
        let ctx = crate::render::RenderCtx {
            heading: "heph",
            now_ms: 20,
            slow_after_ms: 30_000,
            run_url: None,
        };
        let live = crate::render::render_live(&t, &ctx, usize::MAX);
        assert!(live.contains("### `d/BUILD` — failed"), "{live}");
        let done = crate::render::render_final(&t, &ctx, usize::MAX);
        assert!(done.contains("### `d/BUILD`\n"), "{done}");
        let [note] = crate::report::annotations(t.roots(), 10)
            .try_into()
            .expect("one");
        assert!(note.starts_with("::error title=heph d/BUILD::"), "{note}");
        let doc = crate::report::full_document(&t, &c, 20, "run //...", None);
        assert_eq!(doc["failures"][0]["file"], "d/BUILD");
        assert_eq!(doc["failures"][0]["addr"], "//d:t1");
    }

    /// A target only a query's look started ends `cancelled` and `duplicate`:
    /// no failure, though a stop alone is one here.
    #[test]
    fn a_duplicate_stop_is_no_failure() {
        for (duplicate, roots) in [(false, 1), (true, 0)] {
            let mut t = Tally::default();
            t.apply(&ev(
                5,
                BuildEventKind::ResultEnd {
                    failure: None,
                    duplicate,
                    upstream_file: None,
                    path: Vec::new(),
                    left_behind: None,
                    cancelled: true,
                    timed_out: None,
                    addr: hcore::events::test_support::addr("//a:x"),
                    error: Some("not built".into()),
                    upstream_of: None,
                    exit_status: None,
                    exit_code: None,
                    log_tail: None,
                },
            ));
            assert_eq!(t.counters().roots_total, roots, "duplicate={duplicate}");
        }
    }

    #[test]
    fn duplicate_result_end_is_not_double_counted() {
        // The result memoizer keys on `(addr, outputs, is_top)`, so one addr can
        // emit several `ResultEnd`s.
        let mut t = Tally::default();
        matched(&mut t, &["//a:x"], true);
        for _ in 0..3 {
            t.apply(&ev(
                5,
                BuildEventKind::ResultEnd {
                    failure: None,
                    duplicate: false,
                    upstream_file: None,
                    path: Vec::new(),
                    left_behind: None,
                    cancelled: false,
                    timed_out: None,
                    addr: hcore::events::test_support::addr("//a:x"),
                    error: Some("boom".into()),
                    upstream_of: None,
                    exit_status: None,
                    exit_code: None,
                    log_tail: None,
                },
            ));
        }
        assert_eq!(t.counters().roots_total, 1, "root deduped by addr");
        assert_eq!(t.roots().len(), 1);
        let (done, total, _) = t.progress();
        assert_eq!((done, total), (1, 1), "done must never exceed total");
    }

    #[test]
    fn cache_hit_is_retracted_when_the_target_rebuilds() {
        // A manifest can outlive its blobs, so an announced hit can still rebuild.
        let mut t = Tally::default();
        t.apply(&ev(1, outcome("//a:x", CacheOutcomeKind::LocalHit)));
        assert_eq!(t.counters().cached(), 1);
        t.apply(&ev(2, rebuilt("//a:x", CacheHitKind::Local)));
        t.apply(&ev(
            2,
            BuildEventKind::ExecuteStart {
                output_groups: Vec::new(),
                log_not_streamed: false,
                addr: "//a:x".into(),
                driver: "exec".into(),
                cache: true,
                declared: None,
                reserved: None,
                queued_ms: None,
                admitted: None,
            },
        ));
        let c = t.counters();
        assert_eq!(c.cached(), 0, "hit retracted off its counter");
        assert_eq!((c.misses(), c.rebuilt()), (1, 1));
        let (rows, _) = t.misses_by_package(10);
        assert_eq!(
            rows,
            vec![("//a".to_string(), 1)],
            "a rebuilt hit is a miss"
        );
        t.apply(&ev(
            3,
            BuildEventKind::ExecuteEnd {
                addr: "//a:x".into(),
                error: None,
            },
        ));
        let c = t.counters();
        assert_eq!(c.executed, 1);
        assert_eq!(
            c.executed + c.cached(),
            1,
            "executed + cached must not exceed the target count"
        );
    }

    #[test]
    fn local_and_remote_hits_are_counted_separately() {
        let mut t = Tally::default();
        t.apply(&ev(1, outcome("//a:l", CacheOutcomeKind::LocalHit)));
        t.apply(&ev(2, outcome("//a:r", CacheOutcomeKind::RemoteHit)));
        let c = t.counters();
        assert_eq!((c.local_hits(), c.remote_hits()), (1, 1));
        assert_eq!(c.cached(), 2);
    }

    /// The shared stream every consumer folds: same hits, misses and rate as
    /// `CacheCounts` itself, the remote hit included.
    #[test]
    fn cache_counts_agree_across_consumers() {
        let mut t = Tally::default();
        let mut fold = CacheCounts::default();
        for e in hcore::events::test_support::cache_stream() {
            fold.apply(&e.kind);
            t.apply(&e);
        }
        t.set_closed();
        let c = t.counters();
        assert_eq!(c.cache, fold);
        let (l, r, m, rb) = hcore::events::test_support::CACHE_STREAM_EXPECTED;
        let n = |x: u64| usize::try_from(x).expect("small");
        assert_eq!(
            (c.local_hits(), c.remote_hits(), c.misses(), c.rebuilt()),
            (n(l), n(r), n(m), n(rb))
        );
        assert_eq!(c.hit_rate(), fold.hit_rate());
        // The package rollup counts the same misses: cold, solo and both
        // rebuilds, nothing for the remote hit's package `//q` beyond its
        // one cold target, and nothing for `//t:odd`, whose rebuild names a
        // hit kind this build does not know.
        let (rows, _) = t.misses_by_package(10);
        let total: usize = rows.iter().map(|(_, n)| n).sum();
        assert_eq!(total, c.misses());
    }

    #[test]
    fn remote_hit_package_is_not_in_miss_rollup() {
        let mut t = Tally::default();
        for i in 0..3 {
            let addr = format!("//remote:t{i}");
            t.apply(&ev(
                1,
                BuildEventKind::LocalCacheMiss { addr: addr.clone() },
            ));
            t.apply(&ev(
                2,
                BuildEventKind::RemoteCacheHit {
                    addr: addr.clone(),
                    cache: None,
                },
            ));
            t.apply(&ev(2, outcome(&addr, CacheOutcomeKind::RemoteHit)));
        }
        t.apply(&ev(
            3,
            BuildEventKind::LocalCacheMiss {
                addr: "//cold:x".into(),
            },
        ));
        t.apply(&ev(3, outcome("//cold:x", CacheOutcomeKind::Miss)));
        let (rows, total) = t.misses_by_package(10);
        assert_eq!(rows, vec![("//cold".to_string(), 1)]);
        assert_eq!(total, 1);
    }

    #[test]
    fn queued_uploads_never_appear_as_slow_targets() {
        // `RemoteCacheWriteStart` fires before the upload semaphore is acquired,
        // so at 20k targets ~20k are "in flight" with 16 uploading. They must be
        // one aggregate number, never per-target rows.
        let mut t = Tally::default();
        for i in 0..5_000 {
            t.apply(&ev(
                0,
                BuildEventKind::RemoteCacheWriteStart {
                    addr: format!("//a:t{i}"),
                },
            ));
        }
        let (rows, total) = t.running_longest(600_000, 30_000, 6);
        assert!(rows.is_empty(), "background uploads are not slow targets");
        assert_eq!(total, 0);
        assert_eq!(t.uploads(), (0, 5_000), "surfaced as one aggregate count");
    }

    /// The upload is a background task: the target's `ResultEnd` can arrive
    /// between its upload's Start and End. The count must still come back
    /// down when the upload ends.
    #[test]
    fn an_upload_that_outlives_its_target_is_still_counted_done() {
        let mut t = Tally::default();
        t.apply(&ev(
            0,
            BuildEventKind::RemoteCacheWriteStart {
                addr: "//a:x".into(),
            },
        ));
        exec(&mut t, "//a:x", 1, 2);
        t.apply(&ev(
            3,
            BuildEventKind::RemoteCacheWriteEnd {
                addr: "//a:x".into(),
                error: None,
            },
        ));
        assert_eq!(t.uploads(), (1, 1), "nothing is still uploading");
    }

    #[test]
    fn running_longest_samples_without_sorting_everything() {
        let mut t = Tally::default();
        // 500 concurrently-executing targets, all past the threshold; the ones
        // that started earliest are the slowest.
        for i in 0..500u64 {
            t.apply(&ev(
                i,
                BuildEventKind::ExecuteStart {
                    output_groups: Vec::new(),
                    log_not_streamed: false,
                    addr: format!("//a:t{i}"),
                    driver: "exec".into(),
                    cache: false,
                    declared: None,
                    reserved: None,
                    queued_ms: None,
                    admitted: None,
                },
            ));
        }
        let (rows, total) = t.running_longest(100_000, 30_000, 6);
        assert_eq!(rows.len(), 6, "sample capped");
        assert_eq!(total, 500, "but the true count is reported");
        // Longest first, and the longest is the earliest-started.
        assert_eq!(rows.first().map(|r| r.0.as_str()), Some("//a:t0"));
        assert!(
            rows.windows(2).all(|w| w[0].2 >= w[1].2),
            "rows ordered longest-first"
        );
    }

    #[test]
    fn slowest_completed_is_bounded_and_keeps_the_longest() {
        let mut t = Tally::default();
        // 1000 completions of increasing duration; only the top 20 are retained.
        for i in 0..1_000u64 {
            exec(&mut t, &format!("//a:t{i}"), 0, SLOWEST_MIN_MS + i);
        }
        let slowest = t.slowest();
        assert_eq!(slowest.len(), SLOWEST_KEPT, "heap bounded");
        assert_eq!(
            slowest.first().map(|c| c.duration_ms),
            Some(SLOWEST_MIN_MS + 999),
            "longest first"
        );
        assert_eq!(
            slowest.last().map(|c| c.duration_ms),
            Some(SLOWEST_MIN_MS + 980),
            "keeps the longest, not the first seen"
        );
        assert!(
            slowest
                .windows(2)
                .all(|w| w[0].duration_ms >= w[1].duration_ms),
            "ordered"
        );
    }

    /// A target is requested (`ResultStart`) before its deps resolve, so its
    /// wait on them must not count toward its duration. The production case: a
    /// `relocate` of a Go binary was listed at 47s, the time the Go
    /// link took, while its own run took milliseconds.
    #[test]
    fn slowest_counts_from_execute_start_not_from_the_wait_on_deps() {
        let mut t = Tally::default();
        let start = |t: &mut Tally, addr: &str, at: u64| {
            t.apply(&ev(at, BuildEventKind::ResultStart { addr: addr.into() }));
        };
        // Both requested at 0; the group waits on the binary for 47s.
        start(&mut t, "//svc:image_bin", 0);
        start(&mut t, "//svc:bin", 0);
        exec(&mut t, "//svc:bin", 100, 47_000);
        exec(&mut t, "//svc:image_bin", 47_000, 47_005);
        // A target that waited 40s on its deps, then ran for 3s.
        start(&mut t, "//svc:test", 0);
        exec(&mut t, "//svc:test", 40_000, 43_000);

        let rows: Vec<(String, u64)> = t
            .slowest()
            .into_iter()
            .map(|c| (c.addr, c.duration_ms))
            .collect();
        assert_eq!(
            rows,
            vec![
                ("//svc:bin".to_string(), 46_900),
                ("//svc:test".to_string(), 3_000),
            ],
            "own run only; the 5ms group is not a slow target"
        );
    }

    #[test]
    fn slowest_leaves_out_targets_under_a_second() {
        let mut t = Tally::default();
        exec(&mut t, "//a:quick", 0, SLOWEST_MIN_MS - 1);
        exec(&mut t, "//a:second", 0, SLOWEST_MIN_MS);
        let addrs: Vec<String> = t.slowest().into_iter().map(|c| c.addr).collect();
        assert_eq!(addrs, vec!["//a:second".to_string()]);
    }

    /// Once the table is full, a target as long as the shortest row does not
    /// displace it (the first seen stays); a longer one replaces it.
    #[test]
    fn slowest_full_table_keeps_ties_and_replaces_on_longer() {
        let mut t = Tally::default();
        for i in 0..SLOWEST_KEPT {
            exec(&mut t, &format!("//a:kept{i:02}"), 0, SLOWEST_MIN_MS);
        }
        exec(&mut t, "//a:equal", 0, SLOWEST_MIN_MS);
        let addrs: Vec<String> = t.slowest().into_iter().map(|c| c.addr).collect();
        assert_eq!(addrs.len(), SLOWEST_KEPT);
        assert!(
            !addrs.iter().any(|a| a == "//a:equal"),
            "a tie must not displace a kept row: {addrs:?}"
        );

        exec(&mut t, "//a:longer", 0, SLOWEST_MIN_MS + 1);
        let slowest = t.slowest();
        assert_eq!(slowest.len(), SLOWEST_KEPT, "still bounded");
        assert_eq!(
            slowest.first().map(|c| c.addr.as_str()),
            Some("//a:longer"),
            "the longer target is admitted, longest first"
        );
        assert_eq!(
            slowest
                .iter()
                .filter(|c| c.addr.starts_with("//a:kept"))
                .count(),
            SLOWEST_KEPT - 1,
            "exactly one shortest row made room"
        );
    }

    #[test]
    fn progress_counts_only_matched_targets() {
        let mut t = Tally::default();
        matched(&mut t, &["//a:x", "//a:y"], true);
        // A dependency finishes — not matched, so it moves no progress.
        exec(&mut t, "//dep:d", 0, 5);
        let (done, total, complete) = t.progress();
        assert_eq!((done, total, complete), (0, 2, true));
        exec(&mut t, "//a:x", 0, 5);
        assert_eq!(t.progress().0, 1);
    }

    fn wait(t: &mut Tally, addr: &str, scratch: &str, start: u64, end: u64) {
        t.apply(&ev(
            start,
            BuildEventKind::ScratchLockWaitStart {
                addr: addr.into(),
                scratch: scratch.into(),
                access: "exclusive".into(),
                holder_pid: None,
            },
        ));
        t.apply(&ev(
            end,
            BuildEventKind::ScratchLockWaitEnd {
                addr: addr.into(),
                scratch: scratch.into(),
            },
        ));
    }

    /// Waits aggregate per cache, and the report orders by what the contention
    /// actually cost rather than by who waited most recently.
    #[test]
    fn scratch_waits_aggregate_per_cache_worst_first() {
        let mut t = Tally::default();
        wait(&mut t, "//a:x", "//build:gocache", 0, 1_000);
        wait(&mut t, "//a:y", "//build:gocache", 0, 2_000);
        wait(&mut t, "//a:z", "//build:gomodcache", 0, 10_000);

        assert_eq!(
            t.scratch_waits(),
            vec![
                ("//build:gomodcache", 1, 10_000),
                ("//build:gocache", 2, 3_000),
            ],
        );
    }

    /// An `End` with no `Start` is ignored rather than counted as a zero-length
    /// wait. Reachable two ways: a host older than these events, and a budgeted
    /// stream that dropped the `Start`.
    #[test]
    fn an_unmatched_scratch_wait_end_is_ignored() {
        let mut t = Tally::default();
        t.apply(&ev(
            5_000,
            BuildEventKind::ScratchLockWaitEnd {
                addr: "//a:x".into(),
                scratch: "//build:gocache".into(),
            },
        ));
        assert!(t.scratch_waits().is_empty(), "no wait was ever announced");
    }

    fn prepared(t: &mut Tally, addr: &str, scratch: &str, outcome: &str, mismatch: bool) {
        t.apply(&ev(
            0,
            BuildEventKind::ScratchPrepareStart {
                addr: addr.into(),
                scratch: scratch.into(),
            },
        ));
        t.apply(&ev(
            1,
            BuildEventKind::ScratchPrepareEnd {
                addr: addr.into(),
                scratch: scratch.into(),
                outcome: outcome.into(),
                bytes: 0,
                path_mismatch: mismatch,
                error: None,
            },
        ));
    }

    /// An inert restore is collected and deduped by cache — 50 consumers of one
    /// inert cache is one problem, not 50 identical warnings.
    #[test]
    fn an_inert_restore_is_reported_once_per_cache() {
        let mut t = Tally::default();
        for i in 0..50 {
            prepared(
                &mut t,
                &format!("//a:x{i}"),
                "//build:gocache",
                "pulled",
                true,
            );
        }
        assert_eq!(t.scratch_inert(), vec!["//build:gocache"]);
    }

    /// A dropped cache is reported once per cache, however many targets used it.
    #[test]
    fn a_dropped_cache_is_reported_once_per_cache() {
        let mut t = Tally::default();
        for i in 0..50 {
            prepared(
                &mut t,
                &format!("//a:y{i}"),
                "//build:gomodcache",
                "dropped_over_max",
                false,
            );
        }
        assert_eq!(t.scratch_dropped(), vec!["//build:gomodcache"]);
        assert!(
            t.scratch_inert().is_empty(),
            "a drop is not an inert restore"
        );
    }

    /// An ordinary outcome is not a problem — otherwise every cold CI run would
    /// raise a warning.
    #[test]
    fn a_normal_prepare_reports_no_problem() {
        let mut t = Tally::default();
        prepared(&mut t, "//a:x", "//build:gocache", "warm", false);
        prepared(&mut t, "//a:y", "//build:gocache", "pulled", false);
        assert!(t.scratch_inert().is_empty() && t.scratch_dropped().is_empty());
    }

    /// A target warming its cache shows as in-flight under its own phase label.
    /// It is on the critical path — it holds the slot guard and runs before the
    /// worker permit — so unlike a background upload it belongs in "running
    /// longest".
    #[test]
    fn a_scratch_prepare_is_a_foreground_phase() {
        let mut t = Tally::default();
        t.apply(&ev(
            0,
            BuildEventKind::ScratchPrepareStart {
                addr: "//a:x".into(),
                scratch: "//build:gocache".into(),
            },
        ));
        let (running, _) = t.running_longest(60_000, 1_000, 5);
        assert_eq!(running.len(), 1, "the target is in flight");
        assert_eq!(running[0].1, "scratch prepare", "under its own phase label");

        t.apply(&ev(
            1_000,
            BuildEventKind::ScratchPrepareEnd {
                addr: "//a:x".into(),
                scratch: "//build:gocache".into(),
                outcome: "warm".into(),
                bytes: 0,
                path_mismatch: false,
                error: None,
            },
        ));
        assert!(
            t.running_longest(60_000, 1_000, 5).0.is_empty(),
            "the phase cleared",
        );
    }

    #[test]
    fn counters_are_graph_wide() {
        // Decision recorded in docs/GHA_REPORTING.md §13.4: `executed` and
        // `cached` both count the whole graph, so the two are reconcilable
        // against each other even though progress is matched-only.
        let mut t = Tally::default();
        matched(&mut t, &["//a:top"], true);
        exec(&mut t, "//dep:one", 0, 1);
        exec(&mut t, "//dep:two", 0, 1);
        exec(&mut t, "//a:top", 0, 2);
        assert_eq!(t.counters().executed, 3, "dependencies included");
        assert_eq!(t.progress(), (1, 1, true), "progress stays matched-only");
    }

    #[test]
    fn misses_roll_up_by_package() {
        let mut t = Tally::default();
        for i in 0..30 {
            t.apply(&ev(
                0,
                outcome(&format!("//services/api:t{i}"), CacheOutcomeKind::Miss),
            ));
        }
        for i in 0..10 {
            t.apply(&ev(
                0,
                outcome(&format!("//web:t{i}"), CacheOutcomeKind::Miss),
            ));
        }
        let (rows, total_pkgs) = t.misses_by_package(10);
        assert_eq!(total_pkgs, 2);
        assert_eq!(
            rows.first().map(|(p, n)| (p.as_str(), *n)),
            Some(("//services/api", 30)),
            "most misses first"
        );
        assert_eq!(t.counters().misses(), 40);
    }

    #[test]
    fn hit_rate_is_none_when_the_cache_was_never_consulted() {
        let t = Tally::default();
        assert!(t.counters().hit_rate().is_none(), "0% would be a lie");
        let mut t = Tally::default();
        t.apply(&ev(0, outcome("//a:x", CacheOutcomeKind::LocalHit)));
        t.apply(&ev(0, outcome("//a:y", CacheOutcomeKind::Miss)));
        assert_eq!(t.counters().hit_rate(), Some(0.5));
    }

    /// The wait for a cache credential is what the target is on, never an
    /// execution; it and the skip leave every count and the hit rate alone.
    #[test]
    fn a_credential_wait_and_skip_count_nothing() {
        let mut t = Tally::default();
        t.apply(&ev(
            0,
            BuildEventKind::RemoteCacheCredentialWaitStart {
                addr: "//a:x".into(),
                credential: "//auth:c".into(),
            },
        ));
        let phase = |t: &Tally| t.live.get("//a:x").and_then(|r| r.phase);
        assert_eq!(phase(&t), Some((Phase::CredentialWait, 0)));
        t.apply(&ev(
            10,
            BuildEventKind::RemoteCacheCredentialWaitEnd {
                addr: "//a:x".into(),
                credential: "//auth:c".into(),
                outcome: hcore::events::CredentialWaitOutcome::Answered,
            },
        ));
        t.apply(&ev(
            10,
            BuildEventKind::RemoteCacheSkipped {
                addr: "//a:x".into(),
                cache: "shared".into(),
                credential: "//auth:c".into(),
                reason: "closure".into(),
                cause: None,
                needed_by: None,
            },
        ));
        assert_eq!(phase(&t), None, "cleared on end");
        assert_eq!(t.counters().executed, 0);
        assert!(t.counters().hit_rate().is_none());
    }

    #[test]
    fn lock_waits_surface_with_their_holder() {
        let mut t = Tally::default();
        t.apply(&ev(
            0,
            BuildEventKind::ResultLockWaitStart {
                addr: "//a:x".into(),
                holder_pid: Some(4412),
                in_use_by_readers: false,
            },
        ));
        let (waits, total) = t.lock_waits(60_000, 30_000, 5);
        assert_eq!(total, 1);
        assert_eq!(waits.first().and_then(|w| w.holder_pid), Some(4412));
        t.apply(&ev(
            0,
            BuildEventKind::ResultLockWaitEnd {
                addr: "//a:x".into(),
            },
        ));
        assert_eq!(t.lock_waits(60_000, 30_000, 5).1, 0, "cleared on end");
    }

    #[test]
    fn admission_waits_render_as_the_tui_row_and_clear_on_end() {
        let mut t = Tally::default();
        let start = |addr: &str, need: u64| BuildEventKind::AdmissionWaitStart {
            addr: addr.into(),
            pool: "cpu".into(),
            need,
            free: 2_000_000,
            ahead: 6,
            removals_pending: None,
            yielding_to: None,
        };
        t.apply(&ev(1_000, start("//a:b", 4_000_000)));
        t.apply(&ev(5_000, start("//a:c", 500_000)));
        let (waits, total) = t.admission_waits(5);
        assert_eq!(total, 2);
        let rows: Vec<String> = waits.iter().map(|w| w.markdown(42_000)).collect();
        assert_eq!(
            rows,
            [
                "`//a:b` waits for cpu 4 (2 free, 41s)",
                "`//a:c` waits for cpu 0.5 (2 free, 37s)",
            ],
            "longest first"
        );
        assert_eq!(t.admission_waits(1).0.len(), 1, "capped");
        assert_eq!(t.admission_waits(1).1, 2, "the total is uncapped");
        t.apply(&ev(
            42_000,
            BuildEventKind::AdmissionWaitEnd {
                addr: "//a:b".into(),
            },
        ));
        // An End with no Start is ignored.
        t.apply(&ev(
            42_000,
            BuildEventKind::AdmissionWaitEnd {
                addr: "//a:zz".into(),
            },
        ));
        let (waits, total) = t.admission_waits(5);
        assert_eq!(total, 1, "cleared on end");
        assert_eq!(waits.first().map(|w| w.addr.as_str()), Some("//a:c"));
    }

    /// A wait on a custom pool reads in the unit `RequestConfig` announced
    /// for it.
    #[test]
    fn an_admission_wait_on_a_custom_pool_reads_in_its_unit() {
        let mut t = Tally::default();
        t.apply(&ev(
            0,
            BuildEventKind::RequestConfig {
                max_workers: 4,
                fail_fast: false,
                scratch_disabled: false,
                resources: [("scratch_disk".into(), Some(8 << 30))].into(),
                units: [("scratch_disk".into(), "bytes".into())].into(),
            },
        ));
        t.apply(&ev(
            1_000,
            BuildEventKind::AdmissionWaitStart {
                addr: "//a:b".into(),
                pool: "scratch_disk".into(),
                need: 4 << 30,
                free: 1 << 30,
                ahead: 0,
                removals_pending: None,
                yielding_to: None,
            },
        ));
        let (waits, _) = t.admission_waits(5);
        assert_eq!(
            waits.iter().map(|w| w.markdown(2_000)).collect::<Vec<_>>(),
            ["`//a:b` waits for scratch_disk 4.0 GiB (1.0 GiB free, 1s)"]
        );
    }

    /// A wait held back for the oldest waiter names that waiter's need, in
    /// the unit announced for the pool it yields, not the pool it waits on.
    #[test]
    fn an_admission_wait_names_what_it_yields_to_in_that_pools_unit() {
        let mut t = Tally::default();
        t.apply(&ev(
            0,
            BuildEventKind::RequestConfig {
                max_workers: 4,
                fail_fast: false,
                scratch_disabled: false,
                resources: [("scratch_disk".into(), Some(8 << 30))].into(),
                units: [("scratch_disk".into(), "bytes".into())].into(),
            },
        ));
        t.apply(&ev(
            1_000,
            BuildEventKind::AdmissionWaitStart {
                addr: "//a:b".into(),
                pool: "cpu".into(),
                need: 1_000_000,
                free: 3_000_000,
                ahead: 2,
                removals_pending: None,
                yielding_to: Some(hcore::events::YieldingToData {
                    pool: "scratch_disk".into(),
                    need: 4 << 30,
                }),
            },
        ));
        let (waits, _) = t.admission_waits(5);
        assert_eq!(
            waits.iter().map(|w| w.markdown(2_000)).collect::<Vec<_>>(),
            ["`//a:b` waits for cpu 1 (3 free, yielding to a scratch_disk 4.0 GiB run, 1s)"]
        );
    }

    #[test]
    fn status_settles_when_the_stream_closes() {
        let mut t = Tally::default();
        // A matched transparent group emits no `ResultEnd`, so `done == total`
        // can never be reached; the stream closing is the authoritative signal.
        matched(&mut t, &["//a:grp"], false);
        assert_eq!(t.status_emoji(), "⏳");
        t.set_closed();
        assert_eq!(t.status_emoji(), "✅");
    }

    #[test]
    fn a_failure_shows_as_failed_while_still_running() {
        // Diagnosing before the end is the point: the status must go red the
        // moment a root failure lands, not at close.
        let mut t = Tally::default();
        matched(&mut t, &["//a:x", "//a:y"], true);
        assert_eq!(t.status_emoji(), "⏳");
        t.apply(&ev(
            5,
            BuildEventKind::ResultEnd {
                failure: None,
                duplicate: false,
                upstream_file: None,
                path: Vec::new(),
                left_behind: None,
                cancelled: false,
                timed_out: None,
                addr: hcore::events::test_support::addr("//a:x"),
                error: Some("boom".into()),
                upstream_of: None,
                exit_status: None,
                exit_code: None,
                log_tail: None,
            },
        ));
        assert_eq!(t.status_emoji(), "❌", "red before the build finishes");
    }

    #[test]
    fn roots_are_capped_but_still_counted() {
        let mut t = Tally::default();
        for i in 0..200 {
            t.apply(&ev(
                0,
                BuildEventKind::ResultEnd {
                    failure: None,
                    duplicate: false,
                    upstream_file: None,
                    path: Vec::new(),
                    left_behind: None,
                    cancelled: false,
                    timed_out: None,
                    addr: hcore::events::test_support::addr(&format!("//a:t{i}")),
                    error: Some("boom".into()),
                    upstream_of: None,
                    exit_status: None,
                    exit_code: None,
                    log_tail: None,
                },
            ));
        }
        assert_eq!(t.roots().len(), ROOTS_KEPT, "detail capped");
        assert_eq!(t.counters().roots_total, 200, "count is exact");
    }

    #[test]
    fn roots_keep_first_seen_order() {
        // Consecutive renders must differ by appends only, so an agent diffing
        // two fetches sees "one new root" rather than a reshuffle.
        let mut t = Tally::default();
        for addr in ["//c:z", "//a:x", "//b:y"] {
            t.apply(&ev(
                0,
                BuildEventKind::ResultEnd {
                    failure: None,
                    duplicate: false,
                    upstream_file: None,
                    path: Vec::new(),
                    left_behind: None,
                    cancelled: false,
                    timed_out: None,
                    addr: hcore::events::test_support::addr(addr),
                    error: Some("boom".into()),
                    upstream_of: None,
                    exit_status: None,
                    exit_code: None,
                    log_tail: None,
                },
            ));
        }
        let order: Vec<&str> = t.roots().iter().map(|r| r.addr.as_str()).collect();
        assert_eq!(order, vec!["//c:z", "//a:x", "//b:y"], "not re-sorted");
    }

    #[test]
    fn a_root_failure_carries_its_exit_status_and_log_tail() {
        // The whole point of the structured event: the report can show what
        // actually went wrong instead of one line of a flattened cause chain.
        let mut t = Tally::default();
        t.apply(&ev(
            10,
            BuildEventKind::ResultEnd {
                failure: None,
                duplicate: false,
                upstream_file: None,
                path: Vec::new(),
                left_behind: None,
                cancelled: false,
                timed_out: None,
                addr: hcore::events::test_support::addr("//services/api:test"),
                error: Some("target failed: //services/api:test".into()),
                upstream_of: None,
                exit_status: Some("exit status: 1".into()),
                exit_code: None,
                log_tail: Some(LogTailData {
                    text: "--- FAIL: TestCreateUser (0.03s)\n    want 201, got 500".into(),
                    start_line: 88,
                    streamed: false,
                }),
            },
        ));
        let root = t.roots().first().expect("root recorded");
        assert_eq!(root.exit_status.as_deref(), Some("exit status: 1"));
        assert!(
            root.log_tail
                .as_ref()
                .is_some_and(|l| l.text.contains("TestCreateUser")),
            "log tail reaches the reporter"
        );
    }

    /// Protocol number 1 names the log and not the run that wrote it. The report then shows the log
    /// that is there, a newer run's too; with the id it shows none rather than another run's.
    #[test]
    fn a_log_without_the_id_of_its_run_is_shown_as_it_is() {
        let dir = tempfile::tempdir().expect("tempdir");
        let log = dir.path().join("log.txt");
        let fill = |id: &str, text: &str| {
            std::fs::write(&log, text).expect("the log");
            let manifest =
                format!(r#"{{"version":1,"addr":"//a:t","failed_at":1,"fill_id":"{id}"}}"#);
            std::fs::write(dir.path().join("manifest.json"), manifest).expect("the manifest");
        };
        let tail = |fill_id: Option<&str>| {
            let mut record = hcore::events::FailureRecord::new(
                hplugin::diagnostic::Diagnostic::new(hplugin::diagnostic::Stage::Run, "boom"),
            );
            record.log = Some(LogRef {
                path: Some(log.display().to_string()),
                fill_id: fill_id.map(str::to_owned),
                ..LogRef::default()
            });
            let mut t = Tally::default();
            t.apply(&ev(
                10,
                BuildEventKind::ResultEnd {
                    failure: Some(Box::new(record)),
                    duplicate: false,
                    upstream_file: None,
                    path: Vec::new(),
                    left_behind: None,
                    cancelled: false,
                    timed_out: None,
                    addr: hcore::events::test_support::addr("//a:t"),
                    error: Some("boom".into()),
                    upstream_of: None,
                    exit_status: None,
                    exit_code: None,
                    log_tail: None,
                },
            ));
            let root = t.roots().first().expect("root recorded");
            root.tail(1024).map(Cow::into_owned)
        };

        fill("mine", "mine\n");
        assert_eq!(tail(None).as_deref(), Some("mine"));
        assert_eq!(tail(Some("mine")).as_deref(), Some("mine"));

        fill("newer", "newer\n");
        assert_eq!(tail(None).as_deref(), Some("newer"));
        assert_eq!(tail(Some("mine")), None);

        std::fs::remove_file(&log).expect("a cleared slot");
        assert_eq!(tail(None), None);
    }

    #[test]
    fn package_derivation() {
        assert_eq!(package_of("//services/api:test"), "//services/api");
        assert_eq!(package_of("//:root"), "//");
        // No colon at all — the whole thing is the package rather than a panic.
        assert_eq!(package_of("//services/api"), "//services/api");
    }

    #[test]
    fn elapsed_is_bounded_by_the_stream_once_closed() {
        let mut t = Tally::default();
        t.apply(&ev(
            1_000,
            BuildEventKind::RequestConfig {
                max_workers: 16,
                fail_fast: false,
                scratch_disabled: false,
                resources: Default::default(),
                units: Default::default(),
            },
        ));
        t.apply(&ev(
            5_000,
            BuildEventKind::ResultEnd {
                failure: None,
                duplicate: false,
                upstream_file: None,
                path: Vec::new(),
                left_behind: None,
                cancelled: false,
                timed_out: None,
                addr: hcore::events::test_support::addr("//a:x"),
                error: None,
                upstream_of: None,
                exit_status: None,
                exit_code: None,
                log_tail: None,
            },
        ));
        // Still running: elapsed tracks now.
        assert_eq!(t.elapsed_ms(9_000), 8_000);
        t.set_closed();
        // Closed: elapsed freezes at the last event, not at render time.
        assert_eq!(t.elapsed_ms(999_000), 4_000);
    }
}
