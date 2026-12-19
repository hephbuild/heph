package main

// Tests for the fixed fact-producer set (spec A15), fact registration (A5) and
// the facts-only run (D12), one package at a time through the harness. T1's
// facts cases (parity_facts_test.go) cover the same against golangci-lint.

import (
	"bytes"
	"encoding/binary"
	"encoding/gob"
	"os"
	"os/exec"
	"path/filepath"
	"reflect"
	"slices"
	"strings"
	"sync"
	"testing"

	"golang.org/x/tools/go/analysis"
)

// TestFactProducerTable pins the producer set golangci-lint v2.14's builder
// yields: each linter owning an analyzer with fact types, and those analyzers
// (Requires first). A golangci-lint bump that adds, drops or moves a producer
// fails here, and the change is reviewed rather than shipped silently. It also
// checks what the silent roots rely on:
//   - the set a facts-only run selects passes analysis.Validate (no fact type
//     has two producers);
//   - no linter's settings map targets an analyzer it shares with another
//     linter, so setting one linter up cannot reshape another's facts.
func TestFactProducerTable(t *testing.T) {
	want := map[string][]string{
		"bodyclose":      {"ctrlflow"},
		"contextcheck":   {"ctrlflow", "contextcheck"},
		"exhaustive":     {"exhaustive"},
		"gochecksumtype": {"gochecksumtype"},
		"modernize":      {"newexpr"},
		"govet":          {"findcall", "inline", "ctrlflow", "printf"},
		"nilerr":         {"ctrlflow"},
		"nilnesserr":     {"ctrlflow"},
		"noctx":          {"ctrlflow"},
		"rowserrcheck":   {"ctrlflow"},
		"sqlclosecheck":  {"ctrlflow"},
		"spancheck":      {"ctrlflow"},
		"staticcheck":    {"ctrlflow", "fact_deprecated", "fact_purity", "nilness", "SA5012"},
		"tparallel":      {"ctrlflow"},
		"unparam":        {"ctrlflow"},
		"zerologlint":    {"ctrlflow"},
	}
	cfg, err := producerConfig(factsOnlyGoVersion)
	if err != nil {
		t.Fatal(err)
	}
	pls, err := producerLinters(cfg, "")
	if err != nil {
		t.Fatal(err)
	}
	got := map[string][]string{}
	owners := map[*analysis.Analyzer][]*lintLinter{}
	cov := newFactCoverage()
	var selected []*analysis.Analyzer
	for _, pl := range pls {
		for _, a := range pl.producers {
			got[pl.linter.name] = append(got[pl.linter.name], a.Name)
			owners[a] = append(owners[a], pl.linter)
			if !cov.covers(a) {
				cov.add(a)
				selected = append(selected, a)
			}
		}
	}
	if !reflect.DeepEqual(got, want) {
		t.Errorf("fact producers changed (review A15's set, then update the pin):\n got: %v\nwant: %v", got, want)
	}
	if err := analysis.Validate(selected); err != nil {
		t.Errorf("the facts-only selection does not validate: %v", err)
	}
	for a, ls := range owners {
		if len(ls) < 2 {
			continue
		}
		for _, l := range ls {
			if _, ok := l.cfg[a.Name]; ok {
				t.Errorf("linter %s configures %s, which %d linters share", l.name, a.Name, len(ls))
			}
		}
	}
}

// depModule is a module with one package that exports facts of every kind the
// tests read: an enum (exhaustive), a printf wrapper (govet printf) and a
// deprecated function (staticcheck), plus a finding of its own.
const depModule = "m"

var depFiles = map[string]string{"dep.go": `// Package dep exports facts.
package dep

import "fmt"

// E is an enum.
type E int

// The values.
const (
	A E = iota
	B
)

// Logf wraps fmt.Printf.
func Logf(format string, args ...any) { fmt.Printf(format, args...) }

// Old is deprecated.
//
// Deprecated: use Logf.
func Old() {}

// Bad misuses printf.
func Bad() { fmt.Printf("%d\n", "x") }
`}

const useSrc = `// Package use reads dep's facts.
package use

import "m/dep"

// F misses a case.
func F(e dep.E) int {
	switch e {
	case dep.A:
		return 1
	}
	return 0
}

// G misuses dep's printf wrapper.
func G() { dep.Logf("%d\n", "x") }
`

var depGoMod = map[string]string{"m/go.mod": "module m\n\ngo 1.24\n"}

// depUnit is dep under config with args.
func depUnit(config *string, args ...string) unit {
	return unit{module: depModule, importPath: "m/dep", files: depFiles, extra: depGoMod, config: config, args: args}
}

// useUnit imports dep with dep's export data and, if vetx is not "", its facts.
func useUnit(config *string, depExport, vetx string) unit {
	u := unit{module: depModule, importPath: "m/use", files: map[string]string{"use.go": useSrc}, extra: depGoMod,
		config: config, packages: map[string]string{"m/dep": depExport}}
	if vetx != "" {
		u.vetx = map[string]string{"m/dep": vetx}
	}
	return u
}

// depExport compiles dep (already written under root) and returns its export data.
func depExport(t *testing.T, root string) string {
	t.Helper()
	cmd := exec.Command("go", "list", "-export", "-f", "{{.Export}}", "m/dep")
	cmd.Dir = filepath.Join(root, "m")
	cmd.Env = goEnv()
	out, err := cmd.Output()
	if err != nil {
		t.Fatalf("go list -export m/dep: %v", err)
	}
	return strings.TrimSpace(string(out))
}

// lintedDep lints dep under config in a fresh workspace and returns the
// workspace, dep's export data and its facts file.
func lintedDep(t *testing.T, config *string, args ...string) (string, string, string) {
	t.Helper()
	root := t.TempDir()
	res := lintUnitIn(t, root, depUnit(config, args...))
	if res.code != 0 {
		t.Fatalf("dep: exit %d\n%s", res.code, res.stderr)
	}
	return root, depExport(t, root), res.vetxOut
}

func findingsOf(t *testing.T, r unitResult, linter string) []string {
	t.Helper()
	var out []string
	for _, f := range r.mustReport(t).all() {
		if f.Linter == linter {
			out = append(out, f.Message)
		}
	}
	return out
}

const (
	exhaustiveMsg = "missing cases in switch of type dep.E: dep.B"
	standardCfg   = "version: \"2\"\nlinters:\n  default: standard\n"
)

// TestProducersRunUnderStandard (A15): dep linted under `standard` runs no
// exhaustive, yet its facts carry its enum, so a dependent linted under `all`
// reports the missing case. With dep's facts stubbed the finding is gone: it
// comes from dep's silent producer, not from the dependent's own run.
func TestProducersRunUnderStandard(t *testing.T) {
	root, export, facts := lintedDep(t, cfgBody(standardCfg))
	with := lintUnitIn(t, root, useUnit(cfgBody(allConfig), export, facts))
	if got := findingsOf(t, with, "exhaustive"); !slices.ContainsFunc(got, func(m string) bool {
		return strings.Contains(m, exhaustiveMsg)
	}) {
		t.Errorf("dependent under all: exhaustive reported %q, want %q", got, exhaustiveMsg)
	}
	without := lintUnitIn(t, root, useUnit(cfgBody(allConfig), export, ""))
	if got := findingsOf(t, without, "exhaustive"); len(got) != 0 {
		t.Errorf("dep's facts stubbed: exhaustive still reported %q", got)
	}
}

// TestFactTypesRegisteredEverywhere (A5): facts written under `all` decode in
// a dependent linted under `standard`, which runs none of those linters.
func TestFactTypesRegisteredEverywhere(t *testing.T) {
	root, export, facts := lintedDep(t, cfgBody(allConfig))
	res := lintUnitIn(t, root, useUnit(cfgBody(standardCfg), export, facts))
	if res.code != 0 {
		t.Fatalf("dependent under standard reading facts written under all: exit %d\n%s", res.code, res.stderr)
	}
	if got := findingsOf(t, res, "govet"); !slices.ContainsFunc(got, func(m string) bool {
		return strings.Contains(m, "dep.Logf format %d has arg \"x\" of wrong type string")
	}) {
		t.Errorf("govet under standard: %q, want dep.Logf's printf finding from dep's facts", got)
	}
}

// TestLintFactsIgnoreDisabledLinterSettings (A15): a lint run's facts do not
// move with the settings of a linter it does not enable. Settings of a linter
// it enables do (E8, D20), and are not tested here.
func TestLintFactsIgnoreDisabledLinterSettings(t *testing.T) {
	base := "version: \"2\"\nlinters:\n  default: none\n  enable: [errcheck]\n"
	_, _, plain := lintedDep(t, cfgBody(base))
	_, _, set := lintedDep(t, cfgBody(base+"  settings:\n    govet:\n      settings:\n        printf:\n"+
		"          funcs: [m/dep.Old]\n    exhaustive:\n      package-scope-only: true\n"))
	a, b := decodeFacts(t, plain), decodeFacts(t, set)
	if !reflect.DeepEqual(a, b) {
		t.Errorf("dep's facts moved with a disabled linter's settings:\n%v\n%v", a, b)
	}
}

// TestFactsOnlyRun (D12, A15): the facts-only run ignores the config, writes
// no report however many findings the package has, writes the same facts
// whatever the config, and its facts give a dependent the findings a lint
// run's do.
func TestFactsOnlyRun(t *testing.T) {
	root, export, facts := lintedDep(t, cfgBody(allConfig), "-heph-facts-only=1")
	first := decodeFacts(t, facts)
	if len(first) == 0 {
		t.Fatal("facts-only wrote no facts")
	}

	// The same package again, under another config.
	res := lintUnit(t, depUnit(cfgBody(standardCfg), "-heph-facts-only=1"))
	if res.code != 0 || res.stdout != "" {
		t.Fatalf("facts-only: exit %d, stdout %q\n%s", res.code, res.stdout, res.stderr)
	}
	if strings.Contains(res.stderr, "wrong type") {
		t.Errorf("facts-only printed a diagnostic:\n%s", res.stderr)
	}
	if second := decodeFacts(t, res.vetxOut); !reflect.DeepEqual(first, second) {
		t.Errorf("facts-only facts differ across configs:\n%v\n%v", first, second)
	}

	with := lintUnitIn(t, root, useUnit(cfgBody(allConfig), export, facts))
	got := findingsOf(t, with, "exhaustive")
	if !slices.ContainsFunc(got, func(m string) bool { return strings.Contains(m, exhaustiveMsg) }) {
		t.Errorf("dependent of a facts-only dep: exhaustive reported %q, want %q", got, exhaustiveMsg)
	}
}

// TestFactsOnlyWritesNoUnreadFacts (D60): a facts-only run over a package
// contextcheck has facts about writes none of contextcheck's or findcall's:
// nothing heph-govet runs reads them while contextcheck is refused (D24).
// With contextcheck allowed, its facts are written again.
func TestFactsOnlyWritesNoUnreadFacts(t *testing.T) {
	ctxUnit := func(env []string) unit {
		return unit{importPath: "c", args: []string{"-heph-facts-only=1"}, env: env, files: map[string]string{
			"c.go": "// Package c passes contexts.\npackage c\n\nimport \"context\"\n\n" +
				"// F takes a context.\nfunc F(ctx context.Context) { _ = ctx }\n\n" +
				"// G makes one.\nfunc G() { F(context.Background()) }\n"}}
	}
	unread := func(res unitResult) []string {
		t.Helper()
		if res.code != 0 {
			t.Fatalf("facts-only: exit %d\n%s", res.code, res.stderr)
		}
		var got []string
		for _, f := range decodeFacts(t, res.vetxOut) {
			pkg := reflect.TypeOf(f.Fact).Elem().PkgPath()
			if strings.HasPrefix(pkg, "github.com/kkHAIKE/contextcheck") || strings.HasSuffix(pkg, "/passes/findcall") {
				got = append(got, pkg)
			}
		}
		return got
	}
	if got := unread(lintUnit(t, ctxUnit(nil))); len(got) != 0 {
		t.Errorf("facts-only wrote facts nothing reads: %v", got)
	}
	allowed := append(os.Environ(), contextcheckEnv+"=1")
	if got := unread(lintUnit(t, ctxUnit(allowed))); !slices.ContainsFunc(got, func(p string) bool {
		return strings.HasPrefix(p, "github.com/kkHAIKE/contextcheck")
	}) {
		t.Errorf("with contextcheck allowed, facts-only wrote no contextcheck fact: %v", got)
	}
}

// TestFactsOnlyUnsafe (D12): a facts-only run over a package importing
// `unsafe` (no archive, no facts of its own) succeeds.
func TestFactsOnlyUnsafe(t *testing.T) {
	res := lintUnit(t, unit{importPath: "u", args: []string{"-heph-facts-only=1"}, files: map[string]string{
		"u.go": "package u\n\nimport \"unsafe\"\n\n// Size is unsafe's.\nfunc Size() uintptr { return unsafe.Sizeof(0) }\n"}})
	if res.code != 0 || res.stdout != "" {
		t.Fatalf("facts-only over a package importing unsafe: exit %d, stdout %q\n%s", res.code, res.stdout, res.stderr)
	}
	if _, err := os.Stat(res.vetxOut); err != nil {
		t.Fatalf("no facts written: %v", err)
	}
}

// TestFactsOnlyDeterministicBytes (A15, reproducible.go): facts-only and lint
// runs over the same package write the same bytes, three times in one
// workspace and once in another. The package declares enums: exhaustive's
// enum fact holds maps, which gob writes in map iteration order, and the
// export data names the sandbox's files.
func TestFactsOnlyDeterministicBytes(t *testing.T) {
	files := map[string]string{"p.go": `// Package p exports facts, enums among them.
package p

import "fmt"

// Color is an enum.
type Color int

// The colors.
const (
	Red Color = iota
	Green
	Blue
	Cyan
	Magenta
	Yellow
	Black
	White
)

// Mode is another enum, its values shared by several names.
type Mode string

// The modes.
const (
	ModeA  Mode = "a"
	ModeB  Mode = "b"
	ModeA2 Mode = "a"
	ModeC  Mode = "c"
)

// Logf wraps fmt.Printf.
func Logf(format string, args ...any) { fmt.Printf(format, args...) }

// Old is deprecated.
//
// Deprecated: use Logf.
func Old() {}

// Exit never returns.
func Exit() { panic("exit") }

// Pure is pure.
func Pure(a, b int) int { return a + b }
`}
	for _, mode := range []struct {
		name   string
		config *string
		args   []string
	}{
		{"facts-only", nil, []string{"-heph-facts-only=1"}},
		{"lint", cfgBody("version: \"2\"\nlinters:\n  default: standard\n  enable: [exhaustive]\n"), nil},
	} {
		t.Run(mode.name, func(t *testing.T) {
			root := t.TempDir()
			var runs [][]byte
			for _, r := range []string{root, root, root, t.TempDir()} {
				res := lintUnitIn(t, r, unit{importPath: "p", files: files, config: mode.config, args: mode.args})
				if res.code != 0 {
					t.Fatalf("exit %d\n%s", res.code, res.stderr)
				}
				data := readFile(t, res.vetxOut)
				if bytes.Contains(data, []byte(r)) {
					t.Errorf("the facts file names the workspace %s", r)
				}
				runs = append(runs, data)
			}
			facts := decodeFacts(t, filepath.Join(root, "p", "lint.facts"))
			enums := 0
			for _, f := range facts {
				if strings.HasSuffix(reflect.TypeOf(f.Fact).String(), "enumMembersFact") {
					enums++
				}
			}
			if len(facts) < 5 || enums != 2 {
				t.Fatalf("%d facts, %d enum facts: the package does not exercise what the test is for", len(facts), enums)
			}
			for i, r := range runs[1:] {
				if !bytes.Equal(runs[0], r) {
					t.Errorf("run %d wrote different bytes than run 0", i+1)
				}
			}
		})
	}
}

// decodedFact is one fact of a facts file, decoded with the fact types
// registered (unitchecker's gobFact, matched by field name).
type decodedFact struct {
	PkgPath string
	Object  string
	Fact    analysis.Fact
}

var registerOnce sync.Once

// decodeFacts reads the facts section of a vetx file (vetx.go's layout).
// Decoded facts compare with reflect.DeepEqual, whatever order gob wrote a
// map's entries in.
func decodeFacts(t *testing.T, path string) []decodedFact {
	t.Helper()
	registerOnce.Do(func() {
		cfg, err := producerConfig(factsOnlyGoVersion)
		if err != nil {
			t.Fatal(err)
		}
		pls, err := producerLinters(cfg, "")
		if err != nil {
			t.Fatal(err)
		}
		var all []*analysis.Analyzer
		for _, pl := range pls {
			all = append(all, pl.linter.analyzers...)
		}
		if err := registerFactTypes(all); err != nil {
			t.Fatal(err)
		}
	})
	data := readFile(t, path)
	if len(data) < 12 || string(data[:4]) != vetxMagic {
		t.Fatalf("%s: not a vetx file", path)
	}
	typesLen := binary.LittleEndian.Uint32(data[4:8])
	factsLen := binary.LittleEndian.Uint32(data[8:12])
	facts := data[12+typesLen : 12+typesLen+factsLen]
	if len(facts) == 0 {
		return nil
	}
	var out []decodedFact
	if err := gob.NewDecoder(bytes.NewReader(facts)).Decode(&out); err != nil {
		t.Fatalf("%s: decode facts: %v", path, err)
	}
	return out
}

func readFile(t *testing.T, path string) []byte {
	t.Helper()
	data, err := os.ReadFile(path)
	if err != nil {
		t.Fatal(err)
	}
	return data
}
