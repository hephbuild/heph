# Attached targets: `doc`, `params`, `attach` and `endpoints`

A target can say what it is for and which files it belongs to. An editor can
then put a **Run** or **Debug** lens on the right line. An agent can ask "how do
I test this file?" and get a command back. Four fields say this:

- `doc`: a title and a body, shown on a lens, a hover and a completion;
- `params`: named values that the target reads as `${param:<name>}`. A param with
  no default makes the target a **family**, with one target per value;
- `attach`: the files, lines and pattern matches that the target is attached to,
  and the param values that a match binds;
- `endpoints`: the named ports on which an entrypoint serves a debugger. Each has
  a protocol label that tells a client what to do.

`heph inspect file` and the editor's lenses (`heph tool build-lsp`, see
[`LSP.md`](LSP.md)) both answer from one resolver, `Engine::file_targets`. So
the two cannot disagree on the same file. Two other commands show the four
fields, in the same shape:

- `heph query --fields addr,doc,params,attach,endpoints`, where they are opt-in;
- `heph inspect spec`, which prints them beside `spec`, as top-level `doc`,
  `params`, `attach` and `endpoints`.

**None of these four reaches any hash.** heph carries them beside the target's
spec, never in it, so no driver receives them. No def hash, input hash or cache
key changes when a doc, an attach entry or an endpoint changes.

A param's *value* does reach the def hash. heph substitutes it into the config
before the driver parses the config, and `//p:t@test=A` and `//p:t@test=B` are
two targets. The exception is the `runtime_env` of the `exec`/`bash` driver.
heph substitutes a param there too, but `runtime_env` is not in the def hash,
because it must not affect the target's output. So a param used only in
`runtime_env` does not change the hash. If you change the default of such a
param, the bare address keeps its hash and its cache entry.

An endpoint's port is never a param. The def hash covers the literal
`${endpoint:<name>}` text, and the port is known only when the run starts.

## In a BUILD file

```python
# db/BUILD
target(name = "seed", driver = "bash", entrypoint = True,
    doc = "Seed the dev database",
    run = '"$SRC_seed" fixtures.yaml', deps = {"seed": "//tools:seed"},
    attach = [heph.core.attach("fixtures.yaml", line = 1)])

target(name = "migrate", driver = "bash", entrypoint = True,
    doc = """Apply migrations

    Runs every pending migration against $DATABASE_URL.""",
    run = '"$SRC_migrate" up', deps = {"migrate": "//tools:migrate"},
    attach = ["migrations/*.sql"])                  # a file lens on every migration
```

```python
# cmd/server/BUILD: a run lens on `func main(`
target(name = "dev", driver = "exec", entrypoint = True, args = True,
    doc = """Run the API server

    Starts cmd/server on :8080. Pass flags after `--`, e.g. `-- --port 9000`.""",
    run = ["${src://cmd/server:build}"],
    attach = [heph.core.attach("main.go", pattern = r"^func (main)\(")])
```

| Keyword | Type | Rules |
| --- | --- | --- |
| `doc` | string | Dedented like Python's `inspect.cleandoc`. The title is the first non-empty line, and the body is what follows it. heph normalizes a doc with a warning and never refuses it: it strips a leading Markdown heading marker, and cuts the title at 120 chars and the whole doc at 16 KiB. With no `doc`, the title is the target's name. |
| `params` | `dict[str, heph.core.param()]` | Names are `[a-z][a-z0-9_]{0,31}`, at most 8 per target. `heph.core.param()` declares a required param, `heph.core.param(default = "…")` an optional one. A name may not be an argument that the target's provider lists it with (plugin-go's `v`). |
| `attach` | list of strings and `heph.core.attach(...)` | At most 32 entries. See below. |
| `endpoints` | `dict[str, heph.core.endpoint(protocol, port, program = None)]` | Only on an entrypoint. See below. |

The four are reserved keywords: no driver option may use these names.

### Params

```python
target(name = "test_run", driver = "bash", entrypoint = True, labels = ["dev"],
    doc = "Run test",
    params = {"test": heph.core.param(), "count": heph.core.param(default = "1")},
    run = 'go test -run "^(${param:test})$" -count ${param:count} .')
```

- heph substitutes `${param:<name>}` after the provider returns the target. It
  does this for every provider, and only in a driver option that takes deferred
  values, such as `run` and `env` of `exec`/`bash`. Anywhere else (a dep, an
  output, a label, `transitive`) it is refused. So a value never chooses an edge,
  an output or a runner.
- A target takes only the address arguments that it is known to take: the params
  it declares, and its **provider's address args**. A target that declares no
  params takes only its provider's args. The provider of a BUILD target declares
  none, so a BUILD target with no params takes no argument at all: `//p:t@x=1`
  is refused at `get`, and so is a `heph run --param` on it.
- heph never looks for params in the config of a target that declares none. So
  its `${param:…}` text stays as it is, such as bash's `${param:offset}`.
- A provider's address args are the keys that say *which* of its targets an
  address means. The provider's own `get` reads them, and a caller does not bind
  them. The provider declares them once (`Provider::address_args`), and heph
  reads them when it registers the provider. A loaded plugin gives them over the
  plugin protocol. The providers that have some are:
  - plugin-go: `v`, `vp`, `race`, `debug`, `os`, `arch`, `go`, `goos`, `goarch`,
    `mod`, `var`, `tool`, `runner`;
  - fs: `f`, `p`, `e`;
  - query: `expr`, `_base`, `exclude_provider`, `_origin`;
  - oci: `builder`.
- A provider may also list one target with an arg of its own
  (`TargetMeta::listed_args`). That target takes the arg too.
- Any other argument is refused with a typed error (`ParamError::UndeclaredArg`).
  The message names what the target does take, its params and its provider's
  args, or says that it takes none:

  ```
  //p:t@x=1: `x` is not an arg of this target; it takes no args
  ```

  Its hints say how to address the target without the arg, and how to
  declare it as a param.
- A provider can list an address whose target refuses its args. An example is
  plugin-go's `//lib:build@v=host,vp=""` when a BUILD target named `build`
  answers first. Such an address does not resolve:
  - a selection (`//...`, a label) skips it, like a listing that no provider
    answers;
  - a command that names the address itself fails;
  - `heph validate` reports the listing, whether or not the listing carries
    facts, and names the provider whose target answered it.
- To read an argument, a target declares it as a param and reads it as
  `${param:<name>}`. No driver reads the address's args itself. For example, an
  `http_fetch` url that varies per platform is `url = "…/tool_${param:goos}"`
  with `params = {"goos": heph.core.param()}`. `@goos` is then required (the bare
  address is a family), and any other argument is refused. `http_fetch` fetches
  a url with `{goos}` in it as written. "Upgrading" says how to change a target
  that relies on that form.
- A value is 1 to 65,536 bytes, with no `"`, no control or format character,
  no `${`, and no leading `-`. The same rule holds for an address argument, a
  default, a `--param` value and a value that a match binds.

Bind a param in the address (`//db:test_run@test=TestA`) or with `heph run
--param test=TestA //db:test_run`, which needs no quoting. A target with a
required param is a **family**. Every multi-target selection skips it and
counts it in its summary. A command that names it without the value fails, with
a hint that says how to give one. [`CLI.md`](CLI.md#--param) has both in full.

### `attach`

Paths are relative to the directory of the declaring package and stay inside it:
no `..`, no absolute path, no `\`, no trailing `/`. Globs are wax globs, as
`heph.fs.glob` takes them: `*` stops at `/`, `**` does not. Matching is
case-sensitive on every OS, and uses the name on disk. A plain string is
always a path or a glob, never `path:line`.

| Entry | Rows for a file it matches |
| --- | --- |
| `"charge_test.go"`, `"migrations/*.sql"`, `"**/*.test.ts"` | one `file` row, for the target's own address |
| `heph.core.attach("fixtures.yaml", line = 12)` | one `line` row at line 12 (one literal file, no glob) |
| `heph.core.attach(files, pattern = r"…")` | one `symbol` row per matching line, for the target's own address |
| `heph.core.attach(files, pattern = r"…", bind = {...})` | one `symbol` row per matching line, for the address with each bound param set from the match |
| `heph.core.attach(files, bind = {"p": "{file}"})` | one `file` row per file, its address bound |

A **pattern** is a Rust `regex`. heph matches it against each line on its own (no
multi-line mode). It has at most one capture group: the symbol. A pattern that
does not compile is refused when the BUILD file is evaluated.

Every later heph accepts a glob or a pattern that heph accepts today, with the
same meaning. The tests `patterns_keep_their_meaning` and
`regexes_keep_their_meaning` hold this.

**Bind templates.** Every key of `bind` is a declared param. Its value is a
template:

| Placeholder | Value |
| --- | --- |
| `{file}` | the file's on-disk path, relative to the declaring package |
| `{symbol}` | this match's capture |
| `{symbols}` | every capture in the file, in file order, deduplicated, joined with `\|`. Go's `-test.run` and the `-t` of vitest and jest all take this alternation. It gives one `file` row |
| `{symbol\|re}`, `{symbols\|re}` | the same, each capture regex-escaped |
| `{{`, `}}` | a literal brace |

There is no `{line}`: a line number never reaches an address or a hash.

### Endpoints

An entrypoint that serves a debugger declares a named **endpoint** for it.
The client picks the port. heph puts the address into the command, and takes no
part in the connection.

```python
target(name = "parser_test_debug", driver = "bash", entrypoint = True,
    deps = {"test_bin": "//parser:test_bin"},
    params = {"test": heph.core.param()},
    endpoints = {
        "debug": heph.core.endpoint(
            protocol = "gdb-remote",        # [a-z0-9-]{1,32}, never read by heph
            port = 1234,                    # the default when the client gives none
            program = "//parser:test_bin",  # optional: a dep with one output file
        ),
    },
    run = 'gdbserver ${endpoint:debug} "$SRC_test_bin" --exact ${param:test}')
```

| Part | Rule |
| --- | --- |
| name | `[a-z][a-z0-9_]{0,31}`. At most 8 endpoints per target, with distinct default ports. A client acts on the protocol, never on the name: `debug` is a convention. |
| `protocol` | `[a-z0-9-]{1,32}`. heph checks its shape and nothing else. The table in "Protocol labels" gives its meaning. |
| `port` | The default, 1 to 65535. A client or `heph run --endpoint <name>=<port>` overrides it for one run. |
| `program` | Optional: a dep of the target with a single output file. `--prepare` reports its staged path in the invocation's sandbox. |
| `${endpoint:<name>}` | Renders `127.0.0.1:<port>` when the run starts. It works only in the fields that take deferred values (`run` and `env` of `exec`/`bash`). heph reads it as an endpoint only when the argument is a well-formed endpoint name: `${endpoint:-x}` and `${endpoint:0:3}` stay shell text. |

There are four rules. heph refuses a target that breaks one when it reads the
target:

- Only an entrypoint declares endpoints.
- Every declared endpoint is referenced by a `${endpoint:<name>}` in the
  command, and every reference names a declared endpoint.
- `${endpoint:…}` is refused in the config of a target that is not an
  entrypoint, template `vars` and doc-like strings included. There is no escape.
  A `bash` script that means the shell's `${endpoint:…}` substring expansion must
  rename its variable.
- `${endpoint:…}` is refused in a credential declaration.

**What heph never does.** It never binds, probes or proxies the port. The
target binds it, and a port already in use fails at the debugger's own bind.
The client must find out whether the debugger is ready. A probe from heph
could use up the single session that some servers accept.

**What a client does** on a **Debug test** row:

1. It picks a free port for **every** endpoint on the row, not only the one it
   attaches to. So two runs at once never fall back to the same default. If the
   client knows more than one label of the row, it offers a picker. It also
   picks a fresh invocation ID.
2. It runs the row's `argv` plus `--endpoint <name>=<port>` for each endpoint
   and `--invocation <ID> --prepare --json`, all before any `--`. The build's
   progress and failures show here, before a debug session starts. The answer
   is a `PrepareEntry` ([`JSON_OUTPUT.md`](JSON_OUTPUT.md#heph-run---prepare)).
3. It runs the same argv without `--prepare`, in a terminal. Every build step
   is a cache hit, so the target starts at once.
4. It looks up the endpoint's protocol in its own table, and waits for the port
   by the label's probe rule (see "Protocol labels"). Then it fills in the attach
   configuration from step 2 (address, `source_map`, `program`) and attaches.
   It stops waiting when the run from step 3 exits. It then retries from step 1,
   and the exit says how:
   - exit 1 with `is in use by a live invocation` on stderr: the ID is taken.
     It retries with a fresh ID.
   - any other exit before the port is ready: the port was taken or the
     debugger failed to start. It retries with new ports and a new ID.

   After a few retries it stops, and shows the run's log (its stderr) to the
   user.

From a terminal or an agent, the default port or any port of your own works.
`--endpoint` is optional, and `heph inspect file` prints `(debug: delve on port 2345)`
after the command. A client that does not know a label shows the plain address
and no Debug button.

### Protocol labels

The label is a contract between the side that declares an endpoint (plugin-go, a
BUILD file) and the side that connects (an editor extension, a person, an agent).
heph core never reads it. **A label's rules never change in place. A changed
rule is a new label.** A label says how to attach to one debugger, so there is no
generic `dap`. A DAP server that needs its own arguments gets its own label.

| Label | Server the target starts | What it speaks | May a client probe? |
| --- | --- | --- | --- |
| `delve` | `dlv --headless --accept-multiclient` | delve's JSON-RPC, and DAP on the same listener | Yes. It is a rule of the label that the server runs with `--accept-multiclient`, which plugin-go passes |
| `v8-inspector` | `node --inspect-brk`, `deno --inspect-brk` | Chrome DevTools Protocol over WebSocket | Yes |
| `bun-inspector` | `bun --inspect-wait` | WebKit Inspector Protocol over WebSocket | Yes |
| `gdb-remote` | `gdbserver`; Apple's `debugserver` on macOS | GDB Remote Serial Protocol | No |
| `debugpy` | `python -m debugpy --listen` | DAP | Yes |

A probe connects and closes, to learn whether the port is ready. `gdbserver` and
`debugserver` serve one session, and a probe uses it up. A client of a
`gdb-remote` endpoint checks that the port is listening without connecting to
it, for example with `lsof` or `/proc/net/tcp`.

Rules per label:

- **`delve`** (Go). The test does not start until a client attaches: dlv halts
  it at entry. The clients attach like this:
  - VS Code's Go extension:
    `{"type": "go", "request": "attach", "mode": "remote", "host": "127.0.0.1", "port": P}`;
  - GoLand: a *Go Remote* configuration;
  - a terminal: `dlv connect 127.0.0.1:P`.
- **`v8-inspector`** (JavaScript and TypeScript on Node or Deno). Run it as
  `node --inspect-brk=${endpoint:debug} dist/server.js`. `--inspect-brk` stops
  at the first line until a client attaches. The clients attach like this:
  - VS Code's js-debug:
    `{"type": "node", "request": "attach", "address": "127.0.0.1", "port": P}`;
  - a terminal: `node inspect 127.0.0.1:P`.
- **`bun-inspector`** (Bun). Bun picks a random WebSocket path unless one is
  given, and a client cannot guess it. So the label fixes the path to `/heph`.
  Run `bun --inspect-wait=${endpoint:debug}/heph test api.test.ts`, and the
  client connects to `ws://127.0.0.1:P/heph`. There is no command-line client.
- **`gdb-remote`** (Rust, C, C++, Zig). gdbserver halts the program at entry
  and serves one session. On macOS the server is Apple's `debugserver
  127.0.0.1:P <binary>`, because gdbserver does not run there and `lldb-server`
  has no gdbserver mode on macOS. The label and every client stay the same.
  `debugserver` needs Developer Mode, or `DevToolsSecurity -enable`, once per
  machine. The clients are:
  - CodeLLDB: `"request": "custom"` with `gdb-remote 127.0.0.1:P` in
    `processCreateCommands`;
  - `lldb-dap`;
  - the C/C++ extension: `miDebuggerServerAddress`;
  - RustRover and CLion: *Remote Debug*;
  - a terminal: `gdb -ex 'target remote 127.0.0.1:P'` or
    `lldb -o 'gdb-remote 127.0.0.1:P'`.
- **`debugpy`** (Python). Run it as `python -m debugpy --listen
  ${endpoint:debug} --wait-for-client -m pytest …`. VS Code's Python Debugger
  attaches with `{"type": "debugpy", "request": "attach", "connect": {"host":
  "127.0.0.1", "port": P}}`. debugpy has no command-line client, so an agent
  needs a DAP client of its own. PyCharm cannot attach to it: PyCharm listens and
  the program connects to it, and heph does not support that direction.

With every label, the target listens and the client connects, never the other way
round.

### Source maps

`--prepare` gives each endpoint a `source_map`. It always has two entries, in
this order:

| Origin | `from` → `to` | Use |
| --- | --- | --- |
| `relative` | `""` → the workspace root | the workspace-relative paths in the debug info of a compiled output |
| `invocation` | the invocation's sandbox workspace → the workspace root | the absolute paths that an interpreter in the sandbox reports |

Each client has its own setting for them:

| Label | Spelling |
| --- | --- |
| `delve` | the Go extension's `substitutePath`, or delve's `substitute-path` |
| `gdb-remote` | lldb's `target.source-map`; gdb's `directory` and `set substitute-path` |
| `v8-inspector`, `bun-inspector` | js-debug's `localRoot` and `remoteRoot` |
| `debugpy` | `pathMappings` |

**A compiled output names its files relative to the workspace.** The build
rule strips the prefix of its sandbox: with Go's `-trimpath`, rustc's
`--remap-path-prefix=<sandbox ws>=` or cc's `-ffile-prefix-map=<sandbox ws>=.`.
plugin-go does this for the targets it builds.

- A rule takes the prefix at run time, from the real path of the run's sandbox,
  and never writes it into config. A host path in config is a host path in the
  def hash, and two machines would get two keys for one target.
- This is the general reproducibility rule of heph. It is also why you can debug
  a binary from the remote cache on any host.
- heph does not check it. If a rule breaks it, the debugger shows unmapped
  frames, but the build is never wrong.

**A file that exists only in the invocation sandbox shows unmapped.** A
generated file that was never written back maps to a path that does not exist
in your workspace.

**A debug server that outlives a killed heph keeps its port** until it exits.
The next run on that port fails at its own bind, and the client picks another.

## What a row means

**Ranges are approximate.** heph does not parse the language. The range of a
`symbol` row goes from its line to the line before the same entry's next match,
or to the end of the file. `heph inspect file F:LINE` keeps the rows whose range
holds LINE, plus every `file` row. So a line above the first match gets the file
rows only. The range is for display. What runs is the address, and only the
address.

**A row may name a file the target does not read.** An `attach` entry never
adds an input. heph still offers a glob row for a new, unsaved `_test.go`, though
the target runs against what its own declaration reads. For Go, a test that the
binary does not contain fails the run instead of passing it (see "Go").

**A lens pass is not a CI pass.** Most attached targets that bind a value are
entrypoints ([`ENTRYPOINTS.md`](ENTRYPOINTS.md)): they run in your terminal,
with your environment, uncached. A lens can pass where the cached target that CI
runs fails. So heph shows which kind a row is:

- Every row says it (`"entrypoint": true, "cached": false` in the JSON).
- `--explain` says it in words, and lists the cached targets attached to this
  file (what CI runs).
- The doc of each entrypoint of plugin-go ends with "Runs in your environment,
  uncached; CI runs `:test`."

The command of a row for a cacheable target has `--force`. So a click on
unchanged code runs the target instead of replaying a cache hit.

## `heph inspect file`

```console
$ heph inspect file go/payments/charge_test.go
go/payments/charge_test.go — 6 targets
  file  Test package            heph run --force //go/payments:test@v=host
  file  Run this file's tests   heph run '//go/payments:test_file@test="TestCharge|TestChargeDeclined",v=host'
  12    Run test                heph run //go/payments:test_run@test=TestCharge,v=host
  12    Debug test              heph run //go/payments:test_debug@test=TestCharge,v=host    (debug: delve on port 2345)
  31    Run test                heph run //go/payments:test_run@test=TestChargeDeclined,v=host
  31    Debug test              heph run //go/payments:test_debug@test=TestChargeDeclined,v=host    (debug: delve on port 2345)
```

- The path is absolute, or relative to the current directory. It must be a
  file inside the workspace. A path outside the workspace, a directory or a
  missing file exits 1.
- `PATH:N` keeps the rows whose range holds line N, and drops the header. The
  suffix is a line only when everything after the last `:` is digits. `:0` is
  refused.
- heph quotes each command, so you can paste it into a shell.
- When there is no row, the command exits 0. It prints one line that says how many
  targets nearby have attach entries, and names `--explain`.
- `--explain` adds:
  - the packages it consulted: the file's own, then each parent up to the root;
  - each target with attach entries there, and why it did or did not attach;
  - the match count of each pattern;
  - when rows run entrypoints, the cached targets attached to this file (what CI
    runs), or `no cached target is attached to this file`. heph knows no link
    between an entrypoint and the target that CI runs for it. So these are the
    file's cached targets, and they do not reproduce one row.
- The text of `--explain` names a package as an address does (`//p`, and `//` for
  the root). The JSON's `explain.owners` holds package paths without the `//`
  (`"p"`, and `""` for the root).
- The counts of `--explain` are a pattern's matches and the rows of an `attached`
  target. They are over the whole file: `PATH:N` filters the rows, never the
  counts.
- A client cannot name a file whose name is not UTF-8, so nothing attaches to
  it. `--explain` lists such files of the directory in which it looked up the
  file's name. In the JSON they are `explain.non_utf8_names`, relative to the
  root, with each invalid byte written `\xNN`.
- Two entries of one directory can differ only in case. A path spelled exactly
  as one of them then resolves to it. Any other spelling is ambiguous and
  resolves to no file. On a case-insensitive filesystem such a pair cannot
  exist.

| `--explain` reason | Meaning |
| --- | --- |
| `attached` | it gave rows (their count before the line filter) |
| `glob_no_match` | none of its entries' files match this file |
| `pattern_zero_matches` | a pattern entry's files match, its pattern matches no line |
| `no_attach_entries` | heph resolved it to learn its entries, and it has none |
| `facts_unknown_cap` | its provider did not list which files it attaches to, and heph had already resolved as many targets as it may to find out |
| `get_failed` | it did not resolve |
| `not_found` | it was listed, but resolving it (or, for a family, its first row) answered that it does not exist. A listing is only a set of candidates, so this is not a skip |

**Skips.** heph always reports the rows it could not produce. Each gets one
`skipped (<code>): …` line on stderr, or an entry in the `skipped` list under
`--json`. The answer still has every other row.

| Code | Why |
| --- | --- |
| `value_unaddressable` | a match bound a value that the param rules refuse (a leading `-`, a `"`). The row is left out |
| `file_too_large` | the file is over 8 MiB: no pattern rows |
| `binary` | a NUL byte in the first 8 KiB: no pattern rows |
| `line_too_long` | the file has lines over 4 KiB. heph does not match them, and matches the rest |
| `matches_truncated` | over 10,000 matches: the first 10,000 are kept |
| `pattern_too_large` | a pattern compiles over 1 MiB |
| `pattern_invalid` | a pattern that does not compile (a plugin's; a BUILD file refuses it at evaluation) |
| `list_failed` | a package consulted did not list (a BUILD file that does not evaluate) |
| `get_failed` | a candidate target did not resolve |
| `facts_unknown_cap` | over 256 targets had to be resolved to learn their entries |
| `rows_truncated` | all targets together have over 10,000 rows: the first 10,000 are kept, and `--explain` still counts every target's rows. This cap exists because `matches_truncated` caps the matches of each target, not their sum |

`heph inspect file --json` prints `{file, line, rows, skipped, with_entries,
explain}`. A refused path prints `null` and exits 1.
[`JSON_OUTPUT.md`](JSON_OUTPUT.md) has the stability rules.

A row has these fields and no others:

- `addr`;
- `target`: `{package, name, args}`;
- `title` and `doc`;
- `at`: `{kind, line, end_line, symbol}`, where `kind` is one of `file`, `line`,
  `symbol`;
- `argv`: ready to exec, where `argv[0]` is the heph that answered;
- `cwd`: the workspace root;
- `entrypoint` and `cached`;
- `endpoints`: `[{name, protocol, port}]`, sorted by name, where `port` is the
  declared default.

`heph/fileTargets` returns the same row, and a lens has it as its argument
([`LSP.md`](LSP.md)). Lines are 1-based, and an unset field is `null`, never
missing.

A row splits the target's `doc` in two. `title` is its first line, or the
target's name when it has no doc. The row's `doc` is the **body** alone, the
lines after the title. It is `null` when there are none, as with a one-line doc.
`heph query` and `heph inspect spec` print the same doc as `{title, body}`.

`heph query` prints the same declarations as opt-in fields, outside its
default set:

```sh
heph query --fields addr,doc,params -e 'label(test-entrypoint)'
heph query --fields addr,attach,endpoints //go/payments:test_debug@v=host
```

**What a long-lived process keeps.** The LSP and every other caller share
one engine's caches, each bounded:

| Cache | Bound |
| --- | --- |
| the listings, metadata and entrypoint flags of owner packages | 256 packages, by count and not by size: the entry of one package holds all of its targets, however many it has |
| compiled patterns | 64 |
| compiled pattern sets | 64 |
| scans | 16 MiB, at most 4,096 scans |

## Go

plugin-go declares all of these targets, and a Go workspace writes nothing. Each
package with tests has:

| Target | Kind | Lens |
| --- | --- | --- |
| `test` | cached: what CI runs | "Test package" on every file in `TestGoFiles` |
| `test_run` | family, entrypoint | "Run test" on each test function: `@test=<name>` |
| `test_file` | family, entrypoint | "Run this file's tests" on the file: `@test=<a\|b\|c>` |
| `test_debug` | family, entrypoint, endpoint `debug` (`delve`) | "Debug test" on each test function, delve on port 2345 by default |
| `bench_run` | family, entrypoint | "Run benchmark" on each benchmark function: `@bench=<name>` |
| `xtest`, `xtest_run`, `xtest_file`, `xtest_debug`, `xbench_run` | the same | the same, over `XTestGoFiles` (the external `_test` package) |

The families have the `test-entrypoint` and `go-test-entrypoint` labels. They
never have `test`, which is the label of the cached suite only.

- **Flags.** A test family runs the package's test binary with
  `-test.run '^(?:<test>)$'`. `bench_run` runs it with `-test.run '^$'
  -test.bench '^(?:<bench>)$' -test.benchmem`, so the one benchmark runs and no
  test does. A benchmark has no debug family.
- **Deps and env.** They come from the same place as those of `:test`. heph
  merges `runtime_env` into the env and drops `pass_env`, because an entrypoint
  already has your environment.
- **Debugging.** `test_debug` runs the binary under delve, headless with
  `--listen=${endpoint:debug}`. Attach with your editor or `dlv connect`. A Go
  binary is built with `-trimpath`, so the `relative` source-map entry maps its
  files (see "Source maps").

**delve is a target you provide.** heph ships no delve. The go plugin's `dlv`
option names a target whose single output is the `dlv` executable. The workspace
may build it in any way (a Go `tool` module, Nix, a devenv runner, …).
`test_debug` runs it as `${src:<that target>}`. So heph builds it when a debug
run starts, never for `:test`, a listing or a query:

```yaml
plugins:
  - path: ~/.heph/plugins/go/plugin-go.json
    options:
      gotool: "1.26.4"
      dlv: "//tools:dlv"
```

delve must support the Go version that the tests build with. There are two easy
ways to name one:

- **The `dlv` already on `PATH`** (from Nix, devenv, `go install`, …), which is
  the simplest: `dlv: "//@heph/bin:dlv"`, heph's host-binary target. heph's own
  tests do this with devenv's delve.
- **Built with plugin-go itself.** Make a Go module, say `tools/dlv/`, whose
  `go.mod` has `tool github.com/go-delve/delve/cmd/dlv`, with its `go.sum`. Then
  set `dlv:
  "//tools/dlv/@heph/go/thirdparty/github.com/go-delve/delve@<version>/cmd/dlv:build"`.

An option that is not an absolute address is refused when the config loads.

When the option is not set, `test_debug` and `xtest_debug` are still listed and
still resolve. They keep their lens and their `heph inspect file` row, but
declare no `debug` endpoint, because nothing would listen on it. So an editor
offers the row as a plain run, not as a Debug attach. Running one fails with exit
1 before anything is built, and the message shows the option to set.

**The binary delve runs keeps its debug info.** `test_debug` runs the debug tree
of the variant, built as `dlv test` builds:

- Every compile, the standard library's included, takes exactly `-N -l` in place
  of the variant's `gcflags`.
- The test link takes the variant's `ldflags` followed by `-s=false -w=false`. So
  you can debug a variant that strips the binaries it ships.

Every other build, such as `:test` or a binary (`:build`), takes the variant's
flags as written.

**A filter that matches no test fails.** The testmain that heph generates exits 1
with

```
heph: -test.run "<pattern>" matched no test in <import path>; heph inspect file <file> lists its tests
```

when `-test.run` matches none of its tests. So a stale lens, a renamed test or a
lens in the wrong place (see "The pattern" below) fails instead of passing.

The testmain checks `-test.run` whenever it is given, whatever `-test.bench`
says, unless it is exactly `^$`. That value selects no test on purpose, and turns
on bench mode. `bench_run` uses it (`-test.run '^$' -test.bench
'^(?:<bench>)$'`), and so does `go test` with `-run '^$' -bench .`.

The testmain checks `-test.bench` only in bench mode, and only when it is not
empty: an empty one runs no benchmark. A pattern that matches none of the
binary's benchmarks exits 1 with

```
heph: -test.bench "<pattern>" matched no benchmark in <import path>; heph inspect file <file> lists its benchmarks
```

For example, in a package with no benchmark:

- `heph run //pkg:test_run@test=TestA -- -test.bench .` runs `TestA`, and fails
  when `TestA` is gone.
- `-test.run '^$' -test.bench .` fails.

The testmain never checks a `-test.bench` without `-test.run '^$'`.

`testing` does the matching. The check runs after it, on a run that passed:

- Each test, example, fuzz target and benchmark in the generated testmain marks
  that `testing` called it. When the run is over, the testmain reads the flags as
  `testing` parsed them.
- The check fails when nothing of that kind ran. So it agrees with `testing` on
  everything a pattern can do. A bare `-test.bench 'BenchmarkA/sub'` passes when
  `BenchmarkA` exists, because `testing` runs `BenchmarkA` to look for `sub`.
- The run comes first. If `-test.run` matches nothing, the benchmarks that a
  `-test.bench` beside it selects still run before the exit 1.
- There is no check under `-test.list` or `-test.fuzz`, which pick their own
  targets. There is none under `-test.skip` either, which can leave nothing to
  run on purpose.

With a `TestMain`, the check runs once it returns, on the code that `m.Run()`
left. **A `TestMain` that calls `os.Exit(m.Run())` itself exits before the
check.** Its package then keeps Go's behaviour: a filter that matches nothing
passes. To get the check, return from `TestMain` instead. Go exits with the code
of `m.Run()` either way.

**The pattern** that finds a test function is
`^func ((?:Test|Fuzz)(?:[A-Z0-9_]\w*)?)\(\s*\w+\s+\*testing\.[TF]\)`. It is a
line regex, so it only approximates the scan of the testmain generator. They
differ here:

| Source | Pattern | Testmain | Effect |
| --- | --- | --- | --- |
| `func TestX(*testing.T)` (unnamed param) | no match | a test | no lens |
| `func TestX (t *testing.T)` (space before `(`) | no match | a test | no lens |
| `func TestX(t *T)` (dot import of `testing`) | no match | a test | no lens |
| `func TestX(t *testing.TB)` | no match | a test | no lens |
| `func TestX(t *testing.T,` then more params on the next lines | no match | a test | no lens |
| a non-ASCII name (`TestÉté`) | no match | a test | no lens |
| `func TestX(f *testing.F)`, `func FuzzX(t *testing.T)` | a match | not a test | a lens that fails (no-match exit) |
| a test signature inside a multi-line `/* … */` or raw string | a match | not a test | a lens that fails |

A benchmark has its own pattern,
`^func (Benchmark(?:[A-Z0-9_]\w*)?)\(\s*\w+\s+\*testing\.B\)`, with the same
kinds of difference. The no-match exit covers it in the same way. A `bench_run`
fails, instead of running nothing and passing, when its benchmark is gone or its
lens is in the wrong place.

**Known limits.**

- **testify suites.** The `TestX` methods of a suite run through another function
  (`suite.Run`). One line regex cannot connect that function to them, so they get
  no lens of their own. Run the suite's `Test…` function, or `:test`.
- **Nesting.** A line regex cannot see nesting, so subtests (`t.Run("case", …)`)
  get no lens. The same holds for other languages: a pytest method inside a class
  gets a node id without its class.
- **No sub-test or sub-benchmark through a family.** The families wrap the
  value as `^(?:<value>)$`. Inside that group, a `/` is not the level separator
  on which `testing` splits. So `test_run@test=TestA/sub` and
  `bench_run@bench=BenchmarkA/sub` match no top-level test or benchmark: nothing
  runs, and the no-match check fails the run. An alternation works
  (`bench=BenchmarkA|BenchmarkB` runs both). To select a sub-test, pass the
  pattern yourself: `heph run //pkg:test_run@test=TestA -- -test.run
  'TestA/sub'` (the last `-test.run` wins).
- **macOS.** delve debugs through Apple's `debugserver`, from the Xcode Command
  Line Tools. This is a host tool that heph does not pin. Without it,
  `test_debug` fails. Install it with `xcode-select --install`. On Linux the
  configured delve is enough.
  - When the debug run starts, a launcher finds the `debugserver` and gives it to
    delve as `DELVE_DEBUGSERVER_PATH`. If you set that variable yourself, your
    value wins.
  - The launcher asks `xcode-select -p` with `DEVELOPER_DIR` removed, then tries
    the Command Line Tools. A devenv (nix) shell sets `DEVELOPER_DIR` to nix's
    Apple SDK, which has no `debugserver`. delve would then fall back to nix's
    `lldb-server`, which cannot attach.
  - Only this lookup ignores `DEVELOPER_DIR`. delve and the test binary still see
    it.
- **A killed debug run.** A delve that outlives a killed heph keeps its port
  until it exits, and the next run on that port fails at its own bind (see
  "Source maps"). An entrypoint with `workdir = "sandbox"` (every Go family) runs
  in an invocation sandbox, which heph removes when it exits. A heph killed with
  SIGKILL cannot remove it. The sandbox then stays until the same address runs
  again or `heph tool gc` sweeps it.

## Upgrading

The repository keeps no release notes file. A workspace notices these changes
when it upgrades to strict address args and the Go no-match check:

- **`http_fetch` no longer fills `{arg}` in a url from the address.** In older
  versions, a url such as `…/tool_{goos}` took `goos` from
  `//p:tool@goos=linux`. No driver reads the args of an address now (see
  "Params"), so the old form fails in two ways:
  - `//p:tool@goos=linux` is refused at `get` (`` `goos` is not an arg of this
    target ``);
  - the bare `//p:tool` fetches the url with `{goos}` in it, as written.

  Declare the arg as a param and read it as `${param:<name>}`. `url` takes it, as
  it takes `${read://…}`:

  ```python
  target(name = "tool", driver = "http_fetch",
      url = "https://example.com/v1/tool_${param:goos}_${param:goarch}",
      params = {"goos": heph.core.param(), "goarch": heph.core.param()})
  ```

  Callers keep their addresses (`//p:tool@goos=linux,goarch=amd64`). The target
  keeps its def hash and its cache, because the url becomes the same string that
  the old form rendered. A param without a default is required, so the bare
  address becomes a family, which a selection skips. To keep the bare address
  buildable, give the param a default: `heph.core.param(default = "…")`.
- **Every Go test misses the cache once.** The format of the generated testmain
  went from version 1 to 4, which adds the no-match check. That version is in the
  testmain's def hash. So the first build after the upgrade regenerates every
  package's testmain and reruns its tests.
- **A Go test filter that matches nothing exits 1.** Two filters fail that passed
  in older versions after running nothing: a `-test.run` that matches none of the
  package's tests, and in bench mode a `-test.bench` that matches none of its
  benchmarks (`bench_run`). The message is in "A filter that matches no test
  fails" above. So a stale lens, a renamed test or a script with a `-test.run`
  for a test that no longer exists now fails. Fix the name, or pass
  `-test.run '^$'` to run no test on purpose.
