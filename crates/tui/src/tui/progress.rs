//! Client-side aggregator for the engine's build-progress event stream.
//!
//! [`BuildState`] folds [`BuildEvent`]s into running/completed/errored counts,
//! cache hit/miss statistics, and a list of targets that are currently executing.
//! It reads time only from the `at_unix_ms` that the engine stamps on each event,
//! never from a local clock at receipt. Elapsed times are then correct when
//! another process folds the events. Rendering callers pass their own `now_ms`
//! wall clock.

use std::collections::{BTreeMap, HashMap, HashSet};

use ratatui::style::{Color, Modifier, Style};
use ratatui::text::{Line, Span};

use crate::tui::app::{CIAppView, TUIAppView};
use crate::tui::session::{HolderNames, SessionId};
use hcore::capacity::Unit;
use hcore::events::{BuildEvent, BuildEventKind, CacheCounts};

#[cfg(test)]
mod approval_tests;
#[cfg(test)]
mod download_tests;
mod line;
mod spotlight;
#[cfg(test)]
pub(crate) mod test_events;

pub use spotlight::{HOLD_MS, Spot};

/// The most list rows `heph session show` prints.
pub const SNAPSHOT_ROWS: u16 = 15;

/// The dashboard's key hints once the build has ended and the dashboard
/// stays on screen: nothing is left to stop, and `q` leaves.
const FINISHED_DASHBOARD_HINTS: &str =
    "↑/↓ select · enter details · l log · tab/⇧tab list · / filter · m matched · q or esc leave";

/// The dashboard's key hints after an attached view's ended notice. The view
/// shows the end of the session on every screen, so `esc` goes back to the
/// line and only `q` (or Ctrl-C) leaves.
const ENDED_DASHBOARD_HINTS: &str =
    "q quit · ↑/↓ select · enter details · l log · tab/⇧tab list · / filter · m matched";

/// An attached viewer's dashboard keys, before ` · q detach`: no Esc, since
/// the viewer has no line to close to, and no stop, since it owns no build.
const ATTACHED_DASHBOARD_HINTS: &str =
    "↑/↓ select · enter details · l log · tab/⇧tab list · / filter · m matched";

/// The key hints after an attached view's ended notice on the line.
const ENDED_LINE_KEYS: &str = "q to quit · tab dashboard";

/// A target is considered "taking long" once its execute span exceeds this.
pub const LONG_RUNNING_THRESHOLD_MS: u64 = 5_000;

/// The width the elapsed clock is padded to from one minute on. Without the
/// padding, `59m59s` → `1h00m` loses a column and the counts beside it move.
/// Below a minute the clock has its natural width (2–3 chars), so a new run
/// starts compact.
const ELAPSED_MIN_WIDTH: usize = 6;

/// Compact elapsed time. It shows only the two coarsest units: `12s`, `1m05s`,
/// `1h05m`, `2d03h`. From one minute on it is padded to [`ELAPSED_MIN_WIDTH`],
/// so the field never gets narrower.
fn human_elapsed(ms: u64) -> String {
    let s = hcore::units::human_duration(std::time::Duration::from_millis(ms));
    if ms / 1000 < 60 {
        return s;
    }
    format!("{s:>ELAPSED_MIN_WIDTH$}")
}

/// Like [`human_elapsed`], but below a minute it shows milliseconds
/// (`12.345s`). The final report uses it: that text is printed once, so it
/// cannot flicker.
fn human_elapsed_ms(ms: u64) -> String {
    if ms / 1000 < 60 {
        return format!("{}.{:03}s", ms / 1000, ms % 1000);
    }
    human_elapsed(ms)
}

/// Which target set a count or a list covers. `Matched` counts only the
/// matched top-level targets; `All` counts every target the view has
/// observed, including transitive deps. The line and the final summary are
/// always `Matched`; the dashboard starts on `All`, and its `m` key toggles
/// it to `Matched` and back.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum CountScope {
    /// Counters scoped to the matched top-level target set.
    Matched,
    /// Counters across every target the view has seen (incl. transitive deps).
    All,
}

/// An operation of one target, as the client groups it for display. The engine
/// does not know it: the engine emits typed events (`ExecuteStart/End`,
/// `LocalCacheWriteStart/End`, …), and [`event_op_boundary`] maps them to this
/// timeline. To show a new span event in the breakdown, add a variant here and
/// an arm there.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Hash)]
pub(crate) enum Op {
    RemoteCacheRead,
    /// Warming a scratch directory: seeding a lineage from a fallback scope, or
    /// pulling a snapshot from the remote.
    ScratchPrepare,
    Execute,
    LocalCacheWrite,
    RemoteCacheWrite,
}

impl Op {
    /// The glyph shown before the op's elapsed time. It must be a **BMP,
    /// single-width** character, because a double-width glyph is clipped in a
    /// plain-text row. Remote ops use `↓`/`↑` (U+2193/2191), never the emoji
    /// `⬇`/`⬆`.
    pub(crate) fn icon(self) -> char {
        match self {
            Op::RemoteCacheRead => '↓',
            Op::ScratchPrepare => '↺',
            Op::Execute => '▶',
            Op::LocalCacheWrite => '⊕',
            Op::RemoteCacheWrite => '↑',
        }
    }

    /// The op's name in a [`crate::tui::session::SessionSnapshot`]. Part of the
    /// snapshot's JSON: renaming one is a format change.
    fn name(self) -> &'static str {
        match self {
            Op::RemoteCacheRead => "remote_cache_read",
            Op::ScratchPrepare => "scratch_prepare",
            Op::Execute => "execute",
            Op::LocalCacheWrite => "local_cache_write",
            Op::RemoteCacheWrite => "remote_cache_write",
        }
    }

    /// The op's place in the breakdown, from left to right: remote download →
    /// scratch warm → execute → local-cache write → remote upload. The engine
    /// runs them in this order, so a row reads as the target's own history.
    pub(crate) fn order(self) -> u8 {
        match self {
            Op::RemoteCacheRead => 0,
            Op::ScratchPrepare => 1,
            Op::Execute => 2,
            Op::LocalCacheWrite => 3,
            Op::RemoteCacheWrite => 4,
        }
    }

    /// Every op, indexed by [`Op::order`].
    pub(crate) const BY_ORDER: [Op; 5] = [
        Op::RemoteCacheRead,
        Op::ScratchPrepare,
        Op::Execute,
        Op::LocalCacheWrite,
        Op::RemoteCacheWrite,
    ];

    /// The dashboard's PHASE words for a target in this op.
    pub(crate) fn phase(self) -> &'static str {
        match self {
            Op::RemoteCacheRead => "download",
            Op::ScratchPrepare => "scratch",
            Op::Execute => "execute",
            Op::LocalCacheWrite => "cache write",
            Op::RemoteCacheWrite => "upload",
        }
    }
}

/// Which edge of an [`Op`] span an event represents.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub(crate) enum Boundary {
    Start,
    End,
}

/// The edge of an op's span that an engine event represents, if any. A new op
/// needs an arm here.
pub(crate) fn event_op_boundary(kind: &BuildEventKind) -> Option<(&str, Op, Boundary)> {
    match kind {
        BuildEventKind::ExecuteStart { addr, .. } => Some((addr, Op::Execute, Boundary::Start)),
        BuildEventKind::ExecuteEnd { addr, .. } => Some((addr, Op::Execute, Boundary::End)),
        BuildEventKind::LocalCacheWriteStart { addr } => {
            Some((addr, Op::LocalCacheWrite, Boundary::Start))
        }
        BuildEventKind::LocalCacheWriteEnd { addr, .. } => {
            Some((addr, Op::LocalCacheWrite, Boundary::End))
        }
        BuildEventKind::RemoteCacheWriteStart { addr } => {
            Some((addr, Op::RemoteCacheWrite, Boundary::Start))
        }
        BuildEventKind::RemoteCacheWriteEnd { addr, .. } => {
            Some((addr, Op::RemoteCacheWrite, Boundary::End))
        }
        BuildEventKind::ScratchPrepareStart { addr, .. } => {
            Some((addr, Op::ScratchPrepare, Boundary::Start))
        }
        BuildEventKind::ScratchPrepareEnd { addr, .. } => {
            Some((addr, Op::ScratchPrepare, Boundary::End))
        }
        BuildEventKind::RemoteCacheReadStart { addr } => {
            Some((addr, Op::RemoteCacheRead, Boundary::Start))
        }
        BuildEventKind::RemoteCacheReadEnd { addr, .. } => {
            Some((addr, Op::RemoteCacheRead, Boundary::End))
        }
        _ => None,
    }
}

/// Folds the engine's build-progress event stream into renderable state.
#[derive(Debug, Default)]
///
/// The state of each target, its op times and its matched and cached bits are
/// in the fixed-size records of [`Self::dash`], named by an interned id. What
/// this struct keys by address is bounded by what is waiting or running right
/// now (the wait maps, the spotlight's orderings), or by the
/// caches a build declares.
pub struct BuildState {
    /// Targets that had started and whose `ResultEnd` has no error. `errored`
    /// and `cancelled` count the other two outcomes. The model's in-flight bit
    /// makes each target count once.
    completed: usize,
    errored: usize,
    /// Targets a stop ended (`ResultEnd.cancelled`): not `errored`, not
    /// `completed`.
    cancelled: usize,
    /// Targets whose driver actually ran to success (`ExecuteEnd` with no error).
    /// Distinct from `completed`, which includes cache hits that never executed.
    executed: usize,
    /// Per-target cache accounting, folded from `CacheOutcome` and
    /// `CacheHitRebuilt`. The GHA report and telemetry use the same fold, so
    /// the summary line agrees with them. The tier events are not counted.
    cache: CacheCounts,
    /// Targets whose local entry was stale and rebuilt, in arrival order:
    /// the `CacheOutcome` reason, and whether the rebuild changed the output
    /// (`StaleOutputChanged`). The run summary names them (see
    /// [`Self::stale_lines`]). Only the first [`STALE_LINES_MAX`] are kept:
    /// a garbage collection of the Nix store can make every target stale.
    stale: Vec<StaleEntry>,
    /// The stale entries past [`STALE_LINES_MAX`], counted, and what the
    /// summary says of the first of them.
    stale_omitted: StaleOmitted,
    /// Families the selection skipped, unbuilt (`FamiliesSkipped`): the
    /// summary's `N families skipped`, absent at 0.
    families_skipped: usize,
    /// Each remote cache that names a credential and was turned off or skipped
    /// lookups (`RemoteCacheDisabled`, `RemoteCacheSkips`), by cache name.
    /// [`Self::cache_credential_lines`] names them.
    cache_credentials: BTreeMap<String, CacheCredentialNote>,
    /// The earliest event timestamp seen. The header's elapsed clock starts
    /// there. `None` until an event arrives.
    started_at_ms: Option<u64>,
    /// The latest event timestamp seen. It tells a session viewer how long the
    /// run has been quiet. `None` until an event arrives.
    last_event_ms: Option<u64>,
    /// Addrs blocked on the result lock past the notice threshold, mapped to
    /// what is known of the holder and when the wait was announced. Added on
    /// `ResultLockWaitStart`, removed on `ResultLockWaitEnd`.
    lock_waits: HashMap<String, (LockHolder, u64)>,
    /// Addrs waiting for a remote cache's credential before their lookup,
    /// mapped to the credential and when the wait started. Added on
    /// `RemoteCacheCredentialWaitStart`, removed on its `End`.
    credential_waits: HashMap<String, (String, u64)>,
    /// The session behind each holder pid a wait named, resolved once per pid
    /// when its wait starts and only read when rendering. Given no root (the
    /// default: a test, the recorder's own fold), it names none.
    holders: HolderNames,
    /// Consumers blocked on a scratch slot, keyed by the *consumer* addr so a
    /// wait can be removed when its own `ScratchLockWaitEnd` arrives.
    ///
    /// [`scratch_wait_lines`] draws one row per scratch declaration, not one
    /// per consumer. Hundreds of targets can wait for one `exclusive` cache,
    /// and as many identical rows would flood the terminal.
    ///
    /// [`scratch_wait_lines`]: BuildState::scratch_wait_lines
    scratch_waits: HashMap<String, ScratchWait>,
    /// Finished scratch waits, aggregated per cache as `(waiters, total ms)`.
    ///
    /// The summary reports the total, and every wait has ended by then. One
    /// target blocked for two seconds does not matter, but 47 targets blocked
    /// for three minutes in total explain a slow build.
    scratch_wait_totals: HashMap<String, (u64, u64)>,
    /// Every pool's unit as `RequestConfig` announced it, for the text of a
    /// clamp and of an admission wait. What a pool holds comes from its own
    /// report (`PoolUsage`, in [`Self::dash`]), never from a sum of
    /// reservations.
    units: BTreeMap<String, Unit>,
    /// Targets whose admission has waited past the notice threshold, by
    /// addr. Added on `AdmissionWaitStart`, removed on `AdmissionWaitEnd`.
    admission_waits: HashMap<String, AdmissionWait>,
    /// The line's spotlight: the waits and runs ordered by start, the root
    /// failure it shows, and how long it holds that. See [`spotlight`].
    spot: spotlight::SpotIndex,
    /// The root failures: those with no `upstream_of`. The rest of `errored`
    /// failed because of a dependency, and the finished line counts them
    /// apart.
    root_failed: usize,
    /// Targets whose row a non-announcing `ResultEnd` closed before the
    /// announcing one arrived. The announcing one counts the root. Bounded by
    /// the roots, and only filled when a scope loses a culprit's claim.
    root_pending: HashSet<hcore::events::Addr>,
    /// Removes the path of heph's home from every error text this state keeps.
    redact: crate::tui::text::Redact,
    /// The dashboard's fold: one record per target in per-state buckets,
    /// and each bounded pool's latest `PoolUsage`. All counts and gauges of
    /// the line and of the box come from it.
    dash: crate::tui::dashboard::Model,
}

/// One target whose local entry was stale, for the run summary.
#[derive(Debug, Clone)]
struct StaleEntry {
    addr: String,
    reason: String,
    output_changed: bool,
}

/// What the run reported about one credentialed remote cache.
#[derive(Debug, Clone, Default)]
struct CacheCredentialNote {
    credential: String,
    /// The latest turn-off: its phase, reason and sign-in argv.
    disabled: Option<(hcore::events::CacheDisablePhase, String, Vec<String>)>,
    /// The latest skip counts by reason (each report is a running total).
    skips: BTreeMap<String, u64>,
}

/// The stale entries past [`STALE_LINES_MAX`]: how many, and the first one,
/// as the summary's last line names it.
#[derive(Debug, Clone, Default)]
struct StaleOmitted {
    count: usize,
    first: Option<String>,
}

/// The most stale entries the run summary names one by one; the rest are
/// counted.
const STALE_LINES_MAX: usize = 10;

/// A root failure's reason, as the line's spotlight and the dashboard's
/// PHASE column show it: `exit 101`, `timed out 10m`, or the error's first
/// line, cleaned and redacted.
pub(crate) fn failure_reason(
    error: &str,
    exit_status: Option<&str>,
    timed_out: Option<&hcore::events::TimedOutData>,
    redact: &crate::tui::text::Redact,
) -> String {
    spotlight::RootFailure::reason(error, exit_status, timed_out, redact)
}

/// How a finished run ended: the final line's mark and the dashboard title
/// row's verdict both say this.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
enum Outcome {
    Done,
    Failed,
    /// A user stop, whatever finished before it.
    Stopped,
    /// An attached session whose process went away without recording its
    /// end. Nothing says how it went, so it is never shown as a success.
    Lost,
}

/// The finished line's split of the failed count, from
/// [`BuildState::failure_split`]: ` (1 root, 2 because of it)`, ` (2 roots)`;
/// empty when nothing failed.
fn failure_split_text((roots, took_down): (usize, usize)) -> String {
    let named = match roots {
        0 => None,
        1 => Some("1 root".to_owned()),
        n => Some(format!("{n} roots")),
    };
    let blame = match roots {
        0 => "a dependency",
        1 => "it",
        _ => "them",
    };
    match (named, took_down) {
        (None, 0) => String::new(),
        (Some(named), 0) => format!(" ({named})"),
        (Some(named), n) => format!(" ({named}, {n} because of {blame})"),
        (None, n) => format!(" ({n} because of {blame})"),
    }
}

/// One target's announced admission wait.
#[derive(Debug, Clone)]
struct AdmissionWait {
    pool: String,
    need: u64,
    free: u64,
    ahead: u64,
    removals_pending: Option<u64>,
    /// The need of the oldest waiter, when this one is held back for it.
    yielding_to: Option<hcore::events::YieldingToData>,
    since_ms: u64,
}

/// One consumer's blocked wait on a scratch slot.
#[derive(Debug, Clone)]
struct ScratchWait {
    /// The scratch declaration's addr. The rendered row names it, not the
    /// waiting target, because the cache is what the user would change.
    scratch: String,
    /// A process holding the slot, when one could be named.
    holder_pid: Option<u32>,
    /// When this consumer started waiting, for the row's elapsed clock.
    since_ms: u64,
}

/// The header's count fields for one frame, as rendered strings.
///
/// The header and the plain-text summary both get them from
/// [`BuildState::counts`], so the two agree. The done count is apart from its
/// denominator because the header binds each to a different view tab;
/// [`Counts::done_segment`] joins them for the summary.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct Counts {
    /// The finished count, bound to the [`ViewMode::Done`] tab.
    pub done: String,
    /// The denominator, bound to the [`ViewMode::Matched`] tab. It starts with
    /// `~` while the matcher is still streaming. `None` before any `Matched`
    /// event: the segment then reads `{done} done`, and `done` is the executed
    /// count, not a matched count.
    pub total: Option<String>,
    /// Cache hits in scope, e.g. `"3 cached"`.
    pub cached: String,
    /// Targets held at admission right now, e.g. `"2 waiting"`. The final
    /// summary leaves it out, because a finished run has nothing waiting.
    pub waiting: String,
    /// Failures, e.g. `"0 failed"`.
    pub failed: String,
}

/// What a full screen's title row says, owned: [`Self::title`] lends it to
/// the header.
#[derive(Debug)]
struct TitleParts {
    command: String,
    session: Option<String>,
    clock: String,
    done: usize,
    /// The total and whether it is provisional; see [`BuildState::total_of`].
    total: Option<(usize, bool)>,
    standing: Option<&'static str>,
    verdict: Option<crate::tui::dashboard::Verdict>,
}

impl TitleParts {
    /// The title. It borrows every part, the verdict included, so nothing is
    /// copied and a second call gives the same title.
    fn title(&self) -> crate::tui::dashboard::Title<'_> {
        crate::tui::dashboard::Title {
            command: &self.command,
            session: self.session.as_deref(),
            clock: &self.clock,
            done: self.done,
            total: self.total.map(|(n, _)| n),
            provisional: self.total.is_some_and(|(_, p)| p),
            standing: self.standing,
            verdict: self.verdict.as_ref(),
        }
    }
}

impl Counts {
    /// The done segment as one string: `"{done} / {total} done"`, or
    /// `"{done} done"` when there is no denominator.
    pub fn done_segment(&self) -> String {
        match &self.total {
            Some(total) => format!("{} / {total} done", self.done),
            None => format!("{} done", self.done),
        }
    }
}

impl BuildState {
    pub fn new() -> Self {
        Self::default()
    }

    /// Redact `redact`'s paths from every error text kept from here on.
    pub fn set_redact(&mut self, redact: crate::tui::text::Redact) {
        self.redact = redact;
    }

    /// `(roots, took down)`: the failures that are their own, and those
    /// that failed only because a dependency did.
    pub fn failure_split(&self) -> (usize, usize) {
        (
            self.root_failed,
            self.errored.saturating_sub(self.root_failed),
        )
    }

    /// Something failed, or a stop ended a target: the finished line's `✗`.
    pub fn unsuccessful(&self) -> bool {
        self.errored > 0 || self.cancelled > 0
    }

    /// How to name the session behind a lock holder's pid. See
    /// [`HolderNames`].
    pub fn name_lock_holders(&mut self, names: HolderNames) {
        self.holders = names;
    }

    /// A lock holder as a notice names it: `session <id> (pid N)`, or `pid N`
    /// when no live session is recorded for it. It reads what the backend's
    /// receiver resolved before the fold and does no IO, so every frame can
    /// call it.
    fn holder(&self, pid: u32) -> String {
        holder_text(pid, self.holders.get(pid))
    }

    /// Fold a single event. Reads `ev.at_unix_ms` + `ev.kind`; no local clock.
    ///
    /// One addr can fire twice, with different `OutputMatcher`s, and counts
    /// once: `ResultStart` inserts only if absent, and a second `ResultEnd`
    /// does nothing. The exception is a culprit's: a failing, non-duplicate end
    /// on a row that ended ok reopens it as failed.
    pub fn apply(&mut self, ev: &BuildEvent) {
        self.started_at_ms = Some(match self.started_at_ms {
            Some(t) => t.min(ev.at_unix_ms),
            None => ev.at_unix_ms,
        });
        self.last_event_ms = Some(
            self.last_event_ms
                .map_or(ev.at_unix_ms, |t| t.max(ev.at_unix_ms)),
        );
        // The model holds the op timeline. This state keeps only the
        // spotlight's run order, which follows the record's open op across the
        // fold. A `ResultEnd` closes the op too.
        // A failure's end carries a typed address. The rows are keyed by the
        // string its `ResultStart` carried, which is the same canonical form.
        let end_key = match &ev.kind {
            BuildEventKind::ResultEnd { addr, .. } => Some(addr.format()),
            BuildEventKind::FileFailed { entry, .. } => Some(entry.format()),
            _ => None,
        };
        let op_addr = match &ev.kind {
            BuildEventKind::ResultEnd { .. } => end_key.as_deref(),
            kind => event_op_boundary(kind).map(|(addr, ..)| addr),
        };
        let open_before = op_addr.and_then(|addr| self.dash.open_since(addr));
        // Counted once per started target: the model clears the bit below.
        let was_in_flight = match (&ev.kind, &end_key) {
            (BuildEventKind::ResultEnd { .. }, Some(key)) => self.dash.in_flight(key),
            _ => false,
        };
        // A culprit can be blamed after its own scope ended ok. The model then
        // reopens the row as failed, and the counts move it from done to
        // errored. `Some(true)` when the ok end was counted done.
        let reopened = match (&ev.kind, &end_key) {
            (
                BuildEventKind::ResultEnd {
                    error: Some(_),
                    duplicate: false,
                    cancelled: false,
                    ..
                },
                Some(key),
            ) => self.dash.ok_end(key),
            _ => None,
        };
        self.dash.apply(ev, &self.redact);
        if let Some(addr) = op_addr {
            let open_after = self.dash.open_since(addr);
            if open_before != open_after {
                if let Some(at) = open_before {
                    self.spot.running.remove(&(at, addr.to_owned()));
                }
                if let Some(at) = open_after {
                    self.spot.running.insert((at, addr.to_owned()));
                }
            }
        }
        match &ev.kind {
            BuildEventKind::RequestConfig {
                resources, units, ..
            } => {
                for pool in resources.keys() {
                    self.units
                        .insert(pool.clone(), hcore::events::unit_of(units, pool));
                }
            }
            // Folded by `dash`: the matched bit and the in-flight bit.
            BuildEventKind::Matched { .. } | BuildEventKind::ResultStart { .. } => {}
            BuildEventKind::ResultEnd {
                addr,
                error,
                upstream_of,
                upstream_file,
                exit_status,
                timed_out,
                cancelled,
                duplicate,
                ..
            } => {
                let key = end_key.as_deref().unwrap_or_default();
                // A root failure, one that no dependency caused, takes the
                // spotlight until a newer one does. Three ends never take it:
                // a failure that a dependency caused, a stop (Ctrl-C is not a
                // failure to explain), and an end that lost the culprit's
                // claim, because another end announces that failure.
                if let Some(err) = error
                    && upstream_of.is_none()
                    && !cancelled
                    && !duplicate
                    && self
                        .spot
                        .root_failure
                        .as_ref()
                        .is_none_or(|f| f.is_replaced_by(ev.at_unix_ms, key))
                {
                    self.spot.root_failure = Some(spotlight::RootFailure {
                        at_ms: ev.at_unix_ms,
                        addr: key.to_owned(),
                        reason: spotlight::RootFailure::reason(
                            err,
                            exit_status.as_deref(),
                            timed_out.as_ref(),
                            &self.redact,
                        ),
                    });
                }
                if was_in_flight {
                    if error.is_some() && *cancelled {
                        // Stopped, not failed: it is not in `completed` or
                        // `errored`, and not a row of the Failed tab. A
                        // duplicate stopped nothing: the run may have ended
                        // well.
                        if !duplicate {
                            self.cancelled += 1;
                        }
                    } else if error.is_some() {
                        self.errored += 1;
                        if upstream_of.is_none() {
                            if *duplicate {
                                // This end lost the culprit's claim but closed
                                // the row. The announcing end, still to come,
                                // counts the root. A target in a broken file
                                // has no announcing end: the file's
                                // `FileFailed` counted the root.
                                if upstream_file.is_none() {
                                    self.root_pending.insert(addr.clone());
                                }
                            } else {
                                self.root_failed += 1;
                            }
                        }
                    } else {
                        self.completed += 1;
                    }
                } else if let Some(counted_done) = reopened {
                    if counted_done {
                        self.completed = self.completed.saturating_sub(1);
                    }
                    self.errored += 1;
                    if upstream_of.is_none() {
                        self.root_failed += 1;
                    }
                } else if error.is_some()
                    && upstream_of.is_none()
                    && !cancelled
                    && !duplicate
                    && self.root_pending.remove(addr)
                {
                    self.root_failed += 1;
                }
            }
            // A source file that did not evaluate: one failure and one root,
            // on the row of the address that led into it (folded by `dash`).
            BuildEventKind::FileFailed { error, .. } => {
                let key = end_key.as_deref().unwrap_or_default();
                self.errored += 1;
                self.root_failed += 1;
                if self
                    .spot
                    .root_failure
                    .as_ref()
                    .is_none_or(|f| f.is_replaced_by(ev.at_unix_ms, key))
                {
                    self.spot.root_failure = Some(spotlight::RootFailure {
                        at_ms: ev.at_unix_ms,
                        addr: key.to_owned(),
                        reason: spotlight::RootFailure::reason(error, None, None, &self.redact),
                    });
                }
            }
            // The op timeline (folded above) tracks the duration of the execute.
            // These arms only count `executed`, on a successful end. The
            // `CacheHitRebuilt` of a hit that rebuilds retracts the hit.
            BuildEventKind::ExecuteStart { addr, .. } => {
                // A target that runs is not waiting. The engine sends
                // `AdmissionWaitEnd` first. If that event is lost, this line
                // removes the row from the Waiting tab.
                self.end_admission_wait(addr);
            }
            BuildEventKind::ExecuteEnd { error, .. } => {
                if error.is_none() {
                    self.executed += 1;
                }
            }
            BuildEventKind::AdmissionWaitStart {
                addr,
                pool,
                need,
                free,
                ahead,
                removals_pending,
                yielding_to,
            } => {
                // A repeated Start replaces the wait, so it counts once.
                self.end_admission_wait(addr);
                self.admission_waits.insert(
                    addr.clone(),
                    AdmissionWait {
                        pool: pool.clone(),
                        need: *need,
                        free: *free,
                        ahead: *ahead,
                        removals_pending: *removals_pending,
                        yielding_to: yielding_to.clone(),
                        since_ms: ev.at_unix_ms,
                    },
                );
            }
            BuildEventKind::AdmissionWaitEnd { addr } => {
                self.end_admission_wait(addr);
            }
            // Tier events are per tier, not per target, so they are not counted
            // here: a remote hit is a local miss first. See `hcore::events`.
            BuildEventKind::LocalCacheHit { .. }
            | BuildEventKind::LocalCacheMiss { .. }
            | BuildEventKind::RemoteCacheHit { .. }
            | BuildEventKind::RemoteCacheMiss { .. }
            | BuildEventKind::RemoteCacheSkipped { .. } => {}
            BuildEventKind::RemoteCacheCredentialWaitStart { addr, credential } => {
                // A repeated Start replaces the wait, so it counts once.
                self.end_credential_wait(addr);
                self.credential_waits
                    .insert(addr.clone(), (credential.clone(), ev.at_unix_ms));
                let key = (ev.at_unix_ms, addr.clone());
                self.spot.credential.insert(key.clone());
                self.spot
                    .by_credential
                    .entry(credential.clone())
                    .or_default()
                    .insert(key);
            }
            BuildEventKind::RemoteCacheCredentialWaitEnd { addr, .. } => {
                self.end_credential_wait(addr);
            }
            // The per-target hit bit is the model's; a retracted hit clears it.
            BuildEventKind::CacheOutcome {
                addr,
                reason,
                stale_host_path,
                ..
            } => {
                self.cache.apply(&ev.kind);
                if let Some(reason) = reason {
                    if self.stale.len() < STALE_LINES_MAX {
                        self.stale.push(StaleEntry {
                            addr: addr.clone(),
                            reason: self.redact.apply(reason).into_owned(),
                            output_changed: false,
                        });
                    } else {
                        let omitted = &mut self.stale_omitted;
                        omitted.count += 1;
                        if omitted.first.is_none() {
                            // An older host does not send the path. The line
                            // then names only the target.
                            omitted.first = Some(match stale_host_path {
                                Some(path) => {
                                    format!("{addr}, host path {}", self.redact.apply(path))
                                }
                                None => addr.clone(),
                            });
                        }
                    }
                }
            }
            BuildEventKind::CacheHitRebuilt { .. } => {
                // This build may not know the `was` of a rebuild that a newer
                // heph recorded. Such a rebuild changes no count.
                if CacheCounts::delta(&ev.kind).is_some() {
                    self.cache.apply(&ev.kind);
                }
            }
            BuildEventKind::StaleOutputChanged { addr } => {
                if let Some(s) = self.stale.iter_mut().rev().find(|s| s.addr == *addr) {
                    s.output_changed = true;
                }
            }
            BuildEventKind::ResultLockWaitStart {
                addr,
                holder_pid,
                in_use_by_readers,
            } => {
                if let Some((_, since)) = self.lock_waits.insert(
                    addr.clone(),
                    (
                        LockHolder::of(*holder_pid, *in_use_by_readers),
                        ev.at_unix_ms,
                    ),
                ) {
                    self.spot.lock.remove(&(since, addr.clone()));
                }
                self.spot.lock.insert((ev.at_unix_ms, addr.clone()));
            }
            BuildEventKind::ResultLockWaitEnd { addr } => {
                if let Some((_, since)) = self.lock_waits.remove(addr) {
                    self.spot.lock.remove(&(since, addr.clone()));
                }
            }
            BuildEventKind::ScratchLockWaitStart {
                addr,
                scratch,
                holder_pid,
                ..
            } => {
                if let Some(prev) = self.scratch_waits.insert(
                    addr.clone(),
                    ScratchWait {
                        scratch: scratch.clone(),
                        holder_pid: *holder_pid,
                        since_ms: ev.at_unix_ms,
                    },
                ) {
                    self.unindex_scratch_wait(addr, &prev);
                }
                self.spot.scratch.insert((ev.at_unix_ms, addr.clone()));
                self.spot
                    .by_cache
                    .entry(scratch.clone())
                    .or_default()
                    .insert((ev.at_unix_ms, addr.clone()));
            }
            // The prepare span is folded into the op timeline above, and the CI
            // view reports its outcome. It is not counted here: a seeded or
            // pulled scratch cache is not a cache *hit*, and counting it as one
            // would overstate reuse.
            BuildEventKind::ScratchPrepareStart { .. }
            | BuildEventKind::ScratchPrepareEnd { .. } => {}
            BuildEventKind::ScratchLockWaitEnd { addr, .. } => {
                if let Some(w) = self.scratch_waits.remove(addr) {
                    self.unindex_scratch_wait(addr, &w);
                    let e = self.scratch_wait_totals.entry(w.scratch).or_insert((0, 0));
                    e.0 += 1;
                    e.1 += ev.at_unix_ms.saturating_sub(w.since_ms);
                }
            }
            // Folded by `dash`, in its `downloads`. `download_note` writes the
            // CI view's lines.
            BuildEventKind::PluginAssetDownloadStart { .. }
            | BuildEventKind::PluginAssetDownloadProgress { .. }
            | BuildEventKind::PluginAssetDownloadRetry { .. }
            | BuildEventKind::PluginAssetDownloadEnd { .. }
            | BuildEventKind::PluginAssetWaitStart { .. }
            | BuildEventKind::PluginAssetWaitEnd { .. } => {}
            // Cache reads and writes are not counted. The op timeline above
            // folds their spans.
            BuildEventKind::RemoteCacheReadStart { .. }
            | BuildEventKind::RemoteCacheReadEnd { .. }
            | BuildEventKind::RemoteCacheWriteStart { .. }
            | BuildEventKind::RemoteCacheWriteEnd { .. }
            | BuildEventKind::LocalCacheWriteStart { .. }
            | BuildEventKind::LocalCacheWriteEnd { .. } => {}
            // `GcHeader` tracks GC progress, not the build counters. The top of
            // `apply` still sets the start time, so the clock works during a gc
            // sweep.
            BuildEventKind::GcTargetSwept { .. }
            | BuildEventKind::GcFailureLogsSwept { .. }
            | BuildEventKind::GcReplacedBlobsSwept { .. }
            | BuildEventKind::GcCacheDb { .. } => {}
            // Emitted once at the end, after the live view; the command prints
            // its own "incomplete selection" block.
            BuildEventKind::SelectionIncomplete { .. } => {}
            // Emitted once at the end; the summary says how many.
            BuildEventKind::FamiliesSkipped { count } => {
                self.families_skipped = self.families_skipped.saturating_add(*count);
            }
            // Codegen index diagnostics are log lines, not build counters.
            BuildEventKind::CodegenExcluded { .. } | BuildEventKind::CodegenImported { .. } => {}
            // The command prints what the invocation bound once the TUI has
            // closed; it is not a build counter.
            BuildEventKind::InvocationStart { .. } => {}
            // The end-of-run summary names these caches.
            BuildEventKind::RemoteCacheDisabled {
                cache,
                credential,
                phase,
                reason,
                remedy,
            } => {
                let note = self.cache_credentials.entry(cache.clone()).or_default();
                note.credential.clone_from(credential);
                note.disabled = Some((*phase, reason.clone(), remedy.clone()));
            }
            BuildEventKind::RemoteCacheSkips {
                cache,
                credential,
                skips,
            } => {
                let note = self.cache_credentials.entry(cache.clone()).or_default();
                note.credential.clone_from(credential);
                note.skips.clone_from(skips);
            }
            // A step of a credential refresh before expiry. Its failures reach
            // the user as `warn!` lines and in the target's failure report.
            BuildEventKind::CredentialRefresh(_) => {}
            // Folded by `dash`: the gauges are the pool's own report.
            BuildEventKind::PoolUsage { .. } => {}
            // The groups of an Outputs tab, which nothing draws.
            BuildEventKind::ResultOutputs { .. } => {}
            // An event kind that a newer heph sent. It is skipped, not fatal:
            // see `BuildEventKind::Unknown`.
            BuildEventKind::Unknown => {}
        }
        self.fold_spotlight(ev.at_unix_ms);
    }

    /// Number of matched top-level targets seen so far (provisional until the
    /// matcher fully resolves). `None` if no `Matched` event has arrived.
    pub fn matched_total(&self) -> Option<usize> {
        self.dash.matched_total()
    }

    /// The selection matched `addr`: a target the user asked for, not one
    /// of their dependencies.
    pub fn is_matched(&self, addr: &str) -> bool {
        self.dash
            .id(addr)
            .and_then(|id| self.dash.record(id))
            .is_some_and(|r| r.matched())
    }

    /// Matched-target progress as `(done, total, complete)`: how many matched
    /// top-level targets have finished, the total matched so far, and whether the
    /// matcher fully resolved (`false` ⇒ the total is provisional). `None` until
    /// a `Matched` event arrives (e.g. a single-target `result_addr` entry).
    ///
    /// `O(1)`: bucket lengths in the model.
    pub fn matched_progress(&self) -> Option<(usize, usize, bool)> {
        if !self.dash.matched_seen() {
            return None;
        }
        let tabs = self.dash.counts(CountScope::Matched);
        Some((tabs.ended(), tabs.all(), self.dash.matched_complete()))
    }

    /// The count fields for one frame, see [`Counts`]. `O(1)`: every field
    /// is a bucket length in the dashboard's fold, which also gives the counts
    /// of the line, the box and the tabs.
    ///
    /// Done is Done + Cached (a failure is not done). The total is every
    /// target in scope, `~`-prefixed while the matcher streams. Before any
    /// `Matched` event the matched scope has no total: `{done} done`.
    pub fn counts(&self, scope: CountScope) -> Counts {
        let tabs = self.dash.counts(scope);
        let total = self
            .total_of(&tabs, scope)
            .map(|(n, provisional)| line::total(n, provisional).to_string());
        Counts {
            done: tabs.finished_ok().to_string(),
            total,
            cached: format!("{} cached", tabs.cached),
            waiting: format!("{} waiting", tabs.blocked),
            failed: format!("{} failed", tabs.failed_total()),
        }
    }

    /// The number of targets in `scope`, from the tabs' counts, and whether it
    /// is provisional (`~`, the matcher still streams). The total of
    /// [`CountScope::All`] is never provisional: it counts the targets
    /// observed so far and has no final set to wait for. Before any `Matched`
    /// event the matched scope has no total.
    pub fn total_of(
        &self,
        tabs: &crate::tui::dashboard::TabCounts,
        scope: CountScope,
    ) -> Option<(usize, bool)> {
        match scope {
            CountScope::All => Some((tabs.all(), false)),
            CountScope::Matched if self.dash.matched_seen() => {
                Some((tabs.all(), !self.dash.matched_complete()))
            }
            CountScope::Matched => None,
        }
    }

    /// The count fields `(done, cached, failed)` as plain text, without
    /// separators, for the final summary. The live header takes [`Counts`]
    /// instead, so it can split the done segment into per-view tabs.
    pub fn count_fields(&self, scope: CountScope) -> (String, String, String) {
        let counts = self.counts(scope);
        (counts.done_segment(), counts.cached, counts.failed)
    }

    /// The final summary's count segment: `D / ~N done · C cached · F
    /// failed`. The failures are split into the roots and those that failed
    /// because of one (`3 failed (1 root, 2 because of it)`). The caller puts
    /// the elapsed time before it.
    pub fn counts_segment(&self, scope: CountScope) -> String {
        let (done, cached, failed) = self.count_fields(scope);
        // Split in the same scope as the count it splits.
        let tabs = self.dash.counts(scope);
        let split = failure_split_text((tabs.failed, tabs.dep_failed));
        match self.families_skipped_text() {
            Some(families) => format!("{done} · {cached} · {failed}{split} · {families}"),
            None => format!("{done} · {cached} · {failed}{split}"),
        }
    }

    /// `N families skipped` (`1 family skipped`), the summary's count of the
    /// families a selection skipped unbuilt; `None` when it skipped none.
    pub fn families_skipped_text(&self) -> Option<String> {
        match self.families_skipped {
            0 => None,
            1 => Some("1 family skipped".to_owned()),
            n => Some(format!("{n} families skipped")),
        }
    }

    /// Drop `addr`'s announced admission wait, if any.
    fn end_admission_wait(&mut self, addr: &str) {
        self.admission_waits.remove(addr);
    }

    /// Drop `addr`'s wait for a cache credential, if any, and take it out of
    /// the spotlight's order. The last waiter of a credential also removes the
    /// credential's group.
    fn end_credential_wait(&mut self, addr: &str) {
        let Some((credential, since)) = self.credential_waits.remove(addr) else {
            return;
        };
        let key = (since, addr.to_owned());
        self.spot.credential.remove(&key);
        if let Some(group) = self.spot.by_credential.get_mut(&credential) {
            group.remove(&key);
            if group.is_empty() {
                self.spot.by_credential.remove(&credential);
            }
        }
    }

    /// Take a scratch wait that ended or was replaced out of the spotlight's
    /// order. The last waiter of a cache also removes the cache's group.
    fn unindex_scratch_wait(&mut self, addr: &str, w: &ScratchWait) {
        let key = (w.since_ms, addr.to_owned());
        self.spot.scratch.remove(&key);
        if let Some(group) = self.spot.by_cache.get_mut(&w.scratch) {
            group.remove(&key);
            if group.is_empty() {
                self.spot.by_cache.remove(&w.scratch);
            }
        }
    }

    /// Pool `pool`'s unit: as announced, else its default.
    fn unit_of(&self, pool: &str) -> Unit {
        self.units
            .get(pool)
            .copied()
            .unwrap_or_else(|| Unit::default_for(pool))
    }

    /// The dashboard's fold: records, buckets and gauges.
    pub fn dashboard(&self) -> &crate::tui::dashboard::Model {
        &self.dash
    }

    /// Milliseconds since the first observed event, given the caller's wall
    /// clock. `0` before any event has been seen.
    pub fn elapsed_ms(&self, now_ms: u64) -> u64 {
        self.started_at_ms
            .map(|start| now_ms.saturating_sub(start))
            .unwrap_or(0)
    }

    /// Whether any build activity was observed. Without this check, a command
    /// that emits no build events (inspect/query) prints an all-zero summary.
    pub fn has_activity(&self) -> bool {
        self.dash.matched_seen()
            || self.completed > 0
            || self.errored > 0
            || self.cancelled > 0
            || self.dash.in_flight_count() > 0
            || self.cache.consulted() > 0
            // A selection of only families still reports the skip.
            || self.families_skipped > 0
    }

    /// One-line summary. Prefixed with matched progress once a `Matched` event
    /// has arrived: `matched D / N` (or `D / ~N` while the matcher is still
    /// streaming), then `done M, err K, running R, cache H hit / M miss`.
    pub fn summary(&self) -> String {
        // Per target: a remote hit is a hit, a full miss one miss.
        let hits = self.cache.hits();
        let misses = self.cache.misses();
        let matched = match self.matched_progress() {
            // `~` marks a provisional total while the matcher is still streaming.
            Some((done, total, complete)) => {
                let tilde = if complete { "" } else { "~" };
                format!("matched {done} / {tilde}{total}, ")
            }
            None => String::new(),
        };
        let families = self
            .families_skipped_text()
            .map(|f| format!(", {f}"))
            .unwrap_or_default();
        format!(
            "{matched}done {}, err {}, running {}, cache {} hit / {} miss{families}",
            self.completed,
            self.errored,
            self.dash.in_flight_count(),
            hits,
            misses,
        )
    }

    /// The run summary's lines for stale entries: one per target whose local
    /// entry was rebuilt because it was stale. A line gives the engine's
    /// reason, and says whether the rebuild changed the output (the dependents
    /// then rebuilt too). At most [`STALE_LINES_MAX`], then a count of the
    /// rest. Empty for nearly every run.
    pub fn stale_lines(&self) -> Vec<String> {
        let mut lines: Vec<String> = self
            .stale
            .iter()
            .map(|s| {
                let changed = if s.output_changed {
                    "; its output changed, so its dependents rebuilt too"
                } else {
                    ""
                };
                format!("{}: cache miss, {}{changed}", s.addr, s.reason)
            })
            .collect();
        let StaleOmitted { count, first } = &self.stale_omitted;
        if let Some(first) = first {
            lines.push(format!(
                "… and {count} more stale cache entries rebuilt, the first {first}"
            ));
        }
        lines
    }

    /// One line per remote cache that names a credential and was turned off
    /// or skipped lookups this run, by cache name: `remote cache
    /// "shared" off: credential //auth:cache could not be acquired (…) ·
    /// sign in: heph auth login //auth:cache · 12 lookups skipped (closure 3,
    /// disabled 9)`. Empty when every such cache served.
    pub fn cache_credential_lines(&self) -> Vec<String> {
        self.cache_credentials
            .iter()
            .map(|(cache, note)| {
                let mut line = match &note.disabled {
                    Some((phase, reason, remedy)) => {
                        let mut s = format!(
                            "remote cache {cache:?} off: credential {} {reason}",
                            note.credential
                        );
                        if phase.sign_in_helps() && !remedy.is_empty() {
                            s.push_str(" · sign in: ");
                            s.push_str(&remedy.join(" "));
                        }
                        s
                    }
                    None => format!("remote cache {cache:?} (credential {})", note.credential),
                };
                let total: u64 = note.skips.values().sum();
                if total > 0 {
                    let noun = if total == 1 { "lookup" } else { "lookups" };
                    let by_reason: Vec<String> = note
                        .skips
                        .iter()
                        .map(|(reason, n)| format!("{reason} {n}"))
                        .collect();
                    line.push_str(&format!(
                        " · {total} {noun} skipped ({})",
                        by_reason.join(", ")
                    ));
                }
                line
            })
            .collect()
    }

    /// Every scratch cache that a target waited for this run, as
    /// `(scratch, waiters, total wait ms)`, longest total wait first. Empty
    /// when nothing blocked.
    pub fn scratch_wait_totals(&self) -> Vec<(&str, u64, u64)> {
        let mut v: Vec<(&str, u64, u64)> = self
            .scratch_wait_totals
            .iter()
            .map(|(k, (n, ms))| (k.as_str(), *n, *ms))
            .collect();
        v.sort_by(|a, b| b.2.cmp(&a.2).then_with(|| a.0.cmp(b.0)));
        v
    }

    /// What this state says a session is doing, as `show --json` carries it.
    /// Every list is full, and sorted so that two folds of the same events
    /// produce the same bytes. The caller sets `end` and `truncated`.
    pub fn snapshot(&self) -> crate::tui::session::SessionSnapshot {
        self.snapshot_capped(usize::MAX)
    }

    /// [`Self::snapshot`] with each list cut to its first `cap` entries, as
    /// `status.json` carries it ([`crate::tui::session::STATUS_LIST_CAP`]);
    /// `totals` and the counts are over the full lists.
    ///
    /// It walks the in-flight sets (open ops, waits) and the failure list, never
    /// every target, and clones only the entries it keeps. The recorder calls it
    /// at most once a second, on its own thread.
    pub fn snapshot_capped(&self, cap: usize) -> crate::tui::session::SessionSnapshot {
        use crate::tui::session::format::{
            AdmissionWaitEntry, CredentialWaitEntry, DownloadWaitEntry, ListTotal, ListTotals,
            LockWaitEntry, RunningTarget, SessionSnapshot, SnapshotCounts,
        };
        let count = |n: usize| u64::try_from(n).unwrap_or(u64::MAX);
        let mut running: Vec<(&str, &'static str, u64)> = self
            .dash
            .open_ops()
            .filter_map(|(id, r)| Some((self.dash.addr(id), r.op()?.name(), r.op_since_ms)))
            .collect();
        running.sort_by(|a, b| a.2.cmp(&b.2).then_with(|| a.0.cmp(b.0)));
        let running_unblocked = running
            .iter()
            .filter(|(addr, ..)| {
                !self.lock_waits.contains_key(*addr)
                    && !self.admission_waits.contains_key(*addr)
                    && !self.credential_waits.contains_key(*addr)
                    && !self.dash.downloads().is_waiting(addr)
            })
            .count();
        let all = self.dash.counts(CountScope::All);
        let matched = self
            .dash
            .matched_seen()
            .then(|| self.dash.counts(CountScope::Matched));
        let mut lock_waits: Vec<(&String, &(LockHolder, u64))> = self.lock_waits.iter().collect();
        lock_waits.sort_by(|a, b| a.0.cmp(b.0));
        let mut admission_waits: Vec<(&String, &AdmissionWait)> =
            self.admission_waits.iter().collect();
        admission_waits.sort_by(|a, b| a.0.cmp(b.0));
        let mut credential_waits: Vec<(&String, &(String, u64))> =
            self.credential_waits.iter().collect();
        credential_waits.sort_by(|a, b| a.0.cmp(b.0));
        let download_waits = self.dash.downloads().waits();
        let mut waiting: Vec<&str> = lock_waits
            .iter()
            .map(|(addr, _)| addr.as_str())
            .chain(admission_waits.iter().map(|(addr, _)| addr.as_str()))
            .chain(credential_waits.iter().map(|(addr, _)| addr.as_str()))
            .chain(download_waits.iter().map(|(addr, ..)| *addr))
            .collect();
        waiting.sort();
        waiting.dedup();
        let totals = ListTotals {
            running: ListTotal::of(running.len(), cap),
            waiting: ListTotal::of(waiting.len(), cap),
            failed: ListTotal::of(all.failed_total(), cap),
            lock_waits: ListTotal::of(lock_waits.len(), cap),
            admission_waits: ListTotal::of(admission_waits.len(), cap),
            credential_waits: ListTotal::of(credential_waits.len(), cap),
        };
        let running: Vec<RunningTarget> = running
            .into_iter()
            .take(cap)
            .map(|(addr, op, since)| RunningTarget {
                addr: addr.to_owned(),
                op: op.to_owned(),
                since_unix_ms: since,
            })
            .collect();
        let lock_waits: Vec<LockWaitEntry> = lock_waits
            .into_iter()
            .take(cap)
            .map(|(addr, (holder, since))| LockWaitEntry {
                addr: addr.clone(),
                holder_pid: match holder {
                    LockHolder::Pid(pid) => Some(*pid),
                    LockHolder::Readers | LockHolder::Unknown => None,
                },
                in_use_by_readers: *holder == LockHolder::Readers,
                since_unix_ms: *since,
            })
            .collect();
        let admission_waits: Vec<AdmissionWaitEntry> = admission_waits
            .into_iter()
            .take(cap)
            .map(|(addr, w)| AdmissionWaitEntry {
                addr: addr.clone(),
                pool: w.pool.clone(),
                need: w.need,
                free: w.free,
                ahead: w.ahead,
                since_unix_ms: w.since_ms,
            })
            .collect();
        let credential_waits: Vec<CredentialWaitEntry> = credential_waits
            .into_iter()
            .take(cap)
            .map(|(addr, (credential, since))| CredentialWaitEntry {
                addr: addr.clone(),
                credential: credential.clone(),
                since_unix_ms: *since,
            })
            .collect();
        let download_waits: Vec<DownloadWaitEntry> = download_waits
            .into_iter()
            .take(cap)
            .map(|(addr, d, since)| DownloadWaitEntry {
                addr: addr.to_owned(),
                plugin: d.plugin.clone(),
                asset: d.asset.clone(),
                since_unix_ms: since,
            })
            .collect();
        let waiting: Vec<String> = waiting.into_iter().take(cap).map(str::to_owned).collect();
        SessionSnapshot {
            first_event_unix_ms: self.started_at_ms,
            last_event_unix_ms: self.last_event_ms,
            counts: SnapshotCounts {
                matched: matched.map(|m| count(m.all())),
                matched_complete: self.dash.matched_complete(),
                matched_done: count(matched.map_or(0, |m| m.ended())),
                matched_cached: count(matched.map_or(0, |m| m.cached)),
                finished: count(all.ended()),
                in_flight: count(self.dash.in_flight_count()),
                executed: count(self.executed),
                failed: count(self.errored),
                running_unblocked: Some(count(running_unblocked)),
            },
            running,
            waiting,
            failed: self
                .dash
                .failures()
                .take(cap)
                .map(|id| self.dash.addr(id).to_owned())
                .collect(),
            lock_waits,
            admission_waits,
            credential_waits,
            download_waits,
            totals,
            ..SessionSnapshot::default()
        }
    }
}

/// What a `ResultLockWaitStart` says about who holds the lock.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
enum LockHolder {
    /// A live holder of the target's gateway, by the pid it left in the lock.
    Pid(u32),
    /// Readers of the revision. They leave no pid in the lock, so they can be
    /// detected but not named.
    Readers,
    Unknown,
}

/// `session <id> (pid N)`, or `pid N` when no session is known for it.
fn holder_text(pid: u32, session: Option<SessionId>) -> String {
    match session {
        Some(id) => format!("session {id} (pid {pid})"),
        None => format!("pid {pid}"),
    }
}

impl LockHolder {
    fn of(holder_pid: Option<u32>, in_use_by_readers: bool) -> Self {
        match holder_pid {
            Some(pid) => Self::Pid(pid),
            None if in_use_by_readers => Self::Readers,
            None => Self::Unknown,
        }
    }
}

/// What `TuiProgressView` and `CiProgressView` share: a label and the folded
/// [`BuildState`].
struct ProgressCore {
    label: String,
    state: BuildState,
}

impl ProgressCore {
    fn new(label: impl Into<String>) -> Self {
        Self {
            label: label.into(),
            state: BuildState::new(),
        }
    }

    /// Fold one event into the counters. The full text of each failure comes
    /// from the request's failure registry instead (see
    /// `commands::errors::render_failures`).
    fn fold(&mut self, ev: &BuildEvent) {
        self.state.apply(ev);
    }
}

pub use hcore::units::human_bytes;

/// Per-command header content for [`TuiProgressView`]. The view owns the
/// line, the elapsed clock and the dashboard. The header supplies the label
/// and the final summary. For a command with no dashboard it also supplies the
/// status segment of the line. `run`/`query`/`inspect` use [`BuildHeader`];
/// `gc` uses [`GcHeader`].
pub trait ProgressHeader: Send {
    /// Fold an event into header-private state. The build header reads the
    /// view's shared [`BuildState`] instead, so its impl is a no-op.
    fn apply(&mut self, _ev: &BuildEvent) {}
    /// The line's status segment, after the clock. Only read when
    /// [`has_dashboard`](Self::has_dashboard) is `false`: with a dashboard, the
    /// line draws the build counts itself.
    fn segment(&self) -> String {
        String::new()
    }
    /// The bottom-border label.
    fn label(&self) -> String;
    /// Final summary segment printed after the run (after the elapsed clock).
    /// Empty ⇒ nothing is printed. Like the line, it counts the matched
    /// targets only, whatever scope the dashboard showed last.
    fn last_render(&self, core: &BuildState) -> String;
    /// Which header a session viewer should rebuild for this run. Defaults to
    /// the build counts.
    fn session_kind(&self) -> crate::tui::session::HeaderKind {
        crate::tui::session::HeaderKind::Build
    }
    /// Whether `tab` opens a dashboard over the line. `false` for a command
    /// with no per-target progress (`heph gc`): its line is its own segment,
    /// with no hint, and `tab` does nothing.
    fn has_dashboard(&self) -> bool {
        true
    }
}

/// The header of `run`, `query` and `inspect`: the label, and a final summary
/// of the counts in the shared [`BuildState`].
pub struct BuildHeader {
    label: String,
}

impl BuildHeader {
    pub fn new(label: impl Into<String>) -> Self {
        Self {
            label: label.into(),
        }
    }
}

impl ProgressHeader for BuildHeader {
    fn label(&self) -> String {
        self.label.clone()
    }

    fn last_render(&self, core: &BuildState) -> String {
        if !core.has_activity() {
            return String::new();
        }
        core.counts_segment(CountScope::Matched)
    }
}

/// GC sweep header: targets explored, revisions dropped, and bytes freed,
/// folded from [`BuildEventKind::GcTargetSwept`].
pub struct GcHeader {
    label: String,
    targets: usize,
    revisions_removed: usize,
    bytes_removed: u64,
    /// The outputs that rebuilds replaced, rendered, once a
    /// [`BuildEventKind::GcReplacedBlobsSwept`] arrives. `None` for a sweep
    /// that found none.
    replaced: Option<String>,
    /// Failure logs removed and their bytes, once a
    /// [`BuildEventKind::GcFailureLogsSwept`] arrives. `None` for a sweep that
    /// has none (`heph tool clean`): its summary then does not mention them.
    failure_logs: Option<(usize, u64)>,
    /// The `cache.db` pass, rendered, once a [`BuildEventKind::GcCacheDb`]
    /// arrives. `None` for a sweep that has none (`heph tool clean`).
    cache_db: Option<String>,
}

impl GcHeader {
    pub fn new(label: impl Into<String>) -> Self {
        Self {
            label: label.into(),
            targets: 0,
            revisions_removed: 0,
            bytes_removed: 0,
            replaced: None,
            failure_logs: None,
            cache_db: None,
        }
    }
}

/// One `GcReplacedBlobsSwept` event as a header segment. It says why some
/// outputs were left, e.g. `3 replaced outputs, 2.0 GiB freed (more left in 1 cache
/// entry: in use, or replaced under a day ago while another heph runs)`.
fn replaced_segment(removed: usize, bytes_removed: u64, revisions_left: usize) -> String {
    let outputs = if removed == 1 { "output" } else { "outputs" };
    let mut s = format!(
        "{removed} replaced {outputs}, {} freed",
        human_bytes(bytes_removed)
    );
    if revisions_left > 0 {
        let entries = if revisions_left == 1 {
            "entry"
        } else {
            "entries"
        };
        s.push_str(&format!(
            " (more left in {revisions_left} cache {entries}: in use, \
             or replaced under a day ago while another heph runs)"
        ));
    }
    s
}

/// One `GcCacheDb` event as a header segment: the file as the pass left it,
/// then what the pass did, e.g.
/// `cache.db 12.1 GiB (live 11.6 GiB, free 0 B, incremental): converted, freed 8.9 GiB`.
#[expect(clippy::too_many_arguments, reason = "the event's fields, one for one")]
fn cache_db_segment(
    file_bytes: u64,
    live_bytes: u64,
    free_bytes: u64,
    mode: &str,
    action: &str,
    freed_bytes: u64,
    needed_bytes: u64,
    available_bytes: u64,
    detail: Option<&str>,
) -> String {
    if action == "failed" {
        return format!("cache.db: vacuum failed: {}", detail.unwrap_or("unknown"));
    }
    let mode = if mode.is_empty() { "?" } else { mode };
    let state = format!(
        "cache.db {} (live {}, free {}, {mode})",
        human_bytes(file_bytes),
        human_bytes(live_bytes),
        human_bytes(free_bytes),
    );
    let outcome = match action {
        "converted" | "vacuumed" => {
            let mut o = format!("{action}, freed {}", human_bytes(freed_bytes));
            if let Some(d) = detail {
                o.push_str(&format!(" ({d})"));
            }
            o
        }
        "skipped" if needed_bytes > 0 => format!(
            "not converted: needs {} free, {} available",
            human_bytes(needed_bytes),
            human_bytes(available_bytes),
        ),
        "skipped" => format!("skipped: {}", detail.unwrap_or("unknown")),
        "unchanged" | "" => "unchanged".to_string(),
        other => other.to_string(),
    };
    format!("{state}: {outcome}")
}

impl ProgressHeader for GcHeader {
    fn apply(&mut self, ev: &BuildEvent) {
        match &ev.kind {
            BuildEventKind::GcTargetSwept {
                revisions_removed,
                bytes_removed,
            } => {
                self.targets += 1;
                self.revisions_removed += revisions_removed;
                self.bytes_removed = self.bytes_removed.saturating_add(*bytes_removed);
            }
            BuildEventKind::GcReplacedBlobsSwept {
                removed,
                bytes_removed,
                revisions_left,
            } => {
                self.replaced = Some(replaced_segment(*removed, *bytes_removed, *revisions_left));
            }
            BuildEventKind::GcFailureLogsSwept {
                removed,
                bytes_removed,
            } => {
                let (n, bytes) = self.failure_logs.get_or_insert((0, 0));
                *n += removed;
                *bytes = bytes.saturating_add(*bytes_removed);
            }
            BuildEventKind::GcCacheDb {
                file_bytes,
                wal_bytes: _,
                live_bytes,
                free_bytes,
                mode,
                action,
                freed_bytes,
                needed_bytes,
                available_bytes,
                detail,
            } => {
                self.cache_db = Some(cache_db_segment(
                    *file_bytes,
                    *live_bytes,
                    *free_bytes,
                    mode,
                    action,
                    *freed_bytes,
                    *needed_bytes,
                    *available_bytes,
                    detail.as_deref(),
                ));
            }
            _ => {}
        }
    }

    fn segment(&self) -> String {
        let mut s = format!(
            "{} targets · {} freed",
            self.targets,
            human_bytes(self.bytes_removed),
        );
        if let Some(replaced) = &self.replaced {
            s.push_str(" · ");
            s.push_str(replaced);
        }
        if let Some((n, bytes)) = self.failure_logs {
            s.push_str(&format!(
                " · {n} failure logs, {} freed",
                human_bytes(bytes)
            ));
        }
        if let Some(db) = &self.cache_db {
            s.push_str(" · ");
            s.push_str(db);
        }
        s
    }

    fn label(&self) -> String {
        self.label.clone()
    }

    fn session_kind(&self) -> crate::tui::session::HeaderKind {
        crate::tui::session::HeaderKind::Gc
    }

    fn has_dashboard(&self) -> bool {
        false
    }

    fn last_render(&self, _core: &BuildState) -> String {
        if self.targets > 0
            || self.failure_logs.is_some_and(|(n, _)| n > 0)
            || self.cache_db.is_some()
        {
            self.segment()
        } else {
            String::new()
        }
    }
}

/// The [`TUIAppView`] that commands use: one status line, a dashboard over it
/// and a final summary, all drawn from one [`BuildState`]. A
/// [`ProgressHeader`] supplies what differs per command.
pub struct TuiProgressView {
    /// The build state. It folds every event.
    state: BuildState,
    /// Per-command header content (build counts or gc sweep stats).
    model: Box<dyn ProgressHeader>,
    /// When the run finished, if the view stayed on screen after it (the
    /// dashboard was up). `Some` stops the elapsed clock at this instant.
    finished_at_ms: Option<u64>,
    /// The user stopped the run ([`TUIAppView::set_stopped`]): the final line
    /// reads `✗ stopped · …`.
    stopped: bool,
    /// Whether the dashboard is up (full screen, on the alternate screen)
    /// rather than the line. A run starts on the line; `Tab` opens the
    /// dashboard and `Esc` with no filter closes it.
    dashboard_open: bool,
    /// The dashboard list's tab, selection, scroll, filter and scope. Kept
    /// while the dashboard is closed, so `Tab` reopens it where it was.
    list: crate::tui::dashboard::ListState,
    /// The LAST LINE column's text per visible row, as `tails` last found it.
    last_lines: crate::tui::dashboard::LastLines,
    /// The background reader that fills `last_lines`: the run's own logs
    /// for a live view ([`Self::with_log_reader`]). `None`: the column shows
    /// wait and failure text only (an attached view, until it has a reader).
    tails: Option<crate::tui::dashboard::TailReader>,
    /// The reader [`Self::tails`] starts on, kept until the first dashboard
    /// frame. A run whose dashboard never opens then starts no thread.
    tail_source: Option<std::sync::Arc<dyn crate::tui::dashboard::LogReader>>,
    /// The target screen open over the dashboard (Enter / `l` on a row);
    /// Esc closes it back to the list, its selection kept.
    target: Option<crate::tui::dashboard::TargetScreen>,
    /// Where a target screen reads its log and outputs
    /// ([`Self::with_target_reader`]). `None`: Overview only.
    target_reader: Option<std::sync::Arc<dyn crate::tui::dashboard::TargetReader>>,
    /// Whose view this is: the run's own, or a session viewer's. Everything
    /// that does not depend on it renders the same in both.
    role: Role,
    /// The first of two ctrl-c on a full screen.
    stop_arm: crate::tui::stop_arm::StopArm,
    /// `--dashboard`: the finished run stays on screen until `q`, whichever
    /// screen is open.
    pinned: bool,
    /// The approval view, over whichever screen opened it (the line, the
    /// dashboard or a target screen); closing it returns there.
    approval: Option<crate::tui::dashboard::approval::ApprovalScreen>,
    /// Where the approval view reads notices: the run's store
    /// ([`Self::with_notices`]).
    notices: Option<crate::tui::dashboard::approval::NoticeStore>,
    /// An attached view's session directory, where the run saved its notices
    /// ([`Self::with_saved_notices`]). A live view asks its own session.
    saved_notices: Option<std::path::PathBuf>,
    /// What the list's requests that are over were made from.
    past_made_from: PastMadeFrom,
    /// Whether the approval glyph flashes (`✦`/`❖`). Only `NO_COLOR` turns it
    /// off: there is no config key for it.
    motion: bool,
    /// The newest approval request the bell has rung for
    /// ([`TUIAppView::take_approval_bell`]); 0 before the first.
    bell_through: u64,
}

/// Whose terminal a [`TuiProgressView`] draws on.
///
/// `heph session attach` draws the run's own view, and this enum holds all the
/// differences. What acts on the run (cancel, the approval view's decisions)
/// exists only in [`Role::Live`]. The run's terminal also shows things that are
/// not build events: its label changes, the approval prompt, and the instant
/// its summary was measured. An attached view reads those from the recorded
/// [`SessionFeed`].
///
/// [`SessionFeed`]: crate::tui::session::SessionFeed
enum Role {
    /// The run of this process.
    Live {
        /// Pending approval prompts shared with the engine's approval handler.
        /// `None` for commands without an approval gate. While one is
        /// pending the line shows its prompt row, and the approval view
        /// decides it.
        approval: Option<crate::tui::approval::ApprovalCenter>,
    },
    /// A viewer of the recorded session `id`.
    Attached {
        id: SessionId,
        feed: crate::tui::session::SessionFeed,
        /// `q` on the main view while the run goes on: end this viewer. It
        /// never cancels the run, which the view has no way to reach.
        detach: Box<dyn Fn() + Send>,
    },
}

/// The prompt row above the line while a request is pending:
/// `✦ approval required: //x · 2 pending · enter to review`. Both roles draw
/// it. Only the terminal that runs the build can decide, so a viewer (`live`
/// false) is told that instead of being offered a key. The row never shows the
/// path of a notice.
fn approval_prompt_row(glyph: &'static str, addr: &str, pending: u64, live: bool) -> Line<'static> {
    let queued = if pending > 1 {
        format!(" · {pending} pending")
    } else {
        String::new()
    };
    let tail = if live {
        APPROVAL_REVIEW
    } else {
        APPROVAL_ELSEWHERE
    };
    // The request is yellow bold, the rest yellow.
    let yellow = Style::default().fg(Color::Yellow);
    let style = yellow.add_modifier(Modifier::BOLD);
    Line::from(vec![
        Span::styled(glyph, style),
        Span::styled(
            format!(
                " approval required: {}",
                crate::tui::text::clean_inline(addr)
            ),
            style,
        ),
        Span::styled(format!("{queued}{tail}"), yellow),
    ])
}

/// Everything that the Approvals tab's rows for the requests that are over depend
/// on. While it is the same, the rows are too. The default is that of no request.
#[derive(Debug, Default)]
struct PastMadeFrom {
    /// `ApprovalHistory::revision`.
    revision: u64,
    /// The run is over, so an undecided request is too.
    over: bool,
    /// The pending requests: a target with one shows that one.
    queue: Vec<u64>,
    /// How many targets the dashboard knew, when it did not know one that asked.
    ids_wanted: Option<usize>,
}

/// The pending requests a session recorded, as an attached viewer's queue.
/// Their waits are measured at `now_unix_ms`.
fn recorded_queue(
    prompt: crate::tui::session::ApprovalPrompt,
    now_unix_ms: u64,
) -> Vec<crate::tui::approval::QueuedApproval> {
    use crate::tui::approval::{NoticeRef, QueuedApproval};
    let notices = |ns: Vec<crate::tui::session::ApprovalPromptNotice>| {
        ns.into_iter()
            .map(|n| NoticeRef {
                name: n.name,
                sources: n.sources,
            })
            .collect()
    };
    prompt
        .queue
        .into_iter()
        .map(|q| QueuedApproval {
            seq: q.seq,
            addr: q.addr,
            notices: notices(q.notices),
            waited: std::time::Duration::from_millis(
                now_unix_ms.saturating_sub(q.queued_at_unix_ms),
            ),
        })
        .collect()
}

/// The prompt row's key, in the run's own view: Enter opens the approval
/// view, the only place that decides.
const APPROVAL_REVIEW: &str = " · enter to review";

/// The dashboard's hint for the approval view while a request is pending.
const APPROVAL_OPEN_HINT: &str = "v review approval";

/// What an attached viewer's prompt row says in place of the key.
const APPROVAL_ELSEWHERE: &str = " · decide in the terminal that runs it";

impl TuiProgressView {
    /// A view with the build-counts header (run/query/inspect).
    pub fn new(label: impl Into<String>) -> Self {
        Self::with_header(Box::new(BuildHeader::new(label)))
    }

    /// A view with a custom header model (e.g. [`GcHeader`] for `heph gc`).
    pub fn with_header(model: Box<dyn ProgressHeader>) -> Self {
        Self {
            state: BuildState::new(),
            model,
            finished_at_ms: None,
            stopped: false,
            dashboard_open: false,
            list: crate::tui::dashboard::ListState::default(),
            last_lines: crate::tui::dashboard::LastLines::default(),
            tails: None,
            tail_source: None,
            target: None,
            target_reader: None,
            role: Role::Live { approval: None },
            stop_arm: crate::tui::stop_arm::StopArm::default(),
            pinned: false,
            approval: None,
            notices: None,
            saved_notices: None,
            past_made_from: PastMadeFrom::default(),
            motion: std::env::var_os("NO_COLOR").is_none(),
            bell_through: 0,
        }
    }

    /// Read the approval view's notices from the store under `roots` (heph's
    /// home and the workspace root) through `read`, the engine's capped
    /// `read_notice_from_store`. Without it every notice reads "notice
    /// unavailable".
    pub fn with_notices(
        mut self,
        roots: hcore::approval_notice::NoticeRoots,
        read: hcore::approval_notice::ReadNotice,
    ) -> Self {
        self.notices = Some(crate::tui::dashboard::approval::NoticeStore::new(
            roots, read,
        ));
        self
    }

    /// Read an attached view's notices from `dir`, its session's directory, before
    /// the store. They are there wherever the viewer runs on this machine, also
    /// once the store no longer has them.
    pub fn with_saved_notices(mut self, dir: std::path::PathBuf) -> Self {
        self.saved_notices = Some(dir);
        self
    }

    /// The approval glyph at `now_ms`, flashing unless motion is reduced.
    fn glyph(&self, now_ms: u64) -> &'static str {
        crate::tui::dashboard::model::approval_glyph(now_ms, self.motion)
    }

    /// The pending requests, oldest first. A live view reads its queue. A
    /// viewer, which decides nothing, reads the queue as the run last recorded
    /// it, by number and notice sources.
    fn approval_queue(&self) -> Vec<crate::tui::approval::QueuedApproval> {
        match &self.role {
            Role::Live { approval } => approval
                .as_ref()
                .map(crate::tui::approval::ApprovalCenter::queue)
                .unwrap_or_default(),
            Role::Attached { feed, .. } => feed
                .approval()
                .map(|p| recorded_queue(p, hcore::events::now_unix_ms()))
                .unwrap_or_default(),
        }
    }

    /// Give the list the pending requests of this frame (or key), so its
    /// Approvals tab and ✦ rows match the queue. Call it before every use of
    /// the list. `glyph` is this frame's, or `None` to keep the last frame's.
    fn sync_approvals(&mut self, glyph: Option<&'static str>) {
        let queue = self.approval_queue();
        self.sync_approvals_with(&queue, glyph);
    }

    /// [`Self::sync_approvals`] from a `queue` the caller already read.
    fn sync_approvals_with(
        &mut self,
        queue: &[crate::tui::approval::QueuedApproval],
        glyph: Option<&'static str>,
    ) {
        use crate::tui::dashboard::list::ApprovalRow;
        let glyph = glyph.unwrap_or_else(|| self.list.approval_glyph());
        let rows = queue
            .iter()
            .filter_map(|q| {
                let id = self.state.dash.id(&q.addr)?;
                let names: Vec<&str> = q.notices.iter().map(|n| n.name.as_str()).collect();
                Some(ApprovalRow {
                    id,
                    seq: q.seq,
                    waited_ms: Some(u64::try_from(q.waited.as_millis()).unwrap_or(u64::MAX)),
                    notices: if names.is_empty() {
                        String::new()
                    } else {
                        format!("notices: {}", names.join(", "))
                    },
                    outcome: None,
                })
            })
            .collect();
        self.sync_past_approvals(queue);
        self.list.set_approvals(&self.state.dash, rows, glyph);
    }

    /// Give the list the requests that are over, when they changed. This runs on
    /// every frame and key, so it copies nothing while they are the same.
    fn sync_past_approvals(&mut self, queue: &[crate::tui::approval::QueuedApproval]) {
        let (revision, over) = match &self.role {
            Role::Live { approval } => (
                approval
                    .as_ref()
                    .map_or(0, crate::tui::approval::ApprovalCenter::history_revision),
                false,
            ),
            // A viewer can hold a request that the run never decided. It is over
            // only once the run is.
            Role::Attached { feed, .. } => (feed.approvals_revision(), feed.is_over()),
        };
        let ids = self.state.dash.id_count();
        let made = &self.past_made_from;
        let same = made.revision == revision
            && made.over == over
            && made.queue.iter().eq(queue.iter().map(|q| &q.seq))
            && made.ids_wanted.is_none_or(|had| had == ids);
        if same {
            return;
        }
        let (rows, waits_for_id) = self.past_approvals(queue, over);
        self.list.set_past(rows);
        self.past_made_from = PastMadeFrom {
            revision,
            over,
            queue: queue.iter().map(|q| q.seq).collect(),
            ids_wanted: waits_for_id.then_some(ids),
        };
    }

    /// Every request so far, pending or over: the run's own, or as a viewer read
    /// them from the session.
    fn approval_history(&self) -> crate::tui::session::ApprovalHistory {
        match &self.role {
            Role::Live { approval } => approval
                .as_ref()
                .map(crate::tui::approval::ApprovalCenter::history)
                .unwrap_or_default(),
            Role::Attached { feed, .. } => feed.approvals(),
        }
    }

    /// The Approvals tab's rows for the requests that are over, newest first, and
    /// whether one is left out because the dashboard does not know its target yet.
    /// Every request is over when the run is (`run_over`). A row stands for a
    /// target, so one that asked more than once shows its pending request, else its
    /// newest. `heph session approvals` lists them all.
    fn past_approvals(
        &self,
        queue: &[crate::tui::approval::QueuedApproval],
        run_over: bool,
    ) -> (Vec<crate::tui::dashboard::list::ApprovalRow>, bool) {
        use crate::tui::dashboard::list::ApprovalRow;
        let history = self.approval_history();
        let mut waits_for_id = false;
        let mut seen = std::collections::HashSet::new();
        for q in queue {
            match self.state.dash.id(&q.addr) {
                Some(id) => {
                    seen.insert(id);
                }
                None => waits_for_id = true,
            }
        }
        let rows = history
            .entries()
            .iter()
            .rev()
            .filter(|e| run_over || e.decided.is_some())
            .filter_map(|e| {
                let Some(id) = self.state.dash.id(&e.request.addr) else {
                    waits_for_id = true;
                    return None;
                };
                if !seen.insert(id) {
                    return None;
                }
                let names: Vec<&str> = e.request.notices.iter().map(|n| n.name.as_str()).collect();
                let by = e.by_words().map(str::to_owned);
                let notices = (!names.is_empty()).then(|| format!("notices: {}", names.join(", ")));
                Some(ApprovalRow {
                    id,
                    seq: e.request.seq,
                    // Nothing says how long an undecided request waited.
                    waited_ms: e
                        .decided
                        .as_ref()
                        .map(|(at, _)| at.saturating_sub(e.requested_unix_ms)),
                    notices: [by, notices]
                        .into_iter()
                        .flatten()
                        .collect::<Vec<_>>()
                        .join(" · "),
                    outcome: Some(crate::tui::dashboard::approval::outcome_of(e)),
                })
            })
            .collect();
        (rows, waits_for_id)
    }

    /// Where the approval view reads notices: what the session saved, then the
    /// run's store.
    fn notice_store(&self) -> Option<crate::tui::dashboard::approval::NoticeStore> {
        use crate::tui::dashboard::approval::NoticeStore;
        use crate::tui::session::SavedNotices;
        let saved = match &self.role {
            Role::Live { approval } => approval
                .as_ref()
                .and_then(|c| c.session())
                .map(|s| SavedNotices::Own(std::sync::Arc::clone(s))),
            Role::Attached { .. } => self.saved_notices.clone().map(SavedNotices::Dir),
        };
        match saved {
            Some(saved) => Some(NoticeStore::saved_first(saved, self.notices.clone())),
            None => self.notices.clone(),
        }
    }

    /// Open the approval view on request `seq` when it is over. `false`: there is
    /// no such request.
    fn open_past_approval(&mut self, seq: u64) -> bool {
        let history = self.approval_history();
        let Some(entry) = history.entries().iter().find(|e| e.request.seq == seq) else {
            return false;
        };
        self.approval = Some(crate::tui::dashboard::approval::ApprovalScreen::over(
            std::sync::Arc::clone(entry),
            self.notice_store(),
            &self.state.redact,
        ));
        true
    }

    /// Open the approval view on request `seq`, pending or over (or on the
    /// oldest pending one, for `None`). `false`: nothing to open.
    fn open_approval(&mut self, seq: Option<u64>) -> bool {
        let queue = self.approval_queue();
        let req = match seq {
            Some(seq) => queue.into_iter().find(|q| q.seq == seq),
            None => queue.into_iter().next(),
        };
        let Some(req) = req else {
            return seq.is_some_and(|seq| self.open_past_approval(seq));
        };
        let screen = crate::tui::dashboard::approval::ApprovalScreen::open(
            req,
            self.notice_store(),
            &self.state.redact,
        );
        // A viewer can only read the notices. The terminal that runs the build
        // decides.
        self.approval = Some(match self.role {
            Role::Live { .. } => screen,
            Role::Attached { .. } => screen.read_only(),
        });
        true
    }

    /// This view, as `heph session attach` draws session `id`: the same view
    /// in its attached role. It reads the run's label, approval prompt and
    /// finish instant from `feed`, offers no key that acts on the run, and
    /// calls `detach` on `q` while the run goes on (Ctrl-C detaches through
    /// the viewer's shutdown). Drops any approval queue it was given.
    pub fn attached(
        mut self,
        id: SessionId,
        feed: crate::tui::session::SessionFeed,
        detach: impl Fn() + Send + 'static,
    ) -> Self {
        self.role = Role::Attached {
            id,
            feed,
            detach: Box::new(detach),
        };
        self
    }

    /// Whether the dashboard is up: opened, or an attached view, which has
    /// no line (`heph session attach` is the dashboard; Esc does not leave
    /// it). A header with no dashboard (`gc`) keeps the line.
    fn dashboard_up(&self) -> bool {
        self.dashboard_open
            || (matches!(self.role, Role::Attached { .. }) && self.model.has_dashboard())
    }

    /// The label on the bottom border: the header model's, or in an attached
    /// view the run's latest recorded one.
    fn label(&self) -> String {
        match &self.role {
            Role::Attached { feed, .. } => feed.label().unwrap_or_else(|| self.model.label()),
            Role::Live { .. } => self.model.label(),
        }
    }

    /// How the attached session ended, once the viewer stays on its end.
    /// Always `None` in a live view.
    fn session_end(&self) -> Option<crate::tui::session::SessionEnd> {
        match &self.role {
            Role::Attached { feed, .. } => feed.ended(),
            Role::Live { .. } => None,
        }
    }

    /// What an attached view says once its session is over, and whether that
    /// is a success: `✓ session <id> succeeded · ended 12s ago`, `✗ session
    /// <id> failed · 3 failed · exit 1 · ended …`, `✗ session <id>
    /// cancelled · exit 130 · ended …`, or `✗ session <id> lost: …`. `None`
    /// while it runs and in a live view. The age is measured against `now_ms`,
    /// so it keeps counting while the view is on screen.
    fn ended_notice(&self, now_ms: u64) -> Option<(String, bool)> {
        use crate::tui::session::EndKind;
        let Role::Attached { id, feed, .. } = &self.role else {
            return None;
        };
        let end = feed.ended()?;
        let ago = hcore::units::human_duration(std::time::Duration::from_millis(
            now_ms.saturating_sub(end.at_ms),
        ));
        Some(match end.kind {
            EndKind::Exited(Some(0)) => {
                (format!("✓ session {id} succeeded · ended {ago} ago"), true)
            }
            EndKind::Exited(Some(code)) => {
                let how = if self.stopped || feed.stopped() {
                    "cancelled".to_owned()
                } else {
                    let (_, _, failed) = self.state.count_fields(CountScope::Matched);
                    if failed.starts_with("0 ") {
                        "failed".to_owned()
                    } else {
                        format!("failed · {failed}")
                    }
                };
                (
                    format!("✗ session {id} {how} · exit {code} · ended {ago} ago"),
                    false,
                )
            }
            EndKind::Exited(None) => (
                format!(
                    "✗ session {id} ended without an exit code (killed by a signal, or it panicked) · ended {ago} ago"
                ),
                false,
            ),
            EndKind::Lost => (
                format!(
                    "✗ session {id} lost: its process died without recording its end · last event {ago} ago"
                ),
                false,
            ),
        })
    }

    /// The row above the line while an attached view still shows its ended
    /// session: [`Self::ended_notice`] and how to leave, green or red bold.
    fn ended_row(&self, now_ms: u64, width: u16) -> Option<Line<'static>> {
        let (notice, ok) = self.ended_notice(now_ms)?;
        let keys = if self.model.has_dashboard() {
            ENDED_LINE_KEYS
        } else {
            "q to quit"
        };
        let text = format!("{notice} · {keys}");
        let color = if ok {
            ratatui::style::Color::Green
        } else {
            ratatui::style::Color::Red
        };
        Some(Line::styled(
            crate::tui::text::cut_right(&text, usize::from(width)).into_owned(),
            ratatui::style::Style::default()
                .fg(color)
                .add_modifier(ratatui::style::Modifier::BOLD),
        ))
    }

    /// The approval queue, in a live view that has one.
    fn approval_center(&self) -> Option<&crate::tui::approval::ApprovalCenter> {
        match &self.role {
            Role::Live { approval } => approval.as_ref(),
            Role::Attached { .. } => None,
        }
    }

    /// The folded state, for a caller that renders more than the view does
    /// (`heph session show`'s stuck-on block reads its snapshot).
    pub fn state(&self) -> &BuildState {
        &self.state
    }

    /// One frame as plain lines, for printing once (`heph session show`): the
    /// line, then the dashboard's All list, at most [`SNAPSHOT_ROWS`] rows,
    /// with its column titles and position. No key hints. The `Display` of
    /// `ratatui`'s `Line` prints the text without styles.
    ///
    /// The elapsed time and the wait ages are measured against `now_ms`: the
    /// viewer's current time for a live session, the time of the `End` record
    /// for an ended one. For an ended one, call [`TUIAppView::set_finished`]
    /// first, so the line reads as finished.
    pub fn snapshot_lines(&self, now_ms: u64, width: u16) -> Vec<Line<'static>> {
        use crate::tui::dashboard::{LastLines, ListInputs, ListState, list::list_lines};
        let mut lines = vec![self.line("▶", now_ms, width, false)];
        if self.model.has_dashboard() {
            let mut list = ListState::default();
            list.scope = self.list.scope;
            let inputs = ListInputs {
                model: &self.state.dash,
                waits: &self.state,
                lines: &LastLines::default(),
                now_ms,
            };
            // Keep the titles, the rows and the position. Drop the empty rows
            // that fill the list's window, because a print has no window.
            lines.extend(
                list_lines(&inputs, &mut list, width, SNAPSHOT_ROWS + 3)
                    .into_iter()
                    .filter(|l| l.spans.iter().any(|s| !s.content.trim().is_empty())),
            );
        }
        lines
    }

    /// The final summary segment: the matched targets' counts, as the line
    /// shows them. It is apart from [`TUIAppView::last_render`], which writes to
    /// stderr, so that a test can assert on it.
    fn final_summary_segment(&self) -> String {
        self.model.last_render(&self.state)
    }

    /// The final summary line [`TUIAppView::last_render`] prints, `None` when
    /// there was nothing to report. Its clock stops at the finish instant
    /// ([`TUIAppView::set_finished`]), like the header's, so a viewer prints the
    /// same line as the run.
    pub fn final_line(&self) -> Option<String> {
        self.final_line_in(false)
    }

    /// [`final_line`](Self::final_line), with colours when `color`: the ✓ green
    /// bold or the ✗ (and `stopped`) red bold, the clock bold, a non-zero
    /// failed count red bold and its split dim. Without `color` it is
    /// `final_line`, byte for byte. Only the run's terminal gets the colours,
    /// never a session viewer.
    fn final_line_in(&self, color: bool) -> Option<String> {
        use crossterm::style::Stylize;
        let paint = |s: &str, f: fn(String) -> crossterm::style::StyledContent<String>| {
            if color {
                f(s.to_owned()).to_string()
            } else {
                s.to_owned()
            }
        };
        let red_bold = |s: String| s.red().bold();
        let segment = self.final_summary_segment();
        // The failed count and its split, as `counts_segment` wrote them.
        let segment = {
            let (_, _, failed) = self.state.count_fields(CountScope::Matched);
            let tabs = self.state.dash.counts(CountScope::Matched);
            let split = failure_split_text((tabs.failed, tabs.dep_failed));
            let whole = format!("{failed}{split}");
            match segment.split_once(&whole) {
                Some((before, after)) if color && !failed.starts_with("0 ") => {
                    format!(
                        "{before}{}{}{after}",
                        paint(&failed, red_bold),
                        paint(&split, |s| s.dim())
                    )
                }
                _ => segment,
            }
        };
        // A stopped run always prints the line, even before anything matched.
        if segment.is_empty() && !self.stopped {
            return None;
        }
        let clock = self
            .finished_at_ms
            .unwrap_or_else(hcore::events::now_unix_ms);
        let elapsed = human_elapsed_ms(self.state.elapsed_ms(clock));
        let elapsed = paint(elapsed.trim_start(), |s| s.bold());
        let mark = match self.outcome() {
            // A user stop is never a success, whatever finished before it. The
            // word says why the counts are not complete. The end of a lost
            // session is no success either, because nothing recorded it.
            outcome @ (Outcome::Stopped | Outcome::Lost) => {
                let word = if outcome == Outcome::Lost {
                    "✗ lost"
                } else {
                    "✗ stopped"
                };
                let stopped = paint(word, red_bold);
                if segment.is_empty() {
                    return Some(format!("{stopped} · {elapsed}"));
                }
                return Some(format!("{stopped} · {elapsed} · {segment}"));
            }
            Outcome::Failed => paint("✗", red_bold),
            Outcome::Done => paint("✓", |s| s.green().bold()),
        };
        Some(format!("{mark} {elapsed} · {segment}"))
    }

    /// How the run ended, as the final line's mark says it.
    fn outcome(&self) -> Outcome {
        if self.stopped {
            Outcome::Stopped
        } else if self
            .session_end()
            .is_some_and(|end| end.kind == crate::tui::session::EndKind::Lost)
        {
            Outcome::Lost
        } else if self.state.unsuccessful() {
            Outcome::Failed
        } else {
            Outcome::Done
        }
    }

    /// The dashboard title row's verdict once the run has finished, worded
    /// as the final line is: `✓ done`, `✗ 2 failed` (the line's failed
    /// count; `✗ cancelled` when nothing failed outright) or `✗ stopped`.
    /// `None` while it runs.
    fn verdict(&self) -> Option<crate::tui::dashboard::Verdict> {
        self.finished_at_ms?;
        let (text, ok) = match self.outcome() {
            Outcome::Stopped => ("✗ stopped".to_owned(), false),
            Outcome::Lost => ("✗ lost".to_owned(), false),
            Outcome::Failed => {
                let (_, _, failed) = self.state.count_fields(CountScope::Matched);
                if failed.starts_with("0 ") {
                    ("✗ cancelled".to_owned(), false)
                } else {
                    (format!("✗ {failed}"), false)
                }
            }
            Outcome::Done => ("✓ done".to_owned(), true),
        };
        Some(crate::tui::dashboard::Verdict { text, ok })
    }

    /// Open the dashboard, as `Tab` from the line does. If it is already up (an
    /// attached view's always is), it stays on the list's tab.
    #[cfg(test)]
    pub(crate) fn open_dashboard(&mut self) {
        if !self.dashboard_up() {
            self.tab(true);
        }
    }

    /// The instant the run's times are measured to: `now_ms` while it runs,
    /// the finish once it has ended. Every clock on screen stops there, also
    /// that of a target still open when the run ended.
    fn clock_at(&self, now_ms: u64) -> u64 {
        self.finished_at_ms.unwrap_or(now_ms)
    }

    /// The dashboard's title row, as every full screen draws it: the
    /// command, the clock and the progress of the run, with the same numbers as
    /// the line ([`BuildState::total_of`]).
    fn title_parts(&self, now_ms: u64) -> TitleParts {
        let clock_at = self.clock_at(now_ms);
        let clock = hcore::units::human_duration(std::time::Duration::from_millis(
            self.state.elapsed_ms(clock_at),
        ));
        let session = match &self.role {
            Role::Attached { id, .. } => Some(id.to_string()),
            Role::Live { .. } => None,
        };
        let scope = self.list.scope;
        let tabs = self.state.dash.counts(scope);
        TitleParts {
            command: self.label(),
            session,
            clock,
            done: tabs.finished_ok(),
            total: self.state.total_of(&tabs, scope),
            standing: self.approval_standing().map(|s| s.indicator()),
            verdict: self.verdict(),
        }
    }

    /// One dashboard frame, `cols` × `rows`
    /// ([`crate::tui::dashboard::dashboard_frame`]). The pending requests are
    /// first in All, and on the Approvals tab.
    fn dashboard_lines(&mut self, now_ms: u64, cols: u16, rows: u16) -> Vec<Line<'static>> {
        use crate::tui::dashboard::{DASHBOARD_HINTS, ListInputs, dashboard_frame};
        self.sync_approvals(Some(self.glyph(now_ms)));
        let parts = self.title_parts(now_ms);
        let title = parts.title();
        // The filter, while one is typed or kept, replaces the key hints.
        let filter = self.list.filter();
        let hints: std::borrow::Cow<'_, str> = if self.list.is_editing() {
            format!("/{filter}▏  enter keep · esc clear").into()
        } else if !filter.is_empty() {
            format!("filter: {filter} · / edit · esc clear").into()
        } else if let Some((notice, _)) = self.ended_notice(now_ms) {
            // The session is over and the view still shows it. The notice
            // comes first, so a narrow row cuts the keys, never the notice.
            format!("{notice} · {ENDED_DASHBOARD_HINTS}").into()
        } else {
            let keys = if self.finished_at_ms.is_some() {
                FINISHED_DASHBOARD_HINTS
            } else {
                DASHBOARD_HINTS
            };
            match &self.role {
                // A viewer leaves with `q`, and stops nothing.
                Role::Attached { .. } => {
                    let keys = ATTACHED_DASHBOARD_HINTS;
                    if self.list.approvals().is_empty() {
                        format!("{keys} · q detach").into()
                    } else {
                        // The approval view is read-only here, and its own
                        // hint says so.
                        format!("{APPROVAL_OPEN_HINT} · {keys} · q detach").into()
                    }
                }
                Role::Live { .. } if !self.list.approvals().is_empty() => {
                    format!("{APPROVAL_OPEN_HINT} · {keys}").into()
                }
                Role::Live { .. } => keys.into(),
            }
        };
        // The reader's thread starts with the first frame that shows the
        // column.
        if let Some(reader) = self.tail_source.take() {
            self.tails = crate::tui::dashboard::TailReader::spawn(reader);
        }
        // What the background reader found since the last frame, for the
        // rows that frame showed.
        if let Some(updates) = self.tails.as_mut().and_then(|t| t.poll()) {
            self.last_lines
                .apply(updates, self.list.visible(), &self.state.redact);
        }
        let inputs = ListInputs {
            model: &self.state.dash,
            waits: &self.state,
            lines: &self.last_lines,
            now_ms: self.clock_at(now_ms),
        };
        let out = dashboard_frame(&title, &inputs, &mut self.list, &hints, cols, rows);
        // The rows this frame shows, for the reader to (re)read off this task.
        if let Some(tails) = self.tails.as_mut().filter(|t| t.wants(now_ms)) {
            tails.send(
                self.last_lines
                    .requests(&self.state.dash, self.list.visible()),
                now_ms,
            );
        }
        out
    }

    /// The spotlight's first choice: the oldest pending approval, with how many
    /// are pending. Its ✦ flashes with the frame's glyph at `now_ms`.
    fn approval_spot(&self, now_ms: u64) -> Option<Spot> {
        let (addr, pending) = self.approval_pending()?;
        let mut spot = Spot::approval(&addr, pending);
        spot.icon = self.glyph(now_ms);
        Some(spot)
    }

    /// The request the prompt row names (the oldest pending) and how many are
    /// pending. The run reads them from its queue, a viewer from the feed.
    fn approval_pending(&self) -> Option<(String, u64)> {
        match &self.role {
            Role::Live { approval } => {
                let (addr, pending) = approval.as_ref()?.front()?;
                Some((addr, u64::try_from(pending).unwrap_or(u64::MAX)))
            }
            Role::Attached { feed, .. } => {
                let queue = feed.approval()?.queue;
                let pending = u64::try_from(queue.len()).unwrap_or(u64::MAX);
                let front = queue.into_iter().next()?;
                Some((front.addr, pending))
            }
        }
    }

    /// What the cpu pool holds, of its capacity, as its latest `PoolUsage`
    /// reported it: `cpu 11/12`. `None` before the first report, and before
    /// anything ran: like the dashboard, the line shows no gauge for a pool
    /// that nothing uses.
    fn cpu_segment(&self) -> Option<String> {
        let dash = &self.state.dash;
        let g = dash
            .pool(hcore::capacity::CPU)
            .filter(|_| dash.in_play(hcore::capacity::CPU))?;
        Some(format!(
            "cpu {}/{}",
            hcore::events::display_amount(g.unit, g.held),
            hcore::events::display_amount(g.unit, g.capacity)
        ))
    }

    /// The line at `now_ms`, `width` columns wide. `live` means that heph reads
    /// keys from the terminal. The line then has their hints: `tab ⇥`, and `q
    /// to quit` while `--dashboard` keeps the finished run on screen. A printed
    /// line (`heph session show`) has none.
    fn line(&self, spinner: &str, now_ms: u64, width: u16, live: bool) -> Line<'static> {
        use std::borrow::Cow;
        let clock_at = self.clock_at(now_ms);
        let clock = hcore::units::human_duration(std::time::Duration::from_millis(
            self.state.elapsed_ms(clock_at),
        ));
        let status = match self.finished_at_ms {
            Some(_) => line::Status::Finished {
                failed: self.outcome() != Outcome::Done,
                stopped: self.stopped,
            },
            None => line::Status::Running(spinner),
        };
        let dashboard = self.model.has_dashboard();
        // The line counts what the selector matched, whatever the dashboard
        // shows: the scope toggle acts on the dashboard only.
        let scope = CountScope::Matched;
        let body = if dashboard {
            // The same `TabCounts` the dashboard's tabs read, so the line
            // and the tabs on the matched scope cannot disagree.
            let tabs = self.state.dash.counts(scope);
            line::Body::Build(line::BuildCounts {
                done: tabs.finished_ok(),
                total: self.state.total_of(&tabs, scope),
                cached: tabs.cached,
                waiting: tabs.blocked,
                failed: tabs.failed_total(),
                cpu: self.cpu_segment(),
            })
        } else {
            line::Body::Text(Cow::Owned(self.model.segment()))
        };
        let model = line::LineModel {
            status,
            clock,
            body,
            standing: self.approval_standing(),
            spot: self
                .approval_spot(now_ms)
                .or_else(|| self.state.spotlight(clock_at)),
            hint: dashboard && live,
            detach: matches!(self.role, Role::Attached { .. }),
            held: live && self.pinned && self.finished_at_ms.is_some(),
        };
        line::render(&model, width)
    }

    /// Attach the shared approval queue so this view renders pending prompts and
    /// resolves them from key events. Commands that gate execution use it. Only
    /// a live view keeps the queue: [`Self::attached`] drops it.
    pub fn with_approval(mut self, center: crate::tui::approval::ApprovalCenter) -> Self {
        if let Role::Live { approval } = &mut self.role {
            *approval = Some(center);
        }
        self
    }

    /// Fill the dashboard's LAST LINE column from `reader`. The first dashboard
    /// frame starts a thread for it. A frame never reads a log itself, because
    /// that would block the view: it sends the visible rows to the thread and
    /// takes what the thread found. An attached view sets its reader here too.
    pub fn with_log_reader(
        mut self,
        reader: std::sync::Arc<dyn crate::tui::dashboard::LogReader>,
    ) -> Self {
        self.tails = None;
        self.tail_source = Some(reader);
        self
    }

    /// Serve the target screens' Log and Outputs tabs from `reader`, on a
    /// thread per open screen, so that no frame does IO.
    pub fn with_target_reader(
        mut self,
        reader: std::sync::Arc<dyn crate::tui::dashboard::TargetReader>,
    ) -> Self {
        self.target_reader = Some(reader);
        self
    }

    /// The open target screen's frame, under the dashboard's header.
    fn target_lines(&mut self, now_ms: u64, cols: u16, rows: u16) -> Option<Vec<Line<'static>>> {
        let parts = self.title_parts(now_ms);
        let title = parts.title();
        let ended = self.ended_notice(now_ms).map(|(notice, _)| notice);
        let inputs = crate::tui::dashboard::TargetInputs {
            model: &self.state.dash,
            waits: &self.state,
            redact: &self.state.redact,
            now_ms: self.clock_at(now_ms),
            detach: matches!(self.role, Role::Attached { .. }),
            ended: ended.as_deref(),
        };
        let target = self.target.as_mut()?;
        Some(target.frame(&title, &inputs, cols, rows))
    }

    /// Redact `redact`'s paths (heph's home) from the error text this view
    /// draws.
    pub fn with_redact(mut self, redact: crate::tui::text::Redact) -> Self {
        self.state.set_redact(redact);
        self
    }

    /// The prompt row above the line while a request is pending, `None`
    /// when none is.
    fn approval_prompt(&self, now_ms: u64) -> Option<Line<'static>> {
        let (addr, pending) = self.approval_pending()?;
        Some(approval_prompt_row(
            self.glyph(now_ms),
            &addr,
            pending,
            matches!(self.role, Role::Live { .. }),
        ))
    }

    /// The open approval view's frame, under the dashboard's header.
    fn approval_lines(&mut self, now_ms: u64, cols: u16, rows: u16) -> Option<Vec<Line<'static>>> {
        self.approval.as_ref()?;
        let glyph = self.glyph(now_ms);
        let queue = self.approval_queue();
        self.sync_approvals_with(&queue, Some(glyph));
        let parts = self.title_parts(now_ms);
        let title = parts.title();
        let gauges = self.state.dash.gauges();
        let inputs = crate::tui::dashboard::approval::ApprovalInputs {
            title: &title,
            gauges: &gauges,
            queue: &queue,
            glyph,
            now_ms,
        };
        Some(self.approval.as_mut()?.frame(&inputs, cols, rows))
    }
}

impl TUIAppView for TuiProgressView {
    fn apply(&mut self, ev: &BuildEvent) {
        self.state.apply(ev);
        self.model.apply(ev);
    }

    fn session_header(&self) -> crate::tui::session::SessionHeader {
        crate::tui::session::SessionHeader {
            kind: self.model.session_kind(),
            label: self.model.label(),
        }
    }

    fn name_lock_holders(&mut self, names: HolderNames) {
        self.state.name_lock_holders(names);
    }

    fn quit_while_running(&mut self) {
        match &self.role {
            Role::Attached { detach, .. } => detach(),
            // A run of this process: `q` does nothing, Ctrl-C cancels.
            Role::Live { .. } => {}
        }
    }

    fn quits_from_any_screen(&self) -> bool {
        matches!(self.role, Role::Attached { .. })
    }

    fn pending_approval(&self) -> Option<crate::tui::session::ApprovalPrompt> {
        self.approval_center()
            .and_then(crate::tui::approval::ApprovalCenter::prompt)
    }

    fn approval_standing(&self) -> Option<crate::tui::session::ApprovalStanding> {
        match &self.role {
            Role::Live { approval } => approval.as_ref().and_then(|c| c.standing()),
            Role::Attached { feed, .. } => feed.approval_standing(),
        }
    }

    fn rows(&self, _term_height: u16) -> u16 {
        // The line, the approval prompt above it while one is pending, and
        // an attached view's ended notice once its session is over. The
        // dashboard is drawn on the alternate screen, never here.
        1 + u16::from(self.approval_pending().is_some()) + u16::from(self.session_end().is_some())
    }

    fn full_screen(&self) -> bool {
        self.dashboard_up() || self.approval.is_some()
    }

    fn render_full(&mut self, now_ms: u64, cols: u16, rows: u16) -> Vec<Line<'static>> {
        // The approval view overlays whichever screen opened it.
        let mut lines = match self.approval_lines(now_ms, cols, rows) {
            Some(lines) => lines,
            None => match self.target_lines(now_ms, cols, rows) {
                Some(lines) => lines,
                None => self.dashboard_lines(now_ms, cols, rows),
            },
        };
        // An armed stop takes the hint row, the last on every full screen.
        if let Some(prompt) = self.stop_arm.prompt(now_ms)
            && let Some(last) = lines.last_mut()
        {
            *last = crate::tui::dashboard::chrome::hint_line(
                &prompt,
                usize::from(cols),
                ratatui::style::Style::default().fg(ratatui::style::Color::Yellow),
            );
        }
        lines
    }

    fn ctrl_c(
        &mut self,
        now_ms: u64,
        finished: bool,
        stopping: bool,
    ) -> crate::tui::stop_arm::CtrlC {
        let at = crate::tui::stop_arm::Press {
            full_screen: self.full_screen(),
            attached: matches!(self.role, Role::Attached { .. }),
            finished: finished || self.finished_at_ms.is_some(),
            stopping,
        };
        self.stop_arm.press(at, now_ms)
    }

    fn disarm_stop(&mut self) {
        self.stop_arm.disarm();
    }

    fn pin_dashboard(&mut self) {
        if self.model.has_dashboard() {
            self.dashboard_open = true;
            self.pinned = true;
        }
    }

    fn screen_key(&mut self, key: crate::tui::app::ScreenKey) {
        use crate::tui::app::ScreenKey;
        if let Some(a) = self.approval.as_mut() {
            // Only movement within the notice. `n`/`N` never get here: in this
            // view they decide the request, and the caller handles them.
            match key {
                ScreenKey::PageUp => a.scroll(-a.page()),
                ScreenKey::PageDown => a.scroll(a.page()),
                ScreenKey::Top => a.scroll(isize::MIN),
                ScreenKey::Bottom => a.scroll(isize::MAX),
                ScreenKey::Follow | ScreenKey::Wrap | ScreenKey::Next | ScreenKey::Prev => {}
            }
            return;
        }
        if let Some(t) = self.target.as_mut() {
            let _bound = t.key(key, &self.state.redact);
        }
    }

    fn selection_doc(
        &mut self,
        at: ratatui::layout::Position,
    ) -> Option<crate::tui::app::SelectDoc> {
        // The approval view overlays whichever screen opened it.
        if let Some(a) = self.approval.as_mut() {
            return a.selection_doc(at);
        }
        if !self.dashboard_up() {
            return None;
        }
        self.target.as_mut()?.selection_doc(at, &self.state.redact)
    }

    fn selection_scrolled(&mut self, top: usize) {
        if let Some(a) = self.approval.as_mut() {
            a.scroll_to(top);
        } else {
            let up = self.dashboard_up();
            if let Some(t) = self.target.as_mut().filter(|_| up) {
                t.scroll_to(top);
            }
        }
    }

    fn mouse(&mut self, input: crate::tui::app::MouseInput) {
        use crate::tui::app::MouseInput;
        use crate::tui::dashboard::approval::ApprovalClick;
        use crate::tui::dashboard::{ListHit, TargetClick, WHEEL_ROWS};
        // In the approval view, a click acts on the breadcrumb and the notice
        // tabs only. No click decides a request.
        if let Some(a) = self.approval.as_mut() {
            match input {
                MouseInput::Click { col, row } => {
                    if a.click(col, row) == ApprovalClick::Back {
                        self.approval = None;
                    }
                }
                MouseInput::Wheel { down, .. } => a.wheel(down),
            }
            return;
        }
        if !self.dashboard_up() {
            return;
        }
        self.sync_approvals(None);
        match (input, self.target.as_mut()) {
            (MouseInput::Click { col, row }, Some(t)) => {
                if t.click(col, row) == TargetClick::Back {
                    self.back_to_main();
                }
            }
            (MouseInput::Wheel { down, .. }, Some(t)) => t.wheel(down),
            // A ✦ row opens its approval view, as Enter does; it never
            // decides.
            (MouseInput::Click { col, row }, None) => {
                match self.list.hit(col, row) {
                    Some(ListHit::Tab(tab)) => self.list.set_tab(tab),
                    // A second click on the selected row opens it, like
                    // enter, however long after the first.
                    Some(ListHit::Row(id)) if self.list.selected() == Some(id) => {
                        self.open_selected(false);
                    }
                    Some(ListHit::Row(id)) => self.list.select(id),
                    None => {}
                }
            }
            (MouseInput::Wheel { down, .. }, None) => {
                let delta = if down { WHEEL_ROWS } else { -WHEEL_ROWS };
                self.list.wheel(&self.state.dash, delta);
            }
        }
    }

    fn scroll(&mut self, delta: i32) {
        if let Some(a) = self.approval.as_mut() {
            a.scroll(isize::try_from(delta).unwrap_or(0));
        } else if let Some(t) = self.target.as_mut() {
            t.scroll(isize::try_from(delta).unwrap_or(0));
        } else if self.dashboard_up() {
            let delta = isize::try_from(delta).unwrap_or(0);
            self.sync_approvals(None);
            self.list.select_move(&self.state.dash, delta);
        }
    }

    fn tab(&mut self, forward: bool) {
        if let Some(a) = self.approval.as_mut() {
            a.cycle_notice(forward);
        } else if let Some(t) = self.target.as_mut() {
            t.cycle_tab(forward);
        } else if self.dashboard_up() {
            self.sync_approvals(None);
            self.list.cycle_tab(forward);
        } else if self.model.has_dashboard() {
            // From the line, either direction opens the dashboard; a command
            // with no dashboard has nothing to open.
            self.dashboard_open = true;
        }
    }

    fn toggle_scope(&mut self) {
        // The dashboard's list only: the line always counts the matched
        // targets.
        if !self.dashboard_up() || self.target.is_some() || self.approval.is_some() {
            return;
        }
        self.list.scope = match self.list.scope {
            CountScope::Matched => CountScope::All,
            CountScope::All => CountScope::Matched,
        };
    }

    fn is_on_main_view(&self) -> bool {
        !self.full_screen()
    }

    fn has_active_filter(&self) -> bool {
        if self.approval.is_some() {
            return false;
        }
        match &self.target {
            Some(t) => t.has_search(),
            None => self.list.is_editing() || !self.list.filter().is_empty(),
        }
    }

    fn back_to_main(&mut self) {
        // From the approval view, go back to the screen that opened it; the
        // request stays pending. From a target screen, go to the list. From
        // the list, go to the line.
        if self.approval.take().is_some() {
            return;
        }
        if self.target.take().is_none() {
            self.dashboard_open = false;
        }
    }

    fn open_selected(&mut self, log: bool) {
        if !self.dashboard_up() || self.approval.is_some() {
            return;
        }
        if let Some(t) = &mut self.target {
            // Enter on an open target screen: expand a folded output group.
            if !log {
                t.enter();
            }
            return;
        }
        self.sync_approvals(None);
        if let Some(id) = self.list.selected() {
            // A ✦ row: Enter opens its approval view, on that request.
            if !log && let Some(seq) = self.list.approval_of(id).map(|a| a.seq) {
                let _opened = self.open_approval(Some(seq));
                return;
            }
            self.target = Some(crate::tui::dashboard::TargetScreen::open(
                &self.state.dash,
                id,
                log,
                self.target_reader.clone(),
            ));
        }
    }

    // The approval view acts on the run only in a live view: an attached
    // view opens it read-only on the recorded queue, and decides nothing.
    fn approval_open(&mut self) -> bool {
        self.approval.is_none() && self.open_approval(None)
    }

    fn in_approval_view(&self) -> bool {
        self.approval.is_some()
    }

    // Only the run's own queue rings. A viewer has no queue
    // (`approval_center`), and the terminal that runs the build already rang.
    fn take_approval_bell(&mut self) -> Option<crate::tui::approval::ApprovalAlert> {
        let (seq, alert) = self.approval_center()?.newest_since(self.bell_through)?;
        self.bell_through = seq;
        Some(alert)
    }

    fn approval_decide(&mut self, decide: crate::tui::app::Decide, now_ms: u64) {
        use crate::tui::app::Decide;
        use crate::tui::session::ApprovalStanding;
        let Some(screen) = self.approval.as_mut() else {
            return;
        };
        let Some(center) = (match &self.role {
            Role::Live { approval } => approval.as_ref(),
            Role::Attached { .. } => None,
        }) else {
            return;
        };
        // A decision acts only after the request has been on screen for a short
        // time. A key pressed before that is dropped, not kept for later.
        if !screen.armed(now_ms) {
            return;
        }
        let seq = screen.seq();
        // The center prints each decision's scrollback line; the view only
        // shows it in its header.
        let approved = match decide {
            Decide::Approve | Decide::Reject => {
                let approve = decide == Decide::Approve;
                center
                    .respond(seq, approve, screen.read_names())
                    .map(|d| d.approved)
            }
            Decide::ApproveAll | Decide::RejectAll => {
                let standing = if decide == Decide::ApproveAll {
                    ApprovalStanding::Approve
                } else {
                    ApprovalStanding::Reject
                };
                center
                    .set_standing(seq, standing)
                    .into_iter()
                    .find(|d| d.seq == seq)
                    .map(|d| d.approved)
            }
        };
        if let Some(approved) = approved {
            screen.decided(approved, now_ms);
        }
    }

    fn advance(&mut self, now_ms: u64) {
        if self.approval.is_none() {
            return;
        }
        // A viewer's request leaves the queue when the run's terminal
        // decides it: the view moves on as a live one does.
        let queue = self.approval_queue();
        let Some(screen) = self.approval.as_mut() else {
            return;
        };
        if !screen.advance(now_ms, &queue) {
            self.approval = None;
        }
    }

    fn is_searching(&self) -> bool {
        if self.approval.is_some() {
            return false;
        }
        match &self.target {
            Some(t) => t.is_searching(),
            None => self.list.is_editing(),
        }
    }

    fn search_start(&mut self) {
        // A target screen searches its log; the dashboard filters its list;
        // the line and the approval view have neither.
        if self.approval.is_some() {
            return;
        }
        if let Some(t) = self.target.as_mut() {
            t.search_start();
        } else if self.dashboard_up() {
            self.list.filter_start();
        }
    }

    fn search_input(&mut self, c: char) {
        match self.target.as_mut() {
            Some(t) => t.search_input(c),
            None => self.list.filter_input(c),
        }
    }

    fn search_backspace(&mut self) {
        match self.target.as_mut() {
            Some(t) => t.search_backspace(),
            None => self.list.filter_backspace(),
        }
    }

    fn search_cancel(&mut self) {
        match self.target.as_mut() {
            Some(t) => t.search_cancel(),
            None => {
                let _had = self.list.escape();
            }
        }
    }

    fn search_confirm(&mut self) {
        // Leave input mode but keep the filter (or the search).
        match self.target.as_mut() {
            Some(t) => t.search_confirm(&self.state.redact),
            None => self.list.filter_confirm(),
        }
    }

    /// The line, and above it the approval prompt row while a request is
    /// pending. `height` is the rows [`Self::rows`] asked for.
    fn render(&self, spinner: &str, now_ms: u64, width: u16, _height: u16) -> Vec<Line<'static>> {
        let mut lines: Vec<Line<'static>> = Vec::with_capacity(2);
        lines.extend(self.approval_prompt(now_ms));
        lines.extend(self.ended_row(now_ms, width));
        lines.push(self.line(spinner, now_ms, width, true));
        lines
    }

    fn hold_after_finish(&self) -> bool {
        // A finished run exits by itself only from the line. An open dashboard
        // stays until the user leaves, because closing it would lose their
        // place. With `--dashboard` every screen stays. A viewer stays on
        // every screen after its session ended, and says how it ended, until
        // `q` or Ctrl-C. A viewer that detached (`q` while the session ran) or
        // never saw the end leaves at once.
        match &self.role {
            Role::Attached { feed, .. } => feed.ended().is_some(),
            Role::Live { .. } => self.full_screen() || self.pinned,
        }
    }

    fn set_stopped(&mut self) {
        self.stopped = true;
    }

    fn stopped(&self) -> bool {
        self.stopped
    }

    fn set_finished(&mut self, at_ms: u64) {
        // Stop the elapsed clock at the finish instant, because the view can
        // keep rendering after it. A viewer uses the instant the run's own
        // summary recorded, and says "stopped" if that summary did. For a lost
        // session it uses the last thing the session recorded, not the moment
        // the viewer found it gone.
        let at = match &self.role {
            Role::Attached { feed, .. } => {
                self.stopped |= feed.stopped();
                feed.finished_at_ms()
                    .or_else(|| feed.ended().map(|end| end.at_ms))
                    .unwrap_or(at_ms)
            }
            Role::Live { .. } => at_ms,
        };
        self.finished_at_ms = Some(at);
        // Nothing is left to stop, so drop a pending stop prompt.
        self.stop_arm.disarm();
    }

    /// The final report: the elapsed clock and the header's summary segment. It
    /// goes to stderr, not to the log sink, so it stays on screen after the
    /// inline viewport closes. The failure registry renders the failures of
    /// single targets. Nothing is printed when the header's segment is empty
    /// (inspect/query, or a gc that did nothing), unless the run was stopped.
    fn last_render(&self) {
        if let Some(line) = self.final_line_in(crate::tui::color::stderr_color_enabled()) {
            use std::io::Write;
            let mut err = std::io::stderr().lock();
            // Stale entries first, so the final line stays the last one.
            for stale in self.state.stale_lines() {
                drop(writeln!(err, "{stale}"));
            }
            for cache in self.state.cache_credential_lines() {
                drop(writeln!(err, "{cache}"));
            }
            drop(writeln!(err, "{line}"));
        }
    }
}

/// One line the CI view would log, and whether it is a warning.
///
/// It is a value, not logged in place, so a test can check without a subscriber
/// that a warm cache gives no line. Such a line would appear once per target in
/// a CI log.
#[derive(Debug, Clone, PartialEq, Eq)]
pub(crate) struct Note {
    pub(crate) text: String,
    pub(crate) warn: bool,
}

impl Note {
    fn log(&self) {
        if self.warn {
            tracing::warn!("{}", self.text);
        } else {
            tracing::info!("{}", self.text);
        }
    }
}

/// The line for a snapshot restored at another path than where it was produced.
/// It names the command that explains it, so a person or an agent can act on it
/// at once.
pub(crate) fn path_mismatch_note(scratch: &str) -> String {
    format!(
        "scratch {scratch}: restored at a different path than it was produced at \
         — a path-sensitive cache will be inert. \
         See `heph tool scratch head {scratch}`"
    )
}

/// The line for one finished prepare, or `None` when there is nothing to
/// report, which is the usual case.
pub(crate) fn prepare_note(
    scratch: &str,
    outcome: &str,
    bytes: u64,
    error: Option<&str>,
) -> Option<Note> {
    let (text, warn) = match (error, outcome) {
        (Some(err), _) => (
            format!("scratch {scratch}: could not prepare ({err})"),
            true,
        ),
        // A warm cache is the usual case, and a cold one is a normal first run.
        // Neither needs an action, so neither has a line.
        (None, "" | "warm" | "cold") => return None,
        (None, "pulled") => (
            format!(
                "scratch {scratch}: pulled {} from the remote",
                human_bytes(bytes)
            ),
            false,
        ),
        (None, "seeded") => (
            format!("scratch {scratch}: seeded from a fallback scope"),
            false,
        ),
        (None, "dropped_over_max") => (
            format!("scratch {scratch}: over its max_size — dropped whole, this build runs cold"),
            true,
        ),
        (None, "audit") => (
            format!("scratch {scratch}: --no-scratch, running against an empty cache"),
            false,
        ),
        // An outcome from a host newer than this build is printed as it is.
        // `outcome` is a string, not an enum, so that a person can read a word
        // this build does not know.
        (None, other) => (format!("scratch {scratch}: {other}"), false),
    };
    Some(Note { text, warn })
}

/// The line for a plugin asset's download that goes wrong. `downloads` is the
/// fold of the events before this one. A failure has a line only when no target
/// waited for the download, because a waiting target's own failure reports it.
/// The start and the progress of a download have no line, and neither does a
/// download whose start was not seen.
fn download_note(
    downloads: &crate::tui::dashboard::downloads::Downloads,
    kind: &BuildEventKind,
) -> Option<Note> {
    use crate::tui::text::clean_inline;
    let text = match kind {
        BuildEventKind::PluginAssetDownloadRetry {
            id,
            attempt,
            wait_ms,
            reason,
        } => {
            let name = downloads.get(*id)?.name();
            let reason = clean_inline(reason);
            let wait = std::time::Duration::from_millis(*wait_ms);
            let wait = hcore::units::human_duration(wait);
            format!("downloading {name}: attempt {attempt} failed ({reason}), retrying in {wait}")
        }
        BuildEventKind::PluginAssetDownloadEnd {
            id,
            outcome: hcore::events::DownloadOutcome::Failed,
            error,
            ..
        } => {
            let d = downloads.get(*id).filter(|d| !d.had_waiter())?;
            let why = error.as_deref().unwrap_or("no reason given");
            format!("downloading {} failed: {}", d.name(), clean_inline(why))
        }
        _ => return None,
    };
    Some(Note { text, warn: true })
}

/// A root failure's block in the CI log, printed the moment it fails, in the
/// failure report's words (`src/commands/errors/report.rs`):
///
/// ```text
/// ✗ //web:lint · exit status: 1
///   │ web/a.ts:14:3  error  'useState' is defined but never used
///   full log: /home/u/.heph/failures/…/log.txt
///   log: heph log //web:lint
/// ```
///
/// The block has these parts, in this order:
///
/// - The header names the exit status or the timeout, as the report's block
///   header does. A failure with neither shows its error as a body row.
/// - What [`tail_rows`] shows of the log tail, at most `log_lines` lines: a
///   pointer when the tail streamed to a terminal, else its last lines after a
///   row that counts the earlier ones. The tail comes from the event, so no
///   file is read here. Each line goes through [`escape_log_tail`] and is
///   redacted. SGR codes are escaped too, because the block is logged through
///   `tracing`, whose formatter escapes every ESC.
/// - The last rows of the CI box ([`left_behind_rows_in`]), from what the event
///   says the run left behind. The block replaces the box, which the end of the
///   run then does not print.
///
/// There is no trailing newline: the log line adds one.
///
/// [`left_behind_rows_in`]: crate::tui::failure_rows::left_behind_rows_in
/// [`tail_rows`]: crate::tui::failure_rows::tail_rows
/// [`escape_log_tail`]: crate::tui::text::escape_log_tail
#[expect(clippy::too_many_arguments, reason = "the event's fields, one for one")]
fn live_failure_block(
    addr: &str,
    error: &str,
    exit_status: Option<&str>,
    timed_out: Option<&hcore::events::TimedOutData>,
    tail: Option<&hcore::events::LogTailData>,
    left_behind: Option<&hcore::events::LeftBehindData>,
    (path, file): (&[String], bool),
    log_lines: usize,
    redact: &crate::tui::text::Redact,
) -> String {
    use crate::tui::failure_rows::{reached_by_rows, tail_rows};
    use crate::tui::text::{clean_inline, escape_log_tail, expand_tabs, sanitize_log};
    let row = |line: &str| expand_tabs(&redact.apply(line)).into_owned();

    let mut out = format!("✗ {}", clean_inline(addr));
    let mut body: Vec<String> = Vec::new();
    if let Some(t) = timed_out {
        out.push_str(" · timed out after ");
        out.push_str(&hcore::units::format_duration(
            std::time::Duration::from_millis(t.timeout_ms),
        ));
        out.push_str(" (its timeout)");
    } else if let Some(status) = exit_status {
        out.push_str(" · ");
        out.push_str(clean_inline(status).trim_end());
    } else {
        body.extend(sanitize_log(error.as_bytes()).lines().map(row));
    }
    // How the request reached the culprit, as the report's body says it.
    body.extend(reached_by_rows(path, file));
    if log_lines > 0
        && let Some(tail) = tail
    {
        let shown = tail_rows(
            addr,
            &tail.text,
            tail.start_line,
            tail.streamed,
            left_behind.is_some_and(crate::tui::failure_rows::log_readable),
            log_lines,
        );
        body.extend(
            shown
                .note
                .as_deref()
                .map(|note| clean_inline(note).into_owned()),
        );
        body.extend(escape_log_tail(shown.shown, false).lines().map(row));
    }
    for line in &body {
        out.push_str("\n  │ ");
        out.push_str(line);
    }
    out
}

/// The tail of the slot log that an end with no record names, at most `lines`
/// lines. It is read once, when the block prints
/// ([`hcore::failure_log::read_tail`]). It is empty when the end names no log
/// or the slot holds none. The slot is read with the fill id of the end, so
/// the log of a newer run is never shown as this one's. The end from an older
/// host has no fill id, and any log in its slot is shown.
fn slot_tail(
    left_behind: Option<&hcore::events::LeftBehindData>,
    lines: usize,
) -> Option<hcore::events::LogTailData> {
    let left = left_behind?;
    let path = left.log_path.clone()?;
    if lines == 0 {
        return None;
    }
    let log = hcore::events::LogRef {
        path: Some(path),
        fill_id: left.log_fill_id.clone(),
        ..Default::default()
    };
    let tail = hcore::failure_log::read_tail(&log, lines, hcore::failure_log::TAIL_MAX_BYTES)?;
    Some(hcore::events::LogTailData {
        text: tail.text,
        start_line: tail.start_line,
        streamed: false,
    })
}

/// `block` followed by the last rows of the CI box, so the end of the run does
/// not have to print the box. The paths are not redacted, because the user
/// opens them and runs the commands; the box prints them whole too. `ctx` gives
/// what failed after the exit the same words as the box.
fn with_left_behind(
    mut block: String,
    addr: &str,
    left_behind: Option<&hcore::events::LeftBehindData>,
    ctx: &crate::tui::failure_report::RenderCtx,
) -> String {
    if let Some(left) = left_behind {
        let rows = crate::tui::failure_rows::left_behind_rows_in(
            addr,
            left,
            true,
            crate::tui::failure_rows::LogRow::Show(None),
            |s| crate::tui::text::message(s, &ctx.redact, &ctx.rel).into_owned(),
        );
        if !rows.is_empty() {
            block.push('\n');
            block.push_str(rows.trim_end_matches('\n'));
        }
    }
    block
}

/// The [`CIAppView`] that commands use as their `ci_view`. It has no header
/// line and no line per execute. It prints notices the reader must act on, a
/// block for each root failure as it fails, and a last line for the run.
pub struct CiProgressView {
    core: ProgressCore,
    /// Scratch caches whose first wait was already logged.
    ///
    /// Hundreds of targets can wait for one `exclusive` cache. Without this
    /// set, a GitHub log gets as many identical lines. The first line names the
    /// problem, and [`finish`](CIAppView::finish) reports the total wait.
    scratch_wait_announced: HashSet<String>,
    /// The user stopped the run ([`CIAppView::set_stopped`]): the summary
    /// line starts `stopped · `, as the TUI's final line does.
    stopped: bool,
    /// How many of a root failure's last log lines it prints the moment it
    /// fails (`--log-lines`).
    log_lines: usize,
    /// Root failures already printed. Two `ResultEnd`s can carry the same
    /// address, and then only the first prints a block. Keyed by the typed
    /// address the end (or a `FileFailed`'s `entry`) carries, never by its text.
    failures_printed: HashSet<hcore::events::Addr>,
    /// Where a failure's box is written, as one write
    /// ([`CIAppView::set_sink`]). `None` writes it through `tracing`: no
    /// backend drives the view, as in `session attach` and in unit tests.
    sink: Option<crate::tui::log_sink::LogSink>,
    /// The workspace a box names paths relative to and reads its excerpts
    /// from ([`Self::with_workspace`]).
    workspace: Option<(std::path::PathBuf, crate::tui::text::WorkspaceRel)>,
    /// The culprits whose box was printed, in print order (an address, or the
    /// file that did not evaluate). The totals line names them.
    culprits: Vec<String>,
    /// Matched targets whose `skipped:` line was printed, so each has one.
    /// Keyed by the typed address the end carries.
    skipped_printed: HashSet<hcore::events::Addr>,
}

/// `heph run --log-lines`' default: how many tail lines a failure prints live
/// when the command has no such flag. The same as `Engine::DEFAULT_LOG_TAIL_LINES`,
/// which this crate cannot name.
const DEFAULT_LOG_LINES: usize = 1000;

impl CiProgressView {
    pub fn new(label: impl Into<String>) -> Self {
        Self {
            core: ProgressCore::new(label),
            scratch_wait_announced: HashSet::new(),
            stopped: false,
            log_lines: DEFAULT_LOG_LINES,
            failures_printed: HashSet::new(),
            sink: None,
            workspace: None,
            culprits: Vec::new(),
            skipped_printed: HashSet::new(),
        }
    }

    /// Whether the end of the run logs the `matched N targets` and progress
    /// summary lines. The summary never follows an error report. A failure
    /// prints its box as it fails, so a run with a failure has no summary. A
    /// pure read (`inspect`, `query`) has no build activity, and its all-zero
    /// summary would say nothing.
    fn prints_summary(&self) -> bool {
        self.core.state.has_activity() && self.core.state.errored == 0 && self.culprits.is_empty()
    }

    /// Print a line of the view's own (a `skipped:` or totals line). It goes
    /// through the sink when there is one, as the boxes do.
    fn print_line(&self, text: &str) {
        match &self.sink {
            Some(sink) => sink.write_diagnostic(&format!("{text}\n")),
            None => tracing::info!("{text}"),
        }
    }

    /// Draw failures' boxes against the workspace at `root`: paths under it are
    /// relative, and excerpts are read from it. This call reads the filesystem
    /// once.
    #[must_use]
    pub fn with_workspace(mut self, root: &std::path::Path) -> Self {
        self.workspace = Some((
            root.to_path_buf(),
            crate::tui::text::WorkspaceRel::workspace(root),
        ));
        self
    }

    /// The live box's context: line mode, never wrapped (a CI log), the
    /// view's `--log-lines` and redaction.
    fn render_ctx(&self) -> crate::tui::failure_report::RenderCtx {
        crate::tui::failure_report::RenderCtx {
            rel: self
                .workspace
                .as_ref()
                .map(|(_, rel)| rel.clone())
                .unwrap_or_default(),
            redact: self.core.state.redact.clone(),
            source_root: self.workspace.as_ref().map(|(root, _)| root.clone()),
            width: None,
            color: crate::tui::color::stderr_color_enabled(),
            log_lines: self.log_lines,
            mode: crate::tui::failure_report::RenderMode::Line,
        }
    }

    /// Write `text`, a failure's whole box, as one write to the sink. The
    /// sink's lock is held for all of it, so no line that another thread logs
    /// ends up inside the box.
    fn print_box(&self, text: &str) {
        let text = text.trim_end_matches('\n');
        if text.is_empty() {
            return;
        }
        match &self.sink {
            Some(sink) => sink.write_diagnostic(&format!("{text}\n")),
            None => tracing::error!("{text}"),
        }
    }

    /// Print `n` tail lines per root failure instead of [`DEFAULT_LOG_LINES`].
    #[must_use]
    pub fn with_log_lines(mut self, n: usize) -> Self {
        self.log_lines = n;
        self
    }

    /// Redact `redact` (heph's home) from every error text and log line.
    #[must_use]
    pub fn with_redact(mut self, redact: crate::tui::text::Redact) -> Self {
        self.core.state.set_redact(redact);
        self
    }

    /// The summary line [`CIAppView::finish`] logs last.
    fn summary_line(&self) -> String {
        let summary = self.core.state.summary();
        if self.stopped {
            format!("stopped · {summary}")
        } else {
            summary
        }
    }
}

impl CIAppView for CiProgressView {
    fn session_header(&self) -> crate::tui::session::SessionHeader {
        crate::tui::session::SessionHeader {
            kind: crate::tui::session::HeaderKind::Build,
            label: self.core.label.clone(),
        }
    }

    fn name_lock_holders(&mut self, names: HolderNames) {
        self.core.state.name_lock_holders(names);
    }

    fn failures_printed(&self) -> HashSet<hcore::events::Addr> {
        self.failures_printed.clone()
    }

    fn set_sink(&mut self, sink: crate::tui::log_sink::LogSink) {
        self.sink = Some(sink);
    }

    // There is no `begin`, so the run prints no "Running …" header line. In a
    // log, the line above already shows the command. The session has the label.

    /// The start of an execute logs nothing: a busy build would print too many
    /// lines, and the summary counts the targets. Only what the reader must act
    /// on or understand (lock waits, scratch notices, failures) has a line.
    fn apply(&mut self, ev: &BuildEvent) {
        match &ev.kind {
            // Admission waits have no line here, because a busy build has too
            // many. The live views (the TUI's Pending tab, the GHA live report)
            // show them as they happen.
            BuildEventKind::ResultLockWaitStart {
                addr,
                holder_pid,
                in_use_by_readers,
            } => {
                let holder = match LockHolder::of(*holder_pid, *in_use_by_readers) {
                    LockHolder::Pid(pid) => format!("held by {}", self.core.state.holder(pid)),
                    LockHolder::Readers => "in use".to_string(),
                    LockHolder::Unknown => "holder unknown".to_string(),
                };
                tracing::info!("waiting on result lock for {addr} ({holder})");
            }
            // Only the first waiter of each cache: see `scratch_wait_announced`.
            BuildEventKind::ScratchLockWaitStart {
                scratch,
                access,
                holder_pid,
                ..
            } if self.scratch_wait_announced.insert(scratch.clone()) => match holder_pid {
                Some(pid) => tracing::info!(
                    "waiting on scratch {scratch}, held by {}",
                    self.core.state.holder(*pid)
                ),
                None => tracing::info!(
                    "waiting on scratch {scratch} ({access}); \
                     targets sharing it run one at a time"
                ),
            },
            // On a new CI runner a pull can take minutes, and there is no tty to
            // show it. A `warm` outcome has no line.
            BuildEventKind::ScratchPrepareEnd {
                scratch,
                outcome,
                bytes,
                path_mismatch,
                error,
                ..
            } => {
                if *path_mismatch {
                    tracing::warn!("{}", path_mismatch_note(scratch));
                }
                if let Some(note) = prepare_note(scratch, outcome, *bytes, error.as_deref()) {
                    note.log();
                }
            }
            BuildEventKind::PluginAssetDownloadRetry { .. }
            | BuildEventKind::PluginAssetDownloadEnd { .. } => {
                if let Some(note) = download_note(self.core.state.dash.downloads(), &ev.kind) {
                    note.log();
                }
            }
            // A root failure prints its block as it fails. Otherwise a CI log
            // says why only after the whole build. A failure that a dependency
            // caused prints nothing, because the root's block explains it. A
            // stop prints nothing, because Ctrl-C is not a failure.
            BuildEventKind::ResultEnd {
                addr,
                error: Some(error),
                upstream_of: None,
                // Set beside `upstream_of` or on a duplicate end, both of
                // which this arm rules out.
                upstream_file: _,
                path,
                exit_status,
                // `exit_status` already names it.
                exit_code: _,
                log_tail,
                timed_out,
                cancelled: false,
                // An end that lost the culprit's claim prints nothing. The
                // announcing one has the block, so each culprit has one box.
                duplicate: false,
                left_behind,
                failure,
            } if !self.failures_printed.contains(addr) => {
                self.failures_printed.insert(addr.clone());
                // With a record, this is the box that the end of the run would
                // draw. Some ends have no record: those of an older host, and
                // that of a cycle. Their block is built from the end's own
                // fields, with the address as its header. Its tail is the one
                // an older host sent, else the slot log that the end names.
                let block = match failure {
                    // When a process fails while its output streams, the CLI's
                    // wrapper prints one line right after that output. No box
                    // is printed then, only what failed after the exit. The
                    // target is still a culprit for the totals.
                    Some(rec) => {
                        crate::tui::failure_report::render_failure(rec, &self.render_ctx())
                    }
                    None => with_left_behind(
                        live_failure_block(
                            &addr.format(),
                            error,
                            exit_status.as_deref(),
                            timed_out.as_ref(),
                            log_tail
                                .clone()
                                .or_else(|| slot_tail(left_behind.as_deref(), self.log_lines))
                                .as_ref(),
                            left_behind.as_deref(),
                            (path, false),
                            self.log_lines,
                            &self.core.state.redact,
                        ),
                        &addr.format(),
                        left_behind.as_deref(),
                        &self.render_ctx(),
                    ),
                };
                self.print_box(&block);
                self.culprits.push(addr.format());
            }
            // A source file that did not evaluate: its block, once, headed by
            // the file (it is not a target).
            BuildEventKind::FileFailed {
                file,
                entry,
                error,
                path,
                failure,
            } if !self.failures_printed.contains(entry) => {
                self.failures_printed.insert(entry.clone());
                let block = match failure {
                    Some(rec) => crate::tui::failure_report::render_box(rec, &self.render_ctx()),
                    None => live_failure_block(
                        file,
                        error,
                        None,
                        None,
                        None,
                        None,
                        (path, true),
                        self.log_lines,
                        &self.core.state.redact,
                    ),
                };
                self.print_box(&block);
                self.culprits.push(file.clone());
            }
            // A target the user asked for did not run, because a culprit it
            // depends on failed. As it ends, it prints one line that names the
            // culprit. A dependency that did not run for the same reason prints
            // nothing: the culprit's box and the totals line explain it.
            BuildEventKind::ResultEnd {
                addr,
                error: Some(_),
                upstream_of,
                upstream_file,
                cancelled: false,
                duplicate,
                ..
            } if (upstream_of.is_some() || (*duplicate && upstream_file.is_some()))
                && !self.skipped_printed.contains(addr)
                && self.core.state.is_matched(&addr.format()) =>
            {
                if let Some(root) = upstream_file.as_deref().or(upstream_of.as_deref()) {
                    self.skipped_printed.insert(addr.clone());
                    self.print_line(&crate::tui::failure_report::skipped_line(
                        &addr.format(),
                        root,
                    ));
                }
            }
            _ => {}
        }
        self.core.fold(ev);
    }

    fn finish(&self) {
        let summary = self.prints_summary();
        if summary && let Some(n) = self.core.state.matched_total() {
            tracing::info!("matched {n} targets");
        }
        // This number shows that the `exclusive` default made the build slow.
        // One line per cache, longest total wait first.
        for (scratch, waiters, total_ms) in self.core.state.scratch_wait_totals() {
            let total = human_elapsed(total_ms);
            tracing::info!("scratch {scratch} serialized {waiters} targets, {total} of total wait");
        }
        for line in self.core.state.stale_lines() {
            tracing::info!("{line}");
        }
        for line in self.core.state.cache_credential_lines() {
            tracing::info!("{line}");
        }
        if summary {
            tracing::info!("{}", self.summary_line());
        }
        // The run's last line, below the `skipped:` lines: which culprits
        // failed, and how many requested targets did not run because of them.
        // None when nothing failed. A run with this line has no summary, so
        // the line also says how many families the selection skipped.
        let mut totals =
            crate::tui::failure_report::totals_line(&self.culprits, self.skipped_printed.len());
        if !summary && let Some(families) = self.core.state.families_skipped_text() {
            if !totals.is_empty() {
                totals.push_str(" · ");
            }
            totals.push_str(&families);
        }
        if !totals.is_empty() {
            self.print_line(&totals);
        }
    }

    fn set_stopped(&mut self) {
        self.stopped = true;
    }
}

/// CI (non-TUI) view for a cache sweep (`heph tool gc`, `heph tool clean`). It
/// folds the sweep into a [`GcHeader`] and logs one summary line at the end. The
/// line starts with the header's label, so a log shows which command it is
/// from. Single targets have no line.
pub struct GcCiView {
    header: GcHeader,
}

impl GcCiView {
    pub fn new(label: impl Into<String>) -> Self {
        Self {
            header: GcHeader::new(label),
        }
    }
}

impl CIAppView for GcCiView {
    fn begin(&self) {
        tracing::info!("{}", self.header.label());
    }

    fn session_header(&self) -> crate::tui::session::SessionHeader {
        crate::tui::session::SessionHeader {
            kind: crate::tui::session::HeaderKind::Gc,
            label: self.header.label(),
        }
    }

    fn apply(&mut self, ev: &BuildEvent) {
        self.header.apply(ev);
    }

    fn finish(&self) {
        tracing::info!("{}: {}", self.header.label(), self.header.segment());
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use hcore::events::CacheOutcomeKind;

    fn ev(at_unix_ms: u64, kind: BuildEventKind) -> BuildEvent {
        BuildEvent {
            fetch: None,
            at_unix_ms,
            kind,
        }
    }

    /// What the dashboard's blocked row and details say about `addr`'s wait.
    fn wait_detail(s: &BuildState, addr: &str) -> Option<String> {
        use crate::tui::dashboard::Waits as _;
        s.wait_words(addr, 0).map(|w| w.detail)
    }

    /// `addr`'s wait as `(PHASE, details)`, waited up to `now_ms`.
    fn wait_words_at(s: &BuildState, addr: &str, now_ms: u64) -> Option<(String, String)> {
        use crate::tui::dashboard::Waits as _;
        s.wait_words(addr, now_ms).map(|w| (w.phase, w.detail))
    }

    #[test]
    fn lock_wait_shown_with_holder_pid_then_cleared_on_end() {
        let mut s = BuildState::new();
        s.apply(&ev(
            0,
            BuildEventKind::ResultLockWaitStart {
                addr: "//pkg:a".into(),
                holder_pid: Some(4242),
                in_use_by_readers: false,
            },
        ));
        assert_eq!(
            wait_detail(&s, "//pkg:a").as_deref(),
            Some("held by pid 4242")
        );

        // The notice disappears when the wait ends.
        s.apply(&ev(
            1,
            BuildEventKind::ResultLockWaitEnd {
                addr: "//pkg:a".into(),
            },
        ));
        assert_eq!(wait_detail(&s, "//pkg:a"), None);
    }

    /// A live session recorded under `root`, owned by this test process.
    fn live_session(root: &std::path::Path) -> crate::tui::session::Session {
        crate::tui::session::Session::open(
            &crate::tui::session::SessionRoot::new(root),
            crate::tui::session::SessionStart::default(),
        )
        .expect("open a session")
    }

    /// Names that read sessions from `root`, with no session of their own.
    fn names_in(root: &std::path::Path) -> HolderNames {
        HolderNames::new(Some(crate::tui::session::SessionRoot::new(root)), None)
    }

    /// Fold `e` as the backend's receiver does: its holder pid is resolved
    /// first, so the fold only reads the answer.
    fn resolve_then_apply(s: &mut BuildState, e: BuildEvent) {
        if let Some(pid) = crate::tui::session::holder::event_holder_pid(&e) {
            s.holders.resolve_blocking(pid);
        }
        s.apply(&e);
    }

    fn line_text(line: &Line<'_>) -> String {
        line.spans.iter().map(|s| s.content.as_ref()).collect()
    }

    /// The lock row and the scratch row name the live session recorded for
    /// the holder's pid, and keep the pid.
    #[test]
    fn lock_waits_name_the_holding_session() {
        let root = tempfile::tempdir().expect("tempdir");
        let holder = live_session(root.path());
        let pid = std::process::id();
        let mut s = BuildState::new();
        s.name_lock_holders(names_in(root.path()));
        resolve_then_apply(&mut s, ev(0, lock_wait_start("//pkg:a", pid)));
        resolve_then_apply(
            &mut s,
            ev(
                0,
                scratch_wait("//pkg:b", "//build:c", "exclusive", Some(pid)),
            ),
        );
        let id = holder.id();
        assert_eq!(
            wait_detail(&s, "//pkg:a"),
            Some(format!("held by session {id} (pid {pid})")),
        );
        assert_eq!(
            wait_detail(&s, "//pkg:b"),
            Some(format!("held by session {id} (pid {pid})")),
        );
        holder.finish(Some(0), false);
    }

    /// The notice names only the pid when the pid has no session, an ended
    /// one, or only this process's own.
    #[test]
    fn lock_waits_name_only_the_pid_without_a_live_other_session() {
        let pid = std::process::id();
        let pid_only = Some(format!("held by pid {pid}"));
        let render = |names: HolderNames| {
            let mut s = BuildState::new();
            s.name_lock_holders(names);
            resolve_then_apply(&mut s, ev(0, lock_wait_start("//pkg:a", pid)));
            wait_detail(&s, "//pkg:a")
        };

        let empty = tempfile::tempdir().expect("tempdir");
        assert_eq!(render(names_in(empty.path())), pid_only, "no session");
        let missing = empty.path().join("absent");
        assert_eq!(render(names_in(&missing)), pid_only, "no sessions dir");
        assert_eq!(render(HolderNames::default()), pid_only, "no root");

        let ended = tempfile::tempdir().expect("tempdir");
        live_session(ended.path()).finish(Some(0), false);
        assert_eq!(render(names_in(ended.path())), pid_only, "ended session");

        let own = tempfile::tempdir().expect("tempdir");
        let session = live_session(own.path());
        let names = HolderNames::new(
            Some(crate::tui::session::SessionRoot::new(own.path())),
            Some(session.id()),
        );
        assert_eq!(render(names), pid_only, "this process's own session");
        session.finish(Some(0), false);
    }

    /// A pid is resolved before its first wait is folded, and never again: a
    /// session that appears later does not trigger a second scan.
    #[test]
    fn a_holder_pid_is_resolved_once() {
        let root = tempfile::tempdir().expect("tempdir");
        let pid = std::process::id();
        let mut s = BuildState::new();
        s.name_lock_holders(names_in(root.path()));
        resolve_then_apply(&mut s, ev(0, lock_wait_start("//pkg:a", pid)));
        let late = live_session(root.path());
        assert!(!s.holders.needs(pid), "resolved, so never scanned again");
        resolve_then_apply(&mut s, ev(1, lock_wait_start("//pkg:b", pid)));
        for addr in ["//pkg:a", "//pkg:b"] {
            assert_eq!(
                wait_detail(&s, addr),
                Some(format!("held by pid {pid}")),
                "{addr}"
            );
        }
        late.finish(Some(0), false);
    }

    #[test]
    fn lock_wait_unknown_holder_renders_unknown() {
        let mut s = BuildState::new();
        s.apply(&ev(
            0,
            BuildEventKind::ResultLockWaitStart {
                addr: "//pkg:a".into(),
                holder_pid: None,
                in_use_by_readers: false,
            },
        ));
        assert_eq!(
            wait_detail(&s, "//pkg:a").as_deref(),
            Some("holder unknown")
        );
    }

    /// A rebuild or a delete can wait for the read locks of another command.
    /// Readers leave no pid, so the notice says that readers use the entry.
    /// "holder unknown" would make people look for a stuck lock.
    #[test]
    fn lock_wait_on_readers_says_another_command_is_using_it() {
        let mut s = BuildState::new();
        s.apply(&ev(
            0,
            BuildEventKind::ResultLockWaitStart {
                addr: "//pkg:a".into(),
                holder_pid: None,
                in_use_by_readers: true,
            },
        ));
        assert_eq!(
            wait_detail(&s, "//pkg:a").as_deref(),
            Some("in use by readers")
        );
    }

    fn result_start(addr: &str) -> BuildEventKind {
        BuildEventKind::ResultStart { addr: addr.into() }
    }
    fn result_end(addr: &str, error: Option<String>) -> BuildEventKind {
        BuildEventKind::ResultEnd {
            failure: None,
            duplicate: false,
            upstream_file: None,
            path: Vec::new(),
            left_behind: None,
            cancelled: false,
            addr: hcore::events::test_support::addr(addr),
            error,
            upstream_of: None,
            exit_status: None,
            exit_code: None,
            log_tail: None,
            timed_out: None,
        }
    }
    fn execute_start(addr: &str) -> BuildEventKind {
        BuildEventKind::ExecuteStart {
            output_groups: Vec::new(),
            log_not_streamed: false,
            addr: addr.into(),
            driver: "exec".into(),
            cache: true,
            declared: None,
            reserved: None,
            queued_ms: None,
            admitted: None,
        }
    }

    fn execute_start_reserving(addr: &str, reserved: &[(&str, u64)]) -> BuildEventKind {
        BuildEventKind::ExecuteStart {
            output_groups: Vec::new(),
            log_not_streamed: false,
            addr: addr.into(),
            driver: "exec".into(),
            cache: true,
            declared: None,
            reserved: Some(reserved.iter().map(|&(p, n)| (p.into(), n)).collect()),
            queued_ms: None,
            admitted: None,
        }
    }

    const CPU: u64 = hcore::capacity::MICROS_PER_CPU;

    /// A pool's report, as the engine sends it on every change.
    fn pool_usage(pool: &str, held: u64, capacity: u64, waiting: u64) -> BuildEventKind {
        BuildEventKind::PoolUsage {
            pool: pool.into(),
            held,
            capacity,
            waiting,
            removals_pending: 0,
        }
    }

    /// Every gauge (the line's `cpu`, the box's cells and pool segments, the
    /// dashboard's header) shows the pool's own latest `PoolUsage`. Sandbox
    /// draws like any pool, a pool with waiters turns yellow and shows `⧗N`,
    /// and an `ExecuteStart.reserved` moves nothing.
    #[test]
    fn gauges_follow_pool_usage() {
        let mut s = BuildState::new();
        s.apply(&ev(
            0,
            BuildEventKind::RequestConfig {
                max_workers: 4,
                fail_fast: false,
                scratch_disabled: false,
                resources: [
                    ("cpu".into(), Some(12 * CPU)),
                    ("memory".into(), Some(16 << 30)),
                    ("sandbox".into(), Some(48)),
                    ("docker".into(), Some(2)),
                    ("gpu".into(), Some(4)),
                ]
                .into(),
                units: [
                    ("cpu".into(), "cpu".into()),
                    ("memory".into(), "bytes".into()),
                    ("sandbox".into(), "count".into()),
                    ("docker".into(), "count".into()),
                    ("gpu".into(), "count".into()),
                ]
                .into(),
            },
        ));
        // Idle reports before anything ran draw nothing: no pool is in play.
        s.apply(&ev(1, pool_usage("cpu", 0, 12 * CPU, 0)));
        s.apply(&ev(1, pool_usage("gpu", 0, 4, 0)));
        assert!(s.dashboard().gauges().is_empty());
        // A run puts the pools it reserved in play. A reservation moves no
        // gauge, and a pool that has not reported has no gauge.
        s.apply(&ev(
            1,
            execute_start_reserving("//a:x", &[("cpu", 3 * CPU), ("docker", 1)]),
        ));
        let cpu_held = |s: &BuildState| s.dashboard().pool("cpu").map_or(0, |g| g.held);
        assert_eq!(cpu_held(&s), 0, "nothing derived from reserved");
        let pools = |s: &BuildState| {
            s.dashboard()
                .gauges()
                .iter()
                .map(|g| g.pool.clone())
                .collect::<Vec<_>>()
        };
        assert_eq!(pools(&s), ["cpu"]);

        s.apply(&ev(2, pool_usage("cpu", 11 * CPU + CPU / 2, 12 * CPU, 0)));
        s.apply(&ev(2, pool_usage("memory", 9 << 30, 16 << 30, 0)));
        s.apply(&ev(2, pool_usage("sandbox", 9, 48, 0)));
        s.apply(&ev(2, pool_usage("docker", 2, 2, 1)));
        s.apply(&ev(2, pool_usage("gpu", 0, 4, 0)));
        assert_eq!(cpu_held(&s), 11 * CPU + CPU / 2);
        let gauges = s.dashboard().gauges();
        assert_eq!(
            gauges.iter().map(|g| g.pool.as_str()).collect::<Vec<_>>(),
            ["cpu", "memory", "sandbox", "docker"],
            "one gauge per pool in play, in the fixed order; never gpu"
        );
        let title = crate::tui::dashboard::Title {
            command: "heph r build //...",
            session: None,
            clock: "1m05s",
            done: 0,
            total: None,
            provisional: false,
            standing: None,
            verdict: None,
        };
        let (rows, _) = crate::tui::dashboard::header_lines(
            &title,
            &gauges,
            &s.dashboard().counts(CountScope::Matched),
            crate::tui::dashboard::Tab::All,
            200,
        );
        let text = |l: &Line<'_>| {
            l.spans
                .iter()
                .map(|sp| sp.content.as_ref())
                .collect::<String>()
        };
        let header = rows.iter().map(text).collect::<Vec<_>>().join("\n");
        for want in ["11.5/12", "mem ██▎░ 9/16G", "sandbox ▊░░░ 9/48", "2/2 ⧗1"] {
            assert!(header.contains(want), "{want} in\n{header}");
        }
        let docker = rows
            .iter()
            .flat_map(|l| l.spans.iter())
            .find(|sp| sp.content.contains("⧗1"))
            .expect("docker's waiters");
        assert_eq!(docker.style.fg, Some(Color::Yellow), "{docker:?}");

        // Only a report moves a gauge. The end of a run does not.
        s.apply(&ev(3, execute_end("//a:x")));
        assert_eq!(cpu_held(&s), 11 * CPU + CPU / 2);
        s.apply(&ev(4, pool_usage("cpu", 0, 12 * CPU, 0)));
        s.apply(&ev(4, pool_usage("docker", 1, 2, 0)));
        assert_eq!(cpu_held(&s), 0);

        // A pool in play keeps its gauge when idle. A pool that no run
        // reserved gets none.
        s.apply(&ev(5, pool_usage("memory", 0, 16 << 30, 0)));
        s.apply(&ev(5, pool_usage("docker", 0, 2, 0)));
        assert_eq!(pools(&s), ["cpu", "memory", "sandbox", "docker"]);
    }

    /// The line's `cpu` segment, like the header's gauge, appears once
    /// something runs. An idle report alone draws nothing.
    #[test]
    fn the_line_shows_cpu_once_anything_runs() {
        let mut v = TuiProgressView::new("L");
        v.apply(&ev(1, pool_usage("cpu", 0, 12 * CPU, 0)));
        assert_eq!(v.cpu_segment(), None);
        v.apply(&ev(2, execute_start_reserving("//a:x", &[("cpu", 0)])));
        assert_eq!(v.cpu_segment().as_deref(), Some("cpu 0/12"));
    }

    /// A `sandbox` wait names its cause in the header: how many finished
    /// runs' sandboxes were still being removed, as the pool reports it.
    #[test]
    fn pool_segments_show_removals_pending_on_a_sandbox_wait() {
        let mut s = BuildState::new();
        let segments = |s: &BuildState| {
            s.dashboard()
                .pool("sandbox")
                .map(|g| (g.waiting, g.removals_pending))
        };
        let wait = |addr: &str, pending| BuildEventKind::AdmissionWaitStart {
            addr: addr.into(),
            pool: "sandbox".into(),
            need: 1,
            free: 0,
            ahead: 0,
            removals_pending: Some(pending),
            yielding_to: None,
        };
        let usage = |waiting, removals_pending| BuildEventKind::PoolUsage {
            pool: "sandbox".into(),
            held: 0,
            capacity: 16,
            waiting,
            removals_pending,
        };
        s.apply(&ev(1, wait("//a:x", 0)));
        s.apply(&ev(1, usage(1, 0)));
        assert_eq!(segments(&s), Some((1, 0)), "none pending");
        s.apply(&ev(1, wait("//a:y", 1)));
        s.apply(&ev(1, usage(2, 1)));
        assert_eq!(segments(&s), Some((2, 1)));
        s.apply(&ev(2, wait("//a:z", 3)));
        s.apply(&ev(2, usage(3, 3)));
        assert_eq!(segments(&s), Some((3, 3)));
        let row = wait_detail(&s, "//a:z").expect("a's wait");
        assert!(
            row.ends_with("— cleanup is behind: 3 removals pending"),
            "{row}"
        );
        for addr in ["//a:x", "//a:y", "//a:z"] {
            s.apply(&ev(
                3,
                BuildEventKind::AdmissionWaitEnd { addr: addr.into() },
            ));
        }
        s.apply(&ev(3, usage(0, 0)));
        assert_eq!(segments(&s), Some((0, 0)));
    }

    #[test]
    fn admission_wait_row_names_the_pool_and_the_queue() {
        let mut s = BuildState::new();
        s.apply(&ev(
            1_000,
            BuildEventKind::AdmissionWaitStart {
                addr: "//a:b".into(),
                pool: "cpu".into(),
                need: 4 * CPU,
                free: 2 * CPU,
                ahead: 6,
                removals_pending: None,
                yielding_to: None,
            },
        ));
        assert_eq!(
            wait_words_at(&s, "//a:b", 42_000),
            Some(("waits cpu 4".into(), "(2 free, 41s)".into()))
        );
        s.apply(&ev(
            43_000,
            BuildEventKind::AdmissionWaitEnd {
                addr: "//a:b".into(),
            },
        ));
        assert_eq!(wait_words_at(&s, "//a:b", 43_000), None);
    }

    /// A waiter that fits and is held back for the oldest one says so in its
    /// row. The amount has the unit of the pool it yields, which is not
    /// always the pool it waits on.
    #[test]
    fn admission_wait_row_names_what_it_yields_to() {
        let mut s = BuildState::new();
        let wait = |addr: &str, pool: &str, need| BuildEventKind::AdmissionWaitStart {
            addr: addr.into(),
            pool: "cpu".into(),
            need: CPU,
            free: 3 * CPU,
            ahead: 6,
            removals_pending: None,
            yielding_to: Some(hcore::events::YieldingToData {
                pool: pool.into(),
                need,
            }),
        };
        s.apply(&ev(1_000, wait("//a:b", "cpu", 8 * CPU)));
        s.apply(&ev(1_000, wait("//a:c", "memory", 2 << 30)));
        assert_eq!(
            wait_words_at(&s, "//a:b", 42_000).map(|w| w.1).as_deref(),
            Some("(3 free, yielding to a cpu 8 run, 41s)")
        );
        assert_eq!(
            wait_words_at(&s, "//a:c", 42_000).map(|w| w.1).as_deref(),
            Some("(3 free, yielding to a memory 2.0 GiB run, 41s)")
        );
    }

    fn admission_wait_start(addr: &str) -> BuildEventKind {
        BuildEventKind::AdmissionWaitStart {
            addr: addr.into(),
            pool: "cpu".into(),
            need: 4 * CPU,
            free: 2 * CPU,
            ahead: 6,
            removals_pending: None,
            yielding_to: None,
        }
    }

    /// One 100×14 dashboard frame as one string per line.
    fn dash_frame(v: &mut TuiProgressView, now_ms: u64) -> Vec<String> {
        v.render_full(now_ms, 100, 14)
            .iter()
            .map(ToString::to_string)
            .collect()
    }

    #[test]
    fn a_waiting_target_moves_to_the_pending_tab_and_back() {
        use crate::tui::dashboard::Tab;
        let mut v = TuiProgressView::new("L");
        v.apply(&ev(1_000, admission_wait_start("//a:b")));

        // The line counts it.
        let line = |v: &TuiProgressView, now| -> String {
            v.render("⠋", now, 200, 1)
                .iter()
                .map(ToString::to_string)
                .collect()
        };
        assert!(
            line(&v, 42_000).contains("1 waiting"),
            "{}",
            line(&v, 42_000)
        );

        // The Pending tab lists it, with the pool it waits on.
        v.open_dashboard();
        v.list.set_tab(Tab::Pending);
        let pending = dash_frame(&mut v, 42_000).join("\n");
        assert!(pending.contains("//a:b"), "{pending}");
        assert!(pending.contains("waits cpu"), "{pending}");

        // Once granted, it moves from Pending to Running, and the line stops
        // counting it.
        v.apply(&ev(
            43_000,
            BuildEventKind::AdmissionWaitEnd {
                addr: "//a:b".into(),
            },
        ));
        v.apply(&ev(43_000, execute_start("//a:b")));
        let pending = dash_frame(&mut v, 50_000).join("\n");
        assert!(!pending.contains("//a:b"), "{pending}");
        v.list.set_tab(Tab::Running);
        let running = dash_frame(&mut v, 50_000).join("\n");
        assert!(running.contains("//a:b"), "{running}");
        assert!(
            !line(&v, 50_000).contains("1 waiting"),
            "{}",
            line(&v, 50_000)
        );
    }

    #[test]
    fn execute_start_ends_an_admission_wait_without_its_end() {
        let mut s = BuildState::new();
        s.apply(&ev(1_000, admission_wait_start("//a:b")));
        s.apply(&ev(1_000, admission_wait_start("//a:c")));
        assert_eq!(s.counts(CountScope::Matched).waiting, "2 waiting");
        s.apply(&ev(2_000, execute_start("//a:b")));
        assert_eq!(s.counts(CountScope::Matched).waiting, "1 waiting");
        assert_eq!(wait_detail(&s, "//a:b"), None, "the started one");
        assert!(wait_detail(&s, "//a:c").is_some(), "the one still waiting");
    }

    /// The line as drawn at `now_ms`, 200 columns wide.
    fn line_at(v: &TuiProgressView, now_ms: u64) -> String {
        line_text(&v.line("⠋", now_ms, 200, true))
    }

    #[test]
    fn the_session_header_counts_waiting_between_cached_and_failed() {
        let v = TuiProgressView::new("L");
        let line = line_at(&v, 0);
        assert!(line.contains("0 cached · 0 waiting · 0 failed"), "{line}");
    }
    fn execute_end(addr: &str) -> BuildEventKind {
        BuildEventKind::ExecuteEnd {
            addr: addr.into(),
            error: None,
        }
    }
    fn local_write_start(addr: &str) -> BuildEventKind {
        BuildEventKind::LocalCacheWriteStart { addr: addr.into() }
    }
    fn local_write_end(addr: &str) -> BuildEventKind {
        BuildEventKind::LocalCacheWriteEnd {
            addr: addr.into(),
            error: None,
        }
    }
    fn remote_write_start(addr: &str) -> BuildEventKind {
        BuildEventKind::RemoteCacheWriteStart { addr: addr.into() }
    }
    fn remote_write_end(addr: &str) -> BuildEventKind {
        BuildEventKind::RemoteCacheWriteEnd {
            addr: addr.into(),
            error: None,
        }
    }

    #[test]
    fn op_timeline_records_execute_then_local_cache_write_breakdown() {
        // Execute runs 0→3s (completed), then LocalCacheWrite opens at 3s and is
        // still live. The finished op is folded into the record, and the live
        // one is the open op.
        let mut s = BuildState::new();
        s.apply(&ev(0, execute_start("//a:b")));
        s.apply(&ev(3_000, execute_end("//a:b")));
        s.apply(&ev(3_000, local_write_start("//a:b")));

        assert_eq!(open_addrs(&s), ["//a:b"]);
        let r = rec(&s, "//a:b");
        assert_eq!(r.op_ms(Op::Execute), 3_000);
        assert_eq!(r.op_ms(Op::LocalCacheWrite), 0, "still open");
        assert_eq!((r.op(), r.op_open()), (Some(Op::LocalCacheWrite), true));
        assert_eq!(r.op_since_ms, 3_000);
    }

    #[test]
    fn op_timeline_overlap_folds_dangling_active() {
        // When a new op opens while one is still active, the active one is folded
        // as completed: its end may be lost or arrive out of order.
        let mut s = BuildState::new();
        s.apply(&ev(0, execute_start("//a:b")));
        s.apply(&ev(3_000, local_write_start("//a:b")));

        let r = rec(&s, "//a:b");
        assert_eq!(r.op_ms(Op::Execute), 3_000);
        assert_eq!((r.op(), r.op_open()), (Some(Op::LocalCacheWrite), true));
        assert_eq!(r.op_since_ms, 3_000);
    }

    #[test]
    fn op_timeline_mismatched_end_ignored() {
        // An end for an op that is not the active one does nothing.
        let mut s = BuildState::new();
        s.apply(&ev(0, execute_start("//a:b")));
        s.apply(&ev(1_000, local_write_end("//a:b")));

        let r = rec(&s, "//a:b");
        assert_eq!(
            (r.op(), r.op_open(), r.op_since_ms),
            (Some(Op::Execute), true, 0)
        );
        assert_eq!(r.total_ms(), 0);
    }

    /// `addr`'s record in the model.
    fn rec<'a>(s: &'a BuildState, addr: &str) -> &'a crate::tui::dashboard::Record {
        s.dash
            .id(addr)
            .and_then(|id| s.dash.record(id))
            .expect("a record")
    }

    /// The addrs the open-op index holds, sorted.
    fn open_addrs(s: &BuildState) -> Vec<&str> {
        let mut v: Vec<&str> = s.dash.open_ops().map(|(id, _)| s.dash.addr(id)).collect();
        v.sort_unstable();
        v
    }

    #[test]
    fn a_result_end_closes_its_open_op_even_a_failing_one() {
        // A `ResultEnd` with an op still open (a lost End) must not leave the
        // target in the index that the slow rows and the busy count read.
        for error in [None, Some("boom".to_owned())] {
            let mut s = BuildState::new();
            s.apply(&ev(0, execute_start("//a:b")));
            assert_eq!(open_addrs(&s), ["//a:b"]);
            s.apply(&ev(2_000, result_end("//a:b", error)));
            assert!(open_addrs(&s).is_empty());
            assert!(!rec(&s, "//a:b").op_open());
        }
    }

    #[test]
    fn a_remote_cache_write_that_trails_result_end_opens_and_closes() {
        // A detached background task (`Engine::spawn_remote_upload`) sends the
        // `RemoteCacheWrite` events. The engine does not wait for it, so its
        // Start and End can arrive after `ResultEnd`. The op shows while open
        // and leaves the index at its End.
        let mut s = BuildState::new();
        s.apply(&ev(0, execute_start("//a:b")));
        s.apply(&ev(1_000, execute_end("//a:b")));
        s.apply(&ev(2_000, result_end("//a:b", None)));
        assert!(open_addrs(&s).is_empty());

        s.apply(&ev(3_000, remote_write_start("//a:b")));
        assert_eq!(open_addrs(&s), ["//a:b"]);

        s.apply(&ev(4_000, remote_write_end("//a:b")));
        assert!(open_addrs(&s).is_empty());
    }

    #[test]
    fn busy_workers_counts_only_active_execute() {
        // One target is in Execute, one in LocalCacheWrite. Only Execute counts
        // as a busy worker, because only it holds a slot.
        let mut s = BuildState::new();
        s.apply(&ev(0, execute_start("//a:exec")));
        s.apply(&ev(0, local_write_start("//a:write")));
        assert_eq!(executing(&s), 1);
    }

    /// Targets whose open op is `Execute`: the ones holding a worker slot.
    fn executing(s: &BuildState) -> usize {
        s.dash
            .open_ops()
            .filter(|(_, r)| r.op() == Some(Op::Execute))
            .count()
    }

    #[test]
    fn op_timeline_non_execute_op_alone_surfaces_target() {
        // A cache write with no Execute event still opens an op on the target.
        let mut s = BuildState::new();
        s.apply(&ev(0, local_write_start("//a:b")));
        assert_eq!(open_addrs(&s), ["//a:b"]);
        let r = rec(&s, "//a:b");
        assert_eq!((r.op(), r.op_open()), (Some(Op::LocalCacheWrite), true));
    }

    #[test]
    fn result_start_then_ok_end_completes_and_clears_in_flight() {
        let mut s = BuildState::new();
        s.apply(&ev(1, result_start("//a:b")));
        assert_eq!(s.dash.in_flight_count(), 1);
        s.apply(&ev(2, result_end("//a:b", None)));
        assert_eq!(s.completed, 1);
        assert_eq!(s.errored, 0);
        assert_eq!(s.dash.in_flight_count(), 0);
    }

    #[test]
    fn a_result_end_with_no_start_is_not_counted() {
        let mut s = BuildState::new();
        s.apply(&ev(2, result_end("//a:b", None)));
        assert_eq!((s.completed, s.errored), (0, 0));
        assert_eq!(s.dash.in_flight_count(), 0);
    }

    #[test]
    fn result_end_with_error_increments_errored() {
        let mut s = BuildState::new();
        s.apply(&ev(1, result_start("//a:b")));
        s.apply(&ev(2, result_end("//a:b", Some("boom".into()))));
        assert_eq!(s.errored, 1);
        assert_eq!(s.completed, 0);
        assert_eq!(s.dash.in_flight_count(), 0);
    }

    #[test]
    fn duplicate_result_start_is_idempotent_and_second_end_noop() {
        let mut s = BuildState::new();
        s.apply(&ev(1, result_start("//a:b")));
        s.apply(&ev(1, result_start("//a:b")));
        assert_eq!(s.dash.in_flight_count(), 1);
        s.apply(&ev(2, result_end("//a:b", None)));
        // A second, duplicate ResultEnd for an addr that ended must not count,
        // even when it fails.
        let mut dup = result_end("//a:b", Some("late".into()));
        if let BuildEventKind::ResultEnd { duplicate, .. } = &mut dup {
            *duplicate = true;
        }
        s.apply(&ev(3, dup));
        // A start after the end does not reopen it.
        s.apply(&ev(4, result_start("//a:b")));
        assert_eq!(s.completed, 1);
        assert_eq!(s.errored, 0);
        assert_eq!(s.dash.in_flight_count(), 0);
        let tabs = s.dash.counts(CountScope::All);
        assert_eq!((tabs.done, tabs.failed), (1, 0));
    }

    /// A culprit can be blamed after its own scope ended ok. The failing,
    /// non-duplicate end of the blame turns its Done row into a failed root.
    /// The counts move it from done to errored, so done + errored stays within
    /// the total. A duplicate end after that changes nothing.
    #[test]
    fn culprit_end_after_ok_reopens_row_as_failed() {
        let mut s = BuildState::new();
        s.apply(&ev(1, result_start("//a:c")));
        s.apply(&ev(2, result_end("//a:c", None)));
        s.apply(&ev(3, result_start("//a:ok")));
        s.apply(&ev(4, result_end("//a:ok", None)));
        assert_eq!((s.completed, s.errored), (2, 0));

        // The blame runs its scope again: a start that reopens nothing, then
        // the failing end.
        s.apply(&ev(5, result_start("//a:c")));
        s.apply(&ev(6, result_end("//a:c", Some("c broke".into()))));
        assert_eq!((s.completed, s.errored), (1, 1));
        assert_eq!(s.failure_split(), (1, 0), "a root");
        assert_eq!(s.dash.in_flight_count(), 0);
        let tabs = s.dash.counts(CountScope::All);
        assert_eq!((tabs.done, tabs.failed), (1, 1));
        assert!(
            tabs.done + tabs.failed_total() <= tabs.all(),
            "{tabs:?} exceeds the total"
        );
        assert!(s.completed + s.errored <= tabs.all());
        assert_eq!(
            s.dash
                .failures()
                .map(|id| s.dash.addr(id))
                .collect::<Vec<_>>(),
            ["//a:c"]
        );

        // Once failed, a later end of either kind changes nothing.
        let mut dup = result_end("//a:c", Some("c broke".into()));
        if let BuildEventKind::ResultEnd { duplicate, .. } = &mut dup {
            *duplicate = true;
        }
        s.apply(&ev(7, dup));
        s.apply(&ev(8, result_end("//a:c", Some("c broke".into()))));
        assert_eq!((s.completed, s.errored), (1, 1));
        assert_eq!(s.failure_split(), (1, 0));
        let tabs = s.dash.counts(CountScope::All);
        assert_eq!((tabs.done, tabs.failed), (1, 1));
    }

    /// For a culprit whose scope already opened, the engine sends the ok end,
    /// then the failing end of the blame, with no second start. The row still
    /// reopens as a failed root.
    #[test]
    fn culprit_end_after_ok_without_a_second_start_reopens_row_as_failed() {
        let mut s = BuildState::new();
        s.apply(&ev(1, result_start("//a:c")));
        s.apply(&ev(2, result_end("//a:c", None)));
        s.apply(&ev(3, result_start("//a:ok")));
        s.apply(&ev(4, result_end("//a:ok", None)));
        assert_eq!((s.completed, s.errored), (2, 0));

        s.apply(&ev(5, result_end("//a:c", Some("c broke".into()))));
        assert_eq!((s.completed, s.errored), (1, 1));
        assert_eq!(s.failure_split(), (1, 0), "a root");
        assert_eq!(s.dash.in_flight_count(), 0);
        let tabs = s.dash.counts(CountScope::All);
        assert_eq!((tabs.done, tabs.failed), (1, 1));
        assert!(s.completed + s.errored <= tabs.all());
        assert_eq!(
            s.dash
                .failures()
                .map(|id| s.dash.addr(id))
                .collect::<Vec<_>>(),
            ["//a:c"]
        );
    }

    /// The summary names a cache with a credential that was turned off or
    /// skipped lookups, with its skips by reason. The latest skip report is the
    /// total. The sign-in command appears only where it helps.
    #[test]
    fn a_disabled_cache_is_named_in_the_summary() {
        use hcore::events::CacheDisablePhase;
        let mut s = BuildState::new();
        assert!(s.cache_credential_lines().is_empty());
        let skips = |pairs: &[(&str, u64)]| BuildEventKind::RemoteCacheSkips {
            cache: "shared".into(),
            credential: "//auth:cache".into(),
            skips: pairs.iter().map(|(k, n)| ((*k).to_owned(), *n)).collect(),
        };
        s.apply(&ev(1, skips(&[("closure", 2)])));
        assert_eq!(
            s.cache_credential_lines(),
            ["remote cache \"shared\" (credential //auth:cache) · 2 lookups skipped (closure 2)"]
        );
        s.apply(&ev(
            2,
            BuildEventKind::RemoteCacheDisabled {
                cache: "shared".into(),
                credential: "//auth:cache".into(),
                phase: CacheDisablePhase::Acquire,
                reason: "could not be acquired (exit status 3)".into(),
                remedy: vec![
                    "heph".into(),
                    "auth".into(),
                    "login".into(),
                    "//auth:cache".into(),
                ],
            },
        ));
        s.apply(&ev(3, skips(&[("closure", 2), ("disabled", 5)])));
        s.apply(&ev(
            4,
            BuildEventKind::RemoteCacheDisabled {
                cache: "other".into(),
                credential: "//auth:other".into(),
                phase: CacheDisablePhase::Kind,
                reason: "does not fit the cache: s3 takes aws".into(),
                remedy: Vec::new(),
            },
        ));
        assert_eq!(
            s.cache_credential_lines(),
            [
                "remote cache \"other\" off: credential //auth:other does not fit the cache: s3 \
                 takes aws",
                "remote cache \"shared\" off: credential //auth:cache could not be acquired (exit \
                 status 3) · sign in: heph auth login //auth:cache · 7 lookups skipped (closure \
                 2, disabled 5)",
            ]
        );
    }

    /// A stale entry is a miss in the counts. The summary names it with the
    /// engine's reason, and says when its rebuild changed the output. Past the
    /// cap, the rest are counted.
    #[test]
    fn stale_entries_are_named_in_the_summary() {
        let mut s = BuildState::new();
        let stale = |addr: &str| BuildEventKind::CacheOutcome {
            addr: addr.into(),
            outcome: CacheOutcomeKind::Miss,
            reason: Some("stale: host path /nix/store/x is gone".into()),
            stale_host_path: Some("/nix/store/x".into()),
        };
        s.apply(&ev(1, stale("//a:same")));
        s.apply(&ev(2, stale("//a:changed")));
        s.apply(&ev(
            3,
            BuildEventKind::StaleOutputChanged {
                addr: "//a:changed".into(),
            },
        ));
        // A plain miss is not stale.
        s.apply(&ev(
            4,
            BuildEventKind::CacheOutcome {
                addr: "//a:cold".into(),
                outcome: CacheOutcomeKind::Miss,
                reason: None,
                stale_host_path: None,
            },
        ));
        assert!(
            s.summary().ends_with("cache 0 hit / 3 miss"),
            "{}",
            s.summary()
        );
        assert_eq!(
            s.stale_lines(),
            vec![
                "//a:same: cache miss, stale: host path /nix/store/x is gone".to_owned(),
                "//a:changed: cache miss, stale: host path /nix/store/x is gone; \
                 its output changed, so its dependents rebuilt too"
                    .to_owned(),
            ]
        );

        for i in 0..STALE_LINES_MAX {
            s.apply(&ev(5, stale(&format!("//b:{i}"))));
        }
        let lines = s.stale_lines();
        assert_eq!(lines.len(), STALE_LINES_MAX + 1);
        assert_eq!(
            lines.last().map(String::as_str),
            Some(
                "… and 2 more stale cache entries rebuilt, the first //b:8, host path /nix/store/x"
            )
        );
        // Only the named entries are kept, however many are stale.
        assert_eq!(s.stale.len(), STALE_LINES_MAX);
        // The changed output of an omitted entry has no line to mark.
        s.apply(&ev(
            6,
            BuildEventKind::StaleOutputChanged {
                addr: "//b:9".into(),
            },
        ));
        assert_eq!(s.stale_lines(), lines);
        // An older host does not send `stale_host_path`. The first omitted
        // target is still named.
        let mut old = BuildState::new();
        for i in 0..=STALE_LINES_MAX {
            old.apply(&ev(
                1,
                BuildEventKind::CacheOutcome {
                    addr: format!("//c:{i}"),
                    outcome: CacheOutcomeKind::Miss,
                    reason: Some("stale: host path /nix/store/y is gone".into()),
                    stale_host_path: None,
                },
            ));
        }
        assert_eq!(
            old.stale_lines().last().map(String::as_str),
            Some("… and 1 more stale cache entries rebuilt, the first //c:10")
        );
        assert!(BuildState::new().stale_lines().is_empty());
    }

    #[test]
    fn summary_counts_targets_not_tiers() {
        let mut s = BuildState::new();
        // Nine remote hits, each a local tier miss first, and one full miss:
        // eleven tier misses, one target miss.
        for i in 0..9 {
            let addr = format!("//r:t{i}");
            s.apply(&ev(
                1,
                BuildEventKind::LocalCacheMiss { addr: addr.clone() },
            ));
            s.apply(&ev(
                2,
                BuildEventKind::RemoteCacheHit {
                    addr: addr.clone(),
                    cache: None,
                },
            ));
            s.apply(&ev(2, remote_cache_hit(&addr)));
        }
        s.apply(&ev(
            3,
            BuildEventKind::LocalCacheMiss {
                addr: "//c:d".into(),
            },
        ));
        s.apply(&ev(
            3,
            BuildEventKind::RemoteCacheMiss {
                addr: "//c:d".into(),
            },
        ));
        s.apply(&ev(
            3,
            BuildEventKind::CacheOutcome {
                addr: "//c:d".into(),
                outcome: CacheOutcomeKind::Miss,
                reason: None,
                stale_host_path: None,
            },
        ));
        let summary = s.summary();
        assert!(
            summary.ends_with("cache 9 hit / 1 miss"),
            "summary: {summary}"
        );
    }

    /// Checks the summary line and the header's cached count on the event
    /// stream that every consumer is tested with.
    #[test]
    fn cache_counts_agree_across_consumers() {
        let mut s = BuildState::new();
        let mut fold = CacheCounts::default();
        for e in hcore::events::test_support::cache_stream() {
            fold.apply(&e.kind);
            s.apply(&e);
        }
        assert_eq!(s.cache, fold);
        let (l, r, m, _) = hcore::events::test_support::CACHE_STREAM_EXPECTED;
        assert!(
            s.summary()
                .ends_with(&format!("cache {} hit / {m} miss", l + r)),
            "{}",
            s.summary()
        );
    }

    /// A cache hit that the engine later has to rebuild must stop counting as a
    /// hit.
    ///
    /// The engine decides a hit from the revision's manifest, which can exist
    /// without its blobs: after a local GC, after an expiry rule on a shared
    /// cache, or when the blobs were never pulled and the remote is unreachable.
    /// The engine announces the hit, finds that the bytes are unreadable, and
    /// rebuilds. If both counted, "executed + cached" could exceed the number of
    /// targets, and an offline rebuild of the whole graph would show as
    /// "N cached".
    #[test]
    fn a_hit_that_rebuilds_stops_counting_as_a_hit() {
        let mut s = BuildState::new();
        // A hit can be announced before or after its addr is matched, and the
        // retraction must work in both orders. `//a:local` and `//a:stands`
        // are matched first and hit after. `//a:remote` hits first and is
        // matched after.
        s.apply(&ev(1, matched(&["//a:local", "//a:stands"], false)));
        s.apply(&ev(2, local_cache_hit("//a:local")));
        s.apply(&ev(3, remote_cache_hit("//a:remote")));
        s.apply(&ev(4, local_cache_hit("//a:stands")));
        s.apply(&ev(5, matched(&["//a:remote"], true)));
        assert_eq!(cache3(&s), (2, 1, 0));

        // Two of the three revisions are unreadable and are rebuilt.
        use hcore::events::CacheHitKind;
        s.apply(&ev(6, hit_rebuilt("//a:local", CacheHitKind::Local)));
        s.apply(&ev(6, execute_start("//a:local")));
        s.apply(&ev(7, hit_rebuilt("//a:remote", CacheHitKind::Remote)));
        s.apply(&ev(7, execute_start("//a:remote")));
        s.apply(&ev(8, execute_end("//a:local")));
        s.apply(&ev(9, execute_end("//a:remote")));

        assert_eq!(
            cache3(&s),
            (1, 0, 2),
            "a rebuilt target is taken back off the tier it hit and counted as a miss"
        );
        assert!(
            s.summary().ends_with("cache 1 hit / 2 miss"),
            "{}",
            s.summary()
        );
        assert_eq!(s.executed, 2);
        for addr in ["//a:local", "//a:remote", "//a:stands"] {
            s.apply(&ev(10, result_end(addr, None)));
        }
        // In the counts that the user reads, `executed + cached` (2 + 1) does
        // not exceed the three targets seen, in either scope.
        for scope in [CountScope::All, CountScope::Matched] {
            let tabs = s.dash.counts(scope);
            assert_eq!(
                (tabs.done, tabs.cached),
                (2, 1),
                "{scope:?}: only the hit that stood may still be reported as cached"
            );
        }
        assert_eq!(s.counts(CountScope::Matched).cached, "1 cached");
        assert_eq!(
            rec(&s, "//a:stands").state,
            crate::tui::dashboard::RowState::Cached
        );
    }

    /// An execute changes no cache count. A hit stays a hit however many
    /// `ExecuteStart`s arrive, and only `CacheHitRebuilt` takes it back. Taking
    /// it back on an `ExecuteStart` would count once per caller.
    #[test]
    fn executing_moves_no_cache_count() {
        let mut s = BuildState::new();
        s.apply(&ev(1, local_cache_hit("//a:hit")));
        s.apply(&ev(2, execute_start("//a:fresh")));
        s.apply(&ev(3, execute_end("//a:fresh")));
        s.apply(&ev(4, execute_start("//a:hit")));
        assert_eq!(cache3(&s), (1, 0, 0));
        assert_eq!(s.executed, 1);
    }

    #[test]
    fn long_running_ops_keep_their_start() {
        // Each open op has the instant it opened. The live elapsed time is
        // measured from it.
        let mut s = BuildState::new();
        s.apply(&ev(0, execute_start("//slow:a")));
        s.apply(&ev(1_000, execute_start("//mid:b")));
        s.apply(&ev(4_000, execute_start("//fresh:c")));

        let mut open: Vec<(&str, Option<Op>, u64)> = s
            .dash
            .open_ops()
            .map(|(id, r)| (s.dash.addr(id), r.op(), r.op_since_ms))
            .collect();
        open.sort_unstable_by_key(|&(addr, ..)| addr);
        assert_eq!(
            open,
            [
                ("//fresh:c", Some(Op::Execute), 4_000),
                ("//mid:b", Some(Op::Execute), 1_000),
                ("//slow:a", Some(Op::Execute), 0),
            ]
        );
    }

    #[test]
    fn execute_end_removes_from_long_running() {
        let mut s = BuildState::new();
        s.apply(&ev(0, execute_start("//slow:a")));
        s.apply(&ev(100, execute_end("//slow:a")));
        assert!(open_addrs(&s).is_empty());
        assert_eq!(rec(&s, "//slow:a").op_ms(Op::Execute), 100);
    }

    fn scratch_wait(addr: &str, scratch: &str, access: &str, pid: Option<u32>) -> BuildEventKind {
        BuildEventKind::ScratchLockWaitStart {
            addr: addr.into(),
            scratch: scratch.into(),
            access: access.into(),
            holder_pid: pid,
        }
    }

    fn scratch_wait_end(addr: &str, scratch: &str) -> BuildEventKind {
        BuildEventKind::ScratchLockWaitEnd {
            addr: addr.into(),
            scratch: scratch.into(),
        }
    }

    /// Waits are grouped by *cache*: many blocked targets make one group.
    /// Hundreds of targets can wait for one `exclusive` cache, and a spotlight
    /// for each would hide every other notice.
    #[test]
    fn scratch_waits_collapse_to_one_row_per_cache() {
        let mut st = BuildState::new();
        for i in 0..40 {
            st.apply(&ev(
                1_000,
                scratch_wait(
                    &format!("//go/pkg{i}:build"),
                    "//build:gocache",
                    "exclusive",
                    None,
                ),
            ));
        }
        st.apply(&ev(
            1_000,
            scratch_wait("//other:x", "//build:gomodcache", "shared", Some(88214)),
        ));

        assert_eq!(
            st.spot.by_cache.len(),
            2,
            "one group per cache, not per waiter"
        );
        assert_eq!(
            st.spot
                .by_cache
                .get("//build:gocache")
                .map(std::collections::BTreeSet::len),
            Some(40),
        );

        assert_eq!(
            wait_words_at(&st, "//go/pkg0:build", 61_000),
            Some(("waits //build:gocache".to_owned(), "queued".to_owned())),
            "each waiter names the cache it waits on",
        );
        assert_eq!(
            wait_detail(&st, "//other:x").as_deref(),
            Some("held by pid 88214"),
            "a named holder is the diagnostic",
        );
    }

    /// A scratch wait must not render as a result-lock wait, because they are
    /// different problems. In a result-lock wait, another process holds the
    /// target. In a scratch wait, the build itself is serialized on a cache that
    /// the user declared `exclusive`.
    #[test]
    fn a_scratch_wait_is_not_rendered_as_a_result_lock_wait() {
        let mut st = BuildState::new();
        st.apply(&ev(
            0,
            scratch_wait("//a:x", "//build:gocache", "exclusive", None),
        ));
        assert!(
            st.lock_waits.is_empty(),
            "a scratch wait must not be folded as a result-lock wait",
        );
        let (phase, _) = wait_words_at(&st, "//a:x", 1_000).expect("a wait");
        assert_eq!(phase, "waits //build:gocache", "not `locked`");
    }

    /// The row disappears as soon as the slot is acquired. A stale row would
    /// make someone look for a wait that is over.
    #[test]
    fn a_scratch_wait_row_clears_when_the_slot_is_acquired() {
        let mut st = BuildState::new();
        st.apply(&ev(
            1_000,
            scratch_wait("//a:x", "//build:gocache", "exclusive", None),
        ));
        assert!(wait_words_at(&st, "//a:x", 5_000).is_some());
        st.apply(&ev(9_000, scratch_wait_end("//a:x", "//build:gocache")));
        assert_eq!(wait_words_at(&st, "//a:x", 9_000), None);
        assert!(st.spot.by_cache.is_empty(), "the cache's group leaves too");

        // The wait stays in the total, which the summary reports.
        assert_eq!(
            st.scratch_wait_totals(),
            vec![("//build:gocache", 1, 8_000)]
        );
    }

    /// The total adds the waits of all consumers, so the summary shows what the
    /// cache cost the build, not what one target waited.
    #[test]
    fn scratch_wait_totals_sum_every_waiter() {
        let mut st = BuildState::new();
        for (i, since) in [1_000u64, 2_000, 3_000].iter().enumerate() {
            let addr = format!("//a:x{i}");
            st.apply(&ev(
                *since,
                scratch_wait(&addr, "//build:gocache", "exclusive", None),
            ));
            st.apply(&ev(
                since + 10_000,
                scratch_wait_end(&addr, "//build:gocache"),
            ));
        }
        assert_eq!(
            st.scratch_wait_totals(),
            vec![("//build:gocache", 3, 30_000)]
        );
    }

    /// One line per cache that targets wait for, however many wait. Otherwise a
    /// large build writes one identical line per target.
    #[test]
    fn the_ci_view_announces_each_contended_cache_once() {
        let mut v = CiProgressView::new("Running");
        for i in 0..50 {
            v.apply(&ev(
                0,
                scratch_wait(&format!("//a:x{i}"), "//build:gocache", "exclusive", None),
            ));
        }
        assert_eq!(
            v.scratch_wait_announced.len(),
            1,
            "one cache, one announcement",
        );

        v.apply(&ev(
            0,
            scratch_wait("//a:y", "//build:gomodcache", "shared", None),
        ));
        assert_eq!(
            v.scratch_wait_announced.len(),
            2,
            "a second cache is its own problem and gets its own line",
        );
    }

    /// A warm cache has no line in a CI log, and neither does a cold one, which
    /// is the normal first run. Every target that uses a cache emits a prepare
    /// span, so a line for each would put thousands into the log of a real
    /// build.
    #[test]
    fn a_warm_or_cold_prepare_logs_nothing() {
        assert_eq!(prepare_note("//build:c", "warm", 0, None), None);
        assert_eq!(prepare_note("//build:c", "cold", 0, None), None);
        assert_eq!(
            prepare_note("//build:c", "", 0, None),
            None,
            "an absent outcome from an older host is also silence",
        );
    }

    /// Every outcome that cost the build something has a line.
    #[test]
    fn each_non_warm_outcome_reports_itself() {
        let note = |o: &str| prepare_note("//build:c", o, 2048, None).expect("a line");
        assert!(
            note("pulled").text.contains("pulled 2.0 KiB"),
            "{}",
            note("pulled").text
        );
        assert!(!note("pulled").warn);
        assert!(note("seeded").text.contains("seeded"));
        assert!(note("audit").text.contains("--no-scratch"));
        assert!(
            note("dropped_over_max").warn,
            "a dropped cache is a problem"
        );
        assert!(note("dropped_over_max").text.contains("runs cold"));
    }

    /// An outcome this build does not know is printed, not dropped. `outcome` is
    /// a string for this reason: a newer host can add a readable word, and the
    /// decode does not fail.
    #[test]
    fn an_unknown_outcome_is_printed_verbatim() {
        let note = prepare_note("//build:c", "reflinked", 0, None).expect("a line");
        assert!(note.text.contains("reflinked"), "{}", note.text);
    }

    /// When a prepare fails, the line shows the error, whatever the outcome.
    #[test]
    fn a_failed_prepare_warns_with_its_error() {
        let note = prepare_note("//build:c", "pulled", 9, Some("disk full")).expect("a line");
        assert!(
            note.warn && note.text.contains("disk full"),
            "{}",
            note.text
        );
    }

    /// The line for a restore at another path names the command that explains
    /// it. Nothing else shows this problem, and a user cannot act on "it will be
    /// inert" alone.
    #[test]
    fn the_path_mismatch_note_names_the_command_to_run() {
        let text = path_mismatch_note("//build:gocache");
        assert!(
            text.contains("heph tool scratch head //build:gocache"),
            "{text}"
        );
    }

    /// The prepare span is in the per-target timeline. Without it, a target that
    /// pulls several GB looks queued.
    #[test]
    fn a_slow_scratch_prepare_shows_in_the_target_breakdown() {
        let mut st = BuildState::new();
        st.apply(&ev(
            0,
            BuildEventKind::ScratchPrepareStart {
                addr: "//a:x".into(),
                scratch: "//build:gocache".into(),
            },
        ));
        assert_eq!(open_addrs(&st), ["//a:x"]);
        let r = rec(&st, "//a:x");
        assert_eq!((r.op(), r.op_open()), (Some(Op::ScratchPrepare), true));

        st.apply(&ev(
            42_000,
            BuildEventKind::ScratchPrepareEnd {
                addr: "//a:x".into(),
                scratch: "//build:gocache".into(),
                outcome: "pulled".into(),
                bytes: 0,
                path_mismatch: false,
                error: None,
            },
        ));
        assert_eq!(rec(&st, "//a:x").op_ms(Op::ScratchPrepare), 42_000);
    }

    /// Ops are in the order the engine runs them, not in the order their events
    /// arrive, so a row reads as the target's own history.
    #[test]
    fn scratch_prepare_sorts_between_remote_read_and_execute() {
        let mut ops = [
            Op::Execute,
            Op::RemoteCacheWrite,
            Op::ScratchPrepare,
            Op::RemoteCacheRead,
        ];
        ops.sort_by_key(|o| o.order());
        assert_eq!(
            ops,
            [
                Op::RemoteCacheRead,
                Op::ScratchPrepare,
                Op::Execute,
                Op::RemoteCacheWrite
            ],
        );
    }

    #[test]
    fn header_shows_built_cached_failed_counts_no_running() {
        let mut v = TuiProgressView::new("L");
        // One real build (execute end ok), one cache hit, one running, one failed.
        v.apply(&ev(0, execute_start("//a:built")));
        v.apply(&ev(1, execute_end("//a:built")));
        v.apply(&ev(1, result_end("//a:built", None)));
        v.apply(&ev(2, local_cache_hit("//a:cached")));
        v.apply(&ev(2, result_end("//a:cached", None)));
        v.apply(&ev(3, result_start("//a:running")));
        v.apply(&ev(4, result_start("//a:failed")));
        v.apply(&ev(5, result_end("//a:failed", Some("boom".into()))));

        let line = line_at(&v, 100);
        // Done is Done + Cached, as the line and the tabs count it.
        assert!(line.contains("2 done"), "{line}");
        assert!(line.contains("1 cached"), "{line}");
        assert!(line.contains("1 failed"), "{line}");
        // There is no "running" count.
        assert!(!line.contains("running"), "{line}");
    }

    #[test]
    fn header_done_shows_matched_progress_with_provisional_marker() {
        let mut v = TuiProgressView::new("L");
        // Matcher still streaming: total is provisional (`~`).
        v.apply(&ev(0, matched(&["//a:x", "//a:y", "//a:z"], false)));
        v.apply(&ev(1, result_start("//a:x")));
        v.apply(&ev(2, result_end("//a:x", None)));
        let line = line_at(&v, 100);
        assert!(line.contains("1 / ~3 done"), "{line}");

        // Matcher resolves: the `~` drops.
        v.apply(&ev(3, matched(&[], true)));
        let line = line_at(&v, 100);
        assert!(line.contains("1 / 3 done"), "{line}");
        assert!(!line.contains('~'), "{line}");
    }

    #[test]
    fn ci_view_event_folds_error_count() {
        let mut v = CiProgressView::new("Running //a:b");
        v.apply(&ev(1, result_start("//a:b")));
        v.apply(&ev(2, result_end("//a:b", Some("boom".into()))));
        // The failing ResultEnd increases the errored count. The state does not
        // keep the message: the failure registry has the full text.
        assert_eq!(v.core.state.errored, 1);
    }

    /// What the CI view logs for `events`, captured from its `tracing` lines.
    pub(super) fn ci_view_log(events: &[BuildEvent]) -> String {
        ci_view_log_with(HolderNames::default(), events)
    }

    /// [`ci_view_log`], naming lock holders with `names`.
    fn ci_view_log_with(names: HolderNames, events: &[BuildEvent]) -> String {
        ci_view_log_of(CiProgressView::new("Running"), names, events)
    }

    /// [`ci_view_log`] of a view built by the test.
    fn ci_view_log_of(mut v: CiProgressView, names: HolderNames, events: &[BuildEvent]) -> String {
        #[derive(Clone, Default)]
        struct Buf(std::sync::Arc<std::sync::Mutex<Vec<u8>>>);
        impl std::io::Write for Buf {
            fn write(&mut self, b: &[u8]) -> std::io::Result<usize> {
                self.0
                    .lock()
                    .unwrap_or_else(|e| e.into_inner())
                    .extend_from_slice(b);
                Ok(b.len())
            }
            fn flush(&mut self) -> std::io::Result<()> {
                Ok(())
            }
        }
        let buf = Buf::default();
        let sink = buf.clone();
        let subscriber = tracing_subscriber::fmt()
            .with_writer(move || sink.clone())
            .with_ansi(false)
            .with_target(false)
            .without_time()
            .finish();
        hcore::blocking::with_default(&tracing::Dispatch::new(subscriber), || {
            // As the backend does, before any event.
            v.begin();
            v.name_lock_holders(names.clone());
            for e in events {
                // As the backend's receiver does, before the fold.
                if let Some(pid) = crate::tui::session::holder::event_holder_pid(e) {
                    names.resolve_blocking(pid);
                }
                v.apply(e);
            }
        });
        let bytes = buf.0.lock().expect("log buffer").clone();
        String::from_utf8(bytes).expect("utf-8 log")
    }

    /// The CI view opens with no header line: its label ("Running //p:chatty")
    /// is not logged, and a run whose targets start and pass logs nothing
    /// before its summary.
    #[test]
    fn ci_view_prints_no_label_header() {
        let log = ci_view_log_of(
            CiProgressView::new("Running //p:chatty"),
            HolderNames::default(),
            &[
                ev(1, result_start("//p:chatty")),
                ev(2, result_end("//p:chatty", None)),
            ],
        );
        assert_eq!(log, "", "{log}");
    }

    /// The line backend's lock and scratch notices name the live session of the
    /// holder's pid. With no live session (here: it ended), they name only the
    /// pid.
    #[test]
    fn ci_view_lock_notices_name_the_holding_session() {
        let pid = std::process::id();
        let events = [
            ev(0, lock_wait_start("//a:b", pid)),
            ev(
                0,
                scratch_wait("//a:c", "//build:gocache", "exclusive", Some(pid)),
            ),
        ];

        let root = tempfile::tempdir().expect("tempdir");
        let holder = live_session(root.path());
        let held_by = format!("held by session {} (pid {pid})", holder.id());
        let log = ci_view_log_with(names_in(root.path()), &events);
        assert!(
            log.contains(&format!("waiting on result lock for //a:b ({held_by})")),
            "{log}"
        );
        assert!(
            log.contains(&format!("waiting on scratch //build:gocache, {held_by}")),
            "{log}"
        );

        holder.finish(Some(0), false);
        let log = ci_view_log_with(names_in(root.path()), &events);
        assert!(
            log.contains(&format!(
                "waiting on result lock for //a:b (held by pid {pid})"
            )),
            "{log}"
        );
        assert!(
            log.contains(&format!(
                "waiting on scratch //build:gocache, held by pid {pid}\n"
            )),
            "{log}"
        );
    }

    /// An admission wait has no line in the CI log, and neither does the execute
    /// that follows it.
    #[test]
    fn ci_view_logs_nothing_for_an_admission_wait() {
        let log = ci_view_log(&[
            ev(1_000, admission_wait_start("//a:b")),
            ev(
                42_000,
                BuildEventKind::AdmissionWaitEnd {
                    addr: "//a:b".into(),
                },
            ),
        ]);
        assert_eq!(log, "", "an admission wait logged: {log}");

        let log = ci_view_log(&[
            ev(1_000, admission_wait_start("//a:b")),
            ev(2_000, execute_start("//a:b")),
        ]);
        assert_eq!(log, "", "an execute start logged: {log}");
    }

    /// The line backend prints its progress summary only for a build that did
    /// something and had no failure. A pure read (no activity) prints none
    /// before its error, and a failed build prints none after its boxes.
    #[test]
    fn ci_view_summary_only_without_failures_or_for_a_read() {
        let view = |events: &[BuildEventKind]| {
            let mut v = CiProgressView::new("Running");
            for e in events {
                v.apply(&ev(1, e.clone()));
            }
            v
        };
        assert!(!view(&[]).prints_summary(), "a pure read");
        let ok = [matched(&["//a:t"], true), result_end("//a:t", None)];
        assert!(view(&ok).prints_summary(), "a build that passed");
        let failed = [
            matched(&["//a:t"], true),
            failed_end("//a:t", None, false, None),
        ];
        assert!(!view(&failed).prints_summary(), "a build that failed");
    }

    /// A failing `ResultEnd` with a status and a log tail.
    fn failed_end(
        addr: &str,
        upstream_of: Option<&str>,
        cancelled: bool,
        tail: Option<&str>,
    ) -> BuildEventKind {
        BuildEventKind::ResultEnd {
            failure: None,
            duplicate: false,
            upstream_file: None,
            path: Vec::new(),
            left_behind: None,
            addr: hcore::events::test_support::addr(addr),
            error: Some(format!("{addr}: exit status: 1")),
            upstream_of: upstream_of.map(Into::into),
            exit_status: Some("exit status: 1".into()),
            exit_code: None,
            log_tail: tail.map(|text| hcore::events::LogTailData {
                text: text.into(),
                start_line: 1,
                streamed: false,
            }),
            timed_out: None,
            cancelled,
        }
    }

    /// What the CI view logs for `events` with `--log-lines n`.
    fn ci_live_log(n: usize, events: &[BuildEventKind]) -> String {
        let events: Vec<BuildEvent> = events.iter().cloned().map(|k| ev(1_000, k)).collect();
        ci_view_log_of(
            CiProgressView::new("Running").with_log_lines(n),
            HolderNames::default(),
            &events,
        )
    }

    const TAIL: &str = "one\ntwo\nthree\nfour\nfive\n";

    /// A root failure prints its block as it fails: the report's header, a row
    /// that counts the lines left out, then exactly the last `--log-lines`
    /// lines of its tail.
    #[test]
    fn ci_view_prints_a_root_failures_tail_as_it_fails() {
        let end = failed_end("//a:b", None, false, Some(TAIL));
        assert_eq!(
            ci_live_log(3, &[result_start("//a:b"), end.clone()]),
            "ERROR ✗ //a:b · exit status: 1\
             \n  │ … 2 earlier lines\
             \n  │ three\
             \n  │ four\
             \n  │ five\n",
        );
        // A tail shorter than --log-lines: what the event carried.
        let log = ci_live_log(50, std::slice::from_ref(&end));
        assert_eq!(log.matches("  │ ").count(), 5, "{log}");
        // --log-lines 0: the header alone.
        assert_eq!(ci_live_log(0, &[end]), "ERROR ✗ //a:b · exit status: 1\n");
    }

    /// A culprit's record, as the engine attaches it to the announcing end.
    fn record_of(addr: &str, message: &str) -> hcore::events::FailureRecord {
        hcore::events::FailureRecord {
            addr: Some(addr.to_owned()),
            entry: addr.to_owned(),
            path: vec![addr.to_owned()],
            ..hcore::events::FailureRecord::new(
                hcore::diagnostic::Diagnostic::new(hcore::diagnostic::Stage::Run, message)
                    .with_addr(addr),
            )
        }
    }

    /// `failed_end` carrying `rec`.
    fn failed_end_with(addr: &str, rec: hcore::events::FailureRecord) -> BuildEventKind {
        let mut end = failed_end(addr, None, false, Some(TAIL));
        if let BuildEventKind::ResultEnd { failure, .. } = &mut end {
            *failure = Some(Box::new(rec));
        }
        end
    }

    /// An end that carries its culprit's record prints the box of the record,
    /// which is the one the end of the run draws. It does not print the block
    /// built from the end's own fields. A `FileFailed` with a record does the
    /// same. Each prints once.
    #[test]
    fn ci_view_prints_the_records_box_as_it_fails() {
        let rec = record_of("//a:b", "the record's message");
        let view = CiProgressView::new("Running").with_log_lines(3);
        let want = crate::tui::failure_report::render_box(&rec, &view.render_ctx());
        let end = failed_end_with("//a:b", rec);
        let log = ci_view_log_of(
            view,
            HolderNames::default(),
            &[ev(1, end.clone()), ev(2, end)],
        );
        assert_eq!(log, format!("ERROR {}\n", want.trim_end_matches('\n')));
        assert!(log.contains("the record's message"), "{log}");
        assert!(!log.contains("exit status: 1"), "the flat block: {log}");

        let mut rec = record_of("//d:t", "evaluating d/BUILD: the record's");
        rec.addr = None;
        rec.file = Some("d/BUILD".into());
        let view = CiProgressView::new("Running");
        let want = crate::tui::failure_report::render_box(&rec, &view.render_ctx());
        let file_failed = BuildEventKind::FileFailed {
            file: "d/BUILD".into(),
            entry: hcore::events::test_support::addr("//d:t"),
            error: "evaluating d/BUILD: flat".into(),
            path: vec!["//d:t".into()],
            failure: Some(Box::new(rec)),
        };
        let log = ci_view_log_of(view, HolderNames::default(), &[ev(1, file_failed)]);
        assert_eq!(log, format!("ERROR {}\n", want.trim_end_matches('\n')));
        assert!(!log.contains("flat"), "{log}");
    }

    /// A matched target that did not run because a culprit failed has one
    /// `skipped:` line, which names the culprit (a target or a file). A
    /// dependency that did not run has none, and neither does a stop. The run
    /// ends with the totals line, with the culprits in print order. A run where
    /// nothing failed has no totals line.
    #[test]
    fn ci_view_prints_skipped_and_totals_lines() {
        let run = |events: &[BuildEventKind]| -> Vec<String> {
            let sink = crate::tui::log_sink::LogSink::new_direct_with(std::sync::Arc::new(
                crate::tui::session::SessionSlot::new(),
            ));
            let mut rx = sink.switch_to_buffered();
            let mut v = CiProgressView::new("Running");
            v.set_sink(sink);
            for e in events {
                v.apply(&ev(1, e.clone()));
            }
            v.finish();
            let mut out = Vec::new();
            while let Ok(line) = rx.try_recv() {
                out.push(String::from_utf8(line.bytes).expect("utf-8"));
            }
            out
        };
        let mut dup = failed_end("//a:other", None, false, None);
        if let BuildEventKind::ResultEnd {
            duplicate,
            upstream_file,
            ..
        } = &mut dup
        {
            *duplicate = true;
            *upstream_file = Some("d/BUILD".into());
        }
        let lines = run(&[
            matched(&["//a:root", "//a:other", "//a:stopped"], true),
            failed_end("//c:y", None, false, None),
            failed_end("//a:dep", Some("//c:y"), false, None),
            failed_end("//a:root", Some("//c:y"), false, None),
            failed_end("//a:root", Some("//c:y"), false, None),
            failed_end("//a:stopped", Some("//c:y"), true, None),
            BuildEventKind::FileFailed {
                file: "d/BUILD".into(),
                entry: hcore::events::test_support::addr("//d:t"),
                error: "evaluating d/BUILD: boom".into(),
                path: vec!["//d:t".into()],
                failure: None,
            },
            dup,
        ]);
        let plain: Vec<&String> = lines.iter().filter(|l| !l.starts_with('✗')).collect();
        // `skipped` counts the lines above it: requested targets, not the
        // dependency that did not run.
        assert_eq!(
            plain,
            [
                "– //a:root skipped: //c:y failed\n",
                "– //a:other skipped: d/BUILD failed\n",
                "2 failed: //c:y, d/BUILD · 2 skipped\n",
            ],
            "{lines:#?}"
        );

        let lines = run(&[matched(&["//a:ok"], true), result_end("//a:ok", None)]);
        assert!(lines.is_empty(), "nothing failed: {lines:?}");
    }

    /// With the backend's sink, each box is one write. However many views print
    /// boxes at once, every box is whole, with no other line inside it.
    #[test]
    fn line_backend_boxes_never_interleave() {
        const THREADS: usize = 8;
        const PER: usize = 50;
        let sink = crate::tui::log_sink::LogSink::new_direct_with(std::sync::Arc::new(
            crate::tui::session::SessionSlot::new(),
        ));
        let mut rx = sink.switch_to_buffered();
        let mut want = std::collections::HashSet::new();
        std::thread::scope(|s| {
            let mut handles = Vec::new();
            for t in 0..THREADS {
                let sink = sink.clone();
                handles.push(s.spawn(move || {
                    let mut view = CiProgressView::new("Running");
                    view.set_sink(sink);
                    let mut boxes = Vec::new();
                    for i in 0..PER {
                        let addr = format!("//t{t}:f{i}");
                        let rec = record_of(&addr, &format!("line one {t}/{i}\nline two {t}/{i}"));
                        let want = crate::tui::failure_report::render_box(&rec, &view.render_ctx());
                        boxes.push(format!("{}\n", want.trim_end_matches('\n')));
                        view.apply(&ev(1, failed_end_with(&addr, rec)));
                    }
                    boxes
                }));
            }
            for h in handles {
                want.extend(h.join().expect("printer thread"));
            }
        });
        let mut got = Vec::new();
        while let Ok(line) = rx.try_recv() {
            got.push(String::from_utf8(line.bytes).expect("utf-8"));
        }
        assert_eq!(got.len(), THREADS * PER, "one write per box");
        for line in &got {
            assert!(line.lines().count() > 1, "a multi-line box: {line}");
            assert!(
                want.contains(line),
                "a write that is not one whole box: {line}"
            );
        }
    }

    /// A tail that streamed to a terminal is not printed again. The block points
    /// at the log and gives its number of lines, computed from the tail's start
    /// line and its own lines.
    #[test]
    fn ci_view_streamed_failure_shows_the_pointer_not_the_tail() {
        let mut end = failed_end("//a:b", None, false, Some(TAIL));
        if let BuildEventKind::ResultEnd {
            log_tail: Some(t), ..
        } = &mut end
        {
            t.streamed = true;
            t.start_line = 96;
        }
        // When the event does not say that the log can be read, there is no
        // command to point at, so the tail is shown.
        assert_eq!(
            ci_live_log(3, std::slice::from_ref(&end)),
            "ERROR ✗ //a:b · exit status: 1\
             \n  │ … 97 earlier lines\
             \n  │ three\
             \n  │ four\
             \n  │ five\n",
        );
        if let BuildEventKind::ResultEnd { left_behind, .. } = &mut end {
            *left_behind = Some(Box::new(hcore::events::LeftBehindData {
                log_readable: Some(true),
                ..Default::default()
            }));
        }
        assert_eq!(
            ci_live_log(3, &[end]),
            "ERROR ✗ //a:b · exit status: 1\
             \n  │ (output not shown here: 100 lines · heph log //a:b)\
             \n  log: heph log //a:b\n",
        );
    }

    /// An end with no record and no tail reads the slot it names with the end's
    /// fill id, so the log of a newer run in that slot is never shown as this
    /// failure's. The end from an older host has no fill id, and any log in the
    /// slot is shown.
    #[test]
    fn ci_view_no_record_fallback_reads_the_slot_with_the_ends_fill() {
        let ws = tempfile::tempdir().expect("ws");
        let slot = ws.path().join("a_b");
        std::fs::create_dir_all(&slot).expect("slot dir");
        let fill = |id: &str, log: &str| {
            std::fs::write(
                slot.join(hcore::failure_log::MANIFEST),
                format!(r#"{{"version":1,"fill_id":"{id}"}}"#),
            )
            .expect("manifest");
            std::fs::write(slot.join(hcore::failure_log::LOG), log).expect("log");
        };
        let end_of = |fill_id: Option<&str>| {
            let mut end = failed_end("//a:b", None, false, None);
            if let BuildEventKind::ResultEnd { left_behind, .. } = &mut end {
                *left_behind = Some(Box::new(hcore::events::LeftBehindData {
                    log_path: Some(slot.join(hcore::failure_log::LOG).display().to_string()),
                    log_fill_id: fill_id.map(str::to_owned),
                    ..Default::default()
                }));
            }
            end
        };

        fill("f1", "this-runs-line\n");
        let own = ci_live_log(3, &[end_of(Some("f1"))]);
        assert!(own.contains("  │ this-runs-line\n"), "{own}");

        fill("f2", "a-newer-runs-line\n");
        let replaced = ci_live_log(3, &[end_of(Some("f1"))]);
        assert!(
            !replaced.contains("a-newer-runs-line"),
            "a newer run's log was shown as this failure's\n{replaced}"
        );
        assert!(replaced.starts_with("ERROR ✗ //a:b"), "{replaced}");

        let older_host = ci_live_log(3, &[end_of(None)]);
        assert!(
            older_host.contains("  │ a-newer-runs-line\n"),
            "{older_host}"
        );
    }

    /// When a culprit's process fails while its output streams, the CLI prints
    /// one line for it. The view then prints no box, but still counts the
    /// culprit in the totals line. If its failure_out was not kept after the
    /// exit, the view prints a line that says so, and no box.
    ///
    /// A culprit that streamed and then failed after the run (its outputs, the
    /// cache store) has a box. So has one that failed before it ran.
    #[test]
    fn ci_view_told_streamed_no_box_but_counted() {
        let run = |events: &[BuildEventKind]| -> Vec<String> {
            let sink = crate::tui::log_sink::LogSink::new_direct_with(std::sync::Arc::new(
                crate::tui::session::SessionSlot::new(),
            ));
            let mut rx = sink.switch_to_buffered();
            let mut v = CiProgressView::new("Running");
            v.set_sink(sink);
            for e in events {
                v.apply(&ev(1, e.clone()));
            }
            v.finish();
            let mut out = Vec::new();
            while let Ok(line) = rx.try_recv() {
                out.push(String::from_utf8(line.bytes).expect("utf-8"));
            }
            out
        };
        let streamed = |addr: &str, failed_in| {
            let mut rec = record_of(addr, &format!("{addr} message"));
            rec.streamed = true;
            rec.failed_in = failed_in;
            failed_end_with(addr, rec)
        };
        // A streamed exec failure whose failure_out was not kept has a line
        // for that, and no box.
        let not_kept = {
            let mut rec = record_of("//a:kept", "//a:kept message");
            rec.streamed = true;
            rec.failed_in = hcore::events::FailedIn::Exec;
            rec.left_behind = Some(hcore::events::LeftBehindData {
                outputs_not_kept: vec!["create output tar".into(), "Not a directory".into()],
                ..hcore::events::LeftBehindData::default()
            });
            failed_end_with("//a:kept", rec)
        };
        // In one the in_place write-back wrote fixes. In another it wrote none
        // and says why. Each has its lines, and no box.
        let with_fixes = |addr: &str, fixes| {
            let mut rec = record_of(addr, &format!("{addr} message"));
            rec.streamed = true;
            rec.failed_in = hcore::events::FailedIn::Exec;
            rec.left_behind = Some(hcore::events::LeftBehindData {
                fixes: Some(fixes),
                ..hcore::events::LeftBehindData::default()
            });
            failed_end_with(addr, rec)
        };
        let written = with_fixes(
            "//a:fixed",
            hcore::events::FixesData::Written {
                root: "/w".into(),
                paths: vec!["a/src.txt".into()],
                list: None,
                paths_more: 0,
            },
        );
        let not_written = with_fixes(
            "//a:unfixed",
            hcore::events::FixesData::NotWritten {
                reason: hcore::events::WRITE_FAILED_REASON.into(),
                detail: vec!["permission denied".into()],
                cause: Some(hcore::events::NotWrittenCause::WriteFailed),
            },
        );
        let lines = run(&[
            streamed("//a:exec", hcore::events::FailedIn::Exec),
            streamed("//a:after", hcore::events::FailedIn::AfterRun),
            streamed("//a:before", hcore::events::FailedIn::BeforeRun),
            not_kept,
            written,
            not_written,
        ]);
        let all = lines.concat();
        assert!(!all.contains("//a:exec message"), "a told box: {lines:#?}");
        assert!(all.contains("//a:after message"), "{lines:#?}");
        assert!(all.contains("//a:before message"), "{lines:#?}");
        assert!(
            all.contains("✗ //a:kept · failure_out not kept: create output tar: Not a directory\n"),
            "{lines:#?}"
        );
        assert!(!all.contains("//a:kept message"), "a told box: {lines:#?}");
        assert!(
            all.contains("✗ //a:fixed · fixes written, target still failed"),
            "{lines:#?}"
        );
        assert!(all.contains("\n    a/src.txt\n"), "{lines:#?}");
        assert!(
            all.contains(
                "✗ //a:unfixed · fixes not written: the write failed: permission denied\n"
            ),
            "{lines:#?}"
        );
        for told in ["//a:fixed message", "//a:unfixed message"] {
            assert!(!all.contains(told), "a told box: {lines:#?}");
        }
        assert_eq!(
            lines.last().map(String::as_str),
            Some(
                "6 failed: //a:exec, //a:after, //a:before, //a:kept, //a:fixed +1 more \
                 (heph inspect failure --json <addr>)\n"
            ),
            "{lines:#?}"
        );
    }

    /// The block ends with the rows of the end-of-run box, after the tail and in
    /// the box's order. The view reports that it printed the block, so the end
    /// of the run does not print the box. A failure that a dependency caused
    /// and a stop print nothing here, so the end of the run prints their box.
    #[test]
    fn ci_view_live_block_carries_the_box_rows() {
        let end = BuildEventKind::ResultEnd {
            failure: None,
            duplicate: false,
            upstream_file: None,
            path: Vec::new(),
            addr: hcore::events::test_support::addr("//a:b"),
            error: Some("//a:b: exit status: 1".into()),
            upstream_of: None,
            exit_status: Some("exit status: 1".into()),
            exit_code: None,
            log_tail: Some(hcore::events::LogTailData {
                text: TAIL.into(),
                start_line: 1,
                streamed: false,
            }),
            timed_out: None,
            cancelled: false,
            left_behind: Some(Box::new(hcore::events::LeftBehindData {
                log_path: Some("/h/failures/a_b/log.txt".into()),
                sandbox: None,
                outputs: Some("/h/failures/a_b/out".into()),
                fixes: None,
                log_readable: Some(true),
                ..Default::default()
            })),
        };
        assert_eq!(
            ci_live_log(2, std::slice::from_ref(&end)),
            "ERROR ✗ //a:b · exit status: 1\
             \n  │ … 3 earlier lines\
             \n  │ four\
             \n  │ five\
             \n  full log: /h/failures/a_b/log.txt\
             \n  outputs: /h/failures/a_b/out\
             \n  log: heph log //a:b\n",
        );

        let mut view = CiProgressView::new("Running");
        for kind in [
            end,
            failed_end("//a:c", Some("//a:b"), false, Some(TAIL)),
            failed_end("//a:d", None, true, Some(TAIL)),
        ] {
            view.apply(&ev(1_000, kind));
        }
        assert_eq!(
            view.failures_printed(),
            HashSet::from([hcore::events::test_support::addr("//a:b")])
        );
    }

    /// Two `ResultEnd`s with the same addr print one block.
    #[test]
    fn ci_view_prints_a_root_failure_once() {
        let end = failed_end("//a:b", None, false, Some(TAIL));
        let log = ci_live_log(1, &[end.clone(), end]);
        assert_eq!(log.matches('✗').count(), 1, "{log}");
    }

    /// The set of printed failures is keyed by the end's typed address, args
    /// included. The second end of a variant prints nothing, and another variant
    /// prints its own block. The set holds both addresses as the ends named
    /// them.
    #[test]
    fn ci_view_prints_a_variant_once_by_its_typed_addr() {
        use hcore::events::test_support::addr;
        let linux = failed_end("//a:b@os=linux", None, false, Some(TAIL));
        let darwin = failed_end("//a:b@os=darwin", None, false, Some(TAIL));
        let ends = [linux.clone(), linux, darwin];
        let log = ci_live_log(1, &ends);
        assert_eq!(log.matches('✗').count(), 2, "{log}");

        let mut view = CiProgressView::new("Running");
        for kind in ends {
            view.apply(&ev(1_000, kind));
        }
        assert_eq!(
            view.failures_printed(),
            HashSet::from([addr("//a:b@os=linux"), addr("//a:b@os=darwin")])
        );
    }

    /// An end that lost the culprit's claim prints no box, even when it arrives
    /// before the announcing one. The announcing end prints the only block, and
    /// the finished line counts one failure, one root. The `FileFailed` of a
    /// file culprit prints one block, with the file as its header.
    #[test]
    fn ci_view_prints_no_box_for_a_non_announcing_end() {
        let mut dup = failed_end("//a:b", None, false, Some(TAIL));
        if let BuildEventKind::ResultEnd { duplicate, .. } = &mut dup {
            *duplicate = true;
        }
        assert_eq!(ci_live_log(1, std::slice::from_ref(&dup)), "");

        let announcing = failed_end("//a:b", None, false, Some(TAIL));
        let log = ci_live_log(1, &[dup.clone(), announcing.clone()]);
        assert_eq!(log.matches('✗').count(), 1, "{log}");

        let mut s = BuildState::default();
        for (at, kind) in [
            BuildEventKind::ResultStart {
                addr: "//a:b".into(),
            },
            dup,
            announcing,
        ]
        .into_iter()
        .enumerate()
        {
            s.apply(&ev(at as u64, kind));
        }
        assert_eq!(s.failure_split(), (1, 0), "one root, nothing taken down");

        let file = BuildEventKind::FileFailed {
            failure: None,
            file: "d/BUILD".into(),
            entry: hcore::events::test_support::addr("//d:t"),
            error: "evaluating d/BUILD: boom".into(),
            path: vec!["//d:t".into()],
        };
        let log = ci_live_log(1, &[file.clone(), file]);
        assert_eq!(log.matches('✗').count(), 1, "{log}");
        assert!(log.contains("✗ d/BUILD"), "{log}");
    }

    /// The row of a target that only a query's look started closes, and a run
    /// that ended well still reads as a success.
    #[test]
    fn an_end_that_is_neither_success_nor_failure_counts_as_nothing() {
        let mut never = failed_end("//p:looked", None, true, None);
        if let BuildEventKind::ResultEnd { duplicate, .. } = &mut never {
            *duplicate = true;
        }
        let mut s = BuildState::default();
        let start = BuildEventKind::ResultStart {
            addr: "//p:looked".into(),
        };
        s.apply(&ev(0, start));
        s.apply(&ev(1, never));
        assert_eq!((s.completed, s.errored, s.cancelled), (0, 0, 0));
        assert!(!s.unsuccessful());
        assert_eq!(s.dash.in_flight_count(), 0);
    }

    /// A broken file is announced through `//d:t1`. `//d:t2`, in the same file,
    /// ends as a `duplicate` with `upstream_file` and no `upstream_of`. There is
    /// one block, one root and one failure because of it. Nothing waits for an
    /// announcing end that never comes. The row of `//d:t2` is a dependency
    /// failure under the file's row, not a second failure. The counts are the
    /// same in either order of the two events.
    #[test]
    fn duplicate_end_in_a_broken_file_is_taken_down_by_it() {
        use crate::tui::dashboard::RowState;
        let file = BuildEventKind::FileFailed {
            failure: None,
            file: "d/BUILD".into(),
            entry: hcore::events::test_support::addr("//d:t1"),
            error: "evaluating d/BUILD: boom".into(),
            path: vec!["//d:t1".into()],
        };
        let mut dup = failed_end("//d:t2", None, false, None);
        if let BuildEventKind::ResultEnd {
            duplicate,
            upstream_file,
            ..
        } = &mut dup
        {
            *duplicate = true;
            *upstream_file = Some("d/BUILD".into());
        }
        let start = BuildEventKind::ResultStart {
            addr: "//d:t2".into(),
        };
        let log = ci_live_log(1, &[file.clone(), start.clone(), dup.clone()]);
        assert_eq!(log.matches('✗').count(), 1, "{log}");

        let mut s = BuildState::default();
        for (at, kind) in [file.clone(), start.clone(), dup.clone()]
            .into_iter()
            .enumerate()
        {
            s.apply(&ev(at as u64, kind));
        }
        assert_eq!(s.failure_split(), (1, 1), "the file, and //d:t2 under it");
        assert!(s.root_pending.is_empty(), "{:?}", s.root_pending);
        let t2 = rec(&s, "//d:t2");
        assert_eq!(t2.state, RowState::DepFailed);
        let id = s.dash.id("//d:t2").expect("an id");
        assert_eq!(s.dash.root_of(id), Some("//d:t1"));
        assert_eq!(rec(&s, "//d:t1").state, RowState::Failed);

        let mut s = BuildState::default();
        for (at, kind) in [start, dup, file].into_iter().enumerate() {
            s.apply(&ev(at as u64, kind));
        }
        assert_eq!(s.failure_split(), (1, 1), "the dup end first");
        assert!(s.root_pending.is_empty(), "{:?}", s.root_pending);
        assert_eq!(rec(&s, "//d:t2").state, RowState::DepFailed);
    }

    /// The block of a culprit three deep names how the request reached it,
    /// after the header and before the tail. A culprit that was itself
    /// requested gets no such row. The block of a file names the edge into it.
    #[test]
    fn ci_view_live_block_shows_reached_by() {
        let mut deep = failed_end("//a:t", None, false, Some("one\n"));
        if let BuildEventKind::ResultEnd { path, .. } = &mut deep {
            *path = vec!["//a:root".into(), "//a:mid".into(), "//a:t".into()];
        }
        assert_eq!(
            ci_live_log(1, &[deep]),
            "ERROR ✗ //a:t · exit status: 1\
             \n  │ reached by: //a:root → //a:mid → //a:t\
             \n  │ one\n",
        );

        let mut requested = failed_end("//a:t", None, false, Some("one\n"));
        if let BuildEventKind::ResultEnd { path, .. } = &mut requested {
            *path = vec!["//a:t".into()];
        }
        let log = ci_live_log(1, &[requested]);
        assert!(!log.contains("reached by:"), "{log}");

        let file = BuildEventKind::FileFailed {
            failure: None,
            file: "d/BUILD".into(),
            entry: hcore::events::test_support::addr("//d:t"),
            error: "boom".into(),
            path: vec!["//a:root".into(), "//c:y".into(), "//d:t".into()],
        };
        assert_eq!(
            ci_live_log(1, &[file]),
            "ERROR ✗ d/BUILD\
             \n  │ boom\
             \n  │ reached by: //a:root → //c:y\
             \n  │ evaluated while looking up //d:t, a dependency of //c:y\n",
        );
    }

    /// A target that failed because of a dependency prints nothing live: the
    /// block of that dependency explains it. A stopped target prints nothing
    /// either, because a stop is not a failure.
    #[test]
    fn ci_view_prints_nothing_for_an_upstream_failure_or_a_stop() {
        let upstream = failed_end("//a:c", Some("//a:b"), false, Some(TAIL));
        let stopped = failed_end("//a:d", None, true, Some(TAIL));
        assert_eq!(ci_live_log(10, &[upstream, stopped]), "");
    }

    /// A timeout names its limit as the report does, and a failure with no
    /// status shows its error. No control byte reaches the log: the tail shows
    /// them escaped, and the address and the error drop them. A target that
    /// printed nothing gets no row about it.
    #[test]
    fn ci_view_live_block_words_and_sanitizing() {
        let timed_out = BuildEventKind::ResultEnd {
            failure: None,
            duplicate: false,
            upstream_file: None,
            path: Vec::new(),
            left_behind: None,
            addr: hcore::events::test_support::addr("//e2e:it"),
            error: Some("timed out".into()),
            upstream_of: None,
            exit_status: None,
            exit_code: None,
            log_tail: Some(hcore::events::LogTailData {
                text: "a\x1b[31mred\x1b[0m\r\nb\x07ell\n10%\r20%\n".into(),
                start_line: 1,
                streamed: false,
            }),
            timed_out: Some(hcore::events::TimedOutData {
                timeout_ms: 600_000,
                abandoned: false,
            }),
            cancelled: false,
        };
        assert_eq!(
            ci_live_log(10, std::slice::from_ref(&timed_out)),
            "ERROR ✗ //e2e:it · timed out after 10m (its timeout)\
             \n  │ a\\x1b[31mred\\x1b[0m\
             \n  │ b\\x07ell\
             \n  │ 10%\\r20%\n",
        );
        // `--log-lines` limits a timeout's tail like any failure's.
        assert_eq!(
            ci_live_log(2, &[timed_out]),
            "ERROR ✗ //e2e:it · timed out after 10m (its timeout)\
             \n  │ … 1 earlier line\
             \n  │ b\\x07ell\
             \n  │ 10%\\r20%\n",
        );

        let no_status = BuildEventKind::ResultEnd {
            failure: None,
            duplicate: false,
            upstream_file: None,
            path: Vec::new(),
            left_behind: None,
            addr: hcore::events::test_support::addr("//a:\x1b[2Jb"),
            error: Some("staging\x1b[2J failed".into()),
            upstream_of: None,
            exit_status: None,
            exit_code: None,
            log_tail: Some(hcore::events::LogTailData {
                text: String::new(),
                start_line: 1,
                streamed: false,
            }),
            timed_out: None,
            cancelled: false,
        };
        assert_eq!(
            ci_live_log(10, &[no_status]),
            "ERROR ✗ //a:b\
             \n  │ staging failed\n",
        );
    }

    /// After a stop, the CI summary line starts with `stopped`, as the TUI's
    /// final line does. The rest of the line is the same as without a stop.
    #[test]
    fn ci_summary_says_stopped_after_a_stop() {
        let mut v = CiProgressView::new("Running");
        v.apply(&ev(1_000, execute_start("//a:b")));
        let plain = v.summary_line();
        assert!(plain.starts_with("done "), "{plain}");
        v.set_stopped();
        assert_eq!(v.summary_line(), format!("stopped · {plain}"));
    }

    #[test]
    fn human_bytes_formats_binary_units() {
        assert_eq!(human_bytes(0), "0 B");
        assert_eq!(human_bytes(512), "512 B");
        assert_eq!(human_bytes(1024), "1.0 KiB");
        assert_eq!(human_bytes(1536), "1.5 KiB");
        assert_eq!(human_bytes(1024 * 1024), "1.0 MiB");
        assert_eq!(human_bytes(3 * 1024 * 1024 * 1024u64), "3.0 GiB");
    }

    fn gc_swept(revisions_removed: usize, bytes_removed: u64) -> BuildEventKind {
        BuildEventKind::GcTargetSwept {
            revisions_removed,
            bytes_removed,
        }
    }

    #[test]
    fn gc_header_folds_targets_revisions_bytes() {
        let core = BuildState::new();
        let mut h = GcHeader::new("GC");

        h.apply(&ev(0, gc_swept(2, 1024)));
        h.apply(&ev(1, gc_swept(0, 0))); // zero-removal target still counts as explored

        let seg = ProgressHeader::segment(&h);
        assert!(seg.contains("2 targets"), "{seg}");
        assert!(seg.contains("1.0 KiB"), "{seg}");
        assert_eq!(h.label(), "GC");
        assert!(!h.last_render(&core).is_empty());
    }

    /// The header shows what gc freed of replaced outputs, and why it left the
    /// others.
    #[test]
    fn gc_header_shows_replaced_outputs() {
        let render = |removed, bytes_removed, revisions_left| {
            let mut h = GcHeader::new("GC");
            h.apply(&ev(0, gc_swept(0, 0)));
            h.apply(&ev(
                1,
                BuildEventKind::GcReplacedBlobsSwept {
                    removed,
                    bytes_removed,
                    revisions_left,
                },
            ));
            ProgressHeader::segment(&h)
        };
        assert_eq!(
            render(3, 2048, 0),
            "1 targets · 0 B freed · 3 replaced outputs, 2.0 KiB freed"
        );
        assert_eq!(
            render(0, 0, 1),
            "1 targets · 0 B freed · 0 replaced outputs, 0 B freed (more left in 1 cache entry: \
             in use, or replaced under a day ago while another heph runs)"
        );
    }

    /// The failure-log sweep adds its part after the revisions, and changes
    /// nothing before it. A sweep that has none (`heph tool clean`) does not
    /// mention failure logs.
    #[test]
    fn gc_header_appends_failure_logs() {
        let core = BuildState::new();
        let mut h = GcHeader::new("GC");
        h.apply(&ev(0, gc_swept(2, 1024)));
        let before = ProgressHeader::segment(&h);
        assert_eq!(before, "1 targets · 1.0 KiB freed");

        h.apply(&ev(
            1,
            BuildEventKind::GcFailureLogsSwept {
                removed: 3,
                bytes_removed: 2048,
            },
        ));
        let after = ProgressHeader::segment(&h);
        assert_eq!(after, format!("{before} · 3 failure logs, 2.0 KiB freed"));

        // Only failure logs removed: the final line still prints.
        let mut only = GcHeader::new("GC");
        only.apply(&ev(
            0,
            BuildEventKind::GcFailureLogsSwept {
                removed: 1,
                bytes_removed: 5,
            },
        ));
        assert!(!only.last_render(&core).is_empty());
    }

    #[expect(clippy::too_many_arguments, reason = "the event's fields")]
    fn gc_cache_db(
        file_bytes: u64,
        live_bytes: u64,
        free_bytes: u64,
        mode: &str,
        action: &str,
        freed_bytes: u64,
        needed_bytes: u64,
        available_bytes: u64,
        detail: Option<&str>,
    ) -> BuildEventKind {
        BuildEventKind::GcCacheDb {
            file_bytes,
            wal_bytes: 0,
            live_bytes,
            free_bytes,
            mode: mode.to_string(),
            action: action.to_string(),
            freed_bytes,
            needed_bytes,
            available_bytes,
            detail: detail.map(str::to_string),
        }
    }

    /// The `cache.db` pass is the last segment, in each of its outcomes. A
    /// sweep that did nothing else still prints a final line.
    #[test]
    fn gc_header_renders_the_cache_db_pass() {
        const GIB: u64 = 1 << 30;
        let core = BuildState::new();
        let render = |kind: BuildEventKind| {
            let mut h = GcHeader::new("GC");
            h.apply(&ev(0, gc_swept(1, 1024)));
            h.apply(&ev(1, kind));
            ProgressHeader::segment(&h)
        };

        assert_eq!(
            render(gc_cache_db(
                12 * GIB,
                11 * GIB,
                0,
                "incremental",
                "converted",
                9 * GIB,
                0,
                0,
                None
            )),
            "1 targets · 1.0 KiB freed · cache.db 12.0 GiB (live 11.0 GiB, free 0 B, \
             incremental): converted, freed 9.0 GiB"
        );
        assert_eq!(
            render(gc_cache_db(
                21 * GIB,
                12 * GIB,
                9 * GIB,
                "none",
                "skipped",
                0,
                12 * GIB,
                GIB,
                Some("needs 12.0 GiB free in /h, has 1.0 GiB")
            )),
            "1 targets · 1.0 KiB freed · cache.db 21.0 GiB (live 12.0 GiB, free 9.0 GiB, \
             none): not converted: needs 12.0 GiB free, 1.0 GiB available"
        );
        let locked = render(gc_cache_db(
            GIB,
            GIB,
            0,
            "none",
            "skipped",
            0,
            0,
            0,
            Some("another heph holds the cache's migration lock"),
        ));
        assert!(
            locked.ends_with("none): skipped: another heph holds the cache's migration lock"),
            "{locked}"
        );
        let partial = render(gc_cache_db(
            GIB,
            GIB,
            1024,
            "incremental",
            "vacuumed",
            2048,
            0,
            0,
            Some("stopped early; the next gc continues"),
        ));
        assert!(
            partial.ends_with(
                "incremental): vacuumed, freed 2.0 KiB (stopped early; the next gc continues)"
            ),
            "{partial}"
        );
        let failed = render(gc_cache_db(
            0,
            0,
            0,
            "",
            "failed",
            0,
            0,
            0,
            Some("disk I/O error"),
        ));
        assert!(
            failed.ends_with(" · cache.db: vacuum failed: disk I/O error"),
            "{failed}"
        );

        // Nothing else swept: the cache.db line still prints.
        let mut only = GcHeader::new("GC");
        only.apply(&ev(
            0,
            gc_cache_db(GIB, GIB, 0, "incremental", "unchanged", 0, 0, 0, None),
        ));
        let last = only.last_render(&core);
        assert!(last.ends_with("incremental): unchanged"), "{last}");
    }

    #[test]
    fn build_header_segment_has_counts_and_ignores_gc() {
        let mut core = BuildState::new();
        core.apply(&ev(1, execute_start("//a:b")));
        core.apply(&ev(1, execute_end("//a:b")));
        core.apply(&ev(1, result_end("//a:b", None)));
        let before = core.counts_segment(CountScope::Matched);
        assert_eq!(before, "1 done · 0 cached · 0 failed");
        // A gc event must not change the build counters.
        core.apply(&ev(2, gc_swept(9, 9)));
        assert_eq!(core.counts_segment(CountScope::Matched), before);
    }

    #[test]
    fn has_activity_gates_final_summary() {
        // Empty view (e.g. an inspect/query run): no summary should print.
        let empty = TuiProgressView::new("Spec //a:b");
        assert!(!empty.state.has_activity());

        // Any event of a target counts as activity.
        let mut active = TuiProgressView::new("Running //a:b");
        active.apply(&ev(1, result_start("//a:b")));
        active.apply(&ev(2, result_end("//a:b", None)));
        assert!(active.state.has_activity());
    }

    fn matched(addrs: &[&str], complete: bool) -> BuildEventKind {
        BuildEventKind::Matched {
            addrs: addrs.iter().map(|s| (*s).to_string()).collect(),
            complete,
        }
    }

    /// The header's label ("Running //…", an entrypoint's "Invoking //…") is
    /// never on the line: the command above already names it. That holds while
    /// the matcher streams, while dependencies build, and once the run has
    /// ended.
    #[test]
    fn the_label_is_never_on_the_line() {
        let text = |v: &TuiProgressView| line_text(&v.line("⠋", 1, 200, true));
        let mut v = TuiProgressView::new("Invoking //app:tty");
        v.apply(&ev(0, matched(&["//app:tty"], false)));
        assert!(!text(&v).contains("Invoking"), "streaming: {}", text(&v));
        v.apply(&ev(1, matched(&[], true)));
        v.apply(&ev(2, result_start("//dep:slow")));
        assert!(!text(&v).contains("Invoking"), "building: {}", text(&v));
        v.set_finished(3);
        assert!(!text(&v).contains("Invoking"), "finished: {}", text(&v));
    }

    /// The line and the final summary count the matched targets only, whatever
    /// the scope of the dashboard is. The dashboard opens on every target, and
    /// its `m` toggle never changes the line.
    #[test]
    fn line_and_final_summary_count_matched_targets_only() {
        let mut v = TuiProgressView::new("L");
        v.apply(&ev(0, matched(&["//a:b"], true)));
        v.apply(&ev(1, result_start("//a:b")));
        v.apply(&ev(2, result_end("//a:b", None)));
        // A transitive dep: outside the matched set, counted only under `All`.
        v.apply(&ev(3, result_start("//dep:x")));
        v.apply(&ev(4, result_end("//dep:x", None)));

        // `last_render` prints this segment.
        let segment = |v: &TuiProgressView| v.final_summary_segment();
        let line = |v: &TuiProgressView| line_at(v, 100);
        let check = |v: &TuiProgressView, when: &str| {
            assert!(segment(v).contains("1 / 1 done"), "{when}: {}", segment(v));
            assert!(line(v).contains("1 / 1 done"), "{when}: {}", line(v));
        };
        check(&v, "on the line");
        // `m` on the line does nothing.
        v.toggle_scope();
        assert_eq!(v.list.scope, CountScope::All);
        check(&v, "after `m` on the line");
        // The dashboard shows every target, the line still the matched ones.
        v.open_dashboard();
        check(&v, "dashboard on All");
        v.toggle_scope();
        assert_eq!(v.list.scope, CountScope::Matched);
        check(&v, "dashboard on Matched");
    }

    /// Both summaries, the TUI's final line and the CI log's, end with the
    /// number of families the selection skipped. Neither mentions families when
    /// it skipped none. A selection of nothing but families still prints its
    /// summary.
    #[test]
    fn families_skipped_close_the_summaries_only_when_some() {
        let skipped = |count| BuildEventKind::FamiliesSkipped { count };
        let built = [
            matched(&["//a:b"], true),
            result_start("//a:b"),
            result_end("//a:b", None),
        ];

        let mut tui = TuiProgressView::new("L");
        let mut ci = CiProgressView::new("L");
        for (t, e) in built.iter().enumerate() {
            tui.apply(&ev(t as u64, e.clone()));
            ci.apply(&ev(t as u64, e.clone()));
        }
        let none = tui.final_line().expect("a final line");
        assert!(!none.contains("famil"), "{none}");
        assert!(
            !ci.summary_line().contains("famil"),
            "{}",
            ci.summary_line()
        );

        tui.apply(&ev(9, skipped(3)));
        ci.apply(&ev(9, skipped(3)));
        let line = tui.final_line().expect("a final line");
        assert!(line.ends_with("0 failed · 3 families skipped"), "{line}");
        assert!(ci.prints_summary());
        assert!(
            ci.summary_line().ends_with("miss, 3 families skipped"),
            "{}",
            ci.summary_line()
        );

        let mut only = CiProgressView::new("L");
        only.apply(&ev(0, skipped(1)));
        assert!(only.prints_summary(), "nothing built, one family skipped");
        assert!(
            only.summary_line().ends_with(", 1 family skipped"),
            "{}",
            only.summary_line()
        );
    }

    /// A run where something failed prints the totals line in place of the
    /// summary. That line also ends with the number of families the selection
    /// skipped.
    #[test]
    fn families_skipped_close_the_failure_totals() {
        let run = |events: &[BuildEventKind]| -> Vec<String> {
            let sink = crate::tui::log_sink::LogSink::new_direct_with(std::sync::Arc::new(
                crate::tui::session::SessionSlot::new(),
            ));
            let mut rx = sink.switch_to_buffered();
            let mut v = CiProgressView::new("Running");
            v.set_sink(sink);
            for e in events {
                v.apply(&ev(1, e.clone()));
            }
            v.finish();
            let mut out = Vec::new();
            while let Ok(line) = rx.try_recv() {
                out.push(String::from_utf8(line.bytes).expect("utf-8"));
            }
            out
        };
        let lines = run(&[
            matched(&["//p:bad", "//p:ok"], true),
            BuildEventKind::FamiliesSkipped { count: 2 },
            result_end("//p:ok", None),
            failed_end("//p:bad", None, false, None),
        ]);
        let plain: Vec<&String> = lines.iter().filter(|l| !l.starts_with('✗')).collect();
        assert_eq!(
            plain,
            ["1 failed: //p:bad · 2 families skipped\n"],
            "{lines:#?}"
        );
    }

    #[test]
    fn matched_tracks_done_against_matched_set_only() {
        let mut s = BuildState::new();
        s.apply(&ev(0, matched(&["//a:b", "//c:d"], true)));
        assert_eq!(s.matched_total(), Some(2));
        assert!(s.has_activity(), "Matched alone counts as activity");

        // A transitive dep (not in the matched set) does not advance progress.
        s.apply(&ev(1, result_start("//dep:x")));
        s.apply(&ev(2, result_end("//dep:x", None)));
        assert!(s.summary().contains("matched 0 / 2"), "{}", s.summary());

        // A matched target completing advances it.
        s.apply(&ev(3, result_start("//a:b")));
        s.apply(&ev(4, result_end("//a:b", None)));
        assert!(s.summary().contains("matched 1 / 2"), "{}", s.summary());

        // A duplicate ResultEnd for the same matched addr is idempotent.
        s.apply(&ev(5, result_end("//a:b", None)));
        assert!(s.summary().contains("matched 1 / 2"), "{}", s.summary());
    }

    /// The target's local-hit outcome. The header counts this event, not the
    /// event of the cache tier.
    fn local_cache_hit(addr: &str) -> BuildEventKind {
        BuildEventKind::CacheOutcome {
            addr: addr.into(),
            outcome: CacheOutcomeKind::LocalHit,
            reason: None,
            stale_host_path: None,
        }
    }

    fn remote_cache_hit(addr: &str) -> BuildEventKind {
        BuildEventKind::CacheOutcome {
            addr: addr.into(),
            outcome: CacheOutcomeKind::RemoteHit,
            reason: None,
            stale_host_path: None,
        }
    }

    fn hit_rebuilt(addr: &str, was: hcore::events::CacheHitKind) -> BuildEventKind {
        BuildEventKind::CacheHitRebuilt {
            addr: addr.into(),
            was,
        }
    }

    /// `(local_hits, remote_hits, misses)` as the summary reads them.
    fn cache3(s: &BuildState) -> (u64, u64, u64) {
        (
            s.cache.local_hits(),
            s.cache.remote_hits(),
            s.cache.misses(),
        )
    }

    /// How many matched targets finished, and how many finished from the cache,
    /// computed by a scan of every record. The tests compare the counts that
    /// the model keeps with this scan.
    fn scan_matched(s: &BuildState) -> (usize, usize) {
        use crate::tui::dashboard::RowState as S;
        let recs: Vec<_> = (0..s.dash.id_count())
            .filter_map(|id| s.dash.record(u32::try_from(id).ok()?))
            .filter(|r| r.matched())
            .collect();
        (
            recs.iter()
                .filter(|r| !matches!(r.state, S::Queued | S::Blocked | S::Running))
                .count(),
            recs.iter().filter(|r| r.state == S::Cached).count(),
        )
    }

    /// The same two counts as the render path reports them.
    fn rendered_matched(s: &BuildState) -> (usize, usize) {
        let (done, _, _) = s.matched_progress().expect("a Matched event has landed");
        (done, s.dash.counts(CountScope::Matched).cached)
    }

    #[test]
    fn matched_counters_track_the_full_scan_under_out_of_order_events() {
        // The model keeps `matched ∩ finished` and `matched ∩ cached` as it
        // folds events, and does not scan the records every frame. So each
        // count must move both when a target finishes and when it is matched.
        // `Engine::result` can emit a target's `ResultEnd` before the `Matched`
        // event that names it, so a count that moves only on the result is too
        // low. Compare both with a full scan, after every order of events.
        let mut s = BuildState::new();
        let mut clock = 0u64;
        let mut apply = |s: &mut BuildState, kind| {
            clock += 1;
            s.apply(&ev(clock, kind));
        };

        // These finish, one of them from the cache, before anything is matched.
        apply(&mut s, result_start("//early:a"));
        apply(&mut s, local_cache_hit("//early:a"));
        apply(&mut s, result_end("//early:a", None));
        apply(&mut s, result_start("//early:b"));
        apply(&mut s, result_end("//early:b", None));
        // A transitive dep that is never matched, so neither count may include
        // it.
        apply(&mut s, result_start("//dep:x"));
        apply(&mut s, remote_cache_hit("//dep:x"));
        apply(&mut s, result_end("//dep:x", None));

        apply(
            &mut s,
            matched(
                &["//early:a", "//early:b", "//late:c", "//late:d", "//late:e"],
                false,
            ),
        );
        assert_eq!(
            rendered_matched(&s),
            scan_matched(&s),
            "matched arrives last"
        );
        assert_eq!(rendered_matched(&s), (2, 1));

        // This one finishes after the `Matched` event that named it.
        apply(&mut s, result_start("//late:c"));
        apply(&mut s, remote_cache_hit("//late:c"));
        apply(&mut s, result_end("//late:c", None));
        assert_eq!(
            rendered_matched(&s),
            scan_matched(&s),
            "matched arrives first"
        );
        assert_eq!(rendered_matched(&s), (3, 2));

        // A cache hit on a matched target that has not finished moves neither
        // count: a cached target is one that finished from the cache.
        apply(&mut s, local_cache_hit("//late:d"));
        assert_eq!(
            rendered_matched(&s),
            scan_matched(&s),
            "cache hit, no result"
        );
        assert_eq!(rendered_matched(&s), (3, 2));

        // A matched target that fails still advances the done count: the header
        // reads `4 / 5 done · … · 1 failed`. The scan reads the same states, so
        // it cannot catch a mistake here. Only the literal counts below can.
        apply(&mut s, result_start("//late:e"));
        apply(&mut s, result_end("//late:e", Some("boom".into())));
        assert_eq!(rendered_matched(&s), scan_matched(&s), "matched failure");
        assert_eq!(rendered_matched(&s), (4, 2));

        // A repeated event changes nothing: a duplicate `ResultEnd`, a second
        // cache hit on a cached address, and a `Matched` event that names an
        // address already in the set.
        apply(&mut s, result_end("//early:a", None));
        apply(&mut s, remote_cache_hit("//early:a"));
        apply(&mut s, matched(&["//early:a", "//late:c"], true));
        assert_eq!(rendered_matched(&s), scan_matched(&s), "duplicate events");
        assert_eq!(rendered_matched(&s), (4, 2));
    }

    #[test]
    fn count_scope_toggles_done_and_cached_between_matched_and_all() {
        let mut s = BuildState::new();
        // One matched target plus a transitive dep, both finishing with a cache
        // hit, and a third target still in flight.
        s.apply(&ev(0, matched(&["//a:b"], true)));
        s.apply(&ev(1, result_start("//a:b")));
        s.apply(&ev(2, local_cache_hit("//a:b")));
        s.apply(&ev(3, result_end("//a:b", None)));
        s.apply(&ev(4, result_start("//dep:x")));
        s.apply(&ev(5, local_cache_hit("//dep:x")));
        s.apply(&ev(6, result_end("//dep:x", None)));
        s.apply(&ev(7, result_start("//run:y")));

        // Matched scope: only the matched target is counted.
        let (done, cached, _) = s.count_fields(CountScope::Matched);
        assert_eq!(done, "1 / 1 done", "matched done");
        assert_eq!(cached, "1 cached", "matched cached");

        // All scope: the two finished targets out of all three, the one in
        // flight included, and both cache hits.
        let (done, cached, _) = s.count_fields(CountScope::All);
        assert_eq!(done, "2 / 3 done", "all done");
        assert_eq!(cached, "2 cached", "all cached");
    }

    /// The three count fields `(done, cached, failed)` as the line draws them
    /// (the live-only waiting count is not in the summary). The line counts
    /// the matched scope whatever the dashboard's is.
    fn header_count_fields(v: &TuiProgressView) -> (String, String, String) {
        let line = line_at(v, 100);
        let field = |suffix: &str| {
            line.split(" · ")
                .find(|seg| seg.ends_with(suffix))
                .unwrap_or_default()
                .to_owned()
        };
        (field(" done"), field(" cached"), field(" failed"))
    }

    /// An expected `(done, cached, failed)`.
    fn fields(done: &str, cached: &str, failed: &str) -> (String, String, String) {
        (done.to_string(), cached.to_string(), failed.to_string())
    }

    #[test]
    fn split_header_count_fields_match_the_plain_count_fields() {
        // The line draws its counts from the dashboard's tab counts.
        // `count_fields` renders `Counts` as plain strings for the final
        // summary. The two must be the same text in every branch of the done
        // segment. The line always counts the matched scope, whatever the
        // dashboard's list shows.
        let mut v = TuiProgressView::new("L");
        let agree = |v: &mut TuiProgressView| {
            for scope in [CountScope::Matched, CountScope::All] {
                v.list.scope = scope;
                assert_eq!(
                    header_count_fields(v),
                    v.state.count_fields(CountScope::Matched),
                    "dashboard on {scope:?}"
                );
            }
        };

        // Before any Matched event: the done segment has no denominator, and
        // done is Done + Cached of every target.
        v.apply(&ev(0, execute_start("//a:built")));
        v.apply(&ev(1, execute_end("//a:built")));
        v.apply(&ev(1, result_end("//a:built", None)));
        v.apply(&ev(2, local_cache_hit("//a:cached")));
        v.apply(&ev(2, result_end("//a:cached", None)));
        v.apply(&ev(3, result_start("//a:failed")));
        v.apply(&ev(4, result_end("//a:failed", Some("boom".into()))));
        agree(&mut v);
        // `agree` compares two texts made from the same counts, so it cannot
        // catch a wrong count. Compare the text without a denominator with a
        // literal too.
        assert_eq!(
            header_count_fields(&v),
            fields("2 done", "1 cached", "1 failed"),
        );
        assert_eq!(
            v.state.count_fields(CountScope::All),
            fields("2 / 3 done", "1 cached", "1 failed"),
        );

        // Provisional matched total (`~`): three matched, one finished from the
        // cache, and one with a hit still running. A hit counts once its target
        // ends. The failed target is not matched, so the matched scope leaves
        // it out.
        v.apply(&ev(5, matched(&["//m:x", "//m:y", "//m:z"], false)));
        v.apply(&ev(6, result_start("//m:x")));
        v.apply(&ev(7, local_cache_hit("//m:x")));
        v.apply(&ev(8, local_cache_hit("//m:y")));
        v.apply(&ev(9, result_end("//m:x", None)));
        v.apply(&ev(10, result_start("//m:y")));
        agree(&mut v);
        assert_eq!(
            header_count_fields(&v),
            fields("1 / ~3 done", "1 cached", "0 failed"),
        );
        assert_eq!(
            v.state.count_fields(CountScope::All),
            fields("3 / 6 done", "2 cached", "1 failed"),
        );

        // Matcher resolves: the `~` drops.
        v.apply(&ev(11, matched(&[], true)));
        agree(&mut v);
        assert_eq!(
            header_count_fields(&v),
            fields("1 / 3 done", "1 cached", "0 failed"),
        );
    }

    /// The dashboard opens on every target; `m` there narrows it to the
    /// matched ones and back. On the line, `m` is not a key.
    #[test]
    fn toggle_scope_flips_the_dashboard_scope_only() {
        let mut v = TuiProgressView::new("L");
        assert_eq!(v.list.scope, CountScope::All);
        v.toggle_scope();
        assert_eq!(v.list.scope, CountScope::All, "no toggle on the line");
        v.open_dashboard();
        assert_eq!(v.list.scope, CountScope::All, "the dashboard opens on All");
        v.toggle_scope();
        assert_eq!(v.list.scope, CountScope::Matched);
        v.toggle_scope();
        assert_eq!(v.list.scope, CountScope::All);
    }

    #[test]
    fn matched_progress_is_order_independent() {
        // In `Engine::result`, the spawned target tasks can emit their
        // `ResultEnd` before the `Matched` event arrives. Matched progress must
        // still count the results that already finished.
        let mut s = BuildState::new();
        s.apply(&ev(1, result_start("//a:b")));
        s.apply(&ev(2, result_end("//a:b", None)));
        s.apply(&ev(3, result_start("//c:d")));
        s.apply(&ev(4, result_end("//c:d", None)));
        // Matched arrives last, after both matched targets already finished.
        s.apply(&ev(5, matched(&["//a:b", "//c:d"], true)));
        assert!(s.summary().contains("matched 2 / 2"), "{}", s.summary());
    }

    #[test]
    fn matched_accumulates_incrementally_with_provisional_marker() {
        let mut s = BuildState::new();
        // Stream matches one at a time; total is provisional (`~`) meanwhile.
        s.apply(&ev(1, matched(&["//a:b"], false)));
        assert!(s.summary().contains("matched 0 / ~1"), "{}", s.summary());
        s.apply(&ev(2, matched(&["//c:d"], false)));
        assert_eq!(s.matched_total(), Some(2));
        assert!(s.summary().contains("matched 0 / ~2"), "{}", s.summary());

        // Final marker drops the `~` without adding addrs.
        s.apply(&ev(3, matched(&[], true)));
        assert!(s.summary().contains("matched 0 / 2"), "{}", s.summary());
        assert!(!s.summary().contains('~'), "{}", s.summary());
    }

    #[test]
    fn human_elapsed_starts_compact_then_grows_monotonically() {
        // Under a minute, the text has no padding.
        assert_eq!(human_elapsed(9_000), "9s");
        assert_eq!(human_elapsed(59_000), "59s");
        // Past a minute, width is padded so the field never shrinks.
        for ms in [65_000, 3_600_000, 90_000_000] {
            assert!(human_elapsed(ms).chars().count() >= ELAPSED_MIN_WIDTH);
        }
        // The width never shrinks as time passes from one unit to the next.
        let mut prev = 0usize;
        for secs in [0u64, 30, 59, 60, 600, 3_599, 3_600, 86_399, 86_400] {
            let w = human_elapsed(secs * 1_000).chars().count();
            assert!(w >= prev, "width shrank at {secs}s: {prev} → {w}");
            prev = w;
        }
        assert!(human_elapsed(65_000).contains("1m05s"));
        assert!(human_elapsed(3_725_000).contains("1h02m"));
        assert!(human_elapsed(90_000_000).contains("1d01h"));
    }

    #[test]
    fn human_elapsed_ms_keeps_millis_under_a_minute() {
        assert_eq!(human_elapsed_ms(9_123), "9.123s");
        assert_eq!(human_elapsed_ms(59_007), "59.007s");
        assert_eq!(human_elapsed_ms(500), "0.500s");
        // Past a minute it is the same text as `human_elapsed`.
        assert_eq!(human_elapsed_ms(65_000), human_elapsed(65_000));
    }

    #[test]
    fn elapsed_anchors_to_first_event() {
        let mut s = BuildState::new();
        assert_eq!(s.elapsed_ms(5_000), 0, "no anchor before any event");
        s.apply(&ev(2_000, result_start("//a:b")));
        // Later events do not move the anchor backward or forward.
        s.apply(&ev(4_000, result_end("//a:b", None)));
        assert_eq!(s.elapsed_ms(9_000), 7_000);
    }

    /// A request's `RequestConfig`, sent before anything resolves, starts the
    /// clock on its own. While a provider is slow, no target event arrives, and
    /// the line must still count the seconds. The first target event does not
    /// move the start of the clock. The test `tui_clock_ticks_during_slow_get`
    /// of `bin-e2e` checks the same in the shipped binary.
    #[test]
    fn elapsed_ticks_from_request_config() {
        let mut v = TuiProgressView::new("L");
        v.apply(&ev(
            1_000,
            BuildEventKind::RequestConfig {
                max_workers: 4,
                fail_fast: false,
                scratch_disabled: false,
                resources: Default::default(),
                units: Default::default(),
            },
        ));
        for (now, clock) in [(2_000, "1s · 0 done"), (4_000, "3s · 0 done")] {
            let lines = v.snapshot_lines(now, 100);
            let line = lines.first().map(ToString::to_string).unwrap_or_default();
            assert!(line.contains(clock), "at {now}: {line}");
        }
        v.apply(&ev(6_000, result_start("//a:b")));
        let lines = v.snapshot_lines(7_000, 100);
        let line = lines.first().map(ToString::to_string).unwrap_or_default();
        assert!(
            line.starts_with("6s · ") || line.contains(" 6s · "),
            "{line}"
        );
    }

    /// The frame of `heph session show` is the line, then the dashboard's All
    /// list with its titles and at most 15 rows. It has no key hints, and its
    /// durations use the clock it is given.
    #[test]
    fn snapshot_lines_render_one_plain_frame() {
        let mut v = TuiProgressView::new("L");
        v.apply(&ev(0, matched(&["//a:slow", "//a:locked"], true)));
        v.apply(&ev(0, result_start("//a:slow")));
        v.apply(&ev(
            0,
            BuildEventKind::ResultLockWaitStart {
                addr: "//a:locked".into(),
                holder_pid: Some(4242),
                in_use_by_readers: false,
            },
        ));
        let text: Vec<String> = v
            .snapshot_lines(65_000, 100)
            .iter()
            .map(ToString::to_string)
            .collect();
        let line = text.first().expect("the line");
        assert!(line.contains("1m05s · 0 / 2 done"), "{line}");
        assert!(!line.contains('⇥'), "no key hint on a print: {line}");
        assert!(
            text.get(1).is_some_and(|t| t.contains("TARGET")),
            "{text:?}"
        );
        for addr in ["//a:slow", "//a:locked"] {
            assert_eq!(
                text.iter().skip(1).filter(|l| l.contains(addr)).count(),
                1,
                "{addr} listed once: {text:?}"
            );
        }
        assert!(
            text.iter().all(|l| !l.trim().is_empty()),
            "no padding rows: {text:?}"
        );
        assert!(
            !text
                .iter()
                .any(|l| l.contains("esc") || l.contains("ctrl-c")),
            "no hint row: {text:?}"
        );

        // Capped at 15 rows, whatever the build's size.
        let mut big = TuiProgressView::new("L");
        let addrs: Vec<String> = (0..40).map(|i| format!("//b:t{i:02}")).collect();
        let refs: Vec<&str> = addrs.iter().map(String::as_str).collect();
        big.apply(&ev(0, matched(&refs, true)));
        let rows = big
            .snapshot_lines(1_000, 100)
            .iter()
            .filter(|l| l.to_string().contains("//b:t"))
            .count();
        assert_eq!(rows, usize::from(SNAPSHOT_ROWS));
    }

    fn lock_wait_start(addr: &str, pid: u32) -> BuildEventKind {
        BuildEventKind::ResultLockWaitStart {
            addr: addr.into(),
            holder_pid: Some(pid),
            in_use_by_readers: false,
        }
    }

    #[test]
    fn header_items_are_freestanding_without_separators() {
        // A count field must hold no ` · `, because `counts_segment` adds the
        // separators.
        let mut core = BuildState::new();
        core.apply(&ev(0, matched(&["//a:b"], false)));
        core.apply(&ev(1, execute_start("//a:b")));
        for scope in [CountScope::Matched, CountScope::All] {
            let (done, cached, failed) = core.count_fields(scope);
            for text in [done, cached, failed] {
                assert!(!text.contains('·'), "field baked in a separator: {text}");
            }
        }
        assert_eq!(
            core.counts_segment(CountScope::Matched),
            "0 / ~1 done · 0 cached · 0 failed"
        );
    }

    #[test]
    fn slash_filters_the_dashboard_list_enter_keeps_esc_clears() {
        let mut v = TuiProgressView::new("L");
        v.apply(&ev(0, matched(&["//web:server", "//api:server"], true)));
        for (t, addr) in [(1, "//web:server"), (3, "//api:server")] {
            v.apply(&ev(t, result_start(addr)));
            v.apply(&ev(t + 1, result_end(addr, None)));
        }

        // `/` on the line is a no-op: the line has no list to filter.
        v.search_start();
        assert!(!v.is_searching());

        v.open_dashboard();
        v.search_start();
        assert!(v.is_searching());
        for c in "apz".chars() {
            v.search_input(c);
        }
        let typo = dash_frame(&mut v, 10).join("\n");
        assert!(!typo.contains("//api:server"), "{typo}");
        assert!(
            typo.contains("/apz"),
            "the prompt replaces the hints: {typo}"
        );
        v.search_backspace(); // "ap"
        let fixed = dash_frame(&mut v, 10).join("\n");
        assert!(fixed.contains("//api:server"), "{fixed}");
        assert!(!fixed.contains("//web:server"), "{fixed}");

        // Enter confirms: input mode ends but the filter stays applied.
        v.search_confirm();
        assert!(!v.is_searching());
        assert!(v.has_active_filter());
        let kept = dash_frame(&mut v, 10).join("\n");
        assert!(!kept.contains("//web:server"), "{kept}");

        // Esc clears the filter, and the dashboard stays open.
        v.search_cancel();
        assert!(!v.has_active_filter());
        assert!(!v.is_on_main_view());
        let cleared = dash_frame(&mut v, 10).join("\n");
        assert!(
            cleared.contains("//web:server") && cleared.contains("//api:server"),
            "{cleared}"
        );
    }

    #[test]
    fn hold_after_finish_only_off_main_view() {
        let mut v = TuiProgressView::new("L");
        // On the main view, the default, heph exits when the run ends.
        assert!(!v.hold_after_finish());
        // On another tab, the view stays open.
        v.tab(true);
        assert!(v.hold_after_finish());
    }

    #[test]
    fn finished_dashboard_hints_say_how_to_leave() {
        use crate::tui::app::TUIAppView;
        // Wide enough for the whole hint row: at 100 columns it is cut before
        // `ctrl-c stop`.
        fn hints(v: &mut TuiProgressView) -> String {
            v.render_full(0, 140, 14)
                .last()
                .map(ToString::to_string)
                .unwrap_or_default()
        }
        let mut v = TuiProgressView::new("L");
        v.open_dashboard();
        // While the run is live, the hint row offers to stop it.
        let live = hints(&mut v);
        assert!(live.contains("ctrl-c stop"), "{live}");

        // Once it has ended there is nothing to stop: `q` leaves.
        v.set_finished(0);
        let hints = hints(&mut v);
        assert!(hints.contains("q or esc leave"), "{hints}");
        assert!(!hints.contains("ctrl-c"), "{hints}");
    }

    #[test]
    fn elapsed_clock_freezes_after_finish() {
        use crate::tui::app::TUIAppView;
        let mut v = TuiProgressView::new("L");
        v.apply(&ev(0, execute_start("//a:b"))); // anchor the clock at t=0
        v.open_dashboard();

        // While the run is live, two frames at different times show different
        // elapsed times, on the dashboard's title and on the line.
        let title = |v: &mut TuiProgressView, now: u64| dash_frame(v, now)[0].clone();
        let header = |v: &TuiProgressView, now: u64| line_at(v, now);
        assert_ne!(title(&mut v, 5_000), title(&mut v, 9_000));
        assert_ne!(header(&v, 5_000), header(&v, 9_000));

        // After the finish, both are the same whatever `now_ms` is.
        v.set_finished(50_000);
        assert_eq!(title(&mut v, 100_000), title(&mut v, 999_000));
        assert_eq!(header(&v, 100_000), header(&v, 999_000));
    }

    /// A target still open when the run ended (a stopped run) stops counting
    /// with the run's clock: on the dashboard's rows, on its target screen,
    /// and on the line's spotlight.
    #[test]
    fn an_open_target_stops_counting_when_the_run_ends() {
        use crate::tui::app::TUIAppView;
        let mut v = TuiProgressView::new("L");
        v.apply(&ev(0, execute_start("//a:b")));
        v.set_stopped();
        v.set_finished(20_000);
        let line = |v: &TuiProgressView, now: u64| v.render("⠋", now, 120, 1)[0].to_string();
        assert_eq!(line(&v, 30_000), line(&v, 90_000), "the line's spotlight");
        v.open_dashboard();
        assert_eq!(
            dash_frame(&mut v, 30_000),
            dash_frame(&mut v, 90_000),
            "the list"
        );
        v.open_selected(false);
        assert_eq!(
            dash_frame(&mut v, 30_000),
            dash_frame(&mut v, 90_000),
            "the target screen"
        );
    }

    /// The prompt row names the oldest request and how many are pending, and
    /// offers Enter. Its ✦ flashes once a second unless motion is reduced.
    #[test]
    fn approval_prompt_row_names_the_oldest_and_counts() {
        let center = crate::tui::approval::ApprovalCenter::new();
        let build = center.build();
        let r1 = center.request(&build, "//a:1".to_string(), vec![]);
        let _r2 = center.request(&build, "//a:2".to_string(), vec![]);
        let mut view = TuiProgressView::new("run").with_approval(center.clone());
        view.motion = true;
        let row = |v: &TuiProgressView, now: u64| v.render("⠋", now, 200, 2)[0].to_string();
        assert_eq!(
            row(&view, 0),
            "✦ approval required: //a:1 · 2 pending · enter to review"
        );
        // The whole row is yellow, and bold up to the end of the address.
        let spans = &view.render("⠋", 0, 200, 2)[0].spans;
        let bold = Style::default()
            .fg(Color::Yellow)
            .add_modifier(Modifier::BOLD);
        let styled: Vec<(&str, Style)> = spans
            .iter()
            .filter(|s| !s.content.is_empty())
            .map(|s| (s.content.as_ref(), s.style))
            .collect();
        assert_eq!(
            styled.get(..3),
            Some(
                &[
                    ("✦", bold),
                    (" approval required: //a:1", bold),
                    (
                        " · 2 pending · enter to review",
                        Style::default().fg(Color::Yellow)
                    ),
                ][..]
            ),
            "{styled:?}"
        );
        assert!(row(&view, 1_000).starts_with("❖ "), "{}", row(&view, 1_000));
        view.motion = false;
        assert!(
            row(&view, 1_000).starts_with("✦ "),
            "reduced motion: static"
        );
        let _decided = center.respond(r1.seq, true, Vec::new());
        assert_eq!(
            row(&view, 0),
            "✦ approval required: //a:2 · enter to review",
            "no count for one"
        );
    }

    /// The Done and Cached tabs list every target the run touched, until `m`
    /// narrows them to the matched targets. A failure is in neither.
    #[test]
    fn done_and_cached_tabs_follow_the_count_scope() {
        use crate::tui::dashboard::Tab;
        let mut v = TuiProgressView::new("L");
        v.apply(&ev(0, matched(&["//a:top", "//a:hit", "//a:bad"], true)));
        for (addr, hit, error) in [
            ("//a:top", false, None),
            ("//dep:lib", false, None),
            ("//a:hit", true, None),
            ("//dep:hit", true, None),
            ("//a:bad", false, Some("boom".to_owned())),
        ] {
            v.apply(&ev(1, result_start(addr)));
            if hit {
                v.apply(&ev(2, local_cache_hit(addr)));
            }
            v.apply(&ev(3, result_end(addr, error)));
        }
        v.open_dashboard();
        let list = |v: &mut TuiProgressView, tab: Tab| {
            v.list.set_tab(tab);
            dash_frame(v, 10).join("\n")
        };

        let done = list(&mut v, Tab::Done);
        assert!(
            done.contains("//a:top") && done.contains("//dep:lib"),
            "{done}"
        );
        assert!(!done.contains("//a:bad"), "{done}");
        let cached = list(&mut v, Tab::Cached);
        assert!(
            cached.contains("//a:hit") && cached.contains("//dep:hit"),
            "{cached}"
        );

        v.toggle_scope();
        let done = list(&mut v, Tab::Done);
        assert!(done.contains("//a:top"), "{done}");
        assert!(
            !done.contains("//dep:lib") && !done.contains("//a:bad"),
            "{done}"
        );
        let cached = list(&mut v, Tab::Cached);
        assert!(
            cached.contains("//a:hit") && !cached.contains("//dep:hit"),
            "{cached}"
        );
    }

    #[test]
    fn a_failed_row_keeps_its_error_on_one_line() {
        // In ratatui, a `\n` inside a `Span` does not wrap: it corrupts the
        // dashboard's screen. The errors on the Failed tab often hold several
        // lines of stderr.
        use crate::tui::dashboard::Tab;
        let mut v = TuiProgressView::new("L");
        v.apply(&ev(0, result_start("//a:bad")));
        v.apply(&ev(
            1,
            result_end("//a:bad", Some("first line\nsecond line".into())),
        ));
        v.open_dashboard();
        v.list.set_tab(Tab::Failed);

        let lines = dash_frame(&mut v, 0);
        assert_eq!(
            lines.len(),
            14,
            "a multi-line error must not grow the frame"
        );
        let text = lines.join("\n");
        assert!(text.contains("//a:bad"), "{text}");
        assert!(!text.contains("second line"), "{text}");
    }

    /// The LAST LINE column shows the latest line of a running target, and the
    /// new one once the log grew. The view's background thread makes every call
    /// to the log reader, never the thread that draws frames. The test
    /// `frame_does_no_io` checks the same for the list alone.
    #[test]
    fn last_line_column_reads_off_the_frame_thread() {
        use std::sync::Mutex;
        use std::time::{Duration, Instant};

        #[derive(Default)]
        struct Reader {
            log: Mutex<Vec<u8>>,
            threads: Mutex<Vec<std::thread::ThreadId>>,
        }
        impl crate::tui::dashboard::LogReader for Reader {
            fn size(&self, addr: &str) -> Option<u64> {
                self.threads
                    .lock()
                    .expect("threads")
                    .push(std::thread::current().id());
                (addr == "//a:run").then(|| self.log.lock().expect("log").len() as u64)
            }
            fn tail(&self, addr: &str, max: usize) -> Option<Vec<u8>> {
                self.threads
                    .lock()
                    .expect("threads")
                    .push(std::thread::current().id());
                let log = self.log.lock().expect("log");
                (addr == "//a:run").then(|| log[log.len().saturating_sub(max)..].to_vec())
            }
        }

        let reader = std::sync::Arc::new(Reader::default());
        reader
            .log
            .lock()
            .expect("log")
            .extend_from_slice(b"Compiling a\n");
        let mut v = TuiProgressView::new("L").with_log_reader(reader.clone());
        v.apply(&ev(0, result_start("//a:run")));
        v.apply(&ev(1, execute_start("//a:run")));
        // The line alone starts no reader thread; the first dashboard frame does.
        let _line = v.render("⠋", 0, 120, 4);
        assert!(
            v.tails.is_none(),
            "a reader thread before any dashboard frame"
        );
        v.open_dashboard();

        // Draws frames until the row shows `want`. They are 300 ms apart on the
        // view's clock, more than the shortest time between two reads.
        let mut now = 1_000;
        let mut until = |v: &mut TuiProgressView, want: &str| {
            let deadline = Instant::now() + Duration::from_secs(10);
            loop {
                now += 300;
                let text = dash_frame(v, now).join("\n");
                if text
                    .lines()
                    .any(|r| r.contains("//a:run") && r.trim_end().ends_with(want))
                {
                    return;
                }
                assert!(Instant::now() < deadline, "never showed {want:?}\n{text}");
                std::thread::sleep(Duration::from_millis(5));
            }
        };
        until(&mut v, "Compiling a");
        reader
            .log
            .lock()
            .expect("log")
            .extend_from_slice(b"Compiling b\n");
        until(&mut v, "Compiling b");

        let me = std::thread::current().id();
        let threads = reader.threads.lock().expect("threads");
        assert!(!threads.is_empty());
        assert!(
            threads.iter().all(|t| *t != me),
            "a frame called the log reader"
        );
    }

    #[test]
    fn the_live_op_index_holds_only_open_ops_not_the_whole_run() {
        // The model keeps the record of every target. None of these 2,000 gets a
        // `ResultEnd`, so all stay Running. A frame walks the index of open ops
        // instead, which holds only what is in flight.
        let mut s = BuildState::new();
        for i in 0..2_000 {
            let addr = format!("//pkg{i}:t");
            s.apply(&ev(0, execute_start(&addr)));
            s.apply(&ev(1, execute_end(&addr)));
        }
        // Three targets left mid-flight: two executing, one writing to cache.
        s.apply(&ev(2, execute_start("//live:a")));
        s.apply(&ev(2, execute_start("//live:b")));
        s.apply(&ev(2, local_write_start("//live:c")));

        assert_eq!(s.dash.counts(CountScope::All).running, 2_003);
        assert_eq!(
            open_addrs(&s),
            ["//live:a", "//live:b", "//live:c"],
            "the frame path only walks the live ops"
        );
        assert_eq!(executing(&s), 2, "only Execute holds a worker slot");
    }

    #[test]
    fn open_op_index_survives_duplicate_and_mismatched_boundaries() {
        // The model keeps the index beside the open-op bit of each record. The
        // two must agree after every order of events that the fold accepts.
        let open_recs = |s: &BuildState| -> Vec<(u32, Option<Op>)> {
            let mut v: Vec<_> = (0..s.dash.id_count())
                .filter_map(|id| {
                    let id = u32::try_from(id).ok()?;
                    let r = s.dash.record(id)?;
                    r.op_open().then(|| (id, r.op()))
                })
                .collect();
            v.sort_unstable_by_key(|&(id, _)| id);
            v
        };
        let rescan = |s: &BuildState| {
            open_recs(s)
                .iter()
                .filter(|(_, op)| *op == Some(Op::Execute))
                .count()
        };
        let mut s = BuildState::new();
        let steps = [
            execute_start("//a:1"),
            execute_start("//a:2"),
            // A second start on an open target closes the first span and opens
            // another, so the target still holds one slot.
            execute_start("//a:1"),
            // A mismatched close is ignored: //a:1 is executing, not writing.
            local_write_end("//a:1"),
            // Execute → LocalCacheWrite on //a:2 releases its worker slot but
            // leaves the target open.
            local_write_start("//a:2"),
            execute_end("//a:1"),
            // A duplicate close is a no-op.
            execute_end("//a:1"),
            local_write_end("//a:2"),
        ];
        for (i, kind) in steps.into_iter().enumerate() {
            s.apply(&ev(i as u64, kind));
            assert_eq!(executing(&s), rescan(&s), "after step {i}");
            let mut index: Vec<(u32, Option<Op>)> =
                s.dash.open_ops().map(|(id, r)| (id, r.op())).collect();
            index.sort_unstable_by_key(|&(id, _)| id);
            assert_eq!(
                index,
                open_recs(&s),
                "index drifted from the records after step {i}"
            );
        }
        assert_eq!(executing(&s), 0);
        assert!(open_addrs(&s).is_empty(), "nothing left open");
        assert_eq!(s.dash.id_count(), 2, "both targets stay in the history");
    }

    /// `System` with allocation counters per thread. Only the test binary uses
    /// it, not the shipped one.
    struct CountingAlloc;

    use std::cell::Cell;

    thread_local! {
        /// Allocations made by this thread. A `Cell` with a const initializer
        /// never allocates and has no destructor, so the allocator can change it
        /// without calling itself.
        static ALLOCS: Cell<usize> = const { Cell::new(0) };
        /// Bytes this thread allocated minus the bytes it freed. Signed: a
        /// block freed here may have been allocated on another thread.
        static LIVE: Cell<isize> = const { Cell::new(0) };
        /// The most `LIVE` has been since [`live_bytes_during`] last reset it.
        static PEAK: Cell<isize> = const { Cell::new(0) };
    }

    /// Moves this thread's live-byte count by `delta`.
    fn live_add(delta: isize) {
        let live = LIVE.with(|c| {
            let live = c.get().wrapping_add(delta);
            c.set(live);
            live
        });
        PEAK.with(|p| p.set(p.get().max(live)));
    }

    fn signed(n: usize) -> isize {
        isize::try_from(n).unwrap_or(isize::MAX)
    }

    // SAFETY: every method forwards to `System`, which upholds the `GlobalAlloc`
    // contract. The wrapper adds no assumptions of its own. The counters are
    // const-initialised thread-local `Cell`s. They never allocate and have no
    // destructor, so a change to them cannot re-enter the allocator.
    unsafe impl std::alloc::GlobalAlloc for CountingAlloc {
        unsafe fn alloc(&self, layout: std::alloc::Layout) -> *mut u8 {
            ALLOCS.with(|c| c.set(c.get() + 1));
            // SAFETY: `layout` is forwarded unchanged from the caller.
            let p = unsafe { std::alloc::System.alloc(layout) };
            if !p.is_null() {
                live_add(signed(layout.size()));
            }
            p
        }

        unsafe fn alloc_zeroed(&self, layout: std::alloc::Layout) -> *mut u8 {
            ALLOCS.with(|c| c.set(c.get() + 1));
            // SAFETY: `layout` is forwarded unchanged from the caller.
            let p = unsafe { std::alloc::System.alloc_zeroed(layout) };
            if !p.is_null() {
                live_add(signed(layout.size()));
            }
            p
        }

        unsafe fn realloc(
            &self,
            ptr: *mut u8,
            layout: std::alloc::Layout,
            new_size: usize,
        ) -> *mut u8 {
            ALLOCS.with(|c| c.set(c.get() + 1));
            // SAFETY: `ptr`, `layout` and `new_size` are forwarded unchanged.
            let p = unsafe { std::alloc::System.realloc(ptr, layout, new_size) };
            if !p.is_null() {
                live_add(signed(new_size).wrapping_sub(signed(layout.size())));
            }
            p
        }

        unsafe fn dealloc(&self, ptr: *mut u8, layout: std::alloc::Layout) {
            // SAFETY: `ptr` and `layout` are forwarded unchanged from the caller.
            unsafe { std::alloc::System.dealloc(ptr, layout) };
            live_add(-signed(layout.size()));
        }
    }

    #[global_allocator]
    static ALLOCATOR: CountingAlloc = CountingAlloc;

    /// Allocations `f` makes on this thread.
    fn allocs_during(f: impl FnOnce()) -> usize {
        let before = ALLOCS.with(Cell::get);
        f();
        ALLOCS.with(Cell::get).saturating_sub(before)
    }

    /// Three values: what `f` returns, the heap bytes that `f` allocated on this
    /// thread minus the bytes it freed, and the highest value of that
    /// difference while `f` ran.
    fn live_bytes_during<T>(f: impl FnOnce() -> T) -> (T, isize, isize) {
        let before = LIVE.with(Cell::get);
        PEAK.with(|p| p.set(before));
        let out = f();
        (
            out,
            LIVE.with(Cell::get).wrapping_sub(before),
            PEAK.with(Cell::get).wrapping_sub(before),
        )
    }

    /// Gives `state` the events of a build of 100,000 targets. The matcher
    /// streams the addresses in batches, then each target starts. A tenth of
    /// the targets come from the cache, and the rest run.
    fn fold_100k(state: &mut impl FnMut(&BuildEvent)) {
        const N: usize = 100_000;
        const BATCH: usize = 1_000;
        let addr = |i: usize| format!("//pkg/sub{}/dir{}:target_{i}", i % 997, i % 31);
        let mut t = 0;
        let mut ev = |kind: BuildEventKind| {
            t += 1;
            state(&BuildEvent {
                fetch: None,
                at_unix_ms: 1_700_000_000_000 + t,
                kind,
            });
        };
        for b in 0..N / BATCH {
            ev(BuildEventKind::Matched {
                addrs: (b * BATCH..(b + 1) * BATCH).map(addr).collect(),
                complete: b + 1 == N / BATCH,
            });
        }
        // Every result starts before any target runs, because the engine starts
        // the result of a dependent while it waits on its deps. So at the peak
        // the whole build is in flight.
        for i in 0..N {
            ev(BuildEventKind::ResultStart { addr: addr(i) });
        }
        for i in 0..N {
            let a = addr(i);
            if i % 10 == 0 {
                ev(BuildEventKind::CacheOutcome {
                    addr: a.clone(),
                    outcome: hcore::events::CacheOutcomeKind::LocalHit,
                    reason: None,
                    stale_host_path: None,
                });
            } else {
                ev(BuildEventKind::ExecuteStart {
                    output_groups: Vec::new(),
                    log_not_streamed: false,
                    addr: a.clone(),
                    driver: "exec".into(),
                    cache: true,
                    declared: None,
                    reserved: None,
                    queued_ms: None,
                    admitted: None,
                });
                ev(BuildEventKind::ExecuteEnd {
                    addr: a.clone(),
                    error: None,
                });
            }
            ev(BuildEventKind::ResultEnd {
                failure: None,
                duplicate: false,
                upstream_file: None,
                path: Vec::new(),
                left_behind: None,
                cancelled: false,
                addr: hcore::events::test_support::addr(&a),
                error: None,
                upstream_of: None,
                exit_status: None,
                exit_code: None,
                log_tail: None,
                timed_out: None,
            });
        }
    }

    /// The memory budget of the view: after a build of 100,000 targets, the
    /// heap of the whole [`BuildState`], the dashboard's model included, is
    /// under 25 MB. The allocator counts it, not the `size_of` a record. It
    /// holds at the end of the build and at the peak, with every result in
    /// flight. The measured values are about 15.5 MB at the end and 16.2 MB at
    /// the peak. Sets keyed by `String` would put the end at about 35 MB.
    #[test]
    fn heap_at_100k_targets() {
        const BUDGET: isize = 25 * 1024 * 1024;
        // A `ResultEnd` carries a typed `Addr`, interned in a process-wide
        // table that outlives the view. Intern the addresses of the build first,
        // so that the count is the view's own heap.
        fold_100k(&mut |_| {});
        let (state, end, peak) = live_bytes_during(|| {
            let mut s = BuildState::new();
            fold_100k(&mut |e| s.apply(e));
            s
        });
        assert_eq!(state.dash.id_count(), 100_000);
        assert_eq!(
            state.dash.counts(CountScope::All).finished_ok(),
            100_000,
            "the scripted build ran to the end",
        );
        assert_eq!(state.completed, 100_000);
        for (when, bytes) in [("at the end", end), ("at the peak", peak)] {
            assert!(
                bytes < BUDGET,
                "the view holds {bytes} B {when} of a 100k-target build (budget {BUDGET})",
            );
        }
        drop(state);
    }

    #[test]
    fn a_dashboard_frame_allocates_the_same_at_1k_and_20k_targets() {
        // The list shows about 20 rows, so one frame must allocate the same
        // whether its tab holds 1k or 20k targets. Without this, a frame could
        // format every row of the tab and then drop the rows outside the window.
        // The test counts allocations, not bytes, because the filter's match
        // buffer is one allocation of `O(n)` bytes.
        use crate::tui::dashboard::Tab;
        fn run_of(n: usize) -> TuiProgressView {
            let mut v = TuiProgressView::new("bench");
            let addrs: Vec<String> = (0..n)
                .map(|i| format!("//p{:05}:t{i}", (i * 7919) % n))
                .collect();
            v.apply(&ev(
                0,
                matched(&addrs.iter().map(String::as_str).collect::<Vec<_>>(), true),
            ));
            for (i, a) in addrs.iter().enumerate() {
                v.apply(&ev(1, result_start(a)));
                if i % 3 == 0 {
                    v.apply(&ev(2, local_cache_hit(a)));
                }
                let error = (i % 3 == 1).then(|| "boom".to_owned());
                v.apply(&ev(3, result_end(a, error)));
            }
            v.open_dashboard();
            v
        }
        fn frame_allocs(v: &mut TuiProgressView, tab: Tab, filter: &str) -> usize {
            v.list.set_tab(tab);
            let _kept = v.list.escape();
            if !filter.is_empty() {
                v.list.filter_start();
                filter.chars().for_each(|c| v.list.filter_input(c));
                v.list.filter_confirm();
            }
            // The first frame fills the filter cache and sets the selection, so
            // measure the second one.
            let settled: Vec<String> = v
                .render_full(0, 120, 30)
                .iter()
                .map(ToString::to_string)
                .collect();
            // Make sure that the tab is not empty: the footer counts rows only
            // when the list overflows the screen.
            assert!(
                settled
                    .iter()
                    .any(|l| l.contains(" of ") || l.contains(" match")),
                "the measured frame does not overflow its list: {settled:#?}",
            );
            allocs_during(|| drop(v.render_full(0, 120, 30)))
        }

        let mut small = run_of(1_000);
        let mut big = run_of(20_000);
        for tab in [Tab::All, Tab::Done, Tab::Cached, Tab::Failed] {
            // Without a filter, then with one. A filter is tried against every
            // row, so it can make a frame's cost grow with the list by itself.
            for filter in ["", "t7"] {
                let s = frame_allocs(&mut small, tab, filter);
                let b = frame_allocs(&mut big, tab, filter);
                assert!(
                    b <= s + 64,
                    "{tab:?} tab (filter {filter:?}): {s} allocations for a frame \
                     over 1k targets but {b} over 20k — per-frame cost still \
                     scales with the list length",
                );
            }
        }
    }

    /// The title of the full screens and [`BuildState::counts`] give the same
    /// done count and the same total, `~` included. That holds in either scope,
    /// and before, during and after the matcher streams.
    #[test]
    fn title_and_line_agree() {
        let mut v = TuiProgressView::new("heph r build //p:...");
        let t0 = 1_700_000_000_000;
        let ev = |ms: u64, kind| BuildEvent {
            fetch: None,
            at_unix_ms: t0 + ms,
            kind,
        };
        let mut steps = vec![
            ev(
                0,
                BuildEventKind::ResultStart {
                    addr: "//p:a".into(),
                },
            ),
            ev(1, matched(&["//p:a", "//p:b"], false)),
            ev(2, matched(&["//p:a", "//p:b", "//p:c"], true)),
        ];
        steps.reverse();
        loop {
            for scope in [CountScope::Matched, CountScope::All] {
                v.list.scope = scope;
                let parts = v.title_parts(t0 + 5_000);
                let title = parts.title();
                let tilde = if title.provisional { "~" } else { "" };
                let Counts { done, total, .. } = v.state.counts(scope);
                assert_eq!(title.done.to_string(), done, "{scope:?}");
                assert_eq!(
                    title.total.map(|n| format!("{tilde}{n}")),
                    total,
                    "{scope:?}"
                );
            }
            let Some(e) = steps.pop() else { break };
            v.apply(&e);
        }
    }
}
