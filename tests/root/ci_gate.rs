//! Guards on the CI gate, which decides which pull requests get a build.
//!
//! `heph.yml` deliberately does not build the middle layers of a stack. A
//! middle layer is a PR whose base is another PR's branch, and on which another
//! open PR is stacked. The bottom builds (it targets master), and so does the
//! top, whose tree contains every layer below it. One run is more jobs than the
//! account can run at once, so a stack costs two runs per push instead of one
//! per layer. The `ci/force-ci` label builds a middle layer anyway. The
//! `ci/skip` label stops the build of any PR.
//!
//! This is safe for one reason only. The required status checks live in the
//! `master` repository ruleset, whose condition is `~DEFAULT_BRANCH`. It applies
//! to exactly the PRs whose base is master, and the gate builds every one of
//! those, unless it carries `ci/skip`: its required matrix checks are then
//! missing, which blocks the merge. Nothing reaches master without first being a
//! PR that targets master. (An atomic `gh stack merge` holds every layer to the ruleset.
//! A middle layer then carries the top's results, which `stack-status.yml`
//! posts: see `stack_status.rs`.)
//!
//! Every assertion below protects against a mistake that breaks this reasoning
//! while every check stays green:
//!
//!   - A new job with no `needs:` builds on every stacked PR, and no check
//!     complains.
//!   - Without `labeled` in the trigger list, `ci/force-ci` does nothing:
//!     GitHub accepts the label, but it never starts a run.
//!   - Without `unlabeled`, taking the label off a middle layer does not stop
//!     its build, which keeps a whole run in the queue for the account's
//!     limited concurrent jobs.
//!   - A gate script can decide wrongly: skip a master PR or the top of a
//!     stack, or build a middle layer. `the_gate_script_decides_*` runs the
//!     script case by case instead of reading it.
//!   - Without `edited`, unbuilt content can merge. A job skipped by an `if:`
//!     concludes `skipped`, which branch protection reads as a pass. When the
//!     base merges, GitHub itself retargets the child PR at master, and that
//!     retarget fires no `synchronize`. The child then targets `master` with the
//!     skipped checks from when it was stacked, and it is mergeable.
//!   - A `branches:` filter on `pull_request:` skips stacked PRs at the
//!     *workflow* level, which publishes no checks at all rather than skipped
//!     ones. An empty check list reads like a pass, and no label can override
//!     it: https://github.com/hephbuild/heph/pull/240
//!
//! What this cannot cover: whether the ruleset still targets only the default
//! branch. That lives in repo settings, outside this tree. If required checks
//! are ever extended to non-default branches, stacked PRs become unmergeable
//! and the gate must be removed.
//!
//! These checks are cheap on purpose: a file read and some string work, no
//! build.

use std::collections::{HashMap, HashSet};
use std::path::Path;

fn workflow() -> String {
    let path = Path::new(env!("CARGO_MANIFEST_DIR")).join(".github/workflows/heph.yml");
    std::fs::read_to_string(&path).expect("read .github/workflows/heph.yml")
}

/// `(job id, job body)` for every top-level job, in file order.
///
/// A job's *leading* comment block lands in the body of the job above it, so
/// content assertions run over [`without_comments`].
fn workflow_jobs(workflow: &str) -> Vec<(&str, String)> {
    let (_, body) = workflow
        .split_once("\njobs:\n")
        .expect("the workflow has a top-level `jobs:` key");

    let mut jobs: Vec<(&str, Vec<&str>)> = Vec::new();
    for line in body.lines() {
        let header = line
            .strip_prefix("  ")
            .filter(|rest| !rest.starts_with([' ', '#', '-']))
            .and_then(|rest| rest.strip_suffix(':'))
            .filter(|id| {
                !id.is_empty()
                    && id
                        .chars()
                        .all(|c| c.is_ascii_lowercase() || c.is_ascii_digit() || c == '_')
            });
        match header {
            Some(id) => jobs.push((id, Vec::new())),
            None => {
                if let Some((_, lines)) = jobs.last_mut() {
                    lines.push(line);
                }
            }
        }
    }
    jobs.into_iter()
        .map(|(id, lines)| (id, lines.join("\n")))
        .collect()
}

/// The `needs:` of a job body, tokenised.
///
/// Tokenised rather than substring-matched: one job id can be a prefix of
/// another, and a `contains` check would report the short one present when
/// only the long one is.
///
/// Only the inline `[a, b]` form is understood. A `needs:` written as a YAML
/// block list parses as empty, so the job looks as if it needs nothing and
/// `every_job_is_behind_the_gate` fails. Leave it that way: a more lenient
/// parser could silently attribute a dependency to the wrong job.
fn job_needs(body: &str) -> Vec<&str> {
    body.lines()
        .map(str::trim)
        .find(|line| line.starts_with("needs:"))
        .map(|line| {
            line.strip_prefix("needs:")
                .unwrap_or(line)
                .trim()
                .trim_matches(['[', ']'])
                .split(',')
                .map(str::trim)
                .filter(|entry| !entry.is_empty())
                .collect()
        })
        .unwrap_or_default()
}

/// `text` with whole-line YAML comments removed.
///
/// A comment must not satisfy a content assertion, and the comments of the
/// workflow contain the very strings that the tests assert.
fn without_comments(text: &str) -> String {
    text.lines()
        .filter(|line| !line.trim_start().starts_with('#'))
        .collect::<Vec<_>>()
        .join("\n")
}

/// The `on:` block: everything from the top-level `on:` key to the next
/// top-level key.
fn trigger_block(workflow: &str) -> String {
    let (_, rest) = workflow
        .split_once("\non:\n")
        .expect("the workflow has a top-level `on:` key");
    rest.lines()
        .take_while(|line| line.is_empty() || line.starts_with([' ', '#']))
        .collect::<Vec<_>>()
        .join("\n")
}

/// The `pull_request:` sub-block of `on:`.
fn pull_request_trigger(workflow: &str) -> String {
    let block = trigger_block(workflow);
    let (_, rest) = block
        .split_once("\n  pull_request:")
        .expect("the workflow triggers on `pull_request`");
    rest.lines()
        .take_while(|line| line.is_empty() || line.starts_with("    ") || line.starts_with("  #"))
        .collect::<Vec<_>>()
        .join("\n")
}

/// Every job must be reachable from `gate` through `needs:`.
///
/// A job that is not downstream of `gate` runs on every stacked PR. It uses
/// runners of three platforms on a tree nobody can merge, and no check turns
/// red to say so. The test therefore covers every job in the file, not a fixed
/// list of jobs.
#[test]
fn every_job_is_behind_the_gate() {
    let workflow = workflow();
    let jobs = workflow_jobs(&workflow);
    assert!(
        jobs.iter().any(|(id, _)| *id == "gate"),
        "`heph.yml` has no `gate` job. Every other assertion here is about \
         what hangs off it."
    );

    let needs: HashMap<&str, Vec<&str>> = jobs
        .iter()
        .map(|(id, body)| (*id, job_needs(body)))
        .collect();

    let mut reaches_gate: HashSet<&str> = HashSet::new();
    // Fixed point rather than recursion: `needs:` is a DAG, so repeating the
    // sweep until it stops growing settles it in at most `jobs.len()` passes.
    loop {
        let before = reaches_gate.len();
        for (id, deps) in &needs {
            if deps
                .iter()
                .any(|dep| *dep == "gate" || reaches_gate.contains(dep))
            {
                reaches_gate.insert(id);
            }
        }
        if reaches_gate.len() == before {
            break;
        }
    }

    let orphans: Vec<&str> = jobs
        .iter()
        .map(|(id, _)| *id)
        .filter(|id| *id != "gate" && !reaches_gate.contains(id))
        .collect();
    assert!(
        orphans.is_empty(),
        "these jobs are not downstream of `gate`, so they run even on a \
         stacked PR that CI is supposed to skip entirely: {orphans:?}. Give \
         each one `needs: gate` (plus `if: needs.gate.outputs.run == 'true'` \
         if it is a root job), or make it depend on something that already is."
    );
}

/// The two root jobs must consult the gate's verdict, not merely wait for it.
///
/// `gate` always succeeds, so a root job that only has `needs: gate` runs
/// unconditionally while it *looks* gated. `every_job_is_behind_the_gate`
/// above would still pass.
///
/// This covers the jobs whose `needs` is *exactly* `[gate]`, which is what a
/// root job looks like. A job with `needs: [gate, x]` is exempt on purpose: `x`
/// is itself downstream of the gate, so the job is already gated transitively
/// and an `if:` would be redundant.
#[test]
fn the_root_jobs_check_the_gates_verdict() {
    let workflow = workflow();
    for (id, body) in workflow_jobs(&workflow) {
        if job_needs(&body) != ["gate"] {
            continue;
        }
        let body = without_comments(&body);
        assert!(
            body.contains("needs.gate.outputs.run == 'true'"),
            "the `{id}` job depends on `gate` but never reads \
             `needs.gate.outputs.run`. `gate` always succeeds, so `{id}` runs \
             on every stacked PR while looking gated."
        );
    }
}

/// The gate decides on both the PR's base and the `ci/force-ci` label.
///
/// Without the base comparison, every PR builds. Without the label, nobody can
/// force a build of a middle layer, and the only sign of it is a stacked PR
/// that stays unbuilt.
#[test]
fn the_gate_decides_on_the_base_branch_and_the_force_label() {
    let workflow = workflow();
    let (_, body) = workflow_jobs(&workflow)
        .into_iter()
        .find(|(id, _)| *id == "gate")
        .expect("`heph.yml` has a `gate` job");
    let body = without_comments(&body);

    assert!(
        body.contains("default_branch"),
        "the `gate` job never mentions `default_branch`. Without comparing the \
         PR's base to it, the gate cannot tell a stacked PR from the one that \
         is about to land."
    );
    assert!(
        body.contains("github.event.pull_request.base.ref"),
        "the `gate` job never reads the PR's base ref, so its base comparison \
         cannot be against the PR's actual base."
    );
    assert!(
        body.contains("ci/force-ci"),
        "the `gate` job never mentions `ci/force-ci`, so there is no way to \
         build a mid-stack PR on demand."
    );
    assert!(
        body.contains("$GITHUB_OUTPUT"),
        "the `gate` job publishes no output, so `needs.gate.outputs.run` is \
         empty everywhere and every gated job is skipped — including on \
         master."
    );
}

/// Labelling a PR, and retargeting one, must each be able to start a run.
///
/// `labeled`: without it, labelling a stacked PR queues no run. The only way
/// to build the PR is then to push to it, which the label exists to avoid.
///
/// `edited`: without it, GitHub's automatic retarget of a child PR onto master
/// (when the base merges) queues nothing, and the child keeps the `skipped`
/// checks from when it was stacked. Branch protection reads `skipped` as a
/// pass, so the child becomes mergeable into master with content that was
/// never built. The gate's safety depends on this, and nothing else in the
/// tree enforces it.
#[test]
fn a_label_or_a_retarget_can_start_a_run() {
    let workflow = workflow();
    let trigger = without_comments(&pull_request_trigger(&workflow));
    let types = trigger
        .lines()
        .map(str::trim)
        .find(|line| line.starts_with("types:"))
        .unwrap_or_else(|| {
            panic!(
                "`on.pull_request` declares no `types:`, so it uses the default \
                 (opened/synchronize/reopened) and the `ci/force-ci` label \
                 cannot start a run"
            )
        });
    // Whole tokens: `unlabeled` contains `labeled`, so a substring check would
    // pass with `labeled` itself gone.
    let listed: Vec<&str> = types
        .trim_start_matches("types:")
        .trim()
        .trim_matches(|c| c == '[' || c == ']')
        .split(',')
        .map(str::trim)
        .collect();
    let types = listed.join(", ");
    assert!(
        listed.contains(&"labeled"),
        "`on.pull_request.types` omits `labeled`, so adding `ci/force-ci` to a \
         stacked PR queues nothing. Found: {types}"
    );
    assert!(
        listed.contains(&"unlabeled"),
        "`on.pull_request.types` omits `unlabeled`, so removing `ci/force-ci` \
         from a stacked PR leaves its forced run building to completion, \
         holding a whole run's worth of the account's concurrent jobs. \
         Found: {types}"
    );
    assert!(
        listed.contains(&"edited"),
        "`on.pull_request.types` omits `edited`, so GitHub's automatic \
         retarget of a stacked PR onto master queues no run and the PR stays \
         mergeable on its stale `skipped` checks. Found: {types}"
    );
    for required in ["opened", "synchronize", "reopened"] {
        assert!(
            listed.contains(&required),
            "`on.pull_request.types` omits `{required}`. Naming any `types:` \
             replaces the default set, so the omitted event now gets no CI at \
             all. Found: {types}"
        );
    }
}

/// The gate's reason has to be readable without a browser.
///
/// The `summary` job reports the verdict to `$GITHUB_STEP_SUMMARY`, which
/// renders only on the run page. It is not in `gh run view --log` and not in
/// `gh pr checks --json`, where an agent sees only `skipping` rows and an exit
/// code of 0. So the gate also gives the reason in two places that `gh` can
/// read: stdout, and a `::notice` annotation in the check-run API. This test
/// asserts the annotation: stdout is a substring of it, and a reader can get it
/// without a run id.
#[test]
fn the_gates_reason_reaches_a_cli_reader() {
    let workflow = workflow();
    let (_, body) = workflow_jobs(&workflow)
        .into_iter()
        .find(|(id, _)| *id == "gate")
        .expect("`heph.yml` has a `gate` job");
    let body = without_comments(&body);

    assert!(
        body.contains("::notice title=CI skipped::"),
        "the `gate` job emits no annotation when it skips. The run-page step \
         summary is invisible to `gh`, so the reason has to reach the \
         check-run API too."
    );
}

/// `summary` must distinguish "the gate skipped" from "the gate broke".
///
/// It is `always()`, so it also runs when `gate` failed or was cancelled (the
/// concurrency group of a PR often cancels superseded runs). A cancelled gate
/// has empty outputs, so a summary that branches on `outputs.run` alone would
/// report a broken workflow as a stacked PR.
#[test]
fn the_summary_tells_a_skip_apart_from_a_broken_gate() {
    let workflow = workflow();
    let (_, body) = workflow_jobs(&workflow)
        .into_iter()
        .find(|(id, _)| *id == "summary")
        .expect("`heph.yml` has a `summary` job");
    let body = without_comments(&body);

    assert!(
        body.contains("needs.gate.result"),
        "the `summary` job never reads `needs.gate.result`, so it cannot tell \
         a deliberate stacked-PR skip from a gate that was cancelled or \
         failed — and it will report the former for both."
    );
}

/// The stacked-PR decision belongs to `gate`, never to a `branches:` filter.
///
/// A `branches:` filter on `pull_request:` matches the PR's *base*, so
/// restricting it to master skips stacked PRs at the workflow level. That
/// produces *no* checks rather than skipped ones. An empty list reads like a
/// pass, `ci/force-ci` cannot override it, and nothing explains it:
/// https://github.com/hephbuild/heph/pull/240
#[test]
fn the_pull_request_trigger_is_unfiltered() {
    let workflow = workflow();
    let trigger = without_comments(&pull_request_trigger(&workflow));
    assert!(
        !trigger
            .lines()
            .map(str::trim)
            .any(|line| line.starts_with("branches:") || line.starts_with("branches-ignore:")),
        "`on.pull_request` carries a branch filter. It matches the PR's base, \
         so a stacked PR gets no workflow run and therefore no checks at all — \
         an empty check list, not a skipped one, with no way to override it. \
         Skip stacked PRs in the `gate` job instead:\n{trigger}"
    );
}

/// A test-only cdylib (`crates/plugin-entrypoint-test-cdylib`) is built and
/// uploaded by `build` for `bin_e2e`, and must never become a release asset.
/// The exclusion is by name: it is uploaded as `test-*`, and everything that
/// publishes or measures artifacts downloads `heph*` or `plugins_*`. A renamed
/// fixture or a wider download pattern would silently ship it in every
/// Pre-release.
#[test]
fn test_fixtures_are_never_published() {
    let workflow = workflow();
    let jobs = workflow_jobs(&workflow);
    let build = jobs
        .iter()
        .find(|(id, _)| *id == "build")
        .map(|(_, body)| without_comments(body))
        .expect("`heph.yml` has a `build` job");
    let fixture = build
        .lines()
        .map(str::trim)
        .find_map(|line| line.strip_prefix("TEST_ENTRYPOINT_NAME="))
        .expect("`build` names the entrypoint test cdylib");
    assert!(
        fixture.trim_matches('"').starts_with("test-"),
        "the test cdylib is uploaded as {fixture}; anything not `test-*` can \
         match the release's `heph*` pattern"
    );

    let perf = std::fs::read_to_string(
        Path::new(env!("CARGO_MANIFEST_DIR")).join(".github/workflows/perf.yml"),
    )
    .expect("read .github/workflows/perf.yml");
    // `go_e2e_count` downloads only the shards' test counts, never a build.
    let mut publishing = jobs
        .iter()
        .filter(|(id, _)| !["bin_e2e", "go_e2e_count"].contains(id))
        .map(|(id, body)| (format!("heph.yml {id}"), without_comments(body)))
        .collect::<Vec<_>>();
    publishing.push(("perf.yml".to_owned(), without_comments(&perf)));
    for (job, body) in publishing {
        for line in body.lines().map(str::trim) {
            let Some(pattern) = line.strip_prefix("pattern:") else {
                continue;
            };
            let pattern = pattern.trim().trim_matches('"');
            assert!(
                ["heph", "plugins_", "{heph*,plugins}_"]
                    .iter()
                    .any(|start| pattern.starts_with(start)),
                "{job} downloads `{pattern}`, which is not limited to `heph*` and \
                 `plugins_*` and so can pick up the test-only cdylib"
            );
        }
    }
}

/// `actions/runs?head_sha=` answers one page of 30 runs, newest first, and a
/// `master` commit keeps collecting runs that are not a push (`Stack status`
/// has one per finished CI run). Once 30 newer runs exist, the push run is not
/// on that page, and Perf fails because it cannot find a baseline that is
/// published. So the API must do the filtering.
#[test]
fn perf_asks_the_api_for_the_push_run_only() {
    let perf = std::fs::read_to_string(
        Path::new(env!("CARGO_MANIFEST_DIR")).join(".github/workflows/perf.yml"),
    )
    .expect("read .github/workflows/perf.yml");
    let perf = without_comments(&perf);
    let lookups: Vec<&str> = perf
        .lines()
        .filter(|line| line.contains("actions/runs?"))
        .collect();
    assert!(!lookups.is_empty(), "perf.yml no longer looks a run up");
    for lookup in lookups {
        assert!(
            lookup.contains("&event=push"),
            "a run lookup that filters one page of every event's runs: {}",
            lookup.trim()
        );
    }
}

// ---------------------------------------------------------------------------
// Structural checks over the parsed workflow.
//
// The checks above read the text. Everything below asks about transitive
// `needs:`, step conditions and step `env:`, where a line scanner can be wrong
// without a failure. So it parses the file with `serde_yaml`, and every helper
// returns `Option` so a test that cannot find what it looks for fails with its
// own message.

use serde_yaml::{Mapping, Value};
use std::collections::{BTreeMap, BTreeSet};

pub(super) fn parsed() -> Value {
    serde_yaml::from_str(&workflow()).expect("heph.yml parses as YAML")
}

fn jobs_map(wf: &Value) -> Option<&Mapping> {
    wf.get("jobs").and_then(Value::as_mapping)
}

pub(super) fn job<'a>(wf: &'a Value, id: &str) -> Option<&'a Value> {
    jobs_map(wf)?.get(id)
}

pub(super) fn job_ids(wf: &Value) -> Vec<String> {
    jobs_map(wf)
        .map(|jobs| {
            jobs.keys()
                .filter_map(Value::as_str)
                .map(str::to_string)
                .collect()
        })
        .unwrap_or_default()
}

/// A job's direct `needs:`, in either YAML form.
fn needs_of(job: &Value) -> Vec<String> {
    match job.get("needs") {
        Some(Value::String(one)) => vec![one.clone()],
        Some(Value::Sequence(many)) => many
            .iter()
            .filter_map(Value::as_str)
            .map(str::to_string)
            .collect(),
        _ => Vec::new(),
    }
}

/// Every job `id` waits for, directly or through another job.
fn needs_closure(wf: &Value, id: &str) -> BTreeSet<String> {
    let mut seen = BTreeSet::new();
    let mut stack: Vec<String> = job(wf, id).map(needs_of).unwrap_or_default();
    while let Some(dep) = stack.pop() {
        if seen.insert(dep.clone()) {
            stack.extend(job(wf, &dep).map(needs_of).unwrap_or_default());
        }
    }
    seen
}

/// A job's steps, with `parallel:` groups flattened into their members.
pub(super) fn steps(job: &Value) -> Vec<&Value> {
    fn walk<'a>(seq: &'a [Value], out: &mut Vec<&'a Value>) {
        for step in seq {
            match step.get("parallel").and_then(Value::as_sequence) {
                Some(group) => walk(group, out),
                None => out.push(step),
            }
        }
    }
    let mut out = Vec::new();
    if let Some(seq) = job.get("steps").and_then(Value::as_sequence) {
        walk(seq, &mut out);
    }
    out
}

/// A string field of a step or job, or `""`.
pub(super) fn field<'a>(v: &'a Value, key: &str) -> &'a str {
    v.get(key).and_then(Value::as_str).unwrap_or("")
}

fn env_of<'a>(v: &'a Value, key: &str) -> Option<&'a str> {
    v.get("env")?.get(key)?.as_str()
}

/// The first step whose `run:` contains `needle`.
fn step_running<'a>(job: &'a Value, needle: &str) -> Option<&'a Value> {
    steps(job)
        .into_iter()
        .find(|step| field(step, "run").contains(needle))
}

/// The step whose whole `run:` is exactly `command`.
fn step_running_exactly<'a>(job: &'a Value, command: &str) -> Option<&'a Value> {
    steps(job)
        .into_iter()
        .find(|step| field(step, "run").trim() == command)
}

/// The `os/arch` of each `strategy.matrix.include` entry.
fn coords(job: &Value) -> Vec<String> {
    job.get("strategy")
        .and_then(|s| s.get("matrix"))
        .and_then(|m| m.get("include"))
        .and_then(Value::as_sequence)
        .map(|entries| {
            entries
                .iter()
                .map(|e| format!("{}/{}", field(e, "os"), field(e, "arch")))
                .collect()
        })
        .unwrap_or_default()
}

/// What the fake `gh` answers when the gate lists the PRs stacked on this one.
#[derive(Debug, Clone, Copy)]
enum Lookup {
    /// `gh` prints this (what the real one prints after `--jq`: `#12 #34`, or
    /// nothing for no children).
    Children(&'static str),
    /// `gh` exits 1, as on an API outage or a token without `pull-requests`.
    Fails,
}

/// What a run of the gate script did.
#[derive(Debug)]
struct GateRun {
    run: String,
    reason: String,
    /// The fake `gh`'s argv, one per line, or `None` when it was never called.
    gh_args: Option<String>,
}

/// Runs the gate's `Decide` step as Actions would (`bash -e -o pipefail`),
/// with `env` as its whole environment and a fake `gh` first on `PATH`.
fn run_gate(script: &str, env: &[(&str, &str)], lookup: Lookup) -> GateRun {
    use std::os::unix::fs::PermissionsExt;

    let dir = tempfile::tempdir().expect("tempdir");
    let output = dir.path().join("github_output");
    let gh_args = dir.path().join("gh_args");
    let bin = dir.path().join("bin");
    std::fs::create_dir(&bin).expect("creating the fake gh's directory");
    let gh = bin.join("gh");
    std::fs::write(
        &gh,
        "#!/bin/sh\n\
         printf '%s\\n' \"$@\" > \"$FAKE_GH_ARGS\"\n\
         [ -n \"$FAKE_GH_FAIL\" ] && exit 1\n\
         printf '%s' \"$FAKE_GH_CHILDREN\"\n",
    )
    .expect("writing the fake gh");
    std::fs::set_permissions(&gh, std::fs::Permissions::from_mode(0o755))
        .expect("making the fake gh executable");
    let script_path = dir.path().join("decide.sh");
    std::fs::write(&script_path, script).expect("writing the gate script");

    let mut path = std::ffi::OsString::from(&bin);
    path.push(":");
    path.push(std::env::var_os("PATH").unwrap_or_default());
    let mut cmd = std::process::Command::new("bash");
    cmd.args(["--noprofile", "--norc", "-e", "-o", "pipefail"])
        .arg(&script_path)
        .env_clear()
        .env("PATH", path)
        .env("GITHUB_OUTPUT", &output)
        .env("FAKE_GH_ARGS", &gh_args)
        .envs(env.iter().copied());
    match lookup {
        Lookup::Children(children) => cmd.env("FAKE_GH_CHILDREN", children),
        Lookup::Fails => cmd.env("FAKE_GH_FAIL", "1"),
    };
    let status = cmd.output().expect("running the gate script with bash");
    assert!(
        status.status.success(),
        "the gate script failed for {env:?}: {}",
        String::from_utf8_lossy(&status.stderr)
    );
    let written = std::fs::read_to_string(&output).expect("reading $GITHUB_OUTPUT");
    // A missing key reads as "", which the caller's assertions reject.
    let out = |key: &str| {
        written
            .lines()
            .find_map(|l| l.strip_prefix(key)?.strip_prefix('='))
            .unwrap_or_default()
            .to_string()
    };
    GateRun {
        run: out("run"),
        reason: out("reason"),
        gh_args: std::fs::read_to_string(&gh_args).ok(),
    }
}

/// One row of the gate's decision table.
struct Case {
    what: &'static str,
    event: &'static str,
    base: &'static str,
    default: &'static str,
    forced: bool,
    /// Whether the PR carries `ci/skip`.
    skip: bool,
    lookup: Lookup,
    builds: bool,
    /// Whether the gate should ask GitHub which PRs are stacked on this one.
    asks: bool,
}

/// The gate's decision, case by case, from the script itself.
///
/// The checks above prove that the gate *reads* the base and the label. This
/// one proves what it does with them. One run is more jobs than the account can
/// run at once, so every extra build queues. A stack builds its bottom (it
/// targets master, its checks are required) and its top (nothing is stacked on
/// it, and its tree holds every layer), and skips every layer between.
///
/// A gate that builds a middle layer costs a run per push. One that skips the
/// top leaves the stack untested. One that skips a master-targeting PR lets its
/// required checks conclude `skipped`, which branch protection reads as a pass.
/// So the decision for a master-targeting PR never waits on the API.
#[test]
fn the_gate_script_decides_who_builds() {
    let wf = parsed();
    let gate = job(&wf, "gate").expect("`heph.yml` has a `gate` job");
    let decide = steps(gate)
        .into_iter()
        .find(|s| field(s, "id") == "decide")
        .expect("the `gate` job has a step with `id: decide`");
    assert_eq!(
        env_of(decide, "FORCED"),
        Some("${{ contains(github.event.pull_request.labels.*.name, 'ci/force-ci') }}"),
        "`FORCED` must be exactly whether the PR's *current* labels include \
         `ci/force-ci` — on `unlabeled` too, where the payload's label list \
         no longer has it."
    );
    assert_eq!(
        env_of(decide, "SKIP"),
        Some("${{ contains(github.event.pull_request.labels.*.name, 'ci/skip') }}"),
        "`SKIP` must be exactly whether the PR's *current* labels include \
         `ci/skip`"
    );
    assert_eq!(
        env_of(decide, "HEAD"),
        Some("${{ github.event.pull_request.head.ref }}"),
        "the PRs stacked on this one are the ones based on its *head* branch"
    );
    assert_eq!(
        gate.get("permissions")
            .and_then(|p| p.get("pull-requests"))
            .and_then(Value::as_str),
        Some("read"),
        "the gate lists open PRs, so its token needs `pull-requests: read`; \
         without it every lookup fails and every middle layer builds"
    );
    let script = field(decide, "run");

    let stacked = |what, forced, lookup, builds| Case {
        what,
        event: "pull_request",
        base: "feat/base",
        default: "master",
        forced,
        skip: false,
        lookup,
        builds,
        asks: !forced,
    };
    let unstacked = |what, event, base, default, builds| Case {
        what,
        event,
        base,
        default,
        forced: false,
        skip: false,
        // Would make it skip, if the gate asked.
        lookup: Lookup::Children("#2"),
        builds,
        asks: false,
    };
    let cases = [
        unstacked("a push to master", "push", "", "master", true),
        unstacked("a master PR", "pull_request", "master", "master", true),
        unstacked(
            "a default branch not named master",
            "pull_request",
            "main",
            "main",
            true,
        ),
        Case {
            forced: true,
            ..unstacked(
                "a master PR with the label",
                "pull_request",
                "master",
                "master",
                true,
            )
        },
        stacked("the top of a stack", false, Lookup::Children(""), true),
        stacked("a middle layer", false, Lookup::Children("#7"), false),
        stacked(
            "a layer under two PRs",
            false,
            Lookup::Children("#7 #8"),
            false,
        ),
        stacked("a forced middle layer", true, Lookup::Children("#7"), true),
        stacked("a failed lookup", false, Lookup::Fails, true),
        Case {
            base: "main",
            ..stacked(
                "a base merely named like a trunk",
                false,
                Lookup::Children("#7"),
                false,
            )
        },
        Case {
            base: "master-next",
            ..stacked(
                "a base that starts with the default's name",
                false,
                Lookup::Children("#7"),
                false,
            )
        },
        Case {
            skip: true,
            ..unstacked(
                "a master PR with ci/skip",
                "pull_request",
                "master",
                "master",
                false,
            )
        },
        Case {
            skip: true,
            asks: false,
            ..stacked(
                "the top of a stack with ci/skip",
                false,
                Lookup::Children(""),
                false,
            )
        },
        Case {
            skip: true,
            ..stacked(
                "ci/skip beside ci/force-ci",
                true,
                Lookup::Children("#7"),
                false,
            )
        },
        Case {
            skip: true,
            ..unstacked(
                "a push, whatever the label says",
                "push",
                "",
                "master",
                true,
            )
        },
    ];
    for case in cases {
        let Case {
            what,
            event,
            base,
            default,
            forced,
            skip,
            lookup,
            builds,
            asks,
        } = case;
        let forced_s = if forced { "true" } else { "false" };
        let skip_s = if skip { "true" } else { "false" };
        let got = run_gate(
            script,
            &[
                ("EVENT", event),
                ("BASE", base),
                ("HEAD", "feat/this"),
                ("DEFAULT_BRANCH", default),
                ("FORCED", forced_s),
                ("SKIP", skip_s),
                ("GH_TOKEN", "fake"),
                ("GH_REPO", "owner/repo"),
            ],
            lookup,
        );
        let GateRun {
            run,
            reason,
            gh_args,
        } = got;
        assert_eq!(
            run,
            builds.to_string(),
            "{what}: event={event} base={base} default={default} forced={forced} \
             skip={skip} lookup={lookup:?} should {}build; the gate said: {reason}",
            if builds { "" } else { "not " }
        );
        assert!(!reason.is_empty(), "{what}: the gate gave no reason");
        assert_eq!(
            gh_args.is_some(),
            asks,
            "{what}: the gate {} GitHub for the PRs stacked on it",
            if asks { "should ask" } else { "must not ask" }
        );
        if let Some(args) = gh_args {
            let args: Vec<&str> = args.lines().collect();
            assert!(
                args.windows(2).any(|w| w == ["--base", "feat/this"])
                    && args.windows(2).any(|w| w == ["--state", "open"]),
                "{what}: the gate must list the *open* PRs based on its head \
                 branch. It ran: gh {args:?}"
            );
        }
        if skip && !builds {
            assert!(
                reason.contains("ci/skip"),
                "{what}: the skip must name the label that caused it. Got: {reason}"
            );
        } else if !builds {
            assert!(
                reason.contains("is stacked on it") && reason.contains("ci/force-ci"),
                "{what}: a skip must name the PR stacked on this one, whose run \
                 to read, and the label that overrides it. Got: {reason}"
            );
        }
    }
}

/// The condition for a label or an edit that changes nothing about CI.
const CHANGES_NOTHING: &str = "github.event.action == 'edited' && !github.event.changes.base \
     || contains(fromJSON('[\"labeled\", \"unlabeled\"]'), github.event.action) \
     && github.event.label.name != 'ci/skip' \
     && (github.event.label.name != 'ci/force-ci' \
     || github.event.pull_request.base.ref == github.event.repository.default_branch)";

/// Editing the title, the body or a label of a PR must not restart its CI, and
/// must not touch its required checks.
///
/// Such an edit still starts a run. In the PR's concurrency group, that run would
/// cancel the one in progress. With a gate that runs, it would build everything.
/// With a job that is skipped under a required name, it would turn a failed check
/// into a pass.
#[test]
fn an_edit_that_changes_nothing_leaves_ci_alone() {
    let wf = parsed();
    let group = wf
        .get("concurrency")
        .map(|c| field(c, "group"))
        .unwrap_or_default();
    assert_eq!(
        group,
        format!(
            "ci-${{{{ ({CHANGES_NOTHING}) && github.run_id || github.event_name == \
             'pull_request' && github.ref || github.sha }}}}"
        )
    );
    let gate = job(&wf, "gate").expect("a `gate` job");
    assert_eq!(
        field(gate, "if"),
        format!("${{{{ !({CHANGES_NOTHING}) }}}}")
    );
    for (id, name) in [
        ("c_layer_miri", "C layer Miri"),
        ("protocol_frozen", "Protocol frozen"),
    ] {
        assert_eq!(
            field(job(&wf, id).expect("the job"), "name"),
            format!(
                "${{{{ needs.gate.outputs.run == 'true' && '{name}' || '{name} (skipped)' }}}}"
            ),
            "`{id}` is required and no matrix, so it must not be skipped under \
             the required name"
        );
    }
    let summary = job(&wf, "summary").expect("a `summary` job");
    assert_eq!(
        field(summary, "if"),
        "always() && needs.gate.result != 'skipped'",
        "`always()` alone would run a job for every edit"
    );
}

/// A skipped run must leave required checks *missing*, so that `ci/skip` on a PR
/// that targets master blocks its merge.
///
/// Branch protection reads a skipped check as a pass. A skipped matrix job does
/// not expand its name, so the checks of its legs are missing instead. That holds
/// only while these jobs are a matrix, are named by it, and do not run when the
/// gate skips: no `always()`, which would run them after a skipped `needs`.
#[test]
fn a_skipped_run_leaves_required_checks_missing() {
    let wf = parsed();
    for id in ["build", "lint", "test", "go_e2e", "bin_e2e"] {
        let j = job(&wf, id).unwrap_or_else(|| panic!("a `{id}` job"));
        assert!(
            j.get("strategy").and_then(|s| s.get("matrix")).is_some()
                && field(j, "name").contains("${{ matrix."),
            "`{id}` must be a matrix job named by its matrix: otherwise its \
             check is `skipped` under `ci/skip`, which reads as a pass"
        );
        let cond = j.get("if").and_then(Value::as_str).unwrap_or_default();
        assert!(
            !cond.contains("always()") && !cond.contains("cancelled()"),
            "`{id}` would run although the gate skipped: {cond}"
        );
    }
}

/// The macOS runners each kind of run gets, from the step's own script. Each
/// label moves only its own job and does nothing on a fork's PR, and an unset
/// variable must fall back rather than fail: a failed gate skips the required
/// checks, which branch protection reads as passes.
#[test]
fn the_gate_picks_the_macos_runners() {
    let wf = parsed();
    let gate = job(&wf, "gate").expect("`heph.yml` has a `gate` job");
    let pick = steps(gate)
        .into_iter()
        .find(|s| field(s, "id") == "macos")
        .expect("the `gate` job has a step with `id: macos`");
    for (key, expr) in [
        ("EVENT", "${{ github.event_name }}"),
        ("REF", "${{ github.ref }}"),
        (
            "SAME_REPO",
            "${{ github.event.pull_request.head.repo.full_name == github.repository }}",
        ),
        (
            "PREMIUM_BUILD",
            "${{ contains(github.event.pull_request.labels.*.name, 'ci/premium-mac-runner-build') }}",
        ),
        (
            "PREMIUM_TEST",
            "${{ contains(github.event.pull_request.labels.*.name, 'ci/premium-mac-runner-test') }}",
        ),
    ] {
        assert_eq!(env_of(pick, key), Some(expr), "`{key}`");
    }
    const VARS: [&str; 5] = [
        "MACOS_RUNNER",
        "MACOS_RUNNER_MASTER_BUILD",
        "MACOS_RUNNER_MASTER_TEST",
        "MACOS_RUNNER_PREMIUM_BUILD",
        "MACOS_RUNNER_PREMIUM_TEST",
    ];
    for var in VARS {
        let expr = format!("${{{{ vars.{var} }}}}");
        assert_eq!(env_of(pick, var), Some(expr.as_str()));
    }
    let outputs = gate.get("outputs").expect("the gate has outputs");
    for id in ["build", "test"] {
        assert_eq!(
            field(outputs, &format!("macos_runner_{id}")),
            format!("${{{{ steps.macos.outputs.{id} }}}}")
        );
        let j = job(&wf, id).expect("a job per macOS leg");
        let entry = leg(j, "darwin/arm64").expect("a darwin/arm64 leg");
        assert_eq!(
            field(entry, "runs-on"),
            format!("${{{{ needs.gate.outputs.macos_runner_{id} }}}}"),
            "`{id}`"
        );
        assert!(
            needs_of(j).iter().any(|n| n == "gate"),
            "`{id}` reads needs.gate but does not need it, so its runner is empty"
        );
    }

    // (event, ref)
    const PUSH: (&str, &str) = ("push", "refs/heads/master");
    const OTHER_BRANCH: (&str, &str) = ("push", "refs/heads/feat/master");
    const TAG: (&str, &str) = ("push", "refs/tags/master");
    const PR: (&str, &str) = ("pull_request", "refs/pull/1/merge");
    const FREE: &str = "macos-latest";
    const NONE: [bool; 2] = [false; 2];
    const ALL: [bool; 2] = [true; 2];
    let set = ["def", "m-b", "m-t", "p-b", "p-t"];
    let only_default = ["def", "", "", "", ""];
    let unset = [""; 5];
    // ((event, ref), same repo, [build, test] labels, VARS' values,
    //  [build, test] runners)
    let cases = [
        (PUSH, false, NONE, set, ["m-b", "m-t"]),
        // The master runners are for master alone.
        (OTHER_BRANCH, false, NONE, set, ["def"; 2]),
        (TAG, false, NONE, set, ["def"; 2]),
        (PR, true, NONE, set, ["def"; 2]),
        (PR, true, [true, false], set, ["p-b", "def"]),
        (PR, true, [false, true], set, ["def", "p-t"]),
        (PR, true, ALL, set, ["p-b", "p-t"]),
        (PR, false, NONE, set, [FREE; 2]),
        (PR, false, ALL, set, [FREE; 2]),
        (PUSH, false, NONE, only_default, ["def"; 2]),
        (PR, true, ALL, only_default, ["def"; 2]),
        // Never the free runner: only a fork gets that.
        (PUSH, false, NONE, unset, [""; 2]),
        (PR, true, ALL, unset, [""; 2]),
        (PR, true, NONE, unset, [""; 2]),
        (PR, false, ALL, unset, [FREE; 2]),
    ];
    for ((event, git_ref), same_repo, labels, vars, [build, test]) in cases {
        let dir = tempfile::tempdir().expect("tempdir");
        let output = dir.path().join("github_output");
        let ran = std::process::Command::new("bash")
            .args(["--noprofile", "--norc", "-e", "-o", "pipefail", "-c"])
            .arg(field(pick, "run"))
            .env("GITHUB_OUTPUT", &output)
            .env("EVENT", event)
            .env("REF", git_ref)
            .env("SAME_REPO", same_repo.to_string())
            .env("PREMIUM_BUILD", labels[0].to_string())
            .env("PREMIUM_TEST", labels[1].to_string())
            .envs(VARS.into_iter().zip(vars))
            .output()
            .expect("running the runner script with bash");
        let what = format!(
            "event={event} ref={git_ref} same_repo={same_repo} labels={labels:?} vars={vars:?}"
        );
        assert!(ran.status.success(), "{what}: the script failed: {ran:?}");
        let written = std::fs::read_to_string(&output).expect("reading $GITHUB_OUTPUT");
        assert_eq!(written, format!("build={build}\ntest={test}\n"), "{what}");
    }
}

const PLATFORMS: [&str; 3] = ["darwin/arm64", "linux/amd64", "linux/arm64"];

/// The Go end-to-end jobs depend on `gate` like every other job.
/// `every_job_is_behind_the_gate` covers them too, from the text. This test
/// reads the parsed `needs:`, which also understands a block list.
#[test]
fn go_e2e_jobs_are_behind_the_gate() {
    let wf = parsed();
    for id in ["go_e2e_build", "go_e2e", "go_e2e_count"] {
        assert!(job(&wf, id).is_some(), "no `{id}` job");
        assert!(
            needs_closure(&wf, id).contains("gate"),
            "`{id}` does not wait for `gate`, so it runs on stacked PRs"
        );
    }
}

/// Lint runs on every supported platform, each leg in the `lint` job, and no
/// test job lints.
///
/// Lint as the first step of a Test leg would save a macOS slot, but it puts a
/// ~7 min warm lint ahead of the tests. `Test darwin/arm64` then takes 28 min,
/// against 19 min for every other check, and the whole run waits for it.
#[test]
fn every_platform_lints_in_its_own_job() {
    let wf = parsed();
    let lint = job(&wf, "lint").expect("a `lint` job");
    let mut legs = coords(lint);
    legs.sort();
    assert_eq!(
        legs, PLATFORMS,
        "the `lint` job has one leg per supported platform"
    );
    assert!(
        step_running_exactly(lint, "lint").is_some(),
        "the `lint` job runs the `lint` script"
    );

    let test = job(&wf, "test").expect("a `test` job");
    assert!(
        step_running_exactly(test, "lint").is_none(),
        "`test` runs `lint`, which puts it on that test job's critical path; \
         lint belongs to the `lint` job"
    );
}

/// The `strategy.matrix.include` entry of `job` for `os/arch`.
fn leg<'a>(job: &'a Value, coord: &str) -> Option<&'a Value> {
    job.get("strategy")?
        .get("matrix")?
        .get("include")?
        .as_sequence()?
        .iter()
        .find(|e| format!("{}/{}", field(e, "os"), field(e, "arch")) == coord)
}

/// The crates a `TST_SCOPE` excludes, after checking it is the workspace.
fn excluded_by(scope: &str) -> BTreeSet<&str> {
    let words: Vec<&str> = scope.split_whitespace().collect();
    assert!(
        words.contains(&"--workspace"),
        "`test` is the workspace: {scope}"
    );
    assert!(
        !words.contains(&"-p"),
        "`test` selects no single crate: {scope}"
    );
    words
        .windows(2)
        .filter(|w| w.first() == Some(&"--exclude"))
        .filter_map(|w| w.get(1).copied())
        .collect()
}

/// Every platform tests the workspace minus exactly `bin-e2e` and
/// `plugingo-e2e`, and the `go_e2e` jobs run `plugingo-e2e`. Running only the
/// crates with platform-conditional code on darwin and linux/arm64 saves
/// little: it is still nearly the whole suite, and every other crate goes
/// untested there. darwin and linux/arm64 keep `plugingo-e2e` in scope only for
/// its Go smoke tests, which `go_smoke_runs_inside_tst` pins.
#[test]
fn test_plus_go_e2e_covers_the_workspace() {
    let wf = parsed();
    let test = job(&wf, "test").expect("a `test` job");
    let mut legs = coords(test);
    legs.sort();
    assert_eq!(legs, PLATFORMS, "`test` has one leg per supported platform");
    let step = step_running_exactly(test, "tst").expect("`test` runs `tst`");
    assert_eq!(
        env_of(step, "TST_SCOPE"),
        Some("${{ matrix.tst-scope }}"),
        "each leg's scope is its matrix entry's"
    );
    for coord in PLATFORMS {
        let entry = leg(test, coord).expect("a matrix entry per leg");
        let mut excluded = excluded_by(field(entry, "tst-scope"));
        if coord != "linux/amd64" {
            assert!(
                !excluded.contains("plugingo-e2e"),
                "{coord} keeps plugingo-e2e for its Go smoke tests"
            );
            excluded.insert("plugingo-e2e");
        }
        assert_eq!(
            excluded,
            BTreeSet::from(["bin-e2e", "plugingo-e2e"]),
            "{coord}: `test` must exclude only bin-e2e (its own job) and \
             plugingo-e2e (go_e2e)"
        );
    }

    let build = job(&wf, "go_e2e_build").expect("a `go_e2e_build` job");
    let archive = step_running(build, "nextest archive").expect("go_e2e_build archives");
    assert!(
        field(archive, "run").contains("-p plugingo-e2e"),
        "go_e2e_build archives plugingo-e2e"
    );
    let shards = job(&wf, "go_e2e").expect("a `go_e2e` job");
    assert!(
        step_running(shards, "--archive-file").is_some(),
        "go_e2e runs the archive"
    );
    for id in ["go_e2e_build", "go_e2e"] {
        let runs_on = job(&wf, id).map(|j| field(j, "runs-on")).unwrap_or("");
        assert_eq!(runs_on, "ubuntu-latest", "`{id}` runs on linux/amd64");
    }
}

/// The tests in `source` under `#[cfg(target_os = "macos")]`, by name.
fn macos_only_tests(source: &str) -> Vec<&str> {
    source
        .split("\n#[cfg(target_os = \"macos\")]\n")
        .skip(1)
        .filter_map(|item| {
            let (attributes, rest) = item.split_once("fn ")?;
            attributes
                .contains("test")
                .then(|| rest.split('(').next())?
        })
        .collect()
}

/// The Go smoke tests run inside the `tst` pass on every leg but
/// linux/amd64 (which runs all of `plugingo-e2e` in `go_e2e`). The
/// `ci-go-smoke` nextest profile keeps them and drops the rest of the crate.
/// `HEPH_E2E_DEVENV_GO_SMOKE=1` turns on `devenv_host_toolchain`, which
/// otherwise returns early and passes without a check. `HEPH_E2E_DEVENV` would
/// also start `crates/e2e`'s devenv suite in the same pass.
#[test]
fn go_smoke_runs_inside_tst() {
    let wf = parsed();
    let test = job(&wf, "test").expect("a `test` job");
    let step = step_running_exactly(test, "tst").expect("`test` runs `tst`");
    assert_eq!(
        env_of(step, "NEXTEST_PROFILE"),
        Some("${{ matrix.nextest-profile }}")
    );
    assert_eq!(
        env_of(step, "HEPH_E2E_DEVENV_GO_SMOKE"),
        Some("${{ matrix.go-smoke }}")
    );
    assert_eq!(
        env_of(step, "HEPH_E2E_DEVENV"),
        None,
        "HEPH_E2E_DEVENV would run crates/e2e's devenv suite too"
    );
    for coord in PLATFORMS {
        let entry = leg(test, coord).expect("a matrix entry per leg");
        let (profile, smoke) = if coord == "linux/amd64" {
            ("ci", "")
        } else {
            ("ci-go-smoke", "1")
        };
        assert_eq!(field(entry, "nextest-profile"), profile, "{coord}");
        assert_eq!(field(entry, "go-smoke"), smoke, "{coord}");
    }

    let config =
        std::fs::read_to_string(Path::new(env!("CARGO_MANIFEST_DIR")).join(".config/nextest.toml"))
            .expect("read .config/nextest.toml");
    let (_, smoke) = config
        .split_once("\n[profile.ci-go-smoke]\n")
        .expect("nextest.toml has a [profile.ci-go-smoke]");
    let smoke = smoke.split("\n[").next().unwrap_or(smoke);
    assert!(
        smoke.contains("inherits = \"ci\""),
        "ci-go-smoke keeps the ci profile's timeout and no-retry rules: {smoke}"
    );
    for binary in ["testmain", "devenv_host_toolchain", "staged_toolchain"] {
        assert!(
            smoke.contains(&format!("binary_id(plugingo-e2e::{binary})")),
            "ci-go-smoke keeps plugingo-e2e's {binary}: {smoke}"
        );
    }
    // One test of its binary, not the whole binary: the rest of split_export
    // checks heph's own logic, the same on every platform.
    assert!(
        smoke.contains(
            "(binary_id(plugingo-e2e::split_export) & test(=split_binary_with_asm_and_x_sys_links))"
        ),
        "ci-go-smoke keeps split_export's link smoke: {smoke}"
    );

    // A test that exists only on macOS runs in the darwin leg or nowhere.
    let tests = Path::new(env!("CARGO_MANIFEST_DIR")).join("crates/plugingo-e2e/tests");
    let mut macos_only = 0;
    for entry in std::fs::read_dir(&tests).expect("list plugingo-e2e's tests") {
        let path = entry.expect("an entry").path();
        if path.extension().is_none_or(|e| e != "rs") {
            continue;
        }
        let binary = path.file_stem().and_then(|s| s.to_str()).expect("a name");
        let source = std::fs::read_to_string(&path).expect("read a test file");
        for name in macos_only_tests(&source) {
            macos_only += 1;
            assert!(
                smoke.contains(&format!(
                    "binary_id(plugingo-e2e::{binary}) & test(={name})"
                )) || smoke.contains(&format!("| binary_id(plugingo-e2e::{binary}) |")),
                "{binary}.rs: `{name}` exists only on macOS, and ci-go-smoke filters it \
                 out there, so CI never runs it"
            );
        }
    }
    assert!(macos_only > 0, "the race binary test is macOS only");

    // The step that leaves the other test binaries out of the build takes its list
    // from every `binary_id(...)` in the file.
    assert_eq!(
        config.matches("binary_id(").count(),
        smoke.matches("binary_id(").count(),
        "only ci-go-smoke may use `binary_id(`: go-smoke-only.sh keeps each test \
         binary that the file names that way"
    );
    let keep = step_running(test, "go-smoke-only.sh").expect("`test` drops unused test files");
    assert_eq!(
        keep.get("if").and_then(Value::as_str),
        Some("matrix.nextest-profile == 'ci-go-smoke'"),
        "only the legs with the filter may leave test files out"
    );
}

/// The shard list, the shards' filters, the name's denominator and the count
/// check agree. The filters always cover every test: the last shard runs
/// everything that the others do not name (`not (A | B | …)`), so a new test
/// binary runs somewhere without a workflow edit.
#[test]
fn go_e2e_shards_agree_on_their_count() {
    let wf = parsed();
    let shards = job(&wf, "go_e2e").expect("a `go_e2e` job");
    let matrix = shards
        .get("strategy")
        .and_then(|s| s.get("matrix"))
        .expect("go_e2e has a matrix");
    let list = matrix
        .get("shard")
        .and_then(Value::as_sequence)
        .expect("go_e2e has a `matrix.shard` list");
    let n = list.len();
    let expected: Vec<u64> = (1..=n as u64).collect();
    let got: Vec<u64> = list.iter().filter_map(Value::as_u64).collect();
    assert_eq!(got, expected, "shards are numbered 1..=N");

    let include = matrix
        .get("include")
        .and_then(Value::as_sequence)
        .expect("go_e2e's `matrix.include` gives each shard its filter");
    let filters: Vec<&str> = expected
        .iter()
        .map(|k| {
            let mut of_k = include
                .iter()
                .filter(|e| e.get("shard").and_then(Value::as_u64) == Some(*k));
            let entry = of_k
                .next()
                .unwrap_or_else(|| panic!("shard {k} has no filter"));
            assert!(of_k.next().is_none(), "shard {k} has two filters");
            field(entry, "filter")
        })
        .collect();
    let (last, named) = filters.split_last().expect("at least one shard");
    assert_eq!(
        *last,
        format!("not ({})", named.join(" | ")),
        "the last shard runs everything the others do not name"
    );
    let mut binaries: Vec<&str> = named.iter().flat_map(|f| f.split(" | ")).collect();
    assert!(
        binaries
            .iter()
            .all(|b| b.starts_with("binary_id(plugingo-e2e::") && b.ends_with(')')),
        "a named shard is a union of whole binaries, so no test is in two shards: {named:?}"
    );
    let before = binaries.len();
    binaries.sort_unstable();
    binaries.dedup();
    assert_eq!(
        binaries.len(),
        before,
        "no binary is named by two shards: {named:?}"
    );

    let run = field(
        step_running(shards, "--archive-file").expect("go_e2e runs the archive"),
        "run",
    );
    assert!(
        run.contains("-E \"$FILTER\"") && !run.contains("--partition"),
        "go_e2e runs its shard's filter, not a partition: {run}"
    );
    assert!(
        run.contains("--no-tests=fail"),
        "an empty shard fails: {run}"
    );
    assert!(
        field(shards, "name").ends_with(&format!("/{n}")),
        "the check name shows the shard count"
    );

    let count = job(&wf, "go_e2e_count").expect("a `go_e2e_count` job");
    let check = step_running(count, "EXPECTED").expect("go_e2e_count compares counts");
    assert_eq!(env_of(check, "SHARDS"), Some(n.to_string().as_str()));
    let needs = needs_of(count);
    assert!(
        needs.iter().any(|d| d == "go_e2e") && needs.iter().any(|d| d == "go_e2e_build"),
        "go_e2e_count waits for the shards and the build: {needs:?}"
    );
}

/// `plugingo-e2e` is excluded from `test`'s doctest pass as well as its
/// nextest pass, and the `go_e2e` jobs run no doctests. That loses nothing only
/// while the crate has no library, and so no doctests.
#[test]
fn go_e2e_drops_no_doctests() {
    let root = Path::new(env!("CARGO_MANIFEST_DIR")).join("crates/plugingo-e2e");
    let manifest =
        std::fs::read_to_string(root.join("Cargo.toml")).expect("read plugingo-e2e's Cargo.toml");
    assert!(
        !root.join("src/lib.rs").exists() && !manifest.contains("[lib]"),
        "plugingo-e2e has a library now, so it can have doctests, and nothing \
         runs them: `test` excludes the crate from `cargo test --doc` too. Run \
         its doctests somewhere (e.g. a `cargo test --doc -p plugingo-e2e` step \
         in go_e2e_build)."
    );
}

/// Every nextest run in CI uses the `ci` profile: a per-test timeout, so a
/// hang is a named TIMEOUT, and no retries, so a flake is a failure.
#[test]
fn ci_runs_the_nextest_ci_profile() {
    let wf = parsed();
    assert_eq!(
        env_of(&wf, "NEXTEST_PROFILE"),
        Some("ci"),
        "the workflow sets NEXTEST_PROFILE=ci for every job"
    );
    let config =
        std::fs::read_to_string(Path::new(env!("CARGO_MANIFEST_DIR")).join(".config/nextest.toml"))
            .expect("read .config/nextest.toml");
    let (_, ci) = config
        .split_once("\n[profile.ci]\n")
        .expect("nextest.toml has a [profile.ci]");
    let ci = ci.split("\n[").next().unwrap_or(ci);
    let settings: Vec<&str> = ci
        .lines()
        .map(str::trim)
        .filter(|l| !l.starts_with('#'))
        .collect();
    assert!(
        settings.contains(&"retries = 0"),
        "the ci profile retries nothing: {settings:?}"
    );
    assert!(
        settings.iter().any(|l| l.starts_with("slow-timeout")),
        "the ci profile has a slow-timeout: {settings:?}"
    );
}

/// The test steps print a panic's backtrace but record none in an error.
/// `RUST_BACKTRACE` alone makes every `anyhow::Error` walk the stack, in
/// passing tests too, and macOS e2e tests are then several times slower.
#[test]
fn test_steps_record_no_backtrace_in_errors() {
    let wf = parsed();
    let test = job(&wf, "test").expect("a `test` job");
    let shards = job(&wf, "go_e2e").expect("a `go_e2e` job");
    for step in [
        step_running_exactly(test, "tst").expect("`test` runs `tst`"),
        step_running(shards, "nextest run").expect("`go_e2e` runs nextest"),
    ] {
        assert_eq!(env_of(step, "RUST_BACKTRACE"), Some("1"));
        assert_eq!(env_of(step, "RUST_LIB_BACKTRACE"), Some("0"));
    }
}

/// Jobs whose result says something about the code rather than about the
/// artifacts. Publishing must never wait on one of them.
const CHECK_JOBS: [&str; 10] = [
    "c_layer",
    "c_layer_miri",
    "protocol_frozen",
    "lint",
    "test",
    "go_e2e_build",
    "go_e2e",
    "go_e2e_count",
    "bin_e2e_warm",
    "bin_e2e",
];

/// The step of the gate that finds what changed.
fn filter_step(wf: &Value) -> &Value {
    let all = steps(job(wf, "gate").expect("gate"));
    let step = all.into_iter().find(|s| field(s, "id") == "changed");
    step.expect("the gate's step `changed`")
}

/// The gate's filters: the paths under each name. The action matches them with
/// picomatch, where the name of a directory does not match the files in it. Of
/// the wildcards, use only `*` and `**`: for those, git's `:(glob)`, which the
/// tests match with, gives the same result.
pub(super) fn filters(wf: &Value) -> BTreeMap<String, Vec<String>> {
    let with = filter_step(wf).get("with").expect("its inputs");
    let filters: BTreeMap<String, Vec<String>> =
        serde_yaml::from_str(field(with, "filters")).expect("the filters are YAML");
    for path in filters.values().flatten() {
        assert!(!path.contains(['!', '?', '[', '{', '(']), "{path}");
        let file = Path::new(env!("CARGO_MANIFEST_DIR")).join(path);
        assert!(
            path.contains('*') || file.is_file(),
            "{path} is no file; a directory takes `/**`"
        );
    }
    filters
}

/// The jobs that pass at once when nothing they check changed, and the gate's
/// filter that says so.
const FILTERED_JOBS: [(&str, &str); 3] = [
    ("c_layer", "c_layer"),
    ("c_layer_miri", "c_layer"),
    ("protocol_frozen", "protocol"),
];

/// A required check that is skipped, or whose steps are, is green: a wrong name
/// or condition here would silently turn a check off.
#[test]
fn a_filtered_job_skips_its_steps_only_when_the_gate_says_so() {
    let wf = parsed();
    let with = filter_step(&wf).get("with").expect("its inputs");
    assert_eq!(
        (
            with.get("token").and_then(Value::as_str),
            field(with, "base")
        ),
        (Some(""), "master"),
        "with a token the action compares with the PR's base, not with master"
    );
    let filters = filters(&wf);
    let used: BTreeSet<&str> = FILTERED_JOBS.iter().map(|(_, filter)| *filter).collect();
    assert!(filters.keys().eq(&used), "a filter that no job asks for");
    let outputs = job(&wf, "gate").and_then(|gate| gate.get("outputs"));
    for (id, filter) in FILTERED_JOBS {
        assert_eq!(
            field(outputs.expect("the gate's outputs"), filter),
            format!("${{{{ steps.changed.outputs.{filter} }}}}")
        );
        let j = job(&wf, id).expect("the job");
        assert_eq!(field(j, "if"), "needs.gate.outputs.run == 'true'", "{id}");
        assert_eq!(needs_of(j), ["gate"], "{id} is skipped with what it needs");
        let [nothing, all @ ..] = &steps(j)[..] else {
            panic!("{id} has steps")
        };
        let answer = format!("needs.gate.outputs.{filter}");
        assert_eq!(field(nothing, "if"), format!("{answer} == 'false'"));
        for step in all {
            let linux = field(step, "uses").starts_with("cachix/install-nix-action@");
            let linux = if linux {
                " && runner.os == 'Linux'"
            } else {
                ""
            };
            assert_eq!(field(step, "if"), format!("{answer} != 'false'{linux}"));
            assert!(step.get("continue-on-error").is_none(), "{id}");
        }
        assert!(j.get("continue-on-error").is_none(), "{id}");
    }
}

/// `Protocol frozen` compares with master, which the script does by itself: a
/// PR's own base would hide the layers of a stack below.
#[test]
fn protocol_frozen_runs_the_comparison_and_its_tests() {
    let wf = parsed();
    let all = steps(job(&wf, "protocol_frozen").expect("protocol_frozen"));
    let runs = all.iter().map(|s| field(s, "run"));
    let scripts: Vec<&str> = runs.filter(|run| run.starts_with("scripts/")).collect();
    let expected = [
        "scripts/protocol-frozen.sh",
        "scripts/protocol-frozen.test.sh",
    ];
    assert_eq!(scripts, expected);
}

/// The step publishes to, or authenticates against, the artifacts repo.
fn touches_the_release(step: &Value) -> bool {
    let run = field(step, "run");
    let token = step
        .get("env")
        .and_then(Value::as_mapping)
        .is_some_and(|env| {
            env.values()
                .filter_map(Value::as_str)
                .any(|v| v.contains("HEPH_ARTIFACTS_PAT"))
        });
    run.contains("gh release") || field(step, "uses").contains("action-gh-release") || token
}

/// Every job but `release` that touches the artifacts repo.
fn publishing_jobs(wf: &Value) -> Vec<String> {
    job_ids(wf)
        .into_iter()
        .filter(|id| id != "release")
        .filter(|id| job(wf, id).is_some_and(|j| steps(j).into_iter().any(touches_the_release)))
        .collect()
}

/// Publishing waits only on building: no job that uploads to the pre-release
/// reaches a test, lint or bin-e2e job through `needs:`. Otherwise one flaky
/// test holds back the artifacts of every platform.
#[test]
fn publishing_does_not_wait_on_tests() {
    let wf = parsed();
    let mut publishers = publishing_jobs(&wf);
    publishers.sort();
    assert_eq!(
        publishers,
        ["build", "manifests", "prerelease_create"],
        "the jobs that publish to the pre-release changed; check the new one \
         against this test's rule before adding it here"
    );
    for id in &publishers {
        let waits_on: Vec<String> = needs_closure(&wf, id)
            .into_iter()
            .filter(|dep| CHECK_JOBS.contains(&dep.as_str()))
            .collect();
        assert!(
            waits_on.is_empty(),
            "`{id}` publishes to the pre-release but waits for {waits_on:?}, so \
             a red or slow check holds the artifacts back"
        );
    }
}

/// Only `release` makes a release mainline, and it waits for everything.
#[test]
fn only_release_promotes_to_mainline() {
    let wf = parsed();
    for id in job_ids(&wf).into_iter().filter(|id| id != "release") {
        let Some(j) = job(&wf, &id) else { continue };
        for step in steps(j) {
            let with = step.get("with");
            let promotes_with_action = with.is_some_and(|w| {
                w.get("prerelease").and_then(Value::as_bool) == Some(false)
                    || w.get("make_latest").is_some()
            });
            let promotes_with_cli = field(step, "run")
                .split_whitespace()
                .any(|w| w == "--latest" || w == "--latest=true" || w == "--prerelease=false");
            assert!(
                !promotes_with_action && !promotes_with_cli,
                "`{id}` promotes a release to mainline; only `release` may"
            );
        }
    }

    let release = job(&wf, "release").expect("a `release` job");
    assert!(
        field(release, "if").contains("refs/heads/master"),
        "release runs on master only"
    );
    let promotes = steps(release).into_iter().any(|s| {
        s.get("with").is_some_and(|w| {
            w.get("prerelease").and_then(Value::as_bool) == Some(false)
                && w.get("make_latest").and_then(Value::as_bool) == Some(true)
        })
    });
    assert!(
        promotes,
        "release promotes (prerelease: false, make_latest: true)"
    );
    let needs = needs_of(release);
    for required in [
        "manifests",
        "lint",
        "test",
        "go_e2e",
        "go_e2e_count",
        "bin_e2e",
        "c_layer",
        "c_layer_miri",
        "protocol_frozen",
    ] {
        assert!(
            needs.iter().any(|n| n == required),
            "release does not wait for `{required}`, so mainline can move past \
             a red check. needs: {needs:?}"
        );
    }
}

/// The workflow-level `CDYLIB_PLUGINS`: every plugin library `build` compiles.
fn cdylib_plugins(wf: &Value) -> Vec<&str> {
    env_of(wf, "CDYLIB_PLUGINS")
        .expect("heph.yml sets CDYLIB_PLUGINS at the workflow level")
        .split_whitespace()
        .collect()
}

/// A folder that can hold a plugin: `crates/plugin-<name>-cdylib` or
/// `plugins/<name>`.
#[derive(Debug)]
struct PluginFolder {
    /// Below the repo's root.
    dir: String,
    name: String,
    library: bool,
    /// Its `plugin.json`: `manifests` packs every folder that has one.
    manifest: Option<serde_json::Value>,
}

fn plugin_folders() -> Vec<PluginFolder> {
    let root = Path::new(env!("CARGO_MANIFEST_DIR"));
    let mut found = Vec::new();
    for (parent, library) in [("crates", true), ("plugins", false)] {
        for entry in std::fs::read_dir(root.join(parent)).expect("read the plugins' parent") {
            let entry = entry.expect("an entry of the plugins' parent");
            let folder = entry.file_name().into_string().expect("utf-8");
            let name = if library {
                folder
                    .strip_prefix("plugin-")
                    .and_then(|p| p.strip_suffix("-cdylib"))
            } else {
                Some(folder.as_str())
            };
            let Some(name) = name.filter(|_| entry.path().is_dir()) else {
                continue;
            };
            let manifest = std::fs::read(entry.path().join("plugin.json")).ok();
            found.push(PluginFolder {
                dir: format!("{parent}/{folder}"),
                name: name.to_owned(),
                library,
                manifest: manifest.map(|m| serde_json::from_slice(&m).expect("JSON")),
            });
        }
    }
    found
}

/// Every plugin folder has a `plugin.json`, or it is tested and never ships.
/// The manifest has the folder's name, and no two have the same: the release's
/// file names are made from it.
#[test]
fn every_plugin_folder_has_a_manifest_of_its_name() {
    let mut dirs: BTreeMap<String, String> = BTreeMap::new();
    for plugin in plugin_folders() {
        let PluginFolder { dir, name, .. } = plugin;
        // Test fixtures. `test-fixture` is never built for release at all.
        if name == "entrypoint-test" || name == "test-fixture" {
            assert!(plugin.manifest.is_none(), "{dir} would be released");
            continue;
        }
        let manifest = plugin.manifest;
        let manifest = manifest.unwrap_or_else(|| panic!("{dir} has no plugin.json"));
        assert_eq!(manifest["name"], *name, "{dir}/plugin.json");
        if let Some(other) = dirs.insert(name, dir.clone()) {
            panic!("{dir} and {other} are plugins of one name");
        }
    }
}

/// `CDYLIB_PLUGINS` is every plugin library with a manifest, and each manifest
/// has a variant for every platform of `build`, under the name `build` gives
/// the library. A platform left out is a plugin that cannot load there.
#[test]
fn cdylib_plugins_match_the_libraries_manifests() {
    let wf = parsed();
    let platforms = coords(job(&wf, "build").expect("a `build` job"));
    assert!(!platforms.is_empty(), "`build` has a matrix");
    let mut with_manifest = Vec::new();
    for plugin in plugin_folders().into_iter().filter(|p| p.library) {
        let PluginFolder { dir, name, .. } = plugin;
        let Some(manifest) = plugin.manifest else {
            continue;
        };
        let mut built: Vec<String> = platforms
            .iter()
            .map(|platform| {
                let darwin = platform.starts_with("darwin/");
                let ext = if darwin { "dylib" } else { "so" };
                let library = platform.replace('/', "_");
                format!("{platform} plugin-{name}_{library}.{ext}")
            })
            .collect();
        let variants = manifest["assets"]["lib"].as_array();
        let mut declared: Vec<String> = variants
            .unwrap_or_else(|| panic!("{dir}/plugin.json has no variants of `lib`"))
            .iter()
            .map(|v| {
                let of = |key: &str| v[key].as_str().unwrap_or_default().to_owned();
                format!("{}/{} {}", of("os"), of("arch"), of("local"))
            })
            .collect();
        built.sort();
        declared.sort();
        assert_eq!(declared, built, "{dir}/plugin.json and the `build` matrix");
        with_manifest.push(name);
    }
    let mut listed = cdylib_plugins(&wf);
    listed.sort_unstable();
    with_manifest.sort();
    assert_eq!(
        listed, with_manifest,
        "CDYLIB_PLUGINS in heph.yml does not match the crates/plugin-*-cdylib with a plugin.json"
    );
}

/// The names in `devenv.nix`'s `plugins = [ … ];` list, one quoted name per
/// line, comment lines skipped.
fn devenv_plugins(devenv: &str) -> Vec<&str> {
    let (_, after) = devenv
        .split_once("\n  plugins = [")
        .expect("devenv.nix defines a `plugins = [ … ];` list");
    let (list, _) = after
        .split_once("];")
        .expect("devenv.nix's `plugins` list is closed");
    list.lines()
        .map(str::trim)
        .filter(|line| !line.is_empty() && !line.starts_with('#'))
        .map(|line| line.trim_matches('"'))
        .collect()
}

/// `devenv.nix`'s `plugins` and heph.yml's `CDYLIB_PLUGINS` are the same list,
/// in the same order, and the workflow value is exactly the names joined by
/// single spaces, because its steps split it into words. The two files cannot
/// share one list. A plugin added to only one of them either ships without a
/// local install script and e2e staging, or is staged locally and never
/// released.
#[test]
fn cdylib_plugins_match_devenv() {
    let devenv = std::fs::read_to_string(Path::new(env!("CARGO_MANIFEST_DIR")).join("devenv.nix"))
        .expect("read devenv.nix");
    let local = devenv_plugins(&devenv);
    let wf = parsed();
    let released =
        env_of(&wf, "CDYLIB_PLUGINS").expect("heph.yml sets CDYLIB_PLUGINS at the workflow level");
    assert_eq!(
        released,
        local.join(" "),
        "`CDYLIB_PLUGINS` in .github/workflows/heph.yml and `plugins` in \
         devenv.nix list different plugins (or a different order). A new plugin \
         goes in both, in the same order."
    );
}

/// Every asset family of a release has an upload step: the CLI in both flavours,
/// heph-bench, and all files of the packed plugins
/// (`every_plugin_is_packed_for_the_release`), the go plugin's heph-govet among
/// them.
#[test]
fn every_release_asset_has_an_uploader() {
    let wf = parsed();
    let uploads: Vec<&str> = job_ids(&wf)
        .into_iter()
        .filter_map(|id| job(&wf, &id))
        .flat_map(steps)
        .map(|s| field(s, "run"))
        // The script has to run through `bash`: `build` gets the repo from an
        // artifact, which does not keep the executable bit.
        .filter(|run| run.contains("bash scripts/release-upload.sh"))
        .collect();
    let all = uploads.join("\n");
    let missing: Vec<&str> = [
        "\"heph_${OS}_${ARCH}\"",
        "\"heph_debug_${OS}_${ARCH}\"",
        "\"heph-bench_${OS}_${ARCH}\"",
        "dist/plugins/*",
    ]
    .into_iter()
    .filter(|f| !all.contains(f))
    .collect();
    assert!(
        missing.is_empty(),
        "no `scripts/release-upload.sh` publishes {missing:?}"
    );
}

/// Runs `scripts/release-upload.sh` with a `gh` that answers `notes` as the
/// release's text (or fails to). Returns whether it passed, what it printed,
/// and each call of `gh` that changes the release.
fn upload(notes: Option<&str>, args: &[&str]) -> (bool, String, Vec<String>) {
    use std::os::unix::fs::PermissionsExt;

    let tmp = tempfile::tempdir().expect("tempdir");
    let gh = tmp.path().join("gh");
    std::fs::write(
        &gh,
        r#"#!/bin/sh
if [ "$1 $2" = "release view" ]; then
  [ "$3 $4 $5" = "v1.2.3 -R some/repo" ] && [ -n "${NOTES+set}" ] || exit 1
  printf '%s\n' "$NOTES"
else
  printf '%s\0' "$*" >>"$CALLS"
fi
"#,
    )
    .expect("the stand-in for gh");
    std::fs::set_permissions(&gh, std::fs::Permissions::from_mode(0o755)).expect("chmod");
    let calls = tmp.path().join("calls");
    let path = std::env::var("PATH").expect("PATH");

    let mut script = std::process::Command::new("bash");
    script
        .arg(Path::new(env!("CARGO_MANIFEST_DIR")).join("scripts/release-upload.sh"))
        .args(args)
        .env("PATH", format!("{}:{path}", tmp.path().display()))
        .env("CALLS", &calls)
        .env("VERSION", "v1.2.3")
        .env("REPO", "some/repo")
        .env_remove("NOTES");
    if let Some(notes) = notes {
        script.env("NOTES", notes);
    }
    let out = script.output().expect("running the script with bash");
    let log = String::from_utf8([out.stdout, out.stderr].concat()).expect("utf-8");
    let calls = std::fs::read_to_string(calls).unwrap_or_default();
    let calls = calls.split_terminator('\0').map(str::to_owned).collect();
    (out.status.success(), log, calls)
}

/// The text that `prerelease_create` gives a new release.
fn partial_notes() -> String {
    let wf = parsed();
    let create = job(&wf, "prerelease_create").expect("a `prerelease_create` job");
    let run = field(
        step_running(create, "gh release create").expect("a step that creates"),
        "run",
    );
    let (_, notes) = run.split_once("--notes \"$(printf '").expect("its text");
    let (notes, _) = notes.split_once('\'').expect("the text's end");
    notes.replace("\\n", "\n")
}

/// A run that failed halfway can be re-run: its files are uploaded again, and
/// the last upload marks the release as complete.
#[test]
fn a_partial_release_is_uploaded_to_again() {
    let partial = partial_notes();
    let (passed, log, calls) = upload(Some(&partial), &["heph", "heph.zst"]);
    assert!(passed, "{log}");
    let first = "release upload v1.2.3 -R some/repo --clobber heph heph.zst";
    assert_eq!(calls, [first]);

    let (passed, log, calls) = upload(Some(&partial), &["--complete", "plugin-a.json"]);
    assert!(passed, "{log}");
    let [last, mark] = calls.as_slice() else {
        panic!("{calls:?}")
    };
    assert_eq!(
        last,
        "release upload v1.2.3 -R some/repo --clobber plugin-a.json"
    );
    assert!(
        mark.starts_with("release edit v1.2.3 -R some/repo --notes "),
        "{mark}"
    );

    // The script finds the mark that it wrote.
    let (_, notes) = mark.split_once("--notes ").expect("the new text");
    let (passed, _, calls) = upload(Some(notes), &["heph"]);
    assert!(passed && calls.is_empty(), "{calls:?}");
}

/// The files of a complete release are pinned by their hashes, in manifests and
/// in `plugins.lock`, and a build that is re-run has other bytes. GitHub returns
/// a release's text with `\r\n` if it was edited on the website.
#[test]
fn a_complete_release_is_never_changed() {
    for notes in [
        "Artifacts.\n\nStatus: complete.",
        "Artifacts.\r\n\r\nStatus: complete.\r\nA remark.\r\n",
    ] {
        for args in [&["heph"][..], &["--complete", "plugin-a.json"]] {
            let (passed, log, calls) = upload(Some(notes), args);
            assert!(passed, "a re-run stays green: {log}");
            assert!(calls.is_empty(), "{calls:?}");
            assert!(
                log.starts_with("::warning title=Nothing uploaded::"),
                "{log}"
            );
        }
    }
}

/// A release that cannot be read may be complete, so its files stay.
#[test]
fn nothing_is_uploaded_when_the_release_cannot_be_read() {
    let (passed, log, calls) = upload(None, &["heph"]);
    assert!(!passed && calls.is_empty(), "{log}{calls:?}");
}

/// Every upload goes through the script, so none can replace a published file.
#[test]
fn no_step_uploads_to_a_release_by_itself() {
    let wf = parsed();
    for id in job_ids(&wf) {
        let Some(j) = job(&wf, &id) else { continue };
        for step in steps(j) {
            let uploads = field(step, "run").contains("gh release upload")
                || step.get("with").is_some_and(|w| w.get("files").is_some())
                    && field(step, "uses").contains("action-gh-release");
            assert!(
                !uploads,
                "`{id}` uploads without `scripts/release-upload.sh`: {:?}",
                field(step, "name")
            );
        }
    }
}

/// One artifact per platform holds the library of every plugin, by pattern, and
/// `manifests` downloads those artifacts into the folder its step packs from.
#[test]
fn every_plugin_library_reaches_the_manifests_job() {
    let wf = parsed();
    let of_job = |id: &str, action: &str, name: &str, value: &str| -> Vec<Value> {
        steps(job(&wf, id).expect("the job"))
            .into_iter()
            .filter(|s| field(s, "uses").starts_with(action))
            .filter_map(|s| s.get("with").cloned())
            .filter(|w| field(w, name).starts_with(value))
            .collect()
    };
    let up = of_job("build", "actions/upload-artifact", "name", "plugins_${{");
    let [up] = up.as_slice() else {
        panic!("one step of `build` uploads the plugin libraries: {up:?}");
    };
    assert_eq!(
        field(up, "path"),
        "plugin-*_${{ matrix.os }}_${{ matrix.arch }}.*"
    );
    let down = of_job(
        "manifests",
        "actions/download-artifact",
        "pattern",
        "plugins_*",
    );
    let [down] = down.as_slice() else {
        panic!("one step of `manifests` downloads the plugin libraries: {down:?}");
    };
    assert_eq!(field(down, "path"), "libs");
    assert_eq!(
        down.get("merge-multiple").and_then(Value::as_bool),
        Some(true),
        "the libraries land flat"
    );
}

/// Runs the step of `manifests` that packs the plugins, in a tree with this
/// repo's plugin manifests, an empty file for each library of `build`, and a
/// heph whose `pack` fails for the plugin `fails` and otherwise writes the
/// manifest, its checksum and `<p>-dir` with what the plugin's folder holds.
/// Returns the tree, whether the step passed and its log.
fn pack_plugins(fails: &str) -> (tempfile::TempDir, bool, String) {
    use std::os::unix::fs::PermissionsExt;

    let wf = parsed();
    let manifests = job(&wf, "manifests").expect("a `manifests` job");
    let step = step_running(manifests, "tool plugin pack").expect("a step that packs");

    let tmp = tempfile::tempdir().expect("tempdir");
    let root = tmp.path();
    std::fs::create_dir(root.join("libs")).expect("libs");
    for plugin in plugin_folders() {
        let dir = root.join(&plugin.dir);
        std::fs::create_dir_all(&dir).expect("a plugin's folder");
        let Some(manifest) = plugin.manifest else {
            continue;
        };
        std::fs::write(dir.join("plugin.json"), manifest.to_string()).expect("plugin.json");
        for lib in manifest["assets"]["lib"].as_array().into_iter().flatten() {
            let lib = lib["local"].as_str().expect("a local library");
            std::fs::write(root.join("libs").join(lib), "").expect("a library");
        }
        // Downloaded beside the manifest, without the mode it was built with.
        for tool in manifest["assets"]["govet"].as_array().into_iter().flatten() {
            let tool = dir.join(tool["local"].as_str().expect("a local directory"));
            std::fs::create_dir(&tool).expect("heph-govet's folder");
            std::fs::write(tool.join("heph-govet"), "").expect("heph-govet");
        }
    }
    let heph = root.join("heph_linux_amd64");
    std::fs::write(
        &heph,
        r#"#!/bin/sh
[ "$1 $2 $3 $5 $7 $8" = "tool plugin pack --out --version v1.2.3" ] || exit 64
p=${4##*/}; p=${p#plugin-}; p=${p%-cdylib}
echo "packing $p"
if [ "$p" = "$FAILS" ]; then echo "$p is broken" >&2; exit 1; fi
mkdir -p "$6" && ls "$4" > "$6/$p-dir"
echo "manifest of $p" > "$6/plugin-$p.json" && echo sum > "$6/plugin-$p.json.sha256"
"#,
    )
    .expect("the stand-in for heph");
    std::fs::set_permissions(&heph, std::fs::Permissions::from_mode(0o644)).expect("chmod");

    let out = std::process::Command::new("bash")
        .args(["--noprofile", "--norc", "-e", "-c", field(step, "run")])
        .current_dir(root)
        .env("RUNNER_TEMP", root)
        .env("VERSION", "v1.2.3")
        .env("FAILS", fails)
        .output()
        .expect("running the step with bash");
    let log = [out.stdout, out.stderr].concat();
    let log = String::from_utf8(log).expect("utf-8");
    (tmp, out.status.success(), log)
}

/// `manifests` packs every folder with a `plugin.json`, each library beside its
/// manifest, and leaves all of it under `dist/plugins`, which is what it
/// publishes. The manifests have the names `install-release-plugins` looks for.
#[test]
fn every_plugin_is_packed_for_the_release() {
    let (tmp, passed, log) = pack_plugins("none");
    assert!(passed, "{log}");
    let packed = tmp.path().join("dist/plugins");
    let mut expected = BTreeSet::new();
    for plugin in plugin_folders() {
        let Some(manifest) = plugin.manifest else {
            continue;
        };
        let name = plugin.name;
        expected.extend([
            format!("{name}-dir"),
            format!("plugin-{name}.json"),
            format!("plugin-{name}.json.sha256"),
        ]);
        assert!(log.contains(&format!("manifest of {name}\n")), "{log}");
        let beside = std::fs::read_to_string(packed.join(format!("{name}-dir")));
        let beside = beside.unwrap_or_else(|e| panic!("{name} is not packed: {e}\n{log}"));
        for lib in manifest["assets"]["lib"].as_array().into_iter().flatten() {
            let lib = lib["local"].as_str().expect("a local library");
            assert!(beside.lines().any(|l| l == lib), "no {lib} in:\n{beside}");
        }
        for tool in manifest["assets"]["govet"].as_array().into_iter().flatten() {
            use std::os::unix::fs::PermissionsExt;
            let tool = tool["local"].as_str().expect("a local directory");
            let tool = tmp.path().join(&plugin.dir).join(tool).join("heph-govet");
            let mode = std::fs::metadata(&tool).expect("stat").permissions().mode();
            assert_eq!(mode & 0o111, 0o111, "{} can run", tool.display());
        }
    }
    let written: BTreeSet<String> = std::fs::read_dir(&packed)
        .expect("dist/plugins")
        .map(|e| e.expect("a file").file_name().into_string().expect("utf-8"))
        .collect();
    assert_eq!(written, expected);
}

/// A plugin that cannot be packed fails the step, which names it right after
/// what `pack` said about it.
#[test]
fn a_plugin_that_cannot_be_packed_fails_the_release() {
    let (_tmp, passed, log) = pack_plugins("jq");
    assert!(!passed, "{log}");
    assert!(
        log.contains(
            "packing jq\njq is broken\n\
             ::error title=Pack the plugins::plugins/jq cannot be packed\n"
        ),
        "{log}"
    );
    assert_eq!(log.matches("::error").count(), 1, "{log}");
}

/// The go plugin's asset `govet` has a directory for each platform, which the
/// `govet` job packages and `manifests` downloads beside the plugin's manifest.
/// The build of the plugins doesn't wait for it.
#[test]
fn heph_govet_reaches_the_go_plugins_package() {
    let wf = parsed();
    let manifest = std::fs::read_to_string("crates/plugin-go-cdylib/plugin.json");
    let manifest: Value = serde_yaml::from_str(&manifest.expect("read")).expect("a manifest");
    let variants = manifest["assets"]["govet"].as_sequence();
    let listed: BTreeSet<String> = variants
        .expect("the asset `govet`")
        .iter()
        .map(|v| {
            let (os, arch) = (field(v, "os"), field(v, "arch"));
            assert_eq!(field(v, "local"), format!("govet_{os}_{arch}"));
            format!("tools/heph-govet/package.sh dist {os} {arch}")
        })
        .collect();

    let govet = steps(job(&wf, "govet").expect("a `govet` job"));
    let packaged: BTreeSet<String> = govet
        .iter()
        .map(|s| field(s, "run"))
        .filter(|run| run.contains("package.sh"))
        .map(str::to_owned)
        .collect();
    assert_eq!(packaged, listed);
    let artifact = |id: &str, action: &str| -> String {
        steps(job(&wf, id).expect("the job"))
            .into_iter()
            .filter(|s| field(s, "uses").starts_with(action))
            .filter_map(|s| s.get("with"))
            .find(|w| field(w, "name") == "heph-govet")
            .map(|w| field(w, "path").to_owned())
            .unwrap_or_else(|| panic!("no {action} of heph-govet in {id}"))
    };
    assert_eq!(artifact("govet", "actions/upload-artifact@"), "dist");
    assert_eq!(
        artifact("manifests", "actions/download-artifact@"),
        "crates/plugin-go-cdylib"
    );
    let waits = |id: &str| -> bool {
        let needs = job(&wf, id).and_then(|j| j.get("needs")?.as_sequence());
        needs.is_some_and(|needs| needs.iter().any(|n| n.as_str() == Some("govet")))
    };
    assert!(waits("manifests"));
    assert!(!waits("build"));
}

/// Linking golangci-lint makes heph-govet GPL-3.0-only: its license, the notices
/// of the modules it links and its source are in the directory with the binary.
/// All of them key every lint target, so `package.sh` gives the same bytes at
/// another commit of the same tree. `go` is a stand-in here.
#[test]
fn heph_govet_ships_its_license_notices_and_source() {
    use std::os::unix::fs::PermissionsExt;

    let tmp = tempfile::tempdir().expect("tempdir");
    let root = tmp.path();
    let tool = root.join("repo/tools/heph-govet");
    std::fs::create_dir_all(&tool).expect("mkdir");
    let ours = Path::new(env!("CARGO_MANIFEST_DIR")).join("tools/heph-govet");
    for file in ["package.sh", "LICENSE", "THIRD_PARTY_NOTICES", "main.go"] {
        std::fs::copy(ours.join(file), tool.join(file)).expect("copy");
    }
    let bin = root.join("bin");
    std::fs::create_dir(&bin).expect("mkdir");
    let go = "#!/bin/sh\nwhile [ \"$1\" != -o ]; do shift; done\n\
              echo \"$GOOS $GOARCH $CGO_ENABLED\" > \"$2\"; chmod +x \"$2\"\n";
    std::fs::write(bin.join("go"), go).expect("the stand-in for go");
    std::fs::set_permissions(bin.join("go"), std::fs::Permissions::from_mode(0o755))
        .expect("chmod");
    let path = std::env::join_paths(std::iter::once(bin).chain(std::env::split_paths(
        &std::env::var_os("PATH").expect("PATH"),
    )))
    .expect("PATH");
    let run = |program: &str, args: &[&str]| {
        let out = std::process::Command::new(program)
            .args(args)
            .current_dir(root.join("repo"))
            .env("PATH", &path)
            .env("GIT_CONFIG_GLOBAL", "/dev/null")
            .output()
            .expect("run");
        let log = String::from_utf8_lossy(&out.stderr);
        assert!(out.status.success(), "{program} {args:?}: {log}");
    };
    let commit = |message: &str| {
        let who = ["-c", "user.name=t", "-c", "user.email=t@example.com"];
        let what = ["commit", "-q", "--allow-empty", "-m", message];
        run("git", &[&who[..], &what[..]].concat());
    };
    run("git", &["init", "-q"]);
    run("git", &["add", "."]);
    commit("one");
    let package = |out: &str| -> BTreeMap<String, Vec<u8>> {
        // Through bash: CI's test jobs unpack the tree from an artifact, which has no execute bits.
        let script = "tools/heph-govet/package.sh";
        run("bash", &[script, out, "linux", "arm64"]);
        let dir = root.join("repo").join(out).join("govet_linux_arm64");
        std::fs::read_dir(dir)
            .expect("the directory")
            .map(|e| e.expect("a file"))
            .map(|e| {
                let name = e.file_name().into_string().expect("utf-8");
                (name, std::fs::read(e.path()).expect("read"))
            })
            .collect()
    };
    let first = package("a");
    assert_eq!(
        first.keys().map(String::as_str).collect::<Vec<_>>(),
        [
            "LICENSE",
            "THIRD_PARTY_NOTICES",
            "heph-govet",
            "source.tar.gz"
        ]
    );
    assert_eq!(first["heph-govet"], b"linux arm64 0\n");
    let source = std::process::Command::new("tar")
        .args(["-tzf", "repo/a/govet_linux_arm64/source.tar.gz"])
        .current_dir(root)
        .output()
        .expect("tar");
    let source = String::from_utf8(source.stdout).expect("utf-8");
    assert_eq!(
        source.lines().collect::<Vec<_>>(),
        [
            "heph-govet/",
            "heph-govet/LICENSE",
            "heph-govet/THIRD_PARTY_NOTICES",
            "heph-govet/main.go",
            "heph-govet/package.sh"
        ]
    );
    commit("two");
    assert!(first == package("b"), "the bytes moved with the commit");
}

/// A heph-govet test that calls `skipUnderRace` never runs in the race step,
/// so CI runs it only if the `Test parity` step's `-run` names it.
#[test]
fn heph_govet_race_skipped_tests_run_in_the_parity_step() {
    let wf = parsed();
    let govet = job(&wf, "govet").expect("a `govet` job");
    let run = steps(govet)
        .into_iter()
        .find(|s| field(s, "name") == "Test parity")
        .map(|s| field(s, "run"))
        .expect("the govet job has a `Test parity` step");
    let pattern = run
        .split_once("-run '")
        .and_then(|(_, rest)| rest.split_once('\''))
        .map(|(pattern, _)| pattern)
        .expect("`Test parity` passes a quoted `-run` pattern");
    let named: BTreeSet<&str> = pattern
        .strip_prefix("^(")
        .and_then(|p| p.strip_suffix(")$"))
        .expect("the `-run` pattern is an anchored `^(A|B)$` alternation")
        .split('|')
        .collect();

    let dir = Path::new(env!("CARGO_MANIFEST_DIR")).join("tools/heph-govet");
    let mut skipped = BTreeSet::new();
    for entry in std::fs::read_dir(&dir).expect("read tools/heph-govet") {
        let path = entry.expect("a tools/heph-govet entry").path();
        if !path.to_string_lossy().ends_with("_test.go") {
            continue;
        }
        let text = std::fs::read_to_string(&path).expect("read a heph-govet test file");
        let mut current: Option<&str> = None;
        for line in text.lines() {
            if let Some(rest) = line.strip_prefix("func ") {
                current = rest
                    .split_once("(t *testing.T)")
                    .map(|(name, _)| name)
                    .filter(|name| name.starts_with("Test"));
            } else if line.trim() == "skipUnderRace(t)"
                && let Some(name) = current
            {
                skipped.insert(name.to_string());
            }
        }
    }
    assert!(
        !skipped.is_empty(),
        "found no heph-govet test calling skipUnderRace(t); has the helper been renamed?"
    );
    let missing: Vec<&String> = skipped
        .iter()
        .filter(|name| !named.contains(name.as_str()))
        .collect();
    assert!(
        missing.is_empty(),
        "{missing:?} skip under -race but the `Test parity` step's -run does not name them, \
         so CI never runs them"
    );
}

/// Nothing at release compares a manifest with its library: a test of the
/// plugin's crate does, so every released plugin has to have that test. One
/// without would ship components that no heph sees, or that every heph refuses.
#[test]
fn every_plugin_crate_tests_what_it_declares() {
    let wf = parsed();
    let crates = Path::new(env!("CARGO_MANIFEST_DIR")).join("crates");
    let without: Vec<&str> = cdylib_plugins(&wf)
        .into_iter()
        .filter(|p| {
            let lib = crates.join(format!("plugin-{p}-cdylib/src/lib.rs"));
            let lib = std::fs::read_to_string(lib).expect("read the plugin's lib.rs");
            let mut lines = lib.lines().map(str::trim);
            !lines.any(|line| line.starts_with("plugin_testkit::release_manifest::<"))
        })
        .collect();
    assert!(
        without.is_empty(),
        "no test of {without:?} calls `plugin_testkit::release_manifest`, so nothing holds its \
         plugin.json true"
    );
}

/// Without the upload secret (a fork PR) publishing is skipped, not failed:
/// `prerelease_create` reports `publish=false`, and every upload step is
/// conditional on it. The token is only in step-level env, never in the env of
/// a job or of the workflow.
#[test]
fn publishing_is_skipped_not_failed_without_the_secret() {
    let wf = parsed();
    let create = job(&wf, "prerelease_create").expect("a `prerelease_create` job");
    let step = step_running(create, "publish=").expect("prerelease_create sets `publish`");
    assert_eq!(
        env_of(step, "GH_TOKEN"),
        Some("${{ secrets.HEPH_ARTIFACTS_PAT }}")
    );
    let run = field(step, "run");
    let (absent, present) = run
        .split_once("publish=false")
        .expect("prerelease_create can report publish=false");
    assert!(
        absent.contains("[ -z \"$GH_TOKEN\" ]") && present.contains("exit 0"),
        "publish=false is decided by the token being empty, and exits cleanly"
    );

    assert!(
        env_of(&wf, "GH_TOKEN").is_none(),
        "no workflow-level release token"
    );
    for id in job_ids(&wf) {
        let Some(j) = job(&wf, &id) else { continue };
        let job_env = j
            .get("env")
            .map(|e| serde_yaml::to_string(e).unwrap_or_default())
            .unwrap_or_default();
        assert!(
            !job_env.contains("HEPH_ARTIFACTS_PAT"),
            "`{id}` puts HEPH_ARTIFACTS_PAT in job-level env; it belongs in the \
             upload step's env only"
        );
        if id == "prerelease_create" || id == "release" {
            continue;
        }
        for s in steps(j).into_iter().filter(|s| touches_the_release(s)) {
            assert!(
                field(s, "if").contains("needs.prerelease_create.outputs.publish == 'true'"),
                "`{id}` has an upload step that does not skip without the secret: {:?}",
                field(s, "name")
            );
            assert!(
                needs_of(j).iter().any(|n| n == "prerelease_create"),
                "`{id}` reads needs.prerelease_create but does not need it"
            );
        }
    }
}

/// A run uses exactly three macOS jobs: Build, Test and Binary E2E. macOS
/// runners are scarce, so what can run on Linux does: Lint checks darwin from
/// there. `perfbench` is excluded: it runs only on master pushes or with
/// `ci/perf-test`.
///
/// `c_layer` is a fourth, in the runs that touch the plugin interface's C layer
/// and in no other: Apple's C library and sanitizers exist nowhere else.
#[test]
fn a_run_uses_three_macos_jobs() {
    let wf = parsed();
    // `macos-latest`, or `needs.gate.outputs.macos_runner_<job>`. By runner,
    // not by `os: darwin`: a leg can check darwin from Linux.
    let is_mac = |v: &Value| field(v, "runs-on").contains("macos");
    let mut mac_jobs = Vec::new();
    for id in job_ids(&wf).into_iter().filter(|id| id != "perfbench") {
        let Some(j) = job(&wf, &id) else { continue };
        let entries = j
            .get("strategy")
            .and_then(|s| s.get("matrix"))
            .and_then(|m| m.get("include"))
            .and_then(Value::as_sequence);
        match entries {
            Some(entries) => {
                mac_jobs.extend(entries.iter().filter(|e| is_mac(e)).map(|_| id.clone()))
            }
            None if is_mac(j) => mac_jobs.push(id.clone()),
            None => {}
        }
    }
    mac_jobs.sort();
    assert_eq!(
        mac_jobs,
        ["bin_e2e", "build", "c_layer", "test"],
        "the jobs that take a macOS runner; run a new one on Linux if it can"
    );
}

/// What `gen` writes, the plugin protocol's code, is in no commit. So a job
/// that builds either runs `gen` itself or takes the tree of the job that did.
#[test]
fn every_job_that_builds_has_what_gen_writes() {
    let takes_repo = |step: &Value| {
        field(step, "uses").starts_with("actions/download-artifact@")
            && step.get("with").is_some_and(|w| field(w, "name") == "repo")
    };
    let mut runs_gen = Vec::new();
    let mut takes = Vec::new();
    let dir = Path::new(env!("CARGO_MANIFEST_DIR")).join(".github/workflows");
    for entry in std::fs::read_dir(dir).expect("list the workflows") {
        let path = entry.expect("an entry").path();
        if path.extension().is_none_or(|e| e != "yml") {
            continue;
        }
        let text = std::fs::read_to_string(&path).expect("read a workflow");
        let wf: Value = serde_yaml::from_str(&text).expect("a workflow is YAML");
        for id in job_ids(&wf) {
            let all = steps(job(&wf, &id).expect("the job"));
            let builds = |s: &&Value| {
                field(s, "shell").contains("devenv shell") || field(s, "run").contains("cargo ")
            };
            let Some(first) = all.iter().position(builds) else {
                continue;
            };
            if field(all[first], "run").trim() == "gen" {
                runs_gen.push(id);
            } else {
                assert!(
                    all[..first].iter().any(|s| takes_repo(s)),
                    "{}: `{id}` builds without what `gen` writes",
                    path.display()
                );
                takes.push(id);
            }
        }
    }
    runs_gen.sort_unstable();
    assert_eq!(runs_gen, ["c_layer_miri", "gen", "protocol_frozen"]);
    for id in ["build", "lint", "test", "bin_e2e"] {
        assert!(takes.iter().any(|t| t == id), "`{id}` was looked at");
    }

    let wf = parsed();
    let all = steps(job(&wf, "gen").expect("a `gen` job"));
    let gen_step = all.iter().position(|s| field(s, "run").trim() == "gen");
    let upload = all.iter().position(|s| field(s, "id") == "upload_repo");
    assert!(gen_step.expect("`gen`") < upload.expect("the upload"));
    // `gen` compiles its generator in the tree that is uploaded.
    let paths = all[upload.expect("the upload")].get("with");
    let paths = field(paths.expect("its inputs"), "path");
    assert_eq!(
        paths.lines().collect::<Vec<_>>(),
        [".", "!.devenv/", "!target/"]
    );
}

/// heph-bench is skipped on PRs without `ci/perf-test`, but every push builds
/// it: perf baselines (N-1) are downloaded from master's releases, so a master
/// build without it would leave the next PR's perf run with nothing to compare.
#[test]
fn master_always_builds_heph_bench() {
    let wf = parsed();
    let build = job(&wf, "build").expect("a `build` job");
    let expr = env_of(build, "BUILD_BENCH").expect("build sets BUILD_BENCH");
    let inner = expr
        .trim()
        .strip_prefix("${{")
        .and_then(|e| e.strip_suffix("}}"))
        .expect("BUILD_BENCH is an expression")
        .trim();
    assert!(
        !inner.contains("&&"),
        "BUILD_BENCH must be a plain disjunction, so its push arm cannot be \
         narrowed: {inner}"
    );
    let arms: Vec<&str> = inner.split("||").map(str::trim).collect();
    assert!(
        arms.contains(&"github.event_name != 'pull_request'"),
        "BUILD_BENCH is not true for every push: {inner}"
    );
    assert!(
        arms.iter().any(|a| a.contains("'ci/perf-test'")),
        "BUILD_BENCH must be true for a PR labelled ci/perf-test, which runs \
         perfbench against this build: {inner}"
    );

    let build_step = step_running(build, "TARGETS=").expect("build composes TARGETS");
    let run = field(build_step, "run");
    let adds_bench = run
        .split_once("if [ \"$BUILD_BENCH\" = \"true\" ]; then")
        .and_then(|(_, rest)| rest.split_once("fi"))
        .is_some_and(|(then, _)| then.trim() == "TARGETS=\"$TARGETS --bin heph-bench -p bench\"");
    assert!(
        adds_bench,
        "the Build step adds heph-bench to TARGETS when BUILD_BENCH is true"
    );
    let perf = job(&wf, "perfbench").expect("a `perfbench` job");
    assert!(
        field(perf, "if").contains("'ci/perf-test'"),
        "perfbench and BUILD_BENCH key on the same label"
    );
}

fn workflow_script(name: &str) -> std::path::PathBuf {
    Path::new(env!("CARGO_MANIFEST_DIR"))
        .join(".github/workflows")
        .join(name)
}

/// `content-mtimes.sh` gives the same content the same mtimes whatever they
/// were, and a changed file moves its own and every directory's above it.
#[test]
fn content_mtimes_follow_content_alone() {
    let repo = tempfile::tempdir().expect("tempdir");
    let root = repo.path();
    let run = |program: &str, args: &[&str]| {
        let out = std::process::Command::new(program)
            .args(args)
            .current_dir(root)
            .output()
            .expect("spawn");
        assert!(
            out.status.success(),
            "{program} {args:?}: {}",
            String::from_utf8_lossy(&out.stderr)
        );
    };
    let commit = || {
        run("git", &["add", "-A"]);
        run(
            "git",
            &[
                "-c",
                "user.name=t",
                "-c",
                "user.email=t@example.com",
                "-c",
                "commit.gpgsign=false",
                "commit",
                "-qm",
                "c",
            ],
        );
    };
    let script = workflow_script("content-mtimes.sh");
    let script = script.to_str().expect("utf-8 path");
    let paths = ["m", "m/a.txt", "m/sub", "m/sub/b.txt"];
    let stamp = || {
        // Through bash: a CI test job's tree comes from an artifact, which
        // does not keep the executable bit.
        run("bash", &[script, "m"]);
        paths.map(|p| {
            std::fs::metadata(root.join(p))
                .and_then(|m| m.modified())
                .expect("mtime")
        })
    };

    run("git", &["init", "-q"]);
    std::fs::create_dir_all(root.join("m/sub")).expect("mkdir");
    std::fs::write(root.join("m/a.txt"), "a").expect("write");
    std::fs::write(root.join("m/sub/b.txt"), "b").expect("write");
    commit();
    let first = stamp();

    for p in paths {
        run("touch", &[p]);
    }
    assert_eq!(stamp(), first, "the same content, stamped again");

    // The same size, which is all else `go test` looks at.
    std::fs::write(root.join("m/sub/b.txt"), "c").expect("write");
    commit();
    let changed = stamp();
    let moved: Vec<&str> = paths
        .iter()
        .zip(first.iter().zip(&changed))
        .filter(|(_, (a, b))| a != b)
        .map(|(p, _)| *p)
        .collect();
    assert_eq!(moved, ["m", "m/sub", "m/sub/b.txt"]);
}
