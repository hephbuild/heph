// Command heph-govet is a per-package go/analysis driver, built on
// golang.org/x/tools/go/analysis/unitchecker, with golangci-lint-style linter
// selection from a `.golangci.yml`.
//
// It is the per-package "unit" checker heph runs for the `lint` target. Unlike
// golangci-lint (which loads the whole package graph in one process and keeps
// analysis facts only in memory), unitchecker analyzes exactly ONE package per
// invocation:
//
//   - dependency type info comes from compiled export data (.a archives), wired
//     in via the cfg's PackageFile map — never by re-loading dep sources;
//   - dependency analysis FACTS come from each dep's serialized facts file, wired
//     in via the cfg's PackageVetx map;
//   - this package's own facts are written to cfg.VetxOutput, to be consumed by
//     dependents.
//
// That is the nogo / `go vet` model. It gives heph tight per-package caching and
// full interprocedural fidelity (e.g. printf wrapper detection across package
// boundaries), which export-data-only linting loses.
//
// # Linters
//
// golangci-lint does not own its analyzers — it curates upstream go/analysis
// packages. This binary imports those same upstream analyzers directly (see
// registry.go) and selects among them from a `.golangci.yml` (linters
// enable/disable/default). The config path is passed via the
// HEPH_GOVET_GOLANGCI_CONFIG environment variable by the heph go_lint driver.
//
// `//nolint` directives and the full `linters.exclusions` block ARE honored —
// `generated`, `presets`, `rules` (linter/path/path-except/text/source scoping),
// `paths`, and `paths-except`, with paths relative to the config file as
// golangci's default `run.relative-path-mode: cfg` has them: each analyzer's
// emission is wrapped with a suppressor (see filter.go), so the report this
// binary writes is already filtered.
//
// Not supported in this per-package model (by design):
//   - formatters (gofmt, gofumpt, goimports) — not go/analysis analyzers; they
//     run through `-format` instead (see format.go);
//   - `unused` — needs whole-program analysis, incompatible with per-unit facts.
//
// A linter named in `linters.enable` that this binary does not run is an
// error. One a `linters.default` group turns on (errcheck, ineffassign and
// unused in `standard`; most of `all`) is a warning: see defaultGroupWarning.
//
// # Invocation (by the heph go_lint driver)
//
//	HEPH_GOVET_GOLANGCI_CONFIG=/path/.golangci.yml heph-govet -json <cfg.cfg>
//
// unitchecker requires the cfg argument to end in ".cfg". With -json it writes
// facts to cfg.VetxOutput and prints diagnostics as JSON to stdout, exiting 0
// even when findings exist; the heph gate target decides pass/fail.
package main

import (
	"encoding/json"
	"fmt"
	"os"
	"strings"

	"golang.org/x/tools/go/analysis/unitchecker"
)

// configEnvVar names the environment variable carrying the `.golangci.yml` path.
const configEnvVar = "HEPH_GOVET_GOLANGCI_CONFIG"

// warningsEnvVar names the environment variable carrying the path heph-govet
// writes its warnings to (a JSON array of strings), for the go_lint driver to
// log. Unset: warnings go to stderr only.
const warningsEnvVar = "HEPH_GOVET_WARNINGS_OUT"

func main() {
	// Formatter subcommand: rewrites files, not go/analysis. Intercept before
	// unitchecker (which would reject `-format`). See format.go.
	if len(os.Args) > 1 && os.Args[1] == "-format" {
		runFormat(os.Args[2:])
		return
	}

	cfg, err := loadConfig(os.Getenv(configEnvVar))
	if err != nil {
		fatal(err.Error())
	}
	r, err := registry(cfg)
	if err != nil {
		fatal(err.Error())
	}
	analyzers, linterOf, unknown, err := selectAnalyzers(cfg, r)
	if err != nil {
		fatal(err.Error())
	}
	// Per-linter settings: govet flags (printf.funcs, shadow.strict, …) and
	// honnef initialisms/whitelists. Check selection already happened in the
	// registry (filterChecks) and analyzer resolution (resolveGovet).
	if err := applyGovetFlags(analyzers, cfg.Linters.Settings.Govet); err != nil {
		fatal(err.Error())
	}
	applyHonnefConfig(cfg.Linters.Settings)
	// Fail loudly on linters we can't run rather than silently dropping them.
	if len(unknown) > 0 {
		fatal(fmt.Sprintf(
			"unsupported linters in %s: %v\n(formatters and whole-program linters "+
				"like `unused` are not available in the per-package model; see heph-govet docs)",
			configEnvVar, unknown,
		))
	}
	if len(analyzers) == 0 {
		fatal("no analyzers enabled (check linters.default / linters.enable)")
	}
	if w := defaultGroupWarning(cfg, r); w != "" {
		if err := warn(os.Getenv(warningsEnvVar), w); err != nil {
			fatal(err.Error())
		}
	}
	if os.Getenv("HEPH_GOVET_DEBUG") != "" {
		for _, a := range analyzers {
			fmt.Fprintf(os.Stderr, "heph-govet: enabled analyzer %s\n", a.Name)
		}
	}

	// Apply `//nolint` + exclusion filtering by wrapping each analyzer's emission.
	sup, err := newSuppressor(cfg)
	if err != nil {
		fatal(err.Error())
	}
	analyzers = wrapAnalyzers(analyzers, linterOf, sup)

	// unitchecker reads every direct import's types from its vetx file; give the
	// imports heph has no facts for (stdlib, unlinted modules) one. See vetx.go.
	if last := len(os.Args) - 1; last > 0 && strings.HasSuffix(os.Args[last], ".cfg") {
		cfgPath, err := withVetxForEveryImport(os.Args[last])
		if err != nil {
			fatal(err.Error())
		}
		os.Args[last] = cfgPath
	}

	unitchecker.Main(analyzers...)
}

// warn prints a warning to stderr and, when out is set, writes the warnings as
// a JSON array of strings to out. stderr is only the target's log, which a
// passing run does not show, so the go_lint driver names out and logs what it
// finds there.
func warn(out string, warnings ...string) error {
	for _, w := range warnings {
		fmt.Fprintf(os.Stderr, "heph-govet: warning: %s\n", w)
	}
	if out == "" {
		return nil
	}
	b, err := json.Marshal(warnings)
	if err != nil {
		return fmt.Errorf("encoding warnings: %w", err)
	}
	if err := os.WriteFile(out, b, 0o644); err != nil {
		return fmt.Errorf("writing warnings to %s (%s): %w", out, warningsEnvVar, err)
	}
	return nil
}

func fatal(msg string) {
	fmt.Fprintf(os.Stderr, "heph-govet: %s\n", msg)
	os.Exit(2)
}
