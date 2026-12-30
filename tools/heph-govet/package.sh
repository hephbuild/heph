#!/usr/bin/env bash
# Build heph-govet for one platform as the go plugin ships it, a directory:
#
#   <out>/govet_<os>_<arch>/{heph-govet,LICENSE,THIRD_PARTY_NOTICES,source.tar.gz}
#
#   package.sh <out> [<os> <arch>]    # this machine's platform by default
#
# heph-govet is GPL-3.0-only (README.md), so its license, the notices of every
# module it links and its source go wherever the binary goes.
#
# The key of every lint and format target holds all of these bytes. So the same
# tree has to give the same ones, in any checkout and at any commit: nothing here
# may name a commit, a version, a date or a path of this machine.
set -euo pipefail

mkdir -p "${1:?usage: package.sh <out> [<os> <arch>]}"
out="$(cd "$1" && pwd)"
cd "$(dirname "${BASH_SOURCE[0]}")"
os="${2:-$(go env GOHOSTOS)}"
arch="${3:-$(go env GOHOSTARCH)}"
dir="$out/govet_${os}_${arch}"
rm -rf "$dir"
mkdir -p "$dir"

# -trimpath (D15): no path of the build host in the binary. heph-govet then has
# no GOROOT of its own, and the linters that read one get heph's staged Go.
CGO_ENABLED=0 GOFLAGS='' GOOS="$os" GOARCH="$arch" \
  go build -trimpath -buildvcs=false -ldflags='-s -w' -o "$dir/heph-govet" .
cp LICENSE THIRD_PARTY_NOTICES "$dir/"
# The committed source, not what is edited here. A tree, not a commit, whose id
# git would write into the archive. git sorts the names and writes root as their
# owner; gzip's -n leaves out the time. From the root of the repository: git only
# archives what is under the directory it runs in.
git -C ../.. -c tar.umask=0022 archive --format=tar --prefix=heph-govet/ \
  --mtime='1970-01-01 00:00:00 +0000' HEAD:tools/heph-govet |
  gzip -9n > "$dir/source.tar.gz"
echo "$dir"
