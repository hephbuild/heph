# Target resources

A target says what it costs to run. The engine admits targets so that the sum of
what is running fits the machine. A target that wants to know what it got asks
for it by name.

```python
target(
    name = "build",
    driver = "bash",
    run = "make",
    env = {"MAKEFLAGS": "-j${resource:cpu}"},
    resources = {"cpu": 4, "memory": "8G"},
)
```

**`-j N` means CPUs, not targets.** `-j 8` lets the run reserve 8 CPUs at once:
eight targets that reserve 1 CPU each, two that declare `cpu: 4`, or eighty
downloads at 0.1 each. The default is the core count. In older versions `-j`
counted targets; see [Compatibility](#compatibility).

heph does not enforce a reservation. It does not kill, throttle or pin a process
that uses more than it reserved (no cgroups, `ulimit` or affinity). It exports
nothing to a target's environment, and no resource value reaches any hash.

## Declaring what a target costs

`resources` on `target()` is a dict of pool name to amount:

```python
resources = {"cpu": 0.5, "memory": "2G", "docker": 1}
```

An amount is a number or a string. heph reads it in **its pool's unit** when it
links the def. The unit is in the config, which a driver never sees.

| Unit | Written as | Example |
|---|---|---|
| `cpu` | a decimal ≥ 0 in steps of 0.000001, rounded half up; a value above 0 and below one step is an error | `4`, `0.5`, `"0.25"` |
| `bytes` | a whole number of bytes, or digits followed at once by `K`, `M`, `G` or `T` (optionally `B` or `iB`, any case), always binary: `4G` is 4·2³⁰ | `"8G"`, `"4096M"`, `"4GiB"`, `1024` |
| `count` | a whole number | `1`, `"2"` |

An amount has no spaces, signs, exponents or separators. The unit of the `cpu`
pool is `cpu`, and the unit of the `memory` pool is `bytes`. The config gives the
unit of a custom pool (`count` unless it says otherwise). A target names at most
16 pools. Pool names are `[a-z][a-z0-9_]{0,63}`.

A pool that is not configured is an error when the def is linked, so
`heph validate` refuses it too. `--resource <name>=<n>` declares the pool for
one run (see [Per-run overrides](#per-run-overrides)):

```
//p:t declares resources.docker, but docker is not a pool: add resources: {docker: <n>} to .hephconfig, or --resource docker=<n> for one run (known: cpu, memory)
```

When the amount is not a count, the entry to add names its unit.
`resources = {"scratch": "64G"}` suggests `{scratch: {unit: bytes, value: <n>}}`,
because a bare `<n>` would declare a count pool, which then refuses `"64G"`. A
name close to a known pool adds `(did you mean <pool>?)`.

There are two more errors:

- A wrong shape (not a dict, a non-string key, a list as an amount) fails the
  driver's `parse`. The error names the target.
- An amount that its unit refuses fails at link. The error names the target, the
  pool and its unit (`docker: 0.5` on a `count` pool: `"0.5" is not a count`).

`resources` is **ordinary driver config**, not a keyword of `target()`. The
target's config carries it to the driver's `parse`, which moves it onto the def as
written (`Resources::from_config`). So a BUILD file, a target that a plugin
function declares, and a provider all reach it the same way.

Every builtin driver that runs something reads it. `scratch` and `credential`
declarations run nothing and refuse it. An `exec`/`bash` entrypoint refuses it at
parse, because an entrypoint reserves nothing (see
[Reading the allotment](#reading-the-allotment)).

### What a target costs when it declares nothing

| Driver | Undeclared `cpu` costs |
|---|---|
| any driver not below, including `exec`, `bash`, `docker_build`, the runners, and a def from a plugin built before resources existed | 1 (the engine's default) |
| `http`; OCI `pull`, `push`, `load`, `index`, `image`, `tag`, `exists`; an OCI `layer` with `compress = False`; `go.download` | 0.1, advertised by the driver: IO-bound, so ten downloads share one CPU |
| an OCI `layer` that compresses (the default) | 1, advertised by the driver: gzip is CPU work |
| `fs`, `relocate`, the engine's plugin file targets (`//@heph/plugin/<plugin>:file`) | 0, advertised by the driver: they reserve nothing and are admitted at once (see zero-cost targets below) |
| `group` | nothing: it never executes, and has no `resources` option |

A driver whose targets cost other than one CPU **advertises** it. When the target
declares no `cpu`, the driver writes its own amount into the def's `resources` as
an ordinary entry (`Resources::advertise`). A declared `cpu` always wins.

There is no separate default field. `heph inspect def` shows the advertised `cpu`
as the driver's declaration. It crosses the plugin protocol in
`TargetDef.resources` like any other entry. Like every declaration, it is never
hashed. Undeclared `memory` and custom pools cost 0.

**Zero-cost targets are unbounded.** A zero-cost request needs 0 of every bounded
pool: `cpu: 0` and nothing else, or `cpu: 0` plus amounts of unbounded pools
only. It always fits, so the engine grants it **at once**. It never queues and
never waits behind another target, and nothing caps how many such targets run
together. Only the tokio runtime and the OS limit their concurrency.

That is on purpose, and it has a good and a bad side. An `fs` glob costs nothing
to admit. But if a target that starts a process declares `cpu: 0`, heph starts as
many processes as there are such targets ready.

The unbounded amounts of such a request count as held from the grant. `cpu: 0`
with `memory: "8G"` still queues on memory. A `cpu: 0` target of a managed driver
queues on the [`sandbox`](#the-sandbox-pool) slot that every managed run takes.

## Configuring pools

`cpu`, `memory` and [`sandbox`](#the-sandbox-pool) always exist. Declare any other
pool in `.hephconfig`, one entry per pool, either in full or as a shorthand:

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
- **No value**: a custom pool is **unbounded**. The engine grants every request at
  once and clamps nothing, but it still counts and shows what is held. `cpu`,
  `memory` and `sandbox` without a value keep their defaults.
- **`0`** (any pool, `sandbox` included): "this pool exists; the caller sets
  its capacity per run". BUILD files that name it validate on every machine. A
  run that reaches a target that needs it fails at admission, before the target
  runs:

  ```
  //p:t acquires gpu, but pool gpu has capacity 0 and must be set: --resource gpu=<n>, HEPH_RESOURCE_GPU=<n> or resources: {gpu: <n>} in .hephconfig
  ```

**Defaults.** `cpu` is the engine's parallelism (the core count). `memory` is
the memory this process may use:

- On Linux it is the cgroup limit when one is set (v2 `memory.max`, v1
  `memory.limit_in_bytes`, capped at physical memory), else physical memory.
- On macOS it is physical memory.
- When heph cannot read the host's memory at all, `memory` is unbounded. heph
  does not invent a number.

The difference between platforms is on purpose. A target that declares `memory`
can wait in a Linux CI container limited to 8G, and start at once on a 32G laptop.
Set `resources: {memory: …}` to make the two agree.

`sandbox` is 4 per CPU of the resolved `cpu` capacity, so `-j 2` makes it 8. It is
rounded up and at least 1, so a `cpu: 0` still leaves one.

**Percentages** (`cpu: 50%`, `memory: 75%`, `sandbox: 200%`, and the same on
the command line) are a share of the builtin's default. Only the builtins take
them, because a custom pool has no default. cpu rounds to the nearest micro-CPU,
and memory rounds down to bytes. sandbox rounds down but is at least 1. You may
set more than 100%, which overcommits the machine. `0%` is an error.

`resources:` merges **per pool** across `HEPH_PROFILES`. A profile that sets
`cpu` keeps the base's other pools, and one that sets only a pool's `value`
keeps the base's `unit`. A pool's unit cannot change across profiles: a profile
that tries is an error naming both.

### Per-run overrides

- `--resource <name>=<n>`, global and repeatable, once per pool.
- `HEPH_RESOURCE_<NAME>=<n>` in heph's own environment. heph lowercases `<NAME>`
  into the pool name. A malformed one is an error naming the variable. Only the
  shell-completion and credential helpers, which run no targets, ignore it with a
  warning.
- `-j N` / `--jobs N` is `--resource cpu=N`: CPUs the run may reserve at once,
  **not** a target count. Giving both `-j` and `--resource cpu=` is an error.

heph parses each in the pool's configured unit, and each must be above 0. An
override of a pool the config does not declare declares it for this run, in its
default unit (`--resource gpu=2` is a `count` pool of 2). The flag wins over the
environment, the environment over the config, and the config over the default.

`-j` sizes the `cpu` pool only. The number of parallel jobs that the engine starts
for its own work (cache pipes, gc and clean loops) still follows its parallelism.
`-j 1` serialises neither those jobs nor `cpu: 0` targets.

### The `sandbox` pool

The `sandbox` pool bounds the build sandboxes on disk, **running or awaiting
removal**. The other pools bound only what *runs*. heph removes a finished run's
sandbox later, in the background, and the run does not wait for it. A build of
many short targets can then finish sandboxes faster than the disk removes them.
An example is the thousands of sandboxed `go list` runs in a cold Go `validate`.
Without the bound, such a backlog can fill a disk.

- Every run of a managed driver (one that runs in a build sandbox the engine
  prepares, such as `exec` and `bash`) is admitted with `sandbox: 1` on top of
  what it declares, in the same atomic grant as its cpu.
- Its cpu (and every other pool) returns when the run ends. Its sandbox slot
  returns only once the sandbox directory has been removed.
- Cache hits, non-managed drivers (`fs`, `group`, `template`, …) and the
  sandboxes of `heph run` invocations take none.
- heph removes a failed target's sandbox once its failure slot is filled. The
  sandbox holds its slot until then, like a passing run's. Under
  `--keep-failed-sandboxes` the sandbox stays on disk and gives its slot back at
  once. There is at most one such tree per failed target, and that target's next
  run removes it.
- The pool is the engine's own. A target that declares it in `resources` or reads
  `${resource:sandbox}` is refused when the def is linked. Size it with
  `--resource sandbox=<n>`, `HEPH_RESOURCE_SANDBOX=<n>` or
  `resources: {sandbox: <n>}`.
- It is **always bounded**: there is no unbounded form, and a unit other
  than `count` is refused. A pool of your own named `sandbox` must be
  renamed.
- `0` follows the same rule as in every pool. `.hephconfig` may say `sandbox: 0`
  ("the run sets it"). `--resource sandbox=0` and `HEPH_RESOURCE_SANDBOX=0` are
  refused. A managed run under a 0 pool fails at admission, before it runs, and
  the error names how to set the pool.
- A managed run that waits for a `sandbox` slot does not hold back a run that
  takes none. A `template` target, or any run of a non-managed driver, starts in
  the free cpu ([Admission](#admission)). So the speed at which heph removes
  sandboxes does not limit cpu throughput.

A `cpu: 0` managed target needs a sandbox slot. So it is not zero-cost, and it
queues like any other run.

**If builds stall on `sandbox`, heph removes sandboxes more slowly than runs
create them.** Every display names how many removals are pending, which is the
cause of the wait (`AdmissionWaitStart.removals_pending`, set on a `sandbox` wait
only):

- the wait row: `⧗ //a:b waits for sandbox 1 (0 free, 41s) —
  cleanup is behind: 3 removals pending`;
- the TUI header, once a wait passes the notice threshold:
  `sandbox: 4 waiting (3 removals pending)`;
- the in-flight report's `pools` line: `…, sandbox 8/8; 4 queued; 3 removals
  pending`.

Raise the pool only if the disk can hold that many more sandboxes. The bound is
what keeps a backlog of removals from filling the disk.

## Reading the allotment

heph exports **nothing** to a target's environment. A target that wants its
allotment names it with a `${resource:<pool>}` deferred value (see
`docs/DEFERRED_VALUES.md`), and passes it to the tool itself:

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

At run, heph replaces the reference with the pool's granted amount, written by its
unit. `cpu` is in whole CPUs, rounded up and at least 1 (a `cpu: 0.5` or `cpu: 0`
target is told 1). `bytes` and `count` are the integer. The def hash covers the
text of the reference, so the amount never moves a key.

- **Any deferrable field takes one**: `env`, `runtime_env`, a `run` line, a
  `template` var, an `oci` push `dest`.
  - A dependency's transitive `env` takes none.
    `transitive = {"env": {"MAKEFLAGS": "-j${resource:cpu}"}}` is refused on the
    target that declares it, like a `${read:}` or `${src:}` there. Put it in the
    dependent's own `env`.
  - Outside `env` the number can end up in an output, and then that output is
    per-machine. For example, a `template` rendering `${resource:cpu}` writes a
    different file on an 8-core and a 16-core host, with the same cache key. The
    author must avoid that; see [Hashing](#hashing-and-the-contract).
- **A configured pool the target does not reserve is a link error**
  (`cpu` is always reserved):

  ```
  //p:t: `env.MEM` reads ${resource:memory}, but the target reserves no memory: add resources = {"memory": <amount>} to it
  ```

  A pool declared at 0 (`resources = {"gpu": 0}`) reserves none either, and
  the message says so: `… reads ${resource:gpu}, but the target declares
  gpu: 0, so it reserves none: declare an amount above 0`.
- **A pool-shaped name that is no configured pool is a link error** too. The
  message suggests a close name and the `--resource` flag:

  ```
  //p:t: `env.X` reads ${resource:cpus}, but cpus is not a pool (did you mean cpu?): add resources: {cpus: <n>} to .hephconfig, or --resource cpus=<n> for one run (known: cpu, memory)
  ```

  Pool-shaped means that the name matches the pattern of pool names,
  `[a-z][a-z0-9_]{0,63}`.
- **Only text that is not pool-shaped passes through untouched**, like any
  `${…}` heph does not own: `${resource:CPU}`, `${resource:-x}`,
  `${resource:2}`. Bash's substring form with a lowercase variable
  (`${resource:offset}`) is pool-shaped and so refused; write it
  `${resource:$offset}` or `${resource: offset}`.

From bash, put the allotment in a variable and read it:
`env = {"N": "${resource:cpu}"}`, then `run = "make -j$N"`.

**Rounding.** `cpu` is written in whole CPUs rounded up, so a `cpu: 0.5` target is
told `1`. An author who passes it to `make -j` or a thread count gets one job per
started CPU, not half of one. Declare whole CPUs where that matters.

**Entrypoints** (`heph run` of an entrypoint target) reserve nothing. They run
in the caller's terminal, one at a time, and `${resource:cpu}` is the whole
`cpu` capacity.

**Go.** heph sets neither `GOMAXPROCS` nor `GOMEMLIMIT`, for any generated Go
target or Go driver. A Go process sizes itself from the host, and the pool bounds
how many run at once. A workspace that wants a tighter limit sets `GOMAXPROCS`
itself with `${resource:cpu}`.

## Admission

Each execute reserves its amounts in every pool it names before it runs, and
releases them when the run ends. The cache write after the run is outside the
reservation.

- **Whatever fits runs, and other targets overtake the oldest waiter only up to a
  limit.** Targets that reserve the same amounts have the same *shape*. Three
  rules decide who starts:
  - *Hand-off.* When a run ends, its slot goes to the oldest waiter of its
    own shape. A wide target starts only in a drained pool. So the engine drains
    the pool once per batch of wide targets, not once per target.
  - *First fit.* Any waiter whose amounts fit what is free starts, the shape
    with the oldest waiter first. A target that fits on arrival starts on
    arrival, unless a target of its shape already waits.
  - *Sized patience.* A start that takes capacity the oldest waiter needs is
    counted against that waiter, per pool. The limit on a pool is 16 times what
    the oldest waiter needs of it, and never more than 4 times the pool's
    capacity. Once the count reaches the limit, the engine admits nothing more
    that would take what the waiter needs: its pools drain and it starts.

    A `cpu: 0.1` fetch is overtaken once or twice; a `cpu: 8` link on 8 CPUs by
    32 CPUs' worth of targets. The next oldest waiter starts from zero. A request
    for a whole pool waits longer because of this than under strict FIFO ([Sizing
    a declaration](#sizing-a-declaration)).

  Four results follow from these rules:
  - Every waiter starts in the end, and the same arrivals and completions give
    the same starts.
  - **Idle capacity beside a waiting target is on purpose.** Once the oldest
    waiter has been overtaken up to its limit, free CPUs it needs stay free until
    it fits. The wait row of a target held back this way says `yielding to`, and
    the in-flight report says `draining`.
  - **Start order follows arrival only within a shape.** Across shapes, a
    younger target that fits starts before an older one that does not.
  - A zero-cost request (nothing on a bounded pool) always fits. The engine grants
    it on arrival, before the targets in the queue.
- **Atomic.** A grant covers every pool or none, so a target never holds its
  CPUs while it waits for memory.
- **Clamped.** A request above a pool's capacity is reduced to the capacity:
  `cpu: 16` on 4 waits for an empty pool, runs alone and is told 4. heph logs the
  clamp at `info` once per target per request, and the event carries it
  (`declared` vs `reserved`). An unbounded pool never clamps.

**Seeing it.** Every display writes each pool in its own unit: `cpu` in CPUs,
`bytes` in a readable size, `count` as an integer. The units are the `units` that
`RequestConfig` announces beside each pool's capacity.

- The TUI header shows:
  - `cpu` as worker cells;
  - every other pool that something holds, as `<pool> <held>/<capacity>`. An
    unbounded one is just `<pool> <held>`, e.g. `tokens 5`;
  - a pool with announced waits, with their count (`gpu 1/1, 2 waiting`);
  - for `sandbox`, only its waits, because no running target reports holding its
    slots: `sandbox: 4 waiting (3 removals pending)`.
- A clamped run's TUI row, CI `running` line and GitHub Actions report entry
  say so: `[cpu 16→4]`, `[scratch_disk 8.0 GiB→4.0 GiB]`.
- heph announces a wait that lasts longer than the notice threshold (5 s) as
  `AdmissionWaitStart` / `AdmissionWaitEnd { addr, pool, need, free, ahead }`
  (plus `removals_pending` on a `sandbox` wait, [above](#the-sandbox-pool)). The
  TUI and the GitHub Actions report show it as a row:

  ```
  ⧗ //a:b waits for cpu 4 (2 free, 41s)
  ```

  The event's `ahead` is how many targets were queued before this one when heph
  announced the wait. The row does not show it, because it is no queue position:
  admission is not FIFO, so a younger target that fits can start before an older
  one. heph never updates `ahead` after the notice.

  A target that fits what is free and still waits is held back for the
  oldest waiter. Its row names what it yields to (`yielding_to` on the
  event: the pool and the oldest waiter's need of it):

  ```
  ⧗ //a:b waits for cpu 1 (3 free, yielding to a cpu 8 run, 41s)
  ```

  A `yielding to` row is never the oldest waiter's. For the same situation, the
  in-flight report says `draining` on the line of the oldest waiter. The oldest
  waiter's own row says neither how far it has been overtaken nor that its pools
  are draining. Only the in-flight report's `head` line (below) shows that, and
  only while the target waits.

  No event carries the count. Afterwards, you can compute an upper bound on what
  overtook a target. Take the `handoff` and `pass` starts in the `queued_ms`
  before the target's own `ExecuteStart`, with their `reserved` amounts.

- `ExecuteStart` carries:
  - the `declared` and `reserved` amounts;
  - `queued_ms`, how long the run waited. So the event stream also answers for a
    wait under the threshold;
  - `admitted`, how the run got in. Exactly one of these four values applies:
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
- The in-flight report (SIGQUIT) prints:
  - each pool's held/capacity in its unit, and the queue length;
  - the pending sandbox removals, when there are any;
  - what the oldest waiter waits for and for how long, and how far it has been
    overtaken:

  ```
  head         waits for cpu 8 (3 free) for 41s; overtaken by 32 of 32 cpu, draining
  ```

## Sizing a declaration

`heph.core.resource("cpu")` returns the host's CPU capacity as a float (cores).
`heph.core.resource("memory")` returns the host's memory in bytes as an int. Both
are what the engine reads (cgroup-aware). The value is the **host's**, not this
run's pool: `-j` and `--resource` do not change it. A custom pool has no host
value, so any other name is an error.

```python
target(name = "link", ..., resources = {"cpu": heph.core.resource("cpu")})       # full width
target(name = "half", ..., resources = {"cpu": heph.core.resource("cpu") / 2})
```

A target that asks for a whole pool starts only once the pool is empty. The engine
empties the pool only after other targets have started ahead of it, which add up
to 4 times the pool. So the target waits for work that fills the pool about four
times. That is the cap, and a request for the whole pool reaches it. The cap
bounds any request of a quarter of the pool or more. A smaller request is
overtaken by at most 16 times its own need ([Admission](#admission)).

So a request for a whole pool **waits longer than under strict FIFO**, and the
cost falls on that target. On one replayed busy build, a target asking for the
whole `memory` pool waited about 94 s against about 37 s, and the build's wall
time was about 2% longer. Any target that is overtaken can wait longer than under
strict FIFO, up to its limit. The whole-pool request is the one that reaches it.

Declare the width the target actually uses. Declare the full width only for a
target that uses it, never as a way to run alone. For example, a target declares
`"memory": heph.core.resource("memory")` but uses half of that. It should declare
`heph.core.resource("memory") / 2`. It then starts once half the pool is free at
the same time, not the whole pool. Until then it is overtaken under the same
cap. So it gains a shorter drain, and it starts whenever half happens to be free.

Use the value only as a `resources` amount. Anywhere else it puts a per-machine
number into driver config, and so into the def hash of the target and every
consumer. Nothing can check that for you.

**Go tests.** The go `provider_state`'s `test` struct takes the same map. It
applies to the generated test run targets (`test`, `xtest` and their `_race`
counterparts), not to compiles, links or `build_test`:

```python
provider_state(provider = "go", test = {"resources": {"cpu": 4, "memory": "2G"}}, recursive = True)
```

States combine shallow to deep: per pool, the deepest declaration wins.

## Hashing and the contract

**Nothing about resources reaches any hash.** Every driver keeps the declaration
off its def hash (exec's `Hash for TargetDef` skips it as it skips
`runtime_env`). heph substitutes the allotment at run only. Changing
`resources`, running under another `-j`, or reconfiguring a pool keeps the
cache hit.

From this follows a contract: **a target's outputs must not depend on its
allotment.** heph serves an artifact built when `${resource:cpu}` was 8 to a run
that would have been told 1. Use the allotment to size parallelism, never to
choose content. A target that cannot avoid it says so with `cache = False`.

A **custom pool serialises access to an external thing** (a docker daemon, a
GPU, a licence server, a registry's rate limit). `docker: 1` in the config
means one target at a time talks to it. `registry_write: 4` on `oci.push`
and `oci.tag` targets keeps a release under the rate at which ECR accepts
manifest writes.

The thing itself stays an **undeclared input**. The pool says nothing about what
it is or what state it is in. A target whose output depends on it is no more
hermetic for holding the pool.

**Nothing is enforced.** A reservation is a promise the target makes, not a
limit heph applies: a `cpu: 1` target that spawns 32 threads gets 32 threads.

## Measured

The `-j` default (cores) was timed against the older default (`2 × cores` slots).
The machine was a 12-core macOS laptop under load 23–35, the workspace was the
strollplanner-v2 `core` module, and each case ran three times (n=3):

| Loop | `-j 100%` (default) | `-j 200%` (old concurrency) |
|---|---|---|
| inner loop (one package's tests), median | 0.91 s | 0.90 s |
| cold build (817 targets) | 28.45 s | 26.68 s |

The cold build was ≈6.6% slower at cores, but an earlier set of runs showed the
opposite. Read it as a weak signal of a few percent at most. A workspace that
measures otherwise sets `-j 200%`.

To repeat a cold build, clear heph's home. The input stage under `.heph/stage/`
(the Go SDK among it) is marked read-only like the Go module cache, so a plain
`rm -rf` fails on it. Clear it with `heph tool gc`, or run
`chmod -R u+w .heph/stage` first.

## Compatibility

The repository keeps no release notes file, so the notices for users of older
versions are here:

- **`resources` is ordinary driver config, not a reserved keyword.** A custom
  cdylib driver that already reads a config key of that name keeps it. The
  engine also reads whatever the driver puts on `TargetDef.resources`. No builtin
  driver read the key in older versions.
- **`-j N` changed meaning.** It is CPUs the run may reserve at once, not a
  count of targets. The default went from `2 × cores` slots to `cores`
  CPUs. A workspace whose targets declare nothing runs half as many at once
  by default. `-j 200%` (or `resources: {cpu: 200%}`) restores the old
  concurrency.
- **The plugin protocol.**
  - `TargetDef.resources` (`def.proto`) carries each declared amount as written
    (`"0.5"`, `"2G"`). The host parses it in the pool's unit at link.
  - `RunRequest.allotment` (`run.proto`) carries every granted pool (`cpu`
    always), written by its unit. `${resource:<pool>}` becomes that text.
  - A cdylib driver's advertised cost (`cpu: "0.1"`) is an ordinary entry of
    `TargetDef.resources`; there is no other resources field.
- **Source break for third-party SDK code.**
  - `TargetDef` gains a field and is not `#[non_exhaustive]`. So a
    `TargetDef { … }` literal without `..Default::default()` stops compiling at
    rebuild.
  - `RunRequest` is `#[non_exhaustive]` (built with `RunRequest::new`), so its new
    `allotment` field breaks nothing.
  - `RunRequest::resolve` returns `Cow<'_, str>` instead of `&str`. A caller that
    bound the result as `&str` needs a `&*` or `.as_ref()`.
- **`RequestConfig.max_workers`** is the `cpu` capacity in CPUs, rounded up. In
  older versions it was the worker-slot count. A reader comparing it across
  versions sees it halve by default, and differ under `-j 50%` or a fractional
  capacity.
- **Non-string dict keys in BUILD config are an error.** This holds for
  `env = {1: "x"}` and any config dict with a non-string key. The error names the
  key. Older versions dropped the entry without a message.
- **`.hephconfig`.** An older heph refuses `resources:` with an error
  (`ConfigYaml` denies unknown fields).
- **`sandbox` is the engine's pool.** A pool of your own named `sandbox` must be
  renamed: a target may not declare or read it, and every managed run takes one
  slot of it. A `cpu: 0` managed target queues for its slot. Older versions
  admitted it at once.
- **`AdmissionWaitStart.removals_pending`** is a new optional event field. It is
  absent from an older host's frames and omitted when unset. So a consumer
  built against an older `hcore` decodes the new frames unchanged.
- **Admission is no longer strict FIFO.** Targets of different shapes can start out of arrival order ([Admission](#admission)).
  Nothing a hermetic target may depend on changes. Nothing about the order reaches
  a hash, the plugin protocol or an on-disk format. A request for a whole pool
  waits longer than in older versions.
- **`ExecuteStart.admitted` and `AdmissionWaitStart.yielding_to`** are new
  optional event fields. They are absent from an older host's frames and omitted
  when unset. An older consumer ignores them and prints the wait row without the
  `yielding to` clause.
