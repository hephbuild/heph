# Review brief formats

Every file the brief program reads or writes is JSON with a `format` string that names the
format and its version. A file with the wrong `format` is refused. Unknown fields are refused too:
the program decodes with `DisallowUnknownFields`, so a typo in a field name fails render instead
of being dropped.

**A fix-round agent reads the page data below, not the page.** The page draws these files; it
holds nothing they do not.

The source of truth is the Go types in `brief/`: the inputs in `triage.go`, the page data at the
top of `render.go`, the index in `index.go`, the pin in `pin.go`, the plan in `plan.go`. Change a type and this file in
the same commit, and bump the version in the `format` string when an old file would no longer
read the same.

## Shared shapes

**Layer number.** Everywhere a field is called `layer` or `pr`, it is the layer's **PR number**,
not its position in the stack.

**Tier**: `"scrutinize"`, `"glance"` or `"ai-cleared"`. Counted is not a tier: the program assigns
it from a line's class, and no input can move a line into or out of it.

**Reason**: one slug from the closed list (`Reasons` in `triage.go`): `cache-key`,
`stored-format`, `concurrency`, `engine-flow`, `compatibility`, `security`, `hermeticity`,
`unsafe-seam`, `platform`, `decision`, `low-confidence`, `weakened-test`, `stack-design`. Any
other value is refused.

**RangeRef**, a `file:line-range` on one side of a layer's diff:

| Field | Type | Meaning |
| --- | --- | --- |
| `path` | string | Repository-relative path |
| `side` | `"new"` or `"old"` | Omitted means `new`. `old` is for removed lines, numbered at the layer's base |
| `start`, `end` | int | Inclusive, 1-based. `end` may not run past the file on that side |
| `note` | string, optional | What the range holds, shown when a card links instead of embedding |

Render refuses a range that is empty or inverted, names a file the layer does not change on that
side, runs past the file's end, or holds none of the layer's changed lines.

**LayerRef**: a RangeRef with a `layer` field beside its own fields (flattened, not nested).

**Read**, the ranges an agent reports it read:

| Field | Type | Meaning |
| --- | --- | --- |
| `agent` | string | `decider` or `stack-review` for those two; the ledger's "read by the decider or the stack reviewer" count matches these names exactly |
| `layer` | int | The layer, or `0` for any layer |
| `ranges` | RangeRef[] | What it read |

## The four inputs

### triage.json: `heph-review-brief-triage/5`

The decider's answer. Version 2 added the card text a reviewer who has not read the code needs:
`title`, `context`, `options`, `examples`, `diagram` and `used_by`. Version 3 added each option's
`change`, since a card's answer is now its decision. Version 4 added `reopen`. Version 5 added an
item's `verdict` and `escalation`: a test point is decided by the AI, not asked. Render refuses an
older file; `brief carry` still reads last round's `/3` or `/4` file, which reads the same. A
carried `/4` weakened-test card with no `escalation` fails render's item checks at the new pins,
so it is not carried and the decider decides it again. An item's `resolved_by` came later within
version 5; a file without it reads the same.

In round 2 and later the decider's triage holds only the new and changed items, and `brief carry
merge` writes the whole one (below); render and the stack reviewer read that one.

| Field | Type | Meaning |
| --- | --- | --- |
| `format` | string | `heph-review-brief-triage/5` |
| `items` | Item[] | Every card and group |
| `not_in_code` | NotInCode[], optional | Points with no code to show (I12). Not cards |
| `reads` | Read[] | What the decider read |
| `reopen` | string[], optional | Ids of carried items the decider judges again. Merge drops them from the carried set; the decider writes them anew (same id or another). Each must be a carried id. Render refuses a triage that still has one |

**Item**, one card or group:

| Field | Type | Meaning |
| --- | --- | --- |
| `id` | string | Unique in the stack. Required |
| `layer` | int | The PR number the item belongs to |
| `tier` | Tier | Required |
| `reason` | Reason | Required at Scrutinize; optional below |
| `title` | string | What changed, in plain words: the card's heading. At most 90 characters. Required at Scrutinize; below it the page falls back to the claim |
| `context` | string | What the code is for, what reaches it (callers, the command or stage) and how it shows up to whoever meets it (a heph user, a BUILD author, a plugin author). At most 600 characters. Required at Scrutinize |
| `claim` | string | One sentence on what the code now does differently: shown as "Why it's flagged". Required |
| `question` | string | Required at Scrutinize: one decision, answerable with yes, no or a choice. At most 300 characters |
| `options` | Option[] | 2 to 4 answers to the question, each with what follows from it. Required at Scrutinize |
| `examples` | Example[], optional | Up to 3 concrete pictures of how the change shows up |
| `diagram` | string, optional | Mermaid source, at most 40 lines, from the subset below |
| `ranges` | RangeRef[] | At least one (I12). The lines that carry the decision, not a whole function |
| `used_by` | RangeRef[], optional | Up to 3 sites that use the changed code, each with a `note`. Read at the layer's head; they need not be in the diff |
| `start_from` | string[], optional | For a whole new file: the functions to read first |
| `tests` | TestRef[], optional | Tests that pin it. Each must exist at the layer's head and not be `#[ignore]`d |
| `board` | BoardNote[], optional | What each board agent said about this code |
| `weakenings` | string[], optional | Ids of weakenings from the index this item answers. Only a verdict item, a Scrutinize card or an item with `resolved_by` answers one |
| `verdict` | Verdict, optional | Makes the item a test point the AI decided. Listed in the layer's `verdicts`, not its `cards`, and off the card budget |
| `escalation` | string, optional | Why the AI cannot decide a test point itself, at most 300 characters. Only on a Scrutinize card; required on one whose reason is `weakened-test` |
| `resolved_by` | ResolvedBy, optional | A higher layer of the stack resolves this item's point. Listed in the layer's `resolved`, not its `cards`, and off the card budget. Whole mode only |
| `surfaced` | string, optional | The qualified `id` of the surface item this card carries; it must name an item of this round's surface |
| `proposed_by` | string | Who proposed it: a board agent's name, `scout:<agent>`, `decider` |
| `tiered_by` | string, optional | Defaults to `decider` |
| `raised_by` | string, optional | Set by render when the stack reviewer promotes the item. Leave it empty |

**Option**: `choice` (at most 80 characters), `impact` (at most 300): what follows if the
reviewer picks that choice, who is affected, and what changes, breaks or stays deferred; and
`change` (bool): `true` when the answer asks for a code change, `false` when the code stays as
it is (accept, ignore, defer). Picking a `change: false` answer settles the card; picking a
`change: true` one requests the change. A Scrutinize card has at least one of each, so "it's
fine" is always one click. Render refuses a card without one with `no option has change: false`
or `no option has change: true`.

**Example**: `label` (at most 40 characters, such as "Before", "After", "What a user sees") and
`text` (plain text, at most 30 lines, shown preformatted).

**The card-text rules**, each a render refusal:

- Over a cap above.
- A bare spec or decision id in `title`, `question` or an option: a token matching
  `\b[A-Z][0-9]{1,3}\b` (U28, P20, D4, I11), except the product names S3, R2, V8, L1, L2 and
  L3. The reviewer decides from those fields, so they say what the rule says. `context` may name
  an id beside its meaning.
- A `diagram` whose first keyword (after `%%` comments) is not `flowchart`, `graph`,
  `sequenceDiagram`, `stateDiagram` or `stateDiagram-v2`; or that has a `%%{` directive, a
  `click`, `link` or `links` line, a `<`, or `javascript:`.
- A `used_by` range on the old side, without a `note`, empty or inverted, over 40 lines, or not
  inside the file at the layer's head (each layer's own head, not the top's).

**TestRef**: `name` (the test function's name), `path` (optional, narrows the lookup to one file).

**Verdict**, the AI's decision on a test point (a weakening, a coverage gap a board agent or a
scout raised, any other "X is untested"):

| Field | Type | Meaning |
| --- | --- | --- |
| `kind` | string | `covered` (a test at the head covers it), `add-test` (a test must be added or fixed) or `not-needed` (no test is needed, or the spec's name is not a real test) |
| `reason` | string | Why, at most 300 characters. Required |
| `ask` | string | `add-test` only, and required there: what the new or fixed test asserts, and in which layer or crate. At most 300 characters |

**The test-point rules**, each a render refusal:

- A verdict item's tier is `glance` or `ai-cleared`, never `scrutinize`. It has no `question`,
  no `options` and no `escalation`.
- A `covered` verdict names its covering tests in the item's `tests` (each must exist at the head,
  as any TestRef). An `add-test` verdict has `ask`; no other kind has one.
- A Scrutinize card whose reason is `weakened-test` has `escalation`: the AI could not decide the
  test point. A card whose question is about the behavior, not the test, takes the behavior's
  reason. `escalation` anywhere but on a Scrutinize card is refused.
- Every weakening the program found is listed in `weakenings` of a verdict item, a Scrutinize
  card or an item with `resolved_by` of its layer.

**ResolvedBy**, the higher layer that resolves an item's point (it fixes the code, adds the
missing test, makes the point moot or corrects a description) and the lines that do it. A stack
in whole mode merges at once, so the point is not asked:

| Field | Type | Meaning |
| --- | --- | --- |
| `layer` | int | The PR number of the resolving layer, strictly above the item's layer |
| `ranges` | RangeRef[] | At least one: the lines of that layer's diff that resolve the point, checked as any range against that layer |
| `note` | string | How those lines resolve it, at most 300 characters. Required |

**The whole-stack rules**, each a render refusal:

- Any `resolved_by` in a per-layer brief (pin mode `per-layer`): each layer merges on its own.
- A `layer` not in the stack, or not strictly above the item's layer.
- No `ranges`, or a range outside that layer's diff.
- An empty `note`, or one over 300 characters.
- An item with `resolved_by` at `scrutinize`, or with a `question`, `options`, a `verdict` or an
  `escalation`. When a higher layer adds the missing test, the item has `resolved_by`, not a
  verdict.

An item with `resolved_by` covers its live lines (I1) at its tier, may answer weakenings, and may
carry a board item whatever the two tiers: with the verdict item's, the second exception to "no
lower than the board's tier" (I4). It counts against no card budget.

**BoardNote**: `agent`, `said`, and `status`, one of `fixed`, `overruled`, `open`. An `open` or
`overruled` note puts the card in "Decisions waiting for you".

**NotInCode**: `text` and `link` (where the point was raised), both required.

A live line's tier is the highest tier of any item covering it, so a line counts once.

### audit.json: `heph-review-brief-audit/2`

The stack reviewer's answer. It can only promote (I4), except by `resolved_later`. Version 2: its
options carry `change`, as the triage's do.

| Field | Type | Meaning |
| --- | --- | --- |
| `format` | string | `heph-review-brief-audit/2` |
| `assessment` | Assessment | One paragraph on the stack, top of the page. Required |
| `promotions` | Promotion[], optional | Items it raises |
| `items` | Item[], optional | New items, reason `stack-design` or `decision`. `proposed_by` and `tiered_by` default to `stack-review` |
| `confirmations` | Confirmation[], optional | Per layer, its approval of the AI-cleared tier |
| `resolved_later` | ResolvedLater[], optional | Cards and items a higher layer resolves, moved to the layer's `resolved` |
| `reads` | Read[] | What it read, with `agent: "stack-review"` |

**Assessment**: `text`, and `refs`, a LayerRef[] with at least one entry. Each statement in the
text cites code (I12).

**Promotion**: `item` (an id in the triage), `tier` (at least the item's current tier; lower is
refused), `note` (why, shown as "raised by"), and `reason`, `title`, `context`, `question` and
`options`, which fill the card's own when it had none. A promotion to Scrutinize supplies each one
the item lacks; the card is then checked like any other. Two optional fields act on a verdict
item:

- `verdict`: turns a `covered` or `not-needed` verdict into `add-test` (with its `reason` and
  `ask`), at the same tier. Any other change of kind is refused (I4), as is a `verdict` on an item
  that has none, or with `tier: "scrutinize"` in the same promotion.
- `escalation`: with `tier: "scrutinize"`, the verdict item becomes a card. Its verdict is
  dropped, and the promotion supplies the card text and the `escalation` (required when the
  reason is `weakened-test`).

**ResolvedLater**: `id` (an item in the triage), and `layer`, `ranges` and `note` as in
ResolvedBy. Render sets the item's `resolved_by` from them and checks it by the whole-stack rules
above: a Scrutinize card becomes Glance, and its `question`, `options` and `escalation`, or a
verdict item's `verdict`, are dropped; `tiered_by` reads `stack-review: resolved later`. It is
the only way the stack reviewer moves anything down, and it must cite the lines. Refused: an id
the triage does not have, an item that already has `resolved_by`, and an item the same audit
also promotes.

**Confirmation**: `layer` and `note`. The page then says "AI-approved: N lines, by triage and
stack review" for that layer.

### surface.json: `heph-review-brief-surface/1`

What the board asked the user to see. `/board review` writes one file per layer from the final
round on the pushed SHA, `~/.cache/heph-briefs/surface/pr-<PR>-<short head>.json`, with ids as
the agents number them. `brief surface --pin pin.json --out surface.json [--dir DIR]` merges the
files whose head is the layer's pinned head and qualifies every id as
`<PR>@<short head>/<id>`. The board numbers from 1 again each round, so only a qualified id
names one finding across rounds. It refuses a file that uses an id twice (two agents' items need
two ids: `<agent>-<PR>-<n>`), or one with an item of another layer. Carry and render refuse a
surface with an id that is not qualified with its layer's pinned head, or with an id used twice.

| Field | Type | Meaning |
| --- | --- | --- |
| `format` | string | `heph-review-brief-surface/1` |
| `items` | SurfaceItem[] | Every item every agent surfaced |
| `vouched` | Read[], optional | Ranges each agent read and vouches for, `agent` set to its name |

**SurfaceItem**:

| Field | Type | Meaning |
| --- | --- | --- |
| `id` | string | Unique in the file, e.g. `hermeticity-712-1`; `712@<short head>/hermeticity-712-1` once merged |
| `agent` | string | The board agent |
| `layer` | int | The PR number |
| `tier` | Tier | The agent's own call. The carrying card may not go below it |
| `reason` | Reason | |
| `claim` | string | |
| `question` | string, optional | |
| `status` | string, optional | `fixed`, `overruled` or `open`, when it was a finding |
| `ranges` | RangeRef[] | The code it is about |

Every surface item must be carried by a triage item whose `surfaced` is its `id`, at no lower
tier, and every `surfaced` must name an item of the surface. Two exceptions, at any tier: a
surface item whose reason is `weakened-test` (a test-coverage gap or a weakened test) may be
carried by a verdict item, since the brief decides it, and any surface item by an item with
`resolved_by`, since a higher layer resolves it.

### scout.json: `heph-review-brief-scout/1`

One scout's answer for one layer, or for its part of a split layer.

| Field | Type | Meaning |
| --- | --- | --- |
| `format` | string | `heph-review-brief-scout/1` |
| `agent` | string | A name unique among the scouts, e.g. `scout-694-engine` |
| `layer` | int | The PR number |
| `candidates` | ScoutCandidate[] | What it proposes the decider look at |
| `reads` | RangeRef[] | What it read. The reads of every scout on a layer together must cover all its live lines |

**ScoutCandidate**: `claim`, `reason` (optional), `tier` (its own call), `why` (optional, one
line), `ranges`, and the optional proposals `context`, `examples`, `diagram` and `used_by`, in
the Item's shapes. A test point is proposed with `verdict` (a Verdict, the scout's call) and
`tests` (TestRef[], the tests it found covering it), for the decider to check. A point it sees a
higher layer resolve is still a candidate, with "resolved in #N" and those lines in `why`: there
is no field for it, and the decider writes the `resolved_by`. Render does not check a scout's
proposals; it checks what the decider copies into the triage.

`brief check-scout --pin pin.json --plan plan.json <scout.json>...` checks a scout's file as soon
as it is written, before the decider reads it. It refuses a wrong `format`, an `agent` the plan
does not have or a `layer` other than the plan's, `reads` that miss any line of the ranges the
plan gave that scout (its part, not only its layer), a range in `reads` or in a candidate's
`ranges` that render's RangeRef rules refuse, a candidate with no claim, no ranges or no valid
`tier`, a `reason` outside the closed list, and a `verdict` whose `kind` is not one of the three. A file that does not decode (an unknown field, a
tier that is not one) is refused whole. It prints every refusal per file and exits 1 if there is
any.

### decisions: `heph-review-brief-decisions/1`

The user's answers, carried from one round's page to the next. The page's "Copy decisions for
the next round" copies a block inside a ```` ```json ```` fence; the user pastes it into the next
`/review-brief` session; `brief decisions merge --pin pin.json --in <block> --state
$ST/decisions.json` folds it into the file kept across rounds, which has the same format. Merge
accepts the block with or without its fence.

| Field | Type | Meaning |
| --- | --- | --- |
| `format` | string | `heph-review-brief-decisions/1` |
| `stack_key` | string | As in stack.json. A block from another stack is refused |
| `bottom_pr` | int | The stack's bottom PR |
| `heads` | object[] | Each `pr` and `head`: the pinned heads of the page it was copied from |
| `copied_at` | string | RFC 3339 time of the copy |
| `decisions` | Decision[] | One per card or item with an answer |

**Decision**: `layer`, `card` (the item id), `title`, `question` (empty for a Glance or AI-cleared
item), `decision` (`settled`: the answer keeps the code; `change`: it asks for a change),
`choice` (the answer: an option's `choice`, `Something else`, `Fine` or `Needs a change`; empty
for a legacy concern with no answer), `note`, `ranges` (each `path`, `side`, `start`, `end`,
`hash`, `anchor` and `changed`, from the PageRange), and in the kept file `copied_at`, the time
of the block it came from.

An AI verdict the user did not answer is not a decision: the block leaves it out, and the next
round decides it again. One the user answered (agreeing with it or overturning it) is a decision
like any item's.

Merge is keyed by range hash, newest block wins: a range's hash belongs to the newest decision
naming it, and an older decision keeps only the ranges no newer one names.

Where a decision's code is now, which index and render compute from the pins, never the model:
**unchanged** (some layer still changes exactly the lines the hash was taken over, by
`rangeHash`), **changed** (not all of them, but a live line at one of its anchors is still
changed), or **gone**.

## Program-written intermediates

These are written by `brief pin`, `brief index` and `brief plan` and read back by the program.
Agents read them; nobody writes them by hand.

- **pin.json**, `heph-review-brief-pin/1`: `repo` (owner/name), `trunk`, `mode` (`whole` or
  `per-layer`), and `layers`, bottom to top, each `pr`, `title`, `url`, `branch`, `base`, `head`,
  and `body` (the PR description when the brief was pinned; empty with `--layers`).
- **index.json**, `heph-review-brief-index/1`: `pin`; `layers`, each `pr`, `title`, `base`,
  `head`, `fingerprint`, `total`, `live`, `budget` (`lines`, `cards`), `live_ranges` (a RangeRef
  plus `lines`, `flags`, `symbol`, `floor`), `counted` (class to line count), `weakenings`,
  `description` (the pinned PR description) and `commits` (the range's commits, oldest first,
  each `sha`, `subject`, `body`); `index.md` quotes both as data;
  `duplicates` (pairs of LayerRef `a`, `b`); `files_touched_by_several_layers` (`path`,
  `layers`); with `--decisions`, `earlier_decisions` (each a Decision plus `status`, one of
  `unchanged`, `changed`, `gone`; `instruction`, what the decider does with it; and `now`, the
  live LayerRefs at its anchors when it changed). `index.md` is the same content as text, one
  section per layer, then "Earlier decisions" with the user's notes quoted as data.

- **plan.json**, `heph-review-brief-plan/1`, written by `brief plan --index index.json [--last
  $ST] --out $SP [--template scout-brief.md] [--part-lines 3000] [--rescout PR]...`: the scouts
  of this round. Kept in `$ST`, where the next round's `--last` reads it.

  | Field | Type | Meaning |
  | --- | --- | --- |
  | `format` | string | `heph-review-brief-plan/1` |
  | `repo` | string | owner/name |
  | `part_lines` | int | About how many live lines one scout reads |
  | `layers` | object[] | Bottom to top, each `pr`, `base`, `head`, `fingerprint`, `live` (live line count), `kept` (its scouts are last round's) and `note` (why: kept, fingerprint changed, live ranges moved, first round, `--rescout`, no live lines) |
  | `scouts` | object[] | Each `agent` (`scout-<PR>` or `scout-<PR>-<part>`), `layer`, `part` (the crate or directory it is named after, suffixed `-1`, `-2` when one was split by file; omitted for a whole layer), `ranges` (RangeRef[]: the live ranges it must read), `live` (their line count), `kept`, `brief` (the path of its brief; omitted when kept) and `out` (where its answer goes: `$SP/scouts/<agent>.json`) |

  The scouts of a layer cover exactly its live ranges, each range once; `plan` refuses to write
  a plan that does not. A layer with no live lines has no scout. A layer is kept when its
  fingerprint and its live ranges equal those in last round's plan and every one of its scouts'
  answers is in `$ST/scouts/`. With `--rescout`, `plan` amends `$SP/plan.json`: the named layers
  are planned again, every other layer keeps its entry and its files.

- **carried.json**, `heph-review-brief-carried/1`, written by `brief carry --pin pin.json --last
  $ST --out $SP [--surface surface.json] [--spec-tests names.txt]` with `carry.md`, its text.
  Carry reads last round's `$ST/triage.json` (with `$ST/audit.json` merged in, as render merges
  it), `$ST/layers/layer-N.json` and `layer-N-diffs.json` (the hashes), and `$ST/pin.json` when
  there is one. An item is **carried** when every one of its ranges still hashes as it did: the
  PageRange `hash` (`rangeHash`, the hash decisions follow; a repeated block's `-N` ordinal is
  dropped) is found again in the same layer, where it was or, after a rebase, at the nearest run
  of changed lines with that hash. A carried item keeps every field, its ranges moved to where
  they are now. It is **not carried** when a range changed or is gone, its layer left the stack,
  last round's page has no card for it, a weakening it answers is no longer found, its
  `resolved_by` lines no longer hash as they did in the resolving layer (found there as its own
  ranges are, apart from that layer's items) or that layer left the stack, a line under
  it now has a floor above its tier, or render's per-item checks refuse it at the new pins (a
  test gone, a used_by out of the file). A used_by site found neither by its snippet nor by its
  cited lines is dropped from the carried card, not a reason to uncarry it. So is a `surfaced`
  that names no item of this round's surface (with `--surface`, which must be `brief surface`'s
  output): the ids are qualified with the head, so the link survives only at the same head, and
  the board item it named, if the board raised it again, is listed open.

  | Field | Type | Meaning |
  | --- | --- | --- |
  | `format` | string | `heph-review-brief-carried/1` |
  | `items` | Item[] | The carried items, at their ranges now |
  | `not_in_code` | NotInCode[] | Last round's points that still apply: a link to a PR still in the stack (whose description did not change), to a commit still in a layer's range, or anywhere else |
  | `reads` | Read[] | Last round's reads of a carried range, moved with it: an agent's read carries for a range it covered whole |
  | `not_carried` | object[] | Each `id`, `layer`, `tier`, `title`, `claim` and `why` (string[]) |
  | `not_in_code_dropped` | object[] | A NotInCode plus `why` |
  | `used_by_dropped` | string[] | used_by sites left off carried cards |
  | `board_links_dropped` | string[] | `surfaced` links left off carried cards: the id is not in this round's surface |
  | `layers` | object[] | Each `pr`, `carried` (tier to item count), `not_carried`, `last_head` (when the head moved), `description_changed`, `uncovered` (the live ranges no carried item covers, as index's live ranges), `open_weakenings` (ids no carried verdict item, Scrutinize card or item with `resolved_by` answers) and `open_board_items` (ids no carried item carries) |

  `brief carry merge [--carried carried.json] --triage triage.json --out triage-full.json`
  writes the whole triage (`/5`, no `reopen`): the carried items not reopened, then the
  decider's; not_in_code and reads likewise. It refuses a `reopen` id no carried item has and a
  decider's item whose id is a carried item's it did not reopen. Without `--carried` (round 1) it
  refuses any `reopen` and copies. Render then checks the whole triage as it always has: coverage,
  floors, budget, weakenings, board items and card rules apply to carried items too.

**Weakening**: `id`, `kind` (`deleted-test`, `new-ignore`, `lost-assertions`,
`missing-spec-test`), `test`, `range` (optional RangeRef), `detail`. Ids are
`<kind>:<path>:<test>`, or `missing-spec-test:<test>`. A missing spec test belongs to the top
layer.

**Fingerprint**: a hash of the layer's files and its classified changed lines, without SHAs. A
rebase keeps it; a changed diff or a changed set of live lines moves it.

## The page data

`brief render` writes these into its output directory, through a temp directory swapped in
whole, so a refused render changes nothing. Every file has `format: "heph-review-brief/3"`.
Version 2 added the `settled` sum, the layer's `settled` list and the card's `earlier_round`.
Version 3 added the layer's `verdicts` list and the card's `verdict` and `escalation`, and later
the layer's `resolved` list and the card's `resolved_by`; `brief carry` still reads last round's
`/2` layer files, which have neither.

### manifest.json

| Field | Type | Meaning |
| --- | --- | --- |
| `files` | map | File name to sha256 (hex) of its bytes, for every file below except `manifest.json` and `index.html` |
| `sums` | map | Layer PR number (as a string) to its Sums |

The page refuses to draw the ledger when a file's hash or a layer's sums do not match.

**Sums**: `total` (the layer's changed lines, equal to `git diff --numstat`), `scrutinize`,
`glance`, `ai_cleared`, `ai_cleared_read_by_decider_or_stack_review`,
`ai_cleared_read_by_scout_only`, `counted`, `untriaged`, `settled`. The tiers, `counted`,
`untriaged` and `settled` sum to `total`; the two `ai_cleared_read_by_*` split `ai_cleared`.
`settled` is live lines that only items in the layer's `settled` list cover: a line any other
item covers counts at that item's tier.

### stack.json

| Field | Type | Meaning |
| --- | --- | --- |
| `repo`, `trunk`, `mode` | string | From the pin |
| `stack_key` | string | `<repo>#<bottom PR>`: what the page keys its browser state by |
| `freshness_api` | string | Where the page asks for each PR's current head |
| `layers` | LayerHead[] | Bottom to top |
| `assessment` | object, optional | The stack reviewer's `text` and `refs` |
| `decisions` | object[] | "Decisions waiting for you": `layer`, `card` (an id), `text` |
| `not_in_code` | NotInCode[] | From the triage |
| `open_cards` | int | Scrutinize cards in the stack |

**LayerHead**: the pin's layer fields (`pr`, `title`, `url`, `branch`, `base`, `head`, `body`), plus `file`
(its `layer-N.json`), `diffs_file` (its `layer-N-diffs.json`), `sums`, and `scrutinize_cards`.

### layer-N.json

One per layer, N its PR number.

| Field | Type | Meaning |
| --- | --- | --- |
| `pr` | int | |
| `sums` | Sums | |
| `live` | int | Live lines |
| `budget`, `used` | `{lines, cards}` | The Scrutinize budget, and what the cards use |
| `overflow` | bool | `used` is over `budget`. Every card is still in `cards` (I7) |
| `confirmation` | string, optional | The stack reviewer's AI-approved line |
| `cards` | Card[] | Every item of the layer, highest tier first, except the settled, the verdict and the resolved ones |
| `verdicts` | Card[] | Test points the AI decided (items with a `verdict`): not cards, off the card budget; their lines count at their tier. Shown under "Tests, decided by AI" |
| `resolved` | Card[] | Points a higher layer resolves (items with `resolved_by`): not cards, off the card budget; their lines count at their tier. Shown under "Resolved later in the stack", settled unless the user answers |
| `settled` | Card[] | Items whose every range hash the user settled in an earlier round (render `--decisions`), code unchanged. Out of the tiers and the card budget, shown under "Settled earlier" with the earlier answer |
| `untriaged` | PageRange[] | Live lines no item covers. Empty on a valid brief |
| `counted` | Counted[] | One row per file and class |
| `weakenings` | Weakening[] | What the program found |
| `fingerprint` | string | See above |

**Card**: `id`, `tier`, `reason`, `reason_title`, `title`, `context`, `claim`, `question`,
`options`, `diagram`, `examples`, `display`, `changed`
(changed lines under its ranges), `ranges` (PageRange[]), `used_by` (PageUse[]), `start_from`,
`tests` (each `name` and
`link`), `board` (BoardNote[]), `weakenings`, `provenance` (`proposed_by`, `tiered_by`,
`raised_by`), `other_layers` (each `pr`, `symbol`, `link`: other layers that change the same
function), `floors` (the flags that held a line at this tier, such as `protected`), and
`earlier_round`, optional: the user's answer on an earlier page about this code, each `decision`
(`settled` or `change`), `choice`, `note` and `code`; `verdict` (on an item in `verdicts`) and
`escalation` (on a card about a test the AI could not decide), as in the triage; `resolved_by`
(on an item in `resolved`): `layer`, `note` and `ranges` (PageRange[] in that layer, their lines
in that layer's diffs file). `code` is `unchanged` on a settled item
and on a card whose code the user asked to change and that still has it ("not done yet"), and
`changed` when the code moved since the answer ("in an earlier round you answered").

`display` is `embed` (up to 80 changed lines: the diff is in the diffs file), `links` (larger:
read the ranges in order), or `file` (a whole new or rewritten file: start from `start_from`).

**PageRange**: a RangeRef's fields, plus:

| Field | Type | Meaning |
| --- | --- | --- |
| `hash` | string | Content hash of the added and removed lines (I8). Review state follows it. A repeat of the same block gets a `-1`, `-2` suffix |
| `context` | string | Hash of the three lines on each side. A changed value with the same `hash` means "surroundings changed" |
| `anchor` | string | `path#symbol`: the range's identity across rounds |
| `link` | string | The lines in the PR's Files view, at the pinned range |
| `changed` | int | Changed lines in the range |
| `commits` | object[] | Each `sha`, `short`, `subject`, `link`: the commits in the pinned range that last touched these lines |
| `diff` | bool | Its lines are in the diffs file under `hash` |

**PageUse**: `path`, `start`, `end`, `note`, `symbol` (the function or type the site is in),
`link` (the lines on GitHub at the layer's pinned head) and `key` (its snippet in the diffs
file).

**Counted**: `path`, `class` (`test`, `moved`, `docs`, `lockfile`, `generated`, `superseded`,
`binary`, `symlink`, `submodule`, `mode`), `added`, `removed`, `link`, `moved` (the other end of
moved lines, as `path:line`), `note` (a rename, a mode change, or how many existing lockfile pins
moved).

### layer-N-diffs.json

| Field | Type | Meaning |
| --- | --- | --- |
| `pr` | int | |
| `ranges` | map | PageRange `hash` to its diff lines, including the lines with which this layer resolves a lower layer's item |
| `snippets` | map | PageUse `key` to its lines |

A diff line is a four-element array `[kind, old, new, text]`. `kind` is `" "` (context), `"+"`,
`"-"`, or `"@"` for a gap between non-adjacent lines (then `old` and `new` are 0 and `text` is
empty). `old` and `new` are the line numbers on each side, 0 where the line has none. The text is
cut from git at the pinned SHAs (I2).

A snippet line has the same shape: `kind` is `">"` for a line of the cited range and `" "` for
the three lines around it, `old` is 0 and `new` is the line number at the layer's head. The key is
a hash of the path and the lines, so a site two cards cite is stored once. The snippets are in the
diffs file, so the manifest's checksum of that file covers them.

### index.html

The page itself, `page.html` copied unchanged. It loads `manifest.json` first, then
`stack.json`, then each layer's two files on demand.

**Diagrams are the one place the page inserts generated markup.** Everything else is inserted as
text. A card's `diagram` is handed to mermaid 11.12.0, loaded from cdnjs with an SRI `integrity`
hash, initialized with `securityLevel: "strict"` and `startOnLoad: false`, and run only when the
card is drawn. Its SVG, which strict mode sanitizes, is parsed with `DOMParser`, stripped again of
scripts, `on*` attributes and `javascript:` values, and adopted as a node. This is accepted
because a picture of a flow is worth it, the source is already held to a subset with no markup,
links or directives (render refuses the rest), and the script is pinned by hash. The brief never
depends on the CDN: until mermaid draws, and whenever it fails to load or to parse, the source is
shown as preformatted text.
