#!/usr/bin/env bash
# Runs the C layer of the plugin interface under the checkers that see what an
# ordinary test can't: memory errors, undefined behaviour, leaks and races.
#
#   tools/c-layer/run.sh [pass...]      every pass by default
#
#   c-asan      every program in `c/run/` under ASan and UBSan, and on Linux
#               under the leak checker (Apple's clang has none)
#   c-tsan      the same programs under TSan
#   miri        the Rust tests of `capi`, `link` and `session` in Miri, and those
#               of protocol number 1 over them within one process; Miri can
#               neither load a library nor start a process
#   rust-tsan   the Rust tests of the C layer's crates under TSan, with a
#               standard library built for it
#
# Every pass asked for runs, and the exit code is 1 if any of them failed. A
# pass first has to catch errors planted in `planted/`: a checker that is
# silently off fails its pass instead of passing everything. So does a pass
# with nothing to run.
#
# A program in `c/run/` is one `.c` or `.cpp` file and passes by exiting 0. It
# may include what is in `c/` and `crates/plugin-abi/include/`. `model.c` runs the
# plugin that authors copy from, `crates/plugin-link-native/fixture/plugin.c`.
#
# The C passes need only bash 3.2 and Apple's clang on macOS, and nix on Linux
# (`clang.nix`). The Rust passes need the devenv shell and nix (`nightly.nix`).
#
# To narrow a run by hand:
#   HEPH_C_LAYER_PROGRAMS   another directory than `c/run`, as an absolute path
#   HEPH_C_LAYER_TESTS      a nextest filter expression, instead of the passes' own
#   HEPH_C_LAYER_CLANG      another clang; C++ is the same plus `++`
set -uo pipefail

here=$(cd "$(dirname "$0")" && pwd)
root=$(cd "$here/../.." && pwd)
cd "$root" || exit 1

programs=${HEPH_C_LAYER_PROGRAMS:-$here/c/run}
os=$(uname -s)
work=$(mktemp -d "${TMPDIR:-/tmp}/heph-c-layer.XXXXXX") || exit 1
trap 'rm -rf "$work"' EXIT

fail() {
  echo "c-layer: $*" >&2
  return 1
}

# Runs `$2...`, which has to fail and to print `$1`: failing for another reason
# (a compiler that isn't there) proves nothing about the checker.
catches() {
  local message=$1 code=0
  shift
  "$@" >"$work/planted.log" 2>&1 || code=$?
  if [ "$code" -ne 0 ] && grep -q "$message" "$work/planted.log"; then
    echo "caught the planted error: $message"
    return 0
  fi
  cat "$work/planted.log" >&2
  fail "the checker is off: exit code $code, and no '$message' above"
}

# --- C ---------------------------------------------------------------------

# Runs a command where the C compiler works. macOS: Apple's clang, whose
# sanitizers need Apple's SDK, not the one a nix shell points to; nix's own clang
# hangs or crashes with them. Linux: nix's, without the shell's compiler flags
# and without hardening, whose fortified functions a sanitizer doesn't see into.
in_c() {
  if [ -n "${HEPH_C_LAYER_CLANG:-}" ] || [ "$os" = Darwin ]; then
    env -u DEVELOPER_DIR -u SDKROOT "$@"
  else
    env -u NIX_CFLAGS_COMPILE -u NIX_LDFLAGS NIX_HARDENING_ENABLE= \
      nix --extra-experimental-features nix-command \
      shell --file "$here/clang.nix" clang llvm --command "$@"
  fi
}

# Compiles `$1` with the sanitizers `$2` and runs it.
c_program() {
  local source=$1 sanitizers=$2 compiler std out
  if [ "$os" = Darwin ]; then compiler=/usr/bin/clang; else compiler=clang; fi
  compiler=${HEPH_C_LAYER_CLANG:-$compiler}
  std=-std=gnu11
  case $source in *.cpp) compiler=$compiler++ std=-std=gnu++17 ;; esac
  out=$work/program
  rm -f "$out"
  in_c "$compiler" $std -g -O1 -fno-omit-frame-pointer -pthread -Wall -Wextra \
    -fsanitize="$sanitizers" -fno-sanitize-recover=all \
    -I "$root/crates/plugin-abi/include" -I "$here/c" "$source" -o "$out" ||
    return 1
  # Killed after 10 minutes: a lost wake-up is a hang, and macOS has no
  # `timeout`. `in_c` again, for the LLVM tools that name the lines of a report.
  in_c perl -e 'alarm shift; exec @ARGV or die "exec $ARGV[0]: $!\n"' 600 "$out"
}

# `$1`: the sanitizers. Then pairs: a planted program and what must be said.
c_pass() {
  local sanitizers=$1 count=0 red=0 program
  shift
  # Before anything is fetched or built.
  for program in "$programs"/*.c "$programs"/*.cpp; do
    [ -f "$program" ] && count=$((count + 1))
  done
  [ "$count" -gt 0 ] || { fail "no program in $programs"; return 1; }
  while [ $# -gt 0 ]; do
    catches "$2" c_program "$here/planted/$1" "$sanitizers" || red=1
    shift 2
  done
  for program in "$programs"/*.c "$programs"/*.cpp; do
    [ -f "$program" ] || continue
    if c_program "$program" "$sanitizers"; then
      echo "ok $(basename "$program")"
    else
      fail "$(basename "$program") under $sanitizers" || red=1
    fi
  done
  return $red
}

pass_c_asan() {
  if [ "$os" = Darwin ]; then
    c_pass address,undefined \
      overflow.cpp 'AddressSanitizer: heap-buffer-overflow' \
      undefined.c 'runtime error: signed integer overflow'
  else
    c_pass address,undefined \
      overflow.cpp 'AddressSanitizer: heap-buffer-overflow' \
      undefined.c 'runtime error: signed integer overflow' \
      leak.c 'LeakSanitizer: detected memory leaks'
  fi
}

pass_c_tsan() {
  c_pass thread race.c 'ThreadSanitizer: data race'
}

# --- Rust ------------------------------------------------------------------

# `cargo $1` with the pinned nightly, in a target directory that no other build
# uses. kache is off: it knows neither Miri nor a rebuilt standard library. The
# shell's feature unification is off: it would build the whole workspace's
# features, with crates neither checker can take. CI's `NEXTEST_PROFILE` is off:
# the planted crate has no such profile, and the real tests name theirs.
nightly() {
  local subcommand=$1
  shift
  env -u __CARGO_TEST_CHANNEL_OVERRIDE_DO_NOT_USE_THIS -u NEXTEST_PROFILE \
    -u CARGO_UNSTABLE_FEATURE_UNIFICATION -u CARGO_RESOLVER_FEATURE_UNIFICATION \
    RUSTC_WRAPPER= \
    nix --extra-experimental-features nix-command \
    shell --file "$here/nightly.nix" --command \
    cargo $subcommand nextest run --locked --target-dir "$root/target/c-layer" \
    --no-tests=fail "$@"
}

in_miri() {
  # Isolation keeps a test from reading files and the clock. The tests read the
  # header.
  MIRIFLAGS=-Zmiri-disable-isolation nightly miri "$@"
}

in_tsan() {
  local host exports=
  host=$(rustc -vV | sed -n 's/^host: //p')
  # On Linux the checker's runtime is linked into the test program, and rustc
  # doesn't export it from there, where a library that the test loads looks for
  # it. On macOS it is a library of its own.
  [ "$os" = Darwin ] || exports='-Clink-arg=-Wl,--export-dynamic-symbol=__tsan_*'
  # `RUSTFLAGS` replaces the flags of `.cargo/config.toml`, so they are repeated.
  # The standard library has to be built with the checker too: it would see the
  # synchronization inside the shipped one as none, and report races that aren't.
  RUSTFLAGS="--cfg tokio_unstable -Cforce-frame-pointers=yes -Zsanitizer=thread $exports" \
    nightly "" --target "$host" -Zbuild-std "$@"
}

# The tests that only start compilers and what they built: Miri can't, and TSan
# would check neither.
compiler_tests='test(/^capi::(growth_tests::|header_tests::(header_compiles|grown_rust_reader_when_optimised)$)/)'

# Those of the toy protocol that go through every form of every message, or
# through very long texts, and one that goes through every character: each takes
# Miri minutes, and repeats what the others do once.
long_tests='((binary(=toy) & test(/^(chain|failures|forms)::|^(crossing::a_sender_never_lets_out_what_is_off|errors::(a_panic_is_only_text|both_sides_cut_long_texts)|session::no_second_tree_without_converter)$/)) + test(=session::error::tests::a_text_is_escaped_as_everywhere_in_heph))'

# Of `plugin-abi`: the C layer, the link over it, the session over that, and
# over all of them heph's own protocol and the toy, which has older numbers.
plugin_abi_tests="(test(/^(capi|link|session)::/) + binary(=session) + binary(=number1) + binary(=toy)) -$compiler_tests -$long_tests"

pass_miri() {
  local red=0
  catches 'Undefined Behavior' in_miri \
    --manifest-path "$here/planted/rust/Cargo.toml" \
    -E 'test(=tests::reads_freed_memory)' || red=1
  # `plugin-abi` alone: the other crates load libraries and start processes.
  in_miri --profile ci -p plugin-abi --lib --test session \
    --test number1 --test toy \
    -E "${HEPH_C_LAYER_TESTS:-$plugin_abi_tests}" || red=1
  return $red
}

pass_rust_tsan() {
  local red=0
  local filter="(package(plugin-abi) & ($plugin_abi_tests)) + package(plugin-link-native)"
  catches 'ThreadSanitizer: data race' in_tsan \
    --manifest-path "$here/planted/rust/Cargo.toml" \
    -E 'test(=tests::writes_from_two_threads)' || red=1
  in_tsan --profile ci -p plugin-abi -p plugin-link-native \
    -E "${HEPH_C_LAYER_TESTS:-$filter}" || red=1
  return $red
}

# --- All of it -------------------------------------------------------------

[ $# -gt 0 ] || set -- c-asan c-tsan miri rust-tsan
for pass in "$@"; do
  case $pass in
    c-asan | c-tsan | miri | rust-tsan) ;;
    *)
      echo "c-layer: no pass named '$pass' (c-asan, c-tsan, miri, rust-tsan)" >&2
      exit 2
      ;;
  esac
done

failed=
for pass in "$@"; do
  echo "== $pass"
  "pass_$(echo "$pass" | tr - _)" || failed="$failed $pass"
done
[ -z "$failed" ] || { fail "failed:$failed"; exit 1; }
echo "c-layer: passed: $*"
