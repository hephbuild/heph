//! Tests of the plugin over heph's plugin interface: what heph sees of it once
//! it is loaded. The report of the loaded hook must equal the report of the same
//! hook called directly.

use crate::{ConfigErrorHook, GhaHook, HookOptions, credential, release};
use hcore::events::test_support::{addr, cache_stream};
use hcore::events::{BuildEvent, BuildEventKind, FailureRecord, LogRef};
use hcore::htvalue::Value;
use hplugin::credential::declare::testing::call_with;
use hplugin::credential::kit::testing::material;
use hplugin::diagnostic::{Diagnostic, Stage};
use hplugin::hook::Hook;
use plugin_abi::agree::Switches;
use plugin_abi::protocol::heph_hello;
use plugin_testkit::same::{self, Args};
use plugin_testkit::{Components, Loaded, Plugin};
use serde_json::json;
use std::path::Path;
use std::sync::Arc;

/// How the hook receives the events of a build.
#[derive(Debug, Clone, Copy)]
pub(crate) enum Seam {
    /// The test calls the hook directly.
    Direct,
    /// The hook belongs to a loaded plugin.
    Loaded,
    /// The hook belongs to a plugin loaded by a heph that speaks only protocol number 1.
    LoadedAtOne,
}

pub(crate) const SEAMS: [Seam; 2] = [Seam::Direct, Seam::Loaded];

impl Seam {
    /// Sends the `events` of a build to `hook`, and waits for the hook to end as heph does.
    pub(crate) async fn tell(self, hook: impl Hook + 'static, events: &[BuildEvent]) {
        let hook: Arc<dyn Hook> = Arc::new(hook);
        let home = tempfile::tempdir().expect("tempdir");
        // Held until the hook ends, because dropping it unloads the hook's plugin.
        let mut loaded: Option<Loaded> = None;
        let there: Arc<dyn Hook> = match self {
            Self::Direct => hook,
            Self::Loaded | Self::LoadedAtOne => {
                let make = move |_| Ok(Plugin::new().hook(hook));
                let mut load = plugin_testkit::load("gh", home.path(), home.path());
                if matches!(self, Self::LoadedAtOne) {
                    let own = heph_hello("heph").expect("heph's hello");
                    let one = Switches::parse(Some("1".as_ref()), None, &own);
                    load.switches = one.expect("number 1");
                }
                let made = plugin_testkit::loaded_with(load, make);
                let made = loaded.insert(made.expect("load"));
                let (name, hook) = made.hooks.first().expect("the hook");
                assert_eq!(name, "gha");
                Arc::clone(hook)
            }
        };
        let events = events.to_vec();
        let end = tokio::runtime::Handle::current();
        // The hook blocks, and a worker of the test's runtime must not block.
        let told = tokio::task::spawn_blocking(move || {
            for event in &events {
                there.on_event(event);
            }
            there.on_close();
            end.block_on(there.drain());
        });
        told.await.expect("the hook is told");
    }
}

fn ev(at_unix_ms: u64, kind: BuildEventKind) -> BuildEvent {
    BuildEvent {
        fetch: None,
        at_unix_ms,
        kind,
    }
}

/// How a target ended.
enum End<'a> {
    /// Its own run failed: the message, and the path of its log.
    Failed(&'a str, Option<&'a Path>),
    /// The target with this address failed, and this one depends on it.
    Skipped(&'a str),
    Stopped,
    Built,
}

/// The event that heph's engine sends for `how`. The error text of a failure is
/// the message of its record.
fn end(of: &str, how: End<'_>) -> BuildEventKind {
    let (error, upstream, failure) = match how {
        End::Failed(message, log) => {
            let mut record = FailureRecord::new(Diagnostic::new(Stage::Run, message));
            record.log = log.map(|log| LogRef {
                path: Some(log.display().to_string()),
                fill_id: Some("f".to_owned()),
                ..LogRef::default()
            });
            (Some(message.to_owned()), None, Some(Box::new(record)))
        }
        End::Skipped(root) => {
            let why = format!("dependency failed (root: {root})");
            (Some(why), Some(root.to_owned()), None)
        }
        End::Stopped => (Some("cancelled".to_owned()), None, None),
        End::Built => (None, None, None),
    };
    BuildEventKind::ResultEnd {
        exit_status: failure.as_ref().map(|_| "exit status: 2".to_owned()),
        exit_code: failure.as_ref().map(|_| 2),
        cancelled: matches!(how, End::Stopped),
        addr: addr(of),
        error,
        upstream_of: upstream,
        failure,
        duplicate: false,
        upstream_file: None,
        path: Vec::new(),
        left_behind: None,
        timed_out: None,
        log_tail: None,
    }
}

/// How `//a:broken` fails.
const MESSAGE: &str = "run `cc`: exit status: 2\n| a | <b> *c* `d`\n\tat x.c:3 — é";

/// A build with cached, built, failed, skipped and stopped targets, and one file
/// that did not evaluate.
pub(crate) fn failed_build(log: Option<&Path>) -> Vec<BuildEvent> {
    let file = "bad/BUILD".to_owned();
    let file_error = "bad/BUILD:3: unexpected `)`";
    let all = [
        "//a:slow",
        "//a:broken",
        "//b:needs",
        "//b:needs2",
        "//c:stopped",
    ];
    let mut events = vec![
        ev(
            1_000,
            BuildEventKind::RequestConfig {
                max_workers: 4,
                fail_fast: true,
                scratch_disabled: true,
                resources: [("cpu".to_owned(), Some(4_000_000))].into(),
                units: [("cpu".to_owned(), "cpu".to_owned())].into(),
            },
        ),
        ev(
            1_001,
            BuildEventKind::Matched {
                addrs: all.map(str::to_owned).to_vec(),
                complete: true,
            },
        ),
    ];
    events.extend(cache_stream());
    for of in all {
        let started = BuildEventKind::ResultStart {
            addr: of.to_owned(),
        };
        events.push(ev(2_000, started));
        let ran = BuildEventKind::ExecuteStart {
            addr: of.to_owned(),
            driver: "exec".to_owned(),
            cache: true,
            declared: None,
            reserved: None,
            queued_ms: None,
            admitted: None,
            output_groups: Vec::new(),
            log_not_streamed: false,
        };
        events.push(ev(2_100, ran));
    }
    let record = FailureRecord::new(Diagnostic::new(Stage::Run, file_error));
    events.extend([
        ev(50_000, end("//a:slow", End::Built)),
        ev(51_000, end("//a:broken", End::Failed(MESSAGE, log))),
        ev(51_100, end("//b:needs", End::Skipped("//a:broken"))),
        ev(51_200, end("//b:needs2", End::Skipped("//a:broken"))),
        ev(
            51_300,
            BuildEventKind::FileFailed {
                file,
                entry: addr("//bad:x"),
                error: file_error.to_owned(),
                path: Vec::new(),
                failure: Some(Box::new(record)),
            },
        ),
        ev(52_000, end("//c:stopped", End::Stopped)),
    ]);
    events
}

/// What the hook writes for `events` over `seam`: the summary and the JSON, each
/// `None` if the hook did not write it. Both files are in `dir`, and the report
/// names that path.
async fn report(seam: Seam, dir: &Path, events: &[BuildEvent]) -> [Option<String>; 2] {
    let files = ["summary.md", "heph.json"].map(|name| dir.join(name));
    let [summary, json] = files.clone();
    let options = HookOptions {
        summary_path: Some(summary),
        json_path: Some(json),
        annotations: false,
        ..HookOptions::default()
    };
    seam.tell(GhaHook::new(options), events).await;
    files.map(|file| {
        let text = std::fs::read_to_string(&file).ok()?;
        std::fs::remove_file(&file).expect("make room for the next one");
        Some(text)
    })
}

/// The report of a failed build is the same, byte for byte, from a loaded hook.
/// It has the message and the log of each failure, the targets it blocked, and
/// the targets that were stopped.
#[tokio::test(flavor = "multi_thread")]
async fn a_failed_build_is_reported_as_by_the_hook_itself() {
    let dir = tempfile::tempdir().expect("tempdir");
    let log = dir.path().join("log.txt");
    std::fs::write(&log, "x.c:3: error: from the log\n").expect("the log");
    let manifest = r#"{"version":1,"addr":"//a:broken","failed_at":1,"fill_id":"f"}"#;
    std::fs::write(dir.path().join("manifest.json"), manifest).expect("the manifest");
    let events = failed_build(Some(&log));
    let direct = report(Seam::Direct, dir.path(), &events).await;
    let loaded = report(Seam::Loaded, dir.path(), &events).await;
    assert_eq!(loaded, direct);
    let [Some(summary), Some(json)] = loaded else {
        panic!("no report: {loaded:?}");
    };
    for says in [
        "//a:broken",
        "from the log",
        "bad/BUILD:3",
        "//c:stopped",
        "//a:slow",
    ] {
        assert!(summary.contains(says), "no `{says}`: {summary}");
    }
    let json: serde_json::Value = serde_json::from_str(&json).expect("JSON");
    assert_eq!(json["targets"]["blocked"], 2, "{json}");
    // The JSON has the whole message. The summary has only its first line.
    assert_eq!(json["failures"][0]["message"], MESSAGE, "{json}");
}

/// Another run can replace the log of the failed target before the report is written. The report
/// then leaves the log out. Over protocol number 1, heph cannot say which run wrote the log of the
/// failure, so the report shows the log that is there.
#[tokio::test(flavor = "multi_thread")]
async fn a_log_that_a_newer_run_replaced_is_left_out_where_the_id_arrives() {
    let dir = tempfile::tempdir().expect("tempdir");
    let log = dir.path().join("log.txt");
    let events = failed_build(Some(&log));
    for (id, seam, shown) in [
        ("f", Seam::Direct, true),
        ("f", Seam::Loaded, true),
        ("f", Seam::LoadedAtOne, true),
        ("newer", Seam::Direct, false),
        ("newer", Seam::Loaded, false),
        ("newer", Seam::LoadedAtOne, true),
    ] {
        std::fs::write(&log, "x.c:3: error: from the log\n").expect("the log");
        let manifest =
            format!(r#"{{"version":1,"addr":"//a:broken","failed_at":1,"fill_id":"{id}"}}"#);
        std::fs::write(dir.path().join("manifest.json"), manifest).expect("the manifest");
        let [Some(summary), Some(_)] = report(seam, dir.path(), &events).await else {
            panic!("no report: {id}, {seam:?}");
        };
        assert!(summary.contains("//a:broken"), "{id}, {seam:?}: {summary}");
        let has = summary.contains("from the log");
        assert_eq!(has, shown, "{id}, {seam:?}: {summary}");
    }
}

/// A command that builds nothing sends no event, and the hook then writes no file.
#[tokio::test(flavor = "multi_thread")]
async fn no_event_is_no_report() {
    let dir = tempfile::tempdir().expect("tempdir");
    for seam in SEAMS {
        let report = report(seam, dir.path(), &[]).await;
        assert_eq!(report, [None, None], "{seam:?}");
    }
}

/// A plugin with a bad option gets a hook that only logs the error. That hook must
/// take events and end like any other.
#[tokio::test(flavor = "multi_thread")]
async fn a_hook_with_a_bad_option_ends_as_any() {
    for seam in SEAMS {
        let hook = ConfigErrorHook::new(&anyhow::anyhow!("hook.enable: expected a boolean"));
        seam.tell(hook, &failed_build(None)).await;
    }
}

/// The loaded plugin, without its hook.
pub(crate) fn linked() -> Loaded {
    let mut functions = release::functions("gh");
    functions.extend(credential::functions("gh"));
    let all = Components {
        functions,
        presenters: credential::presenters(),
        sources: credential::sources(),
        ..Components::default()
    };
    all.loaded("gh").expect("load")
}

#[tokio::test(flavor = "multi_thread")]
async fn the_functions_are_the_plugins() {
    let s = |v: &str| Value::String(v.to_owned());
    let asset = |repo: &str| {
        [
            ("name", s("tool")),
            ("repo", s(repo)),
            ("tag", s("v1")),
            ("asset", s("tool.tar.gz")),
        ]
    };
    let (fetched, refused) = (asset("o/r"), asset("no-owner"));
    let unpacked = [&fetched[..], &[("extract", Value::Bool(true))]].concat();
    let private = [&fetched[..], &[("credentials", s("//auth:gh"))]].concat();
    let app = [
        ("app_id", s("123456")),
        ("private_key_env", s("GH_APP_PRIVATE_KEY")),
        ("owner", s("acme")),
        ("api_url", s("https://api.github.com")),
    ];
    let scoped = [&app[..], &[("repositories", s("private-tool"))]].concat();
    let unscoped = [&app[..], &[("repositories", Value::List(Vec::new()))]].concat();
    let calls: [(&str, Args<'_>); 16] = [
        ("app_token", &app),
        ("app_token", &scoped),
        ("app_token", &unscoped),
        ("app_token", &app[..1]),
        ("release_asset", &fetched),
        ("release_asset", &unpacked),
        ("release_asset", &private),
        ("release_asset", &refused),
        ("cli_token", &[("tools", s("//tools:gh"))]),
        ("cli_token", &[]),
        ("job_token", &[]),
        ("job_token", &[("nope", Value::Int(1))]),
        ("actions_id_token", &[("audience", s("sts.example"))]),
        ("actions_id_token", &[("audience", Value::Int(1))]),
        ("present", &[("hosts", s("ghe.example"))]),
        ("present", &[("hosts", Value::Int(1))]),
    ];
    let mut here = release::functions("gh");
    here.extend(credential::functions("gh"));
    let mut there = linked();
    // The last two take their hosts by position.
    let by_position = [&mut here, &mut there.functions].map(|all| {
        let first = all.len() - 2;
        all.split_off(first)
    });
    same::functions(&here, &there, &calls);
    let [here, there] = by_position;
    let names: Vec<_> = here.iter().map(|f| &*f.name).collect();
    assert_eq!(names, ["git", "netrc"]);
    for (here, there) in here.iter().zip(&there) {
        assert_eq!(
            [&here.name, &here.doc],
            [&there.name, &there.doc],
            "as declared"
        );
        for hosts in [vec![s("ghe.example")], vec![], vec![Value::Int(1)]] {
            let answer = call_with(here, hosts.clone(), &[]);
            // Without a host, `netrc` uses the host of the API.
            let taken = hosts == [s("ghe.example")] || (hosts.is_empty() && here.name == "netrc");
            assert_eq!(answer.is_ok(), taken, "{answer:?}");
            same::result(answer, call_with(there, hosts, &[]));
        }
    }
}

#[tokio::test(flavor = "multi_thread")]
async fn the_presenter_is_the_plugins() {
    let there = linked();
    let [git] = &there.presenters[..] else {
        panic!("{there:?}");
    };
    let configs = [
        json!({ "hosts": ["github.com", "GHE.example"] }),
        json!({}),
        json!({ "hosts": [] }),
    ];
    same::presenter(&credential::Git, &**git, &[], &configs).await;
    let hosts = |host: &str| json!({ "hosts": [host] });
    let two = [hosts("github.com"), hosts("ghe.example")];
    same::merge(&credential::Git, &**git, two).await;
}

/// git gets the token, and no error contains a secret of the credential.
#[tokio::test(flavor = "multi_thread")]
async fn the_helper_answers_git_and_tells_no_secret() {
    use hplugin::credential::{CredentialPresenter as _, RespondRequest};
    let there = linked();
    let git = there.presenters.first().expect("the presenter");
    let asked = |stdin: &str, field: &str| RespondRequest {
        operation: Some("get".to_owned()),
        stdin: stdin.to_owned(),
        material: material(&[(field, "SECRETt")], Some(1_893_456_000)),
        config: Some(json!({ "hosts": ["github.com"] })),
    };
    let of_github = "protocol=https\nhost=github.com\n\n";
    let answer = git.respond(&asked(of_github, "token")).await;
    let answer = String::from_utf8(answer.expect("an answer")).expect("UTF-8");
    assert!(answer.contains("password=SECRETt\n"), "{answer}");
    for (stdin, field, says) in [
        (of_github, "nothing", "token"),
        (
            "protocol=https\nhost=other.example\n\n",
            "token",
            "other.example",
        ),
        ("password SECRETt\n\n", "token", "line 1"),
    ] {
        let request = asked(stdin, field);
        let refused = git.respond(&request).await.expect_err(says);
        same::no_secret(&refused, says);
        same::result(credential::Git.respond(&request).await, Err(refused));
    }
}
