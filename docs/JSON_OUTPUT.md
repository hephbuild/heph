# JSON output

Every heph command that has a result a script or an agent would read offers
it as JSON, through three flags under the `Output` heading of its `--help`:

| Flag | Does |
|---|---|
| `--json` | prints the result as one JSON document on stdout, and nothing else there |
| `--fields a,b` | picks the fields to print, and so what heph computes (implies `--json`) |
| `--jq EXPR` | filters the document through a jq expression (implies `--json`) |

```
heph query -e '//...' --json
heph query -e '//...' --fields +driver,+deps
heph query -e '//... && label(test)' --jq '.[].addr'
heph inspect def //cmd:bin --jq '.target_def.outputs'
heph auth status --jq 'map(select(.state != "ok")) | length'
heph inspect failure //web:e2e --jq '.log // empty'
```

A command opts in one at a time; a command that has not has none of the
flags, and any of them exits 2 (see "Commands without JSON").

## The document

- A **list-shaped** command (`query`, `session list`, `auth status`, …) prints
  one array, a **record-shaped** one (`version`, `inspect failure`,
  `session show`, …) one object. Which of the two a command prints is part of
  its contract: a list with nothing in it is `[]`, and a record with nothing to
  report is `null` with exit 0 (`inspect failure` of a target that never
  failed).
- **Whitespace.** On a terminal the document is pretty-printed. Piped, a
  record is one compact line, and a list is `[`, then one compact element per
  line, then `]`, so `grep` and `head` work on it line by line. What is printed
  never depends on the terminal otherwise.
- **Order.** A list comes in the order the command's text output uses; heph
  promises no other. Sort with `--jq 'sort_by(.addr)'` when it matters. An
  object's keys come in the order the command declares them, whatever order
  `--fields` named them in.
- **Streaming.** A list is written as it is found, so the first element reaches
  the reader before the walk ends, and a slow reader slows the walk instead of
  growing a buffer. Under `--jq` the document is collected first, since a
  filter may need all of it (`length`, `group_by`), so a list is held in
  memory whole: `--jq` costs memory in proportion to the list.
- **Nothing else on stdout.** Under any of the three flags the progress display
  is off, and warnings, prompts, target output and the session line all go to
  stderr. Errors are a message on stderr and the command's exit code, never a
  JSON error object.

### A list that does not complete is left open

A list whose walk did not finish is printed without its closing `]`, so `jq`
rejects it instead of reading a short list as whole, with or without
`pipefail`:

- an error in the middle of the walk;
- a keep-going walk that left packages it could not evaluate (`query`,
  `inspect labels`, `auth status`, …), the same gaps the text output reports;
- a `run` that `--fail-fast` stopped before every matched target ended;
- Ctrl-C (the command's own exit code; 130 only for a `--jq` filter it
  stopped).

The exit code is non-zero and stderr says why. Piped, the elements printed
before it are one per line, so a consumer that wants what there was can still
read them line by line.

### A closed pipe stops the command

A reader that stops early (`| head -1`) closes the pipe: heph cancels the
request and exits 0, so the walk stops there instead of running to the end.
Any other error writing stdout (a full disk) fails the command with a message
naming it.

## `--fields`

Every field of a command, with its tier and whether it is printed by default,
is listed in the command's `--help`, and by `--fields help`, which prints the
table on stdout and exits 0:

```
$ heph query --fields help
Fields of `heph query --json` (* = printed by default):

  FIELD    TIER      DESCRIPTION
* addr     free      The target's address.
* package  free      Its package, as `heph inspect packages` prints it (`a/b`; empty at the root).
* name     free      Its name within the package.
* labels   free      The labels the target declares; null under --candidates.
  driver   free      The driver that runs it; null under --candidates.
  deps     resolved  Its declared inputs (`//pkg:name`, with an output group or filters when it names any), in the order the def declares them; null under --candidates.
  hashin   built     Its input hash, the key of its cache entry; null under --candidates.
```

| Value | Selects |
|---|---|
| `a,b` | exactly `a` and `b` |
| `+a,+b` | the default set, plus `a` and `b` |
| `all` | every field, built ones included |
| `help` | nothing: prints the table above and exits 0 |

Bare and `+` names do not mix: `--fields deps,+driver` exits 2 and names both
spellings, `--fields deps,driver` for exactly those fields and
`--fields +deps,+driver` to add them to the default set. `all` and `help`
combine with either. The flag may be given more than once; its values are
pooled under the same rule, so `--fields deps --fields +driver` is refused
too, and a repeated name is one field. An unknown name, an empty
one (`a,,b`, a trailing comma) or a name in the wrong case exits 2 before
anything runs, listing the valid fields (and the nearest one, for a typo).

**A field is computed only when it is selected.** Its tier says what selecting
it costs, beyond what the command does anyway:

| Tier | Costs |
|---|---|
| `free` | nothing: the command has it already |
| `resolved` | fetching a spec or def the command would not otherwise fetch |
| `built` | hashing inputs, so the target's dependencies build |

The default set is only ever `free` fields, so `--json` alone costs what the
text output costs. `heph query --fields hashin` builds what `hashin` needs;
`heph query --json` builds nothing.

`heph query --candidates` lists targets without resolving them, so every field
read from the target (`labels`, `driver`, `deps`, `hashin`) is `null` there,
whatever `--fields` selects.

## `--jq`

`--jq` runs a jq filter ([jaq](https://github.com/01mf02/jaq)'s dialect) over
the document, inside heph: no `jq` needs to be installed.

- Each result goes on its own line: a string printed raw (no quotes, no
  escaping), anything else as compact JSON. This is `gh --jq`'s rule, so
  addresses and paths come out ready for `xargs`. A filter that produces
  nothing prints nothing and exits 0.
- The filter is compiled while the arguments are parsed. A filter that does
  not parse, or names an unknown function, exits 2 before anything runs, with
  the column of the mistake.
- The filter is pure. `input`, `inputs`, `env`, `$ENV`, `halt` and
  `halt_error` are not available, so a filter cannot read stdin or the
  environment, or exit the process; naming one is a compile error. `now` and
  `debug` (to stderr) are.
- A filter that fails while it runs (`error("x")`, `.a` on a string) exits 2,
  on every command; the results printed before the failure stay on stdout.
- Ctrl-C stops any filter, one that never produces included, and exits 130.

`--jq .` prints the same values as `--json | jq -c .`, keys in the same order.

## Exit codes

| Code | When |
|---|---|
| the command's own | the document was printed; a command's exit code is the same with or without the flags (`auth status` is non-zero unless every row is `ok`, `tool codegen … --check` exits 1 on findings and still prints its record) |
| 0 | `--fields help`; a reader closed the pipe; `inspect failure` of a target with no recorded failure, which prints `null` (its text form exits 1, the one command whose code differs) |
| 2 | a bad `--jq` filter, an unknown `--fields` name, or an output flag on a command without JSON (or on a `run` of an entrypoint), all before anything runs; a `--jq` filter that failed while it ran |
| 130 | Ctrl-C stopped a running `--jq` filter, one that never produces included |

Ctrl-C anywhere else is the command's own cancellation, and keeps the exit
code the command has without the flags (`run` exits 1); a list it was
printing is left without its `]`.

A `--jq` runtime error is 2 even on the codegen commands, where 1 means
"findings", so the two never read alike. It wins over the command's own exit
code: a command that failed and whose filter then failed exits 2.

## Stability

A field that has shipped is never renamed or removed, and never changes type,
tier or whether it is in the default set. A change that would do any of these
adds a new field instead. A consumer ignores fields it does not know, and
treats an enum value it does not know (a `kind`, `state`, `result`) as opaque:
new values come without notice.

No output carries a `schema` or `version` field to check. `heph version
--json` prints `{version, output_contract}`; `output_contract` (1 today)
moves only if the rule above is ever broken.

The rule is checked by `src/commands/json_fields.snap`, and the test over it
only lets lines be added. It pins one line per JSON path of every command:
each field, and each key of a type nested in one, four levels deep
(`sources[].addr`), with its JSON kind (`string`, `number`, `bool`, `any`,
`object`, `K?` for nullable, `[K]`, `{K}` for a map), tier and default
membership; each value of a string enum is a line of its own. Its
`# contract N` header must equal `output_contract`, and only a bump of that
starts a new snapshot. The keys and kinds of a nested type come from the same
serde attributes that write it (`derive(output::Shape)`), except for a type
with a hand-written `Serialize`: its shape is written by hand next to the test,
and nothing checks it against the impl.

Two kinds of output are outside it:

- **`heph inspect spec` and `heph inspect def`** print JSON by default; their
  shape follows the engine's types and is not stable, a debugging view. They
  take `--json` (which also keeps the progress display off) and `--jq`, and
  have no `--fields`.
- **`heph tool config-schema`** prints a JSON Schema by default, stable as
  `docs/CONFIG_SCHEMA.md` describes. It takes `--json` and `--jq`, no
  `--fields`.

All three are compact when piped, like everything else.

Human text inside a field (`session list`'s `now`, a `reason`, a `fix`) may
change wording; the stable signal is the field next to it that a program is
meant to branch on, which each command's doc names.

## Commands

| Shape | Commands |
|---|---|
| list | `query`; `run` (below); `inspect packages`, `labels`, `hashout`, `deps`, `revdeps`, `path`, `states`, `functions`; `auth status`; `session list`; `tool plugins`, `tool cache measure-latency`, `tool scratch ls`, `push`, `pull` |
| record | `version`, `validate`; `inspect hashin`, `outputs`, `failure` (`null` when none), `file` (below); `auth explain`, `auth logout`; `session show`, `session inflight`; `tool gc`, `clean`, `build-fmt`, `resolve-plugins`, `telemetry status`, `coreutils list`, `coreutils which`, `scratch head`, `path`, `rm`; every `tool codegen` command; `tool build-lsp --explain` |
| always JSON, unstable | `inspect spec`, `inspect def` |
| always JSON | `tool config-schema` |

The fields of each are in its `--help` and `--fields help`. Some docs say more
about one command's document: `docs/CODEGEN.md`, `docs/SESSIONS.md`,
`docs/CREDENTIALS.md`, `docs/FAILURE_OUTPUTS.md`, `docs/TELEMETRY.md`,
`docs/LSP.md`.

### `heph run`

`heph run --json` prints one entry per matched target, written as each one
finishes (completion order, not address order). A dependency the selector did
not match gets no entry.

| Field | Default | Meaning |
|---|---|---|
| `addr` | yes | the target's address |
| `outcome` | yes | `cached`, `ran`, `failed`, `blocked` or `cancelled` |
| `cache` | yes | `local`, `remote` or `miss`; null when no cache was consulted (`--force`, caching off, or it failed before the lookup) |
| `remote` | yes | the name of the remote cache a `remote` hit came from |
| `duration_ms` | yes | from the start of its resolution to its end |
| `exit_code` | yes | its process's exit code: 0 for `ran`, the code for a `failed` run; null when nothing ran or a signal ended it. Read from the run's structured exit status, never parsed out of the error text |
| `timed_out` | yes | it failed because its run outlasted its `timeout` |
| `error` | yes | why it failed, on one line; null on success |
| `blocked_by` | yes | for `blocked`: the failed dependency at the root of it |
| `failure` | yes | `{log, out, fixes}`, as `heph inspect failure`; null unless it failed running |
| `outputs` | no | its output files, the set `--list-out` prints, narrowed by `--output`. Its tier is *free* (no spec, def or hash is added), but selecting it costs what `--list-out` does: a remote hit's outputs are downloaded, which the default fields never do. That is why it is not a default |
| `hashin` | no (built) | its input hash |

How the outcome is decided:

- `cached`: no process ran; the result came from a cache (`cache` says which).
- `ran`: it ran and succeeded (`cache: miss`, or null under `--force`). A
  cache hit whose blobs turned out to be gone is rebuilt, and reads as a miss.
- `failed`: its own run failed, or resolving it did (parse, hash, sandbox).
- `blocked`: it did not run because a dependency failed.
- `cancelled`: Ctrl-C stopped the run while it was pending.

The exit code is the one the run has without `--json`, and so is everything on
stderr: failure boxes, the skipped-package report. The list is closed only
when it is whole: every matched target has its entry, the selector walk
skipped no package, and the run was not cancelled. A failed target does not
leave it open; `--fail-fast` stopping the walk, a skipped package and Ctrl-C
do (a cancelled build run exits 1, with or without `--json`). A selector that
matches nothing prints `[]` and fails as it does without `--json`.

When the list cannot be printed whole for a reason of its own:

- A field that cannot be read for one entry (its `outputs` could not be
  listed, say) skips that entry and nothing else: the build carries on, the
  other entries are printed, the list is left without its `]`, and the error
  is printed after the run's summary. The command fails with it unless the
  build failed for itself (a failed target, a skipped package), whose exit
  code it keeps.
- A reader that closes stdout ends the command with exit 0, as for every
  command. Any other error writing stdout cancels the build and is printed
  after the summary; the command exits 1.

`--shell`, `--cat-out`, `--list-out` and `--raw` all want stdout or the
terminal, so with `--json`, `--fields` or `--jq` they exit 2 at parse time.
`--copy-out` and `--output` combine with it. An entrypoint
(`entrypoint = True`) runs a program on your terminal instead of building, so
it has no entry to report: `heph run <entrypoint> --json` is refused once the
selector resolves, before anything runs, naming the target. It is a usage
error, exit 2, like the flags refused at parse time.

### `heph inspect file`

`heph inspect file <path> --json` prints one object, `{rows, skipped}`: the
actions an editor offers for the file (its targets' `heph.source` entries),
and each candidate that made no row. The BUILD-file LSP answers with the same
documents: `heph/fileActions` with these rows and skips, and
`heph/sessions` with the rows of `heph session list --json`. A row field
shared by the CLI and the LSP is held to the rules below in both.

| Field | Meaning |
|---|---|
| `rows` | one per (target, `heph.source` entry) that applies to the file, in the order an editor shows them; `[]` when nothing matches (exit 0) |
| `rows[].addr` | the target |
| `rows[].action` | `test`, `run` or `debug` |
| `rows[].label` | the button's text |
| `rows[].scope` | `file`, `symbols` or `both`: where the buttons appear |
| `rows[].source` | `disk` (the CLI always) or `buffer` (an editor's unsaved text) |
| `rows[].command` | the argv to run, as given: always an array of strings |
| `rows[].port_slots` | indices into `command` of the elements holding a `{port}` token; `[]` when none |
| `rows[].command_text` | `command` shell-quoted into one string, for people |
| `rows[].env` | a sorted map; `{}` when empty |
| `rows[].debug` | `{protocol, transport, path_map}` on a `debug` row, `null` otherwise |
| `rows[].truncated` | the symbol list stopped at its cap |
| `rows[].symbols` | `{name, line, label, command, port_slots, command_text}` per symbol, `line` 1-based |
| `skipped` | `{reason, …}` per candidate that made no row; the other keys depend on `reason` (`--fields help` lists them) |

Every row and symbol field is always present: an empty one is `[]`, `{}` or
`null`, never an absent key. Row fields are additive-only, as everywhere in
this document, and so are the values of `reason`, `source` and `scope`: a value
may be added, never renamed or removed. A reader treats a `reason` it does not
know as a skip with no detail.

Rows have no unique key. Several rows can share `addr` and `action`: there is
one per `heph.source` entry, and a target can carry several (plugin-go's
`test_run` and `test_debug` companions carry one more entry per testify
suite, each a `run` or `debug` row on the same target). `label` tells them
apart; a reader must not key rows by `(addr, action)`.

The text output lists at most 20 `skipped`
lines (under `--explain`), then `N more`; `--json` is never truncated.

A path outside the workspace root, a symlink pointing out of it included, or
a file that does not exist exits 1, naming the path. It builds nothing.

### Commands without JSON

These have no output flags; `--json`, `--fields` or `--jq` on them exits 2.

| Command | Why | Instead |
|---|---|---|
| `heph log` | its output is the log's bytes | `heph inspect failure --json` for the log's path |
| `heph session attach` | a terminal UI | `heph session show --json` |
| `heph inspect deps -i` | a terminal UI | `heph inspect deps --json` |
| `heph auth login` | interactive: it runs sign-in commands that talk to the user | `heph auth status --json` for what needs signing in to |
| `heph tool completions` | its output is a shell script | |
| `heph tool coreutils run` | its output is the applet's; after the applet's name every argument is the applet's | |
| `heph tool build-lsp` (server) | it speaks JSON-RPC on stdio | `--explain … --json` |

Hidden commands without JSON: `gen-docs` (markdown for the docs site),
`__auth-helper` (its stdout is a credential-helper protocol), and the removed
`tool gen-gitignore`, which prints its removal message on stderr and exits 2
whatever it is given, `--json` included.

The list is held by a test that walks every command, hidden ones included:
a new command either opts in or is added to it.
