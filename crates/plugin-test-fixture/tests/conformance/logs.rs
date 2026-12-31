//! What the plugin logs, as heph's own log shows it. Each line is recorded
//! between the calls that it was written in.
//!
//! A process has one path from its plugins to heph's log, with one filter and
//! one set of secrets to scrub. So each scenario runs in its own process.

use crate::harness::{PATIENCE, Record, Scenario};
use crate::hook;
use crate::link::{Link, Loaded};
use crate::secrets::is_apart;
use anyhow::Context as _;
use hplugin::function::{FnArgs, FnCallContext};
use plugin_test_fixture::plain::Plain;
use plugin_test_fixture::provider::outcome_to_plain;
use plugin_test_fixture::script::{DROPPED, GATE, GONE};
use serde_json::{Map, Value as Json, json};
use std::fmt::Debug;
use std::sync::Arc;
use std::sync::atomic::{AtomicBool, Ordering};
use tracing::field::{Field, Visit};
use tracing::{Event, Level, Metadata, Subscriber};
use tracing_subscriber::filter::LevelFilter;
use tracing_subscriber::layer::{Context, Layer, SubscriberExt as _};
use tracing_subscriber::util::SubscriberInitExt as _;

/// The log targets of the plugin, and the one its SDK uses for a panic. The
/// other lines of an SDK are about its own work, and no interface promises them.
const OURS: &[&str] = &[
    "plugin_test_fixture::",
    "fixture::",
    "plugin_sdk::seam_panic",
];

/// Stands for heph's log. It writes the plugin's lines to the scenario's record.
struct Lines {
    record: Record,
    /// When set, heph shows nothing below `info`, and does not tell the plugin.
    quiet: Arc<AtomicBool>,
}

struct Fields(Map<String, Json>);

impl Visit for Fields {
    fn record_debug(&mut self, field: &Field, value: &dyn Debug) {
        self.record_str(field, &format!("{value:?}"));
    }

    fn record_str(&mut self, field: &Field, value: &str) {
        // The location of a panic in the fixture's source is left out, because
        // it moves when that source changes.
        let text = match value.split_once(" location=") {
            Some((before, at)) => {
                let after = at.split_once(' ').map_or("", |(_, after)| after);
                format!("{before} location=<there> {after}")
            }
            None => value.to_owned(),
        };
        self.0.insert(field.name().to_owned(), text.to_plain());
    }
}

impl<S: Subscriber> Layer<S> for Lines {
    fn enabled(&self, meta: &Metadata<'_>, _ctx: Context<'_, S>) -> bool {
        !self.quiet.load(Ordering::SeqCst) || *meta.level() <= Level::INFO
    }

    fn on_event(&self, event: &Event<'_>, _ctx: Context<'_, S>) {
        let (target, level) = (event.metadata().target(), event.metadata().level());
        if !OURS.iter().any(|t| target.starts_with(t)) {
            return;
        }
        let mut fields = Fields(Map::new());
        event.record(&mut fields);
        fields.0.insert("level".into(), json!(level.as_str()));
        fields.0.insert("target".into(), json!(target));
        self.record.push(json!({"log": fields.0}));
    }
}

/// Starts to record the plugin's lines in heph's log. It sets the subscriber of
/// the process, so the scenario must run in its own process. While the returned
/// flag is set, lines below `info` are left out.
fn listen(s: &Scenario) -> anyhow::Result<Arc<AtomicBool>> {
    let quiet = Arc::new(AtomicBool::new(false));
    let lines = Lines {
        record: s.record.clone(),
        quiet: Arc::clone(&quiet),
    };
    let log = tracing_subscriber::registry().with(lines);
    log.try_init().context("listening to heph's log")?;
    Ok(quiet)
}

/// The script of one function for each name in `steps`. A call plays its steps.
fn functions(steps: Json) -> Json {
    let named = steps.as_object().into_iter().flatten();
    let signature = json!({"returns": "Null"});
    let of = |steps| json!({"signature": signature, "call": steps});
    let named = named.map(|(name, steps)| (name.clone(), of(steps)));
    Json::Object(named.collect())
}

/// Calls the function `name`, and records its result after the lines it logs.
async fn call(s: &Scenario, loaded: &Loaded, name: &str) {
    s.got(name, play(loaded, name).await);
}

async fn play(loaded: &Loaded, name: &str) -> anyhow::Result<Json> {
    let ctx = FnCallContext {
        pkg: "p",
        root: std::path::Path::new("/ws"),
    };
    let args = FnArgs {
        positional: Vec::new(),
        named: Plain::from_plain(&json!({}))?,
    };
    let f = &crate::functions::function(loaded, name).func;
    let done = tokio::time::timeout(PATIENCE, f.call(&ctx, args)).await;
    let done = done.with_context(|| format!("{name} never ends"))?;
    done.map(|o| outcome_to_plain(&o))
}

/// The step that logs `message` at `error`. The keys of `more` are added to the
/// step, and can replace its level.
fn line(message: &str, more: Json) -> Json {
    let mut line = json!({"level": "error", "message": message});
    if let (Some(line), Json::Object(more)) = (line.as_object_mut(), more) {
        line.extend(more);
    }
    json!({"log": line})
}

fn plain(message: &str) -> Json {
    line(message, json!({}))
}

const LEVELS: [&str; 5] = ["error", "warn", "info", "debug", "trace"];

/// Every kind of line that a plugin can write, at every time it can write one.
pub async fn logs(link: &dyn Link) -> anyhow::Result<()> {
    if !is_apart(link, "logs").await? {
        return Ok(());
    }
    let s = Scenario::new("logs")?;
    listen(&s)?;
    let at = |level| format!("at {level}");
    let by_log = |level| json!({"level": level, "crate": "log", "target": "fixture::dep"});
    let steps = json!({
        "levels": LEVELS.map(|l| line(&at(l), json!({"level": l}))),
        "targets": [
            line("elsewhere", json!({"target": "elsewhere"})),
            line("deeper", json!({"target": "deeper"})),
        ],
        "fields": [
            line("all", json!({"text": "a \"b\"\n\té", "shown": "a \"b\"\n\té",
                               "debug": "a \"b\"\n\té", "number": 3})),
            line("empty", json!({"text": "", "shown": ""})),
            line("", json!({"text": "no message", "number": 0})),
            line("", json!({})),
            // The message looks like it has a field, but it does not.
            line("message text=\"forged\"", json!({"text": "real"})),
        ],
        "texts": [
            plain("two\nlines\n"), plain("é 漢 \u{1f600}"), plain(" \u{1b}[31mred\u{0}\r "),
            line("", json!({"text": "\u{1b}[31mred\u{0}\r"})),
            {"log": {"level": "error", "message": {"repeat": "é", "times": 5000}}},
        ],
        "span": [line("in a span", json!({"span": "of the span", "text": "of the line"}))],
        "log_crate": LEVELS.map(|l| line(&at(l), by_log(l))),
        "thread": [line("on another thread", json!({"thread": true}))],
        "answers": [plain("just before the reply"), {"reply": {"value": {"int": 1}}}],
        "fails": [plain("just before the error"), {"error": "it fails"}],
        "panics": [plain("just before the panic"), {"panic": "the script says so"}],
        "let_go": [line("after its call", json!({"after": "let_go"})), {"gate": "never"}],
        "leaves": [line("after the plugin", json!({"after": "closed"}))],
    });
    let hooks = json!({"h": {
        "on_event": {"ResultStart": [plain("in on_event")]}, "on_close": [plain("in on_close")],
    }});
    let script = json!({
        "create": [plain("in create")], "functions": functions(steps.clone()), "hooks": hooks,
    });
    let loaded = s.load(link, &script, json!({}))?;
    s.got("create", Ok(Json::Null));
    for name in [
        "levels",
        "targets",
        "fields",
        "texts",
        "span",
        "log_crate",
        "thread",
        "answers",
        "fails",
        "panics",
    ] {
        call(&s, &loaded, name).await;
    }

    let from = s.here()?;
    crate::ending::until(play(&loaded, "let_go"), s.says(GATE, from)).await?;
    s.says(DROPPED, from).await?;
    s.got("let_go", Ok(json!("dropped")));
    s.open("let_go")?;
    s.seen("/log/message", "after its call").await?;

    let h = hook::of(&loaded, "h")?;
    let start = json!({"type": "ResultStart", "addr": "//p:t"});
    h.on_event(&hook::event(0, &start, None)?);
    hook::ends(h).await?;
    s.got("h", Ok(json!("closed")));

    // A second plugin from the same library, then one whose create fails, then
    // the first plugin again.
    let other = json!({
        "create": [plain("in the other's create")],
        "functions": functions(json!({"other": [plain("the other's")]})),
    });
    let other = s.load(link, &other, json!({}))?;
    call(&s, &other, "other").await;
    let from = s.here()?;
    drop(other);
    s.says_at(GONE, from).await?;
    let fails = json!({"create": [plain("in a create that fails"), {"error": "it fails"}]});
    s.got(
        "create fails",
        s.load(link, &fails, json!({})).map(|_| Json::Null),
    );
    call(&s, &loaded, "thread").await;

    call(&s, &loaded, "leaves").await;
    let from = s.here()?;
    drop(loaded);
    s.says_at(GONE, from).await?;
    s.got("closed", Ok(Json::Null));
    s.open("closed")?;
    // Wait for the plugin to write the line, not for heph to have it: with some
    // interfaces, nobody receives a line after the plugin is closed.
    s.written("closed").await?;
    s.check(()).await
}

/// Which side drops a line that heph does not show. The plugin drops it before
/// it formats the line, if heph told it what heph shows. Otherwise heph drops it.
pub async fn log_filter(link: &dyn Link) -> anyhow::Result<()> {
    if !is_apart(link, "log_filter").await? {
        return Ok(());
    }
    let s = Scenario::new("log_filter")?;
    let quiet = listen(&s)?;
    let mut steps = Vec::new();
    for target in [None, Some("elsewhere"), Some("deeper")] {
        for level in LEVELS {
            let name = format!("{} {level}", target.unwrap_or("own"));
            let more = json!({"level": level, "target": target, "watched": name});
            steps.push(line(&name, more));
        }
    }
    let by_log = LEVELS.map(|l| line(&format!("log {l}"), json!({"level": l, "crate": "log"})));
    steps.extend(by_log);
    let script = json!({"functions": functions(json!({"all": steps}))});

    let first = s.load(link, &script, json!({}))?;
    quiet.store(true, Ordering::SeqCst);
    call(&s, &first, "all").await;
    quiet.store(false, Ordering::SeqCst);

    // A directive applies to each target that begins with its name. If several
    // match, the longest name applies.
    let directives = "warn,plugin_test_fixture=debug,fixture::else=off,fixture::elsewhere::d=info";
    link.shows(directives, LevelFilter::DEBUG);
    call(&s, &first, "all").await;
    let second = s.load(link, &script, json!({}))?;
    s.got("second", Ok(json!(directives)));
    call(&s, &second, "all").await;
    // The plugins of one library share one log filter.
    call(&s, &first, "all").await;

    // Only heph can apply a directive about a span. The plugin then uses the most
    // verbose level.
    let directives = "error,[a_span]=info";
    link.shows(directives, LevelFilter::INFO);
    let third = s.load(link, &script, json!({}))?;
    s.got("third", Ok(json!(directives)));
    call(&s, &third, "all").await;

    link.shows("off", LevelFilter::OFF);
    let fourth = s.load(link, &script, json!({}))?;
    s.got("fourth", Ok(json!("off")));
    call(&s, &fourth, "all").await;

    for ended in [first, second, third] {
        let from = s.here()?;
        drop(ended);
        s.says_at(GONE, from).await?;
    }
    s.check(fourth).await
}

const TOKEN: &str = "known-token-1";
const QUOTED: &str = "known-\"quoted\"-1";
const LINES: &str = "known-first-line\nknown-second-line";
const ACCENTS: &str = "knöwn-tökén-漢";
/// heph scrubs a secret of 8 bytes or more. `SHORT` is one byte too short, and
/// [`EIGHT`] has the minimum length.
const SHORT: &str = "known-7";
const EIGHT: &str = "known-08";

/// Where heph scrubs a secret that it knows from the plugin's lines, and where
/// it does not. heph searches each line, as the plugin rendered it, for the
/// secret and its escaped forms. It does not search for a part of the secret,
/// for its base64 form or for another case. The secrets are made up, so the
/// recording can show the ones that are not scrubbed.
pub async fn log_secrets(link: &dyn Link) -> anyhow::Result<()> {
    if !is_apart(link, "log_secrets").await? {
        return Ok(());
    }
    let s = Scenario::new("log_secrets")?;
    listen(&s)?;
    let everywhere = |what: &str, secret: &str| {
        json!([
            plain(&format!("{what} in the message: {secret}")),
            line(&format!("{what} in a text field"), json!({"text": secret})),
            line(
                &format!("{what} in a shown field"),
                json!({"shown": secret})
            ),
            line(
                &format!("{what} in a debug field"),
                json!({"debug": secret})
            ),
            line(&format!("{what} in a span"), json!({"span": secret})),
            line(
                &format!("{what} through log: {secret}"),
                json!({"crate": "log"})
            ),
        ])
    };
    let (half, other_half) = TOKEN.split_at(6);
    let new = |n: usize| format!("refreshed-token-{n}");
    let shared = "shared-by-two";
    let steps = json!({
        "token": everywhere("token", TOKEN),
        "quoted": everywhere("quoted", QUOTED),
        "lines": everywhere("lines", LINES),
        "accents": everywhere("accents", ACCENTS),
        "lengths": [plain(&format!("too short: {SHORT}")), plain(&format!("shortest: {EIGHT}"))],
        "target": [line("in the target", json!({"target": "made_up"}))],
        "twice": [plain(&format!("{TOKEN}{TOKEN} {EIGHT}"))],
        "in_part": [
            plain("one line of two: known-second-line"),
            plain(&format!("begins: {half}")), plain(&format!("ends: {other_half}")),
            line(&format!("over two fields: {half}"), json!({"shown": other_half})),
        ],
        "changed": [
            plain("base64: a25vd24tdG9rZW4tMQ=="),
            plain(&format!("upper case: {}", TOKEN.to_uppercase())),
        ],
        "thread": [line(TOKEN, json!({"thread": true}))],
        "panics": [{"panic": format!("quotes {TOKEN}")}],
        "refreshed": [plain(&format!("the first: {TOKEN}")), plain(&format!("the last: {}", new(4)))],
        "shared": [plain(&format!("shared: {shared}, not shared: {}", new(0)))],
    });
    let script = json!({"functions": functions(steps.clone())});
    let loaded = s.load(link, &script, json!({}))?;
    call(&s, &loaded, "token").await;
    link.holds(
        "//p:c",
        &[
            TOKEN,
            QUOTED,
            LINES,
            ACCENTS,
            SHORT,
            EIGHT,
            "made-up-target",
        ],
    );
    s.got("heph holds them", Ok(Json::Null));
    for name in [
        "token", "quoted", "lines", "accents", "lengths", "target", "twice", "in_part", "changed",
        "thread", "panics",
    ] {
        call(&s, &loaded, name).await;
    }
    let fails = json!({"create": [
        plain(&format!("in a create that fails: {TOKEN}")), {"error": "it fails"},
    ]});
    s.got(
        "create fails",
        s.load(link, &fails, json!({})).map(|_| Json::Null),
    );

    // For each credential, heph scrubs the current material and the 4 before it.
    // An older secret is still scrubbed if another credential has it.
    link.holds("//p:shares", &[shared]);
    link.refreshes("//p:c", &[TOKEN], &[&new(0), shared]);
    for n in 1..=5 {
        link.refreshes("//p:c", &[&new(n - 1)], &[&new(n)]);
        if [3, 4].contains(&n) {
            s.got("refreshed", Ok(json!(n + 1)));
            call(&s, &loaded, "refreshed").await;
        }
    }
    call(&s, &loaded, "shared").await;
    s.check(loaded).await
}
