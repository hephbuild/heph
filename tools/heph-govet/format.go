package main

// Formatter mode: heph-govet doubles as the per-package formatter driver, so
// formatting reuses the one hermetic Go tool binary (no second ~50-min build).
// It is NOT go/analysis — it rewrites whole files — so it runs on its own code
// path, entirely separate from unitchecker.
//
// Invocation (by the heph go_format / go_format_check drivers):
//
//	HEPH_GOVET_GOLANGCI_CONFIG=/path/.golangci.yml heph-govet -format [-check] a.go b.go …
//
// -format   rewrites each file in place (the driver declares them codegen=in_place);
// -check    writes nothing, prints files that would change, exits 1 if any do.
//
// Formatters and their settings come from the `.golangci.yml` `formatters:`
// block. With none enabled we default to gofmt (the standard baseline) so a
// `format` target is useful with zero config.

import (
	"bytes"
	"flag"
	"fmt"
	"os"
	"path/filepath"
	"regexp"
	"sort"
	"strings"

	golangcigofmt "github.com/golangci/gofmt"
	"github.com/golangci/golangci-lint/v2/pkg/config"
	"github.com/golangci/golangci-lint/v2/pkg/fsutils"
	"github.com/golangci/golangci-lint/v2/pkg/result/processors"
	"golang.org/x/tools/imports"
	gofumpt "mvdan.cc/gofumpt/format"
)

// runFormat implements `heph-govet -format …`. args is os.Args[2:] (everything
// after the `-format` subcommand token).
func runFormat(args []string) {
	fs := flag.NewFlagSet("format", flag.ContinueOnError)
	check := fs.Bool("check", false, "report files that need formatting; do not rewrite")
	if err := fs.Parse(args); err != nil {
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
	lc, err := loadFormatConfig(os.Getenv(configEnvVar), log)
	if err != nil {
		fatal(err.Error())
	}
	if err := log.check(false); err != nil {
		fatal(err.Error())
	}
	enabled := enabledFormatters(lc.cfg.Formatters.Enable)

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
		out, err := formatBytes(file, src, enabled, &lc.cfg.Formatters)
		if err != nil {
			fatal(fmt.Sprintf("format %s: %v", file, err))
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

// formatSkip decides which files formatting leaves untouched: golangci-lint
// v2's `formatters.exclusions`, through golangci-lint's own code (its `fmt`
// command's): generated files (mode "lax" by default, "strict", or "disable")
// and whole-file path regexes, matched against the path relative to the
// config file's directory.
type formatSkip struct {
	generated *processors.GeneratedFileMatcher
	base      string // absolute
	paths     []*regexp.Regexp
}

// newFormatSkip compiles the exclusion config once. An invalid path regex fails
// loudly rather than silently formatting a file the config meant to exempt.
//
// The path half mirrors goformat.NewRunnerOptions/MatchAnyPattern, which
// heph-govet cannot import: that package links a terminal diff colorizer.
func newFormatSkip(cfg *config.Config) (formatSkip, error) {
	s := formatSkip{generated: processors.NewGeneratedFileMatcher(cfg.Formatters.Exclusions.Generated)}
	base, err := filepath.Abs(cfg.GetBasePath())
	if err != nil {
		return s, fmt.Errorf("formatters.exclusions.paths: base path: %w", err)
	}
	s.base = base
	for _, p := range cfg.Formatters.Exclusions.Paths {
		re, err := regexp.Compile(fsutils.NormalizePathInRegex(p))
		if err != nil {
			return s, fmt.Errorf("formatters.exclusions.paths: compile path pattern %q: %w", p, err)
		}
		s.paths = append(s.paths, re)
	}
	return s, nil
}

// excluded reports whether file, whose contents are src, is skipped from
// formatting. golangci-lint checks the path first, then the contents.
func (s formatSkip) excluded(file string, src []byte) (bool, error) {
	if len(s.paths) > 0 {
		abs, err := filepath.Abs(file)
		if err != nil {
			return false, fmt.Errorf("formatters.exclusions.paths: %w", err)
		}
		rel, err := filepath.Rel(s.base, abs)
		if err != nil {
			return false, fmt.Errorf("formatters.exclusions.paths: %w", err)
		}
		for _, re := range s.paths {
			if re.MatchString(rel) {
				return true, nil
			}
		}
	}
	match, err := s.generated.IsGeneratedFile(file, src)
	if err != nil {
		return false, fmt.Errorf("detect a generated file %s: %w", file, err)
	}
	return match, nil
}

// enabledFormatters resolves the formatter list from `formatters.enable`,
// defaulting to gofmt when none are configured. Unknown names fail loudly.
func enabledFormatters(enable []string) []string {
	if len(enable) == 0 {
		return []string{"gofmt"}
	}
	known := map[string]bool{"gofmt": true, "gofumpt": true, "goimports": true}
	var unknown []string
	for _, n := range enable {
		if !known[n] {
			unknown = append(unknown, n)
		}
	}
	if len(unknown) > 0 {
		sort.Strings(unknown)
		fatal(fmt.Sprintf(
			"unsupported formatters in %s: %v (only gofmt, gofumpt, goimports are available)",
			configEnvVar, unknown,
		))
	}
	return enable
}

// formatBytes applies the enabled formatters to one file's bytes, in a fixed
// order (imports → gofmt → gofumpt) regardless of the order they were listed, so
// the result is deterministic. Each stage takes the previous stage's output.
func formatBytes(filename string, src []byte, enabled []string, fc *config.Formatters) ([]byte, error) {
	on := map[string]bool{}
	for _, n := range enabled {
		on[n] = true
	}
	out := src

	if on["goimports"] {
		// LocalPrefix drives the "local" import group; comma-separated.
		imports.LocalPrefix = strings.Join(fc.Settings.GoImports.LocalPrefixes, ",")
		// FormatOnly: sort/group/drop existing imports only. Adding missing
		// imports needs the module graph (breaks the hermetic per-package
		// sandbox), so it is intentionally not attempted here.
		res, err := imports.Process(filename, out, &imports.Options{
			FormatOnly: true,
			Comments:   true,
			TabIndent:  true,
			TabWidth:   8,
		})
		if err != nil {
			return nil, fmt.Errorf("goimports: %w", err)
		}
		out = res
	}

	if on["gofmt"] {
		var rules []golangcigofmt.RewriteRule
		for _, r := range fc.Settings.GoFmt.RewriteRules {
			rules = append(rules, golangcigofmt.RewriteRule{Pattern: r.Pattern, Replacement: r.Replacement})
		}
		// Simplify defaults to true in golangci-lint's config defaults.
		res, err := golangcigofmt.Source(filename, out, golangcigofmt.Options{
			NeedSimplify: fc.Settings.GoFmt.Simplify,
			RewriteRules: rules,
		})
		if err != nil {
			return nil, fmt.Errorf("gofmt: %w", err)
		}
		out = res
	}

	if on["gofumpt"] {
		s := fc.Settings.GoFumpt
		res, err := gofumpt.Source(out, gofumpt.Options{
			ModulePath: s.ModulePath,
			ExtraRules: s.ExtraRules,
			Extra: gofumpt.Extra{
				GroupParams:   s.Extra.GroupParams,
				ClotheReturns: s.Extra.ClotheReturns,
				BalanceCalls:  s.Extra.BalanceCalls,
			},
		})
		if err != nil {
			return nil, fmt.Errorf("gofumpt: %w", err)
		}
		out = res
	}

	return out, nil
}
