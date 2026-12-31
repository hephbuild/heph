package main

// Reproducible facts files, with the right types: unitchecker's own types
// section is replaced too (canonicalVetx; internal/iexport says why).
//
// heph caches each lint target's facts file (cfg.VetxOutput) and keys the
// package's dependents on its bytes, so the same inputs must write the same
// bytes, on any run and in any sandbox (.claude/architecture.md). unitchecker's
// file breaks that in three ways:
//
//   - The types section records the position of every exported object with
//     the name of its source file: the absolute path the cfg gave, inside the
//     sandbox. trimFileNames renames this package's files to their path
//     relative to -heph-root (or under $GOROOT) once every analyzer has run,
//     before the types are exported (canonicalVetx). So only the export sees
//     the new names. The lint report, built earlier, keeps the real paths.
//   - The facts section is gob, which writes a map's entries in map iteration
//     order. unitchecker.Main writes the file and exits in one call, so
//     heph-govet does not call it: analyzeUnit runs unitchecker's per-package
//     worker (unitcheckerRun, as `-std-facts` does) with the facts file aside,
//     puts its facts in canonical order (gobcanon.go) and writes
//     cfg.VetxOutput, only when the run succeeded.
//   - Gob numbers a type the first time any encoder in the process sends it,
//     and writes that id into the stream. A process that writes one facts
//     file numbers its types in the order that file holds them; one that
//     writes many (`-std-facts`, stdfacts.go) in the order its packages
//     happen to finish. fixGobTypeIDs numbers every type a fact can send
//     before any facts are written, in the producers' order, so the ids are
//     the same in every run.

import (
	"encoding/binary"
	"encoding/gob"
	"errors"
	"fmt"
	"go/ast"
	"go/build"
	"go/scanner"
	"go/token"
	"go/types"
	"io"
	"io/fs"
	"log"
	"os"
	"path/filepath"
	"reflect"
	"slices"
	"strings"

	"golang.org/x/tools/go/analysis"
	"golang.org/x/tools/go/analysis/unitchecker"
)

// analyzeUnit is unitchecker.Main(analyzers...) over cfg, the cfg read from
// cfgPath, in this process, and returns the exit code Main would exit with: 1
// for a package that fails to load or type-check, an analyzer that fails, or
// a diagnostic a root analyzer reports, else 0. heph-govet passes unitchecker
// no flags, so Main's flag handling is left out.
//
// The facts file is written aside, beside the cfg, and only a successful
// run's reaches cfg.VetxOutput, in canonical form (canonicalVetx): a run that
// fails leaves no facts file for heph to cache (unitchecker writes it even
// when an analyzer failed).
func analyzeUnit(cfgPath string, cfg *unitchecker.Config, analyzers ...*analysis.Analyzer) int {
	// What Main sets: a log line from unitchecker or an analyzer is
	// "heph-govet: <message>", with no timestamp.
	log.SetFlags(0)
	log.SetPrefix(filepath.Base(os.Args[0]) + ": ")
	if err := analysis.Validate(analyzers); err != nil {
		fatal(err.Error())
	}
	fset := token.NewFileSet()
	out := cfg.VetxOutput
	if out == "" {
		_, code := unitcheckerExit(fset, cfg, analyzers)
		return code
	}
	dir := filepath.Join(filepath.Dir(cfgPath), synthDir)
	if err := os.MkdirAll(dir, 0o755); err != nil {
		fatal(fmt.Sprintf("create %s: %v", dir, err))
	}
	raw := filepath.Join(dir, "raw.vetx")
	if err := os.Remove(raw); err != nil && !errors.Is(err, fs.ErrNotExist) {
		fatal(fmt.Sprintf("remove stale %s: %v", raw, err))
	}
	cfg.VetxOutput = raw
	pkg, code := unitcheckerExit(fset, cfg, analyzers)
	if code == 0 {
		if err := writeCanonicalVetx(raw, out, fset, pkg); err != nil {
			// The exit code already fails the target; out must not hold an
			// earlier file either (see below).
			_ = os.Remove(out)
			fatal(err.Error())
		}
	} else if err := os.Remove(out); err != nil && !errors.Is(err, fs.ErrNotExist) {
		// Only after the run: out can be where an import's facts are staged
		// (an external test package's VetxOutput is the facts path of the
		// package it tests), which unitchecker reads during the run.
		fatal(fmt.Sprintf("remove facts file %s: %v", out, err))
	}
	if err := os.Remove(raw); err != nil && !errors.Is(err, fs.ErrNotExist) {
		fatal(fmt.Sprintf("remove %s: %v", raw, err))
	}
	return code
}

// unitcheckerExit is unitchecker.Run's analysis and exit code, without the
// exit: unitcheckerRun over fset, then the errors and diagnostics Run prints
// (plain text, heph-govet passes no -json), each making the code 1. The
// package is the one the run type-checked (analyzedPackage), nil if it failed
// to load.
func unitcheckerExit(fset *token.FileSet, cfg *unitchecker.Config, analyzers []*analysis.Analyzer) (*types.Package, int) {
	if len(cfg.GoFiles) == 0 {
		// The go command disallows packages with no files (Run's readConfig).
		log.Printf("package has no files: %s", cfg.ImportPath)
		return nil, 1
	}
	results, err := unitcheckerRun(fset, cfg, analyzers)
	if err != nil {
		if cfg.VetxOnly {
			return nil, 1
		}
		// Known diagnostic error types print without the log prefix
		// (go.dev/issue/34142).
		switch err.(type) {
		case types.Error, *scanner.Error, scanner.ErrorList:
			fmt.Fprintln(os.Stderr, err)
		default:
			log.Print(err)
		}
		return nil, 1
	}
	pkg := analyzedPackage(results)
	// In VetxOnly mode the analysis is run only for facts.
	if cfg.VetxOnly {
		return pkg, 0
	}
	code := 0
	for _, r := range results {
		if r.err != nil {
			log.Println(r.err)
			code = 1
		}
	}
	for _, r := range results {
		for _, d := range r.diagnostics {
			fmt.Fprintf(os.Stderr, "%s: %s\n", fset.Position(d.Pos), d.Message)
			code = 1
		}
	}
	return pkg, code
}

// analyzedPackage is the package a run type-checked, nil if it has no result:
// unitchecker returns the package with each root analyzer's result only.
func analyzedPackage(results []unitcheckerResult) *types.Package {
	if len(results) == 0 {
		return nil
	}
	return results[0].pkg
}

// writeCanonicalVetx writes the facts file to keep at out: canonicalVetx of the
// one unitchecker wrote at raw, which may be out itself.
func writeCanonicalVetx(raw, out string, fset *token.FileSet, pkg *types.Package) error {
	data, err := os.ReadFile(raw)
	if err != nil {
		return fmt.Errorf("read facts file: %w", err)
	}
	data, err = canonicalVetx(data, fset, pkg)
	if err != nil {
		return fmt.Errorf("canonicalize facts file %s: %w", raw, err)
	}
	if err := os.WriteFile(out, data, 0o666); err != nil {
		return fmt.Errorf("write facts file: %w", err)
	}
	return nil
}

// canonicalVetx returns the facts file to keep for raw, the one unitchecker
// wrote for pkg in a run over fset: raw's facts section in canonical order
// (which raw is overwritten with), and pkg's types exported again by
// encodeVetx in place of raw's. A nil pkg is an error: raw's own types section
// is never kept.
func canonicalVetx(raw []byte, fset *token.FileSet, pkg *types.Package) ([]byte, error) {
	if pkg == nil {
		return nil, errors.New("the run returned no package to export the types of")
	}
	if len(raw) < vetxHeaderLen || string(raw[:4]) != vetxMagic {
		return nil, errors.New("not a vetx file")
	}
	typesLen := uint64(binary.LittleEndian.Uint32(raw[4:8]))
	factsLen := uint64(binary.LittleEndian.Uint32(raw[8:12]))
	if vetxHeaderLen+typesLen+factsLen != uint64(len(raw)) {
		return nil, fmt.Errorf("vetx header claims %d+%d+%d bytes, file has %d", vetxHeaderLen, typesLen, factsLen, len(raw))
	}
	facts := raw[vetxHeaderLen+typesLen:]
	if err := canonicalGob(facts); err != nil {
		return nil, err
	}
	return encodeVetx(fset, pkg, facts)
}

// fixGobTypeIDs has gob number, in order, every type that encoding a value of
// one of facts can send: each type reachable through gob-encoded (exported)
// fields, and through a GobEncoder's payload, which is a gob stream of its own
// (x/tools' inline.Callee and inline.shadowMap) held in fields gob does not
// see. Encoding a zero value numbers a type and its whole field tree; a
// GobEncoder's zero value is encoded by hand too, to number its payload's
// types. An interface held anywhere in that tree is an error: the types it
// may hold are only known when one is encoded, and would be numbered then.
func fixGobTypeIDs(facts []reflect.Type) error {
	seen := map[reflect.Type]bool{}
	var visit func(t reflect.Type, path string) error
	visit = func(t reflect.Type, path string) error {
		for t.Kind() == reflect.Pointer {
			t = t.Elem()
		}
		if seen[t] {
			return nil
		}
		seen[t] = true
		switch t.Kind() {
		case reflect.Interface:
			return fmt.Errorf("fact field %s is an interface (%s): gob would number its dynamic types as a run first encodes them, and facts files would differ between runs", path, t)
		case reflect.Chan, reflect.Func, reflect.UnsafePointer:
			return nil // gob neither sends nor numbers these
		}
		zero := reflect.New(t).Interface()
		// An error (a struct with no exported field) leaves nothing a fact
		// can send: gob refuses the same value inside a fact.
		_ = gob.NewEncoder(io.Discard).Encode(zero)
		enc, nested := zero.(gob.GobEncoder)
		if nested {
			if _, err := enc.GobEncode(); err != nil {
				return fmt.Errorf("gob-encode a zero %s (%s): %w", t, path, err)
			}
		}
		switch t.Kind() {
		case reflect.Struct:
			for i := range t.NumField() {
				f := t.Field(i)
				// A GobEncoder's payload is in fields gob does not read.
				if !f.IsExported() && !nested {
					continue
				}
				if err := visit(f.Type, path+"."+f.Name); err != nil {
					return err
				}
			}
		case reflect.Slice, reflect.Array:
			return visit(t.Elem(), path+"[]")
		case reflect.Map:
			if err := visit(t.Key(), path+"[key]"); err != nil {
				return err
			}
			return visit(t.Elem(), path+"[value]")
		}
		return nil
	}
	for _, f := range facts {
		if err := visit(f, f.String()); err != nil {
			return err
		}
	}
	return nil
}

// trimAnalyzer runs after every analyzer in reqs and renames the package's
// files for the facts file's types section (trimFileNames).
func trimAnalyzer(root string, reqs []*analysis.Analyzer) *analysis.Analyzer {
	return &analysis.Analyzer{
		Name:     "heph_trimpath",
		Doc:      "names this package's files relative to the workspace in the facts file heph caches",
		Requires: reqs,
		Run: func(pass *analysis.Pass) (any, error) {
			return nil, trimFileNames(pass.Fset, pass.Files, root)
		},
	}
}

// trimFileNames replaces, in fset, the token.File of each of files with one
// whose positions name trimmedName of the file instead (line directives
// included, each name trimmed the same way), so the export data written next
// carries no sandbox path. Lines and columns are unchanged. It must run after
// every analyzer: a diagnostic's position is reported with the name its file
// has then.
func trimFileNames(fset *token.FileSet, files []*ast.File, root string) error {
	goroot := build.Default.GOROOT
	trim := func(name string) string { return trimmedName(name, root, goroot) }
	for _, f := range files {
		old := fset.File(f.FileStart)
		if old == nil {
			continue
		}
		renamed := token.NewFileSet().AddFile(trim(old.Name()), old.Base(), old.Size())
		if !renamed.SetLines(old.Lines()) {
			return fmt.Errorf("copy the lines of %s", old.Name())
		}
		// The file's own name, and every place a line directive can take
		// effect: just after the comment, or after its newline for `//line`.
		offsets := []int{0}
		for _, cg := range f.Comments {
			for _, c := range cg.List {
				if strings.HasPrefix(c.Text, "//line ") || strings.HasPrefix(c.Text, "/*line ") {
					end := old.Offset(c.End())
					offsets = append(offsets, end, end+1)
				}
			}
		}
		slices.Sort(offsets)
		offsets = slices.Compact(offsets)
		for i, off := range offsets {
			if off > old.Size() {
				offsets = offsets[:i]
				break
			}
			p := old.PositionFor(old.Pos(off), true)
			renamed.AddLineColumnInfo(off, trim(p.Filename), p.Line, p.Column)
		}
		if err := samePositions(old, renamed, offsets, trim); err != nil {
			return err
		}
		fset.RemoveFile(old)
		fset.AddExistingFiles(renamed)
	}
	return nil
}

// samePositions checks that renamed reports old's positions, file names
// trimmed, at every line start and at every line directive.
func samePositions(old, renamed *token.File, offsets []int, trim func(string) string) error {
	check := func(off int) error {
		want := old.PositionFor(old.Pos(off), true)
		want.Filename = trim(want.Filename)
		if got := renamed.PositionFor(renamed.Pos(off), true); got != want {
			return fmt.Errorf("renaming %s moves offset %d from %s to %s", old.Name(), off, want, got)
		}
		return nil
	}
	for _, off := range slices.Concat(old.Lines(), offsets, []int{old.Size()}) {
		if err := check(off); err != nil {
			return err
		}
	}
	return nil
}

// trimmedName is name relative to root, or to goroot under a literal
// "$GOROOT/", in slash form. Any other name is kept.
func trimmedName(name, root, goroot string) string {
	if !filepath.IsAbs(name) {
		return name
	}
	if rel, ok := within(name, root); ok {
		return rel
	}
	if rel, ok := within(name, goroot); ok {
		return "$GOROOT/" + rel
	}
	return name
}

// within is path relative to dir, in slash form, when path is inside dir.
func within(path, dir string) (string, bool) {
	if dir == "" {
		return "", false
	}
	rel, err := filepath.Rel(dir, path)
	if err != nil || rel == ".." || strings.HasPrefix(rel, ".."+string(filepath.Separator)) {
		return "", false
	}
	return filepath.ToSlash(rel), true
}
