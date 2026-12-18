package main

// Findings whose file is not the package's own source file: `//line`
// directives and cgo's output. golangci-lint handles them in its
// path_absoluter, cgo, filename_unadjuster and invalid_issue processors; the
// report must still name only workspace paths (spec A16).

import (
	"fmt"
	"go/token"
	"os"
	"os/exec"
	"path/filepath"
	"slices"
	"strings"
	"testing"

	"github.com/golangci/golangci-lint/v2/pkg/result"
)

// posns is every finding as "linter posn".
func posns(rep parsedReport) []string {
	var out []string
	for _, f := range rep.all() {
		out = append(out, f.Linter+" "+f.Posn)
	}
	slices.Sort(out)
	return out
}

// A `//line` directive naming a file that is not Go (a template): golangci-lint
// takes the finding's position from the Go file instead
// (goanalysis.GetFilePositionFor), so it stays in the workspace.
func TestLineDirectiveToANonGoFileKeepsTheGoPosition(t *testing.T) {
	src := "package p\n\nimport \"fmt\"\n\nfunc F() {\n\tfmt.Printf(\"%d\\n\", \"a\")\n//line page.qtpl:3\n\tfmt.Printf(\"%d\\n\", \"b\")\n}\n"
	r := lintUnit(t, unit{importPath: "example.com/p", module: "example.com/p",
		files: map[string]string{"p.go": src}, config: linterConfig("", "govet"),
	})
	got, want := posns(r.mustReport(t)), []string{"govet example.com/p/p.go:6:14", "govet example.com/p/p.go:8:14"}
	if !slices.Equal(got, want) {
		t.Fatalf("got %q, want %q", got, want)
	}
}

// A `//line` directive before the package clause renames the whole file;
// golangci-lint's filename_unadjuster maps the finding back to the real one,
// even when the name it gave is outside the workspace.
func TestWholeFileLineDirectiveIsUnadjusted(t *testing.T) {
	elsewhere := filepath.Join(t.TempDir(), "tmpl.go")
	src := "//line " + elsewhere + ":40\npackage p\n\nimport \"fmt\"\n\nfunc F() {\n\tfmt.Printf(\"%d\\n\", \"a\")\n}\n"
	r := lintUnit(t, unit{importPath: "example.com/p", module: "example.com/p",
		files: map[string]string{"p.go": src}, config: linterConfig("", "govet"),
	})
	got, want := posns(r.mustReport(t)), []string{"govet example.com/p/p.go:7:14"}
	if !slices.Equal(got, want) {
		t.Fatalf("got %q, want %q", got, want)
	}
}

// A `//line` directive in the middle of a file naming a Go file outside the
// workspace: golangci-lint keeps the finding with a `../` path. A report
// cannot name it, so the analysis fails naming the finding (exit 1, no report)
// rather than dropping it.
func TestFindingOutsideTheWorkspaceFailsTheAnalysis(t *testing.T) {
	elsewhere := filepath.Join(t.TempDir(), "other.go")
	if err := os.WriteFile(elsewhere, []byte("package other\n"), 0o644); err != nil {
		t.Fatal(err)
	}
	src := "package p\n\nimport \"fmt\"\n\nfunc F() {\n//line " + elsewhere + ":20\n\tfmt.Printf(\"%d\\n\", \"a\")\n}\n"
	r := lintUnit(t, unit{importPath: "example.com/p", module: "example.com/p",
		files: map[string]string{"p.go": src}, config: linterConfig("", "govet"),
	})
	if r.code != 1 || r.stdout != "" {
		t.Fatalf("want exit 1 and no report, got exit %d\nstdout:\n%s\nstderr:\n%s", r.code, r.stdout, r.stderr)
	}
	for _, want := range []string{"govet reported " + elsewhere + ":20", "outside the workspace " + r.root} {
		if !strings.Contains(r.stderr, want) {
			t.Errorf("stderr does not say %q:\n%s", want, r.stderr)
		}
	}
}

// A cgo package is compiled from cgo's output, which lives outside the
// workspace (`go vet`'s work directory; golangci-lint's GOCACHE). As in
// golangci-lint, a finding in the user's file is reported there, through
// cgo's `//line` directives, and nothing in cgo's own files is reported.
func TestCgoOutputIsGolangcis(t *testing.T) {
	if _, err := exec.LookPath("cc"); err != nil {
		t.Skip("cgo needs a C compiler; none on PATH")
	}
	root := t.TempDir()
	pkgDir := filepath.Join(root, "example.com", "p")
	if err := os.MkdirAll(pkgDir, 0o755); err != nil {
		t.Fatal(err)
	}
	src := "package p\n\n/*\nstatic int one(void) { return 1; }\n*/\nimport \"C\"\n\nimport \"fmt\"\n\nfunc F() int {\n\tfmt.Printf(\"%d\\n\", \"a\")\n\treturn int(C.one())\n}\n"
	file := filepath.Join(pkgDir, "x.go")
	if err := os.WriteFile(file, []byte(src), 0o644); err != nil {
		t.Fatal(err)
	}
	objdir := t.TempDir()
	cmd := exec.Command("go", "tool", "cgo", "-objdir", objdir, "-importpath", "example.com/p", file)
	cmd.Dir = pkgDir
	cmd.Env = append(os.Environ(), "CGO_ENABLED=1")
	if out, err := cmd.CombinedOutput(); err != nil {
		t.Fatalf("go tool cgo: %v\n%s", err, out)
	}
	// Without the unadjuster skipping cgo's files, the finding moves to
	// x.cgo1.go, which the generated-file filter then drops: none is reported.
	r := lintUnitIn(t, root, unit{importPath: "example.com/p", module: "example.com/p",
		files: map[string]string{"x.go": src}, compiled: []string{filepath.Join(objdir, "_cgo_gotypes.go"), filepath.Join(objdir, "x.cgo1.go")},
		args: []string{"-heph-cgo-enabled=1"}, config: cfgBody("version: \"2\"\n"),
	})
	got, want := posns(r.mustReport(t)), []string{"govet example.com/p/x.go:11:14"}
	if !slices.Equal(got, want) {
		t.Fatalf("got %q, want %q", got, want)
	}
}

// golangci-lint's cgo processor drops what is in GOCACHE. heph-govet drops
// what is in a compiled file outside the workspace, and reads no GOCACHE (I5).
// It is the last guard: a GOCACHE name has no `.go` suffix (invalid_issue
// drops it) and cgo's files are generated (generated_file_filter drops them,
// unless `generated: disable`). No linter reports in cgo's files unprompted,
// so the issue here is synthetic.
func TestBuildCacheFindingIsDropped(t *testing.T) {
	unit := inProcessUnit(t)
	root := filepath.Dir(unit.GoFiles[0])
	cached := writeGo(t, filepath.Join(t.TempDir(), "x.cgo1.go"), "package p\n\nvar X = 1\n")
	unit.GoFiles = append(unit.GoFiles, cached)
	lc, err := loadYAML(t, "version: \"2\"\nlinters:\n  default: none\n  enable: [govet]\n  exclusions:\n    generated: disable\n")
	if err != nil {
		t.Fatal(err)
	}
	t.Setenv("GOCACHE", "") // as resetEnv leaves it: golangci-lint's own GOCACHE check is off
	p, err := newPlan(lc, unit, hephOptions{variant: "plain", root: root})
	if err != nil {
		t.Fatal(err)
	}
	issue := func(file string) *result.Issue {
		return &result.Issue{FromLinter: "govet", Text: "m", Pos: token.Position{Filename: file, Line: 3, Column: 1}}
	}
	got, err := p.process([]*result.Issue{issue(cached), issue(unit.GoFiles[0])})
	if err != nil {
		t.Fatal(err)
	}
	if len(got) != 1 || got[0].FilePath() != unit.GoFiles[0] {
		t.Fatalf("want only the workspace file's issue, got %+v", got)
	}
}

// A workspace reached through a symlinked directory (macOS's /var is one, and
// a runner may stage the root behind one on any OS): golangci-lint's loader
// resolves symlinks in the config's directory, while heph names files the
// way it reached them. loadGolangciConfig resets the base path to heph's
// spelling; without the reset every path relative to it is `../`-shaped, so
// the exclusion below stops matching and skip.go's finding is reported.
func TestSymlinkedRootKeepsExclusionsAndWorkspacePaths(t *testing.T) {
	real, err := filepath.EvalSymlinks(t.TempDir())
	if err != nil {
		t.Fatal(err)
	}
	root := filepath.Join(t.TempDir(), "ws")
	if err := os.Symlink(real, root); err != nil {
		t.Fatal(err)
	}
	bad := "package p\n\nimport \"fmt\"\n\nfunc %s() {\n\tfmt.Printf(\"%%d\\n\", \"a\")\n}\n"
	r := lintUnitIn(t, root, unit{importPath: "example.com/p", module: "example.com/p",
		files:  map[string]string{"p.go": fmt.Sprintf(bad, "F"), "skip.go": fmt.Sprintf(bad, "G")},
		config: linterConfig("  exclusions:\n    paths:\n      - ^example\\.com/p/skip\\.go$\n", "govet"),
	})
	rep := r.mustReport(t)
	got, want := posns(rep), []string{"govet example.com/p/p.go:6:14"}
	if !slices.Equal(got, want) {
		t.Fatalf("the exclusion must drop skip.go's finding: got %q, want %q", got, want)
	}
	for _, f := range rep.all() {
		if filepath.IsAbs(f.File) || strings.HasPrefix(f.File, "..") || !strings.HasPrefix(f.File, "example.com/p/") {
			t.Errorf("report path %q is not under -heph-root", f.File)
		}
	}
}
