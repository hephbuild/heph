# Attached targets: `doc`, `params`, `attach` and `endpoints`

A target can say what it is for and where it belongs, so an editor can put a
**Run** or **Debug** lens on the right line and an agent can ask "how do I
test this file?" and get a command back:

- `doc`: a title and a body, shown on a lens, a hover, a completion;
- `params`: named values the target reads as `${param:<name>}`. A param with
  no default makes the target a **family**, one target per value;
- `attach`: the files, lines and pattern matches the target sits on, and
  which param values a match binds;
- `endpoints`: the named ports an entrypoint serves a debugger on, each with a
  protocol label a client acts on.

`heph inspect file` and the editor's lenses (`heph tool build-lsp`, see
[`LSP.md`](LSP.md)) both answer from one resolver, `Engine::file_targets`, so
the two cannot disagree on the same file. A target's four fields are also
`heph query --fields addr,doc,params,attach,endpoints`'s opt-in fields, and
`heph inspect spec` prints them beside `spec` (as top-level `doc`, `params`,
`attach`, `endpoints`), in the same shape.

**None of these four reaches any hash.** They are carried beside the target's
spec, never in it, so no driver receives them and no def hash, input hash or
cache key moves when a doc, an attach entry or an endpoint changes. A param's
*value* does reach the def hash: it is substituted into the config before the
driver parses it, and `//p:t@test=A` and `//p:t@test=B` are two targets.
The exception is the `exec`/`bash` driver's `runtime_env`: a param is
substituted there too, but `runtime_env` is kept out of the def hash under
its own contract, that it must not affect the target's output. A param used
only in `runtime_env` does not move the hash, so changing its default keeps
the bare address's hash, and the cache entry. An endpoint's port is never a
param: the def hash covers the literal `${endpoint:<name>}` text, and the port
is known only when the run starts.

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
| `doc` | string | Dedented like Python's `inspect.cleandoc`. The title is the first non-empty line, the body what follows it. Normalized with a warning, never refused: a leading Markdown heading marker is stripped, the title is cut at 120 chars, the whole doc at 16 KiB. With no `doc`, the title is the target's name. |
| `params` | `dict[str, heph.core.param()]` | Names are `[a-z][a-z0-9_]{0,31}`, at most 8 per target. `heph.core.param()` is required; `heph.core.param(default = "…")` is optional. A name may not be an argument the target's provider lists it with (plugin-go's `v`). |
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

- `${param:<name>}` is substituted by heph after the target is read, for
  every provider, and only in a driver option that takes deferred values
  (`run` and `env` of `exec`/`bash`). Anywhere else (a dep, an output, a
  label, `transitive`) it is refused, so a value never chooses an edge, an
  output or a runner.
- Every address argument, on every target, is one the target is known to
  take: a param it declares, or one of its **provider's address args**. A
  target that declares no params takes only its provider's args, and a BUILD
  target, whose provider declares none, takes no argument at all:
  `//p:t@x=1` on a param-less `target()` is refused at `get`, and so is a
  `heph run --param` on it. A target with no params is never walked, so its
  `${param:…}` text is left alone (bash's `${param:offset}` survives).
- A provider's address args are the keys that name *which* of its targets an
  address means, read by its own `get` rather than bound by a caller. The
  provider declares them once (`Provider::address_args`, read when it is
  registered; a cdylib answers it across the ABI): plugin-go's `debug`,
  `race`, `v`, `vp` (a package target's variant); fs's `f`, `p`, `e`;
  query's `expr`, `_base`, `exclude_provider`, `_origin`; oci's `builder`.
- A target can name its own address args instead, in its meta
  (`TargetMeta::address_args`), when a provider's targets read different
  ones: the list then replaces the provider's for that target alone, so one
  target's args are never accepted on another. It names them in full: one
  place says what a target takes. A param may not share a name with one, and
  a bind may not set one; `TargetMeta::check` refuses both. plugin-go's package targets
  take the provider's list; its other targets name their own: the toolchain
  download's `os`, `arch`; the build cache's `go`, `goos`, `goarch`, `mod`,
  `var`; the toolchain probe's `tool`, `runner`; none on the rest.
- A provider can also refuse an arg itself, before building anything
  (`GetError::ArgRefused`, saying what the target takes and which of its
  params are required): plugin-go does for a package target, whose spec
  needs `go list`. Such a refusal is the provider's alone: heph asks the
  remaining providers, and the first that answers the address wins; when
  none does, heph reports the first refusal as its own check would, below
  (a cycle in a later provider still outranks it, and any other failure is
  reported as itself). A refusal of an arg the address does not carry, or
  of one the refusal says the target takes, is that provider's failure, not
  a refusal. heph's own check of an answered target against its
  list (its own or its provider's) is final, as it is for a provider-wide
  list: no later provider is asked. `heph tool gc` reclaims cache entries
  under an address refused either way, as it does one no provider knows.
- Anything else is refused, typed (`ParamError::UndeclaredArg`), and the
  message names what the target does take, its params and its provider's
  args, or says it takes none:

  ```
  //p:t@x=1: `x` is not an arg of this target; it takes no args
  ```

  Its hints say how to address the target without the arg and how to
  declare it as a param. A *listed* address whose target refuses its args
  (plugin-go's `//lib:build@v=host,vp=""` when a BUILD target named `build`
  answers first) is unresolvable: selections (`//...`, a label) skip it like
  a listing nobody answers, naming it outright still fails, and `heph
  validate` reports the listing, whether or not it carries facts, naming
  the provider whose target answered it.
- An argument a target reads is declared as a param, and read as
  `${param:<name>}`; no driver reads the address's args itself. An
  `http_fetch` url varying per platform is `url = "…/tool_${param:goos}"`
  with `params = {"goos": heph.core.param()}`: `@goos` is required (the bare
  address is a family) and any other argument is refused. `http_fetch` once
  rendered `{goos}` from the address itself; that form is gone, and a
  `{goos}` left in a url is fetched as written. Moving such a target onto
  the param keeps its def hash, since the url substitutes to the same
  string. plugin-go's `heph-govet` download is declared this way. Its
  `goos`/`goarch` are params, which the provider binds in every address it
  makes.
- A value is 1 to 65,536 bytes, with no `"`, no control or format character,
  no `${`, and no leading `-`. The same rule holds for an address argument, a
  default, a `--param` value and a value a match binds.

Bind a param in the address (`//db:test_run@test=TestA`) or with `heph run
--param test=TestA //db:test_run`, which needs no quoting. A target with a
required param is a **family**: every multi-target selection skips it and
counts it in its summary, and naming it without the value fails with a hint
saying how to give one. [`CLI.md`](CLI.md#--param) has both in full.

### `attach`

Paths are relative to the declaring package's directory and stay inside it:
no `..`, no absolute path, no `\`, no trailing `/`. Globs are wax globs, as
`heph.fs.glob` takes them: `*` stops at `/`, `**` does not. Matching is
case-sensitive on every OS, against the name on disk. A plain string is
always a path or a glob, never `path:line`.

| Entry | Rows for a file it matches |
| --- | --- |
| `"charge_test.go"`, `"migrations/*.sql"`, `"**/*.test.ts"` | one `file` row, for the target's own address |
| `heph.core.attach("fixtures.yaml", line = 12)` | one `line` row at line 12 (one literal file, no glob) |
| `heph.core.attach(files, pattern = r"…")` | one `symbol` row per matching line, for the target's own address |
| `heph.core.attach(files, pattern = r"…", bind = {...})` | one `symbol` row per matching line, for the address with each bound param set from the match |
| `heph.core.attach(files, bind = {"p": "{file}"})` | one `file` row per file, its address bound |

A **pattern** is a Rust `regex`, matched against each line on its own (no
multi-line mode), with at most one capture group: the symbol. A pattern that
does not compile is refused when the BUILD file is evaluated.

**Bind templates.** Every key of `bind` is a declared param; its value is a
template:

| Placeholder | Value |
| --- | --- |
| `{file}` | the file's on-disk path, relative to the declaring package |
| `{symbol}` | this match's capture |
| `{symbols}` | every capture in the file, in file order, deduplicated, joined with `\|`: an alternation Go's `-test.run`, vitest's and jest's `-t` all take. It yields one `file` row |
| `{symbol\|re}`, `{symbols\|re}` | the same, each capture regex-escaped |
| `{{`, `}}` | a literal brace |

There is no `{line}`: a line number never reaches an address or a hash.

### Endpoints

An entrypoint that serves a debugger declares a named **endpoint** for it.
The client picks the port. heph puts the address into the command, and stays
out of the connection.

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
| `protocol` | `[a-z0-9-]{1,32}`. heph checks its shape and nothing else; its meaning is the label table below. |
| `port` | The default, 1 to 65535. A client or `heph run --endpoint <name>=<port>` overrides it for one run. |
| `program` | Optional: a dep of the target with a single output file. `--prepare` reports its staged path in the invocation's sandbox. |
| `${endpoint:<name>}` | Renders `127.0.0.1:<port>` when the run starts. Only in the fields that take deferred values (`run` and `env` of `exec`/`bash`). Claimed only when the argument is a well-formed endpoint name: `${endpoint:-x}` and `${endpoint:0:3}` stay shell text. |

Four rules, each refused when the target is read:

- Only an entrypoint declares endpoints.
- Every declared endpoint is referenced by a `${endpoint:<name>}` in the
  command, and every reference names a declared endpoint.
- `${endpoint:…}` is refused in a non-entrypoint's config, template `vars`
  and doc-like strings included. There is no escape: a `bash` script that
  means the shell's `${endpoint:…}` substring expansion renames its variable.
- `${endpoint:…}` is refused in a credential declaration.

**What heph never does.** It never binds, probes or proxies the port. The
target binds it, and a port already in use fails at the debugger's own bind.
Whether the debugger is ready is the client's to find out. A probe from heph
could use up the single session some servers accept.

**What a client does** on a **Debug test** row:

1. It picks a free port for **every** endpoint on the row, not only the one it
   attaches to, so two runs at once never fall back to the same default. When
   the row has more than one label the client knows, it offers a picker. It
   picks a fresh invocation ID.
2. It runs the row's `argv` plus `--endpoint <name>=<port>` for each endpoint
   and `--invocation <ID> --prepare --json`, all before any `--`. The build's
   progress and failures show here, before a debug session starts. The answer
   is a `PrepareEntry` ([`JSON_OUTPUT.md`](JSON_OUTPUT.md#heph-run---prepare)).
3. It runs the same argv without `--prepare`, in a terminal. Every build step
   is a cache hit, so the target starts at once.
4. It looks up the endpoint's protocol in its own table and waits for the port
   by the label's probe rule (below). Then it fills in the attach
   configuration from step 2 (address, `source_map`, `program`) and attaches.
   It stops waiting when the run from step 3 exits, and retries from step 1
   by what the exit says:
   - exit 1 with `is in use by a live invocation` on stderr: the ID is taken.
     It retries with a fresh ID.
   - any other exit before the port is ready: the port was taken or the
     debugger failed to start. It retries with new ports and a new ID.

   After a few retries it stops and shows the run's log (its stderr) to the
   user, rather than retrying forever.

From a terminal or an agent, the default port or any port of your own works:
`--endpoint` is optional, and `heph inspect file` prints `(debug: delve on port 2345)`
after the command. A client that does not know a label shows the plain address
and no Debug button.

### Protocol labels

The label is a vocabulary shared by whoever declares an endpoint (plugin-go, a
BUILD file) and whoever connects (an editor extension, a person, an agent).
heph core never reads it. **A label's rules never change in place; a changed
rule is a new label.** A label names one debugger's attach, so there is no
generic `dap`: a DAP server that wants its own arguments gets its own label.

| Label | Server the target starts | What it speaks | May a client probe? |
| --- | --- | --- | --- |
| `delve` | `dlv --headless --accept-multiclient` | delve's JSON-RPC, and DAP on the same listener | Yes, as a rule of the label: the server must run with `--accept-multiclient`, which plugin-go passes |
| `v8-inspector` | `node --inspect-brk`, `deno --inspect-brk` | Chrome DevTools Protocol over WebSocket | Yes |
| `bun-inspector` | `bun --inspect-wait` | WebKit Inspector Protocol over WebSocket | Yes |
| `gdb-remote` | `gdbserver`; Apple's `debugserver` on macOS | GDB Remote Serial Protocol | No |
| `debugpy` | `python -m debugpy --listen` | DAP | Yes |

A probe is a connect and close, to learn the port is ready. `gdbserver` and
`debugserver` serve one session, and a probe uses it up. A client of a
`gdb-remote` endpoint checks that the port is listening without connecting to
it, for example with `lsof` or `/proc/net/tcp`.

Rules per label:

- **`delve`** (Go). The test does not start until a client attaches: dlv halts
  it at entry. VS Code's Go extension attaches with
  `{"type": "go", "request": "attach", "mode": "remote", "host": "127.0.0.1", "port": P}`,
  GoLand with a *Go Remote* configuration, a terminal with `dlv connect
  127.0.0.1:P`.
- **`v8-inspector`** (JavaScript and TypeScript on Node or Deno). Run it as
  `node --inspect-brk=${endpoint:debug} dist/server.js`; `--inspect-brk` holds
  the first line until a client attaches. VS Code's js-debug attaches with
  `{"type": "node", "request": "attach", "address": "127.0.0.1", "port": P}`; a
  terminal with `node inspect 127.0.0.1:P`.
- **`bun-inspector`** (Bun). Bun picks a random WebSocket path unless one is
  given, and a client cannot guess it. So the label fixes the path to
  `/heph`: run `bun --inspect-wait=${endpoint:debug}/heph test api.test.ts`,
  and the client connects to `ws://127.0.0.1:P/heph`. There is no
  command-line client (EO5).
- **`gdb-remote`** (Rust, C, C++, Zig). gdbserver halts the program at entry
  and serves one session. On macOS the server is Apple's `debugserver
  127.0.0.1:P <binary>`, since gdbserver does not run there and `lldb-server`
  has no gdbserver mode on macOS. The label and every client stay the same.
  `debugserver` needs Developer Mode, or `DevToolsSecurity -enable`, once per
  machine. Clients: CodeLLDB (`"request": "custom"` with `gdb-remote
  127.0.0.1:P` in `processCreateCommands`), `lldb-dap`, the C/C++ extension
  (`miDebuggerServerAddress`), RustRover and CLion (*Remote Debug*), or
  `gdb -ex 'target remote 127.0.0.1:P'` and `lldb -o 'gdb-remote
  127.0.0.1:P'` from a terminal.
- **`debugpy`** (Python). Run it as `python -m debugpy --listen
  ${endpoint:debug} --wait-for-client -m pytest …`. VS Code's Python Debugger
  attaches with `{"type": "debugpy", "request": "attach", "connect": {"host":
  "127.0.0.1", "port": P}}`. debugpy has no command-line client (EO5): an
  agent needs a DAP client of its own. PyCharm cannot attach to it, since
  PyCharm listens and the program dials it; that direction is not in v1.

No label dials out: the target always listens, and the client connects.

### Source maps

`--prepare` gives each endpoint a `source_map` of always two entries, in this
order:

| Origin | `from` → `to` | Use |
| --- | --- | --- |
| `relative` | `""` → the workspace root | the workspace-relative paths a compiled output's debug info carries |
| `invocation` | the invocation's sandbox workspace → the workspace root | the absolute paths an interpreter running in the sandbox reports |

Each client spells them its own way:

| Label | Spelling |
| --- | --- |
| `delve` | the Go extension's `substitutePath`, or delve's `substitute-path` |
| `gdb-remote` | lldb's `target.source-map`; gdb's `directory` and `set substitute-path` |
| `v8-inspector`, `bun-inspector` | js-debug's `localRoot` and `remoteRoot` |
| `debugpy` | `pathMappings` |

**A compiled output names its files relative to the workspace.** The build
rule strips its sandbox prefix: Go's `-trimpath`, rustc's
`--remap-path-prefix=<sandbox ws>=`, cc's `-ffile-prefix-map=<sandbox ws>=.`.
plugin-go does this for its own. The prefix is taken at run time from the path
the run's sandbox actually has, and never written into config: a host path in
config is a host path in the def hash, and two machines would get two keys for
one target. This is the reproducibility rule heph already has, and it is what
makes a binary from the remote cache debuggable on any host. heph does not
check it; a violation shows as unmapped frames, never as a wrong build.

**A file that exists only in the invocation sandbox shows unmapped.** A
generated file that was never written back maps to a path that does not exist
in your workspace.

**A debug server orphaned by a killed heph keeps its port** until it exits.
The next run on that port fails at its own bind, and the client picks another.

## What a row means

**Ranges are approximate.** A `symbol` row's range runs from its line to the
line before the same entry's next match, or to the end of the file; heph
does not parse the language. `heph inspect file F:LINE` keeps the rows whose
range holds LINE, plus every `file` row, so a line above the first match gets
the file rows only. The range is for display. What runs is the address, and
only the address.

**A row may name a file the target does not read.** An `attach` entry never
adds an input: a glob row for a new, unsaved `_test.go` is still offered,
though the target runs against what its own declaration reads. For Go, a test
the binary does not contain fails the run instead of passing it (see below).

**A lens pass is not a CI pass.** Most attached targets that bind a value are
entrypoints ([`ENTRYPOINTS.md`](ENTRYPOINTS.md)): they run in your terminal,
with your environment, uncached. A lens can pass where the cached target CI
runs fails. Every row says which kind it is (`"entrypoint": true, "cached":
false` in the JSON), `--explain` says it in words and lists the cached
targets attached to this file (what CI runs), and plugin-go's entrypoint docs end with "Runs in
your environment, uncached; CI runs `:test`." A row for a cacheable target
carries `--force`, so a click on unchanged code runs it instead of replaying
a cache hit.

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

- The path is relative to the current directory, or absolute; it must be a
  file inside the workspace. A path outside the workspace, a directory or a
  missing file exits 1.
- `PATH:N` keeps the rows line N is in, and drops the header. The suffix is a
  line only when everything after the last `:` is digits; `:0` is refused.
- Each command is quoted so it pastes into a shell as the argv it stands for.
- No row exits 0 with one line saying how many targets nearby have attach
  entries, and pointing at `--explain`.
- `--explain` adds the packages consulted (the file's, then each parent to
  the root), each target with attach entries there and why it did or did not
  attach, each pattern's match count, and, when rows run entrypoints, the
  cached targets attached to this file (what CI runs), or `no cached target
  is attached to this file`. heph knows no link between an entrypoint and
  the target CI runs for it: these are the file's cached targets, not a
  reproducer of one row. The text names a package as
  an address does (`//p`, and `//` for the root); the JSON's
  `explain.owners` holds package paths without the `//` (`"p"`, and `""`
  for the root). The counts,
  a pattern's matches and an `attached` target's rows, are over the whole
  file: `PATH:N` filters the rows, never the counts.
- A file whose name is not UTF-8 cannot be named by a client, so nothing
  attaches to it. `--explain` lists those in the directory the file's name
  was looked up in (`explain.non_utf8_names` in the JSON, root-relative,
  each invalid byte written `\xNN`).
- When two entries of one directory differ only in case, a path spelled
  exactly as one of them resolves to it, and any other spelling is
  ambiguous and resolves to no file (on a case-insensitive filesystem such
  a pair cannot exist).

| `--explain` reason | Meaning |
| --- | --- |
| `attached` | it gave rows (their count before the line filter) |
| `glob_no_match` | none of its entries' files match this file |
| `pattern_zero_matches` | a pattern entry's files match, its pattern matches no line |
| `no_attach_entries` | resolved to learn its entries, and it has none |
| `facts_unknown_cap` | its provider did not list which files it attaches to, and the cap on targets resolved to find out was reached |
| `get_failed` | it did not resolve |
| `not_found` | it was listed, and resolving it (or, for a family, its first row) answered that it does not exist: a listing is a candidate set, so this is not a skip |

**Skips.** Rows heph could not produce are named, never dropped in silence:
one `skipped (<code>): …` line each on stderr, or the `skipped` list under
`--json`. The file is still answered with every other row.

| Code | Why |
| --- | --- |
| `value_unaddressable` | a match bound a value the param rules refuse (a leading `-`, a `"`); the row is left out |
| `file_too_large` | the file is over 8 MiB: no pattern rows |
| `binary` | a NUL byte in the first 8 KiB: no pattern rows |
| `line_too_long` | lines over 4 KiB are not matched; the rest are |
| `matches_truncated` | over 10,000 matches: the first 10,000 are kept |
| `pattern_too_large` | a pattern compiles over 1 MiB |
| `pattern_invalid` | a pattern that does not compile (a plugin's; a BUILD file refuses it at evaluation) |
| `list_failed` | a package consulted did not list (a BUILD file that does not evaluate) |
| `get_failed` | a candidate target did not resolve |
| `facts_unknown_cap` | over 256 targets had to be resolved to learn their entries |
| `rows_truncated` | over 10,000 rows over every target (each target's matches are capped, not their sum): the first 10,000 are kept, and `--explain` still counts every target's |

`heph inspect file --json` prints `{file, line, rows, skipped, with_entries,
explain}`. A refused path prints `null` and exits 1.
[`JSON_OUTPUT.md`](JSON_OUTPUT.md) has the stability rules.

Each row has `addr`, `target` (`{package, name, args}`), `title`, `doc`,
`at` (`{kind, line, end_line, symbol}`, `kind` one of `file`, `line`,
`symbol`), `argv` (ready to exec: `argv[0]` is the heph that answered), `cwd`
(the workspace root), `entrypoint`, `cached` and `endpoints` (`[{name,
protocol, port}]`, sorted by name; `port` is the declared default); that is every field a row has, and the same row is
`heph/fileTargets`' and a lens's argument ([`LSP.md`](LSP.md)). Lines are
1-based, and an unset field is `null`, never missing.

A row flattens the target's `doc`: `title` is its first line (the target's
name when it has no doc), and the row's `doc` is the **body** alone, the
lines after the title, `null` when there are none (a one-line doc
included). `heph query` and `heph inspect spec` carry the same doc as
`{title, body}`.

`heph query` carries the same declarations as opt-in fields, outside its
default set:

```sh
heph query --fields addr,doc,params -e 'label(test-entrypoint)'
heph query --fields addr,attach,endpoints //go/payments:test_debug@v=host
```

**What a long-lived process keeps.** The LSP and every other caller share
one engine's caches, each bounded:

| Cache | Bound |
| --- | --- |
| owner packages' listings, metas and entrypoint flags | 256 packages, by count, not by size: one package's entry holds all of its targets', however many that is |
| compiled patterns | 64 |
| compiled pattern sets | 64 |
| scans | 16 MiB, at most 4,096 scans |

## Go

plugin-go declares all of it; a Go workspace writes nothing. For each package
with tests:

| Target | Kind | Lens |
| --- | --- | --- |
| `test` | cached: what CI runs | "Test package" on every file in `TestGoFiles` |
| `test_run` | family, entrypoint | "Run test" on each test function: `@test=<name>` |
| `test_file` | family, entrypoint | "Run this file's tests" on the file: `@test=<a\|b\|c>` |
| `test_debug` | family, entrypoint, endpoint `debug` (`delve`) | "Debug test" on each test function, delve on port 2345 by default |
| `bench_run` | family, entrypoint | "Run benchmark" on each benchmark function: `@bench=<name>` |
| `xtest`, `xtest_run`, `xtest_file`, `xtest_debug`, `xbench_run` | the same | the same, over `XTestGoFiles` (the external `_test` package) |

The families carry the `test-entrypoint` and `go-test-entrypoint` labels (never `test`, which stays the cached suite) and run the package's test binary with
`-test.run '^(?:<test>)$'` (`bench_run`: `-test.run '^$' -test.bench
'^(?:<bench>)$' -test.benchmem`, so the one benchmark runs and no test; a
benchmark has no debug family), taking their deps and env from the same place as
`:test` (with `runtime_env` merged in, `pass_env` dropped: an entrypoint has
your environment). `test_debug` runs it under delve, headless with
`--listen=${endpoint:debug}`; attach with your editor or `dlv connect`. A Go
binary is built with `-trimpath`, so the `relative` source-map entry maps its
files (see "Source maps").

**delve is a target you provide.** heph ships no delve: the go plugin's `dlv`
option names a target whose single output is the `dlv` executable, built
however the workspace likes (a Go `tool` module, Nix, a devenv runner, …).
`test_debug` runs it as `${src:<that target>}`, so it is built when a debug
run starts, never by `:test`, a listing or a query:

```yaml
plugins:
  - path: ~/.heph/plugins/go/heph-go-plugin.json
    options:
      gotool: "1.26.4"
      dlv: "//tools:dlv"
```

The simplest is the `dlv` already on `PATH` (from Nix, devenv, `go
install`, …): `dlv: "//@heph/bin:dlv"`, heph's host-binary target, which is
what heph's own tests do with devenv's delve. It must support the Go version
the tests build with. One way to build it with plugin-go itself: a Go module, say `tools/dlv/`,
whose `go.mod` has `tool github.com/go-delve/delve/cmd/dlv` (and its
`go.sum`), and `dlv:
"//tools/dlv/@heph/go/thirdparty/github.com/go-delve/delve@<version>/cmd/dlv:build"`.
An option that is not an absolute address is refused when the config loads.
Unset, `test_debug` and `xtest_debug` are still listed, resolve, and keep
their lens and their `heph inspect file` row, but declare no `debug`
endpoint: nothing would listen on it, so an editor offers the row as a plain
run, not a Debug attach. Running one fails with exit 1 and a message showing
the option to set, before anything is built.

**The binary delve runs keeps its debug info.** `test_debug` runs the
variant's debug tree, built as `dlv test` builds: every compile, the standard
library's included, takes exactly `-N -l` in place of the variant's
`gcflags`, and the test link takes the variant's `ldflags` followed by
`-s=false -w=false`, so a variant that strips what it ships can still be
debugged. Every other build, `:test`'s and a binary's (`:build`), takes the
variant's flags as written.

**A filter that matches no test fails.** The testmain heph generates exits 1
with

```
heph: -test.run "<pattern>" matched no test in <import path>; heph inspect file <file> lists its tests
```

when `-test.run` matches none of its tests, so a stale lens, a renamed test
or a lens the pattern below placed wrongly fails instead of passing.
`-test.run` is checked whenever it is given, whatever `-test.bench` says,
unless it is exactly `^$`. That value selects no test on purpose, and it is
bench mode: `bench_run`'s `-test.run '^$' -test.bench '^(?:<bench>)$'`, or
`go test`'s `-run '^$' -bench .`. Only in bench mode is `-test.bench` checked
(when it is not empty, which runs no benchmark), and a pattern that matches
none of the binary's benchmarks exits 1 with

```
heph: -test.bench "<pattern>" matched no benchmark in <import path>; heph inspect file <file> lists its benchmarks
```

So `heph run //pkg:test_run@test=TestA -- -test.bench .` runs `TestA` in a
package with no benchmark and fails when `TestA` is gone, while `-test.run
'^$' -test.bench .` fails in a package with no benchmark. A `-test.bench`
without `-test.run '^$'` is never checked.

`testing` does the matching; the check runs after it, on a run that passed.
Each test, example, fuzz target and benchmark in the generated testmain
marks that `testing` called it, and once the run is over the testmain reads
the flags as `testing` parsed them. A failure is "nothing of that kind ran",
so the check agrees with `testing` on everything a pattern can do: a bare
`-test.bench 'BenchmarkA/sub'` passes when `BenchmarkA` exists, since
`testing` runs `BenchmarkA` to look for `sub`. The run happens first, so on a
`-test.run` that matches nothing the benchmarks a `-test.bench` beside it
selects still run before the exit 1. No check is made under `-test.list` or
`-test.fuzz`, which pick their own targets, or under `-test.skip`, which can
leave nothing to run on purpose.

With a `TestMain`, the check runs once it returns, on the code `m.Run()`
left. **A `TestMain` that calls `os.Exit(m.Run())` itself exits before the
check**, so its package keeps Go's behaviour: a filter that matches nothing
passes. Return from `TestMain` instead (Go exits with `m.Run()`'s code
either way) to get the check.

**The pattern** that finds a test function is
`^func ((?:Test|Fuzz)(?:[A-Z0-9_]\w*)?)\(\s*\w+\s+\*testing\.[TF]\)`, a line
regex, so it approximates the scan the testmain generator runs. Where they
differ:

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

A benchmark is found by its own pattern,
`^func (Benchmark(?:[A-Z0-9_]\w*)?)\(\s*\w+\s+\*testing\.B\)`, with the same
kinds of divergence, and the no-match exit covers it the same way: a
`bench_run` whose benchmark is gone, or that the pattern placed wrongly,
fails instead of running nothing and passing.

**Known limits.**

- **testify suites.** A suite's `TestX` methods run through another function
  (`suite.Run`), which one line regex cannot connect to them; they get no lens
  of their own. Run the suite's `Test…` function, or `:test`.
- **Nesting.** A line regex cannot see nesting: subtests (`t.Run("case",
  …)`) get no lens. The same holds for other languages: a pytest method
  inside a class gets a node id without its class.
- **No sub-test or sub-benchmark through a family.** The families wrap the
  value as `^(?:<value>)$`, and inside that group a `/` is not the level
  separator `testing` splits on, so `test_run@test=TestA/sub` and
  `bench_run@bench=BenchmarkA/sub` match no top-level test or benchmark:
  nothing runs, and the no-match guard fails the run. An alternation works
  (`bench=BenchmarkA|BenchmarkB` runs both). To select a sub-test, pass the
  pattern yourself: `heph run //pkg:test_run@test=TestA -- -test.run
  'TestA/sub'` (the last `-test.run` wins).
- **macOS.** delve debugs through Apple's `debugserver`, from the Xcode
  Command Line Tools, a host tool heph does not pin. Without it,
  `test_debug` fails; install it with `xcode-select --install`. On Linux the
  configured delve is enough. When the debug run starts, a launcher finds the
  `debugserver` and hands it to delve as `DELVE_DEBUGSERVER_PATH` (one you
  set yourself wins). It asks `xcode-select -p` with `DEVELOPER_DIR` removed,
  then tries the Command Line Tools: a devenv (nix) shell points
  `DEVELOPER_DIR` at nix's Apple SDK, which has no `debugserver`, and delve
  would fall back to nix's `lldb-server`, which cannot attach. Only delve's
  lookup ignores `DEVELOPER_DIR`; delve and the test binary still see it.
- **A killed debug run.** A delve orphaned by a killed heph keeps its port
  until it exits; the next run on that port fails at its own bind (see
  "Source maps"). An entrypoint with `workdir = "sandbox"` (every Go
  family) runs in an invocation sandbox heph removes when it exits. A heph
  killed with SIGKILL cannot, and the sandbox stays until the same address
  runs again or `heph tool gc` sweeps it.

## Upgrading

The repository keeps no release notes file; these are the changes a
workspace upgrading to strict address args and the Go no-match guard
notices:

- **`http_fetch` no longer fills `{arg}` in a url from the address.** A url
  such as `…/tool_{goos}` used to take `goos` from `//p:tool@goos=linux`.
  No driver reads an address's args any more (see "Params"), so the old
  form breaks two ways: `//p:tool@goos=linux` is refused at `get` (`` `goos`
  is not an arg of this target ``), and the bare `//p:tool` fetches the url
  with `{goos}` in it, as written. Declare the arg as a param and read it as
  `${param:<name>}`; `url` takes it, as it takes `${read://…}`:

  ```python
  target(name = "tool", driver = "http_fetch",
      url = "https://example.com/v1/tool_${param:goos}_${param:goarch}",
      params = {"goos": heph.core.param(), "goarch": heph.core.param()})
  ```

  Callers keep their addresses (`//p:tool@goos=linux,goarch=amd64`), and
  the target keeps its def hash and its cache: the url substitutes to the
  string the old form rendered. A param without a default is required, so
  the bare address becomes a family a selection skips; give it
  `heph.core.param(default = "…")` to keep the bare address buildable.
- **Every Go test misses the cache once.** The generated testmain's format
  went from version 1 to 4 (it now carries the no-match check), and that
  version is in the testmain's def hash, so the first build after upgrading
  regenerates every package's testmain and reruns its tests.
- **A Go test filter that matches nothing exits 1.** A `-test.run` that
  matches none of the package's tests, and in bench mode a `-test.bench`
  that matches none of its benchmarks (`bench_run`), fail with the message
  in "A filter that matches no test fails" above, where they used to pass
  having run nothing. A stale lens, a renamed test or a script that passed
  a `-test.run` for a test that no longer exists goes red: fix the name, or
  pass `-test.run '^$'` to run no test on purpose.
