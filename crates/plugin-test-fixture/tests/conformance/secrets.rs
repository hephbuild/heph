//! These scenarios look for a secret that crosses the interface in the places
//! where it does not belong: the text of an error, heph's log and the terminal.
//! The secrets are made up, and all of them contain [`SECRET`].

use crate::driver::with;
use crate::harness::{PATIENCE, Record, Scenario, alone};
use crate::link::{Link, Loaded};
use crate::presenter::{
    ASKED, ask as ask_presenter, crossing_request, material, presenter, reading_listener, settings,
};
use crate::runner::ALONE;
use crate::source::{Ctx, Op, REFUSED, ask as ask_source, refuses, source};
use anyhow::Context as _;
use plugin_test_fixture::errors;
use serde_json::{Value as Json, json};
use std::io::Write;
use std::sync::{Arc, Mutex, PoisonError};
use tracing_subscriber::filter::LevelFilter;

pub const SECRET: &str = "made-up-secret";

/// The beginning of [`SECRET`] in base64, and as a list of bytes in decimal.
const ENCODED: [&str; 3] = [
    "bWFkZS11cC1zZWNy",
    "109,97,100,101,45",
    "109, 97, 100, 101, 45",
];

fn holds(text: &str) -> bool {
    std::iter::once(SECRET)
        .chain(ENCODED)
        .any(|s| text.contains(s))
}

/// Everything this process logs, at every level: heph's lines and the plugin's.
#[derive(Clone, Default)]
pub struct Log(Arc<Mutex<Vec<u8>>>);

impl Write for Log {
    fn write(&mut self, bytes: &[u8]) -> std::io::Result<usize> {
        let mut log = self.0.lock().unwrap_or_else(PoisonError::into_inner);
        log.write(bytes)
    }

    fn flush(&mut self) -> std::io::Result<()> {
        Ok(())
    }
}

impl Log {
    /// Returns what was logged since the last `take`, and empties the log.
    fn take(&self) -> String {
        let mut log = self.0.lock().unwrap_or_else(PoisonError::into_inner);
        String::from_utf8_lossy(&std::mem::take(&mut *log)).into_owned()
    }

    /// Records how the call `what` ended, and whether its error or the log since
    /// the last call holds a secret.
    pub fn ended(&self, record: &Record, what: String, got: anyhow::Result<Json>) {
        let error = got.err();
        let texts = error.as_ref().map(|e| format!("{e:#} {e:?}"));
        record.push(json!({
            "of": what,
            "err": error.as_ref().map(errors::to_plain),
            "error_holds_a_secret": texts.is_some_and(|t| holds(&t)),
            "log_holds_a_secret": holds(&self.take()),
        }));
    }
}

/// Whether this process plays only `scenario`. If not, this starts such a process
/// and waits for it. Then it returns `false`, or fails if that process failed or
/// left a secret on the terminal.
pub async fn is_apart(link: &dyn Link, scenario: &str) -> anyhow::Result<bool> {
    if std::env::var_os(ALONE).is_some() {
        return Ok(true);
    }
    let mut test = alone(link, scenario)?;
    let ended = tokio::time::timeout(PATIENCE, test.env(ALONE, "").output()).await;
    let ended = ended.context("the scenario never ends")??;
    let said = String::from_utf8_lossy(&[ended.stdout, ended.stderr].concat()).into_owned();
    anyhow::ensure!(ended.status.success(), said);
    // The text of a plugin's panic must not be there either. It goes to heph's log.
    anyhow::ensure!(!holds(&said), "a secret is on the terminal:\n{said}");
    Ok(false)
}

/// The log of a process that plays only `scenario`. `None` in the process that
/// started it.
pub async fn apart(link: &dyn Link, scenario: &str) -> anyhow::Result<Option<Log>> {
    if !is_apart(link, scenario).await? {
        return Ok(None);
    }
    let log = Log::default();
    let writer = log.clone();
    tracing_subscriber::fmt()
        .with_max_level(LevelFilter::TRACE)
        .with_ansi(false)
        .with_writer(move || writer.clone())
        .init();
    Ok(Some(log))
}

fn quotes() -> String {
    format!("the script quotes a {SECRET}")
}

/// The ways a call ends without an answer: a name, and the steps of the plugin.
fn ways() -> [(&'static str, Json); 5] {
    let quotes = quotes();
    [
        ("fails", json!([{"error": {"frames": ["outer", "inner"]}}])),
        ("panics", json!([{"panic": "the script says so"}])),
        ("quotes", json!([{"error": quotes}])),
        ("panics_quoting", json!([{"panic": quotes}])),
        (
            "logs",
            json!([{"log": {"level": "error", "message": quotes}}, {"error": "it logged"}]),
        ),
    ]
}

/// One presenter for each of `ways`. It ends every call in that way.
fn presenters_ending(ways: &[(&str, Json)], declaration: &Json) -> Json {
    let ending = |(way, steps): &(&str, Json)| {
        let says = ASKED.map(|op| (op.to_owned(), steps.clone()));
        let says = Json::Object(says.into_iter().collect());
        ((*way).to_owned(), with(&says, declaration))
    };
    Json::Object(ways.iter().map(ending).collect())
}

async fn ask_presenters(
    loaded: &Loaded,
    ways: &[(&str, Json)],
    request: impl Fn(&str) -> Json,
    ended: impl Fn(String, anyhow::Result<Json>),
) -> anyhow::Result<()> {
    for (way, _) in ways {
        let p = presenter(loaded, way)?;
        // Text that the plugin itself writes is the same for each question, so one
        // question is enough.
        let own = !["fails", "panics"].contains(way);
        for op in ASKED.into_iter().take(if own { 1 } else { ASKED.len() }) {
            let got = ask_presenter(p, op, &request(op)).await;
            ended(format!("{op} {way}"), got);
        }
    }
    Ok(())
}

/// The questions that carry material to a presenter.
const WITH_MATERIAL: [&str; 3] = ["present", "respond", "serve"];

/// Material that heph cannot send, because a path in it is not UTF-8.
fn unsaid() -> Json {
    json!({"material": {"fields": {"token": SECRET}, "files": {"f": "hex:2fff"}}})
}

/// Every call that carries a secret: answered, failing, panicking and refused.
/// The interface itself never puts a secret in an error or a log line. A secret
/// that the plugin writes there does arrive. heph scrubs its log only of the
/// material that was registered with it, and here none was.
///
/// It runs in its own process, so that nothing else writes to the log and the
/// terminal.
pub async fn credential_secrets(link: &dyn Link) -> anyhow::Result<()> {
    let scenario = "credential_secrets";
    let Some(log) = apart(link, scenario).await? else {
        return Ok(());
    };
    let every_ability = json!({"declaration": {
        "merges": true, "responds": true, "reads_request": true, "listener": reading_listener(),
        "helper_fields": settings(),
    }});
    let request = |op: &str| crossing_request("full", op);
    let quotes = quotes();
    let mut s = Scenario::new(scenario)?;
    let ways = ways();
    let presenters = presenters_ending(&ways, &every_ability);
    // Before it ends, each source gets or sends a secret in every way that exists.
    let command = |program: &str| json!({"argv": [program], "env": [["K", SECRET]]});
    let asks = [
        json!({"env": "SET"}),
        json!({"run_command": command("prints")}),
        json!({"run_command": command("fails")}),
        json!({"state_read": "token"}),
        json!({"state_write": ["token", SECRET]}),
        json!({"state_write": ["fails", SECRET]}),
    ];
    let then = |steps: &Json| {
        let steps = steps.as_array().into_iter().flatten().cloned();
        Json::Array(asks.iter().cloned().chain(steps).collect())
    };
    let answers = then(&json!([{"reply": {"Material": material()}}]));
    let mut sources = serde_json::Map::new();
    sources.insert("answers".into(), json!({"acquire": answers}));
    for (way, steps) in &ways {
        let interactive = json!([{"run_interactive": command("fails")}]);
        let login: Vec<Json> = [&interactive, steps]
            .into_iter()
            .filter_map(Json::as_array)
            .flatten()
            .cloned()
            .collect();
        let says = json!({"acquire": then(steps), "sign_in": [], "login": login});
        sources.insert((*way).to_owned(), says);
    }
    let refused = then(&json!([{"run_command": command("refused")}, {"gate": REFUSED}]));
    sources.insert("refused".into(), json!({"acquire": refused}));
    let quoted = json!([{"run_command": command("quotes")}, {"fail_with_last": null}]);
    sources.insert("heph_quotes".into(), json!({"acquire": quoted}));

    let script = json!({"presenters": presenters, "sources": sources});
    let loaded = s.load(link, &script, json!({}))?;
    refuses(&mut s, "source.acquire refused", "run_command");
    let ended = |what, got| log.ended(&s.record, what, got);
    ask_presenters(&loaded, &ways, request, ended).await?;
    for op in WITH_MATERIAL {
        let asked = with(&request(op), &unsaid());
        let got = ask_presenter(presenter(&loaded, "fails")?, op, &asked).await;
        ended(format!("{op} unsaid"), got);
    }

    let refusal = json!({"frames": ["outer"], "typed": {"refusal": {"State": {"reason": "why"}}}});
    let error = json!({"error": "it fails"});
    let ctx = Ctx::new(
        &s,
        json!({
            "env": {"SET": SECRET},
            "run_command": {"prints": {"stdout": SECRET}, "fails": error,
                            "refused": {"error": refusal}, "quotes": {"error": quotes}},
            "run_interactive": {"fails": error},
            "state_read": {"token": SECRET}, "state_write": {"fails": error},
        }),
    );
    let config = json!({"token": SECRET});
    let ways = ways.iter().map(|(way, _)| *way);
    for way in ["answers", "refused", "heph_quotes"]
        .into_iter()
        .chain(ways.clone())
    {
        let from = s.here()?;
        let got = ask_source(source(&loaded, way)?, Op::Acquire, &ctx, &config).await;
        if way == "refused" {
            s.says(plugin_test_fixture::script::DROPPED, from).await?;
        }
        ended(format!("acquire {way}"), got);
    }
    for way in ways {
        let got = ask_source(source(&loaded, way)?, Op::Login, &ctx, &config).await;
        ended(format!("login {way}"), got);
    }
    s.check(loaded).await
}
