# Credentials

A **credential** is a declared target. It names an identity that a build needs,
the ways to obtain it in each environment, and the shape it is presented in. The
consumer only names the credential. It never knows which identity it got, and
the cache key never knows that there was one.

A credential is one mechanism for every place where a build needs an identity:
commands in a target, OCI registries, `oci.docker_build` secrets, `http_fetch`,
private Go modules and runners. Without it, each of these needs its own partial
solution, with its own failure:

- A `pass_env` value is hashed into the def.
- A registry client falls back to anonymous access without a message.
- A runner captures its whole environment into a cached artifact that can reach
  the remote cache.

## The contract

> A credential grants **access**; it is not an **input**. A target's outputs must
> be identical whichever identity satisfied its credential requirement. A target
> whose *output* depends on *who* ran it is not cacheable, and says so with
> `cache = False`.

This has the same shape as the [scratch contract](SCRATCH.md), on purpose and for
the same reason. The question "does auth affect the build?" is vague. The contract
turns it into a rule that an author can check and a reviewer can enforce.

- **Nothing about a credential enters `hashin`**: not the material, not the
  chosen source, not the declaration, not even the names of the variables it
  presents.
- **A credential is acquired only on a miss.** A cache hit probes nothing, spawns
  nothing and prompts nobody.
- **heph cannot check the contract in general.** It offers an audit instead of a
  proof: `heph auth explain`, plus the `cache = False` convention.

### The rule that is easiest to get wrong

A presentation may carry only **material** and the handles needed to use it:
keys, tokens, the path of a token file, the argv of a helper. Anything that
**selects content** is an input, and belongs on the consumer as ordinary hashed
`env`.

This rule is narrower than it first looks. A region, an account or project id, a
subscription, an endpoint override and a profile name each select bytes. Suppose
a laptop resolves through one profile, and a runner resolves through a federated
role in another region. If a presentation carried the region, both would compute
the same input hash and serve each other's artifacts.

The profile that a *presentation* names is the exception, because heph generates
it. `heph.aws.process(profile = "ecr")` writes `[profile ecr]` into a config that
heph generates, and the consumer's own hashed command selects it
(`aws --profile ecr`). The name is a handle for one of the target's credentials.
The account behind it is the identity of that credential, and the contract above
already keeps the identity out of the output. A profile in the *ambient* config
is still a selector: it picks an account that nothing declared.

The `region` and `endpoint` of
[`heph.aws.s3_auth`](plugins/aws.md#hephawss3_auth) are the other exception.
They are in no key, because they only scope the signature. `region` is the
region the signature is made for, and `endpoint` is the server it may go to. The
URL that `heph.aws.s3_object` writes selects the content, and that URL is hashed.
The same holds for the `endpoint` of
[`heph.gcp.gcs_auth`](plugins/gcp.md#hephgcpgcs_auth), and for the `account` and
`endpoint` of [`heph.azure.blob_auth`](plugins/azure.md#hephazureblob_auth).
They only choose which host may get the token.

**How far heph enforces the rule.** A presentation accepts exactly four keys
(`env`, `files`, `helper` and `netrc`), so `present = {"region": …}` is rejected.
A *value* that selects content is not caught:
`present = {"env": {"AWS_REGION": "eu-west-1"}}` parses. It has the same shape
that `heph.aws.web_identity` uses to carry a role ARN, and a role ARN is a handle,
not a selector. Nothing visible from the outside tells the two apart.

So this half of the rule is a **convention**, on purpose. The alternative is to
fold the text of the presentation into the key of every consumer. That has two
costs:

- CI would lose remote sharing on every private fetch.
- Renaming a role would rebuild a workspace that does not depend on the role.

One risk remains. It needs all three of these at once:

- a read, gated by a credential, of a *mutable* reference;
- on a **cacheable** target;
- pushed to a shared remote.

The contract already names the fix: a content-addressed reference, or
`cache = False`. In exchange for the missing check, heph offers an audit and not a
proof: `heph auth explain`, and the rule written here.

### Two more cases that need care

**A gated fetch is cacheable only if the reference is content-addressed.** Pulling
an image by digest or a file by checksum is fine. Pulling `corp/base:latest` is
not. The server resolves the tag against the caller's principal. Two tenants
behind one tag then produce one hash and two different artifacts.

**Some outputs contain the identity.** Examples are a `terraform plan` that names
the account, and an output that embeds a presigned URL. Such outputs are never
cacheable. Their targets must carry `cache = False` whether or not they use a
credential.

## Model

| | |
|---|---|
| **credential** | a target with `driver = "auth.credential"`. Declares what is needed and how it may be obtained. Builds nothing, executes nothing, is never cached. |
| **source** | one way to obtain material. Has a *probe* (is this applicable here?) and an *acquire*; optionally a *login* and a *hint*. |
| **chain** | the credential's ordered `sources`. The environment picks the winner, not the author. |
| **material** | named string fields and files, plus an optional expiry. Never hashed, never in an artifact, never in an event, never in a def. |
| **presentation** | how material reaches the sandbox: environment variables, files, or a callback helper. |
| **reference** | `credentials = ["//auth:aws"]` on a consumer. An `Input` with `hashed: false, runtime: false` plus an annotation. |

The builtin `auth` plugin owns the declaration. It has the `auth.credential`
driver, the `heph.auth.*` functions, the generic source kinds and the generic
presenters. It has no provider. The functions belong to the plugin (see
`docs/PLUGIN_FUNCTIONS.md`), so they need no provider to carry them. `auth`
therefore appears in no provider listing and takes no `provider_state`.

A presentation in a vendor's format belongs to that vendor's plugin. The engine
itself knows no source kind and no format (see "Sources and presenters are plugin
components").

A credential is a target and not a field on the consumer, for the same reasons as
`scratch`:

- Settings live in exactly one place, so two consumers cannot disagree about
  which role to assume.
- The address gives packages, visibility and `heph query revdeps` for free.
- `heph auth status` has something to enumerate.

## Plugins

This page explains the model and the two builtin plugins that serve it: `auth`
and `http_fetch`. The one function of `http_fetch` is
[`heph.http_fetch.bearer`](#hephhttp_fetchbearer). Each vendor has a plugin with
its sources, presenters and BUILD functions. That plugin's page shows how to use
them in a real setup:

| Plugin | Manifest | Provides | Page |
|---|---|---|---|
| `aws` | `plugin-aws` | the `aws` and `aws.s3` presenters and the `aws` kind; `heph.aws.sso_account`, `sso_profile`, `ecr_login`, `process`, `web_identity`, `s3_auth`; the download function `s3_object` | [docs/plugins/aws.md](plugins/aws.md) |
| `gcp` | `plugin-gcp` | the `gcp` presenter; `heph.gcp.access_token`, `token_env`, `workload_identity`, `gcs_auth`; the download function `gcs_object` | [docs/plugins/gcp.md](plugins/gcp.md) |
| `k8s` | `plugin-k8s` | the `k8s.kubernetes` presenter; `heph.k8s.exec_credential` | [docs/plugins/k8s.md](plugins/k8s.md) |
| `oci` | `plugin-oci` | the `oci.docker` presenter; `heph.oci.docker`; the registry drivers' credentials | [docs/plugins/oci.md](plugins/oci.md) |
| `gh` | `plugin-gh` | the `gh.git` presenter; the `gh.app_token` source; `heph.gh.cli_token`, `job_token`, `actions_id_token`, `app_token`, `present`, `git`, `netrc`; the `gh.actions` CI detector and identity-token provider | [docs/plugins/gh.md](plugins/gh.md) |
| `azure` | `plugin-azure` | `heph.azure.workload`, `blob_auth` (no presenter: they present through heph's builtin ones); the download function `blob`; the `az://` cache backend | [docs/plugins/azure.md](plugins/azure.md) |
| `http_fetch` | none (builtin) | the `http_fetch` driver; the `http_fetch.bearer` presenter; `heph.http_fetch.bearer` | [below](#hephhttp_fetchbearer) |

Each of them, except `http_fetch`, needs an entry in `plugins:` in `.hephconfig`
(see "What to list in `plugins:`").

**Upgrading.** Older versions of heph served some of this without a plugin. It
needs the entry of its plugin in `plugins:`:

- A vendor preset (`heph.auth.aws_process`, `heph.auth.gcp`,
  `heph.auth.github`, `heph.auth.git`, `heph.auth.docker`, …) is a function of
  the vendor's plugin. The old `heph.auth.*` name does not forward to it, and
  fails as an unknown function. "Presenters", under "Sources and presenters are
  plugin components", maps each old name to the new one.
- An `s3://`, `gs://` or `az://` cache in `caches:` needs the `aws`, `gcp` or
  `azure` plugin. heph itself serves the scheme of no object store. Without the
  plugin, every command that uses the cache refuses to start (see "Who serves a
  cache's scheme").

## What an author writes

This example uses the functions of the `gh` and `aws` plugins
([gh](plugins/gh.md), [aws](plugins/aws.md)):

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

The example shows four design decisions:

- **The consumer only names the credential.** It has no branch for CI, no wrapper
  script and no environment names.
- **The declaration does not depend on the environment, but the chain does.** The
  same two entries serve a runner with workload federation and a laptop with an
  expired SSO session.
- **The region is on the consumer.** It selects bytes, so it is an ordinary
  hashed input.
- **heph does not reimplement Okta.** On the laptop it runs `aws sso login`, whose
  browser step already goes to the corporate identity provider.

One target can use several credentials of one vendor, such as two AWS accounts,
each on its own profile. The rules are those of the vendor's presenter: see
[Two AWS accounts on one target](plugins/aws.md#two-aws-accounts-on-one-target).

A credential target (`driver = "auth.credential"`) takes these options:

| Option | Default | Meaning |
|---|---|---|
| `sources` | required | The ordered chain (see [The chain](#the-chain)). At least one entry. |
| `present` | none | The presentation of every source that does not set its own (see [Presentation](#presentation)). |
| `ttl` | none | A lifetime for material whose source reports none. Set it under the true lifetime. Material with no expiry is never written to disk (see [Caching acquired material](#caching-acquired-material)). |
| `persist` | `True` | `False` keeps the material, and what is derived from it, only in the memory of the process that acquired it. It is never written to `<home>/auth/`, and each `heph` acquires it again. Reaches no hash (see [What is on disk](#what-is-on-disk)). |

## The chain

> A probe answers **"is this source applicable here?"**, not **"will it
> succeed?"**. The first applicable source *is* the source; an acquire failure is
> terminal, not a fallthrough.

Most readers first expect the opposite. This rule gives the order its meaning.
`oidc` is above `exec` because its probe fails cleanly on a laptop, and wins on a
runner. The rule is also why the probe of `exec` only needs to check that the
program exists.

If a chain went on to the next source after a failure, a misconfigured role in CI
would go unnoticed. The build would use whatever ambient identity the runner has.
Credentials exist to prevent exactly that accident.

heph *walks* the chain: it goes through the sources in order, probes each one, and
stops at the first that applies.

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

A bare address in `sources` is a reference. There is no `ref` kind. Every source
also accepts `when`, `credentials`, `present` and `hint`.

**`exec`'s `env`** sets variables for its command, its `login` and its refresh in
the sandbox. They are set over the acquire allowlist (see "The security
boundary").

- Its only template token is `${workspace}`, the workspace root. With it, a source
  can point a vendor CLI at a config that the repository commits.
- `PATH` is refused. The probe looks `run[0]` up on the `PATH` of the host (or of
  the runner). A source that replaced it would run a different program from the
  one the probe found.
- `env` is part of the declaration, and so of the resolution key. The key holds
  the rendered values, so two checkouts that share one heph home never share
  material.
- `env` is only the environment of the command. It is never presented to the
  consumer: a consumer's `AWS_CONFIG_FILE` is the config that heph generates for
  it.

**`exec`'s `pass_env`** gives its command host variables by name, as they are set
where heph runs. `pass_env = ["CLOUD_PROFILE"]` lets a vendor CLI use the login
that this variable selects, and the declaration does not fix the value.

- The command sees, from lowest to highest: the acquire allowlist, the transitive
  `env` of its tools, `pass_env`, then `env`. So `env` wins a name that both set,
  and the host's value for that name is not passed.
- A variable that is unset, or set to an empty string, is not passed.
- A credential that the source names (`credentials`) may not present a variable
  that `pass_env` passes. The error names `pass_env`.
- `pass_env` takes exact names (`[A-Za-z_][A-Za-z0-9_]*`), never patterns. The
  declaration therefore states every variable that the command can read, as the
  `pass_env` of a sign-in does.
- Duplicates are refused. So is `PATH`, for the reason that `env` refuses it.
- The names are part of the declaration. The values are part of the resolution
  key of the credential, never of a target's key. For each name, heph folds into
  the key a digest of the name and its value, or of the name and a mark for unset.
  The digest is keyed with the secret of the heph home, as an environment digest
  is.
- Material acquired under one value is therefore never served under another. An
  unset variable has another key than any set value.
- This material is stored, unlike material read from environment values. The
  values select the material, but they are not the material. Switching back to a
  value uses the entry stored for it again.
- `heph auth status` and `heph auth explain` compute the key from the current
  environment. They find the entry for the values that are set at that moment.
- `pass_env` reaches the key only when it is set. A source without it has the key
  that older versions of heph gave it.

**`exec`'s `timeout`** (a duration, default `5m`) bounds its command. heph stops a
command that is still running then, and the source fails with "`<program>` timed
out after <timeout>". This is a failure and not a cancellation. The chain's error
and its sign-in hint therefore read as for a command that exited non-zero.

- The clock runs from the spawn. Under a `runner` it runs from the runner's
  preparation, which the probe has already done.
- The default is `5m` so that a command which runs a browser or device-code
  sign-in itself has time to finish. A command that can wait longer on a person
  sets a longer one (`timeout = "30m"`), or moves that wait to `login`, which has
  no bound.
- `timeout = "0s"` is refused, and no value means "no limit".
- Unlike `env`, the timeout is **not** part of the identity of the declaration. It
  is never serialized, so it reaches no resolution key, and setting it keeps the
  cached material of the source.
- The refresh in the sandbox runs the same command under the same bound. `login`
  waits on a person and is not bounded by it.

### `exec` with `tools`

Without `tools`, an `exec` source runs whatever the `PATH` of the host (or of its
runner) resolves `run[0]` to. `heph auth explain` says so: `exec(aws) from host
PATH`. With `tools`, the CLI is an ordinary target. A fresh checkout then signs in
with the version that the repository pins:

```python
heph.auth.exec(["aws", "configure", "export-credentials", "--format", "process"],
    fields = {...},
    tools  = ["//tools:aws"],          # an address, optionally `|output`
)
```

- **The probe builds nothing.** It asks whether the def of each tool resolves
  here. If one does not, the source is skipped, and the skip names the address.
  Whether `run[0]` is among the tool's files is checked when the source acquires.
- **The first fetch builds the tools**, on behalf of the credential.
  - The edge goes from the credential to the tool. A tool that needs the
    credential it serves is therefore a cycle. heph refuses it and names its path,
    and does not hang.
  - heph stages the files of the tools through the shared stage (`<home>/stage`),
    linked and never copied. It links each file into one `bin/` directory. If two
    tools provide one name, the first in `tools` order wins.
  - This happens while the walk resolves the source, on the credential's own
    edges, and holds nothing. It never happens during the fetch of a source, which
    reaches no engine edge.
- **Held or stored material builds nothing.** Material that this engine holds is
  served before any walk. The walk builds the tools only when the command may run,
  which is when the store has nothing under the credential's key.
  - A helper presentation is the exception, because a helper refreshes during the
    run. The tools of its source, and those of every credential under it, are
    built whatever is stored.
  - If stored material lapses before the source runs, heph builds the tools then,
    still before the fetch of the source starts.
- **`run[0]` resolves only inside the tools.** A host binary of the same name is
  never run.
  - A bare name must match a file in `bin/` byte for byte, on every platform: no
    case folding, no normalization.
  - A relative path with a `/` is refused.
  - An absolute path must lie inside the staged tools.
  - A link that escapes the staged tools is refused.
  - A file that is not executable is an acquire failure that names it.
- **`PATH` is the tools' `bin/` first**, then the `PATH` of the acquire allowlist.
  Whatever the CLI itself spawns finds the other tools first.
- **The command runs in the kept sandbox**, in its `ws/` directory, not in the
  workspace root. A file that it writes stays readable by the owner only, and goes
  with the sandbox.
  - A workspace file is named by an absolute path or by `${workspace}`. The
    arguments after `run[0]` take this token as `env` values do
    (`run = ["aws", "--config", "${workspace}/tools/aws/config"]`). `$$` is a
    literal `$`, and no other token is accepted.
  - `run[0]` stays literal.
  - A rendered `run` is keyed rendered, as `env` is.
  - A source without `tools` runs in the workspace root and passes `run` as
    written.
- **The tools' `transitive` applies, as it would to a target** whose `tools` they
  were. It is the same merge, built on the credential's edge at the first fetch.
  - Its tools are staged the same way, after the source's own. A declared tool
    wins a `bin/` name.
  - Its runtime deps are linked from the shared stage into `ws/`, as into the
    workspace of a target. Hash-only deps are left out.
  - Its env is set over the acquire allowlist and under the source's own `env`,
    which wins a name. So does the env of a presented credential.
  - A passed variable is read from heph's environment when the sandbox is
    prepared.
  - `PATH` is refused, and so is a deferred reference in a value.
  - The conventions of the exec driver (`SRC_*`, `TOOL_*` and the like) are not
    set, because the command is not a target.
  - None of it reaches a key.
- **The sandbox is kept** for the life of the engine, at
  `<home>/auth/fetch/<pid>/<credential>-<n>` (owner-only). It holds the stage
  entries that it links.
  - A refresh from inside a run (the helper callback) runs the command there. It
    resolves no tool, so it never waits on a result lock.
  - An engine that kept no sandbox refuses the refresh (`RefreshCannot`, why
    `NoKeptSandbox`) and does not build one. The next consumer that heph admits
    then acquires afresh, and the walk of that acquire builds the sandbox.
  - The engine removes the sandbox when it exits. The next engine to start removes
    any that a crashed engine left behind. `heph tool gc` skips the stage entries
    that the sandbox holds.
- **`login` builds the tools first** and runs its argv the same way: argv[0] is
  resolved inside the tools, and their `bin/` is first on the user's `PATH`.
- **The tools are part of the declaration**, and so of the resolution key. Adding
  or changing an entry gives another key. The field reaches the key only when it
  is set, so a source without `tools` has the key that older versions gave it.
  - What the tools *contain* never reaches the key.
  - The tools of a credential never reach the def hash or `hashin` of its
    consumers. An upgraded CLI does not force another acquire.
- **`tools` with a `runner` is refused** at parse, because a runner owns its own
  `PATH`. (`runner = "local"` is this host, not a runner, and is allowed.)

`when` is a **fixed vocabulary** that heph evaluates: `ci`, `ci:<plugin>.<name>`,
`interactive`, `env:NAME`, `os:linux`, `os:darwin`. It is not an expression
language, on purpose. With a language, BUILD files would contain programs that
select credentials, and nobody could audit them.

The core does not know which CI system a job runs in:

- **`ci`** holds in two cases. One is that the conventional `CI` variable is set,
  non-empty and not `false` (in any case). The other is that any registered CI
  detector matches.
- **`ci:<plugin>.<name>`** asks only that CI detector. A plugin registers its
  detectors (`CiDetector`: a local name, a variable, and optionally the value it
  must hold, compared case-insensitively). Each is named as every plugin component
  is: `<plugin>.<name>`, or `<plugin>` for an empty local name. The `gh` plugin
  registers `gh.actions`: `GITHUB_ACTIONS=true`.
- **A `ci:<name>` that no plugin registers is refused** when a target that names
  the credential is parsed, before anything is probed. A typo or a missing plugin
  entry therefore shows on a laptop. Otherwise the chain in CI would skip the
  source without a message:

  ```
  `when = "ci:gh.actions"`: no registered CI detector `gh.actions` (registered: none);
  a plugin registers one, and `heph tool plugin list` lists the configured plugins
  ```

  If two plugins register one name, heph refuses the second when it registers.

  **Upgrading.** Older versions accepted `ci:gitlab_ci`, `ci:buildkite`,
  `ci:circleci` and `ci:jenkins`. Write `env:GITLAB_CI`, `env:BUILDKITE`,
  `env:CIRCLECI` and `env:JENKINS_URL` instead, which mean the same.

**A probe has 30 seconds.** If it has not answered by then, the credential fails:
"the probe of source `<label>` (`<component>`) did not answer within 30s".

- The walk does not go on to the next source. A slow probe says nothing about
  whether its source applies. Choosing the next source would switch identity
  because a tool was slow, and the chain exists to prevent that.
- A run that needs the credential fails, and `heph auth explain` fails.
  `heph auth status` reports the credential unavailable and names that source.
- The bound is that long because of a `runner`. A probe under one includes the
  runner's first preparation in the request, such as the evaluation of a devenv
  shell.
- When heph drops a probe at the bound, a command that the host runs for it stops.
- `exec`'s `timeout` bounds the acquire, not the probe.

### `http` and `socket`: one request whose response is the credential

Some endpoints hand out a token on request: a cloud metadata server, a local token
broker, a SPIFFE Workload API sidecar. They need no CLI:

```python
heph.auth.http("http://metadata.google.internal/computeMetadata/v1/instance/service-accounts/default/token",
    headers = {"Metadata-Flavor": "Google"},
    fields = {"token": "access_token"}, expires = "expires_in",
    probe = "connect", when = "env:GCE_METADATA_HOST")

heph.auth.socket("/run/broker/agent.sock",
    request = {"method": "POST", "path": "/v1/token", "body": '{"aud": "$AUDIENCE"}'},
    kind = "bearer", ttl = "10m")
```

heph reads the response body as `exec` reads stdout. `fields`, `expires`, `kind`
and `ttl` mean the same. A body that does not parse is an error, and the error
never quotes the body.

- `http` makes one `GET` to `url`, with `headers`.
- `socket` sends one request over the Unix socket at `path`. `~/` is the home
  directory, and a relative path is from the workspace root. `request` is the
  request path (default `"/"`, a `GET`), or a dict of `method` (`GET` or `POST`),
  `path` (from `/`), `headers` and `body`. A `body` needs `method = "POST"`.

**`expires = {"jwt_exp": "<path>"}`** (`http` only) says that the JSON value at
the path is a JWT, and that its `exp` claim is the expiry of the material.

- heph parses the claim and **never verifies** it. The claim only says when to
  fetch again, never whom to trust.
- In these cases the material has no expiry, and the acquire never fails:
  - the token is not a three-segment JWT;
  - the payload is over 16 KiB, or is not base64url JSON;
  - the `exp` is missing, is not a whole number, has already passed, or is more
    than a year away.

  The reason is logged, and never any part of the token.
- `heph.gh.actions_id_token` declares it. On every other source `expires` is a
  path, and the dict form is refused.

**`$NAME` is a host variable.** It is allowed in `url`, in a header value, and in
the path, headers and body of a socket request.

- heph reads it from the host environment when the credential is acquired. The HTTP
  client never reads it.
- `$$` is a literal `$`. Any other `$` (`${NAME}`, a bare `$`, `$1`) is refused
  when the declaration is parsed. A typo therefore fails on every machine, and not
  at acquire.
- The file path of a socket takes no `$NAME`.
- Material fetched with a `$NAME` is never kept on disk (see "Caching acquired
  material").

The network rules are fixed, not options:

- **No redirects.** A `3xx` is an error. A credential request often carries a token
  in a header, so it only ever reaches the host that the declaration names.
- **No proxy.** heph does not read `HTTP_PROXY` and similar variables. No variable
  that the declaration does not name changes where the request goes.
- **The body is bounded at 256 KiB.** A token response is a few kilobytes. Anything
  past the bound is an error.
- **`timeout`** (a duration, default `30s`) bounds the request. If it has not
  answered by then, the source fails with "did not answer within <timeout>".
  `timeout = "0s"` is refused. As with `exec`, it is not part of the resolution
  key.
- **Errors name the declaration, never the request.** An error or a label says
  `the GET of https://host/path`, with the declared URL and without its query. The
  query is where a URL carries a key. The error never quotes a header value,
  the expanded URL or the body. Header values are marked sensitive, so the logs of
  the HTTP library leave them out.

By default the probe makes no request. The source applies where its `when` says,
and where every `$NAME` that it reads is set. A skip names the unset variables.
Give the source a `when` that selects the hosts where the endpoint exists.

Some metadata servers exist on one host and not on another. For these,
`probe = "connect"` also opens a TCP connection to the host and port of the URL,
bounded at 5 seconds. `probe` is not part of the resolution key either. The probe
of a `socket` checks that the path exists and is a socket, and connects to
nothing.

A socket path must be shorter than **104 bytes**. heph checks this at parse, and
again after it joins `~/` or the workspace root to the path. This is the `sun_path`
limit of macOS (that of Linux is 108), so a declaration that works on one platform
works on the other.

### Material kinds: what a source yields meets what a presenter reads

Every source **yields** a known set of material fields, and every presentation
**reads** one. heph checks the two against each other when it parses the
declaration. A source that could never feed its presenter therefore fails on every
machine, not only on the one where that source wins.

A kind is **registered**, not built in. Each presenter declares the kinds that it
defines: a name, the fields that material of that kind always holds, and the
fields it may also hold. A kind name is defined once across every registered
presenter.

- `auth` defines the generic kinds: `bearer` (`token`), `id_token` (`id_token`),
  `basic` (`username`, `password`) and `files` (named files that a presentation
  reads as `${file:<name>}`).
- A vendor's kind belongs to the vendor's plugin. The `aws` plugin defines `aws`
  (`access_key_id`, `secret_access_key`, optional `session_token`).

The check at parse asks the registry. It knows a vendor's kind only when the
workspace configures that plugin. A source yields:

| Kind | Fields |
|---|---|
| `env` | one per variable, named in lower case: `env(["GH_TOKEN"])` yields `gh_token`; with a declared `kind`, see below. With `fields` instead of names, the keys of `fields`: `env(fields = {"username": "CI_LOGIN", "password": "CI_SECRET"})` yields `username` and `password` |
| `file`, `exec`, `http`, `socket` | the keys of `fields`; with no field map naming a JSON path and no `expires`, the raw text as `value`, or as the declared `kind`'s field |
| `oidc` | `id_token` |
| `passthrough`, *an address* | not known until it is acquired |

A presenter reads the fields that its presentation names:

- the `${<field>}` tokens of a template;
- the fields that a helper presenter declares it reads. The `aws` presenter reads
  `access_key_id` and `secret_access_key`, and also accepts each under the
  spelling of the AWS CLI;
- the fields that the `login` and `password` of a netrc name.

When a source lacks one, parsing the credential fails. The error names the source
by index and label, what it yields, the missing fields, and the kinds that the
presenter accepts:

```
credential //auth:gh: source 1 (env(GITHUB_TOKEN)) yields no single kind (fields: github_token),
but `gh.git` needs `password` (spelled token or password or value); it accepts basic, bearer
```

What a presenter reads can depend on its config, and so can the kinds it accepts.
`oci.docker` reads a `username` from the material unless the presentation sets one
([docs/plugins/oci.md](plugins/oci.md#hephocidocker-and-the-ocidocker-presenter)).
A source that yields only a token therefore fits it only with `username`. A field
that a presenter could take from its config carries a hint, and the refusal ends
with that hint (`… it accepts basic. A registry takes a token as the password of
basic auth, under a username of its own convention: pass it as `username = "…"`
…`).

**Upgrading.** This check is a **hard break**. Older versions accepted a
declaration whose fallback source never matched its presenter, wherever an earlier
source won. Such a declaration fails everywhere. Fix the source (a field map that
names what the presenter reads) or the presentation.

The material of a `passthrough` or a target is known only after it is acquired.
heph checks such a source then, before it presents anything. A mismatch fails the
consumer and writes nothing into its sandbox.

**Literals.** An entry of a field map may be a fixed value instead of a path into
the output: `fields = {"username": heph.auth.literal("AWS"), "password":
"Token"}`.

- A literal is not material, and is not redacted.
- It is part of the resolution key of the source. It is tagged there, so a literal
  `"token"` and a path `token` never share a key.
- A field map that holds only literals, with no `expires`, still reads the raw
  text, as `value`, beside them.

**A declared kind.** `env`, `file` and `exec` take `kind = "bearer"` (or
`id_token`, `basic`, `aws`) to state what they yield, instead of leaving it to the
field names. heph checks a declared kind **by name** when it parses the declaration:

- A raw text goes into the one field of the kind that nothing else supplies, not
  into `value`. `heph.auth.exec(["gh", "auth", "token"], kind = "bearer")` yields
  `token`. `kind = "basic"` with `fields = {"username":
  heph.auth.literal("AWS")}` makes the output the `password`.
- An `env` source with one variable puts it in the field of the kind:
  `env(["GITHUB_TOKEN"], kind = "bearer")` yields `token`.
- For variables that are not named after the fields, `fields` maps each material
  field to the variable it is read from:
  `env(fields = {"username": "CI_LOGIN", "password": "CI_SECRET"}, kind =
  "basic")`.
  - It must name every field that the kind holds.
  - It replaces the list of names. A source with both, or with neither, is
    refused.
  - A literal is refused in the `fields` of an `env` source, because a fixed value
    is not read from the environment.
  - As with names, the probe skips the source unless every variable that `fields`
    names is set.
- A JSON field map must name each field that the kind holds, spelled as the kind
  spells it (`access_key_id`, not `AccessKeyId`).
- These are refused, and the error says which: a field that belongs to another
  kind, `kind = "files"`, and a kind whose fields a raw text cannot fill (`aws`,
  or `basic` with no literal).

A source with no `kind` gets its type from its field names. `kind` reaches the
resolution key only when it is set, so such a source keeps the key that older
versions gave it. In the dict form of a source, the declared kind is spelled
`yields`, because the dict's own `kind` names the source kind.

**A source's `ttl`.** `exec` and `file` take `ttl = "45m"`. It gives an expiry,
counted from the acquire, to material that reports none.

- It comes before the credential's `ttl` (see [Caching acquired material](#caching-acquired-material)),
  which then applies only to sources that set none. A chain can therefore bound
  each source by the life of its own token.
- As with the credential's `ttl`, set it under the real lifetime.
- It reaches the resolution key, in whole seconds, only when set.

The `ttl` is counted from heph's acquire, not from when the token was minted. A
command that prints a cached token can return one that has already used part of its
life. For such a command, set `ttl` under the shortest remaining life that the
command guarantees, not under the token's full life. It is better to read the
expiry that the command reports.

**Which expiry wins.** A reported expiry wins over a declared `ttl`. The order is:
the source's `expires` (or, on `http`, the `exp` of a JWT), then the source's
`ttl`, then the credential's `ttl`. A `ttl` applies only to material that reports
no expiry.

| Material's expiry comes from | When |
|---|---|
| the source's `expires` field, or a JWT's `exp` (`expires = {"jwt_exp": …}`, `http` only) | the response carries it, and for a JWT, its `exp` is usable |
| the source's `ttl`, counted from the acquire | the source reported none |
| the credential's `ttl`, counted from the acquire | neither did, and the source sets no `ttl` |
| nothing: a snapshot | none of the above. This includes the id_token of an `exec` source: only an `http` source that declares `jwt_exp` reads a JWT's `exp` |

`heph auth explain` shows both sides of the check under each source. The first line
is `yields <kind>`. It shows the fields instead when they make no single kind, or
"a kind known at acquire". Then comes one line per presenter, `presented by
<component>, which accepts <kinds>`.

### Why `exec` has exactly one output format

`exec` has no option such as `format = "aws_process" | "gcp_executable" |
"az_token"`. Such an option would put parsing code for each cloud into heph. One
generic JSON field map expresses all three. A user can also write it for a tool
that heph does not know: that takes a BUILD file, not a pull request to heph.

### Which presets exist, and which deliberately do not

**Presentation presets exist.** A presentation is a third-party wire format with
exactly one correct encoding: the AWS credential-process JSON, the `ExecCredential`
of client-go, the three keys of the Docker helper. An encoding written by hand is
easily wrong in a small way. The set is closed, because the number of such formats
is small and known.

**Core has no source presets.** `auth` ships no `heph.auth.vault()`, no
`heph.auth.op()`, no `heph.auth.aws_sso()`. That list has no end: every secret
manager, every cloud CLI, every internal tool of every company. Each entry would
fix one workflow in heph and go out of date. It would save only four lines of
`exec` with a field map. **A source is `exec` (or, for an endpoint, `http` or
`socket`) with a field map, or it is a target.**

**A vendor plugin may ship pure functions that write one for you.** A vendor's CLI
has conventions that a user should not have to look up: the command, the field map,
the expiry key and the login command. The vendor's plugin can ship a BUILD function
that returns the `heph.auth.exec(...)` (or `http`, or `env`) source that a user
would have written. The user declares the CLI as a tool target.

The function is pure: it reads no environment, runs nothing and adds no source
kind. The generic source that it returns does the acquire. The expansion therefore
parses, keys and runs exactly as the hand-written form does. An engine test holds
the resolution key of each expansion to that of the hand-written one. The next
section lists the functions that heph's own plugins ship.

Two functions instead declare a source of their own plugin, for what no generic
source can do:

- `heph.aws.sso_account` keeps a sign-in (see
  [Sources that sign in themselves](#sources-that-sign-in-themselves)).
- [`heph.gh.app_token`](plugins/gh.md#hephghapp_token) signs its requests with a
  private key.

### Vendor functions

The `aws`, `gcp`, `k8s`, `oci`, `gh` and `azure` plugins ship these. The page of
each plugin writes every one out as the source or presentation that it returns (see
"Plugins"). A CLI comes from a tool target that you declare (`tools`, one address or
a list), never from the host.

A function needs the entry of its plugin in `plugins:` in `.hephconfig` (see "What
to list in `plugins:`"). Without it, the BUILD file is refused at evaluation. The
error names the plugin and says to add its entry:

```
auth/BUILD:3:18-36: heph.aws.sso_profile: no plugin named "aws"; plugins with functions: auth, fs, http_fetch, relocate.
A plugin's functions exist once the workspace configures it: add its entry to `plugins:` in
`.hephconfig`. See `heph inspect functions`
```

Every source function also takes `when`, `credentials`, `present` and `hint`,
copied onto the source as written. A given `when` or `hint` replaces the function's
default. `heph.gh.app_token` takes no `credentials`, because it runs no command to
give them to.

The functions that run a CLI also take `bin`, the file name of the CLI in the
tools. It is `run[0]`, and the first word of each default `login` argv. An empty
string is refused for `bin` and for every other optional text argument. It is not
read as "not given".

| Plugin | Its functions, written out |
|---|---|
| `aws` | [`sso_account`, `sso_profile`, `ecr_login`, `process`, `web_identity`](plugins/aws.md#credentials), [`s3_auth`](plugins/aws.md#hephawss3_auth) |
| `gcp` | [`access_token`, `token_env`, `workload_identity`](plugins/gcp.md#credentials), [`gcs_auth`](plugins/gcp.md#hephgcpgcs_auth) |
| `k8s` | [`exec_credential`](plugins/k8s.md#credentials), and why GKE and EKS need none |
| `oci` | [`docker`](plugins/oci.md#credentials) |
| `gh` | [`cli_token`, `job_token`, `actions_id_token`, `app_token`, `present`, `git`, `netrc`](plugins/gh.md#credentials) |
| `azure` | [`workload`](plugins/azure.md#credentials): an identity token as a `0600` file named by `AZURE_FEDERATED_TOKEN_FILE`, beside `AZURE_CLIENT_ID` and `AZURE_TENANT_ID`; [`blob_auth`](plugins/azure.md#hephazureblob_auth) |

**`heph.auth.oidc(provider, …)` names its provider.** There is no default and no
detection. The provider is a reference, named as every plugin component is:
`<plugin>.<name>`.

- `"auth.generic"` is the provider of `auth` itself: a token named by
  `HEPH_OIDC_TOKEN` or `HEPH_OIDC_TOKEN_FILE`.
- Every other provider is an identity-token provider that a plugin declares
  (`IdTokenProvider`: a local name and one of the plugin's own functions).
  `heph.auth.oidc` calls that function through the function registry with the same
  arguments. For example, the `gh` plugin declares `actions`, referenced as
  `gh.actions`, as `heph.gh.actions_id_token` (see
  [gh](plugins/gh.md#the-ghactions-identity-token-provider)).
- A plugin that declares one of these is refused when it registers: a provider whose
  function it does not export, a local name outside the naming rule, or the same
  name twice.

A call that names no provider fails at BUILD evaluation and lists the providers
there are:

```
heph.auth.oidc names no identity-token provider: name one, as in
`heph.auth.oidc("auth.generic", audience = …)`; the providers are auth.generic, gh.actions.
A plugin's provider is `<plugin>.<name>`; `heph tool plugin list` lists the configured plugins
```

A reference that no configured plugin declares fails too. The error says which part
is missing: the plugin, or the provider in a plugin that is configured:

```
heph.auth.oidc("gh.actions"): `gh.actions` would be the `gh` plugin's, and this workspace
configures no plugin `gh` with identity-token providers: add its entry (`path:` or `url:` of
its manifest) to `plugins:` in `.hephconfig`. The providers are auth.generic;
`heph tool plugin list` lists the configured plugins
```

The reference is only the argument of the function, so nothing about it reaches a
key. The source that the function returns declares what it acquires:

- `auth.generic` is `{"kind": "oidc"}`, labelled `oidc`. It reads the token from
  `HEPH_OIDC_TOKEN`, else from the file that `HEPH_OIDC_TOKEN_FILE` names.
- `gh.actions` is the `http` source of `gh`.

<!-- tested: crates/builtins/src/plugincredential/functions.rs::{a_bare_oidc_is_refused_listing_the_providers, oidc_without_a_declaring_plugin_lists_the_providers}; crates/plugin/src/function.rs::an_id_token_provider_is_refused_unless_its_plugin_exports_it_once; crates/e2e/tests/credential.rs::{a_bare_oidc_is_refused_at_evaluation_naming_the_providers, a_github_actions_oidc_without_the_gh_plugin_is_refused_naming_it} -->

An `oidc` source dict has no `provider`, because it would select nothing. A
hand-written `{"kind": "oidc"}` dict cannot call a plugin. One that names a
`provider` (any value, `generic` included) is refused at parse. The error points at
`heph.auth.oidc("<plugin>.<name>")` and `heph.auth.oidc("auth.generic")`.

<!-- tested: crates/builtins/src/plugincredential/source.rs::{an_oidc_source_has_no_provider, an_inline_oidc_with_a_plugin_provider_points_at_the_function} -->

## Sources with dependencies

### A source can be a target

A source may be a plain target reference. The target produces the material as its
outputs, and the credential presents them. A referenced target is either a producer
or another credential to delegate to. Its driver decides which, so this needs no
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

Because the producer is a target, it has everything a target has: the runner,
tools, deps, the collection of outputs, the sandbox, cancellation and process
supervision. It also follows the rule of the project that every subprocess goes
through one place.

This form has three constraints:

- **It has no cheap probe.** You cannot ask a target "is this applicable here?"
  without running it. So `when` selects a target source, and not a probe. The two
  questions divide correctly: "am I in CI" is a `when`, and "is the AWS CLI
  installed" is a probe.
- **Its outputs must not become cached artifacts.** A target used as a source of a
  credential must be `cache = False`, and heph enforces this at resolution. heph
  runs it through `execute` directly and takes the bytes of its outputs into the
  credential store at `0600`. `cache_locally` is never reached, and no artifact for
  the target ever exists.
- **Its failed process is its own failure.** A producer that exits non-zero, is
  killed or times out is reported as a failing dependency is.
  - Its box is headed `✗ //auth:_producer · exit status 1`. Each consumer never
    ran, and is skipped, naming the producer (`--json` `outcome: "skipped"`, `root`
    the producer). The report never says `✗ //app:use · exit status 1`, which would
    mean that the command of the consumer exited.
  - The box reads as that of a dependency. It has no `credential K via target(…)`
    line, because its `reached by:` names the credential. It has `log: none kept
    (credential material)` where the box of a dependency names `heph log`.
  - If a producer fails before its process ends, the failure belongs to its
    consumer. Examples are its own credential lapsing, or its approval being
    refused.

**How a target's output becomes material:** by one convention, not by
configuration.

- An output group named `credential` is read as JSON, and its top-level keys become
  fields.
- Every other group becomes a named file, reachable as `${file:<group>}`.
- Expiry comes from `expires_at`/`expires_in` in that same JSON, or from the
  credential's `ttl`.

An inline `exec` source needs a `fields` map instead, on purpose. The `run` of a
target can pipe through `jq` and shape its own output, so it needs no map. The
vendor decides what a vendor's CLI prints, so `exec` needs one.

### A source can need a credential

A source that calls a secret manager has to authenticate to the secret manager. It
does so with a credential, and not with a second, private way to log in. A source
declares `credentials`, and heph presents them to its subprocess exactly as to any
consumer.

```python
heph.auth.exec(["vault", "kv", "get", "-field=token", "secret/cloudflare"],
               credentials = [vault_login])
```

Secret managers therefore need no source kind of their own and no preset. They are
`exec` with a field map, or a target when the tool lives in an environment.

A source may not need the credential it is acquired for, directly or through other
credentials. Such a loop fails as
`credential loop: //auth:a → //auth:b → //auth:a`, in walk order from the first
member reached. The failure belongs to the credential whose source closes the loop
(`//auth:b` here), and it points at that credential's `sources`. The usual fix is a
bootstrap credential that reads no state of its own.

### Does the produced file hold a secret?

That question decides whether a credential is involved at all.

- A file **with a secret in it** is material and belongs to a credential. It is
  presented at `0600`, kept out of the build cache, and deleted at run end. An
  example is a Rancher kubeconfig, which embeds a bearer token.
- A file that only **says how to obtain a secret** is an artifact and belongs to a
  target. The `transitive` of the target carries the credential that the file will
  need. An example is a GKE or EKS kubeconfig: an endpoint, a CA, and a stanza that
  names an auth plugin.

## Presentation

There are three shapes, listed in order of preference. They differ in one thing:
what happens when a token expires while a target is still running.

| | Survives expiry | |
|---|---|---|
| `helper` | **yes** | heph writes a config file that names `heph __auth-helper` as the tool's own credential process. The tool calls back whenever it needs a fresh credential. There is no loopback server, no file rewriting and no background refresh task. |
| `files` | sometimes | The host writes them at `0600` and destroys them at run end. `${file:name}` resolves to the absolute path. heph rewrites a file before expiry when the material has one (see "Refresh ahead" below). The file survives expiry if the consuming SDK reads it again and the runner does not pin it (see "A runner that pins the file" under "Refresh ahead"). |
| `env` | **no** | Static material, given once. If it expires while the target runs, the target fails. |

### Refresh ahead: files rewritten before they expire

heph rewrites a presented file of expiring material in place, before the material
in it expires, for as long as the run lasts. You declare nothing: this is on for
every file that qualifies.

**What qualifies.** A file qualifies when a presenter renders it from material that
has an expiry, and its bytes depend on the material.

- The expiry is the source's own (an `expires_at`, or the `exp` of a JWT on an
  `http` source that declares it), or the credential's `ttl`.
- To see whether the bytes depend on the material, heph renders the presentation
  twice with two dummy materials. It keeps the files whose bytes differ. A `helper`
  kubeconfig or an `external_account` document names the helper and holds no token,
  so it never qualifies.
- Material with no expiry never qualifies, and neither does an `env` presentation.
- A run with nothing that qualifies spawns no task and allocates nothing for it. A
  cache hit runs no source and starts no refresh.

**When it refreshes.** One task per run serves every qualifying credential of that
run. Each attempt runs on its own, so a source that takes its whole timeout delays
no refresh of another credential. Let `L` be the material's lifetime
(`expires_at − acquired_at`) and `s = min(60s, L/2)` the skew margin. The refresh
point is

```
expires_at − (s + min(L/4, 5 min)) − j
```

where `j`, in `[0, min(L/20, 30s))`, is a jitter derived from the run and the
credential. With it, many runs that hold one token do not refresh at the same
moment.

- A one-hour token refreshes about 6 minutes before it expires, and a two-minute
  one about 90 seconds before.
- Two attempts for one credential in one run are at least **15 s** apart. This is
  the floor. A lifetime under 60 s (four floors) refreshes at that floor, and heph
  says so once (`short_lifetime`).
- If the point has already passed when the run starts, the task tries at once. The
  target starts with the old file, which is still usable.

**What a refresh runs.** It runs the source that the first fetch chose, again, as a
lapse would (see "The callback asks the run, not the chain"). The `ttl`, the kind
check and the store key are the same. It never walks the chain and never builds.

- Before it runs the source, it takes a fresher store entry that another process
  wrote. It checks before it takes the credential's lock, and again under the lock.
- Fresher means that the entry expires later than the material that the run holds.
  The run's own entry, still in the store, is never taken as the result. A timer
  can fire before the refresh point of that entry, because the jitter moves it
  earlier. The task then runs the source, and does not report `still_current`.
- In a process, one refresh runs per credential at a time. At most four source
  commands run at once across credentials.
- A permit covers only the source command. It is taken under the lock, after the
  second look at the store. A refresh that waits on another process's lock, or that
  resolves the credentials of a nested source, holds none.
- heph writes the new file beside the old one and renames it over the old one. A
  reader sees the old bytes or the new ones, never a partial file.
- The rewrite reaches nothing hashed: not the def, not `hashin`, not a stored
  artifact.

**A slow presenter.** A rewrite asks its presenters for the new files while it
holds no lock on the run's files. It takes that lock only to write them. So a
presenter that waits delays neither the rewrite of another credential of the run
nor the end of the run:
- all the presenters of one rewrite together have 30 seconds. Past them the
  rewrite fails as `render_failed` and the old files stay;
- a run that ends drops the call and writes nothing more;
- a rewrite writes nothing if newer material of the same credential overtook it;
- several credentials can share a document (a netrc, the config of a cloud CLI).
  heph merges it again when another credential's part of it changed meanwhile, up
  to 16 times. Past them the rewrite fails as `write_failed`, and is tried again
  after the floor.

Two limits remain:

- A presenter that waits holds one slot of the process's pool for blocking work,
  for up to those 30 seconds. The pool has twice as many slots as the machine has
  cores, and every run shares it. Many slow presenters at once can therefore still
  delay other runs.
- A second refresh of the same credential in the same run waits for the first
  one's rewrite too.

**A source that names credentials of its own** needs more work. It too runs again
the resolution that the run's first fetch kept, and reads no declaration.

- A refresh never switches a running target to a declaration that it did not start
  with. An edit made during the run reaches the next run. (No refresh produces the
  `declaration_changed` reason. It stays in the `--json` and session formats so
  that older recordings still read.)
- heph acquires the credentials of the source as a first fetch would, then runs the
  source again. All of it is bounded at 120 s (`timed_out` past it).
- A source that is a target, or runs through a runner target, is never run again
  during the run, because it would need a build. The task reports `cannot_refresh`
  (`target_source`) once for it and stops for that credential.

**When it fails.** The target keeps the old file until it expires. heph does not
fail the target for it.

- The failure is remembered against the store entry. The task tries again only
  after the entry changes, through a `heph auth login` or another process's
  refresh.
- A target that starts later can need the credential when its material is no longer
  usable. That target takes the failure as its own. It fails with the same error
  that its own fetch would give, without running the source, until the entry
  changes. So if a source recovers during the run, the targets that start after its
  failure do not try it again.
- A cancelled refresh is never remembered.
- A failure that is not the source's answer is not remembered either. A
  `render_failed` is retried with the next material, at its own point. A
  `write_failed`, or a nested refresh past its 120 s bound (`timed_out`), is
  retried after the floor. heph writes the files of material that it already holds
  again without running the source.

If the target then fails, its failure report names:

- the credential and its files;
- the reason, with the source's exit code;
- the old expiry (RFC 3339), and whether the target ended before or after it;
- the next action for that reason.

The report offers `heph auth login <addr>` only where a sign-in can help. That is a
source that needs one (`login_required`), or a source that declares a `login` and
whose command failed (`source_exit`). The `failed` event then carries the
`heph auth login` command as argv in `outcome.remedy`. The field is empty for every other reason, including
`write_failed`, `timed_out` and `other`.

**The event.** Each step is a `credential_refresh` build event. heph records it in
the session, and carries it on the target's `heph run --json` entry as
`credential_refresh` (see `docs/JSON_OUTPUT.md`). It has these fields:

- the credential, the consumer and the files;
- `via`: `file` (the run's task), `helper` (a tool that called back) or `env` (an
  environment variable that holds a snapshot, on its `snapshot_only` event);
- `from`, when it refreshed: `source` or `store`;
- the old and the new expiry;
- the attempt, and the next one planned;
- `outcome.kind`, one of:

| `kind` | Meaning |
|---|---|
| `armed` | The task took this credential: once per run, with the first point, the lead and the floor. |
| `refreshed` | heph took new material and rewrote the files. |
| `still_current` | The source gave material that expires no later than what the run holds. Nothing is rewritten. |
| `failed` | The refresh failed. `reason.kind` is `source_exit` (with `code`), `store_stamp_unchanged`, `cancelled`, `login_required` (with `command`), `timed_out`, `render_failed`, `write_failed` (the files were rendered but could not be written: a full disk, a permission), `file_pinned`, `declaration_changed` (only in older recordings) or `other` (a failure with no kind of its own, such as the store refusing the write or the material failing its kind check; the log's message says which). |
| `busy` | Another process held the credential's lock past its bound. Retried after the floor. |
| `cannot_refresh` | The source cannot be run again during the run. The reason is `target_source` (a target or runner-target source), `no_sandbox`, `no_source`, `not_held` or `during_sign_in`. `not_held`: nothing held records how the material was acquired, so there is no resolution to run again. `during_sign_in`: the holder is a `heph auth login` command, served only what was acquired before the sign-in took its state's lock. The task stops for this credential. |
| `short_lifetime` | The material lives under 60 s, so the floor sets the pace of the refreshes. |
| `snapshot_only` | Material that cannot be refreshed in place; `reason` says which: |
| ↳ `reason: file_pinned` | A presented file that the runner bind-mounted (see "A runner that pins the file" below): rewriting it failed with `EBUSY`. Reported once. The file is not rewritten again. |
| ↳ `reason: env` | An environment variable holds material that expires within 15 minutes, or within the target's `timeout`. Reported once when the run starts, with a warning that names the variables. |
| ↳ `reason: runner_pinned` | The files were rewritten, but the target runs through an exec runner that keeps the files it started with (see "A runner that pins the file" below). The target keeps the old token until it expires. Reported in place of `refreshed`, with one warning per credential. Unlike `refreshed`, a repeat collapses. |
| `stopped` | The run ended and the task stopped. Counts `attempts`, `refreshed` and `failed` over the run. `refreshed` counts only rewrites that the target sees, so not a `runner_pinned` one. |

A repeat collapses: heph does not emit an attempt again if its outcome (its reason
included), `via` and `from` are those of the last event for that credential. Times
and the attempt count do not make two attempts different. `refreshed` never
collapses, because each carries its new expiry. `stopped` counts every attempt,
collapsed or not.

The event and its warnings carry no material. The record of a failed target keeps
the last 32 of its events (`credential_refresh` in `heph inspect failure --json`,
see `docs/FAILURE_OUTPUTS.md`).

**Predicting it: `heph auth explain`.** `explain` says what refresh ahead would do
for a credential (`refresh:` and `expires` lines; `refresh` and `expiry` in
`--json`, see `docs/JSON_OUTPUT.md`). It gives one of these:

- `file_rewrite`, with the lead and the point;
- `on_demand`, when a helper fetches on each call;
- `snapshot`, with why: no expiry (and the JWT's reason when the source reads one),
  or no presented file carries the material.

It also says where the expiry came from (`source`, `ttl` or `jwt_exp`). It computes
this with the function that a run's timer uses, over the same two dummy renders,
and writes nothing.

`explain` acquires nothing. It predicts only from material that this process or the
credential store already holds (`from: process|store`). In these cases it does not
predict:

- **Nothing holds the material.** This is so before a run or `heph auth login` has
  acquired it. It is also so for material that the store never keeps (that of an
  `env` source, an Actions id_token). `explain` says "not predicted: nothing holds the
  material yet" (`--json`: `mode: not_predicted`, `reason: nothing_held`).
- **The key depends on other credentials.** A credential whose source names others
  is keyed on their keys. `explain` computes each from its declaration and the
  source that its walk chooses, as an acquire would. It then looks the entry up
  under the result. It says that the key depends on those credentials, which it
  does not acquire (`reason: depends_on_parent`, with `parents`), in two cases:
  - The store holds material for the credential, but not under that key.
  - The key cannot be computed: a parent whose chosen source is a target, or a
    target source.

  A parent whose material derives from the environment keys its children on a
  digest. Only acquiring the parent gives that digest.
- **It cannot render a presentation without a build.** The result is
  `not_predicted` with `render_failed`, and the expiry is still given.

This is a prediction, not a guarantee. `explain` cannot see a runner that pins the
file, or a tool that reads it once.

**What it does not cover.**

- **A runner that pins the file.** A runner that copies the auth directory, or
  bind-mounts one file, pins the old inode. That target keeps a snapshot.
  - Each runner says whether it pins (`pins_presented_files`). The builtin `local`,
    `wrap` and `session` runners and the `oci` runner do not. heph treats a runner
    that does not say as one that pins.
  - Through a runner that pins, a rewrite still happens. It is reported as
    `snapshot_only{runner_pinned}` and not as `refreshed`, and `stopped` does not
    count it.
  - A rename that fails with `EBUSY` marks the file `snapshot_only{file_pinned}`
    once, and heph stops rewriting it.
  - `docs/EXEC_RUNNERS.md` describes this from the side of the runner.
- **An SDK that reads the file once** keeps the token that it read. Refresh ahead
  rewrites the file, but it cannot make a tool read it again.
- **Environment variables are snapshots.** Every variable that holds material is
  given once. An example is `GOOGLE_OAUTH_ACCESS_TOKEN` of the Terraform (and
  OpenTofu) google provider: an apply that outlives the token fails because the
  token expired. For that reason `heph.gcp.token_env()` presents it empty, and
  serves the token through ADC. Only `token_env(adc = False)` sets it.
- **A run without log capture** (an invocation run, such as an interactive rollout)
  scrubs the terminal and the session recording only of the values it started with.
  If the target itself prints a refreshed token there, the token is not scrubbed.
  The scrub of its failure still learns every refreshed token.
- **A token more than four refreshes old leaves the live redaction sets.** Each set
  keeps, per credential, the current token and the previous four.
  - A value that the target got when it started stays scrubbed for as long as any
    credential of the run still holds it. The snapshot in an environment variable
    keeps its token scrubbed, even after another credential that presents the same
    token refreshes past it.
  - Otherwise, a target can print a token more than four refreshes later, or write
    it into a `failure_out` file. That token is then recorded in clear.
  - A log that the run returns at its end is also scrubbed of the tokens that
    refreshes retired, the last 64 of them.
  - Lines already written were scrubbed when they were written.

### Where the files go, and why the path matters

Presentation files live at `<sandbox_dir>/.heph/auth/<addr>/<name>`. This is beside
the workspace directory, **never inside it**, for a reason. The collection of
outputs starts at the workspace directory and packs every regular file that it
finds. A scratch mount is a symlink to an absolute path, which the artifact packer
refuses. A token file is an ordinary file. Inside the workspace directory it would
be packed without a message, stored in the local cache, and pushed to the shared
remote automatically.

Two more rules have the same reason:

- **The directory is named by the full sanitized *address***, not by the target
  name. Two credentials called `aws` in different packages therefore cannot
  collide.
- **It is deleted at run end, whatever the outcome.** `--keep-failed-sandboxes` can
  keep the sandbox of a failed target for inspection. What makes that sandbox
  useful is its log, not the token. A target whose outputs are credential material
  has its failed sandbox removed even under that flag.

At run end things stop in this order:

1. The refresh task stops. Its `stopped` event is the last of the run.
2. The helper socket closes.
3. The files are closed to rewrites and removed on the pool for blocking work. A
   rewrite that is already writing finishes first, and none starts after. No runtime
   thread waits on it.

### The callback asks the run, not the chain

A helper runs **inside the target's sandbox**. The environment there is cleared,
`PATH` is that of the sandbox, and there is no `HOME`. A callback that walked the
chain again would probe a different environment and could pick a *different source*.

For example, on a GitHub Actions runner the host chooses
`heph.gh.actions_id_token`. The callback finds no OIDC endpoint and goes on to
`exec(aws)`. The build then runs with whatever ambient identity the runner has. The
chain exists to prevent exactly that accident.

So the helper decides nothing. `heph __auth-helper` is a thin client: it loads no
engine, no plugin and no workspace, reads no `HOME`, and holds no material. It
forwards the operation and the stdin of the calling tool to the heph process that
runs the target. It passes the answer to stdout byte for byte. Every generated
config names it like this:

```
heph __auth-helper <presenter> --socket /tmp/heph-<uid>/cred-<pid>-<n>.sock --token <token> [<op>]
```

`<presenter>` is the presenter component (`gh.git`, `oci.docker`, `aws`, …) that
rendered the presentation and answers for it. `<op>` is whatever the calling tool
appended (`get`, `store`, `erase`, …). The client forwards every operation as it
came. It does not know which protocol it speaks, nor which operations write.

**The socket.** Each running target that presents at least one credential through a
helper gets one Unix socket from the main heph process, however many such
credentials it presents.

- It lives in `/tmp/heph-<uid>/`, a `0700` directory of this user. heph checks the
  directory on every use. It refuses a symlink, or a directory that someone else
  owns or can enter.
- It is in `/tmp` and not in `$TMPDIR`, because a socket path must fit `sun_path`:
  104 bytes on macOS, 108 on Linux. The smaller is the limit on both. A path that
  would not fit is refused with an error that names the limit, never truncated.
- heph closes and unlinks the socket when the target's run ends: it exits, is
  cancelled, or is abandoned on a timeout.
- heph replaces a stale file that a dead process left at the same name.

**Who may ask.** The host first checks that the uid of the connecting process is its
own. The kernel reports that uid, and heph checks it before it reads anything. Then
it checks the token.

- A token names one credential of one target, and is compared in constant time.
  Another target's token is unknown to this socket, which serves only its own.
- The token is not material: it is worthless after the run ends.
- A socket serves at most 32 connections at once, so a target cannot make heph hold
  unbounded descriptors. A connection that says nothing for 10 seconds is dropped.

**What it answers with.** The current material, from the first of these that has it:

1. the in-memory cell of the credential, when it holds usable material from the
   source that the host chose;
2. what was presented to the target;
3. a **refresh** from that source and **only that source**. The host runs it in its
   own environment, one at a time per credential.

A refresh starts from the resolution that produced the presented material, which the
material keeps: the same source, the same key, the same credentials that the source
needs. It walks nothing, probes nothing and resolves nothing. So it never picks
another source and never waits on a target.

- It reads and writes the store entry that the first acquire did, with the `ttl` of
  the declaration for material that reports no expiry.
- The credentials that the source needs come from the first of these: their own
  cells, the store, a fetch of them that is already running, or their own kept
  resolutions. This too needs no walk.
- It holds nothing while it waits, takes no permit, and uses no clock of its own.
- If a fetch of that source already runs in the process, it joins that fetch and
  does not start a second. A refresh that arrives while a walk runs that source
  answers with what the walk stored.

Only the command of an inline source, without a `runner`, refreshes this way. These
are refused with a typed `RefreshCannot` that names the credential:

- a target source;
- a credential that delegates to another;
- a command under a runner;
- material with nothing kept for it, or for a credential that its source needs.

Running those again needs a new walk, which only a new run makes.

A source's command can itself ask for a refresh through its own helper. That refresh
may fail to answer: it is refused as above, or is still pending when the command
ends. If the command then fails, the failure is a typed `NestedNotMaterial` that
names that credential.

Reading the cell never waits on a fetch that another caller started, so valid material is served
while a fetch runs. The presenter that the helper names renders the answer. It
matches the request (the git host, the Docker registry) against the declaration. A
socket refuses a helper that names any presenter other than the one that presents
the credential. The helper answers through the run's hold on the credential, and the
run's task refreshes through the same hold. A refresh that the helper asked for and
one that the task made are therefore one.

**Nothing on disk.** No file anywhere (sandbox, workspace, `<home>`) holds material
for a helper presentation. What the helper prints goes to the stdout of the calling
tool and nowhere else.

**When it fails.** A helper that cannot be answered exits 1, with the reason on
stderr and nothing on stdout. Every one of these protocols reads stdout as a
document, and an empty one as "no credential".

- Called after its target has finished, it says that the socket answers only while
  that target runs. This includes a write operation.
- Called with no `--socket`, it says so.
- `--pin`, which an older heph wrote into the configs it generated, is refused: run
  the target again.

**Writes are the presenter's.** A tool also tells its helper about a credential that
it stored or found rejected (git's `store` and `erase`, Docker's `store` and
`erase`). Those reach the presenter like any request, and the presenter answers
them. `gh.git` and `oci.docker` answer with nothing and change nothing, because the
material belongs to the chain, not to the tool. A write may refresh lapsed material
first, as a read does.

**Containers.** A helper presentation does not work inside a container. A tool there
cannot reach the socket on the host. The generated configs also name the heph binary
of the host, which a container does not have. Present a container's credentials as
`files` or `env`.

### Writing a helper presentation

`helper` names the presenter component that renders the presentation and answers the
callback. A dict names it under `presenter`, and the rest of the dict is the config
of that presenter. A string is the shorthand for a presenter that takes no config:

```python
present = {"helper": {"presenter": "gh.git", "hosts": ["github.com"]}}
present = {"helper": {"presenter": "aws", "profile": "ecr"}}
present = {"helper": "k8s.kubernetes", "files": {"kubeconfig": "..."}}
```

`auth` reads nothing but `presenter`. It does not interpret the config: the config
goes to the presenter as written, and is part of the resolution key of the source in
canonical (sorted) form.

The config still has a type, which comes from the presenters themselves.

- Each presenter declares the settings that a helper naming it takes, each with its
  type (`PresenterDecl::helper_fields`: a string, a bool, an int, a list of strings,
  or one of a set of strings).
- The engine gives `helper` its type in every signature and driver schema that holds
  one. The type is one shorthand and one dict per registered presenter. The dict
  holds exactly the settings of that presenter, and the `presenter` key picks the
  dict that judges the rest.
- So a key that the named presenter does not take, or a value of the wrong type,
  fails evaluation. The error names the argument and the key (``argument `present`
  expected …, got map (`helper.bogus`: unknown field)``), and the editor flags it
  while you type.
- A helper that names a component of no registered plugin is left open. Resolving
  the credential can then name the plugin to configure.
- The `present` argument of a vendor function has that same type
  (`declare::presentation_ty`, which names it for the host to define, also over the
  plugin protocol).
- A function that presents through the presenter of its own plugin
  (`heph.oci.docker`, `heph.gh.git`, `heph.aws.process`, `heph.k8s.exec_credential`,
  …) declares exactly the dict of that presenter as its return type
  (`declare::presentation_ty_with` over `helper_dict_ty`). Its unit tests therefore
  hold what it returns to what its presenter takes.

The presenter still checks its own config when the credential is parsed. A missing
setting, or a value that it cannot render, fails there, in the presenter's words, on
every machine. `heph tool plugin list` lists the presenters that a workspace has.
Errors name what to write instead for each of these:

- no `presenter` key, an empty one, or a value that is neither a string nor a
  dict;
- a `dialect` key, which older versions of heph took: name the component instead;
- a presenter no configured plugin provides (see "A presentation needs its
  plugin configured");
- `auth.template` or `auth.netrc`. `env`/`files` and a `netrc` render through
  these, and they are not helpers.

The `heph.auth.*` presets below write these dicts for you, and are the usual
way to spell one.

### The helper presenters

One hidden subcommand answers for whichever presenter the presentation names. Each
protocol is a third-party grammar that heph must produce byte for byte, so each
presenter has a pinned conformance test.

| Presenter | How it is presented, and its wire shape |
|---|---|
| `aws` | [docs/plugins/aws.md](plugins/aws.md#the-aws-presenter-and-the-aws-kind) |
| `gcp` | [docs/plugins/gcp.md](plugins/gcp.md#the-gcp-presenter) |
| `oci.docker` | [docs/plugins/oci.md](plugins/oci.md#hephocidocker-and-the-ocidocker-presenter) |
| `gh.git` | [docs/plugins/gh.md](plugins/gh.md#the-ghgit-presenter) |
| `k8s.kubernetes` | [docs/plugins/k8s.md](plugins/k8s.md#the-k8skubernetes-presenter) |
| `http_fetch.bearer` | [`heph.http_fetch.bearer`](#hephhttp_fetchbearer): `http_fetch` asks it directly, with no process between them |
| `aws.s3` | [`heph.aws.s3_auth`](plugins/aws.md#hephawss3_auth): `http_fetch` asks it in the same way |

Each presenter belongs to the plugin that owns its format. It needs that plugin
in `.hephconfig`, unless the plugin is builtin, as `http_fetch` is (see "Sources
and presenters are plugin components"). The same presenter renders the files of
a target and answers the helper, so the two cannot disagree.

A helper that names a *dialect* (`"dialect": "docker"`) is refused. Name the
component instead: `"docker"` is `"oci.docker"`, `"git"` is `"gh.git"`, and
`"kubernetes"` is `"k8s.kubernetes"`.

### A presenter's HTTP listener

Some tools take a credential only from an HTTP endpoint that a variable or a file
names, and not as material given to them directly. A presenter serves one by
declaring a `listener` (`PresenterDecl::listener`: the request headers that it wants,
and whether it wants the body). The protocol belongs to the presenter. The host knows
only that it is HTTP/1.1.

- **Who binds it.** The host, once for each credential that a run presents through
  such a presenter (as its `helper`). It binds `127.0.0.1` on a port that the kernel
  picks, and creates a random secret for the listener. A plugin cdylib has no reactor to serve one
  from. One presentation serves at most one listener: a second presenter that
  declares one on the same presentation is refused.
- **What the target sees.** The address, `127.0.0.1:<port>`, and the secret reach the
  presenter's `present` (`PresentRequest::listener`), which renders them into its
  declared `env` and `files`.
  - So they pass every check that any presented value does: declared names only, no
    content selector, no clash with the target's own `env`.
  - Like all presented values, they reach no hash. The port and the secret change on
    every run, and no key changes with them.
  - A presenter that declares a listener refuses to present when the host gives it
    none.
  - The secret is scrubbed from the run's log.
- **What the host checks of every request.** Its `Host` must be exactly the bound
  `127.0.0.1:<port>`. Otherwise the host refuses it (403) before it fetches any
  material. A web page can rebind its own name to 127.0.0.1 and is then same-origin
  with itself. A header that the presenter requires does not stop such a page, but
  the `Host` that the page sends does. Nothing is answered after the run has ended.
- **The presenter judges a request before any material is fetched.** The host first
  gives the presenter's `admit` the method, the path, the query, the declared
  headers, the listener's secret, and the body when declared (at most 64 KiB, else a
  413). It gives no material.
  - `admit` admits the request, or refuses it with an answer that the host writes
    back at once. A refused request starts no refresh of the credential, runs no
    source, and releases its connection as soon as it is answered.
  - An `admit` that fails is a 500, and nothing is fetched either.
  - A presenter that does not implement `admit` admits nothing: every request to its
    listener is that 500. Leaving the check out therefore fails closed.
  - A presenter whose protocol carries nothing to check admits every request in its
    own code. Any local process can then make the run refresh.
- **What an admitted request reaches.** The same request goes to the presenter's
  `serve`, with the credential's current material.
  - That material comes from the run's live hold, exactly as the helper socket reads
    it. Valid material is served as held. Lapsed material is refreshed from the
    source that the host chose, once for every request that waits on it. A failed
    refresh reaches `serve` as its reason (`material_error`).
  - A client that closes its connection while that refresh runs does not cancel it.
  - The host writes back the status, headers and body that `serve` answers, bounded
    like a render. A presenter error, an answer that is too long, or one that is no
    valid HTTP response is a 500 that names the credential and the presenter.
  - Each request is logged at debug (credential, presenter, method, path, status;
    never a body).
- **What `serve` must never answer.** Anything that selects content: a project, a
  region, an account to work in. Those are hashed inputs of the consumer, and a
  presentation reaches no hash. The host cannot check what an answer means, so the
  presenter must keep this rule. It answers what the protocol needs to give the
  material, and refuses everything else (404), as `gcp.adc` does.
- **How long it lives.** As long as the helper socket. The run owns it, and it closes
  when the run exits, is cancelled or is abandoned on a timeout.
  - It refuses at once when the run releases it. Its connections (a request that
    waits on a refresh, or an idle one) are cut when the runtime next polls them, and
    the port is released.
  - It serves at most 32 connections at once, allows 10 seconds to send the headers
    of a request, and gives one answer per connection.
- **Who may ask. Anyone on this machine, while the run lasts, unless the
  presenter requires the secret.** The helper socket checks the caller's uid and a
  token per credential. A TCP port carries no uid.
  - A presenter whose tool reads a file can render the secret into it, and refuse a
    request without it in `admit`, as `gcp.adc` does. Then only a process that can
    read that file can get the material, or make the run refresh it. That is the
    target, anything it runs, or another process of the same user.
  - Some tools send nothing that heph could have given them. Their presenter can only
    require what the real endpoint requires, such as a header. That stops a proxied
    request but not a local process. Any local process, of any user, could read the
    token from it, on a laptop or on a shared CI runner alike.
  - Whatever the presenter requires, a local process can deny the run its token by
    holding all 32 connections open. It can hold each for up to the 10 seconds that
    the headers may take, and, to a presenter that reads bodies, 10 more for the
    body. A request that the presenter refuses holds a connection no longer than
    that, because no refresh runs for it.
- **Runners.** A run's process has to reach each endpoint on this host that its
  credentials are presented through. That is a listener on the loopback of the host,
  and the helper socket when the rendering gives the target the helper. The
  rendering does so with a shim, or with the helper's token in an env value, a file
  or a section entry. A helper that is registered but never given to the target needs
  no route.
  - Before the command starts, heph asks the target's runner, for each such endpoint,
    whether a process inside it can reach it (`HostRoute::route_to_client`,
    [docs/EXEC_RUNNERS.md](EXEC_RUNNERS.md#the-builtin-runners)). A target with no
    runner runs here and reaches them.
  - When the runner says that it has no route, the run is **refused** before anything
    runs, and nothing is cached. The error names the target, the credential, the
    presenter, the endpoint, the runner and its reason. The presenter's remedy
    follows when it declares one (`ListenerDecl.unreachable_hint`; `gcp.adc`'s names
    `adc = False`).
  - The failure record carries the same facts typed (`client_unreachable`, also in
    `heph run --json` and `heph inspect failure --json`). Only the first endpoint
    without a route is named.
  - heph sets up no route itself (no proxy). A runner either reaches the endpoint
    directly or the run is refused.
  - A runner that does not answer, a runner whose target fails to resolve, and an
    answer that heph cannot read all count as no route.
  - The runner answers at run time, and the answer reaches no hash.

| Presenter | What it serves |
|---|---|
| `gcp.adc` | an `external_account_authorized_user` token endpoint, first in Application Default Credentials' search: [docs/plugins/gcp.md](plugins/gcp.md#laptop-application-default-credentials) |

### Template vocabulary

| Token | Resolves to |
|---|---|
| `${<field>}` | a material field, by name |
| `${netrc:<field>}` | a material field as one netrc token. Refused when it is empty, holds whitespace or starts with `"`. The error names the field and never the value |
| `${file:<name>}` | the absolute path of a presented file |
| `${helper:command}` | absolute path of the heph binary |
| `${helper:args}` | the argv tail naming the presenter and this credential (needs a `helper` on the presentation) |
| `$$` | a literal `$` |

heph substitutes once, so material that contains `${` is never interpreted again. An
unknown name is an error that names the credential and the field.

## Sources and presenters are plugin components

A source kind and a presenter are components of a plugin. They are registered
and named like its drivers (`<plugin>.<local>`). The engine walks the chain,
keeps the material, writes what a presenter rendered and answers the helper. It
reads no format and spawns nothing itself:

- a source runs its commands through the host's exec runner;
- a presenter returns bytes, and the host writes them.

`tests/root/vendor_word_gate.rs` keeps the generic crates free of vendors. The
generic crates are the engine, the SDK, the ABI, the config, the builtins and
the binary. Among other checks, the test fails the build when:

- an identifier or a string in a generic crate names a vendor;
- the `auth` plugin registers a function, parameter, presenter, kind or source
  named after a vendor.

A short allowlist holds the exceptions and gives the reason for each entry.

**Sources.** `auth` registers the generic kinds as `auth.env`, `auth.file`,
`auth.exec`, `auth.passthrough`, `auth.oidc` (`auth.generic` only), `auth.http`
and `auth.socket`. It names no vendor's endpoint or environment, and the same
test fails if it does. A vendor's source is a function of the vendor's plugin
that expands to these kinds (see "Vendor functions"). A BUILD file writes a
source with a function, such as `heph.auth.exec(...)`.

**Upgrading.** A golden test pins the bytes of the resolution key of every
source kind and preset. Older versions of heph made every resolution key in
another format. After the upgrade from such a version, each stored credential is
acquired once more. In two groups, the key also differs for a reason of its own:

- a presentation with a `helper` (`aws_process`, `github`, `docker`, `git`, a
  kubeconfig template), because a helper names its presenter component;
- the Actions identity token (`heph.auth.oidc("gh.actions")`, in older versions
  `"github_actions"`), because it is an `http` request of the `gh` plugin.

**A source receives the registered kinds typed.** A material kind is a
component that a plugin declares (see "Material kinds"). A source can declare
its yield by name (`kind = "aws"`). It then looks the name up among the kinds
registered in this workspace.

The host hands the kinds over as an argument, not inside the source's config:
`CredentialSource::yields(config, kinds)` at parse, and
`SourceContext::kinds()` while probing and acquiring. None of it reaches the
source's resolution key. A kind that no configured plugin declares is refused
by name.

**A call may wait.** Inside heph, every call to a source or a presenter is
asynchronous, with three exceptions: reading its name, reading its declaration,
and asking a source for its `SignIn` handle. For each asynchronous call:

- A cancelled run stops waiting and starts no other call. The call is dropped
  with the wait, which stops a command it started through the host. Other runs
  can wait on the same acquire of a source. That acquire is dropped only when
  the last of them has stopped waiting.
- A panic fails that call alone. The error names the component
  (``credential source `acme.sso` panicked``) and repeats nothing of the
  panic's text. A panic in a probe is a skip, as any error of a probe is.
- A source's sign-in (`SignIn::decl`) is asked once per component and config,
  however many runs and declarations need it. Only an answer is kept. After an
  error, or a cancel of the run that asked, the next run asks again.

Only three kinds of call have a deadline:

- **A probe, and the question `heph auth status` puts to a source that signs in
  itself:** 30 seconds.
- **An acquire:** the source's own `timeout` and 10 seconds more, or five
  minutes for a source that runs no command.
- **The presenters asked to rewrite a run's files before they expire** (see "A
  slow presenter"): 30 seconds for the whole rewrite.

heph waits for any other call until it answers or the run is cancelled.

**Presenters.** Each wire format belongs to the plugin that owns the format:

| Presenter | Plugin | Presents |
|---|---|---|
| `auth.template` | `auth` (builtin) | `env` and `files` templates |
| `auth.netrc` | `auth` (builtin) | `heph.auth.netrc`'s merged netrc |
| `http_fetch.bearer` | `http_fetch` (builtin) | the bearer header of one `http_fetch` request, `heph.http_fetch.bearer` |
| `gh.git` | `gh` | the git credential helper, `heph.gh.git`, and the helper half of `heph.gh.present` |
| `aws` | `aws` | the AWS credential process, `heph.aws.process` and `web_identity`, and the merge of every AWS credential of a consumer into one config |
| `aws.s3` | `aws` | the signature of one S3 download, `heph.aws.s3_auth` |
| `gcp` | `gcp` | the executable credential source of an `external_account` file |
| `k8s.kubernetes` | `k8s` | the client-go `ExecCredential` |
| `oci.docker` | `oci` | the Docker credential helper, `heph.oci.docker` |

A presenter is named like any component: `<plugin>.<local>`, or the bare
plugin name when the plugin registers it with no local name. `aws` and `gcp`
give their main presenter no local name, so a `helper` names it `"aws"` or
`"gcp"`. `gh`, `k8s` and `oci` name theirs after the format they write.

`auth` has only the two generic presenters. Each vendor preset is a BUILD
function of the plugin that owns its presenter, and needs that plugin
configured.

**Upgrading.** In older versions the vendor presets were functions of
`heph.auth`. The old names have no forward, so a BUILD file that calls one
fails as an unknown function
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

The signatures and the returned presentations are the same under both names, so
the new name does not move a credential's key. `heph.azure.workload` presents through
`auth`'s template presenter, because the `azure` plugin has no presenter of its
own. It is still the `azure` plugin's function, so it needs that plugin
configured.

**A presenter checks its own config.** heph calls `check` when it parses the
credential, before anything is acquired. `check` gets each presentation's part
of the declaration. It refuses a config the presenter cannot render, in the
presenter's own words: an unknown key, a `${read://…}` where a literal is
needed, or a template that names nothing the presenter holds.

`check` also returns the **claims** that the presentation makes on a consumer.
A claim is a key, such as an AWS profile name. The host enforces the claims
without knowing what they mean:

- Two credentials of one consumer may not claim the same key of the same
  presenter. The presenter supplies the sentence that says why.
- A presenter that declares `uniform_claims` needs every source of one
  credential to make the same claims. Otherwise a tool would select a different
  identity depending on which source won.
- A presenter that declares an `env_claim` names environment variables. Through
  these, a tool reads its identity without the presenter. A presentation that
  sets one in `env` counts as presenting through that presenter, and makes the
  claim the declaration names, if any. It may not sit beside a presentation
  through that presenter, in the same presentation or on another credential of
  the consumer.

For example, the AWS rules under [Two AWS accounts on one target](plugins/aws.md#two-aws-accounts-on-one-target)
are the `aws` plugin's claims. `oci.docker` claims each registry it lists, and
`gh.git` claims each host. Nothing in the host or in `auth` knows them.

### Sources that sign in themselves

A plugin may register a source kind that keeps state per user and drives its
own sign-in. An `exec` source can only name `login` argvs.
[`heph.aws.sso_account`](plugins/aws.md#hephawssso_account) is a source that
signs in itself. A vendor function declares such a source with a dotted kind:

```python
{"kind": "<plugin>.<name>", "config": {...}, "tools": ["//tools:cli"], "present": ...}
```

- **`kind`**: a dotted `kind` is always a component source. No builtin kind
  contains a dot, and none ever will. A component that is not registered is
  refused when the credential is parsed, as an unknown material kind is.
- **`config`**: it belongs to the plugin, and core does not read its meaning. It
  is keyed with the keys of every map sorted, at every depth. An explicit walk
  does the sorting, so no `serde_json` feature that a dependency turns on can
  change the key. A deferred reference anywhere in it is refused.
- **`tools`**: they are staged and resolved as an `exec` source's are.

**The seam** (`hplugin::credential::source`): the source returns a `SignIn`
from `CredentialSource::sign_in`. It has three calls:

- `decl(config)` runs at parse, from the config alone. It names the parts the
  state is keyed by (`SignInDecl.state`) and the host variables its commands may
  see (`pass_env`, below).
- `login(ctx, config, req)` runs only under `heph auth login`, with a
  `LoginContext`. That context has `run_interactive` and `choose`.
  `run_interactive` hands the terminal over to a command and returns how it
  exited. `choose` is a choice among options, which the host's policy answers.
- `status(ctx, config)` runs only under `heph auth status`. It says what the
  state holds now, and runs no command.

Every context, a build's included, offers `state_dir`, `state_read`,
`state_write`, `state_remove` and `choice` (the stored answer only).
`run_interactive` and `choose` answer a typed refusal to any caller but a login,
so a build can never reach a prompt.

The host can refuse a request, such as a choice it cannot ask or a path it does
not accept. The refusal ends the plugin's call with that typed error. A source
cannot catch it and fail later under its own name.

A source in a loaded plugin signs in through the ability
`credential_source.sign_in` (see "In a loaded plugin").

**State.** Each declaration that signs in has a directory under the user's heph
home, `~/.heph/auth-state/<digest>/` (0700). The digest covers a layout version
of the state, the component and the declared parts. Nothing a BUILD file writes
becomes a path component.

The state is per user, and every checkout and workspace shares it: one sign-in
serves them all, and one logout signs out of all of them. An unset `HOME` fails
the source, and the error names it.

The plugin reads and writes the state only through the host:

- A path is made of `/`-separated parts of `[A-Za-z0-9._-]`. A part is never
  `.` or `..`, and never a link below the directory.
- A file has at most 1 MiB. It is written atomically, at 0600.
- `meta.json`, `choices.json` and `generation` belong to the host.
- `tmp/` is the source's scratch directory. The host empties it before and after
  every login, however the login ends.

Each file the host owns carries a `"format"` (1 today). A heph release that
changes these files adds a migration from each older format to the next. So an
upgrade of heph never costs a new login:

- A reader upgrades an older file in memory.
- A login, which holds the state's lock, writes the upgrade back before it goes
  on, each file atomically.
- A format newer than heph knows is refused. It is never read as empty,
  overwritten or downgraded. `heph auth logout` starts over.
- A field that an older file can lack and that reads as empty is not a format
  change and needs no migration. The generations of the scopes in `generation`
  are such a field.
- A migration rewrites a file's JSON, so each step keeps every field it does not
  name.

Only a change to what the digest covers moves the layout version, and that
orphans every state.

What the vendor tool writes in the state is its own sign-in, in its own format.
For example, the AWS CLI's SSO token cache (`home/.aws/sso/cache/`, see
[aws](plugins/aws.md#what-heph-writes-and-where)) holds the session's refresh
token in plaintext. The CLI keeps it the same way outside heph. The token stays
until `heph auth logout`. heph does not encrypt it, because the tool has to read
it.

An `exec` source over a vendor CLI leaves the tool's sign-in where the tool
keeps it, and heph neither moves nor marks it. `heph.gcp.access_token` is one:
gcloud keeps its credential database in `~/.config/gcloud` or
`CLOUDSDK_CONFIG`.

heph's own store holds only acquired material, which is short-lived by rule (see
[What is on disk](#what-is-on-disk)). No source hands a vendor refresh token to
the engine as material.

**The generation.** The generation is a set of random values that the host keeps
beside the state. The session has one, and so has each choice scope (an AWS
account, for example) that a login has signed in. A source's sign-in declares
the scopes its material depends on (`SignInDecl.scopes`). In any other scope, the
host refuses a choice, and also a read of a stored choice.

A login replaces the generations of its declared scopes under the state's lock.
It does so before its first change, and again when it ends, whether it signed
in, failed or was cancelled. A login that may have changed whose session it is
also replaces the session's generation, which moves every credential on the
state. That is the case when:

- it authenticated again (`--force`, or the re-check found that the session
  fails);
- the state was signed out;
- it ran an interactive command, because a person signed in to something, maybe
  as someone else. The session's generation moves as the command starts, and
  again at the end;
- it did not finish.

So a login that only chooses a role for one account, or uses `--rechoose` on it,
leaves the other accounts of the session alone. They are still served from the
store.

A build reads the generations once per state per run, before the material store
and before the source runs. For a source that signs in, the store's key covers
the session's generation and those of its declared scopes. It also covers the
keys of the credentials the material was derived under. This gives two
guarantees:

- Material minted before a new login or a logout is never served from heph's
  store after that login or logout ends. The same holds for material that
  another run minted during the login, from the state as it was, and for derived
  credentials.
- A login that lands in the middle of a run cannot give two consumers of that
  run two keys.

The first guarantee covers heph's store. It does not cover a cache that the
vendor tool keeps in the state. There are two accepted exemptions:

- **A killed login.** A login process that is killed outright (SIGKILL, a crash)
  runs nothing on its way out. The generations it set before it called the
  source stay current until the next login. Material that another run minted
  under them during the login can be served until it expires. `heph auth
  login --force` (or `heph auth logout <addr>`, or `--all`) ends it.
- **A vendor tool's own cache across a login.** A build's acquire runs the
  source's command without the state's lock. Only a login holds the lock. A
  source can clear the tool's cache when it signs in, once, after the login
  command. The AWS CLI's role cache is such a cache (`home/.aws/cli/cache/`, see
  [aws](plugins/aws.md#what-heph-writes-and-where)).
  - A CLI run that started under the old sign-in can overlap the login. It can
    then write the role credentials of the old identity back into that cache
    after the clear.
  - The next acquire, under the new generation, gets them from the CLI until
    they expire. They last for the session duration of the permission set, one
    hour by default.
  - Taking the lock on every acquire would make every build on that state wait
    for an interactive login.
  - To end it at once, run `heph auth logout <addr>` and sign in again while no
    build is running.

No `generation` means signed out. The build then fails with `heph auth login
<addr>` before any store lookup, whatever else the directory holds. The next
login empties the directory first. No other source's key moves.

Nothing about the state, the generation or a choice reaches a target's cache
key, def hash, environment or argv. A target whose output depends on the
identity says `cache = False`, as for every credential.

**Commands.** A source's commands, its sign-in command included, get their
environment in this order:

1. The acquire allowlist.
2. The `transitive` env of the source's tools, which is that of the kept
   sandbox. It is set as for an `exec` source's tools, so a login and an acquire
   run the CLI in the same way.
3. The variables that `SignInDecl.pass_env` names, as set on the host. They are
   transport settings such as a proxy or a CA bundle, never identity, and are in
   no key. Material acquired with them is stored and served whatever they are
   the next time. So `pass_env` must never name a variable that selects an
   identity.
4. The source's own `env`.

A login also gets the display variables, set under the env of the tools:
`DISPLAY`, `WAYLAND_DISPLAY`, `BROWSER`, `XDG_RUNTIME_DIR`,
`DBUS_SESSION_BUS_ADDRESS`, `XDG_DATA_DIRS` and `XDG_CURRENT_DESKTOP`. It gets
`XDG_CONFIG_HOME` and `XDG_DATA_HOME` too, which default to those of the real
home. With them, a browser still opens when the source points `HOME` at its
state. The working directory of a login is the state directory.

Nothing else of the user's environment reaches the command. A stray variable
that selects an account in the vendor's CLI would sign in to the wrong one.

**Choices.** A source that needs a choice asks `choose({id, scope, subject,
options, hint})`. The host takes the first of these that answers:

1. The variable `HEPH_<PLUGIN>_<ID>_<SCOPE>`, in upper case. Only `heph auth
   login` reads it, never a build. Its value must equal an option byte for byte.
2. The stored answer. `--rechoose` skips it. It is dropped, with a notice, once
   it is no longer offered.
3. The only option, when there is one. It is printed, not asked.
4. A prompt, when stdin and stderr are terminals.
5. Otherwise a typed refusal that names the options and the variable.

`id` and `scope` contain no `_`, and `scope` is lowercase, so no two choices
share a variable. The plugin name `resource` is refused, so no choice's variable
is also an `HEPH_RESOURCE_<pool>`.

Every answer is stored with where it came from, so a CI job or an agent sets the
variable once. Options are printed with control characters escaped, so a list
that a server sent cannot drive the terminal. A source's explicit config
(`role = …`) wins over all of this, and no choice is asked.

**`heph auth login`** takes the state's lock. If another sign-in to the same
state holds it, the command waits and says so. It then re-checks the source
unless a flag asks otherwise. It calls `login` with `reauth` (`--force`) and
`rechoose` (`--force` or `--rechoose <addr>`).

`reauth` is also set if the re-check ran the source's own command, and the
command failed or handed back material that had already lapsed. In that case the
session that the source would trust, because it looks fresh, is what failed. A
token revoked at the portal is an example. A probe's skip, such as a choice not
made yet, does not set `reauth`.

Several credentials that share one state sign in once per invocation. Under
`--force`, only the first login of each state authenticates again, and each
credential still makes its own choices. `--rechoose` on a source whose sign-in
only runs commands changes nothing, and says so. The command prints the report:

```
//auth:aws: signed in to account 123456789012 at https://acme.awsapps.com/start, role Developer (stored; change with heph auth login --rechoose //auth:aws); token expires 2026-12-17T10:55:38+00:00, renewed on use; session end unknown; state ~/.heph/auth-state/3f2a…
```

`token expires` is the expiry of the access token. A token past it still works
if the source's tool can renew it (`renewed on use`). `session ends` is printed
only when the source can learn when the session itself ends. Otherwise the report
reads `session end unknown`.

`heph auth status` asks each source what its state says about *that* credential,
and runs nothing. It asks per credential because a state is shared: every
declaration that names the same parts (accounts under one SSO session) shares
one sign-in.

Under each row it prints the credential's own part: its subject and each choice.
A choice shows its declared answer, else its stored answer, else `no <id>
chosen`. The session belongs to the state. It is printed once under the table,
with the credentials that use it:

```
//auth:dev     needs sign-in  aws.sso_account(...)  no role chosen for account 333333333333; run: heph auth login //auth:dev
  account 333333333333 at https://acme.awsapps.com/start, no role chosen; sign-in session 1
//auth:stage1  ok             aws.sso_account(...)  not checked
  signed in to account 111111111111 at https://acme.awsapps.com/start, role Admin (chosen; change with heph auth login --rechoose //auth:stage1); sign-in session 1

sign-in sessions:
  1. SSO session `heph` at https://acme.awsapps.com/start (us-west-2): token expires 2026-12-17T10:55:38+00:00, renewed on use; session end unknown; state ~/.heph/auth-state/16da…
     used by //auth:dev, //auth:stage1 (in this listing)
```

`used by` names the credentials *in this listing* that use the session. Every
listing says so, also one that is not narrowed. A state is per user, so a
credential outside the selection (`heph auth status //auth/dev/...`), or in
another checkout, may use it too. `heph auth logout` of any of them signs every
one of them out.

A row that needs a sign-in names the probe's reason (`not signed in; run: heph auth
login //auth:aws`).

The terminal and the exit code follow these rules:

- The source's interactive command (a device-code prompt) writes to stderr,
  never stdout, so the stdout of `--json` stays the document.
- During that command the TUI pauses for input, and the command owns the keys
  and Ctrl-C. A Ctrl-C that ends the command cancels the login, with exit 130.
- During a choice the TUI pauses for output, and heph reads the answer. Ctrl-C
  cancels the login, with exit 130.
- A choice with no terminal to ask is reported. The remaining credentials are
  still signed in, unless `--fail-fast` is set. The command then exits 1.
- A build never prompts. If it finds the source signed out, or its session
  ended, it fails with the usual `heph auth login` hint.

**`heph auth logout <addr>...`** forgets, for each named credential:

- its material, in both tiers, under any source or parent identity;
- what was derived under it (see below);
- the state of each of its sources that signs in itself.

**`heph auth logout --all`** clears the whole material store, then every state
directory. A bare `heph auth logout` is a usage error (exit 2): forgetting
everything must be asked for by name. On a target that is not a credential,
logout is refused. The error names the credentials the target reaches, and
suggests a logout of only those that the others are derived under.

Each state is removed in the same way. Logout takes the state's lock, renames
the directory away atomically, and deletes it. A login in progress finishes
first, and so does the last state write of a cancelled login. A login or logout
keeps the lock until every write it started has ended, even once it is
cancelled.

Login and logout both refuse a `~/.heph/auth-state` that is a symlink, with an
error that names the link and its target. heph keeps the state only in a real
directory, so that logout removes everything login wrote.

The states are per user, so either form signs you out in every checkout. The
command says so, once, when it removed any. `--json` always carries `state`, the
root, even when nothing was there.

A state is a session, not a credential: accounts behind one SSO session share
it. A logout of one of them signs out every credential that signs in through
that state. The command says so once, after the lines that name the states. Two
credentials named together that share a state remove it once, and the second says
whose state it was. The stored entries of credentials that share the state but
are not named stay on disk. They are keyed under the generation that is gone, so
none is served again.

Logging out a credential, or `heph auth login --force`, also forgets material
*derived* under it, in both tiers. A credential is derived under this one when:

- its source names this one in its `credentials`;
- it delegates to this one (`sources = ["//auth:this"]`);
- a target whose dependency closure uses this one produces it. The producer
  names this one in `credentials = [...]`, or any target that it reaches through
  its deps, transitively, does;
- it is derived under one of those, transitively.

A derived credential's key folds in the keys of its parents. Those are computed
from configuration, not from the material of the parents. Without this rule, a
kubeconfig minted with the old token would be served until it expired.

Each store entry records `derived_from`: the addresses of every credential its
material was derived under. The list is transitive, so one pass over the store
finds them. Each cell of the process tier holds the same list. The output line
says what was forgotten: `//tools:gcp:
forgot 1 cached entry, and 2 derived from it (//tools:kubeconfig-a,
//tools:kubeconfig-b)`. `--json` lists them as `credentials[].derived[]`,
`{addr, forgotten}`.

heph acquires a producer's credentials, its own and those of its deps, before it
computes the producer's key (see "Caching acquired material"). So the list names
each of them, a dep's included. When the producer's run ends, heph checks them
again, because another request can forget one and acquire it again while the
producer waits:

- **The producer's own credentials** are read again from its run: what the run
  held, not what the process cache holds by then. One that was acquired again
  under another source, or another sign-in, is named with what it was derived
  under. What the producer minted from it is not written to disk, since its key
  names the identity acquired before the run.
- **A dep's credentials** are out of the producer's sight, because the dep's run
  holds them. heph checks the process cache instead. A credential that the key
  was computed from may no longer hold the key it had: it was forgotten, or
  acquired again under another source while the deps ran. If any did, the
  material is not written to disk either.

In both cases the material is still handed to this run.

An entry in store format 1, from an older heph, does not record `derived_from`.
It is never served, because what it was derived under is unknown. The first
acquisition after the upgrade replaces it.

A logout or a new login does not reach a running heph (a long build, a watch, the
editor). It keeps the material it already holds until that expires. On a reused
self-hosted runner, the state and a stored choice outlive the job. Run
`heph auth logout --all` at the end of the job to reset them.

After you upgrade heph, don't keep running an older heph on the same home
(`<home>/auth`) or the same `~/.heph/auth-state`. The store format differs, so
each version fetches again what the other stored. An older heph's logout also
does not drop derived entries. Suppose this version stored a kubeconfig under
a credential, and the older version logs that credential out. The kubeconfig
stays in the store, and this version serves it.

A logout does not stop a build that is already running in another terminal. That
build can write material derived under the old token after the logout ends. This
happens when a producer, or a source that names `credentials`, was minting from
the token during the logout: it stores what it mints. What follows depends on
the parent:

- **The parent signs in itself.** The material is keyed under the generation
  that the logout ended, and nothing serves it again.
- **The parent is a plain or argv source.** Its key is the parent's
  configuration, which the logout does not change. So the material is served
  until it expires. Run the logout once that build ends, or run it again.

The store cannot tell the old token from one acquired again under the same
configuration. If derived material were keyed on its parent's material instead,
every refresh of the parent would mint it again.

### What to list in `plugins:`

Everything under `heph.auth.*` is the builtin `auth` plugin's and needs no
entry. Everything else needs one, and the entry is the manifest of the plugin's
cdylib (`path:` or `url:`):

| You write | Needs the entry for |
|---|---|
| `heph.auth.exec`, `file`, `env`, `passthrough`, `oidc("auth.generic")`, `http`, `socket`, `literal`; `heph.auth.netrc`, an `env`/`files` presentation | nothing (builtin `auth`) |
| `heph.http_fetch.bearer` | nothing (builtin `http_fetch`) |
| `heph.<plugin>.<fn>(...)` | `<plugin>` |
| a `helper` naming `"<plugin>"` or `"<plugin>.<local>"` | `<plugin>` |
| `when = "ci:<plugin>.<name>"` | `<plugin>` |
| `heph.auth.oidc("<plugin>.<name>")` | `<plugin>` |

The table under "Plugins" says which plugin provides what, and each plugin's
page starts with its entry.

If the plugin of a function is missing, the BUILD file fails at evaluation (the
message is under "Vendor functions"). If the plugin of a presenter is missing,
the consumer fails before anything is acquired (below). `heph inspect functions`
lists the functions of every plugin the workspace configures.

**A presentation needs its plugin configured.** The host does not link the
vendor presenters: each ships in its plugin's cdylib (the manifests are listed
under "Plugins"). A workspace that presents through one adds that plugin's entry
to `plugins:` in `.hephconfig`. Without it, a consumer of the credential is
refused before anything is probed or acquired, and the error names the plugin:

```
credential //auth:ghcr presents through `oci.docker`, the `oci` plugin's presenter, and this
workspace does not configure the `oci` plugin: add its entry (`path:` or `url:` of its
manifest) to `plugins:` in `.hephconfig`
```

`heph run`, `heph auth explain` and `heph auth login` refuse it with that
message (`PresenterPluginMissing`, typed). `heph auth status` reports the
credential `unavailable` and names the plugin in `needs_plugin`. A configured
plugin that has no such presenter is a different error: the presenter is
unknown.

**A presenter is held to its declaration.** Each presenter declares once what
it can produce: every environment variable, file, shim and config section. It
also declares the material fields it reads. The host checks every render against
the declaration. It checks the declaration itself at registration, and refuses,
naming the presenter:

- a reserved name such as `PATH`, `HOME`, `LD_*` or `DYLD_*`;
- a file name with `/` or `..`;
- a file name that is one of the host's own, `bin` and `pin.json`.

The presenter of any plugin, a third party's included, is checked exactly as
`auth`'s are. What a presenter does with the material inside those names is
trusted, not enforced. It could write material to disk itself, or log it (see
"Redaction" for what the host scrubs).

**Reservations are declared, not listed in the host.** Beyond the names it
produces, a presenter declares what it owns and what nobody may carry:

- `env_prefixes`: prefixes of environment names that it owns exclusively
  (`gh.git` owns `GIT_CONFIG_`). No other presenter may produce a name under
  one. An indexed family (`GIT_CONFIG_KEY_n`) must be under one.
- `owned_names`: names in a presentation directory that it owns (`oci.docker`'s
  `docker`, `auth.netrc`'s `netrc`). No other presenter may name one, in any
  case.
- `content_selectors`: environment names that select content rather than carry
  material (a region, a project). No presenter may declare to produce one, not
  even the one that lists it here (see "The rule that is easiest to get wrong").
  The host checks what a presenter declares. For an `env` template that an
  author writes, the rule stays a convention.

A prefix or a name that two presenters claim is refused at registration. The one
exception is a loaded plugin's presenter that claims what a presenter of heph's
own claims: the plugin keeps the claim, and heph's own presenter is refused where
it renders the name. No loaded plugin may claim `netrc`. The host refuses the
union of what every registered presenter declares. None of these lists is in the host or the SDK, so a plugin that is not configured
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

heph depends on three parts of this order:

- **Acquisition is after the cache decision.** So a hit costs nothing by
  structure, not by care.
- **Acquisition is strictly after runner preparation.** The devenv `wrap` runner
  captures its entire resolved environment into a `runner.json`. That file is a
  cached artifact that can go to a remote cache, so the capture of a runner must
  never see material.
- **Acquisition is before the run takes anything of its own:** its execute lock,
  its cpu and its slot of the `sandbox` pool (see `docs/RESOURCES.md`). Only
  *presenting* happens inside the sandbox.

The third part prevents a deadlock, because acquiring can build. A producer
source is an ordinary run, with deps, the producer's build lock, cpu and a
sandbox slot. A consumer that held its own while it waited on that build would
deadlock in two cases:

- at `-j 1` or at `--resource sandbox=1`;
- against a plain run of the producer. That run holds the producer's build lock
  while it waits for the slot the consumer holds.

This order has two costs. The approval prompt of a producer comes before the
consumer's wait in the queue, not after it. And material can lapse during that
wait.

Lapsed material (expired, or inside its skew margin) is never presented. The run
refreshes it in place, and keeps its scratch slots, lock, cpu and sandbox slot.
A refresh runs the source's command again, from the resolution that produced the
material. It walks nothing and builds nothing, so it waits on nothing the run
holds.

Some sources cannot run again in place: a producer, a delegation, and a command
under a runner. Only for these does the run hand everything back and acquire
again. A refresh whose command fails fails the run, so a failing command never
runs twice.

Each refresh and each acquisition is a round. If the material lives shorter than
the wait, the run fails after three rounds instead of looping, and names the
credential. That failure states how long the material had left when it was
acquired, and how long the run waited.

Refreshing or acquiring again only helps when the source mints fresh material.
Two cases fail at once instead, naming the source (its index and `hint`):

- the source handed back material that was already expired, or inside its skew
  margin, before the run waited at all;
- after a lapse, the source handed back material with the same expiry as the
  material that lapsed. It is serving a cache, and running it again will not
  change that.

Both mean that the source's own session needs renewing, or that the command
must be told to renew material near its expiry. When the source has a sign-in
(`login` commands, or a source that signs in itself), the failure offers
`heph auth login <credential>` as its first `help:` line. The address is that of
the lapsed credential, and the next line only says why that renews it. The
command is carried typed (`CredentialLapsed.sign_in`), never read from the
message.

A lapse whose wait outlived the material offers no command, because no sign-in
shortens a wait. An invoked entrypoint (`entrypoint = True`) runs the same
check, with no wait between acquiring and presenting.

`heph auth login` judges a chosen source with the same check. If its acquisition
hands back material that has already lapsed, the source counts as not working
here, and its sign-in runs (see "The CLI"). Nothing lapsed outlives the sign-in:
the disk tier deletes an entry that is no longer usable when it is read, and the
process cache hands out only usable material.

## Caching acquired material

- **Per process.** Concurrent requests for one address share one acquisition,
  and the cache knows about expiry. So two hundred consumers cause one
  acquisition. This is not the engine's memoizer, which computes a cell once and
  keeps it forever. Material expires: in a three-hour build with a one-hour
  token, a target that starts at hour two would get material that lapsed an hour
  earlier.
- **Across processes**, under `<home>/auth/` at mode `0700`, with entries at
  `0600`. An entry is keyed by a resolution key over:
  - the address;
  - the chosen source's whole declaration, `when` included. For a producer, also
    its definition hash and what its hashed inputs hold;
  - the resolution keys of the credentials that led there.

  This is the mechanism of `~/.aws/cli/cache`, with one difference: `<home>` is
  the *workspace's* home (`.heph` unless `homeDir` says otherwise), not a
  directory of the user. So credentials are per checkout, and `rm -rf .heph` is
  a logout. `persist = False` on a credential keeps it, and what is derived from
  it, out of this tier (see [What is on disk](#what-is-on-disk)).
- **No daemon**, for the same reason as the local build cache.

An `exec` source's `env` is keyed with `${workspace}` rendered, so two checkouts
that share one heph home never share material. The *contents* of the files its
command reads are not keyed. If a committed `tools/aws/config` changes, the
cached material stays, as it does for an edited `~/.aws/config`. That is an
accepted exemption. To recover, run `heph auth login --force <addr>`, which
forgets the cached material, or wait for it to expire.

The values that an `exec` source's `pass_env` passes are keyed too, as a digest
keyed with the home's secret. An entry acquired under `CLOUD_PROFILE=dev` is
never served under `CLOUD_PROFILE=prod`, and setting it back to `dev` reuses the
`dev` entry. That material is stored, unlike material derived from the
environment (below). The variables select which login the command uses, and the
key holds which values selected it.

A producer source's material is keyed by the declaration that names the
producer `P`, and by `P`'s *definition* hash. An `exec` source's is keyed by its
command in the same way. If you edit `P`'s definition (its command, its role
argument), the next `heph` fetches again. What `P` reads, and where it reads it,
is keyed beside the definition (`producer-inputs`, below). Older versions of heph did not put the
definition in the key. After an upgrade from one of them, every stored producer
entry is fetched once more.

The key separates *declarations*, not identities. A parent's key is a function
of what it declares, so two different tokens behind one declaration would share
a key. Two rules make that sound: material with no expiry is never persisted,
and neither is material derived from the host environment.

**Material derived from the environment is never written to disk**, whatever
its expiry, a `ttl` included. Material counts as such when it, or the request
that fetched it, is derived from the values of variables the declaration names:

- the names of an `env` source;
- an `oidc` token, which is minted from the environment of the CI job;
- a `$NAME` in an `http` or `socket` request;
- the private key that a `gh.app_token` source signs with.

On a reused machine, such as a self-hosted runner, the environment of the next
job is another identity. A persisted entry would hand job 2 the token of job 1.
Two things do not count: the `HOME` that every `exec` command gets, and the
expansion of `~` in a path. So an `exec` or `file` source is persisted.

Material derived from the environment is still kept for the process. The key it
is handed out under folds in a digest of the values read. So a credential
acquired *through* it gets another key when the values change. For a request,
the digest is that of the expanded request. For a private key, which is hashed
nowhere, it is that of its public half. An `http` or `socket` source that reads
no variable is keyed on its declaration, which then is the request, and is
persisted like any other.

A **delegation** (a source that names another credential) is keyed on its
declaration and its delegate's key (`delegate:<key>`). heph acquires the
delegate first to learn that key. Material that a delegation took from
env-derived material is env-derived itself. It is never written to disk, and its
key changes when the delegate's values change. So a delegation to an `oidc`
token hands the next job on a shared runner home its own token. Older versions
of heph keyed delegations differently, so every stored delegation entry is
fetched once more after the upgrade.

A **producer** can have a dependency closure that uses credentials: its own
`credentials`, and those of every target it reaches through its inputs,
transitively. The producer's key then folds in the key of each one, after the
keys of the chain, as `producer-credential:<addr>:<key>:<digest>`, ordered by
address.

heph acquires those credentials first to learn their keys, once each however
many targets use them. It takes them from the cell that the producer's run and
the runs of its deps read. So the key names the identity those runs hold, its
digest included. The last part, `<digest>`, covers who holds the credential and
how:

- Every target of the closure that names the credential, with its position in
  that target's `credentials`. The run sees the order, because credential
  helpers go on `PATH` in it. No definition hash holds a `credentials` list, so
  only this part catches two changes. One is a producer and its uncached dep
  that trade `:admin` and `:reader`. The other is a producer that is given a
  credential its dep already uses. Both mint again.
- The presentation it is handed over in, as declared: the `present` of the
  chosen source, or that of the credential. There is no `present` per use. A
  source's own is in the credential's key already. The credential's is not,
  since it changes no material, but it does change what the producer's run
  reads.

A producer whose closure used env-derived material is env-derived itself. It is
never written to disk, and its key changes when those values change. So a
kubeconfig minted from job 1's `oidc` token is not handed to job 2. A producer
whose closure uses no credential has no such part: this rule adds nothing to its
key.

A producer's key moves whenever its definition hash does. A heph release that
changes how a driver computes that hash moves it for every target of the driver.
Each stored credential that such a target produced is then fetched once more, by
running the target again. So an upgrade that changes the definition hash of
`exec` and `bash` targets runs every producer of those two drivers once,
whatever it reads.

Last, a producer's key folds in what its hashed inputs hold
(`producer-inputs:<digest>`). It does not key on the output of an uncached target
that has hashed inputs, because that output need not be a function of them. A
producer with no hashed input has no such part, and this rule adds nothing to its
key. The inputs are of two sorts:

- An input that is cacheable, or has no hashed input of its own, is keyed on its
  hashouts, as `hashin` does. A source file and a glob have no such input. An
  edit then mints again, instead of serving the other cluster's credential until
  it expires. That holds for a file the producer reads (`cluster.txt` from `prod` to `staging`) and for
  a cacheable dep. It also holds for a `${read://}` value, whose def hash covers
  only the text of the reference.
- An uncached input with hashed inputs of its own is not keyed on its output. It
  is keyed on its driver and def hash, and its own inputs are walked in the same
  way. An edit to it, or to a file it declares, mints again. What its run
  happens to print does not, so a dep that writes a nonce or a timestamp does
  not mint again in every process.

Each input is keyed once for every place it is read, in the producer and in each
uncached input under it. An input is keyed with three things: the target that
reads it, the record that target's `hashin` holds of it, and its address. The
record says where it is read, its mode and its selection
([CACHE_KEYS.md](CACHE_KEYS.md)).

So two deps that trade names (`{"role": [":x"], "fallback": [":y"]}` with `:x`
and `:y` swapped) mint again, although an `exec` or `bash` definition hash holds
the names alone. Unlike in a `hashin`, the address is always in the key, so a
renamed dep mints again without need. That is the safe direction for a key that
decides who a build acts as.

These are in no key, in the producer and in each uncached input under it:

- what a run reads that it does not declare (the network, a host file);
- runtime-only deps (`runtime_deps`): neither which they are nor what they
  hold, though the credentials they use are keyed as above;
- `runtime_env` (names and values) and `runtime_pass_env` (names, and the
  host values they pass), which no definition hash holds;
- the value of a `${runtime_read://…}`. The definition hash holds only its
  text, and not even that inside `runtime_env`;
- the value of a `${read://…}` in the `present` of a credential the closure
  uses, whose text is keyed.

So never pick a role or an account through one of these.

An uncached target with no input can have an output that is not a function of its
definition (`date > out`). It gives the producer's credential another key in
every process. No typed signal says that a run is pure, so heph keys too much
here, which is the safe direction.

When a producer's credential is stale for a reason that none of this sees,
`heph auth logout <cred>` forgets it, and the next acquire runs the producer
again. `heph auth login
--force` does nothing for it: its source is a target, which does not sign in.

The key of a parent that signs in itself carries its sign-in generation. So a
new login, or a logout of the session it signs in through, changes the key of
every credential derived under it: a delegation, a producer's credential, and
one whose source's `credentials` names it.

Keying the inputs has a cost, because heph must resolve them. They resolve after
the credentials of the closure, so a loop through a credential fails as a loop
before any input is built. They resolve as for the producer's `hashin`, through
the memoized results of the request:

- for each cacheable input: its def, `hashin` and cache lookup (hashouts only,
  no bytes fetched), and on a cold cache its build;
- for each uncached input with no input of its own: one run (a source file is
  hashed in process).

A store hit does not skip them, and an input that fails to build fails the
acquire. The producer's own `hashin` runs its uncached deps that have inputs.
heph computes it only on a miss, before the producer's run starts, and finds the
inputs above already resolved. So a store hit runs none of the producer's
uncached deps with inputs.

After an upgrade from an older heph, every stored producer entry with a hashed
input is fetched once more, since its key moved. An upgrade from a version that
keyed the inputs, but not where each one is read, has the same effect. What was
derived under such an entry is acquired again with it. Neither asks anyone to
sign in again. A producer does not sign in, and the state of a sign-in
(`~/.heph/auth-state`) is found by the declaration of its source, not by this
key.

The digest of the values read is **keyed** (BLAKE3's keyed mode) with a secret
of the home, `<home>/auth.key`. The file holds 32 random bytes at mode `0600`,
and the first acquire that needs it creates it. The resolution key that folds in
the digest reaches the disk entries of credentials acquired through the
material, and the output of `heph auth explain`. A plain hash of the values there
would let anyone who reads it confirm a guess at a short token or a known account id. A keyed digest says
nothing without the file.

The file sits beside `<home>/auth/`, not in it, so `heph auth logout` does not
change the keys of the home. Losing or corrupting it is harmless:

- heph writes a new one.
- The keys of credentials acquired through env-derived material move once.
- Their old entries are not read again. The material itself was never stored.

A home where the file cannot be written gets a key for that process alone. Every
process then acquires those credentials again, instead of failing.

An older heph wrote entries for an `env` or `oidc` source whose credential
declared a `ttl`. Those entries can still be on disk, but this version never
serves them, because it makes resolution keys in another format.
`heph auth logout <addr>` (or `--all`) removes them.

**Material with no expiry is never written to disk.** A one-hour session token
cached for an hour is a convenience. A long-lived API token written to
`<home>/auth/` is a durable secret at rest that nothing will ever clean up.
Declare a `ttl` to make such material cacheable. Set it *under* the true
lifetime, never at it.

That covers *files* too. A producer target writes them before anything knows
whether they have an expiry. They are staged under
`<home>/auth/files/live/<pid>/`, and the next `heph` removes the directories of
dead pids. They move to their durable home only once the material may outlive the
process. A producer credential with no expiry works for the whole run. It does
not leave behind a `0600` secret that only `heph auth logout` would collect.

**Every entry is written under a key some later run reads.** A key is derived
from the declarations alone, along the chain the credential was reached by. A
credential that a source names is presented to that source's command under the
chain it was first fetched with. So it is fetched once and stored once, and with
the same declarations the next run asks for every key this one wrote. An older
heph fetched it a second time, under a chain that already held its own key. That
second entry is never read again.

An entry can become one that nothing asks for: its declaration changed, so its
key did, or an older heph stored it as such a second fetch. The store cannot
tell which keys a workspace can still produce. A key is a digest, and an entry
does not record the keys of its parents. Without a sweep, such an entry
would stay until `heph auth logout`. So the store sweeps what no process could
be *served*.

The sweep starts the first time an engine reaches the disk tier, and does not
hold up the build. It removes:

- every entry that `get` would refuse at that moment (lapsed, inside its skew
  margin, or with no expiry), with its files;
- every `files/<key>` whose entry is gone;
- a `.heph-tmp-*` file in the root that is older than a minute, the temporary
  file of a tag write that a crash left;
- the staged files of dead processes.

It keeps:

- a usable entry;
- an entry that does not parse, because a write may be in flight;
- an entry in another store format;
- any name that is not a resolution key.

The sweep removes a key only under the key's acquisition lock. It takes the lock
without waiting, and skips a key whose lock is held. It reads the entry again
under that lock before it removes it. So it never takes the fresh write of an
acquisition for the stale entry it replaced. An orphan therefore lasts until the
first `heph` process that acquires a credential after it lapses, not until
logout.

### What is on disk

Two roots hold credential state, both in plaintext, protected by their modes:

| Where | What | Modes |
|---|---|---|
| `<home>/auth/` (the workspace's home) | heph's material store. One `<key>.json` entry per resolution key: the address, the source that won, the material's fields and expiry, and the credentials it was derived under. A producer's files are under `files/<key>/`, staged under `files/live/<pid>/` until promoted | directories `0700`, entries and files `0600` |
| `~/.heph/auth-state/<digest>/` (per user) | the state of a source that signs in itself: the host's bookkeeping and the vendor tool's own sign-in (see "State" under [Sources that sign in themselves](#sources-that-sign-in-themselves)) | directories `0700`, files `0600` |

heph tightens a store root with looser modes (an older heph, a `mkdir -p` in a
setup script) to `0700` when it writes to it. Nothing else that heph writes
holds material. The files of a presentation are in the run's sandbox and are
deleted with it. No artifact, event or def carries material.

**Kept out of backups.** Material and sign-in files must not reach a backup disk
that outlives their expiry, so heph marks both roots:

- **`CACHEDIR.TAG`, on Linux and macOS (both roots).** Each root holds a
  [Cache Directory Tag](https://bford.info/cachedir/): a file named
  `CACHEDIR.TAG` that starts with `Signature: 8a477f597d28d172789f06886806bc55`.
  borg (`--exclude-caches`), restic (`--exclude-caches`), GNU tar
  (`--exclude-caches`) and the other tools that honour it skip the contents of
  the root.
  - heph writes the tag when it finds none, `0600` and atomically. It does so
    for the store root when it creates or opens it, and for
    `~/.heph/auth-state` when it writes a state. A read writes nothing. So a
    root that an older heph made is tagged the next time it is used or signed in
    to.
  - A tag that is already there and starts with the signature is left as it is.
  - heph writes the tag through the root's descriptor, opened without following
    a link. It writes a temporary file (`.heph-tmp-<random>`) and renames it into
    place. A link in the tag's place is replaced, never written through.
  - A root that is itself a link is used but not marked: it gets neither the tag
    nor the Time Machine attribute below.
  - A failure to write the tag is logged at debug, never a failure.
  - The store's own walks and the logout of a sign-in pass over the tag. A
    logout that removes the whole store root gets it back with the next write.
- **Time Machine, on macOS (both roots).** Time Machine ignores the tag. So each
  root also carries the extended attribute that `tmutil addexclusion` sets
  (`com.apple.metadata:com_apple_backup_excludeItem`). Time Machine then leaves
  out the root and everything under it.
  - heph sets the attribute when it creates or opens a root that lacks it. So a
    root that an older heph made is marked the next time it is used.
  - A filesystem without extended attributes, or a refusal, is a warning, never
    a failure. `tmutil isexcluded <dir>` says whether the attribute is set.

A backup tool that honours neither still copies the roots. Exclude
`<home>/auth` and `~/.heph/auth-state` in its own configuration.

**`persist = False` keeps a credential off disk.** On a credential,
`persist = False` (default `True`) keeps its material in the memory of the
acquiring process only. The material is never written to `<home>/auth/` and
never read from it, so each `heph` process acquires it again. That can mean
running the command of its source, or a producer, once per process. What is
derived from it stays off disk too:

- a credential that delegates to it;
- a producer credential whose dependency closure uses it;
- a credential whose source's `credentials` names it.

```python
target(
    name    = "prod",
    driver  = "auth.credential",
    sources = [heph.auth.exec(["vault", "kv", "get", "-field=token", "secret/prod"],
                              kind = "bearer", ttl = "10m")],
    persist = False,   # each heph asks vault again; nothing under <home>/auth
)
```

- An entry written before `persist = False` was declared is not served. It stays
  on disk until it lapses and the store's sweep removes it, or until
  `heph auth logout <addr>` (or `--all`) does.
- The files of a producer whose material stays in memory are never promoted.
  They stay staged under `<home>/auth/files/live/<pid>/` for the run, and the
  next `heph` removes them once the process is gone.
- The flag reaches no hash, not even the credential's def hash. It says where
  material is kept, never which identity or what it is. Setting or clearing it
  rebuilds nothing.
- `heph auth status` and `heph auth explain` report nothing held on disk for
  such a credential.
- It does not reach the state of a source that signs in itself. The vendor
  tool's sign-in under `~/.heph/auth-state` is kept until `heph auth logout`
  either way.

## Live state: `cache.max_age_local`

Some targets read state that changes slowly without heph knowing: a cluster's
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

- **A local entry older than the max age is a miss.** The target runs again and
  its new entry replaces the old one. A hit acquires no credential, so a target
  like the one above runs `gcloud` at most once a day per machine.
- **It turns the remote cache off for the target, read and write.** The remote
  keeps no write time, and a remote hit would bring the stale entry back.
  Parsing refuses `"remote": True` beside it. It also refuses a zero duration
  (that is `cache = False`) and one too large to represent.
- **It is never hashed.** It reaches neither the def hash nor `hashin`, so
  adding, changing or removing it re-uses nothing and invalidates nothing.
- **Age is measured from the entry's write time** (`written_at` in the local
  cache database, schema v2) to the start of the root request. So an entry
  written earlier in the same run is fresh.
  - An entry with no write time counts as expired. An older heph wrote it, or it
    was filled from a remote cache.
  - An entry dated more than 5 minutes in the future counts as expired too.
  - The age follows the content: the copy that an `in_place` target's fixpoint
    makes of its entry keeps the write time of the original.
- **The entry and its write time are read together**, from the database, in one
  read per probe. A `max_age_local` target skips the in-memory cache tier for
  its manifest, so the write time that is judged is always that of the entry
  served. Every other target keeps the memory tier.
- **The miss says why.** The target's `CacheOutcome` miss carries a reason. It
  names `max_age_local`, the entry's age and the max age, and says that the
  remote cache is off for the target.

The duration grammar is `timeout`'s (`"90s"`, `"30m"`, `"24h"`).

An older heph can still read and write the database, but an entry it writes or
compacts has no write time. So going back to an older heph and forward again
runs `max_age_local` targets early, once.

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

`credential` is the absolute address of an `auth.credential` target. A
malformed address fails config load, like a bad `uri`. A profile can set or
change it like any other cache field.

Do not write a login into the `uri`: `https://user:password@host/…` signs no
request. Use a credential. What heph prints about a cache (errors, logs, `heph tool cache
measure-latency`) leaves out the user part, the query and the fragment of the
`uri`. It does not leave out the path, so it shows a token in the path.

heph also never sends the user part or the fragment of a cloud cache's endpoint
(`endpoint:`, `HEPH_S3_ENDPOINT`, `HEPH_GCS_BASE_URL`, `HEPH_AZURE_ENDPOINT`).
It does send the endpoint's query, as it was written, with each request that
has no query of its own. Those requests are reads, probes and small writes. A
listing or a part of a large upload does not carry it. So a SAS in
`HEPH_AZURE_ENDPOINT` signs reads. heph shows the query as `…` in errors, also
where the store's answer quotes it.
<!-- tested: crates/plugin-azure/src/tests.rs::an_endpoints_query_is_sent_as_written, crates/plugin-azure/src/tests.rs::no_error_holds_the_query_of_an_endpoint -->

**A cloud cache is signed by its credential or not at all.** A cache on a
plugin's scheme (`gs://`, `s3://`, the Azure schemes) with no `credential:`
sends its requests unsigned. heph reads no ambient identity for it:

- no Application Default Credentials and no metadata server;
- no `~/.aws` profile, web identity or instance role;
- no `az login` and no managed identity;
- no `GOOGLE_*`, `AWS_*` or `AZURE_*` variable that would sign.

Reads from a public bucket still work, so a cache that only reads
(`write: false`) from one needs no credential.

**A cloud cache that writes needs a credential.** Take a cache on a plugin's
scheme with `write: true` (the default) and no `credential:`. It would send its
uploads unsigned, and the store would refuse the first one. So heph refuses it
when it builds the caches, before any target runs. It does the same for a cache
whose plugin is missing (below):

```
remote cache `shared` has `write: true` but no `credential:`, so its uploads would go out unsigned: to sign them, name an `auth.credential` target with `bearer` material as `credential:` under the cache in .hephconfig, or set `write: false` on the cache to only read from it
```
<!-- tested: crates/engine/src/engine/remote_cache.rs::an_unsigned_writing_plugin_cache_is_refused_at_startup, crates/e2e/tests/e2e/cache_backend_plugin.rs::an_unsigned_writing_cache_is_refused_before_any_target_runs -->

This refusal is only for a cache on a plugin backend that takes a credential.
A cache on heph's own `https://` backend with no `credential:` may write, because
a self-hosted HTTP cache can take anonymous uploads.
<!-- tested: crates/engine/src/engine/remote_cache.rs::what_an_unsigned_write_refusal_leaves_alone -->

A private bucket refuses the first read of an unsigned cache. heph then turns
the cache off for the rest of the run, with a warning that ends:

```
The cache has no `credential:`, so its requests are unsigned: to sign them, name an `auth.credential` target with `bearer` material as `credential:` under the cache in .hephconfig
```
<!-- tested: crates/engine/src/engine/remote_cache.rs::an_unsigned_plugin_refusal_names_credential_and_the_kinds -->

The warning names the kinds that the cache's backend accepts (see "Which
material fits which cache", below).
Each plugin's page has a laptop and a CI credential for its caches.

### Who serves a cache's scheme

heph serves `file://`, `memory://`, `http://` and `https://` itself, and no
plugin may claim one of them. A plugin serves any other scheme: a plugin listed
in `plugins:` declares the URI schemes that its cache backend serves. Each
scheme belongs to one plugin. When two plugins declare the same scheme, heph
fails with an error that names both. heph links no object store of its
own. `heph tool plugin list` lists the configured plugins and the schemes that
the backends of each one serve (`--json`: `cache_backends[].schemes`).

heph releases these plugins that serve a scheme. Each page has the cache's
`.hephconfig` entry, the environment that its backend reads and a credential
that signs it:

| `uri` scheme | Plugin | Page |
|---|---|---|
| `s3://`, `s3a://` (S3, or any S3-compatible store through `endpoint`) | `aws` | [Remote cache](plugins/aws.md#remote-cache) |
| `gs://` | `gcp` | [Remote cache](plugins/gcp.md#remote-cache) |
| `az://`, `adl://`, `azure://`, `abfs://`, `abfss://` | `azure` | [Remote cache](plugins/azure.md#remote-cache) |

A workspace with such a cache adds the plugin's manifest to `plugins:`:

```yaml
plugins:
  - url: https://github.com/hephbuild/heph-artifacts-v1/releases/download/<version>/plugin-aws.json
caches:
  shared:
    uri: s3://bucket/prefix
    credential: //auth:cache
```

**Options are the plugin's.** heph hands a cache's `endpoint` and `region` keys
to its backend as options of those names, and does not read them. The backend
says what they mean. A backend that takes neither does not ignore them: it
refuses the cache (`` `endpoint` is not a setting of the backend that serves …: it
takes none ``). heph's own schemes take neither.

**A plugin may claim its store's `https://` hosts.** A backend declares:

- the host suffixes its store answers on;
- the patterns of the store's hosts under each suffix;
- how to write a URI on such a host on the backend's own scheme.

The plugin claims a host only when one of those patterns matches it. Another
service under the same suffix stays a plain HTTP cache, for example an API
gateway or a load balancer under `amazonaws.com`. With that plugin configured,
heph refuses a cache on a claimed host when the engine starts. The reason is
that a plain HTTP cache would reach the host without signing. The error gives
the rewritten URI:

```
remote cache uri https://<bucket>.s3.<region>.amazonaws.com/<path> is a cloud object store's own host over https://, which a plain HTTP cache would reach without signing: write it as `s3://<bucket>/<path>`, which the cache backend `aws.s3` serves (`heph tool plugin list` lists the schemes each configured plugin serves; see "Who serves a cache's scheme" in docs/CREDENTIALS.md)
```
<!-- tested: crates/e2e/tests/e2e/cache_backend_plugin.rs::a_cloud_store_host_behind_https_is_refused_by_its_plugin -->

Without the plugin, the same URI is a plain HTTP cache, and its requests go out
unsigned. A 401 or 403 on an `https://` cache with no `credential:` turns the
cache off for the run. The warning adds this advice: if the host is a cloud
object store, write the URI on the scheme its plugin serves and add that plugin
to `plugins:`.

Each plugin's page lists the hosts it claims. `heph tool plugin list` also shows
them under each configured backend: one `https` line per suffix, with the
patterns of the claimed hosts under it (`--json`:
`cache_backends[].https_hosts[]`, each `{suffix, hosts}`).

heph builds the caches once every plugin has registered. A cache whose scheme
no configured plugin serves stops the command when the engine starts. No flag
skips it. To build without the cache, remove it from `caches:`:

```
remote cache `shared` uses the scheme `s3://`, which no configured plugin provides: add the plugin that provides `s3://` to `plugins:` in `.hephconfig` (its environment variables are read by that plugin once it is configured), or remove the cache `shared` from `caches:` (`heph tool plugin list` lists what each configured plugin provides; see "Who serves a cache's scheme" in docs/CREDENTIALS.md)
```

The commands that use no remote cache leave such a cache out with a warning
instead, and keep every other cache. They are:

- `heph query`;
- every `heph auth` command;
- `heph inspect labels`, `path`, `revdeps`, `file` and `failure`;
- `heph log`;
- `heph tool plugin list` and `heph tool build-lsp`.

Every other command that builds an engine refuses to start, `heph validate`
included. `heph validate --json` reports the refusal as a typed problem, about
`.hephconfig`. Its `check` is `config`, and its `add_cache_plugin` hint is the
remedy (`docs/JSON_OUTPUT.md`). The `--json` of every other command prints
nothing for it.

The commands in the list accept only two faults: a missing plugin, and a cloud
cache that writes with no `credential:` (above). A cache URI that does not
parse, or a cloud host over `https://` (above), stops them too. The warnings:

```
remote cache `shared` (s3://) skipped: no configured plugin provides s3://
remote cache `shared` skipped: it has `write: true` but no `credential:`
```

`heph validate` refuses a cloud cache that writes with no `credential:`, as
every command outside the list does. It fails and prints the refusal, and its
`--json` carries no typed problem for it.

**The plugin opens its store at the cache's first use.** Startup only maps
each cache to its plugin. The backend reads the cache's URI, `endpoint`,
`region` and environment when the first remote lookup or write reaches the
cache. If the plugin rejects the configuration, heph disables that cache with a
warning at that point. The build goes on without the cache, as it does after a
failed credential (below). Examples of such a configuration are:

- a malformed bucket;
- a bad region;
- a signing setting in heph's namespaces, on a cache with no `credential:`.

The command does not fail. A command that never uses the cache never reports
the problem.

**The environment a backend reads.** heph hands each backend its own
environment. The plugin reads from it where the store is and how to reach it: a
bucket, an endpoint, a region, HTTP client options. It never reads who signs.
heph's core reads none of that environment.

The ambient environment can belong to something else, such as the build's own
cloud project or account. The cache can then take its settings from heph's
namespaces instead. The plugin reads these too:

- `HEPH_<KIND>_*`, e.g. `HEPH_S3_*`: the namespace that a backend declares for
  every cache of its scheme;
- `HEPH_CACHE_<NAME>_*`: the namespace of one cache alone. heph hands its
  prefix to the plugin.

The most specific namespace that sets anything configures the store alone.
Without the plugin configured, nothing reads any of them. The caches that heph
serves itself read `HEPH_HTTP_*` and `HEPH_CACHE_<NAME>_*`.
Each plugin's page names its variables.

No backend reads from any of them a setting that would choose who signs:

- In the ambient environment (`GOOGLE_APPLICATION_CREDENTIALS`,
  `AWS_ACCESS_KEY_ID`, `AZURE_STORAGE_ACCOUNT_KEY`), the setting is ignored.
- In heph's namespaces (`HEPH_GCS_BEARER_TOKEN`, `HEPH_S3_ACCESS_KEY_ID`,
  `HEPH_CACHE_<NAME>_SERVICE_ACCOUNT`), somebody set it for heph on purpose. So
  on a cache with no `credential:` it is refused. The cache is off from its
  first use, with a warning that names the variable
  (`` `HEPH_GCS_BEARER_TOKEN` would choose who signs this cache's requests, and heph does not read it: only the credential the cache names (`credential:`) signs them. Unset it ``).
  On a cache with a `credential:` the setting is ignored.
<!-- tested: crates/cache-objstore/src/env.rs::an_ambient_signing_setting_is_dropped, crates/cache-objstore/src/env.rs::a_heph_signing_setting_is_refused_without_a_credential -->

**The fetch is lazy.** heph acquires nothing at startup. It fetches the
credential at the first remote lookup of a target that missed locally, before
that target takes its build lock. So a credential whose source builds tools
builds them before anything waits on them. These never fetch it:

- a run in which every target is a local hit;
- a target that does not look in the remote cache (`cache = False`,
  `cache = {"remote": False}`, `max_age_local`, `--force`, an entrypoint).
  There is one exception: the target runs with a `remote = True`
  [scratch](SCRATCH.md#remote) that this machine does not hold yet. heph needs
  the cache to restore that scratch, so the target fetches the credential at
  the same point, under the rules below.

`heph tool scratch push`, `pull` and `head` use the caches without running a
target, so they fetch the credential themselves: `push` for the caches with
`write: true`, the others for those with `read: true`.

**The closure set.** Before the first fetch, each request walks the
credential's closure once. The closure is every target that the fetch can
reach: the tools, runner, target and nested credentials of each source, and
their inputs, transitively. The walk covers every source, whether or not that
source wins on this machine. It reads definitions and builds nothing. It runs
in a task of its own, never in the frame of the target that started it, and
ends with the request.

While the walk runs, a lookup waits for it and holds no lock. So a target
outside the set still gets its remote hit. The wait has no time limit. A slow
walk delays the lookups for as long as it takes. A walk is slow when a package is
large to evaluate, or when a provider uses the network in its `get`. The lookups
then read the cache, and do not rebuild what they could download. The wait ends when
the walk ends: finished, failed or cancelled.

A lookup skips the cache instead (counted as `closure_pending`) only when:

- a provider built the target while the walk ran, because the walk may be
  waiting for that target;
- a provider is waiting for the target, or for one that needs it, through any
  number of dependencies. A lookup that already waits stops waiting when that
  becomes true. A provider that builds anything else makes no lookup skip;
- another request or another heph process blocks a target that some provider is
  waiting for. The block is a lock on the target's result, or a credential fetch
  that the other one is running. Until that target goes on, no lookup of this
  process waits;
- the walk was abandoned, or the request is cancelled.

Nothing else can deadlock. A waiting lookup holds no build lock, no resource
slot and no upload permit. It holds only two things:

- its own unfinished result, which only another target's run waits for;
- reads on its dependencies, which no build waits for (see
  [CACHE_LOCKING.md](CACHE_LOCKING.md)).

The walk reads definitions (a provider's `get`, a driver's `parse`). From there,
only a provider that builds through its executor can start a target's run. The
request's dependency graph says which targets that build needs. The third
rule covers what the graph cannot see. Two requests each run a target
that reads what the other one's provider has to rebuild. At the same time, a
runtime dependency of that target waits for the walk.

The debug log has a line for each lookup that skips ("remote cache skipped
for this target"). It has the target, the credential, the reason, the cause
(which of the above), and the target that the provider asked for.

Only the lookup skips. After its run, the target's upload asks again. It waits
for the walk whatever is building, again with no time limit. That is safe,
because the upload holds no lock and nothing waits for it. The upload as a whole
keeps its own deadline. A target outside the set then fetches the credential and
writes to the cache.

Once the walk is done:

- A target in the set skips the cache until the cache is enabled, because the
  fetch may wait for that target. So heph never reads a tool that the
  credential's own source runs from the cache which that credential unlocks. It
  builds the tool locally.
- A target that a provider builds while the walk runs joins the set. Its own
  dependencies do not. A fetch can reach one of them while that dependency waits
  for the same fetch. heph refuses this as a cycle in the request's graph. The
  lookup or upload then skips the cache (counted as `closure`) without turning
  it off.
- Every other target waits for the request's one fetch, holding no lock, and
  then reads the enabled cache.
- A closure that reaches the credential itself is a cycle. The cache is off
  for the request, and one warning names every hop:
  `//auth:cache → //tools:cli → //tools:dep → //auth:cache`. A hop through a
  `${read://}` reads `//gen:src (a ${read://})`.
- A closure that heph cannot resolve turns the cache off for the request in the
  same way. An example is a closure that names a missing package. The warning
  names the target where the walk stopped.

Requests never wait for each other's fetch: each one walks and fetches on its
own edges. A second fetch finds the material that the first one stored, so the
credential's command still runs once. heph does not remember a cancelled walk or
fetch, and the next lookup walks or fetches again.

**Which material fits which cache.** The backend that serves the cache's
scheme declares which
[material kinds](#material-kinds-what-a-source-yields-meets-what-a-presenter-reads)
it takes. They are the same kinds that a presenter accepts. A plugin backend
declares them beside its schemes, and heph declares them for the schemes it
serves itself.

heph checks a presenter against its sources when it parses the declaration. A
cache's scheme is in the config, not in the declaration. So heph checks a cache
at its first fetch, against the material that the credential acquired, and on
every refresh. It reads the fields by name, a kind's canonical spelling
first. The backends that heph ships declare:

| `uri` scheme | Declared by | Takes | Fields |
|---|---|---|---|
| `s3://`, `s3a://` | `aws` plugin | aws | `access_key_id` and `secret_access_key` (or `AccessKeyId`, `SecretAccessKey`), optional `session_token` (`SessionToken`) |
| `gs://` | `gcp` plugin | bearer | `token` |
| `az://`, `adl://`, `azure://`, `abfs://`, `abfss://` | `azure` plugin | bearer | `token` |
| `http://`, `https://` | heph | bearer or basic | `token`, else `username` and `password` |
| `file://`, `memory://` | heph | nothing | refused: this kind of cache takes no credential |

A plugin backend that declares no kind takes no credential either. heph refuses
a credential on its cache the same way.

With `credential:` set, the credential is the client's only identity. heph
ignores a signing setting in the environment, also in its own `HEPH_<KIND>_*` and
`HEPH_CACHE_<NAME>_*` namespaces. `endpoint` and `region` still apply.

**A credentialed cache is never latency-probed.** A probe would have to fetch
the credential, or would fail without it. heph probes and orders the caches
without a credential as usual. It reads the caches with a credential after them,
in config order, once they are enabled. Until then it neither reads nor writes
them.

**A target that fails to build stops the build.** The credential's tools, the
target that produces it, and whatever those need, are targets like any other.
When one fails, every target that needed the cache fails with it. The report
shows the broken target, its log, and which cache and credential needed it.
heph turns no cache off for that, and suggests no sign-in. To build without the
cache until the target works again, add a profile that turns the cache off, as
`nocache.hephconfig`. Then run with `HEPH_PROFILES=nocache`:

```yaml
caches:
  shared:
    read: false
    write: false
```

A target that hits in the local cache needs no remote cache, so it does not
fail. An upload fails nothing, because its target has already run. heph logs one
error and keeps the result in the local cache. When the `runner` target of a
source fails, heph skips that source, like one that does not apply, and tries
the next source.

**A credential that fails disables the cache, never the build.** A credential
fails when its command fails, when it has no session, or when its material does
not fit the cache's scheme. heph then skips the cache for the rest of the run,
and every target builds without it. heph logs the warning once per run, however
many targets missed. It names the command that signs in again:

```
remote cache "shared": credential //auth:cache could not be acquired (<reason>);
builds continue without it for the rest of this run. To sign in again, run
`heph auth login //auth:cache`
```

A kind mismatch reads `does not fit the cache: the cache takes bearer or basic
material; the credential yielded fields [...]`. It names fields, never their
values. The next invocation tries again. After the cache is enabled, it can
still refuse a request (an expired token, a 401 or 403). That request goes
through the cache's usual error handling, and its remedy is the same
`heph auth login` command.

**Lapsed material is refreshed in place.** The material can lapse during the run
(its `expires`, or the credential's `ttl`). The cache operation that finds it
lapsed refreshes it:

- The source that the first fetch chose runs again, under the credential lock.
- It runs in the fetch sandbox that this process kept for its tools.
- The new material goes to the store.

The refresh resolves nothing: no BUILD evaluation, no tool build, no other
target's lock. The reason is that it can run while a target holds its build
lock.

A running target's task and its credential helper make the same refresh. Across
all of them, one refresh of a credential runs at a time. A cache operation, a
helper call or a task that finds one running waits for it and takes its
material. It waits for at most the cache client's bound (below).

**How long a refresh waits.** Call the bound `W`: 20 seconds. It bounds two
waits, and nothing else. In this section, a flight is one running refresh that
several operations can wait for.

- **Another process's credential lock.** The flight of a refresh (a target's, a
  helper socket's, a nested one) can wait for another process's lock. An example
  is a `heph auth login` that waits for a browser. The refresh then waits at most
  `W`, or the source's `timeout` when that is shorter. When the flight is running
  its source in this process, `W` does not apply: the source's own `timeout`
  bounds the wait. `W` never bounds a first fetch, which waits for the other
  process as long as that takes.
- **The cache client's whole refresh.** A cache operation waits at most `W`
  for the refresh, whatever the refresh spends that time on. This is well under
  the client's 60-second timeout.

A waiter that reaches its bound detaches and answers busy: a helper call
fails and names the credential, and a cache operation skips as `credential_busy`.
The flight goes on for every other waiter. The source runs to its end, or to
its own `timeout`, and its material goes to the store. The next operation finds
it there without running the source again. A flight stops only when every waiter
still attached to it is cancelled.

**When it cannot refresh, the operation skips the cache.** The cache takes no
part in that one operation: a lookup finds nothing, and an upload is dropped. The
target goes on without it. There are three reasons:

| Reason | When | Then |
|---|---|---|
| `lapsed_under_lock` | The material came from the store, so this process kept no sandbox for the source's tools. Or the source would have to resolve something to run again (a `target` source, a source naming credentials of its own, a runner). | The cache goes back to not fetched. The next target that misses locally fetches the credential again, before it takes its lock. |
| `credential_busy` | The refresh had no material within `W` (20 seconds). Another process held the credential lock (a `heph auth login` that waits for a browser), or the source is slow. | The cache stays enabled. The refresh goes on without the operation, and the next operation finds its material or tries again. |
| `disabled` | The cache is disabled: its fetch or a refresh failed, or the material does not fit it. | heph skips the cache for the rest of the run. |

A skip is not a cache error. It never counts toward the circuit breaker, which
pauses a cache after repeated failures. heph counts skips per cache by reason.
The reasons are these three, and three from the closure set:

- `closure`: the target is in the set;
- `closure_pending`: the walk was running, and waiting for it could deadlock;
- `closure_failed`: the closure has a cycle or could not be resolved.

The debug log names each target that skipped its lookup, and why.

**A source's own failure is remembered.** A refresh runs a source's command again.
When that command fails, heph disables the cache as after a failed fetch, with the
same single warning. The source does not run again for each operation
that finds the material lapsed. The failure belongs to the credential, not to the
cache. When a refresh fails for a target's task or helper, the cache gets the
same answer, with no source run. The same holds in the other direction. heph
remembers only that failure, and nothing else that ends a refresh:

- not a first fetch's failure (the cache client keeps its own record of a
  failed fetch, above);
- not a producer target's failure, nor a cycle, nor a refused approval;
- not a cancel, when another request is the one that sees it;
- not busy (the bound above), nor a runner that the source names and that its
  walk did not prepare;
- not the end of a command whose own request for another credential got no
  material. That failure belongs to the other credential, and the next refresh
  runs the command again.

In a process that serves several requests, the failure outlives the request.
heph fetches the credential again only once the material store has changed, which
is what `heph auth login` does. It never fetches it again in the request whose
first fetch failed.

**How a turned-off cache is reported.** Each time heph turns a cache off, it
sends one typed `RemoteCacheDisabled` event on the run's event stream (sessions,
hooks). The event has these fields:

- `cache` and `credential`;
- `phase`: `acquire`, `kind`, `refresh` or `closure`;
- `reason`: one line for a person, never material;
- `remedy`: the sign-in command as argv. It is empty for `kind` and `closure`,
  because a sign-in cannot fix those.

A program branches on `phase`, never on `reason`. At the end of each batch, a
`RemoteCacheSkips` event gives the skips of each cache with a credential, by
reason. The numbers are a running total, so the latest event has the count. The
run's summary names each such cache on a line of its own:

```text
remote cache "shared" off: credential //auth:cache could not be acquired (exit status 3) · sign in: heph auth login //auth:cache · 7 lookups skipped (closure 2, disabled 5)
```

**What each target's events say.** A lookup that waits for the closure walk
or the first fetch sends a `RemoteCacheCredentialWaitStart` and a
`RemoteCacheCredentialWaitEnd`. A lookup that does not wait sends neither. The
end's `outcome` is one of:

- `answered`: the wait got an answer. The lookup uses the cache or skips it
  (see `RemoteCacheSkipped`). A credential that could not be acquired is an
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

`heph auth explain` lists every cache that names the credential: `remote
cache "shared": acquired lazily, at the cache's first remote lookup`. Its
`--json` has `caches: [{name, state, phase, reason, remedy}]`. The `state` is
`not_bootstrapped`, `fetching`, `enabled` or `disabled`. `explain` runs no
build, so it always reports `not_bootstrapped`.

### Migrating a cloud cache from ambient credentials

In older versions, a `gs://`, `s3://` or Azure cache signs with whatever identity
the machine has. That is a gcloud or `az` login, an `~/.aws` profile, the
identity that a CI login action left in the job, or an instance role. In this
version, the cache signs only with its `credential:`. Without one:

- heph refuses a cache that writes (the default) when the command starts;
- a read-only cache sends its requests unsigned. A private bucket refuses them,
  and heph turns the cache off with the `has no credential:` warning above.

The smallest change keeps that identity. Declare a credential whose one
source asks the cloud's CLI for a token, and name it under the cache. The same
login still signs, on a laptop and in CI. The only difference is that the config
names it.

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

Here `//auth:cache` is one of the targets below. The cloud's plugin is already
in `plugins:`, because it serves the scheme.

Adding `credential:` changes no target's cache key, because nothing about a
credential reaches a key. So what the cache already holds is still a hit.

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
`gcloud` on heph's `PATH` (`//@heph/bin:gcloud`, heph's host-binary target).
By default, it passes these variables to `gcloud`, as your shell sets them:

- `CLOUDSDK_CONFIG`, `CLOUDSDK_ACTIVE_CONFIG_NAME` and `CLOUDSDK_CORE_ACCOUNT`,
  which pick gcloud's configuration and account;
- `CLOUDSDK_AUTH_CREDENTIAL_FILE_OVERRIDE`, which names its credentials file.

The source reads gcloud's user login (`gcloud auth login`) in the configuration
that those variables select. `heph auth login //auth:cache` runs that login. The
token's expiry comes from gcloud (`config-helper`), so heph fetches a new token
before the old one expires. `present` is there because a credential must present
something. The cache reads the material, not the presentation.

On GitHub Actions, `google-github-actions/auth` writes a credentials file and
sets `GOOGLE_APPLICATION_CREDENTIALS` and
`CLOUDSDK_AUTH_CREDENTIAL_FILE_OVERRIDE` to it. The source above passes
`CLOUDSDK_AUTH_CREDENTIAL_FILE_OVERRIDE`, so gcloud reads that file in place
of a login, and you need no login step. You do not need
`GOOGLE_APPLICATION_CREDENTIALS` either. Application Default Credentials read
it, and gcloud's own login does not.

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

Older versions print `gcloud auth application-default login` as the remedy in
their warning. A laptop that ran only that login can keep it instead:

```python
heph.auth.exec(
    ["gcloud", "auth", "application-default", "print-access-token"],
    kind     = "bearer",
    ttl      = "5m",
    login    = [["gcloud", "auth", "application-default", "login"]],
    pass_env = ["CLOUDSDK_CONFIG", "GOOGLE_APPLICATION_CREDENTIALS"],
)
```

The command prints a bare token and no expiry, so `ttl` is a guess. `5m` is the
safe value, for the reason given under `config_helper = False` on the gcp page.
When your shell sets `GOOGLE_APPLICATION_CREDENTIALS`, it names a file.
Application Default Credentials read that file before the one the login wrote.

On a self-hosted runner on Google Cloud, the metadata server gives the token of
the instance's service account, with no CLI. Put this source first. On any
other machine its probe finds no host, and heph skips it:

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

The `exec` source asks the CLI for the session that the CLI would use itself. That
is one of these:

- The profile that `AWS_PROFILE` selects (`[default]` when it is unset), with an
  SSO login, a role it assumes or a key pair. `AWS_CONFIG_FILE` and
  `AWS_SHARED_CREDENTIALS_FILE` name the files it comes from (`~/.aws` when they
  are unset).
- A web identity role (`AWS_ROLE_ARN` and `AWS_WEB_IDENTITY_TOKEN_FILE`, as on an
  EKS pod).
- The EC2 instance role.

The expiry is the CLI's `Expiration`. `heph auth login //auth:cache` runs
`aws sso login` in your own environment, so it signs in the same profile.

A long-lived key pair in `~/.aws/credentials` has no session token. The CLI then
prints no `SessionToken`, and the source fails with an error that names the
missing key. Remove the `session_token` line for such a key.

`aws-actions/configure-aws-credentials` exports `AWS_ACCESS_KEY_ID`,
`AWS_SECRET_ACCESS_KEY` and `AWS_SESSION_TOKEN` into the job. Through `fields`,
the `env` source reads them under the field names of the `aws` kind. So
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

A job can hold a long-lived key pair instead: `AWS_ACCESS_KEY_ID` and
`AWS_SECRET_ACCESS_KEY` from secrets, and no `AWS_SESSION_TOKEN`. heph then skips
that source, because it needs every variable that `fields` names. Add a second
`env` source after it, without `session_token`. The `aws` kind does not require
that field:

```python
heph.auth.env(
    fields = {"access_key_id": "AWS_ACCESS_KEY_ID",
              "secret_access_key": "AWS_SECRET_ACCESS_KEY"},
    kind   = "aws",
),
```

heph does not store the material that an `env` source reads. It reads the
material again on each run. An `env` source reports no expiry. When the action's
session ends (an hour by default), S3 refuses the next request and the cache is
off for the rest of that run.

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

The command prints a Blob Storage token for the account that `az` is logged in
as, and the token's expiry. It needs Azure CLI 2.54 or later (see
[An Azure access token as a source](plugins/azure.md#an-azure-access-token-as-a-source)).
`az` keeps its session under `AZURE_CONFIG_DIR` when your shell sets it, and
under `~/.azure` otherwise. `azure/login` runs `az login` on the runner, so the
same source works in CI with no other step. On a self-hosted machine with a
managed identity, run `az login --identity` once.

#### What the command sees

A source with no `tools` runs the CLI that heph's `PATH` finds. `heph auth
explain //auth:cache` says so: `exec(aws) from host PATH`. A source whose tool is
a host-binary target (`//@heph/bin:gcloud`, as in the GCS example) runs that same
CLI. Nothing pins it, and each machine runs the version it has. To pin the CLI
later, point `tools` at a pinned target (see
[`exec` with `tools`](#exec-with-tools)).

The command does not get heph's environment. It gets `PATH`, `HOME`, `TMPDIR`,
`LANG`, `LC_ALL` and `TERM`, then the `transitive` env of the source's `tools`,
then the host variables that its `pass_env` names, then the source's own `env`.
See [The security boundary](#the-security-boundary) and [The chain](#the-chain). So:

- The CLI finds a login kept under `HOME`: `~/.config/gcloud`, `~/.aws`,
  `~/.azure`.
- The CLI finds a login or setting held in a variable only when `pass_env` names
  it. The examples above name `AWS_PROFILE` and `AZURE_CONFIG_DIR`. Add
  any other variable that your machines need. `heph.gcp.access_token` passes
  `CLOUDSDK_CONFIG`, `CLOUDSDK_ACTIVE_CONFIG_NAME`, `CLOUDSDK_CORE_ACCOUNT`
  and `CLOUDSDK_AUTH_CREDENTIAL_FILE_OVERRIDE` by default, and its own
  `pass_env` replaces that list.
  heph does not pass a variable that is unset where heph runs, and the CLI then
  uses its default.
- The values that `pass_env` passes are part of the key of the stored material.
  When you switch `AWS_PROFILE` from `dev` to `prod`, heph fetches new material
  for `prod` and does not serve the material of `dev`. When you switch back, it
  uses the entry of `dev` again. No target's cache key moves with these values.
- To fix a value whatever the shell says, set it in the source's `env`
  instead (`${workspace}` is the workspace root), as in
  `env = {"CLOUDSDK_CONFIG": "${workspace}/.gcloud"}`. When both set a name,
  `env` wins.
- When a CI job holds a secret in a variable, read it with an `env` source, as
  the S3 example does. Do not pass it to a command. heph never stores the
  material that an `env` source reads.

When the material of a source with no `runner` lapses during a run, heph runs the
source again in place. With `tools`, it does so in the fetch sandbox that it kept
for them. All three examples are such sources, so a token that lasts an hour does
not limit a long build. See "Lapsed material is refreshed in place", above.

A job with no login at all, such as a pull request from a fork, cannot
acquire the credential. Its cache is off for that run, and the build goes on
without it.

#### When it still fails

The warning says which step failed:

- `` The cache has no `credential:`, so its requests are unsigned ``: the
  cache entry heph used has no `credential:` line. A profile can change a
  cache entry, so check the one in use.
- `credential //auth:cache could not be acquired (…)`: the source failed,
  usually because a login expired or is missing. Run `heph auth login //auth:cache`,
  which runs the source's `login`, or sign in with the CLI yourself.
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

Some drivers speak their protocol in-process and start no tool. Such a driver
cannot inherit a presented environment. It reads a presentation that its kind of
client already understands:

- The `oci` plugin's registry drivers (`oci.pull`, `oci.push`, `oci.exists`,
  `oci.tag`) read the Docker helper. See
  [Registry drivers](plugins/oci.md#registry-drivers-ocipull-ocipush-ociexists-and-ocitag).
- The next section lists the presentations that the builtin `http_fetch` takes.

## `http_fetch`

`http_fetch` also downloads in-process. It takes a credential in one of these
presentations:

| Presentation | Sends | Use it for |
|---|---|---|
| [`heph.http_fetch.bearer`](#hephhttp_fetchbearer) | `Authorization: Bearer <token>` | a server that takes a bearer token |
| [`heph.aws.s3_auth`](plugins/aws.md#downloading-s3-objects) | a signature of the request | an object in S3 or an S3-compatible store; `heph.aws.s3_object` declares the fetch |
| [`heph.gcp.gcs_auth`](plugins/gcp.md#downloading-cloud-storage-objects) | `heph.http_fetch.bearer` for `storage.googleapis.com` | an object in Google Cloud Storage; `heph.gcp.gcs_object` declares the fetch |
| [`heph.azure.blob_auth`](plugins/azure.md#downloading-azure-blobs) | `heph.http_fetch.bearer` for `<account>.blob.core.windows.net` | a blob in Azure Blob Storage; `heph.azure.blob` declares the fetch |
| [`heph.auth.netrc`](#hephauthnetrc) | basic auth | a server that takes a username and password, or one target with several hosts that each have their own credential |

### `heph.http_fetch.bearer`

```python
# //auth/BUILD
target(
    name = "artifacts",
    driver = "auth.credential",
    sources = [
        heph.auth.env(fields = {"token": "ARTIFACTS_TOKEN"}),
    ],
    present = heph.http_fetch.bearer(["artifacts.acme.dev"]),
)

# //third_party/BUILD
target(
    name = "sdk",
    driver = "http_fetch",
    url = "https://artifacts.acme.dev/sdk-1.2.tar.gz",
    sha256 = "<sha256>",
    credentials = ["//auth:artifacts"],
)
```

```bash
export ARTIFACTS_TOKEN=...
heph run //third_party:sdk
```

The source must yield a field named `token`. `hosts` is one host or a list.

- **Hosts match exactly**, but case does not matter. A wildcard is refused. An
  entry covers only the default port of the scheme. For another port, name it:
  `artifacts.acme.dev:8443`. If the credential does not cover the URL's host,
  the fetch fails. heph never fetches such a URL anonymously.
- **The token goes only over `https`**, except to a loopback host.
- **It is the target's only credential.** One request carries one identity, so
  heph refuses a second entry in `credentials`, also a netrc one. A netrc
  credential may stand beside one for another tool, such as git's: the fetch then
  uses the netrc.
- **heph asks for the header right before each request.** If the token has
  lapsed, heph refreshes it first where its source allows that. No file or
  variable of the run holds the token.
- **A redirect to another server drops the credential.** A later hop does not
  get it back. The target's own `headers` do follow, so put no secret there. For
  a redirect to the same server (scheme, host and port), heph asks for the
  header again.

#### Answering `http_fetch` from another presenter

heph lets a driver ask the presenter of each credential that answers helper
requests (`CredentialMount::helper`), as a tool asks it (see "The callback asks
the run, not the chain"). A driver asks inside heph, with no process and no
socket. The presenter declares that it answers (`responds`) and that it reads the
request (`reads_request`), and renders nothing for this. No variable is involved.
A driver of a loaded plugin asks in
the same way, through `run.ask_credential` of the plugin protocol:

```rust
let helper = mount.helper.as_ref().context("the credential answers no request")?;
let answer = helper.ask(None, br#"{"uri": "https://files.example/a"}"#).await?;
```

A presenter answers with the headers to send,
`{"headers": {"<name>": ["<value>"]}}`. One that does not authenticate the URL
answers `{"refused": "<reason>"}` in place of them. `http_fetch` shows the reason, which must quote no
secret and no query of a URL. As a safety net, `http_fetch` cuts the query, the
fragment and the user part of each URL in the reason. heph does the same in the
error of any presenter.

`http_fetch.bearer` is one presenter that answers `http_fetch`. Another one can,
with headers of its own such as a signature. It then answers HTTP requests only.
The contract is on `HttpHelperRequest` in `crates/plugin/src/credential/kit.rs`.
The plugin SDK does not re-export its functions yet.

A credential made for another tool, such as `heph.gh.git`, answers in the format
of that tool. `http_fetch` learns this from the answer, or from the presenter's
error. The fetch then fails before anything goes to the server, and the error
says how to declare a credential for the fetch. A credential with a netrc is
always used through the netrc.

The reverse is an error too. A credential that gives a target only a helper to
ask, such as `heph.http_fetch.bearer`, fails an `exec` or `bash` target, because
its command would find neither a variable nor a file. For the same reason, it
fails a credential whose `exec` source names it in `credentials`.

`http_fetch` checks the answer, whoever gives it. It cannot set:

- a header that heph sets itself: `Host`, `Content-Length`,
  `Transfer-Encoding`, `Connection`, `Proxy-Authorization` and the like;
- a header known to change which content is sent, since no cache key would say
  so: `Accept*`, `Range` and `*-Range`, `If-*`, `*-Version`, `User-Agent`,
  `Prefer`, `Cache-Control`, `Pragma`, `Forwarded`, `X-Forwarded-*`,
  `X-HTTP-Method*`, `X-Original-URL`, `X-Rewrite-URL`;
- a header that the target's own `headers` sets.

That list is a net, not a proof. As for `serve`, it is the presenter's duty to
send nothing that selects content: heph cannot tell for a header it does not
know. An answer with no header fails too. The error names the header, never its
value.

#### Asking from another driver

Only `http_fetch` makes the checks above. No cache key says which identity ran a
target, so the author of another driver has these duties, which heph does not
check:

- **Fail the run** on an error, on a refusal, and where a credential that the run
  needs has no helper. Never send the request without the identity: a server can
  then send other bytes, and heph would store them.
- **Let no answer select content.** Refuse the headers of the list above. Put
  whatever else decides which bytes come back into the def hash.
- **Pin the bytes, or do not cache them.** The bytes can depend on the identity.
  A target without a pin, such as a checksum, then needs `cache = False`.
- **Keep the answer secret.** It stays out of errors, files and the run's output.

### `heph.auth.netrc`

HTTP clients already understand this presentation: a netrc file with mode
`0600`. The variable `NETRC` holds its path.

`heph.auth.netrc([...])` returns a typed presentation, `{"netrc": {machines,
login, password}}`, not `{files, env}`. So heph knows which machines each
credential covers, and writes the file itself.

A target that names several netrc credentials gets **one** merged netrc. It holds
the entries of every credential, in machine order, and each credential points
`NETRC` at it. AWS credentials share one generated config in the same way. heph
refuses two of them that name one machine, because a request carries one identity.
The error names both credentials and the machine. heph also hands each
credential's own entries to the driver, apart from the merged file. So
`http_fetch` can still say which credential a host's entry came from.

heph does not merge a netrc written by hand as `files` plus `env.NETRC`. Two of
them still collide on `NETRC`. heph refuses one beside a `heph.auth.netrc`
credential, because it would hide the merged file.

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

heph sends the `machine` entry of the URL's host as **basic auth, and only basic
auth**. For a server that wants a bearer token, use
[`heph.http_fetch.bearer`](#hephhttp_fetchbearer). There is no presentation for a
server that wants the token in a header of its own. Many such servers also take
the token as the password of basic auth, under a username they document.

Hosts match exactly. Case, path and port do not matter, so two services on one
host share one entry. The registry drivers have the same rules:

- **A host no credential covers is an error**, never an anonymous request. heph
  refuses two credentials that cover one host. Two that cover different hosts
  share the one merged netrc. A netrc `default` entry covers no host. Otherwise a
  declaration written for one server would authenticate a request to any other.
  The error says that heph skipped the entry.
- **A credential with neither a netrc nor a helper is not consulted**, and the
  error names it. One with a helper and no netrc must be the target's only
  credential, also when it is made for another tool. The error for an uncovered
  host lists what each credential does cover, so you can see a typo or a
  different subdomain at once.

A netrc cannot hold an empty value or a value with whitespace.
`heph.auth.netrc` writes each material field of its `login` and `password` as
`${netrc:<field>}`. So heph refuses such material when it presents the
credential, before any driver reads the file. The error, "material field `token`
holds whitespace", names the field and never the value. heph refuses a value that
starts with `"` the same way, because curl reads it as a quoted token.

heph refuses whitespace in the literal text of `login` or `password` when it
evaluates the BUILD file. A netrc presentation written by hand with a bare
`${<field>}` gets no such check. The driver's reader still refuses the file, and
does not quote it.

### Every fetch

Headers that are not secret go on the target as `headers = {...}`. They are
hashed. `Authorization`, `Proxy-Authorization` and `Cookie` are refused there.
For example, a GitHub release asset fetched through the API needs
`headers = {"Accept": "application/octet-stream"}` next to its `credentials`.
`heph.gh.release_asset` writes both fetches, and
[`heph.gh.netrc()`](plugins/gh.md#credentials) writes the presentation.

- **Without `credentials`, the fetch is anonymous.** heph never reads the
  developer's own `~/.netrc`. There is no `ambient_credentials` here.
- **A credential goes only over `https`.** `credentials` on an `http://` URL is
  refused at parse, because the credential would go in clear text. A loopback
  host (`localhost`, `127.0.0.0/8`, `::1`) is exempt. heph connects to it
  directly and ignores `HTTP_PROXY`. Go's module fetch makes the same choice
  with a netrc.
- **A URL with `user:pass@` and `credentials` together is refused at parse.**
  Another target can compute the `url` (`${read://…}`, see
  [DEFERRED_VALUES.md](DEFERRED_VALUES.md)). heph then makes both checks at run,
  on the resolved value, before any request.
- **The header goes only to the URL's origin.** A redirect to another host,
  port or scheme drops it. So when a release asset redirects to a CDN's signed
  URL, that CDN does not get the credential.
- **The error for a 401 or 403 says how the request went out.** It names the
  credential, or says that the request was anonymous and how to add
  `credentials`.
- **heph stores only the file you asked for**, with or without `credentials`.
  That is the body of a `200`, or of a `206` when `headers` sets a `Range`. Any
  other answer fails, also a redirect without a `Location`. A server may ignore
  `Range` and send the whole file, or send another part. Only `sha256` pins
  which bytes are stored.
- **heph stores the body as the server sent it.** heph asks for no
  `Content-Encoding` and decodes none. If the server keeps a file
  gzip-encoded, heph stores the compressed bytes, and `sha256` is their hash.
  There is no option to unpack it.

The remaining risk of [the contract](#the-contract) applies here too, and more
directly. The rendered URL is the whole key, and a server can serve different bytes to each identity. The key
holds no identity. For example, a server answers an anonymous fetch with a
`200` and a sign-in page. If the fetch has no `sha256`, heph caches that page.
It still serves the page after you add `credentials`, because the key did not
move.

heph warns at parse about a fetch that has `credentials` and is cached, but has
no `sha256`. To silence the warning, do one of these:

- set `sha256`, which pins the bytes;
- set `cache = False`, which stores nothing, and fetches again every build;
- set `unpinned = True`, for content that you cannot pin. The content must mean
  the same thing every time, and must be the same bytes for every identity that
  can read the URL. The author asserts this, and heph does not check it.

The release JSON of a private `heph.gh.release_asset` is an example of
`unpinned = True`. An identity without access gets a 404 from the server only on
a cache miss. On a hit it reads the cached JSON, then fails at the asset fetch (or
reads a cached asset). To refresh a stale entry, run `heph run --force` on that
target.

heph stores a pinned fetch with `credentials` in the remote cache like any other.
So anyone who can read the remote cache can read the file. Pinning restores
reproducibility, not access control.

## The CLI

| Command | Does |
|---|---|
| `heph auth status [matcher] [--all]` | Lists the declared **root** credentials, or every credential with `--all`, and says whether each is ready. Runs no source and builds no producer. |
| `heph auth explain <addr>` | Shows the whole chain: every source, why each was skipped, and which won. |
| `heph auth login [addr \| --all] [--force \| --rechoose]` | Signs in to the credentials whose session is stale. Never requires a terminal. |
| `heph auth logout <addr>... \| --all` | Forgets the material of the named credentials, or of all, and signs out of the sources that sign in themselves. |
| `heph __auth-helper <presenter>` | Hidden. Forwards the calling tool's operation and stdin to the run, and prints the answer of the named presenter, in the credential-helper protocol that this presenter speaks. heph parses it before the argument parser, because its argv and stdin belong to the calling tool. |

The rest of this section describes each command in full.

**`heph auth status`: which credentials it lists.** It lists one row per declared
root credential, or one per credential with `--all`. A credential is *derived*
when any of its sources names another credential. The rest are *roots*. A source
names another credential in one of these ways:

- `credentials = [...]` on the source;
- a target source that names a credential;
- a target source that names a producer target whose dependency closure uses a
  credential.

Any source counts, not only the one that a run would choose, because each host
decides which source applies. `status` judges this from the declarations: it
acquires nothing and builds no producer. A producer whose closure cannot be
resolved counts as a root. So `status` never hides a credential because it could
not judge it.

`status` lists a credential named by its address (`heph auth status
//auth:child`), derived or not. Without `--all`, a line under the table counts the
derived credentials left out and names those that are not `ok`:
``3 derived credentials not shown (1 not ok: //auth:child); `--all` lists them``.
The command exits non-zero unless every row is `ok`, the rows left out included.

**`heph auth status`: what a row says.** `ok` means that the probe of the chosen
source passed: its tool is installed, or its variable is set. The row then says
what else is known:

- `held, expires <at>`: the credential store holds material from that source, and
  a run would still get it. A source that names other credentials has a key that
  includes theirs. `status` computes each one from its declaration, as `explain`
  does.
- `not checked: the key depends on <addr>, which status does not acquire`: the
  store holds material for the credential, but not under that key. Or `status`
  cannot compute the key (a parent whose chosen source is a target, a target
  source).
- `not checked`: every other case. One line under the table says so. The session
  behind the source can have ended, as when a CLI's login lapsed, and the row
  still reads `ok`. `heph auth login <addr>` runs the source, and signs in again
  if the session has ended.

A credential presented through a plugin that the workspace does not configure is
`unavailable`, whatever its sources say. The row names the plugin to add.

**`heph auth status --json`** is an array with one
`{addr, state, source, derived, expires_at, material, parents, login, needs_plugin, reason, sign_in}`
per listed credential. The filter and the exit code are the same. The line that
counts the credentials left out goes to stderr. When the walk left packages
unevaluated, the array has no closing `]`. `expires_at`, `material`, `parents`,
`login`, `needs_plugin`, `reason` and `sign_in` are absent when they do not apply:

- `derived`: always present, and `true` on a derived credential.
- `material`: on `ok` only. It is `held`, `depends_on_parent` or `not_checked`, as
  the row says. A newer heph may add a value.
- `parents`: on `depends_on_parent` only. The addresses that the key depends on,
  in declaration order.
- `reason`: on `needs_sign_in`. Why the source does not apply, as its probe said.
- `sign_in`: for a source that signs in itself and whose state is signed in. It is
  `{subject, selections, unchosen, session, token_expires, session_expires, refreshable, state, shared_with}`,
  as the state says at that moment.

Three fields of `sign_in` belong to this credential alone:

- `subject`.
- `selections`: `[{id, value, from}]`, one per answered choice. The value is the
  declared one, else the stored answer. `from` says where the answer came from:
  `declared`, `env`, `stored`, `only` or `prompt`. It is `other` when a plugin
  names an origin that this heph has no word for.
- `unchosen`: the ids of its choices that have no answer. Absent when there are
  none.

The other fields belong to the state, which every credential that names the same
session shares:

- `session`: what the session is.
- `token_expires` (RFC 3339): the expiry of its access token. Absent when the
  source cannot tell.
- `session_expires` (RFC 3339): when the session ends, never the access token's
  expiry. Absent when the source cannot tell.
- `refreshable`: whether the source's tool can renew the token on use.
- `state`: the state's directory.
- `shared_with`: the other credentials in this listing that use the same state.
  Absent when there are none.

`shared_with` covers only this listing. A narrowed selection, or another checkout,
may hold more credentials on the same state. A logout of any of them signs them
all out. To group the rows that share a sign-in, use `sign_in.state`, which
identifies the state. Do not use `shared_with`.

**`heph auth explain`** also shows, under each source, the two sides of the kind
check: `yields …`, and `presented by …, which accepts …`. It shows an `exec`
source with neither `tools` nor a runner as `exec(<program>) from host PATH`. The
`source` in `--json` stays the label that `status` prints. When the plugin of a
presentation is not configured, `explain` refuses and names the plugin to add.
When no source applies, it exits non-zero, but with `--json` it exits 0. `--json` is
`{addr, sources, caches, refresh, expiry}`:

- `sources`: one entry per source in chain order. Each has `yields` (the kind, or
  null), `yields_fields`, `yields_at_acquire` and `presenters`
  (`[{presenter, accepts, accepts_any}]`).
- `caches`: one entry per remote cache that names the credential (see "Remote
  caches").
- `refresh`: the refresh-ahead prediction, from material that heph already holds.
  It is always present. When heph cannot predict, for example because nothing holds
  the material, `mode` is `not_predicted` and `reason` says why (see "Predicting
  it" under "Refresh ahead").
- `expiry`: when the held material expires, and where that came from. It is
  absent when nothing holds the material, or the material has no expiry.

**`heph auth login`: which credentials it checks.**

- With no address, it checks the root credentials, as `status` judges them, and
  signs in to the stale ones. It does not check derived credentials, because a
  sign-in to a root usually repairs what is derived from it. A line says how many
  it left out:
  ``2 derived credentials not checked; `--all` signs in to them too``.
- `--all` checks every credential, roots first. So it judges a derived credential
  after it signed in to the parents.
- It signs in to a credential named by its address, derived or not. `--all` with
  an address is a usage error.
- It refuses an address that is not a credential, and names the credentials that
  the address reaches (see below).

**`heph auth login`: what it runs.** For each credential it checks, it runs the
login commands of the sources that the probe found stale. It also runs those of
the chosen source in two cases:

- The acquire from that source fails. A probe only checks that the tool is there,
  so the acquire is what finds an expired session behind an installed tool.
- The acquire returns material that a run would not get: already expired, or
  inside its skew margin. That is the run's `CredentialLapsed`, see "Where it
  enters a run". This check finds a CLI that exits 0 with an expired token from
  its cache.

`login` takes the credentials one at a time. It probes and acquires each one after
the sign-in of the previous one. So credentials that share one session (an SSO
session behind several accounts) sign in once. A sign-in that several credentials
share runs once per invocation: same argv, same `runner`, same source `env`.

The engine signs in a source that signs in itself (see "Sources that sign in
themselves"), and `login` prints the source's report. Under `--force`, that
happens once per state.

- `--force` runs the login of the chosen source in every case, and forgets the
  cached material of the credential.
- `--rechoose` (with an address) makes a source's choices again without a new
  sign-in.

The command exits 0 when every sign-in succeeded. It exits 1 on a failure, or on a
choice that heph could not ask. It exits 130 when cancelled, Ctrl-C at a prompt
included.

**`heph auth login --json`** is an array with one
`{addr, source, outcome, ran, sign_in, choice_unavailable}` per sign-in, in the
order they ran. It is `[]` when nothing needed a sign-in. On exit 1, the array is
still closed when `login` tried every credential. Every line for a person, and the
stdout of a sign-in command, go to stderr, because the document is on stdout.
`outcome` is one of:

- `ran`: the source's commands ran, and `ran` lists each argv.
- `signed_in`: `sign_in` is as in `status`.
- `applies`: `login` checked the source again under its lock, and another sign-in
  had already succeeded.
- `choice_unavailable`: `choice_unavailable` is
  `{addr, subject, id, options, var, hint}`. It has the choice, its options, and
  the variable that answers it.

**`heph auth logout`** with credentials named does this, and leaves every other
credential and state alone:

1. It forgets the material of each one in both tiers, and what was derived under
   it.
2. It signs out of the state of each of its sources that signs in itself, each
   state under its lock. A state is per user, so this signs out every checkout. A
   state that several credentials share signs them all out, and is removed once.

With `--all`, it clears the disk tier, then signs out of every source that signs
in itself.

`logout` with no arguments is a usage error (exit 2) that names `--all`.
Credentials and `--all` together are a usage error too. `logout` refuses an address
that is not a credential before it forgets anything.

**`heph auth logout --json`** is `{cleared, state, credentials}`. `cleared` and
`state` are always present:

- `cleared`: the store's directory. `--all` empties it. With credentials named, it
  is the directory that their entries were removed from, not an empty store.
- `state`: the root of the sign-in states.
- `credentials`: one `{addr, forgotten, derived, signed_out}` per named
  credential, in order. It is empty with `--all`.

In each entry of `credentials`:

- `forgotten`: the number of store entries removed.
- `derived`: one `{addr, forgotten}` per credential derived under it whose entries
  were removed too.
- `signed_out`: one `{source, state, outcome}` per source that signs in itself.
  `outcome` is `signed_out` or `not_signed_in`.

`login` and `logout` refuse a target that is not a credential, such as the
`kubectl` wrapper that uses one, or the producer behind one. The refusal names
what they do act on: the credentials that the target names. Under each one, depth
first, it names the credentials that each of its sources reaches:

- the source's own `credentials`;
- the credential that a target source delegates to;
- the credentials that a producer target names.

It marks each one `which signs in` or `which has no sign-in of its own`:

```
error: //tools:kubectl is a `bash` target, not a credential
  it uses //tools:kubeconfig, which has no sign-in of its own
    whose source target(//tools:_kubeconfig) uses //tools:gcp, which signs in
help: run `heph auth login //tools:gcp`
```

The walk reads specs and definitions only. It builds and acquires nothing. It
walks each address once, no deeper than eight credentials. A repeat says
`(above)`, so a loop ends. When the definition of a producer does not resolve, the
error says so at that place.

The `help:` of `login` names each credential that signs in. The `help:` of
`logout` names only the reached credentials that the others are derived under.
Each of those has a source under which the walk found no credential. Above, that
is `//tools:gcp`, because its logout also drops the kubeconfig made from it. For a
target that names no credential, the error says `and uses no credentials`.

**A build never signs anyone in.** It fails with the exact command to run, and a
person runs `heph auth login`. There, heph owns the terminal, because nothing else
uses it. This rule avoids two problems:

- Nothing has to give a child process the terminal in the middle of a build.
- No login URL can reach the hook stream and then a pull-request comment.

Even `login` does not require a tty. An agent's stderr is not a terminal. The
agent runs the command and passes on the URL and code that a person needs. The
person finishes the sign-in elsewhere.

## Redaction

heph scrubs declared credential values from a captured target's output **at the
tee**, before any byte reaches `log.txt`. The tee is where heph copies the output
to the log. Redaction at render would be too late. By then the captured log is packed into the
cache as an artifact. It is also copied into the failure event, the JSON output
and the CI report.

There is one scrubber, `hdriver_support::redact`. The **engine** applies it, not
each driver, to:

- every chunk that a run streams into its live run log
  (`<home>/runs/<id>/<n>.log`, with one held-back tail per stream);
- every `Log` artifact that a run returns. That includes a log file that a driver
  returns at the end of the run instead of streaming it.

So a driver cannot avoid the scrubber by writing its own log.

heph scrubs a consumer's recorded failure (its report, `run --json`'s `error`,
`inspect failure`) of every material acquired for that consumer. This starts at
the moment heph holds the material. The set is the material of the consumer's
credentials, and of the credentials that their sources need (`credentials` on a
source). So when a source command fails and quotes a token it was given, the
record is scrubbed.

heph scrubs the consumer's run log of the same set, not only of the values
presented to it. A presented token minted from a source's own credential can carry
that credential. When a run prints a part of such a token, heph scrubs that too.

A refresh reaches that scrub and the run log before heph serves the new material
or writes it to a file. That holds for the run's refresh-ahead task and for the
helper socket. For the limits, see "A run without log capture" under "Refresh
ahead", which also says how many old tokens a redaction set keeps.

When a source command fails, heph **records its stderr**. The failure keeps the
last 20 lines, at most 4 KiB, and says how many earlier lines it does not show.
Those lines reach everything that the failure reaches: the message, `run --json`,
`diagnostic.json` and the session's events. heph scrubs them as above. But a
command can print a secret that heph never held, such as its own vendor token, and
then the record holds that secret. The command's stdout is the credential, and
heph never records it.

**What a failure or an event says is scrubbed of every secret heph knows**, not
only of the failing target's secrets. Those secrets are the material of every
target of the request, and the process's live set (below). The live set also has
the material of a remote cache. The reason is that text can quote the secret of
somebody else:

- a target can quote what another target wrote;
- a provider can quote what it read by itself;
- a cache's login command can quote the token that has lapsed.

heph scrubs the text before it cuts it or puts it on one line.

**heph also scrubs the headers that a credential answers `http_fetch` with.** It
adds them to the scrubbed values before it sends them. A presenter may derive a
value from the material, such as a signature, and scrubbing the material would
miss it. This includes headers that stand beside a refusal, and a value that is
a plain string and not a list, because a client may accept them. The target's
run log and the log lines of plugins are scrubbed of every answer that the run
got, until the run ends. The target's own recorded failure is scrubbed of them
too. Answers do not count towards the limits above, so they never stop heph from
scrubbing the material. Each line is searched for each different answer of the
runs that are active. So a run that asks for thousands of different answers makes
its own log lines, and those of plugins, slower.

A **log** has one accepted gap: heph scrubs it of its own target's credentials
only. When a credential's source is a target (a producer), that producer can
declare credentials of its own. If a consumer's log prints those, it shows them
unscrubbed.

**A plugin's log lines are scrubbed too.** The `tracing` of a cdylib plugin reaches
the host through its log sink. A presenter, a source or a driver in the plugin
could log material that it was given. So the host scrubs every event that a plugin
forwards, before it emits the event. It scrubs the event's target and its message,
which carries the plugin's fields as rendered. It scrubs them against a live
redaction set:

- The engine adds a material's values to the set as the material enters the
  process. That is at a store hit, at an acquire (by the source that a chain walk
  chose, or by a helper refresh), and each time a consumer gets the material. The
  engine adds the values as the material of the credential that it was resolved
  for.
- A value leaves the set only once every credential that holds it has refreshed
  past it (the per-credential bound above). So the refresh of one credential never
  makes a value visible that another credential still holds.
- The set is for the whole process, because another engine in the same process may
  hold the same material.
- The set holds at most 1,024 values, and drops the oldest. A long-lived process
  that keeps refreshing tokens drops the one that was replaced longest ago.

This is best-effort, like the rest of this section, and it has two more gaps. heph
scrubs each event alone, so a value split across two events passes. A value logged
before the host had it also passes, such as when a source logs what it is about to
return.

The scrubber holds back at most `len(longest secret) - 1` bytes at the end of each
read. A token can arrive split across two chunks. A scan of each chunk alone would
miss that token, and only on some runs.

Redaction is best-effort, and it has these limits:

- heph does not scrub material shorter than **8 bytes**. A substring replacement
  over a byte stream cannot remove `"1"` without corrupting every number that a
  build prints.
- A secret that the target *transformed* passes through: base64, URL-encoded, or
  split across lines. There are two exceptions:
  - The live set also has each value as `Debug`, JSON and a URL (`%2F` or `%2f`)
    escape it. So those forms are scrubbed from a plugin's log line, a failure and
    an event.
  - heph also scrubs a failure and an event of the value in **base64**, as in an
    `Authorization: Basic` header. The value can begin anywhere in the encoded
    text. heph does not do that for a log line, because each form is one more search of
    every line.
- heph scrubs only material **fields**, not the contents of a presented *file*. A
  path is not a secret, and its redaction would damage ordinary output. So a target
  that runs `cat` on its own kubeconfig does put that token in `log.txt`. Do not
  write such a target.

The scrubber never holds back ordinary output. It keeps only a tail that is a
partial match, so a streaming `terraform apply` still streams.

**An interactive run is neither scrubbed nor logged.** That is every entrypoint
run and a build target's `--shell`. The tool or shell runs in your terminal, so
one that prints a credential shows it. `env` in a `--shell` shows the tokens it
holds, in clear text. heph captures a build target's `heph run --raw` as usual, and
so redacts it.

## The security boundary

**What this does.** Material is never hashed, never in the build cache, never in a
target definition, never in an event, and `inspect` never prints it. Presented
files are `0600` inside the sandbox, and heph destroys them with it. heph sets
environment values only on the declaring consumer. A credential reaches only the
targets that named it, not every target that runs.

**What it does not do.**

- It does not create an isolation boundary. heph's sandbox is a logical scope, not
  an OS one. A BUILD file can ask for the whole environment without this feature.
- It does not protect against a malicious target in the same workspace.
- It does not remove long-lived secrets where a vendor offers no alternative.

These four limits are easy to miss:

- **Do not name a credential-source target in `deps`, and do not build it
  directly.** When heph runs it for a credential, it uses `execute` and takes the
  bytes into the store, so no artifact exists. An *ordinary* build is different.
  The outputs of an uncacheable target still go through the in-memory tmp store.
  Above its per-entry cap, that store writes to the durable local cache.
  `cache = False` keeps the outputs off the shared remote, where other machines
  could read them. It does not keep them off this disk. heph cannot detect the
  mistake.
- **A helper refresh uses only the source the host chose.** It runs in the
  host, not in the sandbox, and runs the resolution that produced the material
  again. So a callback can never *silently* pick a different identity. The source
  can stop working before the material lapses, as when a vendor session ends or a
  CI OIDC endpoint is gone. The refresh then fails with that source's error, and
  does not try the next source. heph refuses the refresh of a source that only a
  walk can run again, as `RefreshCannot`.
- **A presenter's HTTP listener checks no caller's uid.** While the run lasts, any
  local process that finds the port can do two things (see
  [A presenter's HTTP listener](#a-presenters-http-listener)):
  - It can ask for whatever the presenter answers without its secret. `gcp.adc`
    answers nothing without the secret. That secret is in a 0600 file, which the
    user's own processes can read.
  - It can hold the listener's connections, and so deny the run its token.

  The helper socket is the presentation that checks its caller.
- **An acquire subprocess gets a fixed environment**: `PATH`, `HOME`, `TMPDIR`,
  `LANG`, `LC_ALL`, `TERM`, plus the `transitive` env of its source's `tools`, the
  host variables that the source's `pass_env` names, the source's own `env`, and
  whatever its own `credentials` present. It
  does not get the host's whole environment. Otherwise a source could silently use
  an identity that the declaration never mentioned. It does not get an empty
  environment either. Otherwise a vendor CLI could not find the session that the
  probe just found.

This reduces the exposure a lot and makes it auditable. It does not turn heph
into a secrets manager.

## The audit question

`scratch` has `--no-scratch`, which withholds cache contents and proves that outputs
do not depend on them. Credentials have no equivalent, and there is no
`--no-credentials` on purpose. Without an identity, a target gets a permission
error, which is not an audit. The real audit is **two identities, one output hash**:
run the target forced under each identity and compare. That is a short CI script,
not a flag.

## Interactions to know about

- **The argument-size limiter never evicts a credential.** The limiter evicts the
  longest value first, and that is usually a session token. `ARG_MAX` differs by
  operating system. So without the exemption, the same BUILD file would keep the
  credential on Linux and drop it on macOS, then run unauthenticated. If the
  protected set alone does not fit, the target fails and heph spawns nothing.

  So the platforms can differ in a *failure*, but never in the *identity*.
  `ARG_MAX` is roughly 2 MiB on Linux and 256 KiB on macOS. So a very large
  credential set could spawn on one and fail on the other. A clear failure is
  better than a run without the credential. The limit is also hard to reach. heph
  caps each presented value at 32 KiB, so it takes eight to thirty credentials of
  the maximum size on one target.
- **A credential's variables are set last.** heph refuses a collision with the
  target's own `env`, and does not resolve it.
- **A duplicate reference** is refused. A credential presents one set of variables,
  so a second reference to it does nothing.
- **Two credentials claiming one variable** on the same consumer are refused, for
  the same reason.
- **Two credentials claiming one AWS profile** on the same consumer are refused
  too. Two AWS credentials with *different* profiles are not. They share one
  generated config, and both carry the same `AWS_CONFIG_FILE` (see
  [aws](plugins/aws.md#two-aws-accounts-on-one-target)).
- **Two `heph.auth.netrc` credentials claiming one machine** are refused the same
  way. With different machines they share one generated netrc, and both carry
  the same `NETRC`.
- **Two `heph.oci.docker` credentials claiming one registry** are refused the
  same way. With different registries they share one generated
  `DOCKER_CONFIG`. Its `credHelpers` sends each registry to its own
  credential's `docker-credential-heph-<id>` shim (see
  [oci](plugins/oci.md#what-the-target-sees)).
- **Two `heph.gh.git` credentials claiming one host** are refused the same
  way. With different hosts (github.com and a GitHub Enterprise server) they
  share one indexed `GIT_CONFIG_*` set. It sends each host to its own
  credential's helper (see [gh](plugins/gh.md#two-hosts-on-one-target)).
- **Two `heph.k8s.exec_credential` credentials claiming one kubeconfig user**
  are refused the same way. With different users (two clusters) they share
  one generated kubeconfig that holds only users, and both carry the same
  `KUBECONFIG` (see [k8s](plugins/k8s.md#two-clusters-on-one-target)).
- **A credential named in `deps` or `tools`** is refused, and the error points at
  that option. Otherwise the credential would run as an input, and the target would
  run without the identity. heph refuses `heph run //auth:c` too. It acquires a
  credential for the targets that name it, and never runs one on its own. The error
  points at `heph auth explain //auth:c`.

## In a loaded plugin

Presenters and sources of a plugin library cross the plugin protocol
([PLUGIN_PROTOCOL.md](PLUGIN_PROTOCOL.md)); `proto/protocol/credential.proto` has
their messages and the rules for the secrets in them.

- A driver gets a target's credentials in `RunRequest.credentials`, already
  presented.
- A presenter says once, when it is loaded, which kinds it defines and which
  content selectors, env prefixes and names it reserves.
- A source asks heph for what it needs: an environment variable, a program, a
  command run through heph's exec runner, and the files of its own state. So it
  neither starts a process nor reads the process's environment itself.
- A source that signs in by itself has the ability `credential_source.sign_in`.
  `heph auth login` says of any other that it cannot.

`example/credential/` is a complete example package. It has a two-source chain, a
credential whose source is a target, and a build step that prints its own token to
show the redaction.
