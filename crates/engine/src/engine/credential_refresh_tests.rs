//! The run's refresh-ahead task (R-I14, R-D7, R-D8, R-D12): its events,
//! their collapse, the floor, one task per run, and refreshes that do not
//! wait on each other. Paused tokio time drives the fake [`Clock`], so the
//! sources here mint tokens from that clock, not the host's.

use super::*;
use crate::engine::Engine;
use crate::engine::cache_credential::LAPSE_LOCK_WAIT;
use crate::engine::credential::{
    Acquired, CredentialCell, CredentialLockBusy, FilesWritten, Rerun, SnapshotReason,
};
use crate::engine::credential_store::CredentialStore;
use crate::engine::live_credential::{FakeRun, LiveRun, Refresher};
use futures::FutureExt as _;
use hbuiltins::plugincredential::{CredentialDef, SourceDecl, SourceKind};
use hcore::events::BuildEvent;
use std::sync::atomic::{AtomicUsize, Ordering};
use tokio::time::Instant;

const CONSUMER: &str = "//auth:consumer";

fn addr(name: &str) -> Addr {
    Addr::new(
        hmodel::htpkg::PkgBuf::from("auth"),
        name.to_string(),
        Default::default(),
    )
}

fn env_def() -> CredentialDef {
    CredentialDef {
        sources: vec![SourceDecl {
            kind: SourceKind::Env {
                fields: Default::default(),
                names: vec!["X".to_string()],
                yields: None,
            },
            when: None,
            credentials: vec![],
            present: None,
            hint: None,
        }],
        present: None,
        ttl: None,
        persist: true,
    }
}

/// A source that declares a sign-in: a failure of its command is what a
/// lapsed sign-in looks like.
fn login_def() -> CredentialDef {
    CredentialDef {
        sources: vec![SourceDecl {
            kind: SourceKind::Passthrough {
                paths: std::collections::BTreeMap::new(),
                login: vec![vec!["vendor".to_string(), "login".to_string()]],
            },
            when: None,
            credentials: vec![],
            present: None,
            hint: None,
        }],
        present: None,
        ttl: None,
        persist: true,
    }
}

/// `heph auth login //auth:<name>`, as argv.
fn login_argv(name: &str) -> Vec<String> {
    ["heph", "auth", "login"]
        .into_iter()
        .map(str::to_owned)
        .chain([addr(name).format()])
        .collect()
}

/// `{token: value}`, expiring `life` after the clock's now.
fn token(clock: &Clock, value: &str, life: Duration) -> Material {
    Material {
        fields: [("token".to_string(), value.to_string())].into(),
        expires_at: Some(unix(clock.wall()) + life.as_secs()),
        ..Material::default()
    }
}

/// `material`, acquired `ago` before the clock's now.
fn acquired(clock: &Clock, material: Material, key: &str, ago: Duration) -> Acquired {
    Acquired {
        memory_only: false,
        material,
        source: "env(X)".to_string(),
        source_index: 0,
        acquired_at: clock.wall() - ago,
        key: key.to_string(),
        flight_key: key.to_string(),
        from_disk: false,
        env_derived: false,
        kept: None,
        derived_from: Vec::new().into(),
    }
}

/// The instants a source ran at.
type Calls = Arc<parking_lot::Mutex<Vec<Instant>>>;

/// A source minting `<key>-token-<n>`, living `life` from the clock's now,
/// on its n-th run, after `delay`.
fn minting(clock: &Clock, calls: &Calls, key: &str, life: Duration, delay: Duration) -> FakeRun {
    let (clock, calls, key) = (clock.clone(), Arc::clone(calls), key.to_string());
    Arc::new(move || {
        let (clock, calls, key) = (clock.clone(), Arc::clone(&calls), key.clone());
        async move {
            let n = {
                let mut calls = calls.lock();
                calls.push(Instant::now());
                calls.len()
            };
            tokio::time::sleep(delay).await;
            let material = token(&clock, &format!("{key}-token-{n}"), life);
            Ok(Rerun::Acquired(acquired(
                &clock,
                material,
                &key,
                Duration::ZERO,
            )))
        }
        .boxed()
    })
}

/// A source whose first `busy` runs find the credential lock held, then
/// mints like [`minting`].
fn busy_then(clock: &Clock, calls: &Calls, key: &str, busy: usize) -> FakeRun {
    let mint = minting(clock, calls, key, Duration::from_secs(3600), Duration::ZERO);
    let calls = Arc::clone(calls);
    Arc::new(move || {
        if calls.lock().len() < busy {
            calls.lock().push(Instant::now());
            return async {
                Err(CredentialLockBusy {
                    addr: addr("c"),
                    waited: LAPSE_LOCK_WAIT,
                }
                .into())
            }
            .boxed();
        }
        mint()
    })
}

struct Harness {
    rs: Arc<RequestState>,
    rx: tokio::sync::mpsc::UnboundedReceiver<BuildEvent>,
    clock: Clock,
    home: tempfile::TempDir,
    /// The test's own [`REFRESH_CLI_MAX`] permits: under a paused clock, a
    /// wait on the process's, held by another test's runtime, would let
    /// this one's clock auto-advance past what it measures.
    permits: Arc<tokio::sync::Semaphore>,
    _engine: Arc<Engine>,
    _dir: tempfile::TempDir,
}

fn harness() -> Harness {
    let dir = tempfile::tempdir().expect("engine dir");
    let engine = {
        let _rt = crate::engine::test_rt_enter();
        Arc::new(Engine::new(crate::engine::Config::for_tests(dir.path())).expect("engine"))
    };
    let (tx, rx) = tokio::sync::mpsc::unbounded_channel();
    let rs = engine.new_state_with_events(false, Some(tx));
    Harness {
        rs,
        rx,
        clock: Clock::fake(SystemTime::now()).0,
        home: tempfile::tempdir().expect("home"),
        permits: Arc::new(tokio::sync::Semaphore::new(
            crate::engine::live_credential::REFRESH_CLI_MAX,
        )),
        _engine: engine,
        _dir: dir,
    }
}

impl Harness {
    /// A live hold on credential `name` for the consumer's run, on its own
    /// cell, refreshed by `run`.
    fn live(&self, name: &str, run: FakeRun, held: Acquired) -> Arc<LiveCredential> {
        self.live_of(env_def(), name, run, held)
    }

    /// [`Harness::live`], refreshed through the source `def` declares.
    fn live_of(
        &self,
        def: CredentialDef,
        name: &str,
        run: FakeRun,
        held: Acquired,
    ) -> Arc<LiveCredential> {
        let mut refresher = Refresher::fake(def, 0, run);
        refresher.permits = Some(Arc::clone(&self.permits));
        LiveCredential::with_parts(
            &addr(name),
            held,
            Arc::new(CredentialCell::default()),
            Arc::new(refresher),
            CredentialStore::new(self.home.path()),
            self.clock.clone(),
            LiveRun::new(&self.rs, Some(&addr("consumer")), None, None),
        )
    }

    /// Arm one run of the consumer over `held`, each with one file `tok`.
    fn arm(&self, held: &[&Arc<LiveCredential>], timing: Timing) -> Option<RunRefresher> {
        RunRefresher::arm(
            &self.rs,
            &addr("consumer"),
            held.iter()
                .map(|l| (Arc::clone(l), vec!["tok".to_string()]))
                .collect(),
            timing,
        )
    }

    /// The refresh events emitted so far.
    fn events(&mut self) -> Vec<CredentialRefreshData> {
        let mut out = Vec::new();
        while let Ok(e) = self.rx.try_recv() {
            if let BuildEventKind::CredentialRefresh(d) = e.kind {
                out.push(*d);
            }
        }
        out
    }

    /// A [`Shared`] over one credential, `name`, for driving [`record`].
    fn shared(&self, name: &str) -> Shared {
        Shared {
            rs: Arc::downgrade(&self.rs),
            consumer: CONSUMER.to_string(),
            tallies: parking_lot::Mutex::new(vec![Tally {
                credential: addr(name).format(),
                files: vec!["tok".to_string()],
                ..Tally::default()
            }]),
            emitted: parking_lot::Mutex::default(),
            stopped: std::sync::atomic::AtomicBool::new(false),
        }
    }
}

fn timed(live: Arc<LiveCredential>) -> Timed {
    let a = live.held();
    Timed {
        schedule: Schedule::new(&a.material, a.acquired_at, CONSUMER, &live.addr().format())
            .expect("expiring material"),
        live,
        memory: Memory::None,
        stamp: None,
        last_attempt: None,
        warned_runner_pins: false,
    }
}

fn outcomes(events: &[CredentialRefreshData]) -> Vec<&RefreshOutcome> {
    events.iter().map(|e| &e.outcome).collect()
}

/// A held hour-long token whose refresh point has already passed: the
/// timer refreshes it as soon as it is armed.
fn due(clock: &Clock, value: &str, key: &str) -> Acquired {
    acquired(
        clock,
        token(clock, value, Duration::from_secs(300)),
        key,
        Duration::from_secs(3300),
    )
}

/// R-D12: every outcome of an attempt, and every failure and
/// cannot-refresh reason, is its own typed event carrying the credential,
/// the consumer, its files and the attempt. `armed`, `short_lifetime`,
/// `snapshot_only` and `stopped` come from arming, a pinned file, an
/// environment snapshot and teardown.
#[tokio::test]
async fn each_outcome_emits_its_typed_event() {
    let mut h = harness();
    let refreshed = |from| Outcome::Refreshed {
        from,
        old_expires_at: Some(1),
        new_expires_at: Some(2),
        written: None,
    };
    let failed = |reason| Outcome::Failed {
        reason,
        message: "the vendor CLI says no".to_string(),
        error: None,
    };
    let rows: Vec<(Outcome, Vec<RefreshOutcome>)> = vec![
        (refreshed(Origin::Source), vec![RefreshOutcome::Refreshed]),
        (refreshed(Origin::Store), vec![RefreshOutcome::Refreshed]),
        (
            Outcome::Refreshed {
                from: Origin::Source,
                old_expires_at: Some(1),
                new_expires_at: Some(2),
                written: Some(FilesWritten::Written {
                    replaced: vec![],
                    snapshot_only: vec![("tok".into(), SnapshotReason::FilePinned)],
                    runner_pins: false,
                }),
            },
            vec![
                RefreshOutcome::Refreshed,
                RefreshOutcome::SnapshotOnly {
                    reason: SnapshotOnlyReason::FilePinned,
                },
            ],
        ),
        // R-E3: written, but the runner keeps the old files: never
        // `refreshed`, and one event, not a second `file_pinned` for a file
        // the target would not have seen anyway.
        (
            Outcome::Refreshed {
                from: Origin::Source,
                old_expires_at: Some(1),
                new_expires_at: Some(2),
                written: Some(FilesWritten::Written {
                    replaced: vec!["tok".into()],
                    snapshot_only: vec![("cfg".into(), SnapshotReason::FilePinned)],
                    runner_pins: true,
                }),
            },
            vec![RefreshOutcome::SnapshotOnly {
                reason: SnapshotOnlyReason::RunnerPinned,
            }],
        ),
        (Outcome::StillCurrent, vec![RefreshOutcome::StillCurrent]),
        (Outcome::Busy, vec![RefreshOutcome::Busy]),
    ]
    .into_iter()
    .chain(
        [
            (
                FailReason::SourceExit { code: Some(3) },
                RefreshFailReason::SourceExit { code: Some(3) },
            ),
            (
                FailReason::LoginRequired {
                    command: "vendor login".to_string(),
                },
                RefreshFailReason::LoginRequired {
                    command: "vendor login".to_string(),
                },
            ),
            (FailReason::TimedOut, RefreshFailReason::TimedOut),
            (
                FailReason::StoreStampUnchanged,
                RefreshFailReason::StoreStampUnchanged,
            ),
            (FailReason::Cancelled, RefreshFailReason::Cancelled),
            (FailReason::RenderFailed, RefreshFailReason::RenderFailed),
            (FailReason::WriteFailed, RefreshFailReason::WriteFailed),
            (FailReason::Other, RefreshFailReason::Other),
        ]
        .into_iter()
        .map(|(r, want)| {
            (
                failed(r),
                vec![RefreshOutcome::Failed {
                    reason: want,
                    remedy: Vec::new(),
                }],
            )
        }),
    )
    .chain(
        [
            (
                CannotRefresh::TargetSource,
                CannotRefreshReason::TargetSource,
            ),
            (CannotRefresh::NoKeptSandbox, CannotRefreshReason::NoSandbox),
            (CannotRefresh::NoSource, CannotRefreshReason::NoSource),
            (CannotRefresh::NotHeld, CannotRefreshReason::NotHeld),
            (
                CannotRefresh::DuringSignIn,
                CannotRefreshReason::DuringSignIn,
            ),
        ]
        .into_iter()
        .map(|(c, want)| {
            (
                Outcome::CannotRefresh(c),
                vec![RefreshOutcome::CannotRefresh { reason: want }],
            )
        }),
    )
    .collect();
    for (i, (outcome, want)) in rows.into_iter().enumerate() {
        let name = format!("c{i}");
        let calls = Calls::default();
        let live = h.live(
            &name,
            minting(
                &h.clock,
                &calls,
                &name,
                Duration::from_secs(3600),
                Duration::ZERO,
            ),
            acquired(
                &h.clock,
                token(&h.clock, "held", Duration::from_secs(3600)),
                &name,
                Duration::ZERO,
            ),
        );
        let shared = h.shared(&name);
        let mut t = timed(live);
        let row = format!("{outcome:?}");
        record(&shared, 0, &mut t, 7, outcome, &Timing::default());
        let events = h.events();
        // A sign-in is the remedy of a source that needs one, as argv.
        let want: Vec<RefreshOutcome> = want
            .into_iter()
            .map(|o| match o {
                RefreshOutcome::Failed {
                    reason: reason @ RefreshFailReason::LoginRequired { .. },
                    ..
                } => RefreshOutcome::Failed {
                    reason,
                    remedy: login_argv(&name),
                },
                o => o,
            })
            .collect();
        assert_eq!(outcomes(&events), want.iter().collect::<Vec<_>>(), "{row}");
        let first = events.first().expect("an event");
        assert_eq!(first.credential, addr(&name).format(), "{row}");
        assert_eq!(first.consumer, CONSUMER, "{row}");
        assert_eq!(first.files, ["tok"], "{row}");
        assert_eq!(first.attempt, 7, "{row}");
        if let RefreshOutcome::Refreshed = first.outcome {
            assert!(first.from.is_some(), "{row}: a refresh says where from");
        }
    }

    // Arming, a short life and teardown.
    let calls = Calls::default();
    let long = h.live(
        "long",
        minting(
            &h.clock,
            &calls,
            "long",
            Duration::from_secs(3600),
            Duration::ZERO,
        ),
        acquired(
            &h.clock,
            token(&h.clock, "held", Duration::from_secs(3600)),
            "long",
            Duration::ZERO,
        ),
    );
    let short = h.live(
        "short",
        minting(
            &h.clock,
            &calls,
            "short",
            Duration::from_secs(30),
            Duration::ZERO,
        ),
        acquired(
            &h.clock,
            token(&h.clock, "held", Duration::from_secs(30)),
            "short",
            Duration::ZERO,
        ),
    );
    let run = h.arm(&[&long, &short], Timing::default()).expect("armed");
    let events = h.events();
    let kinds: Vec<(&str, &RefreshOutcome)> = events
        .iter()
        .map(|e| (e.credential.as_str(), &e.outcome))
        .collect();
    assert!(
        matches!(
            kinds[..],
            [
                (_, RefreshOutcome::Armed { floor_secs: 15, .. }),
                (_, RefreshOutcome::Armed { floor_secs: 15, .. }),
                (_, RefreshOutcome::ShortLifetime),
            ]
        ),
        "{kinds:?}"
    );
    assert_eq!(kinds[2].0, addr("short").format());
    run.stop();
    let stopped = h.events();
    assert_eq!(stopped.len(), 2, "{stopped:?}");
    for e in &stopped {
        assert!(matches!(e.outcome, RefreshOutcome::Stopped { .. }), "{e:?}");
    }

    // An environment variable holding expiring material.
    let material = token(&h.clock, "env-secret", Duration::from_secs(60));
    warn_env_snapshots(
        &h.rs,
        &addr("consumer"),
        std::iter::once(EnvSnapshot {
            addr: &addr("env"),
            material: &material,
            vars: &["TOKEN".to_string()].into(),
        }),
        h.clock.wall(),
    );
    let env = h.events();
    assert_eq!(
        outcomes(&env),
        [&RefreshOutcome::SnapshotOnly {
            reason: SnapshotOnlyReason::Env
        }]
    );
    assert_eq!(env[0].via, RefreshVia::Env);
}

/// R-D12: an attempt's outcome equal to the last one emitted for the
/// credential is dropped; a different one in between emits again, and
/// `stopped` carries every attempt.
#[tokio::test(start_paused = true)]
async fn repeated_identical_outcomes_collapse_into_one_event() {
    let mut h = harness();
    // The timer, against a lock that stays busy: one `busy`, many attempts.
    let calls = Calls::default();
    let live = h.live(
        "busy",
        busy_then(&h.clock, &calls, "busy", usize::MAX),
        due(&h.clock, "held", "busy"),
    );
    let run = h.arm(&[&live], Timing::default()).expect("armed");
    tokio::time::sleep(Duration::from_secs(200)).await;
    let attempts = calls.lock().len();
    assert!(
        attempts >= 4,
        "{attempts} attempts in 200 s: {:?}",
        h.events()
    );
    run.stop();
    let events = h.events();
    assert!(
        matches!(
            outcomes(&events)[..],
            [
                RefreshOutcome::Armed { .. },
                RefreshOutcome::Busy,
                RefreshOutcome::Stopped { .. }
            ]
        ),
        "{events:?}"
    );
    let Some(RefreshOutcome::Stopped {
        attempts: counted,
        refreshed: 0,
        failed: 0,
    }) = events.last().map(|e| &e.outcome)
    else {
        panic!("{events:?}");
    };
    assert_eq!(usize::try_from(*counted).ok(), Some(attempts));

    // Consecutive and identical only: a repeat collapses when its outcome,
    // reason and payload match; a different exit code is another event, and
    // `refreshed` never collapses (each carries its new expiry).
    let live = h.live(
        "mixed",
        minting(
            &h.clock,
            &calls,
            "mixed",
            Duration::from_secs(3600),
            Duration::ZERO,
        ),
        due(&h.clock, "held", "mixed"),
    );
    let shared = h.shared("mixed");
    let mut t = timed(live);
    let exit = |code| Outcome::Failed {
        reason: FailReason::SourceExit { code: Some(code) },
        message: "no".to_string(),
        error: None,
    };
    let refreshed = |new| Outcome::Refreshed {
        from: Origin::Source,
        old_expires_at: Some(1),
        new_expires_at: Some(new),
        written: None,
    };
    for (n, outcome) in [
        Outcome::Busy,
        Outcome::Busy,
        exit(1),
        exit(1),
        exit(2),
        refreshed(2),
        refreshed(3),
        Outcome::Busy,
    ]
    .into_iter()
    .enumerate()
    {
        record(
            &shared,
            0,
            &mut t,
            u32::try_from(n).unwrap_or(0),
            outcome,
            &Timing::default(),
        );
    }
    let events = h.events();
    assert!(
        matches!(
            outcomes(&events)[..],
            [
                RefreshOutcome::Busy,
                RefreshOutcome::Failed {
                    reason: RefreshFailReason::SourceExit { code: Some(1) },
                    ..
                },
                RefreshOutcome::Failed {
                    reason: RefreshFailReason::SourceExit { code: Some(2) },
                    ..
                },
                RefreshOutcome::Refreshed,
                RefreshOutcome::Refreshed,
                RefreshOutcome::Busy
            ]
        ),
        "{events:?}"
    );
    assert_eq!(
        shared.tallies.lock()[0].failed,
        3,
        "every failure is counted"
    );
}

/// R-I11: neither the event nor the warnings of a refresh, a failed refresh
/// or an environment snapshot carry the material.
#[tokio::test(start_paused = true)]
async fn the_refresh_event_and_warn_carry_no_material() {
    #[derive(Clone, Default)]
    struct Captured(Arc<std::sync::Mutex<Vec<u8>>>);
    impl std::io::Write for Captured {
        fn write(&mut self, buf: &[u8]) -> std::io::Result<usize> {
            self.0
                .lock()
                .map_err(|e| std::io::Error::other(e.to_string()))?
                .extend_from_slice(buf);
            Ok(buf.len())
        }
        fn flush(&mut self) -> std::io::Result<()> {
            Ok(())
        }
    }
    let log = Captured::default();
    let writer = log.clone();
    let _second = hcore::blocking::set_default(&tracing_subscriber::registry().into());
    let _guard = hcore::blocking::set_default(
        &tracing_subscriber::fmt()
            .with_writer(move || writer.clone())
            .with_ansi(false)
            .with_max_level(tracing::Level::DEBUG)
            .finish()
            .into(),
    );

    let mut h = harness();
    // The held token is short-lived; the first run gives a later one, the
    // second (at the floor) fails.
    let runs = Arc::new(AtomicUsize::new(0));
    let fake: FakeRun = {
        let (clock, runs) = (h.clock.clone(), Arc::clone(&runs));
        Arc::new(move || {
            let n = runs.fetch_add(1, Ordering::SeqCst);
            let a = acquired(
                &clock,
                token(&clock, "sek-new-mint", Duration::from_secs(40)),
                "sek",
                Duration::ZERO,
            );
            async move {
                if n == 0 {
                    Ok(Rerun::Acquired(a))
                } else {
                    Err(anyhow::anyhow!("the vendor CLI says no"))
                }
            }
            .boxed()
        })
    };
    let live = h.live(
        "sek",
        fake,
        acquired(
            &h.clock,
            token(&h.clock, "sek-old-held", Duration::from_secs(30)),
            "sek",
            Duration::ZERO,
        ),
    );
    let run = h.arm(&[&live], Timing::default()).expect("armed");
    tokio::time::sleep(Duration::from_secs(120)).await;
    assert!(runs.load(Ordering::SeqCst) >= 2, "refreshed, then failed");
    run.stop();
    let material = token(&h.clock, "sek-env-value", Duration::from_secs(60));
    warn_env_snapshots(
        &h.rs,
        &addr("consumer"),
        std::iter::once(EnvSnapshot {
            addr: &addr("env"),
            material: &material,
            vars: &["TOKEN".to_string()].into(),
        }),
        h.clock.wall(),
    );

    let events = h.events();
    let kinds = outcomes(&events);
    assert!(kinds.contains(&&RefreshOutcome::Refreshed), "{kinds:?}");
    assert!(
        kinds
            .iter()
            .any(|k| matches!(k, RefreshOutcome::Failed { .. })),
        "{kinds:?}"
    );
    assert!(
        kinds.iter().any(|k| matches!(
            k,
            RefreshOutcome::SnapshotOnly {
                reason: SnapshotOnlyReason::Env
            }
        )),
        "{kinds:?}"
    );
    for e in &events {
        let json = serde_json::to_string(e).expect("serialize");
        assert!(!json.contains("sek-"), "material in an event: {json}");
    }
    let text = String::from_utf8_lossy(&log.0.lock().expect("log buffer")).into_owned();
    assert!(text.contains("ahead of expiry failed"), "{text}");
    assert!(text.contains("environment variable holds"), "{text}");
    assert!(!text.contains("sek-"), "material in a warning: {text}");
}

/// R-I14: a run's qualifying credentials share one task, and every one of
/// them is refreshed by it; a run whose material has no expiry spawns none.
#[tokio::test(start_paused = true)]
async fn one_task_serves_every_qualifying_credential_of_a_run() {
    let mut h = harness();
    let calls = Calls::default();
    let held: Vec<Arc<LiveCredential>> = ["a", "b", "c"]
        .into_iter()
        .map(|name| {
            h.live(
                name,
                minting(
                    &h.clock,
                    &calls,
                    name,
                    Duration::from_secs(3600),
                    Duration::ZERO,
                ),
                due(&h.clock, "held", name),
            )
        })
        .collect();
    let metrics = tokio::runtime::Handle::current().metrics();
    let before = metrics.num_alive_tasks();
    let run = h
        .arm(&held.iter().collect::<Vec<_>>(), Timing::default())
        .expect("armed");
    assert_eq!(metrics.num_alive_tasks(), before + 1, "one task for three");
    tokio::time::sleep(Duration::from_secs(5)).await;
    let mut refreshed: Vec<String> = h
        .events()
        .into_iter()
        .filter(|e| e.outcome == RefreshOutcome::Refreshed)
        .map(|e| e.credential)
        .collect();
    refreshed.sort();
    assert_eq!(
        refreshed,
        ["a", "b", "c"].map(|n| addr(n).format()),
        "every credential refreshed by the one task"
    );
    run.stop();

    // No expiry: nothing qualifies, no task.
    let plain = h.live(
        "plain",
        minting(
            &h.clock,
            &calls,
            "plain",
            Duration::from_secs(3600),
            Duration::ZERO,
        ),
        acquired(
            &h.clock,
            Material {
                expires_at: None,
                ..token(&h.clock, "held", Duration::ZERO)
            },
            "plain",
            Duration::ZERO,
        ),
    );
    let before = metrics.num_alive_tasks();
    assert!(h.arm(&[&plain], Timing::default()).is_none());
    assert_eq!(metrics.num_alive_tasks(), before);
}

/// A slow refresh (a nested login, up to minutes) holds no other
/// credential of the run: its refresh runs while the slow one waits.
#[tokio::test(start_paused = true)]
async fn a_slow_refresh_does_not_delay_another_credential_of_the_run() {
    let mut h = harness();
    let slow_calls = Calls::default();
    let fast_calls = Calls::default();
    // The slow one's point is ~10 min before the fast one's, and its
    // refresh takes 20 min.
    let slow = h.live(
        "slow",
        minting(
            &h.clock,
            &slow_calls,
            "slow",
            Duration::from_secs(3600),
            Duration::from_secs(20 * 60),
        ),
        acquired(
            &h.clock,
            token(&h.clock, "slow-held", Duration::from_secs(3000)),
            "slow",
            Duration::ZERO,
        ),
    );
    let fast = h.live(
        "fast",
        minting(
            &h.clock,
            &fast_calls,
            "fast",
            Duration::from_secs(3600),
            Duration::ZERO,
        ),
        acquired(
            &h.clock,
            token(&h.clock, "fast-held", Duration::from_secs(3600)),
            "fast",
            Duration::ZERO,
        ),
    );
    let start = Instant::now();
    let run = h.arm(&[&slow, &fast], Timing::default()).expect("armed");
    tokio::time::sleep(Duration::from_secs(3300)).await;
    let slow_at = slow_calls
        .lock()
        .first()
        .copied()
        .expect("the slow one started");
    let fast_at = fast_calls
        .lock()
        .first()
        .copied()
        .expect("the fast one started");
    assert!(
        slow_at < fast_at,
        "the slow refresh started first ({:?} vs {:?})",
        slow_at - start,
        fast_at - start
    );
    let refreshed: Vec<String> = h
        .events()
        .into_iter()
        .filter(|e| e.outcome == RefreshOutcome::Refreshed)
        .map(|e| e.credential)
        .collect();
    assert_eq!(
        refreshed,
        [addr("fast").format()],
        "the fast credential refreshed while the slow one is still in flight"
    );
    assert_eq!(
        fast.held().material.fields.get("token").map(String::as_str),
        Some("fast-token-1")
    );
    tokio::time::sleep(Duration::from_secs(20 * 60)).await;
    assert_eq!(
        slow.held().material.fields.get("token").map(String::as_str),
        Some("slow-token-1"),
        "and the slow one lands too"
    );
    run.stop();
}

/// R-D7: runs that found the credential lock busy together retry at the
/// floor plus each one's own jitter, not all at once.
#[tokio::test(start_paused = true)]
async fn busy_waiters_do_not_retry_in_lockstep() {
    const N: usize = 20;
    let h = harness();
    let start = Instant::now();
    let mut runs = Vec::new();
    let mut calls = Vec::new();
    for i in 0..N {
        let key = format!("lockstep-{i}");
        let c = Calls::default();
        let live = h.live(
            "c",
            busy_then(&h.clock, &c, &key, 1),
            due(&h.clock, "held", &key),
        );
        let run = RunRefresher::arm(
            &h.rs,
            &addr(&format!("consumer{i}")),
            vec![(live, vec!["tok".to_string()])],
            Timing::default(),
        )
        .expect("armed");
        runs.push(run);
        calls.push(c);
    }
    tokio::time::sleep(Duration::from_secs(120)).await;
    let mut retries = Vec::new();
    for c in &calls {
        let c = c.lock();
        let [first, retry] = c[..] else {
            panic!("one busy attempt, then one retry: {:?}", *c);
        };
        assert_eq!(first, start, "every run found the lock busy at once");
        assert!(
            retry - first >= Timing::default().floor,
            "never before the floor"
        );
        retries.push(retry);
    }
    retries.sort();
    retries.dedup();
    assert!(
        retries.len() >= N / 2,
        "{} distinct retry instants for {N} waiters",
        retries.len()
    );
    let spread = *retries.last().expect("retries") - *retries.first().expect("retries");
    assert!(
        spread >= Duration::from_secs(10),
        "retries spread over {spread:?}"
    );
    for r in &runs {
        r.stop();
    }
}

/// The gaps between consecutive source runs.
fn gaps(calls: &Calls) -> Vec<Duration> {
    calls.lock().windows(2).map(|w| w[1] - w[0]).collect()
}

/// R-D8: a life under four floors refreshes at the floor, and says
/// `short_lifetime` once, not on every refresh.
#[tokio::test(start_paused = true)]
async fn a_lifetime_under_the_margin_refreshes_at_the_floor_and_reports_short_lifetime() {
    let mut h = harness();
    let life = Duration::from_secs(30);
    let calls = Calls::default();
    let live = h.live(
        "short",
        minting(&h.clock, &calls, "short", life, Duration::ZERO),
        acquired(
            &h.clock,
            token(&h.clock, "held", life),
            "short",
            Duration::ZERO,
        ),
    );
    let run = h.arm(&[&live], Timing::default()).expect("armed");
    tokio::time::sleep(Duration::from_secs(180)).await;
    run.stop();
    let floor = Timing::default().floor;
    let gaps = gaps(&calls);
    assert!(gaps.len() >= 8, "it keeps refreshing: {gaps:?}");
    for g in &gaps {
        assert!(
            *g >= floor && *g < floor + Duration::from_secs(2),
            "{gaps:?}"
        );
    }
    let events = h.events();
    let short = events
        .iter()
        .filter(|e| e.outcome == RefreshOutcome::ShortLifetime)
        .count();
    assert_eq!(short, 1, "{events:?}");
    // Consecutive refreshes collapse into one event (R-D12); `stopped`
    // counts them all.
    let n = u32::try_from(calls.lock().len()).ok();
    assert!(
        events.iter().any(|e| matches!(
            e.outcome,
            RefreshOutcome::Stopped { refreshed, .. } if Some(refreshed) == n
        )),
        "{events:?}"
    );
}

/// R-I3: however short the token, two source runs are never closer than
/// the floor: 4 s tokens give at most five runs in a minute.
#[tokio::test(start_paused = true)]
async fn attempts_are_never_closer_than_the_floor() {
    let mut h = harness();
    // Expiries are whole seconds, and the first attempt comes under a
    // second after the held token was minted (at a quarter of its life).
    // From an anchor in the first quarter of a second, the first refresh
    // mints the held token's expiry again: `still_current`, and past the
    // held token's usable end the timer waits on the entry's stamp alone,
    // so the source runs once. Half a second in, the first refresh lands
    // in the next second whatever the jitter (< life / 20).
    let anchor = SystemTime::UNIX_EPOCH
        + Duration::from_secs(unix(SystemTime::now()))
        + Duration::from_millis(500);
    h.clock = Clock::fake(anchor).0;
    let life = Duration::from_secs(4);
    let calls = Calls::default();
    let live = h.live(
        "tiny",
        minting(&h.clock, &calls, "tiny", life, Duration::ZERO),
        acquired(
            &h.clock,
            token(&h.clock, "held", life),
            "tiny",
            Duration::ZERO,
        ),
    );
    let run = h.arm(&[&live], Timing::default()).expect("armed");
    tokio::time::sleep(Duration::from_secs(60)).await;
    run.stop();
    let n = calls.lock().len();
    assert!(
        (4..=5).contains(&n),
        "{n} source runs in 60 s: {:?}",
        outcomes(&h.events())
    );
    for g in gaps(&calls) {
        assert!(g >= Timing::default().floor, "a gap of {g:?}");
    }
}

/// R-I16: the timer's abort is lazy, so an attempt can finish after the
/// run's teardown. Once its hold is closed it is neither counted nor
/// emitted, and once the run reported `stopped`, nothing else is emitted.
#[tokio::test]
async fn nothing_is_counted_or_emitted_after_teardown() {
    let mut h = harness();
    let refreshed = || Outcome::Refreshed {
        from: Origin::Source,
        old_expires_at: Some(1),
        new_expires_at: Some(2),
        written: None,
    };
    let live = |h: &Harness, name: &str| {
        h.live(
            name,
            minting(
                &h.clock,
                &Calls::default(),
                name,
                Duration::from_secs(3600),
                Duration::ZERO,
            ),
            acquired(
                &h.clock,
                token(&h.clock, "held", Duration::from_secs(3600)),
                name,
                Duration::ZERO,
            ),
        )
    };

    // An attempt that finished after its hold was closed.
    let closed = live(&h, "closed");
    let shared = h.shared("closed");
    let mut t = timed(Arc::clone(&closed));
    closed.close();
    assert!(
        !record(&shared, 0, &mut t, 1, refreshed(), &Timing::default()),
        "the timer stops timing it"
    );
    assert_eq!(outcomes(&h.events()), Vec::<&RefreshOutcome>::new());
    let counts = shared
        .tallies
        .lock()
        .iter()
        .map(|t| (t.refreshed, t.failed))
        .collect::<Vec<_>>();
    assert_eq!(counts, [(0, 0)], "nothing counted");

    // An attempt that finished after the run reported `stopped`, its hold
    // not closed yet.
    let open = live(&h, "open");
    let run = h.arm(&[&open], Timing::default()).expect("armed");
    run.stop();
    let mut t = timed(Arc::clone(&open));
    record(&run.shared, 0, &mut t, 1, refreshed(), &Timing::default());
    record(
        &run.shared,
        0,
        &mut t,
        2,
        Outcome::Failed {
            reason: FailReason::SourceExit { code: Some(1) },
            message: "the vendor CLI says no".to_string(),
            error: None,
        },
        &Timing::default(),
    );
    let events = h.events();
    assert!(
        matches!(
            outcomes(&events)[..],
            [RefreshOutcome::Armed { .. }, RefreshOutcome::Stopped { .. }]
        ),
        "{events:?}"
    );
}

/// A write of the run's files that failed is not the source's answer: it is
/// not remembered against the entry, and the next attempt is planned at the
/// floor, not left to the entry's stamp.
#[tokio::test]
async fn a_write_failure_is_retried_after_the_floor() {
    let mut h = harness();
    for (i, reason) in [FailReason::WriteFailed].into_iter().enumerate() {
        let name = format!("c{i}");
        let live = h.live(
            &name,
            minting(
                &h.clock,
                &Calls::default(),
                &name,
                Duration::from_secs(3600),
                Duration::ZERO,
            ),
            acquired(
                &h.clock,
                token(&h.clock, "held", Duration::from_secs(3600)),
                &name,
                Duration::ZERO,
            ),
        );
        let shared = h.shared(&name);
        let mut t = timed(live);
        let row = format!("{reason:?}");
        record(
            &shared,
            0,
            &mut t,
            1,
            Outcome::Failed {
                reason,
                message: "the disk is full".to_string(),
                error: None,
            },
            &Timing::default(),
        );
        let events = h.events();
        let [event] = &events[..] else {
            panic!("{row}: one event: {events:?}");
        };
        assert!(
            matches!(event.outcome, RefreshOutcome::Failed { .. }),
            "{row}: {event:?}"
        );
        assert_eq!(
            event.next_attempt_at,
            Some(unix(h.clock.wall() + Timing::default().floor)),
            "{row}: retried after the floor"
        );
    }
}

/// PV1/PV2: a failed refresh's hint gives each reason its own next action,
/// with the exit code and the old expiry in RFC 3339. The sign-in is
/// offered, and carried as argv on the event's `remedy`, only for a source
/// that needs a sign-in or whose command failed and declares a `login`.
#[tokio::test]
async fn a_failure_hint_gives_each_reason_its_own_next_action() {
    const LOGIN: &str = "`heph auth login";
    let mut h = harness();
    // (source declares a login, reason, wanted remedy, words the hint has)
    let rows: Vec<(bool, FailReason, bool, &[&str])> = vec![
        (
            true,
            FailReason::SourceExit { code: Some(3) },
            true,
            &["(source_exit, code 3)", LOGIN],
        ),
        (
            false,
            FailReason::SourceExit { code: Some(3) },
            false,
            &["(source_exit, code 3)", "Fix the source"],
        ),
        (
            false,
            FailReason::LoginRequired {
                command: "heph auth login x".to_string(),
            },
            true,
            &["(login_required)", LOGIN],
        ),
        (
            true,
            FailReason::TimedOut,
            false,
            &["(timed_out)", "without input"],
        ),
        (
            true,
            FailReason::RenderFailed,
            false,
            &["(render_failed)", "presentation"],
        ),
        (
            true,
            FailReason::Cancelled,
            false,
            &["(cancelled)", "Nothing to do"],
        ),
        (
            true,
            FailReason::StoreStampUnchanged,
            false,
            &["(store_stamp_unchanged)", "Fix the source"],
        ),
        // No sign-in for any of these three, even from a source with a
        // `login`: a sign-in repairs none of them.
        (
            true,
            FailReason::WriteFailed,
            false,
            &["(write_failed)", "Check the file system"],
        ),
        (true, FailReason::Other, false, &["(other)", "Read the log"]),
    ];
    let expiry_secs = unix(h.clock.wall() + Duration::from_secs(600));
    let rfc3339 =
        chrono::DateTime::from_timestamp(i64::try_from(expiry_secs).expect("in range"), 0)
            .expect("a time")
            .to_rfc3339();
    for (i, (signs_in, reason, wants_remedy, words)) in rows.into_iter().enumerate() {
        let name = format!("h{i}");
        let calls = Calls::default();
        let live = h.live_of(
            if signs_in { login_def() } else { env_def() },
            &name,
            minting(
                &h.clock,
                &calls,
                &name,
                Duration::from_secs(3600),
                Duration::ZERO,
            ),
            acquired(
                &h.clock,
                token(&h.clock, "held", Duration::from_secs(3600)),
                &name,
                Duration::ZERO,
            ),
        );
        let shared = h.shared(&name);
        shared.tallies.lock()[0].expires_at = Some(expiry_secs);
        let mut t = timed(live);
        let row = format!("{reason:?} (login declared: {signs_in})");
        record(
            &shared,
            0,
            &mut t,
            1,
            Outcome::Failed {
                reason,
                message: "no".to_string(),
                error: None,
            },
            &Timing::default(),
        );
        let events = h.events();
        let remedy = match &events.first().expect("an event").outcome {
            RefreshOutcome::Failed { remedy, .. } => remedy.clone(),
            other => panic!("{row}: {other:?}"),
        };
        let want = if wants_remedy {
            login_argv(&name)
        } else {
            Vec::new()
        };
        assert_eq!(remedy, want, "{row}");
        let hints = failure_hints(&shared.tallies.lock(), h.clock.wall());
        let [hint] = hints.as_slice() else {
            panic!("{row}: {hints:?}");
        };
        let text = &hint.text;
        assert!(
            text.len() <= hcore::diagnostic::HINT_CAP,
            "{row}: a box would cut it: {text}"
        );
        assert!(text.contains(&rfc3339), "{row}: {text}");
        assert!(text.contains("before it expired"), "{row}: {text}");
        assert!(!text.contains("Unix time"), "{row}: {text}");
        for w in words {
            assert!(text.contains(w), "{row}: {w:?} not in {text}");
        }
        if !wants_remedy {
            assert!(!text.contains("auth login"), "{row}: {text}");
        }
    }
}

/// `DeclarationChanged` is no longer produced by a refresh, but a recording
/// made before may still carry it, and the hint renders it (board r5 fq 9):
/// its name and its own next action, no sign-in.
#[test]
fn a_declaration_changed_failure_still_renders_its_hint() {
    let now = std::time::SystemTime::UNIX_EPOCH + Duration::from_secs(1_000_000);
    let tally = Tally {
        credential: "//auth:c".to_owned(),
        failure: Some((RefreshFailReason::DeclarationChanged, Vec::new())),
        expires_at: Some(unix(now + Duration::from_secs(600))),
        ..Tally::default()
    };
    let hints = failure_hints(&[tally], now);
    let [hint] = hints.as_slice() else {
        panic!("{hints:?}");
    };
    let text = &hint.text;
    assert!(text.contains("(declaration_changed)"), "{text}");
    assert!(
        text.contains("Run again: the declaration changed mid-run."),
        "{text}"
    );
    assert!(!text.contains("auth login"), "{text}");
    assert!(text.len() <= hcore::diagnostic::HINT_CAP, "{text}");
}
