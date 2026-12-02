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
        ──> site.rs: resolve(tokens, overlay, offset) → Resolution { site, reason, degraded }
        ──> handlers.rs: items / hover / definition for the site kind
        ──> merge policy: heph replaces the stock answer, or the stock answer passes through
```

| File | What it owns |
|---|---|
| `server.rs` | The loop on `lsp-server`: `initialize` (capabilities, position-encoding negotiation), open/change/save/close, document kinds, routing (each request's `workDoneToken` handed to the listing), formatting, code lenses, `heph/packageTargets`, `heph/fileActions`, shutdown/exit |
| `lex.rs` | The token array: kind, span and bracket link per token, lexer errors as tokens |
| `site.rs` | The resolver: `Site`, `Resolution`, the bracket stack, call extents, the AST overlay |
| `handlers.rs` | The site-kind table and the merge policy; the renderers and item builders |
| `position.rs` | Position encoding, converted at the request boundary and nowhere else |
| `context.rs` | The vendored analysis's `LspContext`: load resolution, address completion (through `listing.rs`), evaluation for the index |
| `listing.rs` | Packages and targets as the engine lists them: the cache, its invalidation on save, and `$/progress` around each engine call; a file's actions (`LspEngine::locate_file`, then the owning package's entries through `entries.rs`), the one call code lenses and `heph/fileActions` resolve through |
| `entries.rs` | The code lenses' per-package cache of resolved `heph.source` entries: LRU over 256 packages, the drop rules, the backstop expiry |
| `diagnostics.rs` | AST checks of `target(` / `provider_state(` keyword arguments; with `requireTypeAnnotations` on, each `def` parameter missing a type, from the checker `build-lint-check` runs (type errors are not shown; see `docs/BUILDFILE_CHECKS.md`) |
| `index.rs` | The evaluation side channel (each target's declaring call, undocumented `def` signatures) and the per-document shared state |
| `symbols.rs` | `textDocument/documentSymbol`: the document's targets, from the index's declaring calls, and a BUILD file's `Listed targets` container |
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

## Document kinds

The server accepts any document the client sends, so that every file can get
code lenses, but it evaluates only Starlark. A document is **Starlark** when
its file name matches the buildfile provider's patterns (a BUILD file), its
extension is `.star` or `.bzl`, or the client opened it with `languageId`
`starlark`; a non-`file:` URI with no language stays Starlark. Its kind is
fixed when it is opened.

Any other document (`.go`, `.ts`, …) is kept as text for the code lenses'
symbol scan and nothing else: it is never lexed, parsed or evaluated, no
diagnostic is ever published for it, and completion, hover, definition,
formatting and document symbols answer empty on it (`null`, or `[]` for the
symbols) without asking the stock analysis. A client that wants run buttons
on every file sends every file, e.g. VS Code with a `documentSelector` of
`[{ "scheme": "file" }]`.

## Code lenses

`textDocument/codeLens` (advertised as `codeLensProvider`, no resolve) is
answered for any document under the root, Starlark or not, from the file's
actions: the same rows `heph/fileActions` returns (see "Custom requests"),
the symbols scanned from the open buffer, or from the file on disk when it is
not open. A document outside the root gets no lens, and a resolution that
fails gets none and logs `lsp: file actions failed`: a lens is never an error
in the editor.

- **One lens per file-level row** (`scope` `file` or `both`), at line 0,
  titled with the row's `label`.
- **One lens per symbol**, at the symbol's `line`, titled with the symbol's
  `label`.
- **The command is `heph.runAction`.** Its arguments are `[row]` for a file
  lens and `[row, symbol]` for a symbol lens. `row` is the row exactly as
  `heph/fileActions` returns it except that its `symbols` is always `[]`
  (a symbol lens carries its own symbol; the file lens runs none of them),
  while every other field, `truncated` included, is kept. So the
  argument's `symbols: []` is not the file's symbol list: a `truncated:
  true` beside it means the scan stopped early, not that it found nothing.
  A client that wants the file's symbols asks `heph/fileActions`.
  `symbol` is that row's `symbols` element. A click runs `symbol.command`
  when there is a symbol, else `row.command`, with `row.env` and, for a
  debug row, `row.debug`; it fills the `{port}` slots `port_slots` names
  and nothing else. Two lenses' `row`s can share `addr` and `action`; a
  client tells them apart by `label`, never by `(addr, action)` (see
  `heph/fileActions`).
- **A client contract, additive-only.** The command id `heph.runAction`
  and the shape of its arguments are what an editor plugin codes against: a
  field may be added to the row or the symbol, never renamed or removed, and
  the argument list may only grow. The lens displays in any LSP editor; a
  click needs a client that handles `heph.runAction`. (`heph.run` never
  shipped.)
- **Nothing runs.** Answering a lens request lists the file's package and
  resolves its annotated targets; it never runs, builds or attaches.

### The entries cache

A lens or `heph/fileActions` request locates the file
(`LspEngine::locate_file`), then asks for its owning package's resolved
`heph.source` entries (`LspEngine::package_entries`, which is
`Engine::file_package_entries`), under `$/progress` like a listing. Those
entries are cached per package (`entries.rs`), so a request on an unchanged
package lists nothing and reads no target. The other two answers are cached
per directory, so a file in neither kind of package re-walks nothing either:
a directory no package owns, and a resolution that failed (answered as it
failed the first time, and tried again 10 s after it failed, since a
provider's failure may be transient). The symbol scan and the `{…}`
substitution are not cached: they run on every request against the buffer
as it is.

- **Bounded:** 256 packages, least recently used evicted, each remembering
  at most 64 directories it owns (the earliest named forgotten: one walk to
  find its owner again); 256 unowned and 256 failed directories, least
  recently used evicted.
- **Dropped everywhere** when a file that can shape targets in many
  packages changes: a BUILD file (any of the buildfile provider's patterns;
  a new or removed package moves every file below it), a `*.star` or
  `*.bzl` file, the workspace config (`.hephconfig`, `*.hephconfig`,
  `.hephconfig2`, `*.hephconfig2`), or `go.mod` / `go.sum` / `go.work`.
- **Dropped for one package** when any other file changes: the package
  owning its directory, the nearest cached ancestor, located as a lens
  request locates the file (so a path spelled through a link to the root
  drops the same entry). The same change drops every unowned directory at
  or below the file's own (a package there could now own it) and every
  failed one. A change reaches the server as `textDocument/didSave` or
  `workspace/didChangeWatchedFiles`.
- **Watchers:** on `initialized`, heph registers
  `workspace/didChangeWatchedFiles` for `**/<pattern>` of each BUILD
  pattern plus the globs above, only when the client declares
  `workspace.didChangeWatchedFiles.dynamicRegistration`. The answer is not
  awaited: a client that refuses keeps lenses fresh on its own saves only.
- **Backstop:** a client that cannot register watchers never hears of a
  change it did not save (a `git checkout`, another tool's write), so for
  it each entry expires 60 s after it was resolved. With watchers there is
  no expiry.
- **Refresh:** after a change that actually dropped a cached entry, heph
  sends `workspace/codeLens/refresh`, only when the client declares
  `workspace.codeLens.refreshSupport`. A change that dropped nothing sends
  nothing.

`heph/cachedEntries` (test-support builds only) reports how many packages
are cached.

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
| `plugin_member` | after `heph.<plugin>.`, or on the function name | the plugin's functions; under `heph.types.`, every type alias, then the driver namespaces; under `heph.types.<driver…>.`, `Kwargs` where the path names a driver, then the namespaces under it | the function's signature and doc; for an alias, its expansion; for `Kwargs`, its keys and their types, each key the driver requires marked `(required by the driver)` | — |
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
| a top-level call that declared one target (`target(…)`, `tool("go")`) | the address, `//pkg:name`, kind `Object` | the call, on one line, cut at 60 characters | the call |
| a top-level call that declared several (a macro, a loop's `target(…)`) | the call, kind `Function`, one `Object` child per address | `N targets` | the call, for the parent and every child |

A document that does not evaluate answers no call-site symbols: the last good
evaluation's spans no longer match its text. They come back with the next edit
that evaluates. `workspace/symbol` is not served.

### Listed targets

A BUILD file's symbols start with one more: a `Namespace` named `Listed
targets`, detail `N targets`, with one `Object` child per address the engine
lists in the document's package that no call in the buffer declared, sorted.
These are the targets another provider lists in the package (a Go package's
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

Address completion (`//pkg`, `//pkg:name`) and the `Listed targets` container
list through the engine (`LspEngine::list_packages` / `list_targets`), so
every provider answers, as `heph query` would. A package with no BUILD file
completes.

- **Cached.** Each answer is reused for 2 seconds (`RunOptions.listing_ttl`):
  per package for targets, per directory for packages (`//tools/he` and
  `//tools/x` share one walk under `tools`). After that the engine lists
  again, so a package or target added on disk shows up without a restart.
- **Dropped on save.** `didSave` (the server advertises `save` in
  `textDocumentSync`) drops the saved package's targets and the package
  listings of the root, the package and every directory above it.
- **Progress.** A listing can take seconds (`go list`), and the loop answers
  nothing while it runs, so a listing that misses the cache reports
  `$/progress` begin and end. The token is the request's `workDoneToken` when
  it sent one, used once per request; else, when the client advertised
  `window.workDoneProgress`, one the server asks it to create
  (`window/workDoneProgress/create`); else there is no progress at all.
- **Failures** answer empty and are logged (`lsp: listing failed`), not
  cached: the next request tries again.

## Custom requests

A contract an editor extension codes against. Changing a request's params,
result or errors breaks the extension; add a field rather than change one.

### `heph/packageTargets`

Every provider's targets in one package, for a view that lists a folder's
targets. The package need not have a BUILD file: that is the point of the
request.

- **Params:** `{ "uri": "<file or folder URI>", "workDoneToken"?: <token> }`.
- **Package:** the server works it out, since an extension's workspace folder
  may be a subdirectory of the heph root. A folder is the package directory;
  a file names its parent directory (the server stats the path to tell
  which). The package is that directory relative to the heph root, as the
  evaluation names a BUILD file's package.
- **Result:** `{ "package": "<pkg>", "targets": ["//<pkg>:<name>", …] }`,
  sorted. An empty `targets` means the package has no targets.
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

### `heph/fileActions`

The run, test and debug actions one file gets from its package's
`heph.source` annotations, as `heph inspect file` resolves them: for an
editor plugin that draws its own buttons (the
JetBrains gutter icons, the VS Code test explorer). Sibling of
`heph/packageTargets`; the code lenses come from the same rows.

- **Params:** `{ "uri": "<file URI>", "workDoneToken"?: <token> }`. A
  `file:` URI is percent-decoded (`%20` is a space, `%23` a `#`).
- **Result:** `{ "rows": [...], "skipped": [...] }`, the same JSON
  `heph inspect file --json` prints for the file, under the same rules. When
  the file is open, its symbols are scanned from the buffer and each row says
  `source: "buffer"`; otherwise from the file on disk (`"disk"`). A file no
  annotated package holds is not an error: `rows` is empty and `skipped`
  says why. `skipped` is never truncated.
- **Additive-only rows.** The row fields (`addr`, `action`, `label`,
  `scope`, `source`, `command`, `port_slots`, `command_text`, `env`,
  `debug`, `truncated`, `symbols[{name, line, label, command, port_slots,
  command_text}]`), the `skipped` reasons and the `source` and `scope`
  values are shared with `heph inspect file --json` and are additive-only:
  a field or a value may be added, never renamed or removed. Every field is
  always present: an empty `env` is `{}`, `debug` is `null` on a non-debug
  row, never an absent key. A reader treats an unknown `skipped` reason as a
  skip with no detail.
- **Rows have no unique key.** There is one row per `heph.source` entry, and
  a target can carry several, so several rows can share `addr` and `action`
  (plugin-go's `test_run` and `test_debug` companions carry one more entry
  per testify suite). A client must not key rows, or the lens arguments, by
  `(addr, action)`: `label` tells them apart.
- **Errors:**
  - `InvalidParams` (-32602) for a URI that is not a local `file:` URI, a
    path that is not open and does not exist or cannot be read, a directory,
    or a path outside the heph root, a symlink out of it included; the
    message says which.
  - `RequestFailed` (-32803) when the engine fails to resolve the file
    (its package's listing, a target's `get`), with the engine's error.
    A failure is never empty rows.
- **Progress:** resolving lists the file's package, and plugin-go's `get`
  runs `go list`, so it reports `$/progress` like a listing (see
  "Listing").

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
`site` is the classification (its `kind`, and what the resolver read there),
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
