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

func boardItem(id, agent, claim string, tier Tier, r RangeRef) SurfaceItem {
	return SurfaceItem{ID: id, Agent: agent, Layer: 1, Tier: tier, Reason: "decision", Claim: claim, Ranges: []RangeRef{r}}
}

// boardRound writes layer 1's surface file at st's head, as /board review
// does, and loads every layer's as `brief surface` does.
func boardRound(t *testing.T, st *Stack, dir string, items ...SurfaceItem) *Surface {
	t.Helper()
	d := st.Layers[0]
	if err := writeJSON(surfaceFile(dir, d.PR, d.Head), &Surface{Format: surfaceFormat, Items: items}); err != nil {
		t.Fatal(err)
	}
	s, missing, err := st.LoadSurface(dir)
	if err != nil || len(missing) != 0 {
		t.Fatalf("surface: %v, missing %v", err, missing)
	}
	return s
}

func carryText(c *Carried) string {
	var md strings.Builder
	c.WriteText(&md)
	return md.String()
}

// The board numbers its items from 1 again each round. Before ids were
// qualified with the head, round 1's card answered round 2's finding with
// the same id, and render took it.
func Test_carry_does_not_match_a_board_id_a_later_round_reused(t *testing.T) {
	b := basicStack(t)
	_, scouts := b.triage()
	sdir := t.TempDir()
	s1 := boardRound(t, b.st, sdir, boardItem("hermeticity-1-1", "hermeticity", "round 1's finding", TierGlance, b.coreAdded))
	core := item("core", TierGlance, b.coreAdded)
	core.Surfaced = s1.Items[0].ID
	tr, _ := b.triage(item("util", TierScrutinize, b.utilAdded), core)
	mustRender(t, b.st, RenderInput{Triage: tr, Scouts: scouts, Surface: s1})
	dir := keepBriefRound(t, b.st, tr, scouts, nil)

	// Round 2 at a new head: the same bare id, another finding.
	st := utilChanged(b)
	s2 := boardRound(t, st, sdir, boardItem("hermeticity-1-1", "hermeticity", "round 2's finding", TierGlance, b.coreAdded))
	id2 := s2.Items[0].ID
	if len(s2.Items) != 1 || id2 == s1.Items[0].ID || id2 != surfacePrefix(1, st.Layers[0].Head)+"hermeticity-1-1" {
		t.Fatalf("round 2's surface %+v: only its own file, its id qualified with its head", s2.Items)
	}
	c := carryFrom(t, st, dir, s2)
	if it, ok := carriedIDs(c)["core"]; !ok || it.Surfaced != "" {
		t.Fatalf("core %+v (not carried %+v): its code is unchanged, so it is carried, without round 1's link", it, c.NotCarried)
	}
	if open := c.Layers[0].OpenBoardItems; len(open) != 1 || open[0] != id2 {
		t.Fatalf("open board items %v, want round 2's %s", open, id2)
	}
	md := carryText(c)
	for _, want := range []string{"Board items no carried card carries (answer each", id2, `board item "` + s1.Items[0].ID + `" is not in this round's surface`} {
		if !strings.Contains(md, want) {
			t.Errorf("carry.md lacks %q:\n%s", want, md)
		}
	}

	// Nothing answers round 2's item: render refuses.
	util := item("util", TierScrutinize, RangeRef{Path: "src/util.rs", Start: 2, End: 4})
	full := mustMerge(t, c, &Triage{Format: triageFormat, Items: []Item{util}})
	_, err := render(t, st, RenderInput{Triage: full, Scouts: scoutsOf(st), Surface: s2})
	wantRefusal(t, err, `board item "`+id2+`" (hermeticity: "round 2's finding") has no card`)
	// Round 1's link, kept by hand, is refused too.
	full.Items[0].Surfaced = s1.Items[0].ID
	_, err = render(t, st, RenderInput{Triage: full, Scouts: scoutsOf(st), Surface: s2})
	wantRefusal(t, err, `carries board item "`+s1.Items[0].ID+`", which is not in this round's surface`)
	// The decider reopens core and points it at round 2's item.
	core.Surfaced = id2
	full = mustMerge(t, c, &Triage{Format: triageFormat, Reopen: []string{"core"}, Items: []Item{util, core}})
	mustRender(t, st, RenderInput{Triage: full, Scouts: scoutsOf(st), Surface: s2})
}

func Test_carry_keeps_a_board_link_at_the_same_head(t *testing.T) {
	b := basicStack(t)
	_, scouts := b.triage()
	s := boardRound(t, b.st, t.TempDir(), boardItem("hermeticity-1-1", "hermeticity", "a finding", TierGlance, b.coreAdded))
	core := item("core", TierGlance, b.coreAdded)
	core.Surfaced = s.Items[0].ID
	tr, _ := b.triage(item("util", TierScrutinize, b.utilAdded), core)
	dir := keepBriefRound(t, b.st, tr, scouts, nil)
	c := carryFrom(t, b.st, dir, s)
	if it := carriedIDs(c)["core"]; it.Surfaced != s.Items[0].ID || len(c.Layers[0].OpenBoardItems) != 0 || len(c.BoardLinksDropped) != 0 {
		t.Fatalf("core %+v, open %v, dropped %v: the same head's surface is the same finding", it, c.Layers[0].OpenBoardItems, c.BoardLinksDropped)
	}
	mustRender(t, b.st, RenderInput{Triage: mustMerge(t, c, emptyTriage()), Scouts: scouts, Surface: s})
}

// A state directory from before ids were qualified holds bare ids: they
// match nothing, even at the same head.
func Test_carry_never_matches_an_unqualified_board_id(t *testing.T) {
	b := basicStack(t)
	_, scouts := b.triage()
	core := item("core", TierGlance, b.coreAdded)
	core.Surfaced = "hermeticity-1-1"
	tr, _ := b.triage(item("util", TierScrutinize, b.utilAdded), core)
	dir := keepBriefRound(t, b.st, tr, scouts, nil)
	s := boardRound(t, b.st, t.TempDir(), boardItem("hermeticity-1-1", "hermeticity", "a finding", TierGlance, b.coreAdded))
	c := carryFrom(t, b.st, dir, s)
	if it, ok := carriedIDs(c)["core"]; !ok || it.Surfaced != "" || len(c.BoardLinksDropped) != 1 {
		t.Fatalf("core %+v, dropped %v: carried without the bare link", it, c.BoardLinksDropped)
	}
	if open := c.Layers[0].OpenBoardItems; len(open) != 1 || open[0] != s.Items[0].ID {
		t.Fatalf("open board items %v", open)
	}
	_, err := render(t, b.st, RenderInput{Triage: tr, Scouts: scouts, Surface: s})
	wantRefusal(t, err, `carries board item "hermeticity-1-1", which is not in this round's surface`)
}

func Test_surface_reads_each_layer_at_its_pinned_head(t *testing.T) {
	b := basicStack(t)
	sdir := t.TempDir()
	d := b.st.Layers[0]
	// An earlier round's file, at another head, is never read.
	if err := writeJSON(surfaceFile(sdir, d.PR, "0123456789abcdef"), &Surface{Format: surfaceFormat, Items: []SurfaceItem{boardItem("x", "hermeticity", "old", TierGlance, b.coreAdded)}}); err != nil {
		t.Fatal(err)
	}
	s, missing, err := b.st.LoadSurface(sdir)
	if err != nil || len(s.Items) != 0 || len(missing) != 1 || missing[0] != "#1 at "+short(d.Head) {
		t.Fatalf("surface %+v, missing %v, err %v: no file at the pinned head", s, missing, err)
	}

	// Two agents with one id in a round: refused, not merged into one.
	write := func(items ...SurfaceItem) error {
		if err := writeJSON(surfaceFile(sdir, d.PR, d.Head), &Surface{Format: surfaceFormat, Items: items}); err != nil {
			t.Fatal(err)
		}
		_, _, err := b.st.LoadSurface(sdir)
		return err
	}
	if err := write(boardItem("1", "hermeticity", "a", TierGlance, b.coreAdded), boardItem("1", "code-quality", "b", TierGlance, b.utilAdded)); err == nil || !strings.Contains(err.Error(), `id "1" is used twice`) {
		t.Fatalf("err %v, want the reused id refused", err)
	}
	other := boardItem("hermeticity-2-1", "hermeticity", "a", TierGlance, b.coreAdded)
	other.Layer = 2
	if err := write(other); err == nil || !strings.Contains(err.Error(), `says layer #2, in #1's file`) {
		t.Fatalf("err %v, want an item of another layer refused", err)
	}
	if err := write(boardItem("hermeticity-1-1", "hermeticity", "a", TierGlance, b.coreAdded), boardItem("code-quality-1-1", "code-quality", "b", TierGlance, b.utilAdded)); err != nil {
		t.Fatal(err)
	}

	// A surface not built by `brief surface` (bare ids) is refused.
	core := item("core", TierGlance, b.coreAdded)
	core.Surfaced = "hermeticity-1-1"
	tr, scouts := b.triage(item("util", TierScrutinize, b.utilAdded), core)
	bare := &Surface{Format: surfaceFormat, Items: []SurfaceItem{boardItem("hermeticity-1-1", "hermeticity", "a", TierGlance, b.coreAdded)}}
	_, err = render(t, b.st, RenderInput{Triage: tr, Scouts: scouts, Surface: bare})
	wantRefusal(t, err, `board item "hermeticity-1-1" is not qualified with #1's pinned head`)
}
