# Matrices: one declaration, many variants

`heph.core.matrix()` is a cross product. It enumerates the cells of some axes
and calls a cell function once per cell, with the values of that cell. It
returns a list of what each call returned, plus the value of a default cell when
you ask for one.

The matrix knows nothing about targets, platforms or the host. A cell can
declare targets, compute a URL, or do nothing at all.

```python
def _test(go, race):
    return target(
        name = "test.go" + go + (".race" if race else ""),
        driver = "bash",
        run = "go test %s ./..." % ("-race" if race else ""),
        tools = ["//tools/go:go" + go],
    )

TESTS = heph.core.matrix(
    axes = {"go": ["1.22", "1.23"], "race": [False, True]},
    cell = _test,
    default = {"go": "1.23", "race": False},
)
# [c.axes for c in TESTS.cells] == [{"go": "1.22", "race": False}, {"go": "1.22", "race": True},
#                                   {"go": "1.23", "race": False}, {"go": "1.23", "race": True}]
# [c.value for c in TESTS.cells] == ["//p:test.go1.22", "//p:test.go1.22.race",
#                                    "//p:test.go1.23", "//p:test.go1.23.race"]
# TESTS.default == "//p:test.go1.23"

target(name = "test", driver = "group", deps = [TESTS.default])
target(name = "test-all", driver = "group", deps = [c.value for c in TESTS.cells])
```

The matrix itself declares nothing and adds nothing to any hash. A target that a
cell declares is the same as if the BUILD file made the same call on that line:
`:test.go1.22.race` is an ordinary target. A cell names its own targets. Two
cells that build the same name declare one address twice. heph refuses that if
the declarations differ (see "Duplicate declarations").

heph caches a target that a cell declares and serves it to every machine, like
any other target. So **its config should come from the cell's arguments**, not
from `heph.core.os()` or `heph.core.arch()` read inside the cell.

`.cells` (a list in cell order), each cell's `.axes` and `.value`, and
`.default` are stable contracts. BUILD files, and files that `load()` a matrix,
depend on them.

## Arguments

| Argument | Meaning |
| --- | --- |
| `axes` | A dict of axis name to a list of values, in declaration order. A name is any string. `cell` gets it as a keyword argument. A name that a `def` cannot take as a parameter (`go-version`, `if`) reaches a `**kwargs` cell. A value is any Starlark value (a string, a bool, a list, a dict...) and is passed through unchanged. There is at least one axis, each has at least one value, and no two values of one axis are equal. A string, tuple or dict where a list is expected is refused, not iterated. |
| `cell` | Called once per cell, in cell order, with one keyword argument per axis. Returns any value, `None` included. Omitted: each cell's value is its `axes` dict. |
| `default` | Which cell `.default` reads. It is `None` (the default: no `.default` at all), or a dict that gives a value for every axis, such as `{"go": "1.23", "race": False}`. |
| `exclude` | A list of dicts: cells removed from the cross product. An entry names at least one axis (`exclude = [{}]` is refused, because it would match every cell), and only axes that exist. Each entry must match a cell of the full cross product, because one that matches none is a typo. Entries may overlap. Entries that each name an axis may together exclude every cell. |
| `include` | A list of dicts: cells added after the cross product, in list order. Each entry names every axis and nothing else. A value may be outside the axis list. It does not extend that list, so an `exclude` that names the value still matches nothing. An entry equal to an excluded cell adds it back. An entry equal to a cell that is still present is refused. |

heph compares values by Starlark equality. This holds for repeated values, and
when it matches `exclude`, `include` and `default` against cells. So `1` and
`1.0` are one value, and `["-race"]` matches `["-race"]`.

These are [GitHub Actions' `exclude`/`include` rules](https://docs.github.com/en/actions/writing-workflows/choosing-what-your-workflow-does/running-variations-of-jobs-in-a-workflow#expanding-or-adding-matrix-configurations),
with one difference. An Actions matrix is a list of jobs. A heph cell is a
function call, and you keep its return value.

## The result

`cells` is a list with one entry per cell, in cell order. First comes the cross
product without the `exclude` cells, where the last axis changes fastest. Then
come the `include` cells. Each entry has two attributes:

- `axes`: a dict of axis name to the cell's value, in axis declaration order.
- `value`: what `cell` returned, unchanged. Without `cell`, a dict equal to
  `axes`.

Cell order depends only on the arguments, so `[c.value for c in M.cells]` is
the same list on every machine.

```python
CMDS = heph.core.matrix(
    axes = {"go": ["1.22.5", "1.23.1"], "flags": [[], ["-race"]]},
    cell = lambda go, flags: "go%s test %s" % (go, " ".join(flags + ["./..."])),
    exclude = [{"go": "1.22.5", "flags": ["-race"]}],
)
# [c.value for c in CMDS.cells] ==
#     ["go1.22.5 test ./...", "go1.23.1 test ./...", "go1.23.1 test -race ./..."]
# CMDS.cells[2].axes == {"go": "1.23.1", "flags": ["-race"]}
```

To look a cell up by its values, build the dict you need:

```python
PLAIN = {c.axes["go"]: c.value for c in CMDS.cells if c.axes["flags"] == []}
# PLAIN == {"1.22.5": "go1.22.5 test ./...", "1.23.1": "go1.23.1 test ./..."}
```

An axis whose name is not an identifier reaches a `**kwargs` cell:

```python
V = heph.core.matrix(
    axes = {"go-version": ["1.22", "1.23"]},
    cell = lambda **kw: "go" + kw["go-version"],
)
# [c.value for c in V.cells] == ["go1.22", "go1.23"]
```

`heph.core.matrix()` never reads, checks or rewrites a cell's value. A relative
address that a cell returns stays relative. It means the package whose BUILD
file made the call, as any string in that file does. A cell that declares
several targets returns a dict, and each `.value` is that dict.

The result is an ordinary value. A `.star` file may build it at top level, and
several packages may `load()` it.

## The default

`default` is a dict that gives one value for every axis. `.default` is the
`value` of the cell that the dict names.

- `default = {"go": "1.23", "race": False}` names one cell of the first matrix
  in this doc. Dict order does not matter.
- Without `default` (or with `default = None`) the result has no `default`
  attribute: `hasattr(M, "default")` is false, and reading it fails.
- A string or any other value that is not a dict is refused.

Every mistake fails at the call: an unknown axis, a missing one, or values that
name no cell.

```
heph.core.matrix() at p/BUILD:12: default {go="1.24", race=False} names no cell of this
matrix. Its cells: {go="1.22", race=False}, {go="1.22", race=True}, {go="1.23", race=False},
{go="1.23", race=True}. Add it with include, or name another cell
```

A default built from `heph.core.os()` and `heph.core.arch()` depends on the host
(see "Per-platform release assets"). So does every target that uses it: the
config of that target holds the cell of this host, so its cache key changes with
the host. On a host with no cell, the call itself fails. A matrix without
`default` evaluates on any host. To see which cell a target got, run
`heph inspect spec //p:test`.

There is no alias target. If you want one stable name, write a `group` over
`M.default` yourself.

## Errors

Every error names the call site. The error of a failing cell also names the cell
by its values, written as Starlark reprs:

```
heph.core.matrix() at p/BUILD:4: cell go="1.23", race=True: Found `race` extra named
parameter(s) for call to …
```

## Duplicate declarations

Two different declarations of one address fail the evaluation of the package.
It does not matter whether they are in a cell, or whether they are in one BUILD
file or in two of the same package:

```
//p:tool is declared twice with different configs: p/BUILD:3 (cell go="1.22") and p/BUILD:3
(cell go="1.23"). They differ in config.url. If both come from a matrix cell, put the cell's
axis values in the target name; otherwise remove one declaration, or make them identical
```

heph keeps one of several identical declarations, such as two calls of the same
`.star` helper. It keeps the first one, at its position. Two declarations are
identical if all of these are equal:

- the driver as written: an omitted `driver` and the explicit default driver
  differ;
- the config, compared as values: dict order does not matter, and `-0.0` and
  `0.0` differ;
- the labels, `transitive` and `approval`;
- `doc`, `params`, `attach` and `endpoints`.

If heph kept the first of two different declarations, `name = "tool"` in every
cell would give the output of one cell to all of them. Two names joined from
values can also be equal (`"1.2"` + `"3"` against `"1"` + `"2.3"`). heph refuses
that in the same way.

## Limits

- A call has at most 1,024 cells. heph counts the cross product plus `include`
  before the first cell runs: `heph.core.matrix() at p/BUILD:12 would have
  2,048 cells; the limit is 1,024`. Real matrices have 3 to about 120 cells.
- A cell may not call `heph.core.matrix()`.

## Per-platform release assets

The common case of a download has one `heph.gh.release_asset` per platform, each
pinned by its own `sha256`. `release_asset` returns `//<pkg>:<name>`, and the
cell returns that address.

<!-- crates/e2e gh_release_asset::gh_release_matrix_example evaluates the block below. -->
```python
ASSETS = {
    "linux/amd64":  ("tool-x86_64-unknown-linux-gnu.tar.gz",  "<sha256>"),
    "linux/arm64":  ("tool-aarch64-unknown-linux-gnu.tar.gz", "<sha256>"),
    "darwin/arm64": ("tool-aarch64-apple-darwin.tar.gz",      "<sha256>"),
}

def _tool(platform):
    asset, sha = ASSETS[platform]
    return heph.gh.release_asset(
        name = "tool." + platform.replace("/", "-"),
        repo = "acme/tool",
        tag = "v1.2.0",
        asset = asset,
        sha256 = sha,
        extract = True,
        strip_components = 1,
    )

TOOL = heph.core.matrix(
    axes = {"platform": ["linux/amd64", "linux/arm64", "darwin/arm64"]},
    cell = _tool,
    default = {"platform": heph.core.os() + "/" + heph.core.arch()},
)
```

`TOOL.default` is the tool for this machine (`tools = [TOOL.default]`).
`[c.value for c in TOOL.cells]` is the tool for every platform, so a darwin
laptop can bundle the `linux/arm64` one.

## Multi-arch OCI images

`oci.image(layers_by_platform = ...)` takes a dict of platform to address, so
build it from the cells:

```python
LAYER = heph.core.matrix(axes = {"platform": ["linux/amd64", "linux/arm64"]}, cell = _layer)
heph.oci.image(
    name = "image",
    layers_by_platform = {c.axes["platform"]: c.value for c in LAYER.cells},
    ...
)
```

## What a matrix is not

- **Not a configuration.** Building a `linux/arm64` cell does not rebuild its
  deps for `linux/arm64`: each cell names its own deps.
- **Not remote execution.** A command that works on only one platform still runs
  on the host, and fails there, as it does outside a matrix. Pick which cells to
  run.
- **No implicit context.** A cell sees only its arguments. A plugin function
  called in a cell does not learn the cell's values. Pass them explicitly, as
  `goos`, `goarch` or the arguments that the function takes.
- **No address sugar.** A target of a cell is a named target. The matrix adds no
  `//p:tool@platform=linux/arm64` form. An `@` argument in an address keeps its
  meaning: a declared param, or an address arg of the provider, such as Go's `v`
  (see [`ATTACH.md`](ATTACH.md#params)).
