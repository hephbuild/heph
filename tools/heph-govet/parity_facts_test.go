package main

// T1's facts-only runs (spec D12, A15): every imported package heph does not
// lint (the standard library, unlinted modules) gets a `-heph-facts-only` run,
// as the go_lint driver's `_lint-facts` target does, and its facts reach its
// importers. golangci-lint builds a fact action for every import, so without
// these a finding that needs a dependency's facts (SA1019 on a deprecated std
// function, a printf wrapper in a third-party module) is golangci's alone.

import (
	"bytes"
	"encoding/json"
	"fmt"
	"os"
	"os/exec"
	"path/filepath"
	"slices"
	"strconv"
	"strings"
	"sync"
	"testing"

	"golang.org/x/tools/go/analysis/unitchecker"
)

// listedImports is a listed package's ImportMap (source path -> resolved) and
// the facts files vetx has for its imports.
func listedImports(p *listedPackage, vetx map[string]string) (importMap, packageVetx map[string]string) {
	inverse := map[string]string{}
	for src, resolved := range p.ImportMap {
		inverse[resolved] = src
	}
	importMap = map[string]string{}
	packageVetx = map[string]string{}
	for _, resolved := range p.Imports {
		src := resolved
		if s, ok := inverse[resolved]; ok {
			src = s
		}
		importMap[src] = resolved
		if v, ok := vetx[resolved]; ok {
			packageVetx[resolved] = v
		}
	}
	return importMap, packageVetx
}

// listedGoFiles are the absolute files a listed package is type-checked from:
// cgo's output for a cgo package, else its GoFiles.
func listedGoFiles(p *listedPackage) []string {
	files := p.GoFiles
	if len(p.CgoFiles) > 0 {
		files = p.CompiledGoFiles
	}
	out := make([]string, 0, len(files))
	for _, f := range files {
		if !filepath.IsAbs(f) {
			f = filepath.Join(p.Dir, f)
		}
		out = append(out, f)
	}
	return out
}

// factsOnlyUnit reports whether heph gives p a `_lint-facts` target: an
// imported package with compiled export data (not `unsafe`) that heph does not
// lint, and that the case does not leave to the empty stub.
func factsOnlyUnit(p *listedPackage, c parityCase) bool {
	if p.ForTest != "" || p.Export == "" || slices.Contains(c.stubFacts, p.ImportPath) {
		return false
	}
	if p.Standard {
		return true
	}
	return p.Module != nil && p.Module.Path != parityModulePath && !slices.Contains(c.factsModules, p.Module.Path)
}

// stdFacts caches the standard library's facts files across cases: one run per
// package and export (the export file is content-addressed), as the cached
// `_lint-facts` targets of the standard library are shared across a workspace.
var stdFacts struct {
	sync.Mutex
	dir     string
	entries map[string]*stdFactsEntry
}

type stdFactsEntry struct {
	once sync.Once
	path string
	err  error
}

// cleanupStdFacts removes the cache directory; TestMain calls it.
func cleanupStdFacts() {
	if stdFacts.dir != "" {
		_ = os.RemoveAll(stdFacts.dir)
	}
}

// factsOnly runs heph-govet `-heph-facts-only=1` over p and returns the facts
// file it wrote. base is the cfg and facts files' path without extension for a
// package outside the standard library.
func factsOnly(t *testing.T, self string, p *listedPackage, exports, vetx map[string]string, base string) string {
	t.Helper()
	if !p.Standard {
		path, err := runFactsOnlyUnit(self, p, exports, vetx, base)
		if err != nil {
			t.Fatal(err)
		}
		return path
	}
	stdFacts.Lock()
	if stdFacts.entries == nil {
		dir, err := os.MkdirTemp("", "heph-govet-std-facts")
		if err != nil {
			stdFacts.Unlock()
			t.Fatal(err)
		}
		stdFacts.dir, stdFacts.entries = dir, map[string]*stdFactsEntry{}
	}
	key := p.ImportPath + "=" + p.Export
	e, ok := stdFacts.entries[key]
	if !ok {
		e = &stdFactsEntry{}
		stdFacts.entries[key] = e
	}
	// A directory per package: heph-govet writes its rewritten cfg beside the
	// cfg (synthDir), and cases run in parallel.
	dir := filepath.Join(stdFacts.dir, strconv.Itoa(len(stdFacts.entries)))
	stdFacts.Unlock()
	e.once.Do(func() {
		if e.err = os.Mkdir(dir, 0o755); e.err == nil {
			e.path, e.err = runFactsOnlyUnit(self, p, exports, vetx, filepath.Join(dir, "unit"))
		}
	})
	if e.err != nil {
		t.Fatal(e.err)
	}
	return e.path
}

// runFactsOnlyUnit writes p's cfg as the `_lint-facts` target does (the
// standard library's carries no GoVersion: the toolchain's own language
// version) and runs heph-govet over it. The run must exit 0 with nothing on
// stdout (no report). args are heph-govet flags before the cfg.
func runFactsOnlyUnit(self string, p *listedPackage, exports, vetx map[string]string, base string, args ...string) (string, error) {
	importMap, packageVetx := listedImports(p, vetx)
	goVersion, modulePath := "", ""
	if p.Module != nil {
		modulePath = p.Module.Path
		if p.Module.GoVersion != "" {
			goVersion = "go" + p.Module.GoVersion
		}
	}
	ucfg := unitchecker.Config{
		ID:          p.ImportPath,
		Compiler:    "gc",
		Dir:         p.Dir,
		ImportPath:  p.ImportPath,
		GoVersion:   goVersion,
		GoFiles:     listedGoFiles(p),
		ImportMap:   importMap,
		PackageFile: exports,
		PackageVetx: packageVetx,
		VetxOutput:  base + ".vetx",
		ModulePath:  modulePath,
	}
	data, err := json.Marshal(ucfg)
	if err != nil {
		return "", err
	}
	cfgPath := base + ".cfg"
	if err := os.WriteFile(cfgPath, data, 0o644); err != nil {
		return "", err
	}
	cmd := exec.Command(self, slices.Concat([]string{"-heph-facts-only=1"}, args, []string{cfgPath})...)
	cmd.Dir = filepath.Dir(cfgPath)
	cmd.Env = append(os.Environ(), reexecEnv+"=1")
	var stdout, stderr bytes.Buffer
	cmd.Stdout, cmd.Stderr = &stdout, &stderr
	if err := cmd.Run(); err != nil {
		return "", fmt.Errorf("heph-govet -heph-facts-only %s: %w\nstderr:\n%s", p.ImportPath, err, stderr.String())
	}
	if stdout.Len() > 0 {
		return "", fmt.Errorf("heph-govet -heph-facts-only %s wrote to stdout:\n%s", p.ImportPath, stdout.String())
	}
	if _, err := os.Stat(ucfg.VetxOutput); err != nil {
		return "", fmt.Errorf("heph-govet -heph-facts-only %s wrote no facts: %w", p.ImportPath, err)
	}
	return ucfg.VetxOutput, nil
}

// TestFactsFromUnlintedDependencies is D12's negative control: each finding of
// unlintedFactsModule needs one unlinted package's facts, and swapping that
// package's facts for the empty stub (heph before D12) loses it. T1's
// "facts from unlinted dependencies" case shows golangci-lint agrees with the
// findings; this shows they come from the facts-only runs.
func TestFactsFromUnlintedDependencies(t *testing.T) {
	skipUnderRace(t)
	needs := []struct {
		pkg, linter, text string
	}{
		{"io/ioutil", "staticcheck", "SA1019: io/ioutil has been deprecated"},
		{"example.com/lib/outer", "govet", "outer.Logf format %d has arg s of wrong type string"},
		{"example.com/lib/enum", "exhaustive", "missing cases in switch of type enum.Color: enum.Green"},
	}
	c := parityCase{module: unlintedFactsModule,
		config: cfgBody("version: \"2\"\nlinters:\n  default: standard\n  enable: [exhaustive]\n")}
	root, cfg := writeModule(t, c)
	with := runHeph(t, root, cfg, c)
	for _, n := range needs {
		if !hasFinding(with, n.linter, n.text) {
			t.Errorf("with %s's facts: no %s finding %q\n%s", n.pkg, n.linter, n.text, joinFindings(with))
		}
	}
	for _, n := range needs {
		t.Run(n.pkg, func(t *testing.T) {
			stubbed := c
			stubbed.stubFacts = []string{n.pkg}
			without := runHeph(t, root, cfg, stubbed)
			if hasFinding(without, n.linter, n.text) {
				t.Errorf("%s's facts stubbed: the %s finding %q is still there", n.pkg, n.linter, n.text)
			}
		})
	}
}

// hasFinding reports whether fs holds a finding of linter whose message
// contains text.
func hasFinding(fs []parityFinding, linter, text string) bool {
	return slices.ContainsFunc(fs, func(f parityFinding) bool {
		return f.Linter == linter && strings.Contains(f.Message, text)
	})
}
