package main

// The staged Go toolchain and the files a config names.
//
// Some linters read the Go toolchain or the module's go.mod:
//   - gocritic type-checks its embedded ruleguard rules against $GOROOT/src.
//   - depguard's default rule expands `$gostd` from it.
//   - revive's importer finds std imports under it, and reads their export data
//     from the cfg (stdexport.go).
//   - gomodguard and gomodguard_v2 read go.mod and run `go env -json`.
//   - gomoddirectives runs `go list -m -json`.
//
// heph stages the workspace's Go and the module's go.mod into the analyze
// target when its config names one of them, and passes them as -heph-goroot,
// -heph-gomod and -heph-gotmp. Every analyze target also gets the module root as
// -heph-module-dir, which heph-govet makes its working directory.
//
// heph-govet then pins the environment that `go` runs in, so the subprocesses
// those linters start read nothing but the staged go.mod. It refuses to run one
// of these linters without the staging, because the provider's reading of the
// config is only an optimization.

import (
	"embed"
	"fmt"
	"go/build"
	"go/parser"
	"go/token"
	"io/fs"
	"maps"
	"os"
	"path/filepath"
	"slices"
	"strconv"
	"strings"

	"golang.org/x/mod/modfile"

	"github.com/golangci/golangci-lint/v2/pkg/config"
	"github.com/golangci/golangci-lint/v2/pkg/lint/linter"
)

// toolchainLinters read the Go toolchain or go.mod. The heph provider's
// trigger list (plugin-go's lint_staging.rs) must match each of them. Its test
// every_heph_govet_toolchain_linter_is_a_trigger reads them from this file.
var toolchainLinters = []string{"depguard", "gocritic", "gomoddirectives", "gomodguard", "gomodguard_v2", "revive"}

// pinToolchainEnv sets the environment of the staged toolchain. `go` is the
// staged one and nothing else is on PATH. No workspace, toolchain switch,
// GOFLAGS, go/env file or proxy reaches it. Its caches are fresh directories
// under -heph-gotmp.
//
// Its HOME and XDG_CONFIG_HOME are fresh directories there too. The go command
// reads its telemetry mode under os.UserConfigDir, which is then the sandbox's
// and never the user's, and telemetry is off.
//
// go/build reads GOROOT before main, and a -trimpath binary has none of its
// own, so build.Default is updated too.
func pinToolchainEnv(opts hephOptions) error {
	dirs := map[string]string{
		"GOCACHE":         filepath.Join(opts.gotmp, "cache"),
		"GOPATH":          filepath.Join(opts.gotmp, "path"),
		"GOMODCACHE":      filepath.Join(opts.gotmp, "modcache"),
		"HOME":            filepath.Join(opts.gotmp, "home"),
		"XDG_CONFIG_HOME": filepath.Join(opts.gotmp, "config"),
	}
	for _, k := range slices.Sorted(maps.Keys(dirs)) {
		if err := os.MkdirAll(dirs[k], 0o755); err != nil {
			return fmt.Errorf("create %s: %w", k, err)
		}
		_ = os.Setenv(k, dirs[k])
	}
	if err := telemetryOff(); err != nil {
		return err
	}
	for k, v := range map[string]string{
		"GOROOT":      opts.goroot,
		"PATH":        filepath.Join(opts.goroot, "bin"),
		"GOWORK":      "off",
		"GOTOOLCHAIN": "local",
		"GOFLAGS":     "",
		"GOENV":       "off",
		"GO111MODULE": "on",
		"GOPROXY":     "off",
	} {
		_ = os.Setenv(k, v)
	}
	build.Default.GOROOT = opts.goroot
	build.Default.GOPATH = dirs["GOPATH"]
	// go/build answers a non-std import path through `go list` in module
	// mode whenever its Context has no file-system hook. In the sandbox that
	// can only fail for a dependency (no proxy, an empty module cache), so
	// ruleguard's importer (which copies build.Default) would never reach the
	// DSL served under GOPATH. A hook with the default's own behaviour keeps
	// go/build in GOPATH mode. checkRuleguard refuses every other non-std
	// import of a rule file.
	build.Default.JoinPath = filepath.Join
	return serveRuleguardDSL(dirs["GOPATH"])
}

// telemetryOff writes the go command's telemetry mode file, as `go telemetry
// off` does, under the sandbox's os.UserConfigDir (pinToolchainEnv has set
// HOME and XDG_CONFIG_HOME). Without it a fresh home is telemetry's default
// mode, local: every staged go writes counters and starts a detached sidecar
// (golang.org/x/telemetry's parent) that outlives it and writes under
// -heph-gotmp while heph removes it. No environment variable turns it off;
// the mode file is what x/telemetry reads.
func telemetryOff() error {
	cfg, err := os.UserConfigDir()
	if err != nil {
		return fmt.Errorf("telemetry mode file: %w", err)
	}
	dir := filepath.Join(cfg, "go", "telemetry")
	if err := os.MkdirAll(dir, 0o755); err != nil {
		return fmt.Errorf("telemetry mode file: %w", err)
	}
	if err := os.WriteFile(filepath.Join(dir, "mode"), []byte("off"), 0o644); err != nil {
		return fmt.Errorf("telemetry mode file: %w", err)
	}
	return nil
}

// ruleguardDSL is github.com/quasilyte/go-ruleguard/dsl at the version in
// heph-govet's module graph (TestEmbeddedRuleguardDSLIsPinned). ruleguard
// typechecks a rule file with go/build, which finds its DSL import under
// GOROOT or GOPATH. The sandbox has no proxy and an empty module cache, so
// heph-govet serves this copy from the GOPATH it set up. The sources carry a
// .txt suffix so no Go tool (gofmt, vet) treats them as this module's.
//
//go:embed _ruleguarddsl
var ruleguardDSL embed.FS

const ruleguardDSLPath = "github.com/quasilyte/go-ruleguard/dsl"

// serveRuleguardDSL writes the embedded DSL sources under gopath/src.
func serveRuleguardDSL(gopath string) error {
	dst := filepath.Join(gopath, "src", filepath.FromSlash(ruleguardDSLPath))
	return fs.WalkDir(ruleguardDSL, "_ruleguarddsl", func(p string, d fs.DirEntry, err error) error {
		if err != nil {
			return err
		}
		out := filepath.Join(dst, filepath.FromSlash(strings.TrimSuffix(strings.TrimPrefix(p, "_ruleguarddsl"), ".txt")))
		if d.IsDir() {
			return os.MkdirAll(out, 0o755)
		}
		data, err := ruleguardDSL.ReadFile(p)
		if err != nil {
			return err
		}
		if err := os.WriteFile(out, data, 0o644); err != nil {
			return fmt.Errorf("serve the ruleguard DSL: %w", err)
		}
		return nil
	})
}

// enterModule makes the module root the working directory, as golangci-lint
// runs at the module root: gomodguard reads ./go.mod, gomoddirectives runs
// `go list -m` there, and ruleguard globs, goheader's template-path and
// gomodguard_v2's local replaces are relative to it.
//
// heph runs heph-govet in the package's directory. It passes the root as
// -heph-module-dir to every analyze target, whatever its config enables, so the
// working directory never depends on which linters get a staged toolchain. An
// older driver does not pass it: the staged go.mod's directory is used then.
// With neither, heph-govet stays where it was run.
func enterModule(opts hephOptions) error {
	var dir, from string
	switch {
	case opts.moduleDir != "":
		dir, from = opts.moduleDir, "-heph-module-dir"
	case opts.gomod != "":
		dir, from = filepath.Dir(opts.gomod), "-heph-gomod"
	default:
		return nil
	}
	if err := os.Chdir(dir); err != nil {
		return fmt.Errorf("enter the module directory of %s: %w", from, err)
	}
	// os.Getwd, and the go command, answer $PWD when it names the working
	// directory, and otherwise the path with its symlinks resolved (on macOS,
	// /tmp is /private/tmp): a path a linter builds from it would then be
	// outside -heph-root.
	return os.Setenv("PWD", dir)
}

// absPaths makes the path flags absolute and clean, before enterModule
// changes the working directory under them.
func (o *hephOptions) absPaths() error {
	for _, p := range []*string{&o.root, &o.moduleDir, &o.goroot, &o.gomod, &o.gotmp} {
		if *p == "" {
			continue
		}
		if filepath.IsAbs(*p) {
			*p = filepath.Clean(*p)
			continue
		}
		abs, err := filepath.Abs(*p)
		if err != nil {
			return fmt.Errorf("make %s absolute: %w", *p, err)
		}
		*p = abs
	}
	return nil
}

// forceRuleguardFailOn sets gocritic's ruleguard `failOn: all` when it loads
// rule files. go-critic otherwise logs a rule file it cannot load with
// the standard library's `log` and lints without it. golangci-lint lower-cases
// setting keys, so every spelling of `failOn` is replaced by one.
func forceRuleguardFailOn(cfg *config.Config) {
	for check, params := range cfg.Linters.Settings.Gocritic.SettingsPerCheck {
		if !strings.EqualFold(check, "ruleguard") || ruleguardRules(params) == "" {
			continue
		}
		for k := range params {
			if strings.EqualFold(k, "failOn") {
				delete(params, k)
			}
		}
		params["failon"] = "all"
	}
}

// ruleguardRules is the ruleguard `rules` setting: comma-separated globs.
func ruleguardRules(params config.GoCriticCheckSettings) string {
	for k, v := range params {
		if strings.EqualFold(k, "rules") {
			s, _ := v.(string)
			return s
		}
	}
	return ""
}

// checkStaging is what heph-govet refuses about the linters a config enables
// before any of them is set up (exit 2):
//   - one of toolchainLinters without the staged toolchain;
//   - a goheader year token;
//   - a config-named file outside the workspace;
//   - a ruleguard rule file that imports a rule bundle.
func checkStaging(lc *lintConfig, enabled map[string]*linter.Config, opts hephOptions) error {
	for _, name := range toolchainLinters {
		if _, ok := enabled[name]; !ok {
			continue
		}
		if opts.goroot == "" || opts.gomod == "" {
			return &refusalError{msg: fmt.Sprintf("linter `%s` reads the Go toolchain and the module's go.mod, "+
				"and heph-govet was run without them (-heph-goroot, -heph-gomod). heph stages them when the "+
				"module's golangci-lint config names the linter; an analyze target without them is a heph bug", name)}
		}
	}
	replacer := config.NewPlaceholderReplacer(lc.cfg)
	if _, ok := enabled["goheader"]; ok {
		if err := checkGoheader(lc, replacer, opts); err != nil {
			return err
		}
	}
	if _, ok := enabled["gocritic"]; ok {
		if err := checkRuleguard(lc, replacer, opts); err != nil {
			return err
		}
	}
	if _, ok := enabled["gomodguard_v2"]; ok && opts.gomod != "" {
		if err := checkLocalReplaces(lc, opts); err != nil {
			return err
		}
	}
	return nil
}

// goheaderYearTokens are go-header's tokens whose value is the date of the run
// or of the file's last commit.
var goheaderYearTokens = []string{"year", "year-range", "mod-year", "mod-year-range"}

// checkGoheader refuses a goheader template or value naming a year token heph
// cannot reproduce: `YEAR` and `YEAR-RANGE` are today's year unless
// the config defines them, and go-header always derives `MOD-YEAR` and
// `MOD-YEAR-RANGE` from git, overriding any definition.
func checkGoheader(lc *lintConfig, replacer *strings.Replacer, opts hephOptions) error {
	s := lc.cfg.Linters.Settings.Goheader
	defined := map[string]bool{}
	var texts []string
	for _, kind := range slices.Sorted(maps.Keys(s.Values)) {
		for _, k := range slices.Sorted(maps.Keys(s.Values[kind])) {
			defined[strings.ToLower(k)] = true
			texts = append(texts, s.Values[kind][k])
		}
	}
	template := s.Template
	if path := replacer.Replace(s.TemplatePath); path != "" {
		if err := namedFileInside(lc, "linters.settings.goheader.template-path", path, opts.root); err != nil {
			return err
		}
		if template == "" {
			// A file go-header cannot read is go-header's error to report.
			if data, err := os.ReadFile(path); err == nil {
				template = string(data)
			}
		}
	}
	texts = append([]string{template}, texts...)
	for _, text := range texts {
		for _, tok := range goheaderTokens(text) {
			if !slices.Contains(goheaderYearTokens, tok) {
				continue
			}
			switch {
			case strings.HasPrefix(tok, "mod-"):
				return lc.refusal("linters.settings.goheader", fmt.Sprintf("uses `{{ %s }}`, which is not "+
					"supported: go-header reads it from the file's git history, so the result depends on the "+
					"checkout and the date it runs. Write the year into the template, or match any year with "+
					"a regexp value: `values: {regexp: {YEAR: '20\\d\\d'}}` and `{{ YEAR }}`", strings.ToUpper(tok)))
			case defined[tok] || (tok == "year-range" && defined["year"]):
				continue
			default:
				return lc.refusal("linters.settings.goheader", fmt.Sprintf("uses `{{ %s }}` without defining "+
					"it: go-header fills it in with the current year, which makes a cached result depend on "+
					"the date it ran. Write the year into the template, or define it as a regexp value: "+
					"`values: {regexp: {YEAR: '20\\d\\d'}}`", strings.ToUpper(tok)))
			}
		}
	}
	return nil
}

// goheaderTokens is every `{{ name }}` in text, as go-header reads them:
// trimmed and lower-cased.
func goheaderTokens(text string) []string {
	var toks []string
	for {
		start := strings.Index(text, "{{")
		if start < 0 {
			return toks
		}
		end := strings.Index(text[start:], "}}")
		if end < 0 {
			return toks
		}
		toks = append(toks, strings.ToLower(strings.TrimSpace(text[start+2:start+end])))
		text = text[start+end+2:]
	}
}

// ruleguardImports are the imports a ruleguard rule file may have besides the
// standard library: its DSL. Anything else is a rule bundle, which ruleguard
// resolves from the module cache or the network.
var ruleguardImports = []string{"github.com/quasilyte/go-ruleguard/dsl", "github.com/quasilyte/go-ruleguard/dsl/types"}

// checkRuleguard refuses a ruleguard rule file outside the workspace or one
// importing a rule bundle. The globs are go-critic's: comma separated, matched
// with filepath.Glob from the module directory.
func checkRuleguard(lc *lintConfig, replacer *strings.Replacer, opts hephOptions) error {
	const key = "linters.settings.gocritic.settings.ruleguard.rules"
	for check, params := range lc.cfg.Linters.Settings.Gocritic.SettingsPerCheck {
		if !strings.EqualFold(check, "ruleguard") {
			continue
		}
		for _, pattern := range strings.Split(replacer.Replace(ruleguardRules(params)), ",") {
			pattern = strings.TrimSpace(pattern)
			if pattern == "" {
				continue
			}
			matches, err := filepath.Glob(pattern)
			if err != nil {
				continue // go-critic's error to report
			}
			for _, file := range matches {
				if err := namedFileInside(lc, key, file, opts.root); err != nil {
					return err
				}
				f, err := parser.ParseFile(token.NewFileSet(), file, nil, parser.ImportsOnly)
				if err != nil {
					continue // ruleguard's error to report, with failOn: all
				}
				for _, imp := range f.Imports {
					path, err := strconv.Unquote(imp.Path.Value)
					if err != nil || isStdImport(path) || slices.Contains(ruleguardImports, path) {
						continue
					}
					return lc.refusal(key, fmt.Sprintf("names %s, which imports %q: rule bundles are not "+
						"supported, because ruleguard loads them from the module cache or the network. Copy the "+
						"bundle's rules into a rule file of this module", file, path))
				}
			}
		}
	}
	return nil
}

// isStdImport is whether an import path is the standard library's: no dot in
// its first element.
func isStdImport(path string) bool {
	first, _, _ := strings.Cut(path, "/")
	return !strings.Contains(first, ".")
}

// checkLocalReplaces refuses a local `replace` in go.mod whose go.mod
// gomodguard_v2 would read from outside the workspace.
func checkLocalReplaces(lc *lintConfig, opts hephOptions) error {
	data, err := os.ReadFile(opts.gomod)
	if err != nil {
		return fmt.Errorf("read -heph-gomod: %w", err)
	}
	f, err := modfile.Parse(opts.gomod, data, nil) // ParseLax drops `replace`
	if err != nil {
		return nil // gomodguard_v2's error to report
	}
	for _, r := range f.Replace {
		if r.New.Path == "" || r.New.Version != "" {
			continue
		}
		dir := r.New.Path
		if !filepath.IsAbs(dir) {
			dir = filepath.Join(filepath.Dir(opts.gomod), dir)
		}
		if err := namedFileInside(lc, "linters.settings.gomodguard_v2", filepath.Join(dir, "go.mod"), opts.root); err != nil {
			return err
		}
	}
	return nil
}

// namedFileInside refuses a file a config names that is outside the workspace,
// by its path or once its symlinks are resolved. heph stages only files inside
// it, so one outside is the host's and is in no hash.
func namedFileInside(lc *lintConfig, key, path, root string) error {
	if root == "" {
		return nil
	}
	abs, err := filepath.Abs(path)
	if err != nil {
		return fmt.Errorf("make %s absolute: %w", path, err)
	}
	if _, ok := within(abs, root); !ok {
		return lc.refusal(key, fmt.Sprintf("names %s, which is outside the workspace: heph stages only "+
			"files inside it. Move the file into the module", path))
	}
	resolved, err := filepath.EvalSymlinks(abs)
	if err != nil {
		return nil // a missing file is the linter's to report
	}
	realRoot, err := filepath.EvalSymlinks(root)
	if err != nil {
		return fmt.Errorf("resolve -heph-root: %w", err)
	}
	if _, ok := within(resolved, realRoot); !ok {
		return lc.refusal(key, fmt.Sprintf("names %s, a symlink to %s outside the workspace: heph stages "+
			"only files inside it. Move the file into the module", path, resolved))
	}
	return nil
}
