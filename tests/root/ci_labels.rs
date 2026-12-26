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
/// event's: a failed gate skips the matrix jobs, which then report their
/// unexpanded names, so the required checks stay missing and block the merge.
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
    let permissions: Value =
        serde_yaml::from_str("{actions: write, pull-requests: read}").expect("YAML");
    assert_eq!(at(&wf, &["permissions"]), &permissions);
    let job = at(&wf, &["jobs", "rerun"]);
    assert!(job.get("permissions").is_none(), "the workflow's are all");
    assert_eq!(
        at(job, &["concurrency"]).as_str(),
        Some("force-ci-${{ github.event.pull_request.number }}-${{ github.event.label.name }}"),
        "a skipped job of another label must not take a pending one's place, \
         and nothing may stop one between its cancel and its re-run"
    );
    // Two waits of the script's own limit, and room for what is not a wait.
    let source = script(&wf, "rerun", "name", "Re-run the PR's CI");
    assert!(source.contains("limit=${LIMIT:-360}"), "{source}");
    assert_eq!(at(job, &["timeout-minutes"]).as_u64(), Some(20));
}

/// A PR's CI is two runs: 9 is `heph.yml`'s and 10 is `test-darwin.yml`'s, for
/// commit `abc`. 19 and 20 are theirs for `def`, which a push moves the PR to.
/// `status-<id>` is a run's status and conclusion, empty for no such run, and
/// `on` is the scenario's hook, called before each answer.
const GH: &str = r#"#!/usr/bin/env bash
. "$HOME/on"
is() { echo "$2" > "$HOME/status-$1"; }
case "$1 $2" in
  "pr view") verb=pr id=$3 ;;
  "run list")
    [ "$3 $5 $6 $7 $8 $9 ${11} ${12}" = \
      "--workflow --event pull_request --branch feat/x --commit --limit 1" ] || exit 9
    verb=list
    case "$4 ${10}" in
      "heph.yml abc") id=9 ;;
      "test-darwin.yml abc") id=10 ;;
      "heph.yml def") id=19 ;;
      "test-darwin.yml def") id=20 ;;
      *) exit 9 ;;
    esac ;;
  *) verb=$2 id=$3 ;;
esac
case "$verb" in cancel | rerun) echo "$verb" >> "$HOME/calls-$id" ;; esac
on "$verb $id"
[ "$verb" = pr ] || read -r status conclusion < "$HOME/status-$id" || true
case "$verb" in
  pr) cat "$HOME/head" ;;
  list) [ -z "$status" ] || echo "$id" ;;
  view)
    [ "$4 $6" = "--json --jq" ] || exit 9
    jq -nr --arg status "$status" --arg conclusion "$conclusion" \
      "{status: \$status, conclusion: \$conclusion} | $7" ;;
  cancel)
    [ "$status" != completed ] || exit 1
    is "$id" "completed cancelled" ;;
  rerun)
    [ "$status" = completed ] || exit 1
    is "$id" queued ;;
esac
"#;

/// Both of a PR's runs are cancelled if they are going and re-run, and a run
/// that was cancelled and is not coming back is named with the way out.
#[test]
fn force_ci_reruns_both_runs_or_says_which_it_did_not() {
    let wf = load("force-ci.yml");
    let rerun = script(&wf, "rerun", "name", "Re-run the PR's CI");
    let done = "completed success";
    let going = "in_progress";
    let push = "echo def > \"$HOME/head\"";
    let killed = format!("\"rerun 9\") {push}; is 19 'completed cancelled' ;;");
    let killed_later = format!(
        "\"rerun 9\") {push}; is 19 queued ;; \"view 19\") echo x >> \"$HOME/seen\"; \
         [ \"$(wc -l < \"$HOME/seen\")\" -lt 3 ] || is 19 'completed cancelled' ;;"
    );
    let killed_same_commit = "\"rerun 9\") is 19 'completed cancelled' ;; \
                              \"list 9\") [ ! -s \"$HOME/status-19\" ] || id=19 ;;";
    let survived = format!("\"rerun 9\") {push}; is 19 queued ;;");
    let killed_for_good = format!("{killed} \"rerun 19\") exit 1 ;;");
    let pushed_first = format!("pr*) {push} ;;");
    let pushed_after = format!("cancel*) {push} ;;");
    let unreadable = "pr*) ! grep -q cancel \"$HOME/calls-9\" || exit 1 ;;";
    // (what; the two runs' statuses; the hook's arms; the gh calls that change
    // something, per run; the run to re-run by hand; whether the job is green)
    type Case<'a> = (&'a str, [&'a str; 2], &'a str, &'a [&'a str], &'a str, bool);
    let both: &[&str] = &["9: rerun", "10: rerun"];
    let cases: &[Case] = &[
        ("over", [done; 2], "", both, "", true),
        (
            "going",
            [going; 2],
            "",
            &["9: cancel rerun", "10: cancel rerun"],
            "",
            true,
        ),
        (
            "one going",
            [done, going],
            "",
            &["9: rerun", "10: cancel rerun"],
            "",
            true,
        ),
        ("no runs", [""; 2], "", &[], "", true),
        // One run missing or failing does not stop the other.
        ("no CI run", ["", done], "", &["10: rerun"], "", true),
        ("no darwin run", [done, ""], "", &["9: rerun"], "", true),
        (
            "9 fails",
            [done; 2],
            "\"rerun 9\") exit 1 ;;",
            both,
            "9",
            false,
        ),
        (
            "10 fails",
            [done; 2],
            "\"rerun 10\") exit 1 ;;",
            both,
            "10",
            false,
        ),
        (
            "no list",
            [done; 2],
            "\"list 9\") exit 1 ;;",
            &["10: rerun"],
            "",
            false,
        ),
        // A push in between has its own run, which a re-run would cancel.
        ("pushed before", [done; 2], &pushed_first, &[], "", true),
        (
            "pushed after 9's cancel",
            [going, ""],
            &pushed_after,
            &["9: cancel"],
            "",
            true,
        ),
        (
            "pushed after 10's cancel",
            ["", going],
            &pushed_after,
            &["10: cancel"],
            "",
            true,
        ),
        // Cancelled, and then what?
        (
            "over just before the cancel, which fails",
            [going, ""],
            "\"cancel 9\") is 9 'completed success' ;;",
            &["9: cancel rerun"],
            "",
            true,
        ),
        (
            "never over",
            [going, ""],
            "\"cancel 9\") exit 0 ;;",
            &["9: cancel"],
            "9",
            false,
        ),
        (
            "cancelled and the re-run fails",
            [going, ""],
            "\"rerun 9\") exit 1 ;;",
            &["9: cancel rerun"],
            "9",
            false,
        ),
        (
            "cancelled and the PR cannot be read",
            [going, ""],
            unreadable,
            &["9: cancel"],
            "9",
            false,
        ),
        // The re-run of the old commit's run cancelled the push's.
        (
            "a push during the re-run",
            [done, ""],
            &killed,
            &["9: rerun", "19: rerun"],
            "",
            true,
        ),
        (
            "a push whose run takes a while to die",
            [done, ""],
            &killed_later,
            &["9: rerun", "19: rerun"],
            "",
            true,
        ),
        (
            "a newer run of the same commit",
            [done, ""],
            killed_same_commit,
            &["9: rerun", "19: rerun"],
            "",
            true,
        ),
        (
            "a push whose run survives",
            [done, ""],
            &survived,
            &["9: rerun"],
            "",
            true,
        ),
        (
            "a push whose run cannot be re-run",
            [done, ""],
            &killed_for_good,
            &["9: rerun", "19: rerun"],
            "19",
            false,
        ),
    ];
    for (what, statuses, on, calls, by_hand, green) in cases {
        let dir = workdir();
        let file = |name: &str, body: &str| {
            std::fs::write(dir.path().join(name), body).expect("writing the fake's state");
        };
        file("head", "abc\n");
        file("on", &format!("on() {{\ncase \"$1\" in\n{on}\nesac\n}}\n"));
        let ids = ["9", "10", "19", "20"];
        for (id, status) in ids.iter().zip(statuses.iter().chain(&["", ""])) {
            file(&format!("status-{id}"), status);
            file(&format!("calls-{id}"), "");
        }
        executable(&dir.path().join("bin/gh"), GH);
        let ran = run(
            rerun,
            dir.path(),
            &[
                ("PR", "7"),
                ("GH_REPO", "o/r"),
                ("BRANCH", "feat/x"),
                ("SHA", "abc"),
                ("LIMIT", "3"),
                ("POLL", "0"),
            ],
        );
        assert_eq!(ran.status.success(), *green, "{what}: {ran:?}");
        let made: Vec<String> = ids
            .iter()
            .filter_map(|id| {
                let made = std::fs::read_to_string(dir.path().join(format!("calls-{id}")))
                    .expect("reading the calls");
                let made = made.trim().replace('\n', " ");
                (!made.is_empty()).then(|| format!("{id}: {made}"))
            })
            .collect();
        assert_eq!(made, *calls, "{what}: {ran:?}");
        let said = String::from_utf8_lossy(&ran.stdout);
        let named: Vec<&str> = said
            .lines()
            .filter(|l| l.starts_with("::error title=Force CI::"))
            .filter_map(|l| l.split_once("gh run rerun ")?.1.split_once(" --repo o/r"))
            .map(|(id, _)| id)
            .collect();
        let expected: Vec<&str> = by_hand.split_whitespace().collect();
        assert_eq!(named, expected, "{what}: {ran:?}");
    }
}
