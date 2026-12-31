//! What a panic and a cancel do to each call of a source inside heph. The
//! source waits at a gate that the test opens, so each test picks the moment.

use super::gate_tests::{At, BOUND, Gate};
use super::keys_golden::{map, s};
use super::*;
use crate::engine::cache_test_support::addr;
use crate::engine::engine::PluginParts;
use crate::engine::sign_in_fixture::ScriptedTerminal;
use hcore::htvalue::Value;
use hplugin::credential::source::{
    LoginContext, LoginRequest, MaterialKindDecl, SessionStatus, SignIn, SignInDecl, SignInReport,
    SignInStatus,
};
use std::time::Duration;

/// How soon a cancelled run has to end. It is well under [`PROBE_BOUND`],
/// because that bound ends a wait without any cancel.
const CANCEL_BOUND: Duration = Duration::from_secs(10);

/// `acme.held`: a source that signs in itself and waits at its gate in one
/// of its calls. Its sign-in writes nothing, so it leaves only a generation.
struct Held(Arc<Gate>);

impl Held {
    async fn at(&self, call: At) {
        if self.0.at == call {
            self.0.pass().await;
        }
    }
}

#[async_trait::async_trait]
impl CredentialSource for Held {
    fn name(&self) -> &str {
        "held"
    }

    async fn yields(
        &self,
        _config: &serde_json::Value,
        _kinds: &[MaterialKindDecl],
    ) -> anyhow::Result<Yield> {
        self.at(At::Yields).await;
        Ok(Yield::Fields(["token".to_owned()].into()))
    }

    async fn probe(
        &self,
        _ctx: &dyn SourceContext,
        _config: &serde_json::Value,
    ) -> anyhow::Result<ProbeOutcome> {
        self.at(At::Probe).await;
        Ok(ProbeOutcome::Applies)
    }

    async fn acquire(
        &self,
        _ctx: &dyn SourceContext,
        _config: &serde_json::Value,
    ) -> anyhow::Result<SourceAcquired> {
        Ok(SourceAcquired::Material(Material {
            fields: [("token".to_owned(), "t".to_owned())].into(),
            ..Material::default()
        }))
    }

    fn sign_in(&self) -> Option<&dyn SignIn> {
        Some(self)
    }
}

#[async_trait::async_trait]
impl SignIn for Held {
    async fn decl(&self, _config: &serde_json::Value) -> anyhow::Result<SignInDecl> {
        self.at(At::SignIn).await;
        Ok(SignInDecl {
            state: vec!["s".to_owned()],
            pass_env: Vec::new(),
            scopes: Vec::new(),
        })
    }

    async fn login(
        &self,
        _ctx: &dyn LoginContext,
        _config: &serde_json::Value,
        _req: LoginRequest,
    ) -> anyhow::Result<SignInReport> {
        self.at(At::Login).await;
        Ok(SignInReport {
            subject: "held".to_owned(),
            selections: Vec::new(),
            session_expires: None,
            refreshable: true,
            token_expires: None,
        })
    }

    async fn status(
        &self,
        _ctx: &dyn SourceContext,
        _config: &serde_json::Value,
    ) -> anyhow::Result<SignInStatus> {
        self.at(At::Status).await;
        Ok(SignInStatus {
            subject: "held".to_owned(),
            choices: Vec::new(),
            session: SessionStatus {
                subject: "held".to_owned(),
                token_expires: None,
                session_expires: None,
                refreshable: true,
            },
        })
    }
}

/// An engine with [`Held`], and `//c` declared with it, then with a source
/// that applies wherever a test runs.
struct Harness {
    engine: Arc<Engine>,
    gate: Arc<Gate>,
    addr: Addr,
    def: Arc<CredentialDef>,
    _dir: hcore::fsutil::TempDir,
}

impl Harness {
    fn new(at: At, panics: bool) -> Self {
        let gate = Gate::new(at, panics);
        let dir = hcore::fsutil::tempdir().expect("tempdir");
        let _rt = crate::engine::test_rt_enter();
        let mut engine = Engine::new(crate::engine::Config::for_tests(dir.path())).expect("engine");
        let source = Arc::new(Held(Arc::clone(&gate)));
        engine
            .register_plugin("acme", |_| {
                Ok(PluginParts::default().with_sources(vec![source]))
            })
            .expect("register the held source");
        let addr = addr("c");
        let spec = hplugin::provider::TargetSpec {
            addr: addr.clone(),
            driver: DRIVER_NAME.to_string(),
            config: [
                (
                    "sources".to_string(),
                    Value::List(vec![
                        map(&[("kind", s("acme.held")), ("config", map(&[]))]),
                        // `PATH` is set wherever the test runs.
                        super::keys_golden::call(
                            "env",
                            vec![],
                            &[("fields", map(&[("token", s("PATH"))]))],
                        ),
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
        Self {
            engine: Arc::new(engine),
            gate,
            addr,
            def,
            _dir: dir,
        }
    }

    async fn login(&self, reauth: bool) -> anyhow::Result<SourceLogin> {
        tokio::time::timeout(
            BOUND,
            self.engine.run_source_login(
                &self.engine.new_state(),
                &self.addr,
                &self.def,
                0,
                LoginRequest {
                    reauth,
                    rechoose: false,
                },
                &ScriptedTerminal::none(),
            ),
        )
        .await
        .expect("the sign-in ends")
    }

    fn source(&self) -> &SourceDecl {
        self.def.sources.first().expect("the held source")
    }

    /// The result of a command of the source: `sh` runs `script`, and is
    /// stopped by `token` or at `timeout`.
    async fn command(
        &self,
        token: &hcore::hasync::StdCancellationToken,
        sign_in: bool,
        script: &str,
        timeout: Duration,
    ) -> anyhow::Result<Vec<u8>> {
        let source = self.source();
        let (_, kind) = self
            .engine
            .source_component(source)?
            .expect("the held component");
        let res = Resolution {
            def: Arc::clone(&self.def),
            index: 0,
            key: "cmd".to_owned(),
            nested: Vec::new(),
            runners: Arc::default(),
            run: SourceRun::Component {
                kind: Arc::clone(kind),
                config: serde_json::Value::Null,
                sign_in: None,
            },
            derived_from: Vec::new().into(),
            memory_only: false,
        };
        let (fe, answers) = (FlightEngine::of(&self.engine), Arc::default());
        let run = CommandRun {
            fe: &fe,
            addr: &self.addr,
            res: &res,
            nested: &[],
            answers: &answers,
            sign_in,
            token,
        };
        let req = CommandRequest {
            argv: ["sh", "-c", script].map(str::to_owned).to_vec(),
            env: Vec::new(),
            runner: None,
            timeout,
        };
        tokio::time::timeout(BOUND, Engine::run_flight_command(run, source, req))
            .await
            .expect("the command ends")
    }

    /// Make the engine, for the run `rs`, do what reaches the call that the
    /// gate is in.
    fn ask(&self, rs: &Arc<RequestState>) -> tokio::task::JoinHandle<anyhow::Result<()>> {
        let (engine, rs, addr, def, at) = (
            Arc::clone(&self.engine),
            Arc::clone(rs),
            self.addr.clone(),
            Arc::clone(&self.def),
            self.gate.at,
        );
        tokio::spawn(async move {
            let source = def.sources.first().expect("the held source");
            match at {
                At::Yields => {
                    engine.source_kinds(&rs, &addr, &def, source).await?;
                }
                At::SignIn => {
                    engine.source_sign_in(&rs, source).await?;
                }
                At::Probe => {
                    engine.walk_chain(&rs, &addr, &def).await?;
                }
                At::Status => {
                    engine.sign_in_status(&rs, &addr, source).await?;
                }
                other => panic!("no question of a run reaches {other:?}"),
            }
            Ok(())
        })
    }
}

/// When a source panics after its call was pending, the call fails with an
/// error that names the source. In a probe it is a skip, as any probe's error
/// is.
#[tokio::test]
async fn a_source_that_panics_after_waiting_fails_the_call() {
    let named = "credential source `acme.held` panicked";

    for at in [At::Yields, At::SignIn] {
        let h = Harness::new(at, true);
        h.gate.set_open(true);
        let checked = h.engine.check_declared_kinds(&h.addr, &h.def).await;
        let err = checked.expect_err("the question panicked");
        assert!(format!("{err:#}").contains(named), "{at:?}: {err:#}");
    }

    let h = Harness::new(At::Probe, true);
    h.gate.set_open(true);
    h.login(false).await.expect("signed in");
    let walk = h
        .engine
        .walk_chain(&h.engine.new_state(), &h.addr, &h.def)
        .await
        .expect("a probe's panic skips its source");
    let skipped: Vec<Option<&str>> = walk.iter().map(|s| s.skipped.as_deref()).collect();
    assert_eq!(skipped, [Some(named), None]);

    let h = Harness::new(At::Status, true);
    h.gate.set_open(true);
    h.login(false).await.expect("signed in");
    let err = h
        .engine
        .sign_in_status(&h.engine.new_state(), &h.addr, h.source())
        .await
        .expect_err("the status panicked");
    assert!(format!("{err:#}").contains(named), "{err:#}");

    // A sign-in that panics releases its state's lock, so the next one does
    // not wait. That one is forced, so that it skips the re-check.
    let h = Harness::new(At::Login, true);
    h.gate.set_open(true);
    for reauth in [false, true] {
        let err = h.login(reauth).await.expect_err("the login panicked");
        assert!(format!("{err:#}").contains(named), "{err:#}");
    }
}

/// When a run is cancelled while a source still answers, the run ends there
/// and the call is dropped. Nothing asks the source again, not even a later
/// question of the same run.
#[tokio::test]
async fn a_cancelled_run_stops_waiting_for_a_source() {
    for at in [At::Yields, At::SignIn, At::Probe, At::Status] {
        let h = Harness::new(at, false);
        if matches!(at, At::Probe | At::Status) {
            // A source that is signed out gets neither call.
            h.gate.set_open(true);
            h.login(false).await.expect("signed in");
            h.gate.set_open(false);
        }
        let (before, ended) = h.gate.counts();
        assert_eq!(before, ended, "{at:?}: the sign-in left nothing waiting");
        let once = (before + 1, before + 1);

        let rs = h.engine.new_state();
        let waits = h.ask(&rs);
        h.gate.reached(before + 1).await;
        rs.ctoken().cancel();
        let ended = tokio::time::timeout(CANCEL_BOUND, waits)
            .await
            .unwrap_or_else(|_| panic!("{at:?}: a cancelled run waits for its source"))
            .expect("join");
        let err = ended.expect_err("cancelled");
        assert!(hplugin::error::is_cancelled(&err), "{at:?}: {err:#}");
        assert_eq!(h.gate.counts(), once, "{at:?}");

        let err = h.ask(&rs).await.expect("join").expect_err("cancelled");
        assert!(hplugin::error::is_cancelled(&err), "{at:?}: {err:#}");
        assert_eq!(h.gate.counts(), once, "{at:?}: nothing starts");
    }
}

/// When heph stops a command because its run is cancelled, the error has the
/// type of a cancel. A login ended by Ctrl-C exits 130 because of that. A
/// command that exceeds its own time limit, or fails by itself, stays a
/// failure.
#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn a_command_stopped_by_a_cancel_is_a_cancel() {
    let h = Harness::new(At::Merge, false);
    for sign_in in [false, true] {
        let begun = h._dir.path().join(format!("begun-{sign_in}"));
        let script = format!("touch '{}'; exec sleep 600", begun.display());
        let token = hcore::hasync::StdCancellationToken::new();
        // On a task of its own: on macOS the command's wait holds its thread.
        let cancel = tokio::spawn(enclose::enclose!((token) async move {
            while !begun.exists() {
                tokio::time::sleep(Duration::from_millis(5)).await;
            }
            token.cancel();
        }));
        let ended = h.command(&token, sign_in, &script, BOUND).await;
        cancel.await.expect("the cancel");
        let err = ended.expect_err("stopped");
        assert!(hplugin::error::is_cancelled(&err), "{sign_in}: {err:#}");
        assert_eq!(format!("{err:#}"), "run sh: cancelled");

        let live = hcore::hasync::StdCancellationToken::new();
        let soon = Duration::from_millis(100);
        for (script, timeout, exit) in [
            ("exec sleep 600", soon, CommandExit::TimedOut(soon)),
            ("exit 3", BOUND, CommandExit::Code(3)),
            ("kill -TERM $$", BOUND, CommandExit::Signal(libc::SIGTERM)),
        ] {
            let ended = h.command(&live, sign_in, script, timeout).await;
            let err = ended.expect_err(script);
            assert!(!hplugin::error::is_cancelled(&err), "{script}: {err:#}");
            let failed = err.downcast_ref::<CommandFailedError>().expect(script);
            assert_eq!(failed.exit, exit, "{script}");
        }
    }
}

/// The user's Ctrl-C reaches both a sign-in's command and heph, and may end
/// the command before heph has cancelled anything. That is a cancelled login,
/// as with a command that has the terminal. Outside a sign-in it is an exit
/// like any other: the run's own token says whether it was cancelled.
#[tokio::test]
async fn a_sign_ins_command_ended_by_ctrl_c_is_a_cancel() {
    // Where the tests are a shell's background job, SIGINT is ignored, and a command inherits that.
    // heph listens for Ctrl-C, which gives its commands the default again, so the test does too.
    let _ctrl_c = tokio::signal::unix::signal(tokio::signal::unix::SignalKind::interrupt())
        .expect("listen for SIGINT");
    let h = Harness::new(At::Merge, false);
    let live = hcore::hasync::StdCancellationToken::new();
    for script in ["kill -INT $$", "exit 130"] {
        for sign_in in [false, true] {
            let ended = h.command(&live, sign_in, script, BOUND).await;
            let err = ended.expect_err(script);
            let cancelled = hplugin::error::is_cancelled(&err);
            assert_eq!(cancelled, sign_in, "{script}: {err:#}");
        }
    }
}

/// Two runs that want one source's sign-in at the same time ask it once. When
/// the run that asked is cancelled, the other one asks. Every later reader
/// gets its answer, a cancelled run too.
#[tokio::test]
async fn concurrent_runs_ask_for_a_sign_in_once() {
    let h = Harness::new(At::SignIn, false);
    let (first, second) = (h.engine.new_state(), h.engine.new_state());
    let first_waits = h.ask(&first);
    h.gate.reached(1).await;
    let mut second_waits = h.ask(&second);
    tokio::time::timeout(Duration::from_millis(50), &mut second_waits)
        .await
        .expect_err("the second run waits");
    assert_eq!(h.gate.counts(), (1, 0), "on the question already asked");
    assert!(!h.engine.known_sign_in(h.source()), "not answered yet");

    first.ctoken().cancel();
    let err = first_waits.await.expect("join").expect_err("cancelled");
    assert!(hplugin::error::is_cancelled(&err), "{err:#}");
    h.gate.reached(2).await;
    h.gate.set_open(true);
    second_waits.await.expect("join").expect("answered");
    assert!(h.engine.known_sign_in(h.source()));
    h.ask(&first).await.expect("join").expect("already known");
    assert_eq!(h.gate.counts(), (2, 2));
}
