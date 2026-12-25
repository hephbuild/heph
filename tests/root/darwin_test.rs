//! Guards on `test-darwin.yml`, which runs a pull request's
//! `Test darwin/arm64` apart from the rest of CI.
//!
//! What breaks silently here: a second producer of the check, or none; a
//! skipped job that reports the required name, which branch protection reads as
//! a pass; and a step that drifts from the one `heph.yml` runs on a push.

use crate::ci_labels::{at, executable, load, output_of, run, script, workdir};
use serde_yaml::Value;
use std::path::Path;

const DARWIN: &str = "test-darwin.yml";

/// The step of `job` whose `key` is `value`.
fn step_where<'a>(wf: &'a Value, job: &str, key: &str, value: &str) -> &'a Value {
    at(wf, &["jobs", job, "steps"])
        .as_sequence()
        .expect("steps are a list")
        .iter()
        .find(|s| s.get(key).and_then(Value::as_str) == Some(value))
        .unwrap_or_else(|| panic!("`{job}` has no step with {key}: {value}"))
}

/// Everything `test-darwin.yml` copies from `heph.yml` is still the original.
#[test]
fn the_copies_equal_the_original() {
    let ci = load("heph.yml");
    let darwin = load(DARWIN);

    let push = at(&ci, &["jobs", "test_darwin"]);
    let pr = at(&darwin, &["jobs", "test"]);
    assert_eq!(at(pr, &["steps"]), at(push, &["steps"]), "the test's steps");
    assert_eq!(
        at(push, &["steps"]),
        at(&ci, &["jobs", "test", "steps"]),
        "darwin runs the steps the Linux legs do"
    );
    for key in ["name", "timeout-minutes", "runs-on"] {
        assert_eq!(at(pr, &[key]), at(push, &[key]), "`{key}`");
    }
    // The matrix entry, but for the runner: each side picks its own.
    let entry = |job: &Value| {
        let mut include = at(job, &["strategy", "matrix", "include"]).clone();
        let entries = include.as_sequence_mut().expect("include is a list");
        assert_eq!(entries.len(), 1, "one entry: {entries:?}");
        let entry = entries.remove(0);
        let mut entry = entry.as_mapping().expect("a mapping").clone();
        let runner = entry.remove("runs-on").expect("a runner");
        (entry, runner)
    };
    let (pr_entry, pr_runner) = entry(pr);
    let (push_entry, _) = entry(push);
    assert_eq!(pr_entry, push_entry, "the matrix entry");
    assert_eq!(
        pr_runner.as_str(),
        Some("${{ needs.pick.outputs.runner }}"),
        "the runner is `pick`'s, so re-running `pick` moves the test"
    );

    for id in ["labels", "decide"] {
        assert_eq!(
            step_where(&darwin, "gate", "id", id),
            step_where(&ci, "gate", "id", id),
            "the gate's `{id}` step: the two workflows would build different PRs"
        );
    }
    assert_eq!(
        at(&darwin, &["jobs", "gate", "permissions"]),
        at(&ci, &["jobs", "gate", "permissions"])
    );
    for name in ["Checkout", "Setup Nix + devenv", "Gen", "Upload repo"] {
        assert_eq!(
            step_where(&darwin, "gen", "name", name),
            step_where(&ci, "gen", "name", name),
            "Codegen's `{name}` step"
        );
    }
    for (key, value) in at(&darwin, &["env"]).as_mapping().expect("a mapping") {
        assert_eq!(at(&ci, &["env"]).get(key), Some(value), "env {key:?}");
    }
    assert_eq!(
        at(&darwin, &["on", "pull_request"]),
        at(&ci, &["on", "pull_request"]),
        "a PR event that starts one workflow starts the other"
    );
}

/// `Test darwin/arm64` has exactly one producer for any event: `heph.yml` on a
/// push, `test-darwin.yml` on a pull request. Both are matrix jobs, so where
/// one is skipped it reports the unexpanded name.
#[test]
fn one_workflow_produces_the_darwin_check() {
    let ci = load("heph.yml");
    let darwin = load(DARWIN);
    let producers = |wf: &Value| -> Vec<String> {
        let jobs = at(wf, &["jobs"]).as_mapping().expect("a mapping");
        jobs.iter()
            .filter(|(_, job)| {
                let name = job.get("name").and_then(Value::as_str).unwrap_or("");
                assert!(
                    !name.contains("Test darwin"),
                    "`{name}` names the check itself, so a skip of it passes"
                );
                name == "Test ${{ matrix.os }}/${{ matrix.arch }}"
                    && at(job, &["strategy", "matrix", "include"])
                        .as_sequence()
                        .expect("include is a list")
                        .iter()
                        .any(|e| e.get("os").and_then(Value::as_str) == Some("darwin"))
            })
            .filter_map(|(id, _)| id.as_str().map(str::to_string))
            .collect()
    };
    assert_eq!(producers(&ci), ["test_darwin"]);
    assert_eq!(producers(&darwin), ["test"]);
    assert_eq!(
        at(&ci, &["jobs", "test_darwin", "if"]).as_str(),
        Some("github.event_name != 'pull_request'")
    );
    let events: Vec<&str> = at(&darwin, &["on"])
        .as_mapping()
        .expect("a mapping")
        .keys()
        .filter_map(Value::as_str)
        .collect();
    assert_eq!(events, ["pull_request"]);
}

/// `pick` re-runs without `gen`, and the test waits for both. `pick` runs last,
/// so that once it has, nothing but the test is left to cancel.
#[test]
fn a_rerun_of_pick_reruns_the_test_alone() {
    let wf = load(DARWIN);
    let needs = |job: &str| -> Vec<String> {
        match at(&wf, &["jobs", job, "needs"]) {
            Value::String(one) => vec![one.clone()],
            many => many
                .as_sequence()
                .expect("needs is a list")
                .iter()
                .filter_map(Value::as_str)
                .map(str::to_string)
                .collect(),
        }
    };
    assert_eq!(needs("gen"), ["gate"]);
    assert_eq!(needs("pick"), ["gate", "gen"]);
    assert_eq!(needs("test"), ["gate", "gen", "pick"]);
    assert_eq!(
        at(&wf, &["jobs", "gen", "if"]).as_str(),
        Some("needs.gate.outputs.run == 'true'"),
        "every other job hangs off `gen`, so this is what skips them all"
    );
}

/// The runner a PR's darwin test gets, from the script that both `pick` and the
/// mover ask.
#[test]
fn a_pr_picks_its_darwin_test_runner() {
    let source =
        Path::new(env!("CARGO_MANIFEST_DIR")).join(".github/workflows/darwin-test-runner.sh");
    let wf = load(DARWIN);
    let pick = script(&wf, "pick", "id", "pick");
    let env = at(step_where(&wf, "pick", "id", "pick"), &["env"]);
    for (key, expr) in [
        (
            "SAME_REPO",
            "${{ github.event.pull_request.head.repo.full_name == github.repository }}",
        ),
        ("MACOS_RUNNER", "${{ vars.MACOS_RUNNER }}"),
        (
            "MACOS_RUNNER_PREMIUM_TEST",
            "${{ vars.MACOS_RUNNER_PREMIUM_TEST }}",
        ),
    ] {
        assert_eq!(env.get(key).and_then(Value::as_str), Some(expr), "`{key}`");
    }

    const LABEL: &str = "ci/premium-mac-runner-test";
    const FREE: &str = "macos-latest";
    // (same repo, the labels or an API failure, MACOS_RUNNER, the premium
    //  variable, the script's answer or its failure, the job's runner)
    let cases = [
        (true, Some(""), "def", "p-t", Some("def"), "def"),
        (true, Some(LABEL), "def", "p-t", Some("p-t"), "p-t"),
        (
            true,
            Some("bug\nci/premium-mac-runner-test\nci/perf-test"),
            "def",
            "p-t",
            Some("p-t"),
            "p-t",
        ),
        // Near misses, and the build's own label.
        (
            true,
            Some(
                "ci/premium-mac-runner-build\nci/premium-mac-runner-test-2\nxci/premium-mac-runner-test",
            ),
            "def",
            "p-t",
            Some("def"),
            "def",
        ),
        (true, Some(LABEL), "def", "", Some("def"), "def"),
        // Never the free runner: only a fork gets that.
        (true, Some(LABEL), "", "", Some(""), ""),
        (true, Some(""), "", "p-t", Some(""), ""),
        // The script does not guess. The job does, so that the test still runs.
        (true, None, "def", "p-t", None, "def"),
        (false, Some(LABEL), "def", "p-t", Some(FREE), FREE),
        (false, None, "", "", Some(FREE), FREE),
    ];
    for (same_repo, labels, default, premium, answer, runner) in cases {
        let what = format!("{same_repo} {labels:?} {default:?} {premium:?}");
        let dir = workdir();
        let scripts = dir.path().join(".github/workflows");
        std::fs::create_dir_all(&scripts).expect("creating the scripts' directory");
        let copy = scripts.join("darwin-test-runner.sh");
        std::fs::copy(&source, &copy).expect("copying the script");
        let gh = match labels {
            Some(l) => format!("#!/bin/sh\ncat <<'L'\n{l}\nL\n"),
            None => "#!/bin/sh\necho '{\"message\":\"Bad gateway\"}'\nexit 1\n".to_string(),
        };
        executable(&dir.path().join("bin/gh"), &gh);
        let same_repo = same_repo.to_string();
        let env = [
            ("GH_REPO", "o/r"),
            ("PR", "7"),
            ("SAME_REPO", same_repo.as_str()),
            ("MACOS_RUNNER", default),
            ("MACOS_RUNNER_PREMIUM_TEST", premium),
        ];

        let ran = run(
            "bash .github/workflows/darwin-test-runner.sh",
            dir.path(),
            &env,
        );
        assert_eq!(ran.status.success(), answer.is_some(), "{what}: {ran:?}");
        if let Some(answer) = answer {
            assert_eq!(
                String::from_utf8_lossy(&ran.stdout),
                format!("{answer}\n"),
                "{what}"
            );
        }

        let ran = run(pick, dir.path(), &env);
        assert!(ran.status.success(), "{what}: {ran:?}");
        assert_eq!(
            output_of(dir.path()),
            format!("runner={runner}\n"),
            "{what}"
        );
    }
}
