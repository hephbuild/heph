# Sessions

Every heph process that runs a command under the TUI (`run`, `query`, `gc`, …:
anything going through `tui::run_app`) records what it is doing to a session
directory. Another terminal lists the sessions, prints a snapshot of one, or
attaches the same TUI to it. Nothing has to be decided before the run starts.

```
heph session list [--all] [--json]
heph session show <id> [--json]
heph session attach <id>
heph session inflight <id> [--json]
```

The line backend announces the session on stderr when it starts, never on
stdout:

```
heph: session d1v9q02kf5 (heph session attach d1v9q02kf5)
```

An `<id>` is the full id, the pid of a **live** session, or a unique prefix
or suffix of an id; an ambiguous one lists the candidates. Give the suffix
(the last 4–5 characters, `heph session attach 02kf5`) or the pid: an id
is 42 bits of start time over 8 random bits, so its leading characters are
the time, and two runs started within about 2 minutes share a 5-character
prefix.

## Commands and exit codes

| Command | Does | Exit |
| --- | --- | --- |
| `list` | One row per session of this workspace (`--all`: every workspace; outside a workspace, every one, with a note on stderr), live first: ID, WORKTREE, COMMAND, STATE, EXIT, PROGRESS, NOW. Reads `meta.json` and `status.json` only. | 0 |
| `show <id>` | The TUI's frame printed once as text, then a "Stuck on" block: lock waits naming the session that holds the lock (followed to the root of the chain, falling back to the pid), admission waits, waits for a remote cache's credential, waits for the download of a plugin's asset, targets running over 30s, and one `Next:` line. | 0 |
| `attach <id>` | The interactive TUI on the session, following it live, on the dashboard: there is no line view and no `-D` (a `gc` session has no dashboard and shows the line); `q` or Ctrl-C detaches and never cancels it. Once the session has ended (or if it was over when attached) the view stays up with a notice saying how it ended, until `q` or Ctrl-C. Without a terminal it follows in line form and exits at the end. | the session's end: 0, 1 or 130, on quit after the end; 0 on detach |
| `inflight <id>` | The session's in-flight report (what the `SIGQUIT` dump carries), asked for through the session directory; waits 5s. | 0 |

Every error of `heph session` itself exits **1**, as every heph command's
does (130 for a cancel): no such session, an ambiguous id, a directory format
newer than this heph, a lost session for `attach`, a session whose `End`
carries no exit code, an `inflight` that is not answered or is asked of an
ended session. Each prints its reason on stderr.

`attach` mirrors how the session ended as heph's own codes: **0**, **1** for
a failure, **130** for a cancel. A session that recorded any other code (one
recorded by an older heph, which used 125 and passed an entrypoint's code
through, or a value that is not an exit status) mirrors as 1, and `attach`
names the recorded code on stderr: `heph: session <id> exited N; exiting 1`.
A session whose `End` carries no code (killed by a signal, or it panicked)
is reported as an error with that reason. An agent tells "the run failed"
from "the wait failed" by stderr (an error message, or nothing for a mirrored
code), or by `heph session show <id> --json`.

STATE is computed by the viewer, never stored: `running`; `waiting` (every
open target is in a lock, admission, cache-credential or download wait); `quiet` (no
event for longer than the stall notice, 60s when it is off: not a verdict, a long compile is
quiet too, and `show` says "no events for 1m05s; N targets still running");
`ok` or `failed` once `End` is
written; `lost` when the lock is free and there is no `End` (killed, or
crashed).

`HEPH_NO_SESSION=1` makes the session private: no start line, and nothing
another terminal can see. It is still recorded, into
`~/.heph/private-sessions/<id>/` instead of `sessions/`, because a closed full
screen replays its log lines from there (see [Recording](#recording)); `list`
never reads that directory, so `show` and `attach` cannot name it. The run
removes it when it finishes, and every session start, public or private,
sweeps the private sessions a killed run left (see [Retention](#retention)).
It is read once, by the front end, beside `HOME`; with no `HOME` it records
nothing. This is a change of contract: before run logs, `HEPH_NO_SESSION=1`
wrote nothing under `~/.heph` at all. It now writes there while the run
lasts, so a caller that set it to keep `HOME` untouched (a read-only home, a
sandbox that captures it) should use `--raw`, which still records nothing,
or point `HOME` somewhere writable. With no `HOME` or an unwritable `~/.heph`
a public run records
nothing and says so once with a `warn!`.

`heph run --raw` sets up no session at all: no directory, no recorder, no
start line, and no warning, so its stderr carries only the tool's bytes and
heph's failures. (`--raw` is also what lowers heph's log to `warn`; there is
no separate quiet flag.) It still names another session in a lock-wait
notice: that only reads.

### heph inside a target

A target that runs heph (a test of a BUILD file, a tool wrapping `heph
query`) starts a heph of its own, and that heph records a session like any
other. Where it lands depends on what the target passes through:

- With no `HOME` in the target's environment (the default: a target sees only
  what it declares), the nested heph records nothing and says so once with a
  `warn!`.
- With `pass_env = ["HOME"]` (or `["*"]`, or `runtime_pass_env`), and in an
  `entrypoint = True` target, which runs with the whole environment, the
  nested heph writes to the real `~/.heph/sessions`, beside the outer run's.
  `heph session list` shows it as one more session, and retention removes it
  like any other.
- With `HOME` pointed inside the target's sandbox (a test that gives heph a
  scratch home), the nested heph writes `.heph/sessions/<id>/` there, inside
  the sandbox. A directory or glob output that covers it captures the session
  directory into the target's outputs, and with it a fresh id and timestamps
  on every run. Set `HEPH_NO_SESSION=1`, or use `--raw`.

Either way the outer run is unaffected: nothing about its session reaches the
target (I1), so the nested run is a separate session, never a child of the
outer one. A target that runs heph should set `HEPH_NO_SESSION=1` in its
`env`, or use `heph run --raw` when it only wants the tool's bytes, which
records nothing and prints no start line.

## Layout

`~/.heph/sessions/<id>/`, directory 0700, files 0600 (the per-user directory
that also holds the plugin cache; `hcore::userdir`). `heph tool clean` and
`gc` work on the cache by target and never touch `sessions/`, even for a
workspace rooted at `$HOME`, whose home is `~/.heph`.

| File | Written | Holds |
| --- | --- | --- |
| `meta.json` | once at start, temp + rename | `format`, id, `owner_pid`, start time, heph version, argv, cwd (`HEPH_CWD` when set), workspace root and home, label, interactive, `capabilities` |
| `lock` | `flock` taken at start, held until exit | nothing: held means alive |
| `events.ndjson` | appended, flushed every 250ms and at exit | one record per line |
| `status.json` | temp + rename, at most once a second, only when changed | a `SessionSnapshot`, each list capped at its first 100 entries |
| `inflight.request` | by a viewer, temp + rename | nothing; the owner consumes it |
| `inflight.txt` | by the owner, temp + rename | the last in-flight report |

`status.json` keeps at most the first 100 entries of each list (`running`,
`waiting`, `failed`, `lock_waits`, `admission_waits`, `credential_waits`,
`download_waits`), plus `totals.<list> = {total, truncated}` with the full
length, except for `download_waits`. This reverses A17
(user decision), the design amendment that kept full lists: a 50k-target
build that fails wide would otherwise rewrite megabytes every second, and
`list` reads it for every session. The counts (`counts`, including
`running_unblocked`, which `waiting` is derived from) are over the full
lists. A `status.json` without `running_unblocked` (a writer from before the
field) is read by comparing the `running` and `waiting` lists, as it was
before the cap. `list` reads only `status.json` and stays cheap; `show` (text and
`--json`) and `attach` fold `events.ndjson` and have every entry. Past the
event log's 64 MiB cap a fold is short of the run, so `show --json` prints
`status.json` instead, capped, and its `totals` say so.

The id is 10 Crockford base32 characters: 42 bits of start time in ms, then 8
random bits, so ids sort by start. Uniqueness comes from `create_dir` (not
`create_dir_all`), regenerated on `EEXIST`.

## Records

One line of `events.ndjson` is

```json
{"at_unix_ms": 1794666004822, "kind": {"type": "ExecuteStart", "addr": "//p:t", …}}
{"at_unix_ms": 1794666004822, "session": {"type": "End", "exit_code": 1, "panicked": false}}
```

`kind` is a `BuildEventKind` byte for byte as on the plugin wire
(`crates/core/src/events.rs`), with the same skew rules: an unknown variant
decodes as `Unknown`. `session` is a `SessionRecordKind`: `Log {level, msg,
seq}` (every line the terminal shows, at the terminal's own filter, so
`debug!` lines under `-v` too, and diagnostics with an empty `level`; lossy
UTF-8, stored verbatim and escaped by the viewer on output; `seq` numbers the
sink's lines from 1), `End {exit_code,
panicked}`, `Truncated`, `InflightWritten`, and
`Unknown` for anything newer. Both keys are optional; a line with neither is
skipped.

What the run's terminal showed besides events and log lines is recorded too,
so `attach` draws it (see [Attach](#attach)):

- `Label {label}`: the TUI's bottom label changed (`meta.json` holds the first).
- `Approval {prompt, standing}`: the approval banner changed; `prompt` is
  `{queue: [{seq, addr, queued_at_unix_ms, notices: [{name, sources: [{addr,
  origin}]}]}]}`, every pending request oldest first (the front one is what
  the banner names), or absent once nothing is pending. `origin` says where one artifact's bytes
  are kept, tagged by `kind`: `cache {addr, revision, hashout}` (an entry of
  the local cache under the run's home), `file {path, out_path, x, hashout}`
  (a source file read in place, `path` relative to the workspace root), or
  `view {source, paths}` (a `relocate` of another origin, as
  `(source path, path)` pairs). Never the notice's content, and no notice is
  written anywhere or held whole in memory: the running process and every
  viewer read it from the store by `sources`, through the same reader
  (`ApprovalPromptNotice::read` with the engine's `read_notice_from_store`:
  read-only, no build, no fetch, no write), rooted at the session's home and
  at `meta.workspace_root`. A `cache = False` input, whose revision would
  otherwise live only in the run's memory, is spilled into the durable local
  cache before the gate asks, under its own `{hashin}_{nanos}` key, which no
  lookup hits. The reader stops at 4 MiB (`NOTICE_READ_CAP`); past it the
  text ends with `… notice truncated: N of M bytes shown; full text: heph
  inspect outputs <addr>`. A source not where it was recorded — a revision
  gc'd since, a source file changed or gone — or a record with no `sources`
  reads as "notice unavailable". A record from an older heph, whose sources
  have another shape, does not decode: there is no fallback. `standing` is
  `approve` or `reject` once Y or N set a standing decision for the build,
  absent otherwise.
- `Finished`: the TUI was torn down; `at_unix_ms` is the instant its final
  summary was measured against.
- `Output {text}`: text the process wrote straight to its terminal, today the
  failure report printed after the teardown; its first 1 MiB, with a marker
  line when it was cut.

`RunLog {addr, hashin, file}` says where a running target's live log is:
`file` is relative to `meta.json`'s home (`runs/<id>/<n>.log`), written when
the run's first byte creates it, and past the cap. A session with no
`RunLog` of an addr (a heph from before them, say) simply has no live log
of it. A reader (`tui::session::find_run_log`) trusts it
only for a session whose `meta.json` names its own home, while that
session's lock is held and no `ExecuteEnd` for the addr follows it; a file
gone under such a record means the run ended. `file` must be
`runs/<dir>/<name>`, reached through no symlink, or it reads as absent.

All four were added without a format bump: a heph from before them decodes
each as `Unknown` and skips it. A reader skips and counts a complete line that does not decode and
never stops on one, and waits for a trailing partial line to complete. `Log`
and `End` never become `BuildEventKind` variants: a plugin hook must not
receive them.

## Versioning

Three things are versioned separately, and each is bumped only on an
incompatible change:

- **`meta.json` `format`** versions the directory contract: file names, the
  lock, the id scheme, cleanup. `show`/`attach`/`inflight` refuse a newer
  format naming both versions; `list` shows a placeholder row ("format N,
  needs newer heph") and exits 0. `show` run by a heph older than
  `meta.heph_version` warns that the session may be shown incomplete;
  `list`, `attach` and `inflight` do not warn.
- **`SessionSnapshot.version`** versions `status.json` on disk, and nothing
  else: `show --json` leaves it out (its stability is the CLI's, below).
  It is still 1 with the list cap and `totals`, because no heph has shipped a
  snapshot yet: version 1 is what the first release carries, cap included.
  The cap is not an additive change, since it changes what the existing lists
  mean (the first 100 entries, not all of them), so a reader that ignored
  `totals` would misread a cut list as whole. From the first release on, a
  change of meaning like that bumps the version; only new fields come without
  one.
- **`events.ndjson`** only grows additively: new record kinds and fields,
  never a changed meaning.

New fields are `#[serde(default)]` and unknown ones are ignored. Two things
are frozen for **every** format: the `lock` file name and its `flock`
meaning. That is what lets cleanup, which never parses `meta.json`, work on a
session of a format it cannot read: a held lock with an unreadable `meta.json`
is a live session of unknown format.

### `--json`

`list`, `show` and `inflight` take `--json`, `--fields` and `--jq`, with the
rules every heph command follows (`docs/JSON_OUTPUT.md`): `--fields help`
lists each command's fields.

`list --json` is an array, one element per session, `[{id, owner_pid, argv,
workspace_root, cwd, state, started_unix_ms, last_event_unix_ms, exit_code,
panicked, progress, now, blocked_on, format}]`, sorted by id, times in
absolute unix ms; `[]` when there is no session:

- `progress` is PROGRESS as numbers, `{done, total, total_complete,
  running_ops, failed}`, `null` before the session wrote its first
  `status.json`:
  - `total` is the matched targets: `null` before the matcher reported,
    provisional until `total_complete`.
  - `done` is `counts.matched_done` (matched targets that finished) once
    `total` is known, and `counts.finished` (every finished target, matched or
    not) before that.
  - `running_ops` is the targets with an operation open (executing, reading
    or writing a cache), counted in full. It is not `counts.in_flight`, which
    also counts a target between its result's start and end with no operation
    open, such as one waiting on a lock, on a cache's credential, on a
    download or on its deps.
- `now` is NOW for a live session (the lock or pool it waits on, or the cache
  credential or download while every running target waits, else its oldest running
  target); `null` once it ended. It is human text and may change wording: an agent reads `blocked_on` and `progress` instead.
- `panicked` is true when the session ended in a panic, whatever its
  `exit_code`.
- `blocked_on` entries are `{kind: "lock", addr, holder_pid, holder_session}`,
  `{kind: "admission", addr, pool}`, `{kind: "credential", addr,
  credential}` (a target waiting for a remote cache's credential) or `{kind:
  "download", addr, plugin, asset}` (one waiting for a plugin's asset). From
  `status.json`, so at most the first 100 of each kind.
- `format` appears only on the row of a session in a newer directory format,
  which this heph reads no further: that row has `owner_pid: null`, empty
  `argv`, `null` progress and `state: "unknown"`. `owner_pid` is never `null`
  otherwise.

`show --json` is one object: the viewer's `id`, `state`, `blocked_on`,
`chain_root` and `next`, then the snapshot field by field
(`approval_standing`, present only while a standing approval decision acts on
the build, `first_event_unix_ms`, `last_event_unix_ms`, `counts`, `running`,
`waiting`, `failed`, `lock_waits`, `admission_waits`, `credential_waits`
(`[{addr, credential, since_unix_ms}]`), `totals`, `truncated`, `end`). The
snapshot's own `version` is not printed: it versions `status.json` on disk, not this output. The snapshot is folded from the event log, every
list in full, unless the log reached its 64 MiB cap: then it is `status.json`,
each list capped at 100 entries, and `totals` says which were cut.
`blocked_on` has `list --json`'s shape, but from that same snapshot, so it is
in full where `list`'s, which comes from `status.json`, has at most 100
entries of each kind. `chain_root` is the id of the session at the root of
the first lock chain, `null` when no chain leads to a session. `next` is
`{kind, command, argv, cwd, reason}`; `kind` is one of `attach`, `show_holder`, `inflight`,
`inspect_failure`, `rerun`, `list`, `none` and may gain values.

- `command` is display text for a person: each word shell-quoted where it
  needs it, so it pastes back into a shell, then escaped for the terminal; a
  `rerun` names its program by file name. Don't parse it.
- `argv` is what an agent runs: the exact words, unquoted and unescaped. For
  `rerun` it is the recorded `argv`, the program as recorded; for the others,
  `heph` and its arguments.
- `cwd` is the directory to run `argv` in: the recorded `cwd` for `rerun`,
  `inspect_failure` and `list`, which depend on it; `null` for the commands
  that take a session id and run from anywhere, or when no `cwd` was recorded.
- All three are `null` for `none`.
- A failed session's `inspect_failure` names the first **culprit** the
  session recorded: a target that failed on its own, or the target a broken
  source file was reached through (whose `inspect failure` answers with the
  file's record). It never names a target skipped because a dependency
  failed, even one that ended first: that target keeps no record, and
  `heph inspect failure` would print `null` for it. A failed session with no
  culprit recorded gets `rerun`.

The text `Next:` line prints `command` alone, its reason on the line below.

`inflight --json` is `{id, report}`.

A shipped field is never renamed or removed and never changes type; a change
that would is a new field (`docs/JSON_OUTPUT.md`, "Stability"). No output
carries a version to bump. `state` is computed by the viewer and may
gain values; a consumer treats one it does not know as unknown, not as an
error. `state` also depends on the viewer's `--stall-notice` (the `quiet`
threshold), so two viewers can disagree on it; `last_event_unix_ms` is the
stable signal for "has it gone silent".

## Invariants

| # | Rule |
| --- | --- |
| I1 | Watching never changes the build. The recorder reaches no hash and no target's argv, env or files; a recording failure never fails, blocks or slows a build task. The session id and directory are **never exported to the environment**: a session runner or `pass_env = ["*"]` would carry them into targets. |
| I2 | A session is alive exactly while its lock is held. The fd is `O_CLOEXEC`, so a child outliving heph cannot keep it alive. |
| I3 | Only the owning process writes a session directory, and only it cleans. A viewer's **only** write is `inflight.request`. |
| I4 | `events.ndjson` is append-only, one complete record per line; a reader ignores a trailing partial line until it is complete. |
| I5 | A record's `kind` is a `BuildEvent` exactly as on the plugin wire; `meta.json` carries its format, and a viewer refuses a newer one by name. |
| I6 | A session holds nothing the terminal would not have shown (argv, log lines, failing log tails), user-only. |
| I7 | A viewer **never signals** a process. `inflight` drops `inflight.request`; the owner's diag sweeper (one `stat` per 200ms tick) writes `inflight.txt`, removes the request and records `InflightWritten`, which the viewer waits for. `meta.json`'s `capabilities` must list `inflight`. |

### Recording

The process's session is a `SessionSlot` that `main` owns: there is no
process-wide instance. `main` configures it and hands it to whatever records
into it — every command, as its own argument beside the sink;
`bootstrap::new_engine` (the workspace for `meta.json`); the `LogSink`, which
keeps a reference only to tee its lines into the open session; the diag
sweeper; and the error renderer. `tui::run_app` takes the session as an
explicit argument (a debug build asserts it is the sink's slot) and opens it
lazily (a viewer's `App::records_session()` is false), and `main` finishes it with the exit code
just before it returns its `ExitCode`, ahead of anything slow on the way out
(telemetry, the profiler). Both
backends consume a tapped receiver that moves each event to the recorder right
after the view folds it, so what is recorded is what was shown, paused TUI
included. The recorder is its own OS thread behind an unbounded channel:

- It writes `End`, flushes, writes `status.json`, **then** releases the lock,
  so "lock free and no `End`" means exactly "crashed". A panic unwinding
  through `run_app` writes `End {panicked: true}`. The join at exit is bounded
  (3s).
- On a write failure it latches "stopped" before its one `warn!` (which the
  log tap would otherwise feed back to it) and drops its receiver; it stops the
  same way past 500k pending events. A stopped recorder keeps its lock until
  the process exits, so the session reads as live while it is.
- `events.ndjson` stops at **64 MiB** with a `Truncated` record; `status.json`
  keeps updating. Past it, only what a viewer needs at the end is appended:
  `End`, `InflightWritten`, `Finished`, the failure report (`Output`), a
  `Label` change, and every `Approval` (a few short records per gated target,
  carrying the notices' sources and the standing decision). An `Output`
  record keeps at most the first 1 MiB of its text, then a line saying how
  many bytes were left out, so the report a process prints (at most twice)
  overshoots the cap by a bounded amount. `Log` records outlive the cap too,
  up to **256 MiB** of them past it; the first one over that ceiling ends
  them, and no later line is written even if it would fit.
- The `LogSink` numbers every line it takes, a log line at the terminal's
  filter or a diagnostic, and records it as `Log {seq}`. Numbering, sending
  the record and handing the line to the printer are one critical section of
  the sink's lock, so the printer and `events.ndjson` see the same numbers in
  the same order, none reused or skipped.
- `SessionTap::flush` waits (bounded) until every record sent before it is on
  disk, and fails at once on a stopped or finished recorder rather than
  waiting for it.
- While a full screen is up the printer keeps only line numbers. Closing it
  replays from disk (`LogSink::replay`): take the latest number, flush through
  it, then read `Log` records from the offset noted when the screen opened
  and print exactly those numbered after the last line printed and up to that
  latest, once each. Lines missing from disk (past the ceiling, dropped by a
  stopped recorder) are counted, and one `WARN` says how many were skipped.
  This holds under `HEPH_NO_SESSION=1`, whose private session is what the
  replay reads.

What a run loses: a process wedged before its first flush loses at most 250ms
of events; a second Ctrl-C, `SIGTERM` or `SIGHUP` (the first is a cancel), or a `SIGKILL`, loses what came
after the last flush and writes no `End` (`lost`).

### The run's own lock-wait notice

A run waiting on a lock names the holder in its own progress output, on both
backends: `held by session <id> (pid N)` (the TUI row says `locked by …`) when a
live session other than its own is recorded for the pid, and `held by pid N`
otherwise. The events carry only the pid, so the engine stays unaware of
sessions: the pid is resolved with the same rule as `list`/`show` (a live
session, not this one, whose `meta.json` names the pid). The backend's event
receiver does it, once per distinct pid, on a detached thread, before it folds
the event that first carries the pid; that event waits for the scan, later
events queue behind it, and the build itself never waits. The wait is at most
200ms: past it (a hung `~/.heph` on NFS) the event is folded with the pid, the
pid is not scanned again, and an answer that comes later still names it from
then on. The thread is detached rather than on the blocking pool because a
runtime's shutdown waits for its blocking tasks: a hung scan never holds up the
exit. The scan reads each
session's `meta.json` and probes the matching one's lock, never `status.json`.
The view only reads the cached answer, so neither the fold nor a render does
IO. The directory comes from `HOME` alone, so a run
with `HEPH_NO_SESSION` still names other sessions; with no `HOME`, or any read
error, the notice is the pid.

## Attach

`heph session attach` draws the run's own `TuiProgressView`: the same type,
render functions and layout, fed the recorded events. The view has one seam,
`Role { Live, Attached }` in `crates/tui/src/tui/progress.rs`, and these are
the only things that differ between the two:

| | Live (the run) | Attached (a viewer) |
| --- | --- | --- |
| Screen | the line; Tab opens the dashboard, Esc closes it (`-D`: open from the start) | the dashboard, whenever the header has one (`dashboard_up`); no line, Esc does not close it, no `-D` |
| Approval queue | the engine's; `y`/`n`/Enter answer it | none: the keys are inert |
| Approval banner | shared `approval_banner`, with the keys and the `enter view` preview | the same banner from the recorded `Approval`, with no keys and no preview |
| Approval bell | each request that joins the queue rings the terminal twice, the first ring with a desktop notification naming it (`take_approval_bell`; dialects in `backend/notify.rs`) | never, live or replaying a session that is over: the run's terminal rang |
| `q` while running | nothing (Ctrl-C cancels the run) | detaches (Ctrl-C detaches too) |
| `q` after the end | the run has exited already | quits, with the session's exit code (Ctrl-C too) |
| Help row | the keys | the keys, then ` · session <id> · q detach`; after the end, the ended notice leads it |
| Bottom label | the header model's | the latest recorded `Label`, else `meta.json`'s |
| Summary clock (`set_finished`) | the run's teardown | the recorded `Finished`, else `End` |

Anything else that differs is a bug: `session/view_tests.rs` records a run's
view, replays the recording into an attached one, and compares the two frames
row for row with the prompt shown and after it clears.

`tui::session::SessionFeed::route` is where a record becomes what the viewer
does with it: an event is folded into the view, `Label`/`Approval`/`Finished`
update what the view reads, and `Log`/`Output` are printed above the
viewport. What was recorded after `Finished` (the failure report) is printed
after the viewer's own teardown, below its final summary, where the run
printed it.

Replayed text keeps the run's colours: a well-formed SGR sequence (`ESC[`,
digits, `;` and `:`, then `m`) is kept when the viewer's stderr takes colour
and dropped when it does not (`NO_COLOR`, not a terminal). Everything else is
escaped to visible text (`\u{1b}[2J`): cursor moves, clears, OSC titles, any
other CSI including private modes like `ESC[?1049h` and an intermediate byte
like `ESC[31 m`, C1 controls, DEL and NUL, the bidi embedding, override and
isolate controls and the implicit direction marks (`U+202A`–`U+202E`,
`U+2066`–`U+2069`, `U+200E`, `U+200F`, `U+061C`, which reorder how a line
displays), and a truncated or malformed sequence. A parameter list over
128 bytes is malformed too: no real SGR comes near it (a truecolour
foreground and background with attributes is under 60 bytes), so its `ESC`
is escaped and the rest prints as text. The scan for the `m` stops at 129
bytes, so the check stays linear whatever the input. This reverses spec amendment A11 (drop every
SGR on output) for `attach`'s replayed `Log` and `Output` text only; `list`,
`show` and `inflight` still drop SGR (`escape_replayed` vs `escape_text` in
`src/commands/session/mod.rs`).

Lock holders are named as the run named them (above): the viewer scans the
same sessions directory (`SessionSource::holder_names`), excluding the
attached session itself. The residual: the viewer resolves a pid when it
folds that wait, possibly long after the run did, so a holder that has
exited by then is shown as `pid N` where the run showed its session.

### After the end

An interactive `attach` does not exit when the session ends. It holds the
final state on every screen, through the same hold a run uses for a build
that ended on a full screen (`hold_after_finish` in
`crates/tui/src/tui/backend/interactive.rs`, true for an attached view once
its feed has ended), and
says the session is over, how, and how long ago (the age counts on while the
view holds):

- `✓ session <id> succeeded · ended 5s ago`
- `✗ session <id> failed · 3 failed · exit 1 · ended 5s ago`
- `✗ session <id> cancelled · exit 130 · ended 5s ago`
- `✗ session <id> ended without an exit code (killed by a signal, or it panicked) · ended 5s ago`
- `✗ session <id> lost: its process died without recording its end · last event 5s ago`

A viewer is on the dashboard throughout. Only a session whose header has
no dashboard (`gc`) shows the line, where the notice is a row of its own
above it, ending ` · q to quit`. On the dashboard the notice leads the hint
row, before `q quit`; on a target's screen it
leads the hints. `q` or Ctrl-C
quits (Esc only navigates back, from a target's screen to the list), and `attach` then exits
with the code it always had: the session's end mirrored as 0, 1 or 130, or 1
for a lost one. A
session that was over when attached shows the same notice at once.

A `q` or Ctrl-C already queued when the end arrives was a request to leave,
so the viewer leaves at once rather than wait for another press
(`AttachApp::ended` in `src/commands/session/attach.rs`). The line form
(no terminal, or `--no-tui`) still exits at the end: nobody is there to
press a key.

On a terminal, `attach` always draws the TUI, even for a session the run
recorded with the line backend (`meta.json` `interactive: false`): the viewer's
terminal decides, not the run's. Without a terminal it follows in line form,
which for a line-backend session is its recorded log lines alone.

## The editor

The BUILD-file LSP (`heph tool build-lsp`) is a reader too: it shows this
workspace's live sessions as editor progress and answers `heph/sessions`
with `heph session list --json`'s rows (`docs/LSP.md`, "Sessions"). It
reads through `SessionsForLsp` (`src/commands/session/lsp.rs`), over the
same `FileSource` as `heph session`, and holds itself to more than a
viewer's rules:

- **Stats first.** Each poll (1 s while a session of the workspace is live,
  5 s otherwise; while the editor is unfocused, 5 s as long as a session is
  shown, then none) lists `~/.heph/sessions` and stats each session's
  `meta.json` and `status.json`. A session is read only when it is new, was
  live, or its files changed since a read found it ended, so finished
  sessions cost a stat each.
- **Reads through `SessionSource`.** `snapshot` for a session's progress,
  `list` (by the list command's own row builder) for `heph/sessions`. Never
  `events.ndjson`: progress comes from `status.json` alone, and a live
  session with none yet shows as starting.
- **Never writes (I10).** Not even `inflight.request`, which is a viewer's
  one allowed write (I3): the in-flight report has no editor form.
  `lsp_sessions_never_write` (`src/commands/session/tests.rs`) reads a
  session through its lifecycle with the tree read-only and compares it
  before and after.
- **Live** means the lock is held, no `end` is recorded and `status.json`
  reads when there is one: a torn snapshot or a crashed owner ends the
  session's progress rather than leaving it shown.
- **Private sessions** (`~/.heph/private-sessions/`) are never read.

## Retention

Cleanup runs only at session start, on the new session's recorder thread;
`list` and every other viewer stay read-only. It decides on lock state and
modification times only, **never** on `meta.json`. An ended session (lock
free) is kept while it was last written under **10 minutes** ago and is among
the **20** most recent ended sessions; then the oldest ended ones go until
the ended sessions total at most **256 MiB**. A live session is never removed
or counted. A directory with no `lock` yet, younger than 10 minutes, is a
session being created and is left alone. Removal takes the session's lock
exclusively, so two cleanups racing never both remove one session: the
second finds the lock taken and moves on. A removal renames the directory to
a tomb (`.removing-<id>-<pid>`) and then deletes it; a tomb older than 10
minutes, left by a removal that failed or died, is deleted outright with no
lock. Two cleanups can race on that one, both deleting the same tomb, which is
harmless: one finishes, the other sees it gone.

Every start also cleans `~/.heph/private-sessions/` with nothing kept: an
ended private session (lock free, so a killed run's) goes whatever its age,
a live one is never touched, and one still being created is left alone as
above.

## Run logs

A run's live log is not in the session directory. It lives in the workspace's
home, beside the cache and the failure slots: `<home>/runs/<id>/<n>.log`, one
directory per engine (a random id, not the session id) and one file per run
(`crates/engine/src/engine/run_log.rs`).

- **Created lazily.** A run's first output byte creates its file, and the
  first file the directory. A run that prints nothing, and a warm all-hit
  build, never touch `runs/`.
- **Its own lock.** The directory is built as `runs/.new-<id>-<pid>/` with its
  `lock` file already `flock`ed, then renamed into place, and the engine holds
  that lock for its whole life. Liveness is that lock, never the session's:
  with `HEPH_NO_SESSION=1` the session is private and nobody looks it up,
  and a live build's logs must still not be deleted.
- **Lifetime.** A run's file goes once the cache entry or failure slot that
  replaces it is in place. A `cache = false` success keeps its file until the
  engine exits. At a normal exit the engine removes its own directory, lock
  still held.
- **Cleanup.** `heph tool gc`, `heph tool clean` (whatever the selection) and the
  start of every engine sweep `runs/`, the last off the build's path. A
  directory whose `lock` is free or missing (a killed heph's, its
  `cache = false` leftovers with it) is locked, renamed to a tomb
  (`.tomb-<id>-<pid>`) and deleted; one whose lock is held is never touched. A
  `.new-` or tomb directory older than 10 minutes is a crashed set-up or
  removal and is deleted outright. `GcStats.run_log_dirs_removed` and
  `CleanStats.run_log_dirs_removed` count what went.

## The daemon

A future daemon that holds the graph and runs builds replaces the transport,
not the commands, the snapshot format or the viewer. Under it one process has
many sessions (a session is a request, and a pid can no longer name it), lock
waits become joined memoized work, and the CLI talks to the daemon over a
socket — while each CLI client still receives its event stream and keeps
writing these files. That is why the id is opaque and carries no pid, why
the commands read through a `SessionSource` trait (`list`, `snapshot`,
`subscribe`, `inflight`; the files are its first implementation), why one
versioned `SessionSnapshot` serves `status.json`, `--json` and later the
daemon's reply, and why `inflight` is defined per session rather than as a
signal to a pid. Nothing here assumes one session per process beyond the
file source itself.
