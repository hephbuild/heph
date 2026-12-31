package main

import (
	"fmt"
	"go/ast"
	"os/exec"
	"path/filepath"
	"regexp"
	"slices"
	"strings"
	"testing"

	"github.com/securego/gosec/v2"
)

// gosec resolves a call's package name through a map from import path to name,
// taking the first path it ranges over that has the name. Without heph-govet's
// version pattern, "net" and golang.org/x/net/ipv4 both get the name `net` (ipv4
// ends in a "version"), so `net.Listen` resolves to either at random. With it,
// each path has its own name, and the name resolves to one path.
func TestGosecResolvesAnImportNameToOnePath(t *testing.T) {
	ctx := &gosec.Context{Imports: gosec.NewImportTracker()}
	ctx.Imports.TrackFile(&ast.File{Imports: []*ast.ImportSpec{
		importSpec("golang.org/x/net/ipv4"), importSpec("net"), importSpec("math/rand/v2"),
	}})
	for name, want := range map[string]string{"net": "net", "ipv4": "golang.org/x/net/ipv4", "rand": "math/rand/v2"} {
		var got []string
		for range 200 {
			path, _ := gosec.GetImportPath(name, ctx)
			if !slices.Contains(got, path) {
				got = append(got, path)
			}
		}
		if !slices.Equal(got, []string{want}) {
			t.Errorf("gosec resolved %q to %q over 200 lookups, want only %q", name, got, want)
		}
	}
}

// The startup check refuses a build where gosec does not use heph-govet's
// pattern. A gosec that renames its pattern causes that without a compile error.
func TestGosecImportNamesCheckCatchesALostHook(t *testing.T) {
	if err := checkGosecImportNames(); err != nil {
		t.Fatalf("with the hook: %v", err)
	}
	t.Cleanup(anchorGosecVersionSegment)
	gosecVersionSegment = regexp.MustCompile(`v[0-9]+$`) // gosec v2.29.0's own
	if err := checkGosecImportNames(); err == nil || !strings.Contains(err.Error(), "import names are not deterministic") {
		t.Errorf("with gosec's own pattern the check passed or said something else: %v", err)
	}
}

// heph-govet reports every net.Listen on all interfaces as a `G102`, in a file
// that also imports a package path ending in ipv4. gosec looks the name up in
// map order for each call, so with its own pattern one run reports some of the
// calls and not others.
func TestGosecReportsEveryListenBesideAnIpv4Import(t *testing.T) {
	root := t.TempDir()
	dep := filepath.Join(root, "dep")
	writeGo(t, filepath.Join(dep, "go.mod"), "module example.com/net\n\ngo 1.24\n")
	writeGo(t, filepath.Join(dep, "ipv4", "ipv4.go"), "package ipv4\n\nfunc F() {}\n")
	cmd := exec.Command("go", "list", "-export", "-f", "{{.Export}}", "example.com/net/ipv4")
	cmd.Dir = dep
	cmd.Env = goEnv()
	out, err := cmd.Output()
	if err != nil {
		t.Fatalf("go list -export: %v", err)
	}

	const calls = 50
	var src strings.Builder
	src.WriteString("package p\n\nimport (\n\t\"net\"\n\n\t\"example.com/net/ipv4\"\n)\n\nvar _ = ipv4.F\n")
	for i := range calls {
		fmt.Fprintf(&src, "\nfunc f%d() { _, _ = net.Listen(\"tcp\", \"0.0.0.0:1\") }\n", i)
	}
	r := lintUnitIn(t, root, unit{
		importPath: "example.com/p", module: "example.com/p",
		files:    map[string]string{"p.go": src.String()},
		extra:    map[string]string{"go.mod": "module example.com/p\n\ngo 1.24\n"},
		config:   linterConfig("", "gosec"),
		packages: map[string]string{"example.com/net/ipv4": strings.TrimSpace(string(out))},
	})
	var g102 int
	for _, f := range r.mustReport(t).all() {
		if strings.HasPrefix(f.Message, "G102") {
			g102++
		}
	}
	if g102 != calls {
		t.Errorf("%d of %d net.Listen calls reported as G102\nstdout:\n%s", g102, calls, r.stdout)
	}
}
