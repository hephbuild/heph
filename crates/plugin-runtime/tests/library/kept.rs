//! What a plugin still has of a call that is over, and whether heph answers it.

use super::logins::all_questions;
use super::runs::{let_go, until};
use super::sources::{Answers, Heph, questions, source_of};
use super::*;
use After::{Answers as Goes, Refused};
use hcore::hasync::Cancellable;
use hexecrunner::{PrepareOutcome, RunnerHost, SpecRewrite, install_host};
use hplugin::credential::source::{CredentialSource, LoginRequest};
use hplugin::driver::TargetAddr;
use serde_json::{Value as Json, json};

/// What becomes of a question that comes after the end of its call.
#[derive(Clone, Copy, Debug)]
enum After {
    /// heph gives this answer, as during the call.
    Answers(&'static str),
    /// heph refuses it with this text. The plugin's SDK does not refuse it.
    Refused(&'static str),
}

impl After {
    fn is(self, heard: &str) -> bool {
        match self {
            Goes(answer) => heard == format!("answered: {answer}"),
            Refused(why) => heard.starts_with("refused: ") && heard.ends_with(why),
        }
    }
}

/// The file of a call that asks once it is over.
pub(super) struct Late(tempfile::TempDir);

impl Late {
    pub(super) fn new() -> Self {
        let dir = tempfile::tempdir().expect("a directory");
        std::fs::write(dir.path().join("heard"), "").expect("a file");
        Self(dir)
    }

    pub(super) fn file(&self) -> PathBuf {
        self.0.path().join("heard")
    }

    pub(super) async fn begins(&self) {
        until(&self.file(), "begun\n").await;
    }

    /// Lets the call ask, and returns what it heard. Use this once heph has dropped the call.
    pub(super) async fn heard(&self) -> Vec<String> {
        std::fs::write(self.file().with_extension("over"), "").expect("a file");
        let heard = async {
            loop {
                let text = std::fs::read_to_string(self.file()).expect("a file");
                let heard = text.strip_prefix("begun\n").expect("it has begun");
                if let Some(heard) = heard.strip_suffix('\n') {
                    return serde_json::from_str(heard).expect("a list");
                }
                tokio::time::sleep(Duration::from_millis(2)).await;
            }
        };
        let heard = tokio::time::timeout(LONG, heard).await;
        heard.expect("every question ends")
    }
}

/// What the questions `asks` hear once the call `op` of a source is over. heph begins no work for them.
async fn of_a_source(source: &dyn CredentialSource, op: &str, asks: &[Json]) -> Vec<String> {
    let (late, heph) = (Late::new(), Heph::new(Answers::Well));
    let told = json!({"asks": asks, "after_it": late.file()});
    let call = async {
        match op {
            "probe" => drop(source.probe(&heph, &told).await),
            "acquire" => drop(source.acquire(&heph, &told).await),
            _ => {
                let sign_in = source.sign_in().expect("a sign-in");
                if op == "login" {
                    drop(sign_in.login(&heph, &told, LoginRequest::default()).await);
                } else {
                    drop(sign_in.status(&heph, &told).await);
                }
            }
        }
    };
    tokio::select! {
        () = call => panic!("{op} has ended"),
        () = late.begins() => {}
    }
    let heard = late.heard().await;
    assert_eq!(heph.was_asked(), [""; 0], "{op}");
    heard
}

const RUN: &str = "the run that heph lets go of";

/// Answers for a run's exec runner in place of the engine.
struct Runner;

#[async_trait::async_trait]
impl RunnerHost for Runner {
    fn owns(&self, run_id: &str) -> bool {
        run_id == RUN
    }

    fn alive(&self) -> bool {
        true
    }

    async fn prepare(
        &self,
        _: &str,
        runner: &TargetAddr,
        rewrite: SpecRewrite,
        _: bool,
        _: &(dyn Cancellable + Send + Sync),
    ) -> anyhow::Result<PrepareOutcome> {
        assert_eq!(runner.to_string(), "//tools:env");
        let program = "/in/the/runner".into();
        Ok(PrepareOutcome {
            rewrite: SpecRewrite { program, ..rewrite },
            supplies_environment: true,
        })
    }
}

/// A provider's executor and a run's runner still answer after the end of their call. Built plugins may rely
/// on that, so this test fails if it changes.
#[tokio::test(flavor = "multi_thread")]
async fn what_a_plugin_has_of_a_call_after_its_end() {
    let mut wrong = Vec::new();
    let mut holds = |of: String, after: After, heard: &str| {
        if !after.is(heard) {
            wrong.push(format!("{of}: {heard}, and not {after:?}"));
        }
    };

    // The answer of a lookup cannot say that heph refused, so it says that nothing is set.
    let unset = Goes(r#""None""#);
    let over = Refused("a credential source asked heph after its call had ended");
    let source = source_of("signs_in");
    for op in ["probe", "acquire", "sign_in_status", "login"] {
        let mut asks = vec![json!(["env", "TOKEN"])];
        match op {
            "login" => asks.extend(all_questions().map(|(question, ..)| question)),
            _ => asks.extend(questions().map(|(question, ..)| question)),
        }
        let heard = of_a_source(&*source, op, &asks).await;
        assert_eq!(heard.len(), asks.len(), "{op}");
        for (question, heard) in asks.iter().zip(&heard) {
            let after = if question[0] == "env" { unset } else { over };
            holds(format!("{op} {question}"), after, heard);
        }
    }

    install_host(Arc::new(Runner));
    let (_, driver) = loaded("drives").expect("a plugin").drivers.remove(0);
    let late = Late::new();
    let_go(&*driver, RUN, "//tools:env", &late.file()).await;
    let heard = late.heard().await;
    let over = Refused("the run is over");
    let table = [
        ("stdout", over),
        ("stderr", over),
        ("next_input", over),
        ("prepare_exec", Goes(r#""/in/the/runner""#)),
    ];
    assert_eq!(heard.len(), table.len());
    for ((of, after), heard) in table.into_iter().zip(&heard) {
        holds(format!("a run's {of}"), after, heard);
    }

    let (provider, token) = (provider(), StdCancellationToken::new());
    for then in ["answers", "is_dropped"] {
        let (request, asked) = super::heard(&format!("//a:keeps_executor@then={then}"));
        let call = provider.get(request, &token);
        if then == "answers" {
            call.await.expect("a target");
        } else {
            assert_eq!(asked.recv_timeout(LONG).as_deref(), Ok("//a:begun"));
            drop(call);
        }
        let found = get(&provider, "//a:asks_kept").await.expect("a target");
        let heard = says(&found).expect("what it heard");
        holds(format!("an executor, {then}"), Goes("()"), heard);
        // The executor of the call that had it answers, not the executor of the call that asks.
        let asked = format!("answered: {}", asked.try_recv().unwrap_or_default());
        holds(format!("whom it asks, {then}"), Goes("//a:late"), &asked);
    }
    assert!(wrong.is_empty(), "{wrong:#?}");
}
