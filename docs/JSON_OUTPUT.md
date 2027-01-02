# JSON output

A heph command whose result a script or an agent would read can print it as
JSON. Three flags do this, under the `Output` heading of the command's
`--help`. `heph run` has a fourth:

| Flag | Does |
|---|---|
| `--json` | prints the result as one JSON document on stdout, and nothing else there |
| `--fields a,b` | picks the fields to print, and so what heph computes (implies `--json`) |
| `--jq EXPR` | filters the document through a jq expression (implies `--json`) |
| `--json-out PATH` | `heph run` only: writes the document to `PATH` instead of stdout. stdout and the display stay as they are without it. `--fields` and `--jq` shape the document. `--json` is refused with it (exit 2) |

```
heph query -e '//...' --json
heph query -e '//...' --fields +driver,+deps
heph query -e '//... && label(test)' --jq '.[].addr'
heph inspect def //cmd:bin --jq '.target_def.outputs'
heph auth status --jq 'map(select(.state != "ok")) | length'
heph inspect failure //web:e2e --jq '.log // empty'
```

Each command opts in on its own. A command that has not opted in has none of
the flags, and any of them exits 2 (see "Commands without JSON").

## The document

- **Shape.** A **list-shaped** command (`query`, `session list`,
  `auth status`, …) prints one array. A **record-shaped** one (`version`,
  `inspect failure`, `session show`, …) prints one object. Which of the two a
  command prints is part of its contract.
  - A list with nothing in it is `[]`.
  - A record with nothing to report is `null` with exit 0. An example is
    `inspect failure` of a target with no recorded failure. Such a target never
    failed, or was skipped because a dependency failed: only a culprit keeps a
    record.
  - A target that does not exist is `null` with exit 1 (see "An address that
    does not exist").
- **Whitespace.** On a terminal the document is pretty-printed. Piped, a
  record is one compact line. A piped list is `[`, then one compact element per
  line, then `]`, so `grep` and `head` work on it line by line. Nothing else in
  the document depends on the terminal.
- **Order.** A list comes in the order the command's text output uses. heph
  promises no other order. Sort with `--jq 'sort_by(.addr)'` when it matters.
  An object's keys come in the order the command declares them, whatever the
  order in `--fields`.
- **Streaming.** heph writes a list as it finds the elements, so the first one
  reaches the reader before the walk ends. A slow reader slows the walk; heph
  does not buffer the list. Under `--jq` heph collects the whole document
  first, because a filter may need all of it (`length`, `group_by`). So `--jq`
  costs memory in proportion to the list.
- **Nothing else on stdout.** Under any of the three flags the progress display
  is off. Warnings, prompts, target output and the session line all go to
  stderr. An error is a message on stderr and the command's exit code, never a
  JSON error object.

### A list that does not complete is left open

heph prints a list whose walk did not finish without its closing `]`. So `jq`
rejects it, with or without `pipefail`, instead of reading a short list as
whole. These leave a list open:

- an error in the middle of the walk;
- a keep-going walk that left packages it could not evaluate (`query`,
  `inspect labels`, `auth status`, …), the same gaps the text output reports;
- a `run` that `--fail-fast` stopped before every matched target ended;
- a cancel: Ctrl-C, or SIGTERM or SIGHUP on a command that a cancel ends
  (`run` and every command that can build under the progress view).

A cancelled command exits 130, and so does a command whose `--jq` filter the
cancel stopped. TERM and HUP do not cancel `tool build-lsp` and `log -f`: the
signal kills them. If HUP was ignored when heph started (`nohup heph run …`),
it stays ignored and cancels nothing.

The exit code is non-zero and stderr says why. Piped, the elements already
printed are one per line, so a consumer can still read them line by line.

### A closed pipe stops the command

A reader that stops early (`| head -1`) closes the pipe. heph then cancels the
request and exits 0, so the walk does not run to its end. Any other error
writing stdout (a full disk) fails the command with a message naming it.

## `--fields`

The command's `--help` lists every field, with its tier and whether it is
printed by default. `--fields help` prints the same table on stdout and exits
0:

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

- Bare and `+` names do not mix: `--fields deps,+driver` exits 2. The error
  names both spellings: `--fields deps,driver` for exactly those fields, and
  `--fields +deps,+driver` to add them to the default set.
- `all` and `help` combine with either.
- The flag may be given more than once, and the same rule holds over all its
  values together. So `--fields deps --fields +driver` is refused too.
- A repeated name is one field.
- An unknown name, an empty one (`a,,b`, a trailing comma) or a name in the
  wrong case exits 2 before anything runs. The error lists the valid fields,
  and the nearest one for a typo.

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

`heph query --candidates` lists targets without resolving them. So every field
read from the target (`labels`, `driver`, `deps`, `hashin`) is `null` there,
whatever `--fields` selects.

## `--jq`

`--jq` runs a jq filter ([jaq](https://github.com/01mf02/jaq)'s dialect) over
the document, inside heph: no `jq` needs to be installed.

- Each result goes on its own line. A string is printed raw (no quotes, no
  escaping), anything else as compact JSON. This is `gh --jq`'s rule, so
  addresses and paths come out ready for `xargs`. A filter that produces
  nothing prints nothing and exits 0.
- heph compiles the filter while it parses the arguments. A filter that does
  not parse, or names an unknown function, exits 1 before anything runs, with
  the column of the mistake.
- The filter is pure: it cannot read stdin or the environment, or exit the
  process. So `input`, `inputs`, `env`, `$ENV`, `halt` and `halt_error` are
  not available, and naming one is a compile error. `now` and `debug` (to
  stderr) are available.
- A filter that fails while it runs (`error("x")`, `.a` on a string) exits 1,
  on every command. The results printed before the failure stay on stdout.
- Ctrl-C stops any filter, even one that never produces a result, and exits
  130.

`--jq .` prints the same values as `--json | jq -c .`, with the keys in the
same order.

## Exit codes

| Code | When |
|---|---|
| the command's own | The document was printed. A command's exit code is the same with or without the flags. `auth status` is non-zero unless every credential is `ok`, including the derived ones it lists only under `--all`. `tool codegen … --check` exits 1 on findings and still prints its record. `tool clean` exits 1 when `errored` is not 0 and still prints its record. `inspect network --check` exits 1 unless the target accepts the certificate, and still prints its record |
| 0 | `--fields help`; a reader closed the pipe; `inspect failure` of an existing target with no recorded failure, which prints `null` (its text form exits 1, the one command whose code differs) |
| 1 | a `--jq` filter that does not compile, before anything runs; a `--jq` filter that failed while it ran; an exact address that does not exist, after `[]` or `null` (see "An address that does not exist" under Commands) |
| 2 | Usage errors, all refused before anything runs: an unknown `--fields` name; an output flag on a command without JSON; `--json`, `--fields` or `--jq` without `--json-out` on a `run` of an entrypoint; a `--json-out` path that cannot be opened |
| 130 | Ctrl-C stopped a running `--jq` filter, even one that never produces a result |

Ctrl-C anywhere else is the command's own cancellation, and so are SIGTERM and
SIGHUP where they cancel. The exit code is then the one the command has
without the flags: every command that cancels exits 130. Under contract 1 it
exited 1. A list it was printing is left without its `]`.

A `--jq` error exits 1 on every command, as heph's other failures do. An older
heph exits 2. On the codegen commands, 1 also means "findings". There, a filter
that failed before printing anything leaves stdout empty, as every codegen
failure does, and says why on stderr.

## Stability

A field that has shipped is never renamed or removed. It never changes its
type or its tier, and never moves in or out of the default set. A change that
would do any of these adds a new field instead.

A consumer ignores fields it does not know. It treats an enum value it does
not know (a `kind`, `state`, `result`) as opaque: new values come without
notice.

No output carries a `schema` or `version` field to check. `heph version
--json` prints `{version, output_contract}`. `output_contract` (2 today)
moves only if the rule above is ever broken. Contract 2 broke it for
`run` (see "Migrating from contract 1" under `heph run`) and made
`inspect failure`'s `addr`, `hashin` and `failed_at` nullable.

`src/commands/json_fields.snap` checks the rule: the test over it only lets
lines be added. It pins one line per JSON path of every command.

- A path is each field, and each key of a type nested in one, four levels deep
  (`sources[].addr`).
- Its line holds its JSON kind, its tier and whether it is in the default set.
  The kinds are `string`, `number`, `bool`, `any`, `object`, `K?` for
  nullable, `[K]`, and `{K}` for a map.
- Each value of a string enum is a line of its own.
- The `# contract N` header must equal `output_contract`, and only a bump of
  that starts a new snapshot.
- The keys and kinds of a nested type come from the same serde attributes that
  write it (`derive(output::Shape)`). A type with a hand-written `Serialize` is
  the exception: its shape is written by hand next to the test, and nothing
  checks it against the impl.

Two kinds of output are outside the rule:

- **`heph inspect spec` and `heph inspect def`** print JSON by default. It is a
  debugging view: its shape follows the engine's types and is not stable. They
  take `--json` (which also keeps the progress display off) and `--jq`, and
  have no `--fields`.
- **`heph tool config-schema`** prints a JSON Schema by default, stable as
  `docs/CONFIG_SCHEMA.md` describes. It takes `--json` and `--jq`, and has no
  `--fields`.

All three are compact when piped, like everything else.

Human text inside a field (`session list`'s `now`, a `reason`, a `fix`) may
change wording. The stable signal is the field next to it that a program is
meant to branch on. Each command's doc names that field.

## Commands

| Shape | Commands |
|---|---|
| list | `query`; `run` (below); `inspect packages`, `labels`, `hashout`, `deps`, `revdeps`, `path`, `states`, `functions`; `auth status`, `auth login`; `session list`; `tool plugin list`, `tool cache measure-latency`, `tool scratch ls`, `push`, `pull` |
| record | `version`, `validate`; `inspect hashin`, `outputs`, `failure` (`null` when none), `file`, `network`; `auth explain`, `auth logout`; `session show`, `session inflight`; `tool gc`, `clean`, `build-fmt`, `resolve-plugins`, `plugin pack`, `plugin check`, `telemetry status`, `coreutils list`, `coreutils which`, `scratch head`, `path`, `rm`; every `tool codegen` command; `tool build-lsp --explain` |
| always JSON, unstable | `inspect spec`, `inspect def` |
| always JSON | `tool config-schema` |

The fields of each are in its `--help` and `--fields help`. These docs say more
about one command's document: `docs/CODEGEN.md`, `docs/SESSIONS.md`,
`docs/CREDENTIALS.md`, `docs/FAILURE_OUTPUTS.md`, `docs/TELEMETRY.md`,
`docs/LSP.md`, `docs/ATTACH.md`.

### `heph run`

`heph run --json` prints one record per matched target, written as each one
finishes: completion order, not address order. It also prints one per
**culprit**: a target or source file whose own failure stopped something the
selection asked for.

A culprit the selector did not match is still written, with
`selected: false`. It always comes before any record naming it as `root` or
`root_file`. Any other dependency the selector did not match gets no record.

A selected target can get a second record. This happens when it ended `ran` or
`cached` and is then blamed as a culprit, because a target depending on it
failed on something it declared. Its `failed` record follows and supersedes the
first. A reader that keys records by `addr` keeps the last one.

Each record is output contract 2 (`heph version --json` reports
`output_contract: 2`).

| Field | Default | Meaning |
|---|---|---|
| `addr` | yes | the target's address; null for a source file that did not evaluate, whose path is in `file`. Read `.addr // .file` for a name every record has |
| `file` | yes | the workspace-relative source file that did not evaluate, as its provider reported it (for example the buildfile provider's `d/BUILD`); null on every other record |
| `outcome` | yes | `cached`, `ran`, `failed`, `skipped` or `cancelled` |
| `cache` | yes | `local`, `remote` or `miss`. `none` when the target does not cache (`cache = False`) and ran, even if the run failed. Null when no cache was consulted for another reason (`--force`, or it failed before its run) |
| `remote` | yes | the name of the remote cache a `remote` hit came from; null otherwise |
| `duration_ms` | yes | from the start of its resolution to its end |
| `exit_code` | yes | its process's exit code: 0 for `ran`, the code for a `failed` run; null when nothing ran or a signal ended it. heph reads it from the run's structured exit status, never from the error text |
| `timed_out` | yes | it failed because its run lasted longer than its `timeout` |
| `error` | yes | why it failed, on one line; null on success and on `skipped`. Never what failed after the process's exit (a `failure_out` not kept, fixes not written): `failure.not_kept` and `failure.fixes_not_written` carry those (see `docs/FAILURE_OUTPUTS.md`). Its wording is not contract |
| `root` | yes | the culprit, when it is a target. On a failed culprit, the record itself; on `skipped`, the nearest culprit it depends on. Always an address. Null when the culprit is a file (`root_file` names it), and for `ran`, `cached` and `cancelled` |
| `root_file` | yes | the culprit, when it is a source file that did not evaluate. On the file's own record, its `file`; on `skipped`, the nearest culprit it depends on. Always a workspace-relative path. Null when the culprit is a target, and for `ran`, `cached` and `cancelled`. A `failed` or `skipped` record that has a culprit has exactly one of `root` and `root_file` set. In the same way, every record has exactly one of `addr` and `file` set |
| `more` | yes | on `skipped`: how many culprits other than its own it also reaches; null elsewhere |
| `path` | yes | on a failed culprit: a shortest chain of addresses from a requested target down to it (see below for when it can differ between runs). On `skipped`: the chain from this target down to the address its culprit was recorded at. Null elsewhere. It includes both ends. A culprit's path is never elided; a skipped record's path is elided as the text box elides one (see below). **Not contiguous when `path_elided` is present**: the gap is after the second element, so the second and third are not an edge |
| `path_elided` | yes | on a `skipped` record whose `path` was elided: how many addresses were left out of its middle; absent otherwise |
| `selected` | yes | the selector matched it. False only on a culprit written because something selected depends on it; a `file` record is never selected |
| `failure` | yes | `{log, out, not_kept, fixes, fixes_not_written}`, as `heph inspect failure`; null unless it failed running |
| `stage` | yes | on a failed culprit (a target or a file record): the stage of the build that raised it, `eval`, `spec`, `parse`, `link`, `run`, `cache`, `config` or `cli`; null elsewhere |
| `location` | yes | on a failed culprit: `{file, line, col, stale}`, where in a source file it was raised. Null when it names no place, and elsewhere (`docs/FAILURE_OUTPUTS.md`). `file` is workspace-relative. It can be a `.bzl`/`.star` file, for a target a macro declared. `line` and `col` are 1-based, and `col` counts chars. Both are null when it names the file alone (a file that failed as a whole). A `parse` or `link` failure points at the target's declaration: the option that caused it, else the call. `stale` is true when the file changed since it was evaluated. `line:col` is then where the declaration was at evaluation, and the text there may be something else (the message ends `(file changed since evaluation)`). A record written before `stale` existed reads it as false |
| `hints` | yes | on a failed culprit: `[{kind, text}]`, what can be done about it. Empty elsewhere. `text` is not contract. `kind` is `did_you_mean`, `valid_values`, `declare_tool`, `see_log`, `credential_source`, `fresh_invocation_id`, `add_cache_plugin` or `other`. The hint that an exec runner supplies for a command that failed in it is an `other` (see `docs/EXEC_RUNNERS.md`, "A hint for failed targets"). There is one `credential_source` per skipped source of `credential_walk`, in chain order, with the same text as that source's `hint`. `fresh_invocation_id`: a live invocation holds the ID an entrypoint got in `--invocation`; pick a fresh one, or stop the holder. `add_cache_plugin`: no configured plugin provides the scheme of a remote cache; add that plugin to `plugins:` in `.hephconfig`, or remove the cache from `caches:`. Only `heph validate --json` reports `add_cache_plugin` (see below), and it was added within contract 2 |
| `causes` | yes | on a failed culprit: what its `error` rests on, in order, each on one line. Empty elsewhere. They are an aggregate's members, or the frames under the failure's own diagnostic, outermost first (for a plugin's host-callback failure: what the host said). Never what failed after the process's exit (a `failure_out` not kept, fixes not written: see `docs/FAILURE_OUTPUTS.md`). A cause's wording is not contract |
| `truncated` | yes | on a failed culprit: a cap cut something from its record (the message, its causes, a source line); false elsewhere |
| `log_replaced` | yes | on a failed culprit: a newer failed run filled its failure slot again, so the slot's log is no longer this failure's; false elsewhere |
| `streamed` | yes | on a failed culprit: its run's output reached a terminal as it ran; false elsewhere |
| `boundary` | yes | on a failed culprit: the innermost engine boundary its failure crossed. It is `get_spec`, `get_def`, `link`, `meta`, `execute`, `run`, or one of a run's own steps: `resolve_scratch`, `acquire_scratch`, `resolve_deferred`, `resolve_credentials`, `credentials`, `admit`. Null when it crossed none (for example a source file that did not evaluate) and elsewhere. The set of names is open: a newer heph may add one, and a reader treats one it does not know as opaque. `credentials` is a failure to acquire or present a credential the target holds |
| `credential_walk` | yes | on a failed culprit that needed a credential none of whose sources applies here: `{addr, sources, more}`. Null on every other failure (a source that applied and then failed, a sign-in a human must run) and elsewhere. `addr` is that credential's address. `sources` is its chain's walk as `heph auth explain --json` reports it, without the material-kind fields `explain` adds: `[{index, source, chosen, skipped, hint}]` in chain order. `index` counts from 0. `source` is named as `heph auth status` names it (`env(TOKEN)`, a workspace path relative). `chosen` is false on each, since none applies. `skipped` is why the source does not apply, and `hint` what to do about it. There are at most 16 sources. `more` counts those left out, 0 when none were: those past 16, and those dropped to keep the record within its cap (`truncated` is then true). The texts are facts a probe states (a variable's name, a path, a program), never a value, and their wording is not contract. `error` then names the credential once and holds no walk |
| `client_unreachable` | yes | on a failed culprit refused before its command started, because its exec runner has no route to an endpoint on this host through which a credential is presented (`docs/CREDENTIALS.md`, "Runners"): `{credential, component, kind, endpoint, runner, reason}`. Null on every other failure and elsewhere. `credential` is the credential's address, `component` the presenter serving it (`<plugin>.<local>`), `runner` the runner target's address. `kind` is `loopback` (`endpoint` is `127.0.0.1:<port>`), `helper_socket` (`endpoint` is the socket's path) or `unknown` (a kind this heph does not know). `reason` is what the runner said, and its wording is not contract. `endpoint` and `reason` are on one line and scrubbed as `error` is. Never material. Added within contract 2: an additive field |
| `plugin_feature_absent` | yes | on a failed culprit that needs a feature its plugin and this heph do not have between them, or that its plugin does not implement: `{plugin, version, host, feature, reason, upgrade}`. Null on every other failure and elsewhere. `plugin` is its name in the config, `version` its own (null when no manifest gave one). `host` is the host it runs on (`text.lines`; null unless another plugin provides that). `feature` is the feature's name, an open set. `reason` is why, a code: `plugin_lacks_feature`, `heph_lacks_feature`, `host_lacks_feature`, `not_implemented`; an open set. `upgrade` is the side whose upgrade helps, `heph` or `plugin`, null when neither does. `error` says who lacks the feature and what to do. A plugin refused while heph loads is not a failed target: the run ends before its first record, with a message on stderr and exit code 1. Added within contract 2: an additive field |
| `family_unbound` | yes | on a failed culprit that is a family requested without a value for each of its required params: `{missing, attach}`. Null on every other failure and elsewhere. `missing` lists the required params without a value, in name order. `attach` lists the paths and globs that the family's `attach` entries name, sorted: `heph inspect file` on such a file gives the values. See `docs/ENTRYPOINTS.md` |
| `error_is_end` | yes | on a failed culprit: its `error` says how its process ended and nothing else (`exit status 1`). False elsewhere. `exit_code` and `timed_out` hold that end, typed. The text box leaves such an error out, because its header says it. heph knows this from where the error was made, never from its words |
| `error_without_end` | yes | on a failed culprit whose `error` says how its process ended beside other words (what a wrapper said: a remedy, a refused write-back): those words without the end, on one line. Null elsewhere. The text box shows them under its header. Its wording is not contract |
| `credential_refresh` | yes | what refreshing its presented credential files ahead of expiry did while it ran, in order. It holds each of the session's `credential_refresh` events for this target, without `consumer`: `{credential, files, via, from, acquired_at, old_expires_at, new_expires_at, attempt, next_attempt_at, outcome}`. Empty when no presented file was rewritable, and when nothing ran (a cache hit arms nothing). Times are Unix seconds. Never material. `from`, on `refreshed`, is `source` (a run of the credential's source) or `store` (another process refreshed first). It is not `auth explain`'s `refresh.from`, which says where the material a prediction was made from is held. `outcome.kind` is one of: `armed`; `refreshed`; `still_current`; `failed`, with `reason.kind`, and `remedy`: the command that signs in again as argv, left out when signing in would not help; `busy`; `cannot_refresh`, with `reason`; `short_lifetime`; `snapshot_only`, with `reason`: `file_pinned`, `env` or `runner_pinned`; `stopped`, with `attempts`, `refreshed`, `failed`. `runner_pinned` means the files were rewritten but the target's exec runner keeps the ones it started with, so `stopped` does not count it as `refreshed`. An attempt with the same outcome as the one before it is not repeated, and `stopped` counts every attempt. A newer heph may add a kind or a reason (read an unknown one as `unknown`). In the session's `events.ndjson` (`docs/SESSIONS.md`) each is a `kind` whose `type` is `CredentialRefresh`, with `consumer`; a reader built before it decodes it as `Unknown`. Added within contract 2: an additive field |
| `outputs` | no | its output files, the set `--list-out` prints, narrowed by `--output`. Null on a record that is neither `ran` nor `cached`, and on an entrypoint's own record (it is never built). Its tier is *free* (no spec, def or hash is added), but selecting it costs what `--list-out` does: heph downloads the outputs of a remote hit. The default fields never do that, so it is not a default |
| `hashin` | no (built) | its input hash |

How the outcome is decided:

- `cached`: no process ran; the result came from a cache (`cache` says which).
- `ran`: it ran and succeeded (`cache: miss`, `none` for a `cache = False`
  target, or null under `--force`). When the blobs of a cache hit are gone,
  heph rebuilds the target, and the record says `miss`.
- `failed`: its own run failed, or resolving it did (parse, hash, sandbox).
- `skipped`: it did not run because a culprit it depends on failed (`root`
  or `root_file` names it). It carries `error: null`: the error is on the
  culprit's record.
- `cancelled`: Ctrl-C, SIGTERM or SIGHUP stopped the run while it was pending.

To find what broke, read the culprits' own records. They are the
`outcome: "failed"` ones, and `select(.outcome == "failed") | .addr // .file`
names each. On a culprit's record `.path` is how the selection reached it.
`.root // .root_file` is a skipped record's culprit.

**The text lines and their fields.** This table maps what a run without
`--json` prints on stderr (`docs/FAILURE_OUTPUTS.md`) onto the records. The
wording of a line is not contract; its field is.

| Text on stderr | In `--json` |
|---|---|
| a failure box's header, `✗ //p:t` (or `✗ d/BUILD`) | a record with `outcome: "failed"`, named by `.addr // .file` |
| the one line of a failure told after its streamed output, `✗ //t · exit status 1 · heph log //t` | the same record, with `streamed: true` |
| the box's message | `error` |
| its source excerpt (`d/BUILD:4:5`) | `location` |
| a hint row | `hints[].text`, with its `kind` |
| a credential's walk, one row per source, `1. env(TOKEN): TOKEN unset → set TOKEN in this environment`, then `+N more sources` | `credential_walk.sources[]` (`index` + 1, `source`, `skipped`, `hint`) and `credential_walk.more`. The box does not draw each row's fix again as a hint row, though it is also in `hints` |
| `exit status: 1`, `timed out after 1s (its timeout)` | `exit_code`, `timed_out` |
| a box with no message under its `exit status 1` header | `error_is_end: true` |
| the box's message under an `exit status 1` header, when its `error` also says the end | `error_without_end` |
| `reached by: //a:root → //p:mid → //p:t` | `path` |
| `took down: //a:x, //a:y +3 more` | the `skipped` records whose `root` (or `root_file`) is this culprit. The records are those of matched targets only; the row may also name a dependency between them |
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
dependency graph at the end of the request. So they are all written once the
run returns, after every other record. Within the batch the order is:

1. The culprits still waiting to learn whether the selection named them, in the
   order they failed. There are some only when the matched set never completed.
2. The skipped records, in the order the run gave each target up. That is when
   its dependency's failure reached it. For a target the walk reported only
   later, it is when the target was matched.

So every culprit precedes every record naming it. The batch is in completion
order like the rest of the list, not address order: sort on `.addr` for a
stable one. A reader that stops at the first failure has read none of the
skipped records.

**`path`.** A skipped record's `path` comes from the final graph, as does the
text end report. So it is the same on every run of the same graph.

A culprit's own record is streamed when it fails, so its `path` is *a shortest
path known when it failed*. In rare cases it differs between runs: heph found a
shorter route into the culprit after it failed, or an equally short one that
would sort first. So with several requested targets above one culprit, the
`path` can start at any of the nearest ones. The text end report of the same
run can start at another one.

For a file culprit, the `path` ends at the address whose lookup evaluated the
file (`["//a:t", "//c:y", "//d:t"]`). Nothing says the file defines it. The
text box's `reached by:` row stops one hop earlier, at the declarer, and adds a
row for the last edge:
`evaluated while looking up //d:t, a dependency of //c:y`. The wording of the
row is not contract, and neither is the elided middle of a long path
(`… 3 more (--json has the full path) …`). Read `path` here, not the box.

A skipped record's `path` is elided by the box's rule. A path of more than five
addresses keeps this target, the first hop and the last two, and `path_elided`
says how many it left out (`["//a:n000", "//a:n001", "//a:n499", "//a:leaf"]`
with `path_elided: 497`). So the output grows with the skipped count, not with
chain depth × skipped count. For the full chain, read the culprit's own record:
it carries its path whole.

**A broken source file reached by address.** This is a selection of addresses
only (`heph run //d:t1 //d:t2`) whose source file (`d/BUILD`) does not
evaluate. It gets the file's record, `failed`, then a `skipped` record for each
address, and a closed list. The run exits 1 through the failure path, with the
file's failure box. Contract 1 reported that as a gap in the selection (a
skipped package, the list left open). A package selection (`//w/...`) over a
package whose BUILD does not evaluate still leaves that package a gap.

#### Migrating from contract 1

What changes in `heph run --json`:

- `blocked_by` is removed, and the `"blocked"` outcome is now `"skipped"`.
  Replace `select(.outcome == "blocked")`, which now matches nothing, with
  `select(.outcome == "skipped")`. `root` (a target) or `root_file` (a file)
  replaces `blocked_by`. It names the nearest culprit, not the failed
  dependency at the far end of the chain.
- `root`, `root_file`, `more`, `path`, `selected` and `file` are added.
- A culprit the selector did not match is now written, with
  `selected: false`. A consumer that wants only what it asked for filters on
  `.selected`.
- A source file that did not evaluate is a record with `addr: null` and `file`
  set. Name a record with `.addr // .file`.
- Skipped records carry `error: null`. They are written at the end of the
  request, as a closing batch, not as each target is given up. A reader that
  stops early (`first(select(.outcome == "failed"))`, `head -1` on `--jq`)
  misses them.
- An address-only selection that hits a source file that does not evaluate
  fails through the failure path (exit 1, a closed list). Contract 1 reported
  a selection gap.

These are added as fields any contract may add. A consumer that ignores fields
it does not know needs no change for them:

- What a failure says.
  - On `run`: `stage`, `location`, `hints`, `causes`, `truncated`,
    `log_replaced`, `streamed`, `error_is_end`, `error_without_end`,
    `path_elided`, `boundary` and `credential_walk`, the hint kind
    `credential_source`, and the `cache` value `"none"` (a `cache = False`
    target that ran).
  - On `heph inspect failure --json`: `file`, `stage`, `message`, `location`,
    `hints`, `causes`, `truncated`, `message_is_end`, `message_without_end`,
    `boundary`, `credential_walk`, `log_lines` and `log_replaced`.
- What refreshing a credential ahead of its expiry did: `credential_refresh`
  on `run` and on `heph inspect failure --json`, and `refresh` and `expiry`
  on `heph auth explain --json`. The session's `events.ndjson` gains the
  `CredentialRefresh` event, which a reader built before it decodes as
  `Unknown`.
- A run refused because its runner has no route to the client:
  `client_unreachable`, on `run` and on `heph inspect failure --json`.
- A target that needs a feature its plugin and this heph do not have between
  them: `plugin_feature_absent`, on both. An older heph skips this field in a
  slot's record, and reads the rest of the failure as before.
- `location` gains `stale`, on both: the file changed since it was
  evaluated, so `line` and `col` may no longer point at the place.
- `failure` gains `not_kept` and `fixes_not_written`, and so does
  `heph inspect failure --json`. They say why a `failure_out` was not kept,
  and why an `in_place` write-back wrote nothing. They are typed: each error is
  a string array of its chain's frames. Neither is in `error` or `message`.

What changes in other commands. The last two items, on cancels and signals, hold
for `heph run` too:

- `heph validate --json`'s `problems` are objects; they were strings. Their
  fields are `check`, `addr`, `file`, `error`, `stage`, `location`, `hints`,
  `causes`, `truncated` and `boundary`, with `run`'s meanings. `stage` is null
  for a check's own finding (see `heph validate` below). The string a consumer
  read is now `.problems[].error`. It no longer starts with the chain of the
  engine's boundaries (`get_def: //a:top: get spec: …`).
- `heph inspect failure --json`'s `addr`, `hashin` and `failed_at` are
  nullable. `addr` is `null` on a source file's record (its path is in
  `file`). `hashin` and `failed_at` are `null` on every failure before the run.
  A reader that indexes them must accept `null`. See `heph inspect failure`
  below.
- `heph inspect failure --json <addr>` for a target that does not exist
  still prints `null`, but exits 1 with `error: no target …` on stderr. It
  exited 0, as for a target with no failure recorded. A script that read
  exit 0 as "no failure" must now tell exit 1 apart (see "An address that
  does not exist").
- `heph inspect deps --json` gains `missing` on each element: null when the
  ref resolves, set when it names no target. A target with a declared dep
  that does not exist still lists every dep, then exits 1. A consumer that
  ignores fields it does not know needs no change for the field. But it must
  not read exit 1 as "no list" (see `heph inspect deps`).
- A cancelled command (Ctrl-C, SIGTERM or SIGHUP) exits 130, also when a
  failure had already failed it. It exited 1. A cancel that `--fail-fast` made
  after a failure is not a user's, and exits 1.
- SIGTERM and SIGHUP killed heph by the signal (status 143 for TERM, 129 for
  HUP, no summary). For `heph run` and every command that can build under the
  progress view, they now cancel as Ctrl-C does. heph cancels the work in
  flight, prints the summary and exits 130; a second signal aborts. They still
  kill `heph tool build-lsp` and `heph log -f`, which a cancel would not end.

**The exit code and the end of the list.** The exit code is the one the run has
without `--json`. So is everything on stderr: failure boxes, the
skipped-package report.

The list is closed only when it is whole: every matched target has its record,
the selector walk skipped no package, and the run was not cancelled. A failed
target does not leave it open. `--fail-fast` stopping the walk, a skipped
package and a cancel do.

A cancelled build run (Ctrl-C, SIGTERM or SIGHUP) exits 130, with or without
`--json`, and so does one that a failure had already failed. A selector that
matches nothing prints `[]` and fails as it does without `--json`. So does one
that names an address that does not exist (`-e '//p:a || //p:typo'`), before
anything builds.

Two errors of the output itself also cut the list short:

- **A field that cannot be read for one record** (for example its `outputs`
  could not be listed). heph skips that record and nothing else: the build goes
  on, and the other records are printed. The list is left without its `]`, and
  the error is printed after the run's summary. The command fails with that
  error, unless the build itself failed (a failed target, a skipped package):
  then it keeps the build's exit code.
- **An error writing stdout.** A reader that closes stdout ends the command
  with exit 0, as for every command. Any other error writing stdout cancels the
  build and is printed after the summary, and the command exits 1.

`--shell`, `--cat-out`, `--list-out` and `--raw` all need stdout or the
terminal, so with `--json`, `--fields` or `--jq` they exit 2 at parse time.
`--copy-out` and `--output` combine with the three flags.

**`--json-out PATH`** writes the same document to `PATH` instead, as the run
goes, one record per line. The same rules hold: a list cut short has no `]`.

- heph opens `PATH` as a shell opens `>`: it creates or truncates the file
  before anything builds. So a `PATH` that is a workspace file is emptied.
- A relative `PATH` is relative to heph's working directory, as `--copy-out`'s
  is, not to `HEPH_CWD`.
- A path that cannot be opened (a missing directory, a directory) exits 2.
- stdout, stderr and the display are what they are without it. So it combines
  with `--shell`, `--cat-out`, `--list-out` and `--raw`, and the TUI stays on.
- `--fields` and `--jq` shape the file. `--json` with it exits 2.

A write error on the file stops the run. The exit code depends on the run:

- When the run itself failed (a failed target or dependency, an entrypoint's
  non-zero exit, heph failing to invoke it), it keeps its exit code, and the
  write error is logged. A dependency that had failed is still reported, and
  exits, as it would without `--json-out`.
- Otherwise (the run succeeded, or was stopped before an entrypoint's program
  exited) the write error is the command's error (exit 1).

A run that fails before its first record (for example a config heph cannot
load) leaves the file empty, or holding a `[` with no `]` when the list had
started. A client reads "no record, list not closed" as an early failure of
heph's own, whatever the exit code says, and shows the run's stderr. A usage
error refused before the file is opened (an unknown flag, an address that does
not parse; exit 2) leaves `PATH` as it was. So give each run a fresh path, or
empty it first.

**Entrypoints.** An entrypoint (`entrypoint = True`) runs a program on your
terminal, and that program owns stdout. So heph refuses
`heph run <entrypoint> --json` once the selector resolves, before anything
runs, and names the target and `--json-out`. It is a usage error, exit 2, like
the flags refused at parse time.

The JSON of an entrypoint goes to a file. Under `--json-out`, the list holds a
`failed` record (`selected: false`) for each dependency that failed, then the
entrypoint's own record, last. Its `outcome` is:

- `ran` (`exit_code` 0) when its program exited 0;
- `failed` when its program exited otherwise (`exit_code`, `error` its end,
  `error_is_end`, `stage: "run"`), or when heph failed to invoke it (a culprit
  record, `root` itself);
- `skipped` when a dependency failed, which `root` names;
- `cancelled` when the run was stopped before the program exited.

The entrypoint is never built, so its record's `outputs` is null, even when
`--fields` names it. The list is closed unless the run was cancelled. A file
with no entrypoint record is an early failure (above), not
`fresh_invocation_id`. heph does not touch the program's own stdout and stderr.
`--prepare`, below, also has a record.

### `heph run --prepare`

`heph run <addr> --invocation <ID> --prepare --json` of an entrypoint builds
what the run needs, invokes nothing, and prints one `PrepareEntry` record
(`docs/ENTRYPOINTS.md`). Without `--json`, `--prepare` prints a short
`key: value` block, which is not a contract. With `--json-out PATH` instead
of `--json`, heph prints the block on stdout and writes the record to `PATH`.

The record always has every field. `--fields` names `run`'s own fields, so it is
refused with `--prepare` (exit 2). `--jq` filters the record as usual.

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
The record cannot carry a path that is not UTF-8. `--prepare --json` then fails
(exit 1) and names the path. Without `--json` heph prints the path as is.

A failed `--prepare` exits 1, as a failed run does. With `--json` it writes
nothing to stdout: there is no failure record. Its error text on stderr is
not a contract.

heph refuses an invocation ID that a live run holds (`InvocationInUse`) when
the run starts without `--prepare`. It exits 1, and under `--json-out` the
entrypoint's record is `failed`, with a hint of kind `fresh_invocation_id`. A
client reads that kind, never the message, and retries with a fresh ID (see [`ENTRYPOINTS.md`](ENTRYPOINTS.md#naming-the-sandbox---invocation)).

### `heph validate`

`heph validate --json` prints one record, `{problems, warnings}`, whether or
not the checks passed. A problem still fails the command (exit 1), and its
boxes are on stderr as without `--json`. `warnings` are the lines the checks
printed, each a string. `problems` has one object per box, in the order of the
boxes, with `heph run --json`'s fields and their meanings:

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
its record, with that refusal as its one problem, and exits 1 as for any
problem:

- `check` and `stage` are `config`, `addr` is null and `file` is `.hephconfig`;
- `error` names the cache and its scheme;
- there is one hint of kind `add_cache_plugin`, whose `text` is the remedy.

heph does not know which plugin would serve a scheme. So the hint says where the
plugin goes, never which one. Added within contract 2: an additive `check` and
hint kind.

```json
{"check":"config","addr":null,"file":".hephconfig","error":"remote cache `shared` uses the scheme `s3://`, which no configured plugin provides","stage":"config","location":null,"hints":[{"kind":"add_cache_plugin","text":"add the plugin that provides `s3://` to `plugins:` in `.hephconfig` (…), or remove the cache `shared` from `caches:` (…)"}],"causes":[],"truncated":false,"boundary":null}
```

The other commands print no record for this refusal under `--json` (an early
failure, above). Its text is on stderr.

### `heph inspect failure`

`heph inspect failure <addr> --json` prints one record: a culprit's last
recorded failure and where its slot kept each part (`docs/FAILURE_OUTPUTS.md`
has the example).

| Field | Meaning |
|---|---|
| `addr` | the target's address; null on a source file's record |
| `file` | the workspace-relative file that did not evaluate; null on a target's record |
| `slot` | the failure slot's directory, absolute |
| `stage` | `eval`, `spec`, `parse`, `link`, `run`, `cache`, `config` or `cli`; never null. A slot can lack a `diagnostic.json` that this heph reads: the file is missing (heph never finished writing it), or it is of another version or fill. The value is then synthetic: `run` when the target ran, else `eval` |
| `message` | what went wrong, on one line; never null. Never what failed after the process's exit, as `error` on a `run --json` record: `not_kept` and `fixes_not_written` carry those. Its wording is not contract. On a slot with no `diagnostic.json` this heph reads (see `stage`), it is synthetic: `no diagnostic kept (the slot's diagnostic.json is missing or unreadable)` |
| `location` | `{file, line, col, stale}` in a source file, as on a `run --json` record (`line` and `col` both null when it names the file alone); null when it names no place |
| `hints` | `[{kind, text}]`; a hint's wording is not contract |
| `causes` | what `message` rests on, each on one line, as on a `run --json` record; a cause's wording is not contract |
| `truncated` | a cap cut something from the record |
| `message_is_end` | `message` says how the process ended and nothing else, as `run --json`'s `error_is_end`; false on a slot with no `diagnostic.json` this heph reads (see `stage`) |
| `message_without_end` | when `message` says how the process ended beside other words, those words without the end, on one line, as `run --json`'s `error_without_end`; null otherwise. Its wording is not contract |
| `boundary` | the engine boundary the failure crossed innermost, as `run --json`'s `boundary`; null when it crossed none, and on a slot with no `diagnostic.json` this heph reads (see `stage`) |
| `credential_walk` | `{addr, sources, more}` when no source of a credential it needed applies here, as `run --json`'s `credential_walk` (at most 16 sources, `more` the rest); null otherwise, and on a slot with no `diagnostic.json` this heph reads |
| `client_unreachable` | `{credential, component, kind, endpoint, runner, reason}`, as `run --json`'s `client_unreachable`: the run was refused before its command started, because its runner has no route to an endpoint on this host through which a credential is presented. Null otherwise, and on a slot with no `diagnostic.json` this heph reads |
| `plugin_feature_absent` | `{plugin, version, host, feature, reason, upgrade}` when the target needs a feature its plugin and this heph do not have between them, as `run --json`'s `plugin_feature_absent`; null otherwise, and on a slot with no `diagnostic.json` this heph reads |
| `credential_refresh` | what refreshing its presented credential files ahead of expiry did during the failed run, as `run --json`'s `credential_refresh`. It holds the last 32 events, counted within the record's cap; the oldest are dropped first (`truncated` is then true). Empty when nothing was refreshed ahead, and on a slot with no `diagnostic.json` this heph reads |
| `hashin` | the input hash of the run that failed; null for a failure before the run |
| `failed_at` | when it failed, ms since the Unix epoch; null for a failure before the run |
| `log` | the run's full process log; null when it kept none, for a run that wrote nothing, and for a failure before the run |
| `log_lines` | how many lines `log` holds; null with no log |
| `log_replaced` | a newer failed run filled the slot again while it was read |
| `out` | the `failure_out` matches; null when none matched |
| `not_kept` | why the `failure_out` matches were not kept: the error chain as a string array, one frame per error, outermost first, each on one line. Null when they were kept or there were none to keep. Its wording is not contract |
| `fixes` | the list of files an `in_place` write-back changed; null when none |
| `fixes_not_written` | `{cause, detail}`: why the `in_place` write-back wrote nothing; null when it wrote, or had nothing to write. `cause` is `signal`, `high_exit`, `moved_source`, `built_file` (it would write a file that another target built), `frozen`, `write_failed`, or `unknown` (a cause this heph does not know, or a record that kept none). `detail` is what the refusal or the failed write said: its error chain as a string array, one frame per error, outermost first, each on one line. `detail` is null when it said nothing. Its wording is not contract |

For a target whose source file did not evaluate, `heph inspect failure //d:t`
prints the file's record: `addr` null, `file` `d/BUILD`. It answers for
culprits only. For a target skipped because a dependency failed it prints
`null` (exit 0), as for one that never failed. The run's own `--json` carries
the skipped target's `root` and `path`. For a target that does not exist it
prints `null` and exits 1 (see "An address that does not exist").

### `heph inspect file`

`heph inspect file <path>[:<line>] --json` prints one record,
`{file, line, rows, skipped, with_entries, explain}`:

- the targets attached to the file, each row with its `argv`, ready to exec,
  and its `cwd`;
- why rows are missing (`skipped`, each with a typed `reason`);
- with `--explain`, why each nearby target did or did not attach;
- with `--explain`, the names in the file's directory that are not UTF-8
  (`explain.non_utf8_names`, each invalid byte written `\xNN`). Nothing
  attaches to them.

Every optional field is present, `null` when unset. A file with no row prints
`rows: []` and exits 0. A path outside the workspace, a directory or a missing
file prints `null` and exits 1. `docs/ATTACH.md` has every field and code.

`heph query` has the same declarations as opt-in fields, outside its default
set: `doc` (`{title, body}`), `params` (`{name: {default}}`), `attach` (the
entries as declared) and `endpoints` (`[{name, protocol, port}]`, sorted by
name):

```
heph query --fields addr,doc,params -e 'label(test-entrypoint)'
```

### `heph auth explain`

One record: `{addr, sources, caches, refresh, expiry}`. `refresh` and
`expiry` were added within contract 2 (additive).

`refresh` is always present. When `explain` cannot predict, its `mode` is
`not_predicted` and its `reason` says why. A heph older than `not_predicted`
leaves `refresh` out instead, so a reader still accepts it absent. `expiry` is
absent when nothing holds the material yet, since `explain` acquires nothing.

| Field | Default | Meaning |
|---|---|---|
| `refresh` | yes | a prediction of how the held material is kept current through its presentation: `{mode, reason, parents, no_jwt_exp, lead_secs, point, from}`. It comes from the function a run's timer uses. `mode` is `file_rewrite` (a presented file is rewritten ahead of expiry), `on_demand` (a helper fetches on each call), `snapshot`, or `not_predicted`. `reason` is there when it is not the plain case: `no_expiry`, `no_qualifying_file` (only an environment variable carries it) or `short_lifetime` (the 15 s floor sets the pace). On `not_predicted`, `reason` is `nothing_held`, `depends_on_parent` or `render_failed`. `nothing_held`: `explain` acquires nothing; a run or `heph auth login` does. `depends_on_parent`: the store holds material for the credential, but `explain` cannot compute its key. The key depends on the credentials in `parents`, which `explain` does not acquire, or on the target its source names, which it does not read or run. When `explain` can compute the key from the parents' declarations, it looks the key up exactly and predicts from the material it finds. `render_failed`: the presentation cannot be rendered without a build; the warning on stderr says why, and `expiry` is still reported. A newer heph may add a mode or a reason. `no_jwt_exp`, on `no_expiry` when the source names a JWT: `not_a_string`, `not_a_jwt`, `too_large`, `not_base64`, `not_json`, `no_exp`, `not_an_integer`, `past` or `too_far`. `lead_secs` and `point` (RFC 3339), on `file_rewrite`: how far ahead of expiry the rewrite is, and when. A run's jitter can move it at most 30 s earlier. `parents`, on `depends_on_parent` only: those addresses, in declaration order. `from` is where the material the prediction was made from is held: `process` or `store`, and `nothing` on `nothing_held` and `depends_on_parent`. `run`'s `credential_refresh[].from` has the same name but other values: it says where refreshed material came from (`source` or `store`) |
| `expiry` | yes | `{at, origin}`: the held material's expiry (RFC 3339) and where it came from, `source` (as reported), `ttl` (a declared `ttl`) or `jwt_exp` (the JWT's `exp` claim); absent when it has none |

### `heph auth login`, `auth status`, `auth logout`: sign-in fields

`heph auth status --json` lists the same credentials as its table: root
credentials, plus derived ones under `--all` or named by address. Each
element's `derived` (always present) says which it is. The count of those
left out goes to stderr, not into the document. `heph auth login --json`
without an address records only sign-ins to root credentials unless `--all`.
See `docs/CREDENTIALS.md` for what makes a credential derived.

`heph auth login --json` prints one record per sign-in, in the order they
ran: `{addr, source, outcome, ran, sign_in, choice_unavailable}`. **`outcome`
is an open enum**. Its values today are:

- `ran`: the source's sign-in commands ran;
- `signed_in`: a source that signs in itself did;
- `applies`: another sign-in succeeded while this one waited;
- `choice_unavailable`: a choice needed a terminal, and the command exits 1.

A newer heph may add a value without notice. A consumer accepts a value it does
not know rather than failing on it, and treats it as opaque. It branches on the
exit code for whether the command succeeded.

`sign_in` is present on `signed_in`, `choice_unavailable` on
`choice_unavailable`, and `ran` when commands ran.

The other enums of the sign-in fields are open the same way:
`sign_in.selections[].from` on `login` and `status` (`declared`, `env`,
`only`, `other`, `prompt`, `stored`), and `credentials[].signed_out[].outcome` on
`logout` (`signed_out`, `not_signed_in`). See `docs/CREDENTIALS.md` for what
each field says.

### `heph query` on a broken source file

When `heph query <addr> --json` names one address, and the source file of that
target does not evaluate, it prints `[]`, a closed list. It exits 1 with the
file's failure box on stderr, as `heph run` does. It does not report a
selection gap: the address named one package, and that package's file is the
culprit.

### An address that does not exist

Some commands first check that the target exists. They are `heph query <addr>`
naming an exact address, and every `inspect` command that takes one (`spec`,
`def`, `deps`, `revdeps`, `path`, `hashin`, `hashout`, `outputs`, `failure`).
When the target does not exist, the command prints `[]` (a list) or `null` (a
record: `inspect spec`, `inspect def` and `inspect failure`). It exits 1 with
`error: no target `x` in package //p` and its suggestions on stderr.

`inspect failure` reads the failure slot first, and checks only when there is
none. So the slot of a deleted target prints as any other.

The exit code tells the two empty answers apart:

- `[]` with exit 1: the address was not found.
- `[]` with exit 0: the target exists and has nothing to list (no deps, no
  dependents).
- `null` from `inspect failure` with exit 1: the target does not exist.
- `null` from `inspect failure` with exit 0: the target has no recorded
  failure.

Before contract 2, each of these exited 0 for a missing target: `query` and
`inspect revdeps`, which printed `[]`, and `inspect failure`, which printed
`null`.

### `heph tool plugin list`

One element per registered plugin, sorted by name. Each component is under the
full name it is reachable by (`<plugin>` or `<plugin>.<local>`), and each list
is sorted. `heph tool plugins`, which printed the same rows up to `sources`, is
removed.

| Field | Meaning |
|---|---|
| `name`, `source` | the plugin's name, and where it came from (`builtin plugin "fs"`, or a manifest plugin's name, version and manifest). `source`'s wording is not contract. A manifest that cannot be read names no plugin: `name` is then the same as `manifest`, and `status` is `failed` |
| `provider` | its provider; null when it has none |
| `drivers`, `runners` | its drivers and exec runners |
| `functions` | its functions, as a source file calls them: `heph.<plugin>.<fn>` |
| `hooks` | how many hooks it registered |
| `cache_backends` | its remote cache backends, each `{name, schemes, https_hosts}`. `schemes` are the URI schemes it serves, without `://` (`["s3", "s3a"]`). A cache whose URI has one of them needs this plugin in `plugins:`. `https_hosts` are the `https://` hosts it claims, each `{suffix, hosts}`: the host suffix, and the patterns of the claimed hosts under it. In a pattern, `*` is a run within one label, `**` any run, and `{name}` a non-empty one. heph refuses a cache on a claimed host, and the error names the URI on the backend's scheme |
| `presenters`, `sources` | its credential presenters and credential sources (see `docs/CREDENTIALS.md`) |
| `hosts` | the hosts it provides, for other plugins to run on, each `{name}`. Those it runs on itself are in `runs_on` |
| `version` | a manifest plugin's own version; null for a builtin |
| `description` | what its manifest says it is, on one line, with control characters escaped and a long one cut; null when it says nothing, for a builtin, and for a plugin that did not load |
| `status` | `ok`; `partial` when at least one feature is off between the plugin and this heph (`runs_on[].features.off`); `refused` when it is not loaded, as `refused` says; `failed` when it is not loaded for any other reason, as `error` says. An open set: accept one you do not know |
| `error` | why it did not load, `{at, module, missing_host, message}`, when `status` is `failed` (its manifest cannot be fetched or read, an option is wrong); null otherwise. It is the same object as `error` of `heph tool plugin check`. `at` is the failing statement of the plugin's own source (`@<name>/<relpath>:<line>`), and `module` that source (`@<name>/<relpath>`). Each is null for an error that is about none. `missing_host` is `{host, plugin, url}` when the plugin runs on a host whose plugin the config lacks, with `url` for `heph tool plugin add` or null; null otherwise. `message` is the whole error, on one line here, and its wording is not contract. Such a row has no components, hosts or assets, and the command still exits 0 |
| `runs_on` | each host its entries run on, sorted by name, `{name, plugin, version, requires, kinds, protocol, features}`. Empty for a builtin. `name` is the host's `<plugin>.<local>` name. `plugin` is the plugin that provides it (null for heph's own `core.native`), and `version` that one's version (null for a builtin). `requires` is what the plugin requires of the host, in the host's own format (any JSON value). `kinds` is the `entries` kinds the host runs. `protocol` and `features` are null where the plugin and heph have no protocol number to agree on, as for a Starlark plugin |
| `runs_on[].protocol` | the plugin protocol, `{picked, plugin, heph}`: the number in use, and the lowest and the highest that each side speaks (`[1, 9]`) |
| `runs_on[].features` | `{on, off, not_implemented}`. `on`: the names in use. `off`: each `{name, side, reason, upgrade, differs_at, effect}`. `side` provides the feature (`heph`, `plugin`). `reason` is a code (`predates`, `differs`, `not_built`, `host`, `switch`, `unknown`; accept one you do not know). `upgrade` is the side whose upgrade turns it on, or null. `differs_at` is the first number the two define differently (null unless `reason` is `differs`). `effect` is the result of the feature being off (null for a feature this heph does not know; its wording is not contract). `not_implemented`: each `{name, components, effect}` that is in use but that these components do not implement; it does not count for `status` |
| `skipped_entries` | the `entries` keys of its manifest this heph does not know, sorted: a kind of component a later heph added, which this one does not load. Empty for a builtin |
| `manifest` | where `.hephconfig` pins its manifest: a url without userinfo or query, or a path relative to the workspace root; null for a builtin |
| `assets` | each asset by name, `{name, startup, fetched, url, platform}`. Empty for a builtin. `startup`: whether `entries` names it, so that heph fetches it at load; the others are lazy. `fetched`: whether it is in the plugin store (null for a `local` asset). `url`: the resolved url without userinfo or query (null for a `local` asset). `platform`: the selected variant's platform, `linux/amd64` (null for a platform-less one) |
| `local` | whether its assets are `local`: used in place, and live |
| `refused` | why this heph does not load the plugin, `{reason, feature, upgrade, message}`; null for a loaded one. `reason` is a code (`built_before_protocol`, `plugin_too_new`, …; accept one you do not know). `feature` is the feature it is about, or null. `upgrade` is the side whose upgrade helps (`heph`, `plugin`, or null). `message` is what to do, and its wording is not contract. Such a row has no components, hosts or assets, and the command still exits 0 |

`cache_backends` (with its `https_hosts`), `presenters` and `sources` were
added in contract 2. A plugin with none has an empty list. The command also
works while the plugin of a configured cache is missing. It then lists what is
configured, and no plugin has the missing scheme in its `schemes`.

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

The text output has one ref per line. `origin` and `hashed` are in the JSON
only.

A target with a declared dep that does not exist still lists its deps. The
list holds every ref of the target's own def, with `missing` set on each that
does not resolve, and is closed. The command then exits 1 with the first
missing ref's error. Every `missing` is null on a run that exits 0.

### `heph inspect network`

What a run is given of the CAs added to this machine
([EXEC_RUNNERS.md](EXEC_RUNNERS.md#the-cas-added-to-this-machine)). Every field is
always written. With a target, the fields outside `check` are about its run. They do
not promise that its command uses these CAs: the driver can start no command, and the
target or a credential can set the same variables.

| Field | Meaning |
|---|---|
| `target` | the target's address; null without one |
| `runner` | the address of the target's runner; null if it has none. For a runner target, its own address |
| `state` | what the run is given, one of the values below |
| `reason` | why the run is given nothing, for `runner_unanswered`, `plugin_cannot_receive` and `discovery_failed`; null for the others. `other_machine` needs none: the state says why |
| `added` | the CAs that are not among the system's public ones, `{name, sha256, from}`. `name` is null if heph cannot read it. `sha256` is of the certificate in DER form |
| `looked_in` | the operating system's places where heph looked for added CAs |
| `proxies` | the proxy variables of heph's own environment, `{variable, url}`. `url` has only the scheme, host and port, and is null if heph cannot read the value. heph does not pass these variables to targets |
| `bundle` | the file with the public and the added CAs; null if the run is given none |
| `check` | the result of `--check`, described below; null without it |

| `state` | Meaning |
|---|---|
| `given` | the run is given the bundle |
| `nothing_to_add` | heph found no added CA, so the run is given no bundle |
| `off` | `HEPH_ADDED_CAS` is `off`. heph did not look, so `added` and `looked_in` are empty |
| `runner_unanswered` | the runner does not say on which machine its commands run, or did not answer |
| `other_machine` | the runner runs the commands on another machine, whose CAs heph cannot read yet |
| `plugin_cannot_receive` | the plugin of the target's driver was built before heph could give a run its CAs, or its host cannot pass on the file. Update the plugin |
| `discovery_failed` | heph could not find the CAs, or could not write the bundle |

Only `given` means that the run is given the added CAs. A later version of heph can add
states, so treat a state that you do not know as "no added CAs".

An entry of `from` is `{kind, place, variable, path}`. The fields that its `kind`
does not use are null:

| `kind` | The CA comes from |
|---|---|
| `system` | the operating system. `place` is one of `looked_in`, or `the system` if the place is not known |
| `variable` | the file `path`, which `variable` names in heph's own environment |
| `runner_variable` | the file `path`, which `variable` names in the environment of the runner |
| `runner` | the environment of the runner. The runner gave heph the certificate itself and names no file |
| `outer_runner` | the runner that heph itself runs in |

`--check <host>` connects to a server as the target would
([EXEC_RUNNERS.md](EXEC_RUNNERS.md#checking-one-server)). `check` then has these
fields:

| Field | Meaning |
|---|---|
| `host` | the host, with its port if that is not 443 |
| `connected_from` | `heph` if the driver of the target connects from heph itself. Else `runner` if the target has a runner or is one, and `this_machine` if not. If `result` is `not_run`, perhaps nothing connected |
| `result` | one of the values below |
| `reason` | why `result` is not `verified`; null after a success |
| `ca_file` | the file with the CAs that the target accepts; null if it has none. From `heph`, the file that `SSL_CERT_FILE` names in heph's own environment; null on macOS, where heph's own clients do not read it |
| `proxy` | the scheme, host and port of the proxy that the check used; null without one |
| `not_tested` | the names of the target's variables that the check did not have, sorted, because their value needs a build or a sign-in. If one of them is a proxy variable or `SSL_CERT_FILE`, `result` is `not_run`. Variables that come from the target's deps and tools are not there either, and are not in this list |
| `presented` | the certificates that the server sent, its own first: `{name, issuer, sha256}`. `name` and `issuer` are null if heph cannot read them |
| `signed_by` | the CA that signed them, `{name, sha256, public, from}`; null if it is not in `ca_file`, or if heph cannot verify its kind of key or signature. Without a `ca_file`, it is a public CA or one that the system trusts. `public` is whether it is in Mozilla's list of public CAs, which heph carries. The system's own list does not change it. `from` is as in `added`, and is empty for a CA that is not there |
| `lacks_root` | whether `ca_file` has `signed_by` but not the root CA above it. Some programs then refuse the certificate. False if the certificate does not verify, and without a `ca_file` |
| `system_trusts` | whether the system trusts the certificate. Null with a `ca_file`, without a certificate, from `heph`, or if heph cannot tell |

| `result` | Meaning |
|---|---|
| `verified` | the target accepts the certificate. It verifies against `ca_file`. Without a `ca_file`, it verifies against the public CAs. From `heph`, it verifies with the CAs of heph's own clients |
| `untrusted` | the certificate does not verify against `ca_file`. From `heph`, it does not verify with the CAs of heph's own clients |
| `unreachable` | the check got no TLS connection |
| `proxy_refused` | the proxy did not open the connection |
| `no_bundle` | the target has no `ca_file`, and the certificate does not verify against the public CAs |
| `not_run` | heph does not know the result: it could not connect as the target would, the file that `SSL_CERT_FILE` names does not exist where the check ran, it could not verify the kind of key or signature of the CA, or could not read the system's list of CAs. `reason` says why |

With `--check`, the command exits 0 only if `result` is `verified`. Otherwise it
prints the record and exits 1.

A target that does not exist prints `null` and exits 1.

### `heph inspect hashin`

The record is `{addr, hashin}`. With `--inputs` it gains all that the key holds
([CACHE_KEYS.md](CACHE_KEYS.md#what-the-key-holds)), so two runs with different
keys print different documents. Without `--inputs` none of these fields is
written:

| Field | Meaning |
|---|---|
| `key_format` | the key's format, which the `hashin` begins with (`k4`) |
| `driver` | the driver's name |
| `def_hash` | the driver's hash of the target's definition, in hex. It covers the options that decide the output; each driver decides which those are. `heph inspect def` prints what the driver read |
| `references` | each kind of `${…}` that heph resolves in the target's options, once, `{kind, text}`: `kind` is `read`, `runtime_read`, `src`, `resource` or `endpoint`. `text` is the whole reference, such as `${resource:cpu}`, for a `resource` or an `endpoint`, and null for the others: the key holds no address there, and what a `read` or a `src` brings is among the `inputs` |
| `outputs` | each output group the target declares, `{group, paths}`, sorted by group |
| `support_files` | the support files it declares, a list of paths |
| `inputs` | the record of what each hashed input contributes to the key, in input order |

A path, in `outputs` and in `support_files`, is `{kind, path, collect}`. `kind`
is `file`, `dir` or `glob`, `path` is from the workspace's root, and `collect`
is whether heph collects it from the sandbox after the run. Paths are sorted by
kind, then path. These are the paths the target declares; `heph inspect outputs`
lists the files a run made.

The text output has these lines after the key, in this order:

- `driver …` and `def_hash …`;
- one `reference …` per reference;
- `output|<group>` per group, with an indented line per path (`file p/k.txt`,
  and `not_collected` after one that is not collected);
- `support_files` with its paths, when there are any;
- one line per input (`//p:a (via //p:G|lib) id=dep|one selection=all`), with
  one indented line per entry under it.

An input's line has `address_keyed` after the id when the key holds the
address. Then come `not_staged`, `staging=…`, `unpack_root=…`, `role=…` and
`annotations={…}`, where they are not `copied`, `dep` or empty.

An input's record:

| Field | Meaning |
|---|---|
| `addr` | the dep, without its selection or filters |
| `mode` | how the target takes it: `standard`, `link` or `tool`. The key holds a `tool`'s package |
| `via` | the outermost group it was selected through, `{group, name, reason}`. Null for the target's own input. `name` is its dep name there (or the selection an unnamed group passed through). `reason` is `selected` or `transitive_all_names`. The second is for an input inherited from the `transitive` of a member of a group with named deps, whatever name was selected |
| `origin_id` | the driver's own id for where the run reads the input, which the key holds as it is. Compare it, never parse it: its form is the driver's and can change. Inputs that share one are keyed in no order |
| `address_keyed` | true when the key holds `addr` whole: the run is told which target produced the input, so renaming that target reruns |
| `staged` | whether the input's files are in the sandbox. False for one that is only in the key, such as a `hash_deps` |
| `staging` | how they get there: `copied`, `read_only` (links to shared files) or `read_only_per_file`. An input that says nothing is `copied` |
| `unpack_root` | the directory of the sandbox the input is unpacked in, or null |
| `role` | what the input is to heph: `dep` (a tool and a `${read://…}` too), `runner`, `src` or `driver`. The schema also has `scratch`, `credential` and `runtime_read`, whose inputs are in no key |
| `annotations` | what else the driver notes on the input, by name. heph reads none of them |
| `selection` | the output group the reference selects, or `all` |
| `selected_group` | the same, but null when all groups are selected. This tells that case from a group named `all`. The text output adds `selected_group=all` for a group with that name and otherwise leaves this out |
| `filters`, `filters_ignored_by_content` | the reference's filters, sorted, which the key binds. The key still reads the whole selected artifacts, so an edit elsewhere in them reruns the target |
| `keyed_on` | what the dep's entries are made of: `output`, its real output hashes, or `inputs`, its own input hash, for a dep with `cache.key_on = "inputs"`. With `inputs` each `hashout` under `keyed` replaces the real one, and a change of the dep's output alone reruns nothing. Absent, in the output of an older heph, means `output`. The text output says `keyed_on=inputs` on the dep's line, and nothing for `output` |
| `keyed` | each entry the key reads, `{group, kind, hashout, reason}`, sorted by group and kind. `kind` is `output` or `support`. `reason` is `selected_group`, `all_groups`, or `support_always_keyed` (a dep's support files are keyed whatever the selection) |
| `skipped` | each output group of the dep the key does not read, `{group, reason: "not_selected"}` |

No field carries a timestamp, so two runs over the same inputs print the same
document. A `diff` of two documents says which part moved: the definition, an
output, or which dep, group and kind.

### Commands without JSON

These have no output flags. `--json`, `--fields` or `--jq` on them exits 2.

| Command | Why | Instead |
|---|---|---|
| `heph log` | its output is the log's bytes | `heph inspect failure --json` for the log's path |
| `heph session attach` | a terminal UI | `heph session show --json` |
| `heph inspect deps -i` | a terminal UI | `heph inspect deps --json` |
| `heph tool plugin add` | its result is the `.hephconfig` entry it writes | `heph tool plugin list --json` shows the plugin after |
| `heph tool completions` | its output is a shell script | |
| `heph tool coreutils run` | its output is the applet's; after the applet's name every argument is the applet's | |
| `heph tool build-lsp` (server) | it speaks JSON-RPC on stdio | `--explain … --json` |

These hidden commands have no JSON either:

- `gen-docs`: it prints markdown for the docs site.
- `__auth-helper`: its stdout is a credential-helper protocol.
- `tool gen-gitignore`, which is removed. It prints its removal message on
  stderr and exits 2 whatever it is given, `--json` included.

A test walks every command, hidden ones included, and holds this list. A new
command either opts in or is added to the list.
