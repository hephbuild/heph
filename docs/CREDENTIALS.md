# Credentials

A **credential** is a declared target naming an identity a build needs, how it
may be obtained in whatever environment the build happens to be running in, and
the shape it is presented in. The consumer says one word; it never knows which
identity it got, and the cache key never knows there was one.

Before this, heph had no concept of a credential, so eight places each invented a
partial one: `pass_env` values hashed into a def, an OCI registry client silently
degrading to anonymous, `oci.docker_build` secrets wired to an `env=` source that
resolves against a cleared environment, `http_fetch` with no auth at all, private
Go modules with no credential path anywhere, and a devenv runner capturing its
whole environment into a cached, remotely-shippable artifact.

## The contract

> A credential grants **access**; it is not an **input**. A target's outputs must
> be identical whichever identity satisfied its credential requirement. A target
> whose *output* depends on *who* ran it is not cacheable, and says so with
> `cache = False`.

Deliberately the same shape as the [scratch contract](SCRATCH.md), and for the
same reason: it turns a fuzzy question ("does auth affect the build?") into a
rule an author can check and a reviewer can enforce.

- **Nothing about a credential enters `hashin`** — not the material, not the
  chosen source, not the declaration, not even the names of the variables it
  presents.
- **A credential is acquired only on a miss.** A cache hit probes nothing, spawns
  nothing and prompts nobody.
- **The invariant is not checkable in general**, so the system owes an audit
  rather than a proof: `heph auth explain` plus the `cache = False` convention.

### The rule that is easiest to get wrong

A presentation may carry only **material** and the handles needed to use it —
keys, tokens, a token-file path, a helper argv. Anything that **selects content**
is an input, and belongs on the consumer as ordinary hashed `env`.

That is narrower than it first looks. A region, an account or project id, a
subscription, an endpoint override, a profile name: every one of those selects
bytes. A laptop resolving through one profile and a runner resolving through a
federated role in another region would otherwise compute the same input hash and
serve each other's artifacts.

The profile a *presentation* names is the exception, because it points the other
way: `heph.aws.process(profile = "ecr")` writes `[profile ecr]` into a
config heph generates, and the consumer's own hashed command selects it
(`aws --profile ecr`). The name is a handle for one of the target's credentials.
Which account sits behind it is that credential's identity, which the contract
above already keeps out of the output. What stays a selector is a profile in the
*ambient* config, which picks an account nothing declared.

**How far the vocabulary enforces it.** A presentation accepts exactly three
keys, so `present = {"region": …}` is rejected outright. A content-selecting
*value* is not caught: `present = {"env": {"AWS_REGION": "eu-west-1"}}` parses,
because it is the same shape `heph.aws.web_identity` uses to carry a role
ARN — and a role ARN is a handle, not a selector. Nothing from the outside tells
those apart.

So the second half is a **convention**, and deliberately so: the alternative —
folding presentation text into every consumer's key — would cost CI its remote
sharing on every private fetch, and would make a role rename rebuild a workspace
that does not depend on the role. The residual risk, stated plainly: a
credential-gated read of a *mutable* reference, on a **cacheable** target, pushed
to a shared remote. All three have to hold, and when they do the contract already
names the fix — a content-addressed reference, or `cache = False`. What the system
owes in exchange is an audit rather than a proof: `heph auth explain`, and the
rule written here.

### Two more places the naive reading breaks

**A gated fetch is cacheable only if the reference is content-addressed.** Pulling
an image by digest or a file by checksum is fine. Pulling `corp/base:latest` is
not: the tag resolves inside the server, against the caller's principal, and two
tenants behind one tag produce one hash and two different artifacts.

**Some outputs simply contain the identity.** A `terraform plan` naming the
account; an output embedding a presigned URL. Those were never cacheable and must
carry `cache = False` whether or not they use this feature.

## Model

| | |
|---|---|
| **credential** | a target with `driver = "auth.credential"`. Declares what is needed and how it may be obtained. Builds nothing, executes nothing, is never cached. |
| **source** | one way to obtain material. Has a *probe* (is this applicable here?) and an *acquire*; optionally a *login* and a *hint*. |
| **chain** | the credential's ordered `sources`. The environment picks the winner, not the author. |
| **material** | named string fields and files, plus an optional expiry. Never hashed, never in an artifact, never in an event, never in a def. |
| **presentation** | how material reaches the sandbox: environment variables, files, or a callback helper. |
| **reference** | `credentials = ["//auth:aws"]` on a consumer. An `Input` with `hashed: false, runtime: false` plus an annotation. |

The declaration is the builtin `auth` plugin's: the `auth.credential` driver,
the `heph.auth.*` functions, the generic source kinds and the generic
presenters, and no provider. The functions are the plugin's (see
`docs/PLUGIN_FUNCTIONS.md`), so nothing stands in for a provider to carry them;
`auth` appears in no provider listing and takes no `provider_state`. A
presentation in a vendor's format belongs to that vendor's plugin, and the
engine itself knows no source kind and no format (see "Sources and presenters
are plugin components").

Why a target rather than a field on the consumer: identical reasoning to
`scratch`. Settings live in exactly one place, so two consumers cannot disagree
about which role to assume; the address gives packages, visibility and
`heph query revdeps` for free; and `heph auth status` has something to enumerate.

## Plugins

This page is the model and the builtin `auth` plugin. Each vendor's sources,
presenters and BUILD functions are its plugin's, and so is the page on how to
use them in a real setup:

| Plugin | Manifest | Provides | Page |
|---|---|---|---|
| `aws` | `heph-aws-plugin` | the `aws` presenter and kind; `heph.aws.sso_profile`, `ecr_login`, `process`, `web_identity` | [docs/plugins/aws.md](plugins/aws.md) |
| `gcp` | `heph-gcp-plugin` | the `gcp` presenter; `heph.gcp.access_token`, `token_env`, `workload_identity` | [docs/plugins/gcp.md](plugins/gcp.md) |
| `k8s` | `heph-k8s-plugin` | the `k8s.kubernetes` presenter; `heph.k8s.exec_credential` | [docs/plugins/k8s.md](plugins/k8s.md) |
| `oci` | `heph-oci-plugin` | the `oci.docker` presenter; `heph.oci.docker`; the registry drivers' credentials | [docs/plugins/oci.md](plugins/oci.md) |
| `gh` | `heph-gh-plugin` | the `gh.git` presenter; the `gh.app_token` source; `heph.gh.cli_token`, `job_token`, `actions_id_token`, `app_token`, `present`, `git`, `netrc`; the `gh.actions` CI detector and identity-token provider | [docs/plugins/gh.md](plugins/gh.md) |
| `azure` | `heph-azure-plugin` | `heph.azure.workload` (no presenter: it presents through `auth`'s template presenter); the `az://` cache backend | [docs/plugins/azure.md](plugins/azure.md) |

Each needs its entry in `plugins:` in `.hephconfig` (see "What to list in
`plugins:`").

**Upgrading.** What heph used to serve itself and a plugin now serves needs
that plugin's entry in `plugins:`:

- A vendor preset (`heph.auth.aws_process`, `heph.auth.gcp`,
  `heph.auth.github`, `heph.auth.git`, `heph.auth.docker`, …) is a function of
  the vendor's plugin. The old `heph.auth.*` name has no forward and fails as
  an unknown function; "Presenters", under "Sources and presenters are plugin
  components", maps each old name to the new one.
- An `s3://`, `gs://` or `az://` cache in `caches:` needs the `aws`, `gcp` or
  `azure` plugin: heph serves no object store's scheme itself. Without it,
  every command that uses the cache refuses to start (see "Who serves a
  cache's scheme").

## What an author writes

An example, using the `gh` and `aws` plugins' functions ([gh](plugins/gh.md),
[aws](plugins/aws.md)):

```python
# //auth/BUILD
aws = target(
    name    = "aws",
    driver  = "auth.credential",
    sources = [
        # CI. Applies inside GitHub Actions, where the job's OIDC endpoint is in
        # the environment. heph mints the token and writes it to a file; the AWS
        # SDK performs the exchange itself and re-reads that file on every
        # refresh, so heph contains no AWS code at all — not even the exchange.
        # A `gh` plugin function: the workspace lists `gh` in `plugins:`.
        heph.gh.actions_id_token(audience = "sts.amazonaws.com",
                                 present = heph.aws.web_identity(
                                     role = "arn:aws:iam::123456789012:role/deployer")),

        # Laptop. Probe: `aws` is on PATH. Login: the vendor's own SSO flow,
        # which is where Okta actually happens.
        heph.auth.exec(["aws", "configure", "export-credentials",
                        "--profile", "acme", "--format", "process"],
                       fields  = {"access_key_id": "AccessKeyId",
                                  "secret_access_key": "SecretAccessKey",
                                  "session_token": "SessionToken"},
                       expires = "Expiration",
                       login   = [["aws", "sso", "login", "--profile", "acme"]],
                       present = heph.aws.process()),
    ],
)

# //svc/BUILD
target(
    name        = "deploy",
    driver      = "bash",
    credentials = [aws],
    tools       = [terraform],
    env         = {"AWS_REGION": "eu-west-1"},   # configuration: hashed, on the consumer
    run         = "terraform apply -auto-approve",
    cache       = False,
    approval    = True,
)
```

Four things worth noticing, because they are the design decisions rather than the
syntax:

- **The consumer says one word.** No branching on CI, no wrapper script, no
  environment names.
- **The declaration is environment-independent; the chain is not.** The same two
  entries serve a runner with workload federation and a laptop with an expired
  SSO session.
- **The region is on the consumer.** It selects bytes, so it is an ordinary
  hashed input.
- **heph does not reimplement Okta.** On the laptop it drives `aws sso login`,
  whose browser hop already lands on the corporate identity provider.

Several credentials of one vendor on one target, such as two AWS accounts each
on its own profile, follow that vendor's presenter's rules: see
[Two AWS accounts on one target](plugins/aws.md#two-aws-accounts-on-one-target).

A credential target (`driver = "auth.credential"`) takes these options:

| Option | Default | Meaning |
|---|---|---|
| `sources` | required | The ordered chain (see [The chain](#the-chain)). At least one entry. |
| `present` | none | The presentation of every source that does not set its own (see [Presentation](#presentation)). |
| `ttl` | none | A lifetime for material whose source reports none; set it under the true lifetime. Material with no expiry is never written to disk (see [Caching acquired material](#caching-acquired-material)). |
| `persist` | `True` | `False` keeps the material, and what is derived from it, in the acquiring process's memory only: never written to `<home>/auth/`, acquired again by each `heph`. Reaches no hash (see [What is on disk](#what-is-on-disk)). |

## The chain

> A probe answers **"is this source applicable here?"**, not **"will it
> succeed?"**. The first applicable source *is* the source; an acquire failure is
> terminal, not a fallthrough.

Every reader's first instinct is the opposite. It is what makes the ordering
meaningful — `oidc` sits above `exec` because on a laptop its probe fails cleanly
and on a runner it wins — and it is why `exec`'s probe being merely "the program
exists" is sufficient. If a chain fell through on failure, a misconfigured role in
CI would silently fall back to whatever ambient identity the runner happened to
have, which is precisely the class of accident this feature exists to prevent.

| Kind | Probe | Acquire | Login |
|---|---|---|---|
| `env` | named variables are set | read them | — |
| `file` | path exists | read raw, or pick fields out of JSON | — |
| `exec` | program resolves (inside `runner`), or, with `tools`, every tool's def resolves | run argv with its `env`; parse stdout through a field map | a *list* of argvs, with the same `env` (and `tools`) |
| `passthrough` | host paths exist | expose them in place | optional |
| `oidc` | `HEPH_OIDC_TOKEN` or `HEPH_OIDC_TOKEN_FILE` is set (`heph.auth.oidc("auth.generic")`; a plugin's provider is its own source, [vendor functions](#vendor-functions)) | read the token the CI left there | — |
| `http` | every `$NAME` its request reads is set; with `probe = "connect"`, also a TCP connect within 5s | one `GET`; parse the body as `exec` parses stdout | — |
| `socket` | every `$NAME` is set and the path is a Unix socket | one HTTP request over the socket; parse the body likewise | — |
| *an address* | selected by `when` | build it, or delegate to it | delegates |

A bare address in `sources` is a reference; there is no `ref` kind to learn. Every
source additionally accepts `when`, `credentials`, `present` and `hint`.

`exec`'s `env` sets variables for its command, its `login` and its in-sandbox
refresh, over the acquire allowlist (see "The security boundary"). Its one
template token is `${workspace}`, the workspace root, so a source can point a
vendor CLI at a config the repository commits. `PATH` is refused: the probe
looks `run[0]` up on the host's (or the runner's) `PATH`, and a source that
replaced it would run a different program from the one the probe found. `env`
is part of the declaration, so of the resolution key, and it is keyed rendered,
so two checkouts sharing one heph home never share material. `env` is the
command's environment only and is never presented to the consumer: a
consumer's `AWS_CONFIG_FILE` is the config heph generates for it.

`exec`'s `pass_env` hands its command host variables by name, as they are set
where heph runs: `pass_env = ["CLOUD_PROFILE"]` lets a vendor CLI pick up the
login that variable selects, without the declaration fixing its value. The
command sees, from lowest to highest: the acquire allowlist, its tools'
transitive `env`, `pass_env`, then `env`. So `env` wins a name both set, and
the host's value for that name is not passed. A variable that is unset, or set
to an empty string, is not passed. A credential the source names
(`credentials`) may not present a variable `pass_env` passes; the error names
`pass_env`. `pass_env` takes exact names (`[A-Za-z_][A-Za-z0-9_]*`), never
patterns, so the declaration says every variable the command can read, as the
sign-in's `pass_env` does. Duplicates are refused, and so is `PATH`, for the
reason `env` refuses it. The names are part of the declaration. The values are
part of the resolution key, never a target's: heph folds a digest of each
passed name with its value, or with a mark for unset, into the key, keyed with
the heph home's secret as an environment digest is. Material acquired under one
value is therefore never served under another, and an unset variable keys
apart from any set value. Unlike material read from environment values, this
material is stored: the values select it, they are not it, so switching back
to a value reuses the entry stored for it. `heph auth status` and `heph auth
explain` compute the key from the current environment, so they find the entry
for the values set now. A source with no `pass_env` keys exactly as before.

`exec`'s `timeout` (a duration, default `5m`) bounds its command: still running
then, it is stopped and the source fails with "`<program>` timed out after
<timeout>", a failure and not a cancellation, so the chain's error and its
sign-in hint read as for a command that exited non-zero. The clock runs from the
spawn (under a `runner`, from its preparation, which the probe has already
done). The default is `5m` so that a command which itself runs a browser or
device-code sign-in still has time to finish; a command that can wait on a
person longer sets a longer one (`timeout = "30m"`), or moves that wait to
`login`, which has no bound. `timeout = "0s"` is refused, and there is no value
that means "no limit". Unlike `env`, it is **not** part of the
declaration's identity: it is never serialized, so it reaches no resolution key
and setting it keeps the source's cached material. The in-sandbox refresh runs
the same command under the same bound; `login`, which waits on a person, is not
bounded by it.

### `exec` with `tools`

Without `tools`, an `exec` source runs whatever the host's `PATH` (or its
runner's) resolves `run[0]` to, and `heph auth explain` says so: `exec(aws)
from host PATH`. `tools` brings the CLI in as an ordinary target instead, so a
fresh checkout signs in with the version the repository pins:

```python
heph.auth.exec(["aws", "configure", "export-credentials", "--format", "process"],
    fields = {...},
    tools  = ["//tools:aws"],          # an address, optionally `|output`
)
```

- **The probe builds nothing.** It asks whether each tool's def resolves here;
  a tool that does not skips the source, naming the address. Whether `run[0]`
  is among the tool's files is checked when the source acquires.
- **The first fetch builds the tools** (on the credential's behalf: the
  edge is credential → tool, so a tool that needs the credential it serves is
  a cycle, refused naming its path rather than hanging), stages their files
  through the shared stage (`<home>/stage`, linked, never copied) and links
  each file into one `bin/` directory; on a name two tools provide, the first
  in `tools` order wins. This happens in the walk's resolve phase, on the
  credential's own edges, holding nothing: never inside a source's flight,
  which reaches no engine edge.
- **Held or stored material builds nothing.** Material this engine holds is
  served before any walk. The walk builds the tools only when the command
  may run: the store has nothing under the credential's key. A helper
  presentation is the exception, since a helper refreshes during the run:
  its source's tools, and those of every credential under it, are built
  whatever is stored. Stored material that lapses before the source runs
  builds the tools then, still before the source's flight exists.
- **`run[0]` resolves only inside the tools.** A bare name must match a file
  in `bin/` byte for byte, on every platform (no case folding, no
  normalization); a relative path with a `/` is refused, an absolute one must
  lie inside the staged tools, a link that escapes them is refused, and a
  file that is not executable is an acquire failure naming it. A host binary
  of the same name is never run.
- **`PATH` is the tools' `bin/` first**, then the acquire allowlist's `PATH`,
  so whatever the CLI itself spawns finds its siblings first.
- **The command runs in the kept sandbox**, in its `ws/` directory, not in
  the workspace root: a file it writes stays owner-only and goes with the
  sandbox. A workspace file is named by an absolute path or by
  `${workspace}`, which the arguments after `run[0]` take as `env` values do
  (`run = ["aws", "--config", "${workspace}/tools/aws/config"]`; `$$` is a
  literal `$`, and no other token is accepted). `run[0]` stays literal. A
  rendered `run` is keyed rendered, as `env` is. A source without `tools`
  runs in the workspace root and passes `run` as written.
- **The tools' `transitive` applies, as it would to a target** whose `tools`
  they were: the same merge, built on the credential's edge at the first
  fetch. Its tools are staged the same way, after the source's own (a
  declared tool wins a `bin/` name); its runtime deps are linked from the
  shared stage into `ws/` as into a target's workspace (hash-only deps are
  left out); its env is set over the acquire allowlist and under the
  source's own `env`, which wins a name, as does a presented credential's.
  A passed variable is read from heph's environment when the sandbox is
  prepared. `PATH` is refused, and so is a deferred reference in a value.
  The exec driver's own conventions (`SRC_*`, `TOOL_*` and the like) are not
  set: the command is not a target. None of it reaches a key.
- **The sandbox is kept** for the engine's life, at
  `<home>/auth/fetch/<pid>/<credential>-<n>` (owner-only), holding the stage
  entries it links: a refresh from inside a run (the helper callback) runs
  the command there and resolves no tool, so it never waits on a result lock.
  An engine that kept none refuses the refresh (`RefreshCannot`, why
  `NoKeptSandbox`) rather than build one; a consumer's admission then
  acquires afresh, whose walk builds it.
  The engine removes it when it exits; the next engine to start removes any
  a crashed one left behind. `heph tool gc` skips the stage entries it holds.
- **`login` builds the tools first** and runs its argv the same way: argv[0]
  resolved inside the tools, their `bin/` first on the user's `PATH`.
- **The tools are part of the declaration**, so of the resolution key: adding
  or changing an entry is another key. A source without `tools` keys exactly
  as it did before the field existed. What the tools *contain* never reaches
  the key, and a credential's tools never reach its consumers' def hash or
  `hashin`: an upgraded CLI does not force a re-acquire.
- **`tools` with a `runner` is refused** at parse: a runner owns its own
  `PATH`. (`runner = "local"` is this host, not a runner, and is allowed.)

`when` is a **fixed vocabulary** evaluated by heph, deliberately not an expression
language: `ci`, `ci:<plugin>.<name>`, `interactive`, `env:NAME`, `os:linux`,
`os:darwin`. The moment it becomes a language, BUILD files start containing
credential-selection programs that nobody can audit.

Which CI system a job runs in is not the core's to know:

- **`ci`** holds when the conventional `CI` variable is set, non-empty and not
  `false` (in any case), or when any registered CI detector matches.
- **`ci:<plugin>.<name>`** asks only that CI detector. A plugin registers
  its detectors (`CiDetector`: a local name, a variable, and optionally the
  value it must hold, compared case-insensitively), and each is named as
  every plugin component is: `<plugin>.<name>`, or `<plugin>` for an empty
  local name. The `gh` plugin registers `gh.actions`: `GITHUB_ACTIONS=true`.
- **A `ci:<name>` no plugin registers is refused** when a target naming the
  credential is parsed, before anything is probed, so a typo or a missing
  plugin entry shows on a laptop rather than as a silent fall-through in CI:

  ```
  `when = "ci:gh.actions"`: no registered CI detector `gh.actions` (registered: none);
  a plugin registers one, and `heph tool plugin list` lists the configured plugins
  ```

  Two plugins registering one name is refused when the second registers.
  `ci:gitlab_ci`, `ci:buildkite`, `ci:circleci` and `ci:jenkins` were removed
  with the table that knew them: `env:GITLAB_CI`, `env:BUILDKITE`,
  `env:CIRCLECI` and `env:JENKINS_URL` say the same thing.

**A probe has 30 seconds.** One that has not answered by then fails the
credential: "the probe of source `<label>` (`<component>`) did not answer within
30s". The walk does not go on to the next source. A slow probe says nothing
about whether its source applies, and choosing the next one would switch
identity because a tool was slow, which is the fall-through the chain exists
to prevent. A run that needs the credential fails, `heph auth explain` fails,
and `heph auth status` reports the credential
unavailable, naming that source. The bound is that long because a probe under
a `runner` pays for the runner's first preparation in the request (a devenv
shell evaluating, say). Dropping a probe at the bound stops a command the host
ran for it; `exec`'s `timeout` bounds the acquire, not the probe.

### `http` and `socket`: one request whose response is the credential

For an endpoint that hands out a token on request — a cloud metadata server, a
local token broker, a SPIFFE Workload API sidecar — no CLI is needed:

```python
heph.auth.http("http://metadata.google.internal/computeMetadata/v1/instance/service-accounts/default/token",
    headers = {"Metadata-Flavor": "Google"},
    fields = {"token": "access_token"}, expires = "expires_in",
    probe = "connect", when = "env:GCE_METADATA_HOST")

heph.auth.socket("/run/broker/agent.sock",
    request = {"method": "POST", "path": "/v1/token", "body": '{"aud": "$AUDIENCE"}'},
    kind = "bearer", ttl = "10m")
```

The response body is read as `exec` reads stdout: `fields`, `expires`, `kind`
and `ttl` mean the same thing, and a body that does not parse is an error that
never quotes it. `http` makes one `GET` to `url`, with `headers`. `socket`
sends one request over the Unix socket at `path` (`~/` is the home directory,
a relative path is from the workspace root); `request` is the request path
(default `"/"`, a `GET`) or a dict of `method` (`GET` or `POST`), `path` (from
`/`), `headers` and `body`. A `body` needs `method = "POST"`.

**`expires = {"jwt_exp": "<path>"}`** (`http` only): the JSON value at the
path is a JWT, and its `exp` claim is the material's expiry. The claim is
parsed and **never verified**: it only says when to fetch again, never whom
to trust. A token that is not a three-segment JWT, a payload over 16 KiB or
not base64url JSON, an `exp` that is missing, not a whole number, already
past, or more than a year away, all leave the material with no expiry, never
a failed acquire; the reason is logged, and never any of the token.
`heph.gh.actions_id_token` declares it. On every other source `expires` is a
path, and the dict form is refused.

**`$NAME` is a host variable**, in `url`, in a header value, and in a socket
request's path, headers and body. It is read from the host environment when
the credential is acquired, never by the HTTP client. `$$` is a literal `$`.
Any other `$` — `${NAME}`, a bare `$`, `$1` — is refused when the declaration
is parsed, so a typo fails on every machine and not at acquire. A socket's
file path takes no `$NAME`. Material fetched with a `$NAME` is never kept on
disk (see "Caching acquired material").

The network rules are fixed, not options:

- **No redirects.** A `3xx` is an error: a credential request, often carrying a
  token in a header, only ever reaches the host the declaration names.
- **No proxy.** `HTTP_PROXY` and friends are not read, so no variable the
  declaration does not name changes where the request goes.
- **The body is bounded at 256 KiB.** A token response is a few kilobytes;
  anything past the bound is an error.
- **`timeout`** (a duration, default `30s`) bounds the request; one that has
  not answered by then fails the source with "did not answer within
  <timeout>". `timeout = "0s"` is refused. Like `exec`'s, it is not part of
  the resolution key.
- **Errors name the declaration, never the request.** An error or a label says
  `the GET of https://host/path` with the declared URL's query dropped (a query
  is where a URL carries a key). It never quotes a header value, the expanded
  URL or the body, and header values are marked sensitive so the HTTP stack's
  own logs leave them out.

The probe makes no request by default: the source applies where its `when`
says and every `$NAME` it reads is set, and a skip names the unset ones. Give
it a `when` that selects the hosts where the endpoint exists. For a metadata
server that exists on one host and not another, `probe = "connect"` also
opens a TCP connection to the URL's host and port, bounded at 5 seconds;
`probe` is not part of the resolution key either. A `socket` probe checks
that the path exists and is a socket, and connects to nothing.

A socket path must be shorter than **104 bytes**, checked at parse and again
once `~/` or the workspace root is joined on: that is macOS's `sun_path`
limit (Linux's is 108), so a declaration that works on one platform works on
the other.

### Material kinds: what a source yields meets what a presenter reads

Every source **yields** a known set of material fields, and every presentation
**reads** one. The two are checked against each other when the declaration is
parsed, so a source that could never feed its presenter fails on every
machine, not only on the one where that source happens to win.

A kind is **registered**, not built in: each presenter declares the kinds it
defines (a name, the fields material of that kind always holds, the fields it
may also hold), and a kind name is defined once across every registered
presenter. `auth` defines the generic ones: `bearer` (`token`), `id_token`
(`id_token`), `basic` (`username`, `password`) and `files` (named files a
presentation reads as `${file:<name>}`). A vendor's kind is its plugin's: the
`aws` plugin defines `aws` (`access_key_id`, `secret_access_key`, optional
`session_token`). The parse-time check below asks the registry, so it knows a
vendor's kind exactly when the workspace configures that plugin. A source
yields:

| Kind | Fields |
|---|---|
| `env` | one per variable, named in lower case: `env(["GH_TOKEN"])` yields `gh_token`; with a declared `kind`, see below. With `fields` instead of names, the keys of `fields`: `env(fields = {"username": "CI_LOGIN", "password": "CI_SECRET"})` yields `username` and `password` |
| `file`, `exec`, `http`, `socket` | the keys of `fields`; with no field map naming a JSON path and no `expires`, the raw text as `value`, or as the declared `kind`'s field |
| `oidc` | `id_token` |
| `passthrough`, *an address* | not known until it is acquired |

A presenter reads the fields its presentation names: a template's `${<field>}`
tokens, the fields a helper presenter declares it reads (the `aws` presenter
reads `access_key_id` and `secret_access_key`, each also accepted under the
AWS CLI's spelling), the fields a netrc's `login` and `password` name. When a
source lacks one, parsing the credential fails, naming the source by index and
label, what it yields, the fields missing and the kinds the presenter accepts:

```
credential //auth:gh: source 1 (env(GITHUB_TOKEN)) yields no single kind (fields: github_token),
but `gh.git` needs `password` (spelled token or password or value); it accepts basic, bearer
```

What a presenter reads can depend on its config, and so can the kinds it
accepts: `oci.docker` reads a `username` from the material unless the
presentation sets one ([docs/plugins/oci.md](plugins/oci.md#hephocidocker-and-the-ocidocker-presenter)),
so a token-only source fits it only with `username`. A field a presenter
could take from its config carries a hint, and the refusal ends with it
(`… it accepts basic. A registry takes a token as the password of basic auth,
under a username of its own convention: pass it as `username = "…"` …`).

This is a **hard break**: a declaration whose fallback source never matched its
presenter used to work wherever an earlier source won, and now fails
everywhere. Fix the source (a field map that names what the presenter reads) or
the presentation.

A source whose material is known only once it is acquired, a `passthrough` or a
target, is checked then, before anything is presented: a mismatch fails the
consumer and writes nothing into its sandbox.

**Literals.** A field map entry may be a fixed value instead of a path into
the output: `fields = {"username": heph.auth.literal("AWS"), "password":
"Token"}`. A literal is not material. It is not redacted, and it is part of the
source's resolution key, tagged so that a literal `"token"` and a path `token`
never share a key. A field map holding only literals and no `expires` still
reads the raw text, as `value`, beside them.

**A declared kind.** `env`, `file` and `exec` take `kind = "bearer"` (or
`id_token`, `basic`, `aws`) to state what they yield instead of leaving it to
the field names. The kind is then checked **by name** when the declaration is
parsed:

- a raw text lands in the kind's one field nothing else supplies, not in
  `value`: `heph.auth.exec(["gh", "auth", "token"], kind = "bearer")` yields
  `token`, and `kind = "basic"` with `fields = {"username":
  heph.auth.literal("AWS")}` makes the output the `password`;
- an `env` source with one variable puts it in the kind's field:
  `env(["GITHUB_TOKEN"], kind = "bearer")` yields `token`. For variables not
  named after the fields, `fields` maps each material field to the variable it
  is read from, and must name every field the kind holds:
  `env(fields = {"username": "CI_LOGIN", "password": "CI_SECRET"}, kind =
  "basic")`. `fields` replaces the list of names: a source with both, or with
  neither, is refused. A literal is refused in an `env` source's `fields`,
  since a fixed value is not read from the environment. As with names, the
  probe skips the source unless every variable `fields` names is set;
- a JSON field map must name each field the kind holds, spelled as the kind
  spells it (`access_key_id`, not `AccessKeyId`);
- a field that belongs to another kind, `kind = "files"`, and a kind whose
  fields a raw text cannot fill (`aws`, or `basic` with no literal) are
  refused, saying which.

A source with no `kind` is typed from its field names, exactly as before, and
keeps its resolution key: `kind` reaches the key only when it is set. In the
dict form of a source the declared kind is spelled `yields`, since the dict's
own `kind` names the source kind.

**A source's `ttl`.** `exec` and `file` take `ttl = "45m"`, which gives
material that reports no expiry one, counted from the acquire. It comes before
the credential's `ttl` (see [Caching acquired material](#caching-acquired-material)),
which then fills in only for sources that set none, so a chain can bound each
source by its own token's life. Like the credential's, set it under the real
lifetime. It reaches the resolution key, in whole seconds, only when set.

The `ttl` is counted from heph's acquire, not from when the token was minted. A
command that prints a cached token can hand back one that is already part-way
through its life, so for such a command set `ttl` under the shortest remaining
life the command guarantees, not the token's full life. Better still, read the
expiry the command reports.

**Which expiry wins.** A reported expiry wins over a declared `ttl`: the
source's `expires` (or, on `http`, a JWT's `exp`) first, then the source's
`ttl`, then the credential's `ttl`. A `ttl` only fills in for material that
reports none.

| Material's expiry comes from | When |
|---|---|
| the source's `expires` field, or a JWT's `exp` (`expires = {"jwt_exp": …}`, `http` only) | the response carries it, and for a JWT, its `exp` is usable |
| the source's `ttl`, counted from the acquire | the source reported none |
| the credential's `ttl`, counted from the acquire | neither did, and the source sets no `ttl` |
| nothing: a snapshot | none of the above. `exec` id_tokens included: only an `http` source that declares `jwt_exp` reads a JWT's `exp` |

`heph auth explain` shows both sides of the check under each source: `yields
<kind>` (or the fields, when they make no single kind, or "a kind known at
acquire"), then one line per presenter, `presented by <component>, which
accepts <kinds>`.

### Why `exec` has exactly one output format

The temptation is `format = "aws_process" | "gcp_executable" | "az_token"`. That
is cloud-specific parsing code living in heph. One generic JSON field map
expresses all three, and it is deliberately spellable — a tool heph has never
heard of is a BUILD file away rather than a pull request away.

### Which presets exist, and which deliberately do not

**Presentation presets exist**, because a presentation is a third-party wire
format with exactly one correct encoding — the AWS credential-process JSON, the
client-go `ExecCredential`, the Docker helper's three keys. Hand-rolling those is
how you get a subtly wrong one, and the set is closed because the number of such
formats is small and known.

**Core has no source presets.** `auth` ships no `heph.auth.vault()`, no
`heph.auth.op()`, no `heph.auth.aws_sso()`. That list has no end — every secret
manager, every cloud CLI, every internal tool at every company — and each entry
would be a workflow frozen into heph, ageing badly, for no gain over four lines
of `exec` with a field map. **A source is `exec` (or, for an endpoint, `http`
or `socket`) with a field map, or it is a target.**

**A vendor plugin may ship pure functions that write one for you.** The
command, the field map, the expiry key and the login command of a vendor's
CLI are conventions a user should not have to look up, so the vendor's plugin
can ship a BUILD function that returns the `heph.auth.exec(...)` (or `http`,
or `env`) source a user would have written, over a CLI the user declares as a
tool target. The function is pure: it reads no environment, runs nothing and
adds no source kind. What acquires is the generic source it returns, so the
expansion parses, keys and runs exactly as the hand-written form does, and an
engine test holds each expansion's resolution key to the hand-written one's.
The functions heph's own plugins ship are the next section.

Two functions declare a source of their plugin's own instead, for what no
generic source can do: `heph.aws.sso_account` keeps a sign-in (see
[Sources that sign in themselves](#sources-that-sign-in-themselves)), and
[`heph.gh.app_token`](plugins/gh.md#hephghapp_token) signs its requests with a
private key.

### Vendor functions

The `aws`, `gcp`, `k8s`, `oci` and `gh` plugins ship these. Each plugin's page
writes every one out as the source or presentation it returns (see
"Plugins"). A CLI comes from a tool target
you declare (`tools`, one address or a list), never from the host. A function needs its plugin's entry
in `plugins:` in `.hephconfig` (see "What to list in `plugins:`"); without it
the BUILD file is refused at evaluation, naming the plugin and saying to add
its entry:

```
auth/BUILD:3:18-36: heph.aws.sso_profile: no plugin named "aws"; plugins with functions: auth, fs, relocate.
A plugin's functions exist once the workspace configures it: add its entry to `plugins:` in
`.hephconfig`. See `heph inspect functions`
```

Every source function also takes `when`, `credentials` (but for
`heph.gh.app_token`, which runs no command to hand them to), `present` and
`hint`, copied onto the source as written (a given `when` or `hint` replaces a
function's default), and the ones that run a CLI take `bin`, the CLI's file
name in the tools (`run[0]` and each default `login` argv's first word). An empty
string is refused for `bin` and for every other optional text argument, rather
than read as "not given".

| Plugin | Its functions, written out |
|---|---|
| `aws` | [`sso_profile`, `ecr_login`, `process`, `web_identity`](plugins/aws.md#credentials) |
| `gcp` | [`access_token`, `token_env`, `workload_identity`](plugins/gcp.md#credentials) |
| `k8s` | [`exec_credential`](plugins/k8s.md#credentials), and why GKE and EKS need none |
| `oci` | [`docker`](plugins/oci.md#credentials) |
| `gh` | [`cli_token`, `job_token`, `actions_id_token`, `app_token`, `present`, `git`, `netrc`](plugins/gh.md#credentials) |
| `azure` | [`workload`](plugins/azure.md#credentials): an identity token as a `0600` file named by `AZURE_FEDERATED_TOKEN_FILE`, beside `AZURE_CLIENT_ID` and `AZURE_TENANT_ID` |

**`heph.auth.oidc(provider, …)` names its provider.** There is no default and
no detection: the provider is a reference, named the way every plugin
component is, `<plugin>.<name>`. `"auth.generic"` is auth's own (a token
named by `HEPH_OIDC_TOKEN` or `HEPH_OIDC_TOKEN_FILE`); every other is an
identity-token provider a plugin declares (`IdTokenProvider`: a local name
and one of the plugin's own functions), and `heph.auth.oidc` calls that
function through the function registry with the same arguments. The `gh`
plugin, for example, declares `actions`, referenced as `gh.actions`, as
`heph.gh.actions_id_token` (see [gh](plugins/gh.md#the-ghactions-identity-token-provider)).
A plugin declaring a provider whose function it does not export, a local
name outside the naming rule, or the same name twice, is refused when it
registers. A call naming no provider fails at BUILD evaluation, listing the
providers there are:

```
heph.auth.oidc names no identity-token provider: name one, as in
`heph.auth.oidc("auth.generic", audience = …)`; the providers are auth.generic, gh.actions.
A plugin's provider is `<plugin>.<name>`; `heph tool plugin list` lists the configured plugins
```

So does a reference no configured plugin declares, saying which half is
missing — the plugin, or the provider in a plugin that is configured:

```
heph.auth.oidc("gh.actions"): `gh.actions` would be the `gh` plugin's, and this workspace
configures no plugin `gh` with identity-token providers: add its entry (`path:` or `url:` of
its manifest) to `plugins:` in `.hephconfig`. The providers are auth.generic;
`heph tool plugin list` lists the configured plugins
```

The reference is the function's argument only: the source it returns
declares what it acquires (`auth.generic` is `{"kind": "oidc"}`, labelled
`oidc`, which reads the token from `HEPH_OIDC_TOKEN`, else the file
`HEPH_OIDC_TOKEN_FILE` names; `gh.actions` is gh's `http` source), so nothing
about the reference reaches a key.

<!-- tested: crates/builtins/src/plugincredential/functions.rs::{a_bare_oidc_is_refused_listing_the_providers, oidc_without_a_declaring_plugin_lists_the_providers}; crates/plugin/src/function.rs::an_id_token_provider_is_refused_unless_its_plugin_exports_it_once; crates/e2e/tests/credential.rs::{a_bare_oidc_is_refused_at_evaluation_naming_the_providers, a_github_actions_oidc_without_the_gh_plugin_is_refused_naming_it} -->

An `oidc` source dict has no `provider`: it selects nothing. A hand-written
`{"kind": "oidc"}` dict cannot call a plugin, so one that names a `provider`
(any value, `generic` included) is refused at parse and pointed at
`heph.auth.oidc("<plugin>.<name>")` and `heph.auth.oidc("auth.generic")`.

<!-- tested: crates/builtins/src/plugincredential/source.rs::{an_oidc_source_has_no_provider, an_inline_oidc_with_a_plugin_provider_points_at_the_function} -->

## Sources with dependencies

### A source can be a target

A source may be a plain target reference. The target produces the material as its
outputs; the credential presents them. Whether a referenced target is a producer
or another credential to delegate to is decided by its driver, so this needs no
syntax of its own.

```python
cf_fetch = target(
    name        = "cf-token",
    driver      = "bash",
    credentials = ["//auth:vault"],          # the fetch needs its own identity
    tools       = ["//tools:vault"],         # declared, not hoped for
    runner      = "//tools/devenv:runner",   # and it lives in the devenv shell
    cache       = False,                     # required of every credential source
    out         = {"credential": "cred.json"},
    run         = "vault kv get -format=json -field=data secret/cloudflare > $OUT",
)

cf_root = target(
    name    = "cf-root",
    driver  = "auth.credential",
    sources = [cf_fetch],
    present = {"env": {"CLOUDFLARE_API_TOKEN": "${token}"}},
)
```

Everything on that target comes free, because it is a target: the runner, tools,
deps, output collection, the sandbox, cancellation, process supervision, and the
project's rule that every subprocess goes through one exec seam.

Two constraints the form carries:

- **It has no cheap probe.** You cannot ask "is this applicable here?" of a target
  without running it, so a target source is selected by `when` rather than by
  probing. That sorts correctly: "am I in CI" is a `when`; "is the AWS CLI
  installed" is a probe.
- **Its outputs must not become cached artifacts.** A target used as a credential
  source is required to be `cache = False`, enforced at resolution, and it is run
  through `execute` directly with its output bytes taken into the credential store
  at `0600` — `cache_locally` is never reached and no artifact for it ever exists.
- **Its failed process is its own failure.** A producer that exits non-zero, is
  killed or times out is reported as a failing dependency is: its box is headed
  `✗ //auth:_producer · exit status 1`, and each consumer, which never ran, is
  skipped naming it (`--json` `outcome: "skipped"`, `root` the producer). Never
  `✗ //app:use · exit status 1`, which would say the consumer's command exited.
  The box reads as a dependency's: no `credential K via target(…)` line (its
  `reached by:` names the credential), and `log: none kept (credential
  material)` where a dependency's names `heph log`.
  A producer that fails before its process ends (its own credential lapsing,
  its approval refused) leaves its consumer the culprit.

**How a target's output becomes material:** by one convention, not by
configuration. An output group named `credential` is read as JSON and its
top-level keys become fields; every other group becomes a named file reachable as
`${file:<group>}`. Expiry comes from `expires_at`/`expires_in` in that same JSON,
or from the credential's `ttl`.

An inline `exec` source needs a `fields` map instead, and the asymmetry is
deliberate: a target's `run` can pipe through `jq` and shape its own output, so it
does not need one; a vendor's stdout is whatever the vendor decided, so it does.

### A source can need a credential

A source that shells out to a secret manager has to authenticate to the secret
manager. The wrong answer is a second, private notion of "how the credential tool
logs in". The right one is that a source declares `credentials`, presented to its
subprocess exactly as they would be to any consumer.

```python
heph.auth.exec(["vault", "kv", "get", "-field=token", "secret/cloudflare"],
               credentials = [vault_login])
```

Secret managers therefore need no source kind of their own and no preset: they are
`exec` with a field map, or a target when the tool lives in an environment.

A source may not need, directly or through other credentials, the credential it is
acquired for. Such a loop fails as `credential loop: //auth:a → //auth:b → //auth:a`,
in walk order from the first member reached. The failure belongs to the credential
whose source closes the loop (`//auth:b` here), and it points at that credential's
`sources`. The fix is usually a bootstrap credential that reads no state of its own.

### Does the produced file hold a secret?

That question decides whether a credential is involved at all.

- A file **with a secret in it** is material, and belongs to a credential —
  presented at `0600`, kept out of the build cache, deleted at run end. A Rancher
  kubeconfig, which embeds a bearer token, is this.
- A file that merely **says how to obtain a secret** is an artifact, and belongs
  to a target, with `transitive` carrying the credential it will need. A GKE or
  EKS kubeconfig — an endpoint, a CA, and a stanza naming an auth plugin — is
  this.

## Presentation

Three shapes, in preference order. What separates them is one thing: what happens
when a token expires while a target is still running.

| | Survives expiry | |
|---|---|---|
| `helper` | **yes** | heph writes a config file naming `heph __auth-helper` as the tool's own credential process. The tool calls back whenever it needs a fresh credential. No loopback server, no file rewriting, no background refresh task. |
| `files` | sometimes | Written by the host at `0600`, destroyed at run end. `${file:name}` resolves to the absolute path. Rewritten before expiry when the material has one (see "Refresh ahead" below); it survives expiry if the consuming SDK re-reads the file, and the runner does not pin it (see "A runner that pins the file" under "Refresh ahead"). |
| `env` | **no** | Static material handed over once. If it expires mid-target, the target fails. |

### Refresh ahead: files rewritten before they expire

A presented file of expiring material is rewritten in place before the
material in it expires, for as long as the run lasts. Nothing is declared:
it is on for every file that qualifies.

**What qualifies.** A file a presenter renders from material that has an
expiry: the source's own (an `expires_at`, a JWT's `exp` on an `http` source
that declares it) or the credential's `ttl`. A file qualifies only if its
bytes depend on the material: heph renders the presentation twice with two
dummy materials and keeps the files whose bytes differ, so a `helper`
kubeconfig or an `external_account` document, which name the helper and hold
no token, never arm anything. Material with no expiry arms nothing, and
neither does an `env` presentation. A run with nothing that qualifies spawns
no task and allocates nothing for it, and a cache hit runs no source and arms
nothing.

**When it refreshes.** One task per run serves every qualifying credential of
that run. Each attempt runs on its own, so a source that takes its whole
timeout delays no other credential's refresh. Let `L` be the material's lifetime (`expires_at − acquired_at`) and
`s = min(60s, L/2)` the skew margin. The refresh point is

```
expires_at − (s + min(L/4, 5 min)) − j
```

where `j`, in `[0, min(L/20, 30s))`, is a jitter derived from the run and the
credential, so many runs holding one token do not refresh in lockstep. A one-hour
token refreshes about 6 minutes before it expires, a two-minute one about
90 seconds before. Two attempts for one credential in one run are at least
**15 s** apart; a lifetime under 60 s (four floors) refreshes at that floor and
says so once (`short_lifetime`). If the point has already passed when the
run starts, the task tries at once while the target starts with the old file,
which is still usable.

A refresh is the source the first fetch chose, re-run as a lapse would re-run
it (see "The callback asks the run, not the chain"): the same `ttl`, kind
check and store key, never a walk of the chain and never a build. Before it
runs the source it takes a fresher store entry another process wrote, checked
before the credential's lock and again under it. Fresher means it expires
later than the material the run holds: the run's own entry, still in the
store, is never taken as the result, so a timer that fires before that
entry's own refresh point (its jitter moves it earlier) runs the source
rather than reporting `still_current`. One refresh runs per credential at a
time in a process, and at most four source commands at once across
credentials. A permit is taken around the source command only, under the
lock and after the store's second look: a refresh waiting on another
process's lock, or resolving a nested source's credentials, holds none. The
new file is written beside the old one and renamed over it, so a reader sees
the old bytes or the new ones, never a partial file. The rewrite reaches
nothing hashed: not the def, not `hashin`, not a stored artifact.

**A slow presenter.** A rewrite asks its presenters for the new files while it
holds no lock on the run's files, and takes that lock only to write them. So
a presenter that waits holds up neither the rewrite of another credential of
the run nor the end of the run:
- all the presenters of one rewrite together have 30 seconds. Past them the
  rewrite fails as `render_failed` and the old files stay;
- a run that ends drops the call and writes nothing more;
- a rewrite that newer material of the same credential overtook writes
  nothing;
- a document several credentials share (a netrc, a cloud CLI's config) is
  merged again when another credential's part of it changed meanwhile, up to
  16 times. Past them the rewrite fails as `write_failed`, and is tried again
  after the floor.

One limit stays. A presenter that waits holds one slot of the process's pool
for blocking work for up to those 30 seconds. The pool has twice as many slots
as the machine has cores and every run shares it, so many slow presenters at
once can still delay other runs. A second refresh of the same credential in
the same run waits for the first one's rewrite too.

A source that names credentials of its own is the heavier path. Like the
simple one it re-runs the resolution the run's first fetch kept, and reads
no declaration: a refresh never switches a running target to a declaration
it did not start with, and an edit made mid-run reaches the next run. (The
`declaration_changed` reason is no longer produced; it stays in the
`--json` and session formats so older recordings still read.) The source's credentials are then
acquired as a first fetch would acquire them, and the source re-run, the
whole of it bounded at 120 s (`timed_out` past it). A source that is a
target, or runs through a runner target, is never re-run mid-run: it would
need a build. The task reports `cannot_refresh` (`target_source`) once for
it and stops for that credential.

**When it fails.** The target keeps the old file until it expires; heph does
not fail the target for it. The failure is remembered against the store entry,
and the task tries again only once the entry changes (a `heph auth login`, or
another process's refresh). A target that starts later and needs the credential
once its material is no longer usable takes that failure as its own: it fails
with the same error a fetch of its own would, without running the source, until
the entry changes. So a source that recovers mid-run is not tried again by the
targets that start after it failed. A cancelled refresh is never remembered. Nor
is a failure that is not the source's answer: a `render_failed` is retried
with the next material at its own point, and a `write_failed`, or a nested
refresh past its 120 s bound (`timed_out`), after the floor; the files of
material already held are written again without running the source. If the
target then fails, its failure report names the credential, its files, the
reason (with the source's exit code), the old expiry (RFC 3339), whether the
target ended before or after it, and that reason's own next action. It
offers `heph auth login <addr>` only where a sign-in can help: a source that
needs one (`login_required`), or a source that declares a `login` whose
command failed (`source_exit`). The `failed` event then carries that command
as argv in `outcome.remedy`; it is empty for every other reason, a
`write_failed`, a `timed_out` and an `other` included.

**The event.** Each step is a `credential_refresh` build event, recorded in the
session and carried on the target's `heph run --json` entry as
`credential_refresh` (see `docs/JSON_OUTPUT.md`). It names the credential, the
consumer, the files, `via` (`file`: the run's task; `helper`: a tool that
called back; `env`: an environment variable holding a snapshot, on its
`snapshot_only` event), `from` (`source` or `store`, when it refreshed), the
old and new expiry, the attempt and the next one planned. Its `outcome.kind` is one of:

| `kind` | Meaning |
|---|---|
| `armed` | The task took this credential: once per run, with the first point, the lead and the floor. |
| `refreshed` | New material was adopted and the files rewritten. |
| `still_current` | The source gave material expiring no later than what the run holds; nothing rewritten. |
| `failed` | The refresh failed; `reason.kind` is `source_exit` (with `code`), `store_stamp_unchanged`, `cancelled`, `login_required` (with `command`), `timed_out`, `render_failed`, `write_failed` (the files were rendered but could not be written: a full disk, a permission), `file_pinned`, `declaration_changed` (no longer produced, read in older recordings) or `other` (a failure with no kind of its own, such as the store refusing the write or the material failing its kind check; the log's message says which). |
| `busy` | Another process held the credential's lock past its bound; retried after the floor. |
| `cannot_refresh` | The source cannot be re-run mid-run (`target_source`: a target or runner-target source; `no_sandbox`; `no_source`; `not_held`: nothing held records how the material was acquired, so there is no resolution to re-run; `during_sign_in`: the holder is a `heph auth login` command, served only what was acquired before the sign-in took its state's lock). The task stops for this credential. |
| `short_lifetime` | The material lives under 60 s: refreshes are paced by the floor. |
| `snapshot_only` | Material that cannot be refreshed in place; `reason` says which: |
| ↳ `reason: file_pinned` | A presented file the runner bind-mounted (see "A runner that pins the file" below): rewriting it failed with `EBUSY`. Reported once; the file is not rewritten again. |
| ↳ `reason: env` | An environment variable holds material that expires within 15 minutes, or within the target's `timeout`. Reported once when the run starts, with a warning naming the variables. |
| ↳ `reason: runner_pinned` | The files were rewritten, but the target runs through an exec runner that keeps the files it started with (see "A runner that pins the file" below): the target keeps the old token until it expires. Reported in place of `refreshed`, with one warning per credential; unlike `refreshed`, a repeat collapses. |
| `stopped` | The run ended: the task stopped. Counts `attempts`, `refreshed` and `failed` over the run; `refreshed` counts only rewrites the target sees, so not a `runner_pinned` one. |

A repeat collapses: an attempt whose outcome (its reason included), `via`
and `from` are those of the last event for that credential is not emitted
again; times and the attempt count do not tell two attempts apart.
`refreshed` never collapses, since each carries its new expiry, and
`stopped` counts every attempt, collapsed or not. The event and its warnings
carry no material. A failed target's record keeps the last 32 of its events
(`heph inspect failure --json`'s `credential_refresh`, see
`docs/FAILURE_OUTPUTS.md`).

**Predicting it: `heph auth explain`.** `explain` says what refresh ahead
would do for a credential (`refresh:` and `expires` lines; `refresh` and
`expiry` in `--json`, see `docs/JSON_OUTPUT.md`): `file_rewrite` with the lead
and the point, `on_demand` when a helper fetches on each call, or `snapshot`
with why (no expiry, and the JWT's reason when the source reads one; no
presented file carries the material), and where the expiry came from
(`source`, `ttl` or `jwt_exp`). It computes this with the function a run's
timer uses, over the same two dummy renders, and writes nothing. It predicts
only from material already held, by this process or by the credential store
(`from: process|store`). `explain` acquires nothing. Before a run or
`heph auth login` has acquired the material, and for material the store
never keeps (an `env` source's, an Actions id_token), it says "not predicted:
nothing holds the material yet" (`--json`: `mode: not_predicted`, `reason:
nothing_held`). A credential whose source names others is keyed on their
keys: `explain` computes each from its declaration and the source its walk
chooses, as acquiring it would, and looks the entry up under the result.
When the store holds material for the credential but not under that key, or
the key cannot be computed (a parent whose chosen source is a target, or a
target source), it says the key depends on those credentials, which it does
not acquire (`reason: depends_on_parent`, with `parents`); a parent whose
material derives from the environment keys its children on a digest only
acquiring it gives. A presentation it cannot render without a build is
`not_predicted` with `render_failed`, the expiry still given. It is a
prediction, not a guarantee: a runner that pins the file or a tool that
reads it once is not visible to it.

**What it does not cover.**

- **A runner that pins the file.** A runner that copies the auth directory,
  or bind-mounts one file, pins the old inode. That target keeps a snapshot.
  Each runner says whether it pins (`pins_presented_files`; the builtin
  `local`, `wrap` and `session` runners and the `oci` runner do not, and a
  runner that does not say is taken to). Through one that pins, a rewrite
  still happens but is reported `snapshot_only{runner_pinned}` rather than
  `refreshed`, and `stopped` does not count it. A rename that fails with
  `EBUSY` marks the file `snapshot_only{file_pinned}` once and stops
  rewriting it. See `docs/EXEC_RUNNERS.md` (R-E3).
- **An SDK that reads the file once** keeps the token it read. Refresh ahead
  rewrites the file; it cannot make a tool read it again.
- **Environment variables are snapshots.** Every variable holding material is
  handed over once. The Terraform (and OpenTofu) google provider's
  `GOOGLE_OAUTH_ACCESS_TOKEN`, for one, is a snapshot: an apply that outlives
  the token fails with it expired. `heph.gcp.token_env()` presents it empty
  for that reason, and serves the token through ADC; only
  `token_env(adc = False)` sets it.
- **A run without log capture** (an invocation run, such as an
  interactive rollout) keeps the scrub needles it started with for the
  terminal and the session recording: a refreshed token the target itself
  prints there is not scrubbed. Its failure scrub still learns every
  refreshed token.
- **A token more than four refreshes old leaves the live redaction sets.**
  Each set keeps, per credential, the current token and the previous
  four. A value the target was handed when it started stays scrubbed for as
  long as any credential of the run still holds it: an environment variable's
  snapshot keeps its token scrubbed even after another credential handed the
  same token refreshes past it. Otherwise a target that prints a token older
  than four refreshes later, or writes it into a `failure_out` file, has it
  recorded in clear. A log the run hands back at its end is scrubbed of the
  tokens refreshes retired as well, the last 64 of them. Lines already
  written were scrubbed when they were written.

### Where the files go, and why the path is load-bearing

Presentation files live at `<sandbox_dir>/.heph/auth/<addr>/<name>` — a sibling of
the workspace directory, **never inside it**. This is not tidiness. Output
collection is rooted at the workspace directory and packs every regular file it
walks, and unlike a scratch mount (a symlink to an absolute path, which the
artifact packer refuses) a token file is an ordinary file that would pack
silently, land in the local cache, and be pushed to the shared remote
automatically.

Two more rules fall out of the same reasoning. The directory is named by the full
sanitized *address* rather than the target name, so two credentials called `aws`
in different packages cannot collide. And it is deleted at run end regardless of
outcome — a failed target's sandbox can be kept for inspection with
`--keep-failed-sandboxes`, and its log is what makes it useful, not the token. A
target whose outputs are credential material has its failed sandbox removed even
under that flag. At run end the refresh task stops first (its `stopped` event is
the run's last), then the helper socket closes, then the files are closed to
rewrites and removed on the blocking pool: a rewrite already writing finishes
first, none starts after, and no runtime thread waits on it.

### The callback asks the run, not the chain

A helper runs **inside the target's sandbox**, where the environment is cleared,
`PATH` is the sandbox's, and there is no `HOME`. A callback that re-walked the
chain would therefore probe a different environment and could pick a *different
source* — on a GitHub Actions runner, concretely: the host wins on
`heph.gh.actions_id_token`'s request, the callback finds no OIDC endpoint, falls through to
`exec(aws)`, and the build runs against whatever ambient identity the runner
happened to have. That is the exact accident the chain exists to prevent, arriving
by the back door.

So the helper decides nothing. `heph __auth-helper` is a thin client: it loads no
engine, no plugin and no workspace, reads no `HOME`, and holds no material. It
forwards the calling tool's operation and stdin to the heph process running the
target, and passes the answer to stdout byte for byte. Every generated config
names it like this:

```
heph __auth-helper <presenter> --socket /tmp/heph-<uid>/cred-<pid>-<n>.sock --token <token> [<op>]
```

`<presenter>` is the presenter component (`gh.git`, `oci.docker`, `aws`, …)
that rendered the presentation and answers for it; `<op>` is whatever the
calling tool appended (`get`, `store`, `erase`, …). The client forwards every
operation as it came: it does not know which protocol it is speaking, nor
which operations write.

**The socket.** Each running target that presents at least one credential
through a helper gets one Unix socket from the main heph process, however many
such credentials it presents. It lives in `/tmp/heph-<uid>/`, a `0700` directory
of this user (vetted on every use: a symlink, or a directory someone else owns or
can enter, is refused). `/tmp` rather than `$TMPDIR` because a socket path must
fit `sun_path` — 104 bytes on macOS, 108 on Linux, the smaller is the budget on
both — and a path that would not fit is refused, naming the limit, never
truncated. The socket is closed and unlinked when the target's run ends: it
exits, is cancelled, or is abandoned on a timeout. A stale file left at the same
name by a process that died is replaced.

**Who may ask.** The host checks the connecting process's uid against its own
(as the kernel reports it, before reading anything), then the token. A token
names one credential of one target and is compared in constant time; another
target's token is unknown to this socket, which serves only its own. The token
is not material: it is worthless once the run ends. A socket serves at most 32
connections at once, so a target cannot make heph hold unbounded descriptors,
and a connection that says nothing for 10 seconds is dropped.

**What it answers with.** The current material: the credential's in-memory cell,
when it holds usable material from the source the host chose, else what was
presented to the target, else a **refresh** from that source and **only that
source**, run by the host in its own environment, one at a time per credential.

A refresh starts from the resolution that produced the presented material,
which the material keeps: the same source, the same key, the same credentials
the source needs. It walks nothing, probes nothing and resolves nothing, so it
never picks another source and never waits on a target. It reads and writes the
store entry the first acquire did, with the declaration's `ttl` for material
that reports no expiry. The credentials the source needs come from their own
cells, the store, a fetch of them already running, or their own kept
resolutions, in that order, again with no walk. It holds nothing while it
waits, takes no permit, and uses no clock of its own. It joins the fetch of that source
already running in the process, if there is one, rather than starting a
second: a refresh that arrives while a walk runs that source answers with
what the walk stored.

Only an inline source's command, without a `runner`, refreshes this way. A
target source, a credential delegating to another, a command under a runner,
or material with nothing kept for it (or for a credential its source needs)
is refused with a typed `RefreshCannot` naming the credential. Running those
again needs a new walk, which only a new run makes. When a source's command
fails while a refresh it asked for through its own helper could not answer
(refused so, or still pending when the command ended), the failure is a typed
`NestedNotMaterial` naming that credential. Reading the cell never waits on
another frame's fetch, so valid material is served while a fetch runs. The
presenter the helper names renders
the answer and matches the request (the git host, the Docker registry)
against the declaration; a socket refuses a helper naming any other
presenter than the one the credential is presented through. The helper answers
through the run's hold on the credential, the same one its task refreshes
through, so a refresh the helper asked for and one the task made are one.

**Nothing on disk.** No file anywhere — sandbox, workspace, `<home>` — holds
material for a helper presentation. What the helper prints goes to the calling
tool's stdout and nowhere else.

**When it fails.** A helper that cannot be answered exits 1 with the reason on
stderr and nothing on stdout, because every one of these protocols reads stdout
as a document and an empty one as "no credential". Called after its target has
finished, it says the socket answers only while that target runs — a write
operation included. Called with no `--socket`, it says so. `--pin`, which an
older heph wrote into the configs it generated, is refused: re-run the target.

**Writes are the presenter's.** A tool also tells its helper about a
credential it stored or found rejected (git's `store` and `erase`, Docker's
`store` and `erase`). Those reach the presenter like any request, and it
answers them: `gh.git` and `oci.docker` answer with nothing and change
nothing, since the material is the chain's, not the tool's. A write may
refresh lapsed material first, as a read does.

**Containers.** A tool running inside a container cannot reach the socket on
the host, so a helper presentation does not work there. It never did: the
generated configs name the host's heph binary, which a container does not have.
Present a container's credentials as `files` or `env`.

### Writing a helper presentation

`helper` names the presenter component that renders it and answers the
callback. A dict names it under `presenter`, and the rest of the dict is that
presenter's config; a string is the shorthand for a presenter that takes no
config:

```python
present = {"helper": {"presenter": "gh.git", "hosts": ["github.com"]}}
present = {"helper": {"presenter": "aws", "profile": "ecr"}}
present = {"helper": "k8s.kubernetes", "files": {"kubeconfig": "..."}}
```

`auth` reads nothing but `presenter`: the config is opaque to it, goes to the
presenter as written, and is part of the source's resolution key in canonical
(sorted) form.

The config is typed all the same, from the presenters themselves. Each
presenter declares the settings a helper naming it takes, each with its type
(`PresenterDecl::helper_fields`: a string, a bool, an int, a list of strings,
or one of a set of strings), and the engine types `helper` — in every
signature and driver schema holding one — as one shorthand and one dict per
registered presenter, the dict holding exactly that presenter's settings. So
a key the named presenter does not take, or a value of the wrong type, fails
evaluation naming the argument and the key (``argument `present` expected
…, got map (`helper.bogus`: unknown field)``), and the editor flags it as it
is typed. The `presenter` key picks the dict that judges the rest. A helper
naming a component no registered plugin has is left open, so that resolving
the credential can name the plugin to configure. A vendor function's
`present` argument is that same type (`declare::presentation_ty`, which names
it for the host to define, across the plugin ABI too), and a function that
presents through its own plugin's presenter (`heph.oci.docker`, `heph.gh.git`,
`heph.aws.process`, `heph.k8s.exec_credential`, …) declares exactly that
presenter's dict as its return type (`declare::presentation_ty_with` over
`helper_dict_ty`), so its unit tests hold what it returns to what its
presenter takes.

The presenter still checks its own config when the credential is parsed, so
a missing setting or a value it cannot render fails there, in the
presenter's words, on every machine. `heph tool plugin list` lists the
presenters a workspace has. Errors name what to write instead:

- no `presenter` key, an empty one, or a value that is neither a string nor a
  dict;
- a `dialect` key, the spelling before presenters were named: name the
  component instead;
- a presenter no configured plugin provides (see "A presentation needs its
  plugin configured");
- `auth.template` or `auth.netrc`, which are what `env`/`files` and a
  `netrc` render through, not helpers.

The `heph.auth.*` presets below write these dicts for you, and are the usual
way to spell one.

### The helper presenters

One hidden subcommand, answering for whichever presenter the presentation
names. Each protocol is a third-party grammar heph must produce byte-exactly,
so each presenter has a pinned conformance test.

| Presenter | How it is presented, and its wire shape |
|---|---|
| `aws` | [docs/plugins/aws.md](plugins/aws.md#the-aws-presenter-and-the-aws-kind) |
| `gcp` | [docs/plugins/gcp.md](plugins/gcp.md#the-gcp-presenter) |
| `oci.docker` | [docs/plugins/oci.md](plugins/oci.md#hephocidocker-and-the-ocidocker-presenter) |
| `gh.git` | [docs/plugins/gh.md](plugins/gh.md#the-ghgit-presenter) |
| `k8s.kubernetes` | [docs/plugins/k8s.md](plugins/k8s.md#the-k8skubernetes-presenter) |

Each presenter belongs to the plugin that owns its format, and needs that
plugin in `.hephconfig` (see "Sources and presenters are plugin components").
The same presenter renders the files a target is given and answers the helper,
so the two cannot disagree. Before presenters were named, a helper named a
*dialect* (`"dialect": "docker"`); the dialects are gone, and the old
shorthands are now the components above: `"docker"` is `"oci.docker"`,
`"git"` is `"gh.git"`, `"kubernetes"` is `"k8s.kubernetes"`.

### A presenter's HTTP listener

Some tools take a credential only from an HTTP endpoint they are pointed at
by a variable or a file, not from material handed to them directly. A
presenter serves one by declaring a `listener` (`PresenterDecl::listener`: the
request headers it wants handed to it, and whether it wants the body). The
protocol is the presenter's. The host knows only that it is HTTP/1.1.

- **Who binds it.** The host. For each credential a run presents through such
  a presenter (as its `helper`), it binds `127.0.0.1` on a port the kernel
  picks, and mints a random secret for it. A plugin cdylib has no reactor to
  serve one from. One presentation serves at most one listener: a second
  presenter declaring one on the same presentation is refused.
- **What the target sees.** The address, `127.0.0.1:<port>`, and the secret
  reach the presenter's `present` (`PresentRequest::listener`), which renders
  them into its declared `env` and `files`. So they pass every check any
  presented value does: declared names only, no content selector, no clash
  with the target's own `env`. Like all presented values, they reach no hash,
  so a port and a secret that move on every run move no key. A presenter
  that declares a listener refuses to present when the host hands it none.
  The secret is scrubbed from the run's log.
- **What the host checks of every request.** Its `Host` is exactly the bound
  `127.0.0.1:<port>`, or it is refused (403) before any material is fetched:
  a web page that rebinds its own name to 127.0.0.1 is same-origin with
  itself, so a header the presenter requires does not stop it, but the
  `Host` it sends does. And nothing is answered once the run has ended.
- **The presenter judges a request before any material is fetched.** The
  method, the path, the query, the declared headers, the body when declared
  (at most 64 KiB, else a 413) and the listener's secret go first to the
  presenter's `admit`, with no material. It admits the request, or refuses
  it with an answer the host writes back at once: a refused request starts
  no refresh of the credential, runs no source, and gives its connection
  back as soon as it is answered. An `admit` that fails is a 500, nothing
  fetched either. A presenter that does not implement `admit` admits
  nothing: every request to its listener is that 500, so leaving the
  judgement out fails closed. One whose protocol carries nothing to check
  admits every request in its own code, and so lets any local process make
  the run refresh.
- **What an admitted request reaches.** The same request goes to the
  presenter's `serve`, with the credential's current material. That
  material comes from the run's live hold, exactly as
  the helper socket reads it: valid material is served as held, lapsed
  material is refreshed from the source the host chose (once for every
  request waiting on it), and a failed refresh reaches `serve` as its reason
  (`material_error`). A client that closes its connection while that refresh
  runs does not cancel it. The host writes back the status, headers and body
  `serve` answers, bounded like a render. A presenter error, an over-long
  answer or one that is no valid HTTP response is a 500 that names the
  credential and the presenter. Each request is logged at debug (credential,
  presenter, method, path, status; never a body).
- **What `serve` must never answer.** Anything that selects content: a
  project, a region, an account to work in. Those are the consumer's hashed
  inputs, and a presentation reaches no hash. The host cannot check what an
  answer means, so the rule is the presenter's to keep: answer what the
  protocol needs to hand over the material, and refuse everything else (404),
  as `gcp.adc` does.
- **How long it lives.** As long as the helper socket: owned by the run's
  frame, closed when the run exits, is cancelled or is abandoned on a timeout.
  It refuses at once when the frame lets go; its connections, a request
  waiting on a refresh or an idle one, are cut at the runtime's next poll of
  them, and the port is released. At most 32 connections at once, 10 seconds
  to send a request's headers, and one answer per connection.
- **Who may ask. Anyone on this machine, while the run lasts, unless the
  presenter requires the secret.** The helper socket checks the caller's uid
  and a per-credential token. A TCP port carries no uid. A presenter whose
  tool reads a file can render the secret into it and refuse a request
  without it in `admit`, as `gcp.adc` does: then only a process that can
  read that file (the target, anything it runs, another process of the same
  user) can get the material, or make the run refresh it. One whose tool sends nothing heph could hand it can only
  require what the real endpoint requires (a header, say), which stops a
  proxied request but not a local process: any local process, any user's,
  could read the token from it, on a laptop or on a shared CI runner alike.
  Whatever the presenter requires, a local process can deny the run its
  token by holding all 32 connections open, each for up to the 10 seconds
  a request's headers may take (and, to a presenter reading bodies, 10 more
  for the body); a request the presenter refuses holds one no longer than
  that, since no refresh runs for it.
- **Runners.** A run's process has to reach each endpoint its credentials
  are presented through on this host: a listener on its loopback, and the
  helper socket when the rendering hands the target the helper (a shim, or
  the helper's token in an env value, a file or a section entry; a helper
  registered but never handed over needs no route). Before the command
  starts, heph asks the target's runner, for each such endpoint, whether a
  process inside it can reach it (`ExecRunner::route_to_client`,
  [docs/EXEC_RUNNERS.md](EXEC_RUNNERS.md#the-builtin-runners)). A target
  with no runner runs here and reaches them. When the runner says it has no
  route, the run is **refused** before anything runs, and nothing is cached:
  the error names the target, the credential, the presenter, the endpoint,
  the runner and its reason, followed by the presenter's remedy when it
  declares one (`ListenerDecl.unreachable_hint`; `gcp.adc`'s names
  `adc = False`), and the failure record carries the same facts typed
  (`client_unreachable`, also in `heph run --json` and `heph inspect
  failure --json`). Only the first endpoint without a route is named.
  heph sets up no route itself (no proxy) today: a runner either reaches
  the endpoint directly or the run is refused. A runner that does not
  answer, a runner whose target fails to resolve, and an answer heph cannot
  read are all taken as no route. The answer is the runner's at run time
  and reaches no hash.

| Presenter | What it serves |
|---|---|
| `gcp.adc` | an `external_account_authorized_user` token endpoint, first in Application Default Credentials' search: [docs/plugins/gcp.md](plugins/gcp.md#laptop-application-default-credentials) |

### Template vocabulary

| Token | Resolves to |
|---|---|
| `${<field>}` | a material field, by name |
| `${netrc:<field>}` | a material field as one netrc token: refused when it is empty, holds whitespace or starts with `"`, naming the field and never the value |
| `${file:<name>}` | the absolute path of a presented file |
| `${helper:command}` | absolute path of the heph binary |
| `${helper:args}` | the argv tail naming the presenter and this credential (needs a `helper` on the presentation) |
| `$$` | a literal `$` |

Substitution is single-pass, so material containing `${` is never re-interpreted.
An unknown name is a loud error naming the credential and the field.

## Sources and presenters are plugin components

A source kind and a presenter are components of a plugin, registered and named
like its drivers (`<plugin>.<local>`). The engine walks the chain, keeps the
material, writes what a presenter rendered and answers the helper, but it
reads no format and spawns nothing itself: a source runs its commands through
the host's exec runner, and a presenter returns bytes the host writes.
`tests/root/vendor_word_gate.rs` fails the build when an identifier or string
in a generic crate (the engine, the SDK, the ABI, the config, the builtins,
the binary) names a vendor, or when the `auth` plugin registers a function,
parameter, presenter, kind or source named after one, outside a short
allowlist that gives each entry's reason.

**Sources.** `auth` registers the generic kinds as `auth.env`, `auth.file`,
`auth.exec`, `auth.passthrough`, `auth.oidc` (`auth.generic` only), `auth.http`
and `auth.socket`. It names no vendor's endpoint or environment: the same
gate fails on one. A vendor's source is a function of the vendor's plugin
that expands to these (see "Vendor functions"). The BUILD surface is
unchanged: `heph.auth.exec(...)` is still how a source is written, and a
source's resolution key keeps its bytes (a golden test pins every kind and
preset), with two exceptions. A presentation with a `helper` (`aws_process`,
`github`, `docker`, `git`, a kubeconfig template) moved its key once when a
helper started naming its presenter component, so those credentials
re-acquire once after the upgrade; and the Actions identity token's key
(`heph.auth.oidc("gh.actions")`, once spelled `"github_actions"`) moved once
when it became the `gh` plugin's `http` request.

**A source receives the registered kinds typed.** A material kind is a
component a plugin declares (see "Material kinds"), so a source that declares
its yield by name (`kind = "aws"`) looks it up among the kinds registered in
this workspace. The host hands them over as an argument, not inside the
source's config: `CredentialSource::yields(config, kinds)` at parse, and
`SourceContext::kinds()` while probing and acquiring. None of it reaches the
source's resolution key, and a kind no configured plugin declares is refused
by name.

**A call may wait.** Inside heph every call to a source or a presenter is
asynchronous, except reading its name and its declaration and asking a source
for its `SignIn` handle. For each of them:

- a cancelled run stops waiting, and the call is dropped with the wait, which
  stops a command it started through the host. The run starts no other call. A
  source's acquire that other runs wait on too is dropped only when the last
  of them has stopped waiting;
- a panic fails that call alone: the error names the component
  (``credential source `acme.sso` panicked``) and repeats nothing of the
  panic's text. A probe's is a skip, as any error of a probe is;
- a source's sign-in (`SignIn::decl`) is asked once per component and config,
  however many runs and declarations need it. Only an answer is kept: after
  an error, or a cancel of the run that asked, the next one asks again.

Only three kinds of call have a deadline. A probe and the question `heph auth
status` puts to a source that signs in itself have 30 seconds. An acquire has
the source's own `timeout` and 10 seconds more, or five minutes for a source
that runs no command. The presenters asked to rewrite a run's files ahead of
their expiry (see "A slow presenter") have 30 seconds for the whole rewrite.
Any other call is waited for until it answers or the run is cancelled.

**Presenters.** Each wire format belongs to the plugin that owns the format:

| Presenter | Plugin | Presents |
|---|---|---|
| `auth.template` | `auth` (builtin) | `env` and `files` templates |
| `auth.netrc` | `auth` (builtin) | `heph.auth.netrc`'s merged netrc |
| `gh.git` | `gh` | the git credential helper, `heph.gh.git`, and the helper half of `heph.gh.present` |
| `aws` | `aws` | the AWS credential process, `heph.aws.process` and `web_identity`, and the per-consumer merge of every AWS credential into one config |
| `gcp` | `gcp` | the executable credential source of an `external_account` file |
| `k8s.kubernetes` | `k8s` | the client-go `ExecCredential` |
| `oci.docker` | `oci` | the Docker credential helper, `heph.oci.docker` |

A presenter is named like any component: `<plugin>.<local>`, or the bare
plugin name when the plugin registers it with no local name. `aws` and `gcp`
each have one presenter and leave it unnamed, so a `helper` names it `"aws"`
or `"gcp"`; `gh`, `k8s` and `oci` name theirs after the format they write.

`auth` keeps only the two generic presenters. Each vendor preset is a BUILD
function of the plugin that owns its presenter, and needs that plugin
configured. They left `heph.auth` with no forward, so a BUILD file still
calling an old name fails as an unknown function
(`` heph.auth.aws_process: plugin "auth" has no function "aws_process"; available: … ``):

| Was | Is |
|---|---|
| `heph.auth.aws_process` | `heph.aws.process` |
| `heph.auth.aws_web_identity` | `heph.aws.web_identity` |
| `heph.auth.gcp` | `heph.gcp.workload_identity` |
| `heph.auth.github` | `heph.gh.present` |
| `heph.auth.git` | `heph.gh.git` |
| `heph.auth.docker` | `heph.oci.docker` |
| `heph.auth.azure_workload` | `heph.azure.workload` |

Signatures and returned presentations are unchanged, so a credential's key
does not move. `heph.azure.workload` presents through `auth`'s template
presenter (the `azure` plugin has none of its own), but it is the `azure`
plugin's function, so it needs that plugin configured all the same.

**A presenter checks its own config.** `check` runs on each presentation's
slice of a declaration when the credential is parsed, before anything is
acquired: it refuses a config the presenter cannot render (an unknown key, a
`${read://…}` where a literal is needed, a template naming nothing it holds),
in its own words. It also returns the **claims** that presentation makes on a
consumer — keys such as an AWS profile name — and the host enforces them
without knowing what they mean:

- two credentials of one consumer may not claim one key of one presenter; the
  presenter supplies the sentence that says why;
- a presenter that declares `uniform_claims` needs every source of one
  credential to make the same claims, so a tool does not select a different
  identity depending on which source won;
- a presenter that declares an `env_claim` names the environment variables
  through which a tool reads its identity without it: a presentation setting
  one in `env` counts as presenting through that presenter (making the claim
  the declaration names, if any), and may not sit beside a presentation
  through it, in the same presentation or on another credential of the
  consumer.

The AWS rules under [Two AWS accounts on one target](plugins/aws.md#two-aws-accounts-on-one-target)
are the `aws` plugin's claims, for example, `oci.docker` claims each
registry it lists and `gh.git` each host; nothing in the host or in `auth`
knows them.

### Sources that sign in themselves

A plugin may register a source kind that keeps per-user state and drives its
own sign-in, where an `exec` source can only name `login` argvs
([`heph.aws.sso_account`](plugins/aws.md#hephawssso_account) is one). A vendor
function declares it with a dotted kind:

```python
{"kind": "<plugin>.<name>", "config": {...}, "tools": ["//tools:cli"], "present": ...}
```

A dotted `kind` is always a component source: no builtin kind will ever
contain a dot. An unregistered component is refused when the credential is
parsed, as an unknown material kind is. `config` is the plugin's and opaque to
core; it is keyed with every map's keys sorted, at every depth, by an explicit
walk, so no `serde_json` feature a dependency turns on can re-key it. A
deferred reference anywhere in it is refused. `tools` are staged and resolved
as an `exec` source's are.

**The seam** (`hplugin::credential::source`): the source returns a `SignIn`
from `CredentialSource::sign_in`. Its `decl(config)` runs at parse, from the
config alone, and names the parts the state is keyed by (`SignInDecl.state`)
and the host variables its commands may see (`pass_env`, below). Its
`login(ctx, config, req)` runs only under `heph auth login`, with a
`LoginContext`: `run_interactive` (a command with the terminal handed over,
which returns how it exited) and `choose` (a choice among options, answered by
the host's policy). Every context, a build's included, offers `state_dir`,
`state_read`, `state_write`, `state_remove` and `choice` (the stored answer
only). `run_interactive` and `choose` answer a typed refusal to any caller but
a login, so a build can never reach a prompt. A refusal the host makes (a
choice it cannot ask, a path it refuses) ends the plugin's call with that
typed error: a source cannot catch it and fail later under its name. Across
a cdylib these are source ids 4–5 and context ids 6–12 (see "ABI").

**State.** Each signing-in declaration has a directory under the user's heph
home, `~/.heph/auth-state/<digest>/` (0700), where the digest covers a
state-layout version, the component and the declared parts. Nothing a BUILD
file writes becomes a path component. It is per user and shared by every
checkout and workspace: one sign-in serves them all, and one logout signs out
of all of them. An unset `HOME` fails the source, naming it. The plugin reads
and writes it only through the host: paths are `/`-separated parts of
`[A-Za-z0-9._-]`, never `.`/`..`, never a link below the directory, at most
1 MiB a file, written atomically at 0600. `meta.json`, `choices.json` and
`generation` are the host's, and `tmp/` is the source's scratch, which the
host empties before and after every login, however it ends.

Each host-owned file carries a `"format"` (1 today). A newer heph that
changes them adds a migration from each older format to the next: a reader
upgrades an older file in memory, and a login, which holds the state's lock,
writes the upgrade back (each file atomically) before it goes on, so an
upgrade of heph never costs a re-login. A format newer than heph knows is
refused, never read as empty, overwritten or downgraded; `heph auth logout`
starts over. A field an older file can lack and read as empty (the
scopes' generations in `generation`) is not a format change and needs no
migration, and a migration rewrites a file's JSON, so a step keeps every
field it does not name. Only a change to what the digest covers moves the
layout version, which orphans every state.

What the vendor tool writes there is its own sign-in, in its own format: the
AWS CLI's SSO token cache (`home/.aws/sso/cache/`, see
[aws](plugins/aws.md#what-heph-writes-and-where)) holds the session's refresh
token in plaintext, exactly as that CLI keeps it outside heph, and it stays
until `heph auth logout`. heph does not encrypt it: the tool has to read it.
An `exec` source over a vendor CLI (`heph.gcp.access_token`, whose gcloud
keeps its credential database in `~/.config/gcloud` or `CLOUDSDK_CONFIG`)
leaves the tool's sign-in wherever the tool keeps it; heph neither moves nor
marks it. heph's own store holds only acquired material, short-lived by rule
(see [What is on disk](#what-is-on-disk)): no source hands a vendor refresh
token to the engine as material.

**The generation.** Random values the host keeps beside the state: the
session's, and one per choice scope (an AWS account, say) a login has
signed in. A source's sign-in declares the scopes its material depends on
(`SignInDecl.scopes`), and the host refuses a choice, or a read of a stored
one, in any other scope. Login replaces its declared scopes' generations
under the state's lock before its first change and again however it ends:
signed in, failed or cancelled. It replaces the session's too, which moves
every credential on the state, when it may have changed whose session it
is: it re-authenticated (`--force`, or a session the re-check found
failing), the state was signed out, it ran an interactive command (a human
signed in to something, maybe as someone else; the session's moves as the
command starts, and again at the end), or it did not finish. So
choosing a role for one account, or `--rechoose` of it, leaves the other
accounts on the same session served from the store. A build reads the
generations once per state per run, before the material store and before
the source runs, and the store's key for a signing-in source covers the
session's and its declared scopes', beside the keys of the credentials it
was derived under. So material, derived credentials
included, minted before a re-login or a logout, or by another run while a
login was under way (from the state as it was), is never served from heph's
store after that login or logout ends, and a login landing mid-run cannot
give two consumers of one run two keys. That promise covers heph's store,
not a cache the vendor tool keeps in the state. Two accepted exemptions:

- **A killed login.** A login process killed outright (SIGKILL, a crash)
  runs nothing on its way out, so the generations it set before calling the
  source stay current until the next login, and material another run minted
  under them during the login can be served until it expires. `heph auth
  login --force` (or `heph auth logout <addr>`, or `--all`) ends it.
- **A vendor tool's own cache across a login (X9).** A build's acquire runs
  the source's command without the state's lock; only a login holds it. A
  source that clears the tool's cache when it signs in (the AWS CLI's role
  cache, `home/.aws/cli/cache/`, see [aws](plugins/aws.md#what-heph-writes-and-where))
  clears it once, after the login command. A CLI run that started under the
  old sign-in and overlaps the login can write the old identity's role
  credentials back into that cache after the clear, and the next acquire,
  under the new generation, is handed them by the CLI until they expire (the
  permission set's session duration, one hour by default). Taking the lock
  on every acquire would hold every build on that state behind an
  interactive login. To end it at once, run `heph auth logout <addr>` and
  sign in again while no build is running.

No `generation` means signed out: the build
fails with `heph auth login <addr>` before any store lookup, whatever else
the directory holds, and the next login empties it first. No other source's
key moves. Nothing about the state, the generation or a choice reaches a
target's cache key, def hash, environment or argv: a target whose output
depends on the identity says `cache = False`, as for every credential.

**Commands.** A source's commands, its sign-in command included, run with
the acquire allowlist, then its tools' `transitive` env (the kept sandbox's,
set as for an `exec` source's tools, so a login and an acquire run the CLI
alike), then the
variables its `SignInDecl.pass_env` names, as set on the host (transport
settings such as a proxy or a CA bundle, never identity, and in no key:
material acquired with them is stored and served whatever they are the next
time, so a variable that selects an identity must never be named there),
then the source's own `env`. A login adds the display variables (`DISPLAY`,
`WAYLAND_DISPLAY`, `BROWSER`, `XDG_RUNTIME_DIR`, `DBUS_SESSION_BUS_ADDRESS`,
`XDG_DATA_DIRS`, `XDG_CURRENT_DESKTOP`, and `XDG_CONFIG_HOME`/`XDG_DATA_HOME`
defaulted to the real home's) under the tools' env, so a browser still opens
when the source points `HOME` at its state; its cwd is the state directory. Nothing else of the
user's environment reaches it: a stray variable that selects an account in the
vendor's CLI would sign in to the wrong one.

**Choices.** A source that needs one asks `choose({id, scope, subject,
options, hint})`. The host answers, in order: the variable
`HEPH_<PLUGIN>_<ID>_<SCOPE>` (uppercased; read only by `heph auth login`,
never by a build), the stored answer (skipped by `--rechoose`; dropped, with a
notice, once it is no longer offered), the only option (printed, not asked),
a prompt when stdin and stderr are terminals, and otherwise a typed refusal
that names the options and the variable. `id` and `scope` contain no `_` and
`scope` is lowercase, so no two choices share a variable, and the plugin name
`resource` is refused so none aliases `HEPH_RESOURCE_<pool>`. A variable's
value must equal an option byte for byte. Every answer is stored with where it
came from, so a CI job or an agent sets the variable once. Options are printed
with control characters escaped, so a list a server sent cannot drive the
terminal. A source's explicit config (`role = …`) wins over all of it, and no
choice is asked.

**`heph auth login`** takes the state's lock (waiting, and saying so, for
another sign-in to the same state), re-checks the source unless a flag asks
otherwise, and calls `login` with `reauth` (`--force`) and `rechoose`
(`--force` or `--rechoose <addr>`). If the re-check ran the source's own
command and it failed, or handed back material already lapsed, `reauth` is set too: the session the source would
trust because it looks fresh is what failed (a token revoked at the portal).
A probe's skip, such as a choice not made yet, leaves it off. Several credentials sharing one state sign
in once per invocation: under `--force`, only the first login of each state
re-authenticates, and each still makes its own choices. `--rechoose` on a
source whose sign-in only runs commands changes nothing, and says so. It
prints the report:

```
//auth:aws: signed in to account 123456789012 at https://acme.awsapps.com/start, role Developer (stored; change with heph auth login --rechoose //auth:aws); token expires 2026-12-17T10:55:38+00:00, renewed on use; session end unknown; state ~/.heph/auth-state/3f2a…
```

`token expires` is the access token's expiry; a token past it that the
source's tool can renew (`renewed on use`) still works. `session ends` is
printed only when the source can learn when the session itself ends, and
reads `session end unknown` otherwise.

`heph auth status` asks each source, without running anything, what its
state says now about *that* credential, because a state is shared: every
declaration naming the same parts (accounts under one SSO session) shares one
sign-in. Under each row it prints the credential's own part, its subject and
each choice answered (declared, else its stored answer, else `no <id>
chosen`); the session is the state's, printed once under the table with the
credentials that use it:

```
//auth:dev     needs sign-in  aws.sso_account(...)  no role chosen for account 333333333333; run: heph auth login //auth:dev
  account 333333333333 at https://acme.awsapps.com/start, no role chosen; sign-in session 1
//auth:stage1  ok             aws.sso_account(...)  not checked
  signed in to account 111111111111 at https://acme.awsapps.com/start, role Admin (chosen; change with heph auth login --rechoose //auth:stage1); sign-in session 1

sign-in sessions:
  1. SSO session `heph` at https://acme.awsapps.com/start (us-west-2): token expires 2026-12-17T10:55:38+00:00, renewed on use; session end unknown; state ~/.heph/auth-state/16da…
     used by //auth:dev, //auth:stage1 (in this listing)
```

`used by` names the credentials *in this listing* that use the session, and
says so on every listing, the unnarrowed one included: a state is per user,
so a credential outside the selection (`heph auth status //auth/dev/...`), or
in another checkout, may use it too, and `heph auth logout` of any of them
signs every one of them out.

A row that needs a sign-in names the probe's reason (`not signed in; run: heph auth
login //auth:aws`). The source's interactive command (a device-code prompt)
writes to stderr, never stdout, so `--json` stdout stays the document; a
terminal is held as the TUI pause for input (the command owns the keys and
Ctrl-C; a Ctrl-C that ends it cancels the login, exit 130), a choice as the
pause for output (heph reads the answer, and Ctrl-C
cancels the login: exit 130). A choice with no terminal to ask is reported
and the remaining credentials are still signed in (unless `--fail-fast`);
the command then exits 1. A build that finds the source signed out, or its
session ended, fails with the usual `heph auth login` hint; it never prompts.

**`heph auth logout <addr>...`** forgets each named credential's material
(both tiers, under any source or parent identity) and what was derived under
it (see below), then removes the state of
each of its sources that signs in itself; **`heph auth logout --all`** clears
the whole material store, then every state directory. A bare `heph auth
logout` is a usage error (exit 2): forgetting everything is asked for by name.
On a target that is not a credential, logout is refused naming the
credentials it reaches, and suggests logging out only those the others are
derived under. Each state is
removed the same way: logout takes the state's lock, renames the directory
away atomically, and deletes it. A login in progress finishes first, and so
does the last state write of a login that was cancelled: a login or logout
keeps the lock until every write it started has ended, even once it is
cancelled. A
symlinked `~/.heph/auth-state` is refused, by login and logout alike, with an
error naming the link and its target: heph keeps the state only in a real
directory, so that logout removes everything login wrote. The states are per
user, so either form signs you out in every checkout, and the command says so,
once, when it removed any. `--json` always carries `state`, the root, even when
nothing was there.

A state is a session, not a credential: accounts behind one SSO session share
it. Logging out one of them signs out every credential that signs in through
that state, and the command says so once, after the lines that name the
states. Two
credentials named together that share a state remove it once; the second
says whose state it was. Their stored entries stay on disk, but they are
keyed under the generation that is now gone, so none is served again.

Logging out a credential, or `heph auth login --force`, also forgets material
*derived* under it, in both tiers: a credential whose source named this one in
its `credentials`, delegated to it (`sources = ["//auth:this"]`), or is
produced by a target whose dependency closure used it (`credentials = [...]`
on the producer, or on any target it reaches through its deps,
transitively), and anything derived under those, transitively. A derived
credential's key folds its parents' keys, which are computed from
configuration, not from the parents' material, so without this a kubeconfig
minted with the old token would be served until it expired. Each store entry
records `derived_from`, the addresses of every credential its material was
derived under (transitively, so one pass over the store finds them), and each
process-tier cell holds the same list. The line says what went: `//tools:gcp:
forgot 1 cached entry, and 2 derived from it (//tools:kubeconfig-a,
//tools:kubeconfig-b)`; `--json` lists them as `credentials[].derived[]`,
`{addr, forgotten}`. A producer's credentials, its own and its deps', are
acquired before its key is computed (see "Caching acquired material"), so
the list names each of them, a dep's included. The producer's own are read
again from its run once it ends: what the run held, not what the process
cache holds by then. One forgotten and acquired again by another request
while the producer waited (under another source, or another sign-in) is named with what it was
derived under, and what the producer minted from it is not written to disk,
since its key names the identity acquired before the run. A dep's run holds
its credentials out of the producer's sight, so heph checks the process
cache instead: if any credential the key was computed from no longer holds
the key it had when the run ends (forgotten, or acquired again under
another source while the deps ran), the material is not written to disk
either. It is still handed to this run. An entry written before the
store recorded `derived_from` (store format 1) is never served: what it was
derived under is unknown. The first acquisition after the upgrade replaces
it.

A running heph (a long build, a watch, the editor) keeps material it already
holds after a logout or a re-login until that material expires. On a reused
self-hosted runner, the state and a stored choice outlive the job:
`heph auth logout --all` at the end of the job is the reset.

After upgrading heph, don't keep running an older heph on the same home
(`<home>/auth`) or the same `~/.heph/auth-state`. The store format differs, so
each fetches again what the other filed; and an older heph's logout does not
drop derived entries, so a kubeconfig this version filed under a credential
the older one logged out stays in the store, and this version serves it.

A logout does not stop a build already running in another terminal, and that
build can write material derived under the old token after the logout ends:
a producer or a source naming `credentials` that was minting from it when the
logout landed stores what it mints. When the parent signs in itself, that
material is keyed under the generation the logout ended, and nothing serves
it again. When the parent is a plain or argv source, its key is the parent's
configuration, which the logout does not change, so it is served until it
expires: run the logout once that build ends, or run it again. The store
cannot tell the old token from one acquired again under the same
configuration, and keying derived material on its parent's material instead
would mint it again on every refresh of the parent.

### What to list in `plugins:`

Everything under `heph.auth.*` is the builtin `auth` plugin's and needs no
entry. Everything else does, and the entry is the plugin's cdylib manifest
(`path:` or `url:`):

| You write | Needs the entry for |
|---|---|
| `heph.auth.exec`, `file`, `env`, `passthrough`, `oidc("auth.generic")`, `http`, `socket`, `literal`; `heph.auth.netrc`, an `env`/`files` presentation | nothing (builtin `auth`) |
| `heph.<plugin>.<fn>(...)` | `<plugin>` |
| a `helper` naming `"<plugin>"` or `"<plugin>.<local>"` | `<plugin>` |
| `when = "ci:<plugin>.<name>"` | `<plugin>` |
| `heph.auth.oidc("<plugin>.<name>")` | `<plugin>` |

The table under "Plugins" says which plugin provides what, and each plugin's
page starts with its entry.

A missing function's plugin fails the BUILD file at evaluation (the message is
under "Vendor functions"); a missing presenter's plugin fails the consumer
before anything is acquired (below). `heph inspect functions` lists the
functions of every plugin the workspace configures.

**A presentation needs its plugin configured.** The host does not link the
vendor presenters: each ships in its plugin's cdylib (the manifests are listed
under "Plugins"). A workspace that presents through one adds
that plugin's entry to `plugins:` in `.hephconfig`. Without it, a consumer of
the credential is refused before anything is probed or acquired, naming the
plugin:

```
credential //auth:ghcr presents through `oci.docker`, the `oci` plugin's presenter, and this
workspace does not configure the `oci` plugin: add its entry (`path:` or `url:` of its
manifest) to `plugins:` in `.hephconfig`
```

`heph run`, `heph auth explain` and `heph auth login` refuse it with that
message (`PresenterPluginMissing`, typed); `heph auth status` reports the
credential `unavailable` and names the plugin in `needs_plugin`. A configured
plugin that has no such presenter is a different error: the presenter is
unknown.

**A presenter is held to its declaration.** Each presenter declares, once,
every environment variable, file, shim and config section it can produce and
the material fields it reads. The host checks the declaration at registration
(a reserved name such as `PATH`, `HOME`, `LD_*` or `DYLD_*` is refused there,
naming the presenter; so is a file name with `/` or `..`, or one of the host's
own, `bin` and `pin.json`) and every render against it. A plugin's presenter,
a third party's included, is checked exactly as `auth`'s are. What it does
with the material inside those names is trusted, not enforced: a presenter
could write material to disk itself or log it (see "Redaction" for what the
host scrubs).

**Reservations are declared, not listed in the host.** Beyond the names it
produces, a presenter declares what it owns and what nobody may carry:

- `env_prefixes`: environment name prefixes it owns exclusively (`gh.git`
  owns `GIT_CONFIG_`). No other presenter may produce a name under one, and
  an indexed family (`GIT_CONFIG_KEY_n`) must be under one.
- `owned_names`: names in a presentation directory it owns (`oci.docker`'s
  `docker`, `auth.netrc`'s `netrc`). No other presenter may name one, in any
  case.
- `content_selectors`: environment names that select content rather than
  carry material (a region, a project): no presenter may declare one, its
  own declarer included (see "The rule that is easiest to get wrong"). The
  host checks what a presenter declares; an `env` template an author writes
  stays a convention.

A prefix or a name two presenters claim is refused at registration; the host
refuses the union of every registered declaration. None of
these lists lives in the host or the SDK: a plugin that is not configured
reserves nothing.

## Where it enters a run

```
result(addr)
  → cache probe            ← a HIT leaves the timeline here, having acquired nothing
  → execute
      → dep resolution
      → credential resolve  (which declaration, is the set coherent?)
      → credential acquire  ← material in memory; a producer source builds here
      → scratch acquire     ← after: a producer may declare the same slot
      → execute lock → admission (cpu and a sandbox slot, at once)
      → (material lapsed while waiting? refresh it in place; if it cannot be,
         hand everything back and acquire again — or fail at once if the source
         handed it back unusable, or handed back the same expiry again)
      → sandbox claim
      → credential present  ← files written 0600, beside the workspace dir
      → driver run
      → teardown            ← the auth directory is deleted whatever the outcome
```

Three orderings are load-bearing. **Acquisition is after the cache decision**, which
is what makes "zero cost on a hit" structural rather than aspirational. It is
**strictly downstream of runner preparation**: the devenv `wrap` runner captures
its entire resolved environment into a `runner.json`, which is a cached,
remotely-shippable artifact, so a runner capture must never see material.

And **acquisition is before the run takes anything of its own** — its execute
lock, its cpu and its slot of the `sandbox` pool (see `docs/RESOURCES.md`).
Acquiring can build: a producer source is an ordinary run, with deps, the
producer's build lock, cpu and a sandbox slot. A consumer holding its own while
it waited on that build deadlocked at `-j 1` or at `--resource sandbox=1`, and
against a plain run of the producer, which holds the producer's build lock while
it waits for the slot the consumer held. Only
*presenting* happens inside the sandbox. Two costs follow: an approval prompt for
a producer comes before the consumer's queue wait rather than after it, and
material can lapse during that wait. Lapsed material (expired, or inside its skew
margin) is never presented. The run refreshes it in place, keeping its scratch
slots, lock, cpu and sandbox slot: a refresh re-runs the source's command from
the resolution that produced the material, walks nothing and builds nothing, so
it waits on nothing the run holds. A source that cannot re-run in place (a
producer, a delegation, a command under a runner) is the one case where the run
hands everything back and acquires again. A refresh whose command fails fails the
run, so a failing command never runs twice. Either way (each refresh and each
acquisition is a round) the run fails naming the credential after three rounds
rather than looping when the material lives shorter than the wait. That failure
states how long the material had left when it was acquired and how long the run
waited.

Refreshing or acquiring again only helps when the source mints fresh material. Two cases fail
at once instead, naming the source (its index and `hint`):

- the source handed back material that was already expired, or inside its skew
  margin, before the run waited at all;
- after a lapse, the source handed back material with the same expiry as the
  material that lapsed. It is serving a cache, and running it again will not
  change that.

Both mean the source's own session needs renewing, or the command needs telling
to renew material near its expiry. When the source has a sign-in (`login`
commands, or a source that signs in itself), the failure offers
`heph auth login <credential>`, the lapsed credential's address, as its first
`help:` line, and the line after it only says why that is the renewal. It is
carried typed (`CredentialLapsed.sign_in`), never read
from the message. A lapse whose wait outlived the material offers no command:
no sign-in shortens a wait. An invoked entrypoint (`entrypoint = True`)
runs the same check, with no wait between acquiring and presenting.

`heph auth login` judges a chosen source with the same check: material its
acquisition hands back already lapsed counts as the source not working here,
and its sign-in runs (see "The CLI"). Nothing lapsed outlives the sign-in:
the disk tier deletes an entry no longer usable when it is read, and the
process cache hands out only usable material.

## Caching acquired material

- **Per process**, single-flighted per address and expiry-aware, so two hundred
  consumers cause one acquisition. Not the engine's memoizer: a memoized cell is
  computed once and kept forever, and material expires — a three-hour build with a
  one-hour token would hand a target starting at hour two material that lapsed an
  hour earlier.
- **Across processes**, under `<home>/auth/` at mode `0700` with entries at
  `0600`, keyed by a resolution key over the address, the chosen source's whole
  declaration (`when` included; for a producer, its definition hash and what
  its hashed inputs hold too), and
  the resolution keys of the credentials that
  led there. Mechanically this is what `~/.aws/cli/cache` already is — heph is not
  inventing a mechanism, only owning one — with one difference worth stating:
  `<home>` is the *workspace's* home (`.heph` unless `homeDir` says
  otherwise), not a user-level directory, so credentials are per checkout and
  `rm -rf .heph` is a logout. `persist = False` on a credential keeps it, and
  what is derived from it, out of this tier (see [What is on disk](#what-is-on-disk)).
- **No daemon.** Same reasoning as the local build cache.

An `exec` source's `env` is keyed with `${workspace}` rendered, so two checkouts
sharing one heph home never share material. The *contents* of the files its
command reads are not keyed: a committed `tools/aws/config` that changes keeps
the cached material, as an edited `~/.aws/config` always has. That is an
accepted exemption. To recover, run `heph auth login --force <addr>`, which
forgets the cached material, or wait for it to expire.

The values an `exec` source's `pass_env` passes are keyed too, as a digest
keyed with the home's secret: an entry acquired under `CLOUD_PROFILE=dev` is
never served under `CLOUD_PROFILE=prod`, and setting it back to `dev` reuses
the `dev` entry. That material is stored, unlike material derived from the
environment (below): the variables select which login the command uses, and
the key holds which values selected it.

A producer source's material is keyed by the declaration that names the
producer `P` and by `P`'s *definition* hash, as an `exec` source's is by its
command: edit `P`'s definition (its command, its role argument) and the next
`heph` fetches again. What `P` reads, and where it reads it, is keyed beside
the definition (`producer-inputs`, below).
The definition joined the key in one release, so every stored producer entry
was fetched once more after that upgrade.

The key separates *declarations*, not identities. A parent's key is a function of
what it declares, so two different tokens behind one declaration would share a
key. Two rules make that sound: unbounded material is never persisted, and
neither is material derived from the host environment.

**Material derived from the environment is never written to disk**, whatever
its expiry, a `ttl` included. That is material, or the request that fetched
it, derived from values of variables the declaration names: an `env` source's
names, an `oidc` token (minted from the CI job's environment), a `$NAME` in an
`http` or `socket` request, the private key a `gh.app_token` source signs with. On a reused machine — a self-hosted runner — the
next job's environment is another identity, and a persisted entry would hand
job 2 job 1's token. The `HOME` every `exec` command is handed and `~`
expansion in a path do not count: an `exec` or `file` source is persisted as
before. Such material is still kept for the process, and the key it is handed
out under folds in a digest of the values read (for a request, of the
expanded request; for a private key, which is hashed nowhere, of its public
half), so a credential acquired *through* it keys apart when the
values change. An `http` or `socket` source that reads no variable keys on its
declaration, which then is the request, and is persisted like any other.

A **delegation** (a source naming another credential) is keyed on its
declaration and its delegate's key (`delegate:<key>`), which the delegate is
acquired first to learn. Material a delegation took from env-derived material
is env-derived itself: never written to disk, and keyed apart when the
delegate's values change, so a delegation to an `oidc` token hands the next
job on a shared runner home its own token. Every stored delegation entry is fetched once more after the
upgrade, since its key moved.

A **producer** whose dependency closure uses credentials (its own
`credentials`, and those of every target it reaches through its inputs,
transitively) folds each one's key after the chain's, as
`producer-credential:<addr>:<key>:<digest>` by address. Those credentials are
acquired first to learn their keys, once each however many targets use them,
from the cell the producer's run and its deps' runs read, so the key names the
identity those runs hold, its digest included. The last part digests who holds
it and how:

- every target of the closure that names the credential, with its position in
  that target's `credentials` (the run sees the order: credential helpers go
  on `PATH` in it). No definition hash holds a `credentials` list, so a
  producer and its uncached dep trading `:admin` and `:reader`, or a producer
  given a credential its dep already uses, mint again because of this part
  alone;
- the presentation it is handed over in, as declared: the chosen source's
  `present`, or the credential's. There is no per-use `present`. A source's
  own is in the credential's key already; the credential's is not, since it
  changes no material, but it does change what the producer's run reads.

A producer whose closure used env-derived material is env-derived
itself: never written to disk, and keyed apart when those values change, so a
kubeconfig minted from job 1's `oidc` token is not handed to job 2. A
producer whose closure uses no credential has no such part: this rule adds
nothing to its key.

A producer's key moves whenever its definition hash does, and a heph release
that changes how a driver computes that hash moves it for every target of the
driver. Each stored credential such a target produced is then fetched once
more, by running the target again. So an upgrade that changes the definition
hash of `exec` and `bash` targets runs every producer of those two drivers
once, whatever it reads.

A producer's key folds, last, what its hashed inputs hold, as far as that is
known without keying on the output of a target whose output need not be a
function of its inputs (`producer-inputs:<digest>`; a producer with no hashed
input has no such part, and this rule adds nothing to its key):

- an input that is cacheable, or has no hashed input of its own (a source
  file, a glob), keys on its hashouts, as `hashin` does. Editing a file the
  producer reads (`cluster.txt` from `prod` to `staging`), a cacheable dep,
  or a `${read://}` value (whose def hash covers only the reference text)
  mints again rather than serving the other cluster's credential until it
  expires;
- an uncached input with hashed inputs of its own does not key on its
  output: it keys on its driver and def hash, and its own inputs are walked
  the same way. Editing it, or a file it declares, mints again; what its run
  happens to print does not, so a dep that writes a nonce or a timestamp
  does not mint again in every process.

Each input is keyed once for every place it is read, in the producer and in
each uncached input under it: with the target that reads it, the record that
target's `hashin` holds of it (where it is read, its mode, its selection;
[CACHE_KEYS.md](CACHE_KEYS.md)) and its address. So two
deps that trade names (`{"role": [":x"], "fallback": [":y"]}` with `:x` and
`:y` swapped) mint again, although an `exec` or `bash` definition hash holds
the names alone. Unlike a `hashin`, the address is always in: renaming a dep
mints again for nothing, which is the safe way for a key that decides who a
build acts as.

What still keys nothing, in the producer and in each uncached input under it:

- what a run reads that it does not declare (the network, a host file);
- runtime-only deps (`runtime_deps`): neither which they are nor what they
  hold, though the credentials they use are keyed as above;
- `runtime_env` (names and values) and `runtime_pass_env` (names, and the
  host values they pass), which no definition hash holds;
- the value of a `${runtime_read://…}`. The definition hash holds only its
  text, and not even that inside `runtime_env`;
- the value of a `${read://…}` in the `present` of a credential the closure
  uses, whose text is keyed.

So never pick a role or an account through one of these. An uncached
input-less leaf whose output is not a function of its definition (`date >
out`) keys the producer's credential apart in every process: no typed signal
says a run is pure, so it is over-keyed, the safe way. When a producer's
credential is stale for a reason none of this sees, `heph auth logout <cred>`
forgets it and the next acquire runs the producer again. `heph auth login
--force` does nothing for it: its source is a target, which does not sign in.

A parent's key carries its sign-in generation (for a source that signs in
itself), so a re-login, or a logout of the session it signs in through, keys
every credential derived under it apart: a delegation, a producer's, and one
whose source's `credentials` names it.

What that costs: the inputs resolve after the closure's credentials (so a
loop through one fails as a loop before any input is built), as the
producer's `hashin` resolves them, through the request's memoised results:
each cacheable input's def, `hashin` and cache lookup (hashouts only, no
bytes fetched), each input-less uncached one run (a source file is hashed in
process), and on a cold cache each cacheable input built. A store hit does not
skip them, and an input that fails to build fails the acquire. The
producer's own `hashin`, which runs its uncached deps that have inputs, is
computed only on a miss, before the producer's flight, and finds these
already resolved: a store hit runs none of the producer's uncached deps
with inputs. Every stored producer entry with
a hashed input is fetched once more after the upgrade, since its key moved,
and once more after the upgrade that added where each input is read. What
was derived under such an entry is acquired again with it. Neither asks
anyone to sign in again: a producer does not sign in, and a sign-in's state
(`~/.heph/auth-state`) is found by its source's declaration, not by this key.

That digest is **keyed** (BLAKE3's keyed mode) with a secret of the home,
`<home>/auth.key`: 32 random bytes at mode `0600`, created on the first acquire
that needs it. The key reaches the disk entries of credentials acquired through
the material and `heph auth explain`'s output; a plain hash of the values there
would let anyone who reads it confirm a guess at a short token or a known
account id. Keyed, it says nothing without the file. The file sits beside
`<home>/auth/`, not in it, so `heph auth logout` does not re-key the home.
Losing or corrupting it is harmless: a new one is written, the keys of
credentials acquired through env-derived material move once, and their old
entries are simply not read again (the material itself was never stored). A
home where it cannot be written gets a key for that process alone, so those
credentials are acquired again by every process rather than failing.

A known gap: entries an older heph wrote for an `env` or `oidc` source whose
credential declared a `ttl` are still on disk, and are served until that `ttl`
runs out, because the disk tier is looked up before the source is asked
anything. They age out within the `ttl`; `heph auth logout <addr>` (or
`--all`) clears them at once.

**Material with no expiry is never written to disk.** A one-hour session token
cached for an hour is a convenience; a long-lived API token written to
`<home>/auth/` is a durable secret at rest that nothing will ever clean up.
Declare a `ttl` to make such material cacheable — set it *under* the true
lifetime, never at it.

That covers *files* too, which a producer target produces before anything knows
whether they have an expiry. They are staged under `<home>/auth/files/live/<pid>/`
— swept of dead pids by the next `heph` — and promoted into their durable home
only once the material has earned the right to outlive the process. An unbounded
producer credential works for the whole run; what it does not do is leave a
`0600` secret behind that only `heph auth logout` would collect.

**Every entry is written under a key some later run reads.** A key is derived
from the declarations alone, along the chain the credential was reached by,
and a credential a source names is presented to that source's command under
the chain it was first fetched with, so it is fetched once and filed once.
The same declarations therefore ask, on the next run, for every key this one
wrote. (An earlier `heph` re-fetched it when presenting it, under a chain that
already held its own key: its source ran twice, and the second entry was never
read again.)

An entry nothing asks for again — its declaration changed, so its key did, or
an earlier `heph` filed it as such a second fetch — would otherwise stay until
`heph auth logout`. The store cannot tell which
keys a workspace can still produce (a key is a digest, and an entry records no
parents), so it sweeps what no process could be *served* instead. The first
time an engine reaches the disk tier, it starts a sweep off the build that
removes every entry `get` would refuse at that moment (lapsed, inside its skew
margin, or with no expiry) with its files; every `files/<key>` whose entry is
gone; a `.heph-tmp-*` file in the root older than a minute (a tag write's
temporary a crash left); and the staged files of dead processes. It keeps a usable entry, an entry
that does not parse (a write may be in flight), an entry in another store
format, and any name that is not a resolution key. Each key is removed only
under its acquisition lock, taken without waiting — a key whose lock is held
is skipped — and only after its entry is read again under that lock, so an
acquisition's fresh write is never taken for the stale entry it replaced. An
orphan therefore lasts until the first `heph` process to acquire a credential
after it lapses, not until logout.

### What is on disk

Two roots hold credential state, both in plaintext, protected by their modes:

| Where | What | Modes |
|---|---|---|
| `<home>/auth/` (the workspace's home) | heph's material store: one `<key>.json` entry per resolution key (the address, the source that won, the material's fields and expiry, the credentials it was derived under); a producer's files under `files/<key>/`, staged under `files/live/<pid>/` until promoted | directories `0700`, entries and files `0600` |
| `~/.heph/auth-state/<digest>/` (per user) | a signing-in source's state: the host's bookkeeping and the vendor tool's own sign-in (see "State" under [Sources that sign in themselves](#sources-that-sign-in-themselves)) | directories `0700`, files `0600` |

A store root found with looser modes (an older heph, a `mkdir -p` in a setup
script) is tightened to `0700` when heph writes to it. Nothing else heph
writes holds material: a presentation's files live in the run's sandbox and
go with it, and no artifact, event or def carries material.

**Kept out of backups.** Material and sign-in files must not reach a backup
disk that outlives their expiry, so both roots are marked:

- **`CACHEDIR.TAG`, on Linux and macOS (both roots).** Each root holds a
  [Cache Directory Tag](https://bford.info/cachedir/): a file named
  `CACHEDIR.TAG` starting with `Signature: 8a477f597d28d172789f06886806bc55`.
  borg (`--exclude-caches`), restic (`--exclude-caches`), GNU tar
  (`--exclude-caches`) and the other tools that honour it skip the root's
  contents. heph writes it, `0600` and atomically, when it finds none: the
  store root when it creates or opens it, `~/.heph/auth-state` when it
  writes a state (a read writes nothing), so a root an older heph made is
  tagged the next time it is used or signed in to. A tag already there that
  starts with the signature is left as it is. It is written through the
  root's descriptor, opened without following a link, through a temporary
  (`.heph-tmp-<random>`) renamed into place: a link in the tag's place is
  replaced, never written through, and a root that is itself a link is used
  but not marked (neither the tag nor the Time Machine attribute below).
  A failure to write it is logged at debug, never a failure. The store's own
  walks and a sign-in logout pass over it, and a logout that removes the
  whole store root gets it back with the next write.
- **Time Machine, on macOS (both roots).** Time Machine ignores the tag, so
  each root also carries the extended attribute `tmutil addexclusion` sets
  (`com.apple.metadata:com_apple_backup_excludeItem`), and Time Machine
  leaves it, and everything under it, out. heph sets it when it creates or
  opens a root that lacks it, so a root an older heph made is marked the
  next time it is used. A filesystem without extended attributes, or a
  refusal, is a warning, never a failure; `tmutil isexcluded <dir>` says
  whether it took.

A backup tool that honours neither still copies the roots: exclude
`<home>/auth` and `~/.heph/auth-state` in its own configuration.

**`persist = False` keeps a credential off disk.** On a credential,
`persist = False` (default `True`) keeps its material in the acquiring
process's memory only: it is never written to `<home>/auth/` and never read
from it, so each `heph` process acquires it again (which can mean running its
source's command, or a producer, once per process). What is derived from it
stays off disk too: a credential delegating to it, a producer credential
whose dependency closure uses it, and a credential whose source's
`credentials` names it.

```python
target(
    name    = "prod",
    driver  = "auth.credential",
    sources = [heph.auth.exec(["vault", "kv", "get", "-field=token", "secret/prod"],
                              kind = "bearer", ttl = "10m")],
    persist = False,   # each heph asks vault again; nothing under <home>/auth
)
```

- An entry written before `persist = False` was declared is not served, but
  it stays on disk until it lapses and the store's sweep removes it, or
  `heph auth logout <addr>` (or `--all`) does.
- A memory-only producer's files are never promoted: they stay staged under
  `<home>/auth/files/live/<pid>/` for the run, and the next `heph` sweeps
  them once the process is gone.
- The flag reaches no hash, not even the credential's def hash: it says where
  material is kept, never which identity or what it is. Setting or clearing
  it rebuilds nothing.
- `heph auth status` and `heph auth explain` report nothing held on disk for
  such a credential.
- It does not reach a signing-in source's state: the vendor tool's sign-in
  under `~/.heph/auth-state` is kept until `heph auth logout` either way.

## Live state: `cache.max_age_local`

Some targets read state that changes slowly behind heph's back: a cluster's
connection file from `gcloud container clusters get-credentials`, a list of
regions, a registry's catalog. Their inputs never move, so an ordinary cache
entry would be reused forever. `max_age_local` bounds how old the local entry
may get:

```python
target(
    name  = "cluster",
    driver = "bash",
    credentials = ["//auth:gcp"],
    run   = "gcloud container clusters get-credentials prod --region europe-west1",
    out   = "kubeconfig",
    cache = {"max_age_local": "24h"},   # remote off for this target
)
```

- **A local entry older than the max age is a miss.** The target re-runs and
  its new entry replaces the old one. A hit acquires no credential, so a target
  like the one above runs `gcloud` at most once a day per machine.
- **It turns the remote cache off for the target, read and write.** The remote
  keeps no write time, and a remote hit would bring the stale entry back.
  `"remote": True` beside it is refused at parse, and so are a zero duration
  (that is `cache = False`) and one too large to represent.
- **It is never hashed.** It reaches neither the def hash nor `hashin`, so
  adding, changing or removing it re-uses nothing and invalidates nothing.
- **Age is measured from the entry's write time** (`written_at` in the local
  cache database, schema v2) against the start of the root request, so an
  entry written earlier in the same run is fresh. An entry with no write time,
  written by an older heph or filled from a remote cache, counts as expired,
  and so does one dated more than 5 minutes in the future. The age follows the
  content: the copy an `in_place` target's fixpoint makes of its entry keeps
  the original's write time.
- **The entry and its write time are read together**, from the database, in
  one read per probe. A `max_age_local` target skips the in-memory cache tier
  for its manifest, so the write time judged is always the one of the entry
  served; every other target keeps the memory tier.
- **The miss says why.** The target's `CacheOutcome` miss carries a reason
  naming `max_age_local`, the entry's age and the max age, and that the remote
  cache is off for the target.

The duration grammar is `timeout`'s (`"90s"`, `"30m"`, `"24h"`). The database
stays readable and writable by an older heph, but an entry an older heph writes
or compacts has no write time, so going back to an older heph and forward again
re-runs `max_age_local` targets early, once.

## Remote caches

A remote cache can name a credential. Its material then signs every request
the cache's client makes:

```yaml
# .hephconfig
caches:
  shared:
    uri: https://cache.example.com/heph
    credential: //auth:cache
```

`credential` is the absolute address of an `auth.credential` target; a
malformed address fails config load, like a bad `uri`. A profile can set or
change it like any other cache field.

Don't write a login into the `uri`: `https://user:password@host/…` signs no
request. heph leaves the user part, the query and the fragment out of
whatever it prints about a cache (errors, logs, `heph tool cache
measure-latency`), but not the path, so a token in the path is shown. Use a
credential.

The same goes for the user part and the fragment of a cloud cache's endpoint
(`endpoint:`, `HEPH_S3_ENDPOINT`, `HEPH_GCS_BASE_URL`, `HEPH_AZURE_ENDPOINT`):
neither is sent. Its query is sent, as it was written, with each request that
has no query of its own: reads, probes and small writes, but no listing and no
part of a large upload. So a SAS in `HEPH_AZURE_ENDPOINT` signs reads. heph
shows the query as `…` in errors, also where the store's answer quotes it.
<!-- tested: crates/plugin-azure/src/tests.rs::an_endpoints_query_is_sent_as_written, crates/plugin-azure/src/tests.rs::no_error_holds_the_query_of_an_endpoint -->

**A cloud cache is signed by its credential or not at all.** A cache on a
plugin's scheme (`gs://`, `s3://`, the Azure schemes) with no `credential:`
sends its requests unsigned. heph reads no ambient identity for it: no
Application Default Credentials or metadata server, no `~/.aws` profile, web
identity or instance role, no `az login` or managed identity, and no
`GOOGLE_*`, `AWS_*` or `AZURE_*` variable that would sign. A public bucket
still reads, so a cache that only reads (`write: false`) needs no credential.

**A cloud cache that writes needs a credential.** A cache on a plugin's
scheme with `write: true` (the default) and no `credential:` would send its
uploads unsigned, and the store would refuse the first one. It is refused
when the caches are built instead, before any target runs, like a cache whose
plugin is missing (below):

```
remote cache `shared` has `write: true` but no `credential:`, so its uploads would go out unsigned: to sign them, name an `auth.credential` target with `bearer` material as `credential:` under the cache in .hephconfig, or set `write: false` on the cache to only read from it
```
<!-- tested: crates/engine/src/engine/remote_cache.rs::an_unsigned_writing_plugin_cache_is_refused_at_startup, crates/e2e/tests/e2e/cache_backend_plugin.rs::an_unsigned_writing_cache_is_refused_before_any_target_runs -->

Only a plugin backend that takes a credential is refused this way. A cache on
core's own `https://` backend with no `credential:` may write: a self-hosted
HTTP cache can take anonymous uploads.
<!-- tested: crates/engine/src/engine/remote_cache.rs::what_an_unsigned_write_refusal_leaves_alone -->

A private bucket refuses an unsigned cache's first read, and the cache is off
for the rest of the run with a warning that ends:

```
The cache has no `credential:`, so its requests are unsigned: to sign them, name an `auth.credential` target with `bearer` material as `credential:` under the cache in .hephconfig
```
<!-- tested: crates/engine/src/engine/remote_cache.rs::an_unsigned_plugin_refusal_names_credential_and_the_kinds -->

The kinds it names are the ones the cache's backend accepts (see "Which
material fits which cache", below).
Each plugin's page has a laptop and a CI credential for its caches.

### Who serves a cache's scheme

heph serves `file://`, `memory://`, `http://` and `https://` itself; no
plugin may claim one of them. Any other scheme is served by whichever plugin
registers it: a plugin listed in `plugins:` declares the URI schemes its cache
backend serves, and each scheme belongs to one plugin (two plugins declaring
the same scheme is an error naming both). heph links no object store of its
own. `heph tool plugin list` lists the configured plugins and the schemes each
one's backends serve (`--json`: `cache_backends[].schemes`).

The plugins heph releases that serve a scheme, each page with the cache's
`.hephconfig` entry, the environment its backend reads and a credential that
signs it:

| `uri` scheme | Plugin | Page |
|---|---|---|
| `s3://`, `s3a://` (S3, or any S3-compatible store through `endpoint`) | `aws` | [Remote cache](plugins/aws.md#remote-cache) |
| `gs://` | `gcp` | [Remote cache](plugins/gcp.md#remote-cache) |
| `az://`, `adl://`, `azure://`, `abfs://`, `abfss://` | `azure` | [Remote cache](plugins/azure.md#remote-cache) |

A workspace with such a cache adds the plugin's manifest to `plugins:`:

```yaml
plugins:
  - url: https://github.com/hephbuild/heph-artifacts-v1/releases/download/<version>/heph-aws-plugin.json
caches:
  shared:
    uri: s3://bucket/prefix
    credential: //auth:cache
```

**Options are the plugin's.** A cache's `endpoint` and `region` keys are
handed to its backend as options of those names, unread by heph; the backend
says what they mean, and one that takes neither refuses the cache rather than
ignore them (`` `endpoint` is not a setting of the backend that serves …: it
takes none ``). heph's own schemes take neither.

**A plugin may claim its store's `https://` hosts.** A backend declares the
host suffixes its store answers on, the patterns of the store's hosts under
each, and how a URI on one is written on its scheme. A host is claimed only
when one of those patterns matches it: another service under the same suffix
(an API gateway or a load balancer under `amazonaws.com`) stays a plain HTTP
cache. With that plugin configured, a cache on a claimed host is refused
when the engine starts, since a plain HTTP cache would reach it without
signing, and the error gives the rewritten URI:

```
remote cache uri https://<bucket>.s3.<region>.amazonaws.com/<path> is a cloud object store's own host over https://, which a plain HTTP cache would reach without signing: write it as `s3://<bucket>/<path>`, which the cache backend `aws.s3` serves (`heph tool plugin list` lists the schemes each configured plugin serves; see "Who serves a cache's scheme" in docs/CREDENTIALS.md)
```
<!-- tested: crates/e2e/tests/e2e/cache_backend_plugin.rs::a_cloud_store_host_behind_https_is_refused_by_its_plugin -->

Without the plugin, the same URI is a plain HTTP cache, sent unsigned. A
401 or 403 on an `https://` cache with no `credential:` turns it off for the
run with a warning that adds: if the host is a cloud object store, write the
URI on the scheme its plugin serves and add that plugin to `plugins:`. Each
plugin's page lists the hosts it claims, and `heph tool plugin list` shows them
under each configured backend: one `https` line per suffix, with the
patterns of the hosts under it that are claimed (`--json`:
`cache_backends[].https_hosts[]`, each `{suffix, hosts}`).

The caches are built once every plugin has registered. A cache whose scheme
no configured plugin serves stops the command when the engine starts, with no
flag to skip it; remove the cache from `caches:` to build without it:

```
remote cache `shared` uses the scheme `s3://`, which no configured plugin provides: add the plugin that provides `s3://` to `plugins:` in `.hephconfig` (its environment variables are read by that plugin once it is configured), or remove the cache `shared` from `caches:` (`heph tool plugin list` lists what each configured plugin provides; see "Who serves a cache's scheme" in docs/CREDENTIALS.md)
```

The commands that use no remote cache leave such a cache out with a warning
instead, and keep every other cache: `heph query`, every `heph auth` command,
`heph inspect labels`, `path`, `revdeps`, `file` and `failure`, `heph log`,
`heph tool plugin list` and `heph tool build-lsp`. Every other command that builds
an engine refuses to start (`heph validate` included). `heph validate --json`
reports the refusal typed: one problem with `check` `config`, about
`.hephconfig`, whose `add_cache_plugin` hint is the remedy (`docs/JSON_OUTPUT.md`).
Every other command's `--json` prints nothing for it. This leniency covers a
missing plugin and a cloud cache that writes with no `credential:` (above)
only: a cache URI that does not parse, or a cloud host over `https://`
(above), stops every one of them. The warnings:

```
remote cache `shared` (s3://) skipped: no configured plugin provides s3://
remote cache `shared` skipped: it has `write: true` but no `credential:`
```

`heph validate` refuses a cloud cache that writes with no `credential:` as
any other strict command does: it fails, printing the refusal, and its
`--json` carries no typed problem for it.

**The plugin opens its store at the cache's first use.** Startup only maps
each cache to its plugin. The backend reads the cache's URI, `endpoint`,
`region` and environment when the first remote lookup or write reaches the
cache, so a configuration the plugin rejects (a malformed bucket, a bad
region, a signing setting in heph's namespaces on a cache with no
`credential:`) disables that cache
with a warning at that point, and the build goes on without it, as a failed
credential does (below). The command does not fail, and a command that never
touches the cache never sees the problem.

**The environment a backend reads.** heph hands each backend its own
environment, and the plugin reads from it where the store is and how to
reach it (a bucket, an endpoint, a region, HTTP client options), never who
signs; heph's core reads none of it. A cache whose ambient environment
belongs to something else (the build's own cloud project or account) can
take its settings from heph's namespaces instead, read by the plugin too: the
one its backend declares for every cache of its scheme (`HEPH_<KIND>_*`, e.g.
`HEPH_S3_*`), and `HEPH_CACHE_<NAME>_*` (whose prefix the host hands the
plugin) for one cache alone. The most specific namespace that sets anything
configures the store alone. Without the plugin configured, none of them is
read. The core caches read `HEPH_HTTP_*` and `HEPH_CACHE_<NAME>_*` themselves.
Each plugin's page names its variables.

A setting that would choose who signs is never read from any of them. In
the ambient environment (`GOOGLE_APPLICATION_CREDENTIALS`,
`AWS_ACCESS_KEY_ID`, `AZURE_STORAGE_ACCOUNT_KEY`) it is ignored. In heph's
namespaces (`HEPH_GCS_BEARER_TOKEN`, `HEPH_S3_ACCESS_KEY_ID`,
`HEPH_CACHE_<NAME>_SERVICE_ACCOUNT`) it was set for heph on purpose, so on a
cache with no `credential:` it is refused: the cache is off from its first
use, with a warning naming the variable (`` `HEPH_GCS_BEARER_TOKEN` would
choose who signs this cache's requests, and heph does not read it: only the
credential the cache names (`credential:`) signs them. Unset it ``). On a
cache with a `credential:` it is ignored.
<!-- tested: crates/cache-objstore/src/env.rs::an_ambient_signing_setting_is_dropped, crates/cache-objstore/src/env.rs::a_heph_signing_setting_is_refused_without_a_credential -->

**The fetch is lazy.** Nothing is acquired at startup. The credential is
fetched at the first remote lookup of a target that missed locally, before
that target takes its build lock, so a credential whose source builds tools
builds them before anything waits on them. What never fetches it:

- a run in which every target is a local hit;
- a target that does not look in the remote cache (`cache = False`,
  `cache = {"remote": False}`, `max_age_local`, `--force`, an entrypoint),
  unless it runs with a `remote = True` [scratch](SCRATCH.md#remote) that is
  cold here: restoring that scratch needs the cache, so the target fetches
  the credential at the same point, under the rules below.

`heph tool scratch push`, `pull` and `head` use the caches without running a
target, so they fetch the credential themselves: `push` for the caches with
`write: true`, the others for those with `read: true`.

**The closure set.** Before the first fetch, each request walks the
credential's closure once: every target the fetch can reach, over every
source whether or not it wins on this machine (each source's tools, runner,
target and nested credentials, and their inputs, transitively). The walk
reads definitions; it builds nothing. It runs in a task of its own, never in
the frame of the target that started it, and ends with the request. While it
runs, a lookup waits for it, holding no lock, so a target outside the set
still gets its remote hit. The wait has no time limit: a slow walk (a large
package to evaluate, a provider doing network work in its `get`) delays the
lookups for as long as it takes, and they then read the cache rather than
rebuild what they could have downloaded. The wait ends when the walk ends,
however it ends (finished, failed, cancelled). A lookup skips the cache
instead (counted as `closure_pending`) only when:

- a provider built the target while the walk ran: the walk may be waiting
  on it;
- a provider is waiting for the target, or for one that needs it, through any
  number of dependencies. A lookup that already waits stops waiting when that
  becomes true. A provider building anything else makes no lookup skip;
- a target some provider is waiting for is itself blocked by another request
  or another heph process: by a lock on its result, or by a credential fetch
  the other one is running. Until it goes on, no lookup of this process
  waits;
- the walk was abandoned, or the request is cancelled.

Why nothing else can deadlock: a waiting lookup holds no build lock, no
resource slot and no upload permit, only its own unfinished result, which only
another target's run waits on, and reads on its dependencies, which no build
waits on (see [CACHE_LOCKING.md](CACHE_LOCKING.md)). The walk
reads definitions (a provider's `get`, a driver's `parse`), and the one way
from there to a target's run is a provider building through its executor. The
request's dependency graph says which targets that build needs. The third
rule covers what the graph cannot see: two requests, each running a target
that reads what the other one's provider has to rebuild, while a runtime
dependency of that target waits for the walk.

The debug log has a line for each lookup that skips ("remote cache skipped
for this target"), with the target, the credential, the reason, the cause
(which of the above), and the target the provider asked for.

That skip is the lookup's only. The target's upload, after its run, asks
again: it waits for the walk whatever is building, again with no time limit
(it holds no lock and nothing waits on it; the upload as a whole keeps its
own deadline), and a target outside the set then fetches the credential and
writes to the cache.

Once it is done:

- A target in the set skips the cache until the cache is enabled, since the
  fetch may wait on it. A tool the credential's own source runs is therefore
  never read from the cache that credential unlocks; it is built locally. A
  target a provider builds while the walk runs joins the set. Its own
  dependencies do not: a fetch that reaches one of them, waiting for that
  fetch, is refused as a cycle in the request's graph, and the lookup or
  upload skips the cache (counted as `closure`) without turning it off.
- Every other target waits for the request's one fetch, holding no lock, and
  then reads the enabled cache.
- A closure that reaches the credential itself is a cycle. The cache is off
  for the request, and one warning names every hop:
  `//auth:cache → //tools:cli → //tools:dep → //auth:cache`. A hop through a
  `${read://}` reads `//gen:src (a ${read://})`. A closure that cannot be
  resolved, such as one naming a missing package, turns the cache off for
  the request in the same way, naming the target the walk stopped at.

Requests never wait on each other's fetch: each walks and fetches on its own
edges, and a second fetch finds the material the first one stored, so the
credential's command still runs once. A cancelled walk or fetch is not
remembered, and the next lookup walks or fetches again.

**Which material fits which cache.** The backend that serves the cache's
scheme declares which
[material kinds](#material-kinds-what-a-source-yields-meets-what-a-presenter-reads)
it takes, the same kinds a presenter accepts: a plugin backend in its
declaration, beside its schemes, and heph for the schemes it serves itself.
A presenter is checked against its sources when the declaration is parsed. A
cache's scheme lives in the config, not in the declaration, so a cache is
checked at its first fetch, against the material the credential acquired, and
on every refresh. The fields are read by name, a kind's canonical spelling
first. What the shipped backends declare:

| `uri` scheme | Declared by | Takes | Fields |
|---|---|---|---|
| `s3://`, `s3a://` | `aws` plugin | aws | `access_key_id` and `secret_access_key` (or `AccessKeyId`, `SecretAccessKey`), optional `session_token` (`SessionToken`) |
| `gs://` | `gcp` plugin | bearer | `token` |
| `az://`, `adl://`, `azure://`, `abfs://`, `abfss://` | `azure` plugin | bearer | `token` |
| `http://`, `https://` | heph | bearer or basic | `token`, else `username` and `password` |
| `file://`, `memory://` | heph | nothing | refused: this kind of cache takes no credential |

A plugin backend that declares no kind takes no credential either, and a
credential on its cache is refused the same way.

With `credential:` set, the credential is the client's only identity: a
signing setting in the environment, in heph's `HEPH_<KIND>_*` and
`HEPH_CACHE_<NAME>_*` namespaces included, is ignored. `endpoint` and
`region` still apply.

**A credentialed cache is never latency-probed.** A probe would have to fetch
the credential, or would fail without it. The caches without a credential are
probed and ordered as usual; the credentialed ones are read after them, in
config order, once enabled. Until then the cache is neither read nor written.

**A target that fails to build stops the build.** The credential's tools, the
target that produces it, and whatever those need, are targets like any other.
When one fails, every target that needed the cache fails with it, and the
report shows the broken target, its log, and which cache and credential needed
it. No cache is turned off for that, and no sign-in is suggested. To build
without the cache meanwhile, add a profile that turns it off, as
`nocache.hephconfig`, and run with `HEPH_PROFILES=nocache`:

```yaml
caches:
  shared:
    read: false
    write: false
```

A target that hits in the local cache needs no remote cache, so it does not
fail. An upload fails nothing: its target has run, so heph logs one error and
keeps the result in the local cache. A source whose `runner` target fails is
skipped, as one that does not apply is, and the next source is tried.

**A credential that fails disables the cache, never the build.** When its
command fails, it has no session, or its material does not fit the cache's
scheme, the cache is
skipped for the rest of the run and every target builds without it. The
warning is logged once per run, however many targets missed, and names the
command that signs in again:

```
remote cache "shared": credential //auth:cache could not be acquired (<reason>);
builds continue without it for the rest of this run. To sign in again, run
`heph auth login //auth:cache`
```

A kind mismatch reads `does not fit the cache: the cache takes bearer or basic
material; the credential yielded fields [...]`: it names fields, never their
values. The next invocation tries again. A request the cache refuses after it
was enabled (an expired token, a 401 or 403) goes through the cache's usual
error handling, and its remedy is the same `heph auth login` command.

**Lapsed material is refreshed in place.** When the material lapses during
the run (its `expires`, or the credential's `ttl`), the cache operation that
finds it lapsed refreshes it: the source the first fetch chose runs again, in
the fetch sandbox this process kept for its tools, under the credential lock,
and the new material goes to the store. The refresh resolves nothing: no
BUILD evaluation, no tool build, no other target's lock, because it can run
while a target holds its build lock. It is the same refresh a running
target's task and its credential helper make: one refresh of a credential
runs at a time across all of them, and a cache operation, a helper call or a
task that finds one running waits for it and takes its material, for at most
the cache client's bound (below).

**How long a refresh waits.** Call the bound `W`: 20 seconds. It bounds two
waits, and nothing else:

- **Another process's credential lock.** A refresh (a target's, a helper
  socket's, a nested one) whose flight is waiting for another process's
  lock, such as a `heph auth login` waiting on a browser, waits at most `W`,
  or the source's `timeout` when that is shorter. A flight that is running
  its source in this process is waited for with no clock: the source's own
  `timeout` bounds it. A first fetch is never bounded by `W`: it waits for
  the other process as long as that takes.
- **The cache client's whole refresh.** A cache operation waits at most `W`
  for the refresh, however that time is spent, well under the client's
  60-second timeout.

A waiter that reaches its bound detaches: it answers busy (a helper call
fails naming the credential, a cache operation skips as `credential_busy`),
and the flight goes on for everyone else. The source runs to its end (or to
its own `timeout`), and its material goes to the store, where the next
operation finds it without running the source again. Only a cancel of every
waiter still attached to it stops a flight.

**When it cannot refresh, the operation skips the cache.** The cache sits out
that one operation (a lookup finds nothing, an upload is dropped) and the
target goes on without it. There are three reasons:

| Reason | When | Then |
|---|---|---|
| `lapsed_under_lock` | The material came from the store, so this process kept no sandbox for the source's tools; or the source would have to resolve something to run again (a `target` source, a source naming credentials of its own, a runner). | The cache goes back to not fetched. The next target that misses locally fetches the credential again, before it takes its lock. |
| `credential_busy` | The refresh had no material within `W` (20 seconds): another process held the credential lock (a `heph auth login` waiting on a browser), or the source is slow. | The cache stays enabled. The refresh goes on without the operation, and the next operation finds its material or tries again. |
| `disabled` | The cache is disabled: its fetch or a refresh failed, or the material does not fit it. | Skipped for the rest of the run. |

A skip is not a cache error: it never counts toward the breaker that turns a
failing cache off for the run. Skips are counted per cache by reason: these
three, and the closure set's `closure` (the target is in the set),
`closure_pending` (the walk was running, and waiting for it could deadlock)
and `closure_failed` (the closure has a cycle or could not be resolved). The
debug log names each target that skipped its lookup, and why.

**A source's own failure is remembered.** When a source's command, run
again by a refresh, fails, the cache is disabled like a failed fetch, with
the same single warning, and the source does not run again for each
operation that finds the material lapsed. The failure is the credential's,
not the cache's: a refresh that failed for a target's task or helper is the
cache's answer too, and the cache's is theirs, with no source run. Only that
failure is remembered, and nothing else
that ends a refresh:

- not a first fetch's failure (the cache client keeps its own record of a
  failed fetch, above);
- not a producer target's failure, nor a cycle, nor an approval refused;
- not a cancel, when another request is the one that sees it;
- not busy (the bound above), nor a runner the source names that its walk
  did not prepare;
- not the end of a command whose own request for another credential got no
  material: the failure is that credential's, and the next refresh runs the
  command again.

In a process that serves
several requests, the failure outlives the request: the credential is fetched
again only once the material store has changed, which is what `heph auth
login` does, and never in the request whose first fetch failed.

**How a turned-off cache is reported.** Each turn-off is one typed
`RemoteCacheDisabled` event on the run's event stream (sessions, hooks):
`cache`, `credential`, `phase` (`acquire`, `kind`, `refresh` or `closure`),
`reason` (one line for a person, never material) and `remedy`, the sign-in
command as argv, empty for `kind` and `closure`, which signing in cannot fix.
A program branches on `phase`, never on `reason`. At the end of each batch a
`RemoteCacheSkips` event gives each credentialed cache's skips by reason
(a running total: the latest is the count). The run's summary names each such
cache on a line of its own:

```text
remote cache "shared" off: credential //auth:cache could not be acquired (exit status 3) · sign in: heph auth login //auth:cache · 7 lookups skipped (closure 2, disabled 5)
```

**What each target's events say.** A lookup that waits for the closure walk
or the first fetch sends a `RemoteCacheCredentialWaitStart` and a
`RemoteCacheCredentialWaitEnd`. A lookup that does not wait sends neither. The
end's `outcome` is one of:

- `answered`: the wait got an answer. The lookup uses the cache or skips it,
  see `RemoteCacheSkipped`. A credential that could not be acquired is an
  answer too.
- `released`: the lookup stopped waiting with no answer. It skips the cache,
  and its `RemoteCacheSkipped` follows.
- `cancelled`: the run was cancelled.

A lookup that skips a cache for a reason of its own sends one
`RemoteCacheSkipped` per cache, with `addr`, `cache`, `credential` and
`reason`. Here `reason` is a stable key a program may branch on. It is one of:

- `closure`: the credential needs this target.
- `closure_pending`: the lookup went on before the credential was there.
  `cause` says why: `under_walk`, `needed_by_provider`,
  `needed_target_blocked` (a target a provider waits for is blocked by a lock
  or by another request's credential fetch) or `abandoned`. `needed_by` is the
  target a provider asked for. It is set with `needed_by_provider`, and may be
  set with `under_walk`.

The other reasons (`closure_failed`, `disabled`, `lapsed_under_lock`,
`credential_busy`) appear only in the `RemoteCacheSkips` totals. The first two
hold for the whole run, and `RemoteCacheDisabled` reports them once.

These events do not count as hits or misses. The terminal shows the wait on the
target's row and timeline, `waiting for the cache credential`. When nothing
runs and the wait is over 5 seconds, the status line names the credential and
counts its targets: `⧗ //auth:cache cache credential, 3 targets waiting 8s`.
`heph session show` lists each target under "Stuck on" (`//app:web   waiting
8s for cache credential //auth:cache`) and, with `--json`, in
`credential_waits`.

### Why was this target rebuilt?

When a target ran although a remote cache should have had it, check whether its
lookup skipped the cache:

- Run it again with `HEPH_LOG=debug`. Each skip is a line `remote cache skipped
  for this target`, with the target, the reason and the cause.
- Or search the session of the run that rebuilt it. Its `events.ndjson` (see
  `docs/SESSIONS.md`) has one `RemoteCacheSkipped` line for the address:

  ```bash
  grep RemoteCacheSkipped ~/.heph/sessions/<id>/events.ndjson | grep '"//app:web"'
  ```

  No line for the address means that it did not skip for a reason of its own.
  Then look for a `RemoteCacheDisabled` line: the cache was off for the run.

### Where a cache's credential shows

`heph auth explain` lists every cache that names the credential, `remote
cache "shared": acquired lazily, at the cache's first remote lookup`; its
`--json` gains `caches: [{name, state, phase, reason, remedy}]`, `state` being
`not_bootstrapped`, `fetching`, `enabled` or `disabled`. `explain` runs no
build, so it always reports `not_bootstrapped`.

### Migrating a cloud cache from ambient credentials

A `gs://`, `s3://` or Azure cache used to sign with whatever identity the
machine had: a gcloud or `az` login, an `~/.aws` profile, the identity a CI
login action left in the job, an instance role. It now signs only with its
`credential:`. Without one, a cache that writes (the default) is refused when
the command starts, and a read-only one sends its requests unsigned, which a
private bucket answers by turning the cache off with the `has no
credential:` warning above.

The smallest change keeps that identity. Declare a credential whose one
source asks the cloud's CLI for a token, the way the old backend asked the
environment, and name it under the cache. You take over nothing: the same
login signs, on a laptop and in CI, and is now named in the config.

Before:

```yaml
# .hephconfig
caches:
  shared:
    uri: gs://acme-heph-cache/main
```

After:

```yaml
# .hephconfig
caches:
  shared:
    uri: gs://acme-heph-cache/main
    credential: //auth:cache
```

with `//auth:cache` one of the targets below. The cloud's plugin is already
in `plugins:`, since it serves the scheme.

Adding `credential:` changes no target's cache key: nothing about a
credential reaches a key, so what the cache already holds is still a hit.

| Cache | Source | Laptop sign-in | GitHub Actions | Kind |
|---|---|---|---|---|
| `gs://` | gcloud's login (`config-helper`) | `gcloud auth login` | `google-github-actions/auth` | `bearer` |
| `s3://` | `aws configure export-credentials`; in CI, `heph.auth.env(fields = …)` | the profile `AWS_PROFILE` selects, `aws sso login` | `aws-actions/configure-aws-credentials` | `aws` |
| Azure | `az account get-access-token` | `az login` | `azure/login` | `bearer` |

#### Google Cloud Storage

```python
# //auth/BUILD
target(
    name    = "cache",
    driver  = "auth.credential",
    sources = [
        heph.gcp.access_token(tools = "//@heph/bin:gcloud", present = heph.gcp.token_env()),
    ],
)
```

[`heph.gcp.access_token`](plugins/gcp.md#hephgcpaccess_token) runs the
`gcloud` on heph's `PATH` (`//@heph/bin:gcloud`, heph's host-binary target)
and, by default, passes it the variables that pick gcloud's configuration
and account (`CLOUDSDK_CONFIG`, `CLOUDSDK_ACTIVE_CONFIG_NAME`,
`CLOUDSDK_CORE_ACCOUNT`) and its credentials file
(`CLOUDSDK_AUTH_CREDENTIAL_FILE_OVERRIDE`) as your shell sets them. The
source reads gcloud's user login (`gcloud auth login`) in the configuration
those variables select, and `heph auth login //auth:cache` runs that login. Its token's expiry comes
from gcloud (`config-helper`), so heph fetches a new one before it ends.
`present` is there because a credential must present something; the cache
reads the material, not the presentation.

On GitHub Actions, `google-github-actions/auth` writes a credentials file and
sets `GOOGLE_APPLICATION_CREDENTIALS` and
`CLOUDSDK_AUTH_CREDENTIAL_FILE_OVERRIDE` to it. The source above passes
`CLOUDSDK_AUTH_CREDENTIAL_FILE_OVERRIDE`, so gcloud reads that file in place
of a login, and no login step is needed. `GOOGLE_APPLICATION_CREDENTIALS` is
not needed either: it is read by Application Default Credentials, not by
gcloud's own login.

```yaml
permissions:
  id-token: write
  contents: read
steps:
  - uses: actions/checkout@v4
  - uses: google-github-actions/auth@v2
    with:
      workload_identity_provider: projects/123456789012/locations/global/workloadIdentityPools/ci/providers/github
      service_account: heph-cache@acme.iam.gserviceaccount.com
  - run: heph run //app:build
```

A laptop that only ever ran `gcloud auth application-default login` (the
remedy the old warning printed) can keep that login instead:

```python
heph.auth.exec(
    ["gcloud", "auth", "application-default", "print-access-token"],
    kind     = "bearer",
    ttl      = "5m",
    login    = [["gcloud", "auth", "application-default", "login"]],
    pass_env = ["CLOUDSDK_CONFIG", "GOOGLE_APPLICATION_CREDENTIALS"],
)
```

It prints a bare token and no expiry, so `ttl` is a guess; `5m` is the safe
one, for the reason given under `config_helper = False` on the gcp page.
`GOOGLE_APPLICATION_CREDENTIALS`, when your shell sets it, names the file
Application Default Credentials read before the one the login wrote.

On a self-hosted runner on Google Cloud, the instance's service account
answers on the metadata server, with no CLI. Put this source first; on any
other machine its probe finds no host and skips it:

```python
heph.auth.http("http://metadata.google.internal/computeMetadata/v1/instance/service-accounts/default/token",
    headers = {"Metadata-Flavor": "Google"},
    fields  = {"token": "access_token"}, expires = "expires_in",
    probe   = "connect")
```

#### Amazon S3

```python
# //auth/BUILD
target(
    name    = "cache",
    driver  = "auth.credential",
    sources = [
        # CI: the session a login action exported. Skipped unless all three
        # variables are set.
        heph.auth.env(
            fields = {"access_key_id": "AWS_ACCESS_KEY_ID",
                      "secret_access_key": "AWS_SECRET_ACCESS_KEY",
                      "session_token": "AWS_SESSION_TOKEN"},
            kind   = "aws",
        ),
        # Elsewhere: whatever the host's aws CLI resolves, in the profile and
        # files your shell's variables select, or the instance role.
        heph.auth.exec(
            ["aws", "configure", "export-credentials", "--format", "process"],
            fields   = {"access_key_id": "AccessKeyId", "secret_access_key": "SecretAccessKey",
                        "session_token": "SessionToken"},
            expires  = "Expiration",
            kind     = "aws",
            login    = [["aws", "sso", "login"]],   # for an SSO profile
            pass_env = ["AWS_PROFILE", "AWS_CONFIG_FILE", "AWS_SHARED_CREDENTIALS_FILE",
                        "AWS_REGION", "AWS_DEFAULT_REGION",
                        "AWS_ROLE_ARN", "AWS_WEB_IDENTITY_TOKEN_FILE"],
        ),
    ],
    present = heph.aws.process(),
)
```

The `exec` source asks the CLI for the session it would use itself: the
profile `AWS_PROFILE` selects (`[default]` when it is unset) from the files
`AWS_CONFIG_FILE` and `AWS_SHARED_CREDENTIALS_FILE` name (`~/.aws` when they
are unset), with an SSO login, a role it assumes or a key pair; a web
identity role (`AWS_ROLE_ARN` and `AWS_WEB_IDENTITY_TOKEN_FILE`, as on an EKS
pod); or the EC2 instance role. Its expiry is the CLI's `Expiration`.
`heph auth login //auth:cache` runs `aws sso login` in your own environment,
so it signs in the same profile.

A long-lived key pair in `~/.aws/credentials` has no session token, so the
CLI prints no `SessionToken` and the source fails naming the missing key.
Drop the `session_token` line for such a key.

`aws-actions/configure-aws-credentials` exports `AWS_ACCESS_KEY_ID`,
`AWS_SECRET_ACCESS_KEY` and `AWS_SESSION_TOKEN` into the job. The `env`
source reads them under the `aws` kind's field names through `fields`, so
the workflow needs no other step:

```yaml
permissions:
  id-token: write
  contents: read
steps:
  - uses: actions/checkout@v4
  - uses: aws-actions/configure-aws-credentials@v4
    with:
      role-to-assume: arn:aws:iam::111111111111:role/heph-cache
      aws-region: eu-west-1
  - run: heph run //app:build
```

A job holding a long-lived key pair instead (`AWS_ACCESS_KEY_ID` and
`AWS_SECRET_ACCESS_KEY` from secrets, no `AWS_SESSION_TOKEN`) is skipped by
that source, which needs every variable `fields` names. Add a second `env`
source after it, without `session_token`, which the `aws` kind does not
require:

```python
heph.auth.env(
    fields = {"access_key_id": "AWS_ACCESS_KEY_ID",
              "secret_access_key": "AWS_SECRET_ACCESS_KEY"},
    kind   = "aws",
),
```

Material an `env` source reads is not stored: it is read again on each
run. An `env` source reports no expiry. When the action's session ends (an hour
by default), S3 refuses the next request and the cache is off for the rest
of that run.

#### Azure Blob Storage

```python
# //auth/BUILD
target(
    name    = "cache",
    driver  = "auth.credential",
    sources = [
        heph.auth.exec(
            ["az", "account", "get-access-token", "--resource", "https://storage.azure.com/",
             "--query", "{token: accessToken, expires: to_string(expires_on)}", "--output", "json"],
            fields   = {"token": "token"},
            expires  = "expires",
            kind     = "bearer",
            login    = [["az", "login"]],
            pass_env = ["AZURE_CONFIG_DIR"],
        ),
    ],
    present = {"env": {"AZURE_STORAGE_TOKEN": "${token}"}},
)
```

The command prints a Blob Storage token for the account `az` is logged in
as, and its expiry (Azure CLI 2.54 or later; see
[An Azure access token as a source](plugins/azure.md#an-azure-access-token-as-a-source)).
`az` keeps its session under `AZURE_CONFIG_DIR` when your shell sets it,
`~/.azure` otherwise. `azure/login` runs `az login` on the runner, so the
same source works in CI with no other step. A
self-hosted machine with a managed identity runs `az login --identity` once.

#### What the command sees

A source with no `tools` runs the CLI that heph's `PATH` finds, as the old
backend used whatever was installed. `heph auth explain //auth:cache` says
so: `exec(aws) from host PATH`. A source whose tool is a host-binary target
(`//@heph/bin:gcloud`, as the GCS example uses) runs that same CLI: nothing
is pinned, and each machine runs the version it has. Point `tools` at a
pinned target later to pin the CLI (see [`exec` with `tools`](#exec-with-tools)).

Its environment is not heph's. It gets `PATH`, `HOME`, `TMPDIR`, `LANG`,
`LC_ALL` and `TERM`, then the host variables its `pass_env` names, then the
source's own `env` (see [The security boundary](#the-security-boundary) and
[The chain](#the-chain)). So:

- A login kept under `HOME` is found: `~/.config/gcloud`, `~/.aws`,
  `~/.azure`.
- A login or setting held in a variable is found only when `pass_env` names
  it, as the examples above name `AWS_PROFILE` and `AZURE_CONFIG_DIR`. Add
  any other your machines rely on. `heph.gcp.access_token` passes
  `CLOUDSDK_CONFIG`, `CLOUDSDK_ACTIVE_CONFIG_NAME`, `CLOUDSDK_CORE_ACCOUNT`
  and `CLOUDSDK_AUTH_CREDENTIAL_FILE_OVERRIDE` by default; its own
  `pass_env` replaces that list.
  A variable that is unset where heph runs is not passed, and the CLI falls
  back to its default.
- The values `pass_env` passes key the stored material: switching
  `AWS_PROFILE` from `dev` to `prod` fetches fresh material for `prod`
  rather than serving `dev`'s, and switching back reuses `dev`'s entry. No
  target's cache key moves with them.
- To fix a value whatever the shell says, set it in the source's `env`
  instead (`${workspace}` is the workspace root), as in
  `env = {"CLOUDSDK_CONFIG": "${workspace}/.gcloud"}`; `env` wins a name
  both set.
- A secret a CI job holds in a variable is read with an `env` source, as the
  S3 example does, not passed to a command: material an `env` source reads
  is never stored.

A source with no `runner` is run again in place when its material lapses
during a run (with `tools`, in the fetch sandbox heph kept for them), so a
token's hour does not bound a long build, as all three examples are; see
"Lapsed material is refreshed in place", above.

A job with no login at all, such as a pull request from a fork, cannot
acquire the credential. Its cache is off for that run and the build goes on
without it.

#### When it still fails

The warning says which step failed:

- `` The cache has no `credential:`, so its requests are unsigned ``: the
  cache entry heph used has no `credential:` line. A profile can change a
  cache entry, so check the one in use.
- `credential //auth:cache could not be acquired (…)`: the source failed,
  usually an expired or missing login. Run `heph auth login //auth:cache`,
  which runs the source's `login`, or sign in with the CLI as before.
- `credential //auth:cache does not fit the cache: …`: the source yields
  another kind (an `id_token`, or `bearer` for an S3 cache). Use the source
  for that cache above.
- `` authentication failed (…) … To sign in again, run `heph auth login //auth:cache` ``:
  the store refused the signed request. The identity lacks a role on the
  bucket (for writes too, unless the cache has `write: false`), or its token
  expired.

`(HEPH_LOG=debug shows the full error)` at the end of a warning means the
reason was cut to one line; `HEPH_LOG=debug` prints the whole error.
`heph auth explain //auth:cache` prints the chain: which source applied
here, why the others were skipped, and the caches that name the credential.

## Drivers that read a presentation in-process

A driver that speaks its protocol in-process, rather than spawning a tool,
cannot simply inherit a presented environment. It reads the one presentation
its kind of client already understands. The `oci` plugin's registry drivers
(`oci.pull`, `oci.push`, `oci.exists`, `oci.tag`) read the Docker helper: see
[Registry drivers](plugins/oci.md#registry-drivers-ocipull-ocipush-ociexists-and-ocitag).
The builtin `http_fetch` reads a netrc, below.

## `http_fetch`

`http_fetch` downloads in-process too, so like the registry drivers it reads one
presentation an HTTP client already understands: a netrc file at `0600`, which
`NETRC` points at.

`heph.auth.netrc([...])` returns a typed presentation, `{"netrc": {machines,
login, password}}`, not `{files, env}`, so heph knows which machines each
credential covers and writes the file itself. A target naming several netrc
credentials gets **one** merged netrc holding every credential's entries, in
machine order, and each of them points `NETRC` at it, the way AWS credentials
share one generated config. One machine in two
of them is refused, naming both credentials and the machine: a request carries
one identity. Each credential's own entries are also handed to the driver
apart from the merged file, so `http_fetch` still says which credential a
host's entry came from. A netrc written by hand as `files` plus `env.NETRC` is
not merged: two of them still collide on `NETRC`, and one beside a
`heph.auth.netrc` credential is refused, since it would shadow the merged file.

```python
files = target(
    name    = "files",
    driver  = "auth.credential",
    # `USERNAME` and `TOKEN` are read from the environment heph runs in: your
    # shell, or CI secrets. `heph.auth.netrc` writes `login ${netrc:username}
    # password ${netrc:token}` by default; pass `login = "${user}"` /
    # `password = "${pat}"` for other field names.
    sources = [heph.auth.env(["USERNAME", "TOKEN"])],
    present = heph.auth.netrc(["files.acme.dev"]),
)

target(name = "sdk", driver = "http_fetch", url = "https://files.acme.dev/sdk-1.2.tar.gz",
       sha256 = "…", credentials = [files])
```

The `machine` entry naming the URL's host goes out as **basic auth, and only
basic auth**. A server that wants a bearer token or a custom header (GitLab's
`PRIVATE-TOKEN`) has no presentation here yet; many such servers also take the
token as the password of basic auth, under a username they document.
Non-secret headers go on the target as `headers = {...}`: they are hashed, and
`Authorization`, `Proxy-Authorization` and `Cookie` are refused there. A GitHub
release asset through the API, for one, needs `headers = {"Accept":
"application/octet-stream"}` next to its `credentials`
(`heph.gh.release_asset` writes both fetches, and
[`heph.gh.netrc()`](plugins/gh.md#credentials) the presentation). Host
matching is exact and ignores case, path and port, so two services on one host
share one entry. The rules are the registry drivers' rules:

- **No `credentials` means anonymous.** The developer's own `~/.netrc` is never
  read. There is no `ambient_credentials` here.
- **A host no credential covers is an error**, never an anonymous request, and
  two credentials covering one host are refused. Two covering different hosts
  share the one merged netrc. A netrc `default` entry covers
  no host. Honoring it would let a declaration written for one server
  authenticate a request to any other. The error says it was skipped.
- **A credential that is not a netrc presentation is not consulted**, and the
  error names it. The error for an uncovered host lists what each credential
  does cover, so a typo or a different subdomain is visible at once.
- **Only over `https`.** `credentials` on an `http://` URL is refused at parse:
  basic auth there is the credential in clear text. A loopback host
  (`localhost`, `127.0.0.0/8`, `::1`) is exempt. Go's module fetch makes the
  same choice with the same file.
- **A URL with `user:pass@` and `credentials` together is refused at parse.**
  A `url` computed by another target (`${read://…}`, see
  [DEFERRED_VALUES.md](DEFERRED_VALUES.md)) gets both checks at run, on the
  resolved value, before any request.
- **The header goes to the URL's origin only.** A redirect to another host,
  port or scheme drops it, so a release asset that redirects to a CDN's signed
  URL does not hand that CDN the credential.
- **A 401 or 403 says how the request went out**: anonymously (and how to add
  `credentials`), or from which credential's `machine` entry.

netrc cannot hold an empty value or one containing whitespace.
`heph.auth.netrc` writes each material field of its `login` and `password` as
`${netrc:<field>}`, so such material is refused when the credential is
presented, before any driver reads the file: "material field `token` holds
whitespace", naming the field and never the value. A value starting with `"`
is refused the same way, since curl reads it as a quoted token. Whitespace in
the literal text of `login` or `password` is refused when the BUILD file is
evaluated. A hand-written netrc presentation that uses a bare `${<field>}`
gets no such check; the driver's reader still refuses the file without
quoting it.

The residual risk applies here too, and more directly: the rendered URL is the
whole key, and a server can serve different bytes per identity. It includes no
identity at all: an unpinned fetch that ran anonymously and cached the server's
sign-in page keeps serving it after `credentials` is added, since the key did
not move. A gated fetch with no `sha256` and caching on warns at parse. To
silence it, do one of:

- set `sha256`, which pins the bytes;
- set `cache = False`, which stores nothing, and fetches again every build;
- set `unpinned = True`, for content that cannot be pinned but means the same
  thing every time and is the same bytes for every identity that can read the
  URL. The author asserts this; heph does not check it. A private
  `heph.gh.release_asset`'s release JSON is one. An identity without access
  gets a 404 from the server only on a cache miss: on a hit it reads the
  cached JSON, then fails at the asset fetch (or reads a cached asset). A
  stale entry is refreshed with `heph run --force` on that target.

A pinned gated fetch is remote-cached like any
other, so anyone who can read the remote cache can read the file: pinning
restores reproducibility, not access control.

## The CLI

| Command | Does |
|---|---|
| `heph auth status [matcher] [--all]` | one row per declared **root** credential, or per credential with `--all`. A credential is *derived* when any of its sources names another credential: `credentials = [...]` on the source, or a target source naming a credential or a producer target whose dependency closure uses one (any source, not only the one a run would choose, because which source applies is decided per host). The rest are roots. Judged from the declarations: nothing is acquired and no producer is built; a producer whose closure cannot be resolved counts as a root, so a credential is never hidden because it could not be judged. A credential named by its address (`heph auth status //auth:child`) is listed, derived or not. Without `--all`, a line under the table counts the derived credentials left out and names those that are not `ok`: ``3 derived credentials not shown (1 not ok: //auth:child); `--all` lists them``. Exits non-zero unless every row is `ok`, the rows left out included. Runs no source and builds no producer: `ok` means the chosen source's probe passed (its tool is installed, its variable set), and the row says what else is known. `held, expires <at>` when the credential store holds material from that source a run would still be handed (for a source naming other credentials, looked up under the key folding in theirs, each computed from its declaration, as `explain` does); `not checked: the key depends on <addr>, which status does not acquire` when the store holds material for the credential but not under that key, or the key cannot be computed (a parent whose chosen source is a target, a target source); `not checked` otherwise, with one line under the table saying so: a session behind the source that has ended (a CLI whose login lapsed) still reads `ok`, and `heph auth login <addr>` runs the source and signs in again if it has. A credential presented through a plugin the workspace does not configure is `unavailable` whatever its sources say, with the plugin to add. `--json` is an array, one `{addr, state, source, derived, expires_at, material, parents, login, needs_plugin, reason, sign_in}` per listed credential, with the same filter (the line counting the credentials left out goes to stderr); `derived` is always present, `true` on a derived credential (`expires_at`, `material`, `parents`, `login`, `needs_plugin`, `reason` and `sign_in` absent when they do not apply); `material`, on `ok` only, is `held`, `depends_on_parent` or `not_checked`, as the row says (a newer heph may add a value); `parents`, on `depends_on_parent` only, the addresses the key depends on, in declaration order; the exit code is the same, and a walk that left packages unevaluated leaves the array without its `]`. `reason`, on `needs_sign_in`: why the source does not apply, as its probe said. `sign_in`, for a source that signs in itself and whose state is signed in: `{subject, selections, unchosen, session, token_expires, session_expires, refreshable, state, shared_with}`, as the state says now. `subject`, `selections` and `unchosen` are this credential's own: `selections` is `[{id, value, from}]`, each choice answered (declared, else its stored answer, `from` being where that answer came from: one of `declared`, `env`, `stored`, `only`, `prompt`, or `other` when a plugin names an origin this heph has no word for), and `unchosen` the ids of its choices not answered (absent when none). The rest is the state's, shared by every credential naming the same session: `session` what it is; `token_expires` (RFC 3339) its access token's expiry, absent when the source cannot tell; `session_expires` (RFC 3339) when the session ends, absent when the source cannot tell (never the access token's expiry); `refreshable` whether the source's tool can renew the token on use; `state` the state's directory; `shared_with` the other credentials in this listing using the same state, absent when none. `shared_with` is listing-scoped: a narrowed selection, or another checkout, may hold more credentials on the same state, and logging out any of them signs them all out. To group rows that share a sign-in, an agent groups them by `sign_in.state`, the state's identity, not by `shared_with`. |
| `heph auth explain <addr>` | the whole chain walk: every source, why each was skipped, which won, and under each source the kind check's two sides (`yields …`, `presented by …, which accepts …`). An `exec` source with neither `tools` nor a runner is shown as `exec(<program>) from host PATH`; the `--json` `source` stays the label `status` prints. Refused with the plugin to add when a presentation's plugin is not configured. `--json` is `{addr, sources, caches, refresh, expiry}`: one entry per source in chain order, each with `yields` (the kind, or null), `yields_fields`, `yields_at_acquire` and `presenters` (`[{presenter, accepts, accepts_any}]`), one per remote cache naming the credential (see "Remote caches"), and the refresh-ahead prediction from material already held (absent when nothing holds it; see "Predicting it" under "Refresh ahead"); it exits 0 when nothing applies. |
| `heph auth login [addr \| --all] [--force \| --rechoose]` | with no address, checks the **root** credentials (as `status` judges them) and signs in to the stale ones; derived credentials are not checked, since signing in to a root usually repairs what is derived from it, and a line says how many were left out (``2 derived credentials not checked; `--all` signs in to them too``). `--all` checks every credential, roots first, so a derived credential is judged after its parents were signed in to. A credential named by its address is signed in to, derived or not; `--all` with an address is a usage error. For each credential checked, runs the login commands of the sources the probe found stale, and of the chosen source when acquiring from it fails or hands back material a run would not be handed (already expired, or inside its skew margin: the run's `CredentialLapsed`, see "Where it enters a run") — a probe only checks that the tool is there, so an expired session behind an installed tool is caught by the acquire, and a CLI that exits 0 with its cached token, expired, by the check. Credentials are taken one at a time, each probed and acquired after the previous one signed in, so credentials sharing one session (an SSO session behind several accounts) sign in once. A sign-in several credentials share runs once per invocation: same argv, same `runner`, same source `env`. A source that signs in itself is signed in through the engine (see "Sources that sign in themselves"), once per state under `--force`, and prints its report. `--force` runs the chosen source's login regardless and forgets the credential's cached material. `--rechoose` (with an address) makes a source's choices again without a new sign-in. Never requires a terminal. `--json` is an array, one `{addr, source, outcome, ran, sign_in, choice_unavailable}` per sign-in in the order they ran: `outcome` is `ran` (the source's commands ran; `ran` lists each argv), `signed_in` (`sign_in` as in `status`), `applies` (re-checked under its lock, another sign-in had landed) or `choice_unavailable` (`choice_unavailable` is `{addr, subject, id, options, var, hint}`: the choice, its options, and the variable that answers it); `[]` when nothing needed signing in to. With the document on stdout, every line for a human and a sign-in command's own stdout go to stderr. Exits 0 when every sign-in succeeded, 1 on a failure or a choice heph could not ask (the list is still closed when every credential was tried), and 130 when cancelled (Ctrl-C at a prompt included). An address that is not a credential is refused, naming the credentials it reaches (see below). |
| `heph auth logout <addr>... \| --all` | with credentials named: forgets each one's material in both tiers, and what was derived under it, then signs out of the state of each of its sources that signs in itself (each state under its lock; per user, so every checkout; a state shared by several credentials signs them all out, and is removed once). Every other credential and state is left alone. With `--all`: clears the disk tier, then signs out of every source that signs in itself. A bare `logout` is a usage error (exit 2) naming `--all`, and so is naming credentials and `--all` together. An address that is not a credential is refused before anything is forgotten. `--json` is `{cleared, state, credentials}`: the store's directory (emptied with `--all`; with credentials named, the directory their entries were removed from, not an emptied store) and the root of the sign-in states, always present; `credentials`, empty with `--all`, one `{addr, forgotten, derived, signed_out}` per credential named, in order: `forgotten` the number of store entries removed, `derived` one `{addr, forgotten}` per credential derived under it whose entries went with it, `signed_out` one `{source, state, outcome}` per source that signs in itself, `outcome` `signed_out` or `not_signed_in`. |
| `heph __auth-helper <presenter>` | hidden. Forwards the calling tool's operation and stdin to the run, and prints the named presenter's answer, in whichever credential-helper protocol that presenter speaks; parsed before the argument parser, since its argv and stdin belong to the calling tool. |

`login` and `logout` on a target that is not a credential (the `kubectl` wrapper
that uses one, the producer behind one) are refused, and the refusal names what
they do act on: the credentials the target names, then under each, depth first,
the ones each of its sources reaches — its own `credentials`, the credential a
target source delegates to, the ones a producer target names — each marked
`which signs in` or `which has no sign-in of its own`:

```
error: //tools:kubectl is a `bash` target, not a credential
  it uses //tools:kubeconfig, which has no sign-in of its own
    whose source target(//tools:_kubeconfig) uses //tools:gcp, which signs in
help: run `heph auth login //tools:gcp`
```

The walk reads specs and definitions only; it builds and acquires nothing. Each
address is walked once (a repeat says `(above)`, so a loop ends), no deeper than
eight credentials, and a producer whose definition does not resolve is said in
place. `logout`'s `help:` names only the credentials reached that the others
are derived under (`//tools:gcp` above, since logging it out drops the
kubeconfig made from it), each with a source the walk found no credential
under; `login`'s names each one that signs in. A target that names no credential says `and uses no credentials`.

**A build never signs anyone in.** It fails with the exact command to run, and a
human runs `heph auth login`, where heph owns the terminal because it is the only
thing using it. That removes a seam (nothing has to hand a child process the
terminal mid-build) and an event (no login URL can reach the hook stream and end
up in a pull-request comment).

Even `login` does not require a tty. An agent's stderr is not a terminal; it runs
the command, relays the URL and code a human needs, and the human finishes
elsewhere.

## Redaction

Declared credential values are scrubbed from a captured target's output **at the
tee**, before any byte reaches `log.txt`. Redacting at render would be too late: the
captured log is packed into the cache as an artifact and lifted into the failure
event, the JSON output and the CI report.

There is one scrubber, `hdriver_support::redact`, and the **engine** applies it,
not each driver: to every chunk a run streams into its live run log
(`<home>/runs/<id>/<n>.log`, one carry per stream), and to every `Log` artifact
a run returns, including the log file a driver hands back at the end of the
run instead of streaming it. A driver
cannot opt out of it by writing its own log.

A consumer's recorded failure (its report, `run --json`'s `error`, `inspect
failure`) is scrubbed of every material acquired for it, from the moment the
material is held: its credentials' and the credentials their sources need
(`credentials` on a source), so a source command that fails quoting a token it
was handed is recorded scrubbed. The consumer's run log is scrubbed of the same
set, not only of the values presented to it: a presented token minted from a
source's own credential can carry that credential, and a run that prints a part
of it is scrubbed too. A refresh, whether the run's refresh-ahead task or the
helper socket ran it, reaches that scrub and the run log before the new
material is served or written to a file (but see "A run without log
capture", and how many old tokens a redaction set keeps, under "Refresh
ahead").

A source command that fails has its **stderr recorded**: the failure keeps its
last 20 lines (at most 4 KiB, saying how many earlier lines are not shown), and
that tail reaches everything the failure does — the message, `run --json`,
`diagnostic.json` and the session's events. It is scrubbed as above, but a
command that prints a secret heph never held (its own vendor token, say) has it
recorded. Its stdout is the credential and is never recorded.

**What a failure or an event says is scrubbed of every secret heph knows**, not
only of the failing target's: the material of every target of the request, and
the process's live set (below), which has a remote cache's too. A target can
quote what another one wrote down, a provider what it read by itself, and a
cache's login command the token that has lapsed. It is done before the text is
cut or put on one line. One residual is accepted (E11): a **log** is scrubbed of
its own target's credentials only. When a credential's source is a target (a
producer), a consumer whose log prints the credentials that the producer itself
declares shows them unscrubbed.

**A plugin's log lines are scrubbed too.** A cdylib plugin's `tracing` reaches
the host through its log sink, and a presenter, a source or a driver in one
could log material it was handed. The host scrubs every event a plugin
forwards (its message, which carries the plugin's fields as rendered, and its
target) against a live redaction set before it is emitted. The engine adds a
material's values to that set as the material enters the process: a store
hit, an acquire (a chain walk's winner and a helper refresh alike) and every
hand-out to a consumer, each time as the material of the credential it was
resolved for. A value leaves the set only once every credential that holds it
has refreshed past it (the per-credential bound above), so one credential's
refresh never unscrubs a value another one still holds. The set is
process-wide, because another engine in the
same process may hold the same material, and bounded at 1,024 values, dropping
the oldest: a long-lived process that keeps refreshing tokens drops the one
replaced longest ago. It is as best-effort as the rest of this section, and
then some: each event is scrubbed whole, so a value split across two events
passes, and so does one logged before the host had it, such as a source
logging what it is about to return.

The scrubber holds back `len(longest secret) - 1` bytes across every read
boundary, because a token can arrive split across two chunks with nothing wrong
with either half — and per-chunk scanning would let exactly that one through,
*intermittently*.

It is best-effort by construction, and that is stated rather than hidden:

- Material shorter than **8 bytes** is not scrubbed. A substring replacement over
  a byte stream cannot remove `"1"` without corrupting every number a build
  prints.
- A secret the target *transformed* — base64, URL-encoded, split across lines —
  passes through. The live set, and so a plugin's log line, a failure and an
  event, also has a value as `Debug`, JSON and a URL (`%2F` or `%2f`) escape it.
  A failure and an event are scrubbed of it in **base64** too, wherever it
  begins in the encoded text, as in an `Authorization: Basic` header. A log line
  is not: each form is one more search of every line.
- Only material **fields** are scrubbed, not the contents of a presented *file*.
  A path is not a secret and redacting it would mangle ordinary output. So a
  target that `cat`s its own kubeconfig does put that token in `log.txt`; the
  answer there is not to.

Ordinary output is never held back: the scrubber retains only a tail that is
genuinely a partial match, so a streaming `terraform apply` still streams.

**An interactive run is neither scrubbed nor logged.** That is every entrypoint
run and a build target's `--shell`. The tool or shell runs in your terminal, so
one that prints a credential shows it, and `env` in a `--shell` shows the tokens
it holds, in clear. A build target's `heph run --raw` is captured as usual, and
so is redacted.

## The security boundary

**What this does.** Material is never hashed, never in the build cache, never in a
target definition, never in an event, never printed by `inspect`. Presented files
are `0600` inside the sandbox and destroyed with it; environment values are set
only on the declaring consumer. A credential reaches only the targets that named
it, instead of every target that happens to run.

**What it does not do.** It does not create an isolation boundary — heph's sandbox
is a logical scope, not an OS one, and a BUILD file that wanted the whole
environment could already ask for it. It does not protect against a malicious
target in the same workspace. It does not remove long-lived secrets where a
provider offers no alternative.

Four limits worth naming, because each is a place someone will otherwise assume
more than is true:

- **Do not name a credential-source target in `deps`, and do not build it
  directly.** The credential path runs it through `execute` and takes its bytes
  into the store, so no artifact exists. The *ordinary* path does not: an
  uncacheable target's outputs still transit the in-memory tmp store, which spills
  to the durable local cache above its per-entry cap. `cache = False` keeps them
  off the shared remote — the exposure that crosses machines — but not off this
  disk. heph cannot detect the mistake.
- **A helper refresh uses only the source the host chose.** It runs in the
  host, not in the sandbox, and re-runs the resolution that produced the
  material, so a callback can never *silently* pick a different identity. If
  that source no longer works when the material lapses (a vendor session that
  ended, a CI OIDC endpoint gone), the refresh fails with that source's error
  rather than falling through to the next source. A source only a walk can run
  again is refused as `RefreshCannot`.
- **A presenter's HTTP listener checks no caller's uid.** While its run
  lasts, any local process that finds the port can ask whatever the presenter
  answers without its secret (`gcp.adc` answers nothing without it, and
  its secret is in a 0600 file the user's own processes can read), and can
  hold its connections to deny the run its token (see
  [A presenter's HTTP listener](#a-presenters-http-listener)). The helper
  socket is the presentation that checks its caller.
- **An acquire subprocess gets a fixed environment**: `PATH`, `HOME`, `TMPDIR`,
  `LANG`, `LC_ALL`, `TERM`, plus its source's own `env` and whatever its own
  `credentials` present. Not the
  host's whole environment — that is how a source quietly picks up an identity
  the declaration never mentioned — and not an empty one, which is how a vendor
  CLI fails to find the session the probe just decided was there.

This narrows exposure substantially and makes it auditable; it does not turn heph
into a secrets manager.

## The audit question

`scratch` has `--no-scratch`, which withholds cache contents and proves outputs do
not depend on them. There is no equivalent here, and there deliberately is no
`--no-credentials`: withholding an identity produces a permission error, not an
audit. The real audit is **two identities, one output hash** — run the target
forced under each and compare — which is a short CI script rather than a flag.

## Interactions to know about

- **The argument-size limiter never evicts a credential.** Its eviction order is
  longest-first, which is precisely a session token, and `ARG_MAX` differs by
  operating system — so without the exemption the same BUILD file would keep the
  credential on Linux and drop it on macOS, then run unauthenticated. If the
  protected set alone does not fit, the target fails rather than spawning.

  That trades a per-platform *identity* divergence for a per-platform *failure*
  one: `ARG_MAX` is roughly 2 MiB on Linux and 256 KiB on macOS, so a very large
  credential set could spawn on one and fail on the other. Failing loudly is the
  better half of that trade, and the ceiling is far out of reach — each presented
  value is capped at 32 KiB, so it needs eight to thirty maximum-size credentials
  on one target.
- **A credential's variables are set last**, and a collision with the target's own
  `env` is refused rather than resolved.
- **A duplicate reference** is refused: a credential presents one set of variables,
  so referencing it twice does nothing.
- **Two credentials claiming one variable** on the same consumer are refused, for
  the same reason.
- **Two credentials claiming one AWS profile** on the same consumer are refused
  too. Two AWS credentials with *different* profiles are not: they share one
  generated config, and both carry the same `AWS_CONFIG_FILE` (see
  [aws](plugins/aws.md#two-aws-accounts-on-one-target)).
- **Two `heph.auth.netrc` credentials claiming one machine** are refused the same
  way. With different machines they share one generated netrc, and both carry
  the same `NETRC`.
- **Two `heph.oci.docker` credentials claiming one registry** are refused the
  same way. With different registries they share one generated
  `DOCKER_CONFIG`, whose `credHelpers` sends each registry to its own
  credential's `docker-credential-heph-<id>` shim (see
  [oci](plugins/oci.md#what-the-target-sees)).
- **Two `heph.gh.git` credentials claiming one host** are refused the same
  way. With different hosts (github.com and a GitHub Enterprise server) they
  share one indexed `GIT_CONFIG_*` set, which sends each host to its own
  credential's helper (see [gh](plugins/gh.md#two-hosts-on-one-target)).
- **Two `heph.k8s.exec_credential` credentials claiming one kubeconfig user**
  are refused the same way. With different users (two clusters) they share
  one generated users-only kubeconfig, and both carry the same `KUBECONFIG`
  (see [k8s](plugins/k8s.md#two-clusters-on-one-target)).
- **A credential named in `deps` or `tools`** is refused, located at that option:
  it would be run as an input and the target would run without the identity.
  `heph run //auth:c` is refused too: a credential is acquired for the targets
  that name it, never run on its own, and the error points at `heph auth
  explain //auth:c`.

## ABI

`ABI_SEMVER` 0.8.0 → 0.9.0. `RunRequest`/`ManagedRunRequest` gained
`repeated CredentialMount credentials` — additive and cold-path, so an old plugin
still loads. It should nonetheless be rebuilt: an old driver drops the mounts and
runs its target with no identity, which either fails much later with a message
from someone else's SDK or succeeds against whatever ambient identity the host
had. Nothing is silently wrong in the *cache* — a credential contributes nothing
to any hash in either direction — what is lost is the identity itself.

`ABI_SEMVER` 0.24.0 → 0.25.0, a break: presenters and source kinds cross the
seam. `PluginComponents` gained `presenters` and `sources`, so
`MIN_PLUGIN_ABI` rose with it and every cdylib must be rebuilt. A call is a
frozen `invoke(method, bytes)`: the request is the `hplugin::credential` type
as JSON and the reply an envelope of the JSON answer or a `plugin.v1.Error`
(`plugin_stabby::credential_wire`), so a later method is a new id, not a layout
change. In this plugin interface a call that is asynchronous inside heph is
still answered in place when it goes to a presenter, or asks a source what it
yields or how it signs in: the plugin returns the answer from the call itself,
so a cancel is seen only once it has returned. A presenter's declaration is
read once, at load.
A source's probe and acquire get a context the host answers (the workspace
root, an environment lookup, a program lookup, a command run through the
host's exec runner), so a cdylib source neither spawns a process nor reads the
process environment. `crates/plugin-stabby/ABI_VERSIONING.md` has the entry.

Within 0.25.0, a presenter gained `check` (method 6: its parse-time config
check and the claims it makes), and its declaration the kinds it defines, the
content selectors, env prefixes and names it reserves, `uniform_claims` and
`env_claim`; all are JSON with defaults, so a presenter that declares none
reads as declaring nothing and checking nothing.

Within 0.26.0 (never released apart; the conditions are in
`ABI_VERSIONING.md`), a source may sign in itself: source ids 4
(`SOURCE_SIGN_IN`, at parse) and 5 (`SOURCE_LOGIN`), and context ids 6–12
(the state directory, read, write, remove, the stored choice, the terminal
and a choice). A plugin answers id 4 `None` unless its source signs in, and
an error there is the declaration's: the host never reads one as "no
sign-in".

`example/credential/` is a worked package: a two-source chain, a credential whose
source is a target, and a build step that leaks its own token so the redaction is
visible.
