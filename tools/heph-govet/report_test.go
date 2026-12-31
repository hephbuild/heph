package main

// What the report that heph-govet writes holds, and when it writes none.

import (
	"bytes"
	"go/token"
	"path/filepath"
	"reflect"
	"slices"
	"strconv"
	"strings"
	"testing"

	"golang.org/x/tools/go/analysis"

	"github.com/golangci/golangci-lint/v2/pkg/result"
)

// linterConfig enables exactly the named linters, plus extra YAML under `linters:`.
func linterConfig(extra string, linters ...string) *string {
	return cfgBody("version: \"2\"\nlinters:\n  default: none\n  enable: [" + strings.Join(linters, ", ") + "]\n" + extra)
}

// golangci-lint's linter order (GetOptimizedLinters): one metalinter, its
// linters by name with nolintlint last. typecheck is always there.
func TestLinterOrderIsGolangcis(t *testing.T) {
	unit := inProcessUnit(t)
	lc, err := loadYAML(t, *linterConfig("", "unused", "nolintlint", "whitespace", "govet", "dupl", "errcheck", "gosec"))
	if err != nil {
		t.Fatal(err)
	}
	p, err := newPlan(lc, unit, hephOptions{variant: "plain"})
	if err != nil {
		t.Fatal(err)
	}
	var got [][]string
	for _, g := range p.groups {
		var names []string
		for _, l := range g.linters {
			names = append(names, l.name)
		}
		got = append(got, names)
	}
	want := [][]string{{"dupl", "errcheck", "gosec", "govet", "typecheck", "unused", "whitespace", "nolintlint"}}
	if !slices.EqualFunc(got, want, slices.Equal) {
		t.Fatalf("linter order %q, want %q", got, want)
	}
}

// An issue reporter's issue comes before an analyzer's, whatever their names.
// So on a line that both report, uniq_by_line keeps the reporter's: unconvert
// (a reporter) over ineffassign (an analyzer).
func TestReportersComeFirstOnALine(t *testing.T) {
	src := "package p\n\nfunc F(x int) int {\n\ty := x\n\ty = int(y)\n\treturn x\n}\n"
	lint := func(issues string) []string {
		r := lintUnit(t, unit{importPath: "example.com/p", module: "example.com/p",
			files: map[string]string{"p.go": src}, config: cfgBody(*linterConfig("", "ineffassign", "unconvert") + issues),
		})
		var got []string
		for _, f := range r.mustReport(t).all() {
			got = append(got, f.Linter+" "+f.Posn)
		}
		slices.Sort(got)
		return got
	}
	if got, want := lint("issues:\n  uniq-by-line: false\n"), []string{"ineffassign example.com/p/p.go:5:2", "unconvert example.com/p/p.go:5:9"}; !slices.Equal(got, want) {
		t.Fatalf("both linters report line 5: got %q, want %q", got, want)
	}
	if got, want := lint(""), []string{"unconvert example.com/p/p.go:5:9"}; !slices.Equal(got, want) {
		t.Fatalf("uniq_by_line keeps the reporter's issue: got %q, want %q", got, want)
	}
}

// golangci-lint's revive runs its rules in map order, so on a line that two
// rules report, uniq_by_line keeps one at random. heph-govet orders revive's
// issues before the processors (compareUnordered), so every run keeps the same
// one: the earliest position, then the "rule: message" text that sorts first.
// Here `max` is both unused and a built-in's name, both reported at its
// position. Without the order, 20 runs are enough to see each of the two kept.
func TestRevivesTieOnALineIsDeterministic(t *testing.T) {
	src := "package p\n\n// F returns x.\nfunc F(x, max int) int {\n\treturn x\n}\n"
	cfg := cfgBody("version: \"2\"\nlinters:\n  default: none\n  enable: [revive]\n  settings:\n    revive:\n" +
		"      rules:\n        - name: unused-parameter\n        - name: redefines-builtin-id\n")
	runs := map[string]int{}
	for range 20 {
		r := lintUnit(t, unit{importPath: "example.com/p", module: "example.com/p",
			files: map[string]string{"p.go": src}, config: cfg})
		var got []string
		for _, f := range r.mustReport(t).all() {
			got = append(got, f.Linter+" "+f.Posn+" "+f.Message)
		}
		runs[strings.Join(got, "\n")]++
	}
	want := "revive example.com/p/p.go:4:11 redefines-builtin-id: redefinition of the built-in function max"
	if len(runs) != 1 || runs[want] != 20 {
		t.Fatalf("20 runs gave %d outputs, want 20 of %q: %v", len(runs), want, runs)
	}
}

// gosec registers its rules and its SSA analyzers by ranging over maps, so its
// issues reach golangci-lint in a different order from run to run. heph-govet's
// report lists them by position every run: `G706` and `G115` (SSA analyzers,
// whose order gosec swaps between runs) and `G404` (a rule).
func TestGosecsOrderIsDeterministic(t *testing.T) {
	src := "package p\n\nimport (\n\t\"log\"\n\t\"math/rand\"\n\t\"os\"\n)\n\n" +
		"func F(n int64) int32 {\n\tlog.Print(os.Args[1])\n\tx := int32(n)\n\tlog.Print(x, rand.Int())\n\treturn x\n}\n"
	cfg := cfgBody("version: \"2\"\nlinters:\n  default: none\n  enable: [gosec]\n")
	runs := map[string]int{}
	for range 20 {
		r := lintUnit(t, unit{importPath: "example.com/p", module: "example.com/p",
			files: map[string]string{"p.go": src}, config: cfg})
		var got []string
		for _, f := range r.mustReport(t).all() {
			got = append(got, f.Posn+" "+f.Message)
		}
		runs[strings.Join(got, "\n")]++
	}
	want := "example.com/p/p.go:10:11 G706: Log injection via taint analysis\n" +
		"example.com/p/p.go:11:12 G115: integer overflow conversion int64 -> int32\n" +
		"example.com/p/p.go:12:15 G404: Use of weak random number generator (math/rand or math/rand/v2 instead of crypto/rand)"
	if len(runs) != 1 || runs[want] != 20 {
		t.Fatalf("20 runs gave %d orders, want 20 of\n%s\ngot %v", len(runs), want, runs)
	}
}

// An analyzer that fails makes the run fail, as in golangci-lint. heph-govet
// exits 1 and writes no report, so nothing partial is cached. Here asmdecl fails
// to read an assembly file that does not exist.
func TestAnalyzerErrorWritesNoReport(t *testing.T) {
	r := lintUnit(t, unit{importPath: "example.com/p", module: "example.com/p",
		files: map[string]string{"p.go": "package p\n"}, nonGo: []string{"gone_amd64.s"},
		config: linterConfig("", "govet"),
	})
	if r.code != 1 || r.stdout != "" {
		t.Fatalf("exit %d, stdout %q; want exit 1 and no report\nstderr:\n%s", r.code, r.stdout, r.stderr)
	}
	if !strings.Contains(r.stderr, "asmdecl") {
		t.Errorf("stderr does not name the failing analyzer:\n%s", r.stderr)
	}
	if !strings.Contains(r.stderr, "gone_amd64.s") {
		t.Errorf("stderr does not say why the analyzer failed:\n%s", r.stderr)
	}
}

// The linters of silentFallbackLinters log a warning and then report nothing.
// Such a warning, logged while the linter runs, fails the run. Here
// gomoddirectives cannot run `go list -m`, because the staged GOROOT has no go.
func TestRunWarningFromAFallbackLinterFails(t *testing.T) {
	root := t.TempDir()
	r := lintUnitIn(t, root, unit{importPath: "example.com/p", module: "example.com/p",
		files: map[string]string{"p.go": "package p\n"}, extra: map[string]string{"go.mod": "module example.com/p\n\ngo 1.24\n"},
		config: linterConfig("", "gomoddirectives"),
		args: []string{"-heph-goroot=" + t.TempDir(), "-heph-gomod=" + filepath.Join(root, "go.mod"),
			"-heph-gotmp=" + t.TempDir()},
	})
	if r.code != 1 || r.stdout != "" {
		t.Fatalf("exit %d, stdout %q; want exit 1 and no report\nstderr:\n%s", r.code, r.stdout, r.stderr)
	}
	if !strings.Contains(r.stderr, "running gomoddirectives failed") {
		t.Errorf("stderr does not carry gomoddirectives' warning:\n%s", r.stderr)
	}
}

// An Errorf at setup exits 2 and names the linter and the message.
// TestSilentFallbackWarningIsFatal covers a Warnf at setup from a linter that
// falls back silently. No other linter of v2.14.0 warns through its context log
// at setup.
func TestSetupErrorIsFatal(t *testing.T) {
	r := lintUnit(t, unit{importPath: "example.com/p", module: "example.com/p", files: map[string]string{"p.go": "package p\n"},
		config: linterConfig("  settings:\n    importas:\n      alias:\n        - pkg: \"\"\n          alias: x\n", "importas"),
	})
	if r.code != 2 || r.stdout != "" || !strings.Contains(r.stderr, "linter importas: invalid configuration, empty package") {
		t.Errorf("importas Errorf at setup: exit %d, stdout %q; want exit 2 naming it\nstderr:\n%s", r.code, r.stdout, r.stderr)
	}
}

// A warning from a running linter that does not fall back silently goes to
// stderr, and the report is written. Here it is gosec with an unknown severity.
func TestRunWarningGoesToStderr(t *testing.T) {
	r := lintUnit(t, unit{importPath: "example.com/p", module: "example.com/p",
		files:  map[string]string{"p.go": "package p\n\nimport \"os\"\n\nfunc F() error { return os.Chmod(\"f\", 0o777) }\n"},
		config: linterConfig("  settings:\n    gosec:\n      severity: bogus\n", "gosec"),
	})
	if len(r.mustReport(t).all()) == 0 {
		t.Fatalf("gosec found nothing, so it logged nothing:\n%s", r.stderr)
	}
	if !strings.Contains(r.stderr, "heph-govet: gosec: warning: The provided severity") {
		t.Errorf("gosec's warning is not on stderr:\n%s", r.stderr)
	}
}

// Settings that a linter's analyzers do not have fail setup with
// golangci-lint's own message (goanalysis linter.go:171).
func TestUnknownSettingsKeyIsGolangcis(t *testing.T) {
	src := map[string]string{"p.go": "package p\n"}
	for _, c := range []struct{ name, settings, want string }{
		{"key", "printf:\n          nosuch: 1\n", "failed to configure analyzers: failed to configure analyzer printf: analyzer doesn't have setting \"nosuch\""},
		{"analyzer", "nosuch:\n          x: 1\n", "failed to configure analyzers: settings key \"nosuch\" must be valid analyzer name"},
	} {
		t.Run(c.name, func(t *testing.T) {
			r := lintUnit(t, unit{importPath: "example.com/p", module: "example.com/p", files: src,
				config: linterConfig("  settings:\n    govet:\n      settings:\n        "+c.settings, "govet"),
			})
			if r.code != 2 || !strings.Contains(r.stderr, "linter govet: "+c.want) {
				t.Fatalf("exit %d; want 2 with %q\nstderr:\n%s", r.code, c.want, r.stderr)
			}
		})
	}
}

// listFlag is a comma-separated flag, as printf's `funcs` is.
type listFlag []string

func (l *listFlag) String() string { return strings.Join(*l, "|") }
func (l *listFlag) Set(s string) error {
	*l = append(*l, strings.Split(s, ",")...)
	return nil
}

// A setting reaches its analyzer's flag through configureLinter and
// valueToString, in each shape a YAML value decodes to: bool, int, string, a
// list (viper's []any) and a []string. The flag's value is what golangci-lint's
// configure sets.
func TestSettingsSetAnalyzerFlags(t *testing.T) {
	for _, c := range []struct {
		name  string
		value any
		want  string
	}{
		{"bool", true, "true"},
		{"int", 7, "7"},
		{"string", "strict", "strict"},
		{"list", []any{"a.F", "b.G", 3}, "a.F|b.G|3"},
		{"strings", []string{"a.F", "b.G"}, "a.F|b.G"},
	} {
		t.Run(c.name, func(t *testing.T) {
			a := &analysis.Analyzer{Name: "stand", Doc: "stand-in", Run: func(*analysis.Pass) (any, error) { return nil, nil }}
			a.Flags.Bool("bool", false, "")
			a.Flags.Int("int", 0, "")
			a.Flags.String("string", "", "")
			a.Flags.Var(&listFlag{}, "list", "")
			a.Flags.Var(&listFlag{}, "strings", "")
			l := &lintLinter{name: "stand", analyzers: []*analysis.Analyzer{a},
				cfg: map[string]map[string]any{"stand": {c.name: c.value}}}
			if err := configureLinter(l); err != nil {
				t.Fatal(err)
			}
			if got := a.Flags.Lookup(c.name).Value.String(); got != c.want {
				t.Errorf("flag %s = %q, want %q", c.name, got, c.want)
			}
		})
	}
}

// dupl reports at column 0 with a line range. The report keeps both, and the
// position has no `:0`.
func TestColumnZeroSurvivesTheReport(t *testing.T) {
	fn := func(name string) string {
		return "func " + name + "(xs []int) int {\n\tn := 0\n\tfor _, x := range xs {\n\t\tif x > 2 {\n\t\t\tn += x * 3\n\t\t}\n\t}\n\treturn n\n}\n\n"
	}
	r := lintUnit(t, unit{importPath: "example.com/p", module: "example.com/p",
		files:  map[string]string{"p.go": "package p\n\n" + fn("A") + fn("B")},
		config: linterConfig("  settings:\n    dupl:\n      threshold: 10\n", "dupl"),
	})
	got := r.mustReport(t).all()
	if len(got) != 2 {
		t.Fatalf("want dupl's two findings, got %+v", got)
	}
	for _, f := range got {
		if f.Column != 0 || f.LineRange == nil || f.Posn != "example.com/p/p.go:"+strconv.Itoa(f.Line) {
			t.Errorf("finding %+v: want column 0, a line range and posn without a column", f)
		}
	}
}

// dupl names the other copy in its message ("duplicate of <path>"), a path
// golangci-lint makes relative to its cached working directory. heph-govet
// runs from wherever its runner starts it (the go_lint driver: the package's
// directory), so that path must still be the workspace's: no `../`, nothing
// absolute, the same bytes on every machine. Without primeGolangciWd the
// message names `../<tempdir>/example.com/p/b.go`.
func TestDuplPathInMessageIsWorkspaceRelative(t *testing.T) {
	fn := func(name string) string {
		return "package p\n\nfunc " + name + "(xs []int) int {\n\tn := 0\n\tfor _, x := range xs {\n\t\tif x > 2 {\n\t\t\tn += x * 3\n\t\t}\n\t}\n\treturn n\n}\n"
	}
	r := lintUnit(t, unit{importPath: "example.com/p", module: "example.com/p",
		files:  map[string]string{"a.go": fn("A"), "b.go": fn("B")},
		config: linterConfig("  settings:\n    dupl:\n      threshold: 10\n", "dupl"),
		wd:     t.TempDir(),
	})
	got := r.mustReport(t).all()
	if len(got) != 2 {
		t.Fatalf("want dupl's two findings, got %+v", got)
	}
	want := map[string]string{
		"example.com/p/a.go": "1-11 lines are duplicate of `example.com/p/b.go:1-11`",
		"example.com/p/b.go": "1-11 lines are duplicate of `example.com/p/a.go:1-11`",
	}
	for _, f := range got {
		if f.Message != want[f.File] {
			t.Errorf("%s: message %q, want %q", f.File, f.Message, want[f.File])
		}
	}
}

// An issue on go.mod (gomoddirectives', gomodguard's) passes the kept
// processors and the report with its file and position.
func TestGoModPositionSurvivesTheReport(t *testing.T) {
	unit := inProcessUnit(t)
	lc, err := loadYAML(t, *linterConfig("", "govet"))
	if err != nil {
		t.Fatal(err)
	}
	root := filepath.Dir(unit.GoFiles[0])
	p, err := newPlan(lc, unit, hephOptions{variant: "plain", root: root})
	if err != nil {
		t.Fatal(err)
	}
	issues, err := p.process([]*result.Issue{{FromLinter: "gomoddirectives", Text: "local replacement are not allowed: x",
		Pos: token.Position{Filename: filepath.Join(root, "go.mod"), Line: 5, Column: 2}}})
	if err != nil {
		t.Fatal(err)
	}
	var out bytes.Buffer
	if err := p.writeReport(&out, issues); err != nil {
		t.Fatal(err)
	}
	got := parseReport(t, out.String()).all()
	if len(got) != 1 || got[0].File != "go.mod" || got[0].Posn != "go.mod:5:2" || got[0].Line != 5 || got[0].Column != 2 {
		t.Fatalf("go.mod finding %+v, want go.mod:5:2", got)
	}
}

// `heph:meta` is written with zero findings, and carries the caps. With
// -heph-root no path in the report is absolute.
func TestReportMetaAndPaths(t *testing.T) {
	r := lintUnit(t, unit{importPath: "example.com/p", module: "example.com/p",
		files: map[string]string{"p.go": cleanSrc}, config: linterConfig("", "govet"),
	})
	rep := r.mustReport(t)
	want := reportMeta{Report: reportVersion, Variant: "plain", RunTests: true, MaxIssuesPerLinter: 50, MaxSameIssues: 3}
	if len(rep.packages) != 0 || !reflect.DeepEqual(rep.meta, want) {
		t.Fatalf("clean package: meta %+v packages %v; want meta %+v and no package", rep.meta, rep.packages, want)
	}

	r = lintUnit(t, unit{importPath: "example.com/p", module: "example.com/p",
		files: map[string]string{"p.go": messySrc}, config: cfgBody(allConfig),
	})
	edits := 0
	for _, f := range r.mustReport(t).all() {
		paths := []string{f.Posn, f.File}
		for _, fix := range f.SuggestedFixes {
			for _, e := range fix.Edits {
				paths = append(paths, e.Filename)
				edits++
			}
		}
		for _, path := range paths {
			if filepath.IsAbs(path) || strings.Contains(path, r.root) {
				t.Errorf("%s finding has a path outside the workspace: %q", f.Linter, path)
			}
		}
	}
	if edits == 0 {
		t.Fatal("the corpus has no suggested fix: the edit paths went unchecked")
	}
}

// golangci-lint keeps one gofmt finding per file (max_per_file_from_linter)
// unless it fixes. The report has every one of a file's hunks, all but the
// first marked fix_only, each with its edit: the gate reports the first, the
// fixer applies them all.
func TestPerFileFormatterCapIsFixOnly(t *testing.T) {
	src := "package p\n\nfunc A() {\nx:=1\n\t_ = x\n}\n\n\n\n\n\n\nfunc B() {\ny:=2\n\t_ = y\n}\n"
	r := lintUnit(t, unit{importPath: "example.com/p", module: "example.com/p",
		files:  map[string]string{"p.go": src},
		config: cfgBody("version: \"2\"\nlinters:\n  default: none\nformatters:\n  enable: [gofmt]\n"),
	})
	got := r.mustReport(t).all()
	// Three hunks: the two statements and the run of blank lines.
	if len(got) != 3 {
		t.Fatalf("want three gofmt findings, got %+v", got)
	}
	for i, f := range got {
		if f.Linter != "gofmt" || len(f.SuggestedFixes) == 0 {
			t.Errorf("finding %d: %+v, want a gofmt finding with a fix", i, f)
		}
		if want := i > 0; f.FixOnly != want {
			t.Errorf("finding %d (%s): fix_only %v, want %v", i, f.Posn, f.FixOnly, want)
		}
	}
	// A cap that drops nothing marks nothing.
	r = lintUnit(t, unit{importPath: "example.com/p", module: "example.com/p",
		files:  map[string]string{"p.go": "package p\n\nfunc A() {\nx:=1\n\t_ = x\n}\n"},
		config: cfgBody("version: \"2\"\nlinters:\n  default: none\nformatters:\n  enable: [gofmt]\n"),
	})
	if got := r.mustReport(t).all(); len(got) != 1 || got[0].FixOnly {
		t.Fatalf("want one reported gofmt finding, got %+v", got)
	}
}

// The report is uncapped. golangci-lint would show 3 of five identical
// errcheck findings (max-same-issues) and 2 of them under
// max-issues-per-linter: 2; the report has all five and carries the caps for
// the gate's human message.
func TestReportIsUncapped(t *testing.T) {
	src := "package p\n\nimport \"os\"\n\nfunc F() {\n" + strings.Repeat("\tos.Remove(\"f\")\n", 5) + "}\n"
	for _, c := range []struct {
		issues          string
		perLinter, same int
	}{
		{"", 50, 3},
		{"issues:\n  max-issues-per-linter: 2\n  max-same-issues: 1\n", 2, 1},
	} {
		r := lintUnit(t, unit{importPath: "example.com/p", module: "example.com/p",
			files: map[string]string{"p.go": src}, config: cfgBody(*linterConfig("", "errcheck") + c.issues),
		})
		rep := r.mustReport(t)
		if n := len(rep.all()); n != 5 {
			t.Errorf("caps %d/%d: report has %d findings, want all 5", c.perLinter, c.same, n)
		}
		if rep.meta.MaxIssuesPerLinter != c.perLinter || rep.meta.MaxSameIssues != c.same {
			t.Errorf("meta %+v, want caps %d/%d", rep.meta, c.perLinter, c.same)
		}
	}
}
