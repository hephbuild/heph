#!/usr/bin/env bash
# Prints the runner a pull request's `Test darwin/arm64` belongs on, from the
# labels the PR has now:
#   macos-latest               a fork's PR, whatever its labels
#   $MACOS_RUNNER_PREMIUM_TEST a PR labelled `ci/premium-mac-runner-test`
#   $MACOS_RUNNER              any other
# An unset premium variable falls back to MACOS_RUNNER, with a warning.
#
# Used by `test-darwin.yml` to pick and by `move-darwin-test.sh` to compare, so
# the two cannot disagree. Fails when the labels cannot be read: the caller
# decides whether a guess will do.
#
# Environment: GH_TOKEN, GH_REPO, PR, SAME_REPO, MACOS_RUNNER,
# MACOS_RUNNER_PREMIUM_TEST. Warnings go to stderr, where Actions reads them too.
set -euo pipefail

if [ "$SAME_REPO" != "true" ]; then
  echo macos-latest
  exit 0
fi

labels=$(timeout 30 gh api "repos/$GH_REPO/pulls/$PR" --jq '.labels[].name')
var=MACOS_RUNNER
if grep -qxF ci/premium-mac-runner-test <<<"$labels"; then
  var=MACOS_RUNNER_PREMIUM_TEST
fi
runner="${!var}"
if [ -z "$runner" ]; then
  runner="$MACOS_RUNNER"
  echo "::warning title=macOS runner::The repository variable $var is not set, so Test darwin/arm64 uses MACOS_RUNNER ('$runner'). If that is unset too, the job cannot start." >&2
fi
echo "$runner"
