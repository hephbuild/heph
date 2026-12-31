# Codegen: writing outputs back into the tree

A target can ask heph to write its outputs back into the source tree, with
`codegen` on the output:

```python
target(
    name = "gen",
    driver = "bash",
    deps = ["schema.proto"],
    out = "foo.pb.go",
    codegen = "copy",
    run = "protoc ... > $OUT",
)
```

- **`codegen = "in_place"`** rewrites tracked, committed source files, as a
  formatter or a lint fixer does. Those files are sources: globs see them and
  git tracks them. Unless a section names `in_place`, nothing below applies to
  them. `example/fmt` shows both modes.
- **`codegen = "copy"`** writes a *generated* file into the tree. The file is a
  build output that is stored next to the sources. git ignores it and globs
  skip it. A consumer depends on the target that writes it, never on the file.

This document is about `copy`. It explains:

- how heph knows which tree files it wrote;
- how every reader keeps those files out of its inputs;
- what happens to a file when its target changes or no longer exists.

## Checking committed files in CI: `--frozen`

`heph run --frozen` fails when an `in_place` output differs from the file in
the tree. It shows the diff and leaves the file alone. It checks every target
that the run reaches, dependencies too. So you can add `--frozen` to the `heph
run` steps that CI already has. A test whose dependency would rewrite a
committed file then fails.

`copy` outputs are written as in any run, and never compared. git ignores
them, so a fresh checkout has nothing to compare them with. If you commit a
`copy` output, `--frozen` does not check it, and overwrites a stale one. Make
such an output `in_place`, or run `git diff --exit-code` after the run. An
`in_place` output that is a symlink is not checked either.

A target the run does not reach is not checked. To check a whole tree, select
its `in_place` targets:

```bash
heph run --frozen -e 'codegen(in_place) && //app/...' --dangerously-allow-all
```

`codegen(in_place)` selects formatters, lint fixers and snapshot updaters as
well as generators, and `in_place_on_success` targets too. Go's
[`test_gen`](GO_TEST_GEN.md) is one of them, and it runs tests. All of them run,
so the command needs `--dangerously-allow-all`, with or without `--frozen`. For the
generators alone, give them a label and add `&& label(<name>)`. Then the flag is
not needed.

## Two records: the section and the index

**The managed `.gitignore` section says which paths are generated. The codegen
index says which bytes heph wrote there.**

### The managed section

The root `.gitignore` holds a section that heph manages. It has one pattern per
`copy` output, and the line above each pattern names the target that declares
it:

```gitignore
# BEGIN heph-generated (managed by `heph tool codegen gitignore` — do not edit)
# //p:gen
/p/foo.pb.go
# END heph-generated
```

The section is derived from the target definitions, so it is the same on every
machine. Commit it. Only commands write it: `heph tool codegen gitignore`,
`keep` and `discard`. A build never does.

A whole-workspace `heph validate` checks the section:

- It fails when the section is stale. That includes a line whose target no
  longer exists and a BEGIN line with the old marker text.
- A workspace with no codegen target and no section passes.
- It fails only on what the commit decides. Findings local to one checkout
  (anything `codegen status` lists) are warnings that point at
  `codegen status`. An `unresolved` package or target is not among these
  warnings, because the link check already fails on it.

heph matches the lines with git's rules, case-sensitive on every platform. A
directory line such as `/p/gen` covers everything under it, `!x` negates, and
`{a,b}` is literal.

A line that heph did not write still counts. Such a line has no
`# //pkg:target` above it, or has a shape that heph never writes, such as
`*.pb.go`. `codegen status` lists it as a `foreign_line` and `codegen why`
names it. heph reads a malformed section (END without BEGIN, END before BEGIN)
as no section, with a warning.

### The codegen index

Every `copy` write-back records the files it wrote, with their content hash,
in a sqlite database:

- **Where:** `<home>/codegen/index.db`, beside `cache/`, never under it. The
  home defaults to `.heph/` at the workspace root. When the home is outside
  the root (an absolute `home:`), several checkouts can share it. Each checkout
  then has its own file, `<home>/codegen/index-<hash of the root>.db`.
- **One per checkout.** It describes one working tree. It is never shared
  across worktrees or machines.
- **Never pruned.** `heph tool clean`, `heph tool gc` and the walker's cache
  pruning never touch it. A lost cache only costs time, but a lost index
  changes answers.
- **Created on first need.** The first write-back that records something
  creates it, or `heph tool codegen import` does. `--help`, `--version`, a
  query or a fresh CI checkout that builds no `copy` target create nothing.
  Until it exists, heph reads it as empty.
- **An error when broken.** A newer, corrupt, unreadable or locked index is an
  error, never an empty index.

Each row holds the path, the target that wrote it (`addr`), the output it came
from, a state, the content hash and a stat of the file:

| State | Meaning |
| --- | --- |
| `written` | a write-back of this target wrote these bytes |
| `imported` | recorded from an older heph's xattr by `codegen import`; never deleted on its record |
| `dropped` | the target was rebuilt and no longer produces this path; the file was kept |
| pending | a write-back is running (or crashed): the row records the bytes it is about to write |

A write-back records its rows *before* it writes a byte to the tree. A warm run
whose bytes are unchanged writes nothing to the index.

## How heph classifies a tree file

Every reader asks the index for a file's status:

| Status | Reason | When | Read as |
| --- | --- | --- | --- |
| `Generated` | `recorded` | a row matches the bytes on disk, and a section line covers the path, or none ever did, or the workspace has no section | excluded |
| `Generated` | `pending` | a row is pending, whatever the bytes | excluded |
| `Generated` | `unrecorded` | no row, but a section line covers the path (fresh index, lost home, a file the import missed) | excluded |
| `Modified` | `edited` | a row exists, a section line covers the path, and the bytes differ | excluded |
| `Released` | — | a row matches, a section line covered the path once, and none covers it now | source |
| `Source` | — | anything else | source |

So a file stays excluded while git ignores it, and becomes source when git
stops ignoring it. There is one gap: a file that no row records and no section
line covers is source. That happens in two cases:

- The index was lost in a workspace with no section.
- `codegen import` has not run yet in an upgraded checkout.

heph verifies the bytes by stat first (size, mtime, inode, device, mode, with
git's racy-clean rule). When the stat changed, it verifies them by content
hash. On a case-insensitive filesystem, another casing of a recorded path
counts as the same file only when both names lead to the same inode.

An edited generated file stays excluded. The next write-back overwrites it and
says so ("overwrote hand edits to p/foo.pb.go; the previous content is gone").
Until then, `codegen status` and `codegen why` list it as `Modified`.

A glob does not verify the bytes where that cannot change its answer. A
recorded path under a section line is excluded whether or not it was edited,
and a released one is kept either way. So a glob counts an edited file as
`recorded`, and needs no `lstat` per generated file. It verifies only a
recorded path that no line covers and the section never listed, as in a
workspace without a section. There the bytes decide between `Generated` and
`Source`.

## What each reader does

### Globs

The fs `glob()` target and the BUILD-time `heph.fs.glob()` skip `Generated`
and `Modified` files. By default they report nothing. With `-v`, heph lists
each path once per run, however many globs skipped it. It also prints each
glob's own count ("excluded 3 generated files (…)").
`heph tool codegen why <path>` explains one path.

A read of the index needs no target definition, no engine call and no write,
so it is safe inside a BUILD evaluation.

A run that reads a few packages never loads the whole index:

- A glob reads only the rows under its pattern's literal directory. `p/*.go`
  reads `p/`, in every casing.
- An fs `file` target reads only the rows of its file's directory.
- Four things load every row once instead: a root glob, a write-back, a
  `heph tool codegen` command, and a run that has read 16 directories since the
  index last changed.

### fs `file` targets

The Starlark `file("p/foo.pb.go")` builtin checks nothing. It only builds the
address of the fs `file` target. So a `file()` call does not depend on the
local index, and neither does the def hash of a target that names one.
`heph.fs.glob` does depend on it, because it reads the index while the BUILD
file evaluates (see [Globs](#globs) and [Cache keys](#cache-keys)).

The fs `file` target checks when it runs:

- **A recorded or pending generated path, or an edited one, fails:**

  ```
  p/foo.pb.go is generated by //p:gen; depend on //p:gen, not the file
  (heph tool codegen why p/foo.pb.go)
  ```

  The fix is to depend on the generator target. Its outputs reach the
  consumer through the dependency, at the same path.
- **A file whose target no longer produces it, or no longer exists,** fails
  with the commands that settle it instead:

  ```
  p/foo.pb.go was generated by //p:gen, which no longer exists; keep it with
  heph tool codegen keep p/foo.pb.go, or delete it with heph tool codegen
  discard p/foo.pb.go
  ```

  ("which no longer produces it" when the target exists but dropped the output.)
- **An unrecorded path under a section line** resolves to nothing, with a
  warning that names the line:

  ```
  p/foo.pb.go matches section line `.gitignore:42 /p/*.pb.go` (# //p:gen) and is
  excluded; depend on //p:gen, or drop the line with heph tool codegen keep
  ```
- **`Released` or `Source`** resolves to the file.

fs targets are never cached, so a failure is never stored or served from a
cache.

**This failure depends on the checkout's history.** A path that the generator
wrote in *this* checkout fails. A fresh checkout that has not built the
generator has no row, and reads the file as source (or as missing). So a laptop
that built the generator fails where a fresh CI checkout passes.

One request can build both the generator and the fs target. If the fs target
runs before the generator's write-back, it finds no row. If it runs after, it
fails. The next run fails either way. A dependency on the generator is correct
everywhere.

### Cache keys

`heph.fs.glob` reads this checkout's codegen index and the root `.gitignore`
section. What it returns, and every def hash built from that, can therefore
differ between two checkouts of one commit. The index never reaches a cache key
directly, only through the paths that a glob returns.

For one commit with the same files on disk, cache keys agree across machines
when both of these hold:

- `heph tool codegen status --check` passes on both machines.
- No git-tracked file is under a section line or a `copy` output.

Otherwise a key can differ across machines. That costs a cache miss, never a
wrong hit.

### `introspect:outputs` lists no `copy` outputs

`//@heph/introspect:outputs` expands to one fs input per declared output path,
except `copy` paths. Those are generated, not source, so a target never reads
or hashes its own previous output. A `copy` target that lists it gets nothing
from its `copy` outputs, whether or not a file exists at the path.

### In-place targets

The write-back of an `in_place` target skips a generated path that another
target recorded. If the *same* target recorded the path, because it changed
from `copy` to `in_place`, heph refuses it. The error names
`heph tool codegen keep`: keep the file first, then build. `--frozen` skips and
refuses the same paths, and never writes an `in_place` file.

**A built file is refused.** An `in_place` target updates the files it reads
from the tree. If one of its outputs also collects a file that another target
built, at the path where the dep brought it, the run fails and writes nothing,
even when the tool itself failed. In the tree, that file would be a source, and
later runs would find it twice: there, and from the target that builds it. The
error names the file and that target. Then do one of these:

- If the file belongs in the tree, set `codegen = "copy"` on the output that
  builds it. A file that its builder declares as a `copy` output is never
  refused: it is left to that target.
- If the target does not need the file, take the builder out of its deps.
- Narrow the `in_place` output so that it does not match the file.

Each path or pattern in `out` is judged on its own. It counts as read from the
tree when one of these holds:

- One of the target's inputs, `runtime_deps` included, is exactly that path or
  pattern, even if no file matches it yet. Listing
  `//@heph/introspect:outputs` does this for every `in_place` output.
- It matches a source file that a `glob()` or `file()` input gives the target,
  however that input is written, also through a `group` or a `relocate`.

A file that a `relocate` gives the path it has in the tree is still that source
file, and is written back. One that it gives another path counts as built: in
the tree, it would be a second copy.

An `in_place` output that the target does not read may copy a built file into
the tree.

The check belongs to the run. A cached result is written back unchecked, even
one cached before the target became `in_place`, or by an older heph.

### Go

- The `format` target reads its package's sources through an fs glob target
  (`<pkg>/*.go`, with the package path escaped for the glob syntax). It
  declares the same glob as its `in_place` output. So heph never formats
  generated `.go` files or writes them back.
- A package whose only `.go` files are generated also has a `format` target,
  and `heph query` lists it. The target stages nothing and does nothing.
- A Go package whose directory path contains a `\` cannot get a `format`
  target that runs, because the glob syntax cannot express a literal `\`. Go
  refuses `\` in import paths anyway.
- A Go compile that names a generated file directly fails with the fs `file`
  error above. Reach the file through its generator target.

## Lifecycle

| Event | Index | File | Globs | You |
| --- | --- | --- | --- | --- |
| `copy` target first built | recorded | written | excluded | run `codegen gitignore` (the write-back warns until you do) |
| rebuilt, same bytes | no write | untouched | excluded | nothing |
| output added | new rows | written | excluded | `codegen gitignore` |
| a glob or dir output produces fewer files | the file heph wrote is deleted (its hash still matches) | deleted, and the directories that left empty | gone | nothing |
| output removed or renamed, target rebuilt | old rows `dropped` | kept | excluded | `codegen status`, then keep or discard |
| output or target removed, not rebuilt | unchanged | kept | excluded | the same; `validate` fails on the stale section |
| target renamed, same path | the next write-back takes the rows | rewritten | excluded | `codegen gitignore` |
| `copy` → `in_place` | the in-place write-back refuses the path | kept | excluded | `codegen keep`, then build |
| a BUILD file breaks | untouched | kept | excluded | fix it; `status` reports the package `unresolved` |
| you edit a generated file | bytes differ | edited | `Modified`: excluded | nothing, or remove the output and `keep` |
| you delete a generated file | dangling row | gone | — | nothing |
| branch switch where the path is tracked source | row kept, no section line | git's file | `Source` | nothing |
| `git clean -fdX` | dangling rows | gone | — | nothing |
| crash during a write-back | pending rows | old, new or partial | excluded | the next build settles it; `status` lists it until then |
| index lost | empty | kept | `unrecorded` under a section line, `Source` without one | `codegen import` |
| tracked file inside a new `copy` output | row over a tracked file | overwritten | excluded; git shows it modified | `git rm --cached` |

heph deletes a file only when it wrote those exact bytes. All of these must
hold:

- The row is `written`.
- A fresh, uncached hash equals the record.
- The deletion comes from `codegen discard`, or from a write-back of the same
  target whose current outputs still cover the path.

heph never deletes the file of an `imported` row on its record. Only
`discard --force` does.

A write-back that deletes files also removes the directories that those
deletions left empty, as `rsync --delete` would. So a package dropped from a
`node_modules/` output is removed completely. These directories stay:

- **The output's root**, even when it is empty. Only a directory strictly below
  it is removed. The root is the directory of a dir output, or the literal
  prefix of a glob (`p/gen` for `p/gen/**/*.txt`).
- **A directory that holds anything else**, such as a file heph never wrote or
  a file that was kept. Every directory above it stays too.
- **A directory that nothing was deleted from**, such as a tool's empty cache.

### "This file should now be checked in"

1. Remove the output, or the target. Nothing changes yet: the file stays
   excluded and git still ignores it.
2. `heph tool codegen status` lists it:

   ```
   p/foo.pb.go  no longer generated (was //p:gen)  keep: …  discard: …
   ```

   `codegen why`, the fs `file` error and `validate`'s warning all point here.
3. `heph tool codegen keep p/foo.pb.go` drops the row and the section line and
   prints `git add p/foo.pb.go .gitignore`. To delete the file instead, run
   `heph tool codegen discard p/foo.pb.go`.

If you do nothing, the file stays excluded. A consumer that needs it fails at
run with the fs `file` error, and a whole-workspace `validate` fails on the
stale section. A `codegen gitignore` run releases every such file at once and
lists them ("released p/foo.pb.go (was //p:gen): now untracked; keep or
discard it").

## Commands

Every command is under `heph tool codegen` and takes `--json`, `--fields` and
`--jq` (see [JSON](#json) below, and `docs/JSON_OUTPUT.md`).

A path argument may be relative to the current directory, relative to the
workspace root (`//p/foo.go`), or absolute. A path outside the workspace is
refused. A bare `p/foo.go` typed in a subdirectory may name nothing there. If
`//p/foo.go` exists, the result is `unknown` with "did you mean //p/foo.go?".

**Exit codes**, as for every heph command:

| Code | Meaning |
| --- | --- |
| 0 | OK |
| 1 | findings (`--check`), a refused or unknown path, or an error |
| 2 | a usage error (unknown flag, missing argument), before the command runs |
| 130 | cancelled (Ctrl-C, SIGTERM, SIGHUP), as every heph command |

Findings and an error both exit 1. The output tells them apart. Findings print
their report (or `--json` record) on stdout. An error prints nothing on stdout
and its message on stderr.

### `heph tool codegen gitignore [--check] [MATCHER]`

Rewrites the managed section from the target definitions, and nothing else. It
prints one `+` / `-` line per pattern with its target, then each recorded file
that the run releases. With a matcher, only the lines of targets under it
change.

`--check` writes nothing and exits 1 when the section is stale. CI and
`validate` use it. A section with the old marker text is stale with its own
message: "section marker predates heph vX; run heph tool codegen gitignore
once and commit".

```json
{"stale": true, "reasons": ["lines"], "written": true,
 "lines": [{"op": "add", "pattern": "/p/foo.pb.go", "addr": "//p:gen"}],
 "released": [{"path": "p/old.pb.go", "addr": "//p:gen"}]}
```

`reasons` is a sorted subset of `old_marker`, `lines` and `malformed`. It is
empty when the section is current. `--check` always reports `"written": false`.

### `heph tool codegen status [--check]`

Lists what needs a decision, one line per file, sorted by path. Each line ends
with the command that settles it:

| Kind | Meaning |
| --- | --- |
| `no_longer_generated` | a dropped or released row |
| `target_missing` | the row's target no longer exists |
| `modified` | the bytes were edited |
| `interrupted` | a pending row: a write-back was interrupted; rebuild the target |
| `not_in_section` | a recorded file no section line covers: run `codegen gitignore` |
| `foreign_line` | a section line heph did not write |
| `unresolved` | a package whose BUILD file fails to evaluate (named once, with its error) |
| `section_stale` | the section differs from the definitions |

A broken BUILD file never fails `status`. `--check` exits 1 when anything is
listed.

```
{"items": [{"path", "kind", "addr", "output", "fix"}, ...], "hint"}
```

An `unresolved` item has `package` and `error` instead of `path`, so check
`kind` first. `hint` is present only when the index is empty but section lines
match files on disk.

### `heph tool codegen keep <path>...`

Makes files source from now on. The command:

- removes the row, and the old heph xattr from the file;
- drops the section lines that covered the paths, exactly those that a full
  `codegen gitignore` would drop;
- lists any other file that those lines covered;
- prints `git add <path> .gitignore`.

It accepts an unrecorded path under a section line. It refuses a path that a
current target still declares as a `copy` output. The error names the output and
its BUILD file.

### `heph tool codegen discard <path>... | --all [--force] [--dry-run]`

Deletes files that are no longer generated, and drops their rows and lines as
`keep` does. It deletes a file only after a fresh hash equals the record.

- An edited or imported file needs `--force`.
- A path that a current target still declares is refused. Rebuild instead.
- A file that heph never wrote is refused.
- `--all` covers every file that `status` lists, and drops dangling rows.
- `--dry-run` prints what it would do and changes nothing.

`keep` and `discard` print one result per path, and exit 1 when any path is
refused or unknown:

```
{"results": [{"path", "result", "reason"}, ...],
 "lines": [{"op": "remove", "pattern", "addr"}, ...], "released": ["p/other.pb.go", ...]}
```

`result` is one of `kept`, `discarded`, `would_discard`, `refused`, `unknown`.
`lines` are the section lines that were dropped. `released` are the other
recorded files that those lines covered.

### `heph tool codegen why <path>...`

Explains any path, sources included. It prints:

- the status and its reason;
- the row: target, output, state, when it was written, pending or not;
- how the bytes were verified: stat, hash, or another casing by inode;
- the section line that matched, with its line number and whether heph wrote
  it, or "no section line matches".

It exits 1 when a path is unknown.

```
{"results": [{"path", "result", "reason", "status", "status_reason",
              "row": {"path", "addr", "output", "state", "written_at", "pending", "verified"},
              "section_line": {"line", "pattern", "heph_wrote", "negated"}}, ...],
 "hint": "..."}
```

`results` has one entry per path, in argument order. A repeated path has one
entry.

- `result` is `explained`, `unknown` or `refused` (outside the workspace).
- `status` is `generated`, `modified`, `released` or `source`.
- `status_reason` is `recorded`, `pending`, `unrecorded` or `edited`, or null.
- `row` is null when there is none. `row.state` is `written`, `imported` or
  `dropped`. `row.verified` is `stat`, `hash`, `pending`, `missing` or
  `another_casing`.
- `section_line` is null when there is none. `section_line.negated` is true for
  a `!` line that re-includes the path.
- `hint` (also on `status`) is present only when the index is empty but section
  lines match files on disk.

### `heph tool codegen import`

Records the files that an older heph marked with the `user.heph.codegen` xattr,
as `imported` rows (see [Upgrading](#upgrading-from-the-xattr)). It is
idempotent, and exits 0 when it recorded nothing new.

```
recorded 412 generated files from the previous heph's xattrs; 3 skipped, 0 unchanged
```

```json
{"recorded": 412, "skipped": 3, "unchanged": 0}
```

A file whose xattr value is empty or not a target address is `skipped` with a
warning. A section line still covers it as `unrecorded`. v1.1.0 removes this
command.

### `heph tool gen-gitignore` (removed)

Always fails with exit 1, whatever its arguments. It prints nothing on stdout,
and on stderr: "heph tool gen-gitignore was removed; use heph tool codegen
gitignore (and --check for the up-to-date test)". It has no JSON form, and an
old `--json` changes nothing.

### JSON

Each command's `--json` is the one object shown under it. The keys are in the
order shown, the arrays are sorted, and `kind` or `result` is an enum. The
output follows heph's rules for every command (`docs/JSON_OUTPUT.md`):

- It is pretty on a terminal, and one line when piped.
- `--fields` picks keys (`--fields help` lists them), and `--jq` filters the
  object.
- A shipped key is never renamed or removed, and never changes type. A change
  that would do so adds a new key instead.
- Consumers must ignore keys they do not know. New values are added too, so
  consumers must accept a `kind`, `result`, `reason`, `status`, `status_reason`
  or `state` value they do not know, and must not interpret it.

The exit code is the same with or without `--json`:

- Findings (`--check`) and refused or unknown paths print the object and
  exit 1.
- A failure also exits 1, but prints nothing on stdout and the message on
  stderr. So under `--json`, exit 1 with a record on stdout means findings, and
  exit 1 with an empty stdout means a failure.
- A usage error comes from clap (exit 2), before any command runs. It prints
  nothing on stdout either.
- A `--jq` filter that fails while it runs also exits 1. Results that it
  printed before it failed stay on stdout, and stderr names the filter
  (`--jq: …`).

## Upgrading from the xattr

Earlier versions marked each written-back file with a `user.heph.codegen`
xattr. `cp`, editors that save through a rename, and filesystems without xattrs
lose that mark, and nothing could list the marked files. This version reads
only the index.

**After upgrading, run `heph tool codegen import` once in each checkout.** It
walks the tree once (about half a second on a 31,000-file workspace) and
records every marked file. Nothing runs it for you. Until it runs, a file that
the old heph wrote reads as `Generated` (`unrecorded`) where a section line
covers it, and as source where none does. `codegen status` and `codegen why`
print a hint when the index is empty but section lines match files on disk.

Until v1.1.0, write-backs still *set* the xattr, although no lookup reads it.
So after a rollback, the previous version still excludes what this one wrote.
If the previous version wrote new files before you upgrade again, run
`heph tool codegen import` again. Running two versions against one checkout is
unsupported.

## Release notes

- **`heph run --frozen` no longer checks `copy` outputs.** It writes them as
  any run does, and compares the `in_place` ones only. A CI step that relied on
  it to catch a stale *committed* `copy` file now exits 0 and overwrites that
  file. Make such an output `in_place`, or run `git diff --exit-code` after the
  run. The reason in "fixes not written" changed with it, to "--frozen checks
  in_place files, it never writes them".
- **`heph tool gen-gitignore` is removed**, with no alias. Use
  `heph tool codegen gitignore`, and `heph tool codegen gitignore --check` for
  the up-to-date test. The old name exits 1 with a message that names the new
  one. Scripts and CI steps that run it fail until you update them.
- **New BEGIN marker text.** The BEGIN line of the managed section names
  `heph tool codegen gitignore`. `validate` and `--check` report a section with
  the old text as stale (`old_marker`). Run `heph tool codegen gitignore` once
  and commit. A previous version that runs `gen-gitignore` writes the old text
  back.
- **`validate`'s stale-section message changed** to "… is out of date; run
  heph tool codegen gitignore". Anything that matches the old text must match
  the new.
- **`validate` fails on two more kinds of section**: one with the old marker
  text (`old_marker`), and a malformed one (`malformed`). A malformed section
  has a BEGIN or END marker without its pair, or out of order.
- **After upgrading, run `heph tool codegen import` once in each checkout.**
  It records the files that the previous version marked with the xattr. Until
  it runs, such a file is excluded only where a section line covers it.
- **An fs `file` input of a generated path fails at run.** A target that
  reads a recorded generated file through `file(...)` (or an fs `file` addr)
  fails, and the error names the generator. To migrate, depend on the generator
  target, not the file. Whether it fails depends on the checkout's history. A
  laptop that built the generator fails, while a fresh CI checkout that has not
  built it passes.
- **A Go compile that names a generated file directly fails** with the same
  error. Earlier versions compiled without the file and reported nothing. Reach
  the file through its generator target.
- **New `format` targets in `heph query`** for Go packages whose only `.go`
  files are generated. They do nothing.
- **One cache miss for some Go `format` targets.** A package whose source set
  is unchanged keeps its cache entry. A package that held generated `.go` files
  misses once.
- **A Go package whose directory path contains `\`** can no longer get a
  `format` target that runs. The glob syntax cannot express a literal `\`, and
  Go refuses `\` in import paths.
- **`introspect:outputs` no longer lists `copy` outputs.** A target that read
  a file at its own `copy` output path no longer sees it.
- **Rollback and mixed versions are unsupported.** Until v1.1.0 the xattr is
  still set, so a rollback keeps excluding generated files. After a rollback,
  run `heph tool codegen import` again.
- **v1.1.0** removes the xattr, `heph tool codegen import` and its hint.
