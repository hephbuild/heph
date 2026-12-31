# Archives

The builtin `archive` plugin has two drivers:

- **`archive.extract`** unpacks the one archive file that a `src` target
  produced into a directory.
- **`archive.create`** packs the outputs of `deps` into one archive file.

Both run in-process, without the host's `tar`, `unzip` or `zip`. The code is
the same on every supported platform.

The formats are `tar`, `tar.gz` (`.tgz`), `tar.zst` (`.tzst`) and `zip`.
`archive.extract` also reads two formats that `archive.create` does not write:

- `tar.xz` (`.txz`);
- `gz`, one gzipped file that is not a tar (`tool-linux.gz`). See
  [A bare `gz`](#a-bare-gz).

The drivers are in `crates/plugin-archive`. The unpacker and the writer are in
`crates/archive`. Two other features use them:

- `heph.gh.release_asset(..., extract = True)` declares an `archive.extract`
  ([GH_RELEASES.md](GH_RELEASES.md)).
- The `tar` coreutil uses the same writer as `archive.create`
  ([COREUTILS.md](COREUTILS.md)).

`archive` is a **reserved plugin name**, because the plugin is compiled into
heph. A `plugins:` entry or cdylib named `archive` fails at startup. A plugin
that declares `archive.*` targets, such as the `gh` plugin, needs a heph that
ships this builtin. An older heph fails with "unknown driver".

```python
# //tool/BUILD: :bin and :docs declare outputs under out/
# (out/bin/tool, out/share/doc/README), so they stage at tool/out/…
target(
    name = "dist",
    driver = "archive.create",
    deps = ["//tool:bin", "//tool:docs"],
    strip_prefix = "tool/out",     # tool/out/bin/tool → bin/tool
    prefix = "tool-1.0",           #                   → tool-1.0/bin/tool
    out = "tool-1.0.tar.gz",       # format inferred from the suffix
)

target(
    name = "unpacked",
    driver = "archive.extract",
    src = ":dist",                 # format inferred: tool-1.0.tar.gz
    strip_components = 1,          # tool-1.0/bin/tool → bin/tool
)
```

In this example, `extract`'s `strip_components` undoes `create`'s
`strip_prefix` and `prefix`. The unpacked file is `unpacked/bin/tool`.

A tool is one file, so the unpacked directory is a tool only when it holds
exactly one file. To put one binary from a larger archive on a target's
`PATH`, extract only that binary with `include` (still in `//tool/BUILD`):

```python
target(
    name = "tool",
    driver = "archive.extract",
    src = ":dist",
    strip_components = 1,
    include = "bin/tool",          # the path after strip_components
    executable = True,             # in case the archive recorded no mode
)

target(name = "use", driver = "bash", run = ["tool --version"],
       tools = [":tool"])
```

Some binaries read files shipped beside them, as `protoc` reads its
`include/`. Name those files in `support_files`. The target extracts these
**support files** with the binary, and heph stages them beside it wherever the
extract is a tool or a dep. They are not the target's output, so the binary is
still the one file on `PATH`:

```python
target(
    name = "protoc",
    driver = "archive.extract",
    src = ":protoc_zip",
    include = "bin/protoc",        # the output: one file, a tool
    support_files = "include/**",  # extracted too, staged, not on PATH
    executable = ["bin/protoc"],
)

target(name = "gen", driver = "bash", tools = [":protoc"], deps = ["//api:protos"],
       run = ['protoc -I "$HEPH_TOOLS_DIR/p/protoc/include" -I . --cpp_out=out api/x.proto'],
       out = "out/")
```

A target that uses the extract as a tool finds the support files in the tool
tree. They are at `$HEPH_TOOLS_DIR/<package>/<out>/…` or `$TOOL_ROOT/<out>/…`.
In this example the package is `p` and `out` is the target name. With
`out = "sdk"` the headers are at `$HEPH_TOOLS_DIR/p/sdk/include`. heph sets
both variables for every `exec` and `bash` target with tools. The exec driver's
`tools` option documents the layout.

Pass the directory explicitly, as `-I` does above. In the sandbox, the binary
on `PATH` is a link. A tool that looks for files relative to that link does not
find them.

A plain dependent (`deps`) gets the output in `$SRC` and the support files on
disk beside it. In this example they are at `$(dirname "$SRC")/../include/…`.

With `support_files`, the extract declares the patterns of `include` as its
output and those of `support_files` as its support files. Both are below `out`.
heph collects them as it collects exec's `out` and `support_files`. These rules
apply:

- `support_files` **needs `include`**, which is then the output.
- `support_files` **adds to** what is extracted. With
  `include = "bin/protoc"`, `include/**` is extracted because `support_files`
  names it.
- Every extracted file is either output or a support file. A file that **both**
  lists match fails the run, and the error names it.
- Both lists are limited to `*`, `?`, `**` and `[…]`. They refuse `{a,b}`,
  `<…>`, `(?…)` and `\` escapes, because the collector would read them
  differently from the unpacker. List each alternative as its own pattern.
- A symlink in the output must not point at a support file, and a symlink in
  the support files must not point at the output. Such a link fails the run,
  and the error names it. The reason is that each artifact keeps its links
  inside itself.
- Collecting a pattern does not descend through a symlinked directory. A `**`
  over a tree that holds one fails, as an exec output glob does.

There is one known limit, tracked in the engine: **a dependent's key does not
see a swap between output and support files.** A dependent's key holds the bytes
of each artifact it gets, but not which one is the output. If you exchange
`include` and `support_files` over the same tree, the extract runs again but
the dependent's key stays the same. The dependent can then serve its old
result. Clean the dependent after such a swap. Swapping exec's `out` and
`support_files` has the same limit.

To pick one file out of a dep that is not an extract, use a
[`relocate`](RELOCATE.md):

```python
target(name = "tool", driver = "relocate", dep = ":unpacked",
       include = ["tool/unpacked/bin/tool"])
```

The `include` of a `relocate` matches the dep's paths from the workspace root,
`<package>/<out>/…`. In this example the package is `tool` and the directory is
`unpacked`. `heph inspect outputs //tool:unpacked` lists the paths. A
`[filter]` on the tool reference does the same job without another target:
`tools = ["//tool:unpacked[tool/unpacked/bin/tool]"]`.

The output of a tool can be a glob or a directory, as that of a `relocate` or an
`archive.extract` is. heph checks that such a tool holds one file when the
consumer runs, not at `heph query` or `heph validate`. A tool that holds two
files fails the consumer. The error names the tool and the files it found.

## `archive.extract`

| Option | Default | |
|---|---|---|
| `src` | required | The target whose **single** output file is the archive. A target with several files is refused, and the error gives the count. Otherwise the choice of file would depend on walk order. |
| `format` | inferred | `tar`, `tar.gz`, `tar.xz`, `tar.zst`, `zip` or `gz`. When set, it overrides the inference and is hashed. When omitted, heph takes the longest suffix of the archive's file name that matches: `x.tar.gz` is a `tar.gz`, `x.gz` a `gz`. If no suffix matches, heph looks at the leading bytes: gzip `1f 8b`, xz `fd 37 7a 58 5a 00`, zstd `28 b5 2f fd`, zip `PK\3\4` or `PK\5\6`, tar `ustar` at offset 257. By its bytes, a gzip stream is a `tar.gz`. If neither matches, an error asks for `format`. When `format` is omitted, the key holds the version of the inference rules (`INFERENCE_VERSION` in `crates/plugin-archive/src/extract.rs`). A change to those rules therefore re-keys only the targets that infer. |
| `strip_components` | `0` | The number of leading path components to drop from every entry, as `tar --strip-components`. Refused with a `gz`: at parse when `format = "gz"` is set, at run when it is inferred. |
| `include` | every entry | Glob patterns, a string or a list. The syntax is that of `relocate`'s `include`: `*` within a path component, `**` across them, `{a,b}`, `[…]`. A pattern is matched against each entry's path below `out` after `strip_components` (`bin/tool`). Only the files and links that match a pattern are extracted. See [Unpacking rules](#unpacking-rules) and [Patterns](#patterns). An empty or invalid pattern, or one that holds a NUL, is refused at parse. So is a pattern that no entry path can match: a leading `/` or `./`, a trailing `/`, a `.`, `..` or empty component. Hashed when set, sorted and deduped, with `GLOB_VERSION`. |
| `support_files` | none | Glob patterns, a string or a list, with the syntax and refusals of `include`. They name the extracted files and links that are the target's **support files**, not its output. heph stages these beside the output for a dependent or a tool user, at the same path below `out`. They are never on `PATH`, in `$TOOL`/`$SRC` or in a list file. An entry that matches a pattern is extracted whether or not `include` matches it, and each pattern must match an entry. Needs `include`, whose files are then the output. A file that both lists match fails the run. Both lists are then limited to `*`, `?`, `**` and `[…]`, and collected as output and support-file globs. A symlink in the output that points at a support file, or the reverse, fails the run, because each artifact keeps its links inside itself. Refused with a `gz`, because its one file would be the support file. Hashed when set, sorted and deduped, with `GLOB_VERSION`. |
| `executable` | `False` | With `True`, every extracted regular file is `0o755`. A `gz` needs this because gzip records no mode, and a zip built on Windows because it has no Unix mode. With glob patterns (a string or a list, with the syntax and refusals of `include`), only the files that match one are `0o755`. Works for every format. Hashed when set. `[]` is `False`. |
| `out` | the target name | The **directory** that the archive unpacks into, relative to the package. |
| `max_bytes` | 4 GiB | The most bytes that the archive's entries may decode to, whether they are written or only read past. In a tar, the entries that `include` or `strip_components` leave out count, because heph decodes them to reach the next one. A zip entry left out is never read and does not count. |
| `max_entries` | 1,000,000 | The most entries the archive may hold. |
| `cache` | `True` | See [Cache keys](#cache-keys). |
| `resources` | `{"cpu": 1}` | Never hashed ([RESOURCES.md](RESOURCES.md)). |

### Unpacking rules

The archive is **untrusted input**. Each rule below is a security property
with a unit test in `crates/archive`:

- An absolute path or a `..` component is refused. An entry written through a
  symlink that the archive created is refused too.
- A symlink must stay inside the output:
  - An absolute target is refused.
  - Every link is resolved through the extracted tree, following the links it
    meets. It is refused if it climbs above that tree.
  - One resolution goes through at most 32 links, the link itself included, as
    in every artifact. A longer chain or a loop is refused.
- A hard link becomes a copy of an entry already extracted.
- Device and fifo entries are refused. Paths must be UTF-8.
- Modes are normalized. A file is `0o755` when any execute bit is set, else
  `0o644`. A directory is `0o755`. Owners and mtimes are not applied.
- A path that appears twice is an error, except a directory listed again. A
  zip whose central directory names a path twice is refused as a whole.
- The output and the decoding are bounded. heph counts while it unpacks:
  - At most `max_bytes` are decoded for the archive's entries, whether they are
    written or only read past.
  - At most `max_entries` entries are accepted.
  - A tar entry can be left out by `include`, or removed whole by
    `strip_components`. heph still decodes it to reach the next one, so its
    bytes count like those of a written entry. An excluded entry of terabytes
    of zeros therefore fails instead of decoding forever.
  - A zip entry left out is never read, and its bytes are not counted.
  - The bounds are not hashed. Exceeding one fails the run, and a failure is
    never cached.
- `strip_components` counts a leading `.`, as GNU tar and bsdtar do.
  `./tool-1.0/bin/tool` with 1 is `tool-1.0/bin/tool`.
  - The target of a hard link is stripped too. The target of a symlink is not.
  - An entry with no more components than `strip_components` is skipped.
  - An archive from which nothing remains is an error that lists its first
    five entries.
- A pattern is matched against an entry's path after two steps, in this order:
  1. `strip_components` is applied, and it counts a `.`.
  2. Every `.` and empty component is dropped.

  So `./tool-1.0/bin/tool` with `strip_components = 1` is matched as
  `tool-1.0/bin/tool`, because the first step removed the `.`. Without
  `strip_components`, `./bin/tool` and `bin/./tool` are both matched as
  `bin/tool`.
- With `include` set, only the files, symlinks and hard links whose path
  matches a pattern are extracted. Directory entries are skipped, and heph
  creates the parent directories that an extracted entry needs.
- An entry that `include` leaves out is not written. heph still checks its path,
  but not the target of a link, nor whether the path is a duplicate. The entry
  counts towards `max_entries`, and in a tar towards `max_bytes`.
- Each `include` pattern must match a file or link in the archive. Each
  `executable` pattern must match an extracted regular file. A pattern that
  matches nothing fails the run, and the error names it. This catches typos. A
  pattern that matches only a directory matches nothing.
- A hard link whose target `include` leaves out is an error. The link is a
  copy of its target, which was never extracted.
- With `include` set, every extracted symlink must resolve to a path in the
  output. The run fails if `include` left out the link's target, or a link on
  the way to it (`` symlink "bin/tool": points at "../libexec/tool", which
  `include` left out …; include it too ``).
- With `include` set, a link that already dangles in the archive is refused
  too, because the patterns probably missed its target. Without `include`, a
  dangling link is extracted as it is.
- `executable` only ever adds the execute bit. A file that the archive marks
  `0o755` stays `0o755` whatever `executable` says.
  - `True` adds the bit to every regular file, hard-link copies included.
  - With patterns, a hard-link copy takes the mode that its target was written
    with, including a bit that a pattern added. The copy also gets the bit when
    its own path matches.
  - Symlinks are not changed.

- The decoder of an xz stream may use at most 256 MiB. The decoder adds about
  100 KiB to the dictionary, so a dictionary of 256 MiB or more is refused
  before it is allocated. The 64 MiB of `xz -9` is accepted. The header names
  the size, up to 4 GiB, so without this cap an archive could exhaust memory.
  Like the bounds above, the cap is not hashed.
- The format decides which integrity check is verified:
  - A `tar.xz` is read to the end of the stream, past tar's end marker. This
    verifies every block's check (CRC32, CRC64 or SHA-256), the index and the
    footer. Concatenated streams are read, as `xz -d` reads them. What the
    stream decodes to after the end marker counts against `max_bytes`. That is
    at least 512 bytes of zeros, and up to 10 KiB with GNU tar's record
    padding.
  - A bare `gz` is read to its end, so each member's CRC32 and length are
    verified.
  - A `tar.gz` or `tar.zst` is read only to tar's end marker. The gzip trailer
    or zstd checksum of the last member or frame is not verified, and bytes
    after the marker are not read. Pin the archive's own bytes with `sha256`
    where it is fetched.
  - A `zip` entry's CRC32 is verified as the entry is read.

### Patterns

wax, the glob library behind `relocate`'s `include`, matches `include` and an
`executable` list. It matches them against an entry's path as the rules above
give it (`bin/tool`):

- Patterns are **case-sensitive**: `bin/*` does not match `Bin/tool`, but
  `(?i)bin/*` does.
- `*` stays within a component and **matches dotfiles**: `*` matches
  `.hidden`, and `bin/*` matches `bin/.hidden`.
- `**/x` also matches a top-level `x`. `bin/**` matches everything below `bin`,
  and a file named `bin` itself.
- A class is negated with `!`, not `^`: `[!x]` is any character but `x`,
  while `[^x]` is the class holding `^` and `x`.
- Names are compared **byte for byte**, with no Unicode normalization. A zip
  made on macOS may store `é` decomposed (NFD: `e` + U+0301). A pattern typed
  as the precomposed `é` (NFC) does not match it. Write the pattern in NFD, or
  use a `*` there.
- A pattern that no entry path can match is refused at parse, and the error
  gives the fix. Such a pattern has one of these:
  - a leading `/` or `./`;
  - a trailing `/` (for `"bin/"`, write `"bin/**"` to take a directory's
    files);
  - a `.`, `..` or empty (`bin//tool`) component.

The key holds the text of the patterns, not what they match. So each pattern
section of the key also holds `GLOB_VERSION`
(`crates/plugin-archive/src/extract.rs`). A wax upgrade or a matcher change
that changes what a pattern matches must bump it. The test
`matching_is_pinned` in `crates/archive` pins the answers above, and names
`GLOB_VERSION` when one changes. A target without patterns hashes no
`GLOB_VERSION`, and keeps its key across such a bump.

### A bare `gz`

A `gz` is one gzip-compressed file, not a tar. Some projects ship a binary
that way (`rust-analyzer-x86_64-unknown-linux-gnu.gz`).

- **Name.** It unpacks to one file in `out`. The name is that of the archive
  file with a trailing `.gz` removed, as `gzip -d` names it: `a.gz.gz` is
  `a.gz`. A name that has no `.gz`, or is only `.gz`, is kept whole. A name
  that leaves `.` or `..` (`..gz`) is refused.
- **Recorded name.** The gzip header may record a name. heph ignores it,
  because the author of the archive chooses it.
- **Mode.** gzip records no mode, so the file is `0o644` unless `executable`
  makes it `0o755`.
- **Rules.** The rules above, `include` included, apply to the file as they
  apply to the one file entry of a tar. So the output is bounded.
  `strip_components` with a `gz` would leave nothing, so it is refused.
- **Contents.** Concatenated gzip members are one file. An empty file gzipped
  is one empty file.

heph is stricter than `gzip -d` about what follows the last member. Trailing
garbage or trailing zeros are an error, but `gzip -d` warns about them or
ignores them.

With `format` omitted, a `.gz` name is a bare `gz` unless the stream inflates
to a tar. Then it is a `tar.gz`. heph recognizes a tar by its `ustar` magic at
offset 257 of the first 262 inflated bytes. `heph.gh.release_asset` infers from
the asset's name alone, so a `.gz` asset that is a tarball needs
`format = "tar.gz"`.

A change to the naming rule or the mode rule of a `gz` changes the trees
extracted from the same archive. Such a change must bump
`EXTRACT_FORMAT_VERSION` (`crates/plugin-archive/src/extract.rs`).

Names that differ only by case or Unicode normalization (`README` and
`readme`, `Lib/x` and `lib/y`) are two files on Linux, but one file on a Mac:

- On Linux, `archive.extract` extracts two such entries.
- On a Mac, it refuses them, and the error names both. Only what is extracted
  counts, so `include` can leave one of them out.
- A Mac also refuses the result when Linux made it and a remote cache serves
  it.
- A Mac also refuses an output directory whose name differs only in this way
  from the name of the archive.

## `archive.create`

| Option | Default | |
|---|---|---|
| `deps` | required | The targets whose outputs are packed, at least one. `\|group` and `[filters]` pick which of a target's files. |
| `format` | from `out` | `tar`, `tar.gz`, `tar.zst` or `zip`. Inferred from `out`'s suffix when omitted, so one of the two must name it. A `format` that contradicts `out`'s suffix (`zip` with `x.tar.gz`) is refused. `tar.xz` and `gz` can only be read. They are refused as `format`, and when `out` implies them and `format` is omitted. With `format` set, an `out` whose suffix names only a read-only format (`x.gz`, `x.txz`) counts as naming none, and takes `format`. |
| `out` | `<name>.<format>` | The archive, a **file** relative to the package. If a dep staged a file at the same path, that is an error: `out` never overwrites it. |
| `strip_prefix` | none | The leading directory to remove from every entry, written workspace-relative (`pkg/out`). |
| `prefix` | none | The leading directory to add to every entry, after `strip_prefix`. |
| `cache` | `True` | See [Cache keys](#cache-keys). |
| `resources` | `{"cpu": 1}` | Never hashed. |

### Where a file lands

An entry's name starts as the **workspace-relative path its file was staged
at**. That is the path its producer declared, such as `tool/out/bin/tool`. heph
removes `strip_prefix` from it, then adds `prefix` in front:

| Staged at | `strip_prefix` | `prefix` | Entry |
|---|---|---|---|
| `tool/out/bin/tool` | | | `tool/out/bin/tool` |
| `tool/out/bin/tool` | `tool/out` | | `bin/tool` |
| `tool/out/bin/tool` | `tool/out` | `tool-1.0` | `tool-1.0/bin/tool` |

`strip_prefix` matches whole components: `tool/outer/x` is not under
`tool/out`. A packed file that is **not under `strip_prefix` is an error**, and
the error names the file. heph does not keep the file at its full path, because
nobody wants an archive that is only partly stripped. Narrow `deps` with
`|group` or `[filters]` instead.

A file that two deps both stage is packed once. Two different files that get
the same entry name are an error. Only files and symlinks are written, so an
empty directory is not in the archive.

Path options are relative and `/`-separated, with no empty, `.` or `..`
component. For every format, the writer checks every entry name by the same
rule before it writes a byte. It also refuses a NUL. tar accepts a name that is
not UTF-8. zip stores names as UTF-8, so it refuses one. Staged paths are UTF-8
in practice, so this only matters to the `tar` coreutil.

A member is read for exactly the length it had when it was listed. A file that
grows or shrinks while heph packs it fails the run. Otherwise the header and
the data of the tar would disagree. A zip member switches to zip64 from
`u32::MAX − 16 MiB`, which leaves room for deflate's worst-case expansion.

### Reproducible by construction

The same deps give the same bytes on every machine, at every time, for every
user. The bytes depend only on the deps' content and on what is in the def
hash: the format, `out`, the layout options and the number of deps.

- Entries are sorted by name, so neither the order of the deps nor the order of
  a directory changes the bytes.
- Owners are flattened (uid/gid 0, empty names).
- Modes are normalized: `0o755` with any execute bit, else `0o644`. A symlink
  is `0o777`.
- The mtime of every tar entry is **0**. That of a zip entry is 1980-01-01, the
  earliest that zip can record.
- The compressor settings are fixed, and the gzip header holds no name or
  timestamp.
- A symlink is stored as a symlink, never followed.

**Nothing is read from the environment.** `SOURCE_DATE_EPOCH` is a convention
of the `tar` coreutil. If the driver read it, it would be an input that no
cache key covers.

A changed rule (a header field, a compressor setting, entry naming) must bump
`CREATE_FORMAT_VERSION` in `crates/plugin-archive/src/create.rs`. That changes
the key of every archive. A test in `crates/archive/src/write.rs` pins the
bytes of every format, and CI runs it on all three platforms. A dependency bump
that changes the bytes fails there first. The `tar` coreutil uses the same
writer, so such a change also needs a decision about `COREUTILS_VERSION`
([COREUTILS.md](COREUTILS.md)).

## Cache keys

Both drivers cache by default. A target's key covers its own options (above)
and the **path and bytes** of the outputs it takes from its deps. A changed
archive, a changed dep file or a renamed one therefore changes the key.

A dep picked by `|group` adds that group and its support files to the key,
under the group's name. A change to another group of the dep does not rerun the
target. A dep that moves files between groups does
([CACHE_KEYS.md](CACHE_KEYS.md)).

The engine has one limit here:

- **Filters hash too much.** `[filters]` are part of the key, but heph hashes
  the content of whole artifacts. An edit to a file of the selected group that
  the filter leaves out still reruns the target. The rerun is needless, but the
  result is never wrong. `heph inspect hashin --inputs` reports such an input
  with `filters_ignored_by_content`.

Two deps whose names differ only by case (`A.txt`, `a.txt`) or by Unicode
normalization (NFC vs NFD) are two files on Linux, and `create` packs both
there. On a Mac they are one file, so heph refuses to stage them together. So
`create` never packs one entry on a Mac and two on Linux. On a Mac, the name of
the archive must not differ from a dep only in this way either
(`out = "a.tar"` beside `A.tar`), because the archive would replace the dep.

## Troubleshooting

- `nothing to extract: strip_components = N removed every entry`: the error
  lists the first entries. Count their leading directories and lower
  `strip_components`.
- `raise max_bytes` / `raise max_entries`: the archive is larger than the
  bound. Set the option if the archive is meant to be that large.
- `… not under strip_prefix …` (create): the error lists the first staged
  paths that are not under it. It suggests the deepest directory that they all
  share (`did you mean strip_prefix = "…"?`). Use that directory, narrow
  `deps`, or shorten `strip_prefix`.
- `` `format` is "zip" but `out` "x.tar.gz" names a "tar.gz" `` (create):
  drop `format`, or rename `out`.
- `a dep staged that path` (create): a dep produced a file at the path of
  `out`. Rename `out`.
- `set format` (extract): the archive's name has no known suffix and its
  bytes match no format. Set `format`.
- `must produce exactly one file` (extract): `src` names a target with
  several outputs. Point it at one file, with `|group` if needed.
- `the xz stream's dictionary needs more decoder memory than the 256 MiB
  cap` (extract, `tar.xz`): the archive was compressed with a dictionary of
  256 MiB or more. Compress it again with a smaller one (`xz -9` uses 64 MiB).
- `` `include` pattern "…" matches no file or link in the archive ``
  (extract): the error lists the first paths that the pattern was matched
  against, below the output and after `strip_components`. Fix the pattern to
  match one of them. There are two usual causes:
  - The pattern has the top-level directory that `strip_components` removed
    (`tool-1.0/bin/tool` for `bin/tool`).
  - The pattern matches only a directory (`bin` for `bin/*`).
- `` `executable` pattern "…" matches no extracted regular file ``
  (extract): the pattern names no file that was extracted. It has a typo, it
  names a directory or a symlink, or `include` left the file out.
- `hard link target "…" is not included` (extract): `include` keeps a hard
  link but not the file that it is a copy of. Add that file's path to
  `include`.
- `` symlink "…": points at "…", which `include` left out `` (extract):
  `include` keeps a symlink, but its target or a link on the way to it was not
  extracted. The link may also dangle in the archive itself. Add the target's
  path to `include`.
- `` symlink "…": loops, or goes through more than 32 symlinks `` (extract):
  the archive's links form a loop or too long a chain. Leave them out with
  `include`, or have the archive's maker shorten the chain.
- `"bin/" matches no file; to take a directory's files write "bin/**"`
  (extract, at parse): the pattern can never match an entry path. Write what
  the error suggests.
- `` `strip_components` with `format = "gz"` `` (extract, or with a `gz`
  asset): a bare `gz` is one file. Drop `strip_components`.
- `archive.create cannot write a "tar.xz"` (or `"gz"`): pick a format that
  `archive.create` writes, or rename `out`.
