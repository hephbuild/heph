# Command-line flags: the long form

`--help` says how to use a flag in one or two lines. What a flag does in
detail, and why it is shaped the way it is, lives in the doc of the feature it
belongs to:

| Flags | Doc |
|---|---|
| `-j`, `--resource` | [RESOURCES.md](RESOURCES.md) |
| `--no-scratch`, `tool clean --scratch`, `tool gc --scratch-*` | [SCRATCH.md](SCRATCH.md) |
| `--keep-failed-sandboxes`, `tool gc --failure-max-age-days` | [FAILURE_OUTPUTS.md](FAILURE_OUTPUTS.md) |
| `--json`, `--fields`, `--jq`, `run --json-out`, `query --candidates` | [JSON_OUTPUT.md](JSON_OUTPUT.md) |
| `run --raw`, entrypoint `ARGS`, `--shell` on an entrypoint | [ENTRYPOINTS.md](ENTRYPOINTS.md) |
| `tool build-lsp --explain` | [LSP.md](LSP.md) |
| `tool plugin list\|pack\|add\|check`, `tool resolve-plugins --force` | [PLUGINS.md](PLUGINS.md) |
| `-e`, `--dangerously-allow-all` | the query-language reference at the end of `heph run --help` |

The flags with no feature doc of their own are below.

A command's `--help` lists its own flags under `Options:` (and `Output:` for
the JSON flags), then the global flags every command takes, in two groups:
`Execution options:` (`--no-tui`, `--fail-fast`, `--keep-failed-sandboxes`,
`--auto-approve`, `-j`, `--resource`) and `Debug options:` (`--no-scratch`,
`--pprof-cpu`, `--stall-notice`, `--diag-backtrace`).

## Exit status

| Status | When |
|---|---|
| `0` | The command succeeded. |
| `1` | Any failure: a target, heph's own error, a missing target, an entrypoint's tool that exited non-zero or was killed by a signal heph did not receive. |
| `2` | A usage error: a flag or argument clap refused, or an output flag the command refuses (`--json` on an entrypoint run, `--fields`), or a `run --json-out` path that cannot be opened. |
| `130` | The command was cancelled: Ctrl-C, TERM or HUP reached heph itself. |

heph exits `130` only when heph itself received the signal. Three cases differ,
all on an entrypoint ([ENTRYPOINTS.md](ENTRYPOINTS.md#exit-status)). Two exit
`1` although a signal was involved: a signal that arrives after the tool exited,
which only cancels what heph is still finishing; and, in the default PTY mode, a
Ctrl-C the tool's PTY turned into a signal that killed the tool, which heph
never received. The third is `heph run --raw`, whose exit is the tool's own:
heph exits with its code, or dies of the signal that killed it. The tool's own
status is on stderr, as `✗ //t · exit status: N` or
`✗ //t · killed by signal N (NAME)`.

## An address's case

A package is a directory, so an address is as case-sensitive as the
filesystem it is on. On Linux `//PKG:abc` is not `//pkg:abc` and is not
found. On macOS's default case-insensitive APFS, `//PKG:abc` reads
`pkg/BUILD` and builds it again as a second target with its own def hash.
The two share one cache directory on disk, so each can trim the other's
cached revisions: a cache miss, never a wrong output. This difference between
the platforms is accepted: heph adds no case-exact check.
Write an address in its package's own case.

## Global flags on `log` and `version`

The global flags, execution and debug options alike (`--fail-fast`, `-j`,
`--resource`, `--auto-approve`, `--keep-failed-sandboxes`, `--no-scratch`,
`--pprof-cpu`, `--stall-notice`, `--diag-backtrace`, `--no-tui`) mean nothing
to `heph log` and `heph version`.
For one release those two still accept them, before or after the command
name, but hide them from their `--help`, ignore them (`-j 4 --resource cpu=8`
is not even checked) and warn on stderr once per flag given, however often it
is repeated (stdout, `--json`'s included, is unchanged):

```
WARN `--fail-fast` has no effect on `heph version` and will be refused in a future release
```

The exit code is the command's own. A later release refuses them with clap's
usage exit 2; refusing them at once would have turned a script's exit 0 into
a 2 without notice.

## `--shell`

```
heph run --shell //pkg:app            enter //pkg:app
heph run --shell=//pkg:lib //pkg:app   build //pkg:app, enter its dependency //pkg:lib
heph run --shell=//pkg:lib             same as `--shell //pkg:lib`
```

Bare `--shell` enters the single target the run names. A group of exactly one
member *is* that member, so it can be shelled into; a group of two or more, or
a multi-target selection, names no single target, and the run is refused rather
than guessing which one you meant.

`--shell=ADDRESS` says which one. ADDRESS may be any address this run resolves:
a selected target, a member a group inlines, or a dependency of either. That is
how you shell into a dependency without building it on its own. Every other
target in the run builds with no terminal. An address the run never resolves is
warned about, never silently ignored; the build still runs.

The target you enter always executes (never a cache hit) and its outputs are
not cached. It requires a terminal. The shell opens where the tool would run
and reads no system or personal bash config, so your aliases and prompt setup
are absent.

The session is neither logged nor redacted, so `env` in it shows any
credentials the target declares. It is also the only way a build target gets
stdin: a plain build's action reads `/dev/null`, since what it would read is no
part of its cache key.

## `--param`

```
heph run --param test=TestA //pkg:t                  same as //pkg:t@test=TestA
heph run --param test=TestA --param race=1 //pkg:t   bind two params
heph run --param test=TestA --shell //pkg:t          enter //pkg:t@test=TestA
```

A target can declare params (`params = {"test": heph.core.param()}` in its
BUILD file) and read them as `${param:test}` in a driver option that accepts
one. An address binds a param as an argument, `//pkg:t@test=TestA`.
`--param KEY=VALUE` binds one for you, merged into the address before anything
resolves, so a script or an editor never builds or quotes an address itself.
It is repeatable, one param per flag.

`--param` binds the **one** address `heph run` names. It is refused before
anything builds:

- with a selection (`//pkg/...`, a package, `-e`, a label): name one address,
  or put the value in each address;
- with a key given twice;
- with a key the address already binds to another value: `param \`test\` is
  \`A\` in the address and \`B\` in --param`. heph does not pick one. The same
  value in both places is the same address and is accepted.

A key the target does not take, neither a param it declares nor one of its
provider's address args, is refused when the target is read, as the same arg
in the address is: a BUILD target with no `params` takes no `--param` at all
([`ATTACH.md`](ATTACH.md#params)).

`--shell` on that address (bare, or `--shell=ADDRESS` naming it) enters the
bound address.

The key is a param name: `[a-z][a-z0-9_]{0,31}`. The value, here as in an
address or a param's default, is 1 to 65,536 bytes and must not:

- contain `"`, which no address can carry once quoted;
- contain a Unicode control (Cc) or format (Cf) character, the bidi
  overrides included;
- contain `${`, which would re-enter the template language;
- start with `-`, so a value read from source text cannot become a flag.

A key the target does not declare is refused when the target resolves, unless
its provider owns that argument (plugin-go's `v`, for one). A target declares
at most 8 params.

### Families

A param with no default is required, and a target with a required param is a
**family**: one target per value, none of them built until the value is given.
An address that leaves a required param unbound is refused by everything that
needs the target's def (a build, `heph run`, a dependency on it, `inspect
deps|def|hashin`) with the `FamilyUnbound` error. `heph inspect deps //pkg:t`
prints it as:

```
error: //pkg:t is a family: param `test` has no value
  give it one: //pkg:t@test=<value>
  its values come from pkg/a_test.go (heph inspect file pkg/a_test.go lists them)
```

and `heph run` draws the same message and hints in the target's failure box,
the first one as `give it one: heph run --param test=<value> //pkg:t` when
the run named the family itself. A family reached through a dependent keeps
the address form: that is what the dependent's `deps` can write. An address
that names an undeclared param gets the same split (`address it as:` under
`inspect`, `run it with: heph run --param …` under `heph run`). The last hint
lists the files its `attach` entries name, relative to the workspace root,
when it has any.
`heph run --json` carries the refusal typed, as the record's `family_unbound`
object (`missing`, `attach`), not as text.

A selection skips a family it does not name: `//...`, a package, a
label or a query expression builds every other target, and the run's summary
counts what it skipped (`1 family skipped`, `N families skipped`). Naming the
family's address (`heph run //pkg:t`, also with a label filter beside it) is
refused as above. `heph query` lists a family, and its
`--json` `deps` and `hashin` are null for one the address leaves unbound.

## `-D`, `--dashboard`

The command starts on the dashboard instead of the one-line status. When it
ends, whichever screen is up stays until you press q (Esc still steps back to
the line, which holds too); the exit code is the command's. Without a terminal
it prints one warning and runs with the plain output.

## `--force`

`--force` applies to every target the selector matches, wherever the run first
reaches it, including targets of a matched package that a listing does not
show. Other dependencies still come from cache.

## Hang diagnostics

### `--stall-notice`

heph watches its own event stream. If nothing at all advances for the given
duration while work is outstanding, it appends one paragraph to
`<home>/diag/stall-<pid>.log` naming what is open, for how long, and whether any
bytes are moving, and logs the path at `warn`. `--stall-notice=off` disables it;
the default is 60s. The text is a diagnostic, not a stable interface: parse the
JSON surface instead.

Its `runtime` and `blocking` lines are one reading of heph's own tokio runtime.
Ready tasks or queued jobs that stay above zero across reports mean heph has work
it is not getting to. Zero does not clear heph: a deadlocked build has nothing
ready either. With `HEPH_POLL_DELAY_TRACE=1`, set when the command starts, heph
also records how long ready tasks waited for a worker: `poll delay` in the
report, and an `info` log when the command finishes. Neither covers a plugin's
runtime.

### `--pprof-cpu PATH`

Samples CPU and writes a pprof profile to PATH. `kill -USR2 <pid>` snapshots
the profile so far without stopping the run, which is the point of the flag: a
hung build never reaches exit. A filtered final report is also written at exit.

### `--diag-backtrace`

`SIGQUIT` always writes the in-flight report (what work is open and what it is
waiting on). That is the half that names the stuck work, and an ordinary thread
writes it. `--diag-backtrace` adds per-thread backtraces, which are captured
*inside a signal handler*: that calls the DWARF unwinder and the allocator,
neither of which is async-signal-safe. A thread interrupted inside `malloc`
re-enters it from its own handler and deadlocks holding the arena lock, taking
the whole process with it.

It is off by default because that outcome is the opposite of what a hang
diagnostic is for. Turn it on only when the in-flight report was not enough, on
a run you are willing to lose.
