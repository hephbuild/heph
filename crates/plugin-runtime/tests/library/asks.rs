//! Tests what a provider asks heph about other targets and packages, besides their outputs.

use super::*;
use hmodel::htpkg::PkgBuf;
use hplugin::provider::State;
use plugin_abi::limits::MESSAGE_MAX_BYTES;
use std::collections::HashMap;

/// A stand-in for heph that records each question. It fails if it has no answer.
#[derive(Default)]
struct Knows {
    asked: Mutex<Vec<String>>,
    found: Option<Vec<Addr>>,
    states: Option<Vec<State>>,
    /// If this is set, a question without an answer fails with heph's cancel.
    stopped: bool,
}

impl Knows {
    fn answer<T: Clone + Send + 'static>(
        &self,
        question: String,
        answer: &Option<T>,
    ) -> BoxFuture<'static, anyhow::Result<T>> {
        self.asked.lock().expect("the questions").push(question);
        let (answer, stopped) = (answer.clone(), self.stopped);
        Box::pin(async move {
            answer.ok_or_else(|| match stopped {
                true => CancelledError.into(),
                false => anyhow::anyhow!("nobody knows"),
            })
        })
    }

    fn asked(&self) -> Vec<String> {
        std::mem::take(&mut *self.asked.lock().expect("the questions"))
    }
}

impl ProviderExecutor for Knows {
    fn result<'a>(&'a self, _: &'a Addr) -> BoxFuture<'a, anyhow::Result<Arc<EResult>>> {
        Box::pin(async { anyhow::bail!("nobody builds here") })
    }

    fn query<'a>(
        &'a self,
        matcher: &'a Matcher,
        skip: &'a [String],
    ) -> BoxFuture<'a, anyhow::Result<Vec<Addr>>> {
        self.answer(format!("{matcher:?} {skip:?}"), &self.found)
    }

    fn states_under<'a>(&'a self, prefix: &'a PkgBuf) -> BoxFuture<'a, anyhow::Result<Vec<State>>> {
        self.answer(format!("under {:?}", prefix.as_str()), &self.states)
    }

    fn states_at<'a>(&'a self, pkg: &'a PkgBuf) -> BoxFuture<'a, anyhow::Result<Vec<State>>> {
        self.answer(format!("at {:?}", pkg.as_str()), &self.states)
    }
}

fn asks(addr: Addr, heph: &Arc<Knows>) -> GetRequest {
    GetRequest {
        request_id: "a request".to_owned(),
        addr,
        states: Vec::new(),
        executor: heph.clone(),
    }
}

/// `//a:<question>`, about `of`, which can be a text that is not valid in an address.
fn about(question: &str, of: &str) -> Addr {
    let args = [("of".to_owned(), of.to_owned())].into();
    Addr::new("a".into(), question.to_owned(), args)
}

fn state(package: &str, provider: &str, value: &str) -> State {
    State {
        package: package.into(),
        provider: provider.to_owned(),
        state: HashMap::from([("k".to_owned(), Value::String(value.to_owned()))]),
    }
}

const QUERY: &str = "//a:queries@label=l,not_below=b/c,skip=fixture.targets";

/// The question arrives whole, and so does the answer, in heph's order.
#[tokio::test(flavor = "multi_thread")]
async fn a_plugin_queries_and_reads_states() {
    let provider = provider();
    let token = StdCancellationToken::new();
    let found = ["//z:z", "//a:b@c=d", "//:root"].map(|addr| parse_addr(addr).expect("one"));
    let states = vec![state("b", "zeta", "1"), state("", "alpha", "2")];
    let heph = Arc::new(Knows {
        found: Some(found.to_vec()),
        states: Some(states.clone()),
        ..Knows::default()
    });
    let states = format!("{states:?}");
    let matcher = Matcher::And(vec![
        Matcher::Label("l".to_owned()),
        Matcher::Not(Box::new(Matcher::PackagePrefix("b/c".into()))),
    ]);
    for (addr, asked, answer) in [
        (
            parse_addr(QUERY).expect("an address"),
            format!("{matcher:?} [\"fixture.targets\"]"),
            format!("{:?}", found.to_vec()),
        ),
        (
            about("states_under", ""),
            "under \"\"".into(),
            states.clone(),
        ),
        (
            about("states_under", "b/c"),
            "under \"b/c\"".into(),
            states.clone(),
        ),
        (about("states_at", ""), "at \"\"".into(), states.clone()),
        (about("states_at", "b/c"), "at \"b/c\"".into(), states),
    ] {
        let says_of = provider.get(asks(addr, &heph), &token).await;
        assert_eq!(says(&says_of.expect("a target")), Some(&*answer));
        assert_eq!(heph.asked(), [asked]);
    }
}

/// A text that is not a valid package can come from a user. No state is declared there, which is not an
/// error, and heph is not asked.
#[tokio::test(flavor = "multi_thread")]
async fn no_state_is_declared_where_no_package_can_be() {
    let provider = provider();
    let token = StdCancellationToken::new();
    let heph = Arc::new(Knows::default());
    for question in ["states_under", "states_at"] {
        for odd in ["/", "/a", "..", "a/../../b", "\0", "a\0b"] {
            let request = asks(about(question, odd), &heph);
            let found = provider.get(request, &token).await.expect(question);
            assert_eq!(says(&found), Some("[]"), "{question} {odd:?}");
            assert!(heph.asked().is_empty(), "{question} {odd:?}");
        }
    }
}

/// heph's own cancel comes back as a cancel, although nobody has cancelled this call itself.
#[tokio::test(flavor = "multi_thread")]
async fn a_question_that_heph_answers_with_a_cancel_stops_the_call() {
    let provider = provider();
    for stopped in [true, false] {
        let heph = Arc::new(Knows {
            stopped,
            ..Knows::default()
        });
        for question in ["states_under", "states_at"] {
            let why = failure(&provider, asks(about(question, "b"), &heph)).await;
            assert_eq!(is_cancelled(&why), stopped, "{question}: {why:#}");
        }
        // This target gives up without asking heph, so its failure is not a cancel.
        let why = failure(&provider, request("//a:gives_up")).await;
        assert!(!is_cancelled(&why), "{why:#}");
    }
}

/// heph answers a plugin with the failure of another target, and then the plugin fails with an error of
/// its own. That error counts as the failure of the other target. If heph reported several in this call,
/// the first one counts. A cancelled call stays a cancel.
#[tokio::test(flavor = "multi_thread")]
async fn a_failure_after_another_targets_is_that_targets() {
    use hcore::hmemoizer::find;
    use hplugin::error::{Culprit, UpstreamFailed};
    let upstream = |addr: &str| {
        let root = Culprit::Target(parse_addr(addr).expect("an address"));
        anyhow::Error::new(UpstreamFailed { root }).context("building")
    };
    let provider = provider();
    let fails = async |how: &str, answers: Vec<anyhow::Error>| {
        let answers = Mutex::new(answers.into_iter());
        let next = move || answers.lock().expect("the answers").next();
        let request = GetRequest {
            executor: Arc::new(Fails(move || next().expect("an answer"))),
            ..request(how)
        };
        failure(&provider, request).await
    };
    let root = |why: &anyhow::Error| find::<UpstreamFailed>(why).map(|up| up.root.to_string());
    let plain = || anyhow::anyhow!("no answer");
    let cancel = || anyhow::Error::new(CancelledError);

    let why = fails("//a:fails_after", vec![upstream("//b:x"), plain()]).await;
    assert_eq!(root(&why).as_deref(), Some("//b:x"), "{why:#}");
    let why = fails(
        "//a:fails_after",
        vec![upstream("//b:x"), upstream("//b:y")],
    )
    .await;
    assert_eq!(root(&why).as_deref(), Some("//b:x"), "the first: {why:#}");

    let why = fails("//a:gives_up_after", vec![upstream("//b:x"), cancel()]).await;
    assert!(is_cancelled(&why), "{why:#}");
    assert_eq!(root(&why), None, "{why:#}");

    // The failures of earlier calls do not affect the next call to the same provider.
    let why = fails("//a:fails_after", vec![plain(), plain()]).await;
    assert_eq!(root(&why), None, "{why:#}");
    assert!(format!("{why:#}").contains("no such file"), "{why:#}");
}

/// A stand-in for heph that never finishes a question. It sends a message when it begins one, and when
/// the question is dropped.
pub(super) struct Never(pub(super) Sender<&'static str>);

struct Ends(Sender<&'static str>);

impl Drop for Ends {
    fn drop(&mut self) {
        // The send fails if the test has stopped listening, which is fine.
        let _unheard = self.0.send("ended");
    }
}

impl Never {
    pub(super) fn answers<T: Send + 'static>(&self) -> BoxFuture<'static, anyhow::Result<T>> {
        let begun = self.0.clone();
        Box::pin(async move {
            let _ends = Ends(begun.clone());
            begun.send("begun")?;
            std::future::pending().await
        })
    }
}

impl ProviderExecutor for Never {
    fn result<'a>(&'a self, _: &'a Addr) -> BoxFuture<'a, anyhow::Result<Arc<EResult>>> {
        self.answers()
    }

    fn query<'a>(
        &'a self,
        _: &'a Matcher,
        _: &'a [String],
    ) -> BoxFuture<'a, anyhow::Result<Vec<Addr>>> {
        self.answers()
    }

    fn states_under<'a>(&'a self, _: &'a PkgBuf) -> BoxFuture<'a, anyhow::Result<Vec<State>>> {
        self.answers()
    }

    fn states_at<'a>(&'a self, _: &'a PkgBuf) -> BoxFuture<'a, anyhow::Result<Vec<State>>> {
        self.answers()
    }
}

/// Lets the plugin drop its question once heph works on it. Lets the plugin's own call end only once heph
/// has stopped that work.
pub(super) async fn is_given_up<T>(
    dir: &Path,
    heard: &Receiver<&'static str>,
    call: impl Future<Output = T>,
) -> T {
    let at_each = async {
        for (hears, tells) in [("begun", "asked"), ("ended", "over")] {
            let hears_it = async {
                while heard.try_recv() != Ok(hears) {
                    tokio::time::sleep(Duration::from_millis(1)).await;
                }
            };
            let in_time = tokio::time::timeout(LONG, hears_it).await;
            assert!(in_time.is_ok(), "heph's work has not {hears}");
            std::fs::write(dir.join(tells), "").expect("a file");
        }
    };
    futures::future::join(call, at_each).await.0
}

/// Without this, a build that nobody waits for any more would go on for as long as the plugin's call, or
/// longer.
#[tokio::test(flavor = "multi_thread")]
async fn a_question_that_a_provider_drops_ends_in_heph() {
    let provider = provider();
    let token = StdCancellationToken::new();
    for question in ["result", "query", "states_under", "states_at"] {
        let dir = tempfile::tempdir().expect("a directory");
        let args = [
            ("of".to_owned(), question.to_owned()),
            ("dir".to_owned(), dir.path().display().to_string()),
        ];
        let (begun, heard) = channel();
        let request = GetRequest {
            addr: Addr::new("a".into(), "gives_up_on".to_owned(), args.into()),
            executor: Arc::new(Never(begun)),
            ..request("//a:gives_up_on")
        };
        let found = is_given_up(dir.path(), &heard, provider.get(request, &token)).await;
        assert_eq!(says(&found.expect(question)), Some("gave up"));
    }
}

/// The failure says what the plugin asked for.
#[tokio::test(flavor = "multi_thread")]
async fn a_question_that_fails_is_named() {
    let provider = provider();
    let heph = Arc::new(Knows::default());
    for (question, addr) in [
        ("query", parse_addr(QUERY).expect("an address")),
        ("states_under", about("states_under", "b")),
        ("states_at", about("states_at", "b")),
    ] {
        let why = failure(&provider, asks(addr, &heph)).await;
        let said = find_diagnostic(&why).expect("a diagnostic");
        let blames = format!("plugin `fixture`: host callback `{question}` failed");
        assert_eq!(said.message, blames);
        assert!(format!("{why:#}").ends_with("nobody knows"), "{why:#}");
    }
}

/// A stand-in for heph that answers each question with the failure of another plugin. That failure has
/// the text `says`.
struct Relays {
    other: Held<RemoteProvider>,
    says: String,
}

impl Relays {
    async fn fails<T>(&self) -> anyhow::Result<T> {
        Err(failure(&self.other, request_for(about("quotes", &self.says))).await)
    }
}

fn request_for(addr: Addr) -> GetRequest {
    GetRequest {
        addr,
        ..request("//a:asked")
    }
}

impl ProviderExecutor for Relays {
    fn result<'a>(&'a self, _: &'a Addr) -> BoxFuture<'a, anyhow::Result<Arc<EResult>>> {
        Box::pin(self.fails())
    }

    fn query<'a>(
        &'a self,
        _: &'a Matcher,
        _: &'a [String],
    ) -> BoxFuture<'a, anyhow::Result<Vec<Addr>>> {
        Box::pin(self.fails())
    }

    fn states_under<'a>(&'a self, _: &'a PkgBuf) -> BoxFuture<'a, anyhow::Result<Vec<State>>> {
        Box::pin(self.fails())
    }

    fn states_at<'a>(&'a self, _: &'a PkgBuf) -> BoxFuture<'a, anyhow::Result<Vec<State>>> {
        Box::pin(self.fails())
    }
}

/// One plugin fails with a text that holds a secret that heph knows. The other plugin asks heph and
/// returns the error that it gets. The secret is scrubbed from that error, and the rest of the text, an
/// address and a path, is still there.
#[tokio::test(flavor = "multi_thread")]
async fn a_plugin_does_not_hear_a_secret_in_anothers_error() {
    const SECRET: &str = "asks-secret-01234567890";
    // The secret in base64 as a `Basic` header holds it after `me:`, without the last characters, which
    // also hold bits of what follows.
    const ENCODED: &str = "YXNrcy1zZWNyZXQtMDEyMzQ1Njc4OT";
    logs::add_log_redaction("asks", [SECRET]);
    let (asks, token) = (provider(), StdCancellationToken::new());
    let heph = Arc::new(Relays {
        other: provider(),
        says: format!("Basic bWU6{ENCODED}A= has no access to /etc/x of //p:t with {SECRET}!"),
    });
    for question in ["result", "query", "states_under", "states_at"] {
        let request = GetRequest {
            executor: heph.clone(),
            ..request_for(about("hears", question))
        };
        let heard = asks.get(request, &token).await.expect(question);
        let heard = says(&heard).expect("what it heard").to_owned();
        assert!(!heard.contains(SECRET), "{question}: {heard}");
        assert!(!heard.contains(ENCODED), "{question}: {heard}");
        let rest = "has no access to /etc/x of //p:t with [redacted]!";
        assert!(heard.contains("Basic bWU6[redacted]"), "{heard}");
        assert!(heard.ends_with(rest), "{question}: {heard}");
    }
}

/// A query with a text that is not a valid package is an error that shows the text. Asking for the states
/// of such a package is not an error. heph is not asked.
#[tokio::test(flavor = "multi_thread")]
async fn a_query_names_the_package_that_cannot_be() {
    let provider = provider();
    let heph = Arc::new(Knows {
        found: Some(Vec::new()),
        ..Knows::default()
    });
    for odd in ["/a", "..", "a/../../b"] {
        let args = [("label", "l"), ("not_below", odd), ("skip", "s")];
        let args = args.map(|(name, arg)| (name.to_owned(), arg.to_owned()));
        let addr = Addr::new("a".into(), "queries".to_owned(), args.into());
        let why = failure(&provider, asks(addr, &heph)).await;
        let why = words_of("fixture", &why);
        let blames = "plugin `fixture`: host callback `query` failed: ";
        assert!(why.starts_with(blames), "{why}");
        let shows = format!("Matcher.package_prefix is {odd:?}");
        assert!(why.contains(&shows), "{why}");
        assert!(heph.asked().is_empty(), "{odd:?}");
    }
}

/// These answers are not split into pages. One that is too long for a message is an error. The plugin
/// never gets only the part that fits.
#[tokio::test(flavor = "multi_thread")]
async fn an_answer_that_is_too_long_is_an_error() {
    let provider = provider();
    let heph = Arc::new(Knows {
        states: Some(vec![
            state("b", "zeta", "small"),
            state("b", "zeta", &"a".repeat(MESSAGE_MAX_BYTES)),
        ]),
        ..Knows::default()
    });
    let why = failure(&provider, asks(about("states_under", "b"), &heph)).await;
    let why = words_of("fixture", &why);
    let blames = "plugin `fixture`: host callback `states_under` failed: \
                  the reply of executor.states_under: a message of ";
    assert!(why.starts_with(blames), "{why}");
    assert!(why.ends_with(" bytes is too long to send"), "{why}");
}
