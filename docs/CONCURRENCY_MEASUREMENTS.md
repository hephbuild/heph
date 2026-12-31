# Concurrency folklore re-measurements — 2026-07-31

This page records measurements of concurrency claims that heph's design rested
on. Sections 1 and 2 re-tested two claims on 2026-07-31. Their evidence was in
gitignored files, and the evidence for the first had been overwritten.

The environment of sections 1 and 2 was macOS 26.5.2 on arm64 (10-core
M-series), with tokio 1.52.3 (the version pinned in `Cargo.lock` at that time).
The builds were release builds, nothing else ran on the machine, and the runs
were strictly serial.

## 1. `block_in_place` "0.94 → 0.74 concurrency regression"

**Claim** (the body of
[the PR that added the pool](https://github.com/hephbuild/heph/pull/180), and at
that time the module doc of `crates/core/src/blocking.rs`): `tokio::task::block_in_place` measured a
concurrency regression 0.94 → 0.74 against the dedicated thread pool that
`hcore::blocking` had then. The raw data was in a gitignored
`ai-docs/PERFORMANCE.md` that was later rewritten. The workload, the host, and
the definition of the metric cannot be recovered.

**Method.** `hcore::blocking::run` got a variant behind an environment variable.
With `HEPH_BENCH_BLOCK_IN_PLACE` set, every job ran through
`tokio::task::block_in_place(catch_unwind(f))` instead of going to the pool. Both
sides used one binary, so no difference came from the build. The candidate side
was a wrapper script that exported the variable. The benchmark was `heph-bench`
Tier A (`run inprocess`, interleaved reps) on the default corpus: 1000 bash
targets across 100 packages, seed 0.

**Results** (candidate = `block_in_place`, baseline = dedicated pool):

| Scenario | Baseline (ms) | Candidate (ms) | Delta | Threshold | Verdict |
|---|---:|---:|---:|---:|---|
| cold | 19558.2 (n=5) | 19334.3 (n=5) | −1.1% | 8.0% | ok |
| full-hit | 963.5 (n=8) | 990.4 (n=8) | +2.8% | 15.3% | ok |
| incremental | 1015.0 (n=6) | 1036.1 (n=6) | +2.1% | 44.4% | ok |

**Verdict: not reproduced.** The two sides were equal within noise in all three
scenarios. Short jobs dominate the full-hit and incremental scenarios. Their small
slowdowns fit the cost of a handoff per call, but are well under the noise
thresholds.

**What this does and does not change.**

- The 0.94→0.74 figure is not a reason for the design of `hcore::blocking`. It
  did not appear with the code of that date, on this host, at this corpus size.
  The module doc of `crates/core/src/blocking.rs` does not cite the figure.
- One reason for `hcore::blocking` does not depend on the figure. A job that runs
  inline on a worker blocks the runtime, with its reactor and its timers.
  [The PR that added the pool](https://github.com/hephbuild/heph/pull/180) fixed
  that hang.
- The dedicated pool had one more reason at that time. `block_in_place` and
  `spawn_blocking` need a runtime context, and there was none when a host worker
  polled the future of a cdylib plugin. That reason is gone: calls between heph
  and a plugin library run as tasks on a runtime, on both sides. So
  `hcore::blocking` runs its jobs on tokio's blocking pool, with a semaphore as
  the bound: https://github.com/hephbuild/heph/pull/313.
- Limits of this result: the original measurement had another workload (a real
  monorepo with the go plugin and remote cache), and older code (from the time the pool was added).
  It also had another host, possibly Linux, possibly a CI runner with 2–4 cores.
  Tier A runs bash targets and calls no plugin library. A run on Linux with few
  cores would strengthen the verdict. This run refutes the number only for macOS
  with many cores.

## 2. macOS dropped cross-thread wake (`docs/RCA_MACOS_WAKER.md`)

**Claim.** Tokio's cross-thread waker (mio `EVFILT_USER` on kqueue) can drop
wake-ups on macOS under heavy load. A task that awaits a wake from outside the
runtime then waits forever. The RCA confirmed two affected primitives: awaits of
a `spawn_blocking` JoinHandle, and `oneshot` with a `std::thread` sender. No
isolated reproducer existed.

**Method.** The test was a standalone stress binary (source in the appendix) with
tokio pinned to 1.52.3. It used all the primitives that the RCA names, at the same
time. It recorded the progress of each slot, and a watchdog written only with
`std` reported a stall after 20 s:

- many `spawn_blocking` jobs: 4×workers loops of 500 µs blocking jobs;
- cross-thread `oneshot`: dedicated std threads sent the values;
- many short `tokio::process` children (`/usr/bin/true`): the SIGCHLD reaper path;
- many short tasks, and `tokio::fs` traffic (which goes through `spawn_blocking`).

There were two configurations, 9 minutes each. `workers = 10` is like the machine
that showed the hang. `workers = 2` is like CI: it has the fewest other polls that
could hide a lost wake.

**Results.**

| Config | Duration | Total completed awaits | Stalls > 20 s |
|---|---:|---:|---:|
| 10 workers | 540 s | 27,422,082 | 0 |
| 2 workers | 540 s | 12,648,232 | 0 |

**Verdict: not reproduced.** There were ~40M cross-thread wake deliveries with
zero losses, on the tokio version that heph shipped at that time.

This does not prove that the failure seen in real use is impossible. That failure
had FUSE, memory pressure, hundreds of live processes, and hours of sustained
load. The RCA itself never isolated a reproducer. But the result is strong
evidence that the *plain* primitives work on macOS 26.5.2 with tokio 1.52.3. So
treat the hazard as a reason for an extra safeguard, not as a prohibition.

**Consequences.** `hcore::blocking` awaits a `spawn_blocking` JoinHandle, so it
relies on tokio's cross-thread wake. Three places still avoid that wake:

- `sandbox_cleaner` runs its jobs on its own OS threads. It needs those threads
  for another reason too: its jobs need a long-lived owner.
- The macOS `proc_exec` loops wait on a condvar.
- The TUI relies on its tick as the only wake that cannot be lost.

If a longer and harder test also fails to reproduce the loss, these three can be
simplified.

## 3. A plugin cdylib cannot use a default mimalloc build on macOS (2026-12-25)

**Question.** Only the `heph` binary sets `mimalloc` (`src/main.rs`). A cdylib
links its own allocator, so every plugin runs on the system one. Should each set
mimalloc too?

**On macOS it crashes.** mimalloc keeps its per-thread heap in *hard-coded*
thread-local slots there (108 and 109 in v3, 89 in v2: `MI_TLS_MODEL_FIXED_SLOT`
in its `prim.h`). The host and the plugin then have two copies in one process. On
every thread that both run on, each copy reads and writes the heap pointer of the
other.

**Method.** The test had a host binary and a cdylib, both release builds with
`mimalloc` 0.1.52 (libmimalloc-sys 0.1.49, v3.3.2), on macOS 27.2 arm64. Eight
host threads called into the cdylib. The cdylib allocated, called back into the
host (which allocated and freed), and freed. The source is in the appendix.

| Plugin's allocator | Runs | Result |
|---|---:|---|
| system | 8 | all pass |
| mimalloc | 8 | all crash (SIGSEGV or SIGBUS) |
| mimalloc, built with `-DMI_HAS_TLS_SLOT=0` | 5 | all pass |

**A build setting fixes it.** `MI_HAS_TLS_SLOT=0` makes that copy ask macOS for a
thread-local key of its own (`pthread_getspecific`) instead. mimalloc's source
says this "also works but a bit slower". The `mimalloc` crate has no feature for
it, so it has to come through `CFLAGS`. Nobody has measured whether a plugin gains
anything from mimalloc, with or without that cost.

**Linux was not tested.** From its source, mimalloc uses an ordinary thread-local
there, hidden in each library, so two copies do not share it. A dlopened copy
needs the `local_dynamic_tls` feature. The default `initial-exec` model uses a
small reserve that glibc keeps for libraries loaded after start.

## 4. Lower priority for child processes: no effect seen on macOS (2026-12-25)

**Question.** heph fills every core with compilers. If its own runtime workers
wait behind them for a core, running children at a lower priority would help.

**Method.** A tokio 1.54.1 runtime with one worker per core drove a 1 ms
heartbeat. At the same time, 24 CPU-bound children ran through it on 12 cores, at
`nice 0` or `nice 10`. There were six interleaved rounds after a warm-up, on macOS
27.2 arm64. Other builds kept the machine at a load of 28 to 40. The table gives
the median of the six, with the range:

| | `nice 0` | `nice 10` |
|---|---:|---:|
| wall time (ms) | 1440 (1404–1557) | 1460 (1388–1613) |
| heartbeat p50 (ms) | 2.5 | 2.5 |
| heartbeat p99 (ms) | 9.0 (7.8–11.2) | 8.8 (4.5–12.0) |
| wakes over 10 ms, of about 520 | 5 (4–8) | 5 (3–9) |

**Verdict: inconclusive**, so heph leaves children at its own priority. The
measurement showed no difference. But the other builds ran at normal priority and
competed with the runtime in both cases, which could hide one. A run on an idle
machine would answer the question. The delays are real: about 1% of wakes came
over 10 ms late. Linux schedules differently and was not measured. `HEPH_LT_BURN`
and `HEPH_LT_NICE` on the `cache_load` harness run the same comparison through the
real engine.

## Appendix: waker stress reproducer

`Cargo.toml`:

```toml
[package]
name = "waker-repro"
version = "0.1.0"
edition = "2021"

[dependencies]
tokio = { version = "=1.52.3", features = ["full"] }

[profile.release]
debug = true
```

`src/main.rs` is `docs/waker_repro.rs`, next to this file, exactly as it was
run.

## Appendix: two mimallocs in one process

The cdylib (`crate-type = ["cdylib"]`), built with and without its `mi` feature:

```rust
#[cfg(feature="mi")]
#[global_allocator]
static G: mimalloc::MiMalloc = mimalloc::MiMalloc;
type Cb = extern "C" fn(usize) -> usize;
/// Allocates here, calls back into the host (which allocates and frees), then frees here.
#[unsafe(no_mangle)]
pub extern "C" fn work(n: usize, cb: Cb) -> usize {
    let mut keep: Vec<Vec<u8>> = Vec::new();
    for i in 0..n { keep.push(vec![(i % 251) as u8; 16 + (i * 37) % 3000]); if i % 8 == 0 { cb(i); } if i % 3 == 0 { keep.swap_remove(i % keep.len()); } }
    keep.iter().map(|v| { assert!(v.iter().all(|b| *b == v[0]), "plugin memory corrupted"); v.len() }).sum()
}
```

The host, given the cdylib's path:

```rust
#[global_allocator]
static G: mimalloc::MiMalloc = mimalloc::MiMalloc;
extern "C" fn cb(i: usize) -> usize { let v = vec![i as u8; 64 + i % 900]; std::hint::black_box(&v); v.len() }
fn main() {
    let lib = Box::leak(Box::new(unsafe { libloading::Library::new(std::env::args().nth(1).unwrap()) }.unwrap()));
    let work: libloading::Symbol<extern "C" fn(usize, extern "C" fn(usize) -> usize) -> usize> = unsafe { lib.get(b"work") }.unwrap();
    let work = *work;
    let hs: Vec<_> = (0..8).map(|_| std::thread::spawn(move || {
        let mut mine: Vec<Vec<u8>> = Vec::new(); let mut t = 0;
        for r in 0..50 { mine.push(vec![r as u8; 500 + r]); t += work(2000, cb); }
        for (r, v) in mine.iter().enumerate() { assert!(v.iter().all(|b| *b == r as u8), "host memory corrupted"); }
        t })).collect();
    let t: usize = hs.into_iter().map(|h| h.join().unwrap()).sum();
    println!("ok {t}");
}
```
