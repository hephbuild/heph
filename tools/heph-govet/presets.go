package main

// This file encodes golangci-lint v2's built-in exclusion presets — the `EXCxxxx`
// default-exclude rules a user opts into via `linters.exclusions.presets`.
//
// It is a transcription of golangci-lint v2.16.0's
// pkg/result/processors/exclusion_presets.go: the same ids, the same preset
// groups, the same linters and the same text regexes, matched against the same
// analyzer-prefixed message form (see matchText). v2 regrouped and rewrote
// several of v1's patterns — the staticcheck comment rule is a list of check
// codes, not v1's golint message text — so a v1 transcription suppresses
// different findings. Rules scoped to linters heph-govet does not run (errcheck,
// gosec, revive) are kept for fidelity but are inert: those findings never
// appear, so the rule never matches.

// presetPattern is one built-in default-exclude entry.
type presetPattern struct {
	id      string   // golangci EXC id, for reference
	preset  string   // the preset group this belongs to
	linters []string // golangci linter names it is scoped to
	text    string   // message regex it matches
}

// presetPatterns is golangci-lint v2's exclusion preset table.
var presetPatterns = []presetPattern{
	// --- comments ---
	{
		id:      "EXC0011",
		preset:  "comments",
		linters: []string{"staticcheck"},
		text:    `(ST1000|ST1020|ST1021|ST1022)`,
	},
	{
		id:      "EXC0012",
		preset:  "comments",
		linters: []string{"revive"},
		text:    `exported (.+) should have comment( \(or a comment on this block\))? or be unexported`,
	},
	{
		id:      "EXC0013",
		preset:  "comments",
		linters: []string{"revive"},
		text:    `package comment should be of the form "(.+)..."`,
	},
	{
		id:      "EXC0014",
		preset:  "comments",
		linters: []string{"revive"},
		text:    `comment on exported (.+) should be of the form "(.+)..."`,
	},
	{
		id:      "EXC0015",
		preset:  "comments",
		linters: []string{"revive"},
		text:    `should have a package comment`,
	},

	// --- std-error-handling ---
	{
		id:      "EXC0001",
		preset:  "std-error-handling",
		linters: []string{"errcheck"},
		text: `(?i)Error return value of .((os\.)?std(out|err)\..*|.*Close` +
			`|.*Flush|os\.Remove(All)?|.*print(f|ln)?|os\.(Un)?Setenv). is not checked`,
	},

	// --- common-false-positives ---
	{
		id:      "EXC0006",
		preset:  "common-false-positives",
		linters: []string{"gosec"},
		text:    `G103: Use of unsafe calls should be audited`,
	},
	{
		id:      "EXC0007",
		preset:  "common-false-positives",
		linters: []string{"gosec"},
		text:    `G204: Subprocess launched with variable`,
	},
	{
		id:      "EXC0010",
		preset:  "common-false-positives",
		linters: []string{"gosec"},
		text:    `G304: Potential file inclusion via variable`,
	},

	// --- legacy ---
	{
		id:      "EXC0004",
		preset:  "legacy",
		linters: []string{"govet"},
		text:    `(possible misuse of unsafe.Pointer|should have signature)`,
	},
	{
		id:      "EXC0005",
		preset:  "legacy",
		linters: []string{"staticcheck"},
		text:    `SA4011`,
	},
	{
		id:      "EXC0008",
		preset:  "legacy",
		linters: []string{"gosec"},
		text:    `G104`,
	},
	{
		id:      "EXC0009",
		preset:  "legacy",
		linters: []string{"gosec"},
		text:    `(G301|G302|G307): Expect (directory permissions to be 0750|file permissions to be 0600) or less`,
	},
}

// knownPresets is the set of preset names golangci-lint defines. A preset not in
// this set is a config error (fail loudly rather than silently do nothing).
var knownPresets = map[string]bool{
	"comments":               true,
	"common-false-positives": true,
	"legacy":                 true,
	"std-error-handling":     true,
}
