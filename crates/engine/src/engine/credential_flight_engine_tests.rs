//! Command flights through the engine, with a fake component in place of
//! `auth.exec`: what every waiter sees when a flight errors, panics or times
//! out, and that the flight map is empty after each exit.

use std::sync::atomic::{AtomicUsize, Ordering};

use super::keys_golden::{call, list, map, s};
use super::*;
use hplugin::credential::source::{
    Acquired as SourceAcquired, CredentialSource, ProbeOutcome, Yield,
};

/// What the fake source's acquire does once its gate opens.
#[derive(Debug, Clone, Copy)]
enum Then {
    Material,
    Fail,
    Panic,
    /// Never answer: only heph's bound ends it.
    Hang,
    /// Answer with material after an hour (on a paused clock).
    Slow,
    /// Answer with [`SECRET`], long enough to be scrubbed.
    Secret,
    /// Fail with [`RunnerNotResolved`]: a runner the walk did not prepare.
    NoRunner,
    /// Answer with material that carries an `env_digest`, so its key is not
    /// its flight key. The material of run `n` lapses `n` times ten hours
    /// after the real time, so each run's lapses later than the one before.
    Digest,
    /// Answer with material that has no `env_digest`. The material of run `n`
    /// lapses `n` times ten hours after the real time. A test that moves the
    /// engine's wall clock 15h on finds run 1's lapsed and run 2's usable.
    Lapsing,
}

/// The token [`Then::Secret`] answers with.
const SECRET: &str = "refreshed-secret-0123456789";

/// The material [`Then::Material`] and [`Then::Slow`] answer with.
fn fake_material() -> Material {
    Material {
        fields: [("token".to_owned(), "v".to_owned())].into(),
        ..Material::default()
    }
}

/// A component in place of `auth.exec`: it applies, and its acquire waits
/// for the test's gate, then does what `then` says.
struct Fake {
    then: Then,
    gate: tokio::sync::watch::Receiver<bool>,
    runs: AtomicUsize,
    /// Acquires in progress now, and the most there ever were at once.
    running: AtomicUsize,
    peak: AtomicUsize,
}

/// Counts one acquire in [`Fake::running`] while it lives.
struct Running<'a>(&'a Fake);

impl<'a> Running<'a> {
    fn enter(fake: &'a Fake) -> Self {
        let now = fake.running.fetch_add(1, Ordering::SeqCst) + 1;
        fake.peak.fetch_max(now, Ordering::SeqCst);
        Self(fake)
    }
}

impl Drop for Running<'_> {
    fn drop(&mut self) {
        self.0.running.fetch_sub(1, Ordering::SeqCst);
    }
}

#[async_trait::async_trait]
impl CredentialSource for Fake {
    fn name(&self) -> &str {
        "exec"
    }
    async fn yields(
        &self,
        _config: &serde_json::Value,
        _kinds: &[hplugin::credential::source::MaterialKindDecl],
    ) -> anyhow::Result<Yield> {
        Ok(Yield::Deferred)
    }
    async fn probe(
        &self,
        _ctx: &dyn SourceContext,
        _config: &serde_json::Value,
    ) -> anyhow::Result<ProbeOutcome> {
        Ok(ProbeOutcome::Applies)
    }
    async fn acquire(
        &self,
        _ctx: &dyn SourceContext,
        _config: &serde_json::Value,
    ) -> anyhow::Result<SourceAcquired> {
        let _running = Running::enter(self);
        let run = u32::try_from(self.runs.fetch_add(1, Ordering::SeqCst) + 1).unwrap_or(u32::MAX);
        let mut gate = self.gate.clone();
        let _ = gate.wait_for(|open| *open).await;
        match self.then {
            Then::Material => Ok(SourceAcquired::Material(fake_material())),
            Then::Fail => anyhow::bail!("the fake source failed"),
            Then::NoRunner => Err(anyhow::Error::new(RunnerNotResolved {
                credential: crate::engine::cache_test_support::addr("c"),
                source: "exec(acme)".to_owned(),
                runner: crate::engine::cache_test_support::addr("r"),
            })),
            Then::Panic => panic!("the fake source panicked"),
            Then::Hang => std::future::pending().await,
            Then::Slow => {
                tokio::time::sleep(std::time::Duration::from_secs(3600)).await;
                Ok(SourceAcquired::Material(fake_material()))
            }
            Then::Secret => Ok(SourceAcquired::Material(Material {
                fields: [("token".to_owned(), SECRET.to_owned())].into(),
                ..fake_material()
            })),
            Then::Digest => Ok(SourceAcquired::Material(Material {
                expires_at: Some(crate::engine::credential_store::unix_secs(
                    SystemTime::now() + std::time::Duration::from_secs(10 * 3600) * run,
                )),
                env_digest: Some("host-env".to_owned()),
                ..fake_material()
            })),
            Then::Lapsing => Ok(SourceAcquired::Material(Material {
                expires_at: Some(crate::engine::credential_store::unix_secs(
                    SystemTime::now() + std::time::Duration::from_secs(10 * 3600) * run,
                )),
                ..fake_material()
            })),
        }
    }
}

struct Harness {
    engine: Arc<Engine>,
    fake: Arc<Fake>,
    open: tokio::sync::watch::Sender<bool>,
    addr: Addr,
    def: Arc<CredentialDef>,
    consumer: Addr,
    _dir: hcore::fsutil::TempDir,
}

impl Harness {
    /// `exec_named` are the `heph.auth.exec` keyword arguments.
    fn new(then: Then, exec_named: &[(&str, hcore::htvalue::Value)]) -> Self {
        Self::with_engine(then, exec_named, |_| {})
    }

    /// [`new`](Self::new), with `setup` run on the engine before it is
    /// shared (a plugin registered, say).
    fn with_engine(
        then: Then,
        exec_named: &[(&str, hcore::htvalue::Value)],
        setup: impl FnOnce(&mut Engine),
    ) -> Self {
        let dir = hcore::fsutil::tempdir().expect("tempdir");
        let (open, gate) = tokio::sync::watch::channel(false);
        let fake = Arc::new(Fake {
            then,
            gate,
            runs: AtomicUsize::new(0),
            running: AtomicUsize::new(0),
            peak: AtomicUsize::new(0),
        });
        let mut engine = Engine::new(crate::engine::Config::for_tests(dir.path())).expect("engine");
        engine
            .credential_sources
            .insert("auth.exec".to_string(), Arc::clone(&fake) as _);
        setup(&mut engine);
        let addr = crate::engine::cache_test_support::addr("c");
        let spec = hplugin::provider::TargetSpec {
            addr: addr.clone(),
            driver: DRIVER_NAME.to_string(),
            config: [
                (
                    "sources".to_string(),
                    hcore::htvalue::Value::List(vec![call(
                        "exec",
                        vec![list(&["acme"])],
                        exec_named,
                    )]),
                ),
                (
                    "present".to_string(),
                    map(&[("env", map(&[("T", s("${token}"))]))]),
                ),
            ]
            .into_iter()
            .collect(),
            ..Default::default()
        };
        Self {
            engine: Arc::new(engine),
            fake,
            open,
            def: Arc::new(parse_declaration(&spec).expect("the declaration parses")),
            addr,
            consumer: crate::engine::cache_test_support::addr("u"),
            _dir: dir,
        }
    }

    /// One consumer's fetch, on a request of its own.
    fn fetch(&self) -> tokio::task::JoinHandle<anyhow::Result<Acquired>> {
        self.fetch_on(self.engine.new_state())
    }

    fn fetch_on(&self, rs: Arc<RequestState>) -> tokio::task::JoinHandle<anyhow::Result<Acquired>> {
        let (engine, addr, def, consumer) = (
            Arc::clone(&self.engine),
            self.addr.clone(),
            Arc::clone(&self.def),
            self.consumer.clone(),
        );
        tokio::spawn(async move {
            engine
                .acquire_declared(&rs, &addr, &def, &Chain::for_consumer(&consumer))
                .await
        })
    }

    async fn until_waiters(&self, n: usize) {
        // A sleep, not a yield. On a paused clock a yield never lets time
        // move, so a regression would loop here forever instead of failing.
        while self.engine.credential_waiters_for_test(&self.addr) < n {
            tokio::time::sleep(std::time::Duration::from_millis(1)).await;
        }
    }

    fn runs(&self) -> usize {
        self.fake.runs.load(Ordering::SeqCst)
    }

    fn open(&self) {
        self.open.send_replace(true);
    }
}

/// A flight that errors or panics fails each of its three waiters with that
/// typed error, from one run.
#[tokio::test(flavor = "multi_thread", worker_threads = 4)]
async fn a_flight_that_errors_or_panics_fails_every_waiter() {
    for then in [Then::Fail, Then::Panic] {
        let h = Harness::new(then, &[]);
        let waiters: Vec<_> = (0..3).map(|_| h.fetch()).collect();
        h.until_waiters(3).await;
        h.open();
        for w in waiters {
            let err = w
                .await
                .expect("the waiter's task")
                .expect_err("every waiter gets the flight's failure");
            match then {
                Then::Panic => {
                    let p = hcore::hmemoizer::find::<FlightPanicked>(&err)
                        .unwrap_or_else(|| panic!("a FlightPanicked, got: {err:#}"));
                    assert_eq!(p.message, "the fake source panicked");
                }
                _ => assert!(
                    hcore::hmemoizer::find::<FlightPanicked>(&err).is_none()
                        && hcore::hmemoizer::find::<FlightCancelled>(&err).is_none(),
                    "the source's own failure, got: {err:#}"
                ),
            }
        }
        assert_eq!(h.runs(), 1, "{then:?}: one run serves every waiter");
        assert_eq!(h.engine.credential_flights_for_test(), 0, "{then:?}");
    }
}

/// The flight map is empty after each of these exits of a command flight:
/// success, error, panic, a cancelled sole waiter, and heph's bound. This test
/// does not cover a refresh that detaches (`Busy`) or `InputsLapsed`.
#[tokio::test(flavor = "multi_thread", worker_threads = 4)]
async fn the_flight_map_is_empty_after_every_exit() {
    for then in [Then::Material, Then::Fail, Then::Panic] {
        let h = Harness::new(then, &[]);
        let w = h.fetch();
        h.until_waiters(1).await;
        assert_eq!(h.engine.credential_flights_for_test(), 1);
        h.open();
        let got = w.await.expect("the waiter's task");
        assert_eq!(got.is_ok(), matches!(then, Then::Material), "{then:?}");
        assert_eq!(h.engine.credential_flights_for_test(), 0, "{then:?}");
    }

    // A sole waiter cancelled: the entry goes with the leave, and the
    // flight's task ending later does not put it back.
    let h = Harness::new(Then::Material, &[]);
    let rs = h.engine.new_state();
    let w = h.fetch_on(Arc::clone(&rs));
    h.until_waiters(1).await;
    while h.runs() == 0 {
        tokio::task::yield_now().await;
    }
    rs.ctoken().cancel();
    let err = w
        .await
        .expect("the waiter's task")
        .expect_err("a cancelled waiter gets no material");
    assert!(
        hcore::hmemoizer::find::<hplugin::error::CancelledError>(&err).is_some(),
        "{err:#}"
    );
    assert_eq!(
        h.engine.credential_flights_for_test(),
        0,
        "after the cancel"
    );
    h.open();
    let again = h.fetch().await.expect("the next fetch's task");
    again.expect("the next fetch is a flight of its own");
    assert_eq!(
        h.engine.credential_flights_for_test(),
        0,
        "after the next fetch"
    );
}

/// heph bounds a component's acquire. So a source that never answers ends the
/// flight with `SourceTimedOut` instead of hanging every waiter. The test runs
/// on tokio's paused clock.
///
/// With no `timeout`, the bound is the exec default plus the grace. With
/// `timeout = "1s"`, it is one second plus the grace.
#[tokio::test(start_paused = true)]
async fn a_component_acquire_is_bounded_by_its_timeout() {
    let rows: [(&[(&str, hcore::htvalue::Value)], std::time::Duration); 2] = [
        (
            &[],
            hbuiltins::plugincredential::source::EXEC_DEFAULT_TIMEOUT,
        ),
        (&[("timeout", s("1s"))], std::time::Duration::from_secs(1)),
    ];
    for (named, timeout) in rows {
        let h = Harness::new(Then::Hang, named);
        let bound = timeout + SOURCE_BOUND_GRACE;
        let t0 = tokio::time::Instant::now();
        let err = h
            .fetch()
            .await
            .expect("the waiter's task")
            .expect_err("a source that never answers fails");
        let timed_out = hcore::hmemoizer::find::<SourceTimedOut>(&err)
            .unwrap_or_else(|| panic!("a SourceTimedOut, got: {err:#}"));
        assert_eq!(timed_out.after, bound);
        assert_eq!(timed_out.credential, h.addr);
        assert!(t0.elapsed() >= bound, "{:?} < {bound:?}", t0.elapsed());
        assert_eq!(h.engine.credential_flights_for_test(), 0);
    }
}

impl Harness {
    /// The cell a consumer's fetch publishes to.
    fn cell(&self) -> Arc<CredentialCell> {
        self.engine.credential_cache.cell(
            &self.addr.format(),
            Chain::for_consumer(&self.consumer).keys(),
        )
    }

    /// A resolution of this credential's only source, built by hand: `run`
    /// on `key`, with no nested credentials.
    fn resolution(&self, key: &str, run: SourceRun) -> Arc<Resolution> {
        Arc::new(Resolution {
            memory_only: false,
            derived_from: Vec::new().into(),
            def: Arc::clone(&self.def),
            index: 0,
            key: key.to_owned(),
            nested: Vec::new(),
            runners: Arc::default(),
            run,
        })
    }

    /// Material `res` produced, lapsed: what a target's hold refreshes.
    fn lapsed(&self, res: &Arc<Resolution>) -> Acquired {
        lapsed(res)
    }

    /// A target's hold of `held`, in the consumer's cell: what its timer
    /// and its helper socket refresh through (`run` says which waiter).
    fn live(
        &self,
        held: Acquired,
        run: crate::engine::live_credential::LiveRun,
    ) -> Arc<crate::engine::live_credential::LiveCredential> {
        crate::engine::live_credential::LiveCredential::new(
            &self.engine,
            &self.addr,
            &self.def,
            held,
            &Chain::for_consumer(&self.consumer),
            crate::engine::credential_refresh::Clock::new(self.engine.wall_clock.clone()),
            run,
        )
    }

    fn component(&self) -> SourceRun {
        SourceRun::Component {
            kind: Arc::clone(&self.fake) as _,
            config: serde_json::Value::Null,
            sign_in: None,
        }
    }

    /// `self.addr` as another credential's nested credential on `key`.
    fn nested(&self, key: &str, kept: Option<Arc<Resolution>>) -> NestedDecl {
        NestedDecl {
            addr: self.addr.clone(),
            under: Chain::for_consumer(&self.consumer),
            key: key.to_owned(),
            flight_key: key.to_owned(),
            index: 0,
            kept,
            def: Arc::clone(&self.def),
            deferred: BTreeMap::new(),
            memory_only: false,
        }
    }
}

/// Start a flight of `kind` on `key` in `cell` that never ends.
fn seed_pending(cell: &CredentialCell, key: &str, kind: FlightKind) {
    let _ = cell.flights.join_or_create(key, kind, |_| {
        futures::future::pending::<FlightOutcome>().boxed().shared()
    });
}

/// How long a call that must not wait is given before the test calls it a
/// wait. Real time: these tests run on the real clock.
const NO_WAIT: std::time::Duration = std::time::Duration::from_secs(10);

/// A refresh joins the command flight that already runs on its key, instead of
/// starting a second run. It waits however long the command takes. On the
/// paused clock, the fake's hour passes as soon as everything is idle.
///
/// The timer of a target's hold refreshes the same lapsed material through
/// `LiveCredential`. It is a top-level waiter, and `Engine::lapse_lock_wait`
/// bounds it only while a flight waits on another process. So it joins the
/// same flight with no permit, waits past that bound, and adopts the material.
#[tokio::test(start_paused = true)]
async fn refresh_waits_past_20s_for_an_in_process_command() {
    let h = Harness::new(Then::Slow, &[("timeout", s("2h"))]);
    // None free: a refresh that took one, rather than joining, would hang.
    let permits = h.engine.set_refresh_permits_for_test(0);
    h.open();
    let first = h.fetch();
    while h.runs() == 0 {
        tokio::time::sleep(std::time::Duration::from_millis(1)).await;
    }
    let rs = h.engine.new_state();
    let res = Arc::new(
        h.engine
            .walk_and_resolve(&rs, &h.addr, &h.def, &Chain::for_consumer(&h.consumer))
            .await
            .expect("the walk resolves the source"),
    );
    let live = h.live(
        h.lapsed(&res),
        crate::engine::live_credential::LiveRun::detached(),
    );
    let held = tokio::spawn(async move { live.refresh().await });
    h.until_waiters(2).await;
    assert_eq!(permits.available_permits(), 0);
    let t0 = tokio::time::Instant::now();
    let got = h
        .engine
        .refresh_from(
            &h.addr,
            &h.cell(),
            &res,
            &hcore::hasync::StdCancellationToken::new(),
            RefreshScrub::LogsOnly,
            PermitClass::Exempt,
            WaitBound::None,
            StoreHit::Usable,
        )
        .await
        .expect("the refresh gets the running command's material");
    assert!(
        t0.elapsed() >= std::time::Duration::from_secs(20),
        "{:?}",
        t0.elapsed()
    );
    assert_eq!(
        got.material.fields.get("token").map(String::as_str),
        Some("v")
    );
    first
        .await
        .expect("the first fetch's task")
        .expect("the first fetch gets the same material");
    let outcome = held.await.expect("the hold's refresh task");
    assert!(
        matches!(
            outcome,
            crate::engine::live_credential::Outcome::Refreshed { .. }
        ),
        "{outcome:?}"
    );
    assert_eq!(h.runs(), 1, "both refreshes joined the running command");
    assert_eq!(h.engine.credential_flights_for_test(), 0);
}

/// Some sources cannot run again in place: an exec under a runner, a
/// delegation, a producer. A refresh of one is `RefreshCannot` before it waits
/// on anything, even while a flight runs on its own key. It runs nothing.
#[tokio::test(flavor = "multi_thread", worker_threads = 4)]
async fn refresh_of_a_target_or_runner_source_is_cannot_before_any_wait() {
    let runner = Harness::new(Then::Material, &[("runner", s("//r:r"))]);
    let plain = Harness::new(Then::Material, &[]);
    let rows = [
        ("runner", &runner, runner.component()),
        (
            "delegated",
            &plain,
            SourceRun::Delegated {
                memory_only: false,
                target: crate::engine::cache_test_support::addr("d"),
                chain: Chain::root(),
                delegate: "d".to_owned(),
            },
        ),
    ];
    for (row, h, run) in rows {
        let cell = h.cell();
        seed_pending(&cell, "k", FlightKind::Command);
        let res = h.resolution("k", run);
        let token = hcore::hasync::StdCancellationToken::new();
        let err = tokio::time::timeout(
            NO_WAIT,
            h.engine.refresh_from(
                &h.addr,
                &cell,
                &res,
                &token,
                RefreshScrub::LogsOnly,
                PermitClass::Exempt,
                WaitBound::None,
                StoreHit::Usable,
            ),
        )
        .await
        .unwrap_or_else(|_| panic!("{row}: the refresh waited on the flight"))
        .expect_err("a refresh that cannot run in place fails");
        let cannot = hcore::hmemoizer::find::<RefreshCannot>(&err)
            .unwrap_or_else(|| panic!("{row}: a RefreshCannot, got: {err:#}"));
        assert_eq!(cannot.why, CannotRefresh::TargetSource, "{row}");
        assert_eq!(cannot.credential, h.addr, "{row}");
        assert_eq!(h.runs(), 0, "{row}: nothing ran");
    }
}

/// `refresh_nested` with nothing usable, nothing stored and nothing kept is
/// `RefreshCannot { NotHeld }` at once. It never joins a producer flight on the
/// key, because that runs on its owner's request state. It does join a command
/// flight on the key: the flight's material is the answer, and nothing else
/// runs.
#[tokio::test(flavor = "multi_thread", worker_threads = 4)]
async fn a_nested_refresh_joins_only_a_command_flight() {
    let token = hcore::hasync::StdCancellationToken::new();

    for seeded in [None, Some(FlightKind::Producer)] {
        let h = Harness::new(Then::Material, &[]);
        if let Some(kind) = seeded {
            seed_pending(&h.cell(), "k", kind);
        }
        let err = tokio::time::timeout(
            NO_WAIT,
            h.engine.refresh_nested(
                &h.nested("k", None),
                &token,
                RefreshScrub::LogsOnly,
                PermitClass::Exempt,
                WaitBound::None,
            ),
        )
        .await
        .unwrap_or_else(|_| panic!("{seeded:?}: the nested refresh waited"))
        .expect_err("nothing held answers it");
        let cannot = hcore::hmemoizer::find::<RefreshCannot>(&err)
            .unwrap_or_else(|| panic!("{seeded:?}: a RefreshCannot, got: {err:#}"));
        assert_eq!(cannot.why, CannotRefresh::NotHeld, "{seeded:?}");
        assert_eq!(h.runs(), 0, "{seeded:?}");
    }

    // A command flight that runs on the key is joined.
    let h = Harness::new(Then::Material, &[]);
    let joined = Acquired {
        memory_only: false,
        derived_from: Vec::new().into(),
        material: fake_material(),
        source: "exec(acme)".to_owned(),
        source_index: 0,
        acquired_at: SystemTime::now(),
        key: "k".to_owned(),
        flight_key: "k".to_owned(),
        from_disk: false,
        env_derived: false,
        kept: None,
    };
    let _ = h
        .cell()
        .flights
        .join_or_create("k", FlightKind::Command, |_| {
            futures::future::ready(Ok(joined)).boxed().shared()
        });
    let got = tokio::time::timeout(
        NO_WAIT,
        h.engine.refresh_nested(
            &h.nested("k", None),
            &token,
            RefreshScrub::LogsOnly,
            PermitClass::Exempt,
            WaitBound::None,
        ),
    )
    .await
    .expect("a settled flight answers at once")
    .expect("the command flight's material");
    assert_eq!(got.key, "k");
    assert_eq!(h.runs(), 0, "joined, not run");

    // No flight, but a kept resolution: it is refreshed from that, in one run.
    let h = Harness::new(Then::Material, &[]);
    h.open();
    let res = h.resolution("k2", h.component());
    let got = tokio::time::timeout(
        NO_WAIT,
        h.engine.refresh_nested(
            &h.nested("k2", Some(res)),
            &token,
            RefreshScrub::LogsOnly,
            PermitClass::Exempt,
            WaitBound::None,
        ),
    )
    .await
    .expect("the refresh ends")
    .expect("refreshed from the kept resolution");
    assert_eq!(got.key, "k2");
    assert_eq!(h.runs(), 1);
}

/// `refresh_nested` serves a usable store entry under the nested key, unless
/// the nested credential is memory-only. An entry written before `persist =
/// False` was declared is not its material, so it is refreshed from its kept
/// resolution instead.
#[tokio::test(flavor = "multi_thread", worker_threads = 4)]
async fn a_memory_only_nested_refresh_reads_no_store_entry() {
    let token = hcore::hasync::StdCancellationToken::new();
    let in_an_hour = SystemTime::now()
        .duration_since(SystemTime::UNIX_EPOCH)
        .expect("after the epoch")
        .as_secs()
        + 3600;
    for memory_only in [false, true] {
        let h = Harness::new(Then::Material, &[]);
        h.open();
        let persisted = h
            .engine
            .credential_store()
            .put(
                "k2",
                &h.addr.format(),
                "exec",
                &[],
                &Material {
                    expires_at: Some(in_an_hour),
                    ..fake_material()
                },
                SystemTime::now(),
            )
            .expect("seed the entry");
        assert!(persisted);
        let mut res = Arc::into_inner(h.resolution("k2", h.component())).expect("sole owner");
        res.memory_only = memory_only;
        let nested = NestedDecl {
            memory_only,
            ..h.nested("k2", Some(Arc::new(res)))
        };
        let got = tokio::time::timeout(
            NO_WAIT,
            h.engine.refresh_nested(
                &nested,
                &token,
                RefreshScrub::LogsOnly,
                PermitClass::Exempt,
                WaitBound::None,
            ),
        )
        .await
        .expect("the refresh ends")
        .expect("material");
        assert_eq!(got.from_disk, !memory_only, "memory_only = {memory_only}");
        assert_eq!(
            h.runs(),
            usize::from(memory_only),
            "memory_only = {memory_only}"
        );
    }
}

/// A flight that its last waiter killed before its task first ran runs no
/// command and publishes nothing. Its waiters see `FlightCancelled`.
#[tokio::test(flavor = "multi_thread", worker_threads = 4)]
async fn a_flight_killed_before_it_starts_runs_no_command() {
    let h = Harness::new(Then::Material, &[]);
    h.open();
    let cell = h.cell();
    let seed = Seed {
        id: u64::MAX,
        token: hcore::hasync::StdCancellationToken::new(),
        phase: Arc::default(),
    };
    seed.token.cancel();
    let flight = CommandFlight {
        fe: FlightEngine::of(&h.engine),
        cell: Arc::clone(&cell),
        addr: h.addr.clone(),
        res: h.resolution("k", h.component()),
        nested: Vec::new(),
        answers: Arc::default(),
        origin: Origin::Fetch,
        permit: parking_lot::Mutex::new(None),
        want: StoreHit::Usable,
        seed,
    };
    let err = tokio::time::timeout(NO_WAIT, flight.run())
        .await
        .expect("a killed flight ends")
        .expect_err("a killed flight has no material");
    assert!(
        hcore::hmemoizer::find::<FlightCancelled>(&err).is_some(),
        "{err:#}"
    );
    assert_eq!(h.runs(), 0, "no command ran");
    assert!(
        cell.usable(SystemTime::now()).is_none(),
        "nothing published"
    );
}

/// A refresh scrubs, for the consumer, the nested credential that it refreshes
/// in place, as a first fetch does through `chain.consumer`. Without this, a
/// source command that echoes the nested credential's new token on stderr puts
/// it in the consumer's failure.
#[tokio::test(flavor = "multi_thread", worker_threads = 4)]
async fn a_nested_credential_refreshed_in_place_is_scrubbed_for_the_consumer() {
    let h = Harness::new(Then::Secret, &[]);
    h.open();
    let rs = h.engine.new_state();
    let chain = Chain::for_consumer(&h.consumer);
    let parent_addr = crate::engine::cache_test_support::addr("parent");
    let parent_cell = h
        .engine
        .credential_cache
        .cell(&parent_addr.format(), chain.keys());
    // The parent's source needs `h.addr`, which it refreshes from its kept
    // resolution: no cell and no store holds it, and no flight fetches it.
    let parent = Arc::new(Resolution {
        memory_only: false,
        derived_from: Vec::new().into(),
        def: Arc::clone(&h.def),
        index: 0,
        key: "p".to_owned(),
        nested: vec![h.nested("n", Some(h.resolution("n", h.component())))],
        runners: Arc::default(),
        run: h.component(),
    });
    tokio::time::timeout(
        NO_WAIT,
        h.engine.refresh_from(
            &parent_addr,
            &parent_cell,
            &parent,
            rs.ctoken(),
            RefreshScrub::Consumer(&rs, &chain),
            PermitClass::Exempt,
            WaitBound::None,
            StoreHit::Usable,
        ),
    )
    .await
    .expect("the refresh ends")
    .expect("the parent refreshed");
    assert_eq!(h.runs(), 2, "the nested credential, then the parent");
    // `refresh_from` scrubs what it refreshed for the parent's source, and
    // leaves what it returns to its caller: only the nested scrub is here.
    let failure = format!("the command said: {SECRET}");
    let scrubbed = rs.scrub_for(&[&h.consumer]).apply(&failure).into_owned();
    assert!(
        !scrubbed.contains(SECRET),
        "the nested credential's new token reached the consumer's failure: {scrubbed}"
    );
}

/// A source whose command asks, through its helper socket, for a refresh of
/// `nested` (a [`Then::Hang`] fake). It exits 1 once that refresh's own command
/// has started, so the refresh never answers it. Its later runs answer with
/// material.
struct AsksThenFails {
    engine: std::sync::Weak<Engine>,
    /// The flight's own answers, where its helper socket's refreshes are
    /// recorded.
    answers: Arc<crate::engine::credential_flight::NestedAnswers>,
    nested: NestedDecl,
    nested_fake: Arc<Fake>,
    runs: AtomicUsize,
    /// Exit 1 once the refresh has answered without material, not once its
    /// command started.
    until_answered: bool,
}

#[async_trait::async_trait]
impl CredentialSource for AsksThenFails {
    fn name(&self) -> &str {
        "exec"
    }
    async fn yields(
        &self,
        _config: &serde_json::Value,
        _kinds: &[hplugin::credential::source::MaterialKindDecl],
    ) -> anyhow::Result<Yield> {
        Ok(Yield::Deferred)
    }
    async fn probe(
        &self,
        _ctx: &dyn SourceContext,
        _config: &serde_json::Value,
    ) -> anyhow::Result<ProbeOutcome> {
        Ok(ProbeOutcome::Applies)
    }
    async fn acquire(
        &self,
        _ctx: &dyn SourceContext,
        _config: &serde_json::Value,
    ) -> anyhow::Result<SourceAcquired> {
        if self.runs.fetch_add(1, Ordering::SeqCst) > 0 {
            return Ok(SourceAcquired::Material(fake_material()));
        }
        // This is what the helper socket does for the command's request. The
        // flight's slot holds the nested credential's LiveCredential, whose
        // material lapsed, and records the answer on the flight.
        let engine = self.engine.upgrade().context("the engine is gone")?;
        let lapsed = Acquired {
            memory_only: false,
            derived_from: Vec::new().into(),
            material: Material {
                expires_at: Some(1),
                ..fake_material()
            },
            source: "exec".to_owned(),
            source_index: self.nested.index,
            acquired_at: SystemTime::UNIX_EPOCH,
            key: self.nested.key.clone(),
            flight_key: self.nested.key.clone(),
            from_disk: false,
            env_derived: false,
            kept: self.nested.kept.clone(),
        };
        let live = crate::engine::live_credential::LiveCredential::new(
            &engine,
            &self.nested.addr,
            &self.nested.def,
            lapsed,
            &self.nested.under,
            crate::engine::credential_refresh::Clock::new(engine.wall_clock.clone()),
            crate::engine::live_credential::LiveRun::detached(),
        );
        let ask = self.answers.begin(self.nested.addr.clone());
        let refresh = async move {
            let material = live.current().await;
            ask.answer(&material);
            material
        };
        if self.until_answered {
            anyhow::ensure!(refresh.await.is_err(), "the nested refresh answered");
            anyhow::bail!("the source's command exited 1");
        }
        tokio::select! {
            _ = refresh => anyhow::bail!("the nested refresh answered"),
            () = async {
                while self.nested_fake.runs.load(Ordering::SeqCst) == 0 {
                    tokio::task::yield_now().await;
                }
            } => {}
        }
        // The command exits, which closes its socket while the refresh waits.
        anyhow::bail!("the source's command exited 1")
    }
}

/// A source fails while a nested refresh that its command asked for is still
/// pending: the command never received its answer. The failure is
/// `NestedNotMaterial`, which names that credential as `Pending`. It is never
/// remembered, so the next refresh runs the source again.
#[tokio::test(flavor = "multi_thread", worker_threads = 4)]
async fn a_source_failing_on_a_pending_nested_refresh_is_nested_not_material() {
    let h = Harness::new(Then::Hang, &[]);
    let answers = Arc::new(crate::engine::credential_flight::NestedAnswers::default());
    let source = Arc::new(AsksThenFails {
        engine: Arc::downgrade(&h.engine),
        answers: Arc::clone(&answers),
        nested: h.nested("n", Some(h.resolution("n", h.component()))),
        nested_fake: Arc::clone(&h.fake),
        runs: AtomicUsize::new(0),
        until_answered: false,
    });
    let chain = Chain::for_consumer(&h.consumer);
    let parent_addr = crate::engine::cache_test_support::addr("parent");
    let parent_cell = h
        .engine
        .credential_cache
        .cell(&parent_addr.format(), chain.keys());
    let parent = Arc::new(Resolution {
        memory_only: false,
        derived_from: Vec::new().into(),
        def: Arc::clone(&h.def),
        index: 0,
        key: "p".to_owned(),
        nested: Vec::new(),
        runners: Arc::default(),
        run: SourceRun::Component {
            kind: Arc::clone(&source) as _,
            config: serde_json::Value::Null,
            sign_in: None,
        },
    });
    // The parent's command flight as `command_flight` builds it, except that
    // the test supplies its answers.
    let flight = CommandFlight {
        fe: FlightEngine::of(&h.engine),
        cell: Arc::clone(&parent_cell),
        addr: parent_addr.clone(),
        res: Arc::clone(&parent),
        nested: Vec::new(),
        answers,
        origin: Origin::Refresh,
        permit: parking_lot::Mutex::new(None),
        want: StoreHit::Usable,
        seed: Seed {
            id: u64::MAX,
            token: hcore::hasync::StdCancellationToken::new(),
            phase: Arc::default(),
        },
    };
    let err = tokio::time::timeout(NO_WAIT, flight.run())
        .await
        .expect("the flight ends")
        .expect_err("the source failed");
    let unmet = hcore::hmemoizer::find::<crate::engine::credential_flight::NestedNotMaterial>(&err)
        .unwrap_or_else(|| panic!("a NestedNotMaterial, got: {err:#}"));
    assert_eq!(unmet.credential, h.addr);
    assert_eq!(
        unmet.answer,
        crate::engine::credential_flight::NestedAnswer::Pending
    );
    assert_eq!(h.runs(), 1, "the nested refresh's command had started");
    assert!(
        parent_cell.usable(SystemTime::now()).is_none(),
        "nothing published"
    );

    // Not remembered: a later refresh runs the source again.
    let token = hcore::hasync::StdCancellationToken::new();
    let got = tokio::time::timeout(
        NO_WAIT,
        h.engine.refresh_from(
            &parent_addr,
            &parent_cell,
            &parent,
            &token,
            RefreshScrub::LogsOnly,
            PermitClass::Exempt,
            WaitBound::None,
            StoreHit::Usable,
        ),
    )
    .await
    .expect("the refresh ends")
    .expect("the source's second run answers");
    assert_eq!(got.key, "p");
    assert_eq!(
        source.runs.load(Ordering::SeqCst),
        2,
        "the source ran again"
    );
}

/// Two `exec` sources over one component. The first probe of the first source
/// answers with an error once the test's gate opens, as if its command was
/// killed because the request stopped. Every later probe applies. The material
/// names the source that it came from.
struct Pick {
    first: serde_json::Value,
    gate: tokio::sync::watch::Receiver<bool>,
    first_probes: AtomicUsize,
    second_probes: AtomicUsize,
}

#[async_trait::async_trait]
impl CredentialSource for Pick {
    fn name(&self) -> &str {
        "exec"
    }
    async fn yields(
        &self,
        _config: &serde_json::Value,
        _kinds: &[hplugin::credential::source::MaterialKindDecl],
    ) -> anyhow::Result<Yield> {
        Ok(Yield::Deferred)
    }
    async fn probe(
        &self,
        _ctx: &dyn SourceContext,
        config: &serde_json::Value,
    ) -> anyhow::Result<ProbeOutcome> {
        if *config != self.first {
            self.second_probes.fetch_add(1, Ordering::SeqCst);
            return Ok(ProbeOutcome::Applies);
        }
        if self.first_probes.fetch_add(1, Ordering::SeqCst) == 0 {
            let mut gate = self.gate.clone();
            let _ = gate.wait_for(|open| *open).await;
            anyhow::bail!("the probe's command was killed");
        }
        Ok(ProbeOutcome::Applies)
    }
    async fn acquire(
        &self,
        _ctx: &dyn SourceContext,
        config: &serde_json::Value,
    ) -> anyhow::Result<SourceAcquired> {
        let who = if *config == self.first {
            "first"
        } else {
            "second"
        };
        Ok(SourceAcquired::Material(Material {
            fields: [("token".to_owned(), who.to_owned())].into(),
            ..fake_material()
        }))
    }
}

/// A request stopped while source 0's probe is pending fails as a stop. Its
/// walk does not continue to source 1: source 1 is never probed, the cell holds
/// nothing of it, and the next request gets source 0's identity.
#[tokio::test(flavor = "multi_thread", worker_threads = 4)]
async fn a_stop_during_the_walk_is_not_a_skip_to_the_next_source() {
    let dir = hcore::fsutil::tempdir().expect("tempdir");
    let mut engine = Engine::new(crate::engine::Config::for_tests(dir.path())).expect("engine");
    let addr = crate::engine::cache_test_support::addr("c");
    let spec = hplugin::provider::TargetSpec {
        addr: addr.clone(),
        driver: DRIVER_NAME.to_string(),
        config: [
            (
                "sources".to_string(),
                hcore::htvalue::Value::List(vec![
                    call("exec", vec![list(&["first"])], &[]),
                    call("exec", vec![list(&["second"])], &[]),
                ]),
            ),
            (
                "present".to_string(),
                map(&[("env", map(&[("T", s("${token}"))]))]),
            ),
        ]
        .into_iter()
        .collect(),
        ..Default::default()
    };
    let def = Arc::new(parse_declaration(&spec).expect("the declaration parses"));
    let (open, gate) = tokio::sync::watch::channel(false);
    let pick = Arc::new(Pick {
        first: def.sources[0].config().expect("the first source's config"),
        gate,
        first_probes: AtomicUsize::new(0),
        second_probes: AtomicUsize::new(0),
    });
    engine
        .credential_sources
        .insert("auth.exec".to_string(), Arc::clone(&pick) as _);
    let engine = Arc::new(engine);
    let consumer = crate::engine::cache_test_support::addr("u");
    let chain = Chain::for_consumer(&consumer);

    let r1 = engine.new_state();
    let fetch = tokio::spawn({
        let (engine, r1, addr, def, chain) = (
            Arc::clone(&engine),
            Arc::clone(&r1),
            addr.clone(),
            Arc::clone(&def),
            chain.clone(),
        );
        async move { engine.acquire_declared(&r1, &addr, &def, &chain).await }
    });
    while pick.first_probes.load(Ordering::SeqCst) == 0 {
        tokio::task::yield_now().await;
    }
    r1.ctoken().cancel();
    open.send_replace(true);
    let err = tokio::time::timeout(NO_WAIT, fetch)
        .await
        .expect("the stopped fetch ends")
        .expect("the fetch task")
        .expect_err("a stopped request has no material");
    assert!(hplugin::error::is_cancelled(&err), "a stop, got: {err:#}");
    assert_eq!(
        pick.second_probes.load(Ordering::SeqCst),
        0,
        "the walk fell through to the second source"
    );
    let cell = engine.credential_cache.cell(&addr.format(), chain.keys());
    assert!(
        cell.usable(SystemTime::now()).is_none(),
        "nothing published"
    );

    let next = engine.new_state();
    let got = tokio::time::timeout(NO_WAIT, engine.acquire_declared(&next, &addr, &def, &chain))
        .await
        .expect("the second fetch ends")
        .expect("the second fetch gets material");
    assert_eq!(got.source_index, 0, "the first source's identity");
}

/// A runtime that shuts down can drop a flight's task before its first poll,
/// and then the task never built its `RemoveOnExit`. Its waiters still get
/// `FlightCancelled` and its entry is removed. Otherwise every later waiter
/// would join a dead flight.
#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn a_flight_task_dropped_before_it_ran_leaves_no_entry() {
    let h = Harness::new(Then::Material, &[]);
    let cell = h.cell();
    // A runtime that has shut down: what it is handed is dropped unpolled.
    let dead = std::thread::spawn(|| {
        let rt = tokio::runtime::Builder::new_current_thread()
            .build()
            .expect("a runtime");
        rt.handle().clone()
    })
    .join()
    .expect("the runtime's thread");
    let (_, _, done) = cell
        .flights
        .join_or_create("k", FlightKind::Command, |seed| {
            let handle = dead.spawn(std::future::pending::<FlightOutcome>());
            flight_future(handle, Arc::clone(&cell), "k".to_owned(), seed.id)
        });
    assert_eq!(cell.flights.len(), 1);
    let err = tokio::time::timeout(NO_WAIT, done)
        .await
        .expect("a dropped task's flight ends")
        .expect_err("a dropped task has no material");
    assert!(
        hcore::hmemoizer::find::<FlightCancelled>(&err).is_some(),
        "{err:#}"
    );
    assert_eq!(cell.flights.len(), 0, "the dead flight's entry is gone");
}

/// The memory of failures keeps only the source's own failure, from a command
/// that a refresh started. These are not marked to be remembered: a first
/// fetch's failure, a `RunnerNotResolved`, and a refresh flight stopped by its
/// own token, which is how a waiter of another request sees a cancel. The
/// marker belongs to one credential, not to another. A refresh's remembered
/// failure is the next refresh's answer from the real flight, with no second
/// run.
///
/// Three failures have no case here, because they cannot be remembered:
/// - A `CycleError`. The walk that resolves the source finds a cycle. A command
///   flight reaches no engine edge, so it cannot return one.
/// - An approval refusal. Approval gates a producer target, which runs in a
///   producer flight, and only `CommandFlight::run` calls
///   `remember_flight_failure`.
///   `credential::a_producer_failure_reaches_both_requests_and_is_not_kept`
///   asserts on the real path that a producer's failure is not kept.
/// - Another request's cancel. The flight's token is cancelled only when its
///   last waiter leaves, so the remaining waiters see the source's own outcome.
///   The case of a stopped flight is below.
#[tokio::test(flavor = "multi_thread", worker_threads = 4)]
async fn a_flight_failure_is_remembered_only_from_a_refresh_command() {
    // A refresh-started command's own failure: remembered, for this
    // credential only.
    let h = Harness::new(Then::Fail, &[]);
    h.open();
    let res = h.resolution("k", h.component());
    let token = hcore::hasync::StdCancellationToken::new();
    let err = tokio::time::timeout(
        NO_WAIT,
        h.engine.refresh_from(
            &h.addr,
            &h.cell(),
            &res,
            &token,
            RefreshScrub::LogsOnly,
            PermitClass::Exempt,
            WaitBound::None,
            StoreHit::Usable,
        ),
    )
    .await
    .expect("the refresh ends")
    .expect_err("the source failed");
    assert!(remembered_failure(&err, &h.addr), "refresh: {err:#}");
    assert!(
        !remembered_failure(&err, &h.consumer),
        "another credential's: {err:#}"
    );
    assert_eq!(h.runs(), 1);
    // The next refresh finds no flight and the store unchanged. Its answer is
    // the failure that the real flight recorded before it left the map, read
    // under the lock. The source does not run again.
    let again = tokio::time::timeout(
        NO_WAIT,
        h.engine.refresh_from(
            &h.addr,
            &h.cell(),
            &res,
            &token,
            RefreshScrub::LogsOnly,
            PermitClass::Exempt,
            WaitBound::None,
            StoreHit::Usable,
        ),
    )
    .await
    .expect("the second refresh ends")
    .expect_err("the remembered failure");
    assert_eq!(h.runs(), 1, "the second refresh ran the source again");
    assert!(remembered_failure(&again, &h.addr), "again: {again:#}");
    assert!(
        hcore::hmemoizer::find::<AcquireFailed>(&again).is_some_and(|f| f.addr == h.addr),
        "again: {again:#}"
    );

    // A first fetch's failure: not remembered.
    let h = Harness::new(Then::Fail, &[]);
    h.open();
    let err = h
        .fetch()
        .await
        .expect("the fetch's task")
        .expect_err("the source failed");
    assert!(!remembered_failure(&err, &h.addr), "first fetch: {err:#}");

    // A runner the walk did not prepare, in a refresh: not remembered.
    let h = Harness::new(Then::NoRunner, &[]);
    h.open();
    let res = h.resolution("k", h.component());
    let err = tokio::time::timeout(
        NO_WAIT,
        h.engine.refresh_from(
            &h.addr,
            &h.cell(),
            &res,
            &token,
            RefreshScrub::LogsOnly,
            PermitClass::Exempt,
            WaitBound::None,
            StoreHit::Usable,
        ),
    )
    .await
    .expect("the refresh ends")
    .expect_err("the source failed");
    assert!(
        hcore::hmemoizer::find::<RunnerNotResolved>(&err).is_some(),
        "{err:#}"
    );
    assert!(!remembered_failure(&err, &h.addr), "runner: {err:#}");

    // A refresh flight stopped by its own token, which is what every other
    // waiter sees of one request's cancel: not remembered. The fake ignores
    // the token. It fails once the gate opens, after the stop, as a command
    // killed by the stop would.
    let h = Harness::new(Then::Fail, &[]);
    let flight_token = hcore::hasync::StdCancellationToken::new();
    let flight = CommandFlight {
        fe: FlightEngine::of(&h.engine),
        cell: h.cell(),
        addr: h.addr.clone(),
        res: h.resolution("k", h.component()),
        nested: Vec::new(),
        answers: Arc::default(),
        origin: Origin::Refresh,
        permit: parking_lot::Mutex::new(None),
        want: StoreHit::Usable,
        seed: Seed {
            id: u64::MAX,
            token: flight_token.clone(),
            phase: Arc::default(),
        },
    };
    let run = tokio::spawn(flight.run());
    while h.runs() == 0 {
        tokio::task::yield_now().await;
    }
    flight_token.cancel();
    h.open();
    let err = tokio::time::timeout(NO_WAIT, run)
        .await
        .expect("the stopped flight ends")
        .expect("the flight's task")
        .expect_err("the flight was stopped");
    assert!(!remembered_failure(&err, &h.addr), "cancel: {err:#}");

    // The same through a target's hold (`LiveCredential`, the cell's memory).
    // A first fetch's failure is not remembered, so the hold's refresh runs
    // the source. That refresh's own failure is remembered, so the next
    // refresh runs nothing until the store changes.
    use crate::engine::live_credential::{FailReason, LiveRun, Outcome};
    let h = Harness::new(Then::Fail, &[]);
    h.engine.set_refresh_permits_for_test(1);
    h.open();
    h.fetch()
        .await
        .expect("the fetch's task")
        .expect_err("the source failed");
    let rs = h.engine.new_state();
    let res = Arc::new(
        h.engine
            .walk_and_resolve(&rs, &h.addr, &h.def, &Chain::for_consumer(&h.consumer))
            .await
            .expect("the walk resolves the source"),
    );
    let live = h.live(h.lapsed(&res), LiveRun::detached());
    let first = tokio::time::timeout(NO_WAIT, live.refresh())
        .await
        .expect("the refresh ends");
    assert!(
        matches!(&first, Outcome::Failed { reason, .. } if *reason != FailReason::StoreStampUnchanged),
        "{first:?}"
    );
    assert_eq!(h.runs(), 2, "the first fetch's failure was not remembered");
    let again = tokio::time::timeout(NO_WAIT, live.refresh())
        .await
        .expect("the refresh ends");
    assert!(
        matches!(
            &again,
            Outcome::Failed {
                reason: FailReason::StoreStampUnchanged,
                ..
            }
        ),
        "{again:?}"
    );
    assert_eq!(h.runs(), 2, "the refresh's own failure was remembered");
}

/// The command of credential C asks its helper to refresh credential N while
/// another holder has N's lock. The helper answers busy after
/// `Engine::lapse_lock_wait`, and the command exits 1. The flight, which a
/// refresh of C started, ends with `NestedNotMaterial { N, Busy }`, and nothing
/// is remembered. Once the lock is free, the next refresh runs C's command
/// again and gets material. The fake replaces the command's
/// `heph __auth-helper` call and goes through the same `HelperHost::refresh`.
#[tokio::test(flavor = "multi_thread", worker_threads = 4)]
async fn a_nested_answer_that_is_not_material_is_not_remembered() {
    let h = Harness::new(Then::Material, &[]);
    h.open();
    h.engine
        .set_lapse_lock_wait_for_test(std::time::Duration::from_millis(500));
    let answers = Arc::new(crate::engine::credential_flight::NestedAnswers::default());
    let source = Arc::new(AsksThenFails {
        engine: Arc::downgrade(&h.engine),
        answers: Arc::clone(&answers),
        nested: h.nested("n", Some(h.resolution("n", h.component()))),
        nested_fake: Arc::clone(&h.fake),
        runs: AtomicUsize::new(0),
        until_answered: true,
    });
    let chain = Chain::for_consumer(&h.consumer);
    let parent_addr = crate::engine::cache_test_support::addr("parent");
    let parent_cell = h
        .engine
        .credential_cache
        .cell(&parent_addr.format(), chain.keys());
    let parent = Arc::new(Resolution {
        memory_only: false,
        derived_from: Vec::new().into(),
        def: Arc::clone(&h.def),
        index: 0,
        key: "p".to_owned(),
        nested: Vec::new(),
        runners: Arc::default(),
        run: SourceRun::Component {
            kind: Arc::clone(&source) as _,
            config: serde_json::Value::Null,
            sign_in: None,
        },
    });
    // Another holder of N's lock: a sign-in in another terminal.
    let held = h
        .engine
        .credential_lock
        .write("n")
        .await
        .expect("the test takes N's lock");
    let flight = CommandFlight {
        fe: FlightEngine::of(&h.engine),
        cell: Arc::clone(&parent_cell),
        addr: parent_addr.clone(),
        res: Arc::clone(&parent),
        nested: Vec::new(),
        answers,
        origin: Origin::Refresh,
        permit: parking_lot::Mutex::new(None),
        want: StoreHit::Usable,
        seed: Seed {
            id: u64::MAX,
            token: hcore::hasync::StdCancellationToken::new(),
            phase: Arc::default(),
        },
    };
    let err = tokio::time::timeout(NO_WAIT, flight.run())
        .await
        .expect("the flight ends")
        .expect_err("the source failed");
    let unmet = hcore::hmemoizer::find::<crate::engine::credential_flight::NestedNotMaterial>(&err)
        .unwrap_or_else(|| panic!("a NestedNotMaterial, got: {err:#}"));
    assert_eq!(unmet.credential, h.addr);
    assert_eq!(
        unmet.answer,
        crate::engine::credential_flight::NestedAnswer::Busy
    );
    assert!(
        !remembered_failure(&err, &parent_addr),
        "not remembered: {err:#}"
    );
    assert_eq!(h.runs(), 0, "N's command never ran under the held lock");

    drop(held);
    let token = hcore::hasync::StdCancellationToken::new();
    let got = tokio::time::timeout(
        NO_WAIT,
        h.engine.refresh_from(
            &parent_addr,
            &parent_cell,
            &parent,
            &token,
            RefreshScrub::LogsOnly,
            PermitClass::Exempt,
            WaitBound::None,
            StoreHit::Usable,
        ),
    )
    .await
    .expect("the refresh ends")
    .expect("C's command runs again and answers");
    assert_eq!(got.key, "p");
    assert_eq!(
        source.runs.load(Ordering::SeqCst),
        2,
        "C's command ran again"
    );
    // N's detached flight takes the freed lock and ends.
    tokio::time::timeout(NO_WAIT, async {
        while h.engine.credential_flights_for_test() > 0 {
            tokio::task::yield_now().await;
        }
    })
    .await
    .expect("N's detached flight ends");
}

/// Material `res` produced, lapsed: what a hold of it refreshes.
fn lapsed(res: &Arc<Resolution>) -> Acquired {
    Acquired {
        memory_only: false,
        derived_from: Vec::new().into(),
        material: Material {
            expires_at: Some(1),
            ..fake_material()
        },
        source: "exec".to_owned(),
        source_index: 0,
        acquired_at: SystemTime::UNIX_EPOCH,
        key: res.key.clone(),
        flight_key: res.key.clone(),
        from_disk: false,
        env_derived: false,
        kept: Some(Arc::clone(res)),
    }
}

/// A credential command that presents N and, once its gate opens, asks its
/// helper for fresh material of N. The fake does what the helper socket would:
/// it holds N's lapsed material in the slot that its command flight handed it
/// (`LiveRun::nested`). It answers with material once N's refresh did.
struct RefreshesNested {
    engine: std::sync::Weak<Engine>,
    n: NestedDecl,
    gate: tokio::sync::watch::Receiver<bool>,
    started: AtomicUsize,
}

#[async_trait::async_trait]
impl CredentialSource for RefreshesNested {
    fn name(&self) -> &str {
        "exec"
    }
    async fn yields(
        &self,
        _config: &serde_json::Value,
        _kinds: &[hplugin::credential::source::MaterialKindDecl],
    ) -> anyhow::Result<Yield> {
        Ok(Yield::Deferred)
    }
    async fn probe(
        &self,
        _ctx: &dyn SourceContext,
        _config: &serde_json::Value,
    ) -> anyhow::Result<ProbeOutcome> {
        Ok(ProbeOutcome::Applies)
    }
    async fn acquire(
        &self,
        _ctx: &dyn SourceContext,
        _config: &serde_json::Value,
    ) -> anyhow::Result<SourceAcquired> {
        self.started.fetch_add(1, Ordering::SeqCst);
        let mut gate = self.gate.clone();
        let _ = gate.wait_for(|open| *open).await;
        let engine = self.engine.upgrade().context("the engine is gone")?;
        let kept = self.n.kept.as_ref().context("N's kept resolution")?;
        let live = crate::engine::live_credential::LiveCredential::new(
            &engine,
            &self.n.addr,
            &self.n.def,
            lapsed(kept),
            &self.n.under,
            crate::engine::credential_refresh::Clock::new(engine.wall_clock.clone()),
            crate::engine::live_credential::LiveRun::nested(),
        );
        live.current().await.context("the helper's refresh of N")?;
        Ok(SourceAcquired::Material(fake_material()))
    }
}

/// One case of `nested_refreshes_under_every_refresh_cli_permit_complete`.
///
/// There are `n` permits. Each is held by the top-level refresh flight of one
/// credential, whose command asks its helper for N, which lapsed. With
/// `depth2`, N's own session M lapsed too, so N's refresh starts M's flight
/// first. Meanwhile a top-level refresh of N waits for a permit. Every refresh
/// finishes with material, N's command (and M's) runs once, and every permit is
/// free afterwards.
async fn nested_under_every_permit(n: usize, depth2: bool) {
    let h = Harness::new(Then::Material, &[]);
    h.open();
    let permits = h.engine.set_refresh_permits_for_test(n);
    let n_res = Arc::new(Resolution {
        memory_only: false,
        derived_from: Vec::new().into(),
        def: Arc::clone(&h.def),
        index: 0,
        key: "n".to_owned(),
        // M is a credential of its own, with a cell of its own.
        nested: if depth2 {
            vec![NestedDecl {
                addr: crate::engine::cache_test_support::addr("m"),
                ..h.nested("m", Some(h.resolution("m", h.component())))
            }]
        } else {
            Vec::new()
        },
        runners: Arc::default(),
        run: h.component(),
    });
    let (open, gate) = tokio::sync::watch::channel(false);
    let outer = Arc::new(RefreshesNested {
        engine: Arc::downgrade(&h.engine),
        n: h.nested("n", Some(Arc::clone(&n_res))),
        gate,
        started: AtomicUsize::new(0),
    });
    let parent = crate::engine::cache_test_support::addr("parent");
    let parent_cell = h
        .engine
        .credential_cache
        .cell(&parent.format(), Chain::for_consumer(&h.consumer).keys());
    let outers: Vec<_> = (0..n)
        .map(|i| {
            let res = Arc::new(Resolution {
                memory_only: false,
                derived_from: Vec::new().into(),
                def: Arc::clone(&h.def),
                index: 0,
                key: format!("c{i}"),
                nested: Vec::new(),
                runners: Arc::default(),
                run: SourceRun::Component {
                    kind: Arc::clone(&outer) as _,
                    config: serde_json::Value::Null,
                    sign_in: None,
                },
            });
            let (engine, cell, parent) = (
                Arc::clone(&h.engine),
                Arc::clone(&parent_cell),
                parent.clone(),
            );
            tokio::spawn(async move {
                let bound = WaitBound::OtherProcess(engine.lapse_lock_wait());
                engine
                    .refresh_from(
                        &parent,
                        &cell,
                        &res,
                        &hcore::hasync::StdCancellationToken::new(),
                        RefreshScrub::LogsOnly,
                        PermitClass::TopLevel,
                        bound,
                        StoreHit::Usable,
                    )
                    .await
            })
        })
        .collect();
    while outer.started.load(Ordering::SeqCst) < n {
        tokio::time::sleep(std::time::Duration::from_millis(1)).await;
    }
    assert_eq!(
        permits.available_permits(),
        0,
        "n={n}: every permit is held by a running command"
    );
    // N's own target's timer: a top-level refresh, which needs a permit.
    let top = h.live(
        h.lapsed(&n_res),
        crate::engine::live_credential::LiveRun::detached(),
    );
    let top = tokio::spawn(async move { top.current().await });
    open.send_replace(true);
    tokio::time::timeout(std::time::Duration::from_secs(60), async {
        for o in outers {
            o.await
                .expect("C's refresh task")
                .expect("C's refresh gets material");
        }
        top.await
            .expect("N's refresh task")
            .expect("N's top-level refresh gets material");
    })
    .await
    .unwrap_or_else(|_| panic!("n={n} depth2={depth2}: a refresh waited out its bound"));
    assert_eq!(
        h.runs(),
        if depth2 { 2 } else { 1 },
        "n={n} depth2={depth2}: N's command (and M's) ran once"
    );
    assert_eq!(permits.available_permits(), n, "n={n}: every permit back");
    assert_eq!(h.engine.credential_flights_for_test(), 0);
    // Every refresh succeeded: no failure is remembered for N, nor for any C.
    assert!(
        h.cell()
            .remembered_source_failure_under(&h.addr, "n".to_owned(), h.engine.credential_store())
            .await
            .is_none(),
        "n={n} depth2={depth2}: N's refresh left a remembered failure"
    );
    for i in 0..n {
        assert!(
            parent_cell
                .remembered_source_failure_under(
                    &parent,
                    format!("c{i}"),
                    h.engine.credential_store(),
                )
                .await
                .is_none(),
            "n={n} depth2={depth2}: C{i}'s refresh left a remembered failure"
        );
    }
}

/// A credential command's nested refresh, through its helper slot, takes no
/// permit, at any depth. The cases are one permit, every permit
/// ([`REFRESH_CLI_MAX`]), and one permit with N's own session lapsed (depth 2).
/// A refresh that waited on a permit held by its own caller would reach the 60s
/// bound on the paused clock and fail, because the commands' own bound is 5m.
///
/// [`REFRESH_CLI_MAX`]: crate::engine::live_credential::REFRESH_CLI_MAX
#[tokio::test(start_paused = true)]
async fn nested_refreshes_under_every_refresh_cli_permit_complete() {
    use crate::engine::live_credential::REFRESH_CLI_MAX;
    for (n, depth2) in [(1, false), (REFRESH_CLI_MAX, false), (1, true)] {
        nested_under_every_permit(n, depth2).await;
    }
}

/// A top-level refresh flight can find that another process holds its
/// credential lock (here the test holds it). It gives its permit back before it
/// waits, while its phase is `AwaitingOtherProcess`. So when every permit's
/// flight waits on another process, one more top-level refresh takes a permit
/// and finishes. Once the lock is free, each waiting flight runs its command
/// without taking a permit again. The cases are one permit and every permit
/// ([`REFRESH_CLI_MAX`]).
///
/// [`REFRESH_CLI_MAX`]: crate::engine::live_credential::REFRESH_CLI_MAX
#[tokio::test(flavor = "multi_thread", worker_threads = 4)]
async fn a_flight_waiting_on_another_process_holds_no_refresh_permit() {
    use crate::engine::credential_flight::Phase;
    for n in [1, crate::engine::live_credential::REFRESH_CLI_MAX] {
        let h = Harness::new(Then::Material, &[]);
        h.open();
        let permits = h.engine.set_refresh_permits_for_test(n);
        let mut held = Vec::with_capacity(n);
        for i in 0..n {
            held.push(
                h.engine
                    .credential_lock
                    .write(&format!("k{i}"))
                    .await
                    .expect("the test takes the lock"),
            );
        }
        let refresh = |key: String| {
            let (engine, addr, cell, res) = (
                Arc::clone(&h.engine),
                h.addr.clone(),
                h.cell(),
                h.resolution(&key, h.component()),
            );
            tokio::spawn(async move {
                engine
                    .refresh_from(
                        &addr,
                        &cell,
                        &res,
                        &hcore::hasync::StdCancellationToken::new(),
                        RefreshScrub::LogsOnly,
                        PermitClass::TopLevel,
                        WaitBound::None,
                        StoreHit::Usable,
                    )
                    .await
            })
        };
        let waits: Vec<_> = (0..n).map(|i| refresh(format!("k{i}"))).collect();
        // Each flight took a permit to exist, then gave it back on the lock.
        tokio::time::timeout(NO_WAIT, async {
            while h.engine.credential_flights_for_test() < n || permits.available_permits() < n {
                tokio::task::yield_now().await;
            }
        })
        .await
        .unwrap_or_else(|_| panic!("n={n}: the waiting flights kept their permits"));
        assert_eq!(
            h.engine.credential_phase_for_test(&h.addr),
            Some(Phase::AwaitingOtherProcess),
            "n={n}"
        );
        assert_eq!(h.runs(), 0, "n={n}");

        tokio::time::timeout(NO_WAIT, refresh("free".to_owned()))
            .await
            .unwrap_or_else(|_| panic!("n={n}: a further refresh waited on the lock waiters"))
            .expect("the further refresh's task")
            .expect("the further refresh gets material");
        assert_eq!(h.runs(), 1, "n={n}");
        assert_eq!(permits.available_permits(), n, "n={n}");

        // The test holds every permit while the lock frees. A flight that took
        // a permit again before its command would never finish.
        let taken = permits
            .try_acquire_many(u32::try_from(n).expect("n fits"))
            .expect("every permit is free");
        drop(held);
        for w in waits {
            tokio::time::timeout(NO_WAIT, w)
                .await
                .unwrap_or_else(|_| panic!("n={n}: a flight did not take the freed lock"))
                .expect("the waiting refresh's task")
                .expect("the waiting refresh gets material");
        }
        assert_eq!(
            h.runs(),
            1 + n,
            "n={n}: each waiting flight ran its command"
        );
        assert_eq!(permits.available_permits(), 0, "n={n}: the test's");
        drop(taken);
        assert_eq!(permits.available_permits(), n, "n={n}");
        assert_eq!(h.engine.credential_flights_for_test(), 0, "n={n}");
    }
}

/// Some sources add an `env_digest` to the key of their material. Such material
/// is refreshed through the flight on its key without the digest, which is the
/// key that a first fetch's flight runs on. So a target's hold that refreshes
/// it joins a first fetch of the same resolution, and the command runs once
/// for both.
#[tokio::test(flavor = "multi_thread", worker_threads = 4)]
async fn a_refresh_joins_under_the_pre_digest_key() {
    let h = Harness::new(Then::Digest, &[]);
    h.engine.set_refresh_permits_for_test(1);
    h.open();
    let first = h
        .fetch()
        .await
        .expect("the first fetch's task")
        .expect("the first fetch gets material");
    assert_ne!(first.key, first.flight_key, "the key folds the env digest");
    assert_eq!(h.runs(), 1);

    // The material lapses, and the next fetch's flight waits at the gate.
    h.open.send_replace(false);
    h.engine
        .advance_wall_clock(std::time::Duration::from_secs(11 * 3600));
    let second = h.fetch();
    while h.runs() < 2 {
        tokio::task::yield_now().await;
    }
    // A target's hold of the first fetch's material, lapsed now.
    let live = h.live(
        first.clone(),
        crate::engine::live_credential::LiveRun::detached(),
    );
    let refresh = tokio::spawn(async move { live.refresh().await });
    tokio::time::timeout(NO_WAIT, h.until_waiters(2))
        .await
        .expect("the hold's refresh joins the fetch's flight");
    h.open();
    second
        .await
        .expect("the second fetch's task")
        .expect("the second fetch gets material");
    let outcome = refresh.await.expect("the hold's refresh task");
    assert!(
        matches!(
            outcome,
            crate::engine::live_credential::Outcome::Refreshed { .. }
        ),
        "{outcome:?}"
    );
    assert_eq!(h.runs(), 2, "one command for the fetch and the refresh");
    assert_eq!(h.engine.credential_flights_for_test(), 0);
}

/// Nested refreshes that answer without material, a remembered failure that a
/// first fetch takes, and a waiter for a permit that joins a flight.
mod r5_f4a {
    use super::*;
    use crate::engine::credential_flight::{FLIGHT_ANSWERS, NestedNotMaterial};
    use crate::engine::live_credential::{LiveCredential, LiveRun};

    /// A credential command that asks its helper for `nested`, which lapsed.
    /// The fake does what the helper socket does for a real command: it holds
    /// `nested` in the slot that its own flight handed it (`LiveRun::nested`),
    /// and records the ask on that flight. It exits 1 when the answer is not
    /// material, and otherwise answers with material.
    struct AsksThrough {
        engine: std::sync::Weak<Engine>,
        nested: NestedDecl,
        runs: AtomicUsize,
    }

    #[async_trait::async_trait]
    impl CredentialSource for AsksThrough {
        fn name(&self) -> &str {
            "exec"
        }
        async fn yields(
            &self,
            _config: &serde_json::Value,
            _kinds: &[hplugin::credential::source::MaterialKindDecl],
        ) -> anyhow::Result<Yield> {
            Ok(Yield::Deferred)
        }
        async fn probe(
            &self,
            _ctx: &dyn SourceContext,
            _config: &serde_json::Value,
        ) -> anyhow::Result<ProbeOutcome> {
            Ok(ProbeOutcome::Applies)
        }
        async fn acquire(
            &self,
            _ctx: &dyn SourceContext,
            _config: &serde_json::Value,
        ) -> anyhow::Result<SourceAcquired> {
            self.runs.fetch_add(1, Ordering::SeqCst);
            let engine = self.engine.upgrade().context("the engine is gone")?;
            let kept = self
                .nested
                .kept
                .as_ref()
                .context("the nested kept resolution")?;
            let live = LiveCredential::new(
                &engine,
                &self.nested.addr,
                &self.nested.def,
                lapsed(kept),
                &self.nested.under,
                crate::engine::credential_refresh::Clock::new(engine.wall_clock.clone()),
                LiveRun::nested(),
            );
            let ask = FLIGHT_ANSWERS.with(|a| a.begin(self.nested.addr.clone()));
            let material = live.current().await;
            ask.answer(&material);
            if material.is_err() {
                anyhow::bail!("the command exited 1");
            }
            Ok(SourceAcquired::Material(fake_material()))
        }
    }

    /// Credential C's command asks for N, whose command asks for M while
    /// another holder has M's lock. M's refresh answers busy after
    /// `Engine::lapse_lock_wait`, so N's flight ends with
    /// `NestedNotMaterial { M, Busy }`. N's hold (`LiveCredential::current`)
    /// passes that typed error to C's ask. So the flight that C's refresh
    /// started ends with `NestedNotMaterial { N, Cannot }`, which is not
    /// remembered. Once M's lock is free, C's next refresh runs its command
    /// again and gets material.
    #[tokio::test(flavor = "multi_thread", worker_threads = 4)]
    async fn a_depth_2_nested_answer_that_is_not_material_is_not_remembered() {
        let h = Harness::new(Then::Material, &[]);
        h.open();
        h.engine
            .set_lapse_lock_wait_for_test(std::time::Duration::from_millis(500));
        let m = NestedDecl {
            addr: crate::engine::cache_test_support::addr("m"),
            ..h.nested("m", Some(h.resolution("m", h.component())))
        };
        let n_src = Arc::new(AsksThrough {
            engine: Arc::downgrade(&h.engine),
            nested: m,
            runs: AtomicUsize::new(0),
        });
        let n_res = h.resolution(
            "n",
            SourceRun::Component {
                kind: Arc::clone(&n_src) as _,
                config: serde_json::Value::Null,
                sign_in: None,
            },
        );
        let n = NestedDecl {
            addr: crate::engine::cache_test_support::addr("n"),
            ..h.nested("n", Some(n_res))
        };
        let n_addr = n.addr.clone();
        let c_src = Arc::new(AsksThrough {
            engine: Arc::downgrade(&h.engine),
            nested: n,
            runs: AtomicUsize::new(0),
        });
        let parent_addr = crate::engine::cache_test_support::addr("parent");
        let parent_cell = h.engine.credential_cache.cell(
            &parent_addr.format(),
            Chain::for_consumer(&h.consumer).keys(),
        );
        let parent = h.resolution(
            "p",
            SourceRun::Component {
                kind: Arc::clone(&c_src) as _,
                config: serde_json::Value::Null,
                sign_in: None,
            },
        );
        // Another holder of M's lock: a sign-in in another terminal.
        let held = h
            .engine
            .credential_lock
            .write("m")
            .await
            .expect("the test takes M's lock");
        let token = hcore::hasync::StdCancellationToken::new();
        let refresh = || {
            h.engine.refresh_from(
                &parent_addr,
                &parent_cell,
                &parent,
                &token,
                RefreshScrub::LogsOnly,
                PermitClass::Exempt,
                WaitBound::None,
                StoreHit::Usable,
            )
        };
        let err = tokio::time::timeout(NO_WAIT, refresh())
            .await
            .expect("C's refresh ends")
            .expect_err("C's command exits 1");
        let unmet = hcore::hmemoizer::find::<NestedNotMaterial>(&err)
            .unwrap_or_else(|| panic!("a NestedNotMaterial, got: {err:#}"));
        assert_eq!(unmet.credential, n_addr, "{err:#}");
        assert!(
            !remembered_failure(&err, &parent_addr),
            "not remembered: {err:#}"
        );
        assert_eq!(h.runs(), 0, "M's command never ran under the held lock");

        drop(held);
        let got = tokio::time::timeout(NO_WAIT, refresh())
            .await
            .expect("the refresh ends")
            .expect("C's command runs again and answers");
        assert_eq!(got.key, "p");
        assert_eq!(
            c_src.runs.load(Ordering::SeqCst),
            2,
            "C's command ran again"
        );
        tokio::time::timeout(NO_WAIT, async {
            while h.engine.credential_flights_for_test() > 0 {
                tokio::task::yield_now().await;
            }
        })
        .await
        .expect("every flight ends");
    }

    /// A first fetch checks the cell (phase A) before a refresh fails, and
    /// creates its flight after that refresh recorded its failure. The flight
    /// takes the remembered failure as its answer under the lock and runs no
    /// second command. The test builds the flight as a real fetch does.
    #[tokio::test(flavor = "multi_thread", worker_threads = 4)]
    async fn a_first_fetch_flight_takes_a_failure_remembered_since_a() {
        let h = Harness::new(Then::Fail, &[]);
        h.open();
        let res = h.resolution("k", h.component());
        let token = hcore::hasync::StdCancellationToken::new();
        let err = tokio::time::timeout(
            NO_WAIT,
            h.engine.refresh_from(
                &h.addr,
                &h.cell(),
                &res,
                &token,
                RefreshScrub::LogsOnly,
                PermitClass::Exempt,
                WaitBound::None,
                StoreHit::Usable,
            ),
        )
        .await
        .expect("F ends")
        .expect_err("F's source failed");
        assert!(remembered_failure(&err, &h.addr), "F: {err:#}");
        assert_eq!(h.runs(), 1);

        let fetch = CommandFlight {
            fe: FlightEngine::of(&h.engine),
            cell: h.cell(),
            addr: h.addr.clone(),
            res,
            nested: Vec::new(),
            answers: Arc::default(),
            origin: Origin::Fetch,
            permit: parking_lot::Mutex::new(None),
            want: StoreHit::Usable,
            seed: Seed {
                id: u64::MAX,
                token: hcore::hasync::StdCancellationToken::new(),
                phase: Arc::default(),
            },
        };
        let err = tokio::time::timeout(NO_WAIT, fetch.run())
            .await
            .expect("the fetch's flight ends")
            .expect_err("the remembered failure is its answer");
        assert!(remembered_failure(&err, &h.addr), "{err:#}");
        assert_eq!(h.runs(), 1, "the fetch's flight ran no second command");
    }

    /// No permit is free, and a top-level refresh waits for one. It wakes when
    /// a first fetch, which needs no permit, creates the flight on its key. It
    /// joins that flight and gets its material with no permit. On the paused
    /// clock, each sleep lets everything run until it waits.
    #[tokio::test(start_paused = true)]
    async fn a_waiter_queued_for_a_permit_joins_a_flight_created_on_its_key() {
        let h = Harness::new(Then::Material, &[]);
        // No permit is ever free: the refresh gets material only by joining.
        h.engine.set_refresh_permits_for_test(0);
        let rs = h.engine.new_state();
        let res = Arc::new(
            h.engine
                .walk_and_resolve(&rs, &h.addr, &h.def, &Chain::for_consumer(&h.consumer))
                .await
                .expect("the walk resolves the source"),
        );
        let (engine, addr, cell) = (Arc::clone(&h.engine), h.addr.clone(), h.cell());
        let top = tokio::spawn(async move {
            engine
                .refresh_from(
                    &addr,
                    &cell,
                    &res,
                    &hcore::hasync::StdCancellationToken::new(),
                    RefreshScrub::LogsOnly,
                    PermitClass::TopLevel,
                    WaitBound::None,
                    StoreHit::Usable,
                )
                .await
        });
        tokio::time::sleep(std::time::Duration::from_secs(1)).await;
        assert_eq!(h.engine.credential_flights_for_test(), 0, "no flight yet");
        let first = h.fetch();
        tokio::time::sleep(std::time::Duration::from_secs(1)).await;
        assert_eq!(
            h.engine.credential_waiters_for_test(&h.addr),
            2,
            "the queued refresh joined the first fetch's flight"
        );
        h.open();
        let got = tokio::time::timeout(std::time::Duration::from_secs(60), top)
            .await
            .expect("the refresh ends")
            .expect("the refresh's task")
            .expect("the refresh gets the flight's material");
        assert_eq!(
            got.material.fields.get("token").map(String::as_str),
            Some("v")
        );
        first
            .await
            .expect("the first fetch's task")
            .expect("the first fetch gets material");
        assert_eq!(h.runs(), 1, "one command for both");
        assert_eq!(h.engine.credential_flights_for_test(), 0);
    }
}

/// One top-level refresh of the harness's credential on `key`, on a task.
fn top_level_refresh(
    h: &Harness,
    key: &str,
    token: hcore::hasync::StdCancellationToken,
) -> tokio::task::JoinHandle<anyhow::Result<Acquired>> {
    let (engine, addr, cell, res) = (
        Arc::clone(&h.engine),
        h.addr.clone(),
        h.cell(),
        h.resolution(key, h.component()),
    );
    tokio::spawn(async move {
        engine
            .refresh_from(
                &addr,
                &cell,
                &res,
                &token,
                RefreshScrub::LogsOnly,
                PermitClass::TopLevel,
                WaitBound::None,
                StoreHit::Usable,
            )
            .await
    })
}

/// With two permits, six top-level refreshes on six keys run two commands at a
/// time. On the paused clock, the first sleep returns only once no refresh can
/// continue: two commands are at the gate, and four refreshes wait for a
/// permit.
#[tokio::test(start_paused = true)]
async fn top_level_refresh_flights_never_run_more_commands_than_permits() {
    let h = Harness::new(Then::Material, &[]);
    let permits = h.engine.set_refresh_permits_for_test(2);
    let tasks: Vec<_> = (0..6)
        .map(|i| {
            top_level_refresh(
                &h,
                &format!("k{i}"),
                hcore::hasync::StdCancellationToken::new(),
            )
        })
        .collect();
    tokio::time::sleep(std::time::Duration::from_secs(1)).await;
    assert_eq!(h.runs(), 2, "a command ran without a permit");
    assert_eq!(permits.available_permits(), 0);
    h.open();
    for t in tasks {
        tokio::time::timeout(std::time::Duration::from_secs(60), t)
            .await
            .expect("every refresh ends")
            .expect("the refresh task")
            .expect("the refresh gets material");
    }
    assert_eq!(h.runs(), 6);
    assert_eq!(
        h.fake.peak.load(Ordering::SeqCst),
        2,
        "peak concurrent runs"
    );
    assert_eq!(permits.available_permits(), 2, "every permit back");
    assert_eq!(h.engine.credential_flights_for_test(), 0);
}

/// `refresh_permit` has a deadline. When no permit is free, the cache client
/// stops waiting after `Engine::lapse_lock_wait` and is `Busy`. It creates no
/// flight and runs nothing.
#[tokio::test(start_paused = true)]
async fn a_cache_client_waiting_for_a_permit_is_busy_at_its_bound() {
    let h = Harness::new(Then::Material, &[]);
    h.open();
    let permits = h.engine.set_refresh_permits_for_test(0);
    let w = std::time::Duration::from_millis(50);
    h.engine.set_lapse_lock_wait_for_test(w);
    let res = h.resolution("k", h.component());
    let t0 = tokio::time::Instant::now();
    let got = tokio::time::timeout(
        std::time::Duration::from_secs(60),
        h.engine.rerun_without_engine(
            &h.addr,
            &h.cell(),
            &res,
            RefreshWaiter::CacheClient,
            StoreHit::Usable,
        ),
    )
    .await
    .expect("the cache client's wait is bounded by W")
    .expect("a rerun's answer");
    assert!(matches!(got, Rerun::Busy), "{got:?}");
    assert!(t0.elapsed() >= w, "{:?}", t0.elapsed());
    assert_eq!(h.runs(), 0);
    assert_eq!(permits.available_permits(), 0);
    assert_eq!(h.engine.credential_flights_for_test(), 0);
}

/// A top-level refresh that waits for a permit ends as cancelled when its token
/// is cancelled. It runs nothing.
#[tokio::test(start_paused = true)]
async fn a_wait_for_a_refresh_permit_ends_on_its_cancel() {
    let h = Harness::new(Then::Material, &[]);
    h.open();
    let permits = h.engine.set_refresh_permits_for_test(0);
    let token = hcore::hasync::StdCancellationToken::new();
    let task = top_level_refresh(&h, "k", token.clone());
    // On the paused clock, this returns once the refresh waits for the permit.
    tokio::time::sleep(std::time::Duration::from_secs(1)).await;
    assert!(!task.is_finished(), "nothing should have let it through");
    token.cancel();
    let err = tokio::time::timeout(std::time::Duration::from_secs(60), task)
        .await
        .expect("the cancel ends the wait")
        .expect("the refresh task")
        .expect_err("a cancelled wait");
    assert!(
        hcore::hmemoizer::find::<hplugin::error::CancelledError>(&err).is_some(),
        "{err:#}"
    );
    assert_eq!(h.runs(), 0);
    assert_eq!(permits.available_permits(), 0);
    assert_eq!(h.engine.credential_flights_for_test(), 0);
}

/// A first fetch over a store entry that lapsed counts as a refresh: it waits
/// for a permit before it creates its flight. With no entry it takes no permit.
///
/// The store is swept once per process. That sweep runs before the test seeds
/// the entry, so it cannot remove the entry before the fetch looks at it. On
/// the paused clock, a sleep returns only once the sweep's blocking task has
/// finished.
#[tokio::test(start_paused = true)]
async fn a_first_fetch_over_a_lapsed_store_entry_takes_a_refresh_permit() {
    for seeded in [false, true] {
        let h = Harness::new(Then::Material, &[]);
        h.open();
        let permits = h.engine.set_refresh_permits_for_test(0);
        h.engine.sweep_credential_store_once();
        tokio::time::sleep(std::time::Duration::from_millis(1)).await;
        if seeded {
            let rs = h.engine.new_state();
            let res = h
                .engine
                .walk_and_resolve(&rs, &h.addr, &h.def, &Chain::for_consumer(&h.consumer))
                .await
                .expect("the walk resolves the source");
            let persisted = h
                .engine
                .credential_store()
                .put(
                    &res.key,
                    &h.addr.format(),
                    "exec",
                    &[],
                    &Material {
                        expires_at: Some(1),
                        ..fake_material()
                    },
                    SystemTime::UNIX_EPOCH,
                )
                .expect("seed the lapsed entry");
            assert!(persisted);
        }
        let fetch = h.fetch();
        tokio::time::sleep(std::time::Duration::from_secs(1)).await;
        if seeded {
            assert!(
                !fetch.is_finished(),
                "a fetch over a lapsed entry ran without a permit"
            );
            assert_eq!(h.runs(), 0);
            permits.add_permits(1);
        }
        tokio::time::timeout(std::time::Duration::from_secs(60), fetch)
            .await
            .unwrap_or_else(|_| panic!("seeded={seeded}: the fetch waited"))
            .expect("the fetch's task")
            .expect("the fetch gets material");
        assert_eq!(h.runs(), 1, "seeded={seeded}");
        assert_eq!(
            permits.available_permits(),
            usize::from(seeded),
            "seeded={seeded}"
        );
    }
}

/// A credential command that runs as a real subprocess and is presented N. It
/// writes N's helper argv (`${helper:args}`, in `$H`) to `out` and waits for
/// `go`, as a command that calls `heph __auth-helper` would wait for the
/// answer. Then it prints `c`, its token.
struct AsksItsHelper {
    out: std::path::PathBuf,
    go: std::path::PathBuf,
}

#[async_trait::async_trait]
impl CredentialSource for AsksItsHelper {
    fn name(&self) -> &str {
        "exec"
    }
    async fn yields(
        &self,
        _config: &serde_json::Value,
        _kinds: &[hplugin::credential::source::MaterialKindDecl],
    ) -> anyhow::Result<Yield> {
        Ok(Yield::Deferred)
    }
    async fn probe(
        &self,
        _ctx: &dyn SourceContext,
        _config: &serde_json::Value,
    ) -> anyhow::Result<ProbeOutcome> {
        Ok(ProbeOutcome::Applies)
    }
    async fn acquire(
        &self,
        ctx: &dyn SourceContext,
        _config: &serde_json::Value,
    ) -> anyhow::Result<SourceAcquired> {
        const SCRIPT: &str = r#"printf '%s' "$H" > "$OUT.tmp" && mv "$OUT.tmp" "$OUT"
i=0; while [ ! -e "$GO" ] && [ "$i" -lt 1200 ]; do sleep 0.05; i=$((i+1)); done
printf c"#;
        let path = |p: &std::path::Path| p.to_string_lossy().into_owned();
        let out = ctx
            .run_command(hplugin::credential::source::CommandRequest {
                argv: vec!["sh".to_owned(), "-c".to_owned(), SCRIPT.to_owned()],
                env: vec![
                    ("OUT".to_owned(), path(&self.out)),
                    ("GO".to_owned(), path(&self.go)),
                ],
                runner: None,
                timeout: std::time::Duration::from_secs(300),
            })
            .await?;
        Ok(SourceAcquired::Material(Material {
            fields: [("token".to_owned(), String::from_utf8(out.stdout)?)].into(),
            ..Material::default()
        }))
    }
}

/// Writes `go` when dropped, so the command never outlives a failed test.
struct ReleaseOnDrop(std::path::PathBuf);

impl Drop for ReleaseOnDrop {
    fn drop(&mut self) {
        let _ = std::fs::write(&self.0, b"");
    }
}

/// Credential C's top-level refresh flight holds the only permit. Its command,
/// a real subprocess, is presented N the way production does it: through the
/// helper slot that a command flight hands over (`HelperOwner::Flight`). N
/// lapses while the command runs. The command's helper call for N, through the
/// real socket entry, refreshes N without a permit and answers. Then C
/// finishes.
///
/// If the slot's hold were a top-level one, N's refresh would wait for the
/// permit that C holds until C's command gave up. The ask below would then
/// hang until its bound.
#[tokio::test(flavor = "multi_thread", worker_threads = 4)]
async fn a_credential_commands_helper_refreshes_its_nested_credential_without_a_permit() {
    use super::rewrite_tests::{FIXTURE_PLUGIN, FixtureHelper};
    use hbuiltins::plugincredential::Helper;
    let h = Harness::with_engine(Then::Lapsing, &[], |engine| {
        engine
            .register_plugin(FIXTURE_PLUGIN, |_| {
                Ok(crate::engine::engine::PluginParts::default()
                    .with_presenters(vec![Arc::new(FixtureHelper)]))
            })
            .expect("register the fixture helper presenter");
    });
    h.open();
    let permits = h.engine.set_refresh_permits_for_test(1);
    let dir = hcore::fsutil::tempdir().expect("tempdir");
    let (out, go) = (dir.path().join("helper-args"), dir.path().join("go"));
    let _release = ReleaseOnDrop(go.clone());

    // N: the harness's credential, presenting its helper's argv in `$H`.
    let mut n_def = (*h.def).clone();
    n_def.present = Some(Presentation {
        env: [(
            "H".to_owned(),
            hplugin::driver::Deferred::new("${helper:args}"),
        )]
        .into(),
        helper: Some(Helper {
            presenter: format!("{FIXTURE_PLUGIN}.helper"),
            ..Helper::default()
        }),
        ..Presentation::default()
    });
    let n_def = Arc::new(n_def);
    let n_res = Arc::new(Resolution {
        memory_only: false,
        derived_from: Vec::new().into(),
        def: Arc::clone(&n_def),
        index: 0,
        key: "n".to_owned(),
        nested: Vec::new(),
        runners: Arc::default(),
        run: h.component(),
    });
    // C: a command credential whose source presents N.
    let c = crate::engine::cache_test_support::addr("cmd");
    let c_cell = h
        .engine
        .credential_cache
        .cell(&c.format(), Chain::for_consumer(&h.consumer).keys());
    let c_res = Arc::new(Resolution {
        memory_only: false,
        derived_from: Vec::new().into(),
        def: Arc::clone(&h.def),
        index: 0,
        key: "cmd".to_owned(),
        nested: vec![NestedDecl {
            def: n_def,
            kept: Some(n_res),
            ..h.nested("n", None)
        }],
        runners: Arc::default(),
        run: SourceRun::Component {
            kind: Arc::new(AsksItsHelper {
                out: out.clone(),
                go: go.clone(),
            }),
            config: serde_json::Value::Null,
            sign_in: None,
        },
    });
    let refresh = {
        let engine = Arc::clone(&h.engine);
        tokio::spawn(async move {
            let bound = WaitBound::OtherProcess(engine.lapse_lock_wait());
            engine
                .refresh_from(
                    &c,
                    &c_cell,
                    &c_res,
                    &hcore::hasync::StdCancellationToken::new(),
                    RefreshScrub::LogsOnly,
                    PermitClass::TopLevel,
                    bound,
                    StoreHit::Usable,
                )
                .await
        })
    };

    let args = tokio::time::timeout(std::time::Duration::from_secs(60), async {
        loop {
            if let Ok(s) = std::fs::read_to_string(&out) {
                return s;
            }
            tokio::time::sleep(std::time::Duration::from_millis(20)).await;
        }
    })
    .await
    .expect("C's command started with N presented");
    assert_eq!(h.runs(), 1, "N's refresh before C's flight");
    assert_eq!(
        permits.available_permits(),
        0,
        "C's flight holds the permit"
    );
    let args: Vec<String> = serde_json::from_str(&args).expect("`${helper:args}` is a list");
    let after = |flag: &str| {
        args.iter()
            .position(|a| a == flag)
            .and_then(|i| args.get(i + 1))
            .cloned()
            .unwrap_or_else(|| panic!("no {flag} in {args:?}"))
    };
    let (socket, secret) = (
        std::path::PathBuf::from(after("--socket")),
        after("--token"),
    );
    let presenter = args.get(1).cloned().expect("the presenter");
    assert_eq!(presenter, format!("{FIXTURE_PLUGIN}.helper"));

    // N lapses while C's command runs: the helper call must refresh it.
    h.engine
        .advance_wall_clock(std::time::Duration::from_secs(15 * 3600));
    // The ask runs on its own thread, outside the runtime, as the helper
    // process asks. An ask that hangs must not block the runtime's shutdown.
    let (tx, rx) = tokio::sync::oneshot::channel();
    std::thread::spawn(move || {
        let _ = tx.send(hdriver_support::credential_client::ask(
            &socket,
            &secret,
            &presenter,
            Some("get"),
            &b""[..],
        ));
    });
    let answer = tokio::time::timeout(std::time::Duration::from_secs(60), rx)
        .await
        .expect("the helper's refresh of N waited on the permit C's flight holds")
        .expect("the asking thread")
        .expect("the helper answers");
    assert_eq!(answer, b"v", "N's fresh token");
    assert_eq!(h.runs(), 2, "N refreshed through the helper");

    std::fs::write(&go, b"").expect("release C's command");
    let got = tokio::time::timeout(std::time::Duration::from_secs(60), refresh)
        .await
        .expect("C's refresh ends")
        .expect("C's refresh task")
        .expect("C's refresh gets material");
    assert_eq!(
        got.material.fields.get("token").map(String::as_str),
        Some("c")
    );
    assert_eq!(permits.available_permits(), 1, "the permit back");
    assert_eq!(h.engine.credential_flights_for_test(), 0);
}

/// One cell can have two holds of the same source under two keys, when a later
/// first fetch resolved the source again. Each hold refreshes its own
/// resolution. The second hold's refresh never runs the first's resolution or
/// adopts its material. The later hold's refresher replaces the installed one
/// until the next first fetch, and the earlier hold keeps its own.
#[tokio::test(flavor = "multi_thread", worker_threads = 4)]
async fn a_hold_under_another_key_refreshes_its_own_resolution() {
    use crate::engine::live_credential::{LiveRun, Outcome};
    let h = Harness::new(Then::Material, &[]);
    h.engine.set_refresh_permits_for_test(1);
    h.open();
    let first = h.live(
        h.lapsed(&h.resolution("ka", h.component())),
        LiveRun::detached(),
    );
    let later = h.live(
        h.lapsed(&h.resolution("kb", h.component())),
        LiveRun::detached(),
    );
    let outcome = later.refresh().await;
    assert!(matches!(outcome, Outcome::Refreshed { .. }), "{outcome:?}");
    assert_eq!(later.held().key, "kb", "refreshed from its own resolution");
    let outcome = first.refresh().await;
    assert!(matches!(outcome, Outcome::Refreshed { .. }), "{outcome:?}");
    assert_eq!(first.held().key, "ka", "the first keeps its own refresher");
    assert_eq!(h.runs(), 2, "one command per key");
    assert_eq!(h.engine.credential_flights_for_test(), 0);

    let installed = h.cell().live.refresher(
        || unreachable!("the later hold's refresher is installed"),
        0,
        "kb",
    );
    assert_eq!(
        installed.kept.as_ref().map(|k| k.key()),
        Some("kb"),
        "the later first fetch's refresher replaced the first's"
    );
}

/// No other holder shares a refresher that has no kept resolution, which is the
/// case for material built outside a fetch. A hold that has a resolution
/// replaces that refresher and refreshes through its own. Otherwise it would
/// fail with `NotHeld`, because the shared refresher has nothing to run again.
#[tokio::test(flavor = "multi_thread", worker_threads = 4)]
async fn a_refresher_with_no_resolution_gives_way_to_one_that_has_it() {
    use crate::engine::live_credential::{LiveRun, Outcome, Refresher};
    let h = Harness::new(Then::Material, &[]);
    h.engine.set_refresh_permits_for_test(1);
    h.open();
    let bare = h.cell().live.refresher(
        || Refresher::new(&h.engine, (*h.def).clone(), 0, None, false),
        0,
        "kb",
    );
    assert!(bare.kept.is_none(), "installed with no resolution");
    let hold = h.live(
        h.lapsed(&h.resolution("kb", h.component())),
        LiveRun::detached(),
    );
    let outcome = hold.refresh().await;
    assert!(matches!(outcome, Outcome::Refreshed { .. }), "{outcome:?}");
    assert_eq!(hold.held().key, "kb", "refreshed from its own resolution");
    assert_eq!(h.runs(), 1);
    assert_eq!(h.engine.credential_flights_for_test(), 0);
}
