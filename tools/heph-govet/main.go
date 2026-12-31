// Command heph-govet runs golangci-lint v2.14.0's linters over one Go package,
// as a go/analysis unitchecker: the per-package "unit" checker heph runs for
// the `lint` target.
//
// unitchecker analyzes exactly ONE package per invocation (the nogo / `go vet`
// model): dependency types come from compiled export data (the cfg's
// PackageFile), dependency facts from each dependency's facts file (the cfg's
// PackageVetx), and this package's facts go to cfg.VetxOutput for its
// dependents. That gives heph per-package caching with interprocedural
// fidelity.
//
// Which linters run, their settings, exclusions, `//nolint` and generated-file
// handling are golangci-lint's own code (golangci.go, golangci_config.go); the
// findings are what `golangci-lint run` reports for this package's files.
//
// # Invocation (by the heph go_lint driver)
//
//	HEPH_GOVET_GOLANGCI_CONFIG=/ws/m/.golangci.yml heph-govet \
//	    [-heph-root=/ws] [-heph-variant=plain|test|xtest] \
//	    [-heph-goos=linux] [-heph-goarch=amd64] [-heph-cgo-enabled=0|1] \
//	    [-heph-goexperiment=…] [-heph-run-go=go1.24.3] [-heph-module-dir=/ws/m] \
//	    [-heph-goroot=/sb/go -heph-gomod=/ws/m/go.mod -heph-gotmp=/sb/tmp] \
//	    [-json] <unitchecker.cfg>
//
// It writes facts to cfg.VetxOutput and the lint report (report.go) to stdout,
// exiting 0 whether or not there are findings: the heph gate decides
// pass/fail. Exit 2 is a refused config or linter, or a heph-govet bug; exit 1
// is a failed analysis (a type error, an analyzer error, or a linter that
// logged an error), and then no report is written.
//
// The module path comes from the cfg's ModulePath (or Module.Path).
package main

import (
	"encoding/json"
	"fmt"
	"go/build"
	"os"
	"path/filepath"
	"strings"

	"golang.org/x/sys/unix"
	"golang.org/x/tools/go/analysis/unitchecker"
	"golang.org/x/tools/go/packages"

	"github.com/golangci/golangci-lint/v2/pkg/goutil"
	"github.com/golangci/golangci-lint/v2/pkg/result"
)

// redirectStdout points file descriptor 1 at stderr and returns the original
// stdout. heph caches what is on stdout as the report, so nothing that a
// linter prints may reach it.
func redirectStdout() (*os.File, error) {
	saved, err := unix.Dup(1)
	if err != nil {
		return nil, fmt.Errorf("duplicate stdout: %w", err)
	}
	if err := unix.Dup2(2, 1); err != nil {
		return nil, fmt.Errorf("point stdout at stderr: %w", err)
	}
	unix.CloseOnExec(saved)
	return os.NewFile(uintptr(saved), "report"), nil
}

// configEnvVar names the environment variable carrying the `.golangci.yml` path.
const configEnvVar = "HEPH_GOVET_GOLANGCI_CONFIG"

// hephOptions are heph-govet's own flags, taken out of the arguments before
// unitchecker parses them.
type hephOptions struct {
	root         string // -heph-root: report paths are relative to it
	variant      string // -heph-variant: plain | test | xtest
	goos         string // -heph-goos
	goarch       string // -heph-goarch
	cgoEnabled   string // -heph-cgo-enabled: 0 | 1
	goexperiment string // -heph-goexperiment
	runGo        string // -heph-run-go: go.mod's `toolchain` (e.g. go1.24.3); `run.go` over the cfg's GoVersion
	factsOnly    bool   // -heph-facts-only=1: write facts, no report, no config (facts.go)
	moduleDir    string // -heph-module-dir: the module root, the working directory (staging.go's enterModule)
	goroot       string // -heph-goroot: the staged Go toolchain (staging.go)
	gomod        string // -heph-gomod: the module's staged go.mod; its directory is -heph-module-dir's
	gotmp        string // -heph-gotmp: a sandbox directory for the toolchain's caches
	module       string // -heph-module: the module path, for -explain (a lint run reads the cfg's)
}

// parseHephArgs splits heph-govet's own `-heph-<name>=<value>` flags (and
// unitchecker's `-json`, which heph-govet's report replaces) from the rest.
func parseHephArgs(args []string) (hephOptions, []string, error) {
	opts := hephOptions{variant: "plain"}
	var rest []string
	for _, a := range args {
		if a == "-json" || a == "--json" {
			continue
		}
		name, value, ok := strings.Cut(strings.TrimPrefix(strings.TrimPrefix(a, "-"), "-"), "=")
		if !strings.HasPrefix(name, "heph-") {
			rest = append(rest, a)
			continue
		}
		if !ok {
			return opts, nil, fmt.Errorf("flag -%s needs a value (-%s=<value>)", name, name)
		}
		switch name {
		case "heph-root":
			opts.root = value
		case "heph-variant":
			switch value {
			case "plain", "test", "xtest":
			default:
				return opts, nil, fmt.Errorf("-heph-variant=%q: want plain, test or xtest", value)
			}
			opts.variant = value
		case "heph-goos":
			opts.goos = value
		case "heph-goarch":
			opts.goarch = value
		case "heph-cgo-enabled":
			if value != "0" && value != "1" {
				return opts, nil, fmt.Errorf("-heph-cgo-enabled=%q: want 0 or 1", value)
			}
			opts.cgoEnabled = value
		case "heph-goexperiment":
			opts.goexperiment = value
		case "heph-facts-only":
			if value != "0" && value != "1" {
				return opts, nil, fmt.Errorf("-heph-facts-only=%q: want 0 or 1", value)
			}
			opts.factsOnly = value == "1"
		case "heph-run-go":
			if value == "" {
				return opts, nil, fmt.Errorf("-heph-run-go is empty: give go.mod's toolchain (go1.24.3) or leave the flag out")
			}
			opts.runGo = value
		case "heph-module-dir":
			if value == "" {
				return opts, nil, fmt.Errorf("-heph-module-dir is empty: give the module root or leave the flag out")
			}
			opts.moduleDir = value
		case "heph-goroot":
			opts.goroot = value
		case "heph-gomod":
			opts.gomod = value
		case "heph-gotmp":
			opts.gotmp = value
		case "heph-module":
			opts.module = value
		default:
			return opts, nil, fmt.Errorf("unknown flag -%s", name)
		}
	}
	if opts.goroot != "" && (opts.gomod == "" || opts.gotmp == "") {
		return opts, nil, fmt.Errorf("-heph-goroot needs -heph-gomod and -heph-gotmp")
	}
	if err := opts.absPaths(); err != nil {
		return opts, nil, err
	}
	if opts.moduleDir != "" && opts.gomod != "" && filepath.Dir(opts.gomod) != opts.moduleDir {
		return opts, nil, fmt.Errorf("-heph-gomod=%s is not in -heph-module-dir=%s: both name the module root",
			opts.gomod, opts.moduleDir)
	}
	return opts, rest, nil
}

// keptEnv are the variables resetEnv keeps from the environment heph-govet was
// started with; it unsets every other one. Each is heph-govet's own, never a
// linter's:
//   - HEPH_GOVET_GOLANGCI_CONFIG is the config's path, read after the reset.
//   - TMPDIR is where os.MkdirTemp makes the directory of the go.mod that
//     golangci-lint's linters are built in (inModuleDir); it shapes no finding.
var keptEnv = []string{configEnvVar, "TMPDIR"}

// resetEnv keeps a runner's environment away from the lint. It clears every
// variable except keptEnv, so no variable that a linter reads gets through,
// listed or not (golangci-lint's GL_DEBUG, gofumpt's GO_VERSION_TEST, a
// runner's GOFLAGS or HOME).
//
// PATH is set empty, so no subprocess can find a tool, not even one that falls
// back to a default PATH when the variable is unset.
//
// The target's GOOS/GOARCH/CGO_ENABLED/GOEXPERIMENT come from the flags heph
// passes from the def. go/build reads these before main, so build.Default is
// updated too.
//
// A runner's GOCACHE is cleared too, because it must not change the findings:
// golangci-lint's cgo processor drops the issues under it. That processor asks
// `go env`; heph-govet's goutil.Env reads only the environment. Compiled files
// outside -heph-root stand in for GOCACHE (newPlan).
func resetEnv(opts hephOptions) {
	kept := make(map[string]string, len(keptEnv))
	for _, k := range keptEnv {
		if v, ok := os.LookupEnv(k); ok {
			kept[k] = v
		}
	}
	os.Clearenv()
	for k, v := range kept {
		_ = os.Setenv(k, v)
	}
	_ = os.Setenv("PATH", "")
	set := func(k, v string) {
		if v != "" {
			_ = os.Setenv(k, v)
		}
	}
	set("GOOS", opts.goos)
	set("GOARCH", opts.goarch)
	set("CGO_ENABLED", opts.cgoEnabled)
	set("GOEXPERIMENT", opts.goexperiment)
	if opts.goos != "" {
		build.Default.GOOS = opts.goos
	}
	if opts.goarch != "" {
		build.Default.GOARCH = opts.goarch
	}
	if opts.cgoEnabled != "" {
		build.Default.CgoEnabled = opts.cgoEnabled == "1"
	}
	if opts.goroot != "" {
		if err := pinToolchainEnv(opts); err != nil {
			fatal(err.Error())
		}
	}
}

func main() {
	// Every mode formats through goimports or reports its findings, and none
	// may add, remove or name an import. Refuse to run if the hook that
	// guarantees this is not in effect (format.go).
	if err := checkFormatOnlyImports(); err != nil {
		fatal(err.Error())
	}
	// Formatter subcommand: rewrites files, not go/analysis. Intercept before
	// unitchecker (which would reject `-format`). See format.go.
	if len(os.Args) > 1 && os.Args[1] == "-format" {
		resetEnv(hephOptions{})
		runFormat(os.Args[2:])
		return
	}
	// The standard library's facts, every package in one run. See stdfacts.go.
	if len(os.Args) > 1 && os.Args[1] == "-std-facts" {
		runStdFacts(os.Args[2:])
		return
	}
	// What a config enables and suppresses (explain.go), for the inspect target.
	if len(os.Args) > 1 && os.Args[1] == "-explain" {
		runExplain(os.Args[2:])
		return
	}
	// gosec resolves a name shared by two imports in map order. Refuse to run
	// if the hook that gives each import its own name is not in effect
	// (gosec_imports.go).
	if err := checkGosecImportNames(); err != nil {
		fatal(err.Error())
	}

	opts, rest, err := parseHephArgs(os.Args[1:])
	if err != nil {
		fatal(err.Error())
	}
	// The environment heph gave is read once, by this process, before the
	// reset: whatever a package read from it at init (go/build.Default) is
	// what it holds here too, and the analysis below runs under the reset.
	resetEnv(opts)
	if opts.root != "" {
		// Before anything in golangci-lint reads the working directory.
		if err := primeGolangciWd(opts.root); err != nil {
			fatal(err.Error())
		}
	}

	// Only the report may reach stdout. From here on stdout points at stderr,
	// and only the report is written to the saved descriptor.
	out, err := redirectStdout()
	if err != nil {
		fatal(err.Error())
	}

	// unitchecker is run in this process (analyzeUnit), with no flags of its own.
	if len(rest) != 1 || !strings.HasSuffix(rest[0], ".cfg") {
		fatal("usage: heph-govet [-heph-<flag>=<value>…] <unitchecker.cfg>")
	}
	// Absolute: unitchecker reads it after enterModule changes directory.
	cfgPath, err := filepath.Abs(rest[0])
	if err != nil {
		fatal(err.Error())
	}
	unit, err := readUnitConfig(cfgPath)
	if err != nil {
		fatal(err.Error())
	}
	if opts.goroot != "" {
		// go/importer reads std export data from the cfg, not `go list`.
		if err := serveStdExports(opts.goroot, opts.gotmp, unit.PackageFile); err != nil {
			fatal(err.Error())
		}
	}

	if opts.factsOnly {
		os.Exit(runFactsOnly(unit, opts, cfgPath))
	}

	cfgLog := newRecLog("golangci-lint config")
	// golangci-lint's `run.go` is go.mod's `toolchain` line when there is one,
	// else its `go` directive (config.detectGoVersionFromGoMod). The cfg's
	// GoVersion stays the type checker's language version, as in `go vet`.
	//
	// A cfg with no GoVersion gets golangci-lint's own default (go1.22, as
	// the provider gives a go.mod with no `go` directive). If it were empty,
	// the loader would run `go env` for it, and would read the staged
	// toolchain's go.mod only when a toolchain linter staged one.
	//
	// The loader also sets GOSECGOVERSION to `run.go`. gosec's version-gated
	// rules read that variable instead of running `go list -m` or taking
	// heph-govet's own Go version.
	runGo := cmpOr(opts.runGo, cmpOr(unit.GoVersion, formatGoVersion))
	lc, err := loadLintConfig(os.Getenv(configEnvVar), runGo, cfgLog)
	if err != nil {
		fatal(err.Error())
	}
	// The loader logs deprecated keys as warnings: print them, as golangci-lint does.
	if err := cfgLog.check(false); err != nil {
		fatal(err.Error())
	}
	if err := enterModule(opts); err != nil {
		fatal(err.Error())
	}
	p, err := newPlan(lc, unit, opts)
	if err != nil {
		fatal(err.Error())
	}
	p.report = func(issues []*result.Issue) error { return p.writeReport(out, issues) }
	emit := p.emitAnalyzer()

	// unitchecker reads every direct import's types from its vetx file; give the
	// imports heph has no facts for (stdlib, unlinted modules) one. See vetx.go.
	run, err := withVetxForEveryImport(cfgPath, "")
	if err != nil {
		fatal(err.Error())
	}
	os.Exit(analyzeUnit(cfgPath, run, emit))
}

// factsOnlyGoVersion is `run.go` for a facts-only run of a package whose cfg
// carries no GoVersion (the standard library, type-checked at heph-govet's
// own Go version; see runFactsOnly): golangci-lint's own fallback, so the
// loader never runs `go env`.
const factsOnlyGoVersion = "go1.22"

// runFactsOnly is the `_lint-facts` run, for a package that heph does not lint
// but a linted one imports. It uses golangci-lint's default config, reads no
// `.golangci.yml` and runs the fact producers alone. It writes the facts to
// cfg.VetxOutput and nothing to stdout. It returns the exit code.
func runFactsOnly(unit *unitchecker.Config, opts hephOptions, cfgPath string) int {
	runGo := cmpOr(opts.runGo, cmpOr(unit.GoVersion, factsOnlyGoVersion))
	files := unit.GoFiles
	stub := []*packages.Package{{ID: unitID(unit), PkgPath: unit.ImportPath, GoFiles: files, CompiledGoFiles: files}}
	analyzers, err := factsOnlyAnalyzers(unitStub{modulePath: unit.ModulePath, pkgs: stub}, runGo)
	if err != nil {
		fatal(err.Error())
	}
	// A package with no GoVersion (the standard library) is type-checked at
	// heph-govet's own Go version, as golangci-lint's loader does for a
	// package outside any module (goutil.CleanRuntimeVersion). The version is
	// recorded in facts (the inline analyzer's callee version), so an empty
	// one would make a std function inlinable into any file.
	goVersion, err := goutil.CleanRuntimeVersion()
	if err != nil {
		fatal(err.Error())
	}
	run, err := withVetxForEveryImport(cfgPath, goVersion)
	if err != nil {
		fatal(err.Error())
	}
	// The producers are silent and print their own errors (silence), so one
	// root after them all is enough: it renames the files for the export.
	return analyzeUnit(cfgPath, run, trimAnalyzer(opts.root, analyzers))
}

// readUnitConfig decodes the unitchecker cfg heph wrote.
func readUnitConfig(path string) (*unitchecker.Config, error) {
	data, err := os.ReadFile(path)
	if err != nil {
		return nil, fmt.Errorf("read unitchecker cfg: %w", err)
	}
	var cfg unitchecker.Config
	if err := json.Unmarshal(data, &cfg); err != nil {
		return nil, fmt.Errorf("decode unitchecker cfg %s: %w", path, err)
	}
	if cfg.ModulePath == "" && cfg.Module != nil {
		cfg.ModulePath = cfg.Module.Path
	}
	return &cfg, nil
}

func fatal(msg string) {
	fmt.Fprintf(os.Stderr, "heph-govet: %s\n", msg)
	os.Exit(2)
}
