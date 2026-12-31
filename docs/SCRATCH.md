# Scratch caches

A **scratch** is a mutable, non-hermetic directory. A target declares it, keeps it
between runs, and shares it with every other target that references it. It is the
only thing inside a sandbox that is neither an input nor an output.

Everything else that heph gives a target is hermetic: declared inputs go in,
declared outputs come out, and heph destroys the sandbox. A scratch is an exception
on purpose. The hermetic default is expensive for a tool that maintains its own
cache: a compiler cache, a package download cache, or a content-addressed blob
store.

## The contract

> A target must produce identical outputs whether its scratch directories are
> warm, cold, or absent. Losing one is always a slowdown, never a wrong answer.

Three rules follow from this contract:

- **Nothing about a scratch enters `hashin`**, neither its contents nor its
  declaration. With the contents in the key, the cache would never hit. With the
  declaration in the key, a new `version` of a cache would rebuild every consumer,
  and no output would be more correct.
- **heph touches a scratch only on a miss.** A cache hit takes no lock, restores
  nothing, saves nothing and costs nothing.
- **heph cannot verify the contract in general**, so it gives you an audit and not a
  proof. `--no-scratch` is that audit.

The contract holds for content-addressed caches that verify themselves, such as Go's
build cache, `ccache` and `sccache`. Such a cache does not find a stale or foreign
entry. The contract does **not** hold for a directory used as durable state: a
database, a counter, an output staging area. Those are not scratch caches, and
nothing here makes them safe.

## Model

| | |
|---|---|
| **declaration** | a target with `driver = "scratch"`. Describes a cache; builds nothing. |
| **reference** | `scratch = ["//pkg:name"]` on a consuming target. A graph edge. |
| **slot** | the directory's identity: `H(addr, version)`. |
| **lineage** (scope) | one head per branch within a slot, so branches do not overwrite each other. |

Every target that references the declaration shares its slot. Two declarations
resolve to the same directory **if and only if** they have the same address and the
same `version`.

### Identity

```
slot = H(SLOT_FORMAT, addr, version)
```

heph adds nothing of its own to the identity. It does not add the host OS or
architecture, because it cannot know whether a cache depends on them. A fixed list
could also never express a toolchain release, a target triple or a set of build
tags. The author states what the contents depend on:

```python
version = heph.core.os() + "/" + heph.core.arch()   # host-specific
version = goos + "/" + goarch + "/" + go_version    # target-specific
version = ""                                        # portable (the default)
```

The default is portable, which is the *less* safe choice, on purpose. A narrow
default can also be wrong: a key on the host does not help when the contents depend
on the target. Such a default only looks safe. The risk exists only with
`remote = True`: one machine has one host, so it cannot restore a local slot onto
the wrong one.

`path`, `env`, `access`, `remote` and `max_size` are **not** in the key, on purpose.
They say how a cache is *used*, not what is in it, so none of them may split a slot.

### The reference is a pure graph edge

A reference becomes an `Input` with `hashed: false, runtime: false`:

- `hashed: false`: it must not reach the consumer's cache key.
- `runtime: false`: there is no artifact to materialize, because a declaration
  produces no outputs.

heph leaves `runtime: false` inputs out of `LinkedTargetDef`. The reference is
therefore only an edge. For the same reason, the resolved mount cannot reach the
driver on that input (see *Crossing the plugin protocol*).

## Author surface

```python
target(
    name     = "gocache",
    driver   = "scratch",
    path     = ".cache/go-build",   # optional; omit for env-var-only
    env      = "GOCACHE",           # defaults to SCRATCH_<NAME>
    access   = "shared",            # "exclusive" (default) | "shared"
    version  = "",                  # the whole identity beyond the addr
    remote   = False,               # may travel through the remote cache
    max_size = "10GiB",             # over it, dropped whole
)

target(name = "build", driver = "bash", scratch = ["//build:gocache"], ...)
```

A scratch has no Starlark global of its own. You declare it with the
`target(driver = …)` builtin, as you declare `group` and `textfile`. It adds only a
driver name and a config schema. It adds no function and no keyword, and so no name
that a workspace could already have defined.

**`path` is optional, and it is safer to omit it.** Most tools find their cache
through an environment variable and accept any location. Without a mount, heph puts
nothing in the sandbox tree, so the two ways in which a mount can fail cannot
happen.

`env` carries the **canonical slot path**. The path is absolute, outside the
sandbox, and the same string for every consumer. Tools write absolute paths into
their cache entries. With a path per consumer, consumers would not find each other's
entries, and nothing would report it.

## Execution

Where a scratch enters a run, and why there:

```
result(addr)
  → get_def                  a scratch is an Input; no artifact
  → inputs_result_exec       dependencies resolved
  → resolve_scratch          specs read, overlaps checked
  → acquire_credentials      material in memory; a producer source builds here
  → acquire_scratch          locks taken, lineage resolved, remote pulled if cold
  → worker permit            <- after the lock, deliberately
  → driver.run               mounts and env injected, past the plugin seam
  → guards dropped           the lock is held for the whole run
```

heph takes the locks in this order, for these reasons:

- **After** dependency resolution. A dependency that needs the same slot could
  otherwise never get it.
- **After** credential acquisition, for the same reason. The producer source of a
  credential is a build, which may declare the same slot (see
  `docs/CREDENTIALS.md`).
- **Before** the worker permit. A target that waits for a contended slot then holds
  no worker, which also puts a bound on the wait.

### Crossing the plugin protocol

The driver gets its mounts in `RunRequest.scratch: Vec<ScratchMount>`, a field of
its own and not an input. No other place can carry them:

- `Input` derives `Hash`, annotations included. A resolved slot path differs by
  lineage, scope and machine, and there it would reach a cache key.
- heph builds a `RunInput` *from an artifact*, and a scratch has none.
- `runtime: true` would carry the input past linking, but it *means* "materialize
  into the sandbox". There is nothing to materialize.

A scratch mount is therefore like `sandbox_dir` and `tree_root_path`: a runtime path
that the host resolves and the driver needs. It is the only optional one of them.

The driver's side of the protocol creates the mount, not the host. `driver-support`
owns the creation of the sandbox, and it is linked into the plugin cdylibs. Under
FUSE, `sandbox_pkg_dir` is redirected, so there is no earlier moment at which the
directory certainly exists.

### The mount

Each mount is one `symlink(2)` that points out of the sandbox at the canonical slot.
heph creates it after it materializes every input and before the driver runs. If
anything already exists at that path, heph fails with an error, because a mount on a
materialized input would destroy a real file.

A broad output glob beside a mount does **not** collect the cache:

- An output glob never descends a symlinked directory. A glob that would (`**/*`
  beside the mount) fails the target before heph reads anything behind the symlink.
  The error is `output would descend the symlink <mount> -> <slot>, which is an absolute path; heph does not follow it`.
- Two kinds of output capture the symlink itself: a directory output (`walkdir`,
  which does not follow symlinks), and a glob that only *matches* the mount. The
  artifact packer then refuses the symlink with
  `absolute symlink not allowed: <mount> -> <slot> is an absolute path`. A symlink in
  an artifact must be relative and point inside the artifact.

The second error is a known limitation, but not a danger. heph created the symlink,
so output collection should skip it and not report an error to the author.

## Concurrency

`access` states what the tool supports. It does not make a tool safe.

| | |
|---|---|
| `exclusive` (default) | one consumer at a time. Most tools assume they own their cache directory. |
| `shared` | concurrent use is safe *by construction*, as `go build -p N` already needs. |

The lock is a `KeyedRWLock` with the slot as its key. `exclusive` takes the write
side and `shared` takes the read side. The lock has two backends:

- `flock(2)` files under `<home>/lock/scratch/`, which also serialize separate
  `heph` processes on one machine;
- an in-process map, for tests.

heph takes the locks in sorted slot order. Two targets that each reference several
caches therefore cannot deadlock.

`exclusive` has a cost: those targets do not run in parallel with each other. It is
the default because a wrong `shared` corrupts the cache.

## Storage

### Local

```
<home>/scratch/<slot>/<scope>/head      the directory itself
<home>/scratch/<slot>/slot.meta         what it came from, for `ls` and `rm`
```

There is one head per **scope**. A scope is a lineage, normally a branch.
`scratch.scope` supports `${git:branch}`, so a developer gets one scope per branch
without any configuration.

`<scope>`, here and in the remote keys, is the scope as one path component
(`sanitize_scope`):

- Each character other than ASCII letters, digits and `. - _` becomes `_`. Each dot
  of the scopes `.` and `..` becomes `_` too.
- A name over 255 bytes is cut and ends in a hash of the whole scope.

A change to how heph writes any other name would leave behind the scratch
directories and the snapshots of its branch.

A cold scope starts from the first warm entry in `scratch.restoreScopes`: heph
copies it recursively and creates its symlinks again. A switch to another branch
therefore costs a copy and not a rebuild. Writes stay in the new scope, and the head
of the base stays exactly as it was.

`SlotMeta::new` writes `slot.meta`. Never write its format by hand. If heph does not
recognise the format of a meta, it lists the slot as an orphan. You can still list
and remove an orphan, because it uses disk space all the same.

### Remote

The keys are under `scratch/v1/<slot>/<scope>/`. Entries are **immutable**: the key
holds the order, and a new entry is `parent + 1`.

The backend needs this design. It has only `open_read`, `open_write`, `exists` and
`list_names`, so no CAS and no delete. "Latest" therefore cannot be a mutable
pointer: many branches publish at the same time, and nothing could decide which
write wins. The order is `(generation, bytes, stem)` descending, so two entries of
the same generation always resolve in the same way.

**A build pulls automatically when cold. It never pushes.** An implicit pull is safe:
it only reads, it costs one list and one fetch, and each of its failures only means a
cold build. None of this is true of a publish, so it is a command:

```sh
heph tool scratch push --all --producer "$CI_RUN_ID"
```

A cache can name a [credential](CREDENTIALS.md#remote-caches). A build then fetches
the credential for a cold scratch before the target takes its build lock. If the
credential fails, the build starts cold. If a target that the credential needs fails
to build, the build stops, and so do these commands, with the error of that target.

The commands fetch the credential themselves. They say what failed, and give the
sign-in command:

- `push` still uploads to the other writable caches, then fails.
- `pull` reports the scratch as `failed` when no other cache has a snapshot.
- `head` lists the caches that it could not consult (`caches_off` under `--json`).

A script checks `pull` and `push` in different ways:

- `pull` exits 0 for a `failed` scratch, because the next build only starts cold.
  Read the `outcome` of each row under `--json`.
- `push` exits 1 when a publish is partial, because a credential or an upload failed.
  The caches that work still received the snapshot. The error names each cache that
  did not.

After a partial or interrupted publish, the next `push` publishes a new generation to
every cache.

A snapshot records the absolute path under which it was produced. A cache can have
portable contents that hold absolute paths. heph can restore such a cache at another
path, but the tool then finds nothing in it. `heph tool scratch head` reports this.

## Boundaries

A scratch is the only mutable, unhashed thing inside a sandbox. heph therefore
enforces every boundary with the hermetic parts:

- **scratch ∩ scratch**: two mounts may not overlap, and two declarations may not use
  the same environment variable. It is an error to reference the same declaration
  twice.
- **scratch ∩ inputs**: heph refuses a mount on a materialized input, at mount time.
  Of these overlaps, this is the one that would destroy a file.
- **path validation**: a mount path is relative to the consumer's cwd. heph rejects an
  absolute path, a path that leaves through `..`, and `.`, at the declaration.

`hcore::paths::paths_overlap` compares paths component by component. `.cache/go` and
`.cache/golang` do not overlap, but `gen` and `./gen` do. An empty path overlaps with
nothing, because empty means *no path*, not the root.

## Lifecycle

- **Cap per slot** (`max_size`). heph checks it when it acquires the slot, under the
  guard. Over the cap, heph drops the lineage **whole** and does not trim it. heph
  cannot know which entries another tool still needs, and a wrong guess would make
  the cache worse. The cap is unset by default.
- **Sweep**: `heph tool gc --scratch-max-size` / `--scratch-max-age-days`, LRU per
  (slot, scope).
  - It always removes abandoned `--no-scratch` directories too. When the process of
    such a directory is gone, nothing uses the directory.
  - With one scope per branch, a laptop collects a head for each branch that it ever
    built. The sweep removes those of merged and abandoned branches.
- **`heph tool scratch rm`** is always safe, by the contract.
  `heph tool clean --scratch` is the same operation. With an address, it removes the
  cache of that declaration. Alone, it removes every scratch cache in the workspace.
  It is also a flag of `clean` because `clean` means "delete what I point at", and you
  can point at a scratch too.

The same `heph tool gc` sweeps **failure logs**. They are not scratch, but they have
the same problem: nothing else removes the log of a target that never runs again. A
failed run copies its log to `<home>/failures/<addr-key>/`. This directory holds
`log.txt`, and a `manifest.json` with the address and the time of the failure. The
next run or cache hit of that target clears it. gc removes:

- a log whose target no longer exists;
- a log older than `--failure-max-age-days` (default 7; `0` removes every log);
- leftovers with no valid manifest, or an abandoned `.tmp-` directory, older than a
  minute.

A target whose provider errors keeps its log, and gc skips a target that is running.
The summary ends with `· N failure logs, X freed`.

## Surfaces

```sh
heph tool scratch ls      # every slot × scope: addr, access, mount, version, size
heph tool scratch head    # which lineage a build would restore from, and why
heph tool scratch path    # the canonical slot path
heph tool scratch push    # publish this scope's head (CI's last step)
heph tool scratch pull    # fetch without building
heph tool scratch rm      # drop one locally
```

Use `head` to find out why a cache was cold. Resolution stops at the first lineage
that holds anything, which does not explain the choice. `head` therefore prints the
whole walk, local lineages first and then remote ones, and marks the winner. Only
what heph did *not* find can answer "Why did my branch start cold?".

**`--no-scratch`** is a global build flag. It runs against a fresh, empty cache
instead of the stored one. **It deletes nothing.**

It is an option of a *request* (`ResultOptions::no_scratch`), not engine
configuration. You use it on one run to check a target, so it is never a state of the
workspace. One engine can serve both an audit request and an ordinary one.

It **implies a rebuild** (`--force`). A scratch never reaches `hashin`. Without a
rebuild, the run would replay the result that was built *with* a warm cache, and the
audit would pass without a check. The engine derives the rebuild from the flag itself.
If each command had to add `--force`, a command that forgot would run an audit that
checks nothing.

On a selector run (`heph r <selector> --no-scratch`), it reaches exactly the targets
that `--force` would. These are all targets that the selector matches in a package
that the walk lists, even when the request first reaches one as the dependency of
another target. Dependencies that the selector does not match keep their stored cache.

heph does not touch, read or empty the stored cache. It points the run at a throwaway
directory and discards that directory afterwards. A later ordinary build finds its
cache exactly as it left it.

Everything else is as normal: heph resolves the declaration, locks the slot, creates
and mounts the directory, and sets the variable. It withholds only the contents from
earlier runs, and does no remote pull or push.

heph gives the run a throwaway directory, and not no directory, on purpose. The
contract says that outputs must not depend on what is *in* the cache, so the audit
withholds exactly that. Without a directory, the audit would test the shell of the
target instead. A target that reads `$MYCACHE` would fail on an unset variable and
not run cold. Every driver would also need a fallback for a case that only the audit
produces.

The throwaway directories are in `<home>/scratch-audit/<pid>-<seq>/`, beside the store
and never inside it. The store walk treats every child of `store_root` as a slot. A
throwaway directory there would be listed as an orphan and swept like a real cache.
Each engine has its own directory: `<seq>` separates the engines of one process. Two
audits therefore cannot collide, and neither can see the cache of an ordinary build. A killed run cannot delete its own directory, so
`heph tool gc` deletes it, and so does the first use of the next audit.

`--no-scratch` is a build flag and not a `heph tool scratch` subcommand. It changes a
build and is not a build itself, so it belongs next to `--force`. It is a bool and not
`--scratch=on|off`, for two reasons:

- There are exactly two states, and `off` is the only one that a user would type.
- A flag named `scratch` with a value has the same argument *id* in clap as a
  `--scratch` of any subcommand. That is a panic at run time, on access, and not a
  build error.

`example/scratch/` is a complete package that covers the three forms.

## Observability

heph does scratch work between dependency resolution and the worker permit, *before*
`ExecuteStart`. A target can wait there for a contended slot, or pull a snapshot of
many GB. Without events of its own, it would look like a target that waits for a
worker: one open `result` span and nothing else. The stall watchdog also takes "only
result spans open" as an idle process. A long pull would then produce a "no progress"
report for a build that works as designed.

Two spans prevent this. Both are per consumer, so a machine reader gets every detail.
Only the renderers combine them.

| event | when | carries |
|---|---|---|
| `ScratchLockWaitStart/End` | a slot stays contended past 5s | consumer, cache, `access`, holder pid when nameable |
| `ScratchPrepareStart/End` | every prepare under the guard | consumer, cache, `outcome`, `bytes`, `path_mismatch` |

`outcome` is one of `warm`, `seeded`, `pulled`, `cold`, `dropped_over_max`, `audit`
or `interrupted`. It is a string and not an enum, so that a value from a newer heph
decodes and prints as it is.

`interrupted` exists because the end of a span also fires when its future is
*dropped*. Without it, a Ctrl-C during a pull of many GB would report `cold`. That
would say that the remote had nothing, which is false.

`path_mismatch` marks a cache that costs a pull and gives nothing. A cache whose
entries hold absolute paths restores without an error at a different path, but no tool
uses it there. It looks like a hit, while every build stays cold and heph has already
transferred the bytes. heph reports it as a field, a `warn`, and a report block that
names `heph tool scratch head`.

`RequestConfig` carries `scratch_disabled`. With it, a consumer can explain a run that
reused nothing, and does not report a cache outage. The name is negative on purpose:
`#[serde(default)]` fills a missing key with `false`. An older heph writes frames
without the field, and for those the true answer is "scratch was on". The GHA report
uses the field to leave out the "0 of N hit cache — inspect one to see what changed"
warning. In an audit, that warning would make a reader examine a cache that heph never
consulted.

The wait notice has a threshold, and the prepare span does not:

- A wait without contention must send nothing. Otherwise hundreds of targets that
  share one cache would each send two events that say nothing was wrong.
- A prepare happens only on an execute, and the renderer drops spans under a second.

**The renderers combine these waits by cache, not by consumer.** One `exclusive` cache
with hundreds of consumers has that many waiters at the same time. The cache is the
subject because the user would change the cache:

- The status line of the TUI shows `⧗ //build:gocache 47 queued 1m12s`. If the holder
  is another process, it adds `, held by session <id>` or `, held by pid <pid>` after
  `queued`. It shows a wait only while no target runs.
- The CI view logs the first waiter per cache, and a total per cache at the end.
- The GHA report has a contention table.

A wait for the result lock has other words, on purpose:
`⧗ //pkg:name locked by …`. "Another process is building this target" and "your build
is serialized on a cache you declared `exclusive`" are different problems with
different fixes. The stall paragraph keeps them on separate lines for the same reason.

A holder pid appears only when the holder is *another process*. For contention within
one build, heph reports no pid, because it would be heph's own. The reader would then
look for another process, but the fix is one line in a BUILD file.

## Who uses it

- **`plugin-go`** has one `GOCACHE` per Go module per variant, and one shared, portable
  `GOMODCACHE`.
  - The module is the nearest `go.mod` of the package. The variant is
    `Factors::variant_id`. It is always the whole ID, so no driver can use only some
    of the factors as its key.
  - `heph.go.gocache_addr()` gives the address to a BUILD file.
  - The first `go list` of each module derives the metadata of the standard library
    again. That is the cost of a cache per module.
- **`plugin-oci`** has one registry blob store, which every pull shares.
  - Blobs are content-addressed by digest. One store therefore holds amd64 and arm64
    layers together, and moves between machines unchanged.
  - A pull hashes an entry again before it uses the entry instead of a download.
  - A loss costs time, and it can cost one other thing: a layer that the registry has
    since deleted.

A plugin that writes a scratch spec for the driver of another crate should have a test
that **parses** the spec. A declaration rejects unknown fields. A field that the
driver does not accept is therefore not a warning: every target that references the
cache fails.

## Failure modes

Every failure leads to a cold build, except a poisoned cache:

| | |
|---|---|
| no remote entry, remote unreachable, corrupt meta | cold |
| a seed copy that fails | cold, with no partial tree left behind |
| a slot over its cap | dropped, then cold; reported as `dropped_over_max`, and not pulled again in this run |
| a poisoned cache | stays until it is evicted; remove it with `rm` |

heph cannot repair a poisoned cache by itself. This is why scratch is meant for caches
that verify themselves.

## Not built

These are designed, and absent on purpose:

- **The drift guard** (`maxDrift`). A branch that lives long keeps its place before its
  base, and its cache gets colder over time. heph uses this strict order and has no
  guard. It already records the data that the guard needs (`parent_scope`,
  `parent_generation`). The guard would therefore change the resolution, not the
  format.
- **`heph tool scratch verify`**. A CI script can compare the cold and the warm
  `hashout`.
- **A clone per run**. This is postponed, not rejected.
- **A local BuildKit layer cache** for `docker_build`.
