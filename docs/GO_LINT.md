# Go lint

A Go module with a `.golangci.yml` (or `.golangci.yaml`) beside its `go.mod`
gets lint targets for each of its packages:

- `_lint-analyze` runs `heph-govet` (`tools/heph-govet`) and writes a report. There
  is one such target per unit. The units are the plain package, its test variant and
  its external `_test` package.
- `lint-check` (`go_lint_gate`) fails on any finding in the reports that
  golangci-lint would keep.
- `lint` (`go_lint_fix`) applies the suggested fixes of the findings to the
  workspace.
- `lint-inspect` (`go_lint_inspect`, never listed) explains the lint of the package.
  See [below](#why-a-finding-was-or-was-not-reported).

heph-govet runs the linters, the config loader and the result processors of
golangci-lint v2.14.0 itself, one package per process. The findings of a package are
therefore the ones that `golangci-lint run` reports for it.

There is one known difference. Packages exchange their types through files that hold
an untyped float constant to 512 bits. Take a constant expression that uses a constant
of another package and is an integer only in exact arithmetic
(`const N uint = lib.C*25 - 1` with `const C = 0.04`). It fails the analysis as
"truncated". Compute it in the constant's own package.

A race build (`race=1`, what `test_race` and `xtest_race` build) has no lint, because
golangci-lint lints only the ordinary build. A lint target addressed with `race=1` is
not found.

heph-govet links golangci-lint, which is GPL-3.0. It is therefore licensed
GPL-3.0-only (`tools/heph-govet/LICENSE` and `README.md`). The rest of heph is not
under that license, and runs heph-govet as a separate program.

heph-govet is part of the go plugin, as its asset `govet`. heph downloads it when
something first lints or formats, and again only when it has changed. In a release,
the asset is one archive for each platform, `plugin-go-govet_<os>_<arch>.tar.zst`.
The archive holds the binary and what the GPL asks for:

- `LICENSE`;
- `THIRD_PARTY_NOTICES`: every module that it links, with its license text;
- `source.tar.gz`: the source that it was built from.

The key of a lint or format target holds the whole archive.
`tools/heph-govet/package.sh` therefore makes the same bytes from the same source,
whatever the commit. After a heph release that does not change heph-govet, nothing is
linted again.

To run another heph-govet, name a target that builds it in the plugin's `govet`
option. heph's own repository does this with `//tools/heph-govet:build`. A plugin that
you build yourself has no heph-govet until you build that too. `install-go-plugin`
builds both. Without heph-govet, everything except lint and format works.

## Generated files

Which generated files are linted is golangci-lint's rule: by default it leaves
out the findings in a file with a `// Code generated … DO NOT EDIT.` header.
For a generator that writes no header, exclude its files in the config with
`linters.exclusions.paths`, as you would for golangci-lint.

`lint` fixes only the files it reads from the tree. It never writes a file that
another target builds there, as it would go stale.

## Why a finding was or was not reported

`//pkg:lint-inspect` says what the lint of the package does. It shows:

- the config and its version;
- each enabled linter, with what enabled it (`default: <group>`, or the `enable`
  entry at config:line);
- the issue caps;
- the exclusions;
- the findings that golangci-lint's processors suppressed, and where each was
  suppressed. They are counted by reason: `nolint`, `exclusion_rule`,
  `exclusion_preset`, `generated`, `path_exclusion`, `uniq_by_line`.

It reads the reports that `lint-check` cached and runs only `heph-govet -explain`.
After a `lint-check` that passed, it therefore lints nothing again.

It has two outputs. Read them with the output flags of `heph run`:

```
heph run //svc/api:lint-inspect --cat-out --output text   # the explanation
heph run //svc/api:lint-inspect --cat-out --output json   # the same, as a document
```

The `schema` field of the `json` document (`lint-inspect.json`) holds its version, and
the `text` field holds the explanation as text. A plain `--cat-out` prints both
outputs, the text first. When `lint-check` fails and its reports suppressed anything,
its message ends with the count and the first command above.

## Release notes

### `lint` writes no built file into the tree

**Action:** older versions of `lint` wrote the `.go` files that other targets
build into the tree. heph does not remove them: delete them, but keep the files
of `codegen = "copy"` outputs. A leftover that no target builds any more is
treated as your own source.

### golangci-lint parity (layer 1)

The lint follows golangci-lint v2.14.0. Older versions of heph had their own set of
analyzers. When you upgrade from one, findings change for every module with a config.

**The config is golangci-lint v2's.**

- The file must declare `version: "2"`. heph refuses a config without it (exit 2),
  with the message that golangci-lint v2 itself gives for a v1 config. That message
  links to its migration guide. To convert a config, run `golangci-lint migrate`
  yourself. heph does not run or suggest it.
- `linters.default` (`standard`, `all`, `none`, `fast`), `enable`, `disable`,
  `settings`, `exclusions` and `formatters` mean what they mean to golangci-lint.
  - A config that holds only `version: "2"` runs `standard`: errcheck, govet,
    ineffassign, staticcheck and unused. In older versions of heph, `standard` does not
    include errcheck, ineffassign and unused.
  - `all` runs every linter that golangci-lint ships.
  - `default: fast` means golangci-lint's fast set. It had another meaning in older
    versions of heph.
- `run.go` is the `toolchain` line of the module's go.mod if there is one, otherwise
  the `go` directive, unless the config sets it.
- `run.relative-path-mode: gomod` is read as `cfg`. Both name the same directory,
  because the config is beside go.mod.
- `issues.max-issues-per-linter` and `issues.max-same-issues` shorten only the
  message of `lint-check` ("N more hidden by …"). Every finding still fails the
  check, and the `lint` fixer applies them all.
- `issues.uniq-by-line`, `run.tests` and the exclusion settings take effect.
- These settings are accepted and change nothing: `output.*`, `severity.*`,
  `run.timeout`, `run.concurrency`, `run.issues-exit-code`,
  `run.allow-parallel-runners`, `run.allow-serial-runners`,
  `run.modules-download-mode`, `run.enable-build-vcs` and `issues.whole-files`.

**Refused settings.** Each one exits 2. The message gives the key, its line in the
config and what to do:

- `issues.new`, `issues.new-from-rev`, `issues.new-from-merge-base` and
  `issues.new-from-patch`: a cached result of one package cannot depend on the
  history of the repository. Use `//nolint` or `linters.exclusions.rules` for
  known findings.
- `run.build-tags`: declare the tags on the Go targets. heph lints each package with
  the tags that it is built with.
- `run.relative-path-mode: gitroot` and `wd`: use `cfg` (the default) or
  `gomod`.
- `linters.settings.custom`: only golangci-lint's builtin linters run.
- `issues.fix: true`: `lint-check` never writes to the workspace. Run the
  package's `lint` target instead.
- The `contextcheck` linter: disable it with `linters.disable: [contextcheck]`.
  Across modules, heph would report a finding that golangci-lint does not.

**Linters that need the Go toolchain or files the config names run with
them staged.**

- Some linters need the toolchain: gomodguard, gomodguard_v2, gomoddirectives,
  revive, depguard and gocritic. When the config enables one of them (or has
  `default: all|fast`), the lint targets get the workspace's Go toolchain and the
  module's `go.mod`. The `go` commands that those linters start run offline
  (`GOPROXY=off`).
- Files that the config names are inputs of the lint targets. These are gocritic's
  ruleguard rules, goheader's `template-path` and the `go.mod` of a gomodguard_v2
  local replace. A path outside the workspace is an error.
- goheader refuses the year templates (`{{YEAR}}`, `{{MOD-YEAR}}`, `{{YEAR-RANGE}}`,
  `{{MOD-YEAR-RANGE}}`), because their value would depend on the git history.

**Test files are linted.** With `run.tests: true` (the default), a package is linted
with its `_test.go` files. Its external `_test` package is linted too, as
golangci-lint does. A helper that only tests use is therefore not `unused`, and
findings in test files fail `lint-check`. `run.tests: false` lints the package without
its tests. `provider_state(test = False)` drops the test units, so that package is
linted without its tests whatever the config says.

**Failures read as golangci-lint's.** A finding names the golangci-lint linter that
found it. This is the name that `//nolint:` takes: `(gosec)`, not `(govet: printf)`.
An analyzer error fails the analysis (exit 1), and heph caches nothing. golangci-lint
instead drops every finding and exits 3. A finding that golangci-lint would print
outside the workspace (`../…`) fails the analysis too.

**The fixer.** `lint` applies the first suggested fix of every finding of every
enabled linter. For a formatter linter (gofmt, gofumpt, gci, …), one run fixes every
hunk of a file, as `golangci-lint run --fix` does. `lint-check` reports only the first
hunk.

**`format` runs the config's `formatters:`.** `format` and `format-check` run
golangci-lint's formatters as `golangci-lint fmt` builds them from the `formatters:`
block. They run in this order, with their `settings` and `exclusions`: gofmt, gofumpt,
goimports, swaggo, gci and golines. In older versions of heph, `format` fails when the
config enables gci, golines or swaggo.

- gci's `localmodule` section is the module path of the package. gofumpt's language
  version is the `toolchain` line of go.mod, or its `go` line if there is none. Both
  come from the target and not from the `go` command, which a format target does not
  stage.
- With no formatter enabled, `format` is plain gofmt without simplify, as
  `golangci-lint fmt` is. Older versions of heph ran `gofmt -s`. To keep that, enable
  `gofmt`, whose `simplify` defaults to true.
- A formatter that fails on a file fails `format` and `format-check` (exit 2).
  `golangci-lint fmt` instead warns and exits 0. The message names the formatter and
  the file. It says to fix the file, or to remove that formatter from
  `formatters.enable`. A file that does not parse fails every formatter.

**goimports never adds, removes or names an import.** When it is enabled under
`formatters:`, it sorts and groups imports in `format` and reports the same in
`lint-check`, with no Go toolchain. golangci-lint's goimports also asks the `go`
command about the packages of the module. It adds a missing import, drops an unused
one, and names an import whose package name differs from its path
(`other "example.com/m/weird"`). heph does none of these. The compiler already rejects
a missing or unused import.

This holds in every mode of heph-govet, also for `lint` and `lint-check`. The
goimports linter never reports an import that it would add, remove or name, so its
findings are exactly what `format` rewrites. swaggo runs goimports over the file after
it formats the comments, and follows the same rule. At startup, heph-govet checks that
its goimports only formats, and refuses to run (exit 2) if it does not.

**Report v2.** The output of `_lint-analyze` is report v2. It groups the findings by
package and by golangci-lint linter, under a `heph:meta` record. Every path in it is
relative to the workspace. `lint-check` and `lint` refuse any other version. A
heph-govet that does not match therefore causes an error, not a wrong reading.
