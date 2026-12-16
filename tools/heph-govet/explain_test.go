package main

// Spec D17 row: `heph-govet -explain` names what enabled each linter, with
// config:line, and the exclusions in effect.

import (
	"bytes"
	"encoding/json"
	"os"
	"os/exec"
	"path/filepath"
	"reflect"
	"testing"
)

const explainConfig = `version: "2"
linters:
  default: standard
  enable:
    - gosec
    - misspell
  disable: [unused]
  exclusions:
    presets: [comments]
    rules:
      - path: _test\.go
        linters: [gosec]
    paths: [third_party]
formatters:
  enable: [gofmt]
issues:
  max-same-issues: 5
`

func TestExplainNamesTheConfigLine(t *testing.T) {
	root := t.TempDir()
	cfg := filepath.Join(root, "sub", ".golangci.yml")
	if err := os.MkdirAll(filepath.Dir(cfg), 0o755); err != nil {
		t.Fatal(err)
	}
	if err := os.WriteFile(cfg, []byte(explainConfig), 0o644); err != nil {
		t.Fatal(err)
	}
	var out bytes.Buffer
	if err := explain(&out, cfg, hephOptions{root: root, runGo: "go1.24"}); err != nil {
		t.Fatal(err)
	}
	dec := json.NewDecoder(&out)
	dec.DisallowUnknownFields()
	var doc explainDoc
	if err := dec.Decode(&doc); err != nil {
		t.Fatal(err)
	}
	if doc.Explain != explainVersion || doc.Config != "sub/.golangci.yml" || doc.ConfigVersion != "2" ||
		doc.RunGo != "1.24" || doc.Default != "standard" || doc.MaxSameIssues != 5 || !doc.UniqByLine {
		t.Errorf("header: %+v", doc)
	}
	by := map[string]explainLinter{}
	for _, l := range doc.Linters {
		by[l.Name] = l
	}
	for name, want := range map[string]explainLinter{
		"gosec":    {Name: "gosec", Source: "linters.enable", At: "sub/.golangci.yml:5", Analyzers: 1},
		"misspell": {Name: "misspell", Source: "linters.enable", At: "sub/.golangci.yml:6", Analyzers: 1},
		"gofmt":    {Name: "gofmt", Source: "formatters.enable", At: "sub/.golangci.yml:15", Analyzers: 1},
		"errcheck": {Name: "errcheck", Source: "default: standard", Analyzers: 1},
	} {
		if got := by[name]; got != want {
			t.Errorf("%s: %+v, want %+v", name, got, want)
		}
	}
	if _, ok := by["unused"]; ok {
		t.Error("unused is disabled, yet listed")
	}
	want := explainExcl{
		Generated:   "strict", // golangci-lint's default
		Presets:     []explainEntry{{By: "comments", At: "sub/.golangci.yml:9"}},
		Rules:       []explainEntry{{By: "linters.exclusions.rules[0]", What: `Path: "_test\\.go", Linters: "gosec"`, At: "sub/.golangci.yml:11"}},
		Paths:       []explainEntry{{By: "third_party", At: "sub/.golangci.yml:13"}},
		PathsExcept: []explainEntry{},
	}
	if !reflect.DeepEqual(doc.Exclusions, want) {
		t.Errorf("exclusions:\ngot  %+v\nwant %+v", doc.Exclusions, want)
	}
}

// -explain is a subcommand of the binary: one JSON document on stdout.
func TestExplainSubcommand(t *testing.T) {
	self, err := os.Executable()
	if err != nil {
		t.Fatal(err)
	}
	cmd := exec.Command(self, "-explain")
	cmd.Env = append(os.Environ(), reexecEnv+"=1", configEnvVar+"=")
	var stdout bytes.Buffer
	cmd.Stdout = &stdout
	if err := cmd.Run(); err != nil {
		t.Fatalf("heph-govet -explain: %v", err)
	}
	var doc explainDoc
	if err := json.Unmarshal(stdout.Bytes(), &doc); err != nil || doc.Explain != explainVersion || doc.Config != "" {
		t.Fatalf("-explain with no config: %v, %+v", err, doc)
	}
}
