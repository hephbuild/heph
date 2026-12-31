package main

// The contract of the reflection bridge: every linter golangci-lint builds is
// reachable, a field that moved is an error, and the golangci-lint code that
// heph-govet mirrors is pinned.

import (
	"crypto/sha256"
	"encoding/hex"
	"maps"
	"os"
	"os/exec"
	"path/filepath"
	"reflect"
	"slices"
	"strings"
	"testing"

	"golang.org/x/tools/go/analysis"
	"golang.org/x/tools/go/analysis/unitchecker"
	"golang.org/x/tools/go/packages"

	"github.com/golangci/golangci-lint/v2/pkg/config"
	"github.com/golangci/golangci-lint/v2/pkg/fsutils"
	"github.com/golangci/golangci-lint/v2/pkg/goanalysis"
	"github.com/golangci/golangci-lint/v2/pkg/goutil"
	"github.com/golangci/golangci-lint/v2/pkg/lint"
	"github.com/golangci/golangci-lint/v2/pkg/lint/linter"
	"github.com/golangci/golangci-lint/v2/pkg/lint/lintersdb"
)

// builtLinters is every linter golangci-lint's builder constructs under its
// default config, reached through the bridge. Deprecated (Noop) linters are
// returned by name only.
func builtLinters(t *testing.T) (live []*lintLinter, noop []string) {
	t.Helper()
	lcs, err := lintersdb.NewLinterBuilder().Build(defaultLintConfig(t))
	if err != nil {
		t.Fatalf("build linters: %v", err)
	}
	for _, lc := range lcs {
		switch l := lc.Linter.(type) {
		case *goanalysis.Linter:
			ll, err := extractLinter(l)
			if err != nil {
				t.Fatalf("linter %s: %v", lc.Name(), err)
			}
			live = append(live, ll)
		case linter.Noop:
			noop = append(noop, lc.Name())
		default:
			t.Errorf("linter %s is a %T: heph-govet cannot run it", lc.Name(), lc.Linter)
		}
	}
	return live, noop
}

// defaultLintConfig is golangci-lint's default config, loaded as heph-govet
// loads it with no config file.
func defaultLintConfig(t *testing.T) *config.Config {
	t.Helper()
	lc, err := loadLintConfig("", unitGoVersion, newRecLog("test"))
	if err != nil {
		t.Fatal(err)
	}
	return lc.cfg
}

// Every linter extracts with at least one analyzer. The union of the analyzers
// validates, and the names of root analyzers are unique. Every context setter
// runs with the production linter.Context.
func TestEveryLinterIsReachable(t *testing.T) {
	live, noop := builtLinters(t)
	if len(live) < 100 {
		t.Fatalf("only %d linters reached through the bridge; golangci-lint v2.14.0 builds over 100", len(live))
	}
	t.Logf("%d linters reached, %d deprecated (Noop): %v", len(live), len(noop), noop)

	var union []*analysis.Analyzer
	for _, l := range live {
		if len(l.analyzers) == 0 {
			t.Errorf("linter %s has no analyzers", l.name)
		}
		union = append(union, l.analyzers...)
	}
	if err := analysis.Validate(union); err != nil {
		t.Errorf("analysis.Validate over every linter's analyzers: %v", err)
	}
	// A root analyzer's name is its findings' `analyzer: msg` prefix and its
	// settings key: two linters' roots under one name would be confused.
	roots := map[string]*analysis.Analyzer{}
	for _, a := range union {
		if prev, ok := roots[a.Name]; ok && prev != a {
			t.Errorf("two different root analyzers are named %q", a.Name)
		}
		roots[a.Name] = a
	}
	// A dependency's name reaches nothing (unitchecker registers flags for
	// the analyzers given to Main only, and facts are keyed by type), so a
	// duplicate there is listed, not failed. typeindex is one: x/tools'
	// internal copy and a linter's own.
	deps := map[string]*analysis.Analyzer{}
	dupDeps := map[string]bool{}
	var walk func(*analysis.Analyzer)
	walk = func(a *analysis.Analyzer) {
		if prev, ok := deps[a.Name]; ok {
			if prev != a {
				dupDeps[a.Name] = true
			}
			return
		}
		deps[a.Name] = a
		for _, r := range a.Requires {
			walk(r)
		}
	}
	for _, a := range union {
		walk(a)
	}
	for name := range dupDeps {
		if roots[name] != nil {
			t.Errorf("root analyzer %q shares its name with another analyzer's dependency", name)
		}
	}
	t.Logf("dependency analyzers sharing a name: %v", slices.Sorted(maps.Keys(dupDeps)))

	dir := t.TempDir()
	file := writeGo(t, filepath.Join(dir, "p.go"), "package p\n")
	stub := []*packages.Package{{ID: "example.com/p", PkgPath: "example.com/p", GoFiles: []string{file}, CompiledGoFiles: []string{file}}}
	cfg := defaultLintConfig(t)
	t.Chdir(dir) // gomodguard's setter reads ./go.mod
	writeGo(t, filepath.Join(dir, "go.mod"), "module example.com/p\n\ngo 1.24\n")
	for _, l := range live {
		if l.setter == nil {
			continue
		}
		log := newRecLog(l.name)
		func() {
			defer func() {
				if r := recover(); r != nil {
					t.Errorf("linter %s: context setter panicked: %v", l.name, r)
				}
			}()
			l.setter(&linter.Context{Packages: stub, OriginalPackages: stub, Cfg: cfg, Log: log})
		}()
		if err := log.check(true); err != nil {
			t.Errorf("context setter under the default config: %v", err)
		}
	}
}

// Each silent-fallback linter still has the context setter that holds its
// fallback. Without the setter, its warnings need not be fatal.
func TestSilentFallbackLintersStillFallBack(t *testing.T) {
	live, _ := builtLinters(t)
	byName := map[string]*lintLinter{}
	for _, l := range live {
		byName[l.name] = l
	}
	for name := range silentFallbackLinters {
		l, ok := byName[name]
		switch {
		case !ok:
			t.Errorf("silent-fallback linter %s is not built by golangci-lint", name)
		case l.setter == nil:
			t.Errorf("silent-fallback linter %s has no context setter: its fallback moved", name)
		}
	}
}

// gomodguard with no go.mod only warns, and would then check nothing. So setup
// must fail.
func TestSilentFallbackWarningIsFatal(t *testing.T) {
	t.Chdir(t.TempDir()) // no go.mod
	lc, err := loadLintConfig("", unitGoVersion, newRecLog("test"))
	if err != nil {
		t.Fatal(err)
	}
	lc.cfg.Linters.Default = config.GroupNone
	lc.cfg.Linters.Enable = []string{"gomodguard"}
	// The options name a staged Go toolchain and go.mod, so the check for a
	// missing one passes, and setup is what fails.
	opts := hephOptions{variant: "plain", goroot: t.TempDir(), gomod: "go.mod"}
	_, err = newPlan(lc, &unitchecker.Config{ImportPath: "example.com/p", GoVersion: unitGoVersion}, opts)
	if err == nil || !strings.Contains(err.Error(), "gomodguard") {
		t.Fatalf("gomodguard with no go.mod must fail setup naming it, got %v", err)
	}
}

// A field that is missing, or of another type, is an error naming it.
func TestReflectionFailsLoudly(t *testing.T) {
	type renamed struct {
		analyzerz []*analysis.Analyzer
	}
	type retyped struct {
		analyzers []analysis.Analyzer
	}
	_, err := fieldOf[[]*analysis.Analyzer]("stand-in", reflect.ValueOf(&renamed{}).Elem(), "analyzers")
	if err == nil || !strings.Contains(err.Error(), `"analyzers"`) || !strings.Contains(err.Error(), "heph bug") {
		t.Errorf("renamed field: got %v", err)
	}
	_, err = fieldOf[[]*analysis.Analyzer]("stand-in", reflect.ValueOf(&retyped{}).Elem(), "analyzers")
	if err == nil || !strings.Contains(err.Error(), "stand-in.analyzers is []analysis.Analyzer") {
		t.Errorf("retyped field: got %v", err)
	}
	if err := setFieldOf("stand-in", reflect.ValueOf(&retyped{}).Elem(), "analyzers", []*analysis.Analyzer{}); err == nil {
		t.Error("setFieldOf on a retyped field must fail")
	}
	_ = renamed{}.analyzerz
}

// The private fields heph-govet reads or writes, pinned with their types.
func TestReflectedFieldsArePinned(t *testing.T) {
	for _, c := range []struct {
		typ  reflect.Type
		want []string
	}{
		{reflect.TypeFor[goanalysis.Linter](), []string{
			"name string",
			"desc string",
			"analyzers []*analysis.Analyzer",
			"cfg map[string]map[string]interface {}",
			"issuesReporter func(*linter.Context) []*goanalysis.Issue",
			"contextSetter func(*linter.Context)",
			"loadMode goanalysis.LoadMode",
			"needUseOriginalPackages bool",
		}},
		{reflect.TypeFor[goanalysis.MetaLinter](), []string{
			"linters []*goanalysis.Linter",
			"analyzerToLinterName map[*analysis.Analyzer]string",
		}},
	} {
		var got []string
		for i := range c.typ.NumField() {
			f := c.typ.Field(i)
			got = append(got, f.Name+" "+f.Type.String())
		}
		if !slices.Equal(got, c.want) {
			t.Errorf("%s's fields changed: the bridge needs review\ngot  %q\nwant %q", c.typ, got, c.want)
		}
	}
	if f, ok := reflect.TypeFor[config.Config]().FieldByName("basePath"); !ok || f.Type.Kind() != reflect.String {
		t.Error("config.Config.basePath is gone or retyped: loadGolangciConfig writes it")
	}
}

// golangci-lint's processors in NewRunner's order. heph-govet keeps a
// subsequence by name (keptProcessors) and drops the rest; a new processor
// must be classified.
func TestKeptProcessorsAreGolangcis(t *testing.T) {
	lc, err := loadLintConfig("", unitGoVersion, newRecLog("test"))
	if err != nil {
		t.Fatal(err)
	}
	log := newRecLog("test")
	m, err := lintersdb.NewManager(log, lc.cfg, lintersdb.NewLinterBuilder())
	if err != nil {
		t.Fatal(err)
	}
	r, err := lint.NewRunner(log, lc.cfg, goutil.NewEnv(log), fsutils.NewLineCache(fsutils.NewFileCache()),
		fsutils.NewFileCache(), m, &linter.Context{Cfg: lc.cfg, Log: log})
	if err != nil {
		t.Fatal(err)
	}
	var got []string
	for _, p := range r.Processors {
		got = append(got, p.Name())
	}
	want := []string{
		"path_absoluter", "cgo", "filename_unadjuster", "invalid_issue", "path_relativity",
		"exclusion_paths", "generated_file_filter", "exclusion_rules", "nolint_filter",
		"diff", "fixer", "uniq_by_line",
		"max_per_file_from_linter", "max_same_issues", "max_from_linter",
		"source_code", "path_shortener", "severity-rules", "path_prettifier", "sort_results",
	}
	if !slices.Equal(got, want) {
		t.Fatalf("golangci-lint's processors changed: classify the new order in keptProcessors\ngot  %q\nwant %q", got, want)
	}
	var kept []string
	for _, n := range got {
		if slices.Contains(keptProcessors, n) {
			kept = append(kept, n)
		}
	}
	if !slices.Equal(kept, keptProcessors) {
		t.Fatalf("keptProcessors %q is not a subsequence of NewRunner's order %q", keptProcessors, got)
	}
}

// Two kinds of golangci-lint source are pinned by hash. heph-govet mirrors
// some: preRun, configure, valueToString, buildIssues, extractDiagnostics, the
// processor order, the flag defaults and the loader's base path. It links into
// others with go:linkname: the global loggers and parseGoVersion. A bump that
// changes one fails here until the mirror is reviewed and the hash updated.
//
// The x/tools import fixer, which format.go hooks with go:linkname, is pinned
// too: a bump that touches it fails until a person reviews the hook again.
func TestMirroredSourceIsPinned(t *testing.T) {
	pinSources(t, "github.com/golangci/golangci-lint/v2", "heph-govet's mirror of it", map[string]string{
		"pkg/goanalysis/linter.go":     "cf173fa96cf8ca6a74720c829842805b2cc80c6f302f53551b423cb727a53efa", // preRun, configure, valueToString, fields
		"pkg/goanalysis/runners.go":    "e23663082eafe361a08a004fe4cf7c8a1a44113c2b17ef3976a70710dcf8d8b1", // runAnalyzers, buildIssues
		"pkg/goanalysis/runner.go":     "29043d70c1d384eff1108bd8341b82738869ecfd5189a0c6f685c6fc17e31f1c", // extractDiagnostics, dedupe
		"pkg/goanalysis/metalinter.go": "68e04132387c70b23b5561599a21cc8bafc16b78ece5b2d61f105ef0b8387bd1", // linters, reportIssues
		"pkg/lint/runner.go":           "706817c0533e1339a800434c6ff49c2ea00f10699f552bf1a9031d650810b0bc", // NewRunner's processors
		"pkg/commands/flagsets.go":     "2c69e9df891e11aeed66bfac7a8d0cea4d685bb0a2dc9241eb37a04e6ad5c51d", // flagDefaults
		"pkg/config/loader.go":         "11a48a13577a19c79974a97e6140a4106c23ba358a403accc93fbac9b2aa52af", // base path, go version
		"pkg/config/base_loader.go":    "b0374e7c565431d9131fb4988c8967458524d322a0a01db3b4a2af2f9446b205", // config dir
		"pkg/goformat/runner.go":       "811e8d2c7747c01b7c0569fe8eea7b88f69452fda8ed27e8129f8f1a6ba35d0e", // formatSkip
		// unorderedReporters: revive's and gosec's issues arrive in map order.
		"pkg/golinters/revive/revive.go": "e244a195348649a491de5e58f714a1a97d3c913bab4e6e2fa874b22e6ab96ca8",
		"pkg/golinters/gosec/gosec.go":   "a22a2badc317447876fad9111f04b14aabb9c52f42474739725597bd88387004",
		// The go:linkname targets: the linker checks a linked symbol's name,
		// not what it does. A change to one of these files is a change to code
		// heph-govet calls or hooks without golangci-lint's consent.
		"pkg/golinters/internal/commons.go":    "46ec88bf810ecbbc8be7e09c49a88f12765d3bab0b2ac1ce29cb4d90d40f822b", // LinterLogger (golangci_log.go)
		"pkg/goformatters/internal/commons.go": "cdfe984d2b2631663b009037971df2cb74bb9122c98a91430846120747108d41", // FormatterLogger (golangci_log.go)
		"pkg/config/config.go":                 "cea486118e931282286d05e7684d42b7dbc4a0fe308a71917ad1ad75b3a2dbef", // parseGoVersion (golangci_config.go)
		"pkg/logutils/stderr_log.go":           "939d606b70714270b740b37445f0641d0cd117278fe4f8eb0fb8901c61b26be3", // StderrLog.logger, which the hooks reach
		// Suppression records (suppress.go): nolintDirective's fields and match,
		// exclusionRule's order, pathPattern's match.
		"pkg/result/processors/nolint_filter.go":   "2911b4e8ff2790444c455c1e29fe2be9b8620200ebcb21b2244a18acbec0a7e9",
		"pkg/result/processors/exclusion_rules.go": "a46e40499edbd2d1171c8f90cf063e6574574ffed7759aa2f46f216706b7f97b",
		"pkg/result/processors/exclusion_paths.go": "02ca3a5d7f0e4a9564fbc3cde3c5eed7842f4ba760ba4f5c1f25637a38680c52",
	})
	pinSources(t, "golang.org/x/tools", "format.go's go:linkname of fixImports and its signature", map[string]string{
		"internal/imports/fix.go":     "d4e1a29a7d0deeafa2ed324997c40a35ea1b940d5b5fc3bc3eb5890a97fb6316", // fixImports, fixImportsDefault
		"internal/imports/imports.go": "d25e69b068f349790af65ca7438e90d2cefc71206da5416d65363ebb71e3764a", // Process calls fixImports
	})
	// The version pattern of gosec that gosec_imports.go links to with
	// go:linkname, and the name lookup that this makes deterministic.
	pinSources(t, "github.com/securego/gosec/v2", "gosec_imports.go's go:linkname of versioningPackagePattern", map[string]string{
		"import_tracker.go": "6fb8a058c73a507c44c86bec82a170688095c5d8bf669781432f14223e028b4e", // versioningPackagePattern, importName
		"helpers.go":        "e9dabdaf662a99b0a1529237948dfcf85f957a47bbca30a3757ee3f37f6d1192", // GetImportPath
	})
}

// pinSources fails for each file of module, at the version go.mod selects,
// whose sha256 is not the pinned one; review names what to re-check.
func pinSources(t *testing.T, module, review string, pins map[string]string) {
	t.Helper()
	out, err := exec.Command("go", "list", "-m", "-f", "{{.Dir}}", module).Output()
	if err != nil {
		t.Fatalf("locate %s's source: %v", module, err)
	}
	dir := strings.TrimSpace(string(out))
	for file, want := range pins {
		data, err := os.ReadFile(filepath.Join(dir, file))
		if err != nil {
			t.Fatal(err)
		}
		sum := sha256.Sum256(data)
		if got := hex.EncodeToString(sum[:]); got != want {
			t.Errorf("%s's %s changed (sha256 %s): review %s, then update the pin", module, file, got, review)
		}
	}
}
