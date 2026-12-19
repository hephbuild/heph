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
    fn yields(&self, _config: &serde_json::Value) -> anyhow::Result<Yield> {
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
            Then::Material => Ok(SourceAcquired::Material(Material {
                fields: [("token".to_owned(), "v".to_owned())].into(),
                files: Default::default(),
                expires_at: None,
            })),
            Then::Fail => anyhow::bail!("the fake source failed"),
            Then::Panic => panic!("the fake source panicked"),
            Then::Hang => std::future::pending().await,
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
