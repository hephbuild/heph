#!/usr/bin/env bash
# Whether HEAD changed one of `paths.txt` (git pathspecs) since it left `$1`.
# Prints `c_layer=false` if not, and `c_layer=true` if so or if git can't tell:
# a shallow clone, or no common commit. By hand: `tools/c-layer/changed.sh origin/master`
set -f
cd "$(dirname "$0")/../.." || exit

# Without renames, a file moved off the list counts too.
if changed=$(git diff --name-only --no-renames "${1:?}...HEAD" -- $(cat tools/c-layer/paths.txt)) &&
  [ -z "$changed" ]; then
  echo c_layer=false
else
  echo "${changed:-git cannot compare HEAD with $1}" >&2
  echo c_layer=true
fi
