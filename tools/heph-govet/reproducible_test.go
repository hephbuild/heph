package main

import (
	"bytes"
	"encoding"
	"encoding/gob"
	"encoding/json"
	"errors"
	"go/ast"
	"go/build"
	"go/parser"
	"go/token"
	"go/types"
	"io/fs"
	"os"
	"os/exec"
	"path/filepath"
	"reflect"
	"strconv"
	"strings"
	"testing"

	"golang.org/x/tools/go/analysis"
)

// nestedGobPayloads are the types a fact may hold that gob encodes as bytes,
// by reflect type: the name gob sends for them (one of nestedGobTypes) and
// the field their GobEncode encodes, so the guard checks that payload too.
var nestedGobPayloads = map[string]struct{ gobName, field string }{
	"*inline.Callee": {"", "impl"},
}

// deterministicEncoders are the types a fact may hold whose own GobEncode is
// deterministic, reviewed by hand, by reflect type, with the reason. One whose
// gob name is in nestedGobTypes is walked as gob too, which gobWireName shows
// it parses as.
var deterministicEncoders = map[string]string{
	"inline.shadowMap": "GobEncode sorts its entries by key (x/tools internal/refactor/inline/callee.go)",
}

// TestFactTypesHaveCanonicalGob guards canonicalGob's assumptions over every
// fact type any golangci-lint linter can write: no interface anywhere in a
// fact (an interface's type definitions travel inline, so a map holding one
// cannot be reordered, and canonicalGob is only tested without), and no bytes
// it cannot see into (a GobEncoder, BinaryMarshaler or TextMarshaler) unless
// it is one of nestedGobTypes, whose payload is gob and checked the same way.
// A golangci-lint bump that adds such a fact fails here, not as facts bytes
// that move on every run.
func TestFactTypesHaveCanonicalGob(t *testing.T) {
	cfg, err := producerConfig(factsOnlyGoVersion)
	if err != nil {
		t.Fatal(err)
	}
	pls, err := producerLinters(cfg, "")
	if err != nil {
		t.Fatal(err)
	}
	seenA := map[*analysis.Analyzer]bool{}
	var facts []reflect.Type
	var walkA func(a *analysis.Analyzer)
	walkA = func(a *analysis.Analyzer) {
		if seenA[a] {
			return
		}
		seenA[a] = true
		for _, f := range a.FactTypes {
			facts = append(facts, reflect.TypeOf(f))
		}
		for _, r := range a.Requires {
			walkA(r)
		}
	}
	for _, pl := range pls {
		for _, a := range pl.linter.analyzers {
			walkA(a)
		}
	}
	if len(facts) < 10 {
		t.Fatalf("only %d fact types: the producer build changed", len(facts))
	}

	maps, nested := 0, map[string]bool{}
	seen := map[reflect.Type]bool{}
	var walk func(ty reflect.Type, path string)
	walk = func(ty reflect.Type, path string) {
		if seen[ty] {
			return
		}
		seen[ty] = true
		if encodesItself(ty) {
			name := gobWireName(t, ty)
			if _, ok := deterministicEncoders[ty.String()]; ok {
				return
			}
			known, ok := nestedGobPayloads[ty.String()]
			if !ok || known.gobName != name || !nestedGobTypes[name] {
				t.Errorf("%s (%s, gob name %q) encodes itself as bytes canonicalGob cannot order: review it, and add it to nestedGobTypes and nestedGobPayloads if its payload is gob", path, ty, name)
				return
			}
			nested[name] = true
			field := known.field
			base := ty
			for base.Kind() == reflect.Pointer {
				base = base.Elem()
			}
			f, ok := base.FieldByName(field)
			if !ok {
				t.Errorf("%s (%s) has no field %s: its GobEncode changed", path, ty, field)
				return
			}
			walk(f.Type, path+"."+field)
			return
		}
		switch ty.Kind() {
		case reflect.Interface:
			t.Errorf("%s is an interface (%s): canonicalGob does not order a fact that holds one", path, ty)
		case reflect.Map:
			maps++
			walk(ty.Key(), path+"{key}")
			walk(ty.Elem(), path+"{elem}")
		case reflect.Pointer, reflect.Slice, reflect.Array:
			walk(ty.Elem(), path+"[]")
		case reflect.Struct:
			for i := range ty.NumField() {
				f := ty.Field(i)
				if f.IsExported() && f.Type.Kind() != reflect.Chan && f.Type.Kind() != reflect.Func {
					walk(f.Type, path+"."+f.Name)
				}
			}
		}
	}
	for _, ft := range facts {
		walk(ft, ft.String())
	}
	if maps == 0 {
		t.Error("no fact holds a map: the guard checks nothing")
	}
	for name := range nestedGobTypes {
		if !nested[name] {
			t.Errorf("nestedGobTypes lists %s, which no fact holds", name)
		}
	}
}

// encodesItself is gob's test for a type it encodes as opaque bytes.
func encodesItself(ty reflect.Type) bool {
	for _, i := range []reflect.Type{reflect.TypeFor[gob.GobEncoder](), reflect.TypeFor[encoding.BinaryMarshaler](), reflect.TypeFor[encoding.TextMarshaler]()} {
		if ty.Implements(i) || (ty.Kind() != reflect.Pointer && reflect.PointerTo(ty).Implements(i)) {
			return true
		}
	}
	return false
}

// gobWireName is the name gob sends in ty's definition, read back with
// gobCanon from the encoding of a struct holding a ty.
func gobWireName(t *testing.T, ty reflect.Type) string {
	t.Helper()
	holder := reflect.New(reflect.StructOf([]reflect.StructField{{Name: "X", Type: ty}})).Elem()
	if ty.Kind() == reflect.Pointer {
		holder.Field(0).Set(reflect.New(ty.Elem()))
	}
	var buf bytes.Buffer
	if err := gob.NewEncoder(&buf).Encode(holder.Addr().Interface()); err != nil {
		t.Fatalf("encode a %s: %v", ty, err)
	}
	c := newGobCanon(buf.Bytes())
	if err := c.stream(); err != nil {
		t.Fatalf("walk the encoding of a %s: %v", ty, err)
	}
	for _, w := range c.types {
		if w.kind == gobEncoded {
			return w.name
		}
	}
	t.Fatalf("gob did not encode %s as bytes", ty)
	return ""
}

// TestStdFactsDeterministicBytes: a standard-library package with enums
// (go/token) gets the same facts bytes from two runs in two directories, and
// they name its files under $GOROOT, not where GOROOT is.
func TestStdFactsDeterministicBytes(t *testing.T) {
	cmd := exec.Command("go", "list", "-export", "-deps", "-json=ImportPath,Dir,Export,GoFiles,CompiledGoFiles,Imports,ImportMap,Standard", "go/token")
	cmd.Env = goEnv()
	out, err := cmd.Output()
	if err != nil {
		t.Fatalf("go list: %v", err)
	}
	exports := map[string]string{}
	var target *listedPackage
	for dec := json.NewDecoder(bytes.NewReader(out)); dec.More(); {
		p := new(listedPackage)
		if err := dec.Decode(p); err != nil {
			t.Fatal(err)
		}
		exports[p.ImportPath] = p.Export
		if p.ImportPath == "go/token" {
			target = p
		}
	}
	self, err := os.Executable()
	if err != nil {
		t.Fatal(err)
	}
	var runs [][]byte
	for range 2 {
		path, err := runFactsOnlyUnit(self, target, exports, nil, filepath.Join(t.TempDir(), "unit"))
		if err != nil {
			t.Fatal(err)
		}
		runs = append(runs, readFile(t, path))
		if len(runs) == 1 && len(decodeFacts(t, path)) == 0 {
			t.Fatal("go/token has no facts: the test means nothing")
		}
	}
	if !bytes.Equal(runs[0], runs[1]) {
		t.Error("two runs wrote different bytes")
	}
	if goroot := build.Default.GOROOT; bytes.Contains(runs[0], []byte(goroot)) {
		t.Errorf("the facts file names GOROOT (%s)", goroot)
	}
	if !bytes.Contains(runs[0], []byte("$GOROOT/src/go/token/")) {
		t.Error("the facts file does not name go/token's files under $GOROOT")
	}
}

// TestTrimFileNamesKeepsLineDirectives: renaming keeps every line and column,
// a line directive's included, and trims the names the directives give.
func TestTrimFileNamesKeepsLineDirectives(t *testing.T) {
	root := t.TempDir()
	name := filepath.Join(root, "d", "gen.go")
	src := "package d\n\n//line gen.y:10\nvar A = 1\n\nvar B = /*line other.y:40:7*/ 2\n//line /abs/x.y:3:1\nvar C = 3\n"
	if err := os.MkdirAll(filepath.Dir(name), 0o755); err != nil {
		t.Fatal(err)
	}
	fset := token.NewFileSet()
	f, err := parser.ParseFile(fset, name, src, parser.ParseComments)
	if err != nil {
		t.Fatal(err)
	}
	old := fset.File(f.FileStart)
	want := make([]token.Position, len(src)+1)
	for off := range want {
		want[off] = old.PositionFor(old.Pos(off), true)
	}
	if err := trimFileNames(fset, []*ast.File{f}, root); err != nil {
		t.Fatal(err)
	}
	for off, w := range want {
		got := fset.PositionFor(old.Pos(off), true)
		w.Filename = strings.TrimPrefix(w.Filename, root+string(filepath.Separator))
		if got != w {
			t.Fatalf("offset %d: %s, want %s", off, got, w)
		}
	}
	for _, n := range []string{"d/gen.go", "d/gen.y", "d/other.y", "/abs/x.y"} {
		found := false
		for off := range want {
			if fset.PositionFor(old.Pos(off), true).Filename == n {
				found = true
				break
			}
		}
		if !found {
			t.Errorf("no position names %s", n)
		}
	}
}

// TestFailedRunWritesNoFacts: a run that fails (a type error, which fails the
// whole unit, or an analyzer error, which unitchecker reports after it has
// written the facts) exits non-zero and leaves no facts file, neither at
// VetxOutput nor aside: heph would cache a facts file a failed run wrote.
func TestFailedRunWritesNoFacts(t *testing.T) {
	typeError := map[string]string{"p.go": "package p\n\nvar X int = \"s\"\n"}
	for _, c := range []struct {
		name string
		u    unit
	}{
		{"type error", unit{importPath: "example.com/p", module: "example.com/p", files: typeError, config: linterConfig("", "govet")}},
		{"type error, facts only", unit{importPath: "example.com/p", module: "example.com/p", files: typeError, args: []string{"-heph-facts-only=1"}}},
		// asmdecl fails reading an assembly file that is gone
		// (TestAnalyzerErrorWritesNoReport).
		{"analyzer error", unit{importPath: "example.com/p", module: "example.com/p",
			files: map[string]string{"p.go": "package p\n"}, nonGo: []string{"gone_amd64.s"},
			config: linterConfig("", "govet")}},
	} {
		t.Run(c.name, func(t *testing.T) {
			r := lintUnit(t, c.u)
			if r.code != 1 || r.stdout != "" {
				t.Fatalf("exit %d, stdout %q; want exit 1 and no report\nstderr:\n%s", r.code, r.stdout, r.stderr)
			}
			if _, err := os.Stat(r.vetxOut); !errors.Is(err, fs.ErrNotExist) {
				t.Errorf("a failed run left a facts file at %s (stat: %v)", r.vetxOut, err)
			}
			aside := filepath.Join(filepath.Dir(r.cfgPath), synthDir)
			entries, _ := os.ReadDir(aside)
			for _, e := range entries {
				if strings.HasSuffix(e.Name(), ".vetx") && !isSynthTypesVetx(e.Name()) {
					t.Errorf("a failed run left %s in %s", e.Name(), aside)
				}
			}
		})
	}
}

// TestNoResultKeepsNoTypes: a run with no result has no package to export, and
// its facts file is refused rather than kept with unitchecker's own types.
func TestNoResultKeepsNoTypes(t *testing.T) {
	fset := token.NewFileSet()
	pkg := types.NewPackage("example.com/p", "p")
	raw, err := encodeVetx(fset, pkg, nil)
	if err != nil {
		t.Fatal(err)
	}
	if got, err := canonicalVetx(raw, fset, analyzedPackage(nil)); err == nil {
		t.Errorf("a run with no result gives a %d-byte facts file", len(got))
	}
	got, err := canonicalVetx(raw, fset, analyzedPackage([]unitcheckerResult{{pkg: pkg}}))
	if err != nil || !bytes.Equal(got, raw) {
		t.Errorf("a run with one gives %q (error %v), want %q", got, err, raw)
	}
}

// isSynthTypesVetx is a types-only vetx file withVetxForEveryImport writes
// for an import with no facts (<n>.vetx), not a facts file.
func isSynthTypesVetx(name string) bool {
	_, err := strconv.Atoi(strings.TrimSuffix(name, ".vetx"))
	return err == nil
}
