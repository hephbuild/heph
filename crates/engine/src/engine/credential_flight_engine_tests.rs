//! Command flights through the engine, with a fake component in place of
//! `auth.exec`: what every waiter sees when a flight errors, panics or times
//! out, and that the flight map is empty after each exit (design §7 C6, C7,
//! T32).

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
}

#[async_trait::async_trait]
impl CredentialSource for Fake {
    fn name(&self) -> &str {
        "exec"
    }
    fn yields(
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
        let dir = hcore::fsutil::tempdir().expect("tempdir");
        let (open, gate) = tokio::sync::watch::channel(false);
        let fake = Arc::new(Fake {
            then,
            gate,
            runs: AtomicUsize::new(0),
        });
        let mut engine = Engine::new(crate::engine::Config::for_tests(dir.path())).expect("engine");
        engine
            .credential_sources
            .insert("auth.exec".to_string(), Arc::clone(&fake) as _);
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
        while self.engine.credential_waiters_for_test(&self.addr) < n {
            tokio::task::yield_now().await;
        }
    }

    fn runs(&self) -> usize {
        self.fake.runs.load(Ordering::SeqCst)
    }

    fn open(&self) {
        self.open.send_replace(true);
    }
}

/// C6: a flight that errors or panics fails each of its N = 3 waiters with
/// that error, typed, from one run.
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

/// C7: the flight map is empty after every exit a command flight has on
/// cred/1: success, error, panic, a cancelled sole waiter, and heph's bound.
/// (`Busy` and a refresh's detach are part C's; `InputsLapsed` is covered by
/// the lapse rows.)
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

/// T32: a component's acquire is bounded by heph (D-W13), so a source that
/// never answers ends the flight `SourceTimedOut` rather than hanging every
/// waiter. On tokio's paused clock.
///
/// (a) no `timeout`: the exec default plus the grace. (b) `timeout = "1s"`:
/// one second plus the grace.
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
            def: Arc::clone(&self.def),
            index: 0,
            key: key.to_owned(),
            nested: Vec::new(),
            runners: Arc::default(),
            run,
        })
    }

    fn component(&self) -> SourceRun {
        SourceRun::Component {
            kind: Arc::clone(&self.fake) as _,
            config: serde_json::Value::Null,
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
        }
    }
}

/// A command flight on `key` in `cell` that never ends, left in the air.
fn seed_pending(cell: &CredentialCell, key: &str, kind: FlightKind) {
    let _ = cell.flights.join_or_create(key, kind, |_| {
        futures::future::pending::<FlightOutcome>().boxed().shared()
    });
}

/// How long a call that must not wait is given before the test calls it a
/// wait. Real time: these tests run on the real clock.
const NO_WAIT: std::time::Duration = std::time::Duration::from_secs(10);

/// T12: a refresh joins the command flight already running on its key and
/// waits for it however long its command takes (no 20s bound on cred/1),
/// rather than starting a second run. On a paused clock: the fake's hour
/// passes as soon as everything is idle.
#[tokio::test(start_paused = true)]
async fn refresh_waits_past_20s_for_an_in_process_command() {
    let h = Harness::new(Then::Slow, &[("timeout", s("2h"))]);
    h.open();
    let first = h.fetch();
    while h.runs() == 0 {
        tokio::task::yield_now().await;
    }
    let rs = h.engine.new_state();
    let res = Arc::new(
        h.engine
            .walk_and_resolve(&rs, &h.addr, &h.def, &Chain::for_consumer(&h.consumer))
            .await
            .expect("the walk resolves the source"),
    );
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
    assert_eq!(h.runs(), 1, "the refresh joined the running command");
    assert_eq!(h.engine.credential_flights_for_test(), 0);
}

/// T18: a refresh of a source that cannot re-run in place (an exec under a
/// runner, a delegation, a producer) is `RefreshCannot` before it waits on
/// anything, even with a flight in the air on its own key, and runs nothing.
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
                target: crate::engine::cache_test_support::addr("d"),
                chain: Chain::root(),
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

/// `refresh_nested`: with nothing usable, nothing stored and nothing kept it
/// is `RefreshCannot { NotHeld }` at once. A producer flight on the key is
/// never joined (it runs on its owner's request state), and a command flight
/// on the key is: its material is the answer, and nothing runs here.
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

    // A command flight in the air on the key: joined.
    let h = Harness::new(Then::Material, &[]);
    let joined = Acquired {
        material: fake_material(),
        source: "exec(acme)".to_owned(),
        source_index: 0,
        acquired_at: SystemTime::now(),
        key: "k".to_owned(),
        flight_key: "k".to_owned(),
        from_disk: false,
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

    // Nothing in the air, but a kept resolution: refreshed from it, one run.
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

/// Board r5 cq-2: a flight its last waiter killed before its task first ran
/// runs no command and publishes nothing; its waiters see `FlightCancelled`.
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

/// Board r5 cq-4: refresh mode scrubs, for the consumer, the nested
/// credential it refreshes in place, as a first fetch does through
/// `chain.consumer` (U20): a source command that echoes the nested
/// credential's new token on stderr does not put it in the consumer's
/// failure.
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
    // resolution: nothing of it is in a cell, the store or the air.
    let parent = Arc::new(Resolution {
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
/// `nested` (a [`Then::Hang`] fake), and exits 1 once that refresh's own
/// command has started: the refresh never answers it. Its later runs answer
/// with material.
struct AsksThenFails {
    engine: std::sync::Weak<Engine>,
    /// The flight's: what its helper socket's refreshes are recorded in.
    answers: Arc<crate::engine::credential_flight::NestedAnswers>,
    nested: NestedDecl,
    nested_fake: Arc<Fake>,
    runs: AtomicUsize,
    /// Exit 1 once the refresh has answered, rather than once its command
    /// started (T33: an answer with no material).
    until_answered: bool,
}

#[async_trait::async_trait]
impl CredentialSource for AsksThenFails {
    fn name(&self) -> &str {
        "exec"
    }
    fn yields(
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
        // What the helper socket does for the command's request: the
        // flight's slot holds the nested credential's LiveCredential, its
        // material lapsed, and records the answer on the flight.
        let engine = self.engine.upgrade().context("the engine is gone")?;
        let lapsed = Acquired {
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
        // The command exits, its socket closing on the refresh's wait.
        anyhow::bail!("the source's command exited 1")
    }
}

/// Board r5 (A4): a source that fails while a nested refresh its command
/// asked for is still pending (the command never received its answer) fails
/// with `NestedNotMaterial` naming that credential, `Pending`. Never
/// remembered: the next refresh runs the source again.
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
        def: Arc::clone(&h.def),
        index: 0,
        key: "p".to_owned(),
        nested: Vec::new(),
        runners: Arc::default(),
        run: SourceRun::Component {
            kind: Arc::clone(&source) as _,
            config: serde_json::Value::Null,
        },
    });
    // The parent's command flight as `command_flight` builds it, with its
    // answers in the test's hands rather than a fresh default.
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

/// Two `exec` sources over one component: the first's first probe answers,
/// once the test's gate opens, with an error (its command was killed, as a
/// stopped request's is); every later probe applies. Material names the
/// source it came from.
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
    fn yields(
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

/// Board r5 cq-1: a request stopped while source 0's probe is pending fails
/// as a stop. Its walk does not fall through to source 1: source 1 is
/// never probed, the cell holds nothing of it, and the next request gets
/// source 0's identity.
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

    let r2 = engine.new_state();
    let got = tokio::time::timeout(NO_WAIT, engine.acquire_declared(&r2, &addr, &def, &chain))
        .await
        .expect("the second fetch ends")
        .expect("the second fetch gets material");
    assert_eq!(got.source_index, 0, "the first source's identity");
}

/// Board r5 cq-7: a flight task the runtime dropped before its first poll
/// (it was shutting down) never built its `RemoveOnExit`. Its waiters get
/// `FlightCancelled`, from phase A again, and its entry is gone, rather
/// than every later waiter joining a dead flight.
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

/// T19, I-W6: the D37 memory keeps only a refresh-started command's own
/// source failure. A first fetch's failure, a refresh flight stopped by its
/// own token (a cancel another request's waiter sees) and a
/// `RunnerNotResolved` carry no marker; and the marker is the credential's
/// own, not another credential's. (A producer's failure, a cycle and an
/// approval refusal never pass through a command flight: no marker can be
/// set on them; `credential::a_producer_failure_reaches_both_requests_and_is_not_kept`
/// asserts it on the real path.)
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

    // A refresh flight stopped by its own token: what every other waiter
    // sees of one request's cancel. The fake ignores the token, so it fails
    // once the gate opens, after the stop, as a command killed by the stop
    // would. Not remembered.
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
}

/// T33, D-W14 (cq r2 I-W6 a): C's command asks its helper to refresh N while
/// another holder has N's credential lock, so the helper answers busy at `W`
/// and the command exits 1. C's refresh-started flight ends
/// `NestedNotMaterial { N, Busy }`, and nothing is remembered: once the lock
/// is free, the next refresh runs C's command again and gets material. (A
/// unit test rather than e2e: the fake stands in for the command's
/// `heph __auth-helper` call, through the same `HelperHost::refresh`.)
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
        def: Arc::clone(&h.def),
        index: 0,
        key: "p".to_owned(),
        nested: Vec::new(),
        runners: Arc::default(),
        run: SourceRun::Component {
            kind: Arc::clone(&source) as _,
            config: serde_json::Value::Null,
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
