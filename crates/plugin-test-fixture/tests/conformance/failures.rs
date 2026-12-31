//! Every call of the interface fails in every way. This shows how much of an
//! error, or of a panic, reaches the other side.

use crate::backend::{self, CALLS, backends_of};
use crate::driver;
use crate::functions::{self, function};
use crate::harness::{Scenario, apart, tell};
use crate::host::Answers;
use crate::link::{Link, Loaded};
use crate::presenter::{self, ASKED, presenter};
use crate::provider;
use crate::runner;
use crate::source::{self, Ctx, OPS, Op, REFUSED, refuses, source};
use anyhow::Context as _;
use futures::FutureExt as _;
use hcore::hasync::StdCancellationToken;
use hplugin::provider::{ListPackagesRequest, ListRequest, NoopExecutor, ProbeRequest};
use plugin_test_fixture::script::DROPPED;
use serde_json::{Map, Value as Json, json};
use std::collections::BTreeMap;
use std::sync::Arc;

/// Ways to fail: the name of each, and the script step that fails in that way.
type Ways = Vec<(String, Json)>;

/// Every kind of error that any call can have, and a panic.
pub fn ways() -> anyhow::Result<Ways> {
    let failures = runner::failures();
    let failures = failures.as_object().context("the failures")?;
    let step = |(addr, steps): (&String, &Json)| (addr.replace("//p:", ""), steps[0].clone());
    let mut all: Ways = failures.iter().map(step).collect();
    all.push(("panic".to_owned(), json!({"panic": "the script says so"})));
    Ok(all)
}

/// The kinds of error that only the calls and questions of a credential source
/// have.
fn refusals() -> Ways {
    let unavailable = |hint: Json| {
        json!({"ChoiceUnavailable": {
            "addr": "//c:cred", "subject": "who", "id": "id", "options": ["a", ""], "var": "VAR",
            "hint": hint,
        }})
    };
    let all = [
        ("choice_unavailable", unavailable(json!("hint"))),
        ("choice_unavailable_empty_hint", unavailable(json!(""))),
        ("choice_unavailable_no_hint", unavailable(Json::Null)),
        ("choice", json!({"Choice": {"reason": "why"}})),
        ("state", json!({"State": {"reason": "why"}})),
        ("outside_login", json!({"OutsideLogin": {"what": "what"}})),
    ];
    let error = |r: Json| json!({"error": {"frames": ["outer"], "typed": {"refusal": r}}});
    all.map(|(name, r)| (name.to_owned(), error(r))).into()
}

/// The kinds of error that only the calls and questions of a cache backend have.
fn of_backends() -> Ways {
    let all = [
        ("auth", json!({"auth": {"frames": ["in", "ner"]}})),
        ("skip", json!({"skip": "inner"})),
    ];
    let error = |t: Json| json!({"error": {"frames": ["outer"], "typed": t}});
    all.map(|(name, t)| (name.to_owned(), error(t))).into()
}

/// `{<prefix><name>: …}`: for each way, what `make` returns for its step.
fn each(ways: &Ways, prefix: &str, make: impl Fn(&Json) -> Json) -> Json {
    let all = ways
        .iter()
        .map(|(name, step)| (format!("{prefix}{name}"), make(step)));
    Json::Object(all.collect())
}

/// A component whose `calls` all fail with `step`.
fn fails(calls: &[&str], step: &Json) -> Json {
    let all = calls.iter().map(|call| ((*call).to_owned(), json!([step])));
    Json::Object(all.collect::<Map<_, _>>())
}

/// What heph gets when a call to the plugin fails, for each call and each way.
pub async fn failures(link: &dyn Link) -> anyhow::Result<()> {
    let mut s = Scenario::without_requests("failures")?;
    let ways = ways()?;
    for (name, step) in &ways {
        let failed = s.load(link, &json!({"create": [step]}), json!({}));
        s.got(&format!("create {name}"), failed.map(|_| Json::Null));
    }
    let sources = [ways.clone(), refusals()].concat();
    let backends = [ways.clone(), of_backends()].concat();
    // A component, a package or a target is named after the way it fails.
    let targets = each(&ways, "//p:", |step| json!([step]));
    let packages = each(&ways, "", |step| json!([step]));
    let of_source = [
        "yields",
        "sign_in",
        "probe",
        "acquire",
        "login",
        "sign_in_status",
    ];
    // A backend that does not open gets no other call, so `open` has backends of
    // its own.
    let opens = each(&backends, "open_", |step| fails(&["open"], step));
    let calls = each(&backends, "", |step| fails(&CALLS, step));
    let presents = json!({"declaration": presenter::able()});
    std::fs::write(s.path("src"), "x").context("the object to put")?;
    let script = json!({
        "functions": each(&ways, "", |step| {
            json!({"signature": {"returns": "Null"}, "call": [step]})
        }),
        "provider": {
            "get": targets, "probe": packages, "list": packages, "list_packages": packages,
        },
        "drivers": {"d": {"parse": targets, "apply_transitive": targets}},
        "presenters": each(&ways, "", |step| driver::with(&fails(&ASKED, step), &presents)),
        "sources": each(&sources, "", |step| fails(&of_source, step)),
    });
    let backs = backends_of(driver::with(&opens, &calls));
    let loaded = s.load(link, &driver::with(&script, &backs), json!({}))?;
    for (name, _) in &ways {
        fail_in(&s, &loaded, name).await?;
    }
    let ctx = Ctx::new(&s, Json::Null);
    for (name, _) in &sources {
        let source = source(&loaded, name)?;
        // `yields` and `sign_in` cannot answer with a refusal.
        if ways.iter().any(|(way, _)| way == name) {
            let yields = source.yields(&Json::Null, &[]).await;
            s.got(&format!("source.yields {name}"), yields.map(|_| Json::Null));
            let signs_in = source.sign_in().context("a source that signs in")?;
            let decl = signs_in.decl(&Json::Null).await;
            s.got(&format!("source.sign_in {name}"), decl.map(|_| Json::Null));
        }
        for op in OPS {
            let r = source::ask(source, op, &ctx, &Json::Null).await;
            s.got(&format!("source.{} {name}", op.key()), r);
        }
    }
    for (name, _) in &backends {
        let opens = format!("open_{name}");
        let keeper = backend::keeper(&mut s, &opens, Json::Null);
        let r = backend::open(&loaded, &opens, keeper, &backend::nothing()).await;
        s.got(&format!("backend.open {name}"), r.map(|_| Json::Null));
        let keeper = backend::keeper(&mut s, name, Json::Null);
        let cache = backend::open(&loaded, name, keeper, &backend::nothing()).await?;
        for op in CALLS {
            let r = backend::ask(&*cache.backend, op, &backend::given(&s, op)).await;
            s.got(&format!("backend.{op} {name}"), r);
        }
    }
    s.check(loaded).await
}

/// Makes the calls that have no kinds of error of their own, so that each fails
/// in the way `name`.
async fn fail_in(s: &Scenario, loaded: &Loaded, name: &str) -> anyhow::Result<()> {
    let got = |call: &str, r: anyhow::Result<Json>| s.got(&format!("{call} {name}"), r);
    let never = StdCancellationToken::new();
    let addr = format!("//p:{name}");
    let request_id = || "r".to_owned();

    got(
        "function.call",
        functions::call(&*function(loaded, name).func).await,
    );

    let p = provider::of(loaded)?;
    let r = provider::get(p, &addr, &json!([]), Arc::new(NoopExecutor)).await;
    got("provider.get", r);
    let req = ProbeRequest {
        request_id: request_id(),
        package: name.into(),
    };
    let r = p.probe(req, &never).await;
    got("provider.probe", r.map(|_| Json::Null));
    let req = ListRequest {
        request_id: request_id(),
        package: name.into(),
        states: vec![],
        executor: Arc::new(NoopExecutor),
    };
    // The interface decides whether the list itself fails or its first item, so
    // both count as the same failure.
    let r = p.list(req, &never).await;
    let r = r.and_then(|items| items.collect::<anyhow::Result<Vec<_>>>());
    got("provider.list", r.map(|items| json!(items.len())));
    let req = ListPackagesRequest {
        prefix: name.into(),
    };
    let r = p.list_packages(req, &never).await;
    let r = r.and_then(|items| items.collect::<anyhow::Result<Vec<_>>>());
    got("provider.list_packages", r.map(|items| json!(items.len())));

    let d = driver::of(loaded, "d")?;
    let r = driver::parse(d, &json!({"addr": addr, "driver": "d"})).await;
    got("driver.parse", r);
    let def = driver::def(&addr, &Json::Null);
    got(
        "driver.apply_transitive",
        driver::apply(d, &def, &Json::Null).await,
    );

    for op in ASKED {
        let asks = presenter::crossing_request("", op);
        let r = presenter::ask(presenter(loaded, name)?, op, &asks).await;
        got(&format!("presenter.{op}"), r);
    }
    Ok(())
}

/// What a provider asks of heph.
const OF_PROVIDERS: [&str; 5] = ["note_dep", "result", "query", "states_under", "states_at"];

/// What a credential source asks of heph. It asks the last two while it signs in.
const OF_SOURCES: [&str; 8] = [
    "resolves",
    "run_command",
    "choice",
    "state_read",
    "state_write",
    "state_remove",
    "run_interactive",
    "choose",
];

/// The step that asks heph `question`. If the question takes a subject, that is
/// `name`.
fn asks(question: &str, name: &str) -> Json {
    let body = match question {
        "note_dep" | "result" => json!(format!("//p:{name}")),
        "query" => json!({"matcher": {"Package": "p"}}),
        "resolves" => json!({"program": name, "runner": null}),
        "run_command" | "run_interactive" => json!({"argv": [name]}),
        "choice" => json!([name, ""]),
        "state_write" => json!([name, "x"]),
        "choose" => json!({"id": name}),
        _ => json!(name),
    };
    json!({question: body})
}

/// heph's side of a provider's questions, which fails `question` with `step`.
fn answers(s: &mut Scenario, question: &str, step: &Json) -> Arc<Answers> {
    let says = match question {
        "note_dep" | "result" => json!({"*": step}),
        _ => step.clone(),
    };
    let answers = Arc::new(Answers {
        record: s.record.clone(),
        says: json!({question: says}),
        results: BTreeMap::new(),
    });
    s.lend("an executor", &answers);
    answers
}

/// The call in which a source asks heph `question`.
fn asked_in(question: &str) -> Op {
    match question {
        "run_interactive" | "choose" => Op::Login,
        _ => Op::Probe,
    }
}

/// heph fails each question of a plugin with each error. This shows what the
/// plugin gets, and what heph gets back when the plugin then fails with that
/// same error.
pub async fn failures_of_heph(link: &dyn Link) -> anyhow::Result<()> {
    let mut s = Scenario::without_requests("failures_of_heph")?;
    let mut errors = ways()?;
    errors.retain(|(_, step)| step.get("error").is_some());
    let refusals = refusals();
    let (mut get, mut sources) = (Map::new(), Map::new());
    let last = json!({"fail_with_last": null});
    for (name, _) in &errors {
        for question in OF_PROVIDERS {
            let steps = json!([asks(question, name), last]);
            get.insert(format!("//p:{question}_{name}"), steps);
        }
    }
    let ends = errors.iter().map(|way| (way, &last));
    // heph ends the call when it refuses, so the plugin waits at a gate until
    // heph drops the call.
    let gate = json!({"gate": REFUSED});
    for ((name, _), then) in ends.chain(refusals.iter().map(|way| (way, &gate))) {
        for question in OF_SOURCES {
            let steps = json!([asks(question, name), then]);
            let call = asked_in(question).key();
            let source = json!({"sign_in": [], call: steps});
            sources.insert(format!("{question}_{name}"), source);
        }
    }
    let script = json!({"provider": {"get": get}, "sources": sources});
    let loaded = s.load(link, &script, json!({}))?;

    let p = provider::of(&loaded)?;
    for question in OF_PROVIDERS {
        for (name, step) in &errors {
            let addr = format!("//p:{question}_{name}");
            let heph = answers(&mut s, question, step);
            let r = provider::get(p, &addr, &json!([]), heph).await;
            s.got(&format!("{question} {name}"), r);
        }
    }
    let says = each(
        &[errors.clone(), refusals.clone()].concat(),
        "",
        Json::clone,
    );
    let ctx = Ctx::new(&s, each_question(&says));
    for question in OF_SOURCES {
        let op = asked_in(question);
        for (name, _) in errors.iter().chain(&refusals) {
            let from = s.here()?;
            let named = format!("{question}_{name}");
            let refused = refusals.iter().any(|(way, _)| way == name);
            if refused {
                refuses(&mut s, &format!("source.{} {named}", op.key()), question);
            }
            let r = source::ask(source(&loaded, &named)?, op, &ctx, &Json::Null).await;
            s.got(&format!("{question} {name}"), r);
            if refused {
                s.says(DROPPED, from).await?;
            }
        }
    }
    s.check(loaded).await
}

/// `says` for each question a source has.
fn each_question(says: &Json) -> Json {
    let all = OF_SOURCES.map(|question| (question.to_owned(), says.clone()));
    Json::Object(all.into_iter().collect())
}

/// heph's own side panics when a plugin asks it something. This shows how the
/// call ends, or how heph itself ends: see [`Scenario::apart`].
pub async fn panics_of_heph(link: &dyn Link) -> anyhow::Result<()> {
    let mut s = Scenario::without_requests("panics_of_heph")?;
    let last = json!({"fail_with_last": null});
    let get = OF_PROVIDERS.map(|q| (format!("//p:{q}"), json!([asks(q, q), last])));
    let sources = OF_SOURCES.map(|q| {
        let steps = json!([asks(q, q), last]);
        (
            q.to_owned(),
            json!({"sign_in": [], asked_in(q).key(): steps}),
        )
    });
    let script = json!({
        "provider": {"get": Map::from_iter(get)},
        "sources": Map::from_iter(sources),
    });
    let backs = backends_of(json!({"b": {"exists": [{"material": null}, last]}}));
    let loaded = s.load(link, &driver::with(&script, &backs), json!({}))?;
    if let Some(call) = apart() {
        let step = json!({"error": {"panic": null}});
        let got = if OF_PROVIDERS.contains(&call.as_str()) {
            let heph = answers(&mut s, &call, &step);
            let addr = format!("//p:{call}");
            provider::get(provider::of(&loaded)?, &addr, &json!([]), heph).await
        } else if call == "material" {
            let keeper = backend::keeper(&mut s, &call, step);
            let cache = backend::open(&loaded, "b", keeper, &backend::nothing()).await?;
            backend::ask(&*cache.backend, "exists", &json!({"key": "k"})).await
        } else {
            let ctx = Ctx::new(&s, json!({&call: {&call: step}}));
            // heph's side answers a source on the task that made the call, so its
            // panic may end that task instead of the call.
            let asks = source::ask(source(&loaded, &call)?, asked_in(&call), &ctx, &Json::Null);
            let ended = std::panic::AssertUnwindSafe(asks).catch_unwind().await;
            ended.unwrap_or_else(|_| Ok(json!("a panic, in the task that made the call")))
        };
        return tell(got);
    }
    for call in OF_PROVIDERS.iter().chain(&OF_SOURCES).chain(&["material"]) {
        s.apart(link, call).await?;
    }
    s.check(loaded).await
}
