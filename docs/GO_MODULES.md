# Fetching Go modules

heph fetches a third-party Go module with `go` itself, in two kinds of target:
`go.download` runs `go mod download`, and `_golist` runs `go list`, which fetches
what it has to read. Both use your normal Go and git setup, and neither needs any
heph configuration.

## Private modules

Set `GOPRIVATE` the way you already do for `go get`. Either of these works:

```bash
export GOPRIVATE=github.com/acme/*
go env -w GOPRIVATE=github.com/acme/*
```

`go` then skips the proxy and the checksum database for those modules and runs
`git` directly. This works with every `gotool`, including a pinned hermetic SDK.

`git` needs the same things it needs outside heph:

- **`git` itself, on `PATH`**, plus `ssh` and any credential helper your git config
  names. heph downloads the Go SDK, but it doesn't provide git.
- **Your git config**, read from `HOME` or `XDG_CONFIG_HOME`, or from
  `GIT_CONFIG_GLOBAL` if it's set. That covers `url.insteadOf` and
  `credential.helper`.
- **Your credentials**, from one of `SSH_AUTH_SOCK`, `GIT_SSH_COMMAND`, `GIT_ASKPASS`
  or a credential helper. `go` turns off git's terminal prompts, so a missing
  credential fails rather than hangs.

If a fetch fails, the target fails and names the package. Run `go list <package>` in
the same shell to reproduce it. A failure isn't cached, so a fixed credential takes
effect on the next run.

Every command that resolves targets needs access, including `heph query`. A build
that imports a private module you can't reach fails rather than leaving the import
out.

## Why a hermetic fetch sees the host's `PATH`

Targets normally don't get the host's directories on `PATH`
([Builtin coreutils](COREUTILS.md)). A module fetch is the exception, because `go`
has to find `git`, and `git` has to find `ssh` and your credential helpers. All of
those vary by machine, so declaring them would mean no setup could be shared.

`go.download` always gets it, and `_golist` gets it whenever it reads modules. It
doesn't apply in two cases:

- **Under a runner**, where the runner's own environment applies.
- **A hermetic listing of the standard library**, which fetches nothing.

`go list` runs no compiler here, so `PATH` can't change what it reports. All it can
change is whether a fetch succeeds, and a failed fetch fails the target.

## Under a runner

The variables below still reach `go` under a runner, but `PATH` doesn't. `git`, `ssh`
and your config have to exist in the runner's environment, and paths such as `HOME`
and `SSH_AUTH_SOCK` have to mean something there. See [Exec runners](EXEC_RUNNERS.md).

## What heph passes to `go`

Only these host variables reach a fetch:

| Purpose | Variables |
|---|---|
| Go | `GOPATH`, `GOPROXY`, `GONOPROXY`, `GOSUMDB`, `GONOSUMDB`, `GOPRIVATE`, `GOINSECURE`, `GOVCS`, `GOAUTH` |
| Config and credentials | `HOME`, `NETRC`, `XDG_CONFIG_HOME`, `GIT_CONFIG_GLOBAL`, `GIT_ASKPASS`, `GIT_SSH`, `GIT_SSH_COMMAND`, `SSH_AUTH_SOCK` |
| Network | `SSL_CERT_FILE`, `SSL_CERT_DIR`, `NIX_SSL_CERT_FILE`, `GIT_SSL_CAINFO`, `HTTP_PROXY`, `HTTPS_PROXY`, `NO_PROXY`, and their lowercase forms |

From your `go env -w` file, heph takes only the Go variables above that say where
modules come from, and an exported variable wins over the file. `go` itself runs
with `GOENV=off`.

`GOFLAGS` is not passed, from the environment or that file, because it can change
what `go list` reports and it isn't part of any cache key. Set build tags in heph
instead of in `GOFLAGS`.

## How the cache treats a private module

None of these variables is part of a cache key. The key names the module and
version, not their content. A public module is checked against the Go checksum
database when it's fetched, but `GOPRIVATE` turns that check off for `go.download`.
That has two consequences:

- **A moved tag keeps serving the old bytes.** heph already has that version cached,
  so publish a new version rather than moving a tag.
- **Git config can change the bytes.** A repository using Git LFS, for example, gives
  real files on a machine with the LFS filter configured and pointer files on one
  without, under the same key. Machines sharing a remote cache need the same setup.

## Cost

A private module is fetched twice on a cold build: `go list` fetches it into your own
module cache, and `go.download` fetches it again into heph's. Warm builds fetch
nothing.

## Folders that heph skips

The Go plugin looks for no packages in a folder that `fs.skip` in `.hephconfig`
names. `//...` finds nothing there, a module there that does not build breaks
nothing, and its `build`, `test`, `lint` and `format` targets are not found, by
exact address either.

An import of a package there from outside goes on working, in a build and in
lint, as far as heph can read the package:

| `fs.skip` entry | Generated package | Checked-in package |
|---|---|---|
| `gen` | can be imported | can be imported |
| `gen/**` | can be imported | cannot: the pattern hides the files too, and the compile fails with `could not import` |

The plugin's own `skip` option is stricter: nothing resolves in the folders it
names, not even for an import.

A Go plugin or a heph from before this ignored `fs.skip` here. If you used a
`build` or `test` target in a skipped folder, take the folder off `fs.skip`.

## Your own toolchain target

The Go toolchain is a **tool**, whichever `gotool` you pick. Every Go consumer
(`go.golist`, `go.compile`, `go.link`, `go.download` and the `std:install`
target) takes it as a read-only tool staged per file, and finds `go` by name among
its outputs; `std:install`'s script runs the `go` on its `PATH`, where the exec
driver puts that same file, ahead of everything else. Nothing is guessed from the
staged layout.

### The contract

A toolchain target has **exactly one output file named `go`**. It has one of two
shapes, and what it declares decides which:

- **Tree**: it declares `support_files`. `go` is at `<GOROOT>/bin/go`, beside
  `<GOROOT>/pkg/tool`, and the support files hold the rest of the GOROOT. GOROOT
  is that directory as staged in the sandbox, worked out from the path. Nothing
  runs.
- **Launcher**: no `support_files`. `go` runs a Go installed elsewhere (a wrapper
  script, a link into `/nix/store`). GOROOT is what that `go` answers to
  `go env GOROOT`, asked once by a **probe target**, and cached on this machine.
  The probe runs with `GOROOT` unset, `GOTOOLCHAIN=local`, `GOWORK=off` and
  `GOENV=off`, in the run's sandbox directory and through the plugin's `runner`
  when one is set, so a `go.mod` with a newer `go` line cannot make it download
  another toolchain.

| `gotool` | Toolchain target | Shape |
|---|---|---|
| `"1.27.4"` (a version) | `//@heph/go/toolchain/1.27.4:go`: downloads and verifies the SDK, cached | tree (`bin/go` and `bin/gofmt`, with `pkg/`, `lib/`, `src/`, `go.env` and `VERSION` as support files) |
| `"host"` | `//@heph/go/toolchain/host:go`: a launcher script naming the host's GOROOT | launcher |
| `"//pkg:go"` | your target, as declared | tree if it declares `support_files`, else launcher |

### Examples

A nix target that exposes `bin/go`: the file, not the store directory.

```python
target(
    name = "go",
    driver = "nix",
    nixpkgs = "github:NixOS/nixpkgs/<pinned commit>",
    packages = ["pkgs.go"],
    programs = ["go"],  # one output, `go`
)
```

A hostbin, which resolves `go` on heph's own `PATH` and is one launcher output
named `go`:

```yaml
options:
  gotool: "//@heph/bin:go"
```

A custom tree: `go` is a tool, the rest of the GOROOT is `support_files`.

```python
target(
    name = "go",
    driver = "bash",
    run = "cp -r $SRC/go out/",
    out = ["go/bin/go"],
    support_files = ["go/pkg/", "go/lib/", "go/src/", "go/go.env", "go/VERSION"],
)
```

A directory in `support_files` ends with `/`; without it the entry is a file,
and a directory there fails the toolchain's build.

```yaml
options:
  gotool: "//tools:go"
```

### Migrating a directory output

A toolchain shipped as **one directory output** stops working: the engine refuses
a tool output that is not one file, and the error says so and points here.
Declare `go` as the output and the rest of the tree as `support_files`.

```python
# before: the whole SDK as one directory
target(name = "go", driver = "bash", run = "…", out = ["go"])

# after: go is the tool, the rest is support_files
target(
    name = "go",
    driver = "bash",
    run = "…",
    out = ["go/bin/go"],
    support_files = ["go/pkg/", "go/lib/", "go/src/", "go/go.env", "go/VERSION"],
)
```

### Host mode

`gotool: "host"` keys every Go target by the host Go: the launcher's bytes name the
GOROOT and `GOVERSION` it probed, so a moved or upgraded Go re-keys the build. Go
installed under your home directory (asdf, mise) puts that path in every key, so
machines with different install paths do not share cache entries.

- **Without a runner** the host toolchain target is never cached. It runs once per
  request, a local `go env` of a few milliseconds that downloads nothing.
- **Under a runner** it is cached, keyed by the runner's fingerprint, and runs only
  when a Go target needs it. It probes through the runner, so it names the
  runner's Go ([Exec runners](EXEC_RUNNERS.md)).

A Go changed inside a runner must move the runner's fingerprint. If the launcher
cached from the old Go meets a different `GOVERSION` on a machine that has to
probe, the probe fails naming the toolchain, the runner, both versions and the fix
(change the runner's fingerprint) rather than building under the wrong key. A
target-mode launcher whose host path is moved to another Go keeps its cached
GOROOT until its bytes or the runner change.

### The environment

`GOFLAGS` is no longer passed through from the host, and every Go invocation heph
makes runs with `GOENV=off`: a `GOFLAGS` in your shell or a `go env -w` file under
`HOME` cannot change an archive built under the same key.

### When it goes wrong

The probe is an ordinary target, `//@heph/go/probe:goroot@tool=<toolchain>,runner=<runner|local>`.
`heph query` does not list it (only the targets that read it name it), but it is
addressable: `heph run` on that address shows the GOROOT and `GOVERSION` a
launcher resolved. It is built only when a Go action actually runs, so a fully
cached build touches neither the probe nor the toolchain. The host toolchain's
launcher records its version on a line `# heph-goversion: <GOVERSION>`.

A contract error names the toolchain address, the shape it was read as, why
("declares `support_files`, so it is read as a GOROOT tree"), and the fix ("drop
`support_files` to make it a launcher, or put `go` at `<GOROOT>/bin/go` beside
`pkg/tool`"). A failed probe names the probe address, the toolchain, the shape,
the runner and `go env`'s stderr.

`std:install` runs the `go` on its `PATH`, which must be the toolchain's own `go`
file. A toolchain with no output named `go` fails there with "no staged go is on
PATH" and the path `PATH` found instead, rather than running a host `go` later on
`PATH`. The same holds for a race build's `cctool`, whose compiler must be an output
named `cc`.

To see which GOROOT a build used and why a probe ran, turn on the toolchain's debug
events:

```sh
HEPH_LOG=info,plugin_go::plugingo::toolchain=debug heph run //app:build
```

`go toolchain resolved` is logged once per toolchain a Go action reads, with the
`toolchain`, its `shape`, the `goroot` and its `source` (`tree`, path arithmetic,
or `probe target`, the probe's record). `go toolchain probe ran` is logged when a probe or the
host toolchain runs, with the `reason` (`probe_cache_miss`, or `per_request_host`
for the uncached host toolchain) and, under `gotool: "host"`, the `regime`. A cached
build logs neither.

Under `gotool: "host"`, a re-keyed build is a changed launcher or probe record: a
moved or upgraded host Go, or a changed runner fingerprint. A target-mode launcher
whose host Go moved keeps its cached GOROOT (see [Host mode](#host-mode)); `heph
run` its probe address to probe it again.

### Upgrading

- **`GOFLAGS` no longer applies**, from the environment or a `go env -w` file, and
  every Go invocation runs with `GOENV=off`. Nothing warns. Set build tags with a
  variant's `tags` instead of `GOFLAGS=-tags=…`; `GOFLAGS=-mod=vendor` has no
  equivalent, since heph fetches modules itself. Other `go env -w` settings stop
  applying too, except the module-source variables listed in
  [What heph passes to `go`](#what-heph-passes-to-go) (`GOPROXY`, `GOPRIVATE`, …),
  which heph still reads from that file for fetches.
- **Hand-written Go action targets** (`target(driver = "go.compile")`, and likewise
  `go.golist`, `go.link`, `go.download`) are not supported with a launcher
  toolchain (`gotool: "host"` or a launcher target): only the targets the Go
  provider generates read the probe, and one that reads none fails saying so.
- **The pinned toolchain's outputs changed.** `//@heph/go/toolchain/<version>:go`
  used to be one directory output. It is now the `go` and `gofmt` output groups
  (`go/bin/go`, `go/bin/gofmt`) plus `support_files` holding the rest of the GOROOT. A
  target that took its directory as a dep must take it as a tool, or name the
  file it needs.
