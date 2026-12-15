package main

import (
	"fmt"
	"os"
	"path/filepath"
	"slices"
	"sort"
	"strconv"
	"strings"

	"golang.org/x/tools/go/analysis"
	"gopkg.in/yaml.v3"
)

// golangciConfig is the subset of `.golangci.yml` (schema version 2) this driver
// understands: linter selection, per-linter `settings`, exclusions, the
// `formatters` block, and `run.relative-path-mode` (checked, see
// checkRelativePathMode). `output:`/`severity:`/`issues:` and the rest of
// `run:` are not parsed — see the package doc.
type golangciConfig struct {
	// baseDir is the directory holding the config file, which exclusion paths
	// are relative to (golangci's default `run.relative-path-mode: cfg`). Empty
	// when no config was given: paths then match as the analyzer reports them.
	baseDir string

	Version string `yaml:"version"`
	Run     struct {
		RelativePathMode string `yaml:"relative-path-mode"`
	} `yaml:"run"`
	Linters struct {
		// "standard" (default), "all", "none", or "fast". Only standard/all/none
		// are meaningful here; "fast" is treated as "standard".
		Default    string           `yaml:"default"`
		Enable     []string         `yaml:"enable"`
		Disable    []string         `yaml:"disable"`
		Settings   linterSettings   `yaml:"settings"`
		Exclusions exclusionsConfig `yaml:"exclusions"`
	} `yaml:"linters"`
	Formatters formattersConfig `yaml:"formatters"`
}

// exclusionsConfig mirrors golangci-lint v2's `linters.exclusions`: generated-
// file handling, built-in exclusion presets, per-rule scoping, and whole-file
// path filters. Every path regex matches the file's path relative to the config
// file's directory, as golangci's default `run.relative-path-mode: cfg` does.
type exclusionsConfig struct {
	// "lax" (default), "strict", or "disable" — how generated files are
	// detected and excluded. Empty is treated as "lax", matching golangci.
	Generated string `yaml:"generated"`
	// Built-in exclusion presets: "comments", "common-false-positives",
	// "legacy", "std-error-handling". Each expands to a set of exclude rules.
	Presets []string          `yaml:"presets"`
	Rules   []excludeRuleYAML `yaml:"rules"`
	// Whole-file path regexes: `paths` excludes issues in matching files;
	// `paths-except` excludes issues in files that match NONE of them.
	Paths       []string `yaml:"paths"`
	PathsExcept []string `yaml:"paths-except"`
}

// excludeRuleYAML is one `exclusions.rules` entry. All present conditions are
// AND-ed; `path-except` negates (the rule does not apply to matching paths), and
// `source` matches the text of the line the finding is on.
type excludeRuleYAML struct {
	Linters    []string `yaml:"linters"`
	Path       string   `yaml:"path"`
	PathExcept string   `yaml:"path-except"`
	Text       string   `yaml:"text"`
	Source     string   `yaml:"source"`
}

// linterSettings is `linters.settings` — per-linter configuration for the
// linters this driver ships. golangci v2 has no `gosimple` or `stylecheck`
// settings: their checks and knobs live under `staticcheck` (refuseV1 refuses
// the v1 names).
type linterSettings struct {
	Govet       govetSettings  `yaml:"govet"`
	Staticcheck honnefSettings `yaml:"staticcheck"`
}

// govetSettings mirrors golangci-lint's `linters.settings.govet`: which vet
// analyzers run, and per-analyzer flag values (e.g. `printf.funcs`).
type govetSettings struct {
	Enable     []string `yaml:"enable"`
	Disable    []string `yaml:"disable"`
	EnableAll  bool     `yaml:"enable-all"`
	DisableAll bool     `yaml:"disable-all"`
	// analyzer name → (flag name → value). Values are coerced to the flag's
	// string form (lists join on comma, bools to "true"/"false").
	Settings map[string]map[string]any `yaml:"settings"`
}

// honnefSettings mirrors golangci-lint v2's `linters.settings.staticcheck`.
// `checks` selects which honnef checks run (patterns: "all", "SA1000",
// "-ST1003", globs like "SA1*"); the remaining fields feed honnef's config
// (consumed by the ST checks ST1001/ST1003/ST1013).
type honnefSettings struct {
	Checks                  []string `yaml:"checks"`
	Initialisms             []string `yaml:"initialisms"`
	DotImportWhitelist      []string `yaml:"dot-import-whitelist"`
	HTTPStatusCodeWhitelist []string `yaml:"http-status-code-whitelist"`
}

// formattersConfig is the `formatters:` block: which formatters run and their
// settings. Mirrors golangci-lint v2 for gofmt/gofumpt/goimports.
type formattersConfig struct {
	Enable []string `yaml:"enable"`
	// Exclusions mirrors golangci-lint v2's `formatters.exclusions`: generated
	// files are skipped from formatting (default "lax"), plus whole-file path
	// regexes. Skipped files are neither rewritten (`format`) nor reported
	// (`format-check`) — a generated file's own formatter output is not ours to
	// enforce.
	Exclusions struct {
		Generated string   `yaml:"generated"`
		Paths     []string `yaml:"paths"`
	} `yaml:"exclusions"`
	Settings struct {
		Gofmt struct {
			// Simplify is gofmt's -s. Unset means true, golangci's default.
			Simplify     *bool `yaml:"simplify"`
			RewriteRules []struct {
				Pattern     string `yaml:"pattern"`
				Replacement string `yaml:"replacement"`
			} `yaml:"rewrite-rules"`
		} `yaml:"gofmt"`
		Gofumpt struct {
			ModulePath string `yaml:"module-path"`
			ExtraRules bool   `yaml:"extra-rules"`
		} `yaml:"gofumpt"`
		Goimports struct {
			LocalPrefixes []string `yaml:"local-prefixes"`
		} `yaml:"goimports"`
	} `yaml:"settings"`
}

// loadConfig reads and parses a `.golangci.yml` at path. A missing path yields
// the zero config (→ the standard set), so an unconfigured repo still lints.
func loadConfig(path string) (golangciConfig, error) {
	var cfg golangciConfig
	if path == "" {
		return cfg, nil
	}
	abs, err := filepath.Abs(path)
	if err != nil {
		return cfg, fmt.Errorf("resolve %s: %w", path, err)
	}
	// Set before the parse (which leaves unexported fields alone), so a missing
	// file — the zero config — still has it.
	cfg.baseDir = filepath.Dir(abs)
	data, err := os.ReadFile(path)
	if err != nil {
		if os.IsNotExist(err) {
			return cfg, nil
		}
		return cfg, fmt.Errorf("read %s: %w", path, err)
	}
	// Before the struct parse: a v1 config can fail it on a v1-shaped value,
	// and that error would say nothing about the config being v1.
	if err := refuseV1(data); err != nil {
		return cfg, fmt.Errorf("%s: %w", path, err)
	}
	if err := yaml.Unmarshal(data, &cfg); err != nil {
		return cfg, fmt.Errorf("parse %s: %w", path, err)
	}
	if err := checkRelativePathMode(cfg.Run.RelativePathMode); err != nil {
		return cfg, fmt.Errorf("%s: %w", path, err)
	}
	return cfg, nil
}

// checkRelativePathMode accepts the `run.relative-path-mode` values whose base
// heph-govet uses: the config file's directory. That is golangci's default
// ("" and "cfg"), and "gomod" too: heph stages the `.golangci.yml` heph-govet
// reads from the module root, next to go.mod, so the go.mod's directory is the
// config's. "gitroot" and "wd" name a directory heph-govet does not know (the
// sandbox has no repository, and its working directory is not the user's), so
// a config using them is refused rather than matched against the wrong base.
func checkRelativePathMode(mode string) error {
	switch mode {
	case "", "cfg", "gomod":
		return nil
	default:
		return fmt.Errorf("run.relative-path-mode: %q is not supported: heph-govet matches "+
			"exclusion paths relative to the config file's directory (\"cfg\", or \"gomod\": "+
			"the config sits next to go.mod)", mode)
	}
}

// v1Keys are golangci-lint v1 config keys that v2 moved or removed (none of
// them is in v2's config structs). heph-govet reads only v2's, so a v1 config
// parses as an empty one: every setting and exclusion in it would be dropped
// without a word, and the module linted with the defaults.
//
// `linters.settings.gosimple` / `.stylecheck` are v2-shaped, but name linters
// v2 folded into `staticcheck`: a half-migrated config.
var v1Keys = [][]string{
	{"linters-settings"},
	{"linters", "disable-all"},
	{"linters", "enable-all"},
	{"linters", "presets"},
	{"linters", "fast"},
	{"linters", "settings", "gosimple"},
	{"linters", "settings", "stylecheck"},
	{"issues", "exclude"},
	{"issues", "exclude-rules"},
	{"issues", "exclude-dirs"},
	{"issues", "exclude-files"},
	{"issues", "exclude-use-default"},
	{"issues", "exclude-generated"},
	{"issues", "include"},
	{"run", "skip-dirs"},
	{"run", "skip-files"},
}

// v1Linters are linter names golangci v2 removed by folding them into
// `staticcheck`. v2 refuses them in `linters.enable`/`disable` as unknown.
var v1Linters = []string{"gosimple", "stylecheck"}

// migrateHint ends every v1 refusal.
const migrateHint = "heph-govet reads v2 configs only; convert it with `golangci-lint migrate` " +
	"(https://golangci-lint.run/docs/product/migration-guide/)"

// refuseV1 fails on a config golangci-lint v2 would refuse as a v1 one: a
// `version` other than "2", a key only v1 has, or a v1 linter name in
// `linters.enable`/`disable`. (A config with no `version` key at all is read
// as v2: golangci requires the key, heph-govet does not. An explicit
// `version:` with no value is refused, as golangci refuses it.)
func refuseV1(data []byte) error {
	var raw map[string]any
	if err := yaml.Unmarshal(data, &raw); err != nil {
		return err
	}
	if v, ok := raw["version"]; ok {
		if shown, isV2 := configVersion(v); !isV2 {
			return fmt.Errorf("unsupported config version %s (want \"2\"): %s", shown, migrateHint)
		}
	}
	var found []string
	for _, key := range v1Keys {
		if _, present := lookup(raw, key); present {
			found = append(found, strings.Join(key, "."))
		}
	}
	for _, list := range []string{"enable", "disable"} {
		names, _ := lookup(raw, []string{"linters", list})
		items, _ := names.([]any)
		for _, item := range items {
			if name, ok := item.(string); ok && slices.Contains(v1Linters, name) {
				found = append(found, fmt.Sprintf("linters.%s: %s", list, name))
			}
		}
	}
	if len(found) > 0 {
		return fmt.Errorf("looks like a golangci-lint v1 config (v1-only keys: %s): %s",
			strings.Join(found, ", "), migrateHint)
	}
	return nil
}

// configVersion renders a `version` value for an error and says whether it is
// v2: the string "2", or the number 2 (golangci decodes either to "2").
func configVersion(v any) (shown string, isV2 bool) {
	switch t := v.(type) {
	case nil:
		return "null", false
	case string:
		return strconv.Quote(t), t == "2"
	case int:
		return strconv.Itoa(t), t == 2
	case float64:
		return strconv.FormatFloat(t, 'f', -1, 64), t == 2
	default:
		return fmt.Sprint(t), false
	}
}

// lookup walks a parsed YAML document along key.
func lookup(doc map[string]any, key []string) (any, bool) {
	node := any(doc)
	for _, k := range key {
		m, ok := node.(map[string]any)
		if !ok {
			return nil, false
		}
		if node, ok = m[k]; !ok {
			return nil, false
		}
	}
	return node, true
}

// defaultGroupWarning names what cfg's `linters.default` group turns on in
// golangci-lint that heph-govet does not run, or returns "" when it turns on
// nothing of the kind. A linter written in `linters.enable` is refused instead
// (selectAnalyzers' unknown list), but a group only ever reaches the registry's
// own linters, so without this a lint that golangci-lint fails passes here and
// says nothing.
//
//   - `standard` (also the default when `default:` is unset) is errcheck,
//     ineffassign, staticcheck, unused and govet upstream; the three not run
//     here are named unless `linters.disable` lists them.
//   - `all` and `fast` are sets golangci-lint defines per release, which this
//     binary does not carry, so the warning names what does run instead. Only
//     `default: none` with `enable` silences it.
func defaultGroupWarning(cfg golangciConfig, r map[string][]*analysis.Analyzer) string {
	switch cfg.Linters.Default {
	case "", "standard":
		var notRun []string
		for _, n := range standardNotRun {
			if !slices.Contains(cfg.Linters.Disable, n) {
				notRun = append(notRun, n)
			}
		}
		if len(notRun) == 0 {
			return ""
		}
		return fmt.Sprintf(
			"linters.default: standard includes %s, which heph-govet does not run; "+
				"golangci-lint would. Add them to linters.disable to silence this warning",
			strings.Join(notRun, ", "),
		)
	case "all", "fast":
		ran := defaultAll(r)
		sort.Strings(ran)
		return fmt.Sprintf(
			"linters.default: %s enables golangci-lint linters heph-govet does not run: "+
				"only %s run here. Use linters.default: none with linters.enable "+
				"to select only those, and silence this warning",
			cfg.Linters.Default, strings.Join(ran, ", "),
		)
	}
	return ""
}

// selectAnalyzers resolves the enabled linter set from cfg against the registry,
// then flattens to the concrete analyzers to run. It also returns the
// analyzer→golangci-linter-name map (for `//nolint:<linter>` and
// `exclusions.rules[].linters` matching; registry names are golangci v2's, so
// every honnef check is `staticcheck`). Unknown
// linter names (e.g. a formatter or a linter not yet mapped here) are reported
// so they fail loudly rather than being silently ignored.
func selectAnalyzers(cfg golangciConfig, r map[string][]*analysis.Analyzer) ([]*analysis.Analyzer, map[*analysis.Analyzer]string, []string, error) {
	enabled := map[string]bool{}
	switch cfg.Linters.Default {
	case "", "standard", "fast":
		for _, n := range defaultStandard {
			enabled[n] = true
		}
	case "all":
		for _, n := range defaultAll(r) {
			enabled[n] = true
		}
	case "none":
		// start empty
	default:
		return nil, nil, nil, fmt.Errorf("unknown linters.default %q", cfg.Linters.Default)
	}

	var unknown []string
	for _, n := range cfg.Linters.Enable {
		if _, ok := r[n]; !ok {
			unknown = append(unknown, n)
			continue
		}
		enabled[n] = true
	}
	for _, n := range cfg.Linters.Disable {
		delete(enabled, n)
	}

	// Deterministic order: by linter name, analyzers in registry order.
	names := make([]string, 0, len(enabled))
	for n := range enabled {
		names = append(names, n)
	}
	sort.Strings(names)

	seen := map[*analysis.Analyzer]bool{}
	linterOf := map[*analysis.Analyzer]string{}
	var out []*analysis.Analyzer
	for _, n := range names {
		for _, a := range r[n] {
			if !seen[a] {
				seen[a] = true
				linterOf[a] = n
				out = append(out, a)
			}
		}
	}
	sort.Strings(unknown)
	return out, linterOf, unknown, nil
}
