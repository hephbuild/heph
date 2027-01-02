# Exec runners

An **exec runner** decides *where* the command of a target runs: on this host,
inside a `devenv shell`, or inside a container.

Every subprocess that heph spawns goes through one crate, `hexecrunner`. A target
can therefore move into another environment, and no driver needs code of its own
for that. A driver never calls `hproc::proc_exec` directly:
`tests/root/execrunner_gate.rs` fails the build if one does.

```
target        runner = "//tools/devenv:runner"   ← an ADDRESS
   ↓          a hashed dependency, built before hashin exists
runner.json   { "runner": "wrap", "config": {…} }   ← a NAME
   ↓          registry lookup
runner        the builtin, or whichever plugin registered that name
```

The two identifiers do different things:

- You write the **address**. The content of the target that it names reaches the
  cache key, because only a target has a hashout.
- The **name** inside the file selects code.

`example/execrunner` is a complete example that uses both. It is a service whose
config is built under a devenv toolchain, packaged into an image, and checked
inside that image.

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

The target field comes first, then the driver option, then local.
`runner = "local"` is the explicit opt-out, for a package that must not use the
default of the workspace.

You cannot select an output group of a runner target, because the config of a
runner is its whole output. heph refuses `//t:r|g` at expansion, with an error
that names the target. The runner host refuses it again.

> **A runner target must not inherit the workspace default.** The usual way to
> write a runner is a `bash` target. With the default, that target would become
> its own runner, and the first build would find a cycle. The exec driver
> excludes the *implicit* default for exactly that target. If the
> **dependencies** of a runner target are also exec targets, they still need
> `runner = "local"`. Without it you get a `CycleError`.

## Writing one

A runner is a target whose single output is a `runner.json`. Any driver can
produce it, so you do not need a plugin: a hand-written `text_file` target is a
valid runner.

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

heph checks `version` by exact match. `fingerprint` is required. The cache is
correct only if this field is correct (see "The fingerprint, and why it exists").

### A hint for failed targets

A runner knows why commands fail in it, for example because targets get no `HOME`.
The optional field `failure_hint` tells the user:

```json
{ "version": 1, "fingerprint": "…", "runner": "wrap", "config": {},
  "failure_hint": "for a missing tool, add it to packages in tools.nix" }
```

heph shows it on a target whose command failed in this runner: the command exited
with an error, a signal ended it, or its program was not found. It is a hint row in
the text, and an entry of `hints` with the kind `other` in `--json`.

heph does not show it for any other failure:

- The target was cancelled, or ran out of time.
- The runner did not start.
- The command passed, but an output is missing.

The rules for the text:

- It has at most 256 bytes. heph refuses a longer one.
- heph shows it on one line, and escapes control characters.
- It is in the key of each target that uses the runner, as the whole file is. A new
  text builds all of them again.
- An older heph refuses a file that has this field.

### The builtin runners

| name | what it does | needs |
|---|---|---|
| `local` | nothing; spawn here | — |
| `wrap` | static rewrite: argv prefix, environment | just the config |
| `session` | holds an environment open, runs targets inside it | a `launch` argv |

A plugin can also **implement** a runner, which is registered by name beside
these. There are two ways, for two situations:

- **Name a builtin.** Write a `runner.json` that says `"runner": "session"`, with
  the argv that enters your environment. Your runner then shares the code that
  passes descriptors, cancels, delivers signals and pools sessions. Use this when
  the job is to hold a process open inside the environment. The devenv plugin
  works this way.
- **Export an `ExecRunner`**, with `.runner(…)` on the definition of the plugin.
  Use this when a held process does not fit the lifecycle. The oci plugin does
  this: a container needs a cwd for each exec, but the launch argv of a `session`
  is fixed when the runner target is built.

A runner that a plugin exports is equal to a builtin one. It is in the same
registry, heph finds it by name in the same way, and heph refuses a duplicate
name in the same way.

**Say whether it pins presented credential files.** A runner answers this with
`ExecRunner::pins_presented_files()`:

- `false`: the target reads `.heph/auth/<addr>/` as a directory at the same path.
  When heph refreshes a file ahead of its expiry, it renames a new file over the
  old one, and that rename reaches the target.
- `true`: the runner copies the files in, or bind-mounts a single file. See the
  entry about pinned credential files under "Known gaps".

The **default is `true`**: heph takes a runner that does not answer to pin the
files. It reports a refresh through such a runner as
`snapshot_only{runner_pinned}`, never as `refreshed`. `local`, `wrap`, `session`
and the `oci` runner of the oci plugin answer `false`. A runner in a cdylib
implements the same method. The plugin declares the answer once, when heph loads
it (`RunnerDecl` in `proto/protocol/runner.proto`). The answer is a property of
the code, not of `runner.json`, so it reaches no fingerprint, hashout or cache
key.

A runner implementation may also answer **how a process inside it reaches the
client**. It does so with `ExecRunner::host_route`, which returns a `HostRoute`.
Without one there is no route. The question names an endpoint that heph serves on
this host for the credentials of a run:

- `ClientEndpoint::Loopback`: a listener on the loopback of this host.
- `ClientEndpoint::HelperSocket`: the helper socket that a rendering gave the
  target. It holds the path of the socket and heph's binary, which the target
  runs to call back.

The runner answers `ClientRoute::Direct` when the process reaches the endpoint as
it is. Otherwise it answers `ClientRoute::Unreachable { reason }`.

The engine asks before the command starts, once per endpoint, and only for a run
that has such an endpoint and a runner. It refuses the run on the first
unreachable answer (`docs/CREDENTIALS.md`, "Runners"). The engine asks at run
time and passes the `RunnerCtx` of the runner, which includes its config. An
answer may therefore depend on the environment of the runner. It reaches no
fingerprint, hashout or cache key, and a refused run caches nothing.

heph proxies nothing. A later version of heph may add an answer that names a
route that heph sets up. heph takes an answer that it does not know as
unreachable.

| runner | answers |
|---|---|
| `local`, `wrap`, `session` (and so devenv's runner) | direct |
| `oci` (the container runner), the helper socket | unreachable: neither the socket nor heph's binary is in the container |
| `oci`, a loopback listener | direct only when both conditions below hold; otherwise unreachable, with the condition that failed |
| a runner that does not answer (the trait's default) | unreachable |

The `oci` runner answers direct for a loopback listener when:

- `run_args` give the container the host's network (`--network=host`,
  `--net host`, …), *and*
- the daemon runs on this host: the `Name` of `docker info` is the name of this
  host, and its `SecurityOptions` have no `name=rootless`.

The runner asks the daemon once per docker binary for the life of the plugin, and
only for a container on the host's network. If the query fails, the answer is
unreachable, and the runner does not remember it. The query stops with the run. A
daemon that has not answered within 10s is unreachable
(`daemon did not answer within 10s`), and the runner kills the docker client.

The default is unreachable because a refused run says why it has no route. If
heph let the run through, it would fail later, with only the error of the tool
("nothing listening", "no such file").

`wrap` and `session` answer direct because heph cannot tell what their argv does.
An argv that enters a container is a known gap: the tool in it still fails with
its own error.

`wrap` config:

- `prefix`: the argv that goes before the command. Its first item becomes the
  program.
- `env`: the base environment. A variable that the target also sets keeps the
  value of the target, as under every runner. `PATH` is the exception: heph
  composes it (see "`PATH`"). **Hashed**, because it is in the output of the
  runner target.
- `runtime_pass_env`: the names of host variables that heph reads at spawn, under
  the same rule. **Unhashed**, as the name says. A target with
  `cache.key_on = "inputs"` refuses to run under a runner that has any
  ([CACHE_KEYS.md](CACHE_KEYS.md#what-inputs-refuses)).

The `wrap` config has no `pass_env` and no `cwd`, on purpose:

- In the exec driver, `pass_env` means *read at parse and hashed*. heph resolves a
  runner config at run time, so a list of names that it reads at spawn behaves
  like `runtime_pass_env`. Under the name `pass_env`, a reader would think that
  the values are hashed. Put hashed variables in `env`, which is fixed when the
  runner target is built.
- `cwd` is absent because every absolute path that the driver computes (the tool
  symlinks, `$OUT`, `SRC_*`) is relative to the sandbox.

`session` config:

- `launch`: an argv that runs a command *inside* the environment. heph appends
  the command that starts the agent to it.
- `cwd`: where `launch` runs. Targets do not run there, because each has its own
  sandbox.
  - The path is absolute, or relative to the workspace root (`.` is the root
    itself). A relative path keeps the path of this machine out of the file, and
    so out of the key of every consumer. The devenv runner writes a relative path.
  - heph refuses a relative path that leaves the workspace through `..`.
  - Unset means `/`, never the directory where you started heph.
- `launch_env`: the whole environment of the *launch command*, on top of
  `env_clear`. It holds what `launch` needs to start: `PATH` to find `devenv`,
  `HOME` for the settings of nix.
  - **Hashed**, because it is in the output of the runner target.
  - Nothing else of heph's own environment reaches the launch, except the names in
    `launch_pass_env` and the CA variables.
  - **A hand-written runner declares at least `PATH`**, unless `launch` names an
    absolute program. heph refuses a bare name with no `PATH` before anything
    runs.

```json
{ "version": 1, "fingerprint": "…", "runner": "session",
  "config": { "launch": ["devenv", "shell", "--"], "cwd": ".",
              "launch_env": { "PATH": "/run/current-system/sw/bin:/usr/bin:/bin",
                              "HOME": "/home/me" } } }
```

These fields are optional. An empty one is left out of the file:

- `launch_pass_env`: names of host variables that only the launch command gets.
  `launch_env` wins for a name in both. The names are hashed, the values are not.
  - The agent removes each one that still has the host's value, so targets do not
    get it.
  - It cannot remove a value that the environment changed. A `PATH` that starts
    with the environment's folders still has those of the host. `recorded_env`
    finds this.
  - `PATH` here is enough for a `launch` that is a bare name.
- `runtime_pass_env`: names of host variables that targets get, if the environment
  does not set them. No key has the value, also if the environment sets one.
- `recorded_env`: a hash of each variable that the environment must have, and the
  `version` of the rule that made the hashes. See below.
- `drop_env`: names of variables to drop before the comparison. `SHELL` and
  `__CF_USER_TEXT_ENCODING` are always dropped.
- `drop_folders`: folders that differ per machine. A variable whose value names one
  is dropped, and `PATH` loses only those entries. The file holds labels, and each
  machine fills in its own paths:
  - `project`: the workspace root, and the folder that the launch runs in.
  - `heph`: heph's home, which also holds the sandboxes.
  - `home` and `temp`: the user's home folder, and the one for temporary files.
  - `$NAME`: the folder that this variable of the opened environment names.
- `declared_pass_env`: names that `drop_env` and `drop_folders` do not drop. Targets
  get the exact value, also if it names a folder of this machine. `recorded_env` has
  the hash of that value, so it is in the key, and the session check compares it.

An older heph refuses a `runner.json` that has one of these fields. A plugin writes
them only if heph has the protocol feature `runner_json.recorded_env`.

**With `recorded_env`, the session is checked when it opens.** The launch runs in
the real workspace, where a file that the runner target does not declare can
change the environment. The agent drops what differs per machine, hashes the rest,
and compares:

- If the hashes are the same, targets get exactly that environment, plus the
  variables of `runtime_pass_env`.
- If they differ, no target runs. The error lists the names that are extra,
  missing or changed, without values. It is not cached. Declare the file that
  changed the environment, or add the name to `runtime_pass_env`.

The rule is in `crates/execrunner/src/normalize.rs`, for whoever records the
environment. `drop_env`, `drop_folders` and `declared_pass_env` without `recorded_env`
are an error.

**A CA of this machine does not change whether a session opens.** Record the
environment without the CAs of the machine. The launch command gets the bundle (see
[The CAs added to this machine](#the-cas-added-to-this-machine)), and the agent then
treats CAs like this:

- `SSL_CERT_FILE` and the names that the `exec` driver's `caVariables` adds are not
  compared. A value that the environment sets stays, unless `drop_env` has the name.
- Another variable whose whole value is the path of the bundle counts as unset, and
  is not compared either.
- A variable that has the path inside a longer value is dropped. If the environment
  was recorded with that variable, the session is refused. Add the name to
  `drop_env` or to `runtime_pass_env`.

heph sends the values to the agent in a file beside the agent's socket. Only the
user can read the file, and the agent deletes it once it has read it.

`launch_env` is not the environment of the targets. The launch puts the agent
*inside* the environment, so the agent's own `environ` **is** the environment. A
declared copy would have to stay the same as the real one. The cache stays
correct, because a consumer names the runner *target*, and the hashout of that
target is one of the consumer's hashed inputs. The key of the consumer therefore
always covers what the environment provides.

This is true only if the launch starts from what the runner declared. A launch
like `devenv shell --` passes the environment that it starts with to the agent.
If the launch inherited heph's environment, every target would get what the user
exported in the shell that ran heph, such as `GOFLAGS` or `CGO_ENABLED`. None of
that would be in any key (https://github.com/hephbuild/heph/issues/580). This is
why the launch gets `env_clear`, then `launch_env`, and a fixed `cwd`.

The devenv runner puts its `pass_env` into `launch_env`, and only the names of the
host variables that devenv itself needs into `launch_pass_env`. The session starts
as the capture did, and `recorded_env` checks the result.

heph does not hash what those strings point to: the tools in the directories that
`PATH` names, and the files under `HOME`. A changed binary behind an unchanged
`PATH` moves no key. The same is true of every runner whose environment names
host directories, `wrap` included.

A variable that `launch_env` leaves out is absent from the targets too, not only
from the launch. A launch that passes its environment on does not have it. A
target that needs a host directory on `PATH` gets it through the runner, or
declares it itself.

## The environment a target actually gets

Every spawn starts from `env_clear`: nothing of heph's own environment reaches a
target unless something below names it. The `exec`/`bash` driver then builds the
target's environment in this order. **A later row replaces an earlier one**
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

Two results of this order:

- The `transitive` env of a producer (rows 6–8) replaces the consumer's own `env`
  (row 4).
- `runtime_pass_env = ["*"]` replaces every row before it, including `PATH`, `OUT`
  and `SRC_*`. It does not replace heph's tool roots, which come after it.

These variables are the **target's half**. A runner then puts them on top of the
environment that it runs in. Every runner follows the same rule: **the
environment is the base, and the target's half goes on top**:

```text
  ┌──────────────────────────────────────────────┐
  │ the target's half  (rows 1–11 above)         │  ◀── wins a key both set
  ├──────────────────────────────────────────────┤
  │ the environment's half                       │
  │   local     nothing                          │
  │   wrap      config `env`            (hashed) │
  │             config `runtime_pass_env`  (not) │
  │   session   the agent's own environ — what-  │
  │   (devenv,    ever the launch argv put it in │
  │    nix)       (launch: `launch_env`, hashed) │
  │             with `recorded_env`, only what   │
  │               was recorded          (hashed) │
  │             config `runtime_pass_env`  (not) │
  │   oci       the image's Config.Env           │
  │             (target's half via docker -e)    │
  ├──────────────────────────────────────────────┤
  │ env_clear                                    │
  └──────────────────────────────────────────────┘
          PATH is not "who wins" — see below
```

A target that declares a variable gets the value that it declared, even when the
environment also sets it. A runner can therefore never replace a credential or
scratch variable after the collision check of rows 10 and 11.

### The CAs added to this machine

Some networks intercept TLS. A product such as Netskope signs every connection
with a CA of its own, which an admin adds to each machine. A target starts from
an empty environment, so its tools do not learn of that CA and refuse the
connection.

heph solves this for most tools without any setup. It merges three sources into one file, the
bundle, at `<heph home>/machine/<hash>.pem`:

- the CAs added to this machine: on macOS from the trust settings, on Linux from
  the folders where Debian, Fedora, Arch and SUSE keep them;
- the CA file that `SSL_CERT_FILE` names in heph's own environment;
- the public CAs that the system trusts.

For a target with a runner, the bundle also has the CAs that the runner's
environment trusts already.

heph gives each run the path of its bundle as data (`RunRequest::ca_bundle`), and the
driver tells its tools. The driver of a loaded plugin gets the path too, unless the
plugin was built before heph could pass it on, or its host cannot. `heph inspect
network <addr>` then has the state `plugin_cannot_receive`, and an update of the plugin
helps. What a plugin does with the path: [PLUGINS.md](PLUGINS.md#commands-and-the-cas-of-the-machine).

Each `exec` or `bash` target, and each entrypoint, then gets `SSL_CERT_FILE`, which
names the bundle. Most tools read this variable. heph always sets it with the bundle,
without any config. "Which value wins" below has the exceptions.

The commands that heph starts itself get the CAs too:

- the docker CLI and the credential helpers that the [`oci`
  plugin](plugins/oci.md#the-cas-added-to-this-machine) runs;
- the commands of the [`nix` plugin](plugins/nix.md#the-cas-added-to-this-machine);
- the `go` commands of the `go` plugin;
- the commands that sign in or get [a credential](CREDENTIALS.md#the-cas-added-to-this-machine).

A tool that reads another variable needs that variable in `caVariables`, an option of
the `exec` plugin in `.hephconfig`. heph then points it at the bundle too. For example,
some builds of git and Node do not read `SSL_CERT_FILE`, and this covers them:

```yaml
plugins:
  - builtin: exec
    options:
      caVariables:
        - NODE_EXTRA_CA_CERTS
        - GIT_SSL_CAINFO
  - builtin: bash
```

- The list is for all commands: `bash` targets and the commands that heph starts
  itself, such as the launch of a session, use it too. heph refuses the option on
  `bash`. Without an `exec` entry there is only `SSL_CERT_FILE`.
- A name in the list does no harm to a tool that does not need it.
- The list adds to `SSL_CERT_FILE` and cannot remove it.
- As for every plugin, an `exec` entry in a profile replaces the whole entry of the
  base file, and so its list. Repeat the names there.
- Each entry is the exact name of one environment variable. heph refuses any other
  value when it loads the config.
- heph sets no `SSL_CERT_DIR`, because that variable names a folder and the bundle is
  a file. heph refuses it in the list.

A machine with nothing to add sees no change. heph looks once, when the first
command starts. If it cannot find the CAs, it warns, and targets run without the
bundle.

**The key of a target does not depend on this**: not on the CAs, the path, the names in
`caVariables`, or whether there is a bundle. A laptop behind an interceptor and a CI
machine share cache entries. The one exception is a heph that runs inside a runner
(see "Runners" below).

#### `HEPH_ADDED_CAS`

Set this variable in the environment of heph, not on a target.

| Value | Effect |
|---|---|
| not set, or empty | targets get the bundle on a machine that has CAs to add |
| `on` | targets get the bundle also when heph finds nothing to add |
| `off` | targets get no bundle, and heph does not look for CAs |

Any other value is an error.

You need `on` if your system writes added CAs straight into its own bundle, such
as `/etc/ssl/certs/ca-certificates.crt`. heph cannot tell those CAs from the
public ones, so it finds nothing to add.

#### `heph inspect network`

This command shows what heph found on this machine, and what targets get:

- each added CA, by name, and where it comes from. This is a place of the operating
  system, or a file that a variable names;
- the path of the bundle;
- the proxy variables of heph's own environment. The command prints only the
  scheme, host and port of a proxy, never a user name or password. It says so if it
  cannot read a value.

If heph finds nothing to add, the command shows where it looked. `--json` prints the
same facts: see [JSON_OUTPUT.md](JSON_OUTPUT.md#heph-inspect-network).

Without a target, the command loads no plugin. It thus works also when a plugin
cannot be downloaded from this network. With a target, it also reports on the runner
of that target: the CAs that the runner's environment has, that the runner is on
another machine, or that it does not say on which machine it is. The command builds the runner if it needs to, but
never the target. You can also name a runner target itself.

heph does not know whether a target failed because of a certificate, so the failure of a
target never names this command. Use it when the log of the target has a certificate
error: see [Certificate errors](#certificate-errors).

The report says what heph gives a run. The driver decides what to do with it:

- a driver can start no command, or not tell its command about the bundle;
- with `exec` and `bash`, the target or a credential can set the same variables. See
  "Which value wins" below.

To see the variables of an `exec` or `bash` target, run `env` in it. To learn whether
the target accepts a server, use `--check`.

#### Checking one server

`--check <host>` connects to a server and says whether a target accepts its
certificate. The port is 443 unless you give one:

```bash
heph inspect network --check example.com               # as a target without a runner
heph inspect network //pkg:name --check example.com    # as this target
heph inspect network //pkg:runner --check example.com  # as a target in this runner
heph inspect network --check example.com:8443 --json
```

With a target, the driver of the target decides how the check connects:

- **`exec` and `bash`** start a helper of heph exactly as they start the target's
  command: with the same environment, runner, network and CAs. The target's command
  does not run.
- **A driver that connects from heph itself**, such as `http_fetch`, says so. heph then
  connects with the trust and the proxy of its own clients, and the report is about
  "heph". See [heph's own downloads](#hephs-own-downloads).
- **The driver of a loaded plugin** answers for itself. If the plugin was built before
  protocol number 7, heph cannot ask it. The check is then refused.
- **The targets that fetch modules with `go`** start the helper as they start `go`. If
  `go` fetches a module with `git`, the report says nothing about that: `git` can have a
  CA file of its own.
- **Nix, credentials and docker builds** refuse the check, and the report has the reason.

For a runner target, the check connects as a target in that runner would, if the target
sets no variables of its own.

The check builds only the runner. It does not build the target or its deps, and it does
not sign in for a credential. So it does not have everything that the target has:

- The report lists the variables whose value needs a build or a sign-in, after "not
  tested". If one of them is a proxy variable or `SSL_CERT_FILE`, heph could not check.
- The variables and the `PATH` entries that come from the target's deps and tools are
  not there either. The report does not list them.

The check goes through the proxy that the environment names, if that is an `http` proxy.
It completes the TLS handshake, closes the connection and sends no HTTP request to the
server. After 10 seconds without a result it gives up.

Except when heph itself connects, the check trusts the CAs in the file that
`SSL_CERT_FILE` names, and no others. If the target gets no CA file, only the public CAs
count, because many tools have a list of their own. Here, a public CA is one in
Mozilla's list. heph carries this list, so it is the same on every system. A CA that only the system trusts is not public, also
if an admin wrote it straight into the system's own list. A public CA that an admin
added too is still public.

The report shows the certificates that the server sent, and the CA that signed them.
On a network that intercepts TLS, this is the CA of the network. The last lines have
the result. In place of "The target", they have "Targets" without a target, "A target in
this runner" for a runner target, and "heph" if heph itself connected:

| Result | Meaning | What to do |
|---|---|---|
| "The target accepts the certificate" | a tool that reads `SSL_CERT_FILE` can connect. If the target gets no CA file, a public CA signed the certificate | if a tool still fails, see "What is not covered" below |
| "The target does not accept the certificate" | the server answered, but its certificate does not verify. The reason follows | if no CA in the file signed it, compare the name after "signed by" with the added CAs. Ask your admin for a CA that is missing. If heph cannot read the file, correct `SSL_CERT_FILE` |
| "The check got no TLS connection" | the name has no address, nothing answered, or the answer was not TLS | check the name, the port, and whether this network needs a proxy. heph gives targets no proxy variable |
| "The proxy did not open a connection" | the proxy refused, for example because it wants a password | correct the proxy variable of the target or the runner |
| "The target gets no CA file" | `SSL_CERT_FILE` is not set, and the certificate does not verify against the public CAs. The reason follows, for example that no public CA signed it, that it expired, or that this system refuses the CA. Each tool then uses its own list. The report says whether this system trusts the certificate | if the system trusts it but a tool does not, set `HEPH_ADDED_CAS=on`. If `HEPH_ADDED_CAS` is `off`, unset it |
| "heph could not check" | heph does not know whether the target accepts the certificate. The reason follows | see the cases below |

TLS libraries do not agree on two kinds of certificates:

- **The CA file has the CA that signed the certificate, but not the root CA above
  it.** The target accepts the certificate, and the report says that the root is
  missing. Some programs, such as Node and Python before 3.13, accept the certificate
  only if the file has the root too. Add the root to the file for them.
- **The server's own certificate is a CA**, for example one that a server made for
  itself. heph cannot verify such a certificate, so the check does not succeed, also
  if the CA file has it. Some programs accept it. Give the server a certificate that a
  CA signed.

heph cannot check in the way that the target connects if:

- the runner is on another machine, or does not say on which machine it is;
- the runner cannot start heph, or the check does not end there within a minute;
- the driver of the target refuses the check;
- the value of `SSL_CERT_FILE` or of a proxy variable needs a build or a sign-in;
- the file that `SSL_CERT_FILE` names does not exist where the check runs. The check
  does not build what the target depends on;
- the proxy variable names a proxy that is not `http`, or heph cannot read its value.

heph also does not know the result if:

- the CA that seems to have signed the certificate has a kind of key or signature that
  heph cannot verify, for example a P-521 key. The report names the CA. A tool can
  accept the certificate;
- the target gets no CA file, the certificate does not verify against the public CAs,
  and heph cannot read the system's list of CAs or finds no public CA in it. If the
  certificate verifies against the public CAs, the system's list does not matter.

The command exits 0 only for the first result, and 1 for all others. A `<host>` that
is not a name or an address, such as a URL, exits 2.

#### Certificate errors

Use this section when the log of a target has one of these messages, or one like them.
The usual reason is that the tool does not trust the CA that signed the server's
certificate.

| Tool | Message | Variable of its own |
|---|---|---|
| Go | `x509: certificate signed by unknown authority`; on macOS also `x509: "…" certificate is not trusted` | none |
| curl | `SSL certificate problem: unable to get local issuer certificate` | `CURL_CA_BUNDLE` |
| git | `SSL certificate problem: unable to get local issuer certificate` | `GIT_SSL_CAINFO` |
| Node | `UNABLE_TO_VERIFY_LEAF_SIGNATURE`, `SELF_SIGNED_CERT_IN_CHAIN`, `UNABLE_TO_GET_ISSUER_CERT_LOCALLY` | `NODE_EXTRA_CA_CERTS` |
| Python | `CERTIFICATE_VERIFY_FAILED` | `REQUESTS_CA_BUNDLE`, for the `requests` library |
| Nix | `SSL peer certificate or SSH remote key was not OK` | `NIX_SSL_CERT_FILE` |

For `heph does not trust the certificate of …`, which an `http_fetch` prints, see
[heph's own downloads](#hephs-own-downloads).

First, check the server as the target connects to it. Take the host from the message, or
from the URL near it in the log:

```bash
heph inspect network //pkg:name --check example.com
```

Then find the result in the report:

- **The target accepts the certificate, but the tool still fails.** The tool probably
  does not read `SSL_CERT_FILE`. Add the variable of the tool to `caVariables`, as shown in
  [The CAs added to this machine](#the-cas-added-to-this-machine). If the tool reads no
  variable, see [What is not covered](#what-is-not-covered).
- **The target gets no CA file.** The first part of the report says why. For example,
  `HEPH_ADDED_CAS` is `off`, the runner is on another machine or does not say on
  which machine it is, or heph found no added CA.
- **The target does not accept the certificate.** Compare the name after "signed by"
  with the names of the added CAs in the report. If it is not there, this machine lacks
  the CA of the network: ask your admin for it.
- **heph could not check.** The reason follows. If the driver of the target refuses the
  check, run the command without the target. It then checks as a target without a
  runner.

The table in [Checking one server](#checking-one-server) has all results, and what to do
for each.

#### Which value wins

- A value that the target declares in `env` or `runtime_env`, or that a credential
  presents, stays. It stays also if heph's own environment has the same value.
- A target that declares `SSL_CERT_FILE` has chosen its CAs. heph then adds none of
  the variables in `caVariables`.
- An `SSL_CERT_FILE` that a target passes from the host is not a declaration. heph
  points it at the bundle, which has the CAs of the host's file.
- Any other variable that a target passes from the host keeps the host's value, also
  if it is in `caVariables`. The bundle can lack the CAs in its file.
- The bundle replaces what the runner's environment sets.

The commands of a credential have one other rule: an `SSL_CERT_FILE` that `pass_env`
passes from the host counts as chosen by the credential, and stays. See
[CREDENTIALS.md](CREDENTIALS.md#the-cas-added-to-this-machine).

`runtime_pass_env` replaces `env` in the `exec` and `bash` drivers (rows 4 and 7
above). So if a target names `SSL_CERT_FILE` in both, or uses
`runtime_pass_env = ["*"]`, the host's value replaces the declared one, and heph
then points the variable at the bundle. To keep your own file, leave the variable
out of `runtime_pass_env`.

#### heph's own downloads

heph also downloads files itself: for `http_fetch`, the remote caches, the OCI
registries, plugins and credentials. These downloads do not read the bundle. They
trust:

- the system's store;
- the CAs in the file that `SSL_CERT_FILE` names in heph's own environment. The file
  only adds CAs, also on Linux. heph reads no other variable for this.

`HEPH_ADDED_CAS` does not apply to these downloads, and no CA reaches a cache key.

If an `http_fetch` fails because a certificate does not verify, the error has the
`heph inspect network` command to run. The error names the host of the target's URL. If
that server redirects, the certificate can be that of the other server: check that one too.

heph adds no CA that the macOS Keychain denies for TLS ("Never Trust"). It reads the
file once, before its first download. If heph cannot read the file or the settings of
the Keychain, or if that takes longer than 5 seconds, it warns and adds no CA.

#### What is not covered

- Java, which reads a trust store in its own format.
- Programs with a built-in CA list or a pinned certificate.
- Tools that read only a variable that is not in `caVariables`.
- Proxies. heph gives targets no proxy variable: pass `HTTPS_PROXY` yourself.
- What a daemon downloads, such as that of docker or nix. heph gives the CAs only to the
  commands that it starts. The daemon must trust the CA itself: see
  [docker](plugins/oci.md#the-cas-added-to-this-machine) and
  [nix](plugins/nix.md#the-cas-added-to-this-machine).
- The `RUN` steps of a docker build. They have the CAs of their image.
- The credential helpers that docker's own config names (`ambient_credentials`). They
  have only the environment that heph was started with.
- Targets under a runner that is on another machine, or that does not say on which
  machine it is.

For a tool in this list, declare what it needs on the target.

#### Runners

Targets get the bundle without a runner, under `wrap` and `session`, and in the
containers of `oci` (see below). If the runner's own environment names CA files, the
bundle for its targets has those CAs too. The targets of other runners do not get them.

A runner says with `ExecRunner::network` on which machine its commands run:

- **This machine.** Its targets get the bundle. The runner can also give the CAs that
  its environment has of its own, such as those of a container's image. They are then in
  the bundle for its targets, and `heph inspect network <addr>` lists them.
- **Another machine.** Its targets get no bundle, because the file is not there, and
  heph cannot read the CAs of that machine yet.
- **It does not say.** Its targets get no bundle, and heph warns with the reason.

The runner of a loaded plugin can say it too:
[PLUGINS.md](PLUGINS.md#the-machine-of-your-exec-runner).

**A container of `oci`** gets the bundle if it runs for this machine. Both of these
must be true:

- The docker client reaches its daemon over a unix socket. `DOCKER_HOST` names the
  socket, or the docker context does.
- The container can read a file that heph just wrote in its home. heph then deletes
  the file.

A container in a VM on this machine, as with Docker Desktop, OrbStack or Colima,
passes both if it shares heph's home with the VM. With a daemon on another machine,
targets run without the bundle, and heph starts no container there to ask.

One case passes both although the daemon is on another machine: its socket is
forwarded to this machine, and heph's home is on a network folder that both machines
mount at the same path. The targets there then get the bundle of this machine. To
prevent this, give `DOCKER_HOST` the `ssh://` address of the daemon, or keep heph's
home on a local disk.

The bundle then also has the CAs of the container, because it can have some that
this machine does not. heph copies these files with `docker cp`:

- the image's own bundle, from the paths that the Linux distributions use, such as
  `/etc/ssl/certs/ca-certificates.crt`;
- the file that `SSL_CERT_FILE` names in the container's own environment. That is the
  `ENV` of the image and the `-e` of `run_args`. heph replaces the variable, but the
  CAs stay in the bundle.

If this variable names no file, a relative path, or a file that is no list of CAs,
heph warns once with the path, and still replaces the variable. heph reads no other
variable of the container. If your image names a CA file in a variable that is also in
`caVariables`, the bundle can lack the CAs in that file.

The user of the container must be able to read heph's home. If it cannot, its targets
run without the bundle, and heph warns with the reason:

- The container does not see the file that heph wrote: the daemon is on another
  machine, or its VM does not share heph's home.
- The user cannot search heph's home or a folder above it, or cannot read the files
  in it. Open them to other users, or run the container as your own user.

**The launch command of a session gets the bundle too**, so that an environment
tool can download. The bundle replaces a CA file that `launch_env` names, and has
the CAs of that file. The session's targets do not inherit this:

1. heph writes the replaced values into a file beside the agent's socket. Only
   the user can read the file.
2. The agent puts each value back, or removes the variable if it had none. It
   leaves a variable alone if the launch has changed it.
3. Before it opens the socket, the agent tells heph which variables of its
   environment can name a CA file.

If the agent cannot see the bundle at its path, it gives no answer, and the
targets do not get the bundle. On a machine with nothing to add, the launch gets
only `launch_env`.

**A heph that runs inside a runner** gives the CAs of that runner to all of its own
targets, not only to those under a runner. If one of its targets names
`SSL_CERT_FILE` in `pass_env`, the key depends on the machine:

- With added CAs, the key holds the value that the outer heph has.
- With nothing to add, the key holds the value that the runner sets.

If the two values differ, the machines do not share that target's cache entries. The
same is true for a variable that has the bundle's path inside a longer value, such as
`--cacert <path>`: the inner heph does not restore it.

**`runner.json` must not depend on the network.** It is in the key of every target
of the runner. heph refuses a `runner.json` that names a bundle, in its `config` or
its `fingerprint`, and warns once about a `config` that holds a proxy. It looks for
`/machine/<64 hex digits>.pem` anywhere in the text, also in the home of another heph.

A runner target that records its environment must leave these variables out. heph
does not check other files that the target writes, and cannot detect a hash of a
whole environment. In both cases the runner has another key on each machine.

### `PATH`

`PATH` is the exception everywhere, because it is a *list* and several sources
add to it. No source replaces another one. The sources have an order, and **the
first entry that has the binary wins**:

```text
  first ─────────────────────────────────────────────────────────────▶ last

  ┌──────────────┬──────────────┬─────────────────┬───────────────┬──────────────┐
  │ the target's │ credential   │ what the target │ the           │ heph's       │
  │ tools        │ helper shims │ declared        │ environment's │ builtins     │
  │ `tools = …`  │              │ `env`/`pass_env`│ PATH          │ (coreutils   │
  │ sandbox/bin  │ docker-      │ `PATH`, or the  │               │  shim dir)   │
  │              │ credential-  │ driver `path:`  │               │              │
  │              │ heph         │                 │               │              │
  └──────────────┴──────────────┴─────────────────┴───────────────┴──────────────┘
  └──────────── prefix ─────────┘                                 └── suffix ───┘
   leads wherever the target runs                                  fills gaps only
```

Which parts exist depends on where the target runs:

```text
                 prefix        declared       environment              suffix
                 (tools,creds)                                         (builtins)
  ─────────────  ────────────  ─────────────  ───────────────────────  ──────────
  local          ✓             ✓ + `path:`    — (no host directories)   ✓
  wrap           ✓             ✓              config `env` PATH         ✓
  session        ✓             ✓              the agent's PATH          ✓ (agent
  (devenv, nix)                                                         appends it)
  oci            ✓             ✓              the image's PATH          ✗
```

The **prefix** is what the *target* declared, so it comes first. A target that
declares a tool gets that tool, even when the environment has another one of the
same name. A declared tool also wins over a credential helper of the same name.

The **suffix** is what *heph* supplies, the builtin utilities, so it comes last.
A builtin is used only when the environment has no binary of that name. It never
hides one that the environment has: a devenv that pins `sed` keeps its `sed`.

How the builtins reach the target depends on the runner:

- Under `session`, the `PATH` of the environment is in the agent, and heph never
  sees it. heph therefore cannot place the builtins from the host. It sends them
  to the agent in `HEPH_RUNNER_PATH_SUFFIX`, and the agent appends them after its
  own `PATH`. The agent removes this control variable, like `HEPH_RUNNER_SOCK`.
- Under `oci` they are absent, on purpose. heph adds the suffix to the
  environment of the process that it spawns, which here is the docker client.
  The builtins are host paths to a binary for the platform of the host, and a
  container has another filesystem.

heph adds the prefix to the target's environment **before** it asks the runner to
prepare, not after. The reason is that a runner may pass that environment on in
another way. `oci` turns it into `docker exec -e KEY=VALUE` arguments and returns
the environment of the *docker client*. A prefix added afterwards would change
only the client, and the target in the container would not get its declared tools.
Nothing would report this, because the container falls back to the tools of the
image. The recipe would run with another binary than its cache key names.

A runner that replaces `PATH` must therefore put the `PATH` of its own environment
*behind* the one that it was given. This is why the oci runner reads the `PATH` of
the image from the container config.

The directories of the host are **not** on `PATH`:

- Under a runner, a host directory in front of the environment would let a tool
  of the host hide the tool of the environment. Nothing would report this, and
  the cache key would still claim the runner's environment.
- For a local spawn, heph ships its own utilities, so the host's are not needed.
  See `COREUTILS.md`.

A workspace that needs host directories names them in the `path:` option of the
driver.

## The fingerprint, and why it exists

The cache key of a consumer comes from the **hashout** of the runner target, which
is the hash of the `runner.json` bytes. So:

> If those bytes do not change when the environment changes, every consumer keeps
> serving artifacts that were built in the old environment. No error appears, it
> never ends, and it spreads through the shared remote cache.

A config that names only a *reference*, such as
`{"root": "/repo", "profile": "ci"}`, has the same bytes after a change of
`devenv.lock`. The lockfile changed and the hashout did not. `fingerprint`
prevents this.

Two rules for anyone who writes a runner:

1. **Derive the fingerprint, never write it by hand.** Hash the resolved
   environment, not the files that you asked to read. `devenv.nix` can
   `import ./nix/rust.nix` or read `devenv.local.nix`, and a hash of the source
   files misses such a change. A hand-written runner with a pasted fingerprint
   can put wrong artifacts in the cache.
2. **It must be stable across runs.** If one variable of the host gets into the
   capture, the fingerprint changes on every invocation. Then *every consumer in
   the workspace misses the cache on every build, forever*. No error appears. The
   build is always cold, and nothing points to the fingerprint as the cause.

For the same reason, a runner cannot set `cache.key_on = "inputs"`. A runner also
cannot be a group that has such a target among its members. The key of its
consumers would come from what the runner is built from, and the fingerprint would
reach no key. heph refuses it, with an error that points at the `runner` of the
consumer. A runner *built with* such a target is allowed.

The runner is a **hash dep**: `hashed: true, runtime: false`.

- Its hashout goes into `hashin`.
- Nothing of it enters the sandbox.
- Its own transitive tools and env do not reach consumers.
- Its *address* is not in the def hash, on purpose, as for `hash_deps`. Two runner
  targets that write identical `runner.json` files describe the same environment,
  so their consumers correctly share cache entries.

Only that input ties a runner to a key, so the engine checks it at every spawn. A
run gets a runner only when the def of its target has the runner as a hashed input
with the origin `Runner`. It gets only the `runner.json` that its key was made
from. The engine refuses a driver that asks for any other runner, whether the
driver is builtin or in a plugin. The error names the target, the driver, the
runner that the driver asked for, and the runners that the target declares. The
engine finds the run by its own id (`RunRequest::run_id`), not by the id of the
request.

The engine does not catch a driver that starts a command by itself, outside
`hexecrunner`.

## devenv

```python
target(
    name = "runner",
    driver = "devenv.runner",
    mode = "wrap",              # or "session"
    deps = glob("devenv.*"),
)
```

`wrap` captures the environment once, when the runner target is built, and writes
it as a literal env map. Targets then spawn locally with that environment. There is
no devenv process per target, and no target waits for a shell evaluation. **Start
here.**

`session` holds one `devenv shell` open for the build and runs targets inside it.
They also get what the environment has beyond its variables: shell activation with
side effects, services that devenv starts, and state under `.devenv/`. Use it when
targets need to be child processes of the shell, not only to have its `environ`.

Both modes open the environment when the runner target is built, and record it.
`session` needs the record for the key of its targets, and to check the shell that
it opens later.

Both modes run `devenv shell --clean`, so that the variables of your own shell do not
reach the environment. Use devenv 2.0.4 or later: older versions have no such option,
or keep the wrong variables. heph is tested with devenv 2.4. If devenv does not have
the option, the runner target fails and says so.

A target whose command fails in a devenv runner shows how to add a missing tool or
variable (see [A hint for failed targets](#a-hint-for-failed-targets)).

### Which host variables a target gets

None, unless you name them. The runner target has three lists:

| Option | Who gets the variable | Is the value in the key of the targets? | Default |
|---|---|---|---|
| `launch_pass_env` | the `devenv` command only | no | what devenv needs to reach the nix store and the network |
| `pass_env` | the devenv shell and the targets | yes | empty |
| `runtime_pass_env` | the targets, not the shell | no | empty |

```python
target(
    name = "runner",
    driver = "devenv.runner",
    deps = glob("devenv.*"),
    pass_env = ["APP_CHANNEL"],
    runtime_pass_env = ["SSH_AUTH_SOCK"],
)
```

- `launch_pass_env` replaces its default. The default is `HOME`, `USER`, `PATH`,
  `NIX_PATH`, `XDG_CACHE_HOME`, `XDG_CONFIG_HOME`, and the proxy variables
  `HTTPS_PROXY`, `HTTP_PROXY` and `NO_PROXY` in both cases. Repeat in your own list
  the names that devenv needs. Without `PATH`, for example, heph does not find
  `devenv` and `nix`.
- If `devenv.nix` also sets a variable of `runtime_pass_env`, its value is in no
  key either. In `session`, targets get the value of `devenv.nix`. In `wrap`, they
  get the value of the host.
- heph refuses a name that is in both `pass_env` and `runtime_pass_env`.
- heph refuses a name in `pass_env` or `runtime_pass_env` that targets never get from
  the runner, such as `PWD`, `TMPDIR` or `NIX_BUILD_CORES`. The list of what heph
  removes is below. `SHELL` is accepted, and so is a variable that names a folder.
- The runner target warns if `pass_env` has a variable that differs per user, such as
  `HOME`, `USER` or `PATH`, because other users then get no cache hits. Move a name
  that only devenv needs to `launch_pass_env`, and one that targets need to
  `runtime_pass_env`.
- A value in `pass_env` must be UTF-8. In `wrap`, a variable of the devenv shell
  that is not UTF-8 does not reach targets, and the runner target warns about it.
- A target with `cache.key_on = "inputs"` refuses a runner that has a
  `runtime_pass_env`.

So a target does not get `HOME`, `USER`, `SHELL`, your own `PATH`, or the proxy
variables of your shell. What to write instead:

| The target needs | Write |
|---|---|
| a tool from your own `PATH` | the tool in `packages` of `devenv.nix` |
| a variable with a fixed value | `env.NAME = "…"` in `devenv.nix` |
| a home folder, but not yours | `env = {"HOME": "/some/folder"}` on the target |
| your real `HOME`, `USER` or `SHELL` | the name in `runtime_pass_env` |
| the proxy variables of your shell | their names in `runtime_pass_env` |
| a host variable that changes the result | the name in `pass_env` |

One target can also name a variable in its own `pass_env` or `runtime_pass_env`.
The other targets of the runner then do not get it.

heph also removes what belongs to this machine from the environment that devenv
makes:

- a variable whose value names your home folder, the project folder, the workspace or
  the folder for temporary files, such as `DEVENV_ROOT`;
- the entries of `PATH` in those folders;
- `SHELL`, and variables that differ per run, such as `PWD` and `TMPDIR`;
- `out`, `outputs` and `NIX_BUILD_CORES`, which describe the build that nix runs to
  make the shell. `out` differs per project folder, and `NIX_BUILD_CORES` comes from
  the number of CPUs;
- `SHELLOPTS`, the options of the shell, and `shellHook`, its setup script.

heph does not remove a variable that names heph's own home folder, if `homeDir` puts
that folder outside the four above. Do not name that folder in `devenv.nix`, or the
key differs per machine.

The runner target warns about the variables and `PATH` entries that it removes
because of a folder. Two options keep such a variable:

- `pass_env`, if your own environment sets the variable. Targets get the exact value,
  and it is in the key. This has no effect if devenv replaces the value. For example,
  `languages.go` sets `GOPATH` to a folder of the project.
- `runtime_pass_env`, for a value that must not be in the key. In `wrap`, targets get
  the value of the host, and not the one of `devenv.nix`.

Text that `enterShell` or its background jobs print is not a part of the environment.
heph ignores it.

### What moves the key of a target

The key of a target under the runner has the content of `runner.json`. That file is
the same for two users, and for two folders of one project. `HOME`, `USER`, the
values of `launch_pass_env` and the CAs of the machine are not in it.

The key moves in both modes when one of these changes:

- the value of a variable that targets get, except those of `runtime_pass_env`;
- the script that sets up the shell, which nix exports as `shellHook`;
- the names in `runtime_pass_env`.

In `session`, it also moves when one of these changes:

- the path, the content or the executable bit of a file in `deps`, also if only a
  comment changes;
- the command that opens the shell: `profile`, `root`, the names in `pass_env` and
  `launch_pass_env`, or the driver option `bin`.

The reason is that a target of a session can see more than variables. For example,
a line of `enterShell` that writes a file changes no variable.

In `wrap`, an edit of `devenv.nix` that changes none of the above runs the runner
again, but not the targets.

**The key of the runner target itself is different.** It does have the values of
`launch_pass_env`, such as your `HOME` and `PATH`. A new `NIX_PATH`, for example, then
records the environment again. This costs other machines nothing, because heph caches
the runner only locally. If the new `runner.json` has the same bytes, no target runs
again. The value of a CA variable in `launch_pass_env` is not in this key either.

### When a session is refused

The capture runs in a sandbox that has only the files in `deps`. The session opens
in your workspace, where devenv can read other files. heph therefore compares the
two environments. If they differ, no target runs:

```text
the environment that the session opened differs from the one that the runner target recorded, so no target runs in it.
  extra: MY_LOCAL_SETTING
The likely cause is a file that changes the environment but that the runner target does not declare. …
```

The error lists the names of the variables, never their values. The usual cause is
a `devenv.local.nix` that is not in `deps`. There are three ways out:

- Declare the file in `deps`.
- Remove the file.
- Add the name to `runtime_pass_env`, if the variable may differ between machines.
  Targets then get its value, and no key has it.

Another version of devenv can also open a different environment. heph records the
environment again when the path of the `devenv` program changes, with its links
followed. If a new version has the same path, run
`heph run --force <the runner target>`.

### What the key does not cover

- **Files in the home folder.** `devenv` reads the settings of nix there. A tool of
  a target can also find the folder without `HOME`, and read its own settings.
- **Services that the shell starts**, and their state. A target can talk to a
  database that another build changed.
- **Files that the shell writes or reads**, except through `deps`.
- **An undeclared file that changes no variable.** The session check compares
  variables only, and not the script of `enterShell`. For example, a
  `devenv.local.nix` that is not in `deps` can add a line to `enterShell` that writes
  a file. heph then does not refuse the session, and the key does not change.
- **A `devenv.nix` that reads the machine**, for example with `builtins.getEnv`. If
  what it reads ends up in a variable, the key differs per machine. If not, the key
  does not show it.

A target must not depend on these.

### devenv and the CAs of the machine

Nix needs the CAs added to the machine to download on a network that intercepts
TLS. But a machine with such CAs and one without them must have the same key and the
same `runner.json`. So the values of `NIX_SSL_CERT_FILE`, `SSL_CERT_FILE`,
`SSL_CERT_DIR` and `CURL_CA_BUNDLE` are not recorded, and heph runs devenv twice where
there are CAs to pass:

1. **The run that downloads** has the CAs. `NIX_SSL_CERT_FILE` and `SSL_CERT_FILE` name
   the bundle of the run (see [above](#the-cas-added-to-this-machine)). If there is no
   bundle, the four variables have the values of heph's own environment. heph throws
   the captured environment away. If this run fails, the target fails.
2. **The recorded run** has none of the four variables. Nix finds everything in its
   store. Only this environment goes into `runner.json`.

Without a bundle, and with none of the four variables in heph's environment, there is
only the recorded run.

What follows from this:

- **`enterShell` runs twice** on a machine with CAs. The log has the output of both
  runs.
- **A download in `enterShell` can fail in the recorded run**, because that run has no
  CA settings. Skip the download if the first run has already made it, or move it to a
  target. The error says which of the two runs failed.
- **`runner.json` has no CA variables of the host**, so targets do not get them from
  the runner. They get `SSL_CERT_FILE` from heph if there is a bundle. A variable that
  `devenv.nix` itself sets is recorded as before.
- **The launch of a session** gets its CAs from heph, as for every session runner.
  `launch_env` has none of the four variables.
- **One of the four names in `pass_env`** works as if it were in `runtime_pass_env`.
  Targets get the value of the host, which is in no key and not in `runner.json`. The
  recorded run does not have it. A target with `cache.key_on = "inputs"` then refuses
  the runner.
- **A name that you put in `launch_pass_env`** changes nothing. devenv gets the CAs
  without it.

### Upgrading from the older format

An older heph has no check of a recorded environment (the feature
`runner_json.recorded_env`). Under it, the plugin writes the older format and refuses
`launch_pass_env` and `runtime_pass_env`. There, `pass_env` has the default that
`launch_pass_env` has here, and targets get those values.

With the new format, each devenv runner and each target under one runs again once.
Check your runner targets:

| What changes | What to do |
|---|---|
| Targets get no host variable by default. They no longer get your `HOME`, `USER` and `PATH`, or the proxy variables of your shell | Add tools to `packages` in `devenv.nix`. Name a variable that targets need in `runtime_pass_env` (not in the key) or `pass_env` (in the key) |
| `pass_env` has a new meaning: the shell and the targets get the variable, and its value is in the key | Move names that only devenv needs to `launch_pass_env`. That list replaces its default, so repeat the other names that devenv needs |
| devenv must have `devenv shell --clean` | Use devenv 2.0.4 or later |
| heph refuses a session that differs from the recorded environment | Declare the file in `deps`, remove it, or name the variable in `runtime_pass_env` |
| On macOS, targets of any `session` runner no longer get `__CF_USER_TEXT_ENCODING` | Nothing. It holds the id and language of the user |

heph still accepts an old `pass_env`, but puts its values in keys. For example, an old
`pass_env = ["NIX_PATH"]` puts the value of `NIX_PATH` in the key of each target under
the runner. Two machines with different values then share no results. Write
`launch_pass_env` instead, with the other names that devenv needs.

### Store paths and gcroots

heph caches a devenv runner locally, never remotely, because the captured
environment names the nix store paths of this machine. The targets under it use the
remote cache as usual.

heph keeps the store paths that `runner.json` names alive. Each run does three things:

1. It builds one store path whose closure covers every store path that its
   `runner.json` names.
2. It makes that path a gcroot at `<home>/plugin-state/devenv/gcroots/<addr hash>`.
   `devenv` is the name that the plugin has in the workspace.
3. It declares that path in `host_paths`. If a garbage collection takes the path
   anyway, the engine turns the cached runner into a cache miss and runs it again.
   Otherwise heph would serve an environment that points at deleted paths.

Making the gcroot needs `nix` on the `PATH` that the `devenv` command gets, whenever
the output of the runner names a store path. Without `nix`, the run fails and
writes no `runner.json`.

The lifecycle of the gcroot:

- **One per runner address.** `<addr hash>` is the hash of the address of the
  runner target. A workspace has as many gcroots as it has devenv runners that
  named a store path, whatever their history.
- **Replaced on each run**, in place: `nix build --out-link` points the link at
  the new root. The previous root holds until the new one is written. A run whose
  `nix build` fails leaves it as it was.
- **Not removed by heph.** `heph tool clean` drops cache entries, and heph's own
  gc sweeps the cache, `stage/` and `sandbox/`. Neither touches
  `<home>/plugin-state/`. A runner that is deleted or renamed leaves its gcroot
  behind.
- **It pins the whole closure of the environment** against `nix-collect-garbage`
  for as long as it exists. That is everything the captured environment names. For
  a typical devenv shell, it is the toolchain and its dependencies.

To release the gcroots, delete the directory:
`rm -rf <home>/plugin-state/devenv/gcroots` (`<home>` is `.heph/` under the
workspace root by default). The next `nix-collect-garbage` may then collect what
they kept. A cached runner whose root was collected becomes a miss, runs again,
and makes its gcroot again.

An older heph kept the gcroots in `<home>/devenv-runner/gcroots`. heph neither
moves nor deletes these gcroots, so they still pin the environments that they were
made for. A runner that an older heph cached relies on its old
gcroot until it runs again. `rm -rf <home>/devenv-runner/gcroots` releases them, at
the same cost.

## Containers

```python
target(
    name = "runner",
    driver = "oci.runner",
    image = "//svc:load",       # the oci.load that puts the image in the daemon
)
```

`image` is usually the `oci.load` target that puts the image in the daemon.
The runner depends on it and inspects the ref that it wrote. You therefore state
the ref once, on the load, whether its `tag` is derived or fixed.

`image` may instead be a literal reference (`image = "myimage:dev"`), for an
image that something outside the build put in the daemon. The runner then depends
on nothing. `oci.runner` takes no `deps`: to use an image that the build loads,
name its `oci.load` target.

The target named as `image` must write exactly one file that holds one ref.
`oci.load`'s `<name>.ref` is that file. Anything else (no output, two files, two
lines, a ref that starts with `-`) fails the runner. The error names the target,
and the runner does not ask docker about it.

The fingerprint is the content digest of the image, resolved from the daemon. A
tag can move: when `:latest` gets another image, the digest changes, and so does
the key of every consumer. The runner is therefore **never cached**, whichever way
you give `image`:

- A load with a fixed `tag` writes the same ref whichever image it loaded. Nothing
  in the runner's own key moves on a reload, so a cached runner would still
  describe the old image.
- The cost is one `docker image inspect` per build. A build that uses the runner
  fails when the daemon is down.
- The key of a consumer holds the bytes of `runner.json`, which change only when
  the digest does. Consumers therefore stay cache hits until the image changes.

With a fixed `tag`, two builds that share one daemon can race. The load of another
build can retag the image between the load of this build and the inspect of its
runner. A derived tag (no `tag`, or a repository only) does not have this problem.

heph launches the container **by digest**. The container that runs the build is
therefore the one that the fingerprint describes, even if the tag moves during the
build.

The runner holds one container open, and each target enters it with `docker exec`.
The plugin implements the `oci` runner itself and does not name `session`, for two
reasons:

- `docker exec -w` passes the target's own cwd. A launch argv cannot, because it is
  fixed when the runner target is built.
- Nothing of heph needs to exist inside the image. `session` would run
  `heph __runner-agent` in the container, so heph's binary would have to be mounted
  and able to run there. The binary of a macOS host cannot.

A `--shell` enters with `docker exec -it`:

- The tool gets a terminal that the daemon allocates.
- Typed input reaches the tool, and Ctrl-C reaches it as a byte on that terminal.
- The docker client forwards a resize of heph's PTY to it.

`heph run --raw` of an entrypoint gets the same only when its stdin, stdout and
stderr are all terminals. If any of them is redirected, the tool gets plain pipes
and no stdin, as from `docker exec` without `-it`. A captured run enters with
neither flag, so a tool that changes its output on a terminal sees none.

The runner bind-mounts the workspace root and heph's home **at the same paths** in
the container. Targets need this: every absolute path that the driver computes is a
host path. With other mount paths, targets would use paths that do not exist, and
nothing would report it. heph tells the runner both directories when a target runs
(`RunnerCtx.visible_dirs`). `runner.json` does not name them, because its bytes are
in the key of every consumer and would differ between two checkouts. A
`runner.json` that an older heph wrote lists them as `mounts`, and heph still reads
it.

Targets in a container get the CAs that are added to this machine, if the docker
daemon is on this machine too: see [Runners](#runners).

## Go

heph generates Go targets, so you set the runner in an option of the plugin in the
config yaml, not in a field of a target. The option sets the environment that every
Go **tool** runs in: `go list`, `go tool compile`/`asm`/`pack`, `gofmt` and
`heph-govet`:

```yaml
plugins:
  - path: ~/.heph/plugins/go/plugin-go.json
    options:
      gotool: "1.26.4"
      runner: "//tools/devenv:runner"
```

The plugin has these other options beside `runner`: `gotool` (the toolchain),
`govet`, `cctool`, `checksums`, `skip` and `dlv`. `dlv` is the target that produces
the delve that `test_debug` runs (see [ATTACH.md](ATTACH.md), "delve is a target
you provide"). With `runner` set, the debug families do not exist, because an
entrypoint refuses a runner. `dlv` is then unused.

If `runner` is unset or `"local"`, the tools spawn on the host. The runner is a
hashed dependency of every Go target that it applies to, so a change of the
environment changes every key of the Go build. Its address is not in any def hash.
Turning the option on in a workspace that had none therefore invalidates nothing by
itself.

The option reaches every Go target, not only the ones with a `go_*` driver. The std
install (`std:install`) is a **bash** target, and it also invokes `go`. The
thirdparty download and the links are managed drivers, which take the runner too.
All of them must move together. Under `gotool: "host"`, a build with only half of
its targets in the environment uses two toolchains. The compiler then rejects the
objects with `could not import fmt (object is [… go1.26.2 …]
expected [… go1.26.5 …])`.

`gotool` works together with the runner. `gotool: "host"` means "the `go` that the
environment of this build provides". The host toolchain is a target,
`//@heph/go/toolchain/host:go`. Its launcher names the GOROOT and the `GOVERSION`
of a `go`, and the bytes of the launcher are in the key of every Go target. The
target finds that `go` with `go env GOROOT GOVERSION`:

- **Without a runner**, it uses heph's own `PATH`. The toolchain target is never
  cached, so it runs once per request.
- **Under a runner**, it runs through the runner, so it finds the `go` on the
  *runner's* `PATH`. The target **is cached, and its key holds the runner's
  fingerprint**. It runs only when a Go target needs it.

A change of the Go inside a runner must therefore change the runner's fingerprint.
That is so for a Go inside the environment that the fingerprint covers (the nix
closure of devenv, an oci image). It is not so for a Go that is found through a
host directory on the runner's `PATH`. A launcher that was cached from another Go
fails the probe on a `GOVERSION` mismatch, and the error names the fix.

`gotool: "<version>"` and `gotool: "//pkg:go"` resolve to a staged toolchain inside
the sandbox. For a launcher, heph gets the GOROOT from a probe target that runs
through the same runner. See
[Your own toolchain target](GO_MODULES.md#your-own-toolchain-target).

A runner also changes which variables reach the sandbox. A host toolchain normally
passes `PATH` through to the sandbox, so that a non-hermetic `go` can be found
there. Under a runner, heph does not pass it. A target's own environment replaces
the runner's, so the host's `PATH` would select the host's `go` *inside* the named
environment. The cache key would then claim the `go` of the environment. The other
variables still pass through. They configure the module cache and the proxy, which
the download target shares with the host on purpose.

A hand-written target that uses one of these drivers can name its own `runner`,
which replaces the option. `runner = "local"` opts the target out. *Generated*
targets have no override per package: the option is for the whole workspace. A
runner target whose `runner.json` comes from a Go build therefore cannot exist under
this option, because the Go build would depend on the runner that it produces. heph
reports this as a `CycleError` that names both.

**The option does not cover tests, on purpose.** A test is an exec/bash target.
Where to build and where to run the tests are separate decisions: a build needs the
environment of the compiler, and a test often needs the environment of the runtime.
Set the runner of test targets in the `go` provider state:

```python
provider_state(
    provider = "go",
    test = { "runner": "//tools/devenv:runner" },
)
```

The generated target gets this value in the exec driver's own `runner` field.
`runner` is a field of that driver so that each plugin does not need its own. With
the state unset, a test uses the `runner:` option of the exec/bash driver. A
workspace that needs *everything* in one environment sets the option there and needs
nothing per package.

## Agent mode, in one picture

```
heph ──fork──▶ __runner-exec ──socket──▶ __runner-agent ──fork──▶ target
                     │          SCM_RIGHTS        │
                     └────── its own fds 0,1,2 ───┘
```

Only a process inside an environment can create another one there. heph therefore
starts one helper in the environment, the agent (`heph __runner-agent`). heph does
not fork the target then, so it cannot `waitpid` it, put it in a process group, or
give it a pipe or a PTY. But the code in heph that streams output and cancels
expects the target to be a child of heph.

heph therefore forks a small client (`heph __runner-exec`) exactly where it would
fork the target. The client passes its own descriptors, which heph already
connected, to the agent.

**The client passes the descriptors and does not proxy the output.** The output
bytes never go through the socket, so the bounded drain and the PTY line discipline
work as for any other target. `--shell` works because the target gets the real PTY
slave. For heph, a target in agent mode looks like every other target. This costs
one small process per target.

Both subcommands are hidden and internal. If you run one by hand, it fails with a
sentence that says so.

The stdin of the agent is a **keepalive pipe** from heph, and the agent exits when
it reads EOF. Nothing can skip this teardown: the OS closes descriptors when a
process exits, whether or not any destructor runs. It therefore covers a panic, a
`process::exit` and a `SIGKILL`. The stdout and stderr of the agent are pipes too,
not heph's own descriptors. An agent that inherited those could outlive heph, and
anything that reads heph's output to EOF would hang.

When the engine ends, it shuts down each runner that a plugin exports on a thread of
its own, at the same time as those of the other plugins. heph waits 10 seconds for
all of them together. It then warns with the names of those that have not returned,
and continues without them.

The agent ends on that EOF, or on the `SIGTERM` that heph sends to its group in a
normal shutdown. In both cases it first sends `SIGKILL` to the process group of
every target that still runs. Each target runs in a session of its own, so a signal
to the agent's group does not reach it. Without this step, a target could ignore its
cancel (a hung `vitest` and its workers) and time out just before heph exits. It
would then still run after the build, as a child of init.

## Plugins

A driver in a **cdylib** plugin runs its target under a runner the same way a
builtin does, but the request takes another path.

A cdylib statically links its own copy of every crate that it uses, `hexecrunner`
included, and a dylib does not share statics with the binary. The engine fills the
registry of the *binary* with `install_exec_runner_host`, and the registry of the
plugin stays empty. When heph loads the plugin, the SDK therefore installs a
forwarder there. The forwarder asks heph with the op `run.prepare_exec` of the run
that it works for. The log sink and the supervisor solve the same problem: in a
cdylib, `tracing` has no subscriber and the tracker of `proc` is not installed.

```
plugin driver ──prepare──▶ SDK forwarder ──run.prepare_exec──▶ host registry ──▶ wrap/session
```

The **whole** `prepare` goes to heph, not only the resolution. Resolving builds the
runner target, and a `session` runner holds an environment open. The host keeps the
pool of sessions, so two plugins in one build do not open two `devenv shell`s for
one environment. A plugin sends a spec and gets a spec back.

The program, the arguments and the values of the environment cross as `bytes`
(`Command` in `proto/protocol/runner.proto`), because they need not be UTF-8.
`SpecRewrite` holds `OsString` for the same reason.

If heph cannot prepare the command, the run fails. heph never runs it locally
instead, because it would then run in the wrong environment and nothing would
report it.

A plugin can also *be* a runner (`ExecRunner`). Its author must know three things:

- `RunnerCtx.visible_dirs` names the directories that the target must see, and
  write to, under the same paths. The sandbox of the target is in one of them. A
  runner whose environment has files of its own, such as a container, mounts them
  all and keeps one environment per set. They are paths of this machine, so keep
  them out of the `fingerprint`. The list is empty where heph does not say.
- Start an environment that several targets share in a task of its own
  (`tokio::spawn`), and only wait for it in `prepare`. heph can cancel or drop the
  first `prepare`, which ends that call at its next await. The other targets still
  need the environment.
- Start the process of the environment through `hproc`, and end it in `shutdown`,
  which has 10 seconds. heph then kills what is left, but it knows only the
  processes that `hproc` started. Any other process outlives the build.

## Diagnosability

- heph catches an unknown runner name at **resolution**, before any consumer
  executes. The error lists the registered names.
- heph refuses a missing or empty `fingerprint`, with the reason.
- heph refuses an unknown `version`, with its number.
- If a runner target produces no `runner.json`, or more than one, the error names
  the target and says what it produced instead.
- If a spawn fails under a runner, the error names the runner and the program that
  was *actually* executed. Under a wrapper, that is not the program of the target.
- If a tool refuses the certificate of a server, see
  [Certificate errors](#certificate-errors).

## Known gaps

- **stdout and stderr interleave in chunks.** The stdout and stderr of a target are
  two pipes. Two threads drain them into one `log.txt` and one live stream.
  - Each stream keeps its own order, but heph does not keep the order between them.
    Two writes made close together on different streams can land in either order.
  - The `error:` line of a compiler on stderr may therefore follow the summary that
    it printed on stdout. The `set -x` trace of a bash target (stderr) can move away
    from the stdout of its commands.
  - heph keeps the streams apart on purpose, for a driver that needs them apart.
  - A target that needs one exact order writes both to one stream (`2>&1`).
- **FUSE.** Runners are untested under `fuse.enabled`. In particular, do not assume
  that you can bind-mount a FUSE mount into a container. Presented credential files
  are not under the overlay. They are at the plain `.heph/auth` path beside the
  workspace directory, so a target sees a refresh-ahead rename there, and nothing
  enters the upper layer.
- **A runner that copies the auth directory, or bind-mounts one file, pins the old
  credential file.** heph rewrites a presented credential file ahead of its expiry:
  it renames a new file over the old one (`docs/CREDENTIALS.md`, "Refresh ahead").
  - A runner that reaches `.heph/auth/<addr>/` as a directory at the same path sees
    the rename. The `oci` runner does this: it bind-mounts heph's home, which holds
    the sandbox, as a directory at the same path.
  - A runner that copies the directory in, or bind-mounts a single file, keeps the
    inode that the run started with. The target keeps a snapshot until the token
    expires.
  - A runner says which it does with `ExecRunner::pins_presented_files` (see
    "Writing one"). The `oci` runner answers `false`.
  - Through a runner that answers `true`, heph reports a rewrite as
    `snapshot_only{runner_pinned}`, not as `refreshed`. It sends a
    `credential_refresh` event, and warns once per credential. `stopped` does not
    count the rewrite.
  - If the rename fails with `EBUSY`, heph marks the file
    `snapshot_only{file_pinned}`, with an event and a warning, and stops rewriting
    it.
- **`docker exec` line discipline.** Under `--shell`, and in a `--raw` run on a
  terminal, the oci runner enters with `docker exec -it`, so the tool has a
  terminal.
  - A live resize of heph's PTY reaches the tool. The docker client owns the slave,
    takes the `SIGWINCH`, and forwards the size to the tty of the container.
  - The daemon allocated that terminal, so it is not heph's slave. Its line
    discipline is docker's default, not the termios of the caller that the driver
    copies onto its own PTY. `stty -a` inside the container shows docker's settings,
    not those of your terminal.
- **Client startup cost.** Agent mode costs one `execve` of the heph binary per
  target. It takes ~3 ms on darwin/arm64, warm and without contention. Measure it
  before you turn agent mode on for a build that runs `go list` often. The
  captured-env `wrap` runner has no such cost. The time under `2 × ncpu` contention,
  and the peak RSS of that many concurrent clients, are unmeasured.
- **The container test needs a docker daemon.**
  `oci_runner::a_target_runs_inside_the_container` runs a target inside a container
  on any host that has a daemon, macOS included. `docker exec` needs nothing of heph
  inside the image.
- **The devenv suite is opt-in** (`HEPH_E2E_DEVENV=1`). An environment that nix has
  never evaluated costs ~2m40s, and CI runners are ephemeral. Run the suite when you
  change the devenv driver.
