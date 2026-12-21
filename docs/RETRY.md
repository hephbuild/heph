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
built. It does not say whether the target's runner lets a failure be
retried: see [Nothing still running](#nothing-still-running).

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
- `$` matches at the end of what is matched. On a line longer than 64 KiB
  that is the cut, not the line's real end, so `error$` can match a line
  whose 64 KiB happen to end in `error`.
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

`--keep-failed-sandboxes` keeps **only the final attempt's** sandbox. Every
retried attempt's sandbox is removed before the next attempt starts (step 1),
so there is no earlier sandbox to keep; what an earlier attempt printed is in
the log (see [Logs](#logs)).

Deferred values (`${read://…}`, `docs/DEFERRED_VALUES.md`) are read **once
per run**, and every attempt uses that value. The target's hashin covers the
producer's content, and the producer cannot change while the retry holds its
lock, so a later attempt has nothing new to read.

## Outcomes

Every record of a run that failed retryably, or passed after a retry, carries
`retry: {outcome, attempts, max_attempts, attempts_detail}`: on
`FailureRecord`, on the `ResultEnd` event and in `heph run --json`'s and
`heph inspect failure --json`'s output.

The block is there only once the policy was resolved, which happens when a
failure needed it (see [Resolution](#resolution-target-driver-engine)). So:

- A first-try success and a cache hit carry no block.
- A first-try failure that is not retryable carries no block. `not_retryable`
  appears only after at least one retry: an earlier attempt failed
  retryably, and the final one failed for another reason.
- A first attempt that was **abandoned** at its timeout, or that its driver
  could not confirm over, does carry a block (`abandoned` or `still_running`,
  attempt 1 of M): both would have been retryable.

| `outcome` | Meaning | What to do |
|---|---|---|
| `passed_after_retry` | a later attempt passed | nothing; if it happens often, find out why the first attempt fails |
| `not_retryable` | an earlier attempt was retried, and the final failure was not marked retryable | read the final attempt's error: it is a real failure |
| `no_policy` | marked retryable, but neither the target nor its driver declares a policy | add `retry = True` to the target if the failure is transient |
| `disabled` | marked retryable, but `retry = False` (or `{"enabled": False}`) turned it off | nothing, unless the target should retry: then remove the `False` |
| `exhausted` | every attempt the policy allows failed retryably | the cause outlasted the backoff: raise `max_retries` or `backoff.max`, or cap concurrency with a `resources` pool when it is a rate limit |
| `abandoned` | an attempt timed out and did not stop within the timeout's grace | make the target end on SIGINT, or raise its `timeout` |
| `still_running` | the driver could not confirm that nothing the attempt started is still running | see [Nothing still running](#nothing-still-running): use a session runner, or no runner |
| `cancelled` | the build was stopped (Ctrl-C, `--fail-fast`) during an attempt or a backoff | nothing: the target was not finished |

The value is a name, not a closed set: a newer heph may add one.

A pass after a retry is reported once per request. The request keeps its
block by addr, and the first `ResultEnd` for that addr in the request takes
it. A later `ResultEnd` for the same addr in the same request (a cache hit,
for example) carries no block.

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

One final failure fills its slot without the execute lock: a retry that
fails to take its scratch slots, credentials, execute lock or admission
again. The lock is not held at that point. If another process's passing run
cleared the slot in the meantime, this fill lands after it, and `heph inspect
failure` shows a failure older than that pass until the target's next run
clears it. This is accepted: taking the lock again only to write a failure
would make a failed acquisition wait on the lock it just failed to get.

## A worked example

```python
bash(
    name = "fetch",
    run = "curl -fsS https://example.com/data -o data",
    out = "data",
    retry = 2,
    retry_on_log = ["(?i)connection reset by peer"],
)
```

`heph inspect retry //svc:fetch --json` shows the resolved policy, before
anything runs:

```json
{
  "addr": "//svc:fetch",
  "state": "enabled",
  "enabled": {"value": true, "source": "target"},
  "max_retries": {"value": 2, "source": "target"},
  "max_attempts": 3,
  "backoff": {
    "initial_ms": {"value": 1000, "source": "engine"},
    "max_ms": {"value": 30000, "source": "engine"},
    "multiplier": {"value": 2.0, "source": "engine"}
  },
  "driver": "bash",
  "driver_default": true,
  "note": null
}
```

Suppose every attempt has its connection reset. The failure slot's `log.txt`
(`heph inspect failure //svc:fetch` says where it is) holds the three
attempts. The two retried ones are each closed by a header; the final one is
not retried, so it has none:

```
curl: (56) Recv failure: Connection reset by peer
── attempt 1 of 3: log_match: (?i)connection reset by peer ──
curl: (56) Recv failure: Connection reset by peer
── attempt 2 of 3: log_match: (?i)connection reset by peer ──
curl: (56) Recv failure: Connection reset by peer
```

The `retry` block of its record, in `heph run --json` and `heph inspect
failure --json`:

```json
"retry": {
  "outcome": "exhausted",
  "attempts": 3,
  "max_attempts": 3,
  "attempts_detail": [
    {"kind": "log_match", "detail": "(?i)connection reset by peer",
     "duration_ms": 412, "backoff_ms": 734, "queue_wait_ms": 0, "log_offset": 0},
    {"kind": "log_match", "detail": "(?i)connection reset by peer",
     "duration_ms": 398, "backoff_ms": 1610, "queue_wait_ms": 12, "log_offset": 120},
    {"kind": "log_match", "detail": "(?i)connection reset by peer",
     "duration_ms": 405, "backoff_ms": 0, "queue_wait_ms": 0, "log_offset": 240}
  ]
}
```

The waits are drawn from the upper half of 1s, then of 2s, and the last
attempt waits for nothing. `log_offset` is where each attempt starts in that
`log.txt`. A field with no value (`kind` on an attempt that failed for good, an
empty `detail`, a `log_offset` the log does not keep) is left out.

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
  `still_running`. The same check runs on an attempt stopped at its
  `timeout`, which the engine would retry.
- **Under a runner** (`runner = …`, `docs/EXEC_RUNNERS.md`) the group lives in
  the runner. Only a **session runner's agent** can confirm it: on every
  failed exit, and on a stop, the agent kills, reaps and confirms its own
  group, and reports it. A wrap runner or a plugin runner never confirms it.
- The agent kills that group for **every** target that fails or is
  cancelled, with or without a retry policy. A target that leaves a
  background process running on purpose inside a session runner loses it.

Which runs end `still_running` instead of being retried:

| Runs under | A `retry_on_log` match | A timed-out attempt |
|---|---|---|
| no runner | retried, once the group is confirmed empty | retried, once the group is confirmed empty |
| a session runner (agent) | retried, once the agent reports the group empty | retried, once the agent reports the group empty |
| a wrap runner | `still_running` | `still_running` |
| a plugin runner | `still_running` | `still_running` |

A failure that ends `still_running` carries a hint: "the failure would have
been retried (…), but heph retries only once every process the run started
has exited: use a runner that confirms it (a session runner), or drop the
runner". The part in brackets is the driver's reason, also the attempt's
`detail` in the record.

`heph inspect retry` cannot see which runner will confirm the group. It
shows the resolved policy only. A `retry_on_log` target under a wrap runner
or a plugin runner shows as enabled there, but each matched failure ends
`still_running`.

A user's stop (Ctrl-C, `--fail-fast`) is never retried, so `exec` skips the
check and does not wait for an agent's report then. A timed-out attempt
under a session runner does wait for the report, up to about 5s: the 2s
cancel grace, 2s for the agent to kill the group, and 1s of slack. The first
cancel of the run decides which case applies. A user's stop that lands after
a timeout has already cancelled the run therefore waits too, at most those
5s.

**Known gap: a timed-out run of another driver is retried unconfirmed.** The
engine retries any attempt that timed out and stopped within the grace,
unless its driver marks it `still_running`. Only `exec`/`bash` check the
group first. A driver that spawns processes through `execrunner` without a
process group of their own (plugin-go's tools, for example) is retried
without confirming that those processes have exited. Closing this is a
follow-up.

**A zombie on Linux keeps the group non-empty.** A killed process stays in
its group as a zombie until its parent reaps it. When that parent is a pid 1
that does not reap (a GitHub Actions `container:` job, `docker run` without
`--init`), the group never empties on Linux, and the target ends
`still_running` rather than being retried. macOS does not count a zombie as a
group member, so the same target retries there. This difference is accepted,
not fixed: run the container with `--init`, or with another pid 1 that reaps
its children.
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
