# Entrypoints

An entrypoint is a target you *run*, not build: a dev server, a formatter, a
CLI pinned to the workspace's version of a tool. `entrypoint = True` on an
`exec` or `bash` target makes `heph run` build its closure (deps, tools,
credentials), then run its command in **your** terminal, in **your**
directory, with **your** environment — the way you would run the tool by hand.

```python
# web/BUILD
target(name = "dev", driver = "bash", entrypoint = True, args = True,
       deps = {"node": "//tools:node"},
       run = '"$SRC_node/bin/node" server.js "$@"')
```

```sh
heph run //web:dev -- --port 4000
```

An entrypoint is never cached, never another target's input, and never part of
a multi-target selection: it is invoked on its own, by address.

## Options

| Option | Default | Meaning |
|---|---|---|
| `entrypoint` | `False` | Run the target in the caller's world instead of building it. |
| `args` | `False` | Append the arguments after `--` to the command (`"$@"` in `bash`). Without it, arguments are refused before anything builds. |
| `workdir` | `"caller"` | Where the command runs: `"caller"` (the directory you ran `heph` from, which may be outside the workspace), `"tree_root"` (the workspace root, in your tree), `"tree_package"` (the directory of the package the target is declared in, in your tree), or `"sandbox"` (the invocation's own sandbox, as a build runs). Nothing written in the sandbox survives the run, so `"sandbox"` suits tools that read the closure or print, not ones that act on your tree. `scratch` and `failure_out` are accepted only with `"sandbox"`. |
| `failure_out` | none | With `workdir = "sandbox"` only: what a failed run wrote there that is worth keeping (a test report, a screenshot), kept in the target's failure slot before the sandbox is removed. See [`FAILURE_OUTPUTS.md`](FAILURE_OUTPUTS.md#entrypoints). |

Refused on an entrypoint, each with what to do instead: `out`, `cache`,
`codegen`, `support_files`, `pass_env`, `runtime_pass_env`,
`runtime_env`, `runner`. An `exec` argv element naming `$SRC_x`, `$TOOL_x` or
`$OUT` is refused too — even inside `["sh", "-c", "…"]`: exec passes its argv
as written, and heph cannot tell a variable meant for a shell you start from
literal text handed to the program. Use `${src://<pkg>:<name>}` for a dep's
path, or `driver = "bash"`, where the shell expands `$SRC_x` (single-quote a
literal `$`, as in awk's `'$OUT'`).

`approval` works as on a build target, for any driver: heph asks before **each**
run, once the deps are built (so an `approval.notice` can show one) and before
the credentials, the sandbox and the command. A "no" ends the run with exit 1.
`--shell` asks too; `--prepare` runs nothing and does not. `--auto-approve`
answers yes. With no TUI (`--raw`, `--no-tui`, a script) heph never prompts and
never reads your stdin: without `--auto-approve` the run is refused. `--raw`
does not print the notice; `HEPH_LOG=info` brings it back, on stderr.

`transitive` is refused on an entrypoint of any driver: it is for the targets
that depend on this one, and nothing can depend on an entrypoint. What the
entrypoint's own run needs goes in its own `deps`, `tools` and `env`.
(`hash_deps` is accepted: its targets are built before the command starts, but
the command does not see their files.)

A field added to `target()`, or to the `exec`/`bash` options, does not compile
until it is decided what an entrypoint does with it: in
`crates/engine/src/engine/entrypoint_fields.rs` for what every driver shares, in
`crates/plugin-exec/src/pluginexec/entrypoint_mode.rs` for the options.

Entrypoints always run on the OS sandbox: `fuse.enabled` is ignored for them.

## What the tool sees

- **Environment**: yours, byte for byte, with the target's `env` and its
  credentials layered on top.
- **`$WORKSPACE_ROOT`** is the *sandbox's* workspace dir, consistent with
  `$SRC_x`: the closure's paths live there.
- **`$HEPH_ROOT`** is the *real* workspace root, the one you checked out. Use it
  for a tool that acts on your tree from another `workdir`.
- **Inputs** are laid out as for a build, in a sandbox private to this
  invocation: a dep is a copy, while tools and `read_only_deps` are linked
  read-only from heph's shared stage. Do not write next to a linked input (a
  `.vite` cache, `__pycache__`): the write would reach every build that links
  the same entry. (On macOS a transitive tool's files are copy-on-write clones,
  so a write to one stays in the sandbox; on Linux they are hardlinks, and
  `read_only_deps` is a directory symlink on both.) Two invocations of the same target run concurrently, each in
  its own sandbox, which is removed when the tool exits.
- **Signal state and limits**: in every mode, the signal dispositions and signal
  mask heph itself inherited (under `nohup`, SIGINT stays ignored; under
  `trap '' PIPE`, SIGPIPE stays ignored). The open-file limit is yours, not
  heph's raised one — for every driver, plugin drivers included.
- **Parent**: `$PPID` and `ps` show heph as the tool's parent, in every mode.
- **Terminal**: depends on the mode, below.

**Credentials are not redacted.** A tool that prints a credential prints it in
clear, in every mode, and nothing logs the run's output. The scrubbing described
in [`CREDENTIALS.md`](CREDENTIALS.md#redaction) applies to captured builds only.

### The two modes

A run on your terminal takes the **PTY** mode. `--raw`, or any of stdin, stdout
and stderr not being a terminal, or heph not being the terminal's foreground job,
takes the **inherited** mode.

| | PTY (the default on a terminal) | Inherited |
|---|---|---|
| TUI | While dependencies build, then paused for the tool | None with `--raw`; otherwise as for any run, then paused for the tool |
| Tool's stdio | A PTY heph owns, as fds 0–2; heph copies the keyboard to it and its output to fd 1 | Your fds. No byte passes through heph |
| Process | A session of its own, with the PTY as its controlling terminal | heph's process group |
| Ctrl-C, Ctrl-\ | The PTY signals the tool's foreground group | The kernel signals the shared group |
| Ctrl-Z | A plain tool does not stop (see [below](#ctrl-z)) | Stops; `fg` resumes |
| Window resize | heph copies the size to the PTY | The kernel delivers it |

Use `--raw` when a tool needs real Ctrl-Z or your terminal's own fds. It costs
two signal limits, under [Signals while the tool runs](#inherited-mode).

Without `--raw`, pipes and files stay byte-exact, because a redirected run
inherits them. In the PTY mode, the tool's stdout and stderr share the PTY.

On macOS a PTY may emit `\r\r\n` about every 4 KiB of long output. It renders the
same; use `--raw` when you need the exact bytes.

### Which mode am I in?

```sh
HEPH_LOG=entrypoint_mode=debug heph run //x
```

heph prints one line to stderr before the tool starts, with the `mode` and the
`reason`. By default it prints nothing, so `2>&1 | jq` stays clean. `--raw` lowers
the log default to `warn`, so seeing the mode there still takes `HEPH_LOG`. These
are checked in this order, and the first that holds wins:

| `mode` | `reason` | When |
|---|---|---|
| `inherit` | `flag` | `--raw` was passed. |
| `pty` | `shell` | `--shell` was passed. |
| `inherit` | `fd0_not_tty` | stdin is not a terminal. |
| `inherit` | `fd1_not_tty` | stdout is not a terminal. |
| `inherit` | `fd2_not_tty` | stderr is not a terminal. |
| `inherit` | `not_foreground` | heph is not the foreground job of the terminal on stdin: `heph run //x &`, or `timeout 5 heph run //x` in a script. |
| `inherit` | `plugin_no_pty` | The target's driver offers no PTY. heph also warns. |
| `pty` | `default` | None of the above. |

Asking can change the answer. The line goes to stderr, so capturing it with
`2>file` makes the run `fd2_not_tty`. Read it on the terminal.

A background job or a backgrounding wrapper also loses the TUI, for any `heph`
command. With no TUI to prompt in, the approval handler refuses an
`approval`-gated target rather than prompting; `--auto-approve` lets it through.

`timeout` is such a wrapper only sometimes, because it puts itself in a process
group of its own. In a script, that group is not the terminal's foreground, so the
run inherits. At an interactive shell, job control has already made `timeout` the
leader of the foreground job, so heph stays in the foreground and takes the PTY.

### Ctrl-Z

**With `--raw`**, and in any inherited run in the foreground, Ctrl-Z stops the
tool and heph together, and `fg` resumes them, as for a tool run by hand.

**In the PTY mode**, Ctrl-Z does nothing to a plain tool. The tool's process group
is orphaned, so the kernel discards the stop. A tool that handles SIGTSTP still
sees it.

A tool that sends itself SIGSTOP does suspend. heph flushes the tool's output,
restores your terminal and stops too, so your shell's prompt returns. `fg` makes
the terminal raw again, copies the window size and continues the tool.

- **The tool shows as stopped after `bg`; run `fg`.** heph stops again until it is
  the foreground job, because a raw terminal from the background breaks your
  shell's.
- While it is stopped, a signal sent to heph stays pending until `fg`. Only
  `kill -9` acts.
- **A tool that stops itself keeps running when no shell could resume heph.** heph
  then does not stop, and continues the tool. That is the case when heph leads its
  session or has no shell above it there (`ssh -t host heph run …`,
  `tmux new heph …`), when a wrapper shares its process group
  (`sh -c 'heph run //x; echo after'`, `make`), and when the terminal closed or
  the parent exited.

### After `kill -9`, run `reset`

Nothing in heph runs after SIGKILL, so in the PTY mode your terminal stays raw
until you run `reset`. heph's supervisor still kills the tool. In the inherited
mode the terminal is untouched.

A fatal signal to heph itself, such as SIGSEGV or SIGBUS, is the same: nothing
restores the terminal, and `reset` is the answer there as well.

So is a panic that aborts, such as one across the plugin seam. An ordinary panic
unwinds, and that restores the terminal.

### Output after the tool exits

A background job's output after the tool exits is cut with a warning on Linux, and
lost with no warning on macOS; use `--raw` if it matters.

In the PTY mode, once the tool has exited, heph copies what is left on the PTY to
the screen, for at most 500ms. A background job the tool left behind can hold the
PTY open past that. The run then ends at the limit, with the tool's status, and
heph warns:

```
the tool's output was cut: its PTY was still open at the drain limit
```

The warning carries `bytes_drained` and `limit_ms`. Whatever that job writes
afterwards is lost.

On macOS the job cannot hold the PTY open. The tool leads the PTY's session, and
its exit revokes the PTY: heph sees the end of output at once and does not warn,
and the job keeps running with its writes to the PTY failing with EIO.

## From a script or an agent

```sh
heph run //web:dev --raw -- --port 4000
```

The tool inherits heph's fds 0, 1 and 2, so `--raw` is transparent: it reads
your stdin, whether a terminal, a pipe or a file, and heph reads none of it.
stdout carries only the tool's bytes, stderr only failures, and no TUI starts.
The exit status is the tool's own (see below). An agent's stdio is usually not a terminal, so
it would inherit without the flag too; `--raw` also drops the progress, and holds
on a terminal as well.

With no TUI, an entrypoint with `approval`, or a gated target in its closure, is
refused unless you pass `--auto-approve`. An entrypoint's stdout is the
program's, so its JSON never goes there: `heph run --json` of one is refused
before it runs (exit 2). `--json-out PATH` writes it to a file instead, beside the program's own
output: a record for each dependency that failed, then the entrypoint's own,
last (see `docs/JSON_OUTPUT.md`). `--prepare`, which runs nothing, has a
record of its own (below).

### Giving a param: `--param`

An entrypoint can declare params, like any target, and read them in its
command (`${param:test}` in a `bash` `run`). A script, an agent or an editor
gives one with `--param KEY=VALUE` instead of writing it into the address:

```python
# go/BUILD
target(name = "test_one", driver = "bash", entrypoint = True,
       params = {"test": heph.core.param()}, attach = ["*_test.go"],
       run = 'go test -run "^${param:test}$" ./...')
```

```sh
heph run --param test=TestParse //go:test_one --raw
```

That is the same run as `heph run '//go:test_one@test=TestParse'`, with no
address to build or quote. `--param` binds only the one address being run, and
is refused with a selection, with a key given twice, and with a key the address
binds to another value. A value is 1 to 65,536 bytes with no `"`, no control
or format character, no `${`, and no leading `-`. The full rules are in
[`CLI.md`](CLI.md#--param).

`test` has no default, so `test_one` is a **family**: `heph run //go:test_one`
without a value is refused before anything builds, naming the missing param and
the `--param` that gives it (`FamilyUnbound`; `family_unbound` in `heph run
--json`'s record). An entrypoint is already never part of a multi-target
selection; a family that is a build target is skipped by one too, and counted
in the summary (`N families skipped`).

### Naming the sandbox: `--invocation`

An invocation runs in a fresh sandbox under
`<home>/sandbox/<pkg>/__invoke/<name>/` (`<name>_<hash>` when the address
binds params), under a random name. A client that needs the sandbox's path
before the run starts, such as an editor mapping a debugger's source paths,
names it instead:

```sh
heph run //go:test_one --param test=TestParse --invocation vsc-7f3a
```

The run's sandbox is then `…/__invoke/<name>/id-vsc-7f3a/`, a plain path on
every platform: an invocation's sandbox never goes through FUSE. The ID is 1
to 64 characters of `a-z`, `0-9`, `_` and `-`; upper case is refused, so an ID names one directory on a
case-insensitive volume too. It works on any single entrypoint, and is refused
with a multi-target selection and on a build target. Like every flag of heph's,
it goes before `--`: after it, `--invocation` is the program's argument.

An ID names at most one live invocation of a target. A second run with an ID a
live one holds fails with exit 1 and `InvocationInUse`, naming the holder's pid
and session: pick a fresh ID. A client uses a new one per session. The ID stays
held until the sandbox is gone, including the teardown of a run that was
cancelled, so a rerun at once can be refused for a moment.

How a client tells the failures apart, and what it does about each. It passes
`--json-out PATH` and reads the entrypoint's record, the file's last, once
the run exits:

- **Exit 1, and the record is `failed` with a hint of kind
  `fresh_invocation_id`**: the ID is taken. Retry with a fresh ID.
- **The file holds no entrypoint record**: heph failed before the run
  reached the entrypoint (a config it cannot load, say). The file is empty,
  or a `[` with no `]` when the run was stopped first. This is not
  `fresh_invocation_id`: show the run's stderr rather than retrying with a
  fresh ID. A usage error refused before the file is opened (an unknown flag,
  an address that does not parse; exit 2) leaves `PATH` as it was, so give
  each run a fresh path, or empty it before the run.
- **The run exits before its endpoint's port is ready**: the port was taken,
  or the debugger failed to start. Retry with new ports (`--endpoint`) and a
  new ID.
- After a few retries, stop and show the run's log (its stderr) to the user.

The hint's kind is the contract; the stderr text and the record's `error` are
not. A client without `--json-out` cannot tell `InvocationInUse` from another
early exit, so it treats the exit like any other early one and retries with a
fresh ID.

What a killed heph left at `id-<ID>/` is removed by the ID's next run, before it
starts. Anything else at that path, such as a symlink, a file or a directory
heph did not make, is refused, never entered or removed: remove it yourself, or
pick another ID. The per-ID lock file `.id-<ID>.lock` sits beside the
sandboxes; `heph gc` and the sweeps leave it alone.

### Giving an endpoint a port: `--endpoint`

An entrypoint can declare **endpoints**: a port the program serves a debugger
on (see [`ATTACH.md`](ATTACH.md#endpoints)). The command reads it as
`${endpoint:<name>}`, which renders `127.0.0.1:<port>` when the run starts.
Without a flag the port is the endpoint's declared default. A client gives
its own with `--endpoint NAME=PORT`, once per endpoint:

```sh
heph run //parser:parser_test_debug --param test=parses_empty --endpoint debug=41234 --invocation vsc-7f3a
```

`--endpoint` is refused with a multi-target selection, with a name the target
does not declare (the error lists the names it does), with a name given twice,
and when two endpoints would end up on one port, by override or by default.
The port is plain ASCII decimal, 1 to 65535: no sign, no space, no separator,
no leading zero. Like `--param`, it goes before `--`.

heph does not bind, probe or proxy the port. The program binds it, and a port
already in use fails at the program's own bind. When the target starts, heph
prints one line per endpoint and one for the invocation on stderr:

```text
endpoint debug (gdb-remote) at 127.0.0.1:41234
invocation vsc-7f3a in /home/me/.heph/sandbox/parser/__invoke/parser_test_debug_3f9a1c/id-vsc-7f3a
```

These lines are for people, and for checking what `--prepare` predicted. They
are not a contract: do not parse them. A client knows the ports and the ID
because it chose them, and reads paths from `--prepare --json`. If the
`endpoint … at` line shows an address other than the one `--prepare` printed,
the run is not the one that was prepared (the flags differ): do not attach
with the prepared configuration.

### Learning the paths before the run: `--prepare`

A debugger client needs the sandbox path and the program's path before the
debugger listens. `--prepare` builds everything the run needs, prints them, and
runs nothing:

```sh
heph run //parser:parser_test_debug --param test=parses_empty --endpoint debug=41234 --invocation vsc-7f3a --prepare --json
```

It builds as `heph run` does before it starts the command, so a failed build
shows here, before any debug session. Then it exits. It creates no invocation
sandbox, takes no invocation lock, and reads no credential. Progress goes to
stderr, and the exit codes are `run`'s (0, 1, 130).

`--prepare` requires `--invocation`. It is refused with a multi-target
selection, with an unbound family, and with `--copy-out`. With `--json`, stdout
holds one `PrepareEntry` record (see [`JSON_OUTPUT.md`](JSON_OUTPUT.md#heph-run---prepare)).
Without it, stdout holds a short `key: value` block that is not a contract;
with `--json-out PATH`, the block is on stdout and the record in `PATH`.
The record names the invocation, the sandbox's workspace directory (a plain
`<home>/sandbox/…` path on every platform), and for each declared endpoint its
protocol, its address, a source map and the staged path of its `program`.
The paths are predictions: they exist once the run has staged its inputs, which
is before the debugger listens. Run the same command without `--prepare`
afterwards; every build step is then a cache hit and the program starts at
once. When to attach is the protocol label's to say: wait for the port by
its probe rule (see [`ATTACH.md`](ATTACH.md#protocol-labels)).

### `heph run` of a build target

This is about a target without `entrypoint = True`. heph builds it, and an
entrypoint's stdin rules above do not apply.

`--raw` only changes the display: the action's output is printed plainly,
redacted as in `log.txt`, and capture, runners and the cache are unchanged. A
cache hit prints nothing.

A build target's action reads no stdin, with or without `--raw`: it gets
`/dev/null`, whether `heph run` was given a pipe, a file or your terminal. What
the action would read is no part of its cache key, so two runs fed different
bytes would share one artifact, and the second would get the first's. Only
`--shell` hands a build target the keyboard.

## Exit status

| Status | When |
|---|---|
| `0` | The tool exited 0. |
| `130` | The run was cancelled: Ctrl-C, TERM or HUP reached heph, before the tool started or while it ran, even when the same signal then killed the tool. |
| `1` | Any other failure: the tool exited non-zero or was killed by a signal heph did not receive; heph failed after the target resolved, before the tool ran (a dependency, a refused argument, the closure, a credential, the spawn); or the target could not be resolved at all. |

The table holds in every mode but `--raw`. heph exits `130` only when heph
itself received the signal. Three cases differ:

- A Ctrl-C, TERM or HUP that arrives after the tool exited (R27) only cancels
  what heph is still finishing (uploads); the status stays what the tool's end
  made it. The tool has exited once heph has reaped it, before heph removes its
  sandbox. That holds for every driver that waits through heph's foreground
  wait, a cdylib plugin's included (it reports the reap over the plugin seam,
  since ABI 0.22.0). A driver that waits some other way is marked exited
  only when its run returns, so a signal in between still reads as
  cancelling the tool.
- In the PTY mode (the default on a terminal), Ctrl-C and Ctrl-\ are bytes the
  tool's PTY turns into signals. heph receives no signal, so a tool they kill
  makes heph exit `1`.
- Under `--raw` the exit status is transparent: heph exits with the tool's
  code, and dies of the signal that killed the tool (dumping no core of its
  own), whoever sent it. On macOS a signal whose default action dumps core
  (SEGV, ABRT, QUIT, BUS, ILL, FPE, TRAP, SYS) still leaves a crash report for
  heph under `~/Library/Logs/DiagnosticReports/`, as it does for the tool: the
  core limit does not reach ReportCrash. Linux leaves none. A Ctrl-C, TERM or HUP that reached heph while the tool
  ran changes nothing: a tool that trapped it and exited 3 makes heph exit 3.
  heph's own failure before the tool ran is still `1`, or `130` when cancelled.

### The tool's status on stderr

heph's exit status does not carry the tool's code or signal, except under
`--raw`. When the tool fails, heph prints its status on stderr in one line
(under `--raw` too), and this line is a stable format a script may match:

```
✗ //pkg:tool · exit status: N
✗ //pkg:tool · killed by signal N (NAME)
```

`N` is the code, or the OS-local signal number; `NAME` is its name (`SIGINT`,
`SIGTERM`, `SIGKILL`, …), and ` (NAME)` is left out for a signal with no common
name. A log prefix (`ERROR `) may precede `✗`. A failure of heph's own prints
its error instead of this line. Without `--raw`, the machine-readable carrier
is `--json-out PATH`: the entrypoint's record there holds the tool's
`exit_code` and its end as `error` (see
[`JSON_OUTPUT.md`](JSON_OUTPUT.md#heph-run)). `heph run --json` of an
entrypoint is refused (exit 2): the tool owns stdout.

Before this release the tool's code passed through and a signal death was
re-raised in every mode (`--raw` still does both), and heph's own failure after
resolution exited `125`.

heph writes nothing to stdout during an invocation; its progress goes to
stderr.

## Signals while the tool runs

From the moment the tool is about to start until it exits, heph is
transparent: every signal is the tool's, and heph acts on none of them.

Once the tool has exited, heph may still be finishing on its behalf —
uploading the freshly built dependencies to a remote cache. Signals are heph's
again then: Ctrl-C, TERM or HUP cancel what is left and heph exits at once,
with the status the tool's end gave it (0 or 1, never 130), and without
printing a cancellation.

In every mode, a tool that traps INT and QUIT and keeps running can still be
stopped with `kill -9 <heph pid>`: heph's supervisor then kills and reaps the
tool. A second Ctrl-C is not special.

### PTY mode

- Ctrl-C and Ctrl-\ pass through heph as bytes, and the PTY signals the tool's
  foreground group.
- A signal sent to heph's own pid or to its whole group — TERM, HUP, INT, QUIT,
  USR1 or USR2 — reaches the tool's group once, with no limits. So
  `kill -INT <heph pid>` reaches the foreground work of
  `bash -c 'sleep 100; …'`. A TERM, HUP or INT is a cancel: heph exits `130`
  unless the tool then exits 0. A job in a
  group of its own, under `bash -i`, is not reached.
- A resize reaches the tool once: heph copies the size to the PTY, and the kernel
  signals the tool.

### Inherited mode

- Ctrl-C, Ctrl-\ and Ctrl-Z come from the terminal straight to the tool, which
  shares heph's process group.
- A signal sent to heph's own pid — `kill <pid>`, `timeout 10 heph run …`, a CI
  runner stopping the job — is forwarded to the tool once: TERM, HUP, INT, QUIT,
  USR1, USR2 and WINCH, so `timeout` leaves no tool behind. A TERM, HUP or
  INT is a cancel: heph exits `130` unless the tool then exits 0 (under
  `--raw`, heph exits as the tool did).
- Two limits of sharing the terminal's process group:
  - While heph is the terminal's foreground job, a `kill -INT`, `-QUIT` or
    `-HUP` sent to heph's pid from elsewhere is dropped: heph cannot tell it
    from the terminal's own, which has already reached the tool. TERM, USR1
    and USR2 always arrive.
  - A signal sent to the whole group (`kill -TERM -<pgid>`, `kill 0` from a
    script in it) reaches the tool directly *and* through heph, so it may
    arrive twice. The HUP of a terminal that closed may too.

### Before the tool starts

Before the tool starts — dependencies building, the closure being laid out —
heph is an ordinary run: Ctrl-C, TERM and HUP cancel it (exit 130), SIGQUIT
writes its diagnostic dump, as for any command that a cancel ends (`run` and
every command that can build under the progress view). The long-lived ones,
`heph tool build-lsp` and `heph log -f`, are not cancelled by TERM or HUP:
they die of it, as every command did before. Under `nohup`, which starts
heph with HUP ignored, HUP stays ignored and cancels nothing. Nothing sent
then is held for the tool. While the TUI has stepped aside, laying out a large closure prints
nothing; it is still heph's, and Ctrl-C still cancels it.

## What will it run?

`heph run --shell //web:dev -- --port 4000` opens a shell where the tool would
run, with the same environment and the arguments as the shell's positional
parameters. `show` prints the command `run` would execute, with the arguments
quoted; `run` runs it (`run --port 5000` replaces the arguments for that call);
`exit 3` leaves the shell; the shell is the tool, so heph exits 1 and prints
`✗ //web:dev · exit status: 3`; after `exit 0`, heph exits 0.

The shell reads no system or personal bash config, so your aliases and prompt
setup are absent, and nothing in them can move it from where the tool would run.

`--shell` always runs on heph's PTY, whatever the fds are. Its output is not
logged or redacted, so `env` there shows your credentials. With no terminal, heph
goes neither raw nor stops itself. A driver with a shell of its own that offers no
PTY is refused before anything builds. `--raw` is refused with it, also before
anything builds:

```
`--raw` and `--shell` cannot be combined: `--raw` keeps heph off the terminal, and a shell needs heph's PTY; drop one of them
```

`heph inspect def //web:dev` shows `"runs_as": "exec, entrypoint (uncached)"`,
a line for people. A script or an agent reads `target_def.entrypoint` from the
same output instead: `{"accepts_args": true, "workdir": "caller"}`, absent
for a target that is not an entrypoint.

## Plugins

Any driver can declare an entrypoint: its `parse` sets
`TargetDef.entrypoint`, and its ordinary `run` honours the generic
`RunOptions` the engine sends (cwd, base environment, args, the caller's
terminal and the relayed signals). A driver that can spawn on heph's PTY offers it
with `Entrypoint::with_pty`; without that, a default run inherits and `--shell`
is refused. A cdylib plugin declares one only on a host
that advertises the entrypoint capability; the SDK refuses it otherwise.

A driver spawns its tool with `plugin_sdk::foreground` (`spawn_foreground`,
then `ForegroundChild::wait` or `wait_pty`) and passes the run's `Foreground`
on with `ForegroundCommand::with_foreground(&fg)`. The wait then marks the tool
exited on the host the moment it reaps it (R27): in a cdylib the SDK sends
`RunOutFrame.exited` and the host fires its hook on reading it. The driver
writes no code for it. A wait whose token was cancelled sends nothing, and the
host marks the exit when the run returns.
