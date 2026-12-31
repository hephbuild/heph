//! Calls that end early: heph cancels them, or stops waiting for them.
//!
//! No result depends on a timer in the test. A call waits at a `gate` or for its
//! cancellation, and the journal says so before heph acts. The plugin stops
//! waiting by itself only where a cancellation never arrives.

use crate::driver::{def, of, with};
use crate::harness::{PATIENCE, Scenario};
use crate::link::{Link, Loaded};
use crate::run::{request, run_as};
use crate::runner::{ctx, least, route_to_plain, runner};
use crate::terminal::{Caller, in_terminal, raw, run_in};
use anyhow::Context as _;
use hcore::hasync::StdCancellationToken;
use hdriver_support::driver_managed::ManagedDriver;
use hexecrunner::client::ClientEndpoint;
use hmodel::htaddr::parse_addr;
use hplugin::driver::targetdef::TargetDef;
use hplugin::driver::{ApplyTransitiveRequest, ParseRequest, RunOptions, RunStdio};
use hplugin::provider::{
    GetError, GetRequest, ListPackagesRequest, ListRequest, NoopExecutor, ProbeRequest,
};
use plugin_test_fixture::plain::Plain;
use plugin_test_fixture::script::{DROPPED, GATE, WAITING};
use serde_json::{Value as Json, json};
use std::cell::Cell;
use std::sync::Arc;

/// Every call that takes a cancellation token. Add the calls of a new component
/// here and to the lists of the scenarios below.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
enum Op {
    Get,
    Probe,
    List,
    ListPackages,
    Parse,
    ApplyTransitive,
    Run,
    Prepare,
    RouteToClient,
}

/// The calls whose cancellation reaches the plugin.
const TOLD: [Op; 5] = [Op::Get, Op::Probe, Op::Parse, Op::ApplyTransitive, Op::Run];

/// The calls that heph stops waiting for as soon as it cancels them. The plugin
/// is told of the cancellation, and heph does not wait for its answer.
const LET_GO: [Op; 2] = [Op::Prepare, Op::RouteToClient];

/// Makes call `op` about `//{what}:t` or package `{what}`, as part of request
/// `id`, and records what heph gets.
async fn call(
    s: &Scenario,
    loaded: &Loaded,
    op: Op,
    what: &str,
    (id, token): (&str, &StdCancellationToken),
) -> anyhow::Result<()> {
    let addr = format!("//{what}:t");
    if op == Op::Run {
        let d = of(loaded, "d")?;
        return run_as(s, d, &def(&addr, &Json::Null), (id, token), |_, _| Ok(())).await;
    }
    let r = ask(loaded, op, what, &addr, id.to_owned(), token).await;
    s.got(&format!("{op:?} {what}"), r);
    Ok(())
}

/// Makes one of the calls that have one question and one answer.
async fn ask(
    loaded: &Loaded,
    op: Op,
    what: &str,
    addr: &str,
    request_id: String,
    token: &StdCancellationToken,
) -> anyhow::Result<Json> {
    let p = loaded.provider.as_deref().context("the provider")?;
    let d = of(loaded, "d")?;
    let executor = Arc::new(NoopExecutor);
    Ok(match op {
        Op::Get => {
            let req = GetRequest {
                request_id,
                addr: parse_addr(addr)?,
                states: vec![],
                executor,
            };
            match p.get(req, token).await {
                Ok(r) => r.target_spec.addr.to_plain(),
                Err(GetError::NotFound) => json!("not found"),
                Err(GetError::Other(e)) => return Err(e),
            }
        }
        Op::Probe => {
            let req = ProbeRequest {
                request_id,
                package: what.into(),
            };
            p.probe(req, token).await?.states.to_plain()
        }
        Op::List => {
            let req = ListRequest {
                request_id,
                package: what.into(),
                states: vec![],
                executor,
            };
            let list = p.list(req, token).await?;
            let found: anyhow::Result<Vec<Json>> =
                list.map(|r| r.map(|r| r.addr.to_plain())).collect();
            found?.into()
        }
        Op::ListPackages => {
            let req = ListPackagesRequest {
                prefix: what.into(),
            };
            let list = p.list_packages(req, token).await?;
            let found: anyhow::Result<Vec<Json>> =
                list.map(|r| r.map(|r| r.pkg.to_plain())).collect();
            found?.into()
        }
        Op::Parse => {
            let target_spec = Plain::from_plain(&json!({"addr": addr, "driver": "d"}))?;
            let req = ParseRequest {
                request_id,
                target_spec: Arc::new(target_spec),
            };
            d.parse(req, token).await?.target_def.addr.to_plain()
        }
        Op::ApplyTransitive => {
            let req = ApplyTransitiveRequest {
                request_id,
                target_def: TargetDef::from_plain(&def(addr, &Json::Null))?,
                sandbox: Plain::from_plain(&json!({}))?,
            };
            d.apply_transitive(req, token)
                .await?
                .target_def
                .addr
                .to_plain()
        }
        Op::Run => anyhow::bail!("a run is more than one answer"),
        Op::Prepare => {
            let tool = with(&least(), &json!({"program": "tool"}));
            let rewrite = Plain::from_plain(&tool)?;
            let r = runner(loaded, "r")?;
            r.prepare(&ctx(addr, &Json::Null, token), rewrite)
                .await?
                .to_plain()
        }
        Op::RouteToClient => {
            let endpoint = ClientEndpoint::Loopback("127.0.0.1:80".parse()?);
            let ctx = ctx(addr, &Json::Null, token);
            let r = runner(loaded, "r")?;
            route_to_plain(&r.route_to_client(&ctx, &endpoint).await)
        }
    })
}

/// The script for every call: `steps(op)` goes where the fixture looks for the
/// steps of `op`, and has them by what the call is about.
fn script(steps: impl Fn(Op) -> Json) -> Json {
    json!({
        "provider": {
            "get": steps(Op::Get), "probe": steps(Op::Probe), "list": steps(Op::List),
            "list_packages": steps(Op::ListPackages),
        },
        "drivers": {"d": {
            "parse": steps(Op::Parse), "apply_transitive": steps(Op::ApplyTransitive),
            "run": steps(Op::Run),
        }},
        "runners": {"r": {
            "prepare": steps(Op::Prepare), "route_to_client": steps(Op::RouteToClient),
        }},
    })
}

/// What `op` is about, as the script knows it.
fn key(op: Op, what: &str) -> String {
    match op {
        Op::Probe | Op::List | Op::ListPackages => what.to_owned(),
        Op::Get | Op::Parse | Op::ApplyTransitive | Op::Run | Op::Prepare | Op::RouteToClient => {
            format!("//{what}:t")
        }
    }
}

/// A valid answer to `op`. No scenario depends on which one it is.
fn answer(op: Op, what: &str) -> Json {
    let addr = format!("//{what}:t");
    let reply = match op {
        Op::Get => json!({"spec": {"addr": addr, "driver": "d"}}),
        Op::Probe => json!([{"package": what, "provider": "o", "state": {}}]),
        Op::List => json!(["//p:a", "//p:b", "//p:c"]),
        Op::ListPackages => json!(["a", "b", "c"]),
        Op::Parse => def(&addr, &Json::Null),
        Op::ApplyTransitive => Json::Null,
        Op::Run => json!({}),
        Op::Prepare => json!({"program": "answered"}),
        Op::RouteToClient => json!("no way in"),
    };
    json!({"reply": reply})
}

/// The steps of a plugin that stops when its token is cancelled.
fn heeds() -> Json {
    json!([{"await_cancel": null}, stops()])
}

fn stops() -> Json {
    json!({"error": {"frames": ["stopped"], "typed": {"cancelled": null}}})
}

/// Waits for a cancellation that never arrives.
fn not_told() -> Json {
    json!({"await_cancel": {"within_ms": 200}})
}

/// When heph cancels a call.
#[derive(Clone, Copy, Debug)]
enum When {
    Before,
    /// In another task, which first yields this many times. The cancellation can
    /// come before the call reaches the plugin, on its way there, or after.
    During(u32),
    /// Once the plugin waits for the cancellation.
    Waiting,
}

const WHENS: [When; 14] = [
    When::Before,
    When::During(0),
    When::During(1),
    When::During(3),
    When::During(10),
    When::During(30),
    When::During(100),
    When::During(200),
    When::During(400),
    When::During(800),
    When::During(1600),
    When::During(5000),
    When::Waiting,
    When::Waiting,
];

pub fn stop(token: &StdCancellationToken, timed_out: bool) {
    if timed_out {
        token.cancel_timed_out();
    } else {
        token.cancel();
    }
}

/// Whenever heph cancels a call, the plugin is told, and also whether the
/// cancellation is a timeout. What heph then gets is the plugin's answer.
pub async fn cancel(link: &dyn Link) -> anyhow::Result<()> {
    let mut s = Scenario::new("cancel")?;
    let steps = script(|op| json!({key(op, "waits"): heeds()}));
    let loaded = s.load(link, &steps, json!({}))?;
    // A run that heph cancels while heph still lists its inputs never starts, so
    // the plugin receives nothing.
    s.uncrossed = Some(vec![
        json!({"of": "//waits:t wrote", "ok": []}),
        json!({"of": "//waits:t", "err": {"frames": ["cancelled"], "cancelled": true}}),
    ]);
    let requests = Cell::new(0);
    for op in TOLD.into_iter().chain(LET_GO) {
        for timed_out in [false, true] {
            s.got("heph stops it", Ok(json!({"timed_out": timed_out})));
            s.rounds(&WHENS, async |s, when| {
                // A cancelled request stays cancelled, so each round needs a new one.
                let id = format!("r{}", requests.replace(requests.get() + 1));
                let (token, from) = (StdCancellationToken::new(), s.here()?);
                let call = call(s, &loaded, op, "waits", (&id, &token));
                let both = async {
                    match when {
                        When::Before => {
                            stop(&token, timed_out);
                            call.await
                        }
                        When::During(turns) => {
                            let token = token.clone();
                            let stopped = tokio::spawn(async move {
                                for _ in 0..turns {
                                    tokio::task::yield_now().await;
                                }
                                stop(&token, timed_out);
                            });
                            call.await?;
                            stopped.await.context("cancelling")
                        }
                        When::Waiting => {
                            let told = async {
                                s.says(WAITING, from).await?;
                                stop(&token, timed_out);
                                Ok(())
                            };
                            futures::future::try_join(call, told).await.map(|_| ())
                        }
                    }
                };
                let r = tokio::time::timeout(PATIENCE, both).await;
                r.context("the plugin never hears of it")?
            })
            .await
            .with_context(|| format!("{op:?}"))?;
        }
    }
    s.check(loaded).await
}

/// A plugin that is told of a cancellation can still answer, or fail for another
/// reason, and heph gets that result. A list is never told of a cancellation.
pub async fn cancel_answered(link: &dyn Link) -> anyhow::Result<()> {
    let s = Scenario::new("cancel_answered")?;
    let steps = script(|op| {
        let of = |steps: &[Json], what| {
            let mut steps = steps.to_vec();
            steps.push(answer(op, what));
            json!({key(op, what): steps})
        };
        let told = json!({"await_cancel": null});
        let fails =
            json!([told, {"error": {"frames": ["outer", "inner"], "typed": {"exit": 143}}}]);
        match op {
            Op::List | Op::ListPackages => {
                of(&[json!({"gate": format!("{op:?}")}), not_told()], "untold")
            }
            Op::Run => {
                let text = |t: &str| json!({"stdout": t});
                let says = of(&[text("before\n"), told, text("after\n")], "answers");
                with(&says, &json!({key(op, "fails"): fails}))
            }
            _ => with(&of(&[told], "answers"), &json!({key(op, "fails"): fails})),
        }
    });
    let loaded = s.load(link, &steps, json!({}))?;
    for op in TOLD {
        for what in ["answers", "fails"] {
            let (token, from) = (StdCancellationToken::new(), s.here()?);
            let id = format!("{op:?} {what}");
            let told = async {
                s.says(WAITING, from).await?;
                token.cancel();
                Ok(())
            };
            let call = call(&s, &loaded, op, what, (&id, &token));
            futures::future::try_join(call, told).await?;
        }
    }
    for op in [Op::List, Op::ListPackages] {
        let (token, from) = (StdCancellationToken::new(), s.here()?);
        let untold = async {
            s.says(GATE, from).await?;
            token.cancel();
            s.open(&format!("{op:?}"))
        };
        let call = call(&s, &loaded, op, "untold", ("lists", &token));
        futures::future::try_join(call, untold).await?;
    }
    s.check(loaded).await
}

/// A cancelled run in a terminal: what heph still receives from the program, and
/// that heph's side of the terminal is closed.
pub async fn cancel_terminal(link: &dyn Link) -> anyhow::Result<()> {
    let mut s = Scenario::new("cancel_terminal")?;
    let told = json!({"await_cancel": null});
    let script = json!({"drivers": {"d": {"run": {
        "//p:heeds": heeds(),
        "//p:program_exits": [told, {"tty_write": "bye"}, {"exited": null}, stops()],
        "//p:already_exited": [{"exited": null}, told, stops()],
        "//p:inherits": heeds(),
    }}}});
    let loaded = s.load(link, &script, json!({}))?;
    let d = of(&loaded, "d")?;
    for addr in [
        "//p:heeds",
        "//p:program_exits",
        "//p:already_exited",
        "//p:inherits",
    ] {
        let from = s.here()?;
        let on = if addr == "//p:inherits" {
            let (caller, foreground) = Caller::inherit(&mut s);
            (caller, RunStdio::Inherit(foreground))
        } else {
            let (caller, stdio) = Caller::pty(&mut s, raw)?;
            (caller, RunStdio::Pty(stdio))
        };
        let def = def(addr, &in_terminal());
        run_in(
            &s,
            d,
            &def,
            on,
            |_| {},
            async |caller| {
                s.says(WAITING, from).await?;
                caller.token.cancel();
                Ok(())
            },
        )
        .await?;
    }
    s.check(loaded).await
}

/// Whether the cancellation of one call reaches the other calls of its request:
/// those that run at the same time, and later ones.
pub async fn cancel_scope(link: &dyn Link) -> anyhow::Result<()> {
    let s = Scenario::new("cancel_scope")?;
    // Two `get`s below can end at the same time. Their failures are not written
    // to the journal, because the order of the lines would be a race.
    let stops = json!({"frames": ["stopped"], "typed": {"cancelled": null}});
    // The sibling is never told of the cancellation, so its wait needs a limit.
    let heeds = || json!([{"await_cancel": {"within_ms": 5000}}, {"error_unsaid": stops}]);
    let steps = script(|op| {
        json!({
            key(op, "waits"): heeds(),
            key(op, "sibling"): heeds(),
            key(op, "later"): [not_told(), answer(op, "later")],
            key(op, "spared"): [{"gate": "spared"}, not_told(), answer(op, "spared")],
        })
    });
    let loaded = s.load(link, &steps, json!({}))?;
    let live = StdCancellationToken::new();

    // Two runs of one request, and only one of them is cancelled.
    let (token, from) = (StdCancellationToken::new(), s.here()?);
    let cancelled = async {
        call(&s, &loaded, Op::Run, "waits", ("runs", &token)).await?;
        s.open("spared")
    };
    let spared = async {
        s.says(WAITING, from).await?;
        call(&s, &loaded, Op::Run, "spared", ("runs", &live)).await
    };
    let told = async {
        s.says(GATE, from).await?;
        token.cancel();
        Ok(())
    };
    futures::future::try_join3(cancelled, spared, told).await?;
    for op in [Op::Run, Op::Get] {
        call(&s, &loaded, op, "later", ("runs", &live)).await?;
    }

    // Two calls of another request, and heph cancels only the first. Both are
    // `get`s, so the journal does not depend on which one is told first.
    let (token, from) = (StdCancellationToken::new(), s.here()?);
    let first = ask(
        &loaded,
        Op::Get,
        "waits",
        "//waits:t",
        "gets".into(),
        &token,
    );
    let second = async {
        s.says(WAITING, from).await?;
        let from = s.here()?;
        let told = async {
            s.says(WAITING, from).await?;
            token.cancel();
            Ok(())
        };
        let call = async {
            let r = ask(
                &loaded,
                Op::Get,
                "sibling",
                "//sibling:t",
                "gets".into(),
                &live,
            );
            Ok(r.await)
        };
        futures::future::try_join(call, told).await.map(|(r, ())| r)
    };
    let (first, second): (_, anyhow::Result<_>) = futures::future::join(first, second).await;
    s.got("Get waits", first);
    s.got("Get sibling", second?);
    // Later calls of that request, none of them cancelled by heph.
    for op in [Op::Run, Op::Probe, Op::Probe] {
        call(&s, &loaded, op, "later", ("gets", &live)).await?;
    }
    s.check(loaded).await
}

/// heph stops waiting for a call without cancelling it. This shows which calls
/// end then, and which go on with nobody waiting for them.
pub async fn let_go(link: &dyn Link) -> anyhow::Result<()> {
    let mut s = Scenario::new("let_go")?;
    let ends = [
        not_told(),
        json!({"write_file": {"path": "done", "text": ""}}),
    ];
    let runs = |steps: Json| {
        let mut steps = steps.as_array().cloned().unwrap_or_default();
        steps.extend(ends.clone());
        steps.push(json!({"reply": {}}));
        steps
    };
    let steps = script(|op| match op {
        Op::Run => json!({
            "//p:captured": runs(json!([{"stdout": "nobody reads it"}, {"gate": "captured"},
                                        {"stdout": "late"}])),
            "//p:in_terminal": runs(json!([{"gate": "in_terminal"}, {"signal": null},
                                           {"continue": null}])),
        }),
        // When the call looks at its token, heph has already stopped waiting for
        // it. The token is not cancelled even so.
        _ => json!({
            key(op, "waits"): [{"await_cancel": {"held_ms": 50}}, stops()],
            key(op, "after"): [answer(op, "after")],
        }),
    });
    let called = json!({"functions": {"waits": {
        "signature": {"positional": [], "named": [], "returns": "Null"}, "doc": "",
        "call": [{"gate": "never"}],
    }}});
    let loaded = s.load(link, &with(&steps, &called), json!({}))?;
    let live = StdCancellationToken::new();

    for op in [
        Op::Get,
        Op::Probe,
        Op::List,
        Op::ListPackages,
        Op::Parse,
        Op::ApplyTransitive,
        Op::Prepare,
        Op::RouteToClient,
    ] {
        let from = s.here()?;
        let call = call(&s, &loaded, op, "waits", ("r", &live));
        until(call, s.says(WAITING, from)).await?;
        s.says(DROPPED, from).await?;
        call_after(&s, &loaded, op, &live).await?;
    }
    let from = s.here()?;
    let f = crate::functions::function(&loaded, "waits");
    until(crate::functions::call(&*f.func), s.says(GATE, from)).await?;
    s.says(DROPPED, from).await?;

    // A run goes on after heph drops it. The run waits until heph has written its
    // output, so the pipe has room for all of it. The case in which heph drops a
    // run while it writes the output is the test
    // `a_run_ends_whose_output_heph_never_takes` in plugin-runtime.
    let room = 64;
    let d = of(&loaded, "d")?;
    let id = "r".to_owned();
    let (from, target) = (
        s.here()?,
        TargetDef::from_plain(&def("//p:captured", &Json::Null))?,
    );
    let (_unread, mut stdout) = tokio::io::duplex(room);
    let mut req = request(&s, &id, &target)?;
    req.request.stdout = Some(&mut stdout);
    until(d.run(req, &live), s.says(GATE, from)).await?;
    s.says(DROPPED, from).await?;

    // A run in a terminal goes on too, and heph's side of the terminal is closed
    // at once.
    let (caller, stdio) = Caller::pty(&mut s, raw)?;
    let (from, target) = (
        s.here()?,
        TargetDef::from_plain(&def("//p:in_terminal", &in_terminal()))?,
    );
    let mut req = request(&s, &id, &target)?;
    req.request.options = RunOptions::default().with_stdio(RunStdio::Pty(stdio));
    until(d.run(req, &live), s.says(GATE, from)).await?;
    s.says(DROPPED, from).await?;
    tokio::time::timeout(PATIENCE, caller.closed())
        .await
        .context("the run is over, and part of its terminal is open")??;
    s.check(loaded).await
}

/// Makes call `op` again, to show that the plugin still answers it.
async fn call_after(
    s: &Scenario,
    loaded: &Loaded,
    op: Op,
    live: &StdCancellationToken,
) -> anyhow::Result<()> {
    call(s, loaded, op, "after", ("r", live)).await
}

/// Drives `call` until `here` is ready, then drops it. Fails if `call` ends
/// first.
pub async fn until<T>(
    call: impl Future<Output = anyhow::Result<T>>,
    here: impl Future<Output = anyhow::Result<()>>,
) -> anyhow::Result<()> {
    futures::pin_mut!(call, here);
    match futures::future::select(call, here).await {
        futures::future::Either::Left((ended, _)) => {
            let ended = ended.map(|_| "it has answered");
            anyhow::bail!("the call ended before heph let it go: {ended:?}")
        }
        futures::future::Either::Right((reached, _)) => reached,
    }
}

/// A run that panics is a failed run. heph gets the output from before the
/// panic, the terminal is closed, and the plugin goes on working.
pub async fn run_panics(link: &dyn Link) -> anyhow::Result<()> {
    let mut s = Scenario::new("run_panics")?;
    let panics = json!({"panic": "the script says so"});
    let script = json!({"drivers": {"d": {"run": {
        "//p:at_once": [panics],
        "//p:after_output": [{"stdout": "out\n"}, {"stderr": "err\n"}, panics],
        "//p:after_the_cancel": [{"await_cancel": null}, panics],
        "//p:in_terminal": [{"tty_write": "hello"}, panics],
        "//p:after_the_exit": [{"exited": null}, panics],
        "//p:works": [{"stdout": "fine\n"}, {"reply": {}}],
    }}}});
    let loaded = s.load(link, &script, json!({}))?;
    let d = of(&loaded, "d")?;
    let live = StdCancellationToken::new();
    captured_panics(&s, d, &live).await?;
    for what in ["in_terminal", "after_the_exit"] {
        let (caller, stdio) = Caller::pty(&mut s, raw)?;
        let def = def(&format!("//p:{what}"), &in_terminal());
        let on = (caller, RunStdio::Pty(stdio));
        run_in(&s, d, &def, on, |_| {}, async |_| Ok(())).await?;
        works(&s, d, &live).await?;
    }
    s.check(loaded).await
}

/// Three runs of driver `d` that panic, each followed by a run that works.
async fn captured_panics(
    s: &Scenario,
    d: &dyn ManagedDriver,
    live: &StdCancellationToken,
) -> anyhow::Result<()> {
    for what in ["at_once", "after_output", "after_the_cancel"] {
        let (token, from) = (StdCancellationToken::new(), s.here()?);
        let def = def(&format!("//p:{what}"), &Json::Null);
        let run = run_as(s, d, &def, (what, &token), |_, _| Ok(()));
        let cancel = async {
            if what == "after_the_cancel" {
                s.says(WAITING, from).await?;
                token.cancel();
            }
            Ok(())
        };
        let both = futures::future::try_join(run, cancel);
        let r = tokio::time::timeout(PATIENCE, both).await;
        r.with_context(|| format!("{what} never ends"))??;
        works(s, d, live).await?;
    }
    Ok(())
}

/// An ordinary run of driver `d`, after something went wrong in it.
async fn works(
    s: &Scenario,
    d: &dyn ManagedDriver,
    live: &StdCancellationToken,
) -> anyhow::Result<()> {
    let def = def("//p:works", &Json::Null);
    run_as(s, d, &def, ("works", live), |_, _| Ok(())).await
}
