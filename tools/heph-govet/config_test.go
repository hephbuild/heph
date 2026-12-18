package main

// Config loading (spec A8, A10, A19, D14) and linter selection (T4, T5).

import (
	"errors"
	"os"
	"path/filepath"
	"slices"
	"strconv"
	"strings"
	"testing"

	"golang.org/x/tools/go/analysis/unitchecker"

	"github.com/golangci/golangci-lint/v2/pkg/lint/linter"
	"github.com/golangci/golangci-lint/v2/pkg/lint/lintersdb"
)

// loadYAML loads body as a `.golangci.yml` in a fresh directory.
func loadYAML(t *testing.T, body string) (*lintConfig, error) {
	t.Helper()
	path := filepath.Join(t.TempDir(), ".golangci.yml")
	if err := os.WriteFile(path, []byte(body), 0o644); err != nil {
		t.Fatal(err)
	}
	return loadLintConfig(path, unitGoVersion, newRecLog("test"))
}

// A19: every `run:`/`issues:` key of golangci-lint's Config is classified,
// so a golangci-lint bump that adds one fails until it is.
func TestEveryRunAndIssuesKeyIsClassified(t *testing.T) {
	fields := runIssuesFieldKeys()
	if len(fields) < 15 {
		t.Fatalf("found %d run/issues keys by reflection; the walk is broken", len(fields))
	}
	for _, k := range fields {
		if _, ok := runIssuesKeys[k]; !ok {
			t.Errorf("golangci-lint's `%s` is not classified in runIssuesKeys (honoured, refused or ignored)", k)
		}
	}
	for k := range runIssuesKeys {
		if !slices.Contains(fields, k) {
			t.Errorf("runIssuesKeys classifies `%s`, which golangci-lint's Config does not have", k)
		}
	}
	// The refused class is exactly what loadLintConfig refuses.
	var refused []string
	for _, r := range refusedKeys {
		refused = append(refused, r.key)
	}
	for k, c := range runIssuesKeys {
		if (c == keyRefused) != slices.Contains(refused, k) {
			t.Errorf("`%s`: classified refused=%v, but refusedKeys disagrees", k, c == keyRefused)
		}
	}
}

// D14/A19: each refused key is an exit-2 refusal naming the key and its
// config line, saying why and the way forward.
func TestRefusedKeysNameTheKeyAndLine(t *testing.T) {
	for _, c := range []struct {
		key, yaml string
		line      int
		forward   string
	}{
		{"issues.new-from-rev", "issues:\n  new-from-rev: HEAD~1\n", 4, "//nolint"},
		{"issues.new-from-merge-base", "issues:\n  new-from-merge-base: main\n", 4, "//nolint"},
		{"issues.new-from-patch", "issues:\n  new-from-patch: x.patch\n", 4, "//nolint"},
		{"issues.new", "issues:\n  new: true\n", 4, "//nolint"},
		{"run.build-tags", "run:\n  build-tags: [integration]\n", 4, "Declare the tags on the Go targets"},
		{"issues.fix", "issues:\n  fix: true\n", 4, "`lint` target"},
		{"run.relative-path-mode", "run:\n  relative-path-mode: gitroot\n", 4, "Use `cfg`"},
		{"run.relative-path-mode", "run:\n  relative-path-mode: wd\n", 4, "Use `cfg`"},
		{"linters.settings.custom", "linters:\n  settings:\n    custom:\n      mine:\n        path: x.so\n", 5, "builtin linters only"},
	} {
		t.Run(c.key, func(t *testing.T) {
			_, err := loadYAML(t, "version: \"2\"\n\n"+c.yaml)
			var re *refusalError
			if !errors.As(err, &re) {
				t.Fatalf("want a refusal, got %v", err)
			}
			msg := re.Error()
			for _, want := range []string{"`" + c.key + "`", ".golangci.yml:" + strconv.Itoa(c.line) + ":", c.forward} {
				if !strings.Contains(msg, want) {
					t.Errorf("refusal %q does not contain %q", msg, want)
				}
			}
			if strings.Contains(msg, "changed-files") || strings.Contains(msg, "only changed") {
				t.Errorf("refusal must not promise a changed-files-only lint: %q", msg)
			}
		})
	}
}

// A8: `gomod` is read as `cfg`, without running `go env GOMOD`.
func TestRelativePathModeGomodIsCfg(t *testing.T) {
	t.Setenv("PATH", "") // `go env` cannot run
	lc, err := loadYAML(t, "version: \"2\"\nrun:\n  relative-path-mode: gomod\n")
	if err != nil {
		t.Fatalf("gomod must load as cfg: %v", err)
	}
	if lc.cfg.Run.RelativePathMode != "cfg" || lc.cfg.GetBasePath() != filepath.Dir(lc.path) {
		t.Fatalf("mode %q base %q, want cfg and %q", lc.cfg.Run.RelativePathMode, lc.cfg.GetBasePath(), filepath.Dir(lc.path))
	}
}

// A10: a config with no `version:` (golangci-lint v1's) is refused through the
// binary, as golangci-lint v2 refuses it: exit 2, no report, and golangci-lint
// v2's own message, which names the version it found and links the migration
// guide. heph-govet does not print `golangci-lint migrate` (docs/GO_LINT.md).
func TestConfigWithoutVersionIsRefused(t *testing.T) {
	r := lintUnit(t, unit{importPath: "example.com/p", module: "example.com/p",
		files:  map[string]string{"p.go": "package p\n"},
		config: cfgBody("linters:\n  enable-all: true\n  disable: [gosec]\n"),
	})
	if r.code != 2 || r.stdout != "" {
		t.Fatalf("want exit 2 and no report, got exit %d\nstdout:\n%s\nstderr:\n%s", r.code, r.stdout, r.stderr)
	}
	for _, want := range []string{
		`unsupported version of the configuration: ""`,
		"https://golangci-lint.run/docs/product/migration-guide",
	} {
		if !strings.Contains(r.stderr, want) {
			t.Errorf("the refusal lacks %q:\n%s", want, r.stderr)
		}
	}
}

// planLinters is the set of linters a plan runs.
func (p *plan) linterNames() []string {
	var out []string
	for _, g := range p.groups {
		for _, l := range g.linters {
			out = append(out, l.name)
		}
	}
	slices.Sort(out)
	return out
}

// inProcessUnit is a unitchecker cfg over one empty file, for newPlan, with
// the cwd at a module root (gomodguard and gomoddirectives read ./go.mod).
func inProcessUnit(t *testing.T) *unitchecker.Config {
	t.Helper()
	dir := t.TempDir()
	t.Chdir(dir)
	writeGo(t, filepath.Join(dir, "go.mod"), "module example.com/p\n\ngo 1.24\n")
	file := writeGo(t, filepath.Join(dir, "p.go"), "package p\n")
	return &unitchecker.Config{ID: "example.com/p", ImportPath: "example.com/p", GoFiles: []string{file},
		GoVersion: unitGoVersion, ModulePath: "example.com/p"}
}

// T4 (spec I2, I4): the linters heph-govet runs for each `default:`, with
// `enable`/`disable` on top, are golangci-lint's GetEnabledLintersMap.
func TestDefaultGroupsAreGolangcis(t *testing.T) {
	unit := inProcessUnit(t)
	defer func(v bool) { contextcheckAllowed = v }(contextcheckAllowed)
	contextcheckAllowed = true // the selection is under test, not D8
	for _, group := range []string{"standard", "all", "fast", "none"} {
		for _, extra := range []string{"", "  enable: [gosec, forbidigo]\n", "  disable: [errcheck, govet]\n"} {
			if group == "none" && strings.Contains(extra, "disable") {
				continue
			}
			name := group + "/" + strings.TrimSpace(strings.SplitN(extra, ":", 2)[0])
			// gocritic registers its checkers globally in its setter, which
			// panics the second time in one process (T2 runs it already), so
			// `all` is compared with gocritic disabled.
			if group == "all" {
				if extra == "" {
					extra = "  disable: [gocritic]\n"
				} else if strings.Contains(extra, "disable") {
					extra = "  disable: [errcheck, govet, gocritic]\n"
				} else {
					extra += "  disable: [gocritic]\n"
				}
			}
			t.Run(name, func(t *testing.T) {
				lc, err := loadYAML(t, "version: \"2\"\nlinters:\n  default: "+group+"\n"+extra)
				if err != nil {
					t.Fatal(err)
				}
				p, err := newPlan(lc, unit, hephOptions{variant: "plain"})
				if group == "none" && extra == "" {
					// golangci-lint refuses to run nothing, and so does heph-govet.
					if err == nil || !strings.Contains(err.Error(), "no linters enabled") {
						t.Fatalf("default: none alone must fail as golangci-lint does, got %v", err)
					}
					return
				}
				if err != nil {
					t.Fatalf("newPlan: %v", err)
				}
				m, err := lintersdb.NewManager(newRecLog("test"), lc.cfg, lintersdb.NewLinterBuilder())
				if err != nil {
					t.Fatal(err)
				}
				enabled, err := m.GetEnabledLintersMap()
				if err != nil {
					t.Fatal(err)
				}
				var want []string
				for n, lcfg := range enabled {
					if _, noop := lcfg.Linter.(linter.Noop); !noop {
						want = append(want, n)
					}
				}
				slices.Sort(want)
				if got := p.linterNames(); !slices.Equal(got, want) {
					t.Errorf("heph-govet runs %q\ngolangci-lint enables %q", got, want)
				}
				if group == "standard" && extra == "" {
					for _, l := range []string{"errcheck", "govet", "ineffassign", "staticcheck", "unused"} {
						if !slices.Contains(want, l) {
							t.Errorf("standard lacks %s (spec A10)", l)
						}
					}
				}
			})
		}
	}
}

// T5 (spec I4): a linter heph-govet will not run is an exit-2 error naming it.
func TestUnrunnableLinterIsAnError(t *testing.T) {
	src := map[string]string{"p.go": "package p\n"}
	for _, c := range []struct {
		name, config, want string
	}{
		{"custom", "version: \"2\"\nlinters:\n  settings:\n    custom:\n      mine:\n        path: x.so\n", "custom linters are not supported (mine)"},
		{"contextcheck", "version: \"2\"\nlinters:\n  default: none\n  enable: [contextcheck]\n", "`contextcheck` is not supported"},
		{"new-from-rev", "version: \"2\"\nissues:\n  new-from-rev: HEAD\n", "`issues.new-from-rev`"},
		{"build-tags", "version: \"2\"\nrun:\n  build-tags: [x]\n", "`run.build-tags`"},
		{"gitroot", "version: \"2\"\nrun:\n  relative-path-mode: gitroot\n", "`run.relative-path-mode`"},
		{"unknown linter", "version: \"2\"\nlinters:\n  enable: [nosuchlinter]\n", "nosuchlinter"},
		{"no version", "linters:\n  enable: [gosec]\n", "version"},
		{"unknown flag", "version: \"2\"\n", "unknown flag -heph-nope"},
	} {
		t.Run(c.name, func(t *testing.T) {
			u := unit{importPath: "example.com/p", module: "example.com/p", files: src, config: cfgBody(c.config)}
			if c.name == "unknown flag" {
				u.args = []string{"-heph-nope=1"}
			}
			r := lintUnit(t, u)
			if r.code != 2 {
				t.Fatalf("exit %d, want 2\nstderr:\n%s", r.code, r.stderr)
			}
			if !strings.Contains(r.stderr, c.want) {
				t.Errorf("stderr does not name %q:\n%s", c.want, r.stderr)
			}
			if r.stdout != "" {
				t.Errorf("a refusal writes no report, got %q", r.stdout)
			}
		})
	}
}

// A8: with no config, heph-govet reads none: a `.golangci.yml` in the cwd or
// in $HOME is never searched for, nor staticcheck's own `staticcheck.conf`
// beside the package (staticcheck's settings are golangci-lint's).
func TestPlantedConfigIsUnread(t *testing.T) {
	// Each planted file is a config golangci-lint refuses (v1): read, it
	// would fail the run.
	planted := "linters:\n  enable-all: true\n"
	// Read, this would turn on ST1000 (the package has no package comment),
	// which golangci-lint's default staticcheck checks leave off.
	stConf := "checks = [\"all\"]\n"
	src := map[string]string{"p.go": "package p\n"}
	root := t.TempDir()
	home := filepath.Join(root, "home")
	env := append(os.Environ(), "HOME="+home, "XDG_CONFIG_HOME="+home)
	r := lintUnitIn(t, root, unit{
		importPath: "example.com/p", module: "example.com/p", files: src,
		extra: map[string]string{
			".golangci.yml": planted, "home/.golangci.yml": planted, "example.com/p/.golangci.yml": planted,
			"staticcheck.conf": stConf, "example.com/p/staticcheck.conf": stConf,
		},
		env: env,
	})
	rep := r.mustReport(t)
	if len(rep.packages) != 0 {
		t.Fatalf("a clean package has no findings, got %v", rep.packages)
	}

	// The control: the same checks set through golangci-lint's settings do
	// report, so the planted staticcheck.conf would have changed the findings.
	ctl := lintUnit(t, unit{importPath: "example.com/p", module: "example.com/p", files: src,
		config: linterConfig("  settings:\n    staticcheck:\n      checks: [\"all\"]\n", "staticcheck"),
	})
	var st1000 bool
	for _, f := range ctl.mustReport(t).all() {
		st1000 = st1000 || strings.HasPrefix(f.Message, "ST1000")
	}
	if !st1000 {
		t.Fatalf("checks [all] must report ST1000 on a package with no comment, or the planted staticcheck.conf proves nothing:\n%s", ctl.stdout)
	}
}

// A10: a repository with no config runs `standard`, errcheck, ineffassign
// and unused included.
func TestNoConfigRunsStandard(t *testing.T) {
	r := lintUnit(t, unit{importPath: "example.com/p", module: "example.com/p", files: map[string]string{
		"p.go": "package p\n\nimport \"os\"\n\nfunc F() {\n\tx := 1\n\tx = 2\n\t_ = x\n\tos.Remove(\"f\")\n}\n\nfunc unusedHelper() {}\n",
	}})
	got := r.mustReport(t).linters()
	for _, want := range []string{"errcheck", "ineffassign", "unused"} {
		if !slices.Contains(got, want) {
			t.Errorf("no-config lint lacks %s; linters with findings: %v\n%s", want, got, r.stdout)
		}
	}
}
