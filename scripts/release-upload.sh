#!/usr/bin/env bash
# Uploads files to the release VERSION of REPO: `scripts/release-upload.sh [--complete] FILE...`.
# With `--complete` they are its last, and the release is marked as complete.
#
# A complete release never changes: others have the hashes of its files (a plugin's manifest,
# `crates/bin-e2e/fixtures/plugins.lock`), and a build that runs again has other bytes. So a job that
# is re-run uploads nothing then, and passes. Into a partial release it uploads again, over what the
# failed attempt left.
#
# The mark is looked up here, right before the upload, and not once per run: re-running one job
# doesn't run the job that creates the release.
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
