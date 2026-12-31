# Telemetry

heph reports anonymous, coarse usage data to PostHog (EU region) to guide its
development. It is **on by default**, and either of two opt-outs (below) switches
it off. This page covers what is sent, when, how to see what is pending, and
how to turn it off.

## What is collected

heph sends one event per command (`cli_command`), and nothing else. It carries:

- **The command's shape**:
  - the subcommand path (`run`, `inspect deps`, …);
  - the *names* of the flags that were set, never their values;
  - whether the selector was an address or a label + package matcher, never the
    address or label itself;
  - success, a coarse failure class (`cancelled`, `target_failure`, `error`), and
    wall time.
- **Aggregate counters for the run**:
  - targets resolved, and local and remote cache hits/misses/writes;
  - executes and their approximate p99 time;
  - artifact counts and sizes;
  - approval prompts, and sandbox shells entered;
  - how many sandboxes used each backend, and cache spills;
  - the size of a whole-graph query, and the shape of a `-e` query (node counts,
    never the expression);
  - whether the TUI was used.
- **The environment**:
  - OS and version, CPU architecture, heph version, and whether it looks like CI;
  - how many config profiles are layered, and the enabled plugin *type* names;
  - how many remote caches are configured (`remote_cache_count`), and of which
    kind (`remote_cache_backends`: `s3`, `gcs`, …, never the URI).
- **Two identifiers, neither personal**:
  - a random per-install UUID (`~/.config/heph/telemetry-id`), derived from
    nothing. On CI runners it is the constant `ci`.
  - a repo fingerprint: a one-way hash of the git root commit. It groups events
    by project without naming the project.

The kind of a remote cache is one of these:

- `http`, `file` and `memory` are heph's own.
- A cache that a plugin serves has the label that the plugin's backend declares:
  `s3` from `aws`, `gcs` from `gcp`, `azure` from `azure`. So the set of values is
  open: a new plugin brings its own label, chosen by its author.
- A cache no registered backend serves is `other`. That includes a cache that a
  lenient command left out because its plugin is not configured. For example, an
  `s3://` cache without the `aws` plugin reports `other`, not `s3`.

heph never sends target addresses, labels, file paths, flag values, user names or
host names. It sends no IP-derived location (GeoIP is disabled) and no person
profile (every event is personless).

## When it is sent

A command never waits on the network. At exit it appends its event to a local
spool and returns. The spool is `$XDG_CONFIG_HOME/heph/telemetry-spool.db`, or
`~/.config/heph/telemetry-spool.db`. It holds at most 200 events; past that, heph
drops the oldest.

A flush is **due** when all of these hold:

- something is spooled;
- no flusher was started in the last **60 seconds**;
- the oldest event is **5 minutes** old, or **50** events are waiting.

The command that finds a flush due starts a detached background process and does
not wait for it:

```
heph __telemetry-flush /path/to/the/workspace
```

That is the line you may see in `ps`. The path is the workspace of the command
that started the flusher. The flusher checks the config of that workspace again
for an opt-out before it sends. It runs in its own session, with its input and
output on `/dev/null` and its working directory at `/`.

The flusher sends the spool in batches of 50, deletes exactly the events that
PostHog settled, and exits. PostHog answers with a verdict per event:

- The flusher deletes an event that PostHog persisted, or refused for good (an
  invalid event, a quota).
- An event that PostHog asked to retry, or left out of its answer, stays spooled
  for the next flush.

The flusher stops sending after **30 seconds**, and what is unsent stays spooled
for the next one. A watchdog ends the process at 35 seconds, whatever it is
doing. Only one flusher runs at a time. A flusher that cannot reach PostHog leaves
the spool due. The 60-second minimum then limits an offline machine to one
attempt per minute, instead of one per command.

**On CI the flush is synchronous**: every command sends at exit, waiting up to
**10 seconds** in total. A CI runner kills background processes with the job and
deletes its spool with the machine, so a detached flusher would lose the data.

This has two consequences:

- **Short-lived containers can lose up to 5 minutes of events.** A container can
  run a few heph commands and be destroyed before a flush is due. Its spool is
  then destroyed too. Nothing is sent late from elsewhere; those events are gone.
- **A container whose PID 1 does not reap children keeps a zombie.** The flusher
  outlives the command that started it, so PID 1 becomes its parent when that
  command exits.
  - An init that reaps (`tini`, `dumb-init`, `docker run --init`, systemd) removes
    the flusher's entry when the flusher exits.
  - A PID 1 that never calls `wait` leaves a `<defunct>` entry until the container
    exits. Examples are a bare shell script, or an application not written as an
    init. The entry holds no memory or files, only a process-table slot.

## Opting out

Either switch turns telemetry off:

- **The environment**: `HEPH_DISABLE_TELEMETRY` set to anything, for one shell,
  one machine, or a CI job.
- **The workspace config**: in `.hephconfig`

  ```yaml
  telemetry:
    enabled: false
  ```

With telemetry off, a command records nothing.

**Opting out sends what was already spooled, once, then deletes the spool.**
Those events were recorded while telemetry was on, so heph sends them instead of
dropping them. Either switch does it the same way. The first command that runs
with telemetry off and finds a spool starts `heph __telemetry-flush --opt-out` in
the background and does not wait for it.

That flusher has the same limits as any other: it stops sending after 30
seconds, and its watchdog ends it at 35. On CI the command itself sends, within
the same 10-second limit. There is exactly **one attempt**. After it, heph deletes
`telemetry-spool.db` and its `-wal`/`-shm` files, whether the send worked or not.
Nothing is kept for a retry, and nothing is sent again later. heph deletes a spool
with no events in it without sending.

A flusher that was already running when you opted out checks again before
sending (`HEPH_DISABLE_TELEMETRY`, or the config opt-out of its workspace). It
then behaves the same way: one send, then it deletes the spool. The spool is
machine-wide. So opting out in one workspace also sends, and then removes, events
that another workspace had spooled. `HEPH_TELEMETRY_ENDPOINT` applies to this
final send as to any other.

To drop the spool without sending it, delete it by hand before your next heph
command:

```
rm -f ~/.config/heph/telemetry-spool.db*
```

The directory is `$XDG_CONFIG_HOME/heph/` if you set `XDG_CONFIG_HOME`. If you
delete `telemetry-id` as well, the next event comes from a new, unrelated install
id.

## Seeing what is pending

`heph tool telemetry status` prints:

- whether telemetry is on, and which switch turned it off;
- the endpoint and the spool path;
- how many events are pending, and how old the oldest is;
- how the last flush went, and when the next one is due.

If telemetry is off and events are still pending from before, it also
says that heph will send them once as the command exits, and will then delete the
spool.

`heph tool telemetry status --json` prints the same as one JSON object;
`--fields` picks keys and `--jq` filters it. Its keys follow heph's output
stability rule (`docs/JSON_OUTPUT.md`): a key may be added, never renamed or
removed, and never changes type. Times are milliseconds since the Unix epoch, and
ages are milliseconds.

| Key | Type | Meaning |
|---|---|---|
| `enabled` | bool | Whether this process records and sends events |
| `disabled_by` | array of `"env"` / `"config"` | Every opt-out in force; empty when enabled |
| `ci` | bool | Whether this looks like a CI runner |
| `flush_mode` | `"detached"` / `"synchronous"` / `"off"` | How events are delivered: a background flusher, every command at exit (CI), or not at all |
| `endpoint` | string | Where events are sent |
| `endpoint_overridden` | bool | Whether `HEPH_TELEMETRY_ENDPOINT` is set |
| `endpoint_error` | string or null | Why that override was rejected (nothing is sent then) |
| `spool_path` | string or null | The spool file; null with neither `HOME` nor `XDG_CONFIG_HOME` |
| `pending_events` | integer | Events waiting to be sent |
| `oldest_event_ms` | integer or null | When the oldest pending event was recorded |
| `oldest_event_age_ms` | integer or null | Its age |
| `last_flush_ms` | integer or null | When the last flush finished |
| `last_flush_ok` | bool or null | Whether it sent everything; null before the first |
| `last_flush_error` | string or null | Why it failed |
| `last_flusher_spawn_ms` | integer or null | When a command last started a flusher |
| `next_flush_due_ms` | integer or null | When the next command will start a flusher if nothing more is spooled; at or before `now_ms` means the next command does. Null with nothing pending, on CI, and when disabled |
| `now_ms` | integer | The clock the rest was computed against |

## The endpoint override (for tests and benchmarks)

`HEPH_TELEMETRY_ENDPOINT` points the flush at another ingestion URL instead of
PostHog. With it, heph's own tests and benchmarks run the real send path against
a local server and never reach production.

It accepts **loopback URLs only**: `http://` or `https://` with host
`127.0.0.1` (any `127.x.y.z`), `[::1]` or `localhost`, any port and path. heph
posts the same PostHog capture request to `<url>/i/v1/analytics/events`, and
reads the same per-event verdicts back. The override cannot redirect your events
off the machine.

Any other value (empty, malformed, another host) disables sending entirely. The
flush fails and records why, visible in `status`. heph does not send to PostHog
instead, because whoever set the value meant events not to go there. `heph tool
telemetry status` shows the override and any rejection.
