package main

import (
	"reflect"
	"strings"
	"testing"

	"github.com/golangci/golangci-lint/v2/pkg/logutils"
)

// The globals linked with go:linkname are golangci-lint's. A bump that renames
// one leaves heph-govet's declaration unlinked (nil). installGlobalLogHooks then
// refuses, and this test names which. A swap shows as the wrong logger name.
func TestLinkedGlobalLoggersAreGolangcis(t *testing.T) {
	for _, g := range []struct {
		name string
		log  *logutils.StderrLog
		key  string
	}{
		{"golinters/internal.LinterLogger", linterLogger, logutils.DebugKeyLinter},
		{"goformatters/internal.FormatterLogger", formatterLogger, logutils.DebugKeyFormatter},
	} {
		if g.log == nil {
			t.Fatalf("%s is not linked: golangci-lint renamed or moved it", g.name)
		}
		got, err := fieldOf[string]("logutils.StderrLog", reflect.ValueOf(g.log).Elem(), "name")
		if err != nil {
			t.Fatal(err)
		}
		if got != g.key {
			t.Errorf("%s is the %q logger, want %q", g.name, got, g.key)
		}
	}
	if err := installGlobalLogHooks(); err != nil {
		t.Fatal(err)
	}
}

// A linter constructor's LinterLogger.Fatalf (golangci-lint's exit 3) is a
// refused config, exit 2, with golangci-lint's message. Without the hook it
// would exit 3 from inside golangci-lint. lintersdb builds every linter, so an
// invalid setting fails even for a linter that is not enabled, as in
// golangci-lint.
func TestLinterLoggerFatalfIsExitTwo(t *testing.T) {
	for _, c := range []struct {
		name, settings, want string
	}{
		{"exhaustruct bad regex", "    exhaustruct:\n      include: ['(']\n", "golangci-lint: [linter] exhaustruct configuration: compile include patterns"},
		{"thelper every option off", "    thelper:\n" +
			"      test: {first: false, name: false, begin: false}\n" +
			"      fuzz: {first: false, name: false, begin: false}\n" +
			"      benchmark: {first: false, name: false, begin: false}\n" +
			"      tb: {first: false, name: false, begin: false}\n",
			"golangci-lint: [linter] thelper: at least one option must be enabled"},
	} {
		t.Run(c.name, func(t *testing.T) {
			r := lintUnit(t, unit{importPath: "example.com/p", module: "example.com/p",
				files: map[string]string{"p.go": cleanSrc}, config: linterConfig("  settings:\n"+c.settings, "govet"),
			})
			if r.code != 2 || r.stdout != "" || !strings.Contains(r.stderr, "heph-govet: "+c.want) {
				t.Fatalf("want exit 2 with %q and no report; got exit %d\nstdout:\n%s\nstderr:\n%s", c.want, r.code, r.stdout, r.stderr)
			}
		})
	}
}
