#!/usr/bin/env bash
# Set the mtime of every tracked file and directory under $1 from its git object
# id. The same content gets the same mtime in every checkout, and other content
# gets another one.
#
# `go test` reuses a result only if the files the test opened kept their size
# and mtime. A checkout stamps everything "now". Without this script, a restored
# cache holds no usable result for a test that opens a file of its module.
# A directory's id covers everything below it, so a test that only looked at the
# module's directory still runs again when any file in it changes.
#
# For a clean checkout: it stamps what HEAD holds, not local edits.
set -euo pipefail

dir="${1:?usage: content-mtimes.sh <directory>}"
cd "$(git rev-parse --show-toplevel)"

git ls-tree -r -t HEAD "$dir" | while IFS=$'\t' read -r meta path; do
  # `-t` lists the parents of $dir as well. Stamp only $dir and what is below it.
  case "$path" in "$dir" | "$dir"/*) ;; *) continue ;; esac
  id="${meta##* }"
  # 28 bits of the id, as seconds from 2001. That is always in the past, which
  # `go test` needs: it reuses no result that read a file under 2 seconds old.
  touch -d "@$((1000000000 + 16#${id:0:7}))" "$path"
done
