// Command brief is the program half of a review brief (see ../SKILL.md):
// everything that can be computed, so the model stages only judge.
//
//	brief pin    --pr N [--trunk origin/master] [--mode whole|per-layer] --out pin.json
//	brief pin    --layers PR:SHA,PR:SHA... --repo owner/name --out pin.json
//	brief index  --pin pin.json [--spec-tests names.txt] --out DIR
//	brief plan   --index index.json [--last ST] --out SP [--template scout-brief.md]
//	             [--part-lines 3000] [--rescout PR]...
//	brief check-scout --pin pin.json --plan plan.json scout.json...
//	brief surface --pin pin.json --out surface.json [--dir ~/.cache/heph-briefs/surface]
//	brief carry --pin pin.json --last ST --out SP [--surface surface.json] [--spec-tests names.txt]
//	brief carry merge [--carried carried.json] --triage triage.json --out triage-full.json
//	brief render --pin pin.json --triage triage.json [--audit audit.json]
//	             [--surface surface.json] --scout scout.json... [--spec-tests names.txt]
//	             --page page.html --out DIR [--allow-untriaged] [--decisions decisions.json]
//	brief decisions merge --pin pin.json --in block.json --state decisions.json
//
// surface merges each layer's board surface file at its pinned head and
// qualifies every item id as <PR>@<short head>/<id>, since the board
// numbers its items from 1 again each round; carry and render refuse a
// surface whose ids are not qualified with the pinned heads.
//
// carry (round 2 and later) keeps every item of last round's triage whose
// ranges all still hash as they did, writes them to SP/carried.json, and
// writes SP/carry.md: what was carried, what was not and why, and the live
// ranges no carried item covers, which is the decider's work. carry merge
// adds the carried items to the decider's triage of the rest, honouring its
// reopen list, and writes the whole triage render and the stack reviewer read.
//
// plan splits each layer's live ranges into scouts, keeps last round's
// scouts of an unchanged layer, writes SP/plan.json and a brief per scout to
// launch under SP/scouts/briefs/, and prints a summary. check-scout checks
// scout answers against the plan and the pinned diff; it prints every
// refusal and exits 1 if there is any.
//
// decisions merge folds the block the page copies ("Copy decisions for the
// next round") into the file kept across rounds; index and render read it
// with --decisions (index also takes --decisions).
//
// index writes index.json and index.md: every changed line classified, the
// live lines as ranges with their floors, the weakenings, the files several
// layers touch and near-identical added blocks. render checks a triage and
// writes the page data; it exits 1 and writes nothing on any refusal, and
// exits 2 after writing when --allow-untriaged published untriaged lines.
//
// It runs from inside the repository it briefs; rules come from
// .claude/review/ there.
package main

import (
	"errors"
	"flag"
	"fmt"
	"os"
	"path/filepath"
	"strconv"
	"strings"
)

func main() {
	if len(os.Args) < 2 {
		fmt.Fprintln(os.Stderr, "usage: brief pin|index|plan|check-scout|surface|carry|carry merge|render|decisions merge [flags]")
		os.Exit(64)
	}
	var err error
	switch os.Args[1] {
	case "pin":
		err = cmdPin(os.Args[2:])
	case "index":
		err = cmdIndex(os.Args[2:])
	case "plan":
		err = cmdPlan(os.Args[2:])
	case "check-scout":
		err = cmdCheckScout(os.Args[2:])
	case "surface":
		err = cmdSurface(os.Args[2:])
	case "render":
		err = cmdRender(os.Args[2:])
	case "carry":
		if len(os.Args) > 2 && os.Args[2] == "merge" {
			err = cmdCarryMerge(os.Args[3:])
			break
		}
		err = cmdCarry(os.Args[2:])
	case "decisions":
		if len(os.Args) < 3 || os.Args[2] != "merge" {
			err = errors.New("usage: brief decisions merge --pin pin.json --in block.json --state decisions.json")
			break
		}
		err = cmdDecisionsMerge(os.Args[3:])
	default:
		err = fmt.Errorf("unknown command %q", os.Args[1])
	}
	var u ErrUntriaged
	switch {
	case err == nil:
	case errors.As(err, &u):
		fmt.Fprintln(os.Stderr, "brief:", err)
		os.Exit(2)
	default:
		fmt.Fprintln(os.Stderr, "brief:", err)
		os.Exit(1)
	}
}

type multi []string

func (m *multi) String() string     { return strings.Join(*m, ",") }
func (m *multi) Set(v string) error { *m = append(*m, v); return nil }

func repoRoot() (string, error) {
	out, err := NewGit(".").RunStr("rev-parse", "--show-toplevel")
	if err != nil {
		return "", fmt.Errorf("not inside a git repository: %w", err)
	}
	return out, nil
}

func cmdPin(args []string) error {
	fs := flag.NewFlagSet("pin", flag.ExitOnError)
	pr := fs.Int("pr", 0, "any PR of the stack")
	layers := fs.String("layers", "", "bottom-to-top PR:SHA list, instead of asking GitHub")
	trunk := fs.String("trunk", "origin/master", "the trunk ref the bottom layer's base is merged from")
	mode := fs.String("mode", string(ModeWhole), "whole or per-layer")
	repo := fs.String("repo", "", "owner/name (default: gh repo view)")
	out := fs.String("out", "", "where to write pin.json")
	fs.Parse(args)
	if *out == "" {
		return errors.New("pin: --out is required")
	}
	if Mode(*mode) != ModeWhole && Mode(*mode) != ModePerLayer {
		return fmt.Errorf("pin: --mode %q (want whole or per-layer)", *mode)
	}
	root, err := repoRoot()
	if err != nil {
		return err
	}
	g := NewGit(root)
	gh := realGH(root)
	if *repo == "" {
		b, err := gh("repo", "view", "--json", "nameWithOwner", "--jq", ".nameWithOwner")
		if err != nil {
			return err
		}
		*repo = strings.TrimSpace(string(b))
	}
	var pin *Pin
	if *layers != "" {
		var ls []Layer
		for _, p := range strings.Split(*layers, ",") {
			n, sha, ok := strings.Cut(p, ":")
			num, err := strconv.Atoi(n)
			if !ok || err != nil {
				return fmt.Errorf("pin: --layers entry %q: want PR:SHA", p)
			}
			full, err := g.RevParse(sha)
			if err != nil {
				return fmt.Errorf("pin: %s: %w", sha, err)
			}
			ls = append(ls, Layer{PR: num, Head: full, URL: fmt.Sprintf("https://github.com/%s/pull/%d", *repo, num)})
		}
		pin, err = pinLayers(g, *repo, *trunk, Mode(*mode), ls)
	} else {
		if *pr == 0 {
			return errors.New("pin: --pr or --layers is required")
		}
		pin, err = PinStack(g, gh, *repo, *pr, *trunk, Mode(*mode))
	}
	if err != nil {
		return err
	}
	return writeJSON(*out, pin)
}

func loadStack(pinPath string) (*Stack, error) {
	pin, err := LoadPin(pinPath)
	if err != nil {
		return nil, err
	}
	root, err := repoRoot()
	if err != nil {
		return nil, err
	}
	rules, err := LoadRules(filepath.Join(root, ".claude", "review"))
	if err != nil {
		return nil, err
	}
	return Analyze(NewGit(root), pin, rules)
}

func readNames(path string) ([]string, error) {
	if path == "" {
		return nil, nil
	}
	b, err := os.ReadFile(path)
	if err != nil {
		return nil, err
	}
	var out []string
	for _, l := range splitLines(string(b)) {
		if l = strings.TrimSpace(l); l != "" && !strings.HasPrefix(l, "#") {
			out = append(out, l)
		}
	}
	return out, nil
}

func cmdIndex(args []string) error {
	fs := flag.NewFlagSet("index", flag.ExitOnError)
	pinPath := fs.String("pin", "", "pin.json")
	specTests := fs.String("spec-tests", "", "file of test names the spec requires, one per line")
	out := fs.String("out", "", "directory for index.json and index.md")
	decPath := fs.String("decisions", "", "the decisions kept across rounds")
	fs.Parse(args)
	if *pinPath == "" || *out == "" {
		return errors.New("index: --pin and --out are required")
	}
	st, err := loadStack(*pinPath)
	if err != nil {
		return err
	}
	names, err := readNames(*specTests)
	if err != nil {
		return err
	}
	dec, err := optionalDecisions(*decPath)
	if err != nil {
		return err
	}
	ix, err := st.BuildIndex(names, dec)
	if err != nil {
		return err
	}
	if err := os.MkdirAll(*out, 0o755); err != nil {
		return err
	}
	if err := writeJSON(filepath.Join(*out, "index.json"), ix); err != nil {
		return err
	}
	f, err := os.Create(filepath.Join(*out, "index.md"))
	if err != nil {
		return err
	}
	defer f.Close()
	ix.WriteText(f)
	return nil
}

type intList []int

func (m *intList) String() string { return fmt.Sprint(*m) }
func (m *intList) Set(v string) error {
	n, err := strconv.Atoi(v)
	if err != nil {
		return fmt.Errorf("%q is not a PR number", v)
	}
	*m = append(*m, n)
	return nil
}

func cmdPlan(args []string) error {
	fs := flag.NewFlagSet("plan", flag.ExitOnError)
	indexPath := fs.String("index", "", "index.json from brief index")
	last := fs.String("last", "", "last round's state directory, holding plan.json and scouts/")
	out := fs.String("out", "", "the scratchpad directory: plan.json, scouts/ and scouts/briefs/ go there")
	tmplPath := fs.String("template", "", "the scout brief template (default: .claude/skills/review-brief/scout-brief.md in the repository)")
	partLines := fs.Int("part-lines", scoutPartLines, "about how many live lines one scout reads")
	var rescout intList
	fs.Var(&rescout, "rescout", "plan this layer again in the current plan, keeping every other layer (repeatable)")
	fs.Parse(args)
	if *indexPath == "" || *out == "" {
		return errors.New("plan: --index and --out are required")
	}
	if *tmplPath == "" {
		root, err := repoRoot()
		if err != nil {
			return err
		}
		*tmplPath = filepath.Join(root, ".claude", "skills", "review-brief", "scout-brief.md")
	}
	var ix Index
	if err := readJSON(*indexPath, &ix); err != nil {
		return err
	}
	if ix.Format != indexFormat {
		return fmt.Errorf("plan: %s: format %q, want %q", *indexPath, ix.Format, indexFormat)
	}
	tmpl, err := os.ReadFile(*tmplPath)
	if err != nil {
		return fmt.Errorf("plan: reading the scout brief template: %w", err)
	}
	res, err := MakePlan(&ix, PlanOptions{Last: *last, Out: *out, Template: string(tmpl), PartLines: *partLines, Rescout: rescout})
	if err != nil {
		return err
	}
	res.WriteSummary(os.Stdout)
	return nil
}

func cmdCheckScout(args []string) error {
	fs := flag.NewFlagSet("check-scout", flag.ExitOnError)
	pinPath := fs.String("pin", "", "pin.json")
	planPath := fs.String("plan", "", "plan.json from brief plan")
	fs.Parse(args)
	files := fs.Args()
	if *pinPath == "" || *planPath == "" || len(files) == 0 {
		return errors.New("usage: brief check-scout --pin pin.json --plan plan.json scout.json...")
	}
	st, err := loadStack(*pinPath)
	if err != nil {
		return err
	}
	plan, err := LoadPlan(*planPath)
	if err != nil {
		return err
	}
	bad := 0
	for _, c := range st.CheckScoutFiles(plan, files) {
		if len(c.Refusals) == 0 {
			fmt.Printf("%s: ok\n", c.Path)
			continue
		}
		bad++
		fmt.Printf("%s: %d refused\n", c.Path, len(c.Refusals))
		for _, r := range c.Refusals {
			fmt.Printf("  - %s\n", r)
		}
	}
	if bad > 0 {
		return fmt.Errorf("check-scout: %d of %d scout files refused", bad, len(files))
	}
	return nil
}

func cmdRender(args []string) error {
	fs := flag.NewFlagSet("render", flag.ExitOnError)
	pinPath := fs.String("pin", "", "pin.json")
	triagePath := fs.String("triage", "", "the decider's triage.json")
	auditPath := fs.String("audit", "", "the stack reviewer's audit.json")
	surfacePath := fs.String("surface", "", "the board's surface.json")
	specTests := fs.String("spec-tests", "", "file of test names the spec requires")
	page := fs.String("page", "", "page.html")
	out := fs.String("out", "", "output directory, replaced whole on success")
	allow := fs.Bool("allow-untriaged", false, "publish untriaged live lines as raw diff (exit 2)")
	decPath := fs.String("decisions", "", "the decisions kept across rounds")
	var scouts multi
	fs.Var(&scouts, "scout", "a scout's answer (repeatable)")
	fs.Parse(args)
	if *pinPath == "" || *triagePath == "" || *page == "" || *out == "" {
		return errors.New("render: --pin, --triage, --page and --out are required")
	}
	st, err := loadStack(*pinPath)
	if err != nil {
		return err
	}
	in := RenderInput{Triage: &Triage{}, AllowUntriaged: *allow}
	if err := readJSON(*triagePath, in.Triage); err != nil {
		return err
	}
	if *auditPath != "" {
		in.Audit = &Audit{}
		if err := readJSON(*auditPath, in.Audit); err != nil {
			return err
		}
	}
	if *surfacePath != "" {
		in.Surface = &Surface{}
		if err := readJSON(*surfacePath, in.Surface); err != nil {
			return err
		}
	}
	for _, p := range scouts {
		var s Scout
		if err := readJSON(p, &s); err != nil {
			return err
		}
		in.Scouts = append(in.Scouts, s)
	}
	if in.SpecTests, err = readNames(*specTests); err != nil {
		return err
	}
	if in.Decisions, err = optionalDecisions(*decPath); err != nil {
		return err
	}
	return st.Render(in, *page, *out)
}

func cmdSurface(args []string) error {
	fs := flag.NewFlagSet("surface", flag.ExitOnError)
	pinPath := fs.String("pin", "", "this round's pin.json")
	dir := fs.String("dir", DefaultSurfaceDir(), "where /board review writes pr-<PR>-<short head>.json")
	out := fs.String("out", "", "the merged surface.json")
	fs.Parse(args)
	if *pinPath == "" || *out == "" || *dir == "" {
		return errors.New("surface: --pin, --out and --dir are required")
	}
	st, err := loadStack(*pinPath)
	if err != nil {
		return err
	}
	s, missing, err := st.LoadSurface(*dir)
	if err != nil {
		return err
	}
	for _, m := range missing {
		fmt.Fprintf(os.Stderr, "no surface: %s\n", m)
	}
	if err := writeJSON(*out, s); err != nil {
		return err
	}
	fmt.Printf("%d board items from %d of %d layers -> %s\n", len(s.Items), len(st.Layers)-len(missing), len(st.Layers), *out)
	return nil
}

func cmdCarry(args []string) error {
	fs := flag.NewFlagSet("carry", flag.ExitOnError)
	pinPath := fs.String("pin", "", "this round's pin.json")
	last := fs.String("last", "", "last round's state directory: triage.json, audit.json, layers/ and pin.json")
	out := fs.String("out", "", "the scratchpad directory: carried.json and carry.md go there")
	surfacePath := fs.String("surface", "", "this round's surface.json")
	specTests := fs.String("spec-tests", "", "file of test names the spec requires")
	fs.Parse(args)
	if *pinPath == "" || *last == "" || *out == "" {
		return errors.New("carry: --pin, --last and --out are required")
	}
	st, err := loadStack(*pinPath)
	if err != nil {
		return err
	}
	in, err := LoadCarryInput(*last)
	if err != nil {
		return err
	}
	if *surfacePath != "" {
		in.Surface = &Surface{}
		if err := readJSON(*surfacePath, in.Surface); err != nil {
			return err
		}
		var ref Refusals
		if st.checkSurface(in.Surface, &ref); len(ref) > 0 {
			return fmt.Errorf("carry: %s refused (%d):\n  - %s", *surfacePath, len(ref), strings.Join(ref, "\n  - "))
		}
	}
	if in.SpecTests, err = readNames(*specTests); err != nil {
		return err
	}
	c := st.Carry(in)
	if err := os.MkdirAll(*out, 0o755); err != nil {
		return err
	}
	cpath := filepath.Join(*out, "carried.json")
	if err := writeJSON(cpath, c); err != nil {
		return err
	}
	mdPath := filepath.Join(*out, "carry.md")
	f, err := os.Create(mdPath)
	if err != nil {
		return err
	}
	c.WriteText(f)
	if err := f.Close(); err != nil {
		return err
	}
	ranges, lines := c.Uncovered()
	fmt.Printf("carry: %d of %d items carried, %d not; %d live ranges (%d lines) no carried item covers\n",
		len(c.Items), len(c.Items)+len(c.NotCarried), len(c.NotCarried), ranges, lines)
	fmt.Printf("  %s (the items: merge reads it, nobody else needs to)\n  %s (give it to the decider)\n", cpath, mdPath)
	return nil
}

func cmdCarryMerge(args []string) error {
	fs := flag.NewFlagSet("carry merge", flag.ExitOnError)
	carriedPath := fs.String("carried", "", "carried.json from brief carry (omit in round 1)")
	triagePath := fs.String("triage", "", "the decider's triage.json")
	out := fs.String("out", "", "where to write the whole triage")
	fs.Parse(args)
	if *triagePath == "" || *out == "" {
		return errors.New("carry merge: --triage and --out are required")
	}
	var c *Carried
	if *carriedPath != "" {
		c = &Carried{}
		if err := readJSON(*carriedPath, c); err != nil {
			return err
		}
	}
	t := &Triage{}
	if err := readJSON(*triagePath, t); err != nil {
		return err
	}
	full, err := MergeCarried(c, t)
	if err != nil {
		return err
	}
	if err := writeJSON(*out, full); err != nil {
		return err
	}
	fmt.Printf("%s: %d items (%d carried, %d from the decider)\n", *out, len(full.Items), len(full.Items)-len(t.Items), len(t.Items))
	return nil
}

func optionalDecisions(path string) (*DecisionsFile, error) {
	if path == "" {
		return nil, nil
	}
	return loadDecisions(path)
}

func cmdDecisionsMerge(args []string) error {
	fs := flag.NewFlagSet("decisions merge", flag.ExitOnError)
	pinPath := fs.String("pin", "", "pin.json, whose stack the block must be from")
	in := fs.String("in", "", "the pasted block")
	state := fs.String("state", "", "the decisions kept across rounds, created if missing")
	fs.Parse(args)
	if *pinPath == "" || *in == "" || *state == "" {
		return errors.New("decisions merge: --pin, --in and --state are required")
	}
	pin, err := LoadPin(*pinPath)
	if err != nil {
		return err
	}
	out, err := MergeDecisionsFile(*in, *state, pin)
	if err != nil {
		return err
	}
	settled := 0
	for _, d := range out.Decisions {
		if d.Decision == decisionSettled {
			settled++
		}
	}
	fmt.Printf("%s: %d decisions (%d settled, %d change requests)\n", *state, len(out.Decisions), settled, len(out.Decisions)-settled)
	return nil
}
