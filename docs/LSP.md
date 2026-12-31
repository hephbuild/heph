# The BUILD-file language server

`heph tool build-lsp` serves BUILD files over LSP on stdio. Editors launch it
directly. The code lives in `crates/plugin-buildfile/src/pluginbuildfile/lsp/`.

Every heph-specific answer (what to complete, what to show on hover, where a
name is defined, what to flag) comes from **one classification of the cursor's
site**. The server computes that classification from the document's tokens, and
from two name sets of its last good parse. It never depends on whether the file
evaluated. It also works while the document is broken, which is most of the time
while someone types.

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
| `server.rs` | The loop on `lsp-server`: `initialize` (capabilities, position-encoding negotiation, the lens opt-in), open/change/save/close, watched files, routing (it gives each request's `workDoneToken` to the listing), formatting, `textDocument/signatureHelp`, `textDocument/codeLens`, `heph/packageTargets`, `heph/fileTargets`, `heph/sessions`, `heph/windowFocus`, shutdown/exit. Also the engine, and building a new one when a local plugin or the config file changes (see "The engine") |
| `lens.rs` | The code lenses (see "Lenses"): each open file's rows, resolved outside the loop, cached by text, refreshed after an invalidation |
| `lex.rs` | The token array: kind, span and bracket link per token, lexer errors as tokens |
| `site.rs` | The resolver: `Site`, `Resolution`, the bracket stack, call extents, the AST overlay |
| `handlers.rs` | The site-kind table and the merge policy; the renderers and item builders |
| `position.rs` | Position encoding, converted at the request boundary and nowhere else |
| `context.rs` | The vendored analysis's `LspContext`: load resolution, address completion (through `listing.rs`), evaluation for the index |
| `listing.rs` | Packages and targets as the engine lists them: the cache, its invalidation on save, and `$/progress` around each engine call |
| `diagnostics.rs` | AST checks of `target(` / `provider_state(` keyword arguments. With `requireTypeAnnotations` on, also each `def` parameter missing a type, from the checker that `build-lint-check` runs (the editor does not show type errors; see `docs/BUILDFILE_CHECKS.md`) |
| `index.rs` | What the evaluation records for the server (each target's declaring call, undocumented `def` signatures), and the per-document shared state |
| `symbols.rs` | `textDocument/documentSymbol`: the document's targets, from the index's declaring calls, and a BUILD file's `Listed targets` container |
| `sessions.rs` | This workspace's heph sessions (see "Sessions"): the `LspSessions` trait the binary implements (`src/commands/session/lsp.rs`), the poller thread and its cache, and the `$/progress` items of the live sessions |
| `crates/vendored-starlark-lsp` | `starlark_lsp` 0.14.2's analysis modules, owned by heph; its `NOTICE` lists every divergence |

## One workspace

The server supports a single workspace: the first workspace folder that the
editor sends in `initialize` (or its `rootUri`). The folder must lie inside the
heph repo the server was started in.

- A folder outside the repo is an `initialize` error.
- With more than one folder, the server sends a `window/showMessage` warning and
  uses only the first.
- A BUILD file opened outside the repo gets only the stock answers, with
  `reason: outside_root`. A stock answer is the answer of the vendored
  `starlark_lsp` analysis.

The server takes a snapshot of the driver/provider registry once per engine.
Until the first snapshot is ready, heph answers with the stock results and
`reason: providers_loading`. A document evaluated before that lacks the drivers'
`heph.types.<driver>.Kwargs`. When the snapshot is ready, the server therefore
evaluates every open document again and republishes its diagnostics. This needs
no edit.

### The engine

The loop owns the engine. `heph tool build-lsp` gives `serve_stdio` an
`EngineFactory`, not an engine. The server builds its first engine with the
factory, and builds a new one when anything the engine was built from changes.
Nothing else replaces the engine, and only the loop's thread does it.

**The rebuild rule.** The engine reads what a plugin exports (its functions, their
signatures and docs) when it loads the plugin, before the function registry
seals. No invalidation can change that, so the server builds a new engine. It
marks the engine stale when `didSave` or a `workspace/didChangeWatchedFiles`
event names:

- a path under one of the engine's local plugin paths
  (`LspEngine::local_plugin_paths`). These are each `path:` manifest's file and
  each of its `local` assets, for every platform, resolved. The server reads them
  once per engine. A `url:` plugin is immutable and has no local path. The check
  runs before the watched-file filters, so a plugin outside the root or under a
  hidden directory counts;
- the root's config file (`.hephconfig`), which can add or remove a plugin.

The server builds the new engine before it answers the next request. Several
saves in a row therefore cause one rebuild, and the request that found the engine
stale sees the new plugin. With the new engine:

- the context, the per-document shared state, the registry snapshot and the
  lenses use it. The server takes this snapshot on the loop, so there is no
  `providers_loading`;
- the listing's progress moves to it too, and token numbers never restart;
- the server evaluates every open document again;
- the lenses of every open file resolve again.

A thread that is already answering a request (`heph/fileTargets`, a lens) keeps
the engine it took. The server never treats a lens answer from the old engine as
current.

**A failed rebuild** (the plugin no longer parses, the config does not load)
never ends the server. The server keeps the old engine, whose answers still work.
It logs the error and sends one `window/showMessage` error,
`heph: rebuilding the engine after a plugin
change failed; answers come from the previous one: <error>`. It does not retry
until the next change. The errors are also diagnostics, each at its place (see "A
plugin's errors").

The rebuild waits for the next request, or until the client sends nothing for
200 ms (`RunOptions::rebuild_quiet`). A save therefore shows its errors, and the
save that corrects them clears them, even when nobody asks for a completion.

**A first build that fails** does not end the server either
(`lsp::server::run`). A stand-in engine that knows only the root serves the
syntax. The server shows the errors in the same way, with one
`window/showMessage` error,
`heph: building the engine failed; only the syntax is checked until
this is fixed: <error>`. The first rebuild that succeeds replaces the stand-in.
Only a directory outside any workspace makes the command itself fail.

A command's engine is connected to its process, for example to Ctrl-C. The
server builds each engine without those connections
(`bootstrap::new_rebuildable_engine`):

- The server connects Ctrl-C once (`bootstrap::cancel_on_ctrl_c`). It cancels the
  engine that serves at that time.
- heph does not run any engine's hooks at exit: the server exits with
  `process::exit` and waits for none.

A replaced engine is dropped when the requests that hold it end. Only its entry
in the exec-runner host (a weak handle) stays, until the install of the next
engine removes it.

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

`—` means that heph answers with nothing there (an empty list, a null hover), not
with the stock answer.

For an address's definition, the server evaluates the package's BUILD files. The
open document's text takes precedence over the file on disk. The definition is
the outermost call in that file that declared the target:

- For a target that a helper declares, it is the call of the helper, such as
  `tool("go")`. This holds also when the helper is loaded from another file or
  computes the target's name.
- For a direct target, it is the `target(` call.

The definition does not need the evaluation. In a package that does not evaluate,
it is the line of the target's `name = "…"`, read from the tokens. If there is no
such line, it is the BUILD file.

### Signature help

Signature help is not a site kind. A cursor inside a call's arguments is
also on a site (`heph.node.app(name = "//a:│")` is an `address`). The resolver
therefore reads the call separately, from the same bracket stack, as the
resolution's `call_arg`:

| Field | Read from |
|---|---|
| `callee` | the innermost round bracket open at the cursor whose `(` follows a name path (`f(`, `heph.node.app(`). A list, dict or grouping paren in between does not hide it. A `def`'s parameters, a path whose receiver is an expression (`x().f(`) and a paren without a name are not calls |
| `index` | the commas directly inside that call before the cursor (commas in nested brackets and strings do not count) |
| `keyword` | the argument's `name =`, once its `=` is written before the cursor |

`call_arg` is absent in a comment, outside any call, and when the file rebinds the
path's first name. Like the site, it uses only tokens before the cursor. An
unclosed call or an error after the cursor therefore changes nothing. A call
unclosed at top level ends at the next column-0 line.

`textDocument/signatureHelp` (triggered by `(` and `,`) answers when the
callee is `heph.<plugin>.<fn>` and the function registry has it. Starlark and
native plugin functions work the same way, from their `FnSignature`:

- The label reads like the hover's prototype.
- Each parameter's doc comes from the `Args:` section of the function's docstring
  (starlark's `DocFunction::from_docstring`). The rest of the docstring is the
  function's own doc.
- The active parameter is the keyword's, when one is written. Otherwise it is the
  positional slot, and the variadic parameter takes every slot past the last. If
  neither exists, it is past the last parameter, and the client highlights none.

Any other callee (`target(`, a loaded `def`, `heph.core.*`) answers `null`: there
is no stock signature help. Signature help reads the sealed registry, not the
snapshot, so it also answers while `providers_loading`.

### Starlark plugins

A Starlark plugin's functions (the `buildfile.starlark` host,
`crates/plugin-buildfile/src/pluginbuildfile/scripted.rs`) are
in the function registry like any other. `heph.<plugin>.` completes them, and
hover shows their signature and docstring, from the annotations the host parsed.

Their definition comes from the host, not from a scan. At instantiate, the host
records each module's file on disk (`PluginFiles::locate`). It keeps the path with
the parsed module, and never puts it in a message, a module name or a hash.
`ScriptedPlugin::definition` answers with the entry's file and the `def`'s
line. A native function has no definition.

A document whose path is a recorded module file (`scripted::module_at`) is a
plugin module, in any directory. Its sites are the same, but a load means
something else there:

- `load_path` resolves inside the plugin, as the host resolves it at parse
  (`ScriptedPlugin::load_file`). `//` is the plugin's root, and `./`/`../` are
  relative to the module. Completion offers the plugin's other modules. If the
  parse never reached a module (the user is still typing the load), the server
  looks for it in the same asset's directory.
- `load_symbol` and a loaded name's definition read the file that the load
  resolves to. So does the vendored analysis (`LspContext::resolve_load`).
- The server parses the document but does not evaluate it. Its top level declares
  no targets. If the server evaluated it as a workspace file, its loads would
  resolve against the workspace.
- The server also answers for a module outside the workspace root, such as a
  stored asset opened through go-to-definition. It does not answer
  `outside_root` there.

### A plugin's errors

The code is in `lsp/plugin_errors.rs`. A plugin that does not load gives an error
diagnostic with the source `heph`. In a plugin's file, its message starts with
`plugin "<name>": `. At an entry, it is the engine's own message, which names the
plugin or its manifest:

| The error | Where it is shown |
|---|---|
| has a place in a Starlark plugin's module: the syntax, a `load()` with no target or in a cycle, a top level that fails | that file, that place |
| has no place: a bad manifest, a missing asset, a plugin that is not Starlark | the plugin's `path:`/`url:`/`builtin:` in the root's config file, or line 1 of that file when the entry is not found (a flow-style list) |
| does not belong to a plugin: the config file itself | line 1 of the config file |

- **The error carries its place as typed data. The server never reads it from the
  text.** The host marks the error with a `PluginFileError` (the module's file on
  disk and the span). The engine marks it with `PluginsNotLoaded` (each failed
  entry, and the `local` paths to watch). Both are in
  `crates/plugin/src/load_error.rs`. A mark adds nothing to the error's text.
- **A failing top level** does not stop an engine build, because the build
  evaluates no plugin. The server evaluates the plugins when it takes the registry
  snapshot, and finds the error then. The new engine already serves at that point,
  so there is no pop-up. All plugins together get 2 s. A plugin that is not
  evaluated in that time shows nothing.
- The server publishes a file's errors whether the file is open or not. It clears
  them when the next build succeeds or the error moves elsewhere. An open document
  shows the errors only while its text equals the text on disk when they were
  found. They replace the parse's own error at the same place.

When a call in a BUILD file fails inside a Starlark plugin, the diagnostic is on
the innermost call in that BUILD file:
`plugin "node": @node/src/functions.star:12: <error>`. This is the only
evaluation error the editor shows. It does not show the BUILD file's own
evaluation errors while the user types. It does not show a native function's
failure, which has no file and line.

## The merge policy

Where heph controls the answer or knows it for certain, heph's answer
**replaces** the stock answer, for completion, hover and definition. This
covers keyword names, driver and provider names, plugin namespaces and members,
addresses, and load paths and symbols. The stock answer **passes through**
only where heph cannot know: free expressions, locals, other value positions.

`field_value` merges **by field**: the field's type decides, not the site.

- If the field has string literals (`ParamType::Literal`, alone or in a union),
  those that match the prefix **replace** the stock items. The stock items offer
  nothing inside a string.
- If the field has no such literal, the stock answer passes through. The two are
  never mixed.
- heph does not offer a literal that cannot stand unchanged between quotes (one
  with a quote, a backslash or a control character).
- heph does not offer `""`, which would show as a blank item. A parser may accept
  it as "unset".
- Only a string is a `field_value`. Before a string, at `workdir = │`, a variable
  or an expression may start. An unclosed `target(` above would also make that
  position depend on the text after the cursor.

`arg_key` is the only site that **prepends**. A positional argument can also start
at a keyword-name position. The stock items (locals, globals) therefore stay,
after the callee's parameters. heph reads the parameters even if the document does
not parse:

- for a local `def`, from the tokens;
- for a loaded name, from the `def` in the loaded file, read from disk. heph finds
  the file through the `load(…)` in the tokens;
- otherwise, from a documented global: the parameters usable as keywords, not the
  positional-only ones.

If heph finds the function, its list replaces the stock parameter items, and every
stock item gets `sortText` `1_<label>`. If it does not (an unknown name, a `def`
whose parameter list is unclosed), the stock answer passes through unchanged.
heph's own sites take precedence: `target(` and `provider_state(` are never
`arg_key`.

Every heph completion item carries:

- a `textEdit` over the site's token:
  - For a closed string, that is its content.
  - For an address, it is the whole `//pkg:name`. Editors that break words at
    `/` and `:` then behave the same as others.
  - For an unterminated string, it runs from the opening quote to the end of the
    run of characters valid for the site. The edit therefore never replaces a `)`
    or `,` that the open string includes, nor a trailing `\r`.
  - For a value with no string yet, the edit inserts the quotes.
- a `filterText` that matches what the editor compares against the edit range;
- one `kind` per site kind;
- Markdown `documentation`;
- `sortText` `0_<name>`, so heph items come first, in a deterministic order.

The server filters heph's items by prefix and removes duplicate labels before it
sends the list. The response is always an array. The server never sets
`isIncomplete`.

A completion triggered by `:` or `/` on a non-site returns an empty list at
once, without the handlers or the engine. `:` completes only in an
address-shaped string (`:…`, `//pkg:`, or a package path with a `/` followed
by `:`). A colon in a dict literal, or in text such as `"a:b"`, therefore
completes nothing. `/` completes only inside a string.

## Document symbols

`textDocument/documentSymbol` lists the targets the document declares. With it, an
editor offers fuzzy search over them (VS Code: `Ctrl+Shift+O`), an outline and
breadcrumbs. Unlike the site kinds, the symbols come from the **evaluation**. They
use each target's provenance, and only the frames in this document, because a
loaded file's frames carry that file's lines. Hover does not list a call's
targets. Only the symbols do.

| Declared by | Symbol | `detail` | Range |
|---|---|---|---|
| a top-level call that declared one target (`target(…)`, `tool("go")`) | the address, `//pkg:name`, kind `Object` | the target's doc title; without a `doc`, the call, on one line, cut at 60 characters | the call |
| a top-level call that declared several (a macro, a loop's `target(…)`) | the call, kind `Function`, one `Object` child per address | `N targets`; each child's, its doc title (none without a `doc`) | the call, for the parent and every child |

The titles are the buffer's, unsaved edits included (see "Doc surfaces").

A document that does not evaluate answers no call-site symbols, because the spans
of the last good evaluation no longer match its text. They come back with the next
edit that evaluates. The server does not serve `workspace/symbol`.

### Listed targets

A BUILD file's symbols start with one more: a `Namespace` named `Listed
targets`, with the detail `N targets`. It has one `Object` child per address that
the engine lists in the document's package and that no call in the buffer
declared. The children are sorted, and the detail of each is its doc title when
the listing has one.

These are the targets that another provider lists in the package (such as a Go
package's targets), or that another BUILD file in it declares. They have no place
in the buffer, so the container and its children span `(0,0)-(0,0)`. The server
leaves out an empty container.

- **BUILD files only.** The document's file name must match the buildfile
  provider's `patterns`. A `.star` file is not a BUILD file of any package. It
  gets no container, and the server does not ask the engine.
- **Disk, not the buffer.** The listing is the engine's, which reads the files
  on disk. A target added in the buffer and not saved is only a call-site symbol.
  A target deleted in the buffer and not saved stays listed.
- **A broken buffer** declares nothing, so its container holds every listed
  target. The outline still works from disk while the buffer does not evaluate.

## Listing

Address completion (`//pkg`, `//pkg:name`, `:name`), the `Listed targets`
container and `heph/packageTargets` list through the engine
(`LspEngine::list_packages` / `list_targets`), so every provider answers, as
`heph query` would. A package with no BUILD file completes too.

- **Targets that resolve, not candidates.** A provider's `list` gives candidates.
  For example, the go provider lists `build` for every variant of a library and
  `test` in every package, and `get` declines those that `go list` excludes.
  `list_targets` resolves each candidate's spec (`Engine::query_existing`) and
  keeps the ones that exist. Every site above therefore offers only addresses
  that a build would accept.
  - If a candidate's `get` says that it does not exist, the server drops it and
    logs nothing.
  - If a candidate's `get` fails, the server drops it and logs it with the
    providers it skipped (`lsp:
    listing skipped a provider or a target that failed to resolve`).
  - The completion sites use the same listing, so completion costs as much as the
    outline. Without this, completion could offer a dependency that the build
    then rejects.
- **The cost** is a `get` per listed target, in addition to the listing. For a
  BUILD file, that is a lookup in the package's evaluation. For a go package,
  heph must build `_golist` before the first target resolves. That is one
  `go list` per variant, and a cache hit once built. That `go list` takes the
  seconds that `$/progress` reports. The cache below limits it to one listing per
  package per save.

- **Cached.** The server reuses each answer for 2 seconds
  (`RunOptions.listing_ttl`): per package for targets, per directory for packages
  (`//tools/he` and `//tools/x` share one walk under `tools`). After that the
  engine lists again, so a package or target added on disk appears without a
  restart.
- **Dropped on save.** `didSave` (the server advertises `save` in
  `textDocumentSync`) drops the saved package's targets. It also drops the package
  listings of the root, the package and every directory above it. A saved
  `.star` or config file (`.hephconfig`, `.hephconfig2`) can change any
  package's targets, so it drops every listing. So does such a file when the file
  watcher reports it (see "Lenses", "Invalidation").
- **Progress.** A listing can take seconds (`go list`), and the loop answers
  nothing while it runs. A listing that misses the cache therefore reports
  `$/progress` begin and end. The token is the first of these that exists:
  1. the request's `workDoneToken`, used once per request;
  2. a token that the server asks the client to create
     (`window/workDoneProgress/create`), when the client advertised
     `window.workDoneProgress`.

  With neither, there is no progress at all.
- **Failures** answer empty. The server logs them (`lsp: listing failed`) and does
  not cache them, so the next request tries again.

## Lenses

A source file is attached to a target when the target's `attach` entries name it.
Such a file gets one code lens per row that the resolver gives it, for example
"Run test" above a Go test function. The resolver is `Engine::file_targets`, which
`heph inspect file` and `heph/fileTargets` call too. For lenses it runs on the
**buffer's text**. For the same bytes, a lens and the CLI therefore always give
the same rows.

An extension that wants lenses opens every file under the root with this
server (`documentSelector: [{scheme: "file"}]`), not only BUILD files.

- **Opt-in.** A lens runs `heph.run`, a client command. A client gets lenses
  only when it sends `initializationOptions: {"runCommand": true}`. The value must
  be the boolean, and anything else means no. Only then does the server advertise
  `codeLensProvider` (`resolveProvider: false`). For any other client, the server
  answers `[]` to every `textDocument/codeLens` and never calls the resolver. It
  logs once, at `info` when it initializes: `lsp: serving no code
  lenses: the client did not set initializationOptions.runCommand: true …`.
  The option name is a client contract. `heph/fileTargets` does not need the
  option.
- **A lens** has these parts:
  - Its range is the row's line (0-based, at column 0). A file row is on line 0.
  - Its title is the row's doc title.
  - Its command is `heph.run`.
  - Its one argument is the row, exactly as `heph/fileTargets` returns it (below).
- **A run.** The extension runs the row's `argv` in a terminal from its `cwd`. The
  server never spawns a run. For a row with `endpoints`, the extension does this
  (`docs/ATTACH.md`):
  1. It picks a free port for every endpoint.
  2. It adds `--endpoint
     <name>=<port>`, `--invocation <ID>` and `--prepare --json` (before any
     `--`), and runs that.
  3. It runs the same argv without `--prepare`.
  4. It waits for the port and attaches by the endpoint's `protocol`.
- **Answered without blocking.** A codeLens waits at most 50 ms
  (`RunOptions.lens_wait`) for its rows. After that it answers the last rows
  this file had (none, the first time), and a worker thread finishes the
  resolution. When the rows are ready, the server sends
  `workspace/codeLens/refresh` (request id `heph/<n>`), so the client asks
  again and gets them. The server sends it only to a client that advertised
  `workspace.codeLens.refreshSupport`. Any other client sees the rows on its
  next codeLens. The loop answers every other request in the meantime.
- **Cached by text.** The server reuses an answer while the buffer's text is the
  same and nothing has changed a listing since. After an edit to the buffer it
  resolves again. That costs a scan (the scan cache is keyed by content) and
  never a listing. When a file closes, the server drops its rows.
- **Not open, not a lens.** For a document that is not open, or one outside the
  root, the answer is `[]`.

### Non-Starlark documents

A `file:` document that is neither a BUILD file (the buildfile provider's
`patterns`) nor a `.star`/`.bzl` file is a source file. The server keeps its text
only for its lenses. It never lexes, parses, evaluates or diagnoses it.
Completion, hover, definition and document symbols give an empty answer for it,
and formatting answers `null`.

### Invalidation

The listings say what a target is attached to. Every event that can change a
listing therefore does three things:

- It reaches the engine (`LspEngine::invalidate_changed` with the root-relative
  path). A `.star` or config file drops every package's cached listing. Any other
  file drops the listing of its directory's package.
- It drops the server's own listing (see "Listing").
- It makes the lenses of the open files it can affect resolve again, and a refresh
  follows.

The open files it can affect are:

- For a `.star` or config file: every open file.
- For any other file: the open files under its directory. The directory is a path
  prefix up to a `/`, so `go/pa` holds `go/pa/x.go` and not `go/pay/x.go`. The
  root holds every file.

A file's owners are the packages of its directory and of its ancestors. The
dropped package can therefore change the rows of these files only. For example, a
new `go/pay/sub/y_test.go` leaves an open `go/pay/charge_test.go` as it was, but a
new `go/x_test.go` makes it resolve again. A file outside the scope keeps its
answer and costs no resolution and no refresh.

What triggers it:

- **`didSave`** of a BUILD file, a `.star` file or the config file. Saving a
  source file changes no listing: its lenses follow its text.
- **`workspace/didChangeWatchedFiles`**: a file **created or deleted**
  anywhere under the root (a new `_test.go` adds a test target), or a
  **change** to a BUILD, `.star` or config file. The server ignores a change of an
  ordinary source file. It also ignores every event under a hidden directory: any
  path component before the file name that starts with `.` (`.git`, `.heph`,
  `.devenv`…). A build writes thousands of files there, and no package is in one.
- **The watcher.** At `initialized`, the server asks some clients to watch `**/*`
  (`client/registerCapability`, registration id `heph/watchedFiles`). It asks a
  client that opted in and advertised
  `workspace.didChangeWatchedFiles.dynamicRegistration`. A file created outside
  the editor, for example by a `git
  checkout`, then still refreshes the lenses. Any other client sends only what it
  watches by itself.

## Doc surfaces

The editor shows a target's `doc`, `params` and `attach` where a BUILD file names
the target. When the open buffer declares the target, they come from the buffer's
evaluation, so an unsaved `doc` shows at once. Otherwise they come from the
engine's listing (`LspEngine::list_targets_meta`). It uses the same cache as
`list_targets`, so it costs no extra call.

- **Hover** on an address string (`//pkg:name` or `:name`; address args are
  ignored) or on a `target(name = "…")` value:

  ```text
  **Run test**  ·  `//go/payments:test_run`

  One test function of //go/payments, uncached, in your terminal.

  ---

  params: `test` (required), `count` (default `1`)
  attach: `*_test.go`  ·  pattern `^func ((?:Test|Benchmark|Fuzz)…`
  ```

  The hover shows the title and address, then the doc's body. After a `---` it has
  one line for the params and one per attach entry. A `line` entry adds
  `· line N`, and a pattern is cut at 40 characters. A target that
  declares no metadata at all has no hover on an address, and its `name` value
  keeps the stock hover.
- **Address completion** (`//pkg:`, `:`): an item's `detail` is the doc
  title. Its documentation is `**title**` and then the body. A target with no
  `doc` keeps the `target` detail.
- **Document symbols:** the doc title is the `detail` (see "Document
  symbols").

## Custom requests

Editor extensions depend on these requests as a contract. A change to a request's
params, result or errors breaks the extension. Add a field, and do not change one.

### `heph/packageTargets`

This request gives every provider's targets in one package that resolve (see
"Listing"). It is for a view that lists a folder's targets and copies their
addresses. The package does not need a BUILD file, and this is why the request
exists.

- **Params:** `{ "uri": "<file or folder URI>", "workDoneToken"?: <token> }`.
- **Package:** the server finds the package, because an extension's workspace
  folder may be a subdirectory of the heph root. For a folder, the package
  directory is the folder. For a file, it is the parent directory. The server
  stats the path to know which it is. The package is that directory relative to
  the heph root, as the evaluation names a BUILD file's package.
- **Result:** `{ "package": "<pkg>", "targets": ["//<pkg>:<name>", …],
  "rows": [{ "addr", "title", "doc" }, …] }`. An empty `targets` means the
  package has no targets.
  - `targets` is the addresses alone, sorted.
  - `rows` has one entry per address, in the same order, so a view needs no
    second query to know what to show. `title` and `doc` mean the same as in a
    `heph/fileTargets` row (below). `title` is the doc's first line, or the
    target's name without a doc. `doc` is the lines after it, or `null` when
    there are none. `rows` is **add-only**, as that row is. An older server that
    does not know `rows` omits it.
- **Errors:**
  - `InvalidParams` (-32602) for a URI that is not a local `file:` URI, a
    path that does not exist or cannot be read, or a path outside the heph
    root. The message says which.
  - `RequestFailed` (-32803) when the engine's listing fails, with the
    engine's error. A failure is never an empty list.
- **Cache and progress:** the request lists through the same cache as
  completion and the document symbols (see "Listing"). A save in the package
  drops it. A listing that misses the cache reports `$/progress` on the request's
  `workDoneToken`, or on a token the server creates.

### `heph/fileTargets`

This request gives the targets attached to one file. It is for an extension that
builds its own UI (a Test Explorer tree, a QuickPick) without parsing lenses. It
does not need `runCommand`.

- **Params:** `{ "uri": "<file URI>", "line"?: <n>, "explain"?: <bool> }`.
  `line` is **1-based** and keeps the rows that line selects. `explain` says
  why each target did or did not attach.
- **Text:** when the file is open, the buffer's text, unsaved edits included.
  Otherwise the file on disk.
- **Result:** the object that `heph inspect file --json` prints. The engine builds
  it for both (`file_targets_json`): `file`, `line`, `rows`,
  `skipped`, `with_entries`, `explain`. Lines in it are 1-based.
  - The object is **add-only** like a row: heph may add a top-level field, but
    never renames or removes one.
  - `skipped[].reason` and `explain.targets[].reason` are open sets: a new reason
    may appear. A reader shows the reason as an opaque string and does not compare
    it with a closed list.
- **A row** (also a lens's `heph.run` argument) has these fields:
  - `addr`, `target` (`package`, `name`, `args`), `title`, `doc`;
  - `at` (`kind`: `file`, `line` or `symbol`; `line`, `end_line`, `symbol`);
  - `argv` (`argv[0]` is the heph executable), `cwd`, `entrypoint`, `cached`;
  - `endpoints` (`[{name,
    protocol, port}]`, sorted by name, `[]` when none).

  Every field is present, and `null` when unset. `title` is the doc's first line,
  or the target's name without a doc. `doc` is only the body, the lines after the
  first, or `null` when there are none. An endpoint's `port` is its declared
  default. A row is **add-only:** heph may add a field, but never renames or
  removes one. A reader ignores a field it does not know.
- **Errors:** the request always gets an answer.
  - `InvalidParams` (-32602). The loop answers it before the resolver runs, for a
    URI that is not a local `file:` URI, a path outside the heph root, or
    `line: 0`. The resolver answers it for a directory, or for a missing file with
    no open buffer. The message says which.
  - `RequestFailed` (-32803) when the engine fails, with its error. Also when the
    resolution panics ("resolving the file's targets panicked"), or when its
    thread does not start.
- **Outside the loop.** The resolution may list packages that are not cached. It
  runs on its own thread, which sends the response, and the loop answers other
  requests in the meantime. It reports no `$/progress`.

### `heph/sessions`

This request gives this workspace's heph sessions, for an editor plugin that draws
a sessions panel. There is no change notification. The plugin asks again at the
intervals of the LSP (see "Sessions"). It asks while its window is focused. While
the window is unfocused, it asks only as long as the panel shows a live session.

- **Params:** none (`null` or `{}`).
- **Result:** an array of the rows that `heph session list --json` prints in this
  workspace. The row builder of the list command makes them
  (`src/commands/session/list.rs`, `rows`), so the two always agree. A
  session counts when its `workspace_root` is the LSP's root, the default of
  `heph session
  list`. A session whose `meta.json` has a newer format shows in every workspace,
  as its placeholder row.
- **Additive-only rows.** The row fields are those of `heph session list
  --json`. heph may add a field, but never renames or removes one. A reader
  ignores a field it does not know.
- **Errors:** `InternalError` (-32603) when the server cannot read the sessions
  directory, with the error. A server started without a sessions reader (in a
  test, or embedded in another program) answers `[]`.

An editor must not read `~/.heph/sessions/` itself. That layout has versions for
heph's own use, and this request is the stable contract.

### `heph/windowFocus`

An editor plugin sends this notification when its window gains or loses focus
(VS Code's `window.state`, JetBrains frame activation).

- **Params:** `{ "focused": <bool> }`. The server ignores malformed params.
- While the window is unfocused, the session poller runs only as long as a
  session is shown, at the slower interval. It polls at once when the
  window regains focus (see "Sessions", "Cadence"). A client that never
  sends the notification counts as always focused.

## Sessions

The LSP shows this workspace's heph sessions (`docs/SESSIONS.md`) through
standard LSP progress, so every editor shows them without plugin code. For a
live `heph run //go/payments:test`, the status bar shows
`34/120 · //go/payments:build_test`.

Attach and show have no LSP form: a plugin opens a terminal that runs
`heph session attach <id>` (or `show`). The LSP does not offer the in-flight
report. A request for that report writes `inflight.request` into the session's
directory, and the LSP never writes to a session's directory.

- **Reader.** `sessions.rs` reads through the `LspSessions` trait.
  `heph tool build-lsp` passes in the implementation (`RunOptions.sessions`),
  `SessionsForLsp` (`src/commands/session/lsp.rs`). It uses the same
  `SessionSource` as `heph session`, rooted at `~/.heph/sessions`. It never reads
  `~/.heph/private-sessions` (a `HEPH_NO_SESSION=1` run). The LSP's own engine
  work does not run under `tui::run_app`, so it records no session and never
  reports itself.
- **Which sessions.** Those whose `workspace_root` is the LSP's root, both
  interactive runs and an agent's background runs.
  - Two roots match when they have the same spelling, or are the same directory
    after both are canonicalized. A workspace opened through a symlink therefore
    matches a session recorded under the real path, and the reverse. A root that no
    longer resolves matches only its own spelling.
  - The server resolves each distinct recorded root once and remembers it (up to
    1,024 of them). `heph/sessions` therefore does not stat other workspaces'
    roots on every request.
  - `heph/sessions` lists by the same match (`WorkspaceRoot::matches`), so
    the request and the progress items always agree.
- **Live sessions.** A session is live while its owner holds the lock and has not
  written its end. Its `status.json`, when there is one, must also be readable.
  The progress ends when the owner crashed (the lock is gone without an end), and
  when the `status.json` is incomplete. A live owner that has not written a status
  yet shows as `starting`.
- **Progress items.** Each session has one token, `heph/session/<id>`, created
  with `window/workDoneProgress/create`. It differs from the listing's
  `heph/listing/<n>`.
  - `begin` carries the command line as its title, and `cancellable: false`. Each
    poll that changes the session sends a `report`. A session that ends or
    disappears gets its `end`.
  - The message is `done/total · <running target>`. It has `~total` while the total
    still grows, `<n> done` without a total, and `starting` before the first
    status.
  - The percentage appears only when the total is complete, so it never decreases.
  - A session can show again after its end, when its `status.json` reads as live
    again. It then gets a new token, `heph/session/<id>/<n>`, never a reused one.
- **Client capability.** The poller runs only when the client advertised
  `window.workDoneProgress` and the server has a sessions reader. A client without
  the capability gets no session progress and no error. `heph/sessions` still
  answers.
- **Cadence.** A poller thread (`heph-lsp-sessions`) polls every 1 s while a
  session of this workspace is live, and every 5 s otherwise. Tests set both
  intervals (`RunOptions.session_live_interval` / `session_idle_interval`). It also
  polls at once when the window regains focus (`heph/windowFocus`). A client that
  never sent a notification counts as focused.
  - While the window is unfocused, it polls every 5 s as long as a session is
    shown. The window may still be visible (on a second monitor), and a session
    that ends must get its `end`. A session that starts while another is shown
    appears too.
  - While the window is unfocused, polling stops when a poll finds no live session,
    or cannot read the last one. Later sessions appear when focus returns, even
    when several builds run one after the other.
  - The poller tries again after a listing that fails.
- **The poller and the loop.** The poller sends each view to the loop, which wakes
  up without a client message.
  - On `shutdown` (or exit) the loop stops the poller and waits up to 1 s for its
    thread. If the thread still waits for a read then (a mount that does not
    answer), the loop detaches it and it ends with the process. Shutdown therefore
    always completes.
  - If the poller panics, every item it showed ends. The server continues without
    session progress.
- **Poll cost.** Each poll stats every session directory's `meta.json` and
  `status.json`, and remembers each session's workspace by id. It never reads
  `events.ndjson`. It reads (`SessionSource::snapshot`) only a session that:
  - is new;
  - was live;
  - was ended or unreadable at its last read (no `meta.json` yet, an incomplete
    file), and since then its files changed or its lock was taken.
- **The lock probe.** An owner can take the lock without a change to any file. The
  poll therefore probes the lock before the read (`FLock::is_path_held`, the probe
  every viewer uses). It does so only for the ended or unreadable sessions of this
  workspace. A session read before its owner took the lock then shows on the next
  poll.
- **The repeated read.** A failed probe counts as not held, and a file's stamp may
  not change. The poll therefore also reads those sessions again `STALE_REREAD`
  (30s) after their last read, whatever the stat and the probe say. A missed
  change shows within 30s. This costs 2 reads a minute per ended session of this
  workspace. Sessions read in the same poll are read again in the same poll.
- **Other workspaces.** The poll reads another workspace's session once and never
  again, and never probes its lock. 1,000 finished sessions of other workspaces
  therefore cost only the stats of their files.

## Broken documents

The resolver computes the site kind, the enclosing call, its keyword and the
string prefix from the tokens up to the cursor and the token under it. An error
after the cursor never changes the answer. An error before it costs only the
bytes of its span:

- The lexing loop drops the tokens that the lexer emits again inside an error span
  (the high-water mark). It restarts on the next line when an error makes no
  progress, or when an f-string has no end on its line. It stops at `2n + 8`
  items for a file of `n` bytes, or after more than 64 restarts. An error does not
  affect later lines unless the construct itself continues: an open `"""` includes
  the rest of the file.
- An unterminated string reads as a string whose content runs from the quote
  to the span's end, so `driver = "ex│` classifies exactly as `driver = "ex│"`.
- An unclosed call extends to a later line, or to EOF if there is none. It is the
  first line whose first non-blank byte has an indent no deeper than the opener's
  line and is not a closer. The search skips blank lines and lines that begin
  inside a string or comment. At top level the call ends at the next column-0
  line. Every feature reads the present keys and the selected driver from that
  extent.
- Shadowing and loaded names come from the last good parse. They are name
  sets, never positions. They can be out of date, but never at a wrong place.

On each `didChange`, the server publishes the parse and lexer errors as
diagnostics, and completion works at the same time. It publishes only the first
error on a line, which is the root cause. For example, the string that opens again
after a bad escape is only a consequence.

## Why did it do that?

Every answer carries a `Resolution`. The server logs it at `debug` with the method,
site, reason, degradations, item count and time:

- `reason` says why a heph answer is empty:
  - `callee_rebound`: the file rebinds `target`;
  - `in_lex_error`, with the root cause's kind, span, line and message;
  - `not_a_site`;
  - `providers_loading`: the registry snapshot is not ready, and the client gets
    the stock answer;
  - `outside_root`: the document lies outside the repo the server is bound to.
- `degraded` says what a present answer could not do in full:
  - `call_extent_guessed`, with the line the extent stopped at;
  - `edit_to_word_end`: the value is an unterminated string;
  - `ast_stale`, with the number of versions behind;
  - `ast_absent`: no version of the document has parsed;
  - `lex_error_before`, with its span.

To see it for one position without an editor:

```console
$ heph tool build-lsp --explain BUILD:12:20
$ heph tool build-lsp --explain BUILD:12:20 --json
```

Line and column are 1-based. The column counts characters.

`--json` prints one object, `{col, degraded, file, line, reason, site}`:

- `site` is the classification: its `kind`, and what the resolver read there.
  Inside a call's arguments it also has `call_arg`, `{callee, index, keyword}`,
  which signature help reads. The text form prints it as
  `argument 1 of: heph.node.app (keyword port)`.
- `reason` says why heph's answer would be empty. It is `null` when heph answers.
- `degraded` is the list above.

`--fields` and `--jq` work as on every command (`docs/JSON_OUTPUT.md`). These
flags apply only to `--explain`. The server itself speaks JSON-RPC on stdio, so
`--json` without `--explain` exits 2.

## Adding a site kind

1. Add a `Site` variant in `site.rs` and detect it in `classify`. Read only
   tokens at or before the cursor, plus the token under it. A rule that looks
   past the cursor breaks the broken-document guarantee.
2. Give it a row in `handlers.rs`: its `merge_for` policy, its `item_kind`, and
   its arms in `items`, `hover` and `definition`. Reuse the conventions in
   `items`. A site does not build its own `CompletionItem`s.
3. Add a test in `crates/plugin-buildfile/tests/lsp.rs` that sends requests as an
   editor does, and its three `matrix_<site>_<feature>` cells. Every site kind
   must have an end-to-end test.
4. Add a fixture for it to `tests/fixtures/lsp_fixtures.rs`. The tests that go
   through all fixtures then check three things: its answer is the same in the
   four broken variants, its edits stay inside its token, and every prefix of it
   lexes within the cap.

## The vendored analysis

`crates/vendored-starlark-lsp` is `starlark_lsp` 0.14.2's analysis code, copied
under Apache-2.0. heph owns the copy and fixes bugs in it. Its `NOTICE` lists each
divergence with the reason. heph does not copy the code again at starlark
releases. When an upstream fix matters to BUILD files, port it by hand. The crate
keeps upstream's style under its own `[lints]`, and `tests/root/lint_gate.rs`
exempts it.
