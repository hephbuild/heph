package main

import (
	"fmt"
	"slices"
	"sort"
	"strconv"
	"strings"
	"unicode"

	"golang.org/x/tools/go/analysis"
	"honnef.co/go/tools/config"
)

// resolveGovet builds the `govet` family analyzer set from settings, with
// golangci's rules (`isAnalyzerEnabled` and `GovetSettings.Validate`):
//
//   - `enable-all` is every analyzer but those in `disable`;
//   - otherwise `enable` wins over `disable`, which wins over `disable-all`, and
//     an analyzer named in neither keeps its default;
//   - `enable-all` with `disable-all` or with `enable`, and `disable-all` with
//     `disable`, are config errors.
//
// A name this binary has no analyzer for is an error too. golangci ignores
// it, but heph-govet fails loudly rather than run a set the config did not ask
// for — and silently skipping a typo is exactly that.
func resolveGovet(s govetSettings) ([]*analysis.Analyzer, error) {
	const at = "linters.settings.govet"
	switch {
	case s.EnableAll && s.DisableAll:
		return nil, fmt.Errorf("%s.enable-all and %s.disable-all can't be combined", at, at)
	case s.EnableAll && len(s.Enable) != 0:
		return nil, fmt.Errorf("%s.enable-all and %s.enable can't be combined", at, at)
	case s.DisableAll && len(s.Disable) != 0:
		return nil, fmt.Errorf("%s.disable-all and %s.disable can't be combined", at, at)
	}
	all := govetAll()
	known := make([]string, 0, len(all))
	for _, e := range all {
		known = append(known, e.a.Name)
	}
	for _, field := range []struct {
		key   string
		names []string
	}{{"enable", s.Enable}, {"disable", s.Disable}} {
		var unknown []string
		for _, n := range field.names {
			if !slices.Contains(known, n) {
				unknown = append(unknown, n)
			}
		}
		if len(unknown) > 0 {
			sort.Strings(unknown)
			slices.Sort(known)
			return nil, fmt.Errorf("%s.%s: unknown analyzers %s (golangci-lint ignores an unknown "+
				"name, heph-govet refuses it); the analyzers are: %s",
				at, field.key, strings.Join(unknown, ", "), strings.Join(known, ", "))
		}
	}

	out := make([]*analysis.Analyzer, 0, len(all))
	for _, e := range all {
		name := e.a.Name
		var on bool
		switch {
		case s.EnableAll:
			on = !slices.Contains(s.Disable, name)
		case slices.Contains(s.Enable, name):
			on = true
		case slices.Contains(s.Disable, name):
			on = false
		case s.DisableAll:
			on = false
		default:
			on = e.defaultOn
		}
		if on {
			out = append(out, e.a)
		}
	}
	return out, nil
}

// golangciDefaultChecks is golangci-lint's default value for
// `linters.settings.staticcheck.checks`. honnef's own default is ["all"], but
// golangci overrides it to silence the noisy ST100x style/comment checks —
// notably ST1000 ("at least one file in a package should have a package
// comment"). We apply the same default when a family's `checks` is unset so
// heph-govet's out-of-the-box findings match `golangci-lint`'s, rather than
// honnef's stricter standalone default.
var golangciDefaultChecks = []string{
	"all", "-ST1000", "-ST1003", "-ST1016", "-ST1020", "-ST1021", "-ST1022",
}

// filterChecks narrows a honnef family's analyzers by golangci `checks`
// patterns. Unset (nil) → golangci's default set ([`golangciDefaultChecks`]),
// NOT honnef's stricter "all"; an explicit `checks: []` selects nothing, as
// golangci's createConfig keeps an empty list as written. Otherwise the
// patterns are applied in order over the
// family's check names (the analyzer Name, e.g. "SA1000"), with honnef's own
// semantics (golangci copies them from staticcheck's lintcmd):
//
//   - "all" / "*" enable everything, "-all" disables it;
//   - a trailing "*" is a glob. Without a digit it names a whole category, so
//     "S*" is S1000… but NOT SA1000 or ST1000; with one it is a prefix, so
//     "SA1*" is SA1000…SA1032;
//   - anything else is a literal check name;
//   - a "-" prefix disables what the rest of the pattern selects.
//
// "none" (clear everything) is a heph-govet extension golangci does not have.
func filterChecks(in []*analysis.Analyzer, checks []string) []*analysis.Analyzer {
	if checks == nil {
		checks = golangciDefaultChecks
	}
	enabled := make(map[string]bool, len(in))
	for _, check := range checks {
		on := true
		if len(check) > 1 && check[0] == '-' {
			on = false
			check = check[1:]
		}
		switch {
		case check == "all" || check == "*":
			for _, a := range in {
				enabled[a.Name] = on
			}
		case check == "none":
			clear(enabled)
		case strings.HasSuffix(check, "*"):
			prefix := strings.TrimSuffix(check, "*")
			isCategory := strings.IndexFunc(prefix, unicode.IsNumber) == -1
			for _, a := range in {
				if isCategory {
					if checkCategory(a.Name) == prefix {
						enabled[a.Name] = on
					}
				} else if strings.HasPrefix(a.Name, prefix) {
					enabled[a.Name] = on
				}
			}
		default:
			enabled[check] = on
		}
	}
	out := make([]*analysis.Analyzer, 0, len(in))
	for _, a := range in {
		if enabled[a.Name] {
			out = append(out, a)
		}
	}
	return out
}

// checkCategory is a check name's letters before its first digit: "SA" for
// SA1000, "S" for S1000, "QF" for QF1001.
func checkCategory(name string) string {
	if i := strings.IndexFunc(name, unicode.IsNumber); i >= 0 {
		return name[:i]
	}
	return name
}

// applyGovetFlags sets per-analyzer flag values from `settings.govet.settings`
// on the selected analyzers. Because heph-govet's argv carries no analyzer
// flags, these values survive unitchecker's own flag parse (which only
// overrides flags present on the command line). Unknown analyzer/flag names are
// an error so a typo fails loudly rather than being silently dropped.
func applyGovetFlags(selected []*analysis.Analyzer, s govetSettings) error {
	if len(s.Settings) == 0 {
		return nil
	}
	byName := make(map[string]*analysis.Analyzer, len(selected))
	for _, a := range selected {
		byName[a.Name] = a
	}
	// Deterministic iteration for stable error messages.
	names := make([]string, 0, len(s.Settings))
	for n := range s.Settings {
		names = append(names, n)
	}
	sort.Strings(names)
	for _, name := range names {
		a, ok := byName[name]
		if !ok {
			return fmt.Errorf("settings.govet.settings: analyzer %q is not enabled", name)
		}
		flags := s.Settings[name]
		fnames := make([]string, 0, len(flags))
		for f := range flags {
			fnames = append(fnames, f)
		}
		sort.Strings(fnames)
		for _, f := range fnames {
			if a.Flags.Lookup(f) == nil {
				return fmt.Errorf("settings.govet.settings.%s: unknown flag %q", name, f)
			}
			if err := a.Flags.Set(f, coerceFlag(flags[f])); err != nil {
				return fmt.Errorf("settings.govet.settings.%s.%s: %w", name, f, err)
			}
		}
	}
	return nil
}

// coerceFlag renders a YAML value into the string form a go/analysis flag
// expects: lists join on comma (e.g. printf.funcs), bools to "true"/"false",
// scalars via fmt.
func coerceFlag(v any) string {
	switch t := v.(type) {
	case []any:
		parts := make([]string, 0, len(t))
		for _, e := range t {
			parts = append(parts, coerceFlag(e))
		}
		return strings.Join(parts, ",")
	case bool:
		return strconv.FormatBool(t)
	case string:
		return t
	default:
		return fmt.Sprint(t)
	}
}

// applyHonnefConfig replaces honnef's `config.Analyzer.Run` — always, as
// golangci's staticcheck linter does — with one returning the config built
// from `linters.settings.staticcheck` (see honnefConfig).
//
// honnef's own Run walks up from the package's directory reading every
// `staticcheck.conf` it finds. Those files lie outside the sandbox's declared
// inputs and are not hashed, so left in place it would make ST1003's
// initialisms (and every other config-driven check) depend on whatever
// happens to sit in a parent directory of the staged sources. golangci never
// reads them either: its config is the only source.
//
// `checks` is in the config for fidelity, but no check reads it — honnef
// checks do not self-disable on Config.Checks (only honnef's own runner does);
// check selection is filterChecks narrowing the analyzer set.
func applyHonnefConfig(s linterSettings) {
	cfg := honnefConfig(s.Staticcheck)
	config.Analyzer.Run = func(*analysis.Pass) (any, error) {
		c := cfg
		return &c, nil
	}
}

// honnefConfig is golangci's `createConfig`: each field the settings leave
// unset (nil) takes honnef's DefaultConfig value, `checks` golangci's own
// default, and every list has consecutive duplicates collapsed as honnef's
// config loader does.
func honnefConfig(hs honnefSettings) config.Config {
	orDefault := func(v, def []string) []string {
		if v == nil {
			return def
		}
		return v
	}
	return config.Config{
		Checks:                  dedupAdjacent(orDefault(hs.Checks, golangciDefaultChecks)),
		Initialisms:             dedupAdjacent(orDefault(hs.Initialisms, config.DefaultConfig.Initialisms)),
		DotImportWhitelist:      dedupAdjacent(orDefault(hs.DotImportWhitelist, config.DefaultConfig.DotImportWhitelist)),
		HTTPStatusCodeWhitelist: dedupAdjacent(orDefault(hs.HTTPStatusCodeWhitelist, config.DefaultConfig.HTTPStatusCodeWhitelist)),
	}
}

// dedupAdjacent is golangci's (and honnef's) normalizeList: a copy of list
// with runs of equal elements collapsed to one.
func dedupAdjacent(list []string) []string {
	return slices.Compact(slices.Clone(list))
}
