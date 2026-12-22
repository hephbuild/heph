package main

// Formatter mode: heph-govet doubles as the per-package formatter driver, so
// formatting reuses the one hermetic Go tool binary (no second ~50-min build).
// It is NOT go/analysis — it rewrites whole files — so it runs on its own code
// path, entirely separate from unitchecker.
//
// Invocation (by the heph go_format / go_format_check drivers):
//
//	HEPH_GOVET_GOLANGCI_CONFIG=/path/.golangci.yml heph-govet -format [-check] \
//	    [-heph-module=example.com/m] [-heph-run-go=go1.24.3] a.go b.go …
//
// -format   rewrites each file in place (the driver declares them codegen=in_place);
// -check    writes nothing, prints files that would change, exits 1 if any do.
//
// The output is golangci-lint's (spec D7): its `pkg/goformatters`
// meta-formatter, built from the `.golangci.yml` `formatters:` block as
// `golangci-lint fmt` builds it — gofmt, gofumpt, goimports, swaggo, gci and
// golines, in that order, and plain gofmt (no simplify) when none is enabled.
// Three things differ, and only in what the formatters may read (D19):
//
//   - goimports and swaggo never add, remove or name an import (exemption
//     E6): that needs the module graph, which a per-package sandbox does not
//     have. The goimports linter in a lint run is held to the same rule;
//   - gci's `localmodule` is the def's module path (-heph-module), not `go env
//     GOMOD`;
//   - gofumpt's language version is `run.go` from the def (-heph-run-go,
//     go.mod's toolchain or go line), not `go env`.

import (
	"bytes"
	"flag"
	"fmt"
	"go/ast"
	"go/token"
	"os"
	"slices"
	"sort"
	"strings"
	"unsafe"

	"github.com/golangci/golangci-lint/v2/pkg/config"
	"github.com/golangci/golangci-lint/v2/pkg/goformat"
	"github.com/golangci/golangci-lint/v2/pkg/goformatters"
	"github.com/golangci/golangci-lint/v2/pkg/result/processors"
	"golang.org/x/tools/imports"
)

// runFormat implements `heph-govet -format …`. args is os.Args[2:] (everything
// after the `-format` subcommand token).
func runFormat(args []string) {
	opts, rest, err := parseHephArgs(args)
	if err != nil {
		fatal(err.Error())
	}
	fs := flag.NewFlagSet("format", flag.ContinueOnError)
	check := fs.Bool("check", false, "report files that need formatting; do not rewrite")
	if err := fs.Parse(rest); err != nil {
		fatal(err.Error())
	}
	// Expand `@listfile` response-file args (one path per line) so a package
	// with thousands of files does not overflow the OS argv limit (ARG_MAX). A
	// bare path is taken literally; only a leading `@` triggers expansion.
	files, err := expandArgFiles(fs.Args())
	if err != nil {
		fatal(err.Error())
	}

	log := newRecLog("golangci-lint config")
	lc, err := loadFormatConfig(os.Getenv(configEnvVar), cmpOr(opts.runGo, formatGoVersion), log)
	if err != nil {
		fatal(err.Error())
	}
	if err := log.check(false); err != nil {
		fatal(err.Error())
	}
	f, err := newFormatter(lc.cfg, opts.module)
	if err != nil {
		fatal(err.Error())
	}
	skip, err := newFormatSkip(lc.cfg)
	if err != nil {
		fatal(err.Error())
	}

	var unformatted []string
	for _, file := range files {
		src, err := os.ReadFile(file)
		if err != nil {
			fatal(fmt.Sprintf("read %s: %v", file, err))
		}
		// Generated / path-excluded files are not ours to format: skip them
		// from both the rewrite and the check, exactly as golangci-lint does.
		if excluded, err := skip.excluded(file, src); err != nil {
			fatal(err.Error())
		} else if excluded {
			continue
		}
		out, err := f.format(file, src)
		if err != nil {
			fatal(err.Error())
		}
		if bytes.Equal(src, out) {
			continue
		}
		unformatted = append(unformatted, file)
		if !*check {
			// 0o644 is irrelevant to the write of an existing file's contents,
			// but required by the signature; the driver stages writable copies.
			if err := os.WriteFile(file, out, 0o644); err != nil {
				fatal(fmt.Sprintf("write %s: %v", file, err))
			}
		}
	}

	if *check && len(unformatted) > 0 {
		sort.Strings(unformatted)
		for _, f := range unformatted {
			fmt.Println(f)
		}
		os.Exit(1)
	}
}

// expandArgFiles replaces every `@listfile` argument with the paths it contains
// (one per line, blank lines ignored); non-`@` args pass through unchanged. This
// lets the driver hand thousands of files to the formatter without hitting the
// OS argv byte limit.
func expandArgFiles(args []string) ([]string, error) {
	out := make([]string, 0, len(args))
	for _, a := range args {
		if !strings.HasPrefix(a, "@") {
			out = append(out, a)
			continue
		}
		path := strings.TrimPrefix(a, "@")
		data, err := os.ReadFile(path)
		if err != nil {
			return nil, fmt.Errorf("read arg list %s: %w", path, err)
		}
		for _, line := range strings.Split(string(data), "\n") {
			if line = strings.TrimRight(line, "\r"); line != "" {
				out = append(out, line)
			}
		}
	}
	return out, nil
}

// formatter is golangci-lint's meta-formatter and the log it warns into.
type formatter struct {
	meta *goformatters.MetaFormatter
	log  *recLog
	// nextStep is what a failure tells the user to do, which depends on
	// whether the config enabled any formatter.
	nextStep string
}

// newFormatter builds golangci-lint's meta-formatter for cfg, as `golangci-lint
// fmt` does, with goimports format-only and gci's module from modulePath. An
// unknown formatter name or a bad gci section fails, as it fails golangci-lint.
func newFormatter(cfg *config.Config, modulePath string) (*formatter, error) {
	f := &formatter{
		log: newRecLog("golangci-lint formatters"),
		nextStep: "next step: fix the file (a file that does not parse fails every formatter), " +
			"or turn the formatter named above off by removing it from `formatters.enable` in .golangci.yml",
	}
	if len(cfg.Formatters.Enable) == 0 {
		f.nextStep = "next step: fix the file (.golangci.yml enables no formatter, so this is plain gofmt: " +
			"the file does not parse)"
	}
	err := buildGolangci(modulePath, func() error {
		var err error
		f.meta, err = goformatters.NewMetaFormatter(f.log, &cfg.Formatters, &cfg.Run)
		return err
	})
	if err != nil {
		return nil, fmt.Errorf("%s: build golangci-lint's formatters: %w", configEnvVar, err)
	}
	return f, nil
}

// format is golangci-lint's output for one file. A formatter that fails on
// the file fails the run. golangci-lint's `fmt` instead warns, skips that
// formatter and exits 0; heph keeps the failure, so `format-check` does not
// pass a file nothing could format, and the fixer fails with the formatter's
// message (failure outputs, D12). golangci-lint's own message names the
// formatter and the file ("(gofmt) formatting file f.go: …"); heph adds what
// to do about it.
func (f *formatter) format(file string, src []byte) ([]byte, error) {
	out := f.meta.Format(file, src)
	f.log.mu.Lock()
	failed := slices.Concat(f.log.errs, f.log.warns)
	f.log.errs, f.log.warns = nil, nil
	f.log.mu.Unlock()
	if len(failed) > 0 {
		return nil, fmt.Errorf("format %s: %s\n%s", file, strings.Join(failed, "; "), f.nextStep)
	}
	return out, nil
}

//go:linkname importsFixImports golang.org/x/tools/internal/imports.fixImports
var importsFixImports func(*token.FileSet, *ast.File, string, unsafe.Pointer) error

// formatOnlyImports makes every goimports pass in this process format-only
// (spec D19, exemption E6): golangci-lint's goimports and swaggo formatters
// call `imports.Process` without FormatOnly, which adds and removes imports
// from the module graph. x/tools keeps the import fixer in a variable as an
// extension point ("DO NOT REMOVE: used internally at Google"); a fixer that
// does nothing is exactly FormatOnly, since that flag only skips the fixer.
// The last parameter is x/tools' internal *ProcessEnv, never read here.
//
// It holds in every mode, from init: the goimports linter (`formatters:
// enable: [goimports]` reported by a lint run) calls the same imports.Process,
// and without the hook it asks the go command for package names, which a
// lint run has no PATH to find (resetEnv) unless a trigger linter staged Go
// (D15). The linter then reports exactly what -format rewrites (T1's
// "goimports linter" cases).
func formatOnlyImports() {
	importsFixImports = func(*token.FileSet, *ast.File, string, unsafe.Pointer) error { return nil }
}

func init() { formatOnlyImports() }

// importsCheckSrc uses fmt without importing it: a live import fixer adds
// `import "fmt"` (from x/tools' built-in std table, after asking the go
// command for its environment), or fails when there is no go command. The
// format-only hook leaves it byte for byte. Already gofmt-formatted.
const importsCheckSrc = "package p\n\nfunc f() { fmt.Println() }\n"

// checkFormatOnlyImports proves the hook took: the go:linkname above names
// x/tools' fixer by its unexported name, and the linker accepts it whether or
// not that symbol exists (a renamed fixImports would leave importsFixImports
// a variable of heph-govet's own that nothing reads). So heph-govet runs one
// goimports pass at startup, through the same imports.Process golangci-lint's
// goimports and swaggo call, and refuses to run unless it changed nothing.
// The path is in a directory that does not exist: a live fixer would read
// the file's siblings from it.
func checkFormatOnlyImports() error {
	out, err := imports.Process("/heph-govet-imports-check/p.go", []byte(importsCheckSrc), nil)
	if err == nil && string(out) == importsCheckSrc {
		return nil
	}
	what := "it rewrote a file's imports"
	if err != nil {
		what = fmt.Sprintf("it ran and failed: %v", err)
	}
	return fmt.Errorf("goimports is not format-only in this build (spec E6): its import fixer is live, %s. "+
		"format.go replaces golang.org/x/tools/internal/imports.fixImports through a go:linkname, which no "+
		"longer reaches the fixer imports.Process calls in the golang.org/x/tools this binary links: "+
		"re-review the linkname against that version, then rebuild heph-govet", what)
}

// formatSkip decides which files formatting leaves untouched: golangci-lint
// v2's `formatters.exclusions`, through golangci-lint's own code (its `fmt`
// command's, pkg/goformat): generated files (mode "lax" by default, "strict",
// or "disable") and whole-file path regexes, matched against the path relative
// to the config's base path.
type formatSkip struct {
	generated *processors.GeneratedFileMatcher
	paths     goformat.RunnerOptions
}

// newFormatSkip compiles the exclusion config once. An invalid path regex fails
// loudly rather than silently formatting a file the config meant to exempt.
func newFormatSkip(cfg *config.Config) (formatSkip, error) {
	paths, err := goformat.NewRunnerOptions(cfg, false, false, false)
	if err != nil {
		return formatSkip{}, fmt.Errorf("formatters.exclusions.paths: %w", err)
	}
	return formatSkip{
		generated: processors.NewGeneratedFileMatcher(cfg.Formatters.Exclusions.Generated),
		paths:     paths,
	}, nil
}

// excluded reports whether file, whose contents are src, is skipped from
// formatting. golangci-lint checks the path first (goformat's walk), then the
// contents (its process).
func (s formatSkip) excluded(file string, src []byte) (bool, error) {
	if match, err := s.paths.MatchAnyPattern(file); err != nil {
		return false, fmt.Errorf("formatters.exclusions.paths: %w", err)
	} else if match {
		return true, nil
	}
	match, err := s.generated.IsGeneratedFile(file, src)
	if err != nil {
		return false, fmt.Errorf("detect a generated file %s: %w", file, err)
	}
	return match, nil
}
