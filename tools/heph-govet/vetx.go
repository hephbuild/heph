package main

// Synthesized vetx files for imports heph has no facts for.
//
// unitchecker (x/tools ≥ v0.50) reads each direct import's *types* from its
// PackageVetx file, the same file that carries its analysis facts; the cfg's
// PackageFile (compiled archive) map is no longer read. heph produces a vetx file
// only for the packages it lints itself, so the standard library, and any
// dependency in a module that does not opt into linting, has an archive but no
// vetx file. unitchecker then fails outright:
//
//	could not import net/http (no package vetx file for "net/http")
//
// Before unitchecker runs, heph-govet writes a vetx file for each such direct
// import: its types are read from the archive, and its facts are empty, which is
// the "no facts for this dependency" that unitchecker treated a missing entry as
// before. The run gets the cfg with those entries added; the file heph wrote is
// left as is.

import (
	"bytes"
	"encoding/binary"
	"encoding/json"
	"fmt"
	"go/importer"
	"go/parser"
	"go/token"
	"go/types"
	"io"
	"os"
	"path/filepath"
	"strconv"

	"golang.org/x/tools/go/analysis/unitchecker"

	"github.com/heph/tools/heph-govet/internal/iexport"
)

// vetxMagic and the layout below mirror unitchecker's (unexported) vetx format:
// "vetx", little-endian uint32 lengths of the types and facts sections, then the
// sections themselves. Types are indexed export data (iexport.IExportData).
const (
	vetxMagic     = "vetx"
	vetxHeaderLen = 12
)

// synthDir is the directory, beside the cfg, that holds the synthesized files.
const synthDir = "heph-govet-vetx"

// withVetxForEveryImport returns the cfg at cfgPath, decoded as unitchecker
// decodes it, with a PackageVetx entry for every direct import of the package
// and goVersion as its GoVersion if it carries none (goVersion "" leaves it
// empty). The file at cfgPath is not changed.
func withVetxForEveryImport(cfgPath, goVersion string) (*unitchecker.Config, error) {
	data, err := os.ReadFile(cfgPath)
	if err != nil {
		return nil, fmt.Errorf("read unitchecker cfg: %w", err)
	}
	var cfg unitchecker.Config
	if err := json.Unmarshal(data, &cfg); err != nil {
		return nil, fmt.Errorf("decode unitchecker cfg %s: %w", cfgPath, err)
	}

	missing, err := importsWithoutVetx(&cfg)
	if err != nil {
		return nil, err
	}
	if cfg.GoVersion == "" {
		cfg.GoVersion = goVersion
	}
	if len(missing) == 0 {
		return &cfg, nil
	}

	out := filepath.Join(filepath.Dir(cfgPath), synthDir)
	if err := os.MkdirAll(out, 0o755); err != nil {
		return nil, fmt.Errorf("create %s: %w", out, err)
	}
	fset := token.NewFileSet()
	imp := importer.ForCompiler(fset, "gc", func(path string) (io.ReadCloser, error) {
		file, ok := cfg.PackageFile[path]
		if !ok {
			return nil, fmt.Errorf("no package file for %q", path)
		}
		return os.Open(file)
	})
	if cfg.PackageVetx == nil {
		cfg.PackageVetx = map[string]string{}
	}
	for i, pkgPath := range missing {
		pkg, err := imp.Import(pkgPath)
		if err != nil {
			return nil, fmt.Errorf("load types of %q from its archive: %w", pkgPath, err)
		}
		file := filepath.Join(out, strconv.Itoa(i)+".vetx")
		if err := writeTypesOnlyVetx(fset, pkg, file); err != nil {
			return nil, fmt.Errorf("write vetx file for %q: %w", pkgPath, err)
		}
		cfg.PackageVetx[pkgPath] = file
	}
	return &cfg, nil
}

// importsWithoutVetx returns the package paths of the direct imports that have a
// compiled archive but no vetx file, in first-seen order. Direct imports are the
// only ones unitchecker reads a vetx file for (types of indirect ones travel in
// the direct imports' export data), so the transitive set is never loaded.
func importsWithoutVetx(cfg *unitchecker.Config) ([]string, error) {
	fset := token.NewFileSet()
	seen := map[string]bool{}
	var missing []string
	for _, name := range cfg.GoFiles {
		f, err := parser.ParseFile(fset, name, nil, parser.ImportsOnly)
		if err != nil {
			return nil, fmt.Errorf("read imports of %s: %w", name, err)
		}
		for _, spec := range f.Imports {
			ip, err := strconv.Unquote(spec.Path.Value)
			if err != nil {
				return nil, fmt.Errorf("import path %s in %s: %w", spec.Path.Value, name, err)
			}
			pkgPath, ok := cfg.ImportMap[ip]
			if !ok {
				pkgPath = ip // unitchecker reports the unresolved import itself
			}
			if pkgPath == "unsafe" || seen[pkgPath] {
				continue
			}
			seen[pkgPath] = true
			if _, ok := cfg.PackageVetx[pkgPath]; ok {
				continue
			}
			if _, ok := cfg.PackageFile[pkgPath]; ok {
				missing = append(missing, pkgPath)
			}
		}
	}
	return missing, nil
}

// writeTypesOnlyVetx writes pkg's types as a vetx file with an empty facts
// section, which unitchecker decodes as "no facts".
func writeTypesOnlyVetx(fset *token.FileSet, pkg *types.Package, filename string) error {
	data, err := encodeVetx(fset, pkg, nil)
	if err != nil {
		return err
	}
	return os.WriteFile(filename, data, 0o644)
}

// encodeVetx returns a vetx file of pkg's types, positions from fset, and of
// facts, an encoded facts section. Every facts file heph-govet writes comes
// from here: the types are internal/iexport's, because the exporter of the
// x/tools heph-govet is pinned to writes some of them wrong.
func encodeVetx(fset *token.FileSet, pkg *types.Package, facts []byte) ([]byte, error) {
	var buf bytes.Buffer
	buf.WriteString(vetxMagic)
	var lens [8]byte
	buf.Write(lens[:]) // set below
	if err := iexport.IExportData(&buf, fset, pkg); err != nil {
		return nil, fmt.Errorf("export types: %w", err)
	}
	typesLen := buf.Len() - vetxHeaderLen
	buf.Write(facts)
	data := buf.Bytes()
	binary.LittleEndian.PutUint32(data[4:8], uint32(typesLen))
	binary.LittleEndian.PutUint32(data[8:12], uint32(len(facts)))
	return data, nil
}
