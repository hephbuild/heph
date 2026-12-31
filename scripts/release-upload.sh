#!/usr/bin/env bash
# Uploads files to the release VERSION of REPO: `scripts/release-upload.sh [--complete] FILE...`.
# With `--complete` they are its last files, and the script marks the release as complete.
#
# A complete release never changes. A plugin's manifest and `crates/bin-e2e/fixtures/plugins.lock`
# hold the hashes of its files, and a build that runs again gives other bytes. So a job that is
# re-run after the release is complete uploads nothing, and passes. If the release is partial, the
# job uploads again and replaces what the failed attempt left.
#
# The script looks for the mark right before each upload. The job that creates the release can't do
# it once for the whole run, because re-running one job doesn't run that job again.
set -euo pipefail

COMPLETE="Status: complete."

last=
if [ "$1" = "--complete" ]; then
  last=1
  shift
fi

notes="$(gh release view "$VERSION" -R "$REPO" --json body --jq .body | tr -d '\r')"
if grep -qxF "$COMPLETE" <<<"$notes"; then
  echo "::warning title=Nothing uploaded::$VERSION is complete, and its files are never replaced. This re-run's files are not published."
  exit 0
fi

gh release upload "$VERSION" -R "$REPO" --clobber "$@"
if [ -n "$last" ]; then
  gh release edit "$VERSION" -R "$REPO" \
    --notes "$(printf 'Artifacts automatically published from source-repo (rust).\n\n%s' "$COMPLETE")"
fi
