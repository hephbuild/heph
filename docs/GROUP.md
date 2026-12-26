# The `group` driver

A `group` target collects other targets under one name. `deps` is its only
option. It is **transparent**: it never runs and has no outputs of its own, and
a target that depends on it gets its members instead, each as the member was
written. To leave files out or give them other paths, use a
[`relocate`](RELOCATE.md), or `heph.relocate.files(...)` for those of several
deps.

When a pattern such as `//...`, or a label, matches a group, its
members are cached or built as if the pattern had matched them. **heph does not
download the output files of a member that is in the remote cache.** To get
them, name the group (`heph run //p:G`), add `--force`, or ask for output
(`--list-out`, `--cat-out`, `--copy-out`). A member that has support files and
no outputs is the exception: its files are always fetched.

The rest of this page is about selecting part of a group, `//p:G|x`, and what
that does to a consumer's cache key ([CACHE_KEYS.md](CACHE_KEYS.md)).

## Named deps

`deps` takes a list, or a dict naming its deps, the shape `exec`'s `deps`
takes:

```python
target(
    name = "G",
    driver = "group",
    deps = {
        "lib": [":a", ":b|y"],
        "data": [":c"],
    },
)

target(
    name = "app",
    driver = "bash",
    deps = [":G|lib"],
    run = ["cat $SRC > $OUT"],
    out = "app.txt",
)
```

- `:G|lib` takes `:a` and `:b|y`, each as written, its own `|group` and
  filters kept. `app` stages and keys those two only: an edit to `:c` keeps
  `app` cached.
- `:G` takes every dep under every name, as a list does.
- `:G|x`, where `x` is not one of the names, fails and lists the names.
- The names always decide. Nothing falls through to the members' own output
  groups: `:G|y` fails even though `:b` declares a group `y`.
- A name with no deps (`{"x": []}`) is refused when the BUILD file is
  parsed: `//p:G: deps["x"] is empty; a named dep list needs at least one dep
  (drop the name)`. A group's names are the names its deps carry. An empty
  list (`[]`, or `{"": []}`) is still a group with no deps.
- The same dep under two names is two members: `:G|a` and `:G|b` each take
  it once, and `:G` takes it twice.
- A name may not contain `|`, `[`, `]`, `:`, `/` or whitespace, and a dict
  may not mix the empty name with real names. `{"": [...]}` alone is the list
  form, with the same def hash.
- A dep under a name can itself be a transparent group: `{"lib": [":H"]}`
  takes all of `H`.

## One unnamed dep passes through

With `deps = [":d"]`, `:G|x` means `:d|x`, checked against `d`'s declared
output groups. Filters on the dep are kept: `:d[f]` becomes `:d|x[f]`. If the
dep is written `:d|y`, only `:G|y` (or `:G`) is accepted. If `d` is itself a
transparent group, the same rules apply to it.

Until now a selection on a group was ignored and every output group of the
dep was staged. For one release, heph logs a warning when a pass-through
narrows what a target got before:

```
a selection on a group of one dep now selects that output group of the dep;
before, it was ignored and every output group was staged
```

## The rule

| `G`'s deps | `:G` | `:G\|x` |
|---|---|---|
| named | every dep under every name | the deps named `x`; an unknown `x` is an error |
| one unnamed dep `:d` | `:d` | `:d\|x` (an error if the dep already selects another group) |
| zero, or two or more, unnamed deps | every dep | an error: name the deps |

A filter on a group reference (`:G[f]`, `:G|x[f]`) is refused: the group has
no outputs of its own to filter.

## `--copy-out`

`heph run //p:etc --copy-out DIR` puts the files of every member in `DIR`, as
for any selection of several targets: two different files on one path are an
error, and nothing is copied.

## Error texts

Agents match on these; their wording is pinned by tests.

Unknown name (the hint is shown only when a name is close):

```
//p:app: input "//p:G|libs": group //p:G declares named deps [data, lib]; "libs" is none of them (did you mean "lib"?). Use one of: //p:G|data, //p:G|lib, or //p:G for all.
```

Unnamed group with two or more deps, or with none:

```
//p:app: input "//p:G|x": //p:G is a transparent group with 2 unnamed deps, so |x has nothing to select. Name them in //p:G: group(deps = {"x": [...]}), or select on a member directly (//p:a|x).
//p:app: input "//p:G|x": //p:G is a transparent group that has no deps, so |x has nothing to select. Name them in //p:G: group(deps = {"x": [...]}).
```

The only dep already selects a group:

```
//p:app: input "//p:G|x": //p:G's only dep is "//p:d|y", which already selects |y. Use //p:G (it already means |y), or change the dep in //p:G to //p:d.
```

A filter on a group reference:

```
//p:app: input "//p:G[f.txt]": //p:G is a transparent group, which has no outputs of its own to filter. Filter its members in //p:G, or depend on a member directly with the filter.
```

An option `group` no longer has (`include`, `exclude`, `strip_prefix`, `prefix`,
`rename`, `resources`; see [Upgrading](#upgrading)):

```
//p:G: `group` only collects deps; it has no `prefix`. Use driver = "relocate" for one dep, or heph.relocate.files(...) for several, and write paths from the workspace root: see "Upgrading" in docs/GROUP.md.
```

A selection through a pass-through that the dep does not declare is the
ordinary undeclared-group error:

```
//p:app: input "//p:d|tpyo" in `deps`: //p:d declares no output group "tpyo" (it declares "x", "y")
```

## Cache keys

A consumer of `:G|lib` keys only the deps under `lib` (and their support
files): see [CACHE_KEYS.md](CACHE_KEYS.md). One exception, which over-hashes:
the `transitive` of every member of `G`, whatever its name, reaches a consumer
of any one name.

The members fill the place of the reference to the group. Swapping two groups'
members, or what `:G|x` and `:G|y` name, moves the key of a consumer that reads
them in two places. Renaming `G` or a member keeps every consumer cached
([CACHE_KEYS.md](CACHE_KEYS.md#bytes-and-names-never-addresses) lists the
exceptions). Reordering `deps` keeps an `exec` or `bash` consumer cached: its `$SRC` lists the files by path, never in
the order `deps` does. A target that needs an order names its own deps
(`deps = {"first": [":a"], "second": [":b"]}`) and reads `$SRC_FIRST
$SRC_SECOND`.

An approval notice goes by the name of the target's own dep on the group, never
by the group's names for its members: with `deps = {"plan": ":G"}`, `notice =
["plan"]` shows every member of `G`. Unnamed deps go by the option they are
listed in: `deps` for `deps = [":G"]`, and `src` for `template`'s `src`.

Only a dep of a driver built into heph (`exec`, `bash`, `template`) has a name.
A dep of a plugin's driver goes by its option when the driver reports one
(`deps` for a Go target), and no notice can show it otherwise: `image` of
`oci.push` and `layers` of `oci.image` are refused.

A driver that takes one thing from a dep refuses a group that hands it
several: `oci.image`'s `base`, `oci.docker_build`'s `bases` and an entry of
`oci.index`'s `images` each take one image, and an entry of `oci.image`'s
`layers` takes one layer.

`heph inspect hashin --inputs //p:app` shows each member with the group and
name it was selected through (`via`).

## Upgrading

A `group` used to filter and move files itself. One that sets `include`,
`exclude`, `strip_prefix`, `prefix` or `rename` now fails to parse. Replace it
with a [`relocate`](RELOCATE.md) when it had one dep, and with
[`heph.relocate.files`](RELOCATE.md#many-deps-hephrelocatefiles) when it had
several:

```python
# before
target(
    name = "etc",
    driver = "group",
    deps = ["//a:conf", "//b:conf"],
    strip_prefix = "out",
    prefix = "etc",
)

# after
heph.relocate.files(
    name = "etc",
    deps = ["//a:conf", "//b:conf"],
    strip_prefix = "{package}/out",
    prefix = "etc",
)
```

What differs:

- paths are matched from the workspace root only. The group's patterns also
  matched relative to the dep's package, so rewrite each `include` and
  `exclude`: `["out/x"]` on a dep of package `p` becomes `["p/out/x"]`, or
  `["{package}/out/x"]` in the function;
- `strip_prefix` must be a prefix of every file that is left. It used to leave
  the others where they were;
- each `include` pattern must match a file, and so must each `exclude` pattern
  that does not start with `**`;
- a `[filter]` works on a reference to a `relocate` (`:yq[bin/yq]`), and not
  on one to a `group`.

`resources` on a group now fails to parse too: move it to the `relocate`; on a
group that only collects, drop it. Any of these options set to nothing (`prefix =
None`, `include = []`) still parses.

A selection on a transparent group used to be ignored. Before upgrading,
search BUILD files for `|` on references to group targets:

- on a group with one unnamed dep, it now selects that dep's output group,
  so the consumer gets less than before (a warning says what it no longer
  stages);
- on a group with zero or several unnamed deps, it now fails: name the deps,
  or drop the selection;
- an undeclared `|group` on any reference, and any `|group` on a runner, now
  fail as well.
