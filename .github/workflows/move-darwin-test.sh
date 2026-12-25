#!/usr/bin/env bash
# Moves a pull request's queued `Test darwin/arm64` to the runner its labels ask
# for now. A test that has started is left alone, and so is everything else.
#
# A queued job's runner cannot be changed, so this cancels the PR's
# `test-darwin.yml` run and re-runs its `pick` job, which takes the test with it.
#
# Environment: GH_TOKEN, GH_REPO, PR, SHA (the PR's head when the label changed),
# what darwin-test-runner.sh reads, and POLL (seconds between two looks).
#
# The functions below run inside `if` and `||`, where `set -e` is off: they
# check every call themselves.
set -euo pipefail

poll=${POLL:-10}
repo="repos/$GH_REPO"

quit() {
  echo "::notice title=Test darwin/arm64::$1"
  exit 0
}

die() {
  echo "::error title=Test darwin/arm64::$1"
  exit 1
}

# Prints the output of the first try that works. `gh api` writes an error's body
# to stdout, so a failed try's output is dropped.
retry() {
  local out try
  for try in 1 2 3; do
    if out=$("$@"); then
      printf '%s\n' "$out"
      return 0
    fi
    [ "$try" = 3 ] || sleep "$poll"
  done
  return 1
}

read_api() { retry timeout 30 gh api "$@"; }

post() { timeout 30 gh api -X POST "$repo/actions/$1" >/dev/null; }

latest_run() {
  read_api "$repo/actions/workflows/test-darwin.yml/runs?event=pull_request&head_sha=$SHA&per_page=100" \
    --jq "[.workflow_runs[] | select(any(.pull_requests[]; .number == $PR))] | max_by(.run_number).id // empty"
}

# Whether the PR has moved on to another commit or run, whose `pick` reads the
# labels itself. Re-running this one would cancel that one: same concurrency
# group. A lookup that finds no run at all proves nothing.
superseded() {
  local head latest
  head=$(read_api "$repo/pulls/$PR" --jq '.head.sha // empty') || die "Reading the PR failed."
  [ -n "$head" ] || die "The PR has no head commit."
  latest=$(latest_run) || die "Listing the PR's runs failed."
  [ "$head" != "$SHA" ] || { [ -n "$latest" ] && [ "$latest" != "$run" ]; }
}

# Reads the run and its two jobs. `-` stands for what is not there.
look() {
  local line
  line=$(read_api "$repo/actions/runs/$run" --jq '"\(.status) \(.run_attempt)"') ||
    die "Reading run $run failed."
  read -r status attempt <<<"$line"
  line=$(read_api "$repo/actions/runs/$run/jobs?filter=latest&per_page=100" --jq '
    def job($name): [.jobs[] | select(.name == $name)] | max_by(.id) // {};
    job("Pick the macOS runner") as $pick | job("Test darwin/arm64") as $test
    | [$pick.id, $pick.status, $test.status, $test.conclusion, ($test.labels // [] | join(","))]
    | map(. // "-" | tostring | if . == "" then "-" else . end) | join(" ")') ||
    die "Reading the jobs of run $run failed."
  read -r pick_id pick test test_end runner <<<"$line"
}

queued() {
  case "$test" in
    queued | waiting | pending | requested) return 0 ;;
    *) return 1 ;;
  esac
}

# No test job yet. A cancelled one in a run that is still going is a copy from
# an earlier attempt.
absent() { [ "$test" = - ] || [ "$test:$test_end" = completed:cancelled ]; }

# A POST can fail and still have worked: a new attempt tells.
rerun() {
  local before=$attempt try
  for try in 1 2 3; do
    if post "$1/rerun"; then return 0; fi
    sleep "$poll"
    look
    [ "$attempt" -le "$before" ] || return 0
  done
  return 1
}

# Waits for the re-run's test job. False when the attempt is over without one,
# on several looks: right after the POST the run can still read as completed.
restarted() {
  local i over=0
  for ((i = 0; i < 24; i++)); do
    look
    absent || return 0
    if [ "$status" = completed ]; then over=$((over + 1)); else over=0; fi
    [ "$over" -lt 3 ] || return 1
    sleep "$poll"
  done
  quit "Run $run is going again but has not picked a runner yet. It reads the label when it does."
}

run=$(latest_run) || die "Listing the PR's runs failed."
[ -n "$run" ] || quit "No run for $SHA yet. It reads the label when it starts."

for ((i = 0; ; i++)); do
  look
  [ "$status" != completed ] || quit "Run $run is over, so there is nothing to move."
  case "$pick" in
    in_progress) ;;
    completed)
      if queued; then break; fi
      absent || quit "The test has already started on $runner, so it stays there."
      ;;
    *) quit "Run $run has not picked a runner yet. It reads the label when it does." ;;
  esac
  [ "$i" -lt 40 ] || die "Run $run picked a runner but its test job never showed up. Nothing was cancelled."
  sleep "$poll"
done

wanted=$(retry timeout 60 bash "$(dirname "$0")/darwin-test-runner.sh") ||
  die "Reading the PR's labels failed. The test stays queued on $runner."
[ -n "$wanted" ] || die "No runner is configured for this PR. The test stays queued on $runner."
[ "$wanted" != "$runner" ] || quit "The test is already queued on $runner."

if superseded; then quit "The PR has a newer run, which reads the label itself."; fi
look
queued || quit "The test is no longer queued, so it stays where it is."
from=$runner

trap '[ $? = 0 ] || echo "::error title=Test darwin/arm64::The test may be cancelled and not restarted. If so: gh run rerun $run --repo $GH_REPO"' EXIT

accepted=
cancel() { if post "runs/$run/cancel"; then accepted=1; fi; }
cancel
for ((i = 0; ; i++)); do
  look
  [ "$status" != completed ] || break
  if [ "$i" -ge 24 ]; then
    queued || [ -n "$accepted" ] || quit "The test started on $from before it could be cancelled, so it stays there."
    die "Run $run is still going after it was cancelled."
  fi
  # Only a queued test: one that started because no cancel got through is kept.
  if [ "$i" = 12 ] && queued; then cancel; fi
  sleep "$poll"
done
case "$test_end" in
  success | failure) quit "The test finished on $from before it could be cancelled." ;;
esac
if superseded; then quit "The PR has a newer run, which reads the label itself."; fi

# A job's id changes with every attempt; the last look has the current one.
rerun "jobs/$pick_id" || die "Re-running the runner pick failed."
if ! restarted; then
  if superseded; then quit "The PR has a newer run, which reads the label itself."; fi
  echo "::warning title=Test darwin/arm64::Re-running the runner pick did not bring the test back, so all of run $run is re-run."
  rerun "runs/$run" || die "Re-running run $run failed."
  restarted || die "Run $run was re-run and still has no test job."
fi
quit "Moved from $from to $runner."
