# Target resources

A target says what it costs to run; the engine admits targets so that the sum
of what is running fits the machine, and a target that wants to know what it
got asks for it by name.

```python
target(
    name = "build",
    driver = "bash",
    run = "make",
    env = {"MAKEFLAGS": "-j${resource:cpu}"},
    resources = {"cpu": 4, "memory": "8G"},
)
```

**`-j N` now means CPUs, not targets.** `-j 8` lets the run reserve 8 CPUs at
once: eight targets that reserve 1 CPU each, two that declare `cpu: 4`, or
eighty downloads at 0.1 each. The default is the core count, where it used to
be `2 × cores` target slots; see [Compatibility](#compatibility).

heph **tells**, it does not police. Nothing kills, throttles or pins a process
that uses more than it reserved (no cgroups, `ulimit` or affinity), heph
exports nothing to a target's environment, and no resource value reaches any
hash.

## Declaring what a target costs

`resources` on `target()` is a dict of pool name to amount:

```python
resources = {"cpu": 0.5, "memory": "2G", "docker": 1}
```

An amount is a number or a string, read in **its pool's unit** when the def
is linked (the unit lives in the config, which a driver never sees):

| Unit | Written as | Example |
|---|---|---|
| `cpu` | a decimal ≥ 0 in steps of 0.000001, rounded half up; a value above 0 and below one step is an error | `4`, `0.5`, `"0.25"` |
| `bytes` | a whole number of bytes, or digits followed at once by `K`, `M`, `G` or `T` (optionally `B` or `iB`, any case), binary throughout: `4G` is 4·2³⁰ | `"8G"`, `"4096M"`, `"4GiB"`, `1024` |
| `count` | a whole number | `1`, `"2"` |

No spaces, signs, exponents or separators. The `cpu` pool's unit is `cpu`, the
`memory` pool's is `bytes`, and a custom pool's is whatever the config gives
it (`count` unless it says otherwise). A target names at most 16 pools; pool
names are `[a-z][a-z0-9_]{0,63}`.

A pool that is not configured is an error when the def is linked, so
`heph validate` refuses it too; `--resource <name>=<n>` declares the pool for
one run (see [Per-run overrides](#per-run-overrides)):

```
//p:t declares resources.docker, but docker is not a pool: add resources: {docker: <n>} to .hephconfig, or --resource docker=<n> for one run (known: cpu, memory)
```

When the amount is not a count, the entry to add names its unit:
`resources = {"scratch": "64G"}` suggests `{scratch: {unit: bytes, value: <n>}}`,
since a bare `<n>` would declare a count pool and then refuse `"64G"`. A name
close to a known pool adds `(did you mean <pool>?)`.

A wrong shape (not a dict, a non-string key, a list as an amount) fails the
driver's `parse` with the target named; an amount its unit refuses fails at
link, naming the target, the pool and its unit (`docker: 0.5` on a `count`
pool: `"0.5" is not a count`).

`resources` is **ordinary driver config**, not a keyword of `target()`: it
rides the target's config to the driver's `parse`, which moves it onto the def
as written (`Resources::from_config`). That is how a BUILD file, a plugin
function's declared target and a provider all reach it the same way. Every
builtin driver that runs something reads it; `scratch` and `credential`
declarations run nothing and refuse it, and an `exec`/`bash` entrypoint
refuses it at parse (an entrypoint reserves nothing, see
[Admission](#admission)).

### What a target costs when it declares nothing

| Driver | Undeclared `cpu` costs |
|---|---|
| any driver not below, including `exec`, `bash`, `docker_build`, the runners, and a def from a plugin built before resources existed | 1 (the engine's default) |
| `http`; OCI `pull`, `push`, `load`, `layer`, `index`, `image`; `go.download` | 0.1, advertised by the driver: IO-bound, so ten downloads share one CPU |
| `fs`, a *relocating* `group`, the engine's plugin file targets (`//@heph/plugin/<plugin>:file`) | 0, advertised by the driver: they reserve nothing and are admitted at once (see zero-cost targets below) |
| an aggregate `group` (no transform) | nothing, whatever it declares: it never executes |

A driver whose targets cost other than one CPU **advertises** it: when the
target declares no `cpu`, the driver writes its own amount into the def's
`resources` as an ordinary entry (`Resources::advertise`). A declared `cpu`
always wins. There is no separate default field: the advertised `cpu` shows
in `heph inspect def` as the driver's declaration, crosses the plugin ABI in
`TargetDef.resources` like any other entry, and, like every declaration, is
never hashed. Undeclared `memory` and custom pools cost 0.

**Zero-cost targets are unbounded.** A request with no bounded need — 0 of
every bounded pool (`cpu: 0` and nothing else, or `cpu: 0` plus amounts of
unbounded pools only) — always fits, so it is granted **at once**: it never
queues, never waits behind another target, and nothing caps how many such
targets run together. Their concurrency is limited only by the tokio runtime
and the OS. That is deliberate, and it cuts both ways: an `fs` glob costs
nothing to admit, but a process-spawning target declared `cpu: 0` launches as
many processes as there are such targets ready. Its unbounded amounts are
counted as held from the grant. `cpu: 0` with `memory: "8G"` still queues on
memory, and a `cpu: 0` target of a managed driver queues on the
[`sandbox`](#the-sandbox-pool) slot every managed run takes.

## Configuring pools

`cpu`, `memory` and [`sandbox`](#the-sandbox-pool) always exist. Any other pool
is declared in `.hephconfig`, one entry per pool, either in full or as a
shorthand:

```yaml
resources:
  cpu: 8                                   # shorthand: CPUs, or 50% of the default
  memory: 24G                              # shorthand: a size, or 75%
  docker: 2                                # shorthand: a count
  scratch_disk: {unit: bytes, value: 64G}  # full: a custom pool in another unit
  tokens: {unit: count}                    # no value: unbounded
  gpu: 0                                   # 0: the run sets it
```

- **`{unit, value}`**: `unit` is `count`, `cpu` or `bytes`; `value` is an
  amount in it. A builtin's unit is fixed: `cpu: {unit: bytes}` is an error.
  With no `unit` the pool's default unit applies, so a new pool written
  `{value: 3}` is a count.
- **Shorthand**: the amount alone, in the pool's default unit (`cpu` for
  `cpu`, `bytes` for `memory`, `count` for `sandbox` and anything else).
- **No value**: a custom pool is **unbounded**: every request is granted at
  once and nothing is clamped, but what is held is still counted and shown.
  `cpu`, `memory` and `sandbox` without a value keep their defaults.
- **`0`** (any pool, `sandbox` included): "this pool exists; the caller sets
  its capacity per run". BUILD
  files naming it validate on every machine, and a run that reaches a target
  needing it fails at admission, before the target runs:

  ```
  //p:t acquires gpu, but pool gpu has capacity 0 and must be set: --resource gpu=<n>, HEPH_RESOURCE_GPU=<n> or resources: {gpu: <n>} in .hephconfig
  ```

**Defaults.** `cpu` is the engine's parallelism (the core count). `memory` is
the memory this process may use: on Linux the cgroup limit when one is set
(v2 `memory.max`, v1 `memory.limit_in_bytes`, capped at physical memory), else
physical memory; on macOS physical memory. When the host's memory cannot be
read at all, `memory` is unbounded rather than an invented number. The
difference between platforms is on purpose: a target that declares `memory`
can wait in a Linux CI container limited to 8G where it ran at once on a 32G
laptop. Set `resources: {memory: …}` to make the two agree.

`sandbox` is 4 per CPU of the resolved `cpu` capacity (rounded up, and at
least 1, so a `cpu: 0` still leaves one), so `-j 2` makes it 8.

**Percentages** (`cpu: 50%`, `memory: 75%`, `sandbox: 200%`, and the same on
the command line) are of the builtin's default and exist only for the
builtins: a custom pool has no default to take one of. cpu rounds to the nearest micro-CPU,
memory floors to bytes, sandbox floors but is at least 1, over 100% is an
overcommit by choice, and `0%` is an error.

`resources:` merges **per pool** across `HEPH_PROFILES`: a profile that sets
`cpu` keeps the base's other pools, and one that sets only a pool's `value`
keeps the base's `unit`. A pool's unit cannot change across profiles; a
profile that tries is an error naming both.

### Per-run overrides

- `--resource <name>=<n>`, global and repeatable, once per pool.
- `HEPH_RESOURCE_<NAME>=<n>` in heph's own environment (`<NAME>` is
  lowercased into the pool name). A malformed one is an error naming the
  variable; only the shell-completion and credential helpers, which run no
  targets, ignore it with a warning.
- `-j N` / `--jobs N` is `--resource cpu=N`: CPUs the run may reserve at once,
  **not** a target count. Giving both `-j` and `--resource cpu=` is an error.

Each is parsed in the pool's configured unit and must be above 0. An
override of a pool the config does not declare declares it for this run, in
its default unit (`--resource gpu=2` is a `count` pool of 2). Precedence: flag, then environment, then config, then
the default.

`-j` sizes the `cpu` pool only. The engine's own fan-outs (cache pipes, gc and
clean loops) keep following its parallelism, and `-j 1` serialises neither
them nor `cpu: 0` targets.

### The `sandbox` pool

Admission bounds what *runs*. A finished run's sandbox is removed afterwards,
fire-and-forget, so a build of many short targets (thousands of sandboxed
`go list` runs in a cold Go `validate`) can finish sandboxes faster than the
disk removes them, and that backlog once filled a disk. The `sandbox` pool
bounds the build sandboxes on disk, **running or awaiting removal**:

- Every run of a managed driver (one that runs in a build sandbox the engine
  prepares, such as `exec` and `bash`) is admitted with `sandbox: 1` on top of
  what it declares, in the same atomic grant as its cpu.
- Its cpu (and every other pool) returns when the run ends; its sandbox slot
  only once the sandbox directory has been removed.
- Cache hits, non-managed drivers (`fs`, `group`, `template`, …) and the
  sandboxes of `heph run` invocations take none. A failed target's sandbox is
  removed once its failure slot is filled, and holds its slot until then, like
  a passing run's. Under `--keep-failed-sandboxes` it stays on disk instead
  and gives its slot back at once: there is at most one such tree per failed
  target, and that target's next run removes it.
- It is the engine's own: a target that declares it in `resources` or reads
  `${resource:sandbox}` is refused when the def is linked. Size it with
  `--resource sandbox=<n>`, `HEPH_RESOURCE_SANDBOX=<n>` or
  `resources: {sandbox: <n>}`.
- It is **always bounded**: there is no unbounded form, and a unit other
  than `count` is refused. A pool of your own named `sandbox` must be
  renamed. `0` follows the same rule as every pool's: `.hephconfig` may say
  `sandbox: 0` ("the run sets it"), `--resource sandbox=0` and
  `HEPH_RESOURCE_SANDBOX=0` are refused, and a managed run under a 0 pool
  fails at admission, before it runs, naming how to set it.
- A managed run that waits for a `sandbox` slot does not hold back a run
  that takes none: a `template` target, or any run of a non-managed driver,
  starts in the free cpu ([Admission](#admission)). So cpu throughput is not
  tied to how fast sandboxes are removed.

A `cpu: 0` managed target needs a sandbox slot, so it is no longer zero-cost
and queues like any other run.

**If builds stall on `sandbox`, sandboxes are being removed slower than runs
create them.** Every surface names the removals still owed, the cause of the
wait (`AdmissionWaitStart.removals_pending`, set on a `sandbox` wait only):

- the wait row: `⧗ //a:b waits for sandbox 1 (0 free, 41s) —
  cleanup is behind: 3 removals pending`;
- the TUI header, once a wait passes the notice threshold:
  `sandbox: 4 waiting (3 removals pending)`;
- the in-flight report's `pools` line: `…, sandbox 8/8; 4 queued; 3 removals
  pending`.

Raise the pool only if the disk can hold that many more sandboxes: the bound
is what keeps a backlog of removals from filling it.

## Reading the allotment

heph exports **nothing** to a target's environment. A target that wants its
allotment names it with a `${resource:<pool>}` deferred value (see
`docs/DEFERRED_VALUES.md`), and maps it onto the tool itself:

```python
target(
    name = "lib",
    driver = "bash",
    run = "make",
    env = {"MAKEFLAGS": "-j${resource:cpu}"},
    resources = {"cpu": 4},
)

target(
    name = "crate",
    driver = "bash",
    run = "cargo build --release",
    env = {"CARGO_BUILD_JOBS": "${resource:cpu}"},
    resources = {"cpu": 8},
)
```

It is substituted at run with the pool's granted amount, rendered by its
unit: `cpu` in whole CPUs rounded up and at least 1 (a `cpu: 0.5` or `cpu: 0`
target is told 1), `bytes` and `count` as the integer. The def hash covers the
reference text, so the mapping never moves a key.

- **Any deferrable field takes one**: `env`, `runtime_env`, a `run` line, a
  `template` var, an `oci` push `dest`. A dependency's transitive `env` takes
  none: `transitive = {"env": {"MAKEFLAGS": "-j${resource:cpu}"}}` is the
  dependent's link error (``transitive `env.MAKEFLAGS` ``), like a `${read:}`
  or `${src:}` there. Outside `env`
  the number can end up in an output, and then that output is per-machine
  (a `template` rendering `${resource:cpu}` writes a different file on an
  8-core and a 16-core host, with the same cache key). That is the author's
  to avoid; see [Hashing](#hashing-and-the-contract).
- **A configured pool the target does not reserve is a link error**
  (`cpu` is always reserved):

  ```
  //p:t: `env.MEM` reads ${resource:memory}, but the target reserves no memory: add resources = {"memory": <amount>} to it
  ```

  A pool declared at 0 (`resources = {"gpu": 0}`) reserves none either, and
  the message says so: `… reads ${resource:gpu}, but the target declares
  gpu: 0, so it reserves none: declare an amount above 0`.
- **A pool-shaped name that is no configured pool is a link error** too, with
  a did-you-mean and the `--resource` route:

  ```
  //p:t: `env.X` reads ${resource:cpus}, but cpus is not a pool (did you mean cpu?): add resources: {cpus: <n>} to .hephconfig, or --resource cpus=<n> for one run (known: cpu, memory)
  ```

  Pool-shaped is the pool-name grammar, `[a-z][a-z0-9_]{0,63}`.
- **Only text that is not pool-shaped passes through untouched**, like any
  `${…}` heph does not own: `${resource:CPU}`, `${resource:-x}`,
  `${resource:2}`. Bash's substring form with a lowercase variable
  (`${resource:offset}`) is pool-shaped and so refused; write it
  `${resource:$offset}` or `${resource: offset}`.

From bash, put the allotment in a variable and read it:
`env = {"N": "${resource:cpu}"}`, then `run = "make -j$N"`.

**Rounding.** `cpu` renders in whole CPUs rounded up, so a `cpu: 0.5` target
is told `1`. An author mapping it into `make -j` or a thread count gets one
job per started CPU, not half of one; declare whole CPUs where that matters.

**Entrypoints** (`heph run` of an entrypoint target) reserve nothing: they run
in the caller's terminal, one at a time, and `${resource:cpu}` is the whole
`cpu` capacity.

**Go.** heph sets neither `GOMAXPROCS` nor `GOMEMLIMIT`, for any generated Go
target or Go driver: a Go process sizes itself from the host as before, and
the pool bounds how many run at once. A workspace that wants it tighter maps
`GOMAXPROCS` itself with `${resource:cpu}`.

## Admission

Each execute reserves its amounts in every pool it names before it runs and
releases them when the run ends (the cache write after it is outside the
reservation).

- **Whatever fits runs, and the oldest waiter is overtaken only so far.**
  Targets that reserve the same amounts have the same *shape*. Three rules
  decide who starts:
  - *Hand-off.* When a run ends, its slot goes to the oldest waiter of its
    own shape. A wide target starts only in a drained pool, so this pays for
    the drain once per batch of wide targets, not once per target.
  - *First fit.* Any waiter whose amounts fit what is free starts, the shape
    with the oldest waiter first. A target that fits on arrival starts on
    arrival, unless a target of its shape already waits.
  - *Sized patience.* A start that takes capacity the oldest waiter needs is
    counted against it, per pool. Once the count on a pool reaches 16 times
    what the oldest waiter needs of it, and never more than 4 times the
    pool's capacity, nothing more is admitted that would take what it needs:
    its pools drain and it starts. A `cpu: 0.1` fetch is overtaken once or
    twice; a `cpu: 8` link on 8 CPUs by 32 CPUs' worth of targets. The next
    oldest waiter starts from zero. A request for a whole pool pays for this
    with a longer wait than strict FIFO gave it ([Sizing a
    declaration](#sizing-a-declaration)).

  What follows from them:
  - No starvation, and the same arrivals and completions give the same
    starts.
  - **Idle capacity beside a waiting target is deliberate.** Once the oldest
    waiter has been overtaken as far as it may be, free CPUs it needs stay
    free until it fits. The wait row of a target held back this way says
    `yielding to`, and the in-flight report says `draining`.
  - **Start order follows arrival only within a shape.** Across shapes, a
    younger target that fits starts before an older one that does not.
  - A zero-cost request (nothing on a bounded pool) always fits and is
    granted on arrival, past the queue.
- **Atomic.** A grant covers every pool or none, so a target never holds its
  CPUs while it waits for memory.
- **Clamped.** A request above a pool's capacity is reduced to the capacity:
  `cpu: 16` on 4 waits for an empty pool, runs alone and is told 4. The clamp
  is logged at `info` once per target per request and carried on the event
  (`declared` vs `reserved`). An unbounded pool never clamps.

**Seeing it.** Every surface renders each pool in its own unit (`cpu` in
CPUs, `bytes` human-sized, `count` as an integer), from the `units` that
`RequestConfig` announces beside each pool's capacity:

- The TUI header shows `cpu` as worker cells and every other pool that
  something holds as `<pool> <held>/<capacity>` (an unbounded one as just
  `<pool> <held>`, e.g. `tokens 5`), and a pool with announced waits with
  their count (`gpu 1/1, 2 waiting`). `sandbox`, whose slots no running
  target reports holding, shows only its waits: `sandbox: 4 waiting (3
  removals pending)`.
- A clamped run's TUI row, CI `running` line and GitHub Actions report entry
  say so: `[cpu 16→4]`, `[scratch_disk 8.0 GiB→4.0 GiB]`.
- A wait that outlasts the notice threshold (5 s) is announced as
  `AdmissionWaitStart` / `AdmissionWaitEnd { addr, pool, need, free, ahead }`
  (plus `removals_pending` on a `sandbox` wait, [above](#the-sandbox-pool))
  and rendered as a row in the TUI and the GitHub Actions report:

  ```
  ⧗ //a:b waits for cpu 4 (2 free, 41s)
  ```

  The event's `ahead` is how many targets were queued before this one when
  the notice fired. The row does not show it: admission is not FIFO, so it
  is no queue position (a younger target that fits can start before an
  older one), and it is never updated after the notice.

  A target that fits what is free and still waits is held back for the
  oldest waiter, and its row names what it yields to (`yielding_to` on the
  event: the pool and the oldest waiter's need of it):

  ```
  ⧗ //a:b waits for cpu 1 (3 free, yielding to a cpu 8 run, 41s)
  ```

  A `yielding to` row is never the oldest waiter's. `yielding to` on a waiter's
  row is the situation the in-flight report calls `draining` on the head's
  line. The oldest waiter's own row says neither how far it has been
  overtaken nor that its pools are draining: the in-flight report's `head`
  line (below) is where that shows, and only while the target waits. No
  event carries the count. After the fact, the `handoff` and `pass` starts in
  the `queued_ms` before a target's own `ExecuteStart`, with their
  `reserved` amounts, are an upper bound on what overtook it.

- `ExecuteStart` carries the `declared` and `reserved` amounts, `queued_ms`,
  how long the run waited, so a wait under the threshold is still answerable
  from the event stream, and `admitted`, how it got in. Its four values are
  exclusive:
  - `arrival`: it started on arrival with nobody waiting, or it reserves
    nothing of a bounded pool. A zero-cost request is always `arrival`,
    whoever waits.
  - `head`: it started as the oldest waiter.
  - `handoff`: ahead of an older waiter, in the slot a run of its shape
    released.
  - `pass`: ahead of an older waiter, in capacity that was free, from the
    queue or on arrival. An arrival that reserves something of a bounded
    pool and starts while another target waits is `pass`, not `arrival`.

  Only `handoff` and `pass` started ahead of an older waiter. A consumer
  treats a value it does not know (`unknown`) like an absent one.
- The in-flight report (SIGQUIT) prints each pool's held/capacity in its
  unit, the queue length, the sandbox removals still owed when there are
  any, what the oldest waiter waits for and for how long, and how far it has
  been overtaken:

  ```
  head         waits for cpu 8 (3 free) for 41s; overtaken by 32 of 32 cpu, draining
  ```

## Sizing a declaration

`heph.core.resource("cpu")` returns the host's CPU capacity as a float (cores)
and `heph.core.resource("memory")` the host's memory in bytes as an int, as the
engine reads them (cgroup-aware). It is the **host's** value, not this run's
pool: `-j` and `--resource` do not change it. A custom pool has no host value,
so any other name is an error.

```python
target(name = "link", ..., resources = {"cpu": heph.core.resource("cpu")})       # full width
target(name = "half", ..., resources = {"cpu": heph.core.resource("cpu") / 2})
```

A target that asks for a whole pool starts only once the pool is empty, and
the engine empties it only after other targets adding up to 4 times the pool
have started ahead of it: it waits about four pool-lengths of the work that
passes it. That is the cap, and a request for the whole pool reaches it. The
cap bounds any request of a quarter of the pool or more; a smaller one is
overtaken by at most 16 times its own need ([Admission](#admission)).

So a request for a whole pool **waits longer than it did under strict
FIFO**, and the cost falls on that target. On one replayed busy build, a
target asking for the whole `memory` pool waited about 94 s against about
37 s, and the build's wall time was about 2% longer. Any target that is
overtaken can wait longer than strict FIFO made it wait, up to its bound;
the whole-pool request is the one that reaches it.

Declare the width the target actually uses: the full width only for a target
that uses it, never as a way to run alone. A target that sat behind its own
`"memory": heph.core.resource("memory")` and uses half of that declares
`heph.core.resource("memory") / 2`: it starts once half the pool is free at
the same time, not the whole pool. Until then it is overtaken under the same
cap, so what it gains is a shorter drain, and a start whenever half happens
to be free.

The intended use is exactly that, a `resources` amount. Anything else puts a
per-machine number into driver config and so into the def hash of the target
and every consumer, which nothing can check for you.

**Go tests.** The go `provider_state`'s `test` struct takes the same map, for
the generated test run targets (`test`, `xtest` and their `_race`
counterparts; not compiles, links or `build_test`):

```python
provider_state(provider = "go", test = {"resources": {"cpu": 4, "memory": "2G"}}, recursive = True)
```

States combine shallow to deep: per pool, the deepest declaration wins.

## Hashing and the contract

**Nothing about resources reaches any hash.** The declaration is kept off every
driver's def hash (exec's `Hash for TargetDef` skips it as it skips
`runtime_env`), and the allotment is substituted at run only. Changing
`resources`, running under another `-j`, or reconfiguring a pool keeps the
cache hit.

The contract that follows: **a target's outputs must not depend on its
allotment.** An artifact built when `${resource:cpu}` was 8 is served to a run
that would have been told 1. Use the allotment to size parallelism, never to
choose content; a target that cannot help it says so with `cache = False`.

A **custom pool serialises access to an external thing** (a docker daemon, a
GPU, a licence server, a registry's rate limit): `docker: 1` in the config
means one target at a time talks to it, and `registry_write: 4` on `oci.push`
and `oci.tag` targets keeps a release under the rate at which ECR accepts
manifest writes. The thing itself stays an **undeclared input**: the pool says
nothing about what it is or what state it is in, and a target whose output
depends on it is no more hermetic for holding the pool.

**Nothing is enforced.** A reservation is a promise the target makes, not a
limit heph applies: a `cpu: 1` target that spawns 32 threads gets 32 threads.

## Measured

The new `-j` default (cores, where it was `2 × cores` slots) was timed on a
12-core macOS laptop under load 23–35, on the strollplanner-v2 `core` module,
n=3 each:

| Loop | `-j 100%` (default) | `-j 200%` (old concurrency) |
|---|---|---|
| inner loop (one package's tests), median | 0.91 s | 0.90 s |
| cold build (817 targets) | 28.45 s | 26.68 s |

The cold build is ≈6.6% slower at cores, but an earlier set of runs went the
other way: read it as a weak signal of a few percent at most. A workspace that
measures otherwise sets `-j 200%`.

To repeat a cold build, clear heph's home. The read-only input stage under
`.heph/stage/` (the Go SDK among it) is marked read-only like the Go
module cache, so a plain `rm -rf` fails on it: clear it with `heph tool gc`,
or `chmod -R u+w .heph/stage` first.

## Compatibility

The repository keeps no release notes file; these are the notices for this
change (plugin ABI 0.17.3 → 0.17.4, patch, lane `^0.17.0`):

- **`resources` is ordinary driver config, not a reserved keyword.** A custom
  cdylib driver that already reads a config key of that name keeps it, and the
  engine now also reads whatever it puts on `TargetDef.resources`. No builtin
  driver read the key before.
- **`-j N` changed meaning.** It is CPUs the run may reserve at once, not a
  count of targets, and the default went from `2 × cores` slots to `cores`
  CPUs. A workspace whose targets declare nothing runs half as many at once
  as before by default; `-j 200%` (or `resources: {cpu: 200%}`) restores
  the old concurrency.
- **The wire.** `TargetDef.resources` (12) and `ManagedRunRequest.allotment`
  (15) are both `map<string, string>`, new in 0.17.4: the def carries each
  declared amount as written (`"0.5"`, `"2G"`), which the host parses in the
  pool's unit at link; the allotment carries every granted pool (`cpu`
  always) rendered by its unit, which is what `${resource:<pool>}` becomes.
  A cdylib driver's advertised cost (`cpu: "0.1"`) is an ordinary entry of
  `TargetDef.resources`; there is no other resources field.
- **Source break for third-party SDK code.** `TargetDef` gains a field and is
  not `#[non_exhaustive]`, so a `TargetDef { … }` literal without
  `..Default::default()` stops compiling at rebuild. `RunRequest` is
  `#[non_exhaustive]` (built with `RunRequest::new`), so its new `allotment`
  field breaks nothing; but `RunRequest::resolve` now returns
  `Cow<'_, str>` instead of `&str`, so a caller that bound the result as
  `&str` needs a `&*` or `.as_ref()`. The wire is unchanged for old plugins.
- **`RequestConfig.max_workers`** is now the `cpu` capacity in CPUs, rounded
  up — no longer the worker-slot count. A reader comparing it across versions
  sees it halve by default, and differ under `-j 50%` or a fractional
  capacity.
- **Non-string dict keys in BUILD config are an error.** `env = {1: "x"}` or
  any config dict with a non-string key used to drop the entry silently; it
  now fails naming the key.
- **Old plugin, new host.** A 0.17.3 cdylib sends no `resources` (its targets
  cost 1 CPU) and ignores the allotment.
- **New plugin, old host.** A 0.17.3 host ignores a new plugin's `resources`:
  every declaration, BUILD-written or generated, costs one worker there, and a
  custom-pool exclusion is lost silently. A plugin on an old host is sent an
  empty allotment, so a `${resource:…}` reference fails its run.
- **`.hephconfig`.** `resources:` is refused loudly by an older heph
  (`ConfigYaml` denies unknown fields).
- **`sandbox` is now the engine's pool.** A pool of your own named `sandbox`
  must be renamed: a target may no longer declare or read it, and every
  managed run takes one slot of it. A `cpu: 0` managed target, admitted at
  once before, now queues for its slot.
- **`AdmissionWaitStart.removals_pending`** is a new optional event field,
  absent from an older host's frames and omitted when unset, so a consumer
  built against an older `hcore` decodes the new frames unchanged.
- **Admission is no longer strict FIFO.** Targets of different shapes can
  start out of arrival order ([Admission](#admission)); nothing a hermetic
  target may depend on changes, and nothing about the order reaches a hash,
  the plugin ABI, a proto or an on-disk format. A request for a whole pool
  waits longer than it did.
- **`ExecuteStart.admitted` and `AdmissionWaitStart.yielding_to`** are new
  optional event fields, absent from an older host's frames and omitted when
  unset. An older consumer ignores them and prints the wait row without the
  `yielding to` clause.
