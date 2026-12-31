//! Credential sources: what heph asks them, what they ask heph while they
//! answer, and signing in. No call takes a cancellation token. To end a call,
//! heph drops it, or fails the question that the source asked. Every secret here
//! is made up, and its text says so.

use crate::driver::with;
use crate::ending::until;
use crate::harness::{Record, Scenario};
use crate::link::{Link, Loaded};
use crate::presenter::{config, material};
use crate::runner::failures;
use anyhow::Context as _;
use hplugin::credential::sign_in::{
    ChoiceRequest, Chosen, CommandExit, LoginContext, LoginRequest, SignIn,
};
use hplugin::credential::source::{
    CommandOutput, CommandRequest, CredentialSource, EnvLookup, MaterialKindDecl, SourceContext,
};
use plugin_test_fixture::plain::Plain;
use plugin_test_fixture::script::{DROPPED, GATE};
use serde_json::{Map, Value as Json, json};
use std::path::{Path, PathBuf};
use std::sync::Arc;
use tokio::sync::Notify;

/// The script's source `name`.
pub fn source<'a>(loaded: &'a Loaded, name: &str) -> anyhow::Result<&'a dyn CredentialSource> {
    let found = loaded.sources.iter().find(|s| s.name() == name);
    Ok(&**found.with_context(|| format!("the script's source {name}"))?)
}

fn sign_in(source: &dyn CredentialSource) -> anyhow::Result<&dyn SignIn> {
    source.sign_in().context("a source that signs in")
}

/// heph's side of a source's call. It records what the source asks, and answers
/// from `says`, which has the form `{question: {what it is about: reply |
/// {"error": …} | "never"}}`.
pub struct Ctx {
    pub record: Record,
    pub root: PathBuf,
    pub state_dir: Option<PathBuf>,
    pub kinds: Vec<MaterialKindDecl>,
    pub says: Json,
    /// Notified when the source asks a question whose answer is `"never"`.
    pub asked: Notify,
}

impl Ctx {
    pub fn new(s: &Scenario, says: Json) -> Self {
        Self {
            record: s.record.clone(),
            root: "/ws é".into(),
            state_dir: Some("/state".into()),
            kinds: vec![],
            says,
            asked: Notify::new(),
        }
    }

    async fn answer<T: Plain>(&self, op: &str, about: &str, asked: Json) -> anyhow::Result<T> {
        self.record.push(json!({"asked": op, "of": asked}));
        let says = self.says.get(op).and_then(|s| s.get(about));
        let says = says.unwrap_or(&Json::Null);
        if says == "never" {
            self.asked.notify_one();
            std::future::pending::<()>().await;
        }
        match says.get("error") {
            Some(e) => Err(self.record.fails(op, e)),
            None => T::from_plain(says),
        }
    }
}

fn program(req: &CommandRequest) -> &str {
    req.argv.first().map_or("", String::as_str)
}

#[async_trait::async_trait]
impl SourceContext for Ctx {
    fn root(&self) -> &Path {
        &self.root
    }

    fn env_lookup(&self) -> Arc<dyn EnvLookup> {
        let (record, says) = (self.record.clone(), self.says.get("env").cloned());
        Arc::new(move |name: &str| {
            record.push(json!({"asked": "env", "of": name}));
            let says = says.as_ref().and_then(|s| s.get(name));
            says.and_then(Json::as_str).map(str::to_owned)
        })
    }

    fn kinds(&self) -> &[MaterialKindDecl] {
        &self.kinds
    }

    async fn resolves(
        &self,
        program: &str,
        runner: Option<&str>,
    ) -> anyhow::Result<Option<String>> {
        let asked = json!({"program": program, "runner": runner});
        self.answer("resolves", program, asked).await
    }

    async fn run_command(&self, req: CommandRequest) -> anyhow::Result<CommandOutput> {
        self.answer("run_command", program(&req), req.to_plain())
            .await
    }

    fn state_dir(&self) -> Option<&Path> {
        self.state_dir.as_deref()
    }

    async fn state_read(&self, rel: &str) -> anyhow::Result<Option<Vec<u8>>> {
        self.answer("state_read", rel, json!(rel)).await
    }

    async fn state_write(&self, rel: &str, bytes: &[u8]) -> anyhow::Result<()> {
        let asked = json!([rel, bytes.to_vec().to_plain()]);
        let r: anyhow::Result<Json> = self.answer("state_write", rel, asked).await;
        r.map(drop)
    }

    async fn state_remove(&self, rel: &str) -> anyhow::Result<()> {
        let r: anyhow::Result<Json> = self.answer("state_remove", rel, json!(rel)).await;
        r.map(drop)
    }

    async fn choice(&self, id: &str, scope: &str) -> anyhow::Result<Option<String>> {
        self.answer("choice", id, json!([id, scope])).await
    }
}

#[async_trait::async_trait]
impl LoginContext for Ctx {
    async fn run_interactive(&self, req: CommandRequest) -> anyhow::Result<CommandExit> {
        self.answer("run_interactive", program(&req), req.to_plain())
            .await
    }

    async fn choose(&self, req: ChoiceRequest) -> anyhow::Result<Chosen> {
        let id = req.id.clone();
        self.answer("choose", &id, req.to_plain()).await
    }
}

/// heph's side for a source that keeps no state. It uses the default methods of
/// [`SourceContext`].
struct Stateless;

#[async_trait::async_trait]
impl SourceContext for Stateless {
    fn root(&self) -> &Path {
        Path::new("")
    }

    fn env_lookup(&self) -> Arc<dyn EnvLookup> {
        Arc::new(|_: &str| None)
    }

    fn kinds(&self) -> &[MaterialKindDecl] {
        &[]
    }

    async fn resolves(&self, _: &str, _: Option<&str>) -> anyhow::Result<Option<String>> {
        Ok(None)
    }

    async fn run_command(&self, _: CommandRequest) -> anyhow::Result<CommandOutput> {
        anyhow::bail!("no command runs here")
    }
}

/// The calls that give a source a context, so it can ask heph while it answers.
#[derive(Clone, Copy, Debug)]
pub enum Op {
    Probe,
    Acquire,
    Login,
    Status,
}

pub const OPS: [Op; 4] = [Op::Probe, Op::Acquire, Op::Login, Op::Status];

impl Op {
    /// The key of this call's steps in the script.
    pub fn key(self) -> &'static str {
        match self {
            Self::Probe => "probe",
            Self::Acquire => "acquire",
            Self::Login => "login",
            Self::Status => "sign_in_status",
        }
    }
}

/// Makes the call `op`. A login sets both `reauth` and `rechoose`.
pub async fn ask(
    source: &dyn CredentialSource,
    op: Op,
    ctx: &Ctx,
    config: &Json,
) -> anyhow::Result<Json> {
    Ok(match op {
        Op::Probe => source.probe(ctx, config).await?.to_plain(),
        Op::Acquire => source.acquire(ctx, config).await?.to_plain(),
        Op::Login => {
            let req = LoginRequest {
                reauth: true,
                rechoose: true,
            };
            sign_in(source)?.login(ctx, config, req).await?.to_plain()
        }
        Op::Status => sign_in(source)?.status(ctx, config).await?.to_plain(),
    })
}

/// A source that supports sign-in and plays `steps` in every call.
fn everywhere(steps: &Json) -> Json {
    let calls = OPS.map(|op| (op.key().to_owned(), steps.clone()));
    let more = json!({"yields": steps, "sign_in": steps});
    with(&Json::Object(calls.into_iter().collect()), &more)
}

/// The kinds of failure, by name.
fn failing() -> anyhow::Result<Vec<(String, Json)>> {
    let failures = failures();
    let failures = failures.as_object().context("the failures")?;
    let named = |(addr, steps): (&String, &Json)| (addr.replace("//p:", ""), steps.clone());
    Ok(failures.iter().map(named).collect())
}

/// The gate at which a call waits after heph refused its question. heph ends the
/// call there. It is a race whether the plugin first gets an error and goes on
/// to this step.
pub const REFUSED: &str = "never";

/// Allows, but does not require, the two lines that the race of [`REFUSED`] can
/// add to the plugin's journal. The call `at` asks `question`. heph refuses it,
/// or never answers it and drops the call. The next step of the call is the
/// gate [`REFUSED`].
pub fn refuses(s: &mut Scenario, at: &str, question: &str) {
    let failed = format!("plugin `fixture`: host callback `{question}` failed");
    let heard = "a credential source asked heph after its call had ended";
    let hint = "the failure is in heph, not in the plugin: fix the cause named above";
    s.may_say(json!({"at": at, question: {"err": {
        "diagnostic": {
            "addr": null, "hints": [["other", hint]], "location": null, "message": failed,
            "plugin": null, "restates_source": false, "snippet": null, "stage": "spec",
            "truncated": false,
        },
        "frames": [failed, heard],
    }}}));
    s.may_say(json!({"at": at, GATE: REFUSED}));
}

/// Kinds of material that heph itself never has. One has aliases for a field that it does not have.
fn kinds() -> Json {
    json!([
        {"name": "kind", "fields": ["a"], "optional": ["b"], "aliases": {"a": ["x", "y"], "e": []}},
        {"name": "", "fields": [], "optional": [], "aliases": {}},
    ])
}

/// Kinds of material that heph can have.
fn known_kinds() -> Json {
    json!([
        {"name": "kind", "fields": ["a"], "optional": ["b"], "aliases": {"a": ["x", "y"]}},
        {"name": "bare", "fields": [], "optional": [], "aliases": {}},
    ])
}

/// The full answers of a source: what it yields, whether it applies, and what it acquires.
fn full_calls() -> [Json; 3] {
    [
        json!({"Fields": ["b", "a"]}),
        json!({"Skip": {"reason": "why", "sign_in_repairs": true}}),
        json!({"Material": material()}),
    ]
}

/// What [`sources`] asks the source `full`, but with kinds that heph can have: no kind has aliases for
/// a field that it does not have.
pub async fn sources_full(link: &dyn Link) -> anyhow::Result<()> {
    let s = Scenario::new("sources_full")?;
    let [yields, probe, acquire] = full_calls().map(|reply| json!([{"reply": reply}]));
    let calls = json!({"yields": yields, "probe": probe, "acquire": acquire});
    let loaded = s.load(link, &json!({"sources": {"full": calls}}), json!({}))?;
    let mut ctx = Ctx::new(&s, Json::Null);
    ctx.kinds = Vec::from_plain(&known_kinds())?;
    ctx.state_dir = Some("/state é".into());
    let (source, config) = (source(&loaded, "full")?, config());
    let yields = source.yields(&config, &ctx.kinds).await;
    s.got("yields", yields.map(|y| y.to_plain()));
    for op in [Op::Probe, Op::Acquire] {
        s.got(&format!("{op:?}"), ask(source, op, &ctx, &config).await);
    }
    s.check(loaded).await
}

/// What a source is asked outside of signing in, and its answers.
pub async fn sources(link: &dyn Link) -> anyhow::Result<()> {
    let s = Scenario::new("sources")?;
    let login = |argv: Json, reason: Json| json!({"NeedsLogin": {"argv": argv, "reason": reason}});
    let mut says = Map::new();
    let mut add = |name: &str, what: Json| says.insert(name.to_owned(), what);
    // Each source: its name, what it yields, whether it applies, and what it acquires.
    let [yields, probe, acquire] = full_calls();
    for (name, yields, probe, acquire) in [
        ("full", yields, probe, acquire),
        (
            "empty",
            json!({"Fields": []}),
            json!({"Skip": {"reason": "", "sign_in_repairs": false}}),
            json!({"Material": {"env_digest": ""}}),
        ),
        (
            "files",
            json!({"Files": ["f"]}),
            json!("Applies"),
            login(json!([["tool", "", "a b"], []]), json!("why")),
        ),
        (
            "no_files",
            json!({"Files": []}),
            json!("Applies"),
            login(json!([]), json!("")),
        ),
        (
            "deferred",
            json!("Deferred"),
            json!("Applies"),
            login(json!([]), Json::Null),
        ),
        (
            "long",
            json!("Deferred"),
            json!("Applies"),
            json!({"Material": {"fields": {"token": {"repeat": "x", "times": 1_000_000}}}}),
        ),
    ] {
        let steps = |reply: Json| json!([{"reply": reply}]);
        let calls =
            json!({"yields": steps(yields), "probe": steps(probe), "acquire": steps(acquire)});
        add(name, calls);
    }
    add(
        "panics",
        everywhere(&json!([{"panic": "the script says so"}])),
    );
    let failing = failing()?;
    for (name, steps) in &failing {
        add(name, everywhere(steps));
    }
    let loaded = s.load(link, &json!({"sources": says}), json!({}))?;

    let mut ctx = Ctx::new(&s, Json::Null);
    let (none, full) = (vec![], Vec::from_plain(&kinds())?);
    for name in ["full", "empty", "files", "no_files", "deferred", "long"] {
        let source = source(&loaded, name)?;
        let (kinds, config) = if name == "full" {
            (&full, config())
        } else {
            (&none, Json::Null)
        };
        ctx.kinds.clone_from(kinds);
        ctx.state_dir = (name == "full").then(|| "/state é".into());
        let yields = source.yields(&config, kinds).await;
        s.got(&format!("yields {name}"), yields.map(|y| y.to_plain()));
        for op in [Op::Probe, Op::Acquire] {
            let got = ask(source, op, &ctx, &config).await;
            s.got(&format!("{op:?} {name}"), got);
        }
    }
    // A path can be something else than UTF-8, and a path that is set can be empty.
    let files = source(&loaded, "files")?;
    ctx.root = PathBuf::from_plain(&json!("hex:2fff"))?;
    for state_dir in ["hex:2fff", ""] {
        ctx.state_dir = Some(PathBuf::from_plain(&json!(state_dir))?);
        for op in [Op::Probe, Op::Acquire] {
            let got = ask(files, op, &ctx, &Json::Null).await;
            s.got(&format!("{op:?} odd paths"), got);
        }
    }

    let ctx = Ctx::new(&s, Json::Null);
    let names = failing.iter().map(|(name, _)| name.as_str());
    for name in names.chain(["panics"]) {
        let source = source(&loaded, name)?;
        let yields = source.yields(&Json::Null, &[]).await;
        s.got(&format!("yields {name}"), yields.map(|y| y.to_plain()));
        // A failure crosses in the same way in each call, so only `acquire` plays every kind.
        let ops = if name == "fails" || name == "panics" {
            &OPS[..]
        } else {
            &[Op::Acquire]
        };
        for &op in ops {
            let got = ask(source, op, &ctx, &Json::Null).await;
            s.got(&format!("{op:?} {name}"), got);
        }
    }
    // The plugin still answers after the panics and failures.
    s.got("after", ask(files, Op::Probe, &ctx, &Json::Null).await);
    s.check(loaded).await
}

/// What a source asks heph while it answers, and what heph replies.
pub async fn source_asks(link: &dyn Link) -> anyhow::Result<()> {
    let mut s = Scenario::new("source_asks")?;
    let skip = json!({"reply": {"Skip": {}}});
    let command = |program: &str| json!({"run_command": {"argv": [program]}});
    let fails = json!({"fail_with_last": null});
    let mut says = Map::new();
    let mut add = |name: &str, steps: Json| says.insert(name.to_owned(), json!({"probe": steps}));
    add(
        "asks",
        json!([
            {"env": "SET"}, {"env": "EMPTY"}, {"env": "UNSET"}, {"env": ""},
            {"resolves": {"program": "found", "runner": "//r:r"}},
            {"resolves": {"program": "empty", "runner": ""}},
            {"resolves": {"program": "missing", "runner": null}},
            {"run_command": {
                "argv": ["prints", "", "a b"], "env": [["K", "made-up-secret"], ["K", ""]],
                "runner": "//r:r", "timeout": 1500,
            }},
            {"run_command": {"argv": [], "env": [], "runner": "", "timeout": 0}},
            command("quiet"), command("long"),
            {"choice": ["made", "scope é"]}, {"choice": ["empty", ""]}, {"choice": ["none", ""]},
            {"state_read": "a/b"}, {"state_read": "empty"}, {"state_read": "none"},
            {"state_write": ["a/b", "hex:ff006d6164652d75702d736563726574"]},
            {"state_write": ["empty", ""]},
            {"state_remove": "a/b"},
            skip,
        ]),
    );
    // Each question fails, and the source goes on after it.
    let failed = |name: &str| {
        json!([
            {"resolves": {"program": name, "runner": null}}, command(name), {"choice": [name, ""]},
            {"state_read": name}, {"state_write": [name, "x"]}, {"state_remove": name}, skip,
        ])
    };
    add("goes_on", failed("fails"));
    let failing = failing()?;
    let mut answers = Map::new();
    for (name, steps) in &failing {
        add(name, json!([command(name), fails]));
        let error = steps.get(0).context("the failure")?;
        answers.insert(name.clone(), error.clone());
    }
    // heph itself refuses the question, which ends the call.
    let refused = |r: Json| json!({"error": {"frames": ["outer"], "typed": {"refusal": r}}});
    let choice = json!({
        "addr": "//c:cred", "subject": "who", "id": "id", "options": ["a", ""], "var": "VAR",
        "hint": "hint",
    });
    let refusals = [
        ("choice_unavailable", json!({"ChoiceUnavailable": choice})),
        ("choice", json!({"Choice": {"reason": "why"}})),
        ("state", json!({"State": {"reason": "why"}})),
        ("outside_login", json!({"OutsideLogin": {"what": "what"}})),
    ];
    for (name, refusal) in &refusals {
        add(name, json!([command(name), {"gate": REFUSED}]));
        answers.insert((*name).to_owned(), refused(refusal.clone()));
    }
    let loaded = s.load(link, &json!({"sources": says}), json!({}))?;

    let error = json!({"fails": {"error": "it fails"}});
    let commands = json!({
        "prints": {"stdout": "hex:ff006d6164652d75702d736563726574"},
        "long": {"stdout": {"repeat": "x", "times": 1_000_000}},
    });
    let ctx = Ctx::new(
        &s,
        json!({
            "env": {"SET": "made-up-secret é", "EMPTY": ""},
            "resolves": with(&json!({"found": "/bin/found", "empty": ""}), &error),
            "run_command": with(&commands, &Json::Object(answers)),
            "choice": with(&json!({"made": "a", "empty": ""}), &error),
            "state_read": with(&json!({"a/b": "hex:ff00", "empty": ""}), &error),
            "state_write": error, "state_remove": error,
        }),
    );
    let names = failing.iter().map(|(name, _)| name.as_str());
    for name in ["asks", "goes_on"].into_iter().chain(names) {
        let source = source(&loaded, name)?;
        s.got(name, ask(source, Op::Probe, &ctx, &Json::Null).await);
    }
    for (name, _) in &refusals {
        let from = s.here()?;
        let source = source(&loaded, name)?;
        refuses(&mut s, &format!("source.probe {name}"), "run_command");
        s.got(name, ask(source, Op::Probe, &ctx, &Json::Null).await);
        s.says(DROPPED, from).await?;
    }
    // Here heph keeps no state for the source.
    for name in ["asks", "goes_on"] {
        let got = source(&loaded, name)?.probe(&Stateless, &Json::Null).await;
        let what = format!("{name}, without state");
        s.got(&what, got.map(|p| p.to_plain()));
    }
    s.check(loaded).await
}

/// Signing in: what a source declares, a login that asks a person, and the
/// sign-in status.
pub async fn source_sign_in(link: &dyn Link) -> anyhow::Result<()> {
    let mut s = Scenario::new("source_sign_in")?;
    let kinds = known_kinds();
    let run = |program: &str| json!({"run_interactive": {"argv": [program]}});
    let choose = |id: &str| json!({"choose": {"id": id}});
    let froms = ["Declared", "Env", "Stored", "Only", "Prompt"];
    let selections = froms.map(|from| json!([from, {"value": "v", "from": from}]));
    let session = json!({
        "subject": "who", "refreshable": true,
        "token_expires": "2026-12-27T08:00:00Z", "session_expires": "2027-01-01T01:00:00+01:00",
    });
    let reply = |r: &Json| json!({"reply": r});
    let refusal = json!({"Choice": {"reason": "why"}});
    let refusal = json!({"error": {"frames": ["outer"], "typed": {"refusal": refusal}}});
    let report = |more: Json| with(&session, &json!({"selections": more}));
    let script = json!({"sources": {
        "full": {
            "sign_in": [reply(&json!({"state": ["a", ""], "pass_env": ["E"], "scopes": ["s"]}))],
            "login": [
                {"run_interactive": {
                    "argv": ["exits", "", "a b"], "env": [["K", "made-up-secret"]],
                    "runner": "//r:r", "timeout": 1500,
                }},
                {"run_interactive": {"argv": ["killed"], "runner": ""}},
                {"run_interactive": {"argv": ["too_long"], "timeout": 1500}}, run("fails"),
                choose("declared"), choose("env"), choose("stored"),
                {"choose": {
                    "id": "asked", "scope": "scope", "subject": "who é", "options": ["a", ""],
                    "hint": "hint",
                }},
                {"choose": {"id": "empty", "options": [], "hint": ""}},
                choose("fails"),
                // A login can also ask what every other call can ask.
                {"env": "SET"}, {"state_write": ["token", "made-up-secret"]},
                {"run_command": {"argv": ["prints"]}},
                reply(&report(json!(selections))),
            ],
            "sign_in_status": [
                {"state_read": "token"}, {"run_command": {"argv": ["prints"]}},
                reply(&json!({
                    "subject": "who", "session": session,
                    "choices": [{"id": "i", "scope": "s", "declared": "d"},
                                {"id": "", "scope": "", "declared": ""},
                                {"id": "", "scope": "", "declared": null}],
                })),
            ],
        },
        "empty": {
            "sign_in": [reply(&json!({}))],
            "login": [reply(&json!({"selections": []}))],
            "sign_in_status": [reply(&json!({"session": {}}))],
        },
        "refused": {"sign_in": [], "login": [choose("refused"), {"gate": REFUSED}]},
        "none": {},
    }});
    let loaded = s.load(link, &script, json!({}))?;
    let error = json!({"error": "it fails"});
    let mut ctx = Ctx::new(
        &s,
        json!({
            "env": {"SET": "v"},
            "run_command": {"prints": {"stdout": "made-up-secret"}},
            "run_interactive": {
                "exits": {"Code": -1}, "killed": {"Signal": 9}, "too_long": {"TimedOut": 1500},
                "fails": error,
            },
            "choose": {
                "asked": {"value": "a", "from": "Prompt"}, "empty": {"value": "", "from": "Only"},
                "declared": {"value": "a", "from": "Declared"}, "env": {"value": "a", "from": "Env"},
                "stored": {"value": "a", "from": "Stored"},
                "fails": error, "refused": refusal,
            },
            "state_read": {"token": "made-up-secret"},
        }),
    );
    let none = json!([]);
    for (name, state_dir) in [
        ("full", Some("/state é")),
        ("empty", Some("")),
        ("none", None),
    ] {
        let source = source(&loaded, name)?;
        let full = name == "full";
        let config = if full { config() } else { Json::Null };
        ctx.state_dir = state_dir.map(PathBuf::from);
        ctx.kinds = Plain::from_plain(if full { &kinds } else { &none })?;
        let says = json!({"sign_in": source.sign_in().is_some()});
        s.got(name, Ok(says));
        let decl = source.sign_in_decl(&config).await;
        s.got("sign_in_decl", decl.map(|d| d.to_plain()));
        if let Some(sign_in) = source.sign_in() {
            let decl = sign_in.decl(&config).await;
            s.got("decl", decl.map(|d| d.to_plain()));
        }
        for op in [Op::Login, Op::Status] {
            s.got(&format!("{op:?}"), ask(source, op, &ctx, &config).await);
        }
    }
    let quiet = LoginRequest {
        reauth: false,
        rechoose: false,
    };
    let empty = sign_in(source(&loaded, "empty")?)?;
    let got = empty.login(&ctx, &Json::Null, quiet).await;
    s.got("a login that asks for nothing", got.map(|r| r.to_plain()));
    let got = empty.status(&ctx, &Json::Null).await;
    s.got("Status without state", got.map(|r| r.to_plain()));

    let from = s.here()?;
    let refused = source(&loaded, "refused")?;
    refuses(&mut s, "source.login refused", "choose");
    s.got("refused", ask(refused, Op::Login, &ctx, &Json::Null).await);
    s.says(DROPPED, from).await?;
    s.check(loaded).await
}

/// heph drops a source's call while the call waits at a gate, and while it waits
/// for heph's answer. The plugin stops the call too, and answers the next call.
pub async fn sources_let_go(link: &dyn Link) -> anyhow::Result<()> {
    let mut s = Scenario::new("sources_let_go")?;
    let answers = |op: Op| match op {
        Op::Probe => json!("Applies"),
        Op::Acquire => json!({"Material": {}}),
        Op::Login | Op::Status => json!({}),
    };
    let calls = |before: &[Json]| {
        let steps = |op: Op| {
            let reply = json!({"reply": answers(op)});
            Json::Array(before.iter().cloned().chain([reply]).collect())
        };
        let calls = OPS.map(|op| (op.key().to_owned(), steps(op)));
        let calls = Json::Object(calls.into_iter().collect());
        with(&calls, &json!({"sign_in": [{"reply": {}}]}))
    };
    let script = json!({"sources": {
        "waits": calls(&[json!({"gate": "never"})]),
        "asks": calls(&[
            json!({"resolves": {"program": "p", "runner": null}}), json!({"gate": REFUSED}),
        ]),
        "answers": calls(&[]),
    }});
    let loaded = s.load(link, &script, json!({}))?;
    let ctx = Ctx::new(&s, json!({"resolves": {"p": "never"}}));
    for op in OPS {
        let from = s.here()?;
        let call = ask(source(&loaded, "waits")?, op, &ctx, &Json::Null);
        until(call, s.says(GATE, from)).await?;
        s.says(DROPPED, from).await?;

        refuses(&mut s, &format!("source.{} asks", op.key()), "resolves");
        let from = s.here()?;
        let call = ask(source(&loaded, "asks")?, op, &ctx, &Json::Null);
        let asked = async {
            ctx.asked.notified().await;
            Ok(())
        };
        until(call, asked).await?;
        s.says(DROPPED, from).await?;

        let got = ask(source(&loaded, "answers")?, op, &ctx, &Json::Null).await;
        s.got(&format!("{op:?} after"), got);
    }
    s.check(loaded).await
}
