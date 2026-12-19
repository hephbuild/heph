package main

import (
	"slices"
	"testing"
)

// -heph-run-go is golangci-lint's `run.go` (go.mod's `toolchain`), apart from
// the cfg's GoVersion (the type checker's, go.mod's `go`). revive skips
// range-val-address from Go 1.22 by run.go alone, so the flag decides the
// finding while the cfg's GoVersion (go1.24) stays.
func TestRunGoFlagIsRunGo(t *testing.T) {
	src := "package p\n\n// Addrs collects addresses.\nfunc Addrs(xs []int) []*int {\n\tvar out []*int\n" +
		"\tfor _, x := range xs {\n\t\tout = append(out, &x)\n\t}\n\treturn out\n}\n"
	cfg := linterConfig("  settings:\n    revive:\n      rules:\n        - name: range-val-address\n", "revive")
	for _, c := range []struct {
		args []string
		want []string
	}{
		{nil, nil},
		{[]string{"-heph-run-go=go1.21.13"}, []string{"revive example.com/p/p.go:7:21"}},
		{[]string{"-heph-run-go=go1.22rc1"}, nil},
	} {
		r := lintUnit(t, unit{importPath: "example.com/p", module: "example.com/p",
			files: map[string]string{"p.go": src}, config: cfg, args: c.args,
		})
		if got := posns(r.mustReport(t)); !slices.Equal(got, c.want) {
			t.Errorf("%q: got %q, want %q", c.args, got, c.want)
		}
	}
	if _, _, err := parseHephArgs([]string{"-heph-run-go="}); err == nil {
		t.Error("an empty -heph-run-go is accepted")
	}
}

// parseGoVersion is golangci-lint's (linked): the prerelease suffix goes.
func TestLinkedParseGoVersionIsGolangcis(t *testing.T) {
	for in, want := range map[string]string{"go1.22.5": "1.22.5", "go1.24rc1": "1.24", "1.21": "1.21"} {
		if got := parseGoVersion(in); got != want {
			t.Errorf("parseGoVersion(%q) = %q, want %q", in, got, want)
		}
	}
}
