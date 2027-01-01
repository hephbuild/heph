#!/usr/bin/env bash
# The cache of the CI jobs, in the Cloudflare R2 bucket that also holds kache's
# objects. It replaces actions/cache, whose 10 GB per repository was full: PR runs
# evicted master's entries. R2 has no such limit, and reading from it is free.
#
#   r2-cache.sh restore <name> <key>            unpack into $HOME; sets the output `hit`
#   r2-cache.sh save <name> <key> [--zstd] <path>...
#                                               pack paths relative to $HOME
#   r2-cache.sh get|put <object> <file>         one object
#   r2-cache.sh size <object>                   its size in bytes
#
# `hit` is `exact`, `latest` (no entry for the key, so the last one saved) or
# `none`. Objects are `ci-cache/v1/<name>/<key>`, and `<name>/latest` holds the
# last key saved.
#
# Only `restore` and `save` are for a job to call directly. They never fail it: a
# cache that is down, damaged or unreadable costs time, and the job does the work
# itself. Without R2_SECRET, as on a fork's PR, both do nothing.
#
# Unlike GitHub's cache, the bucket does not isolate branches: whoever holds the
# secret can write any entry. So every `save` step has a condition on master, which
# `tests/root/r2_cache.rs` holds. Nothing here deletes an entry; a lifecycle rule
# of the bucket does (see CLAUDE.md, "CI caches").
#
# `--zstd` is only for an entry that no macOS job reads: its tar needs a `zstd`
# program for it, which a runner may not have.
#
# It must run in bash 3.2, which is what macOS has.
set -euo pipefail

endpoint="${R2_ENDPOINT:-https://b9d7099532d2613531d6f54b60211d0c.r2.cloudflarestorage.com}"
bucket="${R2_BUCKET:-heph-sscache}"
key_id="${R2_KEY_ID:-47bb1ffef0f93339c11fa28d7540fc3c}"
prefix="ci-cache/v1"
# Ranges that download at the same time. One connection does not fill the link of
# a runner.
parts=8

warn() { echo "::warning title=R2 cache::$*" >&2; }

# The secret goes in through stdin, so that it is not in the process list. A
# transfer that stays under 100 kB/s for 20 seconds fails instead of holding the job.
r2() {
  printf 'user = "%s:%s"\n' "$key_id" "$R2_SECRET" |
    curl --config - --silent --show-error --fail --aws-sigv4 "aws:amz:auto:s3" \
      --header "x-amz-content-sha256: UNSIGNED-PAYLOAD" \
      --connect-timeout 10 --speed-limit 100000 --speed-time 20 --retry 2 "$@"
}

url() { echo "$endpoint/$bucket/$prefix/$1"; }

# header <name> <headers>
header() { printf '%s\n' "$2" | tr -d '\r' | awk -F': ' -v n="$1" 'tolower($1) == n {print $2}'; }

size() {
  local head
  head=$(r2 --head "$(url "$1")" 2>/dev/null) || return 1
  header content-length "$head"
}

get() {
  local object="$1" file="$2" head bytes etag step i from to pids="" failed=0
  head=$(r2 --head "$(url "$object")" 2>/dev/null) || return 1
  bytes=$(header content-length "$head")
  etag=$(header etag "$head")
  step=$((bytes / parts + 1))
  i=0
  while [ "$i" -lt "$parts" ] && [ $((i * step)) -lt "$bytes" ]; do
    from=$((i * step))
    to=$((from + step - 1))
    # If-Match: another job can replace the object between two ranges.
    r2 --range "$from-$to" --header "If-Match: $etag" --output "$file.$i" "$(url "$object")" &
    pids="$pids $!"
    i=$((i + 1))
  done
  for pid in $pids; do wait "$pid" || failed=1; done
  : > "$file"
  i=0
  while [ -e "$file.$i" ]; do
    cat "$file.$i" >> "$file"
    rm "$file.$i"
    i=$((i + 1))
  done
  [ "$failed" = 0 ] && [ "$(wc -c < "$file")" -eq "$bytes" ]
}

put() { r2 --upload-file "$2" --output /dev/null "$(url "$1")"; }

# What `latest` names, or nothing.
latest() { r2 "$(url "$1/latest")" 2>/dev/null || true; }

point_latest() {
  local file
  file=$(mktemp)
  printf '%s' "$2" > "$file"
  put "$1/latest" "$file"
  rm "$file"
}

restore() {
  local name="$1" key="$2" hit=none found file
  if [ -n "${R2_SECRET:-}" ]; then
    file="$(mktemp -d)/archive"
    if get "$name/$key" "$file"; then
      hit=exact
    else
      found=$(latest "$name")
      if [ -n "$found" ] && get "$name/$found" "$file"; then hit=latest; fi
    fi
    if [ "$hit" != none ] && ! tar -xf "$file" -C "$HOME"; then
      warn "$name/$key did not unpack"
      hit=none
    fi
    rm -rf "$(dirname "$file")"
  fi
  echo "$name: $hit"
  echo "hit=$hit" >> "${GITHUB_OUTPUT:-/dev/null}"
}

save() {
  local name="$1" key="$2" file
  shift 2
  [ -n "${R2_SECRET:-}" ] || return 0
  # Jobs of one run miss together, and the first to finish saves for all.
  if size "$name/$key" > /dev/null; then
    echo "$name: another job saved this key"
    return 0
  fi
  file="$(mktemp -d)/archive"
  if tar -cf "$file" -C "$HOME" "$@" && put "$name/$key" "$file" && point_latest "$name" "$key"; then
    echo "$name: saved $(wc -c < "$file") bytes"
  else
    warn "$name/$key was not saved"
  fi
  rm -rf "$(dirname "$file")"
}

command="$1"
shift
case "$command" in
  restore | save | get | put | size | latest | point_latest) "$command" "$@" ;;
  *)
    echo "r2-cache.sh: unknown command '$command'" >&2
    exit 2
    ;;
esac
