package main

import (
	"go/ast"
	"go/token"
	"strings"
	"testing"
	"unsafe"

	"golang.org/x/tools/imports"
)

//go:linkname importsFixImportsDefault golang.org/x/tools/internal/imports.fixImportsDefault
func importsFixImportsDefault(*token.FileSet, *ast.File, string, unsafe.Pointer) error

// The startup check passes with the hook in place, and fails with x/tools'
// own fixer restored: what a renamed fixImports would leave behind.
func TestFormatOnlyImportsCheck(t *testing.T) {
	if err := checkFormatOnlyImports(); err != nil {
		t.Fatalf("with the hook installed: %v", err)
	}
	t.Cleanup(formatOnlyImports)
	importsFixImports = importsFixImportsDefault
	err := checkFormatOnlyImports()
	if err == nil {
		t.Fatal("with x/tools' fixer restored the check must fail")
	}
	if !strings.Contains(err.Error(), "goimports is not format-only") {
		t.Fatalf("want the check's message, got %v", err)
	}
	// The live fixer did what the hook exists to stop (with a go command to
	// ask; without one it fails, which the check refuses as well).
	if out, perr := imports.Process("/heph-govet-imports-check/p.go", []byte(importsCheckSrc), nil); perr == nil &&
		!strings.Contains(string(out), `import "fmt"`) {
		t.Fatalf("the restored fixer added no import: %q", out)
	}
}

// What the startup check costs every heph-govet process: about 4µs on an Apple
// `M4` Pro, and 106 allocations.
func BenchmarkCheckFormatOnlyImports(b *testing.B) {
	for b.Loop() {
		if err := checkFormatOnlyImports(); err != nil {
			b.Fatal(err)
		}
	}
}
