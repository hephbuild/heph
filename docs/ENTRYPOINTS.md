# Entrypoints

An entrypoint is a target you *run*, not build: a dev server, a formatter, a
CLI pinned to the workspace's version of a tool. Set `entrypoint = True` on an
`exec` or `bash` target. `heph run` then builds its closure (deps, tools,
credentials) and runs its command in **your** terminal, in **your** directory,
with **your** environment. This is how you would run the tool by hand.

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
a multi-target selection. You run it on its own, by address.

## Options

| Option | Default | Meaning |
|---|---|---|
| `entrypoint` | `False` | Run the target where the caller is, instead of building it. |
| `args` | `False` | Append the arguments after `--` to the command (`"$@"` in `bash`). Without it, arguments are refused before anything builds. |
| `workdir` | `"caller"` | Where the command runs: `"caller"` (the directory you ran `heph` from, which may be outside the workspace), `"tree_root"` (the workspace root, in your tree), `"tree_package"` (the directory of the package the target is declared in, in your tree), or `"sandbox"` (the invocation's own sandbox, as a build runs). Nothing written in the sandbox survives the run. So `"sandbox"` suits tools that read the closure or print, not tools that act on your tree. `scratch` and `failure_out` are accepted only with `"sandbox"`. |
| `failure_out` | none | With `workdir = "sandbox"` only: which files of a failed run to keep, such as a test report or a screenshot. heph keeps them in the target's failure slot before it removes the sandbox. See [`FAILURE_OUTPUTS.md`](FAILURE_OUTPUTS.md#entrypoints). |

An entrypoint refuses these options, and each error says what to do instead:
`out`, `cache`, `resources`, `codegen`, `support_files`, `pass_env`,
`runtime_pass_env`, `runtime_env`, `runner`.

An `exec` argv element that names `$SRC_x`, `$TOOL_x` or `$OUT` is refused too,
even inside `["sh", "-c", "…"]`. exec passes its argv as written. heph cannot
tell a variable meant for a shell that you start from literal text for the
program. There are two ways to give the command a dep's path:

- Use `${src://<pkg>:<name>}`.
- Use `driver = "bash"`, where the shell expands `$SRC_x`. Put a literal `$` in
  single quotes, as in awk's `'$OUT'`.

`approval` works as on a build target, for any driver:

- heph asks before **each** run. It asks once the deps are built, so an
  `approval.notice` can show one. It asks before the credentials, the sandbox and
  the command.
- A "no" ends the run with exit 1. `--auto-approve` answers yes.
- `--shell` asks too. `--prepare` runs nothing and does not ask.
- With no TUI (`--raw`, `--no-tui`, a script), heph never prompts and never reads
  your stdin. Without `--auto-approve` the run is refused.
- `--raw` does not print the notice. With `HEPH_LOG=info`, heph prints it on
  stderr.

`transitive` is refused on an entrypoint of any driver. It is for the targets
that depend on this one, and nothing can depend on an entrypoint. What the
entrypoint's own run needs goes in its own `deps`, `tools` and `env`.
`hash_deps` is accepted: heph builds its targets before the command starts, but
the command does not see their files.

When you add a field to `target()`, or to the `exec`/`bash` options, heph does
not compile until you decide what an entrypoint does with it. Decide it in one of
two files:

- `crates/engine/src/engine/entrypoint_fields.rs` for the fields that every
  driver shares;
- `crates/plugin-exec/src/pluginexec/entrypoint_mode.rs` for the options.

Entrypoints always run on the OS sandbox: `fuse.enabled` is ignored for them.

## What the tool sees

- **Environment**: yours, byte for byte, with the target's `env` and its
  credentials added on top.
- **`$WORKSPACE_ROOT`** is the workspace dir of the *sandbox*. The paths of the
  closure are there, so it agrees with `$SRC_x`.
- **`$HEPH_ROOT`** is the *real* workspace root, the one you checked out. Use it
  for a tool that acts on your tree from another `workdir`.
- **Inputs** are laid out as for a build, in a sandbox private to this
  invocation. A dep is a copy. Tools and `read_only_deps` are linked read-only
  from heph's shared stage.
  - Do not write next to a linked input (a `.vite` cache, `__pycache__`). The
    write would reach every build that links the same entry.
  - On macOS a transitive tool's files are copy-on-write clones, so a write to
    one stays in the sandbox. On Linux they are hardlinks. `read_only_deps` is a
    directory symlink on both.
  - Two invocations of the same target can run at the same time, each in its own
    sandbox. heph removes the sandbox when the tool exits.
- **Signal state and limits**: in every mode, the tool gets the signal
  dispositions and the signal mask that heph itself inherited. Under `nohup`,
  SIGINT stays ignored. Under `trap '' PIPE`, SIGPIPE stays ignored. The
  open-file limit is yours, not heph's raised one. This holds for every driver,
  plugin drivers included.
- **Parent**: `$PPID` and `ps` show heph as the tool's parent, in every mode.
- **Terminal**: depends on the mode (see "The two modes").

**Credentials are not redacted.** A tool that prints a credential prints it in
clear, in every mode, and nothing logs the run's output. The redaction in
[`CREDENTIALS.md`](CREDENTIALS.md#redaction) applies to captured builds only.

### The two modes

A run on your terminal takes the **PTY** mode. A run takes the **inherited** mode
in any of these cases:

- `--raw` was passed;
- stdin, stdout or stderr is not a terminal;
- heph is not the foreground job of the terminal.

| | PTY (the default on a terminal) | Inherited |
|---|---|---|
| TUI | While dependencies build, then paused for the tool | None with `--raw`; otherwise as for any run, then paused for the tool |
| Tool's stdio | A PTY heph owns, as fds 0–2; heph copies the keyboard to it and its output to fd 1 | Your fds. No byte passes through heph |
| Process | A session of its own, with the PTY as its controlling terminal | heph's process group |
| Ctrl-C, Ctrl-\ | The PTY signals the tool's foreground group | The kernel signals the shared group |
| Ctrl-Z | A plain tool does not stop (see [below](#ctrl-z)) | Stops; `fg` resumes |
| Window resize | heph copies the size to the PTY | The kernel delivers it |

Use `--raw` when a tool needs real Ctrl-Z or your terminal's own fds. It has two
limits on signals (see [Signals while the tool runs](#inherited-mode)).

Without `--raw`, pipes and files stay byte-exact, because a redirected run
inherits them. In the PTY mode, the tool's stdout and stderr share the PTY.

On macOS a PTY may emit `\r\r\n` about every 4 KiB of long output. It looks the
same on the screen. Use `--raw` when you need the exact bytes.

### Which mode am I in?

```sh
HEPH_LOG=entrypoint_mode=debug heph run //x
```

heph prints one line to stderr before the tool starts, with the `mode` and the
`reason`. By default it prints nothing, so `2>&1 | jq` stays clean. `--raw` lowers
the log default to `warn`, so there too you need `HEPH_LOG` to see the mode. heph
checks these rows in order, and the first that holds wins:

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

Read the line on the terminal. It goes to stderr, so if you capture it with
`2>file`, the reason becomes `fd2_not_tty`.

Any `heph` command also loses the TUI in a background job, or under a wrapper that
puts it in the background. With no TUI, heph cannot prompt, so it refuses a target
with `approval`. `--auto-approve` lets the target run.

`timeout` is such a wrapper only sometimes, because it puts itself in a process
group of its own:

- In a script, that group is not the terminal's foreground, so the run inherits.
- At an interactive shell, job control has already made `timeout` the leader of
  the foreground job. So heph stays in the foreground and takes the PTY.

### Ctrl-Z

**With `--raw`**, and in any inherited run in the foreground, Ctrl-Z stops the
tool and heph together. `fg` resumes them, as for a tool run by hand.

**In the PTY mode**, Ctrl-Z does nothing to a plain tool. The tool's process group
is orphaned, so the kernel discards the stop. A tool that handles SIGTSTP still
sees it.

A tool that sends itself SIGSTOP does suspend. heph flushes the tool's output,
restores your terminal and stops too, so your shell's prompt returns. `fg` makes
the terminal raw again, copies the window size and continues the tool.

- **The tool shows as stopped after `bg`; run `fg`.** heph stops again until it is
  the foreground job. A background job that makes the terminal raw would break
  your shell.
- While heph is stopped, a signal sent to it stays pending until `fg`. Only
  `kill -9` acts.
- **A tool that stops itself keeps running when no shell could resume heph.** heph
  then does not stop, and continues the tool. That is the case when:
  - heph leads its session, or has no shell above it there
    (`ssh -t host heph run …`, `tmux new heph …`);
  - a wrapper shares its process group (`sh -c 'heph run //x; echo after'`,
    `make`);
  - the terminal closed or the parent exited.

### After `kill -9`, run `reset`

Nothing in heph runs after SIGKILL, so in the PTY mode your terminal stays raw
until you run `reset`. heph's supervisor still kills the tool. In the inherited
mode the terminal is untouched.

Run `reset` in two more cases, because nothing restores the terminal there either:

- a fatal signal to heph itself, such as SIGSEGV or SIGBUS;
- a panic that aborts, such as one that would cross the boundary between heph and
  a plugin. An ordinary panic unwinds, and that restores the terminal.

### Output after the tool exits

A background job can still write after the tool exits. On Linux heph cuts that
output with a warning. On macOS it is lost with no warning. Use `--raw` if you
need it.

In the PTY mode, once the tool has exited, heph copies what is left on the PTY to
the screen, for at most 500ms. A background job that the tool left behind can hold
the PTY open past that. The run then ends at the limit, with the tool's status,
and heph warns:

```
the tool's output was cut: its PTY was still open at the drain limit
```

The warning carries `bytes_drained` and `limit_ms`. Whatever that job writes
afterwards is lost.

On macOS the job cannot hold the PTY open. The tool leads the PTY's session, and
its exit revokes the PTY. So heph sees the end of output at once and does not
warn. The job keeps running, and its writes to the PTY fail with EIO.

## From a script or an agent

```sh
heph run //web:dev --raw -- --port 4000
```

With `--raw`, the tool inherits heph's fds 0, 1 and 2:

- The tool reads your stdin, whether it is a terminal, a pipe or a file. heph
  reads none of it.
- On stdout there are only the tool's bytes. heph itself writes only failures to
  stderr, and no TUI starts.
- The exit status is the tool's own (see [Exit status](#exit-status)).

An agent's stdio is usually not a terminal, so the run would inherit without the
flag too. `--raw` also drops the progress, and works on a terminal as well.

With no TUI, heph refuses an entrypoint with `approval`, or with a target in its
closure that has it, unless you pass `--auto-approve`.

An entrypoint's stdout belongs to the program, so heph never writes its JSON
there:

- `heph run --json` of an entrypoint is refused before it runs (exit 2).
- `--json-out PATH` writes the JSON to a file instead. The file has a record for
  each dependency that failed, then the entrypoint's own record, last (see
  `docs/JSON_OUTPUT.md`).
- `--prepare`, which runs nothing, has a record of its own (see
  [`--prepare`](#learning-the-paths-before-the-run---prepare)).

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
address to build or quote. `--param` binds only the one address being run. It is
refused with a selection, with a key given twice, and with a key that the address
binds to another value. A value is 1 to 65,536 bytes with no `"`, no control
or format character, no `${`, and no leading `-`. The full rules are in
[`CLI.md`](CLI.md#--param).

`test` has no default, so `test_one` is a **family**. `heph run //go:test_one`
without a value is refused before anything builds. The error names the missing
param and the `--param` that gives it (`FamilyUnbound`; `family_unbound` in the
record of `heph run --json`).

An entrypoint is never part of a multi-target selection. A selection also skips a
family that is a build target, and counts it in the summary
(`N families skipped`).

### Naming the sandbox: `--invocation`

An invocation runs in a fresh sandbox with a random name, under
`<home>/sandbox/<pkg>/__invoke/<name>/` (`<name>_<hash>` when the address
binds params). Some clients need the sandbox's path before the run starts, such
as an editor that maps a debugger's source paths. Such a client names the sandbox
itself:

```sh
heph run //go:test_one --param test=TestParse --invocation vsc-7f3a
```

The run's sandbox is then `…/__invoke/<name>/id-vsc-7f3a/`. This is a plain path
on every platform, because an invocation's sandbox never goes through FUSE.

- The ID is 1 to 64 characters of `a-z`, `0-9`, `_` and `-`. Upper case is
  refused, so an ID names one directory on a case-insensitive volume too.
- `--invocation` works on any single entrypoint. It is refused with a
  multi-target selection and on a build target.
- Like every flag of heph's, it goes before `--`. After `--`, it is an argument of
  the program.

An ID names at most one live invocation of a target. A second run with an ID that
a live one holds fails with exit 1 and `InvocationInUse`. The error names the pid
and session of the holder, and says to pick a fresh ID. A client uses a new ID per
session. An ID is held until its sandbox is gone, and a cancelled run needs a
moment to remove it. So if you rerun at once, heph can refuse the ID for a moment.

A client passes `--json-out PATH`. Once the run exits, it reads the entrypoint's
record, the last one in the file. This is how it tells the failures apart, and
what it does about each:

- **Exit 1, and the record is `failed` with a hint of kind
  `fresh_invocation_id`**: the ID is taken. Retry with a fresh ID.
- **The file holds no entrypoint record**: heph failed before the run reached the
  entrypoint, for example on a config that it cannot load. The file is empty, or a
  `[` with no `]` when the run was stopped first. This is not
  `fresh_invocation_id`, so show the run's stderr and do not retry with a fresh
  ID.
- **The run exits before its endpoint's port is ready**: the port was taken,
  or the debugger failed to start. Retry with new ports (`--endpoint`) and a
  new ID.
- After a few retries, stop and show the run's log (its stderr) to the user.

heph refuses a usage error before it opens the file (an unknown flag, an address
that does not parse; exit 2). `PATH` then stays as it was. So give each run a
fresh path, or empty the file before the run.

The hint's kind is the contract. The stderr text and the record's `error` are
not. A client without `--json-out` cannot tell `InvocationInUse` from another
early exit. So it treats the exit like any other early one, and retries with a
fresh ID.

The next run of an ID removes what a killed heph left at `id-<ID>/`, before it
starts. Anything else at that path is refused, such as a symlink, a file or a
directory that heph did not make. heph never enters or removes it: remove it
yourself, or pick another ID.

The lock file of each ID, `.id-<ID>.lock`, is beside the sandboxes. A run removes
its own lock file when it releases the ID. A killed heph leaves the file.
`heph tool gc`, or the next run of the same target, removes it once nobody holds
the lock and `id-<ID>/` is gone.

### Giving an endpoint a port: `--endpoint`

An entrypoint can declare **endpoints**: ports on which the program serves a
debugger (see [`ATTACH.md`](ATTACH.md#endpoints)). The command reads one as
`${endpoint:<name>}`, which renders `127.0.0.1:<port>` when the run starts.
Without a flag, the port is the endpoint's declared default. A client gives
its own with `--endpoint NAME=PORT`, once per endpoint:

```sh
heph run //parser:parser_test_debug --param test=parses_empty --endpoint debug=41234 --invocation vsc-7f3a
```

`--endpoint` is refused:

- with a multi-target selection;
- with a name that the target does not declare (the error lists the names it
  does);
- with a name given twice;
- when two endpoints would get the same port, by override or by default.

The port is plain ASCII decimal, 1 to 65535: no sign, no space, no separator,
no leading zero. Like `--param`, the flag goes before `--`.

heph does not bind, probe or proxy the port. The program binds it, and a port
already in use fails at the program's own bind. When the target starts, heph
prints one line per endpoint and one for the invocation on stderr:

```text
endpoint debug (gdb-remote) at 127.0.0.1:41234
invocation vsc-7f3a in /home/me/.heph/sandbox/parser/__invoke/parser_test_debug_3f9a1c/id-vsc-7f3a
```

These lines are for people, and for checking what `--prepare` predicted. They
are not a contract, so do not parse them. A client knows the ports and the ID
because it chose them, and reads paths from `--prepare --json`. The
`endpoint … at` line can show an address other than the one that `--prepare`
printed. The run is then not the one that was prepared, because the flags differ.
Do not attach with the prepared configuration.

### Learning the paths before the run: `--prepare`

A debugger client needs the sandbox path and the program's path before the
debugger listens. `--prepare` builds everything the run needs, prints these paths,
and runs nothing:

```sh
heph run //parser:parser_test_debug --param test=parses_empty --endpoint debug=41234 --invocation vsc-7f3a --prepare --json
```

It builds as `heph run` does before it starts the command, so a failed build
shows here, before any debug session. Then it exits. It creates no invocation
sandbox, takes no invocation lock, and reads no credential. Progress goes to
stderr, and the exit codes are `run`'s (0, 1, 130).

`--prepare` requires `--invocation`. It is refused with a multi-target
selection, with an unbound family, and with `--copy-out`. What it prints depends
on the flags:

- With `--json`, stdout holds one `PrepareEntry` record (see
  [`JSON_OUTPUT.md`](JSON_OUTPUT.md#heph-run---prepare)).
- Without it, stdout holds a short `key: value` block that is not a contract.
- With `--json-out PATH`, the block is on stdout and the record in `PATH`.

The record names the invocation and the sandbox's workspace directory (a plain
`<home>/sandbox/…` path on every platform). For each declared endpoint it has the
protocol, the address, a source map and the staged path of its `program`.

The paths are predictions. They exist once the run has staged its inputs, which
is before the debugger listens. Afterwards, run the same command without
`--prepare`. Every build step is then a cache hit, and the program starts at
once. The protocol label says when to attach: wait for the port by its probe
rule (see [`ATTACH.md`](ATTACH.md#protocol-labels)).

### `heph run` of a build target

This is about a target without `entrypoint = True`. heph builds it, and the stdin
rules of an entrypoint do not apply.

`--raw` only changes the display. heph prints the action's output plainly,
redacted as in `log.txt`. Capture, runners and the cache are unchanged. A
cache hit prints nothing.

A build target's action reads no stdin, with or without `--raw`. It gets
`/dev/null`, whether `heph run` was given a pipe, a file or your terminal. What
the action would read is not in its cache key. So two runs with different input
would share one artifact, and the second run would get the result of the first.
Only `--shell` gives a build target the keyboard.

## Exit status

| Status | When |
|---|---|
| `0` | The tool exited 0. |
| `130` | The run was cancelled: Ctrl-C, TERM or HUP reached heph, before the tool started or while it ran, even when the same signal then killed the tool. |
| `1` | Any other failure. The tool exited non-zero, or was killed by a signal that heph did not receive. Or heph failed after the target resolved, before the tool ran (a dependency, a refused argument, the closure, a credential, the spawn). Or the target could not be resolved at all. |

The table holds in every mode but `--raw`. heph exits `130` only when heph
itself received the signal. Three cases differ:

- **After the tool exited**, a Ctrl-C, TERM or HUP only cancels what heph is still
  finishing (uploads). The status stays the one that the tool's end gave.
  - The tool has exited once heph has reaped it, before heph removes its sandbox.
    That holds for every driver that waits through heph's foreground wait. A
    driver of a loaded plugin is included: the plugin reports the reap to heph.
  - A driver that waits some other way is marked exited only when its run
    returns. A signal in between still counts as a cancel of the tool.
- **In the PTY mode** (the default on a terminal), Ctrl-C and Ctrl-\ are bytes
  that the tool's PTY turns into signals. heph receives no signal, so a tool they
  kill makes heph exit `1`.
- **Under `--raw`** the exit status is the tool's own.
  - heph exits with the tool's code. If a signal killed the tool, heph dies of the
    same signal, whoever sent it, and dumps no core of its own.
  - On macOS a signal whose default action dumps core (SEGV, ABRT, QUIT, BUS, ILL,
    FPE, TRAP, SYS) still leaves a crash report for heph under
    `~/Library/Logs/DiagnosticReports/`, as it does for the tool. The core limit
    does not apply to ReportCrash. Linux leaves none.
  - A Ctrl-C, TERM or HUP that reached heph while the tool ran changes nothing. A
    tool that trapped it and exited 3 makes heph exit 3.
  - heph's own failure before the tool ran is still `1`, or `130` when cancelled.

### The tool's status on stderr

heph's exit status does not carry the tool's code or signal, except under
`--raw`. When the tool fails, heph prints its status on stderr in one line,
under `--raw` too. The format of this line is stable, and a script may match it:

```
✗ //pkg:tool · exit status: N
✗ //pkg:tool · killed by signal N (NAME)
```

`N` is the code, or the signal number of this OS. `NAME` is the signal's name
(`SIGINT`, `SIGTERM`, `SIGKILL`, …), and ` (NAME)` is left out for a signal with
no common name. A log prefix (`ERROR `) may precede `✗`. When heph itself fails,
it prints its error instead of this line.

Without `--raw`, a program reads the status from `--json-out PATH`. The
entrypoint's record there holds the tool's `exit_code`, and how the tool ended as
`error` (see [`JSON_OUTPUT.md`](JSON_OUTPUT.md#heph-run)). `heph run --json` of an
entrypoint is refused (exit 2), because the tool owns stdout.

Older versions of heph have other exit statuses. In every mode, they exit with the
tool's code or die of its signal, as `--raw` does. They exit `125` when heph itself
fails after the target resolved.

heph writes nothing to stdout during an invocation. Its progress goes to
stderr.

## Signals while the tool runs

From the moment the tool is about to start until it exits, every signal is the
tool's. heph passes signals on, and does not act on them itself. It only
remembers a TERM, HUP or INT that it received, for its exit status.

Once the tool has exited, heph may still have work to finish, such as uploading
the freshly built dependencies to a remote cache. From then on, heph acts on
signals again. Ctrl-C, TERM or HUP cancel what is left, and heph exits at once
without printing a cancellation. Its status is the one that the tool's end gave (0
or 1, never 130).

In every mode, a tool that traps INT and QUIT and keeps running can still be
stopped with `kill -9 <heph pid>`: heph's supervisor then kills and reaps the
tool. A second Ctrl-C is not special.

### PTY mode

- Ctrl-C and Ctrl-\ pass through heph as bytes, and the PTY signals the tool's
  foreground group.
- A TERM, HUP, INT, QUIT, USR1 or USR2 sent to heph's own pid or to its whole
  group reaches the tool's group once, with no limits. So `kill -INT <heph pid>`
  reaches the foreground work of `bash -c 'sleep 100; …'`. It does not reach a job
  in a group of its own, under `bash -i`.
- A TERM, HUP or INT sent in this way is a cancel: heph exits `130` unless the
  tool then exits 0.
- A resize reaches the tool once: heph copies the size to the PTY, and the kernel
  signals the tool.

### Inherited mode

- Ctrl-C, Ctrl-\ and Ctrl-Z come from the terminal straight to the tool, which
  shares heph's process group.
- heph forwards a signal sent to its own pid to the tool once. Such a signal comes
  from `kill <pid>`, `timeout 10 heph run …` or a CI runner that stops the job.
  heph forwards TERM, HUP, INT, QUIT, USR1, USR2 and WINCH, so `timeout` leaves no
  tool behind.
- A TERM, HUP or INT sent in this way is a cancel: heph exits `130` unless the
  tool then exits 0. Under `--raw`, heph exits as the tool did.
- There are two limits, because heph and the tool share the terminal's process
  group:
  - While heph is the terminal's foreground job, a `kill -INT`, `-QUIT` or
    `-HUP` sent to heph's pid from elsewhere is dropped. heph cannot tell it
    from the terminal's own signal, which has already reached the tool. TERM, USR1
    and USR2 always arrive.
  - A signal sent to the whole group (`kill -TERM -<pgid>`, `kill 0` from a
    script in it) reaches the tool directly *and* through heph, so it may
    arrive twice. The HUP of a terminal that closed may arrive twice too.

### Before the tool starts

Until the tool starts, heph is an ordinary run, while it builds dependencies and
while it lays out the closure:

- Ctrl-C, TERM and HUP cancel it (exit 130), and SIGQUIT writes its diagnostic
  dump. The same holds for `run` and for every command that can build under the
  progress view.
- TERM or HUP does not cancel the long-lived commands, `heph tool build-lsp` and
  `heph log -f`. They die of the signal.
- `nohup` starts heph with HUP ignored. HUP then stays ignored and cancels
  nothing.
- heph does not keep a signal sent in this phase for the tool.
- heph pauses the TUI before it lays out the closure, so a large closure prints
  nothing in that time. Ctrl-C still cancels it.

## What will it run?

`heph run --shell //web:dev -- --port 4000` opens a shell where the tool would
run. It has the same environment, and the arguments are the shell's positional
parameters. In the shell:

- `show` prints the command that `run` would execute, with the arguments quoted.
- `run` runs it. `run --port 5000` replaces the arguments for that call.
- `exit 3` leaves the shell. The shell is the tool, so heph exits 1 and prints
  `✗ //web:dev · exit status: 3`. After `exit 0`, heph exits 0.

The shell reads no system or personal bash config. So your aliases and prompt
setup are absent, and nothing in them can move the shell from where the tool would
run.

`--shell` always runs on heph's PTY, whatever the fds are. heph does not log or
redact its output, so `env` there shows your credentials. With no terminal, heph
does not switch to raw mode and does not stop itself. A driver that has a shell of
its own but offers no PTY is refused before anything builds. `--raw` with
`--shell` is refused too, also before anything builds:

```
`--raw` and `--shell` cannot be combined: `--raw` keeps heph off the terminal, and a shell needs heph's PTY; drop one of them
```

`heph inspect def //web:dev` shows `"runs_as": "exec, entrypoint (uncached)"`,
a line for people. A script or an agent reads `target_def.entrypoint` from the
same output instead: `{"accepts_args": true, "workdir": "caller"}`. It is absent
for a target that is not an entrypoint.

## Plugins

Any driver can declare an entrypoint. Its `parse` sets `TargetDef.entrypoint`.
Its ordinary `run` then follows the generic `RunOptions` that the engine sends:
the cwd, the base environment, the args, the caller's terminal and the relayed
signals.

A driver that can spawn on heph's PTY offers it with `Entrypoint::with_pty`.
Without that, a default run inherits, and `--shell` is refused if the driver has a
shell of its own. A driver with no shell of its own gets heph's, which runs on the
PTY.

A loaded plugin can declare an entrypoint only on a heph that has the protocol
feature `run.attached`. On another heph the target is refused.

A driver spawns its tool with `plugin_sdk::foreground` (`spawn_foreground`,
then `ForegroundChild::wait` or `wait_pty`). It passes the run's `Foreground`
on with `ForegroundCommand::with_foreground(&fg)`. The driver writes no code to
report the tool's exit:

- The wait tells heph that the tool has exited as soon as it reaps it. From then
  on, a signal no longer cancels the tool and does not change the exit status.
- In a loaded plugin, the SDK sends the event `EventRequest.Exited`, and heph
  marks the exit when it gets the event.
- A wait whose token was cancelled sends nothing. heph then marks the exit when
  the run returns.
