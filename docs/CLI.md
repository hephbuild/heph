# Command-line flags: the long form

`--help` says how to use a flag in one or two lines. The doc of a feature says
in detail what its flags do, and why they work as they do:

| Flags | Doc |
|---|---|
| `-j`, `--resource` | [RESOURCES.md](RESOURCES.md) |
| `--no-scratch`, `tool clean --scratch`, `tool gc --scratch-*` | [SCRATCH.md](SCRATCH.md) |
| `--keep-failed-sandboxes`, `tool gc --failure-max-age-days` | [FAILURE_OUTPUTS.md](FAILURE_OUTPUTS.md) |
| `--json`, `--fields`, `--jq`, `run --json-out`, `query --candidates` | [JSON_OUTPUT.md](JSON_OUTPUT.md) |
| `run --raw`, entrypoint `ARGS`, `--shell` on an entrypoint | [ENTRYPOINTS.md](ENTRYPOINTS.md) |
| `tool build-lsp --explain` | [LSP.md](LSP.md) |
| `tool plugin list\|pack\|add\|check`, `tool resolve-plugins --force` | [PLUGINS.md](PLUGINS.md) |
| `run --frozen` | [CODEGEN.md](CODEGEN.md#checking-committed-files-in-ci---frozen) |
| `-e`, `--dangerously-allow-all` | the query-language reference at the end of `heph run --help` |

The flags with no feature doc of their own are below.

A command's `--help` lists its own flags first, under `Options:` (and `Output:`
for the JSON flags). Then it lists the global flags every command takes, in two
groups:

- `Execution options:` `--no-tui`, `--fail-fast`, `--keep-failed-sandboxes`,
  `--auto-approve`, `-j`, `--resource`;
- `Debug options:` `--no-scratch`, `--pprof-cpu`, `--stall-notice`,
  `--diag-backtrace`.

## Exit status

| Status | When |
|---|---|
| `0` | The command succeeded. |
| `1` | Any failure: a target, heph's own error, a missing target, an entrypoint's tool that exited non-zero or was killed by a signal heph did not receive. |
| `2` | A usage error: a flag or argument that the argument parser (clap) refused, an output flag the command refuses (`--json` on an entrypoint run, `--fields`), or a `run --json-out` path that cannot be opened. |
| `130` | The command was cancelled: Ctrl-C, TERM or HUP reached heph itself. |

heph exits `130` only when heph itself received the signal. Three cases differ,
all on an entrypoint ([ENTRYPOINTS.md](ENTRYPOINTS.md#exit-status)):

- A signal that arrives after the tool exited gives `1`. It only cancels what
  heph is still finishing.
- In the default PTY mode, a Ctrl-C that kills the tool gives `1`. The tool's
  PTY turned the Ctrl-C into a signal, and heph never received it.
- `heph run --raw` exits as the tool did: heph exits with the tool's code, or
  dies of the signal that killed the tool.

The tool's own status is on stderr, as `✗ //t · exit status: N` or
`✗ //t · killed by signal N (NAME)`.

## An address's case

Write an address in its package's own case. A package is a directory, so an
address is as case-sensitive as the filesystem it is on.

- On Linux `//PKG:abc` is not `//pkg:abc` and is not found.
- On macOS's default case-insensitive APFS, `//PKG:abc` reads `pkg/BUILD` and
  builds it again as a second target with its own def hash. The two targets
  share one cache directory on disk, so each can trim the other's cached
  revisions. The result is a cache miss, never a wrong output.

This difference between the platforms is accepted: heph does not check the
exact case.

## Global flags on `log` and `version`

The global flags have no meaning for `heph log` and `heph version`. This holds
for the execution options and the debug options: `--fail-fast`, `-j`,
`--resource`, `--auto-approve`, `--keep-failed-sandboxes`, `--no-scratch`,
`--pprof-cpu`, `--stall-notice`, `--diag-backtrace`, `--no-tui`.

For one release those two commands still accept them, before or after the
command name. They hide the flags from their `--help` and ignore them:
`-j 4 --resource cpu=8` is not even checked. stdout, `--json`'s included, is
unchanged. They warn on stderr once per flag given, however often it is
repeated:

```
WARN `--fail-fast` has no effect on `heph version` and will be refused in a future release
```

The exit code is the command's own. A later release will refuse these flags as a
usage error, exit 2. The warning comes first, because an immediate refusal would
turn a script's exit 0 into a 2 without notice.

## `--shell`

```
heph run --shell //pkg:app            enter //pkg:app
heph run --shell=//pkg:lib //pkg:app   build //pkg:app, enter its dependency //pkg:lib
heph run --shell=//pkg:lib             same as `--shell //pkg:lib`
```

Bare `--shell` enters the single target the run names. A group of exactly one
member *is* that member, so you can enter it. A group of two or more, or a
multi-target selection, names no single target. heph then refuses the run
instead of guessing which one you meant.

`--shell=ADDRESS` says which one. ADDRESS may be any address this run resolves:
a selected target, a member a group inlines, or a dependency of either. That is
how you enter a dependency without building it on its own. Every other target in
the run builds with no terminal. For an address the run never resolves, heph
prints a warning, and the build still runs.

The target you enter always executes (never a cache hit) and its outputs are
not cached. `--shell` requires a terminal. The shell opens where the tool would
run. It reads no system or personal bash config, so your aliases and prompt
setup are absent.

The session is neither logged nor redacted, so `env` in it shows any
credentials the target declares. It is also the only way a build target gets
stdin. In a plain build the action reads `/dev/null`, because what it would read
is no part of its cache key.

## `--param`

```
heph run --param test=TestA //pkg:t                  same as //pkg:t@test=TestA
heph run --param test=TestA --param race=1 //pkg:t   bind two params
heph run --param test=TestA --shell //pkg:t          enter //pkg:t@test=TestA
```

A target can declare params (`params = {"test": heph.core.param()}` in its
BUILD file) and read them as `${param:test}` in a driver option that accepts
one. An address binds a param as an argument, `//pkg:t@test=TestA`.
`--param KEY=VALUE` binds one for you: heph merges it into the address before
anything resolves. So a script or an editor never builds or quotes an address
itself. Repeat the flag to bind more, one param per flag.

`--param` binds the **one** address `heph run` names. It is refused before
anything builds:

- with a selection (`//pkg/...`, a package, `-e`, a label): name one address,
  or put the value in each address;
- with a key given twice;
- with a key the address already binds to another value: `param \`test\` is
  \`A\` in the address and \`B\` in --param`. heph does not pick one. The same
  value in both places is the same address and is accepted.

A target takes the params it declares and the address args of its provider (for
example plugin-go's `v`). heph refuses any other key when it reads the target, as it refuses the same arg
in the address. So a BUILD target with no `params` takes no `--param` at all
([`ATTACH.md`](ATTACH.md#params)).

`--shell` on that address (bare, or `--shell=ADDRESS` naming it) enters the
bound address.

The key is a param name: `[a-z][a-z0-9_]{0,31}`. The value, here as in an
address or a param's default, is 1 to 65,536 bytes and must not:

- contain `"`, which no address can carry once quoted;
- contain a Unicode control (Cc) or format (Cf) character, the bidi
  overrides included;
- contain `${`, which heph would read as the start of another reference;
- start with `-`, so a value read from source text cannot become a flag.

A target declares at most 8 params.

### Families

A param with no default is required, and a target with a required param is a
**family**: one target per value, none of them built until the value is given.
Everything that needs the target's def refuses an address that leaves a
required param unbound, with the `FamilyUnbound` error. That is a build,
`heph run`, a dependency on it, and `inspect deps|def|hashin`.
`heph inspect deps //pkg:t` prints the error as:

```
error: //pkg:t is a family: param `test` has no value
  give it one: //pkg:t@test=<value>
  its values come from pkg/a_test.go (heph inspect file pkg/a_test.go lists them)
```

`heph run` draws the same message and hints in the target's failure box. When
the run named the family itself, the first hint is
`give it one: heph run --param test=<value> //pkg:t`. A family reached through a
dependent keeps the address form, because that is what the dependent's `deps`
can write. The last hint lists the files its `attach` entries name, relative to
the workspace root, when it has any.

An address that names an undeclared param gets the same two forms:
`address it as:` under `inspect`, and `run it with: heph run --param …` under
`heph run`.

`heph run --json` carries the refusal typed, as the record's `family_unbound`
object (`missing`, `attach`), not as text.

A selection skips a family it does not name: `//...`, a package, a label or a
query expression builds every other target. The run's summary counts what it
skipped (`1 family skipped`, `N families skipped`). Naming the family's address
(`heph run //pkg:t`, also with a label filter beside it) is refused as above.
`heph query` lists a family. In its `--json`, `deps` and `hashin` are null for
one the address leaves unbound.

## `-D`, `--dashboard`

The command starts on the dashboard instead of the one-line status. When the
command ends, the current screen stays until you press q. Esc still goes back to
the one-line status, which stays too. The exit code is the command's. Without a
terminal it prints one warning and runs with the plain output.

## `--force`

`--force` applies to every target the selector matches, wherever the run first
reaches it. This includes targets of a matched package that a listing does not
show. Other dependencies still come from cache.

## Hang diagnostics

### `--stall-notice`

heph writes a report when a run makes no progress. It watches its own event
stream. If nothing at all advances for the given duration while work is
outstanding, it appends one paragraph to `<home>/diag/stall-<pid>.log` and logs
the path at `warn`. The paragraph names what is open, for how long, and whether
any bytes are moving. The default is 60s, and `--stall-notice=off` disables it.
The text is a diagnostic, not a stable interface: parse the JSON output instead.

Its `runtime` and `blocking` lines are one reading of heph's own tokio runtime.
Ready tasks or queued jobs that stay above zero across reports mean that heph
has work it does not get to. Zero does not prove that heph is healthy: a
deadlocked build has nothing ready either.

With `HEPH_POLL_DELAY_TRACE=1`, set when the command starts, heph also records
how long ready tasks waited for a worker. This is `poll delay` in the report,
and an `info` log when the command finishes. Neither the lines nor the poll
delay cover a plugin's runtime.

### `--pprof-cpu PATH`

The flag samples CPU and writes a pprof profile to PATH. `kill -USR2 <pid>`
writes the profile so far without stopping the run. That is the point of the
flag: a hung build never reaches exit. heph also writes a filtered final report
at exit.

### `--diag-backtrace`

`SIGQUIT` always writes the in-flight report: what work is open and what it is
waiting on. This part names the stuck work, and an ordinary thread writes it.

`--diag-backtrace` adds per-thread backtraces, which heph captures *inside a
signal handler*. That calls the DWARF unwinder and the allocator, and neither is
async-signal-safe. A thread interrupted inside `malloc` re-enters it from its
own handler. It then deadlocks while it holds the arena lock, and the whole
process hangs.

So the flag is off by default: a hang diagnostic must not cause a hang. Turn it
on only when the in-flight report was not enough, on a run you are willing to
lose.
