package main

import (
	"runtime/debug"
	"testing"

	// heph-govet runs golangci-lint's own linters (spec D2). Imported here so
	// the module graph this test inspects is the one the binary links.
	_ "github.com/golangci/golangci-lint/v2/pkg/lint/lintersdb"
)

// golangciPins are the versions golangci-lint v2.14.0's go.mod requires for the
// modules whose analyzers heph-govet also links directly (spec D10). Module
// resolution takes the newest requirement in the graph, so a newer pin anywhere
// in heph-govet's go.mod would silently run different govet/staticcheck code
// than golangci-lint does. A golangci-lint bump moves these with it.
var golangciPins = map[string]string{
	"github.com/golangci/golangci-lint/v2": "v2.14.0",
	"golang.org/x/tools":                   "v0.50.0",
	"honnef.co/go/tools":                   "v0.8.1",
}

// TestDependencyPinsAreGolangcis is the D10 guard (spec A6): the build's
// resolved versions equal golangci-lint's.
func TestDependencyPinsAreGolangcis(t *testing.T) {
	info, ok := debug.ReadBuildInfo()
	if !ok {
		t.Fatal("no build info in the test binary")
	}
	got := map[string]string{}
	for _, d := range info.Deps {
		v := d.Version
		if d.Replace != nil {
			v = d.Replace.Version
		}
		got[d.Path] = v
	}
	for path, want := range golangciPins {
		if got[path] != want {
			t.Errorf("%s resolves to %q, want golangci-lint v2.14.0's %q", path, got[path], want)
		}
	}
}
