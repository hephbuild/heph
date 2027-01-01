#!/usr/bin/env bash
# Deletes the test files of `plugingo-e2e` that the `ci-go-smoke` nextest profile
# never runs, from the checkout of a CI job.
#
# The profile filters tests after cargo has compiled them. The darwin/arm64 job then
# links more than 15 test binaries and runs none, at close to a minute each.
#
# Cargo has no flag that leaves out one test binary. Naming all the others with
# `--test` is not the same build: it makes test harnesses of the examples that
# other tests load as plugins. But cargo finds a test binary by its file, so without
# the file the rest of the build is unchanged.
set -euo pipefail

if [ "${CI:-}" != true ]; then
  echo "go-smoke-only.sh deletes sources: it is only for a CI job" >&2
  exit 1
fi

# `binary_id(...)` is used only by that profile (`tests/root/ci_gate.rs` holds it).
keep=$(grep -oE 'binary_id\(plugingo-e2e::[a-z0-9_]+\)' .config/nextest.toml | sed 's/.*:://; s/)//')
for name in $keep; do
  if [ ! -f "crates/plugingo-e2e/tests/$name.rs" ]; then
    echo "the ci-go-smoke profile names $name, which plugingo-e2e does not have" >&2
    exit 1
  fi
done
[ -n "$keep" ] || { echo "the ci-go-smoke profile names no test binary" >&2; exit 1; }

for file in crates/plugingo-e2e/tests/*.rs; do
  name=$(basename "$file" .rs)
  if ! printf '%s\n' "$keep" | grep -qx "$name"; then rm "$file"; fi
done
echo "kept:"
printf "%s\n" "$keep"
