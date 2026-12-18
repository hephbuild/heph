package main

import (
	"strings"
	"testing"
)

// resolvedStack is a two-layer stack: layer 1 drops an assertion from keeps
// (a weakening), layer 2 puts it back. The triage answers the weakening
// with an item layer 2 resolves; fix is layer 2's restored line.
func resolvedStack(t *testing.T, mode Mode) (st *Stack, tr *Triage, scouts []Scout, fix RangeRef) {
	t.Helper()
	st = resolvedLayers(t, mode, testsBase)
	tr, scouts = coverAll(st)
	ws := st.Weakenings(st.Layers[0])
	if len(ws) != 1 {
		t.Fatalf("layer 1's weakenings %+v, want one", ws)
	}
	cl := lineAt(t, st.Layers[1], SideNew, "        assert!(f() > 0);")
	fix = RangeRef{Path: cl.Path, Start: cl.Line, End: cl.Line}
	it := item("weak", TierAICleared, *ws[0].Range)
	it.Weakenings = []string{ws[0].ID}
	it.ResolvedBy = &ResolvedBy{Layer: 2, Ranges: []RangeRef{fix}, Note: "Layer 2 puts the assertion back in keeps."}
	tr.Items = append(tr.Items, it)
	return st, tr, scouts, fix
}

// resolvedLayers pins layer 1 (keeps loses an assertion) and layer 2, which
// writes top over it.
func resolvedLayers(t *testing.T, mode Mode, top string) *Stack {
	t.Helper()
	f := newFixture(t)
	f.write("src/lib.rs", testsBase)
	f.trunk(f.commit("base"))
	f.write("src/lib.rs", strings.Replace(testsBase, "        assert!(f() > 0);\n", "", 1))
	h1 := f.commit("layer 1: drop an assertion")
	f.write("src/lib.rs", top)
	h2 := f.commit("layer 2: put it back")
	return f.stack(mode, h1, h2)
}

func lastItem(tr *Triage) *Item { return &tr.Items[len(tr.Items)-1] }

// An item a later layer resolves carries while the resolving lines hash as
// they did, and is handed back to the decider once they change.
func Test_carry_follows_the_resolving_lines(t *testing.T) {
	st, tr, scouts, fix := resolvedStack(t, ModeWhole)
	dir := keepBriefRound(t, st, tr, scouts, nil)
	got, ok := carriedIDs(carryFrom(t, st, dir, nil))["weak"]
	if !ok || got.ResolvedBy == nil || got.ResolvedBy.Layer != 2 || len(got.ResolvedBy.Ranges) != 1 || got.ResolvedBy.Ranges[0].Start != fix.Start {
		t.Fatalf("carried %+v, want weak with layer 2's resolving line", got)
	}
	changed := resolvedLayers(t, ModeWhole, strings.Replace(testsBase, "assert!(f() > 0);", "assert!(f() >= 1);", 1))
	c := carryFrom(t, changed, dir, nil)
	if n := notCarried(c, "weak"); n == nil || !strings.Contains(strings.Join(n.Why, "; "), "in #2, which resolved it, changed") {
		t.Fatalf("not carried %+v, want weak handed back because layer 2's lines changed", c.NotCarried)
	}
}

func Test_weakening_answered_by_a_later_layer_renders(t *testing.T) {
	st, tr, scouts, _ := resolvedStack(t, ModeWhole)
	out := mustRender(t, st, RenderInput{Triage: tr, Scouts: scouts})
	pl := readLayer(t, out, 1)
	if len(pl.Resolved) != 1 || pl.Resolved[0].ID != "weak" {
		t.Fatalf("resolved %+v, want the weak item", pl.Resolved)
	}
	rb := pl.Resolved[0].ResolvedBy
	if rb == nil || rb.Layer != 2 || len(rb.Ranges) != 1 || !rb.Ranges[0].Diff || len(rb.Ranges[0].Commits) != 1 {
		t.Fatalf("resolved_by %+v, want layer 2's line with its diff and commit", rb)
	}
	for _, c := range append(pl.Cards, pl.Verdicts...) {
		if c.ID == "weak" {
			t.Fatalf("an item a later layer resolves is drawn as a card or a verdict: %+v", c)
		}
	}
	// The resolving lines' diff is in the later layer's diffs file.
	if lines := readDiffs(t, out, 2).Ranges[rb.Ranges[0].Hash]; len(lines) == 0 {
		t.Fatalf("layer 2's diffs file has no lines under %s", rb.Ranges[0].Hash)
	}
}

// A board item of any reason or tier may be carried by an item a later
// layer resolves: the second exception to I4.
func Test_board_item_carried_by_a_later_layer(t *testing.T) {
	st, tr, scouts, _ := resolvedStack(t, ModeWhole)
	id := surfacePrefix(1, st.Layers[0].Head) + "cq-1"
	surface := &Surface{Format: surfaceFormat, Items: []SurfaceItem{{ID: id, Agent: "code-quality", Layer: 1, Tier: TierScrutinize,
		Reason: "low-confidence", Claim: "keeps no longer checks f() is positive", Ranges: lastItem(tr).Ranges}}}
	lastItem(tr).Surfaced = id
	mustRender(t, st, RenderInput{Triage: tr, Scouts: scouts, Surface: surface})
	lastItem(tr).ResolvedBy = nil
	lastItem(tr).Verdict = &Verdict{Kind: VerdictNotNeeded, Reason: "Redundant."}
	_, err := render(t, st, RenderInput{Triage: tr, Scouts: scouts, Surface: surface})
	wantRefusal(t, err, `item "weak" carries board item "`+id+`" at ai-cleared, below the board's call of scrutinize`)
}

func Test_resolved_by_refusals(t *testing.T) {
	for _, c := range []struct {
		name string
		mode Mode
		edit func(rb *ResolvedBy, fix RangeRef)
		want string
	}{
		{"layer not above", ModeWhole, func(rb *ResolvedBy, _ RangeRef) { rb.Layer = 1 }, `resolved_by names layer #1, which is not above the item's layer #1`},
		{"layer not in the stack", ModeWhole, func(rb *ResolvedBy, _ RangeRef) { rb.Layer = 9 }, `resolved_by names layer #9, which is not in the stack`},
		{"range outside the later layer's diff", ModeWhole, func(rb *ResolvedBy, fix RangeRef) {
			rb.Ranges = []RangeRef{{Path: fix.Path, Start: 1, End: 1}}
		}, `item "weak" resolved_by: range src/lib.rs:1-1 (new) is outside layer #2's diff`},
		{"no range", ModeWhole, func(rb *ResolvedBy, _ RangeRef) { rb.Ranges = nil }, `resolved_by cites no range`},
		{"empty note", ModeWhole, func(rb *ResolvedBy, _ RangeRef) { rb.Note = "  " }, `resolved_by needs a note`},
		{"per-layer", ModePerLayer, func(*ResolvedBy, RangeRef) {}, `resolved_by in a per-layer brief`},
	} {
		t.Run(c.name, func(t *testing.T) {
			st, tr, scouts, fix := resolvedStack(t, c.mode)
			c.edit(lastItem(tr).ResolvedBy, fix)
			_, err := render(t, st, RenderInput{Triage: tr, Scouts: scouts})
			wantRefusal(t, err, c.want)
		})
	}
}

func Test_resolved_item_is_not_a_card(t *testing.T) {
	st, tr, scouts, _ := resolvedStack(t, ModeWhole)
	it := lastItem(tr)
	it.Tier, it.Reason = TierScrutinize, "weakened-test"
	cardText(it)
	_, err := render(t, st, RenderInput{Triage: tr, Scouts: scouts})
	wantRefusal(t, err, `item "weak": an item a later layer resolves is not a card`)
	wantRefusal(t, err, `item "weak": an item a later layer resolves asks no question`)
}

// resolvedAudit is a stack review moving item id into "Resolved later".
func resolvedAudit(id string, fix RangeRef) *Audit {
	return &Audit{Format: auditFormat, Assessment: Assessment{Text: "Layer 2 restores what layer 1 drops.", Refs: []LayerRef{{Layer: 2, RangeRef: fix}}},
		ResolvedLater: []ResolvedLater{{ID: id, Layer: 2, Ranges: []RangeRef{fix}, Note: "Layer 2 puts the assertion back."}}}
}

// The stack reviewer moves a Scrutinize card into "Resolved later": the
// only way it moves anything down.
func Test_audit_resolved_later_moves_a_card(t *testing.T) {
	st, tr, scouts, fix := resolvedStack(t, ModeWhole)
	it := lastItem(tr)
	it.ResolvedBy = nil
	it.Tier, it.Reason = TierScrutinize, "weakened-test"
	it.Escalation = "Which behavior is right is the user's call."
	cardText(it)
	out := mustRender(t, st, RenderInput{Triage: tr, Scouts: scouts, Audit: resolvedAudit("weak", fix)})
	pl := readLayer(t, out, 1)
	if len(pl.Resolved) != 1 || pl.Resolved[0].ID != "weak" || pl.Resolved[0].Tier != TierGlance || pl.Resolved[0].Question != "" {
		t.Fatalf("resolved %+v, want the card moved down to a glance item", pl.Resolved)
	}
	for _, c := range pl.Cards {
		if c.ID == "weak" {
			t.Fatalf("the moved card is still a card: %+v", c)
		}
	}
	if pl.Used.Cards != 0 {
		t.Fatalf("a resolved item uses the card budget: %+v", pl.Used)
	}
}

func Test_audit_resolved_later_refusals(t *testing.T) {
	st, tr, scouts, fix := resolvedStack(t, ModeWhole)
	lastItem(tr).ResolvedBy = nil
	lastItem(tr).Verdict = &Verdict{Kind: VerdictNotNeeded, Reason: "Redundant."}
	_, err := render(t, st, RenderInput{Triage: tr, Scouts: scouts, Audit: resolvedAudit("nope", fix)})
	wantRefusal(t, err, `stack review resolves item "nope" later, which the triage does not have`)

	st, tr, scouts, fix = resolvedStack(t, ModeWhole)
	lastItem(tr).ResolvedBy = nil
	lastItem(tr).Verdict = &Verdict{Kind: VerdictNotNeeded, Reason: "Redundant."}
	a := resolvedAudit("weak", fix)
	a.ResolvedLater[0].Ranges = []RangeRef{{Path: "src/lib.rs", Start: 1, End: 1}}
	_, err = render(t, st, RenderInput{Triage: tr, Scouts: scouts, Audit: a})
	wantRefusal(t, err, `item "weak" resolved_by: range src/lib.rs:1-1 (new) is outside layer #2's diff`)

	st, tr, scouts, fix = resolvedStack(t, ModeWhole) // render's merge moved the item
	lastItem(tr).ResolvedBy = nil
	a = resolvedAudit("weak", fix)
	a.ResolvedLater[0].Layer = 1
	_, err = render(t, st, RenderInput{Triage: tr, Scouts: scouts, Audit: a})
	wantRefusal(t, err, `resolved_by names layer #1, which is not above the item's layer #1`)
}
