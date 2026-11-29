package main

import (
	"errors"
	"fmt"
	"io"
	"os"
	"path/filepath"
	"regexp"
	"sort"
	"strings"
)

// The scout plan: which scouts read which live ranges, which of last
// round's scouts are kept, and each new scout's brief. The session reads
// only the summary; the scouts read their briefs.

const (
	planFormat = "heph-review-brief-plan/1"
	// scoutPartLines is about how many live lines one scout reads. A layer
	// over it is split by crate, then by file.
	scoutPartLines = 3000
)

// PlanLayer is one layer of the plan and why its scouts are what they are.
type PlanLayer struct {
	PR          int    `json:"pr"`
	Base        string `json:"base"`
	Head        string `json:"head"`
	Fingerprint string `json:"fingerprint"`
	Live        int    `json:"live"`
	Kept        bool   `json:"kept"`
	Note        string `json:"note"`
}

// PlanScout is one scout: the live ranges it must read and where it writes.
type PlanScout struct {
	Agent  string     `json:"agent"`
	Layer  int        `json:"layer"`
	Part   string     `json:"part,omitempty"` // empty: the whole layer
	Ranges []RangeRef `json:"ranges"`
	Live   int        `json:"live"`
	Kept   bool       `json:"kept"`            // last round's answer, copied
	Brief  string     `json:"brief,omitempty"` // empty for a kept scout
	Out    string     `json:"out"`
}

// Plan is plan.json.
type Plan struct {
	Format    string      `json:"format"`
	Repo      string      `json:"repo"`
	PartLines int         `json:"part_lines"`
	Layers    []PlanLayer `json:"layers"`
	Scouts    []PlanScout `json:"scouts"`
}

func (p *Plan) scout(agent string) *PlanScout {
	for i := range p.Scouts {
		if p.Scouts[i].Agent == agent {
			return &p.Scouts[i]
		}
	}
	return nil
}

func (p *Plan) layer(pr int) *PlanLayer {
	for i := range p.Layers {
		if p.Layers[i].PR == pr {
			return &p.Layers[i]
		}
	}
	return nil
}

func LoadPlan(path string) (*Plan, error) {
	var p Plan
	if err := readJSON(path, &p); err != nil {
		return nil, err
	}
	if p.Format != planFormat {
		return nil, fmt.Errorf("%s: format %q, want %q", path, p.Format, planFormat)
	}
	return &p, nil
}

// PlanOptions are brief plan's inputs besides the index.
type PlanOptions struct {
	Last      string // last round's state directory ($ST), "" for none
	Out       string // the scratchpad directory ($SP)
	Template  string // the scout brief template's text
	PartLines int    // 0 means scoutPartLines
	// Rescout amends Out/plan.json: these layers are planned again from the
	// index, every other layer keeps its entry and its files.
	Rescout []int
}

// PlanResult is the plan and the scouts this run asks the session to launch.
type PlanResult struct {
	Plan   *Plan
	Path   string
	Launch []string
}

// MakePlan splits every layer into scouts, keeps last round's scouts of a
// layer whose fingerprint and live ranges are unchanged, writes a brief for
// every scout to launch, and writes plan.json.
func MakePlan(ix *Index, o PlanOptions) (*PlanResult, error) {
	if o.PartLines <= 0 {
		o.PartLines = scoutPartLines
	}
	out, err := filepath.Abs(o.Out)
	if err != nil {
		return nil, err
	}
	scoutDir := filepath.Join(out, "scouts")
	briefDir := filepath.Join(scoutDir, "briefs")
	planPath := filepath.Join(out, "plan.json")

	var cur *Plan
	replan := map[int]bool{}
	if len(o.Rescout) > 0 {
		if cur, err = LoadPlan(planPath); err != nil {
			return nil, fmt.Errorf("plan: --rescout amends the current plan, and it cannot be read (run brief plan without --rescout first): %w", err)
		}
		for _, pr := range o.Rescout {
			if !indexHas(ix, pr) {
				return nil, fmt.Errorf("plan: --rescout %d: layer #%d is not in the index", pr, pr)
			}
			replan[pr] = true
		}
	} else {
		// A fresh plan: no scout answer or brief from an earlier plan in
		// this directory survives, so render never reads a stale one.
		if err := removeScoutFiles(scoutDir); err != nil {
			return nil, err
		}
		if err := os.RemoveAll(briefDir); err != nil {
			return nil, err
		}
	}
	var last *Plan
	lastNote := "first round: no state from a last round"
	if o.Last != "" && cur == nil {
		p := filepath.Join(o.Last, "plan.json")
		if _, err := os.Stat(p); err != nil {
			lastNote = fmt.Sprintf("no plan.json in %s: scouted again", o.Last)
		} else if last, err = LoadPlan(p); err != nil {
			last, lastNote = nil, fmt.Sprintf("last round's plan.json is unreadable (%v): scouted again", err)
		}
	}
	if err := os.MkdirAll(briefDir, 0o755); err != nil {
		return nil, err
	}

	p := &Plan{Format: planFormat, Repo: ix.Pin.Repo, PartLines: o.PartLines}
	res := &PlanResult{Plan: p, Path: planPath}
	for _, il := range ix.Layers {
		pl := PlanLayer{PR: il.PR, Base: il.Base, Head: il.Head, Fingerprint: il.Fingerprint, Live: il.Live}
		if cur != nil && !replan[il.PR] {
			old := cur.layer(il.PR)
			if old == nil || old.Head != il.Head || old.Fingerprint != il.Fingerprint {
				return nil, fmt.Errorf("plan: the current plan was not cut from this index (layer #%d): run brief plan without --rescout", il.PR)
			}
			p.Layers = append(p.Layers, *old)
			for _, s := range cur.Scouts {
				if s.Layer == il.PR {
					p.Scouts = append(p.Scouts, s)
				}
			}
			continue
		}
		if cur != nil {
			// Planned again: the layer's old answers and briefs go.
			for _, s := range cur.Scouts {
				if s.Layer == il.PR {
					for _, f := range []string{filepath.Join(scoutDir, s.Agent+".json"), filepath.Join(briefDir, s.Agent+".md")} {
						if err := os.Remove(f); err != nil && !errors.Is(err, os.ErrNotExist) {
							return nil, err
						}
					}
				}
			}
		}
		switch {
		case il.Live == 0:
			pl.Note = "no live lines: no scout"
			p.Layers = append(p.Layers, pl)
			continue
		case replan[il.PR]:
			pl.Note = "planned again (--rescout)"
		default:
			kept, why, err := keepScouts(last, lastNote, o.Last, il, scoutDir)
			if err != nil {
				return nil, err
			}
			pl.Note = why
			if kept != nil {
				pl.Kept = true
				p.Layers = append(p.Layers, pl)
				p.Scouts = append(p.Scouts, kept...)
				continue
			}
		}
		parts := splitLayer(il, o.PartLines)
		for _, part := range parts {
			s := PlanScout{Agent: fmt.Sprintf("scout-%d", il.PR), Layer: il.PR, Part: part.name, Live: part.lines}
			if part.name != "" {
				s.Agent += "-" + part.name
			}
			for _, r := range part.ranges {
				s.Ranges = append(s.Ranges, bareRange(r.RangeRef))
			}
			s.Out = filepath.Join(scoutDir, s.Agent+".json")
			s.Brief = filepath.Join(briefDir, s.Agent+".md")
			text, err := scoutBrief(o.Template, ix, il, s, part.ranges)
			if err != nil {
				return nil, err
			}
			if err := os.WriteFile(s.Brief, []byte(text), 0o644); err != nil {
				return nil, err
			}
			p.Scouts = append(p.Scouts, s)
			res.Launch = append(res.Launch, s.Agent)
		}
		p.Layers = append(p.Layers, pl)
	}
	if err := checkPlan(ix, p); err != nil {
		return nil, err
	}
	if err := writeJSON(planPath, p); err != nil {
		return nil, err
	}
	return res, nil
}

func indexHas(ix *Index, pr int) bool {
	for _, l := range ix.Layers {
		if l.PR == pr {
			return true
		}
	}
	return false
}

func removeScoutFiles(dir string) error {
	old, err := filepath.Glob(filepath.Join(dir, "*.json"))
	if err != nil {
		return err
	}
	for _, f := range old {
		if err := os.Remove(f); err != nil {
			return err
		}
	}
	return nil
}

func bareRange(r RangeRef) RangeRef {
	return RangeRef{Path: r.Path, Side: r.side(), Start: r.Start, End: r.End}
}

// checkPlan is the plan's own invariant: agent names are unique, and the
// scouts of each layer cover exactly its live ranges, each range once and
// nothing else, so a scout part can never leave a live line unread.
func checkPlan(ix *Index, p *Plan) error {
	seen := map[string]bool{}
	for _, s := range p.Scouts {
		if seen[s.Agent] {
			return fmt.Errorf("plan: scout name %q is used twice", s.Agent)
		}
		seen[s.Agent] = true
	}
	for _, il := range ix.Layers {
		var got []RangeRef
		lines := 0
		for _, s := range p.Scouts {
			if s.Layer == il.PR {
				got = append(got, s.Ranges...)
				lines += s.Live
			}
		}
		var want []RangeRef
		for _, r := range il.LiveRanges {
			want = append(want, bareRange(r.RangeRef))
		}
		if !sameRanges(got, want) || lines != il.Live {
			return fmt.Errorf("plan: the scouts of layer #%d do not cover its live ranges exactly (%d ranges and %d lines planned, %d ranges and %d lines live)",
				il.PR, len(got), lines, len(want), il.Live)
		}
	}
	return nil
}

// sameRanges reports whether a and b hold the same ranges, each as often.
func sameRanges(a, b []RangeRef) bool {
	if len(a) != len(b) {
		return false
	}
	a, b = sortedRanges(a), sortedRanges(b)
	for i := range a {
		if bareRange(a[i]) != bareRange(b[i]) {
			return false
		}
	}
	return true
}

func sortedRanges(rs []RangeRef) []RangeRef {
	out := append([]RangeRef{}, rs...)
	sort.Slice(out, func(i, j int) bool { return rangeLess(out[i], out[j]) })
	return out
}

func rangeLess(a, b RangeRef) bool {
	if a.Path != b.Path {
		return a.Path < b.Path
	}
	if a.side() != b.side() {
		return a.side() < b.side()
	}
	return a.Start < b.Start
}

// keepScouts returns last round's scouts of a layer, copied into this
// round's scout directory, when the layer's fingerprint is unchanged, its
// live ranges are the ones those scouts were planned on, and every answer
// is there; otherwise nil and why the layer is scouted again.
func keepScouts(last *Plan, lastNote, lastDir string, il IndexLayer, scoutDir string) ([]PlanScout, string, error) {
	if last == nil {
		return nil, lastNote, nil
	}
	ll := last.layer(il.PR)
	switch {
	case ll == nil:
		return nil, "not in last round's plan: scouted", nil
	case ll.Fingerprint != il.Fingerprint:
		return nil, "fingerprint changed since last round: scouted again", nil
	}
	var kept []PlanScout
	var planned []RangeRef
	for _, s := range last.Scouts {
		if s.Layer == il.PR {
			kept = append(kept, s)
			planned = append(planned, s.Ranges...)
		}
	}
	var live []RangeRef
	for _, r := range il.LiveRanges {
		live = append(live, r.RangeRef)
	}
	if len(kept) == 0 || !sameRanges(planned, live) {
		return nil, "fingerprint unchanged but the live ranges moved: scouted again", nil
	}
	data := make([][]byte, len(kept))
	for i, s := range kept {
		src := filepath.Join(lastDir, "scouts", s.Agent+".json")
		var sc Scout
		if err := readJSON(src, &sc); err != nil {
			return nil, fmt.Sprintf("last round's %s.json is missing or unreadable: scouted again", s.Agent), nil
		}
		if sc.Agent != s.Agent || sc.Layer != il.PR {
			return nil, fmt.Sprintf("last round's %s.json is for %s on layer #%d: scouted again", s.Agent, sc.Agent, sc.Layer), nil
		}
		b, err := os.ReadFile(src)
		if err != nil {
			return nil, "", err
		}
		data[i] = b
	}
	if err := os.MkdirAll(scoutDir, 0o755); err != nil {
		return nil, "", err
	}
	for i := range kept {
		kept[i].Kept = true
		kept[i].Brief = ""
		kept[i].Out = filepath.Join(scoutDir, kept[i].Agent+".json")
		if err := os.WriteFile(kept[i].Out, data[i], 0o644); err != nil {
			return nil, "", err
		}
	}
	return kept, "kept: fingerprint unchanged since last round", nil
}

// planPart is one scout's share of a layer.
type planPart struct {
	name   string // "" for the whole layer
	ranges []IndexRange
	lines  int
}

// splitLayer splits a layer's live ranges into parts of about limit lines.
// A layer at or under limit is one part. Over it, ranges are grouped by
// crate (crates/<name>/) or by top-level directory, a group over limit is
// split by file (never inside a range), and the groups are packed
// first-fit-decreasing, ties by name. A part is named after its largest
// group. The result depends only on the ranges, so names are stable.
func splitLayer(il IndexLayer, limit int) []planPart {
	total := 0
	for _, r := range il.LiveRanges {
		total += r.Lines
	}
	if total <= limit {
		return []planPart{{ranges: il.LiveRanges, lines: total}}
	}
	groups := map[string][]IndexRange{}
	for _, r := range il.LiveRanges {
		k := groupKey(r.Path)
		groups[k] = append(groups[k], r)
	}
	keys := make([]string, 0, len(groups))
	for k := range groups {
		keys = append(keys, k)
	}
	sort.Strings(keys)
	var units []planPart
	for _, k := range keys {
		rs := sortedIndexRanges(groups[k])
		name := partName(k)
		n := 0
		for _, r := range rs {
			n += r.Lines
		}
		if n <= limit {
			units = append(units, planPart{name: name, ranges: rs, lines: n})
			continue
		}
		// Split by file, in path order: a file is never divided.
		var chunks []planPart
		for i := 0; i < len(rs); {
			j, fn := i, 0
			for ; j < len(rs) && rs[j].Path == rs[i].Path; j++ {
				fn += rs[j].Lines
			}
			if c := len(chunks); c == 0 || chunks[c-1].lines+fn > limit {
				chunks = append(chunks, planPart{})
			}
			c := &chunks[len(chunks)-1]
			c.ranges = append(c.ranges, rs[i:j]...)
			c.lines += fn
			i = j
		}
		for i := range chunks {
			chunks[i].name = name
			if len(chunks) > 1 {
				chunks[i].name = fmt.Sprintf("%s-%d", name, i+1)
			}
		}
		units = append(units, chunks...)
	}
	// Unique names, in the order above.
	used := map[string]bool{}
	for i := range units {
		n := units[i].name
		for k := 2; used[n]; k++ {
			n = fmt.Sprintf("%s-%d", units[i].name, k)
		}
		units[i].name = n
		used[n] = true
	}
	sort.SliceStable(units, func(i, j int) bool {
		if units[i].lines != units[j].lines {
			return units[i].lines > units[j].lines
		}
		return units[i].name < units[j].name
	})
	var bins []planPart
	for _, u := range units {
		placed := false
		for i := range bins {
			if bins[i].lines+u.lines <= limit {
				bins[i].ranges = append(bins[i].ranges, u.ranges...)
				bins[i].lines += u.lines
				placed = true
				break
			}
		}
		if !placed {
			bins = append(bins, planPart{name: u.name, ranges: append([]IndexRange{}, u.ranges...), lines: u.lines})
		}
	}
	for i := range bins {
		bins[i].ranges = sortedIndexRanges(bins[i].ranges)
	}
	sort.Slice(bins, func(i, j int) bool { return bins[i].name < bins[j].name })
	return bins
}

func sortedIndexRanges(rs []IndexRange) []IndexRange {
	out := append([]IndexRange{}, rs...)
	sort.Slice(out, func(i, j int) bool { return rangeLess(out[i].RangeRef, out[j].RangeRef) })
	return out
}

// groupKey is the crate (crates/<name>) or top-level directory a path is
// in; "" for a file at the repository root.
func groupKey(path string) string {
	parts := strings.Split(path, "/")
	switch {
	case len(parts) >= 3 && parts[0] == "crates":
		return "crates/" + parts[1]
	case len(parts) >= 2:
		return parts[0]
	}
	return ""
}

// partName turns a group key into the part of an agent name: lowercase
// letters, digits and dashes.
func partName(key string) string {
	key = strings.TrimPrefix(key, "crates/")
	var b strings.Builder
	dash := false
	for _, c := range strings.ToLower(key) {
		if (c >= 'a' && c <= 'z') || (c >= '0' && c <= '9') {
			b.WriteRune(c)
			dash = false
		} else if !dash && b.Len() > 0 {
			b.WriteByte('-')
			dash = true
		}
	}
	n := strings.TrimRight(b.String(), "-")
	if n == "" {
		return "root"
	}
	return n
}

var placeholderRE = regexp.MustCompile(`\{\{([a-z_]+)\}\}`)

// fillTemplate fills a brief template's {{name}} placeholders. It refuses a
// placeholder it has no value for (or an empty one) and any other `{{` or
// `}}` in the template, so no brief goes out with a hole in it. A leading
// HTML comment documents the template and is not part of the brief.
func fillTemplate(tmpl string, vals map[string]string) (string, error) {
	body := tmpl
	if strings.HasPrefix(body, "<!--") {
		i := strings.Index(body, "-->")
		if i < 0 {
			return "", errors.New("scout brief template: the leading comment is not closed")
		}
		body = strings.TrimLeft(body[i+3:], "\n")
	}
	if rest := placeholderRE.ReplaceAllString(body, ""); strings.Contains(rest, "{{") || strings.Contains(rest, "}}") {
		return "", errors.New("scout brief template: a `{{` or `}}` that is not a {{name}} placeholder")
	}
	var unfilled []string
	text := placeholderRE.ReplaceAllStringFunc(body, func(m string) string {
		name := m[2 : len(m)-2]
		v := vals[name]
		if strings.TrimSpace(v) == "" {
			unfilled = append(unfilled, m)
		}
		return v
	})
	if len(unfilled) > 0 {
		return "", fmt.Errorf("scout brief template: placeholders left unfilled: %s", strings.Join(unfilled, ", "))
	}
	return text, nil
}

func reasonSlugs() []string {
	out := make([]string, len(Reasons))
	for i, r := range Reasons {
		out[i] = "`" + r.Slug + "`"
	}
	return out
}

// scoutBrief renders one scout's brief from the template.
func scoutBrief(tmpl string, ix *Index, il IndexLayer, s PlanScout, ranges []IndexRange) (string, error) {
	var rb strings.Builder
	for _, r := range ranges {
		writeLiveRange(&rb, r)
	}
	var ab strings.Builder
	writeAuthorText(&ab, il.Description, il.Commits)
	author := strings.TrimRight(ab.String(), "\n")
	if author == "" {
		author = "(The pin holds no PR description and no commits for this layer.)"
	}
	part := s.Part
	if part == "" {
		part = "the whole layer"
	}
	return fillTemplate(tmpl, map[string]string{
		"agent":       s.Agent,
		"pr":          fmt.Sprint(il.PR),
		"part":        part,
		"repo":        ix.Pin.Repo,
		"base":        il.Base,
		"head":        il.Head,
		"ranges":      strings.TrimRight(rb.String(), "\n"),
		"author_text": author,
		"out":         s.Out,
		"reasons":     strings.Join(reasonSlugs(), ", "),
	})
}

// WriteSummary prints what the session needs: the scouts to launch with
// their brief paths, and the kept ones.
func (r *PlanResult) WriteSummary(w io.Writer) {
	p := r.Plan
	launch := map[string]bool{}
	for _, a := range r.Launch {
		launch[a] = true
	}
	kept := 0
	for _, s := range p.Scouts {
		if s.Kept {
			kept++
		}
	}
	fmt.Fprintf(w, "plan: %s, %d scouts (%d to launch, %d kept)\n", r.Path, len(p.Scouts), len(r.Launch), kept)
	if len(r.Launch) > 0 {
		fmt.Fprintf(w, "launch, all in one message, each with the prompt \"Your brief is <path>; read it and follow it\":\n")
		for _, s := range p.Scouts {
			if launch[s.Agent] {
				fmt.Fprintf(w, "  %s (layer #%d, %d live lines): %s\n", s.Agent, s.Layer, s.Live, s.Brief)
			}
		}
	}
	if kept > 0 {
		fmt.Fprintf(w, "kept from last round (check-scout them too; a refused one is planned again with --rescout <layer>):\n")
		for _, s := range p.Scouts {
			if s.Kept {
				fmt.Fprintf(w, "  %s (layer #%d): %s\n", s.Agent, s.Layer, s.Out)
			}
		}
	}
	for _, s := range p.Scouts {
		if !s.Kept && !launch[s.Agent] {
			fmt.Fprintf(w, "  %s (layer #%d): planned earlier, not launched again: %s\n", s.Agent, s.Layer, s.Out)
		}
	}
	for _, l := range p.Layers {
		fmt.Fprintf(w, "layer #%d: %s\n", l.PR, l.Note)
	}
}
