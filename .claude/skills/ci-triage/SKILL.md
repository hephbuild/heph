---
name: ci-triage
description: >
  Wait for the current branch's CI run and, if it fails, classify each failed job as a known flake,
  an inherited failure from a stacked base, or a real break — from the failed logs saved to a file,
  never pulled whole into context. Reruns flakes, and returns the real breaks with the failing
  test and error line. Trigger when the user says "check CI", "why is CI red", "triage CI", or
  invokes /ci-triage [<pr-number or run-id>].
context: fork
model: sonnet
---

# CI triage

Output: one line per failed job — `FLAKE (rerun)`, `INHERITED (base #N)`, or `REAL` with the
test name, the error line and `file:line`. No log dumps. Do not fix anything.

## 1. Find the two runs and wait for them

A PR's checks are spread over two runs: `heph.yml` ("CI"), and `test-darwin.yml` ("Test darwin"), which
holds only `Test darwin/arm64`. Triage both; CI is green only when both are. Given one run's id, find
the other by its branch and commit. A push to `master` has only the `heph.yml` run, and so does a PR
whose commit predates `test-darwin.yml`.

```bash
BRANCH=$(git branch --show-current)
SHA=$(git rev-parse HEAD)
for wf in heph.yml test-darwin.yml; do
  gh run list --branch "$BRANCH" --commit "$SHA" --workflow "$wf" --limit 1 \
    --json databaseId,workflowName,status,conclusion
done
```

Right after a push a run can take a minute to appear, and `gh pr checks` meanwhile prints "no checks
reported", which is not a pass. An empty list for either workflow is not one either.

Wait with one `gh run watch <run-id> --exit-status` per run, using `run_in_background`, never a sleep
loop. Read each result from `gh run view <run-id> --json conclusion,jobs`, not from the watcher alone. A
`Test darwin` run that ends `cancelled` may have been cancelled to move it to another runner
(`ci/premium-mac-runner-test`): it is re-run under the same id, so watch it again. If it is not
re-running, look at the `move-darwin-test.yml` runs: a later label change can replace that workflow's
red row on the PR with a skipped one. With no failed run there, GitHub cancelled the test itself, as it
often does with a macOS job it cannot place: re-run it as in step 3.

If the runs were skipped, the PR is a middle layer of a stack: its base is not `master`, and another
open PR is stacked on it. The `gate` job's notice names that PR. Its run builds this layer's
changes too, so triage that PR instead. Don't rerun the skip, and don't add `ci/force-ci`: Actions
concurrency is limited, and a forced middle layer is one more full run in the queue that tells you
nothing new (see CLAUDE.md, "Stacked PRs"). If the top was skipped, the gate's answer is stale: it
was decided while a PR above it was still open. `gh run rerun <run-id>`, for each of the two
runs, fixes it: their gates list the stacked PRs again, live.

## 2. Save the failed logs to a file

For each run that failed, with `RUN` its id:

```bash
LOG=<scratchpad dir>/ci-$RUN.log
gh run view "$RUN" --log-failed > "$LOG"
grep -anE '^test .* FAILED|panicked at|^error(\[|:)|Diff in |os error|dns error|close_notify|timed out' "$LOG" | head -60
```

Use `-a`, because sandbox output can put NUL bytes in the log, and grep would then print nothing,
which reads as a pass.

## 3. Classify, in this order

1. **Stacked base.** `gh pr view --json baseRefName`. If the base is not `master`, run `gh pr checks <base-pr>`.
   If the same job is red there, the failure is **INHERITED**. Say so; the fix belongs in the base.
2. **Known flakes.** If the signature matches, rerun the failed jobs with `gh run rerun "$RUN" --failed`.
   In a `Test darwin` run that keeps the runner picked before. To pick again (the labels changed, or the
   test was cancelled for want of a runner), re-run the pick, which takes the test with it:
   `gh run rerun --job "$(gh run view "$RUN" --json jobs --jq '.jobs[] | select(.name == "Pick the macOS runner").databaseId')"`.
   Never change a label for it: the premium ones cost money, and only the user adds them.

   | Signature | Where | What it is |
   |---|---|---|
   | `dns error`, `operation timed out`, `peer closed connection without sending TLS close_notify` on an outbound fetch (go.dev SDK, `hephbuild/heph-artifacts-v1` release assets) | `Test darwin/arm64`, Linux green | macOS runner network drop |
   | `top_level_resolution_is_admission_controlled` or another test with a wall-clock budget | `Test darwin/arm64` | slow runner; `master` shows it too |
   | `No space left on device (os error 28)` | `plugingo-e2e`, locally under full `tst` | disk pressure. Check `df -h .` and rerun the one test alone |
   | `never saw "sleep-was-cut" within 30s`, screen only `fgwork-ready`, in `relay_reaches_the_foreground_group` | `Binary E2E darwin/arm64` | **Fixed by #634.** A test race: the SIGINT reached bash before its foreground `sleep` existed, so bash deferred its trap for the 100s sleep. A FLAKE only on a branch without #634; on one with it, REAL |
   | `never saw "got-int-1" within 20s`, screen has `echo: write error: Interrupted system call` before `got-term-3`, in `entrypoint_kill_under_a_terminal` | `Binary E2E linux/amd64` | **Fixed by the `say` helper in `trapper`.** A test race: the relay's TERM interrupted the kernel's TERM trap mid-`echo`, and under the bash driver's `-e` that failed write ended the tool before the Ctrl-C. A FLAKE only on a branch without the fix; on one with it, REAL |
   | `timed out after 20s waiting for the supervisor to reap the tool` in `supervisor_survives_ctrl_c_and_reaps_after_kill_9` | `Binary E2E darwin/arm64` (reproduced locally, 1 in 25 runs of the file) | **Fixed by spawning the supervisor with its ignored signals blocked.** A real race, not the test's: the test's Ctrl-C reached the supervisor while it was still exec'ing, before it ignored SIGINT, and killed it. A FLAKE only on a branch without the fix; on one with it, REAL |
   | `heph had already left` (a bare `assert!`, the screen ending on the shell running `typed-while-finishing`) in `bytes_typed_while_heph_finishes_reach_the_shell` | `Binary E2E darwin/arm64` (seen once, run 46253729554) | **Fixed by #721.** A test race: the guard forked `ps` after typing, and on a loaded runner heph's tail ended first. The typed line's echo came before the shell's next prompt, so heph was still there when it went in. The guard now asks the kernel, and a run that misses the window is tried again. A FLAKE only on a branch without #721; on one with it, `heph had already left … in all 5 runs` is REAL: heph's tail got shorter than the test's steps on every try |
   | `never saw "typed-after" within 30s`, the screen ending on the echoed line then `shpty-2> `, in `bytes_typed_after_exit_reach_the_shell` | `Binary E2E linux/arm64` (seen once, run 51784473564) | **Fixed by `AsyncPty::slave_closed`.** A real race, not the test's: a PTY pump not scheduled between the tool's exit and the typed line read that line before it saw the exit, so the shell never got it. A FLAKE only on a branch without the fix. With it, a gap of microseconds between the check and the read is left: rerun a single hit, and treat a repeat as REAL |

   Before calling something a flake, check whether `master` is green: `gh run list --branch master --workflow heph.yml --limit 3`.
   A flake is red on one platform with the other two green. **The same failure on all three is never a flake.**
3. **Known real-but-confusing.** These are REAL:
   - `unrecognized subcommand` from `documented_examples_are_accepted`, red on all three `Test` jobs: a clap doc comment has a line starting with `heph `. See `src/commands/gendocs.rs`.
   - `Diff in <file>` in Lint: rustfmt. The branch was pushed without a passing `lint`.
   - `Test darwin/arm64` or `Test linux/arm64` red: open the job's step summary first. Those legs run the tests and then the Go smoke tests, and the summary table says which failed. Lint is its own check per platform (`Lint <os>/<arch>`).
   - `TIMEOUT` in a nextest summary: a test hit the ci profile's kill (5 × 120s, `.config/nextest.toml`). That is a hang, not a slow runner; a rerun hides it.
   - `Go E2E count` red with every `Go E2E k/3` shard green: the shards between them ran fewer (or more) tests than the archive lists. A problem with the shards' filters (`matrix.include` in `go_e2e`) or with nextest's summary format, not a flake.
   - Lint red in CI but green locally after a `devenv.nix` edit: the local shell's `lint` is stale. Start a new `devenv shell`.
   - `libunwind: malformed DW_CFA_def_cfa_register DWARF unwind, reg too big` and a test binary dying with SIGSEGV on `Test darwin/arm64`, the same binary on every rerun: a binary linked by the old ld64, which truncates unwind offsets past 16 MiB of `__eh_frame`. `tests/root/darwin_linker.rs` should be red too. See the linker note in `.cargo/config.toml`. A rerun never fixes it.
   - An unrelated test breaking after a dependency was added: check `git diff master -- Cargo.lock | grep -c '^-version'`. A re-resolved lockfile moves existing pins.
   - `ld.lld: error: undefined symbol: ` with an **empty** name, `>>> referenced by … in archive …/libaws_lc_sys-*.rlib`, on the Linux `Build` jobs only while the debug `Test` jobs stay green: the objects inside `libaws_lc_sys-*.rlib` come out with undefined `STT_SECTION` symbols, only under the nixpkgs rolling 2026-10-12 pin (LLVM 21.1.8 built by gcc 16.2). It is the gcc-16 lld bug NixOS/nixpkgs#571232 (`ld.lld -r` writes `STT_SECTION` symbols with `SHN_UNDEF`; fixed by NixOS/nixpkgs#568680, merged to staging 2026-10-07, not in nixpkgs-unstable as of 2026-10-19) reached through zig: every `zig cc -c` ends with an `ld.lld -r` over clang's object (`zig build-obj --verbose-link` prints it; the result carries a section symbol for every section, `.comment` and `.llvm_addrsig` included, which a clang object never does), and nixpkgs' zig links nixpkgs' lld. So it bites exactly the jobs that compile C through `cargo zigbuild` — the Linux `Build` jobs, both targets — and never `cargo build` (the `Test` jobs, darwin), where the cc crate runs clang directly and the objects are clean; that is why `cargo build -p aws-lc-sys` on the same runner reproduces nothing. Not kache, not rustc, not the aws-lc version: #503–#507 swapped each one and only the nixpkgs revision mattered. Our report is NixOS/nixpkgs#575843. `devenv.lock` holds the nixpkgs input at the last good revision; a PR that bumps it checks that #568680 has reached nixpkgs-unstable (and that zig was rebuilt against the fixed lld) first. A rerun never fixes it.
4. **Anything else is REAL.** Report the test, the first error line and its `file:line`, then stop.

## 4. Report

```
CI <id> (<sha>): <conclusion>
- Lint linux/amd64: REAL — Diff in crates/engine/src/engine/query.rs:212 (rustfmt)
Test darwin <id> (<sha>): <conclusion>
- Test darwin/arm64: FLAKE — dns error fetching heph-govet → rerun started
```
