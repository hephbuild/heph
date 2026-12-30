#!/usr/bin/env bash
#
# Fails when this checkout changes a part of the plugin protocol that is merged.
#
# Plugins that people have built rely on every number on `origin/master`, forever. Nothing in the
# tree itself can hold that: whoever edits the schema can edit the ledger and the goldens with it.
# So this compares with the merge base of `origin/master`, never with a PR's own base: a break in a
# lower layer of a stack is one here too, and a number that is not merged yet may still change.
#
# What is held, and what an exception lifts: `tools/protogen/src/frozen.rs`.
#
# Usage: scripts/protocol-frozen.sh [--changed] [base-ref]
#   --changed  only prints `changed=true` or `changed=false`: whether there is anything to check, or
#              the gate itself is another one. Needs git alone, so that CI can ask before it sets up
#              a toolchain.
#   base-ref   defaults to origin/master.
#   PROTOGEN   a built `protogen` to use in place of `cargo run`.

set -euo pipefail

fail() {
  echo "protocol-frozen: $1" >&2
  if [ -n "${GITHUB_ACTIONS:-}" ]; then echo "::error title=Plugin protocol::$1" >&2; fi
  exit 1
}

only_changed=""
if [ "${1:-}" = "--changed" ]; then
  only_changed=1
  shift
fi
base_ref="${1:-origin/master}"

root=$(git rev-parse --show-toplevel) || fail "this is no git checkout"
cd "$root"

# With a part of the history there may be a wrong merge base, or none. Neither may pass.
[ "$(git rev-parse --is-shallow-repository)" = "false" ] ||
  fail "this clone is shallow, so nothing says what is merged; run \`git fetch --unshallow origin\`"
git rev-parse --verify --quiet "$base_ref^{commit}" >/dev/null ||
  fail "there is no \`$base_ref\` here, so nothing says what is merged; run \`git fetch origin\`"
base=$(git merge-base "$base_ref" HEAD) ||
  fail "\`$base_ref\` and this branch have no commit in common, so nothing says what is merged"

if [ -n "$only_changed" ]; then
  # What is held, and the gate itself; `protocol-frozen.test.sh` asks this in every case that is
  # refused, so that a file cannot be held and forgotten here. A failing `git diff` says `true`.
  if git diff --quiet "$base" -- proto/protocol buf.yaml ':(glob)crates/plugin-abi/*' \
    crates/plugin-abi/include crates/plugin-abi/protocol crates/plugin-abi/src/revs \
    crates/plugin-abi/src/ledger.rs crates/plugin-test-fixture/tests/conformance/recorded \
    ':(glob)crates/plugin-runtime/tests/old_sources/number_*' \
    crates/bin-e2e/fixtures ':(glob)crates/**/transcripts/**' tools/protogen \
    ':(glob)scripts/protocol-frozen*'; then
    echo "changed=false"
  else
    echo "changed=true"
  fi
  exit 0
fi

# In two steps: a failing git must not read as "nothing is merged".
ledger=$(git ls-tree --name-only "$base" -- crates/plugin-abi/protocol/ledger.txt) ||
  fail "\`git ls-tree\` of the merge base failed"
if [ -z "$ledger" ]; then
  echo "protocol-frozen: $base_ref has no plugin protocol yet, so there is nothing to compare with"
  exit 0
fi

tmp=$(mktemp -d)
trap 'rm -rf "$tmp"' EXIT
GIT_INDEX_FILE="$tmp/index" git read-tree "$base"
GIT_INDEX_FILE="$tmp/index" git checkout-index --all --prefix="$tmp/master/"

if [ -n "${PROTOGEN:-}" ]; then
  "$PROTOGEN" frozen "$tmp/master"
else
  cargo run --quiet -p protogen -- frozen "$tmp/master"
fi
echo "protocol-frozen: nothing that is merged was changed (compared with ${base:0:12})"
