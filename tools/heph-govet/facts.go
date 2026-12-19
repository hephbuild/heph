package main

// Fact producers (spec A5, A15, D12).
//
// A dependency's facts are written by the run that analyzed it, under that
// run's config, and read by every importer, under the importer's. golangci-lint
// loads the whole program with one config, so it never meets the case where
// the two differ. heph-govet does, so the set of analyzers that write facts
// does not depend on the config:
//
//   - the producers are every analyzer with fact types (Requires included)
//     across every linter golangci-lint's builder constructs, under its default
//     config with every govet analyzer on (producerConfig);
//   - every run gob-registers all their fact types (A5), so a facts file any
//     run wrote decodes in any other;
//   - a lint run (`_lint-analyze`) runs the producers its enabled linters do
//     not already run as silent roots: they write facts and report nothing;
//   - a facts-only run (`-heph-facts-only`, the `_lint-facts` target, D12)
//     runs the producers alone, under golangci-lint's default config.
//
// A setting that shapes facts (govet `printf.funcs`) applies only in the
// packages analyzed under the config that sets it (exemption E8, D20).

import (
	"encoding/gob"
	"fmt"
	"os"
	"reflect"

	"golang.org/x/tools/go/analysis"
	"golang.org/x/tools/go/packages"

	"github.com/golangci/golangci-lint/v2/pkg/config"
	"github.com/golangci/golangci-lint/v2/pkg/goanalysis"
	"github.com/golangci/golangci-lint/v2/pkg/lint/linter"
	"github.com/golangci/golangci-lint/v2/pkg/lint/lintersdb"
)

// producerConfig is the config the fact producers are constructed under:
// golangci-lint's default (NoConfig) with every govet analyzer enabled, so
// govet's whole analyzer list, and with it every govet producer, is built.
func producerConfig(runGo string) (*config.Config, error) {
	lc, err := loadLintConfig("", runGo, newRecLog("golangci-lint config"))
	if err != nil {
		return nil, fmt.Errorf("load golangci-lint's default config for the fact producers: %w", err)
	}
	lc.cfg.Linters.Settings.Govet.EnableAll = true
	return lc.cfg, nil
}

// producerLinter is a linter of the producer build with the producers it owns.
type producerLinter struct {
	linter    *lintLinter
	producers []*analysis.Analyzer
}

// producerLinters builds every linter under cfg and keeps those owning a fact
// producer, in the builder's order, each with its producers in depth-first
// order over Requires. It is called before the lint's own linters are built:
// a linter constructor may set flags on a shared analyzer, and the lint's
// settings must be the last ones written.
func producerLinters(cfg *config.Config, modulePath string) ([]producerLinter, error) {
	var m *lintersdb.Manager
	err := buildGolangci(modulePath, func() (err error) {
		m, err = lintersdb.NewManager(newRecLog("golangci-lint"), cfg, lintersdb.NewLinterBuilder())
		return err
	})
	if err != nil {
		return nil, fmt.Errorf("build the fact producers: %w", err)
	}
	var out []producerLinter
	for _, lcfg := range m.GetAllSupportedLinterConfigs() {
		gl, ok := lcfg.Linter.(*goanalysis.Linter)
		if !ok {
			continue // linter.Noop: deprecated, runs nothing
		}
		l, err := extractLinter(gl)
		if err != nil {
			return nil, err
		}
		seen := map[*analysis.Analyzer]bool{}
		var producers []*analysis.Analyzer
		var walk func(a *analysis.Analyzer)
		walk = func(a *analysis.Analyzer) {
			if seen[a] {
				return
			}
			seen[a] = true
			for _, r := range a.Requires {
				walk(r)
			}
			if len(a.FactTypes) > 0 {
				producers = append(producers, a)
			}
		}
		for _, a := range l.analyzers {
			walk(a)
		}
		if len(producers) > 0 {
			out = append(out, producerLinter{linter: l, producers: producers})
		}
	}
	return out, nil
}

// registerFactTypes gob-registers the fact types of every analyzer reachable
// from as (spec A5). unitchecker registers only those of the analyzers it
// runs; a facts file written by a run with another config must still decode.
// It then fixes their gob type ids (fixGobTypeIDs), in the same order.
func registerFactTypes(as []*analysis.Analyzer) error {
	seen := map[*analysis.Analyzer]bool{}
	var facts []reflect.Type
	var walk func(a *analysis.Analyzer)
	walk = func(a *analysis.Analyzer) {
		if seen[a] {
			return
		}
		seen[a] = true
		for _, f := range a.FactTypes {
			gob.Register(f)
			facts = append(facts, reflect.TypeOf(f))
		}
		for _, r := range a.Requires {
			walk(r)
		}
	}
	for _, a := range as {
		walk(a)
	}
	return fixGobTypeIDs(facts)
}

// factCoverage is what the lint's own analyzers already run: their closure
// over Requires, and the fact types it exports. Two analyzers may not export
// one fact type (analysis.Validate), and some linters build a fresh analyzer
// per construction (gochecksumtype, contextcheck), so a producer whose fact
// type is covered is the lint's own under another pointer.
type factCoverage struct {
	analyzers map[*analysis.Analyzer]bool
	types     map[reflect.Type]bool
}

func newFactCoverage() *factCoverage {
	return &factCoverage{analyzers: map[*analysis.Analyzer]bool{}, types: map[reflect.Type]bool{}}
}

func (c *factCoverage) add(a *analysis.Analyzer) {
	if c.analyzers[a] {
		return
	}
	c.analyzers[a] = true
	for _, f := range a.FactTypes {
		c.types[reflect.TypeOf(f)] = true
	}
	for _, r := range a.Requires {
		c.add(r)
	}
}

func (c *factCoverage) covers(a *analysis.Analyzer) bool {
	if c.analyzers[a] {
		return true
	}
	for _, f := range a.FactTypes {
		if c.types[reflect.TypeOf(f)] {
			return true
		}
	}
	return false
}

// silentProducers sets up the producers cov does not cover and returns them,
// silenced. A linter enabled in the lint (enabled[name]) was already set up
// under the lint's settings and is not set up again: its producer runs with
// the flags the lint gave it. Any other owner is set up as golangci-lint's
// preRun does, under the producer config.
func silentProducers(pls []producerLinter, cov *factCoverage, enabled map[string]bool,
	cfg *config.Config, stub []*packages.Package) ([]*analysis.Analyzer, error) {
	var out []*analysis.Analyzer
	for _, pl := range pls {
		var mine []*analysis.Analyzer
		for _, a := range pl.producers {
			if unreadProducer(a) {
				continue
			}
			if !cov.covers(a) {
				cov.add(a)
				mine = append(mine, a)
			}
		}
		if len(mine) == 0 {
			continue
		}
		l := pl.linter
		if !enabled[l.name] {
			l.log = newRecLog(l.name)
			l.ctx = &linter.Context{Packages: stub, OriginalPackages: stub, Cfg: cfg, Log: l.log}
			if err := preRun(l); err != nil {
				return nil, fmt.Errorf("fact producer %s: %w", l.name, err)
			}
			if err := l.log.check(silentFallbackLinters[l.name]); err != nil {
				return nil, err
			}
		}
		for _, a := range mine {
			silence(a)
		}
		out = append(out, mine...)
	}
	return out, nil
}

// unreadProducer reports whether no analyzer heph-govet runs reads a's facts,
// so a silent run of it costs time and changes no finding (spec D60):
//   - findcall's facts feed only its own facts (it exports a package fact when
//     any object fact is visible); its diagnostics come from the package's own
//     call sites, never from a fact;
//   - contextcheck's are read by contextcheck alone, which is refused (D24)
//     unless contextcheckAllowed.
//
// The lint's own analyzers are not silent producers, so an enabled findcall
// still runs, as golangci-lint runs it.
func unreadProducer(a *analysis.Analyzer) bool {
	switch a.Name {
	case "findcall":
		return true
	case "contextcheck":
		return !contextcheckAllowed
	}
	return false
}

// silence swaps a's Run, in place, for one that drops its diagnostics: a
// producer run for its facts reports nothing. An error still fails the run, as
// any action's error fails golangci-lint's (runner.go), and is printed here
// since unitchecker names only the failed prerequisite.
func silence(a *analysis.Analyzer) {
	run := a.Run
	a.Run = func(pass *analysis.Pass) (any, error) {
		pass.Report = func(analysis.Diagnostic) {}
		res, err := run(pass)
		if err != nil {
			fmt.Fprintf(os.Stderr, "heph-govet: fact producer %s: %v\n", a.Name, err)
		}
		return res, err
	}
}

// factsOnlyAnalyzers is the facts-only run's analyzer set (D12): every
// producer whose facts something reads (unreadProducer, D60), set up under
// golangci-lint's default config, silenced. No
// emission analyzer: unitchecker's VetxOnly filter keeps every analyzer that
// requires a producer, and the emission analyzer requires them all.
func factsOnlyAnalyzers(unit unitStub, runGo string) ([]*analysis.Analyzer, error) {
	cfg, err := producerConfig(runGo)
	if err != nil {
		return nil, err
	}
	pls, err := producerLinters(cfg, unit.modulePath)
	if err != nil {
		return nil, err
	}
	var all []*analysis.Analyzer
	for _, pl := range pls {
		all = append(all, pl.linter.analyzers...)
	}
	if err := registerFactTypes(all); err != nil {
		return nil, err
	}
	return silentProducers(pls, newFactCoverage(), nil, cfg, unit.pkgs)
}

// unitStub is what a facts-only run needs of the unit.
type unitStub struct {
	modulePath string
	pkgs       []*packages.Package
}
