package main

// Suppression records: the findings that golangci-lint's processors drop, each
// with the reason, under the report's "heph:meta".suppressed:
//
//	"suppressed": {
//	  "nolint": {"count": 2, "sample": [
//	    {"linter": "gosec", "posn": "p/a.go:10:7", "message": "G101: …",
//	     "by": "//nolint:gosec", "at": "p/a.go:9"}]},
//	  "exclusion_rule": {"count": 1, "sample": [{…, "by": "linters.exclusions.rules[0]", "at": ".golangci.yml:12"}]},
//	  "exclusion_preset": {"count": 1, "sample": [{…, "by": "std-error-handling", "at": ".golangci.yml:9"}]},
//	  "generated": {"count": 40, "sample": [{"file": "p/gen.go", "count": 40}]},
//	  "path_exclusion": {"count": 3, "sample": [{"file": "p/x.go", "count": 3, "by": "x\\.go$", "at": ".golangci.yml:15"}]},
//	  "uniq_by_line": {"count": 1, "sample": [{"linter": "…", "posn": "…", "message": "…"}]}
//	}
//
// A reason is a processor's Name() (suppressionReasons); `exclusion_rules`
// splits into a config rule and a preset. `generated` and `path_exclusion`
// are aggregated per file. Every reason keeps a sample of at most
// suppressedSampleCap records; `count` is every finding it dropped and
// `omitted` the findings the sample does not show. Nothing here changes which
// findings the report has: records never reach the gate's pass/fail or the
// fixer's edits.
//
// Not records: nolintlint's ExpectNoLint candidates (an unused-directive
// check, not a finding), drops by processors outside the enum (cgo,
// invalid_issue), and the gate's display caps.

import (
	"cmp"
	"fmt"
	"path/filepath"
	"reflect"
	"regexp"
	"slices"
	"strconv"
	"strings"

	"github.com/golangci/golangci-lint/v2/pkg/config"
	"github.com/golangci/golangci-lint/v2/pkg/fsutils"
	"github.com/golangci/golangci-lint/v2/pkg/result"
	"github.com/golangci/golangci-lint/v2/pkg/result/processors"
	"gopkg.in/yaml.v3"
)

// suppressedSampleCap is how many records each reason keeps in a report.
const suppressedSampleCap = 20

// The reasons. A new value is not a report version bump: readers print
// an unknown one as it is.
const (
	reasonNolint          = "nolint"
	reasonExclusionRule   = "exclusion_rule"
	reasonExclusionPreset = "exclusion_preset"
	reasonGenerated       = "generated"
	reasonPathExclusion   = "path_exclusion"
	reasonUniqByLine      = "uniq_by_line"
)

// suppressionReasons maps each recorded processor's Name() to its reason.
var suppressionReasons = map[string]string{
	"exclusion_paths":       reasonPathExclusion,
	"generated_file_filter": reasonGenerated,
	"exclusion_rules":       reasonExclusionRule, // or reasonExclusionPreset: see exclusionRule
	"nolint_filter":         reasonNolint,
	"uniq_by_line":          reasonUniqByLine,
}

// aggregatedReasons are recorded per file with a count.
var aggregatedReasons = map[string]bool{reasonGenerated: true, reasonPathExclusion: true}

// suppressedRecord is one sample entry. A per-finding record has linter,
// posn and message; an aggregated one has file and count. `by` names the
// directive, rule, preset or pattern, and `at` where it is written.
type suppressedRecord struct {
	Linter  string `json:"linter,omitempty"`
	Posn    string `json:"posn,omitempty"`
	Message string `json:"message,omitempty"`
	File    string `json:"file,omitempty"`
	Count   int    `json:"count,omitempty"`
	By      string `json:"by,omitempty"`
	At      string `json:"at,omitempty"`

	// The sort key of a per-finding record (final).
	sortFile  string
	line, col int
}

// suppressedKind is one reason's records in a report.
type suppressedKind struct {
	// Count is every finding the reason dropped.
	Count int `json:"count"`
	// Omitted is the findings the sample does not show: Count is the
	// sample's findings (one per record, or an aggregated record's count)
	// plus Omitted.
	Omitted int                `json:"omitted,omitempty"`
	Sample  []suppressedRecord `json:"sample"`
}

// suppressions collects a package's records while the processors run.
type suppressions struct {
	kinds map[string]*suppressedKind
	// files is, per aggregated reason, the sample index of each file's record.
	files map[string]map[string]int
	// rules are the exclusion rules and presets, one matcher each, built on
	// first use (exclusionRule).
	rules []namedRule
	// paths are the compiled `linters.exclusions.paths`, built on first use.
	paths []*regexp.Regexp
}

type namedRule struct {
	reason, by, at string
	proc           *processors.ExclusionRules
}

func (s *suppressions) add(reason string, rec suppressedRecord) {
	if s.kinds == nil {
		s.kinds = map[string]*suppressedKind{}
		s.files = map[string]map[string]int{}
	}
	k := s.kinds[reason]
	if k == nil {
		k = &suppressedKind{Sample: []suppressedRecord{}}
		s.kinds[reason] = k
	}
	k.Count++
	if aggregatedReasons[reason] {
		byFile := s.files[reason]
		if byFile == nil {
			byFile = map[string]int{}
			s.files[reason] = byFile
		}
		if i, ok := byFile[rec.File]; ok {
			k.Sample[i].Count++
			return
		}
		rec.Count = 1
		byFile[rec.File] = len(k.Sample)
	}
	k.Sample = append(k.Sample, rec)
}

// final sorts and caps each reason's records for the report. The processors'
// input order is not deterministic (linters run concurrently). So the sample
// is chosen after a sort on (file, line, column, linter, message), or on the
// file for an aggregated reason, and the same package gives the same records.
func (s *suppressions) final() map[string]*suppressedKind {
	for _, k := range s.kinds {
		slices.SortFunc(k.Sample, func(a, b suppressedRecord) int {
			return cmp.Or(cmp.Compare(a.sortFile, b.sortFile), cmp.Compare(a.File, b.File),
				cmp.Compare(a.line, b.line), cmp.Compare(a.col, b.col),
				cmp.Compare(a.Linter, b.Linter), cmp.Compare(a.Message, b.Message))
		})
		if len(k.Sample) > suppressedSampleCap {
			for _, r := range k.Sample[suppressedSampleCap:] {
				k.Omitted += max(r.Count, 1)
			}
			k.Sample = k.Sample[:suppressedSampleCap]
		}
	}
	return s.kinds
}

// recordDropped records what proc dropped from in (its input, before Process
// reordered or rewrote the slice) to get out. Filters keep issue identity, so
// the diff is by pointer.
func (p *plan) recordDropped(proc processors.Processor, reason string, in, out []*result.Issue) error {
	if len(in) == len(out) {
		return nil
	}
	kept := make(map[*result.Issue]bool, len(out))
	for _, is := range out {
		kept[is] = true
	}
	for _, is := range in {
		if kept[is] || is.ExpectNoLint {
			continue
		}
		rec, r, err := p.attribute(proc, reason, is)
		if err != nil {
			return err
		}
		p.suppressed.add(r, rec)
	}
	return nil
}

// attribute builds is's record, and its reason when exclusion_rules splits it.
func (p *plan) attribute(proc processors.Processor, reason string, is *result.Issue) (suppressedRecord, string, error) {
	file, posn := p.recordPosn(is)
	if aggregatedReasons[reason] {
		rec := suppressedRecord{File: file}
		if reason == reasonPathExclusion {
			rec.By, rec.At = p.pathPattern(is)
		}
		return rec, reason, nil
	}
	rec := suppressedRecord{Linter: is.FromLinter, Posn: posn, Message: is.Text,
		sortFile: file, line: is.Line(), col: is.Column()}
	switch reason {
	case reasonNolint:
		nf, ok := proc.(*processors.NolintFilter)
		if !ok {
			return rec, reason, fmt.Errorf("nolint_filter is a %T (this is a heph bug)", proc)
		}
		by, line, err := nolintDirective(nf, is)
		if err != nil {
			return rec, reason, err
		}
		if line > 0 {
			rec.By, rec.At = by, file+":"+strconv.Itoa(line)
		}
	case reasonExclusionRule:
		r := p.exclusionRule(is)
		if r == nil {
			return rec, reason, nil
		}
		rec.By, rec.At = r.by, r.at
		return rec, r.reason, nil
	}
	return rec, reason, nil
}

// recordPosn is is's file and posn as the report writes them; both empty for
// a file outside the workspace.
func (p *plan) recordPosn(is *result.Issue) (file, posn string) {
	file, ok := p.workspaceRel(is.FilePath())
	if !ok {
		return "", ""
	}
	posn = file + ":" + strconv.Itoa(is.Line())
	if is.Column() > 0 {
		posn += ":" + strconv.Itoa(is.Column())
	}
	return file, posn
}

// configAt is `<config>:<line>` for a YAML node, the config workspace-relative.
func (p *plan) configAt(n *yaml.Node) string {
	if n == nil || p.lc.path == "" {
		return ""
	}
	path, _ := p.workspaceRel(p.lc.absPath)
	return path + ":" + strconv.Itoa(n.Line)
}

// seqItem is the i'th item of the sequence at keys, or the item whose scalar
// value is value when i < 0.
func (lc *lintConfig) seqItem(i int, value string, keys ...string) *yaml.Node {
	n := lc.node(keys...)
	if n == nil || n.Kind != yaml.SequenceNode {
		return nil
	}
	if i >= 0 {
		if i < len(n.Content) {
			return n.Content[i]
		}
		return nil
	}
	for _, item := range n.Content {
		if item.Value == value {
			return item
		}
	}
	return nil
}

// exclusionRule names the rule that dropped is. It runs golangci-lint's
// NewExclusionRules over one rule at a time, config rules then presets
// (golangci-lint's own order). The first match wins.
func (p *plan) exclusionRule(is *result.Issue) *namedRule {
	s := &p.suppressed
	if s.rules == nil {
		ex := p.lc.cfg.Linters.Exclusions
		lines := fsutils.NewLineCache(fsutils.NewFileCache())
		log := newRecLog("exclusion rules")
		for i, rule := range ex.Rules {
			s.rules = append(s.rules, namedRule{
				reason: reasonExclusionRule,
				by:     "linters.exclusions.rules[" + strconv.Itoa(i) + "]",
				at:     p.configAt(p.lc.seqItem(i, "", "linters", "exclusions", "rules")),
				proc:   processors.NewExclusionRules(log, lines, &config.LinterExclusions{Rules: []config.ExcludeRule{rule}}),
			})
		}
		for _, preset := range ex.Presets {
			s.rules = append(s.rules, namedRule{
				reason: reasonExclusionPreset,
				by:     preset,
				at:     p.configAt(p.lc.seqItem(-1, preset, "linters", "exclusions", "presets")),
				proc:   processors.NewExclusionRules(log, lines, &config.LinterExclusions{Presets: []string{preset}}),
			})
		}
		if s.rules == nil {
			s.rules = []namedRule{}
		}
	}
	for i := range s.rules {
		out, err := s.rules[i].proc.Process([]*result.Issue{is})
		if err == nil && len(out) == 0 {
			return &s.rules[i]
		}
	}
	return nil
}

// pathPattern is the `linters.exclusions.paths` pattern that matched is, as
// exclusion_paths matches it; or `paths-except` when none did (is matched no
// `paths-except` pattern).
func (p *plan) pathPattern(is *result.Issue) (by, at string) {
	s := &p.suppressed
	paths := p.lc.cfg.Linters.Exclusions.Paths
	if s.paths == nil {
		s.paths = []*regexp.Regexp{}
		for _, pat := range paths {
			re, err := regexp.Compile(fsutils.NormalizePathInRegex(pat))
			if err != nil {
				re = nil // exclusion_paths refused it already
			}
			s.paths = append(s.paths, re)
		}
	}
	for i, re := range s.paths {
		if re != nil && re.MatchString(is.RelativePath) {
			return paths[i], p.configAt(p.lc.seqItem(i, "", "linters", "exclusions", "paths"))
		}
	}
	return "paths-except", p.configAt(p.lc.node("linters", "exclusions", "paths-except"))
}

// nolintDirective is the `//nolint` directive that dropped is, read from the
// filter's parsed ranges. golangci-lint keeps them in unexported fields,
// pinned by TestReflectedFieldsArePinned and TestMirroredSourceIsPinned. The
// first range that matches wins, as in NolintFilter.shouldPassIssue. line is
// the directive's own line (an expanded range's original one), or 0 when no
// range matches.
func nolintDirective(nf *processors.NolintFilter, is *result.Issue) (by string, line int, err error) {
	bug := func(what string) error {
		return fmt.Errorf("golangci-lint's NolintFilter changed (%s): heph-govet's reflection bridge needs "+
			"updating (this is a heph bug)", what)
	}
	cache := reflect.ValueOf(nf).Elem().FieldByName("fileCache")
	if cache.Kind() != reflect.Map || cache.Type().Key().Kind() != reflect.String {
		return "", 0, bug("fileCache")
	}
	fd := cache.MapIndex(reflect.ValueOf(is.FilePath()))
	if !fd.IsValid() || fd.IsNil() {
		return "", 0, nil
	}
	ranges := fd.Elem().FieldByName("ignoredRanges")
	if ranges.Kind() != reflect.Slice {
		return "", 0, bug("fileData.ignoredRanges")
	}
	for i := range ranges.Len() {
		ir := ranges.Index(i)
		linters, rng, orig := ir.FieldByName("linters"), ir.FieldByName("Range"), ir.FieldByName("originalRange")
		if linters.Kind() != reflect.Slice || rng.Type() != reflect.TypeFor[result.Range]() || orig.Kind() != reflect.Pointer {
			return "", 0, bug("ignoredRange")
		}
		from, to := int(rng.FieldByName("From").Int()), int(rng.FieldByName("To").Int())
		if is.Line() < from || is.Line() > to {
			continue
		}
		names := make([]string, linters.Len())
		for j := range names {
			names[j] = linters.Index(j).String()
		}
		if !(len(names) == 0 && is.FromLinter != "nolintlint") && !slices.Contains(names, is.FromLinter) {
			continue
		}
		line = from
		if !orig.IsNil() {
			line = int(orig.Elem().FieldByName("Range").FieldByName("From").Int())
		}
		by = "//nolint"
		if len(names) > 0 {
			by += ":" + strings.Join(names, ",")
		}
		return by, line, nil
	}
	return "", 0, nil
}

// absConfigPath is path made absolute before heph-govet changes directory.
func absConfigPath(path string) string {
	if path == "" {
		return ""
	}
	abs, err := filepath.Abs(path)
	if err != nil {
		return path
	}
	return abs
}
