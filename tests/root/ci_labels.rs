//! How CI treats a PR's labels: the gate reads them live, and `ci/force-ci`
//! alone re-runs CI. The scripts run as Actions would run them, against fakes.

use serde_yaml::Value;
use std::os::unix::fs::PermissionsExt;
use std::path::Path;
use std::process::{Command, Output};

pub(crate) fn load(name: &str) -> Value {
    let path = Path::new(env!("CARGO_MANIFEST_DIR"))
        .join(".github/workflows")
        .join(name);
    serde_yaml::from_str(&std::fs::read_to_string(&path).expect("reading a workflow"))
        .expect("a workflow parses as YAML")
}

pub(crate) fn at<'a>(v: &'a Value, path: &[&str]) -> &'a Value {
    path.iter().fold(v, |v, key| {
        v.get(key)
            .unwrap_or_else(|| panic!("no `{key}` in {path:?}"))
    })
}

/// The `run` of the step of `job` whose `key` is `value`.
pub(crate) fn script<'a>(wf: &'a Value, job: &str, key: &str, value: &str) -> &'a str {
    at(wf, &["jobs", job, "steps"])
        .as_sequence()
        .expect("steps are a list")
        .iter()
        .find(|s| s.get(key).and_then(Value::as_str) == Some(value))
        .and_then(|s| s.get("run"))
        .and_then(Value::as_str)
        .unwrap_or_else(|| panic!("`{job}` has no script with {key}: {value}"))
}

pub(crate) fn executable(path: &Path, body: &str) {
    std::fs::write(path, body).expect("writing a fake");
    std::fs::set_permissions(path, std::fs::Permissions::from_mode(0o755))
        .expect("making a fake executable");
}

/// Runs `script` in `dir` with the fakes of `dir/bin` first on `PATH`.
pub(crate) fn run(script: &str, dir: &Path, env: &[(&str, &str)]) -> Output {
    let mut path = dir.join("bin").into_os_string();
    path.push(":");
    path.push(std::env::var_os("PATH").unwrap_or_default());
    Command::new("bash")
        .args(["--noprofile", "--norc", "-e", "-o", "pipefail", "-c"])
        .arg(script)
        .current_dir(dir)
        .env_clear()
        .env("PATH", path)
        .env("HOME", dir)
        .env("GITHUB_OUTPUT", dir.join("output"))
        .envs(env.iter().copied())
        .output()
        .expect("running bash")
}

pub(crate) fn workdir() -> tempfile::TempDir {
    let dir = tempfile::tempdir().expect("tempdir");
    std::fs::create_dir(dir.path().join("bin")).expect("creating bin");
    dir
}

pub(crate) fn output_of(dir: &Path) -> String {
    std::fs::read_to_string(dir.join("output")).expect("reading $GITHUB_OUTPUT")
}

/// The labels are the PR's current ones, and an API failure falls back to the
/// event's: a failed gate skips the required checks, which reads as a pass.
#[test]
fn the_gate_reads_labels_live() {
    let wf = load("heph.yml");
    let labels = script(&wf, "gate", "id", "labels");
    let perf = "base=old\nforce=false\nperf=true\npremium_build=false\n";
    let force = "base=new\nforce=true\nperf=false\npremium_build=true\n";
    let none = "base=new\nforce=false\nperf=false\npremium_build=false\n";
    let push = "base=\nforce=false\nperf=false\npremium_build=false\n";
    // Near misses must not match.
    let near = r#"["ci/force-ci-not", "xci/perf-test"]"#;
    let live = r#"["ci/force-ci","ci/premium-mac-runner-build"]"#;
    let snapshot = r#"["ci/perf-test"]"#;
    // (PR number, what the API says, expected)
    let cases = [
        ("7", Some(live), force),
        ("7", Some("[]"), none),
        ("7", Some(near), none),
        ("7", None, perf),
        ("", Some(live), push),
    ];
    for (pr, api, expected) in cases {
        let dir = workdir();
        let body = match api {
            Some(json) => {
                format!("#!/bin/sh\ncat <<'J'\n{{\"labels\":{json},\"base\":\"new\"}}\nJ\n")
            }
            None => "#!/bin/sh\nexit 1\n".to_string(),
        };
        executable(&dir.path().join("bin/gh"), &body);
        let ran = run(
            labels,
            dir.path(),
            &[
                ("PR", pr),
                ("GH_REPO", "owner/repo"),
                ("SNAPSHOT", snapshot),
                ("SNAPSHOT_BASE", if pr.is_empty() { "" } else { "old" }),
            ],
        );
        assert!(ran.status.success(), "pr={pr:?} api={api:?}: {ran:?}");
        assert_eq!(output_of(dir.path()), expected, "pr={pr:?} api={api:?}");
    }
    let text = std::fs::read_to_string(
        Path::new(env!("CARGO_MANIFEST_DIR")).join(".github/workflows/heph.yml"),
    )
    .expect("reading heph.yml");
    assert_eq!(
        text.matches("pull_request.labels").count(),
        1,
        "only the gate's fallback reads the event's labels: on a re-run they \
         are the ones the PR had when the run was created"
    );
}

/// `ci/force-ci` alone re-runs CI, from a workflow whose check no ruleset names.
#[test]
fn only_force_ci_reruns_ci() {
    let wf = load("force-ci.yml");
    let types: Vec<&str> = at(&wf, &["on", "pull_request", "types"])
        .as_sequence()
        .expect("types are a list")
        .iter()
        .filter_map(Value::as_str)
        .collect();
    assert_eq!(types, ["labeled", "unlabeled"]);
    let cond = at(&wf, &["jobs", "rerun", "if"]).as_str().unwrap_or("");
    for part in [
        "github.event.label.name == 'ci/force-ci'",
        "github.event.pull_request.head.repo.full_name == github.repository",
        "github.event.pull_request.base.ref != github.event.repository.default_branch",
    ] {
        assert!(cond.contains(part), "`{part}` is gone from {cond}");
    }
    assert!(!cond.contains("||"), "every condition must hold: {cond}");

    let rerun = script(&wf, "rerun", "name", "Re-run the PR's CI");
    // A PR's CI is two runs: 9 is heph.yml's, 10 is test-darwin.yml's.
    // (each run's status, "" for no such run; the PR's head when first asked
    // and after a cancel; the gh command that fails; the gh calls that change
    // something, per run; whether the job is green)
    let both = ["cancel rerun", "cancel rerun"];
    let cases = [
        (["completed"; 2], ["abc"; 2], "", ["rerun"; 2], true),
        (["in_progress"; 2], ["abc"; 2], "", both, true),
        (
            ["completed", "in_progress"],
            ["abc"; 2],
            "",
            ["rerun", "cancel rerun"],
            true,
        ),
        ([""; 2], ["abc"; 2], "", [""; 2], true),
        // One run missing or failing does not stop the other.
        (["", "completed"], ["abc"; 2], "", ["", "rerun"], true),
        (["completed", ""], ["abc"; 2], "", ["rerun", ""], true),
        (["completed"; 2], ["abc"; 2], "rerun 9", ["rerun"; 2], false),
        (
            ["completed"; 2],
            ["abc"; 2],
            "rerun 10",
            ["rerun"; 2],
            false,
        ),
        (
            ["completed"; 2],
            ["abc"; 2],
            "list heph.yml",
            ["", "rerun"],
            false,
        ),
        // A push in between has its own run, which a re-run would cancel.
        (["completed"; 2], ["def"; 2], "", [""; 2], true),
        (
            ["in_progress", ""],
            ["abc", "def"],
            "",
            ["cancel", ""],
            true,
        ),
        (
            ["", "in_progress"],
            ["abc", "def"],
            "",
            ["", "cancel"],
            true,
        ),
    ];
    for (statuses, [head, later], broken, calls, green) in cases {
        let what = format!("{statuses:?} {head} {later} {broken:?}");
        let dir = workdir();
        let file = |name: &str, body: &str| {
            std::fs::write(dir.path().join(name), body).expect("writing the fake's state");
        };
        file("head", head);
        for (id, status) in ["9", "10"].iter().zip(statuses) {
            file(&format!("status-{id}"), status);
            file(&format!("calls-{id}"), "");
        }
        // `gh run list --workflow <workflow> …`, `gh run <verb> <id> …`.
        executable(
            &dir.path().join("bin/gh"),
            r#"#!/bin/sh
[ "$1" = pr ] && exec cat "$HOME/head"
case "$2 $4" in
  "list heph.yml") id=9 ;;
  "list test-darwin.yml") id=10 ;;
  list*) exit 1 ;;
  *) id=$3 ;;
esac
case "$2" in cancel | rerun) echo "$2" >> "$HOME/calls-$id" ;; esac
[ -n "$BROKEN" ] && case "$BROKEN" in "$2 $3" | "$2 $4") exit 1 ;; esac
case "$2" in
  list) [ ! -s "$HOME/status-$id" ] || echo "$id" ;;
  view) cat "$HOME/status-$id" ;;
  cancel)
    echo "$LATER" > "$HOME/head"
    echo completed > "$HOME/status-$id" ;;
esac
"#,
        );
        let ran = run(
            rerun,
            dir.path(),
            &[
                ("BROKEN", broken),
                ("LATER", later),
                ("PR", "7"),
                ("BRANCH", "feat/x"),
                ("SHA", "abc"),
            ],
        );
        assert_eq!(ran.status.success(), green, "{what}: {ran:?}");
        let made = ["9", "10"].map(|id| {
            let calls = std::fs::read_to_string(dir.path().join(format!("calls-{id}")));
            calls.expect("reading the calls").trim().replace('\n', " ")
        });
        assert_eq!(made, calls, "{what}: {ran:?}");
    }
}
