//! `move-darwin-test.yml` moves a PR's queued `Test darwin/arm64` to the runner
//! its labels ask for. The script runs against a fake GitHub.
//!
//! What must never happen: a test that has started is cancelled, one is
//! cancelled and nobody hears that it was not restarted, or a re-run of an old
//! commit cancels the run of a newer one.

use crate::ci_labels::{at, executable, load, run, script, workdir};
use serde_yaml::Value;
use std::path::Path;
use std::process::Output;

/// The PR is 7 at commit `abc`, and its run is 5. A push moves it to `new`,
/// whose run is `pushed`; 6 is any newer run. The state is a file of shell
/// variables, and `on` is the scenario's hook, called before each answer.
const GH: &str = r#"#!/usr/bin/env bash
. "$HOME/state"
. "$HOME/on"
[ "$1" = api ] || exit 9
shift
method=GET jq=.
while [ $# -gt 0 ]; do
  case "$1" in
    -X) method=$2; shift 2 ;;
    --jq) jq=$2; shift 2 ;;
    *) path=${1#repos/o/r/}; shift ;;
  esac
done
quit() {
  declare -p head latest status attempt pick pick_id test test_end runner labels pending lost \
    order pushed newer newer_end newer_attempt > "$HOME/state"
  exit "$1"
}
fail() { echo '{"message":"Bad gateway"}'; quit 1; }
answer() { jq -r "$jq" <<<"$1"; quit $?; }

case "$method $path" in
  "GET pulls/7") case "$jq" in .labels*) event=labels ;; *) event=head ;; esac ;;
  "GET actions/workflows/test-darwin.yml/runs?event=pull_request&head_sha=abc&"*) event=runs ;;
  "GET actions/workflows/test-darwin.yml/runs?event=pull_request&head_sha=new&"*) event=runs latest=$pushed ;;
  "GET actions/runs/6") event=newer ;;
  "GET actions/runs/6/jobs?filter=latest&"*) event=newer-jobs ;;
  "POST actions/runs/6/rerun") event=rerun-newer ;;
  "GET actions/runs/5") event=run ;;
  "GET actions/runs/5/jobs?filter=latest&"*) event=jobs ;;
  "POST actions/runs/5/cancel") event=cancel ;;
  "POST actions/runs/5/rerun") event=rerun-run ;;
  "POST actions/jobs/"*/rerun) event=rerun-job ;;
  *) echo "unexpected: $method $path" >&2; exit 9 ;;
esac
echo "$event" >> "$HOME/events"
[ "$method" = GET ] || echo "${path#actions/}" >> "$HOME/posts"
n=$(grep -cx "$event" "$HOME/events")

# What a POST that GitHub accepts does.
apply() {
  case "$event" in
    cancel)
      status=completed test=completed test_end=cancelled ;;
    rerun-newer)
      [ "$newer" = completed ] || fail
      newer=in_progress newer_end= newer_attempt=$((newer_attempt + 1)) ;;
    rerun-*)
      [ "$status" = completed ] || fail
      if [ "$event" = rerun-job ]; then
        [ "$path" = "actions/jobs/$pick_id/rerun" ] || fail
      elif [ "$lost" = once ]; then
        lost=
      fi
      # The cancelled test stays listed until the new one is there.
      attempt=$((attempt + 1)) status=in_progress pick=queued pick_id=$((pick_id + 100))
      pending=${slow:-2} ;;
  esac
}
skip=
on "$event" "$n"
[ -n "$skip" ] || apply

case "$event" in
  head | labels)
    answer "$(jq -n --arg head "$head" --arg labels "$labels" \
      '{head: {sha: $head}, labels: [$labels | splits(" ") | select(. != "") | {name: .}]}')" ;;
  runs)
    answer "$(jq -n --arg latest "$latest" --arg order "$order" '{workflow_runs: (
      [{id: 99, run_number: 30, pull_requests: [{number: 8}]},
       {id: 98, run_number: 29, pull_requests: []}]
      + if $latest == "" then [] else
        [{id: 4, run_number: 10, pull_requests: [{number: 7}]},
         {id: ($latest | tonumber), run_number: 20, pull_requests: [{number: 8}, {number: 7}]}]
        | if $order == "newest" then reverse else . end end)}')" ;;
  run)
    answer "$(jq -n --arg s "$status" --arg end "$test_end" --argjson n "$attempt" \
      '{status: $s, run_attempt: $n, conclusion: (if $s == "completed" then $end else null end)}')" ;;
  newer)
    answer "$(jq -n --arg s "$newer" --arg end "$newer_end" --argjson n "$newer_attempt" \
      '{status: $s, run_attempt: $n, conclusion: (if $end == "" then null else $end end)}')" ;;
  newer-jobs)
    answer '{"jobs": []}' ;;
  jobs)
    if [ "$pending" -gt 0 ]; then
      pending=$((pending - 1))
      if [ "$pending" = 0 ]; then
        pick=completed
        if [ -n "$lost" ]; then
          status=completed
        else
          test=queued test_end= runner=def
          case " $labels " in *" ci/premium-mac-runner-test "*) runner=p-t ;; esac
        fi
      fi
    fi
    answer "$(jq -n --arg pick "$pick" --argjson id "$pick_id" \
      --arg test "$test" --arg end "$test_end" --arg runner "$runner" '
      def job($id; $name; $status; $end; $runner): if $status == "" then empty else
        {id: $id, name: $name, status: $status, labels: [$runner],
         conclusion: (if $end == "" then null else $end end)} end;
      {jobs: [job(41; "Gate"; "completed"; "success"; "ubuntu-latest"),
        job($id + 1; "Test darwin/arm64"; $test; $end; $runner),
        job($id; "Pick the macOS runner"; $pick; ""; "ubuntu-latest")]}')" ;;
esac
quit 0
"#;

/// The test is queued on MACOS_RUNNER, and the PR has no label.
const START: &str = "head=abc latest=5 status=in_progress attempt=1 pick=completed pick_id=43 \
                     test=queued test_end= runner=def labels= pending=0 lost= order=oldest \
                     pushed=6 newer=in_progress newer_end= newer_attempt=1\n";

const LABELLED: &str = "labels=ci/premium-mac-runner-test";
const CANCEL: &str = "runs/5/cancel";
const PICK: &str = "jobs/43/rerun";
const WHOLE: &str = "runs/5/rerun";
const NEWER: &str = "runs/6/rerun";
const RERUN_BY_HAND: &str = "gh run rerun 5 --repo o/r";
const RERUN_NEWER_BY_HAND: &str = "gh run rerun 6 --repo o/r";

/// `start` changes the state first. `on` is the arms of a `case` over
/// "<event> <how many of them so far>".
fn world(start: &str, on: &str) -> tempfile::TempDir {
    let dir = workdir();
    let scripts = dir.path().join(".github/workflows");
    std::fs::create_dir_all(&scripts).expect("creating the scripts' directory");
    for name in ["move-darwin-test.sh", "darwin-test-runner.sh"] {
        let source = Path::new(env!("CARGO_MANIFEST_DIR"))
            .join(".github/workflows")
            .join(name);
        std::fs::copy(source, scripts.join(name)).expect("copying a script");
    }
    executable(&dir.path().join("bin/gh"), GH);
    let file = |name: &str, body: String| {
        std::fs::write(dir.path().join(name), body).expect("writing the fake's state");
    };
    file("state", format!("{START}{start}\n"));
    file(
        "on",
        format!("on() {{\ncase \"$1 $2\" in\n{on}\nesac\n}}\n"),
    );
    file("posts", String::new());
    dir
}

fn move_test(dir: &Path, default: &str, premium: &str) -> Output {
    let wf = load("move-darwin-test.yml");
    let mut env = ENV.to_vec();
    env.push(("MACOS_RUNNER", default));
    env.push(("MACOS_RUNNER_PREMIUM_TEST", premium));
    run(script(&wf, "move", "id", "move"), dir, &env)
}

const ENV: [(&str, &str); 7] = [
    ("GH_REPO", "o/r"),
    ("PR", "7"),
    ("SHA", "abc"),
    ("SAME_REPO", "true"),
    ("MACOS_RUNNER", "def"),
    ("MACOS_RUNNER_PREMIUM_TEST", "p-t"),
    ("POLL", "0"),
];

fn source() -> String {
    let path = Path::new(env!("CARGO_MANIFEST_DIR")).join(".github/workflows/move-darwin-test.sh");
    std::fs::read_to_string(path).expect("reading the script")
}

fn posts(dir: &Path) -> Vec<String> {
    let posts = std::fs::read_to_string(dir.join("posts")).expect("reading the POSTs");
    posts.lines().map(str::to_string).collect()
}

/// (what, the state's changes, the hook's arms, the POSTs made, whether the
/// job is green, what it says)
type Case<'a> = (&'a str, &'a str, &'a str, &'a [&'a str], bool, &'a str);

fn check(cases: &[Case]) {
    for (what, start, on, calls, green, says) in cases {
        let dir = world(start, on);
        let ran = move_test(dir.path(), "def", "p-t");
        let said = String::from_utf8_lossy(&ran.stdout);
        assert_eq!(ran.status.success(), *green, "{what}: {ran:?}");
        assert_eq!(posts(dir.path()), *calls, "{what}: {ran:?}");
        let level = if *green { "notice" } else { "error" };
        let prefix = format!("::{level} title=Test darwin/arm64::");
        assert!(
            said.lines()
                .any(|l| l.starts_with(&prefix) && l.contains(says)),
            "{what}: no {level} with {says:?} in {ran:?}"
        );
        assert_eq!(
            said.contains(RERUN_BY_HAND) || said.contains(RERUN_NEWER_BY_HAND),
            !green && !calls.is_empty(),
            "{what}: the way out is named when, and only when, it is needed: {ran:?}"
        );
    }
}

#[test]
fn nothing_is_cancelled_without_a_reason() {
    let labelled = |more: &str| format!("{LABELLED} {more}");
    let started = labelled("test=in_progress");
    let passed = labelled("test=completed test_end=success");
    let premium = labelled("runner=p-t");
    let no_run = labelled("latest=");
    let failed = labelled("test=completed test_end=failure");
    let over_green = labelled("status=completed test=completed test_end=success");
    let over_red = labelled("status=completed test=completed test_end=failure");
    let no_job = labelled("status=completed pick= test=");
    let dead_and_pushed = labelled("status=completed test=completed test_end=cancelled head=new");
    let no_pick = labelled("pick= test=");
    let pick_queued = labelled("pick=queued test=");
    let picking = labelled("pick=in_progress test=");
    let no_test = labelled("test=");
    check(&[
        ("no run yet", &no_run, "", &[], true, "No run for abc"),
        ("the run passed", &over_green, "", &[], true, "is over"),
        ("the run failed", &over_red, "", &[], true, "is over"),
        ("the run had no test", &no_job, "", &[], true, "is over"),
        (
            "the test was cancelled by a push",
            &dead_and_pushed,
            "",
            &[],
            true,
            "newer run",
        ),
        ("failed", &failed, "", &[], true, "already started"),
        ("no pick yet", &no_pick, "", &[], true, "not picked"),
        ("pick queued", &pick_queued, "", &[], true, "not picked"),
        ("running", &started, "", &[], true, "already started"),
        ("finished", &passed, "", &[], true, "already started"),
        (
            "unlabelled, right",
            "",
            "",
            &[],
            true,
            "already queued on def",
        ),
        (
            "labelled, right",
            &premium,
            "",
            &[],
            true,
            "already queued on p-t",
        ),
        (
            "pick was running and saw the label",
            &picking,
            "\"jobs 3\") pick=completed test=queued runner=p-t ;;",
            &[],
            true,
            "already queued on p-t",
        ),
        (
            "the test starts while the script waits for it",
            &no_test,
            "\"jobs 3\") test=in_progress ;;",
            &[],
            true,
            "already started",
        ),
        (
            "the test never shows up",
            &no_test,
            "",
            &[],
            false,
            "never showed up",
        ),
        (
            "the labels cannot be read",
            LABELLED,
            "labels*) fail ;;",
            &[],
            false,
            "stays queued on def",
        ),
        (
            "the runs cannot be listed",
            LABELLED,
            "runs*) fail ;;",
            &[],
            false,
            "Listing the PR's runs failed",
        ),
        (
            "a push just before the cancel",
            LABELLED,
            "\"head 1\") head=new ;;",
            &[],
            true,
            "newer run",
        ),
        (
            "a newer run just before the cancel",
            LABELLED,
            "\"runs 2\") latest=6 ;;",
            &[],
            true,
            "newer run",
        ),
        (
            "the test starts just before the cancel",
            LABELLED,
            "\"head 1\") test=in_progress ;;",
            &[],
            true,
            "no longer queued",
        ),
    ]);
}

/// A runner that is not configured is not a runner to move to.
#[test]
fn an_unset_runner_cancels_nothing() {
    let dir = world(LABELLED, "");
    let ran = move_test(dir.path(), "", "");
    assert!(!ran.status.success(), "{ran:?}");
    assert!(posts(dir.path()).is_empty(), "{ran:?}");
}

/// A script that is still waiting when the job times out says nothing, so it
/// gives up on its own first.
#[test]
fn the_script_gives_up_before_its_job_does() {
    let dir = world(LABELLED, "");
    let wf = load("move-darwin-test.yml");
    let limited = format!("export LIMIT=0\n{}", script(&wf, "move", "id", "move"));
    let ran = run(&limited, dir.path(), &ENV);
    assert!(!ran.status.success(), "{ran:?}");
    assert!(
        String::from_utf8_lossy(&ran.stdout).contains("::error title=Test darwin/arm64::Gave up"),
        "{ran:?}"
    );

    let limit: u64 = source()
        .lines()
        .find_map(|l| l.strip_prefix("limit=${LIMIT:-")?.strip_suffix('}'))
        .and_then(|l| l.parse().ok())
        .expect("the script's limit");
    let timeout = at(&wf, &["jobs", "move", "timeout-minutes"])
        .as_u64()
        .expect("a timeout");
    // What can still follow the last check of it: reads and POSTs that hang.
    assert!(limit + 10 * 60 <= timeout * 60, "{limit}s of {timeout}min");
}

/// Its cancel worked and its re-run never came, or GitHub gave up placing it.
/// Nothing is left to cancel, whichever runner it was on.
#[test]
fn a_cancelled_test_is_brought_back() {
    let dead = "status=completed test=completed test_end=cancelled";
    let labelled = format!("{LABELLED} {dead}");
    check(&[
        (
            "the label asks for another",
            &labelled,
            "",
            &[PICK],
            true,
            "to p-t",
        ),
        ("the runner is right", dead, "", &[PICK], true, "to def"),
        (
            "the re-run fails",
            dead,
            "rerun-job*) fail ;;",
            &[PICK, PICK, PICK],
            false,
            RERUN_BY_HAND,
        ),
    ]);
}

/// The PR's runs share a concurrency group, so the re-run of an old one
/// cancels the run a push has just started.
#[test]
fn a_push_during_the_rerun_keeps_its_own_run() {
    let killed = "\"rerun-job 1\") head=new newer=completed newer_end=cancelled ;;";
    let no_test = format!("{LABELLED} lost=always");
    let slow_kill = "\"rerun-job 1\") head=new ;; \
                     \"newer 3\") newer=completed newer_end=cancelled ;;";
    let same_commit = "\"rerun-job 1\") latest=6 newer=completed newer_end=cancelled ;;";
    let slow_pick = "\"rerun-job 1\") slow=99 head=new newer=completed newer_end=cancelled ;;";
    let stuck = format!("{killed} rerun-newer*) fail ;;");
    let back: &[&str] = &[CANCEL, PICK, NEWER];
    check(&[
        ("cancelled", LABELLED, killed, back, true, "runs/6"),
        ("cancelled later", LABELLED, slow_kill, back, true, "runs/6"),
        ("same commit", LABELLED, same_commit, back, true, "runs/6"),
        (
            "our test is not back yet",
            LABELLED,
            slow_pick,
            back,
            true,
            "runs/6",
        ),
        (
            "our test never came back",
            &no_test,
            killed,
            back,
            true,
            "runs/6",
        ),
        (
            "it survived",
            LABELLED,
            "\"rerun-job 1\") head=new ;;",
            &[CANCEL, PICK],
            true,
            "newer run",
        ),
        (
            "it is over",
            LABELLED,
            "\"rerun-job 1\") head=new newer=completed newer_end=success ;;",
            &[CANCEL, PICK],
            true,
            "newer run",
        ),
        (
            "it is not there yet",
            LABELLED,
            "\"rerun-job 1\") head=new pushed= ;;",
            &[CANCEL, PICK],
            true,
            "newer commit",
        ),
        (
            "it cannot be re-run",
            LABELLED,
            &stuck,
            &[CANCEL, PICK, NEWER, NEWER, NEWER],
            false,
            RERUN_NEWER_BY_HAND,
        ),
        (
            "a push between two tries",
            LABELLED,
            "\"rerun-job 1\") head=new; fail ;;",
            &[CANCEL, PICK],
            true,
            "newer run",
        ),
    ]);
}

#[test]
fn a_queued_test_moves_to_the_runner_its_labels_ask_for() {
    let moved: &[&str] = &[CANCEL, PICK];
    let to_premium = "Moved from def to p-t";
    let picking = format!("{LABELLED} pick=in_progress test=");
    let stale = format!("{LABELLED} attempt=2 test=completed test_end=cancelled");
    let waiting = format!("{LABELLED} test=waiting");
    let pending = format!("{LABELLED} test=pending");
    let newest_first = format!("{LABELLED} order=newest");
    check(&[
        ("label added", LABELLED, "", moved, true, to_premium),
        (
            "the notice links the run",
            LABELLED,
            "",
            moved,
            true,
            "https://github.com/o/r/actions/runs/5",
        ),
        ("waiting is queued", &waiting, "", moved, true, to_premium),
        ("pending is queued", &pending, "", moved, true, to_premium),
        (
            "the newest run is listed first",
            &newest_first,
            "",
            moved,
            true,
            to_premium,
        ),
        (
            "label removed",
            "runner=p-t",
            "",
            moved,
            true,
            "Moved from p-t to def",
        ),
        (
            "pick was running and missed the label",
            &picking,
            "\"jobs 3\") pick=completed ;; \"jobs 5\") test=queued ;;",
            moved,
            true,
            to_premium,
        ),
        (
            "a cancelled copy from an earlier attempt",
            &stale,
            "\"jobs 3\") test=queued test_end= ;;",
            moved,
            true,
            to_premium,
        ),
        // An error's body on stdout must not be read as an answer.
        (
            "every kind of read fails once",
            LABELLED,
            "\"runs 1\" | \"run 1\" | \"jobs 1\" | \"labels 1\" | \"head 1\") fail ;;",
            moved,
            true,
            to_premium,
        ),
        (
            "the label is removed again during the move",
            LABELLED,
            "\"cancel 1\") labels= ;;",
            moved,
            true,
            "Moved from def to def",
        ),
    ]);
}

#[test]
fn a_cancel_that_goes_wrong_is_followed_up() {
    check(&[
        (
            "a push after the cancel",
            LABELLED,
            "\"cancel 1\") head=new ;;",
            &[CANCEL],
            true,
            "newer run",
        ),
        (
            "a newer run after the cancel",
            LABELLED,
            "\"cancel 1\") latest=6 ;;",
            &[CANCEL],
            true,
            "newer run",
        ),
        (
            "no run listed after the cancel is not a newer run",
            LABELLED,
            "\"cancel 1\") latest= ;;",
            &[CANCEL, PICK],
            true,
            "Moved from def to p-t",
        ),
        (
            "the first cancel is lost",
            LABELLED,
            "\"cancel 1\") fail ;;",
            &[CANCEL, CANCEL, PICK],
            true,
            "Moved from def to p-t",
        ),
        (
            "the cancel reports a failure but worked",
            LABELLED,
            "\"cancel 1\") apply; fail ;;",
            &[CANCEL, PICK],
            true,
            "Moved from def to p-t",
        ),
        (
            "no cancel gets through",
            LABELLED,
            "cancel*) fail ;;",
            &[CANCEL, CANCEL],
            false,
            "still going",
        ),
        (
            "the test starts because the cancel did not get through",
            LABELLED,
            "\"cancel 1\") test=in_progress; fail ;;",
            &[CANCEL],
            true,
            "stays there",
        ),
        (
            "an accepted cancel never takes effect",
            LABELLED,
            "\"cancel 1\") test=in_progress skip=1 ;;",
            &[CANCEL],
            false,
            "still going",
        ),
        (
            "the test finishes before the cancel lands",
            LABELLED,
            "\"cancel 1\") status=completed test=completed test_end=success skip=1 ;;",
            &[CANCEL],
            true,
            "finished on def",
        ),
        (
            "the test fails before the cancel lands",
            LABELLED,
            "\"cancel 1\") status=completed test=completed test_end=failure skip=1 ;;",
            &[CANCEL],
            true,
            "finished on def",
        ),
        (
            "GitHub cannot be read after the cancel",
            LABELLED,
            "\"cancel 1\") ;; *) grep -qx cancel \"$HOME/events\" && fail ;;",
            &[CANCEL],
            false,
            "Reading run 5 failed",
        ),
    ]);
}

#[test]
fn a_rerun_that_goes_wrong_is_followed_up() {
    let once = format!("{LABELLED} lost=once");
    let always = format!("{LABELLED} lost=always");
    check(&[
        (
            "the re-run fails",
            LABELLED,
            "rerun-job*) fail ;;",
            &[CANCEL, PICK, PICK, PICK],
            false,
            "Re-running the runner pick failed",
        ),
        (
            "the re-run fails once",
            LABELLED,
            "\"rerun-job 1\") fail ;;",
            &[CANCEL, PICK, PICK],
            true,
            "Moved from def to p-t",
        ),
        (
            "the re-run reports a failure but worked",
            LABELLED,
            "\"rerun-job 1\") apply; fail ;;",
            &[CANCEL, PICK],
            true,
            "Moved from def to p-t",
        ),
        (
            "the test does not come back, so the whole run is re-run",
            &once,
            "",
            &[CANCEL, PICK, WHOLE],
            true,
            "Moved from def to p-t",
        ),
        (
            "the run still reads as completed right after the re-run",
            LABELLED,
            "\"rerun-job 1\") slow=4 ;; \"run 4\" | \"run 5\") status=completed ;; \
             \"run 6\") status=in_progress ;;",
            &[CANCEL, PICK],
            true,
            "Moved from def to p-t",
        ),
        (
            "re-running the whole run fails",
            &once,
            "rerun-run*) fail ;;",
            &[CANCEL, PICK, WHOLE, WHOLE, WHOLE],
            false,
            "Re-running run 5 failed",
        ),
        (
            "the test does not come back at all",
            &always,
            "",
            &[CANCEL, PICK, WHOLE],
            false,
            "still has no test job",
        ),
        (
            "a push while the test does not come back",
            &once,
            "\"head 3\") head=new ;;",
            &[CANCEL, PICK],
            true,
            "newer run",
        ),
        (
            "the pick waits for a runner of its own",
            LABELLED,
            "\"rerun-job 1\") slow=99 ;;",
            &[CANCEL, PICK],
            true,
            "not picked a runner yet",
        ),
    ]);
}

/// Added, removed, and a third event that changes nothing: each mover finds
/// what the one before it left, a run whose jobs have new ids.
#[test]
fn a_label_changed_twice_moves_the_test_twice() {
    let dir = world(LABELLED, "");
    let state = dir.path().join("state");
    let ran = move_test(dir.path(), "def", "p-t");
    assert!(ran.status.success(), "{ran:?}");
    assert_eq!(posts(dir.path()), [CANCEL, PICK], "{ran:?}");

    let left = std::fs::read_to_string(&state).expect("reading the state");
    std::fs::write(&state, format!("{left}\nlabels=\n")).expect("removing the label");
    let moves = [CANCEL, PICK, CANCEL, "jobs/143/rerun"];
    for says in ["Moved from p-t to def", "already queued on def"] {
        let ran = move_test(dir.path(), "def", "p-t");
        assert!(ran.status.success(), "{ran:?}");
        let said = String::from_utf8_lossy(&ran.stdout);
        assert!(said.contains(says), "no {says:?} in {ran:?}");
        assert_eq!(posts(dir.path()), moves, "{ran:?}");
    }
}

/// Only the premium test label, on this repository's own PRs, starts a mover,
/// and no event can stop or displace one between its cancel and its re-run.
#[test]
fn only_the_test_label_starts_the_mover() {
    let wf = load("move-darwin-test.yml");
    let yaml = |text: &str| -> Value { serde_yaml::from_str(text).expect("YAML") };
    assert_eq!(
        at(&wf, &["on"]),
        &yaml("pull_request: {types: [labeled, unlabeled]}")
    );
    assert_eq!(
        at(&wf, &["permissions"]),
        &yaml("{actions: write, contents: read, pull-requests: read}")
    );
    let jobs = at(&wf, &["jobs"]).as_mapping().expect("a mapping");
    assert_eq!(jobs.len(), 1, "one job, so the guards below cover them all");
    let job = at(&wf, &["jobs", "move"]);
    assert!(job.get("permissions").is_none(), "the workflow's are all");
    assert_eq!(
        at(job, &["if"]).as_str(),
        Some(
            "github.event.label.name == 'ci/premium-mac-runner-test' && \
             github.event.pull_request.head.repo.full_name == github.repository"
        )
    );
    assert_eq!(
        at(job, &["concurrency"]),
        &yaml(
            "group: move-darwin-test-${{ github.event.pull_request.number }}-${{ github.event.label.name }}\n\
             cancel-in-progress: false"
        ),
        "a skipped job of another label must not take the pending mover's place"
    );
    assert!(
        wf.get("concurrency").is_none(),
        "it would cover every label"
    );
    let checkout = at(job, &["steps"]).get(0).expect("a first step");
    assert_eq!(
        at(checkout, &["with"]),
        &yaml("{sparse-checkout: .github/workflows, persist-credentials: false}"),
        "the script and the one it calls are there"
    );
    let name = at(job, &["name"]).as_str().unwrap_or("");
    assert!(!name.contains("darwin/arm64"), "a skipped `{name}` passes");
    assert!(
        !script(&wf, "move", "id", "move").contains("${{"),
        "values reach the script through its environment"
    );

    // `pick` and the mover must ask for the runner with the same facts.
    let env = |wf: &Value, job: &str| -> Value {
        let steps = at(wf, &["jobs", job, "steps"]).as_sequence().cloned();
        let step = steps.into_iter().flatten().find(|s| s.get("env").is_some());
        at(&step.expect("a step with an env"), &["env"]).clone()
    };
    let mut mover = env(&wf, "move");
    let sha = mover.as_mapping_mut().and_then(|env| env.remove("SHA"));
    assert_eq!(
        sha.as_ref().and_then(Value::as_str),
        Some("${{ github.event.pull_request.head.sha }}")
    );
    let darwin = load("test-darwin.yml");
    assert_eq!(mover, env(&darwin, "pick"));

    // The script finds the two jobs by name, and the run by its file.
    let source = source();
    let pick = at(&darwin, &["jobs", "pick", "name"])
        .as_str()
        .unwrap_or("");
    assert!(source.contains(&format!("job(\"{pick}\")")), "`{pick}`");
}
