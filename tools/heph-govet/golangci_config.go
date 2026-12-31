package main

// Config loading. The config is golangci-lint's own
// `config.Config`, loaded by golangci-lint's own loader: its defaults, its v1
// refusal, its validation and its deprecations. heph-govet adds only what the
// per-package, cached model needs:
//
//   - the loader gets the explicit config path and never searches (NoConfig
//     when there is none), so a `.golangci.yml` in the cwd or $HOME is unread;
//   - `run.go` comes from the unitchecker cfg's GoVersion unless the file sets
//     it, so the loader never runs `go env`;
//   - `run.relative-path-mode: gomod` is read as `cfg` (identical, since heph
//     requires the config beside go.mod, and it avoids `go env GOMOD`);
//     `gitroot` and `wd` are refused;
//   - the keys that would make a cached result differ from golangci-lint's are
//     refused, naming the key and its config line (refusedKeys).

import (
	"fmt"
	"os"
	"path/filepath"
	"reflect"
	"slices"
	"strings"
	_ "unsafe" // go:linkname

	"github.com/spf13/pflag"
	"github.com/spf13/viper"
	"gopkg.in/yaml.v3"

	"github.com/golangci/golangci-lint/v2/pkg/config"
	"github.com/golangci/golangci-lint/v2/pkg/logutils"
)

// parseGoVersion is golangci-lint's own function, linked instead of copied. It
// turns go.mod's `go` or `toolchain` value into `run.go`. A golangci-lint bump
// that renames it fails the link.
//
//go:linkname parseGoVersion github.com/golangci/golangci-lint/v2/pkg/config.parseGoVersion
func parseGoVersion(v string) string

// flagDefaults are the defaults golangci-lint's `run` command binds through its
// flag set (pkg/commands/flagsets.go, setupLintersFlagSet / setupRunFlagSet /
// setupIssuesFlagSet). That package is a command, not a library: its flag
// helpers are internal, so these are mirrored, and TestMirroredSourceIsPinned
// fails when golangci-lint's flagsets.go changes. Output-only flags are left out.
var flagDefaults = map[string]any{
	"linters.default":              config.GroupStandard,
	"linters.fast-only":            false,
	"run.concurrency":              0,
	"run.modules-download-mode":    "",
	"run.issues-exit-code":         1,
	"run.tests":                    true,
	"run.allow-parallel-runners":   false,
	"run.allow-serial-runners":     false,
	"issues.max-issues-per-linter": 50,
	"issues.max-same-issues":       3,
	"issues.uniq-by-line":          true,
	"issues.new":                   false,
	"issues.new-from-rev":          "",
	"issues.new-from-patch":        "",
	"issues.new-from-merge-base":   "",
	"issues.whole-files":           false,
	"issues.fix":                   false,
}

// keyClass says what heph-govet does with a `run:`/`issues:` key.
type keyClass int

const (
	keyHonoured keyClass = iota // changes findings, and heph-govet does what golangci-lint does
	keyRefused                  // changes findings in a way a cached per-package result cannot: exit 2
	keyIgnored                  // shapes nothing heph reports
)

// runIssuesKeys classifies every `run:`/`issues:` field of golangci-lint's
// Config. TestEveryRunAndIssuesKeyIsClassified walks the struct by reflection,
// so a golangci-lint bump that adds a key fails until it is classified here.
var runIssuesKeys = map[string]keyClass{
	"run.timeout":                  keyIgnored,
	"run.concurrency":              keyIgnored,
	"run.go":                       keyHonoured,
	"run.relative-path-mode":       keyHonoured, // cfg; gomod read as cfg; gitroot/wd refused
	"run.build-tags":               keyRefused,
	"run.modules-download-mode":    keyIgnored,
	"run.enable-build-vcs":         keyIgnored, // only stamps `go list` output with VCS data
	"run.issues-exit-code":         keyIgnored,
	"run.tests":                    keyHonoured, // the gate (`go_lint_gate`) keeps the test variant's report
	"run.allow-parallel-runners":   keyIgnored,
	"run.allow-serial-runners":     keyIgnored,
	"issues.max-issues-per-linter": keyHonoured, // caps the gate's human output
	"issues.max-same-issues":       keyHonoured, // caps the gate's human output
	"issues.uniq-by-line":          keyHonoured,
	"issues.new-from-rev":          keyRefused,
	"issues.new-from-merge-base":   keyRefused,
	"issues.new-from-patch":        keyRefused,
	"issues.whole-files":           keyIgnored, // only narrows the new-from-* modes, which are refused
	"issues.new":                   keyRefused,
	"issues.fix":                   keyRefused, // heph's `lint` target applies the fixes
}

// refusedKey is one refusal: whether the loaded config sets it, and the way
// forward the message gives.
type refusedKey struct {
	key   string
	isSet func(*config.Config) bool
	why   string
}

const historyWhy = "heph caches each package's lint result on its inputs, and a result that depends on " +
	"the repository's history would not match golangci-lint's. To keep known findings from failing " +
	"the lint, use `//nolint` or `linters.exclusions.rules`"

var refusedKeys = []refusedKey{
	{"issues.new-from-rev", func(c *config.Config) bool { return c.Issues.DiffFromRevision != "" }, historyWhy},
	{"issues.new-from-merge-base", func(c *config.Config) bool { return c.Issues.DiffFromMergeBase != "" }, historyWhy},
	{"issues.new-from-patch", func(c *config.Config) bool { return c.Issues.DiffPatchFilePath != "" }, historyWhy},
	{"issues.new", func(c *config.Config) bool { return c.Issues.Diff }, historyWhy},
	{"run.build-tags", func(c *config.Config) bool { return len(c.Run.BuildTags) > 0 }, "heph lints each " +
		"package with the build tags of the target it builds, so a lint-only tag set would lint files no " +
		"target compiles. Declare the tags on the Go targets instead"},
	{"issues.fix", func(c *config.Config) bool { return c.Issues.NeedFix }, "heph's lint check only " +
		"reports, and never writes to the workspace. Remove the key and run the package's `lint` target " +
		"(`go_lint_fix`), which applies the suggested fixes"},
}

// lintConfig is a loaded golangci-lint config plus what heph-govet needs to
// name a key's line.
type lintConfig struct {
	cfg  *config.Config
	path string     // "" when there is no config file
	doc  *yaml.Node // the file's YAML, for config:line; nil without a file
	// absPath is path made absolute at load, for workspace-relative
	// config:line in the report (suppress.go) and -explain.
	absPath string
}

// loadLintConfig loads path (or golangci-lint's defaults when path is "") the
// way `golangci-lint run --config path` does. goVersion is go.mod's
// `toolchain` (-heph-run-go) or else the unitchecker cfg's GoVersion
// ("go1.22"), used as `run.go` unless the file sets it.
func loadLintConfig(path, goVersion string, log logutils.Log) (*lintConfig, error) {
	lc, err := loadGolangciConfig(path, goVersion, log, config.NewLintersLoader)
	if err != nil {
		return nil, err
	}
	for _, r := range refusedKeys {
		if r.isSet(lc.cfg) {
			return nil, lc.refusal(r.key, "is not supported: "+r.why)
		}
	}
	if len(lc.cfg.Linters.Settings.Custom) > 0 {
		names := make([]string, 0, len(lc.cfg.Linters.Settings.Custom))
		for n := range lc.cfg.Linters.Settings.Custom {
			names = append(names, n)
		}
		slices.Sort(names)
		return nil, lc.refusal("linters.settings.custom", fmt.Sprintf("custom linters are not supported "+
			"(%s): heph-govet runs golangci-lint's builtin linters only", strings.Join(names, ", ")))
	}
	return lc, nil
}

// formatGoVersion is `run.go` when no -heph-run-go is given to a `-format` run,
// which has no unitchecker cfg, and for a lint run whose cfg has no
// GoVersion: golangci-lint's own fallback (config.defaultGoVersion), so the
// loader never runs `go env`. Among the formatters only gofumpt's language
// version reads it.
const formatGoVersion = "1.22"

// loadFormatConfig loads path the way `golangci-lint fmt --config path` does,
// with goVersion as `run.go` unless the file sets it.
func loadFormatConfig(path, goVersion string, log logutils.Log) (*lintConfig, error) {
	return loadGolangciConfig(path, goVersion, log, config.NewFormattersLoader)
}

// newLoader is config.NewLintersLoader or config.NewFormattersLoader.
type newLoader func(logutils.Log, *viper.Viper, *pflag.FlagSet, config.LoaderOptions, *config.Config, []string) *config.Loader

// loadGolangciConfig is the part of loading both modes share: the explicit
// path or none, the closed relative-path-mode set, and `run.go`.
func loadGolangciConfig(path, goVersion string, log logutils.Log, newLoader newLoader) (*lintConfig, error) {
	lc := &lintConfig{cfg: config.NewDefault(), path: path, absPath: absConfigPath(path)}
	v := viper.New()
	for k, d := range flagDefaults {
		v.SetDefault(k, d)
	}

	if path != "" {
		data, err := os.ReadFile(path)
		if err != nil {
			return nil, fmt.Errorf("read golangci-lint config: %w", err)
		}
		var doc yaml.Node
		if err := yaml.Unmarshal(data, &doc); err != nil {
			return nil, fmt.Errorf("parse golangci-lint config %s: %w", path, err)
		}
		lc.doc = &doc
		switch mode := lc.scalar("run", "relative-path-mode"); mode {
		case "gitroot", "wd":
			return nil, lc.refusal("run.relative-path-mode", fmt.Sprintf("`%s` is not supported: it makes "+
				"paths depend on where golangci-lint runs, which a cached per-package result cannot. "+
				"Use `cfg` (the default) or `gomod`", mode))
		case "gomod":
			// heph requires the config beside go.mod, so `gomod` and `cfg` name
			// the same directory, and `cfg` needs no `go env GOMOD`.
			v.Set("run.relative-path-mode", "cfg")
		}
	}

	// The loader keeps a field the file lacks, so this is `run.go` unless the
	// file sets it; golangci-lint would otherwise read go.mod through `go env`,
	// and parse its `toolchain` or `go` line as here (go1.24rc1 is 1.24).
	lc.cfg.Run.Go = parseGoVersion(goVersion)

	loader := newLoader(log, v, pflag.NewFlagSet("heph-govet", pflag.ContinueOnError),
		config.LoaderOptions{Config: path, NoConfig: path == ""}, lc.cfg, nil)
	if err := loader.Load(config.LoadOptions{CheckDeprecation: true, Validation: true}); err != nil {
		return nil, fmt.Errorf("load golangci-lint config %s: %w", cmpOr(path, "(defaults)"), err)
	}
	if path != "" {
		// The loader resolves symlinks in the config's directory (on macOS,
		// /var is /private/var), while the files heph-govet lints are named
		// the way heph names them. A base path in the other spelling makes
		// every relative path `../..`-shaped, and exclusion paths stop
		// matching. The mode is always `cfg` here, so the base path is the
		// config's directory, spelled as heph spells it.
		// TestSymlinkedRootKeepsExclusionsAndWorkspacePaths fails without it.
		dir, err := filepath.Abs(filepath.Dir(path))
		if err != nil {
			return nil, fmt.Errorf("golangci-lint config directory: %w", err)
		}
		lc.cfg.SetConfigDir(dir)
		if err := setFieldOf("config.Config", reflect.ValueOf(lc.cfg).Elem(), "basePath", dir); err != nil {
			return nil, err
		}
	}
	return lc, nil
}

func cmpOr(a, b string) string {
	if a != "" {
		return a
	}
	return b
}

// node returns the YAML node at the dotted key path, or nil.
func (lc *lintConfig) node(keys ...string) *yaml.Node {
	_, n := lc.keyNode(keys...)
	return n
}

// keyNode returns the key and value nodes at the dotted key path, or nils.
func (lc *lintConfig) keyNode(keys ...string) (key, value *yaml.Node) {
	if lc.doc == nil || len(lc.doc.Content) == 0 {
		return nil, nil
	}
	n := lc.doc.Content[0]
	for _, k := range keys {
		if n.Kind != yaml.MappingNode {
			return nil, nil
		}
		key = nil
		for i := 0; i+1 < len(n.Content); i += 2 {
			if n.Content[i].Value == k {
				key, n = n.Content[i], n.Content[i+1]
				break
			}
		}
		if key == nil {
			return nil, nil
		}
	}
	return key, n
}

func (lc *lintConfig) scalar(keys ...string) string {
	if n := lc.node(keys...); n != nil && n.Kind == yaml.ScalarNode {
		return n.Value
	}
	return ""
}

// refusal is an error naming the key, the config line that sets it, and msg.
func (lc *lintConfig) refusal(key, msg string) error {
	where := cmpOr(lc.path, "golangci-lint config")
	if n, _ := lc.keyNode(strings.Split(key, ".")...); n != nil {
		where = fmt.Sprintf("%s:%d", where, n.Line)
	}
	return &refusalError{msg: fmt.Sprintf("%s: `%s` %s", where, key, msg)}
}

// refusalError is a config key or linter heph-govet will not run (exit 2).
type refusalError struct{ msg string }

func (e *refusalError) Error() string { return e.msg }

// runIssuesFieldKeys lists every `run.*`/`issues.*` key of golangci-lint's
// Config, from its mapstructure tags.
func runIssuesFieldKeys() []string {
	var keys []string
	t := reflect.TypeFor[config.Config]()
	for _, section := range []string{"Run", "Issues"} {
		f, _ := t.FieldByName(section)
		prefix := f.Tag.Get("mapstructure")
		for i := range f.Type.NumField() {
			sub := f.Type.Field(i)
			if tag := sub.Tag.Get("mapstructure"); tag != "" && tag != "-" {
				keys = append(keys, prefix+"."+tag)
			}
		}
	}
	return keys
}
