# Cache keys

A target's cache key (its `hashin`) is what decides a cache hit: same key,
same outputs, and the run is skipped. This page says what the key holds about
a target's **deps**, the rules that hold for it, and where it deliberately
holds more, or less, than a target reads.

To see why a key moved, run `heph inspect hashin --inputs //p:t` on both
sides and `diff` them: it lists each hashed input's record, every entry the
key reads and every output group it skips, with the reason for each
([JSON_OUTPUT.md](JSON_OUTPUT.md#heph-inspect-hashin) has the fields).

## What the key holds

The key is the driver's name, the target's def hash, then one **record** per
hashed input, in input order. A record holds:

- the input's mode (`standard`, `link` or `tool`);
- the output group the reference selects (`//p:a|lib`), or "all";
- the reference's filters (`//p:a[*.txt]`), sorted;
- the dep's **keyed entries**, sorted: every support file of the dep, plus the
  outputs of the selected group (of every group when none is selected), each
  as `(kind, group, hashout)`.

Each field is length-prefixed. The group name is part of each entry, so a dep
that moves files from group `x` to group `y` moves the key of a `|x`
consumer even when the bytes it produces overall are the same.

## The rules

- **Keyed covers visible (K1).** For every hashed input, everything a run can
  take from that dep for the target (the staged files, tool files, the bytes
  a `${read://}` reads, a runner's config, a group's members) is keyed. Every
  engine path that reads a dep for a target goes through one entry point, so
  what is staged and what is keyed are one selection. A dep's output groups
  the target does not select are **not** keyed: a change to one of them keeps
  the target cached.
- **One record per input (K2).** The record binds the mode, the selection,
  the filters and the content together. This, not the def hash, is what binds
  the selection for `hash_deps`, runners and Go deps, whose drivers leave the
  selection out of their def hash.
- **A selection names a declared group (K3).** `//p:a|tpyo` on a dep that
  declares no output group `tpyo` is refused when the target's inputs are
  expanded, for every kind of input (`deps`, `tools`, `hash_deps`, a deferred
  `${read://}` producer); it would otherwise key nothing. A runner takes no
  `|group` at all: it is read whole.
- **A group's selection is decided by its own def (K4).** What `//p:G|x` takes
  from a transparent group is read from `G`'s def: its dep names, or, when it
  has one unnamed dep, that dep's declared output groups. Never from what a
  member produced. See [GROUP.md](GROUP.md).
- **Support files are always keyed (K5).** A dep's support files are in its
  record whatever the selection, whether or not this target stages them.
  `--inputs` reports them with `reason: support_always_keyed`.

## What dependents are keyed on: `cache.key_on`

The `hashout`s above are hashes of the dep's real output, so a target has no
key until its deps have run or been found in a cache. That is a problem for a
dep whose files only work on the machine that made them, such as a
[`nix`](plugins/nix.md) target: they cannot go to the remote cache, so every
machine has to run the dep, even one that would then find all of its
dependents in the remote cache.

Two independent settings in a target's `cache` decide this:

- `remote`: what of it goes to the remote cache. `True`, the default, is its
  files. `False` is nothing. `"hashout"` is the hashes of its output, without
  the files.
- `key_on`: what its dependents are keyed on. `"output"`, the default, is the
  real output's hashes. `"inputs"` is the target's own `hashin`, which heph
  knows without the target.

On a machine with an empty cache whose dependents are in the remote cache:

| | `"key_on": "output"` | `"key_on": "inputs"` |
|---|---|---|
| `"remote": True` | the target is a remote hit, for its hashes only | the target is not looked at |
| `"remote": False` | the target **runs**, to find out the dependents' keys | the target is not looked at |
| `"remote": "hashout"` | the target does not run, once another machine has published its hashes | refused: nobody would read the hashes |

Neither setting is in the target's own key. Changing `key_on` re-keys the
target's dependents once. Changing `remote` re-keys nothing.

So changing a target to `"hashout"` does not rerun it, and only a run
publishes: a machine that already has the target cached sends nothing. After
the change, run `heph run --force //p:t` once, on a machine that can write to
the remote cache.

**Use `"inputs"` or `"hashout"` only on a target whose output is fully decided
by its hashed inputs.** You state that by writing it. With `"inputs"` nothing
checks it. With `"hashout"` heph compares when the target runs. A target that
fetches "latest", reads the clock or depends on something installed on the
machine keeps `"key_on": "output"`, with `"remote"` `True` or `False`.

### Which one to choose

Keep the defaults unless the files only work on the machine that made them. A
`nix` target pinned to a commit already defaults to `"key_on": "inputs"`, and
its files are never sent.

- **The defaults** when the files work on any machine. The cost is their
  upload and download.
- **`{"remote": False}`** when they do not, and the output can change while
  the inputs stay the same. The cost is a run on every machine that needs a
  dependent.
- **`{"remote": False, "key_on": "inputs"}`** when they do not, and the inputs
  decide the output. It needs no lookup and no machine that publishes. The
  cost: every change to the target reruns every dependent, and a machine that
  makes something else is [never noticed](#differences-nobody-notices).
- **`{"remote": "hashout"}`** when the inputs decide the output, and you want
  dependents to rerun only when the bytes they read change, or want a
  difference between machines [noticed](#when-published-hashes-differ). The
  cost: a small lookup per target, a remote cache that some machine writes to,
  and a run wherever no hashes are found.
- **`{"key_on": "inputs"}`**, with the files shared, saves little. It is for a
  target whose entries may be gone from the remote cache, or that is slow to
  run.

### What an `"inputs"` dep contributes

Its keyed entries are one per output group, plus one for its support files.
Each is derived from its `hashin`, the group, the paths it declares for them,
and the OS and architecture heph runs on, so a macOS and a Linux machine never
share a dependent built with one. The entries are the same whether or not the
target ran here.

Compared with keying on the output, a change to the target reruns every
dependent, also when the new output has the same bytes.
`heph inspect hashin --inputs` marks these deps with `keyed_on=inputs`.

### Where the hashes of a `"hashout"` dep come from

From its entry in the local cache, if it has one. Otherwise from the hashes a
run published: a copy kept on this machine, then the remote caches. If there
are none, or they cannot be read, the target runs as with `"remote": False`.
That is never an error. `heph inspect hashin --inputs` on a dependent says which it
was, with `hashes_from=local`, `published` or `run`. It needs the hashes too,
so with none published it runs the target itself.

To see why a target ran, turn on this debug log:

```bash
HEPH_LOG=info,engine::engine::published_hashes=debug heph run //p:dependent
```

It has one line per target that ran for want of published hashes, with the
`reason` (`none found`, `unreadable`, or `no remote cache that can be read`),
the caches `asked`, and those that were `unreadable`: they failed, were skipped
after failing before or for want of a credential, or hold something heph
cannot use.

Only a run publishes hashes. A local hit sends nothing, and a target with no
outputs has none to send. Hashes already on the remote cache stay as they are,
unless the target runs with `--force`.

### When an `"inputs"` or `"hashout"` target runs

This is about an `"inputs"` target, and a `"hashout"` one whose published
hashes were used. It runs, or is found in a cache, before anything that needs
its files:

- before a target that has it among its hashed deps runs, also when it is only
  reached through deps that are cached themselves;
- before the files of such a target's cache hit are used: staged for another
  target, or asked for with `--cat-out`, `--list-out` or `--copy-out`;
- before an `in_place` codegen target built with it changes a file in the
  tree, and before a frozen run reports a difference;
- when you ask for it by name.

A pattern such as `//...`, or a label, runs an `"inputs"` target it matches,
unless that is in a cache. A `"hashout"` one it counts as a hit on the published hashes, without running
it, unless you force it or ask for its files. The members of a transparent
`group` it matches are treated the same way, so a cached one does not run the
targets it was built with.

A cache hit whose files nobody asks for does not run it. Neither does writing
a cached `codegen = "copy"` output to the tree, so a generated file that names
a path on the machine that made it can name one that does not exist here.

### What `"inputs"` and `"hashout"` refuse

They do not go together: dependents would be keyed on the target's inputs, so
nobody would read the hashes it publishes. Drop one.

Either is also refused at definition time where dependents could go stale or
the output would not be kept:

- with local caching off (`"enabled": False`), or with `max_age_local`;
- on a target with a codegen output;
- on an `exec` or `bash` target with `runtime_deps`, `runtime_env` or
  `runtime_pass_env`: its run can read them, and no key holds them;
- on any target that reads something else no key holds: a
  `${runtime_read://…}`, or an unhashed value from a dep's `transitive`, such
  as its `runtime_pass_env`. Use `${read://…}`, or `pass_env` on the dep;
- on a `nix` target that is [not pinned to a commit](plugins/nix.md#pinning).

One case is refused later, because only the runner's output shows it: a target
under a [runner](EXEC_RUNNERS.md) whose config has a `runtime_pass_env`,
whether the target or the driver's `runner:` option names it. It is refused
before its command starts, and before a dependent runs, also when the target
itself is cached from a time when it had other settings. Drop the variables
from the runner, or change the target's `cache`: `"key_on": "output"` in place
of `"inputs"`, `"remote": False` in place of `"hashout"`.

heph does not check the `path:` option of the `exec` and `bash` drivers. The
host directories it names are on the target's `PATH`, and what is in them
reaches no key. Do not use either on a target whose output depends on a
program found there.

A target also cannot use one as its `runner`, directly or through a group: its
key could miss a change of the runner's `fingerprint`
([EXEC_RUNNERS.md](EXEC_RUNNERS.md)). A runner built with one is fine.

### When published hashes differ

When a `"hashout"` target whose published hashes were used does run, heph
compares its real hashes with them. If they differ, the build does not fail.
The dependents are looked up again under the real hashes, and run if there is
no hit there. Nothing runs, and no file is handed out, on hashes that were
only read, except a cached `codegen = "copy"` output written to the tree.

heph warns once per target in a run, with its address and, as `changed`, the
groups that moved (`output|lib`, or `support|` for its support files):

```
its output here differs from the output hashes published for it. The build goes on: its dependents are looked up again under the output made here. If the published hashes are stale, run `heph run --force //p:t` where the remote cache can be written. If this machine differs from the others (another version of a tool, say), align it. If the output always varies, set `cache = {"remote": False}` on the target
```

If a target that heph ran to check its published hashes fails, the run reports
it and exits 1, even when the dependent was then found in the cache.

A machine that always makes something else, with another nix version say, gets
this on every run with an empty cache, and does not share the dependents'
results. The published hashes stay those of the machine that wrote them first.

A hit whose files nobody used is not checked: it can rest on another machine's
output.

### Differences nobody notices

The first two are about `"key_on": "inputs"`, the last about any target.

- **Between machines.** If the target gives one output on one machine and
  another elsewhere, both machines still compute the same keys and share the
  dependents' results. Nothing compares the two outputs, and nothing warns.
- **On one machine.** If a rerun (`--force`, or an entry whose host path is
  gone) gives another output, heph warns, names the groups that changed, and
  the dependents keep their results. To rebuild one, run it with `--force`. If
  the output is meant to vary, set `"key_on": "output"` in its `cache`.
- **Within one request.** If an output already in use has to be rebuilt before
  the request ends and comes out different, the build fails, as it does for
  any target. The next run works.

## The key format moved once (K6)

The key starts with a `k2` format record. Every key written before it moved
once, on the upgrade that introduced it:

- every workspace rebuilds cold once;
- a remote cache holds both generations until it is garbage-collected, and an
  older and a newer heph can share a bucket safely: their keys never collide,
  and neither misreads the other's entries;
- a downgrade finds its own older entries where they have not been trimmed.

`heph inspect hashin` values changed with it. `k2` is never reused for a
different format.

## Where the key holds more than the target reads

Each of these over-hashes: an edit reruns the target when it did not need to,
never the other way round.

- **Filters over-hash on content.** `//p:a[*.txt]` binds the filter, but the
  content is read per artifact: an edit to a file of the selected group that
  the filter leaves out still reruns the target. `--inputs` reports such an
  input with `filters_ignored_by_content`.
- **Support files over-hash** (K5): a hash-only or `${read://}` consumer
  reruns when a support file it never stages changes.
- **`//p:G|lib` inherits every member's `transitive`** (E-T). On a group with
  named deps, the `transitive` of every member, whatever its name, reaches a
  consumer of one name: an edit to the transitive of a dep under `data` reruns
  a `|lib` consumer. `--inputs` reports those inputs with
  `via.reason: transitive_all_names`. A
  later release scopes it to the selected name, which moves those consumers'
  keys once.
- **Moving a dep between names can miss the cache for `//p:G` consumers**
  (E-N). Members are ordered by name, and the ids of the inputs inherited from
  their `transitive` nest a member's position, which reaches the consumer's
  def hash. So renaming a name, or moving a dep under another one, misses for
  a consumer of the whole group when a later member has a `transitive`. The
  name order is stable from now on.

## Where the key holds less than the target reads

**`runtime_deps` are unkeyed, and staged into the build sandbox.** An input
with `hashed: false` is visible to the run and never keyed, by design:
`runtime_deps`, `runtime_env`, `runtime_pass_env`, credentials, scratch,
`transitive` entries with `hash = False`, and `${runtime_read://}`. The rules
above hold for hashed inputs only.

`runtime_deps` are the case to know: an `exec`/`bash` target gets them in
its **build** sandbox, under the same `SRC_*`/`LIST_*` variables as `deps`.
A build step that reads one is not keyed, so **a change to a runtime dep does
not rebuild the target**. If the build reads it, declare it in `deps` (or
`hash_deps`) instead.
