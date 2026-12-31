package main

import (
	"bytes"
	"errors"
	"io/fs"
	"maps"
	"net/http"
	"net/http/httptest"
	"os"
	"os/exec"
	"path/filepath"
	"slices"
	"strings"
	"sync/atomic"
	"testing"
)

const stagingGoMod = "module example.com/p\n\ngo 1.24\n"

// stagingUnit is one package over p.go, with root's go.mod and config.
func stagingUnit(config *string, src string) unit {
	return unit{importPath: "example.com/p", module: "example.com/p", config: config,
		files: map[string]string{"p.go": src}, extra: map[string]string{"go.mod": stagingGoMod}}
}

// A linter that reads the toolchain or go.mod, run without them, is refused by
// name (exit 2). Without the refusal it would run and silently lose its input.
func TestToolchainLintersNeedTheStagedToolchain(t *testing.T) {
	for _, name := range toolchainLinters {
		t.Run(name, func(t *testing.T) {
			u := stagingUnit(linterConfig("", name), "package p\n")
			u.bare = true
			r := lintUnit(t, u)
			if r.code != 2 || r.stdout != "" {
				t.Fatalf("exit %d, stdout %q; want exit 2 and no report\nstderr:\n%s", r.code, r.stdout, r.stderr)
			}
			if want := "linter `" + name + "` reads the Go toolchain"; !strings.Contains(r.stderr, want) {
				t.Errorf("stderr does not say %q:\n%s", want, r.stderr)
			}
		})
	}
}

// The staged go runs in the pinned environment, whatever the runner's holds.
// The GOFLAGS, GOWORK, GOTOOLCHAIN and GOENV set here would each fail the
// `go list -m` of gomoddirectives. Its report of the local replace shows that
// none got through.
func TestStagedToolchainEnvironmentIsPinned(t *testing.T) {
	u := stagingUnit(linterConfig("", "gomoddirectives"), "package p\n")
	u.extra["go.mod"] = stagingGoMod + "\nrequire example.com/x v0.0.0\n\nreplace example.com/x => ./x\n"
	u.extra["x/go.mod"] = "module example.com/x\n\ngo 1.24\n"
	u.env = append(os.Environ(), "GOFLAGS=-mod=vendor", "GOWORK="+filepath.Join(t.TempDir(), "go.work"),
		"GOTOOLCHAIN=go1.999.0", "GOENV="+filepath.Join(t.TempDir(), "env"), "GOPROXY=https://proxy.invalid")
	r := lintUnit(t, u)
	var got []string
	for _, f := range r.mustReport(t).all() {
		got = append(got, f.File+": "+f.Message)
	}
	if want := "go.mod: local replacement are not allowed: example.com/x"; !strings.Contains(strings.Join(got, "\n"), want) {
		t.Fatalf("findings %q do not include %q\nstderr:\n%s", got, want, r.stderr)
	}
}

// The staged go that gomoddirectives runs (`go list -m -json`) reaches neither
// the runner's proxy nor the go/env file at GOENV's default location. Each
// case fails when its pin is removed from pinToolchainEnv. Without GOPROXY=off,
// go asks the proxy for `master`. Without GOENV=off, go reads -mod=vendor from
// the file, because the pinned GOFLAGS is empty, and `go list` fails.
func TestStagedToolchainReadsNoProxyNorGoEnvFile(t *testing.T) {
	var hits atomic.Int64
	proxy := httptest.NewServer(http.HandlerFunc(func(w http.ResponseWriter, r *http.Request) {
		hits.Add(1)
		http.NotFound(w, r)
	}))
	defer proxy.Close()

	// The go/env file at os.UserConfigDir()/go/env, for macOS's HOME and
	// Linux's XDG_CONFIG_HOME alike.
	home, xdg := t.TempDir(), t.TempDir()
	goenv := "GOFLAGS=-mod=vendor\nGOPROXY=" + proxy.URL + "\n"
	for _, dir := range []string{filepath.Join(home, "Library", "Application Support"), xdg} {
		writeGo(t, filepath.Join(dir, "go", "env"), goenv)
	}
	var env []string
	for _, kv := range os.Environ() {
		if !strings.HasPrefix(kv, "GO") {
			env = append(env, kv)
		}
	}
	env = append(env, "HOME="+home, "XDG_CONFIG_HOME="+xdg, "GOPROXY="+proxy.URL)

	t.Run("proxy", func(t *testing.T) {
		u := stagingUnit(linterConfig("", "gomoddirectives"), "package p\n")
		u.extra["go.mod"] = stagingGoMod + "\nrequire example.com/x master\n"
		u.env = env
		r := lintUnit(t, u)
		if n := hits.Load(); n != 0 {
			t.Fatalf("the staged go sent %d request(s) to the runner's GOPROXY\nstderr:\n%s", n, r.stderr)
		}
	})
	t.Run("go/env file", func(t *testing.T) {
		u := stagingUnit(linterConfig("", "gomoddirectives"), "package p\n")
		u.extra["go.mod"] = stagingGoMod + "\nrequire example.com/x v0.0.0\n\nreplace example.com/x => ./x\n"
		u.extra["x/go.mod"] = "module example.com/x\n\ngo 1.24\n"
		u.env = env
		r := lintUnit(t, u)
		if r.code != 0 {
			t.Fatalf("exit %d: the staged go read the go/env file's GOFLAGS=-mod=vendor\nstderr:\n%s", r.code, r.stderr)
		}
		var got []string
		for _, f := range r.mustReport(t).all() {
			got = append(got, f.File+": "+f.Message)
		}
		if want := "go.mod: local replacement are not allowed: example.com/x"; !slices.Contains(got, want) {
			t.Fatalf("findings %q do not include %q\nstderr:\n%s", got, want, r.stderr)
		}
	})
}

// The staged go that gomoddirectives runs writes nothing under the runner's
// home. The go command keeps telemetry counters under
// os.UserConfigDir (HOME's Library/Application Support on macOS,
// XDG_CONFIG_HOME on Linux); heph-govet gives it a home under -heph-gotmp.
func TestStagedToolchainWritesNothingUnderTheRunnersHome(t *testing.T) {
	home, xdg := t.TempDir(), t.TempDir()
	u := stagingUnit(linterConfig("", "gomoddirectives"), "package p\n")
	u.extra["go.mod"] = stagingGoMod + "\nrequire example.com/x v0.0.0\n\nreplace example.com/x => ./x\n"
	u.extra["x/go.mod"] = "module example.com/x\n\ngo 1.24\n"
	u.env = append(os.Environ(), "HOME="+home, "XDG_CONFIG_HOME="+xdg)
	r := lintUnit(t, u)
	// The staged go ran: gomoddirectives read `go list -m`.
	if got := r.mustReport(t).all(); len(got) != 1 || got[0].Linter != "gomoddirectives" {
		t.Fatalf("want gomoddirectives' local replace, got %+v\nstderr:\n%s", got, r.stderr)
	}
	for _, dir := range []string{home, xdg} {
		err := filepath.WalkDir(dir, func(p string, d fs.DirEntry, err error) error {
			if err == nil && p != dir {
				t.Errorf("the staged go wrote %s", p)
			}
			return err
		})
		if err != nil {
			t.Fatal(err)
		}
	}
}

// The staged go keeps no telemetry. Every staged run starts go at least once:
// gci's constructor asks `go env -json GOMOD`. In a fresh home the default
// telemetry mode is local, which makes go write counters and start a detached
// sidecar (`go "** telemetry **"`). The sidecar has its own session and works
// in local/ of the telemetry dir. It outlives the run and keeps writing under
// -heph-gotmp while heph removes that directory. It starts only once local/
// exists, so a telemetry dir that holds only its mode file also proves that no
// process was left behind.
func TestStagedToolchainKeepsNoTelemetry(t *testing.T) {
	goroot, log := loggingGoroot(t)
	root, gotmp := t.TempDir(), t.TempDir()
	u := stagingUnit(linterConfig("", "gomoddirectives"), "package p\n")
	u.args = []string{"-heph-goroot=" + goroot, "-heph-gomod=" + filepath.Join(root, "go.mod"), "-heph-gotmp=" + gotmp}
	r := lintUnitIn(t, root, u)
	r.mustReport(t)
	if calls, err := os.ReadFile(log); err != nil || len(calls) == 0 {
		t.Fatalf("the staged go never ran (%v), so this test proves nothing", err)
	}
	err := filepath.WalkDir(gotmp, func(p string, d fs.DirEntry, err error) error {
		if err != nil {
			return err
		}
		dir := filepath.Dir(p)
		if filepath.Base(dir) == "telemetry" && filepath.Base(filepath.Dir(dir)) == "go" && d.Name() != "mode" {
			t.Errorf("the staged go kept telemetry: %s", p)
			return fs.SkipDir
		}
		return nil
	})
	if err != nil {
		t.Fatal(err)
	}
}

// gomodguard runs `go env -json` with GOPROXY=off and reads the staged
// go.mod: an import of a blocked module is reported.
func TestGomodguardRunsOffline(t *testing.T) {
	root := t.TempDir()
	files := map[string]string{
		"go.mod":     stagingGoMod + "\nrequire example.com/dep v0.0.0\n\nreplace example.com/dep => ./dep\n",
		"dep/go.mod": "module example.com/dep\n\ngo 1.24\n",
		"dep/dep.go": "package dep\n\nconst X = 1\n",
	}
	for name, body := range files {
		writeGo(t, filepath.Join(root, name), body)
	}
	cmd := exec.Command("go", "list", "-export", "-f", "{{.Export}}", "example.com/dep")
	cmd.Dir = root
	cmd.Env = goEnv()
	out, err := cmd.Output()
	if err != nil {
		t.Fatalf("go list -export: %v", err)
	}
	u := stagingUnit(linterConfig("  settings:\n    gomodguard:\n      blocked:\n        modules:\n"+
		"          - example.com/dep:\n              reason: test\n", "gomodguard"),
		"package p\n\nimport \"example.com/dep\"\n\nvar _ = dep.X\n")
	u.extra = nil // root's go.mod above
	u.packages = map[string]string{"example.com/dep": strings.TrimSpace(string(out))}
	r := lintUnitIn(t, root, u)
	findings := r.mustReport(t).all()
	if len(findings) != 1 || findings[0].Linter != "gomodguard" || !strings.Contains(findings[0].Message, "example.com/dep") {
		t.Fatalf("want gomodguard's blocked import, got %+v\nstderr:\n%s", findings, r.stderr)
	}
}

// Each year token is refused, and the message names the token and what to use
// instead. A template with a fixed year, or a YEAR the config defines, runs.
func TestGoheaderYearTokensAreRefused(t *testing.T) {
	cfg := func(settings string) *string {
		return linterConfig("  settings:\n    goheader:\n"+settings, "goheader")
	}
	src := "// Copyright 2024 Acme\n\npackage p\n"
	for _, tc := range []struct{ name, settings, token string }{
		{"year", "      template: 'Copyright {{ YEAR }} Acme'\n", "YEAR"},
		{"year-range", "      template: 'Copyright {{year-range}} Acme'\n", "YEAR-RANGE"},
		{"mod-year", "      template: 'Copyright {{ MOD-YEAR }} Acme'\n", "MOD-YEAR"},
		{"mod-year-range", "      template: 'Copyright {{ MOD-YEAR-RANGE }} Acme'\n", "MOD-YEAR-RANGE"},
		{"in a value", "      values:\n        const:\n          HOLDER: 'Acme {{ YEAR }}'\n" +
			"      template: 'Copyright {{ HOLDER }}'\n", "YEAR"},
		{"mod-year defined", "      values:\n        const:\n          MOD-YEAR: '2024'\n" +
			"      template: 'Copyright {{ MOD-YEAR }} Acme'\n", "MOD-YEAR"},
	} {
		t.Run(tc.name, func(t *testing.T) {
			r := lintUnit(t, stagingUnit(cfg(tc.settings), src))
			if r.code != 2 || r.stdout != "" {
				t.Fatalf("exit %d, stdout %q; want exit 2\nstderr:\n%s", r.code, r.stdout, r.stderr)
			}
			for _, want := range []string{"`{{ " + tc.token + " }}`", ".golangci.yml:", "regexp"} {
				if !strings.Contains(r.stderr, want) {
					t.Errorf("stderr does not say %q:\n%s", want, r.stderr)
				}
			}
		})
	}
	for _, tc := range []struct{ name, settings string }{
		{"plain", "      template: 'Copyright 2024 Acme'\n"},
		{"year defined", "      values:\n        regexp:\n          YEAR: '20\\d\\d'\n" +
			"      template: 'Copyright {{ YEAR-RANGE }} Acme'\n"},
	} {
		t.Run(tc.name, func(t *testing.T) {
			r := lintUnit(t, stagingUnit(cfg(tc.settings), src))
			if got := r.mustReport(t).all(); len(got) != 0 {
				t.Errorf("want no findings, got %+v", got)
			}
		})
	}
	// The template file is read for its tokens too.
	u := stagingUnit(cfg("      template-path: header.txt\n"), src)
	u.extra["header.txt"] = "Copyright {{ YEAR }} Acme\n"
	if r := lintUnit(t, u); r.code != 2 || !strings.Contains(r.stderr, "`{{ YEAR }}`") {
		t.Errorf("template-path's YEAR: exit %d, want 2\nstderr:\n%s", r.code, r.stderr)
	}
}

// A relative goheader template-path resolves against the module root, where
// golangci-lint runs. heph runs heph-govet in the package's directory, and
// stages no toolchain for a config with only goheader, which does not read
// one. So -heph-module-dir alone makes the module root the working directory.
func TestGoheaderTemplatePathIsRelativeToTheModuleRoot(t *testing.T) {
	u := stagingUnit(linterConfig("  settings:\n    goheader:\n      template-path: header.txt\n", "goheader"),
		"// Copyright 2023 Other\n\npackage p\n")
	u.extra["header.txt"] = "Copyright 2024 Acme\n"
	u.bare = true
	r := lintUnit(t, u)
	got := r.mustReport(t).all()
	if len(got) != 1 || got[0].Linter != "goheader" {
		t.Fatalf("want one goheader finding, got %+v\nstderr:\n%s", got, r.stderr)
	}
}

// -heph-module-dir and -heph-gomod both name the module root, so a pair that
// disagrees is refused (exit 2) before anything runs; an empty one is
// refused too.
func TestModuleDirMustAgreeWithTheStagedGoMod(t *testing.T) {
	u := stagingUnit(linterConfig("", "govet"), "package p\n")
	u.args = []string{"-heph-module-dir=" + t.TempDir()}
	r := lintUnit(t, u)
	if r.code != 2 || r.stdout != "" || !strings.Contains(r.stderr, "is not in -heph-module-dir") {
		t.Fatalf("exit %d, stdout %q; want exit 2 naming the mismatch\nstderr:\n%s", r.code, r.stdout, r.stderr)
	}
	// The same directory spelled differently is the same root.
	if _, _, err := parseHephArgs([]string{"-heph-module-dir=/ws/m/", "-heph-gomod=/ws/x/../m/go.mod"}); err != nil {
		t.Errorf("an agreeing pair is refused: %v", err)
	}
	if _, _, err := parseHephArgs([]string{"-heph-module-dir="}); err == nil {
		t.Error("an empty -heph-module-dir is accepted")
	}
}

const ruleguardConfig = "  settings:\n    gocritic:\n      enabled-checks: [ruleguard]\n" +
	"      settings:\n        ruleguard:\n          rules: '%s'\n"

func ruleguardUnit(rules string, files map[string]string) unit {
	u := stagingUnit(linterConfig(strings.Replace(ruleguardConfig, "%s", rules, 1), "gocritic"),
		"package p\n\nimport \"fmt\"\n\nfunc F() { fmt.Println(1) }\n")
	for name, body := range files {
		u.extra[name] = body
	}
	return u
}

const ruleFile = "//go:build ruleguard\n\npackage gorules\n\nimport \"github.com/quasilyte/go-ruleguard/dsl\"\n\n" +
	"func noPrintln(m dsl.Matcher) {\n\tm.Match(`fmt.Println($*_)`).Report(`no Println`)\n}\n"

// The embedded DSL is, file for file, the module that heph-govet's own module
// graph selects. A go-ruleguard bump that changes the DSL fails here until the
// copy is refreshed.
func TestEmbeddedRuleguardDSLIsPinned(t *testing.T) {
	out, err := exec.Command("go", "list", "-m", "-f", "{{.Dir}} {{.Version}}", ruleguardDSLPath).Output()
	if err != nil {
		t.Fatalf("locate %s: %v", ruleguardDSLPath, err)
	}
	dir, version, _ := strings.Cut(strings.TrimSpace(string(out)), " ")
	want := map[string][]byte{}
	err = filepath.WalkDir(dir, func(p string, d fs.DirEntry, err error) error {
		if err != nil || d.IsDir() || d.Name() == "go.mod" {
			return err
		}
		rel, _ := filepath.Rel(dir, p)
		want[filepath.ToSlash(rel)], err = os.ReadFile(p)
		return err
	})
	if err != nil {
		t.Fatal(err)
	}
	got := map[string][]byte{}
	err = fs.WalkDir(ruleguardDSL, "_ruleguarddsl", func(p string, d fs.DirEntry, err error) error {
		if err != nil || d.IsDir() {
			return err
		}
		got[strings.TrimSuffix(strings.TrimPrefix(p, "_ruleguarddsl/"), ".txt")], err = ruleguardDSL.ReadFile(p)
		return err
	})
	if err != nil {
		t.Fatal(err)
	}
	for _, f := range slices.Sorted(maps.Keys(want)) {
		if !bytes.Equal(got[f], want[f]) {
			t.Errorf("_ruleguarddsl/%s differs from %s@%s: copy the module's sources into _ruleguarddsl, with a .txt suffix", f, ruleguardDSLPath, version)
		}
	}
	for f := range got {
		if _, ok := want[f]; !ok {
			t.Errorf("_ruleguarddsl/%s is not in %s@%s", f, ruleguardDSLPath, version)
		}
	}
}

// A rule file's DSL import resolves in the sandbox (no proxy, an empty
// module cache), from the copy heph-govet embeds, and its rule reports. The
// module's go.mod requiring the DSL, as a real one does, changes nothing.
func TestRuleguardRuleReports(t *testing.T) {
	for name, gomod := range map[string]string{
		"no require": stagingGoMod,
		"require":    stagingGoMod + "\nrequire github.com/quasilyte/go-ruleguard/dsl v0.3.22\n",
	} {
		t.Run(name, func(t *testing.T) {
			u := ruleguardUnit("rules/*.go", map[string]string{"rules/rules.go": ruleFile})
			u.extra["go.mod"] = gomod
			r := lintUnit(t, u)
			if r.code != 0 || !strings.Contains(r.stdout, `"message":"ruleguard: no Println"`) {
				t.Fatalf("exit %d, want 0 with the rule's finding in the report\nstdout:\n%s\nstderr:\n%s", r.code, r.stdout, r.stderr)
			}
		})
	}
}

// A rule file runs against the staged GOROOT. A rule file that ruleguard
// cannot load fails the run instead of being skipped, because heph-govet sets
// `failOn: all` whatever the config says. A rule bundle import is refused.
func TestRuleguardFailsClosed(t *testing.T) {
	// An import error only: `failOn: dsl` would skip the file and lint
	// without it; heph-govet's `all` fails the run.
	bad := strings.Replace(ruleFile, "import \"github.com/quasilyte/go-ruleguard/dsl\"",
		"import (\n\t\"github.com/quasilyte/go-ruleguard/dsl\"\n\t_ \"nosuchstdpkg\"\n)", 1)
	u := ruleguardUnit("rules/*.go", map[string]string{"rules/rules.go": bad})
	u.config = cfgBody(*u.config + "          failOn: dsl\n")
	r := lintUnit(t, u)
	if r.code == 0 || !strings.Contains(r.stderr, "ruleguard init error") {
		t.Fatalf("a rule file ruleguard cannot load must fail the run, got exit %d\nstdout:\n%s\nstderr:\n%s",
			r.code, r.stdout, r.stderr)
	}

	bundle := strings.Replace(ruleFile, "import \"github.com/quasilyte/go-ruleguard/dsl\"",
		"import (\n\t\"github.com/quasilyte/go-ruleguard/dsl\"\n\tquasilyterules \"github.com/quasilyte/ruleguard-rules-test\"\n)", 1) +
		"\nfunc init() { dsl.ImportRules(\"\", quasilyterules.Bundle) }\n"
	r = lintUnit(t, ruleguardUnit("rules.go", map[string]string{"rules.go": bundle}))
	if r.code != 2 || !strings.Contains(r.stderr, "rule bundles are not supported") ||
		!strings.Contains(r.stderr, "github.com/quasilyte/ruleguard-rules-test") {
		t.Fatalf("a rule bundle import: exit %d, want 2 naming it\nstderr:\n%s", r.code, r.stderr)
	}
}

// A file the config names outside the workspace is refused, whether
// named by an absolute path, by `..` or through a symlink.
func TestNamedFilesOutsideTheWorkspaceAreRefused(t *testing.T) {
	outside := t.TempDir()
	writeGo(t, filepath.Join(outside, "rules.go"), ruleFile)
	writeGo(t, filepath.Join(outside, "header.txt"), "Copyright 2024 Acme\n")
	writeGo(t, filepath.Join(outside, "x", "go.mod"), "module example.com/x\n\ngo 1.24\n")

	check := func(t *testing.T, root string, u unit, want string) {
		t.Helper()
		r := lintUnitIn(t, root, u)
		if r.code != 2 || !strings.Contains(r.stderr, "outside the workspace") || !strings.Contains(r.stderr, want) {
			t.Fatalf("exit %d, want 2 naming %q outside the workspace\nstderr:\n%s", r.code, want, r.stderr)
		}
	}
	t.Run("ruleguard absolute", func(t *testing.T) {
		check(t, t.TempDir(), ruleguardUnit(filepath.Join(outside, "*.go"), nil), "ruleguard.rules")
	})
	t.Run("ruleguard dotdot", func(t *testing.T) {
		parent := t.TempDir()
		writeGo(t, filepath.Join(parent, "rules.go"), ruleFile)
		root := filepath.Join(parent, "ws")
		check(t, root, ruleguardUnit("../rules.go", nil), "../rules.go")
	})
	t.Run("ruleguard symlink", func(t *testing.T) {
		root := t.TempDir()
		if err := os.Symlink(filepath.Join(outside, "rules.go"), filepath.Join(root, "rules.go")); err != nil {
			t.Fatal(err)
		}
		check(t, root, ruleguardUnit("rules.go", nil), "a symlink to")
	})
	t.Run("goheader template-path", func(t *testing.T) {
		u := stagingUnit(linterConfig("  settings:\n    goheader:\n      template-path: "+
			filepath.Join(outside, "header.txt")+"\n", "goheader"), "package p\n")
		check(t, t.TempDir(), u, "template-path")
	})
	t.Run("gomodguard_v2 local replace", func(t *testing.T) {
		parent := t.TempDir()
		writeGo(t, filepath.Join(parent, "x", "go.mod"), "module example.com/x\n\ngo 1.24\n")
		u := stagingUnit(linterConfig("", "gomodguard_v2"), "package p\n")
		u.extra["go.mod"] = stagingGoMod + "\nrequire example.com/x v0.0.0\n\nreplace example.com/x => ../x\n"
		check(t, filepath.Join(parent, "ws"), u, "gomodguard_v2")
	})
	t.Run("inside passes", func(t *testing.T) {
		u := stagingUnit(linterConfig("  settings:\n    goheader:\n      template-path: ${config-path}/h.txt\n",
			"goheader"), "// Copyright 2023 Acme\n\npackage p\n")
		u.extra["h.txt"] = "Copyright 2024 Acme\n"
		got := lintUnit(t, u).mustReport(t).all()
		if len(got) != 1 || got[0].Linter != "goheader" {
			t.Fatalf("want goheader's finding from the template inside, got %+v", got)
		}
	})
}

// gocritic type-checks its embedded rules against the staged GOROOT's
// `fmt`, and reports.
func TestGocriticRunsOnTheStagedGoroot(t *testing.T) {
	r := lintUnit(t, stagingUnit(linterConfig("", "gocritic"),
		"package p\n\nfunc F(x int) int {\n\tx = x + 1\n\treturn x\n}\n"))
	got := r.mustReport(t).all()
	if len(got) != 1 || got[0].Linter != "gocritic" || !strings.Contains(got[0].Message, "assignOp") {
		t.Fatalf("want gocritic's assignOp, got %+v\nstderr:\n%s", got, r.stderr)
	}
}

// Whatever the config's `failOn`, ruleguard's becomes `all`.
func TestRuleguardFailOnIsForced(t *testing.T) {
	lc, err := loadYAML(t, "version: \"2\"\nlinters:\n  settings:\n    gocritic:\n      settings:\n"+
		"        ruleguard:\n          rules: r.go\n          failOn: dsl\n          failOnError: false\n")
	if err != nil {
		t.Fatal(err)
	}
	forceRuleguardFailOn(lc.cfg)
	params := lc.cfg.Linters.Settings.Gocritic.SettingsPerCheck["ruleguard"]
	var failOn []string
	for k, v := range params {
		if strings.EqualFold(k, "failOn") {
			failOn = append(failOn, k+"="+v.(string))
		}
	}
	if len(failOn) != 1 || failOn[0] != "failon=all" {
		t.Fatalf("ruleguard's failOn settings are %q, want [failon=all]", failOn)
	}
}

// heph-govet built as CI builds it (package.sh, -trimpath) carries no path of
// the build host: not its module directory, and not its GOROOT. That is why
// the toolchain comes from -heph-goroot.
func TestTrimpathBuildHasNoHostPath(t *testing.T) {
	if testing.Short() {
		t.Skip("builds heph-govet")
	}
	bin := filepath.Join(t.TempDir(), "heph-govet")
	cmd := exec.Command("go", "build", "-trimpath", "-o", bin, ".")
	cmd.Env = append(os.Environ(), "GOFLAGS=-buildvcs=false")
	if out, err := cmd.CombinedOutput(); err != nil {
		t.Fatalf("go build -trimpath: %v\n%s", err, out)
	}
	data, err := os.ReadFile(bin)
	if err != nil {
		t.Fatal(err)
	}
	wd, err := os.Getwd()
	if err != nil {
		t.Fatal(err)
	}
	goroot, err := testGoroot()
	if err != nil {
		t.Fatal(err)
	}
	for _, p := range []string{wd, goroot} {
		if strings.Contains(string(data), p) {
			t.Errorf("the -trimpath binary contains the host path %s", p)
		}
	}
}

// loggingGoroot is the test's GOROOT with a bin/go that appends its argv to
// the returned log, then runs the real go.
func loggingGoroot(t *testing.T) (goroot, log string) {
	t.Helper()
	real, err := testGoroot()
	if err != nil {
		t.Fatalf("go env GOROOT: %v", err)
	}
	goroot, log = t.TempDir(), filepath.Join(t.TempDir(), "go.log")
	entries, err := os.ReadDir(real)
	if err != nil {
		t.Fatal(err)
	}
	for _, e := range entries {
		if e.Name() != "bin" {
			if err := os.Symlink(filepath.Join(real, e.Name()), filepath.Join(goroot, e.Name())); err != nil {
				t.Fatal(err)
			}
		}
	}
	script := "#!/bin/sh\nprintf '%s\\n' \"$*\" >> '" + log + "'\nexec '" + filepath.Join(real, "bin", "go") + "' \"$@\"\n"
	if err := os.MkdirAll(filepath.Join(goroot, "bin"), 0o755); err != nil {
		t.Fatal(err)
	}
	if err := os.WriteFile(filepath.Join(goroot, "bin", "go"), []byte(script), 0o755); err != nil {
		t.Fatal(err)
	}
	return goroot, log
}

// No analyze unit runs `go list -export`. revive type-checks the package with
// go/importer's gc importer, and ruleguard falls back to it. Since Go 1.20 that
// importer asks `go list -export` for the export data of a std package. Each
// call would compile the package into the unit's empty GOCACHE: about 30 calls
// of several seconds for x/net/http2. heph-govet answers from the cfg's
// PackageFile instead (stdexport.go). revive's time-naming needs the type of
// time.Duration, so its finding shows that the importer still answers.
func TestAnalyzeUnitRunsNoGoListExport(t *testing.T) {
	goroot, log := loggingGoroot(t)
	root := t.TempDir()
	u := ruleguardUnit("rules/*.go", map[string]string{"rules/rules.go": "//go:build ruleguard\n\npackage gorules\n\n" +
		"import \"github.com/quasilyte/go-ruleguard/dsl\"\n\n" +
		"func closer(m dsl.Matcher) {\n\tm.Match(`$x.Close()`).Where(m[\"x\"].Type.Implements(`io.Closer`)).Report(`closer`)\n}\n"})
	u.config = linterConfig(strings.Replace(ruleguardConfig, "%s", "rules/*.go", 1), "gocritic", "revive")
	u.files["p.go"] = "package p\n\nimport (\n\t\"errors\"\n\t\"fmt\"\n\t\"io\"\n\t\"strings\"\n\t\"time\"\n)\n\n" +
		"var timeoutSecs time.Duration\n\n" +
		"func f(c io.Closer, s string) error {\n\t_ = c.Close()\n\tif strings.HasPrefix(s, \"x\") {\n\t\treturn errors.New(s)\n\t}\n\treturn fmt.Errorf(\"%s: %v\", s, timeoutSecs)\n}\n"
	u.args = []string{"-heph-goroot=" + goroot, "-heph-gomod=" + filepath.Join(root, "go.mod"), "-heph-gotmp=" + t.TempDir()}
	r := lintUnitIn(t, root, u)
	var got []string
	for _, f := range r.mustReport(t).all() {
		got = append(got, f.Linter+": "+f.Message)
	}
	for _, want := range []string{"gocritic: ruleguard: closer", "revive: time-naming: var timeoutSecs is of type time.Duration"} {
		if !slices.ContainsFunc(got, func(g string) bool { return strings.HasPrefix(g, want) }) {
			t.Errorf("findings %q have none starting %q\nstderr:\n%s", got, want, r.stderr)
		}
	}
	data, err := os.ReadFile(log)
	if err != nil && !errors.Is(err, fs.ErrNotExist) {
		t.Fatal(err)
	}
	var exports []string
	for line := range strings.Lines(string(data)) {
		if strings.HasPrefix(line, "list ") && strings.Contains(line, " -export ") {
			exports = append(exports, strings.TrimSpace(line))
		}
	}
	if len(exports) != 0 {
		t.Fatalf("the analyze unit ran `go list -export` %d time(s):\n%s", len(exports), strings.Join(exports, "\n"))
	}
}
