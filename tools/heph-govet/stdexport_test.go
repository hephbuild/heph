package main

import (
	"crypto/sha256"
	"encoding/hex"
	"go/ast"
	"go/build"
	"go/parser"
	"go/token"
	"os"
	"path/filepath"
	"strings"
	"testing"
)

// D57: the startup check passes under heph-govet's go:debug default, and
// fails when go/build no longer names a std package's archive (here GODEBUG
// takes installgoroot back to the default).
func TestStdExportLookupCheck(t *testing.T) {
	if err := checkStdExportLookup(); err != nil {
		t.Fatal(err)
	}
	t.Setenv("GODEBUG", "installgoroot=none")
	err := checkStdExportLookup()
	if err == nil || !strings.Contains(err.Error(), "go list -export") {
		t.Fatalf("got %v, want the check to refuse", err)
	}
}

// D57: serveStdExports answers a std package of the cfg with its archive, and
// leaves one the cfg lacks unanswered rather than to `go list`.
func TestStdExportLookupReadsTheCfg(t *testing.T) {
	goroot, err := testGoroot()
	if err != nil {
		t.Fatalf("go env GOROOT: %v", err)
	}
	saved := build.Default
	t.Cleanup(func() { build.Default = saved })
	build.Default.GOROOT = goroot
	archive := filepath.Join(t.TempDir(), "errors.a")
	if err := os.WriteFile(archive, nil, 0o644); err != nil {
		t.Fatal(err)
	}
	if err := serveStdExports(goroot, t.TempDir(), map[string]string{"errors": archive}); err != nil {
		t.Fatal(err)
	}
	bp, _ := build.Default.Import("errors", "", build.FindOnly|build.AllowBinary)
	if bp.PkgObj != archive {
		t.Errorf("errors: PkgObj %q, want the cfg's %q", bp.PkgObj, archive)
	}
	bp, _ = build.Default.Import("io", "", build.FindOnly|build.AllowBinary)
	if !strings.HasPrefix(bp.PkgObj, filepath.Join(goroot, "pkg")+string(filepath.Separator)) {
		t.Errorf("io: PkgObj %q, want go/build's own name under GOROOT/pkg", bp.PkgObj)
	}
}

// D57: the std code stdexport.go rests on, per function, at the toolchain
// that builds heph-govet (go.mod's go line): go/build naming a std archive
// under installgoroot=all through JoinPath, FindPkg reading it instead of
// running `go list -export`, and the gc importer calling FindPkg. A Go release
// that changes one fails here until stdexport.go is reviewed against it and
// the hash updated. Functions, not files: a distribution's patches to other
// parts of a file (nixpkgs' go/build ToolDir) leave these alone.
func TestStdExportSourceIsPinned(t *testing.T) {
	goroot, err := testGoroot()
	if err != nil {
		t.Fatalf("go env GOROOT: %v", err)
	}
	for _, pin := range []struct{ file, fn, sum string }{
		{"go/build/build.go", "Context.Import", "30819ce2f3e349c27041d26c9a1853ebf728d2fb92b4a2665b2b3158e78de547"},
		{"go/build/build.go", "Context.joinPath", "513347383cda88d6c56380f7e94234febfa81d24c71c0b2ba35e413fa296d4e3"},
		{"internal/exportdata/exportdata.go", "FindPkg", "8795b4b39f30933a031068a6d22e3da8180519272e5fe689e1b4ecead9dcc690"},
		{"go/internal/gcimporter/gcimporter.go", "Import", "111a5aba267f2411e3b95c732725a39fc8efd69ecce3edb0bcb1342906691a4a"},
		{"go/importer/importer.go", "ForCompiler", "300da63b1d96db6ae334b4c4bd0fe264c27a94caa590df08f4487a604c0bfdb8"},
	} {
		path := filepath.Join(goroot, "src", filepath.FromSlash(pin.file))
		src, err := os.ReadFile(path)
		if err != nil {
			t.Fatal(err)
		}
		fset := token.NewFileSet()
		f, err := parser.ParseFile(fset, path, src, parser.SkipObjectResolution)
		if err != nil {
			t.Fatal(err)
		}
		var body []byte
		for _, d := range f.Decls {
			fd, ok := d.(*ast.FuncDecl)
			if !ok {
				continue
			}
			name := fd.Name.Name
			if fd.Recv != nil && len(fd.Recv.List) == 1 {
				recv := fd.Recv.List[0].Type
				if star, ok := recv.(*ast.StarExpr); ok {
					recv = star.X
				}
				if id, ok := recv.(*ast.Ident); ok {
					name = id.Name + "." + name
				}
			}
			if name == pin.fn {
				body = src[fset.Position(fd.Pos()).Offset:fset.Position(fd.End()).Offset]
			}
		}
		if body == nil {
			t.Errorf("%s has no func %s: review stdexport.go against this Go release", pin.file, pin.fn)
			continue
		}
		sum := sha256.Sum256(body)
		if got := hex.EncodeToString(sum[:]); got != pin.sum {
			t.Errorf("%s's %s changed (sha256 %s): review stdexport.go against it, then update the pin", pin.file, pin.fn, got)
		}
	}
}
