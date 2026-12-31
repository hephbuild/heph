# JSON output

Every heph command that has a result a script or an agent would read offers
it as JSON, through three flags under the `Output` heading of its `--help`:

| Flag | Does |
|---|---|
| `--json` | prints the result as one JSON document on stdout, and nothing else there |
| `--fields a,b` | picks the fields to print, and so what heph computes (implies `--json`) |
| `--jq EXPR` | filters the document through a jq expression (implies `--json`) |
| `--json-out PATH` | `heph run` only: writes the document to `PATH` instead of stdout, leaving stdout and the display as they are without it; `--fields` and `--jq` shape it, `--json` is refused with it (exit 2) |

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
  report is `null` with exit 0 (`inspect failure` of a target with no
  recorded failure: one that never failed, or one skipped because a
  dependency failed, since only a culprit keeps a record). A target that
  does not exist is `null` with exit 1 (see "An address that does not
  exist").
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
- a cancel: Ctrl-C, or SIGTERM or SIGHUP on a command that a cancel ends
  (`run` and every command that can build under the progress view). A
  cancelled command exits 130, as a `--jq` filter it stopped does.
  `tool build-lsp` and `log -f` are not cancelled by TERM or HUP: they die of
  it. A HUP that heph was started with ignored (`nohup heph run …`) stays
  ignored and cancels nothing.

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
  deps     resolved  Its declared inputs (`//pkg:name`, with an output group or filters when it names any), in the order the def declares them; null under --candidates and for a family the address leaves unbound.
  hashin   built     Its input hash, the key of its cache entry; null under --candidates and for a family the address leaves unbound.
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
  not parse, or names an unknown function, exits 1 before anything runs, with
  the column of the mistake.
- The filter is pure. `input`, `inputs`, `env`, `$ENV`, `halt` and
  `halt_error` are not available, so a filter cannot read stdin or the
  environment, or exit the process; naming one is a compile error. `now` and
  `debug` (to stderr) are.
- A filter that fails while it runs (`error("x")`, `.a` on a string) exits 1,
  on every command; the results printed before the failure stay on stdout.
- Ctrl-C stops any filter, one that never produces included, and exits 130.

`--jq .` prints the same values as `--json | jq -c .`, keys in the same order.

## Exit codes

| Code | When |
|---|---|
| the command's own | the document was printed; a command's exit code is the same with or without the flags (`auth status` is non-zero unless every credential is `ok`, the derived ones it lists only under `--all` included, `tool codegen … --check` exits 1 on findings and still prints its record, `tool clean` exits 1 when `errored` is not 0 and still prints its record) |
| 0 | `--fields help`; a reader closed the pipe; `inspect failure` of an existing target with no recorded failure, which prints `null` (its text form exits 1, the one command whose code differs) |
| 1 | a `--jq` filter that does not compile, before anything runs; a `--jq` filter that failed while it ran; an exact address that does not exist, after `[]` or `null` (see "An address that does not exist" under Commands) |
| 2 | an unknown `--fields` name, or an output flag on a command without JSON (or `--json`, `--fields` or `--jq` without `--json-out` on a `run` of an entrypoint), a `--json-out` path that cannot be opened, all usage errors refused before anything runs |
| 130 | Ctrl-C stopped a running `--jq` filter, one that never produces included |

Ctrl-C anywhere else (and SIGTERM or SIGHUP, where they cancel) is the
command's own cancellation, and keeps the exit code the command has without
the flags: every command that cancels exits 130, where contract 1 exited 1.
A list it was printing is left without its `]`.

A `--jq` error exits 1 on every command, as heph's other failures do
(before this release it exited 2). On the codegen commands, where 1 also
means "findings", a filter that failed before printing anything leaves
stdout empty, as every codegen failure does, and says why on stderr.

## Stability

A field that has shipped is never renamed or removed, and never changes type,
tier or whether it is in the default set. A change that would do any of these
adds a new field instead. A consumer ignores fields it does not know, and
treats an enum value it does not know (a `kind`, `state`, `result`) as opaque:
new values come without notice.

No output carries a `schema` or `version` field to check. `heph version
--json` prints `{version, output_contract}`; `output_contract` (2 today)
moves only if the rule above is ever broken. Contract 2 broke it for
`run` (see "Migrating from contract 1" under `heph run`) and made
`inspect failure`'s `addr`, `hashin` and `failed_at` nullable.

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
| list | `query`; `run` (below); `inspect packages`, `labels`, `hashout`, `deps`, `revdeps`, `path`, `states`, `functions`; `auth status`, `auth login`; `session list`; `tool plugin list`, `tool cache measure-latency`, `tool scratch ls`, `push`, `pull` |
| record | `version`, `validate`; `inspect hashin`, `outputs`, `failure` (`null` when none), `file`; `auth explain`, `auth logout`; `session show`, `session inflight`; `tool gc`, `clean`, `build-fmt`, `resolve-plugins`, `plugin pack`, `plugin check`, `telemetry status`, `coreutils list`, `coreutils which`, `scratch head`, `path`, `rm`; every `tool codegen` command; `tool build-lsp --explain` |
| always JSON, unstable | `inspect spec`, `inspect def` |
| always JSON | `tool config-schema` |

The fields of each are in its `--help` and `--fields help`. Some docs say more
about one command's document: `docs/CODEGEN.md`, `docs/SESSIONS.md`,
`docs/CREDENTIALS.md`, `docs/FAILURE_OUTPUTS.md`, `docs/TELEMETRY.md`,
`docs/LSP.md`, `docs/ATTACH.md`.

### `heph run`

`heph run --json` prints one entry per matched target, written as each one
finishes (completion order, not address order), and one per **culprit**: a
target or source file whose own failure stopped something the selection asked
for. A culprit the selector did not match is still written, with
`selected: false`, and always before any record naming it as `root` or
`root_file`. Any other
dependency the selector did not match gets no entry.

A selected target can get a second record: when it ended `ran` or `cached`
and is then blamed as a culprit (a target depending on it failed on something
it declared), its `failed` record follows and supersedes the first. A reader
that keys records by `addr` keeps the last one.

Each record is output contract 2 (`heph version --json` reports
`output_contract: 2`).

| Field | Default | Meaning |
|---|---|---|
| `addr` | yes | the target's address; null for a source file that did not evaluate, whose path is in `file`. Read `.addr // .file` for a name every record has |
| `file` | yes | the workspace-relative source file that did not evaluate, as its provider reported it (the buildfile provider's `d/BUILD`, say); null on every other record |
| `outcome` | yes | `cached`, `ran`, `failed`, `skipped` or `cancelled` |
| `cache` | yes | `local`, `remote` or `miss`; `none` when the target does not cache (`cache = False`) and ran, failed run included; null when no cache was consulted for another reason (`--force`, or it failed before its run) |
| `remote` | yes | the name of the remote cache a `remote` hit came from; null otherwise |
| `duration_ms` | yes | from the start of its resolution to its end |
| `exit_code` | yes | its process's exit code: 0 for `ran`, the code for a `failed` run; null when nothing ran or a signal ended it. Read from the run's structured exit status, never parsed out of the error text |
| `timed_out` | yes | it failed because its run outlasted its `timeout` |
| `error` | yes | why it failed, on one line; null on success and on `skipped`. Never what failed after the process's exit (a `failure_out` not kept, fixes not written): `failure.not_kept` and `failure.fixes_not_written` carry those (see `docs/FAILURE_OUTPUTS.md`). Its wording is not contract |
| `root` | yes | the culprit, when it is a target: on a failed culprit, the record itself; on `skipped`, the nearest culprit it depends on. Always an address. Null when the culprit is a file (`root_file` names it), and for `ran`, `cached` and `cancelled` |
| `root_file` | yes | the culprit, when it is a source file that did not evaluate: on the file's own record, its `file`; on `skipped`, the nearest culprit it depends on. Always a workspace-relative path. Null when the culprit is a target, and for `ran`, `cached` and `cancelled`. Exactly one of `root` and `root_file` is set on a `failed` or `skipped` record that has a culprit, as `addr` and `file` are on every record |
| `more` | yes | on `skipped`: how many culprits other than its own it also reaches; null elsewhere |
| `path` | yes | on a failed culprit: a shortest chain of addresses from a requested target down to it (see below for when it can differ between runs). On `skipped`: from this target down to the address its culprit was recorded at. Inclusive at both ends; a culprit's is never elided, a skipped record's is elided as the text box elides one (see below); null elsewhere. **Not contiguous when `path_elided` is present**: the gap sits after the second element, so the second and third are not an edge |
| `path_elided` | yes | on a `skipped` record whose `path` was elided: how many addresses were left out of its middle; absent otherwise |
| `selected` | yes | the selector matched it. False only on a culprit written because something selected depends on it; a `file` record is never selected |
| `failure` | yes | `{log, out, not_kept, fixes, fixes_not_written}`, as `heph inspect failure`; null unless it failed running |
| `stage` | yes | on a failed culprit (a target or a file record): the stage of the build that raised it, `eval`, `spec`, `parse`, `link`, `run`, `cache`, `config` or `cli`; null elsewhere |
| `location` | yes | on a failed culprit: `{file, line, col, stale}`, where in a source file it was raised, `file` workspace-relative, `line` and `col` 1-based, `col` counted in chars; `line` and `col` are both null when it names the file alone (a file that failed as a whole). A `parse` or `link` failure points at the target's declaration: the option that caused it, else the call. `file` can be a `.bzl`/`.star` file, for a target a macro declared. `stale` is true when the file changed since it was evaluated: `line:col` is where the declaration was then, and the text there now may be something else (the message ends `(file changed since evaluation)`). A record written before `stale` existed reads it as false. Null when it names no place, and elsewhere (`docs/FAILURE_OUTPUTS.md`) |
| `hints` | yes | on a failed culprit: `[{kind, text}]`, what can be done about it; `kind` is `did_you_mean`, `valid_values`, `declare_tool`, `see_log`, `credential_source` (one per skipped source of `credential_walk`, in chain order, the same text as that source's `hint`), `fresh_invocation_id` (an entrypoint's `--invocation` ID is held by a live invocation: pick a fresh one, or stop the holder), `add_cache_plugin` (a remote cache's scheme is one no configured plugin provides: add that plugin to `plugins:` in `.hephconfig`, or remove the cache from `caches:`; only `heph validate --json` reports it, see below; added within contract 2) or `other`, and `text` is not contract. Empty elsewhere |
| `causes` | yes | on a failed culprit: what its `error` rests on, each on one line, in order: an aggregate's members, or the frames under the failure's own diagnostic (a plugin's host-callback failure: what the host said), outermost first, never what failed after the process's exit (a `failure_out` not kept, fixes not written: see `docs/FAILURE_OUTPUTS.md`). Empty elsewhere. A cause's wording is not contract |
| `truncated` | yes | on a failed culprit: a cap cut something from its record (the message, its causes, a source line); false elsewhere |
| `log_replaced` | yes | on a failed culprit: a newer failed run filled its failure slot again, so the slot's log is no longer this failure's; false elsewhere |
| `streamed` | yes | on a failed culprit: its run's output reached a terminal as it ran; false elsewhere |
| `boundary` | yes | on a failed culprit: the engine boundary its failure crossed innermost (`get_spec`, `get_def`, `link`, `meta`, `execute`, `run`, or one of a run's own steps: `resolve_scratch`, `acquire_scratch`, `resolve_deferred`, `resolve_credentials`, `credentials`, `admit`); null when it crossed none (a source file that did not evaluate, say) and elsewhere. A name, not a closed set: a newer heph may add one, and a reader treats one it does not know as opaque. `credentials` is a failure to acquire or present a credential the target holds |
| `credential_walk` | yes | on a failed culprit that needed a credential none of whose sources applies here: `{addr, sources, more}`, that credential's address and its chain's walk as `heph auth explain --json` reports it, without the material-kind fields `explain` adds. `sources` is `[{index, source, chosen, skipped, hint}]` in chain order: `index` from 0, `source` as `heph auth status` names it (`env(TOKEN)`, a workspace path relative), `chosen` false on each (none applies), `skipped` why the source does not apply, `hint` what to do about it. At most 16 sources; `more` counts those left out, past 16 or shed to keep the record within its cap (`truncated` is then true), 0 when none were. The texts are facts a probe states (a variable's name, a path, a program), never a value, and their wording is not contract. Null on every other failure (a source that applied and then failed, a sign-in a human must run) and elsewhere. `error` then names the credential once and holds no walk |
| `client_unreachable` | yes | on a failed culprit refused before its command started because its exec runner has no route to an endpoint on this host a credential is presented through (`docs/CREDENTIALS.md`, "Runners"): `{credential, component, kind, endpoint, runner, reason}`. `credential` is the credential's address, `component` the presenter serving it (`<plugin>.<local>`), `runner` the runner target's address. `kind` is `loopback` (`endpoint` is `127.0.0.1:<port>`), `helper_socket` (`endpoint` is the socket's path) or `unknown` (a kind this heph does not know). `endpoint` and `reason` are on one line and scrubbed as `error` is; `reason` is what the runner said, and its wording is not contract. Never material. Null on every other failure and elsewhere. Added within contract 2: an additive field |
| `plugin_feature_absent` | yes | on a failed culprit that needs a feature its plugin and this heph do not have between them, or that its plugin does not implement: `{plugin, version, host, feature, reason, upgrade}`. `plugin` is its name in the config, `version` its own (null when no manifest gave one), `host` the host it runs on (`text.lines`; null unless another plugin provides that), `feature` the feature's name, an open set. `reason` is why, a code: `plugin_lacks_feature`, `heph_lacks_feature`, `host_lacks_feature`, `not_implemented`; an open set. `upgrade` is the side whose upgrade helps, `heph` or `plugin`, null when neither does. `error` says who lacks it and what to do. Null on every other failure and elsewhere. A plugin refused while heph loads is not a failed target: the run ends before its first record, with a message on stderr and exit code 1. Added within contract 2: an additive field |
| `error_is_end` | yes | on a failed culprit: its `error` says how its process ended and nothing else (`exit status 1`; `exit_code` and `timed_out` hold that end, typed), so the text box leaves it out under a header that says it; false elsewhere. Known from where the error was made, never read from its words |
| `error_without_end` | yes | on a failed culprit whose `error` says how its process ended beside other words (what a wrapper said: a remedy, a refused write-back): those words without the end, on one line, as the text box shows them under its header; null elsewhere. Its wording is not contract |
| `credential_refresh` | yes | what refreshing its presented credential files ahead of expiry did while it ran, in order: each of the session's `credential_refresh` events for this target, without `consumer`: `{credential, files, via, from, acquired_at, old_expires_at, new_expires_at, attempt, next_attempt_at, outcome}`. `from`, on `refreshed`: `source` (a run of the credential's source) or `store` (another process refreshed first); not `auth explain`'s `refresh.from`, which says where the material a prediction was made from is held. `outcome.kind` is `armed`, `refreshed`, `still_current`, `failed` (with `reason.kind`, and `remedy`: the command that signs in again as argv, left out when signing in would not help), `busy`, `cannot_refresh` (with `reason`), `short_lifetime`, `snapshot_only` (with `reason`: `file_pinned`, `env`, or `runner_pinned`: the files were rewritten but the target's exec runner keeps the ones it started with, so `stopped` does not count it as `refreshed`) or `stopped` (with `attempts`, `refreshed`, `failed`); an attempt repeating the outcome before it is not repeated, and `stopped` counts every attempt. Times are Unix seconds. A newer heph may add a kind or a reason (read an unknown one as `unknown`). Never material. Empty when no presented file was rewritable, and when nothing ran (a cache hit arms nothing). In the session's `events.ndjson` (`docs/SESSIONS.md`) each is a `kind` whose `type` is `CredentialRefresh`, with `consumer`; a reader built before it decodes it as `Unknown`. Added within contract 2: an additive field |
| `outputs` | no | its output files, the set `--list-out` prints, narrowed by `--output`. Its tier is *free* (no spec, def or hash is added), but selecting it costs what `--list-out` does: a remote hit's outputs are downloaded, which the default fields never do. That is why it is not a default. Null on a record that is neither `ran` nor `cached`, and on an entrypoint's own record (it is never built) |
| `hashin` | no (built) | its input hash |

How the outcome is decided:

- `cached`: no process ran; the result came from a cache (`cache` says which).
- `ran`: it ran and succeeded (`cache: miss`, `none` for a `cache = False`
  target, or null under `--force`). A
  cache hit whose blobs turned out to be gone is rebuilt, and reads as a miss.
- `failed`: its own run failed, or resolving it did (parse, hash, sandbox).
- `skipped`: it did not run because a culprit it depends on failed (`root`
  or `root_file` names it). It carries `error: null`: the error is on the
  culprit's record.
- `cancelled`: Ctrl-C, SIGTERM or SIGHUP stopped the run while it was pending.

To find what broke, read the culprits' own records: they are the
`outcome: "failed"` ones, and `select(.outcome == "failed") | .addr // .file`
names each. On a culprit's record `.path` is how the selection reached it.
`.root // .root_file` is a skipped record's culprit.

**The text lines and their fields.** What a run without `--json` prints on
stderr (`docs/FAILURE_OUTPUTS.md`) maps onto the records as below. The
wording of a line is not contract; its field is.

| Text on stderr | In `--json` |
|---|---|
| a failure box's header, `✗ //p:t` (or `✗ d/BUILD`) | a record with `outcome: "failed"`, named by `.addr // .file` |
| the one line of a failure told after its streamed output, `✗ //t · exit status 1 · heph log //t` | the same record, with `streamed: true` |
| the box's message | `error` |
| its source excerpt (`d/BUILD:4:5`) | `location` |
| a hint row | `hints[].text`, with its `kind` |
| a credential's walk, one row per source, `1. env(TOKEN): TOKEN unset → set TOKEN in this environment`, then `+N more sources` | `credential_walk.sources[]` (`index` + 1, `source`, `skipped`, `hint`) and `credential_walk.more`; each row's fix is not drawn again as a hint row, though it is also in `hints` |
| `exit status: 1`, `timed out after 1s (its timeout)` | `exit_code`, `timed_out` |
| a box with no message under its `exit status 1` header | `error_is_end: true` |
| the box's message under an `exit status 1` header, when its `error` also says the end | `error_without_end` |
| `reached by: //a:root → //p:mid → //p:t` | `path` |
| `took down: //a:x, //a:y +3 more` | the `skipped` records whose `root` (or `root_file`) is this culprit: those of matched targets only, where the row may also name a dependency between them |
| `(output not shown here: N lines · heph log //p:t)` | `streamed: true` |
| `log replaced by a newer failed run` | `log_replaced: true` |
| `full log:`, `outputs:`, `fixes written:` | `failure.log`, `failure.out`, `failure.fixes` |
| `failure_out not kept: <why>` | `failure.not_kept` |
| `fixes not written: <reason>` and the error under it | `failure.fixes_not_written`: its `cause` and `detail` |
| `log: heph log //p:t` | the command itself; `failure.log` is the path |
| `– //a:root skipped: //c:y failed` | a record with `outcome: "skipped"`, `root: "//c:y"` |
| `stopped by --fail-fast: …` | the list is left open, without its `]` |
| the last line, `2 failed: //c:y, d/BUILD +3 more (…) · 4 skipped` | `[.[] \| select(.outcome == "failed")]` and its `length`; the skipped count is the number of `skipped` records |
| `! selection incomplete …` | the list is left open |

The totals line names at most five culprits, each cut to 120 columns, then
`+N more`; `--json` has every one.

**Skipped records are a closing batch.** They come from one pass over the
dependency graph at the end of the request, so they are all written once the
run returns, after every other record. Within the batch the order is:

1. the culprits still waiting to learn whether the selection named them, when
   the matched set never completed (in the order they failed);
2. the skipped records, in the order the run gave each target up (its
   dependency's failure reached it; for a target the walk reported only
   later, when it was matched).

So every culprit precedes every record naming it. The batch is in completion
order like the rest of the list, not address order: sort on `.addr` for a
stable one. A reader that stops at the first failure has read none of the
skipped records.

**`path`.** A skipped record's `path` is read off the final graph, as is the
text end report, so it is the same on every run of the same graph. A
culprit's own record is streamed when it fails, so its `path` is *a shortest
path known when it failed*: in rare cases, when a shorter route into it, or an
equally short one that would sort first, was discovered after it failed, it
differs between runs. So with several requested targets above one culprit, it
can start at any of the nearest ones, and at another one than the text end
report of the same run. For a file culprit, the `path` ends at the address
whose lookup evaluated the file (`["//a:t", "//c:y", "//d:t"]`); nothing says
the file defines it. The text box's
`reached by:` row stops one hop earlier, at the declarer, and adds a row for
the last edge: `evaluated while looking up //d:t, a dependency of //c:y`. Its wording,
the elided middle of a long path included (`… 3 more (--json has the full
path) …`), is not contract: read `path` here, not the box.

Skipped records arrive only at request end. A skipped record's `path` is
elided by the box's rule: a path of more than five addresses keeps this
target, the first hop and the last two, and `path_elided` says how many it
left out (`["//a:n000", "//a:n001", "//a:n499", "//a:leaf"]` with
`path_elided: 497`). So the output grows with the skipped count, not with
chain depth × skipped count. The culprit's own record carries its path
whole, which is the one to read for the full chain.

**A broken source file reached by address.** A selection of addresses only
(`heph run //d:t1 //d:t2`) whose source file (`d/BUILD`) does not evaluate gets the file's
record, `failed`, then a `skipped` record for each address, and a closed list;
the run exits 1 through the failure path, with the file's failure box.
Contract 1 reported that as a gap in the selection (a skipped package, the
list left open). A package selection (`//w/...`) over a package whose BUILD
does not evaluate still leaves that package a gap.

#### Migrating from contract 1

- `blocked_by` is removed, and the `"blocked"` outcome is now `"skipped"`:
  a `select(.outcome == "blocked")` matches nothing now, and must become
  `select(.outcome == "skipped")`. `root` (a target) or `root_file` (a file)
  replaces `blocked_by`, and names the nearest culprit, not the failed
  dependency at the far end of the chain.
- `root`, `root_file`, `more`, `path`, `selected` and `file` are added.
- What a failure says is added, as fields any contract may add: on `run`,
  `stage`, `location`, `hints`, `causes`, `truncated`, `log_replaced`,
  `streamed`, `error_is_end`, `error_without_end`, `path_elided`, `boundary`
  and `credential_walk`, the hint kind `credential_source`, and the
  `cache` value `"none"` (a `cache = False` target that ran); on `heph inspect
  failure --json`, `file`, `stage`, `message`, `location`, `hints`, `causes`,
  `truncated`, `message_is_end`, `message_without_end`, `boundary`,
  `credential_walk`, `log_lines` and `log_replaced`. A consumer that ignores fields it does not know needs no
  change for them.
- Refresh ahead is added, as fields any contract may add: `credential_refresh`
  on `run` and on `heph inspect failure --json`, and `refresh` and `expiry`
  on `heph auth explain --json`; in the session's `events.ndjson`, the
  `CredentialRefresh` event, which a reader built before it decodes as
  `Unknown`.
- A run refused for want of a route to the client is added, as a field any
  contract may add: `client_unreachable` on `run` and on `heph inspect
  failure --json`.
- A target that needs a feature its plugin and this heph do not have between
  them is added the same way, on both: `plugin_feature_absent`. In a slot's
  record it is a field that an older heph skips: the rest of the failure
  reads as before.
- `location` gains `stale`, on both: the file changed since it was
  evaluated, so `line` and `col` may no longer point at the place.
- `failure` gains `not_kept` and `fixes_not_written`, and so does `heph
  inspect failure --json`: why a `failure_out` was not kept, and why an
  `in_place` write-back wrote nothing, typed, each error a string array of
  its chain's frames. Neither is in `error` or `message`.
- A culprit the selector did not match is now written, with
  `selected: false`. A consumer that wants only what it asked for filters on
  `.selected`.
- A source file that did not evaluate is a record with `addr: null` and `file`
  set. Name a record with `.addr // .file`.
- Skipped records are written at the end of the request, as a closing batch,
  not as each target is given up, and carry `error: null`. A reader that
  stops early (`first(select(.outcome == "failed"))`, `head -1` on `--jq`)
  misses them.
- An address-only selection that hits a source file that does not evaluate
  fails through the failure path (exit 1, a closed list), where it reported
  a selection gap.
- `heph validate --json`'s `problems` are objects, where they were strings:
  `check`, `addr`, `file`, `error`, `stage`, `location`, `hints`, `causes`,
  `truncated` and `boundary`, with `run`'s meanings, and `stage` null for a
  check's own finding (see `heph validate` below). The string a consumer
  read is now `.problems[].error`, which no longer starts with the chain of
  the engine's boundaries (`get_def: //a:top: get spec: …`).
- `heph inspect failure --json`'s `addr`, `hashin` and `failed_at` are
  nullable: `addr` is `null` on a source file's record (its path is in
  `file`), and `hashin` and `failed_at` on every failure before the run. A
  reader that indexes them must accept `null`. See `heph inspect failure`
  below.
- `heph inspect failure --json <addr>` for a target that does not exist
  still prints `null`, but exits 1 with `error: no target …` on stderr. It
  exited 0, as for a target with no failure recorded; a script that read
  exit 0 as "no failure" must now tell exit 1 apart (see "An address that
  does not exist").
- `heph inspect deps --json` gains `missing` on each element: null when the
  ref resolves, set when it names no target. A target with a declared dep
  that does not exist still lists every dep, then exits 1. A consumer that
  ignores fields it does not know needs no change for the field, but must
  not read exit 1 as "no list" (see `heph inspect deps`).
- A cancelled command (Ctrl-C, SIGTERM or SIGHUP) exits 130, also when a
  failure had already failed it. It exited 1. A cancel that `--fail-fast` made
  after a failure is not a user's, and exits 1.
- SIGTERM and SIGHUP used to kill heph by the signal (status 143 for TERM,
  129 for HUP, no summary). For `heph run` and every command that can build
  under the progress view, they now cancel as Ctrl-C does: the work in flight
  is cancelled, the summary is printed, and the command exits 130; a second
  one aborts. `heph tool build-lsp` and `heph log -f`, which a cancel would not
  end, still die of them.

The exit code is the one the run has without `--json`, and so is everything on
stderr: failure boxes, the skipped-package report. The list is closed only
when it is whole: every matched target has its entry, the selector walk
skipped no package, and the run was not cancelled. A failed target does not
leave it open; `--fail-fast` stopping the walk, a skipped package and a
cancel do. A cancelled build run (Ctrl-C, SIGTERM or SIGHUP) exits 130, with
or without `--json`, and so does one that a failure had already failed. A
selector that matches nothing prints `[]` and fails as it does without
`--json`, and so does one that names an address that does not exist
(`-e '//p:a || //p:typo'`), before anything builds.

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
`--copy-out` and `--output` combine with it.

`--json-out PATH` writes the same document to `PATH` instead, as the run
goes, one record per line, under the same rules (a list cut short has no
`]`). `PATH` is opened like a shell's `>`: created, or truncated, before
anything builds, so pointing it at a workspace file empties that file. A
relative `PATH` is relative to heph's working directory, as `--copy-out`'s
is, not to `HEPH_CWD`. A path that cannot be opened (a missing directory, a
directory) exits 2. stdout, stderr and the display are what they are without
it, so it combines with `--shell`, `--cat-out`, `--list-out` and `--raw`, and
the TUI stays on. `--fields` and `--jq` shape the file; `--json` with it exits
2. When the file cannot be written, the run's own failure (a failed target or
dependency, an entrypoint's non-zero exit, heph failing to invoke it) keeps
its exit and the write error is logged; otherwise (the run succeeded, or was
stopped before an entrypoint's program exited) the write error is the
command's (exit 1). A write error stops the run itself, and a dependency that
had failed is still reported, and exits, as it would without `--json-out`.

A run that fails before its first record (a config heph cannot load, say)
leaves the file empty, or holding a `[` with no `]` when the list had started.
A client reads "no record, list not closed" as an early failure of heph's
own, whatever the exit code says, and shows the run's stderr. A usage error
refused before the file is opened (an unknown flag, an address that does not
parse; exit 2) leaves `PATH` as it was: give each run a fresh path, or empty
it first.

An entrypoint (`entrypoint = True`) runs a program on your terminal, which
owns stdout: `heph run <entrypoint> --json` is refused once the selector
resolves, before anything runs, naming the target and `--json-out`. It is a
usage error, exit 2, like the flags refused at parse time. Its JSON goes to a
file: under `--json-out`, the list holds a `failed` record (`selected: false`)
for each dependency that failed, then the entrypoint's own record, last:
`ran` (`exit_code` 0) when its program exited 0; `failed` when it exited
otherwise (`exit_code`, `error` its end, `error_is_end`, `stage: "run"`) or
heph failed to invoke it (a culprit record, `root` itself); `skipped` naming
the failed dependency in `root`; `cancelled` when the run was stopped before
the program exited. The entrypoint is never built, so its record's `outputs`
is null, even when `--fields` names it. The list is closed unless the run was
cancelled. A file with no entrypoint record is an early failure (above), not
`fresh_invocation_id`. The program's own stdout and stderr are untouched. `--prepare`, below, also has a
record.

### `heph run --prepare`

`heph run <addr> --invocation <ID> --prepare --json` of an entrypoint builds
what the run needs, invokes nothing, and prints one `PrepareEntry` record
(`docs/ENTRYPOINTS.md`). Without `--json`, `--prepare` prints a short
`key: value` block, which is not a contract. With `--json-out PATH` instead
of `--json`, the block is printed on stdout and the record written to `PATH`.
Every field is printed:
`--fields` names `run`'s own fields, so it is refused with `--prepare`
(exit 2); `--jq` filters the record as usual.

```json
{"addr": "//parser:parser_test_debug@test=parses_empty", "invocation": "vsc-7f3a",
 "sandbox": "/home/me/.heph/sandbox/parser/__invoke/parser_test_debug_3f9a1c/id-vsc-7f3a/ws",
 "endpoints": [{"name": "debug", "protocol": "gdb-remote", "address": "127.0.0.1:41234",
   "source_map": [{"origin": "relative", "from": "", "to": "/home/me/repo"},
                  {"origin": "invocation", "from": "/home/me/.heph/sandbox/parser/__invoke/parser_test_debug_3f9a1c/id-vsc-7f3a/ws", "to": "/home/me/repo"}],
   "program": "/home/me/.heph/sandbox/parser/__invoke/parser_test_debug_3f9a1c/id-vsc-7f3a/ws/parser/test_bin"}]}
```

| Field | Meaning |
|---|---|
| `addr` | the target's address, with the params it was bound with |
| `invocation` | the `--invocation` ID |
| `sandbox` | the workspace directory the run will use inside the invocation sandbox: a plain `<home>/sandbox/…` path on every platform |
| `endpoints` | one entry per declared endpoint, sorted by name |
| `endpoints[].name`, `protocol` | as declared. `protocol` is the label a client acts on |
| `endpoints[].address` | `127.0.0.1:<port>`: the port from `--endpoint`, else the declared default. What the target's `${endpoint:<name>}` renders |
| `endpoints[].source_map` | always two entries, in this order: `{origin: "relative", from, to}` maps the workspace-relative paths a compiled output carries, and `{origin: "invocation", from, to}` maps the absolute paths an interpreter in the sandbox reports. `to` is the workspace root on this host |
| `endpoints[].program` | the staged path of the endpoint's `program` dep inside the sandbox; null when the endpoint names none |

The paths are predictions: they exist once the run has staged its inputs,
which is before the debugger listens. The record is add-only like any other.
A path that is not UTF-8 cannot be carried: `--prepare --json` then fails
(exit 1), naming the path; without `--json` it is printed as is.

A failed `--prepare` exits 1, as a failed run does, and with `--json` writes
nothing to stdout: there is no failure record. Its error text on stderr is
not a contract. An invocation ID a live run holds (`InvocationInUse`) is
refused when the run starts without `--prepare`: exit 1, and under
`--json-out` the entrypoint's record is `failed`, carrying a hint of kind
`fresh_invocation_id`. A client reads that kind, never the message, and
retries with a fresh ID (see [`ENTRYPOINTS.md`](ENTRYPOINTS.md#naming-the-sandbox---invocation)).

### `heph validate`

`heph validate --json` prints one record, `{problems, warnings}`, whether or
not the checks passed; a problem still fails the command (exit 1), and its
boxes are on stderr as without `--json`. `warnings` are the lines the checks
printed, each a string. `problems` has one object per box, in the order the
boxes are drawn, with `heph run --json`'s fields and their meanings:

| Field | Meaning |
|---|---|
| `check` | the check that found it: `link` (resolving and linking every target in scope), `codegen_overlap`, `gitignore`, `listed_facts`, `shadowed_check`, `plugin` (a Starlark plugin's modules do not evaluate) or `config` (see below). A failure several checks met is reported once, under the first |
| `addr` | the target it is about: a failure's culprit when that is a target, the target a finding names (for an overlap, the first of the two); null when it is about a file or names neither |
| `file` | the workspace-relative file it is about: a source file that did not evaluate, or `.gitignore`; null otherwise |
| `error` | what is wrong, on one line. Its wording is not contract |
| `stage` | as `run`'s; null for a check's own finding, which no stage raised |
| `location` | as `run`'s; a shadowed check is located where it was declared |
| `hints`, `causes`, `truncated`, `boundary` | as `run`'s; `boundary` is null for a finding |

A remote cache whose scheme no configured plugin provides stops the engine
before any check runs (`docs/CREDENTIALS.md`). `validate --json` still prints
its record, with that refusal as its one problem: `check` and `stage`
`config`, `addr` null, `file` `.hephconfig`, `error` naming the cache and
its scheme, and one hint of kind `add_cache_plugin` whose `text` is the
remedy. It exits 1, as any problem does. heph knows no plugin by the schemes
it would serve, so the hint says where the plugin goes, never which one.
Added within contract 2: an additive `check` and hint kind.

```json
{"check":"config","addr":null,"file":".hephconfig","error":"remote cache `shared` uses the scheme `s3://`, which no configured plugin provides","stage":"config","location":null,"hints":[{"kind":"add_cache_plugin","text":"add the plugin that provides `s3://` to `plugins:` in `.hephconfig` (…), or remove the cache `shared` from `caches:` (…)"}],"causes":[],"truncated":false,"boundary":null}
```

The other commands print no record for it under `--json` (an early failure,
above); its text is on stderr.

### `heph inspect failure`

`heph inspect failure <addr> --json` prints one record: a culprit's last
recorded failure and where its slot kept each part (`docs/FAILURE_OUTPUTS.md`
has the example).

| Field | Meaning |
|---|---|
| `addr` | the target's address; null on a source file's record |
| `file` | the workspace-relative file that did not evaluate; null on a target's record |
| `slot` | the failure slot's directory, absolute |
| `stage` | `eval`, `spec`, `parse`, `link`, `run`, `cache`, `config` or `cli`; never null. Synthetic on a slot whose `diagnostic.json` is missing (its write never landed) or not one this heph reads (another version or fill): `run` when the target ran, else `eval` |
| `message` | what went wrong, on one line; never null. Never what failed after the process's exit, as `error` on a `run --json` record: `not_kept` and `fixes_not_written` carry those. Its wording is not contract. Synthetic on such a slot (see `stage`): `no diagnostic kept (the slot's diagnostic.json is missing or unreadable)` |
| `location` | `{file, line, col, stale}` in a source file, as on a `run --json` record (`line` and `col` both null when it names the file alone); null when it names no place |
| `hints` | `[{kind, text}]`; a hint's wording is not contract |
| `causes` | what `message` rests on, each on one line, as on a `run --json` record; a cause's wording is not contract |
| `truncated` | a cap cut something from the record |
| `message_is_end` | `message` says how the process ended and nothing else, as `run --json`'s `error_is_end`; false on a slot with no `diagnostic.json` this heph reads (see `stage`) |
| `message_without_end` | when `message` says how the process ended beside other words, those words without the end, on one line, as `run --json`'s `error_without_end`; null otherwise. Its wording is not contract |
| `boundary` | the engine boundary the failure crossed innermost, as `run --json`'s `boundary`; null when it crossed none, and on a slot with no `diagnostic.json` this heph reads (see `stage`) |
| `credential_walk` | `{addr, sources, more}` when no source of a credential it needed applies here, as `run --json`'s `credential_walk` (at most 16 sources, `more` the rest); null otherwise, and on a slot with no `diagnostic.json` this heph reads |
| `client_unreachable` | `{credential, component, kind, endpoint, runner, reason}` when the run was refused before its command started because its runner has no route to an endpoint on this host a credential is presented through, as `run --json`'s `client_unreachable`; null otherwise, and on a slot with no `diagnostic.json` this heph reads |
| `plugin_feature_absent` | `{plugin, version, feature, reason, upgrade}` when the target needs a feature its plugin and this heph do not have between them, as `run --json`'s `plugin_feature_absent`; null otherwise, and on a slot with no `diagnostic.json` this heph reads |
| `credential_refresh` | what refreshing its presented credential files ahead of expiry did during the failed run, as `run --json`'s `credential_refresh`: its last 32 events, counted within the record's cap, the oldest shed first (`truncated` is then true). Empty when nothing was refreshed ahead, and on a slot with no `diagnostic.json` this heph reads |
| `hashin` | the input hash of the run that failed; null for a failure before the run |
| `failed_at` | when it failed, ms since the Unix epoch; null for a failure before the run |
| `log` | the run's full process log; null when it kept none, for a run that wrote nothing, and for a failure before the run |
| `log_lines` | how many lines `log` holds; null with no log |
| `log_replaced` | a newer failed run filled the slot again while it was read |
| `out` | the `failure_out` matches; null when none matched |
| `not_kept` | why the `failure_out` matches were not kept: the keep's error chain as a string array, one frame per error, outermost first, each on one line; null when they were kept or there were none to keep. Its wording is not contract |
| `fixes` | the list of files an `in_place` write-back changed; null when none |
| `fixes_not_written` | `{cause, detail}`: why the `in_place` write-back wrote nothing; null when it wrote, or had nothing to write. `cause` is `signal`, `high_exit`, `moved_source`, `frozen`, `write_failed`, or `unknown` (a cause this heph does not know, or a record that kept none). `detail` is what the refusal or the failed write said: its error chain as a string array, one frame per error, outermost first, each on one line; null when it said nothing. Its wording is not contract |

`heph inspect failure //d:t` for a target whose source file did not evaluate
answers with the file's record: `addr` null, `file` `d/BUILD`. It answers for
culprits only: for a target skipped because a dependency failed it prints
`null` (exit 0), as for one that never failed. The run's own `--json` carries
the skipped target's `root` and `path`. For a target that does not exist it
prints `null` and exits 1 (see "An address that does not exist").

### `heph inspect file`

`heph inspect file <path>[:<line>] --json` prints one record, `{file, line,
rows, skipped, with_entries, explain}`: the targets attached to the file, each
row's `argv` ready to exec and its `cwd`, why rows are missing (`skipped`,
each with a typed `reason`), and with `--explain` why each nearby target did
or did not attach, and the names in the file's directory that are not UTF-8
(`explain.non_utf8_names`, each invalid byte written `\xNN`; nothing attaches
to them). Every optional field is present, `null` when unset. No row
is `rows: []` and exit 0; a path outside the workspace, a directory or a
missing file prints `null` and exits 1. `docs/ATTACH.md` has every field and
code.

`heph query` has the same declarations as opt-in fields, outside its default
set: `doc` (`{title, body}`), `params` (`{name: {default}}`), `attach` (the
entries as declared) and `endpoints` (`[{name, protocol, port}]`, sorted by
name):

```
heph query --fields addr,doc,params -e 'label(test-entrypoint)'
```

### `heph auth explain`

One record: `{addr, sources, caches, refresh, expiry}`. `refresh` and
`expiry` were added within contract 2 (additive). `refresh` is always
present: when `explain` cannot predict, its `mode` is `not_predicted` and
its `reason` says why. A heph that predates `not_predicted` left `refresh`
out instead, so a reader still accepts it absent. `expiry` is absent when
nothing holds the material yet, since `explain` acquires nothing.

| Field | Default | Meaning |
|---|---|---|
| `refresh` | yes | a prediction, from the function a run's timer uses, of how the held material is kept current through its presentation: `{mode, reason, parents, no_jwt_exp, lead_secs, point, from}`. `mode` is `file_rewrite` (a presented file is rewritten ahead of expiry), `on_demand` (a helper fetches on each call), `snapshot`, or `not_predicted`. `reason`, when not the plain case: `no_expiry`, `no_qualifying_file` (only an environment variable carries it) or `short_lifetime` (paced by the 15 s floor); on `not_predicted`, `nothing_held` (`explain` acquires nothing; a run or `heph auth login` does), `depends_on_parent` (the store holds material for the credential, but its key depends on the credentials in `parents`, which `explain` does not acquire, or on the target its source names, which it does not read or run; a key `explain` can compute from the parents' declarations is looked up exactly, and found material is predicted from) or `render_failed` (the presentation cannot be rendered without a build; the warning on stderr says why, and `expiry` is still reported). A newer heph may add a mode or a reason. `no_jwt_exp`, on `no_expiry` when the source names a JWT: `not_a_string`, `not_a_jwt`, `too_large`, `not_base64`, `not_json`, `no_exp`, `not_an_integer`, `past` or `too_far`. `lead_secs` and `point` (RFC 3339), on `file_rewrite`: how far ahead of expiry, and when, before a run's jitter of at most 30 s earlier. `from`: `process` or `store`, where the material the prediction was made from is held, `nothing` on `nothing_held` and `depends_on_parent`. `parents`, on `depends_on_parent` only: those addresses, in declaration order. It is named as `run`'s `credential_refresh[].from` is, with other values: that one says where refreshed material came from (`source` or `store`) |
| `expiry` | yes | `{at, origin}`: the held material's expiry (RFC 3339) and where it came from, `source` (as reported), `ttl` (a declared `ttl`) or `jwt_exp` (the JWT's `exp` claim); absent when it has none |

### `heph auth login`, `auth status`, `auth logout`: sign-in fields

`heph auth status --json` lists the same credentials as its table: root
credentials, plus derived ones under `--all` or named by address. Each
element's `derived` (always present) says which it is; the count of those
left out goes to stderr, not into the document. `heph auth login --json`
without an address records only sign-ins to root credentials unless `--all`.
See `docs/CREDENTIALS.md` for what makes a credential derived.

`heph auth login --json` prints one record per sign-in, in the order they
ran: `{addr, source, outcome, ran, sign_in, choice_unavailable}`. **`outcome`
is an open enum**: `ran` (the source's sign-in commands ran), `signed_in` (a
source that signs in itself did), `applies` (another sign-in landed while
this one waited) and `choice_unavailable` (a choice needed a terminal; the
command exits 1) are today's values, and a newer heph may add one without
notice. A consumer accepts a value it does not know rather than failing on
it, treats it as opaque, and branches on the exit code for whether the
command succeeded. `sign_in` is present on `signed_in`, `choice_unavailable`
on `choice_unavailable`, `ran` when commands ran.

The other enums of the sign-in fields are open the same way:
`sign_in.selections[].from` on `login` and `status` (`declared`, `env`,
`only`, `other`, `prompt`, `stored`), and `credentials[].signed_out[].outcome` on
`logout` (`signed_out`, `not_signed_in`). See `docs/CREDENTIALS.md` for what
each field says.

### `heph query` on a broken source file

`heph query <addr> --json`, naming one address, on a target whose source
file does not evaluate prints `[]`, a closed list, and exits 1 with
the file's failure box on stderr, as `heph run` does. It does not report a
selection gap: the address named one package, and that package's file is the
culprit.

### An address that does not exist

`heph query <addr>` naming an exact address, and every `inspect` command that
takes one (`spec`, `def`, `deps`, `revdeps`, `path`, `hashin`, `hashout`,
`outputs`, `failure`), first checks that the target exists. When it does not, the
command prints `[]` (a list) or `null` (a record: `inspect spec`, `inspect
def` and `inspect failure`), and exits 1 with `error: no target `x` in
package //p` and its suggestions on stderr. `inspect failure` reads the
failure slot first and checks only when there is none, so a slot still
recorded for a target since deleted prints as any other.

So the exit code tells the two empty answers apart: `[]` with exit 1 means
the address was not found, and `[]` with exit 0 means the target exists and
has nothing to list (no deps, no dependents). Likewise `inspect failure`'s
`null`: exit 1 for a target that does not exist, exit 0 for one with no
recorded failure. Before contract 2, `query` and
`inspect revdeps` printed `[]`, and `inspect failure` printed `null`, and
each exited 0 for a missing target.

### `heph tool plugin list`

One element per registered plugin, sorted by name; each component under the
full name it is reachable by (`<plugin>` or `<plugin>.<local>`), each list
sorted. `heph tool plugins`, which printed the same rows up to `sources`, is
removed.

| Field | Meaning |
|---|---|
| `name`, `source` | the plugin's name, and where it came from (`builtin plugin "fs"`, or a manifest plugin's name, version and manifest). `source`'s wording is not contract. A manifest that cannot be read names no plugin: `name` is then the same as `manifest`, and `status` is `failed` |
| `provider` | its provider; null when it has none |
| `drivers`, `runners` | its drivers and exec runners |
| `functions` | its functions, as a source file calls them: `heph.<plugin>.<fn>` |
| `hooks` | how many hooks it registered |
| `cache_backends` | its remote cache backends, each `{name, schemes, https_hosts}`: `schemes` are the URI schemes it serves, without `://` (`["s3", "s3a"]`). A cache whose URI has one of them needs this plugin in `plugins:`. `https_hosts` are the `https://` hosts it claims, each `{suffix, hosts}`: the host suffix, and the patterns (`*` a run within one label, `**` any run, `{name}` a non-empty one) of the hosts under it that are claimed. A cache on a claimed host is refused, naming the URI on the backend's scheme |
| `presenters`, `sources` | its credential presenters and credential sources (see `docs/CREDENTIALS.md`) |
| `hosts` | the hosts it provides, for other plugins to run on, each `{name}`. Those it runs on itself are in `runs_on` |
| `version` | a manifest plugin's own version; null for a builtin |
| `description` | what its manifest says it is, on one line, with control characters escaped and a long one cut; null when it says nothing, for a builtin, and for a plugin that did not load |
| `status` | `ok`; `partial` when at least one feature is off between the plugin and this heph (`runs_on[].features.off`); `refused` when it is not loaded, as `refused` says; `failed` when it is not loaded for any other reason, as `error` says. An open set: accept one you do not know |
| `error` | why it did not load, `{at, module, missing_host, message}` (`missing_host` is `{host, plugin, url}` when it runs on a host whose plugin the config lacks, with `url` for `heph tool plugin add` or null; null otherwise), when `status` is `failed` (its manifest cannot be fetched or read, an option is wrong); null otherwise. The same object as `error` of `heph tool plugin check`: `at` the failing statement of the plugin's own source (`@<name>/<relpath>:<line>`) and `module` that source (`@<name>/<relpath>`), each null for an error that is about none, and `message` the whole of it, on one line here, whose wording is not contract. Such a row has no components, hosts or assets, and the command still exits 0 |
| `runs_on` | each host its entries run on, sorted by name, `{name, plugin, version, requires, kinds, protocol, features}`: the host's `<plugin>.<local>` name, the plugin that provides it (null for heph's own `core.native`) and that one's version (null for a builtin), what the plugin requires of it in the host's own format (any JSON value), and the `entries` kinds it runs. Empty for a builtin. The last two are null where the plugin and heph have no protocol number to agree on, as a Starlark plugin |
| `runs_on[].protocol` | the plugin protocol, `{picked, plugin, heph}`: the number in use, and the lowest and the highest that each side speaks (`[1, 9]`) |
| `runs_on[].features` | `{on, off, not_implemented}`. `on`: the names in use. `off`: each `{name, side, reason, upgrade, differs_at, effect}`: `side` provides it (`heph`, `plugin`), `reason` is a code (`predates`, `differs`, `not_built`, `host`, `switch`, `unknown`; accept one you do not know), `upgrade` the side whose upgrade turns it on or null, `differs_at` the first number the two define differently (null unless `reason` is `differs`), `effect` what comes of it (null for a feature this heph does not know; its wording is not contract). `not_implemented`: each `{name, components, effect}` that is in use and that these components do without; it does not count for `status` |
| `skipped_entries` | the `entries` keys of its manifest this heph does not know, sorted: a kind of component a later heph added, which this one does not load. Empty for a builtin |
| `manifest` | where `.hephconfig` pins its manifest: a url without userinfo or query, or a path relative to the workspace root; null for a builtin |
| `assets` | each asset by name, `{name, startup, fetched, url, platform}`: named by `entries` and fetched at load, or lazy; whether it is in the plugin store (null for a `local` asset); the resolved url without userinfo or query (null for a `local` asset); the selected variant's platform, `linux/amd64` (null for a platform-less one). Empty for a builtin |
| `local` | whether its assets are `local`: used in place, and live |
| `refused` | why this heph does not load the plugin, `{reason, feature, upgrade, message}`; null for a loaded one. `reason` is a code (`built_before_protocol`, `plugin_too_new`, …; accept one you do not know), `feature` the feature it is about or null, `upgrade` the side whose upgrade helps (`heph`, `plugin`, or null), `message` what to do, whose wording is not contract. Such a row has no components, hosts or assets, and the command still exits 0 |

`cache_backends` (with its `https_hosts`), `presenters` and `sources` were
added in contract 2; a plugin with none has an empty list. The command works while a configured
cache's plugin is missing, which is when it is most wanted: it lists what is
configured, and the missing scheme is in nobody's `schemes`.

`heph tool plugin check` has `runs_on`, `hosts`, `description`, `status`,
`refused` and `error` as here, and `skipped_host_keys`: the keys in the
manifest's `host` that this heph does not know and skips, each `{host, key}`,
sorted.

### `heph inspect deps`

One element per input the target's def declares, in the order it declares
them.

| Field | Meaning |
|---|---|
| `ref` | the input's reference: the target, with its output group and filters when it names any (`//pkg:name\|out`) |
| `missing` | why the ref resolves to no target (`no target `x` in package //p`); null when it resolves. Its wording is not contract: branch on null |
| `origin` | where the target declared the input: the option it is listed in (`deps`, `runtime_deps`, `hash_deps`, `tools`, `scratch`, `credentials`, `runner`) or the reference it came from (`read` for `${read://…}`, `src` for `${src://…}`, `runtime_read` for `${runtime_read://…}`); null when the driver did not say. New values come without notice |
| `hashed` | whether the input's content reaches the target's cache key: false for a `${runtime_read://…}` reference, whose value is read only when the target runs, and for a credential |

The text output (one ref per line) is unchanged; `origin` and `hashed` are in
the JSON only.

A target with a declared dep that does not exist still lists its deps: the
list holds every ref of the target's own def, with `missing` set on each that
does not resolve, and is closed. The command then exits 1 with the first
missing ref's error. Every `missing` is null on a run that exits 0.

### `heph inspect hashin`

`{addr, hashin}`. With `--inputs` the record gains all that the key holds
([CACHE_KEYS.md](CACHE_KEYS.md#what-the-key-holds)), so two runs with different
keys print different documents. Without it none of these is written:

| Field | Meaning |
|---|---|
| `key_format` | the key's format, which the `hashin` begins with (`k4`) |
| `driver` | the driver's name |
| `def_hash` | the driver's hash of the target's definition, in hex. It covers the options that decide the output, whichever those are for the driver. `heph inspect def` prints what the driver read |
| `references` | each kind of `${…}` that heph resolves in the target's options, once, `{kind, text}`: `kind` is `read`, `runtime_read`, `src`, `resource` or `endpoint`. `text` is the whole reference, such as `${resource:cpu}`, for a `resource` or an `endpoint`, and null for the others: the key holds no address there, and what a `read` or a `src` brings is among the `inputs` |
| `outputs` | each output group the target declares, `{group, paths}`, sorted by group |
| `support_files` | the support files it declares, a list of paths |
| `inputs` | the record of what each hashed input contributes to the key, in input order |

A path, in `outputs` and in `support_files`, is `{kind, path, collect}`: `kind`
is `file`, `dir` or `glob`, `path` is from the workspace's root, and `collect`
is whether heph collects it from the sandbox after the run. Paths are sorted by
kind, then path. These are the paths the target declares; `heph inspect outputs`
lists the files a run made.

The text output has, after the key, the lines `driver …` and `def_hash …`, one
`reference …` per reference, `output|<group>` per group with an indented line
per path (`file p/k.txt`, and `not_collected` behind one that is not), and
`support_files` with its paths when there are any. Then comes one
line per input (`//p:a (via //p:G|lib) id=dep|one selection=all`, and
`address_keyed` after the id when the key holds the address, then `not_staged`,
`staging=…`, `unpack_root=…`, `role=…` and `annotations={…}` where they are not
`copied`, `dep` or empty) and one indented line per entry under it.

An input's record:

| Field | Meaning |
|---|---|
| `addr` | the dep, without its selection or filters |
| `mode` | how the target takes it: `standard`, `link` or `tool`. The key holds a `tool`'s package |
| `via` | the outermost group it was selected through, `{group, name, reason}`: `name` is its dep name there (or the selection an unnamed group passed through); `reason` is `selected`, or `transitive_all_names` for an input inherited from the `transitive` of a member of a group with named deps, whatever name was selected. Null for the target's own input |
| `origin_id` | the driver's own id for where the run reads the input, which the key holds as it is. Compare it, never parse it: its form is the driver's and can change. Inputs that share one are keyed in no order |
| `address_keyed` | true when the key holds `addr` whole: the run is told which target produced the input, so renaming that target reruns |
| `staged` | whether the input's files are in the sandbox. False for one that is only in the key, such as a `hash_deps` |
| `staging` | how they get there: `copied`, `read_only` (links to shared files) or `read_only_per_file`. An input that says nothing is `copied` |
| `unpack_root` | the directory of the sandbox the input is unpacked in, or null |
| `role` | what the input is to heph: `dep` (a tool and a `${read://…}` too), `runner`, `src` or `driver`. The schema also has `scratch`, `credential` and `runtime_read`, whose inputs are in no key |
| `annotations` | what else the driver notes on the input, by name. heph reads none of them |
| `selection` | the output group the reference selects, or `all` |
| `selected_group` | the same, but null for all of them, which tells them from a group named `all`. The text output adds `selected_group=all` for such a group and otherwise leaves this out |
| `filters`, `filters_ignored_by_content` | the reference's filters, sorted, which the key binds; the key still reads the whole selected artifacts, so an edit elsewhere in them reruns |
| `keyed_on` | what the dep's entries are made of: `output`, its real output hashes, or `inputs`, its own input hash, for a dep with `cache.key_on = "inputs"`. With `inputs` each `hashout` under `keyed` stands in for the real one, and a change of the dep's output alone reruns nothing. Absent, in the output of an older heph, means `output`. The text output says `keyed_on=inputs` on the dep's line, and nothing for `output` |
| `keyed` | each entry the key reads, `{group, kind, hashout, reason}`, sorted by group and kind: `kind` is `output` or `support`; `reason` is `selected_group`, `all_groups`, or `support_always_keyed` (a dep's support files are keyed whatever the selection) |
| `skipped` | each output group of the dep the key does not read, `{group, reason: "not_selected"}` |

No field carries a timestamp: two runs over the same inputs print the same
document, so a `diff` of two says which part moved: the definition, an output, or
which dep, group and kind.

### Commands without JSON

These have no output flags; `--json`, `--fields` or `--jq` on them exits 2.

| Command | Why | Instead |
|---|---|---|
| `heph log` | its output is the log's bytes | `heph inspect failure --json` for the log's path |
| `heph session attach` | a terminal UI | `heph session show --json` |
| `heph inspect deps -i` | a terminal UI | `heph inspect deps --json` |
| `heph tool plugin add` | its result is the `.hephconfig` entry it writes | `heph tool plugin list --json` shows the plugin after |
| `heph tool completions` | its output is a shell script | |
| `heph tool coreutils run` | its output is the applet's; after the applet's name every argument is the applet's | |
| `heph tool build-lsp` (server) | it speaks JSON-RPC on stdio | `--explain … --json` |

Hidden commands without JSON: `gen-docs` (markdown for the docs site),
`__auth-helper` (its stdout is a credential-helper protocol), and the removed
`tool gen-gitignore`, which prints its removal message on stderr and exits 2
whatever it is given, `--json` included.

The list is held by a test that walks every command, hidden ones included:
a new command either opts in or is added to it.
