package main

// The lint report, version 2 (spec A2/A16). One JSON document on stdout:
//
//	{
//	  "heph:meta": {"report": 2, "variant": "plain", "run_tests": true,
//	                "max_issues_per_linter": 50, "max_same_issues": 3},
//	  "<package ID>": {
//	    "<linter>": [
//	      {"linter": "gosec", "posn": "p/main.go:10:7", "file": "p/main.go",
//	       "line": 10, "column": 7, "message": "G101: …",
//	       "line_range": {"from": 1, "to": 3},
//	       "suggested_fixes": [{"message": "…", "edits": [
//	         {"filename": "p/main.go", "start": 120, "end": 125, "new": "…"}]}]}
//	    ]
//	  }
//	}
//
// "heph:meta" is always written, even with no findings (a colon cannot appear
// in an import path). A package with no findings has no entry. Within a
// linter, findings are in golangci-lint's order. Every path is relative to
// -heph-root when it is given. `posn` is golangci-lint's `file:line:col`, or
// `file:line` when the column is 0; `start`/`end` are byte offsets. A finding
// with `"fix_only": true` is one golangci-lint's per-file formatter cap drops:
// only the fixer reads it (spec D26). "heph:meta".suppressed lists the
// findings golangci-lint's processors dropped, by reason (suppress.go).

import (
	"encoding/json"
	"fmt"
	"io"
	"path/filepath"
	"strconv"
	"strings"

	"github.com/golangci/golangci-lint/v2/pkg/result"
)

// reportVersion is the report's "heph:meta".report. A bump is only for a
// change to the meaning of findings or edits.
const reportVersion = 2

// reportMetaKey is the report's metadata key.
const reportMetaKey = "heph:meta"

type reportMeta struct {
	Report int `json:"report"`
	// Variant is the -heph-variant this package was linted as: plain, test
	// (the package compiled with its _test.go files) or xtest.
	Variant string `json:"variant"`
	// RunTests is `run.tests`: whether golangci-lint would lint test files,
	// and so whether the gate keeps the test variant's report over the plain
	// one (spec A3).
	RunTests           bool `json:"run_tests"`
	MaxIssuesPerLinter int  `json:"max_issues_per_linter"`
	MaxSameIssues      int  `json:"max_same_issues"`
	// Suppressed is the findings golangci-lint's processors dropped, by
	// reason (suppress.go). Additive: a reader that does not know it ignores
	// it, so it is no version bump (A16).
	Suppressed map[string]*suppressedKind `json:"suppressed,omitempty"`
}

type reportFinding struct {
	Linter         string       `json:"linter"`
	Posn           string       `json:"posn"`
	File           string       `json:"file"`
	Line           int          `json:"line"`
	Column         int          `json:"column"`
	Message        string       `json:"message"`
	LineRange      *reportRange `json:"line_range,omitempty"`
	SuggestedFixes []reportFix  `json:"suggested_fixes,omitempty"`
	// FixOnly marks a finding golangci-lint's `max_per_file_from_linter`
	// drops (one finding per file from each formatter linter). The gate does
	// not report it; the fixer applies it, as `golangci-lint run --fix` lifts
	// that cap (spec D26).
	FixOnly bool `json:"fix_only,omitempty"`
}

type reportRange struct {
	From int `json:"from"`
	To   int `json:"to"`
}

type reportFix struct {
	Message string       `json:"message"`
	Edits   []reportEdit `json:"edits"`
}

type reportEdit struct {
	Filename string `json:"filename"`
	Start    int    `json:"start"`
	End      int    `json:"end"`
	New      string `json:"new"`
}

// writeReport writes issues as report v2 to w.
func (p *plan) writeReport(w io.Writer, issues []*result.Issue) error {
	doc := map[string]any{
		reportMetaKey: reportMeta{
			Report:             reportVersion,
			Variant:            p.opts.variant,
			RunTests:           p.lc.cfg.Run.AnalyzeTests,
			MaxIssuesPerLinter: p.lc.cfg.Issues.MaxIssuesPerLinter,
			MaxSameIssues:      p.lc.cfg.Issues.MaxSameIssues,
			Suppressed:         p.suppressed.final(),
		},
	}
	if len(issues) > 0 {
		byLinter := map[string][]reportFinding{}
		for _, is := range issues {
			f, err := p.finding(is)
			if err != nil {
				return err
			}
			byLinter[is.FromLinter] = append(byLinter[is.FromLinter], f)
		}
		doc[unitID(p.unit)] = byLinter
	}
	data, err := json.Marshal(doc)
	if err != nil {
		return fmt.Errorf("encode lint report: %w", err)
	}
	if _, err := w.Write(append(data, '\n')); err != nil {
		return fmt.Errorf("write lint report: %w", err)
	}
	return nil
}

func (p *plan) finding(is *result.Issue) (reportFinding, error) {
	file, ok := p.workspaceRel(is.Pos.Filename)
	if !ok {
		return reportFinding{}, outsideWorkspace(is, p.opts.root)
	}
	posn := file + ":" + strconv.Itoa(is.Pos.Line)
	if is.Pos.Column > 0 {
		posn += ":" + strconv.Itoa(is.Pos.Column)
	}
	f := reportFinding{
		Linter:  is.FromLinter,
		Posn:    posn,
		File:    file,
		Line:    is.Pos.Line,
		Column:  is.Pos.Column,
		Message: is.Text,
		FixOnly: p.fixOnly[is],
	}
	if is.LineRange != nil {
		f.LineRange = &reportRange{From: is.LineRange.From, To: is.LineRange.To}
	}
	for _, sf := range is.SuggestedFixes {
		fix := reportFix{Message: sf.Message, Edits: []reportEdit{}}
		for _, e := range sf.TextEdits {
			fix.Edits = append(fix.Edits, reportEdit{Filename: file, Start: int(e.Pos), End: int(e.End), New: string(e.NewText)})
		}
		f.SuggestedFixes = append(f.SuggestedFixes, fix)
	}
	return f, nil
}

// workspaceRel makes an absolute path relative to -heph-root, reporting
// whether it is inside it. Without -heph-root every path is kept as it is.
func (p *plan) workspaceRel(path string) (string, bool) {
	if p.opts.root == "" || !filepath.IsAbs(path) {
		return filepath.ToSlash(path), true
	}
	rel, err := filepath.Rel(p.opts.root, path)
	if err != nil || rel == ".." || strings.HasPrefix(rel, "../") {
		return filepath.ToSlash(path), false
	}
	return filepath.ToSlash(rel), true
}

// outsideWorkspace is the error for a finding in a file outside -heph-root
// that golangci-lint keeps: a `//line` directive naming a Go file elsewhere,
// or a linter reporting a position in another package (GOROOT). golangci-lint
// prints it with a `../` path; a report path that leaves the workspace would
// have the gate and the fixer read or write outside it, so heph-govet fails
// the analysis naming it instead of dropping it silently.
func outsideWorkspace(is *result.Issue, root string) error {
	return fmt.Errorf("%s reported %s:%d (%s), outside the workspace %s: a lint report cannot name it",
		is.FromLinter, is.FilePath(), is.Pos.Line, is.Text, root)
}
