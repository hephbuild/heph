//! Guards on the CI gate — which pull requests get a build at all.
//!
//! `heph.yml` deliberately builds only the top of a stack: a PR on which another
//! open PR is stacked is skipped, the bottom included, and what it still has
//! running is cancelled. The top's tree contains every layer below it. Actions
//! concurrency is limited — one run is more jobs than the account can run at
//! once — so a stack costs one run per push instead of one per layer. The
//! `ci/force-ci` label builds a lower layer anyway.
//!
//! A skipped bottom targets master, and branch protection reads a skipped
//! required check as a pass. It is safe for one reason and one reason only:
//! every job the `master` ruleset requires is a matrix job, and a skipped
//! matrix job reports its *unexpanded* name. The required names are then
//! missing, which blocks the merge, until `stack-status.yml` posts the top's
//! results onto the layer (see `stack_status.rs`).
//!
//! Every assertion below protects a way that reasoning can be broken silently,
//! in the direction where nothing goes red:
//!
//!   - a new job added with no `needs:` builds on every stacked PR forever,
//!     and no check ever complains;
//!   - dropping `labeled` from the trigger list leaves `ci/force-ci` inert —
//!     the label is accepted, and simply never starts a run;
//!   - dropping `unlabeled` means taking the label off a lower layer no
//!     longer stops its build, which keeps a whole run in the queue for the
//!     account's limited concurrent jobs;
//!   - a gate script that decides wrongly — skips the top of a stack or a PR
//!     on its own, builds a lower layer — which `the_gate_script_decides_*`
//!     runs case by case rather than reading;
//!   - a required job that loses its matrix name makes a skipped bottom
//!     mergeable with nothing built;
//!   - dropping `edited` means stacking a PR on another by changing its base
//!     no longer cancels the run below, and GitHub's own retarget of a child
//!     at master, when its base merges, starts no run;
//!   - a `branches:` filter on `pull_request:` would skip stacked PRs at the
//!     *workflow* level, which publishes no checks at all rather than skipped
//!     ones. An empty check list reads like a pass and no label can override
//!     it. That has already shipped once (#240).
//!
//! What this cannot cover: which checks the ruleset requires. That lives in
//! repo settings, outside this tree. A check added there must come from a
//! matrix job, and its job belongs in `REQUIRED_JOBS`.
//!
//! Cheap on purpose: one file read and some string work, no build.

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
/// block list parses as empty, which reads as an orphan and fails
/// `every_job_is_behind_the_gate` — noisy, but closed. Leave it that way: the
/// alternative is a parser that can silently mis-attribute a dependency.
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
/// A content assertion must not be satisfiable by prose — least of all here,
/// where the surrounding comments spell out the very strings being asserted.
fn without_comments(text: &str) -> String {
    text.lines()
        .filter(|line| !line.trim_start().starts_with('#'))
        .collect::<Vec<_>>()
        .join("\n")
}

/// The `on:` block — everything from the top-level `on:` key to the next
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
/// This is the whole safety property, stated once. A job that is not
/// downstream of `gate` runs on every stacked PR — burning three platforms'
/// worth of runners on a tree nobody can merge — and there is no check
/// anywhere that turns red to say so. The failure mode of the *feature* is
/// silent excess, so the guard has to be structural rather than a spot check
/// on the jobs that happen to exist today.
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
/// `needs: gate` alone is worse than nothing: `gate` always succeeds, so a
/// root job that only depends on it runs unconditionally while *looking*
/// gated — and `every_job_is_behind_the_gate` above would still pass.
///
/// Scoped to jobs whose `needs` is *exactly* `[gate]`, which is what a root
/// job looks like. A job with `needs: [gate, x]` is exempt on purpose: `x` is
/// itself downstream of the gate, so the job is already gated transitively and
/// an `if:` would be redundant. The exemption is a consequence of the
/// reachability rule above, not a hole in it.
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

/// The gate decides on the PR's base and the `ci/force-ci` label — both.
///
/// Drop the base comparison and every PR builds; drop the label and the escape
/// hatch is gone, with nothing to signal it but a stacked PR that stays
/// stubbornly unbuilt.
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
         build a lower layer on demand."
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
/// `labeled`: without it, labelling a stacked PR does nothing at all — the
/// label sticks, no run is queued, and the only way to build the PR is to push
/// to it, which is precisely what someone reaching for the label is avoiding.
///
/// `edited`: without it, changing a PR's base to stack it on another runs no
/// gate, so the run below is never cancelled; and GitHub's automatic retarget
/// of a child PR onto master (when the base merges) queues nothing.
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
        "`on.pull_request.types` omits `edited`, so changing a PR's base \
         queues no run: stacking it cancels nothing below, and a retarget \
         onto master builds nothing. Found: {types}"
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
/// renders on the run page and nowhere else — it is not in
/// `gh run view --log`, not in `gh pr checks --json`. An agent staring at
/// eleven `skipping` rows and an exit code of 0 has no way to reach it, so the
/// gate carries the reason on two surfaces that do survive into `gh`: stdout,
/// and a `::notice` annotation in the check-run API. The annotation is the one
/// asserted here — stdout is a substring of it either way, and the annotation
/// is the surface reachable without resolving a run id.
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
/// It is `always()`, so it also runs when `gate` was cancelled (the PR
/// concurrency group cancels superseded runs constantly) or failed outright.
/// A cancelled gate has empty outputs, so a summary that branches on
/// `outputs.run` alone explains a broken workflow as "this PR is stacked" —
/// a confident wrong answer from the one job whose entire purpose is to
/// answer that question.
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
/// restricting it to master skips stacked PRs at the workflow level. That does
/// not produce skipped checks — it produces *no* checks, an empty list that
/// reads like a pass, that `ci/force-ci` cannot override, and that nothing in
/// the run explains. Fixed once already in #240; the gate is the supported way
/// to say the same thing.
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
/// publishes or measures artifacts downloads `heph*`. A fixture renamed
/// `heph-*`, or a download pattern widened past `heph`, would ship it silently
/// in every Pre-release.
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
            assert!(
                pattern.trim().trim_matches('"').starts_with("heph"),
                "{job} downloads `{}`, which is not limited to `heph*` and so \
                 can pick up the test-only cdylib",
                pattern.trim()
            );
        }
    }
}

/// `actions/runs?head_sha=` answers one page of 30 runs, newest first, and a
/// `master` commit keeps collecting runs that are no push (`Stack status` has
/// one per finished CI run). Filtering the page for the push run afterwards
/// loses it once 30 newer ones exist: Perf then fails for want of a baseline
/// that is published. The API has to do the filtering.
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
// The checks above predate these and read the text; everything below asks
// about transitive `needs:`, step conditions and step `env:`, which a line
// scanner gets wrong in the silent direction. So it parses the file with
// `serde_yaml` instead, and every helper returns `Option` so a test that
// cannot find what it looks for fails with its own message.

use serde_yaml::{Mapping, Value};
use std::collections::BTreeSet;

fn parsed() -> Value {
    serde_yaml::from_str(&workflow()).expect("heph.yml parses as YAML")
}

fn jobs_map(wf: &Value) -> Option<&Mapping> {
    wf.get("jobs").and_then(Value::as_mapping)
}

fn job<'a>(wf: &'a Value, id: &str) -> Option<&'a Value> {
    jobs_map(wf)?.get(id)
}

fn job_ids(wf: &Value) -> Vec<String> {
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
fn steps(job: &Value) -> Vec<&Value> {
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
fn field<'a>(v: &'a Value, key: &str) -> &'a str {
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

/// A `gh` serving PRs and runs from JSON files next to it, through the *real*
/// `jq` and the script's own `--jq` filter, on only the `--json` fields the
/// script asked for. So a filter that keeps the wrong PR or run, or reads a
/// field it never requested, fails a test here. Needs `jq` on `PATH`, as the
/// runners have.
const FAKE_GH: &str = r##"#!/usr/bin/env bash
set -euo pipefail
here=$(dirname "$0")
printf '%s\n' "$@" >> "$here/args"
[ ! -e "$here/fail" ] || exit 1
filter=. fields="" base="" head="" branch=""
args=("$@")
for ((i = 0; i < $#; i++)); do
  case "${args[i]}" in
  --jq) filter="${args[i + 1]}" ;;
  --json) fields="${args[i + 1]}" ;;
  --base) base="${args[i + 1]}" ;;
  --head) head="${args[i + 1]}" ;;
  branch=*) branch="${args[i]#branch=}" ;;
  esac
done
only='with_entries(select(.key as $k | $fields | split(",") | index($k)))'
case "$1 $2" in
"pr list")
  jq --arg fields "$fields" --arg base "$base" --arg head "$head" \
    "map(select(.state == \"OPEN\" and (\$base == \"\" or .baseRefName == \$base) and (\$head == \"\" or .headRefName == \$head)) | $only)" \
    "$here/prs.json" | jq -r "$filter"
  ;;
"pr view")
  jq --arg fields "$fields" --argjson n "$3" "map(select(.number == \$n))[0] | $only" \
    "$here/prs.json" | jq -r "$filter"
  ;;
"api --method")
  jq --arg branch "$branch" '{workflow_runs: map(select(.head_branch == $branch))}' \
    "$here/runs.json" | jq -r "$filter"
  ;;
"run cancel")
  echo "$3" >> "$here/cancelled"
  [ ! -e "$here/cancel_fails" ]
  ;;
*)
  echo "unexpected: gh $*" >&2
  exit 1
  ;;
esac
"##;

/// A directory holding [`FAKE_GH`] as `gh` and what it serves.
struct FakeGh(tempfile::TempDir);

impl FakeGh {
    fn new(prs: &[String], runs: &[String]) -> Self {
        use std::os::unix::fs::PermissionsExt;

        let fake = Self(tempfile::tempdir().expect("tempdir"));
        fake.write("prs.json", &format!("[{}]", prs.join(",")));
        fake.write("runs.json", &format!("[{}]", runs.join(",")));
        fake.write("gh", FAKE_GH);
        std::fs::set_permissions(fake.path("gh"), std::fs::Permissions::from_mode(0o755))
            .expect("making the fake gh executable");
        fake
    }

    fn path(&self, name: &str) -> std::path::PathBuf {
        self.0.path().join(name)
    }

    fn write(&self, name: &str, text: &str) {
        std::fs::write(self.path(name), text).unwrap_or_else(|e| panic!("writing {name}: {e}"));
    }

    /// The lines of a file the fake or the script wrote, none if it did not.
    fn lines(&self, name: &str) -> Vec<String> {
        std::fs::read_to_string(self.path(name))
            .unwrap_or_default()
            .lines()
            .map(str::to_string)
            .collect()
    }

    /// `script`, to be run as Actions would (`bash -e -o pipefail`), with
    /// `env` as its whole environment and this `gh` first on `PATH`.
    fn command(&self, script: &str, env: &[(&str, &str)]) -> std::process::Command {
        self.write("step.sh", script);
        let mut path = std::ffi::OsString::from(self.0.path());
        path.push(":");
        path.push(std::env::var_os("PATH").unwrap_or_default());
        let mut cmd = std::process::Command::new("bash");
        cmd.args(["--noprofile", "--norc", "-e", "-o", "pipefail"])
            .arg(self.path("step.sh"))
            .env_clear()
            .env("PATH", path)
            .env("GITHUB_OUTPUT", self.path("github_output"))
            .env("GH_REPO", "owner/repo")
            .envs(env.iter().copied());
        cmd
    }
}

/// An open PR of this repository, as `gh pr list --json` has it.
fn pr(number: u32, head: &str, base: &str) -> String {
    pr_with(number, head, base, "OPEN", false, &[])
}

fn pr_with(
    number: u32,
    head: &str,
    base: &str,
    state: &str,
    fork: bool,
    labels: &[&str],
) -> String {
    serde_json::json!({
        "number": number,
        "headRefName": head,
        "baseRefName": base,
        "state": state,
        "isCrossRepository": fork,
        "labels": labels.iter().map(|l| serde_json::json!({ "name": l })).collect::<Vec<_>>(),
    })
    .to_string()
}

/// A run of the workflow, as the REST API has it.
fn ci_run(id: u32, branch: &str, status: &str, repo: &str) -> String {
    serde_json::json!({
        "id": id,
        "head_branch": branch,
        "status": status,
        "head_repository": { "full_name": repo },
    })
    .to_string()
}

/// What GitHub knows of the PRs stacked on this one. PRs that are based on its
/// branch and are not layers (a fork's, a closed one, a back-merge) are always
/// there too.
#[derive(Debug, Clone, Copy)]
enum Lookup {
    /// These are stacked on it: `#12 #34`, or nothing.
    Children(&'static str),
    /// `gh` exits 1, as on an API outage or a token without `pull-requests`.
    Fails,
}

/// What a run of the gate script did.
#[derive(Debug)]
struct GateRun {
    run: String,
    reason: String,
    /// The fake `gh`'s argv, or nothing when it was never called.
    gh_args: Vec<String>,
}

/// Runs the gate's `Decide` step for the PR whose head is `head`.
fn run_gate(
    script: &str,
    head: &str,
    default: &str,
    env: &[(&str, &str)],
    lookup: Lookup,
) -> GateRun {
    let mut prs = vec![
        pr_with(90, "patch-1", head, "OPEN", true, &[]),
        pr_with(91, "feat/closed", head, "CLOSED", false, &[]),
        pr(92, default, head),
        pr(93, "feat/elsewhere", "feat/another"),
    ];
    if let Lookup::Children(children) = lookup {
        prs.extend(children.split_whitespace().map(|n| {
            let n = n.trim_start_matches('#').parse().expect("a PR number");
            pr(n, &format!("feat/child-{n}"), head)
        }));
    }
    let gh = FakeGh::new(&prs, &[]);
    if matches!(lookup, Lookup::Fails) {
        gh.write("fail", "");
    }
    let done = gh
        .command(script, env)
        .env("HEAD", head)
        .env("DEFAULT_BRANCH", default)
        .output()
        .expect("running the gate script with bash");
    assert!(
        done.status.success(),
        "the gate script failed for {env:?}: {}",
        String::from_utf8_lossy(&done.stderr)
    );
    let written = gh.lines("github_output");
    // A missing key reads as "", which the caller's assertions reject.
    let out = |key: &str| {
        written
            .iter()
            .find_map(|l| l.strip_prefix(key)?.strip_prefix('='))
            .unwrap_or_default()
            .to_string()
    };
    GateRun {
        run: out("run"),
        reason: out("reason"),
        gh_args: gh.lines("args"),
    }
}

/// One row of the gate's decision table.
struct Case {
    what: &'static str,
    event: &'static str,
    base: &'static str,
    default: &'static str,
    forced: bool,
    fork: bool,
    lookup: Lookup,
    builds: bool,
    /// Whether the gate should ask GitHub which PRs are stacked on this one.
    asks: bool,
}

/// The gate's decision, case by case, from the script itself.
///
/// The shape checks above prove the gate *reads* the base and the label; this
/// proves what it does with them. Actions concurrency is limited: one run is
/// more jobs than the account can run at once, so every extra build queues. A
/// stack builds its top (nothing is stacked on it, and its tree holds every
/// layer) and skips every layer below, whatever it targets. A gate that builds
/// a lower layer costs a run per push; one that skips the top leaves the stack
/// untested. A fork's PR is never asked about: its branch name says nothing
/// about ours.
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
        env_of(decide, "HEAD"),
        Some("${{ github.event.pull_request.head.ref }}"),
        "the PRs stacked on this one are the ones based on its *head* branch"
    );
    for (key, expr) in [
        ("EVENT", "${{ github.event_name }}"),
        ("BASE", "${{ github.event.pull_request.base.ref }}"),
        (
            "DEFAULT_BRANCH",
            "${{ github.event.repository.default_branch }}",
        ),
        (
            "SAME_REPO",
            "${{ github.event.pull_request.head.repo.full_name == github.repository }}",
        ),
        ("GH_REPO", "${{ github.repository }}"),
    ] {
        assert_eq!(env_of(decide, key), Some(expr), "`{key}`");
    }
    assert_eq!(
        gate.get("permissions")
            .and_then(|p| p.get("pull-requests"))
            .and_then(Value::as_str),
        Some("read"),
        "the gate lists open PRs, so its token needs `pull-requests: read`; \
         without it every lookup fails and every lower layer builds"
    );
    let script = field(decide, "run");

    let stacked = |what, forced, lookup, builds| Case {
        what,
        event: "pull_request",
        base: "feat/base",
        default: "master",
        forced,
        fork: false,
        lookup,
        builds,
        asks: !forced,
    };
    let on_master = |what, forced, lookup, builds| Case {
        base: "master",
        ..stacked(what, forced, lookup, builds)
    };
    let cases = [
        Case {
            event: "push",
            base: "",
            // Would make it skip, if the gate asked.
            asks: false,
            ..stacked("a push to master", false, Lookup::Children("#2"), true)
        },
        on_master("a PR on its own", false, Lookup::Children(""), true),
        on_master("the bottom", false, Lookup::Children("#2"), false),
        on_master("a forced bottom", true, Lookup::Children("#2"), true),
        on_master("a failed lookup on a master PR", false, Lookup::Fails, true),
        Case {
            base: "main",
            default: "main",
            ..on_master(
                "the bottom on a default branch not named master",
                false,
                Lookup::Children("#2"),
                false,
            )
        },
        Case {
            fork: true,
            asks: false,
            ..on_master(
                "a fork's PR whose branch has the name of one of ours",
                false,
                Lookup::Children("#2"),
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
    ];
    for case in cases {
        let Case {
            what,
            event,
            base,
            default,
            forced,
            fork,
            lookup,
            builds,
            asks,
        } = case;
        let forced_s = if forced { "true" } else { "false" };
        let same_repo = if fork { "false" } else { "true" };
        let got = run_gate(
            script,
            "feat/this",
            default,
            &[
                ("EVENT", event),
                ("BASE", base),
                ("FORCED", forced_s),
                ("SAME_REPO", same_repo),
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
             lookup={lookup:?} should {}build; the gate said: {reason}",
            if builds { "" } else { "not " }
        );
        assert!(!reason.is_empty(), "{what}: the gate gave no reason");
        assert_eq!(
            !gh_args.is_empty(),
            asks,
            "{what}: the gate {} GitHub for the PRs stacked on it",
            if asks { "should ask" } else { "must not ask" }
        );
        if asks {
            assert!(
                gh_args.windows(2).any(|w| w == ["--base", "feat/this"])
                    && gh_args.windows(2).any(|w| w == ["--state", "open"]),
                "{what}: the gate must list the *open* PRs based on its head \
                 branch. It ran: gh {gh_args:?}"
            );
        }
        if !builds {
            assert!(
                matches!(lookup, Lookup::Children(c) if reason.starts_with(c))
                    && reason.contains("is stacked on this PR")
                    && reason.contains("ci/force-ci"),
                "{what}: a skip must name the PR stacked on this one, whose run \
                 to read, and the label that overrides it. Got: {reason}"
            );
        }
    }

    // Every PR that targets master is "based on" a back-merge's head.
    let back_merge = run_gate(
        script,
        "master",
        "master",
        &[
            ("EVENT", "pull_request"),
            ("BASE", "feat/base"),
            ("FORCED", "false"),
            ("SAME_REPO", "true"),
        ],
        Lookup::Children("#2 #3"),
    );
    assert_eq!(back_merge.run, "true", "{}", back_merge.reason);
}

/// The jobs whose checks the `master` ruleset requires.
const REQUIRED_JOBS: [&str; 5] = ["bin_e2e", "build", "go_e2e", "lint", "test"];

/// Skipping the bottom of a stack must block it, not pass it.
///
/// It targets master, and branch protection reads a skipped required check as
/// a pass. A skipped *matrix* job is never expanded, so it reports one check
/// under its literal name, `${{ matrix.… }}` and all, and the required name is
/// missing instead. A required job without the matrix in its name would let
/// every skipped bottom merge with nothing built.
#[test]
fn a_skipped_required_job_reports_no_required_check() {
    let wf = parsed();
    for id in REQUIRED_JOBS {
        let j = job(&wf, id).unwrap_or_else(|| panic!("`heph.yml` has a `{id}` job"));
        assert!(
            field(j, "name").contains("${{ matrix."),
            "`{id}` is required on master but its name, {:?}, does not depend \
             on its matrix: skipped on the bottom of a stack, it would report \
             the required check as skipped, which passes",
            field(j, "name")
        );
        assert!(
            j.get("strategy").and_then(|s| s.get("matrix")).is_some(),
            "`{id}` has no matrix"
        );
    }
}

/// Runs the gate's cancel step for #4 in the stack
/// master ← b1 (#1) ← b2 (#2, `ci/force-ci`) ← b3 (#3) ← b4 (#4, `this`).
/// Every branch has runs `<n>1` in progress and `<n>2` queued, `<n>3`
/// completed, and `<n>4` of a fork's branch of the same name, whose PR is
/// listed first. Returns the ids it cancelled.
fn run_cancel(script: &str, this: String, b2_open: bool, cancel_fails: bool) -> Vec<String> {
    let mut prs = vec![
        pr_with(80, "b3", "master", "OPEN", true, &[]),
        pr(1, "b1", "master"),
        pr(3, "b3", "b2"),
        this,
    ];
    if b2_open {
        let labels = ["ci/perf-test", "ci/force-ci"];
        prs.push(pr_with(2, "b2", "b1", "OPEN", false, &labels));
    }
    let runs: Vec<String> = (1..=4)
        .flat_map(|n| {
            let branch = format!("b{n}");
            [
                ci_run(n * 10 + 1, &branch, "in_progress", "owner/repo"),
                ci_run(n * 10 + 2, &branch, "queued", "owner/repo"),
                ci_run(n * 10 + 3, &branch, "completed", "owner/repo"),
                ci_run(n * 10 + 4, &branch, "in_progress", "fork/repo"),
            ]
        })
        .collect();
    let gh = FakeGh::new(&prs, &runs);
    if cancel_fails {
        gh.write("cancel_fails", "");
    }
    let done = gh
        .command(script, &[("NUMBER", "4"), ("DEFAULT_BRANCH", "master")])
        .output()
        .expect("running the cancel script with bash");
    assert!(
        done.status.success(),
        "the cancel script failed: {}",
        String::from_utf8_lossy(&done.stderr)
    );
    gh.lines("cancelled")
}

/// Stacking a PR on another cancels every run below it, the bottom's included,
/// and only a layer labelled `ci/force-ci` keeps its run.
#[test]
fn the_gate_cancels_the_runs_below_a_stacked_pr() {
    let wf = parsed();
    let gate = job(&wf, "gate").expect("`heph.yml` has a `gate` job");
    let cancel = steps(gate)
        .into_iter()
        .find(|s| field(s, "id") == "cancel")
        .expect("the `gate` job has a step with `id: cancel`");
    assert_eq!(
        gate.get("permissions")
            .and_then(|p| p.get("actions"))
            .and_then(Value::as_str),
        Some("write"),
        "cancelling a run needs `actions: write`"
    );
    assert_eq!(
        cancel.get("continue-on-error").and_then(Value::as_bool),
        Some(true),
        "a failed cancel only costs time; a failed gate skips the whole run"
    );
    assert!(
        cancel.get("timeout-minutes").and_then(Value::as_u64) < Some(5),
        "`continue-on-error` does not cover the job's 5 minutes, so a stalled \
         call needs a shorter limit of its own"
    );
    for (key, expr) in [
        ("NUMBER", "${{ github.event.pull_request.number }}"),
        (
            "DEFAULT_BRANCH",
            "${{ github.event.repository.default_branch }}",
        ),
        ("GH_REPO", "${{ github.repository }}"),
    ] {
        assert_eq!(env_of(cancel, key), Some(expr), "`{key}`");
    }
    let cond = field(cancel, "if");
    for part in [
        "github.event_name == 'pull_request'",
        "base.ref != github.event.repository.default_branch",
        "head.ref != github.event.repository.default_branch",
        "head.repo.full_name == github.repository",
    ] {
        assert!(
            cond.contains(part),
            "the cancel step's `if:` lost `{part}`: {cond}"
        );
    }
    let script = field(cancel, "run");
    assert!(
        script.contains("workflows/heph.yml/runs"),
        "only this workflow's runs"
    );

    let this = || pr(4, "b4", "b3");
    // #2 is forced, and the walk goes on past it.
    assert_eq!(
        run_cancel(script, this(), true, false),
        ["31", "32", "11", "12"]
    );
    // A run that has just finished cannot be cancelled; the rest still are.
    assert_eq!(
        run_cancel(script, this(), true, true),
        ["31", "32", "11", "12"]
    );
    // The chain ends at a base with no open PR.
    assert_eq!(run_cancel(script, this(), false, false), ["31", "32"]);
    // What this PR is now, not what the event said it was: #3 may be on its
    // own by the time a runner picks this up, and nothing would restart it.
    let closed = pr_with(4, "b4", "b3", "CLOSED", false, &[]);
    assert!(run_cancel(script, closed, true, false).is_empty());
    assert!(run_cancel(script, pr(4, "b4", "master"), true, false).is_empty());
    assert_eq!(
        run_cancel(script, pr(4, "b4", "b1"), true, false),
        ["11", "12"]
    );
}

/// Only the top of a stack runs the ABI guard, so it checks every layer below
/// too, each against its own base. Layers can merge one at a time: a bump in
/// `b` must not hide the one `a`, under it, forgot.
#[test]
fn the_abi_guard_checks_each_layer_of_a_stack() {
    let wf = parsed();
    let abi = job(&wf, "abi").expect("`heph.yml` has an `abi` job");
    let step = step_running(abi, "scripts/abi-check.sh").expect("`abi` runs abi-check.sh");
    assert_eq!(
        env_of(step, "BASE"),
        Some("${{ github.event.pull_request.base.ref }}")
    );
    let script = field(step, "run");

    // Whether the guard passes on `b`, stacked on `a`, when each layer changes
    // the ABI surface and bumps the version or not.
    let passes = |a_bumps: bool, b_bumps: bool| {
        let gh = FakeGh::new(&[pr(1, "a", "master"), pr(2, "b", "a")], &[]);
        let repo = gh.path("repo");
        let git = |args: &[&str]| {
            let out = std::process::Command::new("git")
                .args(["-c", "user.name=t", "-c", "user.email=t@example.com"])
                .args(["-c", "commit.gpgsign=false", "-C"])
                .arg(&repo)
                .args(args)
                .output()
                .expect("running git");
            assert!(
                out.status.success(),
                "git {args:?}: {}",
                String::from_utf8_lossy(&out.stderr)
            );
        };
        let version = repo.join("crates/plugin-abi/src/lib.rs");
        let surface = repo.join("crates/plugin-stabby/src/abi.rs");
        for file in [&version, &surface, &repo.join("scripts/abi-check.sh")] {
            std::fs::create_dir_all(file.parent().expect("a parent")).expect("mkdir");
        }
        std::fs::copy(
            Path::new(env!("CARGO_MANIFEST_DIR")).join("scripts/abi-check.sh"),
            repo.join("scripts/abi-check.sh"),
        )
        .expect("copying abi-check.sh");
        // CI's test jobs unpack the tree from an artifact, which keeps no modes.
        std::fs::set_permissions(
            repo.join("scripts/abi-check.sh"),
            std::os::unix::fs::PermissionsExt::from_mode(0o755),
        )
        .expect("making abi-check.sh executable");
        std::fs::write(
            repo.join("crates/plugin-stabby/Cargo.toml"),
            "stabby = \"1.0\"\n",
        )
        .expect("writing the stabby pin");
        git(&["init", "-q"]);
        let mut semver = 1;
        for (branch, bumps) in [("master", false), ("a", a_bumps), ("b", b_bumps)] {
            semver += u32::from(bumps);
            std::fs::write(
                &version,
                format!("pub const ABI_SEMVER: &str = \"0.{semver}.0\";\n"),
            )
            .expect("writing the version");
            std::fs::write(&surface, format!("// {branch}\n")).expect("writing the surface");
            git(&["add", "-A"]);
            git(&["commit", "-q", "-m", branch]);
            git(&[
                "update-ref",
                &format!("refs/remotes/origin/{branch}"),
                "HEAD",
            ]);
        }
        let done = gh
            .command(script, &[("BASE", "a"), ("DEFAULT_BRANCH", "master")])
            .current_dir(&repo)
            .output()
            .expect("running the ABI step");
        (
            done.status.success(),
            format!(
                "{}{}",
                String::from_utf8_lossy(&done.stdout),
                String::from_utf8_lossy(&done.stderr)
            ),
        )
    };
    for (a_bumps, b_bumps) in [(true, true), (false, true), (true, false), (false, false)] {
        let (passed, out) = passes(a_bumps, b_bumps);
        assert_eq!(
            passed,
            a_bumps && b_bumps,
            "a bumps: {a_bumps}, b bumps: {b_bumps}\n{out}"
        );
        assert!(
            out.contains("== HEAD against a") && out.contains("== origin/a against master"),
            "each layer against its own base:\n{out}"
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

/// The jobs this layout added hang off `gate` like every other. Also covered
/// by `every_job_is_behind_the_gate`; stated through the parsed `needs:` here
/// so a block-list `needs:` (which the text parser reads as empty) cannot
/// slip past both.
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
/// Lint was once the first step of the darwin and linux/arm64 Test legs, to
/// save a macOS slot. That serialized a ~7 min warm lint ahead of the tests, and
/// `Test darwin/arm64` became the run's critical path (28 min, against 19 min
/// for every other check).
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
/// `plugingo-e2e`, and the `go_e2e` jobs run `plugingo-e2e`. A subset for
/// darwin and linux/arm64 — the crates with platform-conditional code — was
/// tried, and darwin still ran nearly the whole suite while every other crate
/// went untested there. darwin and linux/arm64 keep `plugingo-e2e` in scope
/// only for its two Go smoke tests, which `go_smoke_runs_inside_tst` pins.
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

/// The Go smoke tests run inside the `tst` pass on every leg but
/// linux/amd64 (which runs all of `plugingo-e2e` in `go_e2e`): the
/// `ci-go-smoke` nextest profile keeps them and drops the rest of the crate,
/// and `HEPH_E2E_DEVENV_GO_SMOKE=1` opts `devenv_host_toolchain` in, which
/// otherwise returns early and passes vacuously. Not `HEPH_E2E_DEVENV`, which
/// would start `crates/e2e`'s devenv suite in the same pass.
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
}

/// The shard list, the shards' filters, the name's denominator and the count
/// check agree. The filters are complete by construction: the last shard runs
/// everything the others name (`not (A | B | …)`), so a new test binary runs
/// somewhere without a workflow edit.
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

/// The test steps print a panic's backtrace but record none in an error:
/// `RUST_BACKTRACE` alone makes every `anyhow::Error` walk the stack, in
/// passing tests too, which made macOS e2e tests several times slower.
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
const CHECK_JOBS: [&str; 8] = [
    "lint",
    "test",
    "go_e2e_build",
    "go_e2e",
    "go_e2e_count",
    "bin_e2e_warm",
    "bin_e2e",
    "abi",
];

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
/// reaches a test, lint or bin-e2e job through `needs:`. A tester's flake used
/// to hold every platform's artifacts back.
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
    ] {
        assert!(
            needs.iter().any(|n| n == required),
            "release does not wait for `{required}`, so mainline can move past \
             a red check. needs: {needs:?}"
        );
    }
}

/// The workflow-level `CDYLIB_PLUGINS`: every plugin `build` ships as a
/// cdylib and `manifests` writes a manifest for.
fn cdylib_plugins(wf: &Value) -> Vec<&str> {
    env_of(wf, "CDYLIB_PLUGINS")
        .expect("heph.yml sets CDYLIB_PLUGINS at the workflow level")
        .split_whitespace()
        .collect()
}

/// `CDYLIB_PLUGINS` names every `crates/plugin-<p>-cdylib` but the bin_e2e
/// fixture, in any order. A plugin crate left out builds locally and never
/// ships: no asset, no manifest, no upload.
#[test]
fn cdylib_plugins_lists_every_plugin_crate() {
    let crates = Path::new(env!("CARGO_MANIFEST_DIR")).join("crates");
    let on_disk: BTreeSet<String> = std::fs::read_dir(&crates)
        .expect("read crates/")
        .filter_map(|e| e.ok()?.file_name().into_string().ok())
        .filter_map(|name| {
            name.strip_prefix("plugin-")?
                .strip_suffix("-cdylib")
                .map(str::to_owned)
        })
        .filter(|p| p != "entrypoint-test")
        .collect();
    let wf = parsed();
    let listed: BTreeSet<String> = cdylib_plugins(&wf).into_iter().map(str::to_owned).collect();
    assert_eq!(
        listed, on_disk,
        "CDYLIB_PLUGINS in heph.yml does not match the plugin cdylib crates"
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
/// single spaces (what its steps word-split). The two files cannot share one
/// list, so a plugin added to only one either ships without a local install
/// script and e2e staging, or is staged locally and never released.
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

/// Every asset family the old single `Pre-release` job published still has an
/// upload step: the CLI in both flavours, heph-bench, each plugin cdylib in
/// `CDYLIB_PLUGINS`, their manifests and checksums, and heph-govet — which the
/// go plugin downloads from `releases/download/<version>/heph-govet_<os>_<arch>`.
#[test]
fn every_release_asset_has_an_uploader() {
    let wf = parsed();
    let uploads: Vec<&str> = job_ids(&wf)
        .into_iter()
        .filter_map(|id| job(&wf, &id))
        .flat_map(steps)
        .map(|s| field(s, "run"))
        .filter(|run| run.contains("gh release upload"))
        .collect();
    let all = uploads.join("\n");
    let missing: Vec<&str> = [
        "\"heph_${OS}_${ARCH}\"",
        "\"heph_debug_${OS}_${ARCH}\"",
        "\"heph-bench_${OS}_${ARCH}\"",
        "dist/heph-govet_*",
    ]
    .into_iter()
    .filter(|f| !all.contains(f))
    .collect();
    assert!(
        missing.is_empty(),
        "no `gh release upload` publishes {missing:?}"
    );

    // The plugin families are written once, inside a loop over the list.
    for family in [
        "\"heph-${p}-plugin_${OS}_${ARCH}.${EXT}\"",
        "\"dist/heph-$p-plugin.json\" \"dist/heph-$p-plugin.json.sha256\"",
    ] {
        assert!(
            uploads
                .iter()
                .any(|run| run.contains("for p in $CDYLIB_PLUGINS; do") && run.contains(family)),
            "no `gh release upload` publishes {family} for every plugin in CDYLIB_PLUGINS"
        );
    }
}

/// GitHub runs at most ten steps of a `parallel:` block at once. An eleventh
/// queues behind the others, silently. Adding a plugin cdylib is what pushes
/// the build job's upload block past it, so group uploads instead.
#[test]
fn no_parallel_block_exceeds_the_concurrency_cap() {
    const CAP: usize = 10;
    let wf = parsed();
    let mut over = Vec::new();
    for id in job_ids(&wf) {
        let Some(seq) = job(&wf, &id)
            .and_then(|j| j.get("steps"))
            .and_then(Value::as_sequence)
        else {
            continue;
        };
        for group in seq
            .iter()
            .filter_map(|s| s.get("parallel").and_then(Value::as_sequence))
        {
            if group.len() > CAP {
                over.push(format!("{id}: {} steps", group.len()));
            }
        }
    }
    assert!(
        over.is_empty(),
        "a `parallel:` block runs more than {CAP} steps: {over:?}"
    );
}

/// Every plugin cdylib and its `.zst` reaches a workflow artifact, so
/// `manifests` and `bin_e2e` (which download by pattern) see it.
#[test]
fn every_plugin_cdylib_is_uploaded_as_an_artifact() {
    let wf = parsed();
    let build = job(&wf, "build").expect("a `build` job");
    let paths: String = steps(build)
        .into_iter()
        .filter(|s| field(s, "uses").starts_with("actions/upload-artifact"))
        .filter_map(|s| s.get("with").map(|w| field(w, "path")))
        .collect::<Vec<_>>()
        .join("\n");
    let missing: Vec<String> = cdylib_plugins(&wf)
        .into_iter()
        .flat_map(|p| {
            let out = format!("${{{{steps.build.outputs.plugin_{p}_name}}}}");
            [format!("{out}\n"), format!("{out}.zst")]
        })
        .filter(|needle| !paths.contains(needle.as_str()))
        .collect();
    assert!(
        missing.is_empty(),
        "no `upload-artifact` step uploads {missing:?}"
    );
}

/// Linking golangci-lint makes heph-govet GPL-3.0-only: its license, the
/// notices of the modules it links, a deterministic tarball of the source it
/// was built from and the note pointing at it are staged in `dist/` before the
/// artifact upload, under names the `dist/heph-govet_*` globs that upload and
/// publish the binaries also match. The tarball is the always-reachable source:
/// a pull request's merge commit may not stay on GitHub.
#[test]
fn heph_govet_ships_its_license_and_notices() {
    let wf = parsed();
    let govet = job(&wf, "govet").expect("a `govet` job");
    let steps = steps(govet);
    let stage = steps
        .iter()
        .position(|s| field(s, "run").contains("dist/heph-govet_LICENSE"))
        .expect("a step stages heph-govet's license");
    let upload = steps
        .iter()
        .position(|s| field(s, "uses").starts_with("actions/upload-artifact@"))
        .expect("the govet job uploads its artifact");
    assert!(stage < upload, "the license is staged after the upload");
    let run = field(steps[stage], "run");
    for staged in [
        "cp tools/heph-govet/LICENSE dist/heph-govet_LICENSE",
        "cp tools/heph-govet/THIRD_PARTY_NOTICES dist/heph-govet_THIRD_PARTY_NOTICES",
        "> dist/heph-govet_SOURCE",
        "> dist/heph-govet_source.tar.gz",
    ] {
        assert!(run.contains(staged), "the staging step lacks `{staged}`");
    }
    // The same tree gives the same bytes: git's archive of the tree with a
    // fixed mtime (git writes root ownership and tree order itself), and a
    // gzip with no name or timestamp.
    let archive = run
        .lines()
        .find(|l| l.contains("git archive"))
        .expect("the source tarball is a `git archive`");
    assert!(
        archive.contains("--mtime=") && archive.contains("HEAD:tools/heph-govet"),
        "the source archive is of tools/heph-govet's tree with a fixed mtime: {archive}"
    );
    assert!(
        run.contains("gzip -9n"),
        "the source tarball's gzip must not stamp a name or a time"
    );
    let source = run
        .split_once("> dist/heph-govet_source.tar.gz")
        .map_or("", |(_, rest)| rest);
    assert!(
        source.contains("heph-govet_source.tar.gz") && source.contains("> dist/heph-govet_SOURCE"),
        "heph-govet_SOURCE must point at the source tarball"
    );
    let path = steps[upload]
        .get("with")
        .map(|w| field(w, "path"))
        .unwrap_or("");
    assert!(
        path.lines().any(|l| l.trim() == "dist/heph-govet_*"),
        "the govet artifact no longer uploads `dist/heph-govet_*`: {path}"
    );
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

/// Without the upload secret (a fork PR) publishing is skipped, not failed:
/// `prerelease_create` reports `publish=false`, every upload step is
/// conditional on it, and the token lives only in step-level env (accepted
/// exemption E4).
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
        ["bin_e2e", "build", "test"],
        "the jobs that take a macOS runner; run a new one on Linux if it can"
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
