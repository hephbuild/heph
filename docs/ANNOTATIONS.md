# Target annotations

A target can say "I am the way to run or debug *this* source file, or this
test in it". Any editor turns that into a run and a debug button next to the
code, and an agent asks the same question with `heph inspect file`. The
statement is generic data on `target()`: no language, editor or framework is
built into the engine.

This document is the contract editor plugins follow. The rows' JSON shape is
in [JSON_OUTPUT.md](JSON_OUTPUT.md#heph-inspect-file). The LSP serves the same
rows (`heph/fileActions`, and code lenses whose command is `heph.runAction`);
[LSP.md](LSP.md) documents those requests.

```python
target(
    name = "dev",
    driver = "exec",
    entrypoint = True, args = True, workdir = "tree_root",
    run = ["${src://cmd/server:bin}", "--config", "dev.yaml"],
    annotations = {"heph.source": {"action": "run", "label": "run server", "files": ["main.go"]}},
)
```

`cmd/server/main.go` gets one `▶ run server` button. A click runs
`heph run --force //cmd/server:dev`.

## The rule everything rests on

**Annotations never change what a target builds.** They never reach a driver,
the def hash, the input hash or a cache key (I1). Editing a label or a pattern
never causes a rebuild.

That is structural, not a convention. Annotations travel beside the spec
(`EngineTargetSpec.annotations`), never in `TargetSpec`, so a driver's
`ParseRequest` cannot carry them. Across the plugin ABI they ride on the pb
`GetResponse`, never on `pb::TargetSpec`.

They are part of spec identity (I2): two declarations of one address that
differ only in annotations are different specs, and the diverging-duplicate
check reports them.

## The `annotations` keyword

`target(..., annotations = {...})` sits beside `labels` and `transitive`.
Keys are strings. Values are any JSON-shaped Starlark value: dict, list, str,
int, float, bool or None. A plugin function that declares targets
(`DeclaredTarget`) carries annotations the same way, checked by the same
schema.

- **`heph.*` keys are heph's.** Today there is one, `heph.source`.
- **Every other key is opaque.** It is stored, listed and matched by
  `annotation()`. heph never interprets it.

Strictness depends on where the check runs. A BUILD file written for a newer
heph still loads on an older one.

| Where | An unknown `heph.*` key, or an unknown field in `heph.source` | A `heph.source` entry that breaks the schema |
|---|---|---|
| BUILD evaluation | a warning, and ignored | refused |
| `heph validate`, the LSP's diagnostics | refused | refused |
| The file resolver (`inspect file`, the LSP's rows) | the entry is `skipped: invalid_entry` | `skipped: invalid_entry` |

A warning never reaches stdout under `--json`, under `--raw`, or on the LSP's
stdio.

## `heph.source`

The value is one entry or a list of entries.

| Field | Type | Required | Meaning |
|---|---|---|---|
| `action` | `"test"` \| `"run"` \| `"debug"` | yes | Which button. An editor groups and draws icons by it. A test action can also feed a test tree. |
| `files` | list of globs | yes | Package-relative globs of the files this entry acts on, compiled with wax as `heph.fs.glob` is. No `..`, no absolute paths. A provider that writes literal file names `wax::escape`s them. |
| `label` | str | no | The file button's text. Defaults to the action. |
| `scope` | `"file"` \| `"symbols"` \| `"both"` | no | Where buttons appear. Default `"file"`, or `"both"` when `symbols` is set. |
| `args` | list of str | no | Arguments after `--` for a file-level click. Needs a target that takes arguments. |
| `env` | dict str→str | no | The entrypoint's environment, sent as `heph run --env K=V`. Needs an entrypoint. A `HEPH_*` key or a non-string value is refused. |
| `symbols.label` | str | no | Each symbol button's text. Defaults to the action. |
| `symbols.pattern` | regex | with `symbols` | Matched against each line of the file. Capture group 1 is the symbol's name. Rust `regex` syntax, not RE2. |
| `symbols.args` | list of str | with `symbols` | Arguments after `--` for a click on one symbol. |
| `debug.protocol` | `"delve"` \| `"v8-inspector"` \| `"debugpy"` \| `"gdbserver"` \| `"dap"` | when `action = "debug"` | The protocol the debug server speaks. It names a wire protocol, never an editor. `"dap"` is any Debug Adapter Protocol server (`lldb-dap`, `gdb --interpreter=dap`, `python -m debugpy.adapter`). |
| `debug.transport` | `"tcp"` \| `"stdio"` | no | `"tcp"` (default): the program listens on `127.0.0.1:{port}` and the editor connects. `"stdio"`: the `heph run --raw` process *is* the debug server, and the editor speaks the protocol over its stdin and stdout. `"stdio"` refuses `{port}`. |
| `debug.path_map` | list of `{from, to}` | no | Source-path rewrites, when the program's paths differ from the workspace's. |

### Placeholders

Placeholders may appear in `args`, `symbols.args`, `env` values and
`debug.path_map`. heph never expands a placeholder at run time (I5): the
resolver fills them in, and `heph run` receives literal argv.

| Placeholder | Filled by | Value |
|---|---|---|
| `{file}` | resolver | The file's path **relative to the target's package**. Pair it with `workdir = "tree_package"` (or `sandbox`), where that is the program's cwd. |
| `{package_dir}` | resolver | The package's directory relative to the workspace root, `.` for the root package. |
| `{workspace}` | resolver | The workspace root, absolute. |
| `{symbol}` | resolver | The symbol's name. Only in `symbols.args`. |
| `{symbol_re}` | resolver | The symbol with only `\ . + * ? ( ) \| [ ] { } ^ $` escaped, for runners whose filter is a regex (vitest's `-t`). It is not `regex::escape`, which also escapes `-`, `#` and `~`, which other runners' regex engines may reject. Only in `symbols.args`. |
| `{file_symbols_re}` | resolver | Every distinct symbol the pattern finds in the file, each escaped as `{symbol_re}`, joined with `\|`. Lets a file-level click run only that file's tests. Needs `symbols.pattern`, and only in file-level `args`. No symbol found: the file button is omitted (`no_symbols`). Over 32 KiB: omitted too (`symbols_re_too_long`), never run with a partial regex. The cap is the same on every platform. |
| `{port}` | **editor** | A free local port. See below. |

`{{` and `}}` write literal braces. A lone `{` or `}` is refused. Each misuse
in the table (`{symbol}` in file-level `args`, `{file_symbols_re}` without a
pattern, `{port}` under `stdio`) is refused by the schema.

**`{port}` is structural.** A row's `command` is always an array of strings.
An element that needs the port keeps the literal token, as in
`"--listen=127.0.0.1:{port}"`, and the row's `port_slots` lists the indices of
those elements (`[]` when there are none). The editor replaces `{port}` in
exactly those elements and nowhere else. To keep that unambiguous, a string
holding `{port}` may hold no other placeholder and no `{{` or `}}`. A
`{{port}}`, or a symbol whose name contains `{port}`, stays literal text in an
element that is not a slot. An `env` value with `{port}` reaches the run as its
`--env K=V` element, which is then a slot. `{port}` is refused in
`debug.path_map`.

## File → actions

`heph inspect file <path>` and the LSP's `heph/fileActions` answer "which
buttons does this file get?" with the same resolver. Like `heph query`, it
builds nothing: no def, no hash, no driver run (I3). The one exception is
plugin-go's `get`, which needs `TestGoFiles` and so runs `_golist` once per
package, memoized and cached like any result. Only the file's own Go package
pays it, never a `testdata`, `vendor`, `.`- or `_`-prefixed directory, and a
package with no tests pays it too (a codegen target may yet write its
`_test.go`).

1. **The path.** A CLI path is relative to the current directory. An LSP
   `file://` URI is percent-decoded. The path is resolved against the
   workspace root, so a file under a symlinked subdirectory stays inside it.
   A path outside the root (a symlink pointing out of it included) is refused,
   and `heph inspect file` exits 1.
2. **The file's package** is the nearest ancestor directory, the file's own
   included, that is a package **and lists at least one target**. Packages
   that list none (the buildfile provider lists every ancestor of a BUILD
   directory) are walked past. So a glob never reaches into a nested child
   package that has targets: a file there belongs to the child's targets
   alone, even when the parent's `**/*.go` would match it.
3. **The candidates** are the package's targets whose listed annotation keys
   include `heph.source`. A provider that leaves the keys unknown (an older
   plugin, or `HEPH_NO_LISTED_FACTS=1`) has every target fetched with `get`,
   and the package is reported as `no_listed_facts`.
4. **Each entry** is re-checked with the strict schema. plugin-go's entries
   never pass through BUILD evaluation, so this is their only check. An
   invalid entry becomes `skipped: invalid_entry`, never a failed file. An
   entry is kept when a glob in `files` matches the file's package-relative
   path.
5. **The symbol scan** runs only when a kept entry has `symbols`. The LSP
   scans the open buffer (`source: "buffer"`), the CLI the file on disk
   (`source: "disk"`, a regular file only). Lines split at `\n`, `\r\n` and a
   lone `\r`, as LSP positions count them, and a leading BOM is dropped. Each
   line yields at most one symbol, group 1 of the first match. A line where
   group 1 is absent or empty yields none.
6. **Rows** are sorted file-level before symbol, then by line, then by action
   (`test`, `run`, `debug`), then by address.

Caps, the same on every platform:

| Cap | Value | Over it |
|---|---|---|
| File scanned | 8 MiB, checked before the read | not scanned; `skipped: file_too_large` |
| Line length | 16 KiB | that line is skipped |
| Symbols per file | 10,000 | the row's `truncated` is true |
| Compiled pattern size | 1 MiB | the pattern is refused |
| Compiled patterns cached | 64, least recently used out | recompiled |
| `{file_symbols_re}` | 32 KiB | the file button is omitted; `skipped: symbols_re_too_long` |

### Why a candidate made no row

Each candidate that made no row is listed in `skipped`, with a `reason`.
`--explain` prints the list for a person, at most 20 lines then `N more`.
`--json` and `heph/fileActions` are never truncated. `reason` is
additive-only: a reader treats a value it does not know as a skip with no
detail.

| `reason` | When |
|---|---|
| `no_package` | No ancestor package lists a target. |
| `no_annotated_targets` | The package lists no target with `heph.source`. |
| `no_listed_facts` | The package's listing left annotation keys unknown, so every target in it was fetched. Reported whether or not rows came of it. |
| `glob_miss` | No glob in an entry's `files` matches (`path` is the package-relative path tested). |
| `scope_filtered` | `scope = "symbols"` and no symbol button came of it. |
| `no_symbols` | `{file_symbols_re}` found no symbol, so the file button is omitted. |
| `symbols_re_too_long` | `{file_symbols_re}` is over its cap, so the file button is omitted. |
| `file_too_large` | The file is over its cap, so no symbol button is made. |
| `invalid_entry` | The entry fails the strict schema, including an entry written for a newer heph. |

### "There is no button on my file"

Take the example at the top: `cmd/server/BUILD` declares `:dev` with
`files = ["main.go"]`, and `cmd/server/internal/BUILD` declares a plain
`:lib`. Ask heph what each file gets, then ask `--explain` why:

```console
$ heph inspect file cmd/server/config.go
no actions for cmd/server/config.go
`heph inspect file --explain cmd/server/config.go` says why
$ heph inspect file --explain cmd/server/config.go
no actions for cmd/server/config.go
skipped:
  glob_miss  //cmd/server:dev: config.go matches none of main.go
```

`glob_miss`: the package has an annotated target, but its `files` does not
cover this file. Add the file, or a glob such as `*.go`, to the entry's
`files`.

A BUILD package lists its targets' annotation keys, so the examples here
show no `no_listed_facts` line. It appears only for a package whose provider
leaves the keys unknown (an older plugin) or under `HEPH_NO_LISTED_FACTS=1`,
and is informational: it says the package was searched by fetching every
target.

```console
$ heph inspect file --explain cmd/server/internal/db.go
no actions for cmd/server/internal/db.go
skipped:
  no_annotated_targets  //cmd/server/internal: no target has `heph.source`; this package owns the file, and packages above it are not considered. A button comes from a `heph.source` annotation on a target here (e.g. plugin-go annotates `:test` in a package with `_test.go` files)
```

`no_annotated_targets`: the file belongs to the nearest package that lists
a target, here `//cmd/server/internal`, even though `//cmd/server`'s
`:dev` is annotated. A parent's glob never reaches into a child package
(step 2 above). Annotate a target in the owning package.

```console
$ heph inspect file --explain README.md
no actions for README.md
skipped:
  no_package  README.md: no package with targets contains it; add a BUILD file with a target whose `heph.source` covers it
```

`no_package`: no directory from the file up to the root holds a BUILD file
with a target.

A Go file whose test functions have buttons but whose testify suite methods
have none gets no `--explain` reason: see "A testify suite has no button"
under [testify suites](#testify-suites) for the causes.

## What a click runs

A click is always the row's `command`, and that is always
`heph run [--force] [--raw] [--env K=V]… <addr> [-- <args>]` (I4). heph never
builds any other command from an annotation, and an editor never runs an
annotation string as a command (I7).

- **`--force`** is on every `test` and `run` row. On a cached target (Go's
  `:test`), it runs the target rather than replaying a cache hit. It re-runs
  only the named target: its deps still hit. On an entrypoint, which is never
  cached, it changes nothing, so the editor never needs to know which kind a
  target is. A `debug` row has none.
- **`--raw`** is on a `debug` row whose `transport` is `"stdio"`. It is the
  mode where stdout carries only the tool's bytes and stderr only failures:
  the stdio session is a byte-exact pipe (I9).
- **`--env K=V`** carries each `env` entry, as two argv elements, sorted by
  name.

The editor adds nothing to the argv and sets nothing on the heph process's
environment.

### `heph run --env K=V`

Sets `K` in an entrypoint's environment, for that one run. It is repeatable,
and a later `--env` of one name wins over an earlier one. Both `--env K=V`
(two argv elements, as rows carry it) and `--env=K=V` are accepted.

It reaches the program alone, through the entrypoint's `RunOptions`, layered
over your own environment as if you had typed `K=V heph run …` for the
program only. It never reaches:

- heph's own process. exec reads heph's environment into `pass_env` at parse
  time, so a variable set there would reach every dependency that names it,
  and would move its cache key.
- a dependency of the entrypoint.
- any hash.

The target's own `env` still wins on the same name.

It is refused, naming what it refused:

- on a build target, decided from its resolved def, as `-- <args>` are. A
  build target's environment is its declared `env` and `pass_env`, which its
  cache key covers;
- with a `-e` query (even one that resolves to one address) or a multi-target
  selection;
- for a `HEPH_*` name, which is heph's own settings, and for a pair with no
  `=` or an empty name.

So an entry with `args`, `symbols`, `env` or a debug action belongs on an
entrypoint with `args = True`. Nothing checks that before the click: no
`heph validate` check exists, and the button fails when clicked, naming the
target.

## Editor integrations

heph's side is the same for every editor:

- rows from `heph/fileActions` or `heph inspect file --json`;
- a click that runs the row's `command`;
- for debug, a debug server on `127.0.0.1:{port}`, or on the run's stdio.

Each editor's plugin maps that onto its own UI and its own attach
configurations.

1. **Run** (`test` or `run`): run `command` as given, in a terminal the user
   can see and stop.
2. **Debug over TCP** (`transport = "tcp"`):
   1. Pick a free local port, and fill the row's `port_slots` with it and
      nothing else.
   2. Start the command, and wait until the port accepts a connection. heph
      may build the closure first, so the wait ends when the run exits, not
      on a short timeout.
   3. Attach with the editor's configuration for `debug.protocol`: host
      `127.0.0.1`, that port, and `debug.path_map`.

   Ending the debug session stops the run, and the run exiting ends the
   session.
3. **Debug over stdio** (`transport = "stdio"`): start `command`, which
   carries `--raw`, as the debug adapter process (VS Code
   `DebugAdapterExecutable`, nvim-dap `executable`). Speak the protocol over
   its stdin and stdout. stderr goes to the debug console.

The attach configuration is built from `debug.protocol`, the port and
`debug.path_map` alone. Nothing from a BUILD file reaches it verbatim (I7).
Annotations carry the trust of the BUILD file, no more.

The LSP never runs a target, and nothing runs without a click (I6).

### Source paths under a sandbox (E3)

A debugger maps source paths only when the binary's paths do not depend on
the sandbox. Go builds with `-trimpath`, so a Go debug entry needs no
`path_map`. For other languages, debug from `workdir = "tree_package"` or
`"tree_root"`, so the program runs in your tree and the debugger sees your
paths, or give a `debug.path_map`.

The resolver cannot warn about a `workdir = "sandbox"` debug entry without
`path_map`: `workdir` is the exec driver's option, known only from a def, and
resolving a file never builds a def (I3).

### `gotool = "host"` and the editor's `go` (E4)

Under `gotool = "host"`, opening a Go file can run `_golist` with a `go` the
terminal never saw. Host mode takes `go` from the `PATH` of the process that
resolves it, unhashed by design. The LSP is launched by the editor, so its
`PATH` can name a different `go` from your terminal's. The `_golist` result is
cached under the key a terminal run also uses, so a terminal build can use
file lists another `go` produced.

A pinned `gotool` version is unaffected. Accepted by the user (D21): host
mode already trusts whichever `go` is on `PATH`.

### Resolving a Go file builds what `_golist` needs (E5)

"Builds nothing except `_golist`" holds only up to `_golist`'s own inputs.
Resolving a Go file (`heph inspect file`, a code lens opening) builds
everything plugin-go's `_golist` depends on: the Go SDK, `_go_mod`, the
source globs, and the `go_src` / `go_codegen_deps` codegen lane. A
`codegen = "copy"` generator in that lane writes its files into your tree,
as a terminal build would. Every one of those results is keyed as a terminal
build keys it, so no wrong artifact is ever served; the cost is that the
first lens on a cold tree waits for that work. Accepted by the user (review
round 1).

## Known gaps

- **Nested symbols (O7).** A line pattern sees only one line, so it finds
  top-level symbols. A pytest method inside a test class needs
  `{file}::Class::test`, and a vitest test inside `describe` needs its full
  name for `-t`. Neither is listed. The file-level button still runs them.
- **A filter that matches nothing passes (O8).** `go test -run` that matches
  no test exits 0 with "no tests to run", so a symbol button whose pattern
  matched something that is not a test reads as a pass. plugin-go anchors its
  pattern, which makes this rare. Other runners behave the same way.

## Finding annotated targets: `annotation()`

`heph query -e 'annotation("heph.source")'` matches a key's presence, any
key. It is decided from listed facts: a provider reports each listed
target's annotation keys (`ListedFacts.annotation_keys`), so a target listed
without the key is dropped with no `get`. Only an unknown listing is fetched.
`heph validate` checks the listed keys against the annotations `get` returns.

`annotation()` is accepted **only in a selection typed on the command line**:
`heph query -e` and `heph run -e`. It is refused, at any depth under `&&`,
`||` and `!`, wherever a query can shape the graph (D19), so that no
target's declaration or deps can depend on another target's annotations:

- in a BUILD file's `query()`;
- at the engine's query entry used by providers and the guest ABI
  (`ProviderExecutor::query`);
- in a `//@heph/query` dependency (`//@heph/query:query@expr=annotation(…)`).

A plugin function has no query executor of its own, so its only route to a
query is a `//@heph/query` dependency, and that is refused.

`heph inspect spec <addr>` prints a target's annotations with the rest of its
spec.

### From heph v0's `has_annotation`

heph v0's `has_annotation(<key>)` is `annotation("<key>")`. v0's editor
annotations do not carry over: rewrite them as `heph.source` entries.

## Version skew

The annotation proto fields are additive: plugin ABI 0.21.3 → 0.21.4, a
patch, with `MIN_PLUGIN_ABI` unchanged. See
`crates/plugin-stabby/ABI_VERSIONING.md`.

| Plugin | Host | Result |
|---|---|---|
| old (before 0.21.4) | new | Its targets carry no annotations, so they get no buttons. An old plugin-go leaves `annotation_keys` unknown, so the engine `get`s every target in the candidate packages (`no_listed_facts`). |
| new | old | The host drops the new proto fields; the plugin works as before. |

Between BUILD files and heph versions:

- **A heph from before annotations refuses an annotated target at its
  def.** Its `target()` keeps only `name`, `driver`, `labels`, `transitive`
  and `approval` for itself and passes every other keyword to the driver as
  an option, so `annotations = {...}` becomes a driver option there. BUILD
  evaluation, listing and a `heph query` that needs no def still work. A
  `heph run` of the target, or of anything that depends on it, fails at
  `parse`: every builtin driver parses its options with `#[derive(Spec)]`
  (exec, bash, group, fs, template, textfile, archive, plugin-go's drivers),
  which refuses `unknown entries found: ["annotations"]`. No def is made, so
  no key is computed and nothing is written to the cache. A driver that
  ignores options it does not know (`hostbin`) hashes none of them either.
  **No cache entry is poisoned**: the old heph never makes a key for an
  annotated target, and a new heph drops `annotations` before the driver
  (D20), so its key for that target is the old heph's key for the same target
  without the keyword. The two share a cache. The one exception is a
  third-party driver that ignores options it does not know *and* hashes its
  raw options: on an older heph, `annotations` reaches its key, so the two
  hephs compute different keys for that target. That splits the cache for
  those targets (each heph misses on the other's entries). It never poisons
  it, because neither heph can read an entry written under the other's key.
- **An older heph fails closed.** The resolver re-checks strictly, so an
  older heph turns an entry that uses a newer field into
  `skipped: invalid_entry`.
- **An older heph's evaluation ignores a newer field.** Where BUILD
  evaluation ignores an unknown field rather than refusing it, a field that
  would have narrowed a button is lost. An older heph can then show a
  broader button. This affects the editor only.
- **An older LSP or `heph validate` flags BUILD files** written for a newer
  heph.

## plugin-go

### The test targets

`:test` and `:xtest` carry one `heph.source` entry: `action = "test"`, label
`test package`, and `files` set to the package's `_test.go` files (the ones
`go list` reports, for `xtest` the external `_test` package's). A click runs
the cached test target, as `heph run` would. The race flavours carry none.

### The IDE companions

A package with tests also gets four entrypoints: `test_run`, `test_debug`,
`xtest_run` and `xtest_debug`. Each takes the same `@v=…,vp=…` arguments as
`:test`, is labeled `ide` only (never `test`, so `heph run -l test` and CI
selections never pick one up), and takes the click's arguments:

| Companion | Runs | File button | Per-test button |
|---|---|---|---|
| `test_run` / `xtest_run` | `./test_binary -test.v …` | `-test.run '^(?:<tests in the file>)$'` | `-test.run '^<Test>$'` |
| `test_debug` / `xtest_debug` | `dlv exec --headless --api-version=2 --accept-multiclient ./test_binary …` | `--listen=127.0.0.1:{port} -- -test.v` | `--listen=127.0.0.1:{port} -- -test.run '^<Test>$'` |

A per-test button is placed on each top-level function `go test` runs by
name: `func TestXxx(t *testing.T)` and `func FuzzXxx(f *testing.F)` (its seed
corpus), where `Xxx` does not start with a lowercase letter. `TestMain` and
`Benchmark…` get none: `-test.run` runs neither. A debug
entry says `debug.protocol = "delve"`: the editor attaches to the port.

What a companion takes from `:test`:

- **Copied:** the test binary (from `build_test`/`build_xtest`) and the data
  deps, and `env` with `runtime_env` laid over it. An entrypoint is never
  hashed, so all of its `env` is runtime-only.
- **Dropped:** `pass_env` and `runtime_pass_env` (an entrypoint runs in the
  caller's whole environment), `resources`, `runner` and `out`, which an
  entrypoint refuses.
- **`pre_run`:** as with `:test`, a package's `test = {"pre_run": [...]}` puts
  the companion on the bash driver, the lines first, then the command with
  the click's arguments as `"$@"`.

**No companions under a runner.** An entrypoint cannot run under an exec
runner yet, so a package whose tests use one gets none (D17). plugin-go sees
two runners: the package's `test = {"runner": ...}` state and the go plugin's
own `runner:` option (`"local"` opts out of either). An exec-plugin-wide
default runner is **not** seen: the package still gets companions, and they
run on the host while `:test` runs under the runner. Accepted by the user
(2026-12-01).

**A user-declared companion wins.** A BUILD file that declares
`//pkg:test_run` (or any of the four) keeps it: plugin-go answers `NotFound`
for its own. `heph validate` has no dedicated warning for this (user
decision); its listed-facts check reports the shadowed name as `NotResolver`,
as it does when a BUILD file shadows `build`.

### testify suites

A [testify](https://github.com/stretchr/testify) suite's methods
(`func (s *FooSuite) TestX()`) are not test functions: `go test` reaches them
through a runner, `func TestFoo(t *testing.T) { suite.Run(t, new(FooSuite)) }`,
and runs one of them with `-test.run '^TestFoo$' -testify.m '^TestX$'`. So a
companion whose test binary runs suites carries one more `heph.source` entry
per suite, after its own (the value is then a list):

| Companion | Per-method button, label `run (FooSuite)` / `debug (FooSuite)` |
|---|---|
| `test_run` / `xtest_run` | `-test.run '^TestFoo$' -testify.m '^<Method>$'` |
| `test_debug` / `xtest_debug` | `--listen=127.0.0.1:{port} -- -test.run '^TestFoo$' -testify.m '^<Method>$'` |

The entry is `scope = "symbols"` over the binary's test files, with the
pattern `^func\s*\(\s*(?:\w+\s+)?\*?\s*FooSuite(?:\[[^\]]*\])?\s*\)\s*(Test\w*)\s*\(`:
pointer and value receivers, named or not, and a generic suite's type
parameters. Every `Test`-prefixed method matches, as testify runs every one
(`Testify` too); one that takes arguments matches as well, and testify fails
it when it runs.

**The gate.** Only a test binary whose `go list` imports
(`TestImports` for `test_*`, `XTestImports` for `xtest_*`) name
`github.com/stretchr/testify/suite` is looked at; every other package's
companions are built without reading a file. A first-party binary that
passes the gate has its test files read from the package directory when the
companion is resolved. What is read reaches the annotations only, never a
hash (I1/I2), and `:test` and `build_test` are untouched.

**The runner scan.** A runner is a top-level `func TestR(t *testing.T)` (any
parameter name) whose body calls `suite.Run(<t>, new(S))`, `&S{…}` or
`S{…}`, under whatever name the file imports `suite` as; comments and string
literals are not read. It is lexical, and conservative: a suite gets
buttons only when the runner it would run is unambiguous.

**A testify suite has no button.** The suite's methods are simply without
buttons, for one of these causes; the runner keeps its own per-test button,
which runs the whole suite.

| Cause | Why |
|---|---|
| The suite is run by **two** test functions | Which one a button should run is a guess. |
| Its runner **runs another suite** too (`suite.Run(t, new(A))` then `suite.Run(t, new(B))`) | `-testify.m` filters the methods of every suite the runner runs, so a button on `A.TestX` would run `B.TestX` as well. Neither suite gets buttons. |
| The suite is built by a **helper** (`suite.Run(t, newFooSuite())`) or held in a **variable** | The scan does not follow it. |
| `suite` is **dot-imported**, or `suite.Run` is called outside a top-level `Test…` function | There is no qualifier, or no runner, to find. |
| The suite is of **another package** (`new(other.S)`) | Its methods are not in this binary's files. |
| The method is **promoted from an embedded suite** (`type FooSuite struct{ BaseSuite }`, `func (s *BaseSuite) TestShared()`) | The method's receiver is `BaseSuite`, so it is matched only for `BaseSuite`, which gets buttons only with a runner of its own. `FooSuite`'s own methods keep theirs. |
| A test file of the binary **cannot be scanned** (gone since `go list` read it, over the 8 MiB scan cap, not UTF-8) | The whole binary's suites lose their buttons, with a warning in the log; the companion keeps its own entry. |

There is no `--explain` reason for any of these yet: `heph inspect file
--explain` lists no skip for a suite without buttons.

### Delve

`test_debug` and `xtest_debug` run the test binary under delve, never the
host's `dlv`. plugin-go synthesizes `//@heph/go/dlv/v1.27.2:dlv`, which builds
`github.com/go-delve/delve/cmd/dlv` from a pinned `go.mod` and its `go.sum`
(embedded in the plugin; the `go` line is `go 1.25.0`, delve's own minimum)
with the provider's Go toolchain, under `GOTOOLCHAIN=local`, `GOWORK=off`,
`GOFLAGS=-mod=readonly` and `GOENV=off`. With `GOENV=off` a `go env -w`
setting is not read: proxy and private-module settings reach the fetch only
as environment variables (`GOPROXY`, `GOPRIVATE`, `GONOSUMDB`, `GOAUTH`, …).
The host's `GOFLAGS` is never passed through, whatever the toolchain: it would
replace the hashed `-mod=readonly`.

The companions name delve only through `${src://…}`, so it is built lazily on
the first `test_debug`, never by `test`, `test_run`, a listing or a query.
Moving the pin is described in the module doc of
`crates/plugin-go/src/plugingo/dlv.rs`.

On macOS delve attaches through Xcode's `debugserver` (from the Command Line
Tools), which needs developer mode or a debugging authorization
(`sudo DevToolsSecurity -enable`). Without it the debug session waits for an
authorization prompt.

Go builds with `-trimpath`, so a breakpoint maps with no `path_map` (E3).
Under `gotool = "host"`, opening a Go file runs `_golist` with the editor's
`go` (E4).

## Release notes

- **`annotations` is a `target()` keyword.** A driver option named
  `annotations` is now taken over by the keyword, silently, and never reaches
  the driver (D20). No builtin or plugin driver has such an option.
- **`heph run --env K=V`** is new: an entrypoint's environment for one run.
- **`heph inspect file <path>`** is new.
- **`annotation("<key>")`** is new in `heph query -e`.
- **Plugin ABI 0.21.4**, an additive patch.
