package main

// `heph-govet -explain` (spec D17/A18): what a golangci-lint config enables
// and suppresses, as one JSON document on stdout. It is a plugin-to-binary
// interface like -format: the Go plugin's inspect target runs it and reads
// `explain`, the document's version, and refuses one it does not know.
//
//	HEPH_GOVET_GOLANGCI_CONFIG=<cfg> heph-govet -explain [-heph-root=<dir>]
//	    [-heph-run-go=<go1.x>] [-heph-module=<module path>]
//
// Every linter golangci-lint would run is listed with what enabled it:
// `default: <group>` (`linters.default`), `linters.enable` or
// `formatters.enable` with the entry's config:line, or `always` (typecheck);
// with its analyzer count. Then the display caps and the exclusions in
// effect, each rule, preset and path pattern with its config:line. Paths are
// relative to -heph-root when it is given.

import (
	"cmp"
	"encoding/json"
	"fmt"
	"io"
	"os"
	"slices"
	"strconv"
	"strings"

	"github.com/golangci/golangci-lint/v2/pkg/config"
	"github.com/golangci/golangci-lint/v2/pkg/goanalysis"
	"github.com/golangci/golangci-lint/v2/pkg/lint/lintersdb"
)

// explainVersion is the -explain document's `explain`. A bump is for a
// change to the meaning of a field; an added field is not one.
const explainVersion = 1

type explainDoc struct {
	Explain int `json:"explain"`
	// Config is the config file, "" when golangci-lint's defaults apply.
	Config        string `json:"config"`
	ConfigVersion string `json:"config_version"`
	RunGo         string `json:"run_go"`
	// Default is `linters.default`, `standard` when unset.
	Default            string          `json:"default"`
	Linters            []explainLinter `json:"linters"`
	MaxIssuesPerLinter int             `json:"max_issues_per_linter"`
	MaxSameIssues      int             `json:"max_same_issues"`
	UniqByLine         bool            `json:"uniq_by_line"`
	Exclusions         explainExcl     `json:"exclusions"`
}

type explainLinter struct {
	Name string `json:"name"`
	// Source is `default: <group>`, `linters.enable`, `formatters.enable` or `always`.
	Source string `json:"source"`
	// At is the enabling entry's config:line, for the two `enable` sources.
	At        string `json:"at,omitempty"`
	Analyzers int    `json:"analyzers"`
}

type explainExcl struct {
	// Generated is `linters.exclusions.generated`: lax, strict or disable.
	Generated   string         `json:"generated"`
	Presets     []explainEntry `json:"presets"`
	Rules       []explainEntry `json:"rules"`
	Paths       []explainEntry `json:"paths"`
	PathsExcept []explainEntry `json:"paths_except"`
}

// explainEntry is one exclusion: `by` is the name the report's suppression
// records give it (suppress.go), `what` what it matches.
type explainEntry struct {
	By   string `json:"by"`
	What string `json:"what,omitempty"`
	At   string `json:"at,omitempty"`
}

// runExplain is `heph-govet -explain`: exit 0 with the document, 2 on a
// config heph-govet refuses or cannot load.
func runExplain(args []string) {
	opts, rest, err := parseHephArgs(args)
	if err != nil {
		fatal(err.Error())
	}
	if len(rest) != 0 {
		fatal(fmt.Sprintf("-explain takes no arguments, got %q", rest))
	}
	resetEnv(opts)
	out, err := redirectStdout()
	if err != nil {
		fatal(err.Error())
	}
	if err := explain(out, os.Getenv(configEnvVar), opts); err != nil {
		fatal(err.Error())
	}
}

func explain(w io.Writer, cfgPath string, opts hephOptions) error {
	cfgLog := newRecLog("golangci-lint config")
	lc, err := loadLintConfig(cfgPath, cmpOr(opts.runGo, formatGoVersion), cfgLog)
	if err != nil {
		return err
	}
	if err := cfgLog.check(false); err != nil {
		return err
	}
	p := &plan{lc: lc, opts: opts}
	var m *lintersdb.Manager
	if err := buildGolangci(opts.module, func() (err error) {
		m, err = lintersdb.NewManager(newRecLog("golangci-lint"), lc.cfg, lintersdb.NewLinterBuilder())
		return err
	}); err != nil {
		return fmt.Errorf("resolve linters: %w", err)
	}
	enabled, err := m.GetEnabledLintersMap()
	if err != nil {
		return fmt.Errorf("resolve linters: %w", err)
	}

	group := cmp.Or(lc.cfg.Linters.Default, config.GroupStandard)
	source := map[string]explainLinter{}
	for _, list := range []struct {
		key   string
		names []string
	}{{"linters.enable", lc.cfg.Linters.Enable}, {"formatters.enable", lc.cfg.Formatters.Enable}} {
		keys := strings.Split(list.key, ".")
		for i, name := range list.names {
			for _, lcfg := range m.GetLinterConfigs(name) {
				// golangci-lint enables both lists in one pass (Manager.build),
				// so the first entry naming a linter is the one shown.
				if _, ok := source[lcfg.Name()]; !ok {
					source[lcfg.Name()] = explainLinter{Source: list.key, At: p.configAt(lc.seqItem(i, "", keys...))}
				}
			}
		}
	}
	doc := explainDoc{
		Explain:            explainVersion,
		ConfigVersion:      lc.cfg.Version,
		RunGo:              lc.cfg.Run.Go,
		Default:            group,
		Linters:            []explainLinter{},
		MaxIssuesPerLinter: lc.cfg.Issues.MaxIssuesPerLinter,
		MaxSameIssues:      lc.cfg.Issues.MaxSameIssues,
		UniqByLine:         lc.cfg.Issues.UniqByLine,
	}
	if lc.path != "" {
		doc.Config, _ = p.workspaceRel(lc.absPath)
	}
	for _, name := range slices.Sorted(func(yield func(string) bool) {
		for n := range enabled {
			if !yield(n) {
				return
			}
		}
	}) {
		l, ok := source[name]
		if !ok {
			l.Source = "default: " + group
			if name == "typecheck" && !enabledByGroup(m, group, name) {
				l.Source = "always"
			}
		}
		l.Name = name
		if gl, ok := enabled[name].Linter.(*goanalysis.Linter); ok {
			ll, err := extractLinter(gl)
			if err != nil {
				return err
			}
			l.Analyzers = len(ll.analyzers)
		}
		doc.Linters = append(doc.Linters, l)
	}

	ex := lc.cfg.Linters.Exclusions
	doc.Exclusions = explainExcl{Generated: ex.Generated, Presets: []explainEntry{}, Rules: []explainEntry{},
		Paths: []explainEntry{}, PathsExcept: []explainEntry{}}
	for _, preset := range ex.Presets {
		doc.Exclusions.Presets = append(doc.Exclusions.Presets, explainEntry{By: preset,
			At: p.configAt(lc.seqItem(-1, preset, "linters", "exclusions", "presets"))})
	}
	for i, r := range ex.Rules {
		doc.Exclusions.Rules = append(doc.Exclusions.Rules, explainEntry{
			By: "linters.exclusions.rules[" + strconv.Itoa(i) + "]", What: ruleSummary(r.BaseRule),
			At: p.configAt(lc.seqItem(i, "", "linters", "exclusions", "rules"))})
	}
	for i, pat := range ex.Paths {
		doc.Exclusions.Paths = append(doc.Exclusions.Paths, explainEntry{By: pat,
			At: p.configAt(lc.seqItem(i, "", "linters", "exclusions", "paths"))})
	}
	for i, pat := range ex.PathsExcept {
		doc.Exclusions.PathsExcept = append(doc.Exclusions.PathsExcept, explainEntry{By: pat,
			At: p.configAt(lc.seqItem(i, "", "linters", "exclusions", "paths-except"))})
	}

	data, err := json.Marshal(doc)
	if err != nil {
		return fmt.Errorf("encode the explain document: %w", err)
	}
	if _, err := w.Write(append(data, '\n')); err != nil {
		return fmt.Errorf("write the explain document: %w", err)
	}
	return nil
}

// enabledByGroup reports whether `linters.default: group` enables name, as
// lintersdb.Manager.build reads the group.
func enabledByGroup(m *lintersdb.Manager, group, name string) bool {
	for _, lcfg := range m.GetLinterConfigs(name) {
		switch group {
		case config.GroupAll:
			return true
		case config.GroupFast:
			return !lcfg.IsSlowLinter()
		case config.GroupStandard:
			return lcfg.FromGroup(config.GroupStandard)
		}
	}
	return false
}

// ruleSummary is what an exclusion rule matches, as golangci-lint's own
// `Skipped N issues by rules: [...]` log line words it.
func ruleSummary(r config.BaseRule) string {
	var parts []string
	add := func(k, v string) {
		if v != "" {
			parts = append(parts, k+": "+strconv.Quote(v))
		}
	}
	add("Text", r.Text)
	add("Source", r.Source)
	add("Path", r.Path)
	add("Path Except", r.PathExcept)
	add("Linters", strings.Join(r.Linters, ", "))
	return strings.Join(parts, ", ")
}
