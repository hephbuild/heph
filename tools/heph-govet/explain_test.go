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

// The plugin's lint-inspect output is remote-cached, so -explain's bytes are
// served to hosts other than the one that ran it: the runner's environment
// must not reach them. One config, run under an empty environment and under
// one setting the Go knobs and golangci-lint's own knobs, prints
// the same bytes. The config names what could read them: the toolchain
// linters (depguard, gocritic, revive), gci's localmodule (it asks `go env`
// for go.mod, and a `go` is on the hostile PATH), and the linters whose
// knobs are set (usetesting, exptostd, gofumpt).
//
// Nothing -explain prints reads GOOS, GOARCH, CGO_ENABLED or a golangci
// knob today, so the driver passes none of them. What the test holds is
// run.go: golangci-lint would read it from go.mod through `go env`, and the
// hostile `go` answers 1.18. Two things keep that out, and the test fails
// with both removed: the `run.go` heph-govet sets before the loader runs
// (loadGolangciConfig), and resetEnv's empty PATH.
func TestExplainIgnoresTheEnvironment(t *testing.T) {
	root := t.TempDir()
	cfg := filepath.Join(root, ".golangci.yml")
	if err := os.WriteFile(cfg, []byte(`version: "2"
linters:
  default: standard
  enable: [depguard, gocritic, revive, usetesting, exptostd, gosec, copyloopvar, intrange]
  settings:
    depguard:
      rules:
        main:
          deny:
            - pkg: $gostd
    govet:
      enable-all: true
  exclusions:
    presets: [comments]
formatters:
  enable: [gci, gofumpt]
  settings:
    gci:
      sections: [standard, default, localmodule]
`), 0o644); err != nil {
		t.Fatal(err)
	}
	// A `go` that answers `go env` with another module and Go version.
	bin := filepath.Join(root, "bin")
	if err := os.MkdirAll(bin, 0o755); err != nil {
		t.Fatal(err)
	}
	hostileMod := filepath.Join(root, "hostile.mod")
	if err := os.WriteFile(hostileMod, []byte("module example.com/hostile\n\ngo 1.18\n"), 0o644); err != nil {
		t.Fatal(err)
	}
	fakeGo := "#!/bin/sh\necho '{\"GOMOD\":\"" + hostileMod + "\",\"GOVERSION\":\"go1.18\"}'\n"
	if err := os.WriteFile(filepath.Join(bin, "go"), []byte(fakeGo), 0o755); err != nil {
		t.Fatal(err)
	}
	hostile := []string{
		"PATH=" + bin,
		"GOOS=windows", "GOARCH=386", "CGO_ENABLED=1", "GOEXPERIMENT=arenas",
		"GOFLAGS=-tags=hostile -mod=vendor", "GOTOOLCHAIN=go1.18", "GOROOT=" + root,
		// golangci-lint's knobs and the ones its linters read.
		"GOLANGCI_LINT_CACHE=" + root, "GL_TEST_RUN=1", "GL_DEBUG=linters_output,enabled_linters",
		"EXPTOSTD_SKIP_GO_VERSION_CHECK=1", "USETESTING_SKIP_GO_VERSION_CHECK=1",
		"GOFUMPT_SPLIT_LONG_LINES=on", "GO_VERSION_TEST=go1.18",
	}
	self, err := os.Executable()
	if err != nil {
		t.Fatal(err)
	}
	run := func(env []string) []byte {
		t.Helper()
		cmd := exec.Command(self, "-explain", "-heph-root="+root, "-heph-run-go=go1.24", "-heph-module=example.com/m")
		cmd.Env = append(env, reexecEnv+"=1", configEnvVar+"="+cfg)
		cmd.Dir = root
		var stdout, stderr bytes.Buffer
		cmd.Stdout, cmd.Stderr = &stdout, &stderr
		if err := cmd.Run(); err != nil {
			t.Fatalf("heph-govet -explain: %v\nstderr:\n%s", err, stderr.String())
		}
		return stdout.Bytes()
	}
	empty, hostileOut := run(nil), run(hostile)
	if !bytes.Equal(empty, hostileOut) {
		t.Fatalf("-explain depends on the environment:\nempty:   %s\nhostile: %s", empty, hostileOut)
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
