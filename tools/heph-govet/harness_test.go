package main

// A fixture harness for heph-govet's own tests, the parity test included. Each
// unit is one package, with a unitchecker cfg shaped like the one heph's go_lint
// driver writes. heph-govet runs as a subprocess, because unitchecker calls
// os.Exit: the test binary re-executes itself (TestMain in vetx_test.go).

import (
	"bytes"
	"encoding/json"
	"errors"
	"maps"
	"os"
	"os/exec"
	"path/filepath"
	"slices"
	"strings"
	"sync"
	"testing"

	"golang.org/x/tools/go/analysis/unitchecker"
)

// unitGoVersion is the GoVersion the fixtures' unitchecker cfgs carry.
const unitGoVersion = "go1.24"

// noGoVersion as a unit's goVersion writes a cfg with no GoVersion.
const noGoVersion = "none"

// unit is one package to lint.
type unit struct {
	module     string            // the cfg's ModulePath; "" for none
	goVersion  string            // the cfg's GoVersion; "" is unitGoVersion, noGoVersion none
	importPath string            // also the package's directory under the workspace
	files      map[string]string // file name -> source, in the package's directory
	extra      map[string]string // other files, relative to the workspace (go.mod, ...)
	config     *string           // `.golangci.yml` beside the module; nil runs with no config
	args       []string          // heph-govet flags before the cfg
	env        []string          // the environment; nil inherits the test's
	vetx       map[string]string // import path -> facts file
	packages   map[string]string // import path -> export data, besides the std closure of the imports
	nonGo      []string          // the cfg's NonGoFiles, relative to the package's directory
	compiled   []string          // absolute; when set, the cfg's GoFiles (cgo's output) instead of files
	wd         string            // heph-govet's working directory; "" is the package's directory
	bare       bool              // no staged toolchain: run without -heph-goroot/-heph-gomod/-heph-gotmp
}

// testGoroot is the GOROOT of the `go` on the test's PATH: the toolchain the
// harness stages for the linters that read one (staging.go), as heph stages the
// workspace's.
var testGoroot = sync.OnceValues(func() (string, error) {
	out, err := exec.Command("go", "env", "GOROOT").Output()
	return strings.TrimSpace(string(out)), err
})

// stagedArgs are the flags heph passes when the module's config names a linter
// that reads the toolchain: the test's Go, root's go.mod (written when the unit
// has none) and a scratch directory for the toolchain's caches.
func stagedArgs(t *testing.T, root, module string) []string {
	t.Helper()
	goroot, err := testGoroot()
	if err != nil {
		t.Fatalf("go env GOROOT: %v", err)
	}
	gomod := filepath.Join(root, "go.mod")
	if _, err := os.Stat(gomod); errors.Is(err, os.ErrNotExist) {
		if err := os.WriteFile(gomod, []byte("module "+cmpOr(module, "example.com/p")+"\n\ngo 1.24\n"), 0o644); err != nil {
			t.Fatal(err)
		}
	}
	return []string{"-heph-goroot=" + goroot, "-heph-gomod=" + gomod, "-heph-gotmp=" + t.TempDir()}
}

// stagedOpts is stagedArgs for an in-process newPlan whose cwd is the module
// root (inProcessUnit): the guard's inputs, without the pinned environment.
func stagedOpts(t *testing.T) hephOptions {
	t.Helper()
	goroot, err := testGoroot()
	if err != nil {
		t.Fatalf("go env GOROOT: %v", err)
	}
	wd, err := os.Getwd()
	if err != nil {
		t.Fatal(err)
	}
	return hephOptions{variant: "plain", goroot: goroot, gomod: filepath.Join(wd, "go.mod")}
}

// unitResult is one heph-govet run.
type unitResult struct {
	stdout, stderr string
	code           int
	cfgPath        string
	root           string
	vetxOut        string
}

func cfgBody(s string) *string { return &s }

// stdExportsCache maps a sorted import list to its `go list -export` closure.
var stdExportsCache = map[string]map[string]string{}

// imports returns the import paths of a unit's files, by a cheap scan.
func unitImports(t *testing.T, u unit) []string {
	t.Helper()
	seen := map[string]bool{}
	for _, src := range u.files {
		inBlock := false
		for line := range strings.Lines(src) {
			line = strings.TrimSpace(line)
			switch {
			case line == "import (":
				inBlock = true
				continue
			case inBlock && line == ")":
				inBlock = false
				continue
			case strings.HasPrefix(line, "import "):
				line = strings.TrimPrefix(line, "import ")
			case !inBlock:
				continue
			}
			if i := strings.Index(line, `"`); i >= 0 {
				if j := strings.Index(line[i+1:], `"`); j >= 0 {
					seen[line[i+1:i+1+j]] = true
				}
			}
		}
	}
	return slices.Sorted(maps.Keys(seen))
}

// writeUnit lays out u under root and returns its cfg path.
func writeUnit(t *testing.T, root string, u unit) string {
	t.Helper()
	pkgDir := filepath.Join(root, u.importPath)
	if err := os.MkdirAll(pkgDir, 0o755); err != nil {
		t.Fatal(err)
	}
	var goFiles []string
	for _, name := range slices.Sorted(maps.Keys(u.files)) {
		p := filepath.Join(pkgDir, name)
		if err := os.WriteFile(p, []byte(u.files[name]), 0o644); err != nil {
			t.Fatal(err)
		}
		goFiles = append(goFiles, p)
	}
	for name, body := range u.extra {
		p := filepath.Join(root, name)
		if err := os.MkdirAll(filepath.Dir(p), 0o755); err != nil {
			t.Fatal(err)
		}
		if err := os.WriteFile(p, []byte(body), 0o644); err != nil {
			t.Fatal(err)
		}
	}

	imports := unitImports(t, u)
	if len(u.compiled) > 0 {
		goFiles = u.compiled
		scan := unit{files: map[string]string{}}
		for _, p := range u.compiled {
			data, err := os.ReadFile(p)
			if err != nil {
				t.Fatal(err)
			}
			scan.files[p] = string(data)
		}
		imports = unitImports(t, scan)
	}
	importMap := map[string]string{}
	var std []string
	for _, ip := range imports {
		importMap[ip] = ip
		if _, ok := u.packages[ip]; !ok {
			std = append(std, ip)
		}
	}
	files := map[string]string{}
	if len(std) > 0 {
		key := strings.Join(std, ",")
		if stdExportsCache[key] == nil {
			stdExportsCache[key] = stdExports(t, std...)
		}
		maps.Copy(files, stdExportsCache[key])
	}
	maps.Copy(files, u.packages)

	var nonGo []string
	for _, name := range u.nonGo {
		nonGo = append(nonGo, filepath.Join(pkgDir, name))
	}
	goVersion := cmpOr(u.goVersion, unitGoVersion)
	if goVersion == noGoVersion {
		goVersion = ""
	}
	cfg := unitchecker.Config{
		ID:          u.importPath,
		Compiler:    "gc",
		Dir:         pkgDir,
		ImportPath:  u.importPath,
		GoVersion:   goVersion,
		GoFiles:     goFiles,
		NonGoFiles:  nonGo,
		ImportMap:   importMap,
		PackageFile: files,
		PackageVetx: u.vetx,
		VetxOutput:  filepath.Join(pkgDir, "lint.facts"),
		ModulePath:  u.module,
	}
	data, err := json.Marshal(cfg)
	if err != nil {
		t.Fatal(err)
	}
	cfgPath := filepath.Join(pkgDir, "unitchecker.cfg")
	if err := os.WriteFile(cfgPath, data, 0o644); err != nil {
		t.Fatal(err)
	}
	return cfgPath
}

// lintUnit runs heph-govet over u in a fresh workspace.
func lintUnit(t *testing.T, u unit) unitResult {
	t.Helper()
	return lintUnitIn(t, t.TempDir(), u)
}

// lintUnitIn runs heph-govet over u in the workspace root.
func lintUnitIn(t *testing.T, root string, u unit) unitResult {
	t.Helper()
	cfgPath := writeUnit(t, root, u)
	env := u.env
	if env == nil {
		env = os.Environ()
	}
	env = append(slices.Clone(env), reexecEnv+"=1")
	if u.config != nil {
		golangci := filepath.Join(root, ".golangci.yml")
		if err := os.WriteFile(golangci, []byte(*u.config), 0o644); err != nil {
			t.Fatal(err)
		}
		env = append(env, configEnvVar+"="+golangci)
	}
	self, err := os.Executable()
	if err != nil {
		t.Fatal(err)
	}
	args := append([]string{"-heph-root=" + root}, u.args...)
	// The module root, which the go.lint driver passes to every analyze target.
	if !slices.ContainsFunc(u.args, func(a string) bool { return strings.HasPrefix(a, "-heph-module-dir=") }) {
		args = append(args, "-heph-module-dir="+root)
	}
	if !u.bare && !slices.ContainsFunc(u.args, func(a string) bool { return strings.HasPrefix(a, "-heph-goroot=") }) {
		args = append(args, stagedArgs(t, root, u.module)...)
	}
	cmd := exec.Command(self, append(args, cfgPath)...)
	cmd.Env = env
	// The package's directory, as the go.lint driver runs heph-govet
	// (sandbox_pkg_dir), not the module root golangci-lint runs in.
	cmd.Dir = cmpOr(u.wd, filepath.Join(root, u.importPath))
	var stdout, stderr bytes.Buffer
	cmd.Stdout, cmd.Stderr = &stdout, &stderr
	res := unitResult{cfgPath: cfgPath, root: root, vetxOut: filepath.Join(root, u.importPath, "lint.facts")}
	if err := cmd.Run(); err != nil {
		var ee *exec.ExitError
		if !errors.As(err, &ee) {
			t.Fatalf("run heph-govet: %v", err)
		}
		res.code = ee.ExitCode()
	}
	res.stdout, res.stderr = stdout.String(), stderr.String()
	return res
}

// mustReport is the run's parsed report; it fails the test unless heph-govet
// exited 0 with one.
func (r unitResult) mustReport(t *testing.T) parsedReport {
	t.Helper()
	if r.code != 0 {
		t.Fatalf("heph-govet exited %d\nstderr:\n%s\nstdout:\n%s", r.code, r.stderr, r.stdout)
	}
	return parseReport(t, r.stdout)
}

// parsedReport is a report v2.
type parsedReport struct {
	meta     reportMeta
	packages map[string]map[string][]reportFinding
}

// all is every finding, package by package and linter by linter in name order.
func (p parsedReport) all() []reportFinding {
	var out []reportFinding
	for _, pkg := range slices.Sorted(maps.Keys(p.packages)) {
		for _, l := range slices.Sorted(maps.Keys(p.packages[pkg])) {
			out = append(out, p.packages[pkg][l]...)
		}
	}
	return out
}

// linters is the set of linters with a finding.
func (p parsedReport) linters() []string {
	seen := map[string]bool{}
	for _, f := range p.all() {
		seen[f.Linter] = true
	}
	return slices.Sorted(maps.Keys(seen))
}

// parseReport decodes stdout, which must be exactly one JSON document.
func parseReport(t *testing.T, stdout string) parsedReport {
	t.Helper()
	dec := json.NewDecoder(strings.NewReader(stdout))
	dec.DisallowUnknownFields()
	var doc map[string]json.RawMessage
	if err := dec.Decode(&doc); err != nil {
		t.Fatalf("stdout is not a JSON report: %v\n%s", err, stdout)
	}
	if rest := strings.TrimSpace(stdout[dec.InputOffset():]); rest != "" {
		t.Fatalf("stdout carries more than the report: %q", rest)
	}
	out := parsedReport{packages: map[string]map[string][]reportFinding{}}
	raw, ok := doc[reportMetaKey]
	if !ok {
		t.Fatalf("report has no %q:\n%s", reportMetaKey, stdout)
	}
	strict := func(data []byte, v any) {
		d := json.NewDecoder(bytes.NewReader(data))
		d.DisallowUnknownFields()
		if err := d.Decode(v); err != nil {
			t.Fatalf("decode %s: %v", data, err)
		}
	}
	strict(raw, &out.meta)
	for k, v := range doc {
		if k == reportMetaKey {
			continue
		}
		var byLinter map[string][]reportFinding
		strict(v, &byLinter)
		out.packages[k] = byLinter
	}
	return out
}
