package main

// End-to-end rows of the spec's Round 2 amendments that run heph-govet as a
// process: what it reads (T6, A8, A13), what it writes (T7, A1, A2/A16, D13)
// and when it fails (A1, A4).

import (
	"go/build"
	"os"
	"os/exec"
	"path/filepath"
	"runtime"
	"slices"
	"strings"
	"testing"
)

// allConfig is `default: all` minus contextcheck, which is refused (D24). The
// D15 toolchain linters run on the Go the harness stages.
const allConfig = "version: \"2\"\nlinters:\n  default: all\n  disable:\n    - contextcheck\n"

// glDebugAll turns on every golangci-lint debug trace (GL_DEBUG, read when the
// process starts).
const glDebugAll = "bin_salt,gomod_salt,config_reader,enabled_linters,exec,goenv,linters_context,lintersdb," +
	"loader,pkgcache,runner,stopwatch,test,checkstyle_printer,codeclimate_printer,sarif_printer,tab_printer," +
	"teamcity_printer,text_printer,exclusion_paths,exclusion_rules,filename_unadjuster,generated_file_filter," +
	"invalid_issue,max_from_linter,max_same_issues,nolint_filter,path_absoluter,path_prettifier,path_relativity," +
	"severity_rules,source_code,goanalysis,formatter,formatters_output,linter,linters_output,forbidigo,gocritic," +
	"govet,revive,staticcheck"

// cleanSrc is a package no linter reports on under allConfig.
const cleanSrc = "// Package p is a fixture.\npackage p\n"

// T7 (spec I7) and A6's "every linter runs on a clean package": under
// `default: all` with every debug trace on, stdout is exactly one report.
// Exit 0 means every enabled linter's analyzers ran: the emission analyzer
// requires them all.
func TestStdoutIsOnlyTheReport(t *testing.T) {
	env := append(os.Environ(), "GL_DEBUG="+glDebugAll)
	r := lintUnit(t, unit{
		importPath: "example.com/p", module: "example.com/p",
		files:  map[string]string{"p.go": cleanSrc},
		config: cfgBody(allConfig),
		env:    env,
	})
	rep := r.mustReport(t)
	if len(rep.packages) != 0 {
		t.Errorf("a clean package has no findings under `default: all`, got %v", rep.packages)
	}

	// With findings too: still one document.
	r = lintUnit(t, unit{
		importPath: "example.com/p", module: "example.com/p",
		files:  map[string]string{"p.go": messySrc},
		config: cfgBody(allConfig),
		env:    env,
	})
	if len(r.mustReport(t).all()) == 0 {
		t.Fatalf("the messy package has findings under `default: all`:\n%s", r.stderr)
	}
}

// messySrc draws findings from several linters, analyzers and issue
// reporters both.
const messySrc = `package p

import (
	"fmt"
	"os"
)

func F(s string) error {
	x := 1
	x = 2
	_ = x
	os.Remove("f")
	fmt.Printf("%d\n", s)
	if s == "" {
		return fmt.Errorf("empty")
	}
	return nil
}

func unusedHelper() {}
`

// restoreEnvAfter puts the test process's environment and build.Default back
// when t ends: resetEnv clears the one and sets the other.
func restoreEnvAfter(t *testing.T) {
	t.Helper()
	env, ctx := os.Environ(), build.Default
	t.Cleanup(func() {
		os.Clearenv()
		for _, kv := range env {
			k, v, _ := strings.Cut(kv, "=")
			_ = os.Setenv(k, v)
		}
		build.Default = ctx
	})
}

// A13: resetEnv starts heph-govet from an empty environment. What survives is
// its allowlist (keptEnv) and what it sets itself: no variable a runner sets,
// golangci-lint's knobs and ones no list ever named alike, reaches a linter.
func TestResetEnvKeepsOnlyItsAllowlist(t *testing.T) {
	restoreEnvAfter(t)
	os.Clearenv()
	for _, kv := range []string{
		"TMPDIR=/sandbox/tmp", configEnvVar + "=/ws/.golangci.yml", // kept
		"PATH=/usr/bin", "HOME=/home/runner", "XDG_CONFIG_HOME=/home/runner/.config",
		"GOROOT=/opt/go", "GOFLAGS=-tags=x", "GOCACHE=/cache", "GOOS=plan9", "GOARCH=mips",
		"GOLANGCI_LINT_CACHE=/c", "GL_DEBUG=linters_output", "EXPTOSTD_SKIP_GO_VERSION_CHECK=1",
		"CH_GO_LINTER_DEBUG=1", "GOSECGOVERSION=go1.10", "REVIVE_LOG_LEVEL=debug",
	} {
		k, v, _ := strings.Cut(kv, "=")
		_ = os.Setenv(k, v)
	}
	resetEnv(hephOptions{goos: "linux", goarch: "arm64", cgoEnabled: "0", goexperiment: "aliastypeparams"})
	got := os.Environ()
	slices.Sort(got)
	want := []string{
		"CGO_ENABLED=0", "GOARCH=arm64", "GOEXPERIMENT=aliastypeparams", "GOOS=linux",
		configEnvVar + "=/ws/.golangci.yml", "PATH=", "TMPDIR=/sandbox/tmp",
	}
	slices.Sort(want)
	if !slices.Equal(got, want) {
		t.Errorf("the environment after resetEnv is\n  %q\nwant\n  %q", got, want)
	}
}

// A13: a variable a linter reads, which no list of heph-govet's names, does not
// reach it. clickhouselint's chbatchclose reads CH_GO_LINTER_DEBUG when
// golangci-lint builds it, and then also reports every Batch that is closed
// (a "[valid]" finding).
func TestAnUnlistedLinterVariableNeverReachesIt(t *testing.T) {
	root := t.TempDir()
	const driverPath = "github.com/ClickHouse/clickhouse-go/v2/lib/driver"
	for name, body := range map[string]string{
		"go.mod": "module example.com/p\n\ngo 1.24\n\nrequire github.com/ClickHouse/clickhouse-go/v2 v2.0.0\n\n" +
			"replace github.com/ClickHouse/clickhouse-go/v2 => ./ch\n",
		"ch/go.mod":               "module github.com/ClickHouse/clickhouse-go/v2\n\ngo 1.24\n",
		"ch/lib/driver/driver.go": "package driver\n\ntype Batch interface{ Close() error }\n\nfunc New() (Batch, error) { return nil, nil }\n",
	} {
		writeGo(t, filepath.Join(root, name), body)
	}
	cmd := exec.Command("go", "list", "-export", "-f", "{{.Export}}", driverPath)
	cmd.Dir = root
	cmd.Env = goEnv()
	out, err := cmd.Output()
	if err != nil {
		t.Fatalf("go list -export: %v", err)
	}
	u := unit{
		importPath: "example.com/p", module: "example.com/p",
		files: map[string]string{"p.go": "package p\n\nimport \"" + driverPath + "\"\n\n" +
			"func F() error {\n\tb, err := driver.New()\n\tif err != nil {\n\t\treturn err\n\t}\n\tdefer b.Close()\n\treturn nil\n}\n"},
		config:   linterConfig("", "clickhouselint"),
		packages: map[string]string{driverPath: strings.TrimSpace(string(out))},
		env:      append(os.Environ(), "CH_GO_LINTER_DEBUG=1"),
	}
	if got := lintUnitIn(t, root, u).mustReport(t).all(); len(got) != 0 {
		t.Errorf("the runner's CH_GO_LINTER_DEBUG reached clickhouselint: %+v", got)
	}
}

// failingTool is a script that records that it ran and fails.
func failingTool(t *testing.T, path, marker string) {
	t.Helper()
	if err := os.MkdirAll(filepath.Dir(path), 0o755); err != nil {
		t.Fatal(err)
	}
	body := "#!/bin/sh\necho \"$0 $*\" >> '" + marker + "'\nexit 1\n"
	if err := os.WriteFile(path, []byte(body), 0o755); err != nil {
		t.Fatal(err)
	}
}

// T6 (spec I5, D4), with A13's runner case and A8's planted tools:
// heph-govet's findings are the same with the host's environment, with an
// empty one, and with a runner's that sets golangci-lint's knobs, another
// GOOS/GOARCH/CGO_ENABLED, and puts on PATH a `go`, `git` and `sh` (and under
// GOROOT a `go`) that record being run.
//
// Two linters that read the Go toolchain are left out, as D15 stages it for
// them: revive's importer finds std imports under $GOROOT/src (their export
// data comes from the cfg, D57; a non-std one is exemption E7, spec A20), and gocritic type-checks its embedded ruleguard rules against
// `fmt` from $GOROOT/src.
func TestNoSubprocessNoEnv(t *testing.T) {
	root := t.TempDir()
	tools := t.TempDir()
	marker := filepath.Join(tools, "ran")
	for _, name := range []string{"bin/go", "bin/git", "bin/sh", "goroot/bin/go", "goroot/bin/gofmt"} {
		failingTool(t, filepath.Join(tools, name), marker)
	}
	// gofumpt rewrites a `//gofumpt:diagnose` comment to name the Go version,
	// which GO_VERSION_TEST overrides; its fix carries the rewritten comment.
	config := allConfig + "    - revive\n    - gocritic\nformatters:\n  enable: [gofumpt]\n"
	src := messySrc + "\n//gofumpt:diagnose\nvar _ = 0\n"
	flags := []string{"-heph-goos=" + runtime.GOOS, "-heph-goarch=" + runtime.GOARCH, "-heph-cgo-enabled=0"}
	run := func(env []string) string {
		t.Helper()
		r := lintUnitIn(t, root, unit{
			importPath: "example.com/p", module: "example.com/p",
			files:  map[string]string{"p.go": src},
			config: cfgBody(config),
			args:   flags,
			env:    env,
		})
		if len(r.mustReport(t).all()) == 0 {
			t.Fatalf("the corpus has findings:\n%s", r.stderr)
		}
		return r.stdout
	}

	host := run(os.Environ())
	if empty := run([]string{}); empty != host {
		t.Errorf("findings differ with an empty environment\nhost:  %s\nempty: %s", host, empty)
	}
	otherOS, otherArch := "windows", "386"
	if runtime.GOOS == "windows" {
		otherOS = "linux"
	}
	runner := []string{
		"PATH=" + filepath.Join(tools, "bin"),
		"GOROOT=" + filepath.Join(tools, "goroot"),
		"HOME=" + filepath.Join(tools, "home"),
		"GOOS=" + otherOS, "GOARCH=" + otherArch, "CGO_ENABLED=1", "GOFLAGS=-tags=nope",
		"GL_TEST_RUN=1", "GL_DEBUG=" + glDebugAll,
		"GOLANGCI_LINT_CACHE=" + filepath.Join(tools, "cache"),
		"EXPTOSTD_SKIP_GO_VERSION_CHECK=1", "USETESTING_SKIP_GO_VERSION_CHECK=1",
		"GOFUMPT_SPLIT_LONG_LINES=on", "GO_VERSION_TEST=go1.0.0",
	}
	if !strings.Contains(host, "gofumpt:diagnose version:") {
		t.Fatalf("gofumpt's diagnose rewrite is not in the report, so GO_VERSION_TEST is untested:\n%s", host)
	}
	if got := run(runner); got != host {
		t.Errorf("findings differ with a runner's environment\nhost:   %s\nrunner: %s", host, got)
	}
	if ran, err := os.ReadFile(marker); err == nil {
		t.Errorf("heph-govet started a subprocess:\n%s", ran)
	}
}

// gosec's version-gated rules read the unit's declared Go version, `run.go`
// (golangci-lint's loader sets GOSECGOVERSION to it): never heph-govet's own
// Go, which gosec falls back to when it cannot run `go list -m`, nor a
// GOSECGOVERSION a runner sets. G601, implicit memory aliasing in a range
// loop, applies below Go 1.22 only. A cfg with no GoVersion gets
// golangci-lint's default, go1.22, and not go.mod's `go 1.21` through `go env`.
// Each case runs with and without the staged toolchain (D15), which a config
// naming a toolchain linter gets, and which would let `go env` read go.mod.
func TestGosecReadsTheDeclaredGoVersion(t *testing.T) {
	src := "package p\n\nfunc F(xs []int) []*int {\n\tvar out []*int\n\tfor _, x := range xs {\n" +
		"\t\tout = append(out, &x)\n\t}\n\treturn out\n}\n"
	for _, c := range []struct {
		name, goVersion, goMod, planted string
		want                            bool
	}{
		{"go1.21", "go1.21", "1.21", "", true},
		{"go1.21 under a runner's go1.25", "go1.21", "1.21", "go1.25", true},
		{"go1.24", "go1.24", "1.24", "", false},
		{"go1.24 under a runner's go1.20", "go1.24", "1.24", "go1.20", false},
		{"none", noGoVersion, "1.21", "", false},
		{"none under a runner's go1.20", noGoVersion, "1.21", "go1.20", false},
	} {
		for _, staged := range []bool{false, true} {
			name := "bare/" + c.name
			if staged {
				name = "staged/" + c.name
			}
			t.Run(name, func(t *testing.T) {
				env := os.Environ()
				if c.planted != "" {
					env = append(env, "GOSECGOVERSION="+c.planted)
				}
				r := lintUnit(t, unit{
					importPath: "example.com/p", module: "example.com/p", goVersion: c.goVersion,
					files:  map[string]string{"p.go": src},
					extra:  map[string]string{"go.mod": "module example.com/p\n\ngo " + c.goMod + "\n"},
					config: linterConfig("", "gosec"), env: env, bare: !staged,
				})
				var g601 bool
				for _, f := range r.mustReport(t).all() {
					g601 = g601 || strings.HasPrefix(f.Message, "G601")
				}
				if g601 != c.want {
					t.Errorf("G601 reported: %v, want %v\nstdout:\n%s", g601, c.want, r.stdout)
				}
			})
		}
	}
}
