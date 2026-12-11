//! Refresh ahead: when a presented credential file is rewritten before the
//! material in it expires.
//!
//! This is the pure part: the [`Clock`], the refresh point and its jitter
//! (R-I3), the [`next_action`] a run's timer asks on every wake (R-I15), and
//! the [`refresh_plan`] that `heph auth explain` predicts from (R-D13). It does
//! no IO and spawns nothing; the task that drives it lives beside the run.
//!
//! Every constant here is engine-internal: none reaches a hash, a def or a
//! config file (R-I10, O-R6).

use crate::engine::wall_clock::WallClock;
use hplugin::credential::{Material, SKEW_MARGIN};
use std::sync::Arc;
use std::time::{Duration, SystemTime};

/// The lead's life-proportional part is capped here: a 12-hour token is
/// refreshed six minutes before it ends, not three hours.
const LEAD_CAP: Duration = Duration::from_secs(5 * 60);

/// The jitter is under `min(life / 20, JITTER_CAP)`.
const JITTER_CAP: Duration = Duration::from_secs(30);

/// F: two attempts for one (run, credential) are never closer than this, on
/// the monotonic clock (R-I3).
const FLOOR: Duration = Duration::from_secs(15);

/// The timer never sleeps longer than this in one go, so a wall-clock jump
/// (a laptop resuming) is acted on within one slice (R-I15).
const SLICE: Duration = Duration::from_secs(30);

/// Under `4 * F` of life, a token refreshes at the floor (R-D8).
const SHORT_LIFETIME_FLOORS: u32 = 4;

/// The timing a timer runs with: [`Timing::default`] in a binary; a test may
/// shrink it.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub struct Timing {
    /// F, the monotonic floor between two attempts.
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
/// the floor (R-I15).
///
/// In a binary the wall time is the engine's [`WallClock`] and the instant is
/// tokio's, so they are read independently: a suspended laptop's wall clock
/// jumps while the monotonic one may not, and the timer must see the jump.
/// Under `test-support`, [`Clock::fake`] derives the wall time from a fixed
/// anchor plus tokio's elapsed time, so a paused-clock test drives both, and
/// its [`FakeClock`] steps the wall time on its own.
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
/// `s = min(60 s, L/2)`, the skew margin `usable_at` applies (R-I3).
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
/// earlier (R-I3, R-D7), so consumers of one token spread out without any of
/// them refreshing late.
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
    /// the material has no expiry, which arms nothing (R-I2).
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
        point_before(self.expiry, lead(self.life()).saturating_add(self.jitter))
    }

    /// The end of the material's usable window: where `Material::usable_at`
    /// stops handing it out.
    pub fn usable_end(&self) -> SystemTime {
        point_before(self.expiry, SKEW_MARGIN.min(self.life() / 2))
    }

    /// Whether the life is short enough that the floor, not the point,
    /// paces refreshes (R-D8).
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
    /// than the held one (R-D4). The next is halfway from `at` to the usable
    /// end; once that end has passed, only a moved store-entry stamp re-arms.
    StillCurrent { at: SystemTime, stamp_moved: bool },
    /// The credential lock was busy (R-I6): not remembered, retried after the
    /// floor plus the jitter.
    Busy,
    /// A failed refresh is remembered on the cell (R-I7): only a moved stamp of
    /// the credential's own store entry re-arms it, checked every floor.
    Remembered { stamp_moved: bool },
    /// The source cannot refresh (R-I5): the timer stops for this credential.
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

/// The timer's one decision, taken on every wake (R-I15).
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
/// predicts it (R-D13).
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum RefreshMode {
    /// A presented file is rewritten ahead of expiry.
    FileRewrite,
    /// A helper fetches on each call (D6).
    OnDemand,
    /// What the target starts with is what it keeps.
    Snapshot,
}

/// Why a [`RefreshPlan`] is what it is, when that is not the plain case.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum PlanReason {
    /// The material reports no expiry, so there is nothing to refresh ahead of.
    NoExpiry,
    /// No presented file carries the material (an env-only presentation, R-I9).
    NoQualifyingFile,
    /// The life is under four floors: refreshes are paced by the floor (R-D8).
    ShortLifetime,
}

/// What [`refresh_plan`] is told about a presentation: the facts arm-time
/// qualification (R-I2) establishes.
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
}

/// The prediction `heph auth explain` prints, from the same point the timer
/// uses (R-D13). A prediction, not a guarantee (R-E3, R-E4).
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
            }
        }
        _ if shape.helper => RefreshPlan {
            mode: RefreshMode::OnDemand,
            reason: None,
            lead: None,
        },
        None => RefreshPlan {
            mode: RefreshMode::Snapshot,
            reason: Some(PlanReason::NoExpiry),
            lead: None,
        },
        Some(_) => RefreshPlan {
            mode: RefreshMode::Snapshot,
            reason: Some(PlanReason::NoQualifyingFile),
            lead: None,
        },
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
            let a = Schedule::new(&m, t0, &run, "//auth:gcp").expect("schedule");
            let b = Schedule::new(&m, t0, &run, "//auth:gcp").expect("schedule");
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
            let j = jitter("run", "//auth:gcp", Duration::from_secs(life));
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
            // Still current (R-D4): halfway to the usable end, never inside the floor.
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
            // Busy (R-I6): floor plus jitter, not remembered.
            (
                "busy, just tried",
                point,
                just,
                Memory::Busy,
                Sleep(secs(22), Wake::BusyRetry),
            ),
            ("busy, long ago", point, long_ago, Memory::Busy, Refresh),
            // Remembered (R-I7): only a moved stamp re-arms.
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
            // Cannot refresh (R-I5).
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
        let held = Schedule::new(&expiring(t0, 3600), t0, "run", "//auth:gcp").expect("schedule");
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
        let held = Schedule::new(&expiring(t0, 3600), t0, "run", "//auth:gcp").expect("schedule");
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
}
