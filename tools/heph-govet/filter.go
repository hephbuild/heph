package main

import (
	"fmt"
	"go/ast"
	"go/parser"
	"go/token"
	"os"
	"path/filepath"
	"regexp"
	"slices"
	"strings"
	"sync"

	"golang.org/x/tools/go/analysis"
)

// suppressor decides whether a diagnostic should be dropped before it reaches
// the report, replicating the golangci-lint features that live in its runner
// (not in the analyzers): `//nolint` directives and the full
// `linters.exclusions` block — `generated`, `presets`, `rules`, `paths`, and
// `paths-except`.
//
// It is applied by wrapping each selected analyzer's Pass.Report (see
// wrapAnalyzers): the analysis itself is unchanged, only emission is filtered.
type suppressor struct {
	// excludes is the union of `exclusions.rules` and the expanded `presets`.
	excludes []excludeRule
	// paths / pathsExcept are whole-file filters: a file matching `paths` is
	// dropped entirely; when `pathsExcept` is non-empty, a file matching NONE of
	// them is dropped.
	paths       []*regexp.Regexp
	pathsExcept []*regexp.Regexp
	// base is the directory path regexes are relative to (see relPath).
	base string
	// matchesPaths is whether any path condition exists (`paths`,
	// `paths-except`, a rule's `path`/`path-except`): without one, a finding's
	// relative path is never computed.
	matchesPaths bool
	// generated is "lax" (default), "strict", or "disable".
	generated string
	// mu guards the lazily-filled caches below. unitchecker runs the selected
	// analyzers concurrently, and every one of them reports through this single
	// shared suppressor (see withFilter), so the maps are read and written from
	// several goroutines at once.
	//
	// Unsynchronized, this is not a subtle corruption: Go aborts the process
	// with "fatal error: concurrent map writes", which is unrecoverable and
	// takes the whole lint target down with it. It stayed hidden while the
	// default analyzer set was small — widening it to `go vet`'s full suite
	// made two analyzers report at the same instant often enough to hit it.
	mu sync.Mutex
	// nolint is the lazily-parsed per-file directive index (see nolintRanges).
	nolint map[string][]nolintRange
	// genCache memoizes the per-file generated-detection result.
	genCache map[string]bool
	// lines memoizes the files a `source` rule had to read, split into lines.
	lines map[string][]string
}

type excludeRule struct {
	linters    map[string]bool // empty → applies to every linter
	path       *regexp.Regexp  // nil → any path
	pathExcept *regexp.Regexp  // non-nil → rule skipped when the path matches
	text       *regexp.Regexp  // nil → any message
	source     *regexp.Regexp  // nil → any source line
}

func newSuppressor(cfg golangciConfig) (*suppressor, error) {
	ex := cfg.Linters.Exclusions
	s := &suppressor{
		nolint:    map[string][]nolintRange{},
		genCache:  map[string]bool{},
		lines:     map[string][]string{},
		base:      cfg.baseDir,
		generated: normalizeGenerated(ex.Generated),
	}

	// Explicit rules first, then the expansion of any enabled presets.
	for i, r := range ex.Rules {
		if err := validateRule(r); err != nil {
			return nil, fmt.Errorf("linters.exclusions.rules[%d]: %w", i, err)
		}
		er, err := compileExcludeRule(r.Linters, r.Path, r.PathExcept, r.Text, r.Source)
		if err != nil {
			return nil, fmt.Errorf("linters.exclusions.rules[%d]: %w", i, err)
		}
		s.excludes = append(s.excludes, er)
	}
	presetRules, err := expandPresets(ex.Presets)
	if err != nil {
		return nil, err
	}
	s.excludes = append(s.excludes, presetRules...)

	for i, p := range ex.Paths {
		re, err := regexp.Compile(p)
		if err != nil {
			return nil, fmt.Errorf("linters.exclusions.paths[%d]: %w", i, err)
		}
		s.paths = append(s.paths, re)
	}
	for i, p := range ex.PathsExcept {
		re, err := regexp.Compile(p)
		if err != nil {
			return nil, fmt.Errorf("linters.exclusions.paths-except[%d]: %w", i, err)
		}
		s.pathsExcept = append(s.pathsExcept, re)
	}
	s.matchesPaths = len(s.paths) > 0 || len(s.pathsExcept) > 0
	for _, er := range s.excludes {
		s.matchesPaths = s.matchesPaths || er.path != nil || er.pathExcept != nil
	}
	return s, nil
}

// normalizeGenerated maps the config value to a mode, defaulting empty to "lax"
// (golangci-lint's default: generated files are excluded unless opted out).
func normalizeGenerated(v string) string {
	switch v {
	case "strict", "disable":
		return v
	default:
		return "lax"
	}
}

// minRuleConditions is golangci's excludeRuleMinConditionsCount.
const minRuleConditions = 2

// validateRule is golangci's `BaseRule.Validate` for an `exclusions.rules`
// entry (presets are golangci's own and not validated): `path` and
// `path-except` are exclusive, and a rule needs at least two conditions, the
// path filter counting as one. A rule with only `linters: [govet]` would
// otherwise drop every govet finding in the module — golangci refuses it, so
// a config written against heph-govet must not come to rely on it.
func validateRule(r excludeRuleYAML) error {
	if r.Path != "" && r.PathExcept != "" {
		return fmt.Errorf("path and path-except should not be set at the same time")
	}
	n := 0
	for _, set := range []bool{len(r.Linters) > 0, r.Path != "" || r.PathExcept != "", r.Text != "", r.Source != ""} {
		if set {
			n++
		}
	}
	if n < minRuleConditions {
		return fmt.Errorf("at least %d of (text, source, path[-except], linters) should be set", minRuleConditions)
	}
	return nil
}

// compileExcludeRule builds an excludeRule from its raw config strings.
func compileExcludeRule(linters []string, path, pathExcept, text, source string) (excludeRule, error) {
	var er excludeRule
	if len(linters) > 0 {
		er.linters = map[string]bool{}
		for _, l := range linters {
			er.linters[l] = true
		}
	}
	if path != "" {
		re, err := regexp.Compile(path)
		if err != nil {
			return er, fmt.Errorf("path: %w", err)
		}
		er.path = re
	}
	if pathExcept != "" {
		re, err := regexp.Compile(pathExcept)
		if err != nil {
			return er, fmt.Errorf("path-except: %w", err)
		}
		er.pathExcept = re
	}
	if text != "" {
		re, err := regexp.Compile(text)
		if err != nil {
			return er, fmt.Errorf("text: %w", err)
		}
		er.text = re
	}
	if source != "" {
		re, err := regexp.Compile(source)
		if err != nil {
			return er, fmt.Errorf("source: %w", err)
		}
		er.source = re
	}
	return er, nil
}

// expandPresets turns the enabled preset names into exclude rules. An unknown
// preset name is an error (fail loudly, per heph's "fail or fix" rule).
func expandPresets(presets []string) ([]excludeRule, error) {
	if len(presets) == 0 {
		return nil, nil
	}
	enabled := map[string]bool{}
	for _, p := range presets {
		if !knownPresets[p] {
			return nil, fmt.Errorf("linters.exclusions.presets: unknown preset %q "+
				"(known: comments, common-false-positives, legacy, std-error-handling)", p)
		}
		enabled[p] = true
	}
	var out []excludeRule
	for _, pp := range presetPatterns {
		if !enabled[pp.preset] {
			continue
		}
		er, err := compileExcludeRule(pp.linters, "", "", pp.text, "")
		if err != nil {
			return nil, fmt.Errorf("preset %s (%s): %w", pp.preset, pp.id, err)
		}
		out = append(out, er)
	}
	return out, nil
}

// suppressed reports whether a finding by golangci `linter` at file:line with
// `msg` should be dropped.
func (s *suppressor) suppressed(linter, file string, line int, msg string) bool {
	// Whole-file filters first — cheapest, and they short-circuit everything.
	if s.generated != "disable" && s.isGenerated(file) {
		return true
	}
	var rel string
	if s.matchesPaths {
		rel = relPath(s.base, file)
	}
	for _, re := range s.paths {
		if re.MatchString(rel) {
			return true
		}
	}
	if len(s.pathsExcept) > 0 {
		matched := false
		for _, re := range s.pathsExcept {
			if re.MatchString(rel) {
				matched = true
				break
			}
		}
		if !matched {
			return true
		}
	}

	for _, er := range s.excludes {
		if len(er.linters) > 0 && !er.linters[linter] {
			continue
		}
		if er.path != nil && !er.path.MatchString(rel) {
			continue
		}
		if er.pathExcept != nil && er.pathExcept.MatchString(rel) {
			continue
		}
		if er.text != nil && !er.text.MatchString(msg) {
			continue
		}
		// The only condition that reads the file, so last, as golangci does.
		if er.source != nil {
			src, ok := s.sourceLine(file, line)
			if !ok || !er.source.MatchString(src) {
				continue
			}
		}
		return true
	}
	return s.nolintCovers(linter, file, line)
}

// relPath is the form every exclusion path regex matches `file` in: relative to
// base, the config file's directory, as golangci's default
// `run.relative-path-mode: cfg` makes it. So `path: ^internal/` anchors at the
// module root, not at wherever heph staged the sources. With no base, or a path
// that cannot be made relative, the path is matched as reported.
//
// A file that lands outside base (`../…`) may only be reached through a
// symlink on one side (macOS's /var → /private/var): it is retried with both
// base and the file's directory resolved, the file itself need not exist. Only
// a result that then lands inside base replaces the first one.
func relPath(base, file string) string {
	if base == "" {
		return file
	}
	abs, err := filepath.Abs(file)
	if err != nil {
		return file
	}
	rel, err := filepath.Rel(base, abs)
	if err != nil {
		return file
	}
	if escapesBase(rel) {
		if resolved, ok := relResolved(base, abs); ok {
			rel = resolved
		}
	}
	return filepath.ToSlash(rel)
}

// escapesBase reports whether a filepath.Rel result climbs out of its base.
func escapesBase(rel string) bool {
	return rel == ".." || strings.HasPrefix(rel, ".."+string(filepath.Separator))
}

// relResolved is filepath.Rel(base, abs) with symlinks resolved in base and in
// abs's directory; ok is false when either cannot be resolved or the result
// still climbs out of base.
func relResolved(base, abs string) (string, bool) {
	realBase, err := filepath.EvalSymlinks(base)
	if err != nil {
		return "", false
	}
	realDir, err := filepath.EvalSymlinks(filepath.Dir(abs))
	if err != nil {
		return "", false
	}
	rel, err := filepath.Rel(realBase, filepath.Join(realDir, filepath.Base(abs)))
	if err != nil || escapesBase(rel) {
		return "", false
	}
	return rel, true
}

// sourceLine is line `line` (1-based) of `file`, as golangci's
// fsutils.LineCache.GetLine has it: line 0 means line 1, the file is split on
// "\n" (so a trailing newline makes one more, empty, line), and `\r` is trimmed
// from both ends. ok is false when the file cannot be read or has no such line;
// golangci's source rule then does not match, so neither does heph-govet's,
// even for a pattern that matches "". A file is read once, on the first
// `source` rule that gets to it.
func (s *suppressor) sourceLine(file string, line int) (string, bool) {
	s.mu.Lock()
	lines, ok := s.lines[file]
	if !ok {
		if data, err := os.ReadFile(file); err == nil {
			lines = strings.Split(string(data), "\n")
		}
		s.lines[file] = lines
	}
	s.mu.Unlock()
	if line == 0 {
		line = 1
	}
	if line < 1 || line > len(lines) {
		return "", false
	}
	return strings.Trim(lines[line-1], "\r"), true
}

func (s *suppressor) nolintCovers(linter, file string, line int) bool {
	s.mu.Lock()
	ranges, ok := s.nolint[file]
	if !ok {
		// Held across the parse on purpose: the miss happens once per file, and
		// serializing it means concurrent reporters on the same file wait for
		// one parse rather than each running their own.
		ranges = nolintRanges(file)
		s.nolint[file] = ranges
	}
	s.mu.Unlock()
	for _, r := range ranges {
		if r.covers(linter, line) {
			return true
		}
	}
	return false
}

// laxGeneratedMarkers are the case-insensitive substrings golangci-lint's "lax"
// mode looks for in a file's header comments (GeneratedFileMatcher).
var laxGeneratedMarkers = []string{
	"code generated",
	"do not edit",
	"autogenerated file",
	"* generated by: swagger codegen ",
}

// isGenerated reports whether `file` is a generated file under the configured
// mode, memoized per file (see detectGenerated).
func (s *suppressor) isGenerated(file string) bool {
	s.mu.Lock()
	defer s.mu.Unlock()
	if g, ok := s.genCache[file]; ok {
		return g
	}
	g := detectGenerated(file, s.generated)
	s.genCache[file] = g
	return g
}

// detectGenerated reports whether `file` is generated, as golangci-lint's
// GeneratedFileMatcher decides it: the file is parsed up to its package clause,
// comments included. That covers the header and the comments between the
// package clause and the next token, so a generator that writes `package foo`
// first and its marker just below still counts; a marker further down does not.
//
//   - "strict" is the Go convention (https://go.dev/s/generatedcode), as
//     ast.IsGenerated has it: `// Code generated … DO NOT EDIT.` above `package`;
//   - "lax" is any of laxGeneratedMarkers in those comments' text.
//
// golangci's lax markers are deliberately few. A wider set ("generated by",
// "automatically generated") reads a hand-written header such as "tokens
// generated by the auth server" as a marker, and drops every finding in the
// file.
//
// A file that does not parse (an assembly file) is not generated.
func detectGenerated(file, mode string) bool {
	f, err := parser.ParseFile(token.NewFileSet(), file, nil, parser.PackageClauseOnly|parser.ParseComments)
	if err != nil {
		return false
	}
	if mode == "strict" {
		return ast.IsGenerated(f)
	}
	for _, c := range f.Comments {
		text := strings.ToLower(c.Text())
		for _, m := range laxGeneratedMarkers {
			if strings.Contains(text, m) {
				return true
			}
		}
	}
	return false
}

// nolintRange is the lines one `//nolint` directive covers, and for which
// linters.
type nolintRange struct {
	from, to int
	// col is the column of the directive's comment group: a node starting on
	// the line below at this column extends the range (see nolintRanges).
	col int
	// linters are the lowercased names listed; nil means every linter.
	linters map[string]bool
}

func (r nolintRange) covers(linter string, line int) bool {
	return line >= r.from && line <= r.to && (r.linters == nil || r.linters[linter])
}

// nolintPrefixRe is golangci's test for a directive, applied to a comment's
// text after its leading slashes and spaces: `nolint` followed by a space, a
// colon or nothing. So `//nolintlint` and `//nolinter:x` are not directives,
// and neither is `nolint` anywhere but at the start of a comment.
var nolintPrefixRe = regexp.MustCompile(`^nolint( |:|$)`)

// parseNolint reads one comment as golangci's nolint filter does
// (extractInlineRangeFromComment). ok is false when it is not a directive.
// linters is nil for every linter: a bare `//nolint`, anything not followed by
// a colon (`//nolint // reason`), and any list naming `all`. A list ends at a
// second `//`, so `//nolint:govet // reason` names govet. Names are lowercased;
// one heph-govet does not run is kept as written and simply never matches.
func parseNolint(comment string) (linters map[string]bool, ok bool) {
	text := strings.TrimLeft(comment, "/ ")
	if !nolintPrefixRe.MatchString(text) {
		return nil, false
	}
	if strings.HasPrefix(text, "nolint:all") || !strings.HasPrefix(text, "nolint:") {
		return nil, true
	}
	text, _, _ = strings.Cut(text, "//")
	linters = map[string]bool{}
	for _, item := range strings.Split(strings.TrimPrefix(text, "nolint:"), ",") {
		name := strings.ToLower(strings.TrimSpace(item))
		if name == "all" {
			return nil, true
		}
		linters[name] = true
	}
	return linters, true
}

// nolintRanges is every range the `//nolint` directives in `file` cover, as
// golangci's nolint filter computes them: a directive covers the lines of its
// comment group, and when an AST node starts on the line just below the group,
// at the group's column, the whole node as well. So a directive
//
//   - trailing a statement covers that line;
//   - above a statement, a declaration or a `func` covers all of it, body
//     included;
//   - above the `package` clause covers the file.
//
// A file that does not parse, cannot be read, or is not Go (an assembly file)
// has none: golangci reads directives from the AST only, and drops a partial
// one, so a syntax error anywhere in the file voids every directive in it.
func nolintRanges(file string) []nolintRange {
	fset := token.NewFileSet()
	f, err := parser.ParseFile(fset, file, nil, parser.ParseComments)
	if err != nil {
		return nil
	}
	var direct []nolintRange
	for _, g := range f.Comments {
		for _, c := range g.List {
			linters, ok := parseNolint(c.Text)
			if !ok {
				continue
			}
			start := fset.Position(g.Pos())
			direct = append(direct, nolintRange{
				from:    start.Line,
				to:      fset.Position(g.End()).Line,
				col:     start.Column,
				linters: linters,
			})
		}
	}
	if len(direct) == 0 {
		return nil
	}
	out := slices.Clone(direct)
	ast.Inspect(f, func(n ast.Node) bool {
		if n == nil {
			return false
		}
		start := fset.Position(n.Pos())
		for _, r := range direct {
			if r.to == start.Line-1 && r.col == start.Column {
				r.to = max(r.to, fset.Position(n.End()).Line)
				out = append(out, r)
				break
			}
		}
		return true
	})
	return out
}

// wrapAnalyzers returns the selected analyzers with their emission filtered by
// the suppressor. `linterOf` maps an analyzer to its golangci linter name (for
// `//nolint:<linter>` matching).
//
// Only analyzers that are NOT in the Requires-closure of the selection are
// wrapped: wrapping one that another analyzer requires would make both the
// original (pulled in as a dependency) and the wrapped copy run, double-emitting.
// Such analyzers (rare for leaf linters) emit unfiltered.
func wrapAnalyzers(sel []*analysis.Analyzer, linterOf map[*analysis.Analyzer]string, s *suppressor) []*analysis.Analyzer {
	required := requiresClosure(sel)
	out := make([]*analysis.Analyzer, 0, len(sel))
	for _, a := range sel {
		if required[a] {
			out = append(out, a)
			continue
		}
		out = append(out, withFilter(a, linterOf[a], s))
	}
	return out
}

func requiresClosure(sel []*analysis.Analyzer) map[*analysis.Analyzer]bool {
	seen := map[*analysis.Analyzer]bool{}
	var visit func(a *analysis.Analyzer)
	visit = func(a *analysis.Analyzer) {
		for _, r := range a.Requires {
			if !seen[r] {
				seen[r] = true
				visit(r)
			}
		}
	}
	for _, a := range sel {
		visit(a)
	}
	return seen
}

func withFilter(a *analysis.Analyzer, linter string, s *suppressor) *analysis.Analyzer {
	w := *a
	orig := a.Run
	w.Run = func(pass *analysis.Pass) (any, error) {
		shim := *pass
		shim.Report = func(d analysis.Diagnostic) {
			pos := filePosition(pass.Fset, d.Pos)
			if s.suppressed(linter, pos.Filename, pos.Line, matchText(linter, a.Name, d.Message)) {
				return
			}
			pass.Report(d)
		}
		return orig(&shim)
	}
	return &w
}

// filePosition is the position every filter judges a finding at, as
// golangci's goanalysis computes it (GetFilePositionFor): adjusted by `//line`
// directives, unless they point outside Go — a parser generated from
// `parser.y` — in which case it is the real .go file's. Without this, a
// goyacc file's findings were judged at `parser.y`: neither its generated
// header nor its `//nolint` directives were ever read, since no `.y` file
// parses as Go.
//
// golangci then drops every finding whose file, so computed, is not a .go
// file (its InvalidIssue processor) — an asmdecl finding in a `.s` file, for
// one. heph-govet does not, and still reports it.
func filePosition(fset *token.FileSet, p token.Pos) token.Position {
	pos := fset.PositionFor(p, true)
	if filepath.Ext(pos.Filename) != ".go" {
		return fset.PositionFor(p, false)
	}
	return pos
}

// matchText renders the message form that `exclusions.rules[].text` (and preset
// patterns) are matched against, mirroring golangci-lint's goanalysis runner: a
// diagnostic from an analyzer not named like its linter is prefixed with the
// analyzer's name. That is every honnef check (`SA1019: <message>`) and every
// govet pass (`shadow: declaration of "err" shadows …`), so a golangci rule like
// `text: 'shadow: declaration of "(err|ctx)"'` works verbatim here.
func matchText(linter, analyzerName, message string) string {
	if analyzerName == linter {
		return message
	}
	return analyzerName + ": " + message
}
