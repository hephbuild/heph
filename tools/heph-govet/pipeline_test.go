package main

// End-to-end rows of the spec's Round 2 amendments that run heph-govet as a
// process: what it reads (T6, A8, A13), what it writes (T7, A1, A2/A16, D13)
// and when it fails (A1, A4).

import (
	"os"
	"path/filepath"
	"runtime"
	"strings"
	"testing"
)

// allConfig is `default: all` minus what layer 1 cannot run: contextcheck is
// refused until its parity is measured (O18); the go.mod linters, and depguard
// whose default rule expands `$gostd` from $GOROOT/src, need the staged Go
// toolchain and go.mod (D15), which arrive with the provider's staging.
const allConfig = "version: \"2\"\nlinters:\n  default: all\n  disable:\n" +
	"    - contextcheck\n    - gomodguard\n    - gomodguard_v2\n    - gomoddirectives\n    - depguard\n"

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

// A13: every environment variable golangci-lint or one of its linters reads
// to change what it reports is unset, by its real name.
func TestResetEnvUnsetsGolangcisKnobs(t *testing.T) {
	knobs := []string{
		"GOLANGCI_LINT_CACHE", "GL_TEST_RUN", "GL_DEBUG",
		"EXPTOSTD_SKIP_GO_VERSION_CHECK",   // exptostd.NewAnalyzer
		"USETESTING_SKIP_GO_VERSION_CHECK", // usetesting.NewAnalyzer
		"GOFUMPT_SPLIT_LONG_LINES",         // gofumpt's format.File
	}
	t.Setenv("PATH", "/usr/bin")
	for _, k := range knobs {
		t.Setenv(k, "1")
	}
	resetEnv(hephOptions{})
	if v := os.Getenv("PATH"); v != "" {
		t.Errorf("PATH=%q after the reset, want empty", v)
	}
	for _, k := range knobs {
		if v, ok := os.LookupEnv(k); ok {
			t.Errorf("%s=%q survives the reset", k, v)
		}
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
// them: revive's importer runs $GOROOT/bin/go for std imports (exemption E7,
// spec A20), and gocritic type-checks its embedded ruleguard rules against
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
