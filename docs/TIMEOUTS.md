# Target timeouts

A target can say how long its run may take. When that time is over, heph stops the run
and fails the target.

```python
target(
    name = "integration",
    driver = "bash",
    run = "./run-integration-tests.sh",
    timeout = "10m",
)
```

`timeout` is a duration string (`"90s"`, `"10m"`, `"1h30m"`) or a whole
number of seconds (`600`). It must be above zero; leave it out for no limit.
Anything else (`"0s"`, `"soon"`, `1.5`, a `${read://…}` reference) fails the
driver's parse, and the error names the target.

## What happens at the timeout

The **engine** enforces the timeout, around the driver's `run`. The driver only moves
the declaration onto the def (`TargetDef.timeout`). So a driver cannot opt out
by ignoring it:

1. At the timeout the engine cancels the run's own cancellation token, and the
   driver's cancellation path runs. `exec`/`bash` first send `SIGINT` to the run's
   process group. They send `SIGKILL` to the group once the command has exited, or
   after a grace of 2s if it has not.
   - Anything still in the command's process group is killed too, even a process
     that ignores `SIGINT` (as a shell's `&` job does).
   - A process that left the group is not killed: a tool that calls
     `setsid` or daemonizes, or a job started under `set -m`.
   - The same holds for a target under a session runner (`docs/EXEC_RUNNERS.md`).
     The runner's agent kills what is left of the target's group once the target
     exits.
2. The run has a grace period (10s) to return. If it does not, the engine stops
   waiting and drops it.
3. Either way the target fails:

   ```
   //p:integration timed out after 10m (its timeout)
   ```

   The message shows the limit exactly as declared (`hcore::units::format_duration`).
   If the run did not return within the grace period of step 2, the message also has
   `; the run did not stop within 10s of being cancelled and was
   abandoned, so its process may still be running`.

`heph inspect def` prints the limit as `target_def.timeout_ms`, for example with
`--jq '.target_def.timeout_ms'`. That output is a debugging view, and its shape
follows the engine.

A timeout is a **failure**, not a cancellation:

- The failure box shows the end of the log.
- The failure slot keeps the log and `failure_out`.
- `--fail-fast` reacts to it.
- Nothing is cached, so the next build runs the target again.

A cancellation gets no failure slot. When `--fail-fast` or Ctrl-C cancelled the
request, heph treats a run's error as that cancellation, unless the error is a
timeout. So a real failure that happens at the same time as the cancel gets no slot
either.

A program tells a timeout from any other failure by the `ResultEnd` event's
`timed_out` field (`{timeout_ms, abandoned}`), not by reading `error`. The field is
unset for every other outcome, and when it comes from a host older than timeouts.

A cache hit shows nothing, because nothing ran. The timeout is per target only: there
is no default for the whole workspace.

## What the clock covers

The clock covers the target's own process, from the moment it is spawned until it exits.
Nothing that heph does for the target counts:

- the wait for admission (`resources`);
- building dependencies;
- staging the inputs into the sandbox;
- mounting scratch caches;
- presenting credentials;
- preparing the runner;
- collecting the outputs once the process has exited.

So a target does not use up its timeout while it waits behind others, or while heph
stages a large tree for it.

Under a runner the spawned process is the runner's wrapper (`docs/EXEC_RUNNERS.md`).
So the clock covers whatever that wrapper does before it starts the target's command.
It does not cover what heph does to prepare the runner before the spawn.

The driver marks the two moments. It declares that it does so
(`Driver::arms_run_clock`), starts the run's `RunClock` right after the spawn,
and stops it when the process exits.

- `exec` and `bash` do this.
- A driver that does not is timed over its whole `run`, preparation and collection
  included.
- A loaded plugin's driver can arm the clock too: both moments cross the plugin
  protocol.
- A driver that arms the clock and never starts it (its spawn failed) is never
  timed out. The run returns with its own error.

Heph's own staging and collection stop within one chunk once the run is
cancelled, so they never use up the grace period. Only the driver's process can.
Leftover jobs of an abandoned run stop as soon as the engine drops the run. Each
output tar is written under a name unique to its run, so a leftover job cannot
overwrite a later run's artifact.

The sandbox of an abandoned run is **not removed**, although a failed sandbox
otherwise is (see [FAILURE_OUTPUTS.md](FAILURE_OUTPUTS.md)). The run's process may
still write to the tree. A removal at the same time can neither
finish nor count as done.

- The tree stays on disk, and the target's next run reclaims it.
- heph releases the tree's `sandbox` slot at once.
- The failure box says `sandbox: left (run abandoned after timeout)`.
- The exception is a target whose outputs are credential material: its
  sandbox is removed even if a process still writes to it.

`--shell` is never timed, because a person is at the prompt. An entrypoint
(`heph run //x`) is held to its `timeout` like a build, and a timed-out
entrypoint exits 1, as any failure does. On the caller's terminal (inherited stdio,
not a PTY) the tool shares heph's process group, so heph kills only its direct child.
A process that the tool forked can outlive it.

## Never hashed

The timeout reaches no def hash, input hash or cache key, because a limit does not
change what a run that finishes within it produces. So adding, changing or
removing a timeout never rebuilds anything.

That holds only while the run cannot see its limit. A driver must not expose the
timeout to the run (argv, env, a file). Otherwise the run's outputs can depend on a
value that no hash covers.

## Which drivers accept it

`exec` and `bash` accept it. Every other in-tree driver refuses `timeout` as an unknown
attribute at parse, so a declaration is never silently ignored. That holds for
drivers whose spec is built on the `Spec` derive, which refuses unknown keys.

To accept it, a driver carries a `timeout: Option<hplugin::driver::Timeout>` field on
its spec and moves it onto `TargetDef.timeout`. It must not fold the timeout into its
own def or hash. A cdylib driver can do the same: the engine enforces its timeout
exactly like an in-process driver's.

A cdylib driver's timeout crosses the plugin protocol as `TargetDef.timeout_ms`.
Cancelling a timed-out run stops that run alone, since a cancel belongs to one
call. A cancelled request still stops every run.

The run's token says why it was cancelled. The engine cancels a timed-out
run's token as timed out (`Cancellable::timed_out`), and heph sends the
plugin a cancel with the reason `TIMEOUT` (`proto/protocol/cancel.proto`). So
the plugin's token reads the same. That is how the managed layer keeps the
`failure_out` of a timed-out run, and nothing of a cancelled run.
