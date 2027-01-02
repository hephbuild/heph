# Fetching Go modules

heph fetches a third-party Go module with `go` itself, in two kinds of target:

- `go.download` runs `go mod download`.
- `_golist` runs `go list`, which fetches what it has to read.

Both use your normal Go and git setup, and neither needs any heph configuration.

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
  or a credential helper. `go` turns off git's terminal prompts, so with a missing
  credential the fetch fails and does not hang.

If an admin added a CA to your machine, such as for a network that intercepts TLS,
`go` gets heph's CA file in `SSL_CERT_FILE`. `git` does not read that variable. Set
`GIT_SSL_CAINFO` in your shell, or `http.sslCAInfo` in your git config: both reach the
fetch. See [Certificate errors](EXEC_RUNNERS.md#certificate-errors).

If a fetch fails, the target fails and names the package. Run `go list <package>` in
the same shell to reproduce it. heph does not cache a failure, so a fixed credential
takes effect on the next run.

Every command that resolves targets needs access, including `heph query`. A build
that imports a private module that you can't reach fails. It does not leave the
import out.

## Why a hermetic fetch sees the host's `PATH`

Targets normally don't get the host's directories on `PATH`
([Builtin coreutils](COREUTILS.md)). A module fetch is the exception, because `go`
has to find `git`, and `git` has to find `ssh` and your credential helpers. All of
those vary by machine. If targets declared them, no two machines could share a setup.

`go.download` always gets the host's `PATH`, and `_golist` gets it whenever it reads
modules. There are two exceptions:

- **Under a runner**, the runner's own environment applies.
- **A hermetic listing of the standard library** fetches nothing.

`go list` runs no compiler here, so `PATH` can't change what it reports. `PATH` can
change only whether a fetch succeeds, and a failed fetch fails the target.

## Under a runner

Under a runner, the variables below still reach `go`, but `PATH` doesn't. `git`, `ssh`
and your config have to exist in the runner's environment. Paths such as `HOME` and
`SSH_AUTH_SOCK` have to be valid there. See [Exec runners](EXEC_RUNNERS.md).

## What heph passes to `go`

Only these host variables reach a fetch:

| Purpose | Variables |
|---|---|
| Go | `GOPATH`, `GOPROXY`, `GONOPROXY`, `GOSUMDB`, `GONOSUMDB`, `GOPRIVATE`, `GOINSECURE`, `GOVCS`, `GOAUTH` |
| Config and credentials | `HOME`, `NETRC`, `XDG_CONFIG_HOME`, `GIT_CONFIG_GLOBAL`, `GIT_ASKPASS`, `GIT_SSH`, `GIT_SSH_COMMAND`, `SSH_AUTH_SOCK` |
| Network | `SSL_CERT_FILE`, `SSL_CERT_DIR`, `NIX_SSL_CERT_FILE`, `GIT_SSL_CAINFO`, `HTTP_PROXY`, `HTTPS_PROXY`, `NO_PROXY`, and their lowercase forms |

From your `go env -w` file, heph takes only the Go variables above that say where
modules come from. An exported variable takes priority over the file. `go` itself runs
with `GOENV=off`.

heph does not pass `GOFLAGS`, neither from the environment nor from that file. It can
change what `go list` reports, and it isn't part of any cache key. Set build tags in
heph instead of in `GOFLAGS`.

## How the cache treats a private module

None of these variables is part of a cache key. The key names the module and its
version, not their content. `go` checks a public module against the Go checksum
database when it fetches the module, but `GOPRIVATE` turns that check off for
`go.download`. That has two consequences:

- **A moved tag keeps serving the old bytes.** heph already has that version cached,
  so publish a new version instead of moving a tag.
- **Git config can change the bytes.** An example is a repository that uses Git LFS.
  It gives real files on a machine with the LFS filter configured, and pointer files on
  a machine without it, under the same key. Machines that share a remote cache need
  the same setup.

## Cost

A cold build fetches a private module twice. `go list` fetches it into your own module
cache, and `go.download` fetches it again into heph's. Warm builds fetch nothing.

## Folders that heph skips

The Go plugin looks for no packages in a folder that `fs.skip` in `.hephconfig`
names:

- `//...` finds nothing there.
- A module there that does not build breaks nothing.
- The `build`, `test`, `lint` and `format` targets of the folder are not found, not
  even by exact address.

A package outside the folder can still import a package in it, in a build and in lint,
if heph can read the imported package:

| `fs.skip` entry | Generated package | Checked-in package |
|---|---|---|
| `gen` | can be imported | can be imported |
| `gen/**` | can be imported | cannot: the pattern hides the files too, and the compile fails with `could not import` |

The plugin's own `skip` option is stricter: nothing resolves in the folders it
names, not even for an import.

An older version of the Go plugin or of heph ignores `fs.skip` here. If you use a
`build` or `test` target in a skipped folder, remove the folder from `fs.skip`.

## Your own toolchain target

The Go toolchain is a **tool**, whichever `gotool` you pick. Every Go consumer takes
it as a read-only tool, staged per file. The consumers are `go.golist`, `go.compile`,
`go.link`, `go.download` and the `std:install` target. They find `go` by name among
the outputs of the tool. The script of `std:install` runs the `go` on its `PATH`,
where the exec driver puts that same file before everything else. heph guesses nothing
from the staged layout.

### The contract

A toolchain target has **exactly one output file named `go`**. It has one of two
shapes, and what it declares decides which:

- **Tree**: it declares `support_files`. `go` is at `<GOROOT>/bin/go`, beside
  `<GOROOT>/pkg/tool`, and the support files hold the rest of the GOROOT. GOROOT
  is that directory as staged in the sandbox. heph computes it from the path and runs
  nothing.
- **Launcher**: it declares no `support_files`. `go` runs a Go that is installed
  elsewhere (a wrapper script, a link into `/nix/store`). GOROOT is what that `go`
  answers to `go env GOROOT`. A **probe target** asks this once, and the answer is
  cached on this machine.
  - The probe runs with `GOROOT` unset, `GOTOOLCHAIN=local`, `GOWORK=off` and
    `GOENV=off`.
  - It runs in the sandbox directory of the run, and through the plugin's `runner`
    when one is set.
  - A `go.mod` with a newer `go` line therefore cannot make it download another
    toolchain.

| `gotool` | Toolchain target | Shape |
|---|---|---|
| `"1.27.4"` (a version) | `//@heph/go/toolchain/1.27.4:go`: downloads and verifies the SDK, cached | tree (`bin/go` and `bin/gofmt`, with `pkg/`, `lib/`, `src/`, `go.env` and `VERSION` as support files) |
| `"host"` | `//@heph/go/toolchain/host:go`: a launcher script that names the host's GOROOT | launcher |
| `"//pkg:go"` | your target, as declared | tree if it declares `support_files`, else launcher |

### Examples

A nix target that exposes the file `bin/go`, not the store directory:

```python
target(
    name = "go",
    driver = "nix",
    nixpkgs = "github:NixOS/nixpkgs/<pinned commit>",
    packages = ["pkgs.go"],
    programs = ["go"],  # one output, `go`
)
```

A hostbin target. It resolves `go` on heph's own `PATH`, and has one launcher output
named `go`:

```yaml
options:
  gotool: "//@heph/bin:go"
```

A custom tree. `go` is a tool, and the rest of the GOROOT is `support_files`:

```python
target(
    name = "go",
    driver = "bash",
    run = "cp -r $SRC/go out/",
    out = ["go/bin/go"],
    support_files = ["go/pkg/", "go/lib/", "go/src/", "go/go.env", "go/VERSION"],
)
```

A directory in `support_files` ends with `/`. An entry without it is a file, and a
directory at that path fails the build of the toolchain.

```yaml
options:
  gotool: "//tools:go"
```

### Migrating a directory output

A toolchain that is **one directory output** does not work. The engine refuses a tool
output that is not one file, and its error says so and names this section. Declare
`go` as the output and the rest of the tree as `support_files`.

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

With `gotool: "host"`, the key of every Go target depends on the host Go. The bytes of
the launcher name the GOROOT and `GOVERSION` that it probed, so a moved or upgraded Go
changes every key. If Go is installed under your home directory (asdf, mise), that
path is in every key. Machines with different install paths then do not share cache
entries.

- **Without a runner**, the host toolchain target is never cached. It runs once per
  request: a local `go env` of a few milliseconds that downloads nothing.
- **Under a runner**, it is cached, with the runner's fingerprint in its key. It runs
  only when a Go target needs it. It probes through the runner, so it names the
  runner's Go ([Exec runners](EXEC_RUNNERS.md)).

When the Go inside a runner changes, the runner's fingerprint must change too.
Otherwise a machine that has to probe can meet a `GOVERSION` that differs from the one
in the cached launcher. The probe then fails, so that nothing is built under the wrong
key. The error names the toolchain, the runner, both versions and the fix (change the
runner's fingerprint).

A launcher that is your own target (`gotool: "//pkg:go"`) can name a host path that is
moved to another Go. It keeps its cached GOROOT until its bytes or the runner change.

### The environment

heph does not pass `GOFLAGS` from the host, and it runs every Go command with
`GOENV=off`. A `GOFLAGS` in your shell or a `go env -w` file under `HOME` therefore
cannot change an archive built under the same key.

### When it goes wrong

The probe is an ordinary target, `//@heph/go/probe:goroot@tool=<toolchain>,runner=<runner|local>`.
`heph query` does not list it, because only the targets that read it name it. You can
still use its address: `heph run` on it shows the GOROOT and `GOVERSION` that a
launcher resolved. heph builds the probe only when a Go action runs, so a fully cached
build uses neither the probe nor the toolchain. The launcher of the host toolchain
records its version on a line `# heph-goversion: <GOVERSION>`.

A contract error names:

- the address of the toolchain;
- the shape that heph read it as;
- the reason ("declares `support_files`, so it is read as a GOROOT tree");
- the fix ("drop `support_files` to make it a launcher, or put `go` at
  `<GOROOT>/bin/go` beside `pkg/tool`").

A failed probe names the probe address, the toolchain, the shape, the runner and the
stderr of `go env`.

`std:install` runs the `go` on its `PATH`, which must be the toolchain's own `go`
file. A toolchain with no output named `go` fails there with "no staged go is on
PATH" and the path that `PATH` found instead. It does not run a host `go` that comes
later on `PATH`. The same is true for the `cctool` of a race build, whose compiler
must be an output named `cc`.

To see which GOROOT a build used and why a probe ran, turn on the toolchain's debug
events:

```sh
HEPH_LOG=info,plugin_go::plugingo::toolchain=debug heph run //app:build
```

- `go toolchain resolved` is logged once per toolchain that a Go action reads. It has
  the `toolchain`, its `shape`, the `goroot` and its `source`. The `source` is `tree`
  (computed from the path) or `probe target` (the record of the probe).
- `go toolchain probe ran` is logged when a probe or the host toolchain runs. It has
  the `reason`: `probe_cache_miss`, or `per_request_host` for the uncached host
  toolchain. Under `gotool: "host"`, it also has the `regime`.

A cached build logs neither.

Under `gotool: "host"`, a build whose keys changed has a changed launcher or probe
record. The cause is a moved or upgraded host Go, or a changed runner fingerprint. A
launcher that is your own target keeps its cached GOROOT when its host Go moves (see
[Host mode](#host-mode)). To probe it again, `heph run` its probe address.

### Upgrading

- **`GOFLAGS` no longer applies**, neither from the environment nor from a `go env -w`
  file, and every Go command runs with `GOENV=off`. heph gives no warning.
  - Set build tags with a variant's `tags` instead of `GOFLAGS=-tags=…`.
  - `GOFLAGS=-mod=vendor` has no equivalent, because heph fetches modules itself.
  - Other `go env -w` settings no longer apply either. The exceptions are the
    variables that say where modules come from (`GOPROXY`, `GOPRIVATE`, …), listed in
    [What heph passes to `go`](#what-heph-passes-to-go). For fetches, heph still reads
    them from that file.
- **Hand-written Go action targets** (`target(driver = "go.compile")`, and likewise
  `go.golist`, `go.link`, `go.download`) are not supported with a launcher
  toolchain (`gotool: "host"` or a launcher target). Only the targets that the Go
  provider generates read the probe. A target that reads no probe fails, and the error
  says so.
- **The pinned toolchain's outputs changed.** In older versions,
  `//@heph/go/toolchain/<version>:go` is one directory output. In this version it has
  the `go` and `gofmt` output groups (`go/bin/go`, `go/bin/gofmt`), and
  `support_files` that hold the rest of the GOROOT. A target that took the directory
  as a dep must take it as a tool, or name the file that it needs.
