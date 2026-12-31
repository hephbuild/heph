package main

// The parity test: heph-govet's findings equal golangci-lint v2.14.0's, for a
// corpus of fixture modules crossed with configs.
//
// The oracle is golangci-lint built from heph-govet's own module graph (the
// `tool` directive in go.mod), so both sides run the same analyzers at the same
// pins. The heph side is the pipeline the go_lint driver runs:
//   - one unitchecker cfg per package and per test variant
//     (`go list -export -deps -test`);
//   - facts (vetx) handed from a linted package to its dependents;
//   - the gate's choice of reports. A package's plain report is dropped where
//     its test variant (`p [p.test]`) was linted, unless `run.tests` is false.
//     An xtest drops nothing.
//
// Each case names every finding it tolerates on one side only, with the reason.
// An exemption that matches nothing fails the case, so the list cannot go stale.

import (
	"bytes"
	"encoding/json"
	"errors"
	"fmt"
	"io"
	"maps"
	"os"
	"os/exec"
	"path/filepath"
	"slices"
	"strconv"
	"strings"
	"sync"
	"testing"

	"golang.org/x/mod/modfile"
	"golang.org/x/tools/go/analysis/unitchecker"
)

// contextcheckEnv lets a re-executed heph-govet run contextcheck, which it
// otherwise refuses. TestMain sets contextcheckAllowed from it. Production never
// reads it.
const contextcheckEnv = "HEPH_GOVET_TEST_CONTEXTCHECK"

// parityModulePath is every fixture module's path.
const parityModulePath = "example.com/m"

// parityFinding is what the parity test compares of a finding.
type parityFinding struct {
	File    string
	Line    int
	Column  int
	Linter  string
	Message string
}

func (f parityFinding) String() string {
	return f.File + ":" + strconv.Itoa(f.Line) + ":" + strconv.Itoa(f.Column) + ": " + f.Message + " (" + f.Linter + ")"
}

// exemption is a finding a case tolerates on one side only.
type exemption struct {
	only   string // "golangci" or "heph": the side the finding appears on
	linter string
	file   string // substring of the file; "" matches any
	text   string // substring of the message; "" matches any
	reason string
}

func (e exemption) matches(f parityFinding) bool {
	return f.Linter == e.linter && strings.Contains(f.File, e.file) && strings.Contains(f.Message, e.text)
}

// parityCase is a fixture module linted under one config.
type parityCase struct {
	name   string
	module map[string]string // path relative to the module root -> contents; go.mod is added
	config *string           // `.golangci.yml` beside go.mod; nil runs with no config
	exempt []exemption
	// minFindings guards against a vacuous pass: golangci must report at least this many.
	minFindings int
	// contextcheck lets heph-govet run contextcheck (contextcheckEnv).
	contextcheck bool
	// factsModules are other modules heph lints too (a linted module in the
	// workspace): their packages give facts to the module's, and their
	// findings are not compared (golangci-lint lints the main module only).
	factsModules []string
	// cgo needs a C compiler. heph-govet gets a cgo package's compiled files
	// (cgo's output, in GOCACHE) as `go list -compiled` names them.
	cgo bool
	// stubFacts are unlinted packages whose facts-only run is skipped, so their
	// importers get withVetxForEveryImport's empty stub instead: the negative
	// control for facts that flow from unlinted dependencies.
	stubFacts []string
	// unstaged runs heph-govet without the staged toolchain and go.mod, as the
	// heph provider runs it for a config that names no linter that needs them
	// (plugin-go's lint_staging.rs). PATH is then empty.
	unstaged bool
}

var (
	golangciOnce sync.Once
	golangciBin  string
	golangciErr  error
)

// buildOracle builds golangci-lint once per test binary, from heph-govet's module.
func buildOracle(t *testing.T) string {
	t.Helper()
	golangciOnce.Do(func() {
		dir, err := os.MkdirTemp("", "heph-govet-golangci")
		if err != nil {
			golangciErr = err
			return
		}
		golangciBin = filepath.Join(dir, "golangci-lint")
		cmd := exec.Command("go", "build", "-o", golangciBin, "github.com/golangci/golangci-lint/v2/cmd/golangci-lint")
		if out, err := cmd.CombinedOutput(); err != nil {
			golangciErr = fmt.Errorf("build golangci-lint: %w\n%s", err, out)
		}
	})
	if golangciErr != nil {
		t.Fatal(golangciErr)
	}
	return golangciBin
}

// cleanupOracle removes buildOracle's directory when the test binary ends
// (TestMain). A t.TempDir would go with the first test that built it, and
// without this call every run would leave a 60 MB binary behind.
func cleanupOracle() {
	if golangciBin != "" {
		_ = os.RemoveAll(filepath.Dir(golangciBin))
	}
}

// realTempDir is a fresh directory with symlinks resolved (macOS /var), so the
// two sides spell paths alike.
func realTempDir(t *testing.T) string {
	t.Helper()
	dir, err := filepath.EvalSymlinks(t.TempDir())
	if err != nil {
		t.Fatal(err)
	}
	return dir
}

// writeModule lays out a case's module and config, and returns the module root
// and the config path ("" for none).
func writeModule(t *testing.T, c parityCase) (string, string) {
	t.Helper()
	root := realTempDir(t)
	files := maps.Clone(c.module)
	if _, ok := files["go.mod"]; !ok {
		files["go.mod"] = "module " + parityModulePath + "\n\ngo 1.24\n"
	}
	for name, body := range files {
		p := filepath.Join(root, name)
		if err := os.MkdirAll(filepath.Dir(p), 0o755); err != nil {
			t.Fatal(err)
		}
		if err := os.WriteFile(p, []byte(body), 0o644); err != nil {
			t.Fatal(err)
		}
	}
	if c.config == nil {
		return root, ""
	}
	cfg := filepath.Join(root, ".golangci.yml")
	if err := os.WriteFile(cfg, []byte(*c.config), 0o644); err != nil {
		t.Fatal(err)
	}
	return root, cfg
}

// goEnv is the environment both sides' `go` runs in.
func goEnv() []string {
	return append(os.Environ(), "GOFLAGS=-mod=mod", "GOWORK=off", "GOTOOLCHAIN=local", "GOPROXY=off")
}

// runGolangci lints the module with the oracle, caps off, from a cwd outside it.
func runGolangci(t *testing.T, bin, root, cfg string) []parityFinding {
	t.Helper()
	args := []string{"run", "--output.json.path=stdout", "--output.text.path=", "--show-stats=false",
		"--issues-exit-code=0", "--max-issues-per-linter=0", "--max-same-issues=0", "--path-mode=abs",
		"--allow-parallel-runners"}
	if cfg == "" {
		args = append(args, "--no-config")
	} else {
		args = append(args, "--config="+cfg)
	}
	args = append(args, "./...")
	cmd := exec.Command(bin, args...)
	cmd.Dir = root
	cmd.Env = append(goEnv(), "GOLANGCI_LINT_CACHE="+t.TempDir())
	var stdout, stderr bytes.Buffer
	cmd.Stdout, cmd.Stderr = &stdout, &stderr
	if err := cmd.Run(); err != nil {
		t.Fatalf("golangci-lint: %v\nstderr:\n%s\nstdout:\n%s", err, stderr.String(), stdout.String())
	}
	var doc struct {
		Issues []struct {
			FromLinter string
			Text       string
			Pos        struct {
				Filename     string
				Line, Column int
			}
		}
	}
	if err := json.Unmarshal(stdout.Bytes(), &doc); err != nil {
		t.Fatalf("golangci-lint's JSON: %v\n%s\nstderr:\n%s", err, stdout.String(), stderr.String())
	}
	var out []parityFinding
	for _, is := range doc.Issues {
		file := is.Pos.Filename
		if rel, err := filepath.Rel(root, file); err == nil && !strings.HasPrefix(rel, "..") {
			file = filepath.ToSlash(rel)
		}
		out = append(out, parityFinding{File: file, Line: is.Pos.Line, Column: is.Pos.Column,
			Linter: is.FromLinter, Message: is.Text})
	}
	return out
}

// listedPackage is the part of `go list -json` the heph side needs.
type listedPackage struct {
	ImportPath, Name, Dir, Export, ForTest string
	GoFiles, CgoFiles, CompiledGoFiles     []string
	Imports                                []string
	ImportMap                              map[string]string
	Standard                               bool
	Module                                 *struct{ Path, GoVersion, GoMod string }
	Error                                  *struct{ Err string }
}

// lintUnitVariant is a listed package heph lints, and as which variant. A
// package of factsModules is linted as plain only, for its facts.
func lintUnitVariant(p *listedPackage, factsModules []string) string {
	if p.Standard || p.Module == nil {
		return ""
	}
	if slices.Contains(factsModules, p.Module.Path) {
		if p.ForTest == "" {
			return "plain"
		}
		return ""
	}
	if p.Module.Path != parityModulePath {
		return ""
	}
	path, _, _ := strings.Cut(p.ImportPath, " ")
	switch {
	case p.ForTest == "" && p.Name == "main" && strings.HasSuffix(path, ".test"):
		return "" // the generated test main
	case p.ForTest == "":
		return "plain"
	case path == p.ForTest:
		return "test"
	case path == p.ForTest+"_test":
		return "xtest"
	}
	return "" // a dependency recompiled for another package's test
}

// runHeph lints the module the way heph does: a unitchecker cfg per package and
// test variant, dependencies first, facts handed on, then the gate's choice
// between a package's plain and test reports.
func runHeph(t *testing.T, root, cfg string, c parityCase) []parityFinding {
	t.Helper()
	args := []string{"list", "-e", "-export", "-deps", "-test", "-json=ImportPath,Name,Dir,Export,ForTest," +
		"GoFiles,CgoFiles,CompiledGoFiles,Imports,ImportMap,Standard,Module,Error"}
	// Always -compiled: a cgo package of the standard library (net, os/user,
	// runtime/cgo) gets its facts from cgo's output, as golangci-lint's loader
	// type-checks it. Without a C compiler, go turns cgo off and names GoFiles.
	args = append(args, "-compiled")
	cmd := exec.Command("go", append(args, "./...")...)
	cmd.Dir = root
	cmd.Env = goEnv()
	var stderr bytes.Buffer
	cmd.Stderr = &stderr
	out, err := cmd.Output()
	if err != nil {
		t.Fatalf("go list: %v\n%s", err, stderr.String())
	}
	var pkgs []*listedPackage
	dec := json.NewDecoder(bytes.NewReader(out))
	for {
		var p listedPackage
		if err := dec.Decode(&p); errors.Is(err, io.EOF) {
			break
		} else if err != nil {
			t.Fatalf("decode go list: %v", err)
		}
		if p.Error != nil {
			t.Fatalf("go list %s: %s", p.ImportPath, p.Error.Err)
		}
		pkgs = append(pkgs, &p)
	}

	exports := map[string]string{}
	for _, p := range pkgs {
		if p.Export != "" {
			exports[p.ImportPath] = p.Export
		}
	}
	self, err := os.Executable()
	if err != nil {
		t.Fatal(err)
	}
	cfgDir := realTempDir(t)
	vetx := map[string]string{}
	type unitReport struct {
		path, variant string
		report        parsedReport
	}
	var reports []unitReport
	for i, p := range pkgs {
		variant := lintUnitVariant(p, c.factsModules)
		if variant == "" {
			if factsOnlyUnit(p, c) {
				vetx[p.ImportPath] = factsOnly(t, self, p, exports, vetx, filepath.Join(cfgDir, strconv.Itoa(i)))
			}
			continue
		}
		importMap, packageVetx := listedImports(p, vetx)
		goFiles := listedGoFiles(p)
		path, _, _ := strings.Cut(p.ImportPath, " ")
		ucfg := unitchecker.Config{
			ID:          p.ImportPath,
			Compiler:    "gc",
			Dir:         p.Dir,
			ImportPath:  path,
			GoVersion:   "go" + p.Module.GoVersion,
			GoFiles:     goFiles,
			ImportMap:   importMap,
			PackageFile: exports,
			PackageVetx: packageVetx,
			VetxOutput:  filepath.Join(cfgDir, strconv.Itoa(i)+".vetx"),
			ModulePath:  p.Module.Path,
		}
		data, err := json.Marshal(ucfg)
		if err != nil {
			t.Fatal(err)
		}
		cfgPath := filepath.Join(cfgDir, strconv.Itoa(i)+".cfg")
		if err := os.WriteFile(cfgPath, data, 0o644); err != nil {
			t.Fatal(err)
		}
		hephArgs := []string{"-heph-root=" + root, "-heph-variant=" + variant,
			"-heph-module-dir=" + filepath.Dir(p.Module.GoMod)}
		// The staged Go and go.mod, as the heph provider adds them for the
		// module's config.
		if !c.unstaged {
			hephArgs = append(hephArgs, stagedArgs(t, filepath.Dir(p.Module.GoMod), p.Module.Path)...)
		}
		if toolchain := goModToolchain(t, root); toolchain != "" && p.Module.Path == parityModulePath {
			hephArgs = append(hephArgs, "-heph-run-go="+toolchain)
		}
		run := exec.Command(self, append(hephArgs, cfgPath)...)
		run.Dir = cfgDir
		run.Env = append(os.Environ(), reexecEnv+"=1")
		if cfg != "" {
			run.Env = append(run.Env, configEnvVar+"="+cfg)
		}
		if c.contextcheck {
			run.Env = append(run.Env, contextcheckEnv+"=1")
		}
		var stdout, stderr bytes.Buffer
		run.Stdout, run.Stderr = &stdout, &stderr
		if err := run.Run(); err != nil {
			t.Fatalf("heph-govet %s (%s): %v\nstderr:\n%s", p.ImportPath, variant, err, stderr.String())
		}
		vetx[p.ImportPath] = ucfg.VetxOutput
		if p.Module.Path != parityModulePath {
			continue // linted for its facts; its findings are its own module's gate's
		}
		reports = append(reports, unitReport{path: path, variant: variant, report: parseReport(t, stdout.String())})
	}

	// The gate's choice of reports (driver_lint.rs select_reports), then its
	// union.
	withTest := map[string]bool{}
	for _, r := range reports {
		if r.variant == "test" {
			withTest[r.path] = true
		}
	}
	seen := map[parityFinding]bool{}
	var findings []parityFinding
	for _, r := range reports {
		keep := r.variant == "plain"
		if r.report.meta.RunTests {
			keep = r.variant != "plain" || !withTest[r.path]
		}
		if !keep {
			continue
		}
		for _, f := range r.report.all() {
			if f.FixOnly {
				continue // for the fixer only; golangci-lint without --fix drops it
			}
			pf := parityFinding{File: f.File, Line: f.Line, Column: f.Column, Linter: f.Linter, Message: f.Message}
			if !seen[pf] {
				seen[pf] = true
				findings = append(findings, pf)
			}
		}
	}
	return findings
}

// goModToolchain is the module's go.mod `toolchain` name, "" without one: what
// the heph driver passes as -heph-run-go.
func goModToolchain(t *testing.T, root string) string {
	t.Helper()
	data, err := os.ReadFile(filepath.Join(root, "go.mod"))
	if err != nil {
		t.Fatal(err)
	}
	f, err := modfile.Parse("go.mod", data, nil) // ParseLax skips `toolchain`
	if err != nil {
		t.Fatal(err)
	}
	if f.Toolchain == nil {
		return ""
	}
	return f.Toolchain.Name
}

// compareFindings returns every difference between the two sides that no
// exemption covers, and every exemption that covered nothing.
func compareFindings(golangci, heph []parityFinding, exempt []exemption) []string {
	count := func(fs []parityFinding) map[parityFinding]int {
		m := map[parityFinding]int{}
		for _, f := range fs {
			m[f]++
		}
		return m
	}
	g, h := count(golangci), count(heph)
	used := make([]bool, len(exempt))
	var diffs []string
	report := func(side string, f parityFinding) {
		for i, e := range exempt {
			if e.only == side && e.matches(f) {
				used[i] = true
				return
			}
		}
		diffs = append(diffs, "only "+side+": "+f.String())
	}
	for _, f := range slices.SortedFunc(maps.Keys(g), cmpFinding) {
		if h[f] == 0 {
			report("golangci", f)
		}
	}
	for _, f := range slices.SortedFunc(maps.Keys(h), cmpFinding) {
		if g[f] == 0 {
			report("heph", f)
		}
	}
	for i, e := range exempt {
		if !used[i] {
			diffs = append(diffs, fmt.Sprintf("exemption matched nothing: only %s, %s %q %q (%s)", e.only, e.linter, e.file, e.text, e.reason))
		}
	}
	return diffs
}

func cmpFinding(a, b parityFinding) int {
	return strings.Compare(a.String(), b.String())
}

// skipUnderRace skips a test that runs heph-govet over a module's whole
// import closure, standard library included. Under -race every one of those
// runs is the race-instrumented test binary, and the parity test alone takes
// longer than go test's 10-minute timeout in CI. CI runs these tests in a step
// of their own, without -race. The collectors' concurrency has its own race
// test (TestCollectorsUnderConcurrency).
func skipUnderRace(t *testing.T) {
	t.Helper()
	if raceEnabled {
		t.Skip("lints whole import closures; CI runs it without -race")
	}
}

func TestParityWithGolangciLint(t *testing.T) {
	if testing.Short() {
		t.Skip("builds golangci-lint")
	}
	skipUnderRace(t)
	bin := buildOracle(t)
	for _, c := range parityCases() {
		t.Run(c.name, func(t *testing.T) {
			if _, err := exec.LookPath("cc"); c.cgo && err != nil {
				t.Skip("cgo needs a C compiler; none on PATH")
			}
			t.Parallel()
			root, cfg := writeModule(t, c)
			g := runGolangci(t, bin, root, cfg)
			h := runHeph(t, root, cfg, c)
			t.Logf("golangci-lint: %d findings, heph-govet: %d\n%s", len(g), len(h), joinFindings(g))
			if len(g) < c.minFindings {
				t.Errorf("golangci-lint reported %d findings, want at least %d: the case is vacuous\n%s",
					len(g), c.minFindings, joinFindings(g))
			}
			if diffs := compareFindings(g, h, c.exempt); len(diffs) > 0 {
				t.Errorf("heph-govet differs from golangci-lint:\n%s\n\ngolangci-lint:\n%s\nheph-govet:\n%s",
					strings.Join(diffs, "\n"), joinFindings(g), joinFindings(h))
			}
		})
	}
}

func joinFindings(fs []parityFinding) string {
	var b strings.Builder
	for _, f := range slices.SortedFunc(slices.Values(fs), cmpFinding) {
		b.WriteString("  " + f.String() + "\n")
	}
	return b.String()
}

// The negative control of the parity test: the comparison reports a seeded
// difference on either side, an exemption on the wrong side does not hide it,
// and an exemption that matches nothing is itself a failure.
func TestParityComparatorFails(t *testing.T) {
	a := parityFinding{File: "p/p.go", Line: 3, Column: 2, Linter: "errcheck", Message: "Error return value is not checked"}
	b := parityFinding{File: "p/p.go", Line: 7, Column: 1, Linter: "gosec", Message: "G101: Potential hardcoded credentials"}
	moved := b
	moved.Column = 2
	if d := compareFindings([]parityFinding{a, b}, []parityFinding{a, b}, nil); len(d) != 0 {
		t.Fatalf("equal sets differ: %q", d)
	}
	for name, tc := range map[string]struct {
		g, h   []parityFinding
		exempt []exemption
		want   []string
	}{
		"missing on heph": {g: []parityFinding{a, b}, h: []parityFinding{a}, want: []string{"only golangci: " + b.String()}},
		"extra on heph":   {g: []parityFinding{a}, h: []parityFinding{a, b}, want: []string{"only heph: " + b.String()}},
		"column moved": {g: []parityFinding{a, b}, h: []parityFinding{a, moved},
			want: []string{"only golangci: " + b.String(), "only heph: " + moved.String()}},
		"exemption on the wrong side": {g: []parityFinding{a, b}, h: []parityFinding{a},
			exempt: []exemption{{only: "heph", linter: "gosec"}},
			want: []string{"only golangci: " + b.String(),
				`exemption matched nothing: only heph, gosec "" "" ()`}},
	} {
		got := compareFindings(tc.g, tc.h, tc.exempt)
		if !slices.Equal(got, tc.want) {
			t.Errorf("%s: got %q, want %q", name, got, tc.want)
		}
	}
}
