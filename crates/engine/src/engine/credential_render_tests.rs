//! A rewrite of a run's credential files asks its presenters without the
//! files' lock. These tests cover what another rewrite, a teardown and a
//! presenter that never answers do meanwhile. The presenter is held at a gate
//! that the test opens, so each test picks the moment.

use super::gate_tests::{At, Gate, engine_with};
use super::rewrite_tests::{FIXTURE_PLUGIN, cred, file_of, held, token};
use super::*;
use hbuiltins::plugincredential::Helper;
use hplugin::credential::{
    CredentialPresenter, MergeRequest, Merged, PresentRequest, PresenterDecl, Rendered,
};
use parking_lot::Mutex;
use std::time::Duration;

/// The time limit for what must not wait for a held presenter. It is well
/// under [`RENDER_BOUND`], which would end the presenter's call on its own.
const PROMPT: Duration = Duration::from_secs(10);

/// The token [`Shared`] refuses to render.
const REFUSED: &str = "s3cret-refused";

/// `acme.shared`: a file of each credential's own, and one document that
/// every credential of the consumer is merged into, one line each. The call
/// that has the gate waits there when what it must render contains `holds`.
struct Shared {
    gate: Arc<Gate>,
    holds: &'static str,
    /// Every document merged for a rewrite, in the order they were asked for.
    merges: Mutex<Vec<String>>,
    /// Called by each merge of a document that holds `holds`.
    on_merge: Mutex<Option<OnMerge>>,
}

type OnMerge = Arc<dyn Fn() + Send + Sync>;

impl Shared {
    async fn at(&self, call: At, text: &str) {
        if self.gate.at == call && text.contains(self.holds) {
            self.gate.pass().await;
        }
    }
}

#[async_trait::async_trait]
impl CredentialPresenter for Shared {
    fn name(&self) -> &str {
        "shared"
    }

    fn declaration(&self) -> PresenterDecl {
        PresenterDecl {
            accepts: vec![hplugin::credential::kit::accepts("token", &["token"], true)],
            files: vec!["own".to_string()],
            config_keys: vec!["t".to_string()],
            merged_files: vec!["merged".to_string()],
            ..PresenterDecl::default()
        }
    }

    async fn present(&self, req: &PresentRequest) -> anyhow::Result<Rendered> {
        let token = hplugin::credential::kit::require(&req.material, &["token"], "token")?;
        self.at(At::Present, token).await;
        anyhow::ensure!(token != REFUSED, "this token is refused");
        Ok(Rendered {
            files: [("own".to_string(), token.as_bytes().to_vec())].into(),
            sections: vec![ConfigSection {
                claims: vec![req.credential.clone()],
                entries: vec![("t".to_string(), token.to_string())],
            }],
            ..Rendered::default()
        })
    }

    async fn merge(&self, req: &MergeRequest) -> anyhow::Result<Merged> {
        let doc: Vec<&str> = req
            .parts
            .iter()
            .flat_map(|p| &p.sections)
            .flat_map(|s| &s.entries)
            .map(|(_, token)| token.as_str())
            .collect();
        let doc = doc.join("\n");
        self.merges.lock().push(doc.clone());
        self.at(At::Merge, &doc).await;
        let on_merge = self.on_merge.lock().clone();
        if let Some(on_merge) = on_merge.filter(|_| doc.contains(self.holds)) {
            on_merge();
        }
        Ok(Merged {
            files: [("merged".to_string(), doc.into_bytes())].into(),
            ..Merged::default()
        })
    }
}

/// A run with `//auth:a` and `//auth:b` presented through [`Shared`], whose
/// tokens are `s3cret-a-0` and `s3cret-b-0`.
struct Harness {
    presenter: Arc<Shared>,
    files: Arc<RunFiles>,
    /// [`RunFiles::rewritable`].
    rewritable: Vec<(usize, String)>,
    teardown: Option<CredentialTeardown>,
    /// The run's credential directory.
    root: PathBuf,
    /// The renames that put a file in place, by file name.
    renames: Arc<Mutex<Vec<String>>>,
    _engine: Arc<Engine>,
    _sandbox: hcore::fsutil::TempDir,
    _home: hcore::fsutil::TempDir,
}

/// A failed test must leave no thread that waits at the gate or merges
/// without end: the runtime's shutdown would wait for it.
impl Drop for Harness {
    fn drop(&mut self) {
        self.presenter.gate.set_open(true);
        *self.presenter.on_merge.lock() = None;
    }
}

type Rewrite = tokio::task::JoinHandle<anyhow::Result<FilesWritten>>;

impl Harness {
    async fn new(at: At, holds: &'static str) -> Self {
        let presenter = Arc::new(Shared {
            gate: Gate::new(at, false),
            holds,
            merges: Mutex::default(),
            on_merge: Mutex::default(),
        });
        let (engine, home) = engine_with(Arc::clone(&presenter) as Arc<dyn CredentialPresenter>);
        let sandbox = hcore::fsutil::tempdir().expect("sandbox");
        let shared = |name: &str| {
            cred(
                name,
                Presentation {
                    helper: Some(Helper {
                        presenter: format!("{FIXTURE_PLUGIN}.shared"),
                        ..Helper::default()
                    }),
                    ..Presentation::default()
                },
            )
        };
        let creds = held(vec![
            (shared("a"), token("s3cret-a-0", true)),
            (shared("b"), token("s3cret-b-0", true)),
        ]);
        let (_mounts, teardown) = engine
            .present_credentials(
                &engine.new_state(),
                &crate::engine::cache_test_support::addr("consumer"),
                &[],
                crate::engine::execute::SandboxLease::Invocation {
                    dir: sandbox.path(),
                },
                &creds,
                None,
                None,
            )
            .await
            .expect("present");
        let files = Arc::clone(teardown.files().expect("rewritable"));
        let renames = Arc::<Mutex<Vec<String>>>::default();
        files.set_before_rename({
            let renames = Arc::clone(&renames);
            move |path| {
                let name = path.file_name().expect("a file").to_string_lossy();
                renames.lock().push(name.into_owned());
                Ok(())
            }
        });
        presenter.merges.lock().clear();
        Self {
            presenter,
            rewritable: files.rewritable(),
            files,
            teardown: Some(teardown),
            root: credential_dir(sandbox.path()),
            renames,
            _engine: engine,
            _sandbox: sandbox,
            _home: home,
        }
    }

    fn gate(&self) -> &Gate {
        &self.presenter.gate
    }

    /// `//auth:<name>`'s index in the run's files.
    fn index(&self, name: &str) -> usize {
        let name = format!("//auth:{name}");
        self.rewritable
            .iter()
            .find_map(|(i, c)| (*c == name).then_some(*i))
            .expect("rewritable")
    }

    /// Start rewriting `//auth:<name>`'s files for the token `value`.
    fn rewrite(&self, name: &str, value: &str) -> Rewrite {
        let index = self.index(name);
        let (files, material) = (Arc::clone(&self.files), token(value, true));
        tokio::spawn(async move { files.rerender(index, material).await })
    }

    /// The file `//auth:<name>` has of its own.
    fn own(&self, name: &str) -> String {
        std::fs::read_to_string(file_of(&self.root, name, "own")).expect("the file is there")
    }

    fn merged(&self) -> String {
        std::fs::read_to_string(self.root.join("merged")).expect("the document is there")
    }

    fn merged_renames(&self) -> usize {
        self.renames
            .lock()
            .iter()
            .filter(|n| *n == "merged")
            .count()
    }
}

/// `rewrite`'s end, while some presenter is held.
async fn promptly(rewrite: Rewrite, what: &str) -> anyhow::Result<FilesWritten> {
    tokio::time::timeout(PROMPT, rewrite)
        .await
        .unwrap_or_else(|_| panic!("{what} waits for a presenter"))
        .expect("join")
}

/// The files `written` replaced, by name; it must have come before any
/// teardown.
fn replaced(written: anyhow::Result<FilesWritten>) -> Vec<String> {
    match written.expect("rewritten") {
        FilesWritten::Written { replaced, .. } => replaced
            .iter()
            .map(|p| {
                p.file_name()
                    .expect("a file")
                    .to_string_lossy()
                    .into_owned()
            })
            .collect(),
        FilesWritten::Closed => panic!("nothing closed the files"),
    }
}

/// While `a`'s presenter waits, `b` is rewritten. `a`'s document is then
/// merged from `b`'s new section and never written with its old one, though
/// nothing of `a`'s own changed. The document is written once.
#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn a_document_whose_neighbour_changed_meanwhile_is_merged_again() {
    for (at, merges_of_a) in [(At::Present, 1), (At::Merge, 2)] {
        let h = Harness::new(at, "s3cret-a-1").await;
        let a = h.rewrite("a", "s3cret-a-1");
        h.gate().reached(1).await;
        assert_eq!(h.merged(), "s3cret-a-0\ns3cret-b-0");

        let b = promptly(h.rewrite("b", "s3cret-b-1"), "another credential's rewrite").await;
        assert_eq!(replaced(b), ["own", "merged"], "{at:?}");
        assert_eq!(h.merged(), "s3cret-a-0\ns3cret-b-1", "{at:?}");
        assert_eq!(h.own("a"), "s3cret-a-0", "{at:?}: nothing of `a` yet");

        h.gate().set_open(true);
        assert_eq!(replaced(a.await.expect("join")), ["own", "merged"]);
        assert_eq!(h.merged(), "s3cret-a-1\ns3cret-b-1", "{at:?}");
        assert_eq!(
            (h.own("a"), h.own("b")),
            ("s3cret-a-1".into(), "s3cret-b-1".into())
        );
        assert_eq!(h.merged_renames(), 2, "{at:?}: once for each rewrite");
        let merges = h.presenter.merges.lock().clone();
        assert_eq!(
            merges.iter().filter(|m| m.contains("s3cret-a-1")).count(),
            merges_of_a,
            "{at:?}: {merges:?}"
        );
    }
}

/// When the run ends while a presenter is asked, teardown does not wait for
/// it. The call is dropped, nothing of the rewrite is written, and no
/// presenter is asked afterwards.
#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn teardown_does_not_wait_for_a_presenter() {
    for at in [At::Present, At::Merge] {
        let mut h = Harness::new(at, "s3cret-a-1").await;
        let rewrite = h.rewrite("a", "s3cret-a-1");
        h.gate().reached(1).await;

        let teardown = h.teardown.take().expect("not closed yet");
        tokio::time::timeout(PROMPT, teardown.close())
            .await
            .unwrap_or_else(|_| panic!("{at:?}: teardown waits for a presenter"));
        assert!(!h.root.exists(), "{at:?}");
        let ended = promptly(rewrite, "a closed run's rewrite").await;
        assert_eq!(ended.expect("no failure"), FilesWritten::Closed, "{at:?}");
        assert_eq!(h.gate().counts(), (1, 1), "{at:?}: the call is dropped");

        let merges = h.presenter.merges.lock().len();
        assert_eq!(merges, usize::from(at == At::Merge), "{at:?}");
        h.gate().set_open(true);
        let late = h.rewrite("a", "s3cret-a-1").await.expect("join");
        assert_eq!(late.expect("no failure"), FilesWritten::Closed, "{at:?}");
        assert_eq!(h.gate().counts(), (1, 1), "{at:?}: nothing starts");
        assert_eq!(h.presenter.merges.lock().len(), merges, "{at:?}");
        assert!(h.renames.lock().is_empty() && !h.root.exists(), "{at:?}");
    }
}

/// A presenter that never answers fails its rewrite at the bound, with the
/// same result as a presenter that fails. The old files stay, the error names
/// the presenter and holds no material, and the next rewrite does not wait.
#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn a_presenter_that_never_answers_fails_the_rewrite() {
    for at in [At::Present, At::Merge] {
        let h = Harness::new(at, "s3cret-a-1").await;
        h.files.set_render_bound(Duration::from_millis(50));
        let rewrite = h.rewrite("a", "s3cret-a-1");
        let err = promptly(rewrite, "the rewrite itself")
            .await
            .expect_err("the presenter never answered");
        let failed = err.downcast_ref::<RenderFailed>().expect("typed");
        assert_eq!(failed.presenter, "acme.shared");
        let msg = format!("{err:#}");
        assert!(msg.contains("did not answer within"), "{msg}");
        assert!(!msg.contains("s3cret"), "{msg}");
        assert_eq!(h.gate().counts(), (1, 1), "{at:?}: the call is dropped");
        assert_eq!(h.own("a"), "s3cret-a-0", "{at:?}");
        assert_eq!(h.merged(), "s3cret-a-0\ns3cret-b-0", "{at:?}");

        h.gate().set_open(true);
        h.files.set_render_bound(RENDER_BOUND);
        let again = h.rewrite("a", "s3cret-a-1").await.expect("join");
        assert_eq!(replaced(again), ["own", "merged"], "{at:?}");
        assert_eq!(h.merged(), "s3cret-a-1\ns3cret-b-0", "{at:?}");
    }
}

/// A rewrite goes on by itself when its caller stops waiting. If a rewrite
/// with newer material overtakes it, it writes nothing: old material never
/// replaces new. A rewrite that failed overtakes nothing.
#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn an_overtaken_rewrite_writes_nothing() {
    for at in [At::Present, At::Merge] {
        let h = Harness::new(at, "s3cret-a-1").await;
        let old = h.rewrite("a", "s3cret-a-1");
        h.gate().reached(1).await;
        let new = promptly(h.rewrite("a", "s3cret-a-2"), "a newer rewrite").await;
        assert_eq!(replaced(new), ["own", "merged"], "{at:?}");
        h.gate().set_open(true);
        assert!(replaced(old.await.expect("join")).is_empty(), "{at:?}");
        assert_eq!(h.own("a"), "s3cret-a-2", "{at:?}");
        assert_eq!(h.merged(), "s3cret-a-2\ns3cret-b-0", "{at:?}");

        let h = Harness::new(at, "s3cret-a-1").await;
        let old = h.rewrite("a", "s3cret-a-1");
        h.gate().reached(1).await;
        promptly(h.rewrite("a", REFUSED), "a newer rewrite")
            .await
            .expect_err("refused");
        h.gate().set_open(true);
        assert_eq!(replaced(old.await.expect("join")), ["own", "merged"]);
        assert_eq!(h.own("a"), "s3cret-a-1", "{at:?}");
        assert_eq!(h.merged(), "s3cret-a-1\ns3cret-b-0", "{at:?}");
    }
}

/// Each time `a`'s document is merged, a rewrite of `b` is written first, so
/// what `a` merged is outdated again. Both rewrites end. `b` is written every
/// time. `a` is written with `b`'s last section once `b` stops changing, or
/// fails after [`MERGE_ROUNDS`] more merges. No presenter caused that
/// failure, so the run tries the files again after the floor, and then they
/// are written.
#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn rewrites_that_keep_changing_under_each_other_end() {
    for (rewrites_of_b, lands) in [(3, true), (MERGE_ROUNDS, true), (usize::MAX, false)] {
        // No call waits at this gate.
        let h = Harness::new(At::Yields, "s3cret-a-1").await;
        let landed = Arc::new(std::sync::atomic::AtomicUsize::new(0));
        *h.presenter.on_merge.lock() = Some(Arc::new({
            let (files, b) = (Arc::downgrade(&h.files), h.index("b"));
            let landed = Arc::clone(&landed);
            move || {
                let n = landed.load(std::sync::atomic::Ordering::SeqCst) + 1;
                if n > rewrites_of_b {
                    return;
                }
                let files = files.upgrade().expect("the run lives");
                // On the rewrite's own thread, inside its presenter's call.
                let b = files.rerender_blocking(b, &token(&format!("s3cret-b-{n}"), true));
                assert_eq!(replaced(b), ["own", "merged"]);
                landed.store(n, std::sync::atomic::Ordering::SeqCst);
            }
        }));
        let a = tokio::time::timeout(PROMPT, h.rewrite("a", "s3cret-a-1"))
            .await
            .expect("two rewrites keep each other going")
            .expect("join");
        let b = landed.load(std::sync::atomic::Ordering::SeqCst);
        let merges = h.presenter.merges.lock().clone();
        let of_a = merges.iter().filter(|m| m.contains("s3cret-a-1")).count();
        assert_eq!(h.own("b"), format!("s3cret-b-{b}"));
        if lands {
            assert_eq!(replaced(a), ["own", "merged"]);
            assert_eq!((b, of_a), (rewrites_of_b, rewrites_of_b + 1), "{merges:?}");
        } else {
            let err = a.expect_err("`b` never keeps still");
            assert!(err.downcast_ref::<RenderFailed>().is_none(), "{err:#}");
            let msg = format!("{err:#}");
            assert!(msg.contains("//auth:a") && !msg.contains("s3cret"), "{msg}");
            assert_eq!((b, of_a), (MERGE_ROUNDS + 1, MERGE_ROUNDS + 1));
            assert_eq!(h.own("a"), "s3cret-a-0", "nothing of `a` is written");
            assert_eq!(h.merged(), format!("s3cret-a-0\ns3cret-b-{b}"));

            *h.presenter.on_merge.lock() = None;
            let again = h.rewrite("a", "s3cret-a-1").await.expect("join");
            assert_eq!(replaced(again), ["own", "merged"]);
        }
        assert_eq!(h.own("a"), "s3cret-a-1");
        assert_eq!(h.merged(), format!("s3cret-a-1\ns3cret-b-{b}"));
    }
}

/// Ending a run first drops the presenter call that its rewrite waits for,
/// and then queues the files' removal on the blocking pool. The rewrites of
/// other runs may hold every thread of that pool.
#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn an_ending_run_drops_its_presenter_before_the_removal() {
    // Dropped after the harness, which opens the gate: a removal is never
    // skipped, and would wait for a rewrite that did not end.
    let removal;
    let mut h = Harness::new(At::Present, "s3cret-a-1").await;
    let rewrite = h.rewrite("a", "s3cret-a-1");
    h.gate().reached(1).await;

    removal = h.teardown.as_mut().expect("not closed yet").stop();
    let ended = promptly(rewrite, "an ending run's rewrite").await;
    assert_eq!(ended.expect("no failure"), FilesWritten::Closed);
    assert_eq!(h.gate().counts(), (1, 1), "the call is dropped");
    assert_eq!(h.own("a"), "s3cret-a-0", "and nothing is written");
    removal.finish();
    assert!(!h.root.exists());
}
