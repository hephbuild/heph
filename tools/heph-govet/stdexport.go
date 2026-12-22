//go:debug installgoroot=all

package main

// The standard library's export data, from the cfg rather than `go list`
// (spec D57).
//
// revive type-checks each package with go/importer's gc importer
// (importer.Default, lint/package.go), and ruleguard falls back to it when its
// source importer fails. With no lookup function that importer finds a
// package through internal/exportdata.FindPkg, which calls go/build's Import
// with AllowBinary: a std package has no installed archive since Go 1.20, so
// FindPkg runs `$GOROOT/bin/go list -export` for it. In an analyze unit that
// meant one go process per std import, each compiling the package into the
// unit's empty GOCACHE: about 30 per unit for x/net/http2, seconds each.
//
// The cfg's PackageFile already holds every std package of the unit's
// transitive closure: the archives heph built with this toolchain for this
// platform, which the unit's own type check reads. heph-govet hands those to
// the importer instead:
//   - GODEBUG installgoroot=all (the go:debug line above, the binary's
//     default, never in a subprocess's environment) makes go/build name a std
//     package's archive, $GOROOT/pkg/<goos>_<goarch>/<path>.a, as before Go
//     1.20. FindPkg then stats that file and never runs go.
//   - build.Default.JoinPath, which go/build builds that name with, maps it to
//     the cfg's archive for <path>.
//
// A std package outside the unit's closure has no archive there: the import
// fails, as a non-std one already does (exemption E7), and no go runs.
// checkStdExportLookup refuses to run when go/build stops naming the archive,
// and TestStdExportSourceIsPinned pins the std code this rests on.

import (
	"errors"
	"fmt"
	"go/build"
	"os"
	"path/filepath"
	"strings"
)

// serveStdExports makes go/build name packageFile's archive for each std
// package of goroot that it maps, and checks that go/build asks. FindPkg
// reads only a name ending in .a (or .o): heph's archives do; another one (a
// build cache file, in tests) gets a .a symlink under gotmp.
func serveStdExports(goroot, gotmp string, packageFile map[string]string) error {
	archives := make(map[string]string, len(packageFile))
	for path, archive := range packageFile {
		archive, err := filepath.Abs(archive) // before enterModule moves the working directory
		if err != nil {
			return err
		}
		if !strings.HasSuffix(archive, ".a") {
			link := filepath.Join(gotmp, "stdexport", filepath.FromSlash(path)+".a")
			if err := os.MkdirAll(filepath.Dir(link), 0o755); err != nil {
				return err
			}
			if err := os.Symlink(archive, link); err != nil {
				return fmt.Errorf("link %s's export data: %w", path, err)
			}
			archive = link
		}
		archives[path] = archive
	}
	pkgDir := filepath.Join(filepath.Clean(goroot), "pkg") + string(filepath.Separator)
	build.Default.JoinPath = func(elem ...string) string {
		p := filepath.Join(elem...)
		// <goos>_<goarch>[_<suffix>]/<import path>.a
		rest, ok := strings.CutPrefix(p, pkgDir)
		if !ok || !strings.HasSuffix(rest, ".a") {
			return p
		}
		_, path, ok := strings.Cut(filepath.ToSlash(rest), "/")
		if !ok {
			return p
		}
		if archive, ok := archives[strings.TrimSuffix(path, ".a")]; ok {
			return archive
		}
		return p
	}
	return checkStdExportLookup()
}

// checkStdExportLookup proves the hook is reached: go/build names an
// installed archive for a std package. Without one, FindPkg would run
// `go list -export` for every std import again. It asks a GOROOT of its own,
// whose only package is `errors`, so it checks the Go release heph-govet was
// built with, whatever the staged toolchain holds.
func checkStdExportLookup() error {
	ctxt := build.Default
	ctxt.GOROOT = filepath.Join(string(filepath.Separator), "goroot")
	ctxt.GOPATH = ""
	ctxt.JoinPath = filepath.Join
	errorsDir := filepath.Join(ctxt.GOROOT, "src", "errors")
	ctxt.IsDir = func(p string) bool { return p == errorsDir }
	bp, _ := ctxt.Import("errors", "", build.FindOnly|build.AllowBinary)
	if bp == nil || !bp.Goroot || bp.PkgObj == "" {
		return errors.New("go/build names no archive for the standard library's `errors` under GODEBUG installgoroot=all, " +
			"so go/importer would run `go list -export` for every std import (spec D57): " +
			"heph-govet was built with a Go release stdexport.go does not support")
	}
	return nil
}
