package main

// heph-govet runs golangci-lint v2.14.0's own linters, one package per process
// under unitchecker (spec D1/D2/A1/A12).
//
//   - lintersdb resolves the enabled linters and golangci-lint's order
//     (GetOptimizedLinters: the go/analysis metalinter, then whole-program
//     linters such as `unused`, nolintlint last).
//   - Each linter's analyzers, settings, context setter and issues reporter
//     are unexported fields of *goanalysis.Linter, read by reflection
//     (fieldOf); a field that moved or changed type is an exit-2 error naming
//     it (I3).
//   - Each root analyzer's Run is wrapped in place, so its diagnostics go to a
//     per-analyzer collector instead of unitchecker. One synthetic analyzer,
//     emitAnalyzer, requires every root; once they have all run it builds the
//     issues as golangci-lint's runAnalyzers/buildIssues does, runs golangci's
//     per-package processors, and writes the report (report.go).
//   - unitchecker still computes facts and writes the vetx file.

import (
	"cmp"
	"context"
	"flag"
	"fmt"
	"go/token"
	"os"
	"path/filepath"
	"reflect"
	"slices"
	"strings"
	"sync"
	"unsafe"

	"golang.org/x/tools/go/analysis"
	"golang.org/x/tools/go/analysis/unitchecker"
	"golang.org/x/tools/go/packages"

	"github.com/golangci/golangci-lint/v2/pkg/fsutils"
	"github.com/golangci/golangci-lint/v2/pkg/goanalysis"
	"github.com/golangci/golangci-lint/v2/pkg/goutil"
	"github.com/golangci/golangci-lint/v2/pkg/lint"
	"github.com/golangci/golangci-lint/v2/pkg/lint/linter"
	"github.com/golangci/golangci-lint/v2/pkg/lint/lintersdb"
	"github.com/golangci/golangci-lint/v2/pkg/logutils"
	"github.com/golangci/golangci-lint/v2/pkg/result"
	"github.com/golangci/golangci-lint/v2/pkg/result/processors"
)

// contextcheckAllowed gates contextcheck (spec D8): golangci-lint hands it
// every loaded package, heph-govet only the current one, so it is refused until
// the parity test shows the findings match. Only the parity test sets it.
var contextcheckAllowed = false

// silentFallbackLinters are the linters whose setup failure is a Warnf
// followed by running nothing (spec D22). Their warnings are fatal; any other
// linter's warnings go to the log.
var silentFallbackLinters = map[string]bool{
	"gomodguard":      true,
	"gomodguard_v2":   true,
	"gomoddirectives": true,
	"revive":          true,
	"depguard":        true,
	"importas":        true,
	"gocritic":        true,
}

// keptProcessors are golangci-lint's processors that decide which findings a
// package has, in NewRunner's order (spec D6/A12). The whole-run ones (caps,
// sorting) are the gate's (D13); `diff` and `fixer` are refused or heph's own;
// the rest only shape display. TestKeptProcessorsAreGolangcis pins the list
// against NewRunner's.
//
// `max_per_file_from_linter` is not a display cap: it keeps one finding per
// file from each formatter linter (gofmt, gofumpt, goimports, gci, golines,
// swaggo), and T1's "formatters" case shows golangci-lint's findings change
// without it. A file belongs to one package (a plain unit whose test variant
// is linted is dropped by the gate, A3), so it runs per package here.
var keptProcessors = []string{
	"path_absoluter",
	"cgo",
	"filename_unadjuster",
	"invalid_issue",
	"path_relativity",
	"exclusion_paths",
	"generated_file_filter",
	"exclusion_rules",
	"nolint_filter",
	"uniq_by_line",
	"max_per_file_from_linter",
}

// lintLinter is one golangci-lint linter, reached through reflection.
type lintLinter struct {
	name      string
	analyzers []*analysis.Analyzer
	cfg       map[string]map[string]any
	setter    func(*linter.Context)
	reporter  func(*linter.Context) []*goanalysis.Issue
	ctx       *linter.Context
	log       *recLog
}

// lintGroup is one entry of GetOptimizedLinters: the metalinter, or a linter
// run on its own (`unused`). golangci-lint builds and dedupes each group's
// issues separately (runAnalyzers).
type lintGroup struct {
	name    string
	linters []*lintLinter
	roots   []*analysis.Analyzer
	linter  map[*analysis.Analyzer]string // getAnalyzerToLinterNameMapping
}

// plan is everything heph-govet set up before unitchecker runs.
type plan struct {
	lc         *lintConfig
	opts       hephOptions
	unit       *unitchecker.Config
	groups     []*lintGroup
	processors []processors.Processor
	log        *recLog // golangci-lint's own (processors, manager)
	collect    collector
	report     func([]*result.Issue) error
	// buildCache is the cfg's compiled files outside -heph-root (see newPlan).
	buildCache map[string]bool
	// fixOnly is the issues only `max_per_file_from_linter` dropped (see process).
	fixOnly map[*result.Issue]bool
	// suppressed is what the processors dropped, and why (suppress.go).
	suppressed suppressions
	// producers are the silent fact producers the enabled linters do not run (A15).
	producers []*analysis.Analyzer
}

// fieldOf reads the unexported field name of the struct v points into,
// refusing a missing field or a type that is not T (spec I3).
func fieldOf[T any](owner string, v reflect.Value, name string) (T, error) {
	p, err := fieldPtr[T](owner, v, name)
	if err != nil {
		var zero T
		return zero, err
	}
	return *p, nil
}

// setFieldOf writes the unexported field name, with fieldOf's checks.
func setFieldOf[T any](owner string, v reflect.Value, name string, value T) error {
	p, err := fieldPtr[T](owner, v, name)
	if err != nil {
		return err
	}
	*p = value
	return nil
}

func fieldPtr[T any](owner string, v reflect.Value, name string) (*T, error) {
	f := v.FieldByName(name)
	if !f.IsValid() {
		return nil, fmt.Errorf("%s has no field %q: golangci-lint changed; heph-govet's reflection bridge "+
			"needs updating (this is a heph bug)", owner, name)
	}
	if want := reflect.TypeFor[T](); f.Type() != want {
		return nil, fmt.Errorf("%s.%s is %s, want %s: golangci-lint changed; heph-govet's reflection bridge "+
			"needs updating (this is a heph bug)", owner, name, f.Type(), want)
	}
	return (*T)(unsafe.Pointer(f.UnsafeAddr())), nil
}

// extractLinter reads l's private fields (spec D1).
func extractLinter(l *goanalysis.Linter) (*lintLinter, error) {
	const owner = "goanalysis.Linter"
	v := reflect.ValueOf(l).Elem()
	out := &lintLinter{name: l.Name()}
	var err error
	if out.analyzers, err = fieldOf[[]*analysis.Analyzer](owner, v, "analyzers"); err != nil {
		return nil, err
	}
	if out.cfg, err = fieldOf[map[string]map[string]any](owner, v, "cfg"); err != nil {
		return nil, err
	}
	if out.setter, err = fieldOf[func(*linter.Context)](owner, v, "contextSetter"); err != nil {
		return nil, err
	}
	if out.reporter, err = fieldOf[func(*linter.Context) []*goanalysis.Issue](owner, v, "issuesReporter"); err != nil {
		return nil, err
	}
	return out, nil
}

// metaLinters reads MetaLinter's private linter list, in golangci's order.
func metaLinters(ml *goanalysis.MetaLinter) ([]*goanalysis.Linter, error) {
	return fieldOf[[]*goanalysis.Linter]("goanalysis.MetaLinter", reflect.ValueOf(ml).Elem(), "linters")
}

// configureLinter mirrors goanalysis.Linter.configure (linter.go): each
// analyzer's flags from the linter's settings, with golangci-lint's errors.
func configureLinter(l *lintLinter) error {
	byName := map[string]*analysis.Analyzer{}
	var names []string
	for _, a := range l.analyzers {
		byName[a.Name] = a
		names = append(names, a.Name)
	}
	for analyzerName, settings := range l.cfg {
		a := byName[analyzerName]
		if a == nil {
			return fmt.Errorf("settings key %q must be valid analyzer name, valid analyzers: %v", analyzerName, names)
		}
		for k, v := range settings {
			f := a.Flags.Lookup(k)
			if f == nil {
				var valid []string
				a.Flags.VisitAll(func(f *flag.Flag) { valid = append(valid, f.Name) })
				if len(valid) == 0 {
					return fmt.Errorf("failed to configure analyzer %s: analyzer doesn't have settings", analyzerName)
				}
				return fmt.Errorf("failed to configure analyzer %s: analyzer doesn't have setting %q, valid settings: %v",
					analyzerName, k, valid)
			}
			if err := f.Value.Set(valueToString(v)); err != nil {
				return fmt.Errorf("failed to configure analyzer %s: failed to set analyzer setting %q with value %q: %w",
					analyzerName, k, v, err)
			}
		}
	}
	return nil
}

// valueToString is goanalysis.valueToString.
func valueToString(v any) string {
	if ss, ok := v.([]string); ok {
		return strings.Join(ss, ",")
	}
	if is, ok := v.([]any); ok {
		var ss []string
		for _, i := range is {
			ss = append(ss, fmt.Sprint(i))
		}
		return valueToString(ss)
	}
	return fmt.Sprint(v)
}

// preRun mirrors goanalysis.Linter.preRun: validate, configure, then the
// context setter (spec A4).
func preRun(l *lintLinter) error {
	if err := analysis.Validate(l.analyzers); err != nil {
		return fmt.Errorf("failed to validate analyzers: %w", err)
	}
	if err := configureLinter(l); err != nil {
		return fmt.Errorf("failed to configure analyzers: %w", err)
	}
	if l.setter != nil {
		l.setter(l.ctx)
	}
	return nil
}

// newPlan resolves the enabled linters, sets each up as golangci-lint's
// preRun does, and wires the emission analyzer's collectors.
func newPlan(lc *lintConfig, unit *unitchecker.Config, opts hephOptions) (*plan, error) {
	p := &plan{lc: lc, opts: opts, unit: unit, log: newRecLog("golangci-lint")}
	p.collect.byAnalyzer = map[*analysis.Analyzer]*collected{}
	files := unit.GoFiles
	stub := []*packages.Package{{ID: unitID(unit), PkgPath: unit.ImportPath, GoFiles: files, CompiledGoFiles: files}}
	// A compiled file outside -heph-root is a build-cache artifact: cgo's
	// output (`x.cgo1.go`, `_cgo_gotypes.go`), which `go vet` writes to its work
	// directory. golangci-lint compiles the same files into GOCACHE, where
	// `go list -compiled` names them without a `.go` suffix, so they map no
	// position back (filename_unadjuster) and its cgo processor drops their
	// issues. heph-govet does the same for every compiled file outside the
	// workspace: the unadjuster does not see it, and dropBuildCacheFiles drops
	// its issues right after the cgo processor.
	compiled := files
	if opts.root != "" {
		compiled = nil
		p.buildCache = map[string]bool{}
		for _, f := range files {
			if _, ok := p.workspaceRel(f); ok {
				compiled = append(compiled, f)
			} else {
				p.buildCache[filepath.Clean(f)] = true
			}
		}
	}
	runnerStub := []*packages.Package{{ID: unitID(unit), PkgPath: unit.ImportPath, GoFiles: files, CompiledGoFiles: compiled}}

	// The fact producers are built first, so the lint's own settings are the
	// last ones written to a shared analyzer (facts.go).
	prodCfg, err := producerConfig(lc.cfg.Run.Go)
	if err != nil {
		return nil, err
	}
	pls, err := producerLinters(prodCfg, unit.ModulePath)
	if err != nil {
		return nil, err
	}

	forceRuleguardFailOn(lc.cfg)
	var m *lintersdb.Manager
	err = buildGolangci(unit.ModulePath, func() (err error) {
		m, err = lintersdb.NewManager(p.log, lc.cfg, lintersdb.NewLinterBuilder())
		return err
	})
	if err != nil {
		return nil, fmt.Errorf("resolve linters: %w", err)
	}
	enabled, err := m.GetEnabledLintersMap()
	if err != nil {
		return nil, fmt.Errorf("resolve linters: %w", err)
	}
	if _, ok := enabled["contextcheck"]; ok && !contextcheckAllowed {
		return nil, &refusalError{msg: "linter `contextcheck` is not supported yet: golangci-lint analyzes it " +
			"over every loaded package and heph-govet sees one, so its findings are not yet known to match. " +
			"Disable it with `linters.disable: [contextcheck]`"}
	}
	if err := checkStaging(lc, enabled, opts); err != nil {
		return nil, err
	}
	ordered, err := m.GetOptimizedLinters()
	if err != nil {
		return nil, fmt.Errorf("resolve linters: %w", err)
	}
	for _, lcfg := range ordered {
		var gls []*goanalysis.Linter
		switch l := lcfg.Linter.(type) {
		case *goanalysis.MetaLinter:
			if gls, err = metaLinters(l); err != nil {
				return nil, err
			}
		case *goanalysis.Linter:
			gls = []*goanalysis.Linter{l}
		case linter.Noop:
			// A deprecated or inactivated linter: golangci-lint's own warning,
			// and nothing runs (spec A4's exception).
			nlog := newRecLog(l.Name())
			if _, err := l.Run(context.Background(), &linter.Context{Cfg: lc.cfg, Log: nlog}); err != nil {
				return nil, fmt.Errorf("linter %s: %w", l.Name(), err)
			}
			nlog.forward()
			continue
		default:
			return nil, fmt.Errorf("linter %s is a %T, not a *goanalysis.Linter: heph-govet cannot run it "+
				"(this is a heph bug)", lcfg.Name(), lcfg.Linter)
		}
		g := &lintGroup{name: lcfg.Name(), linter: map[*analysis.Analyzer]string{}}
		for _, gl := range gls {
			l, err := extractLinter(gl)
			if err != nil {
				return nil, err
			}
			l.log = newRecLog(l.name)
			l.ctx = &linter.Context{Packages: stub, OriginalPackages: stub, Cfg: lc.cfg, Log: l.log}
			if err := preRun(l); err != nil {
				return nil, fmt.Errorf("linter %s: %w", l.name, err)
			}
			if err := l.log.check(silentFallbackLinters[l.name]); err != nil {
				return nil, err
			}
			g.linters = append(g.linters, l)
			for _, a := range l.analyzers {
				g.linter[a] = l.name
			}
			g.roots = append(g.roots, l.analyzers...)
		}
		p.groups = append(p.groups, g)
	}

	// Every run writes the same facts whatever its config (spec A15).
	var all []*analysis.Analyzer
	cov := newFactCoverage()
	enabledNames := map[string]bool{}
	for _, g := range p.groups {
		for _, l := range g.linters {
			enabledNames[l.name] = true
			all = append(all, l.analyzers...)
		}
		for _, a := range g.roots {
			cov.add(a)
		}
	}
	for _, pl := range pls {
		all = append(all, pl.linter.analyzers...)
	}
	if err := registerFactTypes(all); err != nil {
		return nil, err
	}
	if p.producers, err = silentProducers(pls, cov, enabledNames, prodCfg, stub); err != nil {
		return nil, err
	}

	var runner *lint.Runner
	err = buildGolangci(unit.ModulePath, func() (err error) {
		runner, err = lint.NewRunner(p.log, lc.cfg, goutil.NewEnv(p.log), fsutils.NewLineCache(fsutils.NewFileCache()),
			fsutils.NewFileCache(), m, &linter.Context{Packages: runnerStub, OriginalPackages: runnerStub, Cfg: lc.cfg, Log: p.log})
		return err
	})
	if err != nil {
		return nil, fmt.Errorf("set up golangci-lint's processors: %w", err)
	}
	for _, proc := range runner.Processors {
		if slices.Contains(keptProcessors, proc.Name()) {
			p.processors = append(p.processors, proc)
		}
	}
	if err := p.log.check(false); err != nil {
		return nil, err
	}
	return p, nil
}

// roots is every root analyzer, deduplicated, for emitAnalyzer's Requires.
func (p *plan) roots() []*analysis.Analyzer {
	seen := map[*analysis.Analyzer]bool{}
	var out []*analysis.Analyzer
	for _, g := range p.groups {
		for _, a := range g.roots {
			if !seen[a] {
				seen[a] = true
				out = append(out, a)
			}
		}
	}
	return out
}

// emitAnalyzer wraps every root's Run so its diagnostics are collected, and
// returns the analyzer that turns them into the report once all have run.
func (p *plan) emitAnalyzer() *analysis.Analyzer {
	roots := p.roots()
	for _, a := range roots {
		p.collect.wrap(a)
	}
	return &analysis.Analyzer{
		Name:     "heph_emit",
		Doc:      "builds golangci-lint's issues from every enabled linter and writes heph's lint report",
		Requires: append(roots, p.producers...),
		Run:      p.emit,
	}
}

func (p *plan) emit(pass *analysis.Pass) (any, error) {
	issues := p.buildIssues(pass)
	for _, g := range p.groups {
		for _, l := range g.linters {
			if err := l.log.check(silentFallbackLinters[l.name]); err != nil {
				return nil, err
			}
		}
	}
	issues, err := p.process(issues)
	if err != nil {
		return nil, err
	}
	if err := p.report(issues); err != nil {
		return nil, err
	}
	// Every other analyzer has run and the report is written: rename the
	// files for the facts file's export (reproducible.go).
	return nil, trimFileNames(pass.Fset, pass.Files, p.opts.root)
}

// unorderedReporters are the issue reporters whose issues golangci-lint
// receives in a different order from run to run (spec D58). uniq_by_line keeps
// the first issue on a line and runs before sort_results, so for these
// golangci-lint itself keeps a random one where two issues share a line.
// heph-govet orders their issues first (compareUnordered), so a unit's result
// is the same on every run and machine. Every other linter reports in an order
// fixed by its code, which heph-govet keeps, so it keeps golangci-lint's pick.
//
// revive: GetLintingRules builds its rule list by ranging over the config's
// rules map, and lints each file in its own goroutine, sending every failure
// down one channel; within a file the rules run in that list's order.
//
// gosec: LoadRules and LoadAnalyzers register its AST rules and its SSA
// analyzers by ranging over maps. Its issues are the rules' (file by file, in
// AST walk order, the rules of one node in map order), then the analyzers' (one
// analyzer's after another's, in map order).
//
// The rest were seen in one order across runs (errcheck, gocritic,
// staticcheck, unused, on x/net's http2) or report from one sequential pass.
var unorderedReporters = map[string]bool{
	"revive": true,
	"gosec":  true,
}

// compareUnordered is heph-govet's tie-break for an unordered reporter's
// issues: position (file, line, column), then the issue's text, which both
// linters start with the rule's name or ID. Where golangci-lint picks at
// random, any order is one of its outcomes. Where its order is fixed, this key
// keeps its pick except on a line where:
//   - one revive rule reports two messages: golangci-lint keeps the rule's
//     first report, heph-govet the earlier column, then the text;
//   - a gosec rule and a gosec analyzer both report: golangci-lint keeps the
//     rule's issue (the rules run first), heph-govet the earlier column;
//   - two gosec rules report on nodes starting at one column: golangci-lint
//     keeps the enclosing node's (the walk is pre-order), heph-govet the text
//     that sorts first.
func compareUnordered(a, b *result.Issue) int {
	return cmp.Or(cmp.Compare(a.FilePath(), b.FilePath()), cmp.Compare(a.Line(), b.Line()),
		cmp.Compare(a.Column(), b.Column()), cmp.Compare(a.Text, b.Text))
}

// buildIssues is golangci-lint's runAnalyzers + extractDiagnostics +
// buildIssues for one package: per group, the issues reporters' issues, then
// the roots' diagnostics in depth-first post-order over Requires, deduplicated
// on (position, analyzer, message).
func (p *plan) buildIssues(pass *analysis.Pass) []*result.Issue {
	stub := &packages.Package{ID: unitID(p.unit), PkgPath: p.unit.ImportPath, Fset: pass.Fset}
	var out []*result.Issue
	for _, g := range p.groups {
		var issues []*result.Issue
		for _, l := range g.linters {
			if l.reporter == nil {
				continue
			}
			start := len(issues)
			for _, is := range l.reporter(l.ctx) {
				if is.Pkg == nil {
					is.Pkg = stub
				}
				issues = append(issues, is.Issue)
			}
			if unorderedReporters[l.name] {
				slices.SortFunc(issues[start:], compareUnordered)
			}
		}

		isRoot := map[*analysis.Analyzer]bool{}
		for _, a := range g.roots {
			isRoot[a] = true
		}
		visited := map[*analysis.Analyzer]bool{}
		type key struct {
			token.Position
			*analysis.Analyzer
			message string
		}
		seen := map[key]bool{}
		var visit func([]*analysis.Analyzer)
		visit = func(as []*analysis.Analyzer) {
			for _, a := range as {
				if visited[a] {
					continue
				}
				visited[a] = true
				visit(a.Requires)
				if !isRoot[a] {
					continue
				}
				c := p.collect.get(a)
				if c == nil {
					continue
				}
				for _, d := range c.diags {
					pos := goanalysis.GetFilePositionFor(c.fset, d.Pos)
					k := key{pos, a, d.Message}
					if seen[k] {
						continue
					}
					seen[k] = true
					issues = append(issues, diagIssues(c.fset, a, g.linter[a], d, pos, stub)...)
				}
			}
		}
		visit(g.roots)

		for _, is := range issues {
			if is.FromLinter == "" {
				is.FromLinter = g.name
			}
		}
		out = append(out, issues...)
	}
	return out
}

// diagIssues is goanalysis.buildIssues for one diagnostic.
func diagIssues(fset *token.FileSet, a *analysis.Analyzer, linterName string, d analysis.Diagnostic,
	pos token.Position, pkg *packages.Package,
) []*result.Issue {
	text := d.Message
	if a.Name != linterName {
		text = fmt.Sprintf("%s: %s", a.Name, d.Message)
	}
	file := fset.File(d.Pos)
	var fixes []analysis.SuggestedFix
	for _, sf := range d.SuggestedFixes {
		if file == nil || !strings.HasSuffix(file.Name(), ".go") {
			continue
		}
		nsf := analysis.SuggestedFix{Message: sf.Message}
		for _, edit := range sf.TextEdits {
			if outsideFile(file, edit.Pos) || (edit.End.IsValid() && outsideFile(file, edit.End)) {
				continue
			}
			end := edit.End
			if !end.IsValid() {
				end = edit.Pos
			}
			nsf.TextEdits = append(nsf.TextEdits, analysis.TextEdit{
				Pos:     token.Pos(file.Offset(edit.Pos)),
				End:     token.Pos(file.Offset(end)),
				NewText: edit.NewText,
			})
		}
		fixes = append(fixes, nsf)
	}
	out := []*result.Issue{{FromLinter: linterName, Text: text, Pos: pos, Pkg: pkg, SuggestedFixes: fixes}}
	for _, info := range d.Related {
		relatedPos := fset.Position(info.Pos)
		if relatedPos.Filename != pos.Filename {
			relatedPos = pos
		}
		out = append(out, &result.Issue{
			FromLinter: linterName,
			Text:       fmt.Sprintf("%s(related information): %s", a.Name, info.Message),
			Pos:        relatedPos,
			Pkg:        pkg,
		})
	}
	return out
}

func outsideFile(f *token.File, p token.Pos) bool {
	return int(p) < f.Base() || int(p) > f.Base()+f.Size()
}

// process runs the kept processors in order, then each one's Finish, as
// golangci-lint's processLintResults does. A processor error fails the run
// (spec A12); golangci-lint would warn and keep that processor's input.
//
// The issues `max_per_file_from_linter` drops stay in the result, in their
// place, and are recorded in p.fixOnly: golangci-lint `--fix` lifts that cap
// (NeedFix), so heph's fixer applies them while the gate skips them (D26).
func (p *plan) process(issues []*result.Issue) ([]*result.Issue, error) {
	if len(issues) != 0 {
		for _, proc := range p.processors {
			// A recorded filter's input, before Process reorders it (nolint_filter sorts in place).
			reason := suppressionReasons[proc.Name()]
			in := issues
			if reason != "" {
				in = slices.Clone(issues)
			}
			out, err := proc.Process(issues)
			if err != nil {
				return nil, fmt.Errorf("golangci-lint's %s processor: %w", proc.Name(), err)
			}
			if out == nil {
				out = []*result.Issue{}
			}
			if reason != "" {
				if err := p.recordDropped(proc, reason, in, out); err != nil {
					return nil, err
				}
			}
			if proc.Name() == "max_per_file_from_linter" && len(out) != len(issues) {
				kept := make(map[*result.Issue]bool, len(out))
				for _, is := range out {
					kept[is] = true
				}
				p.fixOnly = map[*result.Issue]bool{}
				for _, is := range issues {
					if !kept[is] {
						p.fixOnly[is] = true
					}
				}
				out = issues
			}
			issues = out
			if proc.Name() == "cgo" {
				issues = p.dropBuildCacheFiles(issues)
			}
		}
	}
	for _, proc := range p.processors {
		proc.Finish()
	}
	if err := p.log.check(false); err != nil {
		return nil, err
	}
	return issues, nil
}

// dropBuildCacheFiles drops the issues in a compiled file outside -heph-root,
// as golangci-lint's cgo processor drops those in GOCACHE (see newPlan).
func (p *plan) dropBuildCacheFiles(issues []*result.Issue) []*result.Issue {
	if len(p.buildCache) == 0 {
		return issues
	}
	return slices.DeleteFunc(issues, func(is *result.Issue) bool {
		return p.buildCache[filepath.Clean(is.FilePath())]
	})
}

// collector holds each root analyzer's diagnostics, in report order.
type collector struct {
	mu         sync.Mutex
	byAnalyzer map[*analysis.Analyzer]*collected
}

type collected struct {
	mu    sync.Mutex
	fset  *token.FileSet
	diags []analysis.Diagnostic
}

// wrap swaps a's Run, in place (analyzer identity is shared through
// Requires), for one that sends pass.Report to a's collector.
func (c *collector) wrap(a *analysis.Analyzer) {
	run := a.Run
	a.Run = func(pass *analysis.Pass) (any, error) {
		col := &collected{fset: pass.Fset}
		c.mu.Lock()
		c.byAnalyzer[a] = col
		c.mu.Unlock()
		pass.Report = func(d analysis.Diagnostic) {
			col.mu.Lock()
			col.diags = append(col.diags, d)
			col.mu.Unlock()
		}
		res, err := run(pass)
		if err != nil {
			// unitchecker reports only the emit analyzer's "failed prerequisites";
			// the reason is printed here, as golangci-lint prints "can't run linter".
			fmt.Fprintf(os.Stderr, "heph-govet: analyzer %s: %v\n", a.Name, err)
		}
		return res, err
	}
}

func (c *collector) get(a *analysis.Analyzer) *collected {
	c.mu.Lock()
	defer c.mu.Unlock()
	return c.byAnalyzer[a]
}

// unitID is the package's report key: the cfg's ID, else its import path.
func unitID(u *unitchecker.Config) string {
	if u.ID != "" {
		return u.ID
	}
	return u.ImportPath
}

// recLog is a golangci-lint logutils.Log that records errors and warnings, so
// heph-govet can fail on them (spec A4/D22) instead of golangci-lint's
// warn-and-run-nothing. Safe for concurrent use: analyzers run in parallel.
type recLog struct {
	name  string
	mu    sync.Mutex
	errs  []string
	warns []string
}

func newRecLog(name string) *recLog { return &recLog{name: name} }

func (l *recLog) Fatalf(format string, args ...any) {
	fatal(fmt.Sprintf("%s: %s", l.name, fmt.Sprintf(format, args...)))
}

func (l *recLog) Panicf(format string, args ...any) { panic(fmt.Sprintf(format, args...)) }

func (l *recLog) Errorf(format string, args ...any) {
	l.mu.Lock()
	defer l.mu.Unlock()
	l.errs = append(l.errs, fmt.Sprintf(format, args...))
}

func (l *recLog) Warnf(format string, args ...any) {
	l.mu.Lock()
	defer l.mu.Unlock()
	l.warns = append(l.warns, fmt.Sprintf(format, args...))
}

func (*recLog) Infof(string, ...any) {}

func (l *recLog) Child(string) logutils.Log { return l }

func (*recLog) SetLevel(logutils.LogLevel) {}

// check drains what was logged: an error, or a warning when fatalWarn, is
// returned; other warnings go to stderr.
func (l *recLog) check(fatalWarn bool) error {
	l.mu.Lock()
	errs, warns := l.errs, l.warns
	l.errs, l.warns = nil, nil
	l.mu.Unlock()
	if len(errs) > 0 {
		return fmt.Errorf("linter %s: %s", l.name, strings.Join(errs, "; "))
	}
	if fatalWarn && len(warns) > 0 {
		return fmt.Errorf("linter %s: %s (it would otherwise run nothing)", l.name, strings.Join(warns, "; "))
	}
	for _, w := range warns {
		fmt.Fprintf(os.Stderr, "heph-govet: %s: warning: %s\n", l.name, w)
	}
	return nil
}

// forward prints everything logged, as golangci-lint would.
func (l *recLog) forward() {
	l.mu.Lock()
	defer l.mu.Unlock()
	for _, e := range slices.Concat(l.errs, l.warns) {
		fmt.Fprintf(os.Stderr, "heph-govet: %s: %s\n", l.name, e)
	}
	l.errs, l.warns = nil, nil
}
