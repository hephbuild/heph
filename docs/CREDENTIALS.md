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

## What an author writes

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

### Two AWS accounts on one target

Each AWS credential presents as a named profile, and every AWS credential on a
target is written into **one** generated config, so `AWS_CONFIG_FILE` is set
once. Both presets take `profile` (and `default = True`, to be `[default]` as
well). The CI half writes a web-identity section (`role_arn`,
`web_identity_token_file`, `role_session_name`) into the same file, so the
target works the same under OIDC as on a laptop.

```python
# //auth/BUILD
ecr = target(
    name    = "ecr",
    driver  = "auth.credential",
    sources = [
        heph.gh.actions_id_token(audience = "sts.amazonaws.com",
                                 present = heph.aws.web_identity(
                                     role = "arn:aws:iam::111111111111:role/ecr-push",
                                     profile = "ecr")),
        # The repository commits tools/aws/config: an `sso-session` block and
        # one profile per account. Nobody writes profiles into ~/.aws, and the
        # SSO session cache under ~/.aws/sso/cache is the CLI's own, shared.
        heph.auth.exec(["aws", "configure", "export-credentials",
                        "--profile", "ecr", "--format", "process"],
                       fields  = {"access_key_id": "AccessKeyId",
                                  "secret_access_key": "SecretAccessKey",
                                  "session_token": "SessionToken"},
                       expires = "Expiration",
                       env     = {"AWS_CONFIG_FILE": "${workspace}/tools/aws/config"},
                       login   = [["aws", "sso", "login", "--sso-session", "corp"]],
                       present = heph.aws.process(profile = "ecr")),
    ],
)
# `env` (profile "env", default = True) is declared the same way.

# //svc/BUILD
target(
    name        = "push",
    driver      = "bash",
    credentials = [ecr, env],
    tools       = [terraform],
    env         = {"AWS_REGION": "eu-west-1"},
    # provider "aws" { alias = "ecr"  profile = "ecr" }, and the default
    # provider on `[default]`, which is the `env` credential.
    run         = "terraform apply -auto-approve",
    cache       = False,
)
```

With named profiles only, a tool must name its profile: `aws --profile ecr`,
or `profile` on a Terraform provider. `cat "$AWS_CONFIG_FILE"` inside the target
shows each section under a comment naming its credential's address.

Rules:

- Every source of one credential presents the same AWS profiles. A CI source on
  `[profile ecr]` beside a laptop source on `[default]` is refused when the
  credential is parsed, because one target would select a different section in
  each environment.
- Two credentials on one target may not claim one profile (`[default]`
  included). That is refused when the target's credentials are resolved, across
  every source's presentation, so a clash only the laptop source would hit fails
  in CI too.
- A credential that presents an AWS identity through `env` (`AWS_ROLE_ARN`,
  `AWS_ACCESS_KEY_ID` and the like, which `aws_web_identity` without `profile`
  does) counts as `[default]`. It may not share a target with any other AWS
  credential: SDKs read those variables before any profile, so `aws --profile
  ecr` would use its identity. Give both credentials a `profile`.
- An `aws` helper may not present those variables in its own `env`.
- `AWS_PROFILE` is always set: `default` when some credential is `[default]`,
  otherwise `heph:no-default`, a name no section has, so a tool that names no
  profile fails rather than reach an identity nothing declared.
- `AWS_SHARED_CREDENTIALS_FILE` points at an empty file beside the config, so
  `~/.aws/credentials` cannot shadow a section.
- Instance metadata (IMDS) on a cloud runner is not blocked. A tool that names
  no profile and ignores `AWS_PROFILE` can still reach the runner's role, so
  name the profile.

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
| `oidc` | `generic`: `HEPH_OIDC_TOKEN` or `HEPH_OIDC_TOKEN_FILE` is set; a bare `oidc(audience = …)`: exactly one configured identity-token provider is available here ([detection](#vendor-functions)) | read the token the CI left there, or what the detected provider's source acquires | — |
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
  in `tools` order wins. This happens before the consumer's result lock and
  outside the credential's own locks.
- **Held or stored material builds nothing.** Before the lock, the tools are
  built only when the fetch may run the command: this engine holds no usable
  material and the store has none under the credential's key. A helper
  presentation is the exception, since a helper refreshes during the run:
  its source's tools, and those of every credential under it, are built
  whatever is held. Material that lapses between that check and the lock is
  fetched under the lock, building the tools there.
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
  An engine that kept none refuses the refresh (`RefreshWithoutSandbox`)
  rather than build one.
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
language: `ci`, `ci:<name>`, `interactive`, `env:NAME`, `os:linux`,
`os:darwin`. The moment it becomes a language, BUILD files start containing
credential-selection programs that nobody can audit.

Which CI system a job runs in is not the core's to know:

- **`ci`** holds when the conventional `CI` variable is set, non-empty and not
  `false` (in any case), or when any registered CI detector matches.
- **`ci:<name>`** asks only the CI detector named `<name>`. A plugin registers
  its detectors (`CiDetector`: a name, a variable, and optionally the value it
  must hold, compared case-insensitively). The `gh` plugin registers
  `github_actions`: `GITHUB_ACTIONS=true`.
- **A `ci:<name>` no plugin registers is refused** when a target naming the
  credential is parsed, before anything is probed, so a typo or a missing
  plugin entry shows on a laptop rather than as a silent fall-through in CI:

  ```
  `when = "ci:github_actions"`: no registered CI detector `github_actions` (registered: none);
  a plugin registers one, and `heph tool plugins` lists the configured plugins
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
a helper's refresh fails, and `heph auth status` reports the credential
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
| `env` | one per variable, named in lower case: `env(["GH_TOKEN"])` yields `gh_token`; with a declared `kind`, see below |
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
presentation sets one (see "Registry drivers"), so a token-only source
fits it only with `username`. A field a presenter could take from its config
carries a hint, and the refusal ends with it (`… it accepts basic. A registry
takes a token as the password of basic auth, under a username of its own
convention: pass it as `username = "…"` …`).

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
  `env(["GITHUB_TOKEN"], kind = "bearer")` yields `token`;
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

### Vendor functions

The `aws`, `gcp`, `k8s` and `gh` plugins ship these. Each is written out
below as the source or presentation it returns. A CLI comes from a tool target
you declare (`tools`, one address or a list), never from the host. A function needs its plugin's entry
in `plugins:` in `.hephconfig` (see "What to list in `plugins:`"); without it
the BUILD file is refused at evaluation, naming the plugin and saying to add
its entry:

```
auth/BUILD:3:18-36: heph.aws.sso_profile: no plugin named "aws"; plugins with functions: auth, fs.
A plugin's functions exist once the workspace configures it: add its entry to `plugins:` in
`.hephconfig`. See `heph inspect functions`
```

Every source function also takes `when`, `credentials`, `present` and `hint`,
copied onto the source as written (a given `when` or `hint` replaces a
function's default), and the ones that run a CLI take `bin`, the CLI's file
name in the tools (`run[0]` and each default `login` argv's first word). An empty
string is refused for `bin` and for every other optional text argument, rather
than read as "not given".

**`heph.aws.sso_profile(profile, tool, bin = "aws", ttl = None)`**: an AWS SSO
(IAM Identity Center) profile. With `profile = "main"`, `tool =
"//tools:aws"`:

```python
heph.auth.exec(
    ["aws", "configure", "export-credentials", "--profile", "main", "--format", "process"],
    fields  = {"access_key_id": "AccessKeyId", "secret_access_key": "SecretAccessKey",
               "session_token": "SessionToken"},
    expires = "Expiration",
    kind    = "aws",
    login   = [["aws", "sso", "login", "--profile", "main"]],
    tools   = ["//tools:aws"],
    present = heph.aws.process(profile = "main"),  # unless `present` is given
)
```

**`heph.aws.ecr_login(tool, registry = None, bin = "aws", ttl = "11h")`**:
Amazon ECR's registry password. The token lives 12 hours and the CLI reports
no expiry, so the ttl re-acquires an hour early. `registry`
(`<account>.dkr.ecr.<region>.amazonaws.com`) supplies `--region`; any other
host is refused. It presents nothing of its own: present it on the credential
with `heph.oci.docker([...])`, and give the AWS identity it runs as with
`credentials = [<aws credential>]`. With `registry =
"111111111111.dkr.ecr.eu-west-1.amazonaws.com"`:

```python
heph.auth.exec(
    ["aws", "ecr", "get-login-password", "--region", "eu-west-1"],
    fields = {"username": heph.auth.literal("AWS")},
    kind   = "basic",   # the raw output is the password
    ttl    = "11h",
    tools  = ["//tools:aws"],
)
```

**`heph.gcp.access_token(tool, bin = "gcloud", ttl = "45m")`**: gcloud's own
login as a bearer token. It reads `gcloud config config-helper --format=json`
rather than `gcloud auth print-access-token`, which prints a cached token with
no expiry. gcloud hands back a cached token until shortly before it ends, so a
fixed age would overstate its life. config-helper reports the real end
(`credential.token_expiry`, the key kubectl's old gcp auth provider read), and
the ttl applies only when that is missing:

```python
heph.auth.exec(
    ["gcloud", "config", "config-helper", "--format=json"],
    fields  = {"token": "credential.access_token"},
    expires = "credential.token_expiry",
    kind    = "bearer",
    ttl     = "45m",
    login   = [["gcloud", "auth", "login"]],
    tools   = ["//tools:gcloud"],
)
```

**`heph.gcp.token_env()`** is a presentation, not a source: put it in
`present`. It hands an OAuth access token (kind `bearer`, what
`heph.gcp.access_token` yields) to the tools that read one as such:

```python
{
    "files": {"access-token": "${token}"},
    "env":   {"CLOUDSDK_AUTH_ACCESS_TOKEN_FILE": "${file:access-token}",
              "GOOGLE_OAUTH_ACCESS_TOKEN":       "${token}"},
}
```

- `CLOUDSDK_AUTH_ACCESS_TOKEN_FILE` is gcloud's `auth/access_token_file`
  property (every property `<section>/<name>` is also
  `CLOUDSDK_<SECTION>_<NAME>`): gcloud uses the token in that file and
  ignores the active account. So `gcloud` itself, and every tool that asks
  gcloud for its token (`gke-gcloud-auth-plugin` by default, see "GKE and
  EKS use no function" below), runs as the credential.
- `GOOGLE_OAUTH_ACCESS_TOKEN` is the Terraform (and OpenTofu) google
  provider's `access_token`, which it prefers to `credentials`. The Google
  client libraries' Application Default Credentials do not read it.

It reads `${token}` and nothing else, so a source that yields an `id_token`
or an `aws` key pair is refused by kind (I14).

**The variable is a snapshot; the file is not.** Both are written when the
target starts, from material at least the skew margin (`min(60s,
lifetime/2)`) from its end. The file is then rewritten ahead of expiry (see
"Refresh ahead" under "Presentation"), so a `gcloud` command started late in
a long run reads a live token. The variable is handed over once: the
Terraform google provider reads it when it starts and says it cannot renew
these tokens. A gcloud token lives an hour and `config-helper` can hand back
one minted up to an hour ago, so a Terraform apply can get anywhere from
about a minute to an hour. One that runs past it fails with an expired token.
For that, use a presentation that calls back (see "GKE and EKS use no
function"), or the CI path.

**`heph.k8s.exec_credential(user, env = "KUBECONFIG")`** is a presentation,
not a source: put it in a credential's `present`. It is for clusters with no
vendor exec plugin (generic OIDC, Rancher, on-prem), and the credential must
yield a token. It presents a kubeconfig holding only the user, whose `exec`
calls back into heph, and puts its path in `env`:

```python
{
    "helper": "k8s.kubernetes",
    "files":  {"kubeconfig": """apiVersion: v1
kind: Config
users:
- name: "<user>"
  user:
    exec:
      apiVersion: client.authentication.k8s.io/v1beta1
      command: ${helper:command}
      args: ${helper:args}
      interactiveMode: Never
"""},
    "env":    {"KUBECONFIG": "${file:kubeconfig}"},
}
```

The cluster (server, CA, the context naming `<user>`) is not a credential. It
stays an artifact the consumer lists after the presented file,
`KUBECONFIG="$KUBECONFIG:$SRC_CLUSTER" kubectl ...`, and kubectl merges the
two. The user's name is written as a quoted string, so any text is safe.

**GKE and EKS use no function.** Their vendors' kubeconfigs already name an
exec plugin (`gke-gcloud-auth-plugin`, `aws eks get-token`). Produce that
kubeconfig with a target (`gcloud container clusters get-credentials`, `aws eks
update-kubeconfig`): it holds no secret, so it is an artifact (see "Does the
produced file hold a secret?"). Give the consumer the plugin's CLI as a tool and
the gcp or aws credential in `credentials`, and the vendor plugin reads that
presentation.

Present the credential through a helper (`{"helper": {"presenter": "gcp",
"audience": …}}`, or the `aws_process` profile `heph.aws.sso_profile` presents
by default), and a deploy that outlives the material keeps working: the plugin
asks the helper again, and the host re-runs the CLI in the credential's kept
sandbox, with `HOME`, and answers with fresh material (D29). A snapshot
presentation (an environment variable, a token file,
`heph.gcp.workload_identity(...)`'s file-sourced external account) does not
refresh.

The `gcp` presentations carry a *subject token* for workload identity
federation, so their source must yield `id_token` (the CI source,
`heph.gh.actions_id_token`, does). `heph.gcp.access_token` yields `bearer`,
and a credential that pairs it with a `gcp` presentation is refused by kind.
On a laptop, present the access token with `heph.gcp.token_env()`, and give
the consumer `gcloud` as a tool beside `gke-gcloud-auth-plugin`: the plugin
asks gcloud, and gcloud reads the presented token file.

```python
gcp = target(
    name    = "gcp",
    driver  = "auth.credential",
    sources = [
        heph.gh.actions_id_token(present = heph.gcp.workload_identity(audience = …, impersonate = …)),
        heph.gcp.access_token(tool = "//tools:gcloud", present = heph.gcp.token_env()),
    ],
)
# the deploy: tools = ["//tools:kubectl", "//tools:gcloud", "//tools:gke-gcloud-auth-plugin"]
```

The laptop half is a **snapshot**: the token the target starts with is the
one it has (see `heph.gcp.token_env` above for how long that is). A rollout
that outlives it fails with an expired token, where the CI half, a helper,
refreshes. A laptop deploy that must outlast the token can skip
`gke-gcloud-auth-plugin`: present the same `heph.gcp.access_token` through
`heph.k8s.exec_credential(user)`, named after the user in the cluster
kubeconfig, and list the presented kubeconfig first in `KUBECONFIG`. kubectl
then calls the heph helper, and the host re-runs gcloud in the kept sandbox
when the token lapses. That path relies on GKE accepting the access token as
a bearer, which is what `gke-gcloud-auth-plugin` itself hands kubectl; no
test here runs it against GKE.

What the real plugins need, as far as their sources say (O12; the tests run
fakes, not the vendors' binaries):

- `gke-gcloud-auth-plugin` asks `gcloud` for the token by default, and reads
  Application Default Credentials only with
  `--use_application_default_credentials`. So in the default mode the
  consumer carries `gcloud` as a tool too, and gcloud finds the presented
  external account through `CLOUDSDK_AUTH_CREDENTIAL_FILE_OVERRIDE`. The plugin
  reads `CLOUDSDK_CONFIG` and `CLOUDSDK_ACTIVE_CONFIG_NAME` itself, but not
  `CLOUDSDK_AUTH_ACCESS_TOKEN_FILE`.
- Its token cache, `gke_gcloud_auth_plugin_cache`, is written beside the
  kubeconfig, best effort: a directory it cannot write is ignored, so the
  plugin needs no writable `HOME` for it. Whether gcloud itself needs one in a
  sandbox has not been checked.
- `aws eks get-token` signs with the SDK's credential chain, which runs the
  presented profile's `credential_process`.

`crates/bin-e2e/tests/credential_vendor.rs` runs both end to end, with fake
CLIs and the shipped `gcp` and `aws` plugins: the plugin's second call, made
after the first material lapsed, gets the material of the CLI's second run, in
the kept sandbox. It also runs the laptop GKE path, `heph.gcp.access_token`
with `heph.gcp.token_env()`, where a fake gcloud honours
`CLOUDSDK_AUTH_ACCESS_TOKEN_FILE` as the real one's `auth/access_token_file`
does.

**GitHub's functions** are the `gh` plugin's. Each returns the same dict as
the `heph.auth.*` source it stands for:

| Function | Expands to | Yields | Applies |
|---|---|---|---|
| `heph.gh.cli_token(tool, bin = "gh", hostname = None)` | `heph.auth.exec([bin, "auth", "token"], tools = [tool])`, `login` `gh auth login`; `--hostname` on both when given | `bearer`, no expiry: never written to disk | wherever `bin` runs |
| `heph.gh.job_token()` | `heph.auth.env(["GITHUB_TOKEN"], kind = "bearer")` | `bearer` | `when = "env:GITHUB_ACTIONS"` |
| `heph.gh.actions_id_token(audience = None)` | `heph.auth.http("$ACTIONS_ID_TOKEN_REQUEST_URL&audience=<audience, percent-encoded>", headers = {"Authorization": "Bearer $ACTIONS_ID_TOKEN_REQUEST_TOKEN"}, fields = {"id_token": "value"}, expires = {"jwt_exp": "value"})` | `id_token`, read from the job's environment: never written to disk. It expires at the JWT's `exp` | `when = "env:GITHUB_ACTIONS"`; the hint names `permissions: { id-token: write }` |
| `heph.gh.present(hosts = "github.com")` | a presentation: `GH_TOKEN` and the `git` helper | — | — |
| `heph.gh.git(hosts)` | a presentation: the `git` helper for `hosts` | — | — |

`heph.gh.present` replaced `heph.auth.github` and returns the presentation it
returned, so a key made with the old spelling is the key the new one makes.

**`heph.auth.oidc(provider, …)`'s provider is optional.** Named, `"generic"` is
auth's own (a token named by `HEPH_OIDC_TOKEN` or `HEPH_OIDC_TOKEN_FILE`);
every other name is an identity-token provider a plugin declares
(`IdTokenProvider`: a name, one of the plugin's own functions, and when it is
available; see below), and
`heph.auth.oidc` calls that function through the function registry with the
same arguments. The `gh` plugin declares `github_actions` as
`heph.gh.actions_id_token`. A plugin declaring a provider whose function it
does not export, or a name another plugin declared, is refused when it
registers. A name no configured plugin declares fails at BUILD evaluation:

```
heph.auth.oidc("github_actions"): no configured plugin provides the identity-token provider
"github_actions"; the providers are generic. A plugin declares its own; `heph tool plugins`
lists the configured plugins
```

**A bare `heph.auth.oidc(audience = …)` picks its provider when the credential
is fetched.** Each provider declares the rules under which it is available, and
it is available here when any one of them holds. A rule holds when every
variable it names is set and every file it names exists (an absolute path, or a
path a variable names). `generic` is available when `HEPH_OIDC_TOKEN` is set, or
when `HEPH_OIDC_TOKEN_FILE` is; the `gh` plugin's `github_actions` when both
`ACTIONS_ID_TOKEN_REQUEST_URL` and `ACTIONS_ID_TOKEN_REQUEST_TOKEN` are. A
provider that declares no rule is used only when named. As declared:

```json
{"name": "github_actions", "function": "actions_id_token",
 "available": [{"env": ["ACTIONS_ID_TOKEN_REQUEST_URL", "ACTIONS_ID_TOKEN_REQUEST_TOKEN"]}]}
{"name": "generic", "function": "oidc",
 "available": [{"env": ["HEPH_OIDC_TOKEN"]}, {"env": ["HEPH_OIDC_TOKEN_FILE"]}]}
```

A rule's files are `"files": [{"path": "/abs/path"}]` (that path exists) or
`[{"env": "VAR"}]` (`VAR` is set and names a path that exists). A rule that
needs nothing, a relative path or an invalid variable name is refused when the
plugin registers. Only the configured
plugins' providers are candidates, and `heph auth status` labels the source by
them: `oidc(detect: generic, github_actions)`. At fetch:

- **Exactly one is available**: its source is this source, as if it had been
  named.
- **None is**: the source does not apply, and the walk goes on to the next one.
  The skip lists each provider and what it needs:

  ```
  no identity-token provider is available here: `generic` needs `HEPH_OIDC_TOKEN` set, or
  `HEPH_OIDC_TOKEN_FILE` set; `github_actions` needs `ACTIONS_ID_TOKEN_REQUEST_URL` and
  `ACTIONS_ID_TOKEN_REQUEST_TOKEN` set
  ```

- **Several are**: refused, naming them. The walk stops at this source rather
  than fall through to a lower one, since the chain meant this one:

  ```
  several identity-token providers are available here (`generic`, `github_actions`), so heph
  will not pick one: name one, as in `heph.auth.oidc("generic", …)`, or `"github_actions"` in
  its place
  ```

Naming a provider skips detection: `heph.auth.oidc("github_actions", audience =
…)` reads no rule. Nothing about detection reaches a cache key. The rules are
read on the host at fetch, no credential reaches a target's key, and the source
a detection picks has the resolution key its named form has, so a bare `oidc`
that picks `generic` is keyed as `heph.auth.oidc("generic", …)` is.

<!-- tested: crates/builtins/src/plugincredential/functions.rs::a_bare_oidc_detects_its_provider_at_fetch; crates/e2e/tests/credential.rs::{a_bare_oidc_uses_the_one_available_provider, a_bare_oidc_with_several_providers_available_is_refused_naming_them} -->

A hand-written `{"kind": "oidc"}` dict cannot call a plugin, so one naming
any provider but `generic`, or none, is refused at parse and pointed at
`heph.auth.oidc(...)`. The mapping moved the `github_actions` source's
resolution key once: it is the `http` request's now. The token was minted
from the job's environment and never stored, so nothing re-acquires that was
not already minted every run.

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

A source that names credentials of its own is the heavier path. Its
declaration is resolved again, in a request of its own, and must still
declare the chosen source, and the same `ttl`, as the run's first fetch read
them. If it does not, the refresh fails with `declaration_changed` and the
run keeps the material it has: a refresh never switches a running target to
a declaration it did not start with. The source's credentials are then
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
| `failed` | The refresh failed; `reason.kind` is `source_exit` (with `code`), `store_stamp_unchanged`, `cancelled`, `login_required` (with `command`), `timed_out`, `render_failed`, `write_failed` (the files were rendered but could not be written: a full disk, a permission), `file_pinned`, `declaration_changed` or `other` (a failure with no kind of its own, such as the store refusing the write or the material failing its kind check; the log's message says which). |
| `busy` | Another process held the credential's lock past its bound; retried after the floor. |
| `cannot_refresh` | The source cannot be re-run mid-run (`target_source`: a target or runner-target source; `no_sandbox`; `no_source`). The task stops for this credential. |
| `short_lifetime` | The material lives under 60 s: refreshes are paced by the floor. |
| `snapshot_only` | Material that cannot be refreshed in place; `reason` says which: |
| ↳ `reason: file_pinned` | A presented file the runner bind-mounted (see "A runner that pins the file" below): rewriting it failed with `EBUSY`. Reported once; the file is not rewritten again. |
| ↳ `reason: env` | An environment variable holds material that expires within 15 minutes, or within the target's `timeout`. Reported once when the run starts, with a warning naming the variables. |
| `stopped` | The run ended: the task stopped. Counts `attempts`, `refreshed` and `failed` over the run. |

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
nothing_held`); a presentation it cannot render without a build is
`not_predicted` with `render_failed`, the expiry still given. It is a
prediction, not a guarantee: a runner that pins the file or a tool that
reads it once is not visible to it.

**What it does not cover.**

- **A runner that pins the file.** A runner that copies the auth directory,
  or bind-mounts one file, pins the old inode. That target keeps a snapshot. A rename that fails
  with `EBUSY` marks the file `snapshot_only{file_pinned}` once and stops
  rewriting it. See `docs/EXEC_RUNNERS.md`.
- **An SDK that reads the file once** keeps the token it read. Refresh ahead
  rewrites the file; it cannot make a tool read it again.
- **Environment variables are snapshots.** Every variable holding material is
  handed over once. The Terraform (and OpenTofu) google provider's
  `GOOGLE_OAUTH_ACCESS_TOKEN`, for one, is a snapshot: an apply that outlives
  the token fails with it expired.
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
under that flag.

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
If that source no longer applies, heph says so rather than quietly acquiring
something else. Otherwise a refresh is that source's acquire: under the same
key, the credentials the source needs folded in, so it reads and writes the
store entry the first acquire did, and with the declaration's `ttl` for
material that reports no expiry. Reading the cell never waits on another frame's fetch, so valid
material is served while a fetch runs. A refresh is a fetch, though: it takes
the cell's fetch lock as a chain walk does, so one fetch of a credential runs
in the process at a time, and a refresh that arrives while a walk is in flight
waits for it and answers with what it stored. A refresh runs while the target
holds its lock, so it never builds anything: a source with `tools` refreshes
only in the fetch sandbox this process kept for them, and with none (the
material came from the store) the helper fails naming the credential. It waits
on another process holding the credential lock (a `heph auth login` waiting on
a browser) for 20 seconds at most, or the source's `timeout` when shorter, then
fails the same way. A refresh that fails is **remembered**: every later call to
that helper fails at once with the same reason and the `heph auth login`
remedy, without running the source again, until the material store changes, as
a sign-in changes it. A cancelled refresh, or one that gave up on the
credential lock, is not remembered. The presenter the helper names renders the
answer and matches the request (the git host, the Docker registry) against the
declaration; a socket refuses a helper naming any other presenter than the one
the credential is presented through.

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
the credential can name the plugin to configure.

The presenter still checks its own config when the credential is parsed, so
a missing setting or a value it cannot render fails there, in the
presenter's words, on every machine. `heph tool plugins` lists the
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

| Presenter | How it is presented | Wire shape |
|---|---|---|
| `aws` | one config file per target, one section per AWS credential (`[default]`, or `[profile <name>]` with `profile`) naming the helper as its `credential_process`, plus `AWS_CONFIG_FILE`. With `role`, the section is a web identity instead and nothing calls back | JSON on stdout: `Version` (must be 1), `AccessKeyId`, `SecretAccessKey`, `SessionToken`, RFC 3339 `Expiration` |
| `gcp` | an `external_account` file whose `credential_source.executable` names the helper, plus `GOOGLE_EXTERNAL_ACCOUNT_ALLOW_EXECUTABLES=1` | JSON on stdout: `version`, `success`, `token_type`, the token, `expiration_time` |
| `oci.docker` | a generated `DOCKER_CONFIG` directory pointing per-registry at a `docker-credential-heph` shim | the bare registry URL on stdin; `{"ServerURL","Username","Secret"}` on stdout, `Username` = the material's own, else the helper's `username` |
| `gh.git` | `GIT_CONFIG_COUNT` + `GIT_CONFIG_KEY_n`/`GIT_CONFIG_VALUE_n`, so no gitconfig is written and the developer's own is never touched | `key=value` lines terminated by a blank line, including `password_expiry_utc` |
| `k8s.kubernetes` | heph writes no document: the author templates the kubeconfig and places the argv with `${helper:command}` and `${helper:args}` | the client-go `ExecCredential` object |

Each presenter belongs to the plugin that owns its format, and needs that
plugin in `.hephconfig` (see "Sources and presenters are plugin components").
The same presenter renders the files a target is given and answers the helper,
so the two cannot disagree. Before presenters were named, a helper named a
*dialect* (`"dialect": "docker"`); the dialects are gone, and the old
shorthands are now the components above: `"docker"` is `"oci.docker"`,
`"git"` is `"gh.git"`, `"kubernetes"` is `"k8s.kubernetes"`.

Two wrinkles worth knowing before they surprise someone: `oci.docker` is the
only presentation that touches `PATH`, because Docker resolves a helper by
executable name — its shim directory comes right after the target's own tools,
so a declared tool of the same name wins; and `gh.git` deliberately writes no
file.

The `gcp` variable is not optional decoration — no Google SDK will run an
executable credential source without it, and forgetting it by hand produces an
error from inside the SDK rather than from heph.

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
`auth.exec`, `auth.passthrough`, `auth.oidc` (`generic` only), `auth.http`
and `auth.socket`. It names no vendor's endpoint or environment: the same
gate fails on one. A vendor's source is a function of the vendor's plugin
that expands to these (see "Vendor functions"). The BUILD surface is
unchanged: `heph.auth.exec(...)` is still how a source is written, and a
source's resolution key keeps its bytes (a golden test pins every kind and
preset), with two exceptions. A presentation with a `helper` (`aws_process`,
`github`, `docker`, `git`, a kubeconfig template) moved its key once when a
helper started naming its presenter component, so those credentials
re-acquire once after the upgrade; and `heph.auth.oidc("github_actions")`'s
key moved once when it became the `gh` plugin's `http` request.

**A source receives the registered kinds typed.** A material kind is a
component a plugin declares (see "Material kinds"), so a source that declares
its yield by name (`kind = "aws"`) looks it up among the kinds registered in
this workspace. The host hands them over as an argument, not inside the
source's config: `CredentialSource::yields(config, kinds)` at parse, and
`SourceContext::kinds()` while probing and acquiring. None of it reaches the
source's resolution key, and a kind no configured plugin declares is refused
by name.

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

`auth` keeps only the two generic presenters. Each vendor preset is a BUILD
function of the plugin that owns its presenter, and needs that plugin
configured. They left `heph.auth` with no forward, so a BUILD file still
calling an old name fails as an unknown function:

| Was | Is |
|---|---|
| `heph.auth.aws_process` | `heph.aws.process` |
| `heph.auth.aws_web_identity` | `heph.aws.web_identity` |
| `heph.auth.gcp` | `heph.gcp.workload_identity` |
| `heph.auth.github` | `heph.gh.present` |
| `heph.auth.git` | `heph.gh.git` |
| `heph.auth.docker` | `heph.oci.docker` |

Signatures and returned presentations are unchanged, so a credential's key
does not move. `heph.auth.azure_workload` stays in `auth` until an `azure`
plugin exists.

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

The AWS rules under "Two AWS accounts on one target" are the `aws` plugin's
claims; nothing in the host or in `auth` knows them.

### What to list in `plugins:`

Everything under `heph.auth.*` is the builtin `auth` plugin's and needs no
entry. Everything else does, and the entry is the plugin's cdylib manifest
(`path:` or `url:`):

| You write | Needs the entry for |
|---|---|
| `heph.auth.exec`, `file`, `env`, `passthrough`, `oidc("generic")`, `http`, `socket`, `literal`; `heph.auth.netrc`, `azure_workload`, an `env`/`files` presentation | nothing (builtin `auth`) |
| `heph.auth.oidc("github_actions")`, `when = "ci:github_actions"` | `gh` |
| `heph.gh.cli_token`, `job_token`, `actions_id_token`, `present`, `git`; a `helper` naming `"gh.git"` | `gh` |
| `heph.aws.sso_profile`, `heph.aws.ecr_login` | `aws` |
| `heph.aws.process`, `heph.aws.web_identity`, a `helper` naming `"aws"` (and so `sso_profile`'s default presentation) | `aws` |
| `heph.gcp.access_token`, `heph.gcp.token_env` | `gcp` |
| `heph.gcp.workload_identity`, a `helper` naming `"gcp"` | `gcp` |
| `heph.k8s.exec_credential`, a `helper` naming `"k8s.kubernetes"` | `k8s` |
| `heph.oci.docker`, a `helper` naming `"oci.docker"` | `oci` |

A missing function's plugin fails the BUILD file at evaluation (the message is
under "Vendor functions"); a missing presenter's plugin fails the consumer
before anything is acquired (below). `heph inspect functions` lists the
functions of every plugin the workspace configures.

**A presentation needs its plugin configured.** The host does not link the
vendor presenters. `aws`, `gcp` and `k8s` ship as cdylibs of their own
(`heph-aws-plugin`, `heph-gcp-plugin`, `heph-k8s-plugin`, beside the
`heph-oci-plugin` and `heph-gh-plugin` assets), and the `oci` cdylib carries
`oci.docker` beside its drivers. A workspace that presents through one adds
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
      → scratch acquire
      → credential resolve  (which declaration, is the set coherent?)
      → credential acquire  ← material in memory; a producer source builds here
      → execute lock → admission (cpu and a sandbox slot, at once)
      → (material lapsed while waiting? hand both back, acquire again)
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
margin) is never presented: the run hands back its lock, cpu and sandbox slot and
acquires again, and fails naming the credential after three rounds rather than
looping when the material lives shorter than the wait.

## Caching acquired material

- **Per process**, single-flighted per address and expiry-aware, so two hundred
  consumers cause one acquisition. Not the engine's memoizer: a memoized cell is
  computed once and kept forever, and material expires — a three-hour build with a
  one-hour token would hand a target starting at hour two material that lapsed an
  hour earlier.
- **Across processes**, under `<home>/auth/` at mode `0700` with entries at
  `0600`, keyed by a resolution key over the address, the chosen source's whole
  declaration (`when` included), and the resolution keys of the credentials that
  led there. Mechanically this is what `~/.aws/cli/cache` already is — heph is not
  inventing a mechanism, only owning one — with one difference worth stating:
  `<home>` is the *workspace's* home (`.heph` unless `homeDir` says
  otherwise), not a user-level directory, so credentials are per checkout and
  `rm -rf .heph` is a logout.
- **No daemon.** Same reasoning as the local build cache.

An `exec` source's `env` is keyed with `${workspace}` rendered, so two checkouts
sharing one heph home never share material. The *contents* of the files its
command reads are not keyed: a committed `tools/aws/config` that changes keeps
the cached material, as an edited `~/.aws/config` always has. That is an
accepted exemption. To recover, run `heph auth login --force <addr>`, which
forgets the cached material, or wait for it to expire.

The key separates *declarations*, not identities. A parent's key is a function of
what it declares, so two different tokens behind one declaration would share a
key. Two rules make that sound: unbounded material is never persisted, and
neither is material derived from the host environment.

**Material derived from the environment is never written to disk**, whatever
its expiry, a `ttl` included. That is material, or the request that fetched
it, derived from values of variables the declaration names: an `env` source's
names, an `oidc` token (minted from the CI job's environment), a `$NAME` in an
`http` or `socket` request. On a reused machine — a self-hosted runner — the
next job's environment is another identity, and a persisted entry would hand
job 2 job 1's token. The `HOME` every `exec` command is handed and `~`
expansion in a path do not count: an `exec` or `file` source is persisted as
before. Such material is still kept for the process, and the key it is handed
out under folds in a digest of the values read (for a request, of the
expanded request), so a credential acquired *through* it keys apart when the
values change. An `http` or `socket` source that reads no variable keys on its
declaration, which then is the request, and is persisted like any other.

A known gap: entries an older heph wrote for an `env` or `oidc` source whose
credential declared a `ttl` are still on disk, and are served until that `ttl`
runs out, because the disk tier is looked up before the source is asked
anything. They age out within the `ttl`; `heph auth logout` clears them at
once.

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
gone; and the staged files of dead processes. It keeps a usable entry, an entry
that does not parse (a write may be in flight), an entry in another store
format, and any name that is not a resolution key. Each key is removed only
under its acquisition lock, taken without waiting — a key whose lock is held
is skipped — and only after its entry is read again under that lock, so an
acquisition's fresh write is never taken for the stale entry it replaced. An
orphan therefore lasts until the first `heph` process to acquire a credential
after it lapses, not until logout.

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
the cache's client makes, in place of the environment:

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

**The fetch is lazy.** Nothing is acquired at startup. The credential is
fetched at the first remote lookup of a target that missed locally, before
that target takes its write lock, so a credential whose source builds tools
builds them before anything waits on them. What never fetches it:

- a run in which every target is a local hit;
- a target that does not look in the remote cache: `cache = False`,
  `cache = {"remote": False}`, or `max_age_local`.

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
instead (counted as `closure_pending`) only when waiting could deadlock:

- the target is built by a provider's executor under the walk, which may be
  waiting on it;
- any provider is building a target through its executor, the one way the
  walk can come to wait on a target's run (the wait ends the moment one
  starts);
- the request is cancelled.

Why nothing else can deadlock: a waiting lookup holds no write lock, no
resource slot and no upload permit, only its own unfinished result and reads
on its dependencies, which only another target's run waits on. The walk
reads definitions (a provider's `get`, a driver's `parse`), and the one way
from there to a target's run is a provider building through its executor.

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

**Which material fits which cache.** The cache's scheme decides which
[material kinds](#material-kinds-what-a-source-yields-meets-what-a-presenter-reads)
its client takes, the same kinds a presenter accepts. A presenter is checked
against its sources when the declaration is parsed. A cache's scheme lives in
the config, not in the declaration, so a cache is checked at its first fetch,
against the material the credential acquired, and on every refresh. The
fields are read by name, a kind's canonical spelling first:

| `uri` scheme | Takes | Fields |
|---|---|---|
| `s3://`, `s3a://` | aws | `access_key_id` and `secret_access_key` (or `AccessKeyId`, `SecretAccessKey`), optional `session_token` (`SessionToken`) |
| `gs://` | bearer | `token` |
| `az://`, `adl://`, `azure://`, `abfs://`, `abfss://` | bearer | `token` |
| `http://`, `https://` | bearer or basic | `token`, else `username` and `password` |
| `file://`, `memory://`, any other | nothing | refused: this kind of cache takes no credential |

With `credential:` set, the client reads no credential from the environment:
neither the ambient one (`AWS_ACCESS_KEY_ID`, Application Default
Credentials) nor heph's `HEPH_<KIND>_*` and `HEPH_CACHE_<NAME>_*` namespaces.
`endpoint` and `region` still apply.

**A credentialed cache is never latency-probed.** A probe would have to fetch
the credential, or would fail without it. The caches without a credential are
probed and ordered as usual; the credentialed ones are read after them, in
config order, once enabled. Until then the cache is neither read nor written.

**A failure disables the cache, never the build.** When the credential cannot
be acquired, or its material does not fit the cache's scheme, the cache is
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
while a target holds its write lock. One refresh runs at a time; an
operation that finds one running waits for it and takes its material.

**When it cannot refresh, the operation skips the cache.** The cache sits out
that one operation (a lookup finds nothing, an upload is dropped) and the
target goes on without it. There are three reasons:

| Reason | When | Then |
|---|---|---|
| `lapsed_under_lock` | The material came from the store, so this process kept no sandbox for the source's tools; or the source would have to resolve something to run again (a `target` source, a source naming credentials of its own, a runner). | The cache goes back to not fetched. The next target that misses locally fetches the credential again, before it takes its lock. |
| `credential_busy` | Another process holds the credential lock (a `heph auth login` waiting on a browser) past the bound: 20 seconds, or the source's `timeout` when shorter. That is well under the cache client's 60-second timeout. | The cache stays enabled; the next operation tries again. |
| `disabled` | The cache is disabled: its fetch or a refresh failed, or the material does not fit it. | Skipped for the rest of the run. |

A skip is not a cache error: it never counts toward the breaker that turns a
failing cache off for the run. Skips are counted per cache by reason: these
three, and the closure set's `closure` (the target is in the set),
`closure_pending` (the walk was running) and `closure_failed` (the closure has
a cycle or could not be resolved).

**A failure is remembered.** A refresh that fails disables the cache like a
failed fetch, with the same single warning, and the source does not run again
for each operation that finds the material lapsed. In a process that serves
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

`heph auth explain` lists every cache that names the credential, `remote
cache "shared": acquired lazily, at the cache's first remote lookup`; its
`--json` gains `caches: [{name, state, phase, reason, remedy}]`, `state` being
`not_bootstrapped`, `fetching`, `enabled` or `disabled`. `explain` runs no
build, so it always reports `not_bootstrapped`.

## Registry drivers: `oci.pull`, `oci.push`, `oci.exists` and `oci.tag`

These speak the registry protocol in-process rather than spawning a tool, so
they cannot simply inherit a presented environment. Instead they read the one
presentation a registry client already understands, the Docker helper:

```python
ghcr = target(
    name    = "ghcr",
    driver  = "auth.credential",
    # An `env` source names each field after its variable, lowercased: this
    # yields `username` and `password`, which the docker helper answers with.
    sources = [heph.auth.env(["USERNAME", "PASSWORD"])],
    present = heph.oci.docker(["ghcr.io"]),
)

target(name = "base", driver = "oci.pull", ref = "ghcr.io/acme/base@sha256:…", credentials = [ghcr])
target(name = "push", driver = "oci.push", image = ":img", ref = "ghcr.io/acme/app:1.2", credentials = [ghcr])
# Fails unless the reference resolves; writes `exists.ref`, pinned by digest.
target(name = "exists", driver = "oci.exists", ref = "${read://app:push}", credentials = [ghcr])
# Points more tags, in the same repository, at the image `ref` names.
target(name = "release", driver = "oci.tag", ref = "${read://app:push}", tags = ["latest"], credentials = [ghcr])
```

`oci.exists` and `oci.tag` act on the registry as it is when they run, so
neither is cached: both run every time they are requested, and `oci.exists` is
a check, not a cache gate. Each writes `<name>.ref` as the pinned
`registry/repository@digest`, where `oci.push` writes the `registry/repository:tag`
it pushed to.

`oci.exists` counts an image as missing only when the registry says it is
unknown (a 404, `MANIFEST_UNKNOWN` or `NAME_UNKNOWN`), and its error quotes the
registry's answer. A 401 or a 403 is an error of its own. The token exchange
runs before any manifest request, so a credential the registry's token endpoint
refuses is an error that names the registry, not an anonymous request that
comes back as "missing". A registry that challenges with Basic has no exchange:
it checks the credential on the manifest request, which then fails with a 401,
also an error. One case no client can tell apart: a registry that hides private
repositories behind a 404 answers an identity that may not read the image
exactly as it answers for an image that is not there.

`oci.tag` needs push access. It pushes the manifest's own bytes back under each
tag, so every tag resolves to the digest `ref` did, and a multi-platform list
is retagged whole. A tag that already exists is moved, silently; one that
already points at the image is checked with a `HEAD` and not written, so a
re-run costs the registry reads, not writes. The tags are not moved atomically:
each is its own request, so a failure partway leaves the earlier ones moved.
The error names them, and a re-run moves the rest.

`oci.push` and `oci.tag` retry a request the registry turns away for now
(HTTP 429 or an envelope coded `TOOMANYREQUESTS`; 502, 503 or 504) up to six
times, with jittered waits growing from 0.5s to 8s; a 500 is not retried. A
retried blob upload starts over. A registry that meters writes tightly (ECR
allows about 10 manifest writes a second per account and region, and every
push and tag writes at least one) can still turn a large batch of them away.
Cap how many run at once with a custom pool, on the push targets and the tag
targets alike:

```yaml
# .hephconfig
resources:
  registry_write: 4
```

```python
target(name = "push", driver = "oci.push", image = ":image", ref = "registry.io/me/app:${image_hashout}",
       resources = {"registry_write": 1})
target(name = "release", driver = "oci.tag", ref = "${read://app:push}", tags = ["latest"],
       resources = {"registry_write": 1})
```

The driver reads `credHelpers` from the mount's `DOCKER_CONFIG` and calls the
`docker-credential-heph` shim the same way the docker CLI would. The pinned
source and the refresh rules therefore apply exactly as they do for any other
consumer.

The answer is sent as basic auth, which is how a registry takes a token: as the
password, under a username the registry chooses. ghcr.io and GitLab accept any
name, Google Artifact Registry wants `oauth2accesstoken`, ECR wants `AWS`, and
Docker Hub wants your account name. A token source cannot know that name, so
the presentation supplies it: `heph.oci.docker(registries, username = None)`.
The material's own `username` wins, since it is the identity's; `username`
stands in for one the material lacks:

```python
# Artifact Registry: a gcloud access token, under `oauth2accesstoken`.
present = heph.oci.docker(["europe-docker.pkg.dev"], username = "oauth2accesstoken")
# ghcr.io: a GitHub token, under any name.
present = heph.oci.docker(["ghcr.io"], username = "x-access-token")
```

**Without `username`, the presentation accepts only `basic` material** (a
`username` and a password or token), so a token-only (`bearer`) source is
refused at parse by the kind check, and the refusal says to pass `username`.
A source whose yield is known only at acquire is refused there, before
anything is presented. The docker CLI's `<token>` marker (an OAuth refresh
token to exchange) is never answered implicitly: sent as-is, a bearer token
skips the registry's token exchange, which registries reject for a personal
access token. Ask for it with `username = "<token>"`.

The declared path always authenticates with basic auth. `ambient_credentials`
turns a Docker `identitytoken` into a bearer token, as the ambient lookup always
has.

**Three modes, chosen in the BUILD file:**

| The target sets | It authenticates as |
|---|---|
| nothing (the default) | anonymous |
| `credentials = [...]` | those credentials only |
| `ambient_credentials = True` | the host's own Docker config (`~/.docker/config.json`, its `credsStore`/`credHelpers`, podman's `auth.json`), and anonymous for a registry it has nothing for |

The default is anonymous, not the host's login. An identity nobody declared is
not one heph should pick up by itself, and the same BUILD file would otherwise
make different requests on a laptop and on a runner. `ambient_credentials` is
the opt-in for a developer who wants their own `docker login`. It is visible in
the BUILD file, where a reviewer sees it. A failed anonymous request says it was
anonymous, and names both attributes.

The two attributes are exclusive, and setting both is refused at parse. With
`credentials`, a registry none of them covers is an error that names the
registry. Two credentials covering one registry are also refused. Falling back
would let a typo in a declaration run the request as someone else.

The registry must be listed in `heph.oci.docker([...])`. Scheme, path and the
Docker Hub aliases (`docker.io`, `index.docker.io`, `registry-1.docker.io`) are
normalized, so `["docker.io"]` covers `alpine`. A credential presented as plain
`env` is not consulted, and the error names it.

`oci.pull` is cacheable, so the rule under "Two more places the naive reading
breaks" applies directly. Its default is cache on for both tiers, so an
unpinned credential-gated pull meets all three conditions of the residual risk
on its own. The tag resolves against the caller's identity, and a registry that
filters a tag by permission, such as an Artifactory or Nexus virtual repository,
can serve one identity's image to another through the shared remote. The driver
warns at parse. Pin by `@sha256:`, or set `cache = False`.

A digest-pinned gated pull is remote-cached like any other. Anyone who can read
the remote cache can read the image, so pinning restores reproducibility, not
access control.

`oci.docker_build` does not take `credentials` yet. Its `docker buildx` reads
`DOCKER_CONFIG` for more than auth: contexts, builder instances, and on Docker
Desktop the `cli-plugins` directory that buildx itself lives in. Pointing it at
a generated directory would break the build rather than authenticate it. A
private base image goes through `oci.pull(layout = True, credentials = [...])`
and `bases`, which is also the hermetic way to take one.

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
"application/octet-stream"}` next to its `credentials`. Host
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
| `heph auth status` | one row per declared credential. Exits non-zero unless every row is `ok`. A credential presented through a plugin the workspace does not configure is `unavailable` whatever its sources say, with the plugin to add. `--json` is an array, one `{addr, state, source, expires_at, login, needs_plugin}` per credential (`expires_at`, `login` and `needs_plugin` absent when they do not apply); the exit code is the same, and a walk that left packages unevaluated leaves the array without its `]`. |
| `heph auth explain <addr>` | the whole chain walk: every source, why each was skipped, which won, and under each source the kind check's two sides (`yields …`, `presented by …, which accepts …`). An `exec` source with neither `tools` nor a runner is shown as `exec(<program>) from host PATH`; the `--json` `source` stays the label `status` prints. Refused with the plugin to add when a presentation's plugin is not configured. `--json` is `{addr, sources, caches, refresh, expiry}`: one entry per source in chain order, each with `yields` (the kind, or null), `yields_fields`, `yields_at_acquire` and `presenters` (`[{presenter, accepts, accepts_any}]`), one per remote cache naming the credential (see "Remote caches"), and the refresh-ahead prediction from material already held (absent when nothing holds it; see "Predicting it" under "Refresh ahead"); it exits 0 when nothing applies. |
| `heph auth login [addr] [--force]` | runs the login commands of the sources the probe found stale, and of the chosen source when acquiring from it fails — a probe only checks that the tool is there, so an expired session behind an installed tool is caught by the acquire. Credentials are taken one at a time, each probed and acquired after the previous one signed in, so credentials sharing one session (an SSO session behind several accounts) sign in once. A sign-in several credentials share runs once per invocation: same argv, same `runner`, same source `env`. `--force` runs the chosen source's login regardless and forgets the credential's cached material. Never requires a terminal. No `--json`: it is interactive, and `heph auth status --json` lists what needs signing in to. |
| `heph auth logout` | clears the disk tier. `--json` is `{cleared}`, the store's directory. |
| `heph __auth-helper <presenter>` | hidden. Forwards the calling tool's operation and stdin to the run, and prints the named presenter's answer, in whichever credential-helper protocol that presenter speaks; parsed before the argument parser, since its argv and stdin belong to the calling tool. |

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
command that prints a secret it was not handed by heph (its own vendor token,
say) has it recorded. Its stdout is the credential and is never recorded.

One residual is accepted (E11): when a credential's source is a **target** (a
producer), the credentials that target itself declares (`credentials = [...]`
on the producer) are scrubbed from the producer's own records and log, not from
the consumer's. A consumer whose failure or log quotes the producer's
credentials shows them unscrubbed. The producer's material, what the credential
presents, is scrubbed as usual; only the producer's own identity is not.

**A plugin's log lines are scrubbed too.** A cdylib plugin's `tracing` reaches
the host through its log sink, and a presenter, a source or a driver in one
could log material it was handed. The host scrubs every event a plugin
forwards (its message, which carries the plugin's fields as rendered, and its
target) against a live redaction set before it is emitted. The engine adds a
material's values to that set as the material enters the process: a store
hit, an acquire (a chain walk's winner and a helper refresh alike) and every
hand-out to a consumer. The set is process-wide, because another engine in the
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
  passes through.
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

Three limits worth naming, because each is a place someone will otherwise assume
more than is true:

- **Do not name a credential-source target in `deps`, and do not build it
  directly.** The credential path runs it through `execute` and takes its bytes
  into the store, so no artifact exists. The *ordinary* path does not: an
  uncacheable target's outputs still transit the in-memory tmp store, which spills
  to the durable local cache above its per-entry cap. `cache = False` keeps them
  off the shared remote — the exposure that crosses machines — but not off this
  disk. heph cannot detect the mistake.
- **A helper refresh uses only the source the host chose.** It runs in the
  host, not in the sandbox, so a callback can never *silently* pick a different
  identity — but if that source no longer applies when the material lapses (a
  vendor session that ended, a CI OIDC endpoint gone), the refresh fails and says
  so rather than falling through to the next source.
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
  generated config, and both carry the same `AWS_CONFIG_FILE`.
- **Two `heph.auth.netrc` credentials claiming one machine** are refused the same
  way. With different machines they share one generated netrc, and both carry
  the same `NETRC`.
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
change. A presenter is synchronous and its declaration is read once, at load.
A source's probe and acquire get a context the host answers (the workspace
root, an environment lookup, a program lookup, a command run through the
host's exec runner), so a cdylib source neither spawns a process nor reads the
process environment. `crates/plugin-stabby/ABI_VERSIONING.md` has the entry.

Within 0.25.0, a presenter gained `check` (method 6: its parse-time config
check and the claims it makes), and its declaration the kinds it defines, the
content selectors, env prefixes and names it reserves, `uniform_claims` and
`env_claim`; all are JSON with defaults, so a presenter that declares none
reads as declaring nothing and checking nothing.

`example/credential/` is a worked package: a two-source chain, a credential whose
source is a target, and a build step that leaks its own token so the redaction is
visible.
