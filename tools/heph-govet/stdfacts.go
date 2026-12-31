package main

// The standard library's facts in one run (`-std-facts`).
//
// A facts-only run (`-heph-facts-only`) is one process per package, and the
// standard library is hundreds of packages under every importer. The
// `-std-facts` mode writes the facts of a whole listing of the standard
// library in one process, package by package in dependency order, so heph
// keeps one target per toolchain and platform instead of one per package.
//
// Each package's file is the one the facts-only run writes for it, byte for
// byte. Both use:
//   - the same producers (factsOnlyAnalyzers, built once);
//   - the same cfg (GoVersion is heph-govet's own, run.go factsOnlyGoVersion);
//   - the same trim (trimAnalyzer, which names the files `$GOROOT/...`);
//   - the same types and canonical facts sections (canonicalVetx).
//
// unitchecker reads every import's types from its facts file (x/tools v0.50).
// So a package needs only its sources and its imports' files in the output
// directory, and no compiled archive.
//
// unitchecker.Run exits the process. Its per-package worker, the unexported
// `run`, does not, so this file links to it (unitcheckerRun). Every
// per-package run calls it too (analyzeUnit, reproducible.go).
// TestStdFactsLinknamePin pins it.
//
//	heph-govet -std-facts [-heph-goos=<os> -heph-goarch=<arch>
//	    -heph-cgo-enabled=0|1 -heph-goexperiment=<list>] <listing.json> <outdir>
//
// The listing is the output of `go list -e -json=ImportPath,Dir,GoFiles,
// Imports,ImportMap,Error std` (or of any import-closed set of standard
// packages) under the target's GOOS/GOARCH/CGO_ENABLED/GOEXPERIMENT, run by
// the target's toolchain, with GOROOT set to the root every Dir is under. The
// facts of package <ip> are written to <outdir>/<ip>.facts.

import (
	"encoding/json"
	"errors"
	"fmt"
	"go/ast"
	"go/build"
	"go/token"
	"go/types"
	"io"
	"io/fs"
	"maps"
	"os"
	"path/filepath"
	"runtime"
	"slices"
	"strings"
	"sync"
	_ "unsafe" // go:linkname

	"golang.org/x/tools/go/analysis"
	"golang.org/x/tools/go/analysis/unitchecker"
	"golang.org/x/tools/go/packages"

	"github.com/golangci/golangci-lint/v2/pkg/goutil"
)

// unitcheckerRun is unitchecker's per-package worker (x/tools v0.50.0,
// go/analysis/unitchecker/unitchecker.go): it parses and type-checks
// cfg.GoFiles against the types in cfg.PackageVetx, runs analyzers, and writes
// cfg.VetxOutput.
//
//go:linkname unitcheckerRun golang.org/x/tools/go/analysis/unitchecker.run
func unitcheckerRun(fset *token.FileSet, cfg *unitchecker.Config, analyzers []*analysis.Analyzer) ([]unitcheckerResult, error)

// unitcheckerResult mirrors unitchecker's unexported `result`, field for field.
type unitcheckerResult struct {
	pkg         *types.Package
	files       []*ast.File
	a           *analysis.Analyzer
	diagnostics []analysis.Diagnostic
	err         error
}

// stdListed is one package of the listing.
type stdListed struct {
	ImportPath string
	Dir        string
	GoFiles    []string
	Imports    []string
	ImportMap  map[string]string
	Error      *struct{ Err string }
}

// stdUnit is a listed package the run writes facts for.
type stdUnit struct {
	stdListed
	files []string // absolute
	deps  []*stdUnit
	done  chan struct{}
	err   error // set before done is closed
}

// errStdDepFailed marks a package not run because an import failed.
var errStdDepFailed = errors.New("an import failed")

const stdFactsUsage = "usage: heph-govet -std-facts [-heph-goos=… -heph-goarch=… -heph-cgo-enabled=0|1 -heph-goexperiment=…] <listing.json> <outdir>"

// runStdFacts is the `-std-facts` mode. It exits 0 when every package's facts
// are written, 1 when a package fails to type-check or analyze (each one
// named on stderr), and 2 on a usage, listing or output-directory error.
func runStdFacts(args []string) {
	opts, rest, err := parseHephArgs(args)
	if err != nil {
		fatal(err.Error())
	}
	if opts.root != "" || opts.factsOnly || opts.runGo != "" || opts.variant != "plain" {
		fatal("-std-facts takes no -heph-root, -heph-variant, -heph-facts-only or -heph-run-go\n" + stdFactsUsage)
	}
	if len(rest) != 2 {
		fatal(stdFactsUsage)
	}
	resetEnv(opts)
	// Nothing is reported: stdout stays empty, whatever a producer prints.
	saved, err := redirectStdout()
	if err != nil {
		fatal(err.Error())
	}
	_ = saved.Close()

	units, err := readStdListing(rest[0], build.Default.GOROOT)
	if err != nil {
		fatal(err.Error())
	}
	outdir := rest[1]
	if err := emptyOutdir(outdir); err != nil {
		fatal(err.Error())
	}
	if failed := writeStdFacts(units, outdir); len(failed) > 0 {
		for _, u := range failed {
			fmt.Fprintf(os.Stderr, "heph-govet: -std-facts: %s: %v\n", u.ImportPath, u.err)
		}
		os.Exit(1)
	}
}

// readStdListing decodes the listing and returns the packages with Go files,
// each with its imports, in an order where every import comes first. A
// package with Go files and an error, an import the listing has no Go files
// for, a Dir outside goroot or an import cycle is an error.
func readStdListing(path, goroot string) ([]*stdUnit, error) {
	if !filepath.IsAbs(goroot) {
		return nil, fmt.Errorf("GOROOT %q is not an absolute path: set GOROOT to the toolchain the listing came from", goroot)
	}
	f, err := os.Open(path)
	if err != nil {
		return nil, fmt.Errorf("open listing: %w", err)
	}
	defer f.Close()
	byPath := map[string]*stdUnit{}
	var listed []*stdUnit
	dec := json.NewDecoder(f)
	for {
		var p stdListed
		if err := dec.Decode(&p); errors.Is(err, io.EOF) {
			break
		} else if err != nil {
			return nil, fmt.Errorf("decode listing %s: %w", path, err)
		}
		// unsafe is the type checker's own; a package with no Go files (all
		// excluded by build constraints, tests only) has no facts.
		if p.ImportPath == "unsafe" || len(p.GoFiles) == 0 {
			continue
		}
		if p.Error != nil {
			return nil, fmt.Errorf("listing: %s: %s", p.ImportPath, p.Error.Err)
		}
		if _, dup := byPath[p.ImportPath]; dup {
			return nil, fmt.Errorf("listing: %s is listed twice", p.ImportPath)
		}
		// Every file must be under GOROOT, which trimFileNames names
		// `$GOROOT/`: any other path would reach the facts' bytes.
		if _, ok := within(p.Dir, goroot); !ok || !filepath.IsAbs(p.Dir) {
			return nil, fmt.Errorf("listing: %s: directory %s is not under GOROOT %s", p.ImportPath, p.Dir, goroot)
		}
		u := &stdUnit{stdListed: p, done: make(chan struct{})}
		for _, name := range p.GoFiles {
			if filepath.IsAbs(name) || strings.Contains(name, "/") {
				return nil, fmt.Errorf("listing: %s: Go file %q is not a name in its directory", p.ImportPath, name)
			}
			u.files = append(u.files, filepath.Join(p.Dir, name))
		}
		byPath[p.ImportPath] = u
		listed = append(listed, u)
	}
	// No facts at all would be cached as the standard library's.
	if len(listed) == 0 {
		return nil, fmt.Errorf("listing %s has no package with Go files", path)
	}
	for _, u := range listed {
		for _, imp := range u.Imports {
			if imp == "unsafe" || imp == "C" {
				continue
			}
			dep, ok := byPath[imp]
			if !ok {
				return nil, fmt.Errorf("listing: %s imports %s, which the listing has no Go files for", u.ImportPath, imp)
			}
			u.deps = append(u.deps, dep)
		}
	}
	return stdTopoOrder(listed)
}

// stdTopoOrder orders units so every import comes before its importers,
// ties in listing order.
func stdTopoOrder(units []*stdUnit) ([]*stdUnit, error) {
	const (
		unvisited = iota
		visiting
		visited
	)
	state := make(map[*stdUnit]int, len(units))
	out := make([]*stdUnit, 0, len(units))
	var visit func(u *stdUnit) error
	visit = func(u *stdUnit) error {
		switch state[u] {
		case visited:
			return nil
		case visiting:
			return fmt.Errorf("listing: import cycle through %s", u.ImportPath)
		}
		state[u] = visiting
		for _, d := range u.deps {
			if err := visit(d); err != nil {
				return err
			}
		}
		state[u] = visited
		out = append(out, u)
		return nil
	}
	for _, u := range units {
		if err := visit(u); err != nil {
			return nil, err
		}
	}
	return out, nil
}

// emptyOutdir creates dir, or checks that it is an empty directory. Otherwise
// a file left from another run would be shipped with the files of this one.
func emptyOutdir(dir string) error {
	entries, err := os.ReadDir(dir)
	if errors.Is(err, fs.ErrNotExist) {
		if err := os.MkdirAll(dir, 0o755); err != nil {
			return fmt.Errorf("create output directory: %w", err)
		}
		return nil
	}
	if err != nil {
		return fmt.Errorf("read output directory: %w", err)
	}
	if len(entries) > 0 {
		return fmt.Errorf("output directory %s is not empty", dir)
	}
	return nil
}

// stdFactsPath is where the facts of ip are written under outdir.
func stdFactsPath(outdir, ip string) string {
	return filepath.Join(outdir, filepath.FromSlash(ip)+".facts")
}

// writeStdFacts writes every unit's facts, each as soon as its imports' are
// written, at most GOMAXPROCS at a time, and returns the units that failed
// (not those skipped for a failed import), in import path order.
func writeStdFacts(units []*stdUnit, outdir string) []*stdUnit {
	// The producers are built once, because silence wraps each Run in place.
	// contextcheck keeps the roots of all the stub's packages and analyzes
	// each of them, as a run over one of these packages would.
	stub := make([]*packages.Package, 0, len(units))
	for _, u := range units {
		stub = append(stub, &packages.Package{ID: u.ImportPath, PkgPath: u.ImportPath, GoFiles: u.files, CompiledGoFiles: u.files})
	}
	producers, err := factsOnlyAnalyzers(unitStub{pkgs: stub}, factsOnlyGoVersion)
	if err != nil {
		fatal(err.Error())
	}
	// The standard library is type-checked at heph-govet's own Go version,
	// as runFactsOnly does for a cfg with no GoVersion.
	goVersion, err := goutil.CleanRuntimeVersion()
	if err != nil {
		fatal(err.Error())
	}
	analyzers := []*analysis.Analyzer{trimAnalyzer("", producers)}

	sem := make(chan struct{}, runtime.GOMAXPROCS(0))
	var wg sync.WaitGroup
	for _, u := range units {
		wg.Go(func() {
			defer close(u.done)
			for _, d := range u.deps {
				<-d.done
				if d.err != nil {
					u.err = errStdDepFailed
					return
				}
			}
			sem <- struct{}{}
			defer func() { <-sem }()
			u.err = writeStdUnitFacts(u, outdir, goVersion, analyzers)
		})
	}
	wg.Wait()

	var failed []*stdUnit
	for _, u := range units {
		if u.err != nil && !errors.Is(u.err, errStdDepFailed) {
			failed = append(failed, u)
		}
	}
	slices.SortFunc(failed, func(a, b *stdUnit) int { return strings.Compare(a.ImportPath, b.ImportPath) })
	return failed
}

// writeStdUnitFacts writes u's facts file, in canonical form, from u's
// sources and its imports' facts files.
func writeStdUnitFacts(u *stdUnit, outdir, goVersion string, analyzers []*analysis.Analyzer) error {
	importMap := map[string]string{"unsafe": "unsafe"}
	vetx := make(map[string]string, len(u.deps))
	for _, d := range u.deps {
		importMap[d.ImportPath] = d.ImportPath
		vetx[d.ImportPath] = stdFactsPath(outdir, d.ImportPath)
	}
	maps.Copy(importMap, u.ImportMap)
	out := stdFactsPath(outdir, u.ImportPath)
	if err := os.MkdirAll(filepath.Dir(out), 0o755); err != nil {
		return fmt.Errorf("create facts directory: %w", err)
	}
	cfg := &unitchecker.Config{
		ID:          u.ImportPath,
		Compiler:    "gc",
		Dir:         u.Dir,
		ImportPath:  u.ImportPath,
		GoVersion:   goVersion,
		GoFiles:     u.files,
		ImportMap:   importMap,
		PackageVetx: vetx,
		VetxOutput:  out,
	}
	fset := token.NewFileSet()
	results, err := unitcheckerRun(fset, cfg, analyzers)
	if err != nil {
		return err
	}
	for _, r := range results {
		if r.err != nil {
			return fmt.Errorf("%s: %w", r.a.Name, r.err)
		}
	}
	if err := writeCanonicalVetx(out, out, fset, analyzedPackage(results)); err != nil {
		// What is there is unitchecker's own file, with its types section.
		_ = os.Remove(out)
		return err
	}
	return nil
}
