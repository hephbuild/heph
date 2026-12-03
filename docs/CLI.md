# Command-line flags: the long form

`--help` says how to use a flag in one or two lines. What a flag does in
detail, and why it is shaped the way it is, lives in the doc of the feature it
belongs to:

| Flags | Doc |
|---|---|
| `-j`, `--resource` | [RESOURCES.md](RESOURCES.md) |
| `--no-scratch`, `tool clean --scratch`, `tool gc --scratch-*` | [SCRATCH.md](SCRATCH.md) |
| `--keep-failed-sandboxes`, `tool gc --failure-max-age-days` | [FAILURE_OUTPUTS.md](FAILURE_OUTPUTS.md) |
| `--json`, `--fields`, `--jq`, `query --candidates` | [JSON_OUTPUT.md](JSON_OUTPUT.md) |
| `run --raw`, entrypoint `ARGS`, `--shell` on an entrypoint | [ENTRYPOINTS.md](ENTRYPOINTS.md) |
| `tool build-lsp --explain` | [LSP.md](LSP.md) |
| `-e`, `--dangerously-allow-all` | the query-language reference at the end of `heph run --help` |

The flags with no feature doc of their own are below.

## Exit status

| Status | When |
|---|---|
| `0` | The command succeeded. |
| `1` | Any failure: a target, heph's own error, a missing target, an entrypoint's tool that exited non-zero or was killed by a signal heph did not receive. |
| `2` | A usage error: a flag or argument clap refused, or an output flag the command refuses (`--json` on an entrypoint run, `--fields`). |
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

## Build flags on commands that build nothing

The global build flags (`--fail-fast`, `-j`, `--resource`, `--auto-approve`,
`--keep-failed-sandboxes`, `--no-scratch`, `--pprof-cpu`, `--stall-notice`,
`--diag-backtrace`, `--no-tui`) mean nothing to `heph log` and `heph version`.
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
