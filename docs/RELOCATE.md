# The `relocate` driver

A `relocate` target gives the files of **one** dep other paths, or leaves some
of them out, without copying a byte. It starts no process, makes no sandbox
and stores nothing in the cache. The dep stays cached as it was, and heph
computes the paths again on each build. A `bash` target that runs `cp` would store
a second copy of every file.

```python
target(
    name = "yq",
    driver = "relocate",
    dep = ":yq_download",
    include = ["**/yq_*"],
    rename = "bin/yq",
)
```

To put several targets under one name, use a [`group`](GROUP.md). To make one
tree out of the files of several, use
[`heph.relocate.files`](#many-deps-hephrelocatefiles).
`example/relocate/BUILD` has runnable examples.

## Paths

Write every path in an option, a source or a destination, **from the
workspace root**, never from a package. A target's outputs are at
`<package>/<out>`: `out = "build/server"` in package `app` is
`app/build/server`. `heph inspect outputs //app:bin` lists the paths a target
emits. On the `relocate` itself, it lists the new paths.

## Options

They apply in this order.

| Option | |
|---|---|
| `dep` | Required: one reference. `\|group` and `[filter]` work, and the other options see only what they select. A `group` counts as one set of files. |
| `include` | Glob patterns (a string or a list) of the files to keep: `*` within a path component, `**` across them, `{a,b}`, `[…]`. |
| `exclude` | Glob patterns of the files to leave out, after `include`. |
| `rename` | A string is the whole new path of the one file that is left (`"bin/yq"`). You cannot combine it with `strip_prefix` or `prefix`. A dict maps exact emitted paths to new ones (`{"app/build/server": "bin/server"}`). The other files follow `strip_prefix` and `prefix`. |
| `strip_prefix` | A leading directory removed from each path (`app/build`). It matches whole components: `a/out` is not a prefix of `a/output/x`. |
| `prefix` | A directory the files are put under, after `strip_prefix` (`lib`). |
| `resources` | What the target reserves while it runs ([RESOURCES.md](RESOURCES.md)). Default `{"cpu": 0}`: nothing. Never hashed. |

`rename = {}`, `include = []` and `exclude = []` are the same as leaving the
option out. There is no `cache` option: the target owns no bytes to cache.

## Many deps: `heph.relocate.files`

```python
etc = heph.relocate.files(
    name = "etc",
    deps = ["//a:conf", "//b/c:conf"],
    strip_prefix = "{package}/out",
    prefix = "etc/{package}",
)
```

It returns the address of the target called `name`, here `//pkg:etc`.
`a/out/a.yml` is then `etc/a/a.yml`, and `b/c/out/c.yml` is `etc/b/c/c.yml`.

The function puts the deps in **sets**, and relocates each set as it would one
`group` of them:

- a list is one set;
- a dict is a set per name;
- if an option uses `{package}`, each of these is split into a set per package.

Inside a set, two deps may reach the same file (`[glob("conf/*"),
file("conf/a")]`). heph refuses two different files on one path. An option
applies to the whole set: an `include` pattern must match a file of each
set, not of each dep.

The arguments are the driver's options, except:

| Argument | |
|---|---|
| `name` | Required. |
| `deps` | Required: a list, or a dict naming the deps as [`group`](GROUP.md#named-deps) takes, so that `:etc\|lib` works. |
| `rename` | With one set only, of any number of deps. For several, call the function once for each. |
| `labels`, `doc` | Those of the target called `name`, and of no other. |

**`{package}`** in `include`, `exclude`, `strip_prefix`, `prefix` and `rename`
is the package of each dep as `deps` names it: `b/c` for `//b/c:conf`, the
package of the BUILD file for `:conf`.

- For the deps of the root package it is empty, and heph removes one `/` with it:
  `etc/{package}/x` is `etc/x`. A `strip_prefix` or `prefix` that is then empty
  is not set for them. With no option left, they are members of `name`
  themselves. A pattern or a `rename` destination that is then empty is an
  error.
- heph refuses `{package}` with a dep in one of the `@heph` packages. A `glob()`
  or a `file()` is a target of `@heph/fs`, which is not where its files are.
  Write the package itself (`strip_prefix = "app/conf"`).
- In a pattern it matches the package literally, `app/[slug]` included. There,
  heph refuses a package with a `\` in its name: no pattern can hold one.
- It is reserved. `{package,x}` is still a choice of two names.

**One file in two sets** (under two dict names, or reached from the deps of two
packages) comes from two targets. So heph refuses a consumer that takes both sets
if the file is on the same path in both. Take one name (`:etc|lib`), or put the
deps that share files in one set.

A list that is one set makes `name` a `relocate`, so `:etc[etc/a.yml]` works
on it. Otherwise `name` is a `group` of a `relocate` per set. The other targets
the function declares are ordinary ones whose names start with
`<name>_relocate_`. The names can change: depend on `:etc`, not on them.

## Errors

An option that applies to nothing is an error. So a typo, or a dep that moved
its files, always shows. The one exemption is an `exclude` pattern that
starts with `**` (`**/*.md`).

heph reports a mistake that the BUILD file alone shows when it parses the target
(`heph query`, `heph validate`). It reports a mistake that depends on the dep's
files when the `relocate` runs, and the error lists the first few of their paths.
Beyond what the options say, heph refuses:

- **Two files on one path**, or one under the path of another (`etc` and
  `etc/x`). One file reached twice, through two members of a `group`, is one
  file.
- **Two paths that differ only by case** or Unicode normalization
  (`README` and `readme`, `Lib/x` and `lib/y`), but only on a Mac. There they are
  one file, and heph refuses them in every target's output. On Linux they are two
  files, and heph accepts them. It makes no difference whether the dep already has
  the pair. `include`, `exclude` or `rename` can separate it.
- **A dep that gives its files no content hash.** The new paths would be in no
  consumer's key.

These hold within one `relocate`. A target that takes two of them gets the rule
for any two deps, whatever their order. heph refuses the target if:

- two targets bring one path, even with the same bytes. Only two targets of
  `@heph/fs` may, such as a `glob()` and a `file()`: they bring the same file of
  the workspace.
- two outputs of one target bring one path, but only one as an executable, or
  as links to different places.
- one dep brings a file or a link at a path (`lib -> real`), and another brings
  something below it (`lib/x`), even if the link leads to a directory.
- on a Mac, two paths differ only by case or Unicode normalization (`Lib/x` and
  `lib/y` too). There, heph also refuses two `tools` whose file names differ only
  in this way, because it links all tools into one folder. Linux accepts them all:
  they are two files.

The error names both deps and both paths. A target may take one dep twice.

The check runs when a target runs. heph still serves a result that is already
cached. So one machine can pass while another fails, until the target runs
there too.

## What does not move

- **Support files** keep their paths. No option applies to them, so neither
  `include` nor `exclude` leaves them out. heph counts them when it checks for two
  files on one path.
- **Symlinks are not rewritten.** A relative link to another of the dep's files is
  broken unless the two move together. A link that pointed inside the workspace can
  point outside it from its new path. That is an error of the target that reads the
  files.
- **What the dep passes on in `transitive`** reaches the consumers of the
  `relocate`, at its own paths. So a relocated tool keeps the tools and the
  environment it needs. heph adds a `transitive` on the `relocate` itself to it.
  Where both set one variable, the `relocate`'s value wins.

A `relocate` of one file is a tool like the target that made it, and its command is
the new file name. heph knows how many files a `relocate` gives only once it has
run. So a `relocate` of several files listed in `tools` fails the consumer then,
not at `heph query`.

## Cache keys

A consumer's key holds the dep's content and, for each file, its path in the
dep and its new path. It does not hold the options. Other options that give the
same paths keep consumers cached, and any path that changes reruns them. Renaming
the dep, or moving it without moving its files, keeps them cached too
([CACHE_KEYS.md](CACHE_KEYS.md)).

The dep's content counts as a whole. When one file of an artifact changes, the
consumers of the others in it rerun, even if `include` left the changed file
out. Select an output group (`dep = ":bin|x"`) to depend on that group alone.

heph needs the dep's files on this machine to compute the paths. So with a remote
cache, a fresh machine downloads the dep even when every consumer is a hit.
