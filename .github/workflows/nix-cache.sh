#!/usr/bin/env bash
# The Nix store of a CI job, and the devenv shell evaluated in it, in R2.
#
#   nix-cache.sh restore <key>     sets the output `hit`, like r2-cache.sh
#   nix-cache.sh save <key>        from a job whose `devenv shell` has run
#
# An entry is one tar of:
#   store/      every path of the store, as a Nix binary cache in a folder. Nix
#               itself reads and writes it, so it checks every hash and registers
#               every path. An unpacked tar of /nix/store could do neither: a
#               damaged one left paths that were registered but not valid.
#   shell.tar   `.devenv`, which holds the evaluation of the shell. Without it, the
#               first `devenv shell` of a job downloads and unpacks nixpkgs twice
#               to evaluate what the last job did (30 to 55 seconds).
#   devenv      the store path of devenv. Installing that path needs no nixpkgs,
#               where `nixpkgs#devenv` unpacks all of it (20 seconds).
#   workspace   the checkout that `.devenv` belongs to. It holds absolute paths.
#
# `.devenv` and `devenv` are only for an exact match of the key. After a change of
# the shell, the store of the last entry still saves most of the downloads.
#
# Like r2-cache.sh, this never fails the job, and runs in bash 3.2.
set -euo pipefail

here=$(cd "$(dirname "$0")" && pwd)
r2="$here/r2-cache.sh"
name="nix-$(uname -s)-$(uname -m)"
# Where `restore` leaves the store path of devenv for the next step.
devenv_path="${RUNNER_TEMP:-/tmp}/devenv-path"
# A store grows with each change of the shell, because master starts from the last
# entry. Above this size it starts from nothing.
max_carried=3000000000

warn() { echo "::warning title=Nix cache::$*" >&2; }

# unpack <object>
unpack() {
  if "$r2" get "$1" "$tmp/archive" &&
    tar -xf "$tmp/archive" -C "$tmp" && rm "$tmp/archive" &&
    nix copy --extra-experimental-features nix-command --all --no-check-sigs --from "file://$tmp/store"; then
    return 0
  fi
  rm -rf "$tmp/archive" "$tmp/store"
  return 1
}

restore() {
  local key="$1" hit=none found bytes
  rm -f "$devenv_path"
  if [ -n "${R2_SECRET:-}" ]; then
    if unpack "$name/$key"; then
      hit=exact
      if [ "$(cat "$tmp/workspace")" = "$PWD" ]; then tar -xf "$tmp/shell.tar"; fi
      cp "$tmp/devenv" "$devenv_path"
    else
      found=$("$r2" latest "$name")
      bytes=$("$r2" size "$name/$found" || echo 0)
      if [ "${GITHUB_REF:-}" = refs/heads/master ] && [ "$bytes" -gt "$max_carried" ]; then
        echo "the last store has $bytes bytes: starting from an empty one"
      elif [ -n "$found" ] && unpack "$name/$found"; then
        hit=latest
      fi
    fi
  fi
  echo "$name: $hit"
  echo "hit=$hit" >> "${GITHUB_OUTPUT:-/dev/null}"
}

save() {
  local key="$1" bin
  [ -n "${R2_SECRET:-}" ] || return 0
  if "$r2" size "$name/$key" > /dev/null; then
    echo "$name: another job saved this key"
    return 0
  fi
  bin=$(command -v devenv)
  bin=$(readlink -f "$bin")
  printf '%s' "${bin%/bin/*}" > "$tmp/devenv"
  printf '%s' "$PWD" > "$tmp/workspace"
  if nix copy --extra-experimental-features nix-command --all --to "file://$tmp/store?compression=zstd&parallel-compression=true" &&
    tar -cf "$tmp/shell.tar" .devenv &&
    tar -cf "$tmp/archive" -C "$tmp" store shell.tar devenv workspace &&
    "$r2" put "$name/$key" "$tmp/archive" && "$r2" point_latest "$name" "$key"; then
    echo "$name: saved $(wc -c < "$tmp/archive") bytes"
  else
    warn "$name/$key was not saved"
  fi
}

tmp=$(mktemp -d)
trap 'rm -rf "$tmp"' EXIT
"$@"
