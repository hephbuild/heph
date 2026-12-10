package main

import (
	"fmt"
	"go/ast"
	"go/parser"
	"go/token"
	"os"
	"path/filepath"
	"regexp"
	"strings"
	"sync"
	"testing"

	"golang.org/x/tools/go/analysis"
)

// nolintIn writes src as a Go file and returns whether a finding by linter on
// line is covered by one of its `//nolint` directives.
func nolintIn(t *testing.T, src string) func(linter string, line int) bool {
	t.Helper()
	file := filepath.Join(t.TempDir(), "a.go")
	if err := os.WriteFile(file, []byte(src), 0o644); err != nil {
		t.Fatal(err)
	}
	s, err := newSuppressor(golangciConfig{})
	if err != nil {
		t.Fatal(err)
	}
	return func(linter string, line int) bool { return s.nolintCovers(linter, file, line) }
}

func TestNolintLineScopes(t *testing.T) {
	covered := nolintIn(t, `package p

func F(b bool) {
	_ = b == true //nolint:staticcheck
	_ = b == false
	//nolint:govet
	_ = 1
	_ = 2 //nolint
}
`)
	// Trailing directive covers its own line (4), scoped to staticcheck.
	if !covered("staticcheck", 4) || covered("govet", 4) {
		t.Error("line 4 is nolint:staticcheck only")
	}
	if covered("staticcheck", 5) {
		t.Error("line 5 has no directive")
	}
	// Own-line directive (6) covers itself and the statement below it (7).
	if !covered("govet", 6) || !covered("govet", 7) || covered("staticcheck", 7) {
		t.Error("lines 6-7 are nolint:govet only")
	}
	// Bare //nolint covers every linter.
	if !covered("govet", 8) || !covered("anything", 8) {
		t.Error("line 8's bare nolint covers every linter")
	}
}

// golangci ties a directive on its own line to the AST node starting on the
// next line at the same column, and covers the whole node: above a `func`, the
// body; above `package`, the file. A line-based scan covered only the next
// line, so findings inside a nolint'd function still failed the gate.
func TestNolintCoversTheNodeBelow(t *testing.T) {
	covered := nolintIn(t, `package p

//nolint:govet // generated-ish helper
func F() {
	a := 1
	_ = a
}

func G() {
	//nolint:staticcheck
	if true {
		_ = 1
	}
	_ = 2
}

	//nolint:govet
func H() {
	_ = 3
}
`)
	for line := 3; line <= 7; line++ {
		if !covered("govet", line) {
			t.Errorf("line %d is inside the nolint'd func F", line)
		}
	}
	if covered("staticcheck", 5) {
		t.Error("F's directive is scoped to govet")
	}
	if !covered("staticcheck", 12) || !covered("staticcheck", 13) {
		t.Error("the directive above `if` covers its body")
	}
	if covered("staticcheck", 14) {
		t.Error("the directive above `if` ends with it")
	}
	// A directive at another column than the node below covers only itself.
	if covered("govet", 19) {
		t.Error("an indented directive above a column-1 func does not cover its body")
	}

	file := nolintIn(t, "//nolint:govet\npackage p\n\nfunc F() {\n\t_ = 1\n}\n")
	if !file("govet", 5) || file("staticcheck", 5) {
		t.Error("a directive above `package` covers the file, for its linters")
	}

	// A directive ending a doc-comment group covers the func below the group.
	doc := nolintIn(t, "package p\n\n// Doc.\n//nolint:govet\nfunc F() {\n\t_ = 1\n}\n")
	if !doc("govet", 6) || doc("staticcheck", 6) {
		t.Error("a directive in a func's doc comment covers its body, for its linters")
	}

	// A directive on the last line, with no trailing newline, covers that line.
	last := nolintIn(t, "package p\n\nvar X = 1 //nolint:govet")
	if !last("govet", 3) {
		t.Error("a directive on the file's last line, without a newline, covers it")
	}
}

// golangci drops the AST of a file that does not parse, and with it every
// directive: a syntax error anywhere voids the file's `//nolint`s. A non-Go
// file has none either.
func TestNolintRangesNoneWithoutAnAST(t *testing.T) {
	dir := t.TempDir()
	broken := filepath.Join(dir, "a.go")
	if err := os.WriteFile(broken, []byte("package p\n\nvar X = 1 //nolint:govet\n\nfunc F( {\n"), 0o644); err != nil {
		t.Fatal(err)
	}
	if got := nolintRanges(broken); got != nil {
		t.Errorf("a file with a syntax error has no ranges, got %v", got)
	}
	asm := filepath.Join(dir, "a_amd64.s")
	if err := os.WriteFile(asm, []byte("//nolint:govet\nTEXT ·F(SB),$0\n\tRET\n"), 0o644); err != nil {
		t.Fatal(err)
	}
	if got := nolintRanges(asm); got != nil {
		t.Errorf("an assembly file has no ranges, got %v", got)
	}
}

// Only a comment that starts with `nolint` followed by a space, a colon or
// nothing is a directive. Everything else here must suppress nothing — in
// particular not be read as a bare `//nolint` that suppresses every linter.
func TestNolintIsADirectiveOnlyAtTheStartOfAComment(t *testing.T) {
	covered := nolintIn(t, `package p

func F(b bool) {
	_ = b == true //nolintlint
	_ = b == false //nolinter:staticcheck
	_ = "//nolint"
	_ = b // see //nolint for details
	_ = b /* nolint */
	_ = b == b //nolint:staticcheck
}
`)
	for line := 4; line <= 8; line++ {
		if covered("staticcheck", line) {
			t.Errorf("line %d holds no directive", line)
		}
	}
	if !covered("staticcheck", 9) {
		t.Error("line 9's //nolint:staticcheck is a directive")
	}
}

// The forms golangci reads: `// nolint` with a space, a reason after a second
// `//`, names in any case.
func TestNolintForms(t *testing.T) {
	covered := nolintIn(t, `package p

func F() {
	_ = 1 // nolint:govet
	_ = 2 //nolint:govet,staticcheck // the reason
	_ = 3 //nolint:GoVet
	_ = 4 //nolint // the reason
	_ = 5 //nolint:govet reason without slashes
}
`)
	if !covered("govet", 4) || covered("staticcheck", 4) {
		t.Error("`// nolint:govet` names govet")
	}
	if !covered("govet", 5) || !covered("staticcheck", 5) || covered("other", 5) {
		t.Error("the list ends at the second //")
	}
	if !covered("govet", 6) {
		t.Error("names are case-insensitive")
	}
	if !covered("other", 7) {
		t.Error("`//nolint // reason` covers every linter")
	}
	if covered("govet", 8) {
		t.Error("a reason without `//` becomes part of the name, as in golangci")
	}
}

// `//nolint:all`, and any list naming `all`, is golangci's wildcard — it
// suppresses every linter on the line, exactly like a bare `//nolint`.
func TestNolintAllIsWildcard(t *testing.T) {
	covered := nolintIn(t, "package p\n\nvar _ = 0 //nolint:all\nvar _ = 1 //nolint:govet,all\n")
	for _, line := range []int{3, 4} {
		if !covered("govet", line) || !covered("staticcheck", line) {
			t.Errorf("line %d's directive covers every linter", line)
		}
	}
}

// v2 has no `gosimple` linter; `//nolint:gosimple` is an unknown name that
// suppresses nothing, as in golangci, since the S checks report as staticcheck.
func TestSuppressedNolintScoping(t *testing.T) {
	file := filepath.Join(t.TempDir(), "a.go")
	if err := os.WriteFile(file, []byte("package p\n\nvar _ = 0 //nolint:govet\nvar _ = 1 //nolint:gosimple\n"), 0o644); err != nil {
		t.Fatal(err)
	}
	s, err := newSuppressor(golangciConfig{})
	if err != nil {
		t.Fatal(err)
	}
	if !s.suppressed("govet", file, 3, "msg") {
		t.Error("govet on line 3 should be suppressed")
	}
	if s.suppressed("staticcheck", file, 3, "msg") {
		t.Error("staticcheck must NOT be suppressed by //nolint:govet")
	}
	if s.suppressed("staticcheck", file, 4, "msg") {
		t.Error("//nolint:gosimple names no v2 linter")
	}
	if s.suppressed("govet", file, 5, "msg") {
		t.Error("line 5 must not be suppressed")
	}
}

func TestSuppressedExcludeRules(t *testing.T) {
	var cfg golangciConfig
	cfg.Linters.Exclusions.Rules = []excludeRuleYAML{
		// v2 folds gosimple into staticcheck, so the rule scopes to staticcheck.
		{Linters: []string{"staticcheck"}, Text: "omit comparison"},
		{Path: `_test\.go$`, Text: "."},
	}
	s, err := newSuppressor(cfg)
	if err != nil {
		t.Fatal(err)
	}

	// Text rule, scoped to staticcheck.
	if !s.suppressed("staticcheck", "a.go", 1, "should omit comparison to bool") {
		t.Error("matching text+linter should suppress")
	}
	if s.suppressed("govet", "a.go", 1, "should omit comparison to bool") {
		t.Error("text rule scoped to staticcheck must not suppress govet")
	}
	if s.suppressed("staticcheck", "a.go", 1, "unrelated message") {
		t.Error("non-matching text must not suppress")
	}
	// Path rule, any linter and (`.`) any message.
	if !s.suppressed("anylinter", "pkg/a_test.go", 1, "anything") {
		t.Error("path rule should suppress in _test.go")
	}
	if s.suppressed("anylinter", "pkg/a.go", 1, "anything") {
		t.Error("path rule must not suppress non-test file")
	}
}

func TestMatchTextPrefixesHonnefWithCode(t *testing.T) {
	// golangci matches staticcheck text rules against `CODE: message`.
	if got := matchText("staticcheck", "SA1019", "nrn.ResourceSite is deprecated"); got != "SA1019: nrn.ResourceSite is deprecated" {
		t.Errorf("staticcheck text should be code-prefixed, got %q", got)
	}
	// So is every govet pass: golangci prefixes any analyzer not named like its
	// linter, and the stock shadow exclusion is written against that form.
	if got := matchText("govet", "shadow", `declaration of "err" shadows declaration at line 3`); got != `shadow: declaration of "err" shadows declaration at line 3` {
		t.Errorf("govet text should be analyzer-prefixed, got %q", got)
	}
	// An analyzer named like its linter is matched unprefixed.
	if got := matchText("ineffassign", "ineffassign", "ineffectual assignment to x"); got != "ineffectual assignment to x" {
		t.Errorf("same-named analyzer text must be unprefixed, got %q", got)
	}
}

func TestSuppressedGovetTextRuleWithAnalyzerPrefix(t *testing.T) {
	var cfg golangciConfig
	cfg.Linters.Exclusions.Generated = "disable"
	cfg.Linters.Exclusions.Rules = []excludeRuleYAML{
		{Linters: []string{"govet"}, Text: `^shadow: declaration of "(err|ctx)" shadows declaration at`},
	}
	s, err := newSuppressor(cfg)
	if err != nil {
		t.Fatal(err)
	}
	msg := matchText("govet", "shadow", `declaration of "err" shadows declaration at line 3`)
	if !s.suppressed("govet", "a.go", 4, msg) {
		t.Errorf("golangci-format shadow text rule should suppress; matched against %q", msg)
	}
}

func TestSuppressedStaticcheckTextRuleWithCodePrefix(t *testing.T) {
	// A rule copied from a golangci config, including the `SA1019:` prefix.
	var cfg golangciConfig
	cfg.Linters.Exclusions.Generated = "disable"
	cfg.Linters.Exclusions.Rules = []excludeRuleYAML{
		{
			Path: `(.+)\.go$`,
			Text: "SA1019: nrn.ResourceSite is deprecated: Use ResourceClient or ResourceGateway",
		},
	}
	s, err := newSuppressor(cfg)
	if err != nil {
		t.Fatal(err)
	}
	// heph-govet feeds the code-prefixed form to the suppressor (see withFilter).
	msg := matchText("staticcheck", "SA1019",
		"nrn.ResourceSite is deprecated: Use ResourceClient or ResourceGateway")
	if !s.suppressed("staticcheck", "workers/auditupdown/process.go", 117, msg) {
		t.Errorf("golangci-format SA1019 text rule should suppress; matched against %q", msg)
	}
}

func TestSuppressedGeneratedFile(t *testing.T) {
	dir := t.TempDir()
	gen := filepath.Join(dir, "gql_generated.go")
	if err := os.WriteFile(gen,
		[]byte("// Code generated by gqlgen. DO NOT EDIT.\n\npackage p\n"), 0o644); err != nil {
		t.Fatal(err)
	}
	hand := filepath.Join(dir, "hand.go")
	if err := os.WriteFile(hand, []byte("package p\n"), 0o644); err != nil {
		t.Fatal(err)
	}

	// Default (lax): generated file suppressed, hand-written not.
	s, err := newSuppressor(golangciConfig{})
	if err != nil {
		t.Fatal(err)
	}
	if !s.suppressed("staticcheck", gen, 1, "anything") {
		t.Error("generated file must be excluded by default (lax)")
	}
	if s.suppressed("staticcheck", hand, 1, "anything") {
		t.Error("hand-written file must not be excluded")
	}

	// disable: even a generated file is linted.
	var cfg golangciConfig
	cfg.Linters.Exclusions.Generated = "disable"
	s2, err := newSuppressor(cfg)
	if err != nil {
		t.Fatal(err)
	}
	if s2.suppressed("staticcheck", gen, 1, "anything") {
		t.Error("generated:disable must not exclude generated files")
	}
}

func TestSuppressedGeneratedMarkerAfterPackage(t *testing.T) {
	// Some generators emit `package foo` first, then the generated comment (and
	// with a `!` instead of `.`). Lax must still detect it — the scan must not
	// stop at the package clause.
	dir := t.TempDir()
	file := filepath.Join(dir, "generated.go")
	src := "package infschemas\n\n// Code generated by github.com/x/gensonschema. DO NOT EDIT!\n\nvar X = 1\n"
	if err := os.WriteFile(file, []byte(src), 0o644); err != nil {
		t.Fatal(err)
	}
	s, err := newSuppressor(golangciConfig{})
	if err != nil {
		t.Fatal(err)
	}
	if !s.suppressed("govet", file, 279, "literal copies lock value from c") {
		t.Error("generated marker below the package clause must be detected (lax)")
	}
}

// golangci's lax markers are four, and only the comments up to the first token
// after the package clause count. A hand-written file whose header says
// "generated by", or that mentions a marker further down, is linted: reading it
// as generated would drop every finding in it.
func TestSuppressedGeneratedLaxIsGolangcisMatcher(t *testing.T) {
	dir := t.TempDir()
	cases := map[string]struct {
		src string
		gen bool
	}{
		"hand_header.go": {"// Package p signs tokens generated by the auth server.\npackage p\n", false},
		"hand_auto.go":   {"// Automatically generated IDs are validated here.\npackage p\n", false},
		"marker_late.go": {"package p\n\nimport \"fmt\"\n\n// Code generated by x. DO NOT EDIT.\n\nvar _ = fmt.Sprint\n", false},
		"autogen.go":     {"// This is an autogenerated file.\npackage p\n", true},
		"swagger.go":     {"/*\n * Generated by: Swagger Codegen (https://github.com/swagger-api/swagger-codegen.git)\n */\npackage p\n", true},
		"do_not_edit.go": {"// Do not edit: produced by mkfoo.\npackage p\n", true},
	}
	s, err := newSuppressor(golangciConfig{})
	if err != nil {
		t.Fatal(err)
	}
	for name, c := range cases {
		file := filepath.Join(dir, name)
		if err := os.WriteFile(file, []byte(c.src), 0o644); err != nil {
			t.Fatal(err)
		}
		if got := s.suppressed("govet", file, 1, "x"); got != c.gen {
			t.Errorf("%s: generated = %v, want %v", name, got, c.gen)
		}
	}
}

func TestSuppressedGeneratedStrictVsLax(t *testing.T) {
	dir := t.TempDir()
	// A marker without the convention's trailing period is lax-only; strict
	// wants the Go-convention line.
	lax := filepath.Join(dir, "a.go")
	if err := os.WriteFile(lax, []byte("// Code generated by thrift; DO NOT EDIT\n\npackage p\n"), 0o644); err != nil {
		t.Fatal(err)
	}
	var strictCfg golangciConfig
	strictCfg.Linters.Exclusions.Generated = "strict"
	strict, err := newSuppressor(strictCfg)
	if err != nil {
		t.Fatal(err)
	}
	if strict.suppressed("staticcheck", lax, 1, "x") {
		t.Error("strict mode must not treat a lax-only header as generated")
	}
	laxS, err := newSuppressor(golangciConfig{})
	if err != nil {
		t.Fatal(err)
	}
	if !laxS.suppressed("staticcheck", lax, 1, "x") {
		t.Error("lax mode must treat an unpunctuated marker as generated")
	}
}

// detectGenerated per mode: strict reads only the comment above `package`
// (ast.IsGenerated), lax also the comments just below it; a file with no
// package clause (empty, or not Go) is never generated.
func TestDetectGenerated(t *testing.T) {
	dir := t.TempDir()
	cases := map[string]struct {
		src         string
		strict, lax bool
	}{
		"below_package.go": {"package p\n\n// Code generated by x. DO NOT EDIT.\n\nvar X = 1\n", false, true},
		"above_package.go": {"// Code generated by x. DO NOT EDIT.\n\npackage p\n", true, true},
		"empty.go":         {"", false, false},
		"a_amd64.s":        {"// Code generated by x. DO NOT EDIT.\n\nTEXT ·F(SB),$0\n\tRET\n", false, false},
	}
	for name, c := range cases {
		file := filepath.Join(dir, name)
		if err := os.WriteFile(file, []byte(c.src), 0o644); err != nil {
			t.Fatal(err)
		}
		if got := detectGenerated(file, "strict"); got != c.strict {
			t.Errorf("%s: strict = %v, want %v", name, got, c.strict)
		}
		if got := detectGenerated(file, "lax"); got != c.lax {
			t.Errorf("%s: lax = %v, want %v", name, got, c.lax)
		}
	}
}

func TestSuppressedPaths(t *testing.T) {
	var cfg golangciConfig
	cfg.Linters.Exclusions.Generated = "disable" // isolate path behavior
	cfg.Linters.Exclusions.Paths = []string{`internal/gen/.*`, `.*/gql_generated\.go`}
	s, err := newSuppressor(cfg)
	if err != nil {
		t.Fatal(err)
	}
	if !s.suppressed("govet", "/ws/pkg/internal/gen/x.go", 1, "m") {
		t.Error("path under internal/gen must be excluded")
	}
	if !s.suppressed("govet", "/ws/svc/gql_generated.go", 1, "m") {
		t.Error("gql_generated.go must be excluded")
	}
	if s.suppressed("govet", "/ws/pkg/real.go", 1, "m") {
		t.Error("unrelated file must not be excluded")
	}
}

// golangci matches exclusion paths relative to the config file's directory
// (`run.relative-path-mode: cfg`), so an anchored rule names a module path.
// heph stages sources under a sandbox root, and a rule matched against that
// absolute path never matched `^…`.
func TestSuppressedPathsAreRelativeToTheConfig(t *testing.T) {
	root := t.TempDir()
	cfgPath := filepath.Join(root, ".golangci.yml")
	yml := "version: \"2\"\nlinters:\n  exclusions:\n    generated: disable\n" +
		"    paths: ['^internal/gen/']\n" +
		"    rules:\n      - path: '^cmd/[^/]+\\.go$'\n        linters: [govet]\n"
	if err := os.WriteFile(cfgPath, []byte(yml), 0o644); err != nil {
		t.Fatal(err)
	}
	cfg, err := loadConfig(cfgPath)
	if err != nil {
		t.Fatal(err)
	}
	s, err := newSuppressor(cfg)
	if err != nil {
		t.Fatal(err)
	}
	if !s.suppressed("govet", filepath.Join(root, "internal", "gen", "x.go"), 1, "m") {
		t.Error("^internal/gen/ matches the config-relative path")
	}
	if !s.suppressed("govet", filepath.Join(root, "cmd", "main.go"), 1, "m") {
		t.Error("rule path ^cmd/… matches the config-relative path")
	}
	if s.suppressed("govet", filepath.Join(root, "pkg", "cmd", "main.go"), 1, "m") {
		t.Error("an anchored rule must not match deeper in the tree")
	}
	if s.suppressed("staticcheck", filepath.Join(root, "cmd", "main.go"), 1, "m") {
		t.Error("the rule is scoped to govet")
	}
}

// The config's directory and a finding's file can name the same tree through
// different paths, one of them a symlink (macOS's /var → /private/var). The
// relative path is the same either way; the file need not exist.
func TestRelPathThroughASymlinkedRoot(t *testing.T) {
	root, err := filepath.EvalSymlinks(t.TempDir())
	if err != nil {
		t.Fatal(err)
	}
	if err := os.MkdirAll(filepath.Join(root, "internal", "gen"), 0o755); err != nil {
		t.Fatal(err)
	}
	link := filepath.Join(t.TempDir(), "link")
	if err := os.Symlink(root, link); err != nil {
		t.Fatal(err)
	}
	cases := map[string]struct{ base, file string }{
		"base via the symlink": {link, filepath.Join(root, "internal", "gen", "x.go")},
		"file via the symlink": {root, filepath.Join(link, "internal", "gen", "x.go")},
		"both direct":          {root, filepath.Join(root, "internal", "gen", "x.go")},
	}
	for name, c := range cases {
		if got := relPath(c.base, c.file); got != "internal/gen/x.go" {
			t.Errorf("%s: relPath = %q, want internal/gen/x.go", name, got)
		}
	}
	outside := filepath.Join(t.TempDir(), "y.go")
	if got := relPath(link, outside); filepath.IsLocal(got) {
		t.Errorf("a file outside the root stays outside it, got %q", got)
	}

	var cfg golangciConfig
	cfg.Linters.Exclusions.Generated = "disable"
	cfg.Linters.Exclusions.Paths = []string{`^internal/gen/`}
	cfg.baseDir = link
	s, err := newSuppressor(cfg)
	if err != nil {
		t.Fatal(err)
	}
	if !s.suppressed("govet", filepath.Join(root, "internal", "gen", "x.go"), 1, "m") {
		t.Error("an anchored path matches a file reached by the real path under a symlinked root")
	}
}

// `exclusions.rules[].source` matches the text of the finding's line.
func TestSuppressedSourceRule(t *testing.T) {
	dir := t.TempDir()
	file := filepath.Join(dir, "a.go")
	src := "package p\n\nfunc f() {\n\tdefer resp.Body.Close()\n\tx := 1\n}\n"
	if err := os.WriteFile(file, []byte(src), 0o644); err != nil {
		t.Fatal(err)
	}
	var cfg golangciConfig
	cfg.Linters.Exclusions.Generated = "disable"
	cfg.Linters.Exclusions.Rules = []excludeRuleYAML{{Linters: []string{"govet"}, Source: `^\s*defer .*\.Close\(\)$`}}
	s, err := newSuppressor(cfg)
	if err != nil {
		t.Fatal(err)
	}
	if !s.suppressed("govet", file, 4, "m") {
		t.Error("the defer Close line matches the source rule")
	}
	if s.suppressed("govet", file, 5, "m") {
		t.Error("another line does not")
	}
	if s.suppressed("govet", file, 99, "m") || s.suppressed("govet", filepath.Join(dir, "missing.go"), 1, "m") {
		t.Error("a line that does not exist matches nothing")
	}
}

// golangci's LineCache trims `\r` from the line, so a `$`-anchored source rule
// matches in a CRLF file; and it reads line 0 as line 1.
func TestSuppressedSourceRuleCRLF(t *testing.T) {
	file := filepath.Join(t.TempDir(), "a.go")
	src := "package p\r\n\r\nfunc f() {\r\n\tdefer resp.Body.Close()\r\n}\r\n"
	if err := os.WriteFile(file, []byte(src), 0o644); err != nil {
		t.Fatal(err)
	}
	var cfg golangciConfig
	cfg.Linters.Exclusions.Generated = "disable"
	cfg.Linters.Exclusions.Rules = []excludeRuleYAML{
		{Linters: []string{"govet"}, Source: `^\s*defer .*\.Close\(\)$`},
		{Linters: []string{"staticcheck"}, Source: `^package p$`},
	}
	s, err := newSuppressor(cfg)
	if err != nil {
		t.Fatal(err)
	}
	if !s.suppressed("govet", file, 4, "m") {
		t.Error("the CRLF line's `\\r` is trimmed before the source rule matches")
	}
	if !s.suppressed("staticcheck", file, 0, "m") {
		t.Error("line 0 is read as line 1")
	}
}

// A line golangci cannot read makes its source rule not match, even a pattern
// that matches the empty string: matching "" there would drop every finding
// reported past the end of a file, or in a file that cannot be read.
func TestSuppressedSourceRuleUnreadableLineDoesNotMatch(t *testing.T) {
	dir := t.TempDir()
	file := filepath.Join(dir, "a.go")
	if err := os.WriteFile(file, []byte("package p\n\nvar X = 1\n"), 0o644); err != nil {
		t.Fatal(err)
	}
	var cfg golangciConfig
	cfg.Linters.Exclusions.Generated = "disable"
	cfg.Linters.Exclusions.Rules = []excludeRuleYAML{{Linters: []string{"govet"}, Source: `.*`}}
	s, err := newSuppressor(cfg)
	if err != nil {
		t.Fatal(err)
	}
	if !s.suppressed("govet", file, 3, "m") {
		t.Error("`.*` matches a line that exists")
	}
	if s.suppressed("govet", file, 99, "m") {
		t.Error("a line past the end of the file matches no source rule")
	}
	if s.suppressed("govet", file, -1, "m") {
		t.Error("a negative line matches no source rule")
	}
	if s.suppressed("govet", filepath.Join(dir, "missing.go"), 1, "m") {
		t.Error("a file that cannot be read matches no source rule")
	}
}

func TestSuppressedPathsExcept(t *testing.T) {
	var cfg golangciConfig
	cfg.Linters.Exclusions.Generated = "disable"
	cfg.Linters.Exclusions.PathsExcept = []string{`/lint/.*`}
	s, err := newSuppressor(cfg)
	if err != nil {
		t.Fatal(err)
	}
	// Only files under /lint/ are linted; everything else is excluded.
	if s.suppressed("govet", "/ws/lint/a.go", 1, "m") {
		t.Error("file matching paths-except must be linted")
	}
	if !s.suppressed("govet", "/ws/other/a.go", 1, "m") {
		t.Error("file not matching paths-except must be excluded")
	}
}

func TestSuppressedRulePathExcept(t *testing.T) {
	var cfg golangciConfig
	cfg.Linters.Exclusions.Generated = "disable"
	// Exclude "foo" everywhere except in _test.go files.
	cfg.Linters.Exclusions.Rules = []excludeRuleYAML{
		{Text: "foo", PathExcept: `_test\.go$`},
	}
	s, err := newSuppressor(cfg)
	if err != nil {
		t.Fatal(err)
	}
	if !s.suppressed("govet", "a.go", 1, "foo bar") {
		t.Error("rule must suppress in a non-excepted path")
	}
	if s.suppressed("govet", "a_test.go", 1, "foo bar") {
		t.Error("path-except must exempt _test.go from the rule")
	}
}

func TestPresetsExpandAndSuppress(t *testing.T) {
	var cfg golangciConfig
	cfg.Linters.Exclusions.Generated = "disable"
	cfg.Linters.Exclusions.Presets = []string{"comments", "legacy"}
	s, err := newSuppressor(cfg)
	if err != nil {
		t.Fatal(err)
	}
	// comments (EXC0011, staticcheck) drops ST1000/ST1020/ST1021/ST1022 by code,
	// in the code-prefixed form golangci matches.
	for _, code := range []string{"ST1000", "ST1020", "ST1021", "ST1022"} {
		if !s.suppressed("staticcheck", "a.go", 1, matchText("staticcheck", code, "comment finding")) {
			t.Errorf("comments preset must exclude %s", code)
		}
	}
	// legacy (EXC0004, govet) drops the unsafe.Pointer misuse message.
	if !s.suppressed("govet", "a.go", 1, matchText("govet", "unsafeptr", "possible misuse of unsafe.Pointer")) {
		t.Error("legacy preset must exclude the unsafe.Pointer finding")
	}
	// legacy (EXC0005) drops SA4011.
	if !s.suppressed("staticcheck", "a.go", 1, matchText("staticcheck", "SA4011", "ineffective break statement")) {
		t.Error("legacy preset must exclude SA4011")
	}
	// An unrelated staticcheck finding is untouched, ST1005 included: the
	// comments preset is the four codes, not every comment-ish message.
	for _, code := range []string{"SA4006", "ST1005"} {
		if s.suppressed("staticcheck", "a.go", 1, matchText("staticcheck", code, "never used")) {
			t.Errorf("preset must not over-suppress %s", code)
		}
	}
}

// Every preset rule, through its own preset group: one message it must
// suppress and one near-miss from the same linter it must not. A rule without
// a row fails, so a new EXC id arrives with its cases.
func TestPresetRules(t *testing.T) {
	type tc struct{ linter, pos, neg string }
	sc := func(code, msg string) string { return matchText("staticcheck", code, msg) }
	gv := func(analyzer, msg string) string { return matchText("govet", analyzer, msg) }
	cases := map[string]tc{
		// comments
		"EXC0011": {"staticcheck", sc("ST1020", `comment on exported function F should be of the form "F ..."`), sc("ST1005", "error strings should not be capitalized")},
		"EXC0012": {"revive", "exported function F should have comment or be unexported", "exported func F returns unexported type p.t, which can be annoying to use"},
		"EXC0013": {"revive", `package comment should be of the form "Package p ..."`, "package comment is detached; there should be no blank lines between it and the package statement"},
		"EXC0014": {"revive", `comment on exported function F should be of the form "F ..."`, "comment on exported function F is malformed"},
		"EXC0015": {"revive", "should have a package comment", "package comment should not have leading space"},
		// std-error-handling
		"EXC0001": {"errcheck", "Error return value of `f.Close` is not checked", "Error return value of `json.Unmarshal` is not checked"},
		// common-false-positives
		"EXC0006": {"gosec", "G103: Use of unsafe calls should be audited", "G101: Potential hardcoded credentials"},
		"EXC0007": {"gosec", "G204: Subprocess launched with variable", "G204: Subprocess launched with a potential tainted input or cmd arguments"},
		"EXC0010": {"gosec", "G304: Potential file inclusion via variable", "G305: File traversal when extracting zip/tar archive"},
		// legacy
		"EXC0004": {"govet", gv("unsafeptr", "possible misuse of unsafe.Pointer"), gv("printf", "fmt.Sprintf format %d has arg x of wrong type string")},
		"EXC0005": {"staticcheck", sc("SA4011", "ineffective break statement. Did you mean to break out of the outer loop?"), sc("SA4006", "this value of x is never used")},
		"EXC0008": {"gosec", "G104: Errors unhandled.", "G101: Potential hardcoded credentials"},
		"EXC0009": {"gosec", "G301: Expect directory permissions to be 0750 or less", "G306: Expect WriteFile permissions to be 0600 or less"},
	}
	seen := map[string]bool{}
	for _, pp := range presetPatterns {
		if _, err := regexp.Compile(pp.text); err != nil {
			t.Errorf("%s: regex does not compile: %v", pp.id, err)
		}
		c, ok := cases[pp.id]
		if !ok {
			t.Errorf("%s (%s) has no case", pp.id, pp.preset)
			continue
		}
		seen[pp.id] = true
		var cfg golangciConfig
		cfg.Linters.Exclusions.Generated = "disable"
		cfg.Linters.Exclusions.Presets = []string{pp.preset}
		s, err := newSuppressor(cfg)
		if err != nil {
			t.Fatal(err)
		}
		if !s.suppressed(c.linter, "a.go", 1, c.pos) {
			t.Errorf("%s (%s): %q must be suppressed", pp.id, pp.preset, c.pos)
		}
		if s.suppressed(c.linter, "a.go", 1, c.neg) {
			t.Errorf("%s (%s): %q must not be suppressed", pp.id, pp.preset, c.neg)
		}
	}
	for id := range cases {
		if !seen[id] {
			t.Errorf("case %s names no preset rule", id)
		}
	}
}

// A goyacc parser is a .go file whose `//line parser.y:N` directives point
// into the grammar. golangci judges its findings at the real .go file (they
// would otherwise be at `parser.y`, which never parses as Go): its generated
// header excludes them. A `//line` into another .go file is followed.
func TestFilterJudgesLineDirectivesAtTheGoFile(t *testing.T) {
	dir := t.TempDir()
	write := func(name, src string) string {
		p := filepath.Join(dir, name)
		if err := os.WriteFile(p, []byte(src), 0o644); err != nil {
			t.Fatal(err)
		}
		return p
	}
	yacc := write("parser.go", "// Code generated by goyacc. DO NOT EDIT.\n\npackage p\n\n//line parser.y:42\nvar X = 1\n")
	write("gen.go", "// Code generated by x. DO NOT EDIT.\npackage p\n")
	toGo := write("hand.go", "package p\n\n//line gen.go:2\nvar Y = 1\n")

	// reported runs a fake analyzer reporting at every `var` through the
	// filter, and returns the names it let through.
	reported := func(generated string) map[string]bool {
		fset := token.NewFileSet()
		var files []*ast.File
		for _, p := range []string{yacc, toGo} {
			f, err := parser.ParseFile(fset, p, nil, parser.ParseComments)
			if err != nil {
				t.Fatal(err)
			}
			files = append(files, f)
		}
		a := &analysis.Analyzer{Name: "fake", Run: func(pass *analysis.Pass) (any, error) {
			for _, f := range pass.Files {
				ast.Inspect(f, func(n ast.Node) bool {
					if id, ok := n.(*ast.ValueSpec); ok {
						pass.Report(analysis.Diagnostic{Pos: id.Pos(), Message: id.Names[0].Name})
					}
					return true
				})
			}
			return nil, nil
		}}
		var cfg golangciConfig
		cfg.Linters.Exclusions.Generated = generated
		s, err := newSuppressor(cfg)
		if err != nil {
			t.Fatal(err)
		}
		got := map[string]bool{}
		pass := &analysis.Pass{Fset: fset, Files: files, Report: func(d analysis.Diagnostic) { got[d.Message] = true }}
		if _, err := withFilter(a, "govet", s).Run(pass); err != nil {
			t.Fatal(err)
		}
		return got
	}

	if got := reported("lax"); got["X"] {
		t.Error("X is in a generated .go file whose //line points at parser.y: it is excluded")
	}
	if got := reported("lax"); got["Y"] {
		t.Error("Y's //line points into gen.go, a generated .go file: judged there, it is excluded")
	}
	if got := reported("disable"); !got["X"] || !got["Y"] {
		t.Errorf("with generated: disable both are reported, got %v", got)
	}
}

// golangci's BaseRule.Validate: a rule needs two conditions (the path filter
// counts once), and path / path-except are exclusive. `linters: [govet]` alone
// would drop every govet finding; golangci refuses it, and so does heph-govet.
func TestExcludeRuleValidation(t *testing.T) {
	const tooFew = "at least 2 of (text, source, path[-except], linters) should be set"
	for name, c := range map[string]struct {
		rule excludeRuleYAML
		want string // "" → accepted
	}{
		"empty":                 {excludeRuleYAML{}, tooFew},
		"linters only":          {excludeRuleYAML{Linters: []string{"govet"}}, tooFew},
		"text only":             {excludeRuleYAML{Text: "x"}, tooFew},
		"source only":           {excludeRuleYAML{Source: "x"}, tooFew},
		"path only":             {excludeRuleYAML{Path: "x"}, tooFew},
		"path-except only":      {excludeRuleYAML{PathExcept: "x"}, tooFew},
		"path and path-except":  {excludeRuleYAML{Path: "x", PathExcept: "y", Text: "z"}, "path and path-except should not be set at the same time"},
		"linters + text":        {excludeRuleYAML{Linters: []string{"govet"}, Text: "x"}, ""},
		"path-except + source":  {excludeRuleYAML{PathExcept: "x", Source: "y"}, ""},
		"bad regex is reported": {excludeRuleYAML{Linters: []string{"govet"}, Text: "("}, "text: error parsing regexp"},
	} {
		var cfg golangciConfig
		cfg.Linters.Exclusions.Rules = []excludeRuleYAML{{Linters: []string{"govet"}, Text: "ok"}, c.rule}
		_, err := newSuppressor(cfg)
		switch {
		case c.want == "" && err != nil:
			t.Errorf("%s: valid, got %v", name, err)
		case c.want != "" && (err == nil || !strings.HasPrefix(err.Error(), "linters.exclusions.rules[1]: "+c.want)):
			t.Errorf("%s: want linters.exclusions.rules[1]: %s, got %v", name, c.want, err)
		}
	}
}

func TestPresetsUnknownFails(t *testing.T) {
	var cfg golangciConfig
	cfg.Linters.Exclusions.Presets = []string{"nonsense"}
	if _, err := newSuppressor(cfg); err == nil {
		t.Fatal("unknown preset must fail loudly")
	}
}

// The suppressor is shared by every wrapped analyzer, and unitchecker runs them
// concurrently — so `suppressed` is called from many goroutines at once, and its
// two lazily-filled caches (nolint, genCache) are written on the miss path.
//
// This is not a "would be nice to synchronize" case: unsynchronized map writes
// abort the process with "fatal error: concurrent map writes", which no
// recover can catch, so a lint run dies outright. It went unseen while the
// default analyzer set was narrow; widening it to `go vet`'s full suite made
// two analyzers report at the same moment often enough to crash reliably.
//
// Many distinct files, so the miss path (the only writer) is hit hard. Run with
// -race for the direct signal; without it, the fatal map write is the symptom.
func TestSuppressorIsConcurrencySafe(t *testing.T) {
	dir := t.TempDir()
	const files = 24
	paths := make([]string, files)
	for i := range paths {
		p := filepath.Join(dir, fmt.Sprintf("f%d.go", i))
		src := "package p\n\nfunc F() {} //nolint:govet\n"
		if i%3 == 0 {
			src = "// Code generated by thing. DO NOT EDIT.\n" + src
		}
		if err := os.WriteFile(p, []byte(src), 0o600); err != nil {
			t.Fatal(err)
		}
		paths[i] = p
	}

	s, err := newSuppressor(golangciConfig{})
	if err != nil {
		t.Fatal(err)
	}

	var wg sync.WaitGroup
	for g := range 16 {
		wg.Add(1)
		go func() {
			defer wg.Done()
			for range 40 {
				// Walk the files from a different offset per goroutine so the
				// misses collide rather than lining up behind one warm entry.
				for i := range paths {
					p := paths[(i+g)%len(paths)]
					s.suppressed("govet", p, 3, "some message")
				}
			}
		}()
	}
	wg.Wait()
}
