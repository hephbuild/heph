package main

import (
	"slices"

	"golang.org/x/tools/go/analysis"
	"golang.org/x/tools/go/analysis/suite/vet"

	// The vet passes outside `go vet`'s suite that golangci's govet knows:
	// `inline` (on by default there) and the opt-in rest, via
	// `linters.settings.govet.enable` / `enable-all`. The suite itself comes
	// from `vet.Suite`, see govetAll.
	"golang.org/x/tools/go/analysis/passes/atomicalign"
	"golang.org/x/tools/go/analysis/passes/deepequalerrors"
	"golang.org/x/tools/go/analysis/passes/fieldalignment"
	"golang.org/x/tools/go/analysis/passes/findcall"
	"golang.org/x/tools/go/analysis/passes/httpmux"
	"golang.org/x/tools/go/analysis/passes/inline"
	"golang.org/x/tools/go/analysis/passes/nilness"
	"golang.org/x/tools/go/analysis/passes/reflectvaluecompare"
	"golang.org/x/tools/go/analysis/passes/shadow"
	"golang.org/x/tools/go/analysis/passes/sortslice"
	"golang.org/x/tools/go/analysis/passes/unusedwrite"

	"honnef.co/go/tools/analysis/lint"
	"honnef.co/go/tools/quickfix"
	"honnef.co/go/tools/simple"
	"honnef.co/go/tools/staticcheck"
	"honnef.co/go/tools/stylecheck"
)

// registry maps a golangci-lint linter NAME to the set of upstream
// *analysis.Analyzer it corresponds to. golangci-lint is a curator over these
// same upstream analyzers; we replicate the mapping for the supported subset so
// a `.golangci.yml` that enables/disables linters by name selects the right
// analyzers here.
//
// To add a linter: import the upstream package that EXPORTS its analyzers and
// add an entry. Linters whose checks are not go/analysis analyzers (formatters
// like gofmt/gofumpt/goimports) or that need whole-program analysis (`unused`)
// cannot run in the per-package unitchecker model and are intentionally absent —
// see the package doc in main.go.
func registry(cfg golangciConfig) (map[string][]*analysis.Analyzer, error) {
	s := cfg.Linters.Settings
	govet, err := resolveGovet(s.Govet)
	if err != nil {
		return nil, err
	}
	return map[string][]*analysis.Analyzer{
		"govet": govet,
		// golangci v2's `staticcheck` is every honnef check — SA, ST, S and QF —
		// selected by the one `settings.staticcheck.checks` list.
		"staticcheck": filterChecks(honnefAnalyzers(slices.Concat(
			staticcheck.Analyzers, stylecheck.Analyzers, simple.Analyzers, quickfix.Analyzers,
		)), s.Staticcheck.Checks),
		// v1 names, kept so a config that still enables them keeps working.
		// golangci v2 no longer has these linters; see v1Aliases.
		"gosimple":   filterChecks(honnefAnalyzers(simple.Analyzers), s.Gosimple.Checks),
		"stylecheck": filterChecks(honnefAnalyzers(stylecheck.Analyzers), s.Stylecheck.Checks),
	}, nil
}

// v1Aliases are registry names golangci v2 dropped when it folded them into
// `staticcheck`. They stay selectable by name, but `default: all` leaves them
// out: their checks already run under `staticcheck`, and adding them back with
// their own `checks` would re-enable what `settings.staticcheck.checks` turned
// off.
var v1Aliases = map[string]bool{"gosimple": true, "stylecheck": true}

// govetEntry is a vet analyzer plus whether it belongs to the default `govet`
// group. Off-by-default entries are opt-in via `settings.govet`.
type govetEntry struct {
	a         *analysis.Analyzer
	defaultOn bool
}

// govetAll is every vet analyzer this binary can run, in deterministic order:
// `go vet`'s own suite first (default on), then the extras it deliberately
// leaves out (default off, opt-in via settings).
//
// The default-on set *is* x/tools' `suite/vet.Suite` — the same slice `cmd/vet`
// runs (`unitchecker.Main(vet.Suite...)`), not a transcription of it. It used to
// be spelled out here, and by the time Go 1.27 landed it had drifted six
// analyzers behind what `go vet` actually runs: framepointer, hostport,
// scannererr, sqlrowserr, stdversion and waitgroup. Deriving it makes "matches
// `go vet`" true by construction, so the next Go release's new checks arrive
// wired rather than waiting for someone to notice the gap.
//
// Selection and settings are keyed by analyzer *name* (see resolveGovet), so a
// suite that grows upstream needs no change here — a `.golangci.yml` naming a
// new analyzer just starts working.
//
// golangci's govet adds one analyzer to its default set that `go vet` does not
// run, `inline` (calls to `//go:fix inline` functions), and knows more opt-in
// ones than `go vet`'s extras; both are listed here so a config written for
// golangci selects the same analyzers. (golangci's default lacks scannererr and
// sqlrowserr, which its x/tools predates; heph-govet keeps them, as `go vet`
// does.)
func govetAll() []govetEntry {
	// On by default in golangci's govet, though not in `go vet`.
	extraOn := []*analysis.Analyzer{inline.Analyzer}
	// Off by default, as in `go vet` and golangci: noisy or expensive enough
	// that an always-on set is the wrong default. The upstream suite omits
	// fieldalignment by name for exactly that reason. golangci's `enable-all`
	// turns every one of them on, findcall included.
	off := []*analysis.Analyzer{
		shadow.Analyzer, fieldalignment.Analyzer, nilness.Analyzer,
		sortslice.Analyzer, unusedwrite.Analyzer, atomicalign.Analyzer,
		deepequalerrors.Analyzer, findcall.Analyzer, httpmux.Analyzer,
		reflectvaluecompare.Analyzer,
	}
	out := make([]govetEntry, 0, len(vet.Suite)+len(extraOn)+len(off))
	seen := make(map[string]bool, cap(out))
	add := func(as []*analysis.Analyzer, defaultOn bool) {
		for _, a := range as {
			// Upstream can promote an extra into the suite — hostport and
			// waitgroup arrived in `go vet` exactly that way. Listing it twice
			// would run it twice, or, were it the off entry that won, switch a
			// `go vet` default off on an x/tools bump. The first entry wins.
			if seen[a.Name] {
				continue
			}
			seen[a.Name] = true
			out = append(out, govetEntry{a, defaultOn})
		}
	}
	add(vet.Suite, true)
	add(extraOn, true)
	add(off, false)
	return out
}

// honnefAnalyzers unwraps honnef.co/go/tools' lint.Analyzer wrappers into bare
// *analysis.Analyzer.
func honnefAnalyzers(in []*lint.Analyzer) []*analysis.Analyzer {
	out := make([]*analysis.Analyzer, 0, len(in))
	for _, a := range in {
		out = append(out, a.Analyzer)
	}
	return out
}

// defaultStandard is golangci-lint's `default: standard` linter group, less the
// members heph-govet does not run: upstream's group is errcheck, govet,
// ineffassign, staticcheck and unused.
var defaultStandard = []string{"govet", "staticcheck"}

// defaultAll is every linter known to this binary, less the v1 aliases.
func defaultAll(r map[string][]*analysis.Analyzer) []string {
	names := make([]string, 0, len(r))
	for name := range r {
		if !v1Aliases[name] {
			names = append(names, name)
		}
	}
	return names
}
