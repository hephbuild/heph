# RCA — macOS tokio runtime hang under heavy spawn / spawn_blocking load

> **Provenance.** This is a record of an investigation, written 2026-05-23 while
> the hang was being debugged. It describes the code of that date. File paths are
> those from before the workspace was split into crates (`src/engine/…` is
> `crates/engine/src/engine/…` today, etc.).
>
> The hypothesis below has **no isolated reproducer**. A stress test on
> 2026-07-31, on tokio 1.52.3 / macOS 26.5.2, did **not** reproduce it. It
> delivered ~40M wakes from outside the runtime, with zero losses (see
> `docs/CONCURRENCY_MEASUREMENTS.md`). So treat the hazard as evidence from real
> use that justifies an extra safeguard, not as a prohibition. Run that test again
> before you base a new decision on this document.
>
> These designs still rest on this document:
>
> - the dedicated OS threads of `sandbox_cleaner`;
> - the condvar paths of `proc_exec` on macOS;
> - the TUI ticker as the only wake that cannot be lost.
>
> `hcore::blocking` does not: it uses `spawn_blocking`.

## Symptom

`heph3 r test //mgmt/go/...` deadlocked after ~30s on macOS arm64. The workers of the tokio runtime were parked in `__psynch_cvwait` / `kevent` forever. The stall watchdog of the memoizer (`HEPH_MEMOIZER_STALL_SECS`) fired. The subprocesses had already exited: there were no zombies, and no live children except the supervisor sidecar. The cycle detector found no dep cycle.

## Leading hypothesis

**Tokio's cross-thread waker is unreliable on macOS under heavy concurrent load.** On macOS, `mio::Waker` is an `EVFILT_USER` registration on the kqueue that tokio's IO driver uses. Another thread triggers a cross-thread wake by calling `kevent()` with `NOTE_TRIGGER` (verified in mio source: `mio/src/sys/unix/selector/kqueue.rs`). Under heavy spawn / IO load, user events appeared not to reach a parked `kevent`. So any tokio task that awaited a wake from a non-runtime thread stalled forever.

**Confidence:** The hypothesis fits all observed symptoms. We did not produce an isolated reproducer. No upstream patch existed. The fix below works whether the underlying mechanism is `EVFILT_USER` or any other primitive on the same wake path.

### Confirmed-affected primitives

Phase traces showed these primitives stuck, and the fix resolved them:

- `tokio::sync::oneshot::Receiver::await` when the sender lives on a `std::thread`
- `tokio::task::spawn_blocking` JoinHandle await (and anything routed through it, e.g. `tokio::fs::*`)

### Possibly affected (consistent with hypothesis, not independently isolated)

- `tokio::process::Child::wait` uses tokio's internal reaper, which is based on SIGCHLD and is a different primitive. It also hung in practice. The mechanism may be distinct (SIGCHLD reaper, not `EVFILT_USER`). The fix has the same form: bypass it with a dedicated watcher.
- `tokio::time::sleep` / `tokio::time::interval`: the wakes of the timer driver go through the IO driver. In practice the 80ms ticker of the TUI worked under real load (`src/tui/backend/interactive.rs:55`, regression test at `:205`). Short sleeps inside polling loops recovered, because the outer loop polls again. They were not directly implicated, but are exposed in theory.
- `tokio::task::yield_now` is listed for completeness. Our traces held no direct evidence.

### External symptom matches (not proof)

- tokio#6770 ("Command .wait hanging on MacOS", closed) is a hang after a single `echo` spawn. The scale is different, but the symptom is of the same kind.
- codex#14470 ("codex exec --json resume can hang indefinitely on macOS after MCP helpers start", open) has the same `__psynch_cvwait` / `kevent` thread state. Its reporter attributes the hang to the startup logic of the MCP client, not to a tokio waker bug. So the diagnosis is not shared.

Treat these as "consistent reports", not as proof.

## Fix

**Bypass tokio's cross-thread waker entirely on the hot path.** Run any synchronous work (subprocess wait, filesystem op, sqlite op, build-file evaluation) inside `tokio::task::block_in_place` on the multi-thread runtime, or inline on the current-thread runtime. The runtime tolerates one blocked worker per task, because it starts a replacement worker from the blocking pool (see Caveats).

For subprocess waits on macOS, we used a dedicated `kqueue EVFILT_PROC` watcher thread. It reaps zombies and signals completion through a `std::sync::mpsc::channel`. The caller blocks on the channel with `Receiver::recv()` inside `block_in_place`. That is a kernel `thread::park` wake, not a wake of the tokio waker.

### Changes

- **New: `src/process_watcher/` (macOS only)**, the watcher of child exits.
  - `kqueue_macos.rs` has a shared `kqueue`. Each registered pid gets an `EVFILT_PROC NOTE_EXIT EV_ONESHOT EV_RECEIPT` filter. `EV_RECEIPT` catches `ESRCH` (the child exited before registration) synchronously, and the watcher then reaps inline (`kqueue_macos.rs:182-203`).
  - The main loop uses a 1-second `kevent` timeout, plus a `waitpid(WNOHANG)` backstop poll on every pending pid (`kqueue_macos.rs:63-71, 120-244`). Production logs showed the backstop fire (`process_watcher: backstop poll caught exited pid (kqueue dropped NOTE_EXIT)`). We did not isolate whether the kernel really dropped a `NOTE_EXIT` event, or whether the backstop only ran before the kqueue dispatch. The backstop is an extra safeguard, and is worth keeping in both cases.
  - Linux still used `tokio::process::Child::wait` via `proc_exec/imp_linux.rs:12,124`. Nobody had written a pidfd watcher. The macOS bug was not observed on Linux.
- **`src/process_watcher/mod.rs::register`** returns `std::sync::mpsc::Receiver<ExitStatus>`. Callers call `.recv()` inside `block_or_inline`. So the wake goes through the kernel condvar inside std mpsc, never through tokio's waker.
- **`src/engine/execute.rs:192` (`sync_fs_op_on_thread`)**: `block_or_inline(f)` for `sandbox_remove` / `sandbox_create` instead of `tokio::fs::*`.
- **`src/engine/local_cache.rs:170, 351`**: `cache_artifact_locally` + `artifacts_from_local_cache` use `block_or_inline`.
- **`src/plugingo/provider.rs:411, 1441, 1491`**: `list_packages`, `read_golist_package`, `read_golist_package_addrs` use `block_or_inline`. The read of `go.mod` changed from `tokio::fs::read_to_string` to `std::fs::read_to_string` inside `block_or_inline`.
- **`src/pluginbuildfile/run_file.rs:544` (`run_pkg`)** and **`src/pluginbuildfile/provider.rs:190` (`list_packages`)**: `block_or_inline`.
- **`src/main.rs:51, 55`**: `signal(SIGTTOU, SIG_IGN)` + `signal(SIGTTIN, SIG_IGN)` at startup. This is an independent fix for a SEPARATE deadlock symptom (process stopped, `state == T`).
  - A test subprocess (the Go test runner) takes the foreground process group and exits without restoring it. The next TUI `tcsetattr` then signals SIGTTOU back to heph3, and the kernel stops the process.
  - Without this fix, that stop kept hiding the waker problem from the investigation.

`heph_DISABLE_REAPER=1` (`src/process_supervisor/mod.rs:37`) was kept as a debug setting. It bypasses both the supervisor sidecar and the watcher, and falls back to `tokio::process::Child::wait().await`. It helps to find out whether a hang is in this layer.

## Diagnosis methodology

The phase histogram from `heph_PHASE_TRACE=1` gave the decisive evidence:

```
grep -nE "^    inv [0-9]+ @ " /tmp/heph.log | awk -F'@ ' '{print $2}' | sort | uniq -c | sort -rn
```

In the failing run it showed N invocations stuck at `wait_polling:rx_await`, and many more waiting behind them at `execute:semaphore_acquire`. With the watcher + `recv()` inside `block_in_place`, that phase disappeared. The next hang appeared at `execute_cache:cache_locally` (also `spawn_blocking`), then at `buildfile_pkg` (also `spawn_blocking`). Each `spawn_blocking` site on the hot path had to be converted in turn.

Live diagnostics during a hang:

```bash
# phase histogram
grep -nE "^    inv [0-9]+ @ " /tmp/heph.log | awk -F'@ ' '{print $2}' | sort | uniq -c | sort -rn

# what each stuck invocation is waiting on
grep -nE "^    inv <id> ->" /tmp/heph.log

# live children vs zombies
PID=$(pgrep -nf '^.*heph3 r ')
pgrep -P $PID | xargs -I{} ps -o pid=,stat=,etime=,command= -p {} 2>/dev/null
ps -A -o pid=,ppid=,stat=,command= | awk -v p=$PID '$2==p && $3 ~ /Z/'

# thread states
sample $PID 3 -mayDie
```

## Red herrings (chronological)

1. **Memoizer dependency cycle**: the phase trace ruled it out.
2. **Reaper / sidecar supervisor**: with `heph_DISABLE_REAPER=1` it still hung.
3. **`waitpid(pid, 0)` blocking-thread race**: macOS doesn't wake other waiters when tokio reaps first. We replaced it with WNOHANG polling. It still hung.
4. **`child.try_wait()` polling**: it reads the cache of tokio's starved reaper. It still hung.
5. **Spin-wait `waitpid(WNOHANG)` + `std::thread::sleep` on `block_in_place` worker**: this worked, but it burned CPU and lost the status on ECHILD races. It was the initial fix, and the watcher replaced it.
6. **EVFILT_PROC / pidfd watcher + `oneshot::Receiver::await`**: this moved the bug.
   - NOTE_EXIT fired, the watcher reaped, and oneshot.send fired. But the awaiting tokio task never polled again. `Waker::wake` from the watcher's OS thread depends on the same broken cross-thread wake path.
   - We replaced `.await` with `block_in_place + recv()`, to use kernel `thread::park` instead.
7. **SIGTTOU process stop masquerading as deadlock**: ignoring SIGTTOU/SIGTTIN at startup fixed it. It was unrelated, but it had to be fixed first, because it hid the real bug.

## What proved the fix-shape was correct

The decisive test was to remove the `spawn_blocking` sites from the hot path, one after the other. Each removal moved the hang to the next `spawn_blocking` site (visible as a different phase in the trace), never to a call based on `block_in_place`.

That result points at any cross-thread wake to a parked tokio task as the broken primitive. The kernel mechanisms (kqueue, SIGCHLD, std mpsc condvar) all worked. Tokio's delivery of a wake to a parked task did not. This is consistent with the `EVFILT_USER` hypothesis but does not isolate it.

## Caveats of the current fix

- **`block_in_place` parks a runtime worker and spawns a replacement from the blocking pool.** This was verified in tokio source `tokio/src/runtime/scheduler/multi_thread/worker.rs`: `block_in_place` calls `runtime::spawn_blocking(move || run(worker))` to host the migrated core.
  - Replacement workers count against `max_blocking_threads` (default 512).
  - With `2 × parallelism` execute permits, up to `2 × parallelism` workers may be parked at once. Each spawns a replacement, so the number of created workers grows with the number of permits.
  - Per tokio docs, if `max_blocking_threads` is saturated, `block_in_place` runs the closure inline on the calling worker without handing off the core. The runtime then cannot make progress on other tasks until the closure returns.
  - Tune `max_blocking_threads` if `2 × parallelism` is large.
- The watcher's reap path can synthesize `ExitStatus::from_raw(0)`. This happens if `waitpid(WNOHANG)` returns 0 or `ECHILD` after `NOTE_EXIT` fires (another reaper got there first). That is acceptable: we never reach the watcher recv for an explicitly-killed child, because the cancel arm in `pluginexec::run_inner` handles that path separately.
- **Linux only**: `tokio::process::Child::wait` was still used (`proc_exec/imp_linux.rs:12,124`) with `kill_on_drop(true)`.
  - On Drop tokio sends SIGKILL to the pid. If the kernel has already reused the pid, this could signal an unrelated process.
  - The window is microseconds, and `kill` returns ESRCH for unknown pids. We did not observe it in practice.
  - It does not concern macOS at all, because the watcher path doesn't use `tokio::process::Child`.
- The current-thread runtime (tests) goes through the same `block_or_inline` path, which falls back to a direct synchronous call. `Receiver::recv()` blocks the only thread, but the watcher runs on its own OS thread, so the wake still arrives. The tests passed.

## Ecosystem state

No off-the-shelf solution existed as of 2026-05-23.

- **tokio**: no formal fix. `mio::Waker` on macOS still used `EVFILT_USER`. No upstream patch.
- **smol / async-process**: a different driver. We did not test whether it avoids the same bug.
- **Buck2, Bazel, Cargo, rust-analyzer**: each uses non-tokio process management or non-async I/O for the relevant paths. So they would not use tokio's cross-thread waker the way heph does. We did not check whether any of them would hang at the scale of heph on a local macOS machine.

## Sites still using `spawn_blocking` / `tokio::fs`

These sites were not yet converted. They had lower priority, because they were not on the await chain that failed:

- `src/engine/result.rs:511` is the deferred sandbox cleanup. Nothing awaits its completion. If the spawn-blocking pool is exhausted, these jobs stay queued forever, but they block no waiter. (The dedicated `sandbox_cleaner` thread also handles this, see `src/engine/sandbox_cleaner.rs:33`.)
- `src/pluginnix/mod.rs:376, 381, 451, 457, 462, 468, 470` use `tokio::fs::*` to manage gcroots and to install the wrapper binary. They run outside the heavy subprocess load.

If new hangs appear with phases pointing at sites outside the converted set, apply the same `block_or_inline` pattern.

## Verification

- `cargo build` was clean.
- `cargo clippy --lib -- -D warnings` was clean.
- `cargo test --lib`: 519 passed, 2 ignored.
- `tests/process_watcher_stress.rs` ran 500 concurrent short-lived children, and every one resolved with its real exit status. It passed in ~8s.
- `heph_PHASE_TRACE=1 HEPH_MEMOIZER_STALL_SECS=30 HEPH_DEBUG_MEMOIZER_CYCLE=1 heph3 r --no-tui test //mgmt/go/lib/...` completed without hanging (the user confirmed this).
