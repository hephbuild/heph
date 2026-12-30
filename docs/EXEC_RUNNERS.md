# Exec runners

An **exec runner** decides *where* a target's command actually runs: on this
host as before, inside a `devenv shell`, inside a container.

Every subprocess heph spawns goes through one seam (`hexecrunner`). A driver no
longer reaches into `hproc::proc_exec` directly — `tests/root/execrunner_gate.rs`
fails the build if one starts to — so a target can be moved into another
environment without every driver growing its own idea of how.

```
target        runner = "//tools/devenv:runner"   ← an ADDRESS
   ↓          a hashed dependency, built before hashin exists
runner.json   { "runner": "wrap", "config": {…} }   ← a NAME
   ↓          registry lookup
runner        the builtin, or whichever plugin registered that name
```

Two identifiers, two jobs. The **address** is what you write; the content of
the target it names is what reaches the cache key — only a target has a
hashout. The **name** inside the file selects code.

A worked example of both, wired together, is `example/execrunner`: a service
whose config is built under a devenv toolchain, packaged into an image, and
checked inside that image.

## Using one

Per target:

```python
target(
    name = "build",
    driver = "bash",
    run = "make",
    out = "out/",
    runner = "//tools/devenv:runner",
)
```

Or for a whole workspace, once, in `.hephconfig2`:

```yaml
plugins:
  - builtin: exec
    options:
      runner: "//tools/devenv:runner"
  - builtin: bash
    options:
      runner: "//tools/devenv:runner"
```

Precedence is target field → driver option → local. `runner = "local"` is the
explicit opt-out, for a package that must escape a workspace-wide default.

A runner is named whole: its config is its whole output, so `//t:r|g` is
refused (at expansion, naming the target, and again by the runner host).

> **A runner target must not inherit the workspace default.** The natural way to
> write one is a `bash` target, which would otherwise become its own runner and
> cycle on the first build. The exec driver excludes the *implicit* default for
> exactly that target. A runner target whose own **dependencies** are also
> exec targets still needs `runner = "local"` on them; without it you get a
> `CycleError`, which is at least diagnosable.

## Writing one

A runner is a target whose single output is a `runner.json`. Any driver can
produce it — a hand-written `text_file` target is a legitimate runner, which is
what keeps this from being a plugin-only feature.

```json
{
  "version": 1,
  "fingerprint": "devenv:9f2c…",
  "runner": "wrap",
  "config": {
    "prefix": ["/nix/store/…/bin/devenv", "shell", "--"],
    "env": { "PATH": "/nix/store/…/bin:…" },
    "runtime_pass_env": ["SSH_AUTH_SOCK"]
  }
}
```

`version` is checked by exact match. `fingerprint` is required — see below, it
is the field the correctness of the whole feature rests on.

### The builtin runners

| name | what it does | needs |
|---|---|---|
| `local` | nothing; spawn here | — |
| `wrap` | static rewrite: argv prefix, environment | just the config |
| `session` | holds an environment open, runs targets inside it | a `launch` argv |

A plugin can also **implement** a runner, registered by name beside these. Two
ways in, for two situations:

- **Name a builtin.** Emit a `runner.json` saying `"runner": "session"` with the
  argv that enters your environment, and the descriptor passing, cancellation,
  signal fidelity and pooling are shared. Right whenever "hold a process open
  inside the environment" describes the job — the devenv plugin works this way.
- **Export a `NamedRunner`.** For a lifecycle a held process does not express.
  The oci plugin does: a container needs a per-exec cwd, and a `session` launch
  argv is fixed when the runner target is built.

A plugin-exported runner is a peer, not a special case — same registry, same
by-name dispatch, same duplicate-name guard.

**Say whether it pins presented credential files.** `ExecRunner` has
`pins_presented_files()`: `false` when the target reads `.heph/auth/<addr>/` as
a directory at the same path, so a refresh-ahead rename reaches it; `true`
when the runner copies the files in or bind-mounts a single file (R-E3 under
"Known gaps"). It **defaults to `true`**: a runner that does not answer is
taken to pin, and a refresh through it is reported
`snapshot_only{runner_pinned}`, never `refreshed`. `local`, `wrap`, `session`
and the oci plugin's `oci` answer `false`. A cdylib runner answers through
`StableRunner::pins_presented_files`, which the SDK's `make_dyn_runner`
forwards from the `ExecRunner` it wraps; the host reads it once, at
registration. The answer is a
property of the code, not of `runner.json`, so it reaches no fingerprint,
hashout or cache key.

A runner implementation may also answer **how a process inside it reaches the
client** (`ExecRunner::host_route`, a `HostRoute`; without one there is no
route): given an endpoint heph serves on
this host for a run's credentials — a listener on this host's loopback
(`ClientEndpoint::Loopback`), or the helper socket a rendering handed the
target (`ClientEndpoint::HelperSocket`: the socket's path and heph's binary,
which the target runs to call back) — it answers `ClientRoute::Direct` (the
process reaches it as it is) or `ClientRoute::Unreachable { reason }`. The
engine asks before the command starts, once per endpoint, only for a run
with such an endpoint and a runner, and refuses the run on the first
unreachable answer (`docs/CREDENTIALS.md`, "Runners"). The question is asked
at run time with the runner's `RunnerCtx` (its config included), so an
answer may depend on the runner's environment; it reaches no fingerprint,
hashout or cache key, and a refused run caches nothing. heph proxies
nothing today: a later answer may name a route heph sets up, and an answer
this heph does not know is taken as unreachable.

| runner | answers |
|---|---|
| `local`, `wrap`, `session` (and so devenv's runner) | direct |
| `oci` (the container runner) | the helper socket: unreachable (neither the socket nor heph's binary is in the container). A loopback listener: direct only when `run_args` give the container the host's network (`--network=host`, `--net host`, …) *and* the daemon runs on this host — `docker info`'s `Name` is this host's name and its `SecurityOptions` have no `name=rootless`; otherwise unreachable, saying which. The daemon is asked once per docker binary for the plugin's life, and only for a host-network container; a failed query is unreachable and not remembered. The query stops with the run, and a daemon that has not answered within 10s is unreachable (`daemon did not answer within 10s`), its client killed |
| a runner that does not answer (the trait's default) | unreachable |

The default is unreachable because a run refused for want of a route says
why, where a run let through to an endpoint it cannot reach fails later
with only the tool's own words ("nothing listening", "no such file"). `wrap`
and `session` answer direct because their argv is opaque to heph: one that
enters a container is a known gap, and its tool still fails with its own
error.

`wrap` config:

- `prefix` — argv prepended to the command. Its head becomes the program.
- `env` — the base environment; a variable the target also sets keeps the
  target's value, as under every runner (`PATH` is composed instead — see
  below). **Hashed**, because it lives in the runner target's output.
- `runtime_pass_env` — host variables pulled through at spawn, by name, under
  the same rule. **Unhashed**, and named to say so. A target with
  `cache.key_on = "inputs"` refuses to run under a runner that has any
  ([CACHE_KEYS.md](CACHE_KEYS.md#what-inputs-refuses)).

There is deliberately no `pass_env` here and no `cwd`. In the exec driver
`pass_env` means *snapshotted at parse and hashed*; a runner config resolves at
run time, so a name list pulled at spawn has `runtime_pass_env` semantics, and
offering it under the other name would read as hashed to anyone who knows this
codebase. Put hashed environment in `env`, baked at runner-build time. `cwd` is
absent because every absolute path the driver computed — tool symlinks, `$OUT`,
`SRC_*` — is relative to the sandbox.

`session` config:

- `launch` — argv that runs a command *inside* the environment. The agent
  invocation is appended to it.
- `cwd` — where to run `launch`. Not where targets run; they get their own
  sandbox. Absolute, or relative to the workspace root (`.` is the root
  itself), which keeps this machine's path out of the file, and so out of every
  consumer's key: the devenv runner writes it so. A relative one that leaves
  the workspace through `..` is refused. Unset means `/`, never the directory
  heph was invoked from.
- `launch_env` — the *launch command's* whole environment, over `env_clear`:
  what `launch` needs to start (`PATH` to find `devenv`, `HOME` for nix's
  settings). **Hashed**, because it lives in the runner target's output.
  Nothing of heph's own environment reaches the launch any other way.
  **A hand-written runner declares at least `PATH`** unless `launch` names an
  absolute program; a bare name with no `PATH` is refused before anything
  runs.

```json
{ "version": 1, "fingerprint": "…", "runner": "session",
  "config": { "launch": ["devenv", "shell", "--"], "cwd": ".",
              "launch_env": { "PATH": "/run/current-system/sw/bin:/usr/bin:/bin",
                              "HOME": "/home/me" } } }
```

`launch_env` is not the targets' environment. The agent is a process the launch put
*inside* the environment, so its own `environ` **is** the environment — a
declared copy would be a second thing to keep in sync with the first. That is
sound for the cache because a consumer names the runner *target*, whose hashout
is one of its hashed inputs: whatever the environment provides is already in
the consumer's cache key by construction.

That argument only holds if the launch starts from what the runner declared.
A launch like `devenv shell --` passes the environment it was started with
through to the agent, so a launch that inherited heph's environment handed
every target whatever the user had exported in the shell that ran heph —
`GOFLAGS`, `CGO_ENABLED` — in no key at all (#580). Hence `env_clear` plus
`launch_env`, and a fixed `cwd` for the same reason. The devenv runner fills
`launch_env` with the same `pass_env` snapshot its fingerprinted capture runs
under, so the session is launched exactly as that capture was.

What stays unhashed is what sits *behind* those strings: the tools in the
directories `PATH` names, and the files under `HOME`. A changed binary behind
an unchanged `PATH` moves no key. That is the same exemption every runner whose
environment names host directories has, `wrap` included.

Note that a variable `launch_env` leaves out is absent from the targets too, not
merely from the launch: a launch that passes its environment through has
nothing to pass. A target that needs a host directory on `PATH` gets it through
the runner, or declares it itself.

## The environment a target actually gets

Every spawn starts from `env_clear`: nothing of heph's own environment reaches a
target unless something below names it. The `exec`/`bash` driver then builds
the target's environment in this order — **a later row replaces an earlier one**
(`crates/plugin-exec`, `run_inner`):

```text
  ┌───┬──────────────────────────┬──────────────────────────────┬─────────┐
  │ # │ source                   │ sets                         │ hashed? │
  ├───┼──────────────────────────┼──────────────────────────────┼─────────┤
  │ 1 │ shell mode only          │ TERM, from heph's own env    │   no    │
  │ 2 │ driver `path:` option    │ PATH   (local spawn only)    │   no    │
  │ 3 │ heph                     │ WORKSPACE_ROOT               │   —     │
  │ 4 │ target `env`             │ anything                     │   yes   │
  │ 5 │ heph                     │ OUT  OUT_*  SRC_*  LIST_*    │   —     │
  │   │                          │ TOOL  TOOL_*   (appended to) │         │
  │ 6 │ `pass_env`               │ host value, read at parse    │   yes   │
  │   │   + producers' hashed `transitive` env                  │         │
  │ 7 │ `runtime_pass_env`       │ host value, read at spawn    │   no    │
  │   │   + producers' unhashed `transitive` pass-through        │         │
  │   │   `"*"` = every host variable, over all of the above     │         │
  │ 8 │ `runtime_env`            │ literal                      │   no    │
  │   │   + producers' unhashed `transitive` values              │         │
  │ 9 │ heph, target with tools  │ TOOL_*_ROOT  HEPH_TOOLS_DIR  │   no    │
  │10 │ scratch declarations     │ its `env` → the slot dir     │   no    │
  │11 │ credentials              │ the presented variables      │   no    │
  └───┴──────────────────────────┴──────────────────────────────┴─────────┘
     row 9 names are refused at parse when set by rows 4, 6, 7 or 8,
     and `"*"` never carries HEPH_TOOLS_DIR; rows 10 and 11 never
     replace: a key set above with a different value is an ERROR
     naming both, not a silent winner
```

So a producer's `transitive` env (rows 6–8) outranks the consumer's own `env`
(row 4), and `runtime_pass_env = ["*"]` outranks every row before it — including
`PATH`, `OUT` and `SRC_*` — but not heph's tool roots after it.

That map is the **target's half**. A runner then lays it over the environment
it runs in, and every runner follows the same rule — **the environment is the
base, the target's half goes on top**:

```text
  ┌──────────────────────────────────────────────┐
  │ the target's half  (rows 1–10 above)         │  ◀── wins a key both set
  ├──────────────────────────────────────────────┤
  │ the environment's half                       │
  │   local     nothing                          │
  │   wrap      config `env`            (hashed) │
  │             config `runtime_pass_env`  (not) │
  │   session   the agent's own environ — what-  │
  │   (devenv,    ever the launch argv put it in │
  │    nix)       (launch: `launch_env`, hashed) │
  │   oci       the image's Config.Env           │
  │             (target's half via docker -e)    │
  ├──────────────────────────────────────────────┤
  │ env_clear                                    │
  └──────────────────────────────────────────────┘
          PATH is not "who wins" — see below
```

A target that declares a variable gets what it declared even when the
environment has an opinion, and so a runner can never replace a credential or
scratch variable behind the collision check rows 10 and 11 perform.

### `PATH`

`PATH` is the exception everywhere, because it is a *list* and several parties
legitimately contribute. It is never "who wins" but an order —
**the first entry that has the binary wins**:

```text
  first ─────────────────────────────────────────────────────────────▶ last

  ┌──────────────┬──────────────┬─────────────────┬───────────────┬──────────────┐
  │ credential   │ the target's │ what the target │ the           │ heph's       │
  │ helper shims │ tools        │ declared        │ environment's │ builtins     │
  │              │ `tools = …`  │ `env`/`pass_env`│ PATH          │ (coreutils   │
  │ docker-      │ sandbox/bin  │ `PATH`, or the  │               │  shim dir)   │
  │ credential-  │              │ driver `path:`  │               │              │
  │ heph         │              │                 │               │              │
  └──────────────┴──────────────┴─────────────────┴───────────────┴──────────────┘
  └──────────── prefix ─────────┘                                 └── suffix ───┘
   leads wherever the target runs                                  fills gaps only
```

Which tiers exist depends on where the target runs:

```text
                 prefix        declared       environment              suffix
                 (creds,tools)                                         (builtins)
  ─────────────  ────────────  ─────────────  ───────────────────────  ──────────
  local          ✓             ✓ + `path:`    — (no host directories)   ✓
  wrap           ✓             ✓              config `env` PATH         ✓
  session        ✓             ✓              the agent's PATH          ✓ (agent
  (devenv, nix)                                                         appends it)
  oci            ✓             ✓              the image's PATH          ✗
```

Tools lead, so a target that declares a tool gets that one even when the
environment ships another by the same name. The builtins trail, so they fill a
gap the environment leaves and never shadow a binary it ships on purpose — a
devenv that pins `sed` keeps its `sed`.

Under `session` the environment's `PATH` lives in the agent, which heph never
sees, so the builtins cannot be placed from the host. They ride to the agent
under `HEPH_RUNNER_PATH_SUFFIX` — a control value the agent strips, like
`HEPH_RUNNER_SOCK` — and the agent appends them after its own `PATH`. Under
`oci` they are absent by design: they are host paths into a host-platform
binary, and a container's filesystem is not this one.

The prefix is composed onto the target's environment **before** the runner is
asked to prepare, not after. A runner may carry that environment out of band —
`oci` turns it into `docker exec -e KEY=VALUE` arguments and hands back the
*docker client's* environment — and a prefix applied afterwards would decorate
the client while the target inside the container got neither its declared tools
nor heph's builtins. It would do so silently, because the container falls back
to the image's own tools: the recipe keeps working, with a different binary than
its cache key names. A runner that replaces `PATH` outright is then responsible
for putting its own environment's back *behind* what it was handed — which is
why the oci runner reads the image's `PATH` from the container config.

The last tier is the opposite of the first. `prefix` is what the *target*
declared, so it leads and wins over everything; `suffix` is what *heph* supplies
— the builtin utilities — so it trails, filling a gap the environment leaves
without ever shadowing a binary that environment deliberately ships. It is
composed into the environment this process spawns, and therefore deliberately
does not reach a runner carrying the environment out of band: those are host
paths, and a container's filesystem is not this one.

What is **not** in there is the host's directories. They are not injected under
a runner — putting them in front of the environment would let a host-installed
tool silently shadow the one the target asked to run beside, inside a cache key
that claims the runner's environment — and, since heph ships its own utilities,
they are not injected for a local spawn either. See `COREUTILS.md`. The driver's
`path:` option names directories back for a workspace that needs them.

## The fingerprint, and why it exists

A consumer's cache key comes from the runner target's **hashout** — the hash of
the `runner.json` bytes. So:

> If those bytes do not move when the environment moves, every consumer keeps
> serving artifacts built in the old environment. Silently, forever, across the
> shared remote cache.

A config that names only a *reference* — `{"root": "/repo", "profile": "ci"}` —
is byte-identical after a `devenv.lock` change. The lockfile moved; the hashout
did not. `fingerprint` is what closes that.

Two rules for anyone writing a runner:

1. **Derive it, never author it.** Hash the resolved environment, not the files
   you asked to read. `devenv.nix` can `import ./nix/rust.nix` or read
   `devenv.local.nix`, and a source-file hash misses exactly the change that
   matters. A hand-written runner with a pasted fingerprint is a
   cache-poisoning foot-gun.
2. **It must be stable across runs.** If one ambient variable leaks into the
   capture, the fingerprint moves on every invocation and *every consumer in the
   workspace full-misses forever*. Nothing errors; the build is just always
   cold, and nobody traces it back here.

For the same reason a runner cannot set `cache.key_on = "inputs"`, nor be a
group with such a target among its members: its consumers would be keyed on
what it is built from, and the fingerprint would reach no key. heph refuses it,
pointing at the consumer's `runner`. A runner *built with* such a target is
fine.

The runner is a **hash dep**: `hashed: true, runtime: false`. Its hashout folds
into `hashin`, nothing about it enters the sandbox, and its own transitive
tools and env do not leak into consumers. Its *address* is deliberately not in
the def hash, following the convention `hash_deps` already set — so two runner
targets emitting identical `runner.json` describe the same environment and
correctly share cache entries.

That input is the only thing that ties a runner to a key, so the engine checks
it at every spawn: a run gets a runner only when its target's def has it as a
hashed input with the origin `Runner`, and only the `runner.json` its key was
made from. A driver that asks for any other runner is refused, builtin or in a
plugin, by an error that names the target, the driver, the runner asked for and
the runners the target declares. The run is found by its own id
(`RunRequest::run_id`), not the request's. Not caught: a driver that starts a
command by itself, outside `hexecrunner`.

## devenv

```python
target(
    name = "runner",
    driver = "devenv.runner",
    mode = "wrap",              # or "session"
    deps = glob("devenv.*"),
)
```

`wrap` captures the environment once, at runner-build time, and emits it as a
literal env map. Targets then spawn locally with that environment: no devenv
process per target, no shell evaluation on the hot path. **Start here.**

`session` holds one `devenv shell` open for the build and runs targets inside
it. Targets get that shell's environment because they are started from inside it
(see above), plus everything the environment *is* beyond its variables: shell
activation with side effects, services devenv starts, state under `.devenv/`. It
earns its cost when what matters is process ancestry rather than `environ` alone.

Both modes resolve the environment to fingerprint it, so `session` pays one
evaluation it would not strictly need in exchange for a fingerprint that
describes the environment rather than the paperwork.

Cached locally, never remotely: the captured environment names this machine's
nix store paths.

Those paths are kept alive. Each run builds one store path whose closure covers
every store path its `runner.json` names, roots it at
`<home>/plugin-state/devenv/gcroots/<addr hash>` (`devenv` is the name that the
plugin has in the workspace), and declares it in `host_paths`, so if a garbage
collection takes it anyway the engine turns the cached runner into
a cache miss and re-runs it rather than serving an environment that points at
deleted paths. Rooting needs `nix` on the runner's `pass_env` PATH whenever its
output names a store path; without one the run fails and writes no
`runner.json`. Runners cached before this declared nothing, so the driver's
format version moved from 3 to 4 with it: each devenv runner re-runs once after
the upgrade. Its `runner.json` bytes are unchanged, so consumers keep their
keys.

The gcroot's lifecycle:

- **One per runner address.** `<addr hash>` is the runner target's address, so
  a workspace has as many gcroots as it has devenv runners that named a store
  path, whatever their history.
- **Replaced on each run**, in place: `nix build --out-link` repoints the link
  at the new root, so the previous root holds until the new one is written,
  and a run whose `nix build` fails leaves it as it was.
- **Not removed by heph.** `heph tool clean` drops cache entries and heph's own
  gc sweeps the cache, `stage/` and `sandbox/`; neither touches
  `<home>/plugin-state/`. A runner that is deleted or renamed leaves its
  gcroot behind.
- **It pins the environment's whole closure** against `nix-collect-garbage`
  for as long as it exists: everything the captured environment names, which
  for a typical devenv shell is the toolchain and its dependencies.

To release them, delete the directory: `rm -rf <home>/plugin-state/devenv/gcroots`
(`<home>` is `.heph/` under the workspace root by default). The next
`nix-collect-garbage` may then collect what they kept, and a cached runner
whose root was collected turns into a miss and re-runs, re-creating its
gcroot.

An older heph kept the gcroots in `<home>/devenv-runner/gcroots`, as this one
does for a devenv plugin that it loads over the older plugin interface. heph
neither moves nor deletes them: they go on pinning the environments they were
made for, and a runner cached back then relies on its old one until it runs
again. `rm -rf <home>/devenv-runner/gcroots` releases them, at the same cost.

## Containers

```python
target(
    name = "runner",
    driver = "oci.runner",
    image = "//svc:load",       # the oci.load that puts the image in the daemon
)
```

`image` is usually the `oci.load` target that puts the image in the daemon.
The runner depends on it and inspects the ref it wrote, so the ref is stated
once, on the load, whether its `tag` is derived or fixed.

`image` may instead be a literal reference (`image = "myimage:dev"`), for an
image put in the daemon from outside the build. The runner then depends on
nothing. `oci.runner` takes no `deps`: an image the build loads is named by its
`oci.load` target.

The target named as `image` must write exactly one file holding one ref.
`oci.load`'s `<name>.ref` is that file. Anything else (no output, two files,
two lines, a ref starting with `-`) fails the runner, naming the target,
before docker is asked about it.

The fingerprint is the image's content digest, resolved from the daemon. A
tag is a moving pointer: retagging `:latest` moves the digest, which re-keys
every consumer. The runner is therefore **never cached**, whichever way
`image` is given. A load with a fixed `tag` writes the same ref whichever
image it loaded, so nothing in the runner's own key moves on a reload, and a
cached runner would keep describing the old image. The cost is one
`docker image inspect` per build, and a build that uses the runner fails when
the daemon is down. Consumers key on `runner.json`'s bytes, which move only
when the digest does, so they stay cache hits until the image changes.

With a fixed `tag`, two builds sharing one daemon can race: another build's
load can retag the image between this build's load and its runner's inspect.
A derived tag (no `tag`, or a repository only) is immune.

The container is launched **by digest**, so the container that runs the build
is the one the fingerprint describes even if the tag moves mid-build.

One container is held open and each target enters it with `docker exec`. The
plugin implements the `oci` runner itself rather than naming `session`, for two
reasons that only a real runner can address: `docker exec -w` carries the
target's own cwd, which a launch argv fixed at runner-build time cannot; and
nothing of heph needs to exist inside the image. The `session` form ran
`heph __runner-agent` in the container, so heph's binary had to be mounted in
and runnable there — which on a macOS host it is not.

A `--shell` enters with `docker exec -it`: the tool gets a terminal the daemon
allocates, typed input reaches it, Ctrl-C reaches it as a byte on that
terminal, and a resize of heph's PTY is forwarded to it by the docker client.
`heph run --raw` of an entrypoint gets the same only when its stdin, stdout and
stderr are all terminals. If any of them is redirected, the tool gets plain
pipes and no stdin, as from `docker exec` without `-it`. A captured run enters
with neither flag, so a tool that changes its output on a terminal sees none.

The workspace root and heph's home are bind-mounted **at the same paths**
inside. This is correctness, not preference: every absolute path the driver
computed is a host path, and a remapped mount would leave targets resolving
paths that do not exist, silently. heph tells the runner both when a target
runs (`RunnerCtx.visible_dirs`). `runner.json` does not name them: its bytes
are in every consumer's key, and would differ between two checkouts. One that
an older heph wrote lists them as `mounts`, and is still read.

## Go

Go targets are generated, not authored, so the knob is the plugin's own option
in the config yaml rather than a field on a target. It sets the environment
every Go **tool** runs in — `go list`, `go tool compile`/`asm`/`pack`, `gofmt`
and `heph-govet`:

```yaml
plugins:
  - path: ~/.heph/plugins/go/heph-go-plugin.json
    options:
      gotool: "1.26.4"
      runner: "//tools/devenv:runner"
```

The plugin's other options sit beside them: `gotool` (the toolchain),
`govet`, `cctool`, `checksums`, `skip`, and `dlv`, the target producing the
delve `test_debug` runs (see [ATTACH.md](ATTACH.md), "delve is a target you
provide"). With `runner` set the debug families do not exist, since an
entrypoint refuses a runner, so `dlv` is unused there.

Unset, or `"local"`, `runner` spawns on the host as before. The runner is a hashed
dependency of every Go target it applies to, so changing the environment re-keys
the whole Go build; its address is not in any def hash, so turning the option on
in a workspace that had none invalidates nothing by itself.

It reaches every Go target, not only the ones with a `go_*` driver. The one
**bash** target left, the std install (`std:install`), invokes `go` just as much;
the thirdparty download and the links are managed drivers, which take the runner
too. A build where only half moved into the environment is not half-right: under
`gotool: "host"` the two halves are different toolchains, and the compiler
rejects the objects outright with `could not import fmt (object is [… go1.26.2 …]
expected [… go1.26.5 …])`.

`gotool` composes with it. `gotool: "host"` means "the `go` this build's
environment provides", and the host toolchain is a target,
`//@heph/go/toolchain/host:go`, whose launcher names the GOROOT and `GOVERSION`
of the `go` found on the *runner's* `PATH`. It probes `go env GOROOT GOVERSION`
through the runner, so under a runner it is the runner's `go`; the launcher's
bytes key every Go target. Without a runner it is heph's own `PATH` and the
toolchain target is never cached, so it runs once per request. **Under a runner
it is cached, keyed by the runner's fingerprint**, and runs only when a Go target
needs it. A Go changed inside a runner must therefore move the runner's
fingerprint: a Go inside the environment the fingerprint covers (devenv's nix
closure, an oci image) does, while one found through a host directory on the
runner's `PATH` does not. A launcher cached from another Go fails the probe on
a `GOVERSION` mismatch, naming the fix. `gotool: "<version>"` and
`gotool: "//pkg:go"` resolve to a staged toolchain inside the sandbox; a launcher
asks its GOROOT of a probe target running through the same runner. See
[Your own toolchain target](GO_MODULES.md#your-own-toolchain-target).

One consequence is worth knowing, because it is invisible otherwise: a host
toolchain normally passes `PATH` through to the sandbox so a non-hermetic `go`
is findable there. Under a runner that is dropped. A target's own environment
wins over the runner's, so passing the host's `PATH` would select the host's
`go` *inside* the named environment. Everything else in that pass-through stays
— it is module-cache and proxy config, which the download target deliberately
shares with the host.

> Before this composed, `gotool: "host"` under a runner resolved `go` from
> heph's `PATH` and then executed that host binary *inside* the runner's
> environment — the host's toolchain under a cache key claiming the
> environment's.

A hand-written target using one of these drivers can name its own `runner`,
which wins over the option — including `runner = "local"` to escape it. There is
no per-package override for *generated* targets: the option is workspace-wide.
Note the consequence — a runner target whose `runner.json` is produced by a Go
build cannot exist under this option, because the Go build would depend on the
runner it produces. That surfaces as a `CycleError` naming both, not as a wrong
answer.

**Tests are deliberately not covered by it.** A test is an exec/bash target, and
building the toolchain somewhere and running the tests there are separate
decisions — a build wants the compiler's environment, a test often wants the
runtime's. Test targets go through the `go` provider state:

```python
provider_state(
    provider = "go",
    test = { "runner": "//tools/devenv:runner" },
)
```

That reaches the generated target as the exec driver's own `runner` field —
which is the argument for `runner` living on that driver rather than being
reinvented per plugin. With the state unset, a test falls back to the
exec/bash driver's own `runner:` option, so a workspace that wants *everything*
in one environment sets it there and needs nothing per package.

## Agent mode, in one picture

```
heph ──fork──▶ __runner-exec ──socket──▶ __runner-agent ──fork──▶ target
                     │          SCM_RIGHTS        │
                     └────── its own fds 0,1,2 ───┘
```

Only something already inside an environment can create a process there, so
heph starts one helper in it (`heph __runner-agent`). But heph then has a
target it did not fork — it cannot `waitpid` it, put it in a process group, or
hand it a pipe or a PTY, and all of heph's output streaming and cancellation
assumes the target is its own child. So heph forks a small client
(`heph __runner-exec`) exactly where it would have forked the target, and the
client hands its already-wired descriptors to the agent.

**Passed, not proxied**: the output bytes never travel through the socket, so
the bounded drain and PTY line discipline are not re-derived on a new
transport, and `--shell` works because the target gets the real PTY slave. From
heph's side an agent-mode target looks like every other target. That illusion
costs one small process per target.

Both subcommands are hidden and internal. Run by hand they fail with a
sentence.

The agent holds heph's stdin as a **keepalive pipe** and exits when it reads
EOF. That is the only teardown that cannot be skipped: the OS closes descriptors
at process exit whether or not any destructor runs, so it covers a panic, a
`process::exit`, and a `SIGKILL`. Its stdout and stderr are piped rather than
inherited, for the same reason in reverse — an agent that co-owned heph's own
descriptors would outlive it and hang anything reading heph's output to EOF.

A runner a plugin exports is shut down on a thread of its own when the engine
ends, beside every other plugin's. heph waits 10 seconds for all of them
together, then warns with the names of those that have not returned and goes on
without them.

Whichever way the agent goes — that EOF, or the `SIGTERM` heph's tidy shutdown
sends its group — it first `SIGKILL`s the process group of every target still in
flight. Each target runs in a session of its own, so nothing aimed at the
agent's group reaches it: before this, a target that ignored its cancel (a hung
`vitest` and its workers) and timed out just before heph exited was left
running, reparented to init, after the build.

## Plugins

A driver in a **cdylib** plugin runs its target under a runner the same way a
builtin does, but the wiring is not the same and the difference is worth
knowing.

A cdylib statically links its own copy of every crate it uses, `hexecrunner`
included, and statics are not shared across a dylib boundary. So the registry
the engine fills with `install_exec_runner_host` is the *binary's*; the
plugin's is empty. So the SDK installs a forwarder there when the plugin is
loaded, which asks heph with the op `run.prepare_exec` of the run it works for.
This is the same shape as the log sink (a cdylib's `tracing` has no subscriber)
and the supervisor (its `proc` tracker is uninstalled) — the third instance of
one problem.

```
plugin driver ──prepare──▶ SDK forwarder ──run.prepare_exec──▶ host registry ──▶ wrap/session
```

The **whole** `prepare` crosses, not just the resolution: resolving builds the
runner target, and a `session` runner holds an environment open. Keeping the
pool on the host is what stops two plugins in one build from opening two
`devenv shell`s for one environment. A plugin sends a spec and gets a spec back.

The program, the arguments and the environment's values cross as `bytes`
(`Command` in `proto/protocol/runner.proto`), because they need not be UTF-8 and
`SpecRewrite` holds `OsString` for that reason.

If heph cannot prepare the command, the run fails rather than running locally —
the same refusal to silently spawn in the wrong environment that applies
everywhere else here.

A plugin can also *be* a runner (`ExecRunner`). Its author has three things to
know:

- `RunnerCtx.visible_dirs` names the directories that the target must see, and
  write to, under the same paths; its sandbox is in one of them. A runner whose
  environment has files of its own, a container for one, mounts them all and
  keeps one environment per set. They are paths of this machine: keep them out
  of the `fingerprint`. The list is empty where heph does not say.
- Start an environment that several targets share in a task of its own
  (`tokio::spawn`), and only wait for it in `prepare`. heph can cancel or drop
  the `prepare` that came first, which ends that call at its next await, and
  the other targets still want the environment.
- Start its process through `hproc`, and end it in `shutdown`, which has 10
  seconds. heph kills what is left after that, but it knows only of processes
  that `hproc` started. Any other one outlives the build.

## Diagnosability

- An unknown runner name is caught at **resolution**, before any consumer
  executes, and lists the registered names.
- A missing or empty `fingerprint` is refused with the reason.
- An unknown `version` is refused by number.
- A runner target producing no `runner.json` (or more than one) names the
  target and says what it produced instead.
- A spawn failure under a runner names the runner and the program that was
  *actually* executed — under a wrapper those differ.

## Known gaps

- **stdout and stderr interleave in chunks.** A target's stdout and stderr
  are two pipes, drained by two threads into one `log.txt` (and one live
  stream). Each stream keeps its own order; their relative order is not kept.
  Two writes made close together on different streams can land in either
  order, so a compiler's `error:` line on stderr may follow the summary it
  printed on stdout, and a bash target's `set -x` trace (stderr) can drift
  from its commands' stdout. The streams are kept apart on purpose: a driver
  that needs them apart gets them apart. A target that needs one exact order
  writes both to one stream (`2>&1`).
- **FUSE.** Runners are untested under `fuse.enabled`; bind-mounting a FUSE
  mount into a container, in particular, is not something to assume works.
  Presented credential files are not under the overlay: they live at the
  plain `.heph/auth` path beside the workspace directory, so a refresh-ahead
  rename is seen there and nothing enters the upper layer.
- **R-E3. A runner that copies the auth directory, or bind-mounts one file,
  pins the old credential file.** heph rewrites a presented credential file
  ahead of its expiry by renaming a new file over it (`docs/CREDENTIALS.md`,
  "Refresh ahead"). A runner that reaches `.heph/auth/<addr>/` as a
  directory at the same path sees the rename. One that copies the directory
  in, or bind-mounts a single file, keeps the inode the run started with: the
  target keeps a snapshot until the token expires. A runner says which it
  does with `ExecRunner::pins_presented_files` (see "Writing one"): through
  one that answers `true`, a rewrite is reported
  `snapshot_only{runner_pinned}` rather than `refreshed` (a
  `credential_refresh` event, and a warning once per credential), and
  `stopped` does not count it. A rename that fails with `EBUSY` marks the
  file `snapshot_only{file_pinned}` (an event and a warning) and stops
  rewriting it. The `oci` runner bind-mounts heph's home, which holds the
  sandbox, as a directory at the same path, and answers `false`.
- **`docker exec` line discipline.** Under `--shell`, and a `--raw` run on a
  terminal, the oci runner enters with `docker exec -it`, so the tool has a
  terminal and a live resize of heph's PTY reaches it: the docker client owns
  the slave, takes the `SIGWINCH`, and forwards the size to the container's
  tty. But that terminal is one the daemon allocated, not heph's slave, so its
  line discipline is docker's default rather than the caller's termios the
  driver copies onto its own PTY: `stty -a` inside the container shows
  docker's settings, not your terminal's.
- **Client startup cost.** Agent mode costs one `execve` of the heph binary per
  target (measured at ~3 ms on darwin/arm64, warm and uncontended). For a
  `go list`-heavy build that is worth measuring before turning it on; the
  captured-env wrap runner has no such cost. The number under `2 × ncpu`
  contention, and the peak RSS of that many concurrent clients, are unmeasured.
- ~~Running a target inside a container is untested.~~ **Closed.** It needed
  heph's binary inside the image, which on a macOS host is the wrong platform;
  `docker exec` needs nothing of heph inside, so
  `oci_runner::a_target_runs_inside_the_container` runs anywhere a daemon does.
- **The devenv suite is opt-in** (`HEPH_E2E_DEVENV=1`), because an environment
  nix has never evaluated costs ~2m40s and CI runners are ephemeral. Run it when
  touching the devenv driver.
