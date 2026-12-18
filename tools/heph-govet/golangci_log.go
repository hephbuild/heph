package main

// golangci-lint's two global loggers, and the module gci reads at construction
// (spec A9).
//
// Some linters log through package-level loggers instead of their context's
// (`golinters/internal.LinterLogger`, `goformatters/internal.FormatterLogger`):
// wsl and modernize warn about deprecated settings, godoclint reports a run
// error, gci reports its `go env` lookup, and a dozen constructors call
// `LinterLogger.Fatalf` on a bad setting. heph-govet cannot hand them a recLog,
// so it treats their messages the way golangci-lint does:
//
//   - warnings and run-time errors are printed to stderr and do not fail the run;
//   - a `Fatalf` is golangci-lint's exit 3 (a failed run). It is always a
//     construction-time configuration error, which in heph-govet's contract is
//     exit 2: the hook exits 2 with the message before `Fatalf` reaches its own
//     `os.Exit(3)`.
//
// gci finds the module through `go env GOMOD` and then `./go.mod`. heph-govet
// runs no subprocess (T6), so the first always fails; the module comes from the
// unitchecker cfg instead, written as the `go.mod` of a private directory that
// is the working directory while the linters are built. The `go env` failure
// carries nothing heph does not supply, so it is not printed. Without a module
// path a `localmodule` section fails as golangci-lint fails outside a module.

import (
	"fmt"
	"os"
	"path/filepath"
	"reflect"
	"sync"
	"sync/atomic"
	_ "unsafe" // go:linkname

	"github.com/golangci/golangci-lint/v2/pkg/fsutils"
	"github.com/golangci/golangci-lint/v2/pkg/logutils"
	"github.com/sirupsen/logrus"
)

//go:linkname linterLogger github.com/golangci/golangci-lint/v2/pkg/golinters/internal.LinterLogger
var linterLogger *logutils.StderrLog

//go:linkname formatterLogger github.com/golangci/golangci-lint/v2/pkg/goformatters/internal.FormatterLogger
var formatterLogger *logutils.StderrLog

// buildingLinters is set while lintersdb.NewManager constructs the linters:
// the only time a global logger's error is a Fatalf or gci's `go env` lookup.
var buildingLinters atomic.Bool

var (
	globalLogOnce sync.Once
	globalLogErr  error
)

// globalLogHook turns a construction-time error into exit 2 (LinterLogger) or
// drops it (FormatterLogger); everything else is left to the logger.
type globalLogHook struct{ fatal bool }

func (*globalLogHook) Levels() []logrus.Level {
	return []logrus.Level{logrus.PanicLevel, logrus.FatalLevel, logrus.ErrorLevel}
}

func (h *globalLogHook) Fire(e *logrus.Entry) error {
	if !buildingLinters.Load() {
		return nil
	}
	if h.fatal {
		fmt.Fprintf(os.Stderr, "heph-govet: golangci-lint: %s\n", e.Message)
		os.Exit(2)
	}
	return nil
}

// installGlobalLogHooks hooks both global loggers, once per process.
func installGlobalLogHooks() error {
	globalLogOnce.Do(func() {
		for _, g := range []struct {
			name string
			log  *logutils.StderrLog
			hook *globalLogHook
		}{
			{"golinters/internal.LinterLogger", linterLogger, &globalLogHook{fatal: true}},
			{"goformatters/internal.FormatterLogger", formatterLogger, &globalLogHook{}},
		} {
			if g.log == nil {
				globalLogErr = fmt.Errorf("golangci-lint's %s is not linked: heph-govet's bridge needs updating "+
					"(this is a heph bug)", g.name)
				return
			}
			l, err := fieldOf[*logrus.Logger]("logutils.StderrLog", reflect.ValueOf(g.log).Elem(), "logger")
			if err != nil {
				globalLogErr = err
				return
			}
			l.AddHook(g.hook)
		}
		// FormatterLogger's only error is gci's `go env` lookup: drop it by
		// discarding the logger's error output while the linters are built.
		fl, _ := fieldOf[*logrus.Logger]("logutils.StderrLog", reflect.ValueOf(formatterLogger).Elem(), "logger")
		fl.AddHook(&dropErrors{out: fl.Out, formatter: fl.Formatter})
		fl.Out = discard{}
	})
	return globalLogErr
}

// dropErrors writes FormatterLogger's entries itself, except an error while the
// linters are built (gci's `go env`), which the logger's own output (discarded)
// would have printed.
type dropErrors struct {
	out       interface{ Write([]byte) (int, error) }
	formatter logrus.Formatter
}

func (*dropErrors) Levels() []logrus.Level { return logrus.AllLevels }

func (d *dropErrors) Fire(e *logrus.Entry) error {
	if buildingLinters.Load() && e.Level <= logrus.ErrorLevel {
		return nil
	}
	b, err := d.formatter.Format(e)
	if err != nil {
		return fmt.Errorf("format a golangci-lint log entry: %w", err)
	}
	_, err = d.out.Write(b)
	return err
}

type discard struct{}

func (discard) Write(b []byte) (int, error) { return len(b), nil }

// buildGolangci runs build, which constructs golangci-lint's linters or
// formatters (lintersdb.NewManager, lint.NewRunner's meta-formatter), with the
// global loggers hooked and, when the unit has a module path, a working
// directory whose go.mod names it.
func buildGolangci(modulePath string, build func() error) error {
	if err := installGlobalLogHooks(); err != nil {
		return err
	}
	if modulePath != "" {
		restore, err := inModuleDir(modulePath)
		if err != nil {
			return err
		}
		defer restore()
	}
	buildingLinters.Store(true)
	defer buildingLinters.Store(false)
	return build()
}

// primeGolangciWd makes root golangci-lint's cached working directory
// (fsutils.Getwd, read once per process), without moving heph-govet's own.
// dupl names the other copy of a duplicate relative to it, so the report bytes
// would otherwise depend on where the runner started heph-govet (the go_lint
// driver starts it in the package's directory). Primed with -heph-root, that
// path is workspace-relative like every other report path.
func primeGolangciWd(root string) error {
	wd, err := os.Getwd()
	if err != nil {
		return fmt.Errorf("read the working directory: %w", err)
	}
	if err := os.Chdir(root); err != nil {
		return fmt.Errorf("enter -heph-root: %w", err)
	}
	_, primeErr := fsutils.Getwd()
	if err := os.Chdir(wd); err != nil {
		return fmt.Errorf("return to %s: %w", wd, err)
	}
	if primeErr != nil {
		return fmt.Errorf("golangci-lint's working directory: %w", primeErr)
	}
	return nil
}

// inModuleDir makes a private directory holding `go.mod` for modulePath the
// working directory, and returns what puts the old one back and removes it.
func inModuleDir(modulePath string) (func(), error) {
	wd, err := os.Getwd()
	if err != nil {
		return nil, fmt.Errorf("read the working directory: %w", err)
	}
	dir, err := os.MkdirTemp("", "heph-govet-module")
	if err != nil {
		return nil, fmt.Errorf("make a directory for the module's go.mod: %w", err)
	}
	cleanup := func() { _ = os.RemoveAll(dir) }
	if err := os.WriteFile(filepath.Join(dir, "go.mod"), []byte("module "+modulePath+"\n"), 0o600); err != nil {
		cleanup()
		return nil, fmt.Errorf("write the module's go.mod: %w", err)
	}
	// golangci-lint's working directory must be cached before this chdir:
	// fsutils.Getwd reads it once, and dupl names the other copy relative to
	// it ("duplicate of `pkg/b.go:1-11`"). Cached here, it would be this temp
	// directory, and the report would carry a machine-specific `../` path.
	// primeGolangciWd caches -heph-root at startup; without -heph-root, the
	// config loader caches the cwd it starts in.
	if err := os.Chdir(dir); err != nil {
		cleanup()
		return nil, fmt.Errorf("enter the module's directory: %w", err)
	}
	return func() {
		if err := os.Chdir(wd); err != nil {
			fmt.Fprintf(os.Stderr, "heph-govet: return to %s: %v\n", wd, err)
			os.Exit(2)
		}
		cleanup()
	}, nil
}
