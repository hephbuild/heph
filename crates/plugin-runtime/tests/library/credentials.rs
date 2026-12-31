//! A driver out of a library asks one of its run's credentials to answer a request. What it does is
//! `asks_a_credential` in `fixture/run.rs`.

use super::features::saying;
use super::runs::{Sink, run_on, until};
use super::*;
use hdriver_support::driver_managed::{ManagedDriver, ManagedRunResponse};
use hplugin::credential::{AnswerHelper, CredentialHelper};
use hplugin::driver::CredentialMount;
use hplugin::driver::outputartifact::Content;
use hplugin::error::is_cancelled;
use plugin_abi::agree::Switches;
use plugin_abi::protocol::heph_hello;
use std::sync::atomic::{AtomicUsize, Ordering};
use tokio::sync::Semaphore;

/// Says what it was asked, once `opens` lets it.
struct Answers {
    opens: Semaphore,
    asked: AtomicUsize,
    /// The questions that nobody waits for any more.
    ended: AtomicUsize,
}

/// Counts a question that ends, however it does.
struct Ends<'a>(&'a AtomicUsize);

impl Drop for Ends<'_> {
    fn drop(&mut self) {
        self.0.fetch_add(1, Ordering::SeqCst);
    }
}

#[async_trait::async_trait]
impl AnswerHelper for Answers {
    async fn ask(&self, operation: Option<&str>, input: &[u8]) -> anyhow::Result<Vec<u8>> {
        self.asked.fetch_add(1, Ordering::SeqCst);
        let _ends = Ends(&self.ended);
        self.opens.acquire().await?.forget();
        let input = String::from_utf8_lossy(input);
        Ok(format!("{operation:?} {input}").into_bytes())
    }
}

impl Answers {
    fn new(opens: usize) -> Arc<Self> {
        Arc::new(Self {
            opens: Semaphore::new(opens),
            asked: AtomicUsize::new(0),
            ended: AtomicUsize::new(0),
        })
    }
}

/// Waits until `count` is `wanted`.
async fn reaches(count: &AtomicUsize, wanted: usize) {
    let reached = async {
        while count.load(Ordering::SeqCst) != wanted {
            tokio::time::sleep(Duration::from_millis(2)).await;
        }
    };
    let reached = tokio::time::timeout(LONG, reached).await;
    assert!(reached.is_ok(), "{count:?} and not {wanted}");
}

/// The run `target`, with a credential that `answers`.
async fn run(
    driver: &dyn ManagedDriver,
    target: &str,
    file: Option<&Path>,
    token: &StdCancellationToken,
    answers: &Arc<Answers>,
) -> anyhow::Result<ManagedRunResponse> {
    let (mut stdout, mut stderr) = (Sink::default(), Sink::default());
    let mount = CredentialMount {
        addr: parse_addr("//a:credential").expect("an address"),
        env: Default::default(),
        path_prefix: Vec::new(),
        redact: Vec::new(),
        netrc: None,
        helper: Some(CredentialHelper::new(answers.clone())),
    };
    let sinks = [&mut stdout, &mut stderr];
    let of = (target, file, "x");
    let ran = run_on(driver, Default::default(), of, token, sinks, |request| {
        request.request.credentials = vec![mount];
    });
    tokio::time::timeout(LONG, ran).await.expect("it ends")
}

fn text(ran: anyhow::Result<ManagedRunResponse>) -> String {
    let artifact = ran.expect("a run").artifacts.remove(0);
    let data = match artifact.content {
        Content::Raw(raw) => Some(raw.data),
        _ => None,
    };
    String::from_utf8(data.expect("the plugin's content")).expect("a text")
}

/// The driver of the fixture, in a heph with `switches`, whose plugin says `edits`.
fn drives(switches: Switches, edits: &str) -> Held<Box<dyn ManagedDriver>> {
    let home = tempfile::tempdir().expect("a home");
    let mut given = given("drives", home.path());
    given.switches = switches;
    let loaded = saying(edits, || load(&library(), &given, Handle::current()));
    let mut loaded = loaded.expect("the library").expect("a plugin");
    Held(loaded.drivers.pop().expect("one driver").1, loaded.hold)
}

/// Where one side cannot ask, the run goes on, and the driver sees that the credential has no helper.
#[tokio::test(flavor = "multi_thread")]
async fn a_driver_asks_where_both_sides_can() {
    let heph = |max: Option<&str>, without: Option<&str>| {
        let own = heph_hello("heph").expect("its hello");
        let switches = Switches::parse(max.map(AsRef::as_ref), without.map(AsRef::as_ref), &own);
        switches.expect("switches")
    };
    for (switches, plugin, can) in [
        (heph(None, None), "", true),
        (heph(None, None), "older", false),
        (heph(Some("2"), None), "", false),
        (heph(None, Some("run.ask_credential")), "", false),
    ] {
        let at = format!("{switches:?}, plugin: {plugin:?}");
        let (driver, answers) = (drives(switches, plugin), Answers::new(1));
        let token = StdCancellationToken::new();
        let said = text(run(&**driver, "//a:asks", None, &token, &answers).await);
        let expected = if can { r#"Some("get") 0"# } else { "no helper" };
        assert_eq!(said, expected, "{at}");
        assert_eq!(
            answers.asked.load(Ordering::SeqCst),
            usize::from(can),
            "{at}"
        );
    }
}

/// The others wait, and each gets its own answer.
#[tokio::test(flavor = "multi_thread")]
async fn at_most_32_questions_of_a_run_are_answered_at_once() {
    let (driver, answers) = (drives(Switches::default(), ""), Answers::new(0));
    let token = StdCancellationToken::new();
    let ran = run(&**driver, "//a:asks_40_times", None, &token, &answers);
    let opens = async {
        reaches(&answers.asked, 32).await;
        // Time for a question that does not wait for its turn.
        tokio::time::sleep(Duration::from_millis(100)).await;
        assert_eq!(answers.asked.load(Ordering::SeqCst), 32);
        answers.opens.add_permits(40);
    };
    let (ran, ()) = tokio::join!(ran, opens);
    let expected: Vec<_> = (0..40).map(|n| format!(r#"Some("get") {n}"#)).collect();
    assert_eq!(text(ran), expected.join("\n"));
}

/// The presenter still works when the driver stops waiting, and its work ends too.
#[tokio::test(flavor = "multi_thread")]
async fn a_question_that_is_cancelled_ends_at_once() {
    let (driver, answers) = (drives(Switches::default(), ""), Answers::new(0));
    let token = StdCancellationToken::new();
    let ran = run(&**driver, "//a:asks", None, &token, &answers);
    let cancels = async {
        reaches(&answers.asked, 1).await;
        token.cancel();
    };
    let (ran, ()) = tokio::join!(ran, cancels);
    let why = ran.map(drop).expect_err("a cancelled run");
    assert!(is_cancelled(&why), "{why:#}");
    reaches(&answers.ended, 1).await;
}

/// The driver may keep the helper, but no credential answers once the run has ended.
#[tokio::test(flavor = "multi_thread")]
async fn a_question_after_the_run_has_ended_fails() {
    let (driver, answers) = (drives(Switches::default(), ""), Answers::new(1));
    let dir = tempfile::tempdir().expect("a directory");
    let file = dir.path().join("asked");
    std::fs::write(&file, "").expect("a file");
    let token = StdCancellationToken::new();
    let ran = run(
        &**driver,
        "//a:asks_after_it_ended",
        Some(&file),
        &token,
        &answers,
    );
    ran.await.expect("a run");
    std::fs::write(file.with_extension("go"), "").expect("the sign to go on");
    until(&file, "refused: the run is over").await;
    assert_eq!(answers.asked.load(Ordering::SeqCst), 0);
}
