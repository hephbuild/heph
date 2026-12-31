# The `group` driver

A `group` target collects other targets under one name. `deps` is its only
option. It is **transparent**: it never runs and has no outputs of its own. A
target that depends on it gets its members instead, each as the group's `deps`
wrote it. To leave files out or give them other paths, use a
[`relocate`](RELOCATE.md), or `heph.relocate.files(...)` for the files of several
deps.

A pattern such as `//...`, or a label, can match a group. heph then finds its
members in a cache or builds them, as if the pattern had matched them. **heph does
not download the output files of a member that is in the remote cache.** To get
them, name the group (`heph run //p:G`), add `--force`, or ask for output
(`--list-out`, `--cat-out`, `--copy-out`). There is one exception: heph always
fetches the files of a member that has support files and no outputs.

The rest of this page is about selecting part of a group, `//p:G|x`, and what
that does to a consumer's cache key ([CACHE_KEYS.md](CACHE_KEYS.md)).

## Named deps

`deps` takes a list, or a dict that names its deps, as `exec`'s `deps` does:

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

- `:G|lib` takes `:a` and `:b|y`, each as written, with its own `|group` and
  filters. `app` stages and keys those two only: an edit to `:c` keeps
  `app` cached.
- `:G` takes every dep under every name, as a list does.
- `:G|x`, where `x` is not one of the names, fails and lists the names.
- Only the names decide. heph never looks at the members' own output groups:
  `:G|y` fails even though `:b` declares a group `y`.
- heph refuses a name with no deps (`{"x": []}`) when it parses the BUILD file:
  `//p:G: deps["x"] is empty; a named dep list needs at least one dep
  (drop the name)`. A group has only the names that its deps have. An empty
  list (`[]`, or `{"": []}`) is still a group with no deps.
- The same dep under two names is two members: `:G|a` and `:G|b` each take
  it once, and `:G` takes it twice.
- A name may not contain `|`, `[`, `]`, `:`, `/` or whitespace. A dict may not
  mix the empty name with real names. `{"": [...]}` alone is the list form, with
  the same def hash.
- A dep under a name can itself be a transparent group: `{"lib": [":H"]}`
  takes all of `H`.

## One unnamed dep passes through

With `deps = [":d"]`, `:G|x` means `:d|x`. heph checks `x` against `d`'s declared
output groups. It keeps filters on the dep: `:d[f]` becomes `:d|x[f]`. If the
dep is written `:d|y`, heph accepts only `:G|y` (or `:G`). If `d` is itself a
transparent group, the same rules apply to it.

An older heph ignored a selection on a group and staged every output group of the
dep. For one release, heph logs a warning when a target gets less than it got from
the older heph:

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

heph refuses a filter on a group reference (`:G[f]`, `:G|x[f]`), because the group
has no outputs of its own to filter.

## `--copy-out`

`heph run //p:etc --copy-out DIR` puts the files of every member in `DIR`, as
for any selection of several targets. Two different files on one path are an
error, and heph then copies nothing.

## Error texts

Agents match on these texts, and tests pin their wording.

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

An option that only an older `group` had (`include`, `exclude`, `strip_prefix`, `prefix`,
`rename`, `resources`; see [Upgrading](#upgrading)):

```
//p:G: `group` only collects deps; it has no `prefix`. Use driver = "relocate" for one dep, or heph.relocate.files(...) for several, and write paths from the workspace root: see "Upgrading" in docs/GROUP.md.
```

When `:G|x` passes through to a dep that does not declare `x`, the error is the
same as for a direct reference to that dep:

```
//p:app: input "//p:d|tpyo" in `deps`: //p:d declares no output group "tpyo" (it declares "x", "y")
```

## Cache keys

A consumer of `:G|lib` keys only the deps under `lib` (and their support
files): see [CACHE_KEYS.md](CACHE_KEYS.md). There is one exception, where the key
holds more than that. The `transitive` of every member of `G`, whatever its name,
reaches a consumer of any one name.

The members take the place of the reference to the group. A consumer may read two
groups, or `:G|x` and `:G|y`, in two places. If the two trade their members, the key
of the consumer moves. Renaming `G` or a member keeps every consumer cached
([CACHE_KEYS.md](CACHE_KEYS.md#bytes-and-names-never-addresses) lists the
exceptions).

A new order of `deps` keeps an `exec` or `bash` consumer cached. Its `$SRC` lists
the files by path, never in the order of `deps`. A target that needs an order names
its own deps (`deps = {"first": [":a"], "second": [":b"]}`) and reads `$SRC_FIRST
$SRC_SECOND`.

An approval notice uses the name of the target's own dep on the group, never
the group's names for its members. With `deps = {"plan": ":G"}`, `notice =
["plan"]` shows every member of `G`. For an unnamed dep, the notice uses the option
it is listed in: `deps` for `deps = [":G"]`, and `src` for `template`'s `src`.

Only a dep of a driver built into heph (`exec`, `bash`, `template`) has a name.
For a dep of a plugin's driver, the notice uses its option when the driver reports
one (`deps` for a Go target). Otherwise no notice can show the dep: heph refuses
`image` of `oci.push` and `layers` of `oci.image`.

A driver that takes one thing from a dep refuses a group that gives it several.
`oci.image`'s `base`, `oci.docker_build`'s `bases` and an entry of
`oci.index`'s `images` each take one image. An entry of `oci.image`'s
`layers` takes one layer.

`heph inspect hashin --inputs //p:app` shows each member with the group and the
name that selected it (`via`).

## Upgrading

A `group` in an older heph could filter and move files itself. One that sets
`include`, `exclude`, `strip_prefix`, `prefix` or `rename` now fails to parse.
Replace it with a [`relocate`](RELOCATE.md) when it had one dep, and with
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

- `relocate` matches paths from the workspace root only. The group's patterns also
  matched relative to the dep's package. So rewrite each `include` and
  `exclude`: `["out/x"]` on a dep of package `p` becomes `["p/out/x"]`, or
  `["{package}/out/x"]` in the function;
- `strip_prefix` must be a prefix of every file that is left. The group left
  the other files where they were;
- each `include` pattern must match a file, and so must each `exclude` pattern
  that does not start with `**`;
- a `[filter]` works on a reference to a `relocate` (`:yq[bin/yq]`), and not
  on one to a `group`.

`resources` on a group now fails to parse too. Move it to the `relocate`, or remove
it from a group that only collects. Any of these options set to nothing (`prefix =
None`, `include = []`) still parses.

An older heph ignored a selection on a transparent group. Before you upgrade,
search BUILD files for `|` on references to group targets:

- on a group with one unnamed dep, it now selects that dep's output group,
  so the consumer gets less than before (a warning says what it no longer
  stages);
- on a group with zero or several unnamed deps, it now fails: name the deps,
  or remove the selection;
- an undeclared `|group` on any reference, and any `|group` on a runner, now
  fail as well.
