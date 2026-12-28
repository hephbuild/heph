//! Guards on `.github/workflows/stack-status.yml`, which lets a stack merge on
//! its top's runs.
//!
//! `gh stack merge` holds every layer of a stack to the `master` ruleset's
//! required checks. The gate in `heph.yml` and `test-darwin.yml` skips the
//! middle layers, so they have none. `tools/stack-status` posts the top's
//! results onto them; its own `go test` covers what it posts and when. Here:
//! that the workflow still reaches it. Each way this breaks fails quietly, as a
//! stack that will not merge, long after the change that broke it:
//!
//!   - `workflow_run` matches workflows by `name:`, so renaming one stops the
//!     mirror its completion starts, and nothing is posted when it is the last
//!     to finish;
//!   - the program reads the runs of the files in `WORKFLOWS`, so a file left
//!     out of it leaves its checks missing;
//!   - without `statuses: write` every post is a 403;
//!   - the program's tests run in `heph.yml` (the workflow that runs it comes
//!     after, on the default branch only), so dropping that step leaves it
//!     untested.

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
fn the_mirror_follows_both_runs_and_can_post_statuses() {
    let wf = load("stack-status.yml");
    let mirror = steps(&wf, "mirror")
        .iter()
        .find(|s| {
            str_of(s, "working-directory") == "tools/stack-status" && str_of(s, "run") == "go run ."
        })
        .expect("the mirror job runs `go run .` in tools/stack-status");
    let files: Vec<&str> = mirror
        .get("env")
        .map(|e| str_of(e, "WORKFLOWS"))
        .unwrap_or_default()
        .split_whitespace()
        .collect();
    assert_eq!(
        files,
        ["heph.yml", "test-darwin.yml"],
        "the workflows a PR's required checks come from"
    );
    let names: Vec<String> = files
        .iter()
        .map(|f| {
            let name = str_of(&load(f), "name").to_string();
            assert!(!name.is_empty(), "{f} has a `name:`");
            name
        })
        .collect();
    let followed: Vec<&str> = wf
        .get("on")
        .and_then(|o| o.get("workflow_run"))
        .and_then(|w| w.get("workflows"))
        .and_then(Value::as_sequence)
        .map(|s| s.iter().filter_map(Value::as_str).collect())
        .unwrap_or_default();
    assert_eq!(
        followed, names,
        "`workflow_run` matches workflows by `name:`, and must follow exactly the files in `WORKFLOWS`: whichever run finishes last posts"
    );
    assert_eq!(
        wf.get("permissions")
            .and_then(|p| p.get("statuses"))
            .and_then(Value::as_str),
        Some("write"),
    );
    let cond = wf
        .get("jobs")
        .and_then(|j| j.get("mirror"))
        .map(|j| str_of(j, "if"))
        .unwrap_or_default();
    assert!(
        cond.contains("github.event.workflow_run.event == 'pull_request'")
            && cond.contains("base.ref != github.event.repository.default_branch"),
        "pushes and master-targeting PRs must not take a runner: {cond}"
    );
}

#[test]
fn the_mirrors_tests_run_in_ci() {
    let ci = load("heph.yml");
    let tested = steps(&ci, "govet").iter().any(|s| {
        str_of(s, "working-directory") == "tools/stack-status"
            && str_of(s, "run").starts_with("go test")
    });
    assert!(
        tested,
        "heph.yml's `govet` job runs `go test` in tools/stack-status"
    );
}
