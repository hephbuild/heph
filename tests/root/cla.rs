//! Guards on `.github/workflows/cla.yml`, which holds a pull request until
//! everyone who wrote it has accepted `CLA.md`.
//!
//! `tools/cla`'s own `go test` covers who must accept and what counts as
//! accepting. Here: what the workflow around it must keep true.
//!
//!   - It runs with a token that can write, on a fork's PR too. Checking out the
//!     PR's code there would run a stranger's code with that token, and let a PR
//!     approve itself.
//!   - `pull_request` instead of `pull_request_target` would run the PR's own
//!     copy of the workflow, with a read-only token on a fork's PR.
//!   - The program's tests run in `heph.yml`: `cla.yml` runs the default
//!     branch's copy, so it never tests a change to itself.

use serde_yaml::Value;
use std::path::Path;

fn load(name: &str) -> Value {
    let path = Path::new(env!("CARGO_MANIFEST_DIR"))
        .join(".github/workflows")
        .join(name);
    let text = std::fs::read_to_string(&path).unwrap_or_else(|e| panic!("read {name}: {e}"));
    serde_yaml::from_str(&text).unwrap_or_else(|e| panic!("{name} parses as YAML: {e}"))
}

fn steps<'a>(wf: &'a Value, job: &str) -> &'a [Value] {
    wf.get("jobs")
        .and_then(|j| j.get(job))
        .and_then(|j| j.get("steps"))
        .and_then(Value::as_sequence)
        .map(Vec::as_slice)
        .unwrap_or_else(|| panic!("job `{job}` has steps"))
}

fn str_of<'a>(v: &'a Value, key: &str) -> &'a str {
    v.get(key).and_then(Value::as_str).unwrap_or("")
}

#[test]
fn the_check_never_runs_the_pull_requests_code() {
    let wf = load("cla.yml");
    let on = wf.get("on").expect("cla.yml has triggers");
    assert!(
        on.get("pull_request").is_none() && on.get("pull_request_target").is_some(),
        "`pull_request` runs the PR's own copy of the workflow"
    );
    let checkouts: Vec<&Value> = steps(&wf, "check")
        .iter()
        .filter(|s| str_of(s, "uses").starts_with("actions/checkout@"))
        .collect();
    assert_eq!(checkouts.len(), 1, "one checkout, of the default branch");
    for checkout in checkouts {
        let with = checkout.get("with").expect("the checkout names its ref");
        assert_eq!(
            str_of(with, "ref"),
            "${{ github.event.repository.default_branch }}"
        );
    }
    for step in steps(&wf, "check") {
        assert!(
            !str_of(step, "run").contains("${{"),
            "PR text spliced into a script runs as code; pass it through `env`"
        );
    }
}

#[test]
fn the_check_can_post_and_runs_the_program() {
    let wf = load("cla.yml");
    let permissions = wf.get("permissions").expect("cla.yml sets permissions");
    assert_eq!(str_of(permissions, "statuses"), "write");
    assert_eq!(str_of(permissions, "contents"), "read");
    assert!(
        steps(&wf, "check").iter().any(|s| {
            str_of(s, "working-directory") == "tools/cla" && str_of(s, "run") == "go run ."
        }),
        "the check job runs `go run .` in tools/cla"
    );
}

#[test]
fn the_checks_tests_run_in_ci() {
    let ci = load("heph.yml");
    assert!(
        steps(&ci, "govet").iter().any(|s| {
            str_of(s, "working-directory") == "tools/cla" && str_of(s, "run").starts_with("go test")
        }),
        "heph.yml's `govet` job runs `go test` in tools/cla"
    );
}
