//! An engine runs a plugin's driver, whose command runs in an exec runner: `runner` of a target of
//! `fixture/makes.rs`.

use super::engine::{engine_with, made, target};
use super::*;
use hexecrunner::SpecRewrite;
use hexecrunner::registry::{ExecRunner, RunnerCtx};
use hplugin::provider::TargetSpec;
use serde_json::{Value as Json, json};

/// A target with these options that runs in the runner that `runner_json` is about.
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

/// The runner of the fixture, which marks what it runs with the fingerprint.
fn elsewhere(fingerprint: &str, config: Json) -> Json {
    json!({"version": 1, "fingerprint": fingerprint, "runner": "elsewhere", "config": config})
}

/// The variables of `env`, but for the runner's note of what it was asked, which has the run's id.
fn sorted(env: &str) -> Vec<&str> {
    let mut all: Vec<_> = env.lines().collect();
    all.retain(|line| !line.starts_with("ASKED="));
    all.sort_unstable();
    all
}

/// `PATH` as the command gets it, for all that a driver can say of it: the target's tools, what the
/// runner has, and what the driver wants last, each directory once. The fallback is only for a command
/// without a `PATH`, and an empty one is not the same as none.
#[tokio::test(flavor = "multi_thread")]
async fn a_plugins_driver_says_what_is_in_path_beside_its_tools() {
    let own = |env: Json| json!({"version": 1, "fingerprint": "f", "runner": "wrap", "config": {"env": env}});
    let (none, has) = (own(json!({})), own(json!({"PATH": "/runner:/b"})));
    // It says that it brings an environment. What is to be last goes to the side then, for what puts
    // that environment under the command, and there is no fallback.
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
        // As in a target of heph's own drivers.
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

/// In runners of every origin. The target's tools come first in `PATH`, then what the runner has.
#[tokio::test(flavor = "multi_thread")]
async fn a_plugins_driver_runs_its_command_in_a_runner() {
    let own = json!({"version": 1, "fingerprint": "f", "runner": "wrap",
                     "config": {"env": {"MARK": "own"}}});
    let wraps = elsewhere("f", json!({"do": "wraps"}));
    let has_path = elsewhere("f", json!({"do": "wraps", "path": "/runner:/tools"}));
    let both = ["makes", "runs_elsewhere"];
    for (driver, plugins, runner, tools, wanted) in [
        // Of another plugin, of the same one, and heph's own.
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

/// A run whose command got no place in the runner fails, also if its driver passes.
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

/// The same where the target has no runner at all. heph words it, so also a plugin that is built already
/// gets a better text.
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

/// The driver itself notes down what it is told. The build's error would prove nothing, since heph also
/// has the runner's words from the runner.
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

/// A cancel of the target reaches the runner through the plugin and heph, and the target is cancelled
/// then, and not failed.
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

/// The fixture's runner as one of heph's own, that says other things of itself and is never asked.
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

/// What `runner.json` says is in the key of a target that runs there. Who has the runner is not, nor
/// what it says of itself: the same target is a hit whether a plugin or heph has it.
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
