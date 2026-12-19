package main

import (
	"fmt"
	"io"
	"os"
	"path/filepath"
	"regexp"
	"sort"
	"strconv"
	"strings"
)

// Carry keeps, from one round to the next, every item whose code has not
// changed: the program finds each of last round's ranges again by the
// content hash render gave it (rangeHash, the hash decisions follow too),
// so the decider judges only what is new or changed. Carrying is
// computation, never judgment: an item is carried whole or not at all, and
// render checks the carried items exactly as it checks the decider's.

const carriedFormat = "heph-review-brief-carried/1"

// Carried is what `brief carry` writes. Merge reads items, not_in_code and
// reads; the rest is what carry.md says, for whoever wants it as data.
type Carried struct {
	Format    string      `json:"format"`
	Items     []Item      `json:"items"`
	NotInCode []NotInCode `json:"not_in_code"`
	Reads     []Read      `json:"reads"`
	// NotCarried is every item of last round that is not carried, and why.
	NotCarried []NotCarried `json:"not_carried"`
	// NotInCodeDropped is last round's not_in_code points that no longer apply.
	NotInCodeDropped []DroppedPoint `json:"not_in_code_dropped"`
	// UsedByDropped is the used_by sites of carried items that could not
	// be found again at the layer's head: the card is carried without them.
	UsedByDropped []string `json:"used_by_dropped"`
	// BoardLinksDropped is the carried items whose `surfaced` named a board
	// item this round's surface does not have: they are carried without it.
	BoardLinksDropped []string     `json:"board_links_dropped"`
	Layers            []CarryLayer `json:"layers"`
}

// NotCarried is an item of last round the decider has to look at again.
type NotCarried struct {
	ID    string   `json:"id"`
	Layer int      `json:"layer"`
	Tier  Tier     `json:"tier"`
	Title string   `json:"title,omitempty"`
	Claim string   `json:"claim"`
	Why   []string `json:"why"`
}

// DroppedPoint is a not_in_code point that is not carried.
type DroppedPoint struct {
	NotInCode
	Why string `json:"why"`
}

// CarryLayer is one layer's account: what was carried and what is left.
type CarryLayer struct {
	PR         int          `json:"pr"`
	Carried    map[Tier]int `json:"carried"`
	NotCarried int          `json:"not_carried"`
	// LastHead is last round's pinned head when it differs from this
	// round's (from $ST/pin.json, when there is one).
	LastHead           string `json:"last_head,omitempty"`
	DescriptionChanged bool   `json:"description_changed,omitempty"`
	// Uncovered is the live ranges no carried item covers: the decider's work.
	Uncovered []IndexRange `json:"uncovered"`
	// OpenWeakenings and OpenBoardItems have no carried card answering them.
	OpenWeakenings []string `json:"open_weakenings"`
	OpenBoardItems []string `json:"open_board_items"`
}

// CarryInput is last round, as $ST holds it.
type CarryInput struct {
	Last      *Triage // last round's triage with its audit merged in
	LastPin   *Pin    // nil when $ST has none
	Pages     map[int]*PageLayer
	Diffs     map[int]*PageDiffs
	Surface   *Surface // this round's; nil leaves surfaced items unchecked
	SpecTests []string
}

// LoadCarryInput reads last round's triage, audit, page data and pin from
// a state directory.
func LoadCarryInput(dir string) (*CarryInput, error) {
	in := &CarryInput{Last: &Triage{}, Pages: map[int]*PageLayer{}, Diffs: map[int]*PageDiffs{}}
	if err := readJSON(filepath.Join(dir, "triage.json"), in.Last); err != nil {
		return nil, fmt.Errorf("carry: last round's triage: %w", err)
	}
	if f := in.Last.Format; f != triageFormat && f != triageFormat4 && f != triageFormat3 {
		return nil, fmt.Errorf("carry: last round's triage has format %q, want %q, %q or %q", f, triageFormat, triageFormat4, triageFormat3)
	}
	if len(in.Last.Reopen) > 0 {
		return nil, fmt.Errorf("carry: last round's triage still has reopen: $ST keeps the merged triage, not the decider's")
	}
	if p := filepath.Join(dir, "audit.json"); exists(p) {
		a := &Audit{}
		if err := readJSON(p, a); err != nil {
			return nil, fmt.Errorf("carry: last round's audit: %w", err)
		}
		if a.Format != auditFormat {
			return nil, fmt.Errorf("carry: last round's audit has format %q, want %q", a.Format, auditFormat)
		}
		var ref Refusals
		Merge(in.Last, a, &ref)
		if len(ref) > 0 {
			return nil, fmt.Errorf("carry: last round's audit does not apply to its triage: %w", ref)
		}
	}
	if p := filepath.Join(dir, "pin.json"); exists(p) {
		pin, err := LoadPin(p)
		if err != nil {
			return nil, fmt.Errorf("carry: last round's pin: %w", err)
		}
		in.LastPin = pin
	}
	pages, _ := filepath.Glob(filepath.Join(dir, "layers", "layer-*.json"))
	for _, p := range pages {
		name := strings.TrimSuffix(filepath.Base(p), ".json")
		num, diffs := strings.CutSuffix(strings.TrimPrefix(name, "layer-"), "-diffs")
		pr, err := strconv.Atoi(num)
		if err != nil {
			continue
		}
		if diffs {
			var d PageDiffs
			if err := readJSON(p, &d); err != nil {
				return nil, fmt.Errorf("carry: %w", err)
			}
			in.Diffs[pr] = &d
			continue
		}
		var pl PageLayer
		if err := readJSON(p, &pl); err != nil {
			return nil, fmt.Errorf("carry: %w", err)
		}
		if pl.Format != pageFormat && pl.Format != pageFormat2 {
			return nil, fmt.Errorf("carry: %s: format %q, want %q or %q", p, pl.Format, pageFormat, pageFormat2)
		}
		in.Pages[pr] = &pl
	}
	return in, nil
}

func exists(p string) bool { _, err := os.Stat(p); return err == nil }

// relocator finds last round's ranges in this round's diff.
type relocator struct {
	st      *Stack
	seqs    map[seqKey]posSeq
	done    map[carryKey]relocated // an old range already found again
	claimed map[carryKey]carryKey  // new range -> the old range it was found for
}

type carryKey struct {
	pr         int
	path       string
	side       Side
	start, end int
}

type relocated struct {
	r  RangeRef
	ok bool
}

// posSeq is a file's added and removed lines in diff order, with the line
// each one sits at on the side the sequence is for, as slice counts it.
type posSeq struct {
	lines []DiffLine
	pos   []int
}

func (rl *relocator) seq(d *LayerData, path string, side Side) posSeq {
	k := seqKey{d.PR, path, side}
	if s, ok := rl.seqs[k]; ok {
		return s
	}
	var s posSeq
	if f := d.File(path, side); f != nil {
		for _, h := range f.FC.Hunks {
			for _, hl := range h.Lines {
				if hl.Kind != '+' && hl.Kind != '-' {
					continue
				}
				pos := hl.At
				switch {
				case side == SideNew && hl.Kind == '+':
					pos = hl.New
				case side == SideOld && hl.Kind == '-':
					pos = hl.Old
				}
				s.lines = append(s.lines, DiffLine{string(hl.Kind), hl.Old, hl.New, hl.Text})
				s.pos = append(s.pos, pos)
			}
		}
	}
	rl.seqs[k] = s
	return s
}

// find places an old range in layer d: where it was when its lines there
// still hash the same, else the run of changed lines with the same hash
// nearest to where it was. ok is false when no run hashes the same.
func (rl *relocator) find(d *LayerData, old PageRange) (RangeRef, bool) {
	side := old.side()
	key := carryKey{d.PR, old.Path, side, old.Start, old.End}
	if r, seen := rl.done[key]; seen {
		return r.r, r.ok
	}
	want, _, _ := strings.Cut(old.Hash, "-") // a repeated block's ordinal is not content
	// Two old ranges with the same lines (a repeated block) are found at
	// two places, not both at the nearest one.
	free := func(r RangeRef) bool {
		o, taken := rl.claimed[carryKey{d.PR, r.Path, side, r.Start, r.End}]
		return !taken || o == key
	}
	hashAt := func(r RangeRef) string {
		if n := len(rl.st.git.Lines(revOf(d, side), r.Path)); r.End > n {
			return ""
		}
		return rangeHash(r.Path, slice(d, r))
	}
	var best RangeRef
	found := false
	same := RangeRef{Path: old.Path, Side: side, Start: old.Start, End: old.End}
	if d.File(old.Path, side) != nil && hashAt(same) == want && free(same) {
		best, found = same, true
	} else if n := old.Changed; n > 0 {
		s := rl.seq(d, old.Path, side)
		for i := 0; i+n <= len(s.lines); i++ {
			if rangeHash(old.Path, s.lines[i:i+n]) != want {
				continue
			}
			lo, hi := s.pos[i], s.pos[i]
			for _, p := range s.pos[i : i+n] {
				lo, hi = min(lo, p), max(hi, p)
			}
			c := RangeRef{Path: old.Path, Side: side, Start: lo, End: hi}
			if hashAt(c) != want || !free(c) {
				continue
			}
			if !found || abs(c.Start-old.Start) < abs(best.Start-old.Start) {
				best, found = c, true
			}
		}
	}
	rl.done[key] = relocated{best, found}
	if found {
		rl.claimed[carryKey{d.PR, best.Path, side, best.Start, best.End}] = key
	}
	return best, found
}

// carryResolvedBy places an item's resolving lines in the later layer that
// resolves it, from last round's page: the item carries only while every
// one of them hashes as it did. It returns why not, if not. The resolving
// lines are found apart from the later layer's own items, so they never
// claim a place one of those needs.
func (rl *relocator) carryResolvedBy(it *Item, card *PageCard) []string {
	rb := it.ResolvedBy
	h := rl.st.layer(rb.Layer)
	switch {
	case h == nil:
		return []string{fmt.Sprintf("the layer that resolved it, #%d, is no longer in the stack", rb.Layer)}
	case card.ResolvedBy == nil || len(card.ResolvedBy.Ranges) != len(rb.Ranges):
		return []string{"last round's page and triage disagree on the lines that resolve it"}
	}
	own := &relocator{st: rl.st, seqs: rl.seqs, done: map[carryKey]relocated{}, claimed: map[carryKey]carryKey{}}
	nrb := &ResolvedBy{Layer: rb.Layer, Note: rb.Note}
	for i, r := range rb.Ranges {
		nr, ok := own.find(h, card.ResolvedBy.Ranges[i])
		if !ok {
			return []string{fmt.Sprintf("%s in #%d, which resolved it, changed: no lines there hash as they did", r, rb.Layer)}
		}
		nr.Note = r.Note
		nrb.Ranges = append(nrb.Ranges, nr)
	}
	it.ResolvedBy = nrb
	return nil
}

func revOf(d *LayerData, side Side) string {
	if side == SideOld {
		return d.Base
	}
	return d.Head
}

// findUse places an old used_by site at the layer's head: where it was when
// its snippet is the same, else the nearest place its cited lines are.
func (st *Stack) findUse(d *LayerData, u RangeRef, old PageUse, diffs *PageDiffs) (RangeRef, bool) {
	src := st.git.Lines(d.Head, u.Path)
	if src == nil {
		return u, false
	}
	if u.Start >= 1 && u.End <= len(src) && snippetKey(u.Path, snippet(src, u)) == old.Key {
		return u, true
	}
	if diffs == nil {
		return u, false
	}
	var cited []string
	for _, l := range diffs.Snippets[old.Key] {
		if l[0] == ">" {
			cited = append(cited, l[3].(string))
		}
	}
	if len(cited) == 0 {
		return u, false
	}
	best, found := 0, false
	for i := 0; i+len(cited) <= len(src); i++ {
		match := true
		for j, c := range cited {
			if src[i+j] != c {
				match = false
				break
			}
		}
		if match && (!found || abs(i+1-u.Start) < abs(best-u.Start)) {
			best, found = i+1, true
		}
	}
	if !found {
		return u, false
	}
	u.End = best + (u.End - u.Start)
	u.Start = best
	return u, true
}

// Carry computes what is carried from last round into this one.
func (st *Stack) Carry(in *CarryInput) *Carried {
	out := &Carried{Format: carriedFormat, Items: []Item{}, NotInCode: []NotInCode{}, Reads: []Read{},
		NotCarried: []NotCarried{}, NotInCodeDropped: []DroppedPoint{}, UsedByDropped: []string{}, BoardLinksDropped: []string{}}
	rl := &relocator{st: st, seqs: map[seqKey]posSeq{}, done: map[carryKey]relocated{}, claimed: map[carryKey]carryKey{}}

	known := map[string]bool{}
	for _, d := range st.Layers {
		for _, w := range st.Weakenings(d) {
			known[w.ID] = true
		}
	}
	missing := st.MissingSpecTests(in.SpecTests)
	for _, w := range missing {
		known[w.ID] = true
	}
	board := map[string]bool{}
	if in.Surface != nil {
		for _, s := range in.Surface.Items {
			board[s.ID] = true
		}
	}

	// moved maps each carried range, old to new, for the reads.
	type move struct {
		old, new RangeRef
	}
	moves := map[int][]move{}
	for _, it := range in.Last.Items {
		var why []string
		var unlinked string
		nit := it
		nit.Ranges = nil
		nit.UsedBy = nil
		var mv []move
		d := st.layer(it.Layer)
		pl := in.Pages[it.Layer]
		var card *PageCard
		if pl != nil {
			for i := range pl.Cards {
				if pl.Cards[i].ID == it.ID {
					card = &pl.Cards[i]
				}
			}
			for i := range pl.Verdicts {
				if pl.Verdicts[i].ID == it.ID {
					card = &pl.Verdicts[i]
				}
			}
			for i := range pl.Resolved {
				if pl.Resolved[i].ID == it.ID {
					card = &pl.Resolved[i]
				}
			}
			for i := range pl.Settled {
				if pl.Settled[i].ID == it.ID {
					card = &pl.Settled[i]
				}
			}
		}
		switch {
		case d == nil:
			why = append(why, fmt.Sprintf("layer #%d is no longer in the stack", it.Layer))
		case pl == nil:
			why = append(why, fmt.Sprintf("last round's page data has no layer-%d.json, so its hashes are unknown", it.Layer))
		case card == nil:
			why = append(why, "last round's page has no card with this id, so its hashes are unknown")
		case len(card.Ranges) != len(it.Ranges):
			why = append(why, "last round's page and triage disagree on its ranges")
		}
		if len(why) == 0 {
			for i, r := range it.Ranges {
				pr := card.Ranges[i]
				if pr.Path != r.Path || pr.side() != r.side() || pr.Start != r.Start || pr.End != r.End {
					why = append(why, "last round's page and triage disagree on its ranges")
					break
				}
				nr, ok := rl.find(d, pr)
				switch {
				case ok:
					nr.Note = r.Note
					nit.Ranges = append(nit.Ranges, nr)
					mv = append(mv, move{r, nr})
				case d.File(r.Path, r.side()) == nil:
					why = append(why, fmt.Sprintf("%s is gone: the layer no longer changes %s on the %s side", r, r.Path, r.side()))
				default:
					why = append(why, fmt.Sprintf("%s changed: no lines of the layer hash as they did", r))
				}
			}
		}
		if len(why) == 0 && it.ResolvedBy != nil {
			why = append(why, rl.carryResolvedBy(&nit, card)...)
		}
		if len(why) == 0 {
			for i, u := range it.UsedBy {
				if i < len(card.UsedBy) {
					if nu, ok := st.findUse(d, u, card.UsedBy[i], in.Diffs[it.Layer]); ok {
						nit.UsedBy = append(nit.UsedBy, nu)
						continue
					}
				}
				out.UsedByDropped = append(out.UsedByDropped, fmt.Sprintf("item %q: used_by %s:%d-%d is no longer found at #%d's head", it.ID, u.Path, u.Start, u.End, it.Layer))
			}
			for _, w := range it.Weakenings {
				if !known[w] {
					why = append(why, fmt.Sprintf("it answers weakening %q, which the program no longer finds", w))
				}
			}
			// Board ids are numbered per round and qualified with the
			// layer's head (surface.go): a link to an id this round's
			// surface lacks names an earlier round's finding, never one
			// of this round's. The card's code is unchanged, so it is
			// carried without the link, and the board item it may have
			// answered is open below.
			if in.Surface != nil && it.Surfaced != "" && !board[it.Surfaced] {
				nit.Surfaced = ""
				unlinked = fmt.Sprintf("item %q: board item %q is not in this round's surface (an earlier round's id, or the layer's head moved); the card is carried without it", it.ID, it.Surfaced)
			}
			var ref Refusals
			st.checkItem(&nit, &ref)
			why = append(why, ref...)
			if f := st.floorAbove(d, &nit); f != "" {
				why = append(why, f)
			}
		}
		if len(why) > 0 {
			out.NotCarried = append(out.NotCarried, NotCarried{ID: it.ID, Layer: it.Layer, Tier: it.Tier, Title: it.Title, Claim: it.Claim, Why: why})
			continue
		}
		out.Items = append(out.Items, nit)
		if unlinked != "" {
			out.BoardLinksDropped = append(out.BoardLinksDropped, unlinked)
		}
		moves[it.Layer] = append(moves[it.Layer], mv...)
	}

	// A read of last round carries for a carried range it covered whole:
	// the agent read those lines, and they hash the same.
	type rk struct {
		agent string
		layer int
	}
	byReader := map[rk][]RangeRef{}
	var order []rk
	for _, rd := range in.Last.Reads {
		for _, d := range st.Layers {
			pr := d.PR
			if rd.Layer != 0 && rd.Layer != pr {
				continue
			}
			for _, m := range moves[pr] {
				for _, rr := range rd.Ranges {
					if rr.Path == m.old.Path && rr.side() == m.old.side() && rr.Start <= m.old.Start && m.old.End <= rr.End {
						k := rk{rd.Agent, pr}
						if byReader[k] == nil {
							order = append(order, k)
						}
						byReader[k] = append(byReader[k], m.new)
						break
					}
				}
			}
		}
	}
	sort.Slice(order, func(i, j int) bool {
		if order[i].layer != order[j].layer {
			return order[i].layer < order[j].layer
		}
		return order[i].agent < order[j].agent
	})
	for _, k := range order {
		out.Reads = append(out.Reads, Read{Agent: k.agent, Layer: k.layer, Ranges: byReader[k]})
	}

	for _, n := range in.Last.NotInCode {
		if why := st.pointGone(n, in.LastPin); why != "" {
			out.NotInCodeDropped = append(out.NotInCodeDropped, DroppedPoint{NotInCode: n, Why: why})
			continue
		}
		out.NotInCode = append(out.NotInCode, n)
	}

	for i, d := range st.Layers {
		cl := CarryLayer{PR: d.PR, Carried: map[Tier]int{}, Uncovered: []IndexRange{}, OpenWeakenings: []string{}, OpenBoardItems: []string{}}
		var mine []Item
		for _, it := range out.Items {
			if it.Layer == d.PR {
				mine = append(mine, it)
				cl.Carried[it.Tier]++
			}
		}
		for _, n := range out.NotCarried {
			if n.Layer == d.PR {
				cl.NotCarried++
			}
		}
		if in.LastPin != nil {
			for _, l := range in.LastPin.Layers {
				if l.PR != d.PR {
					continue
				}
				if l.Head != d.Head {
					cl.LastHead = l.Head
				}
				cl.DescriptionChanged = l.Body != d.Body
			}
		}
		tiers := lineTiers(d, mine)
		var bare []*CLine
		for _, c := range d.Lines() {
			if _, ok := tiers[c]; c.Class == ClassLive && !ok {
				bare = append(bare, c)
			}
		}
		for _, r := range collapse(bare) {
			cl.Uncovered = append(cl.Uncovered, st.indexRange(d, r))
		}
		ws := st.Weakenings(d)
		if i == len(st.Layers)-1 {
			ws = append(ws, missing...)
		}
		for _, w := range ws {
			answered := false
			for _, it := range mine {
				for _, id := range it.Weakenings {
					answered = answered || (id == w.ID && it.answersWeakening())
				}
			}
			if !answered {
				cl.OpenWeakenings = append(cl.OpenWeakenings, w.ID)
			}
		}
		if in.Surface != nil {
			for _, s := range in.Surface.Items {
				if s.Layer != d.PR {
					continue
				}
				carried := false
				for _, it := range mine {
					carried = carried || (it.Surfaced == s.ID && it.carriesBoardItem(&s))
				}
				if !carried {
					cl.OpenBoardItems = append(cl.OpenBoardItems, s.ID)
				}
			}
		}
		out.Layers = append(out.Layers, cl)
	}
	return out
}

// floorAbove says when a line an item covers now has a floor above the
// item's tier (the rules changed, or the line moved into protected code).
// Another item could still raise the line; carry leaves the item to the
// decider rather than count on one.
func (st *Stack) floorAbove(d *LayerData, it *Item) string {
	for _, r := range it.Ranges {
		f := d.File(r.Path, r.side())
		if f == nil {
			continue
		}
		for _, cl := range f.Lines {
			if cl.Class == ClassLive && r.covers(cl.Loc) && cl.Floor > it.Tier {
				return fmt.Sprintf("%s:%d (%s) now has a floor of %s (%s), above its %s", cl.Path, cl.Line, cl.Side, cl.Floor, strings.Join(cl.Flags, ", "), it.Tier)
			}
		}
	}
	return ""
}

var (
	prLinkRe     = regexp.MustCompile(`github\.com/([^/]+/[^/]+)/pull/(\d+)(?:/commits/([0-9a-f]{7,40}))?`)
	commitLinkRe = regexp.MustCompile(`github\.com/([^/]+/[^/]+)/commit/([0-9a-f]{7,40})`)
)

// pointGone says why a not_in_code point no longer applies: it links a PR
// that left the stack, a commit no layer's range holds any more, or a PR
// whose description changed since it was raised. A link elsewhere (a spec,
// an issue) is kept.
func (st *Stack) pointGone(n NotInCode, lastPin *Pin) string {
	inRange := func(d *LayerData, sha string) bool {
		full, err := st.git.RevParse(sha)
		return err == nil && st.git.IsAncestor(full, d.Head) && !st.git.IsAncestor(full, d.Base)
	}
	if m := prLinkRe.FindStringSubmatch(n.Link); m != nil && m[1] == st.Pin.Repo {
		pr, _ := strconv.Atoi(m[2])
		d := st.layer(pr)
		if d == nil {
			return fmt.Sprintf("PR #%d is no longer in the stack", pr)
		}
		if m[3] != "" {
			if !inRange(d, m[3]) {
				return fmt.Sprintf("commit %s is no longer in #%d's range", m[3], pr)
			}
			return ""
		}
		if lastPin != nil {
			for _, l := range lastPin.Layers {
				if l.PR == pr && l.Body != d.Body {
					return fmt.Sprintf("PR #%d's description changed since last round", pr)
				}
			}
		}
		return ""
	}
	if m := commitLinkRe.FindStringSubmatch(n.Link); m != nil && m[1] == st.Pin.Repo {
		for _, d := range st.Layers {
			if inRange(d, m[2]) {
				return ""
			}
		}
		return fmt.Sprintf("commit %s is no longer in any layer's range", m[2])
	}
	return ""
}

// WriteText is carry.md: what the decider reads instead of last round's
// whole triage.
func (c *Carried) WriteText(w io.Writer) {
	total := len(c.Items) + len(c.NotCarried)
	fmt.Fprintf(w, "# Carried from last round\n\n")
	fmt.Fprintf(w, "%d of last round's %d items are carried: every range of each still hashes as it did, so they keep their tier and their card. "+
		"carried.json holds them; you do not need to read it. Your triage holds only new and changed items: the not-carried items, "+
		"the uncovered ranges, and the open weakenings and board items below.\n\n", len(c.Items), total)
	fmt.Fprintf(w, "To judge a carried item again (a new commit message, a new board item or a new weakening bears on it), list its id in your triage's `reopen` and write it anew. "+
		"An id of yours that is a carried item's, not reopened, is refused.\n")
	for _, l := range c.Layers {
		fmt.Fprintf(w, "\n## Layer #%d\n\n", l.PR)
		var parts []string
		for _, t := range []Tier{TierScrutinize, TierGlance, TierAICleared} {
			parts = append(parts, fmt.Sprintf("%s %d", t, l.Carried[t]))
		}
		fmt.Fprintf(w, "Carried: %s. Not carried: %d.\n", strings.Join(parts, ", "), l.NotCarried)
		if l.LastHead != "" {
			fmt.Fprintf(w, "The head moved since last round (was %s): read its commits in index.md for anything that bears on a carried item.\n", short(l.LastHead))
		}
		if l.DescriptionChanged {
			fmt.Fprintf(w, "The PR description changed since last round.\n")
		}
		fmt.Fprintf(w, "\n### Carried items\n\n")
		n := 0
		for _, it := range c.Items {
			if it.Layer != l.PR {
				continue
			}
			n++
			text := it.Title
			if text == "" {
				text = it.Claim
			}
			var rs []string
			for _, r := range it.Ranges {
				rs = append(rs, r.String())
			}
			fmt.Fprintf(w, "- `%s` %s: %s [%s]\n", it.ID, it.Tier, clip(text, 120), strings.Join(rs, ", "))
		}
		if n == 0 {
			fmt.Fprintf(w, "None.\n")
		}
		fmt.Fprintf(w, "\n### Not carried\n\n")
		n = 0
		for _, it := range c.NotCarried {
			if it.Layer != l.PR {
				continue
			}
			n++
			text := it.Title
			if text == "" {
				text = it.Claim
			}
			fmt.Fprintf(w, "- `%s` %s: %s\n", it.ID, it.Tier, clip(text, 120))
			for _, y := range it.Why {
				fmt.Fprintf(w, "  - %s\n", y)
			}
		}
		if n == 0 {
			fmt.Fprintf(w, "None.\n")
		}
		fmt.Fprintf(w, "\n### Live ranges no carried item covers\n\n")
		for _, r := range l.Uncovered {
			fmt.Fprintf(w, "- %s, %d lines", r.RangeRef, r.Lines)
			if r.Floor > TierNone {
				fmt.Fprintf(w, ", floor %s (%s)", r.Floor, strings.Join(r.Flags, ", "))
			}
			if r.Symbol != "" {
				fmt.Fprintf(w, ", in %s", r.Symbol)
			}
			fmt.Fprintln(w)
		}
		if len(l.Uncovered) == 0 {
			fmt.Fprintf(w, "None.\n")
		}
		if len(l.OpenWeakenings) > 0 {
			fmt.Fprintf(w, "\nWeakenings no carried verdict or Scrutinize card answers (decide each with a verdict item; a card only when the AI cannot decide): %s\n", strings.Join(l.OpenWeakenings, ", "))
		}
		if len(l.OpenBoardItems) > 0 {
			fmt.Fprintf(w, "\nBoard items no carried card carries (answer each with a card whose `surfaced` is its id, or reopen a carried card and write it with one): %s\n", strings.Join(l.OpenBoardItems, ", "))
		}
	}
	if len(c.NotInCode) > 0 || len(c.NotInCodeDropped) > 0 {
		fmt.Fprintf(w, "\n## Not in code\n\n%d points carried.\n", len(c.NotInCode))
		for _, p := range c.NotInCodeDropped {
			fmt.Fprintf(w, "- not carried: %q (%s): %s\n", clip(p.Text, 120), p.Link, p.Why)
		}
	}
	if len(c.BoardLinksDropped) > 0 {
		fmt.Fprintf(w, "\n## Board links dropped from carried cards\n\n")
		for _, s := range c.BoardLinksDropped {
			fmt.Fprintf(w, "- %s\n", s)
		}
	}
	if len(c.UsedByDropped) > 0 {
		fmt.Fprintf(w, "\n## used_by sites dropped from carried cards\n\n")
		for _, s := range c.UsedByDropped {
			fmt.Fprintf(w, "- %s\n", s)
		}
	}
}

func clip(s string, n int) string {
	s = strings.Join(strings.Fields(s), " ")
	if r := []rune(s); len(r) > n {
		return string(r[:n-1]) + "…"
	}
	return s
}

// Uncovered counts the live lines no carried item covers.
func (c *Carried) Uncovered() (ranges, lines int) {
	for _, l := range c.Layers {
		ranges += len(l.Uncovered)
		for _, r := range l.Uncovered {
			lines += r.Lines
		}
	}
	return ranges, lines
}

type carryRefused Refusals

func (r carryRefused) Error() string {
	return fmt.Sprintf("carry merge refused (%d):\n  - %s", len(r), strings.Join(r, "\n  - "))
}

// MergeCarried writes the whole triage: the carried items the decider did
// not reopen, then the decider's own. It refuses a reopen of an id nothing
// carried and a decider's id that is a carried item's it did not reopen.
// With no carried file (round 1) it refuses any reopen and copies.
func MergeCarried(c *Carried, t *Triage) (*Triage, error) {
	var ref Refusals
	if t.Format != triageFormat {
		ref.add("triage format %q, want %q", t.Format, triageFormat)
	}
	if c != nil && c.Format != carriedFormat {
		ref.add("carried format %q, want %q", c.Format, carriedFormat)
	}
	carried := map[string]bool{}
	if c != nil {
		for _, it := range c.Items {
			carried[it.ID] = true
		}
	}
	reopen := map[string]bool{}
	for _, id := range t.Reopen {
		if !carried[id] {
			ref.add("reopen %q: no carried item has that id", id)
		}
		reopen[id] = true
	}
	for _, it := range t.Items {
		if carried[it.ID] && !reopen[it.ID] {
			ref.add("item %q has the id of a carried item: list it in reopen to judge it again, or give your item another id", it.ID)
		}
	}
	if len(ref) > 0 {
		return nil, carryRefused(ref)
	}
	out := &Triage{Format: triageFormat, Items: []Item{}, Reads: []Read{}}
	if c != nil {
		for _, it := range c.Items {
			if !reopen[it.ID] {
				out.Items = append(out.Items, it)
			}
		}
		out.NotInCode = append(out.NotInCode, c.NotInCode...)
		out.Reads = append(out.Reads, c.Reads...)
	}
	out.Items = append(out.Items, t.Items...)
	seen := map[NotInCode]bool{}
	for _, n := range out.NotInCode {
		seen[n] = true
	}
	for _, n := range t.NotInCode {
		if !seen[n] {
			out.NotInCode = append(out.NotInCode, n)
			seen[n] = true
		}
	}
	out.Reads = append(out.Reads, t.Reads...)
	return out, nil
}
