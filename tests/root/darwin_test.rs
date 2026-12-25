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

/// Job `id` without `keys`, and without the steps named in `steps`: what may
/// differ between the two workflows. Everything else is compared.
fn job_without(wf: &Value, id: &str, keys: &[&str], steps: &[&str]) -> Value {
    let mut job = at(wf, &["jobs", id]).clone();
    let map = job.as_mapping_mut().expect("a job is a mapping");
    for key in keys {
        map.remove(*key);
    }
    map.get_mut("steps")
        .and_then(Value::as_sequence_mut)
        .expect("steps are a list")
        .retain(|s| {
            let name = s.get("name").and_then(Value::as_str);
            !name.is_some_and(|n| steps.contains(&n))
        });
    job
}

/// Everything `test-darwin.yml` copies from `heph.yml` is still the original.
#[test]
fn the_copies_equal_the_original() {
    let ci = load("heph.yml");
    let darwin = load(DARWIN);

    // Each side picks its own runner.
    let test = |wf: &Value, id: &str| {
        let mut job = job_without(wf, id, &["needs", "if"], &[]);
        let runner = job
            .get_mut("strategy")
            .and_then(|s| s.get_mut("matrix"))
            .and_then(|m| m.get_mut("include"))
            .and_then(|i| i.get_mut(0))
            .and_then(Value::as_mapping_mut)
            .and_then(|entry| entry.remove("runs-on"))
            .expect("the first matrix entry has a runner");
        (job, runner)
    };
    let (pr, pr_runner) = test(&darwin, "test");
    let (push, _) = test(&ci, "test_darwin");
    assert_eq!(pr, push, "the test");
    assert_eq!(
        pr_runner.as_str(),
        Some("${{ needs.pick.outputs.runner }}"),
        "the runner is `pick`'s, so re-running `pick` moves the test"
    );
    assert_eq!(
        at(&push, &["steps"]),
        at(&ci, &["jobs", "test", "steps"]),
        "darwin runs the steps the Linux legs do"
    );

    let only_ci = ["Say where the darwin test is", "Pick the macOS runners"];
    assert_eq!(
        job_without(&darwin, "gate", &["outputs"], &[]),
        job_without(&ci, "gate", &["outputs"], &only_ci),
        "the gate: the two workflows would build different PRs"
    );
    assert_eq!(
        job_without(&darwin, "gen", &["outputs"], &[]),
        job_without(&ci, "gen", &["outputs"], &["Compute version"]),
        "Codegen"
    );
    assert_eq!(
        job_without(&darwin, "cleanup", &["needs", "if"], &[]),
        job_without(&ci, "cleanup", &["needs", "if"], &[]),
        "Cleanup"
    );
    for (key, value) in at(&darwin, &["env"]).as_mapping().expect("a mapping") {
        assert_eq!(at(&ci, &["env"]).get(key), Some(value), "env {key:?}");
    }
    assert_eq!(
        at(&darwin, &["on", "pull_request"]),
        at(&ci, &["on", "pull_request"]),
        "a PR event that starts one workflow starts the other"
    );
}

/// `name` with each `${{ matrix.<key> }}` replaced by `entry`'s string for it.
fn expand(name: &str, entry: &Value) -> String {
    let mut out = String::new();
    let mut rest = name;
    while let Some((before, after)) = rest.split_once("${{") {
        let (expr, tail) = after.split_once("}}").expect("an expression ends");
        out.push_str(before);
        let value = expr
            .trim()
            .strip_prefix("matrix.")
            .and_then(|k| entry.get(k));
        match value.and_then(Value::as_str) {
            Some(value) => out.push_str(value),
            None => out.push_str(&format!("${{{{{expr}}}}}")),
        }
        rest = tail;
    }
    out + rest
}

/// `Test darwin/arm64` has exactly one producer for any event: `heph.yml` on a
/// push, `test-darwin.yml` on a pull request. Both are matrix jobs, so where
/// one is skipped it reports the unexpanded name.
#[test]
fn one_workflow_produces_the_darwin_check() {
    const CHECK: &str = "Test darwin/arm64";
    let dir = Path::new(env!("CARGO_MANIFEST_DIR")).join(".github/workflows");
    let mut producers = Vec::new();
    for file in std::fs::read_dir(dir).expect("listing the workflows") {
        let file = file.expect("a directory entry").file_name();
        let file = file.to_str().expect("a UTF-8 file name").to_string();
        if !file.ends_with(".yml") && !file.ends_with(".yaml") {
            continue;
        }
        let wf = load(&file);
        for (id, job) in at(&wf, &["jobs"]).as_mapping().expect("a mapping") {
            let id = id.as_str().expect("a job id");
            let name = job.get("name").and_then(Value::as_str).unwrap_or(id);
            assert_ne!(name, CHECK, "{file}: a skipped `{id}` reports a pass");
            let entries = job
                .get("strategy")
                .and_then(|s| s.get("matrix"))
                .and_then(|m| m.get("include"))
                .and_then(Value::as_sequence);
            for entry in entries.into_iter().flatten() {
                if expand(name, entry) == CHECK {
                    producers.push(format!("{file}: {id}"));
                }
            }
        }
    }
    producers.sort();
    assert_eq!(
        producers,
        ["heph.yml: test_darwin", "test-darwin.yml: test"]
    );

    let ci = load("heph.yml");
    let darwin = load(DARWIN);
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
    assert_eq!(needs("cleanup"), ["gen", "test"]);

    // An `if` on a job after `gen` could run it, or report it, after a skip.
    let ifs: Vec<_> = at(&wf, &["jobs"])
        .as_mapping()
        .expect("a mapping")
        .iter()
        .filter_map(|(id, job)| Some((id.as_str()?, job.get("if")?.as_str()?)))
        .collect();
    assert_eq!(
        ifs,
        [("gen", "needs.gate.outputs.run == 'true'")],
        "every other job hangs off `gen`, so this is what skips them all"
    );

    let upload = at(step_where(&wf, "gen", "name", "Upload repo"), &["id"]);
    let upload = upload.as_str().expect("the upload step's id");
    assert_eq!(
        at(&wf, &["jobs", "gen", "outputs", "repo_artifact_id"]).as_str(),
        Some(format!("${{{{ steps.{upload}.outputs.artifact-id }}}}").as_str()),
        "`cleanup` deletes what `gen` uploaded"
    );
}

/// A push cancels the PR's older darwin run and nothing else: sharing a group
/// with `heph.yml` would have the two cancel each other.
#[test]
fn the_darwin_run_has_a_concurrency_group_of_its_own() {
    let block = load(DARWIN)["concurrency"].clone();
    let expected: Value = serde_yaml::from_str(
        "group: test-darwin-${{ github.ref }}\n\
         cancel-in-progress: true\n",
    )
    .expect("the expected block parses");
    assert_eq!(block, expected);
    // The literal start of a group, which no ref can make equal.
    let prefix = |wf: &Value| {
        let group = at(wf, &["concurrency", "group"]).as_str().expect("a group");
        let (prefix, _) = group.split_once("${{").expect("a group per ref");
        prefix.to_string()
    };
    assert_ne!(prefix(&load(DARWIN)), prefix(&load("heph.yml")));
}

/// A PR's `CI` run has no `Test darwin/arm64`, and says where it is: in the
/// gate's annotation and in the run's summary. A push has it, and a run the
/// gate skipped has none anywhere.
#[test]
fn a_prs_ci_run_says_where_the_darwin_test_is() {
    let wf = load("heph.yml");
    let notice = step_where(&wf, "gate", "name", "Say where the darwin test is");
    assert_eq!(
        at(notice, &["if"]).as_str(),
        Some("github.event_name == 'pull_request' && steps.decide.outputs.run == 'true'")
    );
    let dir = workdir();
    let ran = run(at(notice, &["run"]).as_str().unwrap_or(""), dir.path(), &[]);
    let said = String::from_utf8_lossy(&ran.stdout);
    assert!(
        said.starts_with("::notice title=Test darwin/arm64::") && said.contains("'Test darwin'"),
        "{ran:?}"
    );

    let step = step_where(&wf, "summary", "name", "Generate summary");
    assert_eq!(
        at(step, &["env", "EVENT"]).as_str(),
        Some("${{ github.event_name }}")
    );
    let summary = at(step, &["run"])
        .as_str()
        .expect("a script")
        .replace("${{needs.gen.outputs.version}}", "v1");
    assert!(!summary.contains("${{"), "an expression bash cannot run");
    for (event, gate_run, expected) in [
        ("pull_request", "true", true),
        ("pull_request", "false", false),
        ("push", "true", false),
    ] {
        let dir = workdir();
        let file = dir.path().join("summary");
        let ran = run(
            &summary,
            dir.path(),
            &[
                ("EVENT", event),
                ("GATE_RESULT", "success"),
                ("GATE_RUN", gate_run),
                ("GATE_REASON", "a middle layer"),
                ("PUBLISH", "true"),
                ("MANIFESTS", "success"),
                ("RELEASE_URL", "https://r"),
                ("GITHUB_STEP_SUMMARY", file.to_str().expect("a UTF-8 path")),
            ],
        );
        assert!(ran.status.success(), "{event} {gate_run}: {ran:?}");
        let text = std::fs::read_to_string(&file).expect("reading the summary");
        assert_eq!(
            text.contains("**Test darwin/arm64:**") && text.contains("`Test darwin` workflow"),
            expected,
            "{event} {gate_run}: {text}"
        );
    }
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
