package main

import (
	"bytes"
	"encoding/json"
	"maps"
	"os"
	"os/exec"
	"path/filepath"
	"strings"
	"testing"

	"golang.org/x/tools/go/analysis/unitchecker"
)

// reexecEnv makes the test binary run heph-govet's main instead of the tests, so
// a test can drive the real binary (unitchecker calls os.Exit) as a subprocess.
const reexecEnv = "HEPH_GOVET_TEST_REEXEC"

func TestMain(m *testing.M) {
	if os.Getenv(reexecEnv) != "" {
		contextcheckAllowed = os.Getenv(contextcheckEnv) != ""
		main()
		return
	}
	code := m.Run()
	cleanupOracle()
	cleanupStdFacts()
	os.Exit(code)
}

// typesProgram is three packages, example.com/min/{types,expr,app}, each
// importing the ones before it. All are valid Go. app type-checks only if the
// facts files of the other two hold their types as declared.
type typesProgram struct {
	name             string
	types, expr, app string
}

// typesPrograms are what x/tools v0.50.0's exporter gets wrong (the package
// doc of internal/iexport).
var typesPrograms = []typesProgram{
	{
		name:  "unexported method of a shared interface",
		types: "package types\n\ntype Type interface{ isType() }\n\ntype Struct struct{}\n\nfunc (*Struct) isType() {}\n\nfunc New() Type { return &Struct{} }\n",
		expr:  "package expr\n\nimport \"example.com/min/types\"\n\ntype Null types.Type\n\nfunc Use(types.Type) {}\n",
		app: "package app\n\nimport (\n\t\"example.com/min/expr\"\n\t\"example.com/min/types\"\n)\n\n" +
			"func Get() *types.Struct {\n\tt := types.New()\n\texpr.Use(t)\n\treturn t.(*types.Struct)\n}\n",
	},
	{
		// Read from an archive, Null has an interface of its own, so only a use
		// of Null itself shows that its method's package is wrong.
		name:  "unexported method of the defined type",
		types: "package types\n\ntype Type interface{ isType() }\n\ntype Struct struct{}\n\nfunc (*Struct) isType() {}\n",
		expr:  "package expr\n\nimport \"example.com/min/types\"\n\ntype Null types.Type\n",
		app: "package app\n\nimport (\n\t\"example.com/min/expr\"\n\t\"example.com/min/types\"\n)\n\n" +
			"var Null expr.Null = &types.Struct{}\n",
	},
	{
		// A map literal's constant keys must differ: app compiles only if both
		// constants are negative.
		name:  "sign of an untyped constant",
		types: "package types\n\nconst Low = -0.1\n",
		expr:  "package expr\n\nimport \"example.com/min/types\"\n\nconst Third = -1.0 / 3\n\nfunc Low() float64 { return types.Low }\n",
		app: "package app\n\nimport (\n\t\"example.com/min/expr\"\n\t\"example.com/min/types\"\n)\n\n" +
			"var Negative = map[bool]float64{false: expr.Low(), types.Low < 0 && expr.Third < 0: types.Low}\n",
	},
}

// sources is each package's import path and source, imports first.
func (p typesProgram) sources() [][2]string {
	return [][2]string{
		{"example.com/min/types", p.types},
		{"example.com/min/expr", p.expr},
		{"example.com/min/app", p.app},
	}
}

// TestImportedTypesAreAsDeclared: app is linted against types and expr as
// every writer of a types section gives them: their own lint run, their
// facts-only run, or a stand-in made from their archives.
// TestStdFactsTypesAreAsDeclared covers `-std-facts`.
func TestImportedTypesAreAsDeclared(t *testing.T) {
	if _, err := exec.LookPath("go"); err != nil {
		t.Skip("no go on PATH")
	}
	standard := cfgBody("version: \"2\"\n")
	for _, p := range typesPrograms {
		for _, w := range []struct {
			name     string
			archives bool // app's imports have an archive and no facts
			config   *string
			args     []string
		}{
			{name: "lint", config: standard},
			{name: "facts-only", args: []string{"-heph-facts-only=1"}},
			{name: "archives", archives: true, config: standard},
		} {
			t.Run(p.name+"/"+w.name, func(t *testing.T) {
				root := t.TempDir()
				srcs := p.sources()
				vetx, archives := map[string]string{}, map[string]string{}
				minUnit := func(src [2]string) unit {
					return unit{module: "example.com/min", importPath: src[0],
						files:    map[string]string{"p.go": src[1]},
						extra:    map[string]string{"example.com/min/go.mod": "module example.com/min\n\ngo 1.24\n"},
						packages: maps.Clone(archives), vetx: maps.Clone(vetx)}
				}
				for _, src := range srcs[:2] {
					u := minUnit(src)
					// An import with facts is read from them, never from its archive.
					archives[src[0]] = filepath.Join(root, "unused.a")
					if w.archives {
						writeUnit(t, root, u)
						archives[src[0]] = exportOf(t, filepath.Join(root, src[0]))
						continue
					}
					u.config, u.args = w.config, w.args
					r := lintUnitIn(t, root, u)
					if r.code != 0 {
						t.Fatalf("%s: exit %d\n%s", src[0], r.code, r.stderr)
					}
					vetx[src[0]] = r.vetxOut
				}
				app := minUnit(srcs[2])
				app.config = standard
				if got := lintUnitIn(t, root, app).mustReport(t).all(); len(got) > 0 {
					t.Errorf("findings in valid code: %+v", got)
				}
			})
		}
	}
}

// exportOf compiles the package in dir and returns its export data.
func exportOf(t *testing.T, dir string) string {
	t.Helper()
	cmd := exec.Command("go", "list", "-export", "-f", "{{.Export}}", ".")
	cmd.Dir = dir
	cmd.Env = goEnv()
	out, err := cmd.Output()
	if err != nil {
		t.Fatalf("go list -export in %s: %v", dir, err)
	}
	return strings.TrimSpace(string(out))
}

// stdExports maps each package in the closure of pkgs to its compiled export data,
// the way the heph go_lint driver stages `.a` archives into PackageFile.
func stdExports(t *testing.T, pkgs ...string) map[string]string {
	t.Helper()
	args := append([]string{"list", "-export", "-deps", "-f", "{{.ImportPath}}={{.Export}}"}, pkgs...)
	out, err := exec.Command("go", args...).Output()
	if err != nil {
		t.Fatalf("go list -export: %v", err)
	}
	m := map[string]string{}
	for line := range strings.Lines(string(out)) {
		path, file, ok := strings.Cut(strings.TrimSpace(line), "=")
		if ok && file != "" {
			m[path] = file
		}
	}
	return m
}

// runUnit writes a unitchecker cfg for one package and runs heph-govet over it.
// It returns the vetx file it wrote when vetx is nil (a leaf), and the JSON
// report otherwise.
func runUnit(t *testing.T, dir, importPath, src string, imports []string, files, vetx map[string]string) string {
	t.Helper()
	pkgDir := filepath.Join(dir, importPath)
	if err := os.MkdirAll(pkgDir, 0o755); err != nil {
		t.Fatal(err)
	}
	goFile := filepath.Join(pkgDir, "p.go")
	if err := os.WriteFile(goFile, []byte(src), 0o644); err != nil {
		t.Fatal(err)
	}
	importMap := map[string]string{}
	for _, ip := range imports {
		importMap[ip] = ip
	}
	out := filepath.Join(pkgDir, "lint.facts")
	cfg := unitchecker.Config{
		Compiler:    "gc",
		Dir:         pkgDir,
		ImportPath:  importPath,
		GoFiles:     []string{goFile},
		ImportMap:   importMap,
		PackageFile: files,
		PackageVetx: vetx,
		VetxOutput:  out,
	}
	data, err := json.Marshal(cfg)
	if err != nil {
		t.Fatal(err)
	}
	cfgPath := filepath.Join(pkgDir, "unitchecker.cfg")
	if err := os.WriteFile(cfgPath, data, 0o644); err != nil {
		t.Fatal(err)
	}
	golangci := filepath.Join(dir, ".golangci.yml")
	if err := os.WriteFile(golangci, []byte("version: \"2\"\nlinters:\n  default: none\n  enable: [govet]\n"), 0o644); err != nil {
		t.Fatal(err)
	}

	self, err := os.Executable()
	if err != nil {
		t.Fatal(err)
	}
	cmd := exec.Command(self, "-json", cfgPath)
	cmd.Env = append(os.Environ(), reexecEnv+"=1", configEnvVar+"="+golangci)
	var stderr, stdout bytes.Buffer
	cmd.Stderr, cmd.Stdout = &stderr, &stdout
	if err := cmd.Run(); err != nil {
		t.Fatalf("heph-govet on %s: %v\nstderr:\n%s\nstdout:\n%s", importPath, err, stderr.String(), stdout.String())
	}
	// -json exits 0 even on findings; a type-check failure is reported in the JSON.
	if strings.Contains(stdout.String(), `"error"`) {
		t.Fatalf("heph-govet on %s reported an error:\n%s", importPath, stdout.String())
	}
	if _, err := os.Stat(out); err != nil {
		t.Fatalf("no facts written for %s: %v", importPath, err)
	}
	if vetx == nil {
		return out
	}
	return stdout.String()
}

// The heph go_lint driver stages a vetx (facts) file only for packages heph lints
// itself — never the standard library. x/tools ≥ v0.50 reads an import's *types*
// from its vetx file, not its archive, so a package importing net/http failed with
// `could not import net/http (no package vetx file for "net/http")`. heph-govet
// must stand in a vetx file for every import that has only an archive.
//
// Two units, like a real dependent: `a` (imports fmt) has its facts produced
// here, and `b` imports both `a` (with facts) and net/http (archive only).
func TestImportWithoutVetxFile(t *testing.T) {
	if _, err := exec.LookPath("go"); err != nil {
		t.Skip("no go on PATH")
	}
	dir := t.TempDir()
	files := stdExports(t, "fmt", "net/http")

	aVetx := runUnit(t, dir, "example.com/a",
		"package a\n\nimport \"fmt\"\n\nfunc Logf(format string, args ...any) { fmt.Printf(format, args...) }\n",
		[]string{"fmt"}, files, nil)

	// b type-checks against a's types, which come only from a's vetx file.
	bFiles := map[string]string{"example.com/a": filepath.Join(dir, "unused.a")}
	for k, v := range files {
		bFiles[k] = v
	}
	report := runUnit(t, dir, "example.com/b",
		"package b\n\nimport (\n\t\"net/http\"\n\n\t\"example.com/a\"\n)\n\nfunc F() { a.Logf(\"%d\", http.MethodGet) }\n",
		[]string{"net/http", "example.com/a"}, bFiles,
		map[string]string{"example.com/a": aVetx})

	// printf only knows a.Logf is a wrapper from a's facts: the finding proves the
	// analysis ran and a's real vetx file was still read alongside the synthesized one.
	if !strings.Contains(report, "printf") || !strings.Contains(report, "Logf") {
		t.Fatalf("expected printf to flag a.Logf(%%d, string) via a's facts, got:\n%s", report)
	}
}
