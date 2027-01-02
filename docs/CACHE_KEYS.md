# Cache keys

A target's cache key (its `hashin`) decides a cache hit. When the key is the
same, the outputs are the same, and heph skips the run. On this page, a key
*moves* when its value changes. The page says:

- what the key holds, above all about a target's **deps**;
- the rules that hold for the key;
- where the key deliberately holds more, or less, than a target reads.

To see why a key moved, run `heph inspect hashin --inputs //p:t` on both
sides and `diff` the results. The command shows every part of the key:

- the driver, the def hash, the kinds of references, the outputs and the
  support files;
- the record of each hashed input. It has every entry the key reads and every
  output group the key skips. Each has its reason and the address of the input
  it belongs to.

[JSON_OUTPUT.md](JSON_OUTPUT.md#heph-inspect-hashin) has the fields. When only
`def_hash` differs, an option of the target or its driver changed. Then `diff`
the results of `heph inspect def //p:t`.

## What the key holds

The key is a hash of, in this order:

- the driver's name, and the target's def hash;
- which **references** its options hold (`${read://…}` and the others), by
  their word, without the address;
- the **outputs** the target declares: each group's name and its paths, sorted.
  For a path, the key holds its text, whether it is a file, a directory or a
  pattern, and whether heph collects it from the sandbox. The key does not hold
  the path's codegen mode, which says what heph does with the file afterwards;
- its **support files**, the same way as its outputs;
- one **record** per hashed input, sorted.

The key holds the outputs because a cache entry has only the outputs that were
declared when it was made. Without them, a driver that leaves an output out of
its def hash would be served an entry that lacks this output.

[The bytes](#the-bytes) are below. A record holds:

- the input's **`origin_id`**: the driver's own id for where the run reads the
  input (`exec`'s is `dep|one` for a dep under `one`). heph puts its bytes in
  the key and does not interpret them. A group's members take the id of the
  reference to the group. Inputs that share an id are keyed in no order;
- the producer's address, for an input the driver annotates `source_map=true`,
  and for no other;
- whether the input is staged, and its mode (`standard`, `link` or `tool`). For
  a tool, the record also holds its producer's package. The package is part of
  where the tool is staged: `$TOOL_<G>_ROOT` is that package's directory;
- how it is staged (`copied`, `read_only` or `read_only_per_file`; an input
  that says nothing is `copied`), and the directory it is unpacked in, if any;
- its role: `dep`, `runner`, `src` or `driver`. An input with another role is
  never hashed;
- the driver's own annotations on it;
- the output group the reference selects (`//p:a|lib`), or "all";
- the reference's filters (`//p:a[*.txt]`), sorted;
- the dep's **keyed entries**, sorted. They are every support file of the dep,
  and the outputs of the selected group, or of every group when none is
  selected. Each entry is `(kind, group, hashout)`.

Each field is length-prefixed. The group name is part of each entry. So a dep
that moves files from group `x` to group `y` moves the key of a `|x`
consumer, even when the dep's bytes overall are the same.

## Bytes and names, never addresses

**A key holds the files a dep gives (their paths and bytes) and the name the
consumer gives the dep, never the address of the target that made them.**
When a dep is renamed, or replaced by another target that makes the same files,
its consumers stay cached. A dep that moves to another package moves their keys
in only two cases: a path they get moves with it, or it has
[`"key_on": "inputs"`](#what-an-inputs-dep-contributes).

That is the default for every driver. There are two exceptions, where the run
sees more of the producer than its files, so the record holds that too:

- a tool's package;
- the whole address of an input whose driver asks for the source map
  (`source_map=true`). The source map tells a run which target made a file.

A driver never puts a dep's address in its def hash. A test
(`crates/e2e/tests/e2e/driver_dep_address.rs`) keys a target of every
first-party driver and renames its deps. The test fails on a driver it has no
entry for.

A [`relocate`](RELOCATE.md) follows the same rule. It places a file by the path
its dep gives and by its own options, never by the dep's package or address. So
its key holds neither the package nor the address. The keys of its consumers
hold each file's path in the dep and its new path, not the options that gave
them. So moving the dep moves their keys only when a path comes out different.

These still hold an address:

| What | Why |
|---|---|
| `${runtime_read://…}` in a driver option | The def hash covers the reference as written. What it reads is in no key, so nothing else would tell two of them apart. Of a `${read://…}` or a `${src://…}`, the def hash covers the word alone. |
| `go.golist` | Its run writes the address of each file's target to its output, and the address of the module download. Its `deps` are source-mapped. |
| `oci.load` without a `tag` | The repository it loads into the daemon is named after the image's address. Set `tag` to choose the name. |

A plugin's own driver can also hash the addresses it was given. Nothing in the
engine can check that. The targets of such a driver rerun when a dep is
renamed.

## The rules

- **The key covers everything a run can see of a hashed input.** That is
  everything the run can take from that dep for the target: the staged files,
  tool files, the bytes a `${read://}` reads, a runner's config, a group's
  members. Every engine path that reads a dep for a target goes through one
  entry point, so what is staged and what is keyed are one selection. A dep's
  output groups that the target does not select are **not** keyed: a change to
  one of them keeps the target cached.
- **Each input has one record.** The record binds the mode, the selection,
  the filters and the content together. The drivers of `hash_deps`, runners and
  Go deps leave the selection out of their def hash. For these, only the record
  binds the selection.
- **A record says where its content is read.** When two inputs with different
  ids trade contents, the key moves. When two inputs with one id do, it does
  not: the run is shown the same set of files. Renaming a producer that makes
  the same bytes moves no key, unless the run is told its address. The driver
  must choose ids for which this holds: see
  [For a driver author](#for-a-driver-author).
- **A selection names a declared group.** heph refuses `//p:a|tpyo` on a dep
  that declares no output group `tpyo`, because it would key nothing. heph
  refuses it when it expands the target's inputs, for every kind of input
  (`deps`, `tools`, `hash_deps`, a deferred `${read://}` producer). A runner
  takes no `|group` at all: it is read whole. A devenv runner puts nothing of
  the machine or the user into that content. [EXEC_RUNNERS.md](EXEC_RUNNERS.md#what-moves-the-key-of-a-target)
  lists what moves the keys of its targets.
- **A group's own def decides its selection.** heph reads what `//p:G|x` takes
  from a transparent group in `G`'s def, never from what a member produced. The
  def gives its dep names or, when it has one unnamed dep, that dep's declared
  output groups. See [GROUP.md](GROUP.md).
- **Support files are always keyed.** A dep's support files are in its
  record whatever the selection, whether or not this target stages them.
  `--inputs` reports them with `reason: support_always_keyed`.

## What dependents are keyed on: `cache.key_on`

The `hashout`s above are hashes of the dep's real output. So a target has no
key until its deps have run or heph has found them in a cache. That is a problem
for a dep whose files only work on the machine that made them, such as a
[`nix`](plugins/nix.md) target. Its files cannot go to the remote cache, so
every machine has to run the dep. This holds even for a machine that would then
find all of the dep's dependents in the remote cache.

Two independent settings in a target's `cache` decide this:

- `remote`: whether its files go to the remote cache. `True` by default.
- `key_on`: what its dependents are keyed on. `"output"`, the default, is the
  hashes of the real output. `"inputs"` is the target's own `hashin`, which heph
  knows without running or fetching the target.

This happens on a machine with an empty cache, when the dependents are in the
remote cache:

| | `"key_on": "output"` | `"key_on": "inputs"` |
|---|---|---|
| `"remote": True` | the target is a remote hit, for its hashes only | the target is not looked at |
| `"remote": False` | the target **runs**, to find out the dependents' keys | the target is not looked at |

So use `cache = {"remote": False, "key_on": "inputs"}` for a target whose files
work on one machine only. Where the files are shared, `"inputs"` saves little.
There, it is for a target whose entries may be gone from the remote cache, or
that is slow to run.

`key_on` is not in the target's own key. Changing it re-keys the target's
dependents once.

**Use `"inputs"` only on a target whose output is fully decided by its hashed
inputs.** You state that by writing it, and nothing checks it. A target that
fetches "latest", reads the clock or depends on something installed on the
machine keeps `"output"`.

### What an `"inputs"` dep contributes

An `"inputs"` dep is one with `"key_on": "inputs"`. It has one keyed entry per
output group, and one for its support files, even if it declares none. heph
derives each entry from:

- the dep's `hashin`, which holds the paths it declares;
- the group;
- the dep's package;
- the OS and architecture heph runs on. So a macOS and a Linux machine never
  share a dependent built with such a dep.

The entries are the same whether or not the dep ran on this machine.

The entries hold the package because a run sees it, in `$PWD`, and the `hashin`
does not hold it: `echo $PWD > $OUT` in two packages can have one `hashin`. So
moving the dep to another package reruns its dependents once. The entries do not
hold the dep's name. But a `hashin` holds the target's address when its driver
hashes it. The `nix` driver does, so renaming a `nix` target reruns its
dependents.

A dependent's driver is not told the hash of such a dep's content. The key
does not hold this hash, so an output made from it, such as a tag, could differ
under one key. `oci.push` fails when its `ref` uses `${image_hashout}` and the
image's target, or the member of a `group` it comes from, has
`"key_on": "inputs"`. A `relocate` in between is a target of its own, with its
own `key_on`, so `${image_hashout}` works there. A driver is also not told the
hash of a dep that its target does not hash, such as one in `runtime_deps`.

A change to an `"inputs"` dep reruns every dependent, also when the new output
has the same bytes. With `"output"`, the same bytes would keep them cached.
`heph inspect hashin --inputs` marks these deps with `keyed_on=inputs`.

### When an `"inputs"` target runs

An `"inputs"` target runs, or heph finds it in a cache, before anything that
needs its files:

- before a target that has it among its hashed deps runs, also when it is only
  reached through deps that are cached themselves;
- before the files of such a target's cache hit are used: staged for another
  target, or asked for with `--cat-out`, `--list-out` or `--copy-out`;
- before an `in_place` codegen target built with it changes a file in the
  tree, and before a frozen run reports a difference;
- when you ask for it by name.

A pattern such as `//...`, or a label, runs an `"inputs"` target it matches,
unless that target is in a cache. heph treats the members of a transparent
`group` it matches the same way. A cached member does not run the `"inputs"`
targets it was built with.

A cache hit whose files nobody asks for does not run the `"inputs"` target.
Writing a cached `codegen = "copy"` output to the tree does not run it either.
So a generated file can name a path of the machine that made it, and that path
may not exist on this one.

### What `"inputs"` refuses

heph refuses `"inputs"` at definition time where dependents could go stale or
heph would not keep the output:

- with local caching off (`"enabled": False`), or with `max_age_local`;
- on a target with a codegen output;
- on an `exec` or `bash` target with `runtime_deps`, `runtime_env` or
  `runtime_pass_env`: its run can read them, and no key holds them;
- on any target that reads something else no key holds: a
  `${runtime_read://…}`, or an unhashed value from a dep's `transitive`, such
  as its `runtime_pass_env`. Use `${read://…}`, or `pass_env` on the dep;
- on a `nix` target that is [not pinned to a commit](plugins/nix.md#pinning).

heph refuses one case later, because only the runner's output shows it. That is
a target under a [runner](EXEC_RUNNERS.md) whose config has a
`runtime_pass_env`, whether the target or the driver's `runner:` option names
the runner. heph refuses it before its command starts, and before a dependent
runs. This holds also when the target itself is cached from a time when it had
another `key_on`. Remove the variables from the runner, or set
`"key_on": "output"` in the target's `cache`.

[The CAs added to a machine](EXEC_RUNNERS.md#the-cas-added-to-this-machine) are
exempt: heph gives them to such a target too, and no key holds them.

With any `key_on`, no output may hold a CA file of the host, or the path of one. On
a machine with added CAs, every `exec` and `bash` target gets variables that name
such a file, also when it declares none. Its key then holds neither the path nor the
content. If the target copies the file into an output, the output has the CAs of the
machine that built it. Every machine with the same key gets that output from a
shared cache.

If a target names such a variable in `pass_env`, its key holds the path that the
variable has for heph, and never the content of the file.

heph does not check the `path:` option of the `exec` and `bash` drivers. The
host directories it names are on the target's `PATH`, and what is in them
reaches no key. Do not use `"inputs"` on a target whose output depends on a
program found there.

A target also cannot use an `"inputs"` target as its `runner`, directly or
through a group. The runner's `fingerprint` would reach no key
([EXEC_RUNNERS.md](EXEC_RUNNERS.md)). A runner may itself be built with an
`"inputs"` target.

### Differences nobody notices

- **Between machines.** The target can give one output on one machine and
  another elsewhere. Both machines still compute the same keys and share the
  dependents' results. Nothing compares the two outputs, and nothing warns.
- **On one machine.** A rerun (`--force`, or an entry whose host path is gone)
  can give another output. heph then warns and names the groups that changed,
  and the dependents keep their results. To rebuild one, run it with `--force`.
  If the output is meant to vary, set `"key_on": "output"` in its `cache`.
- **Within one request.** heph may have to rebuild an output already in use
  before the request ends. If it comes out different, the build fails, as it
  does for any target. The next run works.

## For a driver author

You choose the text of `Input.origin_id`. heph compares it for equality and puts
its bytes in the key. heph does not check that it follows these rules. A wrong
id gives a stale result, with no error.

1. **It names where the run reads the input**, not which entry of a list the
   input is.
2. **Inputs the run treats as one unordered set share one id.** Sort what the
   run is shown, or refuse more than one. Never take the first of several. Put
   a position in the id only when the order changes the result.
3. **It holds no producer's address.** A dep renamed with the same bytes keeps
   its consumers cached.
4. **A result that holds producers' addresses says so.** Annotate the input
   `source_map=true` (`SOURCE_MAP_ANNOTATION`), which is also how the run gets
   the addresses. The key then holds the address, and those of a group's
   members.
5. **An input merged from a `transitive` gets an id of its own** for the place
   it joins, distinct from every id of the target's own inputs. Do not copy a
   sandbox `Dep.id` or `Tool.id`.

Do not use `Input.dep_name` to say where the run reads an input. It is the name
the target's author gave the dep. heph uses it for approval notices and to
select from a group, and it is in no record. A consumer of `//p:G|lib` is keyed
on the members it gets, whatever the name. A plugin's driver may set it as a
builtin driver does.

A driver can hash its `Input`s into its def hash with their own `Hash`. The def
hash then holds the name, where there is one. For such a driver, a new name for
a dep reruns the target.

What the builtin drivers do:

| Inputs | Id |
|---|---|
| `exec`/`bash` `deps`, `runtime_deps`, `tools` | the option and the dep's name. Deps under one name are a set, listed by path |
| their `hash_deps` | the option alone. A run is shown neither the files nor the name, so all are one set, and renaming a group moves no key |
| the same, merged from a `transitive` | ids of their own. The target's own inputs never share them, and a hashed and an unhashed input never share one. They still join the variables of the target's deps of that name (`$SRC_<name>`) |
| `oci.image`'s `layers`, `oci.index`'s `images` | the position: a layer goes over the ones before it |
| `oci.layer`'s `srcs`, `oci.docker_build`'s context groups | a set |
| the sources of a Go compile or lint, and the reports a Go lint gate reads | the position: they are read in that order |
| the other deps of a Go target | the dep's name |
| `go.golist`'s deps | the dep's name, with `source_map=true`: the listing holds the addresses |
| `${read://…}` and `${src://…}` in an option | the option's path and which of its producers it is. So two references in one option are two places. A target named by two options is two inputs, one for each place |
| `${read://…}` in a credential's declaration | the same, after the credential's position among those the target names that read something |

### What stays with the driver

heph writes none of these into a key. A driver whose output depends on one
hashes it into its def hash:

- **The machine**: the operating system and the architecture. If every key held
  them, Linux and macOS could share no result.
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
  filters and annotations. With an unhashed input, the driver states that the
  output does not depend on it. This statement covers these too.
- **That a dep on a transparent target without members exists.** It has no
  record, and a run still finds the input in its def. `exec` hashes the names
  of its groups for this, because `$SRC_<GROUP>` is set for an empty group.
- **Whether `staging` is not said or is `COPIED`.** The key holds the two as
  one, and a run can tell them apart in its def.

## The key format

A key is the name of its format, `-` and 16 hex digits (`k4-05e1…`). The hashed
bytes start with that name too. Every store keeps a result under this text, so
heph never finds a result of another format. Nothing may parse a key or cut it.

Every key moves once on the upgrade that introduces a format:

- every workspace rebuilds once without a cache;
- a remote cache holds the entries of every format until they are
  garbage-collected. An older and a newer heph can share a bucket safely: their
  keys never collide, and neither misreads the other's entries;
- after a downgrade, the older heph finds its own entries where they have not
  been trimmed.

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
What is in a list twice is written twice, and counted twice. Part 4 is the only
exception.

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

A builtin driver makes its **def hash** with Rust's own `Hash`. Rust does not
promise to keep the bytes of `Hash` from one release to the next. A test in
`crates/core/src/debug_hash.rs` pins the ones heph relies on. If a toolchain
changes them, heph must write that encoding itself, so that no key moves.

A **reference** is a `${word://…}` or `${word:…}` that heph resolves. The key
holds the word its author wrote, and a text:

- For `read`, `runtime_read` and `src` the text is empty, because the reference
  holds an address. What a `read` or a `src` brings is in the record of its
  input. heph makes one input for each place a reference stands in, so the same
  target in two options is two records. What a `runtime_read` names is in no key
  unless the driver hashes it.
- For `resource` and `endpoint` the text is the whole reference as written, such
  as `${resource:cpu}`, and never its value.

A `${word://…}` that heph takes for text is not in the list. So a heph that
knows a word and one that does not never share a key.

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

**A new fact** that an older heph would not know of becomes a later part. It is
`bytes(name)` `bytes(content)` after the last record, under a name that no
part had before. Several are sorted by name. Only a target that uses the fact
has the part, so every other key stays. A change to what the parts above mean
is a new format, and moves every key.

`heph inspect hashin --inputs` shows the change in both cases. heph writes the
key from `KeyParts` and `InputParts`, and the report names every field of both.
So a new field does not compile until the report has it.

### A recorded key never changes

Tests hold def hashes, keys and hashouts as recorded: `key_golden_k4`, the
constants beside the drivers' and the engine's tests, and
`crates/e2e/tests/e2e/recorded_hashes/`. Each stands for the caches of every
user. So **no key moves unless what a build produces does**. When such a test
fails, the code is wrong, not the recording. Never copy the new value over the
recorded one to make the test pass.

When one fails:

1. Find what moved it. `HEPH_DEBUG_HASH` on both sides shows the first part that
   differs.
2. Does the target still build the same from the same inputs? Then no key may
   move: undo that part of the change. No refactoring, new order, renamed field,
   dependency or toolchain is a reason. Hash a new option or fact only where it
   is used, so that every target without it keeps its key.
3. Does the driver now build something else, or did two builds that differ share
   a key? Then raise the driver's own format version (`COREUTILS_VERSION` for
   the utilities). Record the values of the targets it affects again, and no
   others. The commit says which values moved and why.
4. `key_golden_k4` and the bytes above never change. What they can't hold is a
   later part, or a new format with its own name and its own golden test.

A new target adds a value and changes none. A test that says two keys are equal,
or differ, holds whatever their values are.

## Where the key holds more than the target reads

In each of these cases, an edit reruns the target when it did not need to. None
of them keeps a target cached that should rerun.

- **Filters do not narrow the content.** `//p:a[*.txt]` binds the filter, but
  heph reads the content per artifact. An edit to a file of the selected group
  that the filter leaves out still reruns the target. `--inputs` reports such an
  input with `filters_ignored_by_content`.
- **Support files are always keyed.** A hash-only or `${read://}` consumer
  reruns when a support file it never stages changes.
- **`//p:G|lib` inherits every member's `transitive`.** On a group with
  named deps, the `transitive` of every member, whatever its name, reaches a
  consumer of one name. So an edit to the `transitive` of a dep under `data`
  reruns a `|lib` consumer. `--inputs` reports those inputs with
  `via.reason: transitive_all_names`. The key holds what the consumer gets, so
  heph could narrow this to the selected name without a new format. Only the
  keys of consumers that then get fewer files, tools or variables would move.
- **A `${runtime_read://…}` in a builtin driver's option** reruns the target
  when its producer is renamed, because the def hash holds the address there.
  For a reference that names a target, heph itself writes only its word, with no
  address (see [above](#bytes-and-names-never-addresses)).
- **Some drivers hold the order of a dep list.**
  - `exec` and `bash` do not. They sort `$SRC` and `$LIST_*` by path, so a new
    order of a list or of a group's members keeps them cached. A target that
    needs an order uses named deps (`$SRC_FIRST $SRC_SECOND`).
  - A `group` holds no order either.
  - A driver whose run can see the order names each entry by its position, so
    the order is in the key: an image's `layers`, an index's `images`.
  - The Go drivers do so only for the lists their run reads in order: the
    sources of a compile and of a lint, and lint reports. Their other lists are
    sets.

## Where the key holds less than the target reads

**`runtime_deps` are unkeyed, and staged into the build sandbox.** An input
with `hashed: false` is visible to the run and never keyed, by design. These
are `runtime_deps`, `runtime_env`, `runtime_pass_env`, credentials, scratch,
`transitive` entries with `hash = False`, and `${runtime_read://}`. The rules
above hold for hashed inputs only.

`runtime_deps` need the most care. An `exec`/`bash` target gets them in
its **build** sandbox, under the same `SRC_*`/`LIST_*` variables as `deps`.
The key does not hold what a build step reads from one, so **a change to a
runtime dep does not rebuild the target**. If the build reads it, declare it in
`deps` (or `hash_deps`) instead.

**The version of the machine's `bash` is unkeyed.** A `bash` target runs in the
host's `bash`, so machines with different versions (macOS ships 3.2) share each
other's results. The system and the architecture that `bash` reports (`$OSTYPE`,
`$HOSTTYPE`) are unkeyed too. heph accepts this gap. A `bash` provided by heph
would close it. See [COREUTILS.md](COREUTILS.md).

**The path a read-only input resolves to is unkeyed.** A dep under
`read_only_deps` and a tool's support files can be links into a shared stage
directory. The path of that directory holds the address of the target that
produced them. The key holds the content and not that address. So renaming the
producer changes where the link points and keeps the consumer cached. The path
inside the sandbox does not change.

A run that resolves the link (`realpath`, `readlink -f`) and writes the result
into its output is not reproducible, even without a rename. That path also holds
heph's home, which differs between checkouts and machines. Write the path the
target was given instead.
