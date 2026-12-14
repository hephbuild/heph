# Target retry

A target whose run fails for a reason its driver calls *retryable* (a
registry's 429, a dropped connection, a line of output you named) is run
again by the **engine**. Between attempts the target holds nothing it
acquired to run: its cpu, memory and pools, its sandbox, its scratch and its
credentials all go back.

```python
target(
    name = "push",
    driver = "oci.push",
    image = "//app:image",
    ref = "registry.example.com/app:1",
    retry = {"max_retries": 8, "backoff": {"initial": "500ms", "max": "1m"}},
)

bash(
    name = "integration",
    run = "./run-integration-tests.sh",
    retry_on_log = ["(?i)connection reset by peer", "TOOMANYREQUESTS"],
)
```

Only a failure the driver **marked** retryable is retried. There is no switch
that retries every failure, and no retry on exit codes.

## The `retry` field

`retry` is a field of `target()` itself, like `approval`: the engine owns it,
and no driver sees it. It takes one of these shapes:

```python
retry = True                    # on, with the driver's default or the engine's
retry = False                   # off, even if the driver advertises a default
retry = 5                       # shorthand for {"max_retries": 5}
retry = {
    "enabled": True,            # default True once a map is given
    "max_retries": 3,           # retries after the first attempt; 0 = never retry; at most 100
    "backoff": {"initial": "1s", "max": "30s", "multiplier": 2},
}
```

- `{}` is on, with every field inherited.
- `{"max_retries": 0}` over a driver's default means no retries.
- Durations use the same grammar as `timeout` (`"500ms"`, `"30s"`, `"1m"`,
  `"1h30m"`, or a whole number of seconds). A wait is kept in whole
  milliseconds; a non-zero wait under 1ms is refused.
- Refused at parse, naming the key: a wrong type, an unknown key,
  `max_retries` over 100, `initial` longer than `max`, a `multiplier` that is
  not finite or is under 1. `on_log` is refused with a pointer to
  `retry_on_log` (below).

## Resolution: target, driver, engine

The effective policy is resolved **field by field**. Each field comes from the
first of these that declares it:

1. the target's own `retry`;
2. the default its driver advertises;
3. the engine's defaults: `max_retries: 3`, `backoff: {initial: "1s", max:
   "30s", multiplier: 2}`.

Retrying is on when the target says `retry = True`, an int or a map, or when
the driver advertises a default. `retry = False` (or `{"enabled": False}`)
turns a driver's default off.

The drivers' defaults:

| Driver | Default | Marks retryable |
|---|---|---|
| `oci.push`, `oci.tag`, `oci.exists`, `oci.pull` | `{max_retries: 5, backoff: {initial: "500ms", max: "8s"}}` | HTTP 429 (or `TOOMANYREQUESTS`) and every 5xx (`http_status`) |
| `http_fetch` | the same | 429 and every 5xx (`http_status`); a request that failed before any answer (`transport`) |
| `exec`, `bash` | the engine's, **only** when `retry_on_log` is set | a failed exit whose output matched `retry_on_log` (`log_match`) |
| anything else, `go.download` included | none | nothing |

A driver that may mark a target's failure retryable advertises a default for
that target, and only then. `heph inspect retry` relies on it: a policy that
is enabled over a driver advertising nothing gets the note "enabled, but this
driver marks nothing retryable", because no failure of that target will ever
reach the policy.

`heph inspect retry <addr>` prints the resolved policy, each field with its
source (`target`, `driver` or `engine`); `--json` gives
`{addr, state, enabled, max_retries, max_attempts, backoff, driver,
driver_default, note}`, each resolved field as `{value, source}`. Nothing is
built.

The policy is resolved only when an attempt fails retryably. A run that
passes, or fails for good, pays nothing for it.

## `retry_on_log` (`exec`, `bash`)

```python
bash(name = "it", run = "...", retry_on_log = ["(?i)connection reset by peer", "TOOMANYREQUESTS"])
```

A list of regular expressions over bytes, compiled once at parse. A failed
exit whose output has a line matching one of them is marked
`Retryable { kind: log_match, detail: <pattern> }`.

- It applies to a **failed exit** only. An exit-0 run is never retried.
- Matching is **per line**. A pattern never spans lines, and one containing a
  literal `\n` is refused at parse, as is an invalid pattern.
- It runs on what the process wrote, **before redaction**: under
  `log_capture`, a line is matched before the host redacts it for `log.txt`.
  Nothing leaks, because the mark names only the pattern.
- Each stream keeps its own line buffer of at most **64 KiB**. A line longer
  than that is matched on its first 64 KiB and the rest is skipped up to the
  next newline. A trailing line with no newline is matched at the end, as
  received.
- When several patterns match one line, the first in the list wins. After the
  first match the scanner turns itself off.
- With `retry_on_log` unset, the scanner costs nothing per byte.
- On a run with no captured output there is nothing to scan: that is refused
  at parse where the config shows it, and fails the run loudly otherwise.

Setting `retry_on_log` makes `exec`/`bash` advertise the engine's defaults, so
the target retries without `retry = True`.

## What a retry holds, and what it releases

When an attempt fails retryably, the engine, in order:

1. removes the attempt's sandbox, the FUSE upper layer included, and waits
   for the removal to **finish**;
2. releases everything the execute acquired, in reverse order: the resource
   reservation (cpu, memory, custom pools, the sandbox slot), the execute
   lock, the credentials and the scratch slots;
3. waits the backoff, holding none of them;
4. runs the execute again from the top: scratch (a `--no-scratch` throwaway
   is created fresh), credentials (lapsed material is fetched again), the
   execute lock, then admission in its **original queue place**, a fresh
   sandbox and `${resource:…}` substituted from the new allotment.

With `cpu: 4` and a 30s backoff, those 4 CPUs go to other targets for the 30s.

What stays held through the whole retry is the **caller's revision write
lock** on `(addr, hashin)`, and the riding reads on the deps' results. That
write lock also holds the target's per-addr **gateway**, which is shared
across processes: another run of the same addr, at any hashin, in this
process or another, waits for the whole retry, backoffs included. It is also
why a retry does not look in the cache first: nothing else can have produced
this revision in the meantime.

Under FUSE the wait is at least the mount's entry TTL (1s), so the kernel
cannot show the next attempt a file the reclaim removed.

## Outcomes

Every record of a run that failed retryably, or passed after a retry, carries
`retry: {outcome, attempts, max_attempts, attempts_detail}`: on
`FailureRecord`, on the `ResultEnd` event and in `heph run --json`'s and
`heph inspect failure --json`'s output. It is absent on a first-try success
and on a cache hit.

| `outcome` | Meaning |
|---|---|
| `passed_after_retry` | a later attempt passed |
| `not_retryable` | the final failure was not marked retryable |
| `no_policy` | marked retryable, but neither the target nor its driver declares a policy; `retry = True` turns retrying on |
| `disabled` | marked retryable, but `retry = False` (or `{"enabled": False}`) turned it off |
| `exhausted` | every attempt the policy allows failed retryably |
| `abandoned` | an attempt timed out and did not stop within the timeout's grace |
| `still_running` | the driver could not confirm that nothing the attempt started is still running |
| `cancelled` | the build was stopped (Ctrl-C, `--fail-fast`) during an attempt or a backoff |

The value is a name, not a closed set: a newer heph may add one.

Attempts are numbered "attempt n of M" everywhere, where `M = max_retries +
1`. Each entry of `attempts_detail` is `{kind, detail, duration_ms,
backoff_ms, queue_wait_ms, log_offset}`. `kind` is `http_status`,
`transport`, `log_match`, `timeout` or `other` (a kind this heph does not
know, still retryable).

**Jitter is always on.** Each wait is drawn from the upper half of the
backoff (between half of it and all of it), so targets turned away together
do not all come back at the same moment. `backoff_ms` is the wait as
**actually waited**, jitter and the FUSE floor included, not the nominal
backoff.

Each retry emits an `ExecuteRetry { addr, attempt, max_attempts, kind,
detail, backoff_ms }` event; the TUI shows "retrying (attempt 2 of 4, 429)",
a pass after retries shows "ok after 3 attempts", and the end of the run
counts the targets that needed retries. A retried attempt prints no `✗`
line.

## Logs

A retried run keeps every attempt in one log. Each attempt that is retried is
closed by a header line, written unredacted:

```
── attempt n of M: <kind>: <detail> ──
```

(`── attempt 1 of 4: http_status: 429 ──`; a detail that is empty leaves out
its `: `). `heph log -f` follows the attempts as they run.

- **The cache** holds the passing attempt's log only. Earlier attempts never
  reach the local or the remote cache, and only the passing attempt's outputs
  are cached.
- **The failure slot**'s `log.txt` (`heph inspect failure`) holds the
  attempts under their headers, bounded: the final attempt whole, the last
  256 KiB of each of the 10 most recent earlier attempts, and of every older
  one its header only, with a line saying how much was dropped.

A failed attempt that will be retried does no `in_place` write-back and fills
no failure slot. Only the final failure does.

## Timeouts

`timeout` (`docs/TIMEOUTS.md`) bounds **each attempt**, with a fresh clock. A
timed-out attempt that stopped within the grace is marked retryable by the
engine itself (`kind: timeout`). One that was abandoned (it did not stop
within 10s of being cancelled) is never retried: its process may still be
running (`abandoned`).

`ResultEnd.timed_out` describes the final attempt: it is set when that
attempt timed out, and unset when it failed for another reason, whatever the
earlier attempts did.

## Nothing still running

An attempt is retried only when nothing it started is still running, so the
next attempt, or another run that takes the execute lock in the gap, starts
from a clean directory.

- `exec`/`bash`, on a failed exit it is about to mark retryable, kill what is
  left of the run's process group and reap it first. If the group cannot be
  confirmed empty, the failure is not marked, and the outcome is
  `still_running`.
- **Under a runner** (`runner = …`, `docs/EXEC_RUNNERS.md`) the group lives in
  the runner. Only a **session runner's agent** can confirm it: on every
  failed exit the agent kills, reaps and confirms its own group, and reports
  it. A wrap runner or a plugin runner never confirms it, so its failure is
  never marked retryable and the outcome is `still_running`.
- **A process that leaves its process group is outside this rule** (E3): a
  tool that calls `setsid`, a daemon, a container started through `dockerd`
  with the sandbox bind-mounted. It survives the kill, and the group can look
  empty. Such a target writes after its own exit and is **not hermetic even
  without retry**; retry does not make it worse, and heph does not detect it.
  The same on every OS.

## Not retried

- Anything but the driver's own run: spec and def resolution, input fetches,
  cache reads and writes, sandbox preparation, credential presentation. Each
  has its own error path.
- A `--shell` run, which is interactive.
- A failure during a cancelled build: a retryable mark on a cancelled attempt
  is ignored, and a cancel during a backoff ends the target at once as
  cancelled.

## Nothing about retry reaches a hash

- A target's `retry` is kept off every def hash, as `approval` is. The
  engine **takes it off the spec before any driver parses it**
  (`EngineTargetSpec::retry`), and leaves it out of the `ParseRequest` it
  sends a plugin, so a driver that hashes its whole spec cannot pick it up.
- A driver's advertised default (`TargetDef.retry`) and exec's
  `retry_on_log` are unhashed, as `resources` and `timeout` are. Editing
  either keeps the cache hit.
- The attempt number never reaches argv, env or files.

So a target's outputs **must not depend on how many attempts it took**.
`retry_hash::spec_retry_is_unhashed` (`crates/e2e`) checks the first rule for
every registered driver.

## Plugins

A driver marks a failure with `Retryable { kind, detail }` on its own run
error (`hplugin::error::Retryable`), which crosses the ABI as
`RunFailure.retryable`, and the "not confirmed over" fact with
`StillRunning`, as `RunFailure.still_running` (ABI 0.24.1,
`crates/plugin-stabby/ABI_VERSIONING.md`). The engine reads both from the
error's chain, never from its text. A driver advertises its default with
`TargetDef.retry`, one shared `Arc` per driver, and must not declare an
option named `retry`: registration refuses it.
