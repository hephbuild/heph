# Go lint

A Go module with a `.golangci.yml` (or `.golangci.yaml`) beside its `go.mod`
gets lint targets for each of its packages:

- `_lint-analyze`, one per unit (the plain package, its test variant and its
  external `_test` package), runs `heph-govet` (`tools/heph-govet`) and writes
  the unit's report;
- `lint-check` (`go_lint_gate`) fails on any finding in the reports
  golangci-lint would keep;
- `lint` (`go_lint_fix`) applies the findings' suggested fixes to the
  workspace;
- `lint-inspect` (`go_lint_inspect`, never listed) explains the package's
  lint: see below.

heph-govet runs golangci-lint v2.14.0's own linters, config loader and result
processors, one package per process, so a package's findings are the ones
`golangci-lint run` reports for it.

One known difference: packages exchange their types through files that hold an
untyped float constant to 512 bits, so a constant expression over another
package's constant that is an integer only in exact arithmetic
(`const N uint = lib.C*25 - 1` with `const C = 0.04`) fails the analysis as
"truncated". Compute it in the constant's own package.

A race build (`race=1`, what `test_race` and `xtest_race` build) has no lint:
golangci-lint lints only the ordinary build, so a lint target addressed with
`race=1` is not found.

Because it links golangci-lint, which is GPL-3.0, heph-govet is licensed
GPL-3.0-only (`tools/heph-govet/LICENSE` and `README.md`); the rest of heph is
not, and runs it as a separate program.

heph-govet is part of the go plugin: its asset `govet`, which heph downloads
when something first lints or formats, and again only once it has changed. In a
release that is one archive for each platform,
`plugin-go-govet_<os>_<arch>.tar.zst`, and what the GPL asks for is in the same
archive as the binary: `LICENSE`, `THIRD_PARTY_NOTICES` (every module it links,
with its license text) and `source.tar.gz` (the source it was built from).

The key of a lint or format target holds the whole archive. So
`tools/heph-govet/package.sh` makes the same bytes of the same source, whatever
the commit, and a heph release that does not change heph-govet lints nothing
again.

To run another one, name a target that builds it in the plugin's `govet` option,
as heph's own repository does with `//tools/heph-govet:build`. A plugin that you
build yourself has no heph-govet until you build that too:
`install-go-plugin` does both, and without it everything but lint and format
works.

## Why a finding was or was not reported

`//pkg:lint-inspect` says what the package's lint does: the config and its
version, each enabled linter with what enabled it (`default: <group>`, or
the `enable` entry at config:line), the issue caps, the exclusions, and the
findings golangci-lint's processors suppressed, counted by reason (`nolint`,
`exclusion_rule`, `exclusion_preset`, `generated`, `path_exclusion`,
`uniq_by_line`) with where each was suppressed. It reads the reports
`lint-check` cached and runs only `heph-govet -explain`, so after a passing
`lint-check` it lints nothing again.

It has two outputs, read with `heph run`'s output flags:

```
heph run //svc/api:lint-inspect --cat-out --output text   # the explanation
heph run //svc/api:lint-inspect --cat-out --output json   # the same, as a document
```

The `json` document (`lint-inspect.json`) is versioned by its `schema` field
and carries the rendering as `text`. A plain `--cat-out` prints both outputs,
the text first. A failing `lint-check` whose reports suppressed anything
ends with the count and the first command above.

## Release notes

### golangci-lint parity (layer 1)

The lint now follows golangci-lint v2.14.0 instead of heph's own analyzer
set. Findings change for every module with a config.

**The config is golangci-lint v2's.**

- The file must declare `version: "2"`. A config without it is refused (exit
  2) with golangci-lint v2's own message for a v1 config, which links its
  migration guide. To convert one, run `golangci-lint migrate` yourself; heph
  does not run or suggest it.
- `linters.default` (`standard`, `all`, `none`, `fast`), `enable`, `disable`,
  `settings`, `exclusions` and `formatters` mean what they mean to
  golangci-lint. A config holding only `version: "2"` runs `standard`, which
  now includes errcheck, ineffassign and unused besides govet and
  staticcheck. `all` runs every linter golangci-lint ships.
- `default: fast` now means golangci-lint's fast set.
- `run.go` is the module's go.mod `toolchain` line when it has one, otherwise
  its `go` directive, unless the config sets it.
- `run.relative-path-mode: gomod` is read as `cfg`, which names the same
  directory since the config sits beside go.mod.
- `issues.max-issues-per-linter` and `issues.max-same-issues` shorten only
  the `lint-check` message ("N more hidden by …"). Every finding still
  fails the check, and the `lint` fixer applies them all.
- `issues.uniq-by-line`, `run.tests` and the exclusion settings are honoured.
  `output.*`, `severity.*`, `run.timeout`, `run.concurrency`,
  `run.issues-exit-code`, `run.allow-parallel-runners`,
  `run.allow-serial-runners`, `run.modules-download-mode`,
  `run.enable-build-vcs` and `issues.whole-files` are accepted and change
  nothing.

**Refused settings.** Each exits 2 with the key, its config line and the way
forward:

- `issues.new`, `issues.new-from-rev`, `issues.new-from-merge-base` and
  `issues.new-from-patch`: a cached per-package result cannot depend on the
  repository's history. Use `//nolint` or `linters.exclusions.rules` for
  known findings.
- `run.build-tags`: declare the tags on the Go targets, which lint each
  package with the tags it is built with.
- `run.relative-path-mode: gitroot` and `wd`: use `cfg` (the default) or
  `gomod`.
- `linters.settings.custom`: only golangci-lint's builtin linters run.
- `issues.fix: true`: `lint-check` never writes to the workspace. Run the
  package's `lint` target instead.
- The `contextcheck` linter: disable it with `linters.disable:
  [contextcheck]`. Across modules heph would report a finding golangci-lint
  does not.

**Linters that need the Go toolchain or files the config names run with
them staged.** When the config enables gomodguard, gomodguard_v2,
gomoddirectives, revive, depguard or gocritic (or `default: all|fast`), the
lint targets get the workspace's Go toolchain and the module's `go.mod`, and
the `go` commands those linters start run offline (`GOPROXY=off`). Files the
config names (gocritic's ruleguard rules, goheader's `template-path`, the
`go.mod` of a gomodguard_v2 local replace) are inputs of the lint targets; a
path outside the workspace is an error. goheader refuses the year templates
(`{{YEAR}}`, `{{MOD-YEAR}}`, `{{YEAR-RANGE}}`, `{{MOD-YEAR-RANGE}}`): their
value would depend on git history.

**Test files are linted.** With `run.tests: true` (the default), a package is
linted with its `_test.go` files, and its external `_test` package is linted
too, as golangci-lint does. A helper used only from tests is no longer
`unused`, and findings in test files fail `lint-check`. `run.tests: false`
lints the package without its tests. `provider_state(test = False)` drops
the test units, so that package is linted without its tests whatever the
config says.

**Failures read as golangci-lint's.** A finding names the golangci-lint
linter that found it, the name `//nolint:` takes: `(gosec)`, not
`(govet: printf)`. An analyzer error fails the analysis (exit 1), with
nothing cached, where golangci-lint drops every finding and exits 3. A
finding golangci-lint would print outside the workspace (`../…`) fails the
analysis too.

**The fixer.** `lint` applies the first suggested fix of every finding of
every enabled linter. A formatter linter (gofmt, gofumpt, gci, …) has every
hunk of a file fixed in one run, as `golangci-lint run --fix` does, while
`lint-check` reports the first one only.

**`format` runs the config's `formatters:`.** `format` and `format-check`
now run golangci-lint's formatters as `golangci-lint fmt` builds them from
the `formatters:` block: gofmt, gofumpt, goimports, swaggo, gci and golines,
in that order, with their `settings` and `exclusions`. gci, golines and
swaggo now take effect. gci's
`localmodule` section is the package's module path, and gofumpt's language
version is go.mod's `toolchain` (else its `go` line), both from the target
rather than the `go` command, which a format target does not stage. With no
formatter enabled, `format` is plain gofmt without simplify, as
`golangci-lint fmt` is; heph used `gofmt -s` before, so enable `gofmt` (whose
`simplify` defaults to true) to keep it. A formatter that fails on a file
fails `format` and `format-check` (exit 2), where `golangci-lint fmt` warns
and exits 0. The message names the formatter and the file, and says to fix
the file (one that does not parse fails every formatter) or to remove that
formatter from `formatters.enable`.

**goimports never adds, removes or names an import.** Enabled under
`formatters:`, it sorts and groups imports in `format` and reports the same
in `lint-check`, with no Go toolchain. golangci-lint's goimports also asks
the `go` command about the module's packages: it adds a missing import,
drops an unused one, and names an import whose package name differs from
its path (`other "example.com/m/weird"`). heph does none of these; the
compiler already rejects a missing or unused import. This holds in every
mode of heph-govet, `lint` and `lint-check` included: the goimports linter
never reports an import it would add, remove or name, so its findings are
exactly what `format` rewrites. swaggo, which runs goimports over the file
after formatting its comments, is held to the same rule. heph-govet checks at startup that its
goimports is format-only and refuses to run (exit 2) if it is not.

**Report v2.** The `_lint-analyze` output is report v2: findings grouped by
package and golangci-lint linter, every path workspace-relative, under a
`heph:meta` record. `lint-check` and `lint` refuse any other version, so a
mismatched heph-govet fails loudly rather than reading wrong.
