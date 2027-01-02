# Sessions

Every heph process that runs a command under the TUI records what it does to a session
directory. Such a command is anything that goes through `tui::run_app` (`run`,
`query`, `gc`, …). Another terminal can list the sessions, print a snapshot of one, or
attach the same TUI to it. You do not have to decide anything before the run starts.

```
heph session list [--all] [--json]
heph session show <id> [--json]
heph session attach <id>
heph session inflight <id> [--json]
heph session approvals <id> [<addr>] [--json]
```

The line backend announces the session on stderr when it starts, never on
stdout:

```
heph: session d1v9q02kf5 (heph session attach d1v9q02kf5)
```

An `<id>` is the full id, the pid of a **live** session, or a unique prefix
or suffix of an id. An ambiguous one lists the candidates.

Give the suffix (the last 4–5 characters, `heph session attach 02kf5`) or the pid. An id
is 42 bits of start time followed by 8 random bits, so its first characters are
the time. Two runs started within about 2 minutes share a 5-character prefix.

## Commands and exit codes

| Command | Does | Exit |
| --- | --- | --- |
| `list` | Prints one row per session of this workspace, live ones first. `--all` prints every workspace's. Outside a workspace it prints every workspace's too, with a note on stderr. Columns: ID, WORKTREE, COMMAND, STATE, EXIT, PROGRESS, NOW. Reads `meta.json` and `status.json` only. | 0 |
| `show <id>` | Prints the TUI's frame once as text, then a "Stuck on" block and one `Next:` line. The block lists lock waits, admission waits, waits for a remote cache's credential, waits for the download of a plugin's asset, and targets running over 30s. A lock wait names the session that holds the lock, followed to the root of the chain, or the pid if there is no such session. | 0 |
| `attach <id>` | Opens the interactive TUI on the session and follows it live, on the dashboard. There is no line view and no `-D` (a `gc` session has no dashboard and shows the line). `q` or Ctrl-C detaches and never cancels the session. Once the session has ended, or if it was over when attached, the view stays up until `q` or Ctrl-C, with a notice that says how it ended. Without a terminal it follows in line form and exits at the end. | the session's end: 0, 1 or 130, on quit after the end; 0 on detach |
| `approvals <id> [<addr>]` | Prints one line per approval request and how it ended, also once the session is over. With an address, prints what that target's notices said. Fails for an address that did not ask, and for a session that an older heph recorded. | 0 |
| `inflight <id>` | Prints the session's in-flight report (what the `SIGQUIT` dump carries). It asks for the report through the session directory and waits 5s. | 0 |

Every error of `heph session` itself exits **1**, like every heph command's
(a cancel exits 130). Each error prints its reason on stderr:

- no such session;
- an ambiguous id;
- a directory format newer than this heph;
- a lost session for `attach`;
- a session whose `End` carries no exit code;
- an `inflight` that is not answered, or that asks an ended session.

`attach` reports how the session ended with heph's own codes: **0**, **1** for
a failure, **130** for a cancel.

- A session that recorded any other code gives 1, and `attach`
  names the recorded code on stderr: `heph: session <id> exited N; exiting 1`.
  An older heph recorded such codes: it used 125, and passed an entrypoint's code
  through. The code can also be a value that is not an exit status.
- A session whose `End` carries no code (killed by a signal, or it panicked)
  is reported as an error with that reason.

An agent tells "the run failed" from "the wait failed" by stderr: an error message, or
nothing when `attach` exits with the session's own code. It can also read `heph session
show <id> --json`.

The viewer computes STATE; it is never stored:

- `running`.
- `waiting`: every open target is in a lock, admission, cache-credential or download
  wait.
- `quiet`: no event for longer than the stall notice, or 60s when the stall notice is
  off. This does not mean that something is wrong, because a long compile is quiet too.
  `show` says "no events for 1m05s; N targets still running".
- `ok` or `failed`, once `End` is written.
- `lost`: the lock is free and there is no `End` (killed, or crashed).

`HEPH_NO_SESSION=1` makes the session private: no start line, and nothing
another terminal can see.

- The run still records it, into `~/.heph/private-sessions/<id>/` instead of
  `sessions/`. When a full screen closes, heph replays its log lines from
  there (see [Recording](#recording)).
- `list` never reads that directory, so `show` and `attach` cannot name it.
- The run removes it when it finishes. Every session start, public or private,
  removes the private sessions that a killed run left (see [Retention](#retention)).
- The front end reads the variable once, together with `HOME`. With no `HOME` it
  records nothing.

Older versions of heph, without run logs, wrote nothing under `~/.heph` with
`HEPH_NO_SESSION=1`. This version writes there while the run lasts. If you
set the variable to keep `HOME` untouched (a read-only home, a
sandbox that captures it), use `--raw`, which records nothing.
Or point `HOME` somewhere writable.

With no `HOME` or an unwritable `~/.heph`, a public run records
nothing and says so once with a `warn!`.

`heph run --raw` sets up no session at all: no directory, no recorder, no
start line, and no warning. So its stderr carries only the tool's bytes and
heph's failures. (`--raw` also lowers heph's log to `warn`; there is
no separate quiet flag.) It still names another session in a lock-wait
notice, because that only reads.

### heph inside a target

A target can run heph itself, for example a test of a BUILD file, or a tool that wraps
`heph query`. That nested heph records a session like any other. Where the session is
written depends on what the target passes through:

- **No `HOME` in the target's environment.** This is the default, because a target sees
  only what it declares. The nested heph records nothing and says so once with a
  `warn!`.
- **The real `HOME`**: with `pass_env = ["HOME"]` (or `["*"]`, or `runtime_pass_env`),
  and in an `entrypoint = True` target, which runs with the whole environment. The
  nested heph writes to the real `~/.heph/sessions`, beside the outer run's.
  `heph session list` shows it as one more session, and retention removes it
  like any other.
- **`HOME` inside the target's sandbox**, for example a test that gives heph a
  temporary home. The nested heph writes `.heph/sessions/<id>/` there, inside
  the sandbox. A directory or glob output that covers it captures the session
  directory into the target's outputs, with a new id and new timestamps
  on every run. Set `HEPH_NO_SESSION=1`, or use `--raw`.

In every case the outer run is unaffected. Nothing about its session reaches the
target, so the nested run is a separate session, never a child of the
outer one.

A target that runs heph should set `HEPH_NO_SESSION=1` in its `env`. If it only wants
the tool's bytes, it can use `heph run --raw`, which records nothing and prints no start
line.

## Layout

A session is the directory `~/.heph/sessions/<id>/`, with mode 0700 and files of mode
0600. `~/.heph` is the per-user directory that also holds the plugin cache
(`hcore::userdir`). `heph tool clean` and `gc` work on the cache by target and never
touch `sessions/`. That holds even for a workspace rooted at `$HOME`, whose home is
`~/.heph`.

| File | Written | Holds |
| --- | --- | --- |
| `meta.json` | once at start, temp + rename | `format`, id, `owner_pid`, start time, heph version, argv, cwd (`HEPH_CWD` when set), workspace root and home, label, interactive, `capabilities` |
| `lock` | `flock` taken at start, held until exit | nothing: held means alive |
| `events.ndjson` | appended, flushed every 250ms and at exit | one record per line |
| `status.json` | temp + rename, at most once a second, only when changed | a `SessionSnapshot`, each list capped at its first 100 entries |
| `notice-<seq>-<index>.txt` | once per notice, temp + rename | the text of an approval notice (see [Approvals](#approvals)) |
| `has-approvals` | at the first approval request | nothing: cleanup keeps the session for longer (see [Retention](#retention)) |
| `inflight.request` | by a viewer, temp + rename | nothing; the owner consumes it |
| `inflight.txt` | by the owner, temp + rename | the last in-flight report |

`status.json` keeps at most the first 100 entries of each list (`running`,
`waiting`, `failed`, `lock_waits`, `admission_waits`, `credential_waits`,
`download_waits`). `totals.<list> = {total, truncated}` gives each list's full
length, except for `download_waits`. Without the cap, a 50k-target build in which many
targets fail would rewrite megabytes every second, and `list` reads the file for every
session.

The counts (`counts`) are over the full lists. They include
`running_unblocked`, from which the viewer derives `waiting`. When a `status.json` has no
`running_unblocked`, because a writer older than the field wrote it, the viewer compares
the `running` and `waiting` lists instead.

`list` reads only `meta.json` and `status.json`, so it stays cheap. `show` (text and
`--json`) and `attach` fold `events.ndjson` and have every entry. Past the
event log's cap of 64 MiB, a fold has less than the whole run. Then `show --json` prints
`status.json` instead, capped, and its `totals` say so.

The id is 10 Crockford base32 characters: 42 bits of start time in ms, then 8
random bits, so ids sort by start. `create_dir` (not `create_dir_all`) makes the id
unique: on `EEXIST`, heph generates a new one.

## Records

One line of `events.ndjson` is

```json
{"at_unix_ms": 1794666004822, "kind": {"type": "ExecuteStart", "addr": "//p:t", …}}
{"at_unix_ms": 1794666004822, "session": {"type": "End", "exit_code": 1, "panicked": false}}
```

Both keys, `kind` and `session`, are optional. A reader skips a line with neither.

`kind` is a `BuildEventKind` byte for byte as on the plugin wire
(`crates/core/src/events.rs`), with the same rules for version differences: an unknown
variant decodes as `Unknown`.

`session` is a `SessionRecordKind`:

- `Log {level, msg, seq}`: every line the terminal shows. The terminal's own filter
  applies, so `debug!` lines are there too under `-v`. A diagnostic has an empty
  `level`. The text is lossy UTF-8, stored verbatim, and the viewer escapes it on
  output. `seq` numbers the sink's lines from 1.
- `End {exit_code, panicked}`.
- `Truncated`.
- `InflightWritten`.
- `Unknown`, for anything newer.

The recorder also records what the run's terminal showed besides events and log lines,
so that `attach` can draw it (see [Attach](#attach)):

- `Label {label}`: the TUI's bottom label changed (`meta.json` holds the first).
- `Approval {prompt, standing}`: the approval banner changed.
  - `prompt` is `{queue: [{seq, addr, queued_at_unix_ms, notices: [{name, sources: [{addr,
    origin}]}]}]}`. The queue holds every pending request, oldest first, and the banner
    names the first one. `prompt` is absent when nothing is pending.
  - `origin` says where one artifact's bytes are kept, tagged by `kind`:
    - `cache {addr, revision, hashout}`: an entry of the local cache under the run's
      home.
    - `file {path, out_path, x, hashout}`: a source file read in place, with `path`
      relative to the workspace root.
    - `view {source, paths}`: a `relocate` of another origin, as
      `(source path, path)` pairs.
  - The record never has the notice's text. That is in a file of the session (see
    [Approvals](#approvals)). When there is no such file, the running process and every
    viewer read the text from the store by `sources`, through the same reader (the
    engine's `read_notice_from_store`). The reader is read-only: no build, no fetch, no
    write. It is rooted at the session's home and at `meta.workspace_root`.
  - The revision of a `cache = False` input would otherwise live only in the run's
    memory. So heph writes the input into the durable local cache before the gate asks,
    under its own `{hashin}_{nanos}` key, which no lookup hits.
  - The reader stops at 4 MiB (`NOTICE_READ_CAP`). Past it the
    text ends with `… notice truncated: N of M bytes shown; full text: heph
    inspect outputs <addr>`.
  - A notice that the session did not save reads as "notice unavailable" when a source is
    not where it was recorded: gc removed the revision, or a source file changed or is
    gone. It reads the same when the record has no `sources`. Sources of a shape that this
    heph does not know read as none, and the rest of the record is kept.
  - `standing` is `approve` or `reject` once Y or N set a standing decision for the
    build, and absent otherwise.
- `Finished`: the TUI was torn down. `at_unix_ms` is the instant against which its final
  summary was measured.
- `Output {text}`: text the process wrote straight to its terminal, which is the
  failure report printed after the teardown. It holds the first 1 MiB, with a marker
  line when it was cut.

### Approvals

Every approval request is recorded, also one that no prompt showed: under a standing Y
or N, with `--auto-approve`, or without a terminal.

- `ApprovalRequested {seq, addr, notices}`: a target asked. `seq` numbers the requests of
  the session from 1. `notices` has the shape it has in `Approval`.
- `ApprovalDecided {seq, verdict, by, read}`: the request is over.
  - `verdict` is `approved`, `rejected`, or `cancelled` when the target was cancelled while
    it waited.
  - `by` is `key` (y or n), `standing` (Y or N), `auto_approve` (`--auto-approve`) or
    `no_prompt` (no terminal to ask in). It is absent for a cancelled request.
  - `read` names the notices that were on screen before the decision.
  - A request without this record is pending while the session is live. After the end, it
    was never decided.
- `ApprovalNoticeNotSaved {seq, index, reason}`: the session has no text for a notice.
  `reason` is `session_limit`, `read_failed`, `write_failed`, or `timed_out` when heph gave
  up after 2 seconds.

If the recorder stops while the run goes on, for example on a full disk, the requests after
that are missing from the session. The run's terminal says that the recording stopped.

The text of notice `index` of request `seq` is the file `notice-<seq>-<index>.txt` in the
session's directory.

- **A notice can hold a secret**, for example a Terraform plan. Its text stays on disk until
  cleanup removes the session (see [Retention](#retention)). Only the user can read it.
- heph reads the text while the prompt waits, with the same reader and the same 4 MiB limit.
  A decided target starts after its notices are saved, because it can change the file that a
  notice comes from. That wait ends after 2 seconds, so a slow disk does not hold the build.
  A text that is not saved by then never is.
- A thread of its own saves the notices. heph can exit while that thread hangs on a disk.
- One session saves at most **64 MiB** of notices. A text past that is not saved.
- A failure to save a text never fails the build or the request.
- The files are written whole, by rename, and are not in a subdirectory: cleanup counts only
  the files directly in a session's directory.

A viewer shows the saved text. Without one it reads the store by the recorded sources, and
then says that the notice is unavailable, and why.

`meta.json`'s `capabilities` lists `approvals` when the session records them. `heph session
approvals` refuses a session that does not list it, because an older heph wrote it, and no
record would then read as "nothing asked".

`heph session approvals <id> --json` is an array of requests, in the order they were made:
`{seq, addr, decision, by, requested_unix_ms, decided_unix_ms, notices}`.

- `decision` is one of:
  - `approved`, `rejected` or `cancelled`: the `verdict`;
  - `pending`: not decided yet, and the session still runs;
  - `undecided`: the session is over and nothing decided the request;
  - `unknown`: a verdict from a newer heph.
- `by` is `key`, `standing`, `auto_approve`, `no_prompt`, or `unknown` for a decider from a
  newer heph. It is `null` when nothing decided the request.
- Each notice is `{name, read, path, text, unavailable}`. `path` is the saved file.
- `text` is filled only when the command names an address, because one text can be 4 MiB.
- `unavailable` then says why a `text` is `null`. It is the recorded `reason`, `unknown` for
  a reason from a newer heph, or `not_recorded` when the session has no reason.
- A later heph can add a value to each of these. Treat one you do not know as `unknown`.

The command lists every request. The TUI's Approvals tab has one row per target: its pending
request, else its newest one.

### Run logs in the log

`RunLog {addr, hashin, file}` says where a running target's live log is.
`file` is relative to `meta.json`'s home (`runs/<id>/<n>.log`). The recorder writes the
record when the run's first byte creates the file, and also past the cap. A session with
no `RunLog` for an addr, for example from a heph older than the record, has no live log
of it.

A reader (`tui::session::find_run_log`) trusts a `RunLog` only when all of these hold:

- the session's `meta.json` names the reader's own home;
- the session's lock is held;
- no `ExecuteEnd` for the addr follows the record.

If the file of such a record is gone, the run ended. `file` must be
`runs/<dir>/<name>`, reached through no symlink, or it reads as absent.

These records need no newer format: a heph older than a record decodes
it as `Unknown` and skips it. A reader skips and counts a complete line that does not
decode, and never stops on one. It waits for a trailing partial line to complete. `Log`
and `End` never become `BuildEventKind` variants, because a plugin hook must not
receive them.

## Versioning

Three things have separate versions, and each version is bumped only on an
incompatible change:

- **`meta.json` `format`** versions the directory contract: file names, the
  lock, the id scheme, cleanup.
  - `show`/`attach`/`inflight` refuse a newer format, and the error names both versions.
  - `list` shows a placeholder row ("format N, needs newer heph") and exits 0.
  - When `show` runs in a heph older than `meta.heph_version`, it warns that the session
    may be shown incomplete. `list`, `attach` and `inflight` do not warn.
- **`SessionSnapshot.version`** versions `status.json` on disk, and nothing
  else. `show --json` leaves it out, because the stability rules of the CLI cover
  that output (see [`--json`](#--json)).
  - Version 1 includes the list cap and `totals`.
  - A change like that cap bumps the version, because it changes what the existing lists
    mean: the first 100 entries, not all of them. A reader that ignored `totals` would
    take a cut list for a whole one.
  - Only new fields come without a bump.
- **`events.ndjson`** changes only by additions: new record kinds and fields,
  never a changed meaning.

New fields are `#[serde(default)]`, and a reader ignores unknown ones. Two things
never change, in **every** format: the `lock` file name and its `flock`
meaning. So cleanup, which never parses `meta.json`, works on a
session of a format it cannot read. A held lock with an unreadable `meta.json`
is a live session of unknown format.

### `--json`

`list`, `show` and `inflight` take `--json`, `--fields` and `--jq`, with the
rules every heph command follows (`docs/JSON_OUTPUT.md`): `--fields help`
lists each command's fields.

`list --json` is an array, one element per session, `[{id, owner_pid, argv,
workspace_root, cwd, state, started_unix_ms, last_event_unix_ms, exit_code,
panicked, progress, now, blocked_on, format}]`. It is sorted by id, times are
absolute unix ms, and it is `[]` when there is no session:

- `progress` is PROGRESS as numbers, `{done, total, total_complete,
  running_ops, failed}`. It is `null` before the session wrote its first
  `status.json`:
  - `total` is the matched targets. It is `null` before the matcher reported, and
    provisional until `total_complete`.
  - `done` is `counts.matched_done` (matched targets that finished) once
    `total` is known. Before that it is `counts.finished` (every finished target, matched
    or not).
  - `running_ops` is the targets with an operation open (executing, reading
    or writing a cache), counted in full. It is not `counts.in_flight`, which
    also counts a target between its result's start and end with no operation
    open. Such a target waits, for example, on a lock, on a cache's credential, on a
    download or on its deps.
- `now` is NOW for a live session, and `null` once it ended. It is the lock or pool the
  session waits on, or the cache credential or download while every running target
  waits, else its oldest running target. It is text for people and its wording may
  change: an agent reads `blocked_on` and `progress` instead.
- `panicked` is true when the session ended in a panic, whatever its
  `exit_code`.
- `blocked_on` comes from `status.json`, so it has at most the first 100 of each kind.
  Its entries are:
  - `{kind: "lock", addr, holder_pid, holder_session}`;
  - `{kind: "admission", addr, pool}`;
  - `{kind: "credential", addr, credential}`: a target waiting for a remote cache's
    credential;
  - `{kind: "download", addr, plugin, asset}`: a target waiting for a plugin's asset.
- `format` appears only on the row of a session in a newer directory format,
  of which this heph reads nothing more. That row has `owner_pid: null`, empty
  `argv`, `null` progress and `state: "unknown"`. `owner_pid` is never `null`
  otherwise.

`show --json` is one object. It has the viewer's `id`, `state`, `blocked_on`,
`chain_root` and `next`, then the snapshot field by field: `approval_standing`,
`first_event_unix_ms`, `last_event_unix_ms`, `counts`, `running`,
`waiting`, `failed`, `lock_waits`, `admission_waits`, `credential_waits`
(`[{addr, credential, since_unix_ms}]`), `totals`, `truncated`, `end`.

- `approval_standing` is present only while a standing approval decision acts on
  the build.
- The snapshot's own `version` is not printed: it versions `status.json` on disk, not
  this output.
- The snapshot is folded from the event log, with every list in full, unless the log
  reached its cap of 64 MiB. Then it is `status.json`, with each list capped at 100
  entries, and `totals` says which were cut.
- `blocked_on` has the shape of `list --json`'s, but it comes from that same snapshot. So
  it is in full, where the one of `list` comes from `status.json` and has at most 100
  entries of each kind.
- `chain_root` is the id of the session at the root of the first lock chain, or `null`
  when no chain leads to a session.
- `next` is `{kind, command, argv, cwd, reason}`. `kind` is one of `attach`,
  `show_holder`, `inflight`, `inspect_failure`, `rerun`, `list`, `none`, and may gain
  values.

The fields of `next`:

- `command` is display text for a person. Each word is shell-quoted where it
  needs it, so it pastes back into a shell, and then escaped for the terminal. A
  `rerun` names its program by file name. Don't parse it.
- `argv` is what an agent runs: the exact words, unquoted and unescaped. For
  `rerun` it is the recorded `argv`, with the program as recorded. For the others it is
  `heph` and its arguments.
- `cwd` is the directory to run `argv` in. It is the recorded `cwd` for `rerun`,
  `inspect_failure` and `list`, which depend on it. It is `null` for the commands
  that take a session id and run from anywhere, or when no `cwd` was recorded.
- `command`, `argv` and `cwd` are `null` for `none`.
- A failed session's `inspect_failure` names the first **culprit** the
  session recorded. A culprit is a target that failed on its own, or the target through
  which a broken source file was reached (its `inspect failure` answers with the
  file's record).
  - It never names a target skipped because a dependency failed, even one that ended
    first. That target keeps no record, and `heph inspect failure` would print `null` for
    it.
  - A failed session with no culprit recorded gets `rerun`.

The text `Next:` line prints `command` alone, with its reason on the line below.

`inflight --json` is `{id, report}`.

A shipped field is never renamed or removed and never changes type; a change
that would do so is a new field (`docs/JSON_OUTPUT.md`, "Stability"). No output
carries a version to bump.

The viewer computes `state`, and `state` may gain values. A consumer treats a value it
does not know as unknown, not as an error. `state` also depends on the viewer's
`--stall-notice` (the `quiet` threshold), so two viewers can disagree on it. To learn
whether a session has gone silent, read `last_event_unix_ms`, which does not depend on
the viewer.

## Invariants

| # | Rule |
| --- | --- |
| I1 | Watching never changes the build. The recorder reaches no hash and no target's argv, env or files. A recording failure never fails, blocks or slows a build task. The session id and directory are **never exported to the environment**: a session runner or `pass_env = ["*"]` would carry them into targets. |
| I2 | A session is alive exactly while its lock is held. The fd is `O_CLOEXEC`, so a child that outlives heph cannot keep it alive. |
| I3 | Only the owning process writes a session directory, and only it cleans. A viewer's **only** write is `inflight.request`. |
| I4 | `events.ndjson` is append-only, one complete record per line. A reader ignores a trailing partial line until it is complete. |
| I5 | A record's `kind` is a `BuildEvent` exactly as on the plugin wire. `meta.json` carries its format, and a viewer refuses a newer one by name. |
| I6 | A session holds nothing the terminal would not have shown (argv, log lines, the ends of failing logs), except the text of every approval notice, which it holds also when nobody opened it. Only the user can read it. |
| I7 | A viewer **never signals** a process. `inflight` writes `inflight.request`. The owner's diag sweeper (one `stat` per 200ms tick) writes `inflight.txt`, removes the request and records `InflightWritten`, which the viewer waits for. `meta.json`'s `capabilities` must list `inflight`. |

### Recording

The process's session is a `SessionSlot` that `main` owns. There is no
process-wide instance. `main` configures it and hands it to whatever records
into it:

- every command, as its own argument beside the sink;
- `bootstrap::new_engine` (the workspace for `meta.json`);
- the `LogSink`, which keeps a reference only to copy its lines into the open session;
- the diag sweeper;
- the error renderer.

`tui::run_app` takes the session as an explicit argument (a debug build asserts it is the
sink's slot) and opens it lazily. A viewer's `App::records_session()` is false. `main`
finishes the session with the exit code just before it returns its `ExitCode`. That is
before anything slow at exit (telemetry, the profiler).

Both backends read a receiver that moves each event to the recorder right
after the view folds it. So what is recorded is what was shown, also while the TUI is
paused. The recorder is its own OS thread behind an unbounded channel:

- It writes `End`, flushes, writes `status.json`, **then** releases the lock,
  so "lock free and no `End`" means exactly "crashed". A panic that unwinds
  through `run_app` writes `End {panicked: true}`. The join at exit is bounded
  (3s).
- On a write failure it marks itself stopped, then writes its one `warn!`, and drops its
  receiver. The order matters, because the log tap would otherwise send the `warn!` back
  to it. It stops the same way past 500k pending events. A stopped recorder keeps its
  lock until the process exits, so the session still reads as live while the process is.
- `events.ndjson` stops at **64 MiB** with a `Truncated` record; `status.json`
  keeps updating. Past the cap, the recorder appends only what a viewer still needs:
  - `End`, `InflightWritten`, `Finished`, a `Label` change and `RunLog`.
  - The failure report (`Output`). An `Output` record keeps at most the first 1 MiB of
    its text, then a line that says how many bytes were left out. A process prints the
    report at most twice, so it exceeds the cap by a bounded amount.
  - Every `Approval`, `ApprovalRequested`, `ApprovalNoticeNotSaved` and `ApprovalDecided`:
    a few short records per gated target.
  - Up to **256 MiB** of `Log` records. The first one over that limit ends
    them, and no later line is written even if it would fit.
- The `LogSink` numbers every line it takes, a log line at the terminal's
  filter or a diagnostic, and records it as `Log {seq}`. It numbers the line, sends
  the record and hands the line to the printer in one critical section of
  its lock. So the printer and `events.ndjson` see the same numbers in
  the same order, with none reused or skipped.
- `SessionTap::flush` waits (bounded) until every record sent before it is on
  disk. On a stopped or finished recorder it fails at once and does not wait.
- While a full screen is up, the printer keeps only line numbers. When the screen closes,
  `LogSink::replay` replays the lines from disk:
  1. It takes the latest number and flushes through it.
  2. It reads `Log` records from the offset noted when the screen opened.
  3. It prints exactly those numbered after the last line printed and up to that
     latest number, once each.

  Lines missing from disk (past the limit, or dropped by a stopped recorder) are counted,
  and one `WARN` says how many were skipped. This also holds under `HEPH_NO_SESSION=1`:
  the replay then reads the private session.

What a run loses:

- A process that hangs before its first flush loses at most 250ms of events.
- A second Ctrl-C, `SIGTERM` or `SIGHUP` (the first is a cancel), or a `SIGKILL`, loses
  what came after the last flush and writes no `End` (`lost`).

### The run's own lock-wait notice

A run that waits on a lock names the holder in its own progress output, on both
backends:

- `held by session <id> (pid N)` (the TUI row says `locked by …`) when a
  live session other than its own is recorded for the pid;
- `held by pid N` otherwise.

The events carry only the pid, so the engine knows nothing of sessions. The pid is
resolved with the same rule as in `list`/`show`: a live session, not this one, whose
`meta.json` names the pid.

The backend's event receiver resolves it, once per distinct pid, on a detached thread,
before it folds the event that first carries the pid. That event waits for the scan, later
events queue behind it, and the build itself never waits. The wait is at most
200ms. After that (a hung `~/.heph` on NFS) the receiver folds the event with the pid and
does not scan the pid again. An answer that comes later still names the holder from
then on.

The thread is detached rather than on the blocking pool, because a
runtime's shutdown waits for its blocking tasks. So a hung scan never delays the
exit. The scan reads each session's `meta.json` and probes the matching one's lock, never
`status.json`. The view only reads the cached answer, so neither the fold nor a render
does IO.

The directory comes from `HOME` alone, so a run with `HEPH_NO_SESSION` still names other
sessions. With no `HOME`, or any read error, the notice is the pid.

## Attach

`heph session attach` draws the run's own `TuiProgressView`: the same type,
render functions and layout, fed the recorded events. The view has one switch,
`Role { Live, Attached }` in `crates/tui/src/tui/progress.rs`, and these are
the only things that differ between the two:

| | Live (the run) | Attached (a viewer) |
| --- | --- | --- |
| Screen | the line; Tab opens the dashboard, Esc closes it (`-D`: open from the start) | the dashboard, whenever the header has one (`dashboard_up`); no line, Esc does not close it, no `-D` |
| Approval queue | the engine's; `y`/`n`/Enter answer it | none: the keys do nothing |
| Approval banner | shared `approval_banner`, with the keys and the `enter view` preview | the same banner from the recorded `Approval`, with no keys and no preview |
| Approvals tab | the pending requests, then those that are over with how they ended, one row per target (its pending request, else its newest); Enter opens one. A request that is over takes no decision key, and the tab stays while the run has made any request | the same, from `ApprovalRequested` and `ApprovalDecided`, also once the session has ended |
| Approval bell | each request that joins the queue rings the terminal twice, the first ring with a desktop notification that names it (`take_approval_bell`; dialects in `backend/notify.rs`) | never, live or when replaying a session that is over: the run's terminal rang |
| `q` while running | nothing (Ctrl-C cancels the run) | detaches (Ctrl-C detaches too) |
| `q` after the end | the run has exited already | quits, with the session's exit code (Ctrl-C too) |
| Help row | the keys | the keys, then ` · session <id> · q detach`; after the end, the ended notice comes first |
| Bottom label | the header model's | the latest recorded `Label`, else `meta.json`'s |
| Summary clock (`set_finished`) | the run's teardown | the recorded `Finished`, else `End` |

Any other difference is a bug. `session/view_tests.rs` records a run's
view and replays the recording into an attached one. It compares the two frames
row for row, with the prompt shown and after it clears.

`tui::session::SessionFeed::route` decides what the viewer does with a record:

- It folds an event into the view.
- `Label`/`Approval`/`Finished` update what the view reads.
- `Log`/`Output` are printed above the viewport.
- What was recorded after `Finished` (the failure report) is printed
  after the viewer's own teardown, below its final summary, where the run
  printed it.

Replayed `Log` and `Output` text keeps the run's colours. A well-formed SGR sequence
(`ESC[`, digits, `;` and `:`, then `m`) is kept when the viewer's stderr takes colour.
It is dropped when stderr does not (`NO_COLOR`, not a terminal). Everything else is
escaped to visible text (`\u{1b}[2J`):

- cursor moves, clears and OSC titles;
- any other CSI, including private modes like `ESC[?1049h` and an intermediate byte
  like `ESC[31 m`;
- the control characters U+0080 to U+009F, DEL and NUL;
- the bidi embedding, override and isolate controls and the implicit direction marks
  (`U+202A`–`U+202E`, `U+2066`–`U+2069`, `U+200E`, `U+200F`, `U+061C`), which reorder how
  a line displays;
- a truncated or malformed sequence.

A parameter list over 128 bytes is malformed too, so its `ESC`
is escaped and the rest prints as text. No real SGR comes near that length: a truecolour
foreground and background with attributes is under 60 bytes. The scan for the `m` stops at
129 bytes, so the check stays linear whatever the input.

Only `attach` keeps colours. `list`, `show` and `inflight` drop every SGR sequence from
what they print (`escape_replayed` vs `escape_text` in `src/commands/session/mod.rs`).

The viewer names lock holders as the run named them (above). It scans the
same sessions directory (`SessionSource::holder_names`), except for the
attached session itself. One difference remains: the viewer resolves a pid when it
folds that wait, possibly long after the run did. So a holder that has
exited by then is shown as `pid N` where the run showed its session.

### After the end

An interactive `attach` does not exit when the session ends. It keeps the
final state on every screen. A run uses the same function for a build that ended on a
full screen: `hold_after_finish` in `crates/tui/src/tui/backend/interactive.rs`. It is
true for an attached view once its feed has ended. The view says that the session is over, how it
ended, and how long ago. The age keeps counting while the view is open:

- `✓ session <id> succeeded · ended 5s ago`
- `✗ session <id> failed · 3 failed · exit 1 · ended 5s ago`
- `✗ session <id> cancelled · exit 130 · ended 5s ago`
- `✗ session <id> ended without an exit code (killed by a signal, or it panicked) · ended 5s ago`
- `✗ session <id> lost: its process died without recording its end · last event 5s ago`

A viewer is on the dashboard the whole time. Only a session whose header has
no dashboard (`gc`) shows the line. There the notice is a row of its own
above the line, and ends with ` · q to quit`. On the dashboard the notice comes first in
the hint row, before `q quit`. On a target's screen it comes before the hints.

`q` or Ctrl-C quits. Esc only navigates back, from a target's screen to the list.
`attach` then exits with the code of the session's end (0, 1 or 130), or 1
for a lost one. A session that was over when attached shows the same notice at once.

A `q` or Ctrl-C already queued when the end arrives was a request to leave.
So the viewer leaves at once and does not wait for another press
(`AttachApp::ended` in `src/commands/session/attach.rs`). The line form
(no terminal, or `--no-tui`) also exits at the end, because nobody is there to
press a key.

On a terminal, `attach` always draws the TUI, even for a session the run
recorded with the line backend (`meta.json` `interactive: false`). The viewer's
terminal decides, not the run's. Without a terminal it follows in line form,
which for a line-backend session is its recorded log lines alone.

## The editor

The BUILD-file LSP (`heph tool build-lsp`) is a reader too. It shows this
workspace's live sessions as editor progress and answers `heph/sessions`
with `heph session list --json`'s rows (`docs/LSP.md`, "Sessions"). It
reads through `SessionsForLsp` (`src/commands/session/lsp.rs`), over the
same `FileSource` as `heph session`. Its rules are stricter than a viewer's:

- **Stats first.** Each poll lists `~/.heph/sessions` and stats each session's
  `meta.json` and `status.json`. The LSP reads a session only when it is new, was
  live, or its files changed since a read found it ended. So a finished
  session costs one round of stats per poll. The interval between polls:
  - 1 s while a session of the workspace is live, and 5 s otherwise;
  - while the editor is unfocused, 5 s as long as a session is shown, then no polls.
- **Reads through `SessionSource`.** It uses `snapshot` for a session's progress, and
  `list` (by the list command's own row builder) for `heph/sessions`. It never reads
  `events.ndjson`: progress comes from `status.json` alone, and a live
  session with none yet shows as starting.
- **Never writes.** It does not even write `inflight.request`, the one write a viewer is
  allowed, because the in-flight report has no editor form.
  `lsp_sessions_never_write` (`src/commands/session/tests.rs`) reads a
  session through its lifecycle with the tree read-only and compares it
  before and after.
- **Live** means that the lock is held, no `end` is recorded, and `status.json`
  reads when there is one. So a torn snapshot or a crashed owner ends the
  session's progress in the editor.
- **Private sessions** (`~/.heph/private-sessions/`) are never read.

## Retention

Cleanup runs only at session start, on the new session's recorder thread.
`list` and every other viewer stay read-only. Cleanup decides on lock state and
modification times only, **never** on `meta.json`:

- An ended session (lock free) is kept while its last write is under **1 hour** ago
  and it is among the **20** most recent ended sessions.
- An ended session where a target asked for approval is kept for **2 days**, and the limit
  of 20 neither counts nor removes it. The empty file `has-approvals`, which the run creates
  at the first request, tells cleanup so. An older heph does not know the file: when one
  starts on the same machine, its cleanup removes such a session after 10 minutes.
- After that, cleanup removes ended sessions until they total at most **256 MiB**. It
  removes the oldest first, and those with approvals only after all the others.
- A live session is never removed or counted.
- A directory with no `lock` yet, younger than 10 minutes, is a
  session being created and is left alone.

A removal takes the session's lock exclusively, so two cleanups at the same time never
both remove one session: the second finds the lock taken and moves on. The removal renames
the directory to a tomb (`.removing-<id>-<pid>`) and then deletes it.

A tomb older than 10 minutes was left by a removal that failed or died. Cleanup deletes it
directly, with no lock. Two cleanups can delete the same tomb at the same time, which is
harmless: one finishes, and the other sees that it is gone.

Every start also cleans `~/.heph/private-sessions/`, and keeps nothing there. An
ended private session (lock free, so a killed run's) is removed whatever its age.
A live one is never touched, and one still being created is left alone as
above.

## Run logs

A run's live log is not in the session directory. It is in the workspace's
home, beside the cache and the failure slots: `<home>/runs/<id>/<n>.log`. There is one
directory per engine (a random id, not the session id) and one file per run
(`crates/engine/src/engine/run_log.rs`).

- **Created lazily.** A run's first output byte creates its file, and the
  first file creates the directory. A run that prints nothing, and a build with only
  cache hits, never touch `runs/`.
- **Its own lock.** The engine builds the directory as `runs/.new-<id>-<pid>/` with its
  `lock` file already `flock`ed, then renames it into place. It holds
  that lock for its whole life. That lock says whether the engine is alive, never the
  session's lock. With `HEPH_NO_SESSION=1` the session is private and nobody looks it up,
  but the logs of a live build must still not be deleted.
- **Lifetime.** A run's file is deleted once the cache entry or failure slot that
  replaces it is in place. A `cache = false` success keeps its file until the
  engine exits. At a normal exit the engine removes its own directory, with the lock
  still held.
- **Cleanup.** `heph tool gc`, `heph tool clean` (whatever the selection) and the
  start of every engine clean `runs/`. At the start of an engine this does not delay the
  build.
  - A directory whose `lock` is free or missing is locked, renamed to a tomb
    (`.tomb-<id>-<pid>`) and deleted. It belongs to a killed heph, and holds its
    `cache = false` leftovers too.
  - A directory whose lock is held is never touched.
  - A `.new-` or tomb directory older than 10 minutes is a crashed set-up or
    removal and is deleted directly.
  - `GcStats.run_log_dirs_removed` and `CleanStats.run_log_dirs_removed` count what was
    removed.

## The daemon

heph has no daemon yet. A future daemon that holds the graph and runs builds replaces the
transport, not the commands, the snapshot format or the viewer. Under it:

- One process has many sessions. A session is a request, and a pid can no longer name it.
- Lock waits become joined memoized work.
- The CLI talks to the daemon over a socket. Each CLI client still receives its event
  stream and keeps writing these files.

These choices prepare for it:

- The id is opaque and carries no pid.
- The commands read through a `SessionSource` trait (`list`, `snapshot`,
  `subscribe`, `inflight`), and the files are its first implementation.
- One versioned `SessionSnapshot` serves `status.json`, `--json` and later the
  daemon's reply.
- `inflight` is defined per session rather than as a signal to a pid.

Nothing here assumes one session per process, except the file source itself.
