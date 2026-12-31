package main

// The `-std-facts` mode (stdfacts.go): one run writes the standard library's
// facts, each package's file the one its own facts-only run writes.

import (
	"bytes"
	"encoding/json"
	"go/ast"
	"go/parser"
	"go/printer"
	"go/token"
	"io/fs"
	"os"
	"os/exec"
	"path/filepath"
	"reflect"
	"runtime"
	"runtime/debug"
	"slices"
	"strconv"
	"strings"
	"sync"
	"testing"
)

// stdFactsTarget is the platform the driver's std facts target is for in the
// tests that do not need the host's: flags to heph-govet, env to `go list`.
var (
	stdFactsFlags = []string{"-heph-goos=linux", "-heph-goarch=amd64", "-heph-cgo-enabled=0"}
	stdFactsEnv   = []string{"GOOS=linux", "GOARCH=amd64", "CGO_ENABLED=0"}
)

// stdGoroot is the toolchain's GOROOT, which the listing's directories are under.
func stdGoroot(t *testing.T) string {
	t.Helper()
	if _, err := exec.LookPath("go"); err != nil {
		t.Skip("no go on PATH")
	}
	out, err := exec.Command("go", "env", "GOROOT").Output()
	if err != nil {
		t.Fatalf("go env GOROOT: %v", err)
	}
	return strings.TrimSpace(string(out))
}

// stdListing lists the import closure of pkgs with the fields the driver asks
// `go list` for, under env, into dir/std.json.
func stdListing(t *testing.T, dir string, env []string, pkgs ...string) string {
	t.Helper()
	args := append([]string{"list", "-e", "-deps", "-json=ImportPath,Dir,GoFiles,Imports,ImportMap,Error"}, pkgs...)
	cmd := exec.Command("go", args...)
	cmd.Env = append(os.Environ(), env...)
	var stderr bytes.Buffer
	cmd.Stderr = &stderr
	out, err := cmd.Output()
	if err != nil {
		t.Fatalf("go list %v: %v\n%s", pkgs, err, stderr.String())
	}
	path := filepath.Join(dir, "std.json")
	if err := os.WriteFile(path, out, 0o644); err != nil {
		t.Fatal(err)
	}
	return path
}

// writeListing writes ps as a listing stream to path.
func writeListing(t *testing.T, path string, ps []stdListed) {
	t.Helper()
	var buf bytes.Buffer
	enc := json.NewEncoder(&buf)
	for _, p := range ps {
		if err := enc.Encode(p); err != nil {
			t.Fatal(err)
		}
	}
	if err := os.WriteFile(path, buf.Bytes(), 0o644); err != nil {
		t.Fatal(err)
	}
}

// decodeListing reads a listing stream.
func decodeListing(t *testing.T, path string) []stdListed {
	t.Helper()
	data, err := os.ReadFile(path)
	if err != nil {
		t.Fatal(err)
	}
	var out []stdListed
	dec := json.NewDecoder(bytes.NewReader(data))
	for dec.More() {
		var p stdListed
		if err := dec.Decode(&p); err != nil {
			t.Fatal(err)
		}
		out = append(out, p)
	}
	return out
}

type stdFactsResult struct {
	code           int
	stdout, stderr string
}

// runStdFactsMode runs `heph-govet -std-facts args…` with exactly env (plus
// the re-exec marker).
func runStdFactsMode(t *testing.T, env []string, args ...string) stdFactsResult {
	t.Helper()
	self, err := os.Executable()
	if err != nil {
		t.Fatal(err)
	}
	cmd := exec.Command(self, append([]string{"-std-facts"}, args...)...)
	cmd.Env = append(slices.Clone(env), reexecEnv+"=1")
	var stdout, stderr bytes.Buffer
	cmd.Stdout, cmd.Stderr = &stdout, &stderr
	var res stdFactsResult
	if err := cmd.Run(); err != nil {
		ee, ok := err.(*exec.ExitError)
		if !ok {
			t.Fatalf("run heph-govet -std-facts: %v", err)
		}
		res.code = ee.ExitCode()
	}
	res.stdout, res.stderr = stdout.String(), stderr.String()
	return res
}

// mustStdFacts runs the mode and requires a clean exit with nothing on stdout.
func mustStdFacts(t *testing.T, env []string, args ...string) {
	t.Helper()
	r := runStdFactsMode(t, env, args...)
	if r.code != 0 || r.stdout != "" {
		t.Fatalf("heph-govet -std-facts: exit %d, stdout %q\nstderr:\n%s", r.code, r.stdout, r.stderr)
	}
}

// factsFiles maps each file under dir, relative, to its bytes.
func factsFiles(t *testing.T, dir string) map[string][]byte {
	t.Helper()
	out := map[string][]byte{}
	err := filepath.WalkDir(dir, func(path string, d fs.DirEntry, err error) error {
		if err != nil || d.IsDir() {
			return err
		}
		data, err := os.ReadFile(path)
		if err != nil {
			return err
		}
		rel, err := filepath.Rel(dir, path)
		out[filepath.ToSlash(rel)] = data
		return err
	})
	if err != nil {
		t.Fatal(err)
	}
	return out
}

// firstDiff describes where a and b first differ.
func firstDiff(a, b []byte) string {
	i := 0
	for i < len(a) && i < len(b) && a[i] == b[i] {
		i++
	}
	from := max(i-24, 0)
	return strconv.Quote(string(a[from:min(i+24, len(a))])) + " vs " + strconv.Quote(string(b[from:min(i+24, len(b))])) +
		" at byte " + strconv.Itoa(i) + " of " + strconv.Itoa(len(a)) + " and " + strconv.Itoa(len(b))
}

// noPaths fails when a facts file holds any of paths.
func noPaths(t *testing.T, files map[string][]byte, paths ...string) {
	t.Helper()
	for name, data := range files {
		for _, p := range paths {
			if bytes.Contains(data, []byte(p)) {
				t.Errorf("%s holds the path %s", name, p)
			}
		}
	}
}

// TestStdFactsMatchPerPackageFacts: every file the mode writes is, byte for
// byte, the one the per-package facts-only run writes from the same sources
// and its imports' per-package files. The sample has assembly packages
// (runtime, math), a cgo-off variant (os/user under CGO_ENABLED=0) and a
// vendored package reached through an ImportMap.
func TestStdFactsMatchPerPackageFacts(t *testing.T) {
	goroot := stdGoroot(t)
	dir := t.TempDir()
	listing := stdListing(t, dir, stdFactsEnv, "io/ioutil", "go/token", "math", "os/user", "vendor/golang.org/x/net/idna")
	out := filepath.Join(dir, "std-facts")
	env := append(os.Environ(), "GOROOT="+goroot)
	mustStdFacts(t, env, slices.Concat(stdFactsFlags, []string{listing, out})...)

	units, err := readStdListing(listing, goroot)
	if err != nil {
		t.Fatal(err)
	}
	var paths []string
	for _, u := range units {
		paths = append(paths, u.ImportPath)
	}
	for _, want := range []string{"math", "os/user", "vendor/golang.org/x/net/idna", "vendor/golang.org/x/text/unicode/norm"} {
		if !slices.Contains(paths, want) {
			t.Fatalf("the sample has no %s: %v", want, paths)
		}
	}
	if u := units[slices.Index(paths, "vendor/golang.org/x/net/idna")]; len(u.ImportMap) == 0 {
		t.Fatal("vendor/golang.org/x/net/idna has no ImportMap: the sample does not cover vendored imports")
	}

	self, err := os.Executable()
	if err != nil {
		t.Fatal(err)
	}
	var (
		mu     sync.Mutex
		perPkg = map[string]string{}
		done   = map[*stdUnit]chan struct{}{}
		sem    = make(chan struct{}, runtime.GOMAXPROCS(0))
		wg     sync.WaitGroup
	)
	for _, u := range units {
		done[u] = make(chan struct{})
	}
	for i, u := range units {
		wg.Go(func() {
			defer close(done[u])
			vetx := map[string]string{}
			for _, d := range u.deps {
				<-done[d]
				mu.Lock()
				v, ok := perPkg[d.ImportPath]
				mu.Unlock()
				if !ok {
					return // the import failed, and said so
				}
				vetx[d.ImportPath] = v
			}
			sem <- struct{}{}
			defer func() { <-sem }()
			base := filepath.Join(dir, "per-package", strconv.Itoa(i))
			if err := os.MkdirAll(base, 0o755); err != nil {
				t.Error(err)
				return
			}
			p := &listedPackage{ImportPath: u.ImportPath, Dir: u.Dir, GoFiles: u.GoFiles, Imports: u.Imports, ImportMap: u.ImportMap}
			path, err := runFactsOnlyUnit(self, p, nil, vetx, filepath.Join(base, "unit"), stdFactsFlags...)
			if err != nil {
				t.Error(err)
				return
			}
			mu.Lock()
			perPkg[u.ImportPath] = path
			mu.Unlock()
		})
	}
	wg.Wait()
	if t.Failed() {
		return
	}

	got := factsFiles(t, out)
	if len(got) != len(units) {
		t.Errorf("-std-facts wrote %d files for %d packages", len(got), len(units))
	}
	for _, u := range units {
		want := readFile(t, perPkg[u.ImportPath])
		if mine := got[u.ImportPath+".facts"]; !bytes.Equal(mine, want) {
			t.Errorf("%s: -std-facts and the facts-only run differ: %s", u.ImportPath, firstDiff(mine, want))
		}
	}
	noPaths(t, got, goroot, out)
}

// TestStdFactsSameBytesAcrossDirs: the bytes do not depend on where the
// toolchain or the output directory is.
func TestStdFactsSameBytesAcrossDirs(t *testing.T) {
	goroot := stdGoroot(t)
	dir := t.TempDir()
	listing := stdListing(t, dir, stdFactsEnv, "io/ioutil", "go/token")
	outA := filepath.Join(dir, "a", "std-facts")
	mustStdFacts(t, append(os.Environ(), "GOROOT="+goroot), slices.Concat(stdFactsFlags, []string{listing, outA})...)

	// The same sources under another GOROOT.
	other := t.TempDir()
	copied := filepath.Join(other, "go")
	ps := decodeListing(t, listing)
	for i, p := range ps {
		rel, ok := within(p.Dir, goroot)
		if !ok {
			t.Fatalf("%s is not under GOROOT %s", p.Dir, goroot)
		}
		ps[i].Dir = filepath.Join(copied, filepath.FromSlash(rel))
		if err := os.MkdirAll(ps[i].Dir, 0o755); err != nil {
			t.Fatal(err)
		}
		for _, f := range p.GoFiles {
			if err := os.WriteFile(filepath.Join(ps[i].Dir, f), readFile(t, filepath.Join(p.Dir, f)), 0o644); err != nil {
				t.Fatal(err)
			}
		}
	}
	listingB := filepath.Join(other, "std.json")
	writeListing(t, listingB, ps)
	outB := filepath.Join(other, "elsewhere", "out")
	// One package at a time: the packages finish in another order.
	mustStdFacts(t, append(os.Environ(), "GOROOT="+copied, "GOMAXPROCS=1"), slices.Concat(stdFactsFlags, []string{listingB, outB})...)

	a, b := factsFiles(t, outA), factsFiles(t, outB)
	if len(a) == 0 || !reflect.DeepEqual(a, b) {
		t.Errorf("the facts differ across GOROOT and output directories (%d and %d files)", len(a), len(b))
	}
	noPaths(t, a, goroot, outA, dir)
	noPaths(t, b, copied, outB, other)
}

// TestStdFactsWholeStd: the whole standard library for linux/amd64, as the
// driver lists it, is written, and the same bytes whatever order its packages
// finish in (gob's type ids, fixGobTypeIDs).
func TestStdFactsWholeStd(t *testing.T) {
	skipUnderRace(t)
	goroot := stdGoroot(t)
	dir := t.TempDir()
	cmd := exec.Command("go", "list", "-e", "-json=ImportPath,Dir,GoFiles,Imports,ImportMap,Error", "std")
	cmd.Env = append(os.Environ(), stdFactsEnv...)
	data, err := cmd.Output()
	if err != nil {
		t.Fatalf("go list std: %v", err)
	}
	listing := filepath.Join(dir, "std.json")
	if err := os.WriteFile(listing, data, 0o644); err != nil {
		t.Fatal(err)
	}
	units, err := readStdListing(listing, goroot)
	if err != nil {
		t.Fatal(err)
	}
	outA, outB := filepath.Join(dir, "a"), filepath.Join(dir, "b")
	mustStdFacts(t, append(os.Environ(), "GOROOT="+goroot), slices.Concat(stdFactsFlags, []string{listing, outA})...)
	mustStdFacts(t, append(os.Environ(), "GOROOT="+goroot, "GOMAXPROCS=1"), slices.Concat(stdFactsFlags, []string{listing, outB})...)
	a, b := factsFiles(t, outA), factsFiles(t, outB)
	if len(a) != len(units) || len(units) < 300 {
		t.Errorf("wrote %d files for %d packages", len(a), len(units))
	}
	for name, data := range a {
		if !bytes.Equal(data, b[name]) {
			t.Errorf("%s differs between a parallel and a serial run: %s", name, firstDiff(data, b[name]))
		}
	}
	noPaths(t, a, goroot, outA)
}

// TestStdFactsFeedConsumerSA1019: an importer calling ioutil.ReadAll,
// analyzed against the mode's io/ioutil file, gets SA1019, which needs
// io/ioutil's deprecation fact. Against a types-only stand-in it does not.
// staticcheck reports io/ioutil's deprecation once, at the import, and not on
// each of its functions (knowledge/deprecated.go).
func TestStdFactsFeedConsumerSA1019(t *testing.T) {
	goroot := stdGoroot(t)
	dir := t.TempDir()
	listing := stdListing(t, dir, nil, "io/ioutil")
	out := filepath.Join(dir, "std-facts")
	mustStdFacts(t, append(os.Environ(), "GOROOT="+goroot), listing, out)

	consumer := func(vetx map[string]string) unit {
		return unit{
			importPath: "c",
			files: map[string]string{"c.go": "package c\n\nimport \"io/ioutil\"\n\n" +
				"func F() ([]byte, error) { return ioutil.ReadAll(nil) }\n"},
			config: cfgBody("version: \"2\"\nlinters:\n  default: none\n  enable: [staticcheck]\n"),
			vetx:   vetx,
		}
	}
	sa1019 := func(r unitResult) bool {
		return slices.ContainsFunc(r.mustReport(t).all(), func(f reportFinding) bool {
			return f.Linter == "staticcheck" && strings.Contains(f.Message, "SA1019: io/ioutil has been deprecated")
		})
	}
	with := lintUnit(t, consumer(map[string]string{"io/ioutil": stdFactsPath(out, "io/ioutil")}))
	if !sa1019(with) {
		t.Errorf("with -std-facts' io/ioutil facts: no SA1019\n%s", with.stdout)
	}
	if without := lintUnit(t, consumer(nil)); sa1019(without) {
		t.Errorf("without io/ioutil's facts: SA1019 is still found, so it does not show the facts were read")
	}
}

// TestStdFactsTypesAreAsDeclared: the last package of each of typesPrograms
// type-checks only if the mode wrote the other two's types as declared.
func TestStdFactsTypesAreAsDeclared(t *testing.T) {
	for _, p := range typesPrograms {
		t.Run(p.name, func(t *testing.T) {
			dir := t.TempDir()
			goroot := filepath.Join(dir, "go")
			var listed []stdListed
			var imports []string
			for _, src := range p.sources() {
				pkgDir := filepath.Join(goroot, "src", filepath.FromSlash(src[0]))
				if err := os.MkdirAll(pkgDir, 0o755); err != nil {
					t.Fatal(err)
				}
				if err := os.WriteFile(filepath.Join(pkgDir, "p.go"), []byte(src[1]), 0o644); err != nil {
					t.Fatal(err)
				}
				listed = append(listed, stdListed{ImportPath: src[0], Dir: pkgDir, GoFiles: []string{"p.go"}, Imports: slices.Clone(imports)})
				imports = append(imports, src[0])
			}
			listing := filepath.Join(dir, "std.json")
			writeListing(t, listing, listed)
			out := filepath.Join(dir, "out")
			mustStdFacts(t, []string{"PATH=", "GOROOT=" + goroot}, listing, out)
			if got := factsFiles(t, out); len(got) != len(listed) {
				t.Errorf("wrote %d files for %d packages", len(got), len(listed))
			}
		})
	}
}

// TestStdFactsEmptyPath: the run needs no tool, and no environment variable
// but GOROOT. PATH is empty, and HOME and GOCACHE are not set.
func TestStdFactsEmptyPath(t *testing.T) {
	goroot := stdGoroot(t)
	dir := t.TempDir()
	listing := stdListing(t, dir, stdFactsEnv, "strconv")
	out := filepath.Join(dir, "std-facts")
	mustStdFacts(t, []string{"PATH=", "GOROOT=" + goroot}, slices.Concat(stdFactsFlags, []string{listing, out})...)
	units, err := readStdListing(listing, goroot)
	if err != nil {
		t.Fatal(err)
	}
	if got := factsFiles(t, out); len(got) != len(units) || got["strconv.facts"] == nil {
		t.Errorf("wrote %d files for %d packages, strconv's included: %v", len(got), len(units), got["strconv.facts"] != nil)
	}
}

// TestStdFactsRejects: a package that fails is named (exit 1), and the facts
// of its importers are not written. A listing or output directory that the run
// cannot trust is refused before any package runs (exit 2).
func TestStdFactsRejects(t *testing.T) {
	src := map[string]string{
		"a/a.go":   "package a\n\nvar X int = 1\n",
		"bad/b.go": "package bad\n\nimport \"a\"\n\nvar Y string = a.X\n",
		"c/c.go":   "package c\n\nimport \"bad\"\n\nvar Z = bad.Y\n",
	}
	a := stdListed{ImportPath: "a", GoFiles: []string{"a.go"}}
	bad := stdListed{ImportPath: "bad", GoFiles: []string{"b.go"}, Imports: []string{"a"}}
	c := stdListed{ImportPath: "c", GoFiles: []string{"c.go"}, Imports: []string{"bad"}}
	cases := []struct {
		name      string
		listed    []stdListed
		outside   string // a package whose Dir is outside GOROOT
		fullOut   bool   // the output directory already holds a file
		code      int
		stderr    string
		written   []string
		unwritten []string
	}{
		{name: "type error", listed: []stdListed{a, bad, c}, code: 1, stderr: "-std-facts: bad: ",
			written: []string{"a.facts"}, unwritten: []string{"c.facts"}},
		{name: "nothing listed", code: 2, stderr: "has no package with Go files"},
		{name: "only packages with no Go files", listed: []stdListed{{ImportPath: "unsafe", GoFiles: []string{"unsafe.go"}}, {ImportPath: "a"}},
			code: 2, stderr: "has no package with Go files"},
		{name: "missing import", listed: []stdListed{bad}, code: 2, stderr: "bad imports a, which the listing has no Go files for"},
		{name: "listed error", listed: []stdListed{a, {ImportPath: "bad", GoFiles: []string{"b.go"}, Imports: []string{"a"}, Error: &struct{ Err string }{"broken"}}},
			code: 2, stderr: "listing: bad: broken"},
		{name: "outside GOROOT", listed: []stdListed{a}, outside: "a", code: 2, stderr: "is not under GOROOT"},
		{name: "output not empty", listed: []stdListed{a}, fullOut: true, code: 2, stderr: "is not empty"},
		{name: "cycle", listed: []stdListed{{ImportPath: "a", GoFiles: []string{"a.go"}, Imports: []string{"c"}}, c, bad}, code: 2, stderr: "import cycle"},
	}
	for _, tc := range cases {
		t.Run(tc.name, func(t *testing.T) {
			dir := t.TempDir()
			goroot := filepath.Join(dir, "go")
			for name, body := range src {
				path := filepath.Join(goroot, "src", filepath.FromSlash(name))
				if err := os.MkdirAll(filepath.Dir(path), 0o755); err != nil {
					t.Fatal(err)
				}
				if err := os.WriteFile(path, []byte(body), 0o644); err != nil {
					t.Fatal(err)
				}
			}
			listed := slices.Clone(tc.listed)
			for i := range listed {
				listed[i].Dir = filepath.Join(goroot, "src", listed[i].ImportPath)
				if listed[i].ImportPath == tc.outside {
					listed[i].Dir = filepath.Join(dir, "elsewhere")
				}
			}
			listing := filepath.Join(dir, "std.json")
			writeListing(t, listing, listed)
			out := filepath.Join(dir, "out")
			if tc.fullOut {
				if err := os.MkdirAll(out, 0o755); err != nil {
					t.Fatal(err)
				}
				if err := os.WriteFile(filepath.Join(out, "stale.facts"), nil, 0o644); err != nil {
					t.Fatal(err)
				}
			}
			r := runStdFactsMode(t, []string{"PATH=", "GOROOT=" + goroot}, listing, out)
			if r.code != tc.code || !strings.Contains(r.stderr, tc.stderr) || r.stdout != "" {
				t.Fatalf("exit %d (want %d), stdout %q, stderr (want %q):\n%s", r.code, tc.code, r.stdout, tc.stderr, r.stderr)
			}
			if strings.Contains(r.stderr, "-std-facts: c: ") {
				t.Errorf("c, which only failed for its import, is reported:\n%s", r.stderr)
			}
			for _, f := range tc.written {
				if _, err := os.Stat(filepath.Join(out, f)); err != nil {
					t.Errorf("%s not written: %v", f, err)
				}
			}
			for _, f := range tc.unwritten {
				if _, err := os.Stat(filepath.Join(out, f)); err == nil {
					t.Errorf("%s written, though its import failed", f)
				}
			}
		})
	}
}

// TestStdFactsLinknamePin: stdfacts.go links to unitchecker's unexported run
// and mirrors its result type. Both hold only for the x/tools version they were
// written against. A bump must re-check both (and this test's source).
func TestStdFactsLinknamePin(t *testing.T) {
	info, ok := debug.ReadBuildInfo()
	if !ok {
		t.Fatal("no build info in the test binary")
	}
	version := ""
	for _, d := range info.Deps {
		if d.Path == "golang.org/x/tools" {
			version = d.Version
		}
	}
	if version != "v0.50.0" {
		t.Fatalf("golang.org/x/tools is %s: re-check stdfacts.go's go:linkname to unitchecker.run and its result mirror, then move this pin", version)
	}
	if _, err := exec.LookPath("go"); err != nil {
		t.Skip("no go on PATH to locate x/tools' source")
	}
	modDir, err := exec.Command("go", "list", "-m", "-f", "{{.Dir}}", "golang.org/x/tools").Output()
	if err != nil {
		t.Fatalf("locate golang.org/x/tools: %v", err)
	}
	src := filepath.Join(strings.TrimSpace(string(modDir)), "go", "analysis", "unitchecker", "unitchecker.go")
	fset := token.NewFileSet()
	f, err := parser.ParseFile(fset, src, nil, 0)
	if err != nil {
		t.Fatal(err)
	}
	text := func(n ast.Node) string {
		var buf bytes.Buffer
		if err := printer.Fprint(&buf, fset, n); err != nil {
			t.Fatal(err)
		}
		return buf.String()
	}
	var sig string
	var fields []string
	for _, d := range f.Decls {
		switch d := d.(type) {
		case *ast.FuncDecl:
			if d.Name.Name == "run" && d.Recv == nil {
				sig = text(d.Type)
			}
		case *ast.GenDecl:
			for _, s := range d.Specs {
				if ts, ok := s.(*ast.TypeSpec); ok && ts.Name.Name == "result" {
					for _, fl := range ts.Type.(*ast.StructType).Fields.List {
						for _, n := range fl.Names {
							fields = append(fields, n.Name+" "+text(fl.Type))
						}
					}
				}
			}
		}
	}
	if want := "func(fset *token.FileSet, cfg *Config, analyzers []*analysis.Analyzer) ([]result, error)"; sig != want {
		t.Errorf("unitchecker.run is\n  %s\nwant\n  %s", sig, want)
	}
	var mirror []string
	rt := reflect.TypeFor[unitcheckerResult]()
	for i := range rt.NumField() {
		mirror = append(mirror, rt.Field(i).Name+" "+rt.Field(i).Type.String())
	}
	if !slices.Equal(fields, mirror) {
		t.Errorf("unitchecker's result is %v, unitcheckerResult %v", fields, mirror)
	}
}
