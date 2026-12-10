package main

import (
	"os"
	"path/filepath"
	"strings"
	"testing"
)

func loadYAML(t *testing.T, yml string) (golangciConfig, error) {
	t.Helper()
	path := filepath.Join(t.TempDir(), ".golangci.yml")
	if err := os.WriteFile(path, []byte(yml), 0o644); err != nil {
		t.Fatal(err)
	}
	return loadConfig(path)
}

const wantMigrate = ": heph-govet reads v2 configs only; convert it with `golangci-lint migrate` " +
	"(https://golangci-lint.run/docs/product/migration-guide/)"

// A v1 config parses as an empty v2 one, so every setting and exclusion in it
// would be dropped silently and the module linted with the defaults. golangci
// v2 refuses it; so does heph-govet, naming every v1 key it found.
func TestLoadConfigRefusesV1(t *testing.T) {
	for name, c := range map[string]struct{ yml, key string }{
		"linters-settings":       {"linters-settings:\n  govet:\n    enable: [shadow]\n", "linters-settings"},
		"disable-all":            {"linters:\n  disable-all: true\n", "linters.disable-all"},
		"enable-all":             {"linters:\n  enable-all: true\n", "linters.enable-all"},
		"presets":                {"linters:\n  presets: [bugs]\n", "linters.presets"},
		"fast":                   {"linters:\n  fast: true\n", "linters.fast"},
		"settings.gosimple":      {"linters:\n  settings:\n    gosimple:\n      checks: [all]\n", "linters.settings.gosimple"},
		"settings.stylecheck":    {"linters:\n  settings:\n    stylecheck:\n      checks: [all]\n", "linters.settings.stylecheck"},
		"enable gosimple":        {"linters:\n  enable: [govet, gosimple]\n", "linters.enable: gosimple"},
		"disable stylecheck":     {"linters:\n  disable: [stylecheck]\n", "linters.disable: stylecheck"},
		"exclude, no value":      {"issues:\n  exclude:\n", "issues.exclude"},
		"exclude-rules":          {"issues:\n  exclude-rules:\n    - path: _test\\.go\n", "issues.exclude-rules"},
		"exclude-dirs":           {"issues:\n  exclude-dirs: [gen]\n", "issues.exclude-dirs"},
		"exclude-files":          {"issues:\n  exclude-files: [x\\.go]\n", "issues.exclude-files"},
		"exclude-use-default":    {"issues:\n  exclude-use-default: false\n", "issues.exclude-use-default"},
		"exclude-generated":      {"issues:\n  exclude-generated: strict\n", "issues.exclude-generated"},
		"include":                {"issues:\n  include: [EXC0002]\n", "issues.include"},
		"skip-dirs":              {"run:\n  skip-dirs: [gen]\n", "run.skip-dirs"},
		"skip-files":             {"run:\n  skip-files: [x\\.go]\n", "run.skip-files"},
		"v1 shape fails parsing": {"version: \"2\"\nlinters:\n  enable: govet\n  presets: [bugs]\n", "linters.presets"},
	} {
		_, err := loadYAML(t, c.yml)
		want := "looks like a golangci-lint v1 config (v1-only keys: " + c.key + ")" + wantMigrate
		if err == nil || !strings.HasSuffix(err.Error(), want) {
			t.Errorf("%s: want %q, got %v", name, want, err)
		}
	}
}

// Every v1 key found is named, in a stable order.
func TestLoadConfigRefusesV1NamesEveryKey(t *testing.T) {
	_, err := loadYAML(t, "linters:\n  enable-all: true\n  enable: [stylecheck]\nissues:\n  exclude-rules: []\n")
	want := "(v1-only keys: linters.enable-all, issues.exclude-rules, linters.enable: stylecheck)"
	if err == nil || !strings.Contains(err.Error(), want) {
		t.Fatalf("want %q, got %v", want, err)
	}
}

func TestLoadConfigRefusesOtherVersions(t *testing.T) {
	for yml, shown := range map[string]string{
		"version: \"1\"\n":   `"1"`,
		"version: \"2.0\"\n": `"2.0"`,
		"version: 3\n":       "3",
		"version:\n":         "null",
		"version: null\n":    "null",
	} {
		_, err := loadYAML(t, yml)
		want := "unsupported config version " + shown + ` (want "2")` + wantMigrate
		if err == nil || !strings.HasSuffix(err.Error(), want) {
			t.Errorf("%q: want %q, got %v", yml, want, err)
		}
	}
}

// Exclusion paths are matched relative to the config's directory. "cfg" and
// "gomod" name that directory (the config sits next to go.mod); "gitroot" and
// "wd" do not, and are refused rather than matched against the wrong base.
func TestLoadConfigRelativePathMode(t *testing.T) {
	for _, mode := range []string{"", "cfg", "gomod"} {
		if _, err := loadYAML(t, "version: \"2\"\nrun:\n  relative-path-mode: \""+mode+"\"\n"); err != nil {
			t.Errorf("%q: %v", mode, err)
		}
	}
	for _, mode := range []string{"gitroot", "wd", "nonsense"} {
		_, err := loadYAML(t, "version: \"2\"\nrun:\n  relative-path-mode: "+mode+"\n")
		want := `run.relative-path-mode: "` + mode + `" is not supported`
		if err == nil || !strings.Contains(err.Error(), want) {
			t.Errorf("%s: want %q, got %v", mode, want, err)
		}
	}
}

func TestLoadConfigAcceptsV2(t *testing.T) {
	for name, yml := range map[string]string{
		"version string": "version: \"2\"\nlinters:\n  default: standard\n",
		"version int":    "version: 2\nlinters:\n  default: standard\n",
		"no version":     "linters:\n  default: standard\n",
		"v2 exclusions":  "version: \"2\"\nlinters:\n  exclusions:\n    rules:\n      - path: _test\\.go\n        linters: [govet]\n",
		"empty":          "",
	} {
		if _, err := loadYAML(t, yml); err != nil {
			t.Errorf("%s: %v", name, err)
		}
	}
}
