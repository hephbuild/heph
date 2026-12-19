---
name: board
description: >
  Consult the Review Board (.claude/agents/) on a design or a diff: work out which agents the
  change triggers from the files it touches, write one brief, run the consults in parallel, and
  record the verdicts in the spec so a later round continues from them instead of starting over.
  Trigger when the user says "consult the board", "board review", "run the board", or invokes
  /board [design|review] [<spec-url or diff range>].
---

# Board consult

The rules this applies are in CLAUDE.md, "Review Board". This skill makes them mechanical: which
agents, what they are told, and where their answers go.

## 1. Stage and subject

- **design**: the subject is the spec (artifact link or file). No code yet.
- **review**: the subject is a pinned range, `<base-sha>..<head-sha>`, never a branch name:
  - `head` is the commit under review (`git rev-parse HEAD`).
  - `base` is the lower layer's commit for a stacked PR; otherwise `git fetch origin master` and
    `git merge-base origin/master <head>`.
  - Never local `master`: in a worktree it is checked out elsewhere and cannot be updated, so it
    can be any number of commits stale (83, once — every reviewer first read a 21k-character
    diffstat of unrelated commits).
  - **A stack (`review stack`) is consulted per layer and judged as one change merged at
    once** (`gh stack merge`), as its review brief is. Every layer's brief adds a `Stack:` line
    naming the top's head SHA and saying: "A finding on this layer that a higher layer resolves
    (`git diff <this head>..<top head>`) is not raised, as a finding or a surface item." Drop the
    line only for a stack whose layers will merge one at a time.

Design-stage checks, each a finding if missing (CLAUDE.md, "Phases and hand-offs"):

- every case the spec enumerates has a named test;
- every heuristic has its adversarial inputs listed;
- every **accepted exemption** gets an explicit verdict from each agent — not a nod in passing.
  An exemption that rode through design as a side note became a review BLOCKER.
- every lifetime and every new cross-component contract appears under **Invariants and trust**,
  with who checks it and the alternatives. `product-vision` judges whether the spec's choice is the
  one a user would make. A spec that checked provider labels on every resolved spec got no design
  board, and the user reversed it after the PR was open.

## 2. Who is consulted

Always `product-vision`, `feature-quality`, `code-quality` (design: `code-quality` only when the
shape of the code — traits, ownership, errors, concurrency — is being decided).

Then the triggered agents. For review, list the files and match them:

```bash
git diff --name-only <base-sha>..<head-sha>
```

| Files | Agent |
|---|---|
| `proto/**`, `gen/proto/**` | `compatibility` |
| `crates/plugin-abi/**`, `crates/plugin-stabby/**`, `crates/plugin-sdk/**` | `compatibility` |
| `crates/engine/src/engine/{local_cache*,remote_cache*,meta,scratch*}.rs` | `compatibility`, `hermeticity` |
| `crates/builtins/**`, Starlark rule or builtin signatures in `crates/plugin-buildfile/**` | `compatibility` |
| `src/commands/**` (a command, flag, exit code, or `--json` shape) | `compatibility` |
| `crates/plugin-*/**` driver or provider code, `crates/driver-*/**`, `crates/engine/src/engine/{spec,execute,deferred,credential*}.rs`, `crates/execrunner/**`, `crates/sandboxfuse/**` | `hermeticity` |
| `crates/engine/src/engine/{result,query,request_state,spec,meta,local_cache*}.rs`, `crates/walk/**`, `crates/core/**` hashing | `perf-measurement` (after implementation) |

For design, match the files the spec says it will touch. The table is the floor: add an agent the
change obviously concerns, never drop one whose row matched. Say which rows fired and why.

`perf-measurement` is the one exception to "never drop". Brief it with the scenario to time and the
command that times it: a `cargo test --release` instrument, a `heph` invocation on a corpus, or
`/perf-test`. If no such scenario exists, record `perf-measurement: NOT MEASURED — <why>` in Board
and do not consult it. On 2026-10-04 one consult came back with a verdict "from reading the code",
which is `feature-quality`'s job and costs a consult to prove nothing.

## 3. The brief

One brief, shared by every agent at this stage, pasted into each prompt. An agent told only
"review this" re-reads the codebase — one session spent 124M tokens on 36 such consults.

```
Stage: design | review
Subject: <spec URL or path> | Base: <sha> Head: <sha> (<N> files, +A/-B)
Stack: <top head sha>. A finding on this layer that a higher layer resolves is not raised.
  (A layer of a stack only; see section 1.)
The diff: <pack>/code.diff (<N> lines), cut once for every agent. <pack>/index.txt gives each
  file's first line in it: Read the slice you need, do not re-run `git diff`.
  <pack>/rest.diff holds tests, docs and lockfiles; <pack>/map.md, when present, says what each
  file's change is and which hunks are in your lane.
Read code around the diff: `git show <head>:<path>`, `git grep <pattern> <head>`.
  The working tree is not the subject: another session may be editing it or switching branches.
  If you must build, use a detached worktree at <head> and run `gen` there first.
Scratch: <scratchpad>/review-<agent>-<short head>/ — yours alone.
Already verified on <head>: <e.g. `lint` exit 0; `cargo test -p engine` 687 passed> — do not re-run.
What it does: <two or three sentences>
Files that matter: <paths, with line ranges when the change is local>
Decided already: <decisions the spec settles — not to be reopened>
Prior verdicts: <from the spec's board section, for round 2+>
Your lane: <per agent — what it owns, and what belongs to another agent at this stage>
Your question: <per agent — the specific thing this agent should judge>
Answer with: verdict, then findings ranked by severity, each with file:line. At most ~600 words.
  At review, then a `surface` block (below).
```

### The surface block (review only)

A review brief (`/review-brief`) shows the user the changes that need their judgment. At review,
each agent's answer ends with a `surface` block: what the user should see that is **not** a
defect. A defect stays a finding. Add this to every review brief:

```
Then a JSON code block headed `surface`: {"items": [...], "vouched": [...]}.
  items: what the user should see before merging that is not a defect: a judgment call, an
    open or overruled finding, a decision the code makes. Each {"claim": one sentence on what the
    code does, "reason": one of cache-key, stored-format, concurrency, engine-flow, compatibility,
    security, hermeticity, unsafe-seam, platform, decision, low-confidence, weakened-test,
    "question": answerable with yes, no or a choice, "tier": scrutinize | glance | ai-cleared
    (your call; the brief cannot put it lower), "status": fixed | overruled | open when it was a
    finding, "ranges": [{"path", "start", "end"}] on the head side ("side": "old" for removed
    lines)}. Every item has a range: a point with no code to show is not an item.
    A test-coverage gap or a weakened test (deleted, newly ignored, fewer assertions, a spec
    test missing) is reason weakened-test, on the code it is about. The brief decides it (the
    test covers it, a test must be added, or none is needed) and shows the user the verdict, not
    a question; your tier is not a floor for it.
  vouched: [{"path", "start", "end"}] you read and are willing to vouch for.
  Empty lists are a valid answer.
```

Only the final round on the SHA that is pushed counts: an item from an earlier round is about code
later fixes changed.

### The pack (review only)

Cut the diff **once**, before any consult, into `<scratchpad>/board-<short head>/`:

```bash
P=<scratchpad>/board-<short head>; mkdir -p "$P"
git diff -M --stat=200 <base>..<head> > "$P/stat.txt"
git diff -M <base>..<head> -- . ':(glob,exclude)**/tests/**' ':(glob,exclude)**/testdata/**' \
  ':(glob,exclude)**/*.md' ':(glob,exclude)**/*.lock' ':(glob,exclude)gen/**' > "$P/code.diff"
git diff -M <base>..<head> -- ':(glob)**/tests/**' ':(glob)**/testdata/**' \
  ':(glob)**/*.md' ':(glob)**/*.lock' ':(glob)gen/**' > "$P/rest.diff"
rg -n '^diff --git' "$P/code.diff" | sed -E 's|:diff --git a/.* b/| |' > "$P/index.txt"
wc -l "$P/code.diff" "$P/rest.diff"
```

Write the two pathspec lists out as above. A zsh substitution that turns one list into the other
left the excludes off, and `code.diff` came out as the whole diff.

The brief names the pack; it does not paste the diff. Who reads what:

- `code-quality`, `hermeticity`, `compatibility`: `code.diff`. Tests are `feature-quality`'s lane.
- `feature-quality`: both files.
- `product-vision`: `stat.txt`, the docs in `rest.diff`, and the hunks of `code.diff` that are the
  user-facing surface.

`code.diff` still holds inline `#[cfg(test)]` modules. Say so in `code-quality`'s lane.

Why: told "here is the diffstat, read what you need", every reviewer rebuilt the diff by hand.
Over 30 days to 2026-11-28, `code-quality` and `hermeticity` each made about 40 `git diff/show`
calls and 40 `rg`/`sed` calls per run, at a median context of 160–180k, and the two of them took
72% of the board's tokens (5.7M and 4.8M per run, against 1.6M for `feature-quality`).

### The map (review, when `code.diff` is over 800 lines)

Before the consults, run **one** scout: `general-purpose`, `model: "sonnet"`, no worktree. It
reads the pack and writes `<pack>/map.md`, at most 150 lines:

- per file, one line on what the change is;
- per triggered agent, the hunks in its lane (`path` + line in `code.diff`), using the table in
  section 2 and each agent's "Owns" from CLAUDE.md;
- for each changed public item (a trait method, a `pub fn`, a type's field), where it is used:
  the `git grep` result as `path:line`, counted when there are more than ten;
- what looks mechanical, each with the reason: a rename, a moved block, one new argument threaded
  through call sites.

It returns five lines and the path. It judges nothing: no verdict, no finding.

Tell each reviewer what the map is: **a reading order, not a boundary**. The reviewer owns its
verdict over its whole lane. A hunk the map calls mechanical can still be opened, and a reviewer
that finds the map wrong says so in its answer. The map exists so that Opus spends its calls
judging the code instead of finding it.

**Pin, isolate, fence.** A reviewer reading the live tree while the session edits or switches
branches reviews a half-written file, or the wrong layer: 89 reads of a tree that changed under
them in one session, and one reviewer's greps returned the layer below. Reviewers that share a
scratch path overwrite each other's diffs. Lanes keep two agents from auditing the same thing:
test coverage is `feature-quality`'s, so `code-quality` judges correctness and idiom and leaves
coverage gaps to it; at review, four findings in one round came from both.

## 4. Run

At review, in this order: cut the pack, run the scout if `code.diff` is over 800 lines, then the
consults.

All consults at one stage go in **one message**, in parallel, each with `isolation: "worktree"`
at review so a reviewer that builds does not touch the session's tree. Model:

- `product-vision` and `feature-quality`: `model: "sonnet"` at both stages. At review,
  `feature-quality` on Sonnet cost ~1.2M tokens a PR and still found the one BLOCKER.
- `code-quality` and `hermeticity`: Opus, pinned in their frontmatter — depth is the point.
  `compatibility`: Sonnet, pinned the same way.

Every agent's model is pinned in `.claude/agents/<name>.md`; none inherits the session's. Do not
pass `model` to override a pin. An inherited model follows whatever the session runs: with a
session on Fable, `code-quality` and `hermeticity` ran on Fable at `xhigh`, and three
`feature-quality` runs spawned outside this skill landed on Opus at about four times the tokens
of a Sonnet run.

Fix while the board runs only what no pending reviewer covers; hold the rest for the last report
(CLAUDE.md, "Workflow").

For a second round on the same change, `SendMessage` the agent from round one with the delta
and the new head SHA; do not spawn a fresh one.

## 5. Record

Append to the spec's `## Board` section (create it if missing), one line per agent:

```
- code-quality (review, <short sha>): APPROVE — 2 nits fixed in <sha>
- hermeticity (review, <short sha>): NOT HERMETIC — env var X unhashed → fixed in <sha>
```

A BLOCKER, NOT HERMETIC or BREAKING is fixed or overruled with a stated reason before commit; a
RETHINK or DON'T BUILD goes to the user. Report the verdicts to the user as a table.

At review, once the round on the pushed SHA is final, write the agents' `surface` blocks to
`~/.cache/heph-briefs/surface/pr-<PR>-<git rev-parse --short=9 <head>>.json`, the file
`/review-brief` reads. It is `heph-review-brief-surface/1` (fields in
`.claude/skills/review-brief/FORMAT.md`): every agent's items in one `items` list, each with
`"id": "<agent>-<PR>-<n>"` (unique in the file: `brief surface` refuses an id used twice, and
qualifies each with the head, so numbering from 1 each round is fine), `"agent"`, `"layer": <PR>`
added; and each agent's vouched ranges as
`{"agent": "<agent>", "layer": <PR>, "ranges": [...]}` in `vouched`. Write it with Write, not a
script. A later round on a new head writes a new file; the brief ignores files whose head is not
the pinned one.
