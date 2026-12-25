# The `relocate` driver

A `relocate` target gives the files of **one** dep other paths, or leaves some
of them out, without copying a byte. It starts no process, makes no sandbox
and stores nothing in the cache: the dep stays cached as it was, and the paths
are worked out again on each build. A `bash` target running `cp` would store a
second copy of every file.

```python
target(
    name = "yq",
    driver = "relocate",
    dep = ":yq_download",
    include = ["**/yq_*"],
    rename = "bin/yq",
)
```

To put several targets under one name, use a [`group`](GROUP.md); a `group`
of `relocate`s makes one tree out of files from several packages.
`example/relocate/BUILD` has runnable examples.

## Paths

Every path in an option, a source or a destination, is written **from the
workspace root**, never from a package. A target's outputs are at
`<package>/<out>`: `out = "build/server"` in package `app` is
`app/build/server`. `heph inspect outputs //app:bin` lists the paths a target
emits, and on the `relocate` itself, where they ended up.

## Options

They apply in this order.

| Option | |
|---|---|
| `dep` | Required: one reference. `\|group` and `[filter]` work, and only what they select is there for the other options. A `group` counts as one set of files. |
| `include` | Glob patterns (a string or a list) of the files to keep: `*` within a path component, `**` across them, `{a,b}`, `[…]`. |
| `exclude` | Glob patterns of the files to leave out, after `include`. |
| `rename` | A string is the whole new path of the one file that is left (`"bin/yq"`); it is not combinable with `strip_prefix` or `prefix`. A dict maps exact emitted paths to new ones (`{"app/build/server": "bin/server"}`); the other files follow `strip_prefix` and `prefix`. |
| `strip_prefix` | A leading directory removed from each path (`app/build`). It matches whole components: `a/out` is not a prefix of `a/output/x`. |
| `prefix` | A directory the files are put under, after `strip_prefix` (`lib`). |
| `resources` | What the target reserves while it runs ([RESOURCES.md](RESOURCES.md)). Default `{"cpu": 0}`: nothing. Never hashed. |

`rename = {}`, `include = []` and `exclude = []` are the same as leaving the
option out. There is no `cache` option: the target owns no bytes to cache.

<!-- `heph.relocate.files`, the function for many deps, is documented here. -->

## Errors

An option that applies to nothing is an error, so a typo or a dep that moved
its files does not pass unseen.

When the BUILD file's target is parsed (`heph query`, `heph validate`):

- no `dep`, or no option set at all: depend on the target directly;
- a string `rename` with `strip_prefix` or `prefix`;
- a pattern that is not a valid glob;
- a `strip_prefix`, `prefix` or destination that is absolute, has a `..`, or
  names nothing (`""`, `"."`). `./a//b/` is `a/b`.

When it runs, with the first few of the dep's paths:

- the dep has no output file, or `exclude` leaves none;
- an `include` pattern that matches no file. An `exclude` pattern may;
- a file that is left, and that `rename` does not place, is not under
  `strip_prefix`;
- a string `rename` with several files left;
- a dict `rename` key that is not a path the dep emits, or that
  `include`/`exclude` leave out;
- `strip_prefix` or `prefix` set while `rename` places every file;
- two different files on one path, or one under the path of another (`etc`
  and `etc/x`). One file reached twice, through two members of a `group`, is
  one file.

Two `relocate`s that put a file on one path are each fine. The target that
depends on both is refused, as for any two deps.

## What does not move

- **Support files** keep their paths: no option applies to them, and
  `include` does not leave them out. They count when two files land on one
  path.
- **Symlinks are not rewritten.** A relative link that pointed at another of
  the dep's files dangles unless the two move together.
- **What the dep hands down in `transitive`** reaches the consumers of the
  `relocate`, at its own paths: a relocated tool keeps the tools and the
  environment it needs.

A `relocate` of one file is a tool like the target that made it, run by its
new file name. How many files it gives is known once it has run, so a
`relocate` of several listed in `tools` fails the consumer then, not at
`heph query`.

## Cache keys

A consumer's key holds the dep's content and, for each file, its path in the
dep and its new path. It does not hold the options: writing them another way
that gives the same paths keeps consumers cached, and any path that changes
reruns them. Renaming the dep, or moving it without moving its files, keeps
them cached too ([CACHE_KEYS.md](CACHE_KEYS.md)).

The dep's content counts as a whole: when one file of an artifact changes, the
consumers of the others in it rerun, even if `include` left the changed file
out. Select an output group (`dep = ":bin|x"`) to depend on that group alone.
