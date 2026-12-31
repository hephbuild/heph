package main

// gosec's import names.
//
// gosec resolves the package of a call like `net.Listen` through a per-file
// map from import path to name (ImportTracker.Imported): GetImportPath ranges
// over the map and takes the first path that has the name. An unaliased
// import's name is its path's last segment, or the segment before it when the
// last is a major version (`math/rand/v2` is `rand`). gosec v2.29.0 tests for
// a version with the unanchored `v[0-9]+$`, so golang.org/x/net/ipv4 is named
// `net` too. In a file that imports both, `net` resolves to either path,
// in map order, on every lookup. golangci-lint therefore reports a `net.Listen`
// on all interfaces (`G102`) in some runs and not in others.
//
// heph-govet anchors the test (`^v[0-9]+$`), so a segment is a version only when
// the whole segment is one. A name then belongs to the import whose last segment
// it is, which is the import the name denotes in the file, and the lookup has
// one answer. Where golangci-lint always gives the same answer, heph-govet gives
// it too: no gosec rule looks up a path whose last segment ends in a version
// without being one, so a renamed path matches no rule under either name.
//
// Two imports can still share a name when a package's name is not its path's
// last segment (an import aliased to another import's segment). gosec resolves
// those in map order.

import (
	"fmt"
	"go/ast"
	"go/token"
	"regexp"
	"slices"
	"strconv"
	_ "unsafe" // go:linkname

	"github.com/securego/gosec/v2"
)

//go:linkname gosecVersionSegment github.com/securego/gosec/v2.versioningPackagePattern
var gosecVersionSegment *regexp.Regexp

// anchorGosecVersionSegment replaces gosec's version test, which only its
// importName reads. It runs from init, after gosec's own init compiled the
// pattern it replaces.
func anchorGosecVersionSegment() {
	gosecVersionSegment = regexp.MustCompile(`^v[0-9]+$`)
}

func init() { anchorGosecVersionSegment() }

// importSpec is an unaliased import of path.
func importSpec(path string) *ast.ImportSpec {
	return &ast.ImportSpec{Path: &ast.BasicLit{Kind: token.STRING, Value: strconv.Quote(path)}}
}

// checkGosecImportNames proves that gosec uses the replaced pattern. The
// go:linkname above names gosec's pattern by its unexported name, and the linker
// accepts it whether or not that variable exists. If gosec renames the pattern,
// gosecVersionSegment becomes a variable of heph-govet's own that nothing reads.
// So heph-govet names two imports through gosec's own ImportTracker at startup.
// It refuses to run unless ipv4 is `ipv4` and a major version is still skipped.
func checkGosecImportNames() error {
	t := gosec.NewImportTracker()
	t.TrackFile(&ast.File{Imports: []*ast.ImportSpec{importSpec("golang.org/x/net/ipv4"), importSpec("math/rand/v2")}})
	ipv4, rand := t.Imported["golang.org/x/net/ipv4"], t.Imported["math/rand/v2"]
	if slices.Equal(ipv4, []string{"ipv4"}) && slices.Equal(rand, []string{"rand"}) {
		return nil
	}
	return fmt.Errorf("gosec's import names are not deterministic in this build: it names "+
		"golang.org/x/net/ipv4 %q and math/rand/v2 %q, want [ipv4] and [rand]. gosec_imports.go replaces "+
		"github.com/securego/gosec/v2.versioningPackagePattern through a go:linkname, which no longer reaches "+
		"the pattern importName reads in the gosec this binary links: re-review the linkname against that "+
		"version, then rebuild heph-govet", ipv4, rand)
}
