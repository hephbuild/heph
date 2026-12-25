#!/usr/bin/env bash
#
# Guard the plugin ABI version.
#
# The in-process stable-ABI plugin transport links a separately-compiled host
# and plugin at load time, so any drift in the shared layout is an ABI break.
# `ABI_SEMVER` (crates/plugin-abi/src/lib.rs) is the contract version. If a PR
# touches the ABI surface but leaves `ABI_SEMVER` unchanged, the host/plugin
# pair would mismatch at load and abort the plugin — so this fails the build.
#
# The full rules (what is a major vs minor bump) live in
# crates/plugin-stabby/ABI_VERSIONING.md. This script enforces the mechanical
# part: surface changed => version must move.
#
# Usage: scripts/abi-check.sh [base-ref] [head-ref]
#   base-ref defaults to origin/master (override in CI with the PR base).
#   head-ref defaults to HEAD (CI checks each layer of a stack by its branch).

set -euo pipefail

base_ref="${1:-origin/master}"
head_ref="${2:-HEAD}"
doc="crates/plugin-stabby/ABI_VERSIONING.md"

# The version constant and the native stabby surface. ANY content change to a
# hard-surface path requires a bump — it may alter vtable/struct layout, which
# is not something we can classify cheaply, so we conservatively force the bump
# and let the author pick major/minor per the doc.
version_file="crates/plugin-abi/src/lib.rs"
hard_paths=(
  "crates/plugin-stabby/src/abi.rs"
)
# stabby pins: a version change reshapes every type report -> hard ABI break.
stabby_pin_files=(
  "crates/plugin-stabby/Cargo.toml"
  "crates/plugin-sdk/Cargo.toml"
  "crates/plugin-go-cdylib/Cargo.toml"
)
# Cold-path wire messages: protobuf skips unknown fields, so a new field whose
# absence reads as the safe default is minor (a new *required* field is not —
# see ABI_VERSIONING.md). We warn
# (don't fail) so doc/comment proto edits stay quiet but real edits get a nudge.
soft_glob="proto/plugin/v1/"

# The build-event stream. Not a stabby vtable, but it crosses the same dlopen'd
# seam: every event is serde-JSON encoded to out-of-process hooks, and a plugin
# cdylib ships as its own artifact pinned independently of the binary — so
# host/plugin skew is reachable, and a skewed pair loads fine at dlopen and only
# breaks later. The decode path has no slack: a frame that fails to deserialize
# is treated as end-of-stream, silently truncating that hook's whole stream.
#
# Warn rather than force a bump: additive `#[serde(default)]` fields and new
# variants (absorbed by `Unknown`'s `#[serde(other)]`) are genuinely safe, and
# most edits here are those. What we cannot detect cheaply is the unsafe kind —
# retyping or removing a field — so the warning names it explicitly.
event_paths=(
  "crates/core/src/events.rs"
)

# The exec-runner frames (`PrepareRequest`, `RunnerRequest` and their replies)
# cross the seam as hand-encoded bytes, not protobuf: fields are read in order
# with no tag and no absent-field default, so there is no additive change here.
# A field added, removed, retyped or reordered is a break on its own — one side
# reads the other's frame short or long and either errors or silently drops the
# field (0.19.0 was the latter: a runner that never saw `tty`).
wire_paths=(
  "crates/execrunner/src/wire.rs"
)

# Resolve the merge-base so we compare only what this branch introduced, not
# unrelated commits that landed on the base since it forked.
if ! base_sha=$(git merge-base "$base_ref" "$head_ref" 2>/dev/null); then
  echo "abi-check: cannot resolve merge-base with '$base_ref'; skipping" >&2
  exit 0
fi

changed=$(git diff --name-only "$base_sha" "$head_ref")

matches() { # path, pattern...  -> true if path appears in $changed
  local p
  for p in "$@"; do
    grep -qxF "$p" <<<"$changed" && return 0
  done
  return 1
}

# Pull the ABI_SEMVER literal out of a given revision (empty if absent).
read_version() { # ref
  git show "$1:$version_file" 2>/dev/null \
    | sed -n 's/.*ABI_SEMVER[^"]*"\([^"]*\)".*/\1/p' \
    | head -n1
}

# Pull the stabby version pin out of a given revision (first match wins; all
# pins are kept in lockstep, so one is representative).
read_stabby() { # ref
  local f
  for f in "${stabby_pin_files[@]}"; do
    git show "$1:$f" 2>/dev/null \
      | sed -n 's/.*stabby[^0-9]*\([0-9][0-9.]*\).*/\1/p' \
      | head -n1 && return 0
  done
}

base_version=$(read_version "$base_sha")
head_version=$(read_version "$head_ref")
base_stabby=$(read_stabby "$base_sha")
head_stabby=$(read_stabby "$head_ref")

reasons=()
if matches "${hard_paths[@]}"; then
  reasons+=("native stabby surface changed (${hard_paths[*]})")
fi
if [ "$base_stabby" != "$head_stabby" ]; then
  reasons+=("stabby pin changed ($base_stabby -> $head_stabby)")
fi

# Pre-1.0 escape: an acknowledged intentional break (e.g. redefining the contract
# in place before any plugin is released) carries `ABI-BREAK-ACK` in a commit
# message on the branch. See ABI_VERSIONING.md.
ack=""
if git log --format='%B' "$base_sha..$head_ref" 2>/dev/null | grep -q 'ABI-BREAK-ACK'; then
  ack=1
fi

if [ ${#reasons[@]} -gt 0 ] && [ "$base_version" = "$head_version" ]; then
  if [ -n "$ack" ]; then
    echo "abi-check: ABI surface changed, ABI_SEMVER unchanged — ABI-BREAK-ACK present, allowing." >&2
  else
    echo "::error::ABI surface changed but ABI_SEMVER did not move ($head_version)" >&2
    echo "" >&2
    echo "abi-check: the plugin ABI changed and requires a version bump:" >&2
    for r in "${reasons[@]}"; do echo "  - $r" >&2; done
    echo "" >&2
    echo "Bump ABI_SEMVER in $version_file (currently \"$head_version\"), or — for an" >&2
    echo "intentional pre-1.0 redefine — add 'ABI-BREAK-ACK: <reason>' to a commit." >&2
    echo "Major vs minor: see $doc" >&2
    exit 1
  fi
elif [ ${#reasons[@]} -gt 0 ]; then
  echo "abi-check: ABI surface changed; ABI_SEMVER bumped $base_version -> $head_version. OK"
else
  echo "abi-check: no hard ABI surface change. OK"
fi

# Soft surface: any proto/plugin/v1 edit. Non-fatal — but a wire change needs a
# bump under the convention (see the doc): additive = patch; a break (a field
# made required, removed, retyped or its meaning changed) = minor AND raise
# MIN_PLUGIN_ABI to the new x.y.0. Only MIN_PLUGIN_ABI refuses an old plugin
# across a wire-only break — stabby cannot see it, and ABI-BREAK-ACK does not
# cover it.
if grep -q "^${soft_glob}" <<<"$changed"; then
  echo "::warning::proto/plugin/v1 changed — additive: bump ABI_SEMVER patch; a break: bump the minor AND raise MIN_PLUGIN_ABI (crates/plugin-abi/src/lib.rs) to the new x.y.0 — stabby cannot see a wire-only break (see $doc)" >&2
fi

# Exec-runner frames: see the note by `wire_paths`.
if matches "${wire_paths[@]}"; then
  echo "::warning::${wire_paths[*]} changed — these frames are hand-encoded bytes with no absent-field default, so any field change is a break: bump ABI_SEMVER's minor AND raise MIN_PLUGIN_ABI (crates/plugin-abi/src/lib.rs) to the new x.y.0 (see $doc)" >&2
fi

# Event stream: see the note by `event_paths`.
if matches "${event_paths[@]}"; then
  echo "::warning::${event_paths[*]} changed — the build-event stream is a live wire format to out-of-process hooks." >&2
  echo "  Safe: adding a field with #[serde(default)], or a new BuildEventKind variant." >&2
  echo "  NOT safe: changing or removing an existing field's type, or dropping Unknown's #[serde(other)]." >&2
  echo "  An undecodable event silently ends a skewed plugin's entire stream. See the module docs." >&2
fi
