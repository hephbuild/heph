# Outputs from failed targets

> **Where did my traces go?** `heph inspect failure <addr>` prints where the
> target's last failure kept its log, its `failure_out` files and its fixes.
> An agent or a script does it in two steps: after `heph run` exits non-zero,
> call `heph inspect failure --json <addr>` and read the paths from the JSON.

A failing target can leave behind what a person needs to fix it. Two options of
the `exec`/`bash` drivers cover the two cases:

- **`failure_out`** keeps diagnostics that only a failed run produces, such as
  Playwright traces and screenshots or a junit report.
- **`codegen = "in_place"`** writes a fixer's fixes back even when it
  exits non-zero, such as `eslint --fix` with unfixable errors left. The target
  still fails.

```python
target(
    name = "e2e",
    driver = "bash",
    run = "npx playwright test",
    failure_out = {"report": ["test-results/", "playwright-report/"]},
)

target(
    name = "lint_fix",
    driver = "bash",
    codegen = "in_place",  # fixes are written back even when eslint exits 1
    deps = {"src": ["//@heph/introspect:outputs"]},
    out = "*.ts",
    run = "eslint --fix $SRC_SRC",
)
```

Neither option reaches any hash. See [Hashing](#hashing) below.

## The failure slot

Every failed target has a slot: `<home>/failures/<addr-key>/`, which
is `.heph/failures/<addr-key>/` by default. `<addr-key>` is the address made
safe for a file name, followed by a digest. A slot can hold:

| Part | What | Written when |
| --- | --- | --- |
| `manifest.json` | What the slot is for, the revision, when it failed, the fill's id | Always, last: a slot is complete exactly when it exists |
| `log.txt` | The run's full process log | The run had a log, an empty one included (never for credential material) |
| `out/` | The `failure_out` matches | The run exited non-zero and a declared path matched |
| `fixes.txt` | Every path an `in_place` write-back changed, one per line | Fixes were written back on failure |
| `diagnostic.json` | The failure's record: its diagnostic, causes, exit, path | Every recorded failure (never for credential material) |

There is one slot per address (per variant). It has no history:

- The next failure of the same address replaces the whole slot atomically.
- The slot is cleared when the target next resolves, on a cache hit or when
  its next run starts. A passing run therefore leaves no slot behind.
- `heph tool gc --failure-max-age-days N` drops old slots, 7 days by default.

### The manifest and the diagnostic

The manifest says what the slot is for in a typed field, `slot_for`, written
when the slot is made:

- `{"kind": "target", "package", "name", "args"}` for a target. These are the
  address's fields, the variant's arguments included.
- `{"kind": "file", "path"}` for a source file.

Every reader (`heph inspect failure`, `heph log`, a run's clear, `heph tool gc`) tells
the two apart by `kind` alone. Nothing reads it from the directory name or from any text.

The manifest is versioned, and this shape is `"version": 2`. A reader takes
a manifest of its own version only. Any other version reads as no slot, by
the number alone: the reader never looks at the manifest's other fields.

- **Upgrading.** An older heph wrote version 1, which named the slot by an
  `addr` string. `heph inspect failure` and `heph log` do not show a failure it
  recorded. Its slot is still:
  - cleared when its target next resolves;
  - replaced by that target's next failure;
  - removed by `heph tool gc` as litter once its directory is a minute old, whatever
    `--failure-max-age-days` says.
- **Downgrading.** A heph that reads version 1 also reads a version-2 manifest as
  no slot. It shows none of the newer failures, and clears or replaces a
  target's slot as above. Its gc removes every version-2 slot as litter.
  Nothing fails.

Each fill of a slot creates a **fill id** (a uuid) and writes it into the
manifest. A failure's record names its log by that id. So a reader with an
older record can tell that a newer failed run has filled the slot since
(`log replaced by a newer failed run`), or that the slot was cleared (`log cleared (…);
re-run to regenerate`). It never shows the newer run's log as the older one's. An
older heph writes no fill id. When it has filled a slot since, a record that names a fill
id reads that slot as replaced.

`hashin`, the run's revision, is `null` for a failure before the run (which has
none) and for an invocation (never hashed).

heph writes the record of every failure the request records (each culprit's, once)
into the culprit's slot as `diagnostic.json`:

- It is versioned (`"version": 1`) and names the fill it belongs to. A reader ignores
  one of a version it does not know, or of another fill.
- It is the record as compacted for the report: scrubbed of credential values and
  within the same caps. It leaves out the log reference and what the failure left
  behind, because those are the slot's own files.
- It is written in the background once the failure is recorded, and `heph run`
  does not exit before it is on disk. A fill or a clear of the same slot waits for
  it.

**A failure before the run** keeps a slot too: no log, no `out/`, a manifest
with no revision, and `diagnostic.json`. That covers:

- a def that does not parse;
- a missing dependency;
- a run that failed and kept nothing;
- a source file that did not evaluate. This is a file its provider reported, such as the
  buildfile provider's `d/BUILD`.

A file's slot is keyed by the file, not by a target:
`<home>/failures/file_<path>-<digest>/`. Its manifest's `slot_for`
is `{"kind": "file", "path": "<path>"}` (workspace-relative), and it lists the packages
whose targets were reached through the file. It is cleared when a target of any package
it lists next resolves, as a target's own slot is. The file has then evaluated again, so
`heph inspect failure` and `heph log` stop showing the old failure. Until
then, `heph tool gc` keeps the slot while the file exists. It drops the slot once the
file is gone or the slot is older than the max age.

**Credential material gets no `diagnostic.json`.** A target whose outputs are
credential material keeps no log on disk, and its slot gets no record either.
There is one exception. A material target that fails before it runs has no
slot that says it is material, so it gets a slot with only
`diagnostic.json`. That record went through the same scrub as the report.

A run that wrote nothing keeps no `log.txt`. The log's length in
bytes (0) decides that, never its text.

- Its slot is still filled with the manifest and `diagnostic.json`, so an older run's log
  is never read as this one's. For credential material, which would get neither of
  those, no slot is filled.
- Nothing points at a log: there is no `full log:` or `log:` row, and `--json` has `null`.
- The manifest says so in the typed field `wrote_nothing`. That field makes a slot with
  no other file in it complete. So the slot reads as soon as the
  run ends, before its `diagnostic.json` is written, and even if that write never
  happens.

`log.txt` is the engine's own copy of the run's output. A plugin streams its
output into the engine's live run log (`<home>/runs/<id>/<n>.log`, see
`docs/SESSIONS.md`), and heph scrubs it of credential values as it arrives. When the run
fails, the engine copies that file into the slot through its open descriptor and then
unlinks it.

A plugin built before log streaming returns a log file instead. The
engine imports it, scrubbed the same way, if it is a regular file inside
the run's sandbox. The returned file replaces anything streamed.

A non-interactive run (CI, a pipe) prints a root failure's box the moment
it fails. The box has the last `--log-lines` lines of the log, then where each part
is. It is the box of the failure's record, the same one the end of the run would draw.
heph writes it to stderr as one write, so no other line can appear inside it:

```
✗ //web:e2e · exit status 1
    ╭─[log · 43 lines]
    │ … 42 earlier lines
 43 │ 3 failed, 41 passed
    ╰────
  full log: /ws/.heph/failures/web_e2e-…/log.txt
  outputs: /ws/.heph/failures/web_e2e-…/out
  log: heph log //web:e2e
```

The end of the run does not say it again. A failure can print no box as
it fails, because it never reached its run, such as a dependency that does
not exist. It gets the failure box at the end instead, with the same rows:

```
✗ //web:e2e
  //web:e2e depends on //web:nope, which no provider defines (`deps`, declared at web/BUILD:3:10)
  log: none kept
```

A box also frames the end of the log, when there is one. Control bytes in it are shown
escaped (`\u{202e}`), and the terminal never acts on them. The same holds for the Unicode
format characters that reorder or hide text (bidi controls and marks, `U+2028`,
`U+2029`, `U+FEFF`). A target whose output already reached
the terminal gets `(output not shown here: N lines · heph log <addr>)` in place
of the end of its log. If heph cannot open its log, the box shows the end of the log
after all.

Either way the last row says how to read the log:

- When heph can open a log for the target, the row is the command that prints the log
  without naming where it is. The log can be on disk or not: a remote hit's log, which
  heph would fetch, counts too.
- When heph cannot, the row is `log: none kept`, followed by why
  when heph knows. For example, a target whose outputs are material keeps no log on disk.
  It gets `log: none kept (credential material)`, both in the box printed as it failed
  and in the report.
- A log whose slot is gone reads `log cleared (a later
  run, gc or clean removed it); re-run to regenerate`.

An interactive run prints the failure report instead: one block per root failure. It
names no path inside heph's home. Each block ends with the same answer, as `full log:
heph log <addr>` or `full log: none kept`.

**A failure whose output streamed to the terminal gets no box.** heph can lend its
terminal to a target's process. When the process fails there, heph
prints one line right after that output, `✗ //t · exit status 1 · heph log
//t`. That line is all it says: there is no box as it fails and none at the end. The
end of the log is not repeated, since the user just saw it. `--json` and
`heph inspect failure` still carry its record (`streamed: true`). A failure
after such a run (storing its outputs, for example) is not the process's own. It
gets its box, with the pointer in place of the log.

What fails after the process's exit gets lines of its own that name it. It
never brings the box back, because the streamed line was printed before it.
These lines come at the end of the run, where a box would have been:

```
✗ //t · failure_out not kept: <why>
  this run's failure_out is lost; its log: heph log //t
✗ //t · fixes written, target still failed (re-run to verify; codegen = "in_place_on_success" opts out):
    web/a.ts
  restore with (…):
    git -C /ws --literal-pathspecs checkout -- web/a.ts
✗ //t · fixes not written: an in_place source changed while the target ran; nothing was written, re-run
  web/a.ts changed while //t ran
✗ //t · fixes not written: the write failed: <the write's error>
✗ //t · sandbox: /ws/.heph/sandbox/p/__target_t (kept)
✗ //t · kept: report/ (1 file) · heph inspect failure //t
```

- `sandbox:` and `kept:` say what the run kept, after what failed. Each comes
  from its typed field on the record.
  - `sandbox:` is the sandbox under `--keep-failed-sandboxes`, named as in the box's
    `sandbox:` row.
  - `kept:` is the kept `failure_out` matches, named as in the box's `outputs:` row (the
    slot's `out/` instead of the command in a CI log).
- `failure_out not kept` means that heph could not keep the `failure_out` matches. This
  run's matches are gone, and its log is the record of what happened. An error while heph
  keeps files never hides the failure itself.
- `fixes written` or `fixes not written` is an `in_place` run's write-back on
  failure.
  - A refusal (a source that changed, or a file that another target built) has
    its details under its reason.
  - A write that failed is told on the line itself, as `the write failed: <its
    error>`. The error's first line goes on the line, and any further lines
    go under it.

A failure gets lines or a box by these rules:

- **Lines only** (`told_after_exit` on the record): the process failed while
  its output streamed, and then at least one of these happened:
  - its `failure_out` was not kept;
  - its write-back wrote fixes, or says why it wrote none;
  - it kept `failure_out` matches or its sandbox.
- **Nothing more** (`told_in_full`): the process failed while its output
  streamed, and nothing failed or was kept after its exit. The streamed
  line said everything.
- **A box**: everything else. That covers a failure that did
  not stream, and a failure of heph's own after a streamed run, such as
  storing its outputs in the cache.

A box says the same facts in rows of its own, after `outputs:` and before
`log:`. That holds whether its message is the driver's diagnostic or the exit status:

```
✗ //t · exit status 1
  go vet found 2 issues
  failure_out not kept: <why>
  fixes not written: the write failed: <the write's error>
  log: heph log //t
```

A refusal has its details under its reason, indented by four spaces, as in the lines
above. The failure's message never holds either fact, with or without a diagnostic.
They are in fields of their own on the record, and each renderer
says each one once. A failure past the report's cap gets one line, which
names them from those fields after its message: `✗ //t · exit status 1 ·
failure_out not kept · fixes not written`.

The reason and the error are heph's text about the failure. They are in the failure's
record, in the session's events and records, and in `--json`:

- **Kept as a chain.** Each error is a list of frames, one per error, outermost first,
  like every other error that crosses the plugin protocol. A renderer joins the frames
  with `: `, as `{e:#}` prints a chain, only to print them.
- **Scrubbed first.** heph scrubs the frames of the request's secrets, one by one.
- **Then cut.** Each fact keeps at most its outermost and innermost 8 frames, with one
  frame between them that says how many were left out. It also keeps at most 512 bytes in
  all, as a box's cause does. When its frames come to more, each is cut to an equal share.
- **Escaped.** Control bytes are shown escaped when printed.

`heph run --json`'s `failure` and `heph inspect failure --json` carry them, from the
record's fields. `not_kept` is the frames of the `failure_out` error. `fixes_not_written`
is `{"cause", "detail"}`, with `cause` named as below (`unknown` when the
record has none) and `detail` the error's frames. The `error` and
`message` of both commands never say them. Nothing about them reaches a hash.

In those events and records, the write-back's `fixes` object is
`{"kind": "not_written", "reason", "detail", "cause"}` when nothing was
written:

- `detail` is a list of frames.
- `cause` is the typed reason: `signal`, `high_exit`, `moved_source`,
  `built_file`, `frozen` or `write_failed`. heph chooses the line `the write failed: <its error>`
  by `cause`, never by the words of the reason.
- `detail` and `cause` are left out when absent. A record written before `cause` existed
  has none. A cause from a newer heph that this one does not know reads as `unknown`. Both
  get the reason as written, with the detail under it.

For a loaded plugin's driver, heph itself collects `failure_out` and writes the
fixes back. It goes by the exit status that the plugin answers with (`RunFailure.exit`
in `proto/protocol/run.proto`). So its failure gets the same lines as a builtin
driver's.

Neither fact is ever one of a diagnostic's causes, wherever it is in the
chain. A box's `- ` cause rows and `--json`'s `causes` leave it out, since
its own line or row tells it.

A script that reads either shape can rely on the order of the rows and on their
labels (`full log:`, `outputs:`, `took down:`, `fixes written:`, …), which
are stable. The whitespace is not. A report pads its labels so that they line up
with each other. So the indentation and the gap after a label change with
the rows a failure prints. Match a label with its colon and trim what
follows it. For a script the `--json` fields are better: `docs/JSON_OUTPUT.md` maps each
line onto its field.

**Migrating a CI log scraper.** An older heph printed a failure through its log
at ERROR level, so its line read `ERROR ✗ //b:x`. This version writes the box
itself, and the line starts with `✗`. A scraper that matches `^ERROR` finds
nothing: match `^✗ ` for a failure's first line, or read `heph run --json`.

### The failed sandbox

The slot stays after a failure, but the sandbox the run failed in does not.
Once the slot is filled (and an `in_place` write-back is done), heph removes the sandbox,
like a passing run's, and the box says nothing of it.

To keep the sandbox on disk for inspection, rerun with `--keep-failed-sandboxes`. It then
stays until the target's next run, and it is outside the `sandbox` pool's cap
(see [RESOURCES.md](RESOURCES.md)). A target whose outputs are credential
material has its failed sandbox removed even under the flag.

The box's `sandbox:` line, after `full log:`, appears only when something unusual happens
to the sandbox:

| Line | When |
|---|---|
| `sandbox: <path> (kept)` | under `--keep-failed-sandboxes` |
| `sandbox: removed (credential material)` | material, under the flag |
| `sandbox: left (run abandoned after timeout)` | the run did not stop within its timeout's grace period (see [TIMEOUTS.md](TIMEOUTS.md)) |

There is no line in these cases:

- the default removal;
- a run that had no sandbox (a plain driver such as `template` or `fs`, or a failure
  before the driver ran);
- material without the flag.

`heph inspect failure` (and its `--json`) never reports the
sandbox: it reads the slot, and the sandbox is not part of it.

The slot's fill itself can fail (an unwritable failures directory, a log
outside the sandbox). Then the box shows the end of the log that heph has in memory. The
full log is gone with the sandbox, unless `--keep-failed-sandboxes` kept it.

## `failure_out`

`failure_out` has the same shape as `out`: a string, a list, or a dict of group
to list. Paths are relative to the package and may be globs. Groups only name
the paths in the BUILD file; the slot does not split by group.

- **Collected only on a failed run.** The run's process must have exited
  non-zero, including on a signal or a `timeout`. A passing run
  collects nothing and pays nothing: there is no stat of the failure paths. Nothing is
  collected in these cases either:
  - after a failure on heph's side that left no exit (sandbox preparation, credentials,
    the runner);
  - after a cancellation (fail-fast, Ctrl-C);
  - under `--shell`.
- **Layout mirrors the workspace.** A match is written to
  `out/<workspace-relative path>`, so relative links inside a report still
  work:
  `npx playwright show-report .heph/failures/<addr-key>/out/web/playwright-report`.
- **A path that matches nothing is skipped**, not an error. Playwright writes
  `test-results/` only for some failures.
- **Symlinks do not leave the sandbox.** heph does not follow a symlink that points
  outside the sandbox, as for the log. One inside it is kept as the file it points
  to. It is kept as the whole directory when the link is the declared path or a glob
  match itself.
- **Globs are bounded.** A `failure_out` glob walks from its literal prefix,
  never through a linked directory, and only as deep as the pattern can match.
  `*.txt` reads the package directory, not every input staged below it. This is
  the `failure_out` walk only. The `in_place` fixes written back on failure are
  walked as a passing run's outputs are. That output glob refuses a
  linked directory outside the stage (<https://github.com/hephbuild/heph/pull/566>).
- **Packed, then unpacked: never linked.** The packer that packs outputs also packs the
  matches into a tar in the sandbox (`heph-collect-artifacts/failureout-*.tar`). The
  engine unpacks the tar into the slot and deletes it.
  - Only file members are unpacked, never a link, and only at a plain relative path.
  - Every file in the slot is a new inode, never a hardlink or a move. So
    editing a file in the slot cannot change an input staged for another run.
  - A tar holds files. So an empty directory is not kept, and neither is a file
    whose name is not UTF-8.
- **Refused paths.** heph refuses these when it parses the BUILD file, and the
  error names the path:
  - a path with a `..` segment;
  - an absolute path;
  - the package root itself: `.`, an empty path, or a pattern of nothing but
    `*` and `**` (such as `**` or `./**/*`). Name what to keep instead, such
    as `test-results/`.

  An entrypoint accepts `failure_out` only with `workdir = "sandbox"`
  ([Entrypoints](#entrypoints)).
- **Never written into the tree.** The write-back on failure leaves out a `failure_out`
  path that is inside an `in_place` output. The path is written only to the slot's `out/`.
- **No size cap.** A test suite that records video can fill the slot with
  gigabytes. Declare what you need.

### Uploading from CI

heph uploads nothing. A CI step uploads the slots itself, for example:

```yaml
- uses: actions/upload-artifact@v4
  if: failure()
  with:
    name: heph-failures
    path: .heph/failures/*/out/**
```

The glob assumes the default `<home>`, `.heph`. To upload one target's
failure wherever `<home>` is, read the path from `heph inspect failure`'s
JSON. `--jq` filters it in heph, so the runner needs no `jq`. A string result
prints unquoted, and `empty` prints nothing when the part (or the whole
failure) is `null`:

```yaml
- id: e2e_failure
  if: failure()
  run: echo "out=$(heph inspect failure //web:e2e --jq '.out // empty')" >> "$GITHUB_OUTPUT"
- uses: actions/upload-artifact@v4
  if: failure() && steps.e2e_failure.outputs.out != ''
  with:
    name: e2e-failure
    path: ${{ steps.e2e_failure.outputs.out }}
```

No command lists every recorded failure. Ask per target, or glob the slots.

### Credential material

heph does not filter `failure_out`. It keeps whatever a target lists there,
including for a target whose outputs are credential material (`out =
{"credential": …}`). Such a target keeps no `log.txt`, but its `out/` is kept.
The author of the target must keep secrets out of `failure_out`.

heph scrubs a failure's record of every secret it knows. It scrubs `log.txt` only of the
credentials acquired for the log's own target, including the credentials that their
sources need. When a credential's source is a target (a producer), that producer can
declare credentials of its own. Those are not part of the set, so a log that prints them
shows them unscrubbed (`docs/CREDENTIALS.md`, "Redaction").

### Entrypoints

An entrypoint (`entrypoint = True`, see [`ENTRYPOINTS.md`](ENTRYPOINTS.md))
takes `failure_out` only with `workdir = "sandbox"`. That is the only mode
whose writes are lost, because heph removes the invocation's sandbox when the tool
exits. In the other modes the tool runs in your tree or your cwd, and what
it wrote is still there. So parse refuses `failure_out` in those modes.

```python
target(
    name = "e2e",
    driver = "bash",
    entrypoint = True,
    workdir = "sandbox",
    failure_out = ["test-results/"],
    run = "playwright test",
)
```

It keeps what a build keeps, and you read it the same way, with these differences:

- **`out/` only, never a log.** An invocation's output goes to your terminal
  and is never logged, so its slot has no `log.txt`.
- **Copied before the teardown.** The matches go into the slot before heph removes the
  invocation's sandbox. So the slot is there by the time
  `heph run` exits with the tool's own status. heph prints nothing about it;
  `heph inspect failure <addr>` says where the files are.
- **Cleared when the next invocation starts**, once its closure is built.
  Two invocations of the same target at the same time share one slot, which keeps the
  last failure to finish.
- **No revision.** An invocation is never hashed, so the manifest's `hashin`
  is `null`.

## `heph inspect failure`

`heph inspect failure <addr>` prints the target's last recorded failure: what
went wrong, at which stage, and where its slot kept each part. It reads the
slot and builds nothing:

```
$ heph inspect failure //web:e2e
failure: //web:e2e (run stage): exit status 1
slot: /ws/.heph/failures/web_e2e-…
log: /ws/.heph/failures/web_e2e-…/log.txt
out: /ws/.heph/failures/web_e2e-…/out
```

A failure before the run adds `location:` and `hint:` lines when it has them,
and `run: never (it failed before running)`.

What failed after the exit gets a line each, last, from the record's fields:

- `failure_out not kept: <its error>`;
- `fixes not written: <cause>`, with `: <detail>` when there is
  one (`cause` named as in `--json`).

Each error's frames are joined by `: ` on its line.

`--json` prints one object (pretty on a terminal, as here; one line when
piped). Paths are absolute, and an absent part is `null`. `--fields` picks
keys and `--jq` filters it, as on every command (`docs/JSON_OUTPUT.md`):

```json
{
  "addr": "//web:e2e",
  "file": null,
  "slot": "/ws/.heph/failures/web_e2e-…",
  "stage": "run",
  "message": "exit status 1",
  "location": null,
  "hints": [],
  "causes": [],
  "truncated": false,
  "message_is_end": true,
  "message_without_end": null,
  "hashin": "…",
  "failed_at": 1762790400000,
  "log": "/ws/.heph/failures/web_e2e-…/log.txt",
  "log_lines": 212,
  "log_replaced": false,
  "out": "/ws/.heph/failures/web_e2e-…/out",
  "fixes": null
}
```

- `stage` is one of `eval`, `spec`, `parse`, `link`, `run`, `cache`, `config`
  or `cli`, and `message` is the failure on one line. Neither is ever `null`. The wording
  of the message and the hints is not contract.
  - A slot's `diagnostic.json` can be missing (it was never written), or be one
    that this heph does not read (another version or fill). Then `stage` is `run` (or
    `eval` for a failure before the run), and the message says so.
- `location` is where in a source file the failure was raised, with the file
  workspace-relative. `line` and `col` are 1-based, and `col` counts chars,
  not bytes.
- `truncated` says that a cap cut something from the record.
- `message_is_end` says that the message is how the process ended and nothing
  else. `message_without_end` holds the message's other words when the message also says
  how the process ended (a driver's remedy over `exit status 1`). Both are set
  where the message is made, never read back from its text.
- A failure in declaring a target, at the `parse` or `link` stage, points at
  the target's declaration:
  - the option that caused it, when the failure names one (an unknown or
    ill-typed option, a `deps` entry that does not exist, a `driver` that is
    not registered);
  - the declaring call otherwise, and for a provider that cannot locate an
    option (a cdylib provider's targets always point at the call).

  A target that a macro declared points into the macro. So `file` can be a `.bzl`
  or `.star` file rather than the BUILD file that called it. Nothing names the
  caller. A `run` or `cache` failure has no declaration location.
- The file can change after it was evaluated: the call moved, the file no longer
  parses, or it was deleted. Then `location` is the call as evaluated, and
  `message` ends with `(file changed since evaluation)`. A missing dependency
  says it inside its `(…, declared at …)` part instead. The note is text only;
  no field carries it.
- `failed_at` is in milliseconds since the Unix epoch. `hashin` is the input
  hash of the run that failed, which may no longer be the target's. `failed_at`,
  `hashin`, `log` and `log_lines` are `null` for every failure before the run (a def that
  does not parse, a missing dependency, a source file that did not evaluate).
- `log_lines` counts the lines of `log`. A run that wrote nothing keeps no
  `log.txt`, so both are `null` for it. `log_replaced` is true when a newer
  failed run filled the slot again while it was read, so `log` is that run's.
- The message is scrubbed as `run --json`'s `error` is: heph's home is redacted, and
  workspace paths are made relative.
- `causes` are what the message rests on, one line each. There are at most 16, and the
  box counts the rest as `+N more`. An error that crossed the plugin
  protocol keeps at most 64 of its frames. Past that it keeps its outermost and
  innermost frames, with `… N frames elided` between them, in the message
  or as one of its causes (`ERROR_FRAMES_MAX` in
  `crates/plugin-abi/protocol/limits.txt`).
- `credential_refresh` is what heph did, while the target ran, to rewrite its presented
  credential files before they expire. It holds the target's `credential_refresh` events,
  oldest first, each as `run --json` carries it (see
  `docs/JSON_OUTPUT.md` and "Refresh ahead" in `docs/CREDENTIALS.md`).
  - The record keeps the last 32 when there were more.
  - The `stopped` event is not among them, because the run's teardown reports it after
    the failure was recorded. `run --json` carries it.
  - It is empty for a run that armed no timer and for every failure before the run.
  - It never holds material. The text form does not print it.
- `client_unreachable` is set for a run that heph refused before its command started,
  because its runner has no route to an endpoint on this host. heph presents a credential
  through that endpoint (`docs/CREDENTIALS.md`, "Runners").
  - It is `{credential, component, kind, endpoint, runner, reason}`.
  - `kind` is `loopback` (`endpoint` is its `127.0.0.1:<port>`) or `helper_socket`
    (`endpoint` is the socket's path). A newer heph may add a kind, which `--json` reads
    as `unknown`.
  - `endpoint` and `reason` are scrubbed.
  - `run --json` and `inspect failure --json` carry it as `client_unreachable`
    (`docs/JSON_OUTPUT.md`). The text form does not print it separately, since the
    message says the same, then the presenter's remedy.
- `network` is what the failed run was given of the CAs added to this machine
  (`docs/EXEC_RUNNERS.md`, "The CAs added to this machine").
  - It is `{state}`, one of the states of `heph inspect network --json`. A newer heph may
    add a state, which `--json` reads as `unknown`.
  - `given` does not mean that the command used the CAs. Its driver, the target or a
    credential can decide otherwise.
  - The field is absent for a run that was stopped.
  - The failure's text has a `network:` line that names `heph inspect network <target>`.
    There is no line if the machine has nothing to add.
  - No key, environment or log has any of this.
- `plugin_feature_absent` is set for a target that needs a feature that its plugin
  and this heph do not both have.
  - It is `{plugin, version, host, feature, reason, upgrade}`.
  - `version` is left out when no manifest gave one.
  - `host` is the host that the plugin runs on, and is left out unless another plugin
    provides that host.
  - `reason` is a code, such as `plugin_lacks_feature`. `docs/JSON_OUTPUT.md` lists the
    codes.
  - `upgrade` is the side whose upgrade helps, `heph` or `plugin`, and is left out when
    neither does.
  - `run --json` and `inspect failure --json` carry it under the same name. The text form
    does not print it separately, since the message says the same and what to do.

**A target in a source file that did not evaluate** has no slot of its own:
`heph inspect failure //d:t` answers with the file's slot instead. Then
`addr` is `null`, `file` is the file (`d/BUILD`), `stage` is `eval`, and the
text form's first line names the file.

**Only a culprit has a record.** A target skipped because a dependency failed
keeps none, and `inspect failure` answers for it as for a target that never
failed. The run's own `--json` and its end report carry the skipped target's
`root` (its culprit) and `path`.

There is no recorded failure when the target never failed, was skipped, or has passed or
hit the cache since. Then:

- the text form prints `no failure recorded for <addr> (skipped targets keep
  no record; the run's --json carries root and path)` on stderr and exits 1;
- `--json` prints `null` on stdout and exits 0 (with `--jq`, the filter runs
  over `null`).

So a script reads "no failure" as `null`, and a non-zero exit only means that the
command itself failed. A target that does not exist is such a failure. With
no record for it, `inspect failure` exits 1 with `error: no target …` and its
suggestions, as every `inspect` does, and `--json` prints `null` first. If a slot
is still recorded for a target that was deleted since, it prints like any other.

### `heph log` on a failure before the run

A culprit that failed before its process ran has no log, and running it again
would not produce one. `heph log` says so, and points to `heph inspect failure` instead of
a rerun:

```
$ heph log //d:t
error: //d:t failed while d/BUILD was evaluated; it never ran. See `heph inspect failure //d:t`
```

For an evaluation, the message names the file its provider reported (here the buildfile
provider's `d/BUILD`), or `its source file` when the slot holds none.

The clause names the stage: `while its driver parsed its definition`, `while
its inputs were linked`, and so on.

### A failed package probe

heph records a failure under its culprit: a target, or a source file that did
not evaluate. A culprit is never a package.

The provider's probe of a package can fail: it cannot list the package, for a reason other
than a source file that does not evaluate. Then heph records the failure under the target
that was being resolved in that package. The failure report, `run --json` and the event
stream name that target, not the package. The targets that depend on it are not blamed.

This is a known limit: an error about the whole package reads as one
target's failure. The test `deep_probe_error_blames_the_package` in
`crates/e2e/tests/e2e/blame.rs` holds this behaviour.

## `in_place` on failure

| Run ends with | `in_place` | `in_place_on_success` |
| --- | --- | --- |
| Exit 0 | Written back | Written back |
| Exit code 1–127 | Written back; the target still fails | Nothing written |
| Exit code 128 and above | Nothing written: counts as a signal | Nothing written |
| Killed by a signal (OOM), or a `timeout` | Nothing written | Nothing written |
| Cancelled, or a failure on heph's side | Nothing written | Nothing written |
| `--frozen` | Nothing written, and no diff: the tool's failure is the report | Nothing written |
| `--shell` | Nothing written | Nothing written |

A shell reports a killed child as 128 plus the signal number: 137 for an OOM
kill, 143 for a SIGTERM. A fixer that is killed during a write can leave a half-written
file, so heph writes nothing back after any of these. A run stopped by its
`timeout` writes nothing back either, but keeps its `failure_out`, as a run
killed by a signal does.

All of this, the 128-and-above rule included, is the same on Linux and
macOS.

The write-back on failure goes through the same guard as a passing one. If an
`in_place` source changed while the target ran, heph writes nothing, and
reports the guard's error together with the tool's. It does the same for a file
that another target built ("In-place targets" in `docs/CODEGEN.md`). If the
fixer did not produce a declared output, heph skips that output and still
writes back the fixes it did make.

The box names what was written, and how to undo it:

```
  fixes written, target still failed (re-run to verify; codegen = "in_place_on_success" opts out):
    web/a.ts
    web/b.ts
  restore with (takes the index version; uncommitted edits to these files are lost):
    git -C /ws --literal-pathspecs checkout -- web/a.ts web/b.ts
```

**The restore hint loses uncommitted edits.** It puts back the index version
of each file, which is the committed one unless you staged a change. Any edit you had
not staged in those files, made before the run or by the fixer, is gone.

The hint runs git in the workspace root (`-C`), so it works from any
directory. It reads each path literally (`--literal-pathspecs`). Otherwise git
would read `web/[id].ts` as a glob and also revert `web/i.ts`.

Past ten files, the box shows the first ten and `+N more (full list: <slot>/fixes.txt)`,
and the hint reads the full list:
`git -C <root> --literal-pathspecs checkout --pathspec-from-file=<slot>/fixes.txt`.

When nothing was written, the box says why:

```
  fixes not written: killed by signal 9; nothing was written, re-run
  fixes not written: exit 137 (128+, treated as a signal); nothing was written, re-run
  fixes not written: an in_place source changed while the target ran; nothing was written, re-run
  fixes not written: it would write a file that another target built
  fixes not written: --frozen checks the tree, it never writes it
  fixes not written: the write failed: the error says why
```

The last one is a write-back that failed: a write error, or a check for a
moved source or a built file that could not run. The failure's message carries why, as
`in_place fixes not written: <error>`. A failure whose output streamed has no
box, and its line drops that prefix: `fixes not written: the write failed:
<error>` (see "A failure whose output streamed to the terminal gets no box").

### A tool that truncates before it fails

A tool can rewrite a file through a temporary copy, such as
`cmd < "$f" > "$f.out"; mv "$f.out" "$f"`. If it fails in the middle, it can leave an
empty or partial file. If it then exits 1, heph writes that file over the tracked source.
The moved-source guard does not catch this, because the source did not move.
Uncommitted edits in that file are lost.

The box names every file written, and `fixes.txt` keeps the full list. Restore
the files with the hint the box prints. A tool that can do this should use
`codegen = "in_place_on_success"`.

### The idempotence contract

An `in_place` transform must be **idempotent**: running it over its own output
must change nothing. heph relies on this in two places:

- **Fixed-point caching.** After a write-back, heph stores the result under the
  key of the rewritten tree, so the next run over that tree is a cache hit.
- **Codegen is off the cache key.** A target switched from `in_place` to no
  codegen, or to `copy`, can get the entry that `in_place` stored for the
  rewritten tree. That entry is correct only for an idempotent transform.

heph does not support an `in_place` tool that is not idempotent: it can get wrong
results from the cache.

## Behaviour change

This section is for users who upgrade from a heph without `failure_out`. The upgrade
changes what existing targets do.

- **`in_place` writes back on failure.** Every existing `codegen = "in_place"`
  target writes its outputs back after an exit code from 1 to 127, and
  still fails. This includes the Go `go_format` driver and the Go lint-fix
  driver. Most formatters that fail changed nothing. A write-back of
  unchanged bytes does nothing, because heph writes only files whose content differs.
- **`in_place_on_success` opts out.** It keeps the behaviour of the older heph: a failed
  run writes nothing back.
- **One cache miss per exec/bash codegen target.** The codegen mode is no longer in the
  exec/bash def hash. So every `exec` or `bash` target with a `codegen` field
  gets a new def hash once and runs again on the first build after upgrading.
  plugin-go's def hashes do not change, `go_format` and the lint-fix driver
  included. No other def hash changes.
- **A plugin library built before the plugin protocol must be rebuilt.** heph
  refuses it. One built with the protocol keeps loading
  ([PLUGIN_PROTOCOL.md](PLUGIN_PROTOCOL.md)).
- **An older heph removes a newer slot.** A heph without `failure_out` reads
  a slot with `out/` or `fixes.txt` but no `log.txt` as litter and deletes it.
  Going back to an older heph can lose a failure kept by a newer one.
- **An older heph's gc removes the slots of failures before the run.** To a heph without
  fill ids, all of these read as litter, and its `heph tool gc` deletes them:
  - a slot with only `diagnostic.json`;
  - a slot whose `hashin` is `null`;
  - a BUILD file's `file:` slot.

  A newer heph does not read an older heph's
  slots at all: their manifest is version 1 (see "The manifest and the
  diagnostic").

## Hashing

Nothing about failure outputs reaches any hash:

- `failure_out` is off the def hash, as `resources` is. It reaches no env var,
  argv, `LIST` file or sandbox directory, and is never an output of the target.
- `in_place`, `in_place_on_success`, `copy` and no codegen all hash the same.
  The mode decides what happens to the tree after a run, never what the run
  produces.
- The bytes a failure keeps never enter a cache entry, local or remote, and
  never feed a key. Nothing that hashes, selects content or stages a sandbox
  reads `failures/`.

Fixes written back on failure are edits to the tree. The next run hashes them as inputs by
content, like any other edit.
