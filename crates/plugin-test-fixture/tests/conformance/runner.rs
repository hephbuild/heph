//! Exec runners, both ways: the ones a plugin has, which heph asks to rewrite a
//! command, and heph's own, which a plugin's driver asks the same of. How a
//! question to a plugin's runner ends early is in [`crate::ending`].

use crate::driver::{def, of, with};
use crate::harness::{PATIENCE, Record, Scenario, alone, apart, tell};
use crate::link::{Link, Loaded};
use crate::run::run_as;
use anyhow::Context as _;
use hcore::hasync::{Cancellable, StdCancellationToken};
use hexecrunner::client::{ClientEndpoint, ClientRoute};
use hexecrunner::registry::{ExecRunner, RunnerCtx};
use hexecrunner::{PrepareOutcome, RunnerHost, SpecRewrite};
use hplugin::driver::TargetAddr;
use plugin_test_fixture::plain::Plain;
use plugin_test_fixture::provider::keyed;
use serde_json::{Value as Json, json};
use std::path::PathBuf;
use std::sync::{Arc, LazyLock};
use std::time::Duration;

/// A command that says as little as it can: it has a program and a directory.
pub fn least() -> Json {
    let (program, cwd) = LEAST;
    json!({"program": program, "args": [], "env": [], "cwd": cwd})
}

pub const LEAST: (&str, &str) = ("least", "/");

/// The script's runner `name`.
pub fn runner<'a>(loaded: &'a Loaded, name: &str) -> anyhow::Result<&'a dyn ExecRunner> {
    let found = loaded.runners.iter().find(|r| r.name() == name);
    let missing = || format!("the script's runner {name}");
    Ok(&**found.with_context(missing)?)
}

/// The directories a command sees beside its own.
static DIRS: LazyLock<[PathBuf; 2]> = LazyLock::new(|| ["/tree".into(), "/tree é".into()]);

/// What a runner is asked for the target at `addr`: every part of it is there.
pub fn ctx<'a>(addr: &'a str, config: &'a Json, ctoken: &'a StdCancellationToken) -> RunnerCtx<'a> {
    RunnerCtx {
        addr,
        fingerprint: "print",
        config,
        visible_dirs: &*DIRS,
        request_id: Some("r"),
        ctoken,
        tty: true,
    }
}

pub fn route_to_plain(route: &ClientRoute) -> Json {
    match route {
        ClientRoute::Direct => json!("Direct"),
        ClientRoute::Unreachable { reason } => json!({"Unreachable": reason}),
        _ => json!("a route this test does not know"),
    }
}

/// Every kind of failure an error can say of itself, and all that a failed run
/// leaves with one: whatever the call, since any error can be handed on.
pub fn failures() -> Json {
    let raw = |name: &str| json!({"name": name, "type": "Log", "content": {"Raw": {"data": name, "path": name}}});
    json!({
        "//p:left": [{"error": {
            "frames": ["outer"], "typed": {"exit": 3}, "after_process": true,
            "artifacts": [raw("log.txt")], "write_back": [raw("fix")],
            "fixes_not_written": {"Refused": ["the source moved"]},
            "failure_out_not_kept": ["no space"],
        }}],
        "//p:hinted": [{"error": {
            "frames": ["outer"], "typed": {"hinted": {"message": "no such tool", "hint": "z"}},
        }}],
        "//p:restates": [{"error": {"frames": ["outer"], "typed": {"diagnostic": {
            "message": "bad", "snippet": "", "addr": "//a:b", "plugin": "other",
            "truncated": true, "restates_source": true, "over": {"frames": ["under", "it"]},
        }}}}],
        "//p:fails": [{"error": {"frames": ["outer", "inner"]}}],
        "//p:cycle": [{"error": {"frames": ["outer"], "typed": {"cycle": ["//a:b", "//a:c"]}}}],
        "//p:cancelled": [{"error": {"frames": ["outer"], "typed": {"cancelled": null}}}],
        "//p:exit": [{"error": {"frames": ["outer"], "typed": {"exit": 3}}}],
        "//p:signal": [{"error": {"frames": ["outer"], "typed": {"signal": 9}}}],
        "//p:diagnostic": [{"error": {"frames": ["outer"], "typed": {"diagnostic": {
            "message": "bad", "file": "p/f", "snippet": "x = 1", "hint": "y",
        }}}}],
    })
}

/// What heph asks a plugin's runner, and what it makes of the answers.
pub async fn runners(link: &dyn Link) -> anyhow::Result<()> {
    let s = Scenario::new("runners")?;
    let full = json!({
        "program": "/bin/env é", "args": ["", "hex:ff00", "a b"],
        "env": [["K", "v"], ["K", "again"], ["EMPTY", ""], ["RAW", "hex:ff"]], "cwd": "/else",
    });
    let empty = least();
    let answers = json!({
        "//p:rewrites": [{"reply": full}], "//p:empties": [{"reply": empty}],
    });
    let script = json!({"runners": {
        "says": {
            "supplies_environment": true, "pins_presented_files": false,
            "prepare": with(&failures(), &answers),
            "route_to_client": {
                "//p:direct": [], "//p:none": [{"reply": "no way in"}], "//p:empty": [{"reply": ""}],
            },
        },
        "says_nothing": {},
    }});
    let loaded = s.load(link, &script, json!({}))?;
    for r in &loaded.runners {
        let says = json!({
            "supplies_environment": r.supplies_environment(),
            "pins_presented_files": r.pins_presented_files(),
        });
        s.got(r.name(), Ok(says));
    }

    let r = runner(&loaded, "says")?;
    let live = StdCancellationToken::new();
    let config = json!({"n": 1, "f": 1.5, "none": null, "list": [], "map": {"k": [true, "é"]}});
    let mut asked = vec![("//p:rewrites", &full), ("//p:as_it_is", &full)];
    asked.push(("//p:as_it_is", &empty));
    let failures = failures();
    let failing = failures.as_object().context("the failures")?;
    asked.extend(failing.keys().map(|addr| (addr.as_str(), &empty)));
    asked.push(("//p:empties", &full));
    for (addr, rewrite) in asked {
        let rewrite = SpecRewrite::from_plain(rewrite)?;
        let got = r.prepare(&ctx(addr, &config, &live), rewrite).await;
        s.got(addr, got.map(|r| r.to_plain()));
    }
    let no_terminal = RunnerCtx {
        visible_dirs: &[],
        request_id: None,
        tty: false,
        ..ctx("//p:as_it_is", &config, &live)
    };
    let got = r.prepare(&no_terminal, SpecRewrite::from_plain(&empty)?);
    s.got("no terminal", got.await.map(|r| r.to_plain()));
    // Nothing in it, and no terminal.
    let bare = RunnerCtx {
        addr: "",
        fingerprint: "",
        config: &Json::Null,
        visible_dirs: &[],
        request_id: None,
        ctoken: &live,
        tty: false,
    };
    let got = r.prepare(&bare, SpecRewrite::from_plain(&empty)?).await;
    s.got("nothing", got.map(|r| r.to_plain()));

    let socket = ClientEndpoint::HelperSocket {
        path: "/run/a helper".into(),
        command: "/bin/heph".into(),
    };
    let v4 = ClientEndpoint::Loopback("127.0.0.1:80".parse()?);
    let v6 = ClientEndpoint::Loopback("[::1]:65535".parse()?);
    for (addr, endpoint) in [
        ("//p:direct", &v4),
        ("//p:none", &v6),
        ("//p:empty", &socket),
    ] {
        let ctx = ctx(addr, &config, &live);
        let route = r.route_to_client(&ctx, endpoint).await;
        s.got(addr, Ok(route_to_plain(&route)));
    }

    for r in &loaded.runners {
        r.shutdown();
    }
    s.check(loaded).await
}

/// heph's own runners, as a plugin's driver reaches them: for one request,
/// `says` has what each address answers, `{"rewrite": …, "supplies": bool}` or
/// `{"error": …}`.
struct Runners {
    record: Record,
    request: &'static str,
    says: Json,
    /// Says that a `prepare` waits, and hears that it may go on.
    held: tokio::sync::Semaphore,
    waiting: tokio::sync::Notify,
}

#[async_trait::async_trait]
impl RunnerHost for Runners {
    fn owns(&self, request_id: &str) -> bool {
        request_id == self.request
    }

    /// Never pruned: this process makes one of them.
    fn alive(&self) -> bool {
        true
    }

    async fn prepare(
        &self,
        request_id: &str,
        addr: &TargetAddr,
        rewrite: SpecRewrite,
        tty: bool,
        ctoken: &(dyn Cancellable + Send + Sync),
    ) -> anyhow::Result<PrepareOutcome> {
        let asked = json!({"request_id": request_id, "addr": addr.to_plain(),
                           "rewrite": rewrite.to_plain(), "tty": tty});
        self.record
            .push(json!({"asked": "prepare_exec", "of": asked}));
        let says = keyed(&self.says, &addr.r#ref.format());
        if says["held"] == true {
            self.waiting.notify_one();
            let _go_on = self.held.acquire().await;
            let heard = json!({"is_cancelled": ctoken.is_cancelled()});
            self.record
                .push(json!({"heard": "prepare_exec", "of": heard}));
        }
        if let Some(e) = says.get("error") {
            return Err(self.record.fails("prepare_exec", e));
        }
        Ok(PrepareOutcome {
            rewrite: match says.get("rewrite") {
                Some(r) => SpecRewrite::from_plain(r)?,
                None => rewrite,
            },
            supplies_environment: says["supplies"] == true,
        })
    }
}

/// The def at `addr`, whose driver asks for a runner, which it can only for one that is declared.
fn runs_in(addr: &str) -> Json {
    def(addr, &json!({"inputs": [declared(addr)]}))
}

/// The runner of the target at `addr`, as an input.
pub fn declared(addr: &str) -> Json {
    let runner = match addr {
        "//p:group" | "//p:not_owned" => "//r:rewrites".to_owned(),
        "//p:in_terminal" => "//r:fails".to_owned(),
        "//p:asks" => "//r:panics".to_owned(),
        _ => addr.replace("//p:", "//r:"),
    };
    json!({
        "ref": {"ref": runner, "output": null, "filters": []}, "mode": "Standard",
        "origin": "Runner", "origin_id": "runner", "annotations": {}, "dep_name": "",
        "hashed": true, "runtime": false,
    })
}

/// Set where a scenario has its process to itself.
pub const ALONE: &str = "HEPH_FIXTURE_ALONE";

/// What heph is asked when a plugin's driver runs a command in the environment
/// of a runner target, and what the driver then runs or fails with. The command
/// is `env`, which prints the environment it was given and nothing else.
///
/// In a process of its own: [`Runners`] is installed for the whole process and
/// found by the request alone, so beside this scenario over another link, one
/// would answer for the other.
pub async fn prepare_exec(link: &dyn Link) -> anyhow::Result<()> {
    if std::env::var_os(ALONE).is_none() {
        let mut test = alone(link, "prepare_exec")?;
        let ended = tokio::time::timeout(PATIENCE, test.env(ALONE, "").output()).await;
        let ended = ended.context("the scenario never ends")??;
        let said = [ended.stdout, ended.stderr].concat();
        anyhow::ensure!(
            ended.status.success(),
            String::from_utf8_lossy(&said).into_owned()
        );
        return Ok(());
    }
    let s = Scenario::new("prepare_exec")?;
    let request = "runs in a runner";
    let env = json!({
        "program": "/usr/bin/env", "args": [], "env": [["FROM", "heph é"], ["RAW", "hex:ff"]],
        "cwd": s.path("root"),
    });
    let mut says = json!({
        "//r:rewrites": {"rewrite": env},
        "//r:supplies": {"rewrite": env, "supplies": true},
        "//r:held": {"held": true},
    });
    let failing = failures();
    let failing = failing.as_object().context("the failures")?;
    for (addr, steps) in failing {
        let fails = steps.get(0).context("the failure")?;
        says = with(&says, &json!({addr.replace("//p:", "//r:"): fails}));
    }
    let heph = Arc::new(Runners {
        record: s.record.clone(),
        request,
        says,
        held: tokio::sync::Semaphore::new(0),
        waiting: tokio::sync::Notify::new(),
    });
    hexecrunner::install_host(Arc::clone(&heph) as _);

    let asks = |runner: &str, spec: &Json, then: Json| {
        let runner = match runner.split_once('|') {
            Some((r, group)) => json!({"ref": r, "output": group}),
            None => json!({"ref": runner}),
        };
        json!([{"prepare_exec": with(spec, &json!({"runner": runner}))}, then])
    };
    let ends = || json!({"reply": {}});
    let fails = || json!({"fail_with_last": null});
    let tool = json!({"program": "tool", "args": ["", "a b"], "env": [["OWN", "1"]]});
    let bare = json!({"program": "/usr/bin/env"});
    // In a terminal: with the rest of a runner's address, and without. Both fail
    // before anything is started, since there is no terminal to start it in.
    let in_terminal = json!([
        {"prepare_exec": {"runner": {"ref": "//r:fails", "output": "", "filters": ["f"]},
                          "program": "/usr/bin/env", "ctty": true}},
        {"prepare_exec": {"runner": {"ref": "//r:fails"}, "program": "/usr/bin/env", "ctty": true}},
        fails(),
    ]);
    let mut run = json!({
        "//p:in_terminal": in_terminal,
        "//p:as_it_is": asks("//r:as_it_is", &bare, ends()),
        "//p:rewrites": asks("//r:rewrites", &tool, ends()),
        "//p:supplies": asks("//r:supplies", &tool, ends()),
        "//p:group": asks("//r:rewrites|g", &tool, ends()),
        "//p:not_owned": asks("//r:rewrites", &tool, fails()),
        "//p:held": asks("//r:held", &bare, fails()),
    });
    for addr in failing.keys() {
        let steps = asks(&addr.replace("//p:", "//r:"), &bare, fails());
        run = with(&run, &json!({addr: steps}));
    }
    let loaded = s.load(link, &json!({"drivers": {"d": {"run": run}}}), json!({}))?;
    let d = of(&loaded, "d")?;
    let live = StdCancellationToken::new();
    let asking = [
        "//p:as_it_is",
        "//p:rewrites",
        "//p:supplies",
        "//p:group",
        "//p:in_terminal",
    ];
    for addr in asking.into_iter().chain(failing.keys().map(String::as_str)) {
        let def = runs_in(addr);
        run_as(&s, d, &def, (request, &live), |_, _| Ok(())).await?;
    }
    let not_owned = runs_in("//p:not_owned");
    run_as(&s, d, &not_owned, ("another", &live), |_, _| Ok(())).await?;

    // The run is cancelled while heph prepares its runner.
    let token = StdCancellationToken::new();
    let held = runs_in("//p:held");
    let cancel = async {
        heph.waiting.notified().await;
        token.cancel();
        // Time for heph's side to hear of it, which it does not.
        tokio::time::sleep(Duration::from_millis(200)).await;
        heph.held.add_permits(1);
        Ok(())
    };
    let run = run_as(&s, d, &held, (request, &token), |_, _| Ok(()));
    futures::future::try_join(run, cancel).await?;
    s.check(loaded).await
}

/// The `PATH` of a command in a runner, for all that a driver says of it. The
/// target declares its runner here, as heph asks for.
///
/// In a process of its own, as [`prepare_exec`].
pub async fn prepare_exec_path(link: &dyn Link) -> anyhow::Result<()> {
    if std::env::var_os(ALONE).is_none() {
        let mut test = alone(link, "prepare_exec_path")?;
        let ended = tokio::time::timeout(PATIENCE, test.env(ALONE, "").output()).await;
        let ended = ended.context("the scenario never ends")??;
        let said = [ended.stdout, ended.stderr].concat();
        anyhow::ensure!(
            ended.status.success(),
            String::from_utf8_lossy(&said).into_owned()
        );
        return Ok(());
    }
    let s = Scenario::new("prepare_exec_path")?;
    let env = |supplies: bool| {
        json!({"supplies": supplies, "rewrite": {
            "program": "/usr/bin/env", "args": [], "env": [["PATH", "/runner"]],
            "cwd": s.path("root"),
        }})
    };
    hexecrunner::install_host(Arc::new(Runners {
        record: s.record.clone(),
        request: "r",
        says: json!({"//r:has_one": env(false), "//r:supplies": env(true)}),
        held: tokio::sync::Semaphore::new(0),
        waiting: tokio::sync::Notify::new(),
    }));
    // The first says nothing of `PATH`, and a fallback can be there and empty.
    let says = [
        json!({}),
        json!({"fallback": ""}),
        json!({"fallback": "hex:2fff"}),
        // The last is `/\xff:/last`.
        json!({"suffix": ["/last", "", "hex:2fff3a2f6c617374"]}),
        json!({"prefix": ["/tools"], "suffix": ["/last:/tools"], "fallback": "/fallback"}),
    ];
    let (mut run, mut defs) = (json!({}), Vec::new());
    for (n, path) in says.iter().enumerate() {
        // The one that has none gives the command back as it came.
        for runner in ["has_none", "has_one", "supplies"] {
            let (addr, runner) = (format!("//p:{runner}_{n}"), format!("//r:{runner}"));
            let asks = json!({"runner": {"ref": runner}, "program": "/usr/bin/env", "path": path});
            let steps = json!([{"prepare_exec": asks}, {"reply": {}}]);
            run = with(&run, &json!({&*addr: steps}));
            let input = json!({"ref": {"ref": runner}, "mode": "Standard", "origin": "Runner",
                               "origin_id": "runner", "hashed": true, "runtime": false});
            defs.push(def(&addr, &json!({"inputs": [input]})));
        }
    }
    let loaded = s.load(link, &json!({"drivers": {"d": {"run": run}}}), json!({}))?;
    let (d, live) = (of(&loaded, "d")?, StdCancellationToken::new());
    for def in &defs {
        run_as(&s, d, def, ("r", &live), |_, _| Ok(())).await?;
    }
    s.check(loaded).await
}

/// A runner that panics in each of its calls, and heph's own that panics as a
/// plugin's driver asks for it. Each may end heph: see [`Scenario::apart`].
pub async fn runner_panics(link: &dyn Link) -> anyhow::Result<()> {
    let s = Scenario::new("runner_panics")?;
    let panics = json!([{"panic": "the script says so"}]);
    let asks = json!({"runner": {"ref": "//r:panics"}, "program": "/usr/bin/env"});
    let script = json!({
        "runners": {"r": {
            "prepare": panics, "route_to_client": panics, "shutdown": panics,
        }},
        "drivers": {"d": {"run": {
            "//p:asks": [{"prepare_exec": asks}, {"fail_with_last": null}],
        }}},
    });
    let loaded = s.load(link, &script, json!({}))?;
    if let Some(call) = apart() {
        let (r, live) = (runner(&loaded, "r")?, StdCancellationToken::new());
        if call == "prepare_exec" {
            hexecrunner::install_host(Arc::new(Runners {
                record: s.record.clone(),
                request: "r",
                says: json!({"//r:panics": {"error": {"panic": null}}}),
                held: tokio::sync::Semaphore::new(0),
                waiting: tokio::sync::Notify::new(),
            }));
            let (d, asks) = (of(&loaded, "d")?, runs_in("//p:asks"));
            run_as(&s, d, &asks, ("r", &live), |_, _| Ok(())).await?;
            return tell(Ok(s.record.last()));
        }
        let ctx = ctx("//p:t", &Json::Null, &live);
        let got = if call == "prepare" {
            let rewrite = SpecRewrite::from_plain(&least())?;
            r.prepare(&ctx, rewrite).await.map(|r| r.to_plain())
        } else if call == "route_to_client" {
            let endpoint = ClientEndpoint::Loopback("127.0.0.1:80".parse()?);
            Ok(route_to_plain(&r.route_to_client(&ctx, &endpoint).await))
        } else {
            r.shutdown();
            Ok(Json::Null)
        };
        return tell(got);
    }
    for call in ["prepare", "route_to_client", "shutdown", "prepare_exec"] {
        s.apart(link, call).await?;
    }
    s.check(loaded).await
}
