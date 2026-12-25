//! How CI treats a PR's labels: the gate reads them live, and `ci/force-ci`
//! alone re-runs CI. The scripts run as Actions would run them, against fakes.

use serde_yaml::Value;
use std::os::unix::fs::PermissionsExt;
use std::path::Path;
use std::process::{Command, Output};

fn load(name: &str) -> Value {
    let path = Path::new(env!("CARGO_MANIFEST_DIR"))
        .join(".github/workflows")
        .join(name);
    serde_yaml::from_str(&std::fs::read_to_string(&path).expect("reading a workflow"))
        .expect("a workflow parses as YAML")
}

fn at<'a>(v: &'a Value, path: &[&str]) -> &'a Value {
    path.iter().fold(v, |v, key| {
        v.get(key)
            .unwrap_or_else(|| panic!("no `{key}` in {path:?}"))
    })
}

/// The `run` of the step of `job` whose `key` is `value`.
fn script<'a>(wf: &'a Value, job: &str, key: &str, value: &str) -> &'a str {
    at(wf, &["jobs", job, "steps"])
        .as_sequence()
        .expect("steps are a list")
        .iter()
        .find(|s| s.get(key).and_then(Value::as_str) == Some(value))
        .and_then(|s| s.get("run"))
        .and_then(Value::as_str)
        .unwrap_or_else(|| panic!("`{job}` has no script with {key}: {value}"))
}

fn executable(path: &Path, body: &str) {
    std::fs::write(path, body).expect("writing a fake");
    std::fs::set_permissions(path, std::fs::Permissions::from_mode(0o755))
        .expect("making a fake executable");
}

/// Runs `script` in `dir` with the fakes of `dir/bin` first on `PATH`.
fn run(script: &str, dir: &Path, env: &[(&str, &str)]) -> Output {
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

fn workdir() -> tempfile::TempDir {
    let dir = tempfile::tempdir().expect("tempdir");
    std::fs::create_dir(dir.path().join("bin")).expect("creating bin");
    dir
}

fn output_of(dir: &Path) -> String {
    std::fs::read_to_string(dir.join("output")).expect("reading $GITHUB_OUTPUT")
}

/// The labels are the PR's current ones, and an API failure falls back to the
/// event's: a failed gate skips the required checks, which reads as a pass.
#[test]
fn the_gate_reads_labels_live() {
    let wf = load("heph.yml");
    let labels = script(&wf, "gate", "id", "labels");
    let perf = "base=old\nforce=false\nperf=true\npremium_build=false\npremium_test=false\n";
    let force = "base=new\nforce=true\nperf=false\npremium_build=false\npremium_test=true\n";
    let none = "base=new\nforce=false\nperf=false\npremium_build=false\npremium_test=false\n";
    let push = "base=\nforce=false\nperf=false\npremium_build=false\npremium_test=false\n";
    // Near misses must not match.
    let near = r#"["ci/force-ci-not", "xci/perf-test"]"#;
    let live = r#"["ci/force-ci","ci/premium-mac-runner-test"]"#;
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
    // (the run's id, its status at first, the PR's head when first asked and
    // after a cancel, the gh calls that change something)
    let cases = [
        ("9", "completed", ["abc"; 2], "run rerun 9\n"),
        (
            "9",
            "in_progress",
            ["abc"; 2],
            "run cancel 9\nrun rerun 9\n",
        ),
        ("", "", ["abc"; 2], ""),
        // A push in between has its own run, which a re-run would cancel.
        ("9", "completed", ["def"; 2], ""),
        ("9", "in_progress", ["abc", "def"], "run cancel 9\n"),
    ];
    for (id, status, [head, later], calls) in cases {
        let dir = workdir();
        std::fs::write(dir.path().join("head"), head).expect("writing the head");
        std::fs::write(dir.path().join("status"), status).expect("writing the status");
        std::fs::write(dir.path().join("calls"), "").expect("writing the calls");
        executable(
            &dir.path().join("bin/gh"),
            r#"#!/bin/sh
[ "$1" = pr ] && exec cat "$HOME/head"
case "$2" in
  list) echo "$RUN" ;;
  view) cat "$HOME/status" ;;
  cancel)
    echo "$*" >> "$HOME/calls"
    echo completed > "$HOME/status"
    echo "$LATER" > "$HOME/head" ;;
  rerun) echo "$*" >> "$HOME/calls" ;;
esac
"#,
        );
        let ran = run(
            rerun,
            dir.path(),
            &[
                ("RUN", id),
                ("LATER", later),
                ("PR", "7"),
                ("BRANCH", "feat/x"),
                ("SHA", "abc"),
            ],
        );
        assert!(ran.status.success(), "run={id:?} {status}: {ran:?}");
        let made = std::fs::read_to_string(dir.path().join("calls")).expect("reading the calls");
        assert_eq!(made, calls, "run={id:?} {status}");
    }
}
