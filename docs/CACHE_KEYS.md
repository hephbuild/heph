# Cache keys

A target's cache key (its `hashin`) is what decides a cache hit: same key,
same outputs, and the run is skipped. This page says what the key holds, above
all about a target's **deps**, the rules that hold for it, and where it
deliberately holds more, or less, than a target reads.

To see why a key moved, run `heph inspect hashin --inputs //p:t` on both
sides and `diff` them: it shows every part of the key. That is the driver, the
def hash, the kinds of references, the outputs and the support files, then each
hashed input's record: every entry the key reads and every output group it
skips, with the reason for each and the address of the input it belongs to
([JSON_OUTPUT.md](JSON_OUTPUT.md#heph-inspect-hashin) has the fields). When
only `def_hash` differs, an option of the target or its driver changed: `diff`
`heph inspect def //p:t`.

## What the key holds

The key is a hash of, in this order:

- the driver's name, and the target's def hash;
- which **references** its options hold (`${read://…}` and the others), by
  their word, without the address;
- the **outputs** the target declares: each group's name and its paths, sorted.
  For a path, that is whether it is a file, a directory or a pattern, its text,
  and whether heph collects it from the sandbox. Its codegen mode is not in
  there: it says what heph does with the file afterwards;
- its **support files**, the same way as its outputs;
- one **record** per hashed input, sorted.

The outputs are in there because an entry holds only what was declared when it
was made. A driver that forgets an output in its def hash would otherwise be
served an entry that lacks it. [The bytes](#the-bytes) are below. A record
holds:

- the input's **`origin_id`**: the driver's own id for where the run reads the
  input (`exec`'s is `dep|one` for a dep under `one`). heph binds its bytes and
  reads nothing out of them. A group's members take the id of the reference to
  the group. Inputs that share an id are keyed in no order;
- the producer's address, for an input the driver annotates `source_map=true`,
  and for no other;
- whether it is staged, and its mode (`standard`, `link` or `tool`). For a
  tool, its producer's package too, which is part of where it is staged:
  `$TOOL_<G>_ROOT` is that package's directory;
- how it is staged (`copied`, `read_only` or `read_only_per_file`; an input
  that says nothing is `copied`), and the directory it is unpacked in, if any;
- its role: `dep`, `runner`, `src` or `driver`. The others are never hashed;
- the driver's own annotations on it;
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
only when a path they get moves with it, or when it has
[`"key_on": "inputs"`](#what-an-inputs-dep-contributes).

That is the default for every driver. Two exceptions, where the run sees more
of the producer than its files, so the record binds that: a tool's package,
and the whole address of an input whose driver asks for the source map
(`source_map=true`), the way a run is told which target made a file.
A driver never puts a dep's address in its def hash: a test
(`crates/e2e/tests/e2e/driver_dep_address.rs`) keys a target of every
first-party driver, renames its deps, and fails on a driver it has no entry
for.

A [`relocate`](RELOCATE.md) follows the same rule. It places a file by the path
its dep gives and by its own options, never by the dep's package or address, so
its key holds neither. Its consumers' keys hold each file's path in the dep and
its new path, not the options that gave them, so moving the dep moves their
keys when a path comes out different, and only then.

These still hold an address:

| What | Why |
|---|---|
| `${runtime_read://…}` in a driver option | The def hash covers the reference as written: what it reads is in no key, so nothing else would tell two of them apart. Of a `${read://…}` or a `${src://…}` it covers the word alone. |
| `go.golist` | Its run writes the address of each file's target to its output, and the address of the module download. Its `deps` are source-mapped. |
| `oci.load` without a `tag` | The repository it loads into the daemon is named after the image's address. Set `tag` to choose the name. |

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
- **A record says where its content is read.** Two inputs with different ids
  that trade contents move the key. Two with one id do not: the run is shown
  the same set of files. Renaming a producer that makes the same bytes moves no
  key, unless the run is told its address. What an id must say for this to hold
  is the driver's to keep: see
  [For a driver author](#for-a-driver-author).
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

- `remote`: whether its files go to the remote cache. `True` by default.
- `key_on`: what its dependents are keyed on. `"output"`, the default, is the
  real output's hashes. `"inputs"` is the target's own `hashin`, which heph
  knows without the target.

On a machine with an empty cache whose dependents are in the remote cache:

| | `"key_on": "output"` | `"key_on": "inputs"` |
|---|---|---|
| `"remote": True` | the target is a remote hit, for its hashes only | the target is not looked at |
| `"remote": False` | the target **runs**, to find out the dependents' keys | the target is not looked at |

So a target whose files work on one machine only wants
`cache = {"remote": False, "key_on": "inputs"}`. Where the files are shared,
`"inputs"` saves little: it is for a target whose entries may be gone from the
remote cache, or that is slow to run.

`key_on` is not in the target's own key. Changing it re-keys the target's
dependents once.

**Use `"inputs"` only on a target whose output is fully decided by its hashed
inputs.** You state that by writing it, and nothing checks it. A target that
fetches "latest", reads the clock or depends on something installed on the
machine keeps `"output"`.

### What an `"inputs"` dep contributes

Its keyed entries are one per output group, plus one for its support files,
which is there even if it declares none. Each is derived from its `hashin`, the
group, the target's package, and the OS and architecture heph runs on, so a
macOS and a Linux machine never share a dependent built with one. The paths it
declares are in its `hashin`. The entries are the same whether or not the
target ran here.

The package is there because a run sees it, in `$PWD`, and the `hashin` does
not hold it: `echo $PWD > $OUT` in two packages can have one `hashin`. So moving
the target to another package reruns its dependents once. Its name is not
there, but a `hashin` holds the target's address when its driver hashes it. The
`nix` driver does, so renaming a `nix` target reruns its dependents.

A dependent's driver is not told the hash of such a dep's content. The key
does not hold it, so an output made from it, such as a tag, could differ under
one key. `oci_push` fails when its `ref` uses `${image_hashout}` and the
image's target, or the member of a `group` it comes from, has
`"key_on": "inputs"`. A `relocate` in between is a target of its own, with its
own `key_on`, so `${image_hashout}` works there. A driver is not told the hash
of a dep that its target doesn't hash either, such as one in `runtime_deps`.

Compared with keying on the output, a change to the target reruns every
dependent, also when the new output has the same bytes.
`heph inspect hashin --inputs` marks these deps with `keyed_on=inputs`.

### When an `"inputs"` target runs

It runs, or is found in a cache, before anything that needs its files:

- before a target that has it among its hashed deps runs, also when it is only
  reached through deps that are cached themselves;
- before the files of such a target's cache hit are used: staged for another
  target, or asked for with `--cat-out`, `--list-out` or `--copy-out`;
- before an `in_place` codegen target built with it changes a file in the
  tree, and before a frozen run reports a difference;
- when you ask for it by name.

A pattern such as `//...`, or a label, runs an `"inputs"` target it matches,
unless that is in a cache. The members of a transparent `group` it matches are
treated the same way: a cached one does not run the `"inputs"` targets it was
built with.

A cache hit whose files nobody asks for does not run it. Neither does writing
a cached `codegen = "copy"` output to the tree, so a generated file that names
a path on the machine that made it can name one that does not exist here.

### What `"inputs"` refuses

heph refuses it, at definition time, where dependents could go stale or the
output would not be kept:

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
itself is cached from a time when it had another `key_on`. Drop the variables
from the runner, or set `"key_on": "output"` in the target's `cache`.

heph does not check the `path:` option of the `exec` and `bash` drivers. The
host directories it names are on the target's `PATH`, and what is in them
reaches no key. Do not use `"inputs"` on a target whose output depends on a
program found there.

A target also cannot use one as its `runner`, directly or through a group: the
runner's `fingerprint` would reach no key
([EXEC_RUNNERS.md](EXEC_RUNNERS.md)). A runner built with one is fine.

### Differences nobody notices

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

## For a driver author

`Input.origin_id` is yours: name it as you like. heph compares it for equality
and puts its bytes in the key, and trusts it to keep these rules. A wrong id is
a stale result, with no error.

1. **It names where the run reads the input**, not which entry of a list the
   input is.
2. **Inputs the run treats as one unordered set share one id.** Sort what the
   run is shown, or refuse more than one; never take the first of several. Put
   a position in the id only when the order changes the result.
3. **No producer's address in it.** A dep renamed with the same bytes keeps its
   consumers cached.
4. **A result that holds producers' addresses says so**: annotate the input
   `source_map=true` (`SOURCE_MAP_ANNOTATION`), which is also how the run gets
   them. The key then holds the address, a group's members' included.
5. **An input merged from a `transitive` gets an id of its own** for the place
   it joins, distinct from every id of the target's own inputs. Do not copy a
   sandbox `Dep.id` or `Tool.id`.

`Input.dep_name` is not the place: it is the name the target's author gave the
dep, for approval notices and for selecting from a group, and is in no record.
A consumer of `//p:G|lib` is keyed on the members it gets, whatever the name. A
plugin's driver may set it as a builtin one does. Only the plugin interface
before protocol 1 cannot carry it: there, a def that names an input is refused.

A driver that hashes its `Input`s into its def hash with their own `Hash` has
the name in there, where there is one, so for such a driver renaming a dep
reruns the target.

What the builtin drivers do:

| Inputs | Id |
|---|---|
| `exec`/`bash` `deps`, `runtime_deps`, `tools` | the option and the dep's name. Deps under one name are a set, listed by path |
| their `hash_deps` | the option alone. A run is shown neither the files nor the name, so all are one set, and renaming a group moves no key |
| the same, merged from a `transitive` | ids of their own, never shared with the target's own inputs, nor between hashed and unhashed ones. They still join the variables of the target's deps of that name (`$SRC_<name>`) |
| `oci.image`'s `layers`, `oci.index`'s `images` | the position: a layer goes over the ones before it |
| `oci.layer`'s `srcs`, `oci.docker_build`'s context groups | a set |
| the sources of a Go compile or lint, and the reports a Go lint gate reads | the position: they are read in that order |
| the other deps of a Go target | the dep's name |
| `go.golist`'s deps | the dep's name, with `source_map=true`: the listing holds the addresses |
| `${read://…}` and `${src://…}` in an option | the option's path and which of its producers it is, so two references in one option are two places. A target named by two options is two inputs, one for each place |
| `${read://…}` in a credential's declaration | the same, after the credential's position among those the target names that read something |

### What stays with the driver

heph writes none of these into a key. A driver whose output depends on one
hashes it into its def hash:

- **The machine**: the operating system and the architecture. In every key they
  would end the sharing between Linux and macOS.
- **The target's own name**, which a run can read in its def.
- **The plugin's own options** in `.hephconfig`, its **code**, and the version of
  the host it runs on. heph puts nothing of a host or of a guest's code into a
  key ([PLUGINS.md](PLUGINS.md#writing-a-host)).
- **The order** of the outputs, of a group's paths, of the support files and of
  an input's filters. The key sorts them, and a run gets them as the def has
  them.
- **What a `${runtime_read://…}` names.** The key holds that there is one, and
  not which target it reads.
- **That an unhashed input exists**, with its `origin_id`, `unpack_root`,
  filters and annotations. An unhashed input is the driver's word that the
  output does not depend on it, and that covers these too.
- **That a dep on a transparent target without members exists.** It has no
  record, and a run still finds the input in its def. `exec` hashes the names
  of its groups for this, since `$SRC_<GROUP>` is set for an empty one.
- **`staging` not said, against `COPIED`.** The key holds the two as one, and a
  run can tell them apart in its def.

## The key format (K6)

A key is the name of its format, `-` and 16 hex digits (`k4-05e1…`), and the
hashed bytes start with that name too. Every store files a result under this
text, so a result of another format is never found. Nothing may parse a key or
cut it. Every key moves once on the upgrade that introduces a format:

- every workspace rebuilds cold once;
- a remote cache holds every generation until it is garbage-collected, and an
  older and a newer heph can share a bucket safely: their keys never collide,
  and neither misreads the other's entries;
- a downgrade finds its own older entries where they have not been trimmed.

`heph inspect hashin` values change with it. A format's name is never reused
for a different one.

### The bytes

A key is the XXH3-64 hash (seed 0) of these bytes, with nothing between them.
`crates/engine/src/engine/meta/key_bytes.rs` writes them, and `key_golden_k4`
holds one key's bytes written out by hand.

`num(n)` is `n` as 8 bytes, the lowest first. `bytes(x)` is `num` of the length
of `x` in bytes, then `x`. `list(…)` is `num` of the number of items, then the
items. `one(b)` is a single byte. `opt(x)` is `one(0)` where the field is
absent, and `one(1)` `bytes(x)` where it is there, an empty text included.
"Sorted" compares byte by byte, a text by its own bytes without its length.
What is in a list twice is written twice, and counted twice, but for part 4.

| | Part | Bytes |
|---|---|---|
| 1 | the format's name | its text and a zero byte, without a length |
| 2 | the driver's name | `bytes(name)` |
| 3 | the def hash | `bytes(def_hash)` |
| 4 | the references in the target's options | `list` of `bytes(word)` `bytes(text)`, sorted by word, then text, each pair once |
| 5 | the outputs | `list` of groups, sorted by name: `bytes(name)`, then a `list` of paths. Several outputs of one group are one list |
| 6 | the support files | `list` of paths |
| 7 | the hashed inputs | `list` of records, sorted by their whole bytes |
| 8 | later parts | nothing today |

A builtin driver makes its **def hash** with Rust's own `Hash`, whose bytes Rust
does not promise to keep from one release to the next. A test in
`crates/core/src/debug_hash.rs` pins the ones heph relies on: if a toolchain
changes them, heph writes that encoding itself, and no key moves.

A **reference** is a `${word://…}` or `${word:…}` that heph resolves, by the
word its author wrote. For `read`, `runtime_read` and `src` the text is empty:
it holds an address, and what a `read` or a `src` brings is in the record of
its input. heph makes one input for each place one stands in, so the same
target in two options is two records. What a `runtime_read` names is in no key
unless the driver hashes it. For `resource` and `endpoint` the text is the
whole reference as written, such as `${resource:cpu}`, and never its value. A
`${word://…}` that heph takes for text is not in the list, so a heph that knows
a word and one that does not never share a key.

A **path** is `one(kind)` `bytes(path)` `one(collect)`: 0 for a file, 1 for a
directory, 2 for a pattern. Paths are sorted by kind, path, then `collect`.

A **record** is, in this order:

| | Field | Bytes |
|---|---|---|
| a | the input's `origin_id` | `bytes(origin_id)` |
| b | the producer's address, for the source map | `one(0)`, or `one(1)` `bytes(package)` `bytes(name)` and a `list` of `bytes(key)` `bytes(value)`, sorted by key |
| c | is it staged | `one(0)` or `one(1)` |
| d | the mode | `one(0)` standard, `one(1)` link, or for a tool `one(2)` `bytes(package)` |
| e | the staging | `one(1)` copied, `one(2)` read-only, `one(3)` read-only per file |
| f | the directory it is unpacked in | `opt(unpack_root)` |
| g | the role | `one(1)` dep, `one(4)` runner, `one(6)` src, `one(7)` driver |
| h | the driver's own annotations | `list` of `bytes(name)` `bytes(value)`, sorted by name |
| i | the group it selects | `opt(group)`: absent is every group, empty the unnamed one |
| j | the filters | `list` of `bytes(filter)`, sorted |
| k | the keyed entries | `list` of `one(kind)` `bytes(group)` `bytes(hashout)`, sorted by `hashout`, group, then kind: 0 for an output, 1 for a support file |

The `hashout` of an entry of an `"inputs"` dep is the text `hashin:` and the 16
hex digits of the XXH3-64 of `bytes("heph dependents key v2")` `bytes(hashin)`
`bytes(package)` `bytes(os)` `bytes(arch)` `bytes(group)` `one(kind)`, with the
dep's own package.

**A new fact** that an older heph would not know of becomes a later part,
`bytes(name)` `bytes(content)` behind the last record, under a name that no
part had before. Several are sorted by name. Only a target that uses the fact
has the part, so every other key stays. A change to what the parts above mean
is a new format, and moves every key.

Either way it is shown by `heph inspect hashin --inputs`: the key is written
from `KeyParts` and `InputParts`, and the report takes both apart field by
field, so a new field does not compile until the report has it.

### A recorded key never changes

Tests hold def hashes, keys and hashouts as recorded: `key_golden_k4`, the
constants beside the drivers' and the engine's tests, and
`crates/e2e/tests/e2e/recorded_hashes/`. Each stands for the caches of every
user, so **no key moves unless what a build produces does**, and a red one says
that the code is wrong, not the recording. Never copy the new value over it to
get the test green.

When one goes red:

1. Find what moved it. `HEPH_DEBUG_HASH` on both sides shows the first part that
   differs.
2. Does the target still build the same from the same inputs? Then no key may
   move: undo that part of the change. No refactoring, new order, renamed field,
   dependency or toolchain is a reason. A new option or fact is hashed only
   where it is used, so that every target without it keeps its key.
3. Does the driver now build something else, or did two builds that differ share
   a key? Then the driver's own format version goes up (`COREUTILS_VERSION` for
   the utilities), and the values of the targets it affects, and no others, are
   recorded again. The commit says which moved and why.
4. `key_golden_k4` and the bytes above never change. What they can't hold is a
   later part, or a new format with a name and a golden of its own.

A new target adds a value and changes none. A test that says two keys are equal,
or differ, holds whatever their values are.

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
  `via.reason: transitive_all_names`. The key holds what the consumer gets, so
  narrowing this to the selected name later would need no new format: only the
  consumers that then get fewer files, tools or variables would move.
- **A `${runtime_read://…}` in a builtin driver's option** reruns the target
  when its producer is renamed: the def hash holds the address there. What heph
  itself writes of a reference that names a target is its word, with no address
  (see [above](#bytes-and-names-never-addresses)).
- **Some drivers hold the order of a dep list.** `exec` and `bash` do not:
  `$SRC` and `$LIST_*` are sorted by path, so reordering a list or a group's
  members keeps them cached, and a target that needs an order uses named deps
  (`$SRC_FIRST $SRC_SECOND`). A `group` holds none either. A driver whose run
  can see the order names each entry by its position, so it is in the key: an
  image's `layers`, an index's `images`. The Go drivers do so
  only for the lists their run reads in order (a compile's and a lint's
  sources, and lint reports); their other lists are sets.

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

**The version of the machine's `bash` is unkeyed.** A `bash` target runs in the
host's `bash`, so machines with different versions (macOS ships 3.2) share each
other's results. Nor is the system or architecture that it reports (`$OSTYPE`,
`$HOSTTYPE`). This is an accepted gap; a `bash` provided by heph would close
it. See [COREUTILS.md](COREUTILS.md).

**The path a read-only input resolves to is unkeyed.** A dep under
`read_only_deps` and a tool's support files can be links into a shared stage
directory, whose path holds the address of the target that produced them. The
key holds the content and not that address, so renaming the producer changes
where the link points and keeps the consumer cached. The path inside the
sandbox does not change. A run that resolves the link (`realpath`,
`readlink -f`) and writes the result into its output was never reproducible:
that path also holds heph's home, which differs between checkouts and machines.
Write the path the target was given instead.
