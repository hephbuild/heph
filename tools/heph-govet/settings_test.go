package main

import (
	"go/ast"
	"go/parser"
	"go/token"
	"os"
	"path/filepath"
	"slices"
	"strings"
	"testing"

	"golang.org/x/tools/go/analysis"
	"golang.org/x/tools/go/analysis/passes/printf"
	"golang.org/x/tools/go/analysis/suite/vet"
	"honnef.co/go/tools/config"
)

func names(as []*analysis.Analyzer) map[string]bool {
	m := make(map[string]bool, len(as))
	for _, a := range as {
		m[a.Name] = true
	}
	return m
}

func mustGovet(t *testing.T, s govetSettings) []*analysis.Analyzer {
	t.Helper()
	as, err := resolveGovet(s)
	if err != nil {
		t.Fatal(err)
	}
	return as
}

func mustRegistry(t *testing.T, cfg golangciConfig) map[string][]*analysis.Analyzer {
	t.Helper()
	r, err := registry(cfg)
	if err != nil {
		t.Fatal(err)
	}
	return r
}

// The contract behind govetAll: everything `go vet` runs is on by default here,
// plus `inline`, which golangci's govet also runs by default. This is what
// drifted — the default set was a hand-written transcription and had fallen six
// analyzers behind (framepointer, hostport, scannererr, sqlrowserr, stdversion,
// waitgroup) by the time Go 1.27 landed. Comparing against the upstream suite
// catches a reversion to a hand-maintained list, and makes an x/tools bump that
// adds an analyzer arrive already wired.
func TestGovetDefaultsAreTheGoVetSuitePlusInline(t *testing.T) {
	got := names(mustGovet(t, govetSettings{}))
	for _, a := range vet.Suite {
		if !got[a.Name] {
			t.Errorf("%s is in `go vet`'s suite but off by default here", a.Name)
		}
	}
	if !got["inline"] {
		t.Error("inline is on by default in golangci's govet")
	}
	if len(got) != len(vet.Suite)+1 {
		t.Errorf("default set has %d analyzers, want `go vet`'s %d plus inline: %v", len(got), len(vet.Suite), got)
	}
}

// Every analyzer golangci's govet can enable, so a config written for golangci
// that names one selects it here instead of failing.
func TestGovetKnowsGolangciOptInAnalyzers(t *testing.T) {
	want := []string{
		"atomicalign", "deepequalerrors", "fieldalignment", "findcall", "httpmux",
		"nilness", "reflectvaluecompare", "shadow", "sortslice", "unusedwrite",
	}
	off := names(mustGovet(t, govetSettings{}))
	got := names(mustGovet(t, govetSettings{Enable: want}))
	for _, n := range want {
		if off[n] {
			t.Errorf("%s is opt-in in golangci, but on by default here", n)
		}
		if !got[n] {
			t.Errorf("%s cannot be enabled", n)
		}
	}
}

// A name no analyzer has is a typo or a stale config; running without it
// silently would lint less than the config asked for.
// The error names the YAML key, the bad names, every valid name, and why it
// differs from golangci.
func TestResolveGovetUnknownNameFails(t *testing.T) {
	for _, c := range []struct {
		s    govetSettings
		want string
	}{
		{govetSettings{Enable: []string{"shadw", "assgn"}}, "linters.settings.govet.enable: unknown analyzers assgn, shadw " +
			"(golangci-lint ignores an unknown name, heph-govet refuses it); the analyzers are: "},
		{govetSettings{Enable: []string{"shadow"}, Disable: []string{"printff"}}, "linters.settings.govet.disable: unknown analyzers printff "},
	} {
		_, err := resolveGovet(c.s)
		if err == nil || !strings.HasPrefix(err.Error(), c.want) {
			t.Errorf("%+v: want %q…, got %v", c.s, c.want, err)
			continue
		}
		_, list, _ := strings.Cut(err.Error(), "the analyzers are: ")
		listed := map[string]bool{}
		for _, n := range strings.Split(list, ", ") {
			listed[n] = true
		}
		for _, e := range govetAll() {
			if !listed[e.a.Name] {
				t.Errorf("valid analyzer %s missing from %q", e.a.Name, list)
			}
		}
	}
}

// golangci's precedence: under enable-all only `disable` removes; otherwise
// enable beats disable. And the combinations it refuses are refused here.
func TestResolveGovetGolangciPrecedence(t *testing.T) {
	got := names(mustGovet(t, govetSettings{EnableAll: true, Disable: []string{"shadow"}}))
	if got["shadow"] || !got["nilness"] {
		t.Fatalf("enable-all minus shadow: %v", got)
	}
	got = names(mustGovet(t, govetSettings{Enable: []string{"printf"}, Disable: []string{"printf"}}))
	if !got["printf"] {
		t.Fatal("enable wins over disable")
	}
	for _, c := range []struct {
		s    govetSettings
		want string
	}{
		{govetSettings{EnableAll: true, DisableAll: true},
			"linters.settings.govet.enable-all and linters.settings.govet.disable-all can't be combined"},
		{govetSettings{EnableAll: true, Enable: []string{"shadow"}},
			"linters.settings.govet.enable-all and linters.settings.govet.enable can't be combined"},
		{govetSettings{DisableAll: true, Disable: []string{"printf"}},
			"linters.settings.govet.disable-all and linters.settings.govet.disable can't be combined"},
	} {
		if _, err := resolveGovet(c.s); err == nil || err.Error() != c.want {
			t.Errorf("%+v: want %q, got %v", c.s, c.want, err)
		}
	}
}

// govetAll must not list a name twice: the analyzer would run twice, or — were
// the off-by-default entry the one kept — a `go vet` default would turn off,
// and nothing else in the suite would notice.
func TestGovetAllHasNoDuplicateNames(t *testing.T) {
	seen := map[string]bool{}
	for _, e := range govetAll() {
		if seen[e.a.Name] {
			t.Errorf("%s listed twice", e.a.Name)
		}
		seen[e.a.Name] = true
	}
}

func TestResolveGovetDefaultExcludesOffByDefault(t *testing.T) {
	got := names(mustGovet(t, govetSettings{}))
	if !got["printf"] {
		t.Fatal("printf should be on by default")
	}
	if got["shadow"] || got["fieldalignment"] {
		t.Fatalf("off-by-default analyzers must be excluded by default: %v", got)
	}
}

func TestResolveGovetEnableAddsOffByDefault(t *testing.T) {
	got := names(mustGovet(t, govetSettings{Enable: []string{"shadow"}}))
	if !got["shadow"] {
		t.Fatal("shadow should be enabled")
	}
	if !got["printf"] {
		t.Fatal("defaults stay on when enabling an extra")
	}
}

func TestResolveGovetDisable(t *testing.T) {
	got := names(mustGovet(t, govetSettings{Disable: []string{"printf"}}))
	if got["printf"] {
		t.Fatal("printf should be disabled")
	}
	if !got["assign"] {
		t.Fatal("other defaults stay on")
	}
}

func TestResolveGovetDisableAllThenEnable(t *testing.T) {
	got := names(mustGovet(t, govetSettings{DisableAll: true, Enable: []string{"printf"}}))
	if len(got) != 1 || !got["printf"] {
		t.Fatalf("disable-all + enable printf should yield only printf: %v", got)
	}
}

func TestResolveGovetEnableAll(t *testing.T) {
	got := names(mustGovet(t, govetSettings{EnableAll: true}))
	if !got["shadow"] || !got["fieldalignment"] || !got["printf"] {
		t.Fatalf("enable-all should include off-by-default analyzers: %v", got)
	}
}

func TestFilterChecksEmptyAppliesGolangciDefault(t *testing.T) {
	// Empty `checks` applies golangci's default set: all SA/S checks stay, but
	// the noisy ST100x comment/naming checks (e.g. ST1000) are off — matching
	// golangci-lint, not honnef's stricter "all".
	in := []*analysis.Analyzer{{Name: "SA1000"}, {Name: "SA4006"}, {Name: "ST1000"}, {Name: "ST1003"}}
	got := names(filterChecks(in, nil))
	if !got["SA1000"] || !got["SA4006"] {
		t.Fatalf("SA checks must stay enabled by default: %v", got)
	}
	if got["ST1000"] || got["ST1003"] {
		t.Fatalf("ST1000/ST1003 must be off by default (golangci default): %v", got)
	}
}

// golangci keeps `checks` as written when it is set, and takes its default only
// when it is not: an explicit empty list selects no check, an unset (nil) one
// the default.
func TestFilterChecksExplicitEmptySelectsNothing(t *testing.T) {
	in := []*analysis.Analyzer{{Name: "SA1000"}, {Name: "ST1000"}}
	if got := filterChecks(in, []string{}); len(got) != 0 {
		t.Errorf("an explicit empty `checks` selects nothing, got %v", names(got))
	}
	if got := names(filterChecks(in, nil)); !got["SA1000"] || got["ST1000"] {
		t.Errorf("an unset `checks` is golangci's default, got %v", got)
	}
}

func TestFilterChecksAllMinusOne(t *testing.T) {
	in := []*analysis.Analyzer{{Name: "SA1000"}, {Name: "SA4006"}, {Name: "ST1003"}}
	got := names(filterChecks(in, []string{"all", "-SA1000"}))
	if got["SA1000"] {
		t.Fatal("SA1000 should be excluded")
	}
	if !got["SA4006"] || !got["ST1003"] {
		t.Fatalf("others should remain: %v", got)
	}
}

func TestFilterChecksGlob(t *testing.T) {
	in := []*analysis.Analyzer{{Name: "SA1000"}, {Name: "SA1019"}, {Name: "SA4006"}}
	got := names(filterChecks(in, []string{"none", "SA1*"}))
	if !got["SA1000"] || !got["SA1019"] {
		t.Fatalf("SA1* should match SA10xx: %v", got)
	}
	if got["SA4006"] {
		t.Fatal("SA4006 should stay off")
	}
}

// honnef's glob: a trailing `*` after letters only is a category, so `S*` is the
// S checks and not SA or ST — `-S*` must not switch every staticcheck check off.
func TestFilterChecksCategoryGlobIsNotAPrefix(t *testing.T) {
	in := []*analysis.Analyzer{{Name: "S1000"}, {Name: "SA1000"}, {Name: "ST1005"}, {Name: "QF1001"}}
	got := names(filterChecks(in, []string{"all", "-S*"}))
	if got["S1000"] {
		t.Fatalf("-S* disables the S category: %v", got)
	}
	if !got["SA1000"] || !got["ST1005"] || !got["QF1001"] {
		t.Fatalf("-S* leaves SA, ST and QF alone: %v", got)
	}
	got = names(filterChecks(in, []string{"-all", "QF*"}))
	if len(got) != 1 || !got["QF1001"] {
		t.Fatalf("-all then QF* is the QF category only: %v", got)
	}
}

// honnef's patterns apply in order, a later one overriding an earlier; a glob
// with a digit is a name prefix; a bare `-` is a literal name, not "disable
// nothing", and selects nothing.
func TestFilterChecksPatternEdges(t *testing.T) {
	in := []*analysis.Analyzer{{Name: "S1000"}, {Name: "S1001"}, {Name: "SA1000"}, {Name: "SA1019"}, {Name: "ST1003"}}
	cases := map[string]struct {
		checks []string
		want   []string
	}{
		"later overrides earlier":   {[]string{"-SA1*", "SA1000"}, []string{"SA1000"}},
		"earlier is overridden":     {[]string{"SA1000", "-SA1*"}, nil},
		"digit glob is a prefix":    {[]string{"S1*"}, []string{"S1000", "S1001"}},
		"bare dash is a literal":    {[]string{"-"}, nil},
		"bare dash disables naught": {[]string{"all", "-"}, []string{"S1000", "S1001", "SA1000", "SA1019", "ST1003"}},
	}
	for name, c := range cases {
		got := names(filterChecks(in, c.checks))
		want := map[string]bool{}
		for _, n := range c.want {
			want[n] = true
		}
		if len(got) != len(want) {
			t.Errorf("%s: %v selects %v, want %v", name, c.checks, got, c.want)
			continue
		}
		for n := range want {
			if !got[n] {
				t.Errorf("%s: %v selects %v, want %v", name, c.checks, got, c.want)
				break
			}
		}
	}
}

// golangci v2's `staticcheck` is SA + ST + S + QF, all selected by
// `settings.staticcheck.checks`. Enabling `staticcheck` alone used to run only
// the SA checks, and a v2 config has no other name to enable the rest with.
func TestStaticcheckIsEveryHonnefFamily(t *testing.T) {
	var cfg golangciConfig
	got := names(mustRegistry(t, cfg)["staticcheck"])
	for _, want := range []string{"SA1000", "S1000", "ST1005", "QF1001"} {
		if !got[want] {
			t.Errorf("%s missing from staticcheck: v2 runs every honnef family under it", want)
		}
	}
	// golangci's default checks still hold across the merged set.
	if got["ST1000"] || got["ST1003"] {
		t.Errorf("ST1000/ST1003 are off by golangci default: %v", got)
	}

	cfg.Linters.Settings.Staticcheck.Checks = []string{"ST1003"}
	got = names(mustRegistry(t, cfg)["staticcheck"])
	if len(got) != 1 || !got["ST1003"] {
		t.Fatalf("staticcheck.checks selects across every family: %v", got)
	}
}

// golangci's `standard` group is errcheck, govet, ineffassign, staticcheck and
// unused; of those heph-govet runs govet and staticcheck, so both are on.
func TestDefaultStandardRunsStaticcheck(t *testing.T) {
	var cfg golangciConfig
	_, linterOf, _, err := selectAnalyzers(cfg, mustRegistry(t, cfg))
	if err != nil {
		t.Fatal(err)
	}
	seen := map[string]bool{}
	for _, l := range linterOf {
		seen[l] = true
	}
	if !seen["govet"] || !seen["staticcheck"] || len(seen) != 2 {
		t.Fatalf("standard = govet + staticcheck, got %v", seen)
	}
}

// `default: all` is govet + staticcheck, and `settings.staticcheck.checks`
// is the only selection of honnef checks: nothing re-enables one it disabled.
func TestDefaultAllHonoursStaticcheckChecks(t *testing.T) {
	var cfg golangciConfig
	cfg.Linters.Default = "all"
	cfg.Linters.Settings.Staticcheck.Checks = []string{"all", "-ST1005"}
	got, _, _, err := selectAnalyzers(cfg, mustRegistry(t, cfg))
	if err != nil {
		t.Fatal(err)
	}
	if names(got)["ST1005"] {
		t.Fatal("ST1005 disabled in staticcheck.checks came back")
	}
}

// golangci v2 has no `gosimple` or `stylecheck` linter: a v2 config naming one
// is unknown there, so the registry does not know them either.
func TestRegistryHasNoV1Linters(t *testing.T) {
	r := mustRegistry(t, golangciConfig{})
	for _, n := range []string{"gosimple", "stylecheck"} {
		if _, ok := r[n]; ok {
			t.Errorf("%s is a v1 linter name", n)
		}
	}
}

func TestSelectAnalyzersLinterOfUsesStaticcheckForHonnef(t *testing.T) {
	var cfg golangciConfig
	cfg.Linters.Default = "all"
	r := mustRegistry(t, cfg)
	_, linterOf, _, err := selectAnalyzers(cfg, r)
	if err != nil {
		t.Fatal(err)
	}
	for a, name := range linterOf {
		// honnef check codes are uppercase (SA/S/ST/QF); vet passes are
		// lowercase words.
		if strings.ToUpper(a.Name[:1]) == a.Name[:1] && name != "staticcheck" {
			t.Errorf("honnef %s mapped to %q, want staticcheck", a.Name, name)
		}
	}
}

func TestCoerceFlag(t *testing.T) {
	if got := coerceFlag([]any{"A", "B"}); got != "A,B" {
		t.Fatalf("list join: got %q", got)
	}
	if got := coerceFlag(true); got != "true" {
		t.Fatalf("bool: got %q", got)
	}
	if got := coerceFlag("x"); got != "x" {
		t.Fatalf("string: got %q", got)
	}
}

func TestApplyGovetFlagsSetsPrintfFuncs(t *testing.T) {
	// Fresh analyzer set so the flag mutation doesn't leak across tests via the
	// shared package-level printf.Analyzer... it IS shared, so read it back.
	sel := mustGovet(t, govetSettings{})
	s := govetSettings{Settings: map[string]map[string]any{
		"printf": {"funcs": []any{"example.com/x.Logf"}},
	}}
	if err := applyGovetFlags(sel, s); err != nil {
		t.Fatalf("apply: %v", err)
	}
	if got := printf.Analyzer.Flags.Lookup("funcs").Value.String(); !strings.Contains(got, "example.com/x.Logf") {
		t.Fatalf("printf.funcs not applied: %q", got)
	}
}

func TestApplyGovetFlagsUnknownAnalyzerFails(t *testing.T) {
	err := applyGovetFlags(mustGovet(t, govetSettings{}), govetSettings{
		Settings: map[string]map[string]any{"nope": {"x": "y"}},
	})
	if err == nil {
		t.Fatal("unknown analyzer must fail")
	}
}

func TestApplyGovetFlagsUnknownFlagFails(t *testing.T) {
	err := applyGovetFlags(mustGovet(t, govetSettings{}), govetSettings{
		Settings: map[string]map[string]any{"printf": {"nosuchflag": "y"}},
	})
	if err == nil {
		t.Fatal("unknown flag must fail")
	}
}

func TestApplyHonnefConfigOverridesInitialisms(t *testing.T) {
	orig := config.Analyzer.Run
	t.Cleanup(func() { config.Analyzer.Run = orig })

	applyHonnefConfig(linterSettings{
		Staticcheck: honnefSettings{Initialisms: []string{"XML", "GRPC"}},
	})
	res, err := config.Analyzer.Run(nil)
	if err != nil {
		t.Fatalf("run: %v", err)
	}
	cfg := res.(*config.Config)
	has := map[string]bool{}
	for _, i := range cfg.Initialisms {
		has[i] = true
	}
	if !has["XML"] || !has["GRPC"] {
		t.Fatalf("custom initialisms missing: %v", cfg.Initialisms)
	}
	// Whitelists left unset fall back to honnef defaults (not emptied).
	if len(cfg.HTTPStatusCodeWhitelist) == 0 {
		t.Fatal("unset fields must keep honnef defaults")
	}
}

// honnef's own config.Analyzer.Run reads every `staticcheck.conf` from the
// package's directory up — files outside the sandbox's inputs, never hashed.
// golangci always replaces it, and so must heph-govet, settings or none: with
// no settings, a broken staticcheck.conf in a parent directory must not be
// read, and the checks see honnef's defaults.
func TestApplyHonnefConfigNeverReadsStaticcheckConf(t *testing.T) {
	orig := config.Analyzer.Run
	t.Cleanup(func() { config.Analyzer.Run = orig })

	root := t.TempDir()
	if err := os.WriteFile(filepath.Join(root, config.ConfigName), []byte("checks = [ not toml"), 0o644); err != nil {
		t.Fatal(err)
	}
	file := filepath.Join(root, "pkg", "a.go")
	if err := os.MkdirAll(filepath.Dir(file), 0o755); err != nil {
		t.Fatal(err)
	}
	if err := os.WriteFile(file, []byte("package p\n"), 0o644); err != nil {
		t.Fatal(err)
	}
	fset := token.NewFileSet()
	f, err := parser.ParseFile(fset, file, nil, 0)
	if err != nil {
		t.Fatal(err)
	}
	pass := &analysis.Pass{Fset: fset, Files: []*ast.File{f}}

	// The fixture is what it claims: honnef's own Run reads the broken file.
	if _, err := orig(pass); err == nil {
		t.Fatal("honnef's Run should fail on the broken staticcheck.conf above the package")
	}

	applyHonnefConfig(linterSettings{})
	res, err := config.Analyzer.Run(pass)
	if err != nil {
		t.Fatalf("staticcheck.conf was read: %v", err)
	}
	got := res.(*config.Config)
	if !slices.Equal(got.Initialisms, config.DefaultConfig.Initialisms) ||
		!slices.Equal(got.DotImportWhitelist, config.DefaultConfig.DotImportWhitelist) ||
		!slices.Equal(got.HTTPStatusCodeWhitelist, config.DefaultConfig.HTTPStatusCodeWhitelist) {
		t.Errorf("unset settings take honnef's defaults, got %+v", got)
	}
	if !slices.Equal(got.Checks, golangciDefaultChecks) {
		t.Errorf("unset checks are golangci's default, got %v", got.Checks)
	}
}

// golangci's createConfig: a list the settings set is used as written, less
// adjacent duplicates; an unset one is honnef's default.
func TestHonnefConfigIsGolangcisCreateConfig(t *testing.T) {
	got := honnefConfig(honnefSettings{
		Checks:             []string{"SA1000", "SA1000", "ST1003"},
		DotImportWhitelist: []string{},
	})
	if !slices.Equal(got.Checks, []string{"SA1000", "ST1003"}) {
		t.Errorf("checks: %v", got.Checks)
	}
	if got.DotImportWhitelist == nil || len(got.DotImportWhitelist) != 0 {
		t.Errorf("an explicitly empty list stays empty: %v", got.DotImportWhitelist)
	}
	if !slices.Equal(got.Initialisms, config.DefaultConfig.Initialisms) {
		t.Errorf("unset initialisms take the default: %v", got.Initialisms)
	}
}

// `checks: []` in the YAML is an explicit empty list, an absent `checks` is
// nil: the decoder keeps them apart, and check selection (filterChecks) and
// the honnef config (honnefConfig) read them alike — nothing selected and an
// empty Checks, against golangci's default for both.
func TestStaticcheckChecksEmptyVsUnset(t *testing.T) {
	in := []*analysis.Analyzer{{Name: "SA1000"}, {Name: "ST1000"}}
	load := func(staticcheck string) []string {
		t.Helper()
		p := filepath.Join(t.TempDir(), ".golangci.yml")
		yml := "version: \"2\"\nlinters:\n  settings:\n    staticcheck:\n" + staticcheck
		if err := os.WriteFile(p, []byte(yml), 0o644); err != nil {
			t.Fatal(err)
		}
		cfg, err := loadConfig(p)
		if err != nil {
			t.Fatal(err)
		}
		return cfg.Linters.Settings.Staticcheck.Checks
	}

	empty := load("      checks: []\n")
	if empty == nil {
		t.Fatal("`checks: []` decodes to an empty, non-nil list")
	}
	if got := filterChecks(in, empty); len(got) != 0 {
		t.Errorf("`checks: []` selects nothing, got %v", names(got))
	}
	if got := honnefConfig(honnefSettings{Checks: empty}).Checks; got == nil || len(got) != 0 {
		t.Errorf("`checks: []` stays empty in the honnef config, got %v", got)
	}

	unset := load("      initialisms: [ID]\n")
	if unset != nil {
		t.Fatalf("an absent `checks` decodes to nil, got %v", unset)
	}
	if got := names(filterChecks(in, unset)); !got["SA1000"] || got["ST1000"] {
		t.Errorf("an absent `checks` is golangci's default, got %v", got)
	}
	if got := honnefConfig(honnefSettings{Checks: unset}).Checks; !slices.Equal(got, golangciDefaultChecks) {
		t.Errorf("an absent `checks` is golangci's default in the honnef config, got %v", got)
	}
}
