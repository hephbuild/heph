//! A plugin's credential source: how it obtains a credential, and what it asks heph while it does.

use super::*;
use hplugin::credential::Material;
use hplugin::credential::source::{
    Acquired, CommandOutput, CommandRequest, CredentialSource, EnvLookup, HostRefusal,
    MaterialKindDecl, ProbeOutcome, SourceContext, Yield,
};
use serde_json::{Value as Json, json};
use std::sync::atomic::{AtomicUsize, Ordering};

/// What happens to a question that the source asks heph.
pub(super) enum Answers {
    /// It is answered.
    Well,
    /// It fails, as a command may.
    Fails,
    /// It fails with this text.
    Quotes(&'static str),
    /// The user stops it, as with Ctrl-C.
    Stops,
    /// heph refuses it.
    Refuses,
    /// Nobody answers it.
    Never,
    /// It is answered once as many questions are open as the barrier waits for.
    Together(tokio::sync::Barrier),
}

/// The questions. Each has its arguments, the text that [`Heph`] records for it, and the answer that the
/// source gets.
pub(super) fn questions() -> [(Json, String, &'static str); 11] {
    let command = r#"runs ["tool", "--now"] [("K", "v")]"#;
    let runs = |rest| format!("{command} {rest}");
    let q = |asks: Json, heph: &str, answer| (asks, heph.to_owned(), answer);
    [
        q(json!(["resolves", "tool"]), "resolves tool None", "None"),
        q(
            json!(["resolves", "ls", "//r"]),
            r#"resolves ls Some("//r")"#,
            r#"Some("no ls")"#,
        ),
        q(json!(["run_command", "tool"]), &runs("None 1.5s"), SECRET),
        q(
            json!(["run_command", "tool", "//r"]),
            &runs(r#"Some("//r") 1.5s"#),
            SECRET,
        ),
        q(json!(["state_read", "none"]), "reads none", "None"),
        q(
            json!(["state_read", "there"]),
            "reads there",
            "Some([255, 0])",
        ),
        q(
            json!(["state_write", "a/b", "é"]),
            "writes a/b [195, 169]",
            "()",
        ),
        q(json!(["state_write", "a", ""]), "writes a []", "()"),
        q(json!(["state_remove", "a"]), "removes a", "()"),
        q(
            json!(["choice", "role", "s"]),
            "choice role s",
            r#"Some("ops")"#,
        ),
        q(json!(["choice", "other", ""]), "choice other ", "None"),
    ]
}

/// Counts a question as open until it is dropped. In heph, that drop ends a command.
struct Open<'h>(&'h AtomicUsize);

impl Drop for Open<'_> {
    fn drop(&mut self) {
        self.0.fetch_sub(1, Ordering::SeqCst);
    }
}

/// Takes the place of heph for the questions of a source.
pub(super) struct Heph {
    answers: Answers,
    state_dir: Option<PathBuf>,
    kinds: Vec<MaterialKindDecl>,
    /// The questions that were asked, with their arguments.
    asked: Mutex<Vec<String>>,
    open: AtomicUsize,
}

impl Heph {
    pub(super) fn open(&self) -> usize {
        self.open.load(Ordering::SeqCst)
    }

    /// Waits until a question is open.
    pub(super) async fn is_asked(&self) {
        while self.open() == 0 {
            tokio::time::sleep(Duration::from_millis(1)).await;
        }
    }

    pub(super) fn was_asked(&self) -> Vec<String> {
        std::mem::take(&mut self.asked.lock().expect("the questions"))
    }

    pub(super) fn new(answers: Answers) -> Self {
        Self {
            answers,
            state_dir: Some("/state/x".into()),
            kinds: vec![MaterialKindDecl::new("bearer", &["token"], &["user"])],
            asked: Mutex::default(),
            open: AtomicUsize::new(0),
        }
    }

    pub(super) async fn asked(&self, question: String) -> anyhow::Result<()> {
        self.asked.lock().expect("the questions").push(question);
        self.open.fetch_add(1, Ordering::SeqCst);
        let _open = Open(&self.open);
        // heph's own answers take time too.
        tokio::time::sleep(Duration::from_millis(1)).await;
        match &self.answers {
            Answers::Well => {}
            Answers::Fails => {
                let exited = ProcessFailed::new("exit status: 7", Some(Exit::Code(7)));
                return Err(anyhow::Error::new(exited).context("the tool said no"));
            }
            Answers::Quotes(text) => return Err(anyhow::Error::msg(*text)),
            Answers::Stops => return Err(CancelledError.into()),
            Answers::Refuses => {
                let reason = "not this one".to_owned();
                return Err(HostRefusal::State { reason }.into());
            }
            Answers::Never => std::future::pending().await,
            Answers::Together(all) => {
                all.wait().await;
            }
        }
        Ok(())
    }
}

#[async_trait::async_trait]
impl SourceContext for Heph {
    fn root(&self) -> &Path {
        Path::new("/not/asked")
    }

    fn env_lookup(&self) -> Arc<dyn EnvLookup> {
        Arc::new(|name: &str| (name == "TOKEN").then(|| SECRET.to_owned()))
    }

    fn kinds(&self) -> &[MaterialKindDecl] {
        &self.kinds
    }

    async fn resolves(
        &self,
        program: &str,
        runner: Option<&str>,
    ) -> anyhow::Result<Option<String>> {
        self.asked(format!("resolves {program} {runner:?}")).await?;
        Ok((program != "tool").then(|| format!("no {program}")))
    }

    async fn run_command(&self, req: CommandRequest) -> anyhow::Result<CommandOutput> {
        hides(&format!("{req:?}"));
        let CommandRequest {
            argv,
            env,
            runner,
            timeout,
        } = req;
        self.asked(format!("runs {argv:?} {env:?} {runner:?} {timeout:?}"))
            .await?;
        let mut stdout = Vec::from(SECRET);
        if argv.iter().any(|arg| arg == "binary") {
            stdout.push(0xff);
        }
        let output = CommandOutput { stdout };
        hides(&format!("{output:?}"));
        Ok(output)
    }

    fn state_dir(&self) -> Option<&Path> {
        self.state_dir.as_deref()
    }

    async fn state_read(&self, rel: &str) -> anyhow::Result<Option<Vec<u8>>> {
        self.asked(format!("reads {rel}")).await?;
        Ok(match rel {
            "there" => Some(b"\xff\0".to_vec()),
            "session" => Some(SECRET.into()),
            _ => None,
        })
    }

    async fn state_write(&self, rel: &str, bytes: &[u8]) -> anyhow::Result<()> {
        self.asked(format!("writes {rel} {bytes:?}")).await
    }

    async fn state_remove(&self, rel: &str) -> anyhow::Result<()> {
        self.asked(format!("removes {rel}")).await
    }

    async fn choice(&self, id: &str, scope: &str) -> anyhow::Result<Option<String>> {
        self.asked(format!("choice {id} {scope}")).await?;
        Ok((id == "role").then(|| "ops".to_owned()))
    }
}

/// The fixture's source. In each operation it does what its config says.
fn source() -> Arc<dyn CredentialSource> {
    source_of("obtains")
}

/// The only source of `plugin`.
pub(super) fn source_of(plugin: &str) -> Arc<dyn CredentialSource> {
    let mut loaded = loaded(plugin).expect("a plugin");
    assert_eq!(loaded.sources.len(), 1);
    loaded.sources.pop().expect("a source")
}

/// The credential that an `acquire` obtains. The call must end within [`LONG`].
async fn acquired(source: &dyn CredentialSource, heph: &Heph, told: &Json) -> Material {
    let acquired = tokio::time::timeout(LONG, source.acquire(heph, told)).await;
    let material = match acquired.expect("it ends").expect("what it obtains") {
        Acquired::Material(material) => Some(material),
        Acquired::NeedsLogin { .. } => None,
    };
    material.expect("somebody is signed in")
}

/// A source obtains a token with an expiry time. heph has only one thread here, which serves the call and
/// its questions. A source reads a variable without waiting for heph, also from another thread that the
/// source waits for.
#[tokio::test]
async fn a_credential_is_obtained() {
    let (source, heph) = (source(), Heph::new(Answers::Well));
    assert_eq!(source.name(), "does");
    assert!(source.sign_in().is_none());
    let decl = source.sign_in_decl(&json!({})).await;
    assert_eq!(decl.expect("an answer"), None);

    let told = json!({
        "asks": [["env", "TOKEN"], ["env_elsewhere", "TOKEN"], ["env", "OTHER"]],
        "expires": 42,
        "digest": "d1",
    });
    let material = acquired(&*source, &heph, &told).await;
    let token = format!("Some({SECRET:?})\nSome({SECRET:?})\nNone");
    assert_eq!(material.fields, [("token".to_owned(), token)].into());
    assert_eq!(material.expires_at, Some(42));
    // Without the digest heph would keep on disk a credential that came from a variable.
    assert_eq!(material.env_digest.as_deref(), Some("d1"));
    assert_eq!(material.expiry_note, None);
    assert!(material.files.is_empty());

    let signed_out = json!({"needs_login": "tool", "asks": [["root"]]});
    let signed_out = source.acquire(&heph, &signed_out).await;
    let Acquired::NeedsLogin { argv, reason } = signed_out.expect("an answer") else {
        panic!("nobody is signed in");
    };
    assert_eq!(argv, [["tool", "login"]]);
    // The plugin gets the workspace root once, when it is loaded, and not with each call.
    assert_eq!(reason.as_deref(), Some("/workspace"));
}

#[tokio::test]
async fn a_source_says_what_it_yields_and_whether_it_applies() {
    let (source, heph) = (source(), Heph::new(Answers::Well));
    let names = |names: &[&str]| names.iter().map(|&name| name.to_owned()).collect();
    let nothing = json!({});
    let yields = source.yields(&nothing, &heph.kinds).await;
    assert_eq!(yields.expect("it"), Yield::Fields(names(&["bearer"])));
    let yields = source.yields(&nothing, &[]).await;
    assert_eq!(yields.expect("it"), Yield::Deferred);
    let files = json!({"yields": ["key", "cert"]});
    let yields = source.yields(&files, &heph.kinds).await;
    assert_eq!(yields.expect("it"), Yield::Files(names(&["cert", "key"])));

    let probed = source.probe(&heph, &nothing).await;
    assert_eq!(probed.expect("an outcome"), ProbeOutcome::Applies);
    for repairs in [false, true] {
        let skips = json!({"asks": [["env", "OTHER"]], "repairs": repairs});
        let probed = source.probe(&heph, &skips).await;
        let skip = ProbeOutcome::Skip {
            reason: "None".to_owned(),
            sign_in_repairs: repairs,
        };
        assert_eq!(probed.expect("an outcome"), skip);
    }
}

/// heph may ask from a thread that is not in a tokio runtime.
#[test]
fn a_source_says_what_it_yields_to_a_thread_without_a_runtime() {
    // Keep the runtime to the end of the test. It works on the questions that the plugin asks heph.
    let runtime = tokio::runtime::Runtime::new().expect("a runtime");
    let source = runtime.block_on(async { source() });
    Handle::try_current().expect_err("no runtime here");
    let (heph, nothing) = (Heph::new(Answers::Well), json!({}));
    let yields = |kinds| {
        let yields = source.yields(&nothing, kinds);
        hcore::blocking::block_on_until(yields, std::time::Instant::now() + LONG)
    };
    let bearer = Yield::Fields(["bearer".to_owned()].into());
    let yielded = yields(&heph.kinds).expect("in time");
    assert_eq!(yielded.expect("it"), bearer);
    let yielded = yields(&[]).expect("in time");
    assert_eq!(yielded.expect("it"), Yield::Deferred);
}

/// Each question reaches heph as the source asked it, and each answer reaches the source as heph gave it.
#[tokio::test]
async fn a_source_asks_heph_and_has_its_answer() {
    let (source, heph) = (source(), Heph::new(Answers::Well));
    for (question, asked, answer) in questions() {
        let told = json!({"asks": [question]});
        let material = acquired(&*source, &heph, &told).await;
        assert_eq!(material.fields["token"], answer, "{question}");
        assert_eq!(heph.was_asked(), [asked], "{question}");
        // A source can ask during `probe` too, and not only during `acquire`.
        let probed = source.probe(&heph, &told).await;
        assert_eq!(
            probed.expect("an outcome"),
            ProbeOutcome::skip(answer),
            "{question}"
        );
        assert_eq!(heph.was_asked().len(), 1, "{question}");
    }
}

/// The kinds and the state directory come with the call, so the source does not ask heph for them.
#[tokio::test]
async fn a_source_knows_the_kinds_and_its_directory() {
    let (source, mut heph) = (source(), Heph::new(Answers::Well));
    let told = json!({"asks": [["kinds"], ["state_dir"]]});
    let material = acquired(&*source, &heph, &told).await;
    let has = format!("{:?}\nSome(\"/state/x\")", heph.kinds);
    assert_eq!(material.fields["token"], has);

    heph.state_dir = None;
    heph.kinds.clear();
    let material = acquired(&*source, &heph, &told).await;
    assert_eq!(material.fields["token"], "[]\nNone");
}

/// heph works on all questions at the same time. Here each answer waits until all questions are open, so
/// the call would never end if heph worked on them one by one.
#[tokio::test]
async fn a_source_asks_several_things_at_once() {
    let questions = questions().map(|(question, ..)| question);
    let all = tokio::sync::Barrier::new(questions.len());
    let (source, heph) = (source(), Heph::new(Answers::Together(all)));
    let told = json!({"asks": questions, "at_once": true});
    acquired(&*source, &heph, &told).await;
    assert_eq!(heph.was_asked().len(), questions.len());
}

/// The source decides what to do when a question fails. If the source returns the error, heph sees which
/// plugin returned it and what went wrong.
#[tokio::test]
async fn a_question_that_fails_does_not_end_the_call() {
    let (source, heph) = (source(), Heph::new(Answers::Fails));
    for (question, asked, _) in questions() {
        let told = json!({"asks": [question], "ignores": true});
        let material = acquired(&*source, &heph, &told).await;
        let said = &material.fields["token"];
        assert!(said.contains("the tool said no"), "{said}");

        let why = source.acquire(&heph, &json!({"asks": [question]})).await;
        let why = why.expect_err("it passes it on");
        let said = find_diagnostic(&why).expect("a diagnostic");
        assert_eq!(said.plugin.as_deref(), Some("obtains"));
        assert_eq!(said.stage, Stage::Run);
        // An error crosses with only one type, here the diagnostic. The failed command is only in its text,
        // which is enough, because heph ran the command itself.
        let causes = "failed: the tool said no: process exited with status 7";
        assert!(format!("{why:#}").ends_with(causes), "{why:#}");
        assert_eq!(heph.was_asked(), [asked.clone(), asked]);
    }
}

/// Makes an empty file. The fixture writes to it when a call is over.
pub(super) fn ends_in(dir: &tempfile::TempDir) -> PathBuf {
    let file = dir.path().join("ended");
    std::fs::write(&file, "").expect("a file");
    file
}

/// Waits until the fixture has written to `file`.
pub(super) async fn gone(file: &Path) {
    let ends = async {
        while std::fs::read(file).expect("the file").is_empty() {
            tokio::time::sleep(Duration::from_millis(1)).await;
        }
    };
    tokio::time::timeout(LONG, ends).await.expect("it ends");
}

/// The source ignores a refusal, and then waits for ever or gives an answer. The call still ends with
/// heph's own error, and the work of the source ends with it.
#[tokio::test]
async fn a_refusal_ends_the_call_whatever_the_source_does() {
    let (source, heph) = (source(), Heph::new(Answers::Refuses));
    let dir = tempfile::tempdir().expect("a directory");
    for (question, asked, _) in questions() {
        for goes_on in ["waits", "answers"] {
            let file = ends_in(&dir);
            let mut told = json!({"asks": [question], "ignores": true, "file": file});
            if goes_on == "waits" {
                told["do"] = goes_on.into();
            }
            let refused = tokio::time::timeout(LONG, source.acquire(&heph, &told)).await;
            let why = refused.expect("it ends").expect_err("a refusal");
            let refusal = why.chain().find_map(|why| why.downcast_ref());
            let reason = "not this one".to_owned();
            assert_eq!(refusal, Some(&HostRefusal::State { reason }), "{why:#}");
            // The error names the source, but it is not a failure of the plugin.
            let said = "credential source `obtains.does` during acquire: not this one";
            assert_eq!(format!("{why:#}"), said);
            assert!(find_diagnostic(&why).is_none());
            gone(&file).await;
            assert_eq!(heph.open(), 0);
            assert_eq!(heph.was_asked(), std::slice::from_ref(&asked));
        }
    }
    // The plugin still works after the refusals.
    let heph = Heph::new(Answers::Well);
    acquired(&*source, &heph, &json!({})).await;
}

/// When heph drops a call, the question that the call asked ends, and so does the work of the source.
#[tokio::test]
async fn a_call_that_is_dropped_ends_what_it_asked_for() {
    let (source, heph) = (source(), Heph::new(Answers::Never));
    let dir = tempfile::tempdir().expect("a directory");
    for (question, ..) in questions() {
        let file = ends_in(&dir);
        let told = json!({"asks": [question], "file": file});
        tokio::select! {
            answer = source.acquire(&heph, &told) => panic!("{question} has an answer: {answer:?}"),
            asked = tokio::time::timeout(LONG, heph.is_asked()) => asked.expect("a question"),
        }
        assert_eq!(heph.open(), 0, "{question}");
        gone(&file).await;
    }
}

/// A source can stop waiting for a command by dropping the question. The command ends, and the source goes
/// on.
#[tokio::test]
async fn a_question_that_is_dropped_ends_alone() {
    let (source, heph) = (source(), Heph::new(Answers::Never));
    let dir = tempfile::tempdir().expect("a directory");
    let enough = dir.path().join("enough");
    let gives_up_on = json!(["gives_up_on", "tool", null, null, enough]);
    let told = json!({"asks": [gives_up_on, ["env", "OTHER"]], "do": "waits"});
    let gives_up = async {
        heph.is_asked().await;
        std::fs::write(&enough, "").expect("a file");
        while heph.open() != 0 {
            tokio::time::sleep(Duration::from_millis(1)).await;
        }
    };
    tokio::select! {
        answer = source.acquire(&heph, &told) => panic!("an answer: {answer:?}"),
        gave_up = tokio::time::timeout(LONG, gives_up) => gave_up.expect("the command ends"),
    }
    assert_eq!(heph.was_asked().len(), 1);

    let told = json!({"asks": [["gives_up_on", "tool"], ["env", "OTHER"]]});
    let material = acquired(&*source, &heph, &told).await;
    assert_eq!(material.fields["token"], "true\nNone");
}
