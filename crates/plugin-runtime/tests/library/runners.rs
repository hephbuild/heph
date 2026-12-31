//! A plugin's exec runner: how it rewrites a command, and how the processes that it keeps for later
//! runs end.

use super::*;
use hexecrunner::SpecRewrite;
use hexecrunner::client::{ClientEndpoint, ClientRoute};
use hexecrunner::registry::{ExecRunner, RunnerCtx};
use serde_json::{Value as Json, json};
use std::ffi::OsString;
use std::os::unix::ffi::OsStringExt as _;

/// The plugin's only runner, with the hold that keeps the plugin's processes alive. The other
/// components of the plugin are dropped.
fn runner() -> Held<Arc<dyn ExecRunner>> {
    let loaded = loaded("runs_elsewhere").expect("a plugin");
    let [runner] = <[_; 1]>::try_from(loaded.runners).ok().expect("one runner");
    Held(runner, loaded.hold)
}

const ADDR: &str = "//tools:env";

fn ctx<'a>(config: &'a Json, token: &'a StdCancellationToken) -> RunnerCtx<'a> {
    RunnerCtx {
        addr: ADDR,
        fingerprint: "print",
        config,
        visible_dirs: &[],
        request_id: Some("r1"),
        ctoken: token,
        tty: true,
    }
}

fn command() -> SpecRewrite {
    SpecRewrite {
        program: "/bin/tool".into(),
        args: vec!["".into(), OsString::from_vec(vec![0xff, 0]), SECRET.into()],
        env: vec![
            ("RAW".into(), OsString::from_vec(vec![0xfe])),
            ("TOKEN".into(), SECRET.into()),
        ],
        cwd: "/work".into(),
    }
}

/// Every byte of the command reaches the runner and comes back. Only a variable whose name no process
/// can be given, such as `=a`, is left out.
#[tokio::test(flavor = "multi_thread")]
async fn a_runner_rewrites_a_command() {
    let (runner, token) = (runner(), StdCancellationToken::new());
    // Not `runs_elsewhere.elsewhere`: a `runner.json` uses the name that the plugin gives the runner.
    assert_eq!(runner.name(), "elsewhere");
    assert!(runner.supplies_environment());
    assert!(!runner.pins_presented_files());

    let config = json!({"do": "wraps"});
    let dirs = ["/h".into(), "/w w".into()];
    let ctx = RunnerCtx {
        visible_dirs: &dirs,
        ..ctx(&config, &token)
    };
    let mut asked = command();
    asked.env.push(("=a".into(), "lost".into()));
    let got = runner.prepare(&ctx, asked).await.expect("a command");
    let wanted = command();
    let mut args: Vec<OsString> = vec![
        r#"ASKED=//tools:env Some("r1") true ["/h", "/w w"]"#.into(),
        "MARK=print".into(),
        "/bin/tool".into(),
    ];
    args.extend(wanted.args);
    assert_eq!(
        got,
        SpecRewrite {
            program: "/usr/bin/env".into(),
            args,
            ..command()
        }
    );
}

/// A target can reach heph only if its runner answers that the route is direct. Any failure to answer
/// means that there is no route.
#[tokio::test(flavor = "multi_thread")]
async fn only_a_direct_route_is_one() {
    let (runner, token) = (runner(), StdCancellationToken::new());
    let v4 = ClientEndpoint::Loopback("127.0.0.1:80".parse().expect("an address"));
    let v6 = ClientEndpoint::Loopback("[::1]:80".parse().expect("an address"));
    let none = "the exec runner `elsewhere` could not say how its target reaches this host: ";
    for (route, endpoint, wanted) in [
        ("direct", &v4, None),
        ("no way in", &v4, Some("no way in".to_owned())),
        ("", &v4, Some(String::new())),
        (
            "panics",
            &v4,
            Some(format!(
                "{none}plugin `runs_elsewhere` panicked in runner `runs_elsewhere.elsewhere` \
                 during route_to_client(//tools:env): a panic in route_to_client \
                 (HEPH_LOG=info,plugin_sdk::seam_panic=debug logs where it panicked)"
            )),
        ),
        (
            "direct",
            &v6,
            Some(format!(
                "{none}HostRouteRequest.endpoint: Loopback.ip is ::1, and it is 127.0.0.1"
            )),
        ),
    ] {
        let config = json!({"route": route});
        let ctx = ctx(&config, &token);
        let reason = match runner.route_to_client(&ctx, endpoint).await {
            // Only the reason after a panic names the guest that the plugin may be.
            ClientRoute::Unreachable { reason } if route == "panics" => {
                Some(without_guest("runs_elsewhere", &reason))
            }
            ClientRoute::Unreachable { reason } => Some(reason),
            _ => None,
        };
        assert_eq!(reason, wanted, "{route:?} of {endpoint}");
    }
}

/// The directory of the file `says`, to which the runner writes what it does.
struct Says(tempfile::TempDir);

impl Says {
    fn new() -> Self {
        Self(tempfile::tempdir().expect("a directory"))
    }

    fn config(&self, how: &str) -> Json {
        json!({"do": how, "says": self.0.path().join("says")})
    }

    fn lines(&self) -> Vec<String> {
        let text = std::fs::read_to_string(self.0.path().join("says")).unwrap_or_default();
        text.lines().map(str::to_owned).collect()
    }

    async fn until(&self, line: &str) {
        let waits = async {
            while !self.lines().iter().any(|has| has == line) {
                tokio::time::sleep(Duration::from_millis(2)).await;
            }
        };
        let waited = tokio::time::timeout(LONG, waits).await;
        assert!(waited.is_ok(), "no {line:?} in {:?}", self.lines());
    }
}

/// When heph stops a call, it tells the runner, which has two seconds to end the call. The target is
/// then cancelled and not failed, whatever the runner did.
#[tokio::test(flavor = "multi_thread")]
async fn a_stopped_prepare_ends() {
    let runner = runner();
    for (how, last) in [("waits", "stopped"), ("ignores", "dropped")] {
        let (says, token) = (Says::new(), StdCancellationToken::new());
        let config = says.config(how);
        let ctx = ctx(&config, &token);
        let stops = async {
            says.until("waits").await;
            token.cancel();
        };
        let both = futures::future::join(runner.prepare(&ctx, command()), stops);
        let (ended, ()) = tokio::time::timeout(LONG, both).await.expect("it ends");
        let why = ended.expect_err("it was stopped");
        assert!(is_cancelled(&why), "{how}: {why:#}");
        says.until(last).await;
    }
}

/// heph can also stop its question about the route. Otherwise a container engine that does not answer
/// would hold a target that is already cancelled. The answer is then that there is no route.
#[tokio::test(flavor = "multi_thread")]
async fn a_stopped_route_question_ends() {
    let runner = runner();
    let endpoint = ClientEndpoint::Loopback("127.0.0.1:80".parse().expect("an address"));
    let nobody_said = "the exec runner `elsewhere` could not say how its target reaches this host: \
                       cancelled";
    for (how, last, wanted) in [
        ("waits", "stopped", "it was stopped"),
        ("ignores", "dropped", nobody_said),
    ] {
        let (says, token) = (Says::new(), StdCancellationToken::new());
        let mut config = says.config("wraps");
        config["route"] = how.into();
        let ctx = ctx(&config, &token);
        let stops = async {
            says.until("waits").await;
            token.cancel();
        };
        let both = futures::future::join(runner.route_to_client(&ctx, &endpoint), stops);
        let (route, ()) = tokio::time::timeout(LONG, both).await.expect("it ends");
        let ClientRoute::Unreachable { reason } = route else {
            panic!("{how}: a route");
        };
        assert_eq!(reason, wanted, "{how}");
        says.until(last).await;
    }
}

/// The fixture ends the process that a call started when the token of that call is cancelled. After the
/// call has answered, nothing cancels its token, not even heph's cancel of the target that asked. A call
/// that heph drops before its answer has its token cancelled.
#[tokio::test(flavor = "multi_thread")]
async fn an_environment_outlives_the_call_that_started_it() {
    init_with_sink(Box::new(Supervisor));
    let (runner, says, token) = (runner(), Says::new(), StdCancellationToken::new());
    let starts = says.config("starts");
    let first = runner.prepare(&ctx(&starts, &token), command()).await;
    let first = first.expect("a command");
    token.cancel();
    let lines = says.lines();
    assert_eq!(lines.len(), 1, "one process: {lines:?}");

    // Give the runner enough time to hear of the cancel above. The process of this second call, which is
    // dropped, ends only once the runner has heard of a later cancel.
    let slow = Says::new();
    let (is_slow, live) = (slow.config("is_slow"), StdCancellationToken::new());
    let ctx_slow = ctx(&is_slow, &live);
    let pid = async {
        loop {
            if let Some(line) = slow.lines().first() {
                break line.strip_prefix("started ").expect("a pid").to_owned();
            }
            tokio::time::sleep(Duration::from_millis(2)).await;
        }
    };
    let pid = tokio::select! {
        _ = runner.prepare(&ctx_slow, command()) => panic!("it never answers"),
        pid = tokio::time::timeout(LONG, pid) => pid.expect("it starts"),
    };
    slow.until(&format!("ended {pid}")).await;

    let again = runner.prepare(&ctx(&starts, &live), command()).await;
    assert_eq!(again.expect("a command"), first);
    assert_eq!(says.lines(), lines);
}

/// The processes that a runner keeps end with the runner. An earlier call that was dropped, was stopped or
/// panicked neither ends them early nor keeps them alive.
#[tokio::test(flavor = "multi_thread")]
async fn what_a_runner_keeps_is_gone_at_the_end() {
    // Without a supervisor heph tracks no process, and kills none.
    init_with_sink(Box::new(Supervisor));
    for (before, shut_down) in [
        ("nothing", true),
        ("a dropped call", true),
        ("a stopped call", true),
        ("a panic", true),
        // `shutdown` panics and ends no process, so heph kills the processes that it tracks.
        ("dies_at_the_end", true),
        ("nothing", false),
    ] {
        let (runner, says) = (runner(), Says::new());
        let token = StdCancellationToken::new();
        let starts = says.config("starts");
        let pid = |got: SpecRewrite| {
            let mark = got.args.get(1).expect("a mark").to_str().expect("UTF-8");
            mark.strip_prefix("MARK=").expect("a mark").to_owned()
        };
        let base = ctx(&starts, &token);
        let ask = |ctx| {
            let runner = &runner;
            async move {
                let got = runner.prepare(&ctx, command()).await;
                pid(got.expect("a command"))
            }
        };
        let dirs = ["/w".into()];
        let first = ask(RunnerCtx { ..base }).await;
        let others = [
            ask(RunnerCtx {
                addr: "//tools:other",
                ..base
            })
            .await,
            ask(RunnerCtx {
                fingerprint: "other",
                ..base
            })
            .await,
            ask(RunnerCtx {
                visible_dirs: &dirs,
                ..base
            })
            .await,
        ];

        let waits = says.config("waits");
        match before {
            "nothing" => {}
            "a dropped call" => {
                let ctx = ctx(&waits, &token);
                let call = runner.prepare(&ctx, command());
                tokio::select! {
                    _ = call => panic!("it waits"),
                    () = says.until("waits") => {}
                }
            }
            "a stopped call" => {
                let stopped = StdCancellationToken::new();
                stopped.cancel();
                let ended = runner.prepare(&ctx(&waits, &stopped), command()).await;
                assert!(is_cancelled(&ended.expect_err("stopped")));
            }
            "a panic" => {
                let config = says.config("panics");
                let ended = runner.prepare(&ctx(&config, &token), command()).await;
                let why = format!("{:#}", ended.expect_err("a panic"));
                assert!(why.contains(": a panic in prepare"), "{why}");
                hides(&why);
            }
            how => {
                let config = says.config(how);
                let ended = runner.prepare(&ctx(&config, &token), command()).await;
                ended.expect("a command");
            }
        }
        assert_eq!(ask(RunnerCtx { ..base }).await, first, "{before}");
        let ended = |lines: Vec<String>| lines.iter().any(|line| line.starts_with("ended"));
        assert!(!ended(says.lines()), "{before}: {:?}", says.lines());

        if shut_down {
            let ends = runner.clone();
            let twice = move || {
                ends.shutdown();
                ends.shutdown();
            };
            let done = tokio::task::spawn_blocking(twice);
            let done = tokio::time::timeout(LONG, done).await.expect("it returns");
            done.expect("no panic of the plugin's in heph");
        }
        drop(runner);
        let mut all = others.to_vec();
        all.push(first);
        for pid in &all {
            says.until(&format!("ended {pid}")).await;
        }
        let mut lines = says.lines();
        lines.retain(|line| line.starts_with("started") || line.starts_with("ended"));
        lines.sort_unstable();
        lines.dedup();
        assert_eq!(lines.len(), 8, "{before}: one process each: {lines:?}");
    }
}

/// Neither an error of the runner nor a line of heph's log shows the arguments or the environment of a
/// command.
#[tokio::test(flavor = "multi_thread")]
async fn no_secret_of_a_command_is_shown() {
    listen();
    let (runner, token) = (runner(), StdCancellationToken::new());
    for (how, says) in [
        ("empties", "Command.program is empty"),
        ("panics", "a panic in prepare"),
        ("nothing", "no such way: \"nothing\""),
    ] {
        let config = json!({"do": how});
        let ended = runner.prepare(&ctx(&config, &token), command()).await;
        let why = ended.expect_err("it fails");
        let text = format!("{why:#}");
        assert!(
            text.starts_with("exec runner //tools:env: preparing: "),
            "{text}"
        );
        assert!(text.contains(says), "{text}");
        assert!(!is_cancelled(&why), "{text}");
        error_hides(&why);
    }
    log_hides();
}
