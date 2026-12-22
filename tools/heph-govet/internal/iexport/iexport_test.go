package iexport

import (
	"bytes"
	"crypto/sha256"
	"encoding/hex"
	"fmt"
	"go/ast"
	"go/constant"
	"go/parser"
	"go/token"
	"go/types"
	"io"
	"os"
	"os/exec"
	"path/filepath"
	"slices"
	"strings"
	"testing"

	"golang.org/x/tools/go/gcexportdata"
	"golang.org/x/tools/go/packages"
)

const (
	typesPath = "example.com/min/types"
	exprPath  = "example.com/min/expr"
)

// typesSrc is the package whose interfaces expr reaches: every unexported
// method below is its own, and *Struct has them all.
const typesSrc = `package types

type Type interface{ isType() }

type Struct struct{}

func (*Struct) isType()      {}
func (*Struct) Exported()    {}
func (*Struct) Get() int     { return 0 }

// Anonymous interfaces.
type Anon = interface{ isType() }

type Box struct{ F interface{ isType() } }

func Result() interface{ isType() } { return nil }

func Do[T interface{ isType() }](T) {}

type Con[T interface{ isType() }] struct{}

// Embedding.
type Embeds interface {
	Type
	Exported()
}

type EmbedsLiteral interface{ interface{ isType() } }

// No explicit methods.
type Empty interface{}

type Union interface{ ~int | ~string }

// Exported and unexported.
type Mixed interface {
	Exported()
	isType()
}

type Generic[T any] interface {
	isType()
	Get() T
}
`

// ifaceCase is a declaration X in package expr whose type leads to one of
// typesSrc's interfaces.
type ifaceCase struct {
	name string
	expr string // declares X
	// broken is whether x/tools' exporter gets it wrong.
	broken bool
	// notStruct is set when *Struct does not implement the interface.
	notStruct bool
}

var ifaceCases = []ifaceCase{
	{name: "defined type", expr: "type X types.Type", broken: true},
	// The original interface travels in expr's export data too, and is wrong there.
	{name: "defined type beside the original", expr: "type X types.Type\n\nfunc Use(types.Type) {}", broken: true},
	{name: "alias of an anonymous interface", expr: "type X = types.Anon"},
	{name: "defined from an alias of an anonymous interface", expr: "type X types.Anon", broken: true},
	{name: "struct field", expr: "var X = types.Box{}.F", broken: true},
	{name: "func result", expr: "var X = types.Result()", broken: true},
	{name: "own type parameter constraint", expr: "func X[T types.Anon](T) {}"},
	{name: "own constraint embedding it", expr: "func X[T interface{ types.Type }](T) {}"},
	{name: "embeds a named interface", expr: "type X types.Embeds"},
	{name: "embeds an interface literal", expr: "type X types.EmbedsLiteral", broken: true},
	{name: "empty", expr: "type X types.Empty"},
	{name: "union", expr: "type X interface{ types.Union }", notStruct: true},
	{name: "exported and unexported methods", expr: "type X types.Mixed", broken: true},
	{name: "instance of a generic interface", expr: "type X types.Generic[int]", broken: true},
}

// exporter writes a package's indexed export data, without the "i" tag.
type exporter func(io.Writer, *token.FileSet, *types.Package) error

// upstream is x/tools' own exporter.
func upstream(out io.Writer, fset *token.FileSet, pkg *types.Package) error {
	var buf bytes.Buffer
	if err := gcexportdata.Write(&buf, fset, pkg); err != nil {
		return err
	}
	data, ok := bytes.CutPrefix(buf.Bytes(), []byte("i"))
	if !ok {
		return fmt.Errorf("no indexed export data")
	}
	_, err := out.Write(data)
	return err
}

func checkSrc(t *testing.T, fset *token.FileSet, path, src string, imp types.Importer) *types.Package {
	t.Helper()
	f, err := parser.ParseFile(fset, path+"/p.go", src, 0)
	if err != nil {
		t.Fatal(err)
	}
	pkg, err := (&types.Config{Importer: imp}).Check(path, fset, []*ast.File{f}, nil)
	if err != nil {
		t.Fatalf("type-check %s: %v", path, err)
	}
	return pkg
}

type mapImporter map[string]*types.Package

func (m mapImporter) Import(path string) (*types.Package, error) {
	if p := m[path]; p != nil {
		return p, nil
	}
	return nil, fmt.Errorf("no package %q", path)
}

// problems exports the case's two packages with export and reads them back
// with x/tools' importer, expr first or last, as a package that imports both
// does. It returns what is wrong with the interfaces it finds there.
func (c ifaceCase) problems(t *testing.T, export exporter, exprFirst bool) []string {
	t.Helper()
	fset := token.NewFileSet()
	typesPkg := checkSrc(t, fset, typesPath, typesSrc, nil)
	exprPkg := checkSrc(t, fset, exprPath, "package expr\n\nimport \""+typesPath+"\"\n\n"+c.expr+"\n", mapImporter{typesPath: typesPkg})

	read := mapImporter{}
	readFset := token.NewFileSet()
	order := []*types.Package{typesPkg, exprPkg}
	if exprFirst {
		slices.Reverse(order)
	}
	for _, pkg := range order {
		data := bytes.NewBufferString("i")
		if err := export(data, fset, pkg); err != nil {
			t.Fatalf("export %s: %v", pkg.Path(), err)
		}
		if _, err := gcexportdata.Read(data, readFset, read, pkg.Path()); err != nil {
			t.Fatalf("read %s back: %v", pkg.Path(), err)
		}
	}

	var out []string
	strct := types.NewPointer(read[typesPath].Scope().Lookup("Struct").Type())
	check := func(what string, typ types.Type, implements bool) {
		iface := typ.Underlying().(*types.Interface)
		for m := range iface.Methods() {
			if got := m.Pkg().Path(); !m.Exported() && got != typesPath {
				out = append(out, fmt.Sprintf("%s's method %s belongs to %s", what, m.Name(), got))
			}
		}
		if types.Implements(strct, iface) != implements {
			out = append(out, fmt.Sprintf("*types.Struct implements %s: %v, want %v", what, !implements, implements))
		}
	}
	x := read[exprPath].Scope().Lookup("X")
	xt := x.Type()
	if sig, ok := xt.(*types.Signature); ok {
		xt = sig.TypeParams().At(0).Constraint()
	}
	check("expr.X", xt, !c.notStruct)
	check("types.Type", read[typesPath].Scope().Lookup("Type").Type(), true)
	return out
}

// TestUnexportedMethodsKeepTheirPackage: an interface's unexported methods
// belong to the package that declared them, whichever declaration of the
// exported package reaches the interface first.
func TestUnexportedMethodsKeepTheirPackage(t *testing.T) {
	for _, c := range ifaceCases {
		t.Run(c.name, func(t *testing.T) {
			for _, exprFirst := range []bool{true, false} {
				for _, p := range c.problems(t, IExportData, exprFirst) {
					t.Errorf("expr read first %v: %s", exprFirst, p)
				}
			}
		})
	}
}

// constCase is a declaration of a constant X.
type constCase struct {
	name string
	decl string
	// broken is whether x/tools' exporter gets it wrong.
	broken bool
}

// A float64 holds -0.5 exactly, and holds every typed constant once the type
// checker has rounded it. x/tools writes only the others as a fraction.
var constCases = []constCase{
	{name: "untyped", decl: "const X = -0.1", broken: true},
	{name: "untyped quotient", decl: "const X = -1.0 / 3", broken: true},
	{name: "untyped, exact in a float64", decl: "const X = -0.5"},
	{name: "untyped, positive", decl: "const X = 0.1"},
	{name: "typed", decl: "const X float64 = -0.1"},
	{name: "complex, real part", decl: "const X = -0.1 + 0.2i", broken: true},
	{name: "complex, imaginary part", decl: "const X = 0.1 - 0.2i", broken: true},
	{name: "complex, typed", decl: "const X complex128 = -0.1 - 0.2i"},
}

// problems exports the case's package with export, reads it back with x/tools'
// importer and returns what is wrong with X's value.
func (c constCase) problems(t *testing.T, export exporter) []string {
	t.Helper()
	fset := token.NewFileSet()
	pkg := checkSrc(t, fset, "example.com/c", "package c\n\n"+c.decl+"\n", nil)
	data := bytes.NewBufferString("i")
	if err := export(data, fset, pkg); err != nil {
		t.Fatalf("export: %v", err)
	}
	read, err := gcexportdata.Read(data, token.NewFileSet(), mapImporter{}, pkg.Path())
	if err != nil {
		t.Fatalf("read back: %v", err)
	}
	want := pkg.Scope().Lookup("X").(*types.Const).Val()
	got := read.Scope().Lookup("X").(*types.Const).Val()
	var out []string
	for _, part := range []struct {
		name string
		of   func(constant.Value) constant.Value
	}{{"real", constant.Real}, {"imaginary", constant.Imag}} {
		// The format's mantissa is 512 bits (about 154 digits), so a fraction
		// such as 1/3 comes back rounded.
		w, g := part.of(want), part.of(got)
		diff := constant.BinaryOp(g, token.SUB, w)
		limit := constant.BinaryOp(w, token.MUL, constant.MakeFromLiteral("1e-150", token.FLOAT, 0))
		if constant.Compare(abs(diff), token.GTR, abs(limit)) {
			out = append(out, fmt.Sprintf("%s part is %s, want %s", part.name, g, w))
		}
	}
	return out
}

func abs(v constant.Value) constant.Value {
	if constant.Sign(v) < 0 {
		return constant.UnaryOp(token.SUB, v, 0)
	}
	return v
}

// TestConstantsKeepTheirSign: a float or complex constant reads back with the
// value it was declared with.
func TestConstantsKeepTheirSign(t *testing.T) {
	for _, c := range constCases {
		t.Run(c.name, func(t *testing.T) {
			for _, p := range c.problems(t, IExportData) {
				t.Errorf("%s: %s", c.decl, p)
			}
		})
	}
}

// TestUpstreamStillHasTheBugs is the reason this package exists. It fails when
// the x/tools heph-govet resolves to has a fix: delete the package once it has
// both, as its doc says.
func TestUpstreamStillHasTheBugs(t *testing.T) {
	check := func(name string, got []string, broken bool) {
		if (len(got) > 0) != broken {
			t.Errorf("%s: x/tools' exporter gives %q, want it wrong: %v. If x/tools now has both fixes, delete internal/iexport and use its exporter again (see the package doc)", name, got, broken)
		}
	}
	for _, c := range ifaceCases {
		check("interface: "+c.name, c.problems(t, upstream, true), c.broken)
	}
	for _, c := range constCases {
		check("constant: "+c.name, c.problems(t, upstream), c.broken)
	}
}

// TestStdBytesAreUpstreams: the copy writes the bytes x/tools' exporter writes
// for every package of the standard library. None exports an interface or a
// constant the bugs touch; a Go release that adds one fails here with its
// name, and the difference must then be shown to be a fix's.
func TestStdBytesAreUpstreams(t *testing.T) {
	if _, err := exec.LookPath("go"); err != nil {
		t.Skip("no go on PATH")
	}
	pkgs, err := packages.Load(&packages.Config{Mode: packages.LoadAllSyntax}, "std")
	if err != nil {
		t.Fatal(err)
	}
	if len(pkgs) < 300 {
		t.Fatalf("loaded %d packages of the standard library, want at least 300", len(pkgs))
	}
	for _, p := range pkgs {
		if p.Types == types.Unsafe {
			continue
		}
		// Both exporters would write the same partial types.
		if p.IllTyped || len(p.Errors) > 0 {
			t.Errorf("%s did not load: %v", p.PkgPath, p.Errors)
			continue
		}
		checkUpstreamBytes(t, p.Fset, p.Types)
	}
}

// TestGenericAliasBytesAreUpstreams: the standard library exports no generic
// alias, which has its own tag and type parameter list in the format.
func TestGenericAliasBytesAreUpstreams(t *testing.T) {
	fset := token.NewFileSet()
	pkg := checkSrc(t, fset, "example.com/alias", `package alias

type Pair[K comparable, V any] struct {
	Key K
	Val V
}

type ByName[V any] = Pair[string, V]

type Set[K comparable] = map[K]struct{}

var X ByName[int]

func Names(ByName[bool]) Set[string] { return nil }
`, nil)
	checkUpstreamBytes(t, fset, pkg)
}

// checkUpstreamBytes fails unless the copy and x/tools' exporter write the
// same bytes for pkg.
func checkUpstreamBytes(t *testing.T, fset *token.FileSet, pkg *types.Package) {
	t.Helper()
	var want, got bytes.Buffer
	if err := upstream(&want, fset, pkg); err != nil {
		t.Errorf("%s: x/tools' exporter: %v", pkg.Path(), err)
		return
	}
	if err := IExportData(&got, fset, pkg); err != nil {
		t.Errorf("%s: %v", pkg.Path(), err)
		return
	}
	if !bytes.Equal(got.Bytes(), want.Bytes()) {
		t.Errorf("%s: %d bytes differ from x/tools' %d", pkg.Path(), got.Len(), want.Len())
	}
}

// TestCopiedSourceIsPinned: a bump that changes a file this package copies
// fails here until the copy is reviewed against it, or deleted. iimport.go is
// also the reader of what this package writes.
func TestCopiedSourceIsPinned(t *testing.T) {
	out, err := exec.Command("go", "list", "-m", "-f", "{{.Dir}}", "golang.org/x/tools").Output()
	if err != nil {
		t.Fatalf("locate golang.org/x/tools: %v", err)
	}
	dir := filepath.Join(strings.TrimSpace(string(out)), "internal", "gcimporter")
	for file, want := range map[string]string{
		"iexport.go":     "95293d53f1e7e44ea3d0f5e8461b4b8a960c0d4818f78eb1db91611e683f73e9",
		"iimport.go":     "843c9b625c86121d8e4424638e1d69e289feeb429df9f9f8f298ac1f4cc7a969",
		"predeclared.go": "c749f1f8f79b08ec0ff11e963f54b264e2edcf1d8a79e654c9776a550e0f936a",
	} {
		data, err := os.ReadFile(filepath.Join(dir, file))
		if err != nil {
			t.Fatal(err)
		}
		sum := sha256.Sum256(data)
		if got := hex.EncodeToString(sum[:]); got != want {
			t.Errorf("x/tools' internal/gcimporter/%s changed (sha256 %s): delete internal/iexport if it has the fix (see the package doc), else review the copy against it and update the pin", file, got)
		}
	}
}
