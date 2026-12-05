package main

import (
	"os"
	"path/filepath"
	"strings"
	"testing"
)

// keepRound renders a round and keeps it as SKILL.md's state block does:
// the triage as the decider wrote it, the page's layer files and the pin.
func keepBriefRound(t *testing.T, st *Stack, tr *Triage, scouts []Scout, dec *DecisionsFile) string {
	t.Helper()
	dir := t.TempDir()
	if err := writeJSON(filepath.Join(dir, "triage.json"), tr); err != nil {
		t.Fatal(err)
	}
	out := mustRender(t, st, RenderInput{Triage: tr, Scouts: scouts, Decisions: dec})
	if err := os.MkdirAll(filepath.Join(dir, "layers"), 0o755); err != nil {
		t.Fatal(err)
	}
	files, _ := filepath.Glob(filepath.Join(out, "layer-*.json"))
	for _, f := range files {
		b, err := os.ReadFile(f)
		if err != nil {
			t.Fatal(err)
		}
		if err := os.WriteFile(filepath.Join(dir, "layers", filepath.Base(f)), b, 0o644); err != nil {
			t.Fatal(err)
		}
	}
	if err := writeJSON(filepath.Join(dir, "pin.json"), st.Pin); err != nil {
		t.Fatal(err)
	}
	return dir
}

// carryFrom runs carry over a kept round and reads carried.json back, as
// merge does.
func carryFrom(t *testing.T, st *Stack, dir string, surface *Surface) *Carried {
	t.Helper()
	in, err := LoadCarryInput(dir)
	if err != nil {
		t.Fatal(err)
	}
	in.Surface = surface
	p := filepath.Join(t.TempDir(), "carried.json")
	if err := writeJSON(p, st.Carry(in)); err != nil {
		t.Fatal(err)
	}
	var c Carried
	if err := readJSON(p, &c); err != nil {
		t.Fatal(err)
	}
	return &c
}

func carriedIDs(c *Carried) map[string]Item {
	m := map[string]Item{}
	for _, it := range c.Items {
		m[it.ID] = it
	}
	return m
}

func notCarried(c *Carried, id string) *NotCarried {
	for i := range c.NotCarried {
		if c.NotCarried[i].ID == id {
			return &c.NotCarried[i]
		}
	}
	return nil
}

func mustMerge(t *testing.T, c *Carried, tr *Triage) *Triage {
	t.Helper()
	full, err := MergeCarried(c, tr)
	if err != nil {
		t.Fatal(err)
	}
	return full
}

func emptyTriage() *Triage { return &Triage{Format: triageFormat} }

func scoutsOf(st *Stack) []Scout { _, s := coverAll(st); return s }

func round1(b *basic) *Triage {
	util := item("util", TierScrutinize, b.utilAdded)
	util.UsedBy = []RangeRef{{Path: "src/util.rs", Start: 1, End: 1, Note: "the function before it"}}
	tr, _ := b.triage(util, item("core", TierGlance, b.coreAdded))
	tr.Reads = []Read{{Agent: "decider", Layer: 1, Ranges: []RangeRef{b.utilAdded}}}
	tr.NotInCode = []NotInCode{{Text: "kept", Link: "https://github.com/o/r/pull/1"}, {Text: "gone", Link: "https://github.com/o/r/pull/9"}}
	return tr
}

func Test_carry_keeps_every_item_of_an_unchanged_layer(t *testing.T) {
	b := basicStack(t)
	_, scouts := b.triage()
	dir := keepBriefRound(t, b.st, round1(b), scouts, nil)
	c := carryFrom(t, b.st, dir, nil)
	got := carriedIDs(c)
	if len(c.NotCarried) != 0 || len(got) != 2 || got["util"].Tier != TierScrutinize || got["core"].Tier != TierGlance {
		t.Fatalf("carried %v, not carried %+v: an unchanged layer carries every item", got, c.NotCarried)
	}
	if r := got["util"].Ranges[0]; r.Start != 2 || r.End != 4 || got["util"].Title != "Title of util" || len(got["util"].UsedBy) != 1 {
		t.Fatalf("util carried as %+v: same ranges, card and used_by", got["util"])
	}
	if ranges, _ := c.Uncovered(); ranges != 0 {
		t.Fatalf("uncovered %+v, want none", c.Layers)
	}
	if len(c.NotInCode) != 1 || c.NotInCode[0].Text != "kept" || len(c.NotInCodeDropped) != 1 || !strings.Contains(c.NotInCodeDropped[0].Why, "PR #9 is no longer in the stack") {
		t.Fatalf("not_in_code %+v dropped %+v", c.NotInCode, c.NotInCodeDropped)
	}
	// The decider has nothing to triage: an empty triage renders.
	full := mustMerge(t, c, emptyTriage())
	pl := readLayer(t, mustRender(t, b.st, RenderInput{Triage: full, Scouts: scouts}), 1)
	if pl.Sums.Scrutinize != 2 || pl.Sums.Glance != 1 || len(pl.Cards) != 2 {
		t.Fatalf("sums %+v after carrying", pl.Sums)
	}
	var md strings.Builder
	c.WriteText(&md)
	for _, want := range []string{"2 of last round's 2 items are carried", "- `util` scrutinize: Title of util [src/util.rs:2-4 (new)]", "### Live ranges no carried item covers\n\nNone."} {
		if !strings.Contains(md.String(), want) {
			t.Errorf("carry.md lacks %q:\n%s", want, md.String())
		}
	}
}

// rebased is the basic layer on a base that gained a line at the top of
// src/util.rs: every line of the layer moves down by one, none changes.
func rebased(b *basic) *Stack {
	b.f.git("checkout", "-q", b.base)
	b.f.write("src/util.rs", "pub fn z() {}\npub fn a() {}\npub fn b() {}\n")
	nb := b.f.commit("trunk moved")
	b.f.trunk(nb)
	b.f.write("src/util.rs", "pub fn z() {}\npub fn a() {}\npub fn first() {}\npub fn b() {}\npub fn second() {}\n")
	b.f.write("core/engine.rs", "pub fn run() {}\npub fn step() {}\n")
	return b.f.stack(ModeWhole, b.f.commit("rebased layer"))
}

func Test_carry_follows_lines_a_rebase_moved(t *testing.T) {
	b := basicStack(t)
	_, scouts := b.triage()
	dir := keepBriefRound(t, b.st, round1(b), scouts, nil)
	st := rebased(b)
	c := carryFrom(t, st, dir, nil)
	got := carriedIDs(c)
	if len(c.NotCarried) != 0 {
		t.Fatalf("not carried %+v: a rebase changes no content", c.NotCarried)
	}
	if r := got["util"].Ranges[0]; r.Start != 3 || r.End != 5 {
		t.Fatalf("util's range %s, want 3-5", r)
	}
	if u := got["util"].UsedBy; len(u) != 1 || u[0].Start != 2 || u[0].End != 2 {
		t.Fatalf("used_by %+v, want the site found again at line 2", u)
	}
	if len(c.Reads) != 1 || c.Reads[0].Agent != "decider" || c.Reads[0].Ranges[0].Start != 3 {
		t.Fatalf("reads %+v: the decider's read of util follows it", c.Reads)
	}
	if c.Layers[0].LastHead == "" || c.Layers[0].LastHead == st.Layers[0].Head {
		t.Fatalf("last head %q: the summary says the head moved", c.Layers[0].LastHead)
	}
	full := mustMerge(t, c, emptyTriage())
	mustRender(t, st, RenderInput{Triage: full, Scouts: scoutsOf(st)})
}

// utilChanged is the basic stack one round later with only second() changed.
func utilChanged(b *basic) *Stack {
	b.f.write("src/util.rs", "pub fn a() {}\npub fn first() {}\npub fn b() {}\npub fn second(x: u8) {}\n")
	return b.f.stack(ModeWhole, b.f.commit("fix round"))
}

func Test_carry_uncarries_only_the_item_whose_range_changed(t *testing.T) {
	b := basicStack(t)
	_, scouts := b.triage()
	dir := keepBriefRound(t, b.st, round1(b), scouts, nil)
	st := utilChanged(b)
	c := carryFrom(t, st, dir, nil)
	got := carriedIDs(c)
	n := notCarried(c, "util")
	if _, ok := got["core"]; !ok || n == nil || len(got) != 1 {
		t.Fatalf("carried %v, not carried %+v: only util changed", got, c.NotCarried)
	}
	if !strings.Contains(strings.Join(n.Why, "\n"), "src/util.rs:2-4 (new) changed") {
		t.Fatalf("why %v", n.Why)
	}
	if l := c.Layers[0]; len(l.Uncovered) != 2 || l.Uncovered[0].Path != "src/util.rs" || l.Uncovered[1].Start != 4 {
		t.Fatalf("uncovered %+v, want util's lines", l.Uncovered)
	}
	// The decider writes util again; the id is free, since util was not carried.
	r := RangeRef{Path: "src/util.rs", Start: 2, End: 4}
	full := mustMerge(t, c, &Triage{Format: triageFormat, Items: []Item{item("util", TierScrutinize, r)}})
	mustRender(t, st, RenderInput{Triage: full, Scouts: scoutsOf(st)})
}

func Test_carry_reports_a_gone_range(t *testing.T) {
	b := basicStack(t)
	_, scouts := b.triage()
	dir := keepBriefRound(t, b.st, round1(b), scouts, nil)
	st := moved(b) // core/engine.rs no longer changes
	c := carryFrom(t, st, dir, nil)
	n := notCarried(c, "core")
	if n == nil || !strings.Contains(strings.Join(n.Why, "\n"), "core/engine.rs:2-2 (new) is gone: the layer no longer changes core/engine.rs") {
		t.Fatalf("core: %+v", n)
	}
}

func Test_carry_merge_reopen_and_id_collisions(t *testing.T) {
	b := basicStack(t)
	_, scouts := b.triage()
	dir := keepBriefRound(t, b.st, round1(b), scouts, nil)
	c := carryFrom(t, b.st, dir, nil)

	// Reopened, core comes back as the decider writes it.
	core := item("core", TierScrutinize, b.coreAdded)
	full := mustMerge(t, c, &Triage{Format: triageFormat, Items: []Item{core}, Reopen: []string{"core"}})
	tiers := map[string]Tier{}
	for _, it := range full.Items {
		tiers[it.ID] = it.Tier
	}
	if len(full.Items) != 2 || tiers["core"] != TierScrutinize || tiers["util"] != TierScrutinize || len(full.Reopen) != 0 {
		t.Fatalf("merged %v (reopen %v)", tiers, full.Reopen)
	}
	mustRender(t, b.st, RenderInput{Triage: full, Scouts: scouts})

	if _, err := MergeCarried(c, &Triage{Format: triageFormat, Reopen: []string{"nope"}}); err == nil || !strings.Contains(err.Error(), `reopen "nope": no carried item has that id`) {
		t.Fatalf("reopen of an id nothing carried: %v", err)
	}
	if _, err := MergeCarried(c, &Triage{Format: triageFormat, Items: []Item{item("util", TierGlance, b.utilAdded)}}); err == nil || !strings.Contains(err.Error(), `item "util" has the id of a carried item`) {
		t.Fatalf("an id collision: %v", err)
	}
	if _, err := MergeCarried(nil, &Triage{Format: triageFormat, Reopen: []string{"util"}}); err == nil {
		t.Fatal("round 1 took a reopen")
	}
	// Render refuses the decider's own triage with a reopen in it.
	tr, _ := b.triage(item("util", TierScrutinize, b.utilAdded), item("core", TierGlance, b.coreAdded))
	tr.Reopen = []string{"core"}
	_, err := render(t, b.st, RenderInput{Triage: tr, Scouts: scouts})
	wantRefusal(t, err, "render the triage `brief carry merge` writes")
}

func Test_render_still_refuses_a_bad_carried_item(t *testing.T) {
	b := basicStack(t)
	_, scouts := b.triage()
	grp := item("grp", TierAICleared, b.utilAdded)
	tr, _ := b.triage(grp, item("core", TierGlance, b.coreAdded))
	dir := keepBriefRound(t, b.st, tr, scouts, nil)
	c := carryFrom(t, b.st, dir, nil)
	if _, ok := carriedIDs(c)["grp"]; !ok {
		t.Fatalf("grp not carried: %+v", c.NotCarried)
	}
	// The rules change after carry ran: src/ is protected now, so grp's
	// lines have a Glance floor its carried tier breaks.
	b.f.setRules(map[string]string{"protected-paths": "core/\nsrc/\n"})
	st := b.f.stack(ModeWhole, b.c2)
	_, err := render(t, st, RenderInput{Triage: mustMerge(t, c, emptyTriage()), Scouts: scouts})
	wantRefusal(t, err, "below its floor of glance")
	// Carry under the new rules leaves grp to the decider instead.
	n := notCarried(carryFrom(t, st, dir, nil), "grp")
	if n == nil || !strings.Contains(strings.Join(n.Why, "\n"), "now has a floor of glance") {
		t.Fatalf("grp under the new rules: %+v", n)
	}
}

func Test_carry_and_settled_decisions_agree(t *testing.T) {
	b := basicStack(t)
	_, scouts := b.triage()
	f := decisionsOn(t, b, map[string]string{"util": decisionSettled})
	// Round 2, nothing changed: util is carried, and render settles it.
	dir := keepBriefRound(t, b.st, round1(b), scouts, nil)
	c := carryFrom(t, b.st, dir, nil)
	if _, ok := carriedIDs(c)["util"]; !ok {
		t.Fatalf("util not carried: %+v", c.NotCarried)
	}
	full := mustMerge(t, c, emptyTriage())
	dir2 := keepBriefRound(t, b.st, full, scouts, f)
	pl := readLayer(t, mustRender(t, b.st, RenderInput{Triage: mustMerge(t, c, emptyTriage()), Scouts: scouts, Decisions: f}), 1)
	if len(pl.Settled) != 1 || pl.Settled[0].ID != "util" || len(pl.Cards) != 1 || pl.Cards[0].ID != "core" {
		t.Fatalf("settled %d cards %d: the carried util is settled earlier, core is a card", len(pl.Settled), len(pl.Cards))
	}
	// Round 3: util's card is in last page's settled list, and still carries.
	c3 := carryFrom(t, b.st, dir2, nil)
	if _, ok := carriedIDs(c3)["util"]; !ok || len(c3.NotCarried) != 0 {
		t.Fatalf("round 3 carried %v, not carried %+v", carriedIDs(c3), c3.NotCarried)
	}
	// Its code changed: carry does not carry util and the decisions see
	// changed code, so neither path keeps the old answer.
	st := utilChanged(b)
	if notCarried(carryFrom(t, st, dir, nil), "util") == nil {
		t.Fatal("util carried over changed code")
	}
	for _, e := range func() []EarlierDecision { ix, _ := st.BuildIndex(nil, f); return ix.EarlierDecisions }() {
		if e.Card == "util" && e.Status != codeChanged {
			t.Fatalf("util's decision is %s, want changed", e.Status)
		}
	}
}

func Test_carry_uncarries_a_board_item_gone_from_the_surface(t *testing.T) {
	b := basicStack(t)
	_, scouts := b.triage()
	core := item("core", TierGlance, b.coreAdded)
	core.Surfaced = "hermeticity-1"
	tr, _ := b.triage(item("util", TierScrutinize, b.utilAdded), core)
	dir := keepBriefRound(t, b.st, tr, scouts, nil)
	c := carryFrom(t, b.st, dir, &Surface{Format: surfaceFormat, Items: []SurfaceItem{{ID: "hermeticity-2", Agent: "hermeticity", Layer: 1, Tier: TierGlance, Claim: "x", Ranges: []RangeRef{b.coreAdded}}}})
	if n := notCarried(c, "core"); n == nil || !strings.Contains(n.Why[0], `board item "hermeticity-1", which is not in this round's surface`) {
		t.Fatalf("core: %+v", n)
	}
	if got := c.Layers[0].OpenBoardItems; len(got) != 1 || got[0] != "hermeticity-2" {
		t.Fatalf("open board items %v", got)
	}
}
