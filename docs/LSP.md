# The BUILD-file language server

`heph tool build-lsp` serves BUILD files over LSP on stdio. Editors launch it
directly. The code lives in `crates/plugin-buildfile/src/pluginbuildfile/lsp/`.

Every heph-specific answer (what to complete, what to show on hover, where a
name is defined, what to flag) comes from **one classification of the cursor's
site**. That classification is computed from the document's tokens, and from
two name sets of its last good parse. It never depends on whether the file
evaluated, and it answers while the document is broken, which is most of the
time someone is typing.

```
didChange ──> lex.rs ──> token array (once per edit)
                │
                └──> parse ──> diagnostics.rs (AST checks)
                           └──> overlay: rebound names, loaded names

request ──> position.rs (UTF-16/8/32 → byte, once)
        ──> site.rs: resolve(tokens, overlay, offset) → Resolution { site, reason, degraded, call_arg }
        ──> handlers.rs: items / hover / definition for the site kind; signature help for call_arg
        ──> merge policy: heph replaces the stock answer, or the stock answer passes through
```

| File | What it owns |
|---|---|
| `server.rs` | The loop on `lsp-server`: `initialize` (capabilities, position-encoding negotiation, the lens opt-in), open/change/save/close, watched files, routing (each request's `workDoneToken` handed to the listing), formatting, `textDocument/signatureHelp`, `textDocument/codeLens`, `heph/packageTargets`, `heph/fileTargets`, `heph/sessions`, `heph/windowFocus`, shutdown/exit; the engine, and building a new one when a local plugin or the config file changes (see "The engine") |
| `lens.rs` | The code lenses (see "Lenses"): each open file's rows, resolved off the loop, cached by text, refreshed after an invalidation |
| `lex.rs` | The token array: kind, span and bracket link per token, lexer errors as tokens |
| `site.rs` | The resolver: `Site`, `Resolution`, the bracket stack, call extents, the AST overlay |
| `handlers.rs` | The site-kind table and the merge policy; the renderers and item builders |
| `position.rs` | Position encoding, converted at the request boundary and nowhere else |
| `context.rs` | The vendored analysis's `LspContext`: load resolution, address completion (through `listing.rs`), evaluation for the index |
| `listing.rs` | Packages and targets as the engine lists them: the cache, its invalidation on save, and `$/progress` around each engine call |
| `diagnostics.rs` | AST checks of `target(` / `provider_state(` keyword arguments; with `requireTypeAnnotations` on, each `def` parameter missing a type, from the checker `build-lint-check` runs (type errors are not shown; see `docs/BUILDFILE_CHECKS.md`) |
| `index.rs` | The evaluation side channel (each target's declaring call, undocumented `def` signatures) and the per-document shared state |
| `symbols.rs` | `textDocument/documentSymbol`: the document's targets, from the index's declaring calls, and a BUILD file's `Listed targets` container |
| `sessions.rs` | This workspace's heph sessions (see "Sessions"): the `LspSessions` trait the binary implements (`src/commands/session/lsp.rs`), the poller thread and its cache, and the `$/progress` items of the live sessions |
| `crates/vendored-starlark-lsp` | `starlark_lsp` 0.14.2's analysis modules, owned by heph; its `NOTICE` lists every divergence |

## One workspace

The server supports a single workspace for now: the first workspace folder the
editor sends in `initialize` (or its `rootUri`), which must lie inside the heph
repo the server was started in. A folder outside it is an `initialize` error;
more than one folder gets a `window/showMessage` warning and only the first is
used. A BUILD file opened outside the repo gets the stock answers only, with
`reason: outside_root`. The driver/provider registry is read once per server
start; until that snapshot lands, heph answers with the stock results and
`reason: providers_loading`. A document evaluated before it lands lacks the
drivers' `heph.types.<driver>.Kwargs`, so when it lands every open document is
evaluated again and its diagnostics are republished, with no edit needed.

### The engine

The loop owns the engine. `heph tool build-lsp` hands `serve_stdio` an
`EngineFactory`, not an engine: the server builds its first engine with it,
and builds a new one when what the engine was built from changes. Nothing
else replaces it, and only the loop's thread does.

**The rebuild rule.** What a plugin exports (its functions, their
signatures and docs) is read when the engine loads it, before the function
registry seals, so no invalidation reaches it. The engine is marked stale when
`didSave` or a `workspace/didChangeWatchedFiles` event names:

- a path under one of the engine's local plugin paths
  (`LspEngine::local_plugin_paths`: each `path:` manifest's file and each of
  its `local` assets, every platform's, resolved; read once per engine). A
  `url:` plugin is immutable and names none. The check runs before the
  watched-file filters, so a plugin outside the root or under a hidden
  directory counts;
- the root's config file (`.hephconfig`), which can add or drop a plugin.

The next request builds the new engine before it is answered, so a burst of
saves is one rebuild, and the request that found it stale sees the new
plugin: the context, the per-document shared state, the registry snapshot
(taken on the loop, so no `providers_loading`) and the lenses' engine move to
it, the listing's progress moves with them (token numbers never restart),
every open document is evaluated again, and every open file's lenses resolve
again. A thread already answering a request (`heph/fileTargets`, a lens) keeps
the engine it took; a lens answer from the old engine is never current.

**A failed rebuild** (the plugin no longer parses, the config does not load)
keeps the old engine, whose answers keep working, logs the error and sends
one `window/showMessage` error, `heph: rebuilding the engine after a plugin
change failed; answers come from the previous one: <error>`. It is not
retried until the next change. It never ends the server. The errors are also
diagnostics, each at its place (see "A plugin's errors").

The rebuild waits for the next request, or for the client to be quiet for
200 ms (`RunOptions::rebuild_quiet`), so a save shows its errors, and the save
that mends them clears them, with nobody asking for a completion.

**A first build that fails** does not end the server either
(`lsp::server::run`). A stand-in engine that knows only the root serves the
syntax, the errors are shown the same way, with one `window/showMessage`
error, `heph: building the engine failed; only the syntax is checked until
this is fixed: <error>`, and the first rebuild that succeeds takes over.
Only a directory outside any workspace is still the command's error.

Each engine is built without the per-process wiring a command's engine gets
(`bootstrap::new_rebuildable_engine`): Ctrl-C is wired once
(`bootstrap::cancel_on_ctrl_c`) and cancels whichever engine serves at the
time, and no engine's hooks join the exit drain (the server exits with
`process::exit` and drains none). Once the requests holding a replaced
engine end, it is dropped; only its exec-runner host entry (a weak handle)
stays, until the next engine's install prunes it.

## Site kinds

| Site kind | Detected from | Completion | Hover | Definition |
|---|---|---|---|---|
| `callee` | `target` / `provider_state` identifier before its `(` | stock passes through | the builtin's signature, narrowed to the selected driver / provider | — |
| `driver_value` | `driver =` inside `target(`, with a closed string, an unterminated one, or no string yet | driver names | the driver's fields | — |
| `provider_value` | `provider =` inside `provider_state(` | provider names | the provider's state fields | — |
| `field_value` | a string value of any other keyword directly inside `target(` / `provider_state(` (`workdir = "tr│"`), unless address-shaped | the field's string literals, when its type has any (`"caller" \| "tree_root" \| …`); otherwise stock | stock | stock |
| `target_key` | a keyword-name position inside `target(` | base fields + the selected driver's, minus keys present | the field's type and doc | — |
| `state_key` | a keyword-name position inside `provider_state(` | `provider` + the selected provider's schema, minus keys present | the field's type and doc | — |
| `arg_key` | a keyword-name position inside a call to any other plain-named function (`my_rule(`, `glob(`; not `x.f(`, not a `def`'s parameters) | the callee's unwritten parameters, each inserting `name = `, ranked first; then stock (see below) | stock | stock |
| `plugin_namespace` | after `heph.` | plugins, `core` and `types` | — | — |
| `plugin_member` | after `heph.<plugin>.`, or on the function name | the plugin's functions; under `heph.types.`, every type alias, then the driver namespaces; under `heph.types.<driver…>.`, `Kwargs` where the path names a driver, then the namespaces under it | the function's signature and doc; for an alias, its expansion; for `Kwargs`, its keys and their types, each key the driver requires marked `(required by the driver)` | a Starlark plugin's function: its `def` in the plugin's entry (see below); otherwise — |
| `address` | a string starting `//` or `:`, inside a call or not | packages, then targets, both forms | — | the call that declared the target (see below), or the package's BUILD file |
| `load_path` | the first argument of `load(` | package paths | — | the loaded file |
| `load_symbol` | a later string argument of `load(` | the loaded file's exported `def`s | — | the `def` line, from the loaded file's AST |
| `none` | anything else | stock | stock, plus an undocumented `def`'s signature from the evaluation | stock, plus a loaded name's `def` across the package's files |

`—` means heph answers with nothing there (an empty list, a null hover), not
the stock answer.

An address's definition evaluates the package's BUILD files (the open
document's text wins over the file on disk) and lands on the outermost call
in that file that declared the target. That is `tool("go")` for a target a
helper declares, including one loaded from another file or one whose name
the helper computes, and the `target(` call for a direct one. Evaluation
only enriches the answer. In a package that does not evaluate, the
definition falls back to the line of the target's `name = "…"`, read from the
tokens, and then to the BUILD file.

### Signature help

Signature help is not a site kind. A cursor inside a call's arguments is
also on a site (`heph.node.app(name = "//a:│")` is an `address`), so the
resolver reads the call beside the site, from the same bracket stack, as the
resolution's `call_arg`:

| Field | Read from |
|---|---|
| `callee` | the innermost round bracket open at the cursor whose `(` follows a name path (`f(`, `heph.node.app(`). A list, dict or grouping paren in between does not hide it; a `def`'s parameters, a path whose receiver is an expression (`x().f(`) and a bare paren are not calls |
| `index` | the commas directly inside that call before the cursor (commas in nested brackets and strings are not its own) |
| `keyword` | the argument's `name =`, once its `=` is written before the cursor |

It is absent in a comment, outside any call, and when the file rebinds the
path's first name. Like the site, it reads only tokens before the cursor, so
an unclosed call or an error after the cursor changes nothing, and a call
unclosed at top level ends at the next column-0 line.

`textDocument/signatureHelp` (triggered by `(` and `,`) answers when the
callee is `heph.<plugin>.<fn>` and the function registry has it: a Starlark
plugin's function and a native one alike, from its `FnSignature`. The label
reads like the hover's prototype; each parameter's doc comes from the
function's docstring `Args:` section (starlark's
`DocFunction::from_docstring`), which leaves the function's own doc. The
active parameter is the keyword's when one is written, otherwise the
positional slot (the variadic past the last). With neither, it is past the
last parameter, and the client highlights none. Any other callee
(`target(`, a loaded `def`, `heph.core.*`) answers `null`: there is no stock
signature help. It reads the sealed registry, not the snapshot, so it answers
while `providers_loading`.

### Starlark plugins

A Starlark plugin's functions (the `buildfile.starlark` host,
`crates/plugin-buildfile/src/pluginbuildfile/scripted.rs`) are
in the function registry like any other: `heph.<plugin>.` completes them and
hovers their signature and docstring, from the annotations the host parsed.
Their definition comes from the host, not from a scan: at instantiate it
records each module's file on disk (`PluginFiles::locate`, kept beside the
parsed module and never in a message, a module name or a hash), and
`ScriptedPlugin::definition` answers with the entry's file and the `def`'s
line. A native function has no definition.

A document that is one of those modules (`scripted::module_at`: its path is
a recorded module file) is a plugin module, whatever its directory. The
sites are the same; the file's origin changes what a load means there:

- `load_path` resolves inside the plugin, `//` its root and `./`/`../`
  relative to the module, as the host resolves it at parse
  (`ScriptedPlugin::load_file`). Completion offers the plugin's other
  modules; a module the parse never reached (a load being typed) is looked
  for in the same asset's directory.
- `load_symbol` and a loaded name's definition read the file that resolves
  to, and so does the vendored analysis (`LspContext::resolve_load`).
- The document is parsed but not evaluated: its top level declares nothing,
  and evaluated as a workspace file its loads would resolve against the
  workspace.
- It is served outside the workspace root too (a stored asset reached
  through a go-to-definition), not answered `outside_root`.

### A plugin's errors

`lsp/plugin_errors.rs`. A plugin that does not load is an error diagnostic,
source `heph`. In a plugin's file its message starts with
`plugin "<name>": `; at an entry it is the engine's own, which names the
plugin or its manifest:

| The error | Where it is shown |
|---|---|
| has a place in a Starlark plugin's module: the syntax, a `load()` with no target or in a cycle, a refused signature, a top level that fails | that file, that place |
| has none: a bad manifest, a missing asset, a plugin that is not Starlark | the plugin's `path:`/`url:`/`builtin:` in the root's config file; its line 1 when the entry is not found (a flow-style list) |
| is no plugin's: the config file itself | line 1 of the config file |

- **The place is typed, never read out of the text.** The host marks the
  error with a `PluginFileError` (the module's file on disk and the span),
  the engine marks it with `PluginsNotLoaded` (each failed entry, and the
  `local` paths to watch), both in `crates/plugin/src/load_error.rs`. A mark
  adds nothing to the error's text.
- **A failing top level** is found by evaluating the plugins when the
  registry snapshot is taken: an engine builds without evaluating any. The
  engine is then the new one, so there is no pop-up. All of them together get
  2 s; one that takes longer shows nothing.
- A file is published whether it is open or not, and cleared when the next
  build succeeds or the error moves elsewhere. An open document shows the
  errors while its text is what was on disk when they were found, in place of
  what the parse alone says at the same spot.

A call in a BUILD file that fails inside a Starlark plugin is marked on the
call, the innermost one in that file:
`plugin "node": @node/src/functions.star:12: <error>`. It is the one
evaluation error the editor shows; the file's own stay unsaid while typing. A
native function's failure is not shown: it has no file and line.

## The merge policy

Wherever heph controls or knows the answer for sure, heph is authoritative and
**replaces** the stock answer, for completion, hover and definition alike. This
covers keyword names, driver and provider names, plugin namespaces and members,
addresses, and load paths and symbols. The stock answer **passes through**
only where heph cannot know: free expressions, locals, other value positions.

`field_value` merges **by field**: the field's type decides, not the site. The
field's string literals (`ParamType::Literal`, alone or in a union) matching the prefix **replace** the stock items (which
offer nothing inside a string); a field with no such literal passes the stock
answer through. It is one or the other, never both. A literal that cannot sit
verbatim between quotes (a quote, a backslash, a control character) is not
offered, and neither is `""` (a parser may accept it as "unset"), which would
show as a blank item. Only a string is a `field_value`: before one, `workdir = │`
is where a variable or an expression may start, and an unclosed `target(`
above would make that position depend on the text after the cursor.

One site **prepends**: `arg_key`. A keyword-name position is also where a
positional argument starts, so the stock items (locals, globals) stay, after
the callee's parameters. heph reads the parameters without the document
having to parse: a local `def` from the tokens; a loaded name through its
`load(…)` (from the tokens) to the `def` in the loaded file, read from disk;
otherwise a documented global's keyword-usable parameters (not positional-only
ones). Where heph finds the function, its list replaces the stock parameter
items and every stock item gets `sortText` `1_<label>`; where it does not
(an unknown name, a `def` whose parameter list is unclosed), the stock answer
passes through untouched. heph's own sites keep precedence: `target(` and
`provider_state(` are never `arg_key`.

Every heph completion item carries:

- a `textEdit` over the site's token. For a closed string that is its content.
  For an address it is the whole `//pkg:name`, so editors that break words at
  `/` and `:` behave alike. For an unterminated string it runs from the
  opening quote to the end of the run of characters valid for the site, so a
  `)` or `,` the string swallowed, and a trailing `\r`, are never replaced.
  For a value with no string yet, the edit inserts the quotes.
- a `filterText` matching what the editor compares against the edit range;
- one `kind` per site kind;
- Markdown `documentation`;
- `sortText` `0_<name>`, so heph items lead in a deterministic order.

heph filters by prefix and dedupes by label before the list leaves the
server. The response is always an array; `isIncomplete` is never set.

A completion triggered by `:` or `/` on a non-site returns an empty list at
once, without the handlers or the engine. `:` completes only in an
address-shaped string (`:…`, `//pkg:`, or a package path with a `/` followed
by `:`), so a dict-literal colon or `"a:b"` prose stays quiet. `/` completes
only inside a string.

## Document symbols

`textDocument/documentSymbol` lists the targets the document declares, so an
editor offers fuzzy search over them (VS Code: `Ctrl+Shift+O`), an outline and
breadcrumbs. Unlike the site kinds, it comes from the **evaluation**: each
target's provenance, kept to the frames in this document (a loaded file's
frames carry that file's lines). Hover does not list a call's targets; the
symbols are where they are listed.

| Declared by | Symbol | `detail` | Range |
|---|---|---|---|
| a top-level call that declared one target (`target(…)`, `tool("go")`) | the address, `//pkg:name`, kind `Object` | the target's doc title; without a `doc`, the call, on one line, cut at 60 characters | the call |
| a top-level call that declared several (a macro, a loop's `target(…)`) | the call, kind `Function`, one `Object` child per address | `N targets`; each child's, its doc title (none without a `doc`) | the call, for the parent and every child |

The titles are the buffer's, unsaved edits included (see "Doc surfaces").

A document that does not evaluate answers no call-site symbols: the last good
evaluation's spans no longer match its text. They come back with the next edit
that evaluates. `workspace/symbol` is not served.

### Listed targets

A BUILD file's symbols start with one more: a `Namespace` named `Listed
targets`, detail `N targets`, with one `Object` child per address the engine
lists in the document's package that no call in the buffer declared, sorted,
each detailed with its doc title when the listing has one. These are the
targets another provider lists in the package (a Go package's
targets, say), or another BUILD file in it declares. They have no place in the
buffer, so the container and its children span `(0,0)-(0,0)`. The container is
left out when it would be empty.

- **BUILD files only.** The document's file name must match the buildfile
  provider's `patterns`. A `.star` file is no package's BUILD file: it gets no
  container, and the engine is not asked.
- **Disk, not the buffer.** The listing is the engine's, which reads the files
  on disk. A target added in the buffer and not saved is a call-site symbol
  only; one deleted in the buffer and not saved stays listed.
- **A broken buffer** declares nothing, so its container holds every listed
  target: the outline keeps working from disk while the buffer does not
  evaluate.

## Listing

Address completion (`//pkg`, `//pkg:name`, `:name`), the `Listed targets`
container and `heph/packageTargets` list through the engine
(`LspEngine::list_packages` / `list_targets`), so every provider answers, as
`heph query` would. A package with no BUILD file completes.

- **Targets that resolve, not candidates.** A provider's `list` is a candidate
  set: go lists `build` for every variant of a library and `test` in every
  package, and `get` declines the ones `go list` rules out. `list_targets`
  resolves each candidate's spec (`Engine::query_existing`) and keeps the ones
  that exist, so every site above offers only addresses a build would accept.
  A candidate whose `get` says it does not exist is dropped silently; one
  whose `get` fails is dropped and logged with the provider skips (`lsp:
  listing skipped a provider or a target that failed to resolve`). The
  completion sites share the one listing, so completion pays the same price
  as the outline: offering an address `get` declines would complete a
  dependency the build then rejects.
- **The cost** is a `get` per listed target, on top of the listing. For a
  BUILD file that is a lookup in the package's evaluation; for a go package
  it is building `_golist` (one `go list` per variant, a cache hit once
  built) before the first of its targets resolves. That `go list` is the
  seconds `$/progress` reports, and the cache below keeps it to one listing
  per package per save.

- **Cached.** Each answer is reused for 2 seconds (`RunOptions.listing_ttl`):
  per package for targets, per directory for packages (`//tools/he` and
  `//tools/x` share one walk under `tools`). After that the engine lists
  again, so a package or target added on disk shows up without a restart.
- **Dropped on save.** `didSave` (the server advertises `save` in
  `textDocumentSync`) drops the saved package's targets and the package
  listings of the root, the package and every directory above it. A saved
  `.star` or config file (`.hephconfig`, `.hephconfig2`) can change any
  package's targets, so it drops every listing; so does one the file watcher
  reports (see "Lenses", "Invalidation").
- **Progress.** A listing can take seconds (`go list`), and the loop answers
  nothing while it runs, so a listing that misses the cache reports
  `$/progress` begin and end. The token is the request's `workDoneToken` when
  it sent one, used once per request; else, when the client advertised
  `window.workDoneProgress`, one the server asks it to create
  (`window/workDoneProgress/create`); else there is no progress at all.
- **Failures** answer empty and are logged (`lsp: listing failed`), not
  cached: the next request tries again.

## Lenses

A source file with attached targets (a target's `attach` entries name it)
gets one code lens per row the resolver gives it: a "Run test" above a Go test function, say. The rows are
`Engine::file_targets`', the one resolver `heph inspect file` and
`heph/fileTargets` call too, run on the **buffer's text**, so for the same
bytes a lens and the CLI cannot disagree (I8).

An extension that wants lenses opens every file under the root with this
server (`documentSelector: [{scheme: "file"}]`), not only BUILD files.

- **Opt-in.** A lens runs `heph.run`, a client command. A client gets lenses
  only when it sends `initializationOptions: {"runCommand": true}` (the
  boolean; anything else is no). Only then does the server advertise
  `codeLensProvider` (`resolveProvider: false`). Any other client is answered
  `[]` for every `textDocument/codeLens`, never reaches the resolver, and the
  server logs once, at `info` when it initializes: `lsp: serving no code
  lenses: the client did not set initializationOptions.runCommand: true …`.
  The option name is a client contract. `heph/fileTargets` is not gated.
- **A lens.** Its range is the row's line (0-based, at column 0; a file row
  sits on line 0), its title the row's doc title, its command `heph.run`, and
  its one argument the row, exactly as `heph/fileTargets` returns it (below).
  The extension runs the row's `argv` in a terminal from its `cwd`. For a row
  with `endpoints` it picks a free port for every endpoint, adds `--endpoint
  <name>=<port>`, `--invocation <ID>` and `--prepare --json` (before any
  `--`), then runs the same argv without `--prepare`, waits for the port and
  attaches by the endpoint's `protocol` (`docs/ATTACH.md`). The server never
  spawns a run.
- **Answered without blocking.** A codeLens waits at most 50 ms
  (`RunOptions.lens_wait`) for its rows. Past that it answers the last rows
  this file had (none, the first time), a worker thread finishes the
  resolution, and when the rows land the server sends
  `workspace/codeLens/refresh` (request id `heph/<n>`), so the client asks
  again and gets them. Only a client that advertised
  `workspace.codeLens.refreshSupport` is sent one; another sees the rows on its
  next codeLens. The loop answers every other request meanwhile.
- **Cached by text.** An answer is reused while the buffer's text is the same
  and nothing that changes a listing happened since. An edit to the buffer
  resolves again, which costs a scan (the scan cache is keyed by content) and
  never a listing. Closing a file drops its rows.
- **Not open, not a lens.** A document that is not open, or one outside the
  root, answers `[]`.

### Non-Starlark documents

A `file:` document that is neither a BUILD file (the buildfile provider's
`patterns`) nor a `.star`/`.bzl` file is a source file. It is kept as text,
for its lenses only: never lexed, parsed, evaluated or diagnosed. Completion,
hover, definition and document symbols answer it empty, and formatting
answers `null`.

### Invalidation

What a target is attached to comes from listings, so whatever can change a
listing reaches the engine (`LspEngine::invalidate_changed` with the
root-relative path: a `.star` or config file drops every package's cached
listing, any other file its directory's package). It also drops the
server's own listing (see "Listing"), and makes the lenses of the open files
it can move resolve again, followed by a refresh:

- A `.star` or config file: every open file.
- Any other file: the open files under its directory (a path prefix up to a
  `/`, so `go/pa` holds `go/pa/x.go` and not `go/pay/x.go`; the root holds
  every file). A file's owners are the packages of its directory and of its
  ancestors, so these are the only files whose rows the dropped package can
  change. Creating `go/pay/sub/y_test.go` leaves an open
  `go/pay/charge_test.go` as it was; creating `go/x_test.go` resolves it
  again. A file outside the scope keeps its answer and costs no resolution
  and no refresh.

What triggers it:

- **`didSave`** of a BUILD file, a `.star` file or the config file. Saving a
  source file changes no listing: its lenses follow its text.
- **`workspace/didChangeWatchedFiles`**: a file **created or deleted**
  anywhere under the root (a new `_test.go` adds a test target), or a
  **change** to a BUILD, `.star` or config file. An ordinary source file's
  change is ignored. So is every event under a hidden directory (any path
  component before the file name starting with `.`: `.git`, `.heph`,
  `.devenv`…): a build writes thousands of files there, and no package lives
  in one.
- **The watcher.** At `initialized`, a client that opted in and advertised
  `workspace.didChangeWatchedFiles.dynamicRegistration` is asked to watch
  `**/*` (`client/registerCapability`, registration id
  `heph/watchedFiles`), so a file created outside the editor (a `git
  checkout`) still refreshes the lenses. Another client sends only what it
  watches by itself.

## Doc surfaces

A target's `doc`, `params` and `attach` show where a BUILD file names it. The
meta is the buffer's evaluation when the open buffer declares the target, so
an unsaved `doc` shows at once; otherwise it is the engine's listing
(`LspEngine::list_targets_meta`, from the same cache as `list_targets`, so it
costs no extra call).

- **Hover** on an address string (`//pkg:name` or `:name`; address args are
  ignored) or on a `target(name = "…")` value:

  ```text
  **Run test**  ·  `//go/payments:test_run`

  One test function of //go/payments, uncached, in your terminal.

  ---

  params: `test` (required), `count` (default `1`)
  attach: `*_test.go`  ·  pattern `^func ((?:Test|Benchmark|Fuzz)…`
  ```

  The title and address, then the doc's body, then a `---` and one line for
  the params and one per attach entry (a `line` entry adds `· line N`; a
  pattern is cut at 40 characters). A target with no meta has no hover on an
  address; its `name` value keeps the stock hover.
- **Address completion** (`//pkg:`, `:`): an item's `detail` is the doc
  title and its documentation `**title**` then the body. A target with no
  `doc` keeps the `target` detail.
- **Document symbols:** the doc title is the `detail` (see "Document
  symbols").

## Custom requests

A contract an editor extension codes against. Changing a request's params,
result or errors breaks the extension; add a field rather than change one.

### `heph/packageTargets`

Every provider's targets in one package that resolve (see "Listing"), for a
view that lists a folder's targets and copies their addresses. The package
need not have a BUILD file: that is the point of the request.

- **Params:** `{ "uri": "<file or folder URI>", "workDoneToken"?: <token> }`.
- **Package:** the server works it out, since an extension's workspace folder
  may be a subdirectory of the heph root. A folder is the package directory;
  a file names its parent directory (the server stats the path to tell
  which). The package is that directory relative to the heph root, as the
  evaluation names a BUILD file's package.
- **Result:** `{ "package": "<pkg>", "targets": ["//<pkg>:<name>", …],
  "rows": [{ "addr", "title", "doc" }, …] }`. An empty `targets` means the
  package has no targets.
  - `targets` is the addresses alone, sorted.
  - `rows` has one entry per address, in the same order, so a view needs no
    second query for what to show. `title` and `doc` mean what they do in a
    `heph/fileTargets` row (below): `title` is the doc's first line (the
    target's name without a doc), and `doc` is the lines after it, `null` when
    there are none. **Add-only**, as that row is. A server that predates
    `rows` omits it.
- **Errors:**
  - `InvalidParams` (-32602) for a URI that is not a local `file:` URI, a
    path that does not exist or cannot be read, or a path outside the heph
    root; the message says which.
  - `RequestFailed` (-32803) when the engine's listing fails, with the
    engine's error. A failure is never an empty list.
- **Cache and progress:** the request lists through the same cache as
  completion and the document symbols (see "Listing"), so a save in the
  package drops it, and a listing that misses the cache reports `$/progress`
  on the request's `workDoneToken`, or on a token the server creates.

### `heph/fileTargets`

The targets attached to one file, for an extension that builds its own UI (a
Test Explorer tree, a QuickPick) without parsing lenses. Not gated by
`runCommand`.

- **Params:** `{ "uri": "<file URI>", "line"?: <n>, "explain"?: <bool> }`.
  `line` is **1-based** and keeps the rows that line selects; `explain` says
  why each target did or did not attach.
- **Text:** the open buffer's, unsaved edits included, when the file is open;
  else the file on disk.
- **Result:** the object `heph inspect file --json` prints, built by the
  engine's one rendering (`file_targets_json`): `file`, `line`, `rows`,
  `skipped`, `with_entries`, `explain`. Lines in it are 1-based. The object
  is **add-only** like a row: a top-level field may be added, never renamed
  or removed. `skipped[].reason` and `explain.targets[].reason` are open
  sets: a new reason may appear, so a reader treats one as an opaque string
  and shows it rather than matching on a closed list.
- **A row** (also a lens's `heph.run` argument): `addr`, `target`
  (`package`, `name`, `args`), `title`, `doc`, `at` (`kind`: `file`, `line` or
  `symbol`; `line`, `end_line`, `symbol`), `argv` (`argv[0]` the heph
  executable), `cwd`, `entrypoint`, `cached`, `endpoints` (`[{name,
  protocol, port}]`, sorted by name, `[]` when none). Every field is present, `null` when unset. `title` is the
  doc's first line (the target's name without a doc), and `doc` is the body
  alone, the lines after it: `null` when there are none. An endpoint's `port` is
  its declared default. **Add-only:** a field may
  be added, never renamed or removed, and a reader ignores one it does not
  know.
- **Errors:**
  - `InvalidParams` (-32602), answered on the loop before the resolver runs,
    for a URI that is not a local `file:` URI, a path outside the heph root,
    or `line: 0`; and from the resolver for a directory or a missing file with
    no open buffer. The message says which.
  - `RequestFailed` (-32803) when the engine fails, with its error; when the
    resolution panics ("resolving the file's targets panicked"); or when its
    thread does not start. The request is always answered.
- **Off the loop.** The resolution, which may list cold packages, runs on its
  own thread, which sends the response; the loop answers other requests
  meanwhile. It reports no `$/progress`.

### `heph/sessions`

This workspace's heph sessions, for an editor plugin that draws a sessions
panel. There is no change notification: the plugin asks on the LSP's own
cadence (see "Sessions"): while its window is focused, and while it is
unfocused only as long as the panel shows a live session.

- **Params:** none (`null` or `{}`).
- **Result:** an array, the rows `heph session list --json` prints in this
  workspace, built by the list command's own row builder
  (`src/commands/session/list.rs`, `rows`), so the two never disagree. A
  session counts when its `workspace_root` is the LSP's root, `heph session
  list`'s default; one whose `meta.json` is a newer format shows everywhere,
  as its placeholder row.
- **Additive-only rows (D26).** The row fields are `heph session list
  --json`'s, and that contract is additive-only: a field may be added, never
  renamed or removed. A reader ignores a field it does not know.
- **Errors:** `InternalError` (-32603) when the sessions directory cannot be
  read, with the error. A server started without a sessions reader (a test,
  an embedding) answers `[]`.

No editor reads `~/.heph/sessions/` itself: that layout is versioned for
heph, and this request is the stable contract.

### `heph/windowFocus`

A notification an editor plugin sends when its window gains or loses focus
(VS Code's `window.state`, JetBrains frame activation).

- **Params:** `{ "focused": <bool> }`. Malformed params are ignored.
- While the window is unfocused, the session poller runs only as long as a
  session is shown, at the slower interval, and it polls at once when the
  window regains focus (see "Sessions", "Cadence"). A client that never
  sends it counts as always focused.

## Sessions

The LSP shows this workspace's heph sessions (`docs/SESSIONS.md`) through
standard LSP progress, so every editor shows them without plugin code: a
live `heph run //go/payments:test` reads `34/120 · //go/payments:build_test`
in the status bar. Attach and show have no LSP form: a plugin opens a
terminal running `heph session attach <id>` (or `show`). The in-flight
report is not surfaced, since asking for it writes `inflight.request` into
the session's directory and the LSP never writes there (I10).

- **Reader.** `sessions.rs` reads through the `LspSessions` trait, which
  `heph tool build-lsp` injects (`RunOptions.sessions`) with
  `SessionsForLsp` (`src/commands/session/lsp.rs`), over the same
  `SessionSource` `heph session` uses, rooted at `~/.heph/sessions`.
  `~/.heph/private-sessions` (a `HEPH_NO_SESSION=1` run) is never read. The
  LSP's own engine work does not run under `tui::run_app`, so it records no
  session and never reports itself.
- **Which sessions.** Those whose `workspace_root` is the LSP's root,
  interactive or an agent's background run: the same spelling, or the same
  directory once both are canonicalized, so a workspace opened through a
  symlink matches a session recorded under the real path and the other way
  round (a root that no longer resolves matches its own spelling only). Each
  distinct recorded root is resolved once per server and remembered (up to
  1,024 of them), so `heph/sessions` does not stat other workspaces' roots
  on every request.
  `heph/sessions` lists by the same match (`WorkspaceRoot::matches`), so
  the request and the progress items never disagree. A session is live while its
  owner holds the lock, has not written its end, and its `status.json`, when
  there is one, reads. A crashed owner (the lock gone without an end) and a
  torn `status.json` end its progress; a live owner that has not written a
  status yet shows as `starting`.
- **Progress items.** One token per session, `heph/session/<id>`, created
  with `window/workDoneProgress/create`, distinct from the listing's
  `heph/listing/<n>`. `begin` carries the command line as its title,
  `cancellable: false`; each poll that changes the session sends a `report`;
  a session that ends or vanishes gets its `end`. The message is
  `done/total · <running target>` (`~total` while the total is still
  growing, `<n> done` without one, `starting` before the first status); the
  percentage appears only once the total is complete, so it never moves
  backwards. A session shown again after its end (its `status.json` read
  live again) gets a new token, `heph/session/<id>/<n>`, never a reused one.
- **Client capability.** The poller runs only when the client advertised
  `window.workDoneProgress` and a reader was injected. A client without it
  gets no session progress and no error; `heph/sessions` still answers.
- **Cadence.** A poller thread (`heph-lsp-sessions`) polls every 1 s while a
  session of this workspace is live and every 5 s otherwise
  (`RunOptions.session_live_interval` / `session_idle_interval`, so tests set
  them), and at once when the window regains focus (`heph/windowFocus`; no
  notification ever means focused). While the window is unfocused it polls
  every 5 s as long as a session is shown, since the window may still be on
  screen (a second monitor) and a session that ends must get its `end`. A
  session that starts while another is shown appears too. Once a poll finds
  none live, or cannot read the last one, polling stops: later sessions
  appear when focus returns, even in a run of back-to-back builds. A listing
  that fails is retried. It sends each view to the loop, which wakes on it
  without a client message. On `shutdown` (or exit) the loop stops the
  poller and joins its thread for up to 1 s; a thread still stuck in a read
  then (a hung mount) is detached and left to process exit, so shutdown
  always completes. A poller that dies (it panicked) ends every item it
  showed; the server carries on without session progress.
- **Poll cost.** Each poll stats every session directory's `meta.json` and
  `status.json`, remembers each session's workspace by id, and reads
  (`SessionSource::snapshot`) only a session that is new, was live, or whose
  files changed or whose lock was taken since a read found it ended or
  unreadable (no `meta.json` yet, a torn file). The lock moves with no file
  changing, so a session read before its owner took the lock shows up on the
  next poll; it is probed (`FLock::is_path_held`, the probe every viewer
  uses) only for those ended or unreadable sessions of this workspace, before
  the read. A failed probe reads as not held, and a stamp may not move, so
  those sessions are also read again `STALE_REREAD` (30s) after their last
  read whatever the stat and the probe say: a missed transition shows within
  30s, at 2 reads a minute per ended session of this workspace (sessions
  read in the same poll come due in the same poll). Another workspace's
  session is read once, never again, and its lock never probed, so 1,000
  finished sessions of other workspaces cost a stat each. It never reads
  `events.ndjson`.

## Broken documents

The site kind, the enclosing call, its keyword and the string prefix are
computed from the tokens up to the cursor and the token under it. An error
after the cursor never changes the answer. An error before it costs only the
bytes of its span:

- The lexing loop drops the tokens the lexer re-emits inside an error span
  (the high-water mark). It restarts on the next line when an error makes no
  progress or an f-string has no end on its line, and it stops at `2n + 8`
  items. An error never leaks past its line unless the construct itself runs
  on: an open `"""` swallows the rest of the file.
- An unterminated string reads as a string whose content runs from the quote
  to the span's end, so `driver = "ex│` classifies exactly as `driver = "ex│"`.
- An unclosed call extends to the first later line whose first non-blank
  byte sits at an indent no deeper than the opener's line and is not a
  closer, skipping blank lines and lines that begin inside a string or
  comment, or to EOF. At top level that is the next column-0 line. Present
  keys and the selected driver are read from that extent for every feature.
- Shadowing and loaded names come from the last good parse. They are name
  sets, never positions, so they can be stale but never misplaced.

Every parse and lexer error is published as a diagnostic on each `didChange`,
alongside the completions. Only the first error on a line is published, its
root cause: the string re-opened after a bad escape is a consequence.

## Why did it do that?

Every answer carries a `Resolution`, logged at `debug` with the method, site,
reason, degradations, item count and time:

- `reason` says why a heph answer is empty: `callee_rebound` (the file rebinds
  `target`), `in_lex_error` (with the root cause's kind, span, line and
  message), `not_a_site`, `providers_loading` (the registry snapshot has not
  landed; the stock answer stands in), `outside_root` (the document lies
  outside the repo the server is bound to).
- `degraded` says what a present answer could not do in full:
  `call_extent_guessed` (with the line the extent stopped at),
  `edit_to_word_end`, `ast_stale` (with the versions behind), `ast_absent`,
  `lex_error_before` (with its span).

To see it for one position without an editor:

```console
$ heph tool build-lsp --explain BUILD:12:20
$ heph tool build-lsp --explain BUILD:12:20 --json
```

Line and column are 1-based, the column counted in characters.

`--json` prints one object, `{col, degraded, file, line, reason, site}`:
`site` is the classification (its `kind`, and what the resolver read there;
inside a call's arguments also `call_arg`, `{callee, index, keyword}`, what
signature help reads, which the text form prints as
`argument 1 of: heph.node.app (keyword port)`),
`reason` why heph's answer would be empty (`null` when heph answers), and
`degraded` the list above. `--fields` and `--jq` work as on every command
(`docs/JSON_OUTPUT.md`). They apply to `--explain` only: the server itself
speaks JSON-RPC on stdio, so `--json` without `--explain` exits 2.

## Adding a site kind

1. Add a `Site` variant in `site.rs` and detect it in `classify`. Read only
   tokens at or before the cursor, plus the token under it. A rule that looks
   past the cursor breaks the broken-document guarantee.
2. Give it a row in `handlers.rs`: its `merge_for` policy, its `item_kind`, and
   its arms in `items`, `hover` and `definition`. Reuse the conventions in
   `items`; a site does not build its own `CompletionItem`s.
3. Add its editor-shaped test in `crates/plugin-buildfile/tests/lsp.rs`, and
   its three `matrix_<site>_<feature>` cells. A site kind without an
   end-to-end test does not exist.
4. Add a fixture for it to `tests/fixtures/lsp_fixtures.rs`. The sweeps then
   check that its answer survives the four broken variants, that its edits
   stay inside its token, and that every prefix of it lexes within the cap.

## The vendored analysis

`crates/vendored-starlark-lsp` is `starlark_lsp` 0.14.2's analysis code, copied
under Apache-2.0 and owned. Bugs are fixed in place, and each divergence is
listed in its `NOTICE` with the reason. There is no verbatim refresh at
starlark releases. An upstream fix is ported by hand when it matters to BUILD
files. The crate keeps upstream's style under its own `[lints]`, exempted in
`tests/root/lint_gate.rs`.
