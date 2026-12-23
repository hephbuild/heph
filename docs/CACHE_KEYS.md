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
hashed input, sorted. A record holds:

- the input's **slot**: the option it was declared in and its name there
  (`deps`' `one`). A group's members fill the slot of the reference to the
  group. The order of the inputs in a slot is in no record. A driver whose
  result depends on an order names each entry by its position (`oci.image`'s
  `layers`: `0`, `1`, …);
- whether it is staged, its mode (`standard`, `link` or `tool`), and the
  driver's annotations on it, but the hint shown when a tool is missing;
- for a tool, its producer's package, which is part of where it is staged:
  `$TOOL_<G>_ROOT` is that package's directory;
- the output group the reference selects (`//p:a|lib`), or "all";
- the reference's filters (`//p:a[*.txt]`), sorted;
- the dep's **keyed entries**, sorted: every support file of the dep, plus the
  outputs of the selected group (of every group when none is selected), each
  as `(kind, group, hashout)`.

Each field is length-prefixed. The group name is part of each entry, so a dep
that moves files from group `x` to group `y` moves the key of a `|x`
consumer even when the bytes it produces overall are the same.

## Bytes and names, never addresses

**A key holds the files a dep gives (their paths and bytes) and the name the
consumer gives the dep, never the address of the target that made them.**
Rename a dep, or put another target that makes the same files in its place, and
its consumers stay cached. A dep that moves to another package moves their keys
only when a path they get moves with it.

That is the default for every driver. Two exceptions, where the run sees more
of the producer than its files, so the record binds that: a tool's package,
and the whole address of an input whose driver states no slot for it.
A driver never puts a dep's address in its def hash: a test
(`crates/e2e/tests/e2e/driver_dep_address.rs`) keys a target of every
first-party driver, renames its deps, and fails on a driver it has no entry
for.

A relocating `group` follows the same rule one step on. Its consumers' keys
hold the paths its transform gives, not the transform and not the package its
patterns matched against, so moving one of its deps moves their keys when a
path comes out different, and only then.

These still hold an address:

| What | Why |
|---|---|
| `${read://…}`, `${src://…}` and `${runtime_read://…}` in a driver option | The def hash covers the option as written, and the address is part of its text. The run gets only the value or the path, so renaming the producer reruns the consumer for nothing. |
| `go.golist` | Its run writes the address of each file's target to its output, and the address of the module download. Its `deps` state no slot, on purpose. |
| `oci.load` without a `tag` | The repository it loads into the daemon is named after the image's address. Set `tag` to choose the name. |
| A plugin built before slots existed | It states no slot either, so the record binds the producer's address and the input's index instead: any rename and any reorder reruns the target. Rebuild the plugin against the current SDK. |

A plugin's own driver can also hash the addresses it was given. Nothing in the
engine can check that, and its targets then rerun on a rename.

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
- **A record says where its content is read.** Two inputs that trade slots
  move the key. A driver states each input's slot (`Input.slot`). Where it
  states none, the record binds the input's `origin_id`, its index among the
  hashed inputs and its producer's address instead, so any reorder and any
  rename misses. That is right for a run that writes its producers' addresses
  into its output (`go.golist`'s deps), and safe for a plugin that does not
  say.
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

## The key format (K6)

The key starts with a format record: `k3`, and `k2` before records held a
slot. Every key moves once on the upgrade that introduces a format:

- every workspace rebuilds cold once;
- a remote cache holds every generation until it is garbage-collected, and an
  older and a newer heph can share a bucket safely: their keys never collide,
  and neither misreads the other's entries;
- a downgrade finds its own older entries where they have not been trimmed.

`heph inspect hashin` values change with it. A format's name is never reused
for a different one.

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
- **The text of a reference** holds the producer's address (see
  [above](#bytes-and-names-never-addresses)).
- **Some drivers hold the order of a dep list.** `exec` and `bash` do not:
  `$SRC` and `$LIST_*` are sorted by path, so reordering a list or a group's
  members keeps them cached, and a target that needs an order uses named deps
  (`$SRC_FIRST $SRC_SECOND`). A `group` holds none either. A driver whose run
  can see the order names each entry by its position, so it is in the key: an
  image's `layers`, an index's `images`. The Go drivers hold the order of
  their dep lists too, through each dep's index.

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
