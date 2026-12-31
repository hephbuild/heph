//! A driver that asks one of its run's credentials for an answer, and what heph's side says.

use crate::driver::{def, of};
use crate::failures::ways;
use crate::harness::{Record, Scenario, apart, tell};
use crate::link::{Link, Loaded};
use crate::run::run_as;
use anyhow::Context as _;
use hcore::hasync::StdCancellationToken;
use hplugin::credential::{AnswerHelper, CredentialHelper};
use hplugin::driver::CredentialMount;
use plugin_test_fixture::plain::Plain;
use serde_json::{Map, Value as Json, json};
use std::sync::Arc;

/// A credential that records what it is asked, and answers with the text `says`, or fails as it says.
struct Credential {
    record: Record,
    says: Json,
}

#[async_trait::async_trait]
impl AnswerHelper for Credential {
    async fn ask(&self, operation: Option<&str>, input: &[u8]) -> anyhow::Result<Vec<u8>> {
        let of = json!({"operation": operation, "input": input.to_vec().to_plain()});
        self.record
            .push(json!({"asked": "ask_credential", "of": of}));
        match self.says.get("error") {
            Some(error) => Err(self.record.fails("ask_credential", error)),
            None => Vec::from_plain(&self.says),
        }
    }
}

/// The credential at `//p:cred`, which gives nothing but what it `says`.
pub fn mount(record: &Record, says: Json) -> anyhow::Result<CredentialMount> {
    let record = record.clone();
    let mut mount = CredentialMount::from_plain(&json!({"addr": "//p:cred"}))?;
    mount.helper = Some(CredentialHelper::new(Arc::new(Credential { record, says })));
    Ok(mount)
}

/// Runs the target `name`, whose credential `says` so.
async fn run(s: &Scenario, loaded: &Loaded, name: &str, says: Json) -> anyhow::Result<()> {
    let def = def(&format!("//p:{name}"), &Json::Null);
    let nobody = ("r", &StdCancellationToken::new());
    run_as(s, of(loaded, "d")?, &def, nobody, |r, _| {
        r.request.credentials = vec![mount(&s.record, says)?];
        Ok(())
    })
    .await
}

/// What a question holds and how it is answered: with a text, with nothing, and with each kind of
/// error. A panic may end heph: see [`Scenario::apart`].
pub async fn run_asks(link: &dyn Link) -> anyhow::Result<()> {
    const PANIC: &str = "ask_credential";
    let s = Scenario::without_requests("run_asks")?;
    let (panic, errors): (Vec<_>, Vec<_>) = ways()?
        .into_iter()
        .partition(|(_, step)| step.get("panic").is_some());
    let asks = |body: Json| json!({"ask_credential": body});
    let mut runs = Map::new();
    runs.insert(
        "//p:answered".to_owned(),
        json!([
            asks(json!({"operation": "get", "input": "é"})),
            asks(json!({"operation": "", "input": ""})),
            asks(json!({"input": "x"})),
            {"reply": {}},
        ]),
    );
    let nothing = json!([asks(json!({"input": "x"})), {"reply": {}}]);
    runs.insert("//p:nothing".to_owned(), nothing);
    let fails = json!([asks(json!({"input": "x"})), {"fail_with_last": null}]);
    let failing = errors.iter().chain(&panic);
    runs.extend(failing.map(|(name, _)| (format!("//p:{name}"), fails.clone())));
    let script = json!({"drivers": {"d": {"run": runs}}});
    let loaded = s.load(link, &script, json!({}))?;
    if apart().is_some() {
        let (name, _) = panic.first().context("the panic")?;
        run(&s, &loaded, name, json!({"error": {"panic": null}})).await?;
        return tell(Ok(s.record.last()));
    }
    run(&s, &loaded, "answered", json!("hex:00ff")).await?;
    run(&s, &loaded, "nothing", json!("")).await?;
    for (name, step) in errors {
        run(&s, &loaded, &name, step).await?;
    }
    s.apart(link, PANIC).await?;
    s.check(loaded).await
}
