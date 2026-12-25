# Concurrency folklore re-measurements — 2026-07-31

Two load-bearing claims in the tree cited evidence that was gitignored (and, for
the first, since overwritten). Both were re-tested on 2026-07-31. Environment:
macOS 26.5.2, arm64 (10-core M-series), tokio 1.52.3 (the version pinned in
`Cargo.lock`), release builds, no other load on the machine, runs strictly
serial.

## 1. `block_in_place` "0.94 → 0.74 concurrency regression" (#180)

**Claim** (`crates/core/src/blocking.rs` module doc, PR #180 body):
`tokio::task::block_in_place` measured a concurrency regression 0.94 → 0.74 vs
the dedicated `hcore::blocking` pool. The raw data lived in a gitignored
`ai-docs/PERFORMANCE.md` that has since been rewritten; the workload, the host,
and even the metric's definition are unrecoverable.

**Method.** Env-gated variant in `hcore::blocking::run`: with
`HEPH_BENCH_BLOCK_IN_PLACE` set, every job runs via
`tokio::task::block_in_place(catch_unwind(f))` instead of being queued to the
pool. One binary serves both sides (no build-to-build variance); the candidate
side is a wrapper script exporting the env var. `heph-bench` Tier A
(`run inprocess`, interleaved reps), default corpus: 1000 bash targets across
100 packages, seed 0.

**Results** (candidate = `block_in_place`, baseline = dedicated pool):

| Scenario | Baseline (ms) | Candidate (ms) | Delta | Threshold | Verdict |
|---|---:|---:|---:|---:|---|
| cold | 19558.2 (n=5) | 19334.3 (n=5) | −1.1% | 8.0% | ok |
| full-hit | 963.5 (n=8) | 990.4 (n=8) | +2.8% | 15.3% | ok |
| incremental | 1015.0 (n=6) | 1036.1 (n=6) | +2.1% | 44.4% | ok |

**Verdict: not reproduced.** Parity within noise on all three scenarios. The
mild slowdowns on the short-job-dominated scenarios (full-hit, incremental) are
directionally consistent with per-call handoff overhead but well under the
noise thresholds.

**What this does and does not change.**

- The 0.94→0.74 figure should no longer be cited as the primary justification
  for `hcore::blocking` — on the current code, on this host, at this corpus
  size, it is not there.
- The pool's other two justifications are untouched and remain sufficient:
  inline-on-worker execution parks the runtime (reactor + timer wheel) — the
  hang #180 actually fixed — and `block_in_place`/`spawn_blocking` require a
  runtime context that does not exist when a cdylib plugin's future is polled
  by a host worker.
- Caveats: the original measurement's workload (a real monorepo with the go
  plugin and remote cache), host (possibly Linux, possibly 2–4 core CI shape),
  and era (#180-vintage code) are all different. Tier A exercises bash targets
  with no plugin seam. A low-core-count re-run on Linux would strengthen the
  verdict; this run refutes the number only for the macOS/many-core shape.

## 2. macOS dropped cross-thread wake (`docs/RCA_MACOS_WAKER.md`)

**Claim.** Tokio's cross-thread waker (mio `EVFILT_USER` on kqueue) can drop
wake-ups on macOS under heavy load, stranding any task awaiting an off-runtime
wake — the RCA's confirmed-affected primitives were `spawn_blocking` JoinHandle
awaits and `oneshot` with a `std::thread` sender. No isolated reproducer
existed.

**Method.** Standalone stress binary (source in the appendix), tokio pinned to
1.52.3, exercising all RCA-affected primitives concurrently with per-slot
progress watermarks and a pure-`std` watchdog (20 s stall threshold):

- `spawn_blocking` storm — 4×workers loops of 500 µs blocking jobs
- cross-thread `oneshot` — senders fired from dedicated std threads
- `tokio::process` child churn (`/usr/bin/true`) — SIGCHLD reaper path
- task-spawn churn + `tokio::fs` traffic (routes through `spawn_blocking`)

Two configurations, 9 minutes each: `workers = 10` (field shape) and
`workers = 2` (CI shape — fewest rescuer polls if a wake is lost).

**Results.**

| Config | Duration | Total completed awaits | Stalls > 20 s |
|---|---:|---:|---:|
| 10 workers | 540 s | 27,422,082 | 0 |
| 2 workers | 540 s | 12,648,232 | 0 |

**Verdict: not reproduced** — ~40M cross-thread wake deliveries with zero
losses on the exact tokio version heph ships. This does not prove the field
failure impossible (it had FUSE, memory pressure, hundreds of live processes,
and hours of sustained load; the RCA itself never isolated a reproducer), but
it is strong evidence that the *plain* primitives are not broken on current
macOS + tokio 1.52.3, i.e. the hazard should be treated as a defense-in-depth
concern, not a prohibition.

**Consequences if a longer/harsher campaign also fails to reproduce:**
`spawn_blocking` and off-runtime `oneshot` awaits become usable again on
host-side paths, which unblocks simplification of `sandbox_cleaner`'s no-tokio
stance, the macOS `proc_exec` condvar loops, and the TUI's
tick-as-only-unlosable-wake reasoning. The `hcore::blocking` pool itself is
justified independently (no-runtime-context at the plugin seam, see above).

## 3. A plugin cdylib cannot use a default mimalloc build on macOS (2026-12-25)

**Question.** Only the `heph` binary sets `mimalloc` (`src/main.rs`). A cdylib
links its own allocator, so every plugin runs on the system one. Should each set
mimalloc too?

**On macOS it crashes.** mimalloc keeps its per-thread heap in *hard-coded*
thread-local slots there (108 and 109 in v3, 89 in v2: `MI_TLS_MODEL_FIXED_SLOT`
in its `prim.h`). Two copies in one process, the host's and the plugin's, read
and write each other's heap pointer on every thread both run on.

**Method.** A host binary and a cdylib, both release builds with `mimalloc`
0.1.52 (libmimalloc-sys 0.1.49, v3.3.2), on macOS 27.2 arm64. Eight host threads call into the cdylib,
which allocates, calls back into the host (which allocates and frees), and frees.
The source is in the appendix.

| Plugin's allocator | Runs | Result |
|---|---:|---|
| system | 8 | all pass |
| mimalloc | 8 | all crash (SIGSEGV or SIGBUS) |
| mimalloc, built with `-DMI_HAS_TLS_SLOT=0` | 5 | all pass |

**A build setting fixes it.** `MI_HAS_TLS_SLOT=0` makes that copy ask macOS for a
thread-local key of its own (`pthread_getspecific`) instead. mimalloc's source
says this "also works but a bit slower". The `mimalloc` crate has no feature for
it, so it has to come through `CFLAGS`. heph's `.cargo/config.toml` sets it for the
host and every shipped plugin.

**It needs a second setting.** With a key of its own, mimalloc deletes the key in
its exit handler, and a thread that allocates after that gets null, so Rust aborts.
Twelve threads allocating while `main` calls `exit(0)`: 0 of 150 runs aborted, and
40 of 40 once an exit handler held the process open for 20 ms after mimalloc's.
Fixed slots, or mimalloc's `destroy_on_exit` option at 2 (skip the exit handler):
0 of 40. `crates/allocator` sets the option, and its test is that program.

**What it costs.** Nanoseconds per allocate-and-free of 16 to 527 bytes, median of
7 interleaved runs on a 12-core Mac at a load of 17. The program does nothing else, so
a build sees far less of any difference:

| | 1 thread | 6 threads | freed on another thread |
|---|---:|---:|---:|
| system | 17.1 | 65.9 | 61.2 |
| mimalloc, fixed slots | 4.3 | 10.4 | 31.8 |
| mimalloc, `MI_HAS_TLS_SLOT=0` | 5.8 | 12.0 | 33.8 |

The host pays the last two rows' difference on macOS, and the plugins gain the
first and last rows'. Fixed slots in the host with `MI_HAS_TLS_SLOT=0` in the
plugins is sound too (it is the pair tested above), but takes two cargo
invocations, since one builds a single mimalloc.

From its source, not run here: on Linux mimalloc uses an ordinary thread-local,
hidden in each library, so two copies do not share it. A dlopened copy needs the `local_dynamic_tls` feature: the
default `initial-exec` model draws on a small reserve glibc keeps for libraries
loaded after start.

## 4. Lower priority for child processes: no effect seen on macOS (2026-12-25)

**Question.** heph fills every core with compilers. If its own runtime workers
wait behind them for a core, running children at a lower priority would help.

**Method.** A tokio 1.54.1 runtime with one worker per core drives a 1 ms
heartbeat while 24 CPU-bound children run through it on 12 cores, at `nice 0` or
`nice 10`. Six interleaved rounds after a warm-up, on macOS 27.2 arm64, while other
builds kept the machine at a load of 28 to 40. Median of the six, with the range:

| | `nice 0` | `nice 10` |
|---|---:|---:|
| wall time (ms) | 1440 (1404–1557) | 1460 (1388–1613) |
| heartbeat p50 (ms) | 2.5 | 2.5 |
| heartbeat p99 (ms) | 9.0 (7.8–11.2) | 8.8 (4.5–12.0) |
| wakes over 10 ms, of about 520 | 5 (4–8) | 5 (3–9) |

**Verdict: inconclusive**, so heph leaves children at its own priority. No
difference showed, but the other builds ran at normal priority and competed with
the runtime either way, which could hide one. An idle machine would settle it.
The delays are real: about 1% of wakes come over 10 ms late. Linux schedules
differently and was not measured. `HEPH_LT_BURN` and `HEPH_LT_NICE` on the
`cache_load` harness run the same comparison through the real engine.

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

`src/main.rs`: see `docs/waker_repro.rs` (checked in next to this file, exactly
as run).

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
