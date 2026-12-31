//! An engine runs a plugin's driver, whose command runs in an exec runner. The driver is
//! `fixture/makes.rs`, and a target names its runner in the option `runner`.

use super::engine::{engine_with, made, target};
use super::*;
use hexecrunner::SpecRewrite;
use hexecrunner::registry::{ExecRunner, RunnerCtx};
use hplugin::provider::TargetSpec;
use serde_json::{Value as Json, json};

/// The target `name`, and the target of the runner that it runs in, which `runner_json` describes.
fn targets(root: &Path, name: &str, tools: &str, runner_json: &Json) -> Vec<TargetSpec> {
    let ran = root.join("ran");
    std::fs::write(&ran, "").expect("a file");
    let file = ran.to_str().expect("a path");
    let runner_json = runner_json.to_string();
    let runner = [("says", &*runner_json), ("file", file)];
    let user = [
        ("says", tools),
        ("runner", "//a:runner.json"),
        ("file", file),
    ];
    vec![
        target("//a:runner.json", &runner),
        target(&format!("//a:{name}"), &user),
    ]
}

/// The `runner.json` of the fixture's runner, which puts the fingerprint into the variable `MARK`.
fn elsewhere(fingerprint: &str, config: Json) -> Json {
    json!({"version": 1, "fingerprint": fingerprint, "runner": "elsewhere", "config": config})
}

/// The variables of `env`, sorted. `ASKED` is left out: it holds the id of the run, which differs each time.
fn sorted(env: &str) -> Vec<&str> {
    let mut all: Vec<_> = env.lines().collect();
    all.retain(|line| !line.starts_with("ASKED="));
    all.sort_unstable();
    all
}

/// `PATH` has the target's tools, then what the runner has, then what the driver wants last, each directory
/// once. The driver's fallback is only for a command without a `PATH`, and an empty fallback is not the same
/// as none. In the table, `?` starts the fallback and `+` a directory that comes last.
#[tokio::test(flavor = "multi_thread")]
async fn a_plugins_driver_says_what_is_in_path_beside_its_tools() {
    let own = |env: Json| json!({"version": 1, "fingerprint": "f", "runner": "wrap", "config": {"env": env}});
    let (none, has) = (own(json!({})), own(json!({"PATH": "/runner:/b"})));
    // This runner says that it brings an environment. What the driver wants last then goes into its own
    // variable, for the program that puts that environment under the command. There is no fallback.
    let brings = elsewhere("f", json!({"do": "wraps", "path": "/runner"}));
    let brings_none = elsewhere("f", json!({"do": "wraps"}));
    let aside = "HEPH_RUNNER_PATH_SUFFIX=/a:/b";
    for (runner, says, wanted) in [
        (&none, "", vec![]),
        (&none, "?", vec!["PATH="]),
        (&none, "?/usr/x:/x", vec!["PATH=/usr/x:/x"]),
        (&none, "+/a +/b", vec!["PATH=/a:/b"]),
        (&none, "? +/a", vec!["PATH=/a"]),
        (&none, "?/x +/a", vec!["PATH=/x:/a"]),
        (&none, "/tools ?/x", vec!["PATH=/tools"]),
        (
            &none,
            "/tools +/b:/tools +/a +/b",
            vec!["PATH=/tools:/b:/a"],
        ),
        (&has, "", vec!["PATH=/runner:/b"]),
        (&has, "+/a +/b", vec!["PATH=/runner:/b:/a"]),
        (&has, "/tools ?/x +/a", vec!["PATH=/tools:/runner:/b:/a"]),
        // Without tools the fallback counts, although the runner has a `PATH`. heph's own drivers do the same.
        (&has, "?/x +/a", vec!["PATH=/x:/runner:/b:/a"]),
        (
            &brings,
            "/tools ?/x +/a +/b",
            vec![aside, "PATH=/tools:/runner"],
        ),
        (&brings, "?/x", vec!["PATH=/runner"]),
        (&brings_none, "?/x", vec![]),
        (&brings_none, "+/a +/b", vec![aside]),
    ] {
        let dir = hcore::fsutil::tempdir().expect("a directory");
        let targets = targets(dir.path(), "user", says, runner);
        let engine = engine_with(
            dir.path(),
            targets,
            &["makes", "runs_elsewhere"],
            Vec::new(),
        );
        let env = made(engine, "//a:user").await.expect("a build");
        let mut paths = sorted(&env);
        paths.retain(|line| line.contains("PATH"));
        assert_eq!(paths, wanted, "{says:?} in {runner}");
    }
}

/// The runner may be of any origin. The target's tools come first in `PATH`, then what the runner has.
#[tokio::test(flavor = "multi_thread")]
async fn a_plugins_driver_runs_its_command_in_a_runner() {
    let own = json!({"version": 1, "fingerprint": "f", "runner": "wrap",
                     "config": {"env": {"MARK": "own"}}});
    let wraps = elsewhere("f", json!({"do": "wraps"}));
    let has_path = elsewhere("f", json!({"do": "wraps", "path": "/runner:/tools"}));
    let both = ["makes", "runs_elsewhere"];
    for (driver, plugins, runner, tools, wanted) in [
        // A runner of another plugin, of the same plugin, and of heph.
        ("makes", &both[..], &wraps, "", vec!["MARK=f", "OWN=own"]),
        (
            "runs_elsewhere.asks",
            &both[1..],
            &has_path,
            "/tools",
            vec!["MARK=f", "OWN=own", "PATH=/tools:/runner"],
        ),
        (
            "makes",
            &both[..1],
            &own,
            "/tools",
            vec!["MARK=own", "OWN=own", "PATH=/tools"],
        ),
    ] {
        let dir = hcore::fsutil::tempdir().expect("a directory");
        let mut targets = targets(dir.path(), "user", tools, runner);
        for target in &mut targets {
            target.driver = driver.to_owned();
        }
        let engine = engine_with(dir.path(), targets, plugins, Vec::new());
        let env = made(engine, "//a:user").await.expect("a build");
        assert_eq!(sorted(&env), wanted, "{driver} in {runner}");
    }
}

/// A run whose command could not run in the runner fails, even if its driver passes.
#[tokio::test(flavor = "multi_thread")]
async fn a_run_fails_if_its_runner_does() {
    let undeclared = "asked to run in the runner input \"//a:other\", and its runner inputs are \
                      \"its runner\" (//a:runner.json)";
    let passed = "passed, and its command could not run in the target's runner";
    for (name, how, wanted) in [
        ("undeclared", "wraps", vec!["//a:undeclared", undeclared]),
        ("undeclared_passes", "wraps", vec![passed, undeclared]),
        ("user", "nonsense", vec!["no such way: \"nonsense\""]),
        ("user", "panics", vec!["a panic in prepare"]),
        ("user", "empties", vec!["Command.program is empty"]),
    ] {
        let dir = hcore::fsutil::tempdir().expect("a directory");
        let runner = elsewhere("f", json!({"do": how}));
        let targets = targets(dir.path(), name, "", &runner);
        let engine = engine_with(dir.path(), targets, &["makes", "runs_elsewhere"], vec![]);
        let made = made(engine, &format!("//a:{name}")).await;
        let why = made.expect_err("a failure");
        assert!(!is_cancelled(&why), "{name} {how}");
        let why = format!("{why:#}");
        for wanted in wanted {
            assert!(why.contains(wanted), "{name} {how}: no {wanted:?} in {why}");
        }
    }
}

/// A run that asks for a runner fails if its target has none, even if its driver passes. The text comes from
/// heph and not from the plugin, so a better text also reaches plugins that are already built.
#[tokio::test(flavor = "multi_thread")]
async fn a_run_without_a_runner_gets_none() {
    for name in ["undeclared", "undeclared_passes"] {
        let dir = hcore::fsutil::tempdir().expect("a directory");
        let ran = dir.path().join("ran");
        std::fs::write(&ran, "").expect("a file");
        let options = [("says", ""), ("file", ran.to_str().expect("a path"))];
        let targets = vec![target(&format!("//a:{name}"), &options)];
        let engine = engine_with(dir.path(), targets, &["makes"], vec![]);
        let made = made(engine, &format!("//a:{name}")).await;
        let why = made.expect_err("a failure");
        assert!(!is_cancelled(&why), "{name}");
        let why = format!("{why:#}");
        let wanted = format!(
            "//a:{name}: driver `makes` asked to run in the runner input \"//a:other\", and it \
             declares no runner. A driver returns the runner from `parse` as one hashed input with \
             the origin `Runner`"
        );
        assert!(why.contains(&wanted), "{name}: no {wanted:?} in {why}");
    }
}

/// The driver writes the error that it gets into a file, which this test reads. The error of the build
/// would prove nothing, since heph also has the runner's error from the runner itself.
#[tokio::test(flavor = "multi_thread")]
async fn a_driver_does_not_hear_a_secret_in_the_error_of_its_runner() {
    const SECRET: &str = "runner-secret-0123456789";
    logs::add_log_redaction("elsewhere", [SECRET]);
    let dir = hcore::fsutil::tempdir().expect("a directory");
    let runner = elsewhere("f", json!({"do": format!("to /etc/x with {SECRET}!")}));
    let targets = targets(dir.path(), "hears", "", &runner);
    let engine = engine_with(dir.path(), targets, &["makes", "runs_elsewhere"], vec![]);
    let made = made(engine, "//a:hears").await;
    made.expect_err("a failure");
    let heard = std::fs::read_to_string(dir.path().join("ran")).expect("a file");
    assert!(!heard.contains(SECRET), "{heard}");
    let rest = "no such way: \"to /etc/x with [redacted]!\"";
    assert!(heard.contains(rest), "{heard}");
}

/// A cancel of the target reaches the runner through the plugin and heph. The target then counts as
/// cancelled, not as failed.
#[tokio::test(flavor = "multi_thread")]
async fn a_cancel_reaches_a_runner_that_a_run_asked_for() {
    let dir = hcore::fsutil::tempdir().expect("a directory");
    let says = dir.path().join("says");
    std::fs::write(&says, "").expect("a file");
    let runner = elsewhere("f", json!({"do": "waits", "says": says}));
    let targets = targets(dir.path(), "user", "", &runner);
    let engine = engine_with(
        dir.path(),
        targets,
        &["makes", "runs_elsewhere"],
        Vec::new(),
    );
    let (addr, state) = (
        parse_addr("//a:user").expect("an address"),
        engine.new_state(),
    );
    let all = ResultOptions::default();
    let result = engine
        .clone()
        .result_addr(state.clone(), &addr, OutputMatcher::All, &all);
    let stops = async {
        super::runs::until(&says, "waits\n").await;
        state.ctoken().cancel();
    };
    let ends = tokio::time::timeout(LONG, futures::future::join(result, stops)).await;
    let (result, ()) = ends.expect("it does not hang");
    let why = result.map(drop).expect_err("it was stopped");
    assert!(is_cancelled(&why), "{why:#}");
    super::runs::until(&says, "waits\nstopped\n").await;
}

/// One of heph's own runners, with the name of the fixture's. It describes itself differently, and a cache
/// hit never asks it.
struct Linked;

#[async_trait::async_trait]
impl ExecRunner for Linked {
    fn name(&self) -> &str {
        "elsewhere"
    }

    async fn prepare(&self, _: &RunnerCtx<'_>, _: SpecRewrite) -> anyhow::Result<SpecRewrite> {
        anyhow::bail!("it was asked")
    }
}

/// The content of `runner.json` is in the key of a target that runs there. Who provides the runner is not,
/// nor is what the runner says of itself: the target is a hit whether a plugin or heph provides it.
#[tokio::test(flavor = "multi_thread")]
async fn the_fingerprint_of_a_runner_decides_a_targets_key() {
    let dir = hcore::fsutil::tempdir().expect("a directory");
    let (wraps, other) = (json!({"do": "wraps"}), json!({"do": "wraps", "path": "/x"}));
    for (fingerprint, config, linked, runs, mark) in [
        ("1", &wraps, false, "runner.json user ", "MARK=1"),
        ("1", &wraps, false, "", "MARK=1"),
        ("1", &wraps, true, "", "MARK=1"),
        ("2", &wraps, false, "runner.json user ", "MARK=2"),
        ("2", &other, false, "runner.json user ", "MARK=2"),
        ("2", &other, true, "", "MARK=2"),
    ] {
        let runner = elsewhere(fingerprint, config.clone());
        let targets = targets(dir.path(), "user", "", &runner);
        let engine = if linked {
            engine_with(dir.path(), targets, &["makes"], vec![Arc::new(Linked)])
        } else {
            engine_with(
                dir.path(),
                targets,
                &["makes", "runs_elsewhere"],
                Vec::new(),
            )
        };
        let at = format!("{fingerprint} {config} {linked}");
        let env = made(engine, "//a:user").await.expect("a build");
        assert!(sorted(&env).contains(&mark), "{at}: {env}");
        let ran = std::fs::read_to_string(dir.path().join("ran")).expect("a file");
        assert_eq!(ran, runs, "{at}");
    }
}
