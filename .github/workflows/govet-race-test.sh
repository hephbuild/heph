#!/usr/bin/env bash
# heph-govet's tests under -race, in three groups at once.
#
# They run one after another within a `go test`, and most of them wait on a
# heph-govet subprocess, so one run left most of the runner idle for 6 minutes.
# The groups hold about a third of the time each. The last one is "everything
# the other two do not name", so a new test always runs somewhere.
#
# Run from tools/heph-govet.
set -euo pipefail

# Anything about std's facts (they share one build of them), and the types test.
std='^(TestStdFacts.*|TestImportedTypesAreAsDeclared)$'
# The tests that repeat a lint to compare its output, and the slow parity one.
repeat='^(TestGosecsOrderIsDeterministic|TestRevivesTieOnALineIsDeterministic|TestGosecReadsTheDeclaredGoVersion|TestFormatMatchesGolangciFormatters|TestFactsOnly.*)$'

# Compile once: three `go test` on a cold cache would each compile everything.
go list -race -test -export -deps ./... > /dev/null

logs=$(mktemp -d)
trap 'rm -rf "$logs"' EXIT

go test -race -run "$std" . > "$logs/std" 2>&1 &
std_pid=$!
go test -race -run "$repeat" . > "$logs/repeat" 2>&1 &
repeat_pid=$!
go test -race -skip "$std|$repeat" ./... > "$logs/rest" 2>&1 &
rest_pid=$!

status=0
wait "$std_pid" || status=1
wait "$repeat_pid" || status=1
wait "$rest_pid" || status=1
for group in std repeat rest; do
  echo "== $group"
  cat "$logs/$group"
done
exit "$status"
