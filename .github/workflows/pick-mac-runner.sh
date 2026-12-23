#!/usr/bin/env bash
# Picks the runner of each macOS job named on the command line, and writes
# `<job>=<runs-on, as JSON>` to $GITHUB_OUTPUT. See docs/CI_MAC_RUNNER.md.
#
#   pick-mac-runner.sh build lint test
#
# GitHub's runners come first. A job goes to our own Mac only when GitHub has no
# room for it and one of our runners is idle. GitHub has no room when:
#   - the account's concurrent macOS jobs are used up, or
#   - a macOS job has waited longer than STUCK_AFTER seconds, whatever the
#     count: GitHub itself is out of Macs.
#
# GitHub never moves a queued job to another runner, so this is a prediction,
# made once per job just before it queues.
#
# Anything unexpected (no token, an API error) means GitHub's runner. The exit
# code is always 0: a wrong pick costs time, a failed pick would cost the run.
#
# Reads: EVENT, HEAD_REPO, REPO, SELF_HOSTED (our runner's label), HOSTED,
# GH_TOKEN (the job's own), RUNNER_TOKEN (may list the organization's runners).
set -uo pipefail

# The free plan's limit, shared by the whole organization.
MAX_HOSTED=5
STUCK_AFTER=120

hosted=$(jq -cn --arg label "$HOSTED" '$label')
own=$(jq -cn --arg label "$SELF_HOSTED" '["self-hosted", "macOS", "ARM64", $label]')

# First, so that whatever happens below every job has a runner. The last value
# written for a key is the one Actions uses.
for job in "$@"; do
  echo "$job=$hosted" >> "$GITHUB_OUTPUT"
done

use_hosted() {
  echo "$* on $hosted: $reason"
  exit 0
}

# A fork's code never runs on our Mac.
if [ "$EVENT" != "push" ] && [ "$HEAD_REPO" != "$REPO" ]; then
  reason="this pull request comes from a fork" use_hosted "$@"
fi
if [ -z "$SELF_HOSTED" ] || [ -z "$RUNNER_TOKEN" ]; then
  reason="SELF_HOSTED_MAC_RUNNER or RUNNER_TOKEN is not set" use_hosted "$@"
fi

# Every unfinished job of the repository, one JSON object per line.
unfinished_jobs() {
  local status runs id
  for status in queued in_progress; do
    runs=$(gh api "repos/$REPO/actions/runs?status=$status&per_page=100") || return 1
    for id in $(jq -r '.workflow_runs[].id' <<< "$runs"); do
      gh api "repos/$REPO/actions/runs/$id/jobs?per_page=100" || return 1
    done
  done | jq -c '.jobs[] | select(.status == "queued" or .status == "in_progress")'
}

if ! jobs=$(unfinished_jobs) ||
  ! runners=$(GH_TOKEN="$RUNNER_TOKEN" gh api "orgs/${REPO%%/*}/actions/runners?per_page=100"); then
  echo "::warning title=macOS runner::could not read GitHub's queue or our runners; using $hosted"
  reason="the lookup failed" use_hosted "$@"
fi

# How many more jobs GitHub can start now.
room=$(jq -s --argjson max "$MAX_HOSTED" --argjson stuck "$STUCK_AFTER" '
  # A run that changes status between the two listings is in both.
  unique_by(.id)
  | map(select(any(.labels[]; startswith("macos-"))))
  | if any(.[]; .status == "queued" and (now - (.created_at | fromdate)) > $stuck)
    then 0
    else [$max - length, 0] | max
    end' <<< "$jobs") || room=$MAX_HOSTED

# Our idle runners, less the jobs already on their way to them.
idle=$(jq --argjson own "$own" --slurpfile jobs <(printf '%s\n' "$jobs") '
  ([.runners[]
    | select(.status == "online" and (.busy | not))
    | select($own - [.labels[].name] == [])] | length)
  - ($jobs | unique_by(.id)
    | map(select(.status == "queued" and ($own - .labels == []))) | length)
  ' <<< "$runners") || idle=0

echo "GitHub can start $room more macOS jobs; $idle of our runners are idle"
for job in "$@"; do
  if [ "$room" -gt 0 ]; then
    room=$((room - 1))
    echo "$job on $hosted"
  elif [ "$idle" -gt 0 ]; then
    idle=$((idle - 1))
    echo "$job=$own" >> "$GITHUB_OUTPUT"
    echo "::notice title=macOS runner::$job runs on our own Mac: GitHub has no room for it"
  else
    echo "$job on $hosted: GitHub is full, and so are our runners"
  fi
done
exit 0
