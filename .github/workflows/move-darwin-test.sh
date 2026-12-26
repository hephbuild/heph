#!/usr/bin/env bash
# Moves a pull request's queued `Test darwin/arm64` to the runner its labels ask
# for now. A test that has started is left alone, and so is everything else.
#
# A queued job's runner cannot be changed, so this cancels the PR's
# `test-darwin.yml` run and re-runs its `pick` job, which takes the test with it.
# A test that was cancelled and never re-run gets the second half alone.
#
# Environment: GH_TOKEN, GH_REPO, PR, SHA (the PR's head when the label changed),
# what darwin-test-runner.sh reads, POLL (seconds between two looks) and LIMIT
# (seconds for all of it).
#
# The functions below run inside `if` and `||`, where `set -e` is off: they
# check every call themselves.
set -euo pipefail

poll=${POLL:-10}
# More than the waits below add up to (27 minutes), and well under the job's
# timeout, which would end the script without a word.
limit=${LIMIT:-2100}
repo="repos/$GH_REPO"
url="${GITHUB_SERVER_URL:-https://github.com}/$GH_REPO/actions/runs"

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

# The PR's newest run for a commit.
latest_run() {
  read_api "$repo/actions/workflows/test-darwin.yml/runs?event=pull_request&head_sha=$1&per_page=100" \
    --jq "[.workflow_runs[] | select(any(.pull_requests[]; .number == $PR))] | max_by(.run_number).id // empty"
}

# Whether the PR has moved on to another commit or run, whose `pick` reads the
# labels itself. Re-running this one would cancel that one: same concurrency
# group. For the same commit, a lookup that finds no run at all proves nothing.
superseded() {
  head=$(read_api "$repo/pulls/$PR" --jq '.head.sha // empty') || die "Reading the PR failed."
  [ -n "$head" ] || die "The PR has no head commit."
  latest=$(latest_run "$head") || die "Listing the PR's runs failed."
  [ "$head" != "$SHA" ] || { [ -n "$latest" ] && [ "$latest" != "$run" ]; }
}

# Reads the run and its two jobs. `-` stands for what is not there.
look() {
  local line
  [ "$SECONDS" -lt "$limit" ] || die "Gave up after $((limit / 60)) minutes."
  line=$(read_api "$repo/actions/runs/$run" --jq '"\(.status) \(.run_attempt) \(.conclusion)"') ||
    die "Reading run $run failed."
  read -r status attempt end <<<"$line"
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
    if superseded; then quit "$newer"; fi
    if post "$1/rerun"; then return 0; fi
    sleep "$poll"
    look
    [ "$attempt" -le "$before" ] || return 0
  done
  return 1
}

# A push just before a re-run: the re-run cancelled the push's run, if that had
# started. Follows that one for as long as GitHub gives a cancelled run to end,
# and re-runs it if it was.
restore_newer() {
  local i
  [ -n "$latest" ] || quit "The PR has a newer commit, whose run reads the label when it starts."
  run=$latest SHA=$head
  for ((i = 0; i < 36; i++)); do
    look
    if [ "$status" = completed ]; then
      [ "$end" = cancelled ] || break
      rerun "runs/$run" || die "Re-running run $run failed."
      quit "The PR's newer run was cancelled by this move, and is going again: $url/$run"
    fi
    sleep "$poll"
  done
  quit "$newer"
}

# Waits for the re-run's test job. False when the attempt is over without one,
# on several looks: right after the POST the run can still read as completed.
# True with the test still absent when the pick is slow.
restarted() {
  local i over=0
  for ((i = 0; i < 24; i++)); do
    look
    absent || return 0
    if [ "$status" = completed ]; then over=$((over + 1)); else over=0; fi
    [ "$over" -lt 3 ] || return 1
    sleep "$poll"
  done
}

# Re-runs, and waits for the test. Whatever became of it, a newer run comes first.
bring_back() {
  local ok=0
  rerun "$1" || die "$2"
  restarted || ok=1
  if superseded; then restore_newer; fi
  return "$ok"
}

newer="The PR has a newer run, which reads the label itself."
run=$(latest_run "$SHA") || die "Listing the PR's runs failed."
[ -n "$run" ] || quit "No run for $SHA yet. It reads the label when it starts."

from=
for ((i = 0; ; i++)); do
  look
  if [ "$status" = completed ]; then
    [ "$test_end" = cancelled ] || quit "Run $run is over, so there is nothing to move."
    from="a cancelled run"
    break
  fi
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

if [ -z "$from" ]; then
  wanted=$(retry timeout 60 bash "$(dirname "$0")/darwin-test-runner.sh") ||
    die "Reading the PR's labels failed. The test stays queued on $runner."
  [ -n "$wanted" ] || die "No runner is configured for this PR. The test stays queued on $runner."
  [ "$wanted" != "$runner" ] || quit "The test is already queued on $runner."

  if superseded; then quit "$newer"; fi
  look
  queued || quit "The test is no longer queued, so it stays where it is."
fi

trap '[ $? = 0 ] || echo "::error title=Test darwin/arm64::The test may be cancelled and not restarted. If so: gh run rerun $run --repo $GH_REPO"' EXIT

if [ -z "$from" ]; then
  from=$runner
  accepted=
  cancel() { if post "runs/$run/cancel"; then accepted=1; fi; }
  cancel
  for ((i = 0; ; i++)); do
    look
    [ "$status" != completed ] || break
    # GitHub ends a cancelled run within 5 minutes.
    if [ "$i" -ge 36 ]; then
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
fi

# A job's id changes with every attempt; the last look has the current one.
if ! bring_back "jobs/$pick_id" "Re-running the runner pick failed."; then
  echo "::warning title=Test darwin/arm64::Re-running the runner pick did not bring the test back, so all of run $run is re-run."
  bring_back "runs/$run" "Re-running run $run failed." ||
    die "Run $run was re-run and still has no test job."
fi
if absent; then
  quit "Run $run is going again but has not picked a runner yet. It reads the label when it does: $url/$run"
fi
quit "Moved from $from to $runner: $url/$run"
