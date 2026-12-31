//! Refresh ahead: when a presented credential file is rewritten before the
//! material in it expires.
//!
//! The decisions are pure: they do no IO and spawn nothing. They are the
//! [`Clock`], the refresh point and its jitter, the [`next_action`] a run's
//! timer asks on every wake, and the [`refresh_plan`] that `heph auth explain`
//! predicts from. `RunRefresher` is the task that drives them for a run.
//!
//! Every constant here is engine-internal: none reaches a hash, a def or a
//! config file.

use crate::engine::credential::FilesWritten;
use crate::engine::live_credential::{CannotRefresh, FailReason, LiveCredential, Origin, Outcome};
use crate::engine::request_state::RequestState;
use crate::engine::wall_clock::WallClock;
use hcore::diagnostic::{Hint, HintKind};
use hcore::events::{
    BuildEventKind, CannotRefreshReason, CredentialRefreshData, RefreshFailReason, RefreshFrom,
    RefreshOutcome, RefreshVia, SnapshotOnlyReason,
};
use hmodel::htaddr::Addr;
use hplugin::credential::{Material, SKEW_MARGIN};
use std::sync::atomic::{AtomicBool, Ordering};
use std::sync::{Arc, Weak};
use std::time::{Duration, SystemTime};

/// The lead's life-proportional part is capped here: a 12-hour token is
/// refreshed six minutes before it ends, not three hours.
const LEAD_CAP: Duration = Duration::from_secs(5 * 60);

/// The jitter is under `min(life / 20, JITTER_CAP)`.
const JITTER_CAP: Duration = Duration::from_secs(30);

/// The floor: two attempts for one (run, credential) are never closer than
/// this, on the monotonic clock.
const FLOOR: Duration = Duration::from_secs(15);

/// The timer never sleeps longer than this in one go, so a wall-clock jump
/// (a laptop resuming) is acted on within one slice.
const SLICE: Duration = Duration::from_secs(30);

/// The floor paces the refreshes of a token whose life is under this many
/// floors.
const SHORT_LIFETIME_FLOORS: u32 = 4;

/// The timing a timer runs with: [`Timing::default`] in a binary; a test may
/// shrink it.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub struct Timing {
    /// The monotonic floor between two attempts.
    pub floor: Duration,
    /// The longest single sleep.
    pub slice: Duration,
}

impl Default for Timing {
    fn default() -> Self {
        Self {
            floor: FLOOR,
            slice: SLICE,
        }
    }
}

/// The refresh clock: a wall time for deadlines and a monotonic instant for
/// the floor.
///
/// In a binary the wall time is the engine's [`WallClock`] and the instant is
/// tokio's, so they are read independently. A suspended laptop's wall clock
/// jumps while the monotonic one may not, and the timer must see the jump.
/// Under `test-support`, [`Clock::fake`] derives the wall time from a fixed
/// anchor plus tokio's elapsed time, so a paused-clock test drives both. Its
/// [`FakeClock`] steps the wall time on its own.
#[derive(Clone, Debug)]
pub struct Clock {
    kind: ClockKind,
}

#[derive(Clone, Debug)]
enum ClockKind {
    Wall(Arc<WallClock>),
    #[cfg(any(test, feature = "test-support"))]
    Fake(Arc<FakeClock>),
}

impl Clock {
    /// The engine's clock.
    pub fn new(wall: Arc<WallClock>) -> Self {
        Self {
            kind: ClockKind::Wall(wall),
        }
    }

    /// A clock whose wall time starts at `anchor` and follows tokio's
    /// elapsed time, plus whatever the returned handle steps it by.
    #[cfg(any(test, feature = "test-support"))]
    pub fn fake(anchor: SystemTime) -> (Self, Arc<FakeClock>) {
        let fake = Arc::new(FakeClock {
            anchor: parking_lot::Mutex::new(anchor),
            mono_anchor: tokio::time::Instant::now(),
        });
        (
            Self {
                kind: ClockKind::Fake(Arc::clone(&fake)),
            },
            fake,
        )
    }

    /// Now, on the wall clock: what deadlines are compared with.
    pub fn wall(&self) -> SystemTime {
        match &self.kind {
            ClockKind::Wall(w) => w.now(),
            #[cfg(any(test, feature = "test-support"))]
            ClockKind::Fake(f) => f.wall(),
        }
    }

    /// Now, on the monotonic clock: what the floor is measured on.
    pub fn mono(&self) -> tokio::time::Instant {
        tokio::time::Instant::now()
    }
}

/// The test handle of a [`Clock::fake`]: steps its wall time without moving
/// the monotonic one.
#[cfg(any(test, feature = "test-support"))]
#[derive(Debug)]
pub struct FakeClock {
    anchor: parking_lot::Mutex<SystemTime>,
    mono_anchor: tokio::time::Instant,
}

#[cfg(any(test, feature = "test-support"))]
impl FakeClock {
    fn wall(&self) -> SystemTime {
        let anchor = *self.anchor.lock();
        anchor
            .checked_add(tokio::time::Instant::now().duration_since(self.mono_anchor))
            .unwrap_or(anchor)
    }

    /// Jump the wall clock forward, as a laptop resuming does.
    pub fn jump_forward(&self, by: Duration) {
        let mut a = self.anchor.lock();
        *a = a.checked_add(by).unwrap_or(*a);
    }

    /// Step the wall clock back, as an NTP correction can.
    pub fn step_back(&self, by: Duration) {
        let mut a = self.anchor.lock();
        *a = a.checked_sub(by).unwrap_or(SystemTime::UNIX_EPOCH);
    }
}

/// How far ahead of `expiry` the refresh point of material acquired at
/// `acquired_at` is, before jitter: `s + min(L/4, 5 min)` with `L` the life and
/// `s = min(60 s, L/2)`, the skew margin `usable_at` applies.
fn lead(life: Duration) -> Duration {
    SKEW_MARGIN.min(life / 2) + LEAD_CAP.min(life / 4)
}

/// The life of material: its expiry less its acquisition, zero when it was
/// acquired after it expired.
fn life(acquired_at: SystemTime, expiry: SystemTime) -> Duration {
    expiry.duration_since(acquired_at).unwrap_or(Duration::ZERO)
}

/// The refresh point of `material` acquired at `acquired_at`, before jitter;
/// `None` when it has no expiry. What [`CredentialStore::get_fresher`] holds
/// an entry to.
///
/// [`CredentialStore::get_fresher`]: crate::engine::credential_store::CredentialStore::get_fresher
pub fn refresh_point(material: &Material, acquired_at: SystemTime) -> Option<SystemTime> {
    let expiry = material.expiry()?;
    Some(point_before(expiry, lead(life(acquired_at, expiry))))
}

/// `at - by`, or the epoch when that is not representable: a point that far
/// back has passed.
fn point_before(at: SystemTime, by: Duration) -> SystemTime {
    at.checked_sub(by).unwrap_or(SystemTime::UNIX_EPOCH)
}

/// The deterministic jitter of one (run, credential), for material that
/// lives `life`: in `[0, min(life / 20, 30 s))`. It only ever moves a point
/// earlier, so consumers of one token spread out without any of them
/// refreshing late.
pub fn jitter(run: &str, credential: &str, life: Duration) -> Duration {
    let cap = JITTER_CAP.min(life / 20);
    let Ok(cap_ns) = u64::try_from(cap.as_nanos()) else {
        return Duration::ZERO;
    };
    if cap_ns == 0 {
        return Duration::ZERO;
    }
    let mut h = xxhash_rust::xxh3::Xxh3Default::new();
    h.update(run.as_bytes());
    h.update(&[0]);
    h.update(credential.as_bytes());
    Duration::from_nanos(h.digest() % cap_ns)
}

/// What a timer knows about the material it holds: when it was acquired, when
/// it expires, and this (run, credential)'s jitter.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub struct Schedule {
    pub acquired_at: SystemTime,
    pub expiry: SystemTime,
    pub jitter: Duration,
}

impl Schedule {
    /// The schedule of `material` held by `run` for `credential`; `None` when
    /// the material has no expiry, which arms nothing.
    pub fn new(
        material: &Material,
        acquired_at: SystemTime,
        run: &str,
        credential: &str,
    ) -> Option<Self> {
        let expiry = material.expiry()?;
        Some(Self {
            acquired_at,
            expiry,
            jitter: jitter(run, credential, life(acquired_at, expiry)),
        })
    }

    /// The material's life.
    pub fn life(&self) -> Duration {
        life(self.acquired_at, self.expiry)
    }

    /// When the timer refreshes: the refresh point less the jitter.
    pub fn point(&self) -> SystemTime {
        point_before(self.unjittered_point(), self.jitter)
    }

    /// The refresh point before jitter: [`refresh_point`] of the held
    /// material, the point `heph auth explain` predicts.
    pub fn unjittered_point(&self) -> SystemTime {
        point_before(self.expiry, lead(self.life()))
    }

    /// The end of the material's usable window: where `Material::usable_at`
    /// stops handing it out.
    pub fn usable_end(&self) -> SystemTime {
        point_before(self.expiry, SKEW_MARGIN.min(self.life() / 2))
    }

    /// Whether the life is short enough that the floor, not the point,
    /// paces refreshes.
    pub fn is_short(&self, timing: &Timing) -> bool {
        self.life() < timing.floor.saturating_mul(SHORT_LIFETIME_FLOORS)
    }
}

/// What the last attempt left behind that changes when the next one is.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum Memory {
    /// Nothing: refresh at the point.
    None,
    /// The last attempt, at wall time `at`, got a token that expires no later
    /// than the held one. The next is halfway from `at` to the usable end;
    /// once that end has passed, only a moved store-entry stamp re-arms.
    StillCurrent { at: SystemTime, stamp_moved: bool },
    /// The credential lock was busy: not remembered on the cell, retried after
    /// the floor plus the jitter.
    Busy,
    /// The last attempt failed in a way the cell does not remember: a write
    /// of the run's files. Retried once the floor has passed.
    Retry,
    /// A failed refresh is remembered on the cell: only a moved stamp of the
    /// credential's own store entry re-arms it, checked every floor.
    Remembered { stamp_moved: bool },
    /// The source cannot refresh: the timer stops for this credential.
    CannotRefresh,
}

/// Why a timer sleeps.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum Wake {
    /// Until the refresh point.
    Point,
    /// Until halfway to the usable end, after a still-current token.
    Halfway,
    /// Until the floor since the last attempt has passed.
    Floor,
    /// Until the floor plus the jitter, after a busy lock.
    BusyRetry,
    /// Until the next look at the store entry's stamp.
    Stamp,
}

/// What a timer does next.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum Action {
    /// Refresh now.
    Refresh,
    /// Sleep this long, never more than one slice, then ask again.
    Sleep(Duration, Wake),
    /// Stop timing this credential.
    Stop,
}

/// The timer's one decision, taken on every wake.
///
/// Deadlines are wall times and the floor is monotonic. A forward wall jump
/// is acted on within one slice; a backward step reads as "not yet". A wall
/// deadline and the floor both have to have passed before an attempt.
pub fn next_action(
    now_wall: SystemTime,
    now_mono: tokio::time::Instant,
    held: &Schedule,
    last_attempt: Option<tokio::time::Instant>,
    memory: Memory,
    timing: &Timing,
) -> Action {
    let mut floor = timing.floor;
    let mut floor_wake = Wake::Floor;
    let wall_due = match memory {
        Memory::CannotRefresh => return Action::Stop,
        Memory::None => Some((held.point(), Wake::Point)),
        Memory::Busy => {
            floor = floor.saturating_add(held.jitter);
            floor_wake = Wake::BusyRetry;
            None
        }
        Memory::Retry => None,
        Memory::Remembered { stamp_moved } | Memory::StillCurrent { stamp_moved, .. }
            if stamp_moved =>
        {
            None
        }
        Memory::Remembered { .. } => {
            return Action::Sleep(timing.floor.min(timing.slice), Wake::Stamp);
        }
        Memory::StillCurrent { at, .. } => {
            let end = held.usable_end();
            if now_wall >= end {
                return Action::Sleep(timing.floor.min(timing.slice), Wake::Stamp);
            }
            let half = end.duration_since(at).unwrap_or(Duration::ZERO) / 2;
            Some((at.checked_add(half).unwrap_or(end), Wake::Halfway))
        }
    };
    let wall_wait = wall_due.and_then(|(due, wake)| {
        due.duration_since(now_wall)
            .ok()
            .filter(|d| !d.is_zero())
            .map(|d| (d, wake))
    });
    let floor_wait = last_attempt
        .and_then(|t| t.checked_add(floor))
        .map(|due| due.saturating_duration_since(now_mono))
        .filter(|d| !d.is_zero())
        .map(|d| (d, floor_wake));
    match (wall_wait, floor_wait) {
        (None, None) => Action::Refresh,
        (Some(w), None) | (None, Some(w)) => Action::Sleep(w.0.min(timing.slice), w.1),
        (Some(w), Some(f)) => {
            let (d, wake) = if f.0 > w.0 { f } else { w };
            Action::Sleep(d.min(timing.slice), wake)
        }
    }
}

/// How a presentation's material is kept current, as `heph auth explain`
/// predicts it.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum RefreshMode {
    /// A presented file is rewritten ahead of expiry.
    FileRewrite,
    /// A helper fetches on each call.
    OnDemand,
    /// What the target starts with is what it keeps.
    Snapshot,
}

/// Why a [`RefreshPlan`] is what it is, when that is not the plain case.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum PlanReason {
    /// The material reports no expiry, so there is nothing to refresh ahead of.
    NoExpiry,
    /// No presented file carries the material, for example when the presentation
    /// only sets environment variables.
    NoQualifyingFile,
    /// The life is under four floors: refreshes are paced by the floor.
    ShortLifetime,
}

/// What [`refresh_plan`] is told about a presentation: the facts a run
/// establishes, by qualifying its files, when it arms its timer.
#[derive(Clone, Copy, Debug, Default, PartialEq, Eq)]
pub struct PresentationShape {
    /// At least one presented file's bytes depend on the material.
    pub qualifying_files: bool,
    /// The presentation serves the material through a helper.
    pub helper: bool,
}

/// The prediction for one presentation.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub struct RefreshPlan {
    pub mode: RefreshMode,
    pub reason: Option<PlanReason>,
    /// How far ahead of expiry the file is rewritten, before jitter.
    pub lead: Option<Duration>,
    /// When: the expiry less the lead, [`refresh_point`]. A run's timer
    /// moves it earlier by its jitter, never later.
    pub point: Option<SystemTime>,
}

/// The prediction `heph auth explain` prints, from the same point the timer
/// uses. A prediction, not a guarantee: for example, an exec runner may keep
/// the files the target started with.
pub fn refresh_plan(
    material: &Material,
    acquired_at: SystemTime,
    shape: PresentationShape,
    timing: &Timing,
) -> RefreshPlan {
    let expiry = material.expiry();
    match expiry {
        Some(expiry) if shape.qualifying_files => {
            let life = life(acquired_at, expiry);
            let short = life < timing.floor.saturating_mul(SHORT_LIFETIME_FLOORS);
            RefreshPlan {
                mode: RefreshMode::FileRewrite,
                reason: short.then_some(PlanReason::ShortLifetime),
                lead: Some(lead(life)),
                point: refresh_point(material, acquired_at),
            }
        }
        _ if shape.helper => RefreshPlan {
            mode: RefreshMode::OnDemand,
            reason: None,
            lead: None,
            point: None,
        },
        None => RefreshPlan {
            mode: RefreshMode::Snapshot,
            reason: Some(PlanReason::NoExpiry),
            lead: None,
            point: None,
        },
        Some(_) => RefreshPlan {
            mode: RefreshMode::Snapshot,
            reason: Some(PlanReason::NoQualifyingFile),
            lead: None,
            point: None,
        },
    }
}

/// Under this much remaining life (or the target's timeout, if longer), an
/// environment variable holding expiring material is reported as a snapshot
/// when the credential is first presented.
pub const SNAPSHOT_WARN: Duration = Duration::from_secs(15 * 60);

/// Unix seconds, 0 before the epoch.
fn unix(t: SystemTime) -> u64 {
    t.duration_since(SystemTime::UNIX_EPOCH)
        .map_or(0, |d| d.as_secs())
}

/// One credential the run's task times: its live hold, the names of the
/// files it rewrites, and what the last attempt left.
struct Timed {
    live: Arc<LiveCredential>,
    schedule: Schedule,
    memory: Memory,
    /// The store entry's stamp when the memory was set: a move re-arms.
    stamp: Option<SystemTime>,
    last_attempt: Option<tokio::time::Instant>,
    /// The run's exec runner keeps the files the target started with, and the
    /// log said so. It says so once per credential.
    warned_runner_pins: bool,
}

/// What the run's task reports for one credential: its counts, the last
/// outcome it emitted (repeats collapse) and a failure that no later refresh
/// repaired.
#[derive(Debug, Default)]
struct Tally {
    credential: String,
    files: Vec<String>,
    attempts: u32,
    refreshed: u32,
    failed: u32,
    last: Option<Repeat>,
    /// The last refresh's failure, until one succeeds, and its sign-in
    /// remedy (argv, empty when signing in would not help).
    failure: Option<(RefreshFailReason, Vec<String>)>,
    /// The held material's expiry, Unix seconds.
    expires_at: Option<u64>,
}

/// What two attempts' events must share for the second to collapse into the
/// first: everything but times and the attempt count.
#[derive(Debug, PartialEq, Eq)]
struct Repeat {
    outcome: RefreshOutcome,
    via: RefreshVia,
    from: Option<RefreshFrom>,
}

/// What the task and the run's teardown share.
#[derive(Debug)]
struct Shared {
    rs: Weak<RequestState>,
    consumer: String,
    tallies: parking_lot::Mutex<Vec<Tally>>,
    /// The events emitted so far, the last [`REFRESH_EVENTS_CAP`]: what a
    /// failure's record keeps.
    ///
    /// [`REFRESH_EVENTS_CAP`]: hcore::failure::REFRESH_EVENTS_CAP
    emitted: parking_lot::Mutex<std::collections::VecDeque<CredentialRefreshData>>,
    /// Teardown reported `stopped`: nothing is emitted after it. Set and
    /// read under `tallies`' lock, which orders it.
    stopped: AtomicBool,
}

impl Shared {
    /// Emit `data` for credential `i`, filling its names in. An attempt
    /// identical to the one emitted last for `i` (same outcome, reason and
    /// payload other than time and the attempt count) is not emitted again;
    /// `refreshed` always is, since each carries its new expiry.
    /// Nothing but `stopped` itself is emitted once the run stopped.
    fn emit(&self, i: usize, mut data: CredentialRefreshData, collapse: bool) {
        {
            let mut tallies = self.tallies.lock();
            if self.stopped.load(Ordering::Relaxed)
                && !matches!(data.outcome, RefreshOutcome::Stopped { .. })
            {
                return;
            }
            let Some(t) = tallies.get_mut(i) else {
                return;
            };
            if collapse {
                let key = Repeat {
                    outcome: data.outcome.clone(),
                    via: data.via,
                    from: data.from,
                };
                if key.outcome != RefreshOutcome::Refreshed && t.last.as_ref() == Some(&key) {
                    return;
                }
                t.last = Some(key);
            }
            data.credential.clone_from(&t.credential);
            data.files.clone_from(&t.files);
        }
        data.consumer.clone_from(&self.consumer);
        {
            let mut emitted = self.emitted.lock();
            if emitted.len() >= hcore::failure::REFRESH_EVENTS_CAP {
                emitted.pop_front();
            }
            emitted.push_back(data.clone());
        }
        if let Some(rs) = self.rs.upgrade() {
            rs.emit(BuildEventKind::CredentialRefresh(Box::new(data)));
        }
    }
}

/// A run's refresh-ahead task: one per run with any qualifying file, a
/// deadline heap over its credentials. Owned by the run's teardown, which
/// stops it before it closes the files ([`stop`](Self::stop)).
#[derive(Debug)]
pub(crate) struct RunRefresher {
    task: tokio::task::JoinHandle<()>,
    shared: Arc<Shared>,
}

impl RunRefresher {
    /// Arm the run of `consumer` on `rs` over `held`: each live hold with
    /// the names of its rewritable files. `None`, and no task, when none of
    /// them has an expiry.
    pub(crate) fn arm(
        rs: &Arc<RequestState>,
        consumer: &Addr,
        held: Vec<(Arc<LiveCredential>, Vec<String>)>,
        timing: Timing,
    ) -> Option<Self> {
        let consumer = consumer.format();
        let mut timed = Vec::new();
        let mut tallies = Vec::new();
        for (live, files) in held {
            let a = live.held();
            let credential = live.addr().format();
            let Some(schedule) = Schedule::new(&a.material, a.acquired_at, &consumer, &credential)
            else {
                continue;
            };
            tallies.push(Tally {
                credential,
                files,
                expires_at: Some(unix(schedule.expiry)),
                ..Tally::default()
            });
            timed.push(Timed {
                live,
                schedule,
                memory: Memory::None,
                stamp: None,
                last_attempt: None,
                warned_runner_pins: false,
            });
        }
        if timed.is_empty() {
            return None;
        }
        let shared = Arc::new(Shared {
            rs: Arc::downgrade(rs),
            consumer,
            tallies: parking_lot::Mutex::new(tallies),
            emitted: parking_lot::Mutex::default(),
            stopped: AtomicBool::new(false),
        });
        for (i, t) in timed.iter().enumerate() {
            let point = t.schedule.point();
            let held = t.live.held();
            shared.emit(
                i,
                CredentialRefreshData {
                    via: RefreshVia::File,
                    acquired_at: Some(unix(held.acquired_at)),
                    new_expires_at: held.material.expires_at,
                    next_attempt_at: Some(unix(point)),
                    outcome: RefreshOutcome::Armed {
                        first_point: unix(point),
                        lead_secs: t
                            .schedule
                            .expiry
                            .duration_since(point)
                            .map_or(0, |d| d.as_secs()),
                        floor_secs: timing.floor.as_secs(),
                    },
                    ..CredentialRefreshData::default()
                },
                false,
            );
            if t.schedule.is_short(&timing) {
                shared.emit(
                    i,
                    CredentialRefreshData {
                        via: RefreshVia::File,
                        outcome: RefreshOutcome::ShortLifetime,
                        ..CredentialRefreshData::default()
                    },
                    false,
                );
            }
        }
        let task = tokio::spawn(run_timer(Arc::clone(&shared), timed, timing));
        Some(Self { task, shared })
    }

    /// The failure-report hints for a run that failed: one per credential
    /// with a failed refresh that no later refresh repaired.
    pub(crate) fn failure_hints(&self, now: SystemTime) -> Vec<Hint> {
        failure_hints(&self.shared.tallies.lock(), now)
    }

    /// The events emitted so far, oldest first: what the failure's record
    /// keeps. `stopped` is not among them: teardown reports it after the
    /// failure is made.
    pub(crate) fn emitted(&self) -> Vec<CredentialRefreshData> {
        self.shared.emitted.lock().iter().cloned().collect()
    }

    /// Stop the task and report `stopped` for each credential. Teardown
    /// calls it first, before the files are closed and removed.
    pub(crate) fn stop(&self) {
        self.task.abort();
        let counts: Vec<(u32, u32, u32)> = {
            let tallies = self.shared.tallies.lock();
            self.shared.stopped.store(true, Ordering::Relaxed);
            tallies
                .iter()
                .map(|t| (t.attempts, t.refreshed, t.failed))
                .collect()
        };
        for (i, (attempts, refreshed, failed)) in counts.into_iter().enumerate() {
            self.shared.emit(
                i,
                CredentialRefreshData {
                    via: RefreshVia::File,
                    attempt: attempts,
                    outcome: RefreshOutcome::Stopped {
                        attempts,
                        refreshed,
                        failed,
                    },
                    ..CredentialRefreshData::default()
                },
                false,
            );
        }
    }
}

/// A failure reason's name, as its JSON says it.
fn fail_reason_name(r: &RefreshFailReason) -> &'static str {
    match r {
        RefreshFailReason::SourceExit { .. } => "source_exit",
        RefreshFailReason::StoreStampUnchanged => "store_stamp_unchanged",
        RefreshFailReason::Cancelled => "cancelled",
        RefreshFailReason::LoginRequired { .. } => "login_required",
        RefreshFailReason::TimedOut => "timed_out",
        RefreshFailReason::RenderFailed => "render_failed",
        RefreshFailReason::WriteFailed => "write_failed",
        RefreshFailReason::FilePinned => "file_pinned",
        RefreshFailReason::DeclarationChanged => "declaration_changed",
        RefreshFailReason::Other => "other",
        RefreshFailReason::Unknown => "unknown",
    }
}

/// [`RunRefresher::failure_hints`] over `tallies`. A hint holds the
/// credential, its files, the old expiry (RFC 3339) and whether the target
/// ended before or after it. It also holds what failed (an exit code included)
/// and the reason's own next action.
fn failure_hints(tallies: &[Tally], now: SystemTime) -> Vec<Hint> {
    let now = unix(now);
    tallies
        .iter()
        .filter_map(|t| {
            let (reason, remedy) = t.failure.as_ref()?;
            let files = if t.files.is_empty() {
                "its files".to_string()
            } else {
                t.files.join(", ")
            };
            let at = |secs: u64| {
                i64::try_from(secs)
                    .ok()
                    .and_then(|s| chrono::DateTime::from_timestamp(s, 0))
                    .map_or_else(|| format!("{secs} (Unix time)"), |d| d.to_rfc3339())
            };
            let (expiry, when) = match t.expires_at {
                Some(secs) if now >= secs => (
                    format!("the material expiring at {}", at(secs)),
                    "after it expired",
                ),
                Some(secs) => (
                    format!("the material expiring at {}", at(secs)),
                    "before it expired",
                ),
                None => ("the material it started with".to_string(), "with it"),
            };
            Some(Hint::new(
                HintKind::Other,
                format!(
                    "credential {c}: refreshing {files} ahead of expiry failed ({why}); it kept \
                     {expiry}, and the target ended {when}. {next}",
                    c = t.credential,
                    why = fail_reason_text(reason),
                    next = failure_next_action(reason, remedy),
                ),
            ))
        })
        .collect()
}

/// What a failure reason says happened, as its JSON names it, the exit code
/// included. Short: the whole hint fits [`hcore::diagnostic::HINT_CAP`].
fn fail_reason_text(r: &RefreshFailReason) -> String {
    match r {
        RefreshFailReason::SourceExit { code: Some(code) } => format!("source_exit, code {code}"),
        RefreshFailReason::SourceExit { code: None } => "source_exit, no code".to_owned(),
        other => fail_reason_name(other).to_owned(),
    }
}

/// What to do about a failed refresh: its own next action per reason. The
/// sign-in is offered only when `remedy` holds it ([`sign_in_remedy`]).
/// Short: the whole hint fits [`hcore::diagnostic::HINT_CAP`].
fn failure_next_action(r: &RefreshFailReason, remedy: &[String]) -> String {
    if !remedy.is_empty() {
        return format!("Sign in again: `{}`.", remedy.join(" "));
    }
    match r {
        RefreshFailReason::SourceExit { .. } | RefreshFailReason::StoreStampUnchanged => {
            "Fix the source; its warning has the error."
        }
        // The source's own bound, or the whole refresh's (a nested
        // credential's lock wait included).
        RefreshFailReason::TimedOut => "Check the source finishes promptly and without input.",
        RefreshFailReason::RenderFailed => "Check the presentation fits the source's output.",
        RefreshFailReason::WriteFailed => {
            "Check the file system (space, permissions); it is retried after the floor."
        }
        RefreshFailReason::Other => "Read the log: its warning says what failed.",
        RefreshFailReason::FilePinned => "Mount its directory, not the single file.",
        RefreshFailReason::DeclarationChanged => "Run again: the declaration changed mid-run.",
        RefreshFailReason::Cancelled => "Nothing to do: the build was stopped.",
        RefreshFailReason::LoginRequired { .. } | RefreshFailReason::Unknown => {
            "See the record's `credential_refresh`."
        }
    }
    .to_owned()
}

/// `heph auth login <credential>`, as argv, when signing in may repair the
/// failure: the source needs a sign-in, or its command failed and the source
/// declares a `login` (`signs_in`). Empty otherwise: a sign-in does nothing
/// for a timeout, a render, a pinned file or a changed declaration.
fn sign_in_remedy(r: &RefreshFailReason, signs_in: bool, addr: &Addr) -> Vec<String> {
    let helps = match r {
        RefreshFailReason::LoginRequired { .. } => true,
        RefreshFailReason::SourceExit { .. } => signs_in,
        _ => false,
    };
    if !helps {
        return Vec::new();
    }
    ["heph", "auth", "login"]
        .into_iter()
        .map(str::to_owned)
        .chain([addr.format()])
        .collect()
}

fn fail_reason(r: FailReason) -> RefreshFailReason {
    match r {
        FailReason::SourceExit { code } => RefreshFailReason::SourceExit { code },
        FailReason::LoginRequired { command } => RefreshFailReason::LoginRequired { command },
        FailReason::TimedOut => RefreshFailReason::TimedOut,
        FailReason::StoreStampUnchanged => RefreshFailReason::StoreStampUnchanged,
        FailReason::Cancelled => RefreshFailReason::Cancelled,
        FailReason::RenderFailed => RefreshFailReason::RenderFailed,
        FailReason::WriteFailed => RefreshFailReason::WriteFailed,
        FailReason::Other => RefreshFailReason::Other,
    }
}

fn cannot_reason(c: CannotRefresh) -> CannotRefreshReason {
    match c {
        CannotRefresh::TargetSource => CannotRefreshReason::TargetSource,
        CannotRefresh::NoKeptSandbox => CannotRefreshReason::NoSandbox,
        CannotRefresh::NoSource => CannotRefreshReason::NoSource,
        CannotRefresh::NotHeld => CannotRefreshReason::NotHeld,
        CannotRefresh::DuringSignIn => CannotRefreshReason::DuringSignIn,
    }
}

/// When the timer plans its next attempt for `t`, as of `now`; `None` when
/// it waits on the store entry or stops.
fn planned(t: &Timed, now: SystemTime, timing: &Timing) -> Option<SystemTime> {
    let floor = now.checked_add(timing.floor)?;
    match t.memory {
        Memory::CannotRefresh | Memory::Remembered { stamp_moved: false } => None,
        Memory::Remembered { stamp_moved: true } | Memory::Retry => Some(floor),
        Memory::Busy => floor.checked_add(t.schedule.jitter),
        Memory::None => Some(t.schedule.point().max(floor)),
        Memory::StillCurrent { at, .. } => {
            let end = t.schedule.usable_end();
            if now >= end {
                return None;
            }
            let half = end.duration_since(at).unwrap_or(Duration::ZERO) / 2;
            Some(at.checked_add(half).unwrap_or(end).max(floor))
        }
    }
}

/// The run's task: wake for the earliest credential, ask [`next_action`],
/// refresh or sleep again. Ends when every credential has stopped; the
/// run's teardown aborts it otherwise.
///
/// Each due refresh runs as its own task in `in_flight`. A slow nested
/// refresh (a login helper, up to its timeout) must not hold another
/// credential of the run past its expiry. Polled inside this task, it would:
/// on macOS a source command's wait parks its worker in `block_in_place`, and
/// the timer with it. The process semaphore (`REFRESH_CLI_MAX`) still bounds
/// the source runs.
///
/// A credential in flight is out of the heap until its attempt is recorded,
/// so it never has two attempts. Aborting this task drops `in_flight`, which
/// aborts every attempt still running.
async fn run_timer(shared: Arc<Shared>, mut timed: Vec<Timed>, timing: Timing) {
    use std::cmp::Reverse;
    let mut heap = std::collections::BinaryHeap::new();
    let mut in_flight = tokio::task::JoinSet::new();
    let start = tokio::time::Instant::now();
    for i in 0..timed.len() {
        heap.push(Reverse((start, i)));
    }
    loop {
        let next_due = heap.peek().map(|Reverse((due, _))| *due);
        if next_due.is_none() && in_flight.is_empty() {
            return;
        }
        tokio::select! {
            biased;
            Some(joined) = in_flight.join_next(), if !in_flight.is_empty() => {
                let (i, attempt, outcome, stamp) = match joined {
                    Ok(done) => done,
                    // An attempt that panics ends the timer.
                    Err(e) if e.is_panic() => std::panic::resume_unwind(e.into_panic()),
                    // Cancelled: only `in_flight`'s drop aborts an attempt.
                    Err(_) => continue,
                };
                let Some(t): Option<&mut Timed> = timed.get_mut(i) else {
                    continue;
                };
                // The stamp that the memory set by `record` is compared with.
                // It is set on every outcome, but read only when that memory
                // is `Remembered` or `StillCurrent`.
                t.stamp = stamp;
                if record(&shared, i, t, attempt, outcome, &timing) {
                    heap.push(Reverse((t.live.clock().mono(), i)));
                }
            }
            () = tokio::time::sleep_until(next_due.unwrap_or(start)), if next_due.is_some() => {
                let Some(Reverse((_, i))) = heap.pop() else {
                    continue;
                };
                let Some(t) = timed.get_mut(i) else {
                    continue;
                };
                if t.live.is_closed() {
                    continue;
                }
                if matches!(t.memory, Memory::Remembered { .. } | Memory::StillCurrent { .. }) {
                    // A stat: on the blocking pool, not a runtime worker.
                    let live = Arc::clone(&t.live);
                    let now = hcore::blocking::run(move || live.entry_stamp()).await;
                    if let Memory::Remembered { stamp_moved }
                    | Memory::StillCurrent { stamp_moved, .. } = &mut t.memory
                    {
                        *stamp_moved = now != t.stamp;
                    }
                }
                let clock = t.live.clock().clone();
                match next_action(
                    clock.wall(),
                    clock.mono(),
                    &t.schedule,
                    t.last_attempt,
                    t.memory,
                    &timing,
                ) {
                    Action::Stop => {}
                    Action::Sleep(d, _) => heap.push(Reverse((clock.mono() + d, i))),
                    Action::Refresh => {
                        t.last_attempt = Some(clock.mono());
                        let attempt = {
                            let mut tallies = shared.tallies.lock();
                            let Some(tally) = tallies.get_mut(i) else {
                                continue;
                            };
                            tally.attempts = tally.attempts.saturating_add(1);
                            tally.attempts
                        };
                        let live = Arc::clone(&t.live);
                        in_flight.spawn(async move {
                            let outcome = live.refresh().await;
                            // The entry's stamp as the attempt left it (a
                            // stat, on the blocking pool).
                            let stamp = hcore::blocking::run(move || live.entry_stamp()).await;
                            (i, attempt, outcome, stamp)
                        });
                    }
                }
            }
        }
    }
}

/// Fold one attempt's `outcome` into `t` and the tally, and emit its event.
/// Returns whether the timer goes on timing `t`. The caller sets `t.stamp`:
/// the entry's stamp after the attempt, read on the blocking pool.
fn record(
    shared: &Shared,
    i: usize,
    t: &mut Timed,
    attempt: u32,
    outcome: Outcome,
    timing: &Timing,
) -> bool {
    // An attempt that finished after teardown closed the run: the run has
    // reported `stopped`, and nothing is counted or emitted after it. This
    // does happen, because the abort lands only at the timer's next poll.
    if t.live.is_closed() {
        return false;
    }
    let now = t.live.clock().wall();
    let held = t.live.held();
    let mut data = CredentialRefreshData {
        via: RefreshVia::File,
        acquired_at: Some(unix(held.acquired_at)),
        old_expires_at: held.material.expires_at,
        new_expires_at: held.material.expires_at,
        attempt,
        ..CredentialRefreshData::default()
    };
    let mut pinned: Vec<String> = Vec::new();
    let mut go_on = true;
    match outcome {
        Outcome::Refreshed {
            from,
            old_expires_at,
            new_expires_at,
            written,
        } => {
            if matches!(written, Some(FilesWritten::Closed)) {
                return false;
            }
            // The files were rewritten, but the runner keeps the ones the
            // target started with, so the target does not see this refresh.
            // That covers a file a rename was refused for too.
            let runner_pins = matches!(
                written,
                Some(FilesWritten::Written {
                    runner_pins: true,
                    ..
                })
            );
            if let Some(FilesWritten::Written { snapshot_only, .. }) = &written
                && !runner_pins
            {
                pinned = snapshot_only
                    .iter()
                    .map(|(path, _)| path.display().to_string())
                    .collect();
            }
            if let Some(s) = Schedule::new(
                &held.material,
                held.acquired_at,
                &shared.consumer,
                &t.live.addr().format(),
            ) {
                t.schedule = s;
            }
            t.memory = Memory::None;
            data.from = Some(match from {
                Origin::Source => RefreshFrom::Source,
                Origin::Store => RefreshFrom::Store,
            });
            data.old_expires_at = old_expires_at;
            data.new_expires_at = new_expires_at;
            data.outcome = if runner_pins {
                if !t.warned_runner_pins {
                    t.warned_runner_pins = true;
                    tracing::warn!(
                        credential = %t.live.addr(),
                        consumer = %shared.consumer,
                        "a presented credential file was rewritten ahead of expiry, but the \
                         target's exec runner keeps the files it started with: the target \
                         keeps the old token until it expires"
                    );
                }
                RefreshOutcome::SnapshotOnly {
                    reason: SnapshotOnlyReason::RunnerPinned,
                }
            } else {
                RefreshOutcome::Refreshed
            };
            let mut tallies = shared.tallies.lock();
            if let Some(tally) = tallies.get_mut(i) {
                // `stopped` counts refreshes the target saw.
                if !runner_pins {
                    tally.refreshed = tally.refreshed.saturating_add(1);
                }
                tally.failure = None;
                tally.expires_at = new_expires_at;
            }
        }
        Outcome::StillCurrent => {
            t.memory = Memory::StillCurrent {
                at: now,
                stamp_moved: false,
            };
            data.outcome = RefreshOutcome::StillCurrent;
        }
        Outcome::Failed {
            reason, message, ..
        } => {
            t.memory = match reason {
                // A cancellation is never remembered. After a failed render the
                // run holds the new material and only a presenter failed, so
                // the next attempt is at that material's own point.
                FailReason::Cancelled | FailReason::RenderFailed => Memory::None,
                // The run holds the new material, but its files failed to
                // write. That is not the source's answer, so it is not
                // remembered, and it is retried after the floor.
                FailReason::WriteFailed => Memory::Retry,
                FailReason::SourceExit { .. }
                | FailReason::LoginRequired { .. }
                | FailReason::TimedOut
                | FailReason::StoreStampUnchanged
                | FailReason::Other => Memory::Remembered { stamp_moved: false },
            };
            let held_moved = matches!(reason, FailReason::RenderFailed | FailReason::WriteFailed);
            let reason = fail_reason(reason);
            if held_moved
                && let Some(s) = Schedule::new(
                    &held.material,
                    held.acquired_at,
                    &shared.consumer,
                    &t.live.addr().format(),
                )
            {
                t.schedule = s;
            }
            tracing::warn!(
                credential = %t.live.addr(),
                consumer = %shared.consumer,
                reason = fail_reason_name(&reason),
                error = %message,
                "refreshing a presented credential file ahead of expiry failed; the target keeps \
                 the old file until it expires"
            );
            let remedy = sign_in_remedy(&reason, t.live.source_signs_in(), t.live.addr());
            let mut tallies = shared.tallies.lock();
            if let Some(tally) = tallies.get_mut(i) {
                tally.failed = tally.failed.saturating_add(1);
                tally.failure = Some((reason.clone(), remedy.clone()));
            }
            drop(tallies);
            data.outcome = RefreshOutcome::Failed { reason, remedy };
        }
        Outcome::Busy => {
            t.memory = Memory::Busy;
            data.outcome = RefreshOutcome::Busy;
        }
        Outcome::CannotRefresh(c) => {
            t.memory = Memory::CannotRefresh;
            tracing::warn!(
                credential = %t.live.addr(),
                consumer = %shared.consumer,
                "a presented credential file cannot be refreshed ahead of expiry: {c}"
            );
            data.outcome = RefreshOutcome::CannotRefresh {
                reason: cannot_reason(c),
            };
            go_on = false;
        }
    }
    data.next_attempt_at = planned(t, now, timing).map(unix);
    shared.emit(i, data, true);
    if !pinned.is_empty() {
        tracing::warn!(
            credential = %t.live.addr(),
            consumer = %shared.consumer,
            file = %pinned.join(", "),
            "a presented credential file is bind-mounted and cannot be replaced: it stays the \
             snapshot the run started with"
        );
        shared.emit(
            i,
            CredentialRefreshData {
                via: RefreshVia::File,
                attempt,
                outcome: RefreshOutcome::SnapshotOnly {
                    reason: SnapshotOnlyReason::FilePinned,
                },
                ..CredentialRefreshData::default()
            },
            true,
        );
    }
    go_on
}

/// The moment before which an expiry makes an environment variable holding
/// the material a snapshot to report: `max(SNAPSHOT_WARN, timeout)` from
/// `now`.
pub(crate) fn snapshot_by(now: SystemTime, timeout: Option<Duration>) -> SystemTime {
    now + timeout.map_or(SNAPSHOT_WARN, |t| t.max(SNAPSHOT_WARN))
}

/// One credential that environment variables of the run hold a snapshot of. Its
/// material expires before [`snapshot_by`], and the values of `vars` depend on
/// it: they differ between the two dummy renders that also qualify the files.
#[derive(Debug)]
pub(crate) struct EnvSnapshot<'a> {
    pub(crate) addr: &'a Addr,
    pub(crate) material: &'a Material,
    /// Never empty.
    pub(crate) vars: &'a std::collections::BTreeSet<String>,
}

/// Report each credential in `snapshots` when it is first presented: one
/// `snapshot_only{env}` event and one `warn!` each. The presentation found
/// them ([`Engine::present_credentials`](crate::engine::Engine)); `now` is
/// the moment it read to find them, for the time left in the warning.
pub(crate) fn warn_env_snapshots<'a>(
    rs: &RequestState,
    consumer: &Addr,
    snapshots: impl Iterator<Item = EnvSnapshot<'a>>,
    now: SystemTime,
) {
    for EnvSnapshot {
        addr,
        material,
        vars,
    } in snapshots
    {
        // Names, never values: a variable's name is not material. `vars` is a
        // `BTreeSet`, so already sorted and without duplicates.
        let names = vars
            .iter()
            .map(String::as_str)
            .collect::<Vec<_>>()
            .join(", ");
        let left = material
            .expiry()
            .and_then(|e| e.duration_since(now).ok())
            .map_or(Duration::ZERO, |l| Duration::from_secs(l.as_secs()));
        tracing::warn!(
            credential = %addr,
            consumer = %consumer,
            vars = %names,
            expires_in = %hcore::units::format_duration(left),
            "credential {addr} is presented in {names} and expires in {} (within the run): an \
             environment variable holds it, a snapshot that is never rewritten. Present it as a file \
             (`files` in its presentation) to have it refreshed ahead of expiry",
            hcore::units::format_duration(left),
        );
        rs.emit(BuildEventKind::CredentialRefresh(Box::new(
            CredentialRefreshData {
                credential: addr.format(),
                consumer: consumer.format(),
                via: RefreshVia::Env,
                old_expires_at: material.expires_at,
                new_expires_at: material.expires_at,
                outcome: RefreshOutcome::SnapshotOnly {
                    reason: SnapshotOnlyReason::Env,
                },
                ..CredentialRefreshData::default()
            },
        )));
    }
}

impl crate::engine::Engine {
    /// What `heph auth explain` predicts for `addr` holding `material`
    /// through the presentation of the source that acquired it. It is
    /// [`refresh_plan`] over the shape a run would find when it arms its timer.
    /// The shape is found the same way, by rendering the two dummy materials
    /// through each presenter call. Writes nothing and calls no source. A
    /// prediction, not a guarantee.
    ///
    /// A presentation that names a deferred value is rendered without it: only
    /// a build resolves such values, and `explain` builds nothing. When the
    /// presentation cannot render without the value, this is an error, which
    /// the caller reports as "not predicted".
    pub async fn predict_refresh(
        &self,
        addr: &Addr,
        present: &hbuiltins::plugincredential::Presentation,
        material: &Material,
        acquired_at: SystemTime,
    ) -> anyhow::Result<RefreshPlan> {
        let calls = present.calls()?;
        // A listener answers from the live hold as a helper does: on demand.
        let listens = |component: &str| {
            self.presenter(component)
                .is_ok_and(|p| p.declaration().listener.is_some())
        };
        let helper = present.helper.is_some()
            && calls.iter().any(|c| {
                c.helper.is_some()
                    && self
                        .presenter(c.component)
                        .is_ok_and(|p| p.declaration().responds || listens(c.component))
            });
        let mut qualifying_files = false;
        if material.expiry().is_some() {
            let dummies = crate::engine::credential_presenter::dummy_materials(material);
            // Nothing is written: a placeholder directory and callback stand
            // in for the run's, alike in both dummy renders.
            let dir = std::path::PathBuf::from(".heph/auth/explain");
            let callback = helper.then(|| hplugin::credential::HelperCall {
                command: std::path::PathBuf::from("heph"),
                args: Vec::new(),
            });
            let mut files = material.files.clone();
            for call in calls {
                let presenter = self.presenter(call.component)?;
                let req = hplugin::credential::PresentRequest {
                    credential: addr.format(),
                    package: addr.package.to_string(),
                    material: material.clone(),
                    config: call.config,
                    deferred: std::collections::BTreeMap::new(),
                    dir: dir.clone(),
                    files: files.clone(),
                    helper: callback.clone(),
                    // A placeholder, alike in both dummy renders.
                    listener: (call.helper == Some(call.component) && listens(call.component))
                        .then(|| hplugin::credential::ListenerHandle {
                            address: "127.0.0.1:0".to_string(),
                            secret: "listener-secret".to_string(),
                        }),
                    credential_shims: std::collections::BTreeMap::new(),
                };
                let res = self.presenters.reservations();
                let rendered = presenter.render(res, &req).await?;
                qualifying_files |= !presenter
                    .qualify(res, &req, &rendered, &dummies, false)
                    .await
                    .is_empty();
                let files_dir = presenter.files_dir(&dir);
                for name in rendered.files.keys() {
                    files.insert(name.clone(), files_dir.join(name));
                }
            }
        }
        Ok(refresh_plan(
            material,
            acquired_at,
            PresentationShape {
                qualifying_files,
                helper,
            },
            &self.refresh_timing,
        ))
    }

    /// The material this process holds for `addr` under the root identity
    /// (a consumer's, not a parent credential's), usable or not; `None` when
    /// nothing here acquired it. Never fetches, never waits on a fetch.
    pub fn held_credential(&self, addr: &Addr) -> Option<crate::engine::credential::Acquired> {
        self.credential_cache.peek(&addr.format(), &[])
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::engine::credential_store::unix_secs;

    const MIN: u64 = 60;

    fn expiring(acquired_at: SystemTime, life_secs: u64) -> Material {
        Material {
            expires_at: Some(unix_secs(acquired_at) + life_secs),
            ..Material::default()
        }
    }

    fn at(secs: u64) -> SystemTime {
        SystemTime::UNIX_EPOCH + Duration::from_secs(secs)
    }

    #[test]
    fn refresh_point_is_skew_plus_a_quarter_life_capped_at_five_minutes() {
        let t0 = at(1_000_000);
        // (life, expected lead before expiry)
        let rows: &[(&str, u64, u64)] = &[
            // 60 s skew + 5 min cap.
            ("1 h", 3600, 60 + 5 * MIN),
            // 60 s skew + 30 s quarter.
            ("2 min", 120, 60 + 30),
            // 10 s skew (half the life) + 5 s quarter.
            ("20 s", 20, 10 + 5),
        ];
        for (name, life, lead) in rows {
            let m = expiring(t0, *life);
            let point = refresh_point(&m, t0).expect("expiring material has a point");
            assert_eq!(point, at(1_000_000 + life - lead), "{name}");
        }

        // ttl-only: a source with no expiry of its own, whose declaration's
        // `ttl` set `expires_at` from the acquisition time; the same rule.
        let ttl = Material {
            expires_at: Some(unix_secs(t0) + 15 * MIN),
            ..Material::default()
        };
        assert_eq!(
            refresh_point(&ttl, t0),
            Some(at(1_000_000 + 15 * MIN - (60 + 225))),
            "ttl-only"
        );

        // None: no expiry, no point.
        assert_eq!(refresh_point(&Material::default(), t0), None, "none");
        assert_eq!(Schedule::new(&Material::default(), t0, "r", "c"), None);

        // Acquired after it expired: the point is the expiry itself.
        let late = expiring(t0, 0);
        assert_eq!(refresh_point(&late, at(1_000_100)), Some(t0));
    }

    #[test]
    fn jitter_is_deterministic_and_never_later_than_the_point() {
        let t0 = at(1_000_000);
        let m = expiring(t0, 3600);
        let unjittered = refresh_point(&m, t0).expect("point");
        let mut distinct = std::collections::BTreeSet::new();
        for run in 0..64 {
            let run = format!("run-{run}");
            let a = Schedule::new(&m, t0, &run, "//auth:cloud").expect("schedule");
            let b = Schedule::new(&m, t0, &run, "//auth:cloud").expect("schedule");
            assert_eq!(a, b, "same (run, credential), same jitter");
            assert!(
                a.point() <= unjittered,
                "jitter only moves the point earlier"
            );
            assert!(a.jitter < JITTER_CAP, "under min(life/20, 30 s)");
            distinct.insert(a.jitter);
        }
        assert!(
            distinct.len() > 32,
            "the jitter spreads runs out: {distinct:?}"
        );

        // The cap follows the life: under life / 20.
        for life in [1, 20, 120, 599] {
            let j = jitter("run", "//auth:cloud", Duration::from_secs(life));
            assert!(j < Duration::from_secs(life) / 20, "life {life}: {j:?}");
        }
        // Zero life: zero jitter, not a division by zero.
        assert_eq!(jitter("run", "c", Duration::ZERO), Duration::ZERO);
        // The credential is part of the seed.
        assert_ne!(
            jitter("run", "//auth:a", Duration::from_secs(3600)),
            jitter("run", "//auth:b", Duration::from_secs(3600)),
        );
    }

    /// Every memory against every relation of the clocks to the deadlines.
    #[test]
    fn next_action_table() {
        let t = Timing::default();
        let t0 = at(1_000_000);
        let held = Schedule {
            acquired_at: t0,
            expiry: at(1_000_000 + 3600),
            jitter: Duration::from_secs(7),
        };
        let point = held.point();
        assert_eq!(point, at(1_000_000 + 3600 - 360 - 7));
        let end = held.usable_end();
        assert_eq!(end, at(1_000_000 + 3600 - 60));
        let mono = tokio::time::Instant::now();
        let secs = Duration::from_secs;
        let just = Some(mono); // an attempt this instant
        let long_ago = mono.checked_sub(secs(600));
        let before_point = point - secs(100);
        let halfway_from = |a: SystemTime| a + end.duration_since(a).expect("before end") / 2;
        let still = |a: SystemTime, moved: bool| Memory::StillCurrent {
            at: a,
            stamp_moved: moved,
        };

        use Action::{Refresh, Sleep, Stop};
        let rows: &[(
            &str,
            SystemTime,
            Option<tokio::time::Instant>,
            Memory,
            Action,
        )] = &[
            // Plain schedule.
            (
                "before the point",
                before_point,
                None,
                Memory::None,
                Sleep(secs(30), Wake::Point),
            ),
            (
                "just before the point",
                point - secs(4),
                None,
                Memory::None,
                Sleep(secs(4), Wake::Point),
            ),
            ("at the point", point, None, Memory::None, Refresh),
            (
                "past the point, arm time",
                end + secs(30),
                None,
                Memory::None,
                Refresh,
            ),
            (
                "past the point, floor not passed",
                point + secs(1),
                just,
                Memory::None,
                Sleep(secs(15), Wake::Floor),
            ),
            (
                "past the point, floor passed",
                point + secs(1),
                long_ago,
                Memory::None,
                Refresh,
            ),
            (
                "before the point, floor longer",
                point - secs(3),
                just,
                Memory::None,
                Sleep(secs(15), Wake::Floor),
            ),
            // Still current: halfway to the usable end, never inside the floor.
            (
                "still current, before halfway",
                point + secs(10),
                long_ago,
                still(point, false),
                Sleep(
                    halfway_from(point)
                        .duration_since(point + secs(10))
                        .expect("ahead")
                        .min(secs(30)),
                    Wake::Halfway,
                ),
            ),
            (
                "still current, at halfway",
                halfway_from(point),
                long_ago,
                still(point, false),
                Refresh,
            ),
            (
                "still current, halfway inside the floor",
                end - secs(2),
                just,
                still(end - secs(4), false),
                Sleep(secs(15), Wake::Floor),
            ),
            (
                "still current, past the usable end",
                end,
                long_ago,
                still(point, false),
                Sleep(secs(15), Wake::Stamp),
            ),
            (
                "still current, past the end, stamp moved",
                end,
                long_ago,
                still(point, true),
                Refresh,
            ),
            (
                "still current, stamp moved, inside the floor",
                end,
                just,
                still(point, true),
                Sleep(secs(15), Wake::Floor),
            ),
            // Busy: floor plus jitter, not remembered.
            (
                "busy, just tried",
                point,
                just,
                Memory::Busy,
                Sleep(secs(22), Wake::BusyRetry),
            ),
            ("busy, long ago", point, long_ago, Memory::Busy, Refresh),
            // Remembered: only a moved stamp re-arms.
            (
                "remembered, stamp unchanged",
                end + secs(600),
                long_ago,
                Memory::Remembered { stamp_moved: false },
                Sleep(secs(15), Wake::Stamp),
            ),
            (
                "remembered, stamp moved",
                end,
                long_ago,
                Memory::Remembered { stamp_moved: true },
                Refresh,
            ),
            (
                "remembered, stamp moved, inside the floor",
                end,
                just,
                Memory::Remembered { stamp_moved: true },
                Sleep(secs(15), Wake::Floor),
            ),
            (
                "cannot refresh",
                point,
                long_ago,
                Memory::CannotRefresh,
                Stop,
            ),
            // A wall clock behind the acquisition (stepped back): not yet.
            (
                "wall before acquisition",
                t0 - secs(3600),
                None,
                Memory::None,
                Sleep(secs(30), Wake::Point),
            ),
        ];
        for (name, now, last, memory, want) in rows {
            assert_eq!(
                next_action(*now, mono, &held, *last, *memory, &t),
                *want,
                "{name}"
            );
        }
    }

    /// Drive `next_action` the way the timer does: sleep what it says, ask
    /// again. Returns the wall time of the first `Refresh`.
    async fn until_refresh(
        clock: &Clock,
        held: &Schedule,
        t: &Timing,
        max_wakes: usize,
    ) -> Option<SystemTime> {
        for _ in 0..max_wakes {
            match next_action(clock.wall(), clock.mono(), held, None, Memory::None, t) {
                Action::Refresh => return Some(clock.wall()),
                Action::Sleep(d, _) => {
                    assert!(d <= t.slice, "never sleeps past a slice: {d:?}");
                    tokio::time::sleep(d).await;
                }
                Action::Stop => return None,
            }
        }
        None
    }

    #[tokio::test(start_paused = true)]
    async fn the_timer_catches_up_within_one_slice_after_the_wall_clock_jumps() {
        let t0 = at(1_000_000);
        let (clock, fake) = Clock::fake(t0);
        let t = Timing::default();
        let held = Schedule::new(&expiring(t0, 3600), t0, "run", "//auth:cloud").expect("schedule");
        let timer = {
            let (clock, t) = (clock.clone(), t);
            tokio::spawn(async move { until_refresh(&clock, &held, &t, 1000).await })
        };
        // Ten minutes in, the laptop sleeps for two hours: wall jumps, tokio's
        // elapsed time does not.
        tokio::time::sleep(Duration::from_secs(600)).await;
        let mono_at_jump = clock.mono();
        fake.jump_forward(Duration::from_secs(2 * 3600));
        let refreshed_at = timer.await.expect("timer task").expect("refreshes");
        assert!(refreshed_at > held.point());
        let caught_up_in = clock.mono().duration_since(mono_at_jump);
        assert!(
            caught_up_in <= t.slice,
            "acted on within one slice of the jump, took {caught_up_in:?}"
        );
    }

    #[tokio::test(start_paused = true)]
    async fn a_backward_wall_step_is_not_yet() {
        let t0 = at(1_000_000);
        let (clock, fake) = Clock::fake(t0);
        let t = Timing::default();
        let held = Schedule::new(&expiring(t0, 3600), t0, "run", "//auth:cloud").expect("schedule");
        // A wall clock stepped back an hour, just before the point.
        let before_point = (held.point() - Duration::from_secs(5))
            .duration_since(t0)
            .expect("point after t0");
        tokio::time::sleep(before_point).await;
        fake.step_back(Duration::from_secs(3600));
        let now = clock.wall();
        assert!(
            now < t0,
            "the step put the wall clock behind the acquisition"
        );
        assert!(matches!(
            next_action(now, clock.mono(), &held, None, Memory::None, &t),
            Action::Sleep(_, Wake::Point)
        ));
        // The point comes again an hour of real time later, never earlier.
        let started = clock.mono();
        let refreshed_at = until_refresh(&clock, &held, &t, 1000)
            .await
            .expect("refreshes");
        assert!(refreshed_at >= held.point());
        assert!(clock.mono().duration_since(started) >= Duration::from_secs(3600));
    }

    #[test]
    fn refresh_plan_predicts_from_the_timers_point() {
        let t = Timing::default();
        let t0 = at(1_000_000);
        let files = PresentationShape {
            qualifying_files: true,
            helper: false,
        };
        let helper = PresentationShape {
            qualifying_files: false,
            helper: true,
        };
        let env = PresentationShape::default();
        let hour = expiring(t0, 3600);
        let plan = refresh_plan(&hour, t0, files, &t);
        assert_eq!(plan.mode, RefreshMode::FileRewrite);
        assert_eq!(plan.reason, None);
        assert_eq!(
            plan.lead
                .and_then(|l| hour.expiry().and_then(|e| e.checked_sub(l))),
            refresh_point(&hour, t0)
        );
        let short = refresh_plan(&expiring(t0, 30), t0, files, &t);
        assert_eq!(short.reason, Some(PlanReason::ShortLifetime));
        assert_eq!(
            refresh_plan(&hour, t0, helper, &t).mode,
            RefreshMode::OnDemand
        );
        assert_eq!(
            refresh_plan(&hour, t0, env, &t).reason,
            Some(PlanReason::NoQualifyingFile)
        );
        assert_eq!(
            refresh_plan(&Material::default(), t0, files, &t).reason,
            Some(PlanReason::NoExpiry)
        );
    }

    /// What `heph auth explain` prints is the timer's own schedule. For each
    /// life, the predicted point is the timer's point before its jitter, and
    /// the lead is the distance to the expiry. A short life is one the timer
    /// paces by the floor. The timer refreshes at the jittered point and not a
    /// second before it.
    #[test]
    fn auth_explain_refresh_prediction_matches_the_timer() {
        let t = Timing::default();
        let t0 = at(1_000_000);
        let files = PresentationShape {
            qualifying_files: true,
            helper: false,
        };
        let mono = tokio::time::Instant::now();
        for life in [20, 59, 61, 120, 900, 3600, 12 * 3600] {
            let m = expiring(t0, life);
            let plan = refresh_plan(&m, t0, files, &t);
            let held = Schedule::new(&m, t0, "run", "//auth:t").expect("expiring");
            assert_eq!(plan.mode, RefreshMode::FileRewrite, "{life}");
            assert_eq!(plan.point, Some(held.unjittered_point()), "{life}");
            assert!(held.point() <= held.unjittered_point(), "{life}");
            assert_eq!(
                plan.lead,
                held.expiry.duration_since(held.unjittered_point()).ok(),
                "{life}"
            );
            assert_eq!(
                plan.reason == Some(PlanReason::ShortLifetime),
                held.is_short(&t),
                "{life}"
            );
            assert_eq!(
                next_action(held.point(), mono, &held, None, Memory::None, &t),
                Action::Refresh,
                "{life}: the timer refreshes at the predicted point less its jitter"
            );
            let before = held.point() - Duration::from_secs(1);
            assert!(
                matches!(
                    next_action(before, mono, &held, None, Memory::None, &t),
                    Action::Sleep(_, Wake::Point)
                ),
                "{life}: and not before it"
            );
        }
        // Material the timer would not arm for is predicted as a snapshot.
        assert!(Schedule::new(&Material::default(), t0, "run", "//auth:t").is_none());
        let none = refresh_plan(&Material::default(), t0, files, &t);
        assert_eq!((none.mode, none.point), (RefreshMode::Snapshot, None));
    }
}

#[cfg(test)]
#[path = "credential_refresh_tests.rs"]
mod run_tests;
