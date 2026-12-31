//! What a run leaves behind when it ends, or is dropped, while a presenter is
//! still answering. The presenter waits at a gate that the test opens, so each
//! test picks the moment.

use super::rewrite_tests::{FIXTURE_PLUGIN, cred, file_of, held, templated, token};
use super::*;
use crate::engine::engine::PluginParts;
use hbuiltins::plugincredential::Helper;
use hplugin::credential::{
    CredentialPresenter, MergeRequest, Merged, PresentRequest, PresenterDecl, Rendered,
};
use std::sync::atomic::{AtomicUsize, Ordering};
use std::time::Duration;
use tokio::sync::watch;

/// Longer than anything here takes. Only a hang reaches it.
pub(super) const BOUND: Duration = Duration::from_secs(30);

/// The call that waits: a presenter's, or a source's
/// ([`source_gate_tests`](super::source_gate_tests)).
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub(super) enum At {
    Present,
    Merge,
    Yields,
    SignIn,
    Probe,
    Login,
    Status,
}

pub(super) struct Gate {
    pub(super) at: At,
    /// Panics once the gate lets it through.
    panics: bool,
    entered: watch::Sender<usize>,
    open: watch::Sender<bool>,
    /// Calls that ended, answered or dropped.
    ended: AtomicUsize,
}

struct CountEnd<'a>(&'a AtomicUsize);

impl Drop for CountEnd<'_> {
    fn drop(&mut self) {
        self.0.fetch_add(1, Ordering::SeqCst);
    }
}

impl Gate {
    pub(super) fn new(at: At, panics: bool) -> Arc<Self> {
        Arc::new(Self {
            at,
            panics,
            entered: watch::Sender::new(0),
            open: watch::Sender::new(false),
            ended: AtomicUsize::new(0),
        })
    }

    pub(super) async fn pass(&self) {
        let _end = CountEnd(&self.ended);
        self.entered.send_modify(|n| *n += 1);
        drop(self.open.subscribe().wait_for(|open| *open).await);
        if self.panics {
            // It never panics at its first poll, even when the gate is open.
            tokio::task::yield_now().await;
            panic!("the gate's panic");
        }
    }

    pub(super) fn set_open(&self, open: bool) {
        self.open.send_replace(open);
    }

    /// Calls that reached the gate so far, and those of them that ended.
    pub(super) fn counts(&self) -> (usize, usize) {
        (*self.entered.borrow(), self.ended.load(Ordering::SeqCst))
    }

    /// Wait until `n` calls have reached the gate in all.
    pub(super) async fn reached(&self, n: usize) {
        let mut entered = self.entered.subscribe();
        tokio::time::timeout(BOUND, entered.wait_for(|got| *got >= n))
            .await
            .expect("a call reaches the gate")
            .expect("the gate lives");
    }
}

/// Renders its token into the file `held` and the merged document
/// `merged`, waiting at its gate first.
struct Gated(Arc<Gate>);

#[async_trait::async_trait]
impl CredentialPresenter for Gated {
    fn name(&self) -> &str {
        "gate"
    }

    fn declaration(&self) -> PresenterDecl {
        PresenterDecl {
            accepts: vec![hplugin::credential::kit::accepts("token", &["token"], true)],
            files: vec!["held".to_string()],
            config_keys: vec!["t".to_string()],
            merged_files: vec!["merged".to_string()],
            ..PresenterDecl::default()
        }
    }

    async fn present(&self, req: &PresentRequest) -> anyhow::Result<Rendered> {
        if self.0.at == At::Present {
            self.0.pass().await;
        }
        let token = hplugin::credential::kit::require(&req.material, &["token"], "token")?;
        Ok(Rendered {
            files: [("held".to_string(), token.as_bytes().to_vec())].into(),
            sections: vec![ConfigSection {
                claims: vec!["c".to_string()],
                entries: vec![("t".to_string(), token.to_string())],
            }],
            ..Rendered::default()
        })
    }

    async fn merge(&self, req: &MergeRequest) -> anyhow::Result<Merged> {
        if self.0.at == At::Merge {
            self.0.pass().await;
        }
        let body: String = req
            .parts
            .iter()
            .flat_map(|p| &p.sections)
            .flat_map(|s| &s.entries)
            .map(|(_, v)| v.as_str())
            .collect();
        Ok(Merged {
            files: [("merged".to_string(), body.into_bytes())].into(),
            ..Merged::default()
        })
    }
}

fn engine(gate: &Arc<Gate>) -> (Arc<Engine>, hcore::fsutil::TempDir) {
    engine_with(Arc::new(Gated(Arc::clone(gate))))
}

/// An engine with `presenter`, registered by the plugin [`FIXTURE_PLUGIN`].
pub(super) fn engine_with(
    presenter: Arc<dyn CredentialPresenter>,
) -> (Arc<Engine>, hcore::fsutil::TempDir) {
    let dir = hcore::fsutil::tempdir().expect("tempdir");
    let _rt = crate::engine::test_rt_enter();
    let mut engine = Engine::new(crate::engine::Config {
        parallelism: None,
        ..crate::engine::Config::for_tests(dir.path())
    })
    .expect("engine");
    engine
        .register_plugin(FIXTURE_PLUGIN, |_| {
            Ok(PluginParts::default().with_presenters(vec![presenter]))
        })
        .expect("register the gated presenter");
    (Arc::new(engine), dir)
}

/// `gated`, presented through the gate.
fn gated_cred() -> ResolvedCredential {
    cred(
        "gated",
        Presentation {
            helper: Some(Helper {
                presenter: format!("{FIXTURE_PLUGIN}.gate"),
                ..Helper::default()
            }),
            ..Presentation::default()
        },
    )
}

type Presenting = tokio::task::JoinHandle<anyhow::Result<CredentialTeardown>>;

/// A run, on its own task, that presents a templated credential, whose file is
/// written at once, and then the gated one.
struct Run {
    rs: Arc<RequestState>,
    /// The run's credential directory.
    root: PathBuf,
    task: Presenting,
    _sandbox: Arc<hcore::fsutil::TempDir>,
    _home: hcore::fsutil::TempDir,
}

fn run(gate: &Arc<Gate>) -> Run {
    let (engine, home) = engine(gate);
    let sandbox = Arc::new(hcore::fsutil::tempdir().expect("sandbox"));
    let rs = engine.new_state();
    let root = credential_dir(sandbox.path());
    let task = tokio::spawn({
        let (rs, sandbox) = (Arc::clone(&rs), Arc::clone(&sandbox));
        async move {
            let creds = held(vec![
                (
                    cred("first", templated(&[("token", "${token}")])),
                    token("s3cret-first", true),
                ),
                (gated_cred(), token("s3cret-gated", true)),
            ]);
            let consumer = crate::engine::cache_test_support::addr("consumer");
            let lease = crate::engine::execute::SandboxLease::Invocation {
                dir: sandbox.path(),
            };
            let presented = engine
                .present_credentials(&rs, &consumer, &[], lease, &creds, None, None)
                .await;
            presented.map(|(_mounts, teardown)| teardown)
        }
    });
    Run {
        rs,
        root,
        task,
        _sandbox: sandbox,
        _home: home,
    }
}

/// Wait until `dir` is removed, then check that nothing creates it again. The
/// wait is needed because the removal of an abandoned run is detached.
async fn gone(dir: &Path) {
    tokio::time::timeout(BOUND, async {
        while dir.exists() {
            tokio::time::sleep(Duration::from_millis(5)).await;
        }
    })
    .await
    .expect("the run's credential files are removed");
    tokio::time::sleep(Duration::from_millis(50)).await;
    assert!(!dir.exists(), "nothing is written after the removal");
}

/// The run is cancelled while the presenter waits, and then the presenter
/// answers. Its answer is not used, no document is written, and the files
/// already written are removed.
#[tokio::test]
async fn a_run_cancelled_while_a_presenter_waits_keeps_nothing() {
    for at in [At::Present, At::Merge] {
        let gate = Gate::new(at, false);
        let run = run(&gate);
        gate.reached(1).await;
        assert!(file_of(&run.root, "first", "token").exists());
        run.rs.ctoken().cancel();
        // Too late: the cancellation is checked before the answer.
        gate.set_open(true);
        let ended = tokio::time::timeout(BOUND, run.task)
            .await
            .expect("a cancelled run does not wait for its presenter")
            .expect("join");
        let err = ended.err().expect("cancelled");
        assert!(hplugin::error::is_cancelled(&err), "{err:#}");
        assert_eq!(*gate.entered.borrow(), gate.ended.load(Ordering::SeqCst));
        gone(&run.root).await;
    }
}

/// The presentation is dropped while the presenter waits. The presenter's call
/// is dropped with it, and the run's teardown removes what was written.
#[tokio::test]
async fn a_presentation_dropped_while_a_presenter_waits_keeps_nothing() {
    for at in [At::Present, At::Merge] {
        let gate = Gate::new(at, false);
        let run = run(&gate);
        gate.reached(1).await;
        assert!(file_of(&run.root, "first", "token").exists());
        run.task.abort();
        assert!(run.task.await.err().expect("aborted").is_cancelled());
        assert_eq!(*gate.entered.borrow(), gate.ended.load(Ordering::SeqCst));
        gate.set_open(true);
        gone(&run.root).await;
    }
}

/// A panic after the presenter was pending fails the presentation. The error
/// names the presenter and carries no material, and the task continues.
#[tokio::test]
async fn a_presenter_that_panics_after_waiting_fails_the_presentation() {
    for at in [At::Present, At::Merge] {
        let gate = Gate::new(at, true);
        let run = run(&gate);
        gate.reached(1).await;
        gate.set_open(true);
        let ended = run.task.await.expect("the task does not panic");
        let msg = format!("{:#}", ended.err().expect("the presenter panicked"));
        assert!(msg.contains("presenter `acme.gate` panicked"), "{msg}");
        assert!(!msg.contains("s3cret"), "{msg}");
        gone(&run.root).await;
    }
}

/// Presenting a credential command's nested credential holds no engine, stops
/// with the command's token, and leaves no file under the store.
#[tokio::test]
async fn a_command_stopped_while_a_presenter_waits_holds_no_engine_and_no_file() {
    for at in [At::Present, At::Merge] {
        let gate = Gate::new(at, false);
        let (engine, _home) = engine(&gate);
        let fe = FlightEngine::of(&engine);
        let weak = Arc::downgrade(&engine);
        let nested = gated_cred();
        let source = nested.def.sources.first().expect("a source").clone();
        let (_, kind) = engine
            .source_component(&source)
            .expect("registered")
            .expect("a component");
        let addr = crate::engine::cache_test_support::addr("cmd");
        let res = Resolution {
            def: Arc::new(nested.def.clone()),
            index: 0,
            key: "cmd".to_owned(),
            nested: vec![NestedDecl {
                addr: nested.addr.clone(),
                under: Chain::for_consumer(&addr),
                key: "k".to_owned(),
                flight_key: "k".to_owned(),
                index: 0,
                kept: None,
                def: Arc::new(nested.def.clone()),
                deferred: BTreeMap::new(),
                memory_only: false,
            }],
            runners: Arc::default(),
            run: SourceRun::Component {
                kind: Arc::clone(kind),
                config: serde_json::Value::Null,
                sign_in: None,
            },
            derived_from: Vec::new().into(),
            memory_only: false,
        };
        let acquired: Vec<Acquired> = held(vec![(nested, token("s3cret-nested", true))])
            .held
            .into_iter()
            .map(|h| h.acquired)
            .collect();
        let token = hcore::hasync::StdCancellationToken::new();
        let presenting_under = fe.store().root().join("acquire");
        let entries =
            |dir: &Path| std::fs::read_dir(dir).map_or(0, |d| d.filter_map(Result::ok).count());
        let command = tokio::spawn({
            let token = token.clone();
            async move {
                let answers = Arc::default();
                let run = CommandRun {
                    fe: &fe,
                    addr: &addr,
                    res: &res,
                    nested: &acquired,
                    answers: &answers,
                    sign_in: false,
                    token: &token,
                };
                let req = CommandRequest {
                    argv: vec!["true".to_owned()],
                    env: Vec::new(),
                    runner: None,
                    timeout: BOUND,
                };
                Engine::run_flight_command(run, &source, req).await
            }
        });
        gate.reached(1).await;
        assert!(entries(&presenting_under) > 0, "presented under the store");
        drop(engine);
        assert!(weak.upgrade().is_none(), "the wait holds the engine");

        token.cancel();
        gate.set_open(true);
        let ended = tokio::time::timeout(BOUND, command)
            .await
            .expect("a stopped command does not wait for the presenter")
            .expect("join");
        let err = ended.expect_err("stopped");
        assert!(hplugin::error::is_cancelled(&err), "{err:#}");
        tokio::time::timeout(BOUND, async {
            while entries(&presenting_under) > 0 {
                tokio::time::sleep(Duration::from_millis(5)).await;
            }
        })
        .await
        .expect("what was presented is removed");
    }
}
