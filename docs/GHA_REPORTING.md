# Reporting to GitHub Actions

The `gh` plugin has a hook, `gha`, that reports a heph run to GitHub Actions. This doc is for maintainers of that hook.
The other parts of the plugin are in [plugins/gh.md](plugins/gh.md) and [GH_RELEASES.md](GH_RELEASES.md).

The code is in `crates/plugin-gh/src`:

| File | What it holds |
| --- | --- |
| `lib.rs` | the options, the hook, and the client that writes the PR comment |
| `tally.rs` | the `Tally`: the state that the hook keeps from the build events |
| `render.rs` | the markdown of the comment and of the job summary |
| `report.rs` | the annotations, the JSON documents and the step outputs |

## What is reported, and where

| Output | When | Condition |
| --- | --- | --- |
| PR comment | from the first event, then on a timer, and at the end | a PR, a token and `GITHUB_REPOSITORY` |
| `::error` annotations on stdout | at each of the first 10 root failures | `annotations` is on and `GITHUB_ACTIONS` is `true` |
| Job summary | once, at the end | `summaryPath` or `$GITHUB_STEP_SUMMARY` |
| JSON file | once, at the end | `jsonPath` |
| Step outputs | once, at the end | `$GITHUB_OUTPUT` |

The comment exists because GitHub shows a job summary only when the step ends. The comment is the live view.

The first event of any kind starts the reports. A command that sends the hook no event leaves no report at all.
Most commands that build nothing send none. A `heph query` that skips a broken package sends one, so it leaves a report.

The hook only reports. It does not change the build or its exit code.

## Options, and when the hook runs

The options are under the `hook:` key of the plugin's `options:`:

```yaml
options:
  hook:
    enable: true
    jsonPath: /tmp/heph.json
```

| Option | Default | Meaning |
| --- | --- | --- |
| `enable` | `false` | whether the hook reports |
| `refreshSecs` | `30` | seconds between two updates of the comment, at least 1 |
| `slowAfterSecs` | `30` | seconds that a target runs, or waits for a lock, before the comment lists it, at least 1 |
| `summaryPath` | `$GITHUB_STEP_SUMMARY` | the file that gets the summary |
| `jsonPath` | none | the file that gets the JSON document |
| `annotations` | `true` | whether root failures become annotations |
| `tokenEnv` | `GITHUB_TOKEN` | the name of the environment variable that holds the token |
| `commentKey` | the job and the runner | the key of the comment, see [How the comment is found](#how-the-comment-is-found) |

- Only `enable: true` turns the hook on. The environment never does, because a workspace can use the plugin for its other parts alone.
- The options are decoded on every run, also when the hook is off. An unknown key is an error at both levels.
- A bad option does not stop heph. A `ConfigErrorHook` takes the place of the hook and logs the error once.
- When the hook is off, the library still returns a hook, `OffHook`, that does nothing.
  The plugin's manifest lists the kinds of components, and they must not depend on the options.

## What the hook keeps

A CI run can have about 20,000 targets and 160,000 events. Two rules follow:

- **The hook keeps no detail for each finished target.** It keeps counters, counts per package, and lists with a limit.
  The exception is the set of targets that the command matched, which gives the progress.
- **No report has one row per target.** Each list has a limit. Most lists also show the total count.

`Tally::apply` handles each event. Its `match` names every kind of event, without a `_` arm.
A new kind is then a compile error there, and somebody decides whether to report it.

### Root failures and blocked targets

A root failure is a target, or a source file, that failed by itself. A blocked target failed only because a root failed.
One broken target can block thousands, so the reports list roots and only count the blocked targets.

The engine says which is which: `upstream_of` in the `ResultEnd` event names the root. Never read this from the error text.
An end with `duplicate` set closes the target and counts no failure. `FileFailed` is the root failure of a source file.

The `Tally` keeps the details of the first 10 roots (`ROOTS_KEPT`), in the order in which they arrive. It only counts further roots.
A target that was stopped, with `cancelled` set, is also reported as a failure.

### Counts

- `executed` and the cache counts are for the whole graph. The progress is for the matched targets only. Do not add them up.
- Cache counts come from `CacheOutcome` and `CacheHitRebuilt`, one count per target.
  The events of a cache tier are not counted, because a remote hit is a local miss first.
- The hit rate has no value when no target consulted the cache. The reports never show this as `0%`.
- The slowest targets are timed from `ExecuteStart`, so the wait for dependencies is not in the time.
  The time of a root failure starts when the target is requested, so that wait is in it.

### Logs of failed targets

A root holds a reference to its log, never the text. The hook reads the end of the log each time it renders a report.
If another run replaced the log, the report leaves the log out. When heph does not send the run's ID, the hook cannot tell, and it shows the log that is there.

An older heph sends the last lines of the log in the event itself. The hook then shows those lines.

## What each report shows

The comment and the summary answer different questions, so `render_live` and `render_final` are separate.

**The comment** says whether the build passes, whether it is stuck, and what failed:

- at most 5 root failures, above the counts. Each has its message, the end of its log and a `heph run` command
- the counts, a progress bar, the time of the update, and one line for all pending cache uploads
- at most 3 lock waits, 3 waits for resources, and 6 targets that run longest
- a warning about `--fail-fast` after a failure, and notes about scratch caches

The last update drops everything that describes work in progress. It is still the comment's view, not the summary.

**The summary** says what happened: the kept root failures, a table of counts, scratch caches, the 20 slowest targets, and the 15 packages with the most cache misses.
A slowest target took at least one second. When every target came from the cache, the visible summary is a heading and one line.
When the cache was consulted and no target hit it, a note says so. The note names `heph inspect hashin`, except under `--no-scratch`.

**An annotation** has one line of at most 400 characters: the exit status, the first line of the message and the last line of the log.
It has no `file=` and no `line=`, because heph does not know the place of an error in a target's sources.
Its title names the target, or the source file that failed.

### For programs

- **The JSON file** has the schema `heph.gha/1`. Field names never change within a schema version.
  `failures` holds only the kept roots, so at most 10. `targets.failed` counts all of them. `truncated` is always `false`.
  In `failures`, `addr` is always an address. `file` is set when a source file is the cause, and is then what to show.
- **The summary** ends with a smaller JSON document in a hidden `<!-- heph:json … -->` comment.
  It has the status, the counts and the addresses of root failures, in at most 2,048 bytes.
  To fit, it drops the oldest addresses and says how many. The PR comment has no JSON.
- **The step outputs** are `heph_status`, `heph_failed`, `heph_blocked`, `heph_executed`, `heph_cached`, `heph_elapsed_ms` and `heph_elapsed`.
  `heph_cache_hit_rate` and `heph_json_path` are there only when they have a value.

## How the comment is found

The comment starts with a hidden marker, `<!-- heph-gha:<key> -->`. The first update lists the PR's comments and takes the first one that contains the marker.
If there is none, the hook creates one.

The key is `GITHUB_JOB` plus the runner's OS and architecture, for example `test:Linux-X64`. Without a job, the command replaces the job.
`commentKey` replaces the whole key.

GitHub notifies people when a comment is created, not when it changes. So the hook creates the comment with a fixed sentence, then edits the status in.
Otherwise the notification would show a build that has just started.

The PR number comes from the event payload, or from `GITHUB_REF`. For a `merge_group` event it comes from the name of the queue's branch.

### Blocks and sections

```text
marker of the comment
block "Pull request CI"      run, tested commit
  section of `heph run //a`
  section of `heph run //b`
block "Merge queue"          run, tested branch and commit
  section of `heph run //a`
```

- A **block** belongs to one kind of run: the PR's CI, or the merge queue. It records the run and the attempt that wrote it.
- A **section** belongs to one heph command. Its key is a hash of the command label.
- Hidden markers delimit both. `parse_groups` reads them, and `assemble_body` writes the body again from the result.
- A body without blocks comes from an older heph. It is read as the block of the PR's CI.

The label is public. It shows only target selectors, `-e` expressions and plain words, because another argument can hold a secret.
A plain word after a flag without `=` is dropped too, because it can be the flag's value. Nothing after `--` is shown.

### Several jobs, steps and reruns

- **Steps of one job** share the comment. Each command updates its own section and keeps the others.
- **Jobs, and runners with another OS or architecture,** have separate comments.
- **A new run or attempt** drops the sections of its own block, and keeps the other block.
- **The PR's CI and its merge queue** can overlap. Before each update after the first, the hook reads the comment again and takes the other block from it.
  That read sends the last `ETag`, so GitHub can answer `304` when nothing changed.

GitHub cannot make an update conditional. If the other run writes between this read and the update, its write is lost until its next update.

## When the comment is updated

- A thread updates the comment at the first event, then every `refreshSecs`.
- A new root failure updates it at once, but at most every 10 seconds (`FLUSH_FLOOR`). A failure in between waits for the timer.
  So does every failure after the first 10, because the hook keeps no details of it.
- heph closes the hook when the command ends, and the hook then updates it a last time.

The update renders while it holds the lock of the comment. If it rendered first, a late timer update could replace the final status with "still running".

For a loaded plugin, heph puts the events in a queue without a limit, so the hook does not slow the build.
The update after a failure runs inside `on_event`. A slow GitHub therefore delays the events that follow, and the counts in the reports until then.

## Limits

| Limit | Value | Where |
| --- | --- | --- |
| Section of the comment | 8 KiB | `LIVE_SECTION_BUDGET` |
| Comment body, set by GitHub | 65,536 characters | `COMMENT_LIMIT` |
| Summary of one command | 900 KiB, below GitHub's 1 MiB | `SUMMARY_BUDGET` |
| Log of one failure | 2 KiB in the comment, 8 KiB in the summary, 256 KiB in the JSON file | `LIVE_LOG_BYTES`, `FINAL_LOG_BYTES`, `TAIL_MAX_BYTES` |
| Message of one failure | 200 characters in the comment and the summary | `MAX_MSG_CHARS` |
| Annotations | one per kept root, so 10 | `ROOTS_KEPT` |
| Listing of the PR's comments | 10 pages of 100 | `fetch_existing` |

A log also has at most 1,000 lines (`TAIL_LINES_CAP`).

A part that does not fit is left out, and the report says that it was cut. In the comment, a failure whose log does not fit is listed without the log.

**Nothing limits the whole comment.** The section limit leaves room for three commands in each block.
With more full sections than fit, GitHub refuses every update, and the comment keeps its last good body.

## When GitHub refuses a call

The hook logs a warning and goes on. The build never fails because of it. The next update tries its own calls again, but a command lists the comments only once. There is no backoff, and the hook does not read `Retry-After`.

| Failure | What happens |
| --- | --- |
| Listing the comments | the hook creates a new comment, so the PR can get a second one |
| Creating the comment | the next update tries to create it again |
| Reading the comment again | the update still goes out, with the last known copy of the other block |
| Updating the comment | the comment stays as it is until an update succeeds |
| The comment was deleted | every later update of this command fails, and no new comment is created |

A request has a timeout of 10 seconds. The last update has a budget of 10 seconds, but each write gets at least 2 seconds.
The budget starts only when the hook holds the lock of the comment. The wait for an update in progress comes before it.
heph waits at most 30 seconds for its hooks when a command ends (`HOOK_DRAIN_BUDGET` in `src/commands/bootstrap.rs`).

The summary, the JSON file and the step outputs come after the last update of the comment.
If GitHub hangs long enough to use the 30 seconds, heph exits without them.

## Traps

- **Two workflows with the same job name share a comment.** The key does not contain the workflow. Each run drops the sections of the other. The legs of a matrix that varies something other than the platform also share a comment, and overwrite each other's sections. Give each a different `commentKey`. heph expands no variable in it.
- **A run that skips broken packages can look green.** The hook ignores `SelectionIncomplete`. Without a root failure, `heph_status` is `ok`, although heph exits with an error.
- **Parallel heph commands in one job lose sections.** A command reads the other sections of its own block only once, at its first update.
- **The same command twice in a job has one section.** The later one replaces the earlier one. Commands that differ only in flags other than `-e`, or only after the first 120 characters of the label, also count as the same.
- **The summary is appended.** Other commands of the step write to the same file, so replacing it would delete their text.
- **Annotations go to stdout.** The runner reads them from the output of the step. A step that redirects heph's stdout to a file gets the annotations in that file.
- **Log text is untrusted.** `code_block` makes a fence that the log cannot close, and `escape_annotation` stops a log from starting another workflow command. Use them for every new place that shows a log.
- **A log can end its own section** if it contains the exact closing marker of that section. `parse_groups` ignores other markers inside a section.
- **heph and the plugin can differ in age.** An event that the plugin does not know arrives as `Unknown` or not at all, and must not be an error.

## Tests

- `comment_tests.rs` runs the comment client against a local fake of GitHub. Build a client from a `CommentConfig` there, never from the environment: in CI that could write to the real PR.
- `linked_tests.rs` checks that the hook writes the same report when it is called directly and as a loaded plugin.
- `cargo test -p plugin-gh preview -- --ignored --nocapture` prints the comment and the summary, to check them by eye.
- `crates/bin-e2e/tests/plugin_dylib.rs` loads the shipped library, with the hook on and off.
