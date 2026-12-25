# Testing

- **Every feature and bug fix must have a test.** No exceptions. Tests freeze behavior — if it's not tested, it will regress.
- For bugs: write the failing test first, then fix the code. **Show it failing:** run it against the unfixed code, and put the failure (or the hang, under a `timeout`) in the PR description. A regression test that was never red may not test the bug.
- Wrap a local spot run that could hang in `timeout`: `timeout 600 cargo test -p <crate> <name>`. An engine deadlock looks the same as a slow test until a timeout gives it an exit code. Twice on 2026-10-04 the user had to ask "tests stuck?".
- For features: tests define the contract. Write them alongside the implementation, not after.
- Do not write absurd tests that assert something that was just set before — test business logic.
- Do not add tests that assert something is not there during refactoring.

## Where the test goes

Default to the closest-in unit that can prove the behavior. Reach outward only when the inner layer structurally cannot.

| Where | What | Run with |
|---|---|---|
| `#[cfg(test)]` in the crate | pure logic, parsing, a single type's contract | `cargo test <name>` |
| `crates/e2e`, `crates/plugingo-e2e` | engine semantics end to end — providers, drivers, caching, hashing, the graph. Links `heph` in-process and drives the real `Engine`. | `cargo test -p e2e --test e2e <file>::<name>` |
| `crates/bin-e2e` | **only** what has no in-process form. Spawns the release binary; links no workspace crate. | `e2e` |

### One test binary per package, for `crates/e2e` and the root

A new integration test file in `crates/e2e/tests/` goes in `tests/e2e/` and gets a `mod` line in its `main.rs`; one in the root `tests/` goes in `tests/root/`. Each extra `tests/*.rs` is another link of all of `heph`. The exception is a file that touches process-global state — `std::env::set_var`, re-executing its own binary, the process-wide child watcher — since libtest runs a binary's tests as threads of one process: it stays a top-level `tests/*.rs` and goes on the separate-binary list in `tests/root/test_layout.rs`, which fails on a file that is in neither place.

### Where it runs in CI

Every test runs on all three platforms, except `plugingo-e2e`: it runs on linux/amd64 only, sharded, apart from two smoke tests on the other two.

Tests run under cargo-nextest, one process per test. CI kills a test after 1 minute (2 on macOS, 10 in `plugingo-e2e`; `.config/nextest.toml` has the few exceptions). A `static` lock that serialised tests within one binary serialises nothing there.

### The `crates/bin-e2e` bar

A test belongs there only if an in-process test *cannot* cover it — not merely if it would be more realistic there. It is slow (release build), runs on three platforms in CI, and gates `release`. Keep it light.

Qualifying seams:

- **Dynamic loading** — `dlopen` of a real cdylib, ABI negotiation across the plugin seam, manifest/checksum resolution. In-process tests construct the plugin directly through generics and never cross the seam.
- **The terminal** — the interactive TUI engages only when stderr is a tty, so a linked test always takes the CI line backend and passes vacuously. Assert on vt100-parsed cells, never on raw escape bytes. Terminal restore on exit is the highest-value assertion: a TUI that leaves the alternate screen behind wrecks the user's shell while every non-PTY test stays green.
- **The process** — exit codes, signal handling, and whether the shipped binary launches at all (dyld/glibc resolution, weak-linked libfuse, the macOS libiconv rewrite). These only fail at `execve`.

Not qualifying: engine semantics, cache correctness, provider or driver logic, anything about the graph. Those go in `crates/e2e`, where they run in seconds.

## A provider that misbehaves

Reach for `engine::fault_provider::FaultProvider` before writing a `Provider` impl in a test. It
wraps the static provider and fails on demand at each stage of discovery — a `get` that builds
another target first, a broken or unlisted target, a failing probe, list or package listing, a
cancellation at a chosen stage, a slow listing gated against a failing `get` — and counts its
`list_packages` calls. A new failure mode is one field on `Faults`, not another eighty-line impl
(the test code had about 33 of those). Engine unit tests get it under `cfg(test)`; `crates/e2e`
and the root crate's tests through the engine's `test-support` feature.

Fixtures there use the harness in `crates/bin-e2e/tests/common/mod.rs` (`Dist`, `Workspace`, `write_manifest`) — a temp workspace with its own `HOME`, self-update and telemetry disabled. Locate artifacts through `Dist`; never hardcode a path into `target/`.

## Load harnesses

`crates/e2e/tests/e2e/cache_load.rs` is an instrument, not a test: it measures whether the tokio
runtime keeps making progress under cache load, by heartbeating a 1ms sleep and recording the
gaps. It exists because the failure it looks for — a worker blocked on a sync cache call — burns
no CPU, so a profiler shows nothing while the whole build appears to hang.

It is `#[ignore]`d and must stay that way. `tst` runs on every push; this writes gigabytes and
reports numbers a human reads.

```bash
HEPH_LT_TARGETS=100 HEPH_LT_SIZE_KB=1024 HEPH_LT_WORKERS=10 \
  cargo test --release -p e2e --test e2e cache_load:: -- --ignored --nocapture --test-threads=1
```

Read the module docs before trusting a number from it. Two traps, both hit in practice: comparing
two commits without **interleaving** the runs invents differences that disappear once the runs
alternate, and `stall_ms` reads like continuous starvation when the median gap is healthy — use
`over_10ms` and `max_us`.

`crates/engine/src/engine/resource_pool/admission_replay.rs` is the other one. It replays seeded
workloads through the real `ResourcePool` under tokio's paused clock, against a strict-FIFO
admission ported into the harness, and prints wall time, cpu utilization and how grants came
about for each workload; then it times each kind of admission event, in real time, with 10,000
waiters queued. It is what the admission rule's constants (`PATIENCE`, `PATIENCE_POOLS`,
`WALK_CAP`) are judged against, so run it before changing any of them. It is `#[ignore]`d and
must stay that way: it asserts no threshold, and its output is tables a human reads.

```bash
cargo test --release -p engine --lib admission_replay -- --ignored --nocapture
HEPH_REPLAY_SEEDS=100 cargo test --release -p engine --lib admission_replay -- --ignored --nocapture
```

The default is 10 seeds. A row that moves by 2% or less needs the 100-seed run before it is
believed, and a whole-pool wait is an exponential draw whose 10-seed mean is off by tens of
seconds.

`answers_over_random_graphs`, in `crates/e2e/tests/e2e/query_shortened_answer.rs`, is the third.
It builds small random graphs of queries and of `get`s that build, full of cycles, and records what
each target wrote: for each seed the targets in 6 orders and all at once, fail-fast and keep-going.
It is for a change to how a query, a look or a cycle is resolved: run it on both builds and compare
the files. It is `#[ignore]`d and must stay that way: it asserts nothing.

```bash
HEPH_SEEDS=600 HEPH_ANSWERS=/abs/path/new-1.tsv \
  cargo test -p e2e --test e2e answers_over_random_graphs -- --ignored --nocapture
HEPH_SEED=39 cargo test -p e2e --test e2e answers_over_random_graphs -- --ignored --nocapture
```

- `HEPH_SEEDS`: how many graphs, seeds 0 and up (2000). The same seed is the same graph everywhere.
- `HEPH_SEED`: that one graph alone, printed, with each failure in full and what a hung build waits on.
- `HEPH_ANSWERS`: the file to write, one line per answer: seed, fail-fast, order (or `at once`),
  target, answer, tab-separated. `!` starts a failure.

To compare two builds, put the same test file on the old one (a worktree), and run each build three
times, alternating them: some answers depend on timing. An answer is a change only if no old run
gave it for the same seed, mode, order and target. The one to explain is a target that had one
answer in every order and run of the old build and has another now. A graph can hang (10 seconds
without an answer; it is printed as `hung:`), which ends its order, so leave a graph that hung in
any run out, and compare how often each build hangs over at least 40 runs of one seed.

Anything asserting behaviour rather than measuring it is a test and belongs above.

## Test Isolation

Tests that touch the filesystem must use a unique temporary directory scoped to that test — never `/tmp` directly, and never a shared path that bleeds across parallel runs.

Use `tempfile::TempDir` (already in workspace deps):

```rust
let dir = tempfile::tempdir().expect("tempdir");
let path = dir.path();
// dir is dropped (and deleted) at end of scope
```

**A directory an engine, a stage or a cache writes into takes `hcore::fsutil::tempdir()`, not `tempfile::tempdir()`.** A run stages tools and dependencies read-only (`0555` dirs). `tempfile`'s drop cannot remove those and ignores the failure, so the test strands its whole directory in `$TMPDIR`. Before the fix this added up to 466 directories on one machine in one day, some of them holding a ~240 MB Go toolchain. `htestkit::Workspace` already uses the right type. `crates/e2e/tests/e2e/workspace_cleanup.rs` is the regression test.

Rules:
- Never hardcode `/tmp/something` — parallel tests collide.
- Never reuse a path between tests — leftover state causes false passes.
- `TempDir` must be held alive for the full duration of the test (assign to a `let` binding, not a temporary).
- If a test spawns subprocesses or async tasks that write files, ensure `TempDir` outlives them.