package main

import (
	"fmt"
	"strings"
)

// The files the model stages write. Every one is data the program checks;
// none of them carries a diff, a SHA or a line count (I2).

const (
	triageFormat = "heph-review-brief-triage/5"
	// triageFormat4 and triageFormat3 are last round's triage as `brief
	// carry` may still find it in $ST. /4 only added reopen, and /5 added
	// verdict and escalation, so an older file reads the same; carry then
	// refuses to carry a weakened-test card that has no escalation, which
	// hands it back to the decider as a verdict to write.
	triageFormat4 = "heph-review-brief-triage/4"
	triageFormat3 = "heph-review-brief-triage/3"
	auditFormat   = "heph-review-brief-audit/2"
	surfaceFormat = "heph-review-brief-surface/1"
	scoutFormat   = "heph-review-brief-scout/1"
)

// RangeRef is a `file:line-range` on one side of a layer's diff.
type RangeRef struct {
	Path  string `json:"path"`
	Side  Side   `json:"side,omitempty"` // new (default) or old, for removed lines
	Start int    `json:"start"`
	End   int    `json:"end"`
	Note  string `json:"note,omitempty"` // what this range holds, for a linked card
}

func (r RangeRef) side() Side {
	if r.Side == "" {
		return SideNew
	}
	return r.Side
}

func (r RangeRef) String() string {
	return fmt.Sprintf("%s:%d-%d (%s)", r.Path, r.Start, r.End, r.side())
}

func (r RangeRef) covers(l Loc) bool {
	return r.Path == l.Path && r.side() == l.Side && r.Start <= l.Line && l.Line <= r.End
}

// TestRef names a test that pins a card's behavior.
type TestRef struct {
	Name string `json:"name"`
	Path string `json:"path,omitempty"`
}

// BoardNote is what a board agent said about a card's code.
type BoardNote struct {
	Agent  string `json:"agent"`
	Said   string `json:"said"`
	Status string `json:"status"` // fixed, overruled, open
}

// Item is one card or group: a tier, a reason, a claim and the ranges it is
// about (I12). Title, context, example and used_by are written for a
// reviewer who has not read the code: what changed, what it is for, what
// reaches it and how it shows up.
type Item struct {
	ID       string     `json:"id"`
	Layer    int        `json:"layer"`
	Tier     Tier       `json:"tier"`
	Reason   string     `json:"reason,omitempty"`
	Title    string     `json:"title,omitempty"`
	Context  string     `json:"context,omitempty"`
	Claim    string     `json:"claim"`
	Question string     `json:"question,omitempty"`
	Options  []Option   `json:"options,omitempty"` // what each answer to the question costs
	Diagram  string     `json:"diagram,omitempty"` // Mermaid source, from a small allowed subset
	Examples []Example  `json:"examples,omitempty"`
	Ranges   []RangeRef `json:"ranges"`
	UsedBy   []RangeRef `json:"used_by,omitempty"` // sites at the layer's head that use the changed code

	StartFrom  []string    `json:"start_from,omitempty"` // for a whole new file: the functions to read first
	Tests      []TestRef   `json:"tests,omitempty"`
	Board      []BoardNote `json:"board,omitempty"`
	Weakenings []string    `json:"weakenings,omitempty"`
	Surfaced   string      `json:"surfaced,omitempty"` // the surface item this carries
	ProposedBy string      `json:"proposed_by"`
	TieredBy   string      `json:"tiered_by,omitempty"`
	RaisedBy   string      `json:"raised_by,omitempty"`
	// Verdict makes the item a test point the AI decided: no question, no
	// card; the page lists it under "Tests, decided by AI".
	Verdict *Verdict `json:"verdict,omitempty"`
	// Escalation says why the AI cannot decide a test point itself. A
	// Scrutinize card whose reason is weakened-test needs one.
	Escalation string `json:"escalation,omitempty"`
	// ResolvedBy says a later layer of the stack resolves this item's point:
	// a stack is reviewed as one change merged at once, so the item is no
	// card; the page lists it under "Resolved later in the stack".
	ResolvedBy *ResolvedBy `json:"resolved_by,omitempty"`
}

// ResolvedBy is the later layer that resolves an item's point and the lines
// in that layer's diff that do it: a fix, the missing test, the change that
// makes the point moot, or a corrected description's code.
type ResolvedBy struct {
	Layer  int        `json:"layer"`
	Ranges []RangeRef `json:"ranges"`
	Note   string     `json:"note"` // how those lines resolve it, at most verdictCap characters
}

// The kinds of verdict on a test point.
const (
	VerdictCovered   = "covered"    // a test at the head covers it; Item.Tests names it
	VerdictAddTest   = "add-test"   // a test must be added or fixed; Ask says what it asserts
	VerdictNotNeeded = "not-needed" // no test is needed (or the spec name is not a real test)
)

// verdictRank orders the kinds for promote-only (I4): the stack reviewer
// may turn covered or not-needed into add-test, never the reverse.
func verdictRank(kind string) int {
	switch kind {
	case VerdictCovered, VerdictNotNeeded:
		return 1
	case VerdictAddTest:
		return 2
	}
	return 0
}

// Verdict is the AI's decision on a test point: a weakening, a coverage gap
// a board agent or a scout raised, or any other "X is untested".
type Verdict struct {
	Kind   string `json:"kind"`
	Reason string `json:"reason"`        // why, at most verdictCap characters
	Ask    string `json:"ask,omitempty"` // add-test only: what the test asserts, and where
}

// verdictCap caps a verdict's reason and ask, and an escalation.
const verdictCap = 300

// answersWeakening says whether an item listing a weakening answers it: a
// verdict item, a Scrutinize card (escalated, or about the behavior), or an
// item a later layer resolves (it restores the test).
func (it *Item) answersWeakening() bool {
	return it.Verdict != nil || it.Tier == TierScrutinize || it.ResolvedBy != nil
}

// carriesBoardItem says whether an item that names a surface item carries it
// at a tier the board allows: never below the agent's call (I4), with two
// exceptions. A verdict item may carry a weakened-test item, and an item a
// later layer resolves may carry any board item, whatever their tiers.
func (it *Item) carriesBoardItem(s *SurfaceItem) bool {
	return it.Tier >= s.Tier || (it.Verdict != nil && s.Reason == "weakened-test") || it.ResolvedBy != nil
}

// Option is one answer to a card's question and what follows from it.
// Change says whether the answer asks for a code change: picking one that
// does not settles the card, picking one that does requests the change.
type Option struct {
	Choice string `json:"choice"`
	Impact string `json:"impact"`
	Change bool   `json:"change"`
}

// Example is a concrete picture of how a change shows up: an error message,
// CLI output, a BUILD snippet, or one side of a before/after.
type Example struct {
	Label string `json:"label"`
	Text  string `json:"text"`
}

// Read is the ranges an agent reports it read.
type Read struct {
	Agent  string     `json:"agent"`
	Layer  int        `json:"layer"`
	Ranges []RangeRef `json:"ranges"`
}

// NotInCode is a point with no code to show (I12): not a card.
type NotInCode struct {
	Text string `json:"text"`
	Link string `json:"link"`
}

// Triage is the decider's answer. In round 2 and later it holds only the
// new and changed items; `brief carry merge` adds the carried ones.
type Triage struct {
	Format    string      `json:"format"`
	Items     []Item      `json:"items"`
	NotInCode []NotInCode `json:"not_in_code,omitempty"`
	Reads     []Read      `json:"reads"`
	// Reopen names carried items the decider takes back to judge again:
	// merge drops them from the carried set, and the decider writes them
	// anew (under the same id or another) or lets their lines go to other
	// items. Only merge reads it; render refuses a triage that has it.
	Reopen []string `json:"reopen,omitempty"`
}

// Assessment is the stack reviewer's paragraph; every statement cites code.
type Assessment struct {
	Text string     `json:"text"`
	Refs []LayerRef `json:"refs"`
}

// LayerRef is a range in a named layer.
type LayerRef struct {
	Layer int `json:"layer"`
	RangeRef
}

// Promotion raises an item's tier. A promotion can never lower one (I4).
// One that raises an item to Scrutinize supplies what the card needs and the
// item lacks: reason, title, context, question and options. Raising a
// verdict item to Scrutinize makes it a card (an escalation, which needs
// Escalation when its reason is weakened-test); Verdict turns a covered or
// not-needed verdict into add-test, at the same tier.
type Promotion struct {
	Item       string   `json:"item"`
	Tier       Tier     `json:"tier"`
	Note       string   `json:"note"`
	Reason     string   `json:"reason,omitempty"`
	Title      string   `json:"title,omitempty"`
	Context    string   `json:"context,omitempty"`
	Question   string   `json:"question,omitempty"`
	Options    []Option `json:"options,omitempty"`
	Escalation string   `json:"escalation,omitempty"`
	Verdict    *Verdict `json:"verdict,omitempty"`
}

// ResolvedLater is the stack reviewer moving a card or an item into
// "Resolved later in the stack": a later layer resolves its point. It is the
// only way the reviewer moves anything down, and it must cite the lines.
type ResolvedLater struct {
	ID     string     `json:"id"`
	Layer  int        `json:"layer"`
	Ranges []RangeRef `json:"ranges"`
	Note   string     `json:"note"`
}

// Confirmation is the stack reviewer approving a layer's AI-cleared tier.
type Confirmation struct {
	Layer int    `json:"layer"`
	Note  string `json:"note"`
}

// Audit is the stack reviewer's answer.
type Audit struct {
	Format        string         `json:"format"`
	Assessment    Assessment     `json:"assessment"`
	Promotions    []Promotion    `json:"promotions,omitempty"`
	Items         []Item         `json:"items,omitempty"`
	Confirmations []Confirmation `json:"confirmations,omitempty"`
	// ResolvedLater moves cards and items a later layer resolves.
	ResolvedLater []ResolvedLater `json:"resolved_later,omitempty"`
	Reads         []Read          `json:"reads"`
}

// SurfaceItem is what a board agent asked the user to see.
type SurfaceItem struct {
	ID       string     `json:"id"`
	Agent    string     `json:"agent"`
	Layer    int        `json:"layer"`
	Tier     Tier       `json:"tier"` // the board's own call: the card's floor
	Reason   string     `json:"reason"`
	Claim    string     `json:"claim"`
	Question string     `json:"question,omitempty"`
	Status   string     `json:"status,omitempty"`
	Ranges   []RangeRef `json:"ranges"`
}

// Surface is what `/board review` wrote on the pushed SHA.
type Surface struct {
	Format string        `json:"format"`
	Items  []SurfaceItem `json:"items"`
	Vouch  []Read        `json:"vouched,omitempty"`
}

// ScoutCandidate is a change a scout proposes the decider look at.
// Its context, examples, diagram and used_by are proposals for the decider's
// card; render checks them only once the decider has written them there.
type ScoutCandidate struct {
	Claim    string     `json:"claim"`
	Reason   string     `json:"reason,omitempty"`
	Tier     Tier       `json:"tier"`
	Why      string     `json:"why,omitempty"`
	Context  string     `json:"context,omitempty"`
	Examples []Example  `json:"examples,omitempty"`
	Diagram  string     `json:"diagram,omitempty"`
	Ranges   []RangeRef `json:"ranges"`
	UsedBy   []RangeRef `json:"used_by,omitempty"`
	// Verdict and Tests are a test point's proposal: the scout's call on
	// it, and the tests it found covering it, for the decider to check.
	Verdict *Verdict  `json:"verdict,omitempty"`
	Tests   []TestRef `json:"tests,omitempty"`
}

// Scout is one scout's answer for (part of) one layer.
type Scout struct {
	Format     string           `json:"format"`
	Agent      string           `json:"agent"`
	Layer      int              `json:"layer"`
	Candidates []ScoutCandidate `json:"candidates"`
	Reads      []RangeRef       `json:"reads"`
}

// Reason is one entry of the closed list: every card says which rule put
// it in front of the user.
type Reason struct {
	Slug, Title string
}

var Reasons = []Reason{
	{"cache-key", "Cache key"},
	{"stored-format", "Stored format"},
	{"concurrency", "Concurrency and lifetimes"},
	{"engine-flow", "Engine flow"},
	{"compatibility", "Compatibility"},
	{"security", "Security and trust"},
	{"hermeticity", "Hermeticity"},
	{"unsafe-seam", "Unsafe and the plugin seam"},
	{"platform", "Platform divergence"},
	{"decision", "A decision made for you"},
	{"low-confidence", "Low confidence"},
	{"weakened-test", "Weakened test"},
	{"stack-design", "Stack design"},
}

func reasonTitle(slug string) (string, bool) {
	for _, r := range Reasons {
		if r.Slug == slug {
			return r.Title, true
		}
	}
	return "", false
}

// Refusals collects every reason render will not finish, so the triage
// agent fixes them in one round.
type Refusals []string

func (r *Refusals) add(format string, args ...any) { *r = append(*r, fmt.Sprintf(format, args...)) }

func (r Refusals) Error() string {
	return fmt.Sprintf("render refused (%d):\n  - %s", len(r), strings.Join(r, "\n  - "))
}

// checkRange refuses a range outside the layer's pinned diff: a file the
// layer does not change on that side, an inverted range, a line past the
// file's end, or a range holding none of the layer's changed lines.
func (st *Stack) checkRange(d *LayerData, r RangeRef, where string, ref *Refusals) {
	side := r.side()
	if side != SideNew && side != SideOld {
		ref.add("%s: range %s: side %q is neither new nor old", where, r, r.Side)
		return
	}
	if r.Start < 1 || r.End < r.Start {
		ref.add("%s: range %s is empty or inverted", where, r)
		return
	}
	f := d.File(r.Path, side)
	if f == nil {
		ref.add("%s: range %s is outside layer #%d's diff: the layer does not change %s on the %s side", where, r, d.PR, r.Path, side)
		return
	}
	rev := d.Head
	if side == SideOld {
		rev = d.Base
	}
	if n := len(st.git.Lines(rev, r.Path)); r.End > n {
		ref.add("%s: range %s runs past the end of %s (%d lines on the %s side)", where, r, r.Path, n, side)
		return
	}
	for _, cl := range f.Lines {
		if r.covers(cl.Loc) {
			return
		}
	}
	ref.add("%s: range %s is outside layer #%d's diff: it holds none of the layer's changed lines", where, r, d.PR)
}

func (st *Stack) layer(pr int) *LayerData {
	for _, d := range st.Layers {
		if d.PR == pr {
			return d
		}
	}
	return nil
}

// checkItem applies every per-item refusal.
func (st *Stack) checkItem(it *Item, ref *Refusals) {
	where := fmt.Sprintf("item %q", it.ID)
	if it.ID == "" {
		ref.add("an item has no id (claim %q)", it.Claim)
	}
	d := st.layer(it.Layer)
	if d == nil {
		ref.add("%s: layer #%d is not in the stack", where, it.Layer)
		return
	}
	if it.Tier == TierNone {
		ref.add("%s: no tier", where)
	}
	if strings.TrimSpace(it.Claim) == "" {
		ref.add("%s: no claim", where)
	}
	if it.Reason != "" {
		if _, ok := reasonTitle(it.Reason); !ok {
			ref.add("%s: reason %q is not in the closed list", where, it.Reason)
		}
	}
	if it.Tier == TierScrutinize {
		if it.Reason == "" {
			ref.add("%s: a Scrutinize card needs a reason", where)
		}
		if strings.TrimSpace(it.Question) == "" && it.Verdict == nil {
			ref.add("%s: a Scrutinize card needs a question", where)
		}
	}
	checkVerdict(it, where, ref)
	st.checkResolvedBy(it, where, ref)
	st.checkCard(d, it, where, ref)
	if len(it.Ranges) == 0 {
		ref.add("%s: no code range: every card is rooted in code (I12); a point with no code goes in not_in_code", where)
	}
	for _, r := range it.Ranges {
		st.checkRange(d, r, where, ref)
	}
	for _, t := range it.Tests {
		found, ignored := st.testExists(d.Head, t)
		switch {
		case !found:
			ref.add("%s: test %q does not exist at #%d's head %s", where, t.Name, d.PR, short(d.Head))
		case ignored:
			ref.add("%s: test %q is ignored at #%d's head, so it pins nothing", where, t.Name, d.PR)
		}
	}
	for _, b := range it.Board {
		switch b.Status {
		case "fixed", "overruled", "open":
		default:
			ref.add("%s: board note from %s has status %q (want fixed, overruled or open)", where, b.Agent, b.Status)
		}
	}
}

// checkVerdict applies the test-point rules: a verdict item is decided, not
// asked, and a weakened-test card exists only when the AI cannot decide.
func checkVerdict(it *Item, where string, ref *Refusals) {
	capped := func(field, s string) {
		if n := runes(s); n > verdictCap {
			ref.add("%s: %s is %d characters, over the cap of %d", where, field, n, verdictCap)
		}
	}
	capped("escalation", it.Escalation)
	if v := it.Verdict; v != nil {
		switch v.Kind {
		case VerdictCovered, VerdictAddTest, VerdictNotNeeded:
		default:
			ref.add("%s: verdict kind %q (want %s, %s or %s)", where, v.Kind, VerdictCovered, VerdictAddTest, VerdictNotNeeded)
		}
		if it.Tier == TierScrutinize {
			ref.add("%s: a verdict item is decided, not asked: its tier is glance or ai-cleared. If the AI cannot decide, write a Scrutinize card with escalation instead", where)
		}
		if strings.TrimSpace(it.Question) != "" || len(it.Options) > 0 {
			ref.add("%s: a verdict item asks no question: drop question and options", where)
		}
		if it.Escalation != "" {
			ref.add("%s: a verdict item has no escalation: it is decided", where)
		}
		if strings.TrimSpace(v.Reason) == "" {
			ref.add("%s: the verdict needs a reason: why the test point is %s", where, v.Kind)
		}
		capped("the verdict's reason", v.Reason)
		capped("the verdict's ask", v.Ask)
		switch {
		case v.Kind == VerdictAddTest && strings.TrimSpace(v.Ask) == "":
			ref.add("%s: an add-test verdict needs ask: what the new or fixed test must assert, and in which layer or crate", where)
		case v.Kind != VerdictAddTest && v.Ask != "":
			ref.add("%s: only an add-test verdict has ask", where)
		}
		if v.Kind == VerdictCovered && len(it.Tests) == 0 {
			ref.add("%s: a covered verdict names the covering tests in tests", where)
		}
		return
	}
	switch {
	case it.Tier == TierScrutinize && it.Reason == "weakened-test" && strings.TrimSpace(it.Escalation) == "":
		ref.add("%s: a weakened-test card needs escalation: why the AI cannot decide the test point itself. Otherwise write a verdict item (covered, add-test or not-needed); when the question is about behavior, use the behavior's reason", where)
	case it.Escalation != "" && it.Tier != TierScrutinize:
		ref.add("%s: escalation is only on a Scrutinize card", where)
	}
}

// layerIndex is a layer's position in the stack, bottom first; -1 when the
// stack does not have it.
func (st *Stack) layerIndex(pr int) int {
	for i, d := range st.Layers {
		if d.PR == pr {
			return i
		}
	}
	return -1
}

// checkResolvedBy applies the whole-stack rule: an item a later layer
// resolves names a layer strictly above its own and the lines of that
// layer's diff that resolve it, says how, and asks nothing. A stack merged
// one layer at a time (per-layer mode) has no such item: each layer lands on
// its own, so a later fix does not reach it.
func (st *Stack) checkResolvedBy(it *Item, where string, ref *Refusals) {
	rb := it.ResolvedBy
	if rb == nil {
		return
	}
	if st.Pin.Mode == ModePerLayer {
		ref.add("%s: resolved_by in a per-layer brief: each layer merges on its own, so a later layer resolves nothing below it. Judge the item on its own layer", where)
		return
	}
	if it.Tier == TierScrutinize {
		ref.add("%s: an item a later layer resolves is not a card: its tier is glance or ai-cleared", where)
	}
	if strings.TrimSpace(it.Question) != "" || len(it.Options) > 0 {
		ref.add("%s: an item a later layer resolves asks no question: drop question and options", where)
	}
	if it.Verdict != nil {
		ref.add("%s: an item has a verdict or resolved_by, not both: when a later layer adds the test, write resolved_by", where)
	}
	if it.Escalation != "" {
		ref.add("%s: an item a later layer resolves has no escalation", where)
	}
	if strings.TrimSpace(rb.Note) == "" {
		ref.add("%s: resolved_by needs a note: how layer #%d's lines resolve the point", where, rb.Layer)
	}
	if n := runes(rb.Note); n > verdictCap {
		ref.add("%s: resolved_by's note is %d characters, over the cap of %d", where, n, verdictCap)
	}
	below, above := st.layerIndex(it.Layer), st.layerIndex(rb.Layer)
	h := st.layer(rb.Layer)
	switch {
	case h == nil:
		ref.add("%s: resolved_by names layer #%d, which is not in the stack", where, rb.Layer)
		return
	case above <= below:
		ref.add("%s: resolved_by names layer #%d, which is not above the item's layer #%d in the stack", where, rb.Layer, it.Layer)
		return
	}
	if len(rb.Ranges) == 0 {
		ref.add("%s: resolved_by cites no range: name the lines of layer #%d's diff that resolve the point", where, rb.Layer)
	}
	for _, r := range rb.Ranges {
		st.checkRange(h, r, where+" resolved_by", ref)
	}
}

// resolveLater applies the stack reviewer's resolved_later entries: each
// moves a card or an item into "Resolved later in the stack". A card loses
// its question, a verdict item its verdict; the checks of resolved_by apply
// to what it becomes.
func resolveLater(byID map[string]*Item, rls []ResolvedLater, ref *Refusals) {
	for _, rl := range rls {
		it, ok := byID[rl.ID]
		switch {
		case !ok:
			ref.add("stack review resolves item %q later, which the triage does not have", rl.ID)
			continue
		case it.ResolvedBy != nil:
			ref.add("stack review resolves item %q later, which already names layer #%d as resolving it", rl.ID, it.ResolvedBy.Layer)
			continue
		}
		it.ResolvedBy = &ResolvedBy{Layer: rl.Layer, Ranges: rl.Ranges, Note: rl.Note}
		if it.Tier == TierScrutinize {
			it.Tier = TierGlance
		}
		it.Question, it.Options, it.Escalation, it.Verdict = "", nil, "", nil
		it.TieredBy = "stack-review: resolved later"
	}
}

// Merge applies the stack reviewer's answer to the triage: new items are
// added, promotions raise a tier, and nothing lowers one (I4), except an
// item a later layer resolves (resolved_later).
func Merge(t *Triage, a *Audit, ref *Refusals) {
	if a == nil {
		return
	}
	byID := map[string]*Item{}
	for i := range t.Items {
		byID[t.Items[i].ID] = &t.Items[i]
	}
	for _, p := range a.Promotions {
		it, ok := byID[p.Item]
		if !ok {
			ref.add("stack review promotes item %q, which the triage does not have", p.Item)
			continue
		}
		if p.Tier < it.Tier {
			ref.add("stack review would lower item %q from %s to %s: it can only promote (I4)", p.Item, it.Tier, p.Tier)
			continue
		}
		if p.Verdict != nil {
			switch {
			case it.Verdict == nil:
				ref.add("stack review changes the verdict of item %q, which has none", p.Item)
				continue
			case p.Tier == TierScrutinize:
				ref.add("stack review both escalates item %q to a card and changes its verdict: do one", p.Item)
				continue
			case verdictRank(p.Verdict.Kind) <= verdictRank(it.Verdict.Kind):
				ref.add("stack review would change item %q's verdict from %s to %s: it can only turn covered or not-needed into add-test (I4)", p.Item, it.Verdict.Kind, p.Verdict.Kind)
				continue
			}
			v := *p.Verdict
			it.Verdict = &v
			it.RaisedBy = "stack-review: " + p.Note
		}
		if p.Tier > it.Tier {
			it.Tier = p.Tier
			it.RaisedBy = "stack-review: " + p.Note
			if p.Tier == TierScrutinize && it.Verdict != nil {
				// Escalated: the test point becomes a card asking the user.
				it.Verdict = nil
			}
			if it.Escalation == "" {
				it.Escalation = p.Escalation
			}
			if it.Reason == "" {
				it.Reason = p.Reason
			}
			if it.Title == "" {
				it.Title = p.Title
			}
			if it.Context == "" {
				it.Context = p.Context
			}
			if it.Question == "" {
				it.Question = p.Question
			}
			if len(it.Options) == 0 {
				it.Options = p.Options
			}
		}
	}
	promoted := map[string]bool{}
	for _, p := range a.Promotions {
		promoted[p.Item] = true
	}
	for _, rl := range a.ResolvedLater {
		if promoted[rl.ID] {
			ref.add("stack review both promotes item %q and resolves it later: do one", rl.ID)
		}
	}
	resolveLater(byID, a.ResolvedLater, ref)
	for _, it := range a.Items {
		if it.ProposedBy == "" {
			it.ProposedBy = "stack-review"
		}
		if it.TieredBy == "" {
			it.TieredBy = "stack-review"
		}
		t.Items = append(t.Items, it)
	}
	t.Reads = append(t.Reads, a.Reads...)
}

// lineTiers is the tier of each live line: the highest tier of any item
// covering it, so a line counts once (I1).
func lineTiers(d *LayerData, items []Item) map[*CLine]Tier {
	tiers := map[*CLine]Tier{}
	for _, it := range items {
		if it.Layer != d.PR {
			continue
		}
		for _, r := range it.Ranges {
			f := d.File(r.Path, r.side())
			if f == nil {
				continue
			}
			for _, cl := range f.Lines {
				if cl.Class == ClassLive && r.covers(cl.Loc) && it.Tier > tiers[cl] {
					tiers[cl] = it.Tier
				}
			}
		}
	}
	return tiers
}

// Validate runs every cross-item check. It returns the untriaged live
// lines separately: they are shown, not just refused (I1).
func (st *Stack) Validate(t *Triage, surface *Surface, scouts []Scout, weak map[int][]Weakening) (untriaged map[int][]*CLine, ref Refusals) {
	ids := map[string]bool{}
	for i := range t.Items {
		it := &t.Items[i]
		if ids[it.ID] {
			ref.add("item id %q is used twice", it.ID)
		}
		ids[it.ID] = true
		st.checkItem(it, &ref)
	}
	for _, n := range t.NotInCode {
		if strings.TrimSpace(n.Text) == "" || n.Link == "" {
			ref.add("a not_in_code point needs text and a link to where it was raised")
		}
	}
	// Board items: carried, and never below the board's own call.
	if surface != nil {
		board := map[string]bool{}
		for _, s := range surface.Items {
			board[s.ID] = true
		}
		for _, it := range t.Items {
			if it.Surfaced != "" && !board[it.Surfaced] {
				ref.add("item %q carries board item %q, which is not in this round's surface: an earlier round's id names another finding", it.ID, it.Surfaced)
			}
		}
		for _, s := range surface.Items {
			var carried *Item
			for i := range t.Items {
				if t.Items[i].Surfaced == s.ID {
					carried = &t.Items[i]
				}
			}
			switch {
			case carried == nil:
				ref.add("board item %q (%s: %q) has no card", s.ID, s.Agent, s.Claim)
			case !carried.carriesBoardItem(&s):
				ref.add("item %q carries board item %q at %s, below the board's call of %s", carried.ID, s.ID, carried.Tier, s.Tier)
			}
		}
	}
	// Weakenings: every one the program found is answered by a verdict item
	// or a Scrutinize card that lists it.
	for pr, ws := range weak {
		for _, w := range ws {
			ok := false
			for i := range t.Items {
				it := &t.Items[i]
				if it.Layer != pr || !it.answersWeakening() {
					continue
				}
				for _, id := range it.Weakenings {
					ok = ok || id == w.ID
				}
			}
			if !ok {
				ref.add("layer #%d: weakening %s (%s) has no answer: list it in weakenings of a verdict item, or of a Scrutinize card when the AI cannot decide", pr, w.ID, w.Detail)
			}
		}
	}
	known := map[string]bool{}
	for _, ws := range weak {
		for _, w := range ws {
			known[w.ID] = true
		}
	}
	for _, it := range t.Items {
		for _, id := range it.Weakenings {
			if !known[id] {
				ref.add("item %q cites weakening %q, which the program did not find", it.ID, id)
			}
		}
	}
	untriaged = map[int][]*CLine{}
	for _, d := range st.Layers {
		tiers := lineTiers(d, t.Items)
		for _, cl := range d.Lines() {
			if cl.Class != ClassLive {
				continue
			}
			tier, ok := tiers[cl]
			if !ok {
				untriaged[d.PR] = append(untriaged[d.PR], cl)
				continue
			}
			if tier < cl.Floor {
				ref.add("layer #%d: %s:%d (%s) is %s, below its floor of %s (%s)", d.PR, cl.Path, cl.Line, cl.Side, tier, cl.Floor, strings.Join(cl.Flags, ", "))
			}
		}
		// Scouts: their reported reads cover every live line of the layer.
		var reads []RangeRef
		scouted := false
		for _, s := range scouts {
			if s.Layer == d.PR {
				scouted = true
				reads = append(reads, s.Reads...)
			}
		}
		if d.LiveLines() > 0 {
			if !scouted {
				ref.add("layer #%d: no scout answer", d.PR)
			} else if miss := uncovered(d, reads); len(miss) > 0 {
				ref.add("layer #%d: the scouts' reported reads miss %d live lines, first %s:%d (%s)", d.PR, len(miss), miss[0].Path, miss[0].Line, miss[0].Side)
			}
		}
	}
	return untriaged, ref
}

func uncovered(d *LayerData, reads []RangeRef) []*CLine { return uncoveredWithin(d, nil, reads) }

// uncoveredWithin is the layer's live lines that no read covers, limited to
// the lines within covers when within is not nil (a scout's planned part).
func uncoveredWithin(d *LayerData, within, reads []RangeRef) []*CLine {
	var out []*CLine
	for _, cl := range d.Lines() {
		if cl.Class != ClassLive {
			continue
		}
		if within != nil && !anyCovers(within, cl.Loc) {
			continue
		}
		if !anyCovers(reads, cl.Loc) {
			out = append(out, cl)
		}
	}
	return out
}

func anyCovers(rs []RangeRef, l Loc) bool {
	for _, r := range rs {
		if r.covers(l) {
			return true
		}
	}
	return false
}

// checkScoutFormat is the format check render and check-scout share.
func checkScoutFormat(s *Scout, ref *Refusals) {
	if s.Format != scoutFormat {
		ref.add("scout %s: format %q, want %q", s.Agent, s.Format, scoutFormat)
	}
}
