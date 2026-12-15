package main

// Spec A1/A4 rows for the emission path, in process: the order and shape of
// the issues built from the collected diagnostics, the collectors under
// concurrency, and the logs that fail a run.

import (
	"errors"
	"fmt"
	"go/parser"
	"go/token"
	"slices"
	"strings"
	"sync"
	"testing"

	"github.com/golangci/golangci-lint/v2/pkg/goanalysis"
	"github.com/golangci/golangci-lint/v2/pkg/lint/linter"
	"github.com/golangci/golangci-lint/v2/pkg/result"
	"golang.org/x/tools/go/analysis"
	"golang.org/x/tools/go/analysis/unitchecker"
)

// emitFixture is a file set with two files, p.go (lines 1-6) and q.go.
func emitFixture(t *testing.T) (fset *token.FileSet, p, q *token.File) {
	t.Helper()
	fset = token.NewFileSet()
	for _, f := range []struct{ name, src string }{
		{"/ws/p/p.go", "package p\n\nvar A = 1\nvar B = 2\nvar C = 3\nvar D = 4\n"},
		{"/ws/p/q.go", "package p\n\nvar E = 5\n"},
	} {
		if _, err := parser.ParseFile(fset, f.name, f.src, 0); err != nil {
			t.Fatal(err)
		}
	}
	fset.Iterate(func(f *token.File) bool {
		if strings.HasSuffix(f.Name(), "p.go") {
			p = f
		} else {
			q = f
		}
		return true
	})
	return fset, p, q
}

func newTestPlan() *plan {
	p := &plan{unit: &unitchecker.Config{ImportPath: "example.com/p"}, log: newRecLog("golangci-lint")}
	p.collect.byAnalyzer = map[*analysis.Analyzer]*collected{}
	return p
}

// reportsAll is an analyzer that reports diags.
func reportsAll(name string, diags ...analysis.Diagnostic) *analysis.Analyzer {
	return &analysis.Analyzer{Name: name, Doc: name, Run: func(pass *analysis.Pass) (any, error) {
		for _, d := range diags {
			pass.Report(d)
		}
		return nil, nil
	}}
}

// A1: per group, the issue reporters' issues come first, then the roots'
// diagnostics in depth-first post-order over Requires; a diagnostic is
// prefixed with its analyzer's name unless that is the linter's; Related
// information becomes issues of its own, at the diagnostic's position when
// it points into another file; duplicates of (position, analyzer, message)
// are dropped.
func TestIssueOrderPrefixRelatedDedupe(t *testing.T) {
	fset, pf, qf := emitFixture(t)
	at := func(line int) token.Pos { return pf.LineStart(line) }

	d := reportsAll("d", analysis.Diagnostic{Pos: at(3), Message: "not a root"})
	b := reportsAll("b", analysis.Diagnostic{Pos: at(4), Message: "from b", Related: []analysis.RelatedInformation{
		{Pos: at(6), Message: "see here"},
		{Pos: qf.LineStart(3), Message: "in another file"},
	}})
	b.Requires = []*analysis.Analyzer{d}
	a := reportsAll("a",
		analysis.Diagnostic{Pos: at(5), Message: "twice"},
		analysis.Diagnostic{Pos: at(5), Message: "twice"},
		analysis.Diagnostic{Pos: at(3), Message: "shared"})
	a.Requires = []*analysis.Analyzer{b}
	solo := reportsAll("solo", analysis.Diagnostic{Pos: at(3), Message: "shared"})

	p := newTestPlan()
	reporter := &lintLinter{name: "rep", reporter: func(*linter.Context) []*goanalysis.Issue {
		return []*goanalysis.Issue{{Issue: &result.Issue{Text: "reported", Pos: token.Position{Filename: "/ws/p/p.go", Line: 6}}}}
	}}
	g := &lintGroup{
		name:    "metalinter",
		linters: []*lintLinter{{name: "multi", analyzers: []*analysis.Analyzer{a, b}}, {name: "solo", analyzers: []*analysis.Analyzer{solo}}, reporter},
		roots:   []*analysis.Analyzer{a, solo, b},
		linter:  map[*analysis.Analyzer]string{a: "multi", b: "multi", solo: "solo"},
	}
	p.groups = []*lintGroup{g}
	for _, r := range g.roots {
		p.collect.wrap(r)
	}
	pass := &analysis.Pass{Fset: fset}
	for _, an := range []*analysis.Analyzer{d, b, a, solo} {
		// d is no root: unitchecker's own Report gets its diagnostics.
		if _, err := an.Run(&analysis.Pass{Fset: fset, Report: func(analysis.Diagnostic) {}}); err != nil {
			t.Fatal(err)
		}
	}

	var got []string
	for _, is := range p.buildIssues(pass) {
		got = append(got, fmt.Sprintf("%s %d %s", is.FromLinter, is.Pos.Line, is.Text))
	}
	want := []string{
		"metalinter 6 reported",
		"multi 4 b: from b",
		"multi 6 b(related information): see here",
		"multi 4 b(related information): in another file",
		"multi 5 a: twice",
		"multi 3 a: shared",
		"solo 3 shared",
	}
	if !slices.Equal(got, want) {
		t.Errorf("issues:\n%s\nwant:\n%s", strings.Join(got, "\n"), strings.Join(want, "\n"))
	}
}

// A1: the collectors take diagnostics from analyzers running at once, and
// from several goroutines of one analyzer, and lose none. CI runs this under
// `go test -race`.
func TestCollectorsUnderConcurrency(t *testing.T) {
	fset, pf, _ := emitFixture(t)
	const analyzers, goroutines, each = 8, 8, 50
	p := newTestPlan()
	var roots []*analysis.Analyzer
	for i := range analyzers {
		a := &analysis.Analyzer{Name: fmt.Sprintf("a%d", i), Doc: "a", Run: func(pass *analysis.Pass) (any, error) {
			var wg sync.WaitGroup
			for g := range goroutines {
				wg.Go(func() {
					for n := range each {
						pass.Report(analysis.Diagnostic{Pos: pf.LineStart(3), Message: fmt.Sprintf("%d/%d", g, n)})
					}
				})
			}
			wg.Wait()
			return nil, nil
		}}
		p.collect.wrap(a)
		roots = append(roots, a)
	}
	var wg sync.WaitGroup
	for _, a := range roots {
		wg.Go(func() {
			if _, err := a.Run(&analysis.Pass{Fset: fset}); err != nil {
				t.Error(err)
			}
		})
	}
	wg.Wait()
	for _, a := range roots {
		if c := p.collect.get(a); c == nil || len(c.diags) != goroutines*each {
			t.Errorf("%s: collected %v diagnostics, want %d", a.Name, c, goroutines*each)
		}
	}
}

// A4: a log recorded while the analyzers run fails the emission analyzer, so
// no report is written: an error from any linter, a warning from a
// silent-fallback one. Another linter's warning does not fail it.
func TestRunLogFailsTheRun(t *testing.T) {
	for _, c := range []struct {
		name, linter string
		log          func(*recLog)
		fails        bool
	}{
		{"error", "gosec", func(l *recLog) { l.Errorf("boom") }, true},
		{"fallback warning", "revive", func(l *recLog) { l.Warnf("fell back") }, true},
		{"warning", "gosec", func(l *recLog) { l.Warnf("just so you know") }, false},
	} {
		t.Run(c.name, func(t *testing.T) {
			p := newTestPlan()
			l := &lintLinter{name: c.linter, log: newRecLog(c.linter)}
			p.groups = []*lintGroup{{name: c.linter, linters: []*lintLinter{l}}}
			reported := false
			p.report = func([]*result.Issue) error { reported = true; return nil }
			c.log(l.log)
			_, err := p.emit(&analysis.Pass{Fset: token.NewFileSet()})
			if c.fails {
				if err == nil || !strings.Contains(err.Error(), c.linter) || reported {
					t.Fatalf("emit = %v, reported %v; want an error naming %s and no report", err, reported, c.linter)
				}
				return
			}
			if err != nil || !reported {
				t.Fatalf("emit = %v, reported %v; want a report", err, reported)
			}
		})
	}
}

// A4: preRun validates each linter's analyzers as golangci-lint does
// (linter.go:184): an invalid set fails setup, before anything runs.
func TestPreRunValidates(t *testing.T) {
	a := &analysis.Analyzer{Name: "a", Doc: "a", Run: func(*analysis.Pass) (any, error) { return nil, nil }}
	b := &analysis.Analyzer{Name: "b", Doc: "b", Run: a.Run, Requires: []*analysis.Analyzer{a}}
	a.Requires = []*analysis.Analyzer{b} // a cycle
	err := preRun(&lintLinter{name: "cyclic", analyzers: []*analysis.Analyzer{a}})
	if err == nil || !strings.Contains(err.Error(), "failed to validate analyzers") || !strings.Contains(err.Error(), "cycle") {
		t.Fatalf("preRun = %v, want golangci-lint's validation error", err)
	}
	noDoc := &analysis.Analyzer{Name: "nodoc", Run: a.Run}
	if err := preRun(&lintLinter{name: "nodoc", analyzers: []*analysis.Analyzer{noDoc}}); err == nil {
		t.Fatal("an analyzer with no Doc passed validation")
	}
	if err := errors.Unwrap(preRun(&lintLinter{name: "ok"})); err != nil {
		t.Fatalf("an empty linter fails setup: %v", err)
	}
}
