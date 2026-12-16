package main

// Reproducible facts files.
//
// heph caches each lint target's facts file (cfg.VetxOutput) and keys the
// package's dependents on its bytes, so the same inputs must write the same
// bytes, on any run and in any sandbox (.claude/architecture.md). unitchecker's
// file breaks that twice:
//
//   - The types section records the position of every exported object with
//     the name of its source file: the absolute path the cfg gave, inside the
//     sandbox. trimFileNames renames this package's files to their path
//     relative to -heph-root (or under $GOROOT) once every analyzer has run,
//     before unitchecker exports the types, so only the export sees the new
//     names: the lint report, built earlier, keeps the real paths.
//   - The facts section is gob, which writes a map's entries in map iteration
//     order. unitchecker writes the file and exits in one call
//     (unitchecker.Main), leaving no point in the process to rewrite it, so
//     heph-govet runs itself as a child that writes the facts file aside
//     (rawVetxEnv), then puts its facts in canonical order (gobcanon.go) and
//     writes cfg.VetxOutput. The child is the whole run; the parent only waits
//     for it and rewrites the file.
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
	"go/token"
	"io"
	"io/fs"
	"os"
	"os/exec"
	"os/signal"
	"path/filepath"
	"reflect"
	"slices"
	"strings"
	"syscall"

	"golang.org/x/tools/go/analysis"
)

// rawVetxEnv carries, to the child heph-govet, the path its unitchecker writes
// the facts file to instead of cfg.VetxOutput. Its presence marks the child.
const rawVetxEnv = "HEPH_GOVET_RAW_VETX"

// runForCanonicalFacts runs heph-govet as a child when the cfg asks for a facts
// file, then writes that file in canonical form. It returns the exit code for
// the process, and false when there is nothing to rewrite (in the child, or
// no VetxOutput), for the caller to do the run itself. A cfg it cannot read is
// left for the run to report.
func runForCanonicalFacts(args []string) (int, bool) {
	if os.Getenv(rawVetxEnv) != "" || len(args) == 0 || !strings.HasSuffix(args[len(args)-1], ".cfg") {
		return 0, false
	}
	cfgPath := args[len(args)-1]
	unit, err := readUnitConfig(cfgPath)
	if err != nil || unit.VetxOutput == "" {
		return 0, false
	}
	dir := filepath.Join(filepath.Dir(cfgPath), synthDir)
	if err := os.MkdirAll(dir, 0o755); err != nil {
		fatal(fmt.Sprintf("create %s: %v", dir, err))
	}
	raw := filepath.Join(dir, "raw.vetx")
	if err := os.Remove(raw); err != nil && !errors.Is(err, fs.ErrNotExist) {
		fatal(fmt.Sprintf("remove stale %s: %v", raw, err))
	}

	self, err := os.Executable()
	if err != nil {
		fatal(fmt.Sprintf("locate heph-govet to run it: %v", err))
	}
	cmd := exec.Command(self, os.Args[1:]...)
	cmd.Env = append(os.Environ(), rawVetxEnv+"="+raw)
	cmd.Stdin, cmd.Stdout, cmd.Stderr = os.Stdin, os.Stdout, os.Stderr
	sigs := make(chan os.Signal, 1)
	signal.Notify(sigs, syscall.SIGINT, syscall.SIGTERM, syscall.SIGHUP, syscall.SIGQUIT)
	if err := cmd.Start(); err != nil {
		fatal(fmt.Sprintf("run heph-govet: %v", err))
	}
	go func() {
		for s := range sigs {
			_ = cmd.Process.Signal(s)
		}
	}()
	err = cmd.Wait()
	signal.Stop(sigs)
	code := 0
	if err != nil {
		var ee *exec.ExitError
		if !errors.As(err, &ee) {
			fatal(fmt.Sprintf("run heph-govet: %v", err))
		}
		code = ee.ExitCode()
		if ws, ok := ee.Sys().(syscall.WaitStatus); ok && ws.Signaled() {
			code = 128 + int(ws.Signal())
		}
	}

	data, err := os.ReadFile(raw)
	if errors.Is(err, fs.ErrNotExist) {
		return code, true // no facts written: the child failed, and said why
	}
	if err != nil {
		fatal(fmt.Sprintf("read facts file: %v", err))
	}
	if err := canonicalVetx(data); err != nil {
		fatal(fmt.Sprintf("canonicalize facts file %s: %v", raw, err))
	}
	if err := os.WriteFile(unit.VetxOutput, data, 0o666); err != nil {
		fatal(fmt.Sprintf("write facts file: %v", err))
	}
	if err := os.Remove(raw); err != nil {
		fatal(fmt.Sprintf("remove %s: %v", raw, err))
	}
	return code, true
}

// canonicalVetx puts the facts section of a vetx file (vetx.go's layout) in
// canonical order, in place.
func canonicalVetx(data []byte) error {
	if len(data) < 12 || string(data[:4]) != vetxMagic {
		return errors.New("not a vetx file")
	}
	typesLen := uint64(binary.LittleEndian.Uint32(data[4:8]))
	factsLen := uint64(binary.LittleEndian.Uint32(data[8:12]))
	if 12+typesLen+factsLen != uint64(len(data)) {
		return fmt.Errorf("vetx header claims 12+%d+%d bytes, file has %d", typesLen, factsLen, len(data))
	}
	return canonicalGob(data[12+typesLen:])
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
// included, each name trimmed the same way), so the export data unitchecker
// writes next carries no sandbox path. Lines and columns are unchanged. It
// must run after every analyzer: a diagnostic's position is reported with the
// name its file has then.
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
