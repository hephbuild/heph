// Command gennotices writes heph-govet's THIRD_PARTY_NOTICES: every module the
// released binary links, with its version, its license and the license text,
// plus the Go standard library's.
//
// heph-govet is GPL-3.0-only because it links golangci-lint, so every module it
// links must be under a GPL-3.0-compatible license. A module whose license is
// not one of those (`compatible`), or that ships no license file, fails the
// generator instead of being written into the notices.
//
// Run it with `go generate` in tools/heph-govet. TestThirdPartyNoticesMatchLinkedModules
// fails when the committed file differs from what this writes, so a new
// dependency cannot ship without its notice.
package main

import (
	"bytes"
	"flag"
	"fmt"
	"os"
	"os/exec"
	"path/filepath"
	"regexp"
	"sort"
	"strings"
)

// platforms are the GOOS/GOARCH pairs heph-govet is released for (the asset
// `govet` in crates/plugin-go-cdylib/plugin.json), all built CGO_ENABLED=0 by
// package.sh. The notices cover the modules any of them links.
var platforms = [][2]string{
	{"darwin", "arm64"},
	{"linux", "amd64"},
	{"linux", "arm64"},
}

// compatible are the license ids a GPL-3.0-only program may link.
var compatible = map[string]bool{
	"Apache-2.0":       true,
	"BSD-2-Clause":     true,
	"BSD-3-Clause":     true,
	"GPL-2.0-or-later": true,
	"GPL-3.0":          true,
	"ISC":              true,
	"LGPL":             true,
	"MIT":              true,
	"MPL-2.0":          true,
	"Unlicense":        true,
}

type module struct {
	Path, Version, Dir string
}

type notice struct {
	module
	License string // license ids, joined by " AND " when several files carry one each
	Text    string // every license, notice and patent file, in name order
}

func main() {
	dir := flag.String("dir", ".", "heph-govet's module directory")
	out := flag.String("o", "THIRD_PARTY_NOTICES", "the notices file to write")
	summary := flag.Bool("summary", false, "print a markdown table of the modules and their licenses instead of writing the notices")
	flag.Parse()

	notices, err := scan(*dir)
	if err != nil {
		fmt.Fprintln(os.Stderr, "gennotices:", err)
		os.Exit(1)
	}
	if *summary {
		fmt.Print(markdown(notices))
		return
	}
	if err := checkCompatible(notices); err != nil {
		fmt.Fprintln(os.Stderr, "gennotices:", err)
		os.Exit(1)
	}
	if err := os.WriteFile(*out, render(notices), 0o644); err != nil {
		fmt.Fprintln(os.Stderr, "gennotices:", err)
		os.Exit(1)
	}
}

// generate is what main writes: the notices of the modules heph-govet in dir
// links, refused when any of them is not GPL-3.0-compatible.
func generate(dir string) ([]byte, error) {
	notices, err := scan(dir)
	if err != nil {
		return nil, err
	}
	if err := checkCompatible(notices); err != nil {
		return nil, err
	}
	return render(notices), nil
}

func scan(dir string) ([]notice, error) {
	mods, err := linkedModules(dir)
	if err != nil {
		return nil, err
	}
	// The standard library and runtime are linked too. A GOROOT need not hold
	// Go's LICENSE (nixpkgs' does not), and the text does not change with the
	// Go version, so it is go.LICENSE beside this file, copied verbatim from a
	// Go distribution, and no version is written: the notices then do not
	// depend on which Go generated them.
	goLicense, err := os.ReadFile(filepath.Join(dir, "internal", "gennotices", "go.LICENSE"))
	if err != nil {
		return nil, fmt.Errorf("reading Go's license: %w", err)
	}
	notices := make([]notice, 0, len(mods)+1)
	notices = append(notices, notice{
		module:  module{Path: "Go standard library (go.dev)"},
		License: classify(string(goLicense)),
		Text:    fileText("LICENSE", goLicense),
	})
	for _, m := range mods {
		n, err := licenseOf(m)
		if err != nil {
			return nil, err
		}
		notices = append(notices, n)
	}
	return notices, nil
}

// linkedModules lists the modules heph-govet's binary links on any released
// platform, sorted by path. Test-only and tool dependencies are not linked.
func linkedModules(dir string) ([]module, error) {
	seen := map[string]module{}
	for _, p := range platforms {
		cmd := exec.Command("go", "list", "-deps",
			"-f", "{{with .Module}}{{if not .Main}}{{.Path}}\t{{.Version}}\t{{.Dir}}{{end}}{{end}}", ".")
		cmd.Dir = dir
		cmd.Env = append(os.Environ(), "GOOS="+p[0], "GOARCH="+p[1], "CGO_ENABLED=0", "GOWORK=off", "GOFLAGS=-mod=readonly")
		var stderr bytes.Buffer
		cmd.Stderr = &stderr
		out, err := cmd.Output()
		if err != nil {
			return nil, fmt.Errorf("listing the modules linked on %s/%s: %w\n%s", p[0], p[1], err, stderr.String())
		}
		for _, line := range strings.Split(string(out), "\n") {
			f := strings.Split(line, "\t")
			if len(f) != 3 {
				continue
			}
			m := module{Path: f[0], Version: f[1], Dir: f[2]}
			if m.Dir == "" {
				return nil, fmt.Errorf("module %s %s has no directory in the module cache", m.Path, m.Version)
			}
			seen[m.Path] = m
		}
	}
	mods := make([]module, 0, len(seen))
	for _, m := range seen {
		mods = append(mods, m)
	}
	sort.Slice(mods, func(i, j int) bool { return mods[i].Path < mods[j].Path })
	return mods, nil
}

// review is a hand review of a module whose root files alone do not say its
// license.
type review struct {
	license string   // the license id(s); " OR " where the module offers a choice
	files   []string // license files outside the module root, slash-separated
}

// reviewed is keyed by module path and version, so a version bump needs a new
// review rather than inheriting this one.
var reviewed = map[string]review{
	// COPYING: "dual-licensed under the Unlicense and MIT licenses. You may
	// use this code under the terms of either license."
	"github.com/alecthomas/go-check-sumtype@v0.5.1-0.20260828200218-ae6904d28606": {license: "MIT OR Unlicense"},
	// A fork of Go's cmd/gofmt: Go's own license, kept in internal/.
	"github.com/golangci/gofmt@v0.0.0-20260820135601-e84e05053792": {license: "BSD-3-Clause", files: []string{"internal/LICENSE"}},
}

func fileText(name string, b []byte) string {
	return fmt.Sprintf("--- %s ---\n\n%s\n", name, strings.TrimRight(strings.ReplaceAll(string(b), "\r\n", "\n"), "\n \t"))
}

// licenseFile is a file at a module's root that carries its license or a
// notice that must travel with it (Apache-2.0's NOTICE, Go's PATENTS).
var licenseFile = regexp.MustCompile(`(?i)^(LICEN[CS]E|COPYING|COPYRIGHT|UNLICENSE|NOTICE|PATENTS)([-._].*)?$`)

// noticeOnly are the files kept with the license text but given no id.
var noticeOnly = regexp.MustCompile(`(?i)^(NOTICE|PATENTS)([-._].*)?$`)

func licenseOf(m module) (notice, error) {
	entries, err := os.ReadDir(m.Dir)
	if err != nil {
		return notice{}, fmt.Errorf("reading %s: %w", m.Path, err)
	}
	rev, isReviewed := reviewed[m.Path+"@"+m.Version]
	var names []string
	for _, e := range entries { // ReadDir sorts by name
		if e.Type().IsRegular() && licenseFile.MatchString(e.Name()) {
			names = append(names, e.Name())
		}
	}
	names = append(names, rev.files...)

	n := notice{module: m}
	var ids []string
	var text strings.Builder
	for _, name := range names {
		b, err := os.ReadFile(filepath.Join(m.Dir, filepath.FromSlash(name)))
		if err != nil {
			return notice{}, fmt.Errorf("reading %s's %s: %w", m.Path, name, err)
		}
		if text.Len() > 0 {
			text.WriteString("\n")
		}
		text.WriteString(fileText(name, b))
		if !noticeOnly.MatchString(filepath.Base(name)) {
			ids = appendUnique(ids, classify(string(b)))
		}
	}
	switch {
	case isReviewed:
		n.License = rev.license
	case len(ids) == 0:
		n.License = "none"
	default:
		sort.Strings(ids)
		n.License = strings.Join(ids, " AND ")
	}
	n.Text = text.String()
	return n, nil
}

func appendUnique(s []string, v string) []string {
	for _, x := range s {
		if x == v {
			return s
		}
	}
	return append(s, v)
}

var space = regexp.MustCompile(`\s+`)

// classify names the license a file's text grants. It is a heuristic over the
// licenses that occur in Go modules; anything it does not recognize is
// "other", which the generator refuses, so a mistake fails closed.
func classify(text string) string {
	t := strings.ToLower(space.ReplaceAllString(text, " "))
	has := func(s ...string) bool {
		for _, x := range s {
			if !strings.Contains(t, x) {
				return false
			}
		}
		return true
	}
	// The GNU licenses and the MPL name each other in their bodies (GPL-3.0
	// §13 names the AGPL, MPL-2.0 lists the GNU licenses as secondary), so
	// they are told apart by the title the text opens with: the one of these
	// names that occurs first.
	first, at := "", len(t)
	for _, name := range []string{
		"gnu affero general public license",
		"gnu lesser general public license",
		"gnu library general public license",
		"gnu general public license",
		"mozilla public license",
	} {
		if i := strings.Index(t, name); i >= 0 && i < at {
			first, at = name, i
		}
	}
	title := func(s string) bool { return first == s }
	switch {
	case title("gnu affero general public license"):
		return "AGPL"
	case title("gnu lesser general public license"), title("gnu library general public license"):
		return "LGPL"
	case title("gnu general public license") && has("version 3, 29 june 2007"):
		return "GPL-3.0"
	case title("gnu general public license"):
		if has("or (at your option) any later version") {
			return "GPL-2.0-or-later"
		}
		return "GPL-2.0-only"
	case title("mozilla public license") && has("version 2.0"):
		// The canonical text quotes Exhibit B, so whether a module opted out
		// of GPL compatibility is in its source headers, not here.
		return "MPL-2.0"
	case has("apache license", "version 2.0"):
		return "Apache-2.0"
	case has("all advertising materials mentioning features"):
		return "BSD-4-Clause"
	case has("redistribution and use in source and binary forms"):
		if has("neither the name") || has("names of its contributors may not be used") || has("name of the copyright holder nor") || has("may not be used to endorse or promote") {
			return "BSD-3-Clause"
		}
		return "BSD-2-Clause"
	case has("permission is hereby granted, free of charge"):
		return "MIT"
	case has("permission to use, copy, modify, and/or distribute this software for any purpose"),
		has("permission to use, copy, modify, and distribute this software for any purpose with or without fee"):
		return "ISC"
	case has("this is free and unencumbered software released into the public domain"):
		return "Unlicense"
	}
	return "other"
}

// isCompatible reports whether a license expression may be linked into a
// GPL-3.0-only program: every term of an AND, or any term of an OR.
func isCompatible(license string) bool {
	if alts := strings.Split(license, " OR "); len(alts) > 1 {
		for _, a := range alts {
			if isCompatible(a) {
				return true
			}
		}
		return false
	}
	for _, id := range strings.Split(license, " AND ") {
		if !compatible[id] {
			return false
		}
	}
	return true
}

// checkCompatible refuses a module whose license is missing, unrecognized, or
// not one a GPL-3.0-only program may link.
func checkCompatible(notices []notice) error {
	var bad []string
	for _, n := range notices {
		if !isCompatible(n.License) {
			bad = append(bad, fmt.Sprintf("%s %s: %s", n.Path, n.Version, n.License))
		}
	}
	if len(bad) > 0 {
		return fmt.Errorf("heph-govet is GPL-3.0-only; these linked modules carry no GPL-3.0-compatible license (review each by hand before allowing it):\n  %s", strings.Join(bad, "\n  "))
	}
	return nil
}

const header = `heph-govet third-party notices

heph-govet is licensed under the GNU General Public License version 3 only
(see LICENSE). It links the Go standard library and the Go modules below; each
is listed with its version and license, and the license texts follow. Modules
whose license files are byte-for-byte identical share one copy of the text.

Generated by tools/heph-govet/internal/gennotices (run ` + "`go generate`" + ` in
tools/heph-govet); do not edit by hand.
`

func render(notices []notice) []byte {
	// Group the modules whose license files are identical, in the order the
	// first of each group is listed.
	type group struct {
		text    string
		license string
		mods    []notice
	}
	var groups []*group
	byText := map[string]*group{}
	for _, n := range notices {
		g, ok := byText[n.Text]
		if !ok {
			g = &group{text: n.Text, license: n.License}
			byText[n.Text] = g
			groups = append(groups, g)
		}
		g.mods = append(g.mods, n)
	}
	textOf := map[string]int{}
	for i, g := range groups {
		for _, n := range g.mods {
			textOf[n.Path] = i + 1
		}
	}

	var b strings.Builder
	b.WriteString(header)
	b.WriteString("\n== Modules ==\n\n")
	for _, n := range notices {
		v := n.Version
		if v == "" {
			v = "-"
		}
		fmt.Fprintf(&b, "%s %s %s [text %d]\n", n.Path, v, n.License, textOf[n.Path])
	}
	for i, g := range groups {
		fmt.Fprintf(&b, "\n== Text %d: %s ==\n\nApplies to:\n", i+1, g.license)
		for _, n := range g.mods {
			fmt.Fprintf(&b, "  %s\n", n.Path)
		}
		b.WriteString("\n")
		b.WriteString(g.text)
	}
	return []byte(b.String())
}

func markdown(notices []notice) string {
	var b strings.Builder
	counts := map[string]int{}
	for _, n := range notices {
		counts[n.License]++
	}
	ids := make([]string, 0, len(counts))
	for id := range counts {
		ids = append(ids, id)
	}
	sort.Strings(ids)
	fmt.Fprintf(&b, "# heph-govet license scan\n\n%d entries (the Go standard library and %d modules).\n\n| License | Count | GPL-3.0-compatible |\n|---|---|---|\n", len(notices), len(notices)-1)
	for _, id := range ids {
		ok := "yes"
		if !isCompatible(id) {
			ok = "**NO**"
		}
		fmt.Fprintf(&b, "| %s | %d | %s |\n", id, counts[id], ok)
	}
	b.WriteString("\n| Module | Version | License | Files |\n|---|---|---|---|\n")
	for _, n := range notices {
		var files []string
		for _, line := range strings.Split(n.Text, "\n") {
			if strings.HasPrefix(line, "--- ") && strings.HasSuffix(line, " ---") {
				files = append(files, strings.TrimSuffix(strings.TrimPrefix(line, "--- "), " ---"))
			}
		}
		fmt.Fprintf(&b, "| %s | %s | %s | %s |\n", n.Path, n.Version, n.License, strings.Join(files, ", "))
	}
	return b.String()
}
