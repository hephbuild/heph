#!/usr/bin/env bash
#
# Tests of scripts/protocol-frozen.sh, on small git repositories with a copy of the real protocol.
# Needs what the dev shell provides: cargo, buf, git. Reaches no network.
#
# Usage: scripts/protocol-frozen.test.sh

set -euo pipefail
# bash 5.2 gives `&` a meaning in `${text/old/new}`, which older ones do not have.
shopt -u patsub_replacement 2>/dev/null || true

checkout=$(cd "$(dirname "$0")/.." && pwd)
cd "$checkout"
cargo build --quiet -p protogen
target=$(cargo metadata --format-version 1 --no-deps | sed 's/.*"target_directory":"\([^"]*\)".*/\1/')
export PROTOGEN="$target/debug/protogen"
unset GITHUB_ACTIONS

tmp=$(mktemp -d)
trap 'rm -rf "$tmp"' EXIT
export GIT_CONFIG_GLOBAL=/dev/null GIT_CONFIG_SYSTEM=/dev/null
export GIT_AUTHOR_NAME=t GIT_AUTHOR_EMAIL=t@example.com GIT_COMMITTER_NAME=t GIT_COMMITTER_EMAIL=t@example.com

abi=crates/plugin-abi
ledger=$abi/protocol/ledger.txt
records=proto/protocol/records.proto
hello=proto/protocol/hello.proto
transcript=crates/plugin-test-fixture/tests/transcripts/r1/slice.json
pins=crates/bin-e2e/fixtures/plugins.lock
recorded=crates/plugin-test-fixture/tests/conformance/recorded
old_sources=crates/plugin-runtime/tests/old_sources
ran=0

commit() { git add -A && git commit -q --allow-empty -m "${1:-a change}"; }
merge() { git update-ref refs/remotes/origin/master HEAD; }

# swap FILE OLD NEW: replaces the first OLD, which has to be there.
swap() {
  local text
  text=$(cat "$1" && printf x)
  case "$text" in
    *"$2"*) ;;
    *) echo "$1 has no \`$2\`" >&2; exit 1 ;;
  esac
  text=${text/"$2"/$3}
  printf %s "${text%x}" >"$1"
}

# A branch of its own off what is merged.
branch() { git checkout -q -f -B "$1" origin/master && git clean -q -f -d; }

run() { status=0; out=$(scripts/protocol-frozen.sh 2>&1) || status=$?; }

passes() {
  ran=$((ran + 1))
  run
  if [ "$status" != 0 ]; then printf 'FAIL: %s: was refused\n%s\n' "$1" "$out"; exit 1; fi
}

# fails NAME WORDS...: exits 1 and says each of the words; and CI would have run it.
fails() {
  local name=$1 words
  shift
  ran=$((ran + 1))
  run
  if [ "$status" != 1 ]; then printf 'FAIL: %s: exit %s\n%s\n' "$name" "$status" "$out"; exit 1; fi
  for words in "$@"; do
    case "$out" in
      *"$words"*) ;;
      *) printf 'FAIL: %s: does not say `%s`\n%s\n' "$name" "$words" "$out"; exit 1 ;;
    esac
  done
  ci_runs || { echo "FAIL: $name: the filter \`protocol\` in heph.yml takes no file that changed"; exit 1; }
}

# The filter by which CI decides whether to run the script. git's `:(glob)` reads its patterns as
# the action does (`filters` in tests/root/ci_gate.rs).
filter=()
while IFS= read -r path; do filter+=(":(glob)$path"); done < <(
  sed -n '/^ *protocol:$/,/^ *[^ -]/s/^ *- //p' .github/workflows/heph.yml
)
[ "${#filter[@]}" -gt 0 ] || { echo "heph.yml has no filter \`protocol\`"; exit 1; }

# Whether the filter takes a file that changed since master.
ci_runs() {
  local code=0
  git diff --quiet "$(git merge-base origin/master HEAD)" -- "${filter[@]}" || code=$?
  [ "$code" = 1 ]
}

# The next number: a field that a plugin may send with a hint, under a feature of heph's.
newest=$(sed -n 's/^\([0-9][0-9]*\) .*/\1/p' $ledger | tail -n 1)
next=$((newest + 1))
next_lines=tools/protogen/tests/number-$next.lines
next_vectors=$(printf 'r%04d.vectors' "$next")
add_next() {
  swap proto/protocol/error.proto '  string text = 2;
}' '  string text = 2;
  uint32 rank = 3 [(heph.feature) = "hint.rank"];
}'
  cat >>proto/protocol/features.proto <<EOF
option (heph.declare) = {
  name: "hint.rank"
  since: $next
  side: HEPH
  absent: {
    drop: {old_meaning: "hints are shown in the order they came in"}
  }
  effect: "hints are not sorted"
};
EOF
  echo "$next 0000000000000000 a rank for hints" >>$ledger
  echo 'provides hint.rank' >>$abi/protocol/heph.txt
  "$PROTOGEN" seal
}

mkdir "$tmp/repo" "$tmp/files"
tar -cf - buf.yaml proto/protocol $abi/include $abi/protocol $abi/src/revs \
  tools/protogen/tests/number-*.lines tools/protogen/tests/toy/toy.lines scripts/protocol-frozen.sh |
  tar -xf - -C "$tmp/files"
cd "$tmp/repo"
git init -q -b master

# Before the first merge.
echo heph >README && commit "no protocol yet"
merge
git checkout -q -b first
mkdir -p "$(dirname $transcript)" "$(dirname $pins)" $recorded $old_sources
cp -R "$tmp/files/." .
echo 'mod number_1;' >$old_sources/mod.rs
echo 'fn build() {}' >$old_sources/number_1.rs
echo '{"plain": {}}' >$old_sources/number_1.json
printf '{"sent": 1}\n' | tee $transcript >$recorded/hooks.json
for n in $(seq "$newest"); do echo "r$n https://example.com/r$n.tar sha256=00"; done >$pins
commit "every number there is"
passes "nothing is merged yet"
case "$out" in *"nothing to compare with"*) ;; *) echo "FAIL: does not say that nothing is merged: $out"; exit 1 ;; esac
swap $records '  bytes source = 2;' '  string source = 2;'
"$PROTOGEN" seal
commit
passes "a number that is not merged changes"
git reset -q --hard HEAD~1
merge

# Every number there is, is merged.
branch same && passes "nothing changed"
mkdir -p $abi/src/link crates/bin-e2e/tests
touch $abi/src/link/mod.rs crates/bin-e2e/tests/cli.rs && commit
if ci_runs; then echo "FAIL: the filter in heph.yml takes code that nothing holds"; exit 1; fi

branch definition
swap $records '  bytes source = 2;' '  string source = 2;' && commit
fails "a merged definition" "proto/protocol/records.proto:" "number 1 is merged" "was \`field InputEntry.2 " "instead:" "next number"

branch both
swap $records '  bytes source = 2;' '  string source = 2;'
# What `seal` would do if it did not look at origin/master.
git update-ref refs/remotes/origin/master master
"$PROTOGEN" seal
git update-ref refs/remotes/origin/master first
commit
"$PROTOGEN" check # every other check of the tree passes
fails "a definition and its ledger" "$ledger:1: the line of a merged number" "number-1.lines:" "was \`field InputEntry.2 "

branch joins
swap $records '  bytes source = 2;' '  bytes source = 2;
  uint32 mode = 9;' && commit
fails "an element without a feature" "nothing joins it: \`field InputEntry.9 "

branch gone
swap $records '  bytes source = 2;' '' && commit
fails "a definition that is gone" "records.proto:" "(on master)" "\`field InputEntry.2 "

branch digest
swap $ledger '1 ' '1 0' && swap $ledger ' the' 'the' && commit
fails "a digest" "$ledger:1:"

branch title
swap $ledger 'the first protocol' 'another title' && commit
fails "a title" "$ledger:1:"

branch vectors
swap $abi/protocol/agree.vectors 'refuse 1' 'refuse 2' && commit
fails "the handshake's vectors" "agree.vectors:" "how two hellos agree"
branch feature_line
swap $abi/protocol/agree.vectors 'feature 1 plugin source
' 'feature 1 plugin source
feature 1 plugin another
' && commit
passes "a feature line of the vectors"

branch line
swap $abi/protocol/heph.txt 'provides plugin.assets
' '' && commit
fails "a feature heph no longer has" "protocol/heph.txt:" "\`provides plugin.assets\` is gone"
branch needs
echo 'needs driver' >>$abi/protocol/heph.txt && commit
fails "heph asks for more" "protocol/heph.txt:" "\`needs driver\` is new"

branch lower
swap $abi/protocol/limits.txt 'GROUP_MAX_BYTES 128 ' 'GROUP_MAX_BYTES 64 ' && commit
fails "a lower limit" "protocol/limits.txt:" "never lowered: was 128, is 64"
branch raise
swap $abi/protocol/limits.txt 'GROUP_MAX_BYTES 128 ' 'GROUP_MAX_BYTES 256 ' && commit
fails "a higher limit without a number" "protocol/limits.txt:" "under a new number only"
branch never
swap $abi/protocol/limits.txt 'HELLO_MAX_BYTES 1048576 ' 'HELLO_MAX_BYTES 2097152 ' && commit
fails "a limit that never moves" "never moves"
branch new_limit
echo 'NEW_MAX 1 unit=Count receiver=Heph over=Refused later=Up' >>$abi/protocol/limits.txt && commit
fails "a new limit without a number" "\`NEW_MAX\` is a new limit"
branch shown
swap $abi/protocol/limits.txt 'DOC_MAX_BYTES 16384 ' 'DOC_MAX_BYTES 8192 ' && commit
passes "a limit of what is shown"
branch decided
swap $abi/protocol/limits.txt 'GROUP_MAX_BYTES 128 ' 'GROUP_MAX_BYTES 64 '
echo '1 break GROUP_MAX_BYTES is lowered, decided by the owner' >>$abi/protocol/exceptions.txt && commit
passes "a limit whose break the owner decided"
case "$out" in *"for the owner to decide: 1 break GROUP_MAX_BYTES"*) ;; *) echo "FAIL: the exception is not shown: $out"; exit 1 ;; esac
swap $abi/protocol/limits.txt 'NAMES_MAX 4096 ' 'NAMES_MAX 9 ' && commit
fails "a decision about another limit" "\`NAMES_MAX\` never moves"

branch decided_number
swap $records '  bytes source = 2;' '  string source = 2;' && commit
echo '1 recomputed=0011223344556677 the tool was wrong' >>$abi/protocol/exceptions.txt && commit
fails "a recomputed digest does not lift an edit" "\`field InputEntry.2 "
echo '1 break a source is text, decided by the owner' >>$abi/protocol/exceptions.txt && commit
passes "a definition whose break the owner decided"
merge
swap $records '  string source = 2;' '  bytes source = 2;' && commit
fails "a second edit, after the one that was decided" "\`field InputEntry.2 "
git update-ref refs/remotes/origin/master first

branch rule
swap $hello '// 4. Needs. There is no' '// 4. Needs. There may be no' && commit
fails "a rule of the handshake" "hello.proto:" "the first handshake never changes"
branch hello_option
swap $hello 'package heph.hello;' 'package heph.hello;
option features.field_presence = IMPLICIT;' && commit
fails "an annotation on the hello" "hello.proto:" "cannot come here"
branch hello_field
swap $hello '  string refusal = 7;' '  string refusal = 7;
  // Something later.
  repeated uint32 later = 8;' && commit
passes "a field more in the hello"

header=$abi/include/heph_plugin.h
branch header
swap $header '#define HEPH_GONE          4' '#define HEPH_GONE          5' && commit
fails "a status of the C layer" "heph_plugin.h:" "the C layer never changes"
branch table_middle
swap $header 'struct heph_port_vt {
' 'struct heph_port_vt {
  int32_t (*first)(void *ctx);
' && commit
fails "a function in the middle of a table" "heph_plugin.h:" "cannot come here"
branch table_end
# The first \`};\` is the end of the first table.
swap $header '
};
struct heph_future_vt {' '
  int32_t (*later)(void *data);
};
struct heph_future_vt {' && commit
passes "a function at the end of a table"
branch rules
swap $abi/include/heph_plugin.rules.md '32 bytes' '40 bytes' && commit
fails "a rule of the C layer" "heph_plugin.rules.md:"
branch forms
swap tools/protogen/tests/toy/toy.lines 'gate=base' 'gate=one' && commit
fails "the format of digests" "toy.lines:" "the format of digests"

branch transcript
printf '{"sent": 2}\n' >$transcript && commit
fails "a transcript" "$transcript:1:" "what an old peer is sent"
branch no_transcript
git rm -q $transcript && commit
fails "a transcript that is gone" "$transcript:1 (on master)"
branch unpinned
: >$pins && commit
fails "a pinned plugin" "$pins:1:" "a pinned plugin"
branch more
echo "r$next https://example.com/r$next.tar sha256=01" >>$pins
printf '{"sent": 2}\n' >>$transcript && commit
passes "a pin and a line of a transcript more"

branch recording
echo '{"sent": 2}' >>$recorded/hooks.json && commit
fails "a recording, also at its end" "$recorded/hooks.json:2:" "say at a merged number never changes"
echo '2 break nothing really' >>$abi/protocol/exceptions.txt && commit
fails "a decision about another number" "$recorded/hooks.json:2:"
branch recording_decided
echo '{"sent": 2}' >>$recorded/hooks.json
echo '1 break a hook is told more, decided by the owner' >>$abi/protocol/exceptions.txt && commit
passes "a recording of a number whose break the owner decided"
branch recording_more
mkdir $recorded/$next
echo '{"sent": 2}' | tee $recorded/$next/hooks.json >$recorded/new.json && commit
passes "a later number's recording, and one of a new scenario"
echo '{"sent": 3}' >$recorded/$next/hooks.json && commit
passes "a recording of a number that is not merged changes"

for file in $old_sources/number_1.rs $old_sources/number_1.json; do
  branch old_source
  echo '// more' >>$file && commit
  fails "$file, also at its end" "$file:2:" "an old plugin's source, or a def it gives, never changes"
  echo '2 break nothing really' >>$abi/protocol/exceptions.txt && commit
  fails "$file and a decision about another number" "$file:2:"
  branch no_old_source
  git rm -q $file && commit
  fails "$file is gone" "$file:1 (on master)"
done
branch old_source_decided
echo '// more' | tee -a $old_sources/number_1.rs >>$old_sources/number_1.json
echo '1 break a def says more, decided by the owner' >>$abi/protocol/exceptions.txt && commit
passes "an old source of a number whose break the owner decided"
branch new_source
echo "mod number_$next;" >>$old_sources/mod.rs
echo 'fn build() {}' | tee $old_sources/number_$next.rs >$old_sources/number_$next.json && commit
passes "a later number's source, and the test that reads it"

branch marks
swap $abi/protocol/marks.txt '# ' '# Another remark: ' && commit
passes "protocol/marks.txt"

# An addition, and a stack on it.
branch addition
add_next && commit
passes "an addition with a feature"
git rm -q "$next_lines" && commit
fails "a new number without its lines" "$next_lines:" "protogen -- seal"
git reset -q --hard HEAD~1
git checkout -q -b above
swap proto/protocol/error.proto 'uint32 rank = 3' 'uint64 rank = 3' && "$PROTOGEN" seal && commit
passes "a stacked branch changes the number of the layer below"
git checkout -q addition
swap $records '  bytes source = 2;' '  string source = 2;' && commit "a lower layer breaks number 1"
git checkout -q -b top && echo more >README && commit "the top does not"
fails "a break in a lower layer of a stack" "\`field InputEntry.2 "

# The newest merged number is not pinned yet.
all_pinned=$(git rev-parse origin/master)
branch no_pin
grep -v "^r$newest " $pins >"$tmp/pins" || true
cp "$tmp/pins" $pins && commit && merge
swap $records '// ' '// Really: ' && commit
passes "a PR that adds no number, before the pin"
branch next_number && add_next && commit
fails "a new number before the pin of the last" "$pins:1:" "no published build of $newest is pinned" "pin one in this PR"
echo "r$next https://example.com/r$next.tar sha256=00" >>$pins && commit
fails "a pin of another number" "no published build of $newest is pinned"
echo "r$newest https://example.com/r$newest.tar sha256=00" >>$pins && commit
passes "a new number, with the pin of the last"
git update-ref refs/remotes/origin/master "$all_pinned"

# The next number is merged too.
branch second && add_next && mkdir $recorded/$next
echo '{"sent": 2}' >$recorded/$next/hooks.json && commit "the next number" && merge
echo '{"sent": 3}' >$recorded/$next/hooks.json && commit
fails "a later number's recording" "$recorded/$next/hooks.json:1:" "say at a merged number never changes"
branch revert
git revert --no-edit HEAD >/dev/null
fails "a revert" "$ledger:$next: the line of a merged number" "a merged change is not undone by a revert" "stop using what it added"
branch late
echo 'heph-vectors 1' >"$abi/src/revs/$next_vectors" && commit
fails "a converter for a merged number" "$next_vectors:1: a merged number gets no converter later"
merge
branch converter
echo 'more' >>"$abi/src/revs/$next_vectors" && commit
fails "a merged converter's vectors" "$next_vectors:2: what a merged converter does"

# What cannot be compared fails.
git clone -q --depth 1 --no-local "file://$tmp/repo" "$tmp/shallow" 2>/dev/null
cd "$tmp/shallow"
git update-ref refs/remotes/origin/master HEAD
fails_to_compare() {
  ran=$((ran + 1))
  run
  case "$status$out" in
    1*"$2"*) ;;
    *) printf 'FAIL: %s: exit %s\n%s\n' "$1" "$status" "$out"; exit 1 ;;
  esac
}
fails_to_compare "a shallow clone" "this clone is shallow"
cd "$tmp/repo"
git checkout -q --orphan alone && commit
fails_to_compare "no commit in common" "no commit in common"
git update-ref -d refs/remotes/origin/master
fails_to_compare "no origin/master" "git fetch origin"

echo "protocol-frozen: $ran cases passed"
